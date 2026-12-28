//! Провайдеры исполнения: нативный runtime KAIC (llama.cpp / Ollama / OpenAI-compat / Anthropic API)
//! и внешне управляемые авторизованные CLI (Codex CLI / Claude Code CLI / Antigravity CLI),
//! без чтения чужих файлов токенов (`~/.codex/auth.json`, `~/.claude`, keyring).
use super::{
    AgentEvent, AgentPolicy, AgentRunResult, AgentStreamEvent, ApprovalGate, PendingApproval,
    WorkspaceGuard,
};
use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionOrigin {
    /// Агентный цикл, валидация, политики и инструменты выполняются нативно внутри KAIC.
    KaicNativeAgent,
    /// Задача передаётся внешнему управляемому CLI-агенту со своим циклом и политикой.
    ExternallyManagedCli,
}

impl ExecutionOrigin {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::KaicNativeAgent => "KAIC native runtime",
            Self::ExternallyManagedCli => "Внешний CLI",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    LocalLlama,
    OllamaLocal,
    OpenAiCompat,
    AnthropicApi,
    GeminiApi,
    CodexCli,
    ClaudeCli,
    AgyCli,
}

impl ProviderKind {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::LocalLlama => "Локальная модель (llama.cpp)",
            Self::OllamaLocal => "Ollama локально (loopback)",
            Self::OpenAiCompat => "OpenAI-совместимый API",
            Self::AnthropicApi => "Anthropic Messages API",
            Self::GeminiApi => "Google Gemini API (нативный)",
            Self::CodexCli => "Codex CLI (подписка)",
            Self::ClaudeCli => "Claude Code CLI (подписка)",
            Self::AgyCli => "Antigravity CLI / agy (подписка)",
        }
    }

    pub fn label_en(self) -> &'static str {
        match self {
            Self::LocalLlama => "Local model (llama.cpp)",
            Self::OllamaLocal => "Ollama local (loopback)",
            Self::OpenAiCompat => "OpenAI-compatible API",
            Self::AnthropicApi => "Anthropic Messages API",
            Self::GeminiApi => "Google Gemini API (native)",
            Self::CodexCli => "Codex CLI (subscription)",
            Self::ClaudeCli => "Claude Code CLI (subscription)",
            Self::AgyCli => "Antigravity CLI / agy (subscription)",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::LocalLlama => "local",
            Self::OllamaLocal => "ollama",
            Self::OpenAiCompat => "openai",
            Self::AnthropicApi => "anthropic",
            Self::GeminiApi => "gemini",
            Self::CodexCli => "codex",
            Self::ClaudeCli => "claude",
            Self::AgyCli => "agy",
        }
    }

    pub fn execution_origin(self) -> ExecutionOrigin {
        match self {
            Self::LocalLlama
            | Self::OllamaLocal
            | Self::OpenAiCompat
            | Self::AnthropicApi
            | Self::GeminiApi => ExecutionOrigin::KaicNativeAgent,
            Self::CodexCli | Self::ClaudeCli | Self::AgyCli => {
                ExecutionOrigin::ExternallyManagedCli
            }
        }
    }

    pub fn is_model_api(self) -> bool {
        matches!(
            self,
            Self::LocalLlama
                | Self::OllamaLocal
                | Self::OpenAiCompat
                | Self::AnthropicApi
                | Self::GeminiApi
        )
    }

    pub fn subscription_binary(self) -> Option<&'static str> {
        match self {
            Self::CodexCli => Some("codex"),
            Self::ClaudeCli => Some("claude"),
            Self::AgyCli => Some("agy"),
            _ => None,
        }
    }

    pub fn is_external(self) -> bool {
        !matches!(self, Self::LocalLlama | Self::OllamaLocal)
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local" | "llama" | "llama.cpp" | "local_llama" => Ok(Self::LocalLlama),
            "ollama" | "ollama_local" => Ok(Self::OllamaLocal),
            "openai" | "openai-compat" | "openai_compat" | "lmstudio" => Ok(Self::OpenAiCompat),
            "anthropic" | "anthropic-api" | "anthropic_api" => Ok(Self::AnthropicApi),
            "gemini_api" | "gemini-api" | "gemini-native" | "google-native" => Ok(Self::GeminiApi),
            "codex" | "codex_cli" => Ok(Self::CodexCli),
            "claude" | "claude_cli" => Ok(Self::ClaudeCli),
            "agy" | "antigravity" | "agy_cli" => Ok(Self::AgyCli),
            other => bail!(
                "Неизвестный провайдер: {other} (поддерживаются: local, ollama, openai, anthropic, gemini-native, codex, claude, agy)"
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalGranularity {
    PerAction,
    LaunchConsentAndSandbox,
    Unavailable,
}

impl ApprovalGranularity {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::PerAction => "Подтверждение каждого действия",
            Self::LaunchConsentAndSandbox => "Подтверждение запуска + sandbox CLI",
            Self::Unavailable => "Недоступно",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureStatus {
    Implemented,
    Tested,
    Experimental,
    Unavailable,
}

impl FeatureStatus {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Tested => "tested",
            Self::Experimental => "experimental",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderCapabilities {
    pub provider: ProviderKind,
    pub execution_origin: ExecutionOrigin,
    pub label: String,
    pub available: bool,
    pub binary_path: Option<String>,
    pub status: FeatureStatus,
    pub streaming: bool,
    pub tool_calling: bool,
    pub cancellation: bool,
    pub multi_session: bool,
    pub approval_granularity: ApprovalGranularity,
    pub linux_status: FeatureStatus,
    pub freebsd_status: FeatureStatus,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default)]
    pub context_window_tokens: usize,
    #[serde(default)]
    pub structured_output: bool,
    #[serde(default)]
    pub vision: bool,
    #[serde(default)]
    pub reasoning_controls: bool,
    #[serde(default)]
    pub modalities: Vec<String>,
    pub notes: String,
}

#[derive(Clone, Debug, Default)]
pub struct CapabilityRequirements {
    pub local_only: bool,
    pub needs_tools: bool,
    pub needs_vision: bool,
    pub needs_structured_output: bool,
    pub min_context_tokens: usize,
}

/// Подбирает доступных провайдеров под требования задачи; при `local_only = true`
/// строго исключает облачные и внешние CLI-провайдеры.
pub fn select_capable_providers(
    caps: &[ProviderCapabilities],
    req: &CapabilityRequirements,
) -> Vec<ProviderKind> {
    caps.iter()
        .filter(|c| {
            if !c.available {
                return false;
            }
            if req.local_only && !c.is_local {
                return false;
            }
            if req.needs_tools && !c.tool_calling {
                return false;
            }
            if req.needs_vision && !c.vision {
                return false;
            }
            if req.needs_structured_output && !c.structured_output {
                return false;
            }
            if req.min_context_tokens > 0 && c.context_window_tokens < req.min_context_tokens {
                return false;
            }
            true
        })
        .map(|c| c.provider)
        .collect()
}

pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn ollama_loopback_listening() -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], 11434).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(35)).is_ok()
}

/// Фактическая проверка наличия провайдеров на хосте без чтения токенов и приватных файлов.
pub fn probe_providers() -> Vec<ProviderCapabilities> {
    let llama_bin = PathBuf::from(format!("{}/llama-server", crate::llama::BINDIR));
    let llama_found = if llama_bin.is_file() {
        Some(llama_bin)
    } else {
        find_in_path("llama-server")
    };
    let ollama_bin = find_in_path("ollama");
    let ollama_listening = ollama_loopback_listening();
    let openai_key_set = std::env::var_os("OPENAI_API_KEY")
        .or_else(|| std::env::var_os("KAIC_OPENAI_API_KEY"))
        .is_some_and(|v| !v.is_empty());
    let anthropic_key_set = std::env::var_os("ANTHROPIC_API_KEY")
        .or_else(|| std::env::var_os("KAIC_ANTHROPIC_API_KEY"))
        .is_some_and(|v| !v.is_empty());
    let gemini_key_set = std::env::var_os("GEMINI_API_KEY")
        .or_else(|| std::env::var_os("GOOGLE_API_KEY"))
        .or_else(|| std::env::var_os("KAIC_GEMINI_API_KEY"))
        .is_some_and(|v| !v.is_empty());
    let codex_found = find_in_path("codex");
    let claude_found = find_in_path("claude");
    let agy_found = find_in_path("agy");

    vec![
        ProviderCapabilities {
            provider: ProviderKind::LocalLlama,
            execution_origin: ExecutionOrigin::KaicNativeAgent,
            label: ProviderKind::LocalLlama.label_ru().into(),
            available: llama_found.is_some(),
            binary_path: llama_found.as_ref().map(|p| p.display().to_string()),
            status: if llama_found.is_some() {
                FeatureStatus::Implemented
            } else {
                FeatureStatus::Unavailable
            },
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: false,
            approval_granularity: ApprovalGranularity::PerAction,
            linux_status: FeatureStatus::Implemented,
            freebsd_status: FeatureStatus::Unavailable,
            is_local: true,
            context_window_tokens: 32_768,
            structured_output: true,
            vision: true,
            reasoning_controls: true,
            modalities: vec!["text".into(), "image".into()],
            notes: "Нативный runtime KAIC через loopback llama-server (SSE + GBNF/fallback парсер). FreeBSD не проверена."
                .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::OllamaLocal,
            execution_origin: ExecutionOrigin::KaicNativeAgent,
            label: ProviderKind::OllamaLocal.label_ru().into(),
            available: ollama_bin.is_some() || ollama_listening,
            binary_path: ollama_bin.as_ref().map(|p| p.display().to_string()),
            status: FeatureStatus::Implemented,
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::PerAction,
            linux_status: FeatureStatus::Implemented,
            freebsd_status: FeatureStatus::Unavailable,
            is_local: true,
            context_window_tokens: 32_768,
            structured_output: true,
            vision: true,
            reasoning_controls: false,
            modalities: vec!["text".into(), "image".into()],
            notes: if ollama_listening {
                "Обнаружен локальный демон Ollama на 127.0.0.1:11434; нативный цикл KAIC работает поверх /api/chat (без отправки в облако)."
            } else {
                "Адаптер /api/chat (loopback 127.0.0.1:11434) реализован; демон Ollama сейчас не запущен."
            }
            .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::OpenAiCompat,
            execution_origin: ExecutionOrigin::KaicNativeAgent,
            label: ProviderKind::OpenAiCompat.label_ru().into(),
            available: true,
            binary_path: None,
            status: FeatureStatus::Implemented,
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::PerAction,
            linux_status: FeatureStatus::Implemented,
            freebsd_status: FeatureStatus::Unavailable,
            is_local: false,
            context_window_tokens: 128_000,
            structured_output: true,
            vision: true,
            reasoning_controls: true,
            modalities: vec!["text".into(), "image".into()],
            notes: if openai_key_set {
                "Нативный цикл KAIC через /v1/chat/completions; API-ключ задан в env. Удалённые URL требуют HTTPS и явного согласия."
            } else {
                "Поддерживает локальные OpenAI-endpoints (LM Studio/vLLM на 127.0.0.1) и удалённые HTTPS API (ключ OPENAI_API_KEY + согласие)."
            }
            .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::AnthropicApi,
            execution_origin: ExecutionOrigin::KaicNativeAgent,
            label: ProviderKind::AnthropicApi.label_ru().into(),
            available: anthropic_key_set,
            binary_path: None,
            status: FeatureStatus::Implemented,
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::PerAction,
            linux_status: FeatureStatus::Implemented,
            freebsd_status: FeatureStatus::Unavailable,
            is_local: false,
            context_window_tokens: 200_000,
            structured_output: false,
            vision: true,
            reasoning_controls: true,
            modalities: vec!["text".into(), "image".into()],
            notes: if anthropic_key_set {
                "Нативный /v1/messages клиент (ANTHROPIC_API_KEY найден в env); требуется явное согласие на внешнюю отправку."
            } else {
                "Клиент /v1/messages реализован; задайте ANTHROPIC_API_KEY (или KAIC_ANTHROPIC_API_KEY) и явное согласие."
            }
            .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::GeminiApi,
            execution_origin: ExecutionOrigin::KaicNativeAgent,
            label: ProviderKind::GeminiApi.label_ru().into(),
            available: gemini_key_set,
            binary_path: None,
            status: FeatureStatus::Implemented,
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::PerAction,
            linux_status: FeatureStatus::Implemented,
            freebsd_status: FeatureStatus::Unavailable,
            is_local: false,
            context_window_tokens: 1_000_000,
            structured_output: true,
            vision: true,
            reasoning_controls: true,
            modalities: vec!["text".into(), "image".into()],
            notes: if gemini_key_set {
                "Нативный клиент /v1beta/models/:streamGenerateContent (x-goog-api-key или Google OAuth Bearer); требуется явное согласие."
            } else {
                "Клиент /v1beta Gemini реализован; задайте GEMINI_API_KEY / GOOGLE_API_KEY или подключите Google OAuth."
            }
            .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::CodexCli,
            execution_origin: ExecutionOrigin::ExternallyManagedCli,
            label: ProviderKind::CodexCli.label_ru().into(),
            available: codex_found.is_some(),
            binary_path: codex_found.as_ref().map(|p| p.display().to_string()),
            status: if codex_found.is_some() {
                FeatureStatus::Implemented
            } else {
                FeatureStatus::Unavailable
            },
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::LaunchConsentAndSandbox,
            linux_status: FeatureStatus::Implemented,
            freebsd_status: FeatureStatus::Unavailable,
            is_local: false,
            context_window_tokens: 192_000,
            structured_output: true,
            vision: false,
            reasoning_controls: true,
            modalities: vec!["text".into()],
            notes: if codex_found.is_some() {
                "Внешний `codex exec --json --ephemeral` (подписка); KAIC не читает ~/.codex/auth.json."
            } else {
                "CLI `codex` не найден в PATH; установите и авторизуйте локально."
            }
            .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::ClaudeCli,
            execution_origin: ExecutionOrigin::ExternallyManagedCli,
            label: ProviderKind::ClaudeCli.label_ru().into(),
            available: claude_found.is_some(),
            binary_path: claude_found.as_ref().map(|p| p.display().to_string()),
            status: if claude_found.is_some() {
                FeatureStatus::Implemented
            } else {
                FeatureStatus::Unavailable
            },
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::LaunchConsentAndSandbox,
            linux_status: if claude_found.is_some() {
                FeatureStatus::Implemented
            } else {
                FeatureStatus::Unavailable
            },
            freebsd_status: FeatureStatus::Unavailable,
            is_local: false,
            context_window_tokens: 200_000,
            structured_output: false,
            vision: false,
            reasoning_controls: true,
            modalities: vec!["text".into()],
            notes: if claude_found.is_some() {
                "Внешний `claude -p --output-format stream-json --verbose`; KAIC не читает токены ~/.claude, --permission-mode (plan/acceptEdits)."
            } else {
                "CLI `claude` не найден в PATH; установите и авторизуйте локально."
            }
            .into(),
        },
        ProviderCapabilities {
            provider: ProviderKind::AgyCli,
            execution_origin: ExecutionOrigin::ExternallyManagedCli,
            label: ProviderKind::AgyCli.label_ru().into(),
            available: agy_found.is_some(),
            binary_path: agy_found.as_ref().map(|p| p.display().to_string()),
            status: if agy_found.is_some() {
                FeatureStatus::Implemented
            } else {
                FeatureStatus::Unavailable
            },
            streaming: true,
            tool_calling: true,
            cancellation: true,
            multi_session: true,
            approval_granularity: ApprovalGranularity::LaunchConsentAndSandbox,
            linux_status: if agy_found.is_some() {
                FeatureStatus::Implemented
            } else {
                FeatureStatus::Unavailable
            },
            freebsd_status: FeatureStatus::Unavailable,
            is_local: false,
            context_window_tokens: 200_000,
            structured_output: false,
            vision: false,
            reasoning_controls: true,
            modalities: vec!["text".into()],
            notes: if agy_found.is_some() {
                "Внешний `agy --print --output-format stream-json --sandbox`; KAIC не читает токены Antigravity."
            } else {
                "CLI `agy` не найден в PATH; установите и авторизуйте локально."
            }
            .into(),
        },
    ]
}

/// Уровень рассуждений / усилий (`effort`), настраивается отдельно от выбора модели
/// (в настройках `Ctrl+S` и командой `/effort`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    XHigh,
}

impl ReasoningEffort {
    pub const ALL: &'static [Self] =
        &[Self::Auto, Self::Low, Self::Medium, Self::High, Self::XHigh];

    pub fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Auto => "Авто (по умолчанию)",
            Self::Low => "Низкий (Low)",
            Self::Medium => "Средний (Medium)",
            Self::High => "Высокий (High)",
            Self::XHigh => "Максимум (XHigh)",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "low" | "l" => Some(Self::Low),
            "medium" | "med" | "m" => Some(Self::Medium),
            "high" | "h" => Some(Self::High),
            "xhigh" | "max" | "ultra" => Some(Self::XHigh),
            _ => None,
        }
    }

    pub fn cycle(self, delta: isize) -> Self {
        let idx = Self::ALL.iter().position(|&e| e == self).unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
    }
}

