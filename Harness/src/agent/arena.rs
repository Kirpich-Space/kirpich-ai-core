//! Cross-Model Arena для KAIC:
//! - Запускает 2+ разные модели (или стратегии) в параллельных изолированных песочницах рабочего каталога;
//! - Автоматически запускает детерминированную проверку (компиляция / тесты) в каждой копии;
//! - Выбирает победителя строго по исполняемым доказательствам (`arbitrate_by_evidence` + `VerificationEngine`);
//! - Безопасно применяет патч победителя (или любого выбранного кандидата) в основной workspace
//!   через `WorkspaceGuard` и `FileTransactionJournal`, сохраняя возможность отката через `/undo`.

use crate::{
    agent::{
        AcceptanceCriteria, AgentLimits, AgentModelBackend, AgentPolicy, AgentRunResult,
        AgentStreamEvent, ApprovalDecision, ApprovalGate, CandidateSolution, ExecPolicy,
        ExecutableEvidence, FileTransactionJournal, ProviderKind, VerificationEvidence,
        VerificationStatus, VerificationVerdict, WorkspaceGuard, arbitrate_by_evidence,
        evaluate_verification, run_agent_with_message,
    },
    network::Cancel,
    storage::Message,
};
use anyhow::{Result, bail};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

const SKIP_COPY_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".kaic",
    "__pycache__",
    ".venv",
    "venv",
    ".pytest_cache",
];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArenaCandidateSpec {
    pub id: String,
    pub label: String,
    pub provider: ProviderKind,
    pub model: String,
    #[serde(default)]
    pub endpoint: String,
    #[serde(default)]
    pub model_size_b: f32,
    #[serde(default)]
    pub estimated_cost_per_1k_usd: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArenaCandidateOutcome {
    pub candidate_id: String,
    pub label: String,
    pub model: String,
    pub provider_label: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub diff_lines_added: usize,
    pub diff_lines_removed: usize,
    pub compiles: bool,
    pub tests_passed: u32,
    pub tests_failed: u32,
    pub verification: VerificationVerdict,
    pub summary: String,
    #[serde(default)]
    pub patch_unified: String,
    /// Пара `(rel_path, Some(bytes_utf8))` для создания/обновления или `(rel_path, None)` для удаления.
    #[serde(default)]
    pub file_snapshots: Vec<(String, Option<String>)>,
    pub estimated_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArenaRunReport {
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_command: Option<String>,
    pub candidates: Vec<ArenaCandidateOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner_label: Option<String>,
    pub arbitration_rationale: String,
    pub elapsed_ms: u64,
}

/// Участник Арены с готовым выделенным бэкендом.
pub struct ArenaBackendSlot {
    pub spec: ArenaCandidateSpec,
    pub backend: Box<dyn AgentModelBackend>,
}

struct IsolatedArenaDir {
    root: PathBuf,
}

impl Drop for IsolatedArenaDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn should_skip_entry(rel_name: &str) -> bool {
    SKIP_COPY_DIRS.contains(&rel_name)
}

fn copy_workspace_isolated(
    src_root: &Path,
    rel: &Path,
    dst_root: &Path,
    baseline_files: &mut BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let cur_src = if rel.as_os_str().is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let cur_dst = if rel.as_os_str().is_empty() {
        dst_root.to_path_buf()
    } else {
        dst_root.join(rel)
    };
    fs::create_dir_all(&cur_dst)?;

    for entry in fs::read_dir(&cur_src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_entry(&name_str) {
            continue;
        }
        let ftype = entry.file_type()?;
        if ftype.is_symlink() {
            continue;
        }
        let next_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        if ftype.is_dir() {
            copy_workspace_isolated(src_root, &next_rel, dst_root, baseline_files)?;
        } else if ftype.is_file() {
            // Не копируем огромные веса моделей в песочницу.
            if name_str.ends_with(".gguf") || name_str.ends_with(".safetensors") {
                continue;
            }
            let src_file = entry.path();
            let dst_file = dst_root.join(&next_rel);
            let bytes = fs::read(&src_file)?;
            fs::write(&dst_file, &bytes)?;
            let norm = next_rel.to_string_lossy().replace('\\', "/");
            baseline_files.insert(norm, bytes);
        }
    }
    Ok(())
}

fn collect_current_files(
    root: &Path,
    rel: &Path,
    out: &mut BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let cur = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    for entry in fs::read_dir(&cur)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_entry(&name_str) {
            continue;
        }
        let ftype = entry.file_type()?;
        if ftype.is_symlink() {
            continue;
        }
        let next_rel = if rel.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel.join(&name)
        };
        if ftype.is_dir() {
            collect_current_files(root, &next_rel, out)?;
        } else if ftype.is_file() {
            let bytes = fs::read(entry.path())?;
            out.insert(next_rel.to_string_lossy().replace('\\', "/"), bytes);
        }
    }
    Ok(())
}

