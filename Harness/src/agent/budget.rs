//! Централизованный иерархический менеджер бюджетов для всех агентов и субагентов KAIC.
//!
//! Гарантирует:
//! - наследование абсолютного дедлайна родителя с обязательным резервом времени на финальную верификацию;
//! - ограниченные дефолты для ВСЕХ ролей (включая `reviewer`/`verifier` = 9 шагов) даже при `FullAccess`/`Unrestricted`;
//! - контроль лимитов шагов, вызовов инструментов, токенов и wall-clock времени;
//! - обнаружение отсутствия семантического прогресса (повторные чтения/поиски без новых фактов);
//! - структурированные частичные результаты при исчерпании бюджета или отмене.

use super::AgentLimits;
use super::subagents::AgentRole;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// Дефолтные ограничения для отдельной роли субагента.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleBudgetDefaults {
    pub max_steps: usize,
    pub max_tool_calls: usize,
    pub max_wall_secs: u64,
    pub max_tokens: u64,
    pub max_no_progress_steps: usize,
}

/// Политика распределения бюджета между родителем и дочерними субагентами.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubagentBudgetPolicy {
    /// Минимальный резерв времени, который родитель оставляет себе на финальную верификацию и доставку.
    pub parent_reserve_min_secs: u64,
    /// Максимальный резерв времени родителя (чтобы не душить субагента на очень длинных прогонах).
    pub parent_reserve_max_secs: u64,
    /// Доля оставшегося времени родителя (в процентах), резервируемая родителю.
    pub parent_reserve_pct: u8,
    /// Дефолт шагов для `reviewer` и `verifier` (8–10 по контракту Этапа 17).
    pub default_reviewer_steps: usize,
    pub default_reviewer_tool_calls: usize,
    pub default_reviewer_wall_secs: u64,
    pub default_reviewer_tokens: u64,
}

impl Default for SubagentBudgetPolicy {
    fn default() -> Self {
        Self {
            parent_reserve_min_secs: 45,
            parent_reserve_max_secs: 120,
            parent_reserve_pct: 20,
            default_reviewer_steps: 9,
            default_reviewer_tool_calls: 16,
            default_reviewer_wall_secs: 90,
            default_reviewer_tokens: 120_000,
        }
    }
}

impl SubagentBudgetPolicy {
    pub fn defaults_for_role(&self, role: &AgentRole) -> RoleBudgetDefaults {
        match role {
            AgentRole::Reviewer | AgentRole::Verifier => RoleBudgetDefaults {
                max_steps: self.default_reviewer_steps.clamp(1, 20),
                max_tool_calls: self.default_reviewer_tool_calls.max(2),
                max_wall_secs: self.default_reviewer_wall_secs.max(10),
                max_tokens: self.default_reviewer_tokens.max(4_000),
                max_no_progress_steps: 3,
            },
            AgentRole::Researcher | AgentRole::Architect | AgentRole::DocumentationEngineer => {
                RoleBudgetDefaults {
                    max_steps: 10,
                    max_tool_calls: 20,
                    max_wall_secs: 120,
                    max_tokens: 160_000,
                    max_no_progress_steps: 4,
                }
            }
            AgentRole::Implementer
            | AgentRole::Debugger
            | AgentRole::Tester
            | AgentRole::PerformanceEngineer => RoleBudgetDefaults {
                max_steps: 16,
                max_tool_calls: 32,
                max_wall_secs: 180,
                max_tokens: 240_000,
                max_no_progress_steps: 4,
            },
            AgentRole::Coordinator | AgentRole::Custom(_) => RoleBudgetDefaults {
                max_steps: 12,
                max_tool_calls: 24,
                max_wall_secs: 120,
                max_tokens: 180_000,
                max_no_progress_steps: 4,
            },
        }
    }

    pub fn compute_parent_reserve_secs(&self, parent_remaining_secs: u64) -> u64 {
        let pct_share =
            parent_remaining_secs.saturating_mul(self.parent_reserve_pct.clamp(0, 80) as u64) / 100;
        pct_share.clamp(self.parent_reserve_min_secs, self.parent_reserve_max_secs)
    }
}