#[derive(Clone, Debug)]
pub struct CodexCliConfig {
    pub workspace: PathBuf,
    pub prompt: String,
    pub policy: AgentPolicy,
    pub external_consent: bool,
    pub model: Option<String>,
}

pub type ExternalCliConfig = CodexCliConfig;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExternalCliRunOptions {
    pub effort: ReasoningEffort,
    pub dynamic_interaction: bool,
}

struct ExternalCliSpec<'a> {
    provider: ProviderKind,
    tool_id: &'static str,
    display_name: &'static str,
    sandbox_label: &'a str,
    args: Vec<String>,
    model_label: String,
    prompt: &'a str,
    stdin: Option<&'a str>,
    dynamic_interaction: bool,
}

pub async fn run_codex_cli(
    config: CodexCliConfig,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_codex_cli_with_options(
        config,
        ExternalCliRunOptions::default(),
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_codex_cli_with_effort(
    config: CodexCliConfig,
    effort: ReasoningEffort,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_codex_cli_with_options(
        config,
        ExternalCliRunOptions {
            effort,
            dynamic_interaction: false,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_codex_cli_with_options(
    config: CodexCliConfig,
    opts: ExternalCliRunOptions,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let binary = find_in_path("codex").context(
        "Официальный CLI `codex` не найден в PATH. Установите и авторизуйте Codex CLI локально.",
    )?;
    run_codex_cli_with_binary_options(&binary, config, opts, cancel, approvals, emit).await
}

pub async fn run_codex_cli_with_binary(
    binary: &Path,
    config: CodexCliConfig,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_codex_cli_with_binary_options(
        binary,
        config,
        ExternalCliRunOptions::default(),
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_codex_cli_with_binary_effort(
    binary: &Path,
    config: CodexCliConfig,
    effort: ReasoningEffort,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_codex_cli_with_binary_options(
        binary,
        config,
        ExternalCliRunOptions {
            effort,
            dynamic_interaction: false,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

/// Keep provider selection and authentication inside the official CLI.
/// In particular, never forward provider keys, custom endpoints, proxies,
/// hooks such as NODE_OPTIONS, or KAIC's environment to these processes.
pub(super) fn subscription_command(provider: ProviderKind, binary: &Path) -> Command {
    let mut cmd = Command::new(binary);
    configure_subscription_env(provider, &mut cmd);
    cmd
}

fn configure_subscription_env(provider: ProviderKind, cmd: &mut Command) {
    if matches!(provider, ProviderKind::CodexCli | ProviderKind::AgyCli) {
        cmd.env_clear();
        for key in [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
            "DBUS_SESSION_BUS_ADDRESS",
        ] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        if provider == ProviderKind::CodexCli
            && let Some(home) = std::env::var_os("CODEX_HOME")
        {
            cmd.env("CODEX_HOME", home);
        }
    }
}

fn codex_subscription_args(args: &mut Vec<String>) {
    args.extend(
        [
            "--ignore-user-config",
            "-c",
            "forced_login_method='chatgpt'",
            "-c",
            "model_provider='openai'",
            "-c",
            "mcp_servers={}",
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "--disable",
            "hooks",
        ]
        .map(String::from),
    );
}

// Official agy headless NDJSON keeps the prompt out of the process list.
// Explicit legacy adapters supplied by the caller still use --print=<prompt>.
fn agy_input(binary: &Path, args: &mut Vec<String>, prompt: &str) -> Option<String> {
    let installed = binary.file_name().is_some_and(|s| s == "agy")
        || find_in_path("agy")
            .and_then(|p| p.canonicalize().ok())
            .zip(binary.canonicalize().ok())
            .is_some_and(|(a, b)| a == b);
    if !installed {
        args.push(format!("--print={}", clamp_prompt_for_argv(prompt, 96_000)));
        return None;
    }
    args.extend(["--input-format".into(), "stream-json".into()]);
    let frame = serde_json::json!({"event":"user","message":{"content":prompt}});
    Some(format!("{frame}\n"))
}

// A CLI may wait for authentication, emit output, or never read stdin. Never
// block the same task that polls cancellation or reaps its process group.
struct CliInput<'a> {
    pipe: Option<std::io::PipeWriter>,
    pending: &'a [u8],
}

impl<'a> CliInput<'a> {
    fn attach(cmd: &mut Command, prompt: Option<&'a str>) -> std::io::Result<Self> {
        use std::os::fd::AsRawFd;
        let Some(prompt) = prompt else {
            cmd.stdin(Stdio::null());
            return Ok(Self {
                pipe: None,
                pending: &[],
            });
        };
        let (reader, writer) = std::io::pipe()?;
        let fd = writer.as_raw_fd();
        // SAFETY: writer owns fd throughout both syscalls. Only its end is
        // made nonblocking, so the child's stdin retains blocking semantics.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        cmd.stdin(reader);
        Ok(Self {
            pipe: Some(writer),
            pending: prompt.as_bytes(),
        })
    }

    fn pump(&mut self, idle_ms: u64) -> Duration {
        if let Some(writer) = &mut self.pipe {
            match writer.write(self.pending) {
                Ok(n) if n > 0 && n < self.pending.len() => {
                    self.pending = &self.pending[n..];
                    return Duration::from_millis(1);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    return Duration::from_millis(2);
                }
                _ => self.pipe = None, // EOF, or child closed stdin. Collect its actual exit status.
            }
        }
        Duration::from_millis(idle_ms)
    }
}

fn agy_subscription_args(args: &mut Vec<String>) {
    args.extend(
        [
            "--no-server",
            "--disable-slash-commands",
            "--settings",
            r#"{"useG1Credits":false,"modelProvider":"","toolPermission":"strict"}"#,
        ]
        .map(String::from),
    );
}

// Raw CLI diagnostics can contain login URLs, account IDs or credentials.
// Preserve quota signals for routing without propagating the original message.
fn cli_diagnostic(provider: ProviderKind, message: &str) -> &str {
    if !matches!(provider, ProviderKind::CodexCli | ProviderKind::AgyCli) || message.is_empty() {
        return message;
    }
    let lower = message.to_ascii_lowercase();
    if [
        "429",
        "rate_limit",
        "rate limit",
        "usage limit",
        "quota exceeded",
        "resource_exhausted",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        "rate_limit: исчерпан лимит подписки"
    } else {
        "проверьте состояние подключения и версию официального CLI"
    }
}

pub async fn run_codex_cli_with_binary_options(
    binary: &Path,
    config: CodexCliConfig,
    opts: ExternalCliRunOptions,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let effort = opts.effort;
    let sandbox_mode = match config.policy {
        AgentPolicy::ReadOnly => "read-only",
        AgentPolicy::ApprovalRequired | AgentPolicy::WorkspaceWrite => "workspace-write",
        AgentPolicy::FullAccess => "danger-full-access",
    };
    let guard = WorkspaceGuard::new(&config.workspace)?;
    let mut args = vec![
        "exec".to_string(),
        "--json".to_string(),
        "--sandbox".to_string(),
        sandbox_mode.to_string(),
        "-C".to_string(),
        guard.root().to_string_lossy().into_owned(),
        "--skip-git-repo-check".to_string(),
        "--ephemeral".to_string(),
        "--color".to_string(),
        "never".to_string(),
    ];
    codex_subscription_args(&mut args);
    if effort != ReasoningEffort::Auto {
        args.push("-c".to_string());
        args.push(format!("model_reasoning_effort={}", effort.id()));
    }
    if let Some(m) = &config.model
        && !m.trim().is_empty()
    {
        args.push("-m".to_string());
        args.push(m.trim().to_string());
    }
    args.push("-".to_string());

    let model_label = config
        .model
        .clone()
        .unwrap_or_else(|| "codex-subscription-default".into());
    run_external_cli_subprocess(
        binary,
        &guard,
        config.policy,
        config.external_consent,
        ExternalCliSpec {
            provider: ProviderKind::CodexCli,
            tool_id: "codex_cli",
            display_name: "Codex CLI",
            sandbox_label: sandbox_mode,
            args,
            model_label,
            prompt: &config.prompt,
            stdin: Some(&config.prompt),
            dynamic_interaction: opts.dynamic_interaction,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_claude_cli(
    config: ExternalCliConfig,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_claude_cli_with_options(
        config,
        ExternalCliRunOptions::default(),
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_claude_cli_with_effort(
    config: ExternalCliConfig,
    effort: ReasoningEffort,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_claude_cli_with_options(
        config,
        ExternalCliRunOptions {
            effort,
            dynamic_interaction: false,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_claude_cli_with_options(
    config: ExternalCliConfig,
    opts: ExternalCliRunOptions,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let binary = find_in_path("claude").context(
        "Официальный CLI `claude` не найден в PATH. Установите и авторизуйте Claude Code CLI локально.",
    )?;
    run_claude_cli_with_binary_options(&binary, config, opts, cancel, approvals, emit).await
}

pub async fn run_claude_cli_with_binary(
    binary: &Path,
    config: ExternalCliConfig,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_claude_cli_with_binary_options(
        binary,
        config,
        ExternalCliRunOptions::default(),
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_claude_cli_with_binary_effort(
    binary: &Path,
    config: ExternalCliConfig,
    effort: ReasoningEffort,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_claude_cli_with_binary_options(
        binary,
        config,
        ExternalCliRunOptions {
            effort,
            dynamic_interaction: false,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_claude_cli_with_binary_options(
    binary: &Path,
    config: ExternalCliConfig,
    opts: ExternalCliRunOptions,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let effort = opts.effort;
    let guard = WorkspaceGuard::new(&config.workspace)?;
    let mode = match config.policy {
        AgentPolicy::ReadOnly => "plan",
        AgentPolicy::ApprovalRequired | AgentPolicy::WorkspaceWrite => "acceptEdits",
        AgentPolicy::FullAccess => "bypassPermissions",
    };
    let mut args = vec![
        "-p".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--no-session-persistence".to_string(),
        "--permission-mode".to_string(),
        mode.to_string(),
    ];
    if config.policy == AgentPolicy::ReadOnly {
        args.push("--restricted".to_string());
    }
    if effort != ReasoningEffort::Auto {
        args.push("--effort".to_string());
        args.push(effort.id().to_string());
    }
    if let Some(m) = &config.model
        && !m.trim().is_empty()
    {
        args.push("--model".to_string());
        args.push(m.trim().to_string());
    }
    let model_label = config
        .model
        .clone()
        .unwrap_or_else(|| "claude-subscription-default".into());
    run_external_cli_subprocess(
        binary,
        &guard,
        config.policy,
        config.external_consent,
        ExternalCliSpec {
            provider: ProviderKind::ClaudeCli,
            tool_id: "claude_cli",
            display_name: "Claude Code CLI",
            sandbox_label: mode,
            args,
            model_label,
            prompt: &config.prompt,
            stdin: Some(&config.prompt),
            dynamic_interaction: opts.dynamic_interaction,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_agy_cli(
    config: ExternalCliConfig,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_agy_cli_with_options(
        config,
        ExternalCliRunOptions::default(),
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_agy_cli_with_effort(
    config: ExternalCliConfig,
    effort: ReasoningEffort,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_agy_cli_with_options(
        config,
        ExternalCliRunOptions {
            effort,
            dynamic_interaction: false,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_agy_cli_with_options(
    config: ExternalCliConfig,
    opts: ExternalCliRunOptions,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let binary = find_in_path("agy").context(
        "Официальный CLI `agy` не найден в PATH. Установите и авторизуйте Antigravity CLI локально.",
    )?;
    run_agy_cli_with_binary_options(&binary, config, opts, cancel, approvals, emit).await
}

pub async fn run_agy_cli_with_binary(
    binary: &Path,
    config: ExternalCliConfig,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_agy_cli_with_binary_options(
        binary,
        config,
        ExternalCliRunOptions::default(),
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_agy_cli_with_binary_effort(
    binary: &Path,
    config: ExternalCliConfig,
    effort: ReasoningEffort,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    run_agy_cli_with_binary_options(
        binary,
        config,
        ExternalCliRunOptions {
            effort,
            dynamic_interaction: false,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

pub async fn run_agy_cli_with_binary_options(
    binary: &Path,
    config: ExternalCliConfig,
    opts: ExternalCliRunOptions,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    let effort = opts.effort;
    let guard = WorkspaceGuard::new(&config.workspace)?;
    let mode = match config.policy {
        AgentPolicy::ReadOnly => "plan",
        AgentPolicy::ApprovalRequired | AgentPolicy::WorkspaceWrite => "accept-edits",
        AgentPolicy::FullAccess => "auto",
    };
    let mut args = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--sandbox".to_string(),
        "--mode".to_string(),
        mode.to_string(),
    ];
    agy_subscription_args(&mut args);
    let resolved_model = config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| resolve_agy_model_for_effort(m, effort));
    if let Some(m) = &resolved_model {
        args.push("--model".to_string());
        args.push(m.clone());
    }
    if effort != ReasoningEffort::Auto {
        args.push("--effort".to_string());
        args.push(effort.id().to_string());
    }
    let stdin = agy_input(binary, &mut args, &config.prompt);
    let model_label = resolved_model.unwrap_or_else(|| "agy-subscription-default".into());
    run_external_cli_subprocess(
        binary,
        &guard,
        config.policy,
        config.external_consent,
        ExternalCliSpec {
            provider: ProviderKind::AgyCli,
            tool_id: "agy_cli",
            display_name: "Antigravity CLI (agy)",
            sandbox_label: mode,
            args,
            model_label,
            prompt: &config.prompt,
            stdin: stdin.as_deref(),
            dynamic_interaction: opts.dynamic_interaction,
        },
        cancel,
        approvals,
        emit,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_external_cli_subprocess(
    binary: &Path,
    guard: &WorkspaceGuard,
    policy: AgentPolicy,
    external_consent: bool,
    spec: ExternalCliSpec<'_>,
    cancel: &Cancel,
    approvals: &ApprovalGate,
    mut emit: impl FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    if !external_consent {
        bail!(
            "Передача контекста внешнему провайдеру ({}) заблокирована: включите явное согласие на внешнюю отправку workspace.",
            spec.display_name
        );
    }
    let mut events = Vec::new();
    if policy == AgentPolicy::ApprovalRequired {
        let canonical_args = serde_json::json!({
            "workspace": guard.root().display().to_string(),
            "mode": spec.sandbox_label,
            "model": spec.model_label,
            "prompt": spec.prompt,
        });
        let action_digest =
            super::compute_action_digest("external_cli_launch", spec.tool_id, &canonical_args);
        let req = PendingApproval {
            request_id: uuid::Uuid::new_v4().to_string(),
            action_digest,
            tool: spec.tool_id.into(),
            isolation: super::IsolationLevel::ExternalCliSandbox,
            summary: format!(
                "Запуск {} (режим {}) в {}",
                spec.display_name,
                spec.sandbox_label,
                guard.root().display()
            ),
            canonical_target: guard.root().display().to_string(),
            risk_note: format!(
                "{} управляет собственными инструментами внутри CLI (режим {}). Подтверждение действует на запуск и отправку контекста внешнему провайдеру.",
                spec.display_name, spec.sandbox_label
            ),
            expires_at_epoch_secs: None,
        };
        let ev = AgentEvent::ApprovalRequested {
            request_id: req.request_id.clone(),
            tool: req.tool.clone(),
            summary: req.summary.clone(),
            canonical_target: req.canonical_target.clone(),
        };
        events.push(ev.clone());
        emit(AgentStreamEvent::Event(ev));
        emit(AgentStreamEvent::ApprovalNeeded(req.clone()));

        match approvals.wait_for(req.clone(), cancel).await {
            None => {
                let ev = AgentEvent::Cancelled {
                    summary: format!(
                        "Запуск {} отменён во время ожидания подтверждения",
                        spec.display_name
                    ),
                    changed_files: vec![],
                };
                events.push(ev.clone());
                emit(AgentStreamEvent::Event(ev));
                return Ok(AgentRunResult {
                    final_text: format!("Операция {} отменена до запуска.", spec.display_name),
                    events,
                    changed_files: vec![],
                    subtasks: vec![],
                    unverified_subtasks: 0,
                    blocked: false,
                    cancelled: true,
                    completion_outcome: super::CompletionOutcome::Cancelled,
                    telemetry: Default::default(),
                    paused: false,
                    stop_reason: Some(super::PersistentStopReason::ManualStop),
                    ..Default::default()
                });
            }
            Some(dec) => {
                let (ok, note) = approvals.verify_and_consume(&req, &dec);
                let ev = AgentEvent::ApprovalResolved {
                    request_id: req.request_id,
                    approved: ok,
                    reason: note.clone(),
                };
                events.push(ev.clone());
                emit(AgentStreamEvent::Event(ev));
                if !ok {
                    return Ok(AgentRunResult {
                        final_text: note,
                        events,
                        changed_files: vec![],
                        subtasks: vec![],
                        unverified_subtasks: 0,
                        blocked: true,
                        cancelled: false,
                        completion_outcome: super::CompletionOutcome::Blocked,
                        telemetry: Default::default(),
                        paused: false,
                        stop_reason: Some(super::PersistentStopReason::ApprovalRequired),
                        ..Default::default()
                    });
                }
            }
        }
    }

    super::subscriptions::guard_cli(spec.provider, binary, &spec.model_label, None, cancel).await?;
    let step_ev = AgentEvent::Step {
        step: 1,
        max_steps: 1,
        provider: spec.provider,
        model: spec.model_label.clone(),
        summary: format!(
            "Запуск внешнего {} (режим {})",
            spec.display_name, spec.sandbox_label
        ),
    };
    events.push(step_ev.clone());
    emit(AgentStreamEvent::Event(step_ev));
    emit(AgentStreamEvent::Status(format!(
        "{} ({}) выполняет задачу…",
        spec.display_name, spec.sandbox_label
    )));

    let mut cmd = subscription_command(spec.provider, binary);
    let mut input = CliInput::attach(&mut cmd, spec.stdin)?;
    cmd.args(&spec.args)
        .current_dir(guard.root())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let _ = crate::platform::set_parent_death_signal();
            Ok(())
        });
    }

    let mut child = cmd.spawn().with_context(|| {
        format!(
            "Не удалось запустить {} ({})",
            spec.display_name,
            binary.display()
        )
    })?;
    drop(cmd); // Release the parent's copy of the child's pipe reader.
    let pgid = child.id() as libc::pid_t;

    let stdout = child
        .stdout
        .take()
        .with_context(|| format!("Нет stdout {}", spec.display_name))?;
    let stderr = child
        .stderr
        .take()
        .with_context(|| format!("Нет stderr {}", spec.display_name))?;
    let (line_tx, line_rx) = mpsc::channel::<String>();
    let mut out_reader = Some(std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    }));
    let mut err_reader = Some(std::thread::spawn(move || {
        let mut buf = Vec::new();
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if buf.len() < 40 {
                buf.push(line);
            }
        }
        buf
    }));

    let mut live_seat = super::AgentSeat {
        seat_id: "seat-1".into(),
        agent_name: format!("{} · {}", spec.display_name, spec.model_label),
        color_slot: 0,
        owned_paths: vec![],
        pointer: super::VirtualPointer {
            enabled: spec.dynamic_interaction,
            active: spec.dynamic_interaction,
            ..super::VirtualPointer::default()
        },
        keyboard: super::VirtualKeyboard {
            keyboard_id: "kbd-1".into(),
            enabled: spec.dynamic_interaction && policy != AgentPolicy::ReadOnly,
            typing: false,
            last_keys: String::new(),
            ops_count: 0,
        },
        control_live: spec.dynamic_interaction,
        status: "выполняет задачу".into(),
        last_op_tsc: super::asm_accel::asm_read_tsc(),
    };
    emit(AgentStreamEvent::SeatUpdate(live_seat.clone()));

    let mut final_text = String::new();
    let mut changed_files = Vec::new();
    let mut agy = AgyStream::default();
    let mut cancelled = false;
    let start = Instant::now();
    let timeout = Duration::from_secs(300);

    loop {
        while let Ok(line) = line_rx.try_recv() {
            let prev_events = events.len();
            let prev_files = changed_files.len();
            process_external_jsonl_line(
                &mut agy,
                spec.provider,
                &line,
                &mut final_text,
                &mut changed_files,
                &mut events,
                &mut emit,
            );
            if spec.dynamic_interaction
                && (events.len() > prev_events || changed_files.len() > prev_files)
            {
                if let Some(last_file) = changed_files.last() {
                    live_seat.pointer.target_file = Some(last_file.clone());
                    live_seat.pointer.active = true;
                }
                if let Some(ev) = events.last() {
                    match ev {
                        AgentEvent::ToolCall {
                            name, args_summary, ..
                        } => {
                            live_seat.keyboard.typing = live_seat.keyboard.enabled;
                            live_seat.keyboard.ops_count += 1;
                            live_seat.keyboard.last_keys = args_summary.chars().take(48).collect();
                            live_seat.status = format!("инструмент {name}");
                        }
                        AgentEvent::ToolResult { name, summary, .. } => {
                            live_seat.keyboard.typing = false;
                            live_seat.keyboard.ops_count += 1;
                            live_seat.status =
                                format!("{name}: {}", summary.chars().take(40).collect::<String>());
                        }
                        _ => {}
                    }
                }
                live_seat.last_op_tsc = super::asm_accel::asm_read_tsc();
                emit(AgentStreamEvent::SeatUpdate(live_seat.clone()));
            }
        }
        if cancel.is_cancelled() {
            super::tools::kill_process_group(pgid, &mut child);
            cancelled = true;
            break;
        }
        if let Some(status) = child.try_wait()? {
            if let Some(h) = out_reader.take() {
                let _ = h.join();
            }
            while let Ok(line) = line_rx.try_recv() {
                process_external_jsonl_line(
                    &mut agy,
                    spec.provider,
                    &line,
                    &mut final_text,
                    &mut changed_files,
                    &mut events,
                    &mut emit,
                );
            }
            let err_lines = err_reader
                .take()
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            if !status.success() || agy.failure().is_some() {
                live_seat.keyboard.typing = false;
                live_seat.pointer.active = false;
                live_seat.control_live = false;
                live_seat.status = "ошибка".into();
                emit(AgentStreamEvent::SeatUpdate(live_seat));
                let diagnostics = err_lines.join("\n");
                let detail = agy
                    .failure()
                    .unwrap_or_else(|| cli_diagnostic(spec.provider, &diagnostics));
                bail!(
                    "{} завершился с ошибкой ({status}){}",
                    spec.display_name,
                    if detail.trim().is_empty() {
                        String::new()
                    } else {
                        format!(": {detail}")
                    }
                );
            }
            break;
        }
        if start.elapsed() > timeout {
            super::tools::kill_process_group(pgid, &mut child);
            live_seat.keyboard.typing = false;
            live_seat.pointer.active = false;
            live_seat.control_live = false;
            live_seat.status = "таймаут".into();
            emit(AgentStreamEvent::SeatUpdate(live_seat));
            bail!(
                "{} превысил таймаут 300 с и был остановлен",
                spec.display_name
            );
        }
        tokio::time::sleep(input.pump(30)).await;
    }

    live_seat.keyboard.typing = false;
    live_seat.pointer.active = false;
    live_seat.control_live = false;
    live_seat.status = if cancelled {
        "отменён"
    } else {
        "завершён"
    }
    .into();
    live_seat.last_op_tsc = super::asm_accel::asm_read_tsc();
    emit(AgentStreamEvent::SeatUpdate(live_seat));

    if cancelled {
        drop(out_reader.take());
        drop(err_reader.take());
        let ev = AgentEvent::Cancelled {
            summary: format!(
                "{} остановлен пользователем; группа дочерних процессов завершена",
                spec.display_name
            ),
            changed_files: changed_files.clone(),
        };
        events.push(ev.clone());
        emit(AgentStreamEvent::Event(ev));
        return Ok(AgentRunResult {
            final_text: if final_text.is_empty() {
                format!(
                    "Выполнение {} остановлено пользователем.",
                    spec.display_name
                )
            } else {
                final_text
            },
            events,
            changed_files,
            subtasks: vec![],
            unverified_subtasks: 0,
            blocked: false,
            cancelled: true,
            completion_outcome: super::CompletionOutcome::Cancelled,
            telemetry: Default::default(),
            paused: false,
            stop_reason: Some(super::PersistentStopReason::ManualStop),
            ..Default::default()
        });
    }

    let done_ev = AgentEvent::Completed {
        summary: format!("{} завершил задачу", spec.display_name),
        changed_files: changed_files.clone(),
    };
    events.push(done_ev.clone());
    emit(AgentStreamEvent::Event(done_ev));

    Ok(AgentRunResult {
        final_text: if final_text.trim().is_empty() {
            format!("{} завершился без текстового сообщения.", spec.display_name)
        } else {
            final_text
        },
        events,
        changed_files,
        subtasks: vec![],
        unverified_subtasks: 0,
        blocked: false,
        cancelled: false,
        completion_outcome: super::CompletionOutcome::Completed,
        telemetry: Default::default(),
        paused: false,
        stop_reason: Some(super::PersistentStopReason::CompletedVerified),
        ..Default::default()
    })
}

// agy 1.6 stream-json is NDJSON with an authoritative terminal result.
// Retain legacy --output-format stream-json compatibility for older CLIs.
#[derive(Default)]
enum AgyStream {
    #[default]
    Legacy,
    InProgress,
    Completed,
    Failed(String),
}

impl AgyStream {
    fn failure(&self) -> Option<&str> {
        match self {
            Self::Failed(message) => Some(message),
            Self::InProgress => Some("Antigravity CLI не прислал итоговый result"),
            _ => None,
        }
    }

    fn consume(
        &mut self,
        frame: &Value,
        text: &mut String,
        emit: &mut impl FnMut(AgentStreamEvent),
    ) {
        if matches!(self, Self::Completed | Self::Failed(_)) {
            return;
        }
        *self = Self::InProgress;
        match frame["event"].as_str() {
            Some("step_update") if frame["step_update"]["step_type"] == "agent_response" => {
                if let Some(delta) = frame["step_update"]["text_delta"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    text.push_str(delta);
                    emit(AgentStreamEvent::TextDelta(delta.into()));
                }
            }
            Some("result") => {
                let result = &frame["result"];
                if result["status"] != "SUCCESS" || !result["response"].is_string() {
                    let message = result["error"].as_str().unwrap_or("error");
                    *self = Self::Failed(cli_diagnostic(ProviderKind::AgyCli, message).into());
                    return;
                }
                let response = result["response"].as_str().unwrap_or_default();
                if let Some(suffix) = response
                    .strip_prefix(text.as_str())
                    .filter(|s| !s.is_empty())
                {
                    emit(AgentStreamEvent::TextDelta(suffix.into()));
                }
                *text = response.into();
                *self = Self::Completed;
            }
            _ => {}
        }
    }
}

fn process_external_jsonl_line(
    agy: &mut AgyStream,
    provider: ProviderKind,
    line: &str,
    final_text: &mut String,
    changed_files: &mut Vec<String>,
    events: &mut Vec<AgentEvent>,
    emit: &mut impl FnMut(AgentStreamEvent),
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    if provider == ProviderKind::CodexCli {
        process_codex_value(&v, final_text, changed_files, events, emit);
        return;
    }
    if provider == ProviderKind::AgyCli && v["event"].is_string() {
        agy.consume(&v, final_text, emit);
        return;
    }
    // Claude / legacy Agy stream-json (assistant content blocks, result, error)
    let kind = v["type"].as_str().unwrap_or("");
    match kind {
        "assistant" => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                for b in blocks {
                    match b["type"].as_str().unwrap_or("") {
                        "text" => {
                            if let Some(txt) = b["text"].as_str()
                                && !txt.is_empty()
                            {
                                if !final_text.is_empty() {
                                    final_text.push('\n');
                                    emit(AgentStreamEvent::TextDelta("\n".into()));
                                }
                                final_text.push_str(txt);
                                emit(AgentStreamEvent::TextDelta(txt.to_string()));
                            }
                        }
                        "tool_use" => {
                            let name = b["name"].as_str().unwrap_or("tool");
                            let args = serde_json::to_string(&b["input"]).unwrap_or_default();
                            let ev = AgentEvent::ToolCall {
                                id: b["id"].as_str().unwrap_or("ext-call").into(),
                                name: format!("{}.{name}", provider.short_label()),
                                args_summary: args.chars().take(200).collect(),
                                policy_note: provider.execution_origin().label_ru().into(),
                            };
                            events.push(ev.clone());
                            emit(AgentStreamEvent::Event(ev));
                        }
                        _ => {}
                    }
                }
            } else if let Some(txt) = v["text"].as_str()
                && !txt.is_empty()
            {
                final_text.push_str(txt);
                emit(AgentStreamEvent::TextDelta(txt.to_string()));
            }
        }
        "content_block_delta" => {
            if let Some(txt) = v["delta"]["text"].as_str()
                && !txt.is_empty()
            {
                final_text.push_str(txt);
                emit(AgentStreamEvent::TextDelta(txt.to_string()));
            }
        }
        "user" => {
            if let Some(blocks) = v["message"]["content"].as_array() {
                for b in blocks {
                    if b["type"].as_str() == Some("tool_result") {
                        let out = b["content"].as_str().unwrap_or("");
                        let ev = AgentEvent::ToolResult {
                            id: b["tool_use_id"].as_str().unwrap_or("ext-res").into(),
                            name: format!("{}.tool", provider.short_label()),
                            ok: !b["is_error"].as_bool().unwrap_or(false),
                            summary: "Внешний инструмент CLI".into(),
                            output_preview: out.chars().take(400).collect(),
                            changed_files: vec![],
                            diff_preview: None,
                        };
                        events.push(ev.clone());
                        emit(AgentStreamEvent::Event(ev));
                    }
                }
            }
        }
        "result" => {
            if let Some(txt) = v["result"].as_str()
                && final_text.trim().is_empty()
                && !txt.trim().is_empty()
            {
                final_text.push_str(txt);
                emit(AgentStreamEvent::TextDelta(txt.to_string()));
            }
        }
        "error" => {
            if let Some(msg) = v["error"]["message"]
                .as_str()
                .or_else(|| v["message"].as_str())
            {
                let ev = AgentEvent::Blocked {
                    reason: format!("{}: {}", provider.label_en(), cli_diagnostic(provider, msg)),
                };
                events.push(ev.clone());
                emit(AgentStreamEvent::Event(ev));
            }
        }
        _ => {}
    }
}

fn process_codex_value(
    v: &Value,
    final_text: &mut String,
    changed_files: &mut Vec<String>,
    events: &mut Vec<AgentEvent>,
    emit: &mut impl FnMut(AgentStreamEvent),
) {
    let kind = v["type"].as_str().unwrap_or("");
    match kind {
        "item.completed" | "item.updated" => {
            let item = &v["item"];
            let item_type = item["type"].as_str().unwrap_or("");
            match item_type {
                "agent_message" => {
                    if let Some(txt) = item["text"].as_str()
                        && !txt.is_empty()
                    {
                        if !final_text.is_empty() {
                            final_text.push('\n');
                            emit(AgentStreamEvent::TextDelta("\n".into()));
                        }
                        final_text.push_str(txt);
                        emit(AgentStreamEvent::TextDelta(txt.to_string()));
                    }
                }
                "command_execution" => {
                    let cmd = item["command"].as_str().unwrap_or("command");
                    let code = item["exit_code"].as_i64();
                    let out = item["aggregated_output"].as_str().unwrap_or("");
                    let ev = AgentEvent::ToolResult {
                        id: item["id"].as_str().unwrap_or("codex-cmd").into(),
                        name: "codex.command".into(),
                        ok: code.unwrap_or(0) == 0,
                        summary: format!("{cmd} (exit {:?})", code.unwrap_or(0)),
                        output_preview: out.chars().take(400).collect(),
                        changed_files: vec![],
                        diff_preview: None,
                    };
                    events.push(ev.clone());
                    emit(AgentStreamEvent::Event(ev));
                }
                "file_change" => {
                    let mut paths = Vec::new();
                    if let Some(changes) = item["changes"].as_array() {
                        for c in changes {
                            if let Some(p) = c["path"].as_str() {
                                paths.push(p.to_string());
                                if !changed_files.iter().any(|x| x == p) {
                                    changed_files.push(p.to_string());
                                }
                            }
                        }
                    }
                    let ev = AgentEvent::ToolResult {
                        id: item["id"].as_str().unwrap_or("codex-file").into(),
                        name: "codex.file_change".into(),
                        ok: true,
                        summary: format!("Изменено файлов: {}", paths.len()),
                        output_preview: paths.join(", "),
                        changed_files: paths,
                        diff_preview: None,
                    };
                    events.push(ev.clone());
                    emit(AgentStreamEvent::Event(ev));
                }
                _ => {}
            }
        }
        "error" => {
            if let Some(msg) = v["message"].as_str() {
                let ev = AgentEvent::Blocked {
                    reason: format!("Codex CLI: {}", cli_diagnostic(ProviderKind::CodexCli, msg)),
                };
                events.push(ev.clone());
                emit(AgentStreamEvent::Event(ev));
            }
        }
        _ => {}
    }
}

/// Нормализует имя модели перед передачей во внешний CLI (`codex`, `claude`, `agy`):
/// отбрасывает служебные заглушки и имена локальных GGUF-файлов, чтобы CLI использовал модель своего профиля.
pub fn normalize_cli_model_arg(_provider: ProviderKind, raw_model: &str) -> Option<String> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.ends_with(".gguf")
        || low.ends_with(".safetensors")
        || matches!(
            low.as_str(),
            "auto"
                | "default"
                | "gemma26"
                | "glm30"
                | "codex"
                | "codex-cli"
                | "codex-auto"
                | "codex-default"
                | "claude"
                | "claude-code"
                | "claude-cli"
                | "claude-auto"
                | "claude-default"
                | "agy"
                | "antigravity"
                | "agy-cli"
                | "agy-auto"
                | "agy-default"
        )
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn strip_ansi_sequences(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
                continue;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Разбирает вывод `agy models` (включая спиннеры `\r⠋ Fetching...` и ANSI-последовательности)
/// в пары `(model_id, display_title)`, ставя флагманские и High-модели выше medium/low.
pub fn parse_agy_models_output(raw: &str) -> Vec<(String, String)> {
    let mut items: Vec<(String, String)> = Vec::new();
    for raw_line in raw.lines() {
        let last_cr = raw_line.rsplit('\r').next().unwrap_or(raw_line);
        let clean = strip_ansi_sequences(last_cr);
        let trimmed = clean.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || trimmed.starts_with("Usage:")
            || trimmed.starts_with("Flags:")
            || trimmed.starts_with("List available")
            || trimmed.contains("Fetching available models")
        {
            continue;
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let Some(id) = parts.next() else {
            continue;
        };
        let display = parts.next().map(str::trim).unwrap_or("");
        if id.len() < 3
            || (!id.contains('-') && !id.contains('.'))
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            || display.is_empty()
        {
            continue;
        }
        if !items.iter().any(|(existing, _)| existing == id) {
            items.push((id.to_string(), display.to_string()));
        }
    }

    let mut indexed: Vec<(usize, (String, String))> = items.into_iter().enumerate().collect();
    indexed.sort_by_key(|(orig_idx, (id, _))| {
        let low = id.to_ascii_lowercase();
        let effort_rank = if low.ends_with("-high") || low.ends_with("-xhigh") {
            0usize
        } else if low.ends_with("-medium") {
            2usize
        } else if low.ends_with("-low") {
            3usize
        } else {
            1usize
        };
        (effort_rank, *orig_idx)
    });
    indexed.into_iter().map(|(_, pair)| pair).collect()
}

pub(crate) fn run_command_stdout_bounded(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<String> {
    command_stdout_bounded(Command::new(bin), args, timeout)
}

fn command_stdout_bounded(mut cmd: Command, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = out.read_to_string(&mut buf);
            buf
        })
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => break,
        }
    }
    stdout_handle.and_then(|h| h.join().ok())
}

fn run_command_status_bounded(
    provider: ProviderKind,
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<(bool, String)> {
    let mut child = {
        let mut attempts = 0usize;
        loop {
            match subscription_command(provider, bin)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => break c,
                Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 10 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
    };
    let stdout_handle = child.stdout.take().map(|mut out| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = out.read_to_string(&mut buf);
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = err.read_to_string(&mut buf);
            buf
        })
    });
    let started = Instant::now();
    let mut timed_out = false;
    let mut ok = false;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                ok = status.success();
                break;
            }
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                timed_out = true;
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                timed_out = true;
                break;
            }
        }
    }
    let out = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let err = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if timed_out {
        return None;
    }
    let combined = format!("{out}\n{err}");
    Some((ok, combined))
}

/// Статус авторизации официальной подписки через её собственный CLI (без чтения файлов токенов).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionAuthStatus {
    pub provider: ProviderKind,
    pub id: String,
    pub binary: String,
    pub installed: bool,
    pub authenticated: Option<bool>,
    pub summary_ru: String,
    pub login_command: String,
}

/// Проверяет статус входа через официальную подкоманду CLI (без чтения `~/.codex/auth.json`, `~/.claude`, `~/.gemini`).
pub fn probe_subscription_auth_with_binary(
    provider: ProviderKind,
    binary: Option<&Path>,
) -> SubscriptionAuthStatus {
    let (id, bin_name, login_command) = match provider {
        ProviderKind::CodexCli => ("codex", "codex", "kaic auth codex"),
        ProviderKind::ClaudeCli => ("claude_cli", "claude", "kaic auth claude"),
        ProviderKind::AgyCli => ("agy", "agy", "kaic auth agy"),
        _ => {
            return SubscriptionAuthStatus {
                provider,
                id: provider.short_label().to_string(),
                binary: String::new(),
                installed: false,
                authenticated: None,
                summary_ru: "не является CLI-подпиской".into(),
                login_command: String::new(),
            };
        }
    };
    let Some(bin) = binary else {
        return SubscriptionAuthStatus {
            provider,
            id: id.into(),
            binary: bin_name.into(),
            installed: false,
            authenticated: None,
            summary_ru: "CLI не найден в PATH".into(),
            login_command: login_command.into(),
        };
    };
    let timeout = Duration::from_secs(2);
    let (authenticated, summary_ru) = match provider {
        ProviderKind::CodexCli => {
            match run_command_status_bounded(provider, bin, &["login", "status"], timeout) {
                Some((ok, output)) => {
                    let low = output.to_ascii_lowercase();
                    if ok
                        && low.lines().any(|line| {
                            matches!(
                                line.trim(),
                                "logged in using chatgpt" | "logged in with chatgpt"
                            )
                        })
                    {
                        (Some(true), "авторизован (ChatGPT)".into())
                    } else {
                        (Some(false), "требуется вход: kaic auth codex".into())
                    }
                }
                None => (None, "статус не определён (таймаут CLI)".into()),
            }
        }
        ProviderKind::ClaudeCli => {
            match run_command_status_bounded(provider, bin, &["auth", "status"], timeout) {
                Some((ok, output)) => {
                    let low = output.to_ascii_lowercase();
                    let explicitly_out = low.contains("\"loggedin\": false")
                        || low.contains("\"loggedin\":false")
                        || low.contains("not logged in");
                    if ok && !explicitly_out {
                        (Some(true), "авторизован (Claude)".into())
                    } else {
                        (Some(false), "требуется вход: kaic auth claude".into())
                    }
                }
                None => (None, "статус не определён (таймаут CLI)".into()),
            }
        }
        ProviderKind::AgyCli => {
            match run_command_status_bounded(provider, bin, &["login", "--status"], timeout) {
                Some((ok, _output)) => {
                    // Никогда не копируем email или содержимое ответа в логи/JSON.
                    if ok {
                        (Some(true), "авторизован (Google OAuth)".into())
                    } else {
                        (Some(false), "требуется вход: kaic auth agy".into())
                    }
                }
                None => (None, "статус не определён (таймаут CLI)".into()),
            }
        }
        _ => unreachable!(),
    };
    SubscriptionAuthStatus {
        provider,
        id: id.into(),
        binary: bin_name.into(),
        installed: true,
        authenticated,
        summary_ru,
        login_command: login_command.into(),
    }
}

pub fn probe_subscription_auth_status(provider: ProviderKind) -> SubscriptionAuthStatus {
    let binary = provider.subscription_binary().and_then(find_in_path);
    probe_subscription_auth_with_binary(provider, binary.as_deref())
}

static SUB_AUTH_CACHE: OnceLock<Mutex<Vec<SubscriptionAuthStatus>>> = OnceLock::new();
static SUB_AUTH_PROBE: ProbeSlot = ProbeSlot::new();

pub fn cached_subscription_auth_statuses() -> Vec<SubscriptionAuthStatus> {
    SUB_AUTH_CACHE
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Фоново обновляет кэш статусов входа подписок (`codex`, `claude`, `agy`), не блокируя TUI.
pub fn refresh_subscription_auth_async(on_update: Arc<dyn Fn() + Send + Sync>) {
    if !SUB_AUTH_PROBE.try_begin(Duration::from_secs(30)) {
        return;
    }
    std::thread::spawn(move || {
        let fresh = [
            ProviderKind::CodexCli,
            ProviderKind::ClaudeCli,
            ProviderKind::AgyCli,
        ]
        .into_iter()
        .map(probe_subscription_auth_status)
        .collect::<Vec<_>>();
        let changed = SUB_AUTH_CACHE
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .map(|mut g| {
                let differs = *g != fresh;
                *g = fresh;
                differs
            })
            .unwrap_or(false);
        SUB_AUTH_PROBE.finish();
        if changed {
            on_update();
        }
    });
}

/// Признак устаревшей модели по описанию, которое отдаёт сам CLI (без захардкоженных имён).
pub fn is_legacy_model_desc(desc: &str) -> bool {
    let low = desc.trim().to_ascii_lowercase();
    low.starts_with("legacy") || low.starts_with("older") || low.contains("(устар")
}

/// Разбирает JSON-каталог `codex debug models` ровно так, как его отдаёт установленный CLI:
/// все модели с `visibility != "hide"`, порядок по `priority`, имя и описание — из каталога.
pub fn parse_codex_models_json(raw: &str) -> Vec<(String, String, String)> {
    super::reasoning::ingest_codex_models_json_metadata(raw);
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(models) = val.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut rows: Vec<(u64, usize, String, String, String)> = Vec::new();
    for (orig_idx, m) in models.iter().enumerate() {
        let visibility = m
            .get("visibility")
            .and_then(Value::as_str)
            .unwrap_or("list");
        if visibility == "hide" {
            continue;
        }
        let slug = m
            .get("slug")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let display_name = m
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if slug.is_empty() {
            continue;
        }
        let title = if display_name.is_empty() {
            slug
        } else {
            display_name
        };
        let desc = m
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_end_matches('.')
            .to_string();
        let priority = m
            .get("priority")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        rows.push((
            priority,
            orig_idx,
            slug.to_string(),
            title.to_string(),
            desc,
        ));
    }
    rows.sort_by_key(|(p, i, _, _, _)| (*p, *i));
    rows.into_iter()
        .map(|(_, _, slug, title, desc)| (slug, title, desc))
        .collect()
}

fn rfind_bytes_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    // Каталог лежит ближе к концу бинарника — ищем с конца, это заметно быстрее.
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn find_bytes_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn extract_quoted_field(segment: &str, key: &str) -> Option<String> {
    let unquoted_pat = format!("{key}:\"");
    let quoted_pat = format!("\"{key}\":\"");
    let start = segment
        .find(&unquoted_pat)
        .map(|i| i + unquoted_pat.len())
        .or_else(|| segment.find(&quoted_pat).map(|i| i + quoted_pat.len()))?;
    let rest = &segment[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn extract_context_window(segment: &str) -> Option<String> {
    let start = segment.find("window:")? + "window:".len();
    let raw: String = segment[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let tokens: f64 = raw.parse().ok()?;
    Some(if tokens >= 1_000_000.0 {
        format!("{}M контекст", (tokens / 1_000_000.0).round() as u64)
    } else {
        format!("{}K контекст", (tokens / 1000.0).round() as u64)
    })
}

/// Извлекает актуальные модели (`latest_per_family`) из публичного встроенного каталога
/// установленного бинарника `claude`. Имена, порядок и описание (контекст, срез знаний)
/// берутся из каталога CLI; пользовательские файлы `~/.claude` не читаются.
pub fn parse_claude_binary_catalog(bytes: &[u8]) -> Vec<(String, String, String)> {
    let marker = b"Hand-maintained baked-in model catalog";
    let Some(start_idx) = rfind_bytes_subsequence(bytes, marker) else {
        return Vec::new();
    };
    let tail = &bytes[start_idx..bytes.len().min(start_idx + 98_304)];
    let end_rel = find_bytes_subsequence(tail, b"alias_migration:")
        .map(|i| (i + 64).min(tail.len()))
        .unwrap_or(tail.len());
    let chunk = String::from_utf8_lossy(&tail[..end_rel]);

    let Some(lpf_start) = chunk.find("latest_per_family:{") else {
        return Vec::new();
    };
    let lpf_after = &chunk[lpf_start + "latest_per_family:{".len()..];
    let Some(lpf_end) = lpf_after.find('}') else {
        return Vec::new();
    };
    let lpf_body = &lpf_after[..lpf_end];

    // id -> (заголовок, описание из метаданных каталога)
    let mut meta: Vec<(String, String, String)> = Vec::new();
    let mut scan = chunk.as_ref();
    while let Some(pos) = scan.find("{id:\"") {
        let rest = &scan[pos + 5..];
        let next = rest.find("{id:\"").map(|n| n + 5).unwrap_or(rest.len());
        let entry_slice = &scan[pos..pos + next.min(scan.len() - pos)];
        if let (Some(id), Some(display)) = (
            extract_quoted_field(entry_slice, "id"),
            extract_quoted_field(entry_slice, "display_name"),
        ) {
            let title = if display.starts_with("Claude ") {
                display
            } else {
                format!("Claude {display}")
            };
            let mut parts: Vec<String> = Vec::new();
            if let Some(ctx) = extract_context_window(entry_slice) {
                parts.push(ctx);
            }
            if let Some(cutoff) = extract_quoted_field(entry_slice, "knowledge_cutoff") {
                parts.push(format!("знания до {cutoff}"));
            }
            meta.push((id, title, parts.join(" · ")));
        }
        scan = rest;
    }

    let mut out: Vec<(String, String, String)> = Vec::new();
    for pair in lpf_body.split(',') {
        let Some((raw_fam, raw_val)) = pair.split_once(':') else {
            continue;
        };
        let family = raw_fam.trim().trim_matches('"');
        let model_id = raw_val.trim().trim_matches('"').trim();
        if family.is_empty() || model_id.is_empty() || out.iter().any(|(id, _, _)| id == model_id) {
            continue;
        }
        let (title, desc) = meta
            .iter()
            .find(|(id, _, _)| id == model_id)
            .map(|(_, t, d)| (t.clone(), d.clone()))
            .unwrap_or_else(|| (model_id.to_string(), String::new()));
        out.push((model_id.to_string(), title, desc));
    }
    out
}

static AGY_MODELS_CACHE: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();
static CODEX_MODELS_CACHE: OnceLock<Mutex<Vec<(String, String, String)>>> = OnceLock::new();
static CLAUDE_MODELS_CACHE: OnceLock<Mutex<Vec<(String, String, String)>>> = OnceLock::new();
static API_MODELS_CACHE: OnceLock<Mutex<Vec<(ProviderKind, String, String)>>> = OnceLock::new();
static CLAUDE_BIN_STAMP: OnceLock<Mutex<Option<(PathBuf, u64, std::time::SystemTime)>>> =
    OnceLock::new();

/// Состояние фонового опроса одного источника моделей (без гонок и без повторных запусков).
struct ProbeSlot {
    in_flight: AtomicBool,
    last_done: Mutex<Option<Instant>>,
}

impl ProbeSlot {
    const fn new() -> Self {
        Self {
            in_flight: AtomicBool::new(false),
            last_done: Mutex::new(None),
        }
    }

    /// Захватывает слот, если опрос не идёт и прошло не меньше `min_interval`.
    fn try_begin(&self, min_interval: Duration) -> bool {
        let fresh = self
            .last_done
            .lock()
            .map(|g| g.is_some_and(|t| t.elapsed() < min_interval))
            .unwrap_or(false);
        if fresh {
            return false;
        }
        !self.in_flight.swap(true, Ordering::SeqCst)
    }

    fn finish(&self) {
        if let Ok(mut g) = self.last_done.lock() {
            *g = Some(Instant::now());
        }
        self.in_flight.store(false, Ordering::SeqCst);
    }

    fn is_in_flight(&self) -> bool {
        self.in_flight.load(Ordering::SeqCst)
    }
}

static CODEX_PROBE: ProbeSlot = ProbeSlot::new();
static CLAUDE_PROBE: ProbeSlot = ProbeSlot::new();
static AGY_PROBE: ProbeSlot = ProbeSlot::new();
static API_PROBE: ProbeSlot = ProbeSlot::new();

/// Минимальный интервал между повторными опросами каталога при каждом открытии выбора модели.
const MODEL_REFRESH_INTERVAL: Duration = Duration::from_secs(20);

fn agy_cache() -> &'static Mutex<Vec<(String, String)>> {
    AGY_MODELS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn codex_cache() -> &'static Mutex<Vec<(String, String, String)>> {
    CODEX_MODELS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn claude_cache() -> &'static Mutex<Vec<(String, String, String)>> {
    CLAUDE_MODELS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn api_cache() -> &'static Mutex<Vec<(ProviderKind, String, String)>> {
    API_MODELS_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn seed_agy_models_cache(models: Vec<(String, String)>) {
    if models.is_empty() {
        return;
    }
    if let Ok(mut guard) = agy_cache().lock() {
        for (id, display) in models {
            if !guard.iter().any(|(existing, _)| existing == &id) {
                guard.push((id, display));
            }
        }
    }
}

pub fn cached_agy_models() -> Vec<(String, String)> {
    agy_cache()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn seed_codex_models_cache(models: Vec<(String, String, String)>) {
    if models.is_empty() {
        return;
    }
    if let Ok(mut guard) = codex_cache().lock()
        && guard.is_empty()
    {
        *guard = models;
    }
}

pub fn cached_codex_models() -> Vec<(String, String, String)> {
    codex_cache()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

pub fn seed_claude_models_cache(models: Vec<(String, String, String)>) {
    if models.is_empty() {
        return;
    }
    if let Ok(mut guard) = claude_cache().lock()
        && guard.is_empty()
    {
        *guard = models;
    }
}

pub fn cached_claude_models() -> Vec<(String, String, String)> {
    claude_cache()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// Модели прямых HTTP API, полученные из `GET /v1/models` (только при заданном ключе и согласии).
/// Возвращает `(provider, model_id, display_title)`.
pub fn cached_api_models() -> Vec<(ProviderKind, String, String)> {
    api_cache()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// Идёт ли сейчас фоновый опрос каталога моделей данного провайдера.
pub fn models_loading(kind: ProviderKind) -> bool {
    match kind {
        ProviderKind::CodexCli => CODEX_PROBE.is_in_flight(),
        ProviderKind::ClaudeCli => CLAUDE_PROBE.is_in_flight(),
        ProviderKind::AgyCli => AGY_PROBE.is_in_flight(),
        ProviderKind::OpenAiCompat | ProviderKind::AnthropicApi | ProviderKind::GeminiApi => {
            API_PROBE.is_in_flight()
        }
        _ => false,
    }
}

fn strip_agy_effort_suffix<'a>(id: &'a str, display: &'a str) -> (&'a str, &'a str) {
    let base_id = ["-xhigh", "-high", "-medium", "-low"]
        .iter()
        .find_map(|s| id.strip_suffix(s))
        .unwrap_or(id);
    let base_display = [" (XHigh)", " (High)", " (Medium)", " (Low)"]
        .iter()
        .find_map(|s| display.strip_suffix(s))
        .unwrap_or(display);
    (base_id, base_display)
}

/// Убирает дубли по уровням усилий (`Low`/`Medium`/`High`/`XHigh`) из списка `agy models`,
/// чтобы выбор модели показывал только чистые модели, а уровень усилий задавался отдельно.
pub fn deduplicate_agy_models(raw: &[(String, String)]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (id, display) in raw {
        let (base_id, base_display) = strip_agy_effort_suffix(id, display);
        if !out.iter().any(|(existing, _)| existing == base_id) {
            out.push((base_id.to_string(), base_display.to_string()));
        }
    }
    out
}

/// Подбирает точный идентификатор модели `agy` строго по нативному имени уровня
/// среди реально полученных вариантов из `agy models` без искусственного маппинга.
pub fn resolve_agy_model_for_native_effort(raw_model: &str, effort: Option<&str>) -> String {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let raw = cached_agy_models();
    let (base_id, _) = strip_agy_effort_suffix(trimmed, trimmed);
    if let Some(eff) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = format!("{base_id}-{}", eff.to_ascii_lowercase());
        if let Some((exact, _)) = raw
            .iter()
            .find(|(id, _)| id.eq_ignore_ascii_case(&candidate))
        {
            return exact.clone();
        }
    }
    if let Some((exact, _)) = raw.iter().find(|(id, _)| id.eq_ignore_ascii_case(trimmed)) {
        return exact.clone();
    }
    if let Some((exact, _)) = raw.iter().find(|(id, _)| id.eq_ignore_ascii_case(base_id)) {
        return exact.clone();
    }
    trimmed.to_string()
}

/// Подбирает точный идентификатор модели `agy` для `ReasoningEffort`
/// строго без искусственных маппингов (например, `XHigh` не подменяется на `-high`).
pub fn resolve_agy_model_for_effort(raw_model: &str, effort: ReasoningEffort) -> String {
    let eff = match effort {
        ReasoningEffort::Auto => None,
        other => Some(other.id()),
    };
    resolve_agy_model_for_native_effort(raw_model, eff)
}

/// Каталог моделей подключённого подписочного CLI ровно в том виде, в котором его отдаёт
/// сам установленный CLI (`codex debug models`, встроенный каталог `claude`, `agy models`).
/// Варианты усилий (`effort`) не дублируются в списке моделей — они задаются отдельно в настройках.
/// Возвращает `(model_id, display_title, short_desc)`.
pub fn cli_models_for_provider(kind: ProviderKind) -> Vec<(String, String, String)> {
    let (mut list, auto_row): (Vec<(String, String, String)>, (&str, &str, &str)) = match kind {
        ProviderKind::CodexCli => (
            cached_codex_models(),
            ("codex-auto", "Codex · Авто", "модель из профиля Codex"),
        ),
        ProviderKind::ClaudeCli => (
            cached_claude_models(),
            (
                "claude-auto",
                "Claude · Авто",
                "модель из профиля Claude Code",
            ),
        ),
        ProviderKind::AgyCli => (
            deduplicate_agy_models(&cached_agy_models())
                .into_iter()
                .map(|(id, display)| {
                    let desc = format!("agy · {id}");
                    (id, display, desc)
                })
                .collect(),
            ("agy-auto", "Antigravity · Авто", "модель из профиля agy"),
        ),
        _ => return Vec::new(),
    };
    list.push((auto_row.0.into(), auto_row.1.into(), auto_row.2.into()));
    list
}

fn probe_codex_models(bin: &Path) -> Vec<(String, String, String)> {
    let live = command_stdout_bounded(
        subscription_command(ProviderKind::CodexCli, bin),
        &["debug", "models"],
        Duration::from_secs(6),
    )
    .map(|raw| parse_codex_models_json(&raw))
    .unwrap_or_default();
    if !live.is_empty() {
        return live;
    }
    command_stdout_bounded(
        subscription_command(ProviderKind::CodexCli, bin),
        &["debug", "models", "--bundled"],
        Duration::from_secs(3),
    )
    .map(|raw| parse_codex_models_json(&raw))
    .unwrap_or_default()
}

fn probe_claude_models(bin: &Path) -> Option<Vec<(String, String, String)>> {
    let real = std::fs::canonicalize(bin).unwrap_or_else(|_| bin.to_path_buf());
    let md = std::fs::metadata(&real).ok()?;
    let stamp = (
        real.clone(),
        md.len(),
        md.modified().unwrap_or(std::time::UNIX_EPOCH),
    );
    let stamp_lock = CLAUDE_BIN_STAMP.get_or_init(|| Mutex::new(None));
    let unchanged = stamp_lock
        .lock()
        .map(|g| g.as_ref() == Some(&stamp))
        .unwrap_or(false);
    if unchanged && !cached_claude_models().is_empty() {
        // Бинарник не менялся с прошлого разбора — каталог тот же.
        return None;
    }
    let bytes = std::fs::read(&real).ok()?;
    let parsed = parse_claude_binary_catalog(&bytes);
    if let Ok(mut g) = stamp_lock.lock() {
        *g = Some(stamp);
    }
    Some(parsed)
}

fn api_key_from_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| {
        std::env::var(n)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

async fn fetch_api_models(allow_external: bool) -> Vec<(ProviderKind, String, String)> {
    let mut out: Vec<(ProviderKind, String, String)> = Vec::new();
    if !allow_external {
        return out;
    }
    let Ok(http) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return out;
    };

    let anthropic_models = "https://api.anthropic.com/v1/models?limit=100";
    if let Some(key) =
        super::resolve_api_key_for_endpoint(ProviderKind::AnthropicApi, anthropic_models, None)
        && let Ok(resp) = http
            .get(anthropic_models)
            .header("x-api-key", key.expose())
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
        && resp.status().is_success()
        && let Ok(body) = resp.json::<Value>().await
    {
        for m in body["data"].as_array().into_iter().flatten() {
            if let Some(id) = m["id"].as_str() {
                let title = m["display_name"].as_str().unwrap_or(id).to_string();
                out.push((ProviderKind::AnthropicApi, id.to_string(), title));
            }
        }
    }

    let base = std::env::var("OPENAI_BASE_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| v.starts_with("https://"))
        .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
    if let Some(key) = super::resolve_api_key_for_endpoint(ProviderKind::OpenAiCompat, &base, None)
        && let Ok(resp) = http
            .get(format!("{base}/models"))
            .bearer_auth(key.expose())
            .send()
            .await
        && resp.status().is_success()
        && let Ok(body) = resp.json::<Value>().await
    {
        for m in body["data"].as_array().into_iter().flatten() {
            if let Some(id) = m["id"].as_str() {
                out.push((ProviderKind::OpenAiCompat, id.to_string(), id.to_string()));
            }
        }
    }

    let gemini_models = "https://generativelanguage.googleapis.com/v1beta/models";
    if let Some(key) =
        super::resolve_api_key_for_endpoint(ProviderKind::GeminiApi, gemini_models, None)
        && let Ok(resp) = http
            .get(gemini_models)
            .header("x-goog-api-key", key.expose())
            .send()
            .await
        && resp.status().is_success()
        && let Ok(body) = resp.json::<Value>().await
    {
        for m in body["models"].as_array().into_iter().flatten() {
            let supports_gen = m["supportedGenerationMethods"]
                .as_array()
                .is_none_or(|methods| {
                    methods
                        .iter()
                        .any(|v| v.as_str() == Some("generateContent"))
                });
            if !supports_gen {
                continue;
            }
            if let Some(name) = m["name"].as_str() {
                let id = name.strip_prefix("models/").unwrap_or(name).trim();
                if !id.is_empty() {
                    let title = m["displayName"].as_str().unwrap_or(id).to_string();
                    out.push((ProviderKind::GeminiApi, id.to_string(), title));
                }
            }
        }
    }
    out
}

/// Фоново обновляет каталоги моделей всех подключённых источников: `codex`, `claude`, `agy`
/// и (при заданных ключах и согласии на внешние сервисы) прямых HTTP API.
/// Повторные вызовы безопасны: каждый источник опрашивается не чаще раза в 20 секунд
/// и никогда не запускается параллельно сам с собой. `on_update` вызывается после
/// каждого фактически обновлённого источника.
pub fn refresh_models_async(allow_external_api: bool, on_update: Arc<dyn Fn() + Send + Sync>) {
    if let Some(bin) = find_in_path("codex")
        && CODEX_PROBE.try_begin(MODEL_REFRESH_INTERVAL)
    {
        let cb = Arc::clone(&on_update);
        std::thread::spawn(move || {
            let parsed = probe_codex_models(&bin);
            let changed = !parsed.is_empty()
                && codex_cache()
                    .lock()
                    .map(|mut g| {
                        let differs = *g != parsed;
                        *g = parsed;
                        differs
                    })
                    .unwrap_or(false);
            CODEX_PROBE.finish();
            if changed {
                cb();
            }
        });
    }

    if let Some(bin) = find_in_path("claude")
        && CLAUDE_PROBE.try_begin(MODEL_REFRESH_INTERVAL)
    {
        let cb = Arc::clone(&on_update);
        std::thread::spawn(move || {
            let changed = match probe_claude_models(&bin) {
                Some(parsed) if !parsed.is_empty() => claude_cache()
                    .lock()
                    .map(|mut g| {
                        let differs = *g != parsed;
                        *g = parsed;
                        differs
                    })
                    .unwrap_or(false),
                _ => false,
            };
            CLAUDE_PROBE.finish();
            if changed {
                cb();
            }
        });
    }

    if let Some(bin) = find_in_path("agy")
        && AGY_PROBE.try_begin(MODEL_REFRESH_INTERVAL)
    {
        let cb = Arc::clone(&on_update);
        std::thread::spawn(move || {
            let parsed = command_stdout_bounded(
                subscription_command(ProviderKind::AgyCli, &bin),
                &["models"],
                Duration::from_secs(12),
            )
            .map(|raw| parse_agy_models_output(&raw))
            .unwrap_or_default();
            let changed = !parsed.is_empty()
                && agy_cache()
                    .lock()
                    .map(|mut g| {
                        let differs = *g != parsed;
                        *g = parsed;
                        differs
                    })
                    .unwrap_or(false);
            AGY_PROBE.finish();
            if changed {
                cb();
            }
        });
    }

    let any_key = api_key_from_env(&[
        "KAIC_ANTHROPIC_API_KEY",
        "ANTHROPIC_API_KEY",
        "KAIC_OPENAI_API_KEY",
        "OPENAI_API_KEY",
    ])
    .is_some();
    if allow_external_api && any_key && API_PROBE.try_begin(Duration::from_secs(120)) {
        let cb = Arc::clone(&on_update);
        std::thread::spawn(move || {
            let fetched = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map(|rt| rt.block_on(fetch_api_models(true)))
                .unwrap_or_default();
            let changed = !fetched.is_empty()
                && api_cache()
                    .lock()
                    .map(|mut g| {
                        let differs = *g != fetched;
                        *g = fetched;
                        differs
                    })
                    .unwrap_or(false);
            API_PROBE.finish();
            if changed {
                cb();
            }
        });
    }
}

/// Совместимая обёртка: первичный фоновый прогрев каталогов CLI при запуске.
pub fn warm_cli_models_async(on_update: impl Fn() + Send + Sync + 'static) {
    refresh_models_async(false, Arc::new(on_update));
}

// ---------------------------------------------------------------------------
// CliModelBackend — использование CLI (codex / claude / agy) СТРОГО как
// бэкенда языковой модели внутри нативного агентного харнеса KAIC.
//
// Все инструменты (read_file, write_file, edit_file, apply_patch, run_command,
// list_dir, search_files), WorkspaceGuard, ExecPolicy, HITL-подтверждения,
// diff-превью и динамический режим (AgentSeat) выполняются САМИМ KAIC.
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct CliModelBackend {
    subscription_dir: Option<PathBuf>,
    provider: ProviderKind,
    binary: PathBuf,
    base_model: Option<String>,
    model: Option<String>,
    model_label: String,
    effort: ReasoningEffort,
    live_effort: super::reasoning::LiveEffortControl,
    workspace: Option<PathBuf>,
    external_consent: bool,
}

impl CliModelBackend {
    pub fn new(
        provider: ProviderKind,
        model: Option<String>,
        effort: ReasoningEffort,
        workspace: PathBuf,
        external_consent: bool,
    ) -> Result<Self> {
        let bin_name = provider.subscription_binary().with_context(|| {
            format!(
                "{} is not a subscription model provider",
                provider.label_en()
            )
        })?;
        let binary = find_in_path(bin_name).with_context(|| {
            format!("Официальный CLI `{bin_name}` не найден в PATH. Установите и авторизуйте его локально.")
        })?;
        Self::with_binary(provider, binary, model, effort, workspace, external_consent)
    }

    pub fn with_subscription_dir(mut self, data_dir: &Path) -> Self {
        self.subscription_dir = Some(data_dir.to_owned());
        self
    }

    /// Use the installed CLI for a model turn in a private directory.
    /// KAIC runs any requested workspace tools separately.
    pub fn for_subscription(mut self) -> Self {
        self.workspace = None;
        self
    }

    pub fn with_binary(
        provider: ProviderKind,
        binary: PathBuf,
        model: Option<String>,
        effort: ReasoningEffort,
        workspace: PathBuf,
        external_consent: bool,
    ) -> Result<Self> {
        if !external_consent {
            bail!(
                "Внешняя передача контекста для {} запрещена. Включите её явно (`/consent on`).",
                provider.label_ru()
            );
        }
        let cleaned_model = model
            .as_deref()
            .and_then(|m| normalize_cli_model_arg(provider, m));
        let base_model = match (provider, cleaned_model.as_deref()) {
            (ProviderKind::AgyCli, Some(m)) => {
                let (base, _) = strip_agy_effort_suffix(m, m);
                Some(base.to_string())
            }
            _ => cleaned_model.clone(),
        };
        let cap_target = base_model.as_deref().unwrap_or("");
        let caps = super::reasoning::resolve_model_effort_capabilities(provider, cap_target);
        let initial_effort = match effort {
            ReasoningEffort::Auto => None,
            other => caps.validate(other.id()),
        };
        let resolved_model = match (provider, cleaned_model) {
            (ProviderKind::AgyCli, Some(m)) => Some(resolve_agy_model_for_native_effort(
                &m,
                initial_effort.as_deref(),
            )),
            (_, other) => other,
        };
        let model_label = resolved_model
            .clone()
            .unwrap_or_else(|| format!("{}-subscription-default", provider.short_label()));
        Ok(Self {
            provider,
            binary: std::path::absolute(binary)?,
            base_model,
            model: resolved_model,
            model_label,
            effort,
            live_effort: super::reasoning::LiveEffortControl::new(initial_effort),
            subscription_dir: None,
            workspace: Some(workspace),
            external_consent,
        })
    }

    pub fn with_native_effort(mut self, effort: Option<String>) -> Self {
        let cap_target = self
            .base_model
            .as_deref()
            .or(self.model.as_deref())
            .unwrap_or(&self.model_label);
        let caps = super::reasoning::resolve_model_effort_capabilities(self.provider, cap_target);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated.clone());
        if self.provider == ProviderKind::AgyCli
            && let Some(base) = &self.base_model
        {
            let resolved = resolve_agy_model_for_native_effort(base, validated.as_deref());
            self.model_label = resolved.clone();
            self.model = Some(resolved);
        }
        self
    }

    pub fn with_live_effort(mut self, control: super::reasoning::LiveEffortControl) -> Self {
        self.live_effort = control;
        if self.provider == ProviderKind::AgyCli
            && let Some(base) = &self.base_model
        {
            let cur = self.live_effort.get();
            let resolved = resolve_agy_model_for_native_effort(base, cur.as_deref());
            self.model_label = resolved.clone();
            self.model = Some(resolved);
        }
        self
    }

    fn effective_effort(&self) -> (super::reasoning::ModelEffortCapabilities, Option<String>) {
        let cap_target = self
            .base_model
            .as_deref()
            .or(self.model.as_deref())
            .unwrap_or(&self.model_label);
        let caps = super::reasoning::resolve_model_effort_capabilities(self.provider, cap_target);
        let live = self.live_effort.get();
        let validated =
            live.as_deref()
                .and_then(|e| caps.validate(e))
                .or_else(|| match self.effort {
                    ReasoningEffort::Auto => None,
                    other => caps.validate(other.id()),
                });
        (caps, validated)
    }
}

pub(super) struct CliTurnTempDir {
    pub(super) path: PathBuf,
}

impl CliTurnTempDir {
    pub(super) fn new() -> Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        let path = std::env::temp_dir().join(format!(
            "kaic-turn-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("Не удалось создать временный каталог {}", path.display()))?;
        Ok(Self { path })
    }
}

impl Drop for CliTurnTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn toml_basic_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn build_kaic_step_schema(tools: &[Value]) -> Value {
    let names: Vec<Value> = tools
        .iter()
        .filter_map(|t| {
            t["function"]["name"]
                .as_str()
                .map(|s| Value::String(s.to_string()))
        })
        .collect();
    let name_prop = if names.is_empty() {
        serde_json::json!({ "type": "string" })
    } else {
        serde_json::json!({
            "type": "string",
            "enum": names,
            "description": "Точное имя инструмента KAIC Harness."
        })
    };
    serde_json::json!({
        "type": "object",
        "properties": {
            "text": {
                "type": "string",
                "description": "Краткий комментарий к текущему шагу (можно оставить пустым \"\" при вызове tool_calls) либо полный финальный ответ пользователю, когда tool_calls пуст."
            },
            "tool_calls": {
                "type": "array",
                "description": "Список вызовов инструментов KAIC Harness для выполнения на этом шаге. Возвращай пустой массив [] ТОЛЬКО когда вся задача полностью выполнена и проверена.",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": name_prop,
                        "arguments_json": {
                            "type": "string",
                            "description": "JSON-строка объекта аргументов инструмента (например \"{\\\"path\\\":\\\"c-smoke/main.c\\\",\\\"content\\\":\\\"#include <stdio.h>\\\\n...\\\"}\")."
                        }
                    },
                    "required": ["name", "arguments_json"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["text", "tool_calls"],
        "additionalProperties": false
    })
}

fn has_kaic_write_tools(tools: &[Value]) -> bool {
    tools.iter().any(|t| {
        matches!(
            t["function"]["name"].as_str(),
            Some("write_file" | "edit_file" | "apply_patch")
        )
    })
}

fn render_kaic_tools_block(tools: &[Value], kaic_system_text: &str) -> String {
    let readonly_policy = kaic_system_text.contains("read_only")
        || kaic_system_text.contains("только чтение (запись запрещена)");
    let unrestricted_exec =
        kaic_system_text.contains("код: unrestricted") || kaic_system_text.contains("Unrestricted");
    let full_files =
        kaic_system_text.contains("Full access") || kaic_system_text.contains("FullAccess");
    let has_os_input = tools
        .iter()
        .any(|t| t["function"]["name"].as_str() == Some("os_input"));
    let has_write = !readonly_policy && has_kaic_write_tools(tools);
    let mut access_note = if full_files && unrestricted_exec {
        "АКТИВЕН ПОЛНЫЙ РЕЖИМ БЕЗ ОГРАНИЧЕНИЙ (FullAccess + Unrestricted + ∞ шагов):\n\
- Разрешены чтение и запись ЛЮБЫХ файлов и путей (`write_file`, `edit_file`, `apply_patch`) без подтверждения.\n\
- Через `run_check` разрешён прямой запуск ЛЮБЫХ программ, компиляторов, скомпилированных бинарников (`./...`), скриптов и шелла (`sh` / `bash` с `[\"-c\", \"...\"]`) без белого списка и без запросов подтверждения!\n"
            .to_string()
    } else if has_write {
        "ПРАВА ДОСТУПА В ЭТОЙ СЕССИИ:\n\
- Запись и создание файлов в рабочем каталоге РАЗРЕШЕНЫ (`write_file`, `edit_file`, `apply_patch` АКТИВНЫ и ПОДКЛЮЧЕНЫ к KAIC Harness).\n\
- Сборка и запуск кода РАЗРЕШЕНЫ через инструмент `run_check` (поддерживаются `make`, `cmake`, `ctest`, `ninja`, `gcc`, `cc`, `clang`, `g++`, `zig`, `cargo`, `rustc`, `python3`, `pytest`, `npm`, `git`, `ls`, `wc`, `diff`; при политике подтверждения KAIC сам запросит `y/n` у пользователя).\n\
- Для создания, компиляции и запуска мини-проекта на C: создай файлы через `write_file` (например `<dir>/main.c` и `<dir>/Makefile` с целью `run`), затем вызови `run_check` с `{\"program\": \"make\", \"args\": [\"-C\", \"<dir>\", \"run\"]}`!\n\
- КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО писать, что «каталог доступен только для чтения» или «инструменты KAIC не подключены» — инструменты KAIC подключены прямо через JSON-схему ответа (`tool_calls`)!\n"
            .to_string()
    } else {
        "Текущая политика KAIC: только чтение (инструменты записи отключены пользователем).\n"
            .to_string()
    };
    if has_os_input {
        access_note.push_str(
            "\nАКТИВЕН ДИНАМИЧЕСКИЙ РЕЖИМ ОС (`os_input` — зрение `screenshot` + точная мышь `move_to`/`click_at` + живая клавиатура `type_text` через `/dev/uinput`):\n\
- В динамическом режиме ВСЁ делай через `os_input` (зрение + мышь + клавиатура)! КАТЕГОРИЧЕСКИ ЗАПРЕЩЕНО создавать `.docx`/`.html`/Python-скрипты через `write_file` или запускать GUI через `run_check`!\n\
- Цикл работы: 1) `os_input(action=\"batch\", steps=[{\"action\": \"launch_app\", \"program\": \"onlyoffice-desktopeditors\", \"args\": [\"--new:word\"], \"wait_title\": \"ONLYOFFICE\"}, {\"action\": \"sleep\", \"ms\": 2000}, {\"action\": \"screenshot\"}])` — увидишь реальный скриншот экрана с координатами; 2) `os_input(action=\"batch\", steps=[{\"action\": \"click_at\", \"x\": ..., \"y\": ...}, {\"action\": \"type_text\", \"text\": \"...\"}, {\"action\": \"screenshot\"}])` — точно кликнешь мышкой по листу, напечатаешь живой клавиатурой и проверишь глазами!\n",
        );
    }

    let mut out = format!(
        "=== СИСТЕМНАЯ СРЕДА: НАТИВНЫЙ АГЕНТНЫЙ ХАРНЕС KAIC ===\n\
Ты являешься языковой моделью внутри агентного харнеса KAIC (Pure Rust).\n\
Весь цикл исполнения инструментов, контроль путей (`WorkspaceGuard`), подтверждения пользователя и проверка результатов выполняются САМИМ харнесом KAIC.\n\n\
{access_note}\n\
ФОРМАТ ОТВЕТА НА КАЖДОМ ШАГЕ (СТРОГИЙ JSON ПО СХЕМЕ):\n\
Верни JSON-объект вида:\n\
{{\n\
  \"text\": \"...\",\n\
  \"tool_calls\": [\n\
    {{\"name\": \"write_file\", \"arguments_json\": \"{{\\\"path\\\": \\\"c-smoke/main.c\\\", \\\"content\\\": \\\"...\\\"}}\"}}\n\
  ]\n\
}}\n\
Правила:\n\
0. Ты работаешь ТОЛЬКО как чистая языковая модель-транспорт для KAIC Harness. НИКОГДА не вызывай встроенные инструменты, терминал, MCP, плагины или скиллы внешней CLI-оболочки (Antigravity/Codex/Claude) — любые действия с файлами и командами возвращай исключительно в массиве `tool_calls` JSON-схемы KAIC.\n\
1. Чтобы выполнить действие на диске или запустить сборку/проверку, заполни массив `tool_calls`. Поле `arguments_json` должно быть валидной JSON-строкой с аргументами инструмента.\n\
2. После возврата непустого `tool_calls` KAIC Harness реально выполнит все вызовы и передаст тебе их точный вывод на следующем шаге.\n\
3. Возвращай `\"tool_calls\": []` ТОЛЬКО тогда, когда все файлы уже реально созданы, собраны, запущены и проверены, и запиши итоговый ответ пользователю в `\"text\"`.\n\n\
Подключённые инструменты KAIC Harness:\n"
    );
    for t in tools {
        let f = &t["function"];
        let Some(name) = f["name"].as_str() else {
            continue;
        };
        let desc = f["description"].as_str().unwrap_or("");
        let params = serde_json::to_string(&f["parameters"]).unwrap_or_else(|_| "{}".into());
        out.push_str(&format!(
            "- `{name}`: {desc}\n  Схема аргументов (`arguments_json`): {params}\n"
        ));
    }
    out
}

fn build_kaic_cli_prompt(messages: &[Value], tools: &[Value]) -> (String, String, bool) {
    let mut system_parts = Vec::new();
    for msg in messages {
        if msg["role"].as_str() == Some("system")
            && let Some(content) = msg["content"].as_str()
            && !content.trim().is_empty()
        {
            system_parts.push(content.trim().to_string());
        }
    }
    let joined_kaic_sys = system_parts.join("\n\n");
    let readonly_policy = joined_kaic_sys.contains("Policy: read_only")
        || joined_kaic_sys.contains("только чтение (запись запрещена)");
    let allow_write = !readonly_policy && has_kaic_write_tools(tools);

    if !tools.is_empty() {
        system_parts.push(render_kaic_tools_block(tools, &joined_kaic_sys));
    }
    let system_prompt = system_parts.join("\n\n");

    // Находим индекс последнего сообщения пользователя (текущая задача хода)
    let last_user_idx = messages
        .iter()
        .rposition(|m| m["role"].as_str() == Some("user"));

    let mut step_input = String::new();

    if let Some(u_idx) = last_user_idx {
        // 1. Краткая история прошлых завершённых реплик диалога (до текущего хода)
        let mut prior_buf = String::new();
        for msg in &messages[..u_idx] {
            match msg["role"].as_str().unwrap_or("") {
                "user" => {
                    let c = msg["content"].as_str().unwrap_or("").trim();
                    if !c.is_empty() {
                        prior_buf.push_str(&format!("- Пользователь: {c}\n"));
                    }
                }
                "assistant" => {
                    let c = msg["content"].as_str().unwrap_or("").trim();
                    if !c.is_empty() {
                        prior_buf.push_str(&format!("- Ответ ассистента: {c}\n"));
                    }
                }
                _ => {}
            }
        }
        if !prior_buf.is_empty() {
            step_input.push_str("Контекст предыдущих сообщений сессии:\n");
            step_input.push_str(&prior_buf);
            step_input.push('\n');
        }

        // 2. Текущая задача пользователя
        let current_task = messages[u_idx]["content"].as_str().unwrap_or("").trim();
        step_input.push_str("Текущее задание пользователя:\n");
        step_input.push_str(current_task);
        step_input.push_str("\n\n");

        // 3. Журнал уже выполненных шагов KAIC Harness в рамках этого задания
        let tail = &messages[u_idx + 1..];
        if !tail.is_empty() {
            step_input.push_str(
                "Журнал вызовов инструментов KAIC Harness, УЖЕ выполненных в текущем ходе:\n",
            );
            let mut call_map: std::collections::BTreeMap<String, (String, String)> =
                std::collections::BTreeMap::new();
            let mut step_no = 0usize;
            for msg in tail {
                match msg["role"].as_str().unwrap_or("") {
                    "assistant" => {
                        if let Some(note) = msg["content"].as_str()
                            && !note.trim().is_empty()
                        {
                            step_input.push_str(&format!("  Заметка модели: {}\n", note.trim()));
                        }
                        if let Some(calls) = msg["tool_calls"].as_array() {
                            for tc in calls {
                                let id = tc["id"].as_str().unwrap_or("").to_string();
                                let name =
                                    tc["function"]["name"].as_str().unwrap_or("").to_string();
                                let args = tc["function"]["arguments"]
                                    .as_str()
                                    .unwrap_or("{}")
                                    .to_string();
                                call_map.insert(id, (name, args));
                            }
                        }
                    }
                    "tool" => {
                        step_no += 1;
                        let tc_id = msg["tool_call_id"].as_str().unwrap_or("");
                        let fallback_name = msg["name"].as_str().unwrap_or("tool");
                        let (name, args) = call_map
                            .get(tc_id)
                            .cloned()
                            .unwrap_or_else(|| (fallback_name.to_string(), "{}".into()));
                        let out = msg["content"].as_str().unwrap_or("").trim();
                        step_input.push_str(&format!(
                            "--- Выполненный вызов #{step_no}: `{name}` с аргументами `{args}` ---\n{out}\n\n"
                        ));
                    }
                    _ => {}
                }
            }
        }
    } else {
        for msg in messages {
            if let Some(c) = msg["content"].as_str()
                && !c.trim().is_empty()
            {
                step_input.push_str(c.trim());
                step_input.push_str("\n\n");
            }
        }
    }

    step_input.push_str(
        "Сформируй JSON следующего шага для KAIC Harness (`{\"text\": ..., \"tool_calls\": [...]}`): \
вызови нужные инструменты (`write_file`, `edit_file`, `apply_patch`, `run_check`, `read_file`, `list_files`, `search_text`), \
а когда все действия реально выполнены и проверены — верни `\"tool_calls\": []` и итоговый ответ в `\"text\"`.",
    );

    (system_prompt, step_input, allow_write)
}

fn clamp_prompt_for_argv(prompt: &str, max_bytes: usize) -> String {
    if prompt.len() <= max_bytes {
        return prompt.to_string();
    }
    let head_budget = max_bytes / 2;
    let tail_budget = max_bytes.saturating_sub(head_budget + 80);
    let mut head_end = head_budget.min(prompt.len());
    while head_end > 0 && !prompt.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = prompt.len().saturating_sub(tail_budget);
    while tail_start < prompt.len() && !prompt.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n\n[…часть старой истории сокращена для лимита командной строки…]\n\n{}",
        &prompt[..head_end],
        &prompt[tail_start..]
    )
}

fn strip_tool_call_blocks_for_display(text: &str) -> String {
    let mut out = text.to_string();
    for (open, close) in [
        ("<tool_call>", "</tool_call>"),
        ("<function_call>", "</function_call>"),
        ("<|tool_call_begin|>", "<|tool_call_end|>"),
    ] {
        while let Some(s) = out.find(open) {
            if let Some(rel_e) = out[s..].find(close) {
                let e = s + rel_e + close.len();
                out.replace_range(s..e, "");
            } else {
                out.truncate(s);
                break;
            }
        }
    }
    out.trim().to_string()
}

fn parse_step_object(
    obj: &Value,
    allowed_names: &[&str],
) -> Option<(String, Vec<crate::llama::ToolCall>)> {
    let calls_arr = obj.get("tool_calls")?.as_array()?;
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let mut parsed_calls = Vec::new();
    for (idx, item) in calls_arr.iter().enumerate() {
        let Some(raw_name) = item.get("name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if !allowed_names.contains(&raw_name) {
            continue;
        }
        let args_str = if let Some(s) = item.get("arguments_json").and_then(Value::as_str) {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                "{}".to_string()
            } else if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                if v.is_object() {
                    serde_json::to_string(&v).unwrap_or_else(|_| "{}".into())
                } else {
                    "{}".to_string()
                }
            } else {
                trimmed.to_string()
            }
        } else if let Some(v) = item.get("arguments") {
            if let Some(s) = v.as_str() {
                s.trim().to_string()
            } else if v.is_object() {
                serde_json::to_string(v).unwrap_or_else(|_| "{}".into())
            } else {
                "{}".to_string()
            }
        } else {
            "{}".to_string()
        };
        parsed_calls.push(crate::llama::ToolCall {
            id: format!("kaic_cli_call_{}", idx + 1),
            name: raw_name.to_string(),
            arguments: args_str,
        });
    }
    Some((text, parsed_calls))
}

fn parse_structured_step_json(
    raw: &str,
    allowed_names: &[&str],
) -> Option<(String, Vec<crate::llama::ToolCall>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Снимаем возможную markdown-обёртку ```json ... ```
    let unfenced = if let Some(rest) = trimmed.strip_prefix("```json") {
        rest.trim().strip_suffix("```").unwrap_or(rest).trim()
    } else if let Some(rest) = trimmed.strip_prefix("```") {
        rest.trim().strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    };

    let v: Value = serde_json::from_str(unfenced).ok().or_else(|| {
        let start = unfenced.find('{')?;
        let end = unfenced.rfind('}')?;
        (end > start)
            .then(|| serde_json::from_str::<Value>(&unfenced[start..=end]).ok())
            .flatten()
    })?;

    // 1. Прямой объект схемы {"text": ..., "tool_calls": [...]}
    if let Some(res) = parse_step_object(&v, allowed_names) {
        return Some(res);
    }
    // 2. Конверт claude/agy --output-format json: structured_output / result / output
    for key in ["structured_output", "result", "output", "response"] {
        if let Some(sub) = v.get(key) {
            if sub.is_object()
                && let Some(res) = parse_step_object(sub, allowed_names)
            {
                return Some(res);
            }
            if let Some(s) = sub.as_str()
                && let Some(res) = parse_structured_step_json(s, allowed_names)
            {
                return Some(res);
            }
        }
    }
    None
}

impl super::AgentModelBackend for CliModelBackend {
    fn provider_kind(&self) -> ProviderKind {
        self.provider
    }

    fn model_label(&self) -> &str {
        &self.model_label
    }

    fn supports_vision(&self) -> bool {
        true
    }

    fn set_reasoning_effort(&mut self, effort: Option<String>) {
        let cap_target = self
            .base_model
            .as_deref()
            .or(self.model.as_deref())
            .unwrap_or(&self.model_label);
        let caps = super::reasoning::resolve_model_effort_capabilities(self.provider, cap_target);
        let validated = effort.as_deref().and_then(|e| caps.validate(e));
        self.live_effort.set(validated.clone());
        if self.provider == ProviderKind::AgyCli
            && let Some(base) = &self.base_model
        {
            let resolved = resolve_agy_model_for_native_effort(base, validated.as_deref());
            self.model_label = resolved.clone();
            self.model = Some(resolved);
        }
    }

    fn current_reasoning_effort(&self) -> Option<String> {
        self.live_effort.get()
    }

    fn attach_live_effort(&mut self, control: super::reasoning::LiveEffortControl) {
        self.live_effort = control;
    }

    fn clone_for_parallel(&self) -> Option<Box<dyn super::AgentModelBackend>> {
        let mut cloned = self.clone();
        cloned.live_effort = super::reasoning::LiveEffortControl::new(self.live_effort.get());
        Some(Box::new(cloned))
    }

    fn turn<'a>(
        &'a mut self,
        messages: &'a [Value],
        tools: &'a [Value],
        _max_tokens: u32,
        cancel: &'a Cancel,
        on_event: &'a mut dyn FnMut(crate::sse::StreamEvent),
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<crate::llama::AgentTurnOutput>> + 'a>,
    > {
        Box::pin(async move {
            if !self.external_consent {
                bail!(
                    "Внешняя передача контекста для {} запрещена (`/consent on`).",
                    self.provider.label_ru()
                );
            }
            let (system_prompt, step_input, allow_write) = build_kaic_cli_prompt(messages, tools);
            let combined_prompt = if system_prompt.trim().is_empty() {
                step_input.clone()
            } else {
                format!("{system_prompt}\n\n{step_input}")
            };

            let temp_dir = CliTurnTempDir::new()?;
            let schema_val = build_kaic_step_schema(tools);
            let schema_compact = serde_json::to_string(&schema_val)?;
            let schema_path = temp_dir.path.join("kaic_step_schema.json");
            std::fs::write(&schema_path, &schema_compact)?;
            let inst_path = temp_dir.path.join("kaic_instructions.md");
            std::fs::write(&inst_path, &system_prompt)?;
            let codex_out_path = temp_dir.path.join("codex_last_msg.json");

            let mut args: Vec<String> = Vec::new();
            let stdin_payload: Option<String>;
            let subscription = self.workspace.is_none();

            match self.provider {
                ProviderKind::ClaudeCli => {
                    args.push("-p".into());
                    args.push("--output-format".into());
                    args.push("json".into());
                    args.push("--tools".into());
                    args.push(String::new());
                    if subscription {
                        args.extend([
                            "--strict-mcp-config".into(),
                            "--setting-sources".into(),
                            String::new(),
                            "--disable-slash-commands".into(),
                        ]);
                    }
                    args.push("--no-session-persistence".into());
                    args.push("--permission-mode".into());
                    args.push("default".into());
                    if !system_prompt.trim().is_empty() {
                        args.push("--system-prompt".into());
                        args.push(clamp_prompt_for_argv(&system_prompt, 60_000));
                    }
                    let (_caps, validated_effort) = self.effective_effort();
                    args.push("--json-schema".into());
                    args.push(schema_compact.clone());
                    if let Some(eff) = validated_effort {
                        args.push("--effort".into());
                        args.push(eff);
                    }
                    if let Some(m) = &self.model {
                        args.push("--model".into());
                        args.push(m.clone());
                    }
                    stdin_payload = Some(step_input);
                }
                ProviderKind::AgyCli => {
                    let (caps, validated_effort) = self.effective_effort();
                    stdin_payload = agy_input(&self.binary, &mut args, &combined_prompt);
                    args.push("--output-format".into());
                    args.push(
                        if stdin_payload.is_some() {
                            "stream-json"
                        } else {
                            "json"
                        }
                        .into(),
                    );
                    args.push("--sandbox".into());
                    agy_subscription_args(&mut args);
                    args.push("--json-schema".into());
                    args.push(schema_path.display().to_string());
                    let resolved_agy =
                        self.base_model
                            .as_deref()
                            .or(self.model.as_deref())
                            .map(|m| {
                                resolve_agy_model_for_native_effort(m, validated_effort.as_deref())
                            });
                    if let Some(m) = &resolved_agy {
                        args.push("--model".into());
                        args.push(m.clone());
                    }
                    if caps.wire_parameter.as_deref() != Some("model_suffix")
                        && let Some(eff) = validated_effort
                    {
                        args.push("--effort".into());
                        args.push(eff);
                    }
                }
                ProviderKind::CodexCli => {
                    let has_os_input = tools
                        .iter()
                        .any(|t| t["function"]["name"].as_str() == Some("os_input"));
                    let dev_override = if has_os_input && allow_write {
                        "Ты работаешь внутри нативного агентного харнеса KAIC с ДИНАМИЧЕСКИМ УПРАВЛЕНИЕМ ОС И ЗРЕНИЕМ (`os_input`: screenshot, move_to, click_at, move_rel, click, type_text ЙЦУКЕН/QWERTY, key_combo, launch_app, batch). В динамическом режиме ВСЁ делай мышкой, клавиатурой и зрением (`os_input`) — НЕ создавай программные `.docx`/`.html`/скрипты! Сначала сделай `screenshot` (или `batch`: `launch_app` -> `sleep(2000)` -> `screenshot`), посмотри координаты на скриншоте, затем `click_at(x, y)` и `type_text`!"
                    } else if allow_write {
                        "Ты работаешь внутри нативного агентного харнеса KAIC с правами ЗАПИСИ и ИСПОЛНЕНИЯ кода (write_file, edit_file, apply_patch, run_check, read_file, list_files, search_text, list_skills, read_skill через поле tool_calls). В KAIC также есть Динамический режим управления мышью и клавиатурой (`os_input`), но СЕЙЧАС он выключен: если пользователь просит задачу в динамическом режиме (мышкой/клавиатурой в OnlyOffice или GUI), НЕ генерируй обходные .docx/.html скрипты, а скажи включить `/dynamic`."
                    } else {
                        "Ты работаешь внутри нативного агентного харнеса KAIC в режиме только чтения (list_files, read_file, search_text через поле tool_calls)."
                    };
                    args.push("exec".into());
                    args.push("--ephemeral".into());
                    codex_subscription_args(&mut args);
                    if subscription {
                        args.extend(["--disable".into(), "multi_agent".into()]);
                    }
                    args.push("--disable".into());
                    args.push("shell_tool".into());
                    args.push("--disable".into());
                    args.push("unified_exec".into());
                    args.push("--sandbox".into());
                    args.push(
                        if allow_write && !subscription {
                            "workspace-write"
                        } else {
                            "read-only"
                        }
                        .into(),
                    );
                    args.push("--skip-git-repo-check".into());
                    args.push("-c".into());
                    args.push(format!(
                        "model_instructions_file={}",
                        toml_basic_quote(&inst_path.display().to_string())
                    ));
                    args.push("-c".into());
                    args.push(format!(
                        "developer_instructions={}",
                        toml_basic_quote(dev_override)
                    ));
                    args.push("--output-schema".into());
                    args.push(schema_path.display().to_string());
                    args.push("-o".into());
                    args.push(codex_out_path.display().to_string());
                    args.push("--json".into());
                    if let Some(m) = &self.model {
                        args.push("--model".into());
                        args.push(m.clone());
                    }
                    let (caps, validated_effort) = self.effective_effort();
                    if let Some(codex_effort) =
                        validated_effort.or_else(|| caps.default_level.clone())
                    {
                        args.push("-c".into());
                        args.push(format!("model_reasoning_effort=\"{codex_effort}\""));
                    }
                    if let Some(img_path) = messages
                        .iter()
                        .rev()
                        .filter_map(|m| m["kaic_image_path"].as_str())
                        .find(|p| std::path::Path::new(p).is_file())
                    {
                        args.push("-i".into());
                        args.push(img_path.to_string());
                    }
                    args.push("-".into());
                    stdin_payload = Some(step_input);
                }
                other => bail!("Неподдерживаемый CLI-бэкенд: {}", other.label_ru()),
            }

            // The live effort selector may have changed agy's model suffix.
            let wire_model = args
                .windows(2)
                .find(|pair| pair[0] == "--model")
                .map(|pair| pair[1].as_str())
                .unwrap_or(&self.model_label);
            super::subscriptions::guard_cli(
                self.provider,
                &self.binary,
                wire_model,
                self.subscription_dir.as_deref(),
                cancel,
            )
            .await?;
            let mut cmd = subscription_command(self.provider, &self.binary);
            let mut input = CliInput::attach(&mut cmd, stdin_payload.as_deref())?;
            cmd.args(&args)
                .current_dir(self.workspace.as_ref().unwrap_or(&temp_dir.path))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            unsafe {
                use std::os::unix::process::CommandExt;
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let _ = crate::platform::set_parent_death_signal();
                    Ok(())
                });
            }

            let mut child = cmd.spawn().with_context(|| {
                format!(
                    "Не удалось запустить {} ({})",
                    self.provider.label_ru(),
                    self.binary.display()
                )
            })?;
            drop(cmd);
            let pgid = child.id() as libc::pid_t;

            let stdout = child
                .stdout
                .take()
                .context("Нет stdout у процесса CLI-модели")?;
            let stderr = child
                .stderr
                .take()
                .context("Нет stderr у процесса CLI-модели")?;

            let (line_tx, line_rx) = mpsc::channel::<String>();
            let mut out_reader = Some(std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line_tx.send(line).is_err() {
                        break;
                    }
                }
            }));
            let mut err_reader = Some(std::thread::spawn(move || {
                let mut buf = Vec::new();
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if buf.len() < 40 {
                        buf.push(line);
                    }
                }
                buf
            }));

            let mut raw_text = String::new();
            let mut codex_fallback_text = String::new();
            let start = Instant::now();
            let timeout = Duration::from_secs(300);

            let mut agy = AgyStream::default();
            let mut consume_line =
                |provider: ProviderKind, line: &str, acc: &mut String, fallback: &mut String| {
                    if provider == ProviderKind::AgyCli && stdin_payload.is_some() {
                        if let Ok(frame) = serde_json::from_str::<Value>(line) {
                            agy.consume(&frame, acc, &mut |_| {});
                        }
                    } else if provider == ProviderKind::CodexCli {
                        let trimmed = line.trim();
                        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                            let kind = v["type"].as_str().unwrap_or("");
                            if kind == "item.completed"
                                && v["item"]["type"].as_str() == Some("agent_message")
                            {
                                if let Some(txt) = v["item"]["text"].as_str()
                                    && !txt.is_empty()
                                {
                                    if !acc.is_empty() {
                                        acc.push('\n');
                                    }
                                    acc.push_str(txt);
                                } else if let Some(parts) = v["item"]["content"].as_array() {
                                    for p in parts {
                                        if let Some(txt) = p["text"].as_str()
                                            && !txt.is_empty()
                                        {
                                            if !acc.is_empty() {
                                                acc.push('\n');
                                            }
                                            acc.push_str(txt);
                                        }
                                    }
                                }
                            }
                        } else if !trimmed.is_empty() {
                            if !fallback.is_empty() {
                                fallback.push('\n');
                            }
                            fallback.push_str(line);
                        }
                    } else {
                        let cleaned_line = strip_ansi_sequences(line);
                        if !acc.is_empty() {
                            acc.push('\n');
                        }
                        acc.push_str(&cleaned_line);
                    }
                };

            loop {
                while let Ok(line) = line_rx.try_recv() {
                    consume_line(
                        self.provider,
                        &line,
                        &mut raw_text,
                        &mut codex_fallback_text,
                    );
                }
                if cancel.is_cancelled() {
                    super::tools::kill_process_group(pgid, &mut child);
                    drop(out_reader.take());
                    drop(err_reader.take());
                    bail!("Остановлено пользователем");
                }
                if let Some(status) = child.try_wait()? {
                    if let Some(h) = out_reader.take() {
                        let _ = h.join();
                    }
                    while let Ok(line) = line_rx.try_recv() {
                        consume_line(
                            self.provider,
                            &line,
                            &mut raw_text,
                            &mut codex_fallback_text,
                        );
                    }
                    let err_lines = err_reader
                        .take()
                        .and_then(|h| h.join().ok())
                        .unwrap_or_default();
                    if !status.success() {
                        let diagnostics = err_lines.join("\n");
                        let detail = cli_diagnostic(self.provider, &diagnostics);
                        bail!(
                            "{} завершился с ошибкой ({status}){}",
                            self.provider.label_ru(),
                            if detail.trim().is_empty() {
                                String::new()
                            } else {
                                format!(": {detail}")
                            }
                        );
                    }
                    break;
                }
                if start.elapsed() > timeout {
                    super::tools::kill_process_group(pgid, &mut child);
                    bail!(
                        "{} превысил таймаут 300 с и был остановлен",
                        self.provider.label_ru()
                    );
                }
                tokio::time::sleep(input.pump(25)).await;
            }
            if let Some(detail) = agy.failure() {
                bail!("Antigravity CLI: {detail}");
            }

            if self.provider == ProviderKind::CodexCli
                && let Ok(file_msg) = std::fs::read_to_string(&codex_out_path)
                && !file_msg.trim().is_empty()
            {
                raw_text = file_msg;
            } else if raw_text.trim().is_empty() && !codex_fallback_text.trim().is_empty() {
                raw_text = codex_fallback_text;
            }
            drop(temp_dir);

            let allowed_names: Vec<&str> = tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();

            let (display_text, tool_calls) =
                if let Some((txt, calls)) = parse_structured_step_json(&raw_text, &allowed_names) {
                    (txt, calls)
                } else {
                    let calls = super::tool_parser::extract_fallback_tool_calls(
                        &self.model_label,
                        &raw_text,
                        &allowed_names,
                    );
                    let clean = super::tool_parser::strip_reasoning_blocks(&raw_text);
                    let txt = if calls.is_empty() {
                        clean
                    } else {
                        strip_tool_call_blocks_for_display(&clean)
                    };
                    (txt, calls)
                };

            if !display_text.trim().is_empty() && tool_calls.is_empty() {
                on_event(crate::sse::StreamEvent::Text(display_text.clone()));
            }
            on_event(crate::sse::StreamEvent::Done);

            Ok(crate::llama::AgentTurnOutput {
                text: display_text,
                tool_calls,
                hit_limit: false,
                timings: None,
            })
        })
    }
}

#[cfg(test)]
mod provider_model_tests {
    use super::*;

    #[test]
    fn normalize_cli_model_arg_strips_placeholders_and_gguf_paths() {
        for placeholder in [
            "",
            "auto",
            "default",
            "gemma26",
            "glm30",
            "codex",
            "codex-auto",
            "claude-code",
            "claude-auto",
            "agy",
            "agy-auto",
            "granite-4.0-h-tiny-Q5_K_M.gguf",
            "/home/kirpich/models/model.safetensors",
        ] {
            assert_eq!(
                normalize_cli_model_arg(ProviderKind::CodexCli, placeholder),
                None,
                "placeholder {placeholder:?} must become None"
            );
        }
        assert_eq!(
            normalize_cli_model_arg(ProviderKind::CodexCli, "gpt-6.1-terra"),
            Some("gpt-6.1-terra".into())
        );
        assert_eq!(
            normalize_cli_model_arg(ProviderKind::ClaudeCli, "claude-opus-5-5"),
            Some("claude-opus-5-5".into())
        );
        assert_eq!(
            normalize_cli_model_arg(ProviderKind::AgyCli, "gemini-4-neon-high"),
            Some("gemini-4-neon-high".into())
        );
    }

    #[test]
    fn parse_codex_models_json_takes_catalog_as_is_without_hardcoded_names() {
        // Вымышленные модели: парсер обязан показать то, что отдал CLI, а не встроенный список.
        let raw = r#"{
          "models": [
            {"slug":"zeta-2","display_name":"Zeta 2","description":"Previous generation model.","visibility":"list","priority":4},
            {"slug":"secret-x","display_name":"Secret X","description":"Internal.","visibility":"hide","priority":2},
            {"slug":"nova-9","display_name":"Nova 9","description":"Latest workhorse model.","visibility":"list","priority":3},
            {"slug":"old-1","display_name":"Old 1","description":"Legacy model for coding.","visibility":"list","priority":7},
            {"slug":"orion-10","display_name":"Orion 10","description":"Frontier model for agents.","visibility":"list","priority":1}
          ]
        }"#;
        let parsed = parse_codex_models_json(raw);
        let slugs: Vec<&str> = parsed.iter().map(|(s, _, _)| s.as_str()).collect();
        assert_eq!(slugs, vec!["orion-10", "nova-9", "zeta-2", "old-1"]);
        assert_eq!(parsed[0].1, "Orion 10");
        assert_eq!(parsed[0].2, "Frontier model for agents");
        assert!(is_legacy_model_desc(&parsed[3].2));
        assert!(!is_legacy_model_desc(&parsed[0].2));
    }

    #[test]
    fn parse_claude_binary_catalog_extracts_latest_per_family() {
        let synthetic = br#"prefix noise Hand-maintained baked-in model catalog more noise
            models:[
                {id:"claude-haiku-5-5",family:"haiku",display_name:"Haiku 5.5"},
                {id:"claude-sonnet-5-5",family:"sonnet",display_name:"Sonnet 5.5"},
                {id:"claude-opus-5-5",family:"opus",display_name:"Opus 5.5"},
                {id:"claude-fable-5-2",family:"fable",display_name:"Fable 5.2"}
            ],aliases:{},defaults:{},best:"opus",latest_per_family:{fable:"claude-fable-5-2",opus:"claude-opus-5-5",sonnet:"claude-sonnet-5-5",haiku:"claude-haiku-5-5"},alias_migration:{}trailer"#;
        let parsed = parse_claude_binary_catalog(synthetic);
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].0, "claude-fable-5-2");
        assert_eq!(parsed[0].1, "Claude Fable 5.2");
        assert_eq!(parsed[1].0, "claude-opus-5-5");
        assert_eq!(parsed[1].1, "Claude Opus 5.5");
        assert_eq!(parsed[2].0, "claude-sonnet-5-5");
        assert_eq!(parsed[2].1, "Claude Sonnet 5.5");
        assert_eq!(parsed[3].0, "claude-haiku-5-5");
        assert_eq!(parsed[3].1, "Claude Haiku 5.5");
    }

    #[test]
    fn parse_agy_models_output_handles_spinner_cr_and_sorts_high_first() {
        let raw = "\r⠋ Fetching available models...\r⠙ Fetching available models...\rgemini-4-neon-medium           Gemini 4 Neon (Medium)\nclaude-opus-5-5-high           Claude Opus 5.5 (High)\ngemini-4-neon-low              Gemini 4 Neon (Low)\ngemini-4-neon-high             Gemini 4 Neon (High)\n";
        let parsed = parse_agy_models_output(raw);
        assert_eq!(parsed.len(), 4);
        assert_eq!(
            parsed[0],
            (
                "claude-opus-5-5-high".into(),
                "Claude Opus 5.5 (High)".into()
            )
        );
        assert_eq!(
            parsed[1],
            ("gemini-4-neon-high".into(), "Gemini 4 Neon (High)".into())
        );
        assert_eq!(
            parsed[2],
            (
                "gemini-4-neon-medium".into(),
                "Gemini 4 Neon (Medium)".into()
            )
        );
        assert_eq!(
            parsed[3],
            ("gemini-4-neon-low".into(), "Gemini 4 Neon (Low)".into())
        );

        let deduped = deduplicate_agy_models(&parsed);
        assert_eq!(
            deduped,
            vec![
                ("claude-opus-5-5".into(), "Claude Opus 5.5".into()),
                ("gemini-4-neon".into(), "Gemini 4 Neon".into()),
            ]
        );
        seed_agy_models_cache(parsed);
        assert_eq!(
            resolve_agy_model_for_effort("gemini-4-neon", ReasoningEffort::XHigh),
            "gemini-4-neon"
        );
        assert_eq!(
            resolve_agy_model_for_effort("gemini-4-neon", ReasoningEffort::Medium),
            "gemini-4-neon-medium"
        );
        assert_eq!(
            resolve_agy_model_for_effort("gemini-4-neon", ReasoningEffort::Low),
            "gemini-4-neon-low"
        );
        assert_eq!(
            resolve_agy_model_for_native_effort("gemini-4-neon", Some("high")),
            "gemini-4-neon-high"
        );
        assert_eq!(
            resolve_agy_model_for_native_effort("gemini-4-neon", Some("ultra")),
            "gemini-4-neon"
        );
    }

    #[tokio::test]
    async fn cli_model_backend_applies_live_effort_changes_across_codex_and_claude() {
        use crate::agent::{AgentModelBackend, LiveEffortControl};
        use serde_json::json;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let args_log = dir.path().join("args.log");
        let script = dir.path().join("mock-cli.sh");
        let body = format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\necho '{{\"thought\":\"t\",\"tool_calls\":[],\"final_answer\":\"ok\"}}'\n",
            args_log.display()
        );
        std::fs::write(&script, body).expect("write mock");
        let mut perms = std::fs::metadata(&script).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod");

        // CodexCli с метаданными из каталога: поддержка ultra и live-смена с low на ultra.
        let codex_json = r#"{"models":[{"slug":"gpt-mock-astra","display_name":"Mock Astra","description":"test","priority":1,"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"},{"effort":"ultra"}],"default_reasoning_level":"low"}]}"#;
        parse_codex_models_json(codex_json);

        let live = LiveEffortControl::new(Some("low".to_string()));
        let mut codex = CliModelBackend::with_binary(
            ProviderKind::CodexCli,
            script.clone(),
            Some("gpt-mock-astra".to_string()),
            ReasoningEffort::Auto,
            dir.path().to_path_buf(),
            true,
        )
        .expect("codex")
        .with_live_effort(live.clone());

        let cancel = Cancel::default();
        let msgs = vec![json!({"role": "user", "content": "ping"})];
        let mut sink = |_e: crate::sse::StreamEvent| {};
        codex
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("codex turn 1");

        live.set(Some("ultra".to_string()));
        codex
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("codex turn 2");

        // ClaudeCli с нативным уровнем max и неподдерживаемым ultra (должен отбрасываться).
        let mut claude = CliModelBackend::with_binary(
            ProviderKind::ClaudeCli,
            script.clone(),
            Some("claude-opus-4-6".to_string()),
            ReasoningEffort::Auto,
            dir.path().to_path_buf(),
            true,
        )
        .expect("claude")
        .with_native_effort(Some("max".to_string()));
        claude
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("claude turn 1");
        claude.set_reasoning_effort(Some("ultra".to_string()));
        claude
            .turn(&msgs, &[], 64, &cancel, &mut sink)
            .await
            .expect("claude turn 2 (unsupported ultra dropped)");

        let logged = std::fs::read_to_string(&args_log).expect("read log");
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("model_reasoning_effort=\"low\""));
        assert!(lines[1].contains("model_reasoning_effort=\"ultra\""));
        assert!(lines[2].contains("--effort max"));
        assert!(!lines[3].contains("--effort"));
    }

    #[test]
    fn capability_registry_respects_local_only_and_requirements() {
        let mut caps = probe_providers();
        assert_eq!(caps.len(), 8);
        for c in &mut caps {
            c.available = true;
        }
        let local = select_capable_providers(
            &caps,
            &CapabilityRequirements {
                local_only: true,
                needs_tools: true,
                needs_vision: true,
                needs_structured_output: true,
                min_context_tokens: 16_384,
            },
        );
        assert!(local.contains(&ProviderKind::LocalLlama));
        assert!(local.contains(&ProviderKind::OllamaLocal));
        assert!(!local.contains(&ProviderKind::OpenAiCompat));
        assert!(!local.contains(&ProviderKind::AnthropicApi));
        assert!(!local.contains(&ProviderKind::GeminiApi));
        assert!(!local.contains(&ProviderKind::CodexCli));

        let large_ctx = select_capable_providers(
            &caps,
            &CapabilityRequirements {
                local_only: false,
                needs_tools: true,
                needs_vision: false,
                needs_structured_output: false,
                min_context_tokens: 150_000,
            },
        );
        assert!(!large_ctx.contains(&ProviderKind::LocalLlama));
        assert!(large_ctx.contains(&ProviderKind::AnthropicApi));
        assert!(large_ctx.contains(&ProviderKind::GeminiApi));
        assert!(large_ctx.contains(&ProviderKind::CodexCli));
    }

    #[test]
    fn agy_sends_one_user_frame_over_stdin_without_prompt_in_argv() {
        let prompt = "тест\\n\"ответ\"\nследующая строка";
        let mut args = vec!["--output-format".into(), "stream-json".into()];
        let body = agy_input(Path::new("/usr/bin/agy"), &mut args, prompt).unwrap();
        assert_eq!(
            args,
            [
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json"
            ]
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat", "mock-agy"])
            .args(&args)
            .stdout(Stdio::piped());
        let mut input = CliInput::attach(&mut cmd, Some(&body)).unwrap();
        let child = cmd.spawn().unwrap();
        drop(cmd);
        input.pump(10);
        drop(input);
        let frame = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        assert_eq!(frame.lines().count(), 1);
        assert!(frame.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&frame).unwrap(),
            serde_json::json!({"event":"user","message":{"content":prompt}})
        );
    }

    #[tokio::test]
    async fn cancellation_reaps_stalled_cli_even_with_full_stdin() {
        use crate::agent::AgentModelBackend;
        use std::os::unix::fs::PermissionsExt;

        for delegated in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("mock-stalled-cli");
            let pid_file = dir.path().join("pid");
            std::fs::write(&script, "#!/bin/sh\necho $$ > pid\nexec sleep 6\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let cancel = Cancel::default();
            let prompt = "x".repeat(2 * 1024 * 1024);
            let stop = async {
                for _ in 0..200 {
                    if pid_file.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                cancel.cancel();
            };
            let run = async {
                if delegated {
                    let result = run_codex_cli_with_binary(
                        &script,
                        CodexCliConfig {
                            workspace: dir.path().to_owned(),
                            prompt,
                            policy: AgentPolicy::ReadOnly,
                            external_consent: true,
                            model: None,
                        },
                        &cancel,
                        &ApprovalGate::deny_all(),
                        |_| {},
                    )
                    .await
                    .unwrap();
                    assert!(result.cancelled);
                } else {
                    let mut backend = CliModelBackend::with_binary(
                        ProviderKind::CodexCli,
                        script,
                        None,
                        ReasoningEffort::Auto,
                        dir.path().to_owned(),
                        true,
                    )
                    .unwrap();
                    let messages = [serde_json::json!({"role":"user","content":prompt})];
                    let result = backend.turn(&messages, &[], 32, &cancel, &mut |_| {}).await;
                    assert!(result.is_err_and(|e| e.to_string().contains("Остановлено")));
                }
            };
            let start = Instant::now();
            tokio::join!(run, stop);
            assert!(start.elapsed() < Duration::from_secs(3));
            let pid = std::fs::read_to_string(pid_file)
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap();
            assert!(!crate::platform::process_alive(pid));
        }
    }

    #[test]
    fn agy_stream_ignores_non_response_steps_and_requires_terminal_success() {
        let mut agy = AgyStream::default();
        let mut text = String::new();
        let mut stream = String::new();
        let mut emit = |event| {
            if let AgentStreamEvent::TextDelta(delta) = event {
                stream.push_str(&delta);
            }
        };
        for frame in [
            serde_json::json!({"event":"init"}),
            serde_json::json!({"event":"step_update","step_update":{"step_type":"user_input","text_delta":"hidden"}}),
            serde_json::json!({"event":"step_update","step_update":{"step_type":"agent_response","text_delta":"Ответ"}}),
        ] {
            agy.consume(&frame, &mut text, &mut emit);
        }
        assert!(agy.failure().is_some());
        agy.consume(&serde_json::json!({"event":"result","result":{"status":"SUCCESS","response":"Ответ!"}}),&mut text,&mut emit);
        assert!(agy.failure().is_none());
        assert_eq!(stream, "Ответ!");
        assert_eq!(text, stream);
        let mut failed = AgyStream::default();
        failed.consume(&serde_json::json!({"event":"result","result":{"status":"ERROR","error":"429 private@example.com"}}),&mut text,&mut |_|{});
        assert_eq!(
            failed.failure(),
            Some("rate_limit: исчерпан лимит подписки")
        );
    }

    #[test]
    fn cli_subscription_launch_does_not_inherit_secrets_or_endpoint_overrides() {
        for kind in [ProviderKind::CodexCli, ProviderKind::AgyCli] {
            // No mutation of the test runner's global environment.
            let mut cmd = Command::new("unused");
            let forbidden = [
                "OPENAI_API_KEY",
                "CODEX_API_KEY",
                "GEMINI_API_KEY",
                "AGY_ADC_AUTH",
                "OPENAI_BASE_URL",
                "GOOGLE_APPLICATION_CREDENTIALS",
                "LD_PRELOAD",
                "NODE_OPTIONS",
            ];
            for key in forbidden {
                cmd.env(key, "sentinel");
            }
            configure_subscription_env(kind, &mut cmd);
            assert!(
                cmd.get_envs()
                    .all(|(key, _)| !forbidden.iter().any(|k| key == *k))
            );
            let detail = cli_diagnostic(kind, "429 rate_limit private@example.com");
            assert!(detail.contains("rate_limit") && !detail.contains("private"));
        }
        let mut codex = Vec::new();
        codex_subscription_args(&mut codex);
        assert!(codex.iter().any(|a| a == "forced_login_method='chatgpt'"));
        let mut agy = Vec::new();
        agy_subscription_args(&mut agy);
        let settings: Value = serde_json::from_str(agy.last().unwrap()).unwrap();
        assert_eq!(settings["useG1Credits"], false);
        assert_eq!(settings["modelProvider"], "");
        assert_eq!(settings["toolPermission"], "strict");
    }

    #[test]
    fn probe_subscription_auth_detects_logged_in_and_logged_out_without_leaking_email() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let make_script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            fs::write(&path, body).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
            path
        };

        let codex_bin = make_script(
            "codex",
            "#!/bin/sh\necho 'Logged in using ChatGPT'\nexit 0\n",
        );
        let codex = probe_subscription_auth_with_binary(ProviderKind::CodexCli, Some(&codex_bin));
        assert!(codex.installed);
        assert_eq!(codex.authenticated, Some(true));
        assert_eq!(codex.summary_ru, "авторизован (ChatGPT)");
        let api = make_script(
            "api-codex",
            "#!/bin/sh\necho 'Logged in using an API key - private'\n",
        );
        let probe = probe_subscription_auth_with_binary(ProviderKind::CodexCli, Some(&api));
        assert_eq!(probe.authenticated, Some(false));
        assert!(!probe.summary_ru.contains("private"));

        let agy_bin = make_script(
            "agy",
            "#!/bin/sh\necho 'Signed in as secret@example.com (Google OAuth).'\nexit 0\n",
        );
        let agy = probe_subscription_auth_with_binary(ProviderKind::AgyCli, Some(&agy_bin));
        assert!(agy.installed);
        assert_eq!(agy.authenticated, Some(true));
        assert!(!agy.summary_ru.contains("secret@example.com"));
        assert_eq!(agy.summary_ru, "авторизован (Google OAuth)");

        let claude_bin = make_script("claude", "#!/bin/sh\necho 'Not logged in'\nexit 1\n");
        let claude =
            probe_subscription_auth_with_binary(ProviderKind::ClaudeCli, Some(&claude_bin));
        assert!(claude.installed);
        assert_eq!(claude.authenticated, Some(false));
        assert!(claude.summary_ru.contains("kaic auth claude"));

        let missing = probe_subscription_auth_with_binary(ProviderKind::ClaudeCli, None);
        assert!(!missing.installed);
        assert_eq!(missing.authenticated, None);
    }
}
