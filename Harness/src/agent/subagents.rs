//! Ограниченное делегирование подзадач (до трёх подзадач на делегацию, права файлов и кода не выше родительских,
//! без гонок записи, с фиксацией SHA-256 артефактов для точечной верификации).
use super::{
    AgentLimits, AgentModelBackend, AgentPolicy, AgentStreamEvent, ApprovalGate, ExecPolicy,
    ProviderKind, WorkspaceGuard, run_agent_inner,
};
use crate::network::Cancel;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

pub const MAX_SUBTASKS: usize = super::MAX_AGENT_SEATS - 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubtaskSpec {
    pub title: String,
    pub instructions: String,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub exec_policy: Option<String>,
    #[serde(default)]
    pub owned_paths: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubtaskRecord {
    pub id: String,
    pub parent_id: String,
    pub title: String,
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
            (_, "invalidated_after_edit") => "нужна повторная проверка",
            (_, "cancelled") => "отменено",
            (_, "blocked") => "заблокировано",
            (_, "failed") => "ошибка",
            _ => "неизвестный статус",
        }
    }
}

fn requested_policy(spec: &SubtaskSpec, parent_policy: AgentPolicy) -> Result<AgentPolicy> {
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
        cancel,
        approvals,
        emit,
    )
    .await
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
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<(Vec<SubtaskRecord>, Value)> {
    let mut records = Vec::with_capacity(specs.len());
    let mut reports = Vec::with_capacity(specs.len());

    let mut queue = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.into_iter().enumerate() {
        let requested_policy = requested_policy(&spec, parent_file_policy)?;
        let requested_exec = spec
            .exec_policy
            .as_deref()
            .map(ExecPolicy::parse_str)
            .transpose()?
            .unwrap_or(parent_exec_policy);
        let record = SubtaskRecord {
            id: format!("{parent_id}-sub-{}", first_number + idx),
            parent_id: parent_id.into(),
            title: spec.title,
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
        };
        queue.push((
            record,
            parent_exec_policy.cap(requested_exec),
            spec.instructions,
        ));
    }
    for (record, _, _) in &queue {
        emit(AgentStreamEvent::Subtask(record.clone()));
    }

    // Дочерние задачи делят один резидентный backend и исполняются по очереди.
    for (idx, (mut rec, effective_exec, instructions)) in queue.into_iter().enumerate() {
        if cancel.is_cancelled() {
            rec.status = "cancelled".into();
            rec.summary = "Отменено вместе с родительской задачей".into();
        } else {
            rec.status = "running".into();
            rec.summary = "Выполняется…".into();
            emit(AgentStreamEvent::Subtask(rec.clone()));
            let mut sub_limits = if rec.effective_policy == AgentPolicy::FullAccess
                || effective_exec == ExecPolicy::Unrestricted
            {
                AgentLimits::unlimited()
            } else {
                AgentLimits {
                    max_steps: 24,
                    max_wall_secs: 600,
                    max_repeat_failures: 5,
                    max_tool_output_bytes: 32 * 1024,
                    ..AgentLimits::default()
                }
            };
            sub_limits.max_context_tokens = limits.max_context_tokens;
            sub_limits.enable_grammar_fallback = limits.enable_grammar_fallback;
            sub_limits.dynamic_interaction_enabled = limits.dynamic_interaction_enabled;
            let owned_filter = (!rec.owned_paths.is_empty()).then_some(rec.owned_paths.as_slice());
            let sub_prompt = format!(
                "Подзадача {} ({}).\nИнструкции: {instructions}\nОграничение прав файлов: {}; исполнения кода: {}. Ответь кратко по фактам из инструментов.",
                rec.id,
                rec.title,
                rec.effective_policy.label_en(),
                effective_exec.label_en()
            );
            let seat_label = format!("agent-{} ({})", idx + 2, rec.title);
            let mut last_seat = None;
            let result = run_agent_inner(
                backend,
                guard,
                &rec.id,
                (idx + 1) as u8,
                &seat_label,
                &sub_prompt,
                &[],
                rec.effective_policy,
                effective_exec,
                sub_limits,
                false,
                owned_filter,
                cancel,
                approvals,
                &mut |event| {
                    if let AgentStreamEvent::SeatUpdate(seat) = &event {
                        last_seat = Some(seat.clone());
                    }
                    emit(event);
                },
            )
            .await;
            match result {
                Ok(result) => {
                    rec.status = if result.cancelled {
                        "cancelled"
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
                    rec.summary = result.final_text;
                }
                Err(error) => {
                    rec.status = "failed".into();
                    rec.summary = format!("Ошибка подзадачи: {error:#}");
                }
            }
            if let Some(mut seat) = last_seat {
                seat.pointer.active = false;
                seat.keyboard.typing = false;
                seat.control_live = false;
                seat.status = rec.status_label().into();
                emit(AgentStreamEvent::SeatUpdate(seat));
            }
        }
        emit(AgentStreamEvent::Subtask(rec.clone()));
        reports.push(json!({
            "id": rec.id,
            "parent_id": rec.parent_id,
            "title": rec.title,
            "effective_policy": rec.effective_policy,
            "provider": rec.provider,
            "model": rec.model,
            "status": rec.status,
            "verified": rec.verified,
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
}
