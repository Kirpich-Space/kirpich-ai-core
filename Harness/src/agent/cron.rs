//! Постоянный Cron-планировщик KAIC (аналог `hermes cron` + Local-First $0 прогон).
//!
//! Поддерживает стандартные 5-польные cron-выражения (`min hour dom month dow`)
//! и алиасы (`@hourly`, `@daily`, `@weekly`, `@every <N>m`, `@every <N>h`)
//! без внешних зависимостей.

use crate::storage;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const MAX_CRON_JOBS: usize = 64;
const JOBS_FILE: &str = "jobs.json";
const RUNS_FILE: &str = "runs.jsonl";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CronSchedule {
    IntervalSecs(u64),
    Expr {
        minutes: [bool; 60],
        hours: [bool; 24],
        dom: [bool; 32],
        months: [bool; 13],
        dow: [bool; 7],
    },
}

fn parse_cron_field<const N: usize>(
    raw: &str,
    min: usize,
    max: usize,
    wrap_seven: bool,
) -> Result<[bool; N]> {
    let mut out = [false; N];
    let expr = raw.trim();
    if expr.is_empty() {
        bail!("Пустое поле cron-выражения");
    }
    for part in expr.split(',') {
        let part = part.trim();
        let (range_part, step) = if let Some((l, r)) = part.split_once('/') {
            let s: usize = r
                .trim()
                .parse()
                .with_context(|| format!("Некорректный шаг cron: «{part}»"))?;
            if s == 0 {
                bail!("Шаг cron не может быть 0: «{part}»");
            }
            (l.trim(), s)
        } else {
            (part, 1usize)
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a_raw, b_raw)) = range_part.split_once('-') {
            let a: usize = a_raw
                .trim()
                .parse()
                .with_context(|| format!("Некорректное начало диапазона cron: «{part}»"))?;
            let b: usize = b_raw
                .trim()
                .parse()
                .with_context(|| format!("Некорректный конец диапазона cron: «{part}»"))?;
            (a, b)
        } else {
            let v: usize = range_part
                .parse()
                .with_context(|| format!("Некорректное значение cron: «{part}»"))?;
            (v, if part.contains('/') { max } else { v })
        };
        let upper = if wrap_seven { 7 } else { max };
        if start < min || end > upper || start > end {
            bail!("Значение cron вне диапазона {min}..={upper}: «{part}»");
        }
        let mut cur = start;
        while cur <= end {
            let idx = if wrap_seven && cur == 7 { 0 } else { cur };
            if idx < N {
                out[idx] = true;
            }
            cur = cur.saturating_add(step);
        }
    }
    if !out.iter().any(|&v| v) {
        bail!("Поле cron не выбрало ни одного значения: «{raw}»");
    }
    Ok(out)
}

impl CronSchedule {
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim().to_ascii_lowercase();
        match s.as_str() {
            "@hourly" => return Self::parse("0 * * * *"),
            "@daily" | "@midnight" => return Self::parse("0 0 * * *"),
            "@weekly" => return Self::parse("0 0 * * 0"),
            _ => {}
        }
        if let Some(rest) = s.strip_prefix("@every ") {
            let rest = rest.trim();
            if let Some(n_str) = rest.strip_suffix('m') {
                let n: u64 = n_str
                    .trim()
                    .parse()
                    .context("Ожидается число минут после @every")?;
                if n == 0 || n > 10_080 {
                    bail!("Интервал @every должен быть от 1m до 10080m");
                }
                return Ok(Self::IntervalSecs(n * 60));
            }
            if let Some(n_str) = rest.strip_suffix('h') {
                let n: u64 = n_str
                    .trim()
                    .parse()
                    .context("Ожидается число часов после @every")?;
                if n == 0 || n > 168 {
                    bail!("Интервал @every должен быть от 1h до 168h");
                }
                return Ok(Self::IntervalSecs(n * 3600));
            }
            bail!("Неподдерживаемый интервал «{raw}». Используйте @every <N>m или @every <N>h");
        }
        let fields: Vec<&str> = raw.split_whitespace().collect();
        if fields.len() != 5 {
            bail!(
                "Некорректное расписание «{raw}». Ожидается 5 полей (min hour dom month dow) или @hourly/@daily/@weekly/@every <N>m"
            );
        }
        Ok(Self::Expr {
            minutes: parse_cron_field(fields[0], 0, 59, false)?,
            hours: parse_cron_field(fields[1], 0, 23, false)?,
            dom: parse_cron_field(fields[2], 1, 31, false)?,
            months: parse_cron_field(fields[3], 1, 12, false)?,
            dow: parse_cron_field(fields[4], 0, 6, true)?,
        })
    }

    pub fn matches_epoch(&self, epoch_secs: u64) -> bool {
        match self {
            Self::IntervalSecs(interval) => *interval > 0 && epoch_secs.is_multiple_of(*interval),
            Self::Expr {
                minutes,
                hours,
                dom,
                months,
                dow,
            } => {
                let (_y, m, d, h, min, wd) = epoch_to_utc(epoch_secs);
                minutes[min] && hours[h] && dom[d] && months[m] && dow[wd]
            }
        }
    }

    /// Следующий Unix epoch (UTC, с точностью до минуты), строго больший `after_epoch`.
    pub fn next_fire_epoch(&self, after_epoch: u64) -> Option<u64> {
        match self {
            Self::IntervalSecs(interval) => {
                if *interval == 0 {
                    return None;
                }
                let next = ((after_epoch / *interval) + 1).checked_mul(*interval)?;
                Some(next)
            }
            Self::Expr { .. } => {
                let start_min = (after_epoch / 60 + 1) * 60;
                // Сканируем до 2 лет вперёд (~1.05M минут; при поиске шагом по часу/минуте быстро).
                let max_steps = 366 * 2 * 24 * 60u64;
                let mut t = start_min;
                for _ in 0..max_steps {
                    if self.matches_epoch(t) {
                        return Some(t);
                    }
                    t += 60;
                }
                None
            }
        }
    }
}

