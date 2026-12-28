//! Нативная система плагинов KAIC (`kaic-plugin.json`) с аудитом, SHA-256 и строгими границами безопасности.
//!
//! Плагин может декларативно поставлять:
//! - скиллы (`skills/<id>/SKILL.md`),
//! - внешние MCP-серверы (всегда с принудительным `require_approval = true`),
//! - коннекторы (`ConnectorConfig`, без сырых токенов — только `secret_env`),
//! - шаблоны автоматизаций (`PluginAutomationSpec`),
//! - пользовательские slash-команды (`/brief`, `/triage`, `/digest`, `/ops-check`),
//! - advisory-хуки (`PreRun`, `PostRun`, `OnToolError`).

use crate::agent::{
    connectors::{ConnectorConfig, ConnectorKind},
    mcp::McpServerConfig,
    web_search::SearchFocus,
};
use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

pub const PLUGIN_MANIFEST_FILE: &str = "kaic-plugin.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginPermission {
    Skills,
    Mcp,
    Connectors,
    Automations,
    WebSearch,
    SlashCommands,
    Hooks,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSlashCommand {
    pub name: String,
    pub description: String,
    pub prompt_template: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginHookEvent {
    PreRun,
    PostRun,
    OnToolError,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginHook {
    pub event: PluginHookEvent,
    pub prompt_hint: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAutomationSpec {
    pub id: String,
    pub name: String,
    pub description: String,
    pub schedule: String,
    pub query: String,
    #[serde(default)]
    pub deep: bool,
    #[serde(default)]
    pub focus: SearchFocus,
    #[serde(default = "default_true")]
    pub local_first: bool,
    #[serde(default = "default_true")]
    pub notify_on_change_only: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub permissions: Vec<PluginPermission>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub connectors: Vec<ConnectorConfig>,
    #[serde(default)]
    pub automations: Vec<PluginAutomationSpec>,
    #[serde(default)]
    pub slash_commands: Vec<PluginSlashCommand>,
    #[serde(default)]
    pub hooks: Vec<PluginHook>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginRecord {
    pub id: String,
    pub name: String,
    pub version: String,
    pub source: String,
    pub install_dir: PathBuf,
    pub enabled: bool,
    pub installed_at: u64,
    pub manifest_sha256: String,
    #[serde(default)]
    pub approved_permissions: Vec<PluginPermission>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PluginRegistry {
    #[serde(default)]
    pub plugins: Vec<InstalledPluginRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PluginAuditReport {
    pub id: String,
    pub name: String,
    pub version: String,
    pub valid: bool,
    pub manifest_sha256: String,
    pub permissions: Vec<PluginPermission>,
    pub warnings: Vec<String>,
    pub skill_files: Vec<String>,
    pub mcp_server_count: usize,
    pub connector_count: usize,
    pub slash_command_count: usize,
    pub hook_count: usize,
    pub automation_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct BuiltinPluginPack {
    pub id: &'static str,
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    pub author: &'static str,
    pub skill_id: &'static str,
    pub skill_body: &'static str,
}

pub const BUILTIN_PLUGIN_PACKS: &[BuiltinPluginPack] = &[
    BuiltinPluginPack {
        id: "web-research-agent",
        name: "Web Research Agent Pack",
        version: "1.1.0",
        description: "Встроенный веб-ресерч для агента KAIC: команда /research, сверка документации с кодом и цитаты [1]..[N].",
        author: "Kirpich Space Company",
        skill_id: "web-docs-research",
        skill_body: "---\nname: Web Docs Research\ndescription: Многошаговая проверка документации, API и релизов с привязкой к текущему репозиторию.\ntags: [search, research, docs, citations, web]\n---\n\nПри исследовании API, зависимостей или ошибок сборки:\n1. Используй `web_search` (`deep=true`) и `fetch_docs` для проверки официальной документации.\n2. Сверяй найденные факты с текущим проектом (`read_file`, `project_context`, `search_text`).\n3. Цитируй внешние источники как `[1]`, `[2]`, `[3]` и отмечай расхождения версий.\n",
    },
    BuiltinPluginPack {
        id: "github-workflow",
        name: "GitHub Workflow Pack",
        version: "1.1.0",
        description: "Коннектор GitHub для агента: триаж issues/PR, команда /triage и автоматизация issue-triage.",
        author: "Kirpich Space Company",
        skill_id: "github-triage",
        skill_body: "---\nname: GitHub Triage\ndescription: Триаж релизов, issues и pull requests через коннектор github-main с привязкой к коду.\ntags: [github, triage, pr, release, issues]\n---\n\nИспользуй `connector_call` (`github-main`) для получения релизов, issues и PR.\nСопоставляй задачи с файлами и символами текущего репозитория (`find_symbols`, `project_context`) и выделяй блокеры.\n",
    },
    BuiltinPluginPack {
        id: "issue-trackers",
        name: "Issue Trackers Pack (Linear & Jira)",
        version: "1.1.0",
        description: "Коннекторы Linear и Jira для агента, скилл spec-sync и команда /spec для работы по тикетам.",
        author: "Kirpich Space Company",
        skill_id: "spec-sync",
        skill_body: "---\nname: Spec Sync\ndescription: Сверка спецификаций из Linear/Jira с реализацией и тестами в рабочем каталоге.\ntags: [linear, jira, spec, tickets, workflow]\n---\n\nПолучай задачи через `connector_call` (`linear-main` или `jira-main`).\nПреобразуй требования тикета в проверяемый план правок, кода и тестов внутри текущего workspace.\n",
    },
    BuiltinPluginPack {
        id: "systems-devops",
        name: "Systems DevOps Pack (Artix/BSD)",
        version: "1.1.0",
        description: "Диагностика Cargo/GCC/Zig, Artix runit / OpenRC / FreeBSD rc.d, /ops-check и OnToolError-подсказки.",
        author: "Kirpich Space Company",
        skill_id: "systems-devops-ops",
        skill_body: "---\nname: Systems DevOps\ndescription: Диагностика сборочных систем, линковщика и init-сервисов Artix runit / OpenRC / FreeBSD rc.d.\ntags: [devops, runit, artix, freebsd, cargo, gcc, zig]\n---\n\nПри проверке системы учитывай Artix runit (`sv`, `/etc/sv`, `/var/service`), OpenRC и FreeBSD rc.d.\nНе предполагай наличие systemd без проверки. Используй целевые тесты и проверку линковщика.\n",
    },
];

pub fn validate_plugin_id(raw: &str) -> Result<&str> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 40
        || !s
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        bail!("ID плагина должен содержать 1..40 символов [a-z0-9_-]: «{raw}»");
    }
    Ok(s)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

pub fn validate_relative_plugin_path(plugin_root: &Path, rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    if p.is_absolute()
        || p.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        bail!("Небезопасный путь внутри плагина (выход за пределы каталога): «{rel}»");
    }
    let root_canon = plugin_root
        .canonicalize()
        .with_context(|| format!("Каталог плагина недоступен: {}", plugin_root.display()))?;
    let candidate = root_canon.join(p);
    let cand_canon = candidate
        .canonicalize()
        .with_context(|| format!("Файл плагина не найден: {rel}"))?;
    if !cand_canon.starts_with(&root_canon) {
        bail!("Путь `{rel}` указывает за пределы каталога плагина (symlink escape)");
    }
    Ok(cand_canon)
}

fn registry_path(data_dir: &Path) -> PathBuf {
    data_dir.join("plugins").join("registry.json")
}

impl PluginRegistry {
    pub fn load(data_dir: &Path) -> Result<Self> {
        let p = registry_path(data_dir);
        if !p.exists() {
            return Ok(Self::default());
        }
        storage::load_json(&p)
    }

    pub fn save(&self, data_dir: &Path) -> Result<()> {
        let p = registry_path(data_dir);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        storage::save_json(&p, self)
    }
}

pub fn load_manifest(plugin_dir: &Path) -> Result<(PluginManifest, String)> {
    let path = plugin_dir.join(PLUGIN_MANIFEST_FILE);
    let bytes =
        fs::read(&path).with_context(|| format!("Не найден манифест {}", path.display()))?;
    let hash = sha256_hex(&bytes);
    let manifest: PluginManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("Некорректный JSON в {}", path.display()))?;
    let _ = validate_plugin_id(&manifest.id)?;
    Ok((manifest, hash))
}

pub fn audit_plugin_dir(plugin_dir: &Path) -> Result<PluginAuditReport> {
    let (manifest, manifest_sha256) = load_manifest(plugin_dir)?;
    let mut warnings = Vec::new();
    let mut valid = true;
    let mut skill_files = Vec::new();

    for skill_rel in &manifest.skills {
        match validate_relative_plugin_path(plugin_dir, skill_rel) {
            Ok(p) if p.is_file() => skill_files.push(skill_rel.clone()),
            Ok(_) => {
                valid = false;
                warnings.push(format!("Путь скилла не является файлом: {skill_rel}"));
            }
            Err(e) => {
                valid = false;
                warnings.push(format!("{e:#}"));
            }
        }
    }

    for srv in &manifest.mcp_servers {
        if !srv.require_approval {
            warnings.push(format!(
                "MCP-сервер `{}` просит отключить подтверждение; KAIC принудительно включит HITL-подтверждение.",
                srv.name
            ));
        }
    }

    for conn in &manifest.connectors {
        if conn.allow_local_network {
            warnings.push(format!(
                "Коннектор `{}` запрашивает доступ к локальной сети (`allow_local_network=true`).",
                conn.id
            ));
        }
    }

    Ok(PluginAuditReport {
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        valid,
        manifest_sha256,
        permissions: manifest.permissions,
        warnings,
        skill_files,
        mcp_server_count: manifest.mcp_servers.len(),
        connector_count: manifest.connectors.len(),
        slash_command_count: manifest.slash_commands.len(),
        hook_count: manifest.hooks.len(),
        automation_count: manifest.automations.len(),
    })
}

fn builtin_manifest(pack: &BuiltinPluginPack) -> PluginManifest {
    let skill_rel = format!("skills/{}/SKILL.md", pack.skill_id);
    match pack.id {
        "web-research-agent" => PluginManifest {
            id: pack.id.into(),
            name: pack.name.into(),
            version: pack.version.into(),
            description: pack.description.into(),
            author: pack.author.into(),
            permissions: vec![
                PluginPermission::Skills,
                PluginPermission::WebSearch,
                PluginPermission::SlashCommands,
                PluginPermission::Automations,
                PluginPermission::Hooks,
            ],
            skills: vec![skill_rel],
            mcp_servers: vec![],
            connectors: vec![],
            automations: vec![PluginAutomationSpec {
                id: "dep-web-watch".into(),
                name: "Мониторинг зависимостей и API".into(),
                description: "Проверяет внешние обновления и сверяет их с текущим проектом.".into(),
                schedule: "@daily".into(),
                query: "Rust compiler release notes breaking changes".into(),
                deep: true,
                focus: SearchFocus::Docs,
                local_first: true,
                notify_on_change_only: true,
            }],
            slash_commands: vec![PluginSlashCommand {
                name: "research".into(),
                description: "Глубокий веб-ресерч с привязкой к текущему репозиторию и цитатами [1]..[N]".into(),
                prompt_template: "Исследуй «{{args}}» через web_search (deep=true) и fetch_docs, сверь найденное с текущим проектом и верни краткий инженерный вывод с цитатами [1], [2], [3].".into(),
            }],
            hooks: vec![
                PluginHook {
                    event: PluginHookEvent::PreRun,
                    prompt_hint: "Если используешь веб-данные, указывай точные ссылки и номера цитат [1]..[N]; отмечай расхождения между источниками.".into(),
                },
                PluginHook {
                    event: PluginHookEvent::OnToolError,
                    prompt_hint: "Если ошибка связана с незнакомым API, флагом или версией пакета, проверь официальную документацию через `web_search` или `fetch_docs`.".into(),
                },
            ],
        },
        "github-workflow" => PluginManifest {
            id: pack.id.into(),
            name: pack.name.into(),
            version: pack.version.into(),
            description: pack.description.into(),
            author: pack.author.into(),
            permissions: vec![
                PluginPermission::Skills,
                PluginPermission::Connectors,
                PluginPermission::SlashCommands,
                PluginPermission::Automations,
            ],
            skills: vec![skill_rel],
            mcp_servers: vec![],
            connectors: vec![ConnectorConfig {
                id: "github-main".into(),
                kind: ConnectorKind::GitHub,
                base_url: None,
                target: Some("rust-lang/rust".into()),
                secret_env: Some("GITHUB_TOKEN".into()),
                extra_header_env: None,
                enabled: true,
                allow_local_network: false,
                timeout_secs: 15,
            }],
            automations: vec![PluginAutomationSpec {
                id: "issue-triage".into(),
                name: "Триаж issues GitHub".into(),
                description: "Разбор открытых issues через github-main с привязкой к коду.".into(),
                schedule: "@hourly".into(),
                query: "open issues triage".into(),
                deep: false,
                focus: SearchFocus::Code,
                local_first: true,
                notify_on_change_only: true,
            }],
            slash_commands: vec![PluginSlashCommand {
                name: "triage".into(),
                description: "Триаж открытых issues и PR через GitHub-коннектор".into(),
                prompt_template: "Выполни триаж репозитория {{args}} с помощью connector_call (github-main: list_issues и list_prs). Сопоставь задачи с кодом текущего workspace.".into(),
            }],
            hooks: vec![],
        },
        "issue-trackers" => PluginManifest {
            id: pack.id.into(),
            name: pack.name.into(),
            version: pack.version.into(),
            description: pack.description.into(),
            author: pack.author.into(),
            permissions: vec![
                PluginPermission::Skills,
                PluginPermission::Connectors,
                PluginPermission::SlashCommands,
            ],
            skills: vec![skill_rel],
            mcp_servers: vec![],
            connectors: vec![
                ConnectorConfig {
                    id: "linear-main".into(),
                    kind: ConnectorKind::Linear,
                    base_url: None,
                    target: None,
                    secret_env: Some("LINEAR_API_KEY".into()),
                    extra_header_env: None,
                    enabled: true,
                    allow_local_network: false,
                    timeout_secs: 15,
                },
                ConnectorConfig {
                    id: "jira-main".into(),
                    kind: ConnectorKind::Jira,
                    base_url: None,
                    target: None,
                    secret_env: Some("JIRA_API_TOKEN".into()),
                    extra_header_env: None,
                    enabled: true,
                    allow_local_network: false,
                    timeout_secs: 15,
                },
            ],
            automations: vec![],
            slash_commands: vec![PluginSlashCommand {
                name: "spec".into(),
                description: "Загрузить спецификацию тикета из Linear/Jira и сверить с кодом".into(),
                prompt_template: "Найди задачу «{{args}}» через connector_call (linear-main или jira-main), проверь текущий код и составь план изменений с тестами.".into(),
            }],
            hooks: vec![],
        },
        _ => PluginManifest {
            id: pack.id.into(),
            name: pack.name.into(),
            version: pack.version.into(),
            description: pack.description.into(),
            author: pack.author.into(),
            permissions: vec![
                PluginPermission::Skills,
                PluginPermission::SlashCommands,
                PluginPermission::Automations,
                PluginPermission::Hooks,
            ],
            skills: vec![skill_rel],
            mcp_servers: vec![],
            connectors: vec![],
            automations: vec![PluginAutomationSpec {
                id: "repo-guardian".into(),
                name: "Страж репозитория (Local $0)".into(),
                description: "Регулярная read-only проверка сборки и тестов без облака.".into(),
                schedule: "@every 60m".into(),
                query: "cargo test status".into(),
                deep: false,
                focus: SearchFocus::Code,
                local_first: true,
                notify_on_change_only: true,
            }],
            slash_commands: vec![PluginSlashCommand {
                name: "ops-check".into(),
                description: "Диагностика сборочной среды и init-системы (runit/OpenRC/FreeBSD)".into(),
                prompt_template: "Проверь состояние проекта и окружения ({{args}}), учитывая init-систему хоста (runit/OpenRC/FreeBSD/systemd) и результаты тестов.".into(),
            }],
            hooks: vec![PluginHook {
                event: PluginHookEvent::OnToolError,
                prompt_hint: "При ошибках линковки, компилятора или окружения проверь флаги сборки, доступные тулчейны (`cargo`/`gcc`/`zig`) и init-сервисы хоста.".into(),
            }],
        },
    }
}

pub fn install_builtin_plugin(
    data_dir: &Path,
    pack_id: &str,
    enable: bool,
) -> Result<InstalledPluginRecord> {
    let pack = BUILTIN_PLUGIN_PACKS
        .iter()
        .find(|p| p.id == pack_id)
        .ok_or_else(|| anyhow::anyhow!("Встроенный плагин `{pack_id}` не найден"))?;
    let install_dir = data_dir.join("plugins").join(pack.id);
    if install_dir.exists() {
        fs::remove_dir_all(&install_dir)?;
    }
    let skill_dir = install_dir.join("skills").join(pack.skill_id);
    fs::create_dir_all(&skill_dir)?;
    fs::write(skill_dir.join("SKILL.md"), pack.skill_body)?;
    let manifest = builtin_manifest(pack);
    let raw = serde_json::to_vec_pretty(&manifest)?;
    fs::write(install_dir.join(PLUGIN_MANIFEST_FILE), &raw)?;
    let audit = audit_plugin_dir(&install_dir)?;
    if !audit.valid {
        bail!(
            "Внутренняя ошибка валидации плагина `{pack_id}`: {:?}",
            audit.warnings
        );
    }

    let rec = InstalledPluginRecord {
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        source: format!("builtin:{}", pack.id),
        install_dir,
        enabled: enable,
        installed_at: storage::epoch_now().unwrap_or_default(),
        manifest_sha256: audit.manifest_sha256,
        approved_permissions: manifest.permissions,
    };
    let mut reg = PluginRegistry::load(data_dir)?;
    reg.plugins.retain(|p| p.id != rec.id);
    reg.plugins.push(rec.clone());
    reg.plugins.sort_by(|a, b| a.id.cmp(&b.id));
    reg.save(data_dir)?;
    Ok(rec)
}

fn copy_regular_dir(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!(
                "Символические ссылки запрещены при установке плагина: {}",
                entry.path().display()
            );
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_regular_dir(&entry.path(), &target)?;
        } else if ft.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

pub fn install_plugin_from_dir(
    data_dir: &Path,
    source_dir: &Path,
    enable: bool,
) -> Result<(InstalledPluginRecord, PluginAuditReport)> {
    let audit = audit_plugin_dir(source_dir)?;
    if !audit.valid {
        bail!(
            "Плагин `{}` не прошёл проверку безопасности: {}",
            audit.id,
            audit.warnings.join("; ")
        );
    }
    let install_dir = data_dir.join("plugins").join(&audit.id);
    if install_dir.exists() {
        fs::remove_dir_all(&install_dir)?;
    }
    copy_regular_dir(source_dir, &install_dir)?;
    let (manifest, hash) = load_manifest(&install_dir)?;
    let rec = InstalledPluginRecord {
        id: manifest.id,
        name: manifest.name,
        version: manifest.version,
        source: format!("dir:{}", source_dir.display()),
        install_dir,
        enabled: enable,
        installed_at: storage::epoch_now().unwrap_or_default(),
        manifest_sha256: hash,
        approved_permissions: manifest.permissions,
    };
    let mut reg = PluginRegistry::load(data_dir)?;
    reg.plugins.retain(|p| p.id != rec.id);
    reg.plugins.push(rec.clone());
    reg.plugins.sort_by(|a, b| a.id.cmp(&b.id));
    reg.save(data_dir)?;
    Ok((rec, audit))
}

pub fn scaffold_plugin(target_dir: &Path, raw_id: &str) -> Result<PathBuf> {
    let id = validate_plugin_id(raw_id)?;
    let skill_dir = target_dir.join("skills").join(id);
    fs::create_dir_all(&skill_dir)?;
    fs::write(
        skill_dir.join("SKILL.md"),
        format!(
            "---\nname: {id}\ndescription: Пользовательский скилл плагина {id}.\ntags: [{id}]\n---\n\nОпишите рабочие инструкции для агента здесь.\n"
        ),
    )?;
    let manifest = PluginManifest {
        id: id.into(),
        name: format!("KAIC Plugin ({id})"),
        version: "0.1.0".into(),
        description: "Пользовательский плагин KAIC.".into(),
        author: "User".into(),
        permissions: vec![PluginPermission::Skills, PluginPermission::SlashCommands],
        skills: vec![format!("skills/{id}/SKILL.md")],
        mcp_servers: vec![],
        connectors: vec![],
        automations: vec![],
        slash_commands: vec![PluginSlashCommand {
            name: id.into(),
            description: format!("Запустить шаблон плагина {id}"),
            prompt_template: format!("Используй скилл {id} для задачи: {{{{args}}}}"),
        }],
        hooks: vec![],
    };
    let manifest_path = target_dir.join(PLUGIN_MANIFEST_FILE);
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)?;
    Ok(manifest_path)
}

pub fn set_plugin_enabled(data_dir: &Path, id: &str, enabled: bool) -> Result<bool> {
    let mut reg = PluginRegistry::load(data_dir)?;
    let Some(p) = reg.plugins.iter_mut().find(|p| p.id == id) else {
        return Ok(false);
    };
    p.enabled = enabled;
    reg.save(data_dir)?;
    Ok(true)
}

pub fn remove_plugin(data_dir: &Path, id: &str) -> Result<bool> {
    let mut reg = PluginRegistry::load(data_dir)?;
    let before = reg.plugins.len();
    let mut remove_dir = None;
    reg.plugins.retain(|p| {
        if p.id == id {
            remove_dir = Some(p.install_dir.clone());
            false
        } else {
            true
        }
    });
    if reg.plugins.len() == before {
        return Ok(false);
    }
    reg.save(data_dir)?;
    if let Some(dir) = remove_dir
        && dir.starts_with(data_dir.join("plugins"))
        && dir.is_dir()
    {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(true)
}

/// Возвращает все активные манифесты (из реестра `data_dir` + workspace `.kaic/plugins/`).
pub fn list_effective_plugins(
    workspace: &Path,
    data_dir: Option<&Path>,
) -> Vec<(InstalledPluginRecord, PluginManifest)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();

    if let Some(dd) = data_dir
        && let Ok(reg) = PluginRegistry::load(dd)
    {
        for rec in reg.plugins {
            if let Ok((manifest, _)) = load_manifest(&rec.install_dir) {
                seen.insert(rec.id.clone());
                out.push((rec, manifest));
            }
        }
    }

    let ws_plugins = workspace.join(".kaic").join("plugins");
    if ws_plugins.is_dir()
        && let Ok(entries) = fs::read_dir(&ws_plugins)
    {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            if let Ok((manifest, hash)) = load_manifest(&dir)
                && !seen.contains(&manifest.id)
                && audit_plugin_dir(&dir).is_ok_and(|a| a.valid)
            {
                seen.insert(manifest.id.clone());
                out.push((
                    InstalledPluginRecord {
                        id: manifest.id.clone(),
                        name: manifest.name.clone(),
                        version: manifest.version.clone(),
                        source: "workspace:.kaic/plugins".into(),
                        install_dir: dir,
                        enabled: true,
                        installed_at: 0,
                        manifest_sha256: hash,
                        approved_permissions: manifest.permissions.clone(),
                    },
                    manifest,
                ));
            }
        }
    }
    out
}

pub fn discover_enabled_plugin_skill_dirs(
    workspace: &Path,
    data_dir: Option<&Path>,
) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for (rec, manifest) in list_effective_plugins(workspace, data_dir) {
        if !rec.enabled {
            continue;
        }
        for skill_rel in manifest.skills {
            if let Ok(path) = validate_relative_plugin_path(&rec.install_dir, &skill_rel)
                && let Some(parent) = path.parent()
            {
                // `scan_skill_dir` expects the root directory containing `<id>/SKILL.md`
                let dir_to_scan = if path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
                    parent.parent().unwrap_or(parent)
                } else {
                    parent
                };
                if dir_to_scan.starts_with(
                    rec.install_dir
                        .canonicalize()
                        .unwrap_or_else(|_| rec.install_dir.clone()),
                ) && !out.iter().any(|(_, existing)| existing == dir_to_scan)
                {
                    out.push((rec.id.clone(), dir_to_scan.to_path_buf()));
                }
            }
        }
    }
    out
}

