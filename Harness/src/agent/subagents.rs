//! Ограниченное делегирование подзадач (до трёх подзадач на делегацию, права файлов и кода не выше родительских,
//! без гонок записи, с фиксацией SHA-256 артефактов для точечной верификации).
use super::{
    AgentLimits, AgentModelBackend, AgentPolicy, AgentStreamEvent, ApprovalGate, ExecPolicy,
    ProviderKind, WorkspaceGuard, observability, run_agent_inner,
};
use crate::network::Cancel;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

pub const MAX_SUBTASKS: usize = super::MAX_AGENT_SEATS - 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Coordinator,
    Researcher,
    Architect,
    Implementer,
    Debugger,
    Reviewer,
    Tester,
    Verifier,
    PerformanceEngineer,
    DocumentationEngineer,
    Custom(String),
}

impl AgentRole {
    pub fn parse_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "implementer" | "worker" | "executor" => Self::Implementer,
            "coordinator" | "lead" | "orchestrator" => Self::Coordinator,
            "researcher" | "explorer" => Self::Researcher,
            "architect" | "designer" => Self::Architect,
            "debugger" | "debug" => Self::Debugger,
            "reviewer" | "review" => Self::Reviewer,
            "tester" | "qa" => Self::Tester,
            "verifier" | "verify" => Self::Verifier,
            "performance" | "perf" | "performance_engineer" => Self::PerformanceEngineer,
            "docs" | "documentation" | "documentation_engineer" => Self::DocumentationEngineer,
            _ => Self::Custom(raw.trim().to_string()),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Coordinator => "coordinator".into(),
            Self::Researcher => "researcher".into(),
            Self::Architect => "architect".into(),
            Self::Implementer => "implementer".into(),
            Self::Debugger => "debugger".into(),
            Self::Reviewer => "reviewer".into(),
            Self::Tester => "tester".into(),
            Self::Verifier => "verifier".into(),
            Self::PerformanceEngineer => "performance_engineer".into(),
            Self::DocumentationEngineer => "documentation_engineer".into(),
            Self::Custom(s) => s.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubtaskSpec {
    pub title: String,
    pub instructions: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub exec_policy: Option<String>,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub max_steps: Option<usize>,
    #[serde(default)]
    pub max_wall_secs: Option<u64>,
    #[serde(default)]
    pub max_tool_calls: Option<usize>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubtaskRecord {
    pub id: String,
    pub parent_id: String,
    pub title: String,
    #[serde(default)]
    pub role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    pub requested_policy: AgentPolicy,
    pub effective_policy: AgentPolicy,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    pub provider: ProviderKind,
    pub model: String,
    pub status: String,
    pub summary: String,
    #[serde(default)]
    pub changed_files: Vec<String>,
    /// SHA-256 версий файлов на момент завершения подзадачи.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifact_hashes: BTreeMap<String, String>,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_evidence: Option<String>,
    /// Точные SHA-256 версий файлов, к которым относится `verified = true`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub verified_file_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: u64,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usage: Option<super::budget::SubagentBudgetUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<super::budget::SubagentTerminationReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial_findings: Vec<String>,
}

impl SubtaskRecord {
    pub fn number(&self) -> Option<usize> {
        self.id.rsplit_once("-sub-")?.1.parse().ok()
    }

    pub fn status_label(&self) -> &'static str {
        match (self.verified, self.status.as_str()) {
            (true, _) => "проверено",
            (_, "queued") => "в очереди",
            (_, "running") => "в работе",
            (_, "completed_unverified") => "готово, ждёт проверки",
            (_, "partial_budget") => "частично (бюджет)",
            (_, "invalidated_after_edit") => "нужна повторная проверка",
            (_, "cancelled") => "отменено",
            (_, "blocked") => "заблокировано",
            (_, "failed") => "ошибка",
            _ => "неизвестный статус",
        }
    }
}

pub(super) fn requested_policy(
    spec: &SubtaskSpec,
    parent_policy: AgentPolicy,
) -> Result<AgentPolicy> {
    Ok(spec
        .policy
        .as_deref()
        .map(AgentPolicy::parse_str)
        .transpose()?
        .unwrap_or(if spec.owned_paths.is_empty() {
            AgentPolicy::ReadOnly
        } else {
            parent_policy
        }))
}

pub fn parse_subtasks(args: &Value) -> Result<Vec<SubtaskSpec>> {
    let raw = args["subtasks"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Для delegate_subtasks требуется массив subtasks"))?;
    if raw.is_empty() {
        bail!("Список подзадач не может быть пустым");
    }
    if raw.len() > MAX_SUBTASKS {
        bail!(
            "Превышен лимит подзадач: запрошено {}, максимум {MAX_SUBTASKS}",
            raw.len()
        );
    }
    let mut specs = Vec::with_capacity(raw.len());
    for item in raw {
        let spec: SubtaskSpec = serde_json::from_value(item.clone())
            .map_err(|e| anyhow::anyhow!("Некорректное описание подзадачи: {e}"))?;
        if spec.title.trim().is_empty() || spec.instructions.trim().is_empty() {
            bail!("Каждая подзадача должна иметь непустые title и instructions");
        }
        specs.push(spec);
    }
    Ok(specs)
}

/// Проверяем отсутствие гонки писателей: если подзадачи претендуют на запись,
/// их `owned_paths` должны быть явно заданы и не пересекаться.
pub fn validate_subtask_ownership(specs: &[SubtaskSpec]) -> Result<()> {
    validate_ownership_with_parent(specs, AgentPolicy::ReadOnly)
}

fn validate_ownership_with_parent(specs: &[SubtaskSpec], parent_policy: AgentPolicy) -> Result<()> {
    let mut write_paths: HashSet<String> = HashSet::new();
    let mut writer_count = 0usize;
    for spec in specs {
        let req_policy = requested_policy(spec, parent_policy)?;
        if req_policy > AgentPolicy::ReadOnly {
            writer_count += 1;
            if specs.len() > 1 && spec.owned_paths.is_empty() {
                bail!(
                    "Отклонено (конфликт владения путями): пишущая подзадача «{}» должна явно указать непересекающиеся owned_paths",
                    spec.title
                );
            }
            for p in &spec.owned_paths {
                let norm = normalize_rel(p);
                if (norm.is_empty() || norm == ".") && (writer_count > 1 || specs.len() > 1) {
                    bail!(
                        "Отклонено (конфликт владения путями): широкий путь «{p}» в подзадаче «{}»",
                        spec.title
                    );
                }
                for existing in &write_paths {
                    if paths_overlap(existing, &norm) {
                        bail!(
                            "Отклонено (конфликт владения путями): «{norm}» пересекается с «{existing}»; параллельная запись в один файл запрещена"
                        );
                    }
                }
                write_paths.insert(norm);
            }
        }
    }
    Ok(())
}

pub fn normalize_rel(p: &str) -> String {
    p.trim()
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

pub fn normalize_owned_for_workspace(p: &str, ws_root: &std::path::Path) -> String {
    let trimmed = p.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "." || trimmed == "*" {
        return ".".into();
    }
    let path_obj = std::path::Path::new(trimmed);
    if path_obj.is_absolute() {
        if path_obj == ws_root {
            return ".".into();
        }
        if let Ok(stripped) = path_obj.strip_prefix(ws_root) {
            let rel = normalize_rel(&stripped.to_string_lossy());
            return if rel.is_empty() { ".".into() } else { rel };
        }
        if let Ok(canon_ws) = ws_root.canonicalize() {
            if path_obj == canon_ws {
                return ".".into();
            }
            if let Ok(stripped) = path_obj.strip_prefix(&canon_ws) {
                let rel = normalize_rel(&stripped.to_string_lossy());
                return if rel.is_empty() { ".".into() } else { rel };
            }
        }
    }
    let rel = normalize_rel(trimmed);
    if let Some(ws_name) = ws_root.file_name().and_then(|s| s.to_str()) {
        if rel == ws_name && !ws_root.join(ws_name).exists() {
            return ".".into();
        }
        let prefix = format!("{ws_name}/");
        if let Some(after) = rel.strip_prefix(&prefix)
            && !ws_root.join(ws_name).exists()
        {
            return if after.is_empty() {
                ".".into()
            } else {
                after.to_string()
            };
        }
    }
    rel
}

pub fn paths_overlap(a: &str, b: &str) -> bool {
    if a.is_empty() || a == "." || a == "*" || b.is_empty() || b == "." || b == "*" {
        return true;
    }
    a == b || a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

/// Направленная проверка: находится ли целевой путь `target` внутри `owned`
/// (равен ему, является его подпутём, либо `owned` покрывает весь workspace `"."`).
pub fn is_path_owned(owned: &str, target: &str) -> bool {
    if owned.is_empty() || owned == "." || owned == "*" {
        return true;
    }
    target == owned || target.starts_with(&format!("{owned}/"))
}

/// Строит топологические волны исполнения по зависимостям `depends_on` (алгоритм Кана).
/// Ссылки разрешаются по точному `title` либо по 1-based индексу (`"1"`, `"2"`, ...).
pub fn schedule_dependency_waves(specs: &[SubtaskSpec]) -> Result<Vec<Vec<usize>>> {
    let n = specs.len();
    if n == 0 {
        return Ok(Vec::new());
    }
    let mut title_to_idx: HashMap<&str, usize> = HashMap::with_capacity(n);
    for (idx, spec) in specs.iter().enumerate() {
        title_to_idx.entry(spec.title.trim()).or_insert(idx);
    }

    let mut indegree = vec![0usize; n];
    let mut dependents = vec![Vec::<usize>::new(); n];
    for (idx, spec) in specs.iter().enumerate() {
        let mut seen_deps = HashSet::new();
        for raw_dep in &spec.depends_on {
            let dep_key = raw_dep.trim();
            if dep_key.is_empty() {
                bail!(
                    "Подзадача «{}» содержит пустую зависимость в depends_on",
                    spec.title
                );
            }
            let target_idx = if let Some(&ti) = title_to_idx.get(dep_key) {
                ti
            } else if let Ok(one_based) = dep_key.parse::<usize>()
                && one_based >= 1
                && one_based <= n
            {
                one_based - 1
            } else {
                bail!(
                    "Неизвестная зависимость «{dep_key}» в подзадаче «{}»",
                    spec.title
                );
            };
            if target_idx == idx {
                bail!("Самозависимость запрещена в подзадаче «{}»", spec.title);
            }
            if seen_deps.insert(target_idx) {
                dependents[target_idx].push(idx);
                indegree[idx] += 1;
            }
        }
    }

    let mut waves = Vec::new();
    let mut current: Vec<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    let mut visited = 0usize;
    while !current.is_empty() {
        visited += current.len();
        let mut next = Vec::new();
        for &u in &current {
            for &v in &dependents[u] {
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    next.push(v);
                }
            }
        }
        next.sort_unstable();
        waves.push(current);
        current = next;
    }
    if visited != n {
        bail!("Обнаружен цикл в графе зависимостей подзадач (depends_on)");
    }
    Ok(waves)
}

pub(super) fn prepare_subtasks(
    specs: &mut [SubtaskSpec],
    guard: &WorkspaceGuard,
    parent_policy: AgentPolicy,
) -> Result<()> {
    for spec in &mut *specs {
        if let Some(exec) = &spec.exec_policy {
            ExecPolicy::parse_str(exec)?;
        }
        for path in &mut spec.owned_paths {
            if path.trim().is_empty() {
                bail!(
                    "owned_paths содержит пустой путь у подзадачи «{}»",
                    spec.title
                );
            }
            let normalized = normalize_owned_for_workspace(path, guard.root());
            let parts = guard.relative_segments(&normalized, false)?;
            *path = if parts.is_empty() {
                ".".into()
            } else {
                parts.join("/")
            };
        }
    }
    schedule_dependency_waves(specs)?;
    validate_ownership_with_parent(specs, parent_policy)
}

#[allow(clippy::too_many_arguments)]
pub async fn run_subtasks(
    backend: &mut dyn AgentModelBackend,
    guard: &WorkspaceGuard,
    parent_id: &str,
    parent_file_policy: AgentPolicy,
    parent_exec_policy: ExecPolicy,
    dynamic_interaction_enabled: bool,
    mut specs: Vec<SubtaskSpec>,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<(Vec<SubtaskRecord>, Value)> {
    prepare_subtasks(&mut specs, guard, parent_file_policy)?;
    let limits = AgentLimits {
        dynamic_interaction_enabled,
        ..AgentLimits::default()
    };
    run_subtask_batch(
        backend,
        guard,
        parent_id,
        1,
        parent_file_policy,
        parent_exec_policy,
        &limits,
        specs,
        None,
        cancel,
        approvals,
        emit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn execute_prepared_subtask(
    backend: &mut dyn AgentModelBackend,
    guard: &WorkspaceGuard,
    mut rec: SubtaskRecord,
    effective_exec: ExecPolicy,
    instructions: String,
    limits: &AgentLimits,
    seat_slot: usize,
    swarm_budget: Option<&super::swarm::Budget>,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> SubtaskRecord {
    rec.started_at_ms = observability::now_epoch_ms();
    if cancel.is_cancelled() {
        rec.status = "cancelled".into();
        rec.summary = "Отменено вместе с родительской задачей".into();
        rec.finished_at_ms = observability::now_epoch_ms();
        rec.duration_ms = rec.finished_at_ms.saturating_sub(rec.started_at_ms);
        emit(AgentStreamEvent::Subtask(rec.clone()));
        return rec;
    }
    if swarm_budget.is_some_and(|budget| budget.exhausted()) {
        rec.status = "blocked".into();
        rec.summary = "Общий бюджет команды исчерпан".into();
        rec.finished_at_ms = observability::now_epoch_ms();
        rec.duration_ms = rec.finished_at_ms.saturating_sub(rec.started_at_ms);
        emit(AgentStreamEvent::Subtask(rec.clone()));
        return rec;
    }

    rec.status = "running".into();
    rec.summary = "Выполняется…".into();
    emit(AgentStreamEvent::Subtask(rec.clone()));
    let role_enum = AgentRole::parse_str(&rec.role);
    let budget_override = super::budget::SubagentBudgetOverride {
        max_steps: None,
        max_wall_secs: None,
        max_tool_calls: None,
        max_tokens: None,
    };
    let allocated = match super::budget::allocate_subagent_budget(
        &role_enum,
        budget_override,
        limits,
        cancel.deadline(),
        std::time::Instant::now(),
        &limits.subagent_budget_policy,
    ) {
        Ok(b) => b,
        Err(msg) => {
            rec.status = "partial_budget".into();
            rec.summary = msg.clone();
            rec.termination_reason =
                Some(super::budget::SubagentTerminationReason::ParentReserveReached);
            rec.partial_findings.push(msg);
            rec.finished_at_ms = observability::now_epoch_ms();
            rec.duration_ms = rec.finished_at_ms.saturating_sub(rec.started_at_ms);
            emit(AgentStreamEvent::Subtask(rec.clone()));
            return rec;
        }
    };
    execute_prepared_subtask_with_budget(
        backend,
        guard,
        rec,
        effective_exec,
        instructions,
        limits,
        allocated,
        seat_slot,
        swarm_budget,
        cancel,
        approvals,
        emit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_prepared_subtask_with_budget(
    backend: &mut dyn AgentModelBackend,
    guard: &WorkspaceGuard,
    mut rec: SubtaskRecord,
    effective_exec: ExecPolicy,
    instructions: String,
    limits: &AgentLimits,
    allocated: super::budget::AllocatedSubagentBudget,
    seat_slot: usize,
    swarm_budget: Option<&super::swarm::Budget>,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> SubtaskRecord {
    // Субагенты ВСЕГДА получают жёстко ограниченный бюджет от SubagentBudgetManager,
    // даже если родитель работает с FullAccess / ExecPolicy::Unrestricted / Persistent.
    let mut sub_limits = AgentLimits {
        max_steps: allocated.max_steps,
        max_wall_secs: allocated.max_wall_secs,
        max_total_tool_calls: allocated.max_tool_calls,
        max_repeat_failures: 3,
        max_tool_output_bytes: 24 * 1024,
        no_progress_step_limit: allocated.max_no_progress_steps,
        ..AgentLimits::default()
    };
    sub_limits.execution_mode = super::persistent::ExecutionMode::Standard;
    sub_limits.resource_budget = super::persistent::ResourceBudget {
        max_total_tokens: Some(allocated.max_tokens),
        max_model_calls: Some(allocated.max_steps.saturating_add(4)),
        ..limits.resource_budget.clone()
    };
    sub_limits.subagent_budget_policy = limits.subagent_budget_policy.clone();
    sub_limits.pause_signal = limits.pause_signal.clone();
    sub_limits.persistent_checkpoint_interval_steps = limits.persistent_checkpoint_interval_steps;
    sub_limits.persistent_max_provider_retries = limits.persistent_max_provider_retries;
    sub_limits.max_context_tokens = limits.max_context_tokens;
    sub_limits.enable_grammar_fallback = limits.enable_grammar_fallback;
    sub_limits.dynamic_interaction_enabled = limits.dynamic_interaction_enabled;
    sub_limits.sandbox_mode = limits.sandbox_mode;
    sub_limits.lsp_enabled = limits.lsp_enabled;
    sub_limits.allow_external_docs = limits.allow_external_docs;
    sub_limits.allow_web_search = limits.allow_web_search;
    sub_limits.connectors_config_path = limits.connectors_config_path.clone();
    sub_limits.automations_dir = limits.automations_dir.clone();
    sub_limits.plugins_dir = limits.plugins_dir.clone();
    sub_limits.isolate_concurrent_writers = limits.isolate_concurrent_writers;
    sub_limits.max_backend_retries = limits.max_backend_retries;
    sub_limits.retry_base_backoff_ms = limits.retry_base_backoff_ms;
    let owned_filter = (!rec.owned_paths.is_empty()).then_some(rec.owned_paths.as_slice());
    let sub_prompt = format!(
        "Подзадача {} ({}, роль: {}).\nБюджет: не более {} шагов, {} вызовов инструментов, {} с.\nИнструкции: {instructions}\nОграничение прав файлов: {}; исполнения кода: {}. Ответь кратко по фактам из инструментов.",
        rec.id,
        rec.title,
        rec.role,
        allocated.max_steps,
        allocated.max_tool_calls,
        allocated.max_wall_secs,
        rec.effective_policy.label_en(),
        effective_exec.label_en()
    );
    let seat_label = format!("agent-{} ({})", seat_slot + 1, rec.title);
    let sub_cancel = cancel.with_deadline(allocated.effective_deadline);
    let mut last_seat = None;
    let result = run_agent_inner(
        backend,
        guard,
        &rec.id,
        seat_slot as u8,
        &seat_label,
        &crate::storage::Message::user(sub_prompt),
        &[],
        rec.effective_policy,
        effective_exec,
        sub_limits,
        false,
        owned_filter,
        swarm_budget,
        &sub_cancel,
        approvals,
        &mut |event| {
            if let AgentStreamEvent::SeatUpdate(seat) = &event {
                last_seat = Some(seat.clone());
            }
            emit(event);
        },
    )
    .await;
    rec.finished_at_ms = observability::now_epoch_ms();
    rec.duration_ms = rec.finished_at_ms.saturating_sub(rec.started_at_ms);
    match result {
        Ok(result) => {
            let term_reason = if result.cancelled || cancel.is_cancelled() {
                super::budget::SubagentTerminationReason::Cancelled
            } else if result.blocked {
                result
                    .subagent_termination_reason
                    .unwrap_or(super::budget::SubagentTerminationReason::StepBudgetExhausted)
            } else {
                super::budget::SubagentTerminationReason::Completed
            };
            rec.termination_reason = Some(term_reason);
            rec.partial_findings = result.partial_findings.clone();
            rec.budget_usage = Some(super::budget::SubagentBudgetUsage {
                steps_used: result.telemetry.model_calls,
                max_steps: allocated.max_steps,
                tool_calls_used: result.telemetry.tool_calls_total,
                max_tool_calls: allocated.max_tool_calls,
                tokens_used: result.telemetry.estimated_prompt_tokens_peak as u64
                    + result.telemetry.output_tokens_reported as u64,
                max_tokens: allocated.max_tokens,
                wall_ms: rec.duration_ms,
                max_wall_secs: allocated.max_wall_secs,
                termination_reason: term_reason,
                partial_findings: result.partial_findings.clone(),
            });
            rec.status = if term_reason == super::budget::SubagentTerminationReason::Cancelled {
                "cancelled"
            } else if term_reason.is_budget_stop() {
                "partial_budget"
            } else if result.blocked {
                "blocked"
            } else {
                "completed_unverified"
            }
            .into();
            let targets = if result.changed_files.is_empty() {
                &rec.owned_paths
            } else {
                &result.changed_files
            };
            for target in targets {
                if let Ok((rel, sha)) = guard.hash_file_no_follow(target) {
                    rec.artifact_hashes.insert(normalize_rel(&rel), sha);
                }
            }
            rec.changed_files = result.changed_files;
            rec.summary = if term_reason.is_budget_stop() && !result.partial_findings.is_empty() {
                format!(
                    "{} ({}). Частичные находки:\n- {}",
                    result.final_text,
                    term_reason.label_ru(),
                    result.partial_findings.join("\n- ")
                )
            } else {
                result.final_text
            };
        }
        Err(error) => {
            rec.status = "failed".into();
            rec.termination_reason = Some(super::budget::SubagentTerminationReason::Error);
            rec.summary = format!("Ошибка подзадачи: {error:#}");
            rec.budget_usage = Some(super::budget::SubagentBudgetUsage {
                steps_used: 0,
                max_steps: allocated.max_steps,
                tool_calls_used: 0,
                max_tool_calls: allocated.max_tool_calls,
                tokens_used: 0,
                max_tokens: allocated.max_tokens,
                wall_ms: rec.duration_ms,
                max_wall_secs: allocated.max_wall_secs,
                termination_reason: super::budget::SubagentTerminationReason::Error,
                partial_findings: vec![],
            });
        }
    }
    if let Some(mut seat) = last_seat {
        seat.pointer.active = false;
        seat.keyboard.typing = false;
        seat.control_live = false;
        seat.status = rec.status_label().into();
        emit(AgentStreamEvent::SeatUpdate(seat));
    }
    emit(AgentStreamEvent::Subtask(rec.clone()));
    rec
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_subtask_batch(
    backend: &mut dyn AgentModelBackend,
    guard: &WorkspaceGuard,
    parent_id: &str,
    first_number: usize,
    parent_file_policy: AgentPolicy,
    parent_exec_policy: ExecPolicy,
    limits: &AgentLimits,
    specs: Vec<SubtaskSpec>,
    swarm: Option<(&super::swarm::Budget, usize)>,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<(Vec<SubtaskRecord>, Value)> {
    let waves = schedule_dependency_waves(&specs)?;
    let total_waves = waves.len();
    let specs_snapshot = specs.clone();
    let n = specs.len();
    let persist_dir = limits
        .multi_agent_session_dir
        .as_deref()
        .or(limits.checkpoint_dir.as_deref());
    let created_at_ms = observability::now_epoch_ms();
    let mut queued: Vec<
        Option<(
            SubtaskRecord,
            ExecPolicy,
            String,
            super::budget::SubagentBudgetOverride,
        )>,
    > = Vec::with_capacity(n);
    for (idx, spec) in specs.into_iter().enumerate() {
        let requested_policy = requested_policy(&spec, parent_file_policy)?;
        let requested_exec = spec
            .exec_policy
            .as_deref()
            .map(ExecPolicy::parse_str)
            .transpose()?
            .unwrap_or(parent_exec_policy);
        let role = spec
            .role
            .as_deref()
            .map(|r| AgentRole::parse_str(r).label())
            .unwrap_or_else(|| {
                if requested_policy == AgentPolicy::ReadOnly {
                    AgentRole::Researcher.label()
                } else {
                    AgentRole::Implementer.label()
                }
            });
        let record = SubtaskRecord {
            id: format!("{parent_id}-sub-{}", first_number + idx),
            parent_id: parent_id.into(),
            title: spec.title,
            role,
            depends_on: spec.depends_on,
            requested_policy,
            effective_policy: parent_file_policy.cap(requested_policy),
            owned_paths: spec.owned_paths,
            provider: backend.provider_kind(),
            model: backend.model_label().into(),
            status: "queued".into(),
            summary: "Ожидает своего места в очереди".into(),
            changed_files: vec![],
            artifact_hashes: BTreeMap::new(),
            verified: false,
            verification_evidence: None,
            verified_file_hashes: BTreeMap::new(),
            started_at_ms: 0,
            finished_at_ms: 0,
            duration_ms: 0,
            budget_usage: None,
            termination_reason: None,
            partial_findings: Vec::new(),
        };
        let budget_ov = super::budget::SubagentBudgetOverride {
            max_steps: spec.max_steps,
            max_wall_secs: spec.max_wall_secs,
            max_tool_calls: spec.max_tool_calls,
            max_tokens: spec.max_tokens,
        };
        emit(AgentStreamEvent::Subtask(record.clone()));
        queued.push(Some((
            record,
            parent_exec_policy.cap(requested_exec),
            spec.instructions,
            budget_ov,
        )));
    }

    let mut finished_by_idx: Vec<Option<SubtaskRecord>> = vec![None; n];
    for (wave_idx, wave) in waves.into_iter().enumerate() {
        let writing_in_wave = wave
            .iter()
            .filter(|&&idx| {
                queued[idx]
                    .as_ref()
                    .is_some_and(|(rec, _, _, _)| rec.effective_policy != AgentPolicy::ReadOnly)
            })
            .count();
        let isolate_wave = limits.isolate_concurrent_writers && writing_in_wave >= 2;
        if wave.len() >= 2
            && !cancel.is_cancelled()
            && !swarm.is_some_and(|(budget, _)| budget.exhausted())
            && let Some(cloned_backends) = (0..wave.len())
                .map(|_| backend.clone_for_parallel())
                .collect::<Option<Vec<_>>>()
        {
            let mut iso_boxes = Vec::new();
            let mut iso_guards = Vec::new();
            if isolate_wave {
                for &idx in &wave {
                    if let Some((rec, _, _, _)) = &queued[idx] {
                        let iso = super::multi_agent::IsolatedEditWorkspace::create(
                            guard.root(),
                            &rec.id,
                            &rec.owned_paths,
                        )?;
                        let iso_guard = iso.guard()?;
                        iso_boxes.push(iso);
                        iso_guards.push(iso_guard);
                    }
                }
            }
            let mut futs = Vec::with_capacity(wave.len());
            for (pos, (&idx, mut worker_backend)) in
                wave.iter().zip(cloned_backends.into_iter()).enumerate()
            {
                let (rec, effective_exec, instructions, budget_ov) =
                    queued[idx].take().expect("queued item");
                let seat_slot =
                    (swarm.map_or(first_number, |(_, slot)| slot) + idx - 1) % MAX_SUBTASKS + 1;
                let swarm_budget = swarm.map(|(b, _)| b);
                let target_guard = if isolate_wave {
                    &iso_guards[pos]
                } else {
                    guard
                };
                futs.push(async move {
                    let mut buffered: Vec<AgentStreamEvent> = Vec::new();
                    let role_enum = AgentRole::parse_str(&rec.role);
                    let out = match super::budget::allocate_subagent_budget(
                        &role_enum,
                        budget_ov,
                        limits,
                        cancel.deadline(),
                        std::time::Instant::now(),
                        &limits.subagent_budget_policy,
                    ) {
                        Ok(allocated) => {
                            execute_prepared_subtask_with_budget(
                                worker_backend.as_mut(),
                                target_guard,
                                rec,
                                effective_exec,
                                instructions,
                                limits,
                                allocated,
                                seat_slot,
                                swarm_budget,
                                cancel,
                                approvals,
                                &mut |ev| buffered.push(ev),
                            )
                            .await
                        }
                        Err(msg) => {
                            let mut blocked = rec;
                            blocked.started_at_ms = observability::now_epoch_ms();
                            blocked.finished_at_ms = blocked.started_at_ms;
                            blocked.status = "partial_budget".into();
                            blocked.summary = msg.clone();
                            blocked.termination_reason = Some(
                                super::budget::SubagentTerminationReason::ParentReserveReached,
                            );
                            blocked.partial_findings.push(msg);
                            buffered.push(AgentStreamEvent::Subtask(blocked.clone()));
                            blocked
                        }
                    };
                    (idx, out, buffered)
                });
            }
            let results = futures_util::future::join_all(futs).await;
            if isolate_wave {
                let mut pairs = Vec::with_capacity(results.len());
                let mut indices = Vec::with_capacity(results.len());
                for ((idx, rec, buffered), iso) in results.into_iter().zip(iso_boxes.into_iter()) {
                    for ev in buffered {
                        emit(ev);
                    }
                    indices.push(idx);
                    pairs.push((rec, iso));
                }
                let merge_res = super::multi_agent::merge_isolated_wave_changes(guard, &mut pairs);
                for (idx, (mut rec, _iso)) in indices.into_iter().zip(pairs.into_iter()) {
                    if let Err(ref err) = merge_res {
                        rec.status = "blocked".into();
                        rec.summary = format!("Конфликт слияния волны: {err:#}");
                    }
                    finished_by_idx[idx] = Some(rec);
                }
                if let Err(err) = merge_res {
                    if let Some(dir) = persist_dir {
                        let _ = super::multi_agent::save_multi_agent_session(
                            dir,
                            &super::multi_agent::MultiAgentSession {
                                session_id: parent_id.to_string(),
                                workspace: guard.root().display().to_string(),
                                file_policy: parent_file_policy,
                                exec_policy: parent_exec_policy,
                                created_at_ms,
                                updated_at_ms: observability::now_epoch_ms(),
                                status: "blocked".into(),
                                specs: specs_snapshot.clone(),
                                records: finished_by_idx.clone(),
                                next_wave_index: wave_idx,
                                total_waves,
                            },
                        );
                    }
                    return Err(err);
                }
            } else {
                for (idx, rec, buffered) in results {
                    for ev in buffered {
                        emit(ev);
                    }
                    finished_by_idx[idx] = Some(rec);
                }
            }
        } else {
            for idx in wave {
                let (rec, effective_exec, instructions, budget_ov) =
                    queued[idx].take().expect("queued item");
                let seat_slot =
                    (swarm.map_or(first_number, |(_, slot)| slot) + idx - 1) % MAX_SUBTASKS + 1;
                let role_enum = AgentRole::parse_str(&rec.role);
                let done = match super::budget::allocate_subagent_budget(
                    &role_enum,
                    budget_ov,
                    limits,
                    cancel.deadline(),
                    std::time::Instant::now(),
                    &limits.subagent_budget_policy,
                ) {
                    Ok(allocated) => {
                        execute_prepared_subtask_with_budget(
                            backend,
                            guard,
                            rec,
                            effective_exec,
                            instructions,
                            limits,
                            allocated,
                            seat_slot,
                            swarm.map(|(b, _)| b),
                            cancel,
                            approvals,
                            emit,
                        )
                        .await
                    }
                    Err(msg) => {
                        let mut blocked = rec;
                        blocked.started_at_ms = observability::now_epoch_ms();
                        blocked.finished_at_ms = blocked.started_at_ms;
                        blocked.status = "partial_budget".into();
                        blocked.summary = msg.clone();
                        blocked.termination_reason =
                            Some(super::budget::SubagentTerminationReason::ParentReserveReached);
                        blocked.partial_findings.push(msg);
                        emit(AgentStreamEvent::Subtask(blocked.clone()));
                        blocked
                    }
                };
                finished_by_idx[idx] = Some(done);
            }
        }
        if let Some(dir) = persist_dir {
            let status = if cancel.is_cancelled() {
                "paused_cancelled"
            } else if wave_idx + 1 >= total_waves {
                "completed"
            } else {
                "running"
            };
            let _ = super::multi_agent::save_multi_agent_session(
                dir,
                &super::multi_agent::MultiAgentSession {
                    session_id: parent_id.to_string(),
                    workspace: guard.root().display().to_string(),
                    file_policy: parent_file_policy,
                    exec_policy: parent_exec_policy,
                    created_at_ms,
                    updated_at_ms: observability::now_epoch_ms(),
                    status: status.into(),
                    specs: specs_snapshot.clone(),
                    records: finished_by_idx.clone(),
                    next_wave_index: wave_idx + 1,
                    total_waves,
                },
            );
        }
    }

    let mut records = Vec::with_capacity(n);
    let mut reports = Vec::with_capacity(n);
    for rec in finished_by_idx.into_iter().flatten() {
        reports.push(json!({
            "id": rec.id,
            "parent_id": rec.parent_id,
            "title": rec.title,
            "role": rec.role,
            "depends_on": rec.depends_on,
            "effective_policy": rec.effective_policy,
            "provider": rec.provider,
            "model": rec.model,
            "status": rec.status,
            "verified": rec.verified,
            "started_at_ms": rec.started_at_ms,
            "finished_at_ms": rec.finished_at_ms,
            "duration_ms": rec.duration_ms,
            "budget_usage": rec.budget_usage,
            "termination_reason": rec.termination_reason,
            "partial_findings": rec.partial_findings,
            "artifact_hashes": rec.artifact_hashes,
            "unverified_notice": "Итог дочерней задачи не подтверждён; оркестратор должен прочитать текущие версии файлов и прогнать целевую проверку, покрывающую эти файлы.",
            "changed_files": rec.changed_files,
            "summary": rec.summary,
        }));
        records.push(rec);
    }

    Ok((records, json!({ "subtask_results": reports })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownership_conflicts_include_normalized_paths_and_inferred_policy() {
        let root = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(root.path()).unwrap();
        let mut tasks = parse_subtasks(&json!({"subtasks": [
            {"title": "One", "instructions": "Edit the path", "owned_paths":["src//module.rs"]},
            {"title": "Two", "instructions": "Edit the path", "owned_paths":["src/./module.rs"]}
        ]}))
        .unwrap();
        assert!(prepare_subtasks(&mut tasks, &guard, AgentPolicy::WorkspaceWrite).is_err());
        assert!(
            tasks
                .iter()
                .all(|task| task.owned_paths == ["src/module.rs"])
        );
        prepare_subtasks(&mut tasks, &guard, AgentPolicy::ReadOnly).unwrap();
    }

    #[test]
    fn dependency_waves_order_and_reject_cycles() {
        let valid = vec![
            SubtaskSpec {
                title: "research".into(),
                instructions: "read".into(),
                role: Some("researcher".into()),
                depends_on: vec![],
                policy: None,
                exec_policy: None,
                owned_paths: vec![],
                ..Default::default()
            },
            SubtaskSpec {
                title: "impl".into(),
                instructions: "code".into(),
                role: Some("implementer".into()),
                depends_on: vec!["research".into()],
                policy: None,
                exec_policy: None,
                owned_paths: vec!["src/lib.rs".into()],
                ..Default::default()
            },
            SubtaskSpec {
                title: "verify".into(),
                instructions: "check".into(),
                role: Some("verifier".into()),
                depends_on: vec!["2".into()],
                policy: None,
                exec_policy: None,
                owned_paths: vec![],
                ..Default::default()
            },
        ];
        assert_eq!(
            schedule_dependency_waves(&valid).unwrap(),
            vec![vec![0], vec![1], vec![2]]
        );

        let cyclic = vec![
            SubtaskSpec {
                title: "a".into(),
                instructions: "x".into(),
                role: None,
                depends_on: vec!["b".into()],
                policy: None,
                exec_policy: None,
                owned_paths: vec![],
                ..Default::default()
            },
            SubtaskSpec {
                title: "b".into(),
                instructions: "y".into(),
                role: None,
                depends_on: vec!["a".into()],
                policy: None,
                exec_policy: None,
                owned_paths: vec![],
                ..Default::default()
            },
        ];
        assert!(schedule_dependency_waves(&cyclic).is_err());
    }

    #[tokio::test]
    async fn parallel_wave_records_overlapping_timestamps() {
        use crate::{llama::AgentTurnOutput, sse::StreamEvent};
        use std::{future::Future, pin::Pin, time::Duration};

        #[derive(Clone)]
        struct DelayedBackend;
        impl AgentModelBackend for DelayedBackend {
            fn provider_kind(&self) -> ProviderKind {
                ProviderKind::LocalLlama
            }
            fn model_label(&self) -> &str {
                "delayed-mock"
            }
            fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
                Some(Box::new(self.clone()))
            }
            fn turn<'a>(
                &'a mut self,
                _messages: &'a [Value],
                _tools: &'a [Value],
                _max_tokens: u32,
                _cancel: &'a Cancel,
                _on_event: &'a mut dyn FnMut(StreamEvent),
            ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(45)).await;
                    Ok(AgentTurnOutput {
                        text: "done".into(),
                        tool_calls: vec![],
                        hit_limit: false,
                        timings: None,
                    })
                })
            }
        }

        let root = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(root.path()).unwrap();
        let specs = vec![
            SubtaskSpec {
                title: "w1".into(),
                instructions: "task 1".into(),
                role: Some("researcher".into()),
                depends_on: vec![],
                policy: Some("read_only".into()),
                exec_policy: None,
                owned_paths: vec![],
                ..Default::default()
            },
            SubtaskSpec {
                title: "w2".into(),
                instructions: "task 2".into(),
                role: Some("reviewer".into()),
                depends_on: vec![],
                policy: Some("read_only".into()),
                exec_policy: None,
                owned_paths: vec![],
                ..Default::default()
            },
        ];
        let mut backend = DelayedBackend;
        let mut events = Vec::new();
        let (recs, _) = run_subtask_batch(
            &mut backend,
            &guard,
            "parent-1",
            1,
            AgentPolicy::WorkspaceWrite,
            ExecPolicy::ConfirmUserCode,
            &AgentLimits::default(),
            specs,
            None,
            &Cancel::default(),
            &ApprovalGate::deny_all(),
            &mut |ev| events.push(ev),
        )
        .await
        .unwrap();
        assert_eq!(recs.len(), 2);
        let overlap = recs[0].started_at_ms.max(recs[1].started_at_ms)
            < recs[0].finished_at_ms.min(recs[1].finished_at_ms);
        assert!(
            overlap,
            "timestamps must overlap: {:?} vs {:?}",
            (recs[0].started_at_ms, recs[0].finished_at_ms),
            (recs[1].started_at_ms, recs[1].finished_at_ms)
        );
    }

    #[tokio::test]
    async fn reviewer_subagent_with_full_access_and_unrestricted_stays_bounded_and_returns_partial_findings()
     {
        use crate::{
            llama::{AgentTurnOutput, ToolCall},
            sse::StreamEvent,
        };
        use std::{
            future::Future,
            pin::Pin,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };

        struct InfiniteReadReviewer {
            calls: Arc<AtomicUsize>,
        }
        impl AgentModelBackend for InfiniteReadReviewer {
            fn provider_kind(&self) -> ProviderKind {
                ProviderKind::LocalLlama
            }
            fn model_label(&self) -> &str {
                "looping-reviewer-mock"
            }
            fn turn<'a>(
                &'a mut self,
                _messages: &'a [Value],
                _tools: &'a [Value],
                _max_tokens: u32,
                _cancel: &'a Cancel,
                _on_event: &'a mut dyn FnMut(StreamEvent),
            ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    Ok(AgentTurnOutput {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: format!("c{n}"),
                            name: "read_file".into(),
                            arguments: r#"{"path":"target.txt"}"#.into(),
                        }],
                        hit_limit: false,
                        timings: None,
                    })
                })
            }
        }

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("target.txt"), "hello world\n").unwrap();
        let guard = WorkspaceGuard::new(root.path()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut backend = InfiniteReadReviewer {
            calls: calls.clone(),
        };
        let specs = vec![SubtaskSpec {
            title: "Independent review".into(),
            instructions: "Inspect target.txt endlessly".into(),
            role: Some("reviewer".into()),
            policy: Some("full_access".into()),
            exec_policy: Some("unrestricted".into()),
            ..Default::default()
        }];
        let mut events = Vec::new();
        let (recs, _) = run_subtask_batch(
            &mut backend,
            &guard,
            "parent-full",
            1,
            AgentPolicy::FullAccess,
            ExecPolicy::Unrestricted,
            &AgentLimits::unlimited(),
            specs,
            None,
            &Cancel::default(),
            &ApprovalGate::deny_all(),
            &mut |ev| events.push(ev),
        )
        .await
        .unwrap();
        assert_eq!(recs.len(), 1);
        let rec = &recs[0];
        assert_eq!(rec.status, "partial_budget", "got status={}", rec.status);
        let usage = rec.budget_usage.as_ref().expect("budget_usage populated");
        assert!((8..=10).contains(&usage.max_steps));
        assert!(usage.steps_used <= usage.max_steps);
        assert!(
            calls.load(Ordering::SeqCst) <= 9,
            "reviewer exceeded default 9-step cap: {}",
            calls.load(Ordering::SeqCst)
        );
        let reason = rec
            .termination_reason
            .expect("termination_reason populated");
        assert!(reason.is_budget_stop(), "unexpected reason: {reason:?}");
    }
}
