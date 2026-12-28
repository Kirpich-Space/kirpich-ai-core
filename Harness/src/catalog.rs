use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};
pub const MODEL_ROOT: &str = "/home/kirpich/models";
pub const BUILTIN_MEDIA_ROOT: &str = "/home/kirpich/.local/opt/kaic-studio/models";
pub const PROFILES: &str = "/home/kirpich/models/context-tuning/profiles.json";
const GROUPS: [&str; 6] = [
    "niche-selection",
    "niche-selection/extra",
    "niche-selection/modern",
    "quality-selection",
    "extravagant-selection",
    "ibm-selection",
];
pub const GEMMA: &str = "unsloth/gemma-4-26B-A4B-it-GGUF";
pub const GLM: &str = "unsloth/GLM-4.7-Flash-GGUF";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    Text,
    Image,
    Video,
}

/// Определяет назначение локальной модели (текст / фото / видео) по имени репозитория и файла.
pub fn classify_model(repo: &str, filename: &str) -> ModelKind {
    let hay = format!("{} {}", repo, filename).to_ascii_lowercase();
    let is_video = [
        "t2v",
        "i2v",
        "wan2",
        "wan-",
        "wan_",
        "hunyuanvideo",
        "hunyuan-video",
        "ltx-video",
        "ltx_video",
        "ltx2",
        "cogvideo",
        "mochi",
        "minimax-h3",
        "minimax_h3",
        "fl2va",
        "ref2va",
        "vid_gen",
        "text-to-video",
        "image-to-video",
    ]
    .iter()
    .any(|k| hay.contains(k));
    if is_video {
        return ModelKind::Video;
    }
    let is_image = [
        "flux",
        "sdxl",
        "sd3",
        "sd-3",
        "sd-1",
        "sd15",
        "sd-v1",
        "sd-v2",
        "stable-diffusion",
        "qwen-image",
        "qwen_image",
        "z-image",
        "z_image",
        "chroma",
        "hidream",
        "lumina",
        "kolors",
        "pixart",
        "sana",
        "omnigen",
        "juggernaut",
        "dreamshaper",
        "illustrious",
        "text-to-image",
        "txt2img",
    ]
    .iter()
    .any(|k| hay.contains(k));
    if is_image {
        return ModelKind::Image;
    }
    ModelKind::Text
}

/// Проверяет, является ли файл вспомогательным энкодером/VAE/проектором, а не основными весами модели.
pub fn is_auxiliary_encoder(filename: &str) -> bool {
    let low = filename.to_ascii_lowercase();
    low.contains("mmproj")
        || low.contains("vae")
        || low.starts_with("ae.")
        || low.contains("clip_")
        || low.contains("t5xxl")
        || low.contains("t5-v1")
        || low.contains("t5_")
        || low.contains("umt5")
        || low.contains("imatrix")
        || low.starts_with("dflash-")
        || low.starts_with("dspark-")
        || low.starts_with("lilicorr-")
        || low.starts_with("draft-")
        || low.starts_with("qwen3vl_32b_minimax_h3")
}

