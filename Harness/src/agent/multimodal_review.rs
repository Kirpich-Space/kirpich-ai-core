//! Опциональная маршрутизация мультимодального ревьюера (capability-aware vision review).
//!
//! Позволяет основному text-only агенту (например, `Qwen4-35B-A3B`) делегировать
//! инспекцию реального PNG/JPEG скриншота отдельной vision-модели (`Qwen3.5-4B` + `mmproj`
//! или явно выбранному провайдеру).
//!
//! Гарантии безопасности и стоимости:
//! - НИКОГДА не использует платные/облачные API без явного согласия (`allow_external == true`
//!   и `MultimodalReviewPolicy::Explicit`).
//! - В режиме `LocalOnlyAuto` ищет только локальные GGUF + `mmproj` файлы на диске.
//! - Если основная локальная модель занимает GPU или свободной VRAM < 4800 МиБ,
//!   локальный VLM-ревьюер автоматически запускается на CPU (0 МиБ VRAM).
//! - При отсутствии vision-модели честно возвращает `deterministic_fallback` на основе
//!   `CanvasVisualDiagnostics` и метрик `BrowserInspectReport`.

use super::browser::BrowserInspectReport;
use super::providers::ProviderKind;
use crate::catalog::{self, Model};
use crate::llama::{ComputeDevice, LocalEnginePreference, ManagedServer};
use crate::network::Cancel;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const MIN_FREE_VRAM_FOR_VLM_MIB: u64 = 4_800;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MultimodalReviewPolicy {
    #[default]
    Disabled,
    /// Использовать только локальный GGUF + `mmproj` (никогда не вызывать облачные API).
    LocalOnlyAuto,
    /// Явно указанная модель; облачные/подписочные провайдеры требуют `allow_external == true`.
    Explicit {
        provider: ProviderKind,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        #[serde(default)]
        allow_external: bool,
    },
}

