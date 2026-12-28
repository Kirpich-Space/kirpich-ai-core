//! First-Class Skills Engine для KAIC:
//! - Единый приоритетный каталог (`Workspace` -> `Global` -> `Builtin`) без дублей по `id`;
//! - Авто-матчинг скиллов под текст задачи и профиль репозитория (`match_skills_for_prompt`);
//! - Компактная бюджетная упаковка (`build_compact_skill_bundle`) и безопасное создание шаблонов.

use crate::agent::{WorkspaceGuard, builtin_skills::BUILTIN_SKILLS};
use crate::desktop;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
};

const MAX_SKILL_BYTES: u64 = 65_536;

/// Уровень происхождения скилла по убыванию приоритета.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillLayer {
    Workspace,
    Global,
    Builtin,
}

impl SkillLayer {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Workspace => "Проект",
            Self::Global => "Система",
            Self::Builtin => "Встроенный",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Workspace => "ws",
            Self::Global => "sys",
            Self::Builtin => "core",
        }
    }
}

/// Описание скилла в едином каталоге KAIC.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub source: String,
    pub layer: SkillLayer,
    pub bytes: u64,
    pub approx_tokens: u64,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(skip)]
    pub path: Option<PathBuf>,
    pub builtin: bool,
}

/// Результат авто-матчинга скилла под конкретный запрос пользователя.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillMatch {
    pub entry: SkillEntry,
    pub score: u32,
    pub reason: String,
}

fn approx_tokens_for_bytes(bytes: u64) -> u64 {
    (bytes / 4).max(1)
}

fn validate_skill_id(id: &str) -> Result<&str> {
    let trimmed = id.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.starts_with('.')
    {
        bail!("Некорректный идентификатор скилла: «{id}»");
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("Идентификатор скилла «{trimmed}» должен содержать только [a-zA-Z0-9-_]");
    }
    Ok(trimmed)
}

fn parse_skill_frontmatter(raw: &str, fallback_name: &str) -> (String, String, Vec<String>) {
    let mut name = fallback_name.to_string();
    let mut desc = String::new();
    let mut tags: Vec<String> = Vec::new();
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix("---")
        && let Some(end) = rest.find("\n---")
    {
        let header = &rest[..end];
        let mut in_desc = false;
        let mut in_tags = false;
        for line in header.lines() {
            let trimmed_line = line.trim();
            if let Some(v) = line.strip_prefix("name:") {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                if !v.is_empty() {
                    name = v.to_string();
                }
                in_desc = false;
                in_tags = false;
            } else if let Some(v) = line.strip_prefix("description:") {
                let v = v.trim().trim_matches('"').trim_matches('\'');
                in_tags = false;
                if v == "|" || v == ">" || v.is_empty() {
                    in_desc = true;
                } else {
                    desc = v.to_string();
                    in_desc = false;
                }
            } else if let Some(v) = line.strip_prefix("tags:") {
                in_desc = false;
                let v = v.trim();
                if v.starts_with('[') && v.ends_with(']') {
                    for part in v[1..v.len() - 1].split(',') {
                        let t = part.trim().trim_matches('"').trim_matches('\'');
                        if !t.is_empty() && !tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                            tags.push(t.to_lowercase());
                        }
                    }
                    in_tags = false;
                } else if v.is_empty() {
                    in_tags = true;
                } else {
                    for part in v.split([',', ' ']) {
                        let t = part.trim().trim_matches('"').trim_matches('\'');
                        if !t.is_empty() && !tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                            tags.push(t.to_lowercase());
                        }
                    }
                    in_tags = false;
                }
            } else if in_tags && trimmed_line.starts_with('-') {
                let t = trimmed_line
                    .trim_start_matches('-')
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if !t.is_empty() && !tags.iter().any(|x| x.eq_ignore_ascii_case(t)) {
                    tags.push(t.to_lowercase());
                }
            } else if in_desc && (line.starts_with(' ') || line.starts_with('\t')) {
                if !desc.is_empty() {
                    desc.push(' ');
                }
                desc.push_str(trimmed_line);
            } else {
                in_desc = false;
                in_tags = false;
            }
        }
    }
    if desc.is_empty() {
        desc = raw
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("---") && !l.starts_with('#'))
            .unwrap_or("")
            .chars()
            .take(160)
            .collect();
    } else {
        desc = desc.chars().take(180).collect();
    }
    (name, desc, tags)
}

