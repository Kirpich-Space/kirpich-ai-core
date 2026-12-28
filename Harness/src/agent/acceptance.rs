//! Побайтовая проверка результата по эталону и движок критериев приёмки (`AcceptanceCriteriaEngine`).
use super::WorkspaceGuard;
use super::autonomous::AutonomousRequirements;
use super::browser::BrowserInspectReport;
use super::multimodal_review::MultimodalReviewVerdict;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{fmt, fs, io::Read, path::PathBuf, sync::Arc};

const MAX_FILE_BYTES: usize = 256 * 1024;
pub const MAX_FILE_EXPECTATIONS: usize = 4;

#[derive(Clone)]
pub struct FileExpectation {
    workspace: PathBuf,
    path: String,
    expected: Arc<[u8]>,
}

impl fmt::Debug for FileExpectation {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("FileExpectation")
            .field("workspace", &self.workspace)
            .field("path", &self.path)
            .field("expected_bytes", &self.expected.len())
            .finish()
    }
}

impl FileExpectation {
    pub fn snapshot(guard: &WorkspaceGuard, path: &str, reference: &str) -> Result<Self> {
        let path = guard.relative_segments(path, false)?.join("/");
        let reference = guard.relative_segments(reference, false)?.join("/");
        if path.is_empty() || reference.is_empty() || path == reference {
            bail!("Укажите два разных файла внутри workspace");
        }
        let expected = read_bounded(guard, &reference)
            .with_context(|| format!("Не удалось прочитать эталон «{reference}»"))?;
        Ok(Self {
            workspace: guard.root().into(),
            path,
            expected: expected.into(),
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn belongs_to(&self, guard: &WorkspaceGuard) -> bool {
        self.workspace == guard.root()
    }

    pub(super) fn discrepancy(&self, guard: &WorkspaceGuard) -> Option<String> {
        let actual = match read_bounded(guard, &self.path) {
            Ok(actual) => actual,
            Err(error) => return Some(format!("«{}»: {error:#}", self.path)),
        };
        if actual == self.expected.as_ref() {
            return None;
        }
        let common = actual
            .iter()
            .zip(self.expected.iter())
            .take_while(|(left, right)| left == right)
            .count();
        let line = actual[..common]
            .iter()
            .filter(|byte| **byte == b'\n')
            .count()
            + 1;
        let mut detail = format!(
            "«{}»: первое расхождение в строке {line}, байт {}; размер {} байт, ожидается {}.",
            self.path,
            common + 1,
            actual.len(),
            self.expected.len(),
        );
        if actual.len() > self.expected.len() {
            let extra = actual.len() - self.expected.len();
            if actual.ends_with(&self.expected) {
                detail.push_str(&format!(" Для совпадения убери первые {extra} байт файла, сохрани остаток без изменений. Для edit_file укажи только удаляемый фрагмент в old_text, а new_text оставь пустым."));
            } else if actual.starts_with(&self.expected) {
                detail.push_str(&format!(" Для совпадения убери последние {extra} байт файла, сохрани начало без изменений. Для edit_file укажи только удаляемый фрагмент в old_text, а new_text оставь пустым."));
            }
        }
        if actual.ends_with(b"\n") != self.expected.ends_with(b"\n") {
            detail.push_str(if self.expected.ends_with(b"\n") {
                " Эталон заканчивается переводом строки."
            } else {
                " В конце эталона нет перевода строки."
            });
        }
        Some(detail)
    }
}

fn read_bounded(guard: &WorkspaceGuard, path: &str) -> Result<Vec<u8>> {
    let (file, _) = guard.open_read_no_follow(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        bail!("Размер файла превышает 256 КиБ");
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn compares_snapshot_bytes_inside_the_original_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let guard = WorkspaceGuard::new(dir.path()).unwrap();
        let name = dir.path().join("result.txt");
        let reference = dir.path().join("ref.txt");
        fs::write(&reference, b"secret-fixture\n").unwrap();
        assert!(FileExpectation::snapshot(&guard, "ref.txt", "./ref.txt").is_err());
        assert!(FileExpectation::snapshot(&guard, "../outside", "ref.txt").is_err());
        let check = FileExpectation::snapshot(&guard, "result.txt", "ref.txt").unwrap();
        assert!(check.discrepancy(&guard).is_some());
        assert!(!format!("{check:?}").contains("secret-fixture"));

        fs::write(&name, b"secret-fixture").unwrap();
        let error = check.discrepancy(&guard).unwrap();
        assert!(error.contains("переводом строки"));
        assert!(!error.contains("secret-fixture"));

        fs::write(&name, b"prefix: secret-fixture\n").unwrap();
        let error = check.discrepancy(&guard).unwrap();
        assert!(error.contains("убери первые 8 байт"));
        assert!(!error.contains("secret-fixture"));

        fs::write(&reference, b"changed after snapshot").unwrap();
        fs::write(&name, b"secret-fixture\n").unwrap();
        assert!(check.discrepancy(&guard).is_none());
        let other = tempfile::tempdir().unwrap();
        assert!(!check.belongs_to(&WorkspaceGuard::new(other.path()).unwrap()));

        let link = dir.path().join("link.txt");
        symlink(&reference, &link).unwrap();
        assert!(FileExpectation::snapshot(&guard, "result.txt", "link.txt").is_err());
        fs::remove_file(&name).unwrap();
        symlink(&reference, &name).unwrap();
        assert!(check.discrepancy(&guard).is_some());
    }

    #[test]
    fn acceptance_engine_derives_all_categories_and_blocks_missing_essential_criteria() {
        let prompt = "Создай интерактивную симуляцию чёрной дыры на React + WebGL. Реализуй горизонт событий, аккреционный диск, гравитационное линзирование, движение камеры, регулировку параметров и отображение FPS. Изменение размеров окна должно работать корректно. Чётко отдели физические приближения от визуальных эффектов.";
        let req = AutonomousRequirements {
            require_browser_check: true,
            require_independent_review: true,
            require_open_browser: true,
            max_fix_cycles: 4,
        };
        let mut eng = AcceptanceCriteriaEngine::from_task(prompt, &req);
        let init = eng.report();
        assert!(!init.all_essential_passed);
        assert!(
            init.criteria
                .iter()
                .any(|c| c.category == AcceptanceCategory::BuildSuccess)
        );
        assert!(
            init.criteria
                .iter()
                .any(|c| c.category == AcceptanceCategory::RuntimeCorrectness)
        );
        assert!(
            init.criteria
                .iter()
                .any(|c| c.category == AcceptanceCategory::FunctionalCompleteness)
        );
        assert!(
            init.criteria
                .iter()
                .any(|c| c.category == AcceptanceCategory::VisualCorrectness)
        );
        assert!(
            init.criteria
                .iter()
                .any(|c| c.category == AcceptanceCategory::UserRequirements)
        );
        assert!(
            init.criteria
                .iter()
                .any(|c| c.category == AcceptanceCategory::ScientificEngineering)
        );

        // Проваливаем визуальное ревью, даже если сборка и runtime зелёные.
        eng.on_code_edited();
        eng.on_build_result(true, "vite build ok");
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("README.md"),
            "Физическое приближение: Шварцшильд. Визуальные эффекты: художественный glow и шум.",
        )
        .unwrap();
        let guard = WorkspaceGuard::new(tmp.path()).unwrap();
        let rep = BrowserInspectReport {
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
            root_html_len: Some(256),
            canvas_backing_size: Some((1280, 720)),
            webgl_version: Some("WebGL 2.0".into()),
            webgl_renderer: Some("WebGL".into()),
            fps_measured: Some(58.0),
            drag_diff_pct: Some(5.0),
            wheel_diff_pct: Some(4.0),
            control_diff_pct: Some(4.0),
            controls_found: 6,
            body_text_sample: "FPS: 58".into(),
            pixel_stats: None,
            canvas_diagnostics: Some(crate::agent::browser::CanvasVisualDiagnostics {
                mean_luma: 15.0,
                luma_std: 3.0,
                p99_luma: 35.0,
                dynamic_range: 25.0,
                spatial_gradient_mean: 0.5,
                center_mean_luma: 16.0,
                center_dark_pct: 20.0,
                inner_ring_p95_luma: 22.0,
                inner_ring_bright_pct: 0.0,
                warm_pct: 0.0,
                canvas_drag_diff_pct: Some(4.0),
                canvas_wheel_diff_pct: Some(4.0),
                canvas_control_diff_pct: Some(2.0),
                ui_control_diff_pct: Some(3.0),
                ..Default::default()
            }),
            resize_checks: vec![crate::agent::browser::ResizeCheck {
                width: 800,
                height: 600,
                inner_width: 800,
                inner_height: 600,
                scroll_width: 800,
                horizontal_overflow: false,
                canvas_width: 800.0,
                canvas_height: 600.0,
                canvas_looks_blank: Some(false),
                canvas_diff_after_resize_pct: Some(12.0),
                screenshot_rel: None,
            }],
            screenshot_rel: None,
            screenshot_vlm_path: None,
            summary_ru: "ok".into(),
        };
        let bad_vlm = MultimodalReviewVerdict {
            source: "vision_model:qwen3.5".into(),
            passed: false,
            visible_elements: vec!["звёзды".into()],
            missing_elements: vec!["яркий аккреционный диск".into()],
            defects: vec!["нет диска".into()],
            summary_ru: "Нет яркого аккреционного диска".into(),
            latency_ms: 900,
            device_used: "cpu".into(),
        };
        eng.on_browser_report(&rep, Some(&bad_vlm), &guard);
        eng.on_review_result(true, "approved");
        eng.on_browser_opened("http://127.0.0.1:8765/");

        let after_bad = eng.report();
        assert!(!after_bad.all_essential_passed);
        assert!(
            after_bad
                .failed_essential
                .iter()
                .any(|id| id == "visual_domain_features")
        );
        assert!(!eng.failed_criteria_for_diagnosis().is_empty());

        // Низкий FPS (11.1 < 24) должен валить критерий fps_counter.
        let mut slow_rep = rep.clone();
        slow_rep.fps_measured = Some(11.1);
        eng.on_browser_report(&slow_rep, None, &guard);
        assert!(
            eng.report()
                .failed_essential
                .iter()
                .any(|id| id == "fps_counter")
        );

        // Пересвеченный «белый бублик» (clipped_white_pct > 6%) должен валить visual_domain_features.
        let mut blown_rep = rep.clone();
        if let Some(d) = blown_rep.canvas_diagnostics.as_mut() {
            d.center_dark_pct = 92.0;
            d.center_mean_luma = 4.0;
            d.inner_ring_p95_luma = 255.0;
            d.inner_ring_bright_pct = 20.0;
            d.warm_pct = 6.5;
            d.center_to_ring_contrast = 250.0;
            d.clipped_white_pct = 12.0;
        }
        eng.on_browser_report(&blown_rep, None, &guard);
        assert!(
            eng.report()
                .failed_essential
                .iter()
                .any(|id| id == "visual_domain_features")
        );

        // Теперь с корректным диском и положительным VLM-вердиктом все обязательные критерии зелёные.
        let mut good_rep = rep.clone();
        if let Some(d) = good_rep.canvas_diagnostics.as_mut() {
            d.center_dark_pct = 92.0;
            d.center_mean_luma = 4.0;
            d.inner_ring_p95_luma = 210.0;
            d.inner_ring_bright_pct = 11.0;
            d.warm_pct = 6.5;
            d.center_to_ring_contrast = 206.0;
            d.dark_scene_valid = true;
        }
        let good_vlm = MultimodalReviewVerdict {
            source: "vision_model:qwen3.5".into(),
            passed: true,
            visible_elements: vec!["тень горизонта событий".into(), "аккреционный диск".into()],
            missing_elements: vec![],
            defects: vec![],
            summary_ru: "Все элементы отчётливо видны".into(),
            latency_ms: 850,
            device_used: "cpu".into(),
        };
        eng.on_browser_report(&good_rep, Some(&good_vlm), &guard);
        let ok_report = eng.report();
        assert!(
            ok_report.all_essential_passed,
            "expected all essential passed: {:?}",
            ok_report.summary_ru()
        );
    }
}

/// Категория критерия приёмки.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceCategory {
    BuildSuccess,
    RuntimeCorrectness,
    FunctionalCompleteness,
    VisualCorrectness,
    UserRequirements,
    ScientificEngineering,
}

impl AcceptanceCategory {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::BuildSuccess => "сборка",
            Self::RuntimeCorrectness => "рантайм",
            Self::FunctionalCompleteness => "функциональность",
            Self::VisualCorrectness => "визуальная корректность",
            Self::UserRequirements => "требования пользователя",
            Self::ScientificEngineering => "научно-инженерная точность",
        }
    }
}

