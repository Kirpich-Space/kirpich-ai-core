//! Инкрементальный кэшируемый индекс символов репозитория (Rust, Python, C/C++, TS/JS, Go, Zig, ASM, Fortran).
use super::policy::{WorkspaceGuard, display_relative, is_sensitive_path};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};

const MAX_INDEX_FILES: usize = 2_000;
const MAX_INDEX_FILE_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Struct,
    Enum,
    Trait,
    Impl,
    Module,
    Class,
    Interface,
    TypeAlias,
    Const,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Function => "fn",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Trait => "trait",
            Self::Impl => "impl",
            Self::Module => "mod",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::TypeAlias => "type",
            Self::Const => "const",
        }
    }

    pub fn parse_filter(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fn" | "func" | "function" | "def" => Some(Self::Function),
            "struct" => Some(Self::Struct),
            "enum" => Some(Self::Enum),
            "trait" => Some(Self::Trait),
            "impl" => Some(Self::Impl),
            "mod" | "module" => Some(Self::Module),
            "class" => Some(Self::Class),
            "interface" => Some(Self::Interface),
            "type" | "type_alias" | "typedef" => Some(Self::TypeAlias),
            "const" | "constant" => Some(Self::Const),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolEntry {
    pub path: String,
    pub line: usize,
    pub kind: SymbolKind,
    pub name: String,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolQueryResult {
    pub files_scanned: usize,
    pub files_reparsed: usize,
    pub cache_hits: usize,
    pub total_matched: usize,
    pub truncated: bool,
    pub symbols: Vec<SymbolEntry>,
}

#[derive(Clone)]
struct CachedFile {
    mtime_secs: u64,
    mtime_nanos: u32,
    len: u64,
    symbols: Vec<SymbolEntry>,
}

static REPO_SYMBOL_CACHE: OnceLock<Mutex<HashMap<PathBuf, HashMap<String, CachedFile>>>> =
    OnceLock::new();

fn cache_lock() -> &'static Mutex<HashMap<PathBuf, HashMap<String, CachedFile>>> {
    REPO_SYMBOL_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn is_source_extension(path: &Path) -> Option<&'static str> {
    let ext = path.extension().and_then(|e| e.to_str())?;
    match ext.to_ascii_lowercase().as_str() {
        "rs" => Some("rs"),
        "py" | "pyi" => Some("py"),
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => Some("c"),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => Some("ts"),
        "go" => Some("go"),
        "zig" => Some("zig"),
        "s" | "asm" => Some("asm"),
        "f" | "f90" | "f95" | "f03" | "for" => Some("fortran"),
        _ => None,
    }
}

pub(super) fn collect_indexable_files(
    dir: &Path,
    root: &Path,
    out: &mut Vec<(String, PathBuf, &'static str)>,
) {
    if out.len() >= MAX_INDEX_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<_> = entries.filter_map(Result::ok).collect();
    items.sort_by_key(|e| e.file_name());
    for entry in items {
        if out.len() >= MAX_INDEX_FILES {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(
            name.as_str(),
            ".git"
                | "target"
                | "node_modules"
                | ".venv"
                | "venv"
                | "__pycache__"
                | "dist"
                | "build"
                | "vendor"
        ) {
            continue;
        }
        let p = entry.path();
        let Ok(sym_meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() {
            continue;
        }
        if is_sensitive_path(&p, root, false) {
            continue;
        }
        if sym_meta.is_dir() {
            collect_indexable_files(&p, root, out);
        } else if sym_meta.is_file()
            && sym_meta.len() <= MAX_INDEX_FILE_BYTES
            && let Some(lang) = is_source_extension(&p)
        {
            let rel = display_relative(&p, root);
            out.push((rel, p, lang));
        }
    }
}

pub(super) fn mtime_stamp(meta: &fs::Metadata) -> (u64, u32) {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0))
}

/// Инкрементально обновляет кэш символов для workspace и возвращает отфильтрованные совпадения.
pub fn refresh_and_query(
    guard: &WorkspaceGuard,
    query: Option<&str>,
    path_prefix: Option<&str>,
    kind_filter: Option<SymbolKind>,
    limit: usize,
) -> Result<SymbolQueryResult> {
    let root_canon = guard
        .root()
        .canonicalize()
        .unwrap_or_else(|_| guard.root().to_path_buf());
    let norm_prefix = path_prefix
        .map(|p| p.trim().trim_start_matches("./").trim_end_matches('/'))
        .filter(|p| !p.is_empty() && *p != ".")
        .map(str::to_string);
    if let Some(ref pfx) = norm_prefix {
        guard.relative_segments(pfx, false)?;
    }

    let mut files = Vec::new();
    collect_indexable_files(guard.root(), guard.root(), &mut files);
    let files_scanned = files.len();

    let mut present_paths = HashSet::with_capacity(files.len());
    for (rel, _, _) in &files {
        present_paths.insert(rel.clone());
    }

    let mut files_reparsed = 0usize;
    let mut cache_hits = 0usize;
    let mut all_matched = Vec::new();

    let mut global = cache_lock().lock().unwrap_or_else(|p| p.into_inner());
    let ws_cache = global.entry(root_canon).or_default();
    ws_cache.retain(|k, _| present_paths.contains(k));

    let q_lower = query
        .map(|q| q.trim().to_ascii_lowercase())
        .filter(|q| !q.is_empty());

    for (rel, abs_path, lang) in files {
        let Ok(meta) = fs::metadata(&abs_path) else {
            continue;
        };
        let len = meta.len();
        let (mtime_secs, mtime_nanos) = mtime_stamp(&meta);

        let entry_symbols = if let Some(cached) = ws_cache.get(&rel)
            && cached.mtime_secs == mtime_secs
            && cached.mtime_nanos == mtime_nanos
            && cached.len == len
        {
            cache_hits += 1;
            cached.symbols.clone()
        } else {
            files_reparsed += 1;
            let parsed = match fs::read(&abs_path) {
                Ok(bytes) if !bytes.contains(&0) => match std::str::from_utf8(&bytes) {
                    Ok(text) => extract_symbols(&rel, lang, text),
                    Err(_) => Vec::new(),
                },
                _ => Vec::new(),
            };
            ws_cache.insert(
                rel.clone(),
                CachedFile {
                    mtime_secs,
                    mtime_nanos,
                    len,
                    symbols: parsed.clone(),
                },
            );
            parsed
        };

        if let Some(ref pfx) = norm_prefix
            && rel != *pfx
            && !rel.starts_with(&format!("{pfx}/"))
        {
            continue;
        }

        for sym in entry_symbols {
            if let Some(k) = kind_filter
                && sym.kind != k
            {
                continue;
            }
            if let Some(ref q) = q_lower
                && !sym.name.to_ascii_lowercase().contains(q)
                && !sym.signature.to_ascii_lowercase().contains(q)
            {
                continue;
            }
            all_matched.push(sym);
        }
    }

    let total_matched = all_matched.len();
    let truncated = total_matched > limit;
    all_matched.truncate(limit);

    Ok(SymbolQueryResult {
        files_scanned,
        files_reparsed,
        cache_hits,
        total_matched,
        truncated,
        symbols: all_matched,
    })
}

fn take_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(s.len());
    (end > 0).then_some(&s[..end])
}

fn clip_sig(line: &str) -> String {
    line.trim().chars().take(160).collect()
}

pub(super) fn extract_symbols(path: &str, lang: &str, text: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let t = raw.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("/*") {
            continue;
        }
        if t.starts_with('#') && lang != "c" {
            continue;
        }
        match lang {
            "rs" => extract_rust_line(path, line_no, t, &mut out),
            "py" => extract_python_line(path, line_no, t, &mut out),
            "ts" => extract_ts_line(path, line_no, t, &mut out),
            "go" => extract_go_line(path, line_no, t, &mut out),
            "c" => extract_c_line(path, line_no, raw, t, &mut out),
            "zig" => extract_zig_line(path, line_no, t, &mut out),
            "asm" => extract_asm_line(path, line_no, t, &mut out),
            "fortran" => extract_fortran_line(path, line_no, t, &mut out),
            _ => {}
        }
    }
    out
}

