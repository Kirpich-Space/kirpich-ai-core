//! Мультиканальный Gateway KAIC (аналог `hermes gateway` + нативные сервисы Artix Runit / OpenRC / FreeBSD `rc.d` / systemd).
//!
//! Секреты (токены ботов/вебхуков) НИКОГДА не хранятся в `gateway.json` — только имя переменной окружения (`secret_env`),
//! значение читается из env процесса или приватного `<data_dir>/.env` (`chmod 0600`).

use crate::agent::cloud_providers::read_dotenv;
use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    Telegram,
    Discord,
    Slack,
    Matrix,
    Webhook,
}

impl ChannelKind {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "telegram" | "tg" => Ok(Self::Telegram),
            "discord" => Ok(Self::Discord),
            "slack" => Ok(Self::Slack),
            "matrix" => Ok(Self::Matrix),
            "webhook" | "http" => Ok(Self::Webhook),
            other => bail!(
                "Неизвестный тип канала `{other}` (доступны: telegram, discord, slack, matrix, webhook)"
            ),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Slack => "slack",
            Self::Matrix => "matrix",
            Self::Webhook => "webhook",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelConfig {
    pub id: String,
    pub kind: ChannelKind,
    /// Для Webhook/Discord/Slack — URL; для Telegram — chat_id; для Matrix — `<homeserver>|<room_id>`.
    pub target: String,
    /// Имя переменной окружения (из env или `.env`), значение самого токена здесь не хранится.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub allow_from: Vec<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GatewayConfig {
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
}

pub fn validate_channel_id(raw: &str) -> Result<&str> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 40
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("ID канала должен содержать 1..40 символов [a-zA-Z0-9_-]: «{raw}»");
    }
    Ok(s)
}

impl GatewayConfig {
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        storage::load_json(path)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        storage::save_json(path, self)
    }

    pub fn add_channel(&mut self, cfg: ChannelConfig) -> Result<()> {
        let _ = validate_channel_id(&cfg.id)?;
        if cfg.target.trim().is_empty() {
            bail!("target канала `{}` не может быть пустым", cfg.id);
        }
        self.channels.retain(|c| c.id != cfg.id);
        self.channels.push(cfg);
        self.channels.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(())
    }

    pub fn remove_channel(&mut self, id: &str) -> bool {
        let before = self.channels.len();
        self.channels.retain(|c| c.id != id);
        self.channels.len() != before
    }

    pub fn get(&self, id: &str) -> Option<&ChannelConfig> {
        self.channels.iter().find(|c| c.id == id)
    }
}

