//! Metadata only. Codex owns login, its credential store and automatic renewal.
//! https://developers.openai.com/codex/app-server/
use super::{Limit, Snapshot};
use crate::agent::{providers, tools};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

pub(super) fn inspect() -> Result<Snapshot> {
    let binary = providers::find_in_path("codex")
        .filter(|p| p.is_absolute())
        .context("Официальный Codex CLI не найден в PATH")?;
    inspect_with(&binary, Duration::from_secs(12))
}

fn inspect_with(binary: &Path, timeout: Duration) -> Result<Snapshot> {
    let mut command = providers::subscription_command(providers::ProviderKind::CodexCli, binary);
    command
        .args([
            "app-server",
            "--listen",
            "stdio://",
            "--forced-login-method",
            "chatgpt",
            "-c",
            "model_provider='openai'",
        ])
        // A status query must not load this workspace's project settings.
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    // SAFETY: the callback performs only the platform's async-signal-safe syscall.
    unsafe { command.pre_exec(|| crate::platform::set_parent_death_signal()) };
    let mut child = command
        .spawn()
        .context("Не удалось запустить Codex app-server")?;
    let result = (|| {
        let stdin = child.stdin.take().context("Codex stdin")?;
        let stdout = child.stdout.take().context("Codex stdout")?;
        let (tx, rx) = mpsc::sync_channel(1);
        // Keep both blocking reads and writes off the caller's timeout path.
        let worker = std::thread::Builder::new()
            .name("codex-status".into())
            .spawn(move || {
                let _ = tx.send(query(BufReader::new(stdout), stdin));
            })?;
        let snapshot = rx
            .recv_timeout(timeout)
            .context("Codex app-server не ответил вовремя")?;
        let _ = worker.join();
        snapshot
    })();
    // Child is not reaped until here: the process-group id cannot be reused.
    tools::kill_process_group(child.id() as libc::pid_t, &mut child);
    result
}

fn query(mut input: impl BufRead, mut output: impl Write) -> Result<Snapshot> {
    let mut seq = 0u32;
    let mut call = |method: &str, params: Value| -> Result<Value> {
        seq += 1;
        if seq == 2 {
            writeln!(output, "{}", json!({"method":"initialized"}))?;
        }
        writeln!(
            output,
            "{}",
            json!({"method":method, "params":params, "id":seq})
        )?;
        output.flush()?;
        for _ in 0..64 {
            let mut line = Vec::new();
            input
                .by_ref()
                .take(2 * 1024 * 1024)
                .read_until(b'\n', &mut line)?;
            ensure!(
                line.last() == Some(&b'\n'),
                "Неполный или слишком большой ответ Codex"
            );
            let reply: Value = serde_json::from_slice(&line)
                .map_err(|_| anyhow::anyhow!("Некорректный JSON Codex"))?;
            // Ignore notifications. Never relay errors (which can include private data).
            if reply.get("method").is_none() && reply["id"].as_u64() == Some(seq as u64) {
                ensure!(reply["result"].is_object(), "Codex не подтвердил {method}");
                return Ok(reply);
            }
        }
        anyhow::bail!("Превышено число уведомлений Codex")
    };
    call(
        "initialize",
        json!({"clientInfo":{
            "name":"kaic", "title":"KAIC", "version":env!("CARGO_PKG_VERSION")
        }}),
    )?;
    let mut snapshot = Snapshot::default();
    {
        let account = call("account/read", json!({"refreshToken":false}))?;
        let account = &account["result"]["account"];
        snapshot.connected = Some(account["type"] == "chatgpt");
        if snapshot.connected != Some(true) {
            snapshot.note = "Требуется вход Codex через ChatGPT. API-ключ не используется.".into();
            return Ok(snapshot);
        }
        snapshot.plan = account["planType"]
            .as_str()
            .filter(|s| is_identifier(s))
            .map(String::from);
    }
    if let Ok(usage) = call("account/rateLimits/read", json!({})) {
        record_limits(&mut snapshot, &usage["result"]);
    } else {
        snapshot.note = "Codex не подтвердил лимиты подписки.".into();
    }
    let models = (|| -> Result<Vec<String>> {
        let mut models = Vec::new();
        let mut params = json!({"modelProvider":"openai","limit":100,"includeHidden":false});
        for _ in 0..8 {
            let page = call("model/list", params.clone())?;
            let result = &page["result"];
            for row in result["data"].as_array().context("Нет каталога Codex")? {
                if row["hidden"] != true
                    && let Some(id) = row["model"].as_str().filter(|s| is_identifier(s))
                    && !models.iter().any(|m| m == id)
                {
                    ensure!(models.len() < 800, "Слишком много моделей Codex");
                    models.push(id.to_owned());
                }
            }
            if result["nextCursor"].is_null() {
                return Ok(models);
            }
            let cursor = result["nextCursor"]
                .as_str()
                .context("Неизвестный курсор Codex")?;
            ensure!(cursor.len() <= 4096, "Слишком длинный курсор Codex");
            params["cursor"] = Value::String(cursor.into());
        }
        anyhow::bail!("Слишком много страниц Codex")
    })();
    snapshot.models = models.unwrap_or_default();
    if snapshot.models.is_empty() {
        snapshot.note.push_str(" Каталог Codex недоступен.");
    }
    Ok(snapshot)
}

