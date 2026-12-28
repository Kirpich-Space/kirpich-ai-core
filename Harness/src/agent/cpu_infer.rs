//! Аппаратное профилирование CPU, авто-тюнинг параметров `llama.cpp` на CPU и расчёт roofline-предела пропускной способности памяти.
//! Никогда не инициализирует GPU/VRAM и не мешает обучению Klinker.

use serde::{Deserialize, Serialize};

/// Топология и векторные расширения CPU текущего хоста.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CpuTopology {
    pub physical_cores: u32,
    pub logical_threads: u32,
    pub has_avx2: bool,
    pub has_avx512: bool,
    pub has_fma: bool,
    pub has_neon: bool,
    pub l3_cache_kib: Option<u64>,
    pub ram_total_mib: u64,
    pub ram_avail_mib: u64,
}

impl Default for CpuTopology {
    fn default() -> Self {
        let logical = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(4);
        Self {
            physical_cores: (logical / 2).max(1),
            logical_threads: logical,
            has_avx2: cfg!(target_arch = "x86_64"),
            has_avx512: false,
            has_fma: cfg!(target_arch = "x86_64"),
            has_neon: cfg!(target_arch = "aarch64"),
            l3_cache_kib: None,
            ram_total_mib: 16_384,
            ram_avail_mib: 8_192,
        }
    }
}

/// Подобранные параметры запуска `llama-server` на CPU под измеренное масштабирование потоков, L3 и шину памяти.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CpuTuningProfile {
    pub gen_threads: u32,
    pub batch_threads: u32,
    pub batch_size: u32,
    pub ubatch_size: u32,
    pub flash_attn: String,
    pub kv_cache_type_k: String,
    pub kv_cache_type_v: String,
    pub poll_level: u32,
    pub spec_type: Option<String>,
    pub slot_prompt_similarity: f32,
    pub mlock: bool,
    pub rationale_ru: String,
}

/// Оценка физического потолка генерации плотной модели на пропускной способности системной памяти (roofline).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BandwidthCeilingEstimate {
    pub model_bytes: u64,
    pub estimated_ram_bw_gb_s: f64,
    pub theoretical_dense_tok_s: f64,
    pub target_tok_s: f64,
    pub physically_achievable_dense: bool,
    pub notes_ru: String,
}

/// Определяет топологию CPU и RAM текущего хоста без внешних зависимостей и без обращения к GPU.
pub fn detect_cpu_topology() -> CpuTopology {
    let mut topo = CpuTopology::default();
    let logical = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(topo.logical_threads)
        .max(1);
    topo.logical_threads = logical;

    #[cfg(target_os = "linux")]
    {
        if let Some(cores) = detect_linux_physical_cores(logical) {
            topo.physical_cores = cores;
        }
        if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
            let lower = cpuinfo.to_ascii_lowercase();
            topo.has_avx2 = lower.contains(" avx2") || lower.contains("\tavx2");
            topo.has_avx512 = lower.contains("avx512f");
            topo.has_fma = lower.contains(" fma") || lower.contains("\tfma");
            topo.has_neon = lower.contains("asimd") || lower.contains("neon");
        }
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            for line in meminfo.lines() {
                if let Some(v) = line.strip_prefix("MemTotal:") {
                    if let Some(kib) = v
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        topo.ram_total_mib = kib / 1024;
                    }
                } else if let Some(v) = line.strip_prefix("MemAvailable:")
                    && let Some(kib) = v
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u64>().ok())
                {
                    topo.ram_avail_mib = kib / 1024;
                }
            }
        }
        topo.l3_cache_kib = detect_linux_l3_kib();
    }

    topo
}

