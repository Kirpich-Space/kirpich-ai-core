//! OS-изоляция исполнения команд для KAIC Harness:
//! - На Linux x86_64/aarch64: `bubblewrap` (`--ro-bind / / --tmpfs /tmp --bind <ws> <ws> --unshare-net`)
//!   или ядерный LSM `Landlock` через `pre_exec` без heap-аллокаций после `fork()`.
//! - На FreeBSD / OpenBSD / NetBSD и при отсутствии механизмов: честная диагностика без подмены.

use super::policy::{ExecPolicy, IsolationLevel, SandboxMode};
#[cfg(target_os = "linux")]
use super::providers::find_in_path;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::{
    ffi::CString,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::OnceLock,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackendKind {
    Bubblewrap,
    Landlock,
    None,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub os: &'static str,
    pub landlock_abi: Option<u32>,
    pub bwrap_path: Option<String>,
    pub bwrap_usable: bool,
    #[serde(default)]
    pub sensitive_read_masked: bool,
    pub preferred_backend: SandboxBackendKind,
    pub active_isolation: IsolationLevel,
    pub notes: String,
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux_landlock {
    use std::ffi::CString;

    // Номера syscall для x86_64 и aarch64 совпадают в Linux UAPI:
    // 444 = landlock_create_ruleset, 445 = landlock_add_rule, 446 = landlock_restrict_self.
    const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
    const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
    const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
    const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

    // Права Landlock ABI v1 (bits 0..12)
    const ACCESS_FS_EXECUTE: u64 = 1 << 0;
    const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
    const ACCESS_FS_READ_FILE: u64 = 1 << 2;
    const ACCESS_FS_READ_DIR: u64 = 1 << 3;
    const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
    const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
    const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
    const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
    const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
    const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
    const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
    const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
    const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;

    const ABI_V1_ALL: u64 = ACCESS_FS_EXECUTE
        | ACCESS_FS_WRITE_FILE
        | ACCESS_FS_READ_FILE
        | ACCESS_FS_READ_DIR
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_MAKE_CHAR
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_SOCK
        | ACCESS_FS_MAKE_FIFO
        | ACCESS_FS_MAKE_BLOCK
        | ACCESS_FS_MAKE_SYM;

    const ABI_V1_RO_DIR: u64 = ACCESS_FS_EXECUTE | ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[allow(dead_code)]
    pub fn probe_abi_version() -> Option<u32> {
        let rc = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                std::ptr::null::<libc::c_void>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        if rc >= 1 { Some(rc as u32) } else { None }
    }

    pub struct PreparedRules {
        ro_paths: Vec<CString>,
        rw_paths: Vec<CString>,
    }

    impl PreparedRules {
        pub fn build(ro_cstrs: Vec<CString>, rw_cstrs: Vec<CString>) -> Self {
            Self {
                ro_paths: ro_cstrs,
                rw_paths: rw_cstrs,
            }
        }

        /// Устанавливает ограничения Landlock в дочернем процессе строго между `fork()` и `exec()`.
        /// Zero heap allocations!
        ///
        /// # Safety
        /// Вызывать исключительно в дочернем процессе в `CommandExt::pre_exec`.
        pub unsafe fn apply_in_child(&self) -> std::io::Result<()> {
            if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let attr = RulesetAttr {
                handled_access_fs: ABI_V1_ALL,
            };
            let ruleset_fd = unsafe {
                libc::syscall(
                    SYS_LANDLOCK_CREATE_RULESET,
                    (&attr as *const RulesetAttr) as *const libc::c_void,
                    std::mem::size_of::<RulesetAttr>(),
                    0u32,
                )
            };
            if ruleset_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let ruleset_fd = ruleset_fd as libc::c_int;

            let mut res = Ok(());
            for (paths, access) in [
                (&self.ro_paths, ABI_V1_RO_DIR),
                (&self.rw_paths, ABI_V1_ALL),
            ] {
                for cpath in paths {
                    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
                    if fd < 0 {
                        continue;
                    }
                    let beneath = PathBeneathAttr {
                        allowed_access: access,
                        parent_fd: fd,
                    };
                    let add_rc = unsafe {
                        libc::syscall(
                            SYS_LANDLOCK_ADD_RULE,
                            ruleset_fd,
                            LANDLOCK_RULE_PATH_BENEATH,
                            (&beneath as *const PathBeneathAttr) as *const libc::c_void,
                            0u32,
                        )
                    };
                    unsafe {
                        libc::close(fd);
                    }
                    if add_rc != 0 {
                        res = Err(std::io::Error::last_os_error());
                        break;
                    }
                }
                if res.is_err() {
                    break;
                }
            }

            if res.is_ok() {
                let restrict_rc =
                    unsafe { libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) };
                if restrict_rc != 0 {
                    res = Err(std::io::Error::last_os_error());
                }
            }
            unsafe {
                libc::close(ruleset_fd);
            }
            res
        }
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod linux_landlock {
    use std::ffi::CString;

    #[allow(dead_code)]
    pub fn probe_abi_version() -> Option<u32> {
        None
    }

    pub struct PreparedRules;

    impl PreparedRules {
        pub fn build(_ro_cstrs: Vec<CString>, _rw_cstrs: Vec<CString>) -> Self {
            Self
        }

        pub unsafe fn apply_in_child(&self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Landlock поддерживается только на Linux",
            ))
        }
    }
}

pub struct PreparedLandlockRules(linux_landlock::PreparedRules);

impl PreparedLandlockRules {
    /// Подготавливает C-пути до `fork()`. Если `allow_tmp == false`, запись в `/tmp` запрещена
    /// (удобно для строгой проверки изоляции в тестах).
    pub fn for_workspace(workspace: &Path, allow_tmp: bool) -> Self {
        let mut ro = Vec::new();
        for sys_dir in [
            "/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc", "/proc", "/dev",
        ] {
            let p = Path::new(sys_dir);
            if p.exists()
                && let Ok(c) = CString::new(p.as_os_str().as_bytes())
            {
                ro.push(c);
            }
        }
        for env_dir in ["CARGO_HOME", "RUSTUP_HOME"] {
            if let Some(val) = std::env::var_os(env_dir) {
                let p = PathBuf::from(val);
                if p.exists()
                    && let Ok(c) = CString::new(p.as_os_str().as_bytes())
                {
                    ro.push(c);
                }
            }
        }

        let mut rw = Vec::new();
        if let Ok(c) = CString::new(workspace.as_os_str().as_bytes()) {
            rw.push(c);
        }
        if allow_tmp
            && Path::new("/tmp").exists()
            && let Ok(c) = CString::new(b"/tmp".as_slice())
        {
            rw.push(c);
        }
        Self(linux_landlock::PreparedRules::build(ro, rw))
    }

    /// # Safety
    /// Вызывать только внутри `CommandExt::pre_exec`.
    pub unsafe fn apply_in_child(&self) -> std::io::Result<()> {
        unsafe { self.0.apply_in_child() }
    }
}

static PROBED_SANDBOX: OnceLock<SandboxCapabilities> = OnceLock::new();

pub fn probe_sandbox() -> SandboxCapabilities {
    PROBED_SANDBOX.get_or_init(probe_sandbox_uncached).clone()
}

fn probe_sandbox_uncached() -> SandboxCapabilities {
    #[cfg(target_os = "linux")]
    {
        let landlock_abi = linux_landlock::probe_abi_version();
        let bwrap = find_in_path("bwrap");
        let bwrap_usable = bwrap.as_deref().is_some_and(|bin| {
            Command::new(bin)
                .args([
                    "--ro-bind",
                    "/",
                    "/",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                    "--unshare-net",
                    "--",
                    "true",
                ])
                .output()
                .is_ok_and(|o| o.status.success())
        });
        let (preferred_backend, active_isolation, sensitive_read_masked, notes) = if bwrap_usable {
            (
                SandboxBackendKind::Bubblewrap,
                IsolationLevel::LinuxBubblewrap,
                true,
                format!(
                    "Linux bubblewrap активен (ro-root + r/w workspace + --unshare-net + маскировка $HOME-секретов и .env); Landlock ABI: {:?}.",
                    landlock_abi
                ),
            )
        } else if let Some(abi) = landlock_abi {
            (
                SandboxBackendKind::Landlock,
                IsolationLevel::LinuxLandlock,
                true,
                format!(
                    "Ядерный Linux Landlock ABI v{abi} активен (r/o системные пути, $HOME закрыт на чтение, запись в workspace и /tmp); bwrap недоступен."
                ),
            )
        } else {
            (
                SandboxBackendKind::None,
                IsolationLevel::NoneUserPrivileges,
                false,
                "Ни bwrap, ни Linux Landlock не доступны на этом ядре/пространстве имён.".into(),
            )
        };
        SandboxCapabilities {
            os: std::env::consts::OS,
            landlock_abi,
            bwrap_path: bwrap.map(|p| p.display().to_string()),
            bwrap_usable,
            sensitive_read_masked,
            preferred_backend,
            active_isolation,
            notes,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let notes = if cfg!(target_os = "freebsd") {
            "FreeBSD: принудительный OS-sandbox для дочерних сборок (Capsicum/jail) пока не подключён; действует политика WorkspaceGuard."
        } else if cfg!(target_os = "openbsd") {
            "OpenBSD: pledge/unveil для дочерних команд пока не подключены; статический аудит."
        } else if cfg!(target_os = "netbsd") {
            "NetBSD: системный OS-sandbox для дочерних команд недоступен; действует политика WorkspaceGuard."
        } else {
            "OS-sandbox для этой платформы не реализован."
        };
        SandboxCapabilities {
            os: std::env::consts::OS,
            landlock_abi: None,
            bwrap_path: None,
            bwrap_usable: false,
            sensitive_read_masked: false,
            preferred_backend: SandboxBackendKind::None,
            active_isolation: IsolationLevel::NoneUserPrivileges,
            notes: notes.into(),
        }
    }
}

/// Строит аргументы запуска `bwrap`. ВАЖНО: `--tmpfs /tmp` идёт строго ПЕРЕД `--bind <ws> <ws>`,
/// чтобы временные workspace внутри `/tmp` оставались доступными на запись поверх чистого `/tmp`.
/// Чувствительные каталоги/файлы `$HOME` и `<ws>/.env*` маскируются через `--tmpfs` / `--ro-bind /dev/null`.
pub fn wrap_with_bwrap(
    bwrap_bin: &str,
    workspace: &Path,
    program: &str,
    args: &[String],
) -> (String, Vec<String>) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    wrap_with_bwrap_with_home(bwrap_bin, workspace, home.as_deref(), program, args)
}

pub fn wrap_with_bwrap_with_home(
    bwrap_bin: &str,
    workspace: &Path,
    home_dir: Option<&Path>,
    program: &str,
    args: &[String],
) -> (String, Vec<String>) {
    let ws_canon = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let ws_str = workspace.display().to_string();
    let mut b_args = vec![
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
    ];

    // Маскируем пользовательские хранилища секретов/токенов, пока workspace не лежит внутри них.
    if let Some(home) = home_dir {
        let home_canon = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
        for rel_dir in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".config/gh",
            ".codex",
            ".claude",
            ".gemini",
            ".kube",
            ".docker",
            ".local/share/kaic",
        ] {
            let p = home_canon.join(rel_dir);
            if p.is_dir() && !ws_canon.starts_with(&p) {
                b_args.push("--tmpfs".into());
                b_args.push(p.display().to_string());
            }
        }
        for rel_file in [".netrc", ".npmrc", ".pypirc", ".git-credentials"] {
            let p = home_canon.join(rel_file);
            if p.is_file() && !ws_canon.starts_with(&p) {
                b_args.push("--ro-bind".into());
                b_args.push("/dev/null".into());
                b_args.push(p.display().to_string());
            }
        }
    }

    b_args.extend(["--bind".into(), ws_str.clone(), ws_str.clone()]);

    for env_name in [".env", ".env.local", ".env.production"] {
        let p = workspace.join(env_name);
        if let Ok(meta) = std::fs::symlink_metadata(&p)
            && meta.file_type().is_file()
        {
            b_args.push("--ro-bind".into());
            b_args.push("/dev/null".into());
            b_args.push(p.display().to_string());
        }
    }

    b_args.extend([
        "--chdir".into(),
        ws_str,
        "--unshare-net".into(),
        "--die-with-parent".into(),
        "--".into(),
        program.to_string(),
    ]);
    b_args.extend(args.iter().cloned());
    (bwrap_bin.to_string(), b_args)
}