fn is_identifier(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn record_limits(snapshot: &mut Snapshot, result: &Value) {
    // The top-level snapshot is the default Codex bucket. Other product
    // buckets, reset credits and balance are not ordinary inference quota.
    let limits = &result["rateLimits"];
    for field in ["primary", "secondary"] {
        let window = &limits[field];
        if let Some(used) = window["usedPercent"].as_f64().filter(|p| *p >= 0.0) {
            let duration = window["windowDurationMins"]
                .as_u64()
                .map(|mins| format!(" ({mins} мин)"))
                .unwrap_or_default();
            snapshot.limits.push(Limit {
                name: format!("Codex {field}{duration}"),
                remaining_percent: (100.0 - used).max(0.0),
                resets_at: window["resetsAt"].as_i64(),
            });
        }
    }
    // Never infer recovery from percentages, local time or available credits.
    let ordinary = result["ordinaryUsageAllowed"].as_bool();
    let blocked = limits["spendControlReached"] == true
        || !limits["rateLimitReachedType"].is_null()
        || snapshot.limits.iter().any(|w| w.remaining_percent == 0.0);
    let no_paid_balance =
        limits["credits"]["hasCredits"] == false && limits["credits"]["unlimited"] == false;
    // Workspace/usage-based and newly introduced plans may charge per request.
    let personal_plan = matches!(
        snapshot.plan.as_deref(),
        Some("free" | "go" | "plus" | "pro" | "prolite" | "promax")
    );
    snapshot.included_usage = match ordinary {
        _ if blocked => Some(false),
        Some(true) if !personal_plan || !no_paid_balance || snapshot.limits.is_empty() => None,
        allowed => allowed,
    };
    snapshot.note = match snapshot.included_usage {
        Some(true) => "Включённая квота ChatGPT подтверждена через Codex CLI.",
        Some(false) => "Codex не разрешил использование включённой квоты.",
        None => "Использование Codex без списания кредитов не подтверждено.",
    }
    .into();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_metadata_with_chatgpt_and_pagination() {
        let responses = [
            json!({"id":1,"result":{}}),
            json!({"method":"account/updated","params":{"email":"private@example.com"}}),
            json!({"id":2,"result":{"account":{"type":"chatgpt","planType":"plus","email":"private@example.com"}}}),
            json!({"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimits":{
                "credits":{"hasCredits":false,"unlimited":false},
                "primary":{"usedPercent":38,"windowDurationMins":300,"resetsAt":123},
                "secondary":{"usedPercent":7}}}}),
            json!({"id":4,"result":{"data":[{"model":"gpt-a"},{"model":"gpt-b","hidden":true}],"nextCursor":"page2"}}),
            json!({"id":5,"result":{"data":[{"model":"gpt-c"},{"model":"--secret"}]}}),
        ];
        let lines = responses
            .iter()
            .map(|r| format!("{r}\n"))
            .collect::<String>();
        let mut requests = Vec::new();
        let info = query(lines.as_bytes(), &mut requests).unwrap();
        assert_eq!(info.connected, Some(true));
        assert_eq!(info.plan.as_deref(), Some("plus"));
        assert_eq!(info.included_usage, Some(true));
        assert_eq!(info.limits[0].remaining_percent, 62.);
        assert_eq!(info.limits[0].resets_at, Some(123));
        assert_eq!(info.limits[1].remaining_percent, 93.);
        assert_eq!(info.models, ["gpt-a", "gpt-c"]);
        assert!(!format!("{info:?}").contains("private"));
        let frames: Vec<Value> = requests
            .as_slice()
            .lines()
            .map(|l| serde_json::from_str(&l.unwrap()).unwrap())
            .collect();
        let methods: Vec<_> = frames
            .iter()
            .map(|r| r["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "initialized",
                "account/read",
                "account/rateLimits/read",
                "model/list",
                "model/list"
            ]
        );
        assert_eq!(frames[2]["params"]["refreshToken"], false);
        assert_eq!(frames[5]["params"]["cursor"], "page2");
    }

    #[test]
    fn api_key_and_cli_errors_never_leak_or_admit_paid_usage() {
        let init = r#"{"id":1,"result":{}}"#;
        for account in [json!({"type":"apiKey"}), json!({"type":"gcp"}), Value::Null] {
            let input = format!("{init}\n{}\n", json!({"id":2,"result":{"account":account}}));
            let mut out = Vec::new();
            let info = query(input.as_bytes(), &mut out).unwrap();
            assert_eq!(info.connected, Some(false));
            assert_eq!(out.as_slice().lines().count(), 3);
        }
        let input = format!(
            "{init}\n{}\n",
            json!({"id":2,"error":{"message":"private"}})
        );
        assert!(
            !query(input.as_bytes(), Vec::new())
                .unwrap_err()
                .to_string()
                .contains("private")
        );
    }

    #[test]
    fn positive_percentage_alone_does_not_authorize_requests() {
        for (plan, ordinary, credits, used, expected) in [
            ("plus", None, false, 10, None),
            ("free", Some(false), false, 10, Some(false)),
            ("pro", Some(true), true, 10, None),
            ("go", Some(true), false, 100, Some(false)),
            ("enterprise_cbp_usage_based", Some(true), false, 10, None),
            ("unknown", Some(true), false, 10, None),
        ] {
            let usage = json!({"ordinaryUsageAllowed":ordinary,"rateLimits":{
                "credits":{"hasCredits":credits,"unlimited":false},"primary":{"usedPercent":used}
            }});
            let mut info = Snapshot {
                plan: Some(plan.into()),
                ..Default::default()
            };
            record_limits(&mut info, &usage);
            assert_eq!(info.included_usage, expected);
        }
    }

    #[test]
    fn stalled_app_server_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock-codex");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 20\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let start = std::time::Instant::now();
        let result = inspect_with(&script, Duration::from_millis(100));
        assert!(result.is_err() && start.elapsed() < Duration::from_secs(5));
    }
}
