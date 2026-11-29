//! Реестр облачных провайдеров моделей и приватного `.env` в стиле Hermes Agent.
//!
//! Секреты (API-ключи) хранятся строго отдельно от `state.json` и Git:
//! либо в переменных окружения процесса, либо в приватном файле `<data_dir>/.env` (`chmod 0600`).
//! Все облачные модели работают напрямую внутри нативного агентного харнеса KAIC
//! (`OpenAiCompatBackend` / `AnthropicApiBackend`) без сторонних CLI-оболочек.

use super::ProviderKind;
use crate::kaic::Secret;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Описание облачного провайдера моделей (аналог каталога провайдеров Hermes Agent).
#[derive(Clone, Copy, Debug)]
pub struct CloudProviderPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub provider_kind: ProviderKind,
    pub base_url: &'static str,
    pub env_var: &'static str,
    pub alt_env_var: Option<&'static str>,
    pub description_ru: &'static str,
}

pub const CLOUD_PROVIDERS: &[CloudProviderPreset] = &[
    CloudProviderPreset {
        id: "openrouter",
        label: "OpenRouter",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://openrouter.ai/api/v1",
        env_var: "OPENROUTER_API_KEY",
        alt_env_var: None,
        description_ru: "Единый шлюз к Claude, Gemini, GPT, DeepSeek, Qwen, Kimi, Grok и :free моделям",
    },
    CloudProviderPreset {
        id: "openai",
        label: "OpenAI",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.openai.com/v1",
        env_var: "OPENAI_API_KEY",
        alt_env_var: None,
        description_ru: "Прямой API OpenAI (GPT / o-серия)",
    },
    CloudProviderPreset {
        id: "anthropic",
        label: "Anthropic",
        provider_kind: ProviderKind::AnthropicApi,
        base_url: "https://api.anthropic.com",
        env_var: "ANTHROPIC_API_KEY",
        alt_env_var: None,
        description_ru: "Нативный Anthropic Messages API (Claude)",
    },
    CloudProviderPreset {
        id: "gemini",
        label: "Google Gemini",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        env_var: "GEMINI_API_KEY",
        alt_env_var: Some("GOOGLE_API_KEY"),
        description_ru: "Прямой OpenAI-совместимый API Google AI Studio (Gemini)",
    },
    CloudProviderPreset {
        id: "deepseek",
        label: "DeepSeek",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.deepseek.com/v1",
        env_var: "DEEPSEEK_API_KEY",
        alt_env_var: None,
        description_ru: "Прямой API DeepSeek (Chat / Reasoner)",
    },
    CloudProviderPreset {
        id: "xai",
        label: "xAI Grok",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.x.ai/v1",
        env_var: "XAI_API_KEY",
        alt_env_var: None,
        description_ru: "Прямой API xAI (Grok)",
    },
    CloudProviderPreset {
        id: "groq",
        label: "Groq",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.groq.com/openai/v1",
        env_var: "GROQ_API_KEY",
        alt_env_var: None,
        description_ru: "Сверхбыстрый инференс Groq LPU (Llama, Qwen, DeepSeek, GPT-OSS)",
    },
    CloudProviderPreset {
        id: "mistral",
        label: "Mistral",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.mistral.ai/v1",
        env_var: "MISTRAL_API_KEY",
        alt_env_var: None,
        description_ru: "Прямой API Mistral (Mistral Large, Codestral, Devstral)",
    },
    CloudProviderPreset {
        id: "qwen",
        label: "Qwen / DashScope",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        env_var: "DASHSCOPE_API_KEY",
        alt_env_var: Some("QWEN_API_KEY"),
        description_ru: "Официальный API Alibaba DashScope (Qwen3 / Qwen-Coder)",
    },
    CloudProviderPreset {
        id: "moonshot",
        label: "Kimi / Moonshot",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.moonshot.ai/v1",
        env_var: "MOONSHOT_API_KEY",
        alt_env_var: Some("KIMI_API_KEY"),
        description_ru: "Официальный API Moonshot AI (Kimi K2)",
    },
    CloudProviderPreset {
        id: "zhipu",
        label: "Zhipu GLM",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://open.bigmodel.cn/api/paas/v4",
        env_var: "ZHIPU_API_KEY",
        alt_env_var: Some("GLM_API_KEY"),
        description_ru: "Официальный API Zhipu AI (GLM)",
    },
    CloudProviderPreset {
        id: "together",
        label: "Together AI",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.together.xyz/v1",
        env_var: "TOGETHER_API_KEY",
        alt_env_var: None,
        description_ru: "Облачный хостинг открытых моделей Together AI",
    },
    CloudProviderPreset {
        id: "fireworks",
        label: "Fireworks AI",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.fireworks.ai/inference/v1",
        env_var: "FIREWORKS_API_KEY",
        alt_env_var: None,
        description_ru: "Быстрый инференс открытых моделей Fireworks AI",
    },
    CloudProviderPreset {
        id: "cerebras",
        label: "Cerebras",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://api.cerebras.ai/v1",
        env_var: "CEREBRAS_API_KEY",
        alt_env_var: None,
        description_ru: "Сверхбыстрый инференс Cerebras Wafer-Scale",
    },
];

