//! Offline process contract for the subscription router. No user CLI or API is used.
#![cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn exhausted_codex_routes_only_to_explicitly_authorized_agy() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let install = |name: &str, body: &str| {
        let path = home.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    };
    install(
        "codex",
        r#"
[ "$1" = app-server ] || { echo fail >"$HOME/wrong-exec"; exit 1; }
[ -z "${OPENAI_API_KEY-}" ] || exit 1
while IFS= read -r line; do
    case "$line" in
      *'"initialize"'*) echo '{"id":1,"result":{}}';;
      *'"account/read"'*) echo '{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus"}}}';;
      *'"account/rateLimits/read"'*) echo '{"id":3,"result":{"ordinaryUsageAllowed":false,"rateLimits":{"credits":{"hasCredits":false,"unlimited":false},"primary":{"usedPercent":100}}}}';;
      *'"model/list"'*) echo '{"id":4,"result":{"data":[{"model":"gpt-fixture"}]}}';;
    esac
done
"#,
    );
    install(
        "agy",
        r#"
[ -z "${GEMINI_API_KEY-}" ] || exit 1
case "$*" in
  'login --status') echo 'Signed in as fixture@example.test (Google OAuth)' ;;
  'usage --json') echo '{"status":"SUCCESS","num_turns":0,"usage":{"total_tokens":0},"command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.84},{"window":"5h","remaining_fraction":1}]}]}}}' ;;
  'models') printf 'gemini-fixture-low\tFixture\n' ;;
  *)
    case "$*" in *'"useG1Credits":false'*) ;; *) exit 2;; esac
    case "$*" in *--print*|*local-test-prompt*) exit 3;; esac
    IFS= read -r input
    printf '%s\n' "$input" >>"$HOME/turns"
    echo '{"event":"result","result":{"status":"SUCCESS","response":"fixture-output"}}' ;;
esac
"#,
    );
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_kaic"))
            .current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("KAIC_DATA_DIR", home.join("data"))
            .env("PATH", home)
            .env("OPENAI_API_KEY", "dummy")
            .env("GEMINI_API_KEY", "dummy")
            .arg("subscriptions")
            .args(args)
            .output()
            .unwrap()
    };
    let run = |ids| invoke(&["run", "--allow-external", ids, "local-test-prompt"]);
    assert!(!run("codex").status.success());
    assert!(!home.join("turns").exists());
    let out = run("codex,agy");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("fixture-output") && stdout.contains("gemini-fixture-low"));
    assert!(!stdout.contains("example.test"));
    assert!(invoke(&["disconnect", "agy"]).status.success());
    assert!(!run("codex,agy").status.success());
    let frames = fs::read_to_string(home.join("turns")).unwrap();
    assert_eq!(frames.lines().count(), 1);
    let frame: serde_json::Value = serde_json::from_str(&frames).unwrap();
    assert_eq!(frame["message"]["content"], "local-test-prompt");
    assert!(!home.join("wrong-exec").exists());
}