/// Явные (опциональные) переопределения бюджета из `SubtaskSpec`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentBudgetOverride {
    pub max_steps: Option<usize>,
    pub max_wall_secs: Option<u64>,
    pub max_tool_calls: Option<usize>,
    pub max_tokens: Option<u64>,
}

/// Причина завершения субагента (фиксируется в `SubtaskRecord`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentTerminationReason {
    #[default]
    Completed,
    StepBudgetExhausted,
    ToolCallBudgetExhausted,
    TokenBudgetExhausted,
    WallBudgetExhausted,
    ParentReserveReached,
    SemanticLoopDetected,
    NoProgressDetected,
    Cancelled,
    Error,
}

impl SubagentTerminationReason {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Completed => "завершено",
            Self::StepBudgetExhausted => "исчерпан бюджет шагов",
            Self::ToolCallBudgetExhausted => "исчерпан бюджет вызовов инструментов",
            Self::TokenBudgetExhausted => "исчерпан бюджет токенов",
            Self::WallBudgetExhausted => "исчерпан лимит времени субагента",
            Self::ParentReserveReached => "достигнут резерв времени родительской задачи",
            Self::SemanticLoopDetected => "обнаружен семантический цикл",
            Self::NoProgressDetected => "нет прогресса несколько шагов подряд",
            Self::Cancelled => "отменено",
            Self::Error => "ошибка выполнения",
        }
    }

    pub fn is_budget_stop(self) -> bool {
        matches!(
            self,
            Self::StepBudgetExhausted
                | Self::ToolCallBudgetExhausted
                | Self::TokenBudgetExhausted
                | Self::WallBudgetExhausted
                | Self::ParentReserveReached
                | Self::SemanticLoopDetected
                | Self::NoProgressDetected
        )
    }
}

/// Выделенный бюджет на конкретный запуск субагента.
#[derive(Clone, Debug)]
pub struct AllocatedSubagentBudget {
    pub max_steps: usize,
    pub max_tool_calls: usize,
    pub max_tokens: u64,
    pub max_wall_secs: u64,
    pub effective_deadline: Option<Instant>,
    pub max_no_progress_steps: usize,
    pub parent_reserve_applied_secs: u64,
}

/// Итоговая телеметрия расхода бюджета субагентом.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentBudgetUsage {
    pub steps_used: usize,
    pub max_steps: usize,
    pub tool_calls_used: usize,
    pub max_tool_calls: usize,
    pub tokens_used: u64,
    pub max_tokens: u64,
    pub wall_ms: u64,
    pub max_wall_secs: u64,
    pub termination_reason: SubagentTerminationReason,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub partial_findings: Vec<String>,
}

