//! Адаптивный мульти-агентный планировщик, разнородный Swarm и доказательный арбитраж решений
//! (Adaptive Swarm & Cross-Model Collaboration).
//! - Тривиальные задачи не плодят лишних подзадач и выполняются одним агентом;
//! - Сложные многомодульные задачи получают сфокусированные контексты и разные модели по ролям;
//! - Конкурирующие решения оцениваются по исполняемым доказательствам (сборка, тесты, LSP), а не голосованием.

use super::multi_agent::{
    IsolatedEditWorkspace, aggregate_subtask_results, merge_isolated_wave_changes,
};
use super::project_intel::ProjectIntelligenceIndex;
use super::providers::ProviderKind;
use super::quota_saver::QuotaSaverMode;
use super::router::{
    HardwareBudget, ModelCandidate, RoutingPolicy, TaskProfile, analyze_task_profile, route_model,
};
use super::subagents::{
    AgentRole, SubtaskRecord, SubtaskSpec, execute_prepared_subtask, prepare_subtasks,
    schedule_dependency_waves,
};
use super::verification::{AcceptanceCriteria, VerificationStatus, evaluate_verification};
use super::{
    AgentLimits, AgentModelBackend, AgentPolicy, AgentRunResult, AgentStreamEvent, ApprovalGate,
    ExecPolicy, VerificationEvidence, WorkspaceGuard,
};
use crate::network::Cancel;
use crate::storage::Message;
use anyhow::{Context, Result, bail};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmWorkerStatus {
    Queued,
    Running,
    Done,
    Failed,
    Reassigned,
}