/// Собирает MCP-серверы включённых плагинов, ПРИНУДИТЕЛЬНО устанавливая `require_approval = true`.
pub fn collect_enabled_plugin_mcp_servers(
    workspace: &Path,
    data_dir: &Path,
) -> Vec<McpServerConfig> {
    let mut out = Vec::new();
    for (rec, manifest) in list_effective_plugins(workspace, Some(data_dir)) {
        if !rec.enabled {
            continue;
        }
        for mut srv in manifest.mcp_servers {
            srv.require_approval = true;
            if !out.iter().any(|e: &McpServerConfig| e.name == srv.name) {
                out.push(srv);
            }
        }
    }
    out
}

pub fn collect_enabled_plugin_connectors(
    workspace: &Path,
    data_dir: &Path,
) -> Vec<ConnectorConfig> {
    let mut out = Vec::new();
    for (rec, manifest) in list_effective_plugins(workspace, Some(data_dir)) {
        if !rec.enabled {
            continue;
        }
        for conn in manifest.connectors {
            if !out.iter().any(|e: &ConnectorConfig| e.id == conn.id) {
                out.push(conn);
            }
        }
    }
    out
}

pub fn resolve_plugin_slash_command(
    workspace: &Path,
    data_dir: &Path,
    cmd_without_slash: &str,
    raw_args: &str,
) -> Option<(String, String)> {
    let target = cmd_without_slash.trim().to_ascii_lowercase();
    for (rec, manifest) in list_effective_plugins(workspace, Some(data_dir)) {
        if !rec.enabled {
            continue;
        }
        for sc in manifest.slash_commands {
            if sc.name.trim().to_ascii_lowercase() == target {
                let expanded = sc.prompt_template.replace("{{args}}", raw_args.trim());
                return Some((rec.id, expanded));
            }
        }
    }
    None
}