/// Выделяет ограниченный бюджет для субагента с учётом роли, дедлайна родителя и резерва родителя.
/// Даже если родитель работает с `AgentPolicy::FullAccess` и `ExecPolicy::Unrestricted`,
/// субагент НИКОГДА не получает `unlimited()`.
pub fn allocate_subagent_budget(
    role: &AgentRole,
    overrides: SubagentBudgetOverride,
    parent_limits: &AgentLimits,
    parent_deadline: Option<Instant>,
    now: Instant,
    policy: &SubagentBudgetPolicy,
) -> Result<AllocatedSubagentBudget, String> {
    let base = policy.defaults_for_role(role);

    let mut max_steps = overrides
        .max_steps
        .filter(|&v| v > 0)
        .map_or(base.max_steps, |req| {
            req.min(base.max_steps.max(req.min(24)))
        });
    if parent_limits.max_steps > 0 {
        // Не позволяем субагенту запрашивать больше шагов, чем весь бюджет родителя.
        max_steps = max_steps.min(parent_limits.max_steps.max(1));
    }

    let mut max_tool_calls = overrides
        .max_tool_calls
        .filter(|&v| v > 0)
        .unwrap_or(base.max_tool_calls);
    if parent_limits.max_total_tool_calls > 0 {
        max_tool_calls = max_tool_calls.min(parent_limits.max_total_tool_calls.max(1));
    }

    let mut max_tokens = overrides
        .max_tokens
        .filter(|&v| v > 0)
        .unwrap_or(base.max_tokens);
    if let Some(parent_tok) = parent_limits.resource_budget.max_total_tokens
        && parent_tok > 0
    {
        max_tokens = max_tokens.min(parent_tok);
    }

    let mut max_wall_secs = overrides
        .max_wall_secs
        .filter(|&v| v > 0)
        .unwrap_or(base.max_wall_secs);
    let mut effective_deadline = Some(now + Duration::from_secs(max_wall_secs));
    let mut parent_reserve_applied_secs = 0u64;

    if let Some(p_dl) = parent_deadline {
        let remaining_secs = p_dl.saturating_duration_since(now).as_secs();
        let reserve = policy.compute_parent_reserve_secs(remaining_secs);
        parent_reserve_applied_secs = reserve;
        if remaining_secs <= reserve {
            return Err(format!(
                "Резерв времени родительской задачи: осталось {remaining_secs} с (резерв на верификацию и доставку: {reserve} с) — запуск субагента роли «{}» отложен.",
                role.label()
            ));
        }
        let available_for_child = remaining_secs.saturating_sub(reserve);
        max_wall_secs = max_wall_secs.min(available_for_child);
        effective_deadline = Some(now + Duration::from_secs(max_wall_secs));
    } else if parent_limits.max_wall_secs > 0 {
        let reserve = policy.compute_parent_reserve_secs(parent_limits.max_wall_secs);
        parent_reserve_applied_secs = reserve;
        if parent_limits.max_wall_secs > reserve {
            let cap = parent_limits.max_wall_secs.saturating_sub(reserve);
            max_wall_secs = max_wall_secs.min(cap);
            effective_deadline = Some(now + Duration::from_secs(max_wall_secs));
        }
    }

    Ok(AllocatedSubagentBudget {
        max_steps: max_steps.max(1),
        max_tool_calls: max_tool_calls.max(1),
        max_tokens: max_tokens.max(1_000),
        max_wall_secs: max_wall_secs.max(1),
        effective_deadline,
        max_no_progress_steps: base.max_no_progress_steps.max(2),
        parent_reserve_applied_secs,
    })
}

/// Отслеживает реальный семантический прогресс субагента, чтобы ловить бесконечные
/// повторные чтения одних и тех же файлов и однотипные поиски без новых данных.
#[derive(Clone, Debug, Default)]
pub struct ProgressTracker {
    seen_files: HashSet<String>,
    seen_output_hashes: HashSet<u64>,
    stagnant_steps: usize,
    max_stagnant_steps: usize,
    warned: bool,
    findings: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgressVerdict {
    Progress,
    Warn(String),
    Stop(String),
}

impl ProgressTracker {
    pub fn new(max_stagnant_steps: usize) -> Self {
        Self {
            seen_files: HashSet::new(),
            seen_output_hashes: HashSet::new(),
            stagnant_steps: 0,
            max_stagnant_steps: max_stagnant_steps.max(2),
            warned: false,
            findings: Vec::new(),
        }
    }

    fn hash_str(s: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.hash(&mut h);
        h.finish()
    }

    /// Фиксирует завершённый шаг инструмента и возвращает вердикт о наличии прогресса.
    pub fn record_step(
        &mut self,
        tool_name: &str,
        ok: bool,
        inspected_file: Option<&str>,
        changed_files: &[String],
        summary: &str,
        output_preview: &str,
    ) -> ProgressVerdict {
        let mut made_progress = false;

        if !changed_files.is_empty() {
            made_progress = true;
            self.record_finding(format!("Изменены файлы: {}", changed_files.join(", ")));
        }
        if let Some(file) = inspected_file
            && self.seen_files.insert(file.to_string())
        {
            made_progress = true;
            self.record_finding(format!("Проверен файл: {file}"));
        }
        if ok && matches!(tool_name, "run_check" | "browser_check" | "lsp_query") {
            let key = format!("{tool_name}:{summary}");
            if self.seen_output_hashes.insert(Self::hash_str(&key)) {
                made_progress = true;
                self.record_finding(format!("{tool_name}: {summary}"));
            }
        }
        if ok && !output_preview.trim().is_empty() {
            let normalized: String = output_preview
                .split_whitespace()
                .take(48)
                .collect::<Vec<_>>()
                .join(" ");
            let h = Self::hash_str(&format!("{tool_name}:{normalized}"));
            if self.seen_output_hashes.insert(h) {
                made_progress = true;
            }
        }

        if made_progress {
            self.stagnant_steps = 0;
            return ProgressVerdict::Progress;
        }

        self.stagnant_steps += 1;
        if self.stagnant_steps >= self.max_stagnant_steps && self.warned {
            ProgressVerdict::Stop(format!(
                "Субагент остановлен: нет нового прогресса {} шагов подряд (повторные действия без новых файлов/проверок/данных).",
                self.stagnant_steps
            ))
        } else if self.stagnant_steps >= self.max_stagnant_steps.saturating_sub(1).max(2)
            && !self.warned
        {
            self.warned = true;
            ProgressVerdict::Warn(format!(
                "[KAIC BUDGET GUARD] Последние {} шагов не дали новых данных (повторные чтения/поиски). Заверши задачу кратким структурированным итогом на основе уже собранных фактов.",
                self.stagnant_steps
            ))
        } else {
            ProgressVerdict::Progress
        }
    }