impl MultimodalReviewPolicy {
    pub fn parse_cli(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "off" | "none" | "disabled" | "false") {
            return Ok(Self::Disabled);
        }
        if matches!(
            lower.as_str(),
            "auto" | "auto-local" | "local-auto" | "local"
        ) {
            return Ok(Self::LocalOnlyAuto);
        }
        if let Some(local_spec) = trimmed.strip_prefix("local:") {
            if local_spec.trim().is_empty() {
                bail!("После `local:` укажите путь или alias локальной vision-модели GGUF");
            }
            return Ok(Self::Explicit {
                provider: ProviderKind::LocalLlama,
                model: local_spec.trim().to_string(),
                endpoint: None,
                allow_external: false,
            });
        }
        if let Some((prov_raw, model_raw)) = trimmed.split_once(':') {
            let prov = ProviderKind::parse_str(prov_raw.trim())?;
            if model_raw.trim().is_empty() {
                bail!("Укажите ID модели после `{prov_raw}:`");
            }
            return Ok(Self::Explicit {
                provider: prov,
                model: model_raw.trim().to_string(),
                endpoint: None,
                // Требует явного подтверждения на уровне вызывающего кода (`--allow-external`).
                allow_external: false,
            });
        }
        Ok(Self::Explicit {
            provider: ProviderKind::LocalLlama,
            model: trimmed.to_string(),
            endpoint: None,
            allow_external: false,
        })
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub fn with_allow_external(mut self, allow: bool) -> Self {
        if let Self::Explicit { allow_external, .. } = &mut self {
            *allow_external = allow;
        }
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultimodalReviewVerdict {
    pub source: String,
    pub passed: bool,
    #[serde(default)]
    pub visible_elements: Vec<String>,
    #[serde(default)]
    pub missing_elements: Vec<String>,
    #[serde(default)]
    pub defects: Vec<String>,
    pub summary_ru: String,
    pub latency_ms: u64,
    pub device_used: String,
}

impl MultimodalReviewVerdict {
    pub fn render_compact_ru(&self) -> String {
        let status = if self.passed { "PASS" } else { "FAIL" };
        let mut out = format!(
            "[KAIC MULTIMODAL REVIEW · {status}] source={} device={} latency={}ms\nРезюме: {}",
            self.source, self.device_used, self.latency_ms, self.summary_ru
        );
        if !self.visible_elements.is_empty() {
            out.push_str(&format!("\nВидно: {}", self.visible_elements.join(", ")));
        }
        if !self.missing_elements.is_empty() {
            out.push_str(&format!(
                "\nОтсутствует: {}",
                self.missing_elements.join(", ")
            ));
        }
        if !self.defects.is_empty() {
            out.push_str(&format!("\nДефекты: {}", self.defects.join("; ")));
        }
        out
    }
}

/// Проверяет свободную VRAM (в МиБ) через `nvidia-smi`, безопасно возвращая `None`,
/// если GPU недоступен или утилита отсутствует.
pub fn detect_free_vram_mib() -> Option<u64> {
    let out = Command::new("nvidia-smi")
        .args(["--query-gpu=memory.free", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next()?.trim().parse::<u64>().ok()
}

/// Подбирает безопасное устройство для локальной vision-модели, исключая OOM на 8 ГБ GPU.
pub fn choose_local_vlm_device(
    primary_uses_local_gpu: bool,
    free_vram_mib: Option<u64>,
) -> ComputeDevice {
    if primary_uses_local_gpu {
        return ComputeDevice::Cpu;
    }
    match free_vram_mib {
        Some(free) if free >= MIN_FREE_VRAM_FOR_VLM_MIB => ComputeDevice::GpuOnly,
        _ => ComputeDevice::Cpu,
    }
}

/// Детерминированный фолбэк-вердикт на основе пиксельной и DOM-диагностики,
/// используемый при выключенном/недоступном VLM.
pub fn deterministic_visual_verdict(
    task_prompt: &str,
    report: &BrowserInspectReport,
) -> MultimodalReviewVerdict {
    let mut visible = Vec::new();
    let mut missing = Vec::new();
    let mut defects = Vec::new();
    let prompt_low = task_prompt.to_lowercase();
    let wants_black_hole = prompt_low.contains("чёрн")
        || prompt_low.contains("черн")
        || prompt_low.contains("black hole")
        || prompt_low.contains("аккрец")
        || prompt_low.contains("accretion");

    if report.canvas_count > 0 {
        visible.push("canvas".into());
    } else {
        missing.push("canvas".into());
    }
    if let Some(ref ver) = report.webgl_version {
        visible.push(ver.clone());
    } else if report.canvas_count > 0 {
        missing.push("WebGL context".into());
    }
    if report.controls_found > 0 {
        visible.push(format!("controls ({})", report.controls_found));
    }

    if let Some(ref diag) = report.canvas_diagnostics {
        if diag.offscreen {
            defects.push("canvas вне видимой области viewport (offscreen)".into());
        }
        if diag.transparent_or_hidden {
            defects.push("canvas скрыт или прозрачен".into());
        }
        if diag.incorrect_size {
            defects.push(format!(
                "некорректный размер canvas (css={:.0}×{:.0}, backing={}×{})",
                diag.css_rect.2, diag.css_rect.3, diag.backing_size.0, diag.backing_size.1
            ));
        }
        if diag.uniform_color {
            defects.push("canvas одноцветный (равномерная заливка без геометрии)".into());
        }
        if diag.looks_blank {
            defects.push("canvas выглядит пустым/чёрным".into());
        }
        if diag.ui_only_activity_detected {
            defects.push(
                "при изменении контролов изменился только UI, но сам <canvas> не перерисовался"
                    .into(),
            );
        }
        if wants_black_hole {
            let has_dark_center = diag.center_dark_pct >= 25.0 || diag.center_mean_luma <= 45.0;
            let has_bright_ring =
                diag.inner_ring_bright_pct >= 0.4 || diag.center_to_ring_contrast >= 45.0;
            let has_warm_disk = diag.warm_pct >= 0.4 || diag.inner_ring_p95_luma >= 120.0;
            if has_dark_center {
                visible.push("тёмный центр (тень/горизонт)".into());
            } else {
                missing.push("выраженная тёмная тень горизонта событий в центре".into());
            }
            if has_bright_ring && has_warm_disk {
                visible.push("яркий аккреционный диск / фотонное кольцо".into());
            } else {
                missing.push("яркий контрастный аккреционный диск вокруг центра".into());
            }
        }
    } else if report.pixel_stats.as_ref().is_some_and(|p| p.looks_blank) {
        defects.push("скриншот выглядит пустым".into());
    }

    let passed = report.ok && defects.is_empty() && (!wants_black_hole || missing.is_empty());
    let summary_ru = if passed {
        "Детерминированная визуальная диагностика пройдена (vision-модель не использовалась)."
            .into()
    } else {
        let mut parts = Vec::new();
        if !defects.is_empty() {
            parts.push(format!("дефекты: {}", defects.join("; ")));
        }
        if !missing.is_empty() {
            parts.push(format!("не подтверждено: {}", missing.join(", ")));
        }
        format!(
            "Детерминированная визуальная диагностика выявила проблемы: {}.",
            parts.join(" | ")
        )
    };
    MultimodalReviewVerdict {
        source: "deterministic_fallback".into(),
        passed,
        visible_elements: visible,
        missing_elements: missing,
        defects,
        summary_ru,
        latency_ms: 0,
        device_used: "none".into(),
    }
}

/// Проверяет, разрешён ли вызов указанной политики без скрытых платных API-запросов.
pub fn validate_policy_no_silent_paid_api(policy: &MultimodalReviewPolicy) -> Result<()> {
    match policy {
        MultimodalReviewPolicy::Disabled | MultimodalReviewPolicy::LocalOnlyAuto => Ok(()),
        MultimodalReviewPolicy::Explicit {
            provider,
            allow_external,
            ..
        } => {
            if *provider != ProviderKind::LocalLlama && !*allow_external {
                bail!(
                    "Отказано: внешний vision-ревьюер ({provider:?}) требует явного разрешения (`--allow-external`); скрытые вызовы платных API запрещены."
                );
            }
            Ok(())
        }
    }
}

/// Парсит структурированный JSON-вердикт от vision-модели с мягким фолбэком.
pub fn parse_vlm_verdict_text(
    raw_text: &str,
    source: &str,
    device_used: &str,
    latency_ms: u64,
) -> MultimodalReviewVerdict {
    let trimmed = raw_text.trim();
    let json_slice = trimmed
        .find('{')
        .and_then(|s| trimmed.rfind('}').map(|e| &trimmed[s..=e]));
    if let Some(js) = json_slice
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(js)
    {
        let passed = v["passed"].as_bool().unwrap_or(false);
        let to_vec = |k: &str| -> Vec<String> {
            v[k].as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        let summary_ru = v["summary"]
            .as_str()
            .or_else(|| v["summary_ru"].as_str())
            .unwrap_or(trimmed)
            .trim()
            .to_string();
        return MultimodalReviewVerdict {
            source: source.to_string(),
            passed,
            visible_elements: to_vec("visible_elements"),
            missing_elements: to_vec("missing_elements"),
            defects: to_vec("defects"),
            summary_ru,
            latency_ms,
            device_used: device_used.to_string(),
        };
    }

    let low = trimmed.to_ascii_lowercase();
    let neg = low.contains("fail")
        || low.contains("missing")
        || low.contains("отсутств")
        || low.contains("не видно")
        || low.contains("нет аккрец");
    let pos = low.contains("pass") || low.contains("approve") || low.contains("ок");
    MultimodalReviewVerdict {
        source: source.to_string(),
        passed: pos && !neg,
        visible_elements: vec![],
        missing_elements: vec![],
        defects: if neg {
            vec![trimmed.chars().take(240).collect()]
        } else {
            vec![]
        },
        summary_ru: trimmed.chars().take(400).collect(),
        latency_ms,
        device_used: device_used.to_string(),
    }
}

fn find_local_vision_model(policy: &MultimodalReviewPolicy) -> Option<(Model, std::path::PathBuf)> {
    let (models, _) = catalog::discover(Path::new(catalog::MODEL_ROOT));
    match policy {
        MultimodalReviewPolicy::Disabled => None,
        MultimodalReviewPolicy::LocalOnlyAuto => {
            // Предпочитаем компактный локальный VLM (например, Qwen3.5-4B + mmproj),
            // чтобы инспекция одного кадра на CPU оставалась быстрой.
            let mut candidates: Vec<(Model, std::path::PathBuf)> = models
                .into_iter()
                .filter(|m| m.loadable())
                .filter_map(|m| {
                    let proj = catalog::find_model_projector(&m.path)?;
                    Some((m, proj))
                })
                .collect();
            candidates.sort_by_key(|(m, _)| {
                let name = m.alias().to_ascii_lowercase();
                let tier = if name.contains("2b") {
                    0u64
                } else if name.contains("3b") || name.contains("4b") {
                    1
                } else {
                    2
                };
                tier.saturating_mul(1_000_000_000_000)
                    .saturating_add(m.size)
            });
            candidates.into_iter().next()
        }
        MultimodalReviewPolicy::Explicit {
            provider: ProviderKind::LocalLlama,
            model,
            ..
        } => {
            let m = models
                .into_iter()
                .filter(|m| m.loadable())
                .find(|m| {
                    m.alias().eq_ignore_ascii_case(model)
                        || m.path.display().to_string() == *model
                        || m.path
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(model))
                })
                .or_else(|| {
                    let p = Path::new(model);
                    p.is_file()
                        .then(|| catalog::model_from_local_gguf(p).ok())
                        .flatten()
                })?;
            let proj = catalog::find_model_projector(&m.path)?;
            Some((m, proj))
        }
        MultimodalReviewPolicy::Explicit { .. } => None,
    }
}

/// Строит мультимодальное сообщение для VLM-ревьюера с data URI (`image_url`),
/// без служебного поля `kaic_image_path` и с единственным `role: "user"` сообщением
/// (совместимо с Jinja-шаблонами Qwen3.5 и `llama-server`).
pub fn build_vlm_review_messages(
    task_prompt: &str,
    diag_snippet: &str,
    img_path: &Path,
) -> Result<Vec<serde_json::Value>> {
    let (b64, mime) = super::vision::read_image_data_uri(img_path)?;
    let user_text = format!(
        "Проверь скриншот относительно задачи:\n{}\nТехнические метрики: {diag_snippet}\nЕсли это чёрная дыра, явно проверь: 1) видна ли чёткая тёмная тень горизонта событий в центре, 2) виден ли яркий светящийся аккреционный диск, 3) заметно ли гравитационное линзирование/дуги, 4) нет ли визуальных артефактов или обрезки.",
        task_prompt.chars().take(600).collect::<String>()
    );
    Ok(vec![
        json!({
            "role": "system",
            "content": "Ты строгий визуальный ревьюер веб-приложений и 3D/WebGL-симуляций. Ответь ТОЛЬКО валидным JSON без markdown: {\"passed\": true|false, \"visible_elements\": [\"...\"], \"missing_elements\": [\"...\"], \"defects\": [\"...\"], \"summary_ru\": \"краткий вердикт\"}. Не выдумывай отсутствующие объекты."
        }),
        json!({
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": user_text
                },
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{mime};base64,{b64}")
                    }
                }
            ]
        }),
    ])
}
/// Запускает мультимодальное ревью скриншота (если разрешено политикой и доступно);
/// иначе безопасно откатывается к `deterministic_visual_verdict`.
pub async fn review_browser_screenshot(
    policy: &MultimodalReviewPolicy,
    task_prompt: &str,
    report: &BrowserInspectReport,
    primary_uses_local_gpu: bool,
    cancel: &Cancel,
) -> MultimodalReviewVerdict {
    if !policy.is_enabled() {
        return deterministic_visual_verdict(task_prompt, report);
    }
    if let Err(err) = validate_policy_no_silent_paid_api(policy) {
        let mut v = deterministic_visual_verdict(task_prompt, report);
        v.defects.push(err.to_string());
        return v;
    }

    let Some(img_path) = report
        .canvas_diagnostics
        .as_ref()
        .and_then(|d| d.canvas_vlm_path.as_deref())
        .or(report.screenshot_vlm_path.as_deref())
    else {
        return deterministic_visual_verdict(task_prompt, report);
    };
    if !img_path.is_file() {
        return deterministic_visual_verdict(task_prompt, report);
    }

    let Some((model, projector)) = find_local_vision_model(policy) else {
        let mut v = deterministic_visual_verdict(task_prompt, report);
        v.summary_ru = format!(
            "Локальная vision-модель (GGUF+mmproj) не найдена — использована детерминированная диагностика. {}",
            v.summary_ru
        );
        return v;
    };

    let device = choose_local_vlm_device(primary_uses_local_gpu, detect_free_vram_mib());
    let dev_label = match device {
        ComputeDevice::GpuOnly => "gpu",
        ComputeDevice::Cpu => "cpu",
        ComputeDevice::Auto => "auto",
    };
    let t0 = Instant::now();
    let review_deadline = Instant::now() + Duration::from_secs(90);
    let rev_cancel = cancel.with_deadline(Some(
        cancel
            .deadline()
            .map_or(review_deadline, |d| d.min(review_deadline)),
    ));

    let mut server = match ManagedServer::start_with_projector_and_engine(
        &model,
        4096,
        device,
        Some(&projector),
        LocalEnginePreference::LlamaCpp,
        &rev_cancel,
        |_| {},
    )
    .await
    {
        Ok(s) => s,
        Err(err) => {
            let mut v = deterministic_visual_verdict(task_prompt, report);
            v.summary_ru = format!(
                "Не удалось запустить VLM-ревьюера {} ({err:#}) — использована детерминированная диагностика. {}",
                model.alias(),
                v.summary_ru
            );
            return v;
        }
    };

    let diag_snippet = report
        .canvas_diagnostics
        .as_ref()
        .map(|d| {
            format!(
                "canvas mean_luma={:.1} std={:.1} p95={:.1} p99={:.1} center_luma={:.1} center_dark={:.1}% ring_bright={:.1}% warm={:.1}% drag_diff={:?} ctrl_diff={:?}",
                d.mean_luma,
                d.luma_std,
                d.p95_luma,
                d.p99_luma,
                d.center_mean_luma,
                d.center_dark_pct,
                d.inner_ring_bright_pct,
                d.warm_pct,
                d.canvas_drag_diff_pct,
                d.canvas_control_diff_pct,
            )
        })
        .unwrap_or_default();

    let messages = match build_vlm_review_messages(task_prompt, &diag_snippet, img_path) {
        Ok(m) => m,
        Err(err) => {
            drop(server);
            let mut v = deterministic_visual_verdict(task_prompt, report);
            v.summary_ru = format!(
                "Не удалось прочитать изображение для VLM-ревьюера ({err:#}) — использована детерминированная диагностика. {}",
                v.summary_ru
            );
            return v;
        }
    };

    let turn_res = server
        .agent_turn(&messages, &[], 384, &rev_cancel, |_| {})
        .await;
    let latency_ms = t0.elapsed().as_millis() as u64;
    drop(server);

    match turn_res {
        Ok(out) => parse_vlm_verdict_text(
            &out.text,
            &format!("vision_model:{}", model.alias()),
            dev_label,
            latency_ms,
        ),
        Err(err) => {
            let mut v = deterministic_visual_verdict(task_prompt, report);
            v.latency_ms = latency_ms;
            v.summary_ru = format!(
                "Ошибка запроса VLM-ревьюера {} ({err:#}) — использована детерминированная диагностика. {}",
                model.alias(),
                v.summary_ru
            );
            v
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::browser::{BrowserInspectReport, CanvasVisualDiagnostics};

    #[test]
    fn explicit_remote_policy_blocks_silent_paid_api_calls() {
        let p = MultimodalReviewPolicy::parse_cli("openai_compat:gpt-4o").unwrap();
        assert!(validate_policy_no_silent_paid_api(&p).is_err());

        let allowed = p.with_allow_external(true);
        assert!(validate_policy_no_silent_paid_api(&allowed).is_ok());

        let local = MultimodalReviewPolicy::LocalOnlyAuto;
        assert!(validate_policy_no_silent_paid_api(&local).is_ok());
    }

    #[test]
    fn chooses_cpu_when_primary_uses_gpu_or_vram_low() {
        assert_eq!(
            choose_local_vlm_device(true, Some(7000)),
            ComputeDevice::Cpu
        );
        assert_eq!(
            choose_local_vlm_device(false, Some(2048)),
            ComputeDevice::Cpu
        );
        assert_eq!(
            choose_local_vlm_device(false, Some(6500)),
            ComputeDevice::GpuOnly
        );
    }

    #[test]
    fn parses_structured_json_verdict_and_falls_back_on_plain_text() {
        let js = r#"{"passed":false,"visible_elements":["звёзды"],"missing_elements":["аккреционный диск"],"defects":["слабый контраст"],"summary_ru":"Диск не виден"}"#;
        let v = parse_vlm_verdict_text(js, "vision_model:qwen", "cpu", 1200);
        assert!(!v.passed);
        assert_eq!(v.missing_elements, vec!["аккреционный диск"]);
        assert_eq!(v.device_used, "cpu");

        let plain = parse_vlm_verdict_text(
            "FAIL: нет аккреционного диска",
            "vision_model:qwen",
            "cpu",
            500,
        );
        assert!(!plain.passed);
        assert!(!plain.defects.is_empty());
    }

    #[test]
    fn deterministic_verdict_flags_missing_accretion_disk_on_faint_swirl() {
        let report = BrowserInspectReport {
            ok: true,
            url: "http://127.0.0.1:8765/".into(),
            title: "BH".into(),
            ready_state: "complete".into(),
            console_errors: vec![],
            console_warnings: vec![],
            console_logs: vec![],
            js_errors: vec![],
            network_errors: vec![],
            server_log_tail: vec![],
            issues: vec![],
            canvas_count: 1,
            root_html_len: Some(200),
            canvas_backing_size: Some((1280, 720)),
            webgl_version: Some("WebGL 2.0".into()),
            webgl_renderer: Some("WebGL".into()),
            fps_measured: Some(60.0),
            drag_diff_pct: Some(5.0),
            wheel_diff_pct: Some(5.0),
            control_diff_pct: Some(5.0),
            controls_found: 6,
            body_text_sample: "FPS".into(),
            pixel_stats: None,
            canvas_diagnostics: Some(CanvasVisualDiagnostics {
                mean_luma: 12.0,
                luma_std: 4.0,
                p95_luma: 22.0,
                p99_luma: 30.0,
                dynamic_range: 22.0,
                spatial_gradient_mean: 0.6,
                center_mean_luma: 14.0,
                center_dark_pct: 10.0,
                inner_ring_p95_luma: 20.0,
                inner_ring_bright_pct: 0.0,
                warm_pct: 0.0,
                dark_scene_valid: false,
                ..Default::default()
            }),
            resize_checks: vec![],
            screenshot_rel: None,
            screenshot_vlm_path: None,
            summary_ru: "ok".into(),
        };
        let v = deterministic_visual_verdict("Создай чёрную дыру с аккреционным диском", &report);
        assert!(!v.passed);
        assert!(!v.missing_elements.is_empty());
    }

    #[test]
    fn build_vlm_review_messages_embeds_data_uri_without_kaic_image_path() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("shot.png");
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([255, 140, 20]));
        image::DynamicImage::ImageRgb8(img)
            .save_with_format(&img_path, image::ImageFormat::Png)
            .unwrap();
        let msgs = build_vlm_review_messages("Проверь чёрную дыру", "mean=10.0", &img_path)
            .expect("messages built");
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[1].get("kaic_image_path").is_none());
        let parts = msgs[1]["content"].as_array().expect("multimodal array");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        let url = parts[1]["image_url"]["url"].as_str().unwrap();
        assert!(url.starts_with("data:image/png;base64,"));
    }
}