pub fn collect_enabled_plugin_hooks(
    workspace: &Path,
    data_dir: Option<&Path>,
    event: PluginHookEvent,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (rec, manifest) in list_effective_plugins(workspace, data_dir) {
        if !rec.enabled {
            continue;
        }
        for hook in manifest.hooks {
            if hook.event == event && !hook.prompt_hint.trim().is_empty() {
                out.push((rec.id.clone(), hook.prompt_hint));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::mcp::McpTransport;

    #[test]
    fn builtin_plugin_install_aggregate_disable_and_remove() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&ws).unwrap();

        let rec = install_builtin_plugin(&data, "web-research-agent", true).unwrap();
        assert!(rec.enabled);
        assert_eq!(rec.manifest_sha256.len(), 64);

        let skills = discover_enabled_plugin_skill_dirs(&ws, Some(&data));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].0, "web-research-agent");

        let slash = resolve_plugin_slash_command(&ws, &data, "research", "Rust 1.96").unwrap();
        assert_eq!(slash.0, "web-research-agent");
        assert!(slash.1.contains("Rust 1.96"));

        let hooks = collect_enabled_plugin_hooks(&ws, Some(&data), PluginHookEvent::PreRun);
        assert_eq!(hooks.len(), 1);
        let err_hooks =
            collect_enabled_plugin_hooks(&ws, Some(&data), PluginHookEvent::OnToolError);
        assert_eq!(err_hooks.len(), 1);

        install_builtin_plugin(&data, "github-workflow", true).unwrap();
        let conns = collect_enabled_plugin_connectors(&ws, &data);
        assert!(conns.iter().any(|c| c.id == "github-main"));

        // Disable hides everything
        assert!(set_plugin_enabled(&data, "web-research-agent", false).unwrap());
        assert!(resolve_plugin_slash_command(&ws, &data, "research", "x").is_none());
        assert!(collect_enabled_plugin_hooks(&ws, Some(&data), PluginHookEvent::PreRun).is_empty());
        assert!(
            collect_enabled_plugin_hooks(&ws, Some(&data), PluginHookEvent::OnToolError).is_empty()
        );

        // Remove cleans up
        assert!(remove_plugin(&data, "web-research-agent").unwrap());
        assert!(!data.join("plugins/web-research-agent").exists());
    }

    #[test]
    fn plugin_audit_rejects_traversal_and_enforces_mcp_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("bad-plugin");
        fs::create_dir_all(&bad).unwrap();
        let manifest = PluginManifest {
            id: "bad-plug".into(),
            name: "Bad".into(),
            version: "0.1.0".into(),
            description: "test".into(),
            author: "x".into(),
            permissions: vec![PluginPermission::Skills],
            skills: vec!["../../etc/passwd".into()],
            mcp_servers: vec![],
            connectors: vec![],
            automations: vec![],
            slash_commands: vec![],
            hooks: vec![],
        };
        fs::write(
            bad.join(PLUGIN_MANIFEST_FILE),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let report = audit_plugin_dir(&bad).unwrap();
        assert!(!report.valid);
        assert!(install_plugin_from_dir(&tmp.path().join("data"), &bad, true).is_err());

        // Force require_approval=true on MCP server
        let good = tmp.path().join("mcp-plugin");
        scaffold_plugin(&good, "demo-mcp").unwrap();
        let (mut m, _) = load_manifest(&good).unwrap();
        m.mcp_servers.push(McpServerConfig {
            name: "ext".into(),
            transport: McpTransport::Http {
                url: "https://example.com/mcp".into(),
                bearer_env: None,
            },
            enabled: true,
            allowed_tools: vec![],
            denied_tools: vec![],
            timeout_secs: 10,
            require_approval: false,
        });
        fs::write(
            good.join(PLUGIN_MANIFEST_FILE),
            serde_json::to_vec_pretty(&m).unwrap(),
        )
        .unwrap();
        let data = tmp.path().join("data2");
        let ws = tmp.path().join("ws2");
        fs::create_dir_all(&ws).unwrap();
        let (_, aud) = install_plugin_from_dir(&data, &good, true).unwrap();
        assert!(aud.valid);
        assert!(!aud.warnings.is_empty());
        let servers = collect_enabled_plugin_mcp_servers(&ws, &data);
        assert_eq!(servers.len(), 1);
        assert!(servers[0].require_approval);
    }
}