fn scan_skill_dir(
    layer: SkillLayer,
    source: &str,
    dir: &Path,
    acc: &mut BTreeMap<String, SkillEntry>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let (id, file_path) = if meta.is_dir() {
            let candidate = path.join("SKILL.md");
            if !candidate.is_file() {
                continue;
            }
            let Some(id) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            (id.to_string(), candidate)
        } else if meta.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            let Some(stem) = path.file_stem().and_then(|n| n.to_str()) else {
                continue;
            };
            (stem.to_string(), path)
        } else {
            continue;
        };
        if id.starts_with('.') || acc.contains_key(&id) {
            continue;
        }
        let Ok(fmeta) = std::fs::metadata(&file_path) else {
            continue;
        };
        let bytes = fmeta.len();
        if bytes == 0 || bytes > MAX_SKILL_BYTES {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&file_path) else {
            continue;
        };
        let (name, description, tags) = parse_skill_frontmatter(&raw, &id);
        acc.insert(
            id.clone(),
            SkillEntry {
                id,
                name,
                description,
                source: source.to_string(),
                layer,
                bytes,
                approx_tokens: approx_tokens_for_bytes(bytes),
                tags,
                path: Some(file_path),
                builtin: false,
            },
        );
    }
}

fn workspace_skill_roots(workspace: &Path) -> [(&'static str, PathBuf); 4] {
    [
        (".kaic/skills", workspace.join(".kaic/skills")),
        (".agents/skills", workspace.join(".agents/skills")),
        (".claude/skills", workspace.join(".claude/skills")),
        ("skills", workspace.join("skills")),
    ]
}

fn global_kaic_skills_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".kaic/skills"))
}

fn infer_builtin_tags(id: &str) -> Vec<String> {
    match id {
        "kaic-dynamic-mode" => vec![
            "dynamic".into(),
            "uinput".into(),
            "mouse".into(),
            "keyboard".into(),
            "gui".into(),
        ],
        "kaic-onlyoffice-live" => vec![
            "onlyoffice".into(),
            "document".into(),
            "docx".into(),
            "dynamic".into(),
            "typing".into(),
        ],
        "kaic-linux-artix-niri" => vec![
            "artix".into(),
            "runit".into(),
            "niri".into(),
            "wayland".into(),
            "linux".into(),
        ],
        "kaic-multiagent-seats" => vec![
            "swarm".into(),
            "multiagent".into(),
            "seats".into(),
            "subtasks".into(),
        ],
        "kaic-gui-automation" => vec!["gui".into(), "window".into(), "desktop".into()],
        "kaic-harness-core" => vec!["harness".into(), "kaic".into(), "tools".into()],
        "kaic-code-engineering" => vec![
            "rust".into(),
            "cargo".into(),
            "c".into(),
            "gcc".into(),
            "python".into(),
            "test".into(),
        ],
        _ => Vec::new(),
    }
}