/// Находит установленную полную модель генерации фото или видео (включая встроенный каталог `/home/kirpich/.local/opt/kaic-studio/models`).
pub fn find_working_media_model(models: &[Model], kind: ModelKind) -> Option<Model> {
    let mut pool: Vec<Model> = models.to_vec();
    for extra_root in [BUILTIN_MEDIA_ROOT, MODEL_ROOT] {
        for m in discover_media_models(Path::new(extra_root)) {
            if !pool.iter().any(|existing| existing.path == m.path) {
                pool.push(m);
            }
        }
    }
    let has_complete_bundle = |m: &Model| -> bool {
        let low = m.filename.to_ascii_lowercase();
        if low.contains("dreamshaper") || low.contains("sdxl") || low.contains("sd_turbo") {
            return true;
        }
        m.path
            .parent()
            .and_then(|d| fs::read_dir(d).ok())
            .is_some_and(|rd| {
                rd.flatten().any(|e| {
                    let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                    n.contains("vae") || n.starts_with("ae.")
                })
            })
    };
    pool.iter()
        .filter(|m| {
            m.kind() == kind
                && m.loadable()
                && !is_auxiliary_encoder(&m.filename)
                && has_complete_bundle(m)
        })
        .max_by_key(|m| {
            (
                m.path.starts_with(BUILTIN_MEDIA_ROOT),
                m.path.starts_with(MODEL_ROOT),
            )
        })
        .cloned()
        .or_else(|| {
            // Если полная видео-модель (с её VAE/энкодерами) не установлена, используем самодостаточную фото-модель
            // (sd_cpp сгенерирует ключевой кадр на CUDA и соберёт плавный H.264 MP4-ролик через ffmpeg).
            pool.into_iter()
                .filter(|m| {
                    m.loadable() && !is_auxiliary_encoder(&m.filename) && has_complete_bundle(m)
                })
                .max_by_key(|m| {
                    (
                        m.path.starts_with(BUILTIN_MEDIA_ROOT),
                        m.path.starts_with(MODEL_ROOT),
                    )
                })
        })
}

/// Сканирует каталог пользователя на предмет дополнительных GGUF/safetensors моделей фото и видео.
pub fn discover_media_models(dir: &Path) -> Vec<Model> {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            if meta.is_dir() && depth < 2 {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with('.') {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if !meta.is_file() || meta.len() < 1_000_000 {
                continue;
            }
            let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            let ext_low = ext.to_ascii_lowercase();
            if ext_low != "gguf" && ext_low != "safetensors" {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.contains(".part") || fname.contains(".range") {
                continue;
            }
            // Пропускаем вспомогательные VAE / CLIP / T5 / mmproj файлы как самостоятельные модели
            if is_auxiliary_encoder(&fname) {
                continue;
            }
            let parent_name = p
                .parent()
                .and_then(|d| d.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "local".into());
            let repo = format!(
                "{parent_name}/{}",
                fname.trim_end_matches(&format!(".{ext}"))
            );
            if classify_model(&repo, &fname) == ModelKind::Text {
                continue;
            }
            found.push(Model {
                repo,
                filename: fname,
                path: p,
                size: meta.len(),
                sha256: String::new(),
                status: "verified-local-media".into(),
                generation_tps: None,
                meets_10_tps: None,
                chat_exit: None,
            });
        }
    }
    found.sort_by(|a, b| a.filename.cmp(&b.filename));
    found
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub repo: String,
    pub filename: String,
    #[serde(default)]
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
    pub status: String,
    #[serde(skip)]
    pub generation_tps: Option<f64>,
    #[serde(skip)]
    pub meets_10_tps: Option<bool>,
    #[serde(skip)]
    pub chat_exit: Option<i64>,
}
pub fn resolve_selection<'a>(models: &'a [Model], selection: &str) -> Option<&'a Model> {
    models
        .iter()
        .find(|m| m.selection_id() == selection)
        .or_else(|| models.iter().find(|m| m.repo == selection))
}
impl Model {
    pub fn selection_id(&self) -> String {
        format!("{}::{}", self.repo, self.path.display())
    }

    pub fn kind(&self) -> ModelKind {
        classify_model(&self.repo, &self.filename)
    }

    pub fn supports_vision(&self) -> bool {
        find_model_projector(&self.path).is_some()
    }

    pub fn is_generative_media(&self) -> bool {
        matches!(self.kind(), ModelKind::Image | ModelKind::Video)
    }

