//! Рендерер inline-интерфейса терминала KAIC (нативный scrollback без полноэкранного alt-screen).
//!
//! Строго следует официальной дизайн-системе `Desige/`:
//! - Канонические палитры `Carbon` (`#0B0B0C`), `Bone` (`#F4F1EC`) и инженерные профили из `kaic-palette.json`;
//! - Фирменный акцент обжига `kiln-500` (`#D2602C`) и контрастный чёрный текст `on-brand` (`#0B0B0C`);
//! - Официальный знак `Desige/kaic-mark.svg` и wordmark `Desige/kaic-wordmark-on-{dark,light}.svg`
//!   в 2K-разрешении (`2048×690`) с настраиваемым каскадом протоколов (`LogoMode`).

use super::{
    ActiveMenu, ConfigItemKind, DensityMode, ModelCategory, ProviderOption, SLASH_COMMANDS,
    SkillCategory, TranscriptItem, TuiState, filtered_model_indices, filtered_providers,
    filtered_session_indices, filtered_skill_indices, format_relative_time_ru,
    logo::{LogoMode, LogoProtocol, render_official_logo, render_wordmark_inline},
    matching_slash_commands, normalize_session_title, photo_marker, session_model_label,
    short_uuid,
    term::{
        ColorMode, Rgb, StyleRole, TuiTheme, display_width, pad_right_cols, sanitize_terminal_text,
        style_rgb, style_themed, theme_swatch_bar, theme_tokens, truncate_cols, wrap_text,
    },
};
use crate::{
    agent::{
        AgentPolicy, ExecPolicy, ProviderKind, QuotaSaverMode, SkillEntry, SwarmWorkerStatus,
        VerificationStatus, format_elapsed_duration,
    },
    locale::text as tr,
};

const SPINNER_UNICODE: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPINNER_ASCII: &[&str] = &["|", "/", "-", "\\"];

/// Безопасная рабочая ширина строки (`cols - 1`), исключающая авто-перенос (`xenl`) на границе PTY.
fn safe_line_width(cols: u16) -> usize {
    (cols as usize).saturating_sub(1)
}

fn is_local_locality(state: &TuiState) -> bool {
    match state.provider {
        ProviderKind::LocalLlama | ProviderKind::OllamaLocal => true,
        ProviderKind::OpenAiCompat => {
            let ep = state.endpoint.trim();
            ep.contains("127.0.0.1") || ep.contains("localhost") || ep.contains("[::1]")
        }
        _ => false,
    }
}

fn human_policy_ru(policy: AgentPolicy) -> &'static str {
    match policy {
        AgentPolicy::ReadOnly => tr("read-only files", "только чтение файлов"),
        AgentPolicy::ApprovalRequired => {
            tr("approve file writes", "запись файлов с подтверждением")
        }
        AgentPolicy::WorkspaceWrite => tr("workspace writes", "запись в рабочую область"),
        AgentPolicy::FullAccess => tr("full access", "без ограничений (full-access)"),
    }
}

fn human_exec_ru(exec: ExecPolicy) -> &'static str {
    match exec {
        ExecPolicy::Disabled => tr("execution disabled", "запуск кода отключён"),
        ExecPolicy::SafeInspectOnly => tr("safe checks", "безопасные проверки"),
        ExecPolicy::ConfirmUserCode => tr("confirmed execution", "код с подтверждением"),
        ExecPolicy::AllowWorkspaceBuilds => tr("workspace builds", "сборки рабочей области"),
        ExecPolicy::Unrestricted => tr("unrestricted execution", "без ограничений (любые команды)"),
    }
}

/// Умное сокращение пути строго по границам каталогов (`~/…/Kirpich_Soft/KAIC`),
/// без обрубания имён папок на середине слова.
fn shorten_workspace_path(path: &std::path::Path, max_cols: usize) -> String {
    let raw = sanitize_terminal_text(&path.display().to_string());
    let shortened = if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && let Some(rest) = raw.strip_prefix(&home)
    {
        if rest.is_empty() {
            "~".to_string()
        } else {
            format!("~{rest}")
        }
    } else {
        raw
    };
    if display_width(&shortened) <= max_cols {
        return shortened;
    }

    let prefix = if shortened.starts_with("~/") {
        "~/…/"
    } else if shortened.starts_with('/') {
        "/…/"
    } else {
        "…/"
    };
    let body = shortened
        .strip_prefix("~/")
        .or_else(|| shortened.strip_prefix('/'))
        .unwrap_or(&shortened);
    let parts: Vec<&str> = body.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return truncate_cols(&shortened, max_cols);
    }

    // Набираем максимальное число последних сегментов пути целиком
    let mut kept: Vec<&str> = Vec::new();
    for seg in parts.iter().rev() {
        let mut candidate_parts = kept.clone();
        candidate_parts.push(seg);
        candidate_parts.reverse();
        let candidate = format!("{prefix}{}", candidate_parts.join("/"));
        if display_width(&candidate) <= max_cols {
            kept.push(seg);
        } else {
            break;
        }
    }
    if !kept.is_empty() {
        kept.reverse();
        return format!("{prefix}{}", kept.join("/"));
    }
    let last = parts.last().copied().unwrap_or("");
    truncate_cols(&format!("{prefix}{last}"), max_cols)
}

// ---------------------------------------------------------------------------
// Вспомогательные примитивы для чистых скруглённых карточек (`╭─ ... ─╮`)
// в эстетике `Desige/kaic-architecture.svg`
// ---------------------------------------------------------------------------

fn card_top(title: &str, right_meta: &str, w: usize, color: ColorMode, theme: TuiTheme) -> String {
    let inner = w.saturating_sub(2);
    let accent_txt = if color == ColorMode::Plain || title.is_empty() {
        String::new()
    } else {
        "▎ ".to_string()
    };
    let title = truncate_cols(title, inner.saturating_sub(4 + display_width(&accent_txt)));
    let left_vis = format!(" {accent_txt}{title} ");
    let lw = display_width(&left_vis);
    let meta_budget = inner.saturating_sub(lw + 4);
    let right_txt = if right_meta.is_empty() || meta_budget == 0 {
        String::new()
    } else {
        format!(" {} ", truncate_cols(right_meta, meta_budget))
    };
    let rw = display_width(&right_txt);
    let fill = inner.saturating_sub(lw + rw + 2);
    let mid_dash = "─".repeat(fill);
    if color == ColorMode::Plain {
        return truncate_cols(&format!("╭─{left_vis}{mid_dash}{right_txt}─╮"), w);
    }
    let b = |s: &str| style_themed(StyleRole::Border, color, theme, s);
    let bar = style_themed(StyleRole::Brand, color, theme, "▎");
    let title_styled = if accent_txt.is_empty() {
        style_themed(StyleRole::Ink, color, theme, &format!(" {title} "))
    } else {
        format!(
            " {bar} {}",
            style_themed(StyleRole::Ink, color, theme, &format!("{title} "))
        )
    };
    let meta_styled = style_themed(StyleRole::Muted, color, theme, &right_txt);
    format!(
        "{}{}{}{}{}",
        b("╭─"),
        title_styled,
        b(&mid_dash),
        meta_styled,
        b("─╮"),
    )
}

fn card_sep_labeled(
    title: &str,
    right_meta: &str,
    w: usize,
    color: ColorMode,
    theme: TuiTheme,
) -> String {
    let inner = w.saturating_sub(2);
    let left_txt = if title.is_empty() {
        String::new()
    } else {
        format!(" {} ", truncate_cols(title, inner.saturating_sub(4)))
    };
    let lw = display_width(&left_txt);
    let meta_budget = inner.saturating_sub(lw + 4);
    let right_txt = if right_meta.is_empty() || meta_budget == 0 {
        String::new()
    } else {
        format!(" {} ", truncate_cols(right_meta, meta_budget))
    };
    let rw = display_width(&right_txt);
    if lw == 0 && rw == 0 {
        return card_sep(w, color, theme);
    }
    let fill = inner.saturating_sub(lw + rw + 2);
    let mid_dash = "─".repeat(fill);
    if color == ColorMode::Plain {
        return truncate_cols(&format!("├─{left_txt}{mid_dash}{right_txt}─┤"), w);
    }
    let b = |s: &str| style_themed(StyleRole::Border, color, theme, s);
    format!(
        "{}{}{}{}{}",
        b("├─"),
        style_themed(StyleRole::BrandText, color, theme, &left_txt),
        b(&mid_dash),
        style_themed(StyleRole::Muted, color, theme, &right_txt),
        b("─┤"),
    )
}

fn card_sep(w: usize, color: ColorMode, theme: TuiTheme) -> String {
    let line = format!("├{}┤", "─".repeat(w.saturating_sub(2)));
    style_themed(StyleRole::Border, color, theme, &line)
}

fn card_bottom(hint: &str, w: usize, color: ColorMode, theme: TuiTheme) -> String {
    let inner = w.saturating_sub(2);
    if hint.trim().is_empty() {
        let plain = format!("╰{}╯", "─".repeat(inner));
        return style_themed(StyleRole::Border, color, theme, &plain);
    }
    let hint_txt = truncate_cols(&format!(" {hint} "), inner.saturating_sub(2));
    let hw = display_width(&hint_txt);
    let fill = inner.saturating_sub(hw + 1);
    if color == ColorMode::Plain {
        return truncate_cols(&format!("╰─{hint_txt}{}╯", "─".repeat(fill)), w);
    }
    let b = |s: &str| style_themed(StyleRole::Border, color, theme, s);
    format!(
        "{}{}{}",
        b("╰─"),
        style_themed(StyleRole::Muted, color, theme, &hint_txt),
        b(&format!("{}╯", "─".repeat(fill))),
    )
}

fn card_wrap_row(inner_styled: &str, color: ColorMode, theme: TuiTheme) -> String {
    if color == ColorMode::Plain {
        return format!("│{inner_styled}│");
    }
    let bar = style_themed(StyleRole::Border, color, theme, "│");
    format!("{bar}{inner_styled}{bar}")
}

fn card_row_padded(
    content_styled: &str,
    vis_w: usize,
    inner_w: usize,
    color: ColorMode,
    theme: TuiTheme,
) -> String {
    let pad = " ".repeat(inner_w.saturating_sub(vis_w));
    card_wrap_row(&format!("{content_styled}{pad}"), color, theme)
}

struct StyledLine {
    styled: String,
    vis_w: usize,
}

impl StyledLine {
    fn new() -> Self {
        Self {
            styled: String::new(),
            vis_w: 0,
        }
    }

    fn push(&mut self, styled_seg: &str, seg_vis_w: usize) {
        self.styled.push_str(styled_seg);
        self.vis_w += seg_vis_w;
    }

    fn push_styled(&mut self, role: StyleRole, color: ColorMode, theme: TuiTheme, plain: &str) {
        if plain.is_empty() {
            return;
        }
        self.vis_w += display_width(plain);
        self.styled
            .push_str(&style_themed(role, color, theme, plain));
    }

    fn push_plain(&mut self, plain: &str) {
        if plain.is_empty() {
            return;
        }
        self.vis_w += display_width(plain);
        self.styled.push_str(plain);
    }
}

fn context_progress_bar(pct: u8) -> String {
    let filled = (((pct as usize) + 10) / 20).min(5);
    format!("{}{}", "▰".repeat(filled), "▱".repeat(5 - filled))
}

fn short_policy_tag_ru(policy: AgentPolicy) -> &'static str {
    match policy {
        AgentPolicy::ReadOnly => tr("read", "чтение"),
        AgentPolicy::ApprovalRequired => tr("approval", "с подтвержд."),
        AgentPolicy::WorkspaceWrite => tr("write", "запись"),
        AgentPolicy::FullAccess => tr("full", "без огран."),
    }
}

fn short_exec_tag_ru(exec: ExecPolicy) -> &'static str {
    match exec {
        ExecPolicy::Disabled => tr("exec off", "код выкл."),
        ExecPolicy::SafeInspectOnly => tr("checks", "проверки"),
        ExecPolicy::ConfirmUserCode => tr("ask to run", "код: запрос"),
        ExecPolicy::AllowWorkspaceBuilds => tr("builds", "сборки"),
        ExecPolicy::Unrestricted => tr("full", "без огран."),
    }
}