fn compute_diff_and_snapshots(
    baseline: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
) -> (
    Vec<String>,
    usize,
    usize,
    String,
    Vec<(String, Option<String>)>,
) {
    let mut all_paths = BTreeSet::new();
    for k in baseline.keys() {
        all_paths.insert(k.clone());
    }
    for k in after.keys() {
        all_paths.insert(k.clone());
    }

    let mut changed_files = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut patch = String::new();
    let mut snapshots = Vec::new();

    for rel in all_paths {
        let before_bytes = baseline.get(&rel);
        let after_bytes = after.get(&rel);
        if before_bytes == after_bytes {
            continue;
        }
        changed_files.push(rel.clone());
        let old_text = before_bytes
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("");
        let new_text = after_bytes
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("");

        let old_lines: Vec<&str> = if old_text.is_empty() {
            Vec::new()
        } else {
            old_text.lines().collect()
        };
        let new_lines: Vec<&str> = if new_text.is_empty() {
            Vec::new()
        } else {
            new_text.lines().collect()
        };

        let mut prefix = 0usize;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0usize;
        while suffix + prefix < old_lines.len()
            && suffix + prefix < new_lines.len()
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let old_mid = &old_lines[prefix..old_lines.len().saturating_sub(suffix)];
        let new_mid = &new_lines[prefix..new_lines.len().saturating_sub(suffix)];
        removed = removed.saturating_add(old_mid.len());
        added = added.saturating_add(new_mid.len());

        if patch.len() < 16_000 {
            patch.push_str(&format!("--- a/{rel}\n+++ b/{rel}\n"));
            patch.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                prefix + 1,
                old_mid.len(),
                prefix + 1,
                new_mid.len()
            ));
            for line in old_mid.iter().take(40) {
                patch.push_str(&format!("-{line}\n"));
            }
            for line in new_mid.iter().take(40) {
                patch.push_str(&format!("+{line}\n"));
            }
        }

        if let Some(bytes) = after_bytes {
            snapshots.push((rel, Some(String::from_utf8_lossy(bytes).to_string())));
        } else {
            snapshots.push((rel, None));
        }
    }

    (changed_files, added, removed, patch, snapshots)
}

fn auto_detect_check_command(workspace: &Path) -> Option<String> {
    if workspace.join("Cargo.toml").is_file() {
        Some("cargo test --locked".to_string())
    } else if workspace.join("pytest.ini").is_file() || workspace.join("pyproject.toml").is_file() {
        Some("python3 -m pytest -q".to_string())
    } else if workspace.join("Makefile").is_file() {
        Some("make test".to_string())
    } else {
        None
    }
}