    pub fn loadable(&self) -> bool {
        let valid_ext = self
            .path
            .extension()
            .and_then(|x| x.to_str())
            .is_some_and(|x| {
                x.eq_ignore_ascii_case("gguf")
                    || (self.is_generative_media() && x.eq_ignore_ascii_case("safetensors"))
            });
        self.status.starts_with("verified")
            && !self.filename.contains(".part")
            && !self.filename.contains(".range")
            && valid_ext
            && self
                .path
                .file_name()
                .is_some_and(|x| x == self.filename.as_str())
            && self
                .path
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() == self.size)
    }
    pub fn alias(&self) -> &str {
        match self.repo.as_str() {
            GEMMA => "gemma26",
            GLM => "glm30",
            _ => &self.filename,
        }
    }
    pub fn display_name(&self) -> String {
        let low_repo = self.repo.to_ascii_lowercase();
        let low_file = self.filename.to_ascii_lowercase();
        let family = if self.repo == GEMMA {
            "Gemma 4 · 26B A4B".to_string()
        } else if self.repo == GLM {
            "GLM 4.7 Flash · 30B".to_string()
        } else if self.repo == "ibm-granite/granite-4.0-h-tiny-GGUF" {
            "Granite 4.0 H Tiny".to_string()
        } else if self.repo == "ibm-granite/granite-4.0-h-small-GGUF" {
            "Granite 4.0 H Small".to_string()
        } else if self.repo == "ibm-granite/granite-4.2-30b-GGUF" {
            "Granite 4.2 · 30B".to_string()
        } else if low_repo.contains("klinker") || low_file.contains("klinker") {
            "Klinker V1 · 2B".to_string()
        } else if low_repo.contains("gpt-oss-20b") || low_file.contains("gpt-oss-20b") {
            "GPT-OSS · 20B".to_string()
        } else if low_repo.contains("gpt-oss-120b") || low_file.contains("gpt-oss-120b") {
            "GPT-OSS · 120B".to_string()
        } else {
            let tail = self
                .repo
                .rsplit('/')
                .next()
                .unwrap_or(&self.repo)
                .trim_end_matches("-GGUF")
                .trim_end_matches("-gguf");
            tail.strip_prefix("bartowski_")
                .or_else(|| tail.strip_prefix("nvidia_"))
                .or_else(|| tail.strip_prefix("ai21labs_"))
                .unwrap_or(tail)
                .replace('_', " ")
        };

        let stem = self
            .filename
            .trim_end_matches(".gguf")
            .trim_end_matches(".safetensors");
        let quant = [
            "-UD-Q", "_UD-Q", "-IQ", "_IQ", "-MXFP4", "_MXFP4", "-Q", "_Q", "-BF16", "-F16",
        ]
        .iter()
        .filter_map(|marker| stem.rfind(marker).map(|i| stem[i + 1..].to_string()))
        .next()
        .unwrap_or_default();
        if quant.is_empty() {
            family
        } else {
            format!("{family} · {quant}")
        }
    }
    pub fn experimental_note(&self) -> Option<&'static str> {
        if self.repo.contains("granite-switch-4.1-30b") {
            Some(
                "Экспериментальная плотная модель 30B. ≥10 ток/с не подтверждено. Специализированные aLoRA/guardian/decision адаптеры не активируются загрузкой GGUF.",
            )
        } else {
            None
        }
    }
    pub fn measurement(&self) -> String {
        let speed = self
            .generation_tps
            .map(|x| format!("{x:.2} ток/с"))
            .unwrap_or_else(|| "скорость не измерена".into());
        let class = match (self.generation_tps, self.meets_10_tps) {
            (Some(x), Some(true)) if x >= 10.0 => "≥10 подтверждено",
            (Some(x), _) if x < 10.0 => "экспериментальная / медленная",
            _ => "порог скорости не подтверждён",
        };
        format!(
            "{speed} · {class} · чат: {}",
            match self.chat_exit {
                Some(0) => "успешный сохранённый тест".into(),
                Some(x) => format!("код {x}"),
                None => "нет сохранённого теста".into(),
            }
        )
    }
}
pub fn benchmark_matches(m: &Model, b: &Value) -> bool {
    b["repo"].as_str() == Some(m.repo.as_str())
        && b["path"].as_str() == m.path.to_str()
        && b["sha256"].as_str() == Some(m.sha256.as_str())
}
pub fn discover(root: &Path) -> (Vec<Model>, Vec<String>) {
    let mut models = vec![];
    let mut warnings = vec![];
    let mut benchmarks = vec![];
    for group in GROUPS {
        let dir = root.join(group);
        match fs::read(dir.join("progress.json"))
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice::<Vec<Model>>(&b)?))
        {
            Ok(m) => models.extend(m),
            Err(_) => warnings.push(format!(
                "Не удалось прочитать каталог {group}/progress.json"
            )),
        }
        if let Ok(bytes) = fs::read(dir.join("benchmark-results.json")) {
            match serde_json::from_slice::<Vec<Value>>(&bytes) {
                Ok(v) => benchmarks.extend(v),
                Err(_) => warnings.push(format!("Некорректные измерения: {group}")),
            }
        }
    }
    for m in &mut models {
        if let Some(b) = benchmarks.iter().find(|b| benchmark_matches(m, b)) {
            m.generation_tps = b["generation_tps"]
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0);
            m.meets_10_tps = b["meets_10_tps"].as_bool();
            m.chat_exit = b["chat_smoke"]["exit"].as_i64();
        }
    }
    (models, warnings)
}