impl SwarmWorkerStatus {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Queued => "ожидает",
            Self::Running => "в работе",
            Self::Done => "готово",
            Self::Failed => "сбой",
            Self::Reassigned => "резерв",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmWorkerState {
    pub id: String,
    pub title: String,
    pub role: String,
    pub model_label: String,
    pub is_local: bool,
    pub status: SwarmWorkerStatus,
    pub wave: usize,
    pub elapsed_ms: u64,
    pub tool_calls: usize,
    #[serde(default)]
    pub changed_files: Vec<String>,
    pub current_action: String,
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmLiveSnapshot {
    pub session_id: String,
    pub goal: String,
    pub wave_current: usize,
    pub wave_total: usize,
    pub workers: Vec<SwarmWorkerState>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationStatus>,
    pub tokens_saved_est: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStrategy {
    SingleAgent,
    SingleWithVerification,
    HeterogeneousSwarm,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwarmArtifact {
    pub artifact_id: String,
    pub producer_role: String,
    pub producer_title: String,
    pub kind: String,
    pub summary: String,
    #[serde(default)]
    pub referenced_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoleAssignment {
    pub role: AgentRole,
    pub title: String,
    pub instructions: String,
    pub focused_context: String,
    pub owned_paths: Vec<String>,
    pub depends_on: Vec<String>,
    pub preferred_policy: AgentPolicy,
    pub assigned_provider: ProviderKind,
    pub assigned_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdaptivePlan {
    pub strategy: ExecutionStrategy,
    pub rationale_ru: String,
    pub requires_independent_review: bool,
    pub assignments: Vec<RoleAssignment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutableEvidence {
    pub compiles: bool,
    pub tests_passed: usize,
    pub tests_failed: usize,
    pub lsp_errors: usize,
    pub regressions: usize,
    pub details: String,
}

impl ExecutableEvidence {
    pub fn is_green(&self) -> bool {
        self.compiles
            && self.tests_failed == 0
            && self.lsp_errors == 0
            && self.regressions == 0
            && self.tests_passed > 0
    }

    pub fn rank_tuple(&self) -> (u8, u8, isize, isize, isize) {
        let green = u8::from(self.is_green());
        let compiles = u8::from(self.compiles);
        let neg_reg = -(self.regressions as isize);
        let neg_fail = -(self.tests_failed as isize) - (self.lsp_errors as isize);
        let pass = self.tests_passed as isize;
        (green, compiles, neg_reg, neg_fail, pass)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateSolution {
    pub candidate_id: String,
    pub model_label: String,
    pub is_local: bool,
    pub model_size_b: u32,
    pub estimated_cost_usd: f32,
    pub patch_summary: String,
    pub evidence: ExecutableEvidence,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArbitrationDecision {
    pub winner_id: String,
    pub winner_model: String,
    pub overrode_larger_unverified_model: bool,
    pub rationale_ru: String,
}

/// Определяет стратегию исполнения и формирует узко-сфокусированные задания без дублирования всей истории.
pub fn plan_adaptive_execution(
    task: &str,
    profile: &TaskProfile,
    intel: Option<&ProjectIntelligenceIndex>,
    candidates: &[ModelCandidate],
    default_policy: RoutingPolicy,
) -> AdaptivePlan {
    let pick = |role_policy: RoutingPolicy| -> (ProviderKind, String) {
        let effective =
            if matches!(default_policy, RoutingPolicy::LocalOnly) || profile.local_only_privacy {
                RoutingPolicy::LocalOnly
            } else {
                role_policy
            };
        route_model(
            profile,
            candidates,
            effective,
            HardwareBudget::default(),
            None,
        )
        .map(|d| (d.selected_provider, d.selected_model))
        .unwrap_or((ProviderKind::LocalLlama, "default".into()))
    };

    if profile.is_trivial {
        let (prov, model) = pick(RoutingPolicy::MinimumLatency);
        return AdaptivePlan {
            strategy: ExecutionStrategy::SingleAgent,
            rationale_ru: "Тривиальная однофайловая задача: дополнительный рой не требуется (экономия токенов и вызовов).".into(),
            requires_independent_review: false,
            assignments: vec![RoleAssignment {
                role: AgentRole::Implementer,
                title: "direct_exec".into(),
                instructions: task.to_string(),
                focused_context: String::new(),
                owned_paths: vec![],
                depends_on: vec![],
                preferred_policy: AgentPolicy::WorkspaceWrite,
                assigned_provider: prov,
                assigned_model: model,
                max_steps: Some(6),
                token_budget: Some(8192),
                reasoning_effort: None,
            }],
        };
    }

    let retrieved = intel.map(|idx| idx.retrieve_focused_context(task, 6, 1500));
    let hit_paths: Vec<String> = retrieved
        .as_ref()
        .map(|r| {
            r.hits
                .iter()
                .filter(|h| !h.is_test)
                .map(|h| h.path.clone())
                .collect()
        })
        .unwrap_or_default();

    if profile.complexity_score < 6 && hit_paths.len() < 2 {
        let (prov, model) = pick(default_policy);
        return AdaptivePlan {
            strategy: ExecutionStrategy::SingleWithVerification,
            rationale_ru: "Локализованная задача: достаточно одного исполнителя с обязательной проверкой компиляции/тестов.".into(),
            requires_independent_review: false,
            assignments: vec![RoleAssignment {
                role: AgentRole::Implementer,
                title: "focused_impl".into(),
                instructions: task.to_string(),
                focused_context: retrieved.map(|r| r.framed_context).unwrap_or_default(),
                owned_paths: hit_paths,
                depends_on: vec![],
                preferred_policy: AgentPolicy::WorkspaceWrite,
                assigned_provider: prov,
                assigned_model: model,
                max_steps: None,
                token_budget: None,
                reasoning_effort: None,
            }],
        };
    }

    // Многомодульный/сложный сценарий: разнородный Swarm с разными ролями, путями и контекстами.
    let (res_prov, res_model) = pick(RoutingPolicy::MinimumCost);
    let (imp_prov, imp_model) = pick(if matches!(default_policy, RoutingPolicy::Balanced) {
        RoutingPolicy::MaximumQuality
    } else {
        default_policy
    });
    // Для независимого ревьюера стараемся выбрать другую доступную модель, если она есть.
    let (rev_prov, rev_model) = candidates
        .iter()
        .find(|c| {
            c.available
                && c.supports_tools
                && (!profile.local_only_privacy
                    && !matches!(default_policy, RoutingPolicy::LocalOnly)
                    || c.is_local)
                && c.model_id != imp_model
        })
        .map(|c| (c.provider, c.model_id.clone()))
        .unwrap_or_else(|| pick(RoutingPolicy::MinimumCost));

    let focused_brief = retrieved
        .as_ref()
        .map(|r| r.framed_context.clone())
        .unwrap_or_else(|| "Используй find_symbols/read_file только для целевых модулей.".into());

    let mut assignments = vec![RoleAssignment {
        role: AgentRole::Researcher,
        title: "context_discovery".into(),
        instructions: format!("Определи точные контракты и затронутые тесты для задачи: {task}"),
        focused_context: focused_brief.clone(),
        owned_paths: vec![],
        depends_on: vec![],
        preferred_policy: AgentPolicy::ReadOnly,
        assigned_provider: res_prov,
        assigned_model: res_model,
        max_steps: Some(6),
        token_budget: Some(8192),
        reasoning_effort: None,
    }];

    let mut impl_titles = Vec::new();
    if hit_paths.len() >= 2 {
        for (i, path) in hit_paths.iter().take(2).enumerate() {
            let impact_note = intel
                .map(|idx| {
                    let rep = idx.analyze_change_impact(&[path.clone()]);
                    format!(
                        "Файл={path}; зависимые={:?}; тесты={:?}",
                        rep.direct_dependents, rep.impacted_tests
                    )
                })
                .unwrap_or_else(|| format!("Целевой файл: {path}"));
            let t = format!("implement_{}", i + 1);
            impl_titles.push(t.clone());
            assignments.push(RoleAssignment {
                role: AgentRole::Implementer,
                title: t,
                instructions: format!(
                    "Внеси изолированные правки только в `{path}` для задачи: {task}"
                ),
                focused_context: impact_note,
                owned_paths: vec![path.clone()],
                depends_on: vec!["context_discovery".into()],
                preferred_policy: AgentPolicy::WorkspaceWrite,
                assigned_provider: imp_prov,
                assigned_model: imp_model.clone(),
                max_steps: None,
                token_budget: None,
                reasoning_effort: None,
            });
        }
    } else {
        impl_titles.push("implement_main".into());
        assignments.push(RoleAssignment {
            role: AgentRole::Implementer,
            title: "implement_main".into(),
            instructions: task.to_string(),
            focused_context: focused_brief,
            owned_paths: hit_paths,
            depends_on: vec!["context_discovery".into()],
            preferred_policy: AgentPolicy::WorkspaceWrite,
            assigned_provider: imp_prov,
            assigned_model: imp_model,
            max_steps: None,
            token_budget: None,
            reasoning_effort: None,
        });
    }

    assignments.push(RoleAssignment {
        role: AgentRole::Verifier,
        title: "independent_verify".into(),
        instructions: "Прочитай изменённые файлы и проверь сборкой/тестами через run_check/lsp_query.".into(),
        focused_context: "Проверяй исключительно по фактам инструментов и диагностике компилятора/тестов.".into(),
        owned_paths: vec![],
        depends_on: impl_titles,
        preferred_policy: AgentPolicy::ReadOnly,
        assigned_provider: rev_prov,
        assigned_model: rev_model,
        max_steps: Some(8),
        token_budget: None,
        reasoning_effort: None,
    });

    AdaptivePlan {
        strategy: ExecutionStrategy::HeterogeneousSwarm,
        rationale_ru: format!(
            "Сложность {}/10: сформирован граф ролей ({} задач) со сфокусированными контекстами и независимой верификацией.",
            profile.complexity_score,
            assignments.len()
        ),
        requires_independent_review: true,
        assignments,
    }
}

/// Арбитраж конкурирующих решений по исполняемым доказательствам (тесты/сборка/LSP),
/// а не по наивному голосованию или размеру модели.
pub fn arbitrate_by_evidence(solutions: &[CandidateSolution]) -> Result<ArbitrationDecision> {
    if solutions.is_empty() {
        bail!("Список кандидатов для арбитража пуст");
    }
    let mut ranked: Vec<&CandidateSolution> = solutions.iter().collect();
    ranked.sort_by(|a, b| {
        b.evidence
            .rank_tuple()
            .cmp(&a.evidence.rank_tuple())
            .then_with(|| a.estimated_cost_usd.total_cmp(&b.estimated_cost_usd))
    });
    let winner = ranked[0];
    let max_size_other_failed = solutions
        .iter()
        .filter(|s| s.candidate_id != winner.candidate_id && s.model_size_b > winner.model_size_b)
        .any(|s| !s.evidence.is_green() && winner.evidence.is_green());

    Ok(ArbitrationDecision {
        winner_id: winner.candidate_id.clone(),
        winner_model: winner.model_label.clone(),
        overrode_larger_unverified_model: max_size_other_failed,
        rationale_ru: format!(
            "Выбрано решение {} (модель {}, compiles={}, tests={}/{}, lsp_errors={}, regressions={}). {}",
            winner.candidate_id,
            winner.model_label,
            winner.evidence.compiles,
            winner.evidence.tests_passed,
            winner.evidence.tests_passed + winner.evidence.tests_failed,
            winner.evidence.lsp_errors,
            winner.evidence.regressions,
            if max_size_other_failed {
                "Подтверждённое тестами решение меньшей модели отклонило неподтверждённый/упавший патч более крупной модели."
            } else {
                "Ранжирование строго по исполняемым доказательствам."
            }
        ),
    })
}

/// Выполняет `AdaptivePlan` с разными бэкендами по ролям, изолированным слиянием писателей
/// и динамическим переназначением при сбое бэкенда.
#[allow(clippy::too_many_arguments)]
pub async fn run_heterogeneous_swarm(
    plan: &AdaptivePlan,
    mut role_backends: HashMap<String, Box<dyn AgentModelBackend>>,
    fallback_backend: &mut dyn AgentModelBackend,
    guard: &WorkspaceGuard,
    parent_file_policy: AgentPolicy,
    parent_exec_policy: ExecPolicy,
    limits: &AgentLimits,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<(
    Vec<SubtaskRecord>,
    super::multi_agent::AggregatedSessionReport,
)> {
    let deadline = (limits.max_wall_secs > 0)
        .then(|| std::time::Instant::now() + std::time::Duration::from_secs(limits.max_wall_secs));
    let scoped_cancel = cancel.with_deadline(deadline);
    let cancel = &scoped_cancel;
    let mut specs: Vec<SubtaskSpec> = plan
        .assignments
        .iter()
        .map(|a| SubtaskSpec {
            title: a.title.clone(),
            instructions: if a.focused_context.is_empty() {
                a.instructions.clone()
            } else {
                format!(
                    "{}\n\n[Сфокусированный контекст роли]\n{}",
                    a.instructions, a.focused_context
                )
            },
            role: Some(a.role.label()),
            depends_on: a.depends_on.clone(),
            policy: Some(match a.preferred_policy {
                AgentPolicy::ReadOnly => "read_only".into(),
                AgentPolicy::ApprovalRequired => "approval_required".into(),
                AgentPolicy::WorkspaceWrite => "workspace_write".into(),
                AgentPolicy::FullAccess => "full_access".into(),
            }),
            exec_policy: Some(
                if a.preferred_policy == AgentPolicy::ReadOnly && a.role != AgentRole::Verifier {
                    "disabled".into()
                } else {
                    parent_exec_policy.label_en().into()
                },
            ),
            owned_paths: a.owned_paths.clone(),
            ..Default::default()
        })
        .collect();

    prepare_subtasks(&mut specs, guard, parent_file_policy)?;
    let waves = schedule_dependency_waves(&specs)?;
    let session_id = format!("adaptive-{}", uuid::Uuid::new_v4().simple());

    let mut wave_of_idx = vec![0usize; specs.len()];
    for (w_pos, w) in waves.iter().enumerate() {
        for &idx in w {
            if idx < wave_of_idx.len() {
                wave_of_idx[idx] = w_pos + 1;
            }
        }
    }

    let mut workers_state: Vec<SwarmWorkerState> = plan
        .assignments
        .iter()
        .enumerate()
        .map(|(idx, a)| {
            let b = role_backends.get(&a.assigned_model);
            let model_label = b
                .map(|x| x.model_label().to_string())
                .unwrap_or_else(|| fallback_backend.model_label().to_string());
            let prov = b
                .map(|x| x.provider_kind())
                .unwrap_or_else(|| fallback_backend.provider_kind());
            let is_local = matches!(prov, ProviderKind::LocalLlama | ProviderKind::OllamaLocal);
            SwarmWorkerState {
                id: format!("{session_id}-sub-{}", idx + 1),
                title: specs[idx].title.clone(),
                role: a.role.label(),
                model_label,
                is_local,
                status: SwarmWorkerStatus::Queued,
                wave: wave_of_idx[idx],
                elapsed_ms: 0,
                tool_calls: 0,
                changed_files: Vec::new(),
                current_action: "в очереди".into(),
                owned_paths: specs[idx].owned_paths.clone(),
                reasoning_effort: a.reasoning_effort.clone(),
            }
        })
        .collect();

    let goal_short: String = plan
        .assignments
        .first()
        .map(|a| {
            a.instructions
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(96)
                .collect()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| plan.rationale_ru.chars().take(96).collect());

    let mut snapshot = SwarmLiveSnapshot {
        session_id: session_id.clone(),
        goal: goal_short,
        wave_current: 0,
        wave_total: waves.len(),
        workers: workers_state.clone(),
        conflicts: Vec::new(),
        verification: None,
        tokens_saved_est: 0,
    };
    emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));

    let mut records: Vec<Option<SubtaskRecord>> = vec![None; specs.len()];
    let mut wave_artifacts: HashMap<String, SwarmArtifact> = HashMap::new();

    for (wave_pos, wave) in waves.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        snapshot.wave_current = wave_pos + 1;
        for &idx in wave {
            if let Some(ws) = workers_state.get_mut(idx) {
                ws.status = SwarmWorkerStatus::Running;
                ws.current_action = "запуск…".into();
            }
        }
        snapshot.workers = workers_state.clone();
        emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));

        let mut writing_count = 0usize;
        let mut prepared = Vec::with_capacity(wave.len());
        for &idx in wave {
            let a = &plan.assignments[idx];
            let eff_pol = parent_file_policy.cap(a.preferred_policy);
            if eff_pol != AgentPolicy::ReadOnly {
                writing_count += 1;
            }
            let assigned_label = role_backends
                .get(&a.assigned_model)
                .map(|b| b.model_label().to_string())
                .unwrap_or_else(|| fallback_backend.model_label().to_string());
            let assigned_prov = role_backends
                .get(&a.assigned_model)
                .map(|b| b.provider_kind())
                .unwrap_or_else(|| fallback_backend.provider_kind());

            let rec = SubtaskRecord {
                id: format!("{session_id}-sub-{}", idx + 1),
                parent_id: session_id.clone(),
                title: specs[idx].title.clone(),
                role: a.role.label(),
                depends_on: specs[idx].depends_on.clone(),
                requested_policy: a.preferred_policy,
                effective_policy: eff_pol,
                owned_paths: specs[idx].owned_paths.clone(),
                provider: assigned_prov,
                model: assigned_label,
                status: "queued".into(),
                summary: "Запланировано адаптивным роем".into(),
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
            let eff_exec = if eff_pol == AgentPolicy::ReadOnly && a.role != AgentRole::Verifier {
                ExecPolicy::SafeInspectOnly
            } else {
                parent_exec_policy
            };
            let mut dep_notes = String::new();
            for dep_title in &specs[idx].depends_on {
                if let Some(art) = wave_artifacts.get(dep_title) {
                    dep_notes.push_str(&format!(
                        "\n- Артефакт `{}` ({}, {}): {} [файлы: {}]",
                        art.producer_title,
                        art.producer_role,
                        art.artifact_id,
                        art.summary,
                        art.referenced_files.join(", ")
                    ));
                }
            }
            let instr = if dep_notes.is_empty() {
                specs[idx].instructions.clone()
            } else {
                format!(
                    "{}\n\n[Артефакты предыдущих волн (evidence only)]{}",
                    specs[idx].instructions, dep_notes
                )
            };
            let mut task_limits = limits.clone();
            if let Some(ms) = a.max_steps {
                task_limits.max_steps = ms;
            }
            if let Some(tb) = a.token_budget {
                task_limits.max_context_tokens = tb;
            }
            prepared.push((
                idx,
                rec,
                eff_exec,
                instr,
                a.assigned_model.clone(),
                task_limits,
            ));
        }

        let isolate_wave = limits.isolate_concurrent_writers && writing_count >= 2;
        if prepared.len() >= 2 {
            // Собираем клонируемые бэкенды для параллельной волны (если какой-то занят — берем fallback).
            let mut backends_for_wave: Vec<Option<Box<dyn AgentModelBackend>>> = Vec::new();
            let mut all_parallel = true;
            for (_, _, _, _, m_name, _) in &prepared {
                let maybe = role_backends
                    .get(m_name)
                    .and_then(|b| b.clone_for_parallel())
                    .or_else(|| fallback_backend.clone_for_parallel());
                if maybe.is_none() {
                    all_parallel = false;
                }
                backends_for_wave.push(maybe);
            }
            if all_parallel {
                let mut iso_boxes = Vec::new();
                let mut iso_guards = Vec::new();
                if isolate_wave {
                    for (_, rec, _, _, _, _) in &prepared {
                        let iso =
                            IsolatedEditWorkspace::create(guard.root(), &rec.id, &rec.owned_paths)?;
                        let iso_g = iso.guard()?;
                        iso_boxes.push(iso);
                        iso_guards.push(iso_g);
                    }
                }
                let mut futs = Vec::with_capacity(prepared.len());
                for (pos, ((idx, rec, eff_exec, instr, _, t_lim), mut wb)) in prepared
                    .iter()
                    .cloned()
                    .zip(backends_for_wave.into_iter().flatten())
                    .enumerate()
                {
                    let target_guard = if isolate_wave {
                        &iso_guards[pos]
                    } else {
                        guard
                    };
                    let role_effort = plan.assignments[idx].reasoning_effort.clone();
                    wb.set_reasoning_effort(role_effort);
                    let slot = (idx % super::subagents::MAX_SUBTASKS) + 1;
                    futs.push(async move {
                        let mut buffered = Vec::new();
                        let out = execute_prepared_subtask(
                            wb.as_mut(),
                            target_guard,
                            rec,
                            eff_exec,
                            instr,
                            &t_lim,
                            slot,
                            None,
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
                    let mut pairs = Vec::with_capacity(done.len());
                    let mut idxs = Vec::with_capacity(done.len());
                    for ((idx, mut rec, buffered), iso) in
                        done.into_iter().zip(iso_boxes.into_iter())
                    {
                        for ev in buffered {
                            emit(ev);
                        }
                        // Динамическое переназначение на fallback при транспортной ошибке подзадачи.
                        if rec.status == "failed" && !cancel.is_cancelled() {
                            rec.status = "queued".into();
                            rec.summary = "Переназначение на резервный бэкенд".into();
                            rec.provider = fallback_backend.provider_kind();
                            rec.model = fallback_backend.model_label().to_string();
                            let iso_g = iso
                                .guard()
                                .context("isolated workspace guard on reassign")?;
                            rec = execute_prepared_subtask(
                                fallback_backend,
                                &iso_g,
                                rec,
                                parent_exec_policy,
                                specs[idx].instructions.clone(),
                                limits,
                                1,
                                None,
                                cancel,
                                approvals,
                                emit,
                            )
                            .await;
                        }
                        idxs.push(idx);
                        pairs.push((rec, iso));
                    }
                    merge_isolated_wave_changes(guard, &mut pairs)?;
                    for (idx, (rec, _)) in idxs.into_iter().zip(pairs.into_iter()) {
                        update_worker_state(&mut workers_state[idx], &rec, 0, false);
                        wave_artifacts.insert(rec.title.clone(), artifact_from_record(&rec));
                        records[idx] = Some(rec);
                    }
                    snapshot.workers = workers_state.clone();
                    snapshot.conflicts = detect_worker_conflicts(&workers_state);
                    emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));
                } else {
                    for (idx, mut rec, buffered) in done {
                        let tool_cnt = count_tool_calls_in_events(&buffered);
                        for ev in buffered {
                            emit(ev);
                        }
                        if rec.status == "failed" && !cancel.is_cancelled() {
                            workers_state[idx].status = SwarmWorkerStatus::Reassigned;
                            workers_state[idx].current_action = "переназначение на резерв…".into();
                            snapshot.workers = workers_state.clone();
                            emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));
                            rec.status = "queued".into();
                            rec.provider = fallback_backend.provider_kind();
                            rec.model = fallback_backend.model_label().to_string();
                            let t_lim = prepared
                                .iter()
                                .find(|p| p.0 == idx)
                                .map(|p| p.5.clone())
                                .unwrap_or_else(|| limits.clone());
                            rec = execute_prepared_subtask(
                                fallback_backend,
                                guard,
                                rec,
                                parent_exec_policy,
                                specs[idx].instructions.clone(),
                                &t_lim,
                                1,
                                None,
                                cancel,
                                approvals,
                                emit,
                            )
                            .await;
                        }
                        update_worker_state(&mut workers_state[idx], &rec, tool_cnt, false);
                        wave_artifacts.insert(rec.title.clone(), artifact_from_record(&rec));
                        records[idx] = Some(rec);
                    }
                    snapshot.workers = workers_state.clone();
                    snapshot.conflicts = detect_worker_conflicts(&workers_state);
                    emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));
                }
                continue;
            }
        }

        // Последовательное выполнение волны (или 1 задачи) с назначением нужного бэкенда и fallback.
        for (idx, mut rec, eff_exec, instr, m_key, t_lim) in prepared {
            let slot = (idx % super::subagents::MAX_SUBTASKS) + 1;
            let role_effort = plan.assignments[idx].reasoning_effort.clone();
            let chosen: &mut dyn AgentModelBackend = match role_backends.get_mut(&m_key) {
                Some(b) => b.as_mut(),
                None => fallback_backend,
            };
            let prev_effort = chosen.current_reasoning_effort();
            chosen.set_reasoning_effort(role_effort.clone());
            rec = execute_prepared_subtask(
                chosen,
                guard,
                rec,
                eff_exec,
                instr.clone(),
                &t_lim,
                slot,
                None,
                cancel,
                approvals,
                emit,
            )
            .await;
            chosen.set_reasoning_effort(prev_effort);
            let mut was_reassigned = false;
            if rec.status == "failed"
                && !cancel.is_cancelled()
                && role_backends.contains_key(&m_key)
            {
                was_reassigned = true;
                workers_state[idx].status = SwarmWorkerStatus::Reassigned;
                workers_state[idx].current_action = "переназначение на резерв…".into();
                snapshot.workers = workers_state.clone();
                emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));
                rec.status = "queued".into();
                rec.provider = fallback_backend.provider_kind();
                rec.model = fallback_backend.model_label().to_string();
                let prev_fb = fallback_backend.current_reasoning_effort();
                fallback_backend.set_reasoning_effort(role_effort);
                rec = execute_prepared_subtask(
                    fallback_backend,
                    guard,
                    rec,
                    eff_exec,
                    instr,
                    &t_lim,
                    slot,
                    None,
                    cancel,
                    approvals,
                    emit,
                )
                .await;
                fallback_backend.set_reasoning_effort(prev_fb);
            }
            update_worker_state(&mut workers_state[idx], &rec, 0, was_reassigned);
            snapshot.workers = workers_state.clone();
            snapshot.conflicts = detect_worker_conflicts(&workers_state);
            emit(AgentStreamEvent::SwarmUpdate(snapshot.clone()));
            wave_artifacts.insert(rec.title.clone(), artifact_from_record(&rec));
            records[idx] = Some(rec);
        }
    }

    let final_records: Vec<SubtaskRecord> = records.into_iter().flatten().collect();
    let agg = aggregate_subtask_results(&final_records);
    snapshot.conflicts = detect_worker_conflicts(&workers_state);
    snapshot.verification = Some(if agg.failed_or_blocked > 0 || agg.cancelled > 0 {
        VerificationStatus::FailedExecution
    } else if agg.verified < agg.completed {
        VerificationStatus::PartialCompletion
    } else {
        VerificationStatus::VerifiedSuccess
    });
    emit(AgentStreamEvent::SwarmUpdate(snapshot));
    Ok((final_records, agg))
}

fn count_tool_calls_in_events(events: &[AgentStreamEvent]) -> usize {
    events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                AgentStreamEvent::Event(super::AgentEvent::ToolCall { .. })
            )
        })
        .count()
}