fn run_verification_check(
    iso_dir: &Path,
    check_cmd: Option<&str>,
    run_res: &AgentRunResult,
) -> (bool, u32, u32, VerificationVerdict) {
    let mut ev = VerificationEvidence {
        compiled: None,
        tests_passed: 0,
        tests_failed: 0,
        static_analysis_clean: Some(true),
        lsp_errors: 0,
        review_approved: None,
        blocked_by_policy: run_res.blocked,
        ..Default::default()
    };

    if let Some(cmd) = check_cmd {
        let out = Command::new("sh")
            .arg("-c")
            .arg(cmd)
            .current_dir(iso_dir)
            .env("CUDA_VISIBLE_DEVICES", "")
            .output();
        match out {
            Ok(o) => {
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                );
                let (parsed_pass, parsed_fail) = parse_test_counts_from_output(&combined);
                if o.status.success() {
                    ev.compiled = Some(true);
                    ev.tests_passed = parsed_pass.max(1);
                    ev.tests_failed = 0;
                    ev.evidence_log.push(format!("`{cmd}` -> exit 0"));
                } else {
                    let compile_err = combined.contains("error[E")
                        || combined.contains("could not compile")
                        || combined.contains("SyntaxError")
                        || combined.contains("error: ");
                    ev.compiled = Some(!compile_err);
                    ev.tests_passed = parsed_pass;
                    ev.tests_failed = parsed_fail.max(1);
                    ev.evidence_log
                        .push(format!("`{cmd}` -> exit {:?}", o.status.code()));
                }
            }
            Err(e) => {
                ev.compiled = Some(false);
                ev.tests_failed = 1;
                ev.evidence_log
                    .push(format!("Не удалось запустить `{cmd}`: {e}"));
            }
        }
    } else if !run_res.changed_files.is_empty() && !run_res.blocked && !run_res.cancelled {
        ev.compiled = Some(true);
        ev.tests_passed = 1;
        ev.evidence_log
            .push("Изменения применены без явной команды теста".into());
    }

    let criteria = AcceptanceCriteria {
        require_compile: check_cmd.is_some(),
        require_tests: check_cmd.is_some(),
        ..Default::default()
    };
    let verdict = evaluate_verification(!run_res.blocked && !run_res.cancelled, &criteria, &ev);
    let compiles = ev.compiled.unwrap_or(false);
    (
        compiles,
        ev.tests_passed as u32,
        ev.tests_failed as u32,
        verdict,
    )
}

fn parse_test_counts_from_output(output: &str) -> (usize, usize) {
    let mut passed = 0usize;
    let mut failed = 0usize;
    for line in output.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(idx) = lower.find(" passed") {
            let num = lower[..idx]
                .split_whitespace()
                .last()
                .and_then(|w| w.parse::<usize>().ok());
            if let Some(n) = num {
                passed = passed.saturating_add(n);
            }
        }
        if let Some(idx) = lower.find(" failed") {
            let num = lower[..idx]
                .split_whitespace()
                .last()
                .and_then(|w| w.trim_start_matches([';', ',']).parse::<usize>().ok());
            if let Some(n) = num {
                failed = failed.saturating_add(n);
            }
        }
    }
    (passed, failed)
}

