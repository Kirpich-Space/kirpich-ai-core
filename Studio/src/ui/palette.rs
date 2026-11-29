//! Официальная палитра KAIC (Carbon — тёмная тема и Bone — светлая тема), загружаемая напрямую из
//! `KAIC/Desige/kaic-palette.json` (копия в `assets/kaic-palette.json`).
//! Ржаво-оранжевый (`brand`) используется как редкий акцент: знак, главная активная кнопка,
//! индикатор активной генерации. Красный (`err` / `control-live`) — для удаления и ошибок.
use eframe::egui::{self, Color32};
use serde_json::Value;
use std::sync::OnceLock;

const PALETTE_JSON: &str = include_str!("../../assets/kaic-palette.json");
const ACTIVE_THEME_ID: &str = "kaic-gui-theme";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GuiTheme {
    #[default]
    Carbon,
    Bone,
}

impl GuiTheme {
    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "bone" | "light" => Self::Bone,
            _ => Self::Carbon,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Carbon => "carbon",
            Self::Bone => "bone",
        }
    }

    pub fn is_light(self) -> bool {
        matches!(self, Self::Bone)
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Carbon => Self::Bone,
            Self::Bone => Self::Carbon,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct KaicPalette {
    pub surface_0: Color32,
    pub surface_1: Color32,
    pub surface_2: Color32,
    pub line: Color32,
    pub line_strong: Color32,
    pub ink: Color32,
    pub ink_muted: Color32,
    pub brand: Color32,
    pub brand_text: Color32,
    pub on_brand: Color32,
    pub ceramic_200: Color32,
    pub selection: Color32,
    #[allow(dead_code)]
    pub local: Color32,
    #[allow(dead_code)]
    pub cloud: Color32,
    #[allow(dead_code)]
    pub agent_3: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub err: Color32,
}

impl KaicPalette {
    /// Тёплый керамический акцент без синих/голубых оттенков (`#F0C9AE` на тёмном, `#A8431B` на светлом).
    pub fn warm_accent(&self) -> Color32 {
        if self.surface_0.r() > 180 {
            self.brand_text
        } else {
            self.ceramic_200
        }
    }

    /// Фирменный цвет агента 1..4 в тёплой палитре KAIC (всегда подписывать именем агента).
    pub fn agent_color(&self, slot: u8) -> Color32 {
        match slot % 4 {
            0 => self.brand_text,    // #E8784A
            1 => self.warm_accent(), // #F0C9AE / #A8431B
            2 => self.warn,          // #E5AE45 / #7E5500
            _ => self.brand,         // #D2602C
        }
    }
}

fn parse_hex(hex: &str) -> Color32 {
    let h = hex.trim().trim_start_matches('#');
    let r = u8::from_str_radix(&h[0..2], 16).expect("valid hex R");
    let g = u8::from_str_radix(&h[2..4], 16).expect("valid hex G");
    let b = u8::from_str_radix(&h[4..6], 16).expect("valid hex B");
    Color32::from_rgb(r, g, b)
}

fn find_token(v: &Value, section: &str, name: &str, field: &str) -> Color32 {
    let hex = v[section]
        .as_array()
        .and_then(|arr| arr.iter().find(|e| e["name"].as_str() == Some(name)))
        .and_then(|e| e[field].as_str())
        .unwrap_or_else(|| panic!("Токен {section}.{name}.{field} не найден в kaic-palette.json"));
    parse_hex(hex)
}

fn load_palette(field: &str) -> KaicPalette {
    let v: Value = serde_json::from_str(PALETTE_JSON).expect("Некорректный JSON kaic-palette.json");
    KaicPalette {
        surface_0: find_token(&v, "ui", "surface-0", field),
        surface_1: find_token(&v, "ui", "surface-1", field),
        surface_2: find_token(&v, "ui", "surface-2", field),
        line: find_token(&v, "ui", "line", field),
        line_strong: find_token(&v, "ui", "line-strong", field),
        ink: find_token(&v, "ui", "ink", field),
        ink_muted: find_token(&v, "ui", "ink-muted", field),
        brand: find_token(&v, "ui", "brand", field),
        brand_text: find_token(&v, "ui", "brand-text", field),
        on_brand: find_token(&v, "ui", "on-brand", field),
        ceramic_200: find_token(&v, "primitives", "ceramic-200", "hex"),
        selection: find_token(&v, "ui", "selection", field),
        local: find_token(&v, "states", "model-local", field),
        cloud: find_token(&v, "states", "model-cloud", field),
        agent_3: find_token(&v, "agents", "agent-3", field),
        ok: find_token(&v, "states", "signal-ok", field),
        warn: find_token(&v, "states", "signal-warn", field),
        err: find_token(&v, "states", "signal-error", field),
    }
}

pub fn p() -> &'static KaicPalette {
    static PALETTE: OnceLock<KaicPalette> = OnceLock::new();
    PALETTE.get_or_init(|| load_palette("dark"))
}

pub fn bone() -> &'static KaicPalette {
    static PALETTE: OnceLock<KaicPalette> = OnceLock::new();
    PALETTE.get_or_init(|| load_palette("light"))
}

pub fn for_theme(theme: GuiTheme) -> &'static KaicPalette {
    match theme {
        GuiTheme::Carbon => p(),
        GuiTheme::Bone => bone(),
    }
}

