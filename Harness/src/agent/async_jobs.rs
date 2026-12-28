//! Event-driven менеджер фоновых операций и таймеров (`BackgroundJobManager`).
//! - Не использует polling-циклы модели: пробуждение через `tokio::sync::Notify`.
//! - Сохраняет состояние в `<state_dir>/async-jobs.json`, дедуплицирует по `idempotency_key`
//!   и детектирует зависшие PID после перезапуска.
//! - Исполняет внешние команды строго после `WorkspaceGuard::validate_command` и OS-песочницы.

use super::observability::now_epoch_ms;
use super::policy::{ExecPolicy, IsolationLevel, SandboxMode, WorkspaceGuard};
use super::sandbox::{
    PreparedLandlockRules, SandboxBackendKind, probe_sandbox, resolve_sandbox_for_command,
    wrap_with_bwrap,
};
use crate::network::Cancel;
use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncJobKind {
    Command,
    Timer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AsyncJobStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl AsyncJobStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsyncJobRecord {
    pub job_id: String,
    pub idempotency_key: String,
    pub kind: AsyncJobKind,
    pub command: String,
    pub status: AsyncJobStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default)]
    pub stdout_tail: String,
    #[serde(default)]
    pub stderr_tail: String,
    pub isolation_level: IsolationLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Default)]
struct ManagerState {
    jobs: BTreeMap<String, AsyncJobRecord>,
    by_idempotency: HashMap<String, String>,
    notifiers: HashMap<String, Arc<Notify>>,
    cancels: HashMap<String, Cancel>,
}

/// Управляет фоновыми сборками, тестами и таймерами сevent-driven уведомлением без циклов опроса.
#[derive(Clone)]
pub struct BackgroundJobManager {
    state_dir: Option<PathBuf>,
    max_concurrent: usize,
    inner: Arc<Mutex<ManagerState>>,
}

impl BackgroundJobManager {
    pub fn new(state_dir: Option<PathBuf>, max_concurrent: usize) -> Self {
        let mut st = ManagerState::default();
        if let Some(dir) = state_dir.as_deref() {
            let loaded = load_and_reconcile_persisted(dir);
            for rec in loaded {
                st.by_idempotency
                    .insert(rec.idempotency_key.clone(), rec.job_id.clone());
                st.jobs.insert(rec.job_id.clone(), rec);
            }
        }
        Self {
            state_dir,
            max_concurrent: max_concurrent.clamp(1, 32),
            inner: Arc::new(Mutex::new(st)),
        }
    }

    pub fn load_persisted(state_dir: &Path) -> Vec<AsyncJobRecord> {
        load_and_reconcile_persisted(state_dir)
    }

    fn persist_locked(&self, st: &ManagerState) {
        if let Some(dir) = self.state_dir.as_deref() {
            let _ = fs::create_dir_all(dir);
            let list: Vec<&AsyncJobRecord> = st.jobs.values().collect();
            let _ = storage::save_json(&dir.join("async-jobs.json"), &list);
        }
    }

    pub fn list_jobs(&self) -> Vec<AsyncJobRecord> {
        let mut st = self.inner.lock().unwrap();
        let mut dirty = false;
        for rec in st.jobs.values_mut() {
            if rec.status == AsyncJobStatus::Running
                && rec.kind == AsyncJobKind::Command
                && let Some(pid) = rec.pid
                && !crate::platform::process_alive(pid)
            {
                rec.status = AsyncJobStatus::Failed;
                rec.finished_at_ms = Some(now_epoch_ms());
                rec.note = Some("Процесс завершился вне активной сессии".into());
                dirty = true;
            }
        }
        if dirty {
            self.persist_locked(&st);
        }
        st.jobs.values().cloned().collect()
    }

    pub fn get_job(&self, job_id: &str) -> Option<AsyncJobRecord> {
        let st = self.inner.lock().unwrap();
        st.jobs.get(job_id).cloned()
    }