/// Сканирует все уровни скиллов без дублирования по `id`:
/// 1) `Workspace` (`.kaic/skills`, `.agents/skills`, `.claude/skills`, `skills`)
/// 2) `Profile` (`<data_dir>/skills`, если передан `data_dir`)
/// 3) `Global` (`~/.kaic/skills`, `desktop::skills::discover()` read-only)
/// 4) `Builtin` (`BUILTIN_SKILLS`)
pub fn discover_all_skills_with_data_dir(
    workspace: &Path,
    data_dir: Option<&Path>,
) -> Vec<SkillEntry> {
    let mut acc: BTreeMap<String, SkillEntry> = BTreeMap::new();

    for (source, dir) in workspace_skill_roots(workspace) {
        scan_skill_dir(SkillLayer::Workspace, source, &dir, &mut acc);
    }

    if let Some(d) = data_dir {
        let profile_skills = d.join("skills");
        if profile_skills.is_dir() {
            scan_skill_dir(
                SkillLayer::Global,
                "profile/skills",
                &profile_skills,
                &mut acc,
            );
        }
    }

    for (plugin_id, skill_root) in
        crate::agent::plugins::discover_enabled_plugin_skill_dirs(workspace, data_dir)
    {
        scan_skill_dir(
            SkillLayer::Global,
            &format!("plugin:{plugin_id}"),
            &skill_root,
            &mut acc,
        );
    }

    if let Some(dir) = global_kaic_skills_dir() {
        scan_skill_dir(SkillLayer::Global, "~/.kaic/skills", &dir, &mut acc);
    }
    for s in desktop::skills::discover() {
        if acc.contains_key(&s.id) {
            continue;
        }
        let approx_tokens = approx_tokens_for_bytes(s.bytes);
        let tags = match desktop::skills::read_json(&s.id) {
            Ok(val) => val
                .get("content")
                .and_then(|v| v.as_str())
                .map(|c| parse_skill_frontmatter(c, &s.id).2)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        acc.insert(
            s.id.clone(),
            SkillEntry {
                id: s.id,
                name: s.name,
                description: s.description,
                source: s.source,
                layer: SkillLayer::Global,
                bytes: s.bytes,
                approx_tokens,
                tags,
                path: None,
                builtin: false,
            },
        );
    }

    for b in BUILTIN_SKILLS {
        if acc.contains_key(b.id) {
            continue;
        }
        let bytes = b.content.len() as u64;
        acc.insert(
            b.id.to_string(),
            SkillEntry {
                id: b.id.to_string(),
                name: b.id.to_string(),
                description: b.description.to_string(),
                source: "KAIC Builtin".to_string(),
                layer: SkillLayer::Builtin,
                bytes,
                approx_tokens: approx_tokens_for_bytes(bytes),
                tags: infer_builtin_tags(b.id),
                path: None,
                builtin: true,
            },
        );
    }

    let mut out: Vec<SkillEntry> = acc.into_values().collect();
    out.sort_by(|a, b| a.layer.cmp(&b.layer).then_with(|| a.id.cmp(&b.id)));
    out
}

pub fn discover_all_skills(workspace: &Path) -> Vec<SkillEntry> {
    discover_all_skills_with_data_dir(workspace, None)
}

/// Читает скилл с учётом уровня профиля `<data_dir>/skills`.
pub fn read_skill_content_with_data_dir(
    workspace: &Path,
    data_dir: Option<&Path>,
    id: &str,
) -> Result<String> {
    let clean_id = validate_skill_id(id)?;
    if let Some(d) = data_dir {
        let dir = d.join("skills");
        let dir_skill = dir.join(clean_id).join("SKILL.md");
        if dir_skill.is_file() {
            let meta = std::fs::metadata(&dir_skill)?;
            if meta.len() > MAX_SKILL_BYTES {
                bail!("Файл скилла «{clean_id}» превышает 64 КиБ");
            }
            return Ok(std::fs::read_to_string(dir_skill)?);
        }
        let md_skill = dir.join(format!("{clean_id}.md"));
        if md_skill.is_file() {
            let meta = std::fs::metadata(&md_skill)?;
            if meta.len() > MAX_SKILL_BYTES {
                bail!("Файл скилла «{clean_id}» превышает 64 КиБ");
            }
            return Ok(std::fs::read_to_string(md_skill)?);
        }
    }
    for (_plugin_id, skill_root) in
        crate::agent::plugins::discover_enabled_plugin_skill_dirs(workspace, data_dir)
    {
        let dir_skill = skill_root.join(clean_id).join("SKILL.md");
        if dir_skill.is_file() {
            let meta = std::fs::metadata(&dir_skill)?;
            if meta.len() > MAX_SKILL_BYTES {
                bail!("Файл скилла «{clean_id}» превышает 64 КиБ");
            }
            return Ok(std::fs::read_to_string(dir_skill)?);
        }
        let md_skill = skill_root.join(format!("{clean_id}.md"));
        if md_skill.is_file() {
            let meta = std::fs::metadata(&md_skill)?;
            if meta.len() > MAX_SKILL_BYTES {
                bail!("Файл скилла «{clean_id}» превышает 64 КиБ");
            }
            return Ok(std::fs::read_to_string(md_skill)?);
        }
    }
    read_skill_content(workspace, clean_id)
}

/// Создаёт или обновляет `SKILL.md` внутри `target_root` (`.kaic/skills` или `<data_dir>/skills`).
pub fn create_or_update_skill(
    target_root: &Path,
    id: &str,
    description: &str,
    body: &str,
    tags: &[String],
) -> Result<PathBuf> {
    let clean_id = validate_skill_id(id)?;
    let full = if body.trim_start().starts_with("---") {
        body.to_string()
    } else {
        let tag_line = if tags.is_empty() {
            String::new()
        } else {
            format!("tags: [{}]\n", tags.join(", "))
        };
        let desc = description.trim().replace('"', "'");
        format!("---\nname: {clean_id}\ndescription: \"{desc}\"\n{tag_line}---\n\n{body}\n")
    };
    if full.len() as u64 > MAX_SKILL_BYTES {
        bail!("Скилл «{clean_id}» превышает лимит 64 КиБ");
    }
    let dir = target_root.join(clean_id);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("SKILL.md");
    std::fs::write(&path, full.as_bytes())?;
    Ok(path)
}

/// Точечная замена фрагмента внутри существующего `SKILL.md` (или `<id>.md`).
pub fn patch_skill(
    target_root: &Path,
    id: &str,
    old_text: &str,
    new_text: &str,
) -> Result<PathBuf> {
    let clean_id = validate_skill_id(id)?;
    let dir_skill = target_root.join(clean_id).join("SKILL.md");
    let flat_skill = target_root.join(format!("{clean_id}.md"));
    let path = if dir_skill.is_file() {
        dir_skill
    } else if flat_skill.is_file() {
        flat_skill
    } else {
        bail!("Скилл «{clean_id}» не найден в {}", target_root.display());
    };
    let current = std::fs::read_to_string(&path)?;
    if old_text.is_empty() || !current.contains(old_text) {
        bail!("Указанный фрагмент old_text не найден в скилле «{clean_id}»");
    }
    let updated = current.replacen(old_text, new_text, 1);
    if updated.len() as u64 > MAX_SKILL_BYTES {
        bail!("Обновлённый скилл «{clean_id}» превышает лимит 64 КиБ");
    }
    std::fs::write(&path, updated.as_bytes())?;
    Ok(path)
}

pub fn delete_skill(target_root: &Path, id: &str) -> Result<bool> {
    let clean_id = validate_skill_id(id)?;
    let dir = target_root.join(clean_id);
    if dir.is_dir() {
        std::fs::remove_dir_all(&dir)?;
        return Ok(true);
    }
    let flat = target_root.join(format!("{clean_id}.md"));
    if flat.is_file() {
        std::fs::remove_file(&flat)?;
        return Ok(true);
    }
    Ok(false)
}

/// Устанавливает внешний скилл из локального `.md` файла или каталога с `SKILL.md`.
pub fn install_skill_from_path(
    target_root: &Path,
    src: &Path,
    override_id: Option<&str>,
) -> Result<String> {
    let (file_path, inferred_id) = if src.is_file() {
        let stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .context("Не удалось определить id скилла из имени файла")?;
        (src.to_path_buf(), stem.to_string())
    } else if src.is_dir() {
        let md = src.join("SKILL.md");
        if !md.is_file() {
            bail!("В каталоге {} не найден SKILL.md", src.display());
        }
        let name = src
            .file_name()
            .and_then(|s| s.to_str())
            .context("Не удалось определить id скилла из имени каталога")?;
        (md, name.to_string())
    } else {
        bail!("Источник скилла не найден: {}", src.display());
    };
    let meta = std::fs::symlink_metadata(&file_path)?;
    if !meta.is_file() || meta.len() > MAX_SKILL_BYTES {
        bail!("Файл скилла должен быть обычным файлом <= 64 КиБ");
    }
    let id = validate_skill_id(override_id.unwrap_or(&inferred_id))?.to_string();
    let content = std::fs::read_to_string(&file_path)?;
    let dst_dir = target_root.join(&id);
    std::fs::create_dir_all(&dst_dir)?;
    std::fs::write(dst_dir.join("SKILL.md"), content.as_bytes())?;
    Ok(id)
}

/// Читает содержимое скилла строго по приоритету `Workspace -> Global -> Builtin`.
pub fn read_skill_content(workspace: &Path, id: &str) -> Result<String> {
    let clean_id = validate_skill_id(id)?;

    for (_, dir) in workspace_skill_roots(workspace) {
        let dir_skill = dir.join(clean_id).join("SKILL.md");
        if dir_skill.is_file() {
            let meta = std::fs::metadata(&dir_skill)?;
            if meta.len() > MAX_SKILL_BYTES {
                bail!("Файл скилла «{clean_id}» превышает 64 КиБ");
            }
            return Ok(std::fs::read_to_string(dir_skill)?);
        }
        let md_skill = dir.join(format!("{clean_id}.md"));
        if md_skill.is_file() {
            let meta = std::fs::metadata(&md_skill)?;
            if meta.len() > MAX_SKILL_BYTES {
                bail!("Файл скилла «{clean_id}» превышает 64 КиБ");
            }
            return Ok(std::fs::read_to_string(md_skill)?);
        }
    }

    if let Some(dir) = global_kaic_skills_dir() {
        let dir_skill = dir.join(clean_id).join("SKILL.md");
        if dir_skill.is_file() {
            return Ok(std::fs::read_to_string(dir_skill)?);
        }
        let md_skill = dir.join(format!("{clean_id}.md"));
        if md_skill.is_file() {
            return Ok(std::fs::read_to_string(md_skill)?);
        }
    }

    if let Ok(val) = desktop::skills::read_json(clean_id)
        && let Some(content) = val.get("content").and_then(|v| v.as_str())
    {
        return Ok(content.to_string());
    }

    if let Some(builtin) = BUILTIN_SKILLS.iter().find(|s| s.id == clean_id) {
        return Ok(builtin.content.to_string());
    }

    bail!("Скилл «{clean_id}» не найден в Workspace, системе или Builtin-каталоге")
}

fn tokenize_prompt_terms(prompt: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let lower = prompt.to_lowercase();
    for raw in lower.split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-') {
        let tok = raw.trim_matches(['-', '_']);
        if tok.chars().count() < 3 {
            continue;
        }
        seen.insert(tok.to_string());
        // Добавляем простые стеммированные основы для русского/английского.
        if tok.chars().count() >= 5 {
            let stem: String = tok
                .chars()
                .take(tok.chars().count().saturating_sub(2))
                .collect();
            if stem.chars().count() >= 4 {
                seen.insert(stem);
            }
        }
    }
    // Экспансия частых инженерных синонимов RU <-> EN для точного матчинга без облачных эмбеддингов.
    let aliases: &[(&str, &str)] = &[
        ("тест", "test"),
        ("ошиб", "debug"),
        ("компил", "rust"),
        ("раст", "rust"),
        ("си", "c-cpp"),
        ("сборк", "build"),
        ("производ", "perf"),
        ("ускор", "perf"),
        ("бенч", "benchmark"),
        ("рой", "swarm"),
        ("агент", "multiagent"),
        ("динамик", "dynamic"),
        ("мыш", "mouse"),
        ("клавиатур", "keyboard"),
        ("офис", "onlyoffice"),
        ("реферат", "onlyoffice"),
        ("артикс", "artix"),
        ("рунит", "runit"),
        ("безопас", "security"),
        ("аудит", "review"),
        ("ревью", "review"),
        ("питон", "python"),
    ];
    let current: Vec<String> = seen.iter().cloned().collect();
    for tok in current {
        for (ru_pfx, en_kw) in aliases {
            if tok.starts_with(ru_pfx) {
                seen.insert((*en_kw).to_string());
            }
        }
    }
    seen.into_iter().collect()
}

