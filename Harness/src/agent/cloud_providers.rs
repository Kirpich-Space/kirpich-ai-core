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
use sha2::{Digest, Sha256};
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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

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

use super::subscriptions::go;
pub const CLOUD_PROVIDERS: &[CloudProviderPreset] = &[
    CloudProviderPreset {
        id: "opencode-go",
        label: "OpenCode Go",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: go::BASE,
        env_var: "KAIC_OPENCODE_GO_KEY",
        alt_env_var: None,
        description_ru: "Прямой API подписки, подключение через /subscriptions connect go",
    },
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
        id: "gemini-native",
        label: "Google Gemini (Native)",
        provider_kind: ProviderKind::GeminiApi,
        base_url: "https://generativelanguage.googleapis.com",
        env_var: "GEMINI_API_KEY",
        alt_env_var: Some("GOOGLE_API_KEY"),
        description_ru: "Нативный API Google Gemini (/v1beta/models/:streamGenerateContent + thinkingConfig)",
    },
    CloudProviderPreset {
        id: "github",
        label: "GitHub Models",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://models.github.ai/inference",
        env_var: "GITHUB_TOKEN",
        alt_env_var: Some("GITHUB_MODELS_API_KEY"),
        description_ru: "Официальный OpenAI-совместимый API GitHub Models (токен или GitHub OAuth)",
    },
    CloudProviderPreset {
        id: "huggingface",
        label: "Hugging Face Router",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://router.huggingface.co/v1",
        env_var: "HF_TOKEN",
        alt_env_var: Some("HUGGINGFACE_API_KEY"),
        description_ru: "Официальный Inference Router Hugging Face (токен или Hugging Face OAuth)",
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
    CloudProviderPreset {
        id: "nous",
        label: "Nous Portal",
        provider_kind: ProviderKind::OpenAiCompat,
        base_url: "https://inference-api.nousresearch.com/v1",
        env_var: "NOUS_API_KEY",
        alt_env_var: None,
        description_ru: "Прямой API Nous Portal (inference-api.nousresearch.com)",
    },
];

pub const VERTEX_PROJECT_ENV: &str = "KAIC_VERTEX_PROJECT";
pub const VERTEX_LOCATION_ENV: &str = "KAIC_VERTEX_LOCATION";

/// Проверяет, что URL указывает на официальный OpenAI-совместимый эндпоинт Google Cloud Vertex AI.
pub fn is_vertex_ai_endpoint(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint.trim()) else {
        return false;
    };
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    let host_ok =
        host == "aiplatform.googleapis.com" || host.ends_with("-aiplatform.googleapis.com");
    host_ok && url.path().contains("/endpoints/openapi")
}

fn validate_gcp_identifier(raw: &str, kind: &str) -> Result<String> {
    let s = raw.trim();
    if s.is_empty()
        || s.contains("..")
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("Некорректный идентификатор {kind}: «{s}»");
    }
    Ok(s.to_string())
}

/// Строит официальный OpenAI-совместимый URL для Google Cloud Vertex AI.
pub fn vertex_ai_endpoint_url(project: &str, location: &str) -> Result<String> {
    let proj = validate_gcp_identifier(project, "GCP project")?;
    let loc = validate_gcp_identifier(location, "Vertex location")?;
    let host = if loc.eq_ignore_ascii_case("global") {
        "aiplatform.googleapis.com".to_string()
    } else {
        format!("{loc}-aiplatform.googleapis.com")
    };
    Ok(format!(
        "https://{host}/v1beta1/projects/{proj}/locations/{loc}/endpoints/openapi"
    ))
}

/// Читает `(project, location)` для Google Cloud Vertex AI из окружения или приватного `<data_dir>/.env`.
pub fn resolve_vertex_config(data_dir: Option<&Path>) -> Option<(String, String)> {
    let dotenv = data_dir.map(read_dotenv).unwrap_or_default();
    let project = lookup_env_or_dotenv(VERTEX_PROJECT_ENV, &dotenv)
        .or_else(|| lookup_env_or_dotenv("GOOGLE_CLOUD_PROJECT", &dotenv))?;
    let location = lookup_env_or_dotenv(VERTEX_LOCATION_ENV, &dotenv)
        .or_else(|| lookup_env_or_dotenv("GOOGLE_CLOUD_LOCATION", &dotenv))
        .unwrap_or_else(|| "us-central1".to_string());
    Some((project, location))
}

