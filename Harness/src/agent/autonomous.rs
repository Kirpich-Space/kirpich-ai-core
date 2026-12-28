//! Автономный инженерный цикл KAIC:
//! `PLAN → CODE → BUILD → TEST → OBSERVE → REVIEW → FIX → VERIFY → DELIVER`.
//!
//! Управляет фазами, инвалидацией устаревших проверок после любой правки файлов,
//! ограниченным числом автоповторов и строгими критериями перед передачей результата.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomousPhase {
    Plan,
    Code,
    Build,
    Test,
    Observe,
    Review,
    Fix,
    Verify,
    Deliver,
}

impl AutonomousPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plan => "PLAN",
            Self::Code => "CODE",
            Self::Build => "BUILD",
            Self::Test => "TEST",
            Self::Observe => "OBSERVE",
            Self::Review => "REVIEW",
            Self::Fix => "FIX",
            Self::Verify => "VERIFY",
            Self::Deliver => "DELIVER",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhaseTransition {
    pub from: AutonomousPhase,
    pub to: AutonomousPhase,
    pub reason: String,
    pub step: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AutonomousRequirements {
    pub require_browser_check: bool,
    pub require_independent_review: bool,
    pub require_open_browser: bool,
    pub max_fix_cycles: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AutonomousCycleState {
    pub phase: AutonomousPhase,
    pub plan_done: bool,
    pub has_code_edits: bool,
    pub build_ok: bool,
    pub test_ok: bool,
    pub observe_ok: bool,
    pub review_ok: bool,
    pub user_browser_opened: bool,
    pub fix_attempts: usize,
    pub max_fix_cycles: usize,
    pub delivery_nudges: usize,
    pub max_delivery_nudges: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_browser_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_screenshot_path: Option<String>,
    #[serde(default)]
    pub transitions: Vec<PhaseTransition>,
}

impl AutonomousCycleState {
    pub fn new(max_fix_cycles: usize) -> Self {
        let cap = if max_fix_cycles == 0 {
            6
        } else {
            max_fix_cycles
        };
        Self {
            phase: AutonomousPhase::Plan,
            plan_done: false,
            has_code_edits: false,
            build_ok: false,
            test_ok: false,
            observe_ok: false,
            review_ok: false,
            user_browser_opened: false,
            fix_attempts: 0,
            max_fix_cycles: cap,
            delivery_nudges: 0,
            max_delivery_nudges: cap.saturating_add(4),
            last_failure_summary: None,
            last_browser_url: None,
            last_screenshot_path: None,
            transitions: Vec::new(),
        }
    }

    fn transition(&mut self, to: AutonomousPhase, reason: impl Into<String>, step: usize) {
        let from = self.phase;
        if from != to {
            self.phase = to;
            self.transitions.push(PhaseTransition {
                from,
                to,
                reason: reason.into(),
                step,
            });
        }
    }

    pub fn on_plan_updated(&mut self, step: usize) {
        self.plan_done = true;
        if self.phase == AutonomousPhase::Plan {
            self.transition(AutonomousPhase::Code, "план создан/обновлён", step);
        }
    }

    /// Любая запись/правка файла аннулирует старые build/test/observe/review доказательства.
    pub fn on_files_changed(&mut self, changed_files: &[String], step: usize) {
        if changed_files.is_empty() {
            return;
        }
        // Не сбрасываем проверки от служебных скриншотов и логов внутри `.kaic/`.
        let affects_project = changed_files.iter().any(|f| !f.starts_with(".kaic/"));
        if !affects_project {
            return;
        }
        let was_broken = self.phase == AutonomousPhase::Fix;
        self.has_code_edits = true;
        self.build_ok = false;
        self.test_ok = false;
        self.observe_ok = false;
        self.review_ok = false;
        self.user_browser_opened = false;
        if was_broken {
            self.transition(
                AutonomousPhase::Build,
                format!("исправление внесено ({} файл.)", changed_files.len()),
                step,
            );
        } else {
            self.transition(
                AutonomousPhase::Code,
                format!("изменены файлы ({})", changed_files.len()),
                step,
            );
        }
    }

    pub fn on_command_result(
        &mut self,
        is_build: bool,
        is_test: bool,
        ok: bool,
        summary: &str,
        step: usize,
    ) {
        if ok {
            if is_build {
                self.build_ok = true;
                self.last_failure_summary = None;
                self.transition(AutonomousPhase::Test, "сборка прошла", step);
            }
            if is_test {
                self.test_ok = true;
                self.last_failure_summary = None;
                self.transition(AutonomousPhase::Observe, "проверка/тест прошли", step);
            }
            // Если это общая проверка без отдельной классификации, но код уже менялся.
            if !is_build && !is_test && self.has_code_edits {
                self.build_ok = true;
                self.last_failure_summary = None;
            }
        } else {
            if is_build {
                self.build_ok = false;
            }
            if is_test {
                self.test_ok = false;
            }
            self.fix_attempts = self.fix_attempts.saturating_add(1);
            self.last_failure_summary = Some(summary.to_string());
            self.transition(
                AutonomousPhase::Fix,
                format!("сбой проверки: {summary}"),
                step,
            );
        }
    }

    pub fn on_browser_inspect(
        &mut self,
        ok: bool,
        url: Option<&str>,
        screenshot_path: Option<&str>,
        summary: &str,
        step: usize,
    ) {
        if let Some(u) = url {
            self.last_browser_url = Some(u.to_string());
        }
        if let Some(p) = screenshot_path {
            self.last_screenshot_path = Some(p.to_string());
        }
        if ok {
            self.observe_ok = true;
            self.last_failure_summary = None;
            self.transition(
                AutonomousPhase::Review,
                "браузерная проверка и скриншот пройдены",
                step,
            );
        } else {
            self.observe_ok = false;
            self.fix_attempts = self.fix_attempts.saturating_add(1);
            self.last_failure_summary = Some(summary.to_string());
            self.transition(
                AutonomousPhase::Fix,
                format!("дефекты в браузере: {summary}"),
                step,
            );
        }
    }

    pub fn on_review_completed(&mut self, approved: bool, summary: &str, step: usize) {
        if approved {
            self.review_ok = true;
            self.last_failure_summary = None;
            self.transition(AutonomousPhase::Verify, "независимое ревью завершено", step);
        } else {
            self.review_ok = false;
            self.fix_attempts = self.fix_attempts.saturating_add(1);
            self.last_failure_summary = Some(summary.to_string());
            self.transition(
                AutonomousPhase::Fix,
                format!("ревью выявило замечания: {summary}"),
                step,
            );
        }
    }

    pub fn on_user_browser_opened(&mut self, url: &str, step: usize) {
        self.user_browser_opened = true;
        self.last_browser_url = Some(url.to_string());
        self.transition(
            AutonomousPhase::Deliver,
            "открыто в браузере пользователя",
            step,
        );
    }

    pub fn fix_budget_exhausted(&self) -> bool {
        self.fix_attempts >= self.max_fix_cycles
    }

    pub fn can_nudge_delivery(&self) -> bool {
        self.delivery_nudges < self.max_delivery_nudges && !self.fix_budget_exhausted()
    }

    pub fn missing_requirements(&self, req: &AutonomousRequirements) -> Vec<String> {
        let mut missing = Vec::new();
        if !self.has_code_edits {
            missing.push(
                "файлы проекта ещё не созданы/не изменены (создай рабочую папку и код)".into(),
            );
        }
        if !self.build_ok {
            missing.push(
                "сборка проекта не подтверждена успешным `run_check` после последних правок".into(),
            );
        }
        if req.require_browser_check && !self.observe_ok {
            missing.push(
                "не пройдена браузерная проверка `browser_check(action=\"inspect\", ...)` после последних правок (нужны 0 ошибок консоли/JS, непустой рендер, тест управления и resize)"
                    .into(),
            );
        }
        if req.require_independent_review && !self.review_ok {
            missing.push(
                "не выполнена независимая проверка вторым агентом через `delegate_subtasks` с `role: \"reviewer\"` (policy: \"read_only\") после последних правок"
                    .into(),
            );
        }
        if req.require_open_browser && !self.user_browser_opened {
            missing.push(
                "готовая симуляция не открыта пользователю через `browser_check(action=\"open_in_browser\", url=\"...\")` с запущенным локальным сервером"
                    .into(),
            );
        }
        missing
    }

    pub fn build_nudge_message(&mut self, req: &AutonomousRequirements) -> Option<String> {
        let missing = self.missing_requirements(req);
        if missing.is_empty() || !self.can_nudge_delivery() {
            return None;
        }
        self.delivery_nudges += 1;
        let last_err = self
            .last_failure_summary
            .as_deref()
            .map(|e| format!("\nПоследняя зафиксированная ошибка: {e}"))
            .unwrap_or_default();
        Some(format!(
            "[KAIC AUTONOMOUS LOOP · фаза {} · попытка исправления {}/{}]\nНе возвращай незавершённую задачу пользователю. Осталось выполнить:\n- {}{}\nВыполни следующий конкретный шаг через инструменты прямо сейчас.",
            self.phase.label(),
            self.fix_attempts,
            self.max_fix_cycles,
            missing.join("\n- "),
            last_err
        ))
    }

    pub fn render_status_line(&self) -> String {
        format!(
            "фаза={} plan={} code={} build={} test={} observe={} review={} open={} fix={}/{}",
            self.phase.label(),
            ok_mark(self.plan_done),
            ok_mark(self.has_code_edits),
            ok_mark(self.build_ok),
            ok_mark(self.test_ok),
            ok_mark(self.observe_ok),
            ok_mark(self.review_ok),
            ok_mark(self.user_browser_opened),
            self.fix_attempts,
            self.max_fix_cycles,
        )
    }
}

fn ok_mark(v: bool) -> &'static str {
    if v { "✓" } else { "·" }
}

/// Определяет по команде `run_check`, относится ли она к сборке и/или тестированию.
pub fn classify_check_command(program: &str, args: &[String]) -> (bool, bool) {
    let prog = program.trim().to_ascii_lowercase();
    let lower_args: Vec<String> = args.iter().map(|a| a.to_ascii_lowercase()).collect();
    let joined = format!("{prog} {}", lower_args.join(" "));
    // Установка зависимостей, scaffolding и справка не являются сборкой проекта.
    let is_pkg_mgr_non_build = matches!(prog.as_str(), "npm" | "pnpm" | "yarn")
        && lower_args.iter().any(|a| {
            matches!(
                a.as_str(),
                "install"
                    | "i"
                    | "ci"
                    | "add"
                    | "create"
                    | "create-vite"
                    | "help"
                    | "-v"
                    | "--version"
                    | "-g"
            )
        })
        && !lower_args
            .windows(2)
            .any(|w| w[0] == "run" && w[1] == "build");
    let is_non_build = is_pkg_mgr_non_build
        || (prog == "npx" && lower_args.first().is_some_and(|a| a.starts_with("create-")))
        || (prog == "pip" && lower_args.first().is_some_and(|a| a == "install"));

    let is_build = !is_non_build
        && (lower_args
            .windows(2)
            .any(|w| w[0] == "run" && w[1] == "build")
            || (prog == "vite" && lower_args.iter().any(|a| a == "build"))
            || joined.contains("vite build")
            || joined.contains("tsc")
            || joined.contains("cargo check")
            || joined.contains("cargo build")
            || prog == "make"
            || (prog == "cmake" && lower_args.iter().any(|a| a == "--build"))
            || matches!(prog.as_str(), "gcc" | "clang" | "rustc")
            || joined.contains("py_compile"));
    let is_test = !is_non_build
        && (joined.contains("test")
            || joined.contains("pytest")
            || joined.contains("unittest")
            || joined.contains("vitest")
            || joined.contains("jest")
            || joined.contains("lint")
            || joined.contains("check")
            || joined.contains("clippy"));
    (is_build, is_test)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autonomous_cycle_tracks_full_pipeline_and_invalidates_after_edit() {
        let req = AutonomousRequirements {
            require_browser_check: true,
            require_independent_review: true,
            require_open_browser: true,
            max_fix_cycles: 3,
        };
        let mut st = AutonomousCycleState::new(3);
        assert_eq!(st.phase, AutonomousPhase::Plan);
        st.on_plan_updated(1);
        assert_eq!(st.phase, AutonomousPhase::Code);

        st.on_files_changed(&["app/src/App.tsx".into()], 2);
        st.on_command_result(true, false, false, "syntax error", 3);
        assert_eq!(st.phase, AutonomousPhase::Fix);
        assert_eq!(st.fix_attempts, 1);

        st.on_files_changed(&["app/src/App.tsx".into()], 4);
        assert_eq!(st.phase, AutonomousPhase::Build);
        st.on_command_result(true, true, true, "build+test ok", 5);
        assert!(st.build_ok && st.test_ok);

        st.on_browser_inspect(
            true,
            Some("http://127.0.0.1:4173"),
            Some("shot.png"),
            "ok",
            6,
        );
        assert_eq!(st.phase, AutonomousPhase::Review);
        assert!(st.observe_ok);

        // Любая правка после проверки обязана аннулировать прежние доказательства.
        st.on_files_changed(&["app/src/shader.glsl".into()], 7);
        assert!(!st.build_ok);
        assert!(!st.observe_ok);
        assert!(!st.review_ok);
        assert!(!st.missing_requirements(&req).is_empty());

        st.on_command_result(true, true, true, "ok", 8);
        st.on_browser_inspect(true, Some("http://127.0.0.1:4173"), None, "ok", 9);
        st.on_review_completed(true, "approved", 10);
        st.on_user_browser_opened("http://127.0.0.1:4173", 11);
        assert!(st.missing_requirements(&req).is_empty());
        assert_eq!(st.phase, AutonomousPhase::Deliver);
    }

    #[test]
    fn autonomous_cycle_stops_retrying_at_fix_budget() {
        let req = AutonomousRequirements {
            require_browser_check: true,
            require_independent_review: false,
            require_open_browser: false,
            max_fix_cycles: 2,
        };
        let mut st = AutonomousCycleState::new(2);
        st.on_files_changed(&["index.html".into()], 1);
        st.on_command_result(true, false, false, "err 1", 2);
        assert!(st.build_nudge_message(&req).is_some());
        st.on_command_result(true, false, false, "err 2", 3);
        assert!(st.fix_budget_exhausted());
        assert!(st.build_nudge_message(&req).is_none());
    }

    #[test]
    fn classify_check_command_excludes_npm_install_and_scaffolding() {
        assert_eq!(
            classify_check_command("npm", &["install".into(), "vite".into(), "react".into()]),
            (false, false)
        );
        assert_eq!(
            classify_check_command("npm", &["create".into(), "vite".into(), "app".into()]),
            (false, false)
        );
        assert_eq!(
            classify_check_command(
                "npm",
                &[
                    "--prefix".into(),
                    "app".into(),
                    "run".into(),
                    "build".into()
                ]
            ),
            (true, false)
        );
        assert_eq!(
            classify_check_command("npm", &["test".into()]),
            (false, true)
        );
    }
}
