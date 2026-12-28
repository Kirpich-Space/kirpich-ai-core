//! Account metadata and opt-in subscription routing. CLI agents own their OAuth.
mod agy;
mod codex;
pub(crate) mod go;
mod routing;
use crate::{kaic::Secret, network::Cancel};
use anyhow::{Context, Result, bail, ensure};
pub use routing::run;
pub(crate) use routing::{GoRateLimit, guard_cli};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Id {
    Go,
    Codex,
    Agy,
}

impl Id {
    pub const ALL: [Self; 3] = [Self::Go, Self::Codex, Self::Agy];
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "go" | "opencode-go" => Ok(Self::Go),
            "codex" | "chatgpt" => Ok(Self::Codex),
            "agy" | "antigravity" => Ok(Self::Agy),
            _ => bail!("Выберите go, codex или agy"),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Go => "go",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }
    pub fn source(self) -> &'static str {
        match self {
            Self::Go => "OpenCode Go · прямой API",
            Self::Codex => "ChatGPT · делегирование Codex CLI",
            Self::Agy => "Antigravity · делегирование agy",
        }
    }
    fn path(self, dir: &Path) -> PathBuf {
        dir.join(format!("subscription-{}.json", self.name()))
    }
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct Limit {
    pub name: String,
    pub remaining_percent: f64,
    pub resets_at: Option<i64>,
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct Snapshot {
    pub connected: Option<bool>,
    pub plan: Option<String>,
    pub limits: Vec<Limit>,
    pub models: Vec<String>,
    pub included_usage: Option<bool>,
    pub note: String,
}

impl Snapshot {
    pub fn available(&self) -> bool {
        self.connected == Some(true)
            && self.included_usage == Some(true)
            && !self.limits.is_empty()
            && self
                .limits
                .iter()
                .all(|l| l.remaining_percent > 0.0 && l.remaining_percent <= 100.0)
    }
    pub fn render(&self, id: Id, action: &str) -> String {
        let auth = match self.connected {
            Some(true) => "вход подтверждён",
            Some(false) => "не подключено",
            None => "статус неизвестен",
        };
        let mut lines = vec![format!(
            "{} · {auth} · {}",
            id.source(),
            self.plan.as_deref().unwrap_or("тариф не указан")
        )];
        if !self.note.is_empty() {
            lines.push(self.note.clone())
        }
        if action == "models" {
            lines.push(format!(
                "Модели ({})  {}",
                self.models.len(),
                self.models.join(", ")
            ));
        } else {
            for l in &self.limits {
                let t = l
                    .resets_at
                    .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0))
                    .map(|d| {
                        let time = d.format("%F %R UTC").to_string();
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default();
                        if d.timestamp() <= now.as_secs() as i64 {
                            format!("{time} (прошедшее время по данным провайдера)")
                        } else {
                            time
                        }
                    })
                    .unwrap_or_else(|| "неизвестно".into());
                lines.push(format!(
                    "{} · осталось {:.2}% · сброс {t}",
                    l.name, l.remaining_percent
                ));
            }
        }
        lines.join("\n")
    }
}

// One file per provider. Disconnecting a CLI never signs the user out of other clients.
#[derive(Serialize, Deserialize)]
struct Binding {
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    go_key: Option<String>,
    #[serde(default)]
    balance_off: bool,
}

fn binding(dir: &Path, id: Id) -> Result<Option<Binding>> {
    let path = id.path(dir);
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("Не удалось безопасно открыть подключение"),
    };
    let m = file.metadata()?;
    // SAFETY: geteuid has no preconditions and returns the effective local uid.
    ensure!(
        m.is_file()
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o077 == 0
            && m.nlink() == 1
            && m.len() <= 16384,
        "Проверьте владельца и права 0600 файла подключения"
    );
    let mut buf = Vec::new();
    (&mut file).take(16385).read_to_end(&mut buf)?;
    Ok(Some(serde_json::from_slice(&buf).map_err(|_| {
        anyhow::anyhow!("Повреждены данные подключения")
    })?))
}

fn save(dir: &Path, id: Id, b: &Binding) -> Result<()> {
    super::oauth::write_json_0600(&id.path(dir), b)
}

pub fn disconnect(dir: &Path, id: Id) -> Result<()> {
    save(
        dir,
        id,
        &Binding {
            enabled: false,
            go_key: None,
            balance_off: false,
        },
    )
}

pub(crate) fn go_key(dir: &Path) -> Option<Secret> {
    binding(dir, Id::Go)
        .ok()
        .flatten()
        .filter(|b| b.enabled)?
        .go_key
        .map(Secret::new)
}

async fn inspect_cli(id: Id) -> Result<Snapshot> {
    tokio::task::spawn_blocking(move || match id {
        Id::Codex => codex::inspect(),
        Id::Agy => agy::inspect(),
        Id::Go => unreachable!(),
    })
    .await
    .context("Ошибка процесса проверки CLI")?
}

pub async fn inspect(dir: &Path, id: Id) -> Result<Snapshot> {
    let state = binding(dir, id)?;
    if state.as_ref().is_some_and(|s| !s.enabled) {
        return Ok(Snapshot {
            connected: Some(false),
            note: "Отключено в KAIC".into(),
            ..Default::default()
        });
    }
    if id == Id::Go {
        let Some(b) = state else {
            return Ok(Snapshot {
                connected: Some(false),
                note: "Нужен персональный API-ключ OpenCode Go".into(),
                ..Default::default()
            });
        };
        return go::inspect(
            &Secret::new(b.go_key.context("Ключ не найден")?),
            b.balance_off,
        )
        .await;
    }
    inspect_cli(id).await
}