    pub fn record_finding(&mut self, note: impl Into<String>) {
        let note = note.into();
        let trimmed = note.trim();
        if trimmed.is_empty() {
            return;
        }
        if !self.findings.iter().any(|f| f == trimmed) && self.findings.len() < 12 {
            let clipped: String = trimmed.chars().take(180).collect();
            self.findings.push(clipped);
        }
    }

    pub fn findings(&self) -> &[String] {
        &self.findings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewer_role_gets_bounded_default_even_for_unlimited_parent() {
        let parent = AgentLimits::unlimited();
        let policy = SubagentBudgetPolicy::default();
        let alloc = allocate_subagent_budget(
            &AgentRole::Reviewer,
            SubagentBudgetOverride::default(),
            &parent,
            None,
            Instant::now(),
            &policy,
        )
        .expect("must allocate");
        assert!((8..=10).contains(&alloc.max_steps));
        assert!(alloc.max_tool_calls > 0 && alloc.max_tool_calls <= 24);
        assert!(alloc.max_wall_secs > 0 && alloc.max_wall_secs <= 120);
        assert!(alloc.max_tokens > 0 && alloc.max_tokens <= 200_000);
    }

    #[test]
    fn parent_reserve_blocks_or_caps_subagent_wall_budget() {
        let parent = AgentLimits::unlimited();
        let policy = SubagentBudgetPolicy::default();
        let now = Instant::now();

        // Осталось 30 секунд (< минимального резерва 45с) — субагент не должен стартовать.
        let blocked = allocate_subagent_budget(
            &AgentRole::Reviewer,
            SubagentBudgetOverride::default(),
            &parent,
            Some(now + Duration::from_secs(30)),
            now,
            &policy,
        );
        assert!(blocked.is_err());

        // Осталось 100 секунд -> резерв 45с -> субагенту доступно не более 55с.
        let capped = allocate_subagent_budget(
            &AgentRole::Implementer,
            SubagentBudgetOverride {
                max_wall_secs: Some(300),
                ..Default::default()
            },
            &parent,
            Some(now + Duration::from_secs(100)),
            now,
            &policy,
        )
        .expect("capped allocation");
        assert!(capped.max_wall_secs <= 55);
        assert_eq!(capped.parent_reserve_applied_secs, 45);
    }

    #[test]
    fn progress_tracker_warns_then_stops_repeated_reads() {
        let mut tracker = ProgressTracker::new(3);
        assert_eq!(
            tracker.record_step(
                "read_file",
                true,
                Some("src/main.rs"),
                &[],
                "read",
                "fn main() {}"
            ),
            ProgressVerdict::Progress
        );
        // Повторные идентичные чтения не дают прогресса.
        assert_eq!(
            tracker.record_step(
                "read_file",
                true,
                Some("src/main.rs"),
                &[],
                "read",
                "fn main() {}"
            ),
            ProgressVerdict::Progress
        );
        assert!(matches!(
            tracker.record_step(
                "read_file",
                true,
                Some("src/main.rs"),
                &[],
                "read",
                "fn main() {}"
            ),
            ProgressVerdict::Warn(_)
        ));
        assert!(matches!(
            tracker.record_step(
                "read_file",
                true,
                Some("src/main.rs"),
                &[],
                "read",
                "fn main() {}"
            ),
            ProgressVerdict::Stop(_)
        ));
        assert!(!tracker.findings().is_empty());
    }
}