/// Запускает несколько моделей/стратегий параллельно в изолированных копиях `workspace`
/// и выносит доказательный арбитраж по результатам тестов.
#[allow(clippy::too_many_arguments)]
pub async fn run_arena(
    workspace: &Path,
    task: &str,
    check_command: Option<&str>,
    slots: Vec<ArenaBackendSlot>,
    limits: AgentLimits,
    cancel: &Cancel,
) -> Result<ArenaRunReport> {
    if slots.is_empty() {
        bail!("Для Арены требуется хотя бы один кандидат");
    }
    let started = Instant::now();
    let effective_check = check_command
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .or_else(|| auto_detect_check_command(workspace));

    let arena_gate = ApprovalGate::callback(|req| ApprovalDecision {
        request_id: req.request_id,
        action_digest: req.action_digest,
        approved: true,
    });
    let user_msg = Message::user(task.to_string());

    let mut futs = Vec::with_capacity(slots.len());
    for slot in slots {
        let mut slot_limits = limits.clone();
        slot_limits.tx_journal_dir = None;
        slot_limits.async_jobs_dir = None;
        let check_cmd = effective_check.as_deref();

        futs.push(run_single_candidate(
            slot,
            workspace,
            &user_msg,
            slot_limits,
            cancel,
            &arena_gate,
            check_cmd,
        ));
    }

    let outcomes: Vec<ArenaCandidateOutcome> = join_all(futs).await;

    let solutions: Vec<CandidateSolution> = outcomes
        .iter()
        .map(|o| CandidateSolution {
            candidate_id: o.candidate_id.clone(),
            model_label: o.label.clone(),
            is_local: o.estimated_cost_usd == 0.0,
            model_size_b: 0,
            estimated_cost_usd: o.estimated_cost_usd as f32,
            patch_summary: format!("+{} -{}", o.diff_lines_added, o.diff_lines_removed),
            evidence: ExecutableEvidence {
                compiles: o.compiles,
                tests_passed: o.tests_passed as usize,
                tests_failed: o.tests_failed as usize,
                lsp_errors: 0,
                regressions: usize::from(
                    o.verification.status == VerificationStatus::FailedExecution,
                ),
                details: o.verification.summary_ru.clone(),
            },
        })
        .collect();

    let (winner_id, winner_label, rationale) = match arbitrate_by_evidence(&solutions) {
        Ok(dec) => {
            let lbl = outcomes
                .iter()
                .find(|o| o.candidate_id == dec.winner_id)
                .map(|o| o.label.clone());
            (Some(dec.winner_id), lbl, dec.rationale_ru)
        }
        Err(e) => (None, None, format!("Не удалось выбрать победителя: {e}")),
    };

    Ok(ArenaRunReport {
        task: task.to_string(),
        check_command: effective_check,
        candidates: outcomes,
        winner_id,
        winner_label,
        arbitration_rationale: rationale,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_single_candidate(
    mut slot: ArenaBackendSlot,
    workspace: &Path,
    msg: &Message,
    limits: AgentLimits,
    cancel: &Cancel,
    gate: &ApprovalGate,
    check_cmd: Option<&str>,
) -> ArenaCandidateOutcome {
    let started = Instant::now();
    let iso_root = std::env::temp_dir().join(format!(
        "kaic-arena-{}-{}",
        slot.spec.id,
        uuid::Uuid::new_v4().simple()
    ));
    let _iso_cleanup = IsolatedArenaDir {
        root: iso_root.clone(),
    };

    let mut baseline_files = BTreeMap::new();
    if let Err(e) =
        copy_workspace_isolated(workspace, Path::new(""), &iso_root, &mut baseline_files)
    {
        return failed_candidate(
            &slot.spec,
            started.elapsed().as_millis() as u64,
            format!("{e}"),
        );
    }

    let run_res = run_agent_with_message(
        slot.backend.as_mut(),
        &iso_root,
        msg,
        &[],
        AgentPolicy::WorkspaceWrite,
        ExecPolicy::AllowWorkspaceBuilds,
        limits,
        cancel,
        gate,
        |_ev: AgentStreamEvent| {},
    )
    .await;

    let run = match run_res {
        Ok(r) => r,
        Err(e) => {
            return failed_candidate(
                &slot.spec,
                started.elapsed().as_millis() as u64,
                format!("Ошибка модели: {e}"),
            );
        }
    };

    let mut after_files = BTreeMap::new();
    if let Err(e) = collect_current_files(&iso_root, Path::new(""), &mut after_files) {
        return failed_candidate(
            &slot.spec,
            started.elapsed().as_millis() as u64,
            format!("{e}"),
        );
    }
    let (changed_files, added, removed, patch_unified, file_snapshots) =
        compute_diff_and_snapshots(&baseline_files, &after_files);

    let (compiles, tests_passed, tests_failed, verification) =
        run_verification_check(&iso_root, check_cmd, &run);
    let total_tokens = (run.telemetry.estimated_prompt_tokens_peak
        + run.telemetry.output_tokens_reported as usize) as f64;
    let estimated_cost_usd = (total_tokens / 1_000.0) * slot.spec.estimated_cost_per_1k_usd;

    ArenaCandidateOutcome {
        candidate_id: slot.spec.id,
        label: slot.spec.label,
        model: slot.spec.model,
        provider_label: slot.spec.provider.short_label().to_string(),
        duration_ms: started.elapsed().as_millis() as u64,
        changed_files,
        diff_lines_added: added,
        diff_lines_removed: removed,
        compiles,
        tests_passed,
        tests_failed,
        verification,
        summary: run.final_text,
        patch_unified,
        file_snapshots,
        estimated_cost_usd,
        error: None,
    }
}

fn failed_candidate(
    spec: &ArenaCandidateSpec,
    duration_ms: u64,
    err: String,
) -> ArenaCandidateOutcome {
    ArenaCandidateOutcome {
        candidate_id: spec.id.clone(),
        label: spec.label.clone(),
        model: spec.model.clone(),
        provider_label: spec.provider.short_label().to_string(),
        duration_ms,
        changed_files: Vec::new(),
        diff_lines_added: 0,
        diff_lines_removed: 0,
        compiles: false,
        tests_passed: 0,
        tests_failed: 1,
        verification: VerificationVerdict {
            status: VerificationStatus::FailedExecution,
            accepted: false,
            missing_requirements: Vec::new(),
            failures: vec![err.clone()],
            summary_ru: err.clone(),
        },
        summary: String::new(),
        patch_unified: String::new(),
        file_snapshots: Vec::new(),
        estimated_cost_usd: 0.0,
        error: Some(err),
    }
}

/// Безопасно применяет изменения выбранного кандидата Арены в основной `workspace`
/// через `WorkspaceGuard` + `FileTransactionJournal` (с полным откатом через `/undo`).
pub fn apply_arena_candidate(
    workspace: &Path,
    journal_dir: &Path,
    outcome: &ArenaCandidateOutcome,
) -> Result<Vec<String>> {
    if outcome.file_snapshots.is_empty() {
        bail!(
            "Кандидат «{}» не содержит изменённых файлов для применения",
            outcome.label
        );
    }
    let guard = WorkspaceGuard::new(workspace)?;
    let journal = FileTransactionJournal::open(journal_dir)?;
    let paths: Vec<String> = outcome
        .file_snapshots
        .iter()
        .map(|(p, _)| p.clone())
        .collect();
    let tx = journal.begin(&guard, &outcome.candidate_id, "arena_apply", &paths)?;

    let mut applied = Vec::new();
    for (rel, maybe_content) in &outcome.file_snapshots {
        match maybe_content {
            Some(text) => {
                let clean = guard.atomic_write_no_follow(rel, text.as_bytes())?;
                applied.push(clean);
            }
            None => {
                if guard.unlink_file_no_follow(rel)? {
                    applied.push(rel.clone());
                }
            }
        }
    }
    journal.commit(&guard, tx)?;
    Ok(applied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llama::{AgentTurnOutput, ToolCall};
    use crate::sse::StreamEvent;
    use serde_json::json;
    use std::{future::Future, pin::Pin};

    struct ScriptedArenaBackend {
        label: String,
        code_to_write: String,
        called: bool,
    }

    impl AgentModelBackend for ScriptedArenaBackend {
        fn provider_kind(&self) -> ProviderKind {
            ProviderKind::OpenAiCompat
        }

        fn model_label(&self) -> &str {
            &self.label
        }

        fn turn<'a>(
            &'a mut self,
            _messages: &'a [serde_json::Value],
            _tools: &'a [serde_json::Value],
            _max_tokens: u32,
            _cancel: &'a Cancel,
            _on_event: &'a mut dyn FnMut(StreamEvent),
        ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
            Box::pin(async move {
                if !self.called {
                    self.called = true;
                    Ok(AgentTurnOutput {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: format!("call-{}", self.label),
                            name: "write_file".into(),
                            arguments: json!({
                                "path": "calc.py",
                                "content": self.code_to_write
                            })
                            .to_string(),
                        }],
                        hit_limit: false,
                        timings: Some((40, 20.0, 2.0)),
                    })
                } else {
                    Ok(AgentTurnOutput {
                        text: format!("Патч от {} готов.", self.label),
                        tool_calls: Vec::new(),
                        hit_limit: false,
                        timings: Some((20, 20.0, 1.0)),
                    })
                }
            })
        }
    }

    #[tokio::test]
    async fn arena_runs_parallel_models_picks_green_winner_and_applies_reversibly() {
        let base = std::env::temp_dir().join(format!("kaic-arena-test-{}", uuid::Uuid::new_v4()));
        let ws = base.join("ws");
        let journal = base.join("journal");
        fs::create_dir_all(&ws).unwrap();

        let original = "def add(a, b):\n    return a - b\n";
        fs::write(ws.join("calc.py"), original).unwrap();
        fs::write(
            ws.join("test_calc.py"),
            "from calc import add\nassert add(2, 3) == 5\n",
        )
        .unwrap();

        let slots = vec![
            ArenaBackendSlot {
                spec: ArenaCandidateSpec {
                    id: "cand-broken".into(),
                    label: "BrokenModel".into(),
                    provider: ProviderKind::OpenAiCompat,
                    model: "broken-v1".into(),
                    endpoint: String::new(),
                    model_size_b: 70.0,
                    estimated_cost_per_1k_usd: 0.015,
                },
                backend: Box::new(ScriptedArenaBackend {
                    label: "BrokenModel".into(),
                    code_to_write: "def add(a, b):\n    return a * b\n".into(),
                    called: false,
                }),
            },
            ArenaBackendSlot {
                spec: ArenaCandidateSpec {
                    id: "cand-fixed".into(),
                    label: "FixedLocal".into(),
                    provider: ProviderKind::LocalLlama,
                    model: "fixed-3b".into(),
                    endpoint: String::new(),
                    model_size_b: 3.0,
                    estimated_cost_per_1k_usd: 0.0,
                },
                backend: Box::new(ScriptedArenaBackend {
                    label: "FixedLocal".into(),
                    code_to_write: "def add(a, b):\n    return a + b\n".into(),
                    called: false,
                }),
            },
        ];

        let report = run_arena(
            &ws,
            "Исправь add(a, b) в calc.py",
            Some("python3 test_calc.py"),
            slots,
            AgentLimits::default(),
            &Cancel::default(),
        )
        .await
        .unwrap();

        // Основной workspace не тронут до /arena apply.
        assert_eq!(fs::read_to_string(ws.join("calc.py")).unwrap(), original);
        assert_eq!(report.candidates.len(), 2);
        assert_eq!(report.winner_id.as_deref(), Some("cand-fixed"));

        let winner = report
            .candidates
            .iter()
            .find(|c| c.candidate_id == "cand-fixed")
            .unwrap();
        assert!(winner.compiles);
        assert_eq!(winner.tests_failed, 0);
        assert!(winner.tests_passed >= 1);

        let applied = apply_arena_candidate(&ws, &journal, winner).unwrap();
        assert_eq!(applied, vec!["calc.py".to_string()]);
        assert_eq!(
            fs::read_to_string(ws.join("calc.py")).unwrap(),
            "def add(a, b):\n    return a + b\n"
        );

        let guard = WorkspaceGuard::new(&ws).unwrap();
        let txj = FileTransactionJournal::open(&journal).unwrap();
        txj.rollback_last(&guard).unwrap();
        assert_eq!(fs::read_to_string(ws.join("calc.py")).unwrap(), original);

        let _ = fs::remove_dir_all(base);
    }
}