/// Архитектурная брендированная приветственная карточка KAIC в верхней части сессии
/// (в эстетике `Desige/kaic-architecture.svg`, строго без вертикального центрирования и без настольного маскота).
pub fn render_welcome_banner(
    state: &TuiState,
    cols: u16,
    color: ColorMode,
    protocol: Option<LogoProtocol>,
) -> Vec<String> {
    let w = safe_line_width(cols);
    let inner_w = w.saturating_sub(2);
    let theme = state.theme;
    let active_model = state.active_model_display();
    let local_mode = is_local_locality(state);
    let (loc_dot, loc_tag, loc_badge_role, loc_role, loc_desc) = if local_mode {
        (
            "●",
            "LOCAL-FIRST",
            StyleRole::LocalBadge,
            StyleRole::ModelLocal,
            format!(
                "Локальная модель · {active_model} ({}) · данные на этом ПК",
                state.provider.short_label()
            ),
        )
    } else {
        let is_cli = matches!(
            state.provider,
            ProviderKind::CodexCli | ProviderKind::ClaudeCli | ProviderKind::AgyCli
        );
        (
            "◆",
            if is_cli { "SUBSCRIPTION" } else { "DIRECT API" },
            StyleRole::CloudBadge,
            StyleRole::ModelCloud,
            if is_cli {
                format!(
                    "{} · {active_model} · {}",
                    tr("Model", "Модель"),
                    tr("Subscription", "Подписка")
                )
            } else {
                format!("{} · {active_model} · Direct API", tr("Model", "Модель"))
            },
        )
    };

    let mut out = Vec::new();

    if protocol.is_none() || w < 32 {
        let title = " KAIC";
        let info = truncate_cols(
            &format!(" · {active_model} · {}", theme.id()),
            w.saturating_sub(display_width(title)),
        );
        out.push(format!(
            "{}{}",
            style_themed(StyleRole::BrandText, color, theme, title),
            style_themed(loc_role, color, theme, &info),
        ));
        let rule = "─".repeat(w);
        out.push(style_themed(StyleRole::Border, color, theme, &rule));
        return out;
    }
    let proto = protocol.expect("visible logo");
    let logo = render_official_logo(color, theme, proto, w);

    // Верхняя рейка карточки в стиле `Desige/kaic-architecture.svg` (НЕ содержит слова `KAIC` во избежание дублирования!)
    let welcome_top = {
        let mut left = StyledLine::new();
        if color != ColorMode::Plain {
            left.push_plain(" ");
            left.push_styled(StyleRole::Brand, color, theme, "▎");
        }
        left.push_styled(StyleRole::Muted, color, theme, " Kirpich AI Core ");

        let mut pills = StyledLine::new();
        if w >= 74 {
            if color == ColorMode::Plain {
                pills.push_plain(&format!(" {loc_dot} {loc_tag} · PURE RUST "));
            } else {
                let b1 = format!(" {loc_dot} {loc_tag} ");
                let b2 = " PURE RUST ";
                pills.push_plain(" ");
                pills.push(
                    &style_themed(loc_badge_role, color, theme, &b1),
                    display_width(&b1),
                );
                pills.push_plain(" ");
                pills.push(
                    &style_themed(StyleRole::BrandOutlineBadge, color, theme, b2),
                    display_width(b2),
                );
                pills.push_plain(" ");
            }
        } else if w >= 54 {
            let b1 = format!(" {loc_dot} {loc_tag} ");
            pills.push_plain(" ");
            if color == ColorMode::Plain {
                pills.push_plain(&b1);
            } else {
                pills.push(
                    &style_themed(loc_badge_role, color, theme, &b1),
                    display_width(&b1),
                );
            }
            pills.push_plain(" ");
        }

        let fill = inner_w.saturating_sub(left.vis_w + pills.vis_w + 2);
        let mid_dash = "─".repeat(fill);
        if color == ColorMode::Plain {
            truncate_cols(&format!("╭─{}{mid_dash}{}─╮", left.styled, pills.styled), w)
        } else {
            let b = |s: &str| style_themed(StyleRole::Border, color, theme, s);
            format!(
                "{}{}{}{}{}",
                b("╭─"),
                left.styled,
                b(&mid_dash),
                pills.styled,
                b("─╮"),
            )
        }
    };

    if logo.lines.len() >= 2 && w >= 54 {
        out.push(welcome_top);
        let div_w = 3usize; // " │ "
        let right_w = inner_w.saturating_sub(1 + logo.width_cols + div_w).max(18);
        let text_budget = right_w.saturating_sub(1).max(16);
        let ws_str = shorten_workspace_path(&state.workspace, text_budget.saturating_sub(11));

        // Строка 0: Wordmark (или описание при 2K SVG) + бейдж темы справа
        let row0 = {
            let mut l = StyledLine::new();
            let theme_chip_txt = format!(" {} ", theme.id());
            let theme_chip_w =
                display_width(&theme_chip_txt) + if color == ColorMode::Plain { 2 } else { 0 };
            if logo.includes_wordmark {
                let header_line = tr(
                    "KAIC Harness · Local · Direct API · Subscriptions",
                    "KAIC Harness · Локальные · Direct API · Подписки",
                );
                let tag = truncate_cols(header_line, text_budget.saturating_sub(theme_chip_w + 2));
                l.push_styled(StyleRole::Ink, color, theme, &tag);
            } else {
                let wm = render_wordmark_inline(color, theme);
                l.push(&wm, 4);
                let budget = text_budget.saturating_sub(4 + theme_chip_w + 2);
                let sub = if budget >= 28 {
                    tr(" · Native agent harness", " · Нативная агентная среда")
                } else if budget >= 14 {
                    " · Rust + ASM"
                } else {
                    ""
                };
                let clipped_sub = truncate_cols(sub, budget);
                l.push_styled(StyleRole::Muted, color, theme, &clipped_sub);
            }
            if right_w > l.vis_w + theme_chip_w + 1 {
                l.push_plain(&" ".repeat(right_w - l.vis_w - theme_chip_w));
                if color == ColorMode::Plain {
                    l.push_plain(&format!("[{}]", theme.id()));
                } else {
                    l.push(
                        &style_themed(StyleRole::Keycap, color, theme, &theme_chip_txt),
                        theme_chip_w,
                    );
                }
            }
            l
        };

        // Строка 1: Статус модели и локальности в тёплой фирменной гамме (без синего/голубого)
        let row1 = {
            let mut l = StyledLine::new();
            let model_text = if text_budget < 54 {
                if local_mode {
                    format!(" {} · {active_model}", tr("Local", "Локально"))
                } else {
                    format!(
                        " Внешний · {} · {active_model}",
                        state.provider.short_label()
                    )
                }
            } else {
                format!(" {loc_desc}")
            };
            let dot_role = if local_mode {
                StyleRole::Brand
            } else {
                StyleRole::Muted
            };
            l.push_styled(dot_role, color, theme, loc_dot);
            let clipped = truncate_cols(&model_text, text_budget.saturating_sub(1));
            l.push_styled(loc_role, color, theme, &clipped);
            l
        };

        // Строка 2: Рабочий каталог с иконкой ⌂
        let row2 = {
            let mut l = StyledLine::new();
            l.push_styled(StyleRole::BrandText, color, theme, "⌂ ");
            let rest = truncate_cols(
                &format!("{}{ws_str}", tr("Workspace: ", "Каталог: ")),
                text_budget.saturating_sub(2),
            );
            if let Some(after) = rest.strip_prefix(tr("Workspace: ", "Каталог: ")) {
                l.push_styled(
                    StyleRole::Muted,
                    color,
                    theme,
                    tr("Workspace: ", "Каталог: "),
                );
                l.push_styled(StyleRole::Ink, color, theme, after);
            } else {
                l.push_styled(StyleRole::Muted, color, theme, &rest);
            }
            l
        };

        // Строка 3: Двухосевой контур безопасности (`Axis 1` Файлы + `Axis 2` Код)
        let row3 = {
            let mut l = StyledLine::new();
            let pol_full = human_policy_ru(state.policy);
            let exec_full = human_exec_ru(state.exec_policy);
            let mode_extra = if state.execution_mode.is_persistent() {
                format!("  ·  {}", state.execution_mode.short_badge())
            } else {
                String::new()
            };
            let effort_extra = state
                .active_native_effort()
                .map(|e| format!("  ·  effort:{e}"))
                .unwrap_or_default();
            // "⛨ " (2) + tr("Files: ", "Файлы: ") (7) + pol + "  ·  " (5) + "⚙ " (2) + tr("Exec: ", "Код: ") (5) + exec = 21 + pol + exec
            let full_w = 21
                + display_width(pol_full)
                + display_width(exec_full)
                + display_width(&mode_extra)
                + display_width(&effort_extra);
            if text_budget >= full_w {
                l.push_styled(StyleRole::BrandText, color, theme, "⛨ ");
                l.push_styled(StyleRole::Muted, color, theme, tr("Files: ", "Файлы: "));
                l.push_styled(StyleRole::Ink, color, theme, pol_full);
                l.push_styled(StyleRole::Muted, color, theme, "  ·  ");
                l.push_styled(StyleRole::Warn, color, theme, "⚙ ");
                l.push_styled(StyleRole::Muted, color, theme, tr("Exec: ", "Код: "));
                l.push_styled(StyleRole::Ink, color, theme, exec_full);
                if !mode_extra.is_empty() {
                    l.push_styled(StyleRole::BrandText, color, theme, &mode_extra);
                }
                if !effort_extra.is_empty() {
                    l.push_styled(StyleRole::Muted, color, theme, &effort_extra);
                }
            } else if text_budget >= 42 {
                let p_short = short_policy_tag_ru(state.policy);
                let e_short = short_exec_tag_ru(state.exec_policy);
                l.push_styled(StyleRole::BrandText, color, theme, "⛨ ");
                l.push_styled(
                    StyleRole::Muted,
                    color,
                    theme,
                    &format!("{}{p_short}  ·  ", tr("Files: ", "Файлы: ")),
                );
                l.push_styled(StyleRole::Warn, color, theme, "⚙ ");
                l.push_styled(
                    StyleRole::Muted,
                    color,
                    theme,
                    &format!("{}{e_short}", tr("Exec: ", "Код: ")),
                );
            } else {
                let compact = truncate_cols(
                    &format!(
                        "Доступ: {} · {}",
                        short_policy_tag_ru(state.policy),
                        short_exec_tag_ru(state.exec_policy)
                    ),
                    text_budget,
                );
                l.push_styled(StyleRole::Muted, color, theme, &compact);
            }
            l
        };

        // Строка 4: Панель быстрых клавиш с инженерными кейкапами
        let row4 = {
            let mut l = StyledLine::new();
            let chips = [
                (" / ", tr(" commands", " команды"), true),
                (" Ctrl+P ", tr(" models", " модели"), false),
                (" Ctrl+K ", tr(" skills", " скиллы"), false),
                (" Ctrl+R ", tr(" sessions", " сессии"), false),
                (" Ctrl+G ", tr(" themes", " темы"), false),
                (" Ctrl+S ", tr(" settings", " настройки"), false),
            ];
            for (idx, (key, lbl, primary)) in chips.iter().enumerate() {
                let gap = if idx == 0 { 0 } else { 2 };
                let kw = if color == ColorMode::Plain {
                    display_width(key.trim()) + 2
                } else {
                    display_width(key)
                };
                let lw = display_width(lbl);
                if l.vis_w + gap + kw + lw > text_budget {
                    break;
                }
                if gap > 0 {
                    l.push_plain("  ");
                }
                if color == ColorMode::Plain {
                    l.push_plain(&format!("[{}]", key.trim()));
                } else {
                    let role = if *primary {
                        StyleRole::BrandBadge
                    } else {
                        StyleRole::Keycap
                    };
                    l.push(&style_themed(role, color, theme, key), kw);
                }
                l.push_styled(StyleRole::Muted, color, theme, lbl);
            }
            if l.vis_w == 0 {
                let fb = truncate_cols(
                    tr(
                        "Enter a task or / for commands",
                        "Введите задачу или / для команд",
                    ),
                    right_w,
                );
                l.push_styled(StyleRole::Muted, color, theme, &fb);
            }
            l
        };

        let info_lines = [row0, row1, row2, row3, row4];
        let rows_n = logo.lines.len().max(info_lines.len());
        let sep_col = if color == ColorMode::Plain {
            " │ ".to_string()
        } else {
            format!(" {} ", style_themed(StyleRole::Border, color, theme, "│"))
        };
        let pad_row = card_wrap_row(&" ".repeat(inner_w), color, theme);
        out.push(pad_row.clone());
        for i in 0..rows_n {
            let left = if let Some(line) = logo.lines.get(i) {
                format!(" {line}")
            } else {
                " ".repeat(1 + logo.width_cols)
            };
            let right_slot = info_lines.get(i);
            let right_styled = right_slot.map(|r| r.styled.as_str()).unwrap_or("");
            let right_vis = right_slot.map(|r| r.vis_w).unwrap_or(0);
            let right_pad = " ".repeat(right_w.saturating_sub(right_vis));
            let row_inner = format!("{left}{sep_col}{right_styled}{right_pad}");
            out.push(card_wrap_row(&row_inner, color, theme));
        }
        out.push(pad_row);
        out.push(card_bottom("", w, color, theme));
    } else {
        // Компактный фоллбэк (узкий терминал `< 54` колонок или `--no-color`) — 6 строк в скруглённой рамке
        out.push(welcome_top);
        let badge = logo.lines.first().map(String::as_str).unwrap_or("[▸▸▸]");
        let head_row = if color == ColorMode::Plain {
            let txt = truncate_cols(
                &format!(
                    " {badge} KAIC{}",
                    tr(" · Native agent harness", " · Нативная агентная среда")
                ),
                inner_w,
            );
            let tw = display_width(&txt);
            card_row_padded(&txt, tw, inner_w, color, theme)
        } else {
            let mut l = StyledLine::new();
            l.push_plain(&format!(" {badge} "));
            let badge_w = 1 + logo.width_cols + 1;
            l.vis_w = badge_w;
            l.push(&render_wordmark_inline(color, theme), 4);
            let sub = truncate_cols(
                tr(" · Native agent harness", " · Нативная агентная среда"),
                inner_w.saturating_sub(l.vis_w),
            );
            l.push_styled(StyleRole::Muted, color, theme, &sub);
            card_row_padded(&l.styled, l.vis_w, inner_w, color, theme)
        };
        out.push(head_row);

        let mod_txt = truncate_cols(&format!(" {loc_dot} {loc_desc}"), inner_w);
        let mod_w = display_width(&mod_txt);
        out.push(card_row_padded(
            &style_themed(loc_role, color, theme, &mod_txt),
            mod_w,
            inner_w,
            color,
            theme,
        ));

        let ws_str = shorten_workspace_path(&state.workspace, inner_w.saturating_sub(11));
        let ws_txt = truncate_cols(
            &format!(" {}{ws_str}", tr("Workspace: ", "Каталог: ")),
            inner_w,
        );
        let ws_w = display_width(&ws_txt);
        out.push(card_row_padded(
            &style_themed(StyleRole::Muted, color, theme, &ws_txt),
            ws_w,
            inner_w,
            color,
            theme,
        ));

        let perm_txt = truncate_cols(
            &format!(
                " Доступ: {} · {}",
                short_policy_tag_ru(state.policy),
                short_exec_tag_ru(state.exec_policy)
            ),
            inner_w,
        );
        let perm_w = display_width(&perm_txt);
        out.push(card_row_padded(
            &style_themed(StyleRole::Muted, color, theme, &perm_txt),
            perm_w,
            inner_w,
            color,
            theme,
        ));

        out.push(card_bottom("", w, color, theme));
    }

    out
}

/// Рендерит срез элементов диалога (`TranscriptItem`) в список физических строк для inline-потока.
pub fn render_transcript_items(
    theme: TuiTheme,
    density: DensityMode,
    items: &[TranscriptItem],
    cols: u16,
    color: ColorMode,
) -> Vec<String> {
    let w = safe_line_width(cols);
    let mut out = Vec::new();
    for item in items {
        format_transcript_item(theme, density, item, w, color, &mut out);
    }
    out
}

/// Рендерит активный ход сессии (`state.transcript[state.turn_start_idx..]`).
pub fn render_active_turn(state: &TuiState, cols: u16, color: ColorMode) -> Vec<String> {
    let start = state.turn_start_idx.min(state.transcript.len());
    render_transcript_items(
        state.theme,
        state.density,
        &state.transcript[start..],
        cols,
        color,
    )
}

/// Keep the header, selected row and footer when a menu exceeds the viewport.
fn fit_menu(
    lines: Vec<String>,
    rows: usize,
    header: usize,
    selected: Option<usize>,
) -> Vec<String> {
    if lines.len() <= rows {
        return lines;
    }
    let footer = lines.len() - 1;
    let header_keep = header.min(rows.saturating_sub(2));
    let available = rows.saturating_sub(header_keep + 1).max(1);
    let focus = selected.unwrap_or(header).min(footer.saturating_sub(1));
    let start = focus.saturating_sub(available / 2).clamp(
        header.min(footer),
        footer.saturating_sub(available).max(header),
    );
    lines
        .into_iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            (idx < header_keep || (start..start + available).contains(&idx) || idx == footer)
                .then_some(row)
        })
        .collect()
}