pub fn resolve_vertex_endpoint(data_dir: Option<&Path>) -> Option<String> {
    let (project, location) = resolve_vertex_config(data_dir)?;
    vertex_ai_endpoint_url(&project, &location).ok()
}

/// Получает короткоживущий OAuth2-токен Google Cloud ADC через `gcloud auth application-default print-access-token`
/// (или переменные `VERTEX_AI_ACCESS_TOKEN` / `GOOGLE_CLOUD_ACCESS_TOKEN`) без сохранения токена на диск.
pub fn resolve_vertex_access_token_with_gcloud(gcloud_bin: Option<&Path>) -> Option<Secret> {
    for env_name in ["VERTEX_AI_ACCESS_TOKEN", "GOOGLE_CLOUD_ACCESS_TOKEN"] {
        if let Ok(val) = std::env::var(env_name)
            && !val.trim().is_empty()
        {
            return Some(Secret::new(val.trim().to_string()));
        }
    }
    let bin = gcloud_bin?;
    let raw = super::providers::run_command_stdout_bounded(
        bin,
        &["auth", "application-default", "print-access-token"],
        Duration::from_secs(4),
    )?;
    let token = raw.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return None;
    }
    Some(Secret::new(token.to_string()))
}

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
    #[serde(default)]
    pub supported_parameters: Vec<String>,
}

pub fn find_cloud_provider(query: &str) -> Option<&'static CloudProviderPreset> {
    let q = query.trim().to_lowercase();
    CLOUD_PROVIDERS.iter().find(|p| {
        p.id == q
            || p.label.to_lowercase() == q
            || p.env_var.to_lowercase() == q
            || p.alt_env_var.is_some_and(|a| a.to_lowercase() == q)
            || (q == "go" && p.id == "opencode-go")
            || (q == "or" && p.id == "openrouter")
            || (q == "google" && p.id == "gemini")
            || (q == "google-native" && p.id == "gemini-native")
            || ((q == "github-models" || q == "gh-models") && p.id == "github")
            || (q == "hf" && p.id == "huggingface")
            || (q == "grok" && p.id == "xai")
            || (q == "kimi" && p.id == "moonshot")
            || (q == "dashscope" && p.id == "qwen")
            || (q == "glm" && p.id == "zhipu")
            || (q == "claude" && p.id == "anthropic")
            || (q == "nousresearch" && p.id == "nous")
    })
}

pub(crate) fn endpoint_origin(endpoint: &str) -> Option<url::Origin> {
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
    CLOUD_PROVIDERS.iter().find(|preset| {
        endpoint_origin(preset.base_url).as_ref() == Some(&origin)
            && (preset.id != "opencode-go" || go::pinned(endpoint))
    })
}

pub fn preset_for_provider_and_endpoint(
    provider: ProviderKind,
    endpoint: &str,
) -> Option<&'static CloudProviderPreset> {
    let origin = endpoint_origin(endpoint)?;
    CLOUD_PROVIDERS.iter().find(|preset| {
        preset.provider_kind == provider
            && endpoint_origin(preset.base_url).as_ref() == Some(&origin)
            && (preset.id != "opencode-go" || go::pinned(endpoint))
    })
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
    let tmp = data_dir.join(format!(".env.tmp.{}", uuid::Uuid::new_v4()));
    let mut content = String::from(
        "# Приватные API-ключи KAIC (chmod 0600, не коммитится в Git и не хранится в state.json)\n",
    );
    for (k, v) in map {
        let safe_val = v.replace(['\r', '\n'], "");
        content.push_str(&format!("{k}={safe_val}\n"));
    }
    let mut file = OpenOptions::new()
        .create_new(true)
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

