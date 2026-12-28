//! Интеллектуальный маршрутизатор моделей (Intelligent Model Router) для KAIC Stage 3:
//! - Учитывает язык, сложность задачи, контекст, RAM/VRAM, приватность, стоимость и латентность;
//! - Поддерживает политики `MaximumQuality`, `MinimumCost`, `MinimumLatency`, `LocalOnly`, `CloudOnly`, `Balanced`, `Custom`;
//! - Обучается на реальных исходах выполнения (`ModelOutcomeStats`) с персистентностью;
//! - Предоставляет режимы рабочего процесса (`WorkflowMode`) и прозрачное объяснение выбора.

use super::project_intel::{BuildSystemKind, ProjectIntelligenceIndex};
use super::providers::{ProviderCapabilities, ProviderKind};
use super::{AgentLimits, SandboxMode};
use crate::storage;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutingWeights {
    pub quality: f32,
    pub cost: f32,
    pub latency: f32,
    pub reliability: f32,
    pub local_preference: f32,
}

impl Default for RoutingWeights {
    fn default() -> Self {
        Self {
            quality: 0.35,
            cost: 0.20,
            latency: 0.15,
            reliability: 0.30,
            local_preference: 0.05,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "weights", rename_all = "snake_case")]
pub enum RoutingPolicy {
    MaximumQuality,
    MinimumCost,
    MinimumLatency,
    LocalOnly,
    CloudOnly,
    #[default]
    Balanced,
    Custom(RoutingWeights),
}

impl RoutingPolicy {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "quality" | "max_quality" | "maximum_quality" => Ok(Self::MaximumQuality),
            "cost" | "min_cost" | "minimum_cost" => Ok(Self::MinimumCost),
            "latency" | "fast" | "min_latency" | "minimum_latency" => Ok(Self::MinimumLatency),
            "local" | "local_only" => Ok(Self::LocalOnly),
            "cloud" | "cloud_only" => Ok(Self::CloudOnly),
            "balanced" | "auto" => Ok(Self::Balanced),
            other => bail!(
                "Неизвестная политика маршрутизации «{other}» (ожидалось: quality, cost, latency, local, cloud, balanced)"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MaximumQuality => "maximum_quality",
            Self::MinimumCost => "minimum_cost",
            Self::MinimumLatency => "minimum_latency",
            Self::LocalOnly => "local_only",
            Self::CloudOnly => "cloud_only",
            Self::Balanced => "balanced",
            Self::Custom(_) => "custom",
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::MaximumQuality => "макс. качество",
            Self::MinimumCost => "мин. стоимость",
            Self::MinimumLatency => "мин. задержка",
            Self::LocalOnly => "только локально",
            Self::CloudOnly => "только облако",
            Self::Balanced => "сбалансированный",
            Self::Custom(_) => "пользовательский",
        }
    }