fn scan_standalone_text_gguf(dir: &Path, max_depth: usize, models: &mut Vec<Model>) {
    scan_standalone_text_gguf_min_bytes(dir, max_depth, 1_000_000, models);
}

fn scan_standalone_text_gguf_min_bytes(
    dir: &Path,
    max_depth: usize,
    min_bytes: u64,
    models: &mut Vec<Model>,
) {
    let mut found = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = fs::metadata(&p) else {
                continue;
            };
            if meta.is_dir() && depth < max_depth {
                let name = entry.file_name();
                if !name.to_string_lossy().starts_with('.') {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if !meta.is_file() || meta.len() < min_bytes {
                continue;
            }
            let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !ext.eq_ignore_ascii_case("gguf") {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.contains(".part") || fname.contains(".range") || is_auxiliary_encoder(&fname) {
                continue;
            }
            let stem = fname.trim_end_matches(".gguf").trim_end_matches(".GGUF");
            let parent_tag = p
                .parent()
                .and_then(|d| d.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty() && s != "LLMs" && s != "models")
                .unwrap_or_else(|| "local".into());
            let repo = format!("{parent_tag}/{stem}");
            if classify_model(&repo, &fname) != ModelKind::Text {
                continue;
            }
            let canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            let already = models.iter().any(|existing| {
                existing.path == p || fs::canonicalize(&existing.path).ok().as_ref() == Some(&canon)
            }) || found.iter().any(|existing: &Model| {
                existing.path == p || fs::canonicalize(&existing.path).ok().as_ref() == Some(&canon)
            });
            if !already {
                found.push(Model {
                    repo,
                    filename: fname,
                    path: p,
                    size: meta.len(),
                    sha256: String::new(),
                    status: "verified-local".into(),
                    generation_tps: None,
                    meets_10_tps: None,
                    chat_exit: None,
                });
            }
        }
    }
    found.sort_by(|a, b| a.filename.cmp(&b.filename));
    models.extend(found);
}

fn collect_llms_dirs(workspace: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(ws) = workspace {
        candidates.push(ws.join("LLMs"));
        if let Some(parent) = ws.parent() {
            candidates.push(parent.join("LLMs"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("LLMs"));
        if let Some(parent) = cwd.parent() {
            candidates.push(parent.join("LLMs"));
        }
    }
    if let Some(repo_root) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        candidates.push(repo_root.join("LLMs"));
    }
    if let Some(home) = std::env::var_os("HOME") {
        let h = PathBuf::from(home);
        candidates.push(h.join("LLMs"));
        candidates.push(h.join(".local/share/kaic-studio/LLMs"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..5 {
            if let Some(dir) = cur {
                let llms = dir.join("LLMs");
                if llms.is_dir() {
                    candidates.push(llms);
                }
                cur = dir.parent();
            } else {
                break;
            }
        }
    }
    let mut unique: Vec<PathBuf> = Vec::new();
    for c in candidates {
        if !c.is_dir() {
            continue;
        }
        let canon = fs::canonicalize(&c).unwrap_or_else(|_| c.clone());
        if !unique
            .iter()
            .any(|u| fs::canonicalize(u).ok().as_ref() == Some(&canon) || u == &c)
        {
            unique.push(c);
        }
    }
    unique
}

/// Загружает модели из локального каталога `root`, объединяет с проверенными загрузками из HF (`hf-jobs.json`),
/// подхватывает автономные текстовые `.gguf` из `root`, папки `LLMs/` в корне проекта/workspace
/// и из `KAIC_EXTRA_MODELS_DIR` (если задан).
pub fn discover_with_hf(root: &Path, data_dir: Option<&Path>) -> (Vec<Model>, Vec<String>) {
    discover_with_workspace(root, data_dir, None)
}

fn strip_quant_suffix(stem: &str) -> String {
    let mut s = stem.to_ascii_lowercase();
    for suffix in [
        "-ud-q4_k_xl",
        "-ud-q4_k_m",
        "-ud-q3_k_xl",
        "-q8_0",
        "-q6_k",
        "-q5_k_m",
        "-q5_k_s",
        "-q5_0",
        "-q4_k_xl",
        "-q4_k_m",
        "-q4_k_s",
        "-q4_k",
        "-q4_0",
        "-q3_k_m",
        "-bf16",
        "-f16",
        "-f32",
        "-it",
    ] {
        if let Some(stripped) = s.strip_suffix(suffix) {
            s = stripped.to_string();
        }
    }
    s
}

/// Ищет совместимый `mmproj` проектор рядом с файлом модели GGUF.
pub fn find_model_projector(model_path: &Path) -> Option<PathBuf> {
    let path = model_path.canonicalize().ok()?;
    let dir = path.parent()?;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let named = dir.join(format!("{stem}.mmproj.gguf"));
    if named.is_file() {
        return named.canonicalize().ok();
    }
    let projectors: Vec<PathBuf> = dir
        .read_dir()
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with("mmproj-") && name.ends_with(".gguf"))
                && p.is_file()
        })
        .collect();
    if projectors.len() == 1 {
        return projectors[0].canonicalize().ok();
    }
    let target_key = strip_quant_suffix(&stem);
    let mut best: Option<(usize, PathBuf)> = None;
    for p in projectors {
        let pname = p.file_stem().unwrap_or_default().to_string_lossy();
        let raw_key = pname.strip_prefix("mmproj-").unwrap_or(&pname);
        let pkey = strip_quant_suffix(raw_key);
        let score = if pkey == target_key {
            1000 + pkey.len()
        } else if target_key.starts_with(&pkey) || pkey.starts_with(&target_key) {
            500 + pkey.len().min(target_key.len())
        } else {
            0
        };
        if score > 0 && best.as_ref().is_none_or(|(bs, _)| score > *bs) {
            best = Some((score, p));
        }
    }
    best.and_then(|(_, p)| p.canonicalize().ok())
}

/// Строит запись `Model` для любого существующего `.gguf`-файла (включая подпапки вне `GROUPS`).
pub fn model_from_local_gguf(path: &Path) -> Result<Model> {
    let canon = path
        .canonicalize()
        .with_context(|| format!("Локальная модель не найдена: {}", path.display()))?;
    let meta = fs::metadata(&canon)?;
    if !meta.is_file() || meta.len() < 1024 * 1024 {
        bail!(
            "Файл не похож на корректную GGUF-модель: {}",
            canon.display()
        );
    }
    let filename = canon
        .file_name()
        .and_then(|n| n.to_str())
        .context("Имя файла модели не UTF-8")?
        .to_string();
    let stem = canon
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or(&filename);
    let parent_name = canon
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("local");
    Ok(Model {
        repo: format!("{parent_name}/{stem}"),
        filename,
        path: canon,
        size: meta.len(),
        sha256: String::new(),
        status: "verified-local".into(),
        generation_tps: None,
        meets_10_tps: None,
        chat_exit: None,
    })
}

/// Ищет DFlash/draft-сайдкар рядом с целевой моделью (`dflash-*.gguf`, `dspark-*.gguf`, `lilicorr-*.gguf`).
/// Предпочитает Q8_0, затем Q4_K_M/Q4_K/Q4_0; `.part` и вспомогательные файлы игнорируются.
pub fn find_model_draft(model_path: &Path) -> Option<PathBuf> {
    let path = model_path.canonicalize().ok()?;
    let dir = path.parent()?;
    let target_name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    let target_key = target_name
        .split('-')
        .next()
        .unwrap_or(&target_name)
        .to_string();
    let mut candidates: Vec<(u8, u8, String, PathBuf)> = dir
        .read_dir()
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter_map(|p| {
            if !p.is_file() || p == path {
                return None;
            }
            let low = p.file_name()?.to_string_lossy().to_ascii_lowercase();
            let rest = low
                .strip_prefix("dflash-")
                .or_else(|| low.strip_prefix("dspark-"))
                .or_else(|| low.strip_prefix("lilicorr-"))?;
            if !rest.ends_with(".gguf") || rest.contains(".part") {
                return None;
            }
            let same_family = rest.split('-').next() == Some(target_key.as_str());
            if !same_family {
                return None;
            }
            let rank = if rest.contains("q8_0") {
                0
            } else if rest.contains("q4_k_m") {
                1
            } else if rest.contains("q4_k") || rest.contains("q4_0") {
                2
            } else if rest.contains("q5") || rest.contains("q6") {
                3
            } else {
                4
            };
            Some((rank, u8::from(rest.contains("dspark-")), low, p))
        })
        .collect();
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    candidates
        .into_iter()
        .find_map(|(_, _, _, p)| p.canonicalize().ok())
}

/// Ищет совместимый LoRA-адаптер GGUF (например `qwen4-35b-a3b-multilingual-fix.gguf`).
pub fn find_model_lora(model_path: &Path, architecture: Option<&str>) -> Option<PathBuf> {
    let path = model_path.canonicalize().ok()?;
    let dir = path.parent()?;
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let named = dir.join(format!("{stem}.lora.gguf"));
    if named.is_file() {
        return named.canonicalize().ok();
    }
    let fname_low = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let is_qwen4 = architecture.is_some_and(|a| a.eq_ignore_ascii_case("qwen4exp"))
        || fname_low.contains("qwen4");
    if is_qwen4 {
        let local_fix = dir.join("qwen4-35b-a3b-multilingual-fix.gguf");
        if local_fix.is_file() {
            return local_fix.canonicalize().ok();
        }
        let shared_fix = Path::new(MODEL_ROOT)
            .join("loras")
            .join("qwen4-35b-a3b-multilingual-fix.gguf");
        if shared_fix.is_file() {
            return shared_fix.canonicalize().ok();
        }
    }
    None
}

pub fn discover_with_workspace(
    root: &Path,
    data_dir: Option<&Path>,
    workspace: Option<&Path>,
) -> (Vec<Model>, Vec<String>) {
    let (mut models, warnings) = discover(root);
    if let Some(d) = data_dir {
        for m in crate::desktop::hf::registered(d) {
            if !models.iter().any(|existing| existing.path == m.path) {
                models.push(m);
            }
        }
    }
    for group in GROUPS {
        let gdir = root.join(group);
        if gdir.is_dir() && !gdir.join("progress.json").is_file() {
            scan_standalone_text_gguf(&gdir, 1, &mut models);
        }
    }
    for llms_dir in collect_llms_dirs(workspace) {
        scan_standalone_text_gguf(&llms_dir, 2, &mut models);
    }
    scan_standalone_text_gguf(root, 0, &mut models);
    if let Ok(extra) = std::env::var("KAIC_EXTRA_MODELS_DIR")
        && !extra.trim().is_empty()
    {
        scan_standalone_text_gguf(Path::new(extra.trim()), 2, &mut models);
    }
    (models, warnings)
}

pub fn default_model(models: &[Model]) -> Option<&Model> {
    [GEMMA, GLM]
        .iter()
        .find_map(|r| models.iter().find(|m| m.repo == *r && m.loadable()))
        .or_else(|| models.iter().find(|m| m.loadable()))
}

/// Безопасно удаляет файл модели (.gguf / .safetensors) с диска и очищает запись в progress.json.
pub fn delete_model_from_disk(root: &Path, model: &Model) -> Result<()> {
    let ext_ok = model
        .path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gguf") || e.eq_ignore_ascii_case("safetensors"));
    if !ext_ok {
        bail!("Разрешено удалять только файлы моделей .gguf и .safetensors");
    }
    if model.path.is_file() {
        fs::remove_file(&model.path)
            .with_context(|| format!("Не удалось удалить файл {}", model.path.display()))?;
    }
    if let Some(parent) = model.path.parent()
        && parent != root
    {
        let is_group_dir = GROUPS.iter().any(|g| root.join(g) == parent);
        if !is_group_dir && model.is_generative_media() && discover_media_models(parent).is_empty()
        {
            if let Ok(rd) = fs::read_dir(parent) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                            e.eq_ignore_ascii_case("gguf")
                                || e.eq_ignore_ascii_case("safetensors")
                                || e.eq_ignore_ascii_case("part")
                        })
                    {
                        let _ = fs::remove_file(p);
                    }
                }
            }
        }
        let _ = fs::remove_dir(parent);
    }
    for group in GROUPS {
        let manifest = root.join(group).join("progress.json");
        let Ok(bytes) = fs::read(&manifest) else {
            continue;
        };
        let Ok(mut list) = serde_json::from_slice::<Vec<Model>>(&bytes) else {
            continue;
        };
        let before = list.len();
        list.retain(|m| {
            m.path != model.path && !(m.repo == model.repo && m.filename == model.filename)
        });
        if list.len() != before {
            let _ = crate::storage::save_json(&manifest, &list);
        }
    }
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub context: u32,
    pub cache: String,
    pub flags: Vec<String>,
    pub threads: u32,
    pub generation_tps: Option<f64>,
}
impl Default for Profile {
    fn default() -> Self {
        Self {
            context: 4096,
            cache: "q8_0".into(),
            flags: vec![],
            threads: 8,
            generation_tps: None,
        }
    }
}
pub fn profile_from_value(v: &Value, repo: &str) -> Result<Profile> {
    let p = match v.get(repo) {
        Some(p) => serde_json::from_value::<Profile>(p.clone()).context("Некорректный профиль")?,
        None => Profile::default(),
    };
    if p.context < 512
        || p.context > 2_097_152
        || !(1..=256).contains(&p.threads)
        || !["q4_0", "q4_1", "q5_0", "q5_1", "q8_0", "f16", "bf16"].contains(&p.cache.as_str())
    {
        bail!("Небезопасные параметры профиля контекста");
    }
    Ok(p)
}
pub fn live_profile(repo: &str) -> Result<Profile> {
    match fs::read(PROFILES) {
        Ok(b) => profile_from_value(&serde_json::from_slice::<Value>(&b)?, repo),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Profile::default()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_from_value_accepts_quantized_kv_cache_and_rejects_unknown() {
        for cache in ["q4_0", "q4_1", "q5_0", "q5_1", "q8_0", "f16", "bf16"] {
            let v = serde_json::json!({"owner/model": {"context": 65536, "cache": cache, "threads": 8}});
            assert_eq!(profile_from_value(&v, "owner/model").unwrap().cache, cache);
        }
        for bad in ["q2_k", "iq4_xs", ";rm", ""] {
            let v =
                serde_json::json!({"owner/model": {"context": 65536, "cache": bad, "threads": 8}});
            assert!(
                profile_from_value(&v, "owner/model").is_err(),
                "expected error for cache={bad:?}"
            );
        }
    }

    #[test]
    fn finds_matching_mmproj_when_multiple_exist_in_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Qwen3.5-4B-Q5_K_M.gguf");
        std::fs::write(&target, b"GGUF").unwrap();
        let expected = dir.path().join("mmproj-Qwen3.5-4B-BF16.gguf");
        std::fs::write(&expected, b"GGUF").unwrap();
        std::fs::write(dir.path().join("mmproj-Qwen3.5-2B-BF16.gguf"), b"GGUF").unwrap();
        std::fs::write(dir.path().join("mmproj-gemma-4-E2B-BF16.gguf"), b"GGUF").unwrap();
        assert_eq!(
            find_model_projector(&target),
            Some(expected.canonicalize().unwrap())
        );
    }

    #[test]
    fn finds_dflash_draft_sidecar_next_to_model() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("Muse-Glimmer-1.5-30B-UD-Q4_K_XL.gguf");
        std::fs::write(&target, b"GGUF").unwrap();
        std::fs::write(
            dir.path().join("dflash-Muse-Glimmer-1.5-30B-Q4_K_M.gguf"),
            b"GGUF",
        )
        .unwrap();
        let q8 = dir.path().join("dflash-Muse-Glimmer-1.5-30B-Q8_0.gguf");
        std::fs::write(&q8, b"GGUF").unwrap();
        std::fs::write(dir.path().join("dflash-Qwen4-35B-Q4_K_M.gguf"), b"GGUF").unwrap();
        std::fs::write(
            dir.path()
                .join("dflash-Muse-Glimmer-1.5-30B-Q8_0.gguf.part"),
            b"GGUF",
        )
        .unwrap();
        assert_eq!(find_model_draft(&target), Some(q8.canonicalize().unwrap()));
    }

    #[test]
    fn delete_model_removes_file_and_updates_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let group_dir = dir.path().join("niche-selection");
        fs::create_dir_all(&group_dir).unwrap();
        let model_file = group_dir.join("test-model.gguf");
        fs::write(&model_file, b"GGUFdata").unwrap();
        let m = Model {
            repo: "owner/test-model-GGUF".into(),
            filename: "test-model.gguf".into(),
            path: model_file.clone(),
            size: 8,
            sha256: "abc".into(),
            status: "verified".into(),
            generation_tps: None,
            meets_10_tps: None,
            chat_exit: None,
        };
        crate::storage::save_json(&group_dir.join("progress.json"), &vec![m.clone()]).unwrap();
        delete_model_from_disk(dir.path(), &m).unwrap();
        assert!(!model_file.exists());
        let remaining: Vec<Model> =
            crate::storage::load_json(&group_dir.join("progress.json")).unwrap();
        assert!(remaining.is_empty());
    }

    #[test]
    fn discovers_gguf_weights_in_project_llms_folder_and_subfolders() {
        let ws = tempfile::tempdir().unwrap();
        let empty_root = tempfile::tempdir().unwrap();
        let llms = ws.path().join("LLMs");
        let sub = llms.join("Qwen");
        fs::create_dir_all(&sub).unwrap();

        let direct_gguf = llms.join("klinker-v1-2b-Q4_K_M.gguf");
        let nested_gguf = sub.join("Qwen3-8B-Q4_K_M.gguf");
        let part_file = llms.join("downloading.gguf.part");
        let mmproj_file = llms.join("mmproj-model-f16.gguf");

        for p in [&direct_gguf, &nested_gguf, &part_file, &mmproj_file] {
            let f = fs::File::create(p).unwrap();
            f.set_len(2 * 1024 * 1024).unwrap();
        }

        let (models, _warnings) = discover_with_workspace(empty_root.path(), None, Some(ws.path()));
        let direct = models
            .iter()
            .find(|m| m.filename == "klinker-v1-2b-Q4_K_M.gguf")
            .expect("должен найти .gguf прямо в LLMs/");
        assert!(direct.loadable());
        assert_eq!(direct.status, "verified-local");

        let nested = models
            .iter()
            .find(|m| m.filename == "Qwen3-8B-Q4_K_M.gguf")
            .expect("должен найти .gguf в подпапке LLMs/");
        assert!(nested.loadable());
        assert_eq!(nested.repo, "Qwen/Qwen3-8B-Q4_K_M");

        assert!(
            !models.iter().any(|m| m.filename == "downloading.gguf.part"),
            "незавершённый .part не должен попадать в каталог"
        );
        assert!(
            !models.iter().any(|m| m.filename == "mmproj-model-f16.gguf"),
            "вспомогательный mmproj не должен попадать как текстовая модель"
        );
    }
}