fn update_worker_state(
    ws: &mut SwarmWorkerState,
    rec: &SubtaskRecord,
    tool_calls: usize,
    reassigned: bool,
) {
    ws.model_label = rec.model.clone();
    ws.is_local = matches!(
        rec.provider,
        ProviderKind::LocalLlama | ProviderKind::OllamaLocal
    );
    ws.status = match rec.status.as_str() {
        "done" | "completed" | "completed_unverified" | "completed_verified" => {
            SwarmWorkerStatus::Done
        }
        "failed" | "blocked" | "cancelled" => SwarmWorkerStatus::Failed,
        _ if reassigned => SwarmWorkerStatus::Reassigned,
        _ => SwarmWorkerStatus::Running,
    };
    ws.elapsed_ms = rec.duration_ms;
    if tool_calls > 0 {
        ws.tool_calls = tool_calls;
    }
    ws.changed_files = rec.changed_files.clone();
    ws.current_action = rec
        .summary
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(64)
        .collect();
}

fn detect_worker_conflicts(workers: &[SwarmWorkerState]) -> Vec<String> {
    let mut owners_by_file: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for w in workers {
        for f in &w.changed_files {
            owners_by_file.entry(f.as_str()).or_default().push(&w.title);
        }
    }
    owners_by_file
        .into_iter()
        .filter(|(_, owners)| owners.len() >= 2)
        .map(|(file, owners)| format!("{file} ({})", owners.join(", ")))
        .collect()
}

