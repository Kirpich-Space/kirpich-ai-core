use super::{Id, Snapshot, go, inspect};
use crate::{
    agent::{
        self, AgentModelBackend, AgentPolicy, ApiAuth, ApprovalGate, CodexCliConfig,
        OpenAiCompatBackend, ProviderKind, providers,
    },
    network::Cancel,
};
use anyhow::{Result, bail, ensure};
use std::path::Path;

#[derive(Debug)]
pub(crate) struct GoRateLimit;
impl std::fmt::Display for GoRateLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OpenCode Go HTTP 429. Общий лимит исчерпан")
    }
}
impl std::error::Error for GoRateLimit {}

// This error is only produced before a child process has been started.
#[derive(Debug)]
struct NoIncludedQuota;
impl std::fmt::Display for NoIncludedQuota {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Лимит подписки исчерпан")
    }
}
impl std::error::Error for NoIncludedQuota {}

fn allowed(spec: &str) -> Result<Vec<(Id, Option<&str>)>> {
    let mut list = Vec::new();
    for entry in spec.split(',') {
        let (raw, model) = entry
            .split_once('/')
            .map_or((entry, None), |(id, m)| (id, Some(m)));
        let id = Id::parse(raw)?;
        ensure!(
            model != Some("") && !list.iter().any(|(i, _)| *i == id),
            "Укажите каждый провайдер один раз и непустую модель"
        );
        list.push((id, model));
    }
    Ok(list)
}

fn pick(info: &Snapshot, requested: Option<&str>, complex: bool) -> Option<(i32, String)> {
    if !info.available() {
        return None;
    }
    let remaining = info
        .limits
        .iter()
        .map(|l| l.remaining_percent as i32)
        .min()?;
    info.models
        .iter()
        .filter(|m| requested.is_none_or(|r| *m == r))
        .map(|m| {
            let fast = ["flash", "mini", "neon-low", "haiku", "-low", "luna"]
                .iter()
                .any(|s| m.contains(s));
            let deep = ["pro", "max", "astra", "-high", "opus", "k3"]
                .iter()
                .any(|s| m.contains(s));
            let preferred = if complex { deep } else { fast };
            let bonus = if preferred { 20 } else { 0 };
            (remaining + bonus, m.clone())
        })
        .max_by_key(|e| e.0)
}

