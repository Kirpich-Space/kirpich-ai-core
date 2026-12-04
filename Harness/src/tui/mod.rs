//! Нативный inline-терминальный интерфейс KAIC (без полноэкранного alt-screen и без внешних TUI-крейтов).
//! Работает в основном буфере терминала с нативным scrollback (TrueColor, ANSI-16, SSH, голый TTY).

pub mod logo;
pub mod render;
pub mod term;

use crate::{
    agent::{
        AgentEvent, AgentLimits, AgentPolicy, AgentRunResult, AgentSeat, AgentStreamEvent,
        AnthropicApiBackend, ApprovalGate, ApprovalHandle, CompactionSummary, ContextMetrics,
        ExecPolicy, ManagedServerBackend, OllamaBackend, OpenAiCompatBackend, PendingApproval,
        ProviderKind, ReasoningEffort, SubtaskRecord, cached_agy_models, cached_api_models,
        cached_claude_models, cached_codex_models, cli_models_for_provider, context, find_in_path,
        is_legacy_model_desc, models_loading, normalize_cli_model_arg, probe_providers,
        refresh_models_async, run_agent_with_policies, seed_agy_models_cache,
        seed_claude_models_cache, seed_codex_models_cache,
    },
    catalog, desktop,
    llama::{ActiveBackend, ComputeDevice, ManagedServer, probe_gpu_vram},
    network::Cancel,
    storage::{self, Chat, Message, SavedState},
};
use anyhow::{Context, Result, bail};
use logo::LogoMode;
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use term::{
    ColorMode, InlineViewport, InputParser, KeyEvent, RawTerminalGuard, TuiTheme, is_tty,
    read_stdin_nonblocking, take_resize_flag, terminal_size, wait_stdin_ready,
};
use uuid::Uuid;

pub const CONFIG_ITEMS_COUNT: usize = 12;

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
            Self::Comfortable => "Комфортная",
            Self::Compact => "Компактная",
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