/// Разложение Unix epoch в UTC `(year, month 1..=12, day 1..=31, hour 0..=23, min 0..=59, dow 0=Sun..=6)`.
/// Алгоритм Howard Hinnant (civil_from_days).
pub fn epoch_to_utc(epoch_secs: u64) -> (i64, usize, usize, usize, usize, usize) {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    let hour = (rem / 3600) as usize;
    let minute = ((rem % 3600) / 60) as usize;
    let dow = ((days + 4).rem_euclid(7)) as usize;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as usize;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as usize;
    let year = y + i64::from(m <= 2);
    (year, m, d, hour, minute, dow)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CronDelivery {
    #[default]
    None,
    File {
        path: PathBuf,
    },
    Webhook {
        url: String,
    },
    GatewayChannel {
        channel_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronJob {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub prompt: String,
    pub workspace: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default = "default_true")]
    pub local_first: bool,
    #[serde(default = "default_true")]
    pub quota_saver: bool,
    #[serde(default)]
    pub delivery: CronDelivery,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    #[serde(default)]
    pub run_count: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CronRunRecord {
    pub job_id: String,
    pub started_at: u64,
    pub finished_at: u64,
    pub ok: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_note: Option<String>,
}

pub fn validate_job_id(raw: &str) -> Result<&str> {
    let s = raw.trim();
    if s.is_empty()
        || s.len() > 48
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("ID cron-задачи должен содержать 1..48 символов [a-zA-Z0-9_-]: «{raw}»");
    }
    Ok(s)
}

pub fn is_job_due(job: &CronJob, now_epoch: u64) -> bool {
    if !job.enabled {
        return false;
    }
    let Ok(sched) = CronSchedule::parse(&job.schedule) else {
        return false;
    };
    let anchor = job.last_run_at.unwrap_or(job.created_at);
    sched
        .next_fire_epoch(anchor)
        .is_some_and(|next| next <= now_epoch)
}

#[derive(Clone, Debug)]
pub struct CronStore {
    dir: PathBuf,
}

impl CronStore {
    pub fn open(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn jobs_path(&self) -> PathBuf {
        self.dir.join(JOBS_FILE)
    }

    fn runs_path(&self) -> PathBuf {
        self.dir.join(RUNS_FILE)
    }

    pub fn list(&self) -> Result<Vec<CronJob>> {
        let p = self.jobs_path();
        if !p.exists() {
            return Ok(Vec::new());
        }
        storage::load_json(&p)
    }

    pub fn get(&self, id: &str) -> Result<Option<CronJob>> {
        Ok(self.list()?.into_iter().find(|j| j.id == id))
    }

    fn save_all(&self, jobs: &[CronJob]) -> Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        storage::save_json(&self.jobs_path(), &jobs)
    }

    pub fn create(&self, mut job: CronJob) -> Result<CronJob> {
        let _ = validate_job_id(&job.id)?;
        let _ = CronSchedule::parse(&job.schedule)?;
        if job.prompt.trim().is_empty() {
            bail!("Prompt cron-задачи не может быть пустым");
        }
        let mut jobs = self.list()?;
        if jobs.iter().any(|j| j.id == job.id) {
            bail!("Cron-задача с id «{}» уже существует", job.id);
        }
        if jobs.len() >= MAX_CRON_JOBS {
            bail!("Достигнут лимит {MAX_CRON_JOBS} cron-задач");
        }
        if job.created_at == 0 {
            job.created_at = storage::epoch_now().unwrap_or_default();
        }
        if job.name.trim().is_empty() {
            job.name = job.id.clone();
        }
        jobs.push(job.clone());
        self.save_all(&jobs)?;
        Ok(job)
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<bool> {
        let mut jobs = self.list()?;
        let Some(job) = jobs.iter_mut().find(|j| j.id == id) else {
            return Ok(false);
        };
        job.enabled = enabled;
        self.save_all(&jobs)?;
        Ok(true)
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        let mut jobs = self.list()?;
        let before = jobs.len();
        jobs.retain(|j| j.id != id);
        if jobs.len() == before {
            return Ok(false);
        }
        self.save_all(&jobs)?;
        Ok(true)
    }

    pub fn due_jobs(&self, now_epoch: u64) -> Result<Vec<CronJob>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|j| is_job_due(j, now_epoch))
            .collect())
    }

    pub fn record_run(&self, record: &CronRunRecord) -> Result<()> {
        let mut jobs = self.list()?;
        if let Some(job) = jobs.iter_mut().find(|j| j.id == record.job_id) {
            job.last_run_at = Some(record.finished_at);
            job.last_status = Some(if record.ok {
                "ok".to_string()
            } else {
                "error".to_string()
            });
            job.run_count = job.run_count.saturating_add(1);
            self.save_all(&jobs)?;
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        let line = serde_json::to_string(record)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(self.runs_path())?;
        writeln!(file, "{line}")?;
        file.sync_all()?;
        Ok(())
    }

    pub fn history(&self, job_id_filter: Option<&str>, limit: usize) -> Result<Vec<CronRunRecord>> {
        let p = self.runs_path();
        if !p.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(p)?;
        let mut items: Vec<CronRunRecord> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<CronRunRecord>(l).ok())
            .filter(|r| job_id_filter.is_none_or(|id| r.job_id == id))
            .collect();
        items.reverse();
        items.truncate(limit.clamp(1, 200));
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_parser_supports_five_fields_aliases_and_leap_year() {
        let daily = CronSchedule::parse("@daily").unwrap();
        // 2028-02-28 23:30:00 UTC -> next daily is 2028-02-29 00:00:00 UTC (leap year!)
        let feb28 = 1_835_393_400u64;
        assert_eq!(epoch_to_utc(feb28), (2028, 2, 28, 23, 30, 1));
        let next = daily.next_fire_epoch(feb28).unwrap();
        assert_eq!(epoch_to_utc(next), (2028, 2, 29, 0, 0, 2));

        let step = CronSchedule::parse("*/15 9-17 * * 1-5").unwrap();
        assert!(!step.matches_epoch(1_835_341_800)); // 2028-02-28 09:10 UTC
        assert!(step.matches_epoch(1_835_342_100)); // 2028-02-28 09:15 UTC
        let after = step.next_fire_epoch(1_835_341_200).unwrap();
        let (_, _, _, h, m, wd) = epoch_to_utc(after);
        assert!((9..=17).contains(&h));
        assert_eq!(m % 15, 0);
        assert!((1..=5).contains(&wd));

        let every = CronSchedule::parse("@every 15m").unwrap();
        assert_eq!(every.next_fire_epoch(100).unwrap(), 900);
        assert!(CronSchedule::parse("61 * * * *").is_err());
        assert!(CronSchedule::parse("@every 0m").is_err());
    }

    #[test]
    fn cron_store_crud_due_and_history_work() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CronStore::open(tmp.path());
        let job = CronJob {
            id: "nightly-check".into(),
            name: "Ночная проверка".into(),
            schedule: "@every 10m".into(),
            prompt: "Проверь cargo test".into(),
            workspace: tmp.path().to_path_buf(),
            provider: None,
            model: None,
            local_first: true,
            quota_saver: true,
            delivery: CronDelivery::None,
            enabled: true,
            created_at: 1000,
            last_run_at: None,
            last_status: None,
            run_count: 0,
        };
        store.create(job).unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(store.due_jobs(1100).unwrap().is_empty());
        assert_eq!(store.due_jobs(1300).unwrap().len(), 1);

        assert!(store.set_enabled("nightly-check", false).unwrap());
        assert!(store.due_jobs(2000).unwrap().is_empty());
        assert!(store.set_enabled("nightly-check", true).unwrap());

        store
            .record_run(&CronRunRecord {
                job_id: "nightly-check".into(),
                started_at: 1300,
                finished_at: 1305,
                ok: true,
                summary: "OK".into(),
                delivery_note: None,
            })
            .unwrap();
        let hist = store.history(Some("nightly-check"), 10).unwrap();
        assert_eq!(hist.len(), 1);
        assert!(hist[0].ok);
        let updated = store.get("nightly-check").unwrap().unwrap();
        assert_eq!(updated.run_count, 1);
        assert_eq!(updated.last_status.as_deref(), Some("ok"));
        assert!(store.remove("nightly-check").unwrap());
        assert!(store.list().unwrap().is_empty());
    }
}