async fn connect(
    dir: &Path,
    id: Id,
    key: Option<Secret>,
    balance_off: bool,
    cancel: &Cancel,
) -> Result<Snapshot> {
    let info = if id == Id::Go {
        let key = key
            .as_ref()
            .context("Введите персональный ключ Go в скрытом поле")?;
        ensure!(
            (1..=4096).contains(&key.expose().len())
                && key.expose().bytes().all(|b| b.is_ascii_graphic()),
            "Недопустимый формат ключа"
        );
        go::inspect(key, balance_off).await?
    } else {
        ensure!(key.is_none(), "Вход выполняет официальный CLI");
        inspect_cli(id).await?
    };
    ensure!(
        info.connected == Some(true),
        "Вход не подтверждён. {}",
        info.note
    );
    ensure!(!cancel.is_cancelled(), "Отменено");
    save(
        dir,
        id,
        &Binding {
            enabled: true,
            go_key: key.map(|k| k.expose().to_owned()),
            balance_off: id == Id::Go && balance_off,
        },
    )?;
    Ok(info)
}

pub async fn command(
    dir: &Path,
    args: &[String],
    key: Option<Secret>,
    cancel: &Cancel,
) -> Result<String> {
    ensure!(!cancel.is_cancelled(), "Отменено");
    let action = args.first().map(String::as_str).unwrap_or("status");
    if action == "run" {
        ensure!(
            args.len() >= 3,
            "run <go,codex,agy или id/model> <текст задачи>"
        );
        return run(dir, &args[1], &args[2..].join(" "), cancel).await;
    }
    ensure!(
        matches!(
            action,
            "connect" | "disconnect" | "usage" | "models" | "status"
        ),
        "Команды: connect, status, models, usage, disconnect, run"
    );
    let id = args.get(1).map(|s| Id::parse(s)).transpose()?;
    let off = args.get(2).is_some_and(|s| s == "--balance-off");
    ensure!(
        args.len() <= 2 || (args.len() == 3 && action == "connect" && id == Some(Id::Go) && off),
        "Не передавайте ключ аргументом. Используйте connect go"
    );
    let operation = async {
        match action {
            "connect" => {
                let id = id.context("Выберите провайдера")?;
                Ok(connect(dir, id, key, off, cancel).await?.render(id, action))
            }
            "disconnect" => {
                let id = id.context("Выберите провайдера")?;
                disconnect(dir, id)?;
                Ok(format!(
                    "{} отключён локально. Подписка не изменена.",
                    id.name()
                ))
            }
            _ => {
                if let Some(id) = id {
                    let mut info = inspect(dir, id).await?;
                    if id == Id::Go && action == "models" && binding(dir, id)?.is_none() {
                        info.models = go::models(&Secret::default()).await?;
                        info.note =
                            "Общедоступный каталог Go. Персональный доступ не проверен.".into();
                    }
                    return Ok(info.render(id, action));
                }
                let mut rows = Vec::new();
                for id in Id::ALL {
                    if cancel.is_cancelled() {
                        bail!("Отменено")
                    }
                    rows.push(match inspect(dir, id).await {
                        Ok(s) => s.render(id, action),
                        Err(_) => format!("{} · данные недоступны", id.source()),
                    })
                }
                Ok(rows.join("\n\n"))
            }
        }
    };
    tokio::select! {
        biased;
        _=cancel.cancelled()=>bail!("Отменено"),
        result=operation=>result,
    }
}

pub fn login_command(provider: super::ProviderKind, binary: &Path) -> std::process::Command {
    super::providers::subscription_command(provider, binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn private_binding_disconnect_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = Id::Go.path(dir);
        save(
            dir,
            Id::Go,
            &Binding {
                enabled: true,
                go_key: Some("fixture-private-value".into()),
                balance_off: false,
            },
        )
        .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        for f in [
            "subscription-go.json",
            "oauth-tokens.json",
            "oauth-clients.json",
            ".subscription-go.json.tmp.test",
        ] {
            assert!(crate::agent::policy::is_sensitive_path(
                &dir.join(f),
                dir,
                false
            ));
        }
        assert!(!format!("{:?}", go_key(dir).unwrap()).contains("fixture-private-value"));
        disconnect(dir, Id::Go).unwrap();
        assert!(go_key(dir).is_none());
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("fixture-private-value")
        );
        let target = dir.join("unrelated");
        std::fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(binding(dir, Id::Go).is_err());
    }
    #[tokio::test]
    async fn revoked_and_cancelled_routes_are_never_contacted() {
        let tmp = tempfile::tempdir().unwrap();
        for id in Id::ALL {
            disconnect(tmp.path(), id).unwrap();
            assert_eq!(
                inspect(tmp.path(), id).await.unwrap().connected,
                Some(false)
            );
        }
        let cancel = Cancel::default();
        assert!(
            run(tmp.path(), "go,codex,agy", "test", &cancel)
                .await
                .unwrap_err()
                .to_string()
                .contains("Нет доступного")
        );
        cancel.cancel();
        assert!(
            command(
                tmp.path(),
                &["run".into(), "go".into(), "test".into()],
                None,
                &cancel
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("Отменено")
        );
    }
}