/// Локальные настройки внешнего вида и избранных моделей TUI (`<data_dir>/tui-prefs.json`).
/// Секреты, токены и API-ключи здесь никогда не хранятся.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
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
    Notice {
        text: String,
        is_error: bool,
    },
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
            Self::All => "Все",
            Self::Local => "Локальные",
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Agy => "Agy",
            Self::Api => "API",
            Self::Favorites => "★ Избранное",
        }
    }

    pub fn cycle(self, delta: isize) -> Self {
        let idx = Self::ALL.iter().position(|&c| c == self).unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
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
                    ProviderKind::AnthropicApi | ProviderKind::OpenAiCompat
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TuiAction {
    CommitSlice {
        start: usize,
        end: usize,
    },
    ClearScreen,
    RunPrompt(String),
    CancelRun,
    RespondApproval {
        request_id: String,
        action_digest: String,
        approved: bool,
    },
    ResetServer,
    RefreshModels,
    Redraw,
    Quit,
}

pub struct SlashDef {
    pub cmd: &'static str,
    pub args: &'static str,
    pub desc: &'static str,
    pub shortcut: &'static str,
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
        cmd: "/auth",
        args: "[codex|claude|gemini]",
        desc: "Статус подписок (ChatGPT, Claude, Gemini) и быстрое переключение",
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
        args: "[auto|low|medium|high|xhigh]",
        desc: "Уровень рассуждений и усилий модели (отдельно в настройках)",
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
        args: "[list|use <id>|clear]",
        desc: "Подключить локальные скиллы проекта",
        shortcut: "",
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
        cmd: "/agents",
        args: "",
        desc: "Очередь, результаты и проверка подзадач текущего или последнего хода",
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

pub struct TuiState {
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
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_pos: Option<usize>,
    pub history_draft: String,
    pub autocomplete_idx: usize,
    pub slash_menu_dismissed: bool,
    pub active_menu: ActiveMenu,
    pub scroll_from_bottom: usize,
    pub context_metrics: Option<ContextMetrics>,
    pub pending_approval: Option<PendingApproval>,
    pub busy: bool,
    pub anim_tick: usize,
    pub run_started_at: Option<Instant>,
    pub should_quit: bool,
    pub status_line: String,
    pub last_seat: Option<AgentSeat>,
    pub theme: TuiTheme,
    pub density: DensityMode,
    pub device: ComputeDevice,
    pub effort: ReasoningEffort,
    pub active_compute_badge: Option<String>,
    pub prefs: TuiPrefs,
}

impl TuiState {
    pub fn load(cfg: &TuiConfig) -> Self {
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
        seed_codex_models_cache(prefs.cached_codex_models.clone());
        seed_claude_models_cache(prefs.cached_claude_models.clone());
        seed_agy_models_cache(prefs.cached_agy_models.clone());

        let (init_provider, init_model, init_endpoint) = if !cfg.explicit_model_cli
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

        let mut st = Self {
            data_dir: cfg.data_dir.clone(),
            workspace: cfg.workspace.clone(),
            provider: init_provider,
            model: init_model,
            endpoint: init_endpoint,
            policy: init_policy,
            exec_policy: init_exec_policy,
            allow_external: cfg.allow_external,
            dynamic_interaction_enabled: init_dynamic,
            limits,
            active_skills: Vec::new(),
            saved_state,
            state_path,
            state_restore_notice,
            session_idx,
            transcript: Vec::new(),
            turn_start_idx: 0,
            input: String::new(),
            cursor: 0,
            history,
            history_pos: None,
            history_draft: String::new(),
            autocomplete_idx: 0,
            slash_menu_dismissed: false,
            active_menu: ActiveMenu::None,
            scroll_from_bottom: 0,
            context_metrics: None,
            pending_approval: None,
            busy: false,
            anim_tick: 0,
            run_started_at: None,
            should_quit: false,
            status_line: String::new(),
            last_seat: None,
            theme,
            density,
            device,
            effort,
            active_compute_badge: None,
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
            && self.input.starts_with('/')
            && !self.input.contains('\n')
            && !self.input.contains(' ')
            && !matching_slash_commands(&self.input).is_empty()
    }

    pub fn open_model_picker(&mut self) {
        let (items, ollama_live_count) = self.build_model_options();
        let category = match (self.model.is_empty(), self.provider) {
            (true, ProviderKind::OllamaLocal) => ModelCategory::Local,
            (true, ProviderKind::OpenAiCompat | ProviderKind::AnthropicApi) => ModelCategory::Api,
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
        let mut items: Vec<_> = [
            (ProviderKind::LocalLlama, "llama.cpp", "Локально"),
            (ProviderKind::OllamaLocal, "Ollama", "Локально"),
            (ProviderKind::CodexCli, "Codex CLI", "CLI"),
            (ProviderKind::ClaudeCli, "Claude Code", "CLI"),
            (ProviderKind::AgyCli, "Antigravity CLI", "CLI"),
        ]
        .into_iter()
        .map(|(kind, label, status)| ProviderOption {
            id: kind.short_label(),
            label,
            status: if status == "CLI" && find_in_path(kind.short_label()).is_none() {
                "CLI не найден"
            } else {
                status
            },
            active: kind == self.provider,
        })
        .collect();
        items.extend(crate::agent::CLOUD_PROVIDERS.iter().map(|preset| {
            ProviderOption {
                id: preset.id,
                label: preset.label,
                status: if crate::agent::resolve_api_key_for_endpoint(
                    preset.provider_kind,
                    preset.base_url,
                    Some(&self.data_dir),
                )
                .is_some()
                {
                    "API · ключ задан"
                } else {
                    "API · нужен ключ"
                },
                active: active_cloud.is_some_and(|active| active.id == preset.id),
            }
        }));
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
            return "Модель не выбрана".into();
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
        let mut engines = vec!["GGUF"];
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
        let caps = probe_providers();
        let cli_ready =
            |kind: ProviderKind| -> bool { caps.iter().any(|c| c.provider == kind && c.available) };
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
                badge_ru: "Локально · GGUF".into(),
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
                badge_ru: "Локально · GGUF".into(),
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
                badge_ru: "Локально · Ollama".into(),
                detail_ru: "установлена в Ollama · 127.0.0.1".into(),
                size_label: bytes.map(format_human_bytes),
            });
        }

        // 3. Автоматически подключённые подписочные CLI (каталоги берутся динамически из самих CLI)
        for (prov, badge, missing_msg) in [
            (
                ProviderKind::CodexCli,
                "Codex · CLI Backend",
                "CLI codex не найден в PATH",
            ),
            (
                ProviderKind::ClaudeCli,
                "Claude · CLI Backend",
                "CLI claude не найден в PATH",
            ),
            (
                ProviderKind::AgyCli,
                "Antigravity · CLI Backend",
                "CLI agy не найден в PATH",
            ),
        ] {
            let ready = cli_ready(prov);
            let loading = ready && models_loading(prov);
            for (model_id, title, desc) in cli_models_for_provider(prov) {
                let is_auto = model_id.ends_with("-auto");
                let show_in_all = ready && !is_auto && !is_legacy_model_desc(&desc);
                let detail_ru = if !ready {
                    missing_msg.into()
                } else if is_auto && loading {
                    "обновление каталога из CLI…".into()
                } else if desc.is_empty() {
                    "подключён".into()
                } else {
                    format!("{desc} · подключён")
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
            detail_parts.push("облачный API".to_string());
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
                detail_ru: "получена из /v1/models · готова".into(),
                size_label: None,
            });
        }

        // 5. Сохранённые пользователем кастомные модели
        for cm in &self.prefs.custom_models {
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
                    detail_ru: "добавлена пользователем".into(),
                    size_label: None,
                });
            }
        }

        // Гарантируем присутствие активной пары (provider, model)
        if !self.model.is_empty()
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
                    detail_ru: "текущая конфигурация сессии".into(),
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

    fn rebuild_transcript_from_active_chat(&mut self) {
        self.transcript.clear();
        self.turn_start_idx = 0;
        let chat = self.saved_state.chats[self.session_idx].clone();
        if !chat.options.workspace_path.is_empty()
            && Path::new(&chat.options.workspace_path).is_dir()
        {
            self.workspace = PathBuf::from(&chat.options.workspace_path);
        }
        if chat.options.context >= 512 {
            self.limits.max_context_tokens = chat.options.context as usize;
        }
        for msg in &chat.messages {
            match msg.role.as_str() {
                "user" => self.transcript.push(TranscriptItem::User {
                    text: msg.content.clone(),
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

    pub fn finish_run(&mut self, res: Result<AgentRunResult>) {
        self.busy = false;
        self.run_started_at = None;
        self.pending_approval = None;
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
                if let Some(msg) = self.saved_state.chats[self.session_idx].messages.last_mut()
                    && msg.role == "assistant"
                {
                    if msg.content.trim().is_empty() {
                        msg.content = run.final_text.clone();
                    }
                    msg.state = if run.cancelled {
                        "остановлено".into()
                    } else if run.blocked {
                        "блокер".into()
                    } else {
                        "готов".into()
                    };
                    msg.changed_files = run.changed_files.clone();
                    msg.subtasks = run.subtasks;
                }
                self.status_line = if run.cancelled {
                    "Остановлено пользователем".into()
                } else if run.blocked {
                    "Остановлено ограничением безопасности".into()
                } else if run.changed_files.is_empty() {
                    String::new()
                } else {
                    format!("Изменено файлов: {}", run.changed_files.len())
                };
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
        let preset = match id.to_ascii_lowercase().as_str() {
            "codex" | "claude" | "agy" => None,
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
        let endpoint = if let Some(preset) = preset {
            preset.base_url.to_string()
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
        self.persist();
        actions.push(TuiAction::ResetServer);
        actions.push(TuiAction::RefreshModels);

        let label = preset.map_or_else(|| kind.label_ru(), |preset| preset.label);
        let mut notice = format!("Провайдер: {label}");
        if let Some(preset) = preset
            && crate::agent::resolve_api_key_for_endpoint(
                kind,
                &self.endpoint,
                Some(&self.data_dir),
            )
            .is_none()
        {
            notice.push_str(&format!(
                " · настройте ключ через /key {} <ключ>",
                preset.id
            ));
        }
        if self.model.is_empty() {
            notice.push_str(" · выберите модель: Ctrl+P или /model <id>");
        }
        self.push_notice(notice, false);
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
                        }
                    }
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

    fn handle_config_menu_key(&mut self, key: KeyEvent) -> Vec<TuiAction> {
        let ActiveMenu::ConfigMenu { cursor } = self.active_menu else {
            return Vec::new();
        };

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
                let next = if cursor == 0 {
                    CONFIG_ITEMS_COUNT - 1
                } else {
                    cursor - 1
                };
                self.active_menu = ActiveMenu::ConfigMenu { cursor: next };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Down | KeyEvent::Tab => {
                let next = (cursor + 1) % CONFIG_ITEMS_COUNT;
                self.active_menu = ActiveMenu::ConfigMenu { cursor: next };
                vec![TuiAction::Redraw]
            }
            KeyEvent::Left | KeyEvent::Right | KeyEvent::Enter | KeyEvent::Char(' ') => {
                let delta: isize = if matches!(key, KeyEvent::Left) { -1 } else { 1 };
                let mut actions = Vec::new();
                match cursor {
                    0 => {
                        self.open_model_picker();
                        actions.push(TuiAction::RefreshModels);
                    }
                    1 => {
                        self.effort = self.effort.cycle(delta);
                        self.prefs.effort = self.effort;
                        self.persist_prefs();
                    }
                    2 => {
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
                    3 => {
                        self.prefs.logo_mode = self.prefs.logo_mode.cycle(delta);
                        self.persist_prefs();
                    }
                    4 => {
                        self.density = self.density.toggle();
                        self.persist_prefs();
                    }
                    5 => {
                        self.device = self.device.cycle(delta);
                        self.prefs.device = self.device;
                        self.active_compute_badge = None;
                        self.persist_prefs();
                        actions.push(TuiAction::ResetServer);
                    }
                    6 => {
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
                    7 => {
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
                    8 => {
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
                    9 => {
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
                    10 => {
                        self.allow_external = !self.allow_external;
                        self.persist();
                        if self.allow_external {
                            actions.push(TuiAction::RefreshModels);
                        }
                    }
                    11 => self.set_dynamic_mode(!self.dynamic_interaction_enabled, &mut actions),
                    _ => {}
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

        // 2. Интерактивные меню: ModelPicker / ThemePicker / ConfigMenu / SessionPicker
        match self.active_menu {
            ActiveMenu::ModelPicker { .. } => return self.handle_model_picker_key(key),
            ActiveMenu::ProviderPicker { .. } => return self.handle_provider_picker_key(key),
            ActiveMenu::ThemePicker { .. } => return self.handle_theme_picker_key(key),
            ActiveMenu::ConfigMenu { .. } => return self.handle_config_menu_key(key),
            ActiveMenu::SessionPicker { .. } => return self.handle_session_picker_key(key),
            ActiveMenu::None => {}
        }

        match key {
            KeyEvent::Esc => {
                if self.is_slash_menu_open() {
                    self.slash_menu_dismissed = true;
                    actions.push(TuiAction::Redraw);
                } else if !self.input.is_empty() {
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
                self.input.drain(..self.cursor);
                self.cursor = 0;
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
            KeyEvent::Paste(text) => {
                self.insert_str(&text);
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
                    self.input.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.autocomplete_idx = 0;
                    self.slash_menu_dismissed = false;
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Delete => {
                if self.cursor < self.input.len() {
                    let next = next_char_boundary(&self.input, self.cursor);
                    self.input.drain(self.cursor..next);
                    self.autocomplete_idx = 0;
                    self.slash_menu_dismissed = false;
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Left => {
                if self.cursor > 0 {
                    self.cursor = prev_char_boundary(&self.input, self.cursor);
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Right => {
                if self.cursor < self.input.len() {
                    self.cursor = next_char_boundary(&self.input, self.cursor);
                    actions.push(TuiAction::Redraw);
                }
            }
            KeyEvent::Tab => {
                if self.input.starts_with('/') && !self.input.contains('\n') {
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
                let resolved_slash = if self.is_slash_menu_open() {
                    let matches = matching_slash_commands(&self.input);
                    matches
                        .get(self.autocomplete_idx % matches.len())
                        .map(|&idx| SLASH_COMMANDS[idx].cmd.to_string())
                } else {
                    None
                };

                let submitted = std::mem::take(&mut self.input);
                self.cursor = 0;
                self.history_pos = None;
                self.autocomplete_idx = 0;
                self.slash_menu_dismissed = false;

                let effective = resolved_slash
                    .as_deref()
                    .unwrap_or_else(|| submitted.trim());
                if effective.is_empty() {
                    return actions;
                }
                let is_secret_cmd = effective.starts_with("/key ");
                if !is_secret_cmd && self.history.last().is_none_or(|last| last != effective) {
                    self.history.push(effective.to_string());
                }
                if effective.starts_with('/') {
                    self.execute_slash_command(effective, &mut actions);
                } else if self.busy {
                    self.push_notice(
                        "Агент выполняет задачу. Нажмите Esc для остановки перед новым запросом.",
                        true,
                    );
                } else if self.model.trim().is_empty() {
                    self.input = effective.to_string();
                    self.cursor = self.input.len();
                    self.push_notice(
                        "Выберите модель через Ctrl+P, затем отправьте задачу.",
                        true,
                    );
                } else {
                    if self.transcript.len() > self.turn_start_idx {
                        let prev_end = self.transcript.len();
                        actions.push(TuiAction::CommitSlice {
                            start: self.turn_start_idx,
                            end: prev_end,
                        });
                        self.turn_start_idx = prev_end;
                    }
                    self.prepare_prompt_turn(effective.to_string());
                    actions.push(TuiAction::RunPrompt(effective.to_string()));
                }
                actions.push(TuiAction::Redraw);
            }
            _ => {}
        }

        actions
    }

    fn insert_str(&mut self, s: &str) {
        self.input.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next_pos = match self.history_pos {
            None => {
                self.history_draft = self.input.clone();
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

    pub fn prepare_prompt_turn(&mut self, prompt: String) {
        self.busy = true;
        self.anim_tick = 0;
        self.run_started_at = Some(Instant::now());
        self.scroll_from_bottom = 0;
        self.status_line = "Подготовка запроса…".into();
        self.transcript.push(TranscriptItem::User {
            text: prompt.clone(),
        });
        let chat = &mut self.saved_state.chats[self.session_idx];
        chat.updated_at = storage::epoch_now();
        if !chat.custom_title
            && is_trivial_greeting_or_generic(&chat.title)
            && let Some(smart_title) = derive_session_title(&prompt)
        {
            chat.title = smart_title;
        }
        chat.messages.push(Message::user(prompt));
        chat.messages.push(Message::assistant());
        self.persist();
    }

    fn execute_slash_command(&mut self, raw: &str, actions: &mut Vec<TuiAction>) {
        let mut parts = raw.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let arg1 = parts.next();
        let arg2 = parts.next();
        let rest_after_cmd = raw.strip_prefix(cmd).map(str::trim).unwrap_or("");

        match cmd {
            "/help" => {
                let mut lines = String::from("Команды терминального интерфейса:\n");
                for d in SLASH_COMMANDS {
                    if d.args.is_empty() {
                        lines.push_str(&format!("  {:12} — {}\n", d.cmd, d.desc));
                    } else {
                        lines.push_str(&format!("  {} {} — {}\n", d.cmd, d.args, d.desc));
                    }
                }
                lines.push_str(
                    "Клавиши: Ctrl+P модели (←→ вкладки, Ctrl+F ★) · Ctrl+G темы (живой предпросмотр) · Ctrl+S настройки · Ctrl+J новая строка · Ctrl+O детали инструмента · Ctrl+T все инструменты · Esc стоп",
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
                Some(raw_eff) => match ReasoningEffort::parse_str(raw_eff) {
                    Some(eff) => {
                        self.effort = eff;
                        self.prefs.effort = eff;
                        self.persist_prefs();
                        self.push_notice(format!("Уровень усилий: {}", eff.label_ru()), false);
                    }
                    None => self
                        .push_notice("Использование: /effort [auto|low|medium|high|xhigh]", true),
                },
                None => {
                    self.push_notice(
                        format!(
                            "Уровень усилий: {} (настройка: Ctrl+S или /effort [auto|low|medium|high|xhigh])",
                            self.effort.label_ru()
                        ),
                        false,
                    );
                }
            },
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
            "/auth" | "/login" => match arg1.map(|s| s.to_lowercase()).as_deref() {
                Some("codex" | "chatgpt" | "openai-sub") => {
                    if find_in_path("codex").is_some() {
                        self.provider = ProviderKind::CodexCli;
                        self.active_compute_badge = None;
                        if normalize_cli_model_arg(ProviderKind::CodexCli, &self.model).is_none() {
                            self.model = cli_models_for_provider(ProviderKind::CodexCli)
                                .into_iter()
                                .find(|(id, _, _)| !id.ends_with("-auto"))
                                .map(|(id, _, _)| id)
                                .unwrap_or_else(|| "codex-auto".into());
                        }
                        self.persist();
                        actions.push(TuiAction::ResetServer);
                        actions.push(TuiAction::RefreshModels);
                        self.push_notice(
                            format!(
                                "Подписка ChatGPT (Codex) подключена к KAIC Harness · модель: {}. Откройте Ctrl+P → Codex для выбора.",
                                self.model
                            ),
                            false,
                        );
                    } else {
                        self.push_notice(
                            "CLI `codex` не найден в PATH. Установите: `sudo npm i -g @openai/codex` и выполните `codex login`.",
                            true,
                        );
                    }
                }
                Some("claude" | "anthropic-sub") => {
                    if find_in_path("claude").is_some() {
                        self.provider = ProviderKind::ClaudeCli;
                        self.active_compute_badge = None;
                        if normalize_cli_model_arg(ProviderKind::ClaudeCli, &self.model).is_none() {
                            self.model = cli_models_for_provider(ProviderKind::ClaudeCli)
                                .into_iter()
                                .find(|(id, _, _)| !id.ends_with("-auto"))
                                .map(|(id, _, _)| id)
                                .unwrap_or_else(|| "claude-auto".into());
                        }
                        self.persist();
                        actions.push(TuiAction::ResetServer);
                        actions.push(TuiAction::RefreshModels);
                        self.push_notice(
                            format!(
                                "Подписка Claude подключена к KAIC Harness · модель: {}. Откройте Ctrl+P → Claude для выбора.",
                                self.model
                            ),
                            false,
                        );
                    } else {
                        self.push_notice(
                            "CLI `claude` не найден в PATH. Установите Claude Code и выполните `claude login`.",
                            true,
                        );
                    }
                }
                Some("gemini" | "agy" | "antigravity" | "google-sub") => {
                    if find_in_path("agy").is_some() {
                        self.provider = ProviderKind::AgyCli;
                        self.active_compute_badge = None;
                        if normalize_cli_model_arg(ProviderKind::AgyCli, &self.model).is_none() {
                            self.model = cli_models_for_provider(ProviderKind::AgyCli)
                                .into_iter()
                                .find(|(id, _, _)| !id.ends_with("-auto"))
                                .map(|(id, _, _)| id)
                                .unwrap_or_else(|| "agy-auto".into());
                        }
                        self.persist();
                        actions.push(TuiAction::ResetServer);
                        actions.push(TuiAction::RefreshModels);
                        self.push_notice(
                            format!(
                                "Подписка Gemini (Antigravity) подключена к KAIC Harness · модель: {}. Откройте Ctrl+P → Agy для выбора.",
                                self.model
                            ),
                            false,
                        );
                    } else {
                        self.push_notice(
                            "CLI `agy` не найден в PATH. Установите Antigravity CLI и авторизуйтесь.",
                            true,
                        );
                    }
                }
                _ => {
                    let subs = [
                        (
                            "ChatGPT (Codex)",
                            "codex",
                            ProviderKind::CodexCli,
                            "codex login",
                        ),
                        (
                            "Claude (Pro/Max)",
                            "claude",
                            ProviderKind::ClaudeCli,
                            "claude login",
                        ),
                        ("Gemini (Antigravity)", "agy", ProviderKind::AgyCli, "agy"),
                    ];
                    let mut out =
                        String::from("Подписки моделей (работают напрямую внутри KAIC Harness):\n");
                    for (label, bin, kind, login_hint) in subs {
                        let installed = find_in_path(bin).is_some();
                        let count = cli_models_for_provider(kind)
                            .iter()
                            .filter(|(id, _, _)| !id.ends_with("-auto"))
                            .count();
                        let mark = if installed { "✓" } else { "✗" };
                        let status = if installed {
                            format!("подключён ({count} мод.) · `/auth {bin}`")
                        } else {
                            format!("не найден · установите `{bin}` и выполните `{login_hint}`")
                        };
                        out.push_str(&format!("  {mark} {:22} — {status}\n", label));
                    }
                    let api_count = crate::agent::CLOUD_PROVIDERS
                        .iter()
                        .filter(|p| {
                            crate::agent::resolve_preset_api_key(p, Some(&self.data_dir)).is_some()
                        })
                        .count();
                    out.push_str(&format!(
                        "\nОблачные API-ключи (Hermes-style .env): настроено {api_count} из {} (`/provider`, `/key <id> <ключ>`).\n\
                         Нажмите `Ctrl+P` для выбора любой модели.",
                        crate::agent::CLOUD_PROVIDERS.len()
                    ));
                    self.push_notice(out, false);
                }
            },
            "/key" => {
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
                        self.provider = opt.provider;
                        self.model = opt.model.clone();
                        self.active_compute_badge = None;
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
                    "Сводка сессии «{}» (#{}):\n  Провайдер / модель: {} / {}\n  Устройство: {} (активно: {})\n  Endpoint: {}\n  Каталог: {}\n  Политики: files={} · exec={}\n  Контекст: {}\n  Тема / логотип / плотность: {} · {} · {}\n  Системный промпт: {} симв. · Скиллы: {} · Избранных моделей: {}\n  Динамический режим: {}",
                    normalize_session_title(self.active_chat()),
                    short_uuid(self.active_chat().id),
                    self.provider.label_ru(),
                    self.model,
                    self.device.label_ru(),
                    self.active_compute_badge
                        .as_deref()
                        .unwrap_or("ещё не запущен"),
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
                Some(raw_ep) => match ExecPolicy::parse_str(raw_ep) {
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
                },
                None => self.push_notice(
                    format!("Политика запуска кода: {}", self.exec_policy.label_en()),
                    false,
                ),
            },
            "/consent" => match arg1 {
                Some("on") | Some("true") => {
                    self.allow_external = true;
                    self.persist();
                    actions.push(TuiAction::RefreshModels);
                    self.push_notice(
                        "Разрешение на передачу контекста внешнему провайдеру включено.",
                        false,
                    );
                }
                Some("off") | Some("false") => {
                    self.allow_external = false;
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
            "/dinamic" | "/dynamic" | "/dinamyc" => match (arg1, arg2) {
                (Some("on"), None) => self.set_dynamic_mode(true, actions),
                (Some("off" | "stop"), None) => self.set_dynamic_mode(false, actions),
                (None, None) => self.set_dynamic_mode(!self.dynamic_interaction_enabled, actions),
                (Some("status"), None) => {
                    let input = if crate::agent::uinput_linux::is_uinput_writable() {
                        "доступен"
                    } else {
                        "недоступен"
                    };
                    let screen = if find_in_path("grim").is_some() { "найден" } else { "не найден" };
                    self.push_notice(format!(
                        "Динамический режим: {} · /dev/uinput {input} · grim {screen}. Esc — отменить ход.",
                        if self.dynamic_interaction_enabled { "включён" } else { "выключен" }
                    ), false);
                }
                _ => self.push_notice("Использование: /dinamic [on|off|status]", true),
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
            "/compact" => {
                let comp = self.compact_session_messages();
                self.push_notice(
                    format!(
                        "История сжата: свернуто сообщений — {}, оценка токенов {} -> {}",
                        comp.dropped_messages, comp.tokens_before, comp.tokens_after
                    ),
                    false,
                );
            }
            "/skills" => match arg1 {
                Some("clear") => {
                    self.active_skills.clear();
                    self.saved_state.chats[self.session_idx]
                        .options
                        .skills
                        .clear();
                    self.persist();
                    self.push_notice("Подключённые скиллы очищены.", false);
                }
                Some("use") => {
                    let Some(id) = arg2 else {
                        self.push_notice("Использование: /skills use <id>", true);
                        return;
                    };
                    match read_skill_any(&self.workspace, id) {
                        Ok(content) => {
                            let opts = &mut self.saved_state.chats[self.session_idx].options;
                            if !opts.skills.is_empty() {
                                opts.skills.push_str("\n\n");
                            }
                            opts.skills.push_str(&format!("# Skill: {id}\n{content}"));
                            if !self.active_skills.iter().any(|s| s == id) {
                                self.active_skills.push(id.to_string());
                            }
                            self.persist();
                            self.push_notice(format!("Подключён скилл: {id}"), false);
                        }
                        Err(e) => self.push_notice(format!("{e}"), true),
                    }
                }
                _ => {
                    let mut names = list_workspace_skill_ids(&self.workspace);
                    for s in desktop::skills::discover() {
                        if !names.contains(&s.id) {
                            names.push(s.id);
                        }
                    }
                    if names.is_empty() {
                        self.push_notice("Скиллы не найдены.", false);
                    } else {
                        self.push_notice(
                            format!("Доступные скиллы ({}): {}", names.len(), names.join(", ")),
                            false,
                        );
                    }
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
            other => {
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
                TranscriptItem::Notice { .. } => {}
            }
        }
        guard.atomic_write_no_follow(trimmed, md.as_bytes())?;
        Ok(self.workspace.join(trimmed))
    }

    pub fn compact_session_messages(&mut self) -> CompactionSummary {
        let mut wire: Vec<serde_json::Value> = self.saved_state.chats[self.session_idx]
            .messages
            .iter()
            .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
            .collect();
        let tokens_before = context::estimate_messages_tokens(&wire);
        let mut changed_files: Vec<String> = self.saved_state.chats[self.session_idx]
            .messages
            .iter()
            .flat_map(|m| m.changed_files.iter().cloned())
            .collect();
        changed_files.sort();
        changed_files.dedup();

        let prev_compactions = self.context_metrics.map(|m| m.compactions).unwrap_or(0);
        let target_limit = (tokens_before / 2)
            .max(512)
            .min(self.limits.max_context_tokens);
        if let Some(summary) =
            context::compact_wire_messages(&mut wire, target_limit, &changed_files, None, true)
        {
            let msgs = &mut self.saved_state.chats[self.session_idx].messages;
            let keep_tail = msgs.split_off(msgs.len().saturating_sub(6));
            let first_user = msgs.iter().find(|m| m.role == "user").cloned();
            let mut summary_msg = Message::user(summary.summary.clone());
            summary_msg.role = "system".into();
            msgs.clear();
            if let Some(u0) = first_user {
                msgs.push(u0);
            }
            msgs.push(summary_msg);
            msgs.extend(keep_tail);
            self.persist();
            let wire_after: Vec<serde_json::Value> = self.saved_state.chats[self.session_idx]
                .messages
                .iter()
                .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
                .collect();
            self.context_metrics = Some(context::context_metrics(
                &wire_after,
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

fn list_workspace_skill_ids(workspace: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for rel in [".kaic/skills", "skills"] {
        let dir = workspace.join(rel);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() && p.join("SKILL.md").is_file() {
                if let Some(id) = p.file_name().and_then(|n| n.to_str()) {
                    out.push(id.to_string());
                }
            } else if p.is_file()
                && p.extension().and_then(|e| e.to_str()) == Some("md")
                && let Some(stem) = p.file_stem().and_then(|n| n.to_str())
            {
                out.push(stem.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn read_skill_any(workspace: &Path, id: &str) -> Result<String> {
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        bail!("Некорректный идентификатор скилла: {id}");
    }
    for rel in [".kaic/skills", "skills"] {
        let dir_skill = workspace.join(rel).join(id).join("SKILL.md");
        if dir_skill.is_file() {
            return Ok(std::fs::read_to_string(&dir_skill)?);
        }
        let md_skill = workspace.join(rel).join(format!("{id}.md"));
        if md_skill.is_file() {
            return Ok(std::fs::read_to_string(&md_skill)?);
        }
    }
    let val = desktop::skills::read_json(id)?;
    val["content"]
        .as_str()
        .map(ToString::to_string)
        .context("Содержимое скилла отсутствует")
}

enum UiInputMsg {
    Key(KeyEvent),
    Resize,
    Eof,
    CliModelsRefreshed,
}

enum RunnerMsg {
    Stream(AgentStreamEvent),
    BackendReady {
        badge: String,
        fallback_notice: Option<String>,
    },
    Finished {
        result: Result<AgentRunResult>,
        server: Option<ManagedServer>,
    },
}

fn emit_welcome_and_prior<W: Write>(
    viewport: &mut InlineViewport,
    out: &mut W,
    state: &mut TuiState,
    cols: u16,
    color: ColorMode,
) -> io::Result<()> {
    let logo_proto = state.prefs.logo_mode.resolve(color);
    let welcome = render::render_welcome_banner(state, cols, color, logo_proto);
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
    crate::agent::WorkspaceGuard::new(&cfg.workspace)?;
    let color = cfg
        .color_override
        .unwrap_or_else(|| ColorMode::detect(false));
    let mut state = TuiState::load(&cfg);
    if let Some(notice) = state.state_restore_notice.take() {
        eprintln!("[KAIC] {notice}");
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    if !is_tty() {
        return run_piped_fallback(&rt, &mut state);
    }

    let _guard = RawTerminalGuard::enter()?;
    rt.block_on(async move {
        let mut viewport = InlineViewport::new();
        {
            let (cols, _) = terminal_size();
            let mut out = io::stdout().lock();
            emit_welcome_and_prior(&mut viewport, &mut out, &mut state, cols, color)?;
        }

        let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<UiInputMsg>();
        let refresh_tx = in_tx.clone();
        let refresh_data_dir = state.data_dir.clone();
        let trigger_refresh = move |allow_ext: bool, force_cloud: bool| {
            let tx = refresh_tx.clone();
            let tx_cloud = refresh_tx.clone();
            refresh_models_async(
                allow_ext,
                Arc::new(move || {
                    let _ = tx.send(UiInputMsg::CliModelsRefreshed);
                }),
            );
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
            let mut parser = InputParser::default();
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

        let (run_tx, mut run_rx) = tokio::sync::mpsc::unbounded_channel::<RunnerMsg>();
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
                let chrome_lines = render::render_live_chrome(&state, cols, color);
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
                                    TuiAction::RunPrompt(prompt) => {
                                        let cancel = Cancel::default();
                                        let (gate, handle) = ApprovalGate::interactive();
                                        active_cancel = Some(cancel.clone());
                                        active_approval = Some(handle);
                                        let tx = run_tx.clone();
                                        let srv = cached_server.take();
                                        let turn_cfg = state.current_as_config();
                                        let turn_effort = state.effort;
                                        let prior = build_prior_messages(state.active_chat());
                                        let limits = state.limits.clone();
                                        std::thread::spawn(move || {
                                            match tokio::runtime::Builder::new_current_thread()
                                                .enable_all()
                                                .build()
                                            {
                                                Ok(worker_rt) => worker_rt.block_on(
                                                    execute_agent_turn(
                                                        turn_cfg,
                                                        turn_effort,
                                                        prompt,
                                                        prior,
                                                        limits,
                                                        srv,
                                                        cancel,
                                                        gate,
                                                        tx.clone(),
                                                    ),
                                                ),
                                                Err(e) => {
                                                    let _ = tx.send(RunnerMsg::Finished {
                                                        result: Err(e.into()),
                                                        server: srv,
                                                    });
                                                }
                                            }
                                        });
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
                        } => {
                            state.active_compute_badge = Some(badge);
                            if let Some(note) = fallback_notice {
                                state.push_notice(note, false);
                            }
                            needs_redraw = true;
                        }
                        RunnerMsg::Finished { result, server } => {
                            cached_server = server;
                            active_cancel = None;
                            active_approval = None;
                            state.finish_run(result);
                            needs_redraw = true;
                        }
                    }
                }
            }
        }

        if let Some(cancel) = active_cancel {
            cancel.cancel();
        }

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
            prior.push(Message::user(m.content.clone()));
        } else if m.role == "assistant" && !m.content.trim().is_empty() {
            let mut am = Message::assistant();
            am.content = m.content.clone();
            prior.push(am);
        }
    }
    if prior.last().is_some_and(|m| m.role == "user") {
        prior.pop();
    }
    let _ = chat.options.messages(Vec::new()).map(|sys| {
        for s in sys.into_iter().rev() {
            prior.insert(0, s);
        }
    });
    prior
}

#[allow(clippy::too_many_arguments)]
async fn execute_agent_turn(
    cfg: TuiConfig,
    effort: ReasoningEffort,
    prompt: String,
    prior_messages: Vec<Message>,
    limits: AgentLimits,
    mut server: Option<ManagedServer>,
    cancel: Cancel,
    gate: ApprovalGate,
    tx: tokio::sync::mpsc::UnboundedSender<RunnerMsg>,
) {
    let mut sink = |ev: AgentStreamEvent| {
        let _ = tx.send(RunnerMsg::Stream(ev));
    };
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
                    let device = cfg.device_override.unwrap_or_else(ComputeDevice::from_env);
                    let requested_ctx = limits.max_context_tokens.clamp(4096, 262_144) as u32;
                    if !server
                        .as_mut()
                        .is_some_and(|s| s.matches_with_device(model, requested_ctx, device))
                    {
                        server.take();
                        let _ = tx.send(RunnerMsg::Stream(AgentStreamEvent::Status(format!(
                            "Загрузка {}…",
                            model.alias()
                        ))));
                        let tx_status = tx.clone();
                        match ManagedServer::start_with_device(
                            model,
                            requested_ctx,
                            device,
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
                        });
                    }
                    let srv_ref = server.as_mut().unwrap();
                    let mut turn_limits = limits;
                    turn_limits.max_context_tokens = srv_ref.profile.context as usize;
                    let mut backend = ManagedServerBackend::new(srv_ref, model.alias().into());
                    run_agent_with_policies(
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        turn_limits,
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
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
                Ok(mut backend) => {
                    run_agent_with_policies(
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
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
            let api_key = crate::agent::resolve_api_key_for_endpoint(
                ProviderKind::OpenAiCompat,
                cfg.endpoint.trim(),
                Some(&cfg.data_dir),
            );
            let openrouter_sort =
                storage::load_json::<TuiPrefs>(&cfg.data_dir.join("tui-prefs.json"))
                    .map(|p| p.openrouter_sort)
                    .unwrap_or_default();
            match OpenAiCompatBackend::new(
                cfg.endpoint.trim(),
                cfg.model.clone(),
                api_key,
                cfg.allow_external,
            ) {
                Ok(backend) => {
                    let mut backend = backend
                        .with_effort(effort)
                        .with_openrouter_sort(openrouter_sort);
                    run_agent_with_policies(
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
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
            let api_key = crate::agent::resolve_api_key_for_endpoint(
                ProviderKind::AnthropicApi,
                ep,
                Some(&cfg.data_dir),
            )
            .unwrap_or_default();
            let model_id = if cfg.model == "gemma26" {
                "claude-sonnet-5-5".to_string()
            } else {
                cfg.model.clone()
            };
            match AnthropicApiBackend::new(ep, model_id, api_key, cfg.allow_external) {
                Ok(mut backend) => {
                    run_agent_with_policies(
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
                        &cancel,
                        &gate,
                        &mut sink,
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli => {
            match crate::agent::CliModelBackend::new(
                cfg.provider,
                normalize_cli_model_arg(cfg.provider, &cfg.model),
                effort,
                cfg.workspace.clone(),
                cfg.allow_external,
            ) {
                Ok(mut backend) => {
                    run_agent_with_policies(
                        &mut backend,
                        &cfg.workspace,
                        &prompt,
                        &prior_messages,
                        cfg.policy,
                        cfg.exec_policy,
                        limits,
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
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut actions = Vec::new();
        if trimmed.starts_with('/') {
            state.execute_slash_command(trimmed, &mut actions);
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
            continue;
        }
        if state.model.trim().is_empty() {
            eprintln!("Укажите модель через /model <id> перед отправкой задачи.");
            continue;
        }
        state.prepare_prompt_turn(trimmed.to_string());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cancel = Cancel::default();
        let gate = ApprovalGate::deny_all();
        let cfg = state.current_as_config();
        let effort = state.effort;
        let prior = build_prior_messages(state.active_chat());
        let limits = state.limits.clone();
        let srv = cached_server.take();
        rt.block_on(async move {
            execute_agent_turn(
                cfg,
                effort,
                trimmed.to_string(),
                prior,
                limits,
                srv,
                cancel,
                gate,
                tx,
            )
            .await;
        });
        while let Ok(msg) = rx.try_recv() {
            match msg {
                RunnerMsg::Stream(AgentStreamEvent::TextDelta(d)) => print!("{d}"),
                RunnerMsg::BackendReady {
                    badge,
                    fallback_notice,
                } => {
                    state.active_compute_badge = Some(badge);
                    if let Some(note) = fallback_notice {
                        eprintln!("[KAIC] {note}");
                    }
                }
                RunnerMsg::Finished { result, server } => {
                    cached_server = server;
                    state.finish_run(result);
                    println!();
                }
                RunnerMsg::Stream(sev) => state.apply_stream_event(sev),
            }
        }
    }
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

        let picker_chrome = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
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
        let custom_view = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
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

        let chrome = render::render_live_chrome(&st, 110, ColorMode::TrueColor).join("\n");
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

        // Ctrl+S открывает ConfigMenu; переключаем Уровень усилий, LogoMode и DensityMode стрелками
        st.handle_key(KeyEvent::Ctrl('s'));
        assert!(matches!(st.active_menu, ActiveMenu::ConfigMenu { .. }));
        st.handle_key(KeyEvent::Down); // 1: Уровень усилий
        st.handle_key(KeyEvent::Right); // Auto -> Low
        assert_eq!(st.effort, ReasoningEffort::Low);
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
    fn provider_picker_navigates_filters_and_keeps_consent_explicit() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = test_state(tmp.path());
        st.execute_slash_command("/provider", &mut Vec::new());
        assert!(st.transcript.is_empty());
        let rows = render::render_live_chrome(&st, 44, ColorMode::Plain);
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
            render::render_live_chrome(&st, 44, ColorMode::Plain)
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
        let menu = render::render_live_chrome(&st, 44, ColorMode::Plain).join("\n");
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
                .all(|a| !matches!(a, TuiAction::RunPrompt(_)))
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
                |a| matches!(a, TuiAction::RunPrompt(p) if p.contains("первая") && p.contains('\n'))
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
        let chrome = render::render_live_chrome(&st, 100, term::ColorMode::Plain).join("\n");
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
        let menu_txt =
            strip_ansi_visible(&render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n"));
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
        let chrome_all = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
        assert!(!chrome_all.contains("/consent on"));
        assert!(chrome_all.contains("[Все]"));
        assert!(chrome_all.contains("Локальные"));
        assert!(chrome_all.contains("Codex"));
        assert!(chrome_all.contains("Claude"));
        assert!(chrome_all.contains("Agy"));
        // Категории «Локальные» и «Другие» разделены визуально, служебные «· Авто» не загромождают [Все]
        assert!(chrome_all.contains("Локальные (на этом ПК)"));
        assert!(!chrome_all.contains("Codex · Авто"));
        let ActiveMenu::ModelPicker { cursor, .. } = &mut st.active_menu else {
            panic!("expected model picker");
        };
        *cursor = 0;
        st.handle_key(KeyEvent::Up);
        let chrome_end = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
        assert!(chrome_end.contains("Другие · Подписки и API"));
        assert!(!chrome_end.contains("Codex · Авто"));

        // Вкладка «Локальные» (1 Right)
        st.handle_key(KeyEvent::Right);
        let chrome_local = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
        assert!(chrome_local.contains("[Локальные]"));

        // Переключение вкладки на Codex (Local -> Codex)
        st.handle_key(KeyEvent::Right);
        let chrome_codex = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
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
        let chrome_claude = render::render_live_chrome(&st, 110, ColorMode::Plain).join("\n");
        assert!(chrome_claude.contains("[Claude]"));
        assert!(chrome_claude.contains("Claude Fable 5.2"));
        assert!(chrome_claude.contains("Claude Opus 5.5"));
        st.handle_key(KeyEvent::Esc);

        // Команда `/effort xhigh` задаёт уровень усилий отдельно от модели и сохраняет его
        st.input = "/effort xhigh".into();
        st.cursor = st.input.len();
        st.handle_key(KeyEvent::Enter);
        assert_eq!(st.effort, ReasoningEffort::XHigh);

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
        let restored = TuiState::load(&TuiConfig {
            data_dir: tmp.path().join("data"),
            workspace: tmp.path().join("ws"),
            provider: ProviderKind::LocalLlama,
            model: "gemma26".into(),
            endpoint: String::new(),
            policy: AgentPolicy::WorkspaceWrite,
            exec_policy: ExecPolicy::ConfirmUserCode,
            allow_external: false,
            dynamic_interaction: false,
            resume_session: None,
            color_override: Some(ColorMode::Plain),
            theme_override: None,
            logo_override: None,
            device_override: None,
            explicit_model_cli: false,
        });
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
}