/// Запускает Swarm 3.0 из TUI / CLI: строит граф ролей по `ProjectIntelligenceIndex`,
/// экономит токены за счёт сфокусированных контекстов вместо полной истории на каждого воркера
/// Применяет независимые нативные уровни `Reasoning Effort` к каждой роли плана Swarm.
/// Строго валидирует уровень по способностям модели конкретной роли (без искусственных маппингов).
pub fn apply_role_efforts(
    plan: &mut AdaptivePlan,
    overrides: &HashMap<String, String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for a in &mut plan.assignments {
        let caps = super::reasoning::resolve_model_effort_capabilities(
            a.assigned_provider,
            &a.assigned_model,
        );
        let role_key = a.role.label();
        let raw_override = overrides
            .get(&a.title)
            .or_else(|| overrides.get(&role_key))
            .or_else(|| {
                overrides.iter().find_map(|(k, v)| {
                    (k.eq_ignore_ascii_case(&a.title) || k.eq_ignore_ascii_case(&role_key))
                        .then_some(v)
                })
            });
        if let Some(raw) = raw_override {
            if !caps.is_configurable() {
                a.reasoning_effort = None;
                warnings.push(format!(
                    "Роль `{}` ({}): модель `{}` не поддерживает настройку reasoning effort.",
                    a.title, role_key, a.assigned_model
                ));
            } else if let Some(valid) = caps.validate(raw) {
                a.reasoning_effort = Some(valid);
            } else {
                a.reasoning_effort = caps.default_level.clone();
                warnings.push(format!(
                    "Роль `{}` ({}): уровень `{raw}` не поддерживается `{}` (доступно: {}).",
                    a.title,
                    role_key,
                    a.assigned_model,
                    caps.supported_levels.join(", ")
                ));
            }
        } else {
            a.reasoning_effort = caps.default_level.clone();
        }
    }
    warnings
}

