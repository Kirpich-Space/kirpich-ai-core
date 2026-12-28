//! Реальный Linux-драйвер виртуальной мыши и клавиатуры через `/dev/uinput`.
//! Работает на уровне ядра (`evdev`/`libinput`), поэтому одинаково поддерживается
//! на Artix Linux (runit), Arch, Debian, под Wayland (niri/sway/hyprland) и X11.
//!
//! Устройство создаётся ТОЛЬКО при явно включённом пользователем динамическом режиме
//! и немедленно уничтожается при отмене (`Esc`) или завершении сессии (`Drop`).

use anyhow::{Context, Result, bail};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "left" | "lmb" | "1" => Ok(Self::Left),
            "right" | "rmb" | "2" => Ok(Self::Right),
            "middle" | "mmb" | "3" => Ok(Self::Middle),
            other => bail!("Неизвестная кнопка мыши «{other}» (ожидается left, right или middle)"),
        }
    }
}

pub(super) fn validate_key_name(key: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        imp::name_to_key(key).is_ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        !key.trim().is_empty()
    }
}

/// Проверяет, открыт ли `/dev/uinput` на запись текущему пользователю.
pub fn is_uinput_writable() -> bool {
    #[cfg(target_os = "linux")]
    {
        unsafe { libc::access(c"/dev/uinput".as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use std::os::unix::io::RawFd;

    const EV_SYN: u16 = 0x00;
    const EV_KEY: u16 = 0x01;
    const EV_REL: u16 = 0x02;
    const EV_ABS: u16 = 0x03;
    const SYN_REPORT: u16 = 0x00;

    const REL_X: u16 = 0x00;
    const REL_Y: u16 = 0x01;
    const REL_HWHEEL: u16 = 0x06;
    const REL_WHEEL: u16 = 0x08;
    const REL_WHEEL_HI_RES: u16 = 0x0b;
    const REL_HWHEEL_HI_RES: u16 = 0x0c;
    const ABS_X: u16 = 0x00;
    const ABS_Y: u16 = 0x01;
    const INPUT_PROP_DIRECT: libc::c_int = 0x01;

    const BTN_LEFT: u16 = 0x110;
    const BTN_RIGHT: u16 = 0x111;
    const BTN_MIDDLE: u16 = 0x112;

    const KEY_ESC: u16 = 1;
    const KEY_1: u16 = 2;
    const KEY_2: u16 = 3;
    const KEY_3: u16 = 4;
    const KEY_4: u16 = 5;
    const KEY_5: u16 = 6;
    const KEY_6: u16 = 7;
    const KEY_7: u16 = 8;
    const KEY_8: u16 = 9;
    const KEY_9: u16 = 10;
    const KEY_0: u16 = 11;
    const KEY_MINUS: u16 = 12;
    const KEY_EQUAL: u16 = 13;
    const KEY_BACKSPACE: u16 = 14;
    const KEY_TAB: u16 = 15;
    const KEY_Q: u16 = 16;
    const KEY_W: u16 = 17;
    const KEY_E: u16 = 18;
    const KEY_R: u16 = 19;
    const KEY_T: u16 = 20;
    const KEY_Y: u16 = 21;
    const KEY_U: u16 = 22;
    const KEY_I: u16 = 23;
    const KEY_O: u16 = 24;
    const KEY_P: u16 = 25;
    const KEY_LEFTBRACE: u16 = 26;
    const KEY_RIGHTBRACE: u16 = 27;
    const KEY_ENTER: u16 = 28;
    const KEY_LEFTCTRL: u16 = 29;
    const KEY_A: u16 = 30;
    const KEY_S: u16 = 31;
    const KEY_D: u16 = 32;
    const KEY_F: u16 = 33;
    const KEY_G: u16 = 34;
    const KEY_H: u16 = 35;
    const KEY_J: u16 = 36;
    const KEY_K: u16 = 37;
    const KEY_L: u16 = 38;
    const KEY_SEMICOLON: u16 = 39;
    const KEY_APOSTROPHE: u16 = 40;
    const KEY_GRAVE: u16 = 41;
    const KEY_LEFTSHIFT: u16 = 42;
    const KEY_BACKSLASH: u16 = 43;
    const KEY_Z: u16 = 44;
    const KEY_X: u16 = 45;
    const KEY_C: u16 = 46;
    const KEY_V: u16 = 47;
    const KEY_B: u16 = 48;
    const KEY_N: u16 = 49;
    const KEY_M: u16 = 50;
    const KEY_COMMA: u16 = 51;
    const KEY_DOT: u16 = 52;
    const KEY_SLASH: u16 = 53;
    const KEY_LEFTALT: u16 = 56;
    const KEY_SPACE: u16 = 57;
    const KEY_F1: u16 = 59;
    const KEY_F2: u16 = 60;
    const KEY_F3: u16 = 61;
    const KEY_F4: u16 = 62;
    const KEY_F5: u16 = 63;
    const KEY_F6: u16 = 64;
    const KEY_F7: u16 = 65;
    const KEY_F8: u16 = 66;
    const KEY_F9: u16 = 67;
    const KEY_F10: u16 = 68;
    const KEY_F11: u16 = 87;
    const KEY_F12: u16 = 88;
    const KEY_HOME: u16 = 102;
    const KEY_UP: u16 = 103;
    const KEY_PAGEUP: u16 = 104;
    const KEY_LEFT: u16 = 105;
    const KEY_RIGHT: u16 = 106;
    const KEY_END: u16 = 107;
    const KEY_DOWN: u16 = 108;
    const KEY_PAGEDOWN: u16 = 109;
    const KEY_DELETE: u16 = 111;
    const KEY_LEFTMETA: u16 = 125;

    const UI_DEV_CREATE: libc::c_ulong = 0x5501;
    const UI_DEV_DESTROY: libc::c_ulong = 0x5502;
    const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
    const UI_ABS_SETUP: libc::c_ulong = 0x401c_5504;
    const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
    const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
    const UI_SET_RELBIT: libc::c_ulong = 0x4004_5566;
    const UI_SET_ABSBIT: libc::c_ulong = 0x4004_5567;
    const UI_SET_PROPBIT: libc::c_ulong = 0x4004_556e;

    #[repr(C)]
    struct InputAbsinfo {
        value: i32,
        minimum: i32,
        maximum: i32,
        fuzz: i32,
        flat: i32,
        resolution: i32,
    }

    #[repr(C)]
    struct UinputAbsSetup {
        code: u16,
        _pad: u16,
        absinfo: InputAbsinfo,
    }

    #[repr(C)]
    struct InputId {
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
    }

    #[repr(C)]
    struct UinputSetup {
        id: InputId,
        name: [u8; 80],
        ff_effects_max: u32,
    }

    pub struct LinuxUinputDevice {
        fd: RawFd,
    }

    impl LinuxUinputDevice {
        pub fn create(name: &str) -> Result<Self> {
            let fd = unsafe {
                libc::open(
                    c"/dev/uinput".as_ptr(),
                    libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                bail!(
                    "Не удалось открыть /dev/uinput ({err}). На Artix/Linux проверьте права группы input/uinput или правило udev для /dev/uinput."
                );
            }

            let setup_res = (|| -> Result<()> {
                ioctl_int(fd, UI_SET_EVBIT, EV_SYN as libc::c_int)?;
                ioctl_int(fd, UI_SET_EVBIT, EV_KEY as libc::c_int)?;
                ioctl_int(fd, UI_SET_EVBIT, EV_REL as libc::c_int)?;

                for rel in [
                    REL_X,
                    REL_Y,
                    REL_HWHEEL,
                    REL_WHEEL,
                    REL_WHEEL_HI_RES,
                    REL_HWHEEL_HI_RES,
                ] {
                    ioctl_int(fd, UI_SET_RELBIT, rel as libc::c_int)?;
                }

                for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                    ioctl_int(fd, UI_SET_KEYBIT, btn as libc::c_int)?;
                }

                for key in 1u16..=127u16 {
                    ioctl_int(fd, UI_SET_KEYBIT, key as libc::c_int)?;
                }

                let mut dev_name = [0u8; 80];
                let bytes = name.as_bytes();
                let copy_len = bytes.len().min(79);
                dev_name[..copy_len].copy_from_slice(&bytes[..copy_len]);
                let setup = UinputSetup {
                    id: InputId {
                        bustype: 0x03, // BUS_USB
                        vendor: 0x1209,
                        product: 0x4b41,
                        version: 1,
                    },
                    name: dev_name,
                    ff_effects_max: 0,
                };
                if unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup) } < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("ioctl(UI_DEV_SETUP) для /dev/uinput завершился ошибкой");
                }
                if unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) } < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("ioctl(UI_DEV_CREATE) для /dev/uinput завершился ошибкой");
                }
                // Даём udev/libinput/Wayland-композитору время зарегистрировать новое устройство.
                std::thread::sleep(Duration::from_millis(60));
                Ok(())
            })();

            if let Err(e) = setup_res {
                unsafe {
                    libc::close(fd);
                }
                return Err(e);
            }

            Ok(Self { fd })
        }

        fn emit(&self, ev_type: u16, code: u16, value: i32) -> Result<()> {
            let ev = libc::input_event {
                time: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                type_: ev_type,
                code,
                value,
            };
            let ptr = (&ev as *const libc::input_event).cast::<libc::c_void>();
            let size = std::mem::size_of::<libc::input_event>();
            let written = unsafe { libc::write(self.fd, ptr, size) };
            if written != size as isize {
                return Err(std::io::Error::last_os_error())
                    .context("Ошибка записи события в /dev/uinput");
            }
            Ok(())
        }

        fn sync(&self) -> Result<()> {
            self.emit(EV_SYN, SYN_REPORT, 0)
        }

        pub fn move_rel(&self, dx: i32, dy: i32) -> Result<()> {
            let dist = dx.abs().max(dy.abs());
            let steps = if dist <= 16 {
                1
            } else {
                (dist / 35).clamp(4, 12)
            };
            let mut prev_x = 0i32;
            let mut prev_y = 0i32;
            for i in 1..=steps {
                let target_x = (dx * i) / steps;
                let target_y = (dy * i) / steps;
                let step_x = target_x - prev_x;
                let step_y = target_y - prev_y;
                prev_x = target_x;
                prev_y = target_y;
                if step_x != 0 {
                    self.emit(EV_REL, REL_X, step_x)?;
                }
                if step_y != 0 {
                    self.emit(EV_REL, REL_Y, step_y)?;
                }
                self.sync()?;
                if steps > 1 && i < steps {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(())
        }

        pub fn click(&self, button: MouseButton) -> Result<()> {
            let code = match button {
                MouseButton::Left => BTN_LEFT,
                MouseButton::Right => BTN_RIGHT,
                MouseButton::Middle => BTN_MIDDLE,
            };
            self.emit(EV_KEY, code, 1)?;
            self.sync()?;
            std::thread::sleep(Duration::from_millis(8));
            self.emit(EV_KEY, code, 0)?;
            self.sync()?;
            Ok(())
        }

        pub fn scroll(&self, delta: i32) -> Result<()> {
            self.scroll_xy(delta, 0)
        }

        pub fn scroll_xy(&self, delta_y: i32, delta_x: i32) -> Result<()> {
            let steps_y = delta_y.abs().min(50);
            let sign_y = delta_y.signum();
            for _ in 0..steps_y {
                self.emit(EV_REL, REL_WHEEL, sign_y)?;
                self.emit(EV_REL, REL_WHEEL_HI_RES, sign_y * 120)?;
                self.sync()?;
                std::thread::sleep(Duration::from_millis(6));
            }
            let steps_x = delta_x.abs().min(50);
            let sign_x = delta_x.signum();
            for _ in 0..steps_x {
                self.emit(EV_REL, REL_HWHEEL, sign_x)?;
                self.emit(EV_REL, REL_HWHEEL_HI_RES, sign_x * 120)?;
                self.sync()?;
                std::thread::sleep(Duration::from_millis(6));
            }
            Ok(())
        }

        /// Реальная посимвольная печать с виртуальной клавиатуры `/dev/uinput`
        /// (поддерживает русскую ЙЦУКЕН и английскую QWERTY раскладки с автопереключением в Niri).
        pub fn type_text(&self, text: &str, is_cancelled: impl Fn() -> bool) -> Result<usize> {
            let layouts = detect_niri_layouts();
            let initial_ru = layouts.as_ref().map(|l| l.is_ru_active).unwrap_or(false);
            let mut cur_ru = initial_ru;
            let mut typed = 0usize;

            for raw_ch in text.chars() {
                if is_cancelled() {
                    break;
                }
                // Нормализуем типографские кавычки/тире к клавишам стандартной клавиатуры
                let ch = match raw_ch {
                    '«' | '»' | '„' | '“' | '”' => '"',
                    '‘' | '’' => '\'',
                    '—' | '–' | '−' => '-',
                    '\u{00A0}' => ' ',
                    other => other,
                };

                let (want_ru, key_opt) = if let Some(pair) = cyrillic_to_key(ch) {
                    (Some(true), Some(pair))
                } else if ch.is_ascii_alphabetic() {
                    (Some(false), char_to_key(ch))
                } else if cur_ru {
                    if let Some(pair) = ru_punct_to_key(ch) {
                        (None, Some(pair))
                    } else if let Some(pair) = char_to_key(ch) {
                        (Some(false), Some(pair))
                    } else {
                        (None, None)
                    }
                } else if let Some(pair) = char_to_key(ch) {
                    (None, Some(pair))
                } else if let Some(pair) = ru_punct_to_key(ch) {
                    (Some(true), Some(pair))
                } else {
                    (None, None)
                };

                if let Some(target_ru) = want_ru
                    && target_ru != cur_ru
                    && let Some(ref l) = layouts
                {
                    let target_idx = if target_ru { l.ru_idx } else { l.en_idx };
                    if let Some(idx) = target_idx
                        && switch_niri_layout(idx)
                    {
                        cur_ru = target_ru;
                        std::thread::sleep(Duration::from_millis(12));
                    }
                }

                let Some((code, shift)) = key_opt else {
                    continue;
                };
                if shift {
                    self.emit(EV_KEY, KEY_LEFTSHIFT, 1)?;
                    self.sync()?;
                    std::thread::sleep(Duration::from_millis(1));
                }
                self.emit(EV_KEY, code, 1)?;
                self.sync()?;
                std::thread::sleep(Duration::from_millis(3));
                self.emit(EV_KEY, code, 0)?;
                self.sync()?;
                if shift {
                    self.emit(EV_KEY, KEY_LEFTSHIFT, 0)?;
                    self.sync()?;
                }
                std::thread::sleep(Duration::from_millis(3));
                typed += 1;
            }

            if cur_ru != initial_ru
                && let Some(ref l) = layouts
            {
                let restore_idx = if initial_ru { l.ru_idx } else { l.en_idx };
                if let Some(idx) = restore_idx {
                    let _ = switch_niri_layout(idx);
                }
            }
            Ok(typed)
        }

        pub fn press_combo(&self, keys: &[String]) -> Result<()> {
            if keys.is_empty() {
                bail!("Пустая комбинация клавиш");
            }
            let mut codes = Vec::with_capacity(keys.len());
            for k in keys {
                codes.push(name_to_key(k)?);
            }
            for &code in &codes {
                self.emit(EV_KEY, code, 1)?;
                self.sync()?;
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(3));
            for &code in codes.iter().rev() {
                self.emit(EV_KEY, code, 0)?;
                self.sync()?;
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        }
    }

    impl Drop for LinuxUinputDevice {
        fn drop(&mut self) {
            unsafe {
                libc::ioctl(self.fd, UI_DEV_DESTROY as _);
                libc::close(self.fd);
            }
        }
    }

    /// Виртуальный абсолютный указатель `/dev/uinput` (`EV_ABS` `0..=width`, `0..=height`)
    /// для точного наведения и клика по пиксельным координатам `(x, y)` со скриншота.
    pub struct LinuxAbsPointer {
        fd: RawFd,
        pub width: i32,
        pub height: i32,
        last_pos: std::cell::Cell<Option<(i32, i32)>>,
    }

    impl LinuxAbsPointer {
        pub fn create(name: &str, width: u32, height: u32) -> Result<Self> {
            let w = (width.max(320) as i32).saturating_sub(1);
            let h = (height.max(240) as i32).saturating_sub(1);
            let fd = unsafe {
                libc::open(
                    c"/dev/uinput".as_ptr(),
                    libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                bail!("Не удалось открыть /dev/uinput для абсолютного курсора ({err})");
            }
            let setup_res = (|| -> Result<()> {
                ioctl_int(fd, UI_SET_EVBIT, EV_SYN as libc::c_int)?;
                ioctl_int(fd, UI_SET_EVBIT, EV_KEY as libc::c_int)?;
                ioctl_int(fd, UI_SET_EVBIT, EV_ABS as libc::c_int)?;
                let _ = ioctl_int(fd, UI_SET_PROPBIT, INPUT_PROP_DIRECT);
                for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                    ioctl_int(fd, UI_SET_KEYBIT, btn as libc::c_int)?;
                }
                ioctl_int(fd, UI_SET_ABSBIT, ABS_X as libc::c_int)?;
                ioctl_int(fd, UI_SET_ABSBIT, ABS_Y as libc::c_int)?;

                let abs_x = UinputAbsSetup {
                    code: ABS_X,
                    _pad: 0,
                    absinfo: InputAbsinfo {
                        value: 0,
                        minimum: 0,
                        maximum: w,
                        fuzz: 0,
                        flat: 0,
                        resolution: 1,
                    },
                };
                let abs_y = UinputAbsSetup {
                    code: ABS_Y,
                    _pad: 0,
                    absinfo: InputAbsinfo {
                        value: 0,
                        minimum: 0,
                        maximum: h,
                        fuzz: 0,
                        flat: 0,
                        resolution: 1,
                    },
                };
                if unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &abs_x) } < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("ioctl(UI_ABS_SETUP ABS_X) завершился ошибкой");
                }
                if unsafe { libc::ioctl(fd, UI_ABS_SETUP as _, &abs_y) } < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("ioctl(UI_ABS_SETUP ABS_Y) завершился ошибкой");
                }

                let mut dev_name = [0u8; 80];
                let bytes = name.as_bytes();
                let copy_len = bytes.len().min(79);
                dev_name[..copy_len].copy_from_slice(&bytes[..copy_len]);
                let setup = UinputSetup {
                    id: InputId {
                        bustype: 0x03,
                        vendor: 0x1209,
                        product: 0x4b42,
                        version: 1,
                    },
                    name: dev_name,
                    ff_effects_max: 0,
                };
                if unsafe { libc::ioctl(fd, UI_DEV_SETUP as _, &setup) } < 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("ioctl(UI_DEV_SETUP) для абсолютного курсора завершился ошибкой");
                }
                if unsafe { libc::ioctl(fd, UI_DEV_CREATE as _) } < 0 {
                    return Err(std::io::Error::last_os_error()).context(
                        "ioctl(UI_DEV_CREATE) для абсолютного курсора завершился ошибкой",
                    );
                }
                std::thread::sleep(Duration::from_millis(35));
                Ok(())
            })();

            if let Err(e) = setup_res {
                unsafe {
                    libc::close(fd);
                }
                return Err(e);
            }
            Ok(Self {
                fd,
                width: w + 1,
                height: h + 1,
                last_pos: std::cell::Cell::new(None),
            })
        }

        fn emit(&self, ev_type: u16, code: u16, value: i32) -> Result<()> {
            let ev = libc::input_event {
                time: libc::timeval {
                    tv_sec: 0,
                    tv_usec: 0,
                },
                type_: ev_type,
                code,
                value,
            };
            let ptr = (&ev as *const libc::input_event).cast::<libc::c_void>();
            let size = std::mem::size_of::<libc::input_event>();
            let written = unsafe { libc::write(self.fd, ptr, size) };
            if written != size as isize {
                return Err(std::io::Error::last_os_error())
                    .context("Ошибка записи события в абсолютный /dev/uinput");
            }
            Ok(())
        }

        pub fn move_to(&self, x: i32, y: i32) -> Result<()> {
            self.move_to_cancelable(x, y, || false)
        }

        pub fn move_to_cancelable(
            &self,
            x: i32,
            y: i32,
            is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            let tx = x.clamp(0, self.width - 1);
            let ty = y.clamp(0, self.height - 1);
            if let Some((sx, sy)) = self.last_pos.get() {
                let dist = (tx - sx).abs().max((ty - sy).abs());
                let steps = (dist / 45).clamp(4, 16);
                for i in 1..=steps {
                    if is_cancelled() {
                        bail!("Движение курсора прервано пользователем (Esc)");
                    }
                    let t = (i as f32) / (steps as f32);
                    // Quadratic ease-out for human-like snappy landing
                    let u = 1.0 - (1.0 - t) * (1.0 - t);
                    let cx = (sx as f32 + ((tx - sx) as f32) * u).round() as i32;
                    let cy = (sy as f32 + ((ty - sy) as f32) * u).round() as i32;
                    self.emit(EV_ABS, ABS_X, cx.clamp(0, self.width - 1))?;
                    self.emit(EV_ABS, ABS_Y, cy.clamp(0, self.height - 1))?;
                    self.emit(EV_SYN, SYN_REPORT, 0)?;
                    self.last_pos.set(Some((cx, cy)));
                    if i < steps {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            } else {
                self.emit(EV_ABS, ABS_X, tx)?;
                self.emit(EV_ABS, ABS_Y, ty)?;
                self.emit(EV_SYN, SYN_REPORT, 0)?;
            }
            self.last_pos.set(Some((tx, ty)));
            Ok(())
        }

        pub fn hover_at(&self, x: i32, y: i32, is_cancelled: impl Fn() -> bool) -> Result<()> {
            self.move_to_cancelable(x, y, &is_cancelled)?;
            std::thread::sleep(Duration::from_millis(25));
            Ok(())
        }

        fn emit_button_tap(&self, button: MouseButton) -> Result<()> {
            let code = match button {
                MouseButton::Left => BTN_LEFT,
                MouseButton::Right => BTN_RIGHT,
                MouseButton::Middle => BTN_MIDDLE,
            };
            self.emit(EV_KEY, code, 1)?;
            self.emit(EV_SYN, SYN_REPORT, 0)?;
            std::thread::sleep(Duration::from_millis(10));
            self.emit(EV_KEY, code, 0)?;
            self.emit(EV_SYN, SYN_REPORT, 0)?;
            Ok(())
        }

        pub fn click_at(&self, x: i32, y: i32, button: MouseButton) -> Result<()> {
            self.move_to_cancelable(x, y, || false)?;
            std::thread::sleep(Duration::from_millis(12));
            self.emit_button_tap(button)
        }

        pub fn double_click_at(
            &self,
            x: i32,
            y: i32,
            button: MouseButton,
            is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            self.move_to_cancelable(x, y, &is_cancelled)?;
            std::thread::sleep(Duration::from_millis(12));
            self.emit_button_tap(button)?;
            std::thread::sleep(Duration::from_millis(45));
            if is_cancelled() {
                bail!("Двойной клик прерван пользователем (Esc)");
            }
            self.emit_button_tap(button)
        }

        pub fn triple_click_at(
            &self,
            x: i32,
            y: i32,
            button: MouseButton,
            is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            self.move_to_cancelable(x, y, &is_cancelled)?;
            std::thread::sleep(Duration::from_millis(12));
            for i in 0..3 {
                if i > 0 {
                    std::thread::sleep(Duration::from_millis(45));
                    if is_cancelled() {
                        bail!("Тройной клик прерван пользователем (Esc)");
                    }
                }
                self.emit_button_tap(button)?;
            }
            Ok(())
        }

        pub fn drag_drop(
            &self,
            x: i32,
            y: i32,
            to_x: i32,
            to_y: i32,
            button: MouseButton,
            is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            let code = match button {
                MouseButton::Left => BTN_LEFT,
                MouseButton::Right => BTN_RIGHT,
                MouseButton::Middle => BTN_MIDDLE,
            };
            let sx = x.clamp(0, self.width - 1);
            let sy = y.clamp(0, self.height - 1);
            let tx = to_x.clamp(0, self.width - 1);
            let ty = to_y.clamp(0, self.height - 1);
            self.move_to_cancelable(sx, sy, &is_cancelled)?;
            self.emit(EV_KEY, code, 1)?;
            self.emit(EV_SYN, SYN_REPORT, 0)?;

            let glide_res = (|| -> Result<()> {
                std::thread::sleep(Duration::from_millis(30));
                let dist = (tx - sx).abs().max((ty - sy).abs());
                let steps = (dist / 35).clamp(10, 28);
                for i in 1..=steps {
                    if is_cancelled() {
                        bail!("Перетаскивание прервано пользователем (Esc)");
                    }
                    let t = (i as f32) / (steps as f32);
                    // Smoothstep ease-in-out
                    let u = t * t * (3.0 - 2.0 * t);
                    let cx = (sx as f32 + ((tx - sx) as f32) * u).round() as i32;
                    let cy = (sy as f32 + ((ty - sy) as f32) * u).round() as i32;
                    self.emit(EV_ABS, ABS_X, cx.clamp(0, self.width - 1))?;
                    self.emit(EV_ABS, ABS_Y, cy.clamp(0, self.height - 1))?;
                    self.emit(EV_SYN, SYN_REPORT, 0)?;
                    self.last_pos.set(Some((cx, cy)));
                    if i < steps {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
                Ok(())
            })();

            // Всегда отпускаем кнопку, даже при отмене или ошибке.
            let release_res = (|| -> Result<()> {
                self.emit(EV_KEY, code, 0)?;
                self.emit(EV_SYN, SYN_REPORT, 0)?;
                Ok(())
            })();
            glide_res?;
            release_res?;
            self.last_pos.set(Some((tx, ty)));
            Ok(())
        }
    }

    impl Drop for LinuxAbsPointer {
        fn drop(&mut self) {
            unsafe {
                libc::ioctl(self.fd, UI_DEV_DESTROY as _);
                libc::close(self.fd);
            }
        }
    }

    fn ioctl_int(fd: RawFd, req: libc::c_ulong, val: libc::c_int) -> Result<()> {
        if unsafe { libc::ioctl(fd, req as _, val) } < 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("ioctl(0x{req:x}, {val}) для /dev/uinput не удался"));
        }
        Ok(())
    }

    pub fn char_to_key(ch: char) -> Option<(u16, bool)> {
        let pair = match ch {
            'a' => (KEY_A, false),
            'b' => (KEY_B, false),
            'c' => (KEY_C, false),
            'd' => (KEY_D, false),
            'e' => (KEY_E, false),
            'f' => (KEY_F, false),
            'g' => (KEY_G, false),
            'h' => (KEY_H, false),
            'i' => (KEY_I, false),
            'j' => (KEY_J, false),
            'k' => (KEY_K, false),
            'l' => (KEY_L, false),
            'm' => (KEY_M, false),
            'n' => (KEY_N, false),
            'o' => (KEY_O, false),
            'p' => (KEY_P, false),
            'q' => (KEY_Q, false),
            'r' => (KEY_R, false),
            's' => (KEY_S, false),
            't' => (KEY_T, false),
            'u' => (KEY_U, false),
            'v' => (KEY_V, false),
            'w' => (KEY_W, false),
            'x' => (KEY_X, false),
            'y' => (KEY_Y, false),
            'z' => (KEY_Z, false),
            'A' => (KEY_A, true),
            'B' => (KEY_B, true),
            'C' => (KEY_C, true),
            'D' => (KEY_D, true),
            'E' => (KEY_E, true),
            'F' => (KEY_F, true),
            'G' => (KEY_G, true),
            'H' => (KEY_H, true),
            'I' => (KEY_I, true),
            'J' => (KEY_J, true),
            'K' => (KEY_K, true),
            'L' => (KEY_L, true),
            'M' => (KEY_M, true),
            'N' => (KEY_N, true),
            'O' => (KEY_O, true),
            'P' => (KEY_P, true),
            'Q' => (KEY_Q, true),
            'R' => (KEY_R, true),
            'S' => (KEY_S, true),
            'T' => (KEY_T, true),
            'U' => (KEY_U, true),
            'V' => (KEY_V, true),
            'W' => (KEY_W, true),
            'X' => (KEY_X, true),
            'Y' => (KEY_Y, true),
            'Z' => (KEY_Z, true),
            '1' => (KEY_1, false),
            '2' => (KEY_2, false),
            '3' => (KEY_3, false),
            '4' => (KEY_4, false),
            '5' => (KEY_5, false),
            '6' => (KEY_6, false),
            '7' => (KEY_7, false),
            '8' => (KEY_8, false),
            '9' => (KEY_9, false),
            '0' => (KEY_0, false),
            '!' => (KEY_1, true),
            '@' => (KEY_2, true),
            '#' => (KEY_3, true),
            '$' => (KEY_4, true),
            '%' => (KEY_5, true),
            '^' => (KEY_6, true),
            '&' => (KEY_7, true),
            '*' => (KEY_8, true),
            '(' => (KEY_9, true),
            ')' => (KEY_0, true),
            '-' => (KEY_MINUS, false),
            '_' => (KEY_MINUS, true),
            '=' => (KEY_EQUAL, false),
            '+' => (KEY_EQUAL, true),
            '[' => (KEY_LEFTBRACE, false),
            '{' => (KEY_LEFTBRACE, true),
            ']' => (KEY_RIGHTBRACE, false),
            '}' => (KEY_RIGHTBRACE, true),
            ';' => (KEY_SEMICOLON, false),
            ':' => (KEY_SEMICOLON, true),
            '\'' => (KEY_APOSTROPHE, false),
            '"' => (KEY_APOSTROPHE, true),
            '`' => (KEY_GRAVE, false),
            '~' => (KEY_GRAVE, true),
            '\\' => (KEY_BACKSLASH, false),
            '|' => (KEY_BACKSLASH, true),
            ',' => (KEY_COMMA, false),
            '<' => (KEY_COMMA, true),
            '.' => (KEY_DOT, false),
            '>' => (KEY_DOT, true),
            '/' => (KEY_SLASH, false),
            '?' => (KEY_SLASH, true),
            ' ' => (KEY_SPACE, false),
            '\n' => (KEY_ENTER, false),
            '\t' => (KEY_TAB, false),
            _ => return None,
        };
        Some(pair)
    }

    pub struct NiriLayouts {
        pub en_idx: Option<usize>,
        pub ru_idx: Option<usize>,
        pub is_ru_active: bool,
    }

    pub fn parse_niri_layouts(output: &str) -> Option<NiriLayouts> {
        let mut en_idx = None;
        let mut ru_idx = None;
        let mut is_ru_active = false;
        let mut found_any = false;
        for raw_line in output.lines() {
            let trimmed = raw_line.trim();
            let active = trimmed.starts_with('*');
            let rest = trimmed.trim_start_matches('*').trim();
            let mut parts = rest.splitn(2, char::is_whitespace);
            let Some(num_str) = parts.next() else {
                continue;
            };
            let Ok(idx) = num_str.parse::<usize>() else {
                continue;
            };
            let label = parts.next().unwrap_or("").to_ascii_lowercase();
            found_any = true;
            if label.contains("russian") || label.contains("рус") {
                ru_idx = Some(idx);
                if active {
                    is_ru_active = true;
                }
            } else if label.contains("english") || label.contains("us") {
                en_idx = Some(idx);
            }
        }
        found_any.then_some(NiriLayouts {
            en_idx,
            ru_idx,
            is_ru_active,
        })
    }

    fn detect_niri_layouts() -> Option<NiriLayouts> {
        let out = std::process::Command::new("niri")
            .args(["msg", "keyboard-layouts"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_niri_layouts(&String::from_utf8_lossy(&out.stdout))
    }

    fn switch_niri_layout(idx: usize) -> bool {
        std::process::Command::new("niri")
            .args(["msg", "action", "switch-layout", &idx.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn cyrillic_to_key(ch: char) -> Option<(u16, bool)> {
        let pair = match ch {
            'й' => (KEY_Q, false),
            'ц' => (KEY_W, false),
            'у' => (KEY_E, false),
            'к' => (KEY_R, false),
            'е' => (KEY_T, false),
            'н' => (KEY_Y, false),
            'г' => (KEY_U, false),
            'ш' => (KEY_I, false),
            'щ' => (KEY_O, false),
            'з' => (KEY_P, false),
            'х' => (KEY_LEFTBRACE, false),
            'ъ' => (KEY_RIGHTBRACE, false),
            'ф' => (KEY_A, false),
            'ы' => (KEY_S, false),
            'в' => (KEY_D, false),
            'а' => (KEY_F, false),
            'п' => (KEY_G, false),
            'р' => (KEY_H, false),
            'о' => (KEY_J, false),
            'л' => (KEY_K, false),
            'д' => (KEY_L, false),
            'ж' => (KEY_SEMICOLON, false),
            'э' => (KEY_APOSTROPHE, false),
            'я' => (KEY_Z, false),
            'ч' => (KEY_X, false),
            'с' => (KEY_C, false),
            'м' => (KEY_V, false),
            'и' => (KEY_B, false),
            'т' => (KEY_N, false),
            'ь' => (KEY_M, false),
            'б' => (KEY_COMMA, false),
            'ю' => (KEY_DOT, false),
            'ё' => (KEY_GRAVE, false),
            'Й' => (KEY_Q, true),
            'Ц' => (KEY_W, true),
            'У' => (KEY_E, true),
            'К' => (KEY_R, true),
            'Е' => (KEY_T, true),
            'Н' => (KEY_Y, true),
            'Г' => (KEY_U, true),
            'Ш' => (KEY_I, true),
            'Щ' => (KEY_O, true),
            'З' => (KEY_P, true),
            'Х' => (KEY_LEFTBRACE, true),
            'Ъ' => (KEY_RIGHTBRACE, true),
            'Ф' => (KEY_A, true),
            'Ы' => (KEY_S, true),
            'В' => (KEY_D, true),
            'А' => (KEY_F, true),
            'П' => (KEY_G, true),
            'Р' => (KEY_H, true),
            'О' => (KEY_J, true),
            'Л' => (KEY_K, true),
            'Д' => (KEY_L, true),
            'Ж' => (KEY_SEMICOLON, true),
            'Э' => (KEY_APOSTROPHE, true),
            'Я' => (KEY_Z, true),
            'Ч' => (KEY_X, true),
            'С' => (KEY_C, true),
            'М' => (KEY_V, true),
            'И' => (KEY_B, true),
            'Т' => (KEY_N, true),
            'Ь' => (KEY_M, true),
            'Б' => (KEY_COMMA, true),
            'Ю' => (KEY_DOT, true),
            'Ё' => (KEY_GRAVE, true),
            _ => return None,
        };
        Some(pair)
    }

    pub fn ru_punct_to_key(ch: char) -> Option<(u16, bool)> {
        let pair = match ch {
            '1' => (KEY_1, false),
            '2' => (KEY_2, false),
            '3' => (KEY_3, false),
            '4' => (KEY_4, false),
            '5' => (KEY_5, false),
            '6' => (KEY_6, false),
            '7' => (KEY_7, false),
            '8' => (KEY_8, false),
            '9' => (KEY_9, false),
            '0' => (KEY_0, false),
            '!' => (KEY_1, true),
            '"' => (KEY_2, true),
            '№' => (KEY_3, true),
            ';' => (KEY_4, true),
            '%' => (KEY_5, true),
            ':' => (KEY_6, true),
            '?' => (KEY_7, true),
            '*' => (KEY_8, true),
            '(' => (KEY_9, true),
            ')' => (KEY_0, true),
            '-' => (KEY_MINUS, false),
            '_' => (KEY_MINUS, true),
            '=' => (KEY_EQUAL, false),
            '+' => (KEY_EQUAL, true),
            '.' => (KEY_SLASH, false),
            ',' => (KEY_SLASH, true),
            '\\' => (KEY_BACKSLASH, false),
            '/' => (KEY_BACKSLASH, true),
            ' ' => (KEY_SPACE, false),
            '\n' => (KEY_ENTER, false),
            '\t' => (KEY_TAB, false),
            _ => return None,
        };
        Some(pair)
    }

    pub fn name_to_key(raw: &str) -> Result<u16> {
        let low = raw.trim().to_ascii_lowercase();
        let code = match low.as_str() {
            "esc" | "escape" => KEY_ESC,
            "enter" | "return" => KEY_ENTER,
            "tab" => KEY_TAB,
            "space" => KEY_SPACE,
            "backspace" => KEY_BACKSPACE,
            "delete" | "del" => KEY_DELETE,
            "ctrl" | "leftctrl" | "control" => KEY_LEFTCTRL,
            "shift" | "leftshift" => KEY_LEFTSHIFT,
            "alt" | "leftalt" => KEY_LEFTALT,
            "super" | "meta" | "mod" | "win" => KEY_LEFTMETA,
            "up" => KEY_UP,
            "down" => KEY_DOWN,
            "left" => KEY_LEFT,
            "right" => KEY_RIGHT,
            "home" => KEY_HOME,
            "end" => KEY_END,
            "pageup" | "pgup" => KEY_PAGEUP,
            "pagedown" | "pgdn" => KEY_PAGEDOWN,
            "f1" => KEY_F1,
            "f2" => KEY_F2,
            "f3" => KEY_F3,
            "f4" => KEY_F4,
            "f5" => KEY_F5,
            "f6" => KEY_F6,
            "f7" => KEY_F7,
            "f8" => KEY_F8,
            "f9" => KEY_F9,
            "f10" => KEY_F10,
            "f11" => KEY_F11,
            "f12" => KEY_F12,
            s if s.chars().count() == 1 => {
                let ch = s.chars().next().unwrap();
                char_to_key(ch)
                    .map(|(k, _)| k)
                    .ok_or_else(|| anyhow::anyhow!("Неизвестная клавиша «{raw}»"))?
            }
            _ => bail!("Неизвестная клавиша «{raw}»"),
        };
        Ok(code)
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;

    pub struct LinuxUinputDevice;

    impl LinuxUinputDevice {
        pub fn create(_name: &str) -> Result<Self> {
            bail!("Виртуальные устройства /dev/uinput поддерживаются только на Linux")
        }
        pub fn move_rel(&self, _dx: i32, _dy: i32) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn click(&self, _button: MouseButton) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn scroll(&self, _delta: i32) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn scroll_xy(&self, _delta_y: i32, _delta_x: i32) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn type_text(&self, _text: &str, _is_cancelled: impl Fn() -> bool) -> Result<usize> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn press_combo(&self, _keys: &[String]) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
    }

    pub struct LinuxAbsPointer;

    impl LinuxAbsPointer {
        pub fn create(_name: &str, _width: u32, _height: u32) -> Result<Self> {
            bail!("Абсолютный курсор /dev/uinput поддерживается только на Linux")
        }
        pub fn move_to(&self, _x: i32, _y: i32) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn move_to_cancelable(
            &self,
            _x: i32,
            _y: i32,
            _is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn hover_at(&self, _x: i32, _y: i32, _is_cancelled: impl Fn() -> bool) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn click_at(&self, _x: i32, _y: i32, _button: MouseButton) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn double_click_at(
            &self,
            _x: i32,
            _y: i32,
            _button: MouseButton,
            _is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn triple_click_at(
            &self,
            _x: i32,
            _y: i32,
            _button: MouseButton,
            _is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
        pub fn drag_drop(
            &self,
            _x: i32,
            _y: i32,
            _to_x: i32,
            _to_y: i32,
            _button: MouseButton,
            _is_cancelled: impl Fn() -> bool,
        ) -> Result<()> {
            bail!("Не поддерживается на этой ОС")
        }
    }
}

pub use imp::{LinuxAbsPointer, LinuxUinputDevice};

const MAX_RETAINED_SCREENSHOTS: usize = 4;

/// Пул клонированных виртуальных курсоров и клавиатур (`/dev/uinput`) для агентных мест (`seat-1..4`),
/// включая абсолютный указатель (`move_to`/`click_at`), снимок UI-таргетов с проверкой устаревания,
/// адаптивный кэш скриншотов, трекер циклов/восстановления и автоматическую очистку временных файлов.
#[derive(Default)]
pub struct LinuxSeatPool {
    devices: std::collections::BTreeMap<String, LinuxUinputDevice>,
    abs_pointer: Option<LinuxAbsPointer>,
    screenshots: Vec<std::path::PathBuf>,
    pending_screenshot: Option<std::path::PathBuf>,
    last_targets: Vec<super::dynamic_desktop::UiTarget>,
    target_snapshot: Option<super::dynamic_desktop::UiTargetSnapshot>,
    target_generation: u64,
    last_pointer_pos: Option<(i32, i32)>,
    last_frame_thumb: Option<Vec<u8>>,
    last_capture_at: Option<std::time::Instant>,
    last_capture_region: Option<[u32; 4]>,
    last_capture_path: Option<std::path::PathBuf>,
    last_capture_summary: Option<String>,
    last_capture_w_h: Option<(u32, u32)>,
    loop_tracker: super::dynamic_desktop::DesktopLoopTracker,
}

impl LinuxSeatPool {
    pub fn get_or_clone(&mut self, seat_id: &str) -> Result<&LinuxUinputDevice> {
        let key = if seat_id.trim().is_empty() {
            "seat-1".to_string()
        } else {
            seat_id.trim().to_string()
        };
        if !self.devices.contains_key(&key) {
            if self.devices.len() >= super::MAX_AGENT_SEATS {
                bail!(
                    "Достигнут лимит клонированных курсоров/клавиатур ({})",
                    super::MAX_AGENT_SEATS
                );
            }
            let label = format!("KAIC Seat [{key}]");
            let dev = LinuxUinputDevice::create(&label)?;
            self.devices.insert(key.clone(), dev);
        }
        Ok(self.devices.get(&key).expect("just inserted"))
    }

    pub fn get_or_create_abs(&mut self) -> Result<&LinuxAbsPointer> {
        if self.abs_pointer.is_none() {
            let (w, h) = detect_screen_size();
            self.abs_pointer = Some(LinuxAbsPointer::create("KAIC Abs Pointer", w, h)?);
        }
        Ok(self.abs_pointer.as_ref().expect("just created"))
    }

    pub fn scroll_at(
        &mut self,
        seat_id: &str,
        x: i32,
        y: i32,
        delta_y: i32,
        delta_x: i32,
        is_cancelled: impl Fn() -> bool,
    ) -> Result<()> {
        let abs = self.get_or_create_abs()?;
        abs.move_to_cancelable(x, y, is_cancelled)?;
        self.last_pointer_pos = Some((x, y));
        std::thread::sleep(Duration::from_millis(15));
        let dev = self.get_or_clone(seat_id)?;
        dev.scroll_xy(delta_y, delta_x)
    }

    pub fn register_screenshot(&mut self, path: std::path::PathBuf) {
        self.pending_screenshot = Some(path.clone());
        self.screenshots.push(path);
        while self.screenshots.len() > MAX_RETAINED_SCREENSHOTS {
            let old = self.screenshots.remove(0);
            if self.last_capture_path.as_ref() != Some(&old) {
                let _ = std::fs::remove_file(old);
            }
        }
    }

    pub fn record_capture_cache(
        &mut self,
        region: Option<[u32; 4]>,
        path: std::path::PathBuf,
        summary: String,
        w_h: (u32, u32),
    ) {
        self.last_capture_at = Some(std::time::Instant::now());
        self.last_capture_region = region;
        self.last_capture_path = Some(path);
        self.last_capture_summary = Some(summary);
        self.last_capture_w_h = Some(w_h);
    }

    pub fn try_reuse_capture_cache(
        &self,
        region: Option<[u32; 4]>,
        max_age: Duration,
    ) -> Option<(std::path::PathBuf, String, (u32, u32))> {
        let at = self.last_capture_at?;
        if at.elapsed() > max_age || self.last_capture_region != region {
            return None;
        }
        let path = self.last_capture_path.clone()?;
        if !path.is_file() {
            return None;
        }
        Some((
            path,
            self.last_capture_summary.clone()?,
            self.last_capture_w_h?,
        ))
    }

    pub fn take_pending_screenshot(&mut self) -> Option<std::path::PathBuf> {
        self.pending_screenshot.take()
    }

    pub fn set_last_targets(&mut self, targets: Vec<super::dynamic_desktop::UiTarget>) {
        self.target_generation = self.target_generation.saturating_add(1);
        self.last_targets = targets.clone();
        let focused_window = super::dynamic_desktop::query_compositor_windows_structured()
            .into_iter()
            .find(|w| w.is_focused);
        self.target_snapshot = Some(super::dynamic_desktop::UiTargetSnapshot {
            targets,
            captured_at: std::time::Instant::now(),
            focused_window_id: focused_window.as_ref().map(|w| w.id.clone()),
            focused_window_size: focused_window
                .as_ref()
                .and_then(|w| Some((w.width?, w.height?))),
            frame_thumb: self.last_frame_thumb.clone().unwrap_or_default(),
            generation: self.target_generation,
        });
    }

    pub fn set_last_targets_with_context(
        &mut self,
        targets: Vec<super::dynamic_desktop::UiTarget>,
        focused_window_id: Option<String>,
        focused_window_size: Option<(u32, u32)>,
        frame_thumb: Vec<u8>,
    ) {
        self.target_generation = self.target_generation.saturating_add(1);
        self.last_targets = targets.clone();
        self.target_snapshot = Some(super::dynamic_desktop::UiTargetSnapshot {
            targets,
            captured_at: std::time::Instant::now(),
            focused_window_id,
            focused_window_size,
            frame_thumb,
            generation: self.target_generation,
        });
    }

    pub fn target_snapshot(&self) -> Option<&super::dynamic_desktop::UiTargetSnapshot> {
        self.target_snapshot.as_ref()
    }

    pub fn last_targets(&self) -> &[super::dynamic_desktop::UiTarget] {
        &self.last_targets
    }

    pub fn loop_tracker(&self) -> &super::dynamic_desktop::DesktopLoopTracker {
        &self.loop_tracker
    }

    pub fn loop_tracker_mut(&mut self) -> &mut super::dynamic_desktop::DesktopLoopTracker {
        &mut self.loop_tracker
    }

    pub fn set_last_pointer_pos(&mut self, pos: (i32, i32)) {
        self.last_pointer_pos = Some(pos);
    }

    pub fn last_pointer_pos(&self) -> Option<(i32, i32)> {
        self.last_pointer_pos
    }

    pub fn update_frame_thumb(&mut self, thumb: Vec<u8>) {
        if !thumb.is_empty() {
            self.last_frame_thumb = Some(thumb);
        }
    }

    pub fn last_frame_thumb(&self) -> Option<&[u8]> {
        self.last_frame_thumb.as_deref()
    }

    pub fn active_seats(&self) -> Vec<String> {
        self.devices.keys().cloned().collect()
    }

    pub fn clear(&mut self) {
        self.devices.clear();
        self.abs_pointer = None;
        self.pending_screenshot = None;
        self.last_targets.clear();
        self.target_snapshot = None;
        self.last_pointer_pos = None;
        self.last_frame_thumb = None;
        self.last_capture_at = None;
        self.last_capture_region = None;
        self.last_capture_summary = None;
        self.last_capture_w_h = None;
        if let Some(p) = self.last_capture_path.take() {
            let _ = std::fs::remove_file(p);
        }
        self.loop_tracker = super::dynamic_desktop::DesktopLoopTracker::default();
        for p in self.screenshots.drain(..) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Читает системный буфер обмена (Wayland `wl-paste`, фолбэк X11 `xclip`).
pub fn clipboard_read(cancel: &crate::network::Cancel) -> Result<String> {
    use std::process::Command;
    let try_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    if try_wayland {
        let mut cmd = Command::new("wl-paste");
        cmd.arg("--no-newline");
        if let Ok((status, out)) =
            crate::process::capture_interruptible(cmd, Duration::from_secs(3), 256 * 1024, || {
                cancel.is_cancelled()
            })
            && status.success()
        {
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
    }
    let mut cmd = Command::new("xclip");
    cmd.args(["-o", "-selection", "clipboard"]);
    let (status, out) =
        crate::process::capture_interruptible(cmd, Duration::from_secs(3), 256 * 1024, || {
            cancel.is_cancelled()
        })
        .context("Не удалось прочитать буфер обмена (требуется `wl-paste` или `xclip`)")?;
    if !status.success() {
        bail!(
            "Ошибка чтения буфера обмена (код {})",
            status.code().unwrap_or(-1)
        );
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Записывает текст в системный буфер обмена (Wayland `wl-copy`, фолбэк X11 `xclip`).
pub fn clipboard_write(text: &str, cancel: &crate::network::Cancel) -> Result<()> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    if cancel.is_cancelled() {
        bail!("Операция с буфером обмена отменена");
    }
    let write_with = |bin: &str, args: &[&str]| -> Result<()> {
        let mut child = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("Не удалось запустить `{bin}`"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Операция с буфером обмена отменена");
            }
            if let Some(status) = child.try_wait()? {
                if status.success() {
                    return Ok(());
                }
                bail!("`{bin}` завершился с ошибкой ({status})");
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("Таймаут записи буфера обмена через `{bin}`");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        && write_with("wl-copy", &[]).is_ok()
    {
        return Ok(());
    }
    write_with("xclip", &["-i", "-selection", "clipboard"])
        .context("Не удалось записать буфер обмена (требуется `wl-copy` или `xclip`)")
}

impl Drop for LinuxSeatPool {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Парсит логическое разрешение экрана из вывода `niri msg outputs` (например `Logical size: 1920x1080`).
pub fn parse_niri_screen_size(outputs_text: &str) -> Option<(u32, u32)> {
    for raw_line in outputs_text.lines() {
        let line = raw_line.trim();
        let Some(rest) = line
            .strip_prefix("Logical size:")
            .or_else(|| line.strip_prefix("Current mode:"))
        else {
            continue;
        };
        let token = rest.trim().split_whitespace().next()?;
        let (ws, hs) = token.split_once('x')?;
        if let (Ok(w), Ok(h)) = (ws.parse::<u32>(), hs.parse::<u32>())
            && w >= 320
            && h >= 240
        {
            return Some((w, h));
        }
    }
    None
}

pub fn detect_screen_size() -> (u32, u32) {
    if let Ok(out) = std::process::Command::new("niri")
        .args(["msg", "outputs"])
        .output()
        && out.status.success()
        && let Some(sz) = parse_niri_screen_size(&String::from_utf8_lossy(&out.stdout))
    {
        return sz;
    }
    (1920, 1080)
}

/// Делает быстрый скриншот экрана Wayland/X11 (`grim` JPEG) и возвращает `(путь, width, height)`.
pub fn capture_screen_screenshot() -> Result<(std::path::PathBuf, u32, u32)> {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = std::env::temp_dir().join(format!("kaic-screen-{pid}-{seq}.jpg"));
    let (w, h) = detect_screen_size();

    let ok = Command::new("grim")
        .args(["-t", "jpeg", "-q", "80"])
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        && path.is_file();

    if ok {
        return Ok((path, w, h));
    }

    let png_path = std::env::temp_dir().join(format!("kaic-screen-{pid}-{seq}.png"));
    let png_ok = Command::new("grim")
        .arg(&png_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
        && png_path.is_file();
    if png_ok {
        return Ok((png_path, w, h));
    }

    bail!("Не удалось сделать скриншот экрана (проверьте наличие `grim` под Wayland)")
}

/// Возвращает список открытых окон композитора Linux (Niri / Sway / Hyprland / X11 wmctrl).
pub fn list_compositor_windows() -> Result<String> {
    use std::process::Command;

    if let Ok(out) = Command::new("niri").args(["msg", "windows"]).output()
        && out.status.success()
    {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        && let Ok(out) = Command::new("hyprctl").arg("clients").output()
        && out.status.success()
    {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    if std::env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty())
        && let Ok(out) = Command::new("swaymsg").args(["-t", "get_tree"]).output()
        && out.status.success()
    {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    if let Ok(out) = Command::new("wmctrl").arg("-l").output()
        && out.status.success()
    {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    bail!("Не удалось получить список окон (niri / hyprctl / swaymsg / wmctrl недоступны)")
}

/// Мгновенно переключает фокус на указанное окно по ID (Niri) или адресу/подстроке.
pub fn focus_compositor_window(window_id: &str) -> Result<String> {
    use std::process::Command;
    let id = window_id.trim();
    if id.is_empty() {
        bail!("Укажите window_id для focus_window");
    }

    if let Ok(out) = Command::new("niri")
        .args(["msg", "action", "focus-window", "--id", id])
        .output()
        && out.status.success()
    {
        return Ok(format!("Фокус переключён на окно ID {id} (niri)."));
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        && let Ok(out) = Command::new("hyprctl")
            .args(["dispatch", "focuswindow", &format!("address:{id}")])
            .output()
        && out.status.success()
    {
        return Ok(format!("Фокус переключён на окно {id} (hyprland)."));
    }
    if let Ok(out) = Command::new("wmctrl").args(["-i", "-a", id]).output()
        && out.status.success()
    {
        return Ok(format!("Фокус переключён на окно {id} (wmctrl)."));
    }
    bail!("Не удалось переключить фокус на окно «{id}»")
}

/// Ищет ID окна в выводе `niri msg windows` по подстроке в Title или App ID (без учёта регистра).
pub fn parse_niri_window_id(windows_output: &str, query: &str) -> Option<String> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let mut current_id: Option<String> = None;
    for raw_line in windows_output.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("Window ID ") {
            let id = rest.trim_end_matches(':').trim();
            current_id = if id.is_empty() {
                None
            } else {
                Some(id.to_string())
            };
            continue;
        }
        if (line.starts_with("Title:") || line.starts_with("App ID:"))
            && line.to_ascii_lowercase().contains(&needle)
            && let Some(id) = current_id.clone()
        {
            return Some(id);
        }
    }
    None
}

pub fn find_compositor_window_id(query: &str) -> Option<String> {
    let list = list_compositor_windows().ok()?;
    parse_niri_window_id(&list, query)
}

/// Откреплённо запускает GUI-приложение (не блокирует агента и не привязывает stdout/stderr),
/// а если окно с `wait_title` уже открыто — мгновенно переводит на него фокус.
pub fn launch_app_detached(
    program: &str,
    args: &[String],
    wait_title: Option<&str>,
    wait_ms: u64,
    is_cancelled: impl Fn() -> bool,
) -> Result<String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let prog = program.trim();
    if prog.is_empty() || prog.contains('\0') {
        bail!("Пустое имя программы для launch_app");
    }

    let match_hint = wait_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::path::Path::new(prog)
                .file_name()
                .and_then(|s| s.to_str())
        });

    if let Some(hint) = match_hint
        && let Some(existing_id) = find_compositor_window_id(hint)
    {
        if is_cancelled() {
            bail!("Запуск приложения остановлен пользователем");
        }
        focus_compositor_window(&existing_id)?;
        return Ok(format!(
            "Окно «{hint}» (ID {existing_id}) уже открыто — фокус переключён мгновенно."
        ));
    }

    if is_cancelled() {
        bail!("Запуск приложения остановлен пользователем");
    }
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("Не удалось запустить GUI-приложение «{prog}»"))?;
    let pid = child.id();

    if let Some(hint) = match_hint
        && wait_ms > 0
    {
        let deadline = std::time::Instant::now() + Duration::from_millis(wait_ms.min(15_000));
        while std::time::Instant::now() < deadline {
            if is_cancelled() {
                return Ok(format!("Запуск «{prog}» (pid {pid}) прерван по Esc."));
            }
            if let Some(id) = find_compositor_window_id(hint) {
                if is_cancelled() {
                    bail!("Ожидание окна остановлено пользователем (pid {pid})");
                }
                focus_compositor_window(&id)?;
                return Ok(format!(
                    "Запущено «{prog}» (pid {pid}), окно ID {id} найдено и сфокусировано."
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    Ok(format!("Запущено откреплённо «{prog}» (pid {pid})."))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::imp::{char_to_key, name_to_key};
    use super::*;

    #[test]
    fn maps_ascii_and_shortcuts_without_touching_host_input() {
        assert_eq!(char_to_key('a').unwrap().1, false);
        assert_eq!(char_to_key('A').unwrap().1, true);
        assert_eq!(char_to_key('\n').unwrap().1, false);
        assert!(name_to_key("ctrl").is_ok());
        assert!(name_to_key("super").is_ok());
        assert!(name_to_key("enter").is_ok());
        assert!(name_to_key("f12").is_ok());
        assert!(MouseButton::parse("left").is_ok());
        assert!(MouseButton::parse("right").is_ok());
        assert!(MouseButton::parse("bad").is_err());

        let sample = "Window ID 2:\n  Title: \"Happ\"\n  App ID: \"Happ\"\n\nWindow ID 42:\n  Title: \"Документ1 - ONLYOFFICE\"\n  App ID: \"DesktopEditors\"\n";
        assert_eq!(
            parse_niri_window_id(sample, "onlyoffice").as_deref(),
            Some("42")
        );
        assert_eq!(
            parse_niri_window_id(sample, "DesktopEditors").as_deref(),
            Some("42")
        );
        assert_eq!(parse_niri_window_id(sample, "nonexistent"), None);
        assert_eq!(
            parse_niri_screen_size("Output \"HP\"\n  Logical size: 1920x1080\n"),
            Some((1920, 1080))
        );
    }
}