    fn weights(self) -> RoutingWeights {
        match self {
            Self::MaximumQuality => RoutingWeights {
                quality: 0.60,
                cost: 0.05,
                latency: 0.05,
                reliability: 0.30,
                local_preference: 0.0,
            },
            Self::MinimumCost => RoutingWeights {
                quality: 0.15,
                cost: 0.55,
                latency: 0.10,
                reliability: 0.15,
                local_preference: 0.05,
            },
            Self::MinimumLatency => RoutingWeights {
                quality: 0.15,
                cost: 0.10,
                latency: 0.55,
                reliability: 0.15,
                local_preference: 0.05,
            },
            Self::LocalOnly => RoutingWeights {
                quality: 0.35,
                cost: 0.10,
                latency: 0.15,
                reliability: 0.30,
                local_preference: 0.10,
            },
            Self::CloudOnly => RoutingWeights {
                quality: 0.45,
                cost: 0.15,
                latency: 0.10,
                reliability: 0.30,
                local_preference: 0.0,
            },
            Self::Balanced => RoutingWeights::default(),
            Self::Custom(w) => w,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowMode {
    Fast,
    Deep,
    Swarm,
    Local,
    Review,
    #[default]
    Engineering,
}

impl WorkflowMode {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fast" => Ok(Self::Fast),
            "deep" => Ok(Self::Deep),
            "swarm" => Ok(Self::Swarm),
            "local" => Ok(Self::Local),
            "review" => Ok(Self::Review),
            "engineering" | "eng" | "standard" => Ok(Self::Engineering),
            other => bail!(
                "Неизвестный режим работы «{other}» (допустимо: fast, deep, swarm, local, review, engineering)"
            ),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Deep => "deep",
            Self::Swarm => "swarm",
            Self::Local => "local",
            Self::Review => "review",
            Self::Engineering => "engineering",
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Fast => "Быстрый (Fast)",
            Self::Deep => "Глубокий (Deep)",
            Self::Swarm => "Рой (Swarm)",
            Self::Local => "Локальный (Local)",
            Self::Review => "Ревью (Review)",
            Self::Engineering => "Инженерный (Engineering)",
        }
    }

    pub fn suggested_routing_policy(self) -> RoutingPolicy {
        match self {
            Self::Fast => RoutingPolicy::MinimumLatency,
            Self::Deep | Self::Review => RoutingPolicy::MaximumQuality,
            Self::Local => RoutingPolicy::LocalOnly,
            Self::Swarm | Self::Engineering => RoutingPolicy::Balanced,
        }
    }

    pub fn apply_to_limits(self, limits: &mut AgentLimits) {
        limits.enable_project_intel = !matches!(self, Self::Fast);
        match self {
            Self::Fast => {
                limits.max_steps = 8;
                limits.lsp_enabled = false;
                limits.sandbox_mode = SandboxMode::Auto;
            }
            Self::Deep => {
                limits.max_steps = 28;
                limits.lsp_enabled = true;
                limits.sandbox_mode = SandboxMode::Auto;
            }
            Self::Swarm => {
                limits.max_steps = 24;
                limits.lsp_enabled = true;
                limits.isolate_concurrent_writers = true;
                limits.sandbox_mode = SandboxMode::Auto;
            }
            Self::Local => {
                limits.max_steps = 14;
                limits.allow_external_docs = false;
                limits.allow_web_search = false;
                limits.lsp_enabled = true;
                limits.sandbox_mode = SandboxMode::Auto;
            }
            Self::Review => {
                limits.max_steps = 12;
                limits.lsp_enabled = true;
                limits.sandbox_mode = SandboxMode::Required;
            }
            Self::Engineering => {
                limits.max_steps = 18;
                limits.lsp_enabled = true;
                limits.isolate_concurrent_writers = true;
                limits.sandbox_mode = SandboxMode::Auto;
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskProfile {
    pub primary_language: String,
    pub complexity_score: u8,
    pub estimated_files: usize,
    pub needs_reasoning: bool,
    pub needs_tools: bool,
    pub needs_vision: bool,
    pub min_context_tokens: usize,
    pub is_trivial: bool,
    pub local_only_privacy: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct HardwareBudget {
    pub available_ram_mib: u64,
    pub available_vram_mib: u64,
}

impl Default for HardwareBudget {
    fn default() -> Self {
        Self {
            available_ram_mib: 16_384,
            available_vram_mib: 8_192,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelCandidate {
    pub provider: ProviderKind,
    pub model_id: String,
    pub is_local: bool,
    pub context_window_tokens: usize,
    pub tool_reliability_prior: f32,
    pub reasoning_strength: f32,
    pub cost_per_1k_in_usd: f32,
    pub cost_per_1k_out_usd: f32,
    pub expected_latency_ms: u32,
    pub required_ram_mib: u64,
    pub required_vram_mib: u64,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub available: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ModelOutcomeStats {
    pub runs: u32,
    pub verified_successes: u32,
    pub tool_calls_ok: u32,
    pub tool_calls_total: u32,
    pub avg_latency_ms: u32,
}

impl ModelOutcomeStats {
    pub fn success_rate(&self) -> f32 {
        if self.runs == 0 {
            0.70
        } else {
            (self.verified_successes as f32 + 1.0) / (self.runs as f32 + 2.0)
        }
    }

    pub fn observed_tool_rate(&self, prior: f32) -> f32 {
        if self.tool_calls_total == 0 {
            prior
        } else {
            let empirical = self.tool_calls_ok as f32 / self.tool_calls_total as f32;
            (prior + empirical * self.tool_calls_total.min(10) as f32)
                / (1.0 + self.tool_calls_total.min(10) as f32)
        }
    }
}

pub type OutcomeStore = BTreeMap<String, ModelOutcomeStats>;

pub fn model_outcome_key(provider: ProviderKind, model_id: &str) -> String {
    format!("{}:{}", provider.short_label(), model_id.trim())
}

pub fn load_outcome_stats(storage_dir: &Path) -> OutcomeStore {
    let p = storage_dir.join("routing-outcomes.json");
    storage::load_json(&p).unwrap_or_default()
}

pub fn record_routing_outcome(
    storage_dir: &Path,
    provider: ProviderKind,
    model_id: &str,
    verified_success: bool,
    tool_calls_ok: usize,
    tool_calls_total: usize,
    latency_ms: u64,
) -> Result<()> {
    fs::create_dir_all(storage_dir)?;
    let p = storage_dir.join("routing-outcomes.json");
    let mut store: OutcomeStore = storage::load_json(&p).unwrap_or_default();
    let key = model_outcome_key(provider, model_id);
    let entry = store.entry(key).or_default();
    entry.runs = entry.runs.saturating_add(1);
    if verified_success {
        entry.verified_successes = entry.verified_successes.saturating_add(1);
    }
    entry.tool_calls_ok = entry.tool_calls_ok.saturating_add(tool_calls_ok as u32);
    entry.tool_calls_total = entry
        .tool_calls_total
        .saturating_add(tool_calls_total as u32);
    let lat = latency_ms.min(u32::MAX as u64) as u32;
    entry.avg_latency_ms = if entry.avg_latency_ms == 0 {
        lat
    } else {
        (entry.avg_latency_ms * 3 + lat) / 4
    };
    storage::save_json(&p, &store)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateScoreSummary {
    pub provider: ProviderKind,
    pub model_id: String,
    pub score_milli: i32,
    pub passed_constraints: bool,
    pub reject_reason: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EscalationPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_providers: Vec<ProviderKind>,
    pub allow_cloud_fallback: bool,
    pub escalate_on_rate_limit: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutingPlan {
    pub primary_provider: ProviderKind,
    pub primary_model: String,
    pub fallbacks: Vec<(ProviderKind, String)>,
    pub policy_used: RoutingPolicy,
    pub explanation_ru: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub selected_provider: ProviderKind,
    pub selected_model: String,
    pub policy: RoutingPolicy,
    pub score_milli: i32,
    pub alternatives: Vec<CandidateScoreSummary>,
    pub explanation_ru: String,
}

/// Строит профиль задачи на основе текста запроса, проектного индекса и требований приватности.
pub fn analyze_task_profile(
    task: &str,
    intel: Option<&ProjectIntelligenceIndex>,
    local_only_privacy: bool,
) -> TaskProfile {
    let lower = task.to_ascii_lowercase();
    let primary_language =
        if lower.contains("rust") || lower.contains("cargo") || lower.contains(".rs") {
            "rust".into()
        } else if lower.contains("python") || lower.contains("pytest") || lower.contains(".py") {
            "python".into()
        } else if lower.contains("cmake") || lower.contains("c++") || lower.contains(".cpp") {
            "cpp".into()
        } else if lower.contains(".c") || lower.contains("gcc") || lower.contains("kernel") {
            "c".into()
        } else if lower.contains("zig") {
            "zig".into()
        } else if let Some(idx) = intel {
            match idx.build_system {
                BuildSystemKind::Cargo => "rust".into(),
                BuildSystemKind::Python => "python".into(),
                BuildSystemKind::Zig => "zig".into(),
                BuildSystemKind::Go => "go".into(),
                BuildSystemKind::CMake | BuildSystemKind::Make => "c".into(),
                BuildSystemKind::Node => "typescript".into(),
                _ => "general".into(),
            }
        } else {
            "general".into()
        };

    let multi_signal = [
        "архитект",
        "рефактор",
        "несколько",
        "модул",
        "parallel",
        "multi",
        "across",
        "migrate",
        "benchmark",
        "diagnos",
        "crash",
        "security",
        "изоляц",
        "интегр",
    ]
    .iter()
    .filter(|kw| lower.contains(**kw))
    .count();
    let trivial_signal = lower.split_whitespace().count() <= 10
        && multi_signal == 0
        && (lower.contains("readme")
            || lower.contains("typo")
            || lower.contains("опечат")
            || lower.contains("comment")
            || lower.contains("коммент")
            || lower.contains("status")
            || lower.contains("version")
            || lower.contains("привет"));

    let retrieved_hits = intel
        .map(|idx| idx.retrieve_focused_context(task, 8, 2000).hits.len())
        .unwrap_or(1);

    let estimated_files = if trivial_signal {
        1
    } else {
        (retrieved_hits + multi_signal).clamp(1, 12)
    };

    let complexity_score = if trivial_signal {
        2
    } else {
        (3 + multi_signal * 2 + usize::from(estimated_files >= 4)).clamp(2, 10) as u8
    };

    let needs_reasoning = complexity_score >= 6
        || lower.contains("архитект")
        || lower.contains("review")
        || lower.contains("debug")
        || lower.contains("причин");
    let needs_tools = !lower.trim().starts_with("что такое ");
    let needs_vision =
        lower.contains("скриншот") || lower.contains("screenshot") || lower.contains("image");
    let min_context_tokens = if estimated_files >= 5 || complexity_score >= 7 {
        16_384
    } else {
        4_096
    };

    TaskProfile {
        primary_language,
        complexity_score,
        estimated_files,
        needs_reasoning,
        needs_tools,
        needs_vision,
        min_context_tokens,
        is_trivial: trivial_signal || complexity_score <= 2,
        local_only_privacy,
    }
}

pub fn candidates_from_capabilities(caps: &[ProviderCapabilities]) -> Vec<ModelCandidate> {
    caps.iter()
        .map(|c| {
            let (reasoning, cost_in, cost_out, lat, ram, vram) = match c.provider {
                ProviderKind::LocalLlama => (0.62, 0.0, 0.0, 2200, 4096, 0),
                ProviderKind::OllamaLocal => (0.64, 0.0, 0.0, 1800, 4096, 0),
                ProviderKind::AnthropicApi => (0.94, 0.003, 0.015, 1600, 256, 0),
                ProviderKind::GeminiApi => (0.93, 0.00125, 0.005, 1100, 256, 0),
                ProviderKind::OpenAiCompat => (0.88, 0.002, 0.008, 1300, 256, 0),
                ProviderKind::CodexCli => (0.91, 0.0, 0.0, 2600, 512, 0),
                ProviderKind::ClaudeCli => (0.94, 0.0, 0.0, 2800, 512, 0),
                ProviderKind::AgyCli => (0.93, 0.0, 0.0, 2600, 512, 0),
            };
            ModelCandidate {
                provider: c.provider,
                model_id: format!("{}-default", c.provider.short_label()),
                is_local: c.is_local,
                context_window_tokens: c.context_window_tokens,
                tool_reliability_prior: if c.tool_calling { 0.82 } else { 0.1 },
                reasoning_strength: reasoning,
                cost_per_1k_in_usd: cost_in,
                cost_per_1k_out_usd: cost_out,
                expected_latency_ms: lat,
                required_ram_mib: ram,
                required_vram_mib: vram,
                supports_tools: c.tool_calling,
                supports_vision: c.vision,
                available: c.available,
            }
        })
        .collect()
}

pub fn route_model(
    profile: &TaskProfile,
    candidates: &[ModelCandidate],
    policy: RoutingPolicy,
    hw: HardwareBudget,
    outcomes: Option<&OutcomeStore>,
) -> Result<RoutingDecision> {
    let w = policy.weights();
    let enforce_local = matches!(policy, RoutingPolicy::LocalOnly) || profile.local_only_privacy;
    let enforce_cloud = matches!(policy, RoutingPolicy::CloudOnly);

    let mut summaries = Vec::with_capacity(candidates.len());
    let mut best: Option<(i32, &ModelCandidate, String)> = None;

    for cand in candidates {
        let reject_reason = if !cand.available {
            Some("провайдер недоступен".to_string())
        } else if enforce_local && !cand.is_local {
            Some("нарушает ограничение local_only / приватности".to_string())
        } else if enforce_cloud && cand.is_local {
            Some("исключён политикой cloud_only".to_string())
        } else if profile.needs_tools && !cand.supports_tools {
            Some("не поддерживает вызов инструментов".to_string())
        } else if profile.needs_vision && !cand.supports_vision {
            Some("не поддерживает зрение (vision)".to_string())
        } else if cand.context_window_tokens < profile.min_context_tokens {
            Some(format!(
                "недостаточное окно контекста ({} < {})",
                cand.context_window_tokens, profile.min_context_tokens
            ))
        } else if cand.required_ram_mib > hw.available_ram_mib {
            Some(format!(
                "не хватает RAM ({} > {} МиБ)",
                cand.required_ram_mib, hw.available_ram_mib
            ))
        } else if cand.required_vram_mib > 0 && cand.required_vram_mib > hw.available_vram_mib {
            Some(format!(
                "не хватает VRAM ({} > {} МиБ)",
                cand.required_vram_mib, hw.available_vram_mib
            ))
        } else {
            None
        };

        if let Some(reason) = reject_reason {
            summaries.push(CandidateScoreSummary {
                provider: cand.provider,
                model_id: cand.model_id.clone(),
                score_milli: -1,
                passed_constraints: false,
                reject_reason: Some(reason),
            });
            continue;
        }

        let key = model_outcome_key(cand.provider, &cand.model_id);
        let learned = outcomes.and_then(|m| m.get(&key));
        let rel = learned.map_or(cand.tool_reliability_prior, |st| {
            0.5 * st.success_rate() + 0.5 * st.observed_tool_rate(cand.tool_reliability_prior)
        });
        let lat_ms = learned
            .filter(|st| st.avg_latency_ms > 0)
            .map_or(cand.expected_latency_ms, |st| st.avg_latency_ms);

        let cost_unit = (cand.cost_per_1k_in_usd + cand.cost_per_1k_out_usd) / 0.02;
        let cost_score = (1.0 - cost_unit.clamp(0.0, 1.0)).max(0.0);
        let latency_score = (1.0 - (lat_ms as f32 / 8000.0).clamp(0.0, 1.0)).max(0.0);
        let quality_score = if profile.needs_reasoning {
            cand.reasoning_strength.clamp(0.0, 1.0)
        } else {
            (cand.reasoning_strength * 0.7 + 0.3).clamp(0.0, 1.0)
        };
        let local_bonus = if cand.is_local { 1.0 } else { 0.0 };

        let score = w.quality * quality_score
            + w.cost * cost_score
            + w.latency * latency_score
            + w.reliability * rel
            + w.local_preference * local_bonus;
        let score_milli = (score * 1000.0).round() as i32;

        let why = format!(
            "score={score_milli} (q={:.2}, cost={:.2}, lat={lat_ms}ms, rel={:.2}, local={})",
            quality_score,
            cand.cost_per_1k_in_usd + cand.cost_per_1k_out_usd,
            rel,
            cand.is_local
        );
        summaries.push(CandidateScoreSummary {
            provider: cand.provider,
            model_id: cand.model_id.clone(),
            score_milli,
            passed_constraints: true,
            reject_reason: None,
        });
        if best.as_ref().is_none_or(|(bs, _, _)| score_milli > *bs) {
            best = Some((score_milli, cand, why));
        }
    }

    let Some((score_milli, chosen, why)) = best else {
        bail!(
            "Маршрутизатор не нашёл подходящей модели под политику {} и ограничения среды",
            policy.label_ru()
        );
    };

    Ok(RoutingDecision {
        selected_provider: chosen.provider,
        selected_model: chosen.model_id.clone(),
        policy,
        score_milli,
        alternatives: summaries,
        explanation_ru: format!(
            "Выбрана {} ({}) по политике «{}» для {}-задачи (сложность {}/10): {why}",
            chosen.model_id,
            chosen.provider.short_label(),
            policy.label_ru(),
            profile.primary_language,
            profile.complexity_score,
        ),
    })
}

/// Строит полный план маршрутизации с контролируемым списком fallback-кандидатов
/// (учитывает `max_cost_usd`, `allowed_providers` и запрещает облачную эскалацию в `LocalOnly`).
pub fn plan_routing_with_fallbacks(
    profile: &TaskProfile,
    candidates: &[ModelCandidate],
    policy: RoutingPolicy,
    hw: HardwareBudget,
    outcomes: Option<&OutcomeStore>,
    esc: &EscalationPolicy,
) -> Result<RoutingPlan> {
    let enforce_local = matches!(policy, RoutingPolicy::LocalOnly) || profile.local_only_privacy;
    let filtered: Vec<ModelCandidate> = candidates
        .iter()
        .filter(|c| {
            if enforce_local && !c.is_local {
                return false;
            }
            if !esc.allowed_providers.is_empty() && !esc.allowed_providers.contains(&c.provider) {
                return false;
            }
            if let Some(max_cost) = esc.max_cost_usd {
                let est = (c.cost_per_1k_in_usd + c.cost_per_1k_out_usd) * 4.0;
                if est > max_cost {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    let primary = route_model(profile, &filtered, policy, hw, outcomes)?;
    let mut ranked: Vec<&CandidateScoreSummary> = primary
        .alternatives
        .iter()
        .filter(|a| {
            a.passed_constraints
                && !(a.provider == primary.selected_provider
                    && a.model_id == primary.selected_model)
        })
        .collect();
    ranked.sort_by(|a, b| b.score_milli.cmp(&a.score_milli));

    let fallbacks = ranked
        .into_iter()
        .filter(|a| {
            let is_local = filtered
                .iter()
                .find(|c| c.provider == a.provider && c.model_id == a.model_id)
                .is_some_and(|c| c.is_local);
            (!enforce_local && esc.allow_cloud_fallback) || is_local
        })
        .take(3)
        .map(|a| (a.provider, a.model_id.clone()))
        .collect();

    Ok(RoutingPlan {
        primary_provider: primary.selected_provider,
        primary_model: primary.selected_model,
        fallbacks,
        policy_used: policy,
        explanation_ru: primary.explanation_ru,
    })
}

/// Выбирает разрешённый fallback при сбое провайдера; не перескакивает через rate-limit без разрешения.
pub fn select_fallback_after_error(
    plan: &RoutingPlan,
    failed_provider: ProviderKind,
    error_kind: super::observability::BackendErrorKind,
    esc: &EscalationPolicy,
) -> Option<(ProviderKind, String)> {
    use super::observability::BackendErrorKind;
    if error_kind == BackendErrorKind::RateLimited && !esc.escalate_on_rate_limit {
        return None;
    }
    if error_kind == BackendErrorKind::Cancelled {
        return None;
    }
    let enforce_local = matches!(plan.policy_used, RoutingPolicy::LocalOnly);
    plan.fallbacks
        .iter()
        .find(|(prov, _)| {
            *prov != failed_provider
                && (!enforce_local
                    || matches!(prov, ProviderKind::LocalLlama | ProviderKind::OllamaLocal))
                && (esc.allow_cloud_fallback
                    || matches!(prov, ProviderKind::LocalLlama | ProviderKind::OllamaLocal))
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_candidates() -> Vec<ModelCandidate> {
        vec![
            ModelCandidate {
                provider: ProviderKind::LocalLlama,
                model_id: "granite-3b-cpu".into(),
                is_local: true,
                context_window_tokens: 16_384,
                tool_reliability_prior: 0.78,
                reasoning_strength: 0.58,
                cost_per_1k_in_usd: 0.0,
                cost_per_1k_out_usd: 0.0,
                expected_latency_ms: 900,
                required_ram_mib: 3500,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: false,
                available: true,
            },
            ModelCandidate {
                provider: ProviderKind::LocalLlama,
                model_id: "qwen4-35b-gpu".into(),
                is_local: true,
                context_window_tokens: 32_768,
                tool_reliability_prior: 0.88,
                reasoning_strength: 0.86,
                cost_per_1k_in_usd: 0.0,
                cost_per_1k_out_usd: 0.0,
                expected_latency_ms: 1500,
                required_ram_mib: 8192,
                required_vram_mib: 12_000,
                supports_tools: true,
                supports_vision: true,
                available: true,
            },
            ModelCandidate {
                provider: ProviderKind::AnthropicApi,
                model_id: "claude-sonnet".into(),
                is_local: false,
                context_window_tokens: 200_000,
                tool_reliability_prior: 0.94,
                reasoning_strength: 0.96,
                cost_per_1k_in_usd: 0.003,
                cost_per_1k_out_usd: 0.015,
                expected_latency_ms: 1800,
                required_ram_mib: 128,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: true,
                available: true,
            },
        ]
    }

    #[test]
    fn routing_policies_select_distinct_optimal_models_within_hardware_and_privacy() {
        let profile = analyze_task_profile(
            "Спроектируй архитектуру и рефакторинг нескольких модулей Rust",
            None,
            false,
        );
        let cands = sample_candidates();
        let tight_hw = HardwareBudget {
            available_ram_mib: 16_384,
            available_vram_mib: 256, // Klinker держит GPU -> qwen4-35b-gpu исключается!
        };

        let q = route_model(
            &profile,
            &cands,
            RoutingPolicy::MaximumQuality,
            tight_hw,
            None,
        )
        .unwrap();
        assert_eq!(q.selected_model, "claude-sonnet");

        let cheap =
            route_model(&profile, &cands, RoutingPolicy::MinimumCost, tight_hw, None).unwrap();
        assert_eq!(cheap.selected_model, "granite-3b-cpu");

        let fast = route_model(
            &profile,
            &cands,
            RoutingPolicy::MinimumLatency,
            tight_hw,
            None,
        )
        .unwrap();
        assert_eq!(fast.selected_model, "granite-3b-cpu");

        let privacy_profile = TaskProfile {
            local_only_privacy: true,
            ..profile.clone()
        };
        let priv_pick = route_model(
            &privacy_profile,
            &cands,
            RoutingPolicy::MaximumQuality,
            tight_hw,
            None,
        )
        .unwrap();
        assert_eq!(priv_pick.selected_model, "granite-3b-cpu");
        assert!(priv_pick.selected_provider == ProviderKind::LocalLlama);
    }

    #[test]
    fn outcome_learning_shifts_preference_away_from_failing_model() {
        let dir = tempfile::tempdir().unwrap();
        let profile = analyze_task_profile("Исправь баг в Rust функции", None, false);
        let cands = vec![
            ModelCandidate {
                provider: ProviderKind::OpenAiCompat,
                model_id: "model-alpha".into(),
                is_local: false,
                context_window_tokens: 64_000,
                tool_reliability_prior: 0.90,
                reasoning_strength: 0.85,
                cost_per_1k_in_usd: 0.002,
                cost_per_1k_out_usd: 0.004,
                expected_latency_ms: 1000,
                required_ram_mib: 128,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: false,
                available: true,
            },
            ModelCandidate {
                provider: ProviderKind::OpenAiCompat,
                model_id: "model-beta".into(),
                is_local: false,
                context_window_tokens: 64_000,
                tool_reliability_prior: 0.80,
                reasoning_strength: 0.84,
                cost_per_1k_in_usd: 0.002,
                cost_per_1k_out_usd: 0.004,
                expected_latency_ms: 1000,
                required_ram_mib: 128,
                required_vram_mib: 0,
                supports_tools: true,
                supports_vision: false,
                available: true,
            },
        ];

        let before = route_model(
            &profile,
            &cands,
            RoutingPolicy::Balanced,
            HardwareBudget::default(),
            None,
        )
        .unwrap();
        assert_eq!(before.selected_model, "model-alpha");

        for _ in 0..5 {
            record_routing_outcome(
                dir.path(),
                ProviderKind::OpenAiCompat,
                "model-alpha",
                false,
                0,
                4,
                2500,
            )
            .unwrap();
            record_routing_outcome(
                dir.path(),
                ProviderKind::OpenAiCompat,
                "model-beta",
                true,
                4,
                4,
                900,
            )
            .unwrap();
        }
        let store = load_outcome_stats(dir.path());
        let after = route_model(
            &profile,
            &cands,
            RoutingPolicy::Balanced,
            HardwareBudget::default(),
            Some(&store),
        )
        .unwrap();
        assert_eq!(after.selected_model, "model-beta");
    }

    #[test]
    fn workflow_mode_applies_distinct_execution_policies() {
        let mut fast = AgentLimits::default();
        WorkflowMode::Fast.apply_to_limits(&mut fast);
        assert_eq!(fast.max_steps, 8);
        assert!(!fast.lsp_enabled);
        assert!(!fast.enable_project_intel);

        let mut rev = AgentLimits::default();
        WorkflowMode::Review.apply_to_limits(&mut rev);
        assert_eq!(rev.sandbox_mode, SandboxMode::Required);
        assert!(rev.lsp_enabled);
        assert!(rev.enable_project_intel);
    }

    #[test]
    fn routing_escalation_respects_local_privacy_cost_and_rate_limit_rules() {
        let profile = analyze_task_profile("Почини баг в Cargo", None, true);
        let cands = sample_candidates();
        let hw = HardwareBudget::default();
        let esc = EscalationPolicy {
            max_cost_usd: Some(0.01),
            allowed_providers: vec![],
            allow_cloud_fallback: true,
            escalate_on_rate_limit: false,
        };
        let plan =
            plan_routing_with_fallbacks(&profile, &cands, RoutingPolicy::Balanced, hw, None, &esc)
                .unwrap();
        assert_eq!(plan.primary_provider, ProviderKind::LocalLlama);
        assert!(
            plan.fallbacks
                .iter()
                .all(|(p, _)| matches!(p, ProviderKind::LocalLlama | ProviderKind::OllamaLocal)),
            "Local-only must never enqueue cloud fallback: {:?}",
            plan.fallbacks
        );
        assert!(
            select_fallback_after_error(
                &plan,
                ProviderKind::LocalLlama,
                crate::agent::observability::BackendErrorKind::RateLimited,
                &esc,
            )
            .is_none()
        );
    }
}
