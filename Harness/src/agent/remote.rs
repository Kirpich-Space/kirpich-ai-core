//! Нативные HTTP-бэкенды провайдеров для единого агентного runtime KAIC:
//! - `OllamaBackend`: локальный `/api/chat` + `/api/tags` строго на loopback (никогда не уходит в облако);
//! - `OpenAiCompatBackend`: `/v1/chat/completions` и `/v1/responses` (OpenAI Responses API) для локальных
//!   (LM Studio/vLLM/llama.cpp) или явно разрешённых HTTPS API;
//! - `AnthropicApiBackend`: нативный `/v1/messages` с потоковой сборкой `tool_use`, поддержкой `x-api-key`
//!   и OAuth `Bearer` + `Cancel`;
//! - `GeminiApiBackend`: нативный `/v1beta/models/{model}:streamGenerateContent?alt=sse` с заголовком
//!   `x-goog-api-key` (никогда не в URL) или OAuth `Bearer`, `thinkingConfig` и `functionCall`.

use super::{
    AgentModelBackend, ProviderKind, ReasoningEffort,
    cloud_providers::{
        is_vertex_ai_endpoint, lookup_env_or_dotenv, mark_api_key_cooldown,
        preset_for_provider_and_endpoint, read_dotenv, resolve_api_key_for_endpoint,
        resolve_pooled_api_key_for_endpoint, resolve_pooled_key_by_env,
        resolve_vertex_access_token_with_gcloud,
    },
    compat, oauth,
    reasoning::{LiveEffortControl, resolve_model_effort_capabilities},
    subscriptions::go,
};
use crate::{
    kaic::Secret,
    llama::{AgentTurnOutput, ToolCall},
    network::{Cancel, LocalEndpoint},
    sse::{SseDecoder, StreamEvent},
};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    net::IpAddr,
    path::{Path, PathBuf},
    pin::Pin,
    time::{Duration, Instant},
};
use url::Url;

fn api_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(300))
        .build()?)
}

/// Протокол OpenAI-совместимого бэкенда.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAiWireProtocol {
    #[default]
    ChatCompletions,
    Responses,
}

/// Унифицированный способ аутентификации для HTTP API-бэкендов KAIC.
#[derive(Clone, Default)]
pub enum ApiAuth {
    #[default]
    None,
    StaticApiKey(Secret),
    OpenCodeGo(PathBuf),
    StaticBearer(Secret),
    PooledApiKeys {
        provider: ProviderKind,
        endpoint: String,
        env_var: String,
        data_dir: Option<PathBuf>,
        current_key: Secret,
        slot_index: usize,
    },
    OAuth {
        provider_id: String,
        data_dir: PathBuf,
        cached_token: Option<Secret>,
    },
}

impl fmt::Debug for ApiAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenCodeGo(_) => f.write_str("ApiAuth::OpenCodeGo"),
            Self::None => f.write_str("ApiAuth::None"),
            Self::StaticApiKey(_) => f.write_str("ApiAuth::StaticApiKey([REDACTED])"),
            Self::StaticBearer(_) => f.write_str("ApiAuth::StaticBearer([REDACTED])"),
            Self::PooledApiKeys {
                provider,
                env_var,
                slot_index,
                ..
            } => f
                .debug_struct("ApiAuth::PooledApiKeys")
                .field("provider", provider)
                .field("env_var", env_var)
                .field("slot_index", slot_index)
                .field("current_key", &"[REDACTED]")
                .finish(),
            Self::OAuth { provider_id, .. } => f
                .debug_struct("ApiAuth::OAuth")
                .field("provider_id", provider_id)
                .field("cached_token", &"[REDACTED]")
                .finish(),
        }
    }
}

impl ApiAuth {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::OpenCodeGo(_) => false,
            Self::None => true,
            Self::StaticApiKey(s) | Self::StaticBearer(s) => s.expose().trim().is_empty(),
            Self::PooledApiKeys { current_key, .. } => current_key.expose().trim().is_empty(),
            Self::OAuth { provider_id, .. } => provider_id.trim().is_empty(),
        }
    }

    pub fn method_label(&self) -> &'static str {
        match self {
            Self::OpenCodeGo(_) => "opencode-go",
            Self::None => "none",
            Self::StaticApiKey(_) => "api_key",
            Self::StaticBearer(_) => "bearer",
            Self::PooledApiKeys { .. } => "api_key_pool",
            Self::OAuth { .. } => "oauth",
        }
    }

    async fn resolve_credential(
        &mut self,
        force_refresh: bool,
        kind: ProviderKind,
        endpoint: &Url,
    ) -> Result<Option<(Secret, bool)>> {
        match self {
            Self::OpenCodeGo(_) => bail!("Ключ Go доступен только официальному endpoint"),
            Self::None => Ok(None),
            Self::StaticApiKey(s) => {
                if s.expose().trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((s.clone(), false)))
                }
            }
            Self::StaticBearer(s) => {
                if s.expose().trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((s.clone(), true)))
                }
            }
            Self::PooledApiKeys {
                env_var,
                data_dir,
                current_key,
                slot_index,
                ..
            } => {
                if force_refresh
                    && let Some((next_key, next_idx)) =
                        resolve_pooled_key_by_env(env_var, data_dir.as_deref())
                {
                    *current_key = next_key;
                    *slot_index = next_idx;
                }
                if current_key.expose().trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some((current_key.clone(), false)))
                }
            }
            Self::OAuth {
                provider_id,
                data_dir,
                cached_token,
            } => {
                let force = force_refresh
                    && cached_token.as_ref().is_some_and(|last| {
                        oauth::load_oauth_token(data_dir, provider_id)
                            .is_some_and(|t| t.access_secret().expose() == last.expose())
                    });
                let tok = oauth::resolve_valid_oauth_token(data_dir, provider_id, force).await?;
                let same = tok.api_kind == kind
                    && super::cloud_providers::endpoint_origin(&tok.api_endpoint).as_ref()
                        == Some(&endpoint.origin());
                let vertex = tok.provider_id == "google"
                    && kind == ProviderKind::OpenAiCompat
                    && is_vertex_ai_endpoint(endpoint.as_str());
                anyhow::ensure!(same || vertex, "Адрес OAuth-подключения изменился");
                let secret = tok.access_secret();
                *cached_token = Some(secret.clone());
                Ok(Some((secret, true)))
            }
        }
    }
}

/// Подбирает `ApiAuth` (явный OAuth → Vertex ADC → пул/API-ключ → сохранённый OAuth для точного origin).
pub fn resolve_api_auth(
    provider: ProviderKind,
    endpoint: &str,
    oauth_provider: Option<&str>,
    data_dir: Option<&Path>,
) -> ApiAuth {
    if go::pinned(endpoint) {
        return data_dir
            .filter(|dir| {
                provider == ProviderKind::OpenAiCompat
                    && super::subscriptions::go_key(dir).is_some()
            })
            .map(|d| ApiAuth::OpenCodeGo(d.to_owned()))
            .unwrap_or_default();
    }
    if let Some(id) = oauth_provider.map(str::trim).filter(|s| !s.is_empty())
        && let Some(dir) = data_dir
    {
        let same = |kind, base: &str| {
            let origin = super::cloud_providers::endpoint_origin(base);
            kind == provider
                && origin.is_some()
                && origin == super::cloud_providers::endpoint_origin(endpoint)
        };
        if !oauth::load_oauth_token(dir, id)
            .is_some_and(|tok| same(tok.api_kind, &tok.api_endpoint))
            || oauth::load_oauth_client_config(dir, id)
                .is_some_and(|cfg| !same(cfg.api_kind, &cfg.api_endpoint))
        {
            return ApiAuth::None;
        }
        return ApiAuth::OAuth {
            provider_id: id.to_string(),
            data_dir: dir.to_path_buf(),
            cached_token: None,
        };
    }

    let eff_endpoint = if endpoint.trim().is_empty() && provider == ProviderKind::AnthropicApi {
        "https://api.anthropic.com"
    } else if endpoint.trim().is_empty() && provider == ProviderKind::GeminiApi {
        "https://generativelanguage.googleapis.com"
    } else {
        endpoint.trim()
    };

    if provider == ProviderKind::OpenAiCompat && is_vertex_ai_endpoint(eff_endpoint) {
        if let Some(tok) = resolve_vertex_access_token_with_gcloud(
            super::providers::find_in_path("gcloud").as_deref(),
        ) {
            return ApiAuth::StaticBearer(tok);
        }
        if let Some(dir) = data_dir
            && let Some(id) =
                oauth::find_oauth_provider_for_endpoint(provider, eff_endpoint, Some(dir))
        {
            return ApiAuth::OAuth {
                provider_id: id,
                data_dir: dir.to_path_buf(),
                cached_token: None,
            };
        }
        return ApiAuth::None;
    }

    if let Some(preset) = preset_for_provider_and_endpoint(provider, eff_endpoint) {
        let dotenv = data_dir.map(read_dotenv).unwrap_or_default();
        let has_pool = {
            let prefix = format!("{}_POOL_", preset.env_var);
            dotenv.keys().any(|k| k.starts_with(&prefix))
        };
        if has_pool
            && let Some((key, slot_index)) =
                resolve_pooled_api_key_for_endpoint(provider, eff_endpoint, data_dir)
        {
            return ApiAuth::PooledApiKeys {
                provider,
                endpoint: eff_endpoint.to_string(),
                env_var: preset.env_var.to_string(),
                data_dir: data_dir.map(Path::to_path_buf),
                current_key: key,
                slot_index,
            };
        }
        let has_env_or_dotenv_key = lookup_env_or_dotenv(preset.env_var, &dotenv).is_some()
            || preset
                .alt_env_var
                .is_some_and(|alt| lookup_env_or_dotenv(alt, &dotenv).is_some());
        if has_env_or_dotenv_key
            && let Some(key) = resolve_api_key_for_endpoint(provider, eff_endpoint, data_dir)
        {
            return ApiAuth::StaticApiKey(key);
        }
    }

    if let Some(dir) = data_dir
        && let Some(oauth_id) =
            oauth::find_oauth_provider_for_endpoint(provider, eff_endpoint, Some(dir))
    {
        return ApiAuth::OAuth {
            provider_id: oauth_id,
            data_dir: dir.to_path_buf(),
            cached_token: None,
        };
    }

    resolve_api_key_for_endpoint(provider, eff_endpoint, data_dir)
        .map(ApiAuth::StaticApiKey)
        .unwrap_or(ApiAuth::None)
}

