use anyhow::{Context, Result, bail};
use std::{
    env,
    io::Read,
    process::{Command, Stdio},
};

const ENDPOINT: &str = "https://fred.stlouisfed.org/graph/fredgraph.csv";
const MAX_CSV_BYTES: u64 = 2 * 1024 * 1024;

pub(super) async fn report() -> Result<String> {
    let (sp500, nasdaq, dow) = tokio::try_join!(
        change("SP500", "S&P 500"),
        change("NASDAQCOM", "Nasdaq Composite"),
        change("DJIA", "Dow Jones"),
    )?;
    Ok(format!(
        "{}\n\n{sp500}\n\n{nasdaq}\n\n{dow}",
        kaic_harness::locale::text(
            "US markets · latest closes",
            "Рынок США · последние закрытия"
        )
    ))
}

async fn change(id: &'static str, label: &'static str) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let url = format!("{ENDPOINT}?id={id}");
        let mut curl = Command::new("curl")
            .env_clear()
            .env(
                "PATH",
                env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/usr/local/bin".into()),
            )
            .args([
                "-q",
                "--proto",
                "=https",
                "--fail",
                "--silent",
                "--connect-timeout",
                "5",
                "--max-time",
                "12",
                "--max-filesize",
                "2097152",
                &url,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Для получения сводки FRED требуется curl")?;
        let mut bytes = Vec::new();
        let read = curl
            .stdout
            .take()
            .context("Нет ответа FRED")?
            .take(MAX_CSV_BYTES + 1)
            .read_to_end(&mut bytes);
        let status = curl.wait()?;
        read?;
        if !status.success() || bytes.len() as u64 > MAX_CSV_BYTES {
            bail!("Не удалось загрузить {label} из FRED ({status})");
        }
        summarize(std::str::from_utf8(&bytes)?, id, label)
    })
    .await?
}

fn summarize(csv: &str, id: &str, label: &str) -> Result<String> {
    let mut lines = csv.lines();
    let mut columns = lines.next().context("FRED вернул пустой ответ")?.split(',');
    if columns.next() != Some("observation_date") || columns.next() != Some(id) {
        bail!("Неизвестный формат данных FRED для {label}");
    }
    let mut latest = None;
    let mut previous = None;
    for line in lines {
        let Some((date, value)) = line.split_once(',') else {
            continue;
        };
        let Some(value) = value
            .parse::<f64>()
            .ok()
            .filter(|v| valid_date(date) && v.is_finite() && *v > 0.0)
        else {
            continue;
        };
        if latest.is_none_or(|(last_date, _)| date > last_date) {
            previous = latest;
            latest = Some((date, value));
        } else if latest.is_some_and(|(last_date, _)| date < last_date)
            && previous.is_none_or(|(prev_date, _)| date > prev_date)
        {
            previous = Some((date, value));
        }
    }
    let (Some((previous, before)), Some((latest, after))) = (previous, latest) else {
        bail!("Мало доступных наблюдений FRED для {label}");
    };
    let change = (after / before - 1.0) * 100.0;
    Ok(format!(
        "{label} {change:+.2}% · {previous} → {latest}\nhttps://fred.stlouisfed.org/series/{id}"
    ))
}

fn valid_date(date: &str) -> bool {
    date.len() == 10
        && date.bytes().enumerate().all(|(index, ch)| {
            if matches!(index, 4 | 7) {
                ch == b'-'
            } else {
                ch.is_ascii_digit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_actual_last_two_observations_per_index() {
        let csv = "observation_date,SP500\n\
                   2026-03-06,110\n\
                   2026-03-03,90\n\
                   2026-03-05,100\n\
                   2026-03-07,.\n";
        let report = summarize(csv, "SP500", "S&P 500").unwrap();
        assert!(report.contains("S&P 500 +10.00% · 2026-03-05 → 2026-03-06"));
        assert!(summarize(csv, "DJIA", "Dow Jones").is_err());
        assert!(summarize("observation_date,SP500\n2026-03-05,1\n", "SP500", "S&P 500").is_err());
    }
}
