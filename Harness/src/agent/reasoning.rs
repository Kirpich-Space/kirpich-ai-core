//! Модель-специфичный нативный `Reasoning Effort` без искусственных маппингов,
//! универсальных фейковых уровней и режимов `Adaptive`.
//!
//! Источники правды:
//! 1. Метаданные установленного провайдера/каталога (`~/.codex/models_cache.json`, `agy models`, `supported_parameters`);
//! 2. Верифицированные спецификации провайдеров (`Anthropic`, `OpenAI`, `xAI`, `Ollama gpt-oss`).
//! Для моделей без настраиваемого reasoning effort возвращается `Unsupported` (`supported_levels` пуст),
//! а селектор в UI скрывается.

use super::cloud_providers::cached_cloud_models;
use super::providers::{ProviderKind, cached_agy_models};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

const NATIVE_EFFORT_ORDER: &[&str] = &[
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortCapabilitySource {
    ProviderMetadata,
    VerifiedProviderSpec,
    #[default]
    Unsupported,
}

impl EffortCapabilitySource {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::ProviderMetadata => "метаданные провайдера",
            Self::VerifiedProviderSpec => "спецификация провайдера",
            Self::Unsupported => "не поддерживается моделью",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEffortCapabilities {
    #[serde(default)]
    pub supported_levels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_parameter: Option<String>,
    #[serde(default)]
    pub source: EffortCapabilitySource,
}

impl ModelEffortCapabilities {
    pub fn unsupported() -> Self {
        Self::default()
    }

    pub fn is_configurable(&self) -> bool {
        !self.supported_levels.is_empty()
    }

    /// Строгая валидация без искусственного маппинга: возвращает каноническое нативное имя уровня,
    /// только если оно реально входит в `supported_levels`.
    pub fn validate(&self, raw: &str) -> Option<String> {
        let needle = raw.trim();
        if needle.is_empty() {
            return None;
        }
        self.supported_levels
            .iter()
            .find(|lvl| lvl.eq_ignore_ascii_case(needle))
            .cloned()
    }

    /// Эффективный уровень: либо валидированный выбранный, либо нативный default модели.
    pub fn resolve_effective(&self, selected: Option<&str>) -> Option<String> {
        if !self.is_configurable() {
            return None;
        }
        if let Some(sel) = selected
            && let Some(valid) = self.validate(sel)
        {
            return Some(valid);
        }
        self.default_level
            .as_deref()
            .and_then(|d| self.validate(d))
            .or_else(|| self.supported_levels.first().cloned())
    }

    /// Циклическое переключение строго по `supported_levels` текущей модели.
    pub fn cycle(&self, current: Option<&str>, delta: isize) -> Option<String> {
        let len = self.supported_levels.len();
        if len == 0 {
            return None;
        }
        let active = self.resolve_effective(current);
        let idx = active
            .as_deref()
            .and_then(|a| {
                self.supported_levels
                    .iter()
                    .position(|lvl| lvl.eq_ignore_ascii_case(a))
            })
            .unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(len as isize) as usize;
        self.supported_levels.get(next).cloned()
    }
}

/// Потокобезопасный живой контроллер `Reasoning Effort` для изменения уровня прямо во время выполнения:
/// последующие запросы к модели сразу подхватывают новое значение без потери состояния сессии.
#[derive(Clone, Debug)]
pub struct LiveEffortControl {
    value: Arc<Mutex<Option<String>>>,
    changes: Arc<AtomicUsize>,
}

impl Default for LiveEffortControl {
    fn default() -> Self {
        Self::new(None)
    }
}

impl LiveEffortControl {
    pub fn new(initial: Option<String>) -> Self {
        let normalized = initial
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Self {
            value: Arc::new(Mutex::new(normalized)),
            changes: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn get(&self) -> Option<String> {
        self.value.lock().ok().and_then(|g| g.clone())
    }

    pub fn set(&self, level: Option<String>) {
        let clean = level
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Ok(mut g) = self.value.lock()
            && *g != clean
        {
            *g = clean;
            self.changes.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn change_count(&self) -> usize {
        self.changes.load(Ordering::Relaxed)
    }
}

static CODEX_EFFORT_CACHE: OnceLock<Mutex<HashMap<String, ModelEffortCapabilities>>> =
    OnceLock::new();

fn codex_effort_cache() -> &'static Mutex<HashMap<String, ModelEffortCapabilities>> {
    CODEX_EFFORT_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn seed_codex_effort_metadata(entries: HashMap<String, ModelEffortCapabilities>) {
    if let Ok(mut guard) = codex_effort_cache().lock() {
        for (k, v) in entries {
            guard.insert(k, v);
        }
    }
}

/// Разбирает `models_cache.json` / вывод каталога Codex и извлекает точные
/// `supported_reasoning_levels` и `default_reasoning_level` для каждого `slug`.
pub fn parse_codex_reasoning_metadata(raw: &str) -> HashMap<String, ModelEffortCapabilities> {
    let mut out = HashMap::new();
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return out;
    };
    let Some(models) = val.get("models").and_then(Value::as_array) else {
        return out;
    };
    for m in models {
        let slug = m
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if slug.is_empty() {
            continue;
        }
        let mut levels: Vec<String> = Vec::new();
        if let Some(arr) = m
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
        {
            for item in arr {
                let maybe = item
                    .as_str()
                    .or_else(|| item.get("effort").and_then(Value::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(lvl) = maybe
                    && !levels.iter().any(|x| x.eq_ignore_ascii_case(lvl))
                {
                    levels.push(lvl.to_string());
                }
            }
        }
        let default_level = m
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && levels.iter().any(|x| x.eq_ignore_ascii_case(s)))
            .map(ToString::to_string)
            .or_else(|| levels.first().cloned());

        let caps = if levels.is_empty() {
            ModelEffortCapabilities::unsupported()
        } else {
            ModelEffortCapabilities {
                supported_levels: levels,
                default_level,
                wire_parameter: Some("model_reasoning_effort".into()),
                source: EffortCapabilitySource::ProviderMetadata,
            }
        };
        out.insert(slug.to_string(), caps);
    }
    out
}

pub fn ingest_codex_models_json_metadata(raw: &str) {
    let parsed = parse_codex_reasoning_metadata(raw);
    if !parsed.is_empty() {
        seed_codex_effort_metadata(parsed);
    }
}

fn ensure_codex_effort_cache_loaded() {
    let already = codex_effort_cache()
        .lock()
        .map(|g| !g.is_empty())
        .unwrap_or(false);
    if already {
        return;
    }
    let cache_path = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
        .map(|d| d.join("models_cache.json"));
    if let Some(path) = cache_path
        && path.is_file()
        && let Ok(raw) = std::fs::read_to_string(path)
    {
        ingest_codex_models_json_metadata(&raw);
    }
}

fn split_agy_effort_suffix<'a>(id: &'a str) -> (&'a str, Option<&'a str>) {
    for &lvl in NATIVE_EFFORT_ORDER.iter().rev() {
        if let Some(base) = id
            .strip_suffix(&format!("-{lvl}"))
            .or_else(|| id.strip_suffix(&format!("_{lvl}")))
        {
            return (base, Some(lvl));
        }
    }
    (id, None)
}

fn resolve_agy_effort_capabilities(model_id: &str) -> ModelEffortCapabilities {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return ModelEffortCapabilities::unsupported();
    }
    let (base_id, _) = split_agy_effort_suffix(trimmed);
    let catalog = cached_agy_models();
    let mut found: Vec<String> = Vec::new();

    for (raw_id, _) in &catalog {
        let (entry_base, maybe_lvl) = split_agy_effort_suffix(raw_id.trim());
        if entry_base.eq_ignore_ascii_case(base_id)
            && let Some(lvl) = maybe_lvl
            && !found.iter().any(|x| x.eq_ignore_ascii_case(lvl))
        {
            found.push(lvl.to_string());
        }
    }
    if found.is_empty() {
        return ModelEffortCapabilities::unsupported();
    }
    found.sort_by_key(|lvl| {
        NATIVE_EFFORT_ORDER
            .iter()
            .position(|x| x.eq_ignore_ascii_case(lvl))
            .unwrap_or(usize::MAX)
    });
    let default_level = found
        .iter()
        .find(|x| x.eq_ignore_ascii_case("medium"))
        .or_else(|| found.iter().find(|x| x.eq_ignore_ascii_case("high")))
        .or_else(|| found.first())
        .cloned();
    ModelEffortCapabilities {
        supported_levels: found,
        default_level,
        wire_parameter: Some("model_suffix".into()),
        source: EffortCapabilitySource::ProviderMetadata,
    }
}

fn resolve_anthropic_effort_capabilities(
    model_id: &str,
    wire_param: &'static str,
) -> ModelEffortCapabilities {
    let m = model_id.trim().to_ascii_lowercase();
    let base = m.strip_prefix("anthropic/").unwrap_or(&m);
    if base.is_empty() || base == "claude-auto" || base == "default" {
        return ModelEffortCapabilities::unsupported();
    }
    // Модели Anthropic без настраиваемого output_config.effort.
    if base.starts_with("claude-3")
        || base.starts_with("claude-haiku")
        || base.starts_with("claude-2")
        || base.starts_with("claude-instant")
    {
        return ModelEffortCapabilities::unsupported();
    }
    if base.starts_with("claude-opus-4-6")
        || base.starts_with("claude-opus-4.6")
        || base.starts_with("claude-opus-5")
    {
        return ModelEffortCapabilities {
            supported_levels: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
            default_level: Some("high".into()),
            wire_parameter: Some(wire_param.into()),
            source: EffortCapabilitySource::VerifiedProviderSpec,
        };
    }
    if base.starts_with("claude-opus-4-5")
        || base.starts_with("claude-opus-4.5")
        || base.starts_with("claude-sonnet-4-5")
        || base.starts_with("claude-sonnet-4.5")
        || base.starts_with("claude-sonnet-4-6")
        || base.starts_with("claude-sonnet-4.6")
        || base.starts_with("claude-sonnet-5")
    {
        return ModelEffortCapabilities {
            supported_levels: vec!["low".into(), "medium".into(), "high".into()],
            default_level: Some("high".into()),
            wire_parameter: Some(wire_param.into()),
            source: EffortCapabilitySource::VerifiedProviderSpec,
        };
    }
    ModelEffortCapabilities::unsupported()
}

fn resolve_openai_compat_effort_capabilities(model_id: &str) -> ModelEffortCapabilities {
    let raw = model_id.trim();
    if raw.is_empty() {
        return ModelEffortCapabilities::unsupported();
    }
    let lower = raw.to_ascii_lowercase();
    let short = lower.rsplit('/').next().unwrap_or(&lower);

    // 1. Живые метаданные `/v1/models` (`supported_parameters`), если присутствуют.
    let cloud = cached_cloud_models();
    if let Some(entry) = cloud.iter().find(|e| e.model_id.eq_ignore_ascii_case(raw))
        && !entry.supported_parameters.is_empty()
    {
        let supports_eff = entry
            .supported_parameters
            .iter()
            .any(|p| p == "reasoning_effort" || p == "reasoning");
        if !supports_eff {
            return ModelEffortCapabilities::unsupported();
        }
    }

    // 2. Семейство Claude через OpenRouter / proxy не использует OpenAI reasoning_effort напрямую.
    if short.starts_with("claude-") {
        return ModelEffortCapabilities::unsupported();
    }

    // 3. Модели OpenAI Codex / GPT-5.6 / GPT-6.* при наличии в метаданных Codex.
    ensure_codex_effort_cache_loaded();
    if let Ok(guard) = codex_effort_cache().lock()
        && let Some(caps) = guard.get(raw).or_else(|| {
            guard
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(short))
                .map(|(_, v)| v)
        })
    {
        if !caps.is_configurable() {
            return ModelEffortCapabilities::unsupported();
        }
        return ModelEffortCapabilities {
            supported_levels: caps.supported_levels.clone(),
            default_level: caps.default_level.clone(),
            wire_parameter: Some("reasoning_effort".into()),
            source: EffortCapabilitySource::ProviderMetadata,
        };
    }

    // 4. Верифицированные спецификации API.
    if matches!(
        short,
        "o1" | "o1-pro" | "o3" | "o3-mini" | "o3-pro" | "o4-mini"
    ) || short.starts_with("o3-")
        || short.starts_with("o4-mini")
    {
        return ModelEffortCapabilities {
            supported_levels: vec!["low".into(), "medium".into(), "high".into()],
            default_level: Some("medium".into()),
            wire_parameter: Some("reasoning_effort".into()),
            source: EffortCapabilitySource::VerifiedProviderSpec,
        };
    }
    if short == "gpt-5"
        || short == "gpt-5-mini"
        || short == "gpt-5-nano"
        || short.starts_with("gpt-5-")
        || short == "gpt-5.1"
        || short.starts_with("gpt-5.1-")
    {
        return ModelEffortCapabilities {
            supported_levels: vec![
                "minimal".into(),
                "low".into(),
                "medium".into(),
                "high".into(),
            ],
            default_level: Some("medium".into()),
            wire_parameter: Some("reasoning_effort".into()),
            source: EffortCapabilitySource::VerifiedProviderSpec,
        };
    }
    if short.starts_with("gpt-5.2")
        || short.starts_with("gpt-5.3")
        || short.starts_with("gpt-5.4")
        || short.starts_with("gpt-6")
    {
        return ModelEffortCapabilities {
            supported_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_level: Some("medium".into()),
            wire_parameter: Some("reasoning_effort".into()),
            source: EffortCapabilitySource::VerifiedProviderSpec,
        };
    }
    if short.starts_with("grok-3-mini") {
        return ModelEffortCapabilities {
            supported_levels: vec!["low".into(), "high".into()],
            default_level: Some("low".into()),
            wire_parameter: Some("reasoning_effort".into()),
            source: EffortCapabilitySource::VerifiedProviderSpec,
        };
    }

    ModelEffortCapabilities::unsupported()
}

/// Определяет точные нативные уровни `Reasoning Effort`, поддерживаемые конкретной моделью провайдера.
/// Если модель не поддерживает настройку `effort`, возвращает `ModelEffortCapabilities::unsupported()`.
pub fn resolve_model_effort_capabilities(
    provider: ProviderKind,
    model_id: &str,
) -> ModelEffortCapabilities {
    let trimmed = model_id.trim();
    match provider {
        ProviderKind::CodexCli => {
            ensure_codex_effort_cache_loaded();
            if let Ok(guard) = codex_effort_cache().lock()
                && let Some(caps) = guard.get(trimmed).or_else(|| {
                    guard
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(trimmed))
                        .map(|(_, v)| v)
                })
            {
                return caps.clone();
            }
            ModelEffortCapabilities::unsupported()
        }
        ProviderKind::AgyCli => resolve_agy_effort_capabilities(trimmed),
        ProviderKind::ClaudeCli => resolve_anthropic_effort_capabilities(trimmed, "cli:--effort"),
        ProviderKind::AnthropicApi => {
            resolve_anthropic_effort_capabilities(trimmed, "output_config.effort")
        }
        ProviderKind::GeminiApi => {
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("gemini-3") || lower.contains("gemini-4") {
                ModelEffortCapabilities {
                    supported_levels: vec!["low".into(), "medium".into(), "high".into()],
                    default_level: Some("medium".into()),
                    wire_parameter: Some("generationConfig.thinkingConfig.thinkingLevel".into()),
                    source: EffortCapabilitySource::VerifiedProviderSpec,
                }
            } else {
                ModelEffortCapabilities::unsupported()
            }
        }
        ProviderKind::OpenAiCompat => resolve_openai_compat_effort_capabilities(trimmed),
        ProviderKind::OllamaLocal => {
            let lower = trimmed.to_ascii_lowercase();
            if lower.starts_with("gpt-oss") {
                ModelEffortCapabilities {
                    supported_levels: vec!["low".into(), "medium".into(), "high".into()],
                    default_level: Some("medium".into()),
                    wire_parameter: Some("think".into()),
                    source: EffortCapabilitySource::VerifiedProviderSpec,
                }
            } else {
                ModelEffortCapabilities::unsupported()
            }
        }
        ProviderKind::LocalLlama => ModelEffortCapabilities::unsupported(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::providers::seed_agy_models_cache;
    use super::*;

    #[test]
    fn codex_metadata_preserves_exact_levels_and_rejects_unsupported() {
        let json = r#"{
          "models": [
            {
              "slug": "gpt-6.3-astra-test",
              "default_reasoning_level": "low",
              "supported_reasoning_levels": [
                {"effort": "low"},
                {"effort": "medium"},
                {"effort": "high"},
                {"effort": "xhigh"},
                {"effort": "max"},
                {"effort": "ultra"},
                {"effort": "persistent"}
              ]
            },
            {
              "slug": "gpt-reserve-test",
              "default_reasoning_level": "medium",
              "supported_reasoning_levels": ["low", "medium", "high", "xhigh", "max"]
            },
            {
              "slug": "codex-plain-test",
              "supported_reasoning_levels": []
            }
          ]
        }"#;
        ingest_codex_models_json_metadata(json);

        let astra = resolve_model_effort_capabilities(ProviderKind::CodexCli, "gpt-6.3-astra-test");
        assert!(astra.is_configurable());
        assert_eq!(astra.source, EffortCapabilitySource::ProviderMetadata);
        assert_eq!(
            astra.supported_levels,
            vec![
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        assert_eq!(astra.default_level.as_deref(), Some("low"));
        assert_eq!(astra.validate("persistent").as_deref(), Some("persistent"));
        assert_eq!(astra.validate("adaptive"), None);

        let reserve = resolve_model_effort_capabilities(ProviderKind::CodexCli, "gpt-reserve-test");
        assert_eq!(reserve.validate("ultra"), None);
        assert_eq!(reserve.validate("max").as_deref(), Some("max"));

        let plain = resolve_model_effort_capabilities(ProviderKind::CodexCli, "codex-plain-test");
        assert!(!plain.is_configurable());
        assert!(plain.supported_levels.is_empty());
    }

    #[test]
    fn agy_anthropic_openai_and_local_follow_native_specs_without_mapping() {
        seed_agy_models_cache(vec![
            (
                "gemini-spec-neon-high".into(),
                "Gemini Spec Neon (High)".into(),
            ),
            (
                "gemini-spec-neon-xhigh".into(),
                "Gemini Spec Neon (XHigh)".into(),
            ),
            (
                "gemini-spec-neon-medium".into(),
                "Gemini Spec Neon (Medium)".into(),
            ),
            (
                "gemini-spec-neon-low".into(),
                "Gemini Spec Neon (Low)".into(),
            ),
            (
                "gemini-spec-carbon-low".into(),
                "Gemini Spec Carbon (Low)".into(),
            ),
            (
                "gemini-spec-carbon-medium".into(),
                "Gemini Spec Carbon (Medium)".into(),
            ),
            (
                "gemini-spec-carbon-high".into(),
                "Gemini Spec Carbon (High)".into(),
            ),
            (
                "gemini-spec-orchestrator".into(),
                "Spec Orchestrator (Carbon)".into(),
            ),
        ]);

        let neon = resolve_model_effort_capabilities(ProviderKind::AgyCli, "gemini-spec-neon");
        assert_eq!(
            neon.supported_levels,
            vec!["low", "medium", "high", "xhigh"]
        );
        assert_eq!(neon.validate("max"), None);

        let carbon = resolve_model_effort_capabilities(ProviderKind::AgyCli, "gemini-spec-carbon");
        assert_eq!(carbon.supported_levels, vec!["low", "medium", "high"]);
        assert_eq!(carbon.validate("xhigh"), None);

        let orch =
            resolve_model_effort_capabilities(ProviderKind::AgyCli, "gemini-spec-orchestrator");
        assert!(!orch.is_configurable());

        let opus = resolve_model_effort_capabilities(ProviderKind::AnthropicApi, "claude-opus-4-6");
        assert_eq!(opus.supported_levels, vec!["low", "medium", "high", "max"]);
        assert_eq!(opus.validate("xhigh"), None);

        let sonnet =
            resolve_model_effort_capabilities(ProviderKind::AnthropicApi, "claude-sonnet-4-6");
        assert_eq!(sonnet.supported_levels, vec!["low", "medium", "high"]);
        assert_eq!(sonnet.validate("max"), None);

        let haiku =
            resolve_model_effort_capabilities(ProviderKind::AnthropicApi, "claude-3-5-haiku");
        assert!(!haiku.is_configurable());

        let o3 = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, "o3");
        assert_eq!(o3.supported_levels, vec!["low", "medium", "high"]);
        assert_eq!(o3.validate("xhigh"), None);

        let gpt5 = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, "gpt-5");
        assert_eq!(
            gpt5.supported_levels,
            vec!["minimal", "low", "medium", "high"]
        );

        let grok3m = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, "grok-3-mini");
        assert_eq!(grok3m.supported_levels, vec!["low", "high"]);
        assert_eq!(grok3m.validate("medium"), None);

        let gpt4o = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, "gpt-4o");
        assert!(!gpt4o.is_configurable());

        let local = resolve_model_effort_capabilities(ProviderKind::LocalLlama, "granite-4.2-3b");
        assert!(!local.is_configurable());

        let oss = resolve_model_effort_capabilities(ProviderKind::OllamaLocal, "gpt-oss:20b");
        assert_eq!(oss.supported_levels, vec!["low", "medium", "high"]);
    }

    #[test]
    fn live_effort_control_tracks_mid_run_changes() {
        let ctl = LiveEffortControl::new(Some("low".into()));
        assert_eq!(ctl.get().as_deref(), Some("low"));
        assert_eq!(ctl.change_count(), 0);
        ctl.set(Some("low".into()));
        assert_eq!(ctl.change_count(), 0);
        ctl.set(Some("high".into()));
        assert_eq!(ctl.get().as_deref(), Some("high"));
        assert_eq!(ctl.change_count(), 1);
    }
}
