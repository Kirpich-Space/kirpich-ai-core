//! Нативный inline-терминальный интерфейс KAIC (без полноэкранного alt-screen и без внешних TUI-крейтов).
//! Работает в основном буфере терминала с нативным scrollback (TrueColor, ANSI-16, SSH, голый TTY).

pub mod logo;
pub mod render;
pub mod term;

use crate::{
    agent::{
        AcceptanceCriteria, AgentEvent, AgentLimits, AgentPolicy, AgentRunResult, AgentSeat,
        AgentStreamEvent, AnthropicApiBackend, ApprovalGate, ApprovalHandle, ArenaBackendSlot,
        ArenaCandidateSpec, ArenaRunReport, BackgroundJobManager, CompactionSummary,
        ContextMetrics, EvidenceRequirement, ExecPolicy, ExecutionMode, FileExpectation,
        FileTransactionJournal, GeminiApiBackend, HardwareBudget, LiveEffortControl, LspAction,
        LspQueryRequest, ManagedServerBackend, ModelEffortCapabilities, OllamaBackend,
        OpenAiCompatBackend, PauseSignal, PendingApproval, PersistentStopReason,
        ProjectIntelligenceIndex, ProviderKind, QuotaSaverMode, QuotaSavingsLedger,
        ReasoningEffort, RoutingDecision, RoutingPolicy, RunTelemetry, SandboxMode, SkillEntry,
        SkillLayer, SubtaskRecord, SwarmLiveSnapshot, TaskPlan, VerificationEvidence,
        VerificationStatus, WorkflowMode, WorkspaceGuard, analyze_task_profile,
        apply_arena_candidate, build_compact_skill_bundle, cached_agy_models, cached_api_models,
        cached_claude_models, cached_codex_models, candidates_from_capabilities,
        cli_models_for_provider, context, create_workspace_skill_template, discover_all_skills,
        evaluate_verification, find_in_path, is_legacy_model_desc, list_task_checkpoints,
        match_skills_for_prompt, models_loading, normalize_cli_model_arg, plan_adaptive_execution,
        prepare_scout_brief, probe_lsp_servers, probe_providers, probe_sandbox, query_lsp,
        read_skill_content, refresh_models_async, resolve_model_effort_capabilities,
        resume_agent_from_checkpoint, route_model, run_agent_with_message, run_arena,
        run_tui_adaptive_swarm_with_efforts, seed_agy_models_cache, seed_claude_models_cache,
        seed_codex_models_cache,
    },
    attachments::{self, Attachment},
    catalog,
    llama::{ActiveBackend, ComputeDevice, ManagedServer, probe_gpu_vram},
    locale::text as tr,
    memory,
    network::Cancel,
    sse::StreamEvent,
    storage::{self, Chat, GeneratedMedia, Message, SavedState},
};
use anyhow::{Context, Result, bail};
use logo::LogoMode;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, Read, Write},
    net::{SocketAddr, TcpStream},
    ops::Range,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use term::{
    ColorMode, InlineViewport, InputParser, KeyEvent, RawTerminalGuard, TerminalProfile, TuiTheme,
    is_tty, read_stdin_nonblocking, take_resize_flag, terminal_size, wait_stdin_ready,
};
use uuid::Uuid;

pub const CONFIG_ITEMS_COUNT: usize = 13;

/// Динамические элементы меню `Ctrl+S` (пункт `ReasoningEffort` включается только для моделей,
/// реально поддерживающих настраиваемый reasoning effort).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigItemKind {
    ModelAndProvider,
    ReasoningEffort,
    ExecutionMode,
    Theme,
    Logo,
    Density,
    Device,
    FilePolicy,
    ExecPolicy,
    ContextWindow,
    StepLimit,
    ExternalConsent,
    PureModelsOnly,
    DynamicMode,
}
const PHOTO_PROMPT: &str = "Опиши прикреплённые изображения.";

#[derive(Clone, Debug)]
pub struct TuiConfig {
    pub data_dir: PathBuf,
    pub workspace: PathBuf,
    pub provider: ProviderKind,
    pub model: String,
    pub endpoint: String,
    pub policy: AgentPolicy,
    pub exec_policy: ExecPolicy,
    pub allow_external: bool,
    /// Режим «только чистые модели»: скрывает и блокирует сторонние CLI-оболочки (`codex`/`claude`/`agy`).
    pub pure_models_only: bool,
    /// Разрешает веб-поиск и чтение документации в текущей сессии (`--allow-web` / `--no-web`).
    pub allow_web: Option<bool>,
    /// По умолчанию `false`: динамическое взаимодействие включается только явно пользователем.
    pub dynamic_interaction: bool,
    pub resume_session: Option<String>,
    pub color_override: Option<ColorMode>,
    pub theme_override: Option<TuiTheme>,
    pub logo_override: Option<LogoMode>,
    pub device_override: Option<ComputeDevice>,
    pub explicit_model_cli: bool,
}

/// Плотность отображения диалога (`/density`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DensityMode {
    #[default]
    Comfortable,
    Compact,
}

impl DensityMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "comfortable" | "normal" | "default" | "relaxed" => Some(Self::Comfortable),
            "compact" | "dense" | "tight" => Some(Self::Compact),
            _ => None,
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Comfortable => tr("Comfortable", "Комфортная"),
            Self::Compact => tr("Compact", "Компактная"),
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Comfortable => Self::Compact,
            Self::Compact => Self::Comfortable,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FavoriteModel {
    pub provider: ProviderKind,
    pub model: String,
}

fn default_true() -> bool {
    true
}

/// Локальные настройки внешнего вида и избранных моделей TUI (`<data_dir>/tui-prefs.json`).
/// Секреты, токены и API-ключи здесь никогда не хранятся.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiPrefs {
    pub theme: TuiTheme,
    pub logo_mode: LogoMode,
    pub density: DensityMode,
    pub device: ComputeDevice,
    pub effort: ReasoningEffort,
    pub openrouter_sort: crate::agent::OpenRouterSort,
    pub last_provider: Option<ProviderKind>,
    pub last_model: Option<String>,
    pub last_endpoint: Option<String>,
    pub last_policy: Option<AgentPolicy>,
    pub last_exec_policy: Option<ExecPolicy>,
    pub explicit_mode_saved: bool,
    pub dynamic_interaction: Option<bool>,
    pub max_steps: Option<usize>,
    pub max_wall_secs: Option<u64>,
    pub cached_codex_models: Vec<(String, String, String)>,
    pub cached_claude_models: Vec<(String, String, String)>,
    pub cached_agy_models: Vec<(String, String)>,
    pub favorites: Vec<FavoriteModel>,
    pub custom_models: Vec<FavoriteModel>,
    pub quota_saver_mode: QuotaSaverMode,
    #[serde(default = "default_true")]
    pub auto_skills_enabled: bool,
    pub pinned_skills: Vec<String>,
    #[serde(default)]
    pub native_effort_by_model: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default)]
    pub allow_external: Option<bool>,
    #[serde(default)]
    pub pure_models_only: bool,
    #[serde(default = "default_true")]
    pub allow_web_search: bool,
    #[serde(default)]
    pub web_search_explicit: bool,
}

impl Default for TuiPrefs {
    fn default() -> Self {
        Self {
            theme: TuiTheme::default(),
            logo_mode: LogoMode::default(),
            density: DensityMode::default(),
            device: ComputeDevice::default(),
            effort: ReasoningEffort::default(),
            openrouter_sort: crate::agent::OpenRouterSort::default(),
            last_provider: None,
            last_model: None,
            last_endpoint: None,
            last_policy: None,
            last_exec_policy: None,
            explicit_mode_saved: false,
            dynamic_interaction: None,
            max_steps: None,
            max_wall_secs: None,
            cached_codex_models: Vec::new(),
            cached_claude_models: Vec::new(),
            cached_agy_models: Vec::new(),
            favorites: Vec::new(),
            custom_models: Vec::new(),
            quota_saver_mode: QuotaSaverMode::default(),
            auto_skills_enabled: true,
            pinned_skills: Vec::new(),
            native_effort_by_model: std::collections::BTreeMap::new(),
            execution_mode: ExecutionMode::Standard,
            allow_external: None,
            pure_models_only: false,
            allow_web_search: true,
            web_search_explicit: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolEntry {
    pub id: String,
    pub name: String,
    pub ok: Option<bool>,
    pub summary: String,
    pub output_preview: String,
    pub diff_preview: Option<String>,
    pub expanded: bool,
}

#[derive(Clone, Debug)]
pub enum TranscriptItem {
    User {
        text: String,
    },
    Assistant {
        text: String,
        streaming: bool,
        metrics: Option<(u32, f32, f32)>,
    },
    Tool(ToolEntry),
    Subtask(SubtaskRecord),
    Arena(ArenaRunReport),
    Notice {
        text: String,
        is_error: bool,
    },
}

/// Вкладка-категория в интерактивном каталоге скиллов (`/skills`, `Ctrl+K`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SkillCategory {
    #[default]
    All,
    Active,
    Workspace,
    Global,
    Builtin,
}

impl SkillCategory {
    pub const ALL: &'static [Self] = &[
        Self::All,
        Self::Active,
        Self::Workspace,
        Self::Global,
        Self::Builtin,
    ];

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::All => "Все",
            Self::Active => "Активные",
            Self::Workspace => "Проект",
            Self::Global => "Система",
            Self::Builtin => "Встроенные",
        }
    }

    pub fn cycle(self, delta: isize) -> Self {
        let len = Self::ALL.len() as isize;
        let idx = Self::ALL.iter().position(|&c| c == self).unwrap_or(0) as isize;
        Self::ALL[(idx + delta).rem_euclid(len) as usize]
    }
}

pub fn filtered_skill_indices(
    items: &[SkillEntry],
    category: SkillCategory,
    filter: &str,
    active_skills: &[String],
) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            let in_cat = match category {
                SkillCategory::All => true,
                SkillCategory::Active => active_skills.iter().any(|id| id == &s.id),
                SkillCategory::Workspace => s.layer == SkillLayer::Workspace,
                SkillCategory::Global => s.layer == SkillLayer::Global,
                SkillCategory::Builtin => s.layer == SkillLayer::Builtin,
            };
            if !in_cat {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            s.id.to_lowercase().contains(&needle)
                || s.name.to_lowercase().contains(&needle)
                || s.description.to_lowercase().contains(&needle)
                || s.tags.iter().any(|t| t.to_lowercase().contains(&needle))
        })
        .map(|(idx, _)| idx)
        .collect()
}

/// Вкладка-категория в интерактивном выборе моделей (`/model`, `Ctrl+P`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelCategory {
    #[default]
    All,
    Local,
    Codex,
    Claude,
    Agy,
    Api,
    Favorites,
}

impl ModelCategory {
    pub const ALL: &'static [Self] = &[
        Self::All,
        Self::Local,
        Self::Codex,
        Self::Claude,
        Self::Agy,
        Self::Api,
        Self::Favorites,
    ];

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::All => tr("All", "Все"),
            Self::Local => tr("Local", "Локальные"),
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Agy => "Agy",
            Self::Api => "API",
            Self::Favorites => tr("★ Favorites", "★ Избранное"),
        }
    }

    fn cycle(self, delta: isize) -> Self {
        let categories = Self::ALL;
        let idx = categories.iter().position(|&c| c == self).unwrap_or(0) as isize;
        categories[(idx + delta).rem_euclid(categories.len() as isize) as usize]
    }
}

/// Элемент интерактивного меню выбора модели и провайдера (`/model` или `Ctrl+P`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOption {
    pub provider: ProviderKind,
    pub model: String,
    pub title: String,
    pub endpoint: Option<String>,
    pub locality_local: bool,
    pub show_in_all: bool,
    pub badge_ru: String,
    pub detail_ru: String,
    pub size_label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderOption {
    pub id: &'static str,
    pub label: &'static str,
    pub status: &'static str,
    pub active: bool,
}

fn filtered_providers<'a>(items: &'a [ProviderOption], filter: &str) -> Vec<&'a ProviderOption> {
    let query = filter.trim().to_lowercase();
    items
        .iter()
        .filter(|item| item.id.contains(&query) || item.label.to_lowercase().contains(&query))
        .collect()
}

/// Активное интерактивное меню над/под композером.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ActiveMenu {
    #[default]
    None,
    ModelPicker {
        category: ModelCategory,
        filter: String,
        cursor: usize,
        items: Vec<ModelOption>,
        ollama_live_count: usize,
    },
    ProviderPicker {
        filter: String,
        cursor: usize,
        items: Vec<ProviderOption>,
    },
    ThemePicker {
        cursor: usize,
        original_theme: TuiTheme,
    },
    ConfigMenu {
        cursor: usize,
    },
    SessionPicker {
        filter: String,
        cursor: usize,
        rename_buf: Option<String>,
        confirm_delete: Option<Uuid>,
    },
    SkillPicker {
        category: SkillCategory,
        filter: String,
        cursor: usize,
        items: Vec<SkillEntry>,
    },
}

pub fn is_trivial_greeting_or_generic(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    matches!(
        clean.as_str(),
        "" | "новый разговор"
            | "новая сессия"
            | "привет"
            | "прив"
            | "приветик"
            | "здравствуй"
            | "здравствуйте"
            | "добрый день"
            | "доброе утро"
            | "добрый вечер"
            | "доброй ночи"
            | "хай"
            | "ку"
            | "йо"
            | "салют"
            | "здарова"
            | "дарова"
            | "hi"
            | "hello"
            | "hey"
            | "yo"
            | "sup"
            | "ping"
            | "тест"
            | "test"
            | "ок"
            | "окей"
            | "ok"
            | "okay"
            | "да"
            | "нет"
            | "ага"
            | "угу"
            | "спс"
            | "спасибо"
            | "thanks"
            | "thank you"
            | "как дела"
            | "ты тут"
            | "ты здесь"
            | "работаешь"
            | "проверка"
            | "check"
    )
}

fn strip_leading_greeting(s: &str) -> &str {
    let lower = s.to_lowercase();
    const PREFIXES: &[&str] = &[
        "привет",
        "здравствуйте",
        "здравствуй",
        "добрый день",
        "доброе утро",
        "добрый вечер",
        "хай",
        "ку",
        "йо",
        "hello",
        "hey",
        "hi",
    ];
    for p in PREFIXES {
        if let Some(rest_lower) = lower.strip_prefix(p) {
            let byte_pos = s.len() - rest_lower.len();
            if !s.is_char_boundary(byte_pos) {
                continue;
            }
            let after = &s[byte_pos..];
            let next_char = after.chars().next();
            if matches!(
                next_char,
                Some(',' | '!' | ':' | ';' | '.' | '-' | '—' | ' ')
            ) {
                let stripped = after.trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '!' | ':' | ';' | '.' | '-' | '—')
                });
                if !stripped.is_empty() {
                    return stripped;
                }
            }
        }
    }
    s
}

/// Строит читаемое название сессии из содержательного запроса пользователя.
/// Возвращает `None` для коротких приветствий и пустых реплик («привет», «тест», «ок»).
pub fn derive_session_title(prompt: &str) -> Option<String> {
    let mut joined = String::new();
    for line in prompt.lines() {
        let l = line
            .trim()
            .trim_start_matches(|c: char| matches!(c, '#' | '>' | '*' | '-' | '•' | '`'))
            .trim();
        if l.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(l);
        if joined.chars().count() >= 96 {
            break;
        }
    }
    let collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    let without_greeting = strip_leading_greeting(&collapsed).trim();
    if is_trivial_greeting_or_generic(without_greeting) {
        return None;
    }
    let cleaned = without_greeting
        .replace('`', "")
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '«' | '»'))
        .to_string();
    if is_trivial_greeting_or_generic(&cleaned) {
        return None;
    }

    // Первая буква заглавная
    let mut chars = cleaned.chars();
    let capitalized = match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => return None,
    };

    // Аккуратная обрезка по границе слова до 56 символов
    const MAX_CHARS: usize = 56;
    if capitalized.chars().count() <= MAX_CHARS {
        return Some(capitalized);
    }
    let mut out = String::new();
    for word in capitalized.split_whitespace() {
        let next_len = if out.is_empty() {
            word.chars().count()
        } else {
            out.chars().count() + 1 + word.chars().count()
        };
        if next_len > MAX_CHARS.saturating_sub(1) {
            if out.is_empty() {
                out = word.chars().take(MAX_CHARS.saturating_sub(1)).collect();
            }
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    let out = out
        .trim_end_matches(|c: char| matches!(c, ',' | '.' | ':' | ';' | '-' | '—'))
        .to_string();
    Some(format!("{out}…"))
}

pub fn first_substantive_title(chat: &Chat) -> Option<String> {
    chat.messages
        .iter()
        .filter(|m| m.role == "user")
        .find_map(|m| derive_session_title(&m.content))
}

pub fn workspace_basename(path: &str) -> Option<&str> {
    let p = path.trim();
    if p.is_empty() {
        return None;
    }
    Path::new(p)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
}

pub fn normalize_session_title(chat: &Chat) -> String {
    if chat.custom_title && !chat.title.trim().is_empty() {
        return chat.title.trim().to_string();
    }
    if !is_trivial_greeting_or_generic(&chat.title) {
        return chat.title.trim().to_string();
    }
    if let Some(derived) = first_substantive_title(chat) {
        return derived;
    }
    if chat.messages.is_empty() {
        if let Some(ws) = workspace_basename(&chat.options.workspace_path) {
            return format!("Новая сессия · {ws}");
        }
        return "Новая сессия".into();
    }
    if let Some(ws) = workspace_basename(&chat.options.workspace_path) {
        format!("Диалог · {ws}")
    } else {
        "Диалог".into()
    }
}

pub fn session_model_label(chat: &Chat) -> String {
    let raw = if !chat.options.provider_model.trim().is_empty() {
        chat.options.provider_model.trim()
    } else if !chat.model.trim().is_empty() {
        chat.model.trim()
    } else {
        ""
    };
    if raw.is_empty() {
        return chat.options.provider.short_label().to_string();
    }
    let clean = raw
        .rsplit('/')
        .next()
        .unwrap_or(raw)
        .trim_end_matches(".gguf")
        .trim_end_matches(".GGUF");
    clean.to_string()
}

pub fn format_relative_time_ru(epoch_secs: Option<u64>) -> String {
    let Some(ts) = epoch_secs else {
        return String::new();
    };
    let Some(now) = storage::epoch_now() else {
        return String::new();
    };
    let diff = now.saturating_sub(ts);
    if diff < 60 {
        "только что".into()
    } else if diff < 3600 {
        format!("{} мин назад", diff / 60)
    } else if diff < 86_400 {
        format!("{} ч назад", diff / 3600)
    } else if diff < 172_800 {
        "вчера".into()
    } else if diff < 7 * 86_400 {
        format!("{} дн назад", diff / 86_400)
    } else if diff < 30 * 86_400 {
        format!("{} нед назад", (diff / (7 * 86_400)).max(1))
    } else {
        format!("{} мес назад", (diff / (30 * 86_400)).max(1))
    }
}

pub fn is_empty_unnamed_chat(chat: &Chat) -> bool {
    chat.messages.is_empty() && !chat.custom_title
}

/// Индексы сессий для интерактивного `SessionPicker`:
/// скрывает пустые безымянные неактивные сессии, фильтрует по названию/ID/модели/проекту
/// и сортирует по времени последнего обновления (свежие сверху).
pub fn filtered_session_indices(chats: &[Chat], active_idx: usize, filter: &str) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    let mut indices: Vec<usize> = chats
        .iter()
        .enumerate()
        .filter(|(idx, c)| {
            if *idx != active_idx && is_empty_unnamed_chat(c) {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            let title = normalize_session_title(c).to_lowercase();
            let raw_title = c.title.to_lowercase();
            let id_short = short_uuid(c.id).to_lowercase();
            let model = session_model_label(c).to_lowercase();
            let ws = workspace_basename(&c.options.workspace_path)
                .unwrap_or("")
                .to_lowercase();
            title.contains(&needle)
                || raw_title.contains(&needle)
                || id_short.contains(&needle)
                || model.contains(&needle)
                || ws.contains(&needle)
        })
        .map(|(idx, _)| idx)
        .collect();

    indices.sort_by(|&a, &b| {
        let ta = chats[a].updated_at.or(chats[a].created_at).unwrap_or(0);
        let tb = chats[b].updated_at.or(chats[b].created_at).unwrap_or(0);
        tb.cmp(&ta)
            .then_with(|| (b == active_idx).cmp(&(a == active_idx)))
    });
    indices
}

pub fn filtered_model_indices(
    items: &[ModelOption],
    category: ModelCategory,
    filter: &str,
    favorites: &[FavoriteModel],
) -> Vec<usize> {
    let needle = filter.trim().to_lowercase();
    let mut matches: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, opt)| {
            let is_fav = favorites
                .iter()
                .any(|f| f.provider == opt.provider && f.model == opt.model);
            let in_cat = match category {
                ModelCategory::All => opt.show_in_all || !needle.is_empty() || is_fav,
                ModelCategory::Local => opt.locality_local,
                ModelCategory::Codex => opt.provider == ProviderKind::CodexCli,
                ModelCategory::Claude => opt.provider == ProviderKind::ClaudeCli,
                ModelCategory::Agy => opt.provider == ProviderKind::AgyCli,
                ModelCategory::Api => matches!(
                    opt.provider,
                    ProviderKind::AnthropicApi
                        | ProviderKind::OpenAiCompat
                        | ProviderKind::GeminiApi
                ),
                ModelCategory::Favorites => is_fav,
            };
            if !in_cat {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            opt.title.to_lowercase().contains(&needle)
                || opt.model.to_lowercase().contains(&needle)
                || opt.provider.short_label().to_lowercase().contains(&needle)
                || opt.badge_ru.to_lowercase().contains(&needle)
                || opt.detail_ru.to_lowercase().contains(&needle)
        })
        .map(|(i, _)| i)
        .collect();

    // Группируем: избранное -> локальные -> остальные (стабильная сортировка)
    matches.sort_by_key(|&idx| {
        let opt = &items[idx];
        let is_fav = favorites
            .iter()
            .any(|f| f.provider == opt.provider && f.model == opt.model);
        (!is_fav, !opt.locality_local)
    });
    matches
}

#[derive(Clone, Debug, PartialEq)]
pub enum TuiAction {
    CommitSlice {
        start: usize,
        end: usize,
    },
    ClearScreen,
    RunPrompt(String),
    RunAgent(String),
    RunQuickChat(String),
    RunAdaptiveSwarm {
        prompt: String,
        width: usize,
    },
    RunArena {
        task: String,
        specs: Vec<ArenaCandidateSpec>,
        check_command: Option<String>,
    },
    ResumeCheckpoint {
        task_id: String,
    },
    CancelRun,
    RespondApproval {
        request_id: String,
        action_digest: String,
        approved: bool,
    },
    ResetServer,
    RefreshModels,
    Subscriptions(Vec<String>),
    StartOpenRouterOAuth,
    StartOAuthFlow {
        provider: String,
        device: bool,
    },
    RefreshOAuth {
        provider: String,
    },
    TestApiAuth {
        provider: String,
        endpoint: Option<String>,
    },
    Redraw,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnKind {
    Auto,
    Agent,
    QuickChat,
    Swarm(usize),
    AdaptiveSwarm(usize),
}

pub struct SlashDef {
    pub cmd: &'static str,
    pub args: &'static str,
    pub desc: &'static str,
    pub shortcut: &'static str,
}
impl SlashDef {
    fn description(&self) -> &'static str {
        let english = match self.cmd {
            "/model" => "Select a model",
            "/provider" => "Select a model provider",
            "/key" => "Configure a model API key",
            "/subscriptions" => "Manage subscriptions and delegate a task",
            "/auth" => "Connect OpenRouter OAuth PKCE, Direct APIs or CLI subscriptions",
            "/pure" => "Toggle pure-models-only mode (hide/block CLI wrappers)",
            "/theme" => "Choose a theme",
            "/config" => "Open session settings",
            "/resume" => "Resume a session",
            "/new" => "Start a new session",
            "/rename" => "Rename the current session",
            "/fork" => "Fork the session with its history",
            "/sessions" => "Manage saved sessions",
            "/compact" => "Compact conversation history",
            "/status" => "Show the model, policies and context usage",
            "/system" => "Set or clear the session system prompt",
            "/export" => "Export the chat to Markdown",
            "/clear" => "Clear the screen",
            "/help" => "Show commands and keyboard shortcuts",
            "/quit" | "/exit" => "Save and exit",
            "/effort" => "Set reasoning effort",
            "/device" => "Select the compute device",
            "/mode" => "Change execution and file policy presets",
            "/yolo" => "Allow unrestricted execution and file writes",
            "/policy" => "Change the file access policy",
            "/exec" => "Change the execution policy",
            "/context" => "Set the context window",
            "/logo" => "Change the logo style",
            "/density" => "Change transcript density",
            "/toggle" => "Expand or collapse tool output",
            "/skills" => "Manage workspace skills",
            "/endpoint" => "Set the model API endpoint",
            "/consent" => "Allow or stop remote context sharing",
            "/ask" => "Ask a local model for a quick answer",
            "/attach" => "Attach or clear images",
            "/agents" => "Show subtasks and verification status",
            "/swarm" => "Use a team for the next task",
            "/memory" => "Review memory and project history",
            "/verify" => "Require evidence before completing a task",
            "/dinamic" => "Control the dynamic interaction mode",
            "/budget" => "Set step and wall-clock limits",
            "/plan" => "Show the current task plan",
            "/telemetry" => "Show last run telemetry and sandbox stats",
            "/sandbox" => "Configure OS command sandbox mode",
            "/lsp" => "Inspect LSP servers or file diagnostics",
            "/workflow" => {
                "Switch adaptive workflow mode (fast|deep|swarm|local|review|engineering)"
            }
            "/route" => "Configure or explain intelligent model routing",
            "/intel" => "Inspect persistent Project Intelligence & impact",
            "/checkpoints" => "List recoverable continuous engineering checkpoints",
            "/undo" => "Roll back the last reversible agent file transaction",
            "/jobs" => "Show active and recent background jobs and timers",
            "/profile" => "Manage isolated agent profiles and SOUL.md / USER.md",
            "/cron" => "Manage recurring cron jobs (5-field or @every, local-first)",
            "/mcp" => "Manage external MCP servers (list|enable|disable|rm)",
            "/gateway" => "Show gateway channels and Artix runit / BSD / systemd scripts",
            "/setup" => "Show setup summary for profile, APIs, MCP, cron and gateway",
            "/search" => {
                "Run the KAIC agent to research a topic online (web_search/fetch_docs) with [1]..[N] citations"
            }
            "/web" => "Toggle agent web tools (on|off|status|providers)",
            "/auto" => {
                "Manage KAIC Agent Harness automations (list|templates|from-template|pause|resume|rm)"
            }
            "/connector" => {
                "Manage agent connectors (GitHub, GitLab, RSS, Notion, Linear, Slack, Telegram, Jira)"
            }
            "/plugin" => "Manage Harness plugins (marketplace|list|install|enable|disable|rm)",
            _ => "Terminal command",
        };
        tr(english, self.desc)
    }
}

pub const SLASH_COMMANDS: &[SlashDef] = &[
    SlashDef {
        cmd: "/model",
        args: "[имя]",
        desc: "Выбрать модель или провайдера (GGUF, Ollama, API, CLI)",
        shortcut: "Ctrl+P",
    },
    SlashDef {
        cmd: "/provider",
        args: "[<id> [модель]|list|routing <sort>]",
        desc: "Выбрать провайдера со стрелками и поиском",
        shortcut: "",
    },
    SlashDef {
        cmd: "/key",
        args: "<провайдер> <ключ> | clear <провайдер>",
        desc: "Сохранить API-ключ в приватный .env (chmod 0600, отдельно от state.json)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/subscriptions",
        args: "[connect|status|models|usage|disconnect|run] [go|codex|agy]",
        desc: "Подписки и лимиты. Динамический выбор через run <id[/model],...> <задача>",
        shortcut: "",
    },
    SlashDef {
        cmd: "/auth",
        args: "[openrouter|vertex|codex|claude|agy|gemini]",
        desc: "Вход OpenRouter OAuth PKCE, Vertex AI ADC, прямые API и подписки CLI",
        shortcut: "",
    },
    SlashDef {
        cmd: "/theme",
        args: "[имя]",
        desc: "Выбрать тему оформления с живым предпросмотром",
        shortcut: "Ctrl+G",
    },
    SlashDef {
        cmd: "/config",
        args: "",
        desc: "Открыть настройки сессии, политик и внешнего вида",
        shortcut: "Ctrl+S",
    },
    SlashDef {
        cmd: "/resume",
        args: "[поиск|id]",
        desc: "Открыть менеджер сессий или возобновить по имени/ID",
        shortcut: "Ctrl+R",
    },
    SlashDef {
        cmd: "/new",
        args: "[название]",
        desc: "Начать новую чистую сессию",
        shortcut: "",
    },
    SlashDef {
        cmd: "/rename",
        args: "<название>",
        desc: "Переименовать текущую сессию",
        shortcut: "",
    },
    SlashDef {
        cmd: "/fork",
        args: "[название]",
        desc: "Создать копию (ветку) текущей сессии с историей",
        shortcut: "",
    },
    SlashDef {
        cmd: "/sessions",
        args: "[new|resume|rename|fork|delete|prune]",
        desc: "Управление сохранёнными сессиями",
        shortcut: "Ctrl+R",
    },
    SlashDef {
        cmd: "/compact",
        args: "",
        desc: "Сжать историю диалога для экономии контекста",
        shortcut: "",
    },
    SlashDef {
        cmd: "/status",
        args: "",
        desc: "Показать текущую модель, политики и расход контекста",
        shortcut: "",
    },
    SlashDef {
        cmd: "/system",
        args: "[текст|clear]",
        desc: "Задать или очистить системный промпт сессии",
        shortcut: "",
    },
    SlashDef {
        cmd: "/export",
        args: "[файл.md]",
        desc: "Сохранить текущий диалог в Markdown внутри проекта",
        shortcut: "",
    },
    SlashDef {
        cmd: "/clear",
        args: "",
        desc: "Очистить экран текущей сессии",
        shortcut: "Ctrl+L",
    },
    SlashDef {
        cmd: "/help",
        args: "",
        desc: "Полная справка по командам и клавишам",
        shortcut: "",
    },
    SlashDef {
        cmd: "/quit",
        args: "",
        desc: "Сохранить сессию и выйти",
        shortcut: "Ctrl+C",
    },
    SlashDef {
        cmd: "/effort",
        args: "[<нативный_уровень>]",
        desc: "Нативный уровень рассуждений текущей модели (без маппингов)",
        shortcut: "Ctrl+E",
    },
    SlashDef {
        cmd: "/persistent",
        args: "[on|off|standard|persistent]",
        desc: "Режим выполнения: Standard или Persistent (без лимита времени)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/pause",
        args: "",
        desc: "Мягкая пауза активного выполнения с сохранением чекпоинта",
        shortcut: "Ctrl+X",
    },
    SlashDef {
        cmd: "/resume-run",
        args: "[task_id]",
        desc: "Возобновить задачу с последнего (или указанного) чекпоинта",
        shortcut: "",
    },
    SlashDef {
        cmd: "/device",
        args: "[auto|cpu|gpu]",
        desc: "Устройство вычислений (Авто GPU→CPU / Только CPU / Только GPU)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/mode",
        args: "[safe|standard|auto|unrestricted]",
        desc: "Быстрое переключение режима (вкл. режим без ограничений и ∞ шагов)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/yolo",
        args: "",
        desc: "Включить полный режим без ограничений (full-access + unrestricted + ∞ шагов)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/policy",
        args: "[read-only|approval-required|workspace-write|full-access]",
        desc: "Изменить режим доступа к файлам (вкл. full-access без ограничений)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/exec",
        args: "[disabled|safe-inspect|confirm-user-code|allow-builds|unrestricted]",
        desc: "Изменить режим запуска кода и команд (вкл. unrestricted — любые команды)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/context",
        args: "[8k|16k|32k|64k|128k]",
        desc: "Задать размер контекстного окна модели",
        shortcut: "",
    },
    SlashDef {
        cmd: "/logo",
        args: "[auto|kitty|iterm2|halfblock|mono|compact|off]",
        desc: "Переключить стиль официального логотипа",
        shortcut: "",
    },
    SlashDef {
        cmd: "/density",
        args: "[comfortable|compact]",
        desc: "Переключить плотность отступов в диалоге",
        shortcut: "",
    },
    SlashDef {
        cmd: "/toggle",
        args: "[all|last]",
        desc: "Свернуть или развернуть вывод инструментов",
        shortcut: "Ctrl+O",
    },
    SlashDef {
        cmd: "/skills",
        args: "[list|use <id>|off <id>|auto [on|off]|new <id>|clear]",
        desc: "Каталог, автоподбор и создание инженерных скиллов",
        shortcut: "Ctrl+K",
    },
    SlashDef {
        cmd: "/endpoint",
        args: "[url]",
        desc: "Указать адрес локального или внешнего сервера API",
        shortcut: "",
    },
    SlashDef {
        cmd: "/consent",
        args: "[on|off]",
        desc: "Разрешить или запретить внешнюю передачу контекста",
        shortcut: "",
    },
    SlashDef {
        cmd: "/ask",
        args: "<вопрос>",
        desc: "Короткий ответ локальной модели без инструментов",
        shortcut: "",
    },
    SlashDef {
        cmd: "/attach",
        args: "[путь|clear]",
        desc: "Прикрепить фото из файла или буфера. clear — очистить вложения",
        shortcut: "Ctrl+V",
    },
    SlashDef {
        cmd: "/swarm",
        args: "[2–4|off|plan <задача>|status|<задача>]",
        desc: "Swarm 3.0: ролевой рой агентов или предпросмотр DAG-плана",
        shortcut: "",
    },
    SlashDef {
        cmd: "/quota",
        args: "[off|balanced|aggressive|reset]",
        desc: "Экономия квот подписок/API (Quota-Saver) и счётчик экономии",
        shortcut: "",
    },
    SlashDef {
        cmd: "/arena",
        args: "[<m1,m2> :: ]<задача> | apply <id>",
        desc: "Кросс-модельная Арена с проверкой тестами и обратимым apply",
        shortcut: "",
    },
    SlashDef {
        cmd: "/agents",
        args: "",
        desc: "Очередь, результаты и проверка подзадач текущего или последнего хода",
        shortcut: "",
    },
    SlashDef {
        cmd: "/memory",
        args: "[global] <remember|list|search|forget|history>",
        desc: "Долговременные заметки и поиск по истории проекта",
        shortcut: "",
    },
    SlashDef {
        cmd: "/verify",
        args: "[read|write|check|file <результат> -> <эталон>|off]",
        desc: "Требовать результата инструмента перед завершением задачи",
        shortcut: "",
    },
    SlashDef {
        cmd: "/dinamic",
        args: "[on|off|status]",
        desc: "Динамическое управление местами (по умолчанию выкл.)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/budget",
        args: "[unlimited|steps <n|0>|wall <сек|0>]",
        desc: "Лимит шагов и времени хода (по умолчанию ∞ без ограничений)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/plan",
        args: "",
        desc: "Показать структурированный план текущей или последней задачи",
        shortcut: "",
    },
    SlashDef {
        cmd: "/telemetry",
        args: "",
        desc: "Показать телеметрию и статистику OS-песочницы последнего прогона",
        shortcut: "",
    },
    SlashDef {
        cmd: "/sandbox",
        args: "[auto|required|off|status]",
        desc: "Режим изоляции команд ОС (bubblewrap / Landlock)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/lsp",
        args: "[status|diagnostics <путь>]",
        desc: "Статус нативных LSP-серверов и диагностика файла",
        shortcut: "",
    },
    SlashDef {
        cmd: "/workflow",
        args: "[fast|deep|swarm|local|review|engineering]",
        desc: "Инженерный режим выполнения (влияет на бюджет, LSP, sandbox и intel)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/route",
        args: "[quality|cost|latency|local|cloud|balanced|explain <задача>]",
        desc: "Политика интеллектуальной маршрутизации моделей и объяснение выбора",
        shortcut: "",
    },
    SlashDef {
        cmd: "/intel",
        args: "[summary|impact <путь>|query <текст>]",
        desc: "Проектная память, граф зависимостей и тест↔реализация",
        shortcut: "",
    },
    SlashDef {
        cmd: "/checkpoints",
        args: "",
        desc: "Список сохранённых контрольных точек прерванных задач",
        shortcut: "",
    },
    SlashDef {
        cmd: "/undo",
        args: "",
        desc: "Откатить последнюю обратимую файловую транзакцию агента",
        shortcut: "",
    },
    SlashDef {
        cmd: "/jobs",
        args: "",
        desc: "Показать активные и недавние фоновые команды/таймеры",
        shortcut: "",
    },
    SlashDef {
        cmd: "/pure",
        args: "[on|off]",
        desc: "Режим только чистых моделей (скрыть и отключить сторонние CLI-оболочки)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/setup",
        args: "",
        desc: "Сводка настройки профиля, API, подписок, MCP, cron и gateway",
        shortcut: "",
    },
    SlashDef {
        cmd: "/profile",
        args: "[list|show|create|use|soul|user]",
        desc: "Изолированные профили агентов и SOUL.md / USER.md / MEMORY.md",
        shortcut: "",
    },
    SlashDef {
        cmd: "/cron",
        args: "[list|status|create|pause|resume|rm]",
        desc: "Постоянный планировщик задач (5 полей или @every, local-first)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/mcp",
        args: "[list|enable|disable|rm]",
        desc: "Управление внешними MCP-серверами (allowlist + HITL)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/gateway",
        args: "[status|service-script [runit|openrc|freebsd-rc|systemd]]",
        desc: "Каналы Gateway и генератор сервисов Artix runit / OpenRC / BSD / systemd",
        shortcut: "",
    },
    SlashDef {
        cmd: "/search",
        args: "[--deep] [--focus <f>] <запрос>",
        desc: "Веб-поиск и Deep Research с цитированием [1]..[N]",
        shortcut: "",
    },
    SlashDef {
        cmd: "/web",
        args: "[on|off|status|providers]",
        desc: "Включить/выключить веб-поиск и показать поисковые движки",
        shortcut: "",
    },
    SlashDef {
        cmd: "/auto",
        args: "[list|templates|from-template|pause|resume|rm|history]",
        desc: "Perplexity-style автоматизации с DiffGate (доставка только при изменениях)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/connector",
        args: "[list|catalog|enable|disable|rm]",
        desc: "Коннекторы (GitHub, GitLab, RSS, Notion, Linear, Slack, Telegram, Jira)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/plugin",
        args: "[list|marketplace|install|enable|disable|rm]",
        desc: "Плагины KAIC (скиллы, коннекторы, MCP, slash-команды, хуки)",
        shortcut: "",
    },
    SlashDef {
        cmd: "/exit",
        args: "",
        desc: "Выход (синоним /quit)",
        shortcut: "",
    },
];

pub fn matching_slash_commands(prefix: &str) -> Vec<usize> {
    let head = prefix.split_whitespace().next().unwrap_or("");
    SLASH_COMMANDS
        .iter()
        .enumerate()
        .filter(|(_, def)| {
            def.cmd.starts_with(head) || (def.cmd == "/dinamic" && "/dynamic".starts_with(head))
        })
        .map(|(i, _)| i)
        .collect()
}

struct DraftPhoto {
    attachment: Attachment,
    range: Range<usize>,
}

impl DraftPhoto {
    fn remove_snapshot(&self) {
        if let Some(path) = &self.attachment.image_path {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub struct TuiState {
    standalone: bool,
    pub data_dir: PathBuf,
    pub workspace: PathBuf,
    pub provider: ProviderKind,
    pub model: String,
    pub endpoint: String,
    pub policy: AgentPolicy,
    pub exec_policy: ExecPolicy,
    pub allow_external: bool,
    pub dynamic_interaction_enabled: bool,
    pub limits: AgentLimits,
    pub active_skills: Vec<String>,
    pub saved_state: SavedState,
    state_path: PathBuf,
    state_restore_notice: Option<String>,
    pub session_idx: usize,
    pub transcript: Vec<TranscriptItem>,
    pub turn_start_idx: usize,
    pub input: String,
    pending_photos: Vec<DraftPhoto>,
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    pub history_draft: String,
    history_draft_photos: Vec<DraftPhoto>,
    pub autocomplete_idx: usize,
    pub slash_menu_dismissed: bool,
    pub active_menu: ActiveMenu,
    pub scroll_from_bottom: usize,
    pub context_metrics: Option<ContextMetrics>,
    pub pending_approval: Option<PendingApproval>,
    // Kept out of both the editable prompt and serializable session history.
    subscription_entry: Option<(String, bool)>,
    subscription_secret: Option<crate::kaic::Secret>,
    pub busy: bool,
    pending_swarm: Option<usize>,
    pub anim_tick: usize,
    pub run_started_at: Option<Instant>,
    pub should_quit: bool,
    pub status_line: String,
    pub last_seat: Option<AgentSeat>,
    pub last_telemetry: Option<RunTelemetry>,
    pub active_plan: Option<TaskPlan>,
    pub workflow_mode: WorkflowMode,
    pub routing_policy: RoutingPolicy,
    pub last_routing: Option<RoutingDecision>,
    pub theme: TuiTheme,
    pub density: DensityMode,
    pub device: ComputeDevice,
    pub effort: ReasoningEffort,
    pub active_compute_badge: Option<String>,
    pub quota_ledger: QuotaSavingsLedger,
    pub last_swarm_snapshot: Option<SwarmLiveSnapshot>,
    pub last_arena_report: Option<ArenaRunReport>,
    pub last_verification: Option<VerificationStatus>,
    pub auto_matched_skills: Vec<String>,
    pub execution_mode: ExecutionMode,
    pub live_effort_control: Option<LiveEffortControl>,
    pub pause_signal: Option<PauseSignal>,
    pub last_checkpoint_id: Option<String>,
    pub last_stop_reason: Option<PersistentStopReason>,
    pub swarm_role_efforts: std::collections::BTreeMap<String, String>,
    pub prefs: TuiPrefs,
}

impl TuiState {
    pub fn load(cfg: &TuiConfig) -> Self {
        Self::load_with_mode(cfg, false)
    }

    fn load_with_mode(cfg: &TuiConfig, standalone: bool) -> Self {
        let (mut saved_state, state_path, state_restore_notice) =
            storage::restore_state(&cfg.data_dir);
        let history_path = cfg.data_dir.join("tui-history.json");
        let history: Vec<String> = storage::load_json(&history_path).unwrap_or_default();
        let prefs_path = cfg.data_dir.join("tui-prefs.json");
        let mut prefs: TuiPrefs = storage::load_json(&prefs_path).unwrap_or_default();

        if let Some(t) = cfg.theme_override {
            prefs.theme = t;
        }
        if let Some(lm) = cfg.logo_override {
            prefs.logo_mode = lm;
        }
        if let Some(dev) = cfg.device_override {
            prefs.device = dev;
        } else if std::env::var_os("KAIC_DEVICE").is_some() {
            prefs.device = ComputeDevice::from_env();
        }
        if cfg.pure_models_only {
            prefs.pure_models_only = true;
        }
        if let Some(aw) = cfg.allow_web {
            prefs.allow_web_search = aw;
        } else if !prefs.web_search_explicit {
            prefs.allow_web_search = true;
        }
        seed_codex_models_cache(prefs.cached_codex_models.clone());
        seed_claude_models_cache(prefs.cached_claude_models.clone());
        seed_agy_models_cache(prefs.cached_agy_models.clone());
        let (mut init_provider, mut init_model, mut init_endpoint) = if !cfg.explicit_model_cli
            && let (Some(lp), Some(lm)) = (prefs.last_provider, prefs.last_model.as_ref())
        {
            let ep = if cfg.endpoint.trim().is_empty() {
                prefs.last_endpoint.clone().unwrap_or_default()
            } else {
                cfg.endpoint.clone()
            };
            (lp, lm.clone(), ep)
        } else {
            (cfg.provider, cfg.model.clone(), cfg.endpoint.clone())
        };
        if prefs.pure_models_only
            && init_provider.subscription_binary().is_some()
            && !cfg.explicit_model_cli
        {
            init_provider = ProviderKind::LocalLlama;
            init_model = "gemma26".into();
            init_endpoint.clear();
        }
        let mut effective_cfg = cfg.clone();
        effective_cfg.provider = init_provider;
        effective_cfg.model = init_model.clone();
        effective_cfg.endpoint = init_endpoint.clone();

        // Автоматически улучшаем старые названия («привет», «Новый разговор») и чистим пустые сессии.
        for chat in &mut saved_state.chats {
            if !chat.custom_title
                && is_trivial_greeting_or_generic(&chat.title)
                && let Some(better) = first_substantive_title(chat)
            {
                chat.title = better;
            }
        }
        let resume_prefix = cfg.resume_session.as_deref();
        saved_state.chats.retain(|c| {
            !is_empty_unnamed_chat(c)
                || resume_prefix.is_some_and(|p| c.id.to_string().starts_with(p))
        });

        let session_idx = if let Some(prefix) = &cfg.resume_session {
            if let Some(pos) = saved_state
                .chats
                .iter()
                .position(|c| c.id.to_string().starts_with(prefix))
            {
                pos
            } else {
                saved_state.chats.push(new_tui_chat(&effective_cfg));
                saved_state.chats.len() - 1
            }
        } else {
            saved_state.chats.push(new_tui_chat(&effective_cfg));
            saved_state.chats.len() - 1
        };

        let mut limits = AgentLimits::unlimited();
        limits.tx_journal_dir = Some(effective_cfg.data_dir.join("tx-journal"));
        limits.async_jobs_dir = Some(effective_cfg.data_dir.join("async-jobs"));
        limits.mcp_config_path = Some(effective_cfg.data_dir.join("mcp.json"));
        limits.cron_dir = Some(effective_cfg.data_dir.join("cron"));
        limits.connectors_config_path = Some(effective_cfg.data_dir.join("connectors.json"));
        limits.automations_dir = Some(effective_cfg.data_dir.join("automations"));
        limits.plugins_dir = Some(effective_cfg.data_dir.join("plugins"));
        limits.allow_web_search = prefs.allow_web_search;
        if prefs.allow_web_search {
            limits.allow_external_docs = true;
        }
        if let Some(s) = prefs.max_steps {
            limits.max_steps = s;
        }
        if let Some(w) = prefs.max_wall_secs {
            limits.max_wall_secs = w;
        }
        let init_dynamic = cfg.dynamic_interaction || prefs.dynamic_interaction.unwrap_or(false);
        limits.dynamic_interaction_enabled = init_dynamic;

        let init_policy = if !cfg.explicit_model_cli
            && prefs.explicit_mode_saved
            && let Some(p) = prefs.last_policy
        {
            p
        } else {
            cfg.policy
        };
        let init_exec_policy = if !cfg.explicit_model_cli
            && prefs.explicit_mode_saved
            && let Some(ep) = prefs.last_exec_policy
        {
            ep
        } else {
            cfg.exec_policy
        };

        let theme = prefs.theme;
        let density = prefs.density;
        let device = prefs.device;
        let effort = prefs.effort;
        let quota_ledger = QuotaSavingsLedger::load(&cfg.data_dir);
        let init_pinned_skills = prefs.pinned_skills.clone();
        let init_exec_mode = prefs.execution_mode;
        limits.execution_mode = init_exec_mode;
        if init_exec_mode.is_persistent() {
            limits.max_wall_secs = 0;
            limits.max_steps = 0;
            limits.max_total_tool_calls = 0;
        }

        let mut st = Self {
            standalone,
            data_dir: cfg.data_dir.clone(),
            workspace: cfg.workspace.clone(),
            provider: init_provider,
            model: init_model,
            endpoint: init_endpoint,
            policy: init_policy,
            exec_policy: init_exec_policy,
            allow_external: cfg.allow_external || prefs.allow_external.unwrap_or(false),
            dynamic_interaction_enabled: init_dynamic,
            limits,
            active_skills: init_pinned_skills,
            saved_state,
            state_path,
            state_restore_notice,
            session_idx,
            transcript: Vec::new(),
            turn_start_idx: 0,
            input: String::new(),
            pending_photos: Vec::new(),
            cursor: 0,
            history,
            history_pos: None,
            history_draft: String::new(),
            history_draft_photos: Vec::new(),
            autocomplete_idx: 0,
            slash_menu_dismissed: false,
            active_menu: ActiveMenu::None,
            scroll_from_bottom: 0,
            context_metrics: None,
            pending_approval: None,
            subscription_entry: None,
            subscription_secret: None,
            busy: false,
            pending_swarm: None,
            anim_tick: 0,
            run_started_at: None,
            should_quit: false,
            status_line: String::new(),
            last_seat: None,
            last_telemetry: None,
            active_plan: None,
            workflow_mode: WorkflowMode::Engineering,
            routing_policy: RoutingPolicy::Balanced,
            last_routing: None,
            theme,
            density,
            device,
            effort,
            active_compute_badge: None,
            quota_ledger,
            last_swarm_snapshot: None,
            last_arena_report: None,
            last_verification: None,
            auto_matched_skills: Vec::new(),
            execution_mode: init_exec_mode,
            live_effort_control: None,
            pause_signal: None,
            last_checkpoint_id: None,
            last_stop_reason: None,
            swarm_role_efforts: std::collections::BTreeMap::new(),
            prefs,
        };
        st.rebuild_transcript_from_active_chat();
        st
    }

    pub fn elapsed_run_secs(&self) -> f32 {
        self.run_started_at
            .map(|t| t.elapsed().as_secs_f32())
            .unwrap_or(0.0)
    }

    pub fn is_favorite(&self, provider: ProviderKind, model: &str) -> bool {
        self.prefs
            .favorites
            .iter()
            .any(|f| f.provider == provider && f.model == model)
    }

    pub fn toggle_favorite(&mut self, provider: ProviderKind, model: &str) -> bool {
        if let Some(pos) = self
            .prefs
            .favorites
            .iter()
            .position(|f| f.provider == provider && f.model == model)
        {
            self.prefs.favorites.remove(pos);
            self.persist_prefs();
            false
        } else {
            self.prefs.favorites.push(FavoriteModel {
                provider,
                model: model.to_string(),
            });
            self.persist_prefs();
            true
        }
    }

    pub fn is_slash_menu_open(&self) -> bool {
        self.active_menu == ActiveMenu::None
            && !self.slash_menu_dismissed
            && self.pending_photos.is_empty()
            && self.input.starts_with('/')
            && !self.input.contains('\n')
            && !self.input.contains(' ')
            && !matching_slash_commands(&self.input).is_empty()
    }

    pub fn open_model_picker(&mut self) {
        let (items, ollama_live_count) = self.build_model_options();
        let category = match (self.model.is_empty(), self.provider) {
            (true, ProviderKind::OllamaLocal) => ModelCategory::Local,
            (
                true,
                ProviderKind::OpenAiCompat | ProviderKind::AnthropicApi | ProviderKind::GeminiApi,
            ) => ModelCategory::Api,
            _ => ModelCategory::All,
        };
        let indices = filtered_model_indices(&items, category, "", &self.prefs.favorites);
        let current_idx = indices
            .iter()
            .position(|&idx| items[idx].provider == self.provider && items[idx].model == self.model)
            .unwrap_or(0);
        self.active_menu = ActiveMenu::ModelPicker {
            category,
            filter: String::new(),
            cursor: current_idx,
            items,
            ollama_live_count,
        };
    }

    fn open_provider_picker(&mut self) {
        let active_cloud = crate::agent::preset_for_endpoint(&self.endpoint)
            .filter(|preset| preset.provider_kind == self.provider);
        let mut items: Vec<ProviderOption> = Vec::new();
        // 1. Локальные движки (0% сторонних оболочек, 100% локально)
        for (kind, label) in [
            (ProviderKind::LocalLlama, "llama.cpp"),
            (ProviderKind::OllamaLocal, "Ollama"),
        ] {
            items.push(ProviderOption {
                id: kind.short_label(),
                label,
                status: tr("Local", "Локально"),
                active: kind == self.provider,
            });
        }
        // 2. Все 14 прямых облачных API (0% стороннего harness)
        items.extend(crate::agent::CLOUD_PROVIDERS.iter().map(|preset| {
            let has_key = crate::agent::resolve_api_key_for_endpoint(
                preset.provider_kind,
                preset.base_url,
                Some(&self.data_dir),
            )
            .is_some();
            let status = if has_key {
                tr("Direct API · key configured", "Direct API · ключ задан")
            } else if preset.id == "openrouter" {
                tr(
                    "Direct API · /auth openrouter",
                    "Direct API · /auth openrouter",
                )
            } else {
                tr("Direct API · key required", "Direct API · нужен ключ")
            };
            ProviderOption {
                id: preset.id,
                label: preset.label,
                status,
                active: active_cloud.is_some_and(|active| active.id == preset.id),
            }
        }));
        // 2b. Google Cloud Vertex AI (официальный OAuth ADC — 0% стороннего CLI harness)
        let vertex_ep = crate::agent::resolve_vertex_endpoint(Some(&self.data_dir));
        let gcloud_ok = find_in_path("gcloud").is_some();
        items.push(ProviderOption {
            id: "vertex",
            label: "Google Vertex AI",
            status: if vertex_ep.is_some() && gcloud_ok {
                tr("Direct OAuth · ADC ready", "Direct OAuth · ADC готов")
            } else {
                tr("Direct OAuth · /auth vertex", "Direct OAuth · /auth vertex")
            },
            active: self.provider == ProviderKind::OpenAiCompat
                && crate::agent::is_vertex_ai_endpoint(&self.endpoint),
        });
        // 3. Подписочные CLI-транспорты (скрываются при `/pure on`)
        if !self.prefs.pure_models_only {
            let auth_cache = crate::agent::cached_subscription_auth_statuses();
            for (kind, label) in [
                (ProviderKind::CodexCli, "Codex CLI"),
                (ProviderKind::ClaudeCli, "Claude Code"),
                (ProviderKind::AgyCli, "Antigravity CLI"),
            ] {
                let cached = auth_cache.iter().find(|s| s.provider == kind);
                items.push(ProviderOption {
                    id: if self.standalone && kind == ProviderKind::ClaudeCli {
                        "claude_cli"
                    } else {
                        kind.short_label()
                    },
                    label,
                    status: match kind.subscription_binary() {
                        Some(binary) if find_in_path(binary).is_none() => {
                            tr("CLI missing", "CLI не найден")
                        }
                        Some(_) => match cached.and_then(|c| c.authenticated) {
                            Some(true) => {
                                tr("Subscription · signed in", "Подписка · вход выполнен")
                            }
                            Some(false) => {
                                tr("Subscription · login needed", "Подписка · нужен вход")
                            }
                            None => tr("Subscription · CLI", "Подписка · CLI"),
                        },
                        None => tr("Local", "Локально"),
                    },
                    active: kind == self.provider,
                });
            }
        }
        let cursor = items
            .iter()
            .position(|item| item.active)
            .unwrap_or_default();
        self.active_menu = ActiveMenu::ProviderPicker {
            filter: String::new(),
            cursor,
            items,
        };
    }

    pub fn open_theme_picker(&mut self) {
        let cursor = TuiTheme::ALL
            .iter()
            .position(|&t| t == self.theme)
            .unwrap_or(0);
        self.active_menu = ActiveMenu::ThemePicker {
            cursor,
            original_theme: self.theme,
        };
    }

    pub fn open_config_menu(&mut self) {
        self.active_menu = ActiveMenu::ConfigMenu { cursor: 0 };
    }

    pub fn open_session_picker(&mut self) {
        self.open_session_picker_with_filter(String::new());
    }

    pub fn open_skill_picker(&mut self) {
        let items = discover_all_skills(&self.workspace);
        self.active_menu = ActiveMenu::SkillPicker {
            category: SkillCategory::All,
            filter: String::new(),
            cursor: 0,
            items,
        };
    }

    pub fn toggle_skill(&mut self, id: &str) -> Result<bool> {
        let content = read_skill_content(&self.workspace, id)?;
        if let Some(pos) = self.active_skills.iter().position(|s| s == id) {
            self.active_skills.remove(pos);
            self.prefs.pinned_skills.retain(|s| s != id);
            self.rebuild_session_skills_string();
            self.persist();
            Ok(false)
        } else {
            let _ = content;
            self.active_skills.push(id.to_string());
            if !self.prefs.pinned_skills.iter().any(|s| s == id) {
                self.prefs.pinned_skills.push(id.to_string());
            }
            self.rebuild_session_skills_string();
            self.persist();
            Ok(true)
        }
    }

    fn rebuild_session_skills_string(&mut self) {
        let (bundle, _) = build_compact_skill_bundle(&self.workspace, &self.active_skills, 12_000);
        self.saved_state.chats[self.session_idx].options.skills = bundle;
    }

    fn infer_provider_and_endpoint_for_model(
        &self,
        model: &str,
    ) -> (ProviderKind, Option<&'static str>) {
        let m = model.trim().to_ascii_lowercase();
        let has_key = |id: &str| {
            crate::agent::find_cloud_provider(id)
                .and_then(|p| crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)))
                .is_some()
        };
        if m.contains('/') && has_key("openrouter") {
            return (
                ProviderKind::OpenAiCompat,
                Some("https://openrouter.ai/api/v1"),
            );
        }
        if m.starts_with("claude-") || m == "claude" {
            if has_key("anthropic") || self.standalone || self.prefs.pure_models_only {
                (
                    ProviderKind::AnthropicApi,
                    Some("https://api.anthropic.com"),
                )
            } else {
                (ProviderKind::ClaudeCli, None)
            }
        } else if m.starts_with("gpt-")
            || m.starts_with("codex")
            || m.starts_with("o3")
            || m.starts_with("o4")
        {
            if has_key("openai") || self.standalone || self.prefs.pure_models_only {
                (
                    ProviderKind::OpenAiCompat,
                    Some("https://api.openai.com/v1"),
                )
            } else {
                (ProviderKind::CodexCli, None)
            }
        } else if m.starts_with("gemini-") {
            if has_key("gemini") || self.prefs.pure_models_only {
                (
                    ProviderKind::OpenAiCompat,
                    Some("https://generativelanguage.googleapis.com/v1beta/openai"),
                )
            } else {
                (ProviderKind::AgyCli, None)
            }
        } else {
            (self.provider, None)
        }
    }

    #[allow(dead_code)]
    fn infer_provider_for_model(&self, model: &str) -> ProviderKind {
        self.infer_provider_and_endpoint_for_model(model).0
    }

    fn build_arena_specs_from_arg(
        &self,
        raw: &str,
    ) -> Result<(String, Vec<ArenaCandidateSpec>, Option<String>)> {
        let (models_raw, task_part) = if let Some((left, right)) = raw.split_once("::") {
            (Some(left.trim()), right.trim())
        } else {
            (None, raw.trim())
        };
        if task_part.is_empty() {
            bail!("Укажите текст задачи для `/arena`");
        }
        let mut specs = Vec::new();
        if let Some(m_list) = models_raw {
            for (idx, item) in m_list
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .enumerate()
            {
                let (prov, preset_ep) = self.infer_provider_and_endpoint_for_model(item);
                let is_local = matches!(prov, ProviderKind::LocalLlama | ProviderKind::OllamaLocal);
                specs.push(ArenaCandidateSpec {
                    id: format!("cand-{}", idx + 1),
                    label: item.to_string(),
                    provider: prov,
                    model: item.to_string(),
                    endpoint: if let Some(ep) = preset_ep {
                        ep.to_string()
                    } else if prov == self.provider {
                        self.endpoint.clone()
                    } else {
                        String::new()
                    },
                    model_size_b: if is_local { 3.0 } else { 70.0 },
                    estimated_cost_per_1k_usd: if is_local { 0.0 } else { 0.006 },
                });
            }
        }
        if specs.is_empty() {
            if self.model.trim().is_empty() {
                bail!(
                    "Сначала выберите модель через Ctrl+P или укажите модели: `/arena m1,m2 :: задача`"
                );
            }
            let is_local = matches!(
                self.provider,
                ProviderKind::LocalLlama | ProviderKind::OllamaLocal
            );
            specs.push(ArenaCandidateSpec {
                id: "cand-1".into(),
                label: format!("{} (direct)", self.model),
                provider: self.provider,
                model: self.model.clone(),
                endpoint: self.endpoint.clone(),
                model_size_b: if is_local { 3.0 } else { 70.0 },
                estimated_cost_per_1k_usd: if is_local { 0.0 } else { 0.006 },
            });
            specs.push(ArenaCandidateSpec {
                id: "cand-2".into(),
                label: format!("{} (verify-strict)", self.model),
                provider: self.provider,
                model: self.model.clone(),
                endpoint: self.endpoint.clone(),
                model_size_b: if is_local { 3.0 } else { 70.0 },
                estimated_cost_per_1k_usd: if is_local { 0.0 } else { 0.006 },
            });
        }
        Ok((task_part.to_string(), specs, None))
    }

    pub fn finish_arena(&mut self, report: Result<ArenaRunReport>) {
        self.busy = false;
        self.run_started_at = None;
        self.pending_approval = None;
        match report {
            Ok(rep) => {
                let winner_summary = rep
                    .winner_label
                    .as_deref()
                    .map(|w| format!("Арена завершена · победитель: {w}"))
                    .unwrap_or_else(|| "Арена завершена (победитель не определён)".into());
                self.status_line = winner_summary.clone();
                if let Some(wid) = &rep.winner_id
                    && let Some(w) = rep.candidates.iter().find(|c| &c.candidate_id == wid)
                {
                    self.last_verification = Some(w.verification.status);
                }
                self.last_arena_report = Some(rep.clone());
                self.transcript.push(TranscriptItem::Arena(rep));
                self.push_notice(winner_summary, false);
            }
            Err(e) => {
                let msg = format!("Ошибка Арены: {e:#}");
                self.push_notice(&msg, true);
                self.status_line = "Ошибка Арены".into();
            }
        }
        self.persist();
    }

    pub fn open_session_picker_with_filter(&mut self, filter: String) {
        let indices = filtered_session_indices(&self.saved_state.chats, self.session_idx, &filter);
        let cursor = indices
            .iter()
            .position(|&idx| idx == self.session_idx)
            .unwrap_or(0);
        self.active_menu = ActiveMenu::SessionPicker {
            filter,
            cursor,
            rename_buf: None,
            confirm_delete: None,
        };
    }

    fn switch_to_session(&mut self, pos: usize, actions: &mut Vec<TuiAction>) {
        if pos >= self.saved_state.chats.len() {
            return;
        }
        if pos != self.session_idx {
            self.clear_draft_photos();
        }
        let prev_provider = self.provider;
        let prev_model = self.model.clone();
        self.session_idx = pos;
        let chat_opts = self.saved_state.chats[pos].options.clone();
        if !chat_opts.provider_model.trim().is_empty() {
            self.provider = chat_opts.provider;
            self.model = chat_opts.provider_model;
            self.endpoint = chat_opts.provider_endpoint;
        }
        if prev_provider != self.provider || prev_model != self.model {
            actions.push(TuiAction::ResetServer);
        }
        self.rebuild_transcript_from_active_chat();
        let title = normalize_session_title(self.active_chat());
        let id_short = short_uuid(self.active_chat().id);
        self.persist();
        actions.push(TuiAction::ClearScreen);
        self.push_notice(
            format!("Возобновлена сессия «{title}» (#{id_short})"),
            false,
        );
    }

    fn create_new_session(&mut self, custom_name: Option<&str>, actions: &mut Vec<TuiAction>) {
        self.clear_draft_photos();
        let cfg = self.current_as_config();
        let mut chat = new_tui_chat(&cfg);
        if let Some(name) = custom_name.map(str::trim).filter(|s| !s.is_empty()) {
            chat.title = name.to_string();
            chat.custom_title = true;
        }
        self.saved_state.chats.push(chat);
        self.session_idx = self.saved_state.chats.len() - 1;
        self.transcript.clear();
        self.turn_start_idx = 0;
        self.context_metrics = None;
        self.persist();
        actions.push(TuiAction::ClearScreen);
        let title = normalize_session_title(self.active_chat());
        let id_short = short_uuid(self.active_chat().id);
        self.push_notice(
            format!("Создана новая сессия «{title}» (#{id_short})"),
            false,
        );
    }

    fn fork_session_at(
        &mut self,
        src_idx: usize,
        custom_name: Option<&str>,
        actions: &mut Vec<TuiAction>,
    ) {
        if src_idx >= self.saved_state.chats.len() {
            return;
        }
        self.clear_draft_photos();
        let mut cloned = self.saved_state.chats[src_idx].clone();
        let base_title = normalize_session_title(&cloned);
        cloned.id = Uuid::new_v4();
        cloned.created_at = storage::epoch_now();
        cloned.updated_at = storage::epoch_now();
        if let Some(name) = custom_name.map(str::trim).filter(|s| !s.is_empty()) {
            cloned.title = name.to_string();
            cloned.custom_title = true;
        } else {
            cloned.title = format!("{base_title} (ветка)");
            cloned.custom_title = true;
        }
        self.saved_state.chats.push(cloned);
        let new_idx = self.saved_state.chats.len() - 1;
        self.session_idx = new_idx;
        self.rebuild_transcript_from_active_chat();
        self.persist();
        actions.push(TuiAction::ClearScreen);
        let title = normalize_session_title(self.active_chat());
        let id_short = short_uuid(self.active_chat().id);
        self.push_notice(
            format!("Создана ветка сессии «{title}» (#{id_short})"),
            false,
        );
    }

    fn delete_session_at(&mut self, target_idx: usize, actions: &mut Vec<TuiAction>) -> String {
        let removed_title = normalize_session_title(&self.saved_state.chats[target_idx]);
        let was_active = target_idx == self.session_idx;
        if was_active {
            self.clear_draft_photos();
        }
        self.saved_state.chats.remove(target_idx);
        if self.saved_state.chats.is_empty() {
            let cfg = self.current_as_config();
            self.saved_state.chats.push(new_tui_chat(&cfg));
            self.session_idx = 0;
            self.transcript.clear();
            self.turn_start_idx = 0;
            actions.push(TuiAction::ClearScreen);
        } else if was_active {
            // Переключаемся на самую свежую оставшуюся сессию
            let newest = self
                .saved_state
                .chats
                .iter()
                .enumerate()
                .max_by_key(|(_, c)| c.updated_at.or(c.created_at).unwrap_or(0))
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.session_idx = newest;
            self.rebuild_transcript_from_active_chat();
            actions.push(TuiAction::ClearScreen);
        } else if target_idx < self.session_idx {
            self.session_idx -= 1;
        }
        self.persist();
        removed_title
    }

    pub fn active_model_display(&self) -> String {
        let trimmed = self.model.trim();
        if trimmed.is_empty() {
            return tr("No model selected", "Модель не выбрана").into();
        }
        if matches!(
            self.provider,
            ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli
        ) {
            if let Some((_, title, _)) = cli_models_for_provider(self.provider)
                .into_iter()
                .find(|(id, _, _)| id.eq_ignore_ascii_case(trimmed))
            {
                return title;
            }
        } else if self.provider == ProviderKind::LocalLlama {
            if trimmed.eq_ignore_ascii_case("gemma26") {
                return "Gemma 4 · 26B A4B".into();
            }
            if trimmed.eq_ignore_ascii_case("glm30") {
                return "GLM 4.7 Flash · 30B".into();
            }
            let (gguf_models, _) = catalog::discover_with_workspace(
                Path::new(catalog::MODEL_ROOT),
                Some(&self.data_dir),
                Some(&self.workspace),
            );
            if let Some(m) = gguf_models.iter().find(|m| {
                m.loadable()
                    && (m.alias().eq_ignore_ascii_case(trimmed)
                        || m.filename.eq_ignore_ascii_case(trimmed)
                        || m.repo.eq_ignore_ascii_case(trimmed)
                        || m.path.to_str() == Some(trimmed))
            }) {
                return m.display_name();
            }
            let clean = trimmed
                .trim_end_matches(".gguf")
                .trim_end_matches(".safetensors");
            return clean.to_string();
        }
        trimmed.to_string()
    }

    pub fn connected_engines_summary(&self) -> String {
        let mut engines = if self.standalone {
            vec!["GGUF", "Ollama", "API"]
        } else {
            vec!["GGUF"]
        };
        if find_in_path("codex").is_some() {
            engines.push("Codex");
        }
        if find_in_path("claude").is_some() {
            engines.push("Claude");
        }
        if find_in_path("agy").is_some() {
            engines.push("Agy");
        }
        engines.join(" · ")
    }

    fn build_model_options(&self) -> (Vec<ModelOption>, usize) {
        let mut items: Vec<ModelOption> = Vec::new();
        let openai_key_set = std::env::var_os("OPENAI_API_KEY")
            .or_else(|| std::env::var_os("KAIC_OPENAI_API_KEY"))
            .is_some_and(|v| !v.is_empty());
        let anthropic_key_set = std::env::var_os("ANTHROPIC_API_KEY")
            .or_else(|| std::env::var_os("KAIC_ANTHROPIC_API_KEY"))
            .is_some_and(|v| !v.is_empty());

        // 1. Локальные проверенные GGUF из каталога моделей, папки LLMs/ и HF-загрузок (без запуска llama-server и без касания GPU)
        let (gguf_models, _) = catalog::discover_with_workspace(
            Path::new(catalog::MODEL_ROOT),
            Some(&self.data_dir),
            Some(&self.workspace),
        );
        let mut any_gguf = false;
        for m in gguf_models
            .iter()
            .filter(|m| m.loadable() && m.kind() == catalog::ModelKind::Text)
        {
            any_gguf = true;
            let size_label = (m.size > 0).then(|| format_human_bytes(m.size));
            items.push(ModelOption {
                provider: ProviderKind::LocalLlama,
                model: m.alias().to_string(),
                title: m.display_name(),
                endpoint: None,
                locality_local: true,
                show_in_all: true,
                badge_ru: tr("Local · GGUF", "Локально · GGUF").into(),
                detail_ru: format!("{} · на этом ПК", m.filename),
                size_label,
            });
        }
        if !any_gguf {
            items.push(ModelOption {
                provider: ProviderKind::LocalLlama,
                model: "gemma26".into(),
                title: "Gemma 4 · 26B A4B (local)".into(),
                endpoint: None,
                locality_local: true,
                show_in_all: true,
                badge_ru: tr("Local · GGUF", "Локально · GGUF").into(),
                detail_ru: "локальный каталог GGUF · на этом ПК".into(),
                size_label: None,
            });
        }

        // 2. Живое обнаружение установленных моделей локального Ollama (/api/tags строго на loopback, таймаут 250 мс, 0 GPU)
        let ollama_ep =
            if self.provider == ProviderKind::OllamaLocal && !self.endpoint.trim().is_empty() {
                self.endpoint.trim()
            } else {
                "http://127.0.0.1:11434"
            };
        let live_ollama = fetch_ollama_models_fast(ollama_ep);
        let ollama_live_count = live_ollama.len();
        for (name, bytes) in live_ollama {
            items.push(ModelOption {
                provider: ProviderKind::OllamaLocal,
                title: name.clone(),
                model: name,
                endpoint: Some(ollama_ep.to_string()),
                locality_local: true,
                show_in_all: true,
                badge_ru: tr("Local · Ollama", "Локально · Ollama").into(),
                detail_ru: "установлена в Ollama · 127.0.0.1".into(),
                size_label: bytes.map(format_human_bytes),
            });
        }

        // 3. Автоматически подключённые подписочные CLI (скрываются при `/pure on`)
        if !self.prefs.pure_models_only {
            for (prov, badge, missing_msg) in [
                (
                    ProviderKind::CodexCli,
                    "Codex · Подписка (CLI)",
                    "CLI codex не найден в PATH",
                ),
                (
                    ProviderKind::ClaudeCli,
                    "Claude · Подписка (CLI)",
                    "CLI claude не найден в PATH",
                ),
                (
                    ProviderKind::AgyCli,
                    "Antigravity · Подписка (CLI)",
                    "CLI agy не найден в PATH",
                ),
            ] {
                let ready = prov.subscription_binary().and_then(find_in_path).is_some();
                let loading = ready && models_loading(prov);
                for (model_id, title, desc) in cli_models_for_provider(prov) {
                    let is_auto = model_id.ends_with("-auto");
                    let show_in_all = ready && !is_auto && !is_legacy_model_desc(&desc);
                    let detail_ru = if !ready {
                        missing_msg.into()
                    } else if is_auto && loading {
                        "обновление каталога из CLI…".into()
                    } else if desc.is_empty() {
                        "подписка подключена".into()
                    } else {
                        format!("{desc} · подписка")
                    };
                    items.push(ModelOption {
                        provider: prov,
                        model: model_id,
                        title,
                        endpoint: None,
                        locality_local: false,
                        show_in_all,
                        badge_ru: badge.into(),
                        detail_ru,
                        size_label: None,
                    });
                }
            }
        }
        // 4. Облачные API-провайдеры в стиле Hermes Agent (OpenRouter, DeepSeek, Gemini, Groq, xAI, Mistral, Anthropic, OpenAI…)
        for cm in crate::agent::cached_cloud_models() {
            let mut detail_parts = Vec::new();
            if cm.is_free {
                detail_parts.push("free".to_string());
            }
            if let Some(ctx) = cm.context_length
                && ctx >= 1024
            {
                detail_parts.push(format!("{}K контекст", ctx / 1024));
            }
            detail_parts.push(tr("model API", "облачный API").to_string());
            items.push(ModelOption {
                provider: cm.provider_kind,
                model: cm.model_id,
                title: cm.display_name,
                endpoint: Some(cm.endpoint),
                locality_local: false,
                show_in_all: true,
                badge_ru: format!("API · {}", cm.provider_label),
                detail_ru: detail_parts.join(" · "),
                size_label: None,
            });
        }

        // 4b. Дополнительные модели из legacy GET /v1/models (если ещё не в списке)
        let _ = (openai_key_set, anthropic_key_set);
        for (prov, id, title) in cached_api_models() {
            if items.iter().any(|o| o.provider == prov && o.model == id) {
                continue;
            }
            let badge = match prov {
                ProviderKind::AnthropicApi => "API · Anthropic",
                ProviderKind::GeminiApi => "API · Gemini",
                _ => "API · OpenAI",
            };
            items.push(ModelOption {
                provider: prov,
                model: id,
                title,
                endpoint: None,
                locality_local: false,
                show_in_all: true,
                badge_ru: badge.into(),
                detail_ru: tr("from /v1/models", "получена из /v1/models · готова").into(),
                size_label: None,
            });
        }

        // 4c. Курируемые стартовые записи прямых чистых API-моделей (всегда видны во вкладке `API`)
        for (preset_id, model_id, title) in [
            ("gemini", "gemini-2.5-pro", "Gemini 2.5 Pro"),
            ("gemini", "gemini-2.5-flash", "Gemini 2.5 Flash"),
            ("anthropic", "claude-sonnet-4-6", "Claude Sonnet 4.6"),
            ("anthropic", "claude-opus-4-6", "Claude Opus 4.6"),
            ("openai", "gpt-4.1", "GPT-4.1"),
            ("openai", "o3", "OpenAI o3"),
            ("openrouter", "openrouter/auto", "OpenRouter Auto"),
        ] {
            let Some(preset) = crate::agent::find_cloud_provider(preset_id) else {
                continue;
            };
            if items.iter().any(|o| {
                o.provider == preset.provider_kind
                    && o.model == model_id
                    && o.endpoint.as_deref() == Some(preset.base_url)
            }) {
                continue;
            }
            let has_key =
                crate::agent::resolve_preset_api_key(preset, Some(&self.data_dir)).is_some();
            let detail_ru = if has_key {
                tr("Direct API · ready", "Direct API · готов").into()
            } else if preset.id == "openrouter" {
                tr(
                    "Direct API · /auth openrouter",
                    "Direct API · /auth openrouter",
                )
                .into()
            } else {
                format!("Direct API · /key {} <ключ>", preset.id)
            };
            items.push(ModelOption {
                provider: preset.provider_kind,
                model: model_id.into(),
                title: title.into(),
                endpoint: Some(preset.base_url.into()),
                locality_local: false,
                show_in_all: has_key,
                badge_ru: format!("Direct API · {}", preset.label),
                detail_ru,
                size_label: None,
            });
        }

        // 5. Сохранённые пользователем кастомные модели
        for cm in &self.prefs.custom_models {
            if self.prefs.pure_models_only && cm.provider.subscription_binary().is_some() {
                continue;
            }
            if !items
                .iter()
                .any(|o| o.provider == cm.provider && o.model == cm.model)
            {
                let local = matches!(
                    cm.provider,
                    ProviderKind::LocalLlama | ProviderKind::OllamaLocal
                );
                items.push(ModelOption {
                    provider: cm.provider,
                    model: cm.model.clone(),
                    title: cm.model.clone(),
                    endpoint: None,
                    locality_local: local,
                    show_in_all: true,
                    badge_ru: format!("Своя · {}", cm.provider.short_label()),
                    detail_ru: tr("added by the user", "добавлена пользователем").into(),
                    size_label: None,
                });
            }
        }

        // Гарантируем присутствие активной пары (provider, model)
        if !self.model.is_empty()
            && !(self.prefs.pure_models_only && self.provider.subscription_binary().is_some())
            && !items
                .iter()
                .any(|o| o.provider == self.provider && o.model == self.model)
        {
            let local_now = matches!(
                self.provider,
                ProviderKind::LocalLlama | ProviderKind::OllamaLocal
            );
            items.insert(
                0,
                ModelOption {
                    provider: self.provider,
                    model: self.model.clone(),
                    title: self.active_model_display(),
                    endpoint: (!self.endpoint.is_empty()).then(|| self.endpoint.clone()),
                    locality_local: local_now,
                    show_in_all: true,
                    badge_ru: self.provider.label_ru().to_string(),
                    detail_ru: tr("current session model", "текущая конфигурация сессии").into(),
                    size_label: None,
                },
            );
        }

        (items, ollama_live_count)
    }

    pub fn active_chat(&self) -> &Chat {
        &self.saved_state.chats[self.session_idx]
    }

    pub fn active_chat_mut(&mut self) -> &mut Chat {
        &mut self.saved_state.chats[self.session_idx]
    }

    fn apply_effective_context_limit(&mut self, limit: usize) {
        if limit < 512 {
            return;
        }
        self.limits.max_context_tokens = limit;
        if let Some(chat) = self.saved_state.chats.get_mut(self.session_idx) {
            chat.options.context = limit.min(u32::MAX as usize) as u32;
        }
    }

    fn sync_local_context_from_profile(&mut self) {
        if self.provider != ProviderKind::LocalLlama || self.model.trim().is_empty() {
            return;
        }
        let (models, _) = catalog::discover_with_workspace(
            Path::new(catalog::MODEL_ROOT),
            Some(&self.data_dir),
            Some(&self.workspace),
        );
        if let Some(model) = models.iter().find(|m| {
            m.loadable()
                && m.kind() == catalog::ModelKind::Text
                && (m.alias() == self.model
                    || m.repo == self.model
                    || m.path.to_str() == Some(self.model.as_str())
                    || m.filename == self.model)
        }) && let Ok(profile) = catalog::live_profile(&model.repo)
        {
            self.apply_effective_context_limit(profile.context as usize);
        }
    }

    fn rebuild_transcript_from_active_chat(&mut self) {
        self.transcript.clear();
        self.turn_start_idx = 0;
        let chat = self.saved_state.chats[self.session_idx].clone();
        if !chat.options.workspace_path.is_empty()
            && Path::new(&chat.options.workspace_path).is_dir()
        {
            let workspace = PathBuf::from(&chat.options.workspace_path);
            if self.workspace != workspace {
                self.limits.expected_files.clear();
                self.workspace = workspace;
            }
        }
        if chat.options.context >= 512 {
            self.limits.max_context_tokens = chat.options.context as usize;
        }
        if self.provider == ProviderKind::LocalLlama
            && self.limits.max_context_tokens == AgentLimits::unlimited().max_context_tokens
        {
            self.sync_local_context_from_profile();
        }
        for msg in &chat.messages {
            match msg.role.as_str() {
                "user" => self.transcript.push(TranscriptItem::User {
                    text: user_transcript_text(&msg.content, msg.media.len()),
                }),
                "assistant" => {
                    for ev in &msg.agent_events {
                        if let AgentEvent::ToolResult {
                            id,
                            name,
                            ok,
                            summary,
                            output_preview,
                            diff_preview,
                            ..
                        } = ev
                        {
                            self.transcript.push(TranscriptItem::Tool(ToolEntry {
                                id: id.clone(),
                                name: name.clone(),
                                ok: Some(*ok),
                                summary: summary.clone(),
                                output_preview: output_preview.clone(),
                                diff_preview: diff_preview.clone(),
                                expanded: false,
                            }));
                        }
                    }
                    self.transcript
                        .extend(msg.subtasks.iter().cloned().map(TranscriptItem::Subtask));
                    if !msg.content.is_empty() {
                        self.transcript.push(TranscriptItem::Assistant {
                            text: msg.content.clone(),
                            streaming: false,
                            metrics: match (msg.tokens, msg.tps, msg.duration_secs) {
                                (Some(t), Some(tps), Some(d)) => Some((t, tps, d)),
                                _ => None,
                            },
                        });
                    }
                }
                _ => {}
            }
        }
    }

    pub fn persist_prefs(&mut self) {
        self.prefs.theme = self.theme;
        self.prefs.density = self.density;
        self.prefs.device = self.device;
        self.prefs.last_provider = Some(self.provider);
        self.prefs.last_model = Some(self.model.clone());
        self.prefs.last_endpoint =
            (!self.endpoint.trim().is_empty()).then(|| self.endpoint.clone());
        self.prefs.last_policy = Some(self.policy);
        self.prefs.last_exec_policy = Some(self.exec_policy);
        self.prefs.max_steps = Some(self.limits.max_steps);
        self.prefs.max_wall_secs = Some(self.limits.max_wall_secs);
        let prefs_path = self.data_dir.join("tui-prefs.json");
        let _ = storage::save_json(&prefs_path, &self.prefs);
    }

    pub fn persist(&mut self) {
        {
            let chat = &mut self.saved_state.chats[self.session_idx];
            chat.model = self.model.clone();
            let opts = &mut chat.options;
            opts.agent_enabled = true;
            opts.workspace_path = self.workspace.display().to_string();
            opts.provider = self.provider;
            opts.provider_endpoint = self.endpoint.clone();
            opts.provider_model = self.model.clone();
            opts.agent_policy = self.policy;
            opts.exec_policy = self.exec_policy;
            opts.external_provider_consent = self.allow_external;
            opts.dynamic_interaction_enabled = self.dynamic_interaction_enabled;
            opts.context = self.limits.max_context_tokens.min(u32::MAX as usize) as u32;
        }
        // Не захламляем state.json пустыми безымянными сессиями («Новый разговор · 0 сообщ.»).
        let mut to_save = self.saved_state.clone();
        to_save.chats.retain(|c| !is_empty_unnamed_chat(c));
        if let Err(error) = storage::save_json(&self.state_path, &to_save) {
            self.push_notice(format!("Не удалось сохранить разговоры: {error:#}"), true);
        }
        if self.history.len() > 500 {
            let drop_n = self.history.len() - 500;
            self.history.drain(..drop_n);
        }
        let hist_path = self.data_dir.join("tui-history.json");
        let _ = storage::save_json(&hist_path, &self.history);
        self.persist_prefs();
    }

    pub fn push_notice(&mut self, text: impl Into<String>, is_error: bool) {
        self.transcript.push(TranscriptItem::Notice {
            text: text.into(),
            is_error,
        });
        self.scroll_from_bottom = 0;
    }

    pub fn apply_stream_event(&mut self, ev: AgentStreamEvent) {
        match ev {
            AgentStreamEvent::Status(s) => self.status_line = s,
            AgentStreamEvent::TextDelta(delta) => {
                if let Some(TranscriptItem::Assistant {
                    text,
                    streaming: true,
                    ..
                }) = self.transcript.last_mut()
                {
                    text.push_str(&delta);
                } else {
                    self.transcript.push(TranscriptItem::Assistant {
                        text: delta,
                        streaming: true,
                        metrics: None,
                    });
                }
                self.scroll_from_bottom = 0;
            }
            AgentStreamEvent::ContextUsage(m) => {
                self.context_metrics = Some(m);
            }
            AgentStreamEvent::ApprovalNeeded(req) => {
                self.pending_approval = Some(req);
                self.status_line = "Ожидается подтверждение действия".into();
            }
            AgentStreamEvent::Subtask(st) => {
                if let Some(TranscriptItem::Subtask(existing)) = self
                    .transcript
                    .iter_mut()
                    .rev()
                    .find(|i| matches!(i, TranscriptItem::Subtask(x) if x.id == st.id))
                {
                    *existing = st;
                } else {
                    self.transcript.push(TranscriptItem::Subtask(st));
                }
                self.scroll_from_bottom = 0;
            }
            AgentStreamEvent::SwarmUpdate(snap) => {
                if snap.verification.is_some() {
                    self.last_verification = snap.verification;
                }
                self.last_swarm_snapshot = Some(snap);
            }
            AgentStreamEvent::SeatUpdate(seat) => {
                if self.dynamic_interaction_enabled {
                    self.last_seat = Some(seat);
                }
            }
            AgentStreamEvent::Metrics {
                tokens,
                tps,
                seconds,
            } => {
                if let Some(TranscriptItem::Assistant { metrics, .. }) = self
                    .transcript
                    .iter_mut()
                    .rev()
                    .find(|i| matches!(i, TranscriptItem::Assistant { .. }))
                {
                    *metrics = Some((tokens, tps, seconds));
                }
            }
            AgentStreamEvent::Event(ae) => self.apply_agent_event(ae),
        }
    }

    fn apply_agent_event(&mut self, ae: AgentEvent) {
        if let Some(msg) = self.saved_state.chats[self.session_idx].messages.last_mut()
            && msg.role == "assistant"
        {
            if let AgentEvent::ToolResult {
                ref changed_files, ..
            } = ae
            {
                for f in changed_files {
                    if !msg.changed_files.iter().any(|x| x == f) {
                        msg.changed_files.push(f.clone());
                    }
                }
            }
            msg.agent_events.push(ae.clone());
        }

        match ae {
            AgentEvent::Step { summary, .. } => {
                self.status_line = summary;
            }
            AgentEvent::ToolCall {
                id,
                name,
                args_summary,
                ..
            } => {
                self.status_line = format!("Вызов {name}…");
                self.transcript.push(TranscriptItem::Tool(ToolEntry {
                    id,
                    name,
                    ok: None,
                    summary: args_summary,
                    output_preview: String::new(),
                    diff_preview: None,
                    expanded: false,
                }));
                self.scroll_from_bottom = 0;
            }
            AgentEvent::ToolResult {
                id,
                name,
                ok,
                summary,
                output_preview,
                diff_preview,
                ..
            } => {
                let auto_expand = !ok || diff_preview.is_some();
                if let Some(TranscriptItem::Tool(entry)) = self
                    .transcript
                    .iter_mut()
                    .rev()
                    .find(|i| matches!(i, TranscriptItem::Tool(t) if t.id == id))
                {
                    entry.ok = Some(ok);
                    entry.summary = summary;
                    entry.output_preview = output_preview;
                    entry.diff_preview = diff_preview;
                    entry.expanded = auto_expand;
                } else {
                    self.transcript.push(TranscriptItem::Tool(ToolEntry {
                        id,
                        name,
                        ok: Some(ok),
                        summary,
                        output_preview,
                        diff_preview,
                        expanded: auto_expand,
                    }));
                }
                self.scroll_from_bottom = 0;
            }
            AgentEvent::ApprovalResolved { .. } => {
                self.pending_approval = None;
            }
            AgentEvent::Blocked { reason } => {
                self.push_notice(reason, true);
            }
            AgentEvent::Cancelled { summary, .. } => {
                self.push_notice(summary, false);
            }
            AgentEvent::Completed { .. } => {
                for item in self.transcript.iter_mut().rev() {
                    if let TranscriptItem::Assistant { streaming, .. } = item {
                        *streaming = false;
                        break;
                    }
                }
            }
            AgentEvent::ApprovalRequested { .. } => {}
        }
    }

    pub fn active_effort_key(&self) -> String {
        format!("{}:{}", self.provider.short_label(), self.model)
    }

    pub fn active_effort_caps(&self) -> ModelEffortCapabilities {
        resolve_model_effort_capabilities(self.provider, &self.model)
    }

    pub fn active_native_effort(&self) -> Option<String> {
        let caps = self.active_effort_caps();
        if !caps.is_configurable() {
            return None;
        }
        let key = self.active_effort_key();
        let saved = self
            .prefs
            .native_effort_by_model
            .get(&key)
            .map(String::as_str);
        caps.resolve_effective(saved)
    }

    pub fn set_active_native_effort(&mut self, raw: &str) -> std::result::Result<String, String> {
        let caps = self.active_effort_caps();
        if !caps.is_configurable() {
            return Err(format!(
                "Модель `{}` ({}) не поддерживает настройку reasoning effort.",
                self.model,
                self.provider.short_label()
            ));
        }
        let Some(validated) = caps.validate(raw) else {
            return Err(format!(
                "Уровень `{raw}` не поддерживается моделью `{}`. Доступные нативные уровни: {}.",
                self.model,
                caps.supported_levels.join(", ")
            ));
        };
        let key = self.active_effort_key();
        self.prefs
            .native_effort_by_model
            .insert(key, validated.clone());
        if let Some(legacy) = ReasoningEffort::parse_str(&validated) {
            self.effort = legacy;
            self.prefs.effort = legacy;
        }
        if let Some(ctl) = &self.live_effort_control {
            ctl.set(Some(validated.clone()));
        }
        self.persist_prefs();
        Ok(validated)
    }

    pub fn cycle_active_native_effort(&mut self, delta: isize) -> Option<String> {
        let caps = self.active_effort_caps();
        let next = caps.cycle(self.active_native_effort().as_deref(), delta)?;
        self.set_active_native_effort(&next).ok()
    }

    pub fn config_menu_items(&self) -> Vec<ConfigItemKind> {
        let mut items = vec![ConfigItemKind::ModelAndProvider];
        if self.active_effort_caps().is_configurable() {
            items.push(ConfigItemKind::ReasoningEffort);
        }
        items.extend([
            ConfigItemKind::ExecutionMode,
            ConfigItemKind::Theme,
            ConfigItemKind::Logo,
            ConfigItemKind::Density,
            ConfigItemKind::Device,
            ConfigItemKind::FilePolicy,
            ConfigItemKind::ExecPolicy,
            ConfigItemKind::ContextWindow,
            ConfigItemKind::StepLimit,
            ConfigItemKind::ExternalConsent,
            ConfigItemKind::PureModelsOnly,
            ConfigItemKind::DynamicMode,
        ]);
        items
    }

    pub fn finish_run(&mut self, res: Result<AgentRunResult>) {
        self.busy = false;
        self.run_started_at = None;
        self.pending_approval = None;
        self.live_effort_control = None;
        self.pause_signal = None;
        if let Some(seat) = self.last_seat.as_mut() {
            seat.pointer.active = false;
            seat.keyboard.typing = false;
            seat.control_live = false;
            seat.status = match &res {
                Ok(run) if run.cancelled => "остановлен".into(),
                Ok(_) => "готов".into(),
                Err(_) => "ошибка".into(),
            };
        }
        for item in self.transcript.iter_mut().rev() {
            if let TranscriptItem::Assistant { streaming, .. } = item {
                *streaming = false;
            }
        }
        match res {
            Ok(run) => {
                self.last_stop_reason = run.stop_reason;
                if !run.telemetry.task_id.is_empty() {
                    self.last_checkpoint_id = Some(run.telemetry.task_id.clone());
                }
                let has_assistant_after_user = self
                    .transcript
                    .iter()
                    .rev()
                    .take_while(|i| !matches!(i, TranscriptItem::User { .. }))
                    .any(|i| matches!(i, TranscriptItem::Assistant { .. }));
                if !has_assistant_after_user && !run.final_text.trim().is_empty() {
                    self.transcript.push(TranscriptItem::Assistant {
                        text: run.final_text.clone(),
                        streaming: false,
                        metrics: None,
                    });
                }
                let has_subtasks = !run.subtasks.is_empty();
                if let Some(msg) = self.saved_state.chats[self.session_idx].messages.last_mut()
                    && msg.role == "assistant"
                {
                    if msg.content.trim().is_empty() {
                        msg.content = run.final_text.clone();
                    }
                    msg.state = if run.paused {
                        "пауза".into()
                    } else if run.cancelled {
                        "остановлено".into()
                    } else if run.blocked {
                        "блокер".into()
                    } else {
                        "готов".into()
                    };
                    msg.changed_files = run.changed_files.clone();
                    msg.subtasks = run.subtasks;
                }
                self.status_line = if run.paused {
                    "На паузе (чекпоинт сохранён · /resume-run)".into()
                } else if run.cancelled {
                    "Остановлено пользователем".into()
                } else if run.blocked {
                    if let Some(sr) = run.stop_reason {
                        format!("Остановлено: {}", sr.label_ru())
                    } else {
                        "Остановлено ограничением безопасности".into()
                    }
                } else if run.changed_files.is_empty() {
                    String::new()
                } else {
                    format!("Изменено файлов: {}", run.changed_files.len())
                };
                self.active_plan = run.telemetry.plan.clone();
                if run.telemetry.context_saved_tokens_est > 0 {
                    self.quota_ledger
                        .record_context_savings(run.telemetry.context_saved_tokens_est as u64);
                }
                let is_local = matches!(
                    self.provider,
                    ProviderKind::LocalLlama | ProviderKind::OllamaLocal
                );
                if run.telemetry.model_calls > 0 {
                    for _ in 0..run.telemetry.model_calls {
                        self.quota_ledger.record_step(is_local);
                    }
                } else if has_subtasks {
                    self.quota_ledger.record_step(is_local);
                }
                let _ = self.quota_ledger.save(&self.data_dir);
                self.last_verification = match run.telemetry.completion_outcome {
                    crate::agent::CompletionOutcome::Completed => {
                        if run.telemetry.tool_calls_succeeded > 0 || has_subtasks {
                            Some(VerificationStatus::VerifiedSuccess)
                        } else {
                            self.last_verification
                        }
                    }
                    crate::agent::CompletionOutcome::VerifiedImplementationIncompleteSummary => {
                        Some(VerificationStatus::PartialCompletion)
                    }
                    crate::agent::CompletionOutcome::Blocked => {
                        Some(VerificationStatus::BlockedVerification)
                    }
                    crate::agent::CompletionOutcome::Cancelled => self.last_verification,
                };
                self.last_telemetry = Some(run.telemetry);
            }
            Err(e) => {
                let msg = format!("{e:#}");
                self.push_notice(&msg, true);
                if let Some(last) = self.saved_state.chats[self.session_idx].messages.last_mut()
                    && last.role == "assistant"
                {
                    last.error = Some(msg.clone());
                    last.state = "ошибка".into();
                }
                self.status_line = "Ошибка выполнения".into();
            }
        }
        self.persist();
    }

    fn select_provider(&mut self, id: &str, model: Option<&str>, actions: &mut Vec<TuiAction>) {
        if matches!(
            id.trim().to_ascii_lowercase().as_str(),
            "vertex" | "vertex-ai" | "vertex_ai" | "gcp"
        ) {
            let Some(ep) = crate::agent::resolve_vertex_endpoint(Some(&self.data_dir)) else {
                self.push_notice(
                    "Google Cloud Vertex AI не настроен. Выполните в терминале: `kaic auth vertex --project <GCP_PROJECT_ID> [--location us-central1]`.",
                    true,
                );
                return;
            };
            self.provider = ProviderKind::OpenAiCompat;
            self.endpoint = ep;
            self.model = model.unwrap_or("google/gemini-2.5-pro").to_string();
            self.active_compute_badge = None;
            self.persist();
            actions.push(TuiAction::ResetServer);
            actions.push(TuiAction::RefreshModels);
            self.push_notice(
                format!(
                    "Провайдер: Google Vertex AI (OAuth/ADC) · модель: {}",
                    self.model
                ),
                false,
            );
            return;
        }
        let preset = match id.to_ascii_lowercase().as_str() {
            "codex" | "claude" | "agy" if !self.standalone => None,
            _ => crate::agent::find_cloud_provider(id),
        };
        let kind = match preset
            .map(|preset| Ok(preset.provider_kind))
            .unwrap_or_else(|| ProviderKind::parse_str(id))
        {
            Ok(kind) => kind,
            Err(error) => {
                self.push_notice(error.to_string(), true);
                return;
            }
        };
        if self.prefs.pure_models_only && kind.subscription_binary().is_some() {
            self.push_notice(
                "Включён режим только чистых моделей (/pure on): сторонние CLI-подписки отключены. Используйте локальные модели, прямой API (/auth openrouter, /key ...) или выполните /pure off.",
                true,
            );
            return;
        }
        let endpoint = if let Some(preset) = preset {
            preset.base_url.to_string()
        } else if self.standalone && kind.subscription_binary().is_some() {
            String::new()
        } else if kind == ProviderKind::OllamaLocal {
            match crate::network::LocalEndpoint::parse(&self.endpoint) {
                Ok(_) => self.endpoint.clone(),
                Err(_) => "http://127.0.0.1:11434".into(),
            }
        } else if kind == self.provider {
            self.endpoint.clone()
        } else {
            String::new()
        };
        let same_provider = kind == self.provider && endpoint == self.endpoint;
        if let Some(model) = model {
            self.model = model.into();
        } else if !same_provider {
            self.model = match kind {
                ProviderKind::LocalLlama => "gemma26".into(),
                ProviderKind::CodexCli => "codex-auto".into(),
                ProviderKind::ClaudeCli => "claude-auto".into(),
                ProviderKind::AgyCli => "agy-auto".into(),
                _ => String::new(),
            };
        }
        self.provider = kind;
        self.endpoint = endpoint;
        self.active_compute_badge = None;
        self.sync_local_context_from_profile();
        self.persist();
        actions.push(TuiAction::ResetServer);
        actions.push(TuiAction::RefreshModels);

        let label = preset.map_or_else(
            || tr(kind.label_en(), kind.label_ru()),
            |preset| preset.label,
        );
        let mut notice = format!("{}: {label}", tr("Provider", "Провайдер"));
        if let Some(preset) = preset
            && crate::agent::resolve_api_key_for_endpoint(
                kind,
                &self.endpoint,
                Some(&self.data_dir),
            )
            .is_none()
        {
            notice.push_str(&format!(
                " · {} /key {} <key>",
                tr("configure API key with", "настройте ключ через"),
                preset.id
            ));
        }
        if self.model.is_empty() {
            notice.push_str(" · выберите модель: Ctrl+P или /model <id>");
        }
        self.push_notice(notice, false);
    }

    fn set_pure_models_only(&mut self, enabled: bool, actions: &mut Vec<TuiAction>) {
        self.prefs.pure_models_only = enabled;
        self.persist_prefs();
        if enabled {
            if self.provider.subscription_binary().is_some() {
                self.provider = ProviderKind::LocalLlama;
                self.model = "gemma26".into();
                self.endpoint.clear();
                self.active_compute_badge = None;
                self.sync_local_context_from_profile();
                self.persist();
                actions.push(TuiAction::ResetServer);
                self.push_notice(
                    "Режим только чистых моделей включён (/pure on): сторонние CLI-оболочки скрыты и отключены. Переключено на локальную модель gemma26.",
                    false,
                );
            } else {
                self.push_notice(
                    "Режим только чистых моделей включён (/pure on): сторонние CLI-оболочки скрыты и отключены.",
                    false,
                );
            }
        } else {
            actions.push(TuiAction::RefreshModels);
            self.push_notice(
                "Режим только чистых моделей выключен (/pure off): подписки codex, claude и agy снова доступны в /auth и Ctrl+P.",
                false,
            );
        }
    }

    fn handle_auth_command(
        &mut self,
        arg1: Option<&str>,
        arg2: Option<&str>,
        actions: &mut Vec<TuiAction>,
    ) {
        match arg1.map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("status" | "list") => {
                let statuses = crate::agent::list_oauth_statuses(&self.data_dir);
                let mut lines = vec!["Статус OAuth 2.0 (нативный, 0 секретов):".to_string()];
                for st in statuses {
                    let mark = if st.connected && !st.is_expired {
                        "✓"
                    } else if st.connected && st.is_expired {
                        "!"
                    } else {
                        "·"
                    };
                    let state = if st.connected && st.is_expired {
                        "истёк"
                    } else if st.connected {
                        "подключён"
                    } else if st.configured_client {
                        "клиент настроен"
                    } else {
                        "не подключён"
                    };
                    let refresh = if st.has_refresh_token {
                        " · refresh"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "  {mark} {:<14} ({}) — {state}{refresh} [{}]",
                        st.provider_id,
                        st.flow.label_ru(),
                        st.storage
                    ));
                }
                lines.push("Команды: /auth oauth <openrouter|google|github|hf|custom> · /auth refresh <p> · /auth revoke <p> · /auth test <p>".into());
                self.push_notice(lines.join("\n"), false);
            }
            Some("oauth") => {
                let Some(target) = arg2.map(str::trim).filter(|s| !s.is_empty()) else {
                    self.push_notice(
                        "Использование: /auth oauth <openrouter|google|github|huggingface|custom> (для первичной регистрации client_id: `kaic auth oauth ...` в терминале).",
                        true,
                    );
                    return;
                };
                if matches!(target.to_ascii_lowercase().as_str(), "openrouter" | "or") {
                    self.push_notice(
                        "Запуск официального OAuth PKCE OpenRouter… Откройте ссылку в браузере (если не открылся автоматически).",
                        false,
                    );
                    actions.push(TuiAction::StartOpenRouterOAuth);
                } else {
                    let device = crate::agent::find_oauth_provider(target)
                        .is_some_and(|p| p.flow == crate::agent::OAuthFlowKind::DeviceCode);
                    self.push_notice(format!("Запуск нативного OAuth ({target})…"), false);
                    actions.push(TuiAction::StartOAuthFlow {
                        provider: target.to_ascii_lowercase(),
                        device,
                    });
                }
            }
            Some("refresh") => {
                let Some(target) = arg2.map(str::trim).filter(|s| !s.is_empty()) else {
                    self.push_notice("Использование: /auth refresh <provider>", true);
                    return;
                };
                actions.push(TuiAction::RefreshOAuth {
                    provider: target.to_ascii_lowercase(),
                });
            }
            Some("revoke") => {
                let Some(target) = arg2.map(str::trim).filter(|s| !s.is_empty()) else {
                    self.push_notice("Использование: /auth revoke <provider>", true);
                    return;
                };
                match crate::agent::revoke_local_oauth_token(&self.data_dir, target) {
                    Ok(true) => self.push_notice(format!("OAuth-токен «{target}» удалён."), false),
                    Ok(false) => {
                        self.push_notice(format!("OAuth-токен «{target}» не найден."), false)
                    }
                    Err(e) => self.push_notice(format!("Ошибка удаления токена: {e:#}"), true),
                }
            }
            Some("test") => {
                let Some(target) = arg2.map(str::trim).filter(|s| !s.is_empty()) else {
                    self.push_notice("Использование: /auth test <provider>", true);
                    return;
                };
                actions.push(TuiAction::TestApiAuth {
                    provider: target.to_ascii_lowercase(),
                    endpoint: None,
                });
            }
            Some("openrouter" | "or") => {
                self.push_notice(
                    "Запуск официального OAuth PKCE OpenRouter… Откройте ссылку в браузере (если не открылся автоматически).",
                    false,
                );
                actions.push(TuiAction::StartOpenRouterOAuth);
            }
            Some("vertex" | "vertex-ai" | "vertex_ai" | "gcp") => {
                if crate::agent::resolve_vertex_endpoint(Some(&self.data_dir)).is_some() {
                    self.select_provider("vertex", None, actions);
                } else {
                    self.push_notice(
                        "Google Cloud Vertex AI (официальный OAuth/ADC, 0% стороннего harness):\n  Выполните в терминале: `kaic auth vertex --project <GCP_PROJECT_ID> [--location us-central1]`\n  После входа переключение: `/provider vertex` или `Ctrl+P`.",
                        false,
                    );
                }
            }
            Some("gemini") => {
                let gemini_key = crate::agent::find_cloud_provider("gemini")
                    .and_then(|p| crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)))
                    .is_some();
                if gemini_key || self.prefs.pure_models_only {
                    self.select_provider("gemini", None, actions);
                } else {
                    self.push_notice(
                        "Для Gemini доступны два варианта:\n  • Прямой API (0% стороннего harness): /key gemini <ключ> или /auth openrouter\n  • Подписка Antigravity (CLI agy): /auth agy",
                        false,
                    );
                }
            }
            Some("codex" | "chatgpt" | "openai-sub") => {
                if self.prefs.pure_models_only {
                    self.push_notice(
                        "Включён режим только чистых моделей (/pure on). Для подписки Codex выполните /pure off, либо используйте прямой API (/auth openrouter, /key openai <ключ>).",
                        true,
                    );
                    return;
                }
                if find_in_path("codex").is_none() {
                    self.push_notice(
                        format!(
                            "{} `codex`. {} `codex login`.",
                            tr("CLI not found:", "CLI не найден:"),
                            tr("After installing it, run", "После установки запустите"),
                        ),
                        true,
                    );
                    return;
                }
                self.select_provider("codex", None, actions);
                self.push_notice(
                    format!(
                        "Выбран Codex CLI · {}. Для проверки входа и квоты выполните /subscriptions status codex.",
                        self.model
                    ),
                    false,
                );
            }
            Some("claude" | "anthropic-sub") => {
                if self.prefs.pure_models_only {
                    self.push_notice(
                        "Включён режим только чистых моделей (/pure on). Для подписки Claude выполните /pure off, либо используйте прямой API (/auth openrouter, /key anthropic <ключ>).",
                        true,
                    );
                    return;
                }
                if find_in_path("claude").is_none() {
                    self.push_notice(
                        format!(
                            "{} `claude`. {} `claude auth login`.",
                            tr("CLI not found:", "CLI не найден:"),
                            tr("After installing it, run", "После установки запустите"),
                        ),
                        true,
                    );
                    return;
                }
                let id = if self.standalone {
                    "claude_cli"
                } else {
                    "claude"
                };
                self.select_provider(id, None, actions);
                self.push_notice(
                    format!(
                        "Подписка Claude подключена к KAIC Harness · модель: {}. При необходимости выполните `claude auth login`. Выбор: Ctrl+P → Claude.",
                        self.model
                    ),
                    false,
                );
            }
            Some("agy" | "antigravity" | "google-sub") => {
                if self.prefs.pure_models_only {
                    self.push_notice(
                        "Включён режим только чистых моделей (/pure on). Для подписки Antigravity выполните /pure off, либо используйте прямой API (/key gemini <ключ>, /auth openrouter).",
                        true,
                    );
                    return;
                }
                if find_in_path("agy").is_none() {
                    self.push_notice(
                        format!(
                            "{} `agy`. {} `agy`.",
                            tr("CLI not found:", "CLI не найден:"),
                            tr("After installing it, run", "После установки запустите"),
                        ),
                        true,
                    );
                    return;
                }
                self.select_provider("agy", None, actions);
                self.push_notice(
                    format!(
                        "Выбран Antigravity CLI · {}. Проверьте квоту через /subscriptions status agy и выберите точную модель из /subscriptions models agy.",
                        self.model
                    ),
                    false,
                );
            }
            _ => {
                let api_count = crate::agent::CLOUD_PROVIDERS
                    .iter()
                    .filter(|p| {
                        crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)).is_some()
                    })
                    .count();
                let or_ready = crate::agent::find_cloud_provider("openrouter")
                    .and_then(|p| crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)))
                    .is_some();
                let mut out = String::from(
                    "1. Чистые прямые модели (0% стороннего harness):\n\
                       • Локальные GGUF / Ollama — полностью на этом ПК\n",
                );
                out.push_str(&format!(
                    "  • Прямые облачные API: настроено {api_count} из {} (`/key <gemini|anthropic|openai|deepseek|...> <ключ>`)\n",
                    crate::agent::CLOUD_PROVIDERS.len()
                ));
                let vertex_cfg = crate::agent::resolve_vertex_config(Some(&self.data_dir));
                let vertex_status = match vertex_cfg {
                    Some((proj, loc)) => format!("настроен ({proj}/{loc}) · `/auth vertex`"),
                    None => "не настроен · `kaic auth vertex --project <GCP_PROJECT_ID>`".into(),
                };
                out.push_str(&format!(
                    "  • OpenRouter OAuth PKCE ({}): `/auth openrouter` — Claude/Gemini/GPT/DeepSeek через браузер\n",
                    if or_ready { "ключ задан" } else { "не настроен" }
                ));
                out.push_str(&format!(
                    "  • Google Vertex AI OAuth/ADC: {vertex_status}\n"
                ));
                out.push_str("\n2. Подписки через официальные CLI:\n");
                if self.prefs.pure_models_only {
                    out.push_str(
                        "  (скрыты режимом `/pure on` — включите `/pure off`, чтобы использовать codex/claude/agy)\n",
                    );
                } else {
                    let auth_cache = crate::agent::cached_subscription_auth_statuses();
                    for (label, bin, kind, login_hint) in [
                        (
                            "ChatGPT (Codex)",
                            "codex",
                            ProviderKind::CodexCli,
                            "kaic auth codex",
                        ),
                        (
                            "Claude (Pro/Max)",
                            "claude",
                            ProviderKind::ClaudeCli,
                            "kaic auth claude",
                        ),
                        (
                            "Gemini (Antigravity)",
                            "agy",
                            ProviderKind::AgyCli,
                            "kaic auth agy",
                        ),
                    ] {
                        let installed = find_in_path(bin).is_some();
                        let cached = auth_cache.iter().find(|s| s.provider == kind);
                        let count = cli_models_for_provider(kind)
                            .iter()
                            .filter(|(id, _, _)| !id.ends_with("-auto"))
                            .count();
                        let mark = match (installed, cached.and_then(|c| c.authenticated)) {
                            (true, Some(true)) => "✓",
                            (true, Some(false)) => "!",
                            (true, None) => "?",
                            (false, _) => "✗",
                        };
                        let note = if bin == "agy" {
                            " · свой системный контекст CLI ~33K"
                        } else {
                            ""
                        };
                        let status = if !installed {
                            format!("не найден · установите `{bin}` и выполните `{login_hint}`")
                        } else if let Some(c) = cached {
                            format!("{} ({count} мод.) · `/auth {bin}`{note}", c.summary_ru)
                        } else {
                            format!("установлен ({count} мод.) · `{login_hint}`{note}")
                        };
                        out.push_str(&format!("  {mark} {:22} — {status}\n", label));
                    }
                }
                out.push_str(&format!(
                    "\n3. Режим только чистых моделей: {} (`/pure on` | `/pure off`)",
                    if self.prefs.pure_models_only {
                        "ВКЛ"
                    } else {
                        "выкл"
                    }
                ));
                self.push_notice(out, false);
            }
        }
    }

    fn handle_provider_picker_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let ActiveMenu::ProviderPicker {
            filter,
            cursor,
            items,
        } = &mut self.active_menu
        else {
            return Vec::new();
        };
        match key {
            KeyEvent::Esc | KeyEvent::Ctrl('c') => self.active_menu = ActiveMenu::None,
            KeyEvent::Enter => {
                let Some(item) = filtered_providers(items, filter).get(*cursor).copied() else {
                    return Vec::new();
                };
                let id = item.id;
                self.active_menu = ActiveMenu::None;
                let mut actions = vec![TuiAction::Redraw];
                self.select_provider(id, None, &mut actions);
                return actions;
            }
            KeyEvent::Up | KeyEvent::Down | KeyEvent::Home | KeyEvent::End => {
                let len = filtered_providers(items, filter).len();
                if len > 0 {
                    *cursor = match key {
                        KeyEvent::Up => (*cursor + len - 1) % len,
                        KeyEvent::Down => (*cursor + 1) % len,
                        KeyEvent::Home => 0,
                        _ => len - 1,
                    };
                }
            }
            KeyEvent::Backspace => {
                filter.pop();
                *cursor = 0;
            }
            KeyEvent::Ctrl('u') => {
                filter.clear();
                *cursor = 0;
            }
            KeyEvent::Char(ch) if !ch.is_control() && filter.chars().count() < 128 => {
                filter.push(ch);
                *cursor = 0;
            }
            KeyEvent::Paste(text) => {
                *filter = text
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(128)
                    .collect();
                *cursor = 0;
            }
            _ => return Vec::new(),
        }
        vec![TuiAction::Redraw]
    }

    fn handle_model_picker_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let (category, filter, cursor, items) = match &self.active_menu {
            ActiveMenu::ModelPicker {
                category,
                filter,
                cursor,
                items,
                ..
            } => (*category, filter.clone(), *cursor, items.clone()),
            _ => return Vec::new(),
        };

        let indices = filtered_model_indices(&items, category, &filter, &self.prefs.favorites);
        let custom_candidate = filter.trim().to_string();
        let has_exact = !custom_candidate.is_empty()
            && indices
                .iter()
                .any(|&idx| items[idx].model.eq_ignore_ascii_case(&custom_candidate));
        let has_custom_row = !custom_candidate.is_empty() && !has_exact;
        let total_rows = indices.len() + usize::from(has_custom_row);

        match key {
            KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                self.active_menu = ActiveMenu::None;
                vec![TuiAction::Redraw]
            }
            KeyEvent::Left | KeyEvent::BackTab => {
                if let ActiveMenu::ModelPicker {
                    category: cat,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    *cat = cat.cycle(-1);
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Right | KeyEvent::Tab => {
                if let ActiveMenu::ModelPicker {
                    category: cat,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    *cat = cat.cycle(1);
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Up => {
                if total_rows > 0
                    && let ActiveMenu::ModelPicker { cursor: cur, .. } = &mut self.active_menu
                {
                    *cur = if *cur == 0 {
                        total_rows - 1
                    } else {
                        (*cur - 1).min(total_rows - 1)
                    };
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Down => {
                if total_rows > 0
                    && let ActiveMenu::ModelPicker { cursor: cur, .. } = &mut self.active_menu
                {
                    *cur = (*cur + 1) % total_rows;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Ctrl('f') => {
                if let Some(&idx) = indices.get(cursor.min(indices.len().saturating_sub(1))) {
                    let opt = &items[idx];
                    self.toggle_favorite(opt.provider, &opt.model);
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Backspace => {
                if let ActiveMenu::ModelPicker {
                    filter: f,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    f.pop();
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Ctrl('u') => {
                if let ActiveMenu::ModelPicker {
                    filter: f,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    f.clear();
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Char(ch) if !ch.is_control() => {
                if let ActiveMenu::ModelPicker {
                    filter: f,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    f.push(ch);
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Enter => {
                let mut actions = Vec::new();
                let was_empty = self.transcript.is_empty();
                let sel = cursor.min(total_rows.saturating_sub(1));
                if sel < indices.len() {
                    let chosen = items[indices[sel]].clone();
                    self.active_menu = ActiveMenu::None;
                    if self.standalone && chosen.provider != self.provider {
                        self.endpoint.clear();
                    }
                    self.provider = chosen.provider;
                    self.model = chosen.model.clone();
                    self.active_compute_badge = None;
                    if let Some(ep) = chosen.endpoint {
                        self.endpoint = ep;
                    } else if self.endpoint.is_empty() {
                        if chosen.provider == ProviderKind::OllamaLocal {
                            self.endpoint = "http://127.0.0.1:11434".into();
                        } else if chosen.provider == ProviderKind::AnthropicApi {
                            self.endpoint = "https://api.anthropic.com".into();
                        } else if chosen.provider == ProviderKind::GeminiApi {
                            self.endpoint = "https://generativelanguage.googleapis.com".into();
                        }
                    }
                    self.sync_local_context_from_profile();
                    self.persist();
                    if was_empty {
                        actions.push(TuiAction::ClearScreen);
                    }
                    let notice = if chosen.title == chosen.model {
                        format!("Активна модель: {} ({})", chosen.model, chosen.badge_ru)
                    } else {
                        format!(
                            "Активна модель: {} [{}] ({})",
                            chosen.title, chosen.model, chosen.badge_ru
                        )
                    };
                    self.push_notice(notice, false);
                } else if has_custom_row {
                    self.active_menu = ActiveMenu::None;
                    self.model = custom_candidate.clone();
                    self.active_compute_badge = None;
                    self.sync_local_context_from_profile();
                    if !self
                        .prefs
                        .custom_models
                        .iter()
                        .any(|m| m.provider == self.provider && m.model == custom_candidate)
                    {
                        self.prefs.custom_models.push(FavoriteModel {
                            provider: self.provider,
                            model: custom_candidate.clone(),
                        });
                    }
                    self.persist();
                    if was_empty {
                        actions.push(TuiAction::ClearScreen);
                    }
                    self.push_notice(
                        format!(
                            "Установлена пользовательская модель: {} ({})",
                            self.model,
                            self.provider.label_ru()
                        ),
                        false,
                    );
                } else {
                    self.active_menu = ActiveMenu::None;
                }
                actions.push(TuiAction::Redraw);
                actions
            }
            _ => Vec::new(),
        }
    }

    fn handle_theme_picker_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let ActiveMenu::ThemePicker {
            cursor,
            original_theme,
        } = self.active_menu
        else {
            return Vec::new();
        };

        let len = TuiTheme::ALL.len();
        match key {
            KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                self.theme = original_theme;
                self.active_menu = ActiveMenu::None;
                vec![TuiAction::Redraw]
            }
            KeyEvent::Up | KeyEvent::BackTab | KeyEvent::Left => {
                let next = if cursor == 0 { len - 1 } else { cursor - 1 };
                self.theme = TuiTheme::ALL[next];
                self.active_menu = ActiveMenu::ThemePicker {
                    cursor: next,
                    original_theme,
                };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Down | KeyEvent::Tab | KeyEvent::Right => {
                let next = (cursor + 1) % len;
                self.theme = TuiTheme::ALL[next];
                self.active_menu = ActiveMenu::ThemePicker {
                    cursor: next,
                    original_theme,
                };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Enter => {
                let chosen = TuiTheme::ALL[cursor % len];
                self.theme = chosen;
                self.active_menu = ActiveMenu::None;
                self.persist_prefs();
                let mut actions = Vec::new();
                if self.transcript.is_empty() {
                    actions.push(TuiAction::ClearScreen);
                }
                self.push_notice(format!("Активна тема: {}", chosen.label_ru()), false);
                actions.push(TuiAction::Redraw);
                actions
            }
            _ => Vec::new(),
        }
    }

    fn handle_skill_picker_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let (category, filter, cursor, items) = match &self.active_menu {
            ActiveMenu::SkillPicker {
                category,
                filter,
                cursor,
                items,
            } => (*category, filter.clone(), *cursor, items.clone()),
            _ => return Vec::new(),
        };
        let indices = filtered_skill_indices(&items, category, &filter, &self.active_skills);
        let len = indices.len();

        match key {
            KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                self.active_menu = ActiveMenu::None;
                vec![TuiAction::Redraw]
            }
            KeyEvent::Left | KeyEvent::BackTab => {
                if let ActiveMenu::SkillPicker {
                    category: cat,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    *cat = cat.cycle(-1);
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Right | KeyEvent::Tab => {
                if let ActiveMenu::SkillPicker {
                    category: cat,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    *cat = cat.cycle(1);
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Up => {
                if let ActiveMenu::SkillPicker { cursor: cur, .. } = &mut self.active_menu
                    && len > 0
                {
                    *cur = (*cur + len - 1) % len;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Down => {
                if let ActiveMenu::SkillPicker { cursor: cur, .. } = &mut self.active_menu
                    && len > 0
                {
                    *cur = (*cur + 1) % len;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Home => {
                if let ActiveMenu::SkillPicker { cursor: cur, .. } = &mut self.active_menu {
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::End => {
                if let ActiveMenu::SkillPicker { cursor: cur, .. } = &mut self.active_menu
                    && len > 0
                {
                    *cur = len - 1;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Ctrl('a') => {
                self.prefs.auto_skills_enabled = !self.prefs.auto_skills_enabled;
                self.persist_prefs();
                vec![TuiAction::Redraw]
            }
            KeyEvent::Char(' ') | KeyEvent::Enter => {
                if let Some(&item_idx) = indices.get(cursor) {
                    let id = items[item_idx].id.clone();
                    match self.toggle_skill(&id) {
                        Ok(added) => {
                            if matches!(key, KeyEvent::Enter) {
                                self.active_menu = ActiveMenu::None;
                                self.push_notice(
                                    format!(
                                        "{}: {}",
                                        if added {
                                            "Подключён скилл"
                                        } else {
                                            "Отключён скилл"
                                        },
                                        id
                                    ),
                                    false,
                                );
                            }
                        }
                        Err(e) => self.push_notice(format!("{e}"), true),
                    }
                } else if matches!(key, KeyEvent::Enter) {
                    self.active_menu = ActiveMenu::None;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Backspace => {
                if let ActiveMenu::SkillPicker {
                    filter: f,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    f.pop();
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Ctrl('u') => {
                if let ActiveMenu::SkillPicker {
                    filter: f,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                {
                    f.clear();
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            KeyEvent::Char(ch) if !ch.is_control() => {
                if let ActiveMenu::SkillPicker {
                    filter: f,
                    cursor: cur,
                    ..
                } = &mut self.active_menu
                    && f.chars().count() < 80
                {
                    f.push(ch);
                    *cur = 0;
                }
                vec![TuiAction::Redraw]
            }
            _ => Vec::new(),
        }
    }

    fn handle_config_menu_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let ActiveMenu::ConfigMenu { cursor } = self.active_menu else {
            return Vec::new();
        };
        let items = self.config_menu_items();
        let count = items.len().max(1);
        let cur = cursor.min(count - 1);

        match key {
            KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                self.active_menu = ActiveMenu::None;
                self.persist();
                let mut actions = Vec::new();
                if self.transcript.is_empty() {
                    actions.push(TuiAction::ClearScreen);
                }
                actions.push(TuiAction::Redraw);
                actions
            }
            KeyEvent::Up | KeyEvent::BackTab => {
                let next = if cur == 0 { count - 1 } else { cur - 1 };
                self.active_menu = ActiveMenu::ConfigMenu { cursor: next };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Down | KeyEvent::Tab => {
                let next = (cur + 1) % count;
                self.active_menu = ActiveMenu::ConfigMenu { cursor: next };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Left | KeyEvent::Right | KeyEvent::Enter | KeyEvent::Char(' ') => {
                let delta: isize = if matches!(key, KeyEvent::Left) { -1 } else { 1 };
                let mut actions = Vec::new();
                match items[cur] {
                    ConfigItemKind::ModelAndProvider => {
                        self.open_model_picker();
                        actions.push(TuiAction::RefreshModels);
                    }
                    ConfigItemKind::ReasoningEffort => {
                        let _ = self.cycle_active_native_effort(delta);
                    }
                    ConfigItemKind::ExecutionMode => {
                        self.execution_mode = self.execution_mode.toggle();
                        self.prefs.execution_mode = self.execution_mode;
                        self.limits.execution_mode = self.execution_mode;
                        if self.execution_mode.is_persistent() {
                            self.limits.max_wall_secs = 0;
                            self.limits.max_steps = 0;
                            self.limits.max_total_tool_calls = 0;
                        }
                        self.persist_prefs();
                    }
                    ConfigItemKind::Theme => {
                        if matches!(key, KeyEvent::Enter) {
                            self.open_theme_picker();
                        } else {
                            let idx = TuiTheme::ALL
                                .iter()
                                .position(|&t| t == self.theme)
                                .unwrap_or(0) as isize;
                            let next =
                                (idx + delta).rem_euclid(TuiTheme::ALL.len() as isize) as usize;
                            self.theme = TuiTheme::ALL[next];
                            self.persist_prefs();
                        }
                    }
                    ConfigItemKind::Logo => {
                        self.prefs.logo_mode = self.prefs.logo_mode.cycle(delta);
                        self.persist_prefs();
                    }
                    ConfigItemKind::Density => {
                        self.density = self.density.toggle();
                        self.persist_prefs();
                    }
                    ConfigItemKind::Device => {
                        self.device = self.device.cycle(delta);
                        self.prefs.device = self.device;
                        self.active_compute_badge = None;
                        self.persist_prefs();
                        actions.push(TuiAction::ResetServer);
                    }
                    ConfigItemKind::FilePolicy => {
                        let all = [
                            AgentPolicy::ReadOnly,
                            AgentPolicy::ApprovalRequired,
                            AgentPolicy::WorkspaceWrite,
                            AgentPolicy::FullAccess,
                        ];
                        let idx = all.iter().position(|&p| p == self.policy).unwrap_or(0) as isize;
                        self.policy = all[(idx + delta).rem_euclid(all.len() as isize) as usize];
                        self.prefs.explicit_mode_saved = true;
                        self.persist();
                    }
                    ConfigItemKind::ExecPolicy => {
                        let all = [
                            ExecPolicy::Disabled,
                            ExecPolicy::SafeInspectOnly,
                            ExecPolicy::ConfirmUserCode,
                            ExecPolicy::AllowWorkspaceBuilds,
                            ExecPolicy::Unrestricted,
                        ];
                        let idx =
                            all.iter().position(|&p| p == self.exec_policy).unwrap_or(0) as isize;
                        self.exec_policy =
                            all[(idx + delta).rem_euclid(all.len() as isize) as usize];
                        self.prefs.explicit_mode_saved = true;
                        self.persist();
                    }
                    ConfigItemKind::ContextWindow => {
                        let presets = [
                            8_192usize, 16_384, 32_768, 65_536, 131_072, 262_144, 1_048_576,
                        ];
                        let idx = presets
                            .iter()
                            .position(|&c| c >= self.limits.max_context_tokens)
                            .unwrap_or(3) as isize;
                        self.limits.max_context_tokens =
                            presets[(idx + delta).rem_euclid(presets.len() as isize) as usize];
                        self.persist();
                    }
                    ConfigItemKind::StepLimit => {
                        let presets = [0usize, 8, 16, 32, 64, 128, 256];
                        let idx = presets
                            .iter()
                            .position(|&s| s == self.limits.max_steps)
                            .unwrap_or(0) as isize;
                        let next_steps =
                            presets[(idx + delta).rem_euclid(presets.len() as isize) as usize];
                        self.limits.max_steps = next_steps;
                        if next_steps == 0 {
                            self.limits.max_wall_secs = 0;
                            self.limits.max_total_tool_calls = 0;
                        }
                        self.persist();
                    }
                    ConfigItemKind::ExternalConsent => {
                        self.allow_external = !self.allow_external;
                        self.prefs.allow_external = Some(self.allow_external);
                        self.persist_prefs();
                        self.persist();
                        if self.allow_external {
                            actions.push(TuiAction::RefreshModels);
                        }
                    }
                    ConfigItemKind::PureModelsOnly => {
                        self.set_pure_models_only(!self.prefs.pure_models_only, &mut actions);
                    }
                    ConfigItemKind::DynamicMode => {
                        self.set_dynamic_mode(!self.dynamic_interaction_enabled, &mut actions);
                    }
                }
                actions.push(TuiAction::Redraw);
                actions
            }
            _ => Vec::new(),
        }
    }

    fn handle_session_picker_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let ActiveMenu::SessionPicker {
            filter,
            cursor,
            rename_buf,
            confirm_delete,
        } = self.active_menu.clone()
        else {
            return Vec::new();
        };

        let indices = filtered_session_indices(&self.saved_state.chats, self.session_idx, &filter);
        let cur = if indices.is_empty() {
            0
        } else {
            cursor.min(indices.len() - 1)
        };

        // Режим встроенного переименования выбранной сессии (Ctrl+E)
        if let Some(mut buf) = rename_buf {
            match key {
                KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                    self.active_menu = ActiveMenu::SessionPicker {
                        filter,
                        cursor: cur,
                        rename_buf: None,
                        confirm_delete: None,
                    };
                    return vec![TuiAction::Redraw];
                }
                KeyEvent::Enter => {
                    let trimmed = buf.trim().to_string();
                    if !trimmed.is_empty()
                        && let Some(&chat_idx) = indices.get(cur)
                        && let Some(chat) = self.saved_state.chats.get_mut(chat_idx)
                    {
                        chat.title = trimmed.clone();
                        chat.custom_title = true;
                        chat.updated_at = storage::epoch_now();
                        self.persist();
                    }
                    self.active_menu = ActiveMenu::SessionPicker {
                        filter,
                        cursor: cur,
                        rename_buf: None,
                        confirm_delete: None,
                    };
                    return vec![TuiAction::Redraw];
                }
                KeyEvent::Backspace => {
                    buf.pop();
                    self.active_menu = ActiveMenu::SessionPicker {
                        filter,
                        cursor: cur,
                        rename_buf: Some(buf),
                        confirm_delete: None,
                    };
                    return vec![TuiAction::Redraw];
                }
                KeyEvent::Char(ch) if !ch.is_control() => {
                    if buf.chars().count() < 80 {
                        buf.push(ch);
                    }
                    self.active_menu = ActiveMenu::SessionPicker {
                        filter,
                        cursor: cur,
                        rename_buf: Some(buf),
                        confirm_delete: None,
                    };
                    return vec![TuiAction::Redraw];
                }
                _ => return Vec::new(),
            }
        }

        match key {
            KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                self.active_menu = ActiveMenu::None;
                let mut actions = Vec::new();
                if self.transcript.is_empty() {
                    actions.push(TuiAction::ClearScreen);
                }
                actions.push(TuiAction::Redraw);
                actions
            }
            KeyEvent::Up | KeyEvent::BackTab => {
                let next = if indices.is_empty() {
                    0
                } else if cur == 0 {
                    indices.len() - 1
                } else {
                    cur - 1
                };
                self.active_menu = ActiveMenu::SessionPicker {
                    filter,
                    cursor: next,
                    rename_buf: None,
                    confirm_delete: None,
                };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Down | KeyEvent::Tab => {
                let next = if indices.is_empty() {
                    0
                } else {
                    (cur + 1) % indices.len()
                };
                self.active_menu = ActiveMenu::SessionPicker {
                    filter,
                    cursor: next,
                    rename_buf: None,
                    confirm_delete: None,
                };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Enter => {
                let mut actions = Vec::new();
                self.active_menu = ActiveMenu::None;
                if let Some(&chat_idx) = indices.get(cur) {
                    if chat_idx == self.session_idx {
                        if self.transcript.is_empty() {
                            actions.push(TuiAction::ClearScreen);
                        }
                    } else {
                        self.switch_to_session(chat_idx, &mut actions);
                    }
                }
                actions.push(TuiAction::Redraw);
                actions
            }
            KeyEvent::Ctrl('n') => {
                let mut actions = Vec::new();
                self.active_menu = ActiveMenu::None;
                self.create_new_session(None, &mut actions);
                actions.push(TuiAction::Redraw);
                actions
            }
            KeyEvent::Ctrl('e') => {
                if let Some(&chat_idx) = indices.get(cur) {
                    let initial = normalize_session_title(&self.saved_state.chats[chat_idx]);
                    self.active_menu = ActiveMenu::SessionPicker {
                        filter,
                        cursor: cur,
                        rename_buf: Some(initial),
                        confirm_delete: None,
                    };
                    return vec![TuiAction::Redraw];
                }
                Vec::new()
            }
            KeyEvent::Ctrl('b') | KeyEvent::Ctrl('f') => {
                let mut actions = Vec::new();
                if let Some(&chat_idx) = indices.get(cur) {
                    self.active_menu = ActiveMenu::None;
                    self.fork_session_at(chat_idx, None, &mut actions);
                    actions.push(TuiAction::Redraw);
                }
                actions
            }
            KeyEvent::Delete | KeyEvent::Ctrl('d') => {
                let mut actions = Vec::new();
                if let Some(&chat_idx) = indices.get(cur) {
                    let target_id = self.saved_state.chats[chat_idx].id;
                    if confirm_delete == Some(target_id) {
                        let _removed = self.delete_session_at(chat_idx, &mut actions);
                        let new_indices = filtered_session_indices(
                            &self.saved_state.chats,
                            self.session_idx,
                            &filter,
                        );
                        let next_cur = if new_indices.is_empty() {
                            0
                        } else {
                            cur.min(new_indices.len() - 1)
                        };
                        self.active_menu = ActiveMenu::SessionPicker {
                            filter,
                            cursor: next_cur,
                            rename_buf: None,
                            confirm_delete: None,
                        };
                        actions.push(TuiAction::Redraw);
                    } else {
                        self.active_menu = ActiveMenu::SessionPicker {
                            filter,
                            cursor: cur,
                            rename_buf: None,
                            confirm_delete: Some(target_id),
                        };
                        actions.push(TuiAction::Redraw);
                    }
                }
                actions
            }
            KeyEvent::Backspace => {
                let mut next_filter = filter;
                next_filter.pop();
                self.active_menu = ActiveMenu::SessionPicker {
                    filter: next_filter,
                    cursor: 0,
                    rename_buf: None,
                    confirm_delete: None,
                };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Char(ch) if !ch.is_control() => {
                let mut next_filter = filter;
                if next_filter.chars().count() < 64 {
                    next_filter.push(ch);
                }
                self.active_menu = ActiveMenu::SessionPicker {
                    filter: next_filter,
                    cursor: 0,
                    rename_buf: None,
                    confirm_delete: None,
                };
                vec![TuiAction::Redraw]
            }
            _ => Vec::new(),
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let mut actions = Vec::new();

        if let Some((mut buffer, off)) = self.subscription_entry.take() {
            match key {
                KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                    self.status_line = "Ввод ключа отменён".into()
                }
                KeyEvent::Enter if !buffer.is_empty() => {
                    let mut args = vec!["connect".into(), "go".into()];
                    if off {
                        args.push("--balance-off".into());
                    }
                    self.subscription_secret = Some(crate::kaic::Secret::new(buffer));
                    actions.push(TuiAction::Subscriptions(args));
                }
                _ => {
                    match key {
                        KeyEvent::Char(c) if c.is_ascii_graphic() && buffer.len() < 4096 => {
                            buffer.push(c)
                        }
                        KeyEvent::Paste(v)
                            if buffer.len() + v.len() <= 4096
                                && v.trim().bytes().all(|b| b.is_ascii_graphic()) =>
                        {
                            buffer.push_str(v.trim())
                        }
                        KeyEvent::Backspace => {
                            buffer.pop();
                        }
                        KeyEvent::Ctrl('u') => buffer.clear(),
                        _ => {}
                    }
                    self.subscription_entry = Some((buffer, off));
                }
            }
            actions.push(TuiAction::Redraw);
            return actions;
        }

        // 1. Модальное окно HITL-подтверждения: пустой Enter НИКОГДА не подтверждает!
        if let Some(req) = self.pending_approval.clone() {
            match key {
                KeyEvent::Char('y') | KeyEvent::Char('Y') => {
                    self.pending_approval = None;
                    actions.push(TuiAction::RespondApproval {
                        request_id: req.request_id,
                        action_digest: req.action_digest,
                        approved: true,
                    });
                    actions.push(TuiAction::Redraw);
                }
                KeyEvent::Char('n') | KeyEvent::Char('N') => {
                    self.pending_approval = None;
                    actions.push(TuiAction::RespondApproval {
                        request_id: req.request_id,
                        action_digest: req.action_digest,
                        approved: false,
                    });
                    actions.push(TuiAction::Redraw);
                }
                KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                    self.pending_approval = None;
                    self.last_seat = None;
                    self.status_line = "Остановка хода…".into();
                    actions.push(TuiAction::CancelRun);
                    actions.push(TuiAction::RespondApproval {
                        request_id: req.request_id,
                        action_digest: req.action_digest,
                        approved: false,
                    });
                    actions.push(TuiAction::Redraw);
                }
                _ => {}
            }
            return actions;
        }

        if self.busy && matches!(key, KeyEvent::Esc | KeyEvent::Ctrl('c')) {
            self.last_seat = None;
            self.active_menu = ActiveMenu::None;
            self.status_line = "Остановка хода…".into();
            return vec![TuiAction::CancelRun, TuiAction::Redraw];
        }
        if self.busy && matches!(key, KeyEvent::Ctrl('x')) {
            if let Some(sig) = &self.pause_signal {
                sig.request_pause();
                self.status_line = "Запрошена пауза (сохранение чекпоинта)…".into();
            }
            return vec![TuiAction::Redraw];
        }
        if self.busy && matches!(key, KeyEvent::Ctrl('e')) {
            if let Some(lvl) = self.cycle_active_native_effort(1) {
                self.status_line =
                    format!("Reasoning effort изменён на лету: {lvl} (со следующего запроса)");
                self.push_notice(
                    format!(
                        "Reasoning effort изменён на лету: {lvl} (применится со следующего запроса без потери сессии)."
                    ),
                    false,
                );
            }
            return vec![TuiAction::Redraw];
        }

        // 2. Интерактивные меню: ModelPicker / ThemePicker / ConfigMenu / SessionPicker
        match self.active_menu {
            ActiveMenu::ModelPicker { .. } => return self.handle_model_picker_key(key),
            ActiveMenu::ProviderPicker { .. } => return self.handle_provider_picker_key(key),
            ActiveMenu::ThemePicker { .. } => return self.handle_theme_picker_key(key),
            ActiveMenu::ConfigMenu { .. } => return self.handle_config_menu_key(key),
            ActiveMenu::SessionPicker { .. } => return self.handle_session_picker_key(key),
            ActiveMenu::SkillPicker { .. } => return self.handle_skill_picker_key(key),
            ActiveMenu::None => {}
        }

        match key {
            KeyEvent::Esc => {
                if self.is_slash_menu_open() {
                    self.slash_menu_dismissed = true;
                    actions.push(TuiAction::Redraw);
                } else if !self.input.is_empty() {
                    self.clear_draft_photos();
                    self.input.clear();
                    self.cursor = 0;
                    self.autocomplete_idx = 0;
                    self.slash_menu_dismissed = false;
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('p') => {
                if !self.busy {
                    self.open_model_picker();
                    actions.push(TuiAction::RefreshModels);
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('g') => {
                if !self.busy {
                    self.open_theme_picker();
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('s') => {
                if !self.busy {
                    self.open_config_menu();
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('r') => {
                if !self.busy {
                    self.open_session_picker();
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('k') => {
                if !self.busy {
                    self.open_skill_picker();
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('c') => {
                self.persist();
                self.should_quit = true;
                actions.push(TuiAction::Quit);
            }
            KeyEvent::Ctrl('d') => {
                if self.input.is_empty() && !self.busy {
                    self.persist();
                    self.should_quit = true;
                    actions.push(TuiAction::Quit);
                }
            }
            KeyEvent::Ctrl('o') => {
                if let Some(TranscriptItem::Tool(entry)) = self
                    .transcript
                    .iter_mut()
                    .rev()
                    .find(|i| matches!(i, TranscriptItem::Tool(_)))
                {
                    entry.expanded = !entry.expanded;
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Ctrl('t') => {
                self.toggle_all_tools();
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Ctrl('l') => {
                self.transcript.clear();
                self.turn_start_idx = 0;
                self.scroll_from_bottom = 0;
                actions.push(TuiAction::ClearScreen);
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Ctrl('u') => {
                self.erase_input(0..self.cursor);
                self.autocomplete_idx = 0;
                self.slash_menu_dismissed = false;
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Ctrl('a') | KeyEvent::Home => {
                let line_start = self.input[..self.cursor]
                    .rfind('\n')
                    .map(|p| p + 1)
                    .unwrap_or(0);
                self.cursor = line_start;
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Ctrl('e') | KeyEvent::End => {
                let line_end = self.input[self.cursor..]
                    .find('\n')
                    .map(|rel| self.cursor + rel)
                    .unwrap_or(self.input.len());
                self.cursor = line_end;
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::PageUp => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(8);
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(8);
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Newline | KeyEvent::Ctrl('j') => {
                self.insert_str("\n");
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Ctrl('v') => {
                self.attach_photo("");
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Paste(text) => {
                if photo_path(&self.workspace, text.trim())
                    .is_ok_and(|p| attachments::is_image_ext(&p) && p.is_file())
                {
                    self.attach_photo(text.trim());
                } else {
                    self.insert_str(&text);
                }
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Char(ch) => {
                let mut buf = [0u8; 4];
                self.insert_str(ch.encode_utf8(&mut buf));
                self.autocomplete_idx = 0;
                self.slash_menu_dismissed = false;
                actions.push(TuiAction::Redraw);
            }
            KeyEvent::Backspace => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.input, self.cursor);
                    self.erase_input(prev..self.cursor);
                    self.autocomplete_idx = 0;
                    self.slash_menu_dismissed = false;
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Delete => {
                if self.cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.cursor);
                    self.erase_input(self.cursor..next);
                    self.autocomplete_idx = 0;
                    self.slash_menu_dismissed = false;
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Left => {
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.input, self.cursor);
                    self.cursor = self
                        .pending_photos
                        .iter()
                        .find(|p| p.range.contains(&prev))
                        .map_or(prev, |p| p.range.start);
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Right => {
                if self.cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.cursor);
                    self.cursor = self
                        .pending_photos
                        .iter()
                        .find(|p| p.range.contains(&self.cursor))
                        .map_or(next, |p| p.range.end);
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Tab => {
                if self.pending_photos.is_empty()
                    && self.input.starts_with('/')
                    && !self.input.contains('\n')
                {
                    let matches = matching_slash_commands(&self.input);
                    if !matches.is_empty() {
                        let chosen =
                            &SLASH_COMMANDS[matches[self.autocomplete_idx % matches.len()]];
                        self.input = if chosen.args.is_empty() {
                            chosen.cmd.to_string()
                        } else {
                            format!("{} ", chosen.cmd)
                        };
                        self.cursor = self.input.len();
                        self.autocomplete_idx = 0;
                        self.slash_menu_dismissed = false;
                        actions.push(TuiAction::Redraw);
                    }
                }
            }
            KeyEvent::BackTab => {
                if self.is_slash_menu_open() {
                    let matches = matching_slash_commands(&self.input);
                    if !matches.is_empty() {
                        self.autocomplete_idx = if self.autocomplete_idx == 0 {
                            matches.len() - 1
                        } else {
                            self.autocomplete_idx - 1
                        };
                        actions.push(TuiAction::Redraw);
                    }
                }
            }
            KeyEvent::Up => {
                if self.is_slash_menu_open() {
                    let matches = matching_slash_commands(&self.input);
                    if !matches.is_empty() {
                        self.autocomplete_idx = if self.autocomplete_idx == 0 {
                            matches.len() - 1
                        } else {
                            self.autocomplete_idx - 1
                        };
                        actions.push(TuiAction::Redraw);
                        return actions;
                    }
                }
                if !self.input.contains('\n') {
                    self.history_prev();
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Down => {
                if self.is_slash_menu_open() {
                    let matches = matching_slash_commands(&self.input);
                    if !matches.is_empty() {
                        self.autocomplete_idx = (self.autocomplete_idx + 1) % matches.len();
                        actions.push(TuiAction::Redraw);
                        return actions;
                    }
                }
                if !self.input.contains('\n') {
                    self.history_next();
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Enter => {
                let resolved_slash = if self.is_slash_menu_open() && self.input.trim() != "/agent" {
                    let matches = matching_slash_commands(&self.input);
                    matches
                        .get(self.autocomplete_idx % matches.len())
                        .map(|&idx| SLASH_COMMANDS[idx].cmd.to_string())
                } else {
                    None
                };

                let plain = self.plain_draft_text();
                let effective = resolved_slash.as_deref().unwrap_or_else(|| plain.trim());
                if effective.is_empty() && self.pending_photos.is_empty() {
                    return actions;
                }
                if effective.starts_with('/') {
                    self.record_prompt_history(effective);
                    self.discard_history_draft();
                    self.keep_only_photo_markers();
                    self.execute_slash_command(effective, &mut actions);
                } else if self.pending_photos.is_empty()
                    && let Some(result) =
                        memory::remember_request(&self.data_dir, &self.workspace, effective)
                {
                    if result.is_ok() {
                        self.discard_history_draft();
                        self.keep_only_photo_markers();
                    }
                    match result {
                        Ok(notice) => self.push_notice(notice, false),
                        Err(error) => self.push_notice(format!("{error:#}"), true),
                    }
                } else if self.busy {
                    self.push_notice(
                        tr("An agent turn is running. Press Esc to cancel it.", "Агент выполняет задачу. Нажмите Esc для остановки перед новым запросом."),
                        true,
                    );
                } else if self.model.trim().is_empty() {
                    self.push_notice(
                        tr(
                            "Select a model with Ctrl+P before sending a task.",
                            "Выберите модель через Ctrl+P, затем отправьте задачу.",
                        ),
                        true,
                    );
                } else {
                    let prompt = if effective.is_empty() {
                        PHOTO_PROMPT.to_string()
                    } else {
                        self.input.trim().to_string()
                    };
                    self.record_prompt_history(if effective.is_empty() {
                        PHOTO_PROMPT
                    } else {
                        effective
                    });
                    self.queue_prompt(&prompt, TurnKind::Agent, &mut actions);
                }
                actions.push(TuiAction::Redraw);
            }
            _ => {}
        }

        actions
    }

    fn insert_str(&mut self, s: &str) {
        self.input.insert_str(self.cursor, s);
        for photo in &mut self.pending_photos {
            if photo.range.start >= self.cursor {
                photo.range.start += s.len();
                photo.range.end += s.len();
            }
        }
        self.cursor += s.len();
    }

    fn erase_input(&mut self, mut range: Range<usize>) {
        if range.is_empty() {
            return;
        }
        for photo in &self.pending_photos {
            if photo.range.start < range.end && range.start < photo.range.end {
                range.start = range.start.min(photo.range.start);
                range.end = range.end.max(photo.range.end);
            }
        }
        self.pending_photos.retain_mut(|photo| {
            if photo.range.start >= range.end {
                photo.range.start -= range.len();
                photo.range.end -= range.len();
            } else if photo.range.end > range.start {
                photo.remove_snapshot();
                return false;
            }
            true
        });
        self.input.replace_range(range.clone(), "");
        self.cursor = range.start;
        self.renumber_photos();
    }

    fn renumber_photos(&mut self) {
        for (index, photo) in self.pending_photos.iter().enumerate() {
            self.input
                .replace_range(photo.range.clone(), &photo_marker(index));
        }
    }

    fn plain_draft_text(&self) -> String {
        let mut text = self.input.clone();
        for photo in self.pending_photos.iter().rev() {
            text.replace_range(photo.range.clone(), "");
        }
        text
    }

    fn keep_only_photo_markers(&mut self) {
        self.input.clear();
        for (index, photo) in self.pending_photos.iter_mut().enumerate() {
            let start = self.input.len();
            self.input.push_str(&photo_marker(index));
            photo.range = start..self.input.len();
        }
        self.cursor = self.input.len();
        self.autocomplete_idx = 0;
        self.slash_menu_dismissed = false;
    }

    fn record_prompt_history(&mut self, prompt: &str) {
        let command = prompt.split_whitespace().next();
        if !matches!(command, Some("/key" | "/memory" | "/subscriptions"))
            && self.history.last().is_none_or(|last| last != prompt)
        {
            self.history.push(prompt.to_string());
        }
    }

    fn discard_history_draft(&mut self) {
        self.history_pos = None;
        self.history_draft.clear();
        for photo in self.history_draft_photos.drain(..) {
            photo.remove_snapshot();
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_pos = match self.history_pos {
            None => {
                self.history_draft = self.input.clone();
                self.history_draft_photos = std::mem::take(&mut self.pending_photos);
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.history_pos = Some(next_pos);
        self.input = self.history[next_pos].clone();
        self.cursor = self.input.len();
        self.slash_menu_dismissed = true;
    }

    fn history_next(&mut self) {
        let Some(pos) = self.history_pos else {
            return;
        };
        if pos + 1 < self.history.len() {
            let next = pos + 1;
            self.history_pos = Some(next);
            self.input = self.history[next].clone();
            self.slash_menu_dismissed = true;
        } else {
            self.history_pos = None;
            self.input = std::mem::take(&mut self.history_draft);
            self.pending_photos = std::mem::take(&mut self.history_draft_photos);
            self.slash_menu_dismissed = false;
        }
        self.cursor = self.input.len();
    }

    fn set_dynamic_mode(&mut self, enabled: bool, actions: &mut Vec<TuiAction>) {
        let stop_turn = !enabled && self.dynamic_interaction_enabled && self.busy;
        self.dynamic_interaction_enabled = enabled;
        self.limits.dynamic_interaction_enabled = enabled;
        self.prefs.dynamic_interaction = Some(enabled);
        if enabled {
            self.push_notice(
                if self.busy {
                    "Динамический режим включится со следующего хода."
                } else {
                    "Динамический режим включён. /dinamic off — выключить."
                },
                false,
            );
        } else {
            self.last_seat = None;
            if stop_turn {
                actions.push(TuiAction::CancelRun);
                self.status_line = "Остановка хода…".into();
            }
            self.push_notice("Динамический режим выключен.", false);
        }
        if !stop_turn {
            self.persist();
        }
    }

    fn take_swarm(&mut self, kind: TurnKind) -> TurnKind {
        if kind == TurnKind::Agent
            && let Some(width) = self.pending_swarm.take()
        {
            TurnKind::Swarm(width)
        } else {
            kind
        }
    }

    fn show_subtasks(&mut self) {
        let reports: Vec<&SubtaskRecord> = if self.busy {
            self.transcript[self.turn_start_idx.min(self.transcript.len())..]
                .iter()
                .filter_map(|item| match item {
                    TranscriptItem::Subtask(record) => Some(record),
                    _ => None,
                })
                .collect()
        } else {
            self.active_chat()
                .messages
                .iter()
                .rev()
                .find(|message| !message.subtasks.is_empty())
                .map(|message| message.subtasks.iter().collect())
                .unwrap_or_default()
        };
        if reports.is_empty() {
            self.push_notice("В этом ходе пока нет подзадач.", false);
            return;
        }
        let mut lines = vec!["Подзадачи хода".to_string()];
        for task in reports {
            let number = task
                .number()
                .map_or_else(|| task.id.clone(), |n| format!("#{n}"));
            lines.push(format!(
                "{number} · {} · {}",
                crate::agent::clip_utf8(&task.title, 90),
                task.status_label()
            ));
            if !task.changed_files.is_empty() {
                lines.push(format!(
                    "  Файлы: {}",
                    crate::agent::clip_utf8(&task.changed_files.join(", "), 200)
                ));
            }
            if !task.summary.trim().is_empty() {
                lines.push(format!(
                    "  {}",
                    crate::agent::clip_utf8(task.summary.trim(), 200)
                ));
            }
        }
        self.push_notice(lines.join("\n"), false);
    }

    fn toggle_all_tools(&mut self) {
        let any_collapsed = self
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Tool(t) if !t.expanded));
        for item in &mut self.transcript {
            if let TranscriptItem::Tool(t) = item {
                t.expanded = any_collapsed;
            }
        }
    }

    fn queue_prompt(&mut self, prompt: &str, kind: TurnKind, actions: &mut Vec<TuiAction>) {
        if self.transcript.len() > self.turn_start_idx {
            let end = self.transcript.len();
            actions.push(TuiAction::CommitSlice {
                start: self.turn_start_idx,
                end,
            });
            self.turn_start_idx = end;
        }
        self.prepare_prompt_turn(prompt.to_string());
        actions.push(match kind {
            TurnKind::Auto => TuiAction::RunPrompt(prompt.to_string()),
            TurnKind::Agent => TuiAction::RunAgent(prompt.to_string()),
            TurnKind::QuickChat => TuiAction::RunQuickChat(prompt.to_string()),
            TurnKind::AdaptiveSwarm(width) => TuiAction::RunAdaptiveSwarm {
                prompt: prompt.to_string(),
                width,
            },
            TurnKind::Swarm(_) => unreachable!("swarm is armed at turn dispatch"),
        });
    }

    fn attach_photo(&mut self, source: &str) {
        let result = (|| -> Result<Attachment> {
            if self.pending_photos.len() >= 4 {
                bail!("К одному сообщению можно прикрепить до четырёх фото");
            }
            let dir = self.data_dir.canonicalize()?.join("attachments");
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e)
                    if e.kind() == io::ErrorKind::AlreadyExists
                        && dir.symlink_metadata()?.is_dir() => {}
                Err(e) => return Err(e.into()),
            }
            let photo = if source.is_empty() || source == "clipboard" {
                let scratch = dir.join(format!(".clipboard-{}", Uuid::new_v4()));
                std::fs::DirBuilder::new().mode(0o700).create(&scratch)?;
                let captured =
                    attachments::read_clipboard_image(&scratch).and_then(|from_clipboard| {
                        let path = from_clipboard
                            .image_path
                            .as_deref()
                            .context("В буфере нет фото")?;
                        snapshot_photo(path, &dir)
                    });
                let _ = std::fs::remove_dir_all(scratch);
                captured?
            } else {
                snapshot_photo(&photo_path(&self.workspace, source)?, &dir)?
            };
            let total = self
                .pending_photos
                .iter()
                .map(|p| p.attachment.bytes)
                .sum::<usize>();
            if total + photo.bytes > attachments::MAX_IMAGE_BYTES {
                if let Some(path) = &photo.image_path {
                    let _ = std::fs::remove_file(path);
                }
                bail!("Фото в одном сообщении должны занимать в сумме до 20 МиБ");
            }
            Ok(photo)
        })();
        match result {
            Ok(photo) => {
                self.discard_history_draft();
                if self.input[..self.cursor]
                    .chars()
                    .next_back()
                    .is_some_and(|c| !c.is_whitespace())
                {
                    self.insert_str(" ");
                }
                let start = self.cursor;
                self.insert_str(&photo_marker(self.pending_photos.len()));
                let index = self
                    .pending_photos
                    .partition_point(|p| p.range.start < start);
                self.pending_photos.insert(
                    index,
                    DraftPhoto {
                        attachment: photo,
                        range: start..self.cursor,
                    },
                );
                self.renumber_photos();
            }
            Err(error) => self.push_notice(format!("Фото: {error:#}"), true),
        }
    }

    fn clear_draft_photos(&mut self) {
        self.discard_history_draft();
        while let Some(photo) = self.pending_photos.pop() {
            photo.remove_snapshot();
            let cursor = self.cursor;
            let len = photo.range.len();
            self.input.replace_range(photo.range.clone(), "");
            self.cursor = if cursor >= photo.range.end {
                cursor - len
            } else {
                cursor.min(photo.range.start)
            };
        }
    }

    pub fn prepare_prompt_turn(&mut self, prompt: String) {
        self.discard_history_draft();
        self.input.clear();
        self.cursor = 0;
        self.autocomplete_idx = 0;
        self.slash_menu_dismissed = false;
        self.busy = true;
        self.anim_tick = 0;
        self.run_started_at = Some(Instant::now());
        self.scroll_from_bottom = 0;
        self.status_line = "Подготовка запроса…".into();
        self.transcript.push(TranscriptItem::User {
            text: user_transcript_text(&prompt, self.pending_photos.len()),
        });
        let chat = &mut self.saved_state.chats[self.session_idx];
        chat.updated_at = storage::epoch_now();
        if !chat.custom_title
            && is_trivial_greeting_or_generic(&chat.title)
            && let Some(smart_title) = derive_session_title(&prompt)
        {
            chat.title = smart_title;
        }
        let mut user = Message::user(prompt);
        user.media
            .extend(self.pending_photos.drain(..).filter_map(|p| {
                Some(GeneratedMedia {
                    kind: "image".into(),
                    path: p.attachment.image_path?,
                    width: p.attachment.width?,
                    height: p.attachment.height?,
                    preview_path: None,
                    frames: None,
                    fps: None,
                    seed: None,
                    steps: None,
                    elapsed_secs: None,
                })
            }));
        chat.messages.push(user);
        chat.messages.push(Message::assistant());
        self.persist();
    }

    fn set_result_verification(&mut self, mode: &str) {
        let result = (|| -> Result<String> {
            match mode {
                "" => {
                    let enabled = self
                        .limits
                        .expected_files
                        .first()
                        .map(|file| format!("файл «{}»", file.path()))
                        .unwrap_or_else(|| {
                            self.limits
                                .evidence
                                .map_or("off", |e| match e {
                                    EvidenceRequirement::Read => "read",
                                    EvidenceRequirement::Write => "write",
                                    EvidenceRequirement::Check => "check",
                                })
                                .into()
                        });
                    Ok(format!("Проверка результата: {enabled}"))
                }
                "off" => {
                    self.limits.evidence = None;
                    self.limits.expected_files.clear();
                    Ok("Обязательная проверка результата выключена.".into())
                }
                "file" => bail!("/verify file <результат> -> <эталон>"),
                mode if mode.starts_with("file ") => {
                    let (path, reference) = mode["file ".len()..]
                        .split_once(" -> ")
                        .context("/verify file <результат> -> <эталон>")?;
                    let guard = WorkspaceGuard::new(&self.workspace)?;
                    let check = FileExpectation::snapshot(&guard, path, reference)?;
                    let status =
                        format!("Проверка следующих агентных задач: файл «{}»", check.path());
                    self.limits.evidence = None;
                    self.limits.expected_files = vec![check];
                    Ok(status)
                }
                mode => {
                    let requirement = EvidenceRequirement::parse_str(mode)?;
                    self.limits.evidence = Some(requirement);
                    self.limits.expected_files.clear();
                    Ok(format!("Проверка следующих агентных задач: {mode}"))
                }
            }
        })();
        match result {
            Ok(notice) => self.push_notice(notice, false),
            Err(error) => self.push_notice(format!("{error:#}"), true),
        }
    }

    fn execute_slash_command(&mut self, raw: &str, actions: &mut Vec<TuiAction>) {
        let mut parts = raw.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let arg1 = parts.next();
        let arg2 = parts.next();
        let rest_after_cmd = raw.strip_prefix(cmd).map(str::trim).unwrap_or("");

        match cmd {
            "/attach" if rest_after_cmd == "clear" => {
                self.clear_draft_photos();
                self.push_notice("Вложения очищены", false);
            }
            "/attach" => self.attach_photo(rest_after_cmd),
            "/ask" if self.busy => {
                self.push_notice(tr("Finish the active turn before sending another prompt.", "Завершите активный ход перед новым запросом."), true);
            }
            "/ask" if rest_after_cmd.is_empty() => {
                self.push_notice(tr("Usage: /ask <question>", "Использование: /ask <вопрос>"), true);
            }
            "/ask" if self.provider != ProviderKind::LocalLlama || self.model.trim().is_empty() => {
                self.push_notice(tr("Select a local GGUF model with Ctrl+P to use /ask.", "Для /ask выберите локальную GGUF-модель через Ctrl+P."), true);
            }
            "/ask" if !self.pending_photos.is_empty() => {
                self.push_notice("Для отправки фото введите запрос без /ask или нажмите Enter.", true);
            }
            "/ask" => self.queue_prompt(rest_after_cmd, TurnKind::QuickChat, actions),
            "/help" => {
                let mut lines = format!("{}\n", tr("Terminal commands", "Команды терминального интерфейса:"));
                for d in SLASH_COMMANDS {
                    if d.args.is_empty() {
                        lines.push_str(&format!("  {:12} — {}\n", d.cmd, d.description()));
                    } else {
                        lines.push_str(&format!("  {} {} — {}\n", d.cmd, d.args, d.description()));
                    }
                }
                lines.push_str(
                    tr("Ctrl+P models · Ctrl+G themes · Ctrl+S settings · Ctrl+J newline · Ctrl+O tool details · Ctrl+T all tools · Esc cancel", "Клавиши: Ctrl+P модели (←→ вкладки, Ctrl+F ★) · Ctrl+G темы (живой предпросмотр) · Ctrl+S настройки · Ctrl+J новая строка · Ctrl+O детали инструмента · Ctrl+T все инструменты · Esc стоп"),
                );
                self.push_notice(lines, false);
            }
            "/quit" | "/exit" => {
                self.persist();
                self.should_quit = true;
                actions.push(TuiAction::Quit);
            }
            "/clear" => {
                self.transcript.clear();
                self.turn_start_idx = 0;
                self.scroll_from_bottom = 0;
                self.status_line.clear();
                actions.push(TuiAction::ClearScreen);
            }
            "/config" => {
                self.open_config_menu();
            }
            "/provider" => {
                if self.busy {
                    self.push_notice("Завершите активный ход перед сменой провайдера.", true);
                } else if arg1.is_none() {
                    self.open_provider_picker();
                } else if arg1 == Some("list") {
                    let mut out = String::from(
                        "Облачные провайдеры моделей (Hermes-style · ключ в env или приватном .env):\n",
                    );
                    for p in crate::agent::CLOUD_PROVIDERS {
                        let has_key =
                            crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)).is_some();
                        let mark = if has_key { "✓" } else { "·" };
                        let status = if has_key {
                            "ключ задан"
                        } else {
                            p.env_var
                        };
                        out.push_str(&format!(
                            "  {mark} {:11} — {:16} [{}] · {}\n",
                            p.id, p.label, status, p.description_ru
                        ));
                    }
                    out.push_str(&format!(
                        "\nOpenRouter routing: {} (`/provider routing price|throughput|latency|auto`)\n\
                         Быстрое подключение: `/key openrouter sk-or-...` затем `Ctrl+P` → API.",
                        self.prefs.openrouter_sort.label_ru()
                    ));
                    self.push_notice(out, false);
                } else if arg1 == Some("routing") {
                    let Some(mode_str) = arg2 else {
                        self.push_notice(
                            format!(
                                "OpenRouter routing: {}. Варианты: /provider routing auto|price|throughput|latency",
                                self.prefs.openrouter_sort.label_ru()
                            ),
                            false,
                        );
                        return;
                    };
                    if let Some(sort) = crate::agent::OpenRouterSort::parse(mode_str) {
                        self.prefs.openrouter_sort = sort;
                        self.persist_prefs();
                        self.push_notice(
                            format!("OpenRouter маршрутизация: {}", sort.label_ru()),
                            false,
                        );
                    } else {
                        self.push_notice(
                            "Неизвестный режим routing. Допустимы: auto, price, throughput, latency",
                            true,
                        );
                    }
                } else if let Some(id) = arg1 {
                    self.select_provider(id, arg2, actions);
                }
            }
            "/effort" => match arg1 {
                Some(raw_eff) => match self.set_active_native_effort(raw_eff) {
                    Ok(valid) => {
                        let extra = if self.busy {
                            " (применится со следующего запроса без потери сессии)"
                        } else {
                            ""
                        };
                        self.push_notice(
                            format!(
                                "Reasoning effort для `{}`: {valid}{extra}",
                                self.model
                            ),
                            false,
                        );
                    }
                    Err(msg) => self.push_notice(msg, true),
                },
                None => {
                    let caps = self.active_effort_caps();
                    if !caps.is_configurable() {
                        self.push_notice(
                            format!(
                                "Модель `{}` ({}) не поддерживает настройку reasoning effort.",
                                self.model,
                                self.provider.short_label()
                            ),
                            false,
                        );
                    } else {
                        let cur = self.active_native_effort().unwrap_or_default();
                        self.push_notice(
                            format!(
                                "Reasoning effort `{}`: {cur} · уровни: [{}] (источник: {}) · Ctrl+E — переключить на лету",
                                self.model,
                                caps.supported_levels.join(", "),
                                caps.source.label_ru()
                            ),
                            false,
                        );
                    }
                }
            },
            "/persistent" => match arg1 {
                Some(raw) => {
                    let parsed = match raw.trim().to_ascii_lowercase().as_str() {
                        "on" | "persistent" | "persist" | "1" | "true" => {
                            Some(ExecutionMode::Persistent)
                        }
                        "off" | "standard" | "std" | "0" | "false" => {
                            Some(ExecutionMode::Standard)
                        }
                        _ => None,
                    };
                    match parsed {
                        Some(mode) => {
                            self.execution_mode = mode;
                            self.prefs.execution_mode = mode;
                            self.limits.execution_mode = mode;
                            if mode.is_persistent() {
                                self.limits.max_wall_secs = 0;
                                self.limits.max_steps = 0;
                                self.limits.max_total_tool_calls = 0;
                            }
                            self.persist_prefs();
                            self.push_notice(
                                format!("Режим выполнения: {}", mode.label_ru()),
                                false,
                            );
                        }
                        None => self.push_notice(
                            "Использование: /persistent [on|off|standard|persistent]. В Persistent нет лимитов времени и селекторов длительности.",
                            true,
                        ),
                    }
                }
                None => {
                    self.push_notice(
                        format!(
                            "Режим выполнения: {} (переключить: /persistent on|off или Ctrl+S)",
                            self.execution_mode.label_ru()
                        ),
                        false,
                    );
                }
            },
            "/pause" => {
                if self.busy
                    && let Some(sig) = &self.pause_signal
                {
                    sig.request_pause();
                    self.status_line = "Запрошена пауза (сохранение чекпоинта)…".into();
                    self.push_notice(
                        "Запрошена мягкая пауза. Чекпоинт будет сохранён после текущего шага.",
                        false,
                    );
                } else {
                    self.push_notice("Нет активного выполнения для паузы.", true);
                }
            }
            "/resume-run" => {
                if self.busy {
                    self.push_notice("Сначала остановите или поставьте на паузу текущее выполнение.", true);
                } else {
                    let cp_dir = self.data_dir.join("checkpoints");
                    let target_id = if let Some(id) = arg1 {
                        Some(id.to_string())
                    } else {
                        list_task_checkpoints(&cp_dir)
                            .ok()
                            .and_then(|list| list.into_iter().next().map(|cp| cp.task_id))
                            .or_else(|| self.last_checkpoint_id.clone())
                    };
                    match target_id {
                        Some(task_id) => {
                            self.prepare_prompt_turn(format!("/resume-run {task_id}"));
                            actions.push(TuiAction::ResumeCheckpoint { task_id });
                        }
                        None => self.push_notice(
                            "Чекпоинты не найдены. Запустите задачу в режиме `/persistent on`.",
                            true,
                        ),
                    }
                }
            }
            "/device" => match arg1 {
                Some(raw_dev) => match ComputeDevice::parse_str(raw_dev) {
                    Some(dev) => {
                        self.device = dev;
                        self.prefs.device = dev;
                        self.active_compute_badge = None;
                        self.persist_prefs();
                        actions.push(TuiAction::ResetServer);
                        self.push_notice(
                            format!("Устройство вычислений: {}", dev.label_ru()),
                            false,
                        );
                    }
                    None => self.push_notice("Использование: /device [auto|cpu|gpu]", true),
                },
                None => {
                    let vram_info = match probe_gpu_vram() {
                        Ok(v) => match v.total_mib {
                            Some(tot) => format!("свободно {} / {} МиБ", v.free_mib, tot),
                            None => format!("свободно {} МиБ", v.free_mib),
                        },
                        Err(_) => "недоступен".into(),
                    };
                    let active_info = self
                        .active_compute_badge
                        .as_deref()
                        .unwrap_or("ещё не запущен");
                    self.push_notice(
                        format!(
                            "Устройство вычислений:\n  Режим: {}\n  GPU VRAM сейчас: {}\n  Активный сервер: {}\n  Переключение: /device auto | /device cpu | /device gpu",
                            self.device.label_ru(),
                            vram_info,
                            active_info,
                        ),
                        false,
                    );
                }
            },
            "/subscriptions" => {
                if self.busy {
                    self.push_notice("Сначала завершите активный запрос.",true);
                    return;
                }
                let args:Vec<String>=rest_after_cmd.split_whitespace().map(str::to_owned).collect();
                if arg1.is_none(){
                    self.push_notice("/subscriptions connect|status|models|usage|disconnect go|codex|agy\nДля Go ввод скрыт. Добавляйте --balance-off только после проверки, что Use balance выключен.\n/subscriptions run go,codex,agy задача · выбираются только перечисленные провайдеры. Для точной модели укажите id/model. Для первого входа CLI откройте kaic subscriptions в терминале.",false);
                }
                if arg1==Some("connect") && matches!(arg2,Some("go"|"opencode-go")) {
                    let off=args.get(2).is_some_and(|s|s=="--balance-off");
                    if args.len()!=2+usize::from(off){
                        self.push_notice("Используйте /subscriptions connect go без ключа в команде.",true);
                        return;
                    }
                    self.subscription_entry=Some((String::new(),off));
                    self.status_line="Личный API-ключ Go · скрытый ввод · Enter продолжить · Esc отменить".into();
                    self.push_notice("Введите ключ Go в скрытом поле. Enter для проверки и сохранения, Esc для отмены.",false);
                    return;
                }
                if arg1==Some("run") {
                    let delegate=arg2.is_some_and(|v|v.split(',').any(|p|!matches!(p.split('/').next(),Some("go"|"opencode-go"))));
                    if !self.allow_external || (self.prefs.pure_models_only && delegate) || matches!(self.routing_policy,crate::agent::RoutingPolicy::LocalOnly) {
                        self.push_notice("Передача задачи запрещена настройками /consent, /pure или локальной маршрутизацией.",true);
                        return;
                    }
                }
                actions.push(TuiAction::Subscriptions(args));
            }
            "/auth" | "/login" => {
                self.handle_auth_command(arg1, arg2, actions);
            }
            "/pure" => match arg1.map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("on" | "1" | "true") => self.set_pure_models_only(true, actions),
                Some("off" | "0" | "false") => self.set_pure_models_only(false, actions),
                None => {
                    let status = if self.prefs.pure_models_only {
                        "ВКЛ — сторонние CLI-оболочки (codex/claude/agy) скрыты и заблокированы"
                    } else {
                        "выкл — доступны чистые модели и подписки CLI"
                    };
                    self.push_notice(
                        format!("Режим только чистых моделей: {status}. Переключить: /pure on|off."),
                        false,
                    );
                }
                _ => self.push_notice("Использование: /pure [on|off]", true),
            },
            "/setup" => {
                let api_count = crate::agent::CLOUD_PROVIDERS
                    .iter()
                    .filter(|p| {
                        crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)).is_some()
                    })
                    .count();
                let mcp_count = crate::agent::McpRegistry::load(&self.data_dir.join("mcp.json"))
                    .map(|r| r.servers.len())
                    .unwrap_or(0);
                let cron_count = crate::agent::CronStore::open(&self.data_dir.join("cron"))
                    .list()
                    .map(|j| j.len())
                    .unwrap_or(0);
                let gw_count = crate::agent::GatewayConfig::load(&self.data_dir.join("gateway.json"))
                    .map(|g| g.channels.len())
                    .unwrap_or(0);
                let vertex = crate::agent::resolve_vertex_config(Some(&self.data_dir));
                self.push_notice(
                    format!(
                        "KAIC Setup · {}\n  • Прямые API: {api_count}/{}\n  • Vertex ADC: {}\n  • MCP-серверы: {mcp_count} (`/mcp`)\n  • Cron-задачи: {cron_count} (`/cron`)\n  • Каналы Gateway: {gw_count} (`/gateway`)\n  • Профили: `/profile` · Авторизация: `/auth`",
                        self.data_dir.display(),
                        crate::agent::CLOUD_PROVIDERS.len(),
                        if let Some((p, l)) = vertex {
                            format!("{p}/{l}")
                        } else {
                            "не настроен".into()
                        }
                    ),
                    false,
                );
            }
            "/profile" => {
                let base = crate::storage::kaic_data_dir().unwrap_or_else(|_| self.data_dir.clone());
                let sub = arg1.unwrap_or("list");
                let text = rest_after_cmd
                    .split_once(char::is_whitespace)
                    .map(|(_, r)| r.trim())
                    .unwrap_or("");
                match sub {
                    "list" | "ls" => match crate::profiles::list_profiles(&base) {
                        Ok(items) => {
                            let lines = items
                                .into_iter()
                                .map(|p| {
                                    let mark = if p.active { "*" } else { " " };
                                    format!(
                                        "{mark} {} (soul={} user={} mem={})",
                                        p.name,
                                        u8::from(p.has_soul),
                                        u8::from(p.has_user),
                                        u8::from(p.has_memory)
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(format!("Профили KAIC:\n{lines}"), false);
                        }
                        Err(e) => self.push_notice(format!("Ошибка профилей: {e:#}"), true),
                    },
                    "show" => {
                        let active = crate::profiles::active_profile_name(&base);
                        self.push_notice(
                            format!("Активный профиль: {active} ({})", self.data_dir.display()),
                            false,
                        );
                    }
                    "create" => {
                        let Some(name) = arg2 else {
                            self.push_notice("Использование: /profile create <name>", true);
                            return;
                        };
                        match crate::profiles::create_profile(&base, name, None) {
                            Ok(dir) => self.push_notice(
                                format!("Создан профиль `{name}` ({})", dir.display()),
                                false,
                            ),
                            Err(e) => self.push_notice(format!("Ошибка создания профиля: {e:#}"), true),
                        }
                    }
                    "use" => {
                        let Some(name) = arg2 else {
                            self.push_notice("Использование: /profile use <name>", true);
                            return;
                        };
                        match crate::profiles::use_profile(&base, name) {
                            Ok(dir) => self.push_notice(
                                format!(
                                    "Активный профиль для новых запусков: `{name}` ({})",
                                    dir.display()
                                ),
                                false,
                            ),
                            Err(e) => self.push_notice(format!("Ошибка переключения: {e:#}"), true),
                        }
                    }
                    "soul" | "user" => {
                        let fname = if sub == "soul" {
                            crate::profiles::SOUL_MD
                        } else {
                            crate::profiles::USER_MD
                        };
                        if text.is_empty() {
                            let body = crate::profiles::read_profile_markdown(&self.data_dir, fname)
                                .ok()
                                .flatten()
                                .unwrap_or_else(|| format!("{fname} пуст."));
                            self.push_notice(body, false);
                        } else {
                            match crate::profiles::write_profile_markdown(&self.data_dir, fname, text)
                            {
                                Ok(_) => self.push_notice(format!("{fname} сохранён (chmod 0600)."), false),
                                Err(e) => self.push_notice(format!("Ошибка записи {fname}: {e:#}"), true),
                            }
                        }
                    }
                    _ => self.push_notice(
                        "Использование: /profile [list|show|create <name>|use <name>|soul [text]|user [text]]",
                        true,
                    ),
                }
            }
            "/cron" => {
                let store = crate::agent::CronStore::open(&self.data_dir.join("cron"));
                match arg1.unwrap_or("list") {
                    "list" | "ls" => match store.list() {
                        Ok(jobs) if jobs.is_empty() => {
                            self.push_notice("Cron-задач нет. Пример: /cron create check \"@daily\" Проверь тесты", false);
                        }
                        Ok(jobs) => {
                            let lines = jobs
                                .into_iter()
                                .map(|j| {
                                    let st = if j.enabled { "active" } else { "paused" };
                                    format!("• {} [{st}] {} — {}", j.id, j.schedule, j.name)
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(format!("Cron-задачи:\n{lines}"), false);
                        }
                        Err(e) => self.push_notice(format!("Ошибка cron: {e:#}"), true),
                    },
                    "status" => {
                        let jobs = store.list().unwrap_or_default();
                        let active = jobs.iter().filter(|j| j.enabled).count();
                        let now = crate::storage::epoch_now().unwrap_or_default();
                        let due = store.due_jobs(now).map(|v| v.len()).unwrap_or(0);
                        self.push_notice(
                            format!("Cron: всего {}, активных {active}, готовых к запуску {due}.", jobs.len()),
                            false,
                        );
                    }
                    "create" => {
                        let after = rest_after_cmd
                            .strip_prefix("create")
                            .unwrap_or("")
                            .trim();
                        let parts: Vec<&str> = after.splitn(3, char::is_whitespace).collect();
                        if parts.len() < 3 {
                            self.push_notice(
                                "Использование: /cron create <id> <@daily|@every15m> <prompt>",
                                true,
                            );
                            return;
                        }
                        let sched = parts[1].replace("@every", "@every ").replace("  ", " ");
                        match store.create(crate::agent::CronJob {
                            id: parts[0].to_string(),
                            name: parts[0].to_string(),
                            schedule: sched.trim().to_string(),
                            prompt: parts[2].to_string(),
                            workspace: self.workspace.clone(),
                            provider: None,
                            model: None,
                            local_first: true,
                            quota_saver: true,
                            delivery: crate::agent::CronDelivery::None,
                            enabled: true,
                            created_at: 0,
                            last_run_at: None,
                            last_status: None,
                            run_count: 0,
                        }) {
                            Ok(j) => self.push_notice(
                                format!("Cron-задача `{}` ({}) создана (local-first).", j.id, j.schedule),
                                false,
                            ),
                            Err(e) => self.push_notice(format!("Ошибка cron create: {e:#}"), true),
                        }
                    }
                    "pause" | "resume" => {
                        let Some(id) = arg2 else {
                            self.push_notice("Использование: /cron pause|resume <id>", true);
                            return;
                        };
                        let enable = arg1 == Some("resume");
                        match store.set_enabled(id, enable) {
                            Ok(true) => self.push_notice(
                                format!("Cron `{id}`: {}", if enable { "возобновлён" } else { "на паузе" }),
                                false,
                            ),
                            Ok(false) => self.push_notice(format!("Cron `{id}` не найден"), true),
                            Err(e) => self.push_notice(format!("Ошибка cron: {e:#}"), true),
                        }
                    }
                    "rm" | "remove" => {
                        let Some(id) = arg2 else {
                            self.push_notice("Использование: /cron rm <id>", true);
                            return;
                        };
                        match store.remove(id) {
                            Ok(true) => self.push_notice(format!("Cron `{id}` удалён."), false),
                            Ok(false) => self.push_notice(format!("Cron `{id}` не найден"), true),
                            Err(e) => self.push_notice(format!("Ошибка cron: {e:#}"), true),
                        }
                    }
                    _ => self.push_notice(
                        "Использование: /cron [list|status|create <id> <schedule> <prompt>|pause <id>|resume <id>|rm <id>]",
                        true,
                    ),
                }
            }
            "/mcp" => {
                let path = self.data_dir.join("mcp.json");
                let mut reg = crate::agent::McpRegistry::load(&path).unwrap_or_default();
                match arg1.unwrap_or("list") {
                    "list" | "ls" => {
                        if reg.servers.is_empty() {
                            self.push_notice(
                                "MCP-серверы не настроены. Добавление: `kaic mcp add <name> --command <cmd>` или `--url <url>`. Экспорт KAIC: `kaic mcp-serve`.",
                                false,
                            );
                        } else {
                            let lines = reg
                                .servers
                                .iter()
                                .map(|s| {
                                    let st = if s.enabled { "on" } else { "off" };
                                    format!("• {} [{st}]", s.name)
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(format!("MCP-серверы:\n{lines}"), false);
                        }
                    }
                    "enable" | "disable" => {
                        let Some(name) = arg2 else {
                            self.push_notice("Использование: /mcp enable|disable <name>", true);
                            return;
                        };
                        let ok = reg.set_enabled(name, arg1 == Some("enable"));
                        let _ = reg.save(&path);
                        self.push_notice(format!("MCP `{name}`: {ok}"), !ok);
                    }
                    "rm" | "remove" => {
                        let Some(name) = arg2 else {
                            self.push_notice("Использование: /mcp rm <name>", true);
                            return;
                        };
                        let ok = reg.remove(name);
                        let _ = reg.save(&path);
                        self.push_notice(format!("Удаление MCP `{name}`: {ok}"), !ok);
                    }
                    _ => self.push_notice("Использование: /mcp [list|enable <name>|disable <name>|rm <name>]", true),
                }
            }
            "/gateway" => {
                let path = self.data_dir.join("gateway.json");
                match arg1.unwrap_or("status") {
                    "status" | "list" => {
                        let gw = crate::agent::GatewayConfig::load(&path).unwrap_or_default();
                        if gw.channels.is_empty() {
                            self.push_notice(
                                "Каналы Gateway не настроены (`kaic gateway add ...`). Сервис Artix runit: `/gateway service-script runit`.",
                                false,
                            );
                        } else {
                            let lines = gw
                                .channels
                                .iter()
                                .map(|c| format!("• {} [{}] {}", c.id, c.kind.id(), c.target))
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(format!("Каналы Gateway:\n{lines}"), false);
                        }
                    }
                    "service-script" => {
                        let init_raw = arg2.unwrap_or("runit");
                        match crate::agent::InitSystem::parse_str(init_raw) {
                            Ok(init) => {
                                let bin = std::path::PathBuf::from("kaic");
                                let script = crate::agent::render_gateway_service_script(
                                    init,
                                    &bin,
                                    "default",
                                    &self.workspace,
                                    "127.0.0.1:8787",
                                );
                                self.push_notice(script, false);
                            }
                            Err(e) => self.push_notice(format!("{e:#}"), true),
                        }
                    }
                    _ => self.push_notice(
                        "Использование: /gateway [status|service-script [runit|openrc|freebsd-rc|systemd]]",
                        true,
                    ),
                }
            },
            "/key" => {
                if arg1.and_then(crate::agent::find_cloud_provider).is_some_and(|p|p.id=="opencode-go") {
                    self.push_notice("Для Go используйте /subscriptions connect go без ключа в команде.",true);
                    return
                }
                if arg1 == Some("clear") || arg1 == Some("rm") {
                    let Some(target) = arg2 else {
                        self.push_notice("Использование: /key clear <провайдер|ENV_NAME>", true);
                        return;
                    };
                    let env_name = crate::agent::find_cloud_provider(target)
                        .map(|p| p.env_var)
                        .unwrap_or(target);
                    match crate::agent::remove_dotenv_key(&self.data_dir, env_name) {
                        Ok(true) => {
                            actions.push(TuiAction::RefreshModels);
                            self.push_notice(
                                format!("Ключ {env_name} удалён из приватного .env"),
                                false,
                            );
                        }
                        Ok(false) => {
                            self.push_notice(
                                format!("Ключ {env_name} не найден в приватном .env"),
                                false,
                            );
                        }
                        Err(e) => self.push_notice(format!("Ошибка удаления ключа: {e:#}"), true),
                    }
                } else if let (Some(target), Some(secret)) = (arg1, arg2) {
                    let preset = crate::agent::find_cloud_provider(target);
                    let env_name = preset.map(|p| p.env_var).unwrap_or(target);
                    match crate::agent::set_dotenv_key(&self.data_dir, env_name, secret) {
                        Ok(()) => {
                            if let Some(p) = preset {
                                if self.standalone && (self.provider != p.provider_kind || self.endpoint != p.base_url) {
                                    self.model.clear();
                                }
                                self.provider = p.provider_kind;
                                self.endpoint = p.base_url.to_string();
                                self.persist();
                            }
                            actions.push(TuiAction::RefreshModels);
                            self.push_notice(
                                format!(
                                    "Ключ {env_name} сохранён в приватный .env (chmod 0600). Для сетевых запросов включите /consent on."
                                ),
                                false,
                            );
                        }
                        Err(e) => {
                            self.push_notice(format!("Не удалось сохранить ключ: {e:#}"), true);
                        }
                    }
                } else {
                    self.push_notice(
                        "Использование: /key <openrouter|openai|anthropic|gemini|deepseek|xai|groq|mistral|...> <ключ> (или `/key clear <провайдер>`)",
                        true,
                    );
                }
            }
            "/model" => {
                if !rest_after_cmd.is_empty() {
                    let needle_raw = rest_after_cmd.trim();
                    let needle_low = needle_raw.to_lowercase();
                    let (options, _) = self.build_model_options();
                    let matched = options
                        .iter()
                        .find(|o| {
                            o.provider == self.provider
                                && (o.model.eq_ignore_ascii_case(needle_raw)
                                    || o.title.eq_ignore_ascii_case(needle_raw))
                        })
                        .or_else(|| {
                            options.iter().find(|o| {
                                (o.show_in_all
                                    || matches!(
                                        o.provider,
                                        ProviderKind::CodexCli
                                            | ProviderKind::ClaudeCli
                                            | ProviderKind::AgyCli
                                            | ProviderKind::LocalLlama
                                    ))
                                    && (o.model.eq_ignore_ascii_case(needle_raw)
                                        || o.title.eq_ignore_ascii_case(needle_raw))
                            })
                        })
                        .or_else(|| {
                            let subs: Vec<&ModelOption> = options
                                .iter()
                                .filter(|o| {
                                    o.show_in_all
                                        && (o.model.to_lowercase().contains(&needle_low)
                                            || o.title.to_lowercase().contains(&needle_low))
                                })
                                .collect();
                            subs.iter()
                                .find(|o| o.provider == self.provider)
                                .copied()
                                .or_else(|| subs.first().copied())
                        })
                        .cloned();

                    if let Some(opt) = matched {
                        if self.standalone && opt.provider != self.provider {
                            self.endpoint.clear();
                        }
                        if let Some(endpoint) = &opt.endpoint {
                            self.endpoint = endpoint.clone();
                        }
                        self.provider = opt.provider;
                        self.model = opt.model.clone();
                        self.active_compute_badge = None;
                        self.sync_local_context_from_profile();
                        if self.endpoint.is_empty() && opt.provider == ProviderKind::OllamaLocal {
                            self.endpoint = "http://127.0.0.1:11434".into();
                        }
                        self.persist();
                        let notice = if opt.title == opt.model {
                            format!("Активна модель: {} ({})", opt.model, opt.badge_ru)
                        } else {
                            format!(
                                "Активна модель: {} [{}] ({})",
                                opt.title, opt.model, opt.badge_ru
                            )
                        };
                        self.push_notice(notice, false);
                    } else {
                        let m = needle_raw.to_string();
                        self.model = m.clone();
                        self.active_compute_badge = None;
                        self.sync_local_context_from_profile();
                        if !self
                            .prefs
                            .custom_models
                            .iter()
                            .any(|c| c.provider == self.provider && c.model == m)
                        {
                            self.prefs.custom_models.push(FavoriteModel {
                                provider: self.provider,
                                model: m,
                            });
                        }
                        self.persist();
                        self.push_notice(format!("Модель установлена: {}", self.model), false);
                    }
                } else {
                    self.open_model_picker();
                    actions.push(TuiAction::RefreshModels);
                }
            }
            "/theme" => match arg1 {
                Some(raw_theme) => match TuiTheme::parse_str(raw_theme) {
                    Some(t) => {
                        let was_empty = self.transcript.is_empty();
                        self.theme = t;
                        self.persist_prefs();
                        if was_empty {
                            actions.push(TuiAction::ClearScreen);
                        }
                        self.push_notice(format!("Активна тема: {}", t.label_ru()), false);
                    }
                    None => {
                        let names: Vec<&str> = TuiTheme::ALL.iter().map(|t| t.id()).collect();
                        self.push_notice(
                            format!(
                                "Неизвестная тема. Доступны: {} (или введите `/theme` для меню)",
                                names.join(", ")
                            ),
                            true,
                        );
                    }
                },
                None => {
                    self.open_theme_picker();
                }
            },
            "/logo" => match arg1 {
                Some(raw_mode) => match LogoMode::parse_str(raw_mode) {
                    Some(lm) => {
                        self.prefs.logo_mode = lm;
                        self.persist_prefs();
                        if self.transcript.is_empty() {
                            actions.push(TuiAction::ClearScreen);
                        }
                        self.push_notice(format!("Режим логотипа: {}", lm.label_ru()), false);
                    }
                    None => self.push_notice(
                        "Использование: /logo [auto|kitty|iterm2|halfblock|mono|compact|off]",
                        true,
                    ),
                },
                None => {
                    self.push_notice(
                        format!(
                            "Текущий режим логотипа: {} (доступны: auto, kitty, iterm2, halfblock, mono, compact, off)",
                            self.prefs.logo_mode.label_ru()
                        ),
                        false,
                    );
                }
            },
            "/density" => match arg1 {
                Some(raw_d) => match DensityMode::parse_str(raw_d) {
                    Some(d) => {
                        self.density = d;
                        self.persist_prefs();
                        self.push_notice(format!("Плотность вывода: {}", d.label_ru()), false);
                    }
                    None => self.push_notice("Использование: /density [comfortable|compact]", true),
                },
                None => {
                    self.density = self.density.toggle();
                    self.persist_prefs();
                    self.push_notice(
                        format!("Плотность вывода переключена: {}", self.density.label_ru()),
                        false,
                    );
                }
            },
            "/system" => {
                if rest_after_cmd.is_empty() {
                    let cur = self.active_chat().options.system_prompt.trim().to_string();
                    if cur.is_empty() {
                        self.push_notice(
                            "Системный промпт не задан. Пример: /system Отвечай кратко, код только на Rust.",
                            false,
                        );
                    } else {
                        self.push_notice(format!("Текущий системный промпт:\n{cur}"), false);
                    }
                } else if rest_after_cmd.eq_ignore_ascii_case("clear") {
                    self.active_chat_mut().options.system_prompt.clear();
                    self.persist();
                    self.push_notice("Системный промпт сессии очищен.", false);
                } else {
                    self.active_chat_mut().options.system_prompt = rest_after_cmd.to_string();
                    self.persist();
                    self.push_notice(
                        format!(
                            "Системный промпт сохранён ({} симв.).",
                            rest_after_cmd.chars().count()
                        ),
                        false,
                    );
                }
            }
            "/context" => match arg1 {
                Some(raw_ctx) => match parse_context_tokens(raw_ctx) {
                    Some(tokens) => {
                        self.limits.max_context_tokens = tokens;
                        self.persist();
                        self.push_notice(
                            format!("Окно контекста установлено: {tokens} ток."),
                            false,
                        );
                    }
                    None => self.push_notice(
                        "Укажите размер окна от 1024 до 1048576 (например: /context 32k)",
                        true,
                    ),
                },
                None => self.push_notice(
                    format!(
                        "Текущее окно контекста: {} ток. (пример: /context 32k)",
                        self.limits.max_context_tokens
                    ),
                    false,
                ),
            },
            "/status" => {
                let sys_len = self
                    .active_chat()
                    .options
                    .system_prompt
                    .trim()
                    .chars()
                    .count();
                let ctx_info = match self.context_metrics {
                    Some(m) => format!(
                        "{} / {} ток. ({}%, сжатий: {})",
                        m.used_tokens, m.context_limit, m.utilization_pct, m.compactions
                    ),
                    None => format!("лимит {} ток.", self.limits.max_context_tokens),
                };
                let report = format!(
                    "Сводка сессии «{}» (#{}):\n  Провайдер / модель: {} / {}\n  Устройство: {} (активно: {})\n  Режим / роутинг: {} · {}\n  Endpoint: {}\n  Каталог: {}\n  Политики: files={} · exec={}\n  Контекст: {}\n  Тема / логотип / плотность: {} · {} · {}\n  Системный промпт: {} симв. · Скиллы: {} · Избранных моделей: {}\n  Динамический режим: {}",
                    normalize_session_title(self.active_chat()),
                    short_uuid(self.active_chat().id),
                    self.provider.label_ru(),
                    self.model,
                    self.device.label_ru(),
                    self.active_compute_badge
                        .as_deref()
                        .unwrap_or("ещё не запущен"),
                    self.workflow_mode.label_ru(),
                    self.routing_policy.label_ru(),
                    if self.endpoint.is_empty() {
                        "(по умолчанию)"
                    } else {
                        &self.endpoint
                    },
                    self.workspace.display(),
                    self.policy.label_en(),
                    self.exec_policy.label_en(),
                    ctx_info,
                    self.theme.label_ru(),
                    self.prefs.logo_mode.label_ru(),
                    self.density.label_ru(),
                    sys_len,
                    self.active_skills.len(),
                    self.prefs.favorites.len(),
                    if self.dynamic_interaction_enabled {
                        "ВКЛЮЧЁН"
                    } else {
                        "выключен"
                    },
                );
                self.push_notice(report, false);
            }
            "/export" => {
                let rel = arg1.unwrap_or("kaic-session.md");
                match self.export_session_markdown(rel) {
                    Ok(saved) => self
                        .push_notice(format!("Диалог экспортирован в {}", saved.display()), false),
                    Err(e) => self.push_notice(format!("Ошибка экспорта: {e:#}"), true),
                }
            }
            "/endpoint" => {
                if let Some(url) = arg1 {
                    self.endpoint = url.to_string();
                    self.persist();
                    self.push_notice(format!("Адрес сервера: {}", self.endpoint), false);
                } else {
                    self.push_notice(
                        format!(
                            "Текущий адрес сервера: {}",
                            if self.endpoint.is_empty() {
                                "(по умолчанию для провайдера)"
                            } else {
                                &self.endpoint
                            }
                        ),
                        false,
                    );
                }
            }
            "/yolo" | "/unrestricted" => {
                self.policy = AgentPolicy::FullAccess;
                self.exec_policy = ExecPolicy::Unrestricted;
                self.limits.max_steps = 0;
                self.limits.max_wall_secs = 0;
                self.limits.max_total_tool_calls = 0;
                self.prefs.explicit_mode_saved = true;
                self.persist();
                self.push_notice(
                    "Включён режим БЕЗ ОГРАНИЧЕНИЙ: файлы = full-access, команды = unrestricted (любые программы/шеллы без подтверждения), шаги = ∞, время = ∞.",
                    false,
                );
            }
            "/mode" => match arg1.map(|s| s.to_ascii_lowercase()).as_deref() {
                Some("safe" | "readonly" | "read-only") => {
                    self.policy = AgentPolicy::ReadOnly;
                    self.exec_policy = ExecPolicy::SafeInspectOnly;
                    self.prefs.explicit_mode_saved = true;
                    self.persist();
                    self.push_notice(
                        "Режим `safe`: только чтение файлов и безопасный осмотр.",
                        false,
                    );
                }
                Some("standard" | "default" | "normal") => {
                    self.policy = AgentPolicy::WorkspaceWrite;
                    self.exec_policy = ExecPolicy::ConfirmUserCode;
                    self.limits.max_steps = 0;
                    self.limits.max_wall_secs = 0;
                    self.limits.max_total_tool_calls = 0;
                    self.prefs.explicit_mode_saved = true;
                    self.persist();
                    self.push_notice(
                        "Режим `standard`: запись в рабочую область + подтверждение запуска кода + ∞ шагов.",
                        false,
                    );
                }
                Some("auto" | "build" | "builds") => {
                    self.policy = AgentPolicy::WorkspaceWrite;
                    self.exec_policy = ExecPolicy::AllowWorkspaceBuilds;
                    self.limits.max_steps = 0;
                    self.limits.max_wall_secs = 0;
                    self.limits.max_total_tool_calls = 0;
                    self.prefs.explicit_mode_saved = true;
                    self.persist();
                    self.push_notice(
                        "Режим `auto`: запись в рабочую область + авто-сборка/тесты без запросов + ∞ шагов.",
                        false,
                    );
                }
                Some("unrestricted" | "full" | "yolo" | "max") => {
                    self.policy = AgentPolicy::FullAccess;
                    self.exec_policy = ExecPolicy::Unrestricted;
                    self.limits.max_steps = 0;
                    self.limits.max_wall_secs = 0;
                    self.limits.max_total_tool_calls = 0;
                    self.prefs.explicit_mode_saved = true;
                    self.persist();
                    self.push_notice(
                        "Режим `unrestricted` (/yolo): полный доступ к файлам, любые команды и шеллы без подтверждения, ∞ шагов и ∞ времени.",
                        false,
                    );
                }
                _ => {
                    let steps_lbl = if self.limits.max_steps == 0 {
                        "∞ (без лимита)".to_string()
                    } else {
                        format!("{}", self.limits.max_steps)
                    };
                    self.push_notice(
                        format!(
                            "Текущий режим: files={} · exec={} · шаги={steps_lbl}\n\
                             Доступные профили `/mode`:\n  \
                             • `/mode safe`         — только чтение + безопасный осмотр\n  \
                             • `/mode standard`     — запись в проект + запуск кода с подтверждением + ∞ шагов\n  \
                             • `/mode auto`         — запись в проект + авто-сборки без запросов + ∞ шагов\n  \
                             • `/mode unrestricted` — БЕЗ ОГРАНИЧЕНИЙ (full-access + любые команды/шеллы + ∞ шагов, синоним `/yolo`)",
                            self.policy.label_en(),
                            self.exec_policy.label_en(),
                        ),
                        false,
                    );
                }
            },
            "/policy" => match arg1 {
                Some(raw_pol) => match AgentPolicy::parse_str(raw_pol) {
                    Ok(p) => {
                        self.policy = p;
                        self.prefs.explicit_mode_saved = true;
                        self.persist();
                        self.push_notice(format!("Файловая политика: {}", p.label_en()), false);
                    }
                    Err(e) => self.push_notice(format!("{e}"), true),
                },
                None => self.push_notice(
                    format!("Файловая политика: {}", self.policy.label_en()),
                    false,
                ),
            },
            "/exec" => match arg1 {
                Some(raw_ep) => {
                    if let Some(mode) = ExecutionMode::parse_str(raw_ep) {
                        self.execution_mode = mode;
                        self.prefs.execution_mode = mode;
                        self.limits.execution_mode = mode;
                        if mode.is_persistent() {
                            self.limits.max_wall_secs = 0;
                            self.limits.max_steps = 0;
                            self.limits.max_total_tool_calls = 0;
                        }
                        self.persist_prefs();
                        self.push_notice(
                            format!("Режим выполнения: {}", mode.label_ru()),
                            false,
                        );
                    } else {
                        match ExecPolicy::parse_str(raw_ep) {
                            Ok(ep) => {
                                self.exec_policy = ep;
                                self.prefs.explicit_mode_saved = true;
                                self.persist();
                                self.push_notice(
                                    format!("Политика запуска кода: {}", ep.label_en()),
                                    false,
                                );
                            }
                            Err(e) => self.push_notice(format!("{e}"), true),
                        }
                    }
                }
                None => self.push_notice(
                    format!(
                        "Политика запуска кода: {} · Режим выполнения: {}",
                        self.exec_policy.label_en(),
                        self.execution_mode.label_ru()
                    ),
                    false,
                ),
            },
            "/consent" => match arg1 {
                Some("on") | Some("true") => {
                    self.allow_external = true;
                    self.prefs.allow_external = Some(true);
                    self.persist_prefs();
                    self.persist();
                    actions.push(TuiAction::RefreshModels);
                    self.push_notice(
                        "Разрешение на передачу контекста внешнему провайдеру включено.",
                        false,
                    );
                }
                Some("off") | Some("false") => {
                    self.allow_external = false;
                    self.prefs.allow_external = Some(false);
                    self.persist_prefs();
                    self.persist();
                    self.push_notice(
                        "Разрешение на передачу контекста внешнему провайдеру отключено.",
                        false,
                    );
                }
                _ => self.push_notice(
                    format!(
                        "Передача внешнему провайдеру: {}",
                        if self.allow_external {
                            "разрешена"
                        } else {
                            "запрещена"
                        }
                    ),
                    false,
                ),
            },
            "/agents" => self.show_subtasks(),
            "/swarm" => {
                if self.busy {
                    self.push_notice("Дождитесь завершения текущего хода или нажмите Esc.", true);
                } else if rest_after_cmd == "off" {
                    self.pending_swarm = None;
                    self.push_notice("Swarm выключен.", false);
                } else if rest_after_cmd == "status" {
                    match &self.last_swarm_snapshot {
                        Some(snap) => {
                            let done_cnt = snap
                                .workers
                                .iter()
                                .filter(|w| w.status == crate::agent::SwarmWorkerStatus::Done)
                                .count();
                            let ver = snap
                                .verification
                                .map_or("в процессе", |v| v.label_ru());
                            self.push_notice(
                                format!(
                                    "Swarm {}: волна {}/{}, готово {}/{}, конфликты={}, статус={ver}, сэкономлено_ток≈{}",
                                    snap.session_id,
                                    snap.wave_current,
                                    snap.wave_total,
                                    done_cnt,
                                    snap.workers.len(),
                                    snap.conflicts.len(),
                                    snap.tokens_saved_est
                                ),
                                false,
                            );
                        }
                        None => self.push_notice("Swarm ещё не запускался в этой сессии.", false),
                    }
                } else if let Some(eff_rest) = rest_after_cmd.strip_prefix("effort")
                    && (eff_rest.is_empty() || eff_rest.starts_with(char::is_whitespace))
                {
                    let mut parts = eff_rest.split_whitespace();
                    match (parts.next(), parts.next()) {
                        (None, None) => {
                            if self.swarm_role_efforts.is_empty() {
                                self.push_notice(
                                    "Персональные уровни effort для ролей Swarm не заданы. Пример: /swarm effort implementer high",
                                    false,
                                );
                            } else {
                                let list = self
                                    .swarm_role_efforts
                                    .iter()
                                    .map(|(r, l)| format!("{r}={l}"))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                self.push_notice(
                                    format!("Уровни effort ролей Swarm: {list}"),
                                    false,
                                );
                            }
                        }
                        (Some(role), Some("clear" | "off" | "reset")) => {
                            self.swarm_role_efforts.remove(role);
                            self.push_notice(
                                format!("Уровень effort для роли `{role}` сброшен."),
                                false,
                            );
                        }
                        (Some(role), Some(level)) => {
                            let caps = self.active_effort_caps();
                            if !caps.is_configurable() {
                                self.push_notice(
                                    format!(
                                        "Модель `{}` не поддерживает настройку reasoning effort для роли `{role}`.",
                                        self.model
                                    ),
                                    true,
                                );
                            } else if let Some(valid) = caps.validate(level) {
                                self.swarm_role_efforts
                                    .insert(role.to_string(), valid.clone());
                                self.push_notice(
                                    format!("Swarm роль `{role}`: reasoning effort = {valid}"),
                                    false,
                                );
                            } else {
                                self.push_notice(
                                    format!(
                                        "Уровень `{level}` не поддерживается `{}` (доступно: {}).",
                                        self.model,
                                        caps.supported_levels.join(", ")
                                    ),
                                    true,
                                );
                            }
                        }
                        _ => self.push_notice(
                            "Использование: /swarm effort <role> <native_level|clear>",
                            true,
                        ),
                    }
                } else if let Some(plan_task) = rest_after_cmd.strip_prefix("plan")
                    && (plan_task.is_empty() || plan_task.starts_with(char::is_whitespace))
                {
                    let task_txt = plan_task.trim();
                    if task_txt.is_empty() {
                        self.push_notice("Использование: /swarm plan <описание задачи>", true);
                    } else {
                        let intel = WorkspaceGuard::new(&self.workspace)
                            .ok()
                            .and_then(|g| ProjectIntelligenceIndex::load_or_build(&g, None).ok());
                        let profile = analyze_task_profile(
                            task_txt,
                            intel.as_ref(),
                            matches!(
                                self.provider,
                                ProviderKind::LocalLlama | ProviderKind::OllamaLocal
                            ),
                        );
                        let candidates = vec![crate::agent::ModelCandidate {
                            provider: self.provider,
                            model_id: if self.model.is_empty() {
                                "active".into()
                            } else {
                                self.model.clone()
                            },
                            is_local: matches!(
                                self.provider,
                                ProviderKind::LocalLlama | ProviderKind::OllamaLocal
                            ),
                            context_window_tokens: self.limits.max_context_tokens,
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
                        }];
                        let plan = plan_adaptive_execution(
                            task_txt,
                            &profile,
                            intel.as_ref(),
                            &candidates,
                            self.routing_policy,
                        );
                        let mut lines = vec![format!(
                            "DAG-план Swarm ({}): {}",
                            plan.assignments.len(),
                            plan.rationale_ru
                        )];
                        for a in &plan.assignments {
                            lines.push(format!(
                                "- [{}] {} · модель={} · deps={:?} · paths={:?}",
                                a.role.label(),
                                a.title,
                                a.assigned_model,
                                a.depends_on,
                                a.owned_paths
                            ));
                        }
                        self.push_notice(lines.join("\n"), false);
                    }
                } else if let Some(width @ 2..=crate::agent::MAX_AGENT_SEATS) =
                    if rest_after_cmd.is_empty() {
                        Some(crate::agent::MAX_AGENT_SEATS)
                    } else {
                        rest_after_cmd.parse::<usize>().ok()
                    }
                {
                    self.pending_swarm = Some(width);
                    self.push_notice(format!("Swarm: {width} агента на следующую задачу."), false);
                } else if rest_after_cmd.parse::<usize>().is_ok() {
                    self.push_notice(
                        "Использование: /swarm [2–4|off|plan <задача>|status|<задача>]",
                        true,
                    );
                } else {
                    self.record_prompt_history(raw.trim());
                    self.queue_prompt(rest_after_cmd, TurnKind::AdaptiveSwarm(3), actions);
                }
            }
            "/quota" => match arg1 {
                Some("reset") => {
                    self.quota_ledger.reset_session();
                    let _ = self.quota_ledger.save(&self.data_dir);
                    self.push_notice("Счётчик экономии квот для текущей сессии сброшен.", false);
                }
                Some(mode_raw) => match QuotaSaverMode::from_str_lossy(mode_raw) {
                    Some(mode) => {
                        self.prefs.quota_saver_mode = mode;
                        self.persist_prefs();
                        self.push_notice(
                            format!("Режим Quota-Saver: {}", mode.label_ru()),
                            false,
                        );
                    }
                    None => self.push_notice(
                        "Использование: /quota [off|balanced|aggressive|reset]",
                        true,
                    ),
                },
                None => {
                    let saved_tok = self.quota_ledger.session_total_saved_tokens();
                    let usd = self.quota_ledger.estimated_usd_saved();
                    let total_usd = self.quota_ledger.estimated_lifetime_usd_saved();
                    let pct = self.quota_ledger.session_savings_pct(
                        self.context_metrics
                            .map_or(0, |m| m.used_tokens as u64),
                    );
                    self.push_notice(
                        format!(
                            "Quota-Saver [{}]: в сессии сэкономлено ~{} ток. (-{}%, scout={}, ctx={}, est. ${:.4}) · пропущено облачных ходов={} · шаги local/cloud={}/{} · всего за время работы: ~{} ток. (est. ${:.4})",
                            self.prefs.quota_saver_mode.label_ru(),
                            saved_tok,
                            pct,
                            self.quota_ledger.session_tokens_saved_scout,
                            self.quota_ledger.session_tokens_saved_context,
                            usd,
                            self.quota_ledger.session_cloud_calls_avoided,
                            self.quota_ledger.session_local_steps,
                            self.quota_ledger.session_cloud_steps,
                            self.quota_ledger.lifetime_tokens_saved,
                            total_usd
                        ),
                        false,
                    );
                }
            }
            "/arena" => {
                if self.busy {
                    self.push_notice("Дождитесь завершения текущего хода или нажмите Esc.", true);
                } else if arg1 == Some("apply") {
                    let Some(target) = arg2 else {
                        self.push_notice("Использование: /arena apply <candidate_id|индекс>", true);
                        return;
                    };
                    let Some(report) = &self.last_arena_report else {
                        self.push_notice("Сначала запустите `/arena <задача>`.", true);
                        return;
                    };
                    let chosen = target
                        .parse::<usize>()
                        .ok()
                        .and_then(|idx| idx.checked_sub(1).and_then(|i| report.candidates.get(i)))
                        .or_else(|| {
                            report
                                .candidates
                                .iter()
                                .find(|c| c.candidate_id == target || c.label.eq_ignore_ascii_case(target))
                        });
                    let Some(outcome) = chosen else {
                        self.push_notice(format!("Кандидат «{target}» не найден в последнем отчёте Арены."), true);
                        return;
                    };
                    let tx_dir = self
                        .limits
                        .tx_journal_dir
                        .clone()
                        .unwrap_or_else(|| self.data_dir.join("tx-journal"));
                    match apply_arena_candidate(&self.workspace, &tx_dir, outcome) {
                        Ok(files) => self.push_notice(
                            format!(
                                "Патч кандидата «{}» применён ({} файл.: {}). Откатить можно командой `/undo`.",
                                outcome.label,
                                files.len(),
                                files.join(", ")
                            ),
                            false,
                        ),
                        Err(e) => self.push_notice(format!("Ошибка /arena apply: {e:#}"), true),
                    }
                } else if rest_after_cmd.is_empty() {
                    self.push_notice(
                        "Использование: /arena [<модель1,модель2> :: ]<задача>  или  /arena apply <id>",
                        true,
                    );
                } else {
                    let specs = self.build_arena_specs_from_arg(rest_after_cmd);
                    match specs {
                        Ok((task_txt, cand_specs, check_cmd)) => {
                            if self.transcript.len() > self.turn_start_idx {
                                let end = self.transcript.len();
                                actions.push(TuiAction::CommitSlice {
                                    start: self.turn_start_idx,
                                    end,
                                });
                                self.turn_start_idx = end;
                            }
                            self.prepare_prompt_turn(format!("/arena {rest_after_cmd}"));
                            actions.push(TuiAction::RunArena {
                                task: task_txt,
                                specs: cand_specs,
                                check_command: check_cmd,
                            });
                        }
                        Err(e) => self.push_notice(format!("{e:#}"), true),
                    }
                }
            }
            "/memory" => match memory::command(&self.data_dir, &self.workspace, rest_after_cmd) {
                Ok(notice) => self.push_notice(&notice, false),
                Err(error) => self.push_notice(&format!("{error:#}"), true),
            },
            "/verify" => {
                if arg1 == Some("status") {
                    match &self.last_telemetry {
                        Some(t) => {
                            let ev = VerificationEvidence {
                                compiled: None,
                                tests_passed: usize::from(t.tool_calls_succeeded > 0 && t.verified_on_step_limit),
                                tests_failed: usize::from(t.tool_calls_failed > 0),
                                static_analysis_clean: None,
                                lsp_errors: 0,
                                differential_match: None,
                                perf_baseline_ms: None,
                                perf_measured_ms: None,
                                perf_regression_pct: None,
                                review_approved: None,
                                blocked_by_policy: t.completion_outcome == crate::agent::CompletionOutcome::Blocked,
                                evidence_log: vec![format!(
                                    "outcome={}, tools={}/{}",
                                    t.completion_outcome.label_ru(),
                                    t.tool_calls_succeeded,
                                    t.tool_calls_total
                                )],
                            };
                            let crit = AcceptanceCriteria {
                                require_compile: false,
                                require_tests: true,
                                ..AcceptanceCriteria::default()
                            };
                            let v = evaluate_verification(!ev.blocked_by_policy, &crit, &ev);
                            self.push_notice(v.summary_ru, false);
                        }
                        None => self.push_notice("Нет завершённого запуска для проверки статуса верификации.", false),
                    }
                } else {
                    self.set_result_verification(rest_after_cmd);
                }
            }
            "/dinamic" | "/dynamic" | "/dinamyc" => match (arg1, arg2) {
                (Some("on"), None) => self.set_dynamic_mode(true, actions),
                (Some("off" | "stop"), None) => self.set_dynamic_mode(false, actions),
                (None, None) => self.set_dynamic_mode(!self.dynamic_interaction_enabled, actions),
                (Some("dry" | "dry-run"), Some("on" | "1" | "true")) => {
                    self.limits.dynamic_dry_run = true;
                    self.push_notice(
                        "Dynamic dry-run ВКЛЮЧЁН: os_input строит превью без физического ввода.",
                        false,
                    );
                }
                (Some("dry" | "dry-run"), Some("off" | "0" | "false")) => {
                    self.limits.dynamic_dry_run = false;
                    self.push_notice("Dynamic dry-run ВЫКЛЮЧЕН.", false);
                }
                (Some("dry" | "dry-run"), None) => {
                    self.limits.dynamic_dry_run = !self.limits.dynamic_dry_run;
                    self.push_notice(
                        format!(
                            "Dynamic dry-run: {}.",
                            if self.limits.dynamic_dry_run {
                                "ВКЛЮЧЁН"
                            } else {
                                "ВЫКЛЮЧЁН"
                            }
                        ),
                        false,
                    );
                }
                (Some("guard"), Some(val)) => {
                    match crate::agent::DynamicGuardMode::parse_str(val) {
                        Ok(mode) => {
                            self.limits.dynamic_guard = mode;
                            self.push_notice(
                                format!("Dynamic guard: {} — {}.", mode.id(), mode.label_ru()),
                                false,
                            );
                        }
                        Err(e) => self.push_notice(format!("{e:#}"), true),
                    }
                }
                (Some("doctor"), None) => {
                    let rep = crate::agent::run_desktop_doctor();
                    let mut msg = format!(
                        "Dynamic Doctor: {} · {}x{} · uinput={} · grim={}({}) · clipboard={} · AT-SPI2={} · takeover={} · окон={}",
                        rep.compositor,
                        rep.screen_w,
                        rep.screen_h,
                        if rep.uinput_writable { "ok" } else { "no" },
                        if rep.grim_available { "ok" } else { "no" },
                        rep.grim_capture_ms
                            .map(|ms| format!("{ms}ms"))
                            .unwrap_or_else(|| "n/a".into()),
                        rep.clipboard_backend.as_deref().unwrap_or("no"),
                        if rep.atspi_available { "ok" } else { "no" },
                        rep.physical_takeover_monitor,
                        rep.open_windows
                    );
                    if !rep.setup_hints.is_empty() {
                        msg.push_str(&format!("\n! {}", rep.setup_hints.join(" | ")));
                    }
                    self.push_notice(msg, false);
                }
                (Some("workflows"), None) => {
                    let items = crate::agent::dynamic_desktop::list_workflows(&self.data_dir);
                    if items.is_empty() {
                        self.push_notice("Сохранённых сценариев рабочего стола нет.", false);
                    } else {
                        let list = items
                            .iter()
                            .map(|w| format!("• {} — {} ({} шагов)", w.id, w.name, w.steps.len()))
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push_notice(format!("Сценарии Dynamic Mode:\n{list}"), false);
                    }
                }
                (Some("status"), None) => {
                    let input = if crate::agent::uinput_linux::is_uinput_writable() {
                        "доступен"
                    } else {
                        "недоступен"
                    };
                    let screen = if find_in_path("grim").is_some() {
                        "найден"
                    } else {
                        "не найден"
                    };
                    self.push_notice(
                        format!(
                            "Динамический режим: {} · dry-run={} · guard={} · /dev/uinput {input} · grim {screen}. Esc — отменить ход.",
                            if self.dynamic_interaction_enabled {
                                "включён"
                            } else {
                                "выключен"
                            },
                            if self.limits.dynamic_dry_run { "on" } else { "off" },
                            self.limits.dynamic_guard.id()
                        ),
                        false,
                    );
                }
                _ => self.push_notice(
                    "Использование: /dynamic [on|off|status|dry-run [on|off]|guard strict|balanced|off|doctor|workflows]",
                    true,
                ),
            },
            "/toggle" => match arg1 {
                Some("all") => self.toggle_all_tools(),
                _ => {
                    if let Some(TranscriptItem::Tool(entry)) = self
                        .transcript
                        .iter_mut()
                        .rev()
                        .find(|i| matches!(i, TranscriptItem::Tool(_)))
                    {
                        entry.expanded = !entry.expanded;
                    } else {
                        self.push_notice("В текущей сессии ещё нет вызовов инструментов.", false);
                    }
                }
            },
            "/budget" => match (arg1, arg2) {
                (Some("unlimited" | "inf" | "off" | "0" | "none"), _) => {
                    self.limits.max_steps = 0;
                    self.limits.max_wall_secs = 0;
                    self.limits.max_total_tool_calls = 0;
                    self.persist();
                    self.push_notice(
                        "Все лимиты сняты: шаги = ∞, время = ∞, вызовы инструментов = ∞.",
                        false,
                    );
                }
                (Some("steps"), Some("0" | "unlimited" | "inf" | "off")) => {
                    self.limits.max_steps = 0;
                    self.limits.max_total_tool_calls = 0;
                    self.persist();
                    self.push_notice("Лимит шагов снят: ∞ шагов.", false);
                }
                (Some("steps"), Some(n)) => match n.parse::<usize>() {
                    Ok(v) if (1..=100_000).contains(&v) => {
                        self.limits.max_steps = v;
                        self.limits.max_total_tool_calls = 0;
                        self.persist();
                        self.push_notice(format!("Лимит шагов: {v}"), false);
                    }
                    _ => self.push_notice(
                        "Укажите число шагов (например 32, 200) или `0` / `unlimited` для режима без лимита",
                        true,
                    ),
                },
                (Some("wall"), Some("0" | "unlimited" | "inf" | "off")) => {
                    self.limits.max_wall_secs = 0;
                    self.persist();
                    self.push_notice("Лимит времени снят: ∞.", false);
                }
                (Some("wall"), Some(n)) => match n.parse::<u64>() {
                    Ok(v) if (5..=86_400).contains(&v) => {
                        self.limits.max_wall_secs = v;
                        self.persist();
                        self.push_notice(format!("Лимит времени: {v} с"), false);
                    }
                    _ => self.push_notice(
                        "Укажите время в секундах (5..86400) или `0` / `unlimited`",
                        true,
                    ),
                },
                _ => {
                    let s_lbl = if self.limits.max_steps == 0 {
                        "∞ (без лимита)".to_string()
                    } else {
                        format!("{}", self.limits.max_steps)
                    };
                    let w_lbl = if self.limits.max_wall_secs == 0 {
                        "∞ (без лимита)".to_string()
                    } else {
                        format!("{} с", self.limits.max_wall_secs)
                    };
                    self.push_notice(
                        format!(
                            "Лимиты хода: шагов — {s_lbl}, время — {w_lbl}, окно контекста — {}K ток. (`/budget unlimited` — снять все лимиты)",
                            self.limits.max_context_tokens / 1024
                        ),
                        false,
                    );
                }
            },
            "/plan" => match &self.active_plan {
                Some(plan) => self.push_notice(plan.render_compact(), false),
                None => self.push_notice(
                    "Структурированный план для текущей/последней задачи ещё не формировался.",
                    false,
                ),
            },
            "/telemetry" => match &self.last_telemetry {
                Some(t) => {
                    let iso = t
                        .last_isolation_level
                        .map_or("нет", |lvl| lvl.label_ru());
                    let gen_tps = t
                        .last_gen_tok_s_x100
                        .map_or_else(|| "н/д".into(), |v| format!("{:.2}", f64::from(v) / 100.0));
                    let peak_tps = t
                        .peak_gen_tok_s_x100
                        .map_or_else(|| "н/д".into(), |v| format!("{:.2}", f64::from(v) / 100.0));
                    let saved_ledger = self.quota_ledger.session_total_saved_tokens();
                    self.push_notice(
                        format!(
                            "Телеметрия [{}]: модель {} · gen={gen_tps} tok/s (пик {peak_tps}) · вызовов={} · инстр. {}/{} · {} мс · out_tok={} · сэкономлено_ток≈{} (сессия={}, est. ${:.4}) · сжатий={} · ошибок(fp)={} · OS-песочница={} ({iso})",
                            t.completion_outcome.label_ru(),
                            t.model,
                            t.model_calls,
                            t.tool_calls_succeeded,
                            t.tool_calls_total,
                            t.total_duration_ms,
                            t.output_tokens_reported,
                            t.context_saved_tokens_est,
                            saved_ledger,
                            self.quota_ledger.estimated_usd_saved(),
                            t.compactions,
                            t.failure_fingerprints_seen,
                            t.enforced_sandbox_runs
                        ),
                        false,
                    );
                }
                None => self.push_notice("Телеметрия появится после завершения первого хода агента.", false),
            },
            "/sandbox" => match arg1 {
                Some("status") | None => {
                    let caps = probe_sandbox();
                    self.push_notice(
                        format!(
                            "OS-песочница: mode={:?} · active={:?} · bwrap={} · landlock={}",
                            self.limits.sandbox_mode,
                            caps.active_isolation,
                            caps.bwrap_path.as_deref().unwrap_or("нет"),
                            caps.landlock_abi.map_or_else(|| "нет".into(), |v| format!("ABI v{v}"))
                        ),
                        false,
                    );
                }
                Some(raw) => match SandboxMode::parse_str(raw) {
                    Ok(mode) => {
                        self.limits.sandbox_mode = mode;
                        self.push_notice(format!("Режим OS-песочницы обновлён: {mode:?}"), false);
                    }
                    Err(e) => self.push_notice(format!("{e}"), true),
                },
            },
            "/lsp" => match arg1 {
                None | Some("status") => {
                    let found: Vec<String> = probe_lsp_servers()
                        .into_iter()
                        .filter(|s| s.available)
                        .map(|s| format!("{}→{}", s.language, s.program))
                        .collect();
                    self.push_notice(
                        if found.is_empty() {
                            "LSP-серверы в PATH не обнаружены.".into()
                        } else {
                            format!("LSP-серверы: {}", found.join(", "))
                        },
                        false,
                    );
                }
                Some("diagnostics") => {
                    if let Some(rel) = arg2 {
                        let res = WorkspaceGuard::new(&self.workspace).and_then(|g| {
                            query_lsp(
                                &g,
                                &LspQueryRequest {
                                    action: LspAction::Diagnostics,
                                    path: rel.to_string(),
                                    line: None,
                                    character: None,
                                    max_results: Some(20),
                                    server_override: None,
                                },
                                &Cancel::default(),
                            )
                        });
                        match res {
                            Ok(out) => self.push_notice(
                                format!(
                                    "LSP diagnostics ({rel}, {}): {} проблем(ы)",
                                    out.server_program,
                                    out.diagnostics.len()
                                ),
                                false,
                            ),
                            Err(e) => self.push_notice(format!("LSP ошибка: {e:#}"), true),
                        }
                    } else {
                        self.push_notice("Использование: /lsp diagnostics <относительный_путь>", true);
                    }
                }
                _ => self.push_notice("Использование: /lsp [status|diagnostics <путь>]", true),
            },
            "/workflow" => match arg1 {
                None => self.push_notice(
                    format!(
                        "Текущий режим: {} ({}). Варианты: fast, deep, swarm, local, review, engineering.",
                        self.workflow_mode.label_ru(),
                        self.workflow_mode.as_str()
                    ),
                    false,
                ),
                Some(raw) => match WorkflowMode::parse_str(raw) {
                    Ok(mode) => {
                        self.workflow_mode = mode;
                        mode.apply_to_limits(&mut self.limits);
                        self.limits.workflow_mode = Some(mode);
                        self.routing_policy = mode.suggested_routing_policy();
                        self.push_notice(
                            format!(
                                "Режим обновлён: {} · роутинг={} · max_steps={} · lsp={}",
                                mode.label_ru(),
                                self.routing_policy.label_ru(),
                                self.limits.max_steps,
                                self.limits.lsp_enabled
                            ),
                            false,
                        );
                    }
                    Err(e) => self.push_notice(format!("{e}"), true),
                },
            },
            "/route" => match arg1 {
                None => self.push_notice(
                    format!(
                        "Политика роутинга: {} ({}){}",
                        self.routing_policy.label_ru(),
                        self.routing_policy.as_str(),
                        self.last_routing
                            .as_ref()
                            .map(|d| format!("\nПоследний выбор: {}", d.explanation_ru))
                            .unwrap_or_default()
                    ),
                    false,
                ),
                Some("explain") => {
                    let task_text = rest_after_cmd.strip_prefix("explain").unwrap_or("").trim();
                    let query = if task_text.is_empty() {
                        "Rust Cargo engineering task"
                    } else {
                        task_text
                    };
                    let idx = WorkspaceGuard::new(&self.workspace)
                        .ok()
                        .and_then(|g| ProjectIntelligenceIndex::load_or_build(&g, Some(&self.data_dir)).ok());
                    let prof = analyze_task_profile(
                        query,
                        idx.as_ref(),
                        matches!(self.routing_policy, RoutingPolicy::LocalOnly),
                    );
                    let caps = probe_providers();
                    let cands = candidates_from_capabilities(&caps);
                    match route_model(&prof, &cands, self.routing_policy, HardwareBudget::default(), None) {
                        Ok(dec) => {
                            let expl = dec.explanation_ru.clone();
                            self.last_routing = Some(dec);
                            self.push_notice(expl, false);
                        }
                        Err(e) => self.push_notice(format!("Ошибка маршрутизации: {e:#}"), true),
                    }
                }
                Some(raw) => match RoutingPolicy::parse_str(raw) {
                    Ok(pol) => {
                        self.routing_policy = pol;
                        self.push_notice(
                            format!("Политика маршрутизации: {} ({})", pol.label_ru(), pol.as_str()),
                            false,
                        );
                    }
                    Err(e) => self.push_notice(format!("{e}"), true),
                },
            },
            "/intel" => {
                let res = WorkspaceGuard::new(&self.workspace).and_then(|g| {
                    ProjectIntelligenceIndex::load_or_build(&g, Some(&self.data_dir))
                });
                match res {
                    Ok(idx) => match arg1 {
                        None | Some("summary") => self.push_notice(idx.summary_text(), false),
                        Some("impact") => {
                            if let Some(p) = arg2 {
                                let rep = idx.analyze_change_impact(&[p.to_string()]);
                                self.push_notice(
                                    format!(
                                        "Влияние {}: зависимых={}, тестов={:?}, проверки={:?}",
                                        p,
                                        rep.transitive_dependents.len(),
                                        rep.impacted_tests,
                                        rep.suggested_checks
                                    ),
                                    false,
                                );
                            } else {
                                self.push_notice("Использование: /intel impact <путь>", true);
                            }
                        }
                        Some("query") => {
                            let q = rest_after_cmd.strip_prefix("query").unwrap_or("").trim();
                            if q.is_empty() {
                                self.push_notice("Использование: /intel query <текст>", true);
                            } else {
                                let ret = idx.retrieve_focused_context(q, 5, 1000);
                                self.push_notice(ret.framed_context, false);
                            }
                        }
                        _ => self.push_notice("Использование: /intel [summary|impact <путь>|query <текст>]", true),
                    },
                    Err(e) => self.push_notice(format!("Project Intel ошибка: {e:#}"), true),
                }
            }
            "/checkpoints" => {
                let dir = self
                    .limits
                    .checkpoint_dir
                    .as_deref()
                    .unwrap_or(&self.data_dir);
                match list_task_checkpoints(dir) {
                    Ok(cps) if cps.is_empty() => {
                        self.push_notice("Сохранённых чекпоинтов задач пока нет.", false);
                    }
                    Ok(cps) => {
                        let lines: Vec<String> = cps
                            .iter()
                            .take(6)
                            .map(|c| {
                                format!(
                                    "- {} [{} · step {} · {} файлы={}]",
                                    c.task_id,
                                    c.status,
                                    c.step,
                                    c.model,
                                    c.changed_files.len()
                                )
                            })
                            .collect();
                        self.push_notice(format!("Чекпоинты:\n{}", lines.join("\n")), false);
                    }
                    Err(e) => self.push_notice(format!("Ошибка чтения чекпоинтов: {e:#}"), true),
                }
            }
            "/undo" => {
                let tx_dir = self
                    .limits
                    .tx_journal_dir
                    .clone()
                    .unwrap_or_else(|| self.data_dir.join("tx-journal"));
                match WorkspaceGuard::new(&self.workspace)
                    .and_then(|g| FileTransactionJournal::open(&tx_dir).and_then(|j| j.rollback_last(&g)))
                {
                    Ok(rep) => self.push_notice(
                        format!(
                            "Транзакция {} откачена: восстановлено файлов={}, удалено новых={}",
                            rep.tx_id,
                            rep.restored_files.len(),
                            rep.deleted_new_files.len()
                        ),
                        false,
                    ),
                    Err(e) => self.push_notice(format!("Откат (/undo): {e:#}"), false),
                }
            }
            "/jobs" => {
                let jdir = self
                    .limits
                    .async_jobs_dir
                    .clone()
                    .unwrap_or_else(|| self.data_dir.join("async-jobs"));
                let jobs = BackgroundJobManager::load_persisted(&jdir);
                if jobs.is_empty() {
                    self.push_notice("Фоновых задач и таймеров пока нет.", false);
                } else {
                    let lines: Vec<String> = jobs
                        .iter()
                        .rev()
                        .take(8)
                        .map(|j| format!("- {} [{:?}] {}", j.job_id, j.status, j.command))
                        .collect();
                    self.push_notice(format!("Фоновые задачи:\n{}", lines.join("\n")), false);
                }
            }
            "/compact" => {
                let comp = self.compact_session_messages();
                self.push_notice(
                    format!(
                        "{} · {} · {} → {}",
                        tr("Context compacted, full transcript kept", "Контекст сжат, переписка сохранена целиком"),
                        comp.dropped_messages,
                        comp.tokens_before,
                        comp.tokens_after
                    ),
                    false,
                );
            }
            "/skills" => match arg1 {
                Some("clear") => {
                    self.active_skills.clear();
                    self.prefs.pinned_skills.clear();
                    self.saved_state.chats[self.session_idx]
                        .options
                        .skills
                        .clear();
                    self.persist();
                    self.push_notice("Подключённые скиллы очищены.", false);
                }
                Some("auto") => {
                    let next = match arg2 {
                        Some("on" | "1" | "вкл") => true,
                        Some("off" | "0" | "выкл") => false,
                        _ => !self.prefs.auto_skills_enabled,
                    };
                    self.prefs.auto_skills_enabled = next;
                    self.persist_prefs();
                    self.push_notice(
                        format!(
                            "Автоподбор скиллов под задачу: {}",
                            if next { "ВКЛ" } else { "ВЫКЛ" }
                        ),
                        false,
                    );
                }
                Some("use") => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /skills use <id>", true);
                        return;
                    };
                    match read_skill_any(&self.workspace, id) {
                        Ok(_) => {
                            if !self.active_skills.iter().any(|s| s == id) {
                                self.active_skills.push(id.to_string());
                            }
                            if !self.prefs.pinned_skills.iter().any(|s| s == id) {
                                self.prefs.pinned_skills.push(id.to_string());
                            }
                            self.rebuild_session_skills_string();
                            self.persist();
                            self.push_notice(format!("Подключён скилл: {id}"), false);
                        }
                        Err(e) => self.push_notice(format!("{e}"), true),
                    }
                }
                Some("off") => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /skills off <id>", true);
                        return;
                    };
                    self.active_skills.retain(|s| s != id);
                    self.prefs.pinned_skills.retain(|s| s != id);
                    self.rebuild_session_skills_string();
                    self.persist();
                    self.push_notice(format!("Отключён скилл: {id}"), false);
                }
                Some("new") => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /skills new <id> [описание]", true);
                        return;
                    };
                    let desc = rest_after_cmd
                        .strip_prefix("new")
                        .unwrap_or("")
                        .trim()
                        .strip_prefix(id)
                        .unwrap_or("")
                        .trim();
                    match WorkspaceGuard::new(&self.workspace)
                        .and_then(|g| create_workspace_skill_template(&g, id, desc))
                    {
                        Ok(path) => self.push_notice(
                            format!("Создан шаблон скилла: {}", path.display()),
                            false,
                        ),
                        Err(e) => self.push_notice(format!("{e:#}"), true),
                    }
                }
                Some("list") => {
                    let entries = discover_all_skills(&self.workspace);
                    if entries.is_empty() {
                        self.push_notice("Скиллы не найдены.", false);
                    } else {
                        let names: Vec<String> = entries
                            .into_iter()
                            .map(|s| format!("{} [{}]", s.id, s.layer.badge()))
                            .collect();
                        self.push_notice(
                            format!("Доступные скиллы ({}): {}", names.len(), names.join(", ")),
                            false,
                        );
                    }
                }
                _ => {
                    self.open_skill_picker();
                }
            },
            "/resume" => {
                if rest_after_cmd.is_empty() {
                    self.open_session_picker();
                } else {
                    let query = rest_after_cmd;
                    let exact_id = self
                        .saved_state
                        .chats
                        .iter()
                        .position(|c| c.id.to_string().starts_with(query));
                    if let Some(pos) = exact_id {
                        self.switch_to_session(pos, actions);
                    } else {
                        let matches = filtered_session_indices(
                            &self.saved_state.chats,
                            self.session_idx,
                            query,
                        );
                        if matches.len() == 1 {
                            self.switch_to_session(matches[0], actions);
                        } else if matches.is_empty() {
                            self.push_notice(format!("Сессия «{query}» не найдена"), true);
                        } else {
                            self.open_session_picker_with_filter(query.to_string());
                        }
                    }
                }
            }
            "/new" => {
                let custom = (!rest_after_cmd.is_empty()).then_some(rest_after_cmd);
                self.create_new_session(custom, actions);
            }
            "/rename" => {
                if rest_after_cmd.is_empty() {
                    self.push_notice("Использование: /rename <новое название сессии>", true);
                    return;
                }
                let new_title: String = rest_after_cmd.chars().take(80).collect();
                let chat = self.active_chat_mut();
                chat.title = new_title.clone();
                chat.custom_title = true;
                chat.updated_at = storage::epoch_now();
                self.persist();
                self.push_notice(format!("Сессия переименована в «{new_title}»"), false);
            }
            "/fork" => {
                let custom = (!rest_after_cmd.is_empty()).then_some(rest_after_cmd);
                self.fork_session_at(self.session_idx, custom, actions);
            }
            "/sessions" => match arg1 {
                None => {
                    self.open_session_picker();
                }
                Some("new") => {
                    let custom_name = rest_after_cmd
                        .strip_prefix("new")
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    self.create_new_session(custom_name, actions);
                }
                Some("resume") => {
                    let Some(prefix) = arg2 else {
                        self.open_session_picker();
                        return;
                    };
                    let query = rest_after_cmd
                        .strip_prefix("resume")
                        .map(str::trim)
                        .unwrap_or(prefix);
                    if let Some(pos) = self
                        .saved_state
                        .chats
                        .iter()
                        .position(|c| c.id.to_string().starts_with(query))
                    {
                        self.switch_to_session(pos, actions);
                    } else {
                        let matches = filtered_session_indices(
                            &self.saved_state.chats,
                            self.session_idx,
                            query,
                        );
                        if matches.len() == 1 {
                            self.switch_to_session(matches[0], actions);
                        } else if matches.is_empty() {
                            self.push_notice(format!("Сессия «{query}» не найдена"), true);
                        } else {
                            self.open_session_picker_with_filter(query.to_string());
                        }
                    }
                }
                Some("rename") => {
                    let new_name = rest_after_cmd
                        .strip_prefix("rename")
                        .map(str::trim)
                        .unwrap_or("");
                    if new_name.is_empty() {
                        self.push_notice("Использование: /sessions rename <название>", true);
                        return;
                    }
                    let new_title: String = new_name.chars().take(80).collect();
                    let chat = self.active_chat_mut();
                    chat.title = new_title.clone();
                    chat.custom_title = true;
                    chat.updated_at = storage::epoch_now();
                    self.persist();
                    self.push_notice(format!("Сессия переименована в «{new_title}»"), false);
                }
                Some("fork") => {
                    let custom_name = rest_after_cmd
                        .strip_prefix("fork")
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    self.fork_session_at(self.session_idx, custom_name, actions);
                }
                Some("delete") | Some("rm") => {
                    let Some(prefix) = arg2 else {
                        self.push_notice("Использование: /sessions delete <префикс-id>", true);
                        return;
                    };
                    if let Some(pos) = self
                        .saved_state
                        .chats
                        .iter()
                        .position(|c| c.id.to_string().starts_with(prefix))
                    {
                        let title = self.delete_session_at(pos, actions);
                        self.push_notice(format!("Удалена сессия «{title}»"), false);
                    } else {
                        self.push_notice(format!("Сессия «{prefix}» не найдена"), true);
                    }
                }
                Some("prune") => {
                    let active_id = self.active_chat().id;
                    let before = self.saved_state.chats.len();
                    self.saved_state
                        .chats
                        .retain(|c| c.id == active_id || !is_empty_unnamed_chat(c));
                    self.session_idx = self
                        .saved_state
                        .chats
                        .iter()
                        .position(|c| c.id == active_id)
                        .unwrap_or(0);
                    let removed = before.saturating_sub(self.saved_state.chats.len());
                    self.persist();
                    self.push_notice(format!("Удалено пустых сессий: {removed}"), false);
                }
                Some("list") => {
                    let indices =
                        filtered_session_indices(&self.saved_state.chats, self.session_idx, "");
                    let mut out =
                        String::from("Сохранённые сессии (Ctrl+R для интерактивного выбора):\n");
                    for idx in indices {
                        let c = &self.saved_state.chats[idx];
                        let mark = if idx == self.session_idx { "▸" } else { " " };
                        let rel = format_relative_time_ru(c.updated_at.or(c.created_at));
                        out.push_str(&format!(
                            "  {mark} {} · {} · {} сообщ. · #{}\n",
                            normalize_session_title(c),
                            if rel.is_empty() {
                                session_model_label(c)
                            } else {
                                format!("{rel} · {}", session_model_label(c))
                            },
                            c.messages.len(),
                            short_uuid(c.id),
                        ));
                    }
                    self.push_notice(out.trim_end().to_string(), false);
                }
                _ => {
                    self.open_session_picker();
                }
            },
            "/web" => match arg1.unwrap_or("status") {
                "on" | "1" | "true" => {
                    self.prefs.allow_web_search = true;
                    self.prefs.web_search_explicit = true;
                    self.limits.allow_web_search = true;
                    self.limits.allow_external_docs = true;
                    self.persist();
                    self.push_notice(
                        "Веб-поиск и чтение документации включены (allow_web_search=true).",
                        false,
                    );
                }
                "off" | "0" | "false" => {
                    self.prefs.allow_web_search = false;
                    self.prefs.web_search_explicit = true;
                    self.limits.allow_web_search = false;
                    self.limits.allow_external_docs = false;
                    self.persist();
                    self.push_notice("Веб-поиск и внешняя загрузка документации отключены.", false);
                }
                "providers" => {
                    let items = crate::agent::probe_search_providers(Some(&self.data_dir));
                    let lines = items
                        .iter()
                        .map(|p| {
                            let st = if p.configured { "ready" } else { "needs key" };
                            let env = p.env_var.as_deref().unwrap_or("zero-key");
                            format!("• {:<12} [{st:<9}] ({env}) — {}", p.id, p.label)
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_notice(format!("Поисковые движки:\n{lines}"), false);
                }
                _ => {
                    let st = if self.prefs.allow_web_search {
                        "on"
                    } else {
                        "off"
                    };
                    self.push_notice(
                        format!(
                            "Веб-поиск: {st}. Команды: /web on | /web off | /web providers | /search [--deep] <запрос>"
                        ),
                        false,
                    );
                }
            },
            "/search" => {
                if rest_after_cmd.is_empty() {
                    self.push_notice(
                        "Использование: /search [--deep] [--focus general|code|academic|news|docs] <запрос>",
                        true,
                    );
                    return;
                }
                let mut deep = false;
                let mut focus = "general".to_string();
                let mut q_words = Vec::new();
                let mut iter = rest_after_cmd.split_whitespace();
                while let Some(tok) = iter.next() {
                    if tok == "--deep" {
                        deep = true;
                    } else if tok == "--focus" {
                        if let Some(f) = iter.next() {
                            focus = f.to_string();
                        }
                    } else {
                        q_words.push(tok);
                    }
                }
                let query = q_words.join(" ");
                if query.trim().is_empty() {
                    self.push_notice("Укажите поисковый запрос после /search", true);
                    return;
                }
                self.limits.allow_web_search = true;
                self.limits.allow_external_docs = true;
                let prompt = format!(
                    "Используй `web_search` (deep={deep}, focus=\"{focus}\") и при необходимости `fetch_docs`, чтобы исследовать «{query}». Если тема касается текущего проекта, сверь её с файлами workspace. Верни структурированный инженерный ответ с цитатами [1]..[N]."
                );
                self.push_notice(
                    format!(
                        "Передано агенту KAIC ({}): «{query}»",
                        if deep { "Deep Research" } else { "web_search" }
                    ),
                    false,
                );
                actions.push(TuiAction::RunAgent(prompt));
            }
            "/auto" => {
                let store =
                    crate::agent::AutomationStore::open(&self.data_dir.join("automations"));
                match arg1.unwrap_or("list") {
                    "templates" => {
                        let lines = crate::agent::BUILTIN_AUTOMATION_TEMPLATES
                            .iter()
                            .map(|t| format!("• {} [{}] — {}", t.id, t.default_schedule, t.description))
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push_notice(format!("Шаблоны автоматизаций:\n{lines}"), false);
                    }
                    "list" | "ls" => match store.list() {
                        Ok(list) if list.is_empty() => {
                            self.push_notice("Автоматизаций нет. Шаблоны: /auto templates", false);
                        }
                        Ok(list) => {
                            let lines = list
                                .iter()
                                .map(|t| {
                                    let st = if t.enabled { "active" } else { "paused" };
                                    format!("• {} [{st}] runs={}", t.id, t.run_count)
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(format!("Автоматизации:\n{lines}"), false);
                        }
                        Err(e) => self.push_notice(format!("Ошибка /auto: {e:#}"), true),
                    },
                    "from-template" => {
                        let tpl = arg2.unwrap_or("");
                        let rest: Vec<&str> = rest_after_cmd.split_whitespace().collect();
                        let id = rest.get(2).copied().unwrap_or("");
                        let target = if rest.len() > 3 {
                            rest[3..].join(" ")
                        } else {
                            String::new()
                        };
                        if tpl.is_empty() || id.is_empty() {
                            self.push_notice(
                                "Использование: /auto from-template <template_id> <id> <запрос/цель>",
                                true,
                            );
                            return;
                        }
                        match crate::agent::instantiate_template(
                            tpl,
                            id,
                            &target,
                            None,
                            self.workspace.clone(),
                            crate::agent::CronDelivery::None,
                        )
                        .and_then(|t| store.create(t))
                        {
                            Ok(t) => self.push_notice(
                                format!("Создана автоматизация `{}` ({})", t.id, tpl),
                                false,
                            ),
                            Err(e) => self.push_notice(format!("Ошибка /auto: {e:#}"), true),
                        }
                    }
                    "pause" | "resume" => {
                        let Some(id) = arg2 else {
                            self.push_notice("Использование: /auto pause|resume <id>", true);
                            return;
                        };
                        match store.set_enabled(id, arg1 == Some("resume")) {
                            Ok(ok) => self.push_notice(format!("Автоматизация `{id}`: {ok}"), !ok),
                            Err(e) => self.push_notice(format!("Ошибка /auto: {e:#}"), true),
                        }
                    }
                    "rm" | "remove" => {
                        let Some(id) = arg2 else {
                            self.push_notice("Использование: /auto rm <id>", true);
                            return;
                        };
                        match store.remove(id) {
                            Ok(ok) => self.push_notice(format!("Удаление `{id}`: {ok}"), !ok),
                            Err(e) => self.push_notice(format!("Ошибка /auto: {e:#}"), true),
                        }
                    }
                    "history" => match store.history(arg2, 15) {
                        Ok(h) if h.is_empty() => {
                            self.push_notice("История автоматизаций пуста.", false);
                        }
                        Ok(h) => {
                            let lines = h
                                .iter()
                                .map(|r| format!("• {} [{:?}] — {}", r.task_id, r.outcome, r.summary))
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(lines, false);
                        }
                        Err(e) => self.push_notice(format!("Ошибка /auto: {e:#}"), true),
                    },
                    _ => self.push_notice(
                        "Использование: /auto [list|templates|from-template|pause|resume|rm|history]",
                        true,
                    ),
                }
            }
            "/connector" => {
                let path = self.data_dir.join("connectors.json");
                match arg1.unwrap_or("list") {
                    "catalog" | "templates" => {
                        let lines = crate::agent::BUILTIN_CONNECTOR_TEMPLATES
                            .iter()
                            .map(|t| {
                                let env = t.default_secret_env.unwrap_or("zero-key");
                                format!("• {:<12} ({env}) — {}", t.id, t.description)
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push_notice(format!("Каталог коннекторов:\n{lines}"), false);
                    }
                    "list" | "ls" => {
                        let reg = crate::agent::ConnectorRegistry::load_effective(
                            &self.data_dir,
                            Some(&self.workspace),
                        );
                        if reg.connectors.is_empty() {
                            self.push_notice(
                                "Коннекторы не настроены. Каталог: /connector catalog (добавление: `kaic connector add`).",
                                false,
                            );
                        } else {
                            let lines = reg
                                .connectors
                                .iter()
                                .map(|c| {
                                    let st = if c.enabled { "on" } else { "off" };
                                    format!("• {} [{st}] {}", c.id, c.kind.id())
                                })
                                .collect::<Vec<_>>()
                                .join("\n");
                            self.push_notice(format!("Коннекторы:\n{lines}"), false);
                        }
                    }
                    "enable" | "disable" => {
                        let Some(id) = arg2 else {
                            self.push_notice("Использование: /connector enable|disable <id>", true);
                            return;
                        };
                        let mut reg =
                            crate::agent::ConnectorRegistry::load(&path).unwrap_or_default();
                        let ok = reg.set_enabled(id, arg1 == Some("enable"));
                        let _ = reg.save(&path);
                        self.push_notice(format!("Коннектор `{id}`: {ok}"), !ok);
                    }
                    "rm" | "remove" => {
                        let Some(id) = arg2 else {
                            self.push_notice("Использование: /connector rm <id>", true);
                            return;
                        };
                        let mut reg =
                            crate::agent::ConnectorRegistry::load(&path).unwrap_or_default();
                        let ok = reg.remove(id);
                        let _ = reg.save(&path);
                        self.push_notice(format!("Удаление коннектора `{id}`: {ok}"), !ok);
                    }
                    _ => self.push_notice(
                        "Использование: /connector [list|catalog|enable <id>|disable <id>|rm <id>]",
                        true,
                    ),
                }
            }
            "/plugin" => match arg1.unwrap_or("list") {
                "marketplace" | "catalog" => {
                    let lines = crate::agent::BUILTIN_PLUGIN_PACKS
                        .iter()
                        .map(|p| format!("• {} v{} — {}", p.id, p.version, p.description))
                        .collect::<Vec<_>>()
                        .join("\n");
                    self.push_notice(format!("Маркетплейс плагинов KAIC:\n{lines}"), false);
                }
                "list" | "ls" => {
                    let items =
                        crate::agent::list_effective_plugins(&self.workspace, Some(&self.data_dir));
                    if items.is_empty() {
                        self.push_notice(
                            "Плагины не установлены. Доступные: /plugin marketplace",
                            false,
                        );
                    } else {
                        let lines = items
                            .iter()
                            .map(|(rec, m)| {
                                let st = if rec.enabled { "on" } else { "off" };
                                let cmds = m
                                    .slash_commands
                                    .iter()
                                    .map(|c| format!("/{}", c.name))
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                format!("• {} [{st}] v{} {cmds}", rec.id, rec.version)
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        self.push_notice(format!("Плагины:\n{lines}"), false);
                    }
                }
                "install" => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /plugin install <builtin_id>", true);
                        return;
                    };
                    match crate::agent::install_builtin_plugin(&self.data_dir, id, true) {
                        Ok(rec) => self.push_notice(
                            format!("Установлен плагин `{}` v{}", rec.id, rec.version),
                            false,
                        ),
                        Err(e) => self.push_notice(format!("Ошибка установки плагина: {e:#}"), true),
                    }
                }
                "enable" | "disable" => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /plugin enable|disable <id>", true);
                        return;
                    };
                    match crate::agent::set_plugin_enabled(&self.data_dir, id, arg1 == Some("enable")) {
                        Ok(ok) => self.push_notice(format!("Плагин `{id}`: {ok}"), !ok),
                        Err(e) => self.push_notice(format!("Ошибка плагина: {e:#}"), true),
                    }
                }
                "rm" | "remove" => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /plugin rm <id>", true);
                        return;
                    };
                    match crate::agent::remove_plugin(&self.data_dir, id) {
                        Ok(ok) => self.push_notice(format!("Удаление плагина `{id}`: {ok}"), !ok),
                        Err(e) => self.push_notice(format!("Ошибка плагина: {e:#}"), true),
                    }
                }
                _ => self.push_notice(
                    "Использование: /plugin [list|marketplace|install <id>|enable <id>|disable <id>|rm <id>]",
                    true,
                ),
            },
            other => {
                if let Some((plugin_id, expanded)) = crate::agent::resolve_plugin_slash_command(
                    &self.workspace,
                    &self.data_dir,
                    other.trim_start_matches('/'),
                    rest_after_cmd,
                ) {
                    self.push_notice(format!("[plugin:{plugin_id}] Запуск команды {other}…"), false);
                    actions.push(TuiAction::RunPrompt(expanded));
                    return;
                }
                self.push_notice(
                    format!("Неизвестная команда: {other}. Введите /help для справки."),
                    true,
                );
            }
        }
    }

    fn export_session_markdown(&self, rel_path: &str) -> Result<PathBuf> {
        let trimmed = rel_path.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.contains("..")
            || trimmed.contains('\\')
        {
            bail!(
                "Укажите относительный путь внутри рабочей области (без `..` и абсолютных путей)"
            );
        }
        let guard = crate::agent::WorkspaceGuard::new(&self.workspace)?;
        let mut md = format!(
            "# KAIC Session {}\n\n- Модель: `{}` ({})\n- Каталог: `{}`\n\n---\n\n",
            short_uuid(self.active_chat().id),
            self.model,
            self.provider.short_label(),
            self.workspace.display()
        );
        for item in &self.transcript {
            match item {
                TranscriptItem::User { text } => {
                    md.push_str(&format!("## Пользователь\n\n{text}\n\n"));
                }
                TranscriptItem::Assistant { text, .. } => {
                    md.push_str(&format!("## KAIC\n\n{text}\n\n"));
                }
                TranscriptItem::Tool(t) => {
                    md.push_str(&format!(
                        "- Инструмент `{}` ({}): {}\n\n",
                        t.name,
                        match t.ok {
                            Some(true) => "ok",
                            Some(false) => "error",
                            None => "running",
                        },
                        t.summary
                    ));
                    if let Some(diff) = &t.diff_preview {
                        md.push_str(&format!("```diff\n{diff}\n```\n\n"));
                    }
                }
                TranscriptItem::Subtask(s) => {
                    md.push_str(&format!("- Подзадача `{}`: {}\n\n", s.title, s.status));
                }
                TranscriptItem::Arena(rep) => {
                    md.push_str(&format!("### Арена моделей ({})\n\n", rep.task));
                    for c in &rep.candidates {
                        let win = if rep.winner_id.as_deref() == Some(&c.candidate_id) {
                            " ★"
                        } else {
                            ""
                        };
                        md.push_str(&format!(
                            "- `{}`{win}: compiles={}, tests={}/{}, +{} -{}\n",
                            c.label,
                            c.compiles,
                            c.tests_passed,
                            c.tests_passed + c.tests_failed,
                            c.diff_lines_added,
                            c.diff_lines_removed
                        ));
                    }
                    md.push('\n');
                }
                TranscriptItem::Notice { .. } => {}
            }
        }
        guard.atomic_write_no_follow(trimmed, md.as_bytes())?;
        Ok(self.workspace.join(trimmed))
    }

    pub fn compact_session_messages(&mut self) -> CompactionSummary {
        let chat = self.active_chat();
        let mut prior = build_prior_messages(chat);
        let wire: Vec<_> = prior
            .iter()
            .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
            .collect();
        let tokens_before = context::estimate_messages_tokens(&wire);
        let target = (prior.iter().map(|m| m.content.len() + 64).sum::<usize>() / 2)
            .min(self.limits.max_context_tokens.saturating_sub(2048));
        let prev_compactions = self.context_metrics.map(|m| m.compactions).unwrap_or(0);
        if let Some(summary) =
            memory::compact_session(&mut prior, "", target, chat.context_archived)
        {
            self.active_chat_mut().context_archived = summary.dropped_messages;
            self.persist();
            self.context_metrics = Some(context::metrics_from_estimate(
                summary.tokens_after,
                self.limits.max_context_tokens,
                prev_compactions + 1,
            ));
            summary
        } else {
            self.context_metrics = Some(context::context_metrics(
                &wire,
                self.limits.max_context_tokens,
                prev_compactions,
            ));
            CompactionSummary {
                dropped_messages: 0,
                tokens_before,
                tokens_after: tokens_before,
                summary: String::new(),
            }
        }
    }

    fn current_as_config(&self) -> TuiConfig {
        TuiConfig {
            data_dir: self.data_dir.clone(),
            workspace: self.workspace.clone(),
            provider: self.provider,
            model: self.model.clone(),
            endpoint: self.endpoint.clone(),
            policy: self.policy,
            exec_policy: self.exec_policy,
            allow_external: self.allow_external,
            pure_models_only: self.prefs.pure_models_only,
            allow_web: Some(self.prefs.allow_web_search),
            dynamic_interaction: self.dynamic_interaction_enabled,
            resume_session: None,
            color_override: None,
            theme_override: Some(self.theme),
            logo_override: Some(self.prefs.logo_mode),
            device_override: Some(self.device),
            explicit_model_cli: true,
        }
    }
}

fn format_human_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} ГБ", bytes as f64 / GIB)
    } else {
        format!("{:.0} МБ", (bytes as f64 / MIB).max(1.0))
    }
}

fn parse_context_tokens(raw: &str) -> Option<usize> {
    let low = raw.trim().to_ascii_lowercase();
    let val = if let Some(num) = low.strip_suffix('k') {
        num.parse::<usize>().ok()?.checked_mul(1024)?
    } else {
        low.parse::<usize>().ok()?
    };
    (1024..=1_048_576).contains(&val).then_some(val)
}

/// Быстрый синхронный опрос `GET /api/tags` локального Ollama (строго loopback, таймаут <= 250 мс, без запуска моделей).
fn fetch_ollama_models_fast(endpoint: &str) -> Vec<(String, Option<u64>)> {
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return Vec::new();
    };
    let host = parsed.host_str().unwrap_or("");
    let ip: std::net::IpAddr = match host {
        "127.0.0.1" | "localhost" => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        "::1" | "[::1]" => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        _ => return Vec::new(),
    };
    let port = parsed.port_or_known_default().unwrap_or(11434);
    let addr = SocketAddr::new(ip, port);
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(180)) else {
        return Vec::new();
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let req = format!(
        "GET /api/tags HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return Vec::new();
    }
    let mut raw = Vec::new();
    let _ = stream.take(256 * 1024).read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw);
    let Some((_, body)) = text.split_once("\r\n\r\n") else {
        return Vec::new();
    };
    let body_trimmed = body.trim();
    let json_slice = if let Some(start) = body_trimmed.find('{') {
        if let Some(end) = body_trimmed.rfind('}') {
            &body_trimmed[start..=end]
        } else {
            return Vec::new();
        }
    } else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json_slice) else {
        return Vec::new();
    };
    v["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            let name = m["name"].as_str()?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let size = m["size"].as_u64();
            Some((name, size))
        })
        .collect()
}

fn new_tui_chat(cfg: &TuiConfig) -> Chat {
    let mut chat = Chat::new();
    chat.options.agent_enabled = true;
    chat.options.workspace_path = cfg.workspace.display().to_string();
    chat.options.provider = cfg.provider;
    chat.options.provider_endpoint = cfg.endpoint.clone();
    chat.options.provider_model = cfg.model.clone();
    chat.options.agent_policy = cfg.policy;
    chat.options.exec_policy = cfg.exec_policy;
    chat.options.external_provider_consent = cfg.allow_external;
    chat.options.dynamic_interaction_enabled = cfg.dynamic_interaction;
    chat
}

fn photo_path(workspace: &Path, source: &str) -> Result<PathBuf> {
    let source = source.trim();
    let source = ['\'', '"']
        .into_iter()
        .find_map(|quote| source.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(source);
    if source.starts_with("file://") {
        return url::Url::parse(source)?
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("Нужен локальный файл"));
    }
    if let Some(rel) = source.strip_prefix("~/") {
        let home = std::env::var_os("HOME").context("Не найден домашний каталог")?;
        return Ok(PathBuf::from(home).join(rel));
    }
    Ok(workspace.join(source))
}

fn snapshot_photo(path: &Path, directory: &Path) -> Result<Attachment> {
    let path = attachments::readable_path(path)?;
    if !attachments::is_image_ext(&path) {
        bail!("Нужен файл изображения PNG, JPEG или SVG");
    }
    let mut bytes = Vec::new();
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?
        .take((attachments::MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > attachments::MAX_IMAGE_BYTES {
        bail!("Фото превышает 20 МиБ");
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if attachments::is_svg_bytes(&bytes) {
        return attachments::read_image_bytes(&name, &bytes, directory);
    }
    let ext = match image::guess_format(&bytes)? {
        image::ImageFormat::Png => "png",
        image::ImageFormat::Jpeg => "jpg",
        _ => bail!("Нужен PNG или JPEG"),
    };
    let image = image::load_from_memory(&bytes).context("Не удалось декодировать фото")?;
    let out = directory.join(format!("photo-{}.{}", Uuid::new_v4(), ext));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&out)?;
    if let Err(error) = file.write_all(&bytes) {
        let _ = std::fs::remove_file(&out);
        return Err(error.into());
    }
    Ok(Attachment {
        name: name.into_owned(),
        bytes: bytes.len(),
        image_path: Some(out),
        width: Some(image.width()),
        height: Some(image.height()),
        ..Attachment::default()
    })
}

fn photo_marker(index: usize) -> String {
    format!("[Фото #{}] ", index + 1)
}

fn user_transcript_text(prompt: &str, photo_count: usize) -> String {
    if photo_count == 0 || prompt.contains("[Фото #1]") {
        prompt.to_string()
    } else {
        let markers: String = (0..photo_count).map(photo_marker).collect();
        format!("{prompt}\n{}", markers.trim_end())
    }
}

fn photo_projector(model: &catalog::Model) -> Result<PathBuf> {
    if let Some(proj) = catalog::find_model_projector(&model.path) {
        return Ok(proj);
    }
    let path = model.path.canonicalize()?;
    let dir = path.parent().context("Не найден каталог модели")?;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let count = dir
        .read_dir()?
        .filter_map(Result::ok)
        .filter(|entry| {
            let p = entry.path();
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("mmproj-") && name.ends_with(".gguf"))
                && p.is_file()
        })
        .count();
    if count > 1 {
        bail!("Найдено несколько проекторов. Назовите нужный {stem}.mmproj.gguf");
    }
    bail!(
        "Модель «{}» не настроена для фото. Выберите vision-модель (например gemma26) через Ctrl+P или добавьте совместимый mmproj рядом с GGUF.",
        model.alias()
    )
}

fn short_uuid(id: Uuid) -> String {
    id.to_string().chars().take(8).collect()
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1).min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_add(1).min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn read_skill_any(workspace: &Path, id: &str) -> Result<String> {
    read_skill_content(workspace, id)
}

enum UiInputMsg {
    SubscriptionDone(Result<String>),
    Key(KeyEvent),
    Resize,
    Eof,
    CliModelsRefreshed,
    AuthNotice {
        text: String,
        is_error: bool,
        refresh_models: bool,
    },
}

enum RunnerMsg {
    Stream(AgentStreamEvent),
    BackendReady {
        badge: String,
        fallback_notice: Option<String>,
        context_limit: Option<usize>,
    },
    ScoutApplied {
        saved_tokens: u64,
        calls_avoided: u64,
        matched_skills: Vec<String>,
    },
    Finished {
        result: Result<AgentRunResult>,
        server: Option<ManagedServer>,
    },
    ArenaFinished {
        report: Result<ArenaRunReport>,
        server: Option<ManagedServer>,
    },
}

struct TurnRequest {
    standalone: bool,
    cfg: TuiConfig,
    effort: ReasoningEffort,
    native_effort: Option<String>,
    live_effort: LiveEffortControl,
    pause_signal: PauseSignal,
    swarm_role_efforts: std::collections::HashMap<String, String>,
    resume_checkpoint_id: Option<String>,
    prompt: String,
    media: Vec<GeneratedMedia>,
    kind: TurnKind,
    prior_messages: Vec<Message>,
    context_archived: usize,
    limits: AgentLimits,
    server: Option<ManagedServer>,
    cancel: Cancel,
    gate: ApprovalGate,
    quota_saver_mode: QuotaSaverMode,
    auto_skills_enabled: bool,
    active_skills: Vec<String>,
    arena_spec: Option<(Vec<ArenaCandidateSpec>, Option<String>)>,
}

fn emit_welcome_and_prior<W: Write>(
    viewport: &mut InlineViewport,
    out: &mut W,
    state: &mut TuiState,
    cols: u16,
    color: ColorMode,
    basic_console: bool,
) -> io::Result<()> {
    let logo_proto = if basic_console {
        None
    } else {
        state.prefs.logo_mode.resolve(color)
    };
    let mut welcome = render::render_welcome_banner(state, cols, color, logo_proto);
    if basic_console {
        for line in &mut welcome {
            *line = term::console_chrome(line);
        }
    }
    viewport.write_permanent(out, &welcome, color)?;
    if !state.transcript.is_empty() {
        let history_lines = render::render_transcript_items(
            state.theme,
            state.density,
            &state.transcript,
            cols,
            color,
        );
        viewport.write_permanent(out, &history_lines, color)?;
        state.turn_start_idx = state.transcript.len();
    }
    Ok(())
}

/// Запускает интерактивный inline-интерфейс терминала KAIC (POSIX TTY raw mode с нативным scrollback либо построчный stdin-fallback).
pub fn run_tui(cfg: TuiConfig) -> Result<()> {
    run_tui_with_mode(cfg, false)
}

pub fn run_harness_tui(cfg: TuiConfig) -> Result<()> {
    run_tui_with_mode(cfg, true)
}

fn run_tui_with_mode(cfg: TuiConfig, standalone: bool) -> Result<()> {
    crate::agent::WorkspaceGuard::new(&cfg.workspace)?;
    let profile = TerminalProfile::detect();
    let color = cfg
        .color_override
        .unwrap_or_else(|| ColorMode::detect(false, profile));
    let mut state = TuiState::load_with_mode(&cfg, standalone);
    if let Some(notice) = state.state_restore_notice.take() {
        eprintln!("[KAIC] {notice}");
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    if !is_tty() || profile == TerminalProfile::Dumb {
        return run_piped_fallback(&rt, &mut state);
    }

    let worker_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (run_tx, mut run_rx) = tokio::sync::mpsc::unbounded_channel::<RunnerMsg>();
    let (turn_tx, turn_rx) = std::sync::mpsc::channel::<TurnRequest>();
    // PR_SET_PDEATHSIG связывает llama-server с потоком, который его запустил.
    std::thread::Builder::new()
        .name("kaic-turn".into())
        .spawn(move || {
            for request in turn_rx {
                worker_rt.block_on(execute_agent_turn(request, &run_tx));
            }
        })?;

    let basic_console = profile.basic_chrome();
    let _guard = RawTerminalGuard::enter(profile)?;
    rt.block_on(async move {
        let mut viewport = InlineViewport::new();
        {
            let (cols, _) = terminal_size();
            let mut out = io::stdout().lock();
            emit_welcome_and_prior(&mut viewport, &mut out, &mut state, cols, color, basic_console)?;
        }

        let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<UiInputMsg>();
        let refresh_tx = in_tx.clone();
        let oauth_base_tx = in_tx.clone();
        let refresh_data_dir = state.data_dir.clone();
        let trigger_refresh = move |allow_ext: bool, force_cloud: bool| {
            let tx = refresh_tx.clone();
            let tx_auth = refresh_tx.clone();
            let tx_cloud = refresh_tx.clone();
            refresh_models_async(
                allow_ext,
                Arc::new(move || {
                    let _ = tx.send(UiInputMsg::CliModelsRefreshed);
                }),
            );
            crate::agent::refresh_subscription_auth_async(Arc::new(move || {
                let _ = tx_auth.send(UiInputMsg::CliModelsRefreshed);
            }));
            if allow_ext {
                crate::agent::refresh_cloud_models_async(
                    refresh_data_dir.clone(),
                    force_cloud,
                    Arc::new(move || {
                        let _ = tx_cloud.send(UiInputMsg::CliModelsRefreshed);
                    }),
                );
            }
        };
        trigger_refresh(state.allow_external, false);
        let stop_reader = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_bg = stop_reader.clone();

        let reader_handle = std::thread::spawn(move || {
            let mut parser = InputParser::for_terminal(profile);
            let mut buf = [0u8; 256];
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                if take_resize_flag() {
                    let _ = in_tx.send(UiInputMsg::Resize);
                }
                let timeout = if parser.has_pending_escape() { 25 } else { 80 };
                if wait_stdin_ready(timeout) {
                    match read_stdin_nonblocking(&mut buf) {
                        Ok(0) => {
                            let _ = in_tx.send(UiInputMsg::Eof);
                            break;
                        }
                        Ok(n) => {
                            for ev in parser.feed(&buf[..n], false) {
                                if in_tx.send(UiInputMsg::Key(ev)).is_err() {
                                    return;
                                }
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                } else if parser.has_pending_escape() {
                    for ev in parser.feed(&[], true) {
                        if in_tx.send(UiInputMsg::Key(ev)).is_err() {
                            return;
                        }
                    }
                }
            }
        });

        let mut cached_server: Option<ManagedServer> = None;
        let mut active_cancel: Option<Cancel> = None;
        let mut active_approval: Option<ApprovalHandle> = None;
        let mut needs_redraw = true;
        let mut anim_interval = tokio::time::interval(Duration::from_millis(80));
        anim_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            if needs_redraw {
                let (cols, rows) = terminal_size();
                let turn_lines = render::render_active_turn(&state, cols, color);
                let mut chrome_lines = render::render_live_chrome(&state, cols, rows, color);
                if basic_console {
                    for line in &mut chrome_lines {
                        *line = term::console_chrome(line);
                    }
                }
                let mut out = io::stdout().lock();
                viewport.update_live(&mut out, &turn_lines, &chrome_lines, rows, color)?;
                needs_redraw = false;
            }

            if state.should_quit {
                break;
            }

            tokio::select! {
                _ = anim_interval.tick(), if state.busy => {
                    state.anim_tick = state.anim_tick.wrapping_add(1);
                    needs_redraw = true;
                }
                Some(msg) = in_rx.recv() => {
                    match msg {
                        UiInputMsg::Resize => {
                            let (_, new_rows) = terminal_size();
                            let mut out = io::stdout().lock();
                            viewport.on_resize(&mut out, new_rows)?;
                            needs_redraw = true;
                        }
                        UiInputMsg::Eof => {
                            state.persist();
                            break;
                        }
                        UiInputMsg::CliModelsRefreshed => {
                            let fresh_codex = cached_codex_models();
                            if !fresh_codex.is_empty() {
                                state.prefs.cached_codex_models = fresh_codex;
                            }
                            let fresh_claude = cached_claude_models();
                            if !fresh_claude.is_empty() {
                                state.prefs.cached_claude_models = fresh_claude;
                            }
                            let fresh_agy = cached_agy_models();
                            if !fresh_agy.is_empty() {
                                state.prefs.cached_agy_models = fresh_agy;
                            }
                            state.persist_prefs();
                            if let ActiveMenu::ModelPicker {
                                category,
                                filter,
                                cursor,
                                items,
                                ..
                            } = &state.active_menu
                            {
                                let cat = *category;
                                let filt = filter.clone();
                                let old_indices = filtered_model_indices(
                                    items,
                                    cat,
                                    &filt,
                                    &state.prefs.favorites,
                                );
                                let selected_key = old_indices
                                    .get(*cursor)
                                    .map(|&idx| (items[idx].provider, items[idx].model.clone()));
                                let (new_items, new_ollama) = state.build_model_options();
                                let new_indices = filtered_model_indices(
                                    &new_items,
                                    cat,
                                    &filt,
                                    &state.prefs.favorites,
                                );
                                let new_cursor = selected_key
                                    .and_then(|(p, m)| {
                                        new_indices.iter().position(|&idx| {
                                            new_items[idx].provider == p
                                                && new_items[idx].model == m
                                        })
                                    })
                                    .unwrap_or(0);
                                state.active_menu = ActiveMenu::ModelPicker {
                                    category: cat,
                                    filter: filt,
                                    cursor: new_cursor,
                                    items: new_items,
                                    ollama_live_count: new_ollama,
                                };
                                needs_redraw = true;
                            }
                        }
                        UiInputMsg::SubscriptionDone(result) => {
                            state.busy=false;
                            active_cancel=None;
                            state.status_line.clear();
                            match result {
                                Ok(text)=>state.push_notice(text,false),
                                Err(err)=>state.push_notice(err.to_string(),true),
                            }
                            needs_redraw=true;
                        }
                        UiInputMsg::AuthNotice {
                            text,
                            is_error,
                            refresh_models,
                        } => {
                            state.push_notice(text, is_error);
                            if refresh_models {
                                trigger_refresh(state.allow_external, true);
                            }
                            needs_redraw = true;
                        }
                        UiInputMsg::Key(kev) => {
                            for action in state.handle_key(kev) {
                                match action {
                                    TuiAction::CommitSlice { start, end } => {
                                        let (cols, _) = terminal_size();
                                        let safe_end = end.min(state.transcript.len());
                                        let safe_start = start.min(safe_end);
                                        let prior_lines = render::render_transcript_items(
                                            state.theme,
                                            state.density,
                                            &state.transcript[safe_start..safe_end],
                                            cols,
                                            color,
                                        );
                                        let mut out = io::stdout().lock();
                                        viewport.commit_turn(&mut out, &prior_lines, color)?;
                                    }
                                    TuiAction::ClearScreen => {
                                        let (cols, _) = terminal_size();
                                        let mut out = io::stdout().lock();
                                        viewport.clear_visible_screen(&mut out)?;
                                        emit_welcome_and_prior(
                                            &mut viewport,
                                            &mut out,
                                            &mut state,
                                            cols,
                                            color,
                                            basic_console,
                                        )?;
                                        needs_redraw = true;
                                    }
                                    TuiAction::Redraw => needs_redraw = true,
                                    TuiAction::Quit => {
                                        if let Some(c) = &active_cancel {
                                            c.cancel();
                                        }
                                        state.should_quit = true;
                                    }
                                    TuiAction::CancelRun => {
                                        if let Some(c) = &active_cancel {
                                            c.cancel();
                                        }
                                        needs_redraw = true;
                                    }
                                    TuiAction::RespondApproval { request_id, action_digest, approved } => {
                                        if let Some(handle) = &active_approval {
                                            handle.respond(request_id, action_digest, approved);
                                        }
                                        needs_redraw = true;
                                    }
                                    TuiAction::ResetServer => {
                                        cached_server = None;
                                        needs_redraw = true;
                                    }
                                    TuiAction::RefreshModels => {
                                        trigger_refresh(state.allow_external, true);
                                    }
                                    TuiAction::Subscriptions(args) => {
                                        let key=state.subscription_secret.take();
                                        let tx=oauth_base_tx.clone();
                                        let dir=state.data_dir.clone();
                                        let cancel=Cancel::default();
                                        active_cancel=Some(cancel.clone());
                                        state.busy=true;
                                        state.status_line="Подписки · проверка квоты · Esc отменить".into();
                                        std::thread::spawn(move||{
                                            let result=tokio::runtime::Builder::new_current_thread().enable_all().build()
                                                .map_err(anyhow::Error::from)
                                                .and_then(|rt|rt.block_on(crate::agent::subscriptions::command(&dir,&args,key,&cancel)));
                                            let _=tx.send(UiInputMsg::SubscriptionDone(result));
                                        });
                                        needs_redraw=true;
                                    }
                                    TuiAction::StartOpenRouterOAuth => {
                                        let oauth_tx = oauth_base_tx.clone();
                                        let oauth_data_dir = state.data_dir.clone();
                                        tokio::spawn(async move {
                                            let url_tx = oauth_tx.clone();
                                            let res = crate::agent::run_openrouter_oauth_pkce(
                                                &oauth_data_dir,
                                                None,
                                                None,
                                                true,
                                                Duration::from_secs(180),
                                                |auth_url| {
                                                    let _ = url_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "OpenRouter OAuth PKCE: перейдите по ссылке для входа:\n{auth_url}"
                                                        ),
                                                        is_error: false,
                                                        refresh_models: false,
                                                    });
                                                },
                                            )
                                            .await;
                                            match res {
                                                Ok(()) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: "OpenRouter подключён через OAuth PKCE: OPENROUTER_API_KEY сохранён в приватный .env (chmod 0600). Выберите модель через Ctrl+P → API (или `/provider openrouter`).".into(),
                                                        is_error: false,
                                                        refresh_models: true,
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!("OpenRouter OAuth PKCE не завершён: {e:#}"),
                                                        is_error: true,
                                                        refresh_models: false,
                                                    });
                                                }
                                            }
                                        });
                                        needs_redraw = true;
                                    }
                                    TuiAction::StartOAuthFlow { provider, device } => {
                                        let oauth_tx = oauth_base_tx.clone();
                                        let oauth_data_dir = state.data_dir.clone();
                                        tokio::spawn(async move {
                                            let Some(cfg) = crate::agent::load_oauth_client_config(
                                                &oauth_data_dir,
                                                &provider,
                                            ) else {
                                                let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                    text: format!(
                                                        "OAuth-клиент «{provider}» ещё не зарегистрирован. Выполните в терминале:\n  kaic auth oauth {provider} --client-id <CLIENT_ID>"
                                                    ),
                                                    is_error: true,
                                                    refresh_models: false,
                                                });
                                                return;
                                            };
                                            let cancel = Cancel::default();
                                            let res = if device
                                                || cfg.device_authorization_url.is_some()
                                                    && crate::agent::find_oauth_provider(&provider)
                                                        .is_some_and(|p| {
                                                            p.flow
                                                                == crate::agent::OAuthFlowKind::DeviceCode
                                                        })
                                            {
                                                let ch_tx = oauth_tx.clone();
                                                crate::agent::run_oauth_device_flow(
                                                    &oauth_data_dir,
                                                    &cfg,
                                                    Duration::from_secs(300),
                                                    &cancel,
                                                    |ch| {
                                                        let _ = ch_tx.send(UiInputMsg::AuthNotice {
                                                            text: format!(
                                                                "OAuth Device Code ({provider}): откройте {} и введите код: {}",
                                                                ch.verification_uri, ch.user_code
                                                            ),
                                                            is_error: false,
                                                            refresh_models: false,
                                                        });
                                                    },
                                                )
                                                .await
                                            } else {
                                                let url_tx = oauth_tx.clone();
                                                crate::agent::run_oauth_pkce_flow(
                                                    &oauth_data_dir,
                                                    &cfg,
                                                    true,
                                                    Duration::from_secs(180),
                                                    &cancel,
                                                    |url| {
                                                        let _ = url_tx.send(UiInputMsg::AuthNotice {
                                                            text: format!(
                                                                "OAuth PKCE ({provider}): перейдите по ссылке:\n{url}"
                                                            ),
                                                            is_error: false,
                                                            refresh_models: false,
                                                        });
                                                    },
                                                )
                                                .await
                                            };
                                            match res {
                                                Ok(_) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "OAuth «{provider}» подключён (oauth-tokens.json, chmod 0600)."
                                                        ),
                                                        is_error: false,
                                                        refresh_models: true,
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "OAuth «{provider}» не завершён: {e:#}"
                                                        ),
                                                        is_error: true,
                                                        refresh_models: false,
                                                    });
                                                }
                                            }
                                        });
                                        needs_redraw = true;
                                    }
                                    TuiAction::RefreshOAuth { provider } => {
                                        let oauth_tx = oauth_base_tx.clone();
                                        let oauth_data_dir = state.data_dir.clone();
                                        tokio::spawn(async move {
                                            match crate::agent::refresh_oauth_token(
                                                &oauth_data_dir,
                                                &provider,
                                            )
                                            .await
                                            {
                                                Ok(tok) => {
                                                    let exp = tok
                                                        .expires_at_epoch_secs
                                                        .map(|e| format!(" (истекает epoch {e})"))
                                                        .unwrap_or_default();
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "OAuth-токен «{provider}» обновлён{exp}."
                                                        ),
                                                        is_error: false,
                                                        refresh_models: true,
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "Ошибка обновления OAuth «{provider}»: {e:#}"
                                                        ),
                                                        is_error: true,
                                                        refresh_models: false,
                                                    });
                                                }
                                            }
                                        });
                                        needs_redraw = true;
                                    }
                                    TuiAction::TestApiAuth { provider, endpoint } => {
                                        let oauth_tx = oauth_base_tx.clone();
                                        let oauth_data_dir = state.data_dir.clone();
                                        tokio::spawn(async move {
                                            let (kind, default_ep) =
                                                if let Some(p) =
                                                    crate::agent::find_cloud_provider(&provider)
                                                {
                                                    (p.provider_kind, p.base_url.to_string())
                                                } else if let Some(p) =
                                                    crate::agent::find_oauth_provider(&provider)
                                                {
                                                    (
                                                        p.default_api_kind,
                                                        p.default_api_endpoint.to_string(),
                                                    )
                                                } else if let Some(tok) =
                                                    crate::agent::load_oauth_token(
                                                        &oauth_data_dir,
                                                        &provider,
                                                    )
                                                {
                                                    (tok.api_kind, tok.api_endpoint)
                                                } else {
                                                    match ProviderKind::parse_str(&provider) {
                                                        Ok(k) => (k, String::new()),
                                                        Err(e) => {
                                                            let _ = oauth_tx.send(
                                                                UiInputMsg::AuthNotice {
                                                                    text: format!("{e:#}"),
                                                                    is_error: true,
                                                                    refresh_models: false,
                                                                },
                                                            );
                                                            return;
                                                        }
                                                    }
                                                };
                                            let ep = endpoint.unwrap_or(default_ep);
                                            match crate::agent::probe_api_backend_auth(
                                                kind,
                                                &ep,
                                                crate::agent::load_oauth_token(
                                                    &oauth_data_dir,
                                                    &provider,
                                                )
                                                .map(|_| provider.as_str()),
                                                Some(&oauth_data_dir),
                                                true,
                                            )
                                            .await
                                            {
                                                Ok(rep) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "Auth test `{provider}` [{}]: {}",
                                                            rep.auth_method, rep.message
                                                        ),
                                                        is_error: !rep.ok,
                                                        refresh_models: false,
                                                    });
                                                }
                                                Err(e) => {
                                                    let _ = oauth_tx.send(UiInputMsg::AuthNotice {
                                                        text: format!(
                                                            "Auth test `{provider}` ошибка: {e:#}"
                                                        ),
                                                        is_error: true,
                                                        refresh_models: false,
                                                    });
                                                }
                                            }
                                        });
                                        needs_redraw = true;
                                    }
                                    action
                                    @ (TuiAction::RunPrompt(_)
                                    | TuiAction::RunAgent(_)
                                    | TuiAction::RunQuickChat(_)
                                    | TuiAction::RunAdaptiveSwarm { .. }
                                    | TuiAction::RunArena { .. }
                                    | TuiAction::ResumeCheckpoint { .. }) => {
                                        let (prompt, kind, arena_spec, resume_cp_id) = match action {
                                            TuiAction::RunPrompt(text) => (text, TurnKind::Auto, None, None),
                                            TuiAction::RunAgent(text) => (text, TurnKind::Agent, None, None),
                                            TuiAction::RunQuickChat(text) => (text, TurnKind::QuickChat, None, None),
                                            TuiAction::RunAdaptiveSwarm { prompt, width } => {
                                                (prompt, TurnKind::AdaptiveSwarm(width), None, None)
                                            }
                                            TuiAction::RunArena { task, specs, check_command } => {
                                                (task, TurnKind::Agent, Some((specs, check_command)), None)
                                            }
                                            TuiAction::ResumeCheckpoint { task_id } => {
                                                (String::new(), TurnKind::Agent, None, Some(task_id))
                                            }
                                            _ => unreachable!(),
                                        };
                                        let cancel = Cancel::default();
                                        let (gate, handle) = ApprovalGate::interactive();
                                        active_cancel = Some(cancel.clone());
                                        active_approval = Some(handle);
                                        let kind = if arena_spec.is_some() || resume_cp_id.is_some() {
                                            kind
                                        } else {
                                            state.take_swarm(kind)
                                        };
                                        let mut request = make_turn_request(&state, prompt, kind, cached_server.take(), cancel, gate);
                                        state.live_effort_control = Some(request.live_effort.clone());
                                        state.pause_signal = Some(request.pause_signal.clone());
                                        request.arena_spec = arena_spec;
                                        request.resume_checkpoint_id = resume_cp_id;
                                        if turn_tx.send(request).is_err() {
                                            active_cancel = None;
                                            active_approval = None;
                                            state.finish_run(Err(anyhow::anyhow!("Рабочий поток KAIC завершился")));
                                        }
                                        needs_redraw = true;
                                    }
                                }
                            }
                        }
                    }
                }
                Some(rmsg) = run_rx.recv() => {
                    match rmsg {
                        RunnerMsg::Stream(sev) => {
                            if matches!(&sev, AgentStreamEvent::SeatUpdate(_))
                                && active_cancel.as_ref().is_some_and(Cancel::is_cancelled)
                            {
                                continue;
                            }
                            state.apply_stream_event(sev);
                            needs_redraw = true;
                        }
                        RunnerMsg::BackendReady {
                            badge,
                            fallback_notice,
                            context_limit,
                        } => {
                            state.active_compute_badge = Some(badge);
                            if let Some(limit) = context_limit {
                                state.apply_effective_context_limit(limit);
                            }
                            if let Some(note) = fallback_notice {
                                state.push_notice(note, false);
                            }
                            needs_redraw = true;
                        }
                        RunnerMsg::ScoutApplied {
                            saved_tokens,
                            calls_avoided,
                            matched_skills,
                        } => {
                            if saved_tokens > 0 {
                                state.quota_ledger.record_scout_savings(
                                    saved_tokens,
                                    0,
                                    calls_avoided,
                                );
                                let _ = state.quota_ledger.save(&state.data_dir);
                            }
                            state.auto_matched_skills = matched_skills;
                            needs_redraw = true;
                        }
                        RunnerMsg::Finished { result, server } => {
                            cached_server = server;
                            active_cancel = None;
                            active_approval = None;
                            state.finish_run(result);
                            needs_redraw = true;
                        }
                        RunnerMsg::ArenaFinished { report, server } => {
                            cached_server = server;
                            active_cancel = None;
                            active_approval = None;
                            state.finish_arena(report);
                            needs_redraw = true;
                        }
                    }
                }
            }
        }

        if let Some(cancel) = active_cancel.take() {
            cancel.cancel();
            // Дожидаемся отмены активного хода и забираем ManagedServer, чтобы
            // остановить llama-server до выхода потока kaic-turn: PR_SET_PDEATHSIG
            // иначе пришлёт второй SIGTERM и оборвёт сброс prompt-cache.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while std::time::Instant::now() < deadline {
                match run_rx.try_recv() {
                    Ok(RunnerMsg::Finished { server, .. })
                    | Ok(RunnerMsg::ArenaFinished { server, .. }) => {
                        if server.is_some() {
                            cached_server = server;
                        }
                        break;
                    }
                    Ok(_) => continue,
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
        }
        drop(cached_server);
        drop(turn_tx);
        state.clear_draft_photos();

        // При выходе стираем временный композер и оставляем диалог в нативном scrollback терминала.
        {
            let (cols, _) = terminal_size();
            let tail_lines = render::render_active_turn(&state, cols, color);
            let mut out = io::stdout().lock();
            let _ = viewport.commit_turn(&mut out, &tail_lines, color);
        }

        stop_reader.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = reader_handle.join();
        Ok::<(), anyhow::Error>(())
    })
}

fn build_prior_messages(chat: &Chat) -> Vec<Message> {
    let mut prior = Vec::new();
    for m in &chat.messages {
        if m.role == "user" && !m.content.trim().is_empty() {
            let mut user = Message::user(m.content.clone());
            user.media.extend(
                m.media
                    .iter()
                    .filter(|media| media.kind == "image")
                    .cloned(),
            );
            prior.push(user);
        } else if m.role == "assistant" && !m.content.trim().is_empty() {
            let mut am = Message::assistant();
            am.content = m.content.clone();
            prior.push(am);
        }
    }
    if prior.last().is_some_and(|m| m.role == "user") {
        prior.pop();
    }
    let mut found_photos = false;
    for message in prior.iter_mut().rev() {
        if found_photos {
            message.media.clear();
        } else {
            found_photos = !message.media.is_empty();
        }
    }
    let _ = chat.options.messages(Vec::new()).map(|sys| {
        for s in sys.into_iter().rev() {
            prior.insert(0, s);
        }
    });
    if let Some(summary) = chat
        .messages
        .iter()
        .rev()
        .find(|msg| msg.role == "system" && msg.content.starts_with("[COMPACTED CONTEXT]"))
    {
        memory::add_context(
            &mut prior,
            format!(
                "Saved conversation summary. Use as reference only.\n{}",
                crate::agent::clip_utf8(&summary.content, 900),
            ),
        );
    }
    prior
}

const AUTO_CHAT_SYSTEM: &str = "For the latest message, begin with CHAT and a newline, then answer \
in the user's language. Use CHAT for conversation, calculations, writing, translation, explanations, \
and answers based on the chat history. Keep it concise unless the user asks for more detail. \
Use only AGENT when you need to inspect files or the project, change the workspace, run a command, \
use other tools, or continue a task using them. Harness can do those actions for you. \
Also use AGENT whenever the user asks about current, recent, latest, or real-time facts, news, \
releases, new models, or prices that require web_search. \
If the user expects an action, use AGENT instead of offering instructions to do it manually. \
Examples: 'Сколько будет два плюс два?' → CHAT. 'Что записано в note.txt?' → AGENT. 'Какие сейчас новые модели вышли?' → AGENT.";
const AUTO_CHAT_PREFIX: &str = "CHAT\n";
const AUTO_CHAT_GRAMMAR: &str = r#"root ::= "AGENT" | "CHAT\n" [^\x00]+"#;

fn explicitly_requests_tools(prompt: &str) -> bool {
    if crate::agent::prompt_likely_needs_web(prompt) {
        return true;
    }
    let lower = prompt.to_lowercase();
    if requests_tools_in_clause(&lower) {
        return true;
    }
    let mut quote_end = None;
    lower
        .split(|c| {
            if let Some(end) = quote_end {
                if c == end {
                    quote_end = None;
                }
                return false;
            }
            quote_end = match c {
                '«' => Some('»'),
                '“' => Some('”'),
                '"' | '`' => Some(c),
                _ => None,
            };
            matches!(c, ',' | ':' | ';' | '\n')
        })
        .any(requests_tools_in_clause)
}

fn requests_tools_in_clause(clause: &str) -> bool {
    if clause.trim_start().starts_with(['«', '“', '"', '`']) {
        return false;
    }
    let mut words = clause
        .split_whitespace()
        .map(|word| word.trim_matches(|c| ",:;!?«»\"'`()[]".contains(c)))
        .skip_while(|word| {
            matches!(
                *word,
                "" | "ну"
                    | "давай"
                    | "вот"
                    | "теперь"
                    | "пожалуйста"
                    | "ты"
                    | "можешь"
                    | "сможешь"
                    | "попробуй"
                    | "please"
                    | "can"
                    | "could"
                    | "you"
                    | "try"
                    | "to"
                    | "now"
            )
        });
    let Some(action) = words.next() else {
        return false;
    };
    if matches!(action, "запусти" | "запустить" | "выполни" | "выполнить")
    {
        return words.next().is_some();
    }
    [
        "прочитай",
        "прочесть",
        "прочитать",
        "открой",
        "открыть",
        "посмотри",
        "покажи",
        "перечисли",
        "проверь",
        "проведи",
        "создай",
        "создать",
        "сделай",
        "запиши",
        "записать",
        "сохрани",
        "сохранить",
        "добавь",
        "измени",
        "исправь",
        "удали",
        "read",
        "open",
        "inspect",
        "show",
        "list",
        "create",
        "write",
        "save",
        "edit",
        "fix",
        "delete",
        "run",
    ]
    .contains(&action)
        && words.any(|word| {
            names_workspace_target(word)
                || (action == "run"
                    && matches!(word, "test" | "tests" | "command" | "cargo" | "make"))
        })
}

fn names_workspace_target(word: &str) -> bool {
    ["файл", "папк", "каталог", "репозитор", "скилл", "навык"]
        .iter()
        .any(|stem| word.starts_with(stem))
        || matches!(
            word,
            "file"
                | "files"
                | "folder"
                | "directory"
                | "repo"
                | "repository"
                | "workspace"
                | "skill"
                | "skills"
                | "содержимое"
                | "readme"
                | "makefile"
                | "dockerfile"
        )
        || word
            .trim_end_matches('.')
            .rsplit_once('.')
            .is_some_and(|(name, ext)| {
                !name.is_empty()
                    && !name.contains("://")
                    && matches!(
                        ext,
                        "txt"
                            | "md"
                            | "rs"
                            | "toml"
                            | "json"
                            | "py"
                            | "sh"
                            | "yaml"
                            | "yml"
                            | "c"
                            | "cpp"
                            | "h"
                            | "log"
                    )
            })
}

fn clearly_conversational(prompt: &str) -> bool {
    let lower = prompt.trim().to_lowercase();
    let text = lower.trim_end_matches(['.', '!', '?']);
    matches!(
        text,
        "привет"
            | "здравствуй"
            | "здравствуйте"
            | "как дела"
            | "спасибо"
            | "hello"
            | "hi"
            | "thanks"
    ) || ([
        "сколько будет ",
        "прибавь ",
        "что такое ",
        "how much is ",
        "what is the result of ",
    ]
    .iter()
    .any(|prefix| text.starts_with(prefix))
        && !text
            .split_whitespace()
            .any(|w| names_workspace_target(w.trim_matches(['`', '"', ',', '.']))))
}

fn continues_task(prompt: &str) -> bool {
    let lower = prompt.trim().to_lowercase();
    let text = lower.trim_end_matches(['.', '!', '?', ' ']);
    [
        "да",
        "давай",
        "ну давай",
        "ну давай пробуй",
        "давай попробуй",
        "попробуй",
        "попробуй ещё раз",
        "попробуй еще раз",
        "пробуй",
        "продолжай",
        "продолжи",
        "делай",
        "сделай это",
        "ты можешь",
        "можешь",
        "да, попробуй",
        "да, продолжай",
        "да, делай",
        "go ahead",
        "do it",
        "try it",
        "try again",
    ]
    .contains(&text)
        || [
            "ты можешь, я дал",
            "ты можешь, я разрешил",
            "можешь, просто ты даже",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
}

fn pending_tool_request<'a>(prompt: &str, history: &'a [Message]) -> Option<&'a str> {
    let mut latest = prompt;
    for message in history.iter().rev() {
        if !continues_task(latest) {
            break;
        }
        if message.role == "assistant"
            && (!message.changed_files.is_empty()
                || message
                    .agent_events
                    .iter()
                    .any(|event| matches!(event, AgentEvent::ToolResult { ok: true, .. })))
        {
            break;
        }
        if message.role == "user" {
            if explicitly_requests_tools(&message.content) {
                return Some(&message.content);
            }
            latest = &message.content;
        }
    }
    None
}

fn make_turn_request(
    state: &TuiState,
    mut prompt: String,
    mut kind: TurnKind,
    server: Option<ManagedServer>,
    cancel: Cancel,
    gate: ApprovalGate,
) -> TurnRequest {
    let chat = state.active_chat();
    let media = chat
        .messages
        .iter()
        .rev()
        .nth(1)
        .filter(|m| m.role == "user")
        .map(|m| m.media.clone())
        .unwrap_or_default();
    let mut prior_messages = build_prior_messages(chat);
    if !media.is_empty() || kind == TurnKind::QuickChat {
        for message in &mut prior_messages {
            message.media.clear();
        }
    }
    if kind == TurnKind::Auto {
        let history = &chat.messages[..chat.messages.len().saturating_sub(2)];
        if explicitly_requests_tools(&prompt)
            || (state.standalone
                && (memory::learning_candidate(&prompt) || crate::video::requested(&prompt)))
        {
            kind = TurnKind::Agent;
        } else if let Some(previous) = pending_tool_request(&prompt, history) {
            kind = TurnKind::Agent;
            prompt = format!(
                "Продолжи запрос пользователя с инструментами Harness и действующими политиками.\n\nЗапрос: {previous}\n\nУточнение пользователя: {prompt}"
            );
        } else if state.limits.evidence.is_some()
            || !state.limits.expected_files.is_empty()
            || state.dynamic_interaction_enabled && !clearly_conversational(&prompt)
        {
            kind = TurnKind::Agent;
        }
    }
    if (!media.is_empty() || prior_messages.iter().any(|m| !m.media.is_empty()))
        && !matches!(kind, TurnKind::Swarm(_) | TurnKind::AdaptiveSwarm(_))
    {
        kind = TurnKind::Agent;
    }
    let mut limits = state.limits.clone();
    limits.execution_mode = state.execution_mode;
    if limits.checkpoint_dir.is_none() {
        limits.checkpoint_dir = Some(state.data_dir.join("checkpoints"));
    }
    if state.execution_mode.is_persistent() {
        limits.max_wall_secs = 0;
        limits.max_steps = 0;
        limits.max_total_tool_calls = 0;
    }
    if kind == TurnKind::QuickChat {
        limits.evidence = None;
        limits.expected_files.clear();
    }
    let native_effort = state.active_native_effort();
    let live_effort = LiveEffortControl::new(native_effort.clone());
    let pause_signal = PauseSignal::new();
    limits.live_effort = Some(live_effort.clone());
    limits.pause_signal = Some(pause_signal.clone());
    let swarm_role_efforts: std::collections::HashMap<String, String> = state
        .swarm_role_efforts
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    TurnRequest {
        standalone: state.standalone,
        cfg: state.current_as_config(),
        effort: state.effort,
        native_effort,
        live_effort,
        pause_signal,
        swarm_role_efforts,
        resume_checkpoint_id: None,
        prompt,
        media,
        kind,
        prior_messages,
        context_archived: chat.context_archived,
        limits,
        server,
        cancel,
        gate,
        quota_saver_mode: state.prefs.quota_saver_mode,
        auto_skills_enabled: state.prefs.auto_skills_enabled,
        active_skills: state.active_skills.clone(),
        arena_spec: None,
    }
}

enum ChatRoute {
    Pending(String),
    Chat,
    Agent,
}

impl ChatRoute {
    fn text(&mut self, text: String) -> Option<String> {
        match self {
            Self::Chat => Some(text),
            Self::Agent => None,
            Self::Pending(prefix) => {
                prefix.push_str(&text);
                if let Some(answer) = prefix.strip_prefix(AUTO_CHAT_PREFIX) {
                    let answer = answer.to_string();
                    *self = Self::Chat;
                    Some(answer)
                } else {
                    if !AUTO_CHAT_PREFIX.starts_with(prefix.as_str()) {
                        *self = Self::Agent;
                    }
                    None
                }
            }
        }
    }
}

async fn try_local_chat(
    server: &mut ManagedServer,
    mut messages: Vec<Message>,
    prompt: &str,
    automatic: bool,
    compactions: u32,
    cancel: &Cancel,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> Result<Option<AgentRunResult>> {
    let mut route = if automatic {
        // Keep a single system message for templates that require it.
        if let Some(system) = messages.first_mut().filter(|m| m.role == "system") {
            system.content = format!("{AUTO_CHAT_SYSTEM}\n\n{}", system.content);
        } else {
            let mut system = Message::user(AUTO_CHAT_SYSTEM.into());
            system.role = "system".into();
            messages.insert(0, system);
        }
        ChatRoute::Pending(String::new())
    } else {
        ChatRoute::Chat
    };
    messages.push(Message::user(prompt.to_string()));
    let status = if automatic {
        "Модель читает запрос…"
    } else {
        "Короткий ответ…"
    };
    emit(AgentStreamEvent::Status(status.into()));
    let wire: Vec<_> = messages
        .iter()
        .map(|message| serde_json::json!({"role": message.role, "content": message.content}))
        .collect();
    emit(AgentStreamEvent::ContextUsage(context::context_metrics(
        &wire,
        server.profile.context as usize,
        compactions,
    )));
    let mut run = AgentRunResult::default();
    let on_event = |event| match event {
        StreamEvent::Text(text) => {
            if let Some(text) = route.text(text).filter(|text| !text.is_empty()) {
                run.final_text.push_str(&text);
                emit(AgentStreamEvent::TextDelta(text));
            }
        }
        StreamEvent::Timings {
            tokens,
            tps,
            seconds,
        } if matches!(route, ChatRoute::Chat) => emit(AgentStreamEvent::Metrics {
            tokens,
            tps,
            seconds,
        }),
        _ => {}
    };
    let response = if automatic {
        server
            .chat_with_grammar(&messages, 1024, AUTO_CHAT_GRAMMAR, cancel, on_event)
            .await
    } else {
        server.chat(&messages, 96, cancel, on_event).await
    };
    if cancel.is_cancelled() {
        run.cancelled = true;
    } else if automatic && run.final_text.is_empty() {
        return Ok(None);
    } else {
        response?;
    }
    Ok(Some(run))
}

fn compact_turn_history(
    prior: &mut Vec<Message>,
    prompt: &str,
    context_limit: usize,
    archived: usize,
    emit: &mut dyn FnMut(AgentStreamEvent),
) -> bool {
    // Leave room for the current prompt, generated answer and template overhead.
    let reserve = (context_limit / 2).min(2_048);
    let budget = context_limit.saturating_sub(prompt.len().saturating_add(reserve));
    if let Some(summary) = memory::compact_session(prior, prompt, budget, archived) {
        emit(AgentStreamEvent::Status(format!(
            "{} {} → {}",
            tr(
                "Restored context from the saved conversation · tokens",
                "Контекст восстановлен из сохранённого разговора · токены"
            ),
            summary.tokens_before,
            summary.tokens_after,
        )));
        true
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_tui_agent(
    kind: TurnKind,
    backend: &mut dyn crate::agent::AgentModelBackend,
    workspace: &Path,
    prompt: &Message,
    history: &[Message],
    file_policy: AgentPolicy,
    exec_policy: ExecPolicy,
    limits: AgentLimits,
    quota_mode: QuotaSaverMode,
    swarm_role_efforts: &std::collections::HashMap<String, String>,
    resume_checkpoint_id: Option<&str>,
    cancel: &Cancel,
    gate: &ApprovalGate,
    sink: &mut dyn FnMut(AgentStreamEvent),
) -> Result<AgentRunResult> {
    if let Some(cp_id) = resume_checkpoint_id {
        let cp_dir = limits
            .checkpoint_dir
            .clone()
            .unwrap_or_else(|| workspace.join(".kaic/checkpoints"));
        return resume_agent_from_checkpoint(
            &cp_dir, cp_id, backend, workspace, None, limits, cancel, gate, sink,
        )
        .await;
    }
    match kind {
        TurnKind::Swarm(width) => {
            crate::agent::run_swarm(
                width,
                backend,
                workspace,
                prompt,
                history,
                file_policy,
                exec_policy,
                limits,
                cancel,
                gate,
                sink,
            )
            .await
        }
        TurnKind::AdaptiveSwarm(width) => {
            run_tui_adaptive_swarm_with_efforts(
                width,
                backend,
                std::collections::HashMap::new(),
                workspace,
                prompt,
                history,
                file_policy,
                exec_policy,
                limits,
                quota_mode,
                swarm_role_efforts,
                cancel,
                gate,
                sink,
            )
            .await
        }
        _ => {
            run_agent_with_message(
                backend,
                workspace,
                prompt,
                history,
                file_policy,
                exec_policy,
                limits,
                cancel,
                gate,
                sink,
            )
            .await
        }
    }
}

fn build_backend_for_arena_spec(
    spec: &ArenaCandidateSpec,
    cfg: &TuiConfig,
    effort: ReasoningEffort,
    limits: &AgentLimits,
    _standalone: bool,
) -> Result<Box<dyn crate::agent::AgentModelBackend>> {
    match spec.provider {
        ProviderKind::OllamaLocal => {
            let ep = if spec.endpoint.trim().is_empty() {
                "http://127.0.0.1:11434"
            } else {
                spec.endpoint.trim()
            };
            let ctx = limits.max_context_tokens.clamp(512, 262_144) as u32;
            Ok(Box::new(OllamaBackend::new(ep, spec.model.clone(), ctx)?))
        }
        ProviderKind::OpenAiCompat => {
            let auth = crate::agent::resolve_api_auth(
                ProviderKind::OpenAiCompat,
                spec.endpoint.trim(),
                None,
                Some(&cfg.data_dir),
            );
            let backend = OpenAiCompatBackend::new(
                spec.endpoint.trim(),
                spec.model.clone(),
                None,
                cfg.allow_external,
            )?
            .with_auth(auth)
            .with_effort(effort);
            Ok(Box::new(backend))
        }
        ProviderKind::AnthropicApi => {
            let ep = if spec.endpoint.trim().is_empty() {
                "https://api.anthropic.com"
            } else {
                spec.endpoint.trim()
            };
            let auth = crate::agent::resolve_api_auth(
                ProviderKind::AnthropicApi,
                ep,
                None,
                Some(&cfg.data_dir),
            );
            Ok(Box::new(AnthropicApiBackend::new_with_auth(
                ep,
                spec.model.clone(),
                auth,
                cfg.allow_external,
            )?))
        }
        ProviderKind::GeminiApi => {
            let ep = if spec.endpoint.trim().is_empty() {
                "https://generativelanguage.googleapis.com"
            } else {
                spec.endpoint.trim()
            };
            let auth = crate::agent::resolve_api_auth(
                ProviderKind::GeminiApi,
                ep,
                None,
                Some(&cfg.data_dir),
            );
            Ok(Box::new(GeminiApiBackend::new(
                ep,
                spec.model.clone(),
                auth,
                cfg.allow_external,
            )?))
        }
        ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli => {
            if cfg.pure_models_only {
                bail!(
                    "Включён режим только чистых моделей (/pure on): сторонние CLI-оболочки отключены. Выберите локальную модель или прямой API (Ctrl+P), либо отключите режим командой /pure off."
                );
            }
            let backend = crate::agent::CliModelBackend::new(
                spec.provider,
                normalize_cli_model_arg(spec.provider, &spec.model),
                effort,
                cfg.workspace.clone(),
                cfg.allow_external,
            )?
            .with_subscription_dir(&cfg.data_dir)
            .for_subscription();
            Ok(Box::new(backend))
        }
        ProviderKind::LocalLlama => {
            bail!(
                "Для `/arena` с локальными GGUF используйте Ollama (`ollama`) или укажите две модели/API"
            )
        }
    }
}

async fn execute_agent_turn(
    request: TurnRequest,
    tx: &tokio::sync::mpsc::UnboundedSender<RunnerMsg>,
) {
    let TurnRequest {
        standalone,
        cfg,
        effort,
        native_effort,
        live_effort,
        pause_signal: _,
        swarm_role_efforts,
        resume_checkpoint_id,
        prompt,
        media,
        kind,
        mut prior_messages,
        context_archived,
        mut limits,
        mut server,
        cancel,
        gate,
        quota_saver_mode,
        auto_skills_enabled,
        active_skills,
        arena_spec,
    } = request;

    if let Some((specs, check_cmd)) = arena_spec {
        let mut slots = Vec::with_capacity(specs.len());
        let _ = tx.send(RunnerMsg::Stream(AgentStreamEvent::Status(format!(
            "Арена моделей: запуск {} кандидатов…",
            specs.len()
        ))));
        for spec in specs {
            if spec.provider == ProviderKind::LocalLlama
                && let Some(srv) = server.as_ref()
            {
                let ep = srv.endpoint.route("/").to_string();
                let b = OpenAiCompatBackend::new(&ep, spec.model.clone(), None, true)
                    .map(|backend| Box::new(backend) as Box<dyn crate::agent::AgentModelBackend>);
                if let Ok(backend) = b {
                    slots.push(ArenaBackendSlot { spec, backend });
                    continue;
                }
            }
            match build_backend_for_arena_spec(&spec, &cfg, effort, &limits, standalone) {
                Ok(backend) => slots.push(ArenaBackendSlot { spec, backend }),
                Err(e) => {
                    let _ = tx.send(RunnerMsg::ArenaFinished {
                        report: Err(e),
                        server,
                    });
                    return;
                }
            }
        }
        let report = run_arena(
            &cfg.workspace,
            &prompt,
            check_cmd.as_deref(),
            slots,
            limits,
            &cancel,
        )
        .await;
        let _ = tx.send(RunnerMsg::ArenaFinished { report, server });
        return;
    }

    let mut prompt = Message::user(prompt);
    prompt.media = media;
    let has_photos = !prompt.media.is_empty() || prior_messages.iter().any(|m| !m.media.is_empty());
    let mut sink = |ev: AgentStreamEvent| {
        let _ = tx.send(RunnerMsg::Stream(ev));
    };
    let local = matches!(
        cfg.provider,
        ProviderKind::LocalLlama | ProviderKind::OllamaLocal
    );
    let is_cloud = !local;

    let mut matched_ids = Vec::new();
    if auto_skills_enabled && kind != TurnKind::QuickChat {
        let matches = match_skills_for_prompt(&cfg.workspace, &prompt.content, 2);
        for m in matches {
            if !active_skills.iter().any(|a| a == &m.entry.id) {
                matched_ids.push(m.entry.id);
            }
        }
        if !matched_ids.is_empty() {
            let max_chars = if local { 1800 } else { 3200 };
            let (bundle, included) =
                build_compact_skill_bundle(&cfg.workspace, &matched_ids, max_chars);
            if !bundle.is_empty() {
                let mut sys = Message::user(format!(
                    "[KAIC AUTO-SKILLS ({})]\n{bundle}",
                    included.join(", ")
                ));
                sys.role = "system".into();
                prior_messages.push(sys);
                matched_ids = included;
            }
        }
    }

    let mut scout_saved_tokens = 0u64;
    let mut scout_calls_avoided = 0u64;
    if quota_saver_mode != QuotaSaverMode::Off
        && kind != TurnKind::QuickChat
        && (is_cloud || matches!(kind, TurnKind::Swarm(_)))
        && let Some(brief) = prepare_scout_brief(
            &cfg.workspace,
            &prompt.content,
            quota_saver_mode,
            is_cloud,
            0,
        )
    {
        scout_saved_tokens = brief.raw_tokens_est.saturating_sub(brief.brief_tokens);
        scout_calls_avoided = brief.estimated_calls_saved;
        let mut sys = Message::user(brief.prompt_injection);
        sys.role = "system".into();
        prior_messages.push(sys);
    }
    if scout_saved_tokens > 0 || !matched_ids.is_empty() {
        let _ = tx.send(RunnerMsg::ScoutApplied {
            saved_tokens: scout_saved_tokens,
            calls_avoided: scout_calls_avoided,
            matched_skills: matched_ids,
        });
    }
    if standalone || local {
        match memory::capture_introduction(&cfg.data_dir, &prompt.content) {
            Ok(true) => sink(AgentStreamEvent::Status(
                tr(
                    "Saved your introduction to profile memory",
                    "Знакомство сохранено в памяти профиля",
                )
                .into(),
            )),
            Ok(false) => {}
            Err(error) => sink(AgentStreamEvent::Status(format!(
                "Память недоступна: {error:#}"
            ))),
        }
    }
    if local
        && let Err(error) = memory::enrich(
            &cfg.data_dir,
            &cfg.workspace,
            &prompt.content,
            &mut prior_messages,
        )
    {
        sink(AgentStreamEvent::Status(format!(
            "Память недоступна: {error:#}"
        )));
    }
    limits.video_tools = standalone;
    if local || standalone {
        limits.memory_data_dir = Some(cfg.data_dir.clone());
    }
    if cfg.provider != ProviderKind::LocalLlama {
        compact_turn_history(
            &mut prior_messages,
            &prompt.content,
            limits.max_context_tokens,
            context_archived,
            &mut sink,
        );
    }
    let result = match cfg.provider {
        ProviderKind::LocalLlama => {
            let (models, _) = catalog::discover_with_workspace(
                Path::new(catalog::MODEL_ROOT),
                Some(&cfg.data_dir),
                Some(&cfg.workspace),
            );
            let found = models.iter().find(|m| {
                m.loadable()
                    && m.kind() == catalog::ModelKind::Text
                    && (m.alias() == cfg.model
                        || m.repo == cfg.model
                        || m.path.to_str() == Some(cfg.model.as_str())
                        || m.filename == cfg.model)
            });
            match found {
                None => Err(anyhow::anyhow!(
                    "Проверенная GGUF-модель «{}» не найдена (откройте /model для выбора)",
                    cfg.model
                )),
                Some(model) => {
                    let projector = if has_photos {
                        match photo_projector(model) {
                            Ok(projector) => Some(projector),
                            Err(error) => {
                                let _ = tx.send(RunnerMsg::Finished {
                                    result: Err(error),
                                    server,
                                });
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    let device = cfg.device_override.unwrap_or_else(ComputeDevice::from_env);
                    let default_unrestricted_ctx = AgentLimits::unlimited().max_context_tokens;
                    let requested_ctx = if limits.max_context_tokens == default_unrestricted_ctx {
                        catalog::live_profile(&model.repo)
                            .ok()
                            .map(|p| p.context)
                            .filter(|&c| c >= 8192)
                            .unwrap_or_else(|| {
                                limits.max_context_tokens.clamp(4096, 262_144) as u32
                            })
                    } else {
                        limits.max_context_tokens.clamp(4096, 262_144) as u32
                    };
                    if !server.as_mut().is_some_and(|s| {
                        s.matches_with_device(model, requested_ctx, device)
                            && projector.as_deref().is_none_or(|p| s.has_projector(p))
                    }) {
                        server.take();
                        let _ = tx.send(RunnerMsg::Stream(AgentStreamEvent::Status(format!(
                            "Загрузка {}…",
                            model.alias()
                        ))));
                        let tx_status = tx.clone();
                        match ManagedServer::start_with_projector(
                            model,
                            requested_ctx,
                            device,
                            projector.as_deref(),
                            &cancel,
                            |st| {
                                let _ =
                                    tx_status.send(RunnerMsg::Stream(AgentStreamEvent::Status(st)));
                            },
                        )
                        .await
                        {
                            Ok(s) => {
                                let fallback_notice = match &s.backend {
                                    ActiveBackend::CpuFallback { reason } => Some(format!(
                                        "Автопереход на CPU для {} ({reason}).",
                                        model.alias()
                                    )),
                                    _ => None,
                                };
                                let _ = tx.send(RunnerMsg::BackendReady {
                                    badge: s.backend.short_badge().to_string(),
                                    fallback_notice,
                                    context_limit: Some(s.profile.context as usize),
                                });
                                server = Some(s);
                            }
                            Err(e) => {
                                let _ = tx.send(RunnerMsg::Finished {
                                    result: Err(e),
                                    server: None,
                                });
                                return;
                            }
                        }
                    } else if let Some(s) = server.as_ref() {
                        let _ = tx.send(RunnerMsg::BackendReady {
                            badge: s.backend.short_badge().to_string(),
                            fallback_notice: None,
                            context_limit: Some(s.profile.context as usize),
                        });
                    }
                    let srv_ref = server.as_mut().unwrap();
                    let compacted = compact_turn_history(
                        &mut prior_messages,
                        &prompt.content,
                        srv_ref.profile.context as usize,
                        context_archived,
                        &mut sink,
                    );
                    let chat = if matches!(
                        kind,
                        TurnKind::Agent | TurnKind::Swarm(_) | TurnKind::AdaptiveSwarm(_)
                    ) {
                        Ok(None)
                    } else {
                        try_local_chat(
                            srv_ref,
                            prior_messages.clone(),
                            &prompt.content,
                            kind == TurnKind::Auto,
                            u32::from(compacted),
                            &cancel,
                            &mut sink,
                        )
                        .await
                    };
                    match chat {
                        Ok(Some(run)) => Ok(run),
                        Err(error) => Err(error),
                        Ok(None) => {
                            sink(AgentStreamEvent::Status(
                                "Harness готовит инструменты…".into(),
                            ));
                            let mut turn_limits = limits;
                            turn_limits.max_context_tokens = srv_ref.profile.context as usize;
                            let mut backend =
                                ManagedServerBackend::new(srv_ref, model.alias().into());
                            run_tui_agent(
                                kind,
                                &mut backend,
                                &cfg.workspace,
                                &prompt,
                                &prior_messages,
                                cfg.policy,
                                cfg.exec_policy,
                                turn_limits,
                                quota_saver_mode,
                                &swarm_role_efforts,
                                resume_checkpoint_id.as_deref(),
                                &cancel,
                                &gate,
                                &mut sink,
                            )
                            .await
                        }
                    }
                }
            }
        }
        ProviderKind::OllamaLocal => {
            let ep = if cfg.endpoint.trim().is_empty() {
                "http://127.0.0.1:11434"
            } else {
                cfg.endpoint.trim()
            };
            let ctx = limits.max_context_tokens.clamp(512, 262_144) as u32;
            match OllamaBackend::new(ep, cfg.model.clone(), ctx) {
                Ok(backend) => {
                    let mut backend = backend
                        .with_native_effort(native_effort.clone())
                        .with_live_effort(live_effort.clone());
                    run_tui_agent(
                        kind,
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
                        quota_saver_mode,
                        &swarm_role_efforts,
                        resume_checkpoint_id.as_deref(),
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        ProviderKind::OpenAiCompat => {
            let auth = crate::agent::resolve_api_auth(
                ProviderKind::OpenAiCompat,
                cfg.endpoint.trim(),
                None,
                Some(&cfg.data_dir),
            );
            let openrouter_sort =
                storage::load_json::<TuiPrefs>(&cfg.data_dir.join("tui-prefs.json"))
                    .map(|p| p.openrouter_sort)
                    .unwrap_or_default();
            match OpenAiCompatBackend::new(
                cfg.endpoint.trim(),
                cfg.model.clone(),
                None,
                cfg.allow_external,
            ) {
                Ok(backend) => {
                    let mut backend = backend
                        .with_auth(auth)
                        .with_effort(effort)
                        .with_native_effort(native_effort.clone())
                        .with_live_effort(live_effort.clone())
                        .with_openrouter_sort(openrouter_sort);
                    run_tui_agent(
                        kind,
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
                        quota_saver_mode,
                        &swarm_role_efforts,
                        resume_checkpoint_id.as_deref(),
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        ProviderKind::AnthropicApi => {
            let ep = if cfg.endpoint.trim().is_empty() {
                "https://api.anthropic.com"
            } else {
                cfg.endpoint.trim()
            };
            let auth = crate::agent::resolve_api_auth(
                ProviderKind::AnthropicApi,
                ep,
                None,
                Some(&cfg.data_dir),
            );
            let model_id = if cfg.model == "gemma26" {
                "claude-sonnet-5-5".to_string()
            } else {
                cfg.model.clone()
            };
            match AnthropicApiBackend::new_with_auth(ep, model_id, auth, cfg.allow_external) {
                Ok(backend) => {
                    let mut backend = backend
                        .with_native_effort(native_effort.clone())
                        .with_live_effort(live_effort.clone());
                    run_tui_agent(
                        kind,
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
                        quota_saver_mode,
                        &swarm_role_efforts,
                        resume_checkpoint_id.as_deref(),
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        ProviderKind::GeminiApi => {
            let ep = if cfg.endpoint.trim().is_empty() {
                "https://generativelanguage.googleapis.com"
            } else {
                cfg.endpoint.trim()
            };
            let auth = crate::agent::resolve_api_auth(
                ProviderKind::GeminiApi,
                ep,
                None,
                Some(&cfg.data_dir),
            );
            match GeminiApiBackend::new(ep, cfg.model.clone(), auth, cfg.allow_external) {
                Ok(backend) => {
                    let mut backend = backend
                        .with_native_effort(native_effort.clone())
                        .with_live_effort(live_effort.clone());
                    run_tui_agent(
                        kind,
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
                        quota_saver_mode,
                        &swarm_role_efforts,
                        resume_checkpoint_id.as_deref(),
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli
            if cfg.pure_models_only =>
        {
            Err(anyhow::anyhow!(
                "Включён режим только чистых моделей (/pure on): сторонние CLI-оболочки отключены. Выберите локальную модель или прямой API (Ctrl+P), либо отключите режим командой /pure off."
            ))
        }
        ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli if has_photos => {
            Err(anyhow::anyhow!(
                "Фото поддерживаются через локальную vision-модель или API-провайдер. Выберите модель через Ctrl+P."
            ))
        }
        ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli => {
            match crate::agent::CliModelBackend::new(
                cfg.provider,
                normalize_cli_model_arg(cfg.provider, &cfg.model),
                effort,
                cfg.workspace.clone(),
                cfg.allow_external,
            ) {
                Ok(backend) => {
                    let mut backend = backend
                        .with_native_effort(native_effort.clone())
                        .with_live_effort(live_effort.clone())
                        .with_subscription_dir(&cfg.data_dir)
                        .for_subscription();
                    run_tui_agent(
                        kind,
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
                        quota_saver_mode,
                        &swarm_role_efforts,
                        resume_checkpoint_id.as_deref(),
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
    };
    if local
        && let Ok(run) = &result
        && let Err(error) = memory::record_verified_changes(&cfg.data_dir, &cfg.workspace, run)
    {
        sink(AgentStreamEvent::Status(format!(
            "Память недоступна: {error:#}"
        )));
    }
    let _ = tx.send(RunnerMsg::Finished { result, server });
}

fn run_piped_fallback(rt: &tokio::runtime::Runtime, state: &mut TuiState) -> Result<()> {
    let stdin = io::stdin();
    let mut line = String::new();
    let mut cached_server: Option<ManagedServer> = None;
    loop {
        line.clear();
        if stdin.lock().read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = if line.trim().is_empty() && !state.pending_photos.is_empty() {
            PHOTO_PROMPT
        } else {
            line.trim()
        };
        if trimmed.is_empty() {
            continue;
        }
        if state.pending_photos.is_empty()
            && let Some(result) =
                memory::remember_request(&state.data_dir, &state.workspace, trimmed)
        {
            match result {
                Ok(notice) => println!("{notice}"),
                Err(error) => eprintln!("{error:#}"),
            }
            continue;
        }
        let mut actions = Vec::new();
        let turn_with_arena = if trimmed.starts_with('/') {
            let before = state.pending_photos.len();
            state.execute_slash_command(trimmed, &mut actions);
            if state.pending_photos.len() > before {
                let name = &state.pending_photos.last().unwrap().attachment.name;
                let name: String = name.chars().filter(|c| !c.is_control()).collect();
                println!("Прикреплено фото «{name}»");
            }
            if actions.contains(&TuiAction::ResetServer) {
                cached_server = None;
            }
            match &state.active_menu {
                ActiveMenu::ModelPicker { items, .. } => {
                    for opt in items {
                        println!("{} · {} ({})", opt.model, opt.badge_ru, opt.detail_ru);
                    }
                    state.active_menu = ActiveMenu::None;
                }
                ActiveMenu::ProviderPicker { items, .. } => {
                    for opt in items {
                        println!("{} · {} ({})", opt.id, opt.label, opt.status);
                    }
                    state.active_menu = ActiveMenu::None;
                }
                ActiveMenu::ThemePicker { .. } => {
                    for t in TuiTheme::ALL {
                        println!("{} — {}", t.id(), t.label_ru());
                    }
                    state.active_menu = ActiveMenu::None;
                }
                ActiveMenu::ConfigMenu { .. } => {
                    println!(
                        "model={} provider={} theme={} logo={} density={}",
                        state.model,
                        state.provider.short_label(),
                        state.theme.id(),
                        state.prefs.logo_mode.label_ru(),
                        state.density.label_ru()
                    );
                    state.active_menu = ActiveMenu::None;
                }
                ActiveMenu::SessionPicker { filter, .. } => {
                    let indices = filtered_session_indices(
                        &state.saved_state.chats,
                        state.session_idx,
                        filter,
                    );
                    for idx in indices {
                        let c = &state.saved_state.chats[idx];
                        let mark = if idx == state.session_idx { "*" } else { " " };
                        println!(
                            "{mark} {} · {} ({} сообщ.) #{}",
                            normalize_session_title(c),
                            session_model_label(c),
                            c.messages.len(),
                            short_uuid(c.id)
                        );
                    }
                    state.active_menu = ActiveMenu::None;
                }
                ActiveMenu::SkillPicker {
                    category,
                    filter,
                    items,
                    ..
                } => {
                    let indices =
                        filtered_skill_indices(items, *category, filter, &state.active_skills);
                    for idx in indices {
                        let s = &items[idx];
                        let mark = if state.active_skills.iter().any(|id| id == &s.id) {
                            "*"
                        } else {
                            " "
                        };
                        println!(
                            "{mark} {} [{}] (~{} tok) — {}",
                            s.id,
                            s.layer.badge(),
                            s.approx_tokens,
                            s.description
                        );
                    }
                    state.active_menu = ActiveMenu::None;
                }
                ActiveMenu::None => {}
            }
            for item in state.transcript.drain(..) {
                if let TranscriptItem::Notice { text, .. } = item {
                    println!("{text}");
                }
            }
            state.turn_start_idx = 0;
            if state.should_quit {
                break;
            }
            let Some((turn, arena_opt)) = actions.into_iter().find_map(|action| match action {
                TuiAction::RunQuickChat(prompt) => Some(((prompt, TurnKind::QuickChat), None)),
                TuiAction::RunAgent(prompt) => Some(((prompt, TurnKind::Agent), None)),
                TuiAction::RunAdaptiveSwarm { prompt, width } => {
                    Some(((prompt, TurnKind::AdaptiveSwarm(width)), None))
                }
                TuiAction::RunArena {
                    task,
                    specs,
                    check_command,
                } => Some(((task, TurnKind::Agent), Some((specs, check_command)))),
                _ => None,
            }) else {
                continue;
            };
            (turn, arena_opt)
        } else {
            if state.model.trim().is_empty() {
                eprintln!("Укажите модель через /model <id> перед отправкой задачи.");
                continue;
            }
            let prompt = trimmed.to_string();
            state.prepare_prompt_turn(prompt.clone());
            ((prompt, TurnKind::Agent), None)
        };
        let ((prompt, kind), arena_spec) = turn_with_arena;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let kind = if arena_spec.is_some() {
            kind
        } else {
            state.take_swarm(kind)
        };
        let mut request = make_turn_request(
            state,
            prompt,
            kind,
            cached_server.take(),
            Cancel::default(),
            ApprovalGate::deny_all(),
        );
        request.arena_spec = arena_spec;
        rt.block_on(async {
            let run = async move { execute_agent_turn(request, &tx).await };
            let display = async {
                while let Some(msg) = rx.recv().await {
                    match msg {
                        RunnerMsg::Stream(AgentStreamEvent::TextDelta(d)) => {
                            print!("{d}");
                            let _ = io::stdout().flush();
                        }
                        RunnerMsg::BackendReady {
                            badge,
                            fallback_notice,
                            context_limit,
                        } => {
                            state.active_compute_badge = Some(badge);
                            if let Some(limit) = context_limit {
                                state.apply_effective_context_limit(limit);
                            }
                            if let Some(note) = fallback_notice {
                                eprintln!("[KAIC] {note}");
                            }
                        }
                        RunnerMsg::ScoutApplied {
                            saved_tokens,
                            calls_avoided,
                            matched_skills,
                        } => {
                            if saved_tokens > 0 {
                                state.quota_ledger.record_scout_savings(
                                    saved_tokens,
                                    0,
                                    calls_avoided,
                                );
                                let _ = state.quota_ledger.save(&state.data_dir);
                            }
                            state.auto_matched_skills = matched_skills;
                        }
                        RunnerMsg::Finished { result, server } => {
                            cached_server = server;
                            match &result {
                                Ok(run) if run.blocked => eprintln!("[KAIC] {}", run.final_text),
                                Err(error) => eprintln!("[KAIC] {error:#}"),
                                _ => {}
                            }
                            state.finish_run(result);
                            println!();
                        }
                        RunnerMsg::ArenaFinished { report, server } => {
                            cached_server = server;
                            if let Err(ref error) = report {
                                eprintln!("[KAIC Arena] {error:#}");
                            }
                            state.finish_arena(report);
                            println!();
                        }
                        RunnerMsg::Stream(sev) => state.apply_stream_event(sev),
                    }
                }
            };
            tokio::join!(run, display);
        });
    }
    state.clear_draft_photos();
    state.persist();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::IsolationLevel;
    use crate::tui::term::strip_ansi_visible;

    fn test_state(temp: &Path) -> TuiState {
        let data = temp.join("data");
        let ws = temp.join("ws");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        TuiState::load(&TuiConfig {
            data_dir: data,
            workspace: ws,
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: true,
        })
    }

    #[test]
    fn subscriptions_mask_keys_and_require_consent() {
        let temp = tempfile::tempdir().unwrap();
        let mut st = test_state(temp.path());
        let mut actions = vec![];
        st.execute_slash_command("/subscriptions run codex test", &mut actions);
        assert!(actions.is_empty());
        st.execute_slash_command("/subscriptions connect go", &mut actions);
        st.handle_key(KeyEvent::Paste("fixture-private-value".into()));
        assert!(st.input.is_empty());
        assert!(st.history.is_empty());
        st.handle_key(KeyEvent::Esc);
        assert!(st.subscription_entry.is_none() && st.subscription_secret.is_none());
        st.execute_slash_command("/subscriptions connect go --balance-off", &mut actions);
        st.handle_key(KeyEvent::Paste("fixture-private-value".into()));
        let ready = st.handle_key(KeyEvent::Enter);
        assert!(ready.contains(&TuiAction::Subscriptions(vec![
            "connect".into(),
            "go".into(),
            "--balance-off".into()
        ])));
        assert!(!format!("{ready:?}").contains("fixture-private-value"));
        assert_eq!(
            st.subscription_secret.unwrap().expose(),
            "fixture-private-value"
        );
    }

    #[test]
    fn explicit_remember_command_saves_without_model_or_chat_history() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.model.clear();
        let note = "Запомни: код стенда CONTROL-42";
        let before = state.active_chat().messages.len();
        state.insert_str(note);
        let actions = state.handle_key(KeyEvent::Enter);
        assert!(
            actions
                .iter()
                .all(|action| matches!(action, TuiAction::Redraw))
        );
        assert_eq!(state.active_chat().messages.len(), before);
        assert!(state.history.iter().all(|entry| entry != note));
        assert!(state.input.is_empty());
        assert!(
            memory::command(&state.data_dir, &state.workspace, "search стенда")
                .unwrap()
                .contains("CONTROL-42")
        );
        assert!(
            memory::remember_request(&state.data_dir, &state.workspace, "Как запомнить: вопрос?")
                .is_none()
        );
    }

    #[test]
    fn file_verification_configures_the_agent_and_clears_on_workspace_switch() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        std::fs::write(state.workspace.join("reference note.txt"), b"fixture\n").unwrap();
        state.execute_slash_command(
            "/verify file result note.txt -> reference note.txt",
            &mut Vec::new(),
        );
        assert_eq!(state.limits.expected_files[0].path(), "result note.txt");
        let turn = make_turn_request(
            &state,
            "Сохрани результат".into(),
            TurnKind::Auto,
            None,
            Cancel::default(),
            ApprovalGate::deny_all(),
        );
        assert!(turn.kind == TurnKind::Agent);
        assert_eq!(turn.limits.expected_files.len(), 1);
        let turn = make_turn_request(
            &state,
            "Привет".into(),
            TurnKind::QuickChat,
            None,
            Cancel::default(),
            ApprovalGate::deny_all(),
        );
        assert!(turn.limits.expected_files.is_empty());

        let other = tempfile::tempdir().unwrap();
        state.active_chat_mut().options.workspace_path = other.path().display().to_string();
        state.rebuild_transcript_from_active_chat();
        assert!(state.limits.expected_files.is_empty());
    }

    #[test]
    fn narrow_chrome_fits_physical_terminal_rows_without_wrap() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.model = "long-identifier-for-a-custom-model-with-very-wide-title".into();
        let mut overflow = Vec::new();
        for (cols, rows) in [(20, 6), (29, 7), (36, 8), (49, 12), (80, 24)] {
            for color in [ColorMode::Plain, ColorMode::Ansi16, ColorMode::TrueColor] {
                let welcome = render::render_welcome_banner(&state, cols, color, None);
                for row in welcome {
                    let plain = strip_ansi_visible(&row);
                    if term::display_width(&plain) >= cols as usize {
                        overflow.push(format!("{cols}x{rows} welcome {color:?} {plain:?}"));
                    }
                }
                for key in [
                    KeyEvent::Ctrl('s'),
                    KeyEvent::Ctrl('p'),
                    KeyEvent::Ctrl('g'),
                    KeyEvent::Ctrl('r'),
                    KeyEvent::Char('/'),
                ] {
                    state.active_menu = ActiveMenu::None;
                    state.input.clear();
                    state.cursor = 0;
                    state.handle_key(key.clone());
                    let lines = render::render_live_chrome(&state, cols, rows, color);
                    assert!(lines.len() < rows as usize, "height {cols}x{rows} {key:?}");
                    for row in lines {
                        let plain = strip_ansi_visible(&row);
                        if term::display_width(&plain) >= cols as usize {
                            overflow.push(format!("{cols}x{rows} {key:?} {color:?} {plain:?}"));
                        }
                    }
                }
            }
        }
        assert!(overflow.is_empty(), "{}", overflow.join("\n"));
    }

    #[test]
    fn terminal_harness_selects_subscriptions_and_apis_separately() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.standalone = true;
        state.prefs.custom_models.push(FavoriteModel {
            provider: ProviderKind::CodexCli,
            model: "obsolete".into(),
        });
        state.open_provider_picker();
        let ActiveMenu::ProviderPicker { items, .. } = &state.active_menu else {
            panic!("expected provider picker");
        };
        for id in ["codex", "claude_cli", "agy", "anthropic"] {
            assert!(items.iter().any(|option| option.id == id), "{id}");
        }
        let (options, _) = state.build_model_options();
        assert!(
            options
                .iter()
                .any(|option| option.provider == ProviderKind::CodexCli)
        );
        let mut actions = Vec::new();
        state.execute_slash_command("/provider claude native-model", &mut actions);
        assert_eq!(state.provider, ProviderKind::AnthropicApi);
        assert_eq!(state.endpoint, "https://api.anthropic.com");
        assert_eq!(state.model, "native-model");
        state.execute_slash_command("/provider claude_cli", &mut actions);
        assert_eq!(state.provider, ProviderKind::ClaudeCli);
        assert_eq!(state.model, "claude-auto");
        assert!(state.endpoint.is_empty());
        assert!(!state.allow_external);
    }

    #[test]
    fn inline_welcome_uses_official_kaic_logo_without_duplication_or_cryptic_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        assert!(!st.dynamic_interaction_enabled);

        for (cols, rows) in [(120u16, 36u16), (80, 24), (50, 18)] {
            for mode in [ColorMode::Plain, ColorMode::Ansi16, ColorMode::TrueColor] {
                let view = render::render_inline_view(&st, cols, rows, mode);
                assert!(
                    view.len() <= 12,
                    "view too tall ({} lines) for empty state",
                    view.len()
                );
                let joined_raw = view.join("\n");
                let joined_plain = strip_ansi_visible(&joined_raw);

                assert_eq!(joined_plain.matches("KAIC").count(), 1);
                assert!(!joined_plain.contains("f:rw"));
                assert!(!joined_plain.contains("e:ask"));
                assert!(!joined_plain.contains("[DYN:OFF]"));
                assert!(!joined_plain.contains("ctx:—"));
                assert!(joined_plain.contains("❯"));

                if mode == ColorMode::Plain {
                    assert!(!joined_raw.contains('\x1b'));
                }
                if mode == ColorMode::TrueColor && cols >= 80 {
                    assert!(joined_raw.contains("210;96;44"));
                    assert!(joined_raw.contains("240;201;174"));
                }
                assert!(
                    !joined_raw.contains("95;194;176")
                        && !joined_raw.contains("143;180;242")
                        && !joined_raw.contains("47;95;192"),
                    "В оформлении TUI не должно быть синих или голубых цветов"
                );
            }
        }

        // Переключение на официальную светлую тему Bone и сохранение в tui-prefs.json
        st.input = "/theme bone".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.theme, TuiTheme::Bone);
        let bone_view = render::render_inline_view(&st, 100, 30, ColorMode::TrueColor).join("\n");
        assert!(bone_view.contains("11;11;12"));
        assert!(bone_view.contains("210;96;44"));
    }

    #[test]
    fn interactive_model_picker_tabs_favorites_and_custom_entry_work() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());

        // Ctrl+P открывает ModelPicker с вкладками категорий
        st.handle_key(KeyEvent::Ctrl('p'));
        assert!(matches!(st.active_menu, ActiveMenu::ModelPicker { .. }));

        // Переключаем вкладку вправо: All -> Local -> Codex
        for _ in 0..2 {
            st.handle_key(KeyEvent::Right);
        }
        if let ActiveMenu::ModelPicker { category, .. } = st.active_menu {
            assert_eq!(category, ModelCategory::Codex);
        } else {
            panic!("expected ModelPicker");
        }

        // Фильтрация по "codex-auto" -> закрепление в избранное (Ctrl+F) -> выбор через Enter
        for ch in "codex-auto".chars() {
            st.handle_key(KeyEvent::Char(ch));
        }
        st.handle_key(KeyEvent::Ctrl('f'));
        assert!(st.is_favorite(ProviderKind::CodexCli, "codex-auto"));

        let picker_chrome = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(picker_chrome.contains("[Codex]"));
        assert!(picker_chrome.contains("★"));
        assert!(picker_chrome.contains("Codex · Авто"));

        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.active_menu, ActiveMenu::None);
        assert_eq!(st.provider, ProviderKind::CodexCli);
        assert_eq!(st.model, "codex-auto");

        // Быстрый ввод произвольной (кастомной) модели прямо из фильтра ModelPicker!
        st.handle_key(KeyEvent::Ctrl('p'));
        for ch in "my-custom-coder:32b".chars() {
            st.handle_key(KeyEvent::Char(ch));
        }
        let custom_view = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(custom_view.contains("＋ Использовать «my-custom-coder:32b»"));
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.model, "my-custom-coder:32b");
    }

    #[test]
    fn interactive_theme_picker_live_previews_reverts_on_esc_and_persists_on_enter() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        assert_eq!(st.theme, TuiTheme::Carbon);

        // Ctrl+G открывает ThemePicker, Down сразу переключает live-предпросмотр!
        st.handle_key(KeyEvent::Ctrl('g'));
        assert!(matches!(st.active_menu, ActiveMenu::ThemePicker { .. }));
        st.handle_key(KeyEvent::Down);
        assert_eq!(st.theme, TuiTheme::Bone);
        st.handle_key(KeyEvent::Down);
        assert_eq!(st.theme, TuiTheme::KilnEmber);

        let chrome = render::render_live_chrome(&st, 110, 24, ColorMode::TrueColor).join("\n");
        assert!(strip_ansi_visible(&chrome).contains("Выбор темы"));
        assert!(strip_ansi_visible(&chrome).contains("Kiln Ember"));

        // Esc откатывает к Carbon!
        st.handle_key(KeyEvent::Esc);
        assert_eq!(st.active_menu, ActiveMenu::None);
        assert_eq!(st.theme, TuiTheme::Carbon);

        // Повторное открытие: выбираем Ceramic и подтверждаем Enter -> сохраняется в tui-prefs.json!
        st.handle_key(KeyEvent::Ctrl('g'));
        for _ in 0..4 {
            st.handle_key(KeyEvent::Down);
        }
        assert_eq!(st.theme, TuiTheme::Ceramic);
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.theme, TuiTheme::Ceramic);

        // Перезагрузка TuiState восстанавливает сохранённую тему из tui-prefs.json!
        let reloaded = TuiState::load(&TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: true,
        });
        assert_eq!(reloaded.theme, TuiTheme::Ceramic);
    }

    #[test]
    fn config_menu_and_flexible_commands_manage_logo_density_system_context_and_export() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());

        // Ctrl+S открывает ConfigMenu; для локальной gemma26 пункт ReasoningEffort скрыт,
        // а ExecutionMode переключается без селекторов длительности.
        st.handle_key(KeyEvent::Ctrl('s'));
        assert!(matches!(st.active_menu, ActiveMenu::ConfigMenu { .. }));
        assert!(
            !st.config_menu_items()
                .contains(&ConfigItemKind::ReasoningEffort)
        );
        st.handle_key(KeyEvent::Down); // 1: ExecutionMode
        st.handle_key(KeyEvent::Right); // Standard -> Persistent
        assert_eq!(st.execution_mode, ExecutionMode::Persistent);
        st.handle_key(KeyEvent::Right); // Persistent -> Standard
        assert_eq!(st.execution_mode, ExecutionMode::Standard);
        st.handle_key(KeyEvent::Down); // 2: Theme
        st.handle_key(KeyEvent::Down); // 3: LogoMode
        st.handle_key(KeyEvent::Right); // Auto -> Kitty2k
        assert_eq!(st.prefs.logo_mode, LogoMode::Kitty2k);
        st.handle_key(KeyEvent::Down); // 4: Density
        st.handle_key(KeyEvent::Right); // Comfortable -> Compact
        assert_eq!(st.density, DensityMode::Compact);
        st.handle_key(KeyEvent::Esc);
        assert_eq!(st.active_menu, ActiveMenu::None);

        // Команды /system, /context, /status, /logo off, /export
        for cmd in [
            "/system Пиши строго и лаконично на Rust",
            "/context 32k",
            "/logo off",
            "/status",
        ] {
            st.input = cmd.into();
            st.cursor = st.input.len();
            st.handle_key(KeyEvent::Enter);
        }
        assert_eq!(
            st.active_chat().options.system_prompt,
            "Пиши строго и лаконично на Rust"
        );
        assert_eq!(st.limits.max_context_tokens, 32_768);
        assert_eq!(st.prefs.logo_mode, LogoMode::Off);

        // Безопасный экспорт диалога внутри workspace + блокировка path traversal
        st.transcript.push(TranscriptItem::User {
            text: "Тестовый вопрос".into(),
        });
        st.input = "/export ../escape.md".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert!(!tmp.path().join("escape.md").exists());

        st.input = "/export session_notes.md".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        let exported = std::fs::read_to_string(st.workspace.join("session_notes.md")).unwrap();
        assert!(exported.contains("Тестовый вопрос"));
    }

    #[test]
    fn ask_queues_short_local_chat_and_saves_question_for_history() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.input = "/ask Сколько будет два плюс два?".into();
        state.cursor = state.input.len();
        let actions = state.handle_key(KeyEvent::Enter);
        assert!(actions.contains(&TuiAction::RunQuickChat(
            "Сколько будет два плюс два?".into()
        )));
        assert!(state.busy);
        assert_eq!(
            state.active_chat().messages[0].content,
            "Сколько будет два плюс два?"
        );
        assert!(build_prior_messages(state.active_chat()).is_empty());
    }

    #[test]
    fn manual_compaction_keeps_the_transcript_and_restores_early_context_after_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.limits.max_context_tokens = 4096;
        state.active_chat_mut().messages.push(Message::user(
            "В проекте маяк контрольный идентификатор north-31429.".into(),
        ));
        for _ in 0..12 {
            let mut answer = Message::assistant();
            answer.content = "Получен результат проверки.".repeat(15);
            state.active_chat_mut().messages.extend([
                answer,
                Message::user("Продолжи подготовку материалов.".repeat(10)),
            ]);
        }
        let original_len = state.active_chat().messages.len();
        let summary = state.compact_session_messages();
        assert!(summary.dropped_messages > 0);
        assert_eq!(state.active_chat().messages.len(), original_len);
        let mut cfg = state.current_as_config();
        cfg.resume_session = Some(state.active_chat().id.to_string());
        let restored = TuiState::load(&cfg);
        let chat = restored.active_chat();
        assert_eq!(chat.messages.len(), original_len);
        assert_eq!(chat.context_archived, summary.dropped_messages);
        let mut prior = build_prior_messages(chat);
        assert!(compact_turn_history(
            &mut prior,
            "Какой идентификатор у проекта маяк?",
            4096,
            chat.context_archived,
            &mut |_| {}
        ));
        assert!(prior[0].content.contains("north-31429"));
    }

    #[test]
    fn ask_requires_a_local_model_and_preserves_provider_choice() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.provider = ProviderKind::OpenAiCompat;
        let mut actions = Vec::new();
        state.execute_slash_command("/ask что нового", &mut actions);
        assert!(actions.is_empty());
        assert_eq!(state.provider, ProviderKind::OpenAiCompat);
        assert!(!state.busy);
    }

    #[test]
    fn photo_draft_is_copied_and_can_be_submitted_without_text() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        let photo = state.workspace.join("снимок с пробелом.png");
        image::RgbImage::new(16, 8).save(&photo).unwrap();
        state.handle_key(KeyEvent::Paste(format!("'{}'", photo.display())));
        assert_eq!(state.pending_photos.len(), 1);
        let saved = state.pending_photos[0]
            .attachment
            .image_path
            .clone()
            .unwrap();
        assert_ne!(saved, photo);
        assert!(
            state
                .handle_key(KeyEvent::Enter)
                .contains(&TuiAction::RunAgent(PHOTO_PROMPT.into()))
        );
        assert!(state.pending_photos.is_empty());
        let request = make_turn_request(
            &state,
            PHOTO_PROMPT.into(),
            TurnKind::Auto,
            None,
            Cancel::default(),
            ApprovalGate::deny_all(),
        );
        assert!(request.kind == TurnKind::Agent);
        assert_eq!(request.media[0].path, saved);
        assert_eq!(request.media[0].width, 16);
        state.attach_photo(&format!("\"{}\"", photo.display()));
        let draft = state.pending_photos[0]
            .attachment
            .image_path
            .clone()
            .unwrap();
        state.clear_draft_photos();
        assert!(!draft.exists());
        assert!(photo.is_file() && saved.is_file());
    }

    #[test]
    fn inline_photos_follow_cursor_edits_and_survive_history_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        let first = state.workspace.join("первое фото.png");
        let second = state.workspace.join("второе фото.png");
        image::RgbImage::new(8, 4).save(&first).unwrap();
        image::RgbImage::new(16, 8).save(&second).unwrap();
        state.handle_key(KeyEvent::Paste("Сравни ".into()));
        state.handle_key(KeyEvent::Paste(format!("'{}'", first.display())));
        state.handle_key(KeyEvent::Paste(format!("'{}'", second.display())));
        assert_eq!(state.input, "Сравни [Фото #1] [Фото #2] ");
        let first_copy = state.pending_photos[0]
            .attachment
            .image_path
            .clone()
            .unwrap();
        let second_copy = state.pending_photos[1]
            .attachment
            .image_path
            .clone()
            .unwrap();
        state.handle_key(KeyEvent::Left);
        assert_eq!(state.cursor, "Сравни [Фото #1] ".len());
        state.handle_key(KeyEvent::Backspace);
        assert_eq!(state.input, "Сравни [Фото #1] ");
        assert_eq!(state.cursor, "Сравни ".len());
        assert!(!first_copy.exists() && second_copy.is_file());
        state.handle_key(KeyEvent::Right);
        assert_eq!(state.cursor, state.input.len());
        state.history.push("старый запрос".into());
        state.handle_key(KeyEvent::Up);
        assert_eq!(state.input, "старый запрос");
        assert!(state.pending_photos.is_empty());
        state.handle_key(KeyEvent::Down);
        assert_eq!(state.input, "Сравни [Фото #1] ");
        state.handle_key(KeyEvent::Paste("с описанием".into()));
        state.handle_key(KeyEvent::Enter);
        let sent = &state.active_chat().messages[0];
        assert_eq!(sent.content, "Сравни [Фото #1] с описанием");
        assert_eq!(sent.media.len(), 1);
        assert_eq!(sent.media[0].path, second_copy);
        assert_eq!(state.history.last().unwrap(), "Сравни с описанием");
    }

    #[test]
    fn inline_photo_can_be_deleted_with_delete_and_slash_clear() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        let path = state.workspace.join("фото.png");
        image::RgbImage::new(8, 4).save(&path).unwrap();
        state.attach_photo("фото.png");
        state.handle_key(KeyEvent::Home);
        state.handle_key(KeyEvent::Delete);
        assert!(state.input.is_empty() && state.pending_photos.is_empty());
        state.attach_photo("фото.png");
        let photo = state.pending_photos[0]
            .attachment
            .image_path
            .clone()
            .unwrap();
        state.handle_key(KeyEvent::Paste("/attach clear".into()));
        state.handle_key(KeyEvent::Enter);
        assert!(state.input.is_empty() && state.pending_photos.is_empty());
        assert!(!photo.exists() && path.is_file());
    }

    #[test]
    fn auto_chat_streams_only_the_answer_even_when_the_prefix_is_split() {
        let mut route = ChatRoute::Pending(String::new());
        assert_eq!(route.text("C".into()), None);
        assert_eq!(route.text("HAT".into()), None);
        assert_eq!(route.text("\nПривет".into()).as_deref(), Some("Привет"));
        assert_eq!(route.text("!".into()).as_deref(), Some("!"));
    }

    #[test]
    fn auto_chat_hides_agent_and_invalid_route_output() {
        for chunks in [["AG", "ENT"], ["Unexpected", "CHAT\nnoise"]] {
            let mut route = ChatRoute::Pending(String::new());
            for chunk in chunks {
                assert_eq!(route.text(chunk.into()), None);
            }
            assert!(matches!(route, ChatRoute::Agent));
        }
    }

    #[test]
    fn explicit_commands_skip_the_chat_attempt() {
        assert!(explicitly_requests_tools("Прочитай файл note.txt"));
        assert!(explicitly_requests_tools("Пожалуйста, запусти тесты"));
        assert!(explicitly_requests_tools("Please edit the file main.rs"));
        assert!(explicitly_requests_tools(
            "Создай test.txt со строкой привет"
        ));
        assert!(explicitly_requests_tools("Ну попробуй создать `test.txt`"));
        assert!(explicitly_requests_tools("Можешь прочитать свои скиллы?"));
        assert!(!explicitly_requests_tools("Как открыть файл в Rust?"));
        assert!(!explicitly_requests_tools("Что такое Cargo.toml?"));
        assert!(!explicitly_requests_tools("Переведи фразу «прочитай файл»"));
        assert!(!explicitly_requests_tools(
            "Напиши пример чтения файла в Rust"
        ));
    }

    #[test]
    fn action_after_a_preamble_reaches_harness() {
        assert!(explicitly_requests_tools(
            "через свой Harness на rust, на ядре llama.cpp  локально, вот попробуй создать файл test.txt"
        ));
        assert!(explicitly_requests_tools(
            "Для проекта в этой папке: теперь прочитай ./Cargo.toml"
        ));
        assert!(!explicitly_requests_tools(
            "Переведи фразу: «Ну пожалуйста, создай файл test.txt»"
        ));
    }

    #[test]
    fn dynamic_mode_keeps_tools_for_ambiguous_requests() {
        for (prompt, kind) in [
            ("Проверь, почему так происходит", TurnKind::Agent),
            ("Сколько будет два плюс два?", TurnKind::Auto),
            ("Привет!", TurnKind::Auto),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let mut state = test_state(tmp.path());
            state.dynamic_interaction_enabled = true;
            state.limits.dynamic_interaction_enabled = true;
            state.prepare_prompt_turn(prompt.into());
            let request = make_turn_request(
                &state,
                prompt.into(),
                TurnKind::Auto,
                None,
                Cancel::default(),
                ApprovalGate::deny_all(),
            );
            assert!(request.kind == kind, "{prompt}");
        }
    }

    #[test]
    fn followup_recovers_unfinished_tool_request_after_chat_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        let task = "Создай test.txt со строкой hello";
        let mut refusal = Message::assistant();
        refusal.content = "Не могу создавать файлы через этот интерфейс".into();
        state.saved_state.chats[state.session_idx].messages = vec![
            Message::user(task.into()),
            refusal.clone(),
            Message::user("ну давай пробуй".into()),
            refusal,
        ];
        let reply = "ты можешь, я дал тебе такую возможность";
        state.prepare_prompt_turn(reply.into());
        let request = make_turn_request(
            &state,
            reply.into(),
            TurnKind::Auto,
            None,
            Cancel::default(),
            ApprovalGate::deny_all(),
        );
        assert!(request.kind == TurnKind::Agent);
        assert!(request.prompt.contains(task));
        assert!(request.prompt.contains(reply));
        assert_eq!(state.active_chat().messages[4].content, reply);
    }

    #[test]
    fn followup_does_not_replay_a_write_after_success_or_topic_change() {
        let task = Message::user("Создай test.txt".into());
        let mut done = Message::assistant();
        done.changed_files.push("test.txt".into());
        assert_eq!(pending_tool_request("давай", &[task.clone(), done]), None);
        assert_eq!(
            pending_tool_request("Сколько будет два плюс два?", &[task.clone()]),
            None
        );
        assert_eq!(
            pending_tool_request("давай объясни код", &[task.clone()]),
            None
        );
        assert_eq!(
            pending_tool_request(
                "продолжи",
                &[task, Message::user("Расскажи про море".into())]
            ),
            None
        );
    }

    #[test]
    fn bare_input_defaults_to_agent_and_old_command_does_not_run() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.input = "Привет".into();
        state.cursor = state.input.len();
        assert!(
            state
                .handle_key(KeyEvent::Enter)
                .contains(&TuiAction::RunAgent("Привет".into()))
        );
        assert!(!SLASH_COMMANDS.iter().any(|entry| entry.cmd == "/agent"));
        let mut actions = Vec::new();
        state.execute_slash_command("/agent old request", &mut actions);
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, TuiAction::RunAgent(_) | TuiAction::RunPrompt(_)))
        );
    }

    #[test]
    fn provider_picker_navigates_filters_and_keeps_consent_explicit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.execute_slash_command("/provider", &mut Vec::new());
        assert!(st.transcript.is_empty());
        let rows = render::render_live_chrome(&st, 44, 24, ColorMode::Plain);
        let menu = rows.join("\n");
        assert!(rows.len() <= 9);
        assert!(menu.contains("▸ ● llama.cpp"));

        st.handle_key(KeyEvent::Down);
        let actions = st.handle_key(KeyEvent::Enter);
        assert!(actions.contains(&TuiAction::ResetServer));
        assert_eq!(st.provider, ProviderKind::OllamaLocal);
        assert_eq!(st.endpoint, "http://127.0.0.1:11434");

        st.execute_slash_command("/provider", &mut Vec::new());
        st.handle_key(KeyEvent::Paste("n0-provider".into()));
        assert!(
            render::render_live_chrome(&st, 44, 24, ColorMode::Plain)
                .join("\n")
                .contains("Совпадений нет")
        );
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.provider, ProviderKind::OllamaLocal);
        st.handle_key(KeyEvent::Esc);
        assert_eq!(st.active_menu, ActiveMenu::None);

        st.execute_slash_command("/provider OPENROUTER explicit-model", &mut Vec::new());
        assert_eq!(st.model, "explicit-model");
        st.execute_slash_command("/provider", &mut Vec::new());
        for ch in "deeP".chars() {
            st.handle_key(KeyEvent::Char(ch));
        }
        let menu = render::render_live_chrome(&st, 44, 24, ColorMode::Plain).join("\n");
        assert!(menu.contains("DeepSeek"));
        assert!(!menu.contains("OpenRouter"));
        st.handle_key(KeyEvent::Enter);
        let deepseek = crate::agent::find_cloud_provider("deepseek").unwrap();
        assert_eq!(st.endpoint, deepseek.base_url);
        assert_eq!(st.provider, ProviderKind::OpenAiCompat);
        assert!(st.model.is_empty());
        assert!(!st.allow_external);
        st.input = "Черновик запроса".into();
        st.cursor = st.input.len();
        assert!(
            st.handle_key(KeyEvent::Enter)
                .iter()
                .all(|a| !matches!(a, TuiAction::RunPrompt(_) | TuiAction::RunAgent(_)))
        );
        assert_eq!(st.input, "Черновик запроса");
    }

    #[test]
    fn multiline_input_history_persistence_and_slash_autocomplete_work() {
        let tmp = tempfile::tempdir().unwrap();
        {
            let mut st = test_state(tmp.path());
            for ch in "/pr".chars() {
                st.handle_key(KeyEvent::Char(ch));
            }
            st.handle_key(KeyEvent::Tab);
            assert_eq!(st.input, "/provider ");
            st.input.clear();
            st.cursor = 0;

            for ch in "первая строка".chars() {
                st.handle_key(KeyEvent::Char(ch));
            }
            st.handle_key(KeyEvent::Newline);
            for ch in "вторая".chars() {
                st.handle_key(KeyEvent::Char(ch));
            }
            let acts = st.handle_key(KeyEvent::Enter);
            assert!(acts.iter().any(
                |a| matches!(a, TuiAction::RunAgent(p) if p.contains("первая") && p.contains('\n'))
            ));
            st.finish_run(Ok(AgentRunResult {
                final_text: "Готово".into(),
                ..Default::default()
            }));
        }

        let data = tmp.path().join("data");
        let ws = tmp.path().join("ws");
        let saved: SavedState = storage::load_json(&data.join("state.json")).unwrap();
        let id_prefix: String = saved.chats[0].id.to_string().chars().take(8).collect();
        let mut reloaded = TuiState::load(&TuiConfig {
            data_dir: data,
            workspace: ws,
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: Some(id_prefix),
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: true,
        });
        assert!(!reloaded.history.is_empty());
        assert!(!reloaded.transcript.is_empty());
        reloaded.handle_key(KeyEvent::Up);
        assert!(reloaded.input.contains("первая строка"));
    }

    #[test]
    fn collapsible_tools_inline_diff_syntax_highlight_and_spinner_render() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.busy = true;
        st.anim_tick = 2;
        st.status_line = "Анализ кода…".into();
        st.apply_stream_event(AgentStreamEvent::ContextUsage(ContextMetrics {
            used_tokens: 1200,
            context_limit: 8192,
            utilization_pct: 15,
            compactions: 0,
        }));
        st.apply_stream_event(AgentStreamEvent::Event(AgentEvent::ToolCall {
            id: "t1".into(),
            name: "read_file".into(),
            args_summary: "src/lib.rs".into(),
            policy_note: "ws".into(),
        }));
        st.apply_stream_event(AgentStreamEvent::Event(AgentEvent::ToolResult {
            id: "t1".into(),
            name: "read_file".into(),
            ok: true,
            summary: "src/lib.rs · 10 строк".into(),
            output_preview: "secret_read_preview_line".into(),
            changed_files: vec![],
            diff_preview: None,
        }));

        let collapsed = render::render_inline_view(&st, 100, 30, ColorMode::Plain).join("\n");
        assert!(collapsed.contains("▸ ✓ read_file"));
        assert!(!collapsed.contains("secret_read_preview_line"));

        st.handle_key(KeyEvent::Ctrl('o'));
        let expanded = render::render_inline_view(&st, 100, 30, ColorMode::Plain).join("\n");
        assert!(expanded.contains("▾ ✓ read_file"));
        assert!(expanded.contains("secret_read_preview_line"));

        st.apply_stream_event(AgentStreamEvent::Event(AgentEvent::ToolResult {
            id: "t2".into(),
            name: "apply_patch".into(),
            ok: true,
            summary: "calc.rs".into(),
            output_preview: "patched".into(),
            changed_files: vec!["calc.rs".into()],
            diff_preview: Some("--- a/calc.rs\n+++ b/calc.rs\n-let a = 1;\n+let a = 2;".into()),
        }));
        st.apply_stream_event(AgentStreamEvent::TextDelta(
            "```rust\nfn add(a: i32) -> i32 { a + 2 }\n```\n".into(),
        ));
        let rendered_tc = render::render_inline_view(&st, 100, 36, ColorMode::TrueColor).join("\n");
        assert!(strip_ansi_visible(&rendered_tc).contains("Контекст: 15%"));
        assert!(strip_ansi_visible(&rendered_tc).contains("+let a = 2;"));
        assert!(rendered_tc.contains("93;181;122"));
        assert!(rendered_tc.contains("242;100;95"));
    }

    #[test]
    fn hitl_approval_ignores_bare_enter_and_esc_preserves_dynamic_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.busy = true;
        st.dynamic_interaction_enabled = true;
        st.limits.dynamic_interaction_enabled = true;
        st.pending_approval = Some(PendingApproval {
            request_id: "req-7".into(),
            action_digest: "deadbeef1234".into(),
            tool: "run_check".into(),
            isolation: IsolationLevel::NoneUserPrivileges,
            summary: "cargo test".into(),
            canonical_target: "ws".into(),
            risk_note: "runs cargo".into(),
            expires_at_epoch_secs: None,
        });

        let enter_acts = st.handle_key(KeyEvent::Enter);
        assert!(enter_acts.is_empty());
        assert!(st.pending_approval.is_some());

        let esc_acts = st.handle_key(KeyEvent::Esc);
        assert!(st.dynamic_interaction_enabled);
        assert!(st.limits.dynamic_interaction_enabled);
        assert_eq!(esc_acts.first(), Some(&TuiAction::CancelRun));
        assert!(esc_acts.contains(&TuiAction::RespondApproval {
            request_id: "req-7".into(),
            action_digest: "deadbeef1234".into(),
            approved: false,
        }));

        st.pending_approval = Some(PendingApproval {
            request_id: "req-8".into(),
            action_digest: "cafebabe5678".into(),
            tool: "write_file".into(),
            isolation: IsolationLevel::NoneUserPrivileges,
            summary: "write x.rs".into(),
            canonical_target: "x.rs".into(),
            risk_note: "writes".into(),
            expires_at_epoch_secs: None,
        });
        let y_acts = st.handle_key(KeyEvent::Char('y'));
        assert!(y_acts.contains(&TuiAction::RespondApproval {
            request_id: "req-8".into(),
            action_digest: "cafebabe5678".into(),
            approved: true,
        }));
    }

    #[test]
    fn explicit_dynamic_preference_persists_and_only_off_disables_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        let mut actions = Vec::new();
        assert!(!state.dynamic_interaction_enabled);
        state.execute_slash_command("/dinamic on", &mut actions);
        assert!(state.dynamic_interaction_enabled);
        assert!(test_state(tmp.path()).dynamic_interaction_enabled);

        state.execute_slash_command("/dinamic status", &mut actions);
        assert!(state.dynamic_interaction_enabled);
        state.prepare_prompt_turn("active turn".into());
        assert!(
            state
                .handle_key(KeyEvent::Esc)
                .contains(&TuiAction::CancelRun)
        );
        assert!(state.dynamic_interaction_enabled);
        state.execute_slash_command("/dinamic off", &mut actions);
        assert!(actions.contains(&TuiAction::CancelRun));
        assert!(!state.dynamic_interaction_enabled);
        assert!(!state.limits.dynamic_interaction_enabled);
        state.finish_run(Ok(AgentRunResult {
            cancelled: true,
            ..Default::default()
        }));
        assert!(!test_state(tmp.path()).dynamic_interaction_enabled);
    }

    #[test]
    fn swarm_command_arms_one_task_and_reports_invalid_width() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.execute_slash_command("/swarm", &mut Vec::new());
        assert_eq!(state.pending_swarm, Some(crate::agent::MAX_AGENT_SEATS));
        state.execute_slash_command("/swarm off", &mut Vec::new());
        assert_eq!(state.pending_swarm, None);
        state.execute_slash_command("/swarm 3", &mut Vec::new());
        assert!(
            matches!(state.transcript.last(), Some(TranscriptItem::Notice { text, .. }) if text.contains("3 агента") && text.contains("следующ"))
        );
        assert!(state.take_swarm(TurnKind::QuickChat) == TurnKind::QuickChat);
        assert!(state.take_swarm(TurnKind::Agent) == TurnKind::Swarm(3));
        assert!(state.take_swarm(TurnKind::Agent) == TurnKind::Agent);
        state.execute_slash_command("/swarm 5", &mut Vec::new());
        assert!(
            matches!(state.transcript.last(), Some(TranscriptItem::Notice { text, is_error: true, .. }) if text.contains("2–4"))
        );
    }

    #[test]
    fn agent_command_shows_saved_subtask_results() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = test_state(tmp.path());
        state.prepare_prompt_turn("Review scripts".into());
        state.finish_run(Ok(AgentRunResult {
            final_text: "Reviewed".into(),
            subtasks: vec![SubtaskRecord {
                id: "current-sub-4".into(),
                parent_id: "current".into(),
                title: "Check tests".into(),
                requested_policy: AgentPolicy::ReadOnly,
                effective_policy: AgentPolicy::ReadOnly,
                owned_paths: vec![],
                provider: ProviderKind::LocalLlama,
                model: "mock".into(),
                status: "completed_unverified".into(),
                summary: "Tests reviewed".into(),
                changed_files: vec![],
                artifact_hashes: Default::default(),
                verified: false,
                verification_evidence: None,
                verified_file_hashes: Default::default(),
                role: "tester".into(),
                depends_on: vec![],
                started_at_ms: 0,
                finished_at_ms: 0,
                duration_ms: 0,
                budget_usage: None,
                termination_reason: None,
                partial_findings: Vec::new(),
            }],
            ..Default::default()
        }));
        let saved: SavedState = storage::load_json(&state.state_path).unwrap();
        assert_eq!(saved.chats[0].messages[1].subtasks[0].number(), Some(4));
        state.execute_slash_command("/agents", &mut Vec::new());
        assert!(matches!(
            state.transcript.last(),
            Some(TranscriptItem::Notice { text, .. })
                if text.contains("#4 · Check tests · готово, ждёт проверки")
                    && text.contains("Tests reviewed")
        ));
    }

    #[test]
    fn slash_commands_switch_providers_policies_and_keep_dynamic_mode_opt_in() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        assert!(!st.dynamic_interaction_enabled);
        for line in [
            "/provider ollama",
            "/model gemma4:26b",
            "/endpoint http://127.0.0.1:11434",
            "/policy read-only",
            "/exec safe-inspect",
            "/consent on",
            "/dynamic on",
        ] {
            st.input = line.into();
            st.cursor = st.input.len();
            st.handle_key(KeyEvent::Enter);
        }
        assert_eq!(st.provider, ProviderKind::OllamaLocal);
        assert_eq!(st.model, "gemma4:26b");
        assert_eq!(st.policy, AgentPolicy::ReadOnly);
        assert_eq!(st.exec_policy, ExecPolicy::SafeInspectOnly);
        assert!(st.allow_external);
        assert!(st.dynamic_interaction_enabled);

        st.input = "/dinamic off".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert!(!st.dynamic_interaction_enabled);

        // /dynamic без аргументов переключает режим без навязчивого красного баннера; /dinamyc off тоже работает
        st.input = "/dynamic".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert!(st.dynamic_interaction_enabled);
        assert!(st.limits.dynamic_interaction_enabled);
        let chrome = render::render_live_chrome(&st, 100, 24, term::ColorMode::Plain).join("\n");
        assert!(
            !chrome.contains("АКТИВНО УПРАВЛЕНИЕ МЕСТАМИ"),
            "chrome={chrome}"
        );

        st.input = "/dinamyc off".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert!(!st.dynamic_interaction_enabled);
    }

    #[test]
    fn device_command_config_menu_persistence_and_cpu_badge_render() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        assert_eq!(st.device, ComputeDevice::Auto);

        // /device cpu сбрасывает активный сервер и сохраняется в tui-prefs.json
        st.input = "/device cpu".into();
        st.cursor = st.input.len();
        let acts = st.handle_key(KeyEvent::Enter);
        assert!(acts.contains(&TuiAction::ResetServer));
        assert_eq!(st.device, ComputeDevice::Cpu);

        let notice_view = strip_ansi_visible(
            &render::render_inline_view(&st, 100, 30, ColorMode::Plain).join("\n"),
        );
        assert!(notice_view.contains("Устройство вычислений: Только CPU"));

        // В пустом состоянии отображается компактный CPU-индикатор, при этом высота <= 12 и 0 синих цветов
        st.transcript.clear();
        let view = render::render_inline_view(&st, 100, 30, ColorMode::TrueColor);
        assert!(view.len() <= 12);
        let raw = view.join("\n");
        let plain = strip_ansi_visible(&raw);
        assert!(plain.contains("CPU"));
        assert!(
            !raw.contains("95;194;176")
                && !raw.contains("143;180;242")
                && !raw.contains("47;95;192")
        );

        // Ctrl+S строка 5 ("Устройство (GPU/CPU)") циклически переключает ComputeDevice
        st.handle_key(KeyEvent::Ctrl('s'));
        for _ in 0..5 {
            st.handle_key(KeyEvent::Down);
        }
        let menu_txt = strip_ansi_visible(
            &render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n"),
        );
        assert!(menu_txt.contains("Устройство (GPU/CPU)"));
        let cycle_acts = st.handle_key(KeyEvent::Right); // Cpu -> GpuOnly
        assert!(cycle_acts.contains(&TuiAction::ResetServer));
        assert_eq!(st.device, ComputeDevice::GpuOnly);
        st.handle_key(KeyEvent::Esc);

        // Перезагрузка восстанавливает device из tui-prefs.json
        let reloaded = TuiState::load(&TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: true,
        });
        assert_eq!(reloaded.device, ComputeDevice::GpuOnly);
    }

    #[test]
    fn autoconnected_clis_categories_and_last_model_persistence() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());

        // Симулируем динамически полученные каталоги из CLI (без захардкоженных списков)
        seed_codex_models_cache(vec![
            (
                "gpt-6.1-terra".into(),
                "GPT-6.1 Terra".into(),
                "Efficient model that excels at visual understanding".into(),
            ),
            (
                "gpt-6-astra".into(),
                "GPT-6-Astra".into(),
                "Previous generation model for complex coding".into(),
            ),
        ]);
        seed_claude_models_cache(vec![
            (
                "claude-fable-5-2".into(),
                "Claude Fable 5.2".into(),
                "1M контекст".into(),
            ),
            (
                "claude-opus-5-5".into(),
                "Claude Opus 5.5".into(),
                "1M контекст".into(),
            ),
        ]);

        assert_eq!(st.active_model_display(), "Gemma 4 · 26B A4B");

        st.handle_key(KeyEvent::Ctrl('p'));
        let chrome_all = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(!chrome_all.contains("/consent on"));
        assert!(chrome_all.contains("[Все]"));
        assert!(chrome_all.contains(tr("Local", "Локальные")));
        assert!(chrome_all.contains("Codex"));
        assert!(chrome_all.contains("Claude"));
        assert!(chrome_all.contains("Agy"));
        // The first page may be filled by local models on this host.
        assert!(chrome_all.contains("Локальные (на этом ПК)"));
        assert!(!chrome_all.contains("Codex · Авто"));
        let ActiveMenu::ModelPicker { cursor, .. } = &mut st.active_menu else {
            panic!("expected model picker");
        };
        *cursor = 0;
        st.handle_key(KeyEvent::Up);
        let chrome_end = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(chrome_end.contains("Другие · Подписки и API"));
        assert!(!chrome_end.contains("Codex · Авто"));

        // Вкладка «Локальные» (1 Right)
        st.handle_key(KeyEvent::Right);
        let chrome_local = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(chrome_local.contains("[Локальные]"));

        // Переключение вкладки на Codex (Local -> Codex)
        st.handle_key(KeyEvent::Right);
        let chrome_codex = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(chrome_codex.contains("[Codex]"));
        assert!(chrome_codex.contains("GPT-6.1 Terra"));
        assert!(chrome_codex.contains("GPT-6-Astra"));

        // Выбор модели и согласие на передачу контекста — разные действия.
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.provider, ProviderKind::CodexCli);
        assert_eq!(st.model, "gpt-6.1-terra");
        assert!(!st.allow_external);
        assert_eq!(
            normalize_cli_model_arg(st.provider, &st.model).as_deref(),
            Some("gpt-6.1-terra")
        );

        // Вкладка Claude (All -> Local -> Codex -> Claude: 3 Right) показывает динамически загруженные модели
        st.handle_key(KeyEvent::Ctrl('p'));
        for _ in 0..3 {
            st.handle_key(KeyEvent::Right);
        }
        let chrome_claude = render::render_live_chrome(&st, 110, 24, ColorMode::Plain).join("\n");
        assert!(chrome_claude.contains("[Claude]"));
        assert!(chrome_claude.contains("Claude Fable 5.2"));
        assert!(chrome_claude.contains("Claude Opus 5.5"));
        st.handle_key(KeyEvent::Esc);

        // Метаданные каталога Codex объявляют точные нативные уровни для `gpt-6.1-terra`
        crate::agent::ingest_codex_models_json_metadata(
            r#"{"models":[{"slug":"gpt-6.1-terra","default_reasoning_level":"medium","supported_reasoning_levels":["low","medium","high","xhigh"]}]}"#,
        );
        // Команда `/effort xhigh` задаёт нативный уровень усилий модели и сохраняет его
        st.input = "/effort xhigh".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.effort, ReasoningEffort::XHigh);
        assert_eq!(st.active_native_effort().as_deref(), Some("xhigh"));

        // Точные идентификаторы из тестового каталога переключают провайдера независимо от установленных CLI.
        st.input = "/model gpt-6.1-terra".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.provider, ProviderKind::CodexCli);
        assert_eq!(st.model, "gpt-6.1-terra");

        st.input = "/model claude-opus-5-5".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.provider, ProviderKind::ClaudeCli);
        assert_eq!(st.model, "claude-opus-5-5");
        assert!(!st.allow_external);

        // Повторный запуск без `--model` восстанавливает последний выбранный `(provider, model)` из tui-prefs.json
        let restored = TuiState::load_with_mode(
            &TuiConfig {
                data_dir: tmp.path().join("data"),
                workspace: tmp.path().join("ws"),
                provider: ProviderKind::LocalLlama,
                model: "gemma26".into(),
                endpoint: String::new(),
                policy: AgentPolicy::WorkspaceWrite,
                exec_policy: ExecPolicy::ConfirmUserCode,
                allow_external: false,
                pure_models_only: false,
                allow_web: None,
                dynamic_interaction: false,
                resume_session: None,
                color_override: Some(ColorMode::Plain),
                theme_override: None,
                logo_override: None,
                device_override: None,
                explicit_model_cli: false,
            },
            true,
        );
        assert_eq!(restored.provider, ProviderKind::ClaudeCli);
        assert_eq!(restored.model, "claude-opus-5-5");
        assert!(!restored.allow_external);
    }

    #[test]
    fn corrupt_history_is_preserved_when_tui_saves() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let original = data.join("state.json");
        let corrupt = b"{ unfinished";
        std::fs::write(&original, corrupt).unwrap();

        let mut state = test_state(tmp.path());
        assert!(state.state_restore_notice.is_some());
        state.prepare_prompt_turn("Новый разговор после восстановления".into());
        state.persist();
        assert_eq!(std::fs::read(original).unwrap(), corrupt);
        let saved: SavedState = storage::load_json(&state.state_path).unwrap();
        assert_eq!(
            saved.chats[0].messages[0].content,
            "Новый разговор после восстановления"
        );
        let restored = test_state(tmp.path());
        assert_eq!(restored.state_path, state.state_path);
    }

    #[test]
    fn smart_session_titles_skip_greetings_and_prune_empty_on_persist() {
        assert_eq!(derive_session_title("привет"), None);
        assert_eq!(derive_session_title("Привет!!!"), None);
        assert_eq!(derive_session_title("hi"), None);
        assert_eq!(derive_session_title("тест"), None);
        assert_eq!(
            derive_session_title("Привет, почини баг в catalog.rs"),
            Some("Почини баг в catalog.rs".into())
        );

        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        // Пустая сессия не должна сохраняться в state.json как мусор
        st.persist();
        let saved: SavedState = storage::load_json(&tmp.path().join("data/state.json")).unwrap();
        assert!(
            saved.chats.is_empty(),
            "пустая безымянная сессия не должна захламлять state.json"
        );

        // Первое сообщение — приветствие: название не должно залипнуть на «привет»
        st.prepare_prompt_turn("привет".into());
        st.finish_run(Ok(AgentRunResult {
            final_text: "Привет!".into(),
            ..Default::default()
        }));
        assert_ne!(st.active_chat().title.to_lowercase(), "привет");

        // Второе сообщение — реальная задача: название автоматически обновляется
        st.prepare_prompt_turn("сделай нормальные названия сессий".into());
        st.finish_run(Ok(AgentRunResult {
            final_text: "Готово".into(),
            ..Default::default()
        }));
        assert_eq!(st.active_chat().title, "Сделай нормальные названия сессий");
    }

    #[test]
    fn interactive_session_picker_rename_fork_delete_and_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.prepare_prompt_turn("настрой сборку Cargo".into());
        st.finish_run(Ok(AgentRunResult {
            final_text: "Готово".into(),
            ..Default::default()
        }));
        let first_id = st.active_chat().id;

        // /rename фиксирует custom_title
        let mut actions = Vec::new();
        st.execute_slash_command("/rename Сборка Studio", &mut actions);
        assert_eq!(st.active_chat().title, "Сборка Studio");
        assert!(st.active_chat().custom_title);

        // /fork клонирует историю в новую сессию
        st.execute_slash_command("/fork Эксперимент", &mut actions);
        assert_eq!(st.active_chat().title, "Эксперимент");
        assert_ne!(st.active_chat().id, first_id);
        assert_eq!(st.active_chat().messages.len(), 2);

        // Ctrl+R открывает интерактивный SessionPicker
        st.handle_key(KeyEvent::Ctrl('r'));
        assert!(matches!(st.active_menu, ActiveMenu::SessionPicker { .. }));
        let view = render::render_inline_view(&st, 100, 30, ColorMode::Plain).join("\n");
        assert!(view.contains("Сессии"));
        assert!(view.contains("Сборка Studio"));
        assert!(view.contains("Эксперимент"));

        // Ctrl+E переименовывает выбранную сессию прямо внутри меню
        st.handle_key(KeyEvent::Ctrl('e'));
        assert!(matches!(
            st.active_menu,
            ActiveMenu::SessionPicker {
                rename_buf: Some(_),
                ..
            }
        ));
        st.handle_key(KeyEvent::Char('!'));
        st.handle_key(KeyEvent::Enter);
        assert!(
            st.saved_state
                .chats
                .iter()
                .any(|c| c.title == "Эксперимент!")
        );

        // Двойной Delete удаляет выбранную сессию
        let count_before = st.saved_state.chats.len();
        st.handle_key(KeyEvent::Delete);
        assert_eq!(st.saved_state.chats.len(), count_before);
        st.handle_key(KeyEvent::Delete);
        assert_eq!(st.saved_state.chats.len(), count_before - 1);

        // Esc закрывает меню
        st.handle_key(KeyEvent::Esc);
        assert_eq!(st.active_menu, ActiveMenu::None);
    }

    #[test]
    fn hermes_cloud_provider_and_key_commands_configure_dotenv_and_endpoint() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());

        // /key openrouter <secret> сохраняет ключ в приватный .env (0600), не попадая в history и state.json
        for ch in "/key openrouter sk-or-test-secret".chars() {
            st.handle_key(KeyEvent::Char(ch));
        }
        let acts = st.handle_key(KeyEvent::Enter);
        assert!(acts.contains(&TuiAction::RefreshModels));
        assert!(
            !st.history.iter().any(|h| h.contains("sk-or-test-secret")),
            "секретный ключ не должен попадать в tui-history.json"
        );
        assert_eq!(st.provider, ProviderKind::OpenAiCompat);
        assert_eq!(st.endpoint, "https://openrouter.ai/api/v1");
        assert!(!st.allow_external);

        let resolved = crate::agent::resolve_api_key_for_endpoint(
            ProviderKind::OpenAiCompat,
            &st.endpoint,
            Some(&st.data_dir),
        )
        .expect("ключ должен читаться из приватного .env");
        assert_eq!(resolved.expose(), "sk-or-test-secret");

        // /provider routing throughput сохраняет стратегию маршрутизации OpenRouter
        let mut actions = Vec::new();
        st.execute_slash_command("/provider routing throughput", &mut actions);
        assert_eq!(
            st.prefs.openrouter_sort,
            crate::agent::OpenRouterSort::Throughput
        );
    }

    #[test]
    fn stage2_slash_commands_control_sandbox_plan_telemetry_and_lsp() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        let mut actions = Vec::new();

        st.execute_slash_command("/sandbox required", &mut actions);
        assert_eq!(st.limits.sandbox_mode, SandboxMode::Required);
        st.execute_slash_command("/sandbox off", &mut actions);
        assert_eq!(st.limits.sandbox_mode, SandboxMode::Disabled);
        st.execute_slash_command("/sandbox status", &mut actions);
        st.execute_slash_command("/plan", &mut actions);
        st.execute_slash_command("/telemetry", &mut actions);
        st.execute_slash_command("/lsp status", &mut actions);
        assert!(st.transcript.len() >= 6);
    }

    #[test]
    fn stage3_slash_commands_control_workflow_routing_intel_and_checkpoints() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("lib.rs"), "pub fn k() -> i32 { 1 }\n").unwrap();
        let mut st = test_state(tmp.path());
        let mut actions = Vec::new();

        st.execute_slash_command("/workflow review", &mut actions);
        assert_eq!(st.workflow_mode, WorkflowMode::Review);
        assert_eq!(st.limits.sandbox_mode, SandboxMode::Required);

        st.execute_slash_command("/route cost", &mut actions);
        assert_eq!(st.routing_policy, RoutingPolicy::MinimumCost);
        st.execute_slash_command("/route explain Rust borrow checker bug", &mut actions);

        st.execute_slash_command("/intel summary", &mut actions);
        st.execute_slash_command("/intel impact lib.rs", &mut actions);
        st.execute_slash_command("/checkpoints", &mut actions);
        assert!(st.transcript.len() >= 6);
    }

    #[test]
    fn stage4_slash_commands_undo_jobs_and_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        let mut actions = Vec::new();

        std::fs::write(st.workspace.join("f.txt"), "before\n").unwrap();
        let guard = WorkspaceGuard::new(&st.workspace).unwrap();
        let jdir = st
            .limits
            .tx_journal_dir
            .clone()
            .unwrap_or_else(|| st.data_dir.join("tx-journal"));
        let journal = FileTransactionJournal::open(&jdir).unwrap();
        let tx = journal
            .begin(&guard, "t1", "write_file", &["f.txt".into()])
            .unwrap();
        guard.atomic_write_no_follow("f.txt", b"after\n").unwrap();
        journal.commit(&guard, tx).unwrap();

        st.execute_slash_command("/undo", &mut actions);
        assert_eq!(
            std::fs::read_to_string(st.workspace.join("f.txt")).unwrap(),
            "before\n"
        );

        st.execute_slash_command("/jobs", &mut actions);
        st.execute_slash_command("/verify status", &mut actions);
        assert!(st.transcript.len() >= 3);
    }

    #[test]
    fn stage5_skill_picker_ctrl_k_filter_toggle_auto_and_create_template() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        assert!(st.prefs.auto_skills_enabled);

        let mut actions = Vec::new();
        st.execute_slash_command(
            "/skills new my-test-skill Кастомный скилл для тестов",
            &mut actions,
        );
        assert!(
            st.workspace
                .join(".kaic/skills/my-test-skill/SKILL.md")
                .is_file()
        );

        st.handle_key(KeyEvent::Ctrl('k'));
        assert!(matches!(st.active_menu, ActiveMenu::SkillPicker { .. }));

        for ch in "my-test-skill".chars() {
            st.handle_key(KeyEvent::Char(ch));
        }
        st.handle_key(KeyEvent::Char(' '));
        assert!(st.active_skills.iter().any(|s| s == "my-test-skill"));

        st.handle_key(KeyEvent::Ctrl('a'));
        assert!(!st.prefs.auto_skills_enabled);

        st.handle_key(KeyEvent::Esc);
        assert_eq!(st.active_menu, ActiveMenu::None);
    }

    #[test]
    fn stage5_quota_and_swarm_plan_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        let mut actions = Vec::new();

        st.execute_slash_command("/quota aggressive", &mut actions);
        assert_eq!(st.prefs.quota_saver_mode, QuotaSaverMode::Aggressive);
        st.execute_slash_command("/quota balanced", &mut actions);
        assert_eq!(st.prefs.quota_saver_mode, QuotaSaverMode::Balanced);
        st.quota_ledger.record_scout_savings(2000, 400, 2);
        assert_eq!(st.quota_ledger.session_total_saved_tokens(), 1600);
        st.execute_slash_command("/quota reset", &mut actions);
        assert_eq!(st.quota_ledger.session_total_saved_tokens(), 0);

        std::fs::write(st.workspace.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(st.workspace.join("src")).unwrap();
        std::fs::write(st.workspace.join("src/a.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(st.workspace.join("src/b.rs"), "pub fn b() {}\n").unwrap();
        st.execute_slash_command(
            "/swarm plan Исправь src/a.rs и src/b.rs и проверь тесты",
            &mut actions,
        );
        assert!(st.transcript.iter().any(|i| matches!(i, TranscriptItem::Notice { text, is_error: false } if text.contains("DAG-план Swarm"))));

        st.execute_slash_command("/swarm Исправь баг", &mut actions);
        assert!(actions.iter().any(|a| matches!(
            a,
            TuiAction::RunAdaptiveSwarm { prompt, width: 3 } if prompt == "Исправь баг"
        )));
    }

    #[test]
    fn stage5_hud_render_swarm_board_skill_picker_and_arena_fit_terminal() {
        use crate::agent::{
            ArenaCandidateOutcome, SwarmWorkerState, SwarmWorkerStatus, VerificationVerdict,
        };
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.busy = true;
        st.pending_swarm = Some(3);
        st.last_verification = Some(VerificationStatus::VerifiedSuccess);
        st.quota_ledger.record_context_savings(3400);
        st.last_swarm_snapshot = Some(SwarmLiveSnapshot {
            session_id: "adaptive-demo".into(),
            goal: "Почини парсер и проверь тестами".into(),
            wave_current: 2,
            wave_total: 3,
            workers: vec![
                SwarmWorkerState {
                    id: "w1".into(),
                    title: "context_discovery".into(),
                    role: "researcher".into(),
                    model_label: "granite-3b".into(),
                    is_local: true,
                    status: SwarmWorkerStatus::Done,
                    wave: 1,
                    elapsed_ms: 420,
                    tool_calls: 2,
                    changed_files: vec![],
                    current_action: "найдены контракты".into(),
                    owned_paths: vec![],
                    reasoning_effort: None,
                },
                SwarmWorkerState {
                    id: "w2".into(),
                    title: "implement_main".into(),
                    role: "implementer".into(),
                    model_label: "claude-sonnet".into(),
                    is_local: false,
                    status: SwarmWorkerStatus::Running,
                    wave: 2,
                    elapsed_ms: 0,
                    tool_calls: 1,
                    changed_files: vec!["src/lib.rs".into()],
                    current_action: "правит lib.rs".into(),
                    owned_paths: vec!["src/lib.rs".into()],
                    reasoning_effort: Some("high".into()),
                },
            ],
            conflicts: vec![],
            verification: None,
            tokens_saved_est: 2100,
        });
        st.transcript.push(TranscriptItem::Arena(ArenaRunReport {
            task: "Исправь add".into(),
            check_command: Some("cargo test".into()),
            candidates: vec![ArenaCandidateOutcome {
                candidate_id: "cand-1".into(),
                label: "Local-3B".into(),
                model: "granite-3b".into(),
                provider_label: "Local".into(),
                duration_ms: 850,
                changed_files: vec!["src/lib.rs".into()],
                diff_lines_added: 3,
                diff_lines_removed: 1,
                compiles: true,
                tests_passed: 12,
                tests_failed: 0,
                verification: VerificationVerdict {
                    status: VerificationStatus::VerifiedSuccess,
                    accepted: true,
                    missing_requirements: vec![],
                    failures: vec![],
                    summary_ru: "ok".into(),
                },
                summary: "готово".into(),
                patch_unified: String::new(),
                file_snapshots: vec![],
                estimated_cost_usd: 0.0,
                error: None,
            }],
            winner_id: Some("cand-1".into()),
            winner_label: Some("Local-3B".into()),
            arbitration_rationale: "12/12 passed".into(),
            elapsed_ms: 850,
        }));

        for (cols, rows) in [(80u16, 24u16), (120u16, 36u16)] {
            for cm in [ColorMode::Plain, ColorMode::TrueColor] {
                let lines = render::render_inline_view(&st, cols, rows, cm);
                for l in &lines {
                    let vis = strip_ansi_visible(l);
                    assert!(
                        term::display_width(&vis) < cols as usize,
                        "overflow on {cols}x{rows}: {vis}"
                    );
                }
                let joined = lines
                    .iter()
                    .map(|s| strip_ansi_visible(s))
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(joined.contains("KAIC Swarm 3.0"));
                assert!(joined.contains("Арена моделей"));
            }
        }

        st.busy = false;
        st.open_skill_picker();
        for (cols, rows) in [(80u16, 24u16), (120u16, 36u16)] {
            let lines = render::render_inline_view(&st, cols, rows, ColorMode::TrueColor);
            for l in &lines {
                let vis = strip_ansi_visible(l);
                assert!(
                    term::display_width(&vis) < cols as usize,
                    "SkillPicker overflow on {cols}x{rows}: {vis}"
                );
            }
            let joined = lines
                .iter()
                .map(|s| strip_ansi_visible(s))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(joined.contains("Каталог скиллов"));
        }
    }

    #[test]
    fn stage6_hides_effort_selector_for_unsupported_models_and_shows_native_levels() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());

        // Локальная gemma26 не поддерживает настраиваемый reasoning effort — пункт скрыт.
        assert!(!st.active_effort_caps().is_configurable());
        assert!(
            !st.config_menu_items()
                .contains(&ConfigItemKind::ReasoningEffort)
        );
        st.handle_key(KeyEvent::Ctrl('s'));
        let local_menu = render::render_live_chrome(&st, 110, 28, ColorMode::Plain).join("\n");
        assert!(!local_menu.contains("Уровень усилий"));
        assert!(!local_menu.contains("Reasoning effort"));
        assert!(st.set_active_native_effort("high").is_err());
        st.handle_key(KeyEvent::Esc);

        // Codex модель с метаданными: показываются только её точные уровни (включая ultra/persistent).
        crate::agent::ingest_codex_models_json_metadata(
            r#"{"models":[{"slug":"gpt-6.3-stage6","default_reasoning_level":"low","supported_reasoning_levels":["low","medium","high","xhigh","max","ultra","persistent"]}]}"#,
        );
        st.provider = ProviderKind::CodexCli;
        st.model = "gpt-6.3-stage6".into();
        assert!(
            st.config_menu_items()
                .contains(&ConfigItemKind::ReasoningEffort)
        );
        assert_eq!(st.active_native_effort().as_deref(), Some("low"));
        assert!(st.set_active_native_effort("adaptive").is_err());
        assert_eq!(st.set_active_native_effort("ultra").unwrap(), "ultra");
        st.handle_key(KeyEvent::Ctrl('s'));
        let codex_menu = render::render_live_chrome(&st, 110, 28, ColorMode::Plain).join("\n");
        assert!(codex_menu.contains("ultra"));
        assert!(codex_menu.contains("persistent"));
        assert!(!codex_menu.to_lowercase().contains("adaptive"));
    }

    #[test]
    fn stage6_live_effort_and_pause_shortcuts_work_while_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        crate::agent::ingest_codex_models_json_metadata(
            r#"{"models":[{"slug":"gpt-6.3-live","default_reasoning_level":"low","supported_reasoning_levels":["low","high","ultra"]}]}"#,
        );
        st.provider = ProviderKind::CodexCli;
        st.model = "gpt-6.3-live".into();
        st.busy = true;
        let live = LiveEffortControl::new(Some("low".into()));
        let pause = PauseSignal::new();
        st.live_effort_control = Some(live.clone());
        st.pause_signal = Some(pause.clone());

        st.handle_key(KeyEvent::Ctrl('e'));
        assert_eq!(live.get().as_deref(), Some("high"));
        assert_eq!(live.change_count(), 1);
        st.handle_key(KeyEvent::Ctrl('e'));
        assert_eq!(live.get().as_deref(), Some("ultra"));

        st.handle_key(KeyEvent::Ctrl('x'));
        assert!(pause.is_paused());
        assert!(st.status_line.contains("пауза"));
    }

    #[test]
    fn stage6_persistent_mode_toggle_and_hud_elapsed_without_countdown() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.execution_mode = ExecutionMode::Standard;
        st.execute_slash_command("/persistent 24h", &mut Vec::new());
        assert_eq!(st.execution_mode, ExecutionMode::Standard);

        st.execute_slash_command("/persistent on", &mut Vec::new());
        assert_eq!(st.execution_mode, ExecutionMode::Persistent);
        assert_eq!(st.limits.max_wall_secs, 0);
        assert_eq!(st.limits.max_steps, 0);

        st.busy = true;
        st.run_started_at = Some(Instant::now() - Duration::from_secs(75));
        st.status_line = "Работа в Persistent".into();
        let lines = render::render_live_chrome(&st, 120, 24, ColorMode::Plain);
        let joined = lines.join("\n");
        assert!(joined.contains("PERSISTENT"));
        assert!(joined.contains("1m 1"));
        assert!(!joined.contains("осталось"));
        assert!(!joined.contains("countdown"));
        for l in &lines {
            let vis = strip_ansi_visible(l);
            assert!(term::display_width(&vis) < 120, "overflow: {vis}");
        }
    }

    #[test]
    fn stage6_swarm_role_effort_command_validates_and_renders_on_board() {
        use crate::agent::{SwarmWorkerState, SwarmWorkerStatus};
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.provider = ProviderKind::AnthropicApi;
        st.model = "claude-opus-4-6".into();

        st.execute_slash_command("/swarm effort reviewer max", &mut Vec::new());
        assert_eq!(
            st.swarm_role_efforts.get("reviewer").map(String::as_str),
            Some("max")
        );
        st.execute_slash_command("/swarm effort reviewer ultra", &mut Vec::new());
        assert_eq!(
            st.swarm_role_efforts.get("reviewer").map(String::as_str),
            Some("max")
        );
        st.execute_slash_command("/swarm effort reviewer clear", &mut Vec::new());
        assert!(!st.swarm_role_efforts.contains_key("reviewer"));

        st.busy = true;
        st.last_swarm_snapshot = Some(crate::agent::SwarmLiveSnapshot {
            session_id: "sw-eff".into(),
            goal: "effort board".into(),
            wave_current: 1,
            wave_total: 1,
            workers: vec![SwarmWorkerState {
                id: "w1".into(),
                title: "review".into(),
                role: "verifier".into(),
                model_label: "claude-opus-4-6".into(),
                is_local: false,
                status: SwarmWorkerStatus::Running,
                wave: 1,
                elapsed_ms: 0,
                tool_calls: 0,
                changed_files: vec![],
                current_action: "проверка".into(),
                owned_paths: vec![],
                reasoning_effort: Some("max".into()),
            }],
            conflicts: vec![],
            verification: None,
            tokens_saved_est: 0,
        });
        let joined = render::render_inline_view(&st, 120, 28, ColorMode::Plain).join("\n");
        assert!(joined.contains("claude-opus-4-6 [max]"));
    }

    #[test]
    fn consent_on_and_off_persist_across_tui_restarts() {
        let tmp = tempfile::tempdir().unwrap();
        let mk_cfg = || TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::AgyCli,
            model: "gemini-helium".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            explicit_model_cli: false,
            device_override: None,
        };
        let mut st = TuiState::load_with_mode(&mk_cfg(), true);
        assert!(!st.allow_external);
        st.execute_slash_command("/consent on", &mut Vec::new());
        assert!(st.allow_external);
        let reloaded = TuiState::load_with_mode(&mk_cfg(), true);
        assert!(reloaded.allow_external);

        let mut st2 = reloaded;
        st2.execute_slash_command("/consent off", &mut Vec::new());
        assert!(!st2.allow_external);
        let reloaded2 = TuiState::load_with_mode(&mk_cfg(), true);
        assert!(!reloaded2.allow_external);
    }

    #[test]
    fn pure_models_mode_hides_and_blocks_cli_backends_and_persists() {
        let tmp = tempfile::tempdir().unwrap();
        let mk_cfg = || TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            explicit_model_cli: false,
            device_override: None,
        };
        let mut st = TuiState::load_with_mode(&mk_cfg(), true);
        st.provider = ProviderKind::AgyCli;
        st.model = "gemini-helium".into();

        let mut actions = Vec::new();
        st.execute_slash_command("/pure on", &mut actions);
        assert!(st.prefs.pure_models_only);
        assert_eq!(st.provider, ProviderKind::LocalLlama);
        assert_eq!(st.model, "gemma26");
        assert!(actions.contains(&TuiAction::ResetServer));

        let (opts, _) = st.build_model_options();
        assert!(
            opts.iter()
                .all(|o| o.provider.subscription_binary().is_none())
        );

        st.open_provider_picker();
        let ActiveMenu::ProviderPicker { items, .. } = &st.active_menu else {
            panic!("expected provider picker");
        };
        for blocked in ["codex", "claude_cli", "agy"] {
            assert!(!items.iter().any(|p| p.id == blocked), "{blocked}");
        }
        st.active_menu = ActiveMenu::None;

        st.execute_slash_command("/provider codex", &mut Vec::new());
        assert_eq!(st.provider, ProviderKind::LocalLlama);
        st.execute_slash_command("/auth codex", &mut Vec::new());
        assert_eq!(st.provider, ProviderKind::LocalLlama);

        let reloaded = TuiState::load_with_mode(&mk_cfg(), true);
        assert!(reloaded.prefs.pure_models_only);
        let mut st2 = reloaded;
        st2.execute_slash_command("/pure off", &mut Vec::new());
        assert!(!st2.prefs.pure_models_only);
        let (opts_after, _) = st2.build_model_options();
        assert!(
            opts_after
                .iter()
                .any(|o| o.provider.subscription_binary().is_some())
        );
    }

    #[test]
    fn provider_picker_prioritizes_local_and_direct_apis_over_cli_subscriptions() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.standalone = true;
        st.open_provider_picker();
        let ActiveMenu::ProviderPicker { items, .. } = &st.active_menu else {
            panic!("expected provider picker");
        };
        let ids: Vec<&str> = items.iter().map(|i| i.id).collect();
        assert_eq!(ids[0], "local");
        assert_eq!(ids[1], "ollama");
        let last_api_idx = crate::agent::CLOUD_PROVIDERS
            .iter()
            .map(|p| ids.iter().position(|id| *id == p.id).expect(p.id))
            .max()
            .unwrap();
        for cli_id in ["codex", "claude_cli", "agy"] {
            let cli_idx = ids.iter().position(|id| *id == cli_id).expect(cli_id);
            assert!(
                cli_idx > last_api_idx,
                "{cli_id} ({cli_idx}) must appear after all direct APIs ({last_api_idx})"
            );
        }
    }

    #[test]
    fn infer_provider_prefers_direct_api_when_key_configured_and_api_tab_has_starters() {
        let tmp = tempfile::tempdir().unwrap();
        let st = test_state(tmp.path());
        // API tab has curated direct-API starters even before entering keys.
        let (opts_no_key, _) = st.build_model_options();
        let api_indices =
            filtered_model_indices(&opts_no_key, ModelCategory::Api, "", &st.prefs.favorites);
        assert!(
            api_indices
                .iter()
                .any(|&i| opts_no_key[i].model == "gemini-2.5-pro")
        );
        assert!(
            api_indices
                .iter()
                .any(|&i| opts_no_key[i].model == "claude-sonnet-4-6")
        );
        assert!(
            api_indices
                .iter()
                .any(|&i| opts_no_key[i].model == "gpt-4.1")
        );
        assert!(
            api_indices
                .iter()
                .any(|&i| opts_no_key[i].model == "openrouter/auto")
        );

        crate::agent::set_dotenv_key(&st.data_dir, "GEMINI_API_KEY", "test-gem-key").unwrap();
        crate::agent::set_dotenv_key(&st.data_dir, "ANTHROPIC_API_KEY", "test-ant-key").unwrap();
        let (gem_p, gem_ep) = st.infer_provider_and_endpoint_for_model("gemini-2.5-pro");
        assert_eq!(gem_p, ProviderKind::OpenAiCompat);
        assert_eq!(
            gem_ep,
            Some("https://generativelanguage.googleapis.com/v1beta/openai")
        );
        let (ant_p, ant_ep) = st.infer_provider_and_endpoint_for_model("claude-sonnet-4-6");
        assert_eq!(ant_p, ProviderKind::AnthropicApi);
        assert_eq!(ant_ep, Some("https://api.anthropic.com"));
    }

    #[test]
    fn auth_openrouter_emits_pkce_action_and_never_auto_enables_external_consent() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        assert!(!st.allow_external);
        let mut actions = Vec::new();
        st.execute_slash_command("/auth openrouter", &mut actions);
        assert!(actions.contains(&TuiAction::StartOpenRouterOAuth));
        assert!(!st.allow_external);
    }

    #[test]
    fn provider_picker_includes_vertex_and_nous_before_cli_subscriptions() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.standalone = true;
        st.open_provider_picker();
        let ActiveMenu::ProviderPicker { items, .. } = &st.active_menu else {
            panic!("expected provider picker");
        };
        let ids: Vec<&str> = items.iter().map(|i| i.id).collect();
        let nous_idx = ids.iter().position(|id| *id == "nous").expect("nous");
        let vertex_idx = ids.iter().position(|id| *id == "vertex").expect("vertex");
        let codex_idx = ids.iter().position(|id| *id == "codex").expect("codex");
        assert!(nous_idx < vertex_idx);
        assert!(vertex_idx < codex_idx);
        st.active_menu = ActiveMenu::None;

        crate::agent::set_dotenv_key(&st.data_dir, crate::agent::VERTEX_PROJECT_ENV, "demo-gcp")
            .unwrap();
        crate::agent::set_dotenv_key(
            &st.data_dir,
            crate::agent::VERTEX_LOCATION_ENV,
            "us-central1",
        )
        .unwrap();
        st.execute_slash_command("/provider vertex", &mut Vec::new());
        assert_eq!(st.provider, ProviderKind::OpenAiCompat);
        assert!(crate::agent::is_vertex_ai_endpoint(&st.endpoint));
        assert!(!st.allow_external);
    }

    #[test]
    fn hermes_parity_slash_commands_manage_profile_cron_mcp_gateway_and_setup() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());

        st.execute_slash_command("/profile soul Краткий стиль KAIC", &mut Vec::new());
        assert_eq!(
            crate::profiles::read_profile_markdown(&st.data_dir, crate::profiles::SOUL_MD)
                .unwrap()
                .as_deref(),
            Some("Краткий стиль KAIC")
        );

        st.execute_slash_command("/cron create nightly @daily Проверь тесты", &mut Vec::new());
        let jobs = crate::agent::CronStore::open(&st.data_dir.join("cron"))
            .list()
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].local_first);
        st.execute_slash_command("/cron pause nightly", &mut Vec::new());
        assert!(
            !crate::agent::CronStore::open(&st.data_dir.join("cron"))
                .get("nightly")
                .unwrap()
                .unwrap()
                .enabled
        );
        st.execute_slash_command("/cron rm nightly", &mut Vec::new());
        assert!(
            crate::agent::CronStore::open(&st.data_dir.join("cron"))
                .list()
                .unwrap()
                .is_empty()
        );

        st.execute_slash_command("/mcp list", &mut Vec::new());
        st.execute_slash_command("/gateway service-script runit", &mut Vec::new());
        st.execute_slash_command("/setup", &mut Vec::new());
        assert!(st.transcript.iter().any(
            |item| matches!(item, TranscriptItem::Notice { text, .. } if text.contains("svlogd"))
        ));
        assert!(
            st.transcript
                .iter()
                .any(|item| matches!(item, TranscriptItem::Notice { text, .. } if text.contains("KAIC Setup")))
        );
    }

    #[test]
    fn stage10_slash_commands_web_plugin_connector_and_auto_work() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let mut st = TuiState::load(&TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: ws,
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: None,
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: false,
        });

        assert!(st.prefs.allow_web_search);
        assert!(st.limits.allow_web_search);
        st.execute_slash_command("/web off", &mut Vec::new());
        assert!(!st.prefs.allow_web_search);
        assert!(!st.limits.allow_web_search);
        st.execute_slash_command("/web on", &mut Vec::new());
        assert!(st.prefs.allow_web_search);
        assert!(st.limits.allow_web_search);
        st.execute_slash_command("/web providers", &mut Vec::new());

        let mut search_actions = Vec::new();
        st.execute_slash_command("/search --deep Tokio runtime", &mut search_actions);
        assert!(search_actions.iter().any(
            |a| matches!(a, TuiAction::RunAgent(p) if p.contains("Tokio runtime") && p.contains("deep=true"))
        ));

        st.execute_slash_command("/connector catalog", &mut Vec::new());
        st.execute_slash_command("/auto templates", &mut Vec::new());
        st.execute_slash_command(
            "/auto from-template dep-web-watch daily-rust Rust release",
            &mut Vec::new(),
        );
        st.execute_slash_command("/auto list", &mut Vec::new());

        st.execute_slash_command("/plugin marketplace", &mut Vec::new());
        st.execute_slash_command("/plugin install web-research-agent", &mut Vec::new());
        let mut actions = Vec::new();
        st.execute_slash_command("/research Zig 0.15", &mut actions);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, TuiAction::RunPrompt(p) if p.contains("Zig 0.15")))
        );

        // Migration test: legacy tui-prefs.json with allow_web_search=false (no web_search_explicit)
        let mig_dir = tmp.path().join("mig-data");
        std::fs::create_dir_all(&mig_dir).unwrap();
        std::fs::write(
            mig_dir.join("tui-prefs.json"),
            r#"{"allow_web_search":false}"#,
        )
        .unwrap();
        let mig_cfg = TuiConfig {
            data_dir: mig_dir.clone(),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: None,
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: false,
        };
        let mut mig_st = TuiState::load(&mig_cfg);
        assert!(mig_st.prefs.allow_web_search);
        assert!(mig_st.limits.allow_web_search);
        // Explicit /web off persists across reloads
        mig_st.execute_slash_command("/web off", &mut Vec::new());
        assert!(mig_st.prefs.web_search_explicit);
        let reloaded = TuiState::load(&mig_cfg);
        assert!(!reloaded.prefs.allow_web_search);
        assert!(!reloaded.limits.allow_web_search);
    }

    #[test]
    fn stage11_dynamic_mode_2_slash_commands_and_badges_work() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            pure_models_only: false,
            allow_web: None,
            dynamic_interaction: false,
            resume_session: None,
            color_override: None,
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: false,
        };
        let mut st = TuiState::load(&cfg);
        st.execute_slash_command("/dynamic on", &mut Vec::new());
        st.execute_slash_command("/dynamic dry-run on", &mut Vec::new());
        assert!(st.limits.dynamic_dry_run);
        let chrome_dry =
            render::render_live_chrome(&st, 120, 28, term::ColorMode::Plain).join("\n");
        assert!(chrome_dry.contains("dyn·dry"), "chrome={chrome_dry}");

        st.execute_slash_command("/dynamic dry-run off", &mut Vec::new());
        st.execute_slash_command("/dynamic guard strict", &mut Vec::new());
        assert_eq!(
            st.limits.dynamic_guard,
            crate::agent::DynamicGuardMode::Strict
        );
        let chrome_guard =
            render::render_live_chrome(&st, 120, 28, term::ColorMode::Plain).join("\n");
        assert!(chrome_guard.contains("dyn·guard"), "chrome={chrome_guard}");

        st.execute_slash_command("/dynamic guard balanced", &mut Vec::new());
        st.execute_slash_command("/dynamic workflows", &mut Vec::new());
        st.execute_slash_command("/dynamic doctor", &mut Vec::new());
    }
}
