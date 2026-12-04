//! Реальные инструменты рабочего каталога (read/list/search/write/edit/apply_patch/run_check/skills).
use super::asm_accel;
use super::policy::{WorkspaceGuard, display_relative, is_sensitive_path};
use super::subagents::{is_path_owned, normalize_rel};
use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs,
    io::Read,
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const MAX_READ_BYTES: usize = 128 * 1024;
const MAX_WRITE_BYTES: usize = 512 * 1024;
const MAX_SEARCH_FILES: usize = 500;
const MAX_SEARCH_FILE_BYTES: u64 = 256 * 1024;
const MAX_COMMAND_OUTPUT_BYTES: usize = 32 * 1024;
const COMMAND_TIMEOUT_SECS: u64 = 60;

#[derive(Clone, Debug)]
pub struct ToolExecution {
    pub ok: bool,
    pub summary: String,
    pub output: String,
    pub changed_files: Vec<String>,
    pub diff_preview: Option<String>,
}

pub fn tool_definitions(allow_subagents: bool) -> Vec<Value> {
    tool_definitions_with_options(allow_subagents, false)
}

pub fn tool_definitions_with_options(
    allow_subagents: bool,
    dynamic_interaction_enabled: bool,
) -> Vec<Value> {
    let mut defs = vec![
        json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "Показать список файлов и каталогов внутри выбранного workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Относительный путь внутри workspace (по умолчанию '.')" },
                        "max_entries": { "type": "integer", "description": "Максимум элементов (по умолчанию 100, макс 300)" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Прочитать UTF-8 текстовый файл внутри workspace с номерами строк.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Относительный путь файла внутри workspace" },
                        "start_line": { "type": "integer", "description": "Начальная строка (1-based)" },
                        "end_line": { "type": "integer", "description": "Конечная строка (1-based, включительно)" }
                    },
                    "required": ["path"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_text",
                "description": "Найти подстроку в текстовых файлах внутри workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Искомая подстрока" },
                        "path": { "type": "string", "description": "Относительный подкаталог (по умолчанию '.')" },
                        "max_matches": { "type": "integer", "description": "Максимум совпадений (по умолчанию 40, макс 100)" }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Создать или перезаписать текстовый файл внутри workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Относительный путь файла внутри workspace" },
                        "content": { "type": "string", "description": "Полное содержимое файла" }
                    },
                    "required": ["path", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "edit_file",
                "description": "Точечно заменить уникальный фрагмент old_text на new_text в существующем файле внутри workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Относительный путь файла внутри workspace" },
                        "old_text": { "type": "string", "description": "Точный фрагмент для замены" },
                        "new_text": { "type": "string", "description": "Новый текст замены" }
                    },
                    "required": ["path", "old_text", "new_text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "apply_patch",
                "description": "Применить unified diff патч (--- a/file, +++ b/file, @@ -l,c +l,c @@) к одному или нескольким файлам внутри workspace.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "patch": { "type": "string", "description": "Текст патча в формате unified diff" }
                    },
                    "required": ["patch"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_skills",
                "description": "Показать список доступных локальных SKILL.md в каталоге .kaic/skills workspace и системе.",
                "parameters": {
                    "type": "object",
                    "properties": {}
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "read_skill",
                "description": "Прочитать содержимое локального навыка SKILL.md по его идентификатору id.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Идентификатор навыка из list_skills" }
                    },
                    "required": ["id"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "run_check",
                "description": "Выполнить локальную сборку, запуск тестов или проверку внутри workspace (make, cmake, ctest, ninja, gcc, cc, clang, g++, zig, cargo, rustc, python3 -m py_compile|unittest|pytest, pytest, npm test/run, git status/diff, ls, wc, diff). Для запуска собранного бинарника на C/C++ удобнее всего использовать Makefile с целью run и вызвать `make -C <подкаталог> run`.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Имя программы (make, cmake, ctest, ninja, gcc, cc, clang, g++, clang++, zig, cargo, rustc, python3, pytest, npm, git, ls, wc, diff)" },
                        "args": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Список аргументов программы"
                        }
                    },
                    "required": ["program", "args"]
                }
            }
        }),
    ];
    if allow_subagents {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "delegate_subtasks",
                "description": "Поставить в очередь до трёх ограниченных подзадач с явными входами, правами (не выше родительских) и непересекающимися owned_paths для записи. Итоги подзадач требуют проверки оркестратором.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "subtasks": {
                            "type": "array",
                            "maxItems": super::MAX_SUBTASKS,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": { "type": "string" },
                                    "instructions": { "type": "string" },
                                    "policy": { "type": "string", "enum": ["read_only", "approval_required", "workspace_write", "full_access"] },
                                    "owned_paths": {
                                        "type": "array",
                                        "items": { "type": "string" }
                                    }
                                },
                                "required": ["title", "instructions"]
                            }
                        }
                    },
                    "required": ["subtasks"]
                }
            }
        }));
    }
    if dynamic_interaction_enabled {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "os_input",
                "description": "Нативное зрение (screenshot) и управление окнами, мышью (move_to, click_at, move_rel, click, scroll) и клавиатурой (type_text ЙЦУКЕН/QWERTY, key_combo) Linux/Artix (/dev/uinput + grim + niri). Используй screenshot чтобы видеть экран и точные координаты (x, y), затем move_to/click_at и type_text!",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["screenshot", "move_to", "click_at", "batch", "launch_app", "sleep", "clone_seat", "list_windows", "focus_window", "move_rel", "click", "scroll", "type_text", "key_combo"],
                            "description": "Действие: screenshot (сделать скриншот экрана для зрения модели), move_to (x, y в пикселях), click_at (x, y, button), batch (массив steps за один шаг), launch_app (program, args, wait_title), sleep (ms), clone_seat (seat_id), list_windows, focus_window (window_id), move_rel (dx, dy), click (button), scroll (delta), type_text (живая печать с клавиатуры), key_combo (keys)"
                        },
                        "x": { "type": "integer", "description": "Абсолютная X-координата на экране в пикселях (для move_to / click_at)" },
                        "y": { "type": "integer", "description": "Абсолютная Y-координата на экране в пикселях (для move_to / click_at)" },
                        "region": {
                            "type": "array",
                            "items": { "type": "integer" },
                            "minItems": 4,
                            "maxItems": 4,
                            "description": "Опциональный зум/кроп экрана [x, y, width, height] для action='screenshot'"
                        },
                        "grid": { "type": "boolean", "description": "Рисовать координатную сетку Set-of-Mark поверх скриншота (по умолчанию true)" },
                        "steps": {
                            "type": "array",
                            "maxItems": 32,
                            "description": "От 1 до 32 действий os_input без вложенных batch. Шаг без seat_id наследует место batch.",
                            "items": { "type": "object" }
                        },
                        "program": { "type": "string", "description": "Имя GUI-приложения для launch_app (например 'onlyoffice-desktopeditors')" },
                        "args": { "type": "array", "items": { "type": "string" }, "description": "Аргументы для launch_app (например ['--new:word'])" },
                        "wait_title": { "type": "string", "description": "Подстрока заголовка или App ID окна для ожидания и фокуса (например 'ONLYOFFICE' или 'DesktopEditors')" },
                        "wait_ms": { "type": "integer", "description": "Максимум ожидания окна в мс для launch_app (по умолчанию 6000)" },
                        "ms": { "type": "integer", "description": "Пауза в миллисекундах для action='sleep' (макс 10000)" },
                        "seat_id": { "type": "string", "description": "Идентификатор места/клона курсора и клавиатуры (по умолчанию 'seat-1', до 'seat-4')" },
                        "window_id": { "type": "string", "description": "ID окна из list_windows (для focus_window)" },
                        "dx": { "type": "integer", "description": "Смещение мыши по X в пикселях (для move_rel)" },
                        "dy": { "type": "integer", "description": "Смещение мыши по Y в пикселях (для move_rel)" },
                        "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "Кнопка мыши (для click / click_at)" },
                        "delta": { "type": "integer", "description": "Прокрутка колеса мыши (для scroll, например 3 или -3)" },
                        "text": { "type": "string", "description": "Текст для живой печати с клавиатуры (поддерживает русский ЙЦУКЕН и английский QWERTY)" },
                        "keys": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Клавиши комбинации, например [\"ctrl\", \"s\"] или [\"super\", \"enter\"] (для key_combo)"
                        }
                    },
                    "required": ["action"]
                }
            }
        }));
    }
    defs
}

