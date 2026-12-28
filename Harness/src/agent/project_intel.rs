//! Движок персистентной проектной памяти и графа зависимостей KAIC (Project Intelligence Engine).
//! Работает полностью локально без обязательных облачных эмбеддингов:
//! - Инкрементально индексирует исходники (SHA-256 + mtime/len кэш), не заходя в `.git`/симлинки/секреты;
//! - Строит граф импортов/зависимостей, карту тест ↔ реализация, профиль сборочных систем и Git-контекст;
//! - Ведёт персистентные архитектурные заметки/ограничения с автоматической инвалидацией при изменении кода;
//! - Выполняет гибридный локальный retrieval (BM25 + символы + зависимости) в границе недоверенного evidence.

use super::observability::now_epoch_ms;
use super::policy::{WorkspaceGuard, is_sensitive_path};
use super::repo_index::{SymbolEntry, collect_indexable_files, extract_symbols, mtime_stamp};
use crate::storage;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildSystemKind {
    Cargo,
    CMake,
    Make,
    Python,
    Node,
    Zig,
    Go,
    Mixed,
    #[default]
    Unknown,
}

impl BuildSystemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::CMake => "cmake",
            Self::Make => "make",
            Self::Python => "python",
            Self::Node => "node",
            Self::Zig => "zig",
            Self::Go => "go",
            Self::Mixed => "mixed",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeNoteKind {
    ArchitecturalDecision,
    FixedDefect,
    CompatibilityConstraint,
}

