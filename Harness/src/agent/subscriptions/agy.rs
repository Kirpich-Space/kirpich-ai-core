//! Метаданные Antigravity через официальный CLI. Никаких запросов к модели.
//! https://antigravity.google/docs/cli/commands/usage/
use super::{Limit, Snapshot};
use crate::agent::{providers, tools};
use crate::network::Cancel;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;

fn query(bin: &Path, args: &[&str], timeout: u64) -> Result<(Option<i32>, String)> {
    // Без настроек проекта, GEMINI_API_KEY, AGY_ADC_AUTH и любых API endpoints из окружения.
    let mut child = providers::subscription_command(providers::ProviderKind::AgyCli, bin)
        .current_dir("/")
        .env("NO_COLOR", "1")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .context("Не удалось запустить agy")?;
    const CAP: usize = 128 * 1024;
    let (status, raw, _) =
        tools::capture_check(&mut child, "agy", &Cancel::default(), timeout, CAP + 1)?;
    ensure!(raw.len() <= CAP, "Слишком большой ответ agy");
    let text = String::from_utf8(raw).map_err(|_| anyhow::anyhow!("Некорректный вывод agy"))?;
    Ok((status.code(), text))
}

pub(super) fn inspect() -> Result<Snapshot> {
    let bin = providers::find_in_path("agy")
        .filter(|p| p.is_absolute())
        .context("Не найден установленный agy по абсолютному пути")?;
    inspect_with(&bin)
}

fn inspect_with(bin: &Path) -> Result<Snapshot> {
    let (status, login) = query(bin, &["login", "--status"], 15)?;
    // Успех процесса сам по себе не подтверждает Google OAuth.
    let login = login.trim().trim_end_matches('.');
    if status != Some(0)
        || !login.starts_with("Signed in as ")
        || !login.ends_with("(Google OAuth)")
    {
        return Ok(Snapshot {
            // Exit 1 can also mean a transient failure to contact Google.
            connected: matches!(login, "Not signed in" | "Not logged in" | "Signed out")
                .then_some(false),
            note: "Вход Google OAuth в agy не подтверждён. Gemini API и Cloud не используются."
                .into(),
            ..Default::default()
        });
    }
    let mut snapshot = Snapshot {
        connected: Some(true),
        note: "Google OAuth через agy. Тариф не указан, включённая квота Gemini не подтверждена."
            .into(),
        ..Default::default()
    };
    if let Ok((Some(0), raw)) = query(bin, &["usage", "--json"], 15) {
        apply_limits(&mut snapshot, &raw);
    }
    if let Ok((Some(0), raw)) = query(bin, &["models"], 15) {
        // На Gemini Team сторонние модели могут оплачиваться отдельно.
        // Orchestrator сам выбирает другие модели для подзадач.
        snapshot.models = providers::parse_agy_models_output(&raw)
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| {
                id.starts_with("gemini-") && id.len() <= 100 && !id.contains("orchestrator")
            })
            .collect();
    }
    Ok(snapshot)
}

fn apply_limits(snapshot: &mut Snapshot, raw: &str) {
    let Ok(data) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    if data["status"] != "SUCCESS"
        || data["command"]["name"] != "usage"
        || data["num_turns"] != 0
        || data["usage"]["total_tokens"] != 0
    {
        return;
    }
    let Some(groups) = data["command"]["data"]["groups"].as_array() else {
        return;
    };
    let mut matches = groups.iter().filter(|g| g["name"] == "Gemini Models");
    let Some(group) = matches.next() else { return };
    let group_text = group.to_string().to_ascii_lowercase();
    if matches.next().is_some()
        || ["pay-as-you-go", "pay as you go", "payg", "metered"]
            .iter()
            .any(|label| group_text.contains(label))
    {
        return;
    }
    let Some(buckets) = group["buckets"].as_array() else {
        return;
    };
    let mut limits = Vec::new();
    for bucket in buckets {
        let Some(window @ ("5h" | "weekly")) = bucket["window"].as_str() else {
            return;
        };
        let Some(fraction) = bucket["remaining_fraction"]
            .as_f64()
            .filter(|x| (0.0..=1.0).contains(x))
        else {
            return;
        };
        let name = format!("Gemini {window}");
        if limits.iter().any(|l: &Limit| l.name == name) {
            return;
        }
        limits.push(Limit {
            name,
            remaining_percent: fraction * 100.0,
            resets_at: bucket["reset_time"].as_str().and_then(utc_seconds),
        });
    }
    // https://antigravity.google/docs/plans/?tab=cli
    // Для Workspace PAYG вместо недельной и пятичасовой квот отображается карточка оплаты.
    if limits.len() == 2 {
        snapshot.included_usage = Some(true);
        snapshot.note =
            "Google OAuth, квота Gemini по agy usage. Название тарифа CLI не сообщает.".into();
    }
    snapshot.limits = limits;
}

// agy 1.6.4 выдаёт UTC YYYY-MM-DDTHH:MM:SSZ или пропускает reset_time.
fn utc_seconds(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|ts| ts.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_confirmed_google_oauth_can_query_included_limits() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("agy");
        std::fs::write(&bin, r#"#!/bin/sh
case "$*" in
'login --status') echo 'Signed in as secret@example.test (Google OAuth).' ;;
'usage --json') echo '{"status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.84,"reset_time":"2024-02-29T00:00:00Z"},{"window":"5h","remaining_fraction":0}]}]}}}' ;;
'models') printf 'gemini-4-neon-low\tNeon\ngemini-pro-orchestrator\tAuto\nclaude-x\tClaude\n' ;;
*) exit 7 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let s = inspect_with(&bin).unwrap();
        assert_eq!(s.connected, Some(true));
        assert_eq!(s.included_usage, Some(true));
        assert_eq!(s.models, ["gemini-4-neon-low"]);
        assert_eq!(s.limits[0].remaining_percent, 84.0);
        assert_eq!(s.limits[0].resets_at, Some(1709164800));
        assert_eq!(s.limits[1].remaining_percent, 0.0);
        assert_eq!(s.limits[1].resets_at, None);
        assert!(!serde_json::to_string(&s).unwrap().contains("secret@"));
        std::fs::write(&bin, "#!/bin/sh\necho 'Signed in with Gemini API key'\n").unwrap();
        let s = inspect_with(&bin).unwrap();
        assert_ne!(s.connected, Some(true));
        assert!(s.models.is_empty());
        std::fs::write(&bin, "#!/bin/sh\nexit 1\n").unwrap();
        assert_eq!(inspect_with(&bin).unwrap().connected, None);
    }

    #[test]
    fn unknown_or_metered_does_not_grant_a_quota() {
        for marker in ["pay-as-you-go", "PAYG", "metered"] {
            let raw = serde_json::json!({"status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},
               "command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","description":marker,
               "buckets":[{"window":"weekly","remaining_fraction":1},{"window":"5h","remaining_fraction":1}]}]}}});
            let mut s = Snapshot::default();
            apply_limits(&mut s, &raw.to_string());
            assert!(s.limits.is_empty());
            assert_ne!(s.included_usage, Some(true));
        }
        assert_eq!(utc_seconds("2023-02-29T00:00:00Z"), None);
    }
}