fn resolve_secret(env_name: &str, data_dir: &Path) -> Option<String> {
    if let Ok(v) = std::env::var(env_name)
        && !v.trim().is_empty()
    {
        return Some(v.trim().to_string());
    }
    read_dotenv(data_dir)
        .get(env_name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn clip_utf8(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub async fn send_channel_message(
    channel: &ChannelConfig,
    data_dir: &Path,
    text: &str,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()?;
    let secret = channel
        .secret_env
        .as_deref()
        .and_then(|name| resolve_secret(name, data_dir));

    match channel.kind {
        ChannelKind::Webhook => {
            let mut req = client.post(channel.target.trim()).json(&json!({
                "source": "kaic",
                "channel": channel.id,
                "text": text,
            }));
            if let Some(tok) = secret {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await?;
            let status = resp.status();
            if !status.is_success() {
                bail!("Webhook `{}` вернул HTTP {status}", channel.id);
            }
            Ok(format!("webhook HTTP {status}"))
        }
        ChannelKind::Discord => {
            let payload = json!({ "content": clip_utf8(text, 2000) });
            let resp = client
                .post(channel.target.trim())
                .json(&payload)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                bail!("Discord `{}` вернул HTTP {status}", channel.id);
            }
            Ok(format!("discord HTTP {status}"))
        }
        ChannelKind::Slack => {
            let mut req = client.post(channel.target.trim()).json(&json!({
                "text": clip_utf8(text, 3500)
            }));
            if let Some(tok) = secret {
                req = req.bearer_auth(tok);
            }
            let resp = req.send().await?;
            let status = resp.status();
            if !status.is_success() {
                bail!("Slack `{}` вернул HTTP {status}", channel.id);
            }
            Ok(format!("slack HTTP {status}"))
        }
        ChannelKind::Telegram => {
            let env_name = channel
                .secret_env
                .as_deref()
                .unwrap_or("TELEGRAM_BOT_TOKEN");
            let token = secret.or_else(|| resolve_secret(env_name, data_dir)).ok_or_else(|| {
                anyhow::anyhow!("Не задан токен Telegram в `{env_name}` (добавьте через `kaic auth key {env_name} <token>`)")
            })?;
            let url = format!("https://api.telegram.org/bot{token}/sendMessage");
            let resp = client
                .post(url)
                .json(&json!({
                    "chat_id": channel.target.trim(),
                    "text": clip_utf8(text, 4000),
                }))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                bail!("Telegram `{}` вернул HTTP {status}", channel.id);
            }
            Ok(format!("telegram HTTP {status}"))
        }
        ChannelKind::Matrix => {
            let (homeserver, room_id) = channel
                .target
                .split_once('|')
                .context("Для Matrix target должен быть `<homeserver_url>|<room_id>`")?;
            let env_name = channel
                .secret_env
                .as_deref()
                .unwrap_or("MATRIX_ACCESS_TOKEN");
            let token = secret
                .or_else(|| resolve_secret(env_name, data_dir))
                .ok_or_else(|| anyhow::anyhow!("Не задан токен Matrix в `{env_name}`"))?;
            let txn = Uuid::new_v4();
            let encoded_room = room_id.trim().replace('!', "%21").replace(':', "%3A");
            let url = format!(
                "{}/_matrix/client/v3/rooms/{encoded_room}/send/m.room.message/{txn}",
                homeserver.trim().trim_end_matches('/')
            );
            let resp = client
                .put(url)
                .bearer_auth(token)
                .json(&json!({ "msgtype": "m.text", "body": text }))
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                bail!("Matrix `{}` вернул HTTP {status}", channel.id);
            }
            Ok(format!("matrix HTTP {status}"))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitSystem {
    Runit,
    OpenRc,
    FreeBsdRc,
    Systemd,
}

impl InitSystem {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "runit" | "artix" | "void" => Ok(Self::Runit),
            "openrc" | "alpine" => Ok(Self::OpenRc),
            "freebsd-rc" | "freebsd" | "rc.d" => Ok(Self::FreeBsdRc),
            "systemd" => Ok(Self::Systemd),
            other => bail!(
                "Неизвестная система инициализации `{other}` (доступны: runit, openrc, freebsd-rc, systemd)"
            ),
        }
    }
}

/// Генерирует нативный сервис для фонового `kaic gateway run` (Artix Runit в приоритете!).
pub fn render_gateway_service_script(
    init: InitSystem,
    kaic_bin: &Path,
    profile: &str,
    workspace: &Path,
    listen_addr: &str,
) -> String {
    let bin = kaic_bin.display();
    let ws = workspace.display();
    match init {
        InitSystem::Runit => format!(
            "# --- /etc/sv/kaic-gateway/run (Artix / Void Linux runit) ---\n\
             #!/bin/sh\n\
             exec 2>&1\n\
             export KAIC_GATEWAY_LISTEN=\"{listen_addr}\"\n\
             exec \"{bin}\" --profile \"{profile}\" gateway run --listen \"{listen_addr}\" -C \"{ws}\"\n\
             \n\
             # --- /etc/sv/kaic-gateway/log/run ---\n\
             #!/bin/sh\n\
             mkdir -p ./main\n\
             exec svlogd -tt ./main\n"
        ),
        InitSystem::OpenRc => format!(
            "#!/sbin/openrc-run\n\
             name=\"kaic-gateway\"\n\
             description=\"KAIC Gateway ({profile})\"\n\
             command=\"{bin}\"\n\
             command_args=\"--profile {profile} gateway run --listen {listen_addr} -C {ws}\"\n\
             command_background=true\n\
             pidfile=\"/run/${{RC_SVCNAME}}.pid\"\n\
             depend() {{\n\
                 need net\n\
             }}\n"
        ),
        InitSystem::FreeBsdRc => format!(
            "#!/bin/sh\n\
             # PROVIDE: kaic_gateway\n\
             # REQUIRE: NETWORKING\n\
             # KEYWORD: shutdown\n\
             . /etc/rc.subr\n\
             name=\"kaic_gateway\"\n\
             rcvar=\"kaic_gateway_enable\"\n\
             command=\"{bin}\"\n\
             command_args=\"--profile {profile} gateway run --listen {listen_addr} -C {ws}\"\n\
             load_rc_config $name\n\
             run_rc_command \"$1\"\n"
        ),
        InitSystem::Systemd => format!(
            "[Unit]\n\
             Description=KAIC Gateway ({profile})\n\
             After=network.target\n\
             \n\
             [Service]\n\
             ExecStart=\"{bin}\" --profile {profile} gateway run --listen {listen_addr} -C \"{ws}\"\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             \n\
             [Install]\n\
             WantedBy=default.target\n"
        ),
    }
}

/// Локальный HTTP-шлюз KAIC (`GET /health`, `POST /message` с проверкой `KAIC_GATEWAY_TOKEN`).
pub async fn run_gateway_http_server(
    listen_addr: &str,
    token: &str,
    on_message: impl Fn(String) -> Result<String> + Send + Sync + 'static,
) -> Result<()> {
    run_gateway_http_server_with_triggers(listen_addr, token, on_message, |id, _body| {
        bail!("Webhook-триггер автоматизации `{id}` не настроен")
    })
    .await
}

/// Расширенный HTTP-шлюз KAIC с поддержкой `POST /v1/automations/<id>/trigger`.
pub async fn run_gateway_http_server_with_triggers(
    listen_addr: &str,
    token: &str,
    on_message: impl Fn(String) -> Result<String> + Send + Sync + 'static,
    on_automation_trigger: impl Fn(String, String) -> Result<String> + Send + Sync + 'static,
) -> Result<()> {
    if token.trim().len() < 16 {
        bail!("KAIC_GATEWAY_TOKEN должен содержать минимум 16 символов");
    }
    let listener = TcpListener::bind(listen_addr)
        .await
        .with_context(|| format!("Не удалось открыть порт gateway {listen_addr}"))?;
    let expected = format!("Bearer {}", token.trim());
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = [0u8; 65_536];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            continue;
        }
        let raw = String::from_utf8_lossy(&buf[..n]);
        let mut lines = raw.lines();
        let first = lines.next().unwrap_or("");
        let mut parts = first.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("");
        if method == "GET" && path == "/health" {
            let body = r#"{"ok":true,"service":"kaic-gateway"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            continue;
        }
        let auth_ok = raw.lines().any(|l| {
            l.to_ascii_lowercase().starts_with("authorization:")
                && l.split_once(':').is_some_and(|(_, v)| v.trim() == expected)
        });
        if !auth_ok {
            let body = r#"{"error":"unauthorized"}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            continue;
        }
        if method == "POST" && path == "/message" {
            let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("");
            let text = serde_json::from_str::<Value>(body_str)
                .ok()
                .and_then(|v| v["text"].as_str().map(String::from))
                .unwrap_or_default();
            let (status, payload) = match on_message(text) {
                Ok(reply) => ("200 OK", json!({ "ok": true, "reply": reply })),
                Err(e) => (
                    "500 Internal Server Error",
                    json!({ "ok": false, "error": format!("{e:#}") }),
                ),
            };
            let body = serde_json::to_string(&payload)?;
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            continue;
        }
        if method == "POST"
            && let Some(rest) = path.strip_prefix("/v1/automations/")
            && let Some(task_id) = rest.strip_suffix("/trigger")
            && !task_id.is_empty()
        {
            let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
            let (status, payload) = match on_automation_trigger(task_id.to_string(), body_str) {
                Ok(summary) => (
                    "200 OK",
                    json!({ "ok": true, "task_id": task_id, "summary": summary }),
                ),
                Err(e) => (
                    "500 Internal Server Error",
                    json!({ "ok": false, "task_id": task_id, "error": format!("{e:#}") }),
                ),
            };
            let body = serde_json::to_string(&payload)?;
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            continue;
        }
        let body = r#"{"error":"not_found"}"#;
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gateway_delivers_webhook_discord_and_slack_to_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                seen.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            seen
        });

        let url = format!("http://127.0.0.1:{port}/hook");
        for (id, kind) in [
            ("wh", ChannelKind::Webhook),
            ("dc", ChannelKind::Discord),
            ("sl", ChannelKind::Slack),
        ] {
            let ch = ChannelConfig {
                id: id.into(),
                kind,
                target: url.clone(),
                secret_env: None,
                profile: None,
                enabled: true,
                allow_from: vec![],
            };
            let res = send_channel_message(&ch, dir.path(), "KAIC ping")
                .await
                .unwrap();
            assert!(res.contains("200"));
        }

        let seen = srv.await.unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().any(|s| s.contains("\"text\":\"KAIC ping\"")));
        assert!(seen.iter().any(|s| s.contains("\"content\":\"KAIC ping\"")));
    }

    #[test]
    fn service_scripts_generate_cleanly_for_runit_openrc_freebsd_and_systemd() {
        let bin = Path::new("/home/user/.local/bin/kaic");
        let ws = Path::new("/home/user/proj");
        let runit =
            render_gateway_service_script(InitSystem::Runit, bin, "default", ws, "127.0.0.1:8787");
        assert!(runit.contains("svlogd -tt ./main"));
        assert!(!runit.contains("systemctl"));
        let openrc =
            render_gateway_service_script(InitSystem::OpenRc, bin, "work", ws, "127.0.0.1:8787");
        assert!(openrc.contains("openrc-run"));
        let bsd =
            render_gateway_service_script(InitSystem::FreeBsdRc, bin, "work", ws, "127.0.0.1:8787");
        assert!(bsd.contains("rc.subr"));
        let sysd =
            render_gateway_service_script(InitSystem::Systemd, bin, "work", ws, "127.0.0.1:8787");
        assert!(sysd.contains("ExecStart="));
    }

    #[tokio::test]
    async fn gateway_webhook_automation_trigger_requires_bearer_auth() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let addr = format!("127.0.0.1:{port}");
        let addr_srv = addr.clone();
        let token = "kaic_test_gateway_token_123456";
        let srv = tokio::spawn(async move {
            let _ = run_gateway_http_server_with_triggers(
                &addr_srv,
                token,
                |m| Ok(format!("echo:{m}")),
                |id, body| Ok(format!("triggered:{id}:{}", body.len())),
            )
            .await;
        });
        tokio::time::sleep(Duration::from_millis(80)).await;

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{addr}/v1/automations/daily-brief/trigger");
        let unauth = client.post(&url).body("{}").send().await.unwrap();
        assert_eq!(unauth.status().as_u16(), 401);

        let ok = client
            .post(&url)
            .bearer_auth(token)
            .body(r#"{"force":true}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status().as_u16(), 200);
        let val: Value = ok.json().await.unwrap();
        assert_eq!(val["ok"], true);
        assert_eq!(val["task_id"], "daily-brief");
        assert!(
            val["summary"]
                .as_str()
                .unwrap()
                .starts_with("triggered:daily-brief:")
        );
        srv.abort();
    }
}