async fn send_with_auth_retry(
    auth: &mut ApiAuth,
    kind: ProviderKind,
    endpoint: &Url,
    build_req: impl Fn(Option<(&Secret, bool)>) -> reqwest::RequestBuilder,
) -> Result<(reqwest::Response, bool)> {
    let mut refreshed = false;
    for attempt in 0..2 {
        let cred = auth
            .resolve_credential(attempt == 1, kind, endpoint)
            .await?;
        let cred_ref = cred.as_ref().map(|(s, b)| (s, *b));
        let resp = build_req(cred_ref).send().await?;
        let status = resp.status().as_u16();
        if attempt == 0 {
            if status == 401 && matches!(auth, ApiAuth::OAuth { .. }) {
                refreshed = true;
                continue;
            }
            if matches!(status, 401 | 403 | 429)
                && let ApiAuth::PooledApiKeys {
                    env_var,
                    data_dir,
                    slot_index,
                    ..
                } = auth
            {
                let old_slot = *slot_index;
                let cooldown = if status == 429 {
                    Duration::from_secs(30)
                } else {
                    Duration::from_secs(60)
                };
                mark_api_key_cooldown(env_var, old_slot, cooldown);
                if let Some((_, next_slot)) =
                    resolve_pooled_key_by_env(env_var, data_dir.as_deref())
                    && next_slot != old_slot
                {
                    refreshed = true;
                    continue;
                }
            }
        }
        return Ok((resp, refreshed));
    }
    unreachable!("loop always returns on attempt 1")
}

/// Результат проверки авторизации API-бэкенда (0 секретов).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiAuthProbeReport {
    pub provider: ProviderKind,
    pub endpoint: String,
    pub auth_method: String,
    pub ok: bool,
    pub http_status: u16,
    pub model_count: usize,
    pub refreshed: bool,
    pub message: String,
}

/// Выполняет лёгкую проверку авторизации API-бэкенда (`GET /models` или `/v1beta/models`)
/// с поддержкой OAuth авто-обновления на `401` и ротации пула ключей на `429`.
pub async fn probe_api_backend_auth(
    provider: ProviderKind,
    endpoint: &str,
    oauth_provider: Option<&str>,
    data_dir: Option<&Path>,
    external_consent: bool,
) -> Result<ApiAuthProbeReport> {
    let eff_endpoint = if endpoint.trim().is_empty() {
        match provider {
            ProviderKind::AnthropicApi => "https://api.anthropic.com",
            ProviderKind::GeminiApi => "https://generativelanguage.googleapis.com",
            _ => "https://api.openai.com/v1",
        }
    } else {
        endpoint.trim()
    };
    let (base_url, _) = validate_api_endpoint(eff_endpoint, external_consent)?;
    let mut auth = resolve_api_auth(provider, eff_endpoint, oauth_provider, data_dir);
    let auth_method = auth.method_label().to_string();
    if let ApiAuth::OpenCodeGo(ref dir) = auth {
        let snap = super::subscriptions::inspect(dir, super::subscriptions::Id::Go).await?;
        return Ok(ApiAuthProbeReport {
            provider,
            endpoint: eff_endpoint.to_string(),
            auth_method,
            ok: snap.connected == Some(true),
            http_status: if snap.connected == Some(true) { 200 } else { 0 },
            model_count: snap.models.len(),
            refreshed: false,
            message: snap.note,
        });
    }
    if auth.is_none() {
        return Ok(ApiAuthProbeReport {
            provider,
            endpoint: eff_endpoint.to_string(),
            auth_method,
            ok: false,
            http_status: 0,
            model_count: 0,
            refreshed: false,
            message: "Учётные данные (API-ключ или OAuth-токен) не найдены.".into(),
        });
    }

    let trimmed = base_url.as_str().trim_end_matches('/');
    let models_url = match provider {
        ProviderKind::AnthropicApi => {
            if trimmed.ends_with("/v1") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
        ProviderKind::GeminiApi => {
            if trimmed.ends_with("/v1beta") {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1beta/models")
            }
        }
        _ => {
            if trimmed.ends_with("/v1")
                || trimmed.ends_with("/v4")
                || trimmed.ends_with("/openai")
                || trimmed.ends_with("/inference")
                || trimmed.ends_with("/endpoints/openapi")
            {
                format!("{trimmed}/models")
            } else {
                format!("{trimmed}/v1/models")
            }
        }
    };

    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()?;

    let (resp, refreshed) = send_with_auth_retry(&mut auth, provider, &base_url, |cred| {
        let mut req = http.get(&models_url);
        if let Some((secret, is_bearer)) = cred {
            match provider {
                ProviderKind::AnthropicApi => {
                    req = req.header("anthropic-version", "2023-06-01");
                    req = if is_bearer {
                        req.bearer_auth(secret.expose())
                    } else {
                        req.header("x-api-key", secret.expose())
                    };
                }
                ProviderKind::GeminiApi => {
                    req = if is_bearer {
                        req.bearer_auth(secret.expose())
                    } else {
                        req.header("x-goog-api-key", secret.expose())
                    };
                }
                _ => {
                    req = req.bearer_auth(secret.expose());
                }
            }
        }
        req
    })
    .await?;

    let status = resp.status();
    let code = status.as_u16();
    if !status.is_success() {
        return Ok(ApiAuthProbeReport {
            provider,
            endpoint: eff_endpoint.to_string(),
            auth_method,
            ok: false,
            http_status: code,
            model_count: 0,
            refreshed,
            message: format!("Проверка авторизации отклонена (HTTP {code})."),
        });
    }
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    let model_count = body["data"]
        .as_array()
        .or_else(|| body["models"].as_array())
        .map_or(0, Vec::len);
    Ok(ApiAuthProbeReport {
        provider,
        endpoint: eff_endpoint.to_string(),
        auth_method,
        ok: true,
        http_status: code,
        model_count,
        refreshed,
        message: if refreshed {
            format!("OK (HTTP {code}, моделей: {model_count}, учётные данные обновлены/ротированы)")
        } else {
            format!("OK (HTTP {code}, моделей: {model_count})")
        },
    })
}

fn is_loopback_host(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Проверяет endpoint: локальный loopback разрешён по `http://`,
/// удалённый хост требует `https://` и явного согласия пользователя (`external_consent == true`).
pub fn validate_api_endpoint(raw_url: &str, external_consent: bool) -> Result<(Url, bool)> {
    let url = Url::parse(raw_url.trim()).context("Некорректный URL провайдера")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Учётные данные в URL запрещены; используйте переменные окружения для ключей");
    }
    let loopback = is_loopback_host(&url);
    if loopback {
        if url.scheme() != "http" {
            bail!("Для loopback-сервера ожидается http://");
        }
    } else {
        if url.scheme() != "https" {
            bail!("Удалённый API разрешён только по HTTPS");
        }
        if !external_consent {
            bail!(
                "Внешний API ({}) заблокирован без явного согласия на передачу контекста workspace",
                url.host_str().unwrap_or("remote")
            );
        }
    }
    Ok((url, !loopback))
}

/// Локальный бэкенд Ollama (`/api/chat` NDJSON, строго loopback).
#[derive(Clone)]
pub struct OllamaBackend {
    endpoint: LocalEndpoint,
    model: String,
    context: u32,
    live_effort: LiveEffortControl,
}

impl OllamaBackend {
    pub fn new(endpoint_url: &str, model: String, context: u32) -> Result<Self> {
        let trimmed = if endpoint_url.trim().is_empty() {
            "http://127.0.0.1:11434/"
        } else {
            endpoint_url.trim()
        };
        let endpoint = LocalEndpoint::parse(trimmed).context(
            "Ollama локальный бэкенд принимает только loopback-адрес http://127.0.0.1:11434 (в облако молча не маршрутизируется)",
        )?;
        Ok(Self {
            endpoint,
            model,
            context: context.max(512),
            live_effort: LiveEffortControl::default(),
        })
    }

    pub fn with_native_effort(self, effort: Option<String>) -> Self {
        let caps = resolve_model_effort_capabilities(ProviderKind::OllamaLocal, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
        self
    }

    pub fn with_live_effort(mut self, control: LiveEffortControl) -> Self {
        self.live_effort = control;
        self
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        let http = api_client()?;
        let resp = http.get(self.endpoint.route("/api/tags")).send().await?;
        if !resp.status().is_success() {
            bail!("Ollama /api/tags: HTTP {}", resp.status().as_u16());
        }
        let body: Value = resp.json().await?;
        let names = body["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["name"].as_str().map(str::to_string))
            .collect();
        Ok(names)
    }
}

fn messages_for_ollama(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let role = m["role"].as_str().unwrap_or("user");
            if role == "assistant"
                && let Some(tcs) = m["tool_calls"].as_array()
            {
                let converted: Vec<Value> = tcs
                    .iter()
                    .map(|tc| {
                        let raw_args = tc["function"]["arguments"].as_str().unwrap_or("{}");
                        let args_obj: Value =
                            serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                        json!({
                            "function": {
                                "name": tc["function"]["name"],
                                "arguments": args_obj,
                            }
                        })
                    })
                    .collect();
                let mut obj = json!({
                    "role": "assistant",
                    "content": m["content"].as_str().unwrap_or(""),
                    "tool_calls": converted,
                });
                if obj["content"].is_null() {
                    obj["content"] = json!("");
                }
                obj
            } else {
                let mut obj = m.clone();
                if obj["content"].is_null() {
                    obj["content"] = json!("");
                }
                obj
            }
        })
        .collect()
}

pub fn vision_capable_model_name(model: &str) -> bool {
    let low = model.to_ascii_lowercase();
    if low.contains("granite") || low.contains("cascade") || low.contains("qwen4-35b-a3b") {
        return false;
    }
    [
        "gpt-4o",
        "gpt-4.1",
        "gpt-5",
        "gpt-6",
        "claude-3",
        "claude-sonnet-4",
        "claude-opus-4",
        "claude-haiku-4",
        "gemini",
        "qwen-vl",
        "qwen2-vl",
        "qwen2.5-vl",
        "qwen3-vl",
        "gemma-3",
        "gemma-4",
        "gemma3",
        "gemma4",
        "llava",
        "pixtral",
        "vision",
        "-vl",
        "muse-glimmer",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

impl AgentModelBackend for OllamaBackend {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::OllamaLocal
    }

    fn model_label(&self) -> &str {
        &self.model
    }

    fn supports_vision(&self) -> bool {
        vision_capable_model_name(&self.model)
    }

    fn set_reasoning_effort(&mut self, effort: Option<String>) {
        let caps = resolve_model_effort_capabilities(ProviderKind::OllamaLocal, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
    }

    fn current_reasoning_effort(&self) -> Option<String> {
        self.live_effort.get()
    }

    fn attach_live_effort(&mut self, control: LiveEffortControl) {
        self.live_effort = control;
    }

    fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
        let mut cloned = self.clone();
        cloned.live_effort = LiveEffortControl::new(self.live_effort.get());
        Some(Box::new(cloned))
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        tools: &'a [Value],
        max_tokens: u32,
        cancel: &'a Cancel,
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
        Box::pin(async move {
            let http = api_client()?;
            let mut ollama_msgs = messages_for_ollama(messages);
            super::vision::encode_user_photos(
                &mut ollama_msgs,
                super::vision::PhotoFormat::Ollama,
            )?;
            if let Some(shot_path) = super::vision::latest_vision_image_path(messages)
                && let Ok((b64, _)) = super::vision::read_image_data_uri(&shot_path)
            {
                ollama_msgs.push(json!({
                    "role": "user",
                    "content": "[KAIC Vision] Актуальный скриншот экрана с координатной сеткой. Используй координаты (x, y) для move_to / click_at.",
                    "images": [b64]
                }));
            }
            let mut body = json!({
                "model": self.model,
                "messages": ollama_msgs,
                "stream": true,
                "options": {
                    "temperature": 0.2,
                    "num_predict": max_tokens,
                    "num_ctx": self.context,
                }
            });
            if !tools.is_empty() {
                body["tools"] = json!(tools);
            }
            if let Some(raw_eff) = self.live_effort.get() {
                let caps =
                    resolve_model_effort_capabilities(ProviderKind::OllamaLocal, &self.model);
                if let Some(validated) = caps.validate(&raw_eff) {
                    body["think"] = json!(validated);
                }
            }

            let operation = async {
                let r = http
                    .post(self.endpoint.route("/api/chat"))
                    .json(&body)
                    .send()
                    .await?;
                if !r.status().is_success() {
                    let code = r.status().as_u16();
                    let detail = r.text().await.unwrap_or_default();
                    bail!(
                        "Ollama /api/chat: HTTP {code}: {}",
                        detail.chars().take(240).collect::<String>()
                    );
                }
                let mut bytes = r.bytes_stream();
                let mut buf = Vec::new();
                let mut out = AgentTurnOutput::default();
                let mut tc_idx = 0usize;
                let mut done = false;

                'stream: while let Some(chunk) = bytes.next().await {
                    let chunk = chunk?;
                    buf.extend_from_slice(&chunk);
                    while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                        let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                        let line = String::from_utf8_lossy(&line_bytes);
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let v: Value = serde_json::from_str(trimmed)
                            .with_context(|| format!("Некорректный NDJSON Ollama: {trimmed}"))?;
                        if let Some(err) = v["error"].as_str() {
                            bail!("Ollama ошибка: {err}");
                        }
                        if let Some(msg) = v.get("message") {
                            if let Some(thinking) = msg["thinking"].as_str()
                                && !thinking.is_empty()
                            {
                                on_event(StreamEvent::Reasoning(thinking.to_string()));
                            }
                            if let Some(txt) = msg["content"].as_str()
                                && !txt.is_empty()
                            {
                                out.text.push_str(txt);
                                on_event(StreamEvent::Text(txt.to_string()));
                            }
                            if let Some(calls) = msg["tool_calls"].as_array() {
                                for c in calls {
                                    let name = c["function"]["name"]
                                        .as_str()
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    if name.is_empty() {
                                        continue;
                                    }
                                    let args_str = match &c["function"]["arguments"] {
                                        Value::String(s) => s.clone(),
                                        other => serde_json::to_string(other)
                                            .unwrap_or_else(|_| "{}".into()),
                                    };
                                    out.tool_calls.push(ToolCall {
                                        id: format!("ollama_call_{tc_idx}"),
                                        name,
                                        arguments: args_str,
                                    });
                                    tc_idx += 1;
                                }
                            }
                        }
                        if v["done"].as_bool() == Some(true) {
                            if let Some(eval_count) = v["eval_count"].as_u64()
                                && let Some(eval_ns) = v["eval_duration"].as_u64()
                                && eval_ns > 0
                            {
                                let secs = eval_ns as f32 / 1_000_000_000.0;
                                let tps = eval_count as f32 / secs.max(0.001);
                                out.timings = Some((eval_count as u32, tps, secs));
                                on_event(StreamEvent::Timings {
                                    tokens: eval_count as u32,
                                    tps,
                                    seconds: secs,
                                });
                            }
                            done = true;
                            on_event(StreamEvent::Done);
                            break 'stream;
                        }
                    }
                }
                if !done {
                    bail!("Поток Ollama оборван до done: true; ответ неполный");
                }
                if out.text.trim().is_empty() && out.tool_calls.is_empty() {
                    bail!("Ollama завершила шаг без текста и без вызовов инструментов");
                }
                Ok(out)
            };

            tokio::select! {
                _ = cancel.cancelled() => bail!("Операция Ollama остановлена пользователем"),
                r = operation => r,
            }
        })
    }
}