/// Рендерит нижнюю интерактивную панель непосредственно под контентом диалога:
/// плавный спиннер активности, карточку подтверждения инструмента, многострочный композер и интерактивные карточки меню.
pub fn render_live_chrome(state: &TuiState, cols: u16, rows: u16, color: ColorMode) -> Vec<String> {
    let width = safe_line_width(cols);
    live_chrome_rows(state, cols, rows, color)
        .into_iter()
        .map(|line| {
            let plain = sanitize_terminal_text(&line);
            if display_width(&plain) > width {
                truncate_cols(&plain, width)
            } else {
                line
            }
        })
        .collect()
}

fn live_chrome_rows(state: &TuiState, cols: u16, rows: u16, color: ColorMode) -> Vec<String> {
    let max_rows = (rows as usize).saturating_sub(1).max(5);
    let w = safe_line_width(cols);
    let theme = state.theme;
    let mut lines = Vec::new();

    // Плавная анимация активности при работе агента
    let has_menu = !matches!(state.active_menu, ActiveMenu::None);
    if state.busy
        && (max_rows >= 14 || max_rows >= 7 && !has_menu && state.pending_approval.is_none())
    {
        let frames = if color == ColorMode::Plain {
            SPINNER_ASCII
        } else {
            SPINNER_UNICODE
        };
        let spinner = frames[state.anim_tick % frames.len()];
        let raw_status = if state.status_line.trim().is_empty() {
            tr("Working…", "Выполняется…")
        } else {
            state.status_line.trim()
        };
        let clean_status = sanitize_terminal_text(raw_status).replace('\n', " ");
        let elapsed_str = format_elapsed_duration(state.elapsed_run_secs() as u64);
        let eff_tag = state
            .active_native_effort()
            .map(|e| format!(" · {e}"))
            .unwrap_or_default();
        let mode_tag = if state.execution_mode.is_persistent() {
            " · PERSISTENT"
        } else {
            ""
        };
        let has_eff_ctl = state.active_effort_caps().is_configurable();
        let hints = if w >= 108 && has_eff_ctl {
            "Ctrl+E effort · Ctrl+X пауза · Esc стоп"
        } else if w >= 86 {
            "Ctrl+X пауза · Esc стоп"
        } else {
            tr("Esc cancel", "Esc остановить")
        };
        let meta = if w >= 48 {
            format!("{mode_tag}{eff_tag} · {elapsed_str} · {hints}")
        } else {
            format!(" · {elapsed_str}")
        };
        let status_budget = w.saturating_sub(display_width(&meta) + 3);
        let clipped_status = truncate_cols(&clean_status, status_budget);
        if color == ColorMode::Plain {
            lines.push(truncate_cols(
                &format!(" {spinner} {clipped_status}{meta}"),
                w,
            ));
        } else {
            lines.push(format!(
                " {} {}{}",
                style_themed(StyleRole::Brand, color, theme, spinner),
                style_themed(StyleRole::BrandText, color, theme, &clipped_status),
                style_themed(StyleRole::Muted, color, theme, &meta),
            ));
        }
    }

    // Модальная карточка одноразового подтверждения инструмента (HITL)
    if let Some(req) = &state.pending_approval {
        let digest_short: String = req.action_digest.chars().take(12).collect();
        lines.push(card_top(
            &format!(
                "▲ {} · {}",
                tr("Approval", "Подтверждение"),
                sanitize_terminal_text(&req.tool)
            ),
            &format!("sha256:{digest_short}"),
            w,
            color,
            theme,
        ));
        let inner_w = w.saturating_sub(2);
        let iso_row = pad_right_cols(
            &format!(
                "  {}: {}",
                tr("Isolation", "Изоляция"),
                req.isolation.label_ru()
            ),
            inner_w,
        );
        lines.push(card_wrap_row(
            &style_themed(StyleRole::Warn, color, theme, &iso_row),
            color,
            theme,
        ));
        for wl in wrap_text(
            &sanitize_terminal_text(&req.summary),
            inner_w.saturating_sub(4),
        )
        .into_iter()
        .take(max_rows.saturating_sub(lines.len() + 2).min(3))
        {
            let row = pad_right_cols(&format!("  {wl}"), inner_w);
            lines.push(card_wrap_row(
                &style_themed(StyleRole::Ink, color, theme, &row),
                color,
                theme,
            ));
        }
        if color == ColorMode::Plain || w < 54 {
            let hint = if inner_w >= 48 {
                tr(
                    "  [y] Allow   [n] Deny   [Esc] Cancel",
                    "  [y] Разрешить   [n] Отклонить   [Esc] Остановить",
                )
            } else if inner_w >= 30 {
                tr(" [y] Yes [n] No [Esc] Stop", " [y] Да [n] Нет [Esc] Стоп")
            } else {
                " y / n / Esc"
            };
            let act = pad_right_cols(hint, inner_w);
            lines.push(card_wrap_row(&act, color, theme));
        } else {
            let btn_ok = style_themed(
                StyleRole::BrandBadge,
                color,
                theme,
                tr(" y · Allow     ", " y · Разрешить "),
            );
            let btn_no = style_themed(
                StyleRole::Keycap,
                color,
                theme,
                tr(" n · Deny      ", " n · Отклонить "),
            );
            let btn_esc = style_themed(
                StyleRole::Keycap,
                color,
                theme,
                tr(" Esc · Cancel ", " Esc · Отмена "),
            );
            let used = 2 + 15 + 2 + 15 + 2 + 14;
            let tail_pad = " ".repeat(inner_w.saturating_sub(used));
            lines.push(card_wrap_row(
                &format!("  {btn_ok}  {btn_no}  {btn_esc}{tail_pad}"),
                color,
                theme,
            ));
        }
        lines.push(card_bottom(
            tr(
                "Press y or n to decide",
                "Пустой Enter не подтверждает действие",
            ),
            w,
            color,
            theme,
        ));
        return lines;
    }

    let menu_start = lines.len();
    let menu = match &state.active_menu {
        ActiveMenu::ModelPicker {
            category,
            filter,
            cursor,
            items,
            ollama_live_count,
        } => Some((
            4,
            render_model_picker_menu(
                *category,
                filter,
                *cursor,
                items,
                *ollama_live_count,
                state,
                w,
                color,
                &mut lines,
            ),
        )),
        ActiveMenu::ProviderPicker {
            filter,
            cursor,
            items,
        } => Some((
            2,
            render_provider_picker_menu(items, filter, *cursor, w, color, theme, &mut lines),
        )),
        ActiveMenu::ThemePicker {
            cursor,
            original_theme,
        } => Some((
            1,
            render_theme_picker_menu(*cursor, *original_theme, state, w, color, &mut lines),
        )),
        ActiveMenu::ConfigMenu { cursor } => {
            Some((1, render_config_menu(*cursor, state, w, color, &mut lines)))
        }
        ActiveMenu::SessionPicker {
            filter,
            cursor,
            rename_buf,
            confirm_delete,
        } => Some((
            3,
            render_session_picker_menu(
                filter,
                *cursor,
                rename_buf.as_deref(),
                *confirm_delete,
                state,
                w,
                color,
                &mut lines,
            ),
        )),
        ActiveMenu::SkillPicker {
            category,
            filter,
            cursor,
            items,
        } => Some((
            4,
            render_skill_picker_menu(
                *category, filter, *cursor, items, state, w, color, &mut lines,
            ),
        )),
        ActiveMenu::None => None,
    };
    if let Some((header, selected)) = menu {
        return fit_menu(lines, max_rows, menu_start + header, selected);
    }

    // Живая доска Swarm 3.0 над композером во время работы роя
    if state.busy
        && max_rows >= 14
        && let Some(snap) = &state.last_swarm_snapshot
        && !snap.workers.is_empty()
    {
        render_swarm_live_board(
            snap,
            state,
            w,
            max_rows.saturating_sub(lines.len() + 6),
            color,
            &mut lines,
        );
    }

    // Округлённая HUD-консоль ввода с индикатором модели, контекста и политики
    lines.push(render_hud_composer_top(state, w, color));

    let box_inner_w = w.saturating_sub(2);
    let text_w = box_inner_w.saturating_sub(3).max(10);
    if state.input.is_empty() {
        let placeholder = truncate_cols(
            tr(
                "Enter a task or question · / commands",
                "Введите задачу или вопрос · / команды",
            ),
            text_w.saturating_sub(1),
        );
        let ph_w = display_width(&placeholder);
        if color == ColorMode::Plain {
            let content = format!(" ❯ ▏{placeholder}");
            lines.push(card_row_padded(
                &content,
                4 + ph_w,
                box_inner_w,
                color,
                theme,
            ));
        } else {
            let mut l = StyledLine::new();
            l.push_styled(StyleRole::Brand, color, theme, " ❯ ");
            l.push_styled(StyleRole::Brand, color, theme, "▏");
            l.push_styled(StyleRole::Muted, color, theme, &placeholder);
            lines.push(card_row_padded(
                &l.styled,
                l.vis_w,
                box_inner_w,
                color,
                theme,
            ));
        }
    } else {
        let mut visible = state.input.clone();
        let mut cursor = state.cursor;
        let mut markers = Vec::new();
        for (index, photo) in state.pending_photos.iter().enumerate().rev() {
            let label = photo_marker(index).trim_end().replace(' ', "\u{a0}");
            let label_end = photo.range.end - 1;
            visible.replace_range(photo.range.start..label_end, &label);
            if label_end <= state.cursor {
                cursor += label.len() - (label_end - photo.range.start);
            }
            markers.push(label);
        }
        let with_cursor = insert_visual_cursor(&visible, cursor);
        let mut wrapped_composer: Vec<(bool, String)> = Vec::new();
        for (line_idx, logical) in with_cursor.split('\n').enumerate() {
            let sub = wrap_text(logical, text_w);
            for (sub_idx, part) in sub.into_iter().enumerate() {
                wrapped_composer.push((line_idx == 0 && sub_idx == 0, part));
            }
        }
        let max_comp = max_rows.saturating_sub(lines.len() + 1).clamp(1, 6);
        let cursor_row = wrapped_composer
            .iter()
            .position(|(_, row)| row.contains('▏'))
            .unwrap_or(0);
        let start = cursor_row
            .saturating_sub(max_comp - 1)
            .min(wrapped_composer.len().saturating_sub(max_comp));
        for (is_first, part) in wrapped_composer.into_iter().skip(start).take(max_comp) {
            let pfx = if is_first { " ❯ " } else { " · " };
            let pfx_role = if is_first {
                StyleRole::Brand
            } else {
                StyleRole::BrandText
            };
            let clipped = truncate_cols(&part, text_w);
            let cw = 3 + display_width(&clipped);
            if color == ColorMode::Plain {
                lines.push(card_row_padded(
                    &format!("{pfx}{}", clipped.replace('\u{a0}', " ")),
                    cw,
                    box_inner_w,
                    color,
                    theme,
                ));
            } else {
                let mut l = StyledLine::new();
                l.push_styled(pfx_role, color, theme, pfx);
                let mut tail = clipped.as_str();
                while let Some((pos, marker)) = markers
                    .iter()
                    .filter_map(|marker| tail.find(marker).map(|pos| (pos, marker)))
                    .min_by_key(|(pos, _)| *pos)
                {
                    l.push_styled(StyleRole::Ink, color, theme, &tail[..pos]);
                    l.push_styled(
                        StyleRole::BrandText,
                        color,
                        theme,
                        &marker.replace('\u{a0}', " "),
                    );
                    tail = &tail[pos + marker.len()..];
                }
                l.push_styled(StyleRole::Ink, color, theme, &tail.replace('\u{a0}', " "));
                lines.push(card_row_padded(
                    &l.styled,
                    l.vis_w,
                    box_inner_w,
                    color,
                    theme,
                ));
            }
        }
    }

    if state.is_slash_menu_open() {
        let header = lines.len() + 1;
        let selected = render_slash_menu(state, w, color, &mut lines);
        return fit_menu(lines, max_rows, header, selected);
    } else {
        let hint = render_subtle_hint_text(state);
        lines.push(card_bottom(&hint, w, color, theme));
    }

    lines
}