/// Стратегия маршрутизации провайдеров OpenRouter (аналог `provider_routing.sort` в Hermes Agent).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpenRouterSort {
    #[default]
    Auto,
    Price,
    Throughput,
    Latency,
}

impl OpenRouterSort {
    pub fn api_value(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Price => Some("price"),
            Self::Throughput => Some("throughput"),
            Self::Latency => Some("latency"),
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "auto" | "default" | "off" => Some(Self::Auto),
            "price" | "cheap" | "цена" => Some(Self::Price),
            "throughput" | "speed" | "fast" | "скорость" => Some(Self::Throughput),
            "latency" | "ttft" | "задержка" => Some(Self::Latency),
            _ => None,
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Auto => "Авто",
            Self::Price => "Минимальная цена (price)",
            Self::Throughput => "Макс. скорость (throughput)",
            Self::Latency => "Мин. задержка (latency)",
        }
    }
}

/// Живая модель, полученная через `GET /models` от настроенного облачного провайдера.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudModelEntry {
    pub preset_id: String,
    pub provider_label: String,
    pub provider_kind: ProviderKind,
    pub endpoint: String,
    pub model_id: String,
    pub display_name: String,
    pub context_length: Option<u32>,
    pub is_free: bool,
}

pub fn find_cloud_provider(query: &str) -> Option<&'static CloudProviderPreset> {
    let q = query.trim().to_lowercase();
    CLOUD_PROVIDERS.iter().find(|p| {
        p.id == q
            || p.label.to_lowercase() == q
            || p.env_var.to_lowercase() == q
            || p.alt_env_var.is_some_and(|a| a.to_lowercase() == q)
            || (q == "or" && p.id == "openrouter")
            || (q == "google" && p.id == "gemini")
            || (q == "grok" && p.id == "xai")
            || (q == "kimi" && p.id == "moonshot")
            || (q == "dashscope" && p.id == "qwen")
            || (q == "glm" && p.id == "zhipu")
            || (q == "claude" && p.id == "anthropic")
    })
}

fn endpoint_origin(endpoint: &str) -> Option<url::Origin> {
    let url = url::Url::parse(endpoint.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    Some(url.origin())
}

pub fn preset_for_endpoint(endpoint: &str) -> Option<&'static CloudProviderPreset> {
    let origin = endpoint_origin(endpoint)?;
    CLOUD_PROVIDERS
        .iter()
        .find(|preset| endpoint_origin(preset.base_url).as_ref() == Some(&origin))
}

pub fn is_openrouter_url(url: &str) -> bool {
    preset_for_endpoint(url).is_some_and(|preset| preset.id == "openrouter")
}

pub fn dotenv_path(data_dir: &Path) -> PathBuf {
    data_dir.join(".env")
}

/// Читает приватный `<data_dir>/.env` (формат `KEY=VALUE`, комментарии `#`).
pub fn read_dotenv(data_dir: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(dotenv_path(data_dir)) else {
        return map;
    };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let val = v
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_string();
        if !val.is_empty() {
            map.insert(key.to_string(), val);
        }
    }
    map
}