fn strip_rust_vis(mut t: &str) -> &str {
    if let Some(after) = t.strip_prefix("pub") {
        let rest = after.trim_start();
        if rest.starts_with('(')
            && let Some(close) = rest.find(')')
        {
            return rest[close + 1..].trim_start();
        }
        if after.starts_with(char::is_whitespace) {
            return rest;
        }
    }
    t = t.trim_start();
    t
}

fn extract_rust_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    let mut s = strip_rust_vis(t);
    for kw in ["async ", "unsafe ", "const ", "extern \"C\" ", "extern "] {
        if let Some(rest) = s.strip_prefix(kw) {
            if kw == "const " && !rest.starts_with("fn ") {
                break;
            }
            s = rest.trim_start();
        }
    }
    let parsed = if let Some(r) = s.strip_prefix("fn ") {
        take_ident(r).map(|n| (SymbolKind::Function, n.to_string()))
    } else if let Some(r) = s.strip_prefix("struct ") {
        take_ident(r).map(|n| (SymbolKind::Struct, n.to_string()))
    } else if let Some(r) = s.strip_prefix("enum ") {
        take_ident(r).map(|n| (SymbolKind::Enum, n.to_string()))
    } else if let Some(r) = s.strip_prefix("trait ") {
        take_ident(r).map(|n| (SymbolKind::Trait, n.to_string()))
    } else if let Some(r) = s.strip_prefix("mod ") {
        take_ident(r).map(|n| (SymbolKind::Module, n.to_string()))
    } else if let Some(r) = s.strip_prefix("type ") {
        take_ident(r).map(|n| (SymbolKind::TypeAlias, n.to_string()))
    } else if let Some(r) = s.strip_prefix("const ") {
        take_ident(r).map(|n| (SymbolKind::Const, n.to_string()))
    } else if let Some(r) = s.strip_prefix("impl")
        && r.starts_with([' ', '<'])
    {
        let head = r.trim_end_matches('{').trim();
        (!head.is_empty()).then(|| (SymbolKind::Impl, head.chars().take(80).collect()))
    } else {
        None
    };
    if let Some((kind, name)) = parsed {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind,
            name,
            signature: clip_sig(t),
        });
    }
}