#[cfg(target_os = "linux")]
fn detect_linux_physical_cores(logical: u32) -> Option<u32> {
    let mut pairs = std::collections::BTreeSet::new();
    for cpu in 0..logical.min(256) {
        let base = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        let core_id = std::fs::read_to_string(format!("{base}/core_id"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let pkg_id = std::fs::read_to_string(format!("{base}/physical_package_id"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        if let Some(cid) = core_id {
            pairs.insert((pkg_id, cid));
        }
    }
    if !pairs.is_empty() {
        return Some(pairs.len() as u32);
    }
    None
}

#[cfg(target_os = "linux")]
fn detect_linux_l3_kib() -> Option<u64> {
    for idx in 0..8 {
        let lvl_path = format!("/sys/devices/system/cpu/cpu0/cache/index{idx}/level");
        let Ok(lvl) = std::fs::read_to_string(&lvl_path) else {
            continue;
        };
        if lvl.trim() == "3" {
            let size_path = format!("/sys/devices/system/cpu/cpu0/cache/index{idx}/size");
            if let Ok(raw) = std::fs::read_to_string(size_path) {
                let t = raw.trim();
                if let Some(k) = t
                    .strip_suffix('K')
                    .and_then(|n| n.trim().parse::<u64>().ok())
                {
                    return Some(k);
                }
                if let Some(m) = t
                    .strip_suffix('M')
                    .and_then(|n| n.trim().parse::<u64>().ok())
                {
                    return Some(m * 1024);
                }
            }
        }
    }
    None
}

/// Подбирает оптимальные параметры CPU-инференса для предотвращения SMT-коллапса и конкуренции с внешними задачами.
pub fn autotune_cpu_profile(
    topo: &CpuTopology,
    model_bytes: u64,
    shared_host_load: bool,
) -> CpuTuningProfile {
    let phys = topo.physical_cores.max(1);
    let logical = topo.logical_threads.max(phys);

    // Замер `llama-bench` на 8C/16T показал обвал tg64 на -t 16 (4.34 t/s) из-за SMT и пропускной способности DDR4,
    // тогда как физические ядра (4..8) дают ~10.6 t/s, а batch/prefill масштабируется до ~12 потоков.
    let gen_threads = if shared_host_load {
        phys.clamp(2, 8)
    } else {
        phys.clamp(2, 12)
    };
    let head = (phys + phys / 2).max(phys);
    let ceiling = if logical > phys + 2 && shared_host_load {
        logical.saturating_sub(2)
    } else {
        logical
    };
    let batch_threads = head.min(ceiling).max(gen_threads);

    let model_mib = model_bytes / (1024 * 1024);
    let safe_mlock =
        model_mib > 0 && topo.ram_avail_mib > model_mib.saturating_mul(2).saturating_add(4096);

    let kv_cache_type_k = if topo.has_avx2 || topo.has_neon {
        "q8_0".to_string()
    } else {
        "f16".to_string()
    };
    // Замер `llama-bench` на CPU показал, что q8_0 для V просаживает pp512 на 20%, а связка K=q8_0 + V=f16 быстрее на префилле и декоде (11.41 t/s).
    let kv_cache_type_v = "f16".to_string();

    CpuTuningProfile {
        gen_threads,
        batch_threads,
        batch_size: 2048,
        ubatch_size: 512,
        flash_attn: "on".to_string(),
        kv_cache_type_k,
        kv_cache_type_v,
        poll_level: 50,
        spec_type: Some("ngram-mod".to_string()),
        slot_prompt_similarity: 0.50,
        mlock: safe_mlock && !shared_host_load,
        rationale_ru: format!(
            "CPU авто-тюнинг ({} физ. / {} лог. ядер, AVX2={}, L3={:?} КиБ): -t {gen_threads} для декода (без SMT-перегрузки), -tb {batch_threads} для префилла, -fa on, KV K=q8_0/V=f16, --poll 50, --spec-type ngram-mod, -sps 0.50.",
            topo.physical_cores, topo.logical_threads, topo.has_avx2, topo.l3_cache_kib
        ),
    }
}

/// Расчёт теоретического roofline-предела генерации 1 токена плотной модели от пропускной способности RAM.
pub fn estimate_bandwidth_ceiling(
    model_bytes: u64,
    estimated_ram_bw_gb_s: f64,
    target_tok_s: f64,
) -> BandwidthCeilingEstimate {
    let bw = estimated_ram_bw_gb_s.max(1.0);
    let bytes_f = model_bytes.max(1) as f64;
    // Для каждого сгенерированного токена плотной (non-MoE) модели требуется чтение всех активных весов (~model_bytes).
    let theoretical_dense_tok_s = (bw * 1e9) / bytes_f;
    let achievable = theoretical_dense_tok_s >= target_tok_s;
    let required_bw = (bytes_f * target_tok_s) / 1e9;
    BandwidthCeilingEstimate {
        model_bytes,
        estimated_ram_bw_gb_s: bw,
        theoretical_dense_tok_s: (theoretical_dense_tok_s * 100.0).round() / 100.0,
        target_tok_s,
        physically_achievable_dense: achievable,
        notes_ru: format!(
            "Плотное чтение {:.2} ГБ/токен при ПСП {:.1} ГБ/с даёт физический потолок {:.2} tok/s (для {:.0} tok/s без MoE/уменьшения квантования нужно {:.1} ГБ/с). Программный прирост достигается префикс-кэшем и спекулятивным декодом ngram-mod.",
            bytes_f / 1e9,
            bw,
            theoretical_dense_tok_s,
            target_tok_s,
            required_bw
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autotune_avoids_smt_collapse_on_8c16t_shared_host() {
        let topo = CpuTopology {
            physical_cores: 8,
            logical_threads: 16,
            has_avx2: true,
            has_avx512: false,
            has_fma: true,
            has_neon: false,
            l3_cache_kib: Some(32_768),
            ram_total_mib: 32_007,
            ram_avail_mib: 8_824,
        };
        let p = autotune_cpu_profile(&topo, 2_610_000_000, true);
        assert_eq!(p.gen_threads, 8);
        assert_eq!(p.batch_threads, 12);
        assert_eq!(p.flash_attn, "on");
        assert_eq!(p.kv_cache_type_k, "q8_0");
        assert_eq!(p.kv_cache_type_v, "f16");
        assert_eq!(p.spec_type.as_deref(), Some("ngram-mod"));
        assert_eq!(p.poll_level, 50);
        assert!(!p.mlock);
    }

    #[test]
    fn autotune_scales_for_4c8t_and_reports_honest_bandwidth_roofline() {
        let topo = CpuTopology {
            physical_cores: 4,
            logical_threads: 8,
            has_avx2: true,
            has_avx512: false,
            has_fma: true,
            has_neon: false,
            l3_cache_kib: Some(8_192),
            ram_total_mib: 16_384,
            ram_avail_mib: 12_000,
        };
        let p = autotune_cpu_profile(&topo, 2_610_000_000, false);
        assert_eq!(p.gen_threads, 4);
        assert_eq!(p.batch_threads, 6);
        assert!(p.mlock);

        let roof = estimate_bandwidth_ceiling(2_610_000_000, 38.4, 50.0);
        assert!(!roof.physically_achievable_dense);
        assert!(roof.theoretical_dense_tok_s > 12.0 && roof.theoretical_dense_tok_s < 16.0);
    }

    #[test]
    fn detect_cpu_topology_runs_safely_on_current_host() {
        let topo = detect_cpu_topology();
        assert!(topo.physical_cores >= 1);
        assert!(topo.logical_threads >= topo.physical_cores);
        assert!(topo.ram_total_mib > 0);
    }
}
