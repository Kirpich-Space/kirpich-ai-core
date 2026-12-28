//! Платформенные абстракции управления рабочим столом для KAIC Dynamic Mode 2.0.
//!
//! Обеспечивает честное разделение возможностей между реальным проверенным бэкендом
//! Linux Wayland/Niri и будущими целями (generic Wayland, X11, FreeBSD, macOS, Windows),
//! никогда не заявляя `verified_runtime = true` для непроверенных окружений.

use super::dynamic_desktop::{DesktopWindowInfo, UiTarget};
use crate::network::Cancel;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopPlatformKind {
    LinuxWaylandNiri,
    LinuxWaylandGeneric,
    LinuxX11,
    FreeBsd,
    MacOs,
    Windows,
    Unknown,
}

impl DesktopPlatformKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::LinuxWaylandNiri => "linux_wayland_niri",
            Self::LinuxWaylandGeneric => "linux_wayland_generic",
            Self::LinuxX11 => "linux_x11",
            Self::FreeBsd => "freebsd",
            Self::MacOs => "macos",
            Self::Windows => "windows",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopBackendCapabilities {
    pub platform: DesktopPlatformKind,
    pub capture_supported: bool,
    pub input_injection_supported: bool,
    pub window_control_supported: bool,
    pub accessibility_tree_supported: bool,
    pub clipboard_supported: bool,
    pub physical_takeover_supported: bool,
    pub verified_runtime: bool,
}

impl DesktopBackendCapabilities {
    pub fn unsupported(platform: DesktopPlatformKind) -> Self {
        Self {
            platform,
            capture_supported: false,
            input_injection_supported: false,
            window_control_supported: false,
            accessibility_tree_supported: false,
            clipboard_supported: false,
            physical_takeover_supported: false,
            verified_runtime: false,
        }
    }
}

pub trait DesktopPlatformAdapter: Send + Sync {
    fn kind(&self) -> DesktopPlatformKind;
    fn capabilities(&self) -> DesktopBackendCapabilities;
    fn screen_size(&self) -> (u32, u32);
    fn list_windows(&self) -> Vec<DesktopWindowInfo>;
    fn focused_window_id(&self) -> Option<String>;
    fn focus_window(&self, window_id: &str) -> Result<String>;
    fn query_ui_targets(
        &self,
        screen_w: u32,
        screen_h: u32,
        max_targets: usize,
        cancel: &Cancel,
    ) -> Vec<UiTarget>;
    fn clipboard_read(&self, cancel: &Cancel) -> Result<String>;
    fn clipboard_write(&self, text: &str, cancel: &Cancel) -> Result<()>;
}

pub struct LinuxWaylandNiriAdapter;

impl DesktopPlatformAdapter for LinuxWaylandNiriAdapter {
    fn kind(&self) -> DesktopPlatformKind {
        DesktopPlatformKind::LinuxWaylandNiri
    }

    fn capabilities(&self) -> DesktopBackendCapabilities {
        let uinput = super::uinput_linux::is_uinput_writable();
        let grim = has_bin("grim");
        let niri = has_bin("niri");
        let clip = has_bin("wl-copy") && has_bin("wl-paste");
        let atspi = has_bin("python3");
        let evdev_read = super::dynamic_desktop::probe_physical_input_readable();
        DesktopBackendCapabilities {
            platform: DesktopPlatformKind::LinuxWaylandNiri,
            capture_supported: grim,
            input_injection_supported: uinput,
            window_control_supported: niri,
            accessibility_tree_supported: atspi,
            clipboard_supported: clip,
            physical_takeover_supported: evdev_read,
            verified_runtime: cfg!(target_os = "linux") && uinput && grim && niri,
        }
    }

    fn screen_size(&self) -> (u32, u32) {
        super::uinput_linux::detect_screen_size()
    }

    fn list_windows(&self) -> Vec<DesktopWindowInfo> {
        super::dynamic_desktop::query_compositor_windows_structured()
    }

    fn focused_window_id(&self) -> Option<String> {
        super::dynamic_desktop::query_focused_window_id()
    }

    fn focus_window(&self, window_id: &str) -> Result<String> {
        super::uinput_linux::focus_compositor_window(window_id)
    }

