//! Матрица совместимости семейств моделей (`Claude`, `Gemini`, `ChatGPT/OpenAI`, `Qwen`,
//! `Kimi`, `DeepSeek`, `Mistral`, `Grok`, `Gemma`, `Granite`, `GLM`, `Llama`) с нативным
//! и динамическим режимами KAIC.
//!
//! Гарантирует:
//! - корректную сборку URL endpoint без двойного `/v1/v1` (Gemini, DeepSeek, Kimi, Grok, Mistral, Qwen);
//! - корректные параметры запроса (`max_completion_tokens` vs `max_tokens`, `temperature`, `reasoning_effort`);
//! - детерминированную нормализацию `tool_call_id` (9-символьные алфавитно-цифровые ID для Mistral,
//!   безопасные ID для Anthropic) и слияние соседних `user`-сообщений для Anthropic;
//! - единую работу простого и динамического режимов (виртуальный курсор и клавиатура `AgentSeat`).

use super::{ProviderKind, ReasoningEffort};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ModelFamily {
    Claude,
    Gemini,
    OpenAi,
    Qwen,
    Kimi,
    DeepSeek,
    Mistral,
    Grok,
    Groq,
    Gemma,
    Granite,
    Glm,
    Llama,
    Klinker,
    Generic,
}

impl ModelFamily {
    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Gemini => "Gemini",
            Self::OpenAi => "ChatGPT / OpenAI",
            Self::Qwen => "Qwen",
            Self::Kimi => "Kimi",
            Self::DeepSeek => "DeepSeek",
            Self::Mistral => "Mistral / Devstral",
            Self::Grok => "Grok",
            Self::Groq => "Groq",
            Self::Gemma => "Gemma",
            Self::Granite => "IBM Granite",
            Self::Glm => "GLM",
            Self::Llama => "Llama",
            Self::Klinker => "Klinker (KTP-1)",
            Self::Generic => "OpenAI-compatible",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelCompatProfile {
    pub family: ModelFamily,
    /// Новые reasoning-модели OpenAI (`gpt-5*`, `gpt-6*`, `o1*`, `o3*`, `o4*`) требуют `max_completion_tokens`.
    pub uses_max_completion_tokens: bool,
    /// Модели, отклоняющие кастомный `temperature` (o-серия OpenAI, thinking-варианты Kimi).
    pub omit_temperature: bool,
    /// Поддержка `reasoning_effort` в `/chat/completions`.
    pub supports_reasoning_effort: bool,
    /// Mistral требует ровно 9 символов `[A-Za-z0-9]{9}` в `tool_call_id`.
    pub strict_nine_char_tool_ids: bool,
    /// Семейство может возвращать `reasoning_content` / `<think>` в ходе агентного цикла.
    pub emits_reasoning_stream: bool,
}

pub fn detect_model_family(model_name: &str, provider: ProviderKind) -> ModelFamily {
    let m = model_name.to_ascii_lowercase();
    if m.contains("klinker") || m.contains("klnker") || m.contains("kirpich-space") {
        ModelFamily::Klinker
    } else if m.contains("claude")
        || m.contains("opus")
        || m.contains("sonnet")
        || m.contains("haiku")
        || m.contains("fable")
    {
        ModelFamily::Claude
    } else if m.contains("gemini") {
        ModelFamily::Gemini
    } else if m.contains("gemma") {
        ModelFamily::Gemma
    } else if m.contains("groq") || m.contains("compound-beta") {
        ModelFamily::Groq
    } else if m.contains("gpt-")
        || m.contains("chatgpt")
        || m.contains("codex")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
    {
        ModelFamily::OpenAi
    } else if m.contains("qwen") || m.contains("qwq") {
        ModelFamily::Qwen
    } else if m.contains("kimi") || m.contains("moonshot") {
        ModelFamily::Kimi
    } else if m.contains("deepseek") {
        ModelFamily::DeepSeek
    } else if m.contains("mistral")
        || m.contains("ministral")
        || m.contains("devstral")
        || m.contains("codestral")
        || m.contains("mixtral")
        || m.contains("pixtral")
    {
        ModelFamily::Mistral
    } else if m.contains("grok") || m.contains("xai") {
        ModelFamily::Grok
    } else if m.contains("granite") || m.contains("ibm") {
        ModelFamily::Granite
    } else if m.contains("glm") {
        ModelFamily::Glm
    } else if m.contains("llama")
        || m.contains("hermes")
        || m.contains("jamba")
        || m.contains("nemotron")
    {
        ModelFamily::Llama
    } else {
        match provider {
            ProviderKind::AnthropicApi | ProviderKind::ClaudeCli => ModelFamily::Claude,
            ProviderKind::CodexCli => ModelFamily::OpenAi,
            ProviderKind::GeminiApi | ProviderKind::AgyCli => ModelFamily::Gemini,
            _ => ModelFamily::Generic,
        }
    }
}

pub fn profile_for(model_name: &str, provider: ProviderKind) -> ModelCompatProfile {
    let family = detect_model_family(model_name, provider);
    let m = model_name.to_ascii_lowercase();

    let is_openai_reasoning = family == ModelFamily::OpenAi
        && (m.starts_with("o1")
            || m.starts_with("o3")
            || m.starts_with("o4")
            || m.contains("/o1")
            || m.contains("/o3")
            || m.contains("/o4"));
    let is_openai_nextgen = family == ModelFamily::OpenAi
        && (m.contains("gpt-5") || m.contains("gpt-6") || is_openai_reasoning);
    let is_kimi_thinking =
        family == ModelFamily::Kimi && (m.contains("k2.5") || m.contains("thinking"));

    ModelCompatProfile {
        family,
        uses_max_completion_tokens: is_openai_nextgen && !m.contains("gpt-oss"),
        omit_temperature: is_openai_reasoning || is_kimi_thinking,
        supports_reasoning_effort: is_openai_nextgen
            || (family == ModelFamily::Grok && (m.contains("grok-3-mini") || m.contains("grok-4")))
            || (family == ModelFamily::Gemini
                && (m.contains("2.5") || m.contains("gemini-3") || m.contains("gemini-4"))),
        strict_nine_char_tool_ids: family == ModelFamily::Mistral,
        emits_reasoning_stream: matches!(
            family,
            ModelFamily::DeepSeek
                | ModelFamily::Kimi
                | ModelFamily::Qwen
                | ModelFamily::Grok
                | ModelFamily::Gemini
                | ModelFamily::Claude
                | ModelFamily::OpenAi
        ),
    }
}

/// Нормализует URL для OpenAI-совместимого `/chat/completions`, не дублируя `/v1`
/// для Gemini (`/v1beta/openai`), Groq (`/openai/v1`), DeepSeek/Kimi/Grok/Mistral (`/v1`),
/// Qwen (`/compatible-mode/v1`).
pub fn resolve_openai_chat_url(base: &Url) -> Url {
    let mut u = base.clone();
    let trimmed = u.path().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        return u;
    }
    let host_is_groq = u
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("api.groq.com"));
    let next_path = if host_is_groq && trimmed == "/openai" {
        "/openai/v1/chat/completions".to_string()
    } else if trimmed.ends_with("/v1")
        || trimmed.ends_with("/openai")
        || trimmed.ends_with("/v1beta/openai")
        || trimmed.ends_with("/endpoints/openapi")
    {
        format!("{trimmed}/chat/completions")
    } else if trimmed.is_empty() {
        "/v1/chat/completions".to_string()
    } else {
        format!("{trimmed}/v1/chat/completions")
    };
    u.set_path(&next_path);
    u
}

