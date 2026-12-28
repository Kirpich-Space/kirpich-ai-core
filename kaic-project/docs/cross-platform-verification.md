# KAIC Cross-Platform Build & Verification Guide

Документ фиксирует воспроизводимые команды сборки и проверки KAIC (`Harness`, `kaic-backend`, `kaic-tui`) на Unix-подобных системах без неявных предположений о `systemd`, `glibc` или Linux-only системных вызовах.

## Статус верификации (фактическая граница)

- **Полностью подтверждено в runtime (`verified_runtime = true`):**
  - `x86_64-unknown-linux-gnu` (Artix Linux / runit, стандартная glibc)
  - `x86_64-unknown-linux-musl` (статический бинарник + нативное выполнение `kaic doctor --json` и модульных тестов)
- **Проверено кросс-компиляцией (`cargo check --locked`, `verified_runtime = false`):**
  - `x86_64-unknown-freebsd`
  - `x86_64-unknown-netbsd` (сборка C-объектов через `zig cc -target x86_64-netbsd -fno-sanitize=undefined`)
- **Статический аудит `#[cfg]` (`verified_runtime = false`):**
  - `openbsd` (прямая цель не установлена в `rustup` на текущем хосте; код не использует неэкранированные Linux syscalls или `/proc/*`).

---

## 1. Linux glibc (Artix, Arch, Debian, Ubuntu, Void glibc)

```bash
cargo test --manifest-path Harness/Cargo.toml --locked
cargo test --manifest-path kaic-project/kaic-backend/Cargo.toml --locked
cargo test --manifest-path kaic-project/kaic-tui/Cargo.toml --locked
cargo build --manifest-path Harness/Cargo.toml --locked --release --bin kaic
```

Изоляция на Linux:
- Первичный механизм: `bubblewrap` (`--ro-bind / / --dev /dev --proc /proc --tmpfs /tmp --bind <ws> <ws> --unshare-net` + маскировка `.ssh`/`.aws`/`.gnupg`/`.codex`/`.claude`/`.gemini`/`.env*`).
- Запасной ядерный механизм: LSM Landlock (`PR_SET_NO_NEW_PRIVS` + syscall `landlock_create_ruleset`/`add_rule`/`restrict_self`).

## 2. Linux musl (Alpine Linux, Void musl, Chimera Linux, Artix musl)

```bash
# Нативная или кросс-сборка статического PIE-бинарника (пример с zig cc):
rustup target add x86_64-unknown-linux-musl
CFLAGS_x86_64_unknown_linux_musl="-fno-sanitize=undefined" \
CC_x86_64_unknown_linux_musl="zig cc -target x86_64-linux-musl -fno-sanitize=undefined" \
AR_x86_64_unknown_linux_musl="zig ar" \
cargo build --manifest-path Harness/Cargo.toml --locked --target x86_64-unknown-linux-musl --bin kaic

ldd Harness/target/x86_64-unknown-linux-musl/debug/kaic   # ожидается: statically linked
./Harness/target/x86_64-unknown-linux-musl/debug/kaic doctor --json
```

## 3. FreeBSD

```bash
rustup target add x86_64-unknown-freebsd
cargo check --manifest-path Harness/Cargo.toml --locked --target x86_64-unknown-freebsd
# Для нативного запуска на хосте FreeBSD:
cargo test --manifest-path Harness/Cargo.toml --locked
```

Ограничения на FreeBSD:
- Смерть дочернего процесса защищена через `procctl(P_PID, 0, PROC_PDEATHSIG_CTL, ...)`.
- Проверка владельца сокета (`listener_owned_by`) опирается на `sockstat -q -l -4`.
- Ядерная изоляция `Capsicum` / `jail` в `sandbox.rs` пока не реализована (`IsolationLevel::NoneUserPrivileges`; `SandboxMode::Required` честно откажет вместо тихой подмены).

## 4. NetBSD & OpenBSD

```bash
# Кросс-проверка NetBSD с Linux-хоста:
rustup target add x86_64-unknown-netbsd
CC_x86_64_unknown_netbsd="zig cc -target x86_64-netbsd -fno-sanitize=undefined" \
AR_x86_64_unknown_netbsd="zig ar" \
cargo check --manifest-path Harness/Cargo.toml --locked --target x86_64-unknown-netbsd
```

Ограничения на NetBSD и OpenBSD:
- `/proc/meminfo` и `/sys/devices/system/cpu` экранированы `#[cfg(target_os = "linux")]`; на других Unix применяются переносимые fallback.
- `listener_owned_by()` возвращает явный `Err` до реализации нативного парсинга `fstat`/`sockstat` на реальном BSD-хосте.
- `unveil` / `pledge` для OpenBSD помечены как предстоящий этап после валидации на живой системе OpenBSD.