fn render_hud_composer_top(state: &TuiState, w: usize, color: ColorMode) -> String {
    let theme = state.theme;
    let inner = w.saturating_sub(2);
    let local_mode = is_local_locality(state);
    let dot = if local_mode { "●" } else { "◆" };
    let dot_role = if local_mode {
        StyleRole::ModelLocal
    } else {
        StyleRole::ModelCloud
    };
    let active_display = state.active_model_display();
    let active_model = active_display.as_str();

    if w < 44 {
        let meta = match state
            .context_metrics
            .filter(|metrics| metrics.used_tokens > 0)
        {
            Some(metrics) => format!("{}% · {active_model}", metrics.utilization_pct),
            None => active_model.to_string(),
        };
        return card_top(tr("Prompt", "Запрос"), &meta, w, color, theme);
    }

    let ctx_part = state
        .context_metrics
        .filter(|m| m.used_tokens > 0)
        .map(|m| {
            format!(
                "{} {}: {}%",
                context_progress_bar(m.utilization_pct),
                tr("Context", "Контекст"),
                m.utilization_pct
            )
        });

    let left_plain = if color == ColorMode::Plain {
        tr(" Prompt ", " Запрос ").to_string()
    } else {
        tr(" ▎ Prompt ", " ▎ Запрос ").to_string()
    };
    let lw = display_width(&left_plain);

    // Собираем правые телеметрические пилюли (с приоритетом сохранения `Контекст: N%` и модели)
    let mut right = StyledLine::new();
    let max_right = inner.saturating_sub(lw + 4);
    let model_budget = max_right
        .saturating_sub(ctx_part.as_deref().map_or(0, |c| display_width(c) + 4))
        .max(10);
    let model_short = truncate_cols(active_model, model_budget.min(28));

    right.push_plain(" ");
    let indicator_role = if local_mode {
        StyleRole::Brand
    } else {
        StyleRole::Muted
    };
    right.push_styled(indicator_role, color, theme, &format!("{dot} "));
    right.push_styled(dot_role, color, theme, &model_short);
    if let Some(eff) = state.active_native_effort()
        && right.vis_w + 3 + display_width(&eff) + 1 <= max_right
    {
        right.push_styled(StyleRole::Muted, color, theme, " · ");
        right.push_styled(StyleRole::BrandText, color, theme, &eff);
    }
    if state.execution_mode.is_persistent() && right.vis_w + 14 <= max_right {
        right.push_styled(StyleRole::Muted, color, theme, " · ");
        right.push_styled(StyleRole::BrandText, color, theme, "PERSISTENT");
    }
    if state.provider == ProviderKind::LocalLlama {
        let dev_badge = state
            .active_compute_badge
            .as_deref()
            .or_else(|| (state.device == crate::llama::ComputeDevice::Cpu).then_some("CPU"))
            .unwrap_or("");
        if !dev_badge.is_empty() && right.vis_w + 3 + display_width(dev_badge) + 1 <= max_right {
            right.push_styled(StyleRole::Muted, color, theme, " · ");
            let dev_role = if dev_badge == "CPU" {
                StyleRole::BrandText
            } else {
                StyleRole::Muted
            };
            right.push_styled(dev_role, color, theme, dev_badge);
        }
    }
    if let Some(ref c) = ctx_part
        && right.vis_w + 3 + display_width(c) + 1 <= max_right
    {
        right.push_styled(StyleRole::Muted, color, theme, " · ");
        let pct_role = if state
            .context_metrics
            .is_some_and(|m| m.utilization_pct >= 80)
        {
            StyleRole::Warn
        } else {
            StyleRole::BrandText
        };
        right.push_styled(pct_role, color, theme, c);
    }
    let pol_tag = short_policy_tag_ru(state.policy);
    if w >= 88 && right.vis_w + 3 + display_width(pol_tag) + 1 <= max_right {
        right.push_styled(StyleRole::Muted, color, theme, &format!(" · {pol_tag}"));
    }
    if state.dynamic_interaction_enabled && w >= 88 {
        let dtag = if state.limits.dynamic_dry_run {
            " · dyn·dry"
        } else if state.limits.dynamic_guard == crate::agent::DynamicGuardMode::Strict {
            " · dyn·guard"
        } else {
            " · dyn"
        };
        if right.vis_w + display_width(dtag) + 1 <= max_right {
            right.push_styled(StyleRole::BrandText, color, theme, dtag);
        }
    }
    if w >= 92 && state.prefs.quota_saver_mode != QuotaSaverMode::Off {
        let qtag = format!("⚡{}", state.prefs.quota_saver_mode.badge());
        if right.vis_w + 3 + display_width(&qtag) + 1 <= max_right {
            right.push_styled(StyleRole::Muted, color, theme, " · ");
            right.push_styled(StyleRole::BrandText, color, theme, &qtag);
        }
    }
    let saved_tok = state.quota_ledger.session_total_saved_tokens();
    if w >= 98 && saved_tok > 0 {
        let saved_pill = if saved_tok >= 1000 {
            format!("-{}к", saved_tok / 1000)
        } else {
            format!("-{saved_tok}")
        };
        if right.vis_w + 3 + display_width(&saved_pill) + 1 <= max_right {
            right.push_styled(StyleRole::Muted, color, theme, " · ");
            right.push_styled(StyleRole::Ok, color, theme, &saved_pill);
        }
    }
    if w >= 96 && (!state.active_skills.is_empty() || state.prefs.auto_skills_enabled) {
        let sk_pill = if !state.active_skills.is_empty() {
            format!("✦{}", state.active_skills.len())
        } else {
            "✦auto".into()
        };
        if right.vis_w + 3 + display_width(&sk_pill) + 1 <= max_right {
            right.push_styled(StyleRole::Muted, color, theme, " · ");
            right.push_styled(StyleRole::Muted, color, theme, &sk_pill);
        }
    }
    if w >= 92
        && let Some(sw) = state.pending_swarm
    {
        let sw_pill = format!("◈swarm×{sw}");
        if right.vis_w + 3 + display_width(&sw_pill) + 1 <= max_right {
            right.push_styled(StyleRole::Muted, color, theme, " · ");
            right.push_styled(StyleRole::BrandText, color, theme, &sw_pill);
        }
    }
    if w >= 104 && state.last_verification == Some(VerificationStatus::VerifiedSuccess) {
        let vp = "✓ver";
        if right.vis_w + 3 + display_width(vp) + 1 <= max_right {
            right.push_styled(StyleRole::Muted, color, theme, " · ");
            right.push_styled(StyleRole::Ok, color, theme, vp);
        }
    }
    if w >= 72 && right.vis_w + 3 + display_width(theme.id()) + 1 <= max_right {
        right.push_styled(
            StyleRole::Muted,
            color,
            theme,
            &format!(" · {}", theme.id()),
        );
    }
    right.push_plain(" ");

    let fill = inner.saturating_sub(lw + right.vis_w + 2);
    let mid_dash = "─".repeat(fill);
    if color == ColorMode::Plain {
        return truncate_cols(&format!("╭─{left_plain}{mid_dash}{}─╮", right.styled), w);
    }
    let b = |s: &str| style_themed(StyleRole::Border, color, theme, s);
    format!(
        "{} {} {}{}{}{}",
        b("╭─"),
        style_themed(StyleRole::Brand, color, theme, "▎"),
        style_themed(StyleRole::Ink, color, theme, tr("Prompt ", "Запрос ")),
        b(&mid_dash),
        right.styled,
        b("─╮"),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_model_picker_menu(
    category: ModelCategory,
    filter: &str,
    cursor: usize,
    items: &[super::ModelOption],
    ollama_live_count: usize,
    state: &TuiState,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    let theme = state.theme;
    let t = theme_tokens(theme);
    let inner_w = w.saturating_sub(2);

    let indices = filtered_model_indices(items, category, filter, &state.prefs.favorites);
    let custom_candidate = filter.trim();
    let has_exact_match = !custom_candidate.is_empty()
        && indices.iter().any(|&idx| {
            items[idx].model.eq_ignore_ascii_case(custom_candidate)
                || items[idx].title.eq_ignore_ascii_case(custom_candidate)
        });
    let total_rows = indices.len() + usize::from(!custom_candidate.is_empty() && !has_exact_match);

    let right_meta = if ollama_live_count > 0 {
        format!(
            "Ollama live: {ollama_live_count} · {} {}",
            indices.len(),
            tr("total", "всего")
        )
    } else {
        format!("{} {}", indices.len(), tr("models", "мод."))
    };
    out.push(card_top(
        tr("Models", "Выбор модели"),
        &right_meta,
        w,
        color,
        theme,
    ));

    // Строка вкладок категорий внутри карточки
    let mut tab_styled = String::from(" ");
    let mut tab_vis_w = 1usize;
    for cat in ModelCategory::ALL {
        let raw_lbl = cat.label_ru();
        let pill = if *cat == category {
            format!(" {raw_lbl} ")
        } else {
            format!(" {raw_lbl} ")
        };
        let pw = display_width(&pill);
        if tab_vis_w + pw + 1 > inner_w {
            break;
        }
        if *cat == category {
            if color == ColorMode::Plain {
                let s = format!("[{raw_lbl}]");
                tab_vis_w += display_width(&s) + 1;
                tab_styled.push_str(&s);
                tab_styled.push(' ');
            } else {
                tab_styled.push_str(&style_themed(StyleRole::BrandBadge, color, theme, &pill));
                tab_styled.push(' ');
                tab_vis_w += pw + 1;
            }
        } else if color == ColorMode::Plain {
            tab_styled.push_str(&pill);
            tab_styled.push(' ');
            tab_vis_w += pw + 1;
        } else {
            tab_styled.push_str(&style_themed(StyleRole::Muted, color, theme, &pill));
            tab_styled.push(' ');
            tab_vis_w += pw + 1;
        }
    }
    if tab_vis_w < inner_w {
        tab_styled.push_str(&" ".repeat(inner_w - tab_vis_w));
    }
    out.push(card_wrap_row(&tab_styled, color, theme));

    // Строка живого поиска внутри карточки
    let search_inner = if filter.is_empty() {
        let ph = truncate_cols(
            tr(
                "Search or enter a model ID…",
                "начните ввод для поиска или своей модели…",
            ),
            inner_w.saturating_sub(10),
        );
        let pad = " ".repeat(inner_w.saturating_sub(9 + display_width(&ph)));
        if color == ColorMode::Plain {
            format!("{}{ph}{pad}", tr("  Find:  ", "  Поиск: "))
        } else {
            format!(
                "{}{}{pad}",
                style_themed(StyleRole::Muted, color, theme, tr("  Find:  ", "  Поиск: ")),
                style_themed(StyleRole::Muted, color, theme, &ph),
            )
        }
    } else {
        let clean_f = truncate_cols(&sanitize_terminal_text(filter), inner_w.saturating_sub(11));
        let pad = " ".repeat(inner_w.saturating_sub(10 + display_width(&clean_f)));
        if color == ColorMode::Plain {
            format!("{}{clean_f}▏{pad}", tr("  Find:  ", "  Поиск: "))
        } else {
            format!(
                "{}{}{}{pad}",
                style_themed(StyleRole::Muted, color, theme, tr("  Find:  ", "  Поиск: ")),
                style_themed(StyleRole::Ink, color, theme, &clean_f),
                style_themed(StyleRole::Brand, color, theme, "▏"),
            )
        }
    };
    out.push(card_wrap_row(&search_inner, color, theme));
    out.push(card_sep(w, color, theme));

    if total_rows == 0 {
        let empty = pad_right_cols(
            tr(
                "No models here. Switch tabs with ←/→ or enter a model ID.",
                "  В этой вкладке пусто — переключите вкладку ←/→ или введите имя модели",
            ),
            inner_w,
        );
        out.push(card_wrap_row(
            &style_themed(StyleRole::Muted, color, theme, &empty),
            color,
            theme,
        ));
        out.push(card_bottom(
            tr("←→ tabs · Esc close", "←→ вкладки · Esc закрыть"),
            w,
            color,
            theme,
        ));
        return None;
    }

    let max_vis = 8usize;
    let sel = cursor.min(total_rows.saturating_sub(1));
    let win_start = sel
        .saturating_sub(max_vis / 2)
        .min(total_rows.saturating_sub(max_vis));
    let win_end = (win_start + max_vis).min(total_rows);

    let badge_col_w = if inner_w >= 86 {
        18
    } else if inner_w >= 52 {
        15
    } else {
        0
    };
    let model_col_w = inner_w
        .saturating_sub(11 + badge_col_w)
        .min(if inner_w >= 86 { 26 } else { 20 });
    let mut last_group: Option<u8> = None;

    for pos in win_start..win_end {
        let is_selected = pos == sel;
        let bg: Option<Rgb> = is_selected.then_some(t.selection);

        if pos < indices.len() {
            let opt = &items[indices[pos]];
            let is_current = opt.provider == state.provider && opt.model == state.model;
            let is_fav = state.is_favorite(opt.provider, &opt.model);

            if category == ModelCategory::All {
                let group: u8 = if is_fav {
                    0
                } else if opt.locality_local {
                    1
                } else {
                    2
                };
                if last_group != Some(group) {
                    last_group = Some(group);
                    let hdr = match group {
                        0 => tr("  ── ★ Favorites ──", "  ── ★ Избранное ──"),
                        1 => tr("  ── Local ──", "  ── Локальные (на этом ПК) ──"),
                        _ => tr(
                            "  ── Subscriptions and APIs ──",
                            "  ── Другие · Подписки и API ──",
                        ),
                    };
                    let hdr_padded = pad_right_cols(hdr, inner_w);
                    let hdr_line = if color == ColorMode::Plain {
                        hdr_padded
                    } else {
                        style_themed(StyleRole::Muted, color, theme, &hdr_padded)
                    };
                    out.push(card_wrap_row(&hdr_line, color, theme));
                }
            }

            if is_selected {
                selected_row = Some(out.len());
            }
            let pointer = if is_selected { "▸" } else { " " };
            let fav_ch = if is_fav { "★" } else { " " };
            let loc_ch = if opt.locality_local { "●" } else { "◆" };

            let model_txt = pad_right_cols(&opt.title, model_col_w);
            let badge_txt = pad_right_cols(&opt.badge_ru, badge_col_w);

            let right_meta_w = inner_w.saturating_sub(7 + model_col_w + 2 + badge_col_w + 2);
            let active_prefix = if is_current { "✓ " } else { "" };
            let size_prefix = opt
                .size_label
                .as_deref()
                .map(|s| format!("{s} · "))
                .unwrap_or_default();
            let detail_plain = pad_right_cols(
                &format!("{active_prefix}{size_prefix}{}", opt.detail_ru),
                right_meta_w,
            );

            if color == ColorMode::Plain {
                let row = format!(
                    " {pointer} {fav_ch} {loc_ch} {model_txt}  {badge_txt}  {detail_plain}"
                );
                out.push(card_wrap_row(&pad_right_cols(&row, inner_w), color, theme));
            } else {
                let loc_rgb = if opt.locality_local {
                    if theme.is_light() {
                        t.brand_text
                    } else {
                        t.ceramic_200
                    }
                } else {
                    t.ink_muted
                };
                let p_seg = style_rgb(
                    t.brand,
                    bg,
                    true,
                    color,
                    "\x1b[1;33m",
                    &format!(" {pointer} "),
                );
                let fav_seg = style_rgb(
                    t.signal_warn,
                    bg,
                    true,
                    color,
                    "\x1b[33m",
                    &format!("{fav_ch} "),
                );
                let loc_seg =
                    style_rgb(loc_rgb, bg, false, color, "\x1b[33m", &format!("{loc_ch} "));
                let mod_seg = style_rgb(t.ink, bg, is_selected, color, "\x1b[1m", &model_txt);
                let gap1 = style_rgb(t.ink_muted, bg, false, color, "", "  ");
                let bdg_seg = style_rgb(t.ink_muted, bg, false, color, "\x1b[2m", &badge_txt);
                let gap2 = style_rgb(t.ink_muted, bg, false, color, "", "  ");
                let det_rgb = if is_current { t.signal_ok } else { t.ink_muted };
                let det_seg = style_rgb(det_rgb, bg, is_current, color, "\x1b[32m", &detail_plain);
                out.push(card_wrap_row(
                    &format!("{p_seg}{fav_seg}{loc_seg}{mod_seg}{gap1}{bdg_seg}{gap2}{det_seg}"),
                    color,
                    theme,
                ));
            }
        } else {
            if is_selected {
                selected_row = Some(out.len());
            }
            let pointer = if is_selected { "▸" } else { " " };
            let custom_plain = pad_right_cols(
                &format!(
                    " {pointer} ＋ Использовать «{}» для {}",
                    sanitize_terminal_text(custom_candidate),
                    state.provider.label_ru()
                ),
                inner_w,
            );
            let styled = style_rgb(t.brand_text, bg, true, color, "\x1b[1;33m", &custom_plain);
            out.push(card_wrap_row(&styled, color, theme));
        }
    }

    out.push(card_bottom(
        tr(
            "↑↓ select · ←→ tabs · Ctrl+F ★ · Enter apply · Esc close",
            "↑↓ выбор · ←→ вкладки · Ctrl+F ★ · Enter применить · Esc закрыть",
        ),
        w,
        color,
        theme,
    ));
    selected_row
}

fn render_provider_picker_menu(
    items: &[ProviderOption],
    filter: &str,
    cursor: usize,
    w: usize,
    color: ColorMode,
    theme: TuiTheme,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    const MAX_VISIBLE: usize = 6;
    let matches = filtered_providers(items, filter);
    let inner_w = w.saturating_sub(2);
    let meta = if matches.is_empty() {
        String::new()
    } else {
        format!("{} / {}", cursor + 1, matches.len())
    };
    out.push(card_top(
        tr("Providers", "Провайдеры"),
        &meta,
        w,
        color,
        theme,
    ));

    let search = if filter.is_empty() {
        tr(" Search by name or ID…", " Поиск по названию или ID…").to_string()
    } else {
        format!(
            "{}{}▏",
            tr(" Find:  ", " Поиск: "),
            sanitize_terminal_text(filter)
        )
    };
    let search = pad_right_cols(&search, inner_w);
    out.push(card_wrap_row(
        &style_themed(StyleRole::Muted, color, theme, &search),
        color,
        theme,
    ));

    if matches.is_empty() {
        let row = pad_right_cols(tr(" No matches", " Совпадений нет"), inner_w);
        out.push(card_wrap_row(&row, color, theme));
    } else {
        let start = cursor
            .saturating_sub(MAX_VISIBLE / 2)
            .min(matches.len().saturating_sub(MAX_VISIBLE));
        for (idx, item) in matches.iter().enumerate().skip(start).take(MAX_VISIBLE) {
            let selected = idx == cursor;
            if selected {
                selected_row = Some(out.len());
            }
            let marker = if selected { "▸" } else { " " };
            let active = if item.active { "●" } else { " " };
            let row = format!(" {marker} {active} {} · {}", item.label, item.status);
            let row = pad_right_cols(&row, inner_w);
            let role = if selected {
                StyleRole::PopupSelected
            } else {
                StyleRole::Ink
            };
            out.push(card_wrap_row(
                &style_themed(role, color, theme, &row),
                color,
                theme,
            ));
        }
    }
    out.push(card_bottom(
        tr(
            "↑↓ select · Enter apply · Esc close",
            "↑↓ выбрать · Enter применить · Esc закрыть",
        ),
        w,
        color,
        theme,
    ));
    selected_row
}

fn render_theme_picker_menu(
    cursor: usize,
    original_theme: TuiTheme,
    state: &TuiState,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    let preview_theme = state.theme;
    let t = theme_tokens(preview_theme);
    let inner_w = w.saturating_sub(2);

    out.push(card_top(
        tr("Themes", "Выбор темы"),
        &format!("{}: {}", tr("preview", "предпросмотр"), preview_theme.id()),
        w,
        color,
        preview_theme,
    ));

    let name_col_w = 15usize.min(inner_w.saturating_sub(10));
    for (idx, &candidate) in TuiTheme::ALL.iter().enumerate() {
        let is_selected = idx == cursor;
        if is_selected {
            selected_row = Some(out.len());
        }
        let bg: Option<Rgb> = is_selected.then_some(t.selection);
        let pointer = if is_selected { "▸" } else { " " };
        let swatch = theme_swatch_bar(candidate, color);
        let short_name = match candidate {
            TuiTheme::Carbon => "Carbon",
            TuiTheme::Bone => "Bone",
            TuiTheme::KilnEmber => "Kiln Ember",
            TuiTheme::Obsidian => "Obsidian",
            TuiTheme::Ceramic => "Ceramic",
            TuiTheme::HighContrast => "High Contrast",
        };
        let badge_tag = if candidate == original_theme && inner_w >= 35 {
            tr("✓ current", "✓ активна")
        } else {
            ""
        };
        if inner_w < 40 {
            let row = pad_right_cols(&format!(" {pointer} {short_name} {badge_tag}"), inner_w);
            let role = if is_selected {
                StyleRole::PopupSelected
            } else {
                StyleRole::Ink
            };
            out.push(card_wrap_row(
                &style_themed(role, color, preview_theme, &row),
                color,
                preview_theme,
            ));
            continue;
        }
        let tag_w = display_width(badge_tag);
        let desc_budget = inner_w.saturating_sub(3 + 4 + 2 + name_col_w + 2 + tag_w + 2);
        let name_txt = pad_right_cols(short_name, name_col_w);
        let desc_txt = pad_right_cols(candidate.description_ru(), desc_budget);

        if color == ColorMode::Plain {
            let row = format!(" {pointer} {swatch}  {name_txt}  {desc_txt} {badge_tag} ");
            out.push(card_wrap_row(
                &pad_right_cols(&row, inner_w),
                color,
                preview_theme,
            ));
        } else {
            let p_seg = style_rgb(
                t.brand,
                bg,
                true,
                color,
                "\x1b[1;33m",
                &format!(" {pointer} "),
            );
            let gap = style_rgb(t.ink, bg, false, color, "", "  ");
            let name_seg = style_rgb(
                if is_selected { t.brand_text } else { t.ink },
                bg,
                is_selected,
                color,
                "\x1b[1m",
                &name_txt,
            );
            let gap2 = style_rgb(t.ink_muted, bg, false, color, "", "  ");
            let desc_seg = style_rgb(
                if is_selected { t.ink } else { t.ink_muted },
                bg,
                false,
                color,
                "\x1b[2m",
                &desc_txt,
            );
            let tag_seg = style_rgb(
                t.signal_ok,
                bg,
                true,
                color,
                "\x1b[32m",
                &format!(" {badge_tag} "),
            );
            out.push(card_wrap_row(
                &format!("{p_seg}{swatch}{gap}{name_seg}{gap2}{desc_seg}{tag_seg}"),
                color,
                preview_theme,
            ));
        }
    }

    out.push(card_bottom(
        tr(
            "↑↓ preview · Enter apply · Esc cancel",
            "↑↓ предпросмотр на лету · Enter применить · Esc отменить",
        ),
        w,
        color,
        preview_theme,
    ));
    selected_row
}

fn render_config_menu(
    cursor: usize,
    state: &TuiState,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    let theme = state.theme;
    let t = theme_tokens(theme);
    let inner_w = w.saturating_sub(2);

    out.push(card_top(
        tr("Session settings", "Настройки сессии"),
        "",
        w,
        color,
        theme,
    ));

    let items = state.config_menu_items();
    let effort_caps = state.active_effort_caps();
    let rows: Vec<(&str, String, String)> = items
        .iter()
        .map(|item| match item {
            ConfigItemKind::ModelAndProvider => (
                tr("Model and provider", "Модель и провайдер"),
                format!("{} ({})", state.model, state.provider.short_label()),
                tr("Enter to open ▸", "Enter открыть ▸").into(),
            ),
            ConfigItemKind::ReasoningEffort => {
                let cur = state.active_native_effort().unwrap_or_default();
                let list = effort_caps.supported_levels.join(",");
                (
                    tr("Reasoning effort", "Уровень усилий"),
                    format!("{cur} [{list}]"),
                    "◀ change ▶".into(),
                )
            }
            ConfigItemKind::ExecutionMode => (
                tr("Execution mode", "Режим выполнения"),
                state.execution_mode.label_ru().to_string(),
                "◀ STD / PERSIST ▶".into(),
            ),
            ConfigItemKind::Theme => (
                tr("Theme", "Тема оформления"),
                state.theme.label_ru().to_string(),
                format!("◀ {} ▶", state.theme.id()),
            ),
            ConfigItemKind::Logo => (
                tr("Logo", "Стиль логотипа"),
                state.prefs.logo_mode.label_ru().to_string(),
                tr("◀ change ▶", "◀ сменить ▶").into(),
            ),
            ConfigItemKind::Density => (
                tr("Chat density", "Плотность диалога"),
                state.density.label_ru().to_string(),
                tr("◀ change ▶", "◀ сменить ▶").into(),
            ),
            ConfigItemKind::Device => (
                tr("Device (GPU/CPU)", "Устройство (GPU/CPU)"),
                state.device.label_ru().to_string(),
                format!("◀ {} ▶", state.device.id()),
            ),
            ConfigItemKind::FilePolicy => (
                tr("File access", "Доступ к файлам"),
                human_policy_ru(state.policy).to_string(),
                tr("◀ change ▶", "◀ сменить ▶").into(),
            ),
            ConfigItemKind::ExecPolicy => (
                tr("Execution", "Запуск кода"),
                human_exec_ru(state.exec_policy).to_string(),
                tr("◀ change ▶", "◀ сменить ▶").into(),
            ),
            ConfigItemKind::ContextWindow => (
                tr("Context window", "Окно контекста"),
                format!(
                    "{}K {}",
                    state.limits.max_context_tokens / 1024,
                    tr("tokens", "токенов")
                ),
                "◀ 8K..1024K ▶".into(),
            ),
            ConfigItemKind::StepLimit => (
                tr("Step limit", "Лимит шагов хода"),
                if state.execution_mode.is_persistent() || state.limits.max_steps == 0 {
                    tr("Unlimited steps", "Без лимита (∞ шагов)").into()
                } else {
                    format!("{} {}", state.limits.max_steps, tr("steps", "шагов"))
                },
                "◀ ∞ / 8..256 ▶".into(),
            ),
            ConfigItemKind::ExternalConsent => (
                tr("External requests", "Внешний канал"),
                if state.allow_external {
                    tr("Allowed (/consent on)", "Разрешён (/consent on)").into()
                } else {
                    tr("Local only", "Запрещён (локально)").into()
                },
                if state.allow_external {
                    tr("◀ On ▶", "◀ Вкл ▶").into()
                } else {
                    tr("◀ Off ▶", "◀ Выкл ▶").into()
                },
            ),
            ConfigItemKind::PureModelsOnly => (
                tr("Pure models only", "Только чистые модели"),
                if state.prefs.pure_models_only {
                    tr("On (CLI wrappers off)", "Вкл (без CLI-обёрток)").into()
                } else {
                    tr("Off (API + CLI subs)", "Выкл (API + подписки)").into()
                },
                if state.prefs.pure_models_only {
                    tr("◀ On ▶", "◀ Вкл ▶").into()
                } else {
                    tr("◀ Off ▶", "◀ Выкл ▶").into()
                },
            ),
            ConfigItemKind::DynamicMode => (
                tr("Dynamic mode", "Динамический режим"),
                if state.dynamic_interaction_enabled {
                    tr("On (Esc cancels turn)", "Включён (Esc — стоп)").into()
                } else {
                    tr("Off", "Выключен по умолчанию").into()
                },
                if state.dynamic_interaction_enabled {
                    tr("◀ On ▶", "◀ Вкл ▶").into()
                } else {
                    tr("◀ Off ▶", "◀ Выкл ▶").into()
                },
            ),
        })
        .collect();

    let label_w = inner_w.saturating_sub(10).min(21);
    let ctrl_w = if inner_w >= 76 { 16usize } else { 0usize };
    let val_w = inner_w.saturating_sub(3 + label_w + 2 + ctrl_w + 2);

    for (idx, (label, val, ctrl)) in rows.iter().enumerate() {
        let is_selected = idx == cursor;
        if is_selected {
            selected_row = Some(out.len());
        }
        let bg: Option<Rgb> = is_selected.then_some(t.selection);
        let pointer = if is_selected { "▸" } else { " " };
        let lbl_txt = pad_right_cols(label, label_w);
        let val_txt = pad_right_cols(val, val_w);
        let ctrl_txt = if ctrl_w > 0 {
            let cw = display_width(ctrl);
            if cw >= ctrl_w {
                truncate_cols(ctrl, ctrl_w)
            } else {
                format!("{}{ctrl}", " ".repeat(ctrl_w - cw))
            }
        } else {
            String::new()
        };

        if color == ColorMode::Plain {
            let row = if ctrl_w > 0 {
                format!(" {pointer} {lbl_txt}  {val_txt}  {ctrl_txt} ")
            } else {
                format!(" {pointer} {lbl_txt}  {val_txt} ")
            };
            out.push(card_wrap_row(&pad_right_cols(&row, inner_w), color, theme));
        } else {
            let p_seg = style_rgb(
                t.brand,
                bg,
                true,
                color,
                "\x1b[1;33m",
                &format!(" {pointer} "),
            );
            let lbl_seg = style_rgb(
                if is_selected { t.ink } else { t.ink_muted },
                bg,
                is_selected,
                color,
                "\x1b[1m",
                &lbl_txt,
            );
            let gap = style_rgb(t.ink, bg, false, color, "", "  ");
            let val_seg = style_rgb(t.ink, bg, is_selected, color, "", &val_txt);
            if ctrl_w > 0 {
                let gap2 = style_rgb(t.ink_muted, bg, false, color, "", " ");
                let ctrl_seg = style_rgb(
                    if is_selected {
                        t.brand_text
                    } else {
                        t.ink_muted
                    },
                    bg,
                    is_selected,
                    color,
                    "\x1b[33m",
                    &format!("{ctrl_txt} "),
                );
                out.push(card_wrap_row(
                    &format!("{p_seg}{lbl_seg}{gap}{val_seg}{gap2}{ctrl_seg}"),
                    color,
                    theme,
                ));
            } else {
                let tail = style_rgb(t.ink, bg, false, color, "", " ");
                out.push(card_wrap_row(
                    &format!("{p_seg}{lbl_seg}{gap}{val_seg}{tail}"),
                    color,
                    theme,
                ));
            }
        }
    }

    out.push(card_bottom(
        tr(
            "↑↓ option · ←→ change · Enter open · Esc save",
            "↑↓ параметр · ←→ изменить · Enter открыть · Esc сохранить",
        ),
        w,
        color,
        theme,
    ));
    selected_row
}

#[allow(clippy::too_many_arguments)]
fn render_session_picker_menu(
    filter: &str,
    cursor: usize,
    rename_buf: Option<&str>,
    confirm_delete: Option<uuid::Uuid>,
    state: &TuiState,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    let theme = state.theme;
    let t = theme_tokens(theme);
    let inner_w = w.saturating_sub(2);
    let indices = filtered_session_indices(&state.saved_state.chats, state.session_idx, filter);

    let meta = format!("{} {}", indices.len(), tr("sessions", "сес."));
    out.push(card_top(tr("Sessions", "Сессии"), &meta, w, color, theme));

    // Строка поиска или встроенного переименования
    if let Some(buf) = rename_buf {
        let prompt = format!("{}{buf}▏", tr(" New name: ", " Новое имя: "));
        let clipped = truncate_cols(&prompt, inner_w);
        if color == ColorMode::Plain {
            out.push(card_wrap_row(
                &pad_right_cols(&clipped, inner_w),
                color,
                theme,
            ));
        } else {
            let mut l = StyledLine::new();
            l.push_styled(
                StyleRole::BrandText,
                color,
                theme,
                tr(" New name: ", " Новое имя: "),
            );
            l.push_styled(
                StyleRole::Ink,
                color,
                theme,
                &truncate_cols(buf, inner_w.saturating_sub(15)),
            );
            l.push_styled(StyleRole::Brand, color, theme, "▏");
            out.push(card_row_padded(&l.styled, l.vis_w, inner_w, color, theme));
        }
    } else if filter.is_empty() {
        let ph = truncate_cols(
            tr(
                " Search by title, model or session ID…",
                " Поиск: введите название, модель или ID сессии…",
            ),
            inner_w,
        );
        if color == ColorMode::Plain {
            out.push(card_wrap_row(&pad_right_cols(&ph, inner_w), color, theme));
        } else {
            let mut l = StyledLine::new();
            l.push_styled(StyleRole::Muted, color, theme, &ph);
            out.push(card_row_padded(&l.styled, l.vis_w, inner_w, color, theme));
        }
    } else {
        let q = truncate_cols(filter, inner_w.saturating_sub(11));
        if color == ColorMode::Plain {
            let s = format!("{}{q}▏", tr(" Find:  ", " Поиск: "));
            out.push(card_wrap_row(&pad_right_cols(&s, inner_w), color, theme));
        } else {
            let mut l = StyledLine::new();
            l.push_styled(StyleRole::Muted, color, theme, tr(" Find:  ", " Поиск: "));
            l.push_styled(StyleRole::Ink, color, theme, &q);
            l.push_styled(StyleRole::Brand, color, theme, "▏");
            out.push(card_row_padded(&l.styled, l.vis_w, inner_w, color, theme));
        }
    }

    // Тонкий разделитель
    let sep = "─".repeat(inner_w.saturating_sub(2));
    if color == ColorMode::Plain {
        out.push(card_wrap_row(&format!(" {sep} "), color, theme));
    } else {
        let mut l = StyledLine::new();
        l.push_styled(StyleRole::Border, color, theme, &format!(" {sep} "));
        out.push(card_row_padded(&l.styled, l.vis_w, inner_w, color, theme));
    }

    if indices.is_empty() {
        let msg = truncate_cols(
            tr(
                " No matches · Ctrl+N new session",
                " Совпадений нет · Ctrl+N создать новую сессию",
            ),
            inner_w,
        );
        if color == ColorMode::Plain {
            out.push(card_wrap_row(&pad_right_cols(&msg, inner_w), color, theme));
        } else {
            let mut l = StyledLine::new();
            l.push_styled(StyleRole::Muted, color, theme, &msg);
            out.push(card_row_padded(&l.styled, l.vis_w, inner_w, color, theme));
        }
    } else {
        let max_vis = 9usize;
        let sel = cursor.min(indices.len() - 1);
        let win_start = sel
            .saturating_sub(max_vis / 2)
            .min(indices.len().saturating_sub(max_vis));
        let win_end = (win_start + max_vis).min(indices.len());

        let meta_w = if inner_w >= 86 {
            34usize
        } else if inner_w >= 64 {
            24usize
        } else if inner_w >= 42 {
            14usize
        } else {
            0
        };
        let title_w = inner_w.saturating_sub(8 + meta_w);

        for (pos, &chat_idx) in indices[win_start..win_end].iter().enumerate() {
            let abs_pos = win_start + pos;
            let is_selected = abs_pos == sel;
            if is_selected {
                selected_row = Some(out.len());
            }
            let is_active = chat_idx == state.session_idx;
            let chat = &state.saved_state.chats[chat_idx];
            let is_confirm_del = confirm_delete == Some(chat.id);

            let pointer = if is_selected { "▸" } else { " " };
            let dot = if is_active { "●" } else { "·" };
            let title = normalize_session_title(chat);
            let title_col = pad_right_cols(&title, title_w);

            let rel = format_relative_time_ru(chat.updated_at.or(chat.created_at));
            let model_short = truncate_cols(&session_model_label(chat), 16);
            let msgs = chat.messages.len();
            let raw_meta = if is_confirm_del {
                tr("Del again to delete", "Del ещё раз — удалить!").to_string()
            } else if inner_w >= 86 {
                let mut parts = Vec::new();
                if !rel.is_empty() {
                    parts.push(rel);
                }
                if !model_short.is_empty() {
                    parts.push(model_short);
                }
                parts.push(format!("{msgs} сообщ."));
                parts.join(" · ")
            } else if inner_w >= 64 {
                if rel.is_empty() {
                    format!("{msgs} сообщ. · #{}", short_uuid(chat.id))
                } else {
                    format!("{rel} · {msgs} сообщ.")
                }
            } else {
                format!("{msgs} сообщ.")
            };
            let meta_clipped = truncate_cols(&raw_meta, meta_w);
            let meta_pad_left = meta_w.saturating_sub(display_width(&meta_clipped));
            let meta_col = format!("{}{meta_clipped}", " ".repeat(meta_pad_left));

            if color == ColorMode::Plain {
                let row = format!(" {pointer} {dot} {title_col}  {meta_col} ");
                out.push(card_wrap_row(&pad_right_cols(&row, inner_w), color, theme));
            } else {
                let bg: Option<Rgb> = is_selected.then_some(t.selection);
                let p_seg = style_rgb(
                    t.brand,
                    bg,
                    true,
                    color,
                    "\x1b[1;33m",
                    &format!(" {pointer} "),
                );
                let dot_rgb = if is_confirm_del {
                    t.signal_error
                } else if is_active {
                    t.brand
                } else {
                    t.ink_muted
                };
                let d_seg = style_rgb(dot_rgb, bg, is_active, color, "", &format!("{dot} "));
                let title_rgb = if is_confirm_del {
                    t.signal_error
                } else if is_selected || is_active {
                    t.ink
                } else {
                    t.ink_muted
                };
                let t_seg = style_rgb(
                    title_rgb,
                    bg,
                    is_selected || is_active,
                    color,
                    "\x1b[1m",
                    &title_col,
                );
                let gap = style_rgb(t.ink_muted, bg, false, color, "", "  ");
                let meta_rgb = if is_confirm_del {
                    t.signal_error
                } else if is_selected {
                    t.brand_text
                } else {
                    t.ink_muted
                };
                let m_seg = style_rgb(
                    meta_rgb,
                    bg,
                    is_confirm_del,
                    color,
                    "",
                    &format!("{meta_col} "),
                );
                out.push(card_wrap_row(
                    &format!("{p_seg}{d_seg}{t_seg}{gap}{m_seg}"),
                    color,
                    theme,
                ));
            }
        }
    }

    let footer = if rename_buf.is_some() {
        tr(
            "Enter save title · Esc cancel",
            "Enter сохранить название · Esc отмена",
        )
    } else if confirm_delete.is_some() {
        tr(
            "Del / Ctrl+D confirm delete · ↑↓ / Esc cancel",
            "Del / Ctrl+D подтвердить удаление · ↑↓ / Esc отмена",
        )
    } else {
        tr(
            "↑↓ select · Enter open · Ctrl+N new · Ctrl+E rename · Ctrl+B fork · Del delete · Esc",
            "↑↓ выбор · Enter открыть · Ctrl+N новая · Ctrl+E имя · Ctrl+B ветка · Del удалить · Esc",
        )
    };
    out.push(card_bottom(footer, w, color, theme));
    selected_row
}

fn short_role_tag(role: &str) -> &'static str {
    let lower = role.to_ascii_lowercase();
    if lower.contains("research") {
        "RSCH"
    } else if lower.contains("arch") {
        "ARCH"
    } else if lower.contains("implement") || lower.contains("coder") {
        "IMPL"
    } else if lower.contains("review") {
        "REVW"
    } else if lower.contains("verif") || lower.contains("test") {
        "VERF"
    } else if lower.contains("debug") {
        "DBGR"
    } else if lower.contains("perf") {
        "PERF"
    } else if lower.contains("doc") {
        "DOCS"
    } else {
        "WORK"
    }
}

fn render_swarm_live_board(
    snap: &crate::agent::SwarmLiveSnapshot,
    state: &TuiState,
    w: usize,
    budget_rows: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) {
    if budget_rows < 4 || w < 40 {
        return;
    }
    let theme = state.theme;
    let inner_w = w.saturating_sub(2);
    let done_cnt = snap
        .workers
        .iter()
        .filter(|wk| wk.status == SwarmWorkerStatus::Done)
        .count();
    let right_meta = if snap.tokens_saved_est > 0 {
        format!(
            "волна {}/{} · {}/{} · -{} ток",
            snap.wave_current,
            snap.wave_total.max(1),
            done_cnt,
            snap.workers.len(),
            snap.tokens_saved_est
        )
    } else {
        format!(
            "волна {}/{} · {}/{} агентов",
            snap.wave_current,
            snap.wave_total.max(1),
            done_cnt,
            snap.workers.len()
        )
    };
    out.push(card_top("KAIC Swarm 3.0", &right_meta, w, color, theme));

    let frames = if color == ColorMode::Plain {
        SPINNER_ASCII
    } else {
        SPINNER_UNICODE
    };
    let spin = frames[state.anim_tick % frames.len()];

    let max_worker_rows = budget_rows.saturating_sub(2).min(5).max(1);
    for wk in snap.workers.iter().take(max_worker_rows) {
        let (glyph, status_role) = match wk.status {
            SwarmWorkerStatus::Queued => ("⋯", StyleRole::Muted),
            SwarmWorkerStatus::Running => (spin, StyleRole::Brand),
            SwarmWorkerStatus::Done => ("✓", StyleRole::Ok),
            SwarmWorkerStatus::Failed => ("✕", StyleRole::Err),
            SwarmWorkerStatus::Reassigned => ("↻", StyleRole::Warn),
        };
        let role_tag = short_role_tag(&wk.role);
        let locality = if wk.is_local { "local" } else { "cloud" };
        let time_s = if wk.elapsed_ms > 0 {
            format!("{:.1}s", wk.elapsed_ms as f32 / 1000.0)
        } else {
            wk.status.label_ru().to_string()
        };
        let eff_suffix = wk
            .reasoning_effort
            .as_deref()
            .map(|e| format!(" [{e}]"))
            .unwrap_or_default();
        let left_pfx = format!(
            " {glyph} [{role_tag}] {}{eff_suffix} ({locality}) ",
            wk.model_label
        );
        let left_clipped = truncate_cols(&sanitize_terminal_text(&left_pfx), inner_w / 2 + 8);
        let action_budget =
            inner_w.saturating_sub(display_width(&left_clipped) + display_width(&time_s) + 4);
        let act = truncate_cols(&sanitize_terminal_text(&wk.current_action), action_budget);
        let pad_len = inner_w.saturating_sub(
            display_width(&left_clipped) + display_width(&act) + display_width(&time_s) + 2,
        );
        let row_plain = format!("{left_clipped}{act}{} {time_s} ", " ".repeat(pad_len));
        if color == ColorMode::Plain {
            out.push(card_wrap_row(
                &pad_right_cols(&row_plain, inner_w),
                color,
                theme,
            ));
        } else {
            let g_st = style_themed(status_role, color, theme, &format!(" {glyph} "));
            let r_st = style_themed(StyleRole::Keycap, color, theme, &format!(" {role_tag} "));
            let rest_left = truncate_cols(
                &format!(" {} ({locality}) ", sanitize_terminal_text(&wk.model_label)),
                inner_w / 2,
            );
            let m_st = style_themed(
                if wk.is_local {
                    StyleRole::ModelLocal
                } else {
                    StyleRole::ModelCloud
                },
                color,
                theme,
                &rest_left,
            );
            let vis = 3 + display_width(role_tag) + 2 + display_width(&rest_left);
            let act_b = inner_w.saturating_sub(vis + display_width(&time_s) + 3);
            let act_c = truncate_cols(&sanitize_terminal_text(&wk.current_action), act_b);
            let pad = " ".repeat(
                inner_w.saturating_sub(vis + display_width(&act_c) + display_width(&time_s) + 2),
            );
            let a_st = style_themed(StyleRole::Muted, color, theme, &act_c);
            let t_st = style_themed(status_role, color, theme, &format!(" {time_s} "));
            out.push(card_wrap_row(
                &format!("{g_st}{r_st}{m_st}{a_st}{pad}{t_st}"),
                color,
                theme,
            ));
        }
    }

    let bottom_hint = if !snap.conflicts.is_empty() {
        format!("Конфликты файлов: {}", snap.conflicts.join(", "))
    } else if let Some(ver) = snap.verification {
        format!("Верификация роя: {}", ver.label_ru())
    } else {
        format!(
            "Цель: {}",
            truncate_cols(
                &sanitize_terminal_text(&snap.goal),
                inner_w.saturating_sub(10)
            )
        )
    };
    out.push(card_bottom(&bottom_hint, w, color, theme));
}

#[allow(clippy::too_many_arguments)]
fn render_skill_picker_menu(
    category: SkillCategory,
    filter: &str,
    cursor: usize,
    items: &[SkillEntry],
    state: &TuiState,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    let theme = state.theme;
    let t = theme_tokens(theme);
    let inner_w = w.saturating_sub(2);
    let indices = filtered_skill_indices(items, category, filter, &state.active_skills);

    let auto_lbl = if state.prefs.auto_skills_enabled {
        "auto: ВКЛ"
    } else {
        "auto: ВЫКЛ"
    };
    let right_meta = format!(
        "активно: {} · {auto_lbl} · {} шт.",
        state.active_skills.len(),
        indices.len()
    );
    out.push(card_top(
        "Каталог скиллов (Ctrl+K)",
        &right_meta,
        w,
        color,
        theme,
    ));

    // Вкладки категорий
    let mut tab_styled = String::from(" ");
    let mut tab_vis_w = 1usize;
    for cat in SkillCategory::ALL {
        let lbl = cat.label_ru();
        let pill = format!(" {lbl} ");
        let pw = display_width(&pill);
        if tab_vis_w + pw + 1 > inner_w {
            break;
        }
        if *cat == category {
            if color == ColorMode::Plain {
                let s = format!("[{lbl}]");
                tab_vis_w += display_width(&s) + 1;
                tab_styled.push_str(&s);
                tab_styled.push(' ');
            } else {
                tab_styled.push_str(&style_themed(StyleRole::BrandBadge, color, theme, &pill));
                tab_styled.push(' ');
                tab_vis_w += pw + 1;
            }
        } else if color == ColorMode::Plain {
            tab_styled.push_str(&pill);
            tab_styled.push(' ');
            tab_vis_w += pw + 1;
        } else {
            tab_styled.push_str(&style_themed(StyleRole::Muted, color, theme, &pill));
            tab_styled.push(' ');
            tab_vis_w += pw + 1;
        }
    }
    if tab_vis_w < inner_w {
        tab_styled.push_str(&" ".repeat(inner_w - tab_vis_w));
    }
    out.push(card_wrap_row(&tab_styled, color, theme));

    // Поисковая строка
    let search_inner = if filter.is_empty() {
        let ph = truncate_cols(
            "фильтр по имени, тегу или описанию…",
            inner_w.saturating_sub(10),
        );
        let pad = " ".repeat(inner_w.saturating_sub(9 + display_width(&ph)));
        if color == ColorMode::Plain {
            format!("  Поиск: {ph}{pad}")
        } else {
            format!(
                "{}{}{pad}",
                style_themed(StyleRole::Muted, color, theme, "  Поиск: "),
                style_themed(StyleRole::Muted, color, theme, &ph)
            )
        }
    } else {
        let clean_f = truncate_cols(&sanitize_terminal_text(filter), inner_w.saturating_sub(11));
        let pad = " ".repeat(inner_w.saturating_sub(10 + display_width(&clean_f)));
        if color == ColorMode::Plain {
            format!("  Поиск: {clean_f}▏{pad}")
        } else {
            format!(
                "{}{}{}{pad}",
                style_themed(StyleRole::Muted, color, theme, "  Поиск: "),
                style_themed(StyleRole::Ink, color, theme, &clean_f),
                style_themed(StyleRole::Brand, color, theme, "▏"),
            )
        }
    };
    out.push(card_wrap_row(&search_inner, color, theme));
    out.push(card_sep(w, color, theme));

    if indices.is_empty() {
        let empty = pad_right_cols(
            "  Скиллы не найдены. Используйте `/skills new <id>` или переключите вкладку ←/→.",
            inner_w,
        );
        out.push(card_wrap_row(
            &style_themed(StyleRole::Muted, color, theme, &empty),
            color,
            theme,
        ));
    } else {
        let cur = cursor.min(indices.len().saturating_sub(1));
        for (row_idx, &item_idx) in indices.iter().enumerate() {
            let s = &items[item_idx];
            let is_selected = row_idx == cur;
            if is_selected {
                selected_row = Some(out.len());
            }
            let is_active = state.active_skills.iter().any(|id| id == &s.id);
            let chk = if is_active { "[✓]" } else { "[ ]" };
            let ptr = if is_selected { " ❯ " } else { "   " };
            let tag = format!("[{}] ~{}т", s.layer.badge(), s.approx_tokens);
            let id_w = inner_w.saturating_sub(display_width(&tag) + 12).min(28);
            let id_clipped = truncate_cols(&sanitize_terminal_text(&s.id), id_w);
            let desc_b = inner_w.saturating_sub(
                display_width(ptr)
                    + display_width(chk)
                    + display_width(&id_clipped)
                    + display_width(&tag)
                    + 6,
            );
            let desc_c = if desc_b >= 10 {
                format!(
                    " · {}",
                    truncate_cols(
                        &sanitize_terminal_text(&s.description),
                        desc_b.saturating_sub(3)
                    )
                )
            } else {
                String::new()
            };
            let used = display_width(ptr)
                + display_width(chk)
                + 1
                + display_width(&id_clipped)
                + display_width(&desc_c)
                + display_width(&tag)
                + 2;
            let gap = " ".repeat(inner_w.saturating_sub(used));
            if color == ColorMode::Plain {
                let row_str = format!("{ptr}{chk} {id_clipped}{desc_c}{gap} {tag} ");
                out.push(card_wrap_row(
                    &pad_right_cols(&row_str, inner_w),
                    color,
                    theme,
                ));
            } else {
                let bg: Option<Rgb> = is_selected.then_some(t.selection);
                let p_seg = style_rgb(
                    if is_selected { t.brand } else { t.ink_muted },
                    bg,
                    is_selected,
                    color,
                    "",
                    ptr,
                );
                let c_seg = style_rgb(
                    if is_active { t.signal_ok } else { t.ink_muted },
                    bg,
                    is_active,
                    color,
                    "",
                    chk,
                );
                let i_seg = style_rgb(
                    if is_selected { t.brand_text } else { t.ink },
                    bg,
                    is_selected,
                    color,
                    "",
                    &format!(" {id_clipped}"),
                );
                let d_seg = style_rgb(t.ink_muted, bg, false, color, "", &desc_c);
                let g_seg = style_rgb(t.ink_muted, bg, false, color, "", &gap);
                let t_seg = style_rgb(t.ink_muted, bg, false, color, "", &format!(" {tag} "));
                out.push(card_wrap_row(
                    &format!("{p_seg}{c_seg}{i_seg}{d_seg}{g_seg}{t_seg}"),
                    color,
                    theme,
                ));
            }
        }
    }

    let footer = "↑↓ выбор · ←→ вкладки · Space/Enter вкл · Ctrl+A автоподбор · Esc закрыть";
    out.push(card_bottom(footer, w, color, theme));
    selected_row
}

fn render_slash_menu(
    state: &TuiState,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) -> Option<usize> {
    let mut selected_row = None;
    let theme = state.theme;
    let t = theme_tokens(theme);
    let inner_w = w.saturating_sub(2);
    let matches = matching_slash_commands(&state.input);
    if matches.is_empty() {
        return None;
    }

    let max_vis = 7usize;
    let sel = state.autocomplete_idx % matches.len();
    let win_start = sel
        .saturating_sub(max_vis / 2)
        .min(matches.len().saturating_sub(max_vis));
    let win_end = (win_start + max_vis).min(matches.len());

    let meta = format!("{} / {}", sel + 1, matches.len());
    out.push(card_sep_labeled(
        tr("Commands", "Команды"),
        &meta,
        w,
        color,
        theme,
    ));

    let cmd_col_w = inner_w.saturating_sub(7).min(12);
    let sc_col_w = if inner_w >= 64 { 14usize } else { 0usize };
    let desc_col_w = inner_w.saturating_sub(3 + cmd_col_w + 2 + sc_col_w + 2);

    for (vis_i, &cmd_idx) in matches[win_start..win_end].iter().enumerate() {
        let actual_i = win_start + vis_i;
        let is_selected = actual_i == sel;
        if is_selected {
            selected_row = Some(out.len());
        }
        let bg: Option<Rgb> = is_selected.then_some(t.selection);
        let def = &SLASH_COMMANDS[cmd_idx];
        let pointer = if is_selected { "▸" } else { " " };

        let cmd_txt = pad_right_cols(def.cmd, cmd_col_w);
        let desc_txt = pad_right_cols(def.description(), desc_col_w);
        let right_hint = if !def.shortcut.is_empty() {
            def.shortcut
        } else if is_selected && matches.len() == 1 {
            "Enter ↵"
        } else {
            ""
        };
        let sc_txt = if sc_col_w > 0 {
            let sw = display_width(right_hint);
            if sw >= sc_col_w {
                truncate_cols(right_hint, sc_col_w)
            } else {
                format!("{}{right_hint}", " ".repeat(sc_col_w - sw))
            }
        } else {
            String::new()
        };

        if color == ColorMode::Plain {
            let row = if sc_col_w > 0 {
                format!(" {pointer} {cmd_txt}  {desc_txt} {sc_txt} ")
            } else {
                format!(" {pointer} {cmd_txt}  {desc_txt} ")
            };
            out.push(card_wrap_row(&pad_right_cols(&row, inner_w), color, theme));
        } else {
            let p_seg = style_rgb(
                t.brand,
                bg,
                true,
                color,
                "\x1b[1;33m",
                &format!(" {pointer} "),
            );
            let cmd_seg = style_rgb(
                if is_selected { t.brand_text } else { t.ink },
                bg,
                true,
                color,
                "\x1b[1m",
                &cmd_txt,
            );
            let gap = style_rgb(t.ink, bg, false, color, "", "  ");
            let desc_seg = style_rgb(
                if is_selected { t.ink } else { t.ink_muted },
                bg,
                false,
                color,
                "\x1b[2m",
                &desc_txt,
            );
            if sc_col_w > 0 {
                let sc_seg = style_rgb(
                    if is_selected {
                        t.brand_text
                    } else {
                        t.ink_muted
                    },
                    bg,
                    false,
                    color,
                    "\x1b[2m",
                    &format!(" {sc_txt} "),
                );
                out.push(card_wrap_row(
                    &format!("{p_seg}{cmd_seg}{gap}{desc_seg}{sc_seg}"),
                    color,
                    theme,
                ));
            } else {
                let tail = style_rgb(t.ink, bg, false, color, "", " ");
                out.push(card_wrap_row(
                    &format!("{p_seg}{cmd_seg}{gap}{desc_seg}{tail}"),
                    color,
                    theme,
                ));
            }
        }
    }

    let footer_hint = if matches.len() == 1 {
        tr(
            "Enter open · Tab enter argument · Esc close",
            "Enter открыть · Tab ввести аргумент вручную · Esc закрыть",
        )
    } else {
        tr(
            "↑↓ select · Enter run · Tab complete · Esc close",
            "↑↓ выбор · Enter выполнить · Tab дополнить · Esc закрыть",
        )
    };
    out.push(card_bottom(footer_hint, w, color, theme));
    selected_row
}

fn render_subtle_hint_text(state: &TuiState) -> String {
    let mut parts = Vec::new();
    if !state.busy && !state.status_line.trim().is_empty() {
        parts.push(sanitize_terminal_text(state.status_line.trim()));
    }
    if state.busy {
        parts.push(tr("Esc cancel", "Esc остановить").to_string());
        parts.push(tr("Ctrl+O tools", "Ctrl+O инструмент").to_string());
    } else if parts.is_empty() {
        parts.push(tr("/ commands", "/ команды").to_string());
        parts.push(tr("Ctrl+P model", "Ctrl+P модель").to_string());
        parts.push(tr("Ctrl+K skills", "Ctrl+K скиллы").to_string());
        parts.push(tr("Ctrl+R sessions", "Ctrl+R сессии").to_string());
        parts.push(tr("Ctrl+G theme", "Ctrl+G тема").to_string());
        parts.push(tr("Ctrl+S settings", "Ctrl+S настройки").to_string());
    } else {
        parts.push(tr("Ctrl+P model", "Ctrl+P модель").to_string());
        parts.push(tr("Ctrl+K skills", "Ctrl+K скиллы").to_string());
        parts.push(tr("Ctrl+G theme", "Ctrl+G тема").to_string());
        if state
            .transcript
            .iter()
            .any(|i| matches!(i, TranscriptItem::Tool(_)))
        {
            parts.push(tr("Ctrl+O tools", "Ctrl+O инструмент").to_string());
        }
    }
    if !state.busy {
        let photo_hint = if state.pending_photos.is_empty() {
            tr("Ctrl+V image", "Ctrl+V фото")
        } else {
            tr("Backspace remove image", "Backspace убрать фото")
        };
        parts.insert(0, photo_hint.to_string());
    }
    parts.join(" · ")
}

/// Полный снимок inline-представления (приветственная секция + диалог + живая панель композера/меню)
/// для детерминированных проверок рендеринга на разных размерах терминала.
pub fn render_inline_view(state: &TuiState, cols: u16, rows: u16, color: ColorMode) -> Vec<String> {
    let proto = match state.prefs.logo_mode {
        LogoMode::Auto => Some(LogoProtocol::HalfBlock),
        other => other.resolve(color),
    };
    let mut out = render_welcome_banner(state, cols, color, proto);
    if !state.transcript.is_empty() {
        out.extend(render_transcript_items(
            state.theme,
            state.density,
            &state.transcript,
            cols,
            color,
        ));
    }
    out.extend(render_live_chrome(state, cols, rows, color));
    out
}

fn insert_visual_cursor(input: &str, cursor_byte: usize) -> String {
    let idx = cursor_byte.min(input.len());
    let mut safe_idx = idx;
    while safe_idx > 0 && !input.is_char_boundary(safe_idx) {
        safe_idx -= 1;
    }
    let mut out = String::with_capacity(input.len() + 4);
    out.push_str(&input[..safe_idx]);
    out.push('▏');
    out.push_str(&input[safe_idx..]);
    out
}

fn format_transcript_item(
    theme: TuiTheme,
    density: DensityMode,
    item: &TranscriptItem,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) {
    match item {
        TranscriptItem::User { text } => {
            let clean = sanitize_terminal_text(text);
            for line in wrap_text(&clean, w.saturating_sub(4)) {
                if color == ColorMode::Plain {
                    out.push(format!(" ▎ {line}"));
                } else {
                    out.push(format!(
                        "{}{}",
                        style_themed(StyleRole::Brand, color, theme, " ▎ "),
                        style_themed(StyleRole::Ink, color, theme, &line),
                    ));
                }
            }
            if density == DensityMode::Comfortable {
                out.push(String::new());
            }
        }
        TranscriptItem::Assistant {
            text,
            streaming,
            metrics,
        } => {
            render_markdown_assistant(theme, text, *streaming, *metrics, w, color, out);
            if density == DensityMode::Comfortable {
                out.push(String::new());
            }
        }
        TranscriptItem::Tool(entry) => {
            let arrow = if entry.expanded { "▾" } else { "▸" };
            let (status_glyph, status_role) = match entry.ok {
                None => ("⋯", StyleRole::Warn),
                Some(true) => ("✓", StyleRole::Ok),
                Some(false) => ("✕", StyleRole::Err),
            };
            let raw_sum = sanitize_terminal_text(&entry.summary);
            let clean_sum = raw_sum
                .strip_prefix(&entry.name)
                .map(|rest| rest.trim_start_matches([' ', '→', ':', '·', '-']))
                .filter(|rest| !rest.is_empty())
                .unwrap_or(raw_sum.as_str());
            let hidden_lines = entry.output_preview.lines().count()
                + entry
                    .diff_preview
                    .as_deref()
                    .map_or(0, |d| d.lines().count());
            let (diff_added, diff_removed) = entry
                .diff_preview
                .as_deref()
                .map(|d| {
                    let mut add = 0usize;
                    let mut del = 0usize;
                    for l in d.lines() {
                        if l.starts_with('+') && !l.starts_with("+++") {
                            add += 1;
                        } else if l.starts_with('-') && !l.starts_with("---") {
                            del += 1;
                        }
                    }
                    (add, del)
                })
                .unwrap_or((0, 0));
            let show_stat = w >= 38 && (diff_added > 0 || diff_removed > 0);
            let stat_plain = if show_stat {
                format!(" (+{diff_added} -{diff_removed})")
            } else {
                String::new()
            };
            let collapse_hint = if w >= 56 && !entry.expanded && hidden_lines > 0 {
                format!(" ({hidden_lines} стр. · Ctrl+O)")
            } else {
                String::new()
            };
            let name_clipped = truncate_cols(&entry.name, w.saturating_sub(14).max(6));
            let sum_budget = w.saturating_sub(
                display_width(&name_clipped)
                    + display_width(&stat_plain)
                    + display_width(&collapse_hint)
                    + 10,
            );
            let sum_clipped = truncate_cols(clean_sum, sum_budget);

            if color == ColorMode::Plain {
                out.push(truncate_cols(
                    &format!(
                        "  {arrow} {status_glyph} {name_clipped} · {sum_clipped}{stat_plain}{collapse_hint}"
                    ),
                    w,
                ));
            } else {
                let stat_styled = if show_stat {
                    format!(
                        " ({} {})",
                        style_themed(StyleRole::Ok, color, theme, &format!("+{diff_added}")),
                        style_themed(StyleRole::Err, color, theme, &format!("-{diff_removed}")),
                    )
                } else {
                    String::new()
                };
                out.push(format!(
                    "  {} {} {} · {}{}{}",
                    style_themed(StyleRole::Brand, color, theme, arrow),
                    style_themed(status_role, color, theme, status_glyph),
                    style_themed(StyleRole::Ink, color, theme, &name_clipped),
                    style_themed(StyleRole::Muted, color, theme, &sum_clipped),
                    stat_styled,
                    style_themed(StyleRole::Muted, color, theme, &collapse_hint),
                ));
            }

            if entry.expanded {
                let code_w = w.saturating_sub(7).max(12);
                if let Some(diff) = &entry.diff_preview
                    && !diff.trim().is_empty()
                {
                    let clean_diff = sanitize_terminal_text(diff);
                    for dline in clean_diff.lines().take(80) {
                        let d_role = if dline.starts_with("+++")
                            || dline.starts_with("---")
                            || dline.starts_with("@@")
                        {
                            StyleRole::DiffHunk
                        } else if dline.starts_with('+') {
                            StyleRole::DiffAddLine
                        } else if dline.starts_with('-') {
                            StyleRole::DiffDelLine
                        } else {
                            StyleRole::Muted
                        };
                        let use_band =
                            matches!(d_role, StyleRole::DiffAddLine | StyleRole::DiffDelLine);
                        for wl in wrap_text(dline, code_w) {
                            if color == ColorMode::Plain {
                                out.push(format!("    │ {wl}"));
                            } else {
                                let segment = if use_band {
                                    pad_right_cols(&wl, code_w)
                                } else {
                                    wl
                                };
                                out.push(format!(
                                    "    {} {}",
                                    style_themed(StyleRole::Border, color, theme, "│"),
                                    style_themed(d_role, color, theme, &segment),
                                ));
                            }
                        }
                    }
                }
                if !entry.output_preview.trim().is_empty() {
                    let clean_out = sanitize_terminal_text(&entry.output_preview);
                    for oline in clean_out.lines().take(40) {
                        for wl in wrap_text(oline, code_w) {
                            if color == ColorMode::Plain {
                                out.push(format!("    │ {wl}"));
                            } else {
                                out.push(format!(
                                    "    {} {}",
                                    style_themed(StyleRole::Border, color, theme, "│"),
                                    style_themed(StyleRole::Muted, color, theme, &wl),
                                ));
                            }
                        }
                    }
                }
            }
        }
        TranscriptItem::Subtask(st) => {
            let number = st.number().unwrap_or(1);
            let slot = (number.saturating_sub(1) % crate::agent::MAX_SUBTASKS) as u8;
            let agent_label = format!("{} #{number}", tr("Subtask", "Подзадача"));
            let status_ru = st.status_label();
            let role = match st.status.as_str() {
                _ if st.verified => StyleRole::Ok,
                "failed" | "blocked" | "invalidated_after_edit" => StyleRole::Err,
                "queued" | "cancelled" => StyleRole::Muted,
                _ => StyleRole::Warn,
            };
            let title_clipped = truncate_cols(&sanitize_terminal_text(&st.title), w / 2);
            if color == ColorMode::Plain {
                out.push(truncate_cols(
                    &format!("  ◆ {agent_label} · {title_clipped} ({status_ru})"),
                    w,
                ));
            } else {
                out.push(format!(
                    "  {} · {} ({})",
                    style_themed(
                        StyleRole::Agent(slot),
                        color,
                        theme,
                        &format!("◆ {agent_label}"),
                    ),
                    style_themed(StyleRole::Ink, color, theme, &title_clipped),
                    style_themed(role, color, theme, status_ru),
                ));
            }
        }
        TranscriptItem::Arena(report) => {
            let meta = format!(
                "{} мод. · {:.1}s",
                report.candidates.len(),
                report.elapsed_ms as f32 / 1000.0
            );
            out.push(card_top("Арена моделей", &meta, w, color, theme));
            let inner_w = w.saturating_sub(2);
            for (idx, cand) in report.candidates.iter().enumerate() {
                let is_winner = report
                    .winner_id
                    .as_deref()
                    .is_some_and(|wid| wid == cand.candidate_id);
                let mark = if is_winner { "★" } else { "·" };
                let build_ch = if cand.compiles { "✓" } else { "✕" };
                let tests_txt = format!(
                    "{}/{}",
                    cand.tests_passed,
                    cand.tests_passed + cand.tests_failed
                );
                let diff_txt = format!("+{} -{}", cand.diff_lines_added, cand.diff_lines_removed);
                let t_txt = format!("{:.1}s", cand.duration_ms as f32 / 1000.0);
                let win_tag = if is_winner {
                    " ПОБЕДИТЕЛЬ"
                } else {
                    ""
                };
                let raw_row = format!(
                    " {mark} #{} {} · сборка {build_ch} · тесты {tests_txt} · {diff_txt} · {t_txt}{win_tag}",
                    idx + 1,
                    sanitize_terminal_text(&cand.label)
                );
                let clipped = pad_right_cols(&truncate_cols(&raw_row, inner_w), inner_w);
                let role = if is_winner {
                    StyleRole::Ok
                } else if cand.error.is_some() || cand.tests_failed > 0 {
                    StyleRole::Err
                } else {
                    StyleRole::Muted
                };
                out.push(card_wrap_row(
                    &style_themed(role, color, theme, &clipped),
                    color,
                    theme,
                ));
            }
            let footer_hint = if let Some(wid) = &report.winner_id {
                format!("Применить победителя: /arena apply {wid} (откат: /undo)")
            } else {
                truncate_cols(
                    &sanitize_terminal_text(&report.arbitration_rationale),
                    inner_w,
                )
            };
            out.push(card_bottom(&footer_hint, w, color, theme));
            if density == DensityMode::Comfortable {
                out.push(String::new());
            }
        }
        TranscriptItem::Notice { text, is_error } => {
            let role = if *is_error {
                StyleRole::Err
            } else {
                StyleRole::Muted
            };
            let pfx = if *is_error { "  ✕ " } else { "  · " };
            let clean = sanitize_terminal_text(text);
            for wl in wrap_text(&clean, w.saturating_sub(5)) {
                let plain = format!("{pfx}{wl}");
                out.push(style_themed(role, color, theme, &plain));
            }
        }
    }
}

fn style_inline_prose(line: &str, color: ColorMode, theme: TuiTheme) -> String {
    if color == ColorMode::Plain || !line.contains('`') {
        return style_themed(StyleRole::Ink, color, theme, line);
    }
    let mut out = String::with_capacity(line.len() + 24);
    let mut in_code = false;
    for seg in line.split('`') {
        if !seg.is_empty() {
            if in_code {
                out.push_str(&style_themed(StyleRole::ModelLocal, color, theme, seg));
            } else {
                out.push_str(&style_themed(StyleRole::Ink, color, theme, seg));
            }
        }
        in_code = !in_code;
    }
    out
}

fn render_markdown_assistant(
    theme: TuiTheme,
    raw: &str,
    streaming: bool,
    metrics: Option<(u32, f32, f32)>,
    w: usize,
    color: ColorMode,
    out: &mut Vec<String>,
) {
    let clean = sanitize_terminal_text(raw);
    let mut in_fence = false;
    let mut fence_lang = String::new();
    let mut fence_ln = 0usize;
    let text_w = w.saturating_sub(3).max(12);
    let box_w = w.saturating_sub(3);
    let code_w = w.saturating_sub(11);

    let mut lines: Vec<&str> = clean.split('\n').collect();
    if lines.is_empty() {
        lines.push("");
    }
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(after) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                fence_ln = 0;
                fence_lang = after.trim().to_ascii_lowercase();
                let label = if fence_lang.is_empty() {
                    tr("code", "код")
                } else {
                    fence_lang.as_str()
                };
                let label = truncate_cols(label, box_w.saturating_sub(6));
                let head = format!("  ┌─ {label} ");
                let fill = box_w.saturating_sub(display_width(&head));
                let bar = truncate_cols(&format!("{head}{}┐", "─".repeat(fill)), w);
                if color == ColorMode::Plain {
                    out.push(bar);
                } else {
                    let fill_str = format!("{}┐", "─".repeat(fill));
                    out.push(format!(
                        "{}{}{}",
                        style_themed(StyleRole::BorderStrong, color, theme, "  ┌─ "),
                        style_themed(StyleRole::BrandText, color, theme, &label),
                        style_themed(
                            StyleRole::BorderStrong,
                            color,
                            theme,
                            &format!(" {fill_str}")
                        ),
                    ));
                }
            } else {
                in_fence = false;
                fence_lang.clear();
                let fill = box_w.saturating_sub(4);
                let bar = truncate_cols(&format!("  └─{}┘", "─".repeat(fill)), w);
                out.push(style_themed(StyleRole::BorderStrong, color, theme, &bar));
            }
            continue;
        }

        if in_fence {
            fence_ln += 1;
            for (sub_i, wl) in wrap_text(line, code_w).into_iter().enumerate() {
                if color == ColorMode::Plain {
                    out.push(format!("  │ {wl}"));
                } else {
                    let ln_txt = if sub_i == 0 {
                        format!("{fence_ln:>2} ")
                    } else {
                        "   ".to_string()
                    };
                    let hi = highlight_code_line(&fence_lang, &wl, color, theme);
                    out.push(format!(
                        "  {}{}{} {hi}",
                        style_themed(StyleRole::BorderStrong, color, theme, "│ "),
                        style_themed(StyleRole::BorderStrong, color, theme, &ln_txt),
                        style_themed(StyleRole::Border, color, theme, "│"),
                    ));
                }
            }
            continue;
        }

        let is_heading =
            trimmed.starts_with("# ") || trimmed.starts_with("## ") || trimmed.starts_with("### ");
        let suffix = if streaming && idx + 1 == lines.len() {
            " ▍"
        } else {
            ""
        };
        let normalized = if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            format!("• {rest}{suffix}")
        } else {
            format!("{line}{suffix}")
        };
        for wl in wrap_text(&normalized, text_w) {
            if color == ColorMode::Plain {
                out.push(format!("  {wl}"));
            } else if is_heading {
                out.push(format!(
                    "  {}",
                    style_themed(StyleRole::BrandText, color, theme, &wl)
                ));
            } else {
                out.push(format!("  {}", style_inline_prose(&wl, color, theme)));
            }
        }
    }

    if streaming && clean.is_empty() {
        out.push(style_themed(StyleRole::Brand, color, theme, "  ▍"));
    }
    if let Some((tok, tps, secs)) = metrics {
        let plain = truncate_cols(
            &format!(
                "  · {tok} {} · {tps:.1} {} · {secs:.1}s",
                tr("tokens", "ток."),
                tr("tok/s", "ток/с")
            ),
            w,
        );
        out.push(style_themed(StyleRole::Muted, color, theme, &plain));
    }
}