pub fn current_theme(ctx: &egui::Context) -> GuiTheme {
    ctx.data(|d| {
        d.get_temp::<GuiTheme>(egui::Id::new(ACTIVE_THEME_ID))
            .unwrap_or(GuiTheme::Carbon)
    })
}

pub fn set_current_theme(ctx: &egui::Context, theme: GuiTheme) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(ACTIVE_THEME_ID), theme));
}

pub fn active(ctx: &egui::Context) -> &'static KaicPalette {
    for_theme(current_theme(ctx))
}

#[cfg_attr(not(test), allow(dead_code))]
pub const SURFACE_0: Color32 = Color32::from_rgb(0x0B, 0x0B, 0x0C);
#[cfg_attr(not(test), allow(dead_code))]
pub const SURFACE_1: Color32 = Color32::from_rgb(0x14, 0x14, 0x16);
#[cfg_attr(not(test), allow(dead_code))]
pub const SURFACE_2: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x20);
#[cfg_attr(not(test), allow(dead_code))]
pub const LINE: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x2F);
#[cfg_attr(not(test), allow(dead_code))]
pub const LINE_STRONG: Color32 = Color32::from_rgb(0x6E, 0x6E, 0x76);
#[cfg_attr(not(test), allow(dead_code))]
pub const INK: Color32 = Color32::from_rgb(0xF4, 0xF1, 0xEC);
#[cfg_attr(not(test), allow(dead_code))]
pub const INK_MUTED: Color32 = Color32::from_rgb(0xA8, 0xA6, 0xA2);
#[cfg_attr(not(test), allow(dead_code))]
pub const BRAND: Color32 = Color32::from_rgb(0xD2, 0x60, 0x2C);
#[cfg_attr(not(test), allow(dead_code))]
pub const ON_BRAND: Color32 = Color32::from_rgb(0x0B, 0x0B, 0x0C);
#[cfg_attr(not(test), allow(dead_code))]
pub const CERAMIC_200: Color32 = Color32::from_rgb(0xF0, 0xC9, 0xAE);
#[cfg_attr(not(test), allow(dead_code))]
pub const SELECTION: Color32 = Color32::from_rgb(0x2D, 0x1A, 0x10);
#[cfg_attr(not(test), allow(dead_code))]
pub const LOCAL: Color32 = Color32::from_rgb(0x5F, 0xC2, 0xB0);
#[cfg_attr(not(test), allow(dead_code))]
pub const OK: Color32 = Color32::from_rgb(0x5D, 0xB5, 0x7A);
#[cfg_attr(not(test), allow(dead_code))]
pub const WARN: Color32 = Color32::from_rgb(0xE5, 0xAE, 0x45);
#[cfg_attr(not(test), allow(dead_code))]
pub const ERR: Color32 = Color32::from_rgb(0xF2, 0x64, 0x5F);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_loads_from_kaic_json_and_matches_tokens() {
        let pal = p();
        assert_eq!(pal.surface_0, SURFACE_0);
        assert_eq!(pal.surface_1, SURFACE_1);
        assert_eq!(pal.surface_2, SURFACE_2);
        assert_eq!(pal.line, LINE);
        assert_eq!(pal.line_strong, LINE_STRONG);
        assert_eq!(pal.ink, INK);
        assert_eq!(pal.ink_muted, INK_MUTED);
        assert_eq!(pal.brand, BRAND);
        assert_eq!(pal.on_brand, ON_BRAND);
        assert_eq!(pal.ceramic_200, CERAMIC_200);
        assert_eq!(pal.selection, SELECTION);
        assert_eq!(pal.local, LOCAL);
        assert_eq!(pal.ok, OK);
        assert_eq!(pal.warn, WARN);
        assert_eq!(pal.err, ERR);
    }

    #[test]
    fn bone_palette_loads_official_light_tokens() {
        let b = bone();
        assert_eq!(b.surface_0, Color32::from_rgb(0xF4, 0xF1, 0xEC));
        assert_eq!(b.surface_1, Color32::from_rgb(0xFB, 0xF9, 0xF6));
        assert_eq!(b.surface_2, Color32::from_rgb(0xEA, 0xE5, 0xDC));
        assert_eq!(b.line, Color32::from_rgb(0xD6, 0xCF, 0xC4));
        assert_eq!(b.ink, Color32::from_rgb(0x0B, 0x0B, 0x0C));
        assert_eq!(b.brand, Color32::from_rgb(0xD2, 0x60, 0x2C));
        assert_eq!(b.brand_text, Color32::from_rgb(0xA8, 0x43, 0x1B));
        assert_eq!(b.local, Color32::from_rgb(0x1A, 0x6E, 0x61));
        assert_eq!(b.cloud, Color32::from_rgb(0x2F, 0x5F, 0xC0));
        assert_eq!(b.ok, Color32::from_rgb(0x27, 0x6B, 0x3E));
        assert_eq!(b.err, Color32::from_rgb(0xB8, 0x30, 0x2C));

        let ctx = egui::Context::default();
        assert_eq!(active(&ctx).surface_0, p().surface_0);
        set_current_theme(&ctx, GuiTheme::Bone);
        assert_eq!(active(&ctx).surface_0, b.surface_0);
    }
}