/// OpenAI-совместимый SSE бэкенд (локальный endpoint или явно разрешённый HTTPS API).
/// Поддерживает `/v1/chat/completions` и `/v1/responses`, OAuth refresh на `401` и ротацию пула на `429`.
#[derive(Clone)]
pub struct OpenAiCompatBackend {
    base_url: Url,
    model: String,
    auth: ApiAuth,
    wire_protocol: OpenAiWireProtocol,
    external_endpoint: bool,
    effort: ReasoningEffort,
    live_effort: LiveEffortControl,
    openrouter_sort: super::OpenRouterSort,
    go_session: uuid::Uuid,
}

impl OpenAiCompatBackend {
    pub fn new(
        base_url: &str,
        model: String,
        api_key: Option<Secret>,
        external_consent: bool,
    ) -> Result<Self> {
        let (url, external_endpoint) = validate_api_endpoint(base_url, external_consent)?;
        let auth = api_key.map(ApiAuth::StaticApiKey).unwrap_or(ApiAuth::None);
        Ok(Self {
            base_url: url,
            model,
            auth,
            wire_protocol: OpenAiWireProtocol::ChatCompletions,
            external_endpoint,
            effort: ReasoningEffort::Auto,
            live_effort: LiveEffortControl::default(),
            openrouter_sort: super::OpenRouterSort::Auto,
            go_session: uuid::Uuid::new_v4(),
        })
    }

    pub fn with_auth(mut self, auth: ApiAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_wire_protocol(mut self, protocol: OpenAiWireProtocol) -> Self {
        self.wire_protocol = protocol;
        self
    }

    pub fn with_effort(mut self, effort: ReasoningEffort) -> Self {
        self.effort = effort;
        let native = match effort {
            ReasoningEffort::Auto => None,
            other => {
                let caps =
                    resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, &self.model);
                caps.validate(other.id())
            }
        };
        self.live_effort.set(native);
        self
    }

    pub fn with_native_effort(self, effort: Option<String>) -> Self {
        let caps = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
        self
    }

    pub fn with_live_effort(mut self, control: LiveEffortControl) -> Self {
        self.live_effort = control;
        self
    }

    pub fn with_openrouter_sort(mut self, sort: super::OpenRouterSort) -> Self {
        self.openrouter_sort = sort;
        self
    }

    pub fn is_external_endpoint(&self) -> bool {
        self.external_endpoint
    }
}

