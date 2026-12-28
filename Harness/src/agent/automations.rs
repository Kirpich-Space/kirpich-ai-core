//! Perplexity-style автоматизации и триггеры для KAIC Harness.
//!
//! Поддерживает:
//! - Триггеры: `Schedule` (5-польный cron / `@daily` / `@every 15m`), `FileWatch`, `Webhook`, `Manual`;
//! - Многошаговые пайплайны: `WebResearch` -> `ConnectorCall` -> `AgentPrompt` -> `DiffGate` -> `Deliver`;
//! - Умная детекция новизны (`compute_novelty_diff`): пропуск доставки при отсутствии изменений (zero noise);
//! - 5 встроенных шаблонов (`web-monitor`, `release-watch`, `research-digest`, `repo-ci-guardian`, `connector-sync`);
//! - Сохранение снимков и отчётов в `<data_dir>/automations/`.

use crate::agent::{
    connectors::{ConnectorRegistry, invoke_connector},
    cron::{CronDelivery, CronSchedule},
    gateway::{ChannelConfig, ChannelKind, GatewayConfig, send_channel_message},
    web_search::{
        SearchFocus, SearchProviderKind, SearchTimeRange, WebSearchConfig, WebSearchRequest,
        run_deep_research, run_web_search,
    },
};
use crate::network::Cancel;
use crate::storage;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    future::Future,
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    pin::Pin,
};

const MAX_AUTOMATIONS: usize = 64;
const TASKS_FILE: &str = "tasks.json";
const RUNS_FILE: &str = "runs.jsonl";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationTrigger {
    Schedule {
        expr: String,
    },
    FileWatch {
        paths: Vec<String>,
        #[serde(default = "default_poll_secs")]
        poll_secs: u64,
    },
    Webhook {
        path: String,
    },
    Manual,
}