impl KnowledgeNoteKind {
    pub fn parse_str(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "decision" | "architecture" | "architectural_decision" | "adr" => {
                Ok(Self::ArchitecturalDecision)
            }
            "fix" | "defect" | "fixed_defect" | "bug" => Ok(Self::FixedDefect),
            "constraint" | "compatibility" | "compatibility_constraint" => {
                Ok(Self::CompatibilityConstraint)
            }
            other => anyhow::bail!(
                "Неизвестный тип заметки «{other}» (ожидалось: decision, fixed_defect, constraint)"
            ),
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::ArchitecturalDecision => "решение",
            Self::FixedDefect => "исправление",
            Self::CompatibilityConstraint => "ограничение",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnowledgeNote {
    pub id: String,
    pub kind: KnowledgeNoteKind,
    pub summary: String,
    #[serde(default)]
    pub related_files: Vec<String>,
    #[serde(default)]
    pub file_hashes: BTreeMap<String, String>,
    pub stale: bool,
    pub created_epoch_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfiEdge {
    pub source_file: String,
    pub target_hint: String,
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchitecturalBoundary {
    pub module_root: String,
    pub file_count: usize,
    pub public_symbols: usize,
    #[serde(default)]
    pub depends_on_modules: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEntry {
    pub path: String,
    pub line: usize,
    pub severity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIntel {
    pub path: String,
    pub language: String,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub len: u64,
    pub sha256: String,
    pub is_test: bool,
    pub line_count: usize,
    #[serde(default)]
    pub symbols: Vec<SymbolEntry>,
    #[serde(default)]
    pub imports: Vec<String>,
    #[serde(default)]
    pub calls: Vec<String>,
    #[serde(default)]
    pub ffi_hints: Vec<String>,
    #[serde(default)]
    pub term_freqs: BTreeMap<String, u16>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitContextSummary {
    pub is_git_repo: bool,
    pub branch: Option<String>,
    #[serde(default)]
    pub recent_commits: Vec<String>,
    #[serde(default)]
    pub hot_files: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshStats {
    pub files_total: usize,
    pub files_reparsed: usize,
    pub cache_hits: usize,
    pub notes_invalidated: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectIntelligenceIndex {
    pub version: u32,
    pub workspace: String,
    pub build_system: BuildSystemKind,
    #[serde(default)]
    pub build_files: Vec<String>,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub files: BTreeMap<String, FileIntel>,
    /// Прямой граф: файл -> связанные файлы проекта, от которых он зависит.
    #[serde(default)]
    pub dependencies: BTreeMap<String, Vec<String>>,
    /// Обратный граф: файл -> файлы проекта, которые импортируют/включают его.
    #[serde(default)]
    pub dependents: BTreeMap<String, Vec<String>>,
    /// Реализация -> связанные тестовые файлы.
    #[serde(default)]
    pub test_links: BTreeMap<String, Vec<String>>,
    /// Лёгкий граф вызовов: символ -> вызываемые символы репозитория.
    #[serde(default)]
    pub call_edges: BTreeMap<String, Vec<String>>,
    /// Межъязыковые FFI-ссылки (`extern "C"`, `@cImport`, `ctypes`, `bind(C)`).
    #[serde(default)]
    pub ffi_edges: Vec<FfiEdge>,
    /// Вычисленные архитектурные границы модулей.
    #[serde(default)]
    pub boundaries: Vec<ArchitecturalBoundary>,
    /// История диагностик компилятора / LSP (последние 100).
    #[serde(default)]
    pub diagnostics: Vec<DiagnosticEntry>,
    #[serde(default)]
    pub git: GitContextSummary,
    #[serde(default)]
    pub notes: Vec<KnowledgeNote>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievedFileHit {
    pub path: String,
    pub score_milli: u32,
    pub reason: String,
    pub line_count: usize,
    pub is_test: bool,
    pub top_symbols: Vec<String>,
    pub linked_tests: Vec<String>,
    pub imports: Vec<String>,
    pub used_by: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievedContext {
    pub build_system: BuildSystemKind,
    pub query: String,
    pub files_considered: usize,
    pub hits: Vec<RetrievedFileHit>,
    pub active_notes: Vec<KnowledgeNote>,
    pub stale_notes_count: usize,
    pub framed_context: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangeImpactReport {
    pub target_files: Vec<String>,
    pub direct_dependents: Vec<String>,
    pub transitive_dependents: Vec<String>,
    pub impacted_tests: Vec<String>,
    pub suggested_checks: Vec<String>,
    pub active_constraints: Vec<KnowledgeNote>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn intel_file_path(storage_dir: &Path, workspace: &Path) -> PathBuf {
    let canon = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let key = &sha256_hex(canon.to_string_lossy().as_bytes())[..16];
    storage_dir.join(format!("project-intel-{key}.json"))
}

fn detect_build_system(root: &Path) -> (BuildSystemKind, Vec<String>) {
    let candidates = [
        ("Cargo.toml", BuildSystemKind::Cargo),
        ("Harness/Cargo.toml", BuildSystemKind::Cargo),
        ("CMakeLists.txt", BuildSystemKind::CMake),
        ("Makefile", BuildSystemKind::Make),
        ("GNUmakefile", BuildSystemKind::Make),
        ("pyproject.toml", BuildSystemKind::Python),
        ("setup.py", BuildSystemKind::Python),
        ("requirements.txt", BuildSystemKind::Python),
        ("package.json", BuildSystemKind::Node),
        ("build.zig", BuildSystemKind::Zig),
        ("go.mod", BuildSystemKind::Go),
    ];
    let mut found_files = Vec::new();
    let mut kinds = Vec::new();
    for (rel, kind) in candidates {
        if root.join(rel).is_file() {
            found_files.push(rel.to_string());
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
    }
    let overall = match kinds.len() {
        0 => BuildSystemKind::Unknown,
        1 => kinds[0],
        _ => BuildSystemKind::Mixed,
    };
    (overall, found_files)
}

fn is_test_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.starts_with("test_")
        || lower.contains("/test_")
        || lower.contains("_test.")
        || lower.contains("_tests.")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.ends_with("tests.rs")
}

fn tokenize_terms(text: &str) -> BTreeMap<String, u16> {
    let mut freqs: BTreeMap<String, u16> = BTreeMap::new();
    for tok in text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 2 && s.len() <= 64)
    {
        let lower = tok.to_ascii_lowercase();
        let count = freqs.entry(lower).or_insert(0);
        *count = count.saturating_add(1);
        // Разбиваем CamelCase/snake_case на подтокены для лучшего локального поиска.
        for sub in tok.split('_').filter(|p| p.len() >= 2) {
            let sub_l = sub.to_ascii_lowercase();
            let c2 = freqs.entry(sub_l).or_insert(0);
            *c2 = c2.saturating_add(1);
        }
    }
    if freqs.len() > 256 {
        let mut pairs: Vec<(String, u16)> = freqs.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        pairs.truncate(256);
        pairs.into_iter().collect()
    } else {
        freqs
    }
}

fn tokenize_query(query: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for tok in query
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|s| s.len() >= 2)
    {
        let l = tok.to_ascii_lowercase();
        if seen.insert(l.clone()) {
            out.push(l);
        }
        for sub in tok.split('_').filter(|s| s.len() >= 2) {
            let sl = sub.to_ascii_lowercase();
            if seen.insert(sl.clone()) {
                out.push(sl);
            }
        }
    }
    out
}

fn extract_raw_import_targets(lang: &str, text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for raw_line in text.lines() {
        let t = raw_line.trim();
        match lang {
            "rs" => {
                if let Some(rest) = t
                    .strip_prefix("use ")
                    .or_else(|| t.strip_prefix("pub use "))
                {
                    let cleaned = rest.trim_end_matches(';').trim();
                    for seg in cleaned.split([',', '{', '}']) {
                        let s = seg.trim();
                        if let Some(after) = s
                            .strip_prefix("crate::")
                            .or_else(|| s.strip_prefix("super::"))
                        {
                            if let Some(head) = after.split("::").next() {
                                let name = head.trim();
                                if !name.is_empty() && name != "*" {
                                    refs.push(name.to_string());
                                }
                            }
                        }
                    }
                } else if let Some(rest) = t
                    .strip_prefix("mod ")
                    .or_else(|| t.strip_prefix("pub mod "))
                {
                    if let Some(name) = rest.strip_suffix(';').map(str::trim)
                        && !name.is_empty()
                    {
                        refs.push(name.to_string());
                    }
                }
            }
            "py" => {
                if let Some(rest) = t.strip_prefix("from ") {
                    if let Some((pkg, _)) = rest.split_once(" import ") {
                        refs.push(pkg.trim().trim_start_matches('.').to_string());
                    }
                } else if let Some(rest) = t.strip_prefix("import ") {
                    for part in rest.split(',') {
                        let mod_name = part.split_whitespace().next().unwrap_or("").trim();
                        if !mod_name.is_empty() {
                            refs.push(mod_name.to_string());
                        }
                    }
                }
            }
            "c" => {
                if let Some(rest) = t.strip_prefix("#include") {
                    let s = rest.trim();
                    if let Some(inner) = s.strip_prefix('"').and_then(|r| r.split('"').next()) {
                        refs.push(inner.to_string());
                    }
                }
            }
            "ts" => {
                if t.starts_with("import ") || t.contains("require(") {
                    for quote in ['"', '\''] {
                        if let Some((_, after)) = t.split_once(quote)
                            && let Some((spec, _)) = after.split_once(quote)
                            && spec.starts_with('.')
                        {
                            refs.push(spec.to_string());
                        }
                    }
                }
            }
            "go" => {
                if t.starts_with('"') && t.ends_with('"') && t.len() > 2 {
                    refs.push(t.trim_matches('"').to_string());
                }
            }
            "zig" => {
                for marker in ["@import(\"", "@cInclude(\""] {
                    if let Some((_, after)) = t.split_once(marker)
                        && let Some((spec, _)) = after.split_once('"')
                        && !spec.is_empty()
                    {
                        refs.push(spec.to_string());
                    }
                }
            }
            "asm" => {
                if let Some(rest) = t
                    .strip_prefix(".include ")
                    .or_else(|| t.strip_prefix("%include "))
                {
                    for quote in ['"', '\''] {
                        if let Some((_, after)) = rest.split_once(quote)
                            && let Some((spec, _)) = after.split_once(quote)
                        {
                            refs.push(spec.to_string());
                        }
                    }
                }
            }
            "fortran" => {
                let low = t.to_ascii_lowercase();
                if let Some(rest) = low.strip_prefix("use ") {
                    let mod_name = rest.split([',', ' ', '!']).next().unwrap_or("").trim();
                    if !mod_name.is_empty() {
                        refs.push(mod_name.to_string());
                    }
                } else if low.starts_with("include ") {
                    for quote in ['"', '\''] {
                        if let Some((_, after)) = t.split_once(quote)
                            && let Some((spec, _)) = after.split_once(quote)
                        {
                            refs.push(spec.to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    refs
}

fn extract_call_and_ffi_hints(lang: &str, text: &str) -> (Vec<String>, Vec<String>) {
    let mut calls = BTreeSet::new();
    let mut ffi = BTreeSet::new();
    for raw in text.lines() {
        let t = raw.trim();
        if t.contains("extern \"C\"")
            || t.contains("#[no_mangle]")
            || t.contains("@cImport")
            || t.contains("ctypes.")
            || t.to_ascii_lowercase().contains("bind(c")
        {
            ffi.insert(t.chars().take(120).collect::<String>());
        }
        // Находим вызовы вида `ident(` без лишней привязки к AST; отфильтруем ключевые слова и объявления.
        let bytes = t.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'(' && i > 0 {
                let mut start = i;
                while start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_')
                {
                    start -= 1;
                }
                if start < i {
                    let name = &t[start..i];
                    let is_kw = matches!(
                        name,
                        "if" | "for"
                            | "while"
                            | "match"
                            | "switch"
                            | "return"
                            | "sizeof"
                            | "alignof"
                            | "def"
                            | "fn"
                            | "pub"
                            | "function"
                            | "subroutine"
                    );
                    let decl_pfx = t[..start].trim_end();
                    let is_decl = decl_pfx.ends_with("fn")
                        || decl_pfx.ends_with("def")
                        || decl_pfx.ends_with("function")
                        || decl_pfx.ends_with("subroutine");
                    if !is_kw && !is_decl && name.len() >= 2 && name.len() <= 64 {
                        calls.insert(name.to_string());
                    }
                }
            } else if lang == "asm"
                && (t.starts_with("call ") || t.starts_with("bl "))
                && let Some(sym) = t.split_whitespace().nth(1)
            {
                let clean = sym.trim_end_matches([',', ';']);
                if !clean.is_empty() {
                    calls.insert(clean.to_string());
                }
            }
            i += 1;
        }
    }
    (
        calls.into_iter().take(64).collect(),
        ffi.into_iter().take(16).collect(),
    )
}

fn resolve_import_target(
    source_rel: &str,
    lang: &str,
    spec: &str,
    known_paths: &HashSet<String>,
) -> Option<String> {
    let parent_dir = Path::new(source_rel).parent().unwrap_or(Path::new(""));
    let mut candidates = Vec::new();
    match lang {
        "rs" => {
            candidates.push(parent_dir.join(format!("{spec}.rs")));
            candidates.push(parent_dir.join(spec).join("mod.rs"));
            candidates.push(PathBuf::from(format!("src/{spec}.rs")));
            candidates.push(PathBuf::from(format!("src/{spec}/mod.rs")));
            candidates.push(PathBuf::from(format!("src/agent/{spec}.rs")));
        }
        "py" => {
            let slashed = spec.replace('.', "/");
            candidates.push(parent_dir.join(format!("{slashed}.py")));
            candidates.push(parent_dir.join(&slashed).join("__init__.py"));
            candidates.push(PathBuf::from(format!("{slashed}.py")));
        }
        "c" => {
            candidates.push(parent_dir.join(spec));
            candidates.push(PathBuf::from(spec));
            candidates.push(PathBuf::from("include").join(spec));
            candidates.push(PathBuf::from("src").join(spec));
        }
        "ts" => {
            let clean = spec.trim_start_matches("./");
            for ext in ["", ".ts", ".tsx", ".js", ".jsx", "/index.ts", "/index.js"] {
                candidates.push(parent_dir.join(format!("{clean}{ext}")));
            }
        }
        "zig" => {
            candidates.push(parent_dir.join(spec));
            candidates.push(PathBuf::from(spec));
            candidates.push(PathBuf::from("src").join(spec));
        }
        "asm" => {
            candidates.push(parent_dir.join(spec));
            candidates.push(PathBuf::from(spec));
        }
        "fortran" => {
            candidates.push(parent_dir.join(spec));
            candidates.push(parent_dir.join(format!("{spec}.f90")));
            candidates.push(PathBuf::from(format!("{spec}.f90")));
            candidates.push(PathBuf::from(format!("src/{spec}.f90")));
        }
        _ => {}
    }

    for cand in candidates {
        // Нормализация без выхода за пределы workspace
        let mut parts: Vec<String> = Vec::new();
        for comp in cand.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                std::path::Component::Normal(s) => {
                    parts.push(s.to_string_lossy().into_owned());
                }
                _ => {}
            }
        }
        let norm = parts.join("/");
        if norm != source_rel && known_paths.contains(&norm) {
            return Some(norm);
        }
    }
    None
}

fn find_ancestor_git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn read_git_summary(root: &Path) -> GitContextSummary {
    let Some(git_root) = find_ancestor_git_root(root) else {
        return GitContextSummary::default();
    };
    let common_args = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
    ];
    let branch = Command::new("git")
        .args(common_args)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&git_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());

    let log_out = Command::new("git")
        .args(common_args)
        .args([
            "log",
            "-n",
            "12",
            "--name-only",
            "--pretty=format:__COMMIT__%h %s",
        ])
        .current_dir(&git_root)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    let mut commits = Vec::new();
    let mut hot_counts: HashMap<String, usize> = HashMap::new();
    for line in log_out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(c) = line.strip_prefix("__COMMIT__") {
            commits.push(c.chars().take(100).collect());
        } else if !is_sensitive_path(&git_root.join(line), &git_root, false) {
            *hot_counts.entry(line.to_string()).or_insert(0) += 1;
        }
    }
    let mut hot_pairs: Vec<(String, usize)> = hot_counts.into_iter().collect();
    hot_pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let hot_files = hot_pairs.into_iter().take(8).map(|(p, _)| p).collect();

    GitContextSummary {
        is_git_repo: true,
        branch,
        recent_commits: commits,
        hot_files,
    }
}

fn stem_key(path: &str) -> String {
    let fname = Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    fname
        .trim_start_matches("test_")
        .trim_end_matches("_tests")
        .trim_end_matches("_test")
        .trim_end_matches(".test")
        .trim_end_matches(".spec")
        .to_string()
}

impl ProjectIntelligenceIndex {
    pub fn empty(workspace: &Path) -> Self {
        let (build_system, build_files) = detect_build_system(workspace);
        Self {
            version: 1,
            workspace: workspace.display().to_string(),
            build_system,
            build_files,
            updated_at_ms: now_epoch_ms(),
            files: BTreeMap::new(),
            dependencies: BTreeMap::new(),
            dependents: BTreeMap::new(),
            test_links: BTreeMap::new(),
            call_edges: BTreeMap::new(),
            ffi_edges: Vec::new(),
            boundaries: Vec::new(),
            diagnostics: Vec::new(),
            git: GitContextSummary::default(),
            notes: Vec::new(),
        }
    }

    /// Загружает сохранённый индекс из `storage_dir` (или создаёт новый) и инкрементально обновляет изменённые файлы.
    pub fn load_or_build(guard: &WorkspaceGuard, storage_dir: Option<&Path>) -> Result<Self> {
        let mut idx = if let Some(dir) = storage_dir {
            let path = intel_file_path(dir, guard.root());
            storage::load_json::<Self>(&path).unwrap_or_else(|_| Self::empty(guard.root()))
        } else {
            Self::empty(guard.root())
        };
        let _ = idx.refresh(guard)?;
        if let Some(dir) = storage_dir {
            let _ = idx.save(dir, guard.root());
        }
        Ok(idx)
    }

    pub fn save(&self, storage_dir: &Path, workspace: &Path) -> Result<PathBuf> {
        fs::create_dir_all(storage_dir)?;
        let path = intel_file_path(storage_dir, workspace);
        storage::save_json(&path, self)?;
        Ok(path)
    }

    /// Инкрементально сканирует workspace, перестраивает граф зависимостей/тестов и инвалидирует устаревшие заметки.
    pub fn refresh(&mut self, guard: &WorkspaceGuard) -> Result<RefreshStats> {
        let (build_system, build_files) = detect_build_system(guard.root());
        self.build_system = build_system;
        self.build_files = build_files;
        self.git = read_git_summary(guard.root());

        let mut collected = Vec::new();
        collect_indexable_files(guard.root(), guard.root(), &mut collected);
        let present: HashSet<String> = collected.iter().map(|(r, _, _)| r.clone()).collect();
        self.files.retain(|k, _| present.contains(k));

        let mut reparsed = 0usize;
        let mut cache_hits = 0usize;

        for (rel, abs_path, lang) in collected {
            let Ok(meta) = fs::metadata(&abs_path) else {
                continue;
            };
            let len = meta.len();
            let (mtime_secs, mtime_nanos) = mtime_stamp(&meta);
            let unchanged = self.files.get(&rel).is_some_and(|cached| {
                cached.mtime_secs == mtime_secs
                    && cached.mtime_nanos == mtime_nanos
                    && cached.len == len
            });
            if unchanged {
                cache_hits += 1;
                continue;
            }
            reparsed += 1;
            let Ok(bytes) = fs::read(&abs_path) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let sha256 = sha256_hex(&bytes);
            let text = String::from_utf8_lossy(&bytes);
            let line_count = text.lines().count();
            let symbols = extract_symbols(&rel, lang, &text);
            let raw_imports = extract_raw_import_targets(lang, &text);
            let (calls, ffi_hints) = extract_call_and_ffi_hints(lang, &text);
            let term_freqs = tokenize_terms(&format!("{rel}\n{text}"));

            self.files.insert(
                rel.clone(),
                FileIntel {
                    path: rel.clone(),
                    language: lang.to_string(),
                    mtime_secs,
                    mtime_nanos,
                    len,
                    sha256,
                    is_test: is_test_path(&rel),
                    line_count,
                    symbols,
                    imports: raw_imports,
                    calls,
                    ffi_hints,
                    term_freqs,
                },
            );
        }

        // Разрешаем зависимости в графе после обновления всех файлов.
        let mut deps_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut rev_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (rel, f) in &self.files {
            let mut resolved = BTreeSet::new();
            for spec in &f.imports {
                if let Some(target) = resolve_import_target(rel, &f.language, spec, &present) {
                    rev_map
                        .entry(target.clone())
                        .or_default()
                        .insert(rel.clone());
                    resolved.insert(target);
                }
            }
            if !resolved.is_empty() {
                deps_map.insert(rel.clone(), resolved.into_iter().collect());
            }
        }
        self.dependencies = deps_map;
        self.dependents = rev_map
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();

        // Карта тест <-> реализация (по прямым зависимостям + совпадению базового имени модуля).
        let mut impl_by_stem: HashMap<String, Vec<String>> = HashMap::new();
        for (rel, f) in &self.files {
            if !f.is_test {
                impl_by_stem
                    .entry(stem_key(rel))
                    .or_default()
                    .push(rel.clone());
            }
        }
        let mut tests_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (rel, f) in &self.files {
            if !f.is_test {
                continue;
            }
            if let Some(direct) = self.dependencies.get(rel) {
                for tgt in direct {
                    if self.files.get(tgt).is_some_and(|tf| !tf.is_test) {
                        tests_map
                            .entry(tgt.clone())
                            .or_default()
                            .insert(rel.clone());
                    }
                }
            }
            let st = stem_key(rel);
            if !st.is_empty()
                && let Some(impls) = impl_by_stem.get(&st)
            {
                for tgt in impls {
                    tests_map
                        .entry(tgt.clone())
                        .or_default()
                        .insert(rel.clone());
                }
            }
        }
        self.test_links = tests_map
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();

        self.rebuild_call_ffi_and_boundaries();

        // Автоматическая инвалидация заметок при изменении или удалении связанных файлов.
        let mut notes_invalidated = 0usize;
        for note in &mut self.notes {
            if note.stale || note.file_hashes.is_empty() {
                continue;
            }
            let drifted = note.file_hashes.iter().any(|(path, old_sha)| {
                self.files
                    .get(path)
                    .is_none_or(|cur| cur.sha256 != *old_sha)
            });
            if drifted {
                note.stale = true;
                notes_invalidated += 1;
            }
        }

        self.updated_at_ms = now_epoch_ms();
        Ok(RefreshStats {
            files_total: self.files.len(),
            files_reparsed: reparsed,
            cache_hits,
            notes_invalidated,
        })
    }

    pub fn record_note(
        &mut self,
        guard: &WorkspaceGuard,
        kind: KnowledgeNoteKind,
        summary: &str,
        related_files: &[String],
    ) -> Result<KnowledgeNote> {
        let mut hashes = BTreeMap::new();
        let mut normalized = Vec::new();
        for raw in related_files {
            let (rel, sha) = guard.hash_file_no_follow(raw)?;
            hashes.insert(rel.clone(), sha);
            normalized.push(rel);
        }
        let note = KnowledgeNote {
            id: format!("note-{}", self.notes.len() + 1),
            kind,
            summary: summary.trim().chars().take(400).collect(),
            related_files: normalized,
            file_hashes: hashes,
            stale: false,
            created_epoch_secs: storage::epoch_now().unwrap_or(0),
        };
        self.notes.push(note.clone());
        Ok(note)
    }

    /// Гибридный локальный retrieval: лексический BM25 + совпадение символов + расширение на 1 хоп по графу зависимостей/тестов.
    pub fn retrieve_focused_context(
        &self,
        query: &str,
        max_files: usize,
        max_chars: usize,
    ) -> RetrievedContext {
        let q_terms = tokenize_query(query);
        let n_docs = self.files.len().max(1) as f64;
        let avg_len = (self
            .files
            .values()
            .map(|f| {
                f.term_freqs
                    .values()
                    .map(|&c| usize::from(c))
                    .sum::<usize>()
            })
            .sum::<usize>() as f64
            / n_docs)
            .max(1.0);

        let mut doc_freq: HashMap<&str, usize> = HashMap::new();
        for qt in &q_terms {
            let df = self
                .files
                .values()
                .filter(|f| f.term_freqs.contains_key(qt))
                .count();
            doc_freq.insert(qt.as_str(), df);
        }

        let k1 = 1.5_f64;
        let b = 0.75_f64;
        let mut scored: Vec<(String, f64, String)> = Vec::with_capacity(self.files.len());
        let mut score_by_path: HashMap<String, f64> = HashMap::new();

        for (rel, f) in &self.files {
            let doc_len = f
                .term_freqs
                .values()
                .map(|&c| usize::from(c))
                .sum::<usize>()
                .max(1) as f64;
            let mut score = 0.0_f64;
            let mut reasons = Vec::new();
            let rel_lower = rel.to_ascii_lowercase();

            for qt in &q_terms {
                let tf = f.term_freqs.get(qt).copied().unwrap_or(0) as f64;
                if tf > 0.0 {
                    let df = *doc_freq.get(qt.as_str()).unwrap_or(&0) as f64;
                    let idf = ((n_docs - df + 0.5) / (df + 0.5) + 1.0).ln();
                    let denom = tf + k1 * (1.0 - b + b * (doc_len / avg_len));
                    score += idf * ((tf * (k1 + 1.0)) / denom);
                }
                if rel_lower.contains(qt) {
                    score += 1.6;
                    if !reasons.contains(&"path") {
                        reasons.push("path");
                    }
                }
                if f.symbols
                    .iter()
                    .any(|s| s.name.to_ascii_lowercase().contains(qt))
                {
                    score += 2.2;
                    if !reasons.contains(&"symbol") {
                        reasons.push("symbol");
                    }
                }
            }
            if score > 0.0 {
                if reasons.is_empty() {
                    reasons.push("bm25");
                }
                score_by_path.insert(rel.clone(), score);
                scored.push((rel.clone(), score, reasons.join("+")));
            }
        }

        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        // Расширение на 1 хоп: добавляем ключевые зависимости и связанные тесты топ-кандидатов.
        let seed_paths: Vec<(String, f64)> = scored
            .iter()
            .take(2)
            .map(|(p, s, _)| (p.clone(), *s))
            .collect();
        for (seed, seed_score) in seed_paths {
            let mut neighbors = Vec::new();
            if let Some(deps) = self.dependencies.get(&seed) {
                for d in deps {
                    neighbors.push((d.clone(), "dep_1hop"));
                }
            }
            if let Some(revs) = self.dependents.get(&seed) {
                for r in revs {
                    neighbors.push((r.clone(), "dependent_1hop"));
                }
            }
            if let Some(tests) = self.test_links.get(&seed) {
                for t in tests {
                    neighbors.push((t.clone(), "linked_test"));
                }
            }
            for (nb, tag) in neighbors {
                let nb_score = seed_score * 0.55;
                if let Some(cur) = score_by_path.get_mut(&nb) {
                    *cur = cur.max(nb_score);
                } else {
                    score_by_path.insert(nb.clone(), nb_score);
                    scored.push((nb, nb_score, tag.into()));
                }
            }
        }

        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(max_files.max(1));

        let hits: Vec<RetrievedFileHit> = scored
            .into_iter()
            .filter_map(|(path, sc, reason)| {
                let f = self.files.get(&path)?;
                let top_symbols = f
                    .symbols
                    .iter()
                    .take(5)
                    .map(|s| format!("{} {}", s.kind.as_str(), s.name))
                    .collect();
                Some(RetrievedFileHit {
                    path: path.clone(),
                    score_milli: (sc * 1000.0).round().clamp(0.0, u32::MAX as f64) as u32,
                    reason,
                    line_count: f.line_count,
                    is_test: f.is_test,
                    top_symbols,
                    linked_tests: self.test_links.get(&path).cloned().unwrap_or_default(),
                    imports: self.dependencies.get(&path).cloned().unwrap_or_default(),
                    used_by: self.dependents.get(&path).cloned().unwrap_or_default(),
                })
            })
            .collect();

        let active_notes: Vec<KnowledgeNote> =
            self.notes.iter().filter(|n| !n.stale).cloned().collect();
        let stale_notes_count = self.notes.iter().filter(|n| n.stale).count();

        let mut text = format!(
            "[KAIC PROJECT INTELLIGENCE | EVIDENCE ONLY — VERIFY AGAINST SOURCE FILES]\nBuild: {} · Files indexed: {}",
            self.build_system.as_str(),
            self.files.len()
        );
        if let Some(ref br) = self.git.branch {
            text.push_str(&format!(" · Git branch: {br}"));
        }
        for hit in &hits {
            text.push_str(&format!(
                "\n• {} ({} lines, match={})",
                hit.path, hit.line_count, hit.reason
            ));
            if !hit.top_symbols.is_empty() {
                text.push_str(&format!(" | sym: {}", hit.top_symbols.join(", ")));
            }
            if !hit.imports.is_empty() {
                text.push_str(&format!(" | deps: {}", hit.imports.join(", ")));
            }
            if !hit.linked_tests.is_empty() {
                text.push_str(&format!(" | tests: {}", hit.linked_tests.join(", ")));
            }
        }
        let mut recent_diag_notes = Vec::new();
        for d in self.diagnostics.iter().rev() {
            if hits.iter().any(|h| h.path == d.path) {
                recent_diag_notes.push(d);
                if recent_diag_notes.len() >= 4 {
                    break;
                }
            }
        }
        for d in recent_diag_notes {
            text.push_str(&format!(
                "\n• Diag [{}] {}:{}: {}",
                d.severity, d.path, d.line, d.message
            ));
        }
        for note in active_notes.iter().take(4) {
            text.push_str(&format!(
                "\n• Note [{}]: {} (files: {})",
                note.kind.label_ru(),
                note.summary,
                note.related_files.join(", ")
            ));
        }
        text.push_str("\n[END KAIC PROJECT INTELLIGENCE]");

        if text.chars().count() > max_chars.max(256) {
            let truncated: String = text.chars().take(max_chars.max(256) - 36).collect();
            text = format!("{truncated}\n…[END KAIC PROJECT INTELLIGENCE]");
        }

        RetrievedContext {
            build_system: self.build_system,
            query: query.to_string(),
            files_considered: self.files.len(),
            hits,
            active_notes,
            stale_notes_count,
            framed_context: text,
        }
    }

    pub fn analyze_change_impact(&self, target_paths: &[String]) -> ChangeImpactReport {
        let norm_targets: Vec<String> = target_paths
            .iter()
            .map(|p| p.trim().trim_start_matches("./").to_string())
            .filter(|p| !p.is_empty())
            .collect();
        let mut direct = BTreeSet::new();
        let mut transitive = BTreeSet::new();
        let mut impacted_tests = BTreeSet::new();
        let mut queue = norm_targets.clone();
        let mut visited: HashSet<String> = norm_targets.iter().cloned().collect();

        for t in &norm_targets {
            if let Some(tests) = self.test_links.get(t) {
                impacted_tests.extend(tests.iter().cloned());
            }
            if let Some(deps) = self.dependents.get(t) {
                for d in deps {
                    direct.insert(d.clone());
                }
            }
        }
        while let Some(cur) = queue.pop() {
            if let Some(revs) = self.dependents.get(&cur) {
                for r in revs {
                    if self.files.get(r).is_some_and(|f| f.is_test) {
                        impacted_tests.insert(r.clone());
                    }
                    if visited.insert(r.clone()) {
                        transitive.insert(r.clone());
                        queue.push(r.clone());
                    }
                }
            }
            if let Some(tests) = self.test_links.get(&cur) {
                impacted_tests.extend(tests.iter().cloned());
            }
        }

        let mut suggested_checks = Vec::new();
        match self.build_system {
            BuildSystemKind::Cargo => suggested_checks.push("cargo test --locked".into()),
            BuildSystemKind::Python => {
                if impacted_tests.is_empty() {
                    suggested_checks.push("python3 -m unittest".into());
                } else {
                    for t in &impacted_tests {
                        suggested_checks.push(format!("python3 {t}"));
                    }
                }
            }
            BuildSystemKind::Make => suggested_checks.push("make test".into()),
            BuildSystemKind::CMake => suggested_checks.push("ctest --output-on-failure".into()),
            BuildSystemKind::Zig => suggested_checks.push("zig build test".into()),
            BuildSystemKind::Go => suggested_checks.push("go test ./...".into()),
            BuildSystemKind::Node => suggested_checks.push("npm test".into()),
            BuildSystemKind::Mixed | BuildSystemKind::Unknown => {
                for t in &impacted_tests {
                    if t.ends_with(".py") {
                        suggested_checks.push(format!("python3 {t}"));
                    }
                }
            }
        }

        let active_constraints = self
            .notes
            .iter()
            .filter(|n| {
                !n.stale
                    && n.related_files
                        .iter()
                        .any(|rf| norm_targets.contains(rf) || transitive.contains(rf))
            })
            .cloned()
            .collect();

        ChangeImpactReport {
            target_files: norm_targets,
            direct_dependents: direct.into_iter().collect(),
            transitive_dependents: transitive.into_iter().collect(),
            impacted_tests: impacted_tests.into_iter().collect(),
            suggested_checks,
            active_constraints,
        }
    }

    pub fn summary_text(&self) -> String {
        let stale = self.notes.iter().filter(|n| n.stale).count();
        let active = self.notes.len() - stale;
        format!(
            "ProjectIntel: build={} files={} deps={} test_links={} call_nodes={} ffi={} boundaries={} diags={} notes={active} active/{stale} stale",
            self.build_system.as_str(),
            self.files.len(),
            self.dependencies.len(),
            self.test_links.len(),
            self.call_edges.len(),
            self.ffi_edges.len(),
            self.boundaries.len(),
            self.diagnostics.len()
        )
    }

    fn rebuild_call_ffi_and_boundaries(&mut self) {
        let mut fn_owners: HashMap<String, Vec<String>> = HashMap::new();
        let mut fn_names: HashSet<String> = HashSet::new();
        for (rel, f) in &self.files {
            for sym in &f.symbols {
                if sym.kind == super::repo_index::SymbolKind::Function {
                    fn_names.insert(sym.name.clone());
                    fn_owners
                        .entry(sym.name.clone())
                        .or_default()
                        .push(rel.clone());
                }
            }
        }

        let mut call_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut ffi_out = Vec::new();
        for (rel, f) in &self.files {
            let called_known: BTreeSet<String> = f
                .calls
                .iter()
                .filter(|c| fn_names.contains(*c))
                .cloned()
                .collect();
            if !called_known.is_empty() {
                for sym in &f.symbols {
                    if sym.kind == super::repo_index::SymbolKind::Function {
                        let entry = call_map.entry(format!("{rel}::{}", sym.name)).or_default();
                        for c in &called_known {
                            if c != &sym.name {
                                entry.insert(c.clone());
                            }
                        }
                    }
                }
            }
            for hint in &f.ffi_hints {
                let kind = if hint.contains("no_mangle") || hint.contains("extern \"C\"") {
                    "c_abi_rust"
                } else if hint.contains("@cImport") {
                    "zig_cimport"
                } else if hint.contains("ctypes") {
                    "python_ctypes"
                } else {
                    "fortran_bind_c"
                };
                ffi_out.push(FfiEdge {
                    source_file: rel.clone(),
                    target_hint: hint.clone(),
                    kind: kind.to_string(),
                });
            }
        }
        self.call_edges = call_map
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();
        self.ffi_edges = ffi_out;
        self.boundaries = self.detect_architectural_boundaries();
    }

    pub fn callers_of(&self, symbol: &str) -> Vec<String> {
        let mut out = BTreeSet::new();
        for (caller, callees) in &self.call_edges {
            if callees.iter().any(|c| c == symbol) {
                out.insert(caller.clone());
            }
        }
        out.into_iter().collect()
    }

    pub fn callees_of(&self, file_or_qualified: &str) -> Vec<String> {
        if let Some(list) = self.call_edges.get(file_or_qualified) {
            return list.clone();
        }
        let prefix = format!("{file_or_qualified}::");
        let mut out = BTreeSet::new();
        for (k, v) in &self.call_edges {
            if k.starts_with(&prefix) {
                out.extend(v.iter().cloned());
            }
        }
        out.into_iter().collect()
    }

    pub fn detect_architectural_boundaries(&self) -> Vec<ArchitecturalBoundary> {
        let module_of = |rel: &str| -> String {
            let parts: Vec<&str> = rel.split('/').collect();
            match parts.as_slice() {
                [] | [_] => "(root)".to_string(),
                [first, second, ..] if *first == "src" || *first == "Harness" => {
                    format!("{first}/{second}")
                }
                [first, ..] => (*first).to_string(),
            }
        };
        let mut counts: BTreeMap<String, (usize, usize, BTreeSet<String>)> = BTreeMap::new();
        for (rel, f) in &self.files {
            let m = module_of(rel);
            let entry = counts.entry(m.clone()).or_insert((0, 0, BTreeSet::new()));
            entry.0 += 1;
            entry.1 += f.symbols.len();
            if let Some(deps) = self.dependencies.get(rel) {
                for dep in deps {
                    let dm = module_of(dep);
                    if dm != m {
                        entry.2.insert(dm);
                    }
                }
            }
        }
        counts
            .into_iter()
            .map(
                |(module_root, (file_count, public_symbols, deps))| ArchitecturalBoundary {
                    module_root,
                    file_count,
                    public_symbols,
                    depends_on_modules: deps.into_iter().collect(),
                },
            )
            .collect()
    }

    pub fn record_diagnostics(&mut self, entries: &[DiagnosticEntry]) {
        for e in entries {
            if let Some(existing) = self
                .diagnostics
                .iter_mut()
                .find(|d| d.path == e.path && d.line == e.line && d.message == e.message)
            {
                existing.timestamp_ms = e.timestamp_ms;
                existing.severity = e.severity.clone();
            } else {
                self.diagnostics.push(e.clone());
            }
        }
        if self.diagnostics.len() > 100 {
            let excess = self.diagnostics.len() - 100;
            self.diagnostics.drain(0..excess);
        }
    }

    pub fn recent_diagnostics_for(&self, paths: &[String]) -> Vec<DiagnosticEntry> {
        self.diagnostics
            .iter()
            .filter(|d| paths.is_empty() || paths.iter().any(|p| d.path == *p))
            .cloned()
            .collect()
    }

    pub fn architectural_summary(&self) -> String {
        let mut lines = vec![format!(
            "Архитектура: сборка={}, файлов={}, модулей={}, FFI={}, git={}",
            self.build_system.as_str(),
            self.files.len(),
            self.boundaries.len(),
            self.ffi_edges.len(),
            self.git.branch.as_deref().unwrap_or("нет"),
        )];
        for b in self.boundaries.iter().take(6) {
            let deps = if b.depends_on_modules.is_empty() {
                "-".into()
            } else {
                b.depends_on_modules.join(", ")
            };
            lines.push(format!(
                "- {}: {} файл., {} симв., зависит от [{}]",
                b.module_root, b.file_count, b.public_symbols, deps
            ));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_index_and_auto_invalidation_of_stale_notes_on_edit() {
        let ws = tempfile::tempdir().unwrap();
        let intel_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src")).unwrap();
        fs::write(
            ws.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("src/math.rs"),
            "pub fn compute_checksum(x: u32) -> u32 { x + 1 }\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("src/lib.rs"),
            "mod math;\nuse crate::math::compute_checksum;\npub fn run() -> u32 { compute_checksum(1) }\n",
        )
        .unwrap();

        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let mut idx =
            ProjectIntelligenceIndex::load_or_build(&guard, Some(intel_dir.path())).unwrap();
        assert_eq!(idx.build_system, BuildSystemKind::Cargo);
        assert_eq!(idx.files.len(), 2);
        assert!(
            idx.dependents
                .get("src/math.rs")
                .is_some_and(|v| v.contains(&"src/lib.rs".to_string()))
        );

        let note = idx
            .record_note(
                &guard,
                KnowledgeNoteKind::ArchitecturalDecision,
                "checksum increments input by 1",
                &["src/math.rs".into()],
            )
            .unwrap();
        assert!(!note.stale);
        idx.save(intel_dir.path(), ws.path()).unwrap();

        // Инкрементальное обновление без правок даёт 100% cache hit.
        let s1 = idx.refresh(&guard).unwrap();
        assert_eq!(s1.cache_hits, 2);
        assert_eq!(s1.files_reparsed, 0);

        // Меняем src/math.rs (увеличиваем размер, чтобы точно поменять metadata.len и SHA-256).
        fs::write(
            ws.path().join("src/math.rs"),
            "pub fn compute_checksum(x: u32) -> u32 { x.wrapping_mul(3) + 7 }\n",
        )
        .unwrap();
        let reloaded =
            ProjectIntelligenceIndex::load_or_build(&guard, Some(intel_dir.path())).unwrap();
        assert_eq!(reloaded.notes.len(), 1);
        assert!(
            reloaded.notes[0].stale,
            "note linked to modified src/math.rs must be invalidated automatically"
        );
    }

    #[test]
    fn hybrid_retrieval_ranks_symbols_dependencies_and_linked_tests() {
        let ws = tempfile::tempdir().unwrap();
        fs::write(
            ws.path().join("billing.py"),
            "def calculate_invoice_total(items):\n    return sum(items)\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("test_billing.py"),
            "from billing import calculate_invoice_total\nassert calculate_invoice_total([2, 3]) == 5\n",
        )
        .unwrap();
        for i in 0..12 {
            fs::write(
                ws.path().join(format!("noise_{i}.py")),
                format!("def helper_{i}(v):\n    return v + {i}\n"),
            )
            .unwrap();
        }
        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let idx = ProjectIntelligenceIndex::load_or_build(&guard, None).unwrap();
        let ret = idx.retrieve_focused_context("calculate_invoice_total bug", 4, 2048);
        assert_eq!(ret.hits[0].path, "billing.py");
        assert!(
            ret.hits.iter().any(|h| h.path == "test_billing.py"),
            "retrieval must pull linked test_billing.py: {:?}",
            ret.hits
        );
        assert!(ret.framed_context.contains("[KAIC PROJECT INTELLIGENCE"));
        assert!(
            ret.framed_context
                .contains("[END KAIC PROJECT INTELLIGENCE]")
        );

        let impact = idx.analyze_change_impact(&["billing.py".into()]);
        assert!(
            impact
                .direct_dependents
                .contains(&"test_billing.py".to_string())
        );
        assert!(
            impact
                .impacted_tests
                .contains(&"test_billing.py".to_string())
        );
    }

    #[test]
    fn persistence_across_reload_and_transitive_impact_work() {
        let ws = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src")).unwrap();
        fs::write(ws.path().join("src/core.rs"), "pub fn k() -> i32 { 7 }\n").unwrap();
        fs::write(
            ws.path().join("src/mid.rs"),
            "use crate::core::k;\npub fn m() -> i32 { k() }\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("src/app.rs"),
            "use crate::mid::m;\npub fn a() -> i32 { m() }\n",
        )
        .unwrap();
        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let mut idx = ProjectIntelligenceIndex::load_or_build(&guard, Some(store.path())).unwrap();
        idx.record_note(
            &guard,
            KnowledgeNoteKind::CompatibilityConstraint,
            "k() ABI frozen",
            &["src/core.rs".into()],
        )
        .unwrap();
        idx.save(store.path(), ws.path()).unwrap();

        let reloaded = ProjectIntelligenceIndex::load_or_build(&guard, Some(store.path())).unwrap();
        let impact = reloaded.analyze_change_impact(&["src/core.rs".into()]);
        assert!(impact.direct_dependents.contains(&"src/mid.rs".to_string()));
        assert!(
            impact
                .transitive_dependents
                .contains(&"src/app.rs".to_string())
        );
        assert_eq!(impact.active_constraints.len(), 1);
    }

    #[test]
    fn git_summary_reads_non_empty_history_and_skips_sensitive_files() {
        let ws = tempfile::tempdir().unwrap();
        if Command::new("git").args(["--version"]).output().is_err() {
            return;
        }
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(ws.path())
                .status()
                .unwrap()
                .success()
        );
        let _ = Command::new("git")
            .args(["config", "user.email", "t@kaic.local"])
            .current_dir(ws.path())
            .status();
        let _ = Command::new("git")
            .args(["config", "user.name", "KAIC"])
            .current_dir(ws.path())
            .status();
        fs::write(ws.path().join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        let _ = Command::new("git")
            .args(["add", "lib.rs"])
            .current_dir(ws.path())
            .status();
        let _ = Command::new("git")
            .args(["commit", "-q", "-m", "init lib"])
            .current_dir(ws.path())
            .status();

        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let idx = ProjectIntelligenceIndex::load_or_build(&guard, None).unwrap();
        assert!(idx.git.is_git_repo);
        assert!(
            idx.git
                .recent_commits
                .iter()
                .any(|c| c.contains("init lib"))
        );

        // Проверка поиска .git в родительском каталоге для подпроекта
        let sub = ws.path().join("subcrate");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("mod.rs"), "pub fn sub_fn() {}\n").unwrap();
        let sub_guard = WorkspaceGuard::new(&sub).unwrap();
        let sub_idx = ProjectIntelligenceIndex::load_or_build(&sub_guard, None).unwrap();
        assert!(sub_idx.git.is_git_repo);
    }

    #[test]
    fn call_graph_ffi_boundaries_and_diagnostics_work() {
        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("src/core")).unwrap();
        fs::create_dir_all(ws.path().join("src/app")).unwrap();
        fs::write(
            ws.path().join("src/core/ffi.rs"),
            "#[no_mangle]\npub extern \"C\" fn core_step(v: i32) -> i32 { v + 1 }\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("src/app/runner.rs"),
            "use crate::core::ffi;\npub fn run_all() -> i32 { core_step(5) }\n",
        )
        .unwrap();
        fs::write(
            ws.path().join("kernel.zig"),
            "const c = @cImport({ @cInclude(\"math.h\"); });\npub fn z_tick() i32 { return 1; }\n",
        )
        .unwrap();

        let guard = WorkspaceGuard::new(ws.path()).unwrap();
        let mut idx = ProjectIntelligenceIndex::load_or_build(&guard, None).unwrap();
        assert!(
            idx.callers_of("core_step")
                .iter()
                .any(|c| c.contains("runner.rs"))
        );
        assert!(!idx.ffi_edges.is_empty());
        assert!(idx.boundaries.iter().any(|b| b.module_root == "src/app"));

        idx.record_diagnostics(&[DiagnosticEntry {
            path: "src/app/runner.rs".into(),
            line: 2,
            severity: "warning".into(),
            code: Some("W001".into()),
            message: "unused return check".into(),
            timestamp_ms: 1000,
        }]);
        let ret = idx.retrieve_focused_context("run_all", 4, 2048);
        assert!(
            ret.framed_context
                .contains("Diag [warning] src/app/runner.rs:2")
        );
        assert!(idx.architectural_summary().contains("FFI="));
    }
}