fn detect_workspace_tech_hints(workspace: &Path) -> Vec<String> {
    let mut hints = Vec::new();
    if workspace.join("Cargo.toml").is_file() || workspace.join("Harness/Cargo.toml").is_file() {
        hints.push("rust".into());
        hints.push("cargo".into());
    }
    if workspace.join("CMakeLists.txt").is_file() || workspace.join("Makefile").is_file() {
        hints.push("c".into());
        hints.push("gcc".into());
        hints.push("build".into());
    }
    if workspace.join("pyproject.toml").is_file() || workspace.join("requirements.txt").is_file() {
        hints.push("python".into());
    }
    if workspace.join("package.json").is_file() || workspace.join("tsconfig.json").is_file() {
        hints.push("typescript".into());
    }
    if workspace.join("build.zig").is_file() {
        hints.push("zig".into());
    }
    hints
}

/// Подбирает наиболее подходящие скиллы под пользовательский запрос и профиль проекта.
pub fn match_skills_for_prompt(
    workspace: &Path,
    prompt: &str,
    max_results: usize,
) -> Vec<SkillMatch> {
    if max_results == 0 || prompt.trim().is_empty() {
        return Vec::new();
    }
    let terms = tokenize_prompt_terms(prompt);
    if terms.is_empty() {
        return Vec::new();
    }
    let ws_hints = detect_workspace_tech_hints(workspace);
    let catalog = discover_all_skills(workspace);
    let prompt_lower = prompt.to_lowercase();

    let mut scored: Vec<SkillMatch> = Vec::new();
    for entry in catalog {
        let id_lower = entry.id.to_lowercase();
        let name_lower = entry.name.to_lowercase();
        let desc_lower = entry.description.to_lowercase();
        let mut score: u32 = 0;
        let mut hits: Vec<String> = Vec::new();

        if prompt_lower.contains(&id_lower) && id_lower.len() >= 4 {
            score += 45;
            hits.push(format!("id:{}", entry.id));
        }

        for term in &terms {
            if id_lower.contains(term) {
                score += 18;
                hits.push(term.clone());
            } else if entry.tags.iter().any(|t| t == term || t.contains(term)) {
                score += 16;
                hits.push(format!("#{term}"));
            } else if name_lower.contains(term) {
                score += 14;
                hits.push(term.clone());
            } else if desc_lower.contains(term) {
                score += 9;
                hits.push(term.clone());
            }
        }

        for hint in &ws_hints {
            if (id_lower.contains(hint)
                || entry.tags.iter().any(|t| t == hint)
                || desc_lower.contains(hint))
                && score > 0
            {
                score += 4;
            }
        }

        if entry.layer == SkillLayer::Workspace && score > 0 {
            score += 6;
        }

        if score >= 12 {
            hits.dedup();
            let reason = if hits.is_empty() {
                "совпадение по стеку проекта".to_string()
            } else {
                format!(
                    "совпадения: {}",
                    hits.into_iter().take(4).collect::<Vec<_>>().join(", ")
                )
            };
            scored.push(SkillMatch {
                entry,
                score,
                reason,
            });
        }
    }

    scored.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.entry.layer.cmp(&b.entry.layer))
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    scored.truncate(max_results);
    scored
}