fn extract_python_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    let s = t.strip_prefix("async ").unwrap_or(t);
    let parsed = if let Some(r) = s.strip_prefix("def ") {
        take_ident(r).map(|n| (SymbolKind::Function, n.to_string()))
    } else if let Some(r) = s.strip_prefix("class ") {
        take_ident(r).map(|n| (SymbolKind::Class, n.to_string()))
    } else {
        None
    };
    if let Some((kind, name)) = parsed {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind,
            name,
            signature: clip_sig(t),
        });
    }
}

fn extract_ts_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    let mut s = t;
    for kw in ["export default ", "export ", "declare ", "async "] {
        if let Some(rest) = s.strip_prefix(kw) {
            s = rest.trim_start();
        }
    }
    let parsed = if let Some(r) = s.strip_prefix("function ") {
        take_ident(r).map(|n| (SymbolKind::Function, n.to_string()))
    } else if let Some(r) = s.strip_prefix("class ") {
        take_ident(r).map(|n| (SymbolKind::Class, n.to_string()))
    } else if let Some(r) = s.strip_prefix("interface ") {
        take_ident(r).map(|n| (SymbolKind::Interface, n.to_string()))
    } else if let Some(r) = s.strip_prefix("type ") {
        take_ident(r).map(|n| (SymbolKind::TypeAlias, n.to_string()))
    } else if let Some(r) = s.strip_prefix("enum ") {
        take_ident(r).map(|n| (SymbolKind::Enum, n.to_string()))
    } else {
        None
    };
    if let Some((kind, name)) = parsed {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind,
            name,
            signature: clip_sig(t),
        });
    }
}

