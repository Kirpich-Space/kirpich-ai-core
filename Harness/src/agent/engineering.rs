//! Нативный инженерный режим (Native Engineering Mode) и самокорректирующийся цикл KAIC Stage 3:
//! - Классификация и fingerprinting сбоев (компиляция, линковка, тесты, LSP, sandbox/права);
//! - Отслеживание повторяющихся ошибок и генерация целевых диагностических подсказок;
//! - Автоматическое обнаружение сборочных систем и инженерных утилит (Rust, C/C++, Zig, ASM, QEMU, GDB, OpenOCD);
//! - Выбор релевантных проверок и чистые контракты совместимости с EmbedIDE, Kernix, Krosser и KAP.

use super::project_intel::{BuildSystemKind, ProjectIntelligenceIndex};
use super::providers::find_in_path;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    process::Command,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureCategory {
    CliUsageError,
    WrongWorkingDirectory,
    MissingDependencyOrBinary,
    PortOrServerBindError,
    BrowserOrShaderError,
    CompileError,
    LinkerError,
    TestAssertion,
    LspTypeError,
    PermissionDenied,
    Timeout,
    RuntimeCrash,
    Other,
}

impl FailureCategory {
    pub fn id(self) -> &'static str {
        match self {
            Self::CliUsageError => "cli_usage_error",
            Self::WrongWorkingDirectory => "wrong_working_directory",
            Self::MissingDependencyOrBinary => "missing_dependency_or_binary",
            Self::PortOrServerBindError => "port_or_server_bind_error",
            Self::BrowserOrShaderError => "browser_or_shader_error",
            Self::CompileError => "compile_error",
            Self::LinkerError => "linker_error",
            Self::TestAssertion => "test_assertion",
            Self::LspTypeError => "lsp_type_error",
            Self::PermissionDenied => "permission_denied",
            Self::Timeout => "timeout",
            Self::RuntimeCrash => "runtime_crash",
            Self::Other => "other",
        }
    }

    pub fn hint_ru(self) -> &'static str {
        match self {
            Self::CliUsageError => {
                "Неверные аргументы или подкоманда CLI: проверь синтаксис команды (для нового проекта создавай package.json/конфиги напрямую через `write_file`)."
            }
            Self::WrongWorkingDirectory => {
                "Неверный рабочий каталог: файл проекта отсутствует в текущей папке — укажи правильный подкаталог (`--prefix app` или `cd app && ...`)."
            }
            Self::MissingDependencyOrBinary => {
                "Отсутствует пакет, модуль, импорт или бинарник (либо несовместимая версия плагина): установи зависимость локально или исправь импорт/конфиг."
            }
            Self::PortOrServerBindError => {
                "Порт занят или локальный сервер не отвечает: останови старый сервер или выбери другой свободный порт >= 1024."
            }
            Self::BrowserOrShaderError => {
                "Ошибка браузера, React или WebGL/GLSL-шейдера: разбери первую ошибку JS/сети/шейдера и проверь монтирование `#root` и размеры `<canvas>`."
            }
            Self::CompileError => {
                "Ошибка компиляции: проверь диагностику через `lsp_query`, типы и импорты перед следующей правкой."
            }
            Self::LinkerError => {
                "Ошибка линковки: проверь отсутствующие символы, ABI и флаги сборочного файла (`Cargo.toml`/`Makefile`/`CMakeLists.txt`)."
            }
            Self::TestAssertion => {
                "Падение теста/проверки: прочитай тестовый файл и сравни ожидаемое значение с фактическим возвратом."
            }
            Self::LspTypeError => {
                "LSP обнаружил типовую/синтаксическую ошибку: устрани первую диагностику в списке, затем перепроверь."
            }
            Self::PermissionDenied => {
                "Отказ доступа / граница песочницы: запись разрешена только внутри owned_paths и workspace, глобальные установки (`-g`) запрещены."
            }
            Self::Timeout => {
                "Таймаут команды: проверь отсутствие бесконечного цикла/ожидания ввода (stdin) и сузь скоуп запуска тестов."
            }
            Self::RuntimeCrash => {
                "Аварийное завершение процесса (panic/segfault): проверь backtrace/индексы и запусти под минимальным репродьюсером."
            }
            Self::Other => {
                "Повторяющаяся ошибка инструмента: измени подход, проверь аргументы и исходный файл через read_file."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureDiagnosis {
    pub category: FailureCategory,
    pub root_cause_ru: String,
    pub suspected_files: Vec<String>,
    pub key_evidence: Vec<String>,
    pub next_action_ru: String,
}

impl FailureDiagnosis {
    pub fn render_for_agent(&self, repeat_count: usize, prior_causes: &[String]) -> String {
        let mut out = format!(
            "[KAIC ДИАГНОСТИКА ПРИЧИНЫ · {} · попытка #{repeat_count}]\nПричина: {}",
            self.category.id(),
            self.root_cause_ru
        );
        if !self.suspected_files.is_empty() {
            out.push_str(&format!(
                "\nПодозреваемые файлы: {}",
                self.suspected_files.join(", ")
            ));
        }
        if !self.key_evidence.is_empty() {
            out.push_str("\nФакты из логов:");
            for line in &self.key_evidence {
                out.push_str("\n- ");
                out.push_str(line);
            }
        }
        out.push_str(&format!("\nЧто делать сейчас: {}", self.next_action_ru));
        let others: Vec<&str> = prior_causes
            .iter()
            .map(String::as_str)
            .filter(|c| !c.is_empty() && *c != self.root_cause_ru)
            .take(3)
            .collect();
        if !others.is_empty() && (repeat_count >= 2 || others.len() >= 2) {
            out.push_str("\nУже проверенные (не сработавшие) попытки:");
            for c in others {
                out.push_str("\n- ");
                out.push_str(c);
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureFingerprint {
    pub hash: String,
    pub category: FailureCategory,
    pub normalized_excerpt: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HypothesisRecord {
    pub tool: String,
    pub fingerprint: FailureFingerprint,
    pub occurrences: usize,
    #[serde(default)]
    pub last_root_cause: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailureObservation {
    pub fingerprint: FailureFingerprint,
    pub repeat_count: usize,
    pub corrective_hint_ru: Option<String>,
}

fn normalize_failure_text(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(600));
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("[KAIC]") || trimmed.starts_with("exit_code=")
        {
            continue;
        }
        // Срезаем непостоянные пути /tmp/.tmpXYZ и hex-адреса вида 0x7fff...
        let mut norm_line = String::with_capacity(trimmed.len());
        let mut chars = trimmed.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '/' && trimmed.contains("/tmp/") {
                let mut token = String::from("/");
                while let Some(&nc) = chars.peek() {
                    if nc.is_whitespace() || nc == ':' || nc == '\'' || nc == '"' {
                        break;
                    }
                    token.push(chars.next().unwrap());
                }
                if let Some(rest) = token.strip_prefix("/tmp/") {
                    if let Some((_, file_part)) = rest.split_once('/') {
                        norm_line.push_str("/tmp/<TMP>/");
                        norm_line.push_str(file_part);
                    } else {
                        norm_line.push_str("/tmp/<TMP>");
                    }
                } else {
                    norm_line.push_str(&token);
                }
            } else {
                norm_line.push(c);
            }
        }
        if !cleaned.is_empty() {
            cleaned.push('\n');
        }
        cleaned.push_str(&norm_line);
        if cleaned.len() >= 480 {
            break;
        }
    }
    cleaned.chars().take(480).collect()
}

pub fn classify_failure(tool: &str, text: &str) -> FailureCategory {
    let lower = text.to_ascii_lowercase();
    if tool == "browser_check"
        || lower.contains("console_errors")
        || lower.contains("js_errors")
        || lower.contains("скриншот выглядит пустым")
        || lower.contains("не найден <canvas>")
        || lower.contains("контекст webgl")
        || lower.contains("glsl")
        || lower.contains("shader")
    {
        FailureCategory::BrowserOrShaderError
    } else if lower.contains("таймаут")
        || lower.contains("timed out")
        || lower.contains("deadline elapsed")
    {
        FailureCategory::Timeout
    } else if lower.contains("eaddrinuse")
        || lower.contains("address already in use")
        || lower.contains("econnrefused")
        || lower.contains("err_connection_refused")
        || lower.contains("не ответил на 127.0.0.1")
    {
        FailureCategory::PortOrServerBindError
    } else if lower.contains("permission denied")
        || lower.contains("eacces")
        || lower.contains("запрещена")
        || lower.contains("отклонено")
        || lower.contains("read-only file system")
    {
        FailureCategory::PermissionDenied
    } else if (lower.contains("enoent")
        && (lower.contains("package.json") || lower.contains("no such file")))
        || lower.contains("could not find `cargo.toml`")
        || lower.contains("no targets specified and no makefile found")
    {
        FailureCategory::WrongWorkingDirectory
    } else if lower.contains("cannot find module")
        || lower.contains("module_not_found")
        || lower.contains("err_module_not_found")
        || lower.contains("failed to resolve import")
        || lower.contains("command not found")
        || lower.contains("directly as a postcss plugin")
        || lower.contains("@tailwindcss/postcss")
        || lower.contains("npm error code e404")
    {
        FailureCategory::MissingDependencyOrBinary
    } else if lower.contains("npm error unknown command")
        || lower.contains("unknown command:")
        || lower.contains("unrecognized option")
        || lower.contains("invalid option")
        || lower.contains("unknown option")
        || lower.contains("usage: npm")
        || lower.contains("npm help")
    {
        FailureCategory::CliUsageError
    } else if lower.contains("undefined reference")
        || lower.contains("unresolved external")
        || lower.contains("ld returned")
        || lower.contains("linker")
    {
        FailureCategory::LinkerError
    } else if tool == "lsp_query" {
        FailureCategory::LspTypeError
    } else if lower.contains("error[e")
        || lower.contains("syntaxerror")
        || lower.contains("expected `;`")
        || lower.contains("cannot find ")
        || lower.contains("undeclared identifier")
        || lower.contains("error:")
    {
        FailureCategory::CompileError
    } else if lower.contains("assertionerror")
        || lower.contains("assertion `")
        || lower.contains("test result: failed")
        || lower.contains("failed")
    {
        FailureCategory::TestAssertion
    } else if lower.contains("panicked at")
        || lower.contains("segmentation fault")
        || lower.contains("sigsegv")
    {
        FailureCategory::RuntimeCrash
    } else {
        FailureCategory::Other
    }
}

fn extract_key_evidence(output: &str, max_lines: usize) -> Vec<String> {
    let is_boilerplate = |line: &str| {
        let t = line.trim();
        t.is_empty()
            || t == "{"
            || t == "}"
            || t == "---"
            || t.eq_ignore_ascii_case("stdout:")
            || t.eq_ignore_ascii_case("stderr:")
            || t.starts_with("[KAIC")
            || (t.starts_with("exit_code=") && t.split_whitespace().count() == 1)
    };
    let is_signal = |line: &str| {
        let l = line.to_ascii_lowercase();
        [
            "error",
            "enoent",
            "eacces",
            "eaddrinuse",
            "econnrefused",
            "cannot find",
            "failed to resolve",
            "unknown command",
            "unrecognized",
            "tailwindcss",
            "syntax",
            "exception",
            "uncaught",
            "webgl",
            "shader",
            "glsl",
            "panic",
            "undefined reference",
            "404",
            "500",
            "ошибка",
        ]
        .iter()
        .any(|kw| l.contains(kw))
    };
    let candidates: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|l| !is_boilerplate(l))
        .collect();
    let mut picked: Vec<String> = candidates
        .iter()
        .copied()
        .filter(|l| is_signal(l))
        .take(max_lines)
        .map(|s| clip_chars(s, 200))
        .collect();
    if picked.is_empty() {
        picked = candidates
            .into_iter()
            .take(max_lines)
            .map(|s| clip_chars(s, 200))
            .collect();
    }
    picked
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn extract_suspected_files(output: &str) -> Vec<String> {
    let mut found = Vec::new();
    let exts = [
        ".rs", ".c", ".h", ".cc", ".cpp", ".hpp", ".zig", ".py", ".js", ".jsx", ".mjs", ".cjs",
        ".ts", ".tsx", ".css", ".html", ".json", ".glsl", ".vert", ".frag", ".toml",
    ];
    for raw in output.split(|c: char| {
        c.is_whitespace() || matches!(c, '\'' | '"' | '(' | ')' | '[' | ']' | ',' | ';')
    }) {
        let tok = raw.trim_matches(|c| matches!(c, ':' | '`'));
        if tok.is_empty() || tok.starts_with("http://") || tok.starts_with("https://") {
            continue;
        }
        let has_ext = exts.iter().any(|ext| {
            tok.ends_with(ext)
                || tok.split_once(&format!("{ext}:")).is_some_and(|(_, tail)| {
                    tail.chars().next().is_some_and(|c| c.is_ascii_digit())
                })
        });
        if has_ext && !found.iter().any(|x| x == tok) {
            found.push(tok.to_string());
            if found.len() >= 5 {
                break;
            }
        }
    }
    found
}

fn extract_quoted_name(output: &str, markers: &[&str]) -> Option<String> {
    for line in output.lines() {
        let low = line.to_ascii_lowercase();
        for m in markers {
            if let Some(pos) = low.find(m) {
                let tail = &line[pos + m.len()..];
                for q in ['\'', '"', '`'] {
                    if let Some(start) = tail.find(q) {
                        let rest = &tail[start + 1..];
                        if let Some(end) = rest.find(q) {
                            let val = rest[..end].trim();
                            if !val.is_empty() && val.len() <= 120 {
                                return Some(val.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn find_subdir_with_manifest(workspace_root: Option<&Path>, manifest: &str) -> Option<String> {
    let root = workspace_root?;
    if root.join(manifest).is_file() {
        return None;
    }
    let rd = std::fs::read_dir(root).ok()?;
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" || name == "target" {
            continue;
        }
        if path.join(manifest).is_file() {
            return Some(name);
        }
    }
    None
}

/// Строит структурированный диагноз первопричины по выводу инструмента, аргументам и структуре workspace.
pub fn diagnose_failure(
    tool: &str,
    tool_args: &str,
    output: &str,
    workspace_root: Option<&Path>,
) -> FailureDiagnosis {
    if tool == "browser_check"
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(output)
    {
        return diagnose_browser_report(&v);
    }

    if tool == "run_check"
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(tool_args)
        && let Some(prog) = v["program"].as_str()
        && matches!(
            prog.trim(),
            "browser_check"
                | "read_file"
                | "write_file"
                | "edit_file"
                | "apply_patch"
                | "list_files"
                | "glob_files"
                | "search_text"
                | "find_symbols"
                | "lsp_query"
                | "delegate_subtasks"
                | "update_plan"
                | "git_inspect"
        )
    {
        let builtin = prog.trim();
        let example = if builtin == "browser_check" {
            " (например `browser_check` с `{\"action\":\"serve_start\",\"dir\":\"dist\"}` или `{\"action\":\"inspect\",\"url\":\"http://127.0.0.1:5173/\"}`)"
        } else {
            ""
        };
        return FailureDiagnosis {
            category: FailureCategory::CliUsageError,
            root_cause_ru: format!(
                "`{builtin}` — это встроенный инструмент KAIC, а не бинарник ОС. Нельзя вызывать его через `run_check`."
            ),
            suspected_files: Vec::new(),
            key_evidence: extract_key_evidence(output, 2),
            next_action_ru: format!(
                "Вызови `{builtin}` напрямую как отдельный tool call{example}, а НЕ через `run_check`."
            ),
        };
    }

    let category = classify_failure(tool, output);
    let key_evidence = extract_key_evidence(output, 4);
    let mut suspected_files = extract_suspected_files(output);
    let low_out = output.to_ascii_lowercase();
    let low_args = tool_args.to_ascii_lowercase();

    let (root_cause_ru, next_action_ru) = match category {
        FailureCategory::WrongWorkingDirectory => {
            let manifest = if low_out.contains("package.json") {
                "package.json"
            } else if low_out.contains("cargo.toml") {
                "Cargo.toml"
            } else if low_out.contains("makefile") {
                "Makefile"
            } else {
                "package.json"
            };
            if let Some(sub) = find_subdir_with_manifest(workspace_root, manifest) {
                let rel = format!("{sub}/{manifest}");
                if !suspected_files.contains(&rel) {
                    suspected_files.insert(0, rel.clone());
                }
                if manifest == "package.json" {
                    (
                        format!(
                            "В корне workspace нет `{manifest}`, но найден `{rel}`. Команда запущена не в том каталоге."
                        ),
                        format!(
                            "Запускай `npm --prefix {sub} install` / `npm --prefix {sub} run build` (или `bash -c 'cd {sub} && ...'`)."
                        ),
                    )
                } else {
                    (
                        format!(
                            "В корне workspace нет `{manifest}`, но найден `{rel}`. Команда запущена не в том каталоге."
                        ),
                        format!("Запусти команду из подкаталога `{sub}` (например `cd {sub} && ...`)."),
                    )
                }
            } else {
                (
                    format!("Не найден `{manifest}` в рабочем каталоге."),
                    format!(
                        "Проверь структуру workspace через `list_files` или создай `{manifest}` через `write_file`."
                    ),
                )
            }
        }
        FailureCategory::PermissionDenied => {
            let is_npm_global = low_args.contains("npm")
                && (low_args.contains("\"-g\"") || low_args.contains("--global"));
            if is_npm_global {
                (
                    "Глобальная установка npm (`-g`) отклонена правами ОС (EACCES).".into(),
                    "НЕ используй `-g` и `sudo`. Устанавливай пакеты локально в каталог проекта (`npm --prefix app install ...`).".into(),
                )
            } else {
                (
                    "Отказ доступа / граница прав при выполнении команды.".into(),
                    "Работай строго внутри workspace без системных глобальных путей и `sudo`.".into(),
                )
            }
        }
        FailureCategory::MissingDependencyOrBinary => {
            if low_out.contains("directly as a postcss plugin")
                || low_out.contains("@tailwindcss/postcss")
            {
                (
                    "Несовместимость Tailwind v4 с PostCSS-плагином `tailwindcss`.".into(),
                    "Либо установи `@tailwindcss/postcss` и обнови `postcss.config.js`, либо убери Tailwind/PostCSS и используй чистый `src/index.css`.".into(),
                )
            } else if let Some(pkg) = extract_quoted_name(
                output,
                &[
                    "cannot find module",
                    "failed to resolve import",
                    "could not resolve",
                ],
            ) {
                (
                    format!("Отсутствует модуль или импорт `{pkg}`."),
                    format!(
                        "Проверь путь импорта (если это локальный файл) или установи пакет локально (`npm --prefix app install {pkg}`)."
                    ),
                )
            } else {
                (
                    key_evidence
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "Не найден пакет, модуль или команда.".into()),
                    "Проверь `package.json`/зависимости и установи отсутствующий пакет локально или исправь импорт.".into(),
                )
            }
        }
        FailureCategory::CliUsageError => {
            let is_scaffold = (low_args.contains("npm") || low_args.contains("npx"))
                && low_args.contains("create");
            if is_scaffold {
                (
                    "Команда scaffolding (`npm create` / `npx create`) вызвана с неверными флагами или подкомандой.".into(),
                    "НЕ повторяй `npm create` и не добавляй `--verbose`. Создай `app/package.json`, `app/vite.config.js`, `app/index.html`, `app/src/*` напрямую через `write_file`, затем выполни `npm --prefix app install` и `npm --prefix app run build`.".into(),
                )
            } else {
                (
                    key_evidence
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "Неверные флаги или подкоманда CLI.".into()),
                    "Проверь синтаксис команды и убери неподдерживаемые флаги перед повторным запуском.".into(),
                )
            }
        }
        FailureCategory::PortOrServerBindError => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Порт занят или локальный сервер не отвечает.".into()),
            "Останови старый сервер (`browser_check(action=\"serve_stop\")`) или запусти на другом свободном порту >= 1024.".into(),
        ),
        FailureCategory::BrowserOrShaderError => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Ошибка рендера, JS или WebGL/GLSL-шейдера.".into()),
            "Прочитай проблемный компонент/шейдер через `read_file`, исправь ошибку и повтори `npm --prefix app run build` + `browser_check(inspect)`.".into(),
        ),
        FailureCategory::CompileError => {
            let target = suspected_files
                .first()
                .map(|f| format!(" в `{f}`"))
                .unwrap_or_default();
            (
                format!(
                    "Ошибка компиляции{target}: {}",
                    key_evidence
                        .first()
                        .map(String::as_str)
                        .unwrap_or("см. лог")
                ),
                suspected_files
                    .first()
                    .map(|f| {
                        format!(
                            "Открой `{f}` через `read_file`, исправь указанную строку и повтори сборку."
                        )
                    })
                    .unwrap_or_else(|| category.hint_ru().into()),
            )
        }
        FailureCategory::LinkerError => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Ошибка линковки.".into()),
            category.hint_ru().into(),
        ),
        FailureCategory::TestAssertion => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Падение теста/проверки.".into()),
            category.hint_ru().into(),
        ),
        FailureCategory::LspTypeError => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Ошибка типов/синтаксиса из LSP.".into()),
            category.hint_ru().into(),
        ),
        FailureCategory::Timeout => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Таймаут выполнения команды.".into()),
            category.hint_ru().into(),
        ),
        FailureCategory::RuntimeCrash => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Аварийное завершение процесса.".into()),
            category.hint_ru().into(),
        ),
        FailureCategory::Other => (
            key_evidence
                .first()
                .cloned()
                .unwrap_or_else(|| "Инструмент завершился с ошибкой.".into()),
            category.hint_ru().into(),
        ),
    };

    FailureDiagnosis {
        category,
        root_cause_ru,
        suspected_files,
        key_evidence,
        next_action_ru,
    }
}

fn diagnose_browser_report(v: &serde_json::Value) -> FailureDiagnosis {
    let issues: Vec<String> = v["issues"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let net_errors: Vec<String> = v["network_errors"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let js_errors: Vec<String> = v["js_errors"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let console_errors: Vec<String> = v["console_errors"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let server_tail: Vec<String> = v["server_log_tail"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let canvas_count = v["canvas_count"].as_u64().unwrap_or(0);
    let root_html_len = v["root_html_len"].as_u64();
    let webgl_version = v["webgl_version"].as_str();
    let looks_blank = v["pixel_stats"]["looks_blank"].as_bool().unwrap_or(false);
    let cdiag = &v["canvas_diagnostics"];
    let canvas_transparent = cdiag["transparent_or_hidden"].as_bool().unwrap_or(false);
    let canvas_uniform = cdiag["uniform_color"].as_bool().unwrap_or(false);
    let canvas_ui_only = cdiag["ui_only_activity_detected"]
        .as_bool()
        .unwrap_or(false);
    let canvas_bad_size = cdiag["incorrect_size"].as_bool().unwrap_or(false);
    let backing_zero = v["canvas_backing_size"].as_array().is_some_and(|a| {
        a.first().and_then(|x| x.as_u64()) == Some(0)
            || a.get(1).and_then(|x| x.as_u64()) == Some(0)
    });

    let mut evidence = Vec::new();
    for src in [
        net_errors
            .iter()
            .filter(|e| !e.contains("/favicon.ico"))
            .collect::<Vec<_>>(),
        js_errors.iter().collect::<Vec<_>>(),
        console_errors.iter().collect::<Vec<_>>(),
        issues.iter().collect::<Vec<_>>(),
    ] {
        for item in src {
            if evidence.len() < 4 {
                evidence.push(clip_chars(item, 200));
            }
        }
    }
    if evidence.len() < 4
        && let Some(last_srv) = server_tail.last()
    {
        evidence.push(format!("server: {}", clip_chars(last_srv, 160)));
    }

    let suspected_files = extract_suspected_files(&evidence.join(" "));
    let asset_404 = net_errors
        .iter()
        .find(|e| e.contains("404") && !e.contains("/favicon.ico"));

    let (root_cause_ru, next_action_ru) = if let Some(err404) = asset_404 {
        (
            format!("Браузер получил HTTP 404 для ресурса ({err404}). Вероятно, сервер смотрит не в `app/dist` или неверен `base` в `vite.config.js`."),
            "Останови неверный сервер, запусти `browser_check(action=\"serve_start\", dir=\"app/dist\")` и при необходимости задай `base: './'` в `vite.config.js`, затем пересобери.".into(),
        )
    } else if let Some(err) = js_errors.first().or_else(|| console_errors.first()) {
        (
            format!("Ошибка JS/консоли в браузере: {}", clip_chars(err, 180)),
            "Открой указанный файл (или главный компонент/шейдер) через `read_file`, исправь ошибку, пересобери `app` и повтори `browser_check(inspect)`.".into(),
        )
    } else if root_html_len == Some(0) {
        (
            "Корневой элемент `#root` пуст — React-приложение не смонтировалось.".into(),
            "Проверь `app/index.html`, `app/src/main.jsx` и импорты в `app/src/App.jsx`, а также `browser_check(action=\"logs\")`.".into(),
        )
    } else if issues.iter().any(|i| i.contains("offscreen")) {
        (
            "WebGL `<canvas>` создан, но находится вне видимой области viewport (offscreen) — вероятно, `document.body.appendChild(renderer.domElement)` вытолкнул его за `#root { height: 100vh }`.".into(),
            "Монтируй `renderer.domElement` внутрь React-контейнера (через `useRef` внутри `#root`) и удали дублирующий `<canvas>` из JSX, затем пересобери `npm run build`.".into(),
        )
    } else if canvas_count == 0 {
        (
            "На странице отсутствует элемент `<canvas>`.".into(),
            "Проверь компонент рендера WebGL и убедись, что `<canvas>` возвращается из JSX и не скрыт условным рендером.".into(),
        )
    } else if webgl_version.is_none() {
        (
            "На `<canvas>` не инициализирован контекст WebGL/WebGL2.".into(),
            "Проверь вызов `getContext('webgl2') || getContext('webgl')`, обработку ошибок и размеры canvas.".into(),
        )
    } else if canvas_transparent {
        (
            "WebGL `<canvas>` скрыт или прозрачен (`display: none`, `visibility: hidden` или `opacity ≈ 0`).".into(),
            "Убери скрывающие CSS-стили с `<canvas>` и его контейнера, затем пересобери и повтори `browser_check(inspect)`.".into(),
        )
    } else if canvas_bad_size || backing_zero {
        (
            "Буфер или CSS-размер `<canvas>` слишком мал либо нулевой.".into(),
            "Задай ненулевые CSS-размеры контейнера (например `100vw × 100vh`) и обновляй `canvas.width/height` на mount и resize.".into(),
        )
    } else if canvas_ui_only {
        (
            "При изменении контролов обновился только UI (текст/слайдер), но сам WebGL `<canvas>` НЕ перерисовался.".into(),
            "Проверь привязку React-состояния к WebGL uniforms / `useRef` и убедись, что цикл рендера читает актуальные параметры.".into(),
        )
    } else if canvas_uniform || looks_blank {
        (
            "Область `<canvas>` одноцветна/пуста при активном WebGL-контексте (вероятно, ошибка компиляции/линковки GLSL-шейдера, пустой `requestAnimationFrame` или камера/математика не попадают в объект).".into(),
            "Проверь `gl.getShaderInfoLog`/`gl.getProgramInfoLog` (выводи ошибки шейдера в `console.error`), проверь uniform-переменные, цикл `requestAnimationFrame` и математику камеры.".into(),
        )
    } else {
        (
            issues
                .first()
                .cloned()
                .unwrap_or_else(|| "Браузерная проверка зафиксировала проблемы.".into()),
            "Изучи `issues`, `console_errors`, `network_errors` и `server_log_tail`, исправь первопричину и пересобери проект.".into(),
        )
    };

    FailureDiagnosis {
        category: FailureCategory::BrowserOrShaderError,
        root_cause_ru,
        suspected_files,
        key_evidence: evidence,
        next_action_ru,
    }
}

pub fn fingerprint_failure(tool: &str, output: &str) -> FailureFingerprint {
    let category = classify_failure(tool, output);
    let excerpt = normalize_failure_text(output);
    let mut hasher = Sha256::new();
    hasher.update(tool.as_bytes());
    hasher.update(b":");
    hasher.update(excerpt.as_bytes());
    let hex: String = hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect();
    FailureFingerprint {
        hash: hex,
        category,
        normalized_excerpt: excerpt,
    }
}

#[derive(Default)]
pub struct FailureTracker {
    records: HashMap<String, HypothesisRecord>,
    order: Vec<String>,
}

impl FailureTracker {
    pub fn record_failure(&mut self, tool: &str, output: &str) -> FailureObservation {
        let fp = fingerprint_failure(tool, output);
        let key = fp.hash.clone();
        let entry = self.records.entry(key.clone()).or_insert_with(|| {
            self.order.push(key);
            HypothesisRecord {
                tool: tool.to_string(),
                fingerprint: fp.clone(),
                occurrences: 0,
                last_root_cause: String::new(),
            }
        });
        entry.occurrences += 1;
        let repeat_count = entry.occurrences;
        let corrective_hint_ru = (repeat_count >= 2).then(|| {
            format!(
                "[KAIC диагностика: повтор #{repeat_count}, отпечаток {}] {}",
                fp.hash,
                fp.category.hint_ru()
            )
        });
        FailureObservation {
            fingerprint: fp,
            repeat_count,
            corrective_hint_ru,
        }
    }

    pub fn unique_fingerprints(&self) -> usize {
        self.records.len()
    }

    pub fn set_last_root_cause(&mut self, fp_hash: &str, root_cause: impl Into<String>) {
        if let Some(rec) = self.records.get_mut(fp_hash) {
            rec.last_root_cause = root_cause.into();
        }
    }

    pub fn recent_failed_causes(&self, max: usize) -> Vec<String> {
        let mut out = Vec::new();
        for key in self.order.iter().rev() {
            if let Some(rec) = self.records.get(key)
                && !rec.last_root_cause.is_empty()
                && !out.contains(&rec.last_root_cause)
            {
                out.push(rec.last_root_cause.clone());
                if out.len() >= max {
                    break;
                }
            }
        }
        out
    }

    /// Очищает накопленные отпечатки ошибок только для инструмента, чья проверка реально прошла успешно.
    pub fn clear_tool(&mut self, tool: &str) {
        self.records.retain(|_, rec| rec.tool != tool);
        self.order.retain(|k| self.records.contains_key(k));
    }

    pub fn hypotheses(&self) -> Vec<&HypothesisRecord> {
        self.order
            .iter()
            .filter_map(|k| self.records.get(k))
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectedToolInfo {
    pub name: String,
    pub category: String,
    pub available: bool,
    pub path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EngineeringProfile {
    pub workspace: String,
    pub build_systems: Vec<BuildSystemKind>,
    pub tools: Vec<DetectedToolInfo>,
    pub rust_targets: Vec<String>,
    pub embedded_ready: bool,
    pub osdev_ready: bool,
    pub recommended_workflows: Vec<String>,
}

/// Автоматически определяет установленные системные/инженерные тулчейны и профиль проекта.
pub fn detect_engineering_environment(workspace: &Path) -> EngineeringProfile {
    let tool_specs = [
        ("cargo", "rust"),
        ("rustc", "rust"),
        ("rust-analyzer", "lsp"),
        ("gcc", "c_cpp"),
        ("clang", "c_cpp"),
        ("clangd", "lsp"),
        ("cmake", "build"),
        ("make", "build"),
        ("ninja", "build"),
        ("zig", "systems"),
        ("python3", "python"),
        ("pytest", "test"),
        ("as", "asm"),
        ("ld", "linker"),
        ("objdump", "binutils"),
        ("readelf", "binutils"),
        ("gdb", "debugger"),
        ("qemu-system-x86_64", "vm"),
        ("qemu-system-riscv64", "vm"),
        ("openocd", "embedded"),
    ];
    let tools: Vec<DetectedToolInfo> = tool_specs
        .into_iter()
        .map(|(name, category)| {
            let p = find_in_path(name);
            DetectedToolInfo {
                name: name.to_string(),
                category: category.to_string(),
                available: p.is_some(),
                path: p.map(|x| x.display().to_string()),
            }
        })
        .collect();

    let mut build_systems = Vec::new();
    for (file, kind) in [
        ("Cargo.toml", BuildSystemKind::Cargo),
        ("Harness/Cargo.toml", BuildSystemKind::Cargo),
        ("CMakeLists.txt", BuildSystemKind::CMake),
        ("Makefile", BuildSystemKind::Make),
        ("build.zig", BuildSystemKind::Zig),
        ("pyproject.toml", BuildSystemKind::Python),
        ("package.json", BuildSystemKind::Node),
        ("go.mod", BuildSystemKind::Go),
    ] {
        if workspace.join(file).exists() && !build_systems.contains(&kind) {
            build_systems.push(kind);
        }
    }

    let rust_targets = if find_in_path("rustup").is_some() {
        Command::new("rustup")
            .args(["target", "list", "--installed"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let has = |n: &str| tools.iter().any(|t| t.name == n && t.available);
    let embedded_ready = has("openocd") || has("gdb") || has("arm-none-eabi-gcc") || has("zig");
    let osdev_ready =
        has("ld") && has("objdump") && (has("qemu-system-x86_64") || has("qemu-system-riscv64"));

    let mut recommended_workflows = Vec::new();
    if build_systems.contains(&BuildSystemKind::Cargo) {
        recommended_workflows.push("rust_cargo_lsp_workflow".to_string());
    }
    if build_systems.contains(&BuildSystemKind::Make)
        || build_systems.contains(&BuildSystemKind::CMake)
    {
        recommended_workflows.push("c_cpp_build_diagnostics_workflow".to_string());
    }
    if build_systems.contains(&BuildSystemKind::Zig) {
        recommended_workflows.push("zig_cross_build_workflow".to_string());
    }
    if osdev_ready {
        recommended_workflows.push("osdev_qemu_gdb_workflow".to_string());
    }
    if embedded_ready {
        recommended_workflows.push("embedded_openocd_gdb_workflow".to_string());
    }

    EngineeringProfile {
        workspace: workspace.display().to_string(),
        build_systems,
        tools,
        rust_targets,
        embedded_ready,
        osdev_ready,
        recommended_workflows,
    }
}

/// Подбирает точечные команды проверки под реально изменённые файлы по графу `ProjectIntelligenceIndex`.
pub fn select_relevant_test_commands(
    intel: &ProjectIntelligenceIndex,
    changed_files: &[String],
) -> Vec<String> {
    let impact = intel.analyze_change_impact(changed_files);
    let mut cmds = BTreeSet::new();
    for check in impact.suggested_checks {
        cmds.insert(check);
    }
    if cmds.is_empty() {
        match intel.build_system {
            BuildSystemKind::Cargo => {
                cmds.insert("cargo test --locked".into());
            }
            BuildSystemKind::Python => {
                cmds.insert("python3 -m unittest".into());
            }
            BuildSystemKind::Make => {
                cmds.insert("make test".into());
            }
            BuildSystemKind::CMake => {
                cmds.insert("ctest --output-on-failure".into());
            }
            BuildSystemKind::Zig => {
                cmds.insert("zig build test".into());
            }
            _ => {}
        }
    }
    cmds.into_iter().collect()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InteropContract {
    pub target_system: String,
    pub protocol_version: String,
    pub transport: String,
    pub trust_boundary: String,
    pub handoff_artifacts: Vec<String>,
}

/// Явные декларативные контракты совместимости без изменения сторонних проектов Kirpich Space.
pub fn describe_kirpich_interop_contracts() -> Vec<InteropContract> {
    vec![
        InteropContract {
            target_system: "Kirpich Autonomy Pilot (KAP)".into(),
            protocol_version: "kaic-kap-v1".into(),
            transport: "stdio JSON / authenticated localhost Control Center API".into(),
            trust_boundary: "KAP не обходит ApprovalGate и ExecPolicy; задачи исполняются с явным бюджетом и отменой.".into(),
            handoff_artifacts: vec![
                "RunTelemetry".into(),
                "AgentTaskCheckpoint".into(),
                "AggregatedSessionReport".into(),
            ],
        },
        InteropContract {
            target_system: "EmbedIDE".into(),
            protocol_version: "kaic-embed-v1".into(),
            transport: "CLI (--ndjson / --telemetry-out) + OpenOCD/GDB diagnostics schema".into(),
            trust_boundary: "Прошивка/отладка требует явного ExecPolicy::AllowWorkspaceBuilds/ConfirmUserCode.".into(),
            handoff_artifacts: vec![
                "EngineeringProfile".into(),
                "FailureFingerprint".into(),
                "LspQueryResult".into(),
            ],
        },
        InteropContract {
            target_system: "Kernix / Krosser".into(),
            protocol_version: "kaic-systems-v1".into(),
            transport: "CLI kaic run + Zig/C/ASM build & QEMU inspection".into(),
            trust_boundary: "Не изменяет внешние репозитории вне активного WorkspaceGuard.".into(),
            handoff_artifacts: vec![
                "ChangeImpactReport".into(),
                "AgentTaskCheckpoint".into(),
                "WaveMergeReport".into(),
            ],
        },
    ]
}

/// Формирует диагноз для автономного цикла ремонта по проваленным обязательным критериям приёмки.
pub fn diagnose_acceptance_failures(
    criteria: &[&super::acceptance::AcceptanceCriterion],
) -> Option<FailureDiagnosis> {
    if criteria.is_empty() {
        return None;
    }
    let titles: Vec<String> = criteria
        .iter()
        .map(|c| {
            let ev = c.evidence.as_deref().unwrap_or("нет доказательств");
            format!("[{}] {}: {ev}", c.category.label_ru(), c.title)
        })
        .collect();
    let hints: Vec<String> = criteria
        .iter()
        .filter_map(|c| c.remediation_hint.as_deref().map(str::to_string))
        .collect();
    let root_cause_ru = format!(
        "Не пройдены обязательные критерии приёмки ({}): {}",
        criteria.len(),
        titles.join("; ")
    );
    let next_action_ru = if hints.is_empty() {
        "Исправь выявленные дефекты, пересобери проект и повторно запусти проверку.".into()
    } else {
        hints.join(" ")
    };
    Some(FailureDiagnosis {
        category: if criteria
            .iter()
            .any(|c| c.category == super::acceptance::AcceptanceCategory::VisualCorrectness)
        {
            FailureCategory::BrowserOrShaderError
        } else {
            FailureCategory::Other
        },
        root_cause_ru,
        suspected_files: Vec::new(),
        key_evidence: titles,
        next_action_ru,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn failure_fingerprinting_normalizes_paths_and_detects_repeats() {
        let mut tracker = FailureTracker::default();
        let o1 = tracker.record_failure(
            "run_check",
            "error: cannot find value `x` in /tmp/.tmpAAA111/src/main.rs:10",
        );
        assert_eq!(o1.repeat_count, 1);
        assert!(o1.corrective_hint_ru.is_none());
        assert_eq!(o1.fingerprint.category, FailureCategory::CompileError);

        let o2 = tracker.record_failure(
            "run_check",
            "error: cannot find value `x` in /tmp/.tmpBBB222/src/main.rs:10",
        );
        assert_eq!(o2.repeat_count, 2);
        assert_eq!(o1.fingerprint.hash, o2.fingerprint.hash);
        assert!(o2.corrective_hint_ru.unwrap().contains("отпечаток"));
        assert_eq!(tracker.unique_fingerprints(), 1);
    }

    #[test]
    fn detect_engineering_environment_finds_host_tools_and_build_stacks() {
        let ws = tempfile::tempdir().unwrap();
        fs::write(
            ws.path().join("Cargo.toml"),
            "[package]\nname=\"x\"\nversion=\"0.1.0\"\n",
        )
        .unwrap();
        fs::write(ws.path().join("Makefile"), "all:\n\techo ok\n").unwrap();

        let prof = detect_engineering_environment(ws.path());
        assert!(prof.build_systems.contains(&BuildSystemKind::Cargo));
        assert!(prof.build_systems.contains(&BuildSystemKind::Make));
        assert!(prof.tools.iter().any(|t| t.name == "cargo" && t.available));
        assert!(
            prof.recommended_workflows
                .contains(&"rust_cargo_lsp_workflow".to_string())
        );
    }

    #[test]
    fn relevant_test_selection_and_interop_contracts_work() {
        let ws = tempfile::tempdir().unwrap();
        fs::write(ws.path().join("math.py"), "def f(x): return x + 1\n").unwrap();
        fs::write(
            ws.path().join("test_math.py"),
            "from math import f\nassert f(1) == 2\n",
        )
        .unwrap();
        let guard = super::super::policy::WorkspaceGuard::new(ws.path()).unwrap();
        let intel = ProjectIntelligenceIndex::load_or_build(&guard, None).unwrap();
        let cmds = select_relevant_test_commands(&intel, &["math.py".into()]);
        assert!(cmds.iter().any(|c| c.contains("test_math.py")));

        let contracts = describe_kirpich_interop_contracts();
        assert_eq!(contracts.len(), 3);
        let json = serde_json::to_string(&contracts).unwrap();
        assert!(
            json.contains("EmbedIDE")
                && json.contains("Kernix")
                && json.contains("Kirpich Autonomy Pilot")
        );
    }

    #[test]
    fn diagnose_failure_identifies_root_causes_and_workspace_subdir() {
        let ws = tempfile::tempdir().unwrap();
        let app_dir = ws.path().join("app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("package.json"), r#"{"name":"bh"}"#).unwrap();

        let cwd_diag = diagnose_failure(
            "run_check",
            r#"{"program":"npm","args":["run","build"]}"#,
            "npm error code ENOENT\nnpm error path /tmp/x/package.json\nnpm error enoent Could not read package.json",
            Some(ws.path()),
        );
        assert_eq!(cwd_diag.category, FailureCategory::WrongWorkingDirectory);
        assert!(cwd_diag.root_cause_ru.contains("app/package.json"));
        assert!(cwd_diag.next_action_ru.contains("npm --prefix app"));

        let perm_diag = diagnose_failure(
            "run_check",
            r#"{"program":"npm","args":["install","-g","vite"]}"#,
            "npm error code EACCES\nnpm error syscall mkdir\nnpm error permission denied",
            Some(ws.path()),
        );
        assert_eq!(perm_diag.category, FailureCategory::PermissionDenied);
        assert!(perm_diag.next_action_ru.contains("локально"));

        let tw_diag = diagnose_failure(
            "run_check",
            r#"{"program":"npm","args":["--prefix","app","run","build"]}"#,
            "Error: It looks like you're trying to use `tailwindcss` directly as a PostCSS plugin.",
            Some(ws.path()),
        );
        assert_eq!(tw_diag.category, FailureCategory::MissingDependencyOrBinary);
        assert!(tw_diag.root_cause_ru.contains("Tailwind v4"));

        let mod_diag = diagnose_failure(
            "run_check",
            r#"{"program":"npm","args":["--prefix","app","run","build"]}"#,
            "Error: Cannot find module 'three' from app/src/App.jsx",
            Some(ws.path()),
        );
        assert_eq!(
            mod_diag.category,
            FailureCategory::MissingDependencyOrBinary
        );
        assert!(mod_diag.root_cause_ru.contains("three"));

        let cli_diag = diagnose_failure(
            "run_check",
            r#"{"program":"npm","args":["-g","create-vite"]}"#,
            "npm error Unknown command: \"create-vite\"",
            Some(ws.path()),
        );
        assert_eq!(cli_diag.category, FailureCategory::CliUsageError);
        assert!(cli_diag.next_action_ru.contains("write_file"));

        let browser_404 = diagnose_failure(
            "browser_check",
            r#"{"action":"inspect","url":"http://127.0.0.1:4173/"}"#,
            r#"{"issues":["Сетевых ошибок HTTP/fetch: 1"],"network_errors":["HTTP 404 GET http://127.0.0.1:4173/assets/index.js"],"js_errors":[],"console_errors":[],"server_log_tail":["404 GET /assets/index.js"],"canvas_count":0}"#,
            Some(ws.path()),
        );
        assert_eq!(browser_404.category, FailureCategory::BrowserOrShaderError);
        assert!(browser_404.root_cause_ru.contains("404"));
        assert!(browser_404.next_action_ru.contains("app/dist"));

        let browser_blank = diagnose_failure(
            "browser_check",
            r#"{"action":"inspect","url":"http://127.0.0.1:4173/"}"#,
            r#"{"issues":["Скриншот выглядит пустым"],"network_errors":[],"js_errors":[],"console_errors":[],"server_log_tail":[],"canvas_count":1,"root_html_len":120,"webgl_version":"WebGL 2.0","canvas_backing_size":[1280,720],"pixel_stats":{"looks_blank":true}}"#,
            Some(ws.path()),
        );
        assert!(browser_blank.root_cause_ru.contains("GLSL-шейдера"));

        let builtin_diag = diagnose_failure(
            "run_check",
            r#"{"program":"browser_check","args":["serve_start","dist"]}"#,
            "Не удалось запустить команду «browser_check»: No such file or directory (os error 2)",
            Some(ws.path()),
        );
        assert_eq!(builtin_diag.category, FailureCategory::CliUsageError);
        assert!(
            builtin_diag
                .root_cause_ru
                .contains("встроенный инструмент KAIC")
        );
        assert!(builtin_diag.next_action_ru.contains("serve_start"));
    }
}
