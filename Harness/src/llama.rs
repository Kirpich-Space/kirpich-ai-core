use crate::{
    catalog::{Model, Profile, live_profile},
    network::{Cancel, LocalEndpoint, client, json_response},
    sse::{SseDecoder, StreamEvent},
    storage::Message,
};
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
pub const BINDIR: &str = "/home/kirpich/.llama.cpp/build/bin";
/// Минимальный безопасный запас свободной VRAM GPU (МиБ) для запуска `llama-server` на GPU в режиме Auto.
/// Ниже этого порога (`--fit on -fitt 768` + CUDA-контекст + KV) КАИС сразу запускается на CPU,
/// не выделяя память на занятой видеокарте.
pub const MIN_SAFE_GPU_FREE_VRAM_MIB: u64 = 1536;

/// Предпочтительный локальный движок инференса GGUF.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalEnginePreference {
    #[default]
    Auto,
    RustingStrata,
    LlamaCpp,
}

impl LocalEnginePreference {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "rustingstrata" | "rusting-strata" | "strata" => Some(Self::RustingStrata),
            "llama-cpp" | "llamacpp" | "llama" | "llama-server" => Some(Self::LlamaCpp),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("KAIC_LOCAL_ENGINE")
            .ok()
            .and_then(|v| Self::parse_str(&v))
            .unwrap_or_default()
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::RustingStrata => "rustingstrata",
            Self::LlamaCpp => "llama-cpp",
        }
    }
}

/// Фактически запущенный движок внутри `ManagedServer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActiveEngineKind {
    LlamaCpp,
    RustingStrata,
}

impl ActiveEngineKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::LlamaCpp => "llama-cpp",
            Self::RustingStrata => "rustingstrata",
        }
    }
}

pub const DEFAULT_RUSTINGSTRATA_VRAM_MARGIN_MIB: u32 = 192;

pub fn find_rustingstrata_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("KAIC_RUSTINGSTRATA_BIN") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(home).join(".local/bin/rustingstrata");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("rustingstrata");
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn rustingstrata_supports_arch(arch: &str) -> bool {
    matches!(
        arch.trim().to_ascii_lowercase().as_str(),
        "qwen4exp"
            | "qwen3moe"
            | "qwen35moe"
            | "qwen3next"
            | "gemma4"
            | "deepseek"
            | "deepseek41"
            | "glm"
            | "glm5-next"
            | "muse-glimmer"
            | "hy_v4_flash"
            | "minicpm5_moe"
            | "gigachat4"
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rustingstrata_serve_args(
    model_path: &Path,
    port: u16,
    ctx: u32,
    threads: u32,
    vram_margin_mib: u32,
    alias: &str,
    projector: Option<&Path>,
    lora: Option<&Path>,
    has_mtp: bool,
    cpu_only: bool,
) -> Result<Vec<String>> {
    let model_str = model_path.to_str().context("Путь модели не UTF-8")?;
    let mut args = vec![
        "serve".into(),
        "--model".into(),
        model_str.into(),
        "--addr".into(),
        format!("127.0.0.1:{port}"),
        "--alias".into(),
        alias.into(),
        "--ctx".into(),
        ctx.to_string(),
        "--think".into(),
        "false".into(),
    ];
    if cpu_only {
        args.push("--fast-cpu".into());
    } else {
        args.extend([
            "--gpu".into(),
            "--backend".into(),
            "cuda".into(),
            "--kv".into(),
            "q8".into(),
            "--vram-margin".into(),
            vram_margin_mib.to_string(),
        ]);
        if has_mtp {
            args.extend(["--mtp".into(), "2".into()]);
        }
    }
    if threads > 0 {
        args.extend(["--threads".into(), threads.to_string()]);
    }
    if let Some(l) = lora {
        let lstr = l.to_str().context("Путь LoRA не UTF-8")?;
        args.extend(["--lora".into(), format!("{lstr}:1.0")]);
    }
    if let Some(p) = projector {
        let pstr = p.to_str().context("Путь mmproj не UTF-8")?;
        args.extend(["--mmproj".into(), pstr.into()]);
    } else {
        args.extend(["--mmproj".into(), "none".into()]);
    }
    Ok(args)
}

/// Режим выбора вычислительного устройства для локального `llama-server`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComputeDevice {
    #[default]
    Auto,
    Cpu,
    GpuOnly,
}

impl ComputeDevice {
    pub const ALL: &'static [Self] = &[Self::Auto, Self::Cpu, Self::GpuOnly];

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "gpu-cpu" | "fallback" | "default" => Some(Self::Auto),
            "cpu" | "cpu-only" | "none" => Some(Self::Cpu),
            "gpu" | "cuda" | "gpu-only" => Some(Self::GpuOnly),
            _ => None,
        }
    }

    pub fn from_env() -> Self {
        std::env::var("KAIC_DEVICE")
            .ok()
            .and_then(|v| Self::parse_str(&v))
            .unwrap_or_default()
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpu => "cpu",
            Self::GpuOnly => "gpu",
        }
    }

    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Auto => "Авто (GPU → CPU)",
            Self::Cpu => "Только CPU",
            Self::GpuOnly => "Только GPU",
        }
    }

    pub fn short_tag_ru(self) -> &'static str {
        match self {
            Self::Auto => "авто GPU→CPU",
            Self::Cpu => "CPU",
            Self::GpuOnly => "GPU",
        }
    }

    pub fn cycle(self, delta: isize) -> Self {
        let idx = Self::ALL.iter().position(|&d| d == self).unwrap_or(0) as isize;
        let next = (idx + delta).rem_euclid(Self::ALL.len() as isize) as usize;
        Self::ALL[next]
    }
}

/// Фактически активный backend запущенного `ManagedServer`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ActiveBackend {
    Gpu { free_vram_mib: Option<u64> },
    CpuFallback { reason: String },
    CpuForced,
}

impl ActiveBackend {
    pub fn is_cpu(&self) -> bool {
        !matches!(self, Self::Gpu { .. })
    }

    pub fn short_badge(&self) -> &'static str {
        if self.is_cpu() { "CPU" } else { "GPU" }
    }

    pub fn summary_ru(&self) -> String {
        match self {
            Self::Gpu {
                free_vram_mib: Some(mib),
            } => format!("GPU (свободно VRAM при старте: {mib} МиБ)"),
            Self::Gpu {
                free_vram_mib: None,
            } => "GPU".into(),
            Self::CpuFallback { reason } => format!("CPU (автопереход: {reason})"),
            Self::CpuForced => "CPU (выбрано принудительно)".into(),
        }
    }
}

/// Информация о свободной и общей VRAM NVIDIA GPU по данным `nvidia-smi` без инициализации CUDA.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuVramInfo {
    pub free_mib: u64,
    pub total_mib: Option<u64>,
}

pub fn check_budget(messages: &[Message], context: u32, output: u32) -> Result<()> {
    // UTF-8 bytes are deliberately conservative; exact tokenizer check follows startup.
    let estimate: usize =
        messages.iter().map(|m| m.content.len() + 64).sum::<usize>() + output as usize + 256;
    if estimate > context as usize {
        bail!(
            "История и вложения могут не поместиться в контекст ({estimate} при лимите {context}, включая ответ). Уменьшите вложения, начните новый разговор или явно измените контекст. Данные не обрезаны."
        );
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerCapabilities {
    pub supports_device_flag: bool,
    pub supports_threads_batch: bool,
    pub supports_poll: bool,
    pub supports_spec_type: bool,
    pub supports_ncmoe: bool,
    pub supports_ot: bool,
    pub supports_slot_prompt_similarity: bool,
    pub supports_moe_cache_fit: bool,
    pub supports_moe_cache_cpu_share: bool,
    pub supports_lazy_mode: bool,
    pub supports_no_op_offload: bool,
    pub supports_no_repack: bool,
    pub supports_draft_mtp: bool,
    pub supports_draft_n_max: bool,
    pub supports_load_mode: bool,
    pub supports_lora: bool,
    pub supports_cache_disk_min_tokens: bool,
}

impl ServerCapabilities {
    pub fn from_help(help: &str) -> Self {
        Self {
            supports_device_flag: help.contains("--device"),
            supports_threads_batch: help.contains("--threads-batch"),
            supports_poll: help.contains("--poll"),
            supports_spec_type: help.contains("--spec-type"),
            supports_ncmoe: help.contains("--n-cpu-moe"),
            supports_ot: help.contains("--override-tensor"),
            supports_slot_prompt_similarity: help.contains("--slot-prompt-similarity"),
            supports_moe_cache_fit: help.contains("--moe-cache-fit"),
            supports_moe_cache_cpu_share: help.contains("--moe-cache-cpu-share"),
            supports_lazy_mode: help.contains("--lazy-mode"),
            supports_no_op_offload: help.contains("--no-op-offload"),
            supports_no_repack: help.contains("--no-repack"),
            supports_draft_mtp: help.contains("draft-mtp"),
            supports_draft_n_max: help.contains("--spec-draft-n-max"),
            supports_load_mode: help.contains("--load-mode"),
            supports_lora: help.contains("--lora"),
            supports_cache_disk_min_tokens: help.contains("--cache-disk-min-tokens"),
        }
    }
}

/// Структурная раскладка весов GGUF для автоматического гибридного MoE+PLE оффлоада (без загрузки весов).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GgufOffloadLayout {
    pub architecture: String,
    pub has_ple_table: bool,
    pub has_mtp: bool,
    pub token_embd_mib: u64,
    pub has_separate_output: bool,
    pub non_moe_mib: u64,
    pub moe_layers: u32,
    pub per_moe_layer_mib: u64,
    pub moe_layer_mibs: Vec<u64>,
}

fn ggml_type_block_bytes(ttype: u32) -> (u64, u64) {
    match ttype {
        0 => (1, 4),     // F32
        1 => (1, 2),     // F16
        2 => (32, 18),   // Q4_0
        3 => (32, 20),   // Q4_1
        6 => (32, 22),   // Q5_0
        7 => (32, 24),   // Q5_1
        8 => (32, 34),   // Q8_0
        9 => (32, 36),   // Q8_1
        10 => (256, 84), // Q2_K
        11 => (256, 110),
        12 => (256, 144), // Q4_K
        13 => (256, 176), // Q5_K
        14 => (256, 210), // Q6_K
        15 => (256, 292), // Q8_K
        16 => (256, 66),  // IQ2_XXS
        17 => (256, 74),  // IQ2_XS
        18 => (256, 136), // IQ3_XXS
        19 => (256, 54),  // IQ1_S
        20 => (32, 18),   // IQ4_NL
        21 => (256, 104), // IQ3_S
        22 => (256, 50),  // IQ2_S
        23 => (256, 118), // IQ4_XS
        30 => (1, 2),     // BF16
        39 => (32, 17),   // MXFP4
        _ => (1, 2),
    }
}

/// Быстро читает заголовок GGUF v2/v3 (< 1 мс, не грузит веса в RAM/VRAM) для расчёта MoE/PLE оффлоада.
pub fn inspect_gguf_layout(path: &Path) -> Option<GgufOffloadLayout> {
    use std::hash::{Hash, Hasher};
    let meta = std::fs::metadata(path).ok()?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "gguf-layout-v1".hash(&mut hasher);
    path.hash(&mut hasher);
    meta.len().hash(&mut hasher);
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut hasher);
    let cache_dir = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/kirpich"))
        .join(".cache/kaic/gguf-layout");
    let cache_file = cache_dir.join(format!("{:016x}.json", hasher.finish()));
    if let Ok(raw) = std::fs::read_to_string(&cache_file)
        && let Ok(layout) = serde_json::from_str::<GgufOffloadLayout>(&raw)
    {
        return Some(layout);
    }
    let layout = inspect_gguf_layout_uncached(path)?;
    let _ = std::fs::create_dir_all(&cache_dir);
    if let Ok(raw) = serde_json::to_string(&layout) {
        let _ = std::fs::write(cache_file, raw);
    }
    Some(layout)
}