/// Упаковывает набор скиллов в единый компактный блок строго в пределах `max_total_chars`.
/// Возвращает `(текст_блока, реально_включённые_id)`.
pub fn build_compact_skill_bundle(
    workspace: &Path,
    skill_ids: &[String],
    max_total_chars: usize,
) -> (String, Vec<String>) {
    if skill_ids.is_empty() || max_total_chars < 64 {
        return (String::new(), Vec::new());
    }
    let mut out = String::new();
    let mut included = Vec::new();
    let mut seen = HashSet::new();

    for raw_id in skill_ids {
        let id = raw_id.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let Ok(content) = read_skill_content(workspace, id) else {
            continue;
        };
        let remaining = max_total_chars.saturating_sub(out.len());
        if remaining < 96 {
            break;
        }
        let header = format!("# Skill: {id}\n");
        let body_budget = remaining.saturating_sub(header.len() + 32);
        let body = trim_skill_body_by_lines(content.trim(), body_budget);
        if body.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&header);
        out.push_str(&body);
        included.push(id.to_string());
    }

    (out, included)
}

fn trim_skill_body_by_lines(body: &str, max_chars: usize) -> String {
    if body.len() <= max_chars {
        return body.to_string();
    }
    let mut out = String::new();
    for line in body.lines() {
        let next_len = out.len() + line.len() + 1;
        if next_len > max_chars.saturating_sub(32) {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(line);
    }
    if out.is_empty() {
        let mut end = max_chars.saturating_sub(4).min(body.len());
        while end > 0 && !body.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&body[..end]);
    }
    out.push_str("\n…[skill truncated]");
    out
}