    /// Запускает фоновую команду под OS-sandbox с идемпотентностью по `idempotency_key`.
    pub fn start_command_job(
        &self,
        guard: &WorkspaceGuard,
        program: &str,
        args: &[String],
        sandbox_mode: SandboxMode,
        exec_policy: ExecPolicy,
        idempotency_key: Option<&str>,
    ) -> Result<(AsyncJobRecord, bool)> {
        if exec_policy == ExecPolicy::Disabled {
            bail!("Политика exec_policy=disabled запрещает фоновые команды");
        }
        let validated = guard.validate_command(program, args)?;
        if exec_policy == ExecPolicy::SafeInspectOnly
            && validated.class == super::policy::CommandClass::UserCodeExecution
        {
            bail!(
                "Политика exec_policy=safe_inspect_only запрещает запуск кода проекта в фоне ({} {})",
                validated.program,
                validated.raw_args.join(" ")
            );
        }
        let cmdline = if validated.args.is_empty() {
            validated.program.clone()
        } else {
            format!("{} {}", validated.program, validated.args.join(" "))
        };
        let key = idempotency_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("cmd:{}:{}", cmdline, uuid::Uuid::new_v4()));

        {
            let st = self.inner.lock().unwrap();
            if let Some(existing_id) = st.by_idempotency.get(&key)
                && let Some(rec) = st.jobs.get(existing_id)
            {
                return Ok((rec.clone(), true));
            }
            let running = st
                .jobs
                .values()
                .filter(|r| r.status == AsyncJobStatus::Running)
                .count();
            if running >= self.max_concurrent {
                bail!(
                    "Достигнут лимит активных фоновых задач ({} / {}). Дождитесь завершения или отмените существующую.",
                    running,
                    self.max_concurrent
                );
            }
        }

        let caps = probe_sandbox();
        let (backend_kind, isolation) =
            resolve_sandbox_for_command(sandbox_mode, exec_policy, &caps)?;
        let (launch_prog, launch_args, landlock) = match backend_kind {
            SandboxBackendKind::Bubblewrap => {
                let bwrap = caps
                    .bwrap_path
                    .as_deref()
                    .ok_or_else(|| anyhow::anyhow!("bwrap выбран, но путь не найден"))?;
                let (p, a) =
                    wrap_with_bwrap(bwrap, guard.root(), &validated.program, &validated.args);
                (p, a, None)
            }
            SandboxBackendKind::Landlock => (
                validated.program.clone(),
                validated.args.clone(),
                Some(Arc::new(PreparedLandlockRules::for_workspace(
                    guard.root(),
                    true,
                ))),
            ),
            SandboxBackendKind::None => (validated.program.clone(), validated.args.clone(), None),
        };