impl AgentModelBackend for OpenAiCompatBackend {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompat
    }

    fn model_label(&self) -> &str {
        &self.model
    }

    fn supports_vision(&self) -> bool {
        vision_capable_model_name(&self.model)
    }

    fn set_reasoning_effort(&mut self, effort: Option<String>) {
        let caps = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
    }

    fn current_reasoning_effort(&self) -> Option<String> {
        self.live_effort.get()
    }

    fn attach_live_effort(&mut self, control: LiveEffortControl) {
        self.live_effort = control;
    }

    fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
        let mut cloned = self.clone();
        cloned.live_effort = LiveEffortControl::new(self.live_effort.get());
        Some(Box::new(cloned))
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        tools: &'a [Value],
        max_tokens: u32,
        cancel: &'a Cancel,
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
        Box::pin(async move {
            let http = api_client()?;
            let mut vision_msgs = super::vision::prepare_openai_messages_with_vision(messages);
            super::vision::encode_user_photos(
                &mut vision_msgs,
                super::vision::PhotoFormat::OpenAi,
            )?;
            let active_effort = self.live_effort.get().or_else(|| match self.effort {
                ReasoningEffort::Auto => None,
                other => Some(other.id().to_string()),
            });
            let is_openrouter = super::is_openrouter_url(self.base_url.as_str());
            let mut auth = self.auth.clone();
            let protocol = self.wire_protocol;

            let (target, body) = match protocol {
                OpenAiWireProtocol::ChatCompletions => {
                    let mut body = compat::build_openai_compat_body_native(
                        &self.model,
                        &vision_msgs,
                        tools,
                        max_tokens,
                        active_effort.as_deref(),
                    );
                    if is_openrouter
                        && let Some(sort) = self.openrouter_sort.api_value()
                        && let Some(obj) = body.as_object_mut()
                    {
                        obj.insert("provider".into(), json!({ "sort": sort }));
                    }
                    (compat::resolve_openai_chat_url(&self.base_url), body)
                }
                OpenAiWireProtocol::Responses => {
                    let body = build_openai_responses_payload(
                        &self.model,
                        &vision_msgs,
                        tools,
                        max_tokens,
                        active_effort.as_deref(),
                    );
                    (compat::resolve_openai_responses_url(&self.base_url), body)
                }
            };

            let operation = async {
                let is_go = go::pinned(self.base_url.as_str());
                if let ApiAuth::OpenCodeGo(ref dir) = auth {
                    anyhow::ensure!(
                        is_go && target.as_str() == format!("{}/chat/completions", go::BASE),
                        "Go разрешён только на официальном Chat Completions endpoint"
                    );
                    auth = ApiAuth::StaticApiKey(go::checked_key(dir, &self.model).await?);
                } else if is_go {
                    bail!("Подключите Go через kaic subscriptions connect go")
                }
                let (r, _) = send_with_auth_retry(
                    &mut auth,
                    ProviderKind::OpenAiCompat,
                    &self.base_url,
                    |cred| {
                        let mut req = http.post(target.clone()).json(&body);
                        if is_go {
                            req = req
                                .header("User-Agent", go::CLIENT)
                                .header("x-opencode-session", self.go_session.to_string());
                        }
                        if is_openrouter {
                            req = req
                                .header("HTTP-Referer", "https://kaic.space")
                                .header("X-Title", "KAIC");
                        }
                        if let Some((k, _)) = cred
                            && !k.expose().trim().is_empty()
                        {
                            req = req.bearer_auth(k.expose());
                        }
                        req
                    },
                )
                .await?;
                if !r.status().is_success() {
                    let code = r.status().as_u16();
                    if is_go {
                        if code == 429 {
                            return Err(super::subscriptions::GoRateLimit.into());
                        }
                        bail!("OpenCode Go HTTP {code}")
                    }
                    let detail = r.text().await.unwrap_or_default();
                    let label = match protocol {
                        OpenAiWireProtocol::ChatCompletions => "OpenAI-compat API",
                        OpenAiWireProtocol::Responses => "OpenAI Responses API",
                    };
                    bail!(
                        "{label}: HTTP {code}: {}",
                        detail.chars().take(240).collect::<String>()
                    );
                }
                let mut bytes = r.bytes_stream();
                let mut out = AgentTurnOutput::default();
                let mut partial_calls: BTreeMap<usize, ToolCall> = BTreeMap::new();
                match protocol {
                    OpenAiWireProtocol::ChatCompletions => {
                        let mut decoder = SseDecoder::default();
                        let mut done = false;
                        while let Some(chunk) = bytes.next().await {
                            for event in decoder.push(&chunk?)? {
                                match &event {
                                    StreamEvent::Text(s) => out.text.push_str(s),
                                    StreamEvent::ToolCallDelta {
                                        index,
                                        id,
                                        name,
                                        arguments_delta,
                                    } => {
                                        let entry =
                                            partial_calls.entry(*index).or_insert_with(|| {
                                                ToolCall {
                                                    id: format!("call_{index}"),
                                                    name: String::new(),
                                                    arguments: String::new(),
                                                }
                                            });
                                        if let Some(id) = id
                                            && !id.is_empty()
                                        {
                                            entry.id = id.clone();
                                        }
                                        if let Some(name) = name {
                                            entry.name.push_str(name);
                                        }
                                        if let Some(arg) = arguments_delta {
                                            entry.arguments.push_str(arg);
                                        }
                                    }
                                    StreamEvent::Timings {
                                        tokens,
                                        tps,
                                        seconds,
                                    } => out.timings = Some((*tokens, *tps, *seconds)),
                                    StreamEvent::Limit => out.hit_limit = true,
                                    StreamEvent::Done => done = true,
                                    StreamEvent::InferenceStats(_)
                                    | StreamEvent::Reasoning(_)
                                    | StreamEvent::ToolCallsDone => {}
                                }
                                on_event(event);
                            }
                            if done {
                                break;
                            }
                        }
                        decoder.finish()?;
                    }
                    OpenAiWireProtocol::Responses => {
                        let mut raw_bytes: Vec<u8> = Vec::new();
                        let mut done = false;
                        'resp_stream: while let Some(chunk) = bytes.next().await {
                            let chunk = chunk?;
                            for &b in &chunk {
                                if b != b'\r' {
                                    raw_bytes.push(b);
                                }
                            }
                            while let Some(pos) = raw_bytes.windows(2).position(|w| w == b"\n\n") {
                                let block_bytes: Vec<u8> = raw_bytes.drain(..pos + 2).collect();
                                let block = String::from_utf8_lossy(&block_bytes);
                                let mut event_name = "";
                                let mut data_lines: Vec<&str> = Vec::new();
                                for line in block.lines() {
                                    if let Some(ev) = line.strip_prefix("event:").map(str::trim) {
                                        event_name = ev;
                                    } else if let Some(d) =
                                        line.strip_prefix("data:").map(str::trim)
                                    {
                                        data_lines.push(d);
                                    }
                                }
                                if data_lines.is_empty() {
                                    continue;
                                }
                                let data = data_lines.join("\n");
                                if data.is_empty() || data == "[DONE]" {
                                    done = true;
                                    on_event(StreamEvent::Done);
                                    break 'resp_stream;
                                }
                                let v: Value = serde_json::from_str(&data).with_context(|| {
                                    format!(
                                        "Некорректное JSON-событие OpenAI Responses SSE: {}",
                                        data.chars().take(160).collect::<String>()
                                    )
                                })?;
                                let kind = v["type"].as_str().unwrap_or(event_name);
                                match kind {
                                    "response.output_text.delta" => {
                                        if let Some(delta) = v["delta"].as_str()
                                            && !delta.is_empty()
                                        {
                                            out.text.push_str(delta);
                                            on_event(StreamEvent::Text(delta.to_string()));
                                        }
                                    }
                                    "response.reasoning_summary_text.delta"
                                    | "response.reasoning_text.delta" => {
                                        if let Some(delta) = v["delta"].as_str()
                                            && !delta.is_empty()
                                        {
                                            on_event(StreamEvent::Reasoning(delta.to_string()));
                                        }
                                    }
                                    "response.output_item.added" => {
                                        let idx = v["output_index"].as_u64().unwrap_or(0) as usize;
                                        let item = &v["item"];
                                        if item["type"].as_str() == Some("function_call") {
                                            let id = item["call_id"]
                                                .as_str()
                                                .or_else(|| item["id"].as_str())
                                                .unwrap_or("call_0")
                                                .to_string();
                                            let name =
                                                item["name"].as_str().unwrap_or("").to_string();
                                            let args = item["arguments"]
                                                .as_str()
                                                .unwrap_or("")
                                                .to_string();
                                            partial_calls.insert(
                                                idx,
                                                ToolCall {
                                                    id,
                                                    name,
                                                    arguments: args,
                                                },
                                            );
                                        }
                                    }
                                    "response.function_call_arguments.delta" => {
                                        let idx = v["output_index"].as_u64().unwrap_or(0) as usize;
                                        if let Some(delta) = v["delta"].as_str() {
                                            let entry =
                                                partial_calls.entry(idx).or_insert_with(|| {
                                                    ToolCall {
                                                        id: format!("call_{idx}"),
                                                        name: String::new(),
                                                        arguments: String::new(),
                                                    }
                                                });
                                            entry.arguments.push_str(delta);
                                        }
                                    }
                                    "response.completed" => {
                                        if let Some(status) = v["response"]["status"].as_str()
                                            && status == "incomplete"
                                        {
                                            out.hit_limit = true;
                                            on_event(StreamEvent::Limit);
                                        }
                                        done = true;
                                        on_event(StreamEvent::Done);
                                        break 'resp_stream;
                                    }
                                    "response.failed" | "error" => {
                                        let msg = v["error"]["message"]
                                            .as_str()
                                            .or_else(|| v["response"]["error"]["message"].as_str())
                                            .unwrap_or("OpenAI Responses SSE error");
                                        bail!("{msg}");
                                    }
                                    _ => {}
                                }
                            }
                        }
                        if !done {
                            bail!(
                                "Поток OpenAI Responses оборван до response.completed; ответ неполный"
                            );
                        }
                    }
                }
                self.auth = auth;
                out.tool_calls = partial_calls
                    .into_values()
                    .filter(|tc| !tc.name.trim().is_empty())
                    .map(|mut tc| {
                        if tc.arguments.trim().is_empty() {
                            tc.arguments = "{}".into();
                        }
                        tc
                    })
                    .collect();
                if out.text.trim().is_empty() && out.tool_calls.is_empty() {
                    bail!("OpenAI-compat endpoint завершил ответ без текста и tool_calls");
                }
                Ok(out)
            };

            tokio::select! {
                _ = cancel.cancelled() => bail!("Операция OpenAI-compat API остановлена пользователем"),
                r = operation => r,
            }
        })
    }
}

/// Нативный клиент Anthropic `/v1/messages` (SSE + `tool_use` / `tool_result`, `x-api-key` или OAuth `Bearer`).
#[derive(Clone)]
pub struct AnthropicApiBackend {
    base_url: Url,
    model: String,
    auth: ApiAuth,
    live_effort: LiveEffortControl,
}

impl AnthropicApiBackend {
    pub fn new(
        base_url: &str,
        model: String,
        api_key: Secret,
        external_consent: bool,
    ) -> Result<Self> {
        Self::new_with_auth(
            base_url,
            model,
            ApiAuth::StaticApiKey(api_key),
            external_consent,
        )
    }

    pub fn new_with_auth(
        base_url: &str,
        model: String,
        auth: ApiAuth,
        external_consent: bool,
    ) -> Result<Self> {
        let trimmed = if base_url.trim().is_empty() {
            "https://api.anthropic.com"
        } else {
            base_url.trim()
        };
        let (url, _) = validate_api_endpoint(trimmed, external_consent)?;
        if auth.is_empty() {
            bail!(
                "Для Anthropic API требуется ключ (ANTHROPIC_API_KEY / KAIC_ANTHROPIC_API_KEY) или OAuth-токен"
            );
        }
        Ok(Self {
            base_url: url,
            model,
            auth,
            live_effort: LiveEffortControl::default(),
        })
    }

    pub fn with_auth(mut self, auth: ApiAuth) -> Self {
        self.auth = auth;
        self
    }

    pub fn with_native_effort(self, effort: Option<String>) -> Self {
        let caps = resolve_model_effort_capabilities(ProviderKind::AnthropicApi, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
        self
    }

    pub fn with_live_effort(mut self, control: LiveEffortControl) -> Self {
        self.live_effort = control;
        self
    }
}

fn convert_to_anthropic_payload(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    native_effort: Option<&str>,
) -> Value {
    let mut system_parts = Vec::new();
    let mut out_msgs = Vec::new();

    for m in messages {
        let role = m["role"].as_str().unwrap_or("user");
        match role {
            "system" => {
                if let Some(c) = m["content"].as_str()
                    && !c.trim().is_empty()
                {
                    system_parts.push(c.to_string());
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(txt) = m["content"].as_str()
                    && !txt.is_empty()
                {
                    blocks.push(json!({"type": "text", "text": txt}));
                }
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let raw_args = tc["function"]["arguments"].as_str().unwrap_or("{}");
                        let input: Value =
                            serde_json::from_str(raw_args).unwrap_or_else(|_| json!({}));
                        let clean_id = compat::sanitize_anthropic_tool_id(
                            tc["id"].as_str().unwrap_or("toolu_0"),
                        );
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": clean_id,
                            "name": tc["function"]["name"],
                            "input": input,
                        }));
                    }
                }
                if !blocks.is_empty() {
                    out_msgs.push(json!({"role": "assistant", "content": blocks}));
                }
            }
            "tool" => {
                let id = compat::sanitize_anthropic_tool_id(
                    m["tool_call_id"].as_str().unwrap_or("toolu_0"),
                );
                let content = m["content"].as_str().unwrap_or("");
                let block = json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": content,
                });
                if let Some(last) = out_msgs.last_mut()
                    && last["role"].as_str() == Some("user")
                    && last["content"].is_array()
                {
                    last["content"].as_array_mut().unwrap().push(block);
                } else {
                    out_msgs.push(json!({"role": "user", "content": [block]}));
                }
            }
            _ => {
                if m["content"].is_array() {
                    out_msgs.push(json!({"role": "user", "content": m["content"]}));
                    continue;
                }
                let text = m["content"].as_str().unwrap_or("");
                if let Some(last) = out_msgs.last_mut()
                    && last["role"].as_str() == Some("user")
                {
                    if let Some(arr) = last["content"].as_array_mut() {
                        arr.push(json!({"type": "text", "text": text}));
                    } else if let Some(prev) = last["content"].as_str() {
                        last["content"] = json!(format!("{prev}\n\n{text}"));
                    }
                } else {
                    out_msgs.push(json!({"role": "user", "content": text}));
                }
            }
        }
    }

    let anthropic_tools: Vec<Value> = tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            Some(json!({
                "name": f["name"],
                "description": f["description"].as_str().unwrap_or(""),
                "input_schema": f["parameters"],
            }))
        })
        .collect();

    super::vision::append_anthropic_vision_block(&mut out_msgs, messages);

    let mut payload = json!({
        "model": model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": out_msgs,
    });
    if !system_parts.is_empty() {
        payload["system"] = json!(system_parts.join("\n\n"));
    }
    if !anthropic_tools.is_empty() {
        payload["tools"] = json!(anthropic_tools);
    }
    if let Some(raw_eff) = native_effort {
        let caps = resolve_model_effort_capabilities(ProviderKind::AnthropicApi, model);
        if let Some(validated) = caps.validate(raw_eff) {
            payload["output_config"] = json!({ "effort": validated });
        }
    }
    payload
}