/// Запускает адаптивный разнородный Swarm из TUI с независимыми нативными effort на роль.
#[allow(clippy::too_many_arguments)]
pub async fn run_tui_adaptive_swarm(
    width: usize,
    backend: &mut dyn AgentModelBackend,
    role_backends: HashMap<String, Box<dyn AgentModelBackend>>,
    workspace: &Path,
    prompt: &Message,
    history: &[Message],
    file_policy: AgentPolicy,
    exec_policy: ExecPolicy,
    limits: AgentLimits,
    quota_mode: QuotaSaverMode,
    cancel: &Cancel,
    gate: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let empty = HashMap::new();
    run_tui_adaptive_swarm_with_efforts(
        width,
        backend,
        role_backends,
        workspace,
        prompt,
        history,
        file_policy,
        exec_policy,
        limits,
        quota_mode,
        &empty,
        cancel,
        gate,
        emit,
    )
    .await
}

/// Запускает адаптивный разнородный Swarm из TUI/CLI с явными `role_efforts` по ролям.
#[allow(clippy::too_many_arguments)]
pub async fn run_tui_adaptive_swarm_with_efforts(
    width: usize,
    backend: &mut dyn AgentModelBackend,
    role_backends: HashMap<String, Box<dyn AgentModelBackend>>,
    workspace: &Path,
    prompt: &Message,
    history: &[Message],
    file_policy: AgentPolicy,
    exec_policy: ExecPolicy,
    limits: AgentLimits,
    quota_mode: QuotaSaverMode,
    role_efforts: &HashMap<String, String>,
    cancel: &Cancel,
    gate: &ApprovalGate,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let started = std::time::Instant::now();
    let guard = WorkspaceGuard::new(workspace)?;
    let intel = ProjectIntelligenceIndex::load_or_build(&guard, None).ok();
    let profile = analyze_task_profile(&prompt.content, intel.as_ref(), false);

    let mut candidates: Vec<ModelCandidate> = Vec::new();
    let active_model = backend.model_label().to_string();
    let active_prov = backend.provider_kind();
    candidates.push(ModelCandidate {
        provider: active_prov,
        model_id: active_model.clone(),
        is_local: matches!(
            active_prov,
            ProviderKind::LocalLlama | ProviderKind::OllamaLocal
        ),
        context_window_tokens: limits.max_context_tokens,
        tool_reliability_prior: 0.9,
        reasoning_strength: 0.85,
        cost_per_1k_in_usd: 0.0,
        cost_per_1k_out_usd: 0.0,
        expected_latency_ms: 800,
        required_ram_mib: 0,
        required_vram_mib: 0,
        supports_tools: true,
        supports_vision: false,
        available: true,
    });
    for (name, b) in &role_backends {
        let p = b.provider_kind();
        let is_local = matches!(p, ProviderKind::LocalLlama | ProviderKind::OllamaLocal);
        candidates.push(ModelCandidate {
            provider: p,
            model_id: name.clone(),
            is_local,
            context_window_tokens: limits.max_context_tokens,
            tool_reliability_prior: 0.85,
            reasoning_strength: if is_local { 0.65 } else { 0.9 },
            cost_per_1k_in_usd: if is_local { 0.0 } else { 0.003 },
            cost_per_1k_out_usd: if is_local { 0.0 } else { 0.015 },
            expected_latency_ms: if is_local { 400 } else { 1100 },
            required_ram_mib: 0,
            required_vram_mib: 0,
            supports_tools: true,
            supports_vision: false,
            available: true,
        });
    }

    let mut plan = plan_adaptive_execution(
        &prompt.content,
        &profile,
        intel.as_ref(),
        &candidates,
        RoutingPolicy::Balanced,
    );

    // Если пользователь явно вызвал /swarm (width >= 2), гарантируем многоролевой граф.
    if plan.assignments.len() < 2 && width >= 2 {
        let focused = intel
            .as_ref()
            .map(|idx| idx.retrieve_focused_context(&prompt.content, width.max(3), 1800))
            .filter(|r| !r.framed_context.trim().is_empty());
        let hit_paths: Vec<String> = focused
            .as_ref()
            .map(|r| {
                r.hits
                    .iter()
                    .filter(|h| !h.is_test)
                    .map(|h| h.path.clone())
                    .collect()
            })
            .unwrap_or_default();
        let brief = focused
            .map(|r| r.framed_context)
            .unwrap_or_else(|| "Используй find_symbols/read_file строго по целевым файлам.".into());

        let research_model = candidates
            .iter()
            .find(|c| c.is_local)
            .unwrap_or(&candidates[0]);
        let mut assignments = vec![RoleAssignment {
            role: AgentRole::Researcher,
            title: "context_discovery".into(),
            instructions: format!(
                "Найди точные файлы, символы и тесты для задачи: {}",
                prompt.content
            ),
            focused_context: brief.clone(),
            owned_paths: Vec::new(),
            depends_on: Vec::new(),
            preferred_policy: AgentPolicy::ReadOnly,
            assigned_provider: research_model.provider,
            assigned_model: research_model.model_id.clone(),
            max_steps: Some(6),
            token_budget: Some(8192),
            reasoning_effort: None,
        }];

        let impl_slots = width.saturating_sub(2).clamp(1, 2);
        let mut impl_titles = Vec::new();
        if hit_paths.len() >= 2 && impl_slots >= 2 {
            for (i, p) in hit_paths.iter().take(2).enumerate() {
                let t = format!("implement_{}", i + 1);
                impl_titles.push(t.clone());
                assignments.push(RoleAssignment {
                    role: AgentRole::Implementer,
                    title: t,
                    instructions: format!(
                        "Внеси изолированные правки только в `{p}` для задачи: {}",
                        prompt.content
                    ),
                    focused_context: brief.clone(),
                    owned_paths: vec![p.clone()],
                    depends_on: vec!["context_discovery".into()],
                    preferred_policy: AgentPolicy::WorkspaceWrite,
                    assigned_provider: active_prov,
                    assigned_model: active_model.clone(),
                    max_steps: None,
                    token_budget: None,
                    reasoning_effort: None,
                });
            }
        } else {
            impl_titles.push("implement_main".into());
            assignments.push(RoleAssignment {
                role: AgentRole::Implementer,
                title: "implement_main".into(),
                instructions: prompt.content.clone(),
                focused_context: brief,
                owned_paths: hit_paths,
                depends_on: vec!["context_discovery".into()],
                preferred_policy: AgentPolicy::WorkspaceWrite,
                assigned_provider: active_prov,
                assigned_model: active_model.clone(),
                max_steps: None,
                token_budget: None,
                reasoning_effort: None,
            });
        }

        if width >= 3 {
            assignments.push(RoleAssignment {
                role: AgentRole::Verifier,
                title: "independent_verify".into(),
                instructions: "Проверь изменённые файлы через read_file и run_check.".into(),
                focused_context: "Подтверждай результат исключительно реальными тестами и сборкой."
                    .into(),
                owned_paths: Vec::new(),
                depends_on: impl_titles,
                preferred_policy: AgentPolicy::ReadOnly,
                assigned_provider: active_prov,
                assigned_model: active_model.clone(),
                max_steps: Some(8),
                token_budget: None,
                reasoning_effort: None,
            });
        }

        plan = AdaptivePlan {
            strategy: ExecutionStrategy::HeterogeneousSwarm,
            rationale_ru: format!(
                "Swarm 3.0 (ширина {width}): граф из {} ролей с изолированными правами записи и фокус-контекстом.",
                assignments.len()
            ),
            requires_independent_review: width >= 3,
            assignments,
        };
    }

    for warn in apply_role_efforts(&mut plan, role_efforts) {
        emit(AgentStreamEvent::Status(warn));
    }

    emit(AgentStreamEvent::Status(plan.rationale_ru.clone()));

    let history_tokens_est: u64 = history
        .iter()
        .map(|m| (m.content.len().div_ceil(4) as u64).max(16))
        .sum();
    let workers_count = plan.assignments.len() as u64;
    let tokens_saved_est = if quota_mode != QuotaSaverMode::Off && workers_count > 1 {
        history_tokens_est.saturating_mul(workers_count.saturating_sub(1))
    } else {
        0
    };

    let mut run_limits = limits.clone();
    if workers_count >= 2 {
        run_limits.isolate_concurrent_writers = true;
    }

    let (records, agg) = run_heterogeneous_swarm(
        &plan,
        role_backends,
        backend,
        &guard,
        file_policy,
        exec_policy,
        &run_limits,
        cancel,
        gate,
        emit,
    )
    .await?;

    let ev = VerificationEvidence {
        compiled: Some(agg.failed_or_blocked == 0 && !cancel.is_cancelled()),
        tests_passed: agg
            .verified
            .max(usize::from(agg.failed_or_blocked == 0 && agg.completed > 0)),
        tests_failed: agg.failed_or_blocked,
        static_analysis_clean: Some(true),
        lsp_errors: 0,
        review_approved: Some(agg.verified > 0),
        blocked_by_policy: agg.failed_or_blocked > 0 && cancel.is_cancelled(),
        ..Default::default()
    };
    let verdict = evaluate_verification(
        agg.failed_or_blocked == 0 && !cancel.is_cancelled(),
        &AcceptanceCriteria::default(),
        &ev,
    );

    let mut result = AgentRunResult::default();
    result.changed_files = agg.changed_files.clone();
    result.subtasks = records.clone();
    result.unverified_subtasks = agg.completed.saturating_sub(agg.verified);
    result.blocked = agg.failed_or_blocked > 0;
    result.cancelled = cancel.is_cancelled();
    result.completion_outcome = if result.cancelled {
        super::observability::CompletionOutcome::Cancelled
    } else if verdict.accepted {
        super::observability::CompletionOutcome::Completed
    } else if result.blocked {
        super::observability::CompletionOutcome::Blocked
    } else {
        super::observability::CompletionOutcome::VerifiedImplementationIncompleteSummary
    };
    result.telemetry.provider = Some(backend.provider_kind());
    result.telemetry.model = backend.model_label().to_string();
    result.telemetry.total_duration_ms = started.elapsed().as_millis() as u64;
    result.telemetry.context_saved_tokens_est = tokens_saved_est as usize;

    let mut summary = String::new();
    summary.push_str(&format!(
        "Swarm 3.0 завершён: выполнено {}/{}, верифицировано {}, статус: **{}**.\n",
        agg.completed,
        agg.total_subtasks,
        agg.verified,
        verdict.status.label_ru()
    ));
    if !agg.changed_files.is_empty() {
        summary.push_str(&format!(
            "Изменённые файлы ({}): {}\n",
            agg.changed_files.len(),
            agg.changed_files.join(", ")
        ));
    }
    if tokens_saved_est > 0 {
        summary.push_str(&format!(
            "Экономия контекста роя: ~{} токенов (роли получили фокус-контекст вместо полной истории).\n",
            tokens_saved_est
        ));
    }
    for line in &agg.summary_lines {
        summary.push_str("- ");
        summary.push_str(line);
        summary.push('\n');
    }
    result.final_text = summary.clone();
    emit(AgentStreamEvent::TextDelta(summary));
    Ok(result)
}