pub fn exec_list_files(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"].as_str().unwrap_or(".");
    let max_entries = args["max_entries"].as_u64().unwrap_or(100).clamp(1, 300) as usize;
    let (dir, rel) = guard.resolve_existing(raw_path)?;
    if !dir.is_dir() {
        bail!("Путь не является каталогом: {rel}");
    }
    let mut entries = Vec::new();
    let mut truncated = false;
    collect_entries(
        &dir,
        guard.root(),
        max_entries,
        &mut entries,
        &mut truncated,
    )?;
    entries.sort();
    let mut output = entries.join("\n");
    if truncated {
        output.push_str(&format!("\n… (показаны первые {max_entries} элементов)"));
    }
    if output.is_empty() {
        output = "(пустой каталог)".into();
    }
    Ok(ToolExecution {
        ok: true,
        summary: format!("list_files({rel}) → {} элементов", entries.len()),
        output,
        changed_files: vec![],
        diff_preview: None,
    })
}

fn collect_entries(
    dir: &Path,
    root: &Path,
    limit: usize,
    out: &mut Vec<String>,
    truncated: &mut bool,
) -> Result<()> {
    let mut items: Vec<_> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        if out.len() >= limit {
            *truncated = true;
            return Ok(());
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | "target" | "node_modules") {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(root) || is_sensitive_path(&canon, root, false) {
            continue;
        }
        let rel = display_relative(&canon, root);
        if canon.is_dir() {
            out.push(format!("{rel}/"));
            collect_entries(&canon, root, limit, out, truncated)?;
        } else {
            out.push(rel);
        }
    }
    Ok(())
}