fn default_poll_secs() -> u64 {
    60
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffGateMode {
    Always,
    #[default]
    OnChange,
    OnKeyword,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AutomationStep {
    WebResearch {
        id: String,
        query: String,
        #[serde(default)]
        focus: SearchFocus,
        #[serde(default)]
        time_range: SearchTimeRange,
        #[serde(default)]
        provider: SearchProviderKind,
        #[serde(default = "default_true")]
        deep: bool,
        #[serde(default = "default_fetch_top")]
        fetch_top_n: usize,
    },
    ConnectorCall {
        id: String,
        connector_id: String,
        action: String,
        #[serde(default)]
        params: Value,
    },
    AgentPrompt {
        id: String,
        prompt: String,
        #[serde(default = "default_true")]
        local_first: bool,
        #[serde(default = "default_true")]
        read_only: bool,
    },
    DiffGate {
        #[serde(default)]
        mode: DiffGateMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keyword: Option<String>,
    },
    Deliver {
        target: CronDelivery,
    },
}

fn default_true() -> bool {
    true
}

fn default_fetch_top() -> usize {
    3
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AutomationTask {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub trigger: AutomationTrigger,
    pub steps: Vec<AutomationStep>,
    pub workspace: PathBuf,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub allow_web: bool,
    #[serde(default = "default_true")]
    pub local_first: bool,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_snapshot_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_watch_fingerprint: Option<String>,
    #[serde(default)]
    pub run_count: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutomationRunOutcome {
    Success,
    SkippedNoChange,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutomationRunRecord {
    pub task_id: String,
    pub started_at: u64,
    pub finished_at: u64,
    pub outcome: AutomationRunOutcome,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_note: Option<String>,
    pub steps_executed: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct AutomationTemplate {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub default_schedule: &'static str,
    pub target_hint: &'static str,
}

pub const BUILTIN_AUTOMATION_TEMPLATES: &[AutomationTemplate] = &[
    AutomationTemplate {
        id: "repo-guardian",
        name: "Repo Guardian (Local $0)",
        description: "Регулярная read-only проверка репозитория, тестов и регрессий агентом KAIC.",
        default_schedule: "@every 60m",
        target_hint: "инструкция проверки (по умолчанию: git status и диагностика сборок)",
    },
    AutomationTemplate {
        id: "dep-web-watch",
        name: "Dependency & API Web Watch",
        description: "Агент ищет обновления зависимостей/API в сети, сверяет с кодом workspace и шлёт отчёт только при изменениях.",
        default_schedule: "@daily",
        target_hint: "зависимость или тема (например: 'tokio 1.x breaking changes')",
    },
    AutomationTemplate {
        id: "issue-triage",
        name: "GitHub Issue Triage Agent",
        description: "Забирает открытые issues через коннектор, сопоставляет с символами проекта и выделяет блокеры.",
        default_schedule: "@hourly",
        target_hint: "id коннектора GitHub (по умолчанию: github-main)",
    },
    AutomationTemplate {
        id: "release-monitor",
        name: "Release Impact Monitor",
        description: "Отслеживает новые релизы через коннектор и оценивает влияние на текущий проект.",
        default_schedule: "@hourly",
        target_hint: "id коннектора GitHub/GitLab (по умолчанию: github-main)",
    },
    AutomationTemplate {
        id: "webhook-agent",
        name: "Webhook Event Agent",
        description: "Реагирует на POST /v1/automations/<id>/trigger и разбирает payload в контексте репозитория.",
        default_schedule: "@daily",
        target_hint: "инструкция разбора входящего события {{trigger_payload}}",
    },
];

pub fn validate_automation_id(raw: &str) -> Result<&str> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 48
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("ID автоматизации должен содержать 1..48 символов [a-zA-Z0-9_-]: «{raw}»");
    }
    Ok(s)
}

pub fn instantiate_template(
    template_id: &str,
    id: &str,
    target: &str,
    schedule_override: Option<&str>,
    workspace: PathBuf,
    delivery: CronDelivery,
) -> Result<AutomationTask> {
    let _ = validate_automation_id(id)?;
    let tpl = BUILTIN_AUTOMATION_TEMPLATES
        .iter()
        .find(|t| t.id == template_id)
        .ok_or_else(|| anyhow::anyhow!("Шаблон автоматизации `{template_id}` не найден"))?;
    let sched_expr = schedule_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(tpl.default_schedule);
    let _ = CronSchedule::parse(sched_expr)?;
    let clean_target = target.trim();

    let (allow_web, local_first, trigger, steps) = match template_id {
        "repo-guardian" => {
            let p = if clean_target.is_empty() {
                "Проверь состояние репозитория (git status), тесты и потенциальные регрессии."
            } else {
                clean_target
            };
            (
                false,
                true,
                AutomationTrigger::Schedule {
                    expr: sched_expr.into(),
                },
                vec![
                    AutomationStep::AgentPrompt {
                        id: "inspect".into(),
                        prompt: p.into(),
                        local_first: true,
                        read_only: true,
                    },
                    AutomationStep::DiffGate {
                        mode: DiffGateMode::OnChange,
                        keyword: None,
                    },
                    AutomationStep::Deliver { target: delivery },
                ],
            )
        }
        "dep-web-watch" => {
            if clean_target.is_empty() {
                bail!("Для dep-web-watch укажите зависимость, API или тему для проверки");
            }
            (
                true,
                true,
                AutomationTrigger::Schedule {
                    expr: sched_expr.into(),
                },
                vec![
                    AutomationStep::WebResearch {
                        id: "search".into(),
                        query: clean_target.into(),
                        focus: SearchFocus::Docs,
                        time_range: SearchTimeRange::Month,
                        provider: SearchProviderKind::Auto,
                        deep: true,
                        fetch_top_n: 3,
                    },
                    AutomationStep::AgentPrompt {
                        id: "assess".into(),
                        prompt: format!(
                            "Сверь эти свежие данные по «{clean_target}» с кодом и зависимостями текущего репозитория. Укажи важные изменения и ссылки [1]..[N]:\n\n{{{{prev}}}}"
                        ),
                        local_first: true,
                        read_only: true,
                    },
                    AutomationStep::DiffGate {
                        mode: DiffGateMode::OnChange,
                        keyword: None,
                    },
                    AutomationStep::Deliver { target: delivery },
                ],
            )
        }
        "issue-triage" => {
            let conn = if clean_target.is_empty() {
                "github-main"
            } else {
                clean_target
            };
            (
                false,
                true,
                AutomationTrigger::Schedule {
                    expr: sched_expr.into(),
                },
                vec![
                    AutomationStep::ConnectorCall {
                        id: "issues".into(),
                        connector_id: conn.into(),
                        action: "list_issues".into(),
                        params: json!({ "state": "open" }),
                    },
                    AutomationStep::AgentPrompt {
                        id: "triage".into(),
                        prompt: "Выполни триаж этих открытых issues относительно кода и модулей текущего workspace. Выдели приоритетные баги и затронутые файлы:\n\n{{prev}}".into(),
                        local_first: true,
                        read_only: true,
                    },
                    AutomationStep::DiffGate {
                        mode: DiffGateMode::OnChange,
                        keyword: None,
                    },
                    AutomationStep::Deliver { target: delivery },
                ],
            )
        }
        "release-monitor" => {
            let conn = if clean_target.is_empty() {
                "github-main"
            } else {
                clean_target
            };
            (
                false,
                true,
                AutomationTrigger::Schedule {
                    expr: sched_expr.into(),
                },
                vec![
                    AutomationStep::ConnectorCall {
                        id: "release".into(),
                        connector_id: conn.into(),
                        action: "latest_release".into(),
                        params: json!({}),
                    },
                    AutomationStep::AgentPrompt {
                        id: "impact".into(),
                        prompt: "Оцени, затрагивает ли этот новый релиз текущий проект (breaking changes, API, сборка):\n\n{{prev}}".into(),
                        local_first: true,
                        read_only: true,
                    },
                    AutomationStep::DiffGate {
                        mode: DiffGateMode::OnChange,
                        keyword: None,
                    },
                    AutomationStep::Deliver { target: delivery },
                ],
            )
        }
        "webhook-agent" => {
            let p = if clean_target.is_empty() {
                "Разбери входящее событие webhook в контексте текущего репозитория:\n\n{{trigger_payload}}".to_string()
            } else {
                format!("{clean_target}\n\nВходящий payload:\n{{{{trigger_payload}}}}")
            };
            (
                false,
                true,
                AutomationTrigger::Webhook {
                    path: format!("/v1/automations/{id}/trigger"),
                },
                vec![
                    AutomationStep::AgentPrompt {
                        id: "handle".into(),
                        prompt: p,
                        local_first: true,
                        read_only: true,
                    },
                    AutomationStep::Deliver { target: delivery },
                ],
            )
        }
        _ => unreachable!(),
    };

    Ok(AutomationTask {
        id: id.into(),
        name: format!("{} ({})", tpl.name, id),
        description: tpl.description.into(),
        trigger,
        steps,
        workspace,
        enabled: true,
        allow_web,
        local_first,
        created_at: storage::epoch_now().unwrap_or_default(),
        last_run_at: None,
        last_status: None,
        last_snapshot_sha256: None,
        last_watch_fingerprint: None,
        run_count: 0,
    })
}

/// Создаёт простую Harness-автоматизацию из обычного задания агенту (`prompt`).
#[allow(clippy::too_many_arguments)]
pub fn create_prompt_automation(
    id: &str,
    prompt: &str,
    trigger: AutomationTrigger,
    workspace: PathBuf,
    allow_web: bool,
    on_change_only: bool,
    read_only: bool,
    delivery: CronDelivery,
) -> Result<AutomationTask> {
    let _ = validate_automation_id(id)?;
    let clean_prompt = prompt.trim();
    if clean_prompt.is_empty() {
        bail!("Промпт автоматизации не может быть пустым");
    }
    if let AutomationTrigger::Schedule { ref expr } = trigger {
        let _ = CronSchedule::parse(expr)?;
    }
    let mut steps = vec![AutomationStep::AgentPrompt {
        id: "agent".into(),
        prompt: clean_prompt.into(),
        local_first: true,
        read_only,
    }];
    if on_change_only {
        steps.push(AutomationStep::DiffGate {
            mode: DiffGateMode::OnChange,
            keyword: None,
        });
    }
    steps.push(AutomationStep::Deliver { target: delivery });
    Ok(AutomationTask {
        id: id.into(),
        name: id.into(),
        description: clean_prompt.chars().take(140).collect(),
        trigger,
        steps,
        workspace,
        enabled: true,
        allow_web,
        local_first: true,
        created_at: storage::epoch_now().unwrap_or_default(),
        last_run_at: None,
        last_status: None,
        last_snapshot_sha256: None,
        last_watch_fingerprint: None,
        run_count: 0,
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// Сравнивает новый текст с предыдущим снимком, возвращая `(изменилось, sha256, компактный_дифф)`.
pub fn compute_novelty_diff(previous: Option<&str>, current: &str) -> (bool, String, String) {
    let norm_cur = current.trim();
    let hash = sha256_hex(norm_cur.as_bytes());
    let Some(prev) = previous else {
        return (
            true,
            hash,
            format!("Первый снимок ({} симв.)", norm_cur.chars().count()),
        );
    };
    let norm_prev = prev.trim();
    if sha256_hex(norm_prev.as_bytes()) == hash {
        return (false, hash, "Изменений нет.".into());
    }
    let prev_lines: BTreeSet<&str> = norm_prev
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let cur_lines: BTreeSet<&str> = norm_cur
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let added = cur_lines.difference(&prev_lines).count();
    let removed = prev_lines.difference(&cur_lines).count();
    (true, hash, format!("+{added} / -{removed} строк"))
}

pub fn compute_file_watch_fingerprint(workspace: &Path, paths: &[String]) -> String {
    let mut h = Sha256::new();
    for rel in paths {
        let p = workspace.join(rel);
        h.update(rel.as_bytes());
        if let Ok(meta) = fs::metadata(&p) {
            h.update(meta.len().to_le_bytes());
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH)
            {
                h.update(dur.as_nanos().to_le_bytes());
            }
            if meta.is_file()
                && meta.len() <= 256 * 1024
                && let Ok(data) = fs::read(&p)
            {
                h.update(&data);
            }
        } else {
            h.update(b"<missing>");
        }
    }
    format!("{:x}", h.finalize())
}

#[derive(Clone, Debug)]
pub struct AutomationStore {
    dir: PathBuf,
}

impl AutomationStore {
    pub fn open(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn tasks_path(&self) -> PathBuf {
        self.dir.join(TASKS_FILE)
    }

    fn runs_path(&self) -> PathBuf {
        self.dir.join(RUNS_FILE)
    }

    fn snapshot_path(&self, id: &str) -> PathBuf {
        self.dir.join("snapshots").join(format!("{id}.txt"))
    }

    fn reports_dir(&self) -> PathBuf {
        self.dir.join("reports")
    }

    fn save_all(&self, tasks: &[AutomationTask]) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        storage::save_json(&self.tasks_path(), &tasks)
    }

    pub fn list(&self) -> Result<Vec<AutomationTask>> {
        let p = self.tasks_path();
        if !p.exists() {
            return Ok(Vec::new());
        }
        storage::load_json(&p)
    }

    pub fn get(&self, id: &str) -> Result<Option<AutomationTask>> {
        Ok(self.list()?.into_iter().find(|t| t.id == id))
    }

    pub fn create(&self, mut task: AutomationTask) -> Result<AutomationTask> {
        let _ = validate_automation_id(&task.id)?;
        if let AutomationTrigger::Schedule { ref expr } = task.trigger {
            let _ = CronSchedule::parse(expr)?;
        }
        if task.steps.is_empty() {
            bail!("Автоматизация `{}` должна содержать хотя бы 1 шаг", task.id);
        }
        let mut tasks = self.list()?;
        if tasks.iter().any(|t| t.id == task.id) {
            bail!("Автоматизация `{}` уже существует", task.id);
        }
        if tasks.len() >= MAX_AUTOMATIONS {
            bail!("Достигнут лимит {MAX_AUTOMATIONS} автоматизаций");
        }
        if task.created_at == 0 {
            task.created_at = storage::epoch_now().unwrap_or_default();
        }
        if let AutomationTrigger::FileWatch { ref paths, .. } = task.trigger
            && task.last_watch_fingerprint.is_none()
        {
            task.last_watch_fingerprint =
                Some(compute_file_watch_fingerprint(&task.workspace, paths));
        }
        tasks.push(task.clone());
        self.save_all(&tasks)?;
        Ok(task)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let mut tasks = self.list()?;
        let Some(t) = tasks.iter_mut().find(|t| t.id == id) else {
            return Ok(false);
        };
        t.enabled = enabled;
        self.save_all(&tasks)?;
        Ok(true)
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        let mut tasks = self.list()?;
        let before = tasks.len();
        tasks.retain(|t| t.id != id);
        if tasks.len() == before {
            return Ok(false);
        }
        self.save_all(&tasks)?;
        let _ = fs::remove_file(self.snapshot_path(id));
        Ok(true)
    }

    pub fn read_snapshot(&self, id: &str) -> Option<String> {
        fs::read_to_string(self.snapshot_path(id)).ok()
    }

    pub fn write_snapshot(&self, id: &str, content: &str) -> Result<()> {
        let snap = self.snapshot_path(id);
        if let Some(parent) = snap.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        fs::write(snap, content.as_bytes())?;
        Ok(())
    }

    pub fn write_report(&self, id: &str, ts: u64, content: &str) -> Result<PathBuf> {
        let dir = self.reports_dir();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let path = dir.join(format!("{id}-{ts}.md"));
        fs::write(&path, content.as_bytes())?;
        Ok(path)
    }

    pub fn due_tasks(&self, now_epoch: u64) -> Result<Vec<AutomationTask>> {
        let tasks = self.list()?;
        let mut due = Vec::new();
        for task in tasks {
            if !task.enabled {
                continue;
            }
            match &task.trigger {
                AutomationTrigger::Schedule { expr } => {
                    if let Ok(sched) = CronSchedule::parse(expr) {
                        let anchor = task.last_run_at.unwrap_or(task.created_at);
                        if sched
                            .next_fire_epoch(anchor)
                            .is_some_and(|n| n <= now_epoch)
                        {
                            due.push(task);
                        }
                    }
                }
                AutomationTrigger::FileWatch { paths, poll_secs } => {
                    let elapsed = now_epoch.saturating_sub(task.last_run_at.unwrap_or(0));
                    if elapsed >= (*poll_secs).max(5) {
                        let fp = compute_file_watch_fingerprint(&task.workspace, paths);
                        if task.last_watch_fingerprint.as_deref() != Some(fp.as_str()) {
                            due.push(task);
                        }
                    }
                }
                AutomationTrigger::Webhook { .. } | AutomationTrigger::Manual => {}
            }
        }
        Ok(due)
    }

    pub fn record_run(
        &self,
        rec: &AutomationRunRecord,
        new_snapshot_sha256: Option<String>,
        new_watch_fp: Option<String>,
    ) -> Result<()> {
        let mut tasks = self.list()?;
        if let Some(t) = tasks.iter_mut().find(|t| t.id == rec.task_id) {
            t.last_run_at = Some(rec.finished_at);
            t.last_status = Some(match rec.outcome {
                AutomationRunOutcome::Success => "ok".into(),
                AutomationRunOutcome::SkippedNoChange => "unchanged".into(),
                AutomationRunOutcome::Error => "error".into(),
            });
            if new_snapshot_sha256.is_some() {
                t.last_snapshot_sha256 = new_snapshot_sha256;
            }
            if new_watch_fp.is_some() {
                t.last_watch_fingerprint = new_watch_fp;
            }
            t.run_count = t.run_count.saturating_add(1);
            self.save_all(&tasks)?;
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let line = serde_json::to_string(rec)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.runs_path())?;
        writeln!(file, "{line}")?;
        file.sync_all()?;
        Ok(())
    }

    pub fn history(
        &self,
        task_id_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AutomationRunRecord>> {
        let p = self.runs_path();
        if !p.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(p)?;
        let mut items: Vec<AutomationRunRecord> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<AutomationRunRecord>(l).ok())
            .filter(|r| task_id_filter.is_none_or(|id| r.task_id == id))
            .collect();
        items.reverse();
        items.truncate(limit.clamp(1, 200));
        Ok(items)
    }
}

fn expand_vars(
    template: &str,
    prev: &str,
    trigger_payload: &str,
    vars: &BTreeMap<String, String>,
) -> String {
    let mut out = template
        .replace("{{prev}}", prev)
        .replace("{{trigger_payload}}", trigger_payload);
    for (k, v) in vars {
        out = out.replace(&format!("{{{{step.{k}}}}}"), v);
    }
    out
}

pub type AgentStepFuture = Pin<Box<dyn Future<Output = Result<String>> + Send>>;

pub async fn execute_automation_task<F>(
    store: &AutomationStore,
    data_dir: &Path,
    task: &AutomationTask,
    search_cfg: &WebSearchConfig,
    dry_run: bool,
    cancel: &Cancel,
    run_agent_step: F,
) -> Result<AutomationRunRecord>
where
    F: Fn(String, PathBuf, bool, bool) -> AgentStepFuture,
{
    execute_automation_task_with_payload(
        store,
        data_dir,
        task,
        search_cfg,
        None,
        dry_run,
        cancel,
        run_agent_step,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_automation_task_with_payload<F>(
    store: &AutomationStore,
    data_dir: &Path,
    task: &AutomationTask,
    search_cfg: &WebSearchConfig,
    trigger_payload: Option<&str>,
    dry_run: bool,
    cancel: &Cancel,
    run_agent_step: F,
) -> Result<AutomationRunRecord>
where
    F: Fn(String, PathBuf, bool, bool) -> AgentStepFuture,
{
    let started_at = storage::epoch_now().unwrap_or_default();
    let payload_str = trigger_payload.unwrap_or("");
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut prev = payload_str.to_string();
    let mut steps_executed = 0usize;
    let mut diff_summary: Option<String> = None;
    let mut delivery_notes = Vec::new();
    let mut new_hash: Option<String> = None;
    let mut skipped = false;
    let mut err_msg: Option<String> = None;

    for step in &task.steps {
        if cancel.is_cancelled() {
            err_msg = Some("Автоматизация отменена".into());
            break;
        }
        steps_executed += 1;
        match step {
            AutomationStep::WebResearch {
                id,
                query,
                focus,
                time_range,
                provider,
                deep,
                fetch_top_n,
            } => {
                let q = expand_vars(query, &prev, payload_str, &vars);
                let req = WebSearchRequest {
                    query: q,
                    focus: *focus,
                    time_range: *time_range,
                    provider: *provider,
                    include_domains: vec![],
                    exclude_domains: vec![],
                    max_results: 8,
                    fetch_top_n: *fetch_top_n,
                    deep: *deep,
                };
                let mut cfg = search_cfg.clone();
                if task.allow_web {
                    cfg.allow_external = true;
                }
                if cfg.data_dir.is_none() {
                    cfg.data_dir = Some(data_dir.to_path_buf());
                }
                let res = if *deep {
                    run_deep_research(&req, &cfg, cancel).await
                } else {
                    run_web_search(&req, &cfg, cancel).await
                };
                match res {
                    Ok(rep) => {
                        prev = rep.markdown_report.clone();
                        vars.insert(id.clone(), rep.markdown_report);
                    }
                    Err(e) => {
                        err_msg = Some(format!("web_research[{id}]: {e:#}"));
                        break;
                    }
                }
            }
            AutomationStep::ConnectorCall {
                id,
                connector_id,
                action,
                params,
            } => {
                let reg = ConnectorRegistry::load_effective(data_dir, Some(&task.workspace));
                let Some(cfg) = reg.get(connector_id).cloned() else {
                    err_msg = Some(format!("Коннектор `{connector_id}` не найден"));
                    break;
                };
                match invoke_connector(&cfg, Some(data_dir), action, params, cancel).await {
                    Ok(r) => {
                        prev = r.formatted_output.clone();
                        vars.insert(id.clone(), r.formatted_output);
                    }
                    Err(e) => {
                        err_msg = Some(format!("connector[{connector_id}.{action}]: {e:#}"));
                        break;
                    }
                }
            }
            AutomationStep::AgentPrompt {
                id,
                prompt,
                local_first,
                read_only,
            } => {
                let expanded = expand_vars(prompt, &prev, payload_str, &vars);
                match run_agent_step(expanded, task.workspace.clone(), *local_first, *read_only)
                    .await
                {
                    Ok(text) => {
                        prev = text.clone();
                        vars.insert(id.clone(), text);
                    }
                    Err(e) => {
                        err_msg = Some(format!("agent[{id}]: {e:#}"));
                        break;
                    }
                }
            }
            AutomationStep::DiffGate { mode, keyword } => match mode {
                DiffGateMode::Always => {
                    let (_, hash, diff) = compute_novelty_diff(None, &prev);
                    diff_summary = Some(diff);
                    new_hash = Some(hash);
                }
                DiffGateMode::OnChange => {
                    let previous_snap = store.read_snapshot(&task.id);
                    let (changed, hash, diff) =
                        compute_novelty_diff(previous_snap.as_deref(), &prev);
                    diff_summary = Some(diff);
                    if !changed {
                        skipped = true;
                        break;
                    }
                    new_hash = Some(hash);
                }
                DiffGateMode::OnKeyword => {
                    let kw = keyword.as_deref().unwrap_or("").trim().to_lowercase();
                    if kw.is_empty() || !prev.to_lowercase().contains(&kw) {
                        diff_summary = Some(format!("Ключевое слово «{kw}» не найдено."));
                        skipped = true;
                        break;
                    }
                    let (_, hash, diff) =
                        compute_novelty_diff(store.read_snapshot(&task.id).as_deref(), &prev);
                    diff_summary = Some(format!("Найдено «{kw}»; {diff}"));
                    new_hash = Some(hash);
                }
            },
            AutomationStep::Deliver { target } => {
                if dry_run {
                    delivery_notes.push("dry-run".into());
                    continue;
                }
                match target {
                    CronDelivery::None => {}
                    CronDelivery::File { path } => {
                        if let Some(parent) = path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        if let Err(e) = fs::write(path, prev.as_bytes()) {
                            delivery_notes.push(format!("file err: {e:#}"));
                        } else {
                            delivery_notes.push(format!("file:{}", path.display()));
                        }
                    }
                    CronDelivery::Webhook { url } => {
                        let ch = ChannelConfig {
                            id: format!("auto-{}", task.id),
                            kind: ChannelKind::Webhook,
                            target: url.clone(),
                            secret_env: None,
                            profile: None,
                            enabled: true,
                            allow_from: vec![],
                        };
                        match send_channel_message(&ch, data_dir, &prev).await {
                            Ok(msg) => delivery_notes.push(msg),
                            Err(e) => delivery_notes.push(format!("webhook err: {e:#}")),
                        }
                    }
                    CronDelivery::GatewayChannel { channel_id } => {
                        let gw =
                            GatewayConfig::load(&data_dir.join("gateway.json")).unwrap_or_default();
                        if let Some(ch) = gw.get(channel_id) {
                            match send_channel_message(ch, data_dir, &prev).await {
                                Ok(msg) => delivery_notes.push(msg),
                                Err(e) => delivery_notes.push(format!("channel err: {e:#}")),
                            }
                        } else {
                            delivery_notes.push(format!("channel `{channel_id}` not found"));
                        }
                    }
                }
            }
        }
    }

    let finished_at = storage::epoch_now().unwrap_or_default();
    let outcome = if err_msg.is_some() {
        AutomationRunOutcome::Error
    } else if skipped {
        AutomationRunOutcome::SkippedNoChange
    } else {
        AutomationRunOutcome::Success
    };

    let report_path = if !dry_run && outcome == AutomationRunOutcome::Success && !prev.is_empty() {
        let _ = store.write_snapshot(&task.id, &prev);
        store.write_report(&task.id, finished_at, &prev).ok()
    } else {
        None
    };

    let watch_fp = if let AutomationTrigger::FileWatch { ref paths, .. } = task.trigger {
        Some(compute_file_watch_fingerprint(&task.workspace, paths))
    } else {
        None
    };

    let summary = if let Some(e) = err_msg {
        e
    } else if skipped {
        diff_summary
            .clone()
            .unwrap_or_else(|| "Изменений не обнаружено — доставка пропущена.".into())
    } else {
        prev.chars().take(480).collect()
    };

    let rec = AutomationRunRecord {
        task_id: task.id.clone(),
        started_at,
        finished_at,
        outcome,
        summary,
        diff_summary,
        report_path,
        delivery_note: if delivery_notes.is_empty() {
            None
        } else {
            Some(delivery_notes.join(", "))
        },
        steps_executed,
    };
    if !dry_run {
        store.record_run(&rec, new_hash, watch_fp)?;
    }
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn all_builtin_templates_instantiate_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        for tpl in BUILTIN_AUTOMATION_TEMPLATES {
            let task = instantiate_template(
                tpl.id,
                &format!("t-{}", tpl.id),
                "rust-topic",
                None,
                tmp.path().to_path_buf(),
                CronDelivery::None,
            )
            .unwrap();
            assert!(!task.steps.is_empty());
            assert!(
                task.steps
                    .iter()
                    .any(|s| matches!(s, AutomationStep::AgentPrompt { .. })),
                "template {} must execute KAIC AgentPrompt",
                tpl.id
            );
        }
        let custom = create_prompt_automation(
            "custom-check",
            "Проверь ошибки компиляции",
            AutomationTrigger::Manual,
            tmp.path().to_path_buf(),
            false,
            true,
            true,
            CronDelivery::None,
        )
        .unwrap();
        assert_eq!(custom.steps.len(), 3);
    }

    #[tokio::test]
    async fn webhook_trigger_payload_reaches_agent_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let store = AutomationStore::open(&data.join("automations"));
        let task = instantiate_template(
            "webhook-agent",
            "wh-pr",
            "Проверь PR",
            None,
            tmp.path().to_path_buf(),
            CronDelivery::None,
        )
        .unwrap();
        store.create(task.clone()).unwrap();
        let rec = execute_automation_task_with_payload(
            &store,
            &data,
            &task,
            &WebSearchConfig::default(),
            Some(r#"{"pr":42,"title":"fix allocator"}"#),
            false,
            &Cancel::default(),
            |prompt, _, _, _| Box::pin(async move { Ok(format!("ANALYZED:{prompt}")) }),
        )
        .await
        .unwrap();
        assert_eq!(rec.outcome, AutomationRunOutcome::Success);
        assert!(rec.summary.contains("fix allocator"));
    }

    #[test]
    fn file_watch_trigger_detects_modifications() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let f = ws.join("Cargo.toml");
        fs::write(&f, "version = \"0.1.0\"\n").unwrap();

        let store = AutomationStore::open(&data.join("automations"));
        store
            .create(AutomationTask {
                id: "watch-cargo".into(),
                name: "Watch".into(),
                description: "".into(),
                trigger: AutomationTrigger::FileWatch {
                    paths: vec!["Cargo.toml".into()],
                    poll_secs: 5,
                },
                steps: vec![AutomationStep::AgentPrompt {
                    id: "p".into(),
                    prompt: "check".into(),
                    local_first: true,
                    read_only: true,
                }],
                workspace: ws.clone(),
                enabled: true,
                allow_web: false,
                local_first: true,
                created_at: 100,
                last_run_at: Some(100),
                last_status: None,
                last_snapshot_sha256: None,
                last_watch_fingerprint: None,
                run_count: 0,
            })
            .unwrap();

        assert!(store.due_tasks(200).unwrap().is_empty());
        fs::write(&f, "version = \"0.2.0\"\n").unwrap();
        assert_eq!(store.due_tasks(200).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn web_research_diff_gate_skips_duplicate_delivery() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let webhook_hits = Arc::new(AtomicUsize::new(0));
        let wh_hits = webhook_hits.clone();

        let srv = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let wh = wh_hits.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (ct, body) = if first.starts_with("POST /hook") {
                        wh.fetch_add(1, Ordering::SeqCst);
                        ("application/json", r#"{"ok":true}"#.to_string())
                    } else if first.contains("/search") {
                        (
                            "application/json",
                            serde_json::to_string(&json!({
                                "results": [{
                                    "url": "https://example.org/rust",
                                    "title": "Rust 1.96 Released",
                                    "content": "Stable snapshot text."
                                }]
                            }))
                            .unwrap(),
                        )
                    } else {
                        ("text/plain", "ok".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let store = AutomationStore::open(&data.join("automations"));
        let out_file = tmp.path().join("out.md");
        let task = AutomationTask {
            id: "news-watch".into(),
            name: "News".into(),
            description: "".into(),
            trigger: AutomationTrigger::Manual,
            steps: vec![
                AutomationStep::WebResearch {
                    id: "s1".into(),
                    query: "Rust 1.96".into(),
                    focus: SearchFocus::News,
                    time_range: SearchTimeRange::Any,
                    provider: SearchProviderKind::Searxng,
                    deep: false,
                    fetch_top_n: 0,
                },
                AutomationStep::DiffGate {
                    mode: DiffGateMode::OnChange,
                    keyword: None,
                },
                AutomationStep::Deliver {
                    target: CronDelivery::Webhook {
                        url: format!("{base}/hook"),
                    },
                },
                AutomationStep::Deliver {
                    target: CronDelivery::File {
                        path: out_file.clone(),
                    },
                },
            ],
            workspace: tmp.path().to_path_buf(),
            enabled: true,
            allow_web: false,
            local_first: true,
            created_at: 1000,
            last_run_at: None,
            last_status: None,
            last_snapshot_sha256: None,
            last_watch_fingerprint: None,
            run_count: 0,
        };
        store.create(task.clone()).unwrap();

        let scfg = WebSearchConfig {
            allow_external: false,
            allow_loopback_for_tests: true,
            data_dir: Some(data.clone()),
            cache_ttl_secs: 0,
            timeout_secs: 5,
            endpoint_override: Some(base.clone()),
        };

        // Run 1: novelty -> Success + webhook delivered + report saved
        let r1 = execute_automation_task(
            &store,
            &data,
            &task,
            &scfg,
            false,
            &Cancel::default(),
            |_, _, _, _| Box::pin(async { Ok(String::new()) }),
        )
        .await
        .unwrap();
        assert_eq!(r1.outcome, AutomationRunOutcome::Success);
        assert!(r1.report_path.is_some());
        assert!(out_file.is_file());
        assert_eq!(webhook_hits.load(Ordering::SeqCst), 1);

        // Run 2: identical search output -> SkippedNoChange + NO second webhook!
        let r2 = execute_automation_task(
            &store,
            &data,
            &task,
            &scfg,
            false,
            &Cancel::default(),
            |_, _, _, _| Box::pin(async { Ok(String::new()) }),
        )
        .await
        .unwrap();
        assert_eq!(r2.outcome, AutomationRunOutcome::SkippedNoChange);
        assert_eq!(webhook_hits.load(Ordering::SeqCst), 1);

        srv.abort();
    }
}
