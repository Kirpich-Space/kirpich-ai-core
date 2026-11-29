//! Ограниченный запуск собственных служебных процессов без shell.
use anyhow::{Context, Result, bail};
use std::{
    io::Read,
    process::{Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};
pub fn capture(command: Command, timeout: Duration, limit: usize) -> Result<(ExitStatus, Vec<u8>)> {
    capture_interruptible(command, timeout, limit, || false)
}

pub(crate) fn capture_interruptible(
    mut command: Command,
    timeout: Duration,
    limit: usize,
    is_cancelled: impl Fn() -> bool,
) -> Result<(ExitStatus, Vec<u8>)> {
    if is_cancelled() {
        bail!("Служебная команда отменена");
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Не удалось запустить локальный валидатор")?;
    let pipe = child.stdout.take().context("Нет stdout валидатора")?;
    let reader = std::thread::spawn(move || {
        let mut b = vec![];
        pipe.take((limit + 1) as u64).read_to_end(&mut b).map(|_| b)
    });
    let start = Instant::now();
    let status = loop {
        let cancelled = is_cancelled();
        if cancelled || start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            if cancelled {
                bail!("Служебная команда отменена");
            }
            bail!("Истёк срок проверки локальным валидатором");
        }
        if let Some(s) = child.try_wait()? {
            break s;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("Чтение результата валидатора прервано"))??;
    if bytes.len() > limit {
        bail!("Ответ валидатора превышает лимит");
    }
    Ok((status, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cancellation_stops_capture_after_spawn() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let checks = Cell::new(0);
        let error = capture_interruptible(command, Duration::from_secs(3), 1024, || {
            checks.set(checks.get() + 1);
            checks.get() > 1
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "Служебная команда отменена");
        assert_eq!(checks.get(), 2);
    }
}