pub(crate) fn lookup_env_or_dotenv(
    name: &str,
    dotenv: &BTreeMap<String, String>,
) -> Option<String> {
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
    if preset.id == "opencode-go" {
        return super::subscriptions::go_key(data_dir?);
    }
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
    if go::pinned(endpoint) {
        return None;
    }
    let (scoped_endpoint, scoped_key, legacy_preset) = match provider {
        ProviderKind::OpenAiCompat => ("KAIC_OPENAI_API_ENDPOINT", "KAIC_OPENAI_API_KEY", "openai"),
        ProviderKind::AnthropicApi => (
            "KAIC_ANTHROPIC_API_ENDPOINT",
            "KAIC_ANTHROPIC_API_KEY",
            "anthropic",
        ),
        ProviderKind::GeminiApi => (
            "KAIC_GEMINI_API_ENDPOINT",
            "KAIC_GEMINI_API_KEY",
            "gemini-native",
        ),
        _ => return None,
    };
    let endpoint = if endpoint.trim().is_empty() && provider == ProviderKind::AnthropicApi {
        "https://api.anthropic.com"
    } else if endpoint.trim().is_empty() && provider == ProviderKind::GeminiApi {
        "https://generativelanguage.googleapis.com"
    } else {
        endpoint
    };
    if provider == ProviderKind::OpenAiCompat && is_vertex_ai_endpoint(endpoint) {
        return resolve_vertex_access_token_with_gcloud(
            super::providers::find_in_path("gcloud").as_deref(),
        )
        .or_else(|| {
            let dir = data_dir?;
            let id = super::oauth::find_oauth_provider_for_endpoint(provider, endpoint, Some(dir))?;
            let tok = super::oauth::load_oauth_token(dir, &id)?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (!tok.is_expired(now, 0)).then(|| tok.access_secret())
        });
    }
    let origin = endpoint_origin(endpoint)?;
    let dotenv = data_dir.map(read_dotenv).unwrap_or_default();
    let preset = preset_for_provider_and_endpoint(provider, endpoint);
    let scoped_origin = lookup_env_or_dotenv(scoped_endpoint, &dotenv);
    let use_scoped_key = match scoped_origin {
        Some(configured) => endpoint_origin(&configured).as_ref() == Some(&origin),
        None => preset.is_some_and(|p| p.id == legacy_preset),
    };
    if use_scoped_key && let Some(value) = lookup_env_or_dotenv(scoped_key, &dotenv) {
        return Some(Secret::new(value));
    }
    if let Some(preset) = preset
        && let Some(value) = lookup_env_or_dotenv(preset.env_var, &dotenv).or_else(|| {
            preset
                .alt_env_var
                .and_then(|alt| lookup_env_or_dotenv(alt, &dotenv))
        })
    {
        return Some(Secret::new(value));
    }
    // Фоллбек на неистёкший сохранённый OAuth-токен для этого точного origin.
    let dir = data_dir?;
    let oauth_id = super::oauth::find_oauth_provider_for_endpoint(provider, endpoint, Some(dir))?;
    let tok = super::oauth::load_oauth_token(dir, &oauth_id)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (!tok.is_expired(now, 0)).then(|| tok.access_secret())
}

/// Загружает список моделей конкретного облачного провайдера через `GET /models` или `/v1beta/models`.
pub async fn fetch_cloud_provider_models(
    preset: &CloudProviderPreset,
    api_key: &Secret,
) -> Vec<CloudModelEntry> {
    fetch_cloud_provider_models_with_auth(preset, api_key, false).await
}

