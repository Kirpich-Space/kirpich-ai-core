//! Персистентные мульти-агентные сессии, граф зависимостей по волнам и изоляция
//! параллельных пишущих подзадач в отдельных копиях рабочего каталога.

use super::policy::{AgentPolicy, ExecPolicy, WorkspaceGuard, display_relative, is_sensitive_path};
use super::subagents::{
    MAX_SUBTASKS, SubtaskRecord, SubtaskSpec, execute_prepared_subtask, is_path_owned,
    normalize_rel, prepare_subtasks, requested_policy, schedule_dependency_waves,
};
use super::{AgentLimits, AgentModelBackend, AgentStreamEvent, ApprovalGate, observability, swarm};
use crate::network::Cancel;
use crate::storage;
use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".venv", "__pycache__"];

fn sanitize_component(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if clean.is_empty() {
        "session".into()
    } else {
        clean
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn should_skip_dir_name(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
}

fn snapshot_tree(
    live_root: &Path,
    cur_dir: &Path,
    iso_root: &Path,
    baseline_hashes: &mut BTreeMap<String, String>,
) -> Result<()> {
    for entry in fs::read_dir(cur_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if meta.is_dir() {
            if should_skip_dir_name(&name_str) || is_sensitive_path(&path, live_root, false) {
                continue;
            }
            let rel = path.strip_prefix(live_root).unwrap_or(&path);
            fs::create_dir_all(iso_root.join(rel))?;
            snapshot_tree(live_root, &path, iso_root, baseline_hashes)?;
        } else if meta.is_file() {
            if is_sensitive_path(&path, live_root, false) {
                continue;
            }
            let rel = normalize_rel(&display_relative(&path, live_root));
            if rel.is_empty() || rel == "." {
                continue;
            }
            let bytes = fs::read(&path)?;
            baseline_hashes.insert(rel.clone(), sha256_hex(&bytes));
            let dst = iso_root.join(&rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&dst, &bytes)?;
        }
    }
    Ok(())
}

fn collect_modified_recursive(
    iso_root: &Path,
    cur_dir: &Path,
    baseline_hashes: &BTreeMap<String, String>,
    out: &mut Vec<(String, Vec<u8>)>,
) -> Result<()> {
    for entry in fs::read_dir(cur_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if meta.is_dir() {
            if should_skip_dir_name(&name_str) {
                continue;
            }
            collect_modified_recursive(iso_root, &path, baseline_hashes, out)?;
        } else if meta.is_file() {
            let rel = normalize_rel(&display_relative(&path, iso_root));
            if rel.is_empty() || rel == "." {
                continue;
            }
            let bytes = fs::read(&path)?;
            let new_sha = sha256_hex(&bytes);
            if baseline_hashes.get(&rel).map(String::as_str) != Some(new_sha.as_str()) {
                out.push((rel, bytes));
            }
        }
    }
    Ok(())
}

/// Изолированный временный снимок workspace для одного параллельного пишущего воркера.
/// Автоматически удаляет временный каталог при `Drop`.
pub struct IsolatedEditWorkspace {
    worker_id: String,
    owned_paths: Vec<String>,
    temp_dir: PathBuf,
    baseline_hashes: BTreeMap<String, String>,
}

impl IsolatedEditWorkspace {
    pub fn create(live_root: &Path, worker_id: &str, owned_paths: &[String]) -> Result<Self> {
        let dir_name = format!(
            "kaic-iso-{}-{}-{}",
            sanitize_component(worker_id),
            std::process::id(),
            uuid::Uuid::new_v4()
        );
        let temp_dir = std::env::temp_dir().join(dir_name);
        fs::create_dir_all(&temp_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Снимок содержит файлы workspace: закрываем каталог от других пользователей системы.
            fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700))?;
        }
        let mut baseline_hashes = BTreeMap::new();
        if let Err(err) = snapshot_tree(live_root, live_root, &temp_dir, &mut baseline_hashes) {
            let _ = fs::remove_dir_all(&temp_dir);
            return Err(err);
        }
        Ok(Self {
            worker_id: worker_id.to_string(),
            owned_paths: owned_paths.to_vec(),
            temp_dir,
            baseline_hashes,
        })
    }

    pub fn root(&self) -> &Path {
        &self.temp_dir
    }

    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn owned_paths(&self) -> &[String] {
        &self.owned_paths
    }

    pub fn guard(&self) -> Result<WorkspaceGuard> {
        WorkspaceGuard::new(&self.temp_dir)
    }

    /// Возвращает все файлы, созданные или изменённые внутри изолированного снимка относительно baseline.
    pub fn collect_dirty_files(&self) -> Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        collect_modified_recursive(
            &self.temp_dir,
            &self.temp_dir,
            &self.baseline_hashes,
            &mut out,
        )?;
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}