fn write_dotenv_map(data_dir: &Path, map: &BTreeMap<String, String>) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("Не удалось создать каталог {}", data_dir.display()))?;
    let path = dotenv_path(data_dir);
    let tmp = data_dir.join(".env.tmp");
    let mut content = String::from(
        "# Приватные API-ключи KAIC (chmod 0600, не коммитится в Git и не хранится в state.json)\n",
    );
    for (k, v) in map {
        let safe_val = v.replace(['\r', '\n'], "");
        content.push_str(&format!("{k}={safe_val}\n"));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("Не удалось открыть {}", tmp.display()))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path).with_context(|| format!("Не удалось сохранить {}", path.display()))?;
    Ok(())
}

/// Сохраняет или обновляет API-ключ в приватном `<data_dir>/.env` (`0600`).
pub fn set_dotenv_key(data_dir: &Path, key_name: &str, value: &str) -> Result<()> {
    let key = key_name.trim();
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("Некорректное имя переменной ключа: «{key}»");
    }
    let val = value.trim();
    if val.is_empty() {
        bail!("Значение ключа не может быть пустым");
    }
    let mut map = read_dotenv(data_dir);
    map.insert(key.to_string(), val.to_string());
    write_dotenv_map(data_dir, &map)
}

/// Удаляет API-ключ из приватного `<data_dir>/.env`.
pub fn remove_dotenv_key(data_dir: &Path, key_name: &str) -> Result<bool> {
    let mut map = read_dotenv(data_dir);
    let existed = map.remove(key_name.trim()).is_some();
    if existed {
        write_dotenv_map(data_dir, &map)?;
    }
    Ok(existed)
}