pub async fn fetch_cloud_provider_models_with_auth(
    preset: &CloudProviderPreset,
    credential: &Secret,
    is_oauth_bearer: bool,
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
    let url = if preset.id == "opencode-go" {
        go::MODELS.to_string()
    } else if preset.provider_kind == ProviderKind::AnthropicApi {
        format!("{base}/v1/models")
    } else if preset.provider_kind == ProviderKind::GeminiApi {
        if base.ends_with("/v1beta") {
            format!("{base}/models")
        } else {
            format!("{base}/v1beta/models")
        }
    } else if base.ends_with("/v1")
        || base.ends_with("/v4")
        || base.ends_with("/openai")
        || base.ends_with("/inference")
    {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    };

    let mut req = client.get(&url);
    if preset.id == "opencode-go" {
        req = req.header("User-Agent", go::CLIENT);
    }
    if preset.provider_kind == ProviderKind::AnthropicApi {
        req = req.header("anthropic-version", "2023-06-01");
        if is_oauth_bearer {
            req = req.bearer_auth(credential.expose());
        } else {
            req = req.header("x-api-key", credential.expose());
        }
    } else if preset.provider_kind == ProviderKind::GeminiApi && !is_oauth_bearer {
        req = req.header("x-goog-api-key", credential.expose());
    } else if !credential.is_empty() {
        req = req.bearer_auth(credential.expose());
    }
    if preset.id == "openrouter" {
        req = req
            .header("HTTP-Referer", "https://kaic.space")
            .header("X-Title", "KAIC");
    }

    let Ok(mut resp) = req.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) if bytes.len() + chunk.len() <= 16 * 1024 * 1024 => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return Vec::new(),
        }
    }
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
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
        if preset.id == "opencode-go"
            && (item["type"] != "chat"
                || !item["id"].as_str().is_some_and(|id| {
                    id.len() <= 128
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b))
                }))
        {
            continue;
        }
        if preset.provider_kind == ProviderKind::GeminiApi {
            let supports_gen =
                item["supportedGenerationMethods"]
                    .as_array()
                    .is_none_or(|methods| {
                        methods
                            .iter()
                            .any(|v| v.as_str() == Some("generateContent"))
                    });
            if !supports_gen {
                continue;
            }
        }
        let Some(raw_id) = item["id"]
            .as_str()
            .or_else(|| {
                if preset.provider_kind == ProviderKind::GeminiApi {
                    item["name"]
                        .as_str()
                        .map(|n| n.strip_prefix("models/").unwrap_or(n))
                } else {
                    None
                }
            })
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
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
            .or_else(|| item["displayName"].as_str())
            .or_else(|| item["name"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(raw_id)
            .to_string();
        let context_length = item["context_length"]
            .as_u64()
            .or_else(|| item["inputTokenLimit"].as_u64())
            .or_else(|| item["top_provider"]["context_length"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let is_free = lower.ends_with(":free")
            || item["pricing"]["prompt"]
                .as_str()
                .is_some_and(|p| p == "0" || p == "0.0");
        let supported_parameters = item["supported_parameters"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        out.push(CloudModelEntry {
            preset_id: preset.id.to_string(),
            provider_label: preset.label.to_string(),
            provider_kind: preset.provider_kind,
            endpoint: preset.base_url.to_string(),
            model_id: raw_id.to_string(),
            display_name,
            context_length,
            is_free,
            supported_parameters,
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
                    } else if preset.id != "opencode-go"
                        && let Some(oauth_id) = super::oauth::find_oauth_provider_for_endpoint(
                            preset.provider_kind,
                            preset.base_url,
                            Some(&data_dir),
                        )
                        && let Ok(tok) =
                            super::oauth::resolve_valid_oauth_token(&data_dir, &oauth_id, false)
                                .await
                    {
                        let mut fetched = fetch_cloud_provider_models_with_auth(
                            preset,
                            &tok.access_secret(),
                            true,
                        )
                        .await;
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

/// Сессия официального OAuth PKCE OpenRouter (`S256`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenRouterPkceSession {
    pub code_verifier: String,
    pub code_challenge: String,
    pub callback_url: String,
    pub auth_url: String,
}

pub(crate) fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() >= 2 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() == 3 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

pub(crate) fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_no_pad(&digest)
}

impl OpenRouterPkceSession {
    /// Создаёт PKCE-сессию для loopback callback-порта `127.0.0.1:<port>/callback`.
    pub fn new(callback_port: u16, auth_base_url: Option<&str>) -> Self {
        let mut entropy = [0u8; 48];
        entropy[0..16].copy_from_slice(Uuid::new_v4().as_bytes());
        entropy[16..32].copy_from_slice(Uuid::new_v4().as_bytes());
        entropy[32..48].copy_from_slice(Uuid::new_v4().as_bytes());
        let code_verifier = base64url_no_pad(&entropy);
        let code_challenge = pkce_s256_challenge(&code_verifier);
        let callback_url = format!("http://127.0.0.1:{callback_port}/callback");
        let base = auth_base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://openrouter.ai/auth");
        let mut url = url::Url::parse(base).unwrap_or_else(|_| {
            url::Url::parse("https://openrouter.ai/auth").expect("valid openrouter auth URL")
        });
        url.query_pairs_mut()
            .append_pair("callback_url", &callback_url)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");
        Self {
            code_verifier,
            code_challenge,
            callback_url,
            auth_url: url.to_string(),
        }
    }
}

pub(crate) async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Запускает официальный OAuth PKCE поток OpenRouter и сохраняет полученный `OPENROUTER_API_KEY`
/// в приватный `<data_dir>/.env` (`chmod 0600`), не выводя ключ в логи или ошибки.
pub async fn run_openrouter_oauth_pkce(
    data_dir: &Path,
    auth_base_url: Option<&str>,
    api_base_url: Option<&str>,
    open_browser: bool,
    timeout: Duration,
    on_url: impl FnOnce(&str),
) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("Не удалось открыть локальный loopback-порт для OAuth callback OpenRouter")?;
    let port = listener.local_addr()?.port();
    let session = OpenRouterPkceSession::new(port, auth_base_url);
    on_url(&session.auth_url);

    if open_browser {
        let auth_url_bg = session.auth_url.clone();
        #[cfg(unix)]
        {
            let _ = std::process::Command::new("xdg-open")
                .arg(&auth_url_bg)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }

    let code = tokio::time::timeout(timeout, async {
        loop {
            let (mut stream, _) = listener
                .accept()
                .await
                .context("Ошибка приёма OAuth callback OpenRouter")?;
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let Some(first_line) = req.lines().next() else {
                write_http_response(&mut stream, "400 Bad Request", "text/plain; charset=utf-8", "Bad request").await;
                continue;
            };
            let mut parts = first_line.split_whitespace();
            let method = parts.next().unwrap_or("");
            let target = parts.next().unwrap_or("");
            if method != "GET" {
                write_http_response(&mut stream, "405 Method Not Allowed", "text/plain; charset=utf-8", "Method not allowed").await;
                continue;
            }
            let Ok(parsed) = url::Url::parse(&format!("http://127.0.0.1{target}")) else {
                write_http_response(&mut stream, "400 Bad Request", "text/plain; charset=utf-8", "Invalid callback URL").await;
                continue;
            };
            if parsed.path() == "/favicon.ico" {
                write_http_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", "Not found").await;
                continue;
            }
            if parsed.path() != "/callback" {
                write_http_response(&mut stream, "404 Not Found", "text/plain; charset=utf-8", "Not found").await;
                continue;
            }
            let found_code = parsed
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.trim().to_string())
                .filter(|v| !v.is_empty());
            if let Some(code) = found_code {
                let html = "<!doctype html><html lang=\"ru\"><head><meta charset=\"utf-8\"><title>KAIC · OpenRouter</title></head>\
                    <body style=\"font-family:sans-serif;background:#111110;color:#efeae2;display:flex;align-items:center;justify-content:center;height:100vh;margin:0\">\
                    <div style=\"max-width:440px;padding:24px;border:1px solid #3a3733;border-radius:10px;background:#191816\">\
                    <h2 style=\"margin:0 0 10px 0\">KAIC подключён к OpenRouter</h2>\
                    <p style=\"margin:0;opacity:.85\">Авторизация PKCE завершена. Эту вкладку можно закрыть и вернуться в терминал KAIC.</p>\
                    </div></body></html>";
                write_http_response(&mut stream, "200 OK", "text/html; charset=utf-8", html).await;
                return Ok::<String, anyhow::Error>(code);
            } else {
                write_http_response(
                    &mut stream,
                    "400 Bad Request",
                    "text/plain; charset=utf-8",
                    "OpenRouter OAuth callback did not contain a valid code parameter.",
                )
                .await;
                bail!("OpenRouter OAuth callback не содержал код авторизации `code`.");
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("Превышено время ожидания авторизации OpenRouter ({} с).", timeout.as_secs()))??;

    let api_base = api_base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://openrouter.ai/api/v1")
        .trim_end_matches('/');
    let exchange_url = format!("{api_base}/auth/keys");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .build()
        .context("Не удалось создать HTTP-клиент для обмена OpenRouter OAuth кода")?;

    let resp = client
        .post(&exchange_url)
        .json(&serde_json::json!({
            "code": code,
            "code_verifier": session.code_verifier,
            "code_challenge_method": "S256",
        }))
        .send()
        .await
        .context("Не удалось отправить запрос обмена кода OpenRouter OAuth")?;

    let status = resp.status();
    if !status.is_success() {
        bail!("OpenRouter OAuth отклонил обмен кода (HTTP {status}).");
    }
    let body: Value = resp
        .json()
        .await
        .context("Не удалось разобрать JSON-ответ OpenRouter OAuth")?;
    let key = body["key"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Ответ OpenRouter OAuth не содержит непустого поля `key`.")
        })?;
    set_dotenv_key(data_dir, "OPENROUTER_API_KEY", key)?;
    Ok(())
}

/// Снимает все ключи пула для `provider_or_env` (оставляя приватный `.env` в `0600`).
pub fn clear_pooled_api_keys(data_dir: &Path, provider_or_env: &str) -> Result<usize> {
    let base_env = find_cloud_provider(provider_or_env)
        .map(|p| p.env_var.to_string())
        .unwrap_or_else(|| provider_or_env.trim().to_string());
    let mut map = read_dotenv(data_dir);
    let prefix = format!("{base_env}_POOL_");
    let before = map.len();
    map.retain(|k, _| k != &base_env && !k.starts_with(&prefix));
    let removed = before.saturating_sub(map.len());
    if removed > 0 {
        write_dotenv_map(data_dir, &map)?;
    }
    Ok(removed)
}

/// Добавляет API-ключ в пул ротации (`<ENV>`, `<ENV>_POOL_1`, `<ENV>_POOL_2`, ...).
pub fn add_pooled_api_key(data_dir: &Path, provider_or_env: &str, secret: &str) -> Result<String> {
    let base_env = find_cloud_provider(provider_or_env)
        .map(|p| p.env_var.to_string())
        .unwrap_or_else(|| provider_or_env.trim().to_string());
    let map = read_dotenv(data_dir);
    let slot_name = if !map.contains_key(&base_env) {
        base_env
    } else {
        let mut idx = 1usize;
        loop {
            let cand = format!("{base_env}_POOL_{idx}");
            if !map.contains_key(&cand) {
                break cand;
            }
            idx += 1;
        }
    };
    set_dotenv_key(data_dir, &slot_name, secret)?;
    Ok(slot_name)
}

/// Возвращает количество ключей в пуле по каждому базовому имени (0 секретов).
pub fn list_pooled_api_keys(data_dir: &Path) -> Vec<(String, usize)> {
    let map = read_dotenv(data_dir);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for k in map.keys() {
        let base = if let Some((b, suffix)) = k.rsplit_once("_POOL_")
            && suffix.chars().all(|c| c.is_ascii_digit())
            && !suffix.is_empty()
        {
            b.to_string()
        } else if k.ends_with("_API_KEY") {
            k.clone()
        } else {
            continue;
        };
        *counts.entry(base).or_insert(0) += 1;
    }
    counts.into_iter().collect()
}

static KEY_COOLDOWNS: OnceLock<Mutex<BTreeMap<(String, usize), Instant>>> = OnceLock::new();

pub fn mark_api_key_cooldown(env_var: &str, slot_index: usize, duration: Duration) {
    if let Ok(mut g) = KEY_COOLDOWNS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
    {
        g.insert((env_var.to_string(), slot_index), Instant::now() + duration);
    }
}

pub(crate) fn resolve_pooled_key_by_env(
    env_var: &str,
    data_dir: Option<&Path>,
) -> Option<(Secret, usize)> {
    let dotenv = data_dir.map(read_dotenv).unwrap_or_default();
    let mut slots: Vec<(usize, String)> = Vec::new();
    if let Some(v) = lookup_env_or_dotenv(env_var, &dotenv) {
        slots.push((0, v));
    }
    let prefix = format!("{env_var}_POOL_");
    for (k, v) in &dotenv {
        if let Some(idx_str) = k.strip_prefix(&prefix)
            && let Ok(idx) = idx_str.parse::<usize>()
            && !v.trim().is_empty()
        {
            slots.push((idx, v.trim().to_string()));
        }
    }
    slots.sort_by_key(|(idx, _)| *idx);
    if slots.is_empty() {
        return None;
    }
    let now = Instant::now();
    let cooldowns = KEY_COOLDOWNS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .ok();
    for (idx, val) in &slots {
        let cooling = cooldowns
            .as_ref()
            .and_then(|g| g.get(&(env_var.to_string(), *idx)))
            .is_some_and(|until| *until > now);
        if !cooling {
            return Some((Secret::new(val.clone()), *idx));
        }
    }
    slots
        .first()
        .map(|(idx, val)| (Secret::new(val.clone()), *idx))
}

/// Возвращает первый здоровый ключ пула `(Secret, slot_index)` для прямого API провайдера.
pub fn resolve_pooled_api_key_for_endpoint(
    provider: ProviderKind,
    endpoint: &str,
    data_dir: Option<&Path>,
) -> Option<(Secret, usize)> {
    let Some(preset) = preset_for_provider_and_endpoint(provider, endpoint) else {
        return resolve_api_key_for_endpoint(provider, endpoint, data_dir).map(|s| (s, 0));
    };
    resolve_pooled_key_by_env(preset.env_var, data_dir)
        .or_else(|| resolve_api_key_for_endpoint(provider, endpoint, data_dir).map(|s| (s, 0)))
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

    #[test]
    fn pkce_s256_matches_rfc7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        assert_eq!(pkce_s256_challenge(verifier), expected);

        let session = OpenRouterPkceSession::new(43210, None);
        assert!((43..=128).contains(&session.code_verifier.len()));
        assert_eq!(
            session.code_challenge,
            pkce_s256_challenge(&session.code_verifier)
        );
        assert_eq!(session.callback_url, "http://127.0.0.1:43210/callback");
        let parsed = url::Url::parse(&session.auth_url).unwrap();
        assert_eq!(parsed.host_str(), Some("openrouter.ai"));
        assert_eq!(parsed.path(), "/auth");
        let params: BTreeMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("callback_url").map(String::as_str),
            Some("http://127.0.0.1:43210/callback")
        );
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some(session.code_challenge.as_str())
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
    }

    #[tokio::test]
    async fn openrouter_oauth_pkce_loopback_exchange_persists_0600_key() {
        let dir = tempfile::tempdir().unwrap();
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(None::<Value>));
        let captured_srv = captured.clone();

        let server = tokio::spawn(async move {
            let (mut stream, _) = mock_listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]);
            assert!(raw.starts_with("POST /api/v1/auth/keys HTTP/1.1"));
            let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("");
            let json: Value = serde_json::from_str(body_str).unwrap();
            *captured_srv.lock().unwrap() = Some(json);
            let resp_body = r#"{"key":"sk-or-pkce-mock-key"}"#;
            write_http_response(&mut stream, "200 OK", "application/json", resp_body).await;
        });

        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let browser = tokio::spawn(async move {
            let auth_url = url_rx.await.unwrap();
            let parsed = url::Url::parse(&auth_url).unwrap();
            let cb = parsed
                .query_pairs()
                .find(|(k, _)| k == "callback_url")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let expected_challenge = parsed
                .query_pairs()
                .find(|(k, _)| k == "code_challenge")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let fav_url = cb.replace("/callback", "/favicon.ico");
            let fav_resp = client.get(&fav_url).send().await.unwrap();
            assert_eq!(fav_resp.status(), reqwest::StatusCode::NOT_FOUND);
            let cb_resp = client
                .get(format!("{cb}?code=or-code-42"))
                .send()
                .await
                .unwrap();
            assert_eq!(cb_resp.status(), reqwest::StatusCode::OK);
            assert!(
                cb_resp
                    .text()
                    .await
                    .unwrap()
                    .contains("KAIC подключён к OpenRouter")
            );
            expected_challenge
        });

        let api_base = format!("http://127.0.0.1:{mock_port}/api/v1");
        let auth_base = "https://openrouter.ai/auth";
        run_openrouter_oauth_pkce(
            dir.path(),
            Some(auth_base),
            Some(&api_base),
            false,
            Duration::from_secs(5),
            |url| {
                let _ = url_tx.send(url.to_string());
            },
        )
        .await
        .unwrap();

        let expected_challenge = browser.await.unwrap();
        server.await.unwrap();

        let exchange = captured.lock().unwrap().clone().unwrap();
        assert_eq!(exchange["code"], "or-code-42");
        assert_eq!(exchange["code_challenge_method"], "S256");
        let verifier = exchange["code_verifier"].as_str().unwrap();
        assert_eq!(pkce_s256_challenge(verifier), expected_challenge);

        let saved = resolve_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://openrouter.ai/api/v1",
            Some(dir.path()),
        )
        .expect("OPENROUTER_API_KEY должен быть сохранён");
        assert_eq!(saved.expose(), "sk-or-pkce-mock-key");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dotenv_path(dir.path()))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn vertex_ai_endpoint_url_and_detection_work_for_regional_and_global() {
        let regional = vertex_ai_endpoint_url("my-proj-123", "us-central1").unwrap();
        assert_eq!(
            regional,
            "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/my-proj-123/locations/us-central1/endpoints/openapi"
        );
        assert!(is_vertex_ai_endpoint(&regional));

        let global = vertex_ai_endpoint_url("my-proj-123", "global").unwrap();
        assert_eq!(
            global,
            "https://aiplatform.googleapis.com/v1beta1/projects/my-proj-123/locations/global/endpoints/openapi"
        );
        assert!(is_vertex_ai_endpoint(&global));

        assert!(vertex_ai_endpoint_url("../bad", "us-central1").is_err());
        assert!(vertex_ai_endpoint_url("ok-proj", "us/east1").is_err());
        assert!(!is_vertex_ai_endpoint(
            "https://evil.invalid/aiplatform.googleapis.com/endpoints/openapi"
        ));
        assert!(!is_vertex_ai_endpoint(
            "http://us-central1-aiplatform.googleapis.com/v1beta1/projects/p/locations/us-central1/endpoints/openapi"
        ));
        assert_eq!(find_cloud_provider("nousresearch").unwrap().id, "nous");
    }

    #[test]
    fn vertex_ai_adc_token_resolved_via_mock_gcloud_without_writing_to_dotenv() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let gcloud = dir.path().join("gcloud");
        fs::write(&gcloud, "#!/bin/sh\necho 'ya29.mock-adc-token'\n").unwrap();
        let mut perms = fs::metadata(&gcloud).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&gcloud, perms).unwrap();

        let tok = resolve_vertex_access_token_with_gcloud(Some(&gcloud))
            .expect("должен получить токен от mock gcloud");
        assert_eq!(tok.expose(), "ya29.mock-adc-token");
        assert!(!dotenv_path(dir.path()).exists());
    }

    #[test]
    fn pooled_api_keys_rotate_past_cooldown_slot() {
        let dir = tempfile::tempdir().unwrap();
        let s0 = add_pooled_api_key(dir.path(), "deepseek", "sk-ds-primary").unwrap();
        let s1 = add_pooled_api_key(dir.path(), "deepseek", "sk-ds-backup").unwrap();
        assert_eq!(s0, "DEEPSEEK_API_KEY");
        assert_eq!(s1, "DEEPSEEK_API_KEY_POOL_1");
        let counts = list_pooled_api_keys(dir.path());
        assert!(
            counts
                .iter()
                .any(|(k, c)| k == "DEEPSEEK_API_KEY" && *c == 2)
        );

        let (k1, idx1) = resolve_pooled_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://api.deepseek.com/v1",
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(idx1, 0);
        assert_eq!(k1.expose(), "sk-ds-primary");

        mark_api_key_cooldown("DEEPSEEK_API_KEY", 0, Duration::from_secs(30));
        let (k2, idx2) = resolve_pooled_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            "https://api.deepseek.com/v1",
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(idx2, 1);
        assert_eq!(k2.expose(), "sk-ds-backup");

        assert_eq!(clear_pooled_api_keys(dir.path(), "deepseek").unwrap(), 2);
    }
}