impl AgentModelBackend for AnthropicApiBackend {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::AnthropicApi
    }

    fn model_label(&self) -> &str {
        &self.model
    }

    fn supports_vision(&self) -> bool {
        true
    }

    fn set_reasoning_effort(&mut self, effort: Option<String>) {
        let caps = resolve_model_effort_capabilities(ProviderKind::AnthropicApi, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
    }

    fn current_reasoning_effort(&self) -> Option<String> {
        self.live_effort.get()
    }

    fn attach_live_effort(&mut self, control: LiveEffortControl) {
        self.live_effort = control;
    }

    fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
        let mut cloned = self.clone();
        cloned.live_effort = LiveEffortControl::new(self.live_effort.get());
        Some(Box::new(cloned))
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        tools: &'a [Value],
        max_tokens: u32,
        cancel: &'a Cancel,
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
        Box::pin(async move {
            let http = api_client()?;
            let mut vision_msgs = messages.to_vec();
            super::vision::encode_user_photos(
                &mut vision_msgs,
                super::vision::PhotoFormat::Anthropic,
            )?;
            let active_effort = self.live_effort.get();
            let body = convert_to_anthropic_payload(
                &self.model,
                &vision_msgs,
                tools,
                max_tokens,
                active_effort.as_deref(),
            );
            let target = compat::resolve_anthropic_messages_url(&self.base_url);

            let mut auth = self.auth.clone();
            let operation = async {
                let (r, _) = send_with_auth_retry(
                    &mut auth,
                    ProviderKind::AnthropicApi,
                    &self.base_url,
                    |cred| {
                        let mut req = http
                            .post(target.clone())
                            .header("anthropic-version", "2023-06-01")
                            .json(&body);
                        if let Some((secret, is_bearer)) = cred {
                            req = if is_bearer {
                                req.bearer_auth(secret.expose())
                            } else {
                                req.header("x-api-key", secret.expose())
                            };
                        }
                        req
                    },
                )
                .await?;
                self.auth = auth;
                if !r.status().is_success() {
                    let code = r.status().as_u16();
                    let detail = r.text().await.unwrap_or_default();
                    bail!(
                        "Anthropic /v1/messages: HTTP {code}: {}",
                        detail.chars().take(240).collect::<String>()
                    );
                }

                let mut bytes = r.bytes_stream();
                let mut raw_bytes: Vec<u8> = Vec::new();
                let mut out = AgentTurnOutput::default();
                let mut partial_calls: BTreeMap<usize, ToolCall> = BTreeMap::new();

                let mut done = false;
                'stream: while let Some(chunk) = bytes.next().await {
                    let chunk = chunk?;
                    for &b in &chunk {
                        if b != b'\r' {
                            raw_bytes.push(b);
                        }
                    }
                    while let Some(pos) = raw_bytes.windows(2).position(|w| w == b"\n\n") {
                        let block_bytes: Vec<u8> = raw_bytes.drain(..pos + 2).collect();
                        let block = String::from_utf8_lossy(&block_bytes);
                        for line in block.lines() {
                            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                                continue;
                            };
                            if data.is_empty() || data == "[DONE]" {
                                continue;
                            }
                            let v: Value = serde_json::from_str(data).with_context(|| {
                                format!(
                                    "Некорректное JSON-событие Anthropic SSE: {}",
                                    data.chars().take(160).collect::<String>()
                                )
                            })?;
                            match v["type"].as_str().unwrap_or("") {
                                "content_block_start" => {
                                    let idx = v["index"].as_u64().unwrap_or(0) as usize;
                                    let cb = &v["content_block"];
                                    if cb["type"].as_str() == Some("tool_use") {
                                        let id = cb["id"].as_str().unwrap_or("toolu_0").to_string();
                                        let name = cb["name"].as_str().unwrap_or("").to_string();
                                        partial_calls.insert(
                                            idx,
                                            ToolCall {
                                                id,
                                                name,
                                                arguments: String::new(),
                                            },
                                        );
                                    }
                                }
                                "content_block_delta" => {
                                    let idx = v["index"].as_u64().unwrap_or(0) as usize;
                                    let delta = &v["delta"];
                                    match delta["type"].as_str().unwrap_or("") {
                                        "text_delta" => {
                                            if let Some(txt) = delta["text"].as_str() {
                                                out.text.push_str(txt);
                                                on_event(StreamEvent::Text(txt.to_string()));
                                            }
                                        }
                                        "thinking_delta" => {
                                            if let Some(txt) = delta["thinking"].as_str() {
                                                on_event(StreamEvent::Reasoning(txt.to_string()));
                                            }
                                        }
                                        "input_json_delta" => {
                                            if let Some(part) = delta["partial_json"].as_str()
                                                && let Some(tc) = partial_calls.get_mut(&idx)
                                            {
                                                tc.arguments.push_str(part);
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                "message_stop" => {
                                    done = true;
                                    on_event(StreamEvent::Done);
                                    break 'stream;
                                }
                                "error" => {
                                    let msg = v["error"]["message"]
                                        .as_str()
                                        .unwrap_or("Anthropic SSE error");
                                    bail!("{msg}");
                                }
                                _ => {}
                            }
                        }
                    }
                }

                if !done {
                    bail!("Поток Anthropic оборван до message_stop; ответ неполный");
                }
                out.tool_calls = partial_calls
                    .into_values()
                    .filter(|tc| !tc.name.trim().is_empty())
                    .map(|mut tc| {
                        if tc.arguments.trim().is_empty() {
                            tc.arguments = "{}".into();
                        }
                        tc
                    })
                    .collect();
                if out.text.trim().is_empty() && out.tool_calls.is_empty() {
                    bail!("Anthropic API завершил шаг без текста и tool_use");
                }
                Ok(out)
            };

            tokio::select! {
                _ = cancel.cancelled() => bail!("Операция Anthropic API остановлена пользователем"),
                r = operation => r,
            }
        })
    }
}

fn build_openai_responses_payload(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    native_effort: Option<&str>,
) -> Value {
    let mut instructions = Vec::new();
    let mut input = Vec::new();

    for m in messages {
        let role = m["role"].as_str().unwrap_or("user");
        match role {
            "system" => {
                if let Some(txt) = m["content"].as_str()
                    && !txt.trim().is_empty()
                {
                    instructions.push(txt.to_string());
                }
            }
            "assistant" => {
                if let Some(txt) = m["content"].as_str()
                    && !txt.is_empty()
                {
                    input.push(json!({ "role": "assistant", "content": txt }));
                }
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let call_id = tc["id"].as_str().unwrap_or("call_0");
                        let name = tc["function"]["name"].as_str().unwrap_or("");
                        let args = match &tc["function"]["arguments"] {
                            Value::String(s) => s.clone(),
                            other => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                        };
                        if !name.is_empty() {
                            input.push(json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": name,
                                "arguments": args,
                            }));
                        }
                    }
                }
            }
            "tool" => {
                let call_id = m["tool_call_id"].as_str().unwrap_or("call_0");
                let output = match &m["content"] {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
            }
            _ => {
                if let Some(arr) = m["content"].as_array() {
                    let parts: Vec<Value> = arr
                        .iter()
                        .filter_map(|p| match p["type"].as_str() {
                            Some("text") => Some(json!({
                                "type": "input_text",
                                "text": p["text"].as_str().unwrap_or("")
                            })),
                            Some("image_url") => p["image_url"]["url"].as_str().map(|url| {
                                json!({
                                    "type": "input_image",
                                    "image_url": url
                                })
                            }),
                            _ => None,
                        })
                        .collect();
                    if !parts.is_empty() {
                        input.push(json!({ "role": "user", "content": parts }));
                    }
                } else {
                    input.push(json!({
                        "role": "user",
                        "content": m["content"].as_str().unwrap_or("")
                    }));
                }
            }
        }
    }

    let mut payload = json!({
        "model": model,
        "stream": true,
        "max_output_tokens": max_tokens,
        "input": input,
    });
    if !instructions.is_empty() {
        payload["instructions"] = json!(instructions.join("\n\n"));
    }
    let resp_tools: Vec<Value> = tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            Some(json!({
                "type": "function",
                "name": f["name"],
                "description": f["description"].as_str().unwrap_or(""),
                "parameters": f["parameters"],
            }))
        })
        .collect();
    if !resp_tools.is_empty() {
        payload["tools"] = json!(resp_tools);
    }
    if let Some(raw_eff) = native_effort {
        let caps = resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, model);
        if let Some(validated) = caps.validate(raw_eff) {
            payload["reasoning"] = json!({ "effort": validated });
        }
    }
    payload
}

fn sanitize_gemini_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if matches!(k.as_str(), "$schema" | "additionalProperties" | "title") {
                    continue;
                }
                out.insert(k.clone(), sanitize_gemini_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

fn data_uri_to_gemini_inline(uri: &str) -> Option<Value> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, b64) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    Some(json!({
        "inlineData": {
            "mimeType": mime,
            "data": b64,
        }
    }))
}