fn inspect_gguf_layout_uncached(path: &Path) -> Option<GgufOffloadLayout> {
    use std::io::{Read, Seek, SeekFrom};
    let file = std::fs::File::open(path).ok()?;
    let mut r = BufReader::with_capacity(64 * 1024, file);
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).ok()?;
    if &magic != b"GGUF" {
        return None;
    }
    let read_u32 = |r: &mut BufReader<std::fs::File>| -> Option<u32> {
        let mut b = [0u8; 4];
        r.read_exact(&mut b).ok()?;
        Some(u32::from_le_bytes(b))
    };
    let read_u64 = |r: &mut BufReader<std::fs::File>| -> Option<u64> {
        let mut b = [0u8; 8];
        r.read_exact(&mut b).ok()?;
        Some(u64::from_le_bytes(b))
    };
    let read_str = |r: &mut BufReader<std::fs::File>| -> Option<String> {
        let len = read_u64(r)? as usize;
        if len > 16 * 1024 * 1024 {
            return None;
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    };
    fn skip_val(r: &mut BufReader<std::fs::File>, vtype: u32) -> Option<()> {
        let mut b8 = [0u8; 8];
        let mut b4 = [0u8; 4];
        match vtype {
            0 | 1 | 7 => {
                r.seek(SeekFrom::Current(1)).ok()?;
            }
            2 | 3 => {
                r.seek(SeekFrom::Current(2)).ok()?;
            }
            4 | 5 | 6 => {
                r.seek(SeekFrom::Current(4)).ok()?;
            }
            10 | 11 | 12 => {
                r.seek(SeekFrom::Current(8)).ok()?;
            }
            8 => {
                r.read_exact(&mut b8).ok()?;
                let len = u64::from_le_bytes(b8) as i64;
                r.seek(SeekFrom::Current(len)).ok()?;
            }
            9 => {
                r.read_exact(&mut b4).ok()?;
                let elem_type = u32::from_le_bytes(b4);
                r.read_exact(&mut b8).ok()?;
                let count = u64::from_le_bytes(b8);
                let fixed_elem: Option<i64> = match elem_type {
                    0 | 1 | 7 => Some(1),
                    2 | 3 => Some(2),
                    4 | 5 | 6 => Some(4),
                    10 | 11 | 12 => Some(8),
                    _ => None,
                };
                if let Some(sz) = fixed_elem {
                    r.seek(SeekFrom::Current(sz.checked_mul(count as i64)?))
                        .ok()?;
                } else {
                    for _ in 0..count {
                        skip_val(r, elem_type)?;
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }

    let _ver = read_u32(&mut r)?;
    let n_tensors = read_u64(&mut r)?;
    let n_kv = read_u64(&mut r)?;
    if n_tensors > 100_000 || n_kv > 100_000 {
        return None;
    }

    let mut arch = String::new();
    let mut has_mtp = false;
    let read_kv_int = |r: &mut BufReader<std::fs::File>, vtype: u32| -> Option<i64> {
        match vtype {
            0 => {
                let mut b = [0u8; 1];
                r.read_exact(&mut b).ok()?;
                Some(b[0] as i64)
            }
            1 => {
                let mut b = [0u8; 1];
                r.read_exact(&mut b).ok()?;
                Some(b[0] as i8 as i64)
            }
            2 => {
                let mut b = [0u8; 2];
                r.read_exact(&mut b).ok()?;
                Some(u16::from_le_bytes(b) as i64)
            }
            3 => {
                let mut b = [0u8; 2];
                r.read_exact(&mut b).ok()?;
                Some(i16::from_le_bytes(b) as i64)
            }
            4 => Some(read_u32(r)? as i64),
            5 => Some(read_u32(r)? as i32 as i64),
            10 => Some(read_u64(r)? as i64),
            11 => Some(read_u64(r)? as i64),
            _ => None,
        }
    };
    for _ in 0..n_kv {
        let key = read_str(&mut r)?;
        let vtype = read_u32(&mut r)?;
        if key == "general.architecture" && vtype == 8 {
            arch = read_str(&mut r)?;
        } else if key.ends_with(".nextn_predict_layers")
            && matches!(vtype, 0 | 1 | 2 | 3 | 4 | 5 | 10 | 11)
        {
            if let Some(n) = read_kv_int(&mut r, vtype)
                && n > 0
            {
                has_mtp = true;
            }
        } else {
            skip_val(&mut r, vtype)?;
        }
    }

    let mut has_ple_table = false;
    let mut token_embd_bytes = 0u64;
    let mut has_separate_output = false;
    let mut non_moe_bytes = 0u64;
    let mut moe_layer_bytes: std::collections::BTreeMap<u32, u64> =
        std::collections::BTreeMap::new();
    for _ in 0..n_tensors {
        let name = read_str(&mut r)?;
        let nd = read_u32(&mut r)?;
        if nd > 8 {
            return None;
        }
        let mut ne = 1u64;
        for _ in 0..nd {
            ne = ne.saturating_mul(read_u64(&mut r)?);
        }
        let ttype = read_u32(&mut r)?;
        let _offset = read_u64(&mut r)?;
        let (bs, ts) = ggml_type_block_bytes(ttype);
        let nbytes = (ne / bs.max(1)).saturating_mul(ts);

        if name == "per_layer_token_embd.weight" || name.contains("per_layer_token_embd") {
            has_ple_table = true;
        } else if name == "token_embd.weight" {
            token_embd_bytes = token_embd_bytes.saturating_add(nbytes);
            non_moe_bytes = non_moe_bytes.saturating_add(nbytes);
        } else if name == "output.weight" {
            has_separate_output = true;
            non_moe_bytes = non_moe_bytes.saturating_add(nbytes);
        } else if name.contains("_exps") {
            let blk = name
                .split('.')
                .nth(1)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            *moe_layer_bytes.entry(blk).or_insert(0) += nbytes;
        } else if !name.contains(".ple_") {
            non_moe_bytes = non_moe_bytes.saturating_add(nbytes);
        }
    }

    let moe_layers = moe_layer_bytes.len() as u32;
    let moe_layer_mibs: Vec<u64> = moe_layer_bytes
        .values()
        .map(|b| b / (1024 * 1024))
        .collect();
    let per_moe_layer_mib = if moe_layers > 0 {
        let total_moe: u64 = moe_layer_bytes.values().sum();
        (total_moe / moe_layers as u64) / (1024 * 1024)
    } else {
        0
    };
    Some(GgufOffloadLayout {
        architecture: arch,
        has_ple_table,
        has_mtp,
        token_embd_mib: token_embd_bytes / (1024 * 1024),
        has_separate_output,
        non_moe_mib: non_moe_bytes / (1024 * 1024),
        moe_layers,
        per_moe_layer_mib,
        moe_layer_mibs,
    })
}

/// Автоматически добавляет оптимальные флаги ускорения MoE/PLE/MTP под свободную VRAM GPU.
/// На современных сборках `llama.cpp` (`--moe-cache-fit`) для MoE, не помещающихся целиком в VRAM,
/// активирует динамический GPU MoE Expert Cache + параллельный `--moe-cache-cpu-share 0.95`
/// (на RTX 4060 8 GB + Ryzen 7 5700X это ускоряет `Qwen4-35B-A3B` до ~53 tok/s без спекулятивного декодинга).
/// На более старых сборках без `--moe-cache-fit` использует безопасный статический `-ncmoe`/`-ot`.
pub fn apply_auto_moe_offload(
    profile: &mut Profile,
    layout: &GgufOffloadLayout,
    free_vram_mib: u64,
    caps: ServerCapabilities,
) {
    let has_flag =
        |flags: &[String], names: &[&str]| flags.iter().any(|f| names.contains(&f.as_str()));
    let has_user_ncmoe = has_flag(
        &profile.flags,
        &["-ncmoe", "--n-cpu-moe", "-cmoe", "--cpu-moe"],
    );
    let has_user_ot = has_flag(&profile.flags, &["-ot", "--override-tensor"]);
    let has_user_ple_ot = profile
        .flags
        .iter()
        .any(|f| f.contains("per_layer_token_embd"));
    let has_user_embd_ot = profile.flags.iter().any(|f| f.contains("token_embd"));
    let has_user_moe_cache = has_flag(&profile.flags, &["--moe-cache-fit", "--moe-cache-mib"]);
    let has_user_spec = has_flag(&profile.flags, &["--spec-type"]);
    let has_user_lazy_mode = has_flag(&profile.flags, &["-lzm", "--lazy-mode"]);
    let has_user_cpu_share = has_flag(&profile.flags, &["--moe-cache-cpu-share"]);
    let has_user_b = has_flag(&profile.flags, &["-b", "--batch-size"]);
    let has_user_ub = has_flag(&profile.flags, &["-ub", "--ubatch-size"]);
    let has_user_fitt = has_flag(&profile.flags, &["-fitt", "--fit-target"]);
    let has_user_op_offload = has_flag(&profile.flags, &["--op-offload", "--no-op-offload"]);
    let has_user_draft_n_max = has_flag(&profile.flags, &["--spec-draft-n-max"]);
    let has_user_tb = has_flag(&profile.flags, &["-tb", "--threads-batch"]);

    if layout.has_ple_table && caps.supports_lazy_mode && !has_user_lazy_mode {
        profile.flags.push("--lazy-mode".into());
        profile.flags.push("auto".into());
    }

    let total_moe_mib: u64 = if !layout.moe_layer_mibs.is_empty() {
        layout.moe_layer_mibs.iter().sum()
    } else {
        layout
            .per_moe_layer_mib
            .saturating_mul(layout.moe_layers as u64)
    };
    let estimated_model_mib = layout.non_moe_mib.saturating_add(total_moe_mib);
    let spills_to_cpu =
        layout.moe_layers > 0 && estimated_model_mib.saturating_add(512) > free_vram_mib;

    if spills_to_cpu
        && caps.supports_moe_cache_fit
        && !has_user_ncmoe
        && !has_user_ot
        && !has_user_moe_cache
    {
        // ВАЖНО: явный -ot конфликтует с --moe-cache-fit и отключает динамический GPU-кэш экспертов.
        profile.flags.push("--moe-cache-fit".into());
        if caps.supports_moe_cache_cpu_share && !has_user_cpu_share {
            profile.flags.push("--moe-cache-cpu-share".into());
            profile.flags.push("0.95".into());
        }
        if !has_user_b {
            profile.flags.push("-b".into());
            profile.flags.push("2048".into());
        }
        if !has_user_ub {
            profile.flags.push("-ub".into());
            profile.flags.push("2048".into());
        }
        if !has_user_fitt {
            profile.flags.push("-fitt".into());
            profile.flags.push("256".into());
        }
        // Оставляем 2 физических/логических ядра свободными под GPU-воркер MoE-кэша (оптимум 6 потоков на 8C/16T).
        if profile.threads == Profile::default().threads && profile.threads > 4 {
            profile.threads = profile.threads.saturating_sub(2).max(4);
        }
        if !has_user_tb {
            profile.flags.push("-tb".into());
            profile.flags.push(profile.threads.to_string());
        }
    } else if !has_user_moe_cache {
        if layout.has_ple_table && caps.supports_ot && !has_user_ple_ot {
            profile.flags.push("-ot".into());
            profile
                .flags
                .push(r"per_layer_token_embd\.weight=CPU".into());
        }

        if layout.moe_layers > 0
            && (layout.per_moe_layer_mib > 0 || !layout.moe_layer_mibs.is_empty())
            && caps.supports_ncmoe
            && !has_user_ncmoe
        {
            let mut effective_non_moe_mib = layout.non_moe_mib;
            // Выгружаем token_embd на CPU только если output.weight существует отдельно (не tied как в Gemma 4!).
            if spills_to_cpu
                && layout.has_separate_output
                && layout.token_embd_mib >= 200
                && caps.supports_ot
                && !has_user_embd_ot
            {
                profile.flags.push("-ot".into());
                profile.flags.push(r"token_embd\.weight=CPU".into());
                effective_non_moe_mib = effective_non_moe_mib.saturating_sub(layout.token_embd_mib);
            }
            // Резерв под CUDA-контекст, compute buffer и KV-кэш q8_0 (~1100 МиБ для безопасности без OOM).
            let reserved_mib = effective_non_moe_mib.saturating_add(1100);
            let avail_for_moe = free_vram_mib.saturating_sub(reserved_mib);
            let gpu_moe_layers = if !layout.moe_layer_mibs.is_empty() {
                let mut used = 0u64;
                let mut count = 0u32;
                for &layer_mib in layout.moe_layer_mibs.iter().rev() {
                    if used.saturating_add(layer_mib) <= avail_for_moe {
                        used = used.saturating_add(layer_mib);
                        count += 1;
                    } else {
                        break;
                    }
                }
                count
            } else {
                (avail_for_moe / layout.per_moe_layer_mib).min(layout.moe_layers as u64) as u32
            };
            let cpu_moe_layers = layout.moe_layers.saturating_sub(gpu_moe_layers);
            if cpu_moe_layers > 0 {
                profile.flags.push("-ncmoe".into());
                profile.flags.push(cpu_moe_layers.to_string());
                if caps.supports_no_op_offload && !has_user_op_offload {
                    profile.flags.push("--no-op-offload".into());
                }
            }
        }
    }

    if layout.has_mtp && caps.supports_draft_mtp && !has_user_spec {
        profile.flags.push("--spec-type".into());
        profile.flags.push("draft-mtp".into());
        if caps.supports_draft_n_max && !has_user_draft_n_max {
            profile.flags.push("--spec-draft-n-max".into());
            profile.flags.push("2".into());
        }
    }
}

fn apply_cpu_layout_args(
    args: &mut Vec<String>,
    gguf_layout: Option<&GgufOffloadLayout>,
    caps: ServerCapabilities,
) {
    if gguf_layout.is_some_and(|l| l.has_ple_table)
        && caps.supports_lazy_mode
        && !args.iter().any(|x| x == "-lzm" || x == "--lazy-mode")
    {
        args.push("--lazy-mode".into());
        args.push("auto".into());
    }
}

fn validate_profile_flags(flags: &[String]) -> Result<()> {
    let mut i = 0;
    while i < flags.len() {
        let key = flags[i].as_str();
        match key {
            "--moe-cache-fit"
            | "--no-op-offload"
            | "--op-offload"
            | "--no-repack"
            | "--repack"
            | "-cmoe"
            | "--cpu-moe"
            | "--backend-sampling"
            | "--no-backend-sampling"
            | "--no-host"
            | "--jinja" => {
                i += 1;
                continue;
            }
            _ => {}
        }
        let Some(val) = flags.get(i + 1).map(String::as_str) else {
            bail!("Непарный экспертный флаг профиля: {key}");
        };
        match key {
            "-ncmoe" | "--n-cpu-moe" => {
                let n = val.parse::<u32>().context("Неверное число CPU MoE слоёв")?;
                if n > 1024 {
                    bail!("Слишком много MoE слоёв");
                }
            }
            "-ngl" | "--n-gpu-layers" | "--gpu-layers" => {
                let n = val.parse::<u32>().context("Неверное число GPU слоёв")?;
                if n > 1024 {
                    bail!("Слишком много GPU слоёв");
                }
            }
            "--fit" | "-fit" => {
                if !matches!(val, "on" | "off") {
                    bail!("Неподдерживаемый --fit: {val}");
                }
            }
            "--reasoning" => {
                if !matches!(val, "on" | "off" | "auto") {
                    bail!("Неподдерживаемый --reasoning: {val}");
                }
            }
            "--reasoning-effort" => {
                if !matches!(
                    val,
                    "off" | "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "auto"
                ) {
                    bail!("Неподдерживаемый --reasoning-effort: {val}");
                }
            }
            "-fa" | "--flash-attn" => {
                if !matches!(val, "on" | "off" | "auto") {
                    bail!("Неподдерживаемый --flash-attn: {val}");
                }
            }
            "--model-draft" | "--spec-draft-model" | "-md" => {
                if val.is_empty()
                    || val.len() > 4096
                    || val.chars().any(char::is_control)
                    || !val.to_ascii_lowercase().ends_with(".gguf")
                {
                    bail!("Некорректный путь draft-модели");
                }
            }
            "--spec-draft-ngl" | "-ngld" | "--gpu-layers-draft" => {
                let n = val.parse::<i32>().context("Неверный --spec-draft-ngl")?;
                if !(-1..=1024).contains(&n) {
                    bail!("Значение --spec-draft-ngl вне диапазона");
                }
            }
            "--spec-draft-n-ubatch" => {
                let n = val
                    .parse::<u32>()
                    .context("Неверный --spec-draft-n-ubatch")?;
                if !(32..=4096).contains(&n) {
                    bail!("Значение --spec-draft-n-ubatch должно быть 32..=4096");
                }
            }
            "--spec-draft-threads" | "-td" => {
                let n = val
                    .parse::<u32>()
                    .context("Неверный --spec-draft-threads")?;
                if !(1..=256).contains(&n) {
                    bail!("Значение --spec-draft-threads должно быть 1..=256");
                }
            }
            "--spec-ngram-mod-n-match" | "--spec-ngram-mod-n-min" | "--spec-ngram-mod-n-max" => {
                let n = val.parse::<u32>().context("Неверный ngram-mod параметр")?;
                if !(1..=1024).contains(&n) {
                    bail!("Значение {key} должно быть 1..=1024");
                }
            }
            "--spec-ngram-map-k-size-n"
            | "--spec-ngram-map-k-size-m"
            | "--spec-ngram-map-k-min-hits" => {
                let n = val
                    .parse::<u32>()
                    .context("Неверный ngram-map-k параметр")?;
                if !(1..=1024).contains(&n) {
                    bail!("Значение {key} должно быть 1..=1024");
                }
            }
            "-ot" | "--override-tensor" => {
                if val.len() > 1024 || !val.ends_with("=CPU") || val.chars().any(char::is_control) {
                    bail!("Разрешена только карта экспертных тензоров в CPU");
                }
            }
            "--moe-cache-mib" => {
                let n = val.parse::<u32>().context("Неверный --moe-cache-mib")?;
                if n > 262_144 {
                    bail!("Слишком большой --moe-cache-mib");
                }
            }
            "--moe-cache-cpu-share" => {
                let f = val
                    .parse::<f32>()
                    .context("Неверный --moe-cache-cpu-share")?;
                if !f.is_finite() || !(0.0..=1.0).contains(&f) {
                    bail!("Значение --moe-cache-cpu-share должно быть в 0.0..=1.0");
                }
            }
            "--spec-type" => {
                let allowed = [
                    "none",
                    "ngram-mod",
                    "ngram-simple",
                    "ngram-cache",
                    "ngram-map-k",
                    "ngram-map-k4v",
                    "draft-mtp",
                    "draft-dflash",
                    "draft-dflash2",
                    "draft-lilicorr",
                    "draft-dspark",
                ];
                let list: Vec<&str> = val.split(',').map(str::trim).collect();
                if list.is_empty() || list.iter().any(|t| !allowed.contains(t)) {
                    bail!("Неподдерживаемый режим speculative decoding: {val}");
                }
            }
            "--spec-draft-n-max" => {
                let n = val.parse::<u32>().context("Неверный --spec-draft-n-max")?;
                if !(1..=16).contains(&n) {
                    bail!("Значение --spec-draft-n-max должно быть в 1..=16");
                }
            }
            "--spec-draft-p-min" => {
                let f = val.parse::<f32>().context("Неверный --spec-draft-p-min")?;
                if !f.is_finite() || !(0.0..=1.0).contains(&f) {
                    bail!("Значение --spec-draft-p-min должно быть в 0.0..=1.0");
                }
            }
            "--spec-draft-sampling" => {
                if !matches!(val, "greedy" | "probabilistic") {
                    bail!("Неподдерживаемый --spec-draft-sampling: {val}");
                }
            }
            "--poll" => {
                let n = val.parse::<u32>().context("Неверный --poll")?;
                if n > 100 {
                    bail!("Значение --poll должно быть в 0..=100");
                }
            }
            "-lzm" | "--lazy-mode" => {
                if !matches!(val, "auto" | "on" | "off" | "none") {
                    bail!("Неподдерживаемый --lazy-mode: {val}");
                }
            }
            "-lm" | "--load-mode" => {
                if !matches!(
                    val,
                    "auto" | "mmap" | "none" | "mlock" | "mmap+mlock" | "dio"
                ) {
                    bail!("Неподдерживаемый --load-mode: {val}");
                }
            }
            "-b" | "--batch-size" => {
                let n = val.parse::<u32>().context("Неверный --batch-size")?;
                if !(64..=16_384).contains(&n) {
                    bail!("Значение --batch-size должно быть в 64..=16384");
                }
            }
            "-ub" | "--ubatch-size" => {
                let n = val.parse::<u32>().context("Неверный --ubatch-size")?;
                if !(32..=4096).contains(&n) {
                    bail!("Значение --ubatch-size должно быть в 32..=4096");
                }
            }
            "-fitt" | "--fit-target" => {
                let n = val.parse::<u32>().context("Неверный --fit-target")?;
                if !(16..=8192).contains(&n) {
                    bail!("Значение --fit-target должно быть в 16..=8192");
                }
            }
            "-tb" | "--threads-batch" => {
                let n = val.parse::<u32>().context("Неверный --threads-batch")?;
                if !(1..=256).contains(&n) {
                    bail!("Значение --threads-batch должно быть в 1..=256");
                }
            }
            "--prio" => {
                let n = val.parse::<i32>().context("Неверный --prio")?;
                if !(-1..=2).contains(&n) {
                    bail!("Значение --prio должно быть в -1..=2");
                }
            }
            _ => bail!("Не разрешён флаг профиля: {key}"),
        }
        i += 2;
    }
    Ok(())
}

/// Каталог дискового кэша промптов (KV-состояние префикса) для llama-server.
/// Позволяет повторно использовать системный промпт и определения инструментов между запусками.
fn prompt_cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/home/kirpich/.cache"));
    let dir = base.join("kaic").join("prompt-cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn repack_cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| PathBuf::from("/home/kirpich/.cache"));
    let dir = base.join("kaic").join("repack-cache");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn add_prompt_cache_args(a: &mut Vec<String>, flags: &[String]) {
    if !flags
        .iter()
        .any(|f| matches!(f.as_str(), "-cram" | "--cache-ram"))
    {
        a.extend(["-cram".into(), "2048".into()]);
    }
    if !flags
        .iter()
        .any(|f| matches!(f.as_str(), "-cdisk" | "--cache-disk"))
    {
        a.extend([
            "-cdisk".into(),
            prompt_cache_dir().to_string_lossy().into_owned(),
        ]);
    }
    if !flags.iter().any(|f| f == "--cache-disk-max-size") {
        a.extend(["--cache-disk-max-size".into(), "4096".into()]);
    }
}

pub fn server_args(path: &Path, port: u16, p: &Profile) -> Result<Vec<String>> {
    validate_profile_flags(&p.flags)?;
    let has_flag = |names: &[&str]| p.flags.iter().any(|f| names.contains(&f.as_str()));
    let mut a = vec![
        "--model".into(),
        path.to_str().context("Путь модели не UTF-8")?.into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
    ];
    if !has_flag(&["--fit", "-fit"]) {
        a.extend(["--fit".into(), "on".into()]);
    }
    a.extend(["-c".into(), p.context.to_string()]);
    if !has_flag(&["-b", "--batch-size"]) {
        a.extend(["-b".into(), "2048".into()]);
    }
    if !has_flag(&["-ub", "--ubatch-size"]) {
        a.extend(["-ub".into(), "512".into()]);
    }
    if !has_flag(&["-fa", "--flash-attn"]) {
        a.extend(["-fa".into(), "on".into()]);
    }
    if !has_flag(&["-fitt", "--fit-target"]) {
        a.extend(["-fitt".into(), "384".into()]);
    }
    a.extend([
        "-t".into(),
        p.threads.to_string(),
        "-ctk".into(),
        p.cache.clone(),
        "-ctv".into(),
        p.cache.clone(),
        "-np".into(),
        "1".into(),
        "--offline".into(),
        "--no-webui".into(),
        "--no-context-shift".into(),
        "--log-disable".into(),
    ]);
    if !has_flag(&["--reasoning", "-rea"]) {
        a.extend(["--reasoning".into(), "off".into()]);
    }
    add_prompt_cache_args(&mut a, &p.flags);
    a.extend_from_slice(&p.flags);
    Ok(a)
}

/// Аргументы запуска `llama-server` строго на CPU (без выгрузки слоёв на GPU и с отключённым `--fit`).
pub fn server_args_cpu(
    path: &Path,
    port: u16,
    p: &Profile,
    supports_device_flag: bool,
) -> Result<Vec<String>> {
    validate_profile_flags(&p.flags)?;
    let model_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let topo = crate::agent::detect_cpu_topology();
    let tuning = crate::agent::autotune_cpu_profile(&topo, model_bytes, true);
    let threads = if p.threads == Profile::default().threads {
        tuning.gen_threads
    } else {
        p.threads.min(tuning.gen_threads.max(2))
    };
    let mut a = vec![
        "--model".into(),
        path.to_str().context("Путь модели не UTF-8")?.into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "--fit".into(),
        "off".into(),
    ];
    if supports_device_flag {
        a.push("--device".into());
        a.push("none".into());
    }
    a.extend([
        "-ngl".into(),
        "0".into(),
        "-c".into(),
        p.context.to_string(),
        "-b".into(),
        tuning.batch_size.to_string(),
        "-ub".into(),
        tuning.ubatch_size.to_string(),
        "-fa".into(),
        tuning.flash_attn,
        "-t".into(),
        threads.to_string(),
        "-ctk".into(),
        tuning.kv_cache_type_k,
        "-ctv".into(),
        tuning.kv_cache_type_v,
        "-np".into(),
        "1".into(),
        "--offline".into(),
        "--no-webui".into(),
        "--no-context-shift".into(),
        "--log-disable".into(),
        "--reasoning".into(),
        "off".into(),
    ]);
    add_prompt_cache_args(&mut a, &p.flags);
    Ok(a)
}

/// Проверяет через `nvidia-smi`, активны ли на GPU процессы обучения/оценки Klinker
/// (не создаёт CUDA-контекст и не потребляет VRAM).
pub fn klinker_gpu_active() -> bool {
    klinker_gpu_active_with(std::ffi::OsStr::new("nvidia-smi"))
}

fn klinker_gpu_active_with(program: &std::ffi::OsStr) -> bool {
    let Ok(output) = Command::new(program)
        .args(["--query-compute-apps=process_name", "--format=csv,noheader"])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    text.contains("klinker") || text.contains("domain_val_eval")
}

/// Запрашивает свободную и общую VRAM через `nvidia-smi` без создания CUDA-контекста.
pub fn probe_gpu_vram() -> Result<GpuVramInfo> {
    probe_gpu_vram_with(std::ffi::OsStr::new("nvidia-smi"))
}

fn probe_gpu_vram_with(program: &std::ffi::OsStr) -> Result<GpuVramInfo> {
    let output = Command::new(program)
        .args([
            "--query-gpu=memory.free,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .context("Не удалось опросить VRAM GPU через nvidia-smi")?;
    if !output.status.success() {
        bail!("nvidia-smi завершился с ошибкой ({})", output.status);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut best: Option<GpuVramInfo> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut cols = trimmed.split(',').map(str::trim);
        let Some(free_raw) = cols.next() else {
            continue;
        };
        let Ok(free_mib) = free_raw.parse::<u64>() else {
            continue;
        };
        let total_mib = cols.next().and_then(|t| t.parse::<u64>().ok());
        let info = GpuVramInfo {
            free_mib,
            total_mib,
        };
        if best.is_none_or(|b| info.free_mib > b.free_mib) {
            best = Some(info);
        }
    }
    best.context("nvidia-smi не вернул числовой объём свободной VRAM")
}

pub fn gpu_available() -> Result<()> {
    gpu_available_with(std::ffi::OsStr::new("nvidia-smi"))
}
fn gpu_available_with(program: &std::ffi::OsStr) -> Result<()> {
    let output = Command::new(program)
        .args([
            "--query-compute-apps=pid,process_name",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .context("Не удалось проверить GPU через nvidia-smi. Проверьте драйвер NVIDIA.")?;
    if !output.status.success() {
        bail!(
            "GPU недоступен: nvidia-smi не связался с драйвером. Запуск модели отложен; проверьте драйвер и доступ к GPU."
        );
    }
    // Other compute workloads are not a launch veto.
    // llama.cpp reports actual capacity errors; never kill unrelated processes.
    Ok(())
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelIdentity {
    path: PathBuf,
    projector: Option<PathBuf>,
    sha: String,
    size: u64,
    dev: u64,
    ino: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl ModelIdentity {
    fn of(model: &Model) -> Result<Self> {
        if !model.loadable() {
            bail!("Модель не проверена или файл изменился");
        }
        let path = model.path.canonicalize()?;
        let m = path.metadata()?;
        Ok(Self {
            path,
            projector: None,
            sha: model.sha256.clone(),
            size: m.len(),
            dev: m.dev(),
            ino: m.ino(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        })
    }
}
struct InstanceKey {
    path: PathBuf,
    secret: crate::kaic::Secret,
}
impl InstanceKey {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("kaic-studio-{}.key", uuid::Uuid::new_v4()));
        let secret =
            crate::kaic::Secret::new(format!("{}{}", uuid::Uuid::new_v4(), uuid::Uuid::new_v4()));
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)?;
        let owned = Self { path, secret };
        f.write_all(owned.secret.expose().as_bytes())?;
        f.sync_all()?;
        Ok(owned)
    }
}
impl Drop for InstanceKey {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
/// Проверяет через платформенный адаптер (`crate::platform::listener_owned_by`), что LISTEN-сокет принадлежит child `pid`.
pub fn listener_owned_by(pid: u32, port: u16) -> Result<bool> {
    crate::platform::listener_owned_by(pid, port)
}
fn require_owned_listener(child: &mut Child, port: u16) -> Result<()> {
    if child.try_wait()?.is_some() || !listener_owned_by(child.id(), port)? {
        bail!("Endpoint не принадлежит собственному живому llama-server; история не отправлена");
    }
    Ok(())
}
pub struct ManagedServer {
    child: Child,
    pub repo: String,
    pub profile: Profile,
    pub endpoint: LocalEndpoint,
    pub backend: ActiveBackend,
    pub engine_kind: ActiveEngineKind,
    pub device_mode: ComputeDevice,
    requested_context: u32,
    identity: ModelIdentity,
    key: InstanceKey,
    port: u16,
}
impl Drop for ManagedServer {
    fn drop(&mut self) {
        // Даём llama-server корректно завершиться по SIGTERM: при этом он
        // сбрасывает RAM prompt-cache (KV-префиксы) на диск для следующего запуска.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl ManagedServer {
    pub async fn start(model: &Model, override_context: u32, cancel: &Cancel) -> Result<Self> {
        Self::start_with_device(
            model,
            override_context,
            ComputeDevice::from_env(),
            cancel,
            |_| {},
        )
        .await
    }

    pub async fn start_with_device(
        model: &Model,
        override_context: u32,
        device: ComputeDevice,
        cancel: &Cancel,
        on_status: impl FnMut(String),
    ) -> Result<Self> {
        Self::start_with_projector(model, override_context, device, None, cancel, on_status).await
    }

    pub async fn start_with_projector(
        model: &Model,
        override_context: u32,
        device: ComputeDevice,
        projector: Option<&Path>,
        cancel: &Cancel,
        on_status: impl FnMut(String),
    ) -> Result<Self> {
        Self::start_with_projector_and_engine(
            model,
            override_context,
            device,
            projector,
            LocalEnginePreference::from_env(),
            cancel,
            on_status,
        )
        .await
    }

    pub async fn start_with_projector_and_engine(
        model: &Model,
        override_context: u32,
        device: ComputeDevice,
        projector: Option<&Path>,
        engine_pref: LocalEnginePreference,
        cancel: &Cancel,
        on_status: impl FnMut(String),
    ) -> Result<Self> {
        let bin = PathBuf::from(format!("{BINDIR}/llama-server"));
        Self::start_with_bins_and_engine(
            model,
            override_context,
            device,
            engine_pref,
            cancel,
            &bin,
            std::ffi::OsStr::new("nvidia-smi"),
            projector,
            on_status,
        )
        .await
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    async fn start_with_bins(
        model: &Model,
        override_context: u32,
        device: ComputeDevice,
        cancel: &Cancel,
        llama_server_bin: &Path,
        nvidia_smi_bin: &std::ffi::OsStr,
        projector: Option<&Path>,
        on_status: impl FnMut(String),
    ) -> Result<Self> {
        Self::start_with_bins_and_engine(
            model,
            override_context,
            device,
            LocalEnginePreference::from_env(),
            cancel,
            llama_server_bin,
            nvidia_smi_bin,
            projector,
            on_status,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_bins_and_engine(
        model: &Model,
        override_context: u32,
        device: ComputeDevice,
        eng_pref: LocalEnginePreference,
        cancel: &Cancel,
        llama_server_bin: &Path,
        nvidia_smi_bin: &std::ffi::OsStr,
        projector: Option<&Path>,
        mut on_status: impl FnMut(String),
    ) -> Result<Self> {
        if cancel.is_cancelled() {
            bail!("Запуск модели остановлен");
        }
        if !model.loadable() {
            bail!("Модель не проверена, отсутствует или размер не совпадает с манифестом");
        }
        // Re-read at every new model start, never cache tuning values across launches.
        let mut base_profile = live_profile(&model.repo)?;
        if override_context > 0 {
            if !(512..=2_097_152).contains(&override_context) {
                bail!("Контекст должен быть от 512 до 2097152");
            }
            base_profile.context = override_context;
        }
        let requested_context = base_profile.context;
        let mut identity = ModelIdentity::of(model)?;
        identity.projector = projector.map(Path::canonicalize).transpose()?;

        let help = Command::new(llama_server_bin)
            .env_clear()
            .env(
                "LD_LIBRARY_PATH",
                format!("{BINDIR}:/opt/cuda/lib64:/opt/cuda/targets/x86_64-linux/lib"),
            )
            .env("CUDA_VISIBLE_DEVICES", "")
            .arg("--help")
            .output()
            .context("Не найден llama-server")?;
        let help = String::from_utf8_lossy(&help.stdout);
        for flag in [
            "--fit",
            "--no-context-shift",
            "--no-webui",
            "--reasoning",
            "--offline",
            "--api-key-file",
            "--alias",
        ] {
            if !help.contains(flag) {
                bail!("Установленный llama-server не подтверждает параметр {flag}");
            }
        }
        let caps = ServerCapabilities::from_help(&help);
        let gguf_layout = inspect_gguf_layout(&identity.path);

        let mut cpu_profile = base_profile.clone();
        if override_context == 0 && cpu_profile.context > 32_768 {
            cpu_profile.context = 32_768;
        }

        match device {
            ComputeDevice::Cpu => {
                on_status(format!("Запуск {} на CPU (GPU отключён)…", model.alias()));
                Self::spawn_attempt(
                    llama_server_bin,
                    model,
                    &identity,
                    cpu_profile,
                    requested_context,
                    device,
                    ActiveBackend::CpuForced,
                    true,
                    caps,
                    gguf_layout.as_ref(),
                    cancel,
                )
                .await
            }
            ComputeDevice::GpuOnly => {
                gpu_available_with(nvidia_smi_bin)?;
                let free_vram_mib = probe_gpu_vram_with(nvidia_smi_bin).ok().map(|v| v.free_mib);
                let is_default_bin = llama_server_bin.starts_with(BINDIR);
                if is_default_bin
                    && eng_pref == LocalEnginePreference::RustingStrata
                    && let Some(rs_bin) = find_rustingstrata_binary()
                {
                    on_status(format!(
                        "Запуск {} через RustingStrata (CUDA, --vram-margin {DEFAULT_RUSTINGSTRATA_VRAM_MARGIN_MIB} МиБ)…",
                        model.alias()
                    ));
                    match Self::spawn_rustingstrata_attempt(
                        &rs_bin,
                        model,
                        &identity,
                        base_profile.clone(),
                        requested_context,
                        device,
                        ActiveBackend::Gpu { free_vram_mib },
                        false,
                        gguf_layout.as_ref(),
                        cancel,
                    )
                    .await
                    {
                        Ok(srv) => return Ok(srv),
                        Err(err) if eng_pref == LocalEnginePreference::RustingStrata => {
                            return Err(err);
                        }
                        Err(err) => {
                            if cancel.is_cancelled() {
                                return Err(err);
                            }
                            on_status(format!(
                                "RustingStrata не запустился ({err:#}) — переход на llama-server…"
                            ));
                        }
                    }
                }
                let mut gpu_profile = base_profile;
                if let (Some(layout), Some(vram)) = (&gguf_layout, free_vram_mib) {
                    apply_auto_moe_offload(&mut gpu_profile, layout, vram, caps);
                }
                on_status(format!("Запуск {} на GPU…", model.alias()));
                Self::spawn_attempt(
                    llama_server_bin,
                    model,
                    &identity,
                    gpu_profile,
                    requested_context,
                    device,
                    ActiveBackend::Gpu { free_vram_mib },
                    false,
                    caps,
                    gguf_layout.as_ref(),
                    cancel,
                )
                .await
            }
            ComputeDevice::Auto => {
                if klinker_gpu_active_with(nvidia_smi_bin) {
                    let reason = "активный GPU-процесс Klinker".to_string();
                    on_status(
                        "Обнаружен активный GPU-процесс Klinker — запускаю локальную модель на CPU, чтобы не мешать обучению."
                            .into(),
                    );
                    return Self::spawn_attempt(
                        llama_server_bin,
                        model,
                        &identity,
                        cpu_profile,
                        requested_context,
                        device,
                        ActiveBackend::CpuFallback { reason },
                        true,
                        caps,
                        gguf_layout.as_ref(),
                        cancel,
                    )
                    .await;
                }
                match probe_gpu_vram_with(nvidia_smi_bin) {
                    Err(_) => {
                        let reason = "драйвер GPU недоступен".to_string();
                        on_status(format!(
                            "GPU недоступен — автоматический запуск {} на CPU…",
                            model.alias()
                        ));
                        Self::spawn_attempt(
                            llama_server_bin,
                            model,
                            &identity,
                            cpu_profile,
                            requested_context,
                            device,
                            ActiveBackend::CpuFallback { reason },
                            true,
                            caps,
                            gguf_layout.as_ref(),
                            cancel,
                        )
                        .await
                    }
                    Ok(vram) if vram.free_mib < MIN_SAFE_GPU_FREE_VRAM_MIB => {
                        let reason = format!(
                            "свободно {} МиБ VRAM при пороге {} МиБ",
                            vram.free_mib, MIN_SAFE_GPU_FREE_VRAM_MIB
                        );
                        on_status(format!(
                            "Недостаточно свободной VRAM GPU ({} МиБ) — автоматический запуск {} на CPU…",
                            vram.free_mib,
                            model.alias()
                        ));
                        Self::spawn_attempt(
                            llama_server_bin,
                            model,
                            &identity,
                            cpu_profile,
                            requested_context,
                            device,
                            ActiveBackend::CpuFallback { reason },
                            true,
                            caps,
                            gguf_layout.as_ref(),
                            cancel,
                        )
                        .await
                    }
                    Ok(vram) => {
                        let is_default_bin = llama_server_bin.starts_with(BINDIR);
                        if is_default_bin
                            && eng_pref == LocalEnginePreference::RustingStrata
                            && let Some(rs_bin) = find_rustingstrata_binary()
                        {
                            on_status(format!(
                                "Запуск {} через RustingStrata (CUDA, свободно {} МиБ VRAM)…",
                                model.alias(),
                                vram.free_mib
                            ));
                            match Self::spawn_rustingstrata_attempt(
                                &rs_bin,
                                model,
                                &identity,
                                base_profile.clone(),
                                requested_context,
                                device,
                                ActiveBackend::Gpu {
                                    free_vram_mib: Some(vram.free_mib),
                                },
                                false,
                                gguf_layout.as_ref(),
                                cancel,
                            )
                            .await
                            {
                                Ok(srv) => return Ok(srv),
                                Err(err) if eng_pref == LocalEnginePreference::RustingStrata => {
                                    return Err(err);
                                }
                                Err(err) => {
                                    if cancel.is_cancelled() {
                                        return Err(err);
                                    }
                                    on_status(format!(
                                        "RustingStrata не запустился ({err:#}) — переход на llama-server…"
                                    ));
                                }
                            }
                        }
                        let mut gpu_profile = base_profile;
                        if let Some(layout) = &gguf_layout {
                            apply_auto_moe_offload(&mut gpu_profile, layout, vram.free_mib, caps);
                        }
                        on_status(format!(
                            "Запуск {} на GPU (свободно {} МиБ VRAM)…",
                            model.alias(),
                            vram.free_mib
                        ));
                        match Self::spawn_attempt(
                            llama_server_bin,
                            model,
                            &identity,
                            gpu_profile,
                            requested_context,
                            device,
                            ActiveBackend::Gpu {
                                free_vram_mib: Some(vram.free_mib),
                            },
                            false,
                            caps,
                            gguf_layout.as_ref(),
                            cancel,
                        )
                        .await
                        {
                            Ok(srv) => Ok(srv),
                            Err(gpu_err) => {
                                if cancel.is_cancelled() {
                                    return Err(gpu_err);
                                }
                                on_status(format!(
                                    "Не хватило памяти GPU при старте — перезапуск {} на CPU…",
                                    model.alias()
                                ));
                                let reason = "ошибка выделения памяти GPU при старте".to_string();
                                Self::spawn_attempt(
                                llama_server_bin,
                                model,
                                &identity,
                                cpu_profile,
                                requested_context,
                                device,
                                ActiveBackend::CpuFallback { reason },
                                true,
                                caps,
                                gguf_layout.as_ref(),
                                cancel,
                            )
                            .await
                            .with_context(|| {
                                format!(
                                    "Запуск на GPU не удался ({gpu_err:#}), резервный запуск на CPU также завершился ошибкой"
                                )
                            })
                            }
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_attempt(
        llama_server_bin: &Path,
        model: &Model,
        identity: &ModelIdentity,
        profile: Profile,
        requested_context: u32,
        device_mode: ComputeDevice,
        backend: ActiveBackend,
        cpu_only: bool,
        caps: ServerCapabilities,
        gguf_layout: Option<&GgufOffloadLayout>,
        cancel: &Cancel,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let mut args = if cpu_only {
            server_args_cpu(&identity.path, port, &profile, caps.supports_device_flag)?
        } else {
            server_args(&identity.path, port, &profile)?
        };
        if cpu_only {
            apply_cpu_layout_args(&mut args, gguf_layout, caps);
        }
        let cpu_tuning = if cpu_only {
            let model_bytes = std::fs::metadata(&identity.path)
                .map(|m| m.len())
                .unwrap_or(0);
            Some(crate::agent::autotune_cpu_profile(
                &crate::agent::detect_cpu_topology(),
                model_bytes,
                true,
            ))
        } else {
            None
        };
        let is_moe = gguf_layout.is_some_and(|l| l.moe_layers > 0);
        let has_cpu_moe_offload = args.iter().any(|x| {
            matches!(
                x.as_str(),
                "--moe-cache-fit"
                    | "--moe-cache-mib"
                    | "-ncmoe"
                    | "--n-cpu-moe"
                    | "-cmoe"
                    | "--cpu-moe"
            )
        });
        let has_moe_cache = args
            .iter()
            .any(|x| matches!(x.as_str(), "--moe-cache-fit" | "--moe-cache-mib"));
        if caps.supports_threads_batch && !args.iter().any(|x| x == "-tb" || x == "--threads-batch")
        {
            let tb = if let Some(t) = &cpu_tuning {
                t.batch_threads
            } else {
                let topo = crate::agent::detect_cpu_topology();
                crate::agent::autotune_cpu_profile(&topo, 0, true)
                    .batch_threads
                    .max(profile.threads)
            };
            args.extend(["-tb".into(), tb.to_string()]);
        }
        if caps.supports_poll && !has_moe_cache && !args.iter().any(|x| x == "--poll") {
            let poll = cpu_tuning.as_ref().map_or(100, |t| t.poll_level);
            args.extend(["--poll".into(), poll.to_string()]);
        }
        if caps.supports_spec_type
            && !has_cpu_moe_offload
            && !is_moe
            && !args.iter().any(|x| x == "--spec-type")
        {
            let spec = cpu_tuning
                .as_ref()
                .and_then(|t| t.spec_type.as_deref())
                .unwrap_or("ngram-mod");
            args.extend(["--spec-type".into(), spec.into()]);
        }
        if caps.supports_slot_prompt_similarity
            && !args
                .iter()
                .any(|x| x == "-sps" || x == "--slot-prompt-similarity")
        {
            args.extend(["-sps".into(), "0.50".into()]);
        }
        if let Some(projector) = &identity.projector {
            args.extend([
                "--mmproj".into(),
                projector.display().to_string(),
                "--no-mmproj-offload".into(),
            ]);
        }
        if caps.supports_lora
            && !args.iter().any(|x| x == "--lora")
            && let Some(lora) = crate::catalog::find_model_lora(
                &identity.path,
                gguf_layout.map(|l| l.architecture.as_str()),
            )
        {
            args.extend(["--lora".into(), lora.display().to_string()]);
        }
        // DFlash sidecar (dflash-*.gguf рядом с целевой моделью):
        // подключаем только когда профиль явно просит draft-dflash*, не подменяя ngram/MTP.
        let wants_dflash_draft = args.windows(2).any(|w| {
            w[0] == "--spec-type"
                && w[1]
                    .split(',')
                    .any(|t| matches!(t.trim(), "draft-dflash" | "draft-dflash2"))
        });
        // A short Muse prompt already costs several seconds on a hybrid host.
        // Reuse the existing bounded KV cache across one-shot CLI processes.
        if wants_dflash_draft
            && caps.supports_cache_disk_min_tokens
            && gguf_layout.is_some_and(|layout| layout.architecture == "muse-glimmer")
            && args.iter().any(|a| a == "-cdisk" || a == "--cache-disk")
            && !args.iter().any(|a| a == "--cache-disk-min-tokens")
        {
            args.extend(["--cache-disk-min-tokens".into(), "128".into()]);
        }
        if wants_dflash_draft
            && !args
                .iter()
                .any(|x| matches!(x.as_str(), "--model-draft" | "--spec-draft-model" | "-md"))
            && let Some(draft) = crate::catalog::find_model_draft(&identity.path)
        {
            args.extend(["--model-draft".into(), draft.display().to_string()]);
        }
        let key = InstanceKey::new()?;
        let alias = format!("kaic-studio-{}", uuid::Uuid::new_v4());
        args.extend([
            "--api-key-file".into(),
            key.path.to_string_lossy().into(),
            "--alias".into(),
            alias.clone(),
        ]);
        let mut launch = Command::new(llama_server_bin);
        // Own child must die with KAIC Studio: an orphaned server would hold VRAM
        // and make the next launch fail. Only our own child receives the signal.
        unsafe {
            use std::os::unix::process::CommandExt;
            launch.pre_exec(|| crate::platform::set_parent_death_signal());
        }
        launch.env_clear().env(
            "LD_LIBRARY_PATH",
            format!("{BINDIR}:/opt/cuda/lib64:/opt/cuda/targets/x86_64-linux/lib"),
        );
        launch.env("LLAMA_REPACK_CACHE_DIR", repack_cache_dir());
        if wants_dflash_draft {
            // Keep DFlash feature staging on host copies: on 8 GB cards a tight fit can
            // otherwise succeed for the 260 MiB device buffer and later OOM CUDA graphs.
            launch.env("LLAMA_DFLASH_DEV", "0");
        }
        if cpu_only {
            launch
                .env("CUDA_VISIBLE_DEVICES", "")
                .env("HIP_VISIBLE_DEVICES", "")
                .env("ROCR_VISIBLE_DEVICES", "")
                .env("GGML_VK_VISIBLE_DEVICES", "");
        }
        let mut child = launch
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("Не удалось запустить llama-server")?;
        let stderr_tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let t = line.trim().to_string();
                    if t.is_empty() {
                        continue;
                    }
                    if let Ok(mut buf) = tail.lock() {
                        buf.push(t);
                        if buf.len() > 20 {
                            let excess = buf.len() - 20;
                            buf.drain(0..excess);
                        }
                    }
                }
            });
        }
        let mut server = Self {
            child,
            repo: model.repo.clone(),
            profile,
            endpoint: LocalEndpoint::parse(&format!("http://127.0.0.1:{port}"))?,
            backend,
            engine_kind: ActiveEngineKind::LlamaCpp,
            device_mode,
            requested_context,
            identity: identity.clone(),
            key,
            port,
        };
        let http = client()?;
        let start = Instant::now();
        loop {
            if cancel.is_cancelled() {
                bail!("Загрузка отменена; собственный процесс выгружен");
            }
            if let Some(status) = server.child.try_wait()? {
                std::thread::sleep(Duration::from_millis(50));
                let detail = stderr_tail
                    .lock()
                    .ok()
                    .map(|buf| {
                        let errs: Vec<&str> = buf
                            .iter()
                            .filter(|l| {
                                l.contains(" E ")
                                    || l.contains("error")
                                    || l.contains("failed")
                                    || l.contains("not found")
                                    || l.contains("out of memory")
                            })
                            .map(String::as_str)
                            .collect();
                        if !errs.is_empty() {
                            errs.into_iter()
                                .rev()
                                .take(3)
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect::<Vec<_>>()
                                .join("\n")
                        } else {
                            buf.iter()
                                .rev()
                                .take(4)
                                .cloned()
                                .collect::<Vec<_>>()
                                .into_iter()
                                .rev()
                                .collect::<Vec<_>>()
                                .join("\n")
                        }
                    })
                    .unwrap_or_default();
                if detail.is_empty() {
                    bail!(
                        "llama-server завершился ({status}). Проверьте совместимость GGUF, объём памяти и профиль."
                    );
                } else {
                    bail!("llama-server завершился ({status}):\n{detail}");
                }
            }
            if start.elapsed() > Duration::from_secs(180) {
                bail!("llama-server не готов за 180 секунд; собственный процесс остановлен");
            }
            let health = http
                .get(server.endpoint.route("/health"))
                .bearer_auth(server.key.secret.expose())
                .timeout(Duration::from_secs(2))
                .send();
            tokio::select! {
              _=cancel.cancelled()=>bail!("Загрузка отменена"),
              r=health=>if r.is_ok_and(|r|r.status().is_success()){
                require_owned_listener(&mut server.child,port)?;
                let catalog=tokio::select!{_=cancel.cancelled()=>bail!("Загрузка отменена"),v=async {json_response(http.get(server.endpoint.route("/v1/models")).bearer_auth(server.key.secret.expose()).timeout(Duration::from_secs(3)).send().await?).await}=>v?};
                if !catalog["data"].as_array().is_some_and(|a|a.iter().any(|m|m["id"].as_str()==Some(&alias))){bail!("Каталог endpoint не подтверждает случайную идентичность собственного сервера");}
                require_owned_listener(&mut server.child,port)?;
                let props = tokio::select! {
                    _ = cancel.cancelled() => bail!("Загрузка отменена"),
                    result = async {
                        json_response(http.get(server.endpoint.route("/props"))
                            .bearer_auth(server.key.secret.expose()).timeout(Duration::from_secs(3)).send().await?).await
                    } => result,
                };
                if let Ok(value) = props
                    && let Some(n) = value["default_generation_settings"]["n_ctx"]
                        .as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0)
                {
                    server.profile.context = n;
                }
                break;
              }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(server)
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_rustingstrata_attempt(
        rustingstrata_bin: &Path,
        model: &Model,
        identity: &ModelIdentity,
        profile: Profile,
        requested_context: u32,
        device_mode: ComputeDevice,
        backend: ActiveBackend,
        cpu_only: bool,
        gguf_layout: Option<&GgufOffloadLayout>,
        cancel: &Cancel,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let key = InstanceKey::new()?;
        let alias = format!("kaic-studio-{}", uuid::Uuid::new_v4());
        let arch = gguf_layout.map(|l| l.architecture.as_str());
        let lora = crate::catalog::find_model_lora(&identity.path, arch);
        let has_mtp = gguf_layout.is_some_and(|l| l.has_mtp);
        let args = rustingstrata_serve_args(
            &identity.path,
            port,
            profile.context,
            profile.threads,
            DEFAULT_RUSTINGSTRATA_VRAM_MARGIN_MIB,
            &alias,
            identity.projector.as_deref(),
            lora.as_deref(),
            has_mtp,
            cpu_only,
        )?;
        let mut launch = Command::new(rustingstrata_bin);
        unsafe {
            use std::os::unix::process::CommandExt;
            launch.pre_exec(|| crate::platform::set_parent_death_signal());
        }
        launch
            .env_clear()
            .env(
                "LD_LIBRARY_PATH",
                format!("{BINDIR}:/opt/cuda/lib64:/opt/cuda/targets/x86_64-linux/lib"),
            )
            .env("STRATA_API_KEY", key.secret.expose());
        if let Some(home) = std::env::var_os("HOME") {
            launch.env("HOME", home);
        }
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            launch.env("XDG_CACHE_HOME", xdg);
        }
        if cpu_only {
            launch
                .env("CUDA_VISIBLE_DEVICES", "")
                .env("HIP_VISIBLE_DEVICES", "")
                .env("ROCR_VISIBLE_DEVICES", "")
                .env("GGML_VK_VISIBLE_DEVICES", "");
        }
        let mut child = launch
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("Не удалось запустить rustingstrata")?;
        let stderr_tail: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        if let Some(stderr) = child.stderr.take() {
            let tail = Arc::clone(&stderr_tail);
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    let t = line.trim().to_string();
                    if !t.is_empty()
                        && let Ok(mut buf) = tail.lock()
                    {
                        buf.push(t);
                        if buf.len() > 20 {
                            let excess = buf.len() - 20;
                            buf.drain(0..excess);
                        }
                    }
                }
            });
        }
        let mut server = Self {
            child,
            repo: model.repo.clone(),
            profile,
            endpoint: LocalEndpoint::parse(&format!("http://127.0.0.1:{port}"))?,
            backend,
            engine_kind: ActiveEngineKind::RustingStrata,
            device_mode,
            requested_context,
            identity: identity.clone(),
            key,
            port,
        };
        let http = client()?;
        let start = Instant::now();
        loop {
            if cancel.is_cancelled() {
                bail!("Загрузка rustingstrata отменена; собственный процесс выгружен");
            }
            if let Some(status) = server.child.try_wait()? {
                std::thread::sleep(Duration::from_millis(50));
                let detail = stderr_tail
                    .lock()
                    .ok()
                    .map(|buf| {
                        buf.iter()
                            .rev()
                            .take(4)
                            .cloned()
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if detail.is_empty() {
                    bail!("rustingstrata завершился ({status})");
                }
                bail!("rustingstrata завершился ({status}):\n{detail}");
            }
            if start.elapsed() > Duration::from_secs(180) {
                bail!("rustingstrata не готов за 180 секунд; собственный процесс остановлен");
            }
            let health = http
                .get(server.endpoint.route("/health"))
                .bearer_auth(server.key.secret.expose())
                .timeout(Duration::from_secs(2))
                .send();
            tokio::select! {
                _ = cancel.cancelled() => bail!("Загрузка отменена"),
                r = health => if r.is_ok_and(|r| r.status().is_success()) {
                    require_owned_listener(&mut server.child, port)?;
                    let catalog = tokio::select! {
                        _ = cancel.cancelled() => bail!("Загрузка отменена"),
                        v = async {
                            json_response(
                                http.get(server.endpoint.route("/v1/models"))
                                    .bearer_auth(server.key.secret.expose())
                                    .timeout(Duration::from_secs(3))
                                    .send()
                                    .await?,
                            )
                            .await
                        } => v?,
                    };
                    if !catalog["data"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|m| m["id"].as_str() == Some(&alias)))
                    {
                        bail!("Каталог rustingstrata не подтверждает случайную идентичность сервера");
                    }
                    require_owned_listener(&mut server.child, port)?;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(server)
    }

    pub fn matches(&mut self, model: &Model, context: u32) -> bool {
        self.matches_with_device(model, context, self.device_mode)
    }

    pub fn matches_with_device(
        &mut self,
        model: &Model,
        context: u32,
        device: ComputeDevice,
    ) -> bool {
        self.child.try_wait().is_ok_and(|s| s.is_none())
            && self.repo == model.repo
            && self.device_mode == device
            && (context == self.profile.context
                || (self.requested_context > 0 && context == self.requested_context))
            && ModelIdentity::of(model).is_ok_and(|mut id| {
                id.projector.clone_from(&self.identity.projector);
                id == self.identity
            })
    }
    pub(crate) fn has_projector(&self, projector: &Path) -> bool {
        self.identity.projector.as_deref() == Some(projector)
    }
    pub fn has_any_projector(&self) -> bool {
        self.identity.projector.is_some()
    }
    pub async fn chat(
        &mut self,
        messages: &[Message],
        max_tokens: u32,
        cancel: &Cancel,
        emit: impl FnMut(StreamEvent),
    ) -> Result<()> {
        require_owned_listener(&mut self.child, self.port)?;
        stream_chat_authorized(
            &self.endpoint,
            self.profile.context,
            messages,
            max_tokens,
            cancel,
            emit,
            Some(&self.key.secret),
            None,
        )
        .await
    }
    pub(crate) async fn chat_with_grammar(
        &mut self,
        messages: &[Message],
        max_tokens: u32,
        grammar: &str,
        cancel: &Cancel,
        emit: impl FnMut(StreamEvent),
    ) -> Result<()> {
        require_owned_listener(&mut self.child, self.port)?;
        stream_chat_authorized(
            &self.endpoint,
            self.profile.context,
            messages,
            max_tokens,
            cancel,
            emit,
            Some(&self.key.secret),
            Some(grammar),
        )
        .await
    }
    pub async fn agent_turn(
        &mut self,
        messages: &[serde_json::Value],
        tools: &[serde_json::Value],
        max_tokens: u32,
        cancel: &Cancel,
        emit: impl FnMut(StreamEvent),
    ) -> Result<AgentTurnOutput> {
        require_owned_listener(&mut self.child, self.port)?;
        let prepared = if self.identity.projector.is_some() {
            crate::agent::vision::prepare_openai_messages_with_vision(messages)
        } else {
            crate::agent::vision::strip_vision_image_markers(messages)
        };
        stream_agent_turn_authorized(
            &self.endpoint,
            self.profile.context,
            &prepared,
            tools,
            max_tokens,
            cancel,
            emit,
            Some(&self.key.secret),
            None,
        )
        .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Default)]
pub struct AgentTurnOutput {
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub hit_limit: bool,
    pub timings: Option<(u32, f32, f32)>,
}

/// Агентный шаг по тому же loopback HTTP/SSE-транспорту (поддерживает tools и tool_calls).
pub async fn stream_agent_turn(
    endpoint: &LocalEndpoint,
    context: u32,
    messages: &[serde_json::Value],
    tools: &[serde_json::Value],
    max_tokens: u32,
    cancel: &Cancel,
    emit: impl FnMut(StreamEvent),
) -> Result<AgentTurnOutput> {
    stream_agent_turn_authorized(
        endpoint, context, messages, tools, max_tokens, cancel, emit, None, None,
    )
    .await
}

/// Агентный шаг с опциональной GBNF-грамматикой для локальных моделей llama.cpp;
/// при HTTP 400/422 из-за неподдерживаемого параметра `grammar` повторяет запрос без него.
#[allow(clippy::too_many_arguments)]
pub async fn stream_agent_turn_with_grammar(
    endpoint: &LocalEndpoint,
    context: u32,
    messages: &[serde_json::Value],
    tools: &[serde_json::Value],
    max_tokens: u32,
    grammar: Option<&str>,
    cancel: &Cancel,
    emit: impl FnMut(StreamEvent),
) -> Result<AgentTurnOutput> {
    stream_agent_turn_authorized(
        endpoint, context, messages, tools, max_tokens, cancel, emit, None, grammar,
    )
    .await
}

#[derive(Debug)]
pub(crate) struct AgentContextOverflow {
    prompt: u64,
    context: u64,
    reserve: u64,
}

impl std::fmt::Display for AgentContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Переполнено окно контекста: запрос {} ток., окно {} ток., резерв ответа {} ток. История сохранена.",
            self.prompt, self.context, self.reserve
        )
    }
}
impl std::error::Error for AgentContextOverflow {}

#[allow(clippy::too_many_arguments)]
async fn stream_agent_turn_authorized(
    endpoint: &LocalEndpoint,
    context: u32,
    messages: &[serde_json::Value],
    tools: &[serde_json::Value],
    max_tokens: u32,
    cancel: &Cancel,
    mut emit: impl FnMut(StreamEvent),
    key: Option<&crate::kaic::Secret>,
    grammar: Option<&str>,
) -> Result<AgentTurnOutput> {
    use crate::agent::vision::{PHOTO_PATHS, PhotoFormat, encode_user_photos};

    let has_photos = messages.iter().any(|m| {
        m.get(PHOTO_PATHS).is_some()
            || m["content"]
                .as_array()
                .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url"))
    });
    let serialized = serde_json::to_string(&json!({"messages": messages, "tools": tools}))?;
    let conservative_estimate = serialized.len() / 2 + max_tokens as usize + 256;
    if conservative_estimate > context as usize * 4 {
        bail!(
            "Контекст агентной задачи превышает безопасный лимит ({conservative_estimate} при контексте {context}). История не обрезана."
        );
    }
    let http = client()?;
    let auth = |r: reqwest::RequestBuilder| {
        if let Some(key) = key {
            r.bearer_auth(key.expose())
        } else {
            r
        }
    };
    let operation = async {
        let mut body = json!({
            "messages": messages,
            "stream": true,
            "temperature": 0.2,
            "cache_prompt": true,
        });
        // Omission uses llama-server's configured prediction budget (default: -1).
        if max_tokens != 0 {
            body["max_tokens"] = json!(max_tokens);
        }
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["tool_choice"] = json!("auto");
        }
        if let Some(g) = grammar
            && !g.trim().is_empty()
        {
            body["grammar"] = json!(g);
        }
        let count_rendered = async |body: &serde_json::Value| -> Result<bool> {
            let response = auth(http.post(endpoint.route("/v1/chat/completions/input_tokens")))
                .json(body)
                .send()
                .await?;
            if matches!(
                response.status(),
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::NOT_IMPLEMENTED
            ) {
                return Ok(false);
            }
            if !response.status().is_success() && !has_photos {
                return Ok(false);
            }
            let value = json_response(response)
                .await
                .context("llama-server не смог подсчитать контекст")?;
            let count = value["input_tokens"]
                .as_u64()
                .context("Нет подсчёта токенов запроса")?;
            let reserve = u64::from(max_tokens) + 32;
            if count.saturating_add(reserve) > u64::from(context) {
                return Err(AgentContextOverflow {
                    prompt: count,
                    context: context.into(),
                    reserve,
                }
                .into());
            }
            Ok(true)
        };
        if has_photos {
            encode_user_photos(
                body["messages"].as_array_mut().context("Нет сообщений")?,
                PhotoFormat::OpenAi,
            )?;
        }
        let exact_count = (has_photos || key.is_some()) && count_rendered(&body).await?;
        // Older endpoints without rendered token counting use the existing estimate.
        if !has_photos && !exact_count {
            let tok_resp = auth(http.post(endpoint.route("/tokenize")))
                .json(&json!({"content": serialized, "add_special": true}))
                .send()
                .await?;
            if tok_resp.status().is_success() {
                let tokens = json_response(tok_resp).await?;
                if let Some(count) = tokens["tokens"].as_array().map(Vec::len)
                    && count + max_tokens as usize + 32 > context as usize
                {
                    return Err(AgentContextOverflow {
                        prompt: count as u64,
                        context: context.into(),
                        reserve: u64::from(max_tokens) + 32,
                    }
                    .into());
                }
            }
        }
        let post = async |body: &serde_json::Value| -> Result<_> {
            let response = auth(http.post(endpoint.route("/v1/chat/completions")))
                .json(body)
                .send()
                .await?;
            let status = response.status();
            if status.is_success() {
                return Ok((status, Some(response), String::new()));
            }
            let detail = response.text().await.unwrap_or_default();
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&detail)
                && value["error"]["type"] == "exceed_context_size_error"
            {
                let e = &value["error"];
                return Err(AgentContextOverflow {
                    prompt: e["n_prompt_tokens"].as_u64().unwrap_or_default(),
                    context: e["n_ctx"].as_u64().unwrap_or(context.into()),
                    reserve: u64::from(max_tokens) + 32,
                }
                .into());
            }
            Ok((status, None, detail))
        };
        let (mut status, mut response, mut detail) = post(&body).await?;
        if !status.is_success()
            && body.get("grammar").is_some()
            && matches!(status.as_u16(), 400 | 422)
        {
            body.as_object_mut().map(|m| m.remove("grammar"));
            (status, response, detail) = post(&body).await?;
        }
        // Автопереход на prompt-based tool calling (Klinker KTP-1, DeepSeek-Coder, Jamba, старые Mistral/Gemma/Llama),
        // если встроенный Jinja-шаблон GGUF не поддерживает нативное поле `tools` в llama-server.
        if !status.is_success()
            && body.get("tools").is_some()
            && matches!(status.as_u16(), 400 | 422 | 500)
        {
            let tool_names: Vec<&str> = tools
                .iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect();
            let hint = format!(
                "\n[KAIC TOOL PROTOCOL] Доступные инструменты: {}. \
                 Для вызова инструмента выведи строго блок <tool_call>{{\"name\":\"<имя>\",\"arguments\":{{...}}}}</tool_call> \
                 или KTP-1 <|tool_call|>{{\"call_id\":\"c1\",\"name\":\"<имя>\",\"arguments\":{{...}},\"requires_human_approval\":false}}<|/tool_call|>.",
                tool_names.join(", ")
            );
            let mut fallback_msgs = body["messages"]
                .as_array()
                .context("Нет сообщений")?
                .clone();
            if let Some(first) = fallback_msgs.first_mut()
                && first["role"].as_str() == Some("system")
                && let Some(prev) = first["content"].as_str()
            {
                first["content"] = json!(format!("{prev}{hint}"));
            } else {
                fallback_msgs.insert(0, json!({"role": "system", "content": hint}));
            }
            // Убираем role:"tool" / tool_calls, которые шаблон без tools может не понять, заменяя на обычные сообщения.
            for m in &mut fallback_msgs {
                if m["role"].as_str() == Some("tool") {
                    let id = m["tool_call_id"].as_str().unwrap_or("call");
                    let content = m["content"].as_str().unwrap_or("");
                    *m = json!({
                        "role": "user",
                        "content": format!("<|tool_result|>{{\"call_id\":\"{id}\",\"output\":{}}}<|/tool_result|>", serde_json::to_string(content).unwrap_or_else(|_| "\"\"".into()))
                    });
                } else if m["role"].as_str() == Some("assistant") && m.get("tool_calls").is_some() {
                    let prev_txt = m["content"].as_str().unwrap_or("").to_string();
                    let calls_json = serde_json::to_string(&m["tool_calls"]).unwrap_or_default();
                    *m = json!({
                        "role": "assistant",
                        "content": if prev_txt.is_empty() {
                            format!("<tool_call>{calls_json}</tool_call>")
                        } else {
                            format!("{prev_txt}\n<tool_call>{calls_json}</tool_call>")
                        }
                    });
                }
            }
            if let Some(obj) = body.as_object_mut() {
                obj.remove("tools");
                obj.remove("tool_choice");
                obj.insert("messages".into(), json!(fallback_msgs));
            }
            if has_photos || key.is_some() {
                count_rendered(&body).await?;
            }
            (status, response, detail) = post(&body).await?;
        }
        if !status.is_success() {
            let code = status.as_u16();
            let trimmed = detail.trim();
            if trimmed.to_ascii_lowercase().contains("tool")
                || trimmed.to_ascii_lowercase().contains("template")
                || code == 400
                || code == 422
            {
                bail!(
                    "Локальная модель или шаблон llama.cpp не поддерживает структурированный tool calling (HTTP {code}): {}",
                    trimmed.chars().take(240).collect::<String>()
                );
            }
            if trimmed.is_empty() {
                bail!("llama.cpp (agent): HTTP {code}");
            }
            bail!(
                "llama.cpp (agent): HTTP {code}: {}",
                trimmed.chars().take(400).collect::<String>()
            );
        }
        let mut bytes = response.context("Нет потока llama-server")?.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut done = false;
        let mut out = AgentTurnOutput::default();
        let mut partial_calls: std::collections::BTreeMap<usize, ToolCall> =
            std::collections::BTreeMap::new();
        while let Some(chunk) = bytes.next().await {
            for event in decoder.push(&chunk?)? {
                match &event {
                    StreamEvent::Text(s) => out.text.push_str(s),
                    StreamEvent::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => {
                        let entry = partial_calls.entry(*index).or_insert_with(|| ToolCall {
                            id: format!("call_{index}"),
                            name: String::new(),
                            arguments: String::new(),
                        });
                        if let Some(id) = id
                            && !id.is_empty()
                        {
                            entry.id = id.clone();
                        }
                        if let Some(name) = name {
                            entry.name.push_str(name);
                        }
                        if let Some(arg) = arguments_delta {
                            entry.arguments.push_str(arg);
                        }
                    }
                    StreamEvent::Timings {
                        tokens,
                        tps,
                        seconds,
                    } => {
                        out.timings = Some((*tokens, *tps, *seconds));
                    }
                    StreamEvent::Limit => out.hit_limit = true,
                    StreamEvent::Done => done = true,
                    StreamEvent::InferenceStats(_)
                    | StreamEvent::Reasoning(_)
                    | StreamEvent::ToolCallsDone => {}
                }
                emit(event);
            }
            if done {
                break;
            }
        }
        decoder.finish()?;
        out.tool_calls = partial_calls
            .into_values()
            .filter(|tc| !tc.name.trim().is_empty())
            .collect();
        if out.text.trim().is_empty() && out.tool_calls.is_empty() {
            bail!("Сервер завершил агентный шаг без текста и без вызовов инструментов");
        }
        Ok(out)
    };
    tokio::select! {
        _ = cancel.cancelled() => bail!("Агентная операция остановлена пользователем; соединение закрыто, сервер остаётся загруженным"),
        r = operation => r,
    }
}
/// Общий HTTP/SSE transport; контрактные тесты используют loopback fixture.
pub async fn stream_chat(
    endpoint: &LocalEndpoint,
    context: u32,
    messages: &[Message],
    max_tokens: u32,
    cancel: &Cancel,
    emit: impl FnMut(StreamEvent),
) -> Result<()> {
    stream_chat_authorized(
        endpoint, context, messages, max_tokens, cancel, emit, None, None,
    )
    .await
}
#[allow(clippy::too_many_arguments)]
async fn stream_chat_authorized(
    endpoint: &LocalEndpoint,
    context: u32,
    messages: &[Message],
    max_tokens: u32,
    cancel: &Cancel,
    mut emit: impl FnMut(StreamEvent),
    key: Option<&crate::kaic::Secret>,
    grammar: Option<&str>,
) -> Result<()> {
    check_budget(messages, context, max_tokens)?;
    let http = client()?;
    let auth = |r: reqwest::RequestBuilder| {
        if let Some(key) = key {
            r.bearer_auth(key.expose())
        } else {
            r
        }
    };
    let wire = messages
        .iter()
        .map(|m| json!({"role":m.role,"content":m.content}))
        .collect::<Vec<_>>();
    let has_images = messages.iter().any(|m| {
        m.media
            .iter()
            .any(|gm| gm.kind == "image" && gm.path.is_file())
    });
    let wire_multimodal = if has_images {
        Some(
            messages
                .iter()
                .map(|m| {
                    let imgs: Vec<String> = m
                        .media
                        .iter()
                        .filter(|gm| gm.kind == "image" && gm.path.is_file())
                        .filter_map(|gm| crate::attachments::image_data_url(&gm.path).ok())
                        .collect();
                    if imgs.is_empty() {
                        json!({"role": m.role, "content": m.content})
                    } else {
                        let mut parts = vec![json!({"type": "text", "text": m.content})];
                        for url in imgs {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {"url": url}
                            }));
                        }
                        json!({"role": m.role, "content": parts})
                    }
                })
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let operation = async {
        // The server applies the model's real chat template; count actual tokens too.
        let template = json_response(
            auth(http.post(endpoint.route("/apply-template")))
                .json(&json!({"messages":wire,"add_generation_prompt":true}))
                .send()
                .await?,
        )
        .await?;
        let prompt = template["prompt"]
            .as_str()
            .context("llama-server не вернул шаблон диалога")?;
        let tokens = json_response(
            auth(http.post(endpoint.route("/tokenize")))
                .json(&json!({"content":prompt,"add_special":true}))
                .send()
                .await?,
        )
        .await?;
        let count = tokens["tokens"]
            .as_array()
            .context("Нет результата токенизации")?
            .len();
        if count + max_tokens as usize + 32 > context as usize {
            bail!(
                "Точный подсчёт: {count} входных токенов плюс ответ не помещаются. История не обрезана."
            );
        }
        let completion = |messages: &[serde_json::Value]| {
            let temperature = if grammar.is_some() { 0.0 } else { 0.6 };
            let mut body = json!({"messages":messages,"stream":true,"max_tokens":max_tokens,"temperature":temperature,"cache_prompt":true});
            if let Some(grammar) = grammar {
                body["grammar"] = json!(grammar);
            }
            auth(http.post(endpoint.route("/v1/chat/completions"))).json(&body)
        };
        let r = if let Some(mm) = &wire_multimodal {
            let mm_resp = completion(mm).send().await?;
            if mm_resp.status().is_success() {
                mm_resp
            } else {
                completion(&wire).send().await?
            }
        } else {
            completion(&wire).send().await?
        };
        if !r.status().is_success() {
            bail!("llama.cpp: HTTP {}", r.status().as_u16());
        }
        let mut bytes = r.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut done = false;
        let mut has_text = false;
        while let Some(chunk) = bytes.next().await {
            for event in decoder.push(&chunk?)? {
                if let StreamEvent::Text(s) = &event {
                    has_text |= !s.trim().is_empty();
                }
                if event == StreamEvent::Done {
                    done = true;
                }
                emit(event);
            }
            if done {
                break;
            }
        }
        decoder.finish()?;
        if !has_text {
            bail!("Сервер завершил поток без непустого текстового ответа");
        }
        Ok(())
    };
    tokio::select! {_=cancel.cancelled()=>bail!("Ответ остановлен пользователем; соединение закрыто, сервер остаётся загруженным"),r=operation=>r}
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    fn model(path: PathBuf) -> Model {
        Model {
            repo: "same-repo".into(),
            filename: path.file_name().unwrap().to_string_lossy().into(),
            path,
            size: 4,
            sha256: "sha".into(),
            status: "verified".into(),
            generation_tps: None,
            meets_10_tps: None,
            chat_exit: None,
        }
    }
    fn server(first: &Model) -> ManagedServer {
        ManagedServer {
            child: Command::new("sleep").arg("30").spawn().unwrap(),
            repo: first.repo.clone(),
            profile: Profile::default(),
            endpoint: LocalEndpoint::parse("http://127.0.0.1:12345").unwrap(),
            backend: ActiveBackend::Gpu {
                free_vram_mib: None,
            },
            engine_kind: ActiveEngineKind::LlamaCpp,
            device_mode: ComputeDevice::Auto,
            requested_context: 0,
            identity: ModelIdentity::of(first).unwrap(),
            key: InstanceKey::new().unwrap(),
            port: 12345,
        }
    }
    #[test]
    fn model_reuse_requires_same_gguf_file() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a.gguf");
        let b = d.path().join("b.gguf");
        std::fs::write(&a, b"GGUF").unwrap();
        std::fs::write(&b, b"GGUF").unwrap();
        let first = model(a);
        let second = model(b);
        let mut s = server(&first);
        assert!(s.matches(&first, 4096));
        assert!(!s.matches(&second, 4096));
        let mut changed = first.clone();
        changed.sha256 = "new-sha".into();
        assert!(!s.matches(&changed, 4096));
        assert!(!s.matches(&first, 8192));
    }
    #[test]
    fn drop_reaps_only_owned_child_and_removes_own_private_key() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("m.gguf");
        std::fs::write(&p, b"GGUF").unwrap();
        let s = server(&model(p));
        let pid = s.child.id();
        let keypath = s.key.path.clone();
        assert_eq!(keypath.metadata().unwrap().mode() & 0o777, 0o600);
        drop(s);
        assert!(!crate::platform::process_alive(pid));
        assert!(!keypath.exists());
    }
    #[test]
    fn fake_http_listener_is_rejected_even_if_child_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(listener_owned_by(std::process::id(), port).unwrap());
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let r = require_owned_listener(&mut child, port);
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            r.is_err(),
            "Чужой /health200 не подтверждает владение endpoint"
        );
    }
}

#[cfg(test)]
mod gpu_sharing_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    #[test]
    fn competing_compute_processes_do_not_block_model_testing() {
        let d = tempfile::tempdir().unwrap();
        let probe = d.path().join("nvidia-smi");
        std::fs::write(
            &probe,
            "#!/bin/sh\nprintf '123, python3\\n456, llama-server\\n'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(gpu_available_with(probe.as_os_str()).is_ok());
    }
    #[test]
    fn actual_driver_failure_remains_an_error() {
        let d = tempfile::tempdir().unwrap();
        let probe = d.path().join("nvidia-smi");
        std::fs::write(&probe, "#!/bin/sh\nexit 9\n").unwrap();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(gpu_available_with(probe.as_os_str()).is_err());
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn test_model(dir: &Path) -> Model {
        let gguf = dir.join("tiny-test.gguf");
        std::fs::write(&gguf, b"GGUFtest").unwrap();
        Model {
            repo: "test-owner/tiny-test-GGUF".into(),
            filename: "tiny-test.gguf".into(),
            path: gguf,
            size: 8,
            sha256: "abc".into(),
            status: "verified".into(),
            generation_tps: None,
            meets_10_tps: None,
            chat_exit: None,
        }
    }

    fn resolve_python3() -> PathBuf {
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            let p = dir.join("python3");
            if p.is_file() {
                return p;
            }
        }
        PathBuf::from("/usr/bin/python3")
    }

    fn write_mock_llama_server(
        dir: &Path,
        log_path: &Path,
        fail_when_cuda_visible: bool,
    ) -> PathBuf {
        let py_script = dir.join("mock_llama.py");
        let fail_flag = if fail_when_cuda_visible {
            "True"
        } else {
            "False"
        };
        let py_code = format!(
            r#"import http.server, json, os, sys

LOG_PATH = {log_path:?}
FAIL_ON_CUDA = {fail_flag}

args = sys.argv[1:]
if "--help" in args:
    print("--fit --device --no-context-shift --no-webui --reasoning --offline --api-key-file --alias")
    sys.exit(0)

cuda_vis = os.environ.get("CUDA_VISIBLE_DEVICES", None)
with open(LOG_PATH, "a", encoding="utf-8") as f:
    f.write(json.dumps({{"cuda": cuda_vis, "args": args}}) + "\n")

if FAIL_ON_CUDA and (cuda_vis is None or cuda_vis != ""):
    sys.stderr.write("ggml_cuda_compute_forward: CUDA error: out of memory\n")
    sys.exit(1)

port = 0
alias = ""
key_file = ""
i = 0
while i < len(args):
    if args[i] == "--port":
        port = int(args[i + 1]); i += 2
    elif args[i] == "--alias":
        alias = args[i + 1]; i += 2
    elif args[i] == "--api-key-file":
        key_file = args[i + 1]; i += 2
    else:
        i += 1

with open(key_file, "r", encoding="utf-8") as kf:
    secret = kf.read().strip()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.headers.get("Authorization") != f"Bearer {{secret}}":
            self.send_response(401)
            self.end_headers()
            return
        if self.path == "/health":
            payload = b'{{"status":"ok"}}'
        elif self.path == "/v1/models":
            payload = json.dumps({{"data": [{{"id": alias}}]}}).encode("utf-8")
        else:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format, *a):
        pass

http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
"#,
            log_path = log_path.to_string_lossy().into_owned(),
            fail_flag = fail_flag,
        );
        std::fs::write(&py_script, py_code).unwrap();

        let wrapper = dir.join("llama-server");
        let py = resolve_python3();
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nexec \"{}\" \"{}\" \"$@\"\n",
                py.display(),
                py_script.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
        wrapper
    }

    fn write_mock_nvidia_smi(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("nvidia-smi");
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        p
    }

    #[test]
    fn server_args_cpu_sets_fit_off_device_none_and_ngl_zero() {
        let p = Profile {
            context: 8192,
            cache: "q8_0".into(),
            flags: vec!["-ncmoe".into(), "4".into()],
            threads: 8,
            generation_tps: None,
        };
        let args = server_args_cpu(Path::new("/tmp/a.gguf"), 12345, &p, true).unwrap();
        assert!(args.windows(2).any(|w| w == ["--fit", "off"]));
        assert!(args.windows(2).any(|w| w == ["--device", "none"]));
        assert!(args.windows(2).any(|w| w == ["-ngl", "0"]));
        assert!(args.windows(2).any(|w| w == ["-fa", "on"]));
        assert!(args.windows(2).any(|w| w == ["-b", "2048"]));
        assert!(args.windows(2).any(|w| w == ["-ub", "512"]));
        assert!(
            args.windows(2).any(|w| w == ["-ctk", "q8_0"])
                || args.windows(2).any(|w| w == ["-ctk", "f16"])
        );
        assert!(!args.windows(2).any(|w| w == ["--fit", "on"]));
        assert!(!args.iter().any(|x| x == "-fitt"));

        let bad = Profile {
            flags: vec!["--bad-flag".into(), "1".into()],
            ..Profile::default()
        };
        assert!(server_args_cpu(Path::new("/tmp/a.gguf"), 12345, &bad, true).is_err());
    }

    #[test]
    fn proactive_low_vram_launches_directly_on_cpu_with_cuda_hidden() {
        let d = tempfile::tempdir().unwrap();
        let model = test_model(d.path());
        let log_path = d.path().join("launches.jsonl");
        let llama_bin = write_mock_llama_server(d.path(), &log_path, true);
        let nv_bin = write_mock_nvidia_smi(d.path(), "#!/bin/sh\nprintf '170, 8188\\n'\nexit 0\n");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancel = Cancel::default();
        let mut statuses = Vec::new();
        let mut srv = rt
            .block_on(ManagedServer::start_with_bins(
                &model,
                8192,
                ComputeDevice::Auto,
                &cancel,
                &llama_bin,
                nv_bin.as_os_str(),
                None,
                |s| statuses.push(s),
            ))
            .expect("должен сразу запуститься на CPU при нехватке VRAM");

        assert!(srv.backend.is_cpu());
        assert!(matches!(srv.backend, ActiveBackend::CpuFallback { .. }));
        assert!(srv.matches_with_device(&model, 8192, ComputeDevice::Auto));
        assert!(!srv.matches_with_device(&model, 8192, ComputeDevice::Cpu));
        assert!(statuses.iter().any(|s| s.contains("CPU")));
        drop(srv);

        let log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1, "должен быть ровно 1 запуск сразу на CPU");
        assert_eq!(lines[0]["cuda"], "");
        let args: Vec<String> = lines[0]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        assert!(args.windows(2).any(|w| w == ["--fit", "off"]));
        assert!(args.windows(2).any(|w| w == ["--device", "none"]));
        assert!(args.windows(2).any(|w| w == ["-ngl", "0"]));
    }

    #[test]
    fn reactive_gpu_oom_crash_retries_and_succeeds_on_cpu() {
        let d = tempfile::tempdir().unwrap();
        let model = test_model(d.path());
        let log_path = d.path().join("launches.jsonl");
        let llama_bin = write_mock_llama_server(d.path(), &log_path, true);
        let nv_bin = write_mock_nvidia_smi(d.path(), "#!/bin/sh\nprintf '4096, 8188\\n'\nexit 0\n");

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancel = Cancel::default();
        let mut statuses = Vec::new();
        let srv = rt
            .block_on(ManagedServer::start_with_bins(
                &model,
                8192,
                ComputeDevice::Auto,
                &cancel,
                &llama_bin,
                nv_bin.as_os_str(),
                None,
                |s| statuses.push(s),
            ))
            .expect("Auto должен автоматически перейти на CPU после GPU OOM");

        assert!(matches!(srv.backend, ActiveBackend::CpuFallback { .. }));
        assert!(statuses.iter().any(|s| s.contains("перезапуск")));
        drop(srv);

        let log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<serde_json::Value> = log
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "попытка 1 на GPU, попытка 2 на CPU");
        assert!(lines[0]["cuda"].is_null());
        assert_eq!(lines[1]["cuda"], "");

        // Явный ComputeDevice::GpuOnly НЕ должен молча уходить на CPU
        let err = rt
            .block_on(ManagedServer::start_with_bins(
                &model,
                8192,
                ComputeDevice::GpuOnly,
                &cancel,
                &llama_bin,
                nv_bin.as_os_str(),
                None,
                |_| {},
            ))
            .err()
            .expect("GpuOnly обязан вернуть ошибку при GPU OOM");
        assert!(format!("{err:#}").contains("out of memory"));
    }

    #[test]
    fn auto_moe_offload_plans_qwen4_ple_and_hybrid_layers_for_8gb_gpu() {
        let layout = GgufOffloadLayout {
            architecture: "qwen4exp".into(),
            has_ple_table: true,
            has_mtp: false,
            token_embd_mib: 273,
            has_separate_output: true,
            non_moe_mib: 2290,
            moe_layers: 40,
            per_moe_layer_mib: 465,
            moe_layer_mibs: vec![432; 40],
        };
        let legacy_caps = ServerCapabilities {
            supports_device_flag: true,
            supports_threads_batch: true,
            supports_poll: true,
            supports_spec_type: true,
            supports_ncmoe: true,
            supports_ot: true,
            supports_slot_prompt_similarity: true,
            supports_lazy_mode: true,
            supports_no_op_offload: true,
            ..ServerCapabilities::default()
        };
        let mut p = Profile::default();
        // Legacy fallback без --moe-cache-fit: token_embd=CPU (273 MiB) + per_layer_token_embd=CPU + exact tail packing.
        apply_auto_moe_offload(&mut p, &layout, 7800, legacy_caps);
        assert!(
            p.flags
                .windows(2)
                .any(|w| w == ["-ot", r"per_layer_token_embd\.weight=CPU"])
        );
        assert!(
            p.flags
                .windows(2)
                .any(|w| w == ["-ot", r"token_embd\.weight=CPU"])
        );
        assert!(p.flags.windows(2).any(|w| w == ["--lazy-mode", "auto"]));
        assert!(p.flags.iter().any(|x| x == "--no-op-offload"));
        assert!(p.flags.windows(2).any(|w| w == ["-ncmoe", "30"]));
        let args = server_args(Path::new("/tmp/qwen4.gguf"), 12345, &p).unwrap();
        assert!(args.windows(2).any(|w| w == ["-b", "2048"]));
        assert!(args.windows(2).any(|w| w == ["-ub", "512"]));
        assert!(args.windows(2).any(|w| w == ["-fitt", "384"]));
        assert!(args.windows(2).any(|w| w == ["-ncmoe", "30"]));

        // Современная сборка с --moe-cache-fit: БЕЗ -ot/-ncmoe, с cpu-share 0.95, ub=2048, -fitt=256, -t=6 и -tb=6.
        let modern_caps = ServerCapabilities {
            supports_moe_cache_fit: true,
            supports_moe_cache_cpu_share: true,
            supports_draft_mtp: true,
            supports_draft_n_max: true,
            ..legacy_caps
        };
        let mut mp = Profile::default();
        apply_auto_moe_offload(&mut mp, &layout, 7400, modern_caps);
        assert!(mp.flags.iter().any(|x| x == "--moe-cache-fit"));
        assert!(
            mp.flags
                .windows(2)
                .any(|w| w == ["--moe-cache-cpu-share", "0.95"])
        );
        assert!(mp.flags.windows(2).any(|w| w == ["-tb", "6"]));
        assert!(mp.flags.windows(2).any(|w| w == ["--lazy-mode", "auto"]));
        assert!(!mp.flags.iter().any(|x| x == "-ot"));
        assert!(!mp.flags.iter().any(|x| x == "-ncmoe"));
        assert_eq!(mp.threads, 6);
        let margs = server_args(Path::new("/tmp/qwen4.gguf"), 12345, &mp).unwrap();
        assert_eq!(margs.iter().filter(|x| x.as_str() == "-ub").count(), 1);
        assert_eq!(margs.iter().filter(|x| x.as_str() == "-b").count(), 1);
        assert_eq!(margs.iter().filter(|x| x.as_str() == "-fitt").count(), 1);
        assert!(margs.windows(2).any(|w| w == ["-ub", "2048"]));
        assert!(margs.windows(2).any(|w| w == ["-fitt", "256"]));
    }

    #[test]
    fn tied_embeddings_never_offload_and_mtp_enables_draft_mtp() {
        let gemma_tied = GgufOffloadLayout {
            architecture: "gemma4".into(),
            has_ple_table: false,
            has_mtp: false,
            token_embd_mib: 748,
            has_separate_output: false,
            non_moe_mib: 2459,
            moe_layers: 30,
            per_moe_layer_mib: 500,
            moe_layer_mibs: vec![500; 30],
        };
        let legacy_caps = ServerCapabilities {
            supports_ncmoe: true,
            supports_ot: true,
            ..ServerCapabilities::default()
        };
        let mut gp = Profile::default();
        apply_auto_moe_offload(&mut gp, &gemma_tied, 7400, legacy_caps);
        assert!(
            !gp.flags.iter().any(|x| x.contains("token_embd")),
            "tied token_embd (output=0) не должен выгружаться на CPU"
        );

        let qwen_mtp = GgufOffloadLayout {
            architecture: "qwen4exp".into(),
            has_ple_table: true,
            has_mtp: true,
            token_embd_mib: 515,
            has_separate_output: true,
            non_moe_mib: 2423,
            moe_layers: 41,
            per_moe_layer_mib: 496,
            moe_layer_mibs: vec![496; 41],
        };
        let modern_caps = ServerCapabilities {
            supports_moe_cache_fit: true,
            supports_moe_cache_cpu_share: true,
            supports_lazy_mode: true,
            supports_draft_mtp: true,
            supports_draft_n_max: true,
            ..legacy_caps
        };
        let mut qp = Profile::default();
        apply_auto_moe_offload(&mut qp, &qwen_mtp, 7400, modern_caps);
        assert!(
            qp.flags
                .windows(2)
                .any(|w| w == ["--spec-type", "draft-mtp"])
        );
        assert!(
            qp.flags
                .windows(2)
                .any(|w| w == ["--spec-draft-n-max", "2"])
        );
    }

    #[test]
    fn validate_profile_flags_handles_unary_kv_and_rejects_unsafe() {
        let ok = vec![
            "--moe-cache-fit".into(),
            "--moe-cache-cpu-share".into(),
            "0.70".into(),
            "--lazy-mode".into(),
            "auto".into(),
            "--no-op-offload".into(),
            "--spec-type".into(),
            "draft-mtp".into(),
            "--spec-draft-n-max".into(),
            "2".into(),
            "-lm".into(),
            "dio".into(),
        ];
        assert!(validate_profile_flags(&ok).is_ok());

        for bad in [
            vec!["--host".into(), "0.0.0.0".into()],
            vec!["--load-mode".into(), "invalid".into()],
            vec!["--moe-cache-cpu-share".into(), "1.5".into()],
            vec!["-ncmoe".into()],
        ] {
            assert!(validate_profile_flags(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn short_kv_cache_requires_an_explicit_server_capability() {
        assert!(!ServerCapabilities::from_help("--cache-disk DIR").supports_cache_disk_min_tokens);
        assert!(
            ServerCapabilities::from_help("--cache-disk-min-tokens N")
                .supports_cache_disk_min_tokens
        );
    }

    #[test]
    fn validate_profile_flags_accepts_muse_dflash_and_ngram_profiles() {
        let dflash = vec![
            "--spec-type".into(),
            "draft-dflash2".into(),
            "--spec-draft-n-max".into(),
            "15".into(),
            "--spec-draft-ngl".into(),
            "0".into(),
            "--spec-draft-p-min".into(),
            "0.1".into(),
            "--jinja".into(),
            "--reasoning".into(),
            "off".into(),
        ];
        assert!(validate_profile_flags(&dflash).is_ok());
        let ngram = vec![
            "--fit".into(),
            "off".into(),
            "-ngl".into(),
            "99".into(),
            "-ot".into(),
            r"token_embd\.weight=CPU".into(),
            "--backend-sampling".into(),
            "--spec-type".into(),
            "ngram-map-k,ngram-mod".into(),
            "--spec-ngram-mod-n-match".into(),
            "4".into(),
            "--spec-ngram-mod-n-min".into(),
            "4".into(),
            "--spec-ngram-mod-n-max".into(),
            "16".into(),
            "-b".into(),
            "256".into(),
            "-ub".into(),
            "256".into(),
        ];
        assert!(validate_profile_flags(&ngram).is_ok());
        assert!(
            validate_profile_flags(&["--spec-type".into(), "draft-dflash2;rm".into()]).is_err()
        );
        assert!(validate_profile_flags(&["--fit".into(), "maybe".into()]).is_err());
    }

    #[test]
    fn user_moe_cache_profile_never_receives_conflicting_ot_or_ncmoe() {
        let qwen4 = GgufOffloadLayout {
            architecture: "qwen4exp".into(),
            has_ple_table: true,
            has_mtp: false,
            token_embd_mib: 273,
            has_separate_output: true,
            non_moe_mib: 2290,
            moe_layers: 40,
            per_moe_layer_mib: 465,
            moe_layer_mibs: vec![432; 40],
        };
        let modern_caps = ServerCapabilities {
            supports_ncmoe: true,
            supports_ot: true,
            supports_moe_cache_fit: true,
            supports_moe_cache_cpu_share: true,
            supports_lazy_mode: true,
            supports_no_op_offload: true,
            ..ServerCapabilities::default()
        };
        let mut prof = Profile {
            context: 16384,
            cache: "q8_0".into(),
            threads: 6,
            flags: vec![
                "--lazy-mode".into(),
                "auto".into(),
                "--moe-cache-fit".into(),
                "--moe-cache-cpu-share".into(),
                "0.70".into(),
                "-b".into(),
                "2048".into(),
                "-ub".into(),
                "2048".into(),
                "-fitt".into(),
                "256".into(),
            ],
            generation_tps: Some(53.06),
        };
        apply_auto_moe_offload(&mut prof, &qwen4, 7300, modern_caps);
        assert!(
            !prof
                .flags
                .iter()
                .any(|f| f == "-ot" || f == "--override-tensor"),
            "нельзя добавлять -ot поверх --moe-cache-fit: {:?}",
            prof.flags
        );
        assert!(
            !prof
                .flags
                .iter()
                .any(|f| f == "-ncmoe" || f == "--n-cpu-moe"),
            "нельзя добавлять -ncmoe поверх --moe-cache-fit: {:?}",
            prof.flags
        );
        assert!(prof.flags.iter().any(|f| f == "--moe-cache-fit"));
        assert!(
            prof.flags
                .windows(2)
                .any(|w| w == ["--moe-cache-cpu-share", "0.70"])
        );
        assert_eq!(
            prof.flags
                .iter()
                .filter(|f| f.as_str() == "--lazy-mode")
                .count(),
            1
        );
        assert!(server_args(Path::new("/tmp/qwen4.gguf"), 12345, &prof).is_ok());

        let mut cpu_args = server_args_cpu(
            Path::new("/tmp/qwen4.gguf"),
            12345,
            &Profile::default(),
            true,
        )
        .unwrap();
        apply_cpu_layout_args(&mut cpu_args, Some(&qwen4), modern_caps);
        assert!(
            cpu_args.windows(2).any(|w| w == ["--lazy-mode", "auto"]),
            "CPU fallback для PLE-модели обязан включать --lazy-mode auto"
        );
    }

    #[test]
    fn rustingstrata_args_include_cuda_vram_margin_lora_mmproj_and_mtp_only_when_supported() {
        let model = Path::new("/tmp/Qwen4-35B-A3B-Q4_K_M.gguf");
        let lora = Path::new("/tmp/qwen4-35b-a3b-multilingual-fix.gguf");
        let mmproj = Path::new("/tmp/mmproj.gguf");
        let gpu_args = rustingstrata_serve_args(
            model,
            18080,
            16384,
            6,
            192,
            "kaic-alias",
            Some(mmproj),
            Some(lora),
            false,
            false,
        )
        .unwrap();
        assert!(gpu_args.contains(&"--gpu".into()));
        assert!(gpu_args.windows(2).any(|w| w == ["--backend", "cuda"]));
        assert!(gpu_args.windows(2).any(|w| w == ["--vram-margin", "192"]));
        assert!(
            gpu_args
                .windows(2)
                .any(|w| w == ["--lora", "/tmp/qwen4-35b-a3b-multilingual-fix.gguf:1.0"])
        );
        assert!(
            gpu_args
                .windows(2)
                .any(|w| w == ["--mmproj", "/tmp/mmproj.gguf"])
        );
        assert!(!gpu_args.contains(&"--mtp".into()));

        let mtp_args = rustingstrata_serve_args(
            model,
            18080,
            16384,
            6,
            192,
            "kaic-alias",
            None,
            None,
            true,
            false,
        )
        .unwrap();
        assert!(mtp_args.windows(2).any(|w| w == ["--mtp", "2"]));
        assert!(mtp_args.windows(2).any(|w| w == ["--mmproj", "none"]));

        let cpu_args = rustingstrata_serve_args(
            model,
            18080,
            8192,
            6,
            192,
            "kaic-alias",
            None,
            None,
            true,
            true,
        )
        .unwrap();
        assert!(cpu_args.contains(&"--fast-cpu".into()));
        assert!(!cpu_args.contains(&"--gpu".into()));
        assert!(!cpu_args.contains(&"--mtp".into()));
    }

    #[test]
    fn local_engine_auto_prefers_rustingstrata_for_qwen4_and_llama_for_granite() {
        assert!(rustingstrata_supports_arch("qwen4exp"));
        assert!(rustingstrata_supports_arch("muse-glimmer"));
        assert!(rustingstrata_supports_arch("gemma4"));
        assert!(!rustingstrata_supports_arch("granite"));
        assert_eq!(
            LocalEnginePreference::parse_str("strata"),
            Some(LocalEnginePreference::RustingStrata)
        );
        assert_eq!(
            LocalEnginePreference::parse_str("llama-cpp"),
            Some(LocalEnginePreference::LlamaCpp)
        );
        let tmp = tempfile::tempdir().unwrap();
        let mpath = tmp.path().join("Qwen4-35B-A3B-Q4_K_M.gguf");
        let lpath = tmp.path().join("qwen4-35b-a3b-multilingual-fix.gguf");
        std::fs::write(&mpath, b"GGUF").unwrap();
        std::fs::write(&lpath, b"GGUF").unwrap();
        assert_eq!(
            crate::catalog::find_model_lora(&mpath, Some("qwen4exp")),
            Some(lpath.canonicalize().unwrap())
        );
    }

    #[tokio::test]
    async fn managed_server_spawns_mock_rustingstrata_with_bearer_and_validates_identity() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let model_path = tmp.path().join("Qwen4-test.gguf");
        std::fs::write(&model_path, b"GGUF").unwrap();
        let mock_bin = tmp.path().join("mock-rustingstrata");
        let script = r#"#!/usr/bin/env python3
import http.server, json, os, sys
args = sys.argv[1:]
addr = args[args.index("--addr") + 1]
alias = args[args.index("--alias") + 1]
key = os.environ.get("STRATA_API_KEY", "")
host, port_s = addr.rsplit(":", 1)
class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def _auth_ok(self):
        return key and self.headers.get("Authorization") == f"Bearer {key}"
    def do_GET(self):
        if not self._auth_ok():
            self.send_response(401); self.end_headers(); return
        if self.path == "/health":
            body = b'{"status":"ok"}'
        elif self.path == "/v1/models":
            body = json.dumps({"data": [{"id": alias}]}).encode()
        else:
            self.send_response(404); self.end_headers(); return
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def do_POST(self):
        if not self._auth_ok():
            self.send_response(401); self.end_headers(); return
        if self.path == "/v1/chat/completions/input_tokens":
            self.send_response(404); self.end_headers(); return
        self.send_response(404); self.end_headers()
http.server.ThreadingHTTPServer((host, int(port_s)), H).serve_forever()
"#;
        std::fs::write(&mock_bin, script).unwrap();
        let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_bin, perms).unwrap();

        let model = Model {
            repo: "local/qwen4-mock".into(),
            filename: "Qwen4-test.gguf".into(),
            path: model_path.clone(),
            size: 4,
            sha256: String::new(),
            status: "verified-local".into(),
            generation_tps: None,
            meets_10_tps: None,
            chat_exit: None,
        };
        let identity = ModelIdentity::of(&model).unwrap();
        let srv = ManagedServer::spawn_rustingstrata_attempt(
            &mock_bin,
            &model,
            &identity,
            Profile::default(),
            4096,
            ComputeDevice::GpuOnly,
            ActiveBackend::Gpu {
                free_vram_mib: Some(7000),
            },
            false,
            None,
            &Cancel::default(),
        )
        .await
        .expect("mock rustingstrata should start and pass /health + /v1/models");
        assert_eq!(srv.engine_kind, ActiveEngineKind::RustingStrata);
        drop(srv);

        let crash_bin = tmp.path().join("crash-rustingstrata");
        std::fs::write(&crash_bin, "#!/bin/sh\necho boom >&2\nexit 1\n").unwrap();
        let mut cp = std::fs::metadata(&crash_bin).unwrap().permissions();
        cp.set_mode(0o755);
        std::fs::set_permissions(&crash_bin, cp).unwrap();
        let err = ManagedServer::spawn_rustingstrata_attempt(
            &crash_bin,
            &model,
            &identity,
            Profile::default(),
            4096,
            ComputeDevice::GpuOnly,
            ActiveBackend::Gpu {
                free_vram_mib: Some(7000),
            },
            false,
            None,
            &Cancel::default(),
        )
        .await
        .err()
        .expect("crashing rustingstrata must error cleanly");
        assert!(err.to_string().contains("boom"));
    }
}