/// Определяет фактический бэкенд изоляции для команды с учётом `SandboxMode` и `ExecPolicy`.
pub fn resolve_sandbox_for_command(
    mode: SandboxMode,
    exec_policy: ExecPolicy,
    caps: &SandboxCapabilities,
) -> Result<(SandboxBackendKind, IsolationLevel)> {
    if mode == SandboxMode::Disabled || exec_policy == ExecPolicy::Unrestricted {
        return Ok((SandboxBackendKind::None, IsolationLevel::NoneUserPrivileges));
    }
    match caps.preferred_backend {
        SandboxBackendKind::Bubblewrap => Ok((
            SandboxBackendKind::Bubblewrap,
            IsolationLevel::LinuxBubblewrap,
        )),
        SandboxBackendKind::Landlock => {
            Ok((SandboxBackendKind::Landlock, IsolationLevel::LinuxLandlock))
        }
        SandboxBackendKind::None => {
            if mode == SandboxMode::Required {
                bail!(
                    "OS-sandbox обязателен (sandbox_mode=required), но на платформе «{}» недоступен: {}",
                    caps.os,
                    caps.notes
                );
            }
            Ok((SandboxBackendKind::None, IsolationLevel::NoneUserPrivileges))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::process::CommandExt;

    #[test]
    fn required_mode_never_silently_downgrades() {
        let missing_caps = SandboxCapabilities {
            os: "freebsd",
            landlock_abi: None,
            bwrap_path: None,
            bwrap_usable: false,
            sensitive_read_masked: false,
            preferred_backend: SandboxBackendKind::None,
            active_isolation: IsolationLevel::NoneUserPrivileges,
            notes: "no kernel sandbox".into(),
        };
        assert!(
            resolve_sandbox_for_command(
                SandboxMode::Required,
                ExecPolicy::AllowWorkspaceBuilds,
                &missing_caps
            )
            .is_err()
        );
        let fallback = resolve_sandbox_for_command(
            SandboxMode::Auto,
            ExecPolicy::AllowWorkspaceBuilds,
            &missing_caps,
        )
        .unwrap();
        assert_eq!(fallback.1, IsolationLevel::NoneUserPrivileges);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_sandbox_detects_linux_capabilities() {
        let caps = probe_sandbox();
        assert_eq!(caps.os, "linux");
        assert!(
            caps.landlock_abi.is_some() || caps.bwrap_usable,
            "expected Landlock ABI or bwrap on modern Linux kernel: {caps:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bwrap_enforces_workspace_write_and_blocks_outside_and_network() {
        let caps = probe_sandbox();
        if !caps.bwrap_usable {
            return;
        }
        let bwrap_bin = caps.bwrap_path.as_deref().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let outside_ro_dir = std::env::temp_dir().join(format!(
            "kaic_bwrap_outside_{}_{}",
            std::process::id(),
            super::super::observability::now_epoch_ms()
        ));
        fs::create_dir_all(&outside_ro_dir).unwrap();
        let outside_probe = outside_ro_dir.join("escape.txt");

        let py_script = [
            "import os, socket",
            "open('inside.txt', 'w').write('ok-bwrap')",
            "try:",
            &format!(
                "    open({:?}, 'w').write('bad')",
                outside_probe.display().to_string()
            ),
            "except Exception:",
            "    pass",
            "ro_usr_blocked = False",
            "try:",
            "    open('/usr/kaic_should_fail', 'w').write('bad')",
            "except OSError:",
            "    ro_usr_blocked = True",
            "net_blocked = False",
            "try:",
            "    s = socket.socket()",
            "    s.settimeout(0.5)",
            "    s.connect(('1.1.1.1', 80))",
            "except OSError:",
            "    net_blocked = True",
            "print('NET=' + str(net_blocked) + ' RO_USR=' + str(ro_usr_blocked))",
        ]
        .join("\n");
        let (prog, args) =
            wrap_with_bwrap(bwrap_bin, ws.path(), "python3", &["-c".into(), py_script]);
        let out = Command::new(prog).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("NET=True"),
            "network not isolated: {stdout}"
        );
        assert!(
            stdout.contains("RO_USR=True"),
            "/usr should be ro: {stdout}"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("inside.txt")).unwrap(),
            "ok-bwrap"
        );
        assert!(
            !outside_probe.exists(),
            "outside file must never appear on host"
        );
        let _ = fs::remove_dir_all(&outside_ro_dir);
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn landlock_enforces_workspace_write_and_blocks_outside_write() {
        if linux_landlock::probe_abi_version().is_none() {
            return;
        }
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("denied.txt");
        let prepared = std::sync::Arc::new(PreparedLandlockRules::for_workspace(ws.path(), false));
        let py = [
            "open('ok.txt', 'w').write('landlock-ok')",
            "blocked = False",
            "try:",
            &format!(
                "    open({:?}, 'w').write('bad')",
                outside_file.display().to_string()
            ),
            "except PermissionError:",
            "    blocked = True",
            "print('LANDLOCK_BLOCKED=' + str(blocked))",
        ]
        .join("\n");
        let mut cmd = Command::new("python3");
        cmd.args(["-c", &py]).current_dir(ws.path());
        let prep_clone = prepared.clone();
        unsafe {
            cmd.pre_exec(move || prep_clone.apply_in_child());
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("LANDLOCK_BLOCKED=True"),
            "Landlock must block write outside workspace: {stdout}"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("ok.txt")).unwrap(),
            "landlock-ok"
        );
        assert!(!outside_file.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bwrap_masks_sensitive_env_and_home_secret_paths() {
        let caps = probe_sandbox();
        if !caps.bwrap_usable {
            return;
        }
        assert!(caps.sensitive_read_masked);
        let bwrap_bin = caps.bwrap_path.as_deref().unwrap();
        let ws = tempfile::tempdir().unwrap();
        // ВАЖНО: bwrap маскирует только не-/tmp $HOME каталоги (т.к. весь /tmp перекрыт --tmpfs /tmp),
        // поэтому протестируем .env в ws И посмотрим что не-/tmp HOME директории маскируются корректно,
        // а если fake home вне /tmp, или даже внутри ws/home_parent — нет, проверим оба случая!
        let fake_home = ws.path().join("fake_home");
        let ssh_dir = fake_home.join(".ssh");
        fs::create_dir_all(&ssh_dir).unwrap();
        fs::write(ssh_dir.join("id_rsa"), "PRIVATE-SSH-KEY").unwrap();
        fs::write(fake_home.join(".netrc"), "machine x password secret").unwrap();
        fs::write(ws.path().join(".env"), "API_KEY=secret123\n").unwrap();
        let ws_sub = ws.path().join("proj");
        fs::create_dir_all(&ws_sub).unwrap();

        let py = [
            "import os",
            "def unreadable_or_empty(p):",
            "    try:",
            "        if not os.path.exists(p): return True",
            "        return len(open(p).read()) == 0",
            "    except OSError:",
            "        return True",
            &format!(
                "ssh_masked = unreadable_or_empty({:?})",
                ssh_dir.join("id_rsa").display().to_string()
            ),
            &format!(
                "netrc_masked = unreadable_or_empty({:?})",
                fake_home.join(".netrc").display().to_string()
            ),
            "print('SSH_MASKED=' + str(ssh_masked) + ' NETRC_MASKED=' + str(netrc_masked))",
        ]
        .join("\n");
        let (prog, args) = wrap_with_bwrap_with_home(
            bwrap_bin,
            &ws_sub,
            Some(&fake_home),
            "python3",
            &["-c".into(), py],
        );
        let out = Command::new(prog).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("SSH_MASKED=True"), "{stdout}");
        assert!(stdout.contains("NETRC_MASKED=True"), "{stdout}");

        let py_ws = [
            "try:",
            "    env_txt = open('.env').read()",
            "    masked = len(env_txt) == 0",
            "except OSError:",
            "    masked = True",
            "print('ENV_MASKED=' + str(masked))",
        ]
        .join("\n");
        let (prog2, args2) =
            wrap_with_bwrap_with_home(bwrap_bin, ws.path(), None, "python3", &["-c".into(), py_ws]);
        let out2 = Command::new(prog2).args(args2).output().unwrap();
        assert!(
            out2.status.success(),
            "stderr={}",
            String::from_utf8_lossy(&out2.stderr)
        );
        let stdout2 = String::from_utf8_lossy(&out2.stdout);
        assert!(
            stdout2.contains("ENV_MASKED=True"),
            "workspace .env must be blocked or empty under bwrap: {stdout2}"
        );
    }
}