        let mut cmd = Command::new(&launch_prog);
        cmd.args(&launch_args)
            .current_dir(guard.root())
            .env_clear()
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .env("PYTHONNOUSERSITE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in [
            "PATH",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "TERM",
            "LANG",
            "LC_ALL",
        ] {
            if let Some(val) = std::env::var_os(var) {
                cmd.env(var, val);
            }
        }
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let _ = crate::platform::set_parent_death_signal();
                if let Some(ref ll) = landlock {
                    ll.apply_in_child()?;
                }
                Ok(())
            });
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Не удалось запустить фоновую команду «{launch_prog}»"))?;
        let pid = child.id();
        let job_id = format!("job-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let notify = Arc::new(Notify::new());
        let job_cancel = Cancel::default();
        let rec = AsyncJobRecord {
            job_id: job_id.clone(),
            idempotency_key: key.clone(),
            kind: AsyncJobKind::Command,
            command: cmdline,
            status: AsyncJobStatus::Running,
            exit_code: None,
            started_at_ms: now_epoch_ms(),
            finished_at_ms: None,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            isolation_level: isolation,
            pid: Some(pid),
            note: None,
        };
        {
            let mut st = self.inner.lock().unwrap();
            st.by_idempotency.insert(key, job_id.clone());
            st.jobs.insert(job_id.clone(), rec.clone());
            st.notifiers.insert(job_id.clone(), notify.clone());
            st.cancels.insert(job_id.clone(), job_cancel.clone());
            self.persist_locked(&st);
        }

        let inner = self.inner.clone();
        let state_dir = self.state_dir.clone();
        let jid = job_id.clone();
        std::thread::Builder::new()
            .name(format!("kaic-job-{job_id}"))
            .spawn(move || {
                let mut stdout_pipe = child.stdout.take();
                let mut stderr_pipe = child.stderr.take();
                let out_reader = std::thread::spawn(move || read_bounded_pipe(stdout_pipe.take()));
                let err_reader = std::thread::spawn(move || read_bounded_pipe(stderr_pipe.take()));

                // Блокируемся на системном wait() без polling-цикла; при cancel_job группа процессов получает SIGTERM/SIGKILL.
                let status = child.wait().ok();
                let out_str = out_reader.join().unwrap_or_default();
                let err_str = err_reader.join().unwrap_or_default();

                {
                    let mut st = inner.lock().unwrap();
                    if let Some(entry) = st.jobs.get_mut(&jid) {
                        entry.finished_at_ms = Some(now_epoch_ms());
                        entry.stdout_tail = tail_chars(&out_str, 4096);
                        entry.stderr_tail = tail_chars(&err_str, 4096);
                        if job_cancel.is_cancelled() {
                            entry.status = AsyncJobStatus::Cancelled;
                            entry.exit_code = Some(-1);
                        } else if let Some(es) = status {
                            entry.exit_code = es.code();
                            entry.status = if es.success() {
                                AsyncJobStatus::Completed
                            } else {
                                AsyncJobStatus::Failed
                            };
                        } else {
                            entry.status = AsyncJobStatus::Failed;
                            entry.exit_code = Some(-1);
                        }
                    }
                    if let Some(dir) = state_dir.as_deref() {
                        let _ = fs::create_dir_all(dir);
                        let list: Vec<&AsyncJobRecord> = st.jobs.values().collect();
                        let _ = storage::save_json(&dir.join("async-jobs.json"), &list);
                    }
                }
                notify.notify_waiters();
            })?;

        Ok((rec, false))
    }

    /// Запускает event-driven таймер (без активного опроса модели) с идемпотентностью.
    pub fn start_timer_job(
        &self,
        duration_ms: u64,
        label: &str,
        idempotency_key: Option<&str>,
    ) -> Result<(AsyncJobRecord, bool)> {
        let clamped_ms = duration_ms.clamp(10, 600_000);
        let key = idempotency_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("timer:{label}:{}", uuid::Uuid::new_v4()));

        {
            let st = self.inner.lock().unwrap();
            if let Some(existing_id) = st.by_idempotency.get(&key)
                && let Some(rec) = st.jobs.get(existing_id)
            {
                return Ok((rec.clone(), true));
            }
        }

        let job_id = format!("tmr-{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        let notify = Arc::new(Notify::new());
        let job_cancel = Cancel::default();
        let rec = AsyncJobRecord {
            job_id: job_id.clone(),
            idempotency_key: key.clone(),
            kind: AsyncJobKind::Timer,
            command: format!("timer({clamped_ms}ms): {label}"),
            status: AsyncJobStatus::Running,
            exit_code: None,
            started_at_ms: now_epoch_ms(),
            finished_at_ms: None,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            isolation_level: IsolationLevel::NoneUserPrivileges,
            pid: None,
            note: None,
        };
        {
            let mut st = self.inner.lock().unwrap();
            st.by_idempotency.insert(key, job_id.clone());
            st.jobs.insert(job_id.clone(), rec.clone());
            st.notifiers.insert(job_id.clone(), notify.clone());
            st.cancels.insert(job_id.clone(), job_cancel.clone());
            self.persist_locked(&st);
        }

        let inner = self.inner.clone();
        let state_dir = self.state_dir.clone();
        let jid = job_id.clone();
        let label_owned = label.to_string();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(clamped_ms)) => {}
                _ = job_cancel.cancelled() => {}
            }
            {
                let mut st = inner.lock().unwrap();
                if let Some(entry) = st.jobs.get_mut(&jid) {
                    entry.finished_at_ms = Some(now_epoch_ms());
                    if job_cancel.is_cancelled() {
                        entry.status = AsyncJobStatus::Cancelled;
                    } else {
                        entry.status = AsyncJobStatus::Completed;
                        entry.exit_code = Some(0);
                        entry.stdout_tail =
                            format!("Таймер «{label_owned}» ({clamped_ms} мс) сработал.");
                    }
                }
                if let Some(dir) = state_dir.as_deref() {
                    let _ = fs::create_dir_all(dir);
                    let list: Vec<&AsyncJobRecord> = st.jobs.values().collect();
                    let _ = storage::save_json(&dir.join("async-jobs.json"), &list);
                }
            }
            notify.notify_waiters();
        });

        Ok((rec, false))
    }

    /// Event-driven ожидание завершения задачи через `tokio::sync::Notify` (0 CPU в ожидании).
    pub async fn wait_job(
        &self,
        job_id: &str,
        timeout_ms: u64,
        cancel: &Cancel,
    ) -> Result<AsyncJobRecord> {
        let notify = {
            let st = self.inner.lock().unwrap();
            let rec = st
                .jobs
                .get(job_id)
                .with_context(|| format!("Фоновая задача «{job_id}» не найдена"))?;
            if rec.status.is_terminal() {
                return Ok(rec.clone());
            }
            st.notifiers
                .get(job_id)
                .cloned()
                .unwrap_or_else(|| Arc::new(Notify::new()))
        };

        let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms.clamp(50, 300_000)));
        tokio::pin!(deadline);
        loop {
            // Регистрируем ожидание ДО проверки состояния, иначе notify_waiters()
            // между проверкой и poll() будет потерян и wait повиснет до таймаута.
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let st = self.inner.lock().unwrap();
                if let Some(rec) = st.jobs.get(job_id)
                    && rec.status.is_terminal()
                {
                    return Ok(rec.clone());
                }
            }
            tokio::select! {
                _ = &mut notified => {}
                _ = &mut deadline => {
                    let st = self.inner.lock().unwrap();
                    let mut rec = st
                        .jobs
                        .get(job_id)
                        .cloned()
                        .with_context(|| format!("Фоновая задача «{job_id}» исчезла"))?;
                    if !rec.status.is_terminal() {
                        rec.note = Some(format!("Задача ещё выполняется по истечении ожидания {timeout_ms} мс"));
                    }
                    return Ok(rec);
                }
                _ = cancel.cancelled() => {
                    bail!("Ожидание фоновой задачи «{job_id}» отменено пользователем");
                }
            }
        }
    }

    pub fn cancel_job(&self, job_id: &str) -> Result<AsyncJobRecord> {
        let (pid_opt, notify_opt, cancel_opt) = {
            let st = self.inner.lock().unwrap();
            let rec = st
                .jobs
                .get(job_id)
                .with_context(|| format!("Фоновая задача «{job_id}» не найдена"))?;
            (
                rec.pid,
                st.notifiers.get(job_id).cloned(),
                st.cancels.get(job_id).cloned(),
            )
        };
        if let Some(c) = cancel_opt {
            c.cancel();
        }
        if let Some(pid) = pid_opt {
            terminate_pgid(pid);
        }
        let mut st = self.inner.lock().unwrap();
        let rec = st
            .jobs
            .get_mut(job_id)
            .with_context(|| format!("Фоновая задача «{job_id}» не найдена"))?;
        if !rec.status.is_terminal() {
            rec.status = AsyncJobStatus::Cancelled;
            rec.finished_at_ms = Some(now_epoch_ms());
            rec.exit_code = Some(-1);
        }
        let out = rec.clone();
        self.persist_locked(&st);
        if let Some(n) = notify_opt {
            n.notify_waiters();
        }
        Ok(out)
    }
}