    fn query_ui_targets(
        &self,
        screen_w: u32,
        screen_h: u32,
        max_targets: usize,
        cancel: &Cancel,
    ) -> Vec<UiTarget> {
        super::dynamic_desktop::query_atspi_ui_targets(screen_w, screen_h, max_targets, cancel)
    }

    fn clipboard_read(&self, cancel: &Cancel) -> Result<String> {
        super::uinput_linux::clipboard_read(cancel)
    }

    fn clipboard_write(&self, text: &str, cancel: &Cancel) -> Result<()> {
        super::uinput_linux::clipboard_write(text, cancel)
    }
}

pub struct UnsupportedPlatformAdapter {
    pub kind: DesktopPlatformKind,
}

impl UnsupportedPlatformAdapter {
    pub fn new(kind: DesktopPlatformKind) -> Self {
        Self { kind }
    }
}

impl DesktopPlatformAdapter for UnsupportedPlatformAdapter {
    fn kind(&self) -> DesktopPlatformKind {
        self.kind
    }

    fn capabilities(&self) -> DesktopBackendCapabilities {
        DesktopBackendCapabilities::unsupported(self.kind)
    }

    fn screen_size(&self) -> (u32, u32) {
        (0, 0)
    }

    fn list_windows(&self) -> Vec<DesktopWindowInfo> {
        Vec::new()
    }

    fn focused_window_id(&self) -> Option<String> {
        None
    }

    fn focus_window(&self, _window_id: &str) -> Result<String> {
        bail!(
            "Управление окнами для платформы `{}` пока не реализовано и не проверено в рантайме.",
            self.kind.id()
        )
    }

    fn query_ui_targets(
        &self,
        _screen_w: u32,
        _screen_h: u32,
        _max_targets: usize,
        _cancel: &Cancel,
    ) -> Vec<UiTarget> {
        Vec::new()
    }

    fn clipboard_read(&self, _cancel: &Cancel) -> Result<String> {
        bail!(
            "Чтение буфера обмена для платформы `{}` пока не реализовано.",
            self.kind.id()
        )
    }

    fn clipboard_write(&self, _text: &str, _cancel: &Cancel) -> Result<()> {
        bail!(
            "Запись в буфер обмена для платформы `{}` пока не реализована.",
            self.kind.id()
        )
    }
}

fn has_bin(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|d| d.join(name).is_file())
}

pub fn detect_platform_kind() -> DesktopPlatformKind {
    match std::env::consts::OS {
        "linux" => {
            let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
            let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
            let has_niri =
                std::env::var_os("NIRI_SOCKET").is_some_and(|v| !v.is_empty()) || has_bin("niri");
            if wayland && has_niri {
                DesktopPlatformKind::LinuxWaylandNiri
            } else if wayland {
                DesktopPlatformKind::LinuxWaylandGeneric
            } else if x11 {
                DesktopPlatformKind::LinuxX11
            } else {
                DesktopPlatformKind::Unknown
            }
        }
        "freebsd" => DesktopPlatformKind::FreeBsd,
        "macos" => DesktopPlatformKind::MacOs,
        "windows" => DesktopPlatformKind::Windows,
        _ => DesktopPlatformKind::Unknown,
    }
}

pub fn detect_desktop_platform() -> Box<dyn DesktopPlatformAdapter> {
    match detect_platform_kind() {
        DesktopPlatformKind::LinuxWaylandNiri => Box::new(LinuxWaylandNiriAdapter),
        other => Box::new(UnsupportedPlatformAdapter::new(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_adapters_never_claim_verified_runtime() {
        for kind in [
            DesktopPlatformKind::LinuxWaylandGeneric,
            DesktopPlatformKind::LinuxX11,
            DesktopPlatformKind::FreeBsd,
            DesktopPlatformKind::MacOs,
            DesktopPlatformKind::Windows,
            DesktopPlatformKind::Unknown,
        ] {
            let adapter = UnsupportedPlatformAdapter::new(kind);
            let caps = adapter.capabilities();
            assert_eq!(caps.platform, kind);
            assert!(!caps.verified_runtime);
            assert!(!caps.input_injection_supported);
            assert!(!caps.capture_supported);
            assert!(adapter.focus_window("1").is_err());
            assert!(adapter.clipboard_read(&Cancel::default()).is_err());
            assert!(adapter.clipboard_write("x", &Cancel::default()).is_err());
            assert!(adapter.list_windows().is_empty());
        }
    }
}
