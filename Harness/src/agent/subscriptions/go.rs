//! https://opencode.ai/docs/console/go/ — no Console session or payment APIs.
use super::{Id, Limit, Snapshot, binding};
use crate::{agent::cloud_providers, kaic::Secret};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{path::Path, time::Duration};

pub const BASE: &str = "https://opencode.ai/inference/go/openai/v1";
pub const MODELS: &str = "https://opencode.ai/inference/go/v1/models";
const USAGE: &str = "https://opencode.ai/inference/go/v1/usage";
pub const CLIENT: &str = concat!("KAIC/", env!("CARGO_PKG_VERSION"));

pub fn pinned(endpoint: &str) -> bool {
    endpoint.trim_end_matches('/') == BASE
}

fn meter(body: &Value, balance_off: bool) -> Result<Snapshot> {
    let mut limits = Vec::new();
    let mut ok = true;
    for name in ["rolling", "weekly", "monthly"] {
        let v = &body["usage"][name];
        let used = v["percent"]
            .as_u64()
            .filter(|n| *n <= 100)
            .context("Нет корректного процента Go")?;
        let status = v["status"].as_str().context("Нет статуса Go")?;
        ensure!(
            matches!(status, "ok" | "rate-limited"),
            "Неизвестный статус Go"
        );
        let timestamp = chrono::DateTime::parse_from_rfc3339(
            v["resetsAt"].as_str().context("Нет времени сброса Go")?,
        )
        .context("Некорректное время Go")?
        .timestamp();
        ok &= status == "ok" && used < 100;
        limits.push(Limit {
            name: name.to_string(),
            remaining_percent: (100 - used) as f64,
            resets_at: Some(timestamp),
        });
    }
    Ok(Snapshot {
        connected: Some(true),
        plan: Some("Go · доступ по ключу подтверждён".into()),
        limits,
        included_usage: Some(ok && balance_off),
        note: if !ok {
            "Общий лимит Go исчерпан."
        } else if balance_off {
            "Отключение Use balance подтверждено пользователем. API не сообщает эту настройку."
        } else {
            "Только просмотр. Для inference подтвердите отключение Use balance в connect go."
        }
        .into(),
        ..Default::default()
    })
}

async fn usage(endpoint: &str, key: &Secret, balance_off: bool) -> Result<Snapshot> {
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(CLIENT)
        .timeout(Duration::from_secs(12))
        .build()?;
    let mut response = http
        .get(endpoint)
        .bearer_auth(key.expose())
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Go usage недоступен"))?;
    let reason = match response.status().as_u16() {
        200 => None,
        401 => Some("Go отклонил API-ключ"),
        403 => Some("Подписка Go не покрывает этот ключ"),
        429 => return Err(super::GoRateLimit.into()),
        _ => bail!("Не удалось подтвердить подписку Go"),
    };
    if let Some(reason) = reason {
        return Ok(Snapshot {
            connected: Some(false),
            note: reason.into(),
            ..Default::default()
        });
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            buf.len() + chunk.len() <= 65536,
            "Слишком большой ответ Go usage"
        );
        buf.extend_from_slice(&chunk);
    }
    let body =
        serde_json::from_slice(&buf).map_err(|_| anyhow::anyhow!("Неверный ответ Go usage"))?;
    meter(&body, balance_off)
}

pub(super) async fn inspect(key: &Secret, balance_off: bool) -> Result<Snapshot> {
    let mut info = usage(USAGE, key, balance_off).await?;
    if info.connected != Some(true) {
        return Ok(info);
    }
    info.models = models(key).await?;
    if info.models.is_empty() {
        info.note.push_str(" Каталог Go недоступен.");
    }
    Ok(info)
}

pub(super) async fn models(key: &Secret) -> Result<Vec<String>> {
    let preset = cloud_providers::find_cloud_provider("opencode-go").context("Нет профиля Go")?;
    Ok(cloud_providers::fetch_cloud_provider_models(preset, key)
        .await
        .into_iter()
        .map(|m| m.model_id)
        .collect())
}

pub(crate) async fn checked_key(dir: &Path, model: &str) -> Result<Secret> {
    let b = binding(dir, Id::Go)?.context("Выполните kaic subscriptions connect go")?;
    ensure!(
        b.enabled && b.balance_off,
        "Go отключён или не подтверждено отключение Use balance"
    );
    let key = Secret::new(b.go_key.context("Нет ключа Go")?);
    let status = inspect(&key, true).await?;
    if status.connected == Some(true) && status.included_usage == Some(false) {
        return Err(super::GoRateLimit.into());
    }
    ensure!(status.available(), "{}", status.note);
    ensure!(
        status.models.iter().any(|m| m == model),
        "Модель недоступна по подписке Go"
    );
    let current = binding(dir, Id::Go)?.context("Подключение изменилось")?;
    ensure!(
        current.enabled && current.balance_off && current.go_key.as_deref() == Some(key.expose()),
        "Подключение Go изменилось"
    );
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn all_windows_and_no_overage_are_mandatory() {
        let w = json!({"status":"ok","percent":31,"resetsAt":"2026-11-21T15:00:00.000Z"});
        let mut data = json!({"usage":{"rolling":w,"weekly":w,"monthly":w}});
        assert!(!meter(&data, false).unwrap().available());
        let s = meter(&data, true).unwrap();
        assert!(s.available());
        assert_eq!(s.limits[0].remaining_percent, 69.);
        data["usage"]["weekly"]["status"] = json!("rate-limited");
        assert!(!meter(&data, true).unwrap().available());
        data["usage"]["weekly"] = Value::Null;
        assert!(meter(&data, true).is_err());
    }
    #[tokio::test]
    async fn usage_checks_bearer_auth_and_never_redirects_or_echoes_errors() {
        use std::io::{BufRead, BufReader, Write};
        for code in [401, 403, 429, 302] {
            let sock = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/v1/usage", sock.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut client, _) = sock.accept().unwrap();
                let mut lines = BufReader::new(&client).lines().map_while(Result::ok);
                assert!(lines.next().unwrap().starts_with("GET /v1/usage "));
                let headers = lines
                    .take_while(|l| !l.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .to_lowercase();
                assert!(headers.contains("authorization: bearer fixture-key"));
                assert!(headers.contains("user-agent: kaic/"));
                write!(client,"HTTP/1.1 {code} Test\r\nLocation: /wrong\r\nConnection: close\r\n\r\nfixture-key").unwrap();
            });
            let r = usage(&url, &Secret::new("fixture-key".into()), true).await;
            server.join().unwrap();
            assert!(!format!("{r:?}").contains("fixture-key"));
            match code {
                401 | 403 => assert_eq!(r.unwrap().connected, Some(false)),
                429 => assert!(r.unwrap_err().is::<super::super::GoRateLimit>()),
                _ => assert!(r.is_err()),
            }
        }
    }

    #[test]
    fn pin_origin_and_path() {
        assert!(pinned(BASE));
        for url in [
            "https://opencode.ai/zen/v1",
            "https://opencode.ai/inference/v1",
            "https://opencode.ai.evil.invalid/inference/go/openai/v1",
            "https://opencode.ai/inference/go/openai/v1?x=1",
        ] {
            assert!(!pinned(url));
            assert!(cloud_providers::preset_for_endpoint(url).is_none());
        }
    }
}