/// Нормализует URL для OpenAI Responses API (`/v1/responses`), не дублируя `/v1`.
pub fn resolve_openai_responses_url(base: &Url) -> Url {
    let mut u = base.clone();
    let trimmed = u.path().trim_end_matches('/');
    if trimmed.ends_with("/responses") {
        return u;
    }
    let next_path = if let Some(prefix) = trimmed.strip_suffix("/chat/completions") {
        format!("{prefix}/responses")
    } else if trimmed.ends_with("/v1")
        || trimmed.ends_with("/v4")
        || trimmed.ends_with("/openai")
        || trimmed.ends_with("/inference")
        || trimmed.ends_with("/endpoints/openapi")
    {
        format!("{trimmed}/responses")
    } else if trimmed.is_empty() {
        "/v1/responses".to_string()
    } else {
        format!("{trimmed}/v1/responses")
    };
    u.set_path(&next_path);
    u
}

/// Нормализует URL для нативного Gemini API (`/v1beta/models/{model}:streamGenerateContent?alt=sse`).
pub fn resolve_gemini_stream_url(base: &Url, model: &str) -> Url {
    let mut u = base.clone();
    let clean_model = model.trim().strip_prefix("models/").unwrap_or(model.trim());
    let trimmed = u.path().trim_end_matches('/');
    let next_path = if trimmed.ends_with(":streamGenerateContent") {
        trimmed.to_string()
    } else if trimmed.ends_with("/v1beta") || trimmed.ends_with("/v1") {
        format!("{trimmed}/models/{clean_model}:streamGenerateContent")
    } else if trimmed.is_empty() {
        format!("/v1beta/models/{clean_model}:streamGenerateContent")
    } else {
        format!("{trimmed}/v1beta/models/{clean_model}:streamGenerateContent")
    };
    u.set_path(&next_path);
    u.set_query(Some("alt=sse"));
    u
}

