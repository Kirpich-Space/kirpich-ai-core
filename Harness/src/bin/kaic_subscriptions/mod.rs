//! Terminal-only credential entry. Tokens never pass through argv or the TUI transcript.
use anyhow::{Context, Result, bail, ensure};
use kaic_harness::{
    agent::{
        find_cloud_provider,
        subscriptions::{self, Id},
    },
    kaic::Secret,
    network::Cancel,
};
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use tokio::runtime::Runtime;

const HELP: &str = "kaic subscriptions [status|usage|models] [go|codex|agy]
kaic subscriptions connect go [--key-stdin] [--balance-off]
kaic subscriptions connect <codex|agy>
kaic subscriptions disconnect <go|codex|agy>
kaic subscriptions run --allow-external <id[/model],...> <задача>

Go использует прямой API. Codex и agy выполняют задачи через официальные CLI.
--balance-off подтверждает, что вы лично проверили отключение Use balance в OpenCode.
Без подтверждения доступен просмотр квоты и моделей. KAIC не меняет настройки оплаты.";

pub(super) fn check_endpoint(preset: Option<&str>, endpoint: &str) -> Result<()> {
    if let Some(go) = find_cloud_provider("opencode-go")
        && preset == Some(go.base_url)
        && !endpoint.is_empty()
    {
        ensure!(
            endpoint.trim_end_matches('/') == go.base_url,
            "Для Go нельзя подменять --endpoint"
        );
    }
    Ok(())
}

pub(super) fn reject_legacy_go_key(target: &str) -> Result<()> {
    ensure!(
        !find_cloud_provider(target).is_some_and(|p| p.id == "opencode-go"),
        "Ключ Go вводится только через kaic subscriptions connect go"
    );
    Ok(())
}

struct HiddenInput(libc::termios);
impl HiddenInput {
    fn enter() -> io::Result<Self> {
        // SAFETY: fd 0 was checked as a terminal. The writable termios object
        // is initialized by tcgetattr, and the original is restored by Drop.
        unsafe {
            let mut original: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut original) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut hidden = original;
            hidden.c_lflag &=
                !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
            hidden.c_cc[libc::VMIN] = 1;
            hidden.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(original))
        }
    }
}
impl Drop for HiddenInput {
    fn drop(&mut self) {
        // SAFETY: self.0 is the saved termios for this same terminal.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.0);
        }
        eprintln!();
    }
}

fn read_key(reader: impl Read, terminal: bool) -> Result<Secret> {
    let mut value = String::new();
    for byte in reader.bytes() {
        match byte? {
            b'\n' | b'\r' => break,
            3 | 4 | 26 | 27 => bail!("Ввод отменён"),
            8 | 127 if terminal => {
                value.pop();
            }
            21 if terminal => value.clear(),
            c if c.is_ascii_graphic() && value.len() < 4096 => value.push(char::from(c)),
            _ => bail!("Недопустимый формат ключа"),
        }
    }
    ensure!(!value.is_empty(), "Пустой ключ, подключение отменено");
    Ok(Secret::new(value))
}

fn prompt(label: &str) -> Result<String> {
    eprint!("{label} ");
    io::stderr().flush()?;
    let mut line = String::new();
    ensure!(io::stdin().read_line(&mut line)? > 0, "Ввод закрыт");
    Ok(line.trim().to_owned())
}

fn ask(label: &str) -> Result<bool> {
    Ok(matches!(
        prompt(label)?.to_lowercase().as_str(),
        "да" | "yes" | "y"
    ))
}

fn get_key(from_pipe: bool) -> Result<Secret> {
    if io::stdin().is_terminal() {
        let _hidden = HiddenInput::enter()?;
        eprint!(
            "Личный API-ключ OpenCode Go (скрытый ввод, Enter для сохранения, Esc для отмены) > "
        );
        io::stderr().flush()?;
        read_key(io::stdin().lock(), true)
    } else {
        ensure!(
            from_pipe,
            "Для чтения ключа из канала явно укажите --key-stdin"
        );
        read_key(io::stdin().lock(), false)
    }
}