pub fn highlight_code_line(lang: &str, line: &str, color: ColorMode, theme: TuiTheme) -> String {
    if color == ColorMode::Plain || line.is_empty() {
        return line.to_string();
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with("//")
        || trimmed.starts_with('#')
        || trimmed.starts_with("--")
        || ((lang == "asm" || lang == "s") && trimmed.starts_with(';'))
    {
        return style_themed(StyleRole::Comment, color, theme, line);
    }

    let mut out = String::with_capacity(line.len() + 32);
    let mut chars = line.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch == '"' || (ch == '\'' && lang != "rust" && lang != "rs") {
            let quote = ch;
            let mut end = line.len();
            let mut escaped = false;
            for (idx, c) in chars.by_ref() {
                if escaped {
                    escaped = false;
                    continue;
                }
                if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    end = idx + c.len_utf8();
                    break;
                }
            }
            out.push_str(&style_themed(
                StyleRole::StringLit,
                color,
                theme,
                &line[start..end],
            ));
            continue;
        }
        if ch.is_ascii_digit()
            && (start == 0
                || !line[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_ascii_alphanumeric() || p == '_'))
        {
            let mut end = start + ch.len_utf8();
            while let Some(&(idx, c)) = chars.peek() {
                if c.is_ascii_hexdigit() || c == 'x' || c == '_' || c == '.' {
                    end = idx + c.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            out.push_str(&style_themed(
                StyleRole::NumberLit,
                color,
                theme,
                &line[start..end],
            ));
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut end = start + ch.len_utf8();
            while let Some(&(idx, c)) = chars.peek() {
                if c.is_ascii_alphanumeric() || c == '_' {
                    end = idx + c.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let ident = &line[start..end];
            if is_code_keyword(lang, ident) {
                out.push_str(&style_themed(StyleRole::Keyword, color, theme, ident));
            } else {
                out.push_str(&style_themed(StyleRole::Ink, color, theme, ident));
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn is_code_keyword(lang: &str, word: &str) -> bool {
    match lang {
        "rust" | "rs" | "" => matches!(
            word,
            "fn" | "pub"
                | "let"
                | "mut"
                | "const"
                | "static"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "type"
                | "use"
                | "mod"
                | "match"
                | "if"
                | "else"
                | "for"
                | "while"
                | "loop"
                | "return"
                | "async"
                | "await"
                | "unsafe"
                | "where"
                | "true"
                | "false"
                | "Some"
                | "None"
                | "Ok"
                | "Err"
                | "Self"
        ),
        "python" | "py" => matches!(
            word,
            "def"
                | "class"
                | "import"
                | "from"
                | "as"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "return"
                | "yield"
                | "with"
                | "try"
                | "except"
                | "finally"
                | "raise"
                | "async"
                | "await"
                | "True"
                | "False"
                | "None"
        ),
        "sh" | "bash" | "zsh" => matches!(
            word,
            "if" | "then"
                | "else"
                | "fi"
                | "for"
                | "do"
                | "done"
                | "case"
                | "esac"
                | "export"
                | "local"
                | "set"
        ),
        "json" => matches!(word, "true" | "false" | "null"),
        "asm" | "s" => matches!(
            word,
            "mov"
                | "lock"
                | "cmpxchg"
                | "xchg"
                | "and"
                | "xor"
                | "cmp"
                | "jne"
                | "je"
                | "ret"
                | "lfence"
                | "rdtsc"
        ),
        _ => matches!(
            word,
            "fn" | "def"
                | "if"
                | "else"
                | "for"
                | "while"
                | "return"
                | "struct"
                | "class"
                | "true"
                | "false"
        ),
    }
}