/// Нормализует URL для Anthropic `/v1/messages`, не дублируя `/v1`.
pub fn resolve_anthropic_messages_url(base: &Url) -> Url {
    let mut u = base.clone();
    let trimmed = u.path().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        return u;
    }
    let next_path = if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else if trimmed.is_empty() {
        "/v1/messages".to_string()
    } else {
        format!("{trimmed}/v1/messages")
    };
    u.set_path(&next_path);
    u
}

/// Генерирует детерминированный 9-символьный алфавитно-цифровой ID для Mistral (`^[A-Za-z0-9]{9}$`).
pub fn normalize_mistral_tool_id(raw_id: &str) -> String {
    if raw_id.len() == 9 && raw_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return raw_id.to_string();
    }
    let digest = Sha256::digest(raw_id.as_bytes());
    let mut out = String::with_capacity(9);
    out.push('m');
    for b in &digest[..4] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Приводит `tool_use_id` к допустимому алфавиту Anthropic (`^[A-Za-z0-9_-]+$`).
pub fn sanitize_anthropic_tool_id(raw_id: &str) -> String {
    let cleaned: String = raw_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "toolu_0".into()
    } else {
        cleaned
    }
}

/// Адаптирует историю сообщений для OpenAI-совместимых провайдеров с учётом семейства модели:
/// - для Mistral переписывает `tool_call_id` в 9-символьный `[A-Za-z0-9]{9}` согласованно в `assistant` и `tool`;
/// - гарантирует строковый `content` (вместо `null`) на сообщениях `assistant` с `tool_calls`.
pub fn adapt_openai_messages(profile: ModelCompatProfile, messages: &[Value]) -> Vec<Value> {
    let mut id_map: HashMap<String, String> = HashMap::new();
    let mut out = Vec::with_capacity(messages.len());

    for msg in messages {
        let mut cloned = msg.clone();
        let role = cloned["role"].as_str().unwrap_or("");
        if role == "assistant" {
            if cloned.get("content").is_none() || cloned["content"].is_null() {
                cloned["content"] = json!("");
            }
            if profile.strict_nine_char_tool_ids
                && let Some(tcs) = cloned.get_mut("tool_calls").and_then(Value::as_array_mut)
            {
                for (i, tc) in tcs.iter_mut().enumerate() {
                    let orig = tc["id"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{i}"));
                    let mapped = id_map
                        .entry(orig.clone())
                        .or_insert_with(|| normalize_mistral_tool_id(&orig))
                        .clone();
                    tc["id"] = json!(mapped);
                }
            }
        } else if role == "tool" {
            if profile.strict_nine_char_tool_ids
                && let Some(orig) = cloned["tool_call_id"].as_str().map(str::to_string)
            {
                let mapped = id_map
                    .entry(orig.clone())
                    .or_insert_with(|| normalize_mistral_tool_id(&orig))
                    .clone();
                cloned["tool_call_id"] = json!(mapped);
            }
            if cloned
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.trim().is_empty())
                && let Some(obj) = cloned.as_object_mut()
            {
                obj.remove("name");
            }
        }
        out.push(cloned);
    }
    out
}