fn extract_go_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    let parsed = if let Some(r) = t.strip_prefix("func ") {
        let after_recv = if r.starts_with('(')
            && let Some(close) = r.find(')')
        {
            &r[close + 1..]
        } else {
            r
        };
        take_ident(after_recv).map(|n| (SymbolKind::Function, n.to_string()))
    } else if let Some(r) = t.strip_prefix("type ") {
        if let Some(name) = take_ident(r) {
            let after = r[name.len()..].trim_start();
            let kind = if after.starts_with("struct") {
                SymbolKind::Struct
            } else if after.starts_with("interface") {
                SymbolKind::Interface
            } else {
                SymbolKind::TypeAlias
            };
            Some((kind, name.to_string()))
        } else {
            None
        }
    } else {
        None
    };
    if let Some((kind, name)) = parsed {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind,
            name,
            signature: clip_sig(t),
        });
    }
}

fn extract_c_line(path: &str, line: usize, raw: &str, t: &str, out: &mut Vec<SymbolEntry>) {
    if t.starts_with("typedef struct") {
        if let Some(after) = t.strip_prefix("typedef struct")
            && let Some(name) = take_ident(after)
        {
            out.push(SymbolEntry {
                path: path.to_string(),
                line,
                kind: SymbolKind::Struct,
                name: name.to_string(),
                signature: clip_sig(t),
            });
            return;
        }
    } else if let Some(after) = t.strip_prefix("struct ")
        && t.contains('{')
        && let Some(name) = take_ident(after)
    {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind: SymbolKind::Struct,
            name: name.to_string(),
            signature: clip_sig(t),
        });
        return;
    }

    // Функции верхнего уровня C/C++: начинаются с колонки 0, содержат '(' и не заканчиваются ';'
    if !raw.starts_with(char::is_whitespace)
        && !t.ends_with(';')
        && !t.starts_with("if ")
        && !t.starts_with("for ")
        && !t.starts_with("while ")
        && !t.starts_with("switch ")
        && let Some(paren) = t.find('(')
    {
        let head = t[..paren].trim_end();
        if let Some(name) = head
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .filter(|n| {
                !n.is_empty() && !matches!(*n, "if" | "for" | "while" | "switch" | "return")
            })
            && head.contains(char::is_whitespace)
        {
            out.push(SymbolEntry {
                path: path.to_string(),
                line,
                kind: SymbolKind::Function,
                name: name.to_string(),
                signature: clip_sig(t),
            });
        }
    }
}

fn extract_zig_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    let mut s = t.strip_prefix("pub ").unwrap_or(t).trim_start();
    if let Some(rest) = s.strip_prefix("export ") {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix("extern ") {
        if let Some(after_q) = rest
            .strip_prefix('"')
            .and_then(|q| q.split_once('"'))
            .map(|x| x.1)
        {
            s = after_q.trim_start();
        } else {
            s = rest.trim_start();
        }
    }
    let parsed = if let Some(r) = s.strip_prefix("fn ") {
        take_ident(r).map(|n| (SymbolKind::Function, n.to_string()))
    } else if let Some(r) = s.strip_prefix("const ")
        && let Some(name) = take_ident(r)
    {
        if r.contains("= struct") {
            Some((SymbolKind::Struct, name.to_string()))
        } else if r.contains("= enum") {
            Some((SymbolKind::Enum, name.to_string()))
        } else {
            None
        }
    } else {
        None
    };
    if let Some((kind, name)) = parsed {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind,
            name,
            signature: clip_sig(t),
        });
    }
}

fn extract_asm_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    if t.starts_with(';') {
        return;
    }
    if let Some(rest) = t
        .strip_prefix(".globl ")
        .or_else(|| t.strip_prefix(".global "))
        .or_else(|| t.strip_prefix("global "))
        && let Some(name) = take_ident(rest)
    {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind: SymbolKind::Function,
            name: name.to_string(),
            signature: clip_sig(t),
        });
        return;
    }
    if let Some((label, _)) = t.split_once(':')
        && !label.contains(char::is_whitespace)
        && !label.starts_with('.')
        && let Some(name) = take_ident(label)
        && name == label
    {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind: SymbolKind::Function,
            name: name.to_string(),
            signature: clip_sig(t),
        });
    }
}