fn load_and_reconcile_persisted(state_dir: &Path) -> Vec<AsyncJobRecord> {
    let p = state_dir.join("async-jobs.json");
    let mut list: Vec<AsyncJobRecord> = storage::load_json(&p).unwrap_or_default();
    let mut changed = false;
    for rec in &mut list {
        if rec.status == AsyncJobStatus::Running {
            let alive = rec.pid.is_some_and(crate::platform::process_alive);
            if !alive || rec.kind == AsyncJobKind::Timer {
                rec.status = AsyncJobStatus::Failed;
                rec.finished_at_ms = Some(now_epoch_ms());
                rec.note = Some("Прервано перезапуском до завершения".into());
                changed = true;
            }
        }
    }
    if changed {
        let _ = storage::save_json(&p, &list);
    }
    list
}

fn read_bounded_pipe<R: Read>(pipe: Option<R>) -> String {
    const MAX_KEPT: usize = 64 * 1024;
    let Some(mut r) = pipe else {
        return String::new();
    };
    // Полностью вычитываем pipe до EOF, сохраняя только последние MAX_KEPT байт:
    // остановка чтения после лимита заблокировала бы дочерний процесс на записи.
    let mut kept = Vec::with_capacity(4096);
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if n >= MAX_KEPT {
                    kept.clear();
                    kept.extend_from_slice(&buf[n - MAX_KEPT..n]);
                } else {
                    kept.extend_from_slice(&buf[..n]);
                    if kept.len() > MAX_KEPT {
                        let excess = kept.len() - MAX_KEPT;
                        kept.drain(..excess);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let cnt = s.chars().count();
    if cnt <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(cnt - max_chars).collect()
    }
}

fn terminate_pgid(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        let pgid = -(pid as libc::pid_t);
        libc::kill(pgid, libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(20));
        libc::kill(pgid, libc::SIGKILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn event_driven_command_timer_idempotency_and_cancel_work() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let state = dir.path().join("state");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("bg_ok.py"),
            "import time\ntime.sleep(0.08)\nprint('BG_OK')\n",
        )
        .unwrap();
        fs::write(ws.join("bg_sleep.py"), "import time\ntime.sleep(30)\n").unwrap();
        let guard = WorkspaceGuard::new(&ws).unwrap();
        let mgr = BackgroundJobManager::new(Some(state.clone()), 4);

        // 1. Запускаем фоновую команду, idempotency_key защищает от дублирования
        let (job1, dedup1) = mgr
            .start_command_job(
                &guard,
                "python3",
                &["bg_ok.py".into()],
                SandboxMode::Auto,
                ExecPolicy::AllowWorkspaceBuilds,
                Some("build-step-1"),
            )
            .unwrap();
        assert!(!dedup1);
        let (job1_dup, dedup2) = mgr
            .start_command_job(
                &guard,
                "python3",
                &["bg_ok.py".into()],
                SandboxMode::Auto,
                ExecPolicy::AllowWorkspaceBuilds,
                Some("build-step-1"),
            )
            .unwrap();
        assert!(dedup2);
        assert_eq!(job1.job_id, job1_dup.job_id);

        // 2. Пока команда работает, запускаем независимый таймер и оба ждём event-driven через Notify
        let (tmr, _) = mgr.start_timer_job(60, "tick", Some("t1")).unwrap();
        let cancel = Cancel::default();
        let (res_cmd, res_tmr) = tokio::join!(
            mgr.wait_job(&job1.job_id, 5000, &cancel),
            mgr.wait_job(&tmr.job_id, 5000, &cancel)
        );
        let res_cmd = res_cmd.unwrap();
        let res_tmr = res_tmr.unwrap();
        assert_eq!(res_cmd.status, AsyncJobStatus::Completed);
        assert!(res_cmd.stdout_tail.contains("BG_OK"));
        assert_eq!(res_tmr.status, AsyncJobStatus::Completed);

        // 3. Проверка перезапуска: создаём новый менеджер с того же каталога состояния — ключ сохраняется
        let mgr_reloaded = BackgroundJobManager::new(Some(state.clone()), 4);
        let (reused, was_dup) = mgr_reloaded
            .start_command_job(
                &guard,
                "python3",
                &["bg_ok.py".into()],
                SandboxMode::Auto,
                ExecPolicy::AllowWorkspaceBuilds,
                Some("build-step-1"),
            )
            .unwrap();
        assert!(was_dup);
        assert_eq!(reused.job_id, job1.job_id);
        assert_eq!(reused.status, AsyncJobStatus::Completed);

        // 4. Отмена длинного фонового процесса убивает группу процессов
        let (long_job, _) = mgr
            .start_command_job(
                &guard,
                "python3",
                &["bg_sleep.py".into()],
                SandboxMode::Disabled,
                ExecPolicy::AllowWorkspaceBuilds,
                None,
            )
            .unwrap();
        let cancelled = mgr.cancel_job(&long_job.job_id).unwrap();
        assert_eq!(cancelled.status, AsyncJobStatus::Cancelled);
    }

    #[tokio::test]
    async fn background_job_drains_output_larger_than_pipe_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        let state = dir.path().join("state");
        fs::create_dir_all(&ws).unwrap();
        fs::write(
            ws.join("bg_big.py"),
            "import sys\nsys.stdout.write('A' * 200000)\nsys.stdout.write('END_MARK')\n",
        )
        .unwrap();
        let guard = WorkspaceGuard::new(&ws).unwrap();
        let mgr = BackgroundJobManager::new(Some(state), 4);
        let (job, _) = mgr
            .start_command_job(
                &guard,
                "python3",
                &["bg_big.py".into()],
                SandboxMode::Auto,
                ExecPolicy::AllowWorkspaceBuilds,
                Some("big-output"),
            )
            .unwrap();
        let done = tokio::time::timeout(
            Duration::from_secs(6),
            mgr.wait_job(&job.job_id, 5000, &Cancel::default()),
        )
        .await
        .expect("job with large stdout must not deadlock")
        .unwrap();
        assert_eq!(done.status, AsyncJobStatus::Completed);
        assert_eq!(done.exit_code, Some(0));
        assert!(
            done.stdout_tail.ends_with("END_MARK"),
            "tail={:?}",
            done.stdout_tail
        );
    }
}