/// Создаёт шаблон проектного скилла в `.kaic/skills/<id>/SKILL.md` через `WorkspaceGuard`.
pub fn create_workspace_skill_template(
    guard: &WorkspaceGuard,
    id: &str,
    description: &str,
) -> Result<PathBuf> {
    let clean_id = validate_skill_id(id)?;
    let desc = if description.trim().is_empty() {
        format!("Инженерный скилл проекта для {clean_id}")
    } else {
        description.trim().replace('"', "'")
    };
    let rel = format!(".kaic/skills/{clean_id}/SKILL.md");
    let content = format!(
        "---\nname: {clean_id}\ndescription: \"{desc}\"\ntags: [kaic, project]\n---\n\n\
         # {clean_id}\n\n\
         ## Когда применять\n\
         - Опишите конкретные задачи и файлы проекта, для которых нужен этот скилл.\n\n\
         ## Порядок действий\n\
         1. Сначала проверьте существующие контракты и тесты.\n\
         2. Применяйте точечные изменения через `edit_file` / `apply_patch`.\n\
         3. Подтвердите результат сборкой и тестами перед завершением.\n"
    );
    let saved_rel = guard
        .atomic_write_no_follow(&rel, content.as_bytes())
        .with_context(|| format!("Не удалось создать шаблон скилла {rel}"))?;
    Ok(guard.root().join(saved_rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_priority_prefers_workspace_over_builtin_and_parses_tags() {
        let dir = std::env::temp_dir().join(format!("kaic-skills-prio-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".kaic/skills/kaic-harness-core")).unwrap();
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();

        std::fs::write(
            dir.join(".kaic/skills/kaic-harness-core/SKILL.md"),
            "---\nname: Custom Core\ndescription: Переопределённый скилл ядра\ntags: [rust, harness, priority]\n---\nCustom body",
        )
        .unwrap();
        std::fs::write(
            dir.join("skills/rust-debug.md"),
            "---\nname: Rust Debugger\ndescription: Отладка компилятора Rust и cargo test\ntags: [rust, debug, test]\n---\nDebug body",
        )
        .unwrap();

        let all = discover_all_skills(&dir);
        let core = all.iter().find(|s| s.id == "kaic-harness-core").unwrap();
        assert_eq!(core.layer, SkillLayer::Workspace);
        assert_eq!(core.name, "Custom Core");
        assert!(core.tags.contains(&"priority".to_string()));
        assert_eq!(
            read_skill_content(&dir, "kaic-harness-core").unwrap(),
            "---\nname: Custom Core\ndescription: Переопределённый скилл ядра\ntags: [rust, harness, priority]\n---\nCustom body"
        );

        let matches =
            match_skills_for_prompt(&dir, "почини ошибку компиляции rust и прогони тесты", 4);
        assert!(!matches.is_empty());
        assert!(matches.iter().any(|m| m.entry.id == "rust-debug"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compact_bundle_respects_budget_and_template_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!("kaic-skills-bundle-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".kaic/skills/long-skill")).unwrap();
        let long_body = "line\n".repeat(400);
        std::fs::write(
            dir.join(".kaic/skills/long-skill/SKILL.md"),
            format!("---\nname: Long\ndescription: \"Big\"\n---\n{long_body}"),
        )
        .unwrap();

        let (bundle, ids) = build_compact_skill_bundle(
            &dir,
            &["long-skill".into(), "kaic-code-engineering".into()],
            360,
        );
        assert!(bundle.len() <= 395);
        assert_eq!(ids, vec!["long-skill".to_string()]);
        assert!(bundle.contains("…[skill truncated]"));

        let guard = WorkspaceGuard::new(&dir).unwrap();
        assert!(create_workspace_skill_template(&guard, "../escape", "bad").is_err());
        let created = create_workspace_skill_template(&guard, "perf-audit", "Аудит CPU").unwrap();
        assert!(created.is_file());
        let text = read_skill_content(&dir, "perf-audit").unwrap();
        assert!(text.contains("Аудит CPU"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn self_evolving_skill_manage_and_install_work() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("skills");
        let path = create_or_update_skill(
            &root,
            "my-workflow",
            "Описание",
            "Шаг 1: проверь сборку",
            &["rust".into()],
        )
        .unwrap();
        assert!(path.is_file());
        patch_skill(&root, "my-workflow", "Шаг 1", "Шаг 1 (обновлённый)").unwrap();
        let patched = std::fs::read_to_string(&path).unwrap();
        assert!(patched.contains("Шаг 1 (обновлённый)"));

        let ext = tmp.path().join("ext-skill.md");
        std::fs::write(
            &ext,
            "---\nname: ext\ndescription: \"External\"\n---\nBody\n",
        )
        .unwrap();
        let installed_id = install_skill_from_path(&root, &ext, None).unwrap();
        assert_eq!(installed_id, "ext-skill");
        let all = discover_all_skills_with_data_dir(tmp.path(), Some(tmp.path()));
        assert!(all.iter().any(|s| s.id == "ext-skill"));
        assert!(delete_skill(&root, "my-workflow").unwrap());
        assert!(!delete_skill(&root, "my-workflow").unwrap());
    }
}