fn extract_fortran_line(path: &str, line: usize, t: &str, out: &mut Vec<SymbolEntry>) {
    if t.starts_with('!') {
        return;
    }
    let lower = t.to_ascii_lowercase();
    let mut s_idx = 0usize;
    for pfx in ["pure ", "elemental ", "recursive "] {
        if lower[s_idx..].starts_with(pfx) {
            s_idx += pfx.len();
        }
    }
    let rem_lower = &lower[s_idx..];
    let rem_orig = &t[s_idx..];
    let parsed = if rem_lower.starts_with("subroutine ") {
        take_ident(&rem_orig[11..]).map(|n| (SymbolKind::Function, n.to_string()))
    } else if rem_lower.starts_with("function ") {
        take_ident(&rem_orig[9..]).map(|n| (SymbolKind::Function, n.to_string()))
    } else if rem_lower.starts_with("module ") && !rem_lower.starts_with("module procedure ") {
        take_ident(&rem_orig[7..]).map(|n| (SymbolKind::Module, n.to_string()))
    } else {
        None
    };
    if let Some((kind, name)) = parsed {
        out.push(SymbolEntry {
            path: path.to_string(),
            line,
            kind,
            name,
            signature: clip_sig(t),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_symbol_index_extracts_and_caches_hits() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("lib.rs"),
            "pub struct Engine { pub x: i32 }\npub fn compute_orbit(x: i32) -> i32 { x + 1 }\n",
        )
        .unwrap();
        fs::write(
            src.join("helper.py"),
            "class Planner:\n    pass\ndef run_step(val):\n    return val\n",
        )
        .unwrap();
        fs::write(
            src.join("math.c"),
            "int add_nums(int a, int b) {\n    return a + b;\n}\n",
        )
        .unwrap();

        let guard = WorkspaceGuard::new(tmp.path()).unwrap();
        let first = refresh_and_query(&guard, None, None, None, 50).unwrap();
        assert_eq!(first.files_scanned, 3);
        assert_eq!(first.files_reparsed, 3);
        assert_eq!(first.cache_hits, 0);
        assert!(
            first
                .symbols
                .iter()
                .any(|s| s.name == "Engine" && s.kind == SymbolKind::Struct)
        );
        assert!(
            first
                .symbols
                .iter()
                .any(|s| s.name == "compute_orbit" && s.kind == SymbolKind::Function)
        );
        assert!(
            first
                .symbols
                .iter()
                .any(|s| s.name == "Planner" && s.kind == SymbolKind::Class)
        );
        assert!(
            first
                .symbols
                .iter()
                .any(|s| s.name == "add_nums" && s.kind == SymbolKind::Function)
        );

        // Повторный запрос без изменений должен попасть в кэш.
        let second = refresh_and_query(&guard, Some("compute_orbit"), None, None, 50).unwrap();
        assert_eq!(second.cache_hits, 3);
        assert_eq!(second.files_reparsed, 0);
        assert_eq!(second.total_matched, 1);
        assert_eq!(second.symbols[0].name, "compute_orbit");

        // Изменение длины/времени файла переиндексирует только изменённый файл.
        fs::write(
            src.join("helper.py"),
            "class Planner:\n    pass\ndef run_step_v2(val):\n    return val * 2\n",
        )
        .unwrap();
        let third = refresh_and_query(&guard, Some("run_step_v2"), None, None, 50).unwrap();
        assert_eq!(third.files_reparsed, 1);
        assert_eq!(third.cache_hits, 2);
        assert_eq!(third.total_matched, 1);
    }

    #[test]
    fn extracts_zig_asm_and_fortran_symbols() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("kernel.zig"),
            "pub const State = struct { v: u32 };\npub fn step_orbit(x: u32) u32 { return x; }\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("fast.S"),
            ".globl asm_dot\nasm_dot:\n    ret\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join("solver.f90"),
            "module thrust_mod\ncontains\nsubroutine rk4_step(y)\nend subroutine\nend module\n",
        )
        .unwrap();

        let guard = WorkspaceGuard::new(tmp.path()).unwrap();
        let res = refresh_and_query(&guard, None, None, None, 50).unwrap();
        let names: Vec<&str> = res.symbols.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"State"));
        assert!(names.contains(&"step_orbit"));
        assert!(names.contains(&"asm_dot"));
        assert!(names.contains(&"thrust_mod"));
        assert!(names.contains(&"rk4_step"));
    }
}