/// Явный статус отдельного критерия приёмки.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionStatus {
    Passed,
    Failed,
    #[default]
    Unverified,
    NotApplicable,
}

impl CriterionStatus {
    pub fn label_ru(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unverified => "unverified",
            Self::NotApplicable => "not_applicable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub category: AcceptanceCategory,
    pub title: String,
    pub essential: bool,
    pub status: CriterionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation_hint: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceCriteriaReport {
    pub criteria: Vec<AcceptanceCriterion>,
    pub all_essential_passed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_essential: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_essential: Vec<String>,
}

impl AcceptanceCriteriaReport {
    pub fn summary_ru(&self) -> String {
        let passed = self
            .criteria
            .iter()
            .filter(|c| c.status == CriterionStatus::Passed)
            .count();
        let failed = self
            .criteria
            .iter()
            .filter(|c| c.status == CriterionStatus::Failed)
            .count();
        let unverified = self
            .criteria
            .iter()
            .filter(|c| c.status == CriterionStatus::Unverified)
            .count();
        let na = self
            .criteria
            .iter()
            .filter(|c| c.status == CriterionStatus::NotApplicable)
            .count();
        let verdict = if self.all_essential_passed {
            "PASS"
        } else {
            "INCOMPLETE"
        };
        format!(
            "Приёмка [{verdict}]: passed={passed}, failed={failed}, unverified={unverified}, n/a={na} (failed_essential={:?}, unverified_essential={:?})",
            self.failed_essential, self.unverified_essential
        )
    }
}

/// Движок критериев приёмки, выводимых непосредственно из запроса пользователя.
#[derive(Clone, Debug, Default)]
pub struct AcceptanceCriteriaEngine {
    criteria: Vec<AcceptanceCriterion>,
    wants_black_hole_scene: bool,
    wants_controls: bool,
    wants_fps: bool,
    wants_resize: bool,
    wants_physics_vs_art: bool,
    wants_canvas_or_webgl: bool,
}

impl AcceptanceCriteriaEngine {
    pub fn from_task(task_prompt: &str, auto_req: &AutonomousRequirements) -> Self {
        let low = task_prompt.to_lowercase();
        let wants_canvas_or_webgl = auto_req.require_browser_check
            || [
                "webgl",
                "canvas",
                "three.js",
                "threejs",
                "shader",
                "шейдер",
                "3d",
                "симуляц",
            ]
            .iter()
            .any(|kw| low.contains(kw));
        let wants_black_hole_scene = [
            "чёрн",
            "черн",
            "black hole",
            "аккрец",
            "accretion",
            "горизонт событий",
            "event horizon",
        ]
        .iter()
        .any(|kw| low.contains(kw));
        let wants_controls = [
            "камер",
            "camera",
            "управлен",
            "control",
            "регулиров",
            "слайдер",
            "slider",
            "параметр",
        ]
        .iter()
        .any(|kw| low.contains(kw));
        let wants_fps = low.contains("fps");
        let wants_resize = ["размер", "resize", "viewport", "адаптив"]
            .iter()
            .any(|kw| low.contains(kw));
        let wants_physics_vs_art = (low.contains("физическ") || low.contains("physical"))
            && (low.contains("визуальн")
                || low.contains("художеств")
                || low.contains("visual")
                || low.contains("artistic")
                || low.contains("эффект"));

        let mut criteria = Vec::new();
        criteria.push(AcceptanceCriterion {
            id: "build_success".into(),
            category: AcceptanceCategory::BuildSuccess,
            title: "Чистая сборка проекта после последних правок".into(),
            essential: true,
            status: CriterionStatus::Unverified,
            evidence: None,
            remediation_hint: Some("Запусти команду сборки проекта через `run_check`.".into()),
        });
        criteria.push(AcceptanceCriterion {
            id: "runtime_no_errors".into(),
            category: AcceptanceCategory::RuntimeCorrectness,
            title: "Отсутствие JS/console и блокирующих сетевых ошибок".into(),
            essential: auto_req.require_browser_check,
            status: if auto_req.require_browser_check {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Вызови `browser_check(action=\"inspect\", ...)` и исправь все JS/console/HTTP ошибки."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "webgl_canvas_active".into(),
            category: AcceptanceCategory::RuntimeCorrectness,
            title: "Видимый и корректно инициализированный WebGL <canvas>".into(),
            essential: auto_req.require_browser_check && wants_canvas_or_webgl,
            status: if wants_canvas_or_webgl {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Убедись, что `<canvas>` внутри `#root`, имеет WebGL/WebGL2 контекст, не offscreen, не прозрачен и имеет корректный размер."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "visual_canvas_rendered".into(),
            category: AcceptanceCategory::VisualCorrectness,
            title: "Непустой неоднородный рендер на <canvas>".into(),
            essential: auto_req.require_browser_check && wants_canvas_or_webgl,
            status: if wants_canvas_or_webgl {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Проверь рендер-цикл `requestAnimationFrame`, uniform-ы и шейдеры — кадр не должен быть пустым или одноцветным."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "visual_domain_features".into(),
            category: AcceptanceCategory::VisualCorrectness,
            title: if wants_black_hole_scene {
                "Видимые тень горизонта событий, яркий аккреционный диск и линзирование".into()
            } else {
                "Визуальное соответствие сцены задаче пользователя".into()
            },
            essential: auto_req.require_browser_check && wants_black_hole_scene,
            status: if wants_black_hole_scene {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(if wants_black_hole_scene {
                "Увеличь контраст и яркость аккреционного диска (оранжево-белое излучение вокруг чёрной тени `r < r_shadow`), проверь угол наклона камеры и ray-marching/lensing в fragment-шейдере, затем пересборку и повторный `browser_check(inspect)`."
                    .into()
            } else {
                "Проверь визуальный вывод по скриншоту и метрикам.".into()
            }),
        });
        criteria.push(AcceptanceCriterion {
            id: "interactive_controls".into(),
            category: AcceptanceCategory::FunctionalCompleteness,
            title: "Работающие интерактивные контролы и камера (перерисовывают <canvas>)".into(),
            essential: auto_req.require_browser_check && wants_controls,
            status: if wants_controls {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Свяжи слайдеры/камеру напрямую с uniforms рендера `<canvas>`, чтобы менялся не только текст UI, но и сам кадр."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "fps_counter".into(),
            category: AcceptanceCategory::FunctionalCompleteness,
            title: "Отображение FPS и реальная частота кадров".into(),
            essential: auto_req.require_browser_check && wants_fps,
            status: if wants_fps {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some("Добавь живой счётчик `FPS` в UI.".into()),
        });
        criteria.push(AcceptanceCriterion {
            id: "viewport_resize".into(),
            category: AcceptanceCategory::FunctionalCompleteness,
            title: "Корректная перерисовка и отсутствие overflow при изменении размера окна".into(),
            essential: auto_req.require_browser_check && wants_resize,
            status: if wants_resize {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Обрабатывай `resize` / `ResizeObserver`, обновляя `canvas.width/height` и `gl.viewport`."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "scientific_physics_vs_art".into(),
            category: AcceptanceCategory::ScientificEngineering,
            title: "Явное разделение физических приближений и визуальных/художественных эффектов"
                .into(),
            essential: wants_physics_vs_art,
            status: if wants_physics_vs_art {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Добавь явный раздел в UI или `README.md`, разделяющий физические приближения (например, метрика Шварцшильда / ISCO / доплеровское усиление) и художественные эффекты (glow, шум, стилизация)."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "independent_review".into(),
            category: AcceptanceCategory::UserRequirements,
            title: "Независимая проверка результата вторым агентом (reviewer)".into(),
            essential: auto_req.require_independent_review,
            status: if auto_req.require_independent_review {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "Вызови `delegate_subtasks` с `role: \"reviewer\"`, `policy: \"read_only\"`."
                    .into(),
            ),
        });
        criteria.push(AcceptanceCriterion {
            id: "deliver_open_browser".into(),
            category: AcceptanceCategory::UserRequirements,
            title: "Готовое приложение открыто пользователю в браузере".into(),
            essential: auto_req.require_open_browser,
            status: if auto_req.require_open_browser {
                CriterionStatus::Unverified
            } else {
                CriterionStatus::NotApplicable
            },
            evidence: None,
            remediation_hint: Some(
                "После успешной проверки вызови `browser_check(action=\"open_in_browser\", url=\"...\")`."
                    .into(),
            ),
        });

        Self {
            criteria,
            wants_black_hole_scene,
            wants_controls,
            wants_fps,
            wants_resize,
            wants_physics_vs_art,
            wants_canvas_or_webgl,
        }
    }

    fn set_status(&mut self, id: &str, status: CriterionStatus, evidence: impl Into<String>) {
        if let Some(c) = self.criteria.iter_mut().find(|c| c.id == id) {
            if c.status == CriterionStatus::NotApplicable && !c.essential {
                return;
            }
            c.status = status;
            c.evidence = Some(evidence.into());
        }
    }

    pub fn on_code_edited(&mut self) {
        for c in &mut self.criteria {
            if c.status != CriterionStatus::NotApplicable {
                c.status = CriterionStatus::Unverified;
            }
        }
    }

    pub fn on_build_result(&mut self, ok: bool, detail: &str) {
        self.set_status(
            "build_success",
            if ok {
                CriterionStatus::Passed
            } else {
                CriterionStatus::Failed
            },
            detail.to_string(),
        );
    }

    pub fn on_browser_report(
        &mut self,
        report: &BrowserInspectReport,
        multimodal: Option<&MultimodalReviewVerdict>,
        guard: &WorkspaceGuard,
    ) {
        let blocking_net = report
            .network_errors
            .iter()
            .filter(|e| !e.contains("/favicon.ico"))
            .count();
        let runtime_ok =
            report.js_errors.is_empty() && report.console_errors.is_empty() && blocking_net == 0;
        self.set_status(
            "runtime_no_errors",
            if runtime_ok {
                CriterionStatus::Passed
            } else {
                CriterionStatus::Failed
            },
            format!(
                "js_errors={}, console_errors={}, blocking_net={blocking_net}",
                report.js_errors.len(),
                report.console_errors.len()
            ),
        );

        if self.wants_canvas_or_webgl {
            let cdiag = report.canvas_diagnostics.as_ref();
            let canvas_ok = report.canvas_count > 0
                && report.webgl_version.is_some()
                && cdiag
                    .is_none_or(|d| !d.offscreen && !d.transparent_or_hidden && !d.incorrect_size);
            self.set_status(
                "webgl_canvas_active",
                if canvas_ok {
                    CriterionStatus::Passed
                } else {
                    CriterionStatus::Failed
                },
                format!(
                    "canvas_count={}, webgl={}",
                    report.canvas_count,
                    report.webgl_version.as_deref().unwrap_or("none")
                ),
            );

            let rendered_ok = match cdiag {
                Some(d) => !d.looks_blank && !d.uniform_color,
                None => report.pixel_stats.as_ref().is_some_and(|p| !p.looks_blank),
            };
            let render_ev = match cdiag {
                Some(d) => format!(
                    "mean={:.1}, p99={:.1}, grad={:.2}, dark_valid={}, uniform={}",
                    d.mean_luma,
                    d.p99_luma,
                    d.spatial_gradient_mean,
                    d.dark_scene_valid,
                    d.uniform_color
                ),
                None => "pixel_stats fallback".into(),
            };
            self.set_status(
                "visual_canvas_rendered",
                if rendered_ok {
                    CriterionStatus::Passed
                } else {
                    CriterionStatus::Failed
                },
                render_ev,
            );
        }

        if self.wants_black_hole_scene {
            let clipped_white = report
                .canvas_diagnostics
                .as_ref()
                .map(|d| d.clipped_white_pct)
                .unwrap_or(0.0);
            let overexposed = clipped_white > 6.0;
            let pixel_ok = !overexposed
                && report.canvas_diagnostics.as_ref().is_some_and(|d| {
                    let dark_core = d.center_dark_pct >= 25.0 || d.center_mean_luma <= 45.0;
                    let bright_ring =
                        d.inner_ring_bright_pct >= 0.4 || d.center_to_ring_contrast >= 45.0;
                    let warm_or_hot = d.warm_pct >= 0.3 || d.inner_ring_p95_luma >= 120.0;
                    dark_core && bright_ring && warm_or_hot
                });
            let (status, ev) = if overexposed {
                (
                    CriterionStatus::Failed,
                    format!(
                        "Сильный пересвет/«белый бублик» вокруг тени (clipped_white_pct={clipped_white:.1}% > 6%). Примени Reinhard/ACES tone mapping и сделай фотонное кольцо тонким и контрастным."
                    ),
                )
            } else {
                match multimodal {
                    Some(v) if v.source.starts_with("vision_model:") => {
                        if v.passed && (pixel_ok || report.canvas_diagnostics.is_none()) {
                            (
                                CriterionStatus::Passed,
                                format!("{}: {}", v.source, v.summary_ru),
                            )
                        } else if !v.passed {
                            (
                                CriterionStatus::Failed,
                                format!(
                                    "{}: {} (missing={:?})",
                                    v.source, v.summary_ru, v.missing_elements
                                ),
                            )
                        } else {
                            (
                                CriterionStatus::Failed,
                                format!(
                                    "VLM pass, но радиальные метрики <canvas> слабые (нет контраста тени/диска): {}",
                                    v.summary_ru
                                ),
                            )
                        }
                    }
                    _ => {
                        if pixel_ok {
                            (
                                CriterionStatus::Passed,
                                "Подтверждено радиальными метриками <canvas> (тёмный центр + яркое контрастное кольцо)".into(),
                            )
                        } else {
                            let d_txt = report
                                .canvas_diagnostics
                                .as_ref()
                                .map(|d| {
                                    format!(
                                        "center_dark={:.1}%, center_luma={:.1}, ring_bright={:.1}%, ring_p95={:.1}, warm={:.1}%, contrast={:.1}",
                                        d.center_dark_pct,
                                        d.center_mean_luma,
                                        d.inner_ring_bright_pct,
                                        d.inner_ring_p95_luma,
                                        d.warm_pct,
                                        d.center_to_ring_contrast
                                    )
                                })
                                .unwrap_or_else(|| "нет canvas_diagnostics".into());
                            (
                                CriterionStatus::Failed,
                                format!(
                                    "Не видна чёткая пара тень + яркий аккреционный диск ({d_txt})"
                                ),
                            )
                        }
                    }
                }
            };
            self.set_status("visual_domain_features", status, ev);
        }

        if self.wants_controls {
            let cdiag = report.canvas_diagnostics.as_ref();
            let drag_val = cdiag
                .and_then(|d| d.canvas_drag_diff_pct)
                .or(report.drag_diff_pct)
                .unwrap_or(0.0);
            let wheel_val = cdiag
                .and_then(|d| d.canvas_wheel_diff_pct)
                .or(report.wheel_diff_pct)
                .unwrap_or(0.0);
            let ui_only = cdiag.is_some_and(|d| d.ui_only_activity_detected);
            let ctrl_ok =
                report.controls_found > 0 && (drag_val > 0.1 || wheel_val > 0.1) && !ui_only;
            self.set_status(
                "interactive_controls",
                if ctrl_ok {
                    CriterionStatus::Passed
                } else {
                    CriterionStatus::Failed
                },
                format!(
                    "controls={}, canvas_drag={drag_val:.2}%, canvas_wheel={wheel_val:.2}%, ui_only={ui_only}",
                    report.controls_found
                ),
            );
        }

        if self.wants_fps {
            let has_fps = report.body_text_sample.to_ascii_lowercase().contains("fps");
            let fps_val = report.fps_measured.unwrap_or(0.0);
            let min_fps = if report.webgl_version.is_some() {
                24.0
            } else {
                5.0
            };
            let fps_ok = has_fps && fps_val >= min_fps;
            if !fps_ok && let Some(c) = self.criteria.iter_mut().find(|c| c.id == "fps_counter") {
                c.remediation_hint = Some(if !has_fps {
                    "Добавь живой счётчик `FPS` в UI.".into()
                } else {
                    format!(
                        "Низкая производительность WebGL ({fps_val:.1} FPS < {min_fps:.0} FPS): оптимизируй шейдер — ограничь `devicePixelRatio` до `Math.min(dpr, 1.5)`, сократи число шагов raymarching (<= 48–64 с адаптивным шагом `dt` и аналитическим пересечением плоскости диска `y=0`), вынеси/упрости `fbm` до 2–3 октав только при пересечении диска, пересобери и повтори `browser_check(inspect)`."
                    )
                });
            }
            self.set_status(
                "fps_counter",
                if fps_ok {
                    CriterionStatus::Passed
                } else {
                    CriterionStatus::Failed
                },
                format!("has_fps_text={has_fps}, fps={fps_val:.1} (min={min_fps:.0})"),
            );
        }

        if self.wants_resize {
            let ok = !report.resize_checks.is_empty()
                && report.resize_checks.iter().all(|rc| {
                    !rc.horizontal_overflow
                        && rc.canvas_width >= 200.0
                        && rc.canvas_height >= 150.0
                        && rc.canvas_looks_blank != Some(true)
                });
            self.set_status(
                "viewport_resize",
                if ok {
                    CriterionStatus::Passed
                } else {
                    CriterionStatus::Failed
                },
                format!("resize_checks={}", report.resize_checks.len()),
            );
        }

        if self.wants_physics_vs_art {
            let (found, ev) = check_physics_vs_art_separation(guard, &report.body_text_sample);
            self.set_status(
                "scientific_physics_vs_art",
                if found {
                    CriterionStatus::Passed
                } else {
                    CriterionStatus::Failed
                },
                ev,
            );
        }
    }

    pub fn on_review_result(&mut self, passed: bool, detail: &str) {
        self.set_status(
            "independent_review",
            if passed {
                CriterionStatus::Passed
            } else {
                CriterionStatus::Failed
            },
            detail.to_string(),
        );
    }

    pub fn on_browser_opened(&mut self, url: &str) {
        self.set_status(
            "deliver_open_browser",
            CriterionStatus::Passed,
            format!("Открыто пользователю: {url}"),
        );
    }

    pub fn report(&self) -> AcceptanceCriteriaReport {
        let mut failed_essential = Vec::new();
        let mut unverified_essential = Vec::new();
        for c in &self.criteria {
            if !c.essential {
                continue;
            }
            match c.status {
                CriterionStatus::Failed => failed_essential.push(c.id.clone()),
                CriterionStatus::Unverified => unverified_essential.push(c.id.clone()),
                CriterionStatus::Passed | CriterionStatus::NotApplicable => {}
            }
        }
        let all_essential_passed = failed_essential.is_empty() && unverified_essential.is_empty();
        AcceptanceCriteriaReport {
            criteria: self.criteria.clone(),
            all_essential_passed,
            failed_essential,
            unverified_essential,
        }
    }

    pub fn failed_criteria_for_diagnosis(&self) -> Vec<&AcceptanceCriterion> {
        self.criteria
            .iter()
            .filter(|c| c.essential && c.status == CriterionStatus::Failed)
            .collect()
    }
}

fn check_physics_vs_art_separation(guard: &WorkspaceGuard, body_text: &str) -> (bool, String) {
    let mut combined = body_text.to_lowercase();
    for rel in [
        "README.md",
        "readme.md",
        "app/README.md",
        "src/App.jsx",
        "src/App.tsx",
        "app/src/App.jsx",
        "app/src/App.tsx",
    ] {
        if let Ok(text) = fs::read_to_string(guard.root().join(rel)) {
            combined.push('\n');
            combined.push_str(&text.to_lowercase().chars().take(8000).collect::<String>());
        }
    }
    let has_phys = [
        "физическ",
        "приближен",
        "шварцшильд",
        "physical",
        "approximation",
        "schwarzschild",
    ]
    .iter()
    .any(|kw| combined.contains(kw));
    let has_art = [
        "визуальн",
        "художеств",
        "эффект",
        "visual effect",
        "artistic",
        "stylized",
    ]
    .iter()
    .any(|kw| combined.contains(kw));
    if has_phys && has_art {
        (
            true,
            "Обнаружено явное разделение физических приближений и визуальных эффектов в UI/документации".into(),
        )
    } else {
        (
            false,
            format!(
                "Не найдены оба раздела (has_physics={has_phys}, has_visual_effects={has_art})"
            ),
        )
    }
}