pub fn exec_read_file(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"]
        .as_str()
        .context("Для read_file требуется строковый параметр path")?;
    let (mut file, rel) = guard.open_read_no_follow(raw_path)?;
    let meta = file.metadata()?;
    if meta.len() as usize > MAX_READ_BYTES {
        bail!(
            "Файл {rel} превышает лимит чтения ({} байт > {MAX_READ_BYTES} байт)",
            meta.len()
        );
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take((MAX_READ_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_READ_BYTES {
        bail!("Файл {rel} превышает лимит чтения {MAX_READ_BYTES} байт");
    }
    if bytes.contains(&0) {
        bail!("Бинарный файл отклонён: {rel}");
    }
    let text = String::from_utf8(bytes).with_context(|| format!("Файл {rel} не является UTF-8"))?;
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
    let end = args["end_line"]
        .as_u64()
        .map(|v| v as usize)
        .unwrap_or(total)
        .min(total);
    let mut rendered = String::new();
    if start <= end && total > 0 {
        for (idx, line) in lines[start - 1..end].iter().enumerate() {
            rendered.push_str(&format!("{}: {line}\n", start + idx));
        }
    }
    Ok(ToolExecution {
        ok: true,
        summary: format!("read_file({rel}) · {total} строк"),
        output: rendered,
        changed_files: vec![],
        diff_preview: None,
    })
}

pub fn exec_search_text(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecution> {
    let query = args["query"]
        .as_str()
        .context("Для search_text требуется строковый параметр query")?;
    if query.is_empty() {
        bail!("Поисковый запрос не может быть пустым");
    }
    let raw_path = args["path"].as_str().unwrap_or(".");
    let max_matches = args["max_matches"].as_u64().unwrap_or(40).clamp(1, 100) as usize;
    let (target, rel) = guard.resolve_existing(raw_path)?;
    let mut matches = Vec::new();
    let mut visited = 0usize;
    search_walk(
        &target,
        guard.root(),
        query,
        max_matches,
        &mut visited,
        &mut matches,
    )?;
    let output = if matches.is_empty() {
        format!("Совпадений для «{query}» в {rel} не найдено.")
    } else {
        matches.join("\n")
    };
    Ok(ToolExecution {
        ok: true,
        summary: format!(
            "search_text(«{query}» в {rel}) → {} совпадений",
            matches.len()
        ),
        output,
        changed_files: vec![],
        diff_preview: None,
    })
}

fn search_walk(
    path: &Path,
    root: &Path,
    query: &str,
    max_matches: usize,
    visited: &mut usize,
    matches: &mut Vec<String>,
) -> Result<()> {
    if matches.len() >= max_matches || *visited >= MAX_SEARCH_FILES {
        return Ok(());
    }
    if path.is_file() {
        *visited += 1;
        if let Ok(meta) = path.metadata()
            && meta.len() <= MAX_SEARCH_FILE_BYTES
            && let Ok(bytes) = fs::read(path)
            && !bytes.contains(&0)
            && let Ok(text) = std::str::from_utf8(&bytes)
        {
            let rel = display_relative(path, root);
            for (idx, line) in text.lines().enumerate() {
                if line.contains(query) {
                    let clipped: String = line.chars().take(180).collect();
                    matches.push(format!("{rel}:{}: {clipped}", idx + 1));
                    if matches.len() >= max_matches {
                        break;
                    }
                }
            }
        }
        return Ok(());
    }
    if path.is_dir() {
        let mut items: Vec<_> = fs::read_dir(path)?.filter_map(Result::ok).collect();
        items.sort_by_key(|e| e.file_name());
        for entry in items {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), ".git" | "target" | "node_modules") {
                continue;
            }
            let Ok(canon) = entry.path().canonicalize() else {
                continue;
            };
            if !canon.starts_with(root) || is_sensitive_path(&canon, root, false) {
                continue;
            }
            search_walk(&canon, root, query, max_matches, visited, matches)?;
            if matches.len() >= max_matches || *visited >= MAX_SEARCH_FILES {
                break;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct CodeUnescapeOpts {
    hash_comments: bool,
    slash_comments: bool,
    dash_comments: bool,
    triple_quotes: bool,
    rust_lifetimes: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Normal,
    LineComment,
    BlockComment,
    SingleQuote,
    DoubleQuote,
    TripleSingleQuote,
    TripleDoubleQuote,
}

fn is_rust_char_literal(rest: &str) -> bool {
    let Some(after) = rest.strip_prefix('\'') else {
        return false;
    };
    if let Some(esc) = after.strip_prefix('\\') {
        let mut idx = 0usize;
        for ch in esc.chars().take(12) {
            if ch == '\'' && idx > 0 {
                return true;
            }
            if ch.is_whitespace() {
                return false;
            }
            idx += ch.len_utf8();
        }
        return false;
    }
    let Some(first) = after.chars().next() else {
        return false;
    };
    if first == '\'' || first.is_control() {
        return false;
    }
    after[first.len_utf8()..].starts_with('\'')
}

fn unescape_prose_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let rest = &raw[i..];
        if rest.starts_with("\\r\\n") {
            out.push('\n');
            i += 4;
        } else if rest.starts_with("\\n") {
            out.push('\n');
            i += 2;
        } else if rest.starts_with("\\t") {
            out.push('\t');
            i += 2;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn unescape_code_quote_aware(raw: &str, opts: CodeUnescapeOpts) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut state = ScanState::Normal;
    let mut i = 0usize;

    while i < raw.len() {
        let rest = &raw[i..];
        match state {
            ScanState::Normal => {
                if rest.starts_with("\\r\\n") {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                if rest.starts_with("\\n") {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                if rest.starts_with("\\t") {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                if opts.slash_comments && rest.starts_with("//") {
                    out.push_str("//");
                    i += 2;
                    state = ScanState::LineComment;
                    continue;
                }
                if opts.slash_comments && rest.starts_with("/*") {
                    out.push_str("/*");
                    i += 2;
                    state = ScanState::BlockComment;
                    continue;
                }
                if opts.hash_comments && rest.starts_with('#') {
                    out.push('#');
                    i += 1;
                    state = ScanState::LineComment;
                    continue;
                }
                if opts.dash_comments && rest.starts_with("--") {
                    out.push_str("--");
                    i += 2;
                    state = ScanState::LineComment;
                    continue;
                }
                if opts.triple_quotes && rest.starts_with("\"\"\"") {
                    out.push_str("\"\"\"");
                    i += 3;
                    state = ScanState::TripleDoubleQuote;
                    continue;
                }
                if opts.triple_quotes && rest.starts_with("'''") {
                    out.push_str("'''");
                    i += 3;
                    state = ScanState::TripleSingleQuote;
                    continue;
                }
                if rest.starts_with('"') {
                    out.push('"');
                    i += 1;
                    state = ScanState::DoubleQuote;
                    continue;
                }
                if rest.starts_with('\'') {
                    let prev_is_digit = out.chars().next_back().is_some_and(|c| c.is_ascii_digit());
                    if prev_is_digit || (opts.rust_lifetimes && !is_rust_char_literal(rest)) {
                        out.push('\'');
                        i += 1;
                        continue;
                    }
                    out.push('\'');
                    i += 1;
                    state = ScanState::SingleQuote;
                    continue;
                }
            }
            ScanState::LineComment => {
                if rest.starts_with("\\r\\n") {
                    out.push('\n');
                    i += 4;
                    state = ScanState::Normal;
                    continue;
                }
                if rest.starts_with("\\n") {
                    out.push('\n');
                    i += 2;
                    state = ScanState::Normal;
                    continue;
                }
                if rest.starts_with("\\t") {
                    out.push('\t');
                    i += 2;
                    continue;
                }
            }
            ScanState::BlockComment => {
                if rest.starts_with("*/") {
                    out.push_str("*/");
                    i += 2;
                    state = ScanState::Normal;
                    continue;
                }
                if rest.starts_with("\\r\\n") {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                if rest.starts_with("\\n") {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                if rest.starts_with("\\t") {
                    out.push('\t');
                    i += 2;
                    continue;
                }
            }
            ScanState::TripleDoubleQuote | ScanState::TripleSingleQuote => {
                let delim = if state == ScanState::TripleDoubleQuote {
                    "\"\"\""
                } else {
                    "'''"
                };
                if rest.starts_with(delim) {
                    out.push_str(delim);
                    i += 3;
                    state = ScanState::Normal;
                    continue;
                }
                if rest.starts_with("\\\\") || rest.starts_with("\\\"") || rest.starts_with("\\'") {
                    out.push_str(&rest[..2]);
                    i += 2;
                    continue;
                }
                if rest.starts_with("\\r\\n") {
                    out.push('\n');
                    i += 4;
                    continue;
                }
                if rest.starts_with("\\n") {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                if rest.starts_with("\\t") {
                    out.push('\t');
                    i += 2;
                    continue;
                }
            }
            ScanState::DoubleQuote | ScanState::SingleQuote => {
                let delim = if state == ScanState::DoubleQuote {
                    '"'
                } else {
                    '\''
                };
                if rest.starts_with(delim) {
                    out.push(delim);
                    i += 1;
                    state = ScanState::Normal;
                    continue;
                }
                if let Some(after_slash) = rest.strip_prefix('\\') {
                    out.push('\\');
                    i += 1;
                    if let Some(escaped) = after_slash.chars().next() {
                        out.push(escaped);
                        i += escaped.len_utf8();
                    }
                    continue;
                }
            }
        }

        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

/// Исправляет двойное экранирование переводов строк (`\\n` → `\n` в JSON, т.е. одна физическая
/// строка с литеральными `\n`), характерное для малых локальных GGUF-моделей (Granite, Qwen-Tiny и др.).
///
/// Сохраняет:
/// - любые уже многострочные тексты без малейших изменений (100% byte-for-byte);
/// - экранированные `\n` и `\\` внутри строковых литералов `"..."` / `'...'` (например `printf("sum=%d\n", s)` или `"C:\\new_dir"`);
/// - апострофы внутри комментариев (`# Don't...`, `// User's...`) и времена жизни Rust (`'a`, `'static`).
pub fn normalize_model_multiline_text(path_hint: &str, raw: &str) -> String {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.contains('\n') || !trimmed.contains("\\n") {
        return raw.to_string();
    }
    let escaped_nl_count = trimmed.matches("\\n").count();
    let file_name = Path::new(path_hint)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path_hint);
    let ext = Path::new(file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_prose_or_markup = matches!(
        ext.as_str(),
        "md" | "markdown" | "txt" | "rst" | "adoc" | "csv" | "tsv" | "log" | "xml" | "svg"
    ) || (matches!(ext.as_str(), "html" | "htm")
        && !trimmed.to_ascii_lowercase().contains("<script"));

    if is_prose_or_markup {
        if escaped_nl_count < 2 && !trimmed.ends_with("\\n") {
            return raw.to_string();
        }
        return unescape_prose_text(raw);
    }

    if escaped_nl_count < 2 && !trimmed.ends_with("\\n") && !trimmed.starts_with("#!") {
        return raw.to_string();
    }

    let hash_comments = matches!(
        ext.as_str(),
        "py" | "pyi"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "rb"
            | "pl"
            | "pm"
            | "yml"
            | "yaml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "mk"
            | "cmake"
            | "r"
            | "jl"
            | "nim"
            | "ex"
            | "exs"
            | "awk"
            | "sed"
    ) || matches!(
        file_name,
        "Makefile" | "GNUmakefile" | "makefile" | "Dockerfile" | "Containerfile" | "Justfile"
    ) || trimmed.starts_with("#!");

    let slash_comments = matches!(
        ext.as_str(),
        "rs" | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cc"
            | "cxx"
            | "go"
            | "js"
            | "mjs"
            | "cjs"
            | "jsx"
            | "ts"
            | "tsx"
            | "java"
            | "kt"
            | "kts"
            | "swift"
            | "cs"
            | "zig"
            | "php"
            | "scala"
            | "dart"
            | "groovy"
            | "v"
            | "sv"
            | "proto"
            | "jsonc"
            | "css"
            | "scss"
            | "less"
    );

    let dash_comments = matches!(ext.as_str(), "sql" | "lua" | "hs" | "elm" | "ada" | "vhdl");

    let triple_quotes = matches!(
        ext.as_str(),
        "py" | "pyi" | "toml" | "kt" | "kts" | "scala" | "groovy" | "swift" | "jl" | "ex" | "exs"
    );

    let rust_lifetimes = ext == "rs";

    unescape_code_quote_aware(
        raw,
        CodeUnescapeOpts {
            hash_comments,
            slash_comments,
            dash_comments,
            triple_quotes,
            rust_lifetimes,
        },
    )
}

fn resolve_edit_replacement(
    path_hint: &str,
    original: &str,
    old_text: &str,
    new_text: &str,
) -> Result<String> {
    let exact_count = original.matches(old_text).count();
    if exact_count > 1 {
        bail!(
            "Фрагмент old_text встречается {exact_count} раз в {path_hint}; уточните контекст, файл не изменён"
        );
    }
    if exact_count == 1 {
        let normalized_new = if !old_text.contains("\\n") {
            normalize_model_multiline_text(path_hint, new_text)
        } else {
            new_text.to_string()
        };
        return Ok(original.replacen(old_text, &normalized_new, 1));
    }

    if !old_text.contains('\n') && old_text.contains("\\n") {
        let norm_old = normalize_model_multiline_text(path_hint, old_text);
        if norm_old != old_text && !norm_old.is_empty() {
            let norm_count = original.matches(&norm_old).count();
            if norm_count > 1 {
                bail!(
                    "Фрагмент old_text встречается {norm_count} раз в {path_hint}; уточните контекст, файл не изменён"
                );
            }
            if norm_count == 1 {
                let norm_new = normalize_model_multiline_text(path_hint, new_text);
                return Ok(original.replacen(&norm_old, &norm_new, 1));
            }
        }
    }

    bail!("Фрагмент old_text не найден в {path_hint}; файл не изменён")
}

pub fn exec_write_file(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"]
        .as_str()
        .context("Для write_file требуется строковый параметр path")?;
    let raw_content = args["content"]
        .as_str()
        .context("Для write_file требуется строковый параметр content")?;
    let normalized = normalize_model_multiline_text(raw_path, raw_content);
    let content = normalized.as_str();
    if content.len() > MAX_WRITE_BYTES {
        bail!(
            "Размер записи превышает лимит ({} байт > {MAX_WRITE_BYTES} байт)",
            content.len()
        );
    }
    let before = guard
        .open_read_no_follow(raw_path)
        .ok()
        .and_then(|(mut f, _)| {
            let mut b = Vec::new();
            f.by_ref()
                .take(MAX_WRITE_BYTES as u64)
                .read_to_end(&mut b)
                .ok()?;
            String::from_utf8(b).ok()
        })
        .unwrap_or_default();
    let rel = guard.atomic_write_no_follow(raw_path, content.as_bytes())?;
    let lines = content.lines().count();
    let diff = unified_diff_preview(&rel, &before, content, 60);
    Ok(ToolExecution {
        ok: true,
        summary: format!("write_file({rel}) · {} байт, {lines} строк", content.len()),
        output: format!(
            "Файл {rel} записан ({} байт, {lines} строк).",
            content.len()
        ),
        changed_files: vec![rel],
        diff_preview: (!diff.is_empty()).then_some(diff),
    })
}

pub fn exec_edit_file(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"]
        .as_str()
        .context("Для edit_file требуется строковый параметр path")?;
    let old_text = args["old_text"]
        .as_str()
        .context("Для edit_file требуется строковый параметр old_text")?;
    let new_text = args["new_text"]
        .as_str()
        .context("Для edit_file требуется строковый параметр new_text")?;
    if old_text.is_empty() {
        bail!("old_text не может быть пустым");
    }
    let (mut file, rel) = guard.open_read_no_follow(raw_path)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take((MAX_WRITE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    drop(file);
    if bytes.len() > MAX_WRITE_BYTES {
        bail!("Файл {rel} превышает лимит правки {MAX_WRITE_BYTES} байт");
    }
    if bytes.contains(&0) {
        bail!("Бинарный файл нельзя править через edit_file: {rel}");
    }
    let original = String::from_utf8(bytes).with_context(|| format!("Файл {rel} не UTF-8"))?;
    let updated = resolve_edit_replacement(&rel, &original, old_text, new_text)?;
    if updated.len() > MAX_WRITE_BYTES {
        bail!("Итоговый файл превышает лимит записи {MAX_WRITE_BYTES} байт");
    }
    guard.atomic_write_no_follow(&rel, updated.as_bytes())?;
    let diff = unified_diff_preview(&rel, &original, &updated, 60);
    Ok(ToolExecution {
        ok: true,
        summary: format!("edit_file({rel}) · 1 замена"),
        output: format!("Файл {rel} обновлён (1 точечная замена выполнена)."),
        changed_files: vec![rel],
        diff_preview: (!diff.is_empty()).then_some(diff),
    })
}

/// Строит компактный inline unified diff между двумя UTF-8 версиями файла
/// (использует SSE2 `asm_common_prefix_len` на x86_64).
pub fn unified_diff_preview(path: &str, before: &str, after: &str, max_lines: usize) -> String {
    if before == after {
        return String::new();
    }
    let _prefix_hint = asm_accel::asm_common_prefix_len(before.as_bytes(), after.as_bytes());
    let old_lines: Vec<&str> = before.lines().collect();
    let new_lines: Vec<&str> = after.lines().collect();
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < old_lines.len()
        && suffix + prefix < new_lines.len()
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let old_end = old_lines.len().saturating_sub(suffix);
    let new_end = new_lines.len().saturating_sub(suffix);
    let ctx_start = prefix.saturating_sub(2);
    let ctx_old_end = (old_end + 2).min(old_lines.len());
    let ctx_new_end = (new_end + 2).min(new_lines.len());

    let mut out = vec![
        format!("--- a/{path}"),
        format!("+++ b/{path}"),
        format!(
            "@@ -{},{} +{},{} @@",
            ctx_start + 1,
            ctx_old_end.saturating_sub(ctx_start),
            ctx_start + 1,
            ctx_new_end.saturating_sub(ctx_start)
        ),
    ];
    for line in &old_lines[ctx_start..prefix] {
        out.push(format!(" {line}"));
    }
    for line in &old_lines[prefix..old_end] {
        out.push(format!("-{line}"));
    }
    for line in &new_lines[prefix..new_end] {
        out.push(format!("+{line}"));
    }
    for line in &old_lines[old_end..ctx_old_end] {
        out.push(format!(" {line}"));
    }
    if out.len() > max_lines {
        out.truncate(max_lines);
        out.push("… (diff обрезан)".into());
    }
    out.join("\n")
}

struct PatchHunk {
    old_start: usize,
    lines: Vec<(char, String)>,
}

struct FilePatch {
    path: String,
    hunks: Vec<PatchHunk>,
}

fn clean_patch_header_path(raw: &str) -> String {
    let head = raw.split('\t').next().unwrap_or(raw).trim();
    let stripped = head
        .strip_prefix("a/")
        .or_else(|| head.strip_prefix("b/"))
        .unwrap_or(head);
    normalize_rel(stripped)
}

fn parse_unified_patch(patch_text: &str) -> Result<Vec<FilePatch>> {
    let mut patches: Vec<FilePatch> = Vec::new();
    let mut cur_old: Option<String> = None;
    let mut cur_file: Option<FilePatch> = None;
    let mut cur_hunk: Option<PatchHunk> = None;

    for raw_line in patch_text.lines() {
        if let Some(rest) = raw_line.strip_prefix("--- ") {
            if let Some(h) = cur_hunk.take()
                && let Some(f) = cur_file.as_mut()
            {
                f.hunks.push(h);
            }
            if let Some(f) = cur_file.take() {
                patches.push(f);
            }
            cur_old = Some(clean_patch_header_path(rest));
            continue;
        }
        if let Some(rest) = raw_line.strip_prefix("+++ ") {
            let new_p = clean_patch_header_path(rest);
            let target = if new_p == "/dev/null" || new_p == "dev/null" {
                cur_old.take().unwrap_or_default()
            } else {
                cur_old = None;
                new_p
            };
            if target.is_empty() {
                bail!("Патч содержит пустой путь файла");
            }
            cur_file = Some(FilePatch {
                path: target,
                hunks: Vec::new(),
            });
            continue;
        }
        if raw_line.starts_with("@@ ") {
            if let Some(h) = cur_hunk.take()
                && let Some(f) = cur_file.as_mut()
            {
                f.hunks.push(h);
            }
            let header = raw_line.trim_start_matches("@@ ").trim();
            let old_range = header
                .split_whitespace()
                .next()
                .and_then(|s| s.strip_prefix('-'))
                .context("Некорректный заголовок hunk @@")?;
            let old_start: usize = old_range
                .split(',')
                .next()
                .unwrap_or("1")
                .parse()
                .context("Некорректный номер строки hunk")?;
            cur_hunk = Some(PatchHunk {
                old_start,
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(h) = cur_hunk.as_mut() {
            if let Some(first) = raw_line.chars().next()
                && matches!(first, ' ' | '-' | '+')
            {
                h.lines.push((first, raw_line[1..].to_string()));
            } else if raw_line.starts_with("\\ No newline at end of file") {
                continue;
            } else if raw_line.is_empty() {
                h.lines.push((' ', String::new()));
            } else {
                bail!("Некорректная строка в hunk патча: {raw_line}");
            }
        }
    }
    if let Some(h) = cur_hunk.take()
        && let Some(f) = cur_file.as_mut()
    {
        f.hunks.push(h);
    }
    if let Some(f) = cur_file.take() {
        patches.push(f);
    }
    if patches.is_empty() || patches.iter().all(|p| p.hunks.is_empty()) {
        bail!("Патч не содержит валидных секций ---/+++ и @@");
    }
    Ok(patches)
}

fn apply_hunks_to_text(path: &str, original: &str, hunks: &[PatchHunk]) -> Result<String> {
    let mut lines: Vec<String> = original.lines().map(str::to_string).collect();
    let had_trailing_nl = original.ends_with('\n') || !original.is_empty();
    let mut delta: isize = 0;

    for (h_idx, hunk) in hunks.iter().enumerate() {
        let old_seq: Vec<&str> = hunk
            .lines
            .iter()
            .filter(|(op, _)| *op == ' ' || *op == '-')
            .map(|(_, s)| s.as_str())
            .collect();
        let new_seq: Vec<String> = hunk
            .lines
            .iter()
            .filter(|(op, _)| *op == ' ' || *op == '+')
            .map(|(_, s)| s.clone())
            .collect();

        if old_seq.is_empty() {
            let pos = hunk
                .old_start
                .saturating_sub(1)
                .saturating_add_signed(delta)
                .min(lines.len());
            lines.splice(pos..pos, new_seq);
            delta += hunk.lines.iter().filter(|(op, _)| *op == '+').count() as isize;
            continue;
        }

        let approx = hunk
            .old_start
            .saturating_sub(1)
            .saturating_add_signed(delta)
            .min(lines.len());
        let match_at = |idx: usize| -> bool {
            idx + old_seq.len() <= lines.len()
                && lines[idx..idx + old_seq.len()]
                    .iter()
                    .map(String::as_str)
                    .eq(old_seq.iter().copied())
        };
        let found = if match_at(approx) {
            Some(approx)
        } else {
            let lo = approx.saturating_sub(25);
            let hi = (approx + 25).min(lines.len());
            (lo..=hi).find(|&i| match_at(i))
        };
        let Some(pos) = found else {
            bail!(
                "Hunk #{} не совпадает с текущим содержимым {path} (около строки {})",
                h_idx + 1,
                hunk.old_start
            );
        };
        let removed = old_seq.len() as isize;
        let inserted = new_seq.len() as isize;
        lines.splice(pos..pos + old_seq.len(), new_seq);
        delta += inserted - removed;
    }

    let mut out = lines.join("\n");
    if had_trailing_nl && !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if out.len() > MAX_WRITE_BYTES {
        bail!("Файл {path} после патча превышает лимит {MAX_WRITE_BYTES} байт");
    }
    Ok(out)
}

/// Безопасно применяет unified diff патч к файлам внутри workspace (включая проверку
/// `owned_paths`, `openat(O_NOFOLLOW)` и предвалидацию всех hunk до записи).
pub fn exec_apply_patch(
    guard: &WorkspaceGuard,
    args: &Value,
    owned_paths: Option<&[String]>,
) -> Result<ToolExecution> {
    let raw_patch_text = args["patch"]
        .as_str()
        .context("Для apply_patch требуется строковый параметр patch")?;
    let normalized_patch = normalize_model_multiline_text("unified.patch", raw_patch_text);
    let file_patches = parse_unified_patch(&normalized_patch)?;

    // Этап 1: проверка всех путей, прав владения и всех hunk до записи любого файла.
    let mut staged: Vec<(String, String, String)> = Vec::new();
    for fp in &file_patches {
        if let Some(owned) = owned_paths
            && !owned.iter().any(|o| is_path_owned(o, &fp.path))
        {
            bail!(
                "apply_patch отклонён: путь «{}» вне owned_paths подзадачи",
                fp.path
            );
        }
        let (rel, original) = match guard.open_read_no_follow(&fp.path) {
            Ok((mut f, rel)) => {
                let mut bytes = Vec::new();
                f.by_ref()
                    .take((MAX_WRITE_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_WRITE_BYTES {
                    bail!("Файл {rel} превышает лимит {MAX_WRITE_BYTES} байт");
                }
                if bytes.contains(&0) {
                    bail!("Бинарный файл нельзя патчить: {rel}");
                }
                let txt =
                    String::from_utf8(bytes).with_context(|| format!("Файл {rel} не UTF-8"))?;
                (rel, txt)
            }
            Err(_) => {
                let is_pure_addition = fp
                    .hunks
                    .iter()
                    .all(|h| h.lines.iter().all(|(op, _)| *op == '+'));
                if !is_pure_addition {
                    let _ = guard.open_read_no_follow(&fp.path)?;
                }
                (fp.path.clone(), String::new())
            }
        };
        let updated = apply_hunks_to_text(&rel, &original, &fp.hunks)?;
        staged.push((rel, original, updated));
    }

    // Этап 2: атомарная запись через openat(O_NOFOLLOW) + renameat.
    let mut changed = Vec::new();
    let mut diffs = Vec::new();
    for (rel, original, updated) in staged {
        let written_rel = guard.atomic_write_no_follow(&rel, updated.as_bytes())?;
        let diff = unified_diff_preview(&written_rel, &original, &updated, 50);
        if !diff.is_empty() {
            diffs.push(diff);
        }
        changed.push(written_rel);
    }

    Ok(ToolExecution {
        ok: true,
        summary: format!(
            "apply_patch → файлов: {} ({})",
            changed.len(),
            changed.join(", ")
        ),
        output: format!("Патч применён к файлам: {}.", changed.join(", ")),
        changed_files: changed,
        diff_preview: (!diffs.is_empty()).then(|| diffs.join("\n")),
    })
}

/// Показывает доступные локальные навыки (`SKILL.md`) в `.kaic/skills` workspace и системных каталогах.
pub fn exec_list_skills(guard: &WorkspaceGuard) -> Result<ToolExecution> {
    let mut entries = Vec::new();
    for s in super::builtin_skills::BUILTIN_SKILLS {
        entries.push(format!("[kaic-builtin] {} — {}", s.id, s.description));
    }
    if let Ok((ws_skills_dir, _)) = guard.resolve_existing(".kaic/skills")
        && ws_skills_dir.is_dir()
        && let Ok(rd) = fs::read_dir(&ws_skills_dir)
    {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let rel_candidate = if entry.path().is_dir() {
                format!(".kaic/skills/{name}/SKILL.md")
            } else if name.ends_with(".md") {
                format!(".kaic/skills/{name}")
            } else {
                continue;
            };
            if guard.open_read_no_follow(&rel_candidate).is_ok() {
                entries.push(format!("[workspace] {name}"));
            }
        }
    }
    for s in crate::desktop::skills::discover() {
        entries.push(format!("[{}] {} — {}", s.source, s.id, s.description));
    }
    let count = entries.len();
    let output = if entries.is_empty() {
        "Локальные навыки (SKILL.md) не найдены.".into()
    } else {
        entries.join("\n")
    };
    Ok(ToolExecution {
        ok: true,
        summary: format!("list_skills → {count}"),
        output,
        changed_files: vec![],
        diff_preview: None,
    })
}

/// Читает содержимое `SKILL.md` из `.kaic/skills` workspace (через `WorkspaceGuard`) или глобального реестра.
pub fn exec_read_skill(guard: &WorkspaceGuard, args: &Value) -> Result<ToolExecution> {
    let id = args["id"]
        .as_str()
        .context("Для read_skill требуется строковый параметр id")?
        .trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") {
        bail!("Некорректный идентификатор навыка: {id}");
    }
    if let Some(builtin) = super::builtin_skills::find_builtin_skill(id) {
        return Ok(ToolExecution {
            ok: true,
            summary: format!("read_skill({id}) · kaic-builtin"),
            output: builtin.content.to_string(),
            changed_files: vec![],
            diff_preview: None,
        });
    }
    for rel in [
        format!(".kaic/skills/{id}/SKILL.md"),
        format!(".kaic/skills/{id}.md"),
    ] {
        if let Ok((mut f, checked_rel)) = guard.open_read_no_follow(&rel) {
            let mut text = String::new();
            f.by_ref()
                .take(MAX_READ_BYTES as u64)
                .read_to_string(&mut text)?;
            return Ok(ToolExecution {
                ok: true,
                summary: format!("read_skill({id}) · workspace"),
                output: format!("# {checked_rel}\n{text}"),
                changed_files: vec![],
                diff_preview: None,
            });
        }
    }
    let val = crate::desktop::skills::read_json(id)?;
    let content = val["content"].as_str().unwrap_or("");
    Ok(ToolExecution {
        ok: true,
        summary: format!(
            "read_skill({id}) · {}",
            val["source"].as_str().unwrap_or("local")
        ),
        output: content.to_string(),
        changed_files: vec![],
        diff_preview: None,
    })
}

/// Запускает локальную команду проверки/сборки в собственной группе процессов (`setpgid(0, 0)`).
///
/// ОГРАНИЧЕНИЯ:
/// 1. Это НЕ OS-sandbox: команды класса `UserCodeExecution` (`cargo`, `make`, `pytest`, `npm`, `unittest`)
///    исполняются с правами текущего пользователя.
/// 2. Завершение по отмене/таймауту использует `kill(-pgid, SIGKILL)`, что гарантированно завершает
///    дочерний процесс и всех потомков в той же группе процессов, но НЕ покрывает потомков,
///    которые явно отделились в новую сессию (`setsid()` / `start_new_session=True`).
///    Для перехвата отделившихся демонов требуется cgroup v2 (`cgroup.kill`) или PID-namespace.
pub fn exec_run_check(
    guard: &WorkspaceGuard,
    program: &str,
    args: &[String],
    cancel: &Cancel,
) -> Result<ToolExecution> {
    let validated = guard.validate_command(program, args)?;
    let mut cmd = Command::new(&validated.program);
    cmd.args(&validated.args)
        .current_dir(guard.root())
        .env_clear()
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONNOUSERSITE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in [
        "PATH",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "TERM",
        "LANG",
        "LC_ALL",
    ] {
        if let Some(val) = std::env::var_os(var) {
            cmd.env(var, val);
        }
    }
    // Собственная группа процессов (pgid = pid) + PR_SET_PDEATHSIG, чтобы отмена
    // мгновенно завершала и дочерний процесс, и все его подпроцессы-внуки.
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
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Не удалось запустить проверку «{}»", validated.program))?;
    let pgid = child.id() as libc::pid_t;
    let stdout = child.stdout.take().context("Нет stdout проверки")?;
    let stderr = child.stderr.take().context("Нет stderr проверки")?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take(MAX_COMMAND_OUTPUT_BYTES as u64)
            .read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr
            .take(MAX_COMMAND_OUTPUT_BYTES as u64)
            .read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        if cancel.is_cancelled() {
            kill_process_group(pgid, &mut child);
            // Не ждём бесконечно EOF на stdout/stderr: отделившийся через setsid() потомок
            // мог унаследовать pipe fd и заблокировать join() на минуты.
            drop(out_reader);
            drop(err_reader);
            bail!(
                "Выполнение проверки остановлено пользователем; группа дочерних процессов завершена (потомки в новой сессии setsid() не покрываются kill(-pgid))"
            );
        }
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > Duration::from_secs(COMMAND_TIMEOUT_SECS) {
            kill_process_group(pgid, &mut child);
            drop(out_reader);
            drop(err_reader);
            bail!(
                "Проверка «{}» превысила таймаут {} с и была остановлена",
                validated.program,
                COMMAND_TIMEOUT_SECS
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let out_bytes = out_reader.join().unwrap_or_default();
    let err_bytes = err_reader.join().unwrap_or_default();
    let stdout_text = String::from_utf8_lossy(&out_bytes);
    let stderr_text = String::from_utf8_lossy(&err_bytes);
    let code = status.code().unwrap_or(-1);
    let mut combined = format!("exit_code={code}\n");
    if !stdout_text.trim().is_empty() {
        combined.push_str("stdout:\n");
        combined.push_str(stdout_text.trim_end());
        combined.push('\n');
    }
    if !stderr_text.trim().is_empty() {
        combined.push_str("stderr:\n");
        combined.push_str(stderr_text.trim_end());
        combined.push('\n');
    }
    let ok = status.success();
    let cmdline = if validated.args.is_empty() {
        validated.program.clone()
    } else {
        format!("{} {}", validated.program, validated.args.join(" "))
    };
    Ok(ToolExecution {
        ok,
        summary: format!(
            "run_check({cmdline}) → {}",
            if ok {
                format!("OK (exit {code})")
            } else {
                format!("ошибка (exit {code})")
            }
        ),
        output: combined,
        changed_files: vec![],
        diff_preview: None,
    })
}

pub(super) fn os_input_steps(args: &Value) -> Result<&[Value]> {
    let steps = if args["action"].as_str() == Some("batch") {
        let steps = args["steps"]
            .as_array()
            .context("Для batch требуется массив steps")?;
        if !(1..=32).contains(&steps.len()) {
            bail!("В batch должно быть от 1 до 32 действий");
        }
        steps.as_slice()
    } else {
        std::slice::from_ref(args)
    };
    for (index, step) in steps.iter().enumerate() {
        validate_os_input_step(step)
            .with_context(|| format!("Шаг os_input {}: неверные аргументы", index + 1))?;
    }
    Ok(steps)
}

fn validate_os_input_step(step: &Value) -> Result<()> {
    let action = step["action"]
        .as_str()
        .context("Требуется параметр action")?;
    let string = |name: &str| -> Result<&str> {
        step[name]
            .as_str()
            .with_context(|| format!("Требуется строковый параметр {name}"))
    };
    if let Some(seat) = step.get("seat_id")
        && !seat
            .as_str()
            .is_some_and(|id| !id.trim().is_empty() && !id.chars().any(char::is_control))
    {
        bail!("seat_id должен быть непустой строкой без управляющих символов");
    }
    for name in ["dx", "dy", "delta"] {
        if let Some(value) = step.get(name)
            && !value.is_i64()
        {
            bail!("{name} должен быть целым числом в диапазоне i64");
        }
    }
    for name in ["ms", "wait_ms"] {
        if let Some(value) = step.get(name)
            && !value.is_u64()
        {
            bail!("{name} должен быть неотрицательным целым числом");
        }
    }
    if let Some(grid) = step.get("grid")
        && !grid.is_boolean()
    {
        bail!("grid должен быть логическим значением");
    }
    match action {
        "batch" => bail!("Вложенный batch запрещён"),
        "move_to" | "click_at" => {
            for axis in ["x", "y"] {
                if step[axis].as_u64().is_none_or(|n| n > i32::MAX as u64) {
                    bail!("{axis} должен быть неотрицательной координатой в диапазоне i32");
                }
            }
        }
        "screenshot" => {
            if let Some(region) = step.get("region")
                && !region.as_array().is_some_and(|values| {
                    values.len() == 4
                        && values.iter().enumerate().all(|(i, v)| {
                            v.as_u64()
                                .is_some_and(|n| n <= u32::MAX as u64 && (i < 2 || n > 0))
                        })
                })
            {
                bail!(
                    "region должен содержать четыре целых числа [x, y, width, height] с положительным размером"
                );
            }
        }
        "type_text" => {
            string("text")?;
        }
        "focus_window" | "launch_app" => {
            let name = if action == "launch_app" {
                "program"
            } else {
                "window_id"
            };
            let value = string(name)?;
            if value.trim().is_empty() || value.chars().any(char::is_control) {
                bail!("{name} должен быть непустым и без управляющих символов");
            }
            if action == "launch_app"
                && let Some(args) = step.get("args")
                && !args.as_array().is_some_and(|values| {
                    values
                        .iter()
                        .all(|value| value.as_str().is_some_and(|arg| !arg.contains('\0')))
                })
            {
                bail!("args должен быть массивом строк без NUL");
            }
        }
        "key_combo" => {
            if !step["keys"].as_array().is_some_and(|keys| {
                (1..=16).contains(&keys.len())
                    && keys.iter().all(|v| {
                        v.as_str()
                            .is_some_and(|key| super::uinput_linux::validate_key_name(key))
                    })
            }) {
                bail!("keys должен содержать от 1 до 16 известных клавиш");
            }
        }
        "move_rel" | "click" | "scroll" | "clone_seat" | "list_windows" | "sleep" => {}
        other => bail!("Неизвестное действие os_input: «{other}»"),
    }
    if matches!(action, "click" | "click_at") && step.get("button").is_some() {
        super::uinput_linux::MouseButton::parse(string("button")?)?;
    }
    Ok(())
}

pub fn exec_os_input(
    pool: &mut super::uinput_linux::LinuxSeatPool,
    args: &Value,
    cancel: &Cancel,
) -> Result<ToolExecution> {
    exec_os_input_for_seat(pool, args, os_input_steps(args)?, "seat-1", cancel)
}

pub(super) fn exec_os_input_for_seat(
    pool: &mut super::uinput_linux::LinuxSeatPool,
    args: &Value,
    steps: &[Value],
    default_seat: &str,
    cancel: &Cancel,
) -> Result<ToolExecution> {
    let default_seat = args["seat_id"].as_str().unwrap_or(default_seat);
    let result = if args["action"].as_str() == Some("batch") {
        (|| {
            let mut log = Vec::with_capacity(steps.len());
            for (index, step) in steps.iter().enumerate() {
                let outcome =
                    exec_os_input_step(pool, step, default_seat, cancel).with_context(|| {
                        format!(
                            "batch: после {index} выполненных действий шаг {} завершился ошибкой",
                            index + 1
                        )
                    })?;
                log.push(format!("{}. {}", index + 1, outcome.output));
            }
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(batch · {} шагов)", log.len()),
                output: log.join("\n"),
                changed_files: vec![],
                diff_preview: None,
            })
        })()
    } else {
        exec_os_input_step(pool, args, default_seat, cancel)
    };
    if cancel.is_cancelled() {
        pool.clear();
        bail!("Динамическое действие остановлено пользователем");
    }
    result
}

fn exec_os_input_step(
    pool: &mut super::uinput_linux::LinuxSeatPool,
    args: &Value,
    default_seat: &str,
    cancel: &Cancel,
) -> Result<ToolExecution> {
    if cancel.is_cancelled() {
        bail!("Динамическое действие остановлено пользователем");
    }
    let action = args["action"]
        .as_str()
        .context("Для os_input требуется строковый параметр action")?;
    let seat_id = args["seat_id"].as_str().unwrap_or(default_seat);
    match action {
        "screenshot" => {
            let region = args["region"].as_array().and_then(|arr| {
                if arr.len() == 4 {
                    Some([
                        arr[0].as_u64()? as u32,
                        arr[1].as_u64()? as u32,
                        arr[2].as_u64()? as u32,
                        arr[3].as_u64()? as u32,
                    ])
                } else {
                    None
                }
            });
            let draw_grid = args["grid"].as_bool().unwrap_or(true);
            let cap =
                super::vision::capture_annotated_screen_with_cancel(region, draw_grid, cancel)?;
            pool.register_screenshot(cap.path.clone());
            Ok(ToolExecution {
                ok: true,
                summary: format!(
                    "os_input(screenshot {}x{}, grid={}px)",
                    cap.capture_w, cap.capture_h, cap.grid_step
                ),
                output: format!(
                    "{}\nИспользуй координаты сетки x∈[{},{}), y∈[{},{}) для точных кликов move_to / click_at.",
                    cap.context_summary,
                    cap.origin_x,
                    cap.origin_x + cap.capture_w,
                    cap.origin_y,
                    cap.origin_y + cap.capture_h,
                ),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "move_to" => {
            let x = args["x"]
                .as_i64()
                .context("Для action=move_to требуется целочисленный x")?
                as i32;
            let y = args["y"]
                .as_i64()
                .context("Для action=move_to требуется целочисленный y")?
                as i32;
            let abs = pool.get_or_create_abs()?;
            abs.move_to(x, y)?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(move_to {x}, {y})"),
                output: format!("Курсор наведён в точку ({x}, {y}) через /dev/uinput EV_ABS."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "click_at" => {
            let x = args["x"]
                .as_i64()
                .context("Для action=click_at требуется целочисленный x")?
                as i32;
            let y = args["y"]
                .as_i64()
                .context("Для action=click_at требуется целочисленный y")?
                as i32;
            let btn_name = args["button"].as_str().unwrap_or("left");
            let btn = super::uinput_linux::MouseButton::parse(btn_name)?;
            let abs = pool.get_or_create_abs()?;
            abs.click_at(x, y, btn)?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(click_at {x}, {y} {btn_name})"),
                output: format!("Клик {btn_name} в точке ({x}, {y}) через /dev/uinput EV_ABS."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "launch_app" => {
            let program = args["program"]
                .as_str()
                .context("Для action=launch_app требуется параметр program")?;
            let app_args: Vec<String> = args["args"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let wait_title = args["wait_title"].as_str();
            let wait_ms = args["wait_ms"].as_u64().unwrap_or(6000);
            let msg = super::uinput_linux::launch_app_detached(
                program,
                &app_args,
                wait_title,
                wait_ms,
                || cancel.is_cancelled(),
            )?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(launch_app {program})"),
                output: msg,
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "sleep" => {
            let ms = args["ms"].as_u64().unwrap_or(200).min(10_000);
            let deadline = std::time::Instant::now() + Duration::from_millis(ms);
            while std::time::Instant::now() < deadline {
                if cancel.is_cancelled() {
                    bail!("Ожидание прервано пользователем (Esc)");
                }
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                std::thread::sleep(rem.min(Duration::from_millis(25)));
            }
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(sleep {ms}мс)"),
                output: format!("Пауза {ms} мс завершена."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "clone_seat" => {
            pool.get_or_clone(seat_id)?;
            let seats = pool.active_seats();
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(clone_seat {seat_id})"),
                output: format!(
                    "Создан нативный клон курсора и клавиатуры «{seat_id}» через /dev/uinput. Активные места: {}",
                    seats.join(", ")
                ),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "list_windows" => {
            let windows = super::uinput_linux::list_compositor_windows()?;
            Ok(ToolExecution {
                ok: true,
                summary: "os_input(list_windows)".into(),
                output: windows,
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "focus_window" => {
            let wid = args["window_id"]
                .as_str()
                .context("Для action=focus_window требуется параметр window_id")?;
            let msg = super::uinput_linux::focus_compositor_window(wid)?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(focus_window {wid})"),
                output: msg,
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "move_rel" => {
            let dev = pool.get_or_clone(seat_id)?;
            let dx = args["dx"].as_i64().unwrap_or(0).clamp(-4000, 4000) as i32;
            let dy = args["dy"].as_i64().unwrap_or(0).clamp(-4000, 4000) as i32;
            dev.move_rel(dx, dy)?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(move_rel {dx}, {dy})"),
                output: format!("Курсор [{seat_id}] перемещён на ({dx}, {dy}) через /dev/uinput."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "click" => {
            let dev = pool.get_or_clone(seat_id)?;
            let btn_name = args["button"].as_str().unwrap_or("left");
            let btn = super::uinput_linux::MouseButton::parse(btn_name)?;
            dev.click(btn)?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(click {btn_name})"),
                output: format!("Нажата кнопка мыши {btn_name} [{seat_id}] через /dev/uinput."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "scroll" => {
            let dev = pool.get_or_clone(seat_id)?;
            let delta = args["delta"].as_i64().unwrap_or(0).clamp(-50, 50) as i32;
            dev.scroll(delta)?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(scroll {delta})"),
                output: format!("Прокрутка колеса [{seat_id}] на {delta} через /dev/uinput."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "type_text" => {
            let dev = pool.get_or_clone(seat_id)?;
            let text = args["text"]
                .as_str()
                .context("Для action=type_text требуется параметр text")?;
            let count = dev.type_text(text, || cancel.is_cancelled())?;
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(type_text {count} симв.)"),
                output: format!("Напечатано с виртуальной клавиатуры [{seat_id}]: {count} симв."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        "key_combo" => {
            let dev = pool.get_or_clone(seat_id)?;
            let keys: Vec<String> = args["keys"]
                .as_array()
                .context("Для action=key_combo требуется массив keys")?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            dev.press_combo(&keys)?;
            let combo = keys.join("+");
            Ok(ToolExecution {
                ok: true,
                summary: format!("os_input(key_combo {combo})"),
                output: format!("Нажата комбинация [{seat_id}] {combo} через /dev/uinput."),
                changed_files: vec![],
                diff_preview: None,
            })
        }
        other => bail!("Неизвестное действие os_input: «{other}»"),
    }
}

pub fn kill_process_group(pgid: libc::pid_t, child: &mut std::process::Child) {
    if pgid > 0 {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

// ---------------------------------------------------------------------------
// Режимы без ограничений (AgentPolicy::FullAccess + ExecPolicy::Unrestricted)
// ---------------------------------------------------------------------------

fn resolve_full_access_path(root: &Path, raw: &str) -> Result<(std::path::PathBuf, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        bail!("Путь пуст или содержит символ NUL");
    }
    let p = Path::new(trimmed);
    let full = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let label = full
        .strip_prefix(root)
        .ok()
        .and_then(|r| r.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| full.display().to_string());
    Ok((full, label))
}

pub fn exec_list_files_unrestricted(root: &Path, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"].as_str().unwrap_or(".");
    let max_entries = args["max_entries"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
    let (dir, label) = resolve_full_access_path(root, raw_path)?;
    if !dir.is_dir() {
        bail!("Путь не является каталогом: {}", dir.display());
    }
    let mut entries = Vec::new();
    for e in fs::read_dir(&dir)?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let is_dir = e.path().is_dir();
        entries.push(if is_dir { format!("{name}/") } else { name });
        if entries.len() >= max_entries {
            break;
        }
    }
    entries.sort();
    Ok(ToolExecution {
        ok: true,
        summary: format!("list_files({label}) → {} элементов", entries.len()),
        output: entries.join("\n"),
        changed_files: vec![],
        diff_preview: None,
    })
}

pub fn exec_read_file_unrestricted(root: &Path, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"]
        .as_str()
        .context("Для read_file требуется строковый параметр path")?;
    let (full, label) = resolve_full_access_path(root, raw_path)?;
    let bytes =
        fs::read(&full).with_context(|| format!("Не удалось прочитать файл {}", full.display()))?;
    let slice = &bytes[..bytes.len().min(MAX_READ_BYTES * 4)];
    let text = String::from_utf8_lossy(slice);
    let all_lines: Vec<&str> = text.lines().collect();
    let total = all_lines.len();
    let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
    let end = args["end_line"]
        .as_u64()
        .map(|v| v as usize)
        .unwrap_or(total.max(1))
        .min(total);
    let mut out = String::new();
    if total > 0 && start <= end {
        for (i, line) in all_lines[start - 1..end].iter().enumerate() {
            out.push_str(&format!("{:>4} | {}\n", start + i, line));
        }
    }
    Ok(ToolExecution {
        ok: true,
        summary: format!("read_file({label}) · {total} строк"),
        output: out,
        changed_files: vec![],
        diff_preview: None,
    })
}

pub fn exec_write_file_unrestricted(root: &Path, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"]
        .as_str()
        .context("Для write_file требуется строковый параметр path")?;
    let raw_content = args["content"]
        .as_str()
        .context("Для write_file требуется строковый параметр content")?;
    let normalized = normalize_model_multiline_text(raw_path, raw_content);
    let content = normalized.as_str();
    let (full, label) = resolve_full_access_path(root, raw_path)?;
    let before = fs::read_to_string(&full).unwrap_or_default();
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&full, content.as_bytes())
        .with_context(|| format!("Не удалось записать файл {}", full.display()))?;
    let lines = content.lines().count();
    let diff = unified_diff_preview(&label, &before, content, 60);
    Ok(ToolExecution {
        ok: true,
        summary: format!(
            "write_file({label}) · {} байт, {lines} строк",
            content.len()
        ),
        output: format!(
            "Файл {label} записан ({} байт, {lines} строк).",
            content.len()
        ),
        changed_files: vec![label],
        diff_preview: (!diff.is_empty()).then_some(diff),
    })
}

pub fn exec_edit_file_unrestricted(root: &Path, args: &Value) -> Result<ToolExecution> {
    let raw_path = args["path"]
        .as_str()
        .context("Для edit_file требуется строковый параметр path")?;
    let old_text = args["old_text"]
        .as_str()
        .context("Для edit_file требуется строковый параметр old_text")?;
    let new_text = args["new_text"]
        .as_str()
        .context("Для edit_file требуется строковый параметр new_text")?;
    if old_text.is_empty() {
        bail!("old_text не может быть пустым");
    }
    let (full, label) = resolve_full_access_path(root, raw_path)?;
    let original = fs::read_to_string(&full)
        .with_context(|| format!("Не удалось прочитать файл {}", full.display()))?;
    let updated = resolve_edit_replacement(&label, &original, old_text, new_text)?;
    fs::write(&full, updated.as_bytes())?;
    let diff = unified_diff_preview(&label, &original, &updated, 60);
    Ok(ToolExecution {
        ok: true,
        summary: format!("edit_file({label}) · замена применена"),
        output: format!("Файл {label} обновлён."),
        changed_files: vec![label],
        diff_preview: (!diff.is_empty()).then_some(diff),
    })
}

/// Запускает любую команду/бинарник/шелл в режиме `ExecPolicy::Unrestricted`
/// с сохранением управления группой процессов (`setpgid(0, 0)`) для мгновенной остановки по Esc.
pub fn exec_run_unrestricted(
    root: &Path,
    program: &str,
    args: &[String],
    cancel: &Cancel,
) -> Result<ToolExecution> {
    let prog = program.trim();
    if prog.is_empty() || prog.contains('\0') {
        bail!("Пустое имя программы");
    }
    let resolved_prog = if prog.starts_with("./") || prog.starts_with("../") {
        root.join(prog).display().to_string()
    } else {
        prog.to_string()
    };
    let mut cmd = Command::new(&resolved_prog);
    cmd.args(args)
        .current_dir(root)
        .stdin(Stdio::null())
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
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Не удалось запустить команду «{prog}»"))?;
    let pgid = child.id() as libc::pid_t;
    let stdout = child.stdout.take().context("Нет stdout команды")?;
    let stderr = child.stderr.take().context("Нет stderr команды")?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout
            .take((MAX_COMMAND_OUTPUT_BYTES * 4) as u64)
            .read_to_end(&mut buf);
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr
            .take((MAX_COMMAND_OUTPUT_BYTES * 4) as u64)
            .read_to_end(&mut buf);
        buf
    });

    let status = loop {
        if cancel.is_cancelled() {
            kill_process_group(pgid, &mut child);
            drop(out_reader);
            drop(err_reader);
            bail!("Выполнение команды остановлено пользователем (Esc)");
        }
        if let Some(st) = child.try_wait()? {
            break st;
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let out_bytes = out_reader.join().unwrap_or_default();
    let err_bytes = err_reader.join().unwrap_or_default();
    let stdout_text = String::from_utf8_lossy(&out_bytes);
    let stderr_text = String::from_utf8_lossy(&err_bytes);
    let code = status.code().unwrap_or(-1);
    let mut combined = format!("exit_code={code}\n");
    if !stdout_text.trim().is_empty() {
        combined.push_str("stdout:\n");
        combined.push_str(stdout_text.trim_end());
        combined.push('\n');
    }
    if !stderr_text.trim().is_empty() {
        combined.push_str("stderr:\n");
        combined.push_str(stderr_text.trim_end());
        combined.push('\n');
    }
    let ok = status.success();
    let cmdline = if args.is_empty() {
        prog.to_string()
    } else {
        format!("{prog} {}", args.join(" "))
    };
    Ok(ToolExecution {
        ok,
        summary: format!(
            "run_check({cmdline}) → {}",
            if ok {
                format!("OK (exit {code})")
            } else {
                format!("ошибка (exit {code})")
            }
        ),
        output: combined,
        changed_files: vec![],
        diff_preview: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dynamic_batches_preflight_every_step() {
        let invalid = json!({
            "action": "batch",
            "steps": [{"action": "sleep", "ms": 0}, {"action": "click_at", "x": 4294967296_u64, "y": 0}]
        });
        let error = os_input_steps(&invalid).unwrap_err();
        assert!(format!("{error:#}").contains("Шаг os_input 2"));
        assert!(
            os_input_steps(
                &json!({"action": "batch", "steps": vec![json!({"action":"sleep"}); 33]})
            )
            .is_err()
        );
        assert!(
            os_input_steps(&json!({"action": "batch", "steps": [{"action": "batch"}]})).is_err()
        );
    }

    #[test]
    fn unescapes_granite_double_escaped_python_without_breaking_strings_or_comments() {
        let raw = concat!(
            r"#!/usr/bin/env python3\n\nimport requests\nimport re\n\n",
            r"# Don't include <img> tags\n",
            r"def clean(line):\n",
            r#"    """Strip tags\n    safely."""\n"#,
            r"    line = re.sub(r'<img.*?>.*?</img>', '', line)\n",
            r"    return line + '\n'\n",
        );
        let out = normalize_model_multiline_text("download_wikipedia_no_images.py", raw);
        assert!(out.starts_with("#!/usr/bin/env python3\n\nimport requests\nimport re\n\n"));
        assert!(out.contains("# Don't include <img> tags\ndef clean(line):\n"));
        assert!(out.contains("\"\"\"Strip tags\n    safely.\"\"\"\n"));
        assert!(out.contains("    line = re.sub(r'<img.*?>.*?</img>', '', line)\n"));
        // Экранированный '\n' внутри одинарных кавычек обязан остаться литералом '\n'!
        assert!(out.contains("    return line + '\\n'\n"));
        assert_eq!(out.lines().count(), 11);
    }

    #[test]
    fn preserves_c_string_escapes_and_windows_paths_while_splitting_lines() {
        let raw = r#"#include <stdio.h>\n// User's path check\nint main(void) {\n    const char *p = "C:\\new_folder\\test";\n    printf("KAIC: %d\n", 42);\n    return 0;\n}\n"#;
        let out = normalize_model_multiline_text("main.c", raw);
        let expected = "#include <stdio.h>\n// User's path check\nint main(void) {\n    const char *p = \"C:\\\\new_folder\\\\test\";\n    printf(\"KAIC: %d\\n\", 42);\n    return 0;\n}\n";
        assert_eq!(out, expected);
    }

    #[test]
    fn handles_rust_lifetimes_and_makefile_tabs_and_leaves_normal_multiline_untouched() {
        let rust_raw =
            r#"pub fn first<'a>(s: &'a str) -> &'static str {\n    let _ = s;\n    "ok\n"\n}\n"#;
        let rust_out = normalize_model_multiline_text("lib.rs", rust_raw);
        assert_eq!(
            rust_out,
            "pub fn first<'a>(s: &'a str) -> &'static str {\n    let _ = s;\n    \"ok\\n\"\n}\n"
        );

        let mk_raw = r".PHONY: run\n\nrun: smoke\n\t./smoke\n";
        let mk_out = normalize_model_multiline_text("Makefile", mk_raw);
        assert_eq!(mk_out, ".PHONY: run\n\nrun: smoke\n\t./smoke\n");

        // Уже многострочный файл возвращается 100% без изменений
        let already_multiline = "fn a() {\n    println!(\"x\\\\ny\");\n}\n";
        assert_eq!(
            normalize_model_multiline_text("main.rs", already_multiline),
            already_multiline
        );

        // Настоящий однострочный вызов с \n только внутри кавычек остаётся однострочным
        let single_line_printf = r#"printf("hello\nworld\n");"#;
        assert_eq!(
            normalize_model_multiline_text("one.c", single_line_printf),
            single_line_printf
        );
    }

    #[test]
    fn write_edit_and_patch_normalize_double_escaped_payloads_end_to_end() {
        let dir = std::env::temp_dir().join(format!(
            "kaic_tools_unescape_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();

        let w = exec_write_file_unrestricted(
            &dir,
            &json!({
                "path": "script.py",
                "content": r"#!/usr/bin/env python3\n\ndef greet():\n    print('hi\n')\n"
            }),
        )
        .unwrap();
        assert!(w.summary.contains("4 строк"), "summary={}", w.summary);
        let disk = fs::read_to_string(dir.join("script.py")).unwrap();
        assert_eq!(
            disk,
            "#!/usr/bin/env python3\n\ndef greet():\n    print('hi\\n')\n"
        );

        exec_edit_file_unrestricted(
            &dir,
            &json!({
                "path": "script.py",
                "old_text": r"def greet():\n    print('hi\n')",
                "new_text": r"def greet():\n    print('kaic\n')\n    return True"
            }),
        )
        .unwrap();
        let edited = fs::read_to_string(dir.join("script.py")).unwrap();
        assert_eq!(
            edited,
            "#!/usr/bin/env python3\n\ndef greet():\n    print('kaic\\n')\n    return True\n"
        );

        let guard = WorkspaceGuard::new(&dir).unwrap();
        exec_apply_patch(
            &guard,
            &json!({
                "patch": r"--- a/script.py\n+++ b/script.py\n@@ -3,3 +3,3 @@\n def greet():\n-    print('kaic\n')\n+    print('patched\n')\n     return True\n"
            }),
            None,
        )
        .unwrap();
        let patched = fs::read_to_string(dir.join("script.py")).unwrap();
        assert_eq!(
            patched,
            "#!/usr/bin/env python3\n\ndef greet():\n    print('patched\\n')\n    return True\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