fn exec_once(rt: &Runtime, dir: &Path, args: &[String]) -> Result<String> {
    let mut request = args.to_vec();
    let mut key = None;
    match args.first().map(String::as_str) {
        Some("connect") => {
            let id = Id::parse(args.get(1).context("Выберите go, codex или agy")?)?;
            if id == Id::Go {
                ensure!(
                    args[2..]
                        .iter()
                        .all(|s| matches!(s.as_str(), "--key-stdin" | "--balance-off")),
                    "Не передавайте ключ аргументом. Используйте kaic subscriptions connect go"
                );
                request.truncate(2);
                key = Some(get_key(args.iter().any(|a| a == "--key-stdin"))?);
                if args.iter().any(|a| a == "--balance-off")
                    || (io::stdin().is_terminal()
                        && ask(
                            "Вы лично проверили, что Use balance в OpenCode Console → Go subscription выключен? [да/НЕТ]",
                        )?)
                {
                    request.push("--balance-off".into());
                }
            } else {
                ensure!(
                    args.len() == 2,
                    "Не передавайте учётные данные через аргументы CLI"
                );
                let provider = if id == Id::Codex {
                    super::ProviderKind::CodexCli
                } else {
                    super::ProviderKind::AgyCli
                };
                let auth = super::probe_subscription_auth_status(provider);
                if auth.authenticated == Some(false) && io::stdin().is_terminal() {
                    let binary = id.name();
                    ensure!(
                        ask(&format!(
                            "Открыть официальный {binary} login для личного входа? [да/НЕТ]"
                        ))?,
                        "Вход отменён"
                    );
                    super::run_auth_command_with_dir(dir, &[binary.into()])?;
                }
            }
        }
        Some("run") => {
            ensure!(
                args.get(1).is_some_and(|s| s == "--allow-external"),
                "Для отправки задачи укажите run --allow-external <id[/model],...> <задача>"
            );
            request.remove(1);
        }
        _ => {}
    }
    let cancel = Cancel::default();
    rt.block_on(async {
        let run = subscriptions::command(dir, &request, key, &cancel);
        if request.first().is_none_or(|a| a != "run") {
            return run.await;
        }
        tokio::pin!(run);
        tokio::select! {
            result=&mut run=>result,
            _=tokio::signal::ctrl_c()=>{
                cancel.cancel();
                // Let the adapter reap its process group before returning.
                run.await
            }
        }
    })
}

pub(super) fn execute(dir: &Path, args: &[String]) -> Result<()> {
    if matches!(
        args.first().map(String::as_str),
        Some("-h" | "--help" | "help")
    ) {
        println!("{HELP}");
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    if !args.is_empty() || !io::stdin().is_terminal() {
        println!("{}", exec_once(&rt, dir, args)?);
        return Ok(());
    }
    println!(
        "KAIC   Подключение подписок\n\nПроверяю доступ и лимиты через официальные интерфейсы…"
    );
    println!("{}", exec_once(&rt, dir, &[])?);
    loop {
        println!(
            "\n1  Подключить OpenCode Go      2  Подключить Codex / ChatGPT\n3  Подключить Antigravity     4  Обновить статус\n5  Доступные модели           6  Лимиты и сброс\n7  Отключить в KAIC           0  Выйти"
        );
        let choice = prompt("Выберите номер. Ключ вводите только в скрытом поле >")?;
        let command = match choice.as_str() {
            "1" => "connect go",
            "2" => "connect codex",
            "3" => "connect agy",
            "4" => "status",
            "5" => "models",
            "6" => "usage",
            "7" => match prompt("Какое подключение отключить? go / codex / agy >")?.as_str()
            {
                "go" => "disconnect go",
                "codex" => "disconnect codex",
                "agy" => "disconnect agy",
                _ => continue,
            },
            "0" | "q" => break,
            _ => continue,
        };
        let request = command
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        match exec_once(&rt, dir, &request) {
            Ok(msg) => println!("{msg}"),
            Err(e) => eprintln!("KAIC · {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn go_key_entry_is_redacted_and_cancellable() {
        let key = read_key(&b"abc\x7fd\n"[..], true).unwrap();
        assert_eq!(key.expose(), "abd");
        assert!(!format!("{key:?}").contains("abd"));
        for malformed in ["", "abc\x03", "abc\x1b", "one two"] {
            assert!(read_key(malformed.as_bytes(), true).is_err());
        }
    }
    #[test]
    fn go_endpoint_override_rejected_in_both_parsers() {
        for name in ["go", "opencode-go", "KAIC_OPENCODE_GO_KEY"] {
            let mut args = [
                "--endpoint",
                "https://opencode.ai/inference/v1",
                "--provider",
                name,
                "-m",
                "example",
            ]
            .map(str::to_owned)
            .to_vec();
            assert!(super::super::parse_tui_args(&args).is_err());
            args.push("task".into());
            assert!(super::super::parse_run_args(&args).is_err());
            assert!(reject_legacy_go_key(name).is_err());
        }
    }
    #[test]
    fn no_inference_without_explicit_consent_or_keys_in_args() {
        let dir = tempfile::tempdir().unwrap();
        for args in [
            ["run", "codex", "--allow-external"],
            ["connect", "go", "test-key"],
        ] {
            let err = execute(dir.path(), &args.map(str::to_owned)).unwrap_err();
            assert!(!err.to_string().contains("test-key"));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