impl Drop for IsolatedEditWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WaveMergeReport {
    pub merged_files: Vec<String>,
    pub rejected_workers: Vec<(String, String)>,
}

/// Проверяет все изменения волны до записи хотя бы одного байта в `live_guard`,
/// затем атомарно переносит принятые файлы и обновляет SHA-256 `artifact_hashes`.
pub fn merge_isolated_wave_changes(
    live_guard: &WorkspaceGuard,
    workers: &mut [(SubtaskRecord, IsolatedEditWorkspace)],
) -> Result<WaveMergeReport> {
    let mut staged: Vec<(usize, Vec<(String, Vec<u8>)>)> = Vec::new();
    let mut rejected_workers: Vec<(String, String)> = Vec::new();
    let mut claimed_paths: HashMap<String, String> = HashMap::new();

    for (idx, (rec, iso)) in workers.iter_mut().enumerate() {
        let dirty = iso.collect_dirty_files()?;
        let completed_ok = matches!(
            rec.status.as_str(),
            "completed_unverified" | "completed" | "verified"
        );
        if !completed_ok {
            rejected_workers.push((
                rec.id.clone(),
                format!("изменения отброшены из-за статуса «{}»", rec.status),
            ));
            rec.changed_files.clear();
            rec.artifact_hashes.clear();
            continue;
        }

        let mut worker_rejected: Option<String> = None;
        for (rel, _) in &dirty {
            if is_sensitive_path(&live_guard.root().join(rel), live_guard.root(), true) {
                worker_rejected = Some(format!("попытка записи в защищённый путь «{rel}»"));
                break;
            }
            if !rec.owned_paths.is_empty()
                && !rec
                    .owned_paths
                    .iter()
                    .any(|owned| is_path_owned(owned, rel))
            {
                worker_rejected = Some(format!(
                    "изменение файла «{rel}» за пределами owned_paths {:?}",
                    rec.owned_paths
                ));
                break;
            }
            if let Some(prev_worker) = claimed_paths.get(rel) {
                bail!(
                    "Конфликт слияния волны: файл «{rel}» изменён и в «{prev_worker}», и в «{}»",
                    rec.id
                );
            }
            if let Some(base_sha) = iso.baseline_hashes.get(rel) {
                let (_, live_sha) = live_guard.hash_file_no_follow(rel).with_context(|| {
                    format!(
                        "Файл «{rel}» исчез из live-workspace за время работы подзадачи «{}»",
                        rec.id
                    )
                })?;
                if &live_sha != base_sha {
                    bail!(
                        "Конфликт слияния: файл «{rel}» в live-workspace изменился со снимка подзадачи «{}»",
                        rec.id
                    );
                }
            } else if live_guard.root().join(rel).exists() {
                bail!(
                    "Конфликт слияния: файл «{rel}» уже появился в live-workspace во время работы подзадачи «{}»",
                    rec.id
                );
            }
        }

        if let Some(reason) = worker_rejected {
            rec.status = "blocked".into();
            rec.summary = format!("Изоляция отклонила правки: {reason}");
            rec.changed_files.clear();
            rec.artifact_hashes.clear();
            rejected_workers.push((rec.id.clone(), reason));
            continue;
        }

        for (rel, _) in &dirty {
            claimed_paths.insert(rel.clone(), rec.id.clone());
        }
        staged.push((idx, dirty));
    }

    let mut merged_files = Vec::new();
    for (idx, files) in staged {
        let rec = &mut workers[idx].0;
        let mut applied_paths = BTreeSet::new();
        for (rel, bytes) in files {
            let norm = live_guard.atomic_write_no_follow(&rel, &bytes)?;
            let (_, sha) = live_guard.hash_file_no_follow(&norm)?;
            rec.artifact_hashes.insert(norm.clone(), sha);
            applied_paths.insert(norm.clone());
            merged_files.push(norm);
        }
        if !applied_paths.is_empty() {
            rec.changed_files = applied_paths.into_iter().collect();
        }
    }
    merged_files.sort();

    Ok(WaveMergeReport {
        merged_files,
        rejected_workers,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MultiAgentSession {
    pub session_id: String,
    pub workspace: String,
    pub file_policy: AgentPolicy,
    pub exec_policy: ExecPolicy,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub status: String,
    pub specs: Vec<SubtaskSpec>,
    pub records: Vec<Option<SubtaskRecord>>,
    pub next_wave_index: usize,
    pub total_waves: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AggregatedSessionReport {
    pub total_subtasks: usize,
    pub completed: usize,
    pub verified: usize,
    pub cancelled: usize,
    pub failed_or_blocked: usize,
    pub pending: usize,
    pub changed_files: Vec<String>,
    pub summary_lines: Vec<String>,
}

pub fn aggregate_subtask_results(records: &[SubtaskRecord]) -> AggregatedSessionReport {
    let mut files = BTreeSet::new();
    let mut completed = 0usize;
    let mut verified = 0usize;
    let mut cancelled = 0usize;
    let mut failed_or_blocked = 0usize;
    let mut pending = 0usize;
    let mut summary_lines = Vec::with_capacity(records.len());

    for r in records {
        for f in &r.changed_files {
            files.insert(f.clone());
        }
        if r.verified {
            verified += 1;
        }
        match r.status.as_str() {
            "completed_unverified" | "completed" | "verified" => completed += 1,
            "cancelled" => cancelled += 1,
            "failed" | "blocked" | "invalidated_after_edit" => failed_or_blocked += 1,
            _ => pending += 1,
        }
        summary_lines.push(format!(
            "[{} · {} · {}] {}",
            r.id, r.role, r.status, r.summary
        ));
    }

    AggregatedSessionReport {
        total_subtasks: records.len(),
        completed,
        verified,
        cancelled,
        failed_or_blocked,
        pending,
        changed_files: files.into_iter().collect(),
        summary_lines,
    }
}

pub fn session_file_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!(
        "multi-agent-{}.json",
        sanitize_component(session_id)
    ))
}

pub fn save_multi_agent_session(dir: &Path, session: &MultiAgentSession) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let path = session_file_path(dir, &session.session_id);
    storage::save_json(&path, session)?;
    Ok(path)
}

pub fn load_multi_agent_session(dir: &Path, session_id: &str) -> Result<MultiAgentSession> {
    let path = session_file_path(dir, session_id);
    storage::load_json(&path)
}

fn subtask_done_cleanly(rec: &SubtaskRecord) -> bool {
    matches!(
        rec.status.as_str(),
        "completed_unverified" | "completed" | "verified"
    )
}

/// Запускает или возобновляет сохранённую мульти-агентную сессию по волнам зависимостей.
/// Уже успешно завершённые подзадачи при возобновлении повторно не выполняются.
#[allow(clippy::too_many_arguments)]
pub async fn run_or_resume_multi_agent_session(
    session_dir: &Path,
    session_id: &str,
    backend: &mut dyn AgentModelBackend,
    guard: &WorkspaceGuard,
    parent_file_policy: AgentPolicy,
    parent_exec_policy: ExecPolicy,
    limits: &AgentLimits,
    mut specs: Vec<SubtaskSpec>,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<(MultiAgentSession, Value)> {
    let existing = load_multi_agent_session(session_dir, session_id).ok();
    let waves = if let Some(ref saved) = existing {
        specs = saved.specs.clone();
        schedule_dependency_waves(&specs)?
    } else {
        prepare_subtasks(&mut specs, guard, parent_file_policy)?;
        schedule_dependency_waves(&specs)?
    };
    let n = specs.len();
    let now = observability::now_epoch_ms();
    let mut session = existing.unwrap_or(MultiAgentSession {
        session_id: session_id.to_string(),
        workspace: guard.root().display().to_string(),
        file_policy: parent_file_policy,
        exec_policy: parent_exec_policy,
        created_at_ms: now,
        updated_at_ms: now,
        status: "running".into(),
        specs: specs.clone(),
        records: vec![None; n],
        next_wave_index: 0,
        total_waves: waves.len(),
    });
    if session.records.len() != n {
        session.records.resize(n, None);
    }
    session.total_waves = waves.len();
    session.status = "running".into();
    session.updated_at_ms = observability::now_epoch_ms();
    save_multi_agent_session(session_dir, &session)?;

    for (wave_idx, wave) in waves.iter().enumerate() {
        if cancel.is_cancelled() {
            session.status = "paused_cancelled".into();
            session.next_wave_index = wave_idx;
            session.updated_at_ms = observability::now_epoch_ms();
            save_multi_agent_session(session_dir, &session)?;
            break;
        }
        let pending_in_wave: Vec<usize> = wave
            .iter()
            .copied()
            .filter(|&i| {
                !session.records[i]
                    .as_ref()
                    .is_some_and(subtask_done_cleanly)
            })
            .collect();
        if pending_in_wave.is_empty() {
            session.next_wave_index = wave_idx + 1;
            continue;
        }

        let mut prepared = Vec::with_capacity(pending_in_wave.len());
        let mut writing_count = 0usize;
        for &idx in &pending_in_wave {
            let spec = &session.specs[idx];
            let req_pol = requested_policy(spec, parent_file_policy)?;
            let eff_pol = parent_file_policy.cap(req_pol);
            if eff_pol != AgentPolicy::ReadOnly {
                writing_count += 1;
            }
            let req_exec = spec
                .exec_policy
                .as_deref()
                .map(ExecPolicy::parse_str)
                .transpose()?
                .unwrap_or(parent_exec_policy);
            let eff_exec = parent_exec_policy.cap(req_exec);
            let role = spec
                .role
                .as_deref()
                .map(|r| super::subagents::AgentRole::parse_str(r).label())
                .unwrap_or_else(|| {
                    if eff_pol == AgentPolicy::ReadOnly {
                        "researcher".into()
                    } else {
                        "implementer".into()
                    }
                });
            let rec = SubtaskRecord {
                id: format!("{session_id}-sub-{}", idx + 1),
                parent_id: session_id.into(),
                title: spec.title.clone(),
                role,
                depends_on: spec.depends_on.clone(),
                requested_policy: req_pol,
                effective_policy: eff_pol,
                owned_paths: spec.owned_paths.clone(),
                provider: backend.provider_kind(),
                model: backend.model_label().into(),
                status: "queued".into(),
                summary: "Ожидает своей волны выполнения".into(),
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
            prepared.push((idx, rec, eff_exec, spec.instructions.clone()));
        }

        let isolate_wave = limits.isolate_concurrent_writers && writing_count >= 2;
        if pending_in_wave.len() >= 2
            && let Some(cloned_backends) = (0..pending_in_wave.len())
                .map(|_| backend.clone_for_parallel())
                .collect::<Option<Vec<_>>>()
        {
            let mut iso_boxes = Vec::new();
            let mut iso_guards = Vec::new();
            if isolate_wave {
                for (_, rec, _, _) in &prepared {
                    let iso =
                        IsolatedEditWorkspace::create(guard.root(), &rec.id, &rec.owned_paths)?;
                    let iso_guard = iso.guard()?;
                    iso_boxes.push(iso);
                    iso_guards.push(iso_guard);
                }
            }

            let mut futs = Vec::with_capacity(prepared.len());
            for (pos, ((idx, rec, eff_exec, instr), mut worker_backend)) in prepared
                .into_iter()
                .zip(cloned_backends.into_iter())
                .enumerate()
            {
                let target_guard: &WorkspaceGuard = if isolate_wave {
                    &iso_guards[pos]
                } else {
                    guard
                };
                let seat_slot = (idx % MAX_SUBTASKS) + 1;
                futs.push(async move {
                    let mut buffered = Vec::new();
                    let out = execute_prepared_subtask(
                        worker_backend.as_mut(),
                        target_guard,
                        rec,
                        eff_exec,
                        instr,
                        limits,
                        seat_slot,
                        None::<&swarm::Budget>,
                        cancel,
                        approvals,
                        &mut |ev| buffered.push(ev),
                    )
                    .await;
                    (idx, out, buffered)
                });
            }
            let done = join_all(futs).await;
            if isolate_wave {
                let mut pairs: Vec<(SubtaskRecord, IsolatedEditWorkspace)> = Vec::new();
                let mut indices = Vec::new();
                for ((idx, rec, buffered), iso) in done.into_iter().zip(iso_boxes.into_iter()) {
                    for ev in buffered {
                        emit(ev);
                    }
                    indices.push(idx);
                    pairs.push((rec, iso));
                }
                let merge_res = merge_isolated_wave_changes(guard, &mut pairs);
                for (idx, (rec, _iso)) in indices.into_iter().zip(pairs.into_iter()) {
                    let mut rec = rec;
                    if let Err(ref err) = merge_res {
                        rec.status = "blocked".into();
                        rec.summary = format!("Конфликт слияния волны: {err:#}");
                    }
                    session.records[idx] = Some(rec);
                }
                merge_res?;
            } else {
                for (idx, rec, buffered) in done {
                    for ev in buffered {
                        emit(ev);
                    }
                    session.records[idx] = Some(rec);
                }
            }
        } else {
            for (idx, rec, eff_exec, instr) in prepared {
                let seat_slot = (idx % MAX_SUBTASKS) + 1;
                let done = execute_prepared_subtask(
                    backend, guard, rec, eff_exec, instr, limits, seat_slot, None, cancel,
                    approvals, emit,
                )
                .await;
                session.records[idx] = Some(done);
            }
        }

        if cancel.is_cancelled() {
            session.status = "paused_cancelled".into();
            session.next_wave_index = wave_idx + 1;
        } else {
            session.next_wave_index = wave_idx + 1;
            session.status = if session.next_wave_index >= waves.len() {
                "completed".into()
            } else {
                "running".into()
            };
        }
        session.updated_at_ms = observability::now_epoch_ms();
        save_multi_agent_session(session_dir, &session)?;
        if cancel.is_cancelled() {
            break;
        }
    }

    if !cancel.is_cancelled()
        && session
            .records
            .iter()
            .all(|r| r.as_ref().is_some_and(subtask_done_cleanly))
    {
        session.status = "completed".into();
        session.updated_at_ms = observability::now_epoch_ms();
        save_multi_agent_session(session_dir, &session)?;
    }

    let final_records: Vec<SubtaskRecord> = session.records.iter().flatten().cloned().collect();
    let agg = aggregate_subtask_results(&final_records);
    Ok((
        session.clone(),
        json!({
            "session_id": session.session_id,
            "status": session.status,
            "aggregated": agg,
            "subtask_results": final_records,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llama::{AgentTurnOutput, ToolCall};
    use crate::sse::StreamEvent;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn dummy_record(id: &str, status: &str, owned: &[&str]) -> SubtaskRecord {
        SubtaskRecord {
            id: id.into(),
            parent_id: "p1".into(),
            title: id.into(),
            role: "implementer".into(),
            depends_on: vec![],
            requested_policy: AgentPolicy::WorkspaceWrite,
            effective_policy: AgentPolicy::WorkspaceWrite,
            owned_paths: owned.iter().map(|s| s.to_string()).collect(),
            provider: super::super::ProviderKind::LocalLlama,
            model: "mock".into(),
            status: status.into(),
            summary: "ok".into(),
            changed_files: vec![],
            artifact_hashes: BTreeMap::new(),
            verified: false,
            verification_evidence: None,
            verified_file_hashes: BTreeMap::new(),
            started_at_ms: 1,
            finished_at_ms: 2,
            duration_ms: 1,
            budget_usage: None,
            termination_reason: None,
            partial_findings: Vec::new(),
        }
    }

    #[test]
    fn isolated_concurrent_writers_merge_cleanly_without_conflict() {
        let live = tempfile::tempdir().unwrap();
        fs::create_dir_all(live.path().join("src")).unwrap();
        fs::write(live.path().join("src/a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        fs::write(live.path().join("src/b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();
        let guard = WorkspaceGuard::new(live.path()).unwrap();

        let iso_a =
            IsolatedEditWorkspace::create(live.path(), "sub-a", &["src/a.rs".into()]).unwrap();
        let iso_b =
            IsolatedEditWorkspace::create(live.path(), "sub-b", &["src/b.rs".into()]).unwrap();
        let iso_b_root = iso_b.root().to_path_buf();

        fs::write(iso_a.root().join("src/a.rs"), "pub fn a() -> i32 { 10 }\n").unwrap();
        fs::write(iso_b.root().join("src/b.rs"), "pub fn b() -> i32 { 20 }\n").unwrap();

        let mut workers = vec![
            (
                dummy_record("sub-a", "completed_unverified", &["src/a.rs"]),
                iso_a,
            ),
            (
                dummy_record("sub-b", "completed_unverified", &["src/b.rs"]),
                iso_b,
            ),
        ];
        let report = merge_isolated_wave_changes(&guard, &mut workers).unwrap();
        assert_eq!(report.merged_files, vec!["src/a.rs", "src/b.rs"]);
        assert!(report.rejected_workers.is_empty());
        assert_eq!(
            fs::read_to_string(live.path().join("src/a.rs")).unwrap(),
            "pub fn a() -> i32 { 10 }\n"
        );
        assert_eq!(
            fs::read_to_string(live.path().join("src/b.rs")).unwrap(),
            "pub fn b() -> i32 { 20 }\n"
        );
        assert!(workers[0].0.artifact_hashes.contains_key("src/a.rs"));
        assert!(workers[1].0.artifact_hashes.contains_key("src/b.rs"));
        drop(workers);
        assert!(
            !iso_b_root.exists(),
            "temp isolated workspace must be cleaned on Drop"
        );
    }

    #[test]
    fn failed_or_out_of_scope_isolated_writer_does_not_pollute_live_workspace() {
        let live = tempfile::tempdir().unwrap();
        fs::create_dir_all(live.path().join("src")).unwrap();
        fs::write(live.path().join("src/good.rs"), "good\n").unwrap();
        fs::write(live.path().join("src/other.rs"), "untouched\n").unwrap();
        let guard = WorkspaceGuard::new(live.path()).unwrap();

        let iso_good =
            IsolatedEditWorkspace::create(live.path(), "sub-good", &["src/good.rs".into()])
                .unwrap();
        let iso_bad =
            IsolatedEditWorkspace::create(live.path(), "sub-bad", &["src/good.rs".into()]).unwrap();
        let iso_failed =
            IsolatedEditWorkspace::create(live.path(), "sub-fail", &["src/other.rs".into()])
                .unwrap();

        fs::write(iso_good.root().join("src/good.rs"), "updated good\n").unwrap();
        // Нарушение owned_paths: воркер имел только src/good.rs, но тронул src/other.rs
        fs::write(iso_bad.root().join("src/other.rs"), "hijacked\n").unwrap();
        // Упавший воркер оставил незавершённую правку
        fs::write(iso_failed.root().join("src/other.rs"), "partial fail\n").unwrap();

        let mut workers = vec![
            (
                dummy_record("sub-good", "completed_unverified", &["src/good.rs"]),
                iso_good,
            ),
            (
                dummy_record("sub-bad", "completed_unverified", &["src/good.rs"]),
                iso_bad,
            ),
            (
                dummy_record("sub-fail", "failed", &["src/other.rs"]),
                iso_failed,
            ),
        ];
        let report = merge_isolated_wave_changes(&guard, &mut workers).unwrap();
        assert_eq!(report.merged_files, vec!["src/good.rs"]);
        assert_eq!(report.rejected_workers.len(), 2);
        assert_eq!(
            fs::read_to_string(live.path().join("src/good.rs")).unwrap(),
            "updated good\n"
        );
        assert_eq!(
            fs::read_to_string(live.path().join("src/other.rs")).unwrap(),
            "untouched\n"
        );

        // Конфликт двух завершившихся воркеров на одном файле отклоняется атомарно ДО записи в live.
        let iso_c1 = IsolatedEditWorkspace::create(live.path(), "c1", &[]).unwrap();
        let iso_c2 = IsolatedEditWorkspace::create(live.path(), "c2", &[]).unwrap();
        fs::write(iso_c1.root().join("src/other.rs"), "v1\n").unwrap();
        fs::write(iso_c2.root().join("src/other.rs"), "v2\n").unwrap();
        let mut conflict = vec![
            (dummy_record("c1", "completed_unverified", &[]), iso_c1),
            (dummy_record("c2", "completed_unverified", &[]), iso_c2),
        ];
        assert!(merge_isolated_wave_changes(&guard, &mut conflict).is_err());
        assert_eq!(
            fs::read_to_string(live.path().join("src/other.rs")).unwrap(),
            "untouched\n"
        );
    }

    #[tokio::test]
    async fn persistent_multi_agent_session_cancels_after_wave1_and_resumes_wave2() {
        #[derive(Clone)]
        struct WaveResumeBackend {
            calls: Arc<AtomicUsize>,
        }

        impl AgentModelBackend for WaveResumeBackend {
            fn provider_kind(&self) -> super::super::ProviderKind {
                super::super::ProviderKind::LocalLlama
            }
            fn model_label(&self) -> &str {
                "wave-resume-mock"
            }
            fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
                Some(Box::new(self.clone()))
            }
            fn turn<'a>(
                &'a mut self,
                messages: &'a [Value],
                _tools: &'a [Value],
                _max_tokens: u32,
                _cancel: &'a Cancel,
                _on_event: &'a mut dyn FnMut(StreamEvent),
            ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
                Box::pin(async move {
                    let prompt = messages
                        .iter()
                        .filter_map(|m| m["content"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_tool_result = messages.iter().any(|m| m["role"] == "tool");
                    if !has_tool_result {
                        self.calls.fetch_add(1, Ordering::SeqCst);
                        if prompt.contains("wave1.txt") {
                            return Ok(AgentTurnOutput {
                                text: String::new(),
                                tool_calls: vec![ToolCall {
                                    id: "w1".into(),
                                    name: "write_file".into(),
                                    arguments:
                                        json!({"path": "wave1.txt", "content": "wave1 ok\n"})
                                            .to_string(),
                                }],
                                hit_limit: false,
                                timings: None,
                            });
                        }
                        if prompt.contains("wave2.txt") {
                            return Ok(AgentTurnOutput {
                                text: String::new(),
                                tool_calls: vec![ToolCall {
                                    id: "w2".into(),
                                    name: "write_file".into(),
                                    arguments:
                                        json!({"path": "wave2.txt", "content": "wave2 ok\n"})
                                            .to_string(),
                                }],
                                hit_limit: false,
                                timings: None,
                            });
                        }
                    }
                    Ok(AgentTurnOutput {
                        text: "Волна выполнена".into(),
                        tool_calls: vec![],
                        hit_limit: false,
                        timings: None,
                    })
                })
            }
        }

        let ws = tempfile::tempdir().unwrap();
        let sess_dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let specs = vec![
            SubtaskSpec {
                title: "first".into(),
                instructions: "Write wave1.txt".into(),
                role: Some("implementer".into()),
                depends_on: vec![],
                policy: Some("workspace_write".into()),
                exec_policy: None,
                owned_paths: vec!["wave1.txt".into()],
                ..Default::default()
            },
            SubtaskSpec {
                title: "second".into(),
                instructions: "Write wave2.txt".into(),
                role: Some("implementer".into()),
                depends_on: vec!["first".into()],
                policy: Some("workspace_write".into()),
                exec_policy: None,
                owned_paths: vec!["wave2.txt".into()],
                ..Default::default()
            },
        ];

        let calls = Arc::new(AtomicUsize::new(0));
        let cancel1 = Cancel::default();
        let cancel1_hook = cancel1.clone();
        let mut backend1 = WaveResumeBackend {
            calls: calls.clone(),
        };
        let (paused, _) = run_or_resume_multi_agent_session(
            sess_dir.path(),
            "sess-resume-test",
            &mut backend1,
            &guard,
            AgentPolicy::WorkspaceWrite,
            ExecPolicy::SafeInspectOnly,
            &AgentLimits::default(),
            specs.clone(),
            &cancel1,
            &ApprovalGate::deny_all(),
            &mut |ev| {
                if let AgentStreamEvent::Subtask(r) = ev
                    && r.title == "first"
                    && r.status == "completed_unverified"
                {
                    cancel1_hook.cancel();
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(paused.status, "paused_cancelled");
        assert_eq!(paused.next_wave_index, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(ws.path().join("wave1.txt").exists());
        assert!(!ws.path().join("wave2.txt").exists());

        let mut backend2 = WaveResumeBackend {
            calls: calls.clone(),
        };
        let (resumed, agg_json) = run_or_resume_multi_agent_session(
            sess_dir.path(),
            "sess-resume-test",
            &mut backend2,
            &guard,
            AgentPolicy::WorkspaceWrite,
            ExecPolicy::SafeInspectOnly,
            &AgentLimits::default(),
            specs,
            &Cancel::default(),
            &ApprovalGate::deny_all(),
            &mut |_| {},
        )
        .await
        .unwrap();

        assert_eq!(resumed.status, "completed");
        // Wave 1 не перезапускалась — всего 2 стартовых вызова (по 1 на волну).
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(ws.path().join("wave2.txt").exists());
        assert_eq!(agg_json["aggregated"]["completed"].as_u64(), Some(2));
    }
}