/// Собирает тело запроса `/chat/completions` с нативным `reasoning_effort` строго по
/// возможностям конкретной модели (без искусственных маппингов).
pub fn build_openai_compat_body_native(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    native_effort: Option<&str>,
) -> Value {
    let profile = profile_for(model, ProviderKind::OpenAiCompat);
    let adapted_messages = adapt_openai_messages(profile, messages);

    let mut body = json!({
        "model": model,
        "messages": adapted_messages,
        "stream": true,
    });
    if profile.uses_max_completion_tokens {
        body["max_completion_tokens"] = json!(max_tokens);
    } else {
        body["max_tokens"] = json!(max_tokens);
    }
    if !profile.omit_temperature {
        body["temperature"] = json!(0.2);
    }
    if let Some(raw_eff) = native_effort {
        let caps =
            super::reasoning::resolve_model_effort_capabilities(ProviderKind::OpenAiCompat, model);
        if let Some(validated) = caps.validate(raw_eff) {
            body["reasoning_effort"] = json!(validated);
        }
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
        body["tool_choice"] = json!("auto");
    }
    body
}

/// Обратно-совместимая обёртка поверх `build_openai_compat_body_native`.
pub fn build_openai_compat_body(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    max_tokens: u32,
    effort: ReasoningEffort,
) -> Value {
    let eff = match effort {
        ReasoningEffort::Auto => None,
        other => Some(other.id()),
    };
    build_openai_compat_body_native(model, messages, tools, max_tokens, eff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_all_major_model_families() {
        let cases = [
            (
                "claude-opus-5-5",
                ProviderKind::AnthropicApi,
                ModelFamily::Claude,
            ),
            (
                "claude-fable-5-2",
                ProviderKind::ClaudeCli,
                ModelFamily::Claude,
            ),
            (
                "gemini-4-neon",
                ProviderKind::OpenAiCompat,
                ModelFamily::Gemini,
            ),
            (
                "gpt-6.2-astra",
                ProviderKind::OpenAiCompat,
                ModelFamily::OpenAi,
            ),
            ("o3-mini", ProviderKind::OpenAiCompat, ModelFamily::OpenAi),
            (
                "qwen3.5-coder:32b",
                ProviderKind::OllamaLocal,
                ModelFamily::Qwen,
            ),
            (
                "kimi-k2.5-thinking",
                ProviderKind::OpenAiCompat,
                ModelFamily::Kimi,
            ),
            (
                "moonshot-v1-128k",
                ProviderKind::OpenAiCompat,
                ModelFamily::Kimi,
            ),
            (
                "deepseek-r1",
                ProviderKind::OpenAiCompat,
                ModelFamily::DeepSeek,
            ),
            (
                "mistral-large-latest",
                ProviderKind::OpenAiCompat,
                ModelFamily::Mistral,
            ),
            (
                "devstral-small",
                ProviderKind::OllamaLocal,
                ModelFamily::Mistral,
            ),
            ("grok-4", ProviderKind::OpenAiCompat, ModelFamily::Grok),
            ("gemma-4-26b", ProviderKind::LocalLlama, ModelFamily::Gemma),
            (
                "granite-4.2-30b",
                ProviderKind::LocalLlama,
                ModelFamily::Granite,
            ),
            ("glm-4.7-flash", ProviderKind::LocalLlama, ModelFamily::Glm),
            (
                "llama-4-scout",
                ProviderKind::OllamaLocal,
                ModelFamily::Llama,
            ),
        ];
        for (model, prov, expected) in cases {
            assert_eq!(
                detect_model_family(model, prov),
                expected,
                "family mismatch for {model}"
            );
        }
    }

    #[test]
    fn resolves_provider_chat_urls_without_duplicate_v1() {
        let cases = [
            (
                "https://api.openai.com",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/chat/completions",
            ),
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
            ),
            (
                "https://api.deepseek.com/v1",
                "https://api.deepseek.com/v1/chat/completions",
            ),
            (
                "https://api.moonshot.ai/v1",
                "https://api.moonshot.ai/v1/chat/completions",
            ),
            (
                "https://api.x.ai/v1",
                "https://api.x.ai/v1/chat/completions",
            ),
            (
                "https://api.mistral.ai/v1",
                "https://api.mistral.ai/v1/chat/completions",
            ),
            (
                "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
                "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/chat/completions",
            ),
            (
                "https://api.groq.com/openai",
                "https://api.groq.com/openai/v1/chat/completions",
            ),
            (
                "https://api.groq.com/openai/v1",
                "https://api.groq.com/openai/v1/chat/completions",
            ),
            (
                "http://127.0.0.1:1234",
                "http://127.0.0.1:1234/v1/chat/completions",
            ),
        ];
        for (base, expected) in cases {
            let u = Url::parse(base).unwrap();
            assert_eq!(resolve_openai_chat_url(&u).as_str(), expected);
        }
    }

    #[test]
    fn mistral_tool_call_ids_are_consistently_nine_alphanumeric_chars() {
        let msgs = vec![
            json!({"role": "user", "content": "прочитай файл"}),
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "fallback_call_0",
                    "type": "function",
                    "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}
                }]
            }),
            json!({"role": "tool", "tool_call_id": "fallback_call_0", "content": "ok"}),
        ];
        let body = build_openai_compat_body(
            "mistral-large-latest",
            &msgs,
            &[],
            2048,
            ReasoningEffort::Auto,
        );
        let a_id = body["messages"][1]["tool_calls"][0]["id"].as_str().unwrap();
        let t_id = body["messages"][2]["tool_call_id"].as_str().unwrap();
        assert_eq!(a_id, t_id);
        assert_eq!(a_id.len(), 9);
        assert!(a_id.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_eq!(body["messages"][1]["content"].as_str(), Some(""));
    }

    #[test]
    fn openai_nextgen_kimi_and_grok_payload_adaptations_apply() {
        let msgs = vec![json!({"role": "user", "content": "hi"})];

        let gpt6 =
            build_openai_compat_body("gpt-6.2-astra", &msgs, &[], 4096, ReasoningEffort::High);
        assert_eq!(gpt6["max_completion_tokens"], 4096);
        assert!(gpt6.get("max_tokens").is_none());
        assert_eq!(gpt6["reasoning_effort"], "high");

        // gpt-5 поддерживает нативный `minimal`
        let gpt5 = build_openai_compat_body_native("gpt-5", &msgs, &[], 4096, Some("minimal"));
        assert_eq!(gpt5["reasoning_effort"], "minimal");

        // o3 НЕ поддерживает xhigh — искусственный маппинг xhigh->high запрещён!
        let o3_bad = build_openai_compat_body_native("o3", &msgs, &[], 4096, Some("xhigh"));
        assert!(o3_bad.get("reasoning_effort").is_none());

        // gpt-4o без reasoning_effort — поле отсутствует.
        let gpt4o = build_openai_compat_body_native("gpt-4o", &msgs, &[], 4096, Some("high"));
        assert!(gpt4o.get("reasoning_effort").is_none());

        let kimi = build_openai_compat_body(
            "kimi-k2.5-thinking",
            &msgs,
            &[],
            4096,
            ReasoningEffort::Auto,
        );
        assert!(kimi.get("temperature").is_none());
        assert_eq!(kimi["max_tokens"], 4096);

        let grok = build_openai_compat_body_native("grok-3-mini", &msgs, &[], 4096, Some("low"));
        assert_eq!(grok["reasoning_effort"], "low");
        assert_eq!(grok["max_tokens"], 4096);
    }

    #[test]
    fn resolve_openai_chat_url_supports_vertex_ai_regional_and_global() {
        let regional = Url::parse(
            "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/my-proj/locations/us-central1/endpoints/openapi",
        )
        .unwrap();
        assert_eq!(
            resolve_openai_chat_url(&regional).as_str(),
            "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/my-proj/locations/us-central1/endpoints/openapi/chat/completions"
        );
        let global = Url::parse(
            "https://aiplatform.googleapis.com/v1beta1/projects/my-proj/locations/global/endpoints/openapi",
        )
        .unwrap();
        assert_eq!(
            resolve_openai_chat_url(&global).as_str(),
            "https://aiplatform.googleapis.com/v1beta1/projects/my-proj/locations/global/endpoints/openapi/chat/completions"
        );
    }
}