// Never forward a task to an unlisted provider or replay after a tool call,
// partial stream, cancellation or ambiguous transport failure.
pub async fn run(dir: &Path, spec: &str, prompt: &str, cancel: &Cancel) -> Result<String> {
    ensure!(!prompt.trim().is_empty(), "Задача пуста");
    let profile = agent::router::analyze_task_profile(prompt, None, false);
    let complex = profile.needs_reasoning || profile.complexity_score >= 6;
    let mut candidates = Vec::new();
    let mut reasons = Vec::new();
    for (id, model) in allowed(spec)? {
        let info = tokio::select! {
            biased;
            _=cancel.cancelled()=>bail!("Отменено"),
            info=inspect(dir,id)=>info,
        };
        match info {
            Ok(s) => {
                if let Some((score, model)) = pick(&s, model, complex) {
                    candidates.push((score, id, model, s));
                } else {
                    reasons.push(format!(
                        "{} · нет подтверждённой квоты или модели",
                        id.name()
                    ))
                }
            }
            Err(_) => reasons.push(format!("{} · проверка недоступна", id.name())),
        }
    }
    candidates.sort_by_key(|(score, ..)| std::cmp::Reverse(*score));
    for (_, id, model, info) in candidates {
        ensure!(!cancel.is_cancelled(), "Отменено");
        let text = match id {
            Id::Go => {
                let mut backend = OpenAiCompatBackend::new(go::BASE, model.clone(), None, true)?
                    .with_auth(ApiAuth::OpenCodeGo(dir.to_owned()));
                let messages = [serde_json::json!({"role":"user","content":prompt})];
                let reply = backend
                    .turn(&messages, &[], 1024, cancel, &mut |_| {})
                    .await;
                match reply {
                    Ok(out) => out.text,
                    Err(e) if e.is::<GoRateLimit>() => {
                        reasons.push("go · HTTP 429".into());
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            Id::Codex | Id::Agy => {
                let tmp = providers::CliTurnTempDir::new()?;
                let config = CodexCliConfig {
                    workspace: tmp.path.clone(),
                    prompt: prompt.into(),
                    policy: AgentPolicy::ReadOnly,
                    external_consent: true,
                    model: Some(model.clone()),
                };
                let gate = ApprovalGate::deny_all();
                let result = if id == Id::Codex {
                    providers::run_codex_cli(config, cancel, &gate, |_| {}).await
                } else {
                    providers::run_agy_cli(config, cancel, &gate, |_| {}).await
                };
                let result = match result {
                    Err(e) if e.is::<NoIncludedQuota>() => {
                        reasons.push(format!("{} · квота исчерпана", id.name()));
                        continue;
                    }
                    other => other?,
                };
                ensure!(
                    !result.blocked && !result.cancelled,
                    "Задача отменена или отклонена"
                );
                result.final_text
            }
        };
        ensure!(
            !cancel.is_cancelled() && !text.trim().is_empty(),
            "Нет завершённого ответа"
        );
        let skip = if reasons.is_empty() {
            String::new()
        } else {
            format!("{}\n", reasons.join("\n"))
        };
        return Ok(format!(
            "{skip}{} · {} · {}\n{}",
            id.source(),
            model,
            info.plan.as_deref().unwrap_or("тариф не указан"),
            text
        ));
    }
    bail!(
        "Нет доступного разрешённого провайдера. {}",
        reasons.join(", ")
    )
}

pub(crate) async fn guard_cli(
    provider: ProviderKind,
    bin: &Path,
    model: &str,
    data_dir: Option<&Path>,
    cancel: &Cancel,
) -> Result<()> {
    let id = match provider {
        ProviderKind::CodexCli => Id::Codex,
        ProviderKind::AgyCli => Id::Agy,
        _ => return Ok(()),
    };
    // The *_with_binary APIs support explicitly injected offline adapters.
    let selected = bin.canonicalize()?;
    let installed = providers::find_in_path(id.name()).and_then(|p| p.canonicalize().ok());
    if installed.as_deref() != Some(&selected) {
        ensure!(
            bin.file_name().is_none_or(|n| n != id.name())
                && selected.file_name().is_none_or(|n| n != id.name()),
            "Путь к CLI изменился. Запустите проверку подписки ещё раз"
        );
        return Ok(());
    }
    let dir = match data_dir {
        Some(dir) => dir.to_owned(),
        None => crate::storage::kaic_data_dir()?,
    };
    let info = tokio::select! {
        biased;
        _=cancel.cancelled()=>bail!("Отменено"),
        v=inspect(&dir,id)=>v?,
    };
    if info.connected == Some(true)
        && (info.included_usage == Some(false)
            || info.limits.iter().any(|w| w.remaining_percent == 0.0))
    {
        return Err(NoIncludedQuota.into());
    }
    ensure!(
        info.available(),
        "{} · квота не подтверждена. {}",
        id.source(),
        info.note
    );
    let auto = matches!(
        model,
        "codex-subscription-default" | "codex-auto" | "agy-subscription-default" | "agy-auto"
    );
    ensure!(
        (id == Id::Codex && auto) || info.models.iter().any(|m| m == model),
        "Для {} выберите точную модель из subscriptions models",
        id.name()
    );
    ensure!(!cancel.is_cancelled(), "Отменено");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fail_closed_allowlist_and_quota() {
        for bad in ["", "go,", "openai", "go,opencode-go", "codex/"] {
            assert!(allowed(bad).is_err())
        }
        let mut s = Snapshot {
            connected: Some(true),
            included_usage: Some(true),
            models: vec!["test-pro".into(), "test-flash".into()],
            limits: vec![super::super::Limit {
                name: "rolling".into(),
                remaining_percent: 73.,
                resets_at: None,
            }],
            ..Default::default()
        };
        assert_eq!(pick(&s, None, true).unwrap().1, "test-pro");
        assert_eq!(pick(&s, None, false).unwrap().1, "test-flash");
        assert!(pick(&s, Some("not-allowed"), false).is_none());
        s.limits[0].remaining_percent = 0.;
        assert!(pick(&s, None, false).is_none());
        s.limits.clear();
        assert!(pick(&s, None, false).is_none());
    }
}