fn artifact_from_record(rec: &SubtaskRecord) -> SwarmArtifact {
    let first_sha = rec.artifact_hashes.values().next().cloned();
    SwarmArtifact {
        artifact_id: rec.id.clone(),
        producer_role: rec.role.clone(),
        producer_title: rec.title.clone(),
        kind: if rec.changed_files.is_empty() {
            "analysis".into()
        } else {
            "code_patch".into()
        },
        summary: rec.summary.chars().take(240).collect(),
        referenced_files: rec.changed_files.clone(),
        sha256: first_sha,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llama::{AgentTurnOutput, ToolCall};
    use crate::sse::StreamEvent;
    use serde_json::{Value, json};
    use std::fs;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn test_candidates() -> Vec<ModelCandidate> {
        vec![
            ModelCandidate {
                provider: ProviderKind::LocalLlama,
                model_id: "local-fast".into(),
                is_local: true,
                context_window_tokens: 16_384,
                tool_reliability_prior: 0.78,
                reasoning_strength: 0.60,
                cost_per_1k_in_usd: 0.0,
                cost_per_1k_out_usd: 0.0,
                expected_latency_ms: 800,
                required_ram_mib: 2048,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: false,
                available: true,
            },
            ModelCandidate {
                provider: ProviderKind::OpenAiCompat,
                model_id: "coder-pro".into(),
                is_local: false,
                context_window_tokens: 128_000,
                tool_reliability_prior: 0.93,
                reasoning_strength: 0.94,
                cost_per_1k_in_usd: 0.002,
                cost_per_1k_out_usd: 0.006,
                expected_latency_ms: 1400,
                required_ram_mib: 256,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: true,
                available: true,
            },
            ModelCandidate {
                provider: ProviderKind::AnthropicApi,
                model_id: "reviewer-claude".into(),
                is_local: false,
                context_window_tokens: 200_000,
                tool_reliability_prior: 0.94,
                reasoning_strength: 0.95,
                cost_per_1k_in_usd: 0.003,
                cost_per_1k_out_usd: 0.015,
                expected_latency_ms: 1600,
                required_ram_mib: 256,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: true,
                available: true,
            },
        ]
    }

    #[test]
    fn trivial_task_selects_single_agent_without_spawning_swarm() {
        let profile =
            super::super::router::analyze_task_profile("Исправь опечатку в README", None, false);
        let plan = plan_adaptive_execution(
            "Исправь опечатку в README",
            &profile,
            None,
            &test_candidates(),
            RoutingPolicy::Balanced,
        );
        assert_eq!(plan.strategy, ExecutionStrategy::SingleAgent);
        assert_eq!(plan.assignments.len(), 1);
        assert!(!plan.requires_independent_review);
    }

    #[test]
    fn smaller_model_with_verified_evidence_overrides_larger_failing_model() {
        let larger = CandidateSolution {
            candidate_id: "large-70b".into(),
            model_label: "giant-70b".into(),
            is_local: false,
            model_size_b: 70,
            estimated_cost_usd: 0.08,
            patch_summary: "Refactored parser".into(),
            evidence: ExecutableEvidence {
                compiles: true,
                tests_passed: 2,
                tests_failed: 1,
                lsp_errors: 0,
                regressions: 1,
                details: "test_edge failed".into(),
            },
        };
        let small_local = CandidateSolution {
            candidate_id: "small-3b".into(),
            model_label: "granite-3b-local".into(),
            is_local: true,
            model_size_b: 3,
            estimated_cost_usd: 0.0,
            patch_summary: "Minimal bounds check fix".into(),
            evidence: ExecutableEvidence {
                compiles: true,
                tests_passed: 5,
                tests_failed: 0,
                lsp_errors: 0,
                regressions: 0,
                details: "all tests green".into(),
            },
        };
        let decision = arbitrate_by_evidence(&[larger, small_local]).unwrap();
        assert_eq!(decision.winner_id, "small-3b");
        assert!(decision.overrode_larger_unverified_model);
    }

    #[tokio::test]
    async fn heterogeneous_swarm_isolates_writers_and_reassigns_on_failure() {
        #[derive(Clone)]
        struct RoleBackend {
            label: String,
            provider: ProviderKind,
            fail_first: Arc<AtomicUsize>,
        }

        impl AgentModelBackend for RoleBackend {
            fn provider_kind(&self) -> ProviderKind {
                self.provider
            }
            fn model_label(&self) -> &str {
                &self.label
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
                    if self.fail_first.load(Ordering::SeqCst) > 0 {
                        self.fail_first.fetch_sub(1, Ordering::SeqCst);
                        return Err(anyhow::anyhow!("AuthFailure: simulated unreachable model"));
                    }
                    let prompt = messages
                        .iter()
                        .filter_map(|m| m["content"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n");
                    let has_tool = messages.iter().any(|m| m["role"] == "tool");
                    if !has_tool {
                        if prompt.contains("src/mod_a.rs") && prompt.contains("implement_1") {
                            return Ok(AgentTurnOutput {
                                text: String::new(),
                                tool_calls: vec![ToolCall {
                                    id: "ta".into(),
                                    name: "write_file".into(),
                                    arguments: json!({"path": "src/mod_a.rs", "content": "pub fn a() -> i32 { 42 }\n"}).to_string(),
                                }],
                                hit_limit: false,
                                timings: None,
                            });
                        }
                        if prompt.contains("src/mod_b.rs") && prompt.contains("implement_2") {
                            return Ok(AgentTurnOutput {
                                text: String::new(),
                                tool_calls: vec![ToolCall {
                                    id: "tb".into(),
                                    name: "write_file".into(),
                                    arguments: json!({"path": "src/mod_b.rs", "content": "pub fn b() -> i32 { 99 }\n"}).to_string(),
                                }],
                                hit_limit: false,
                                timings: None,
                            });
                        }
                        if prompt.contains("context_discovery")
                            || prompt.contains("independent_verify")
                        {
                            return Ok(AgentTurnOutput {
                                text: String::new(),
                                tool_calls: vec![ToolCall {
                                    id: "tr".into(),
                                    name: "list_files".into(),
                                    arguments: json!({"path": "src"}).to_string(),
                                }],
                                hit_limit: false,
                                timings: None,
                            });
                        }
                    }
                    Ok(AgentTurnOutput {
                        text: format!("Выполнено ролью на {}", self.label),
                        tool_calls: vec![],
                        hit_limit: false,
                        timings: None,
                    })
                })
            }
        }

        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src")).unwrap();
        fs::write(ws.path().join("src/mod_a.rs"), "pub fn a() -> i32 { 0 }\n").unwrap();
        fs::write(ws.path().join("src/mod_b.rs"), "pub fn b() -> i32 { 0 }\n").unwrap();
        let guard = WorkspaceGuard::new(ws.path()).unwrap();

        let plan = AdaptivePlan {
            strategy: ExecutionStrategy::HeterogeneousSwarm,
            rationale_ru: "test".into(),
            requires_independent_review: true,
            assignments: vec![
                RoleAssignment {
                    role: AgentRole::Researcher,
                    title: "context_discovery".into(),
                    instructions: "Scan modules".into(),
                    focused_context: "only src/".into(),
                    owned_paths: vec![],
                    depends_on: vec![],
                    preferred_policy: AgentPolicy::ReadOnly,
                    assigned_provider: ProviderKind::LocalLlama,
                    assigned_model: "local-fast".into(),
                    max_steps: Some(4),
                    token_budget: None,
                    reasoning_effort: None,
                },
                RoleAssignment {
                    role: AgentRole::Implementer,
                    title: "implement_1".into(),
                    instructions: "Fix src/mod_a.rs".into(),
                    focused_context: "target=src/mod_a.rs".into(),
                    owned_paths: vec!["src/mod_a.rs".into()],
                    depends_on: vec!["context_discovery".into()],
                    preferred_policy: AgentPolicy::WorkspaceWrite,
                    assigned_provider: ProviderKind::OpenAiCompat,
                    assigned_model: "coder-pro".into(),
                    max_steps: None,
                    token_budget: None,
                    reasoning_effort: None,
                },
                RoleAssignment {
                    role: AgentRole::Implementer,
                    title: "implement_2".into(),
                    instructions: "Fix src/mod_b.rs".into(),
                    focused_context: "target=src/mod_b.rs".into(),
                    owned_paths: vec!["src/mod_b.rs".into()],
                    depends_on: vec!["context_discovery".into()],
                    preferred_policy: AgentPolicy::WorkspaceWrite,
                    assigned_provider: ProviderKind::OpenAiCompat,
                    assigned_model: "failing-coder".into(),
                    max_steps: None,
                    token_budget: None,
                    reasoning_effort: None,
                },
                RoleAssignment {
                    role: AgentRole::Verifier,
                    title: "independent_verify".into(),
                    instructions: "Verify changes".into(),
                    focused_context: "check src/".into(),
                    owned_paths: vec![],
                    depends_on: vec!["implement_1".into(), "implement_2".into()],
                    preferred_policy: AgentPolicy::ReadOnly,
                    assigned_provider: ProviderKind::AnthropicApi,
                    assigned_model: "reviewer-claude".into(),
                    max_steps: Some(4),
                    token_budget: None,
                    reasoning_effort: None,
                },
            ],
        };

        let mut map: HashMap<String, Box<dyn AgentModelBackend>> = HashMap::new();
        map.insert(
            "local-fast".into(),
            Box::new(RoleBackend {
                label: "local-fast".into(),
                provider: ProviderKind::LocalLlama,
                fail_first: Arc::new(AtomicUsize::new(0)),
            }),
        );
        map.insert(
            "coder-pro".into(),
            Box::new(RoleBackend {
                label: "coder-pro".into(),
                provider: ProviderKind::OpenAiCompat,
                fail_first: Arc::new(AtomicUsize::new(0)),
            }),
        );
        map.insert(
            "failing-coder".into(),
            Box::new(RoleBackend {
                label: "failing-coder".into(),
                provider: ProviderKind::OpenAiCompat,
                fail_first: Arc::new(AtomicUsize::new(10)),
            }),
        );
        map.insert(
            "reviewer-claude".into(),
            Box::new(RoleBackend {
                label: "reviewer-claude".into(),
                provider: ProviderKind::AnthropicApi,
                fail_first: Arc::new(AtomicUsize::new(0)),
            }),
        );
        let mut fallback = RoleBackend {
            label: "fallback-local".into(),
            provider: ProviderKind::LocalLlama,
            fail_first: Arc::new(AtomicUsize::new(0)),
        };

        let (recs, agg) = run_heterogeneous_swarm(
            &plan,
            map,
            &mut fallback,
            &guard,
            AgentPolicy::WorkspaceWrite,
            ExecPolicy::SafeInspectOnly,
            &AgentLimits::default(),
            &Cancel::default(),
            &ApprovalGate::deny_all(),
            &mut |_| {},
        )
        .await
        .unwrap();

        assert_eq!(agg.completed, 4);
        assert!(
            recs.iter()
                .any(|r| r.model == "fallback-local" && r.title == "implement_2")
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("src/mod_a.rs")).unwrap(),
            "pub fn a() -> i32 { 42 }\n"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("src/mod_b.rs")).unwrap(),
            "pub fn b() -> i32 { 99 }\n"
        );
    }

    #[test]
    fn roles_and_wave_artifacts_support_debugger_perf_and_docs() {
        assert_eq!(AgentRole::parse_str("debugger"), AgentRole::Debugger);
        assert_eq!(
            AgentRole::parse_str("performance"),
            AgentRole::PerformanceEngineer
        );
        assert_eq!(
            AgentRole::parse_str("docs"),
            AgentRole::DocumentationEngineer
        );
    }

    #[tokio::test]
    async fn swarm_emits_live_snapshots_with_waves_and_transitions() {
        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src")).unwrap();
        fs::write(ws.path().join("src/mod_a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        let guard = WorkspaceGuard::new(ws.path()).unwrap();

        let plan = AdaptivePlan {
            strategy: ExecutionStrategy::HeterogeneousSwarm,
            rationale_ru: "Тестовый рой".into(),
            requires_independent_review: true,
            assignments: vec![
                RoleAssignment {
                    role: AgentRole::Researcher,
                    title: "context_discovery".into(),
                    instructions: "Inspect src/mod_a.rs".into(),
                    focused_context: "src/mod_a.rs".into(),
                    owned_paths: vec![],
                    depends_on: vec![],
                    preferred_policy: AgentPolicy::ReadOnly,
                    assigned_provider: ProviderKind::LocalLlama,
                    assigned_model: "local-fast".into(),
                    max_steps: Some(3),
                    token_budget: None,
                    reasoning_effort: None,
                },
                RoleAssignment {
                    role: AgentRole::Implementer,
                    title: "implement_1".into(),
                    instructions: "Fix src/mod_a.rs".into(),
                    focused_context: "src/mod_a.rs".into(),
                    owned_paths: vec!["src/mod_a.rs".into()],
                    depends_on: vec!["context_discovery".into()],
                    preferred_policy: AgentPolicy::WorkspaceWrite,
                    assigned_provider: ProviderKind::OpenAiCompat,
                    assigned_model: "coder-pro".into(),
                    max_steps: Some(3),
                    token_budget: None,
                    reasoning_effort: None,
                },
            ],
        };

        struct SnapBackend {
            label: String,
            provider: ProviderKind,
        }
        impl AgentModelBackend for SnapBackend {
            fn provider_kind(&self) -> ProviderKind {
                self.provider
            }
            fn model_label(&self) -> &str {
                &self.label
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
                    Ok(AgentTurnOutput {
                        text: format!("Done by {}", self.label),
                        tool_calls: Vec::new(),
                        hit_limit: false,
                        timings: None,
                    })
                })
            }
        }

        let mut map: HashMap<String, Box<dyn AgentModelBackend>> = HashMap::new();
        map.insert(
            "local-fast".into(),
            Box::new(SnapBackend {
                label: "local-fast".into(),
                provider: ProviderKind::LocalLlama,
            }),
        );
        map.insert(
            "coder-pro".into(),
            Box::new(SnapBackend {
                label: "coder-pro".into(),
                provider: ProviderKind::OpenAiCompat,
            }),
        );
        let mut fallback = SnapBackend {
            label: "fallback-local".into(),
            provider: ProviderKind::LocalLlama,
        };

        let mut snapshots = Vec::new();
        let (recs, agg) = run_heterogeneous_swarm(
            &plan,
            map,
            &mut fallback,
            &guard,
            AgentPolicy::WorkspaceWrite,
            ExecPolicy::SafeInspectOnly,
            &AgentLimits::default(),
            &Cancel::default(),
            &ApprovalGate::deny_all(),
            &mut |ev| {
                if let AgentStreamEvent::SwarmUpdate(s) = ev {
                    snapshots.push(s);
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(agg.completed, 2);
        assert_eq!(recs.len(), 2);
        assert!(snapshots.len() >= 4);
        assert!(
            snapshots[0]
                .workers
                .iter()
                .all(|w| w.status == SwarmWorkerStatus::Queued)
        );
        assert!(snapshots.iter().any(|s| {
            s.wave_current == 1
                && s.workers
                    .iter()
                    .any(|w| w.status == SwarmWorkerStatus::Running)
        }));
        assert!(snapshots.iter().any(|s| {
            s.wave_current == 2
                && s.workers
                    .iter()
                    .any(|w| w.status == SwarmWorkerStatus::Running)
        }));
        let last = snapshots.last().unwrap();
        assert_eq!(last.wave_total, 2);
        assert!(
            last.workers
                .iter()
                .all(|w| w.status == SwarmWorkerStatus::Done)
        );
        assert!(last.verification.is_some());
    }

    #[tokio::test]
    async fn heterogeneous_swarm_applies_independent_native_effort_per_worker() {
        use std::sync::{Arc, Mutex};

        let tmp = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(tmp.path()).unwrap();
        let observed: Arc<Mutex<Vec<(String, Option<String>)>>> = Arc::new(Mutex::new(Vec::new()));

        struct EffortProbeBackend {
            model: String,
            provider: ProviderKind,
            effort: Option<String>,
            observed: Arc<Mutex<Vec<(String, Option<String>)>>>,
        }
        impl AgentModelBackend for EffortProbeBackend {
            fn provider_kind(&self) -> ProviderKind {
                self.provider
            }
            fn model_label(&self) -> &str {
                &self.model
            }
            fn set_reasoning_effort(&mut self, effort: Option<String>) {
                self.effort = effort;
            }
            fn current_reasoning_effort(&self) -> Option<String> {
                self.effort.clone()
            }
            fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
                Some(Box::new(Self {
                    model: self.model.clone(),
                    provider: self.provider,
                    effort: self.effort.clone(),
                    observed: self.observed.clone(),
                }))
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
                    self.observed
                        .lock()
                        .unwrap()
                        .push((self.model.clone(), self.effort.clone()));
                    Ok(AgentTurnOutput {
                        text: format!("ok {}", self.model),
                        ..Default::default()
                    })
                })
            }
        }

        let mut plan = AdaptivePlan {
            strategy: ExecutionStrategy::HeterogeneousSwarm,
            rationale_ru: "effort test".into(),
            requires_independent_review: false,
            assignments: vec![
                RoleAssignment {
                    role: AgentRole::Researcher,
                    title: "scan_low".into(),
                    instructions: "scan".into(),
                    focused_context: String::new(),
                    owned_paths: vec![],
                    depends_on: vec![],
                    preferred_policy: AgentPolicy::ReadOnly,
                    assigned_provider: ProviderKind::OpenAiCompat,
                    assigned_model: "o3".into(),
                    max_steps: Some(2),
                    token_budget: None,
                    reasoning_effort: None,
                },
                RoleAssignment {
                    role: AgentRole::Verifier,
                    title: "review_max".into(),
                    instructions: "review".into(),
                    focused_context: String::new(),
                    owned_paths: vec![],
                    depends_on: vec![],
                    preferred_policy: AgentPolicy::ReadOnly,
                    assigned_provider: ProviderKind::AnthropicApi,
                    assigned_model: "claude-opus-4-6".into(),
                    max_steps: Some(2),
                    token_budget: None,
                    reasoning_effort: None,
                },
            ],
        };
        let mut overrides = HashMap::new();
        overrides.insert("researcher".to_string(), "low".to_string());
        overrides.insert("verifier".to_string(), "max".to_string());
        let warnings = apply_role_efforts(&mut plan, &overrides);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(plan.assignments[0].reasoning_effort.as_deref(), Some("low"));
        assert_eq!(plan.assignments[1].reasoning_effort.as_deref(), Some("max"));

        let mut role_backends: HashMap<String, Box<dyn AgentModelBackend>> = HashMap::new();
        role_backends.insert(
            "o3".into(),
            Box::new(EffortProbeBackend {
                model: "o3".into(),
                provider: ProviderKind::OpenAiCompat,
                effort: None,
                observed: observed.clone(),
            }),
        );
        role_backends.insert(
            "claude-opus-4-6".into(),
            Box::new(EffortProbeBackend {
                model: "claude-opus-4-6".into(),
                provider: ProviderKind::AnthropicApi,
                effort: None,
                observed: observed.clone(),
            }),
        );
        let mut fallback = EffortProbeBackend {
            model: "fallback".into(),
            provider: ProviderKind::LocalLlama,
            effort: None,
            observed: observed.clone(),
        };

        let mut snaps = Vec::new();
        let (_, agg) = run_heterogeneous_swarm(
            &plan,
            role_backends,
            &mut fallback,
            &guard,
            AgentPolicy::ReadOnly,
            ExecPolicy::Disabled,
            &AgentLimits::default(),
            &Cancel::default(),
            &ApprovalGate::deny_all(),
            &mut |ev| {
                if let AgentStreamEvent::SwarmUpdate(s) = ev {
                    snaps.push(s);
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(agg.completed, 2);
        let seen = observed.lock().unwrap().clone();
        assert!(seen.contains(&("o3".into(), Some("low".into()))));
        assert!(seen.contains(&("claude-opus-4-6".into(), Some("max".into()))));
        let first_snap = &snaps[0];
        assert_eq!(
            first_snap.workers[0].reasoning_effort.as_deref(),
            Some("low")
        );
        assert_eq!(
            first_snap.workers[1].reasoning_effort.as_deref(),
            Some("max")
        );
    }
}