fn lookup_env_or_dotenv(name: &str, dotenv: &BTreeMap<String, String>) -> Option<String> {
    if let Ok(v) = std::env::var(name)
        && !v.trim().is_empty()
    {
        return Some(v.trim().to_string());
    }
    dotenv
        .get(name)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Возвращает ключ для конкретного пресета (сначала из env процесса, затем из `<data_dir>/.env`).
pub fn resolve_preset_api_key(
    preset: &CloudProviderPreset,
    data_dir: Option<&Path>,
) -> Option<Secret> {
    let dotenv = data_dir.map(read_dotenv).unwrap_or_default();
    lookup_env_or_dotenv(preset.env_var, &dotenv)
        .or_else(|| {
            preset
                .alt_env_var
                .and_then(|alt| lookup_env_or_dotenv(alt, &dotenv))
        })
        .map(Secret::new)
}

/// Автоматически подбирает API-ключ для заданного `provider` и `endpoint` (OpenRouter, DeepSeek, Gemini, Groq, Anthropic и т.д.).
pub fn resolve_api_key_for_endpoint(
    provider: ProviderKind,
    endpoint: &str,
    data_dir: Option<&Path>,
) -> Option<Secret> {
    let (scoped_endpoint, scoped_key, legacy_preset) = match provider {
        ProviderKind::OpenAiCompat => ("KAIC_OPENAI_API_ENDPOINT", "KAIC_OPENAI_API_KEY", "openai"),
        ProviderKind::AnthropicApi => (
            "KAIC_ANTHROPIC_API_ENDPOINT",
            "KAIC_ANTHROPIC_API_KEY",
            "anthropic",
        ),
        _ => return None,
    };
    let endpoint = if endpoint.trim().is_empty() && provider == ProviderKind::AnthropicApi {
        "https://api.anthropic.com"
    } else {
        endpoint
    };
    let origin = endpoint_origin(endpoint)?;
    let dotenv = data_dir.map(read_dotenv).unwrap_or_default();
    let preset = preset_for_endpoint(endpoint).filter(|p| p.provider_kind == provider);
    let scoped_origin = lookup_env_or_dotenv(scoped_endpoint, &dotenv);
    let use_scoped_key = match scoped_origin {
        Some(configured) => endpoint_origin(&configured).as_ref() == Some(&origin),
        None => preset.is_some_and(|p| p.id == legacy_preset),
    };
    if use_scoped_key && let Some(value) = lookup_env_or_dotenv(scoped_key, &dotenv) {
        return Some(Secret::new(value));
    }
    let preset = preset?;
    lookup_env_or_dotenv(preset.env_var, &dotenv)
        .or_else(|| {
            preset
                .alt_env_var
                .and_then(|alt| lookup_env_or_dotenv(alt, &dotenv))
        })
        .map(Secret::new)
}

/// Загружает список моделей конкретного облачного провайдера через `GET /models`.
pub async fn fetch_cloud_provider_models(
    preset: &CloudProviderPreset,
    api_key: &Secret,
) -> Vec<CloudModelEntry> {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(4))
        .timeout(Duration::from_secs(8))
        .build()
    else {
        return Vec::new();
    };

    let base = preset.base_url.trim_end_matches('/');
    let url = if preset.provider_kind == ProviderKind::AnthropicApi {
        format!("{base}/v1/models")
    } else if base.ends_with("/v1") || base.ends_with("/v4") || base.ends_with("/openai") {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };

    let mut req = client.get(&url);
    if preset.provider_kind == ProviderKind::AnthropicApi {
        req = req
            .header("x-api-key", api_key.expose())
            .header("anthropic-version", "2023-06-01");
    } else {
        req = req.bearer_auth(api_key.expose());
    }
    if preset.id == "openrouter" {
        req = req
            .header("HTTP-Referer", "https://kaic.space")
            .header("X-Title", "KAIC");
    }

    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(body) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let Some(arr) = body["data"]
        .as_array()
        .or_else(|| body["models"].as_array())
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for item in arr {
        let Some(raw_id) = item["id"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let lower = raw_id.to_lowercase();
        // Отсеиваем явно не-текстовые модели (эмбеддинги, TTS, Whisper, moderation, image-only)
        if lower.contains("embed")
            || lower.contains("whisper")
            || lower.contains("tts-")
            || lower.contains("dall-e")
            || lower.contains("moderation")
            || lower.contains("text-similarity")
            || lower.contains("realtime")
            || lower.contains("audio-preview")
        {
            continue;
        }
        let display_name = item["display_name"]
            .as_str()
            .or_else(|| item["name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_id)
            .to_string();
        let context_length = item["context_length"]
            .as_u64()
            .or_else(|| item["top_provider"]["context_length"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let is_free = lower.ends_with(":free")
            || item["pricing"]["prompt"]
                .as_str()
                .is_some_and(|p| p == "0" || p == "0.0");

        out.push(CloudModelEntry {
            preset_id: preset.id.to_string(),
            provider_label: preset.label.to_string(),
            provider_kind: preset.provider_kind,
            endpoint: preset.base_url.to_string(),
            model_id: raw_id.to_string(),
            display_name,
            context_length,
            is_free,
        });
    }
    // Для OpenRouter и крупных каталогов: сначала бесплатные / свежие, максимум 120 на провайдер
    if out.len() > 120 {
        out.truncate(120);
    }
    out
}

static CLOUD_MODELS_CACHE: OnceLock<Mutex<Vec<CloudModelEntry>>> = OnceLock::new();
static CLOUD_PROBE_RUNNING: AtomicBool = AtomicBool::new(false);
static CLOUD_LAST_REFRESH: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

pub fn cached_cloud_models() -> Vec<CloudModelEntry> {
    CLOUD_MODELS_CACHE
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn cloud_models_loading() -> bool {
    CLOUD_PROBE_RUNNING.load(Ordering::Relaxed)
}

/// Фоново опрашивает `GET /models` у всех настроенных облачных провайдеров (где задан API-ключ).
pub fn refresh_cloud_models_async(
    data_dir: PathBuf,
    force: bool,
    on_update: Arc<dyn Fn() + Send + Sync>,
) {
    if !force
        && let Some(last) = CLOUD_LAST_REFRESH
            .get_or_init(|| Mutex::new(None))
            .lock()
            .ok()
            .and_then(|g| *g)
        && last.elapsed() < Duration::from_secs(30)
    {
        return;
    }
    if CLOUD_PROBE_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            rt.block_on(async {
                for preset in CLOUD_PROVIDERS {
                    if let Some(key) = resolve_preset_api_key(preset, Some(&data_dir)) {
                        let mut fetched = fetch_cloud_provider_models(preset, &key).await;
                        all.append(&mut fetched);
                    }
                }
            });
        }
        let changed = CLOUD_MODELS_CACHE
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .map(|mut g| {
                let differs = *g != all;
                *g = all;
                differs
            })
            .unwrap_or(false);
        if let Ok(mut g) = CLOUD_LAST_REFRESH.get_or_init(|| Mutex::new(None)).lock() {
            *g = Some(Instant::now());
        }
        CLOUD_PROBE_RUNNING.store(false, Ordering::SeqCst);
        if changed {
            on_update();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_roundtrip_sets_0600_and_resolves_by_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        set_dotenv_key(dir.path(), "OPENROUTER_API_KEY", "sk-or-test-123").unwrap();
        set_dotenv_key(dir.path(), "DEEPSEEK_API_KEY", "sk-ds-test-456").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dotenv_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, ".env должен иметь права 0600");
        }

        let or_key = resolve_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://openrouter.ai/api/v1",
            Some(dir.path()),
        )
        .expect("должен найти OPENROUTER_API_KEY");
        assert_eq!(or_key.expose(), "sk-or-test-123");

        let ds_key = resolve_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://api.deepseek.com/v1",
            Some(dir.path()),
        )
        .expect("должен найти DEEPSEEK_API_KEY");
        assert_eq!(ds_key.expose(), "sk-ds-test-456");

        assert!(remove_dotenv_key(dir.path(), "DEEPSEEK_API_KEY").unwrap());
        assert!(!read_dotenv(dir.path()).contains_key("DEEPSEEK_API_KEY"));
    }

    #[test]
    fn keys_are_bound_to_the_configured_origin_and_provider_kind() {
        let dir = tempfile::tempdir().unwrap();
        let data = Some(dir.path());
        set_dotenv_key(dir.path(), "OPENAI_API_KEY", "fixture-key").unwrap();
        set_dotenv_key(dir.path(), "KAIC_OPENAI_API_KEY", "custom-key").unwrap();
        set_dotenv_key(
            dir.path(),
            "KAIC_OPENAI_API_ENDPOINT",
            "https://gateway.invalid/v1",
        )
        .unwrap();

        for endpoint in [
            "https://other.invalid/api.openai.com/v1",
            "https://api.openai.com.other.invalid/v1",
            "https://other.invalid/?provider=api.openai.com",
            "https://api.openai.com:8443/v1",
            "http://api.openai.com/v1",
            "http://127.0.0.1:8080/v1",
            "https://gateway.invalid:8443/v1",
        ] {
            assert!(
                resolve_api_key_for_endpoint(ProviderKind::OpenAiCompat, endpoint, data).is_none()
            );
        }
        let openai = resolve_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://API.OPENAI.COM:443/v1",
            data,
        )
        .unwrap();
        assert_eq!(openai.expose(), "fixture-key");
        let custom = resolve_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://gateway.invalid/chat",
            data,
        )
        .unwrap();
        assert_eq!(custom.expose(), "custom-key");
        assert!(
            resolve_api_key_for_endpoint(
                ProviderKind::AnthropicApi,
                "https://api.openai.com/v1",
                data,
            )
            .is_none()
        );
    }

    #[test]
    fn finds_cloud_presets_by_id_and_aliases() {
        assert_eq!(find_cloud_provider("openrouter").unwrap().id, "openrouter");
        assert_eq!(find_cloud_provider("or").unwrap().id, "openrouter");
        assert_eq!(find_cloud_provider("gemini").unwrap().id, "gemini");
        assert_eq!(find_cloud_provider("grok").unwrap().id, "xai");
        assert_eq!(find_cloud_provider("kimi").unwrap().id, "moonshot");
        assert_eq!(find_cloud_provider("glm").unwrap().id, "zhipu");
        assert_eq!(
            preset_for_endpoint("https://api.groq.com/openai/v1")
                .unwrap()
                .env_var,
            "GROQ_API_KEY"
        );
    }
}