fn convert_to_gemini_payload(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    native_effort: Option<&str>,
) -> Value {
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();

    for m in messages {
        let role = m["role"].as_str().unwrap_or("user");
        match role {
            "system" => {
                if let Some(txt) = m["content"].as_str()
                    && !txt.trim().is_empty()
                {
                    system_parts.push(json!({ "text": txt }));
                }
            }
            "assistant" => {
                let mut parts: Vec<Value> = Vec::new();
                if let Some(txt) = m["content"].as_str()
                    && !txt.is_empty()
                {
                    parts.push(json!({ "text": txt }));
                }
                if let Some(tcs) = m["tool_calls"].as_array() {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("").trim();
                        if name.is_empty() {
                            continue;
                        }
                        if let Some(id) = tc["id"].as_str() {
                            call_id_to_name.insert(id.to_string(), name.to_string());
                        }
                        let args: Value = match &tc["function"]["arguments"] {
                            Value::String(s) => {
                                serde_json::from_str(s).unwrap_or_else(|_| json!({}))
                            }
                            other => other.clone(),
                        };
                        parts.push(json!({
                            "functionCall": {
                                "name": name,
                                "args": args,
                            }
                        }));
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
            "tool" => {
                let call_id = m["tool_call_id"].as_str().unwrap_or("");
                let name = call_id_to_name
                    .get(call_id)
                    .map(String::as_str)
                    .or_else(|| m["name"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("tool");
                let content_str = match &m["content"] {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                let part = json!({
                    "functionResponse": {
                        "name": name,
                        "response": { "result": content_str }
                    }
                });
                if let Some(last) = contents.last_mut()
                    && last["role"].as_str() == Some("user")
                    && let Some(arr) = last["parts"].as_array_mut()
                {
                    arr.push(part);
                } else {
                    contents.push(json!({ "role": "user", "parts": [part] }));
                }
            }
            _ => {
                let mut parts: Vec<Value> = Vec::new();
                if let Some(arr) = m["content"].as_array() {
                    for p in arr {
                        match p["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = p["text"].as_str()
                                    && !t.is_empty()
                                {
                                    parts.push(json!({ "text": t }));
                                }
                            }
                            Some("image_url") => {
                                if let Some(uri) = p["image_url"]["url"].as_str()
                                    && let Some(inline) = data_uri_to_gemini_inline(uri)
                                {
                                    parts.push(inline);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if let Some(txt) = m["content"].as_str()
                    && !txt.is_empty()
                {
                    parts.push(json!({ "text": txt }));
                }
                if !parts.is_empty() {
                    contents.push(json!({ "role": "user", "parts": parts }));
                }
            }
        }
    }

    if let Some(path) = super::vision::latest_vision_image_path(messages)
        && let Ok((b64, mime)) = super::vision::read_image_data_uri(&path)
    {
        contents.push(json!({
            "role": "user",
            "parts": [
                { "text": "[KAIC Vision] Актуальный скриншот экрана с координатной сеткой." },
                { "inlineData": { "mimeType": mime, "data": b64 } }
            ]
        }));
    }

    let mut gen_cfg = json!({
        "maxOutputTokens": max_tokens,
        "temperature": 0.2,
    });
    if let Some(raw_eff) = native_effort {
        let caps = resolve_model_effort_capabilities(ProviderKind::GeminiApi, model);
        if let Some(validated) = caps.validate(raw_eff) {
            gen_cfg["thinkingConfig"] = json!({ "thinkingLevel": validated });
        }
    }

    let mut payload = json!({
        "contents": contents,
        "generationConfig": gen_cfg,
    });
    if !system_parts.is_empty() {
        payload["systemInstruction"] = json!({ "parts": system_parts });
    }
    let fn_decls: Vec<Value> = tools
        .iter()
        .filter_map(|t| {
            let f = t.get("function")?;
            let mut decl = json!({
                "name": f["name"],
                "description": f["description"].as_str().unwrap_or(""),
            });
            if let Some(params) = f.get("parameters") {
                decl["parameters"] = sanitize_gemini_schema(params);
            }
            Some(decl)
        })
        .collect();
    if !fn_decls.is_empty() {
        payload["tools"] = json!([{ "functionDeclarations": fn_decls }]);
    }
    payload
}

/// Нативный клиент Google Gemini API (`/v1beta/models/{model}:streamGenerateContent?alt=sse`).
/// Передаёт API-ключ строго в заголовке `x-goog-api-key` (никогда не в query URL) или OAuth в `Authorization: Bearer`.
#[derive(Clone)]
pub struct GeminiApiBackend {
    base_url: Url,
    model: String,
    auth: ApiAuth,
    live_effort: LiveEffortControl,
}

impl GeminiApiBackend {
    pub fn new(
        base_url: &str,
        model: String,
        auth: ApiAuth,
        external_consent: bool,
    ) -> Result<Self> {
        let trimmed = if base_url.trim().is_empty() {
            "https://generativelanguage.googleapis.com"
        } else {
            base_url.trim()
        };
        let (url, _) = validate_api_endpoint(trimmed, external_consent)?;
        if auth.is_empty() {
            bail!(
                "Для Google Gemini API требуется GEMINI_API_KEY / GOOGLE_API_KEY или Google OAuth"
            );
        }
        Ok(Self {
            base_url: url,
            model,
            auth,
            live_effort: LiveEffortControl::default(),
        })
    }

    pub fn with_native_effort(self, effort: Option<String>) -> Self {
        let caps = resolve_model_effort_capabilities(ProviderKind::GeminiApi, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
        self
    }

    pub fn with_live_effort(mut self, control: LiveEffortControl) -> Self {
        self.live_effort = control;
        self
    }
}

impl AgentModelBackend for GeminiApiBackend {
    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::GeminiApi
    }

    fn model_label(&self) -> &str {
        &self.model
    }

    fn supports_vision(&self) -> bool {
        true
    }

    fn set_reasoning_effort(&mut self, effort: Option<String>) {
        let caps = resolve_model_effort_capabilities(ProviderKind::GeminiApi, &self.model);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated);
    }

    fn current_reasoning_effort(&self) -> Option<String> {
        self.live_effort.get()
    }

    fn attach_live_effort(&mut self, control: LiveEffortControl) {
        self.live_effort = control;
    }

    fn clone_for_parallel(&self) -> Option<Box<dyn AgentModelBackend>> {
        let mut cloned = self.clone();
        cloned.live_effort = LiveEffortControl::new(self.live_effort.get());
        Some(Box::new(cloned))
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        tools: &'a [Value],
        max_tokens: u32,
        cancel: &'a Cancel,
        on_event: &'a mut dyn FnMut(StreamEvent),
    ) -> Pin<Box<dyn Future<Output = Result<AgentTurnOutput>> + 'a>> {
        Box::pin(async move {
            let http = api_client()?;
            let mut vision_msgs = messages.to_vec();
            super::vision::encode_user_photos(
                &mut vision_msgs,
                super::vision::PhotoFormat::OpenAi,
            )?;
            let active_effort = self.live_effort.get();
            let body = convert_to_gemini_payload(
                &self.model,
                &vision_msgs,
                tools,
                max_tokens,
                active_effort.as_deref(),
            );
            let target = compat::resolve_gemini_stream_url(&self.base_url, &self.model);
            let mut auth = self.auth.clone();
            let started = Instant::now();

            let operation = async {
                let (r, _) = send_with_auth_retry(
                    &mut auth,
                    ProviderKind::GeminiApi,
                    &self.base_url,
                    |cred| {
                        let mut req = http.post(target.clone()).json(&body);
                        if let Some((secret, is_bearer)) = cred {
                            req = if is_bearer {
                                req.bearer_auth(secret.expose())
                            } else {
                                req.header("x-goog-api-key", secret.expose())
                            };
                        }
                        req
                    },
                )
                .await?;
                self.auth = auth;
                if !r.status().is_success() {
                    let code = r.status().as_u16();
                    let detail = r.text().await.unwrap_or_default();
                    bail!(
                        "Gemini API: HTTP {code}: {}",
                        detail.chars().take(240).collect::<String>()
                    );
                }

                let mut bytes = r.bytes_stream();
                let mut raw_bytes: Vec<u8> = Vec::new();
                let mut out = AgentTurnOutput::default();
                let mut call_idx = 0usize;
                let mut finished = false;
                let mut output_tokens: Option<u32> = None;

                while let Some(chunk) = bytes.next().await {
                    let chunk = chunk?;
                    for &b in &chunk {
                        if b != b'\r' {
                            raw_bytes.push(b);
                        }
                    }
                    while let Some(pos) = raw_bytes.windows(2).position(|w| w == b"\n\n") {
                        let block_bytes: Vec<u8> = raw_bytes.drain(..pos + 2).collect();
                        let block = String::from_utf8_lossy(&block_bytes);
                        for line in block.lines() {
                            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                                continue;
                            };
                            if data.is_empty() || data == "[DONE]" {
                                continue;
                            }
                            let v: Value = serde_json::from_str(data).with_context(|| {
                                format!(
                                    "Некорректное JSON-событие Gemini SSE: {}",
                                    data.chars().take(160).collect::<String>()
                                )
                            })?;
                            if let Some(err) = v.get("error") {
                                let msg = err["message"].as_str().unwrap_or("Gemini SSE error");
                                bail!("{msg}");
                            }
                            if let Some(cand) = v["candidates"].as_array().and_then(|a| a.first()) {
                                if let Some(parts) = cand["content"]["parts"].as_array() {
                                    for part in parts {
                                        if part["thought"].as_bool() == Some(true)
                                            && let Some(txt) = part["text"].as_str()
                                            && !txt.is_empty()
                                        {
                                            on_event(StreamEvent::Reasoning(txt.to_string()));
                                        } else if let Some(txt) = part["text"].as_str()
                                            && !txt.is_empty()
                                        {
                                            out.text.push_str(txt);
                                            on_event(StreamEvent::Text(txt.to_string()));
                                        }
                                        if let Some(fc) = part.get("functionCall")
                                            && let Some(name) = fc["name"]
                                                .as_str()
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                        {
                                            let id = fc["id"]
                                                .as_str()
                                                .filter(|s| !s.is_empty())
                                                .map(str::to_string)
                                                .unwrap_or_else(|| {
                                                    let s = format!("gemini_call_{call_idx}");
                                                    call_idx += 1;
                                                    s
                                                });
                                            let args_str = serde_json::to_string(
                                                fc.get("args").unwrap_or(&json!({})),
                                            )
                                            .unwrap_or_else(|_| "{}".into());
                                            out.tool_calls.push(ToolCall {
                                                id,
                                                name: name.to_string(),
                                                arguments: args_str,
                                            });
                                        }
                                    }
                                }
                                if let Some(reason) = cand["finishReason"].as_str() {
                                    if reason == "MAX_TOKENS" {
                                        out.hit_limit = true;
                                        on_event(StreamEvent::Limit);
                                    }
                                    finished = true;
                                }
                            }
                            if let Some(tok_cnt) =
                                v["usageMetadata"]["candidatesTokenCount"].as_u64()
                            {
                                output_tokens = u32::try_from(tok_cnt).ok();
                            }
                        }
                    }
                }

                if let Some(tokens) = output_tokens
                    && tokens > 0
                {
                    let secs = started.elapsed().as_secs_f32().max(0.001);
                    let tps = tokens as f32 / secs;
                    out.timings = Some((tokens, tps, secs));
                    on_event(StreamEvent::Timings {
                        tokens,
                        tps,
                        seconds: secs,
                    });
                }
                if !finished && out.text.trim().is_empty() && out.tool_calls.is_empty() {
                    bail!("Поток Gemini API оборван без ответа и без finishReason");
                }
                if out.text.trim().is_empty() && out.tool_calls.is_empty() {
                    bail!("Gemini API завершил шаг без текста и functionCall");
                }
                on_event(StreamEvent::Done);
                Ok(out)
            };

            tokio::select! {
                _ = cancel.cancelled() => bail!("Операция Gemini API остановлена пользователем"),
                r = operation => r,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn capture_loopback_http_requests(
        response_body: &'static str,
        count: usize,
    ) -> (u16, tokio::task::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            let mut bodies = Vec::with_capacity(count);
            for _ in 0..count {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end;
                loop {
                    let n = sock.read(&mut chunk).await.expect("read");
                    assert!(n > 0);
                    raw.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw[..header_end]);
                let content_len = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            v.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = sock.read(&mut chunk).await.expect("read body");
                    assert!(n > 0);
                    raw.extend_from_slice(&chunk[..n]);
                }
                let req_json: Value =
                    serde_json::from_slice(&raw[header_end..header_end + content_len])
                        .expect("json request");
                bodies.push(req_json);

                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
                let _ = sock.shutdown().await;
            }
            bodies
        });
        (port, handle)
    }

    #[tokio::test]
    async fn openai_compat_sends_live_updated_native_effort_and_omits_unsupported() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let (port, server) = capture_loopback_http_requests(sse, 2).await;
        let url = format!("http://127.0.0.1:{port}");
        let cancel = Cancel::default();
        let msgs = vec![json!({"role": "user", "content": "hi"})];

        let control = LiveEffortControl::new(Some("low".to_string()));
        let mut backend = OpenAiCompatBackend::new(
            &url,
            "o3".to_string(),
            Some(Secret::new("test-key".to_string())),
            false,
        )
        .expect("backend")
        .with_live_effort(control.clone());
        let mut sink = |_e: StreamEvent| {};
        backend
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("turn 1");

        // Меняем уровень прямо во время работы — следующий запрос подхватит без потери сессии.
        control.set(Some("high".to_string()));
        backend
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("turn 2");

        let captured = server.await.expect("server");
        assert_eq!(captured[0]["reasoning_effort"], "low");
        assert_eq!(captured[1]["reasoning_effort"], "high");

        // Для неподдерживаемой модели xhigh не должен отправляться/маппиться.
        let sse_plain = sse;
        let (port2, server2) = capture_loopback_http_requests(sse_plain, 1).await;
        let url2 = format!("http://127.0.0.1:{port2}");
        let mut unsupported_backend = OpenAiCompatBackend::new(
            &url2,
            "gpt-4o".to_string(),
            Some(Secret::new("test-key".to_string())),
            false,
        )
        .expect("backend 2");
        unsupported_backend.set_reasoning_effort(Some("xhigh".to_string()));
        unsupported_backend
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("turn unsupported");
        let cap2 = server2.await.expect("server2");
        assert!(cap2[0].get("reasoning_effort").is_none());
    }

    #[tokio::test]
    async fn anthropic_api_sends_native_output_config_effort_and_live_updates() {
        let sse = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let (port, server) = capture_loopback_http_requests(sse, 2).await;
        let url = format!("http://127.0.0.1:{port}");
        let cancel = Cancel::default();
        let msgs = vec![json!({"role": "user", "content": "hi"})];

        let mut backend = AnthropicApiBackend::new(
            &url,
            "claude-opus-4-6".to_string(),
            Secret::new("sk-ant-test".to_string()),
            false,
        )
        .expect("anthropic backend")
        .with_native_effort(Some("max".to_string()));
        let mut sink = |_e: StreamEvent| {};
        backend
            .turn(&msgs, &[], 128, &cancel, &mut sink)
            .await
            .expect("turn 1");

        backend.set_reasoning_effort(Some("low".to_string()));
        backend
            .turn(&msgs, &[], 128, &cancel, &mut sink)
            .await
            .expect("turn 2");

        let captured = server.await.expect("server");
        assert_eq!(captured[0]["output_config"]["effort"], "max");
        assert_eq!(captured[1]["output_config"]["effort"], "low");
    }

    #[tokio::test]
    async fn anthropic_malformed_sse_event_is_reported_not_silently_skipped() {
        let sse = concat!(
            "event: content_block_delta\ndata: {not valid json}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let (port, server) = capture_loopback_http_requests(sse, 1).await;
        let url = format!("http://127.0.0.1:{port}");
        let cancel = Cancel::default();
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let mut backend = AnthropicApiBackend::new(
            &url,
            "claude-opus-4-6".to_string(),
            Secret::new("sk-ant-test".to_string()),
            false,
        )
        .expect("anthropic backend");
        let mut sink = |_e: StreamEvent| {};
        let err = backend
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect_err("malformed SSE event must not be skipped silently");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("Некорректное JSON-событие Anthropic SSE"),
            "msg={msg}"
        );
        let _ = server.await.expect("server");
    }

    async fn read_raw_http_req(sock: &mut tokio::net::TcpStream) -> (String, String) {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end;
        loop {
            let n = sock.read(&mut chunk).await.expect("read");
            assert!(n > 0);
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = pos + 4;
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
        let content_len = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_len {
            let n = sock.read(&mut chunk).await.expect("read body");
            assert!(n > 0);
            raw.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&raw[header_end..header_end + content_len]).into_owned();
        (head, body)
    }

    async fn write_raw_http_resp(
        sock: &mut tokio::net::TcpStream,
        status: &str,
        content_type: &str,
        body: &str,
    ) {
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await.expect("write");
        let _ = sock.shutdown().await;
    }

    fn future_epoch(secs_ahead: u64) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + secs_ahead
    }

    #[tokio::test]
    async fn openai_compat_oauth_refreshes_once_on_401() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        oauth::save_oauth_client_config(
            dir.path(),
            &oauth::OAuthClientConfig {
                provider_id: "oa-test".into(),
                client_id: "cid".into(),
                client_secret: None,
                authorize_url: format!("{base}/auth"),
                token_url: format!("{base}/token"),
                device_authorization_url: None,
                scopes: vec![],
                api_kind: ProviderKind::OpenAiCompat,
                api_endpoint: format!("{base}/v1"),
                issuer_url: None,
                use_basic_auth: false,
            },
        )
        .unwrap();
        oauth::save_oauth_token(
            dir.path(),
            &oauth::StoredOAuthToken {
                provider_id: "oa-test".into(),
                access_token: "stale-tok".into(),
                refresh_token: Some("rt-1".into()),
                token_type: "Bearer".into(),
                scope: None,
                expires_at_epoch_secs: Some(future_epoch(3600)),
                id_token: None,
                api_kind: ProviderKind::OpenAiCompat,
                api_endpoint: format!("{base}/v1"),
                obtained_at_epoch_secs: future_epoch(0),
            },
        )
        .unwrap();

        assert!(
            resolve_api_auth(
                ProviderKind::OpenAiCompat,
                "https://different.invalid/v1",
                Some("oa-test"),
                Some(dir.path())
            )
            .is_none()
        );
        assert!(
            resolve_api_auth(
                ProviderKind::AnthropicApi,
                &format!("{base}/v1"),
                Some("oa-test"),
                Some(dir.path())
            )
            .is_none()
        );

        let srv = tokio::spawn(async move {
            // 1) chat request with stale token -> 401
            let (mut s, _) = listener.accept().await.unwrap();
            let (h1, _) = read_raw_http_req(&mut s).await;
            assert!(
                h1.to_ascii_lowercase()
                    .contains("authorization: bearer stale-tok")
            );
            write_raw_http_resp(
                &mut s,
                "401 Unauthorized",
                "application/json",
                r#"{"error":"expired"}"#,
            )
            .await;
            // 2) refresh token request
            let (mut s, _) = listener.accept().await.unwrap();
            let (h2, b2) = read_raw_http_req(&mut s).await;
            assert!(h2.starts_with("POST /token "));
            assert!(b2.contains("refresh_token=rt-1"));
            write_raw_http_resp(
                &mut s,
                "200 OK",
                "application/json",
                r#"{"access_token":"fresh-tok","refresh_token":"rt-2","expires_in":3600}"#,
            )
            .await;
            // 3) retried chat request with fresh token -> 200 SSE
            let (mut s, _) = listener.accept().await.unwrap();
            let (h3, _) = read_raw_http_req(&mut s).await;
            assert!(
                h3.to_ascii_lowercase()
                    .contains("authorization: bearer fresh-tok")
            );
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"refreshed\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write_raw_http_resp(&mut s, "200 OK", "text/event-stream", sse).await;
        });

        let auth = resolve_api_auth(
            ProviderKind::OpenAiCompat,
            &format!("{base}/v1"),
            Some("oa-test"),
            Some(dir.path()),
        );
        let mut backend =
            OpenAiCompatBackend::new(&format!("{base}/v1"), "gpt-4o".into(), None, false)
                .unwrap()
                .with_auth(auth);
        let mut sink = |_e: StreamEvent| {};
        let out = backend
            .turn(
                &[json!({"role":"user","content":"hi"})],
                &[],
                64,
                &Cancel::default(),
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(out.text, "refreshed");
        assert_eq!(
            oauth::load_oauth_token(dir.path(), "oa-test")
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("rt-2")
        );
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn openai_compat_pooled_keys_fail_over_on_429() {
        let dir = tempfile::tempdir().unwrap();
        super::super::cloud_providers::set_dotenv_key(
            dir.path(),
            "KAIC_TEST_POOL_VAR",
            "key-slot-0",
        )
        .unwrap();
        super::super::cloud_providers::set_dotenv_key(
            dir.path(),
            "KAIC_TEST_POOL_VAR_POOL_1",
            "key-slot-1",
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}/v1");

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (h1, _) = read_raw_http_req(&mut s).await;
            assert!(h1.to_ascii_lowercase().contains("bearer key-slot-0"));
            write_raw_http_resp(
                &mut s,
                "429 Too Many Requests",
                "application/json",
                r#"{"error":"rate"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h2, _) = read_raw_http_req(&mut s).await;
            assert!(h2.to_ascii_lowercase().contains("bearer key-slot-1"));
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"failover-ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
            write_raw_http_resp(&mut s, "200 OK", "text/event-stream", sse).await;
        });

        let auth = ApiAuth::PooledApiKeys {
            provider: ProviderKind::OpenAiCompat,
            endpoint: base.clone(),
            env_var: "KAIC_TEST_POOL_VAR".into(),
            data_dir: Some(dir.path().to_path_buf()),
            current_key: Secret::new("key-slot-0".into()),
            slot_index: 0,
        };
        let mut backend = OpenAiCompatBackend::new(&base, "gpt-4o".into(), None, false)
            .unwrap()
            .with_auth(auth);
        let mut sink = |_e: StreamEvent| {};
        let out = backend
            .turn(
                &[json!({"role":"user","content":"hi"})],
                &[],
                64,
                &Cancel::default(),
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(out.text, "failover-ok");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn openai_responses_api_streams_text_reasoning_and_tool_call() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}/v1");

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, body) = read_raw_http_req(&mut s).await;
            assert!(head.starts_with("POST /v1/responses "));
            let parsed: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(parsed["model"], "o3");
            assert_eq!(parsed["reasoning"]["effort"], "high");
            assert_eq!(parsed["instructions"], "Be concise");
            let sse = concat!(
                "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking...\"}\n\n",
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello \"}\n\n",
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"world\"}\n\n",
                "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_abc\",\"name\":\"read_file\",\"arguments\":\"\"}}\n\n",
                "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}\n\n",
                "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            );
            write_raw_http_resp(&mut s, "200 OK", "text/event-stream", sse).await;
        });

        let mut backend = OpenAiCompatBackend::new(
            &base,
            "o3".into(),
            Some(Secret::new("sk-test".into())),
            false,
        )
        .unwrap()
        .with_wire_protocol(OpenAiWireProtocol::Responses)
        .with_native_effort(Some("high".into()));

        let mut reasoning = String::new();
        let mut sink = |e: StreamEvent| {
            if let StreamEvent::Reasoning(r) = e {
                reasoning.push_str(&r);
            }
        };
        let msgs = vec![
            json!({"role":"system","content":"Be concise"}),
            json!({"role":"user","content":"read a.rs"}),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"read_file","description":"read","parameters":{"type":"object"}}}),
        ];
        let out = backend
            .turn(&msgs, &tools, 128, &Cancel::default(), &mut sink)
            .await
            .unwrap();
        assert_eq!(out.text, "Hello world");
        assert_eq!(reasoning, "thinking...");
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].id, "call_abc");
        assert_eq!(out.tool_calls[0].name, "read_file");
        assert_eq!(out.tool_calls[0].arguments, r#"{"path":"a.rs"}"#);
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn anthropic_oauth_uses_bearer_and_refreshes_once_on_401() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        oauth::save_oauth_client_config(
            dir.path(),
            &oauth::OAuthClientConfig {
                provider_id: "ant-oauth".into(),
                client_id: "cid".into(),
                client_secret: None,
                authorize_url: format!("{base}/auth"),
                token_url: format!("{base}/token"),
                device_authorization_url: None,
                scopes: vec![],
                api_kind: ProviderKind::AnthropicApi,
                api_endpoint: base.clone(),
                issuer_url: None,
                use_basic_auth: false,
            },
        )
        .unwrap();
        oauth::save_oauth_token(
            dir.path(),
            &oauth::StoredOAuthToken {
                provider_id: "ant-oauth".into(),
                access_token: "ant-stale".into(),
                refresh_token: Some("ant-rt".into()),
                token_type: "Bearer".into(),
                scope: None,
                expires_at_epoch_secs: Some(future_epoch(3600)),
                id_token: None,
                api_kind: ProviderKind::AnthropicApi,
                api_endpoint: base.clone(),
                obtained_at_epoch_secs: future_epoch(0),
            },
        )
        .unwrap();

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (h1, _) = read_raw_http_req(&mut s).await;
            let low1 = h1.to_ascii_lowercase();
            assert!(low1.contains("authorization: bearer ant-stale"));
            assert!(!low1.contains("x-api-key:"));
            write_raw_http_resp(
                &mut s,
                "401 Unauthorized",
                "application/json",
                r#"{"error":"expired"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_raw_http_req(&mut s).await;
            write_raw_http_resp(
                &mut s,
                "200 OK",
                "application/json",
                r#"{"access_token":"ant-fresh","refresh_token":"ant-rt2","expires_in":3600}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h3, _) = read_raw_http_req(&mut s).await;
            assert!(
                h3.to_ascii_lowercase()
                    .contains("authorization: bearer ant-fresh")
            );
            let sse = concat!(
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ant-ok\"}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            );
            write_raw_http_resp(&mut s, "200 OK", "text/event-stream", sse).await;
        });

        let auth = resolve_api_auth(
            ProviderKind::AnthropicApi,
            &base,
            Some("ant-oauth"),
            Some(dir.path()),
        );
        let mut backend =
            AnthropicApiBackend::new_with_auth(&base, "claude-opus-4-6".into(), auth, false)
                .unwrap();
        let mut sink = |_e: StreamEvent| {};
        let out = backend
            .turn(
                &[json!({"role":"user","content":"hi"})],
                &[],
                64,
                &Cancel::default(),
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(out.text, "ant-ok");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn gemini_native_streams_text_thought_tool_call_and_uses_header_not_query() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (head, body) = read_raw_http_req(&mut s).await;
            assert!(
                head.starts_with("POST /v1beta/models/gemini-3-pro:streamGenerateContent?alt=sse ")
            );
            assert!(!head.contains("key="), "API key must NEVER be in URL query");
            assert!(
                head.to_ascii_lowercase()
                    .contains("x-goog-api-key: gem-secret-key")
            );
            let parsed: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                parsed["generationConfig"]["thinkingConfig"]["thinkingLevel"],
                "high"
            );
            assert_eq!(
                parsed["systemInstruction"]["parts"][0]["text"],
                "sys prompt"
            );
            let sse = concat!(
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hmm\",\"thought\":true}]}}]}\n\n",
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Answer\"},{\"functionCall\":{\"name\":\"list_files\",\"args\":{\"path\":\".\"}}}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"candidatesTokenCount\":12}}\n\n",
            );
            write_raw_http_resp(&mut s, "200 OK", "text/event-stream", sse).await;
        });

        let mut backend = GeminiApiBackend::new(
            &base,
            "gemini-3-pro".into(),
            ApiAuth::StaticApiKey(Secret::new("gem-secret-key".into())),
            false,
        )
        .unwrap()
        .with_native_effort(Some("high".into()));
        let mut thoughts = String::new();
        let mut sink = |e: StreamEvent| {
            if let StreamEvent::Reasoning(t) = e {
                thoughts.push_str(&t);
            }
        };
        let msgs = vec![
            json!({"role":"system","content":"sys prompt"}),
            json!({"role":"user","content":"list"}),
        ];
        let tools = vec![
            json!({"type":"function","function":{"name":"list_files","description":"ls","parameters":{"type":"object","$schema":"http://json-schema.org/draft-07/schema#","properties":{"path":{"type":"string"}}}}}),
        ];
        let out = backend
            .turn(&msgs, &tools, 128, &Cancel::default(), &mut sink)
            .await
            .unwrap();
        assert_eq!(thoughts, "hmm");
        assert_eq!(out.text, "Answer");
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "list_files");
        assert_eq!(out.tool_calls[0].arguments, r#"{"path":"."}"#);
        assert_eq!(out.timings.map(|t| t.0), Some(12));
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn gemini_native_oauth_uses_bearer_and_refreshes_once_on_401() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        oauth::save_oauth_client_config(
            dir.path(),
            &oauth::OAuthClientConfig {
                provider_id: "google".into(),
                client_id: "goog-cid".into(),
                client_secret: None,
                authorize_url: format!("{base}/auth"),
                token_url: format!("{base}/token"),
                device_authorization_url: None,
                scopes: vec![],
                api_kind: ProviderKind::GeminiApi,
                api_endpoint: base.clone(),
                issuer_url: None,
                use_basic_auth: false,
            },
        )
        .unwrap();
        oauth::save_oauth_token(
            dir.path(),
            &oauth::StoredOAuthToken {
                provider_id: "google".into(),
                access_token: "g-stale".into(),
                refresh_token: Some("g-rt".into()),
                token_type: "Bearer".into(),
                scope: None,
                expires_at_epoch_secs: Some(future_epoch(3600)),
                id_token: None,
                api_kind: ProviderKind::GeminiApi,
                api_endpoint: base.clone(),
                obtained_at_epoch_secs: future_epoch(0),
            },
        )
        .unwrap();

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (h1, _) = read_raw_http_req(&mut s).await;
            assert!(
                h1.to_ascii_lowercase()
                    .contains("authorization: bearer g-stale")
            );
            assert!(!h1.to_ascii_lowercase().contains("x-goog-api-key:"));
            write_raw_http_resp(
                &mut s,
                "401 Unauthorized",
                "application/json",
                r#"{"error":"expired"}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let _ = read_raw_http_req(&mut s).await;
            write_raw_http_resp(
                &mut s,
                "200 OK",
                "application/json",
                r#"{"access_token":"g-fresh","refresh_token":"g-rt2","expires_in":3600}"#,
            )
            .await;

            let (mut s, _) = listener.accept().await.unwrap();
            let (h3, _) = read_raw_http_req(&mut s).await;
            assert!(
                h3.to_ascii_lowercase()
                    .contains("authorization: bearer g-fresh")
            );
            let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"gem-ok\"}]},\"finishReason\":\"STOP\"}]}\n\n";
            write_raw_http_resp(&mut s, "200 OK", "text/event-stream", sse).await;
        });

        let auth = resolve_api_auth(ProviderKind::GeminiApi, &base, None, Some(dir.path()));
        let mut backend = GeminiApiBackend::new(&base, "gemini-3-pro".into(), auth, false).unwrap();
        let mut sink = |_e: StreamEvent| {};
        let out = backend
            .turn(
                &[json!({"role":"user","content":"hi"})],
                &[],
                64,
                &Cancel::default(),
                &mut sink,
            )
            .await
            .unwrap();
        assert_eq!(out.text, "gem-ok");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn probe_api_backend_auth_reports_status_without_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        oauth::save_oauth_client_config(
            dir.path(),
            &oauth::OAuthClientConfig {
                provider_id: "probe-gem".into(),
                client_id: "cid".into(),
                client_secret: None,
                authorize_url: format!("{base}/auth"),
                token_url: format!("{base}/token"),
                device_authorization_url: None,
                scopes: vec![],
                api_kind: ProviderKind::GeminiApi,
                api_endpoint: base.clone(),
                issuer_url: None,
                use_basic_auth: false,
            },
        )
        .unwrap();
        oauth::save_oauth_token(
            dir.path(),
            &oauth::StoredOAuthToken {
                provider_id: "probe-gem".into(),
                access_token: "super-secret-probe-tok".into(),
                refresh_token: None,
                token_type: "Bearer".into(),
                scope: None,
                expires_at_epoch_secs: Some(future_epoch(3600)),
                id_token: None,
                api_kind: ProviderKind::GeminiApi,
                api_endpoint: base.clone(),
                obtained_at_epoch_secs: future_epoch(0),
            },
        )
        .unwrap();

        let srv = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let (h, _) = read_raw_http_req(&mut s).await;
            assert!(h.starts_with("GET /v1beta/models "));
            assert!(
                h.to_ascii_lowercase()
                    .contains("bearer super-secret-probe-tok")
            );
            write_raw_http_resp(
                &mut s,
                "200 OK",
                "application/json",
                r#"{"models":[{"name":"models/gemini-3-pro"},{"name":"models/gemini-2.5-flash"}]}"#,
            )
            .await;
        });

        let rep = probe_api_backend_auth(
            ProviderKind::GeminiApi,
            &base,
            Some("probe-gem"),
            Some(dir.path()),
            false,
        )
        .await
        .unwrap();
        assert!(rep.ok);
        assert_eq!(rep.http_status, 200);
        assert_eq!(rep.model_count, 2);
        assert_eq!(rep.auth_method, "oauth");
        let rep_json = serde_json::to_string(&rep).unwrap();
        assert!(!rep_json.contains("super-secret-probe-tok"));
        srv.await.unwrap();
    }
}
