//! Подсистема зрения KAIC Vision (Set-of-Mark координатная сетка, кроп/зум региона,
//! оптимизация под VLM и мультимодальная доставка для Codex/OpenAI/Anthropic/Ollama).

use super::dynamic_desktop::UiTarget;
use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, imageops::FilterType};
use serde_json::{Value, json};
use std::io::{Cursor, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Максимальная сторона изображения, передаваемого VLM по умолчанию.
const MAX_VLM_DIM: u32 = 1280;
const THUMB_W: usize = 64;
const THUMB_H: usize = 36;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureDetail {
    Low,
    #[default]
    Normal,
    High,
}

impl CaptureDetail {
    pub fn parse_opt(raw: Option<&str>, has_region: bool) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("low") => Self::Low,
            Some("high") => Self::High,
            Some("normal") => Self::Normal,
            _ if has_region => Self::High,
            _ => Self::Normal,
        }
    }

    pub fn max_dim(self) -> u32 {
        match self {
            Self::Low => 960,
            Self::Normal => MAX_VLM_DIM,
            Self::High => 1600,
        }
    }
}

pub struct VisionCapture {
    pub path: PathBuf,
    pub screen_w: u32,
    pub screen_h: u32,
    pub origin_x: u32,
    pub origin_y: u32,
    pub capture_w: u32,
    pub capture_h: u32,
    pub grid_step: u32,
    pub capture_ms: u64,
    pub frame_thumb: Vec<u8>,
    pub ui_targets: Vec<UiTarget>,
    pub diff_from_prev_pct: Option<f32>,
    pub context_summary: String,
}

/// Делает скриншот экрана (или выбранной области `region: [x, y, w, h]`), масштабирует до `MAX_VLM_DIM`,
/// накладывает полупрозрачную координатную сетку Set-of-Mark с реальными экранными координатами
/// и собирает компактный контекст окон и раскладки.
pub fn capture_annotated_screen(
    region: Option<[u32; 4]>,
    draw_grid: bool,
) -> Result<VisionCapture> {
    capture_annotated_screen_with_cancel(region, draw_grid, &Cancel::default())
}

pub(super) fn capture_annotated_screen_with_cancel(
    region: Option<[u32; 4]>,
    draw_grid: bool,
    cancel: &Cancel,
) -> Result<VisionCapture> {
    capture_desktop_observation(region, draw_grid, false, None, None, cancel)
}

/// Полное наблюдение рабочего стола: быстрый PPM-захват (~25 мс), perceptual-миниатюра,
/// diff к предыдущему кадру, Set-of-Mark `[1]..[N]` из AT-SPI2 и маркер курсора.
pub fn capture_desktop_observation(
    region: Option<[u32; 4]>,
    draw_grid: bool,
    include_ui_targets: bool,
    last_pointer: Option<(i32, i32)>,
    prev_thumb: Option<&[u8]>,
    cancel: &Cancel,
) -> Result<VisionCapture> {
    let detail = CaptureDetail::parse_opt(None, region.is_some());
    capture_desktop_observation_with_detail(
        region,
        draw_grid,
        include_ui_targets,
        detail,
        last_pointer,
        prev_thumb,
        cancel,
    )
}

pub fn capture_desktop_observation_with_detail(
    region: Option<[u32; 4]>,
    draw_grid: bool,
    include_ui_targets: bool,
    detail: CaptureDetail,
    last_pointer: Option<(i32, i32)>,
    prev_thumb: Option<&[u8]>,
    cancel: &Cancel,
) -> Result<VisionCapture> {
    let t0 = Instant::now();
    let (screen_w, screen_h) = super::uinput_linux::detect_screen_size();
    let (origin_x, origin_y, capture_w, capture_h) = if let Some([rx, ry, rw, rh]) = region {
        let x = rx.min(screen_w.saturating_sub(16));
        let y = ry.min(screen_h.saturating_sub(16));
        let w = rw.clamp(32, screen_w.saturating_sub(x).max(32));
        let h = rh.clamp(32, screen_h.saturating_sub(y).max(32));
        (x, y, w, h)
    } else {
        (0, 0, screen_w, screen_h)
    };

    let mut img = grab_raw_image(
        region.map(|_| (origin_x, origin_y, capture_w, capture_h)),
        cancel,
    )?;
    let frame_thumb = compute_frame_thumb(&img);
    let diff_from_prev_pct = prev_thumb.map(|prev| frame_diff_percent(prev, &frame_thumb));

    let focused_hint = super::dynamic_desktop::query_compositor_windows_structured()
        .into_iter()
        .find(|w| w.is_focused)
        .map(|w| {
            if !w.app_id.trim().is_empty() {
                w.app_id
            } else {
                w.title
            }
        });
    let ui_targets = if include_ui_targets {
        super::dynamic_desktop::query_atspi_ui_targets_for_focus(
            screen_w,
            screen_h,
            60,
            focused_hint.as_deref(),
            cancel,
        )
    } else {
        Vec::new()
    };

    // Адаптивное масштабирование (low=960, normal=1280, high=1600) с сохранением реальных координат.
    let max_dim = detail.max_dim();
    let (iw, ih) = img.dimensions();
    if iw > max_dim || ih > max_dim {
        let scale = (max_dim as f32 / iw as f32).min(max_dim as f32 / ih as f32);
        let nw = ((iw as f32 * scale).round() as u32).max(1);
        let nh = ((ih as f32 * scale).round() as u32).max(1);
        img = DynamicImage::ImageRgb8(img)
            .resize_exact(nw, nh, FilterType::Triangle)
            .to_rgb8();
    }

    let grid_step = choose_grid_step(capture_w, capture_h);
    if draw_grid {
        draw_coordinate_grid(
            &mut img, origin_x, origin_y, capture_w, capture_h, grid_step,
        );
    }
    if !ui_targets.is_empty() {
        draw_ui_targets(
            &mut img,
            &ui_targets,
            origin_x,
            origin_y,
            capture_w,
            capture_h,
        );
    }
    if let Some((px, py)) = last_pointer {
        draw_pointer_crosshair(&mut img, px, py, origin_x, origin_y, capture_w, capture_h);
    }

    let path = save_private_jpeg(&img, cancel)?;
    let capture_ms = t0.elapsed().as_millis() as u64;
    let mut context_summary = build_screen_context_summary(
        screen_w, screen_h, origin_x, origin_y, capture_w, capture_h, grid_step, draw_grid,
    );
    context_summary.push_str(&format!("\nЗахват: {capture_ms} мс."));
    if let Some(diff) = diff_from_prev_pct {
        context_summary.push_str(&format!(" Изменение экрана: {diff:.1}%."));
    }
    if !ui_targets.is_empty() {
        context_summary.push_str(&format!("\nUI-элементы (AT-SPI2): {}", ui_targets.len()));
    }

    Ok(VisionCapture {
        path,
        screen_w,
        screen_h,
        origin_x,
        origin_y,
        capture_w,
        capture_h,
        grid_step,
        capture_ms,
        frame_thumb,
        ui_targets,
        diff_from_prev_pct,
        context_summary,
    })
}

fn save_private_jpeg(img: &RgbImage, cancel: &Cancel) -> Result<PathBuf> {
    let mut jpeg_buf = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(img.clone())
        .write_to(&mut jpeg_buf, ImageFormat::Jpeg)
        .context("Не удалось закодировать аннотированный JPEG скриншот")?;
    if cancel.is_cancelled() {
        bail!("Захват экрана отменён");
    }
    let path = std::env::temp_dir().join(format!("kaic-vision-{}.jpg", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .context("Не удалось создать приватный файл скриншота")?;
    if let Err(error) = file.write_all(jpeg_buf.get_ref()) {
        let _ = std::fs::remove_file(&path);
        return Err(error).context("Не удалось сохранить скриншот");
    }
    Ok(path)
}

/// Чистый Rust-парсер бинарного PPM (`P6`, 8-bit RGB, пропускает `#`-комментарии).
pub fn parse_ppm_p6(bytes: &[u8]) -> Result<RgbImage> {
    let mut idx = 0usize;
    let next_token = |data: &[u8], pos: &mut usize| -> Result<String> {
        loop {
            while *pos < data.len() && data[*pos].is_ascii_whitespace() {
                *pos += 1;
            }
            if *pos < data.len() && data[*pos] == b'#' {
                while *pos < data.len() && data[*pos] != b'\n' {
                    *pos += 1;
                }
                continue;
            }
            break;
        }
        let start = *pos;
        while *pos < data.len() && !data[*pos].is_ascii_whitespace() && data[*pos] != b'#' {
            *pos += 1;
        }
        if *pos == start {
            bail!("Неожиданный конец заголовка PPM");
        }
        Ok(String::from_utf8_lossy(&data[start..*pos]).into_owned())
    };

    let magic = next_token(bytes, &mut idx)?;
    if magic != "P6" {
        bail!("Неподдерживаемый формат PPM `{magic}` (ожидается P6)");
    }
    let w: u32 = next_token(bytes, &mut idx)?
        .parse()
        .context("Некорректная ширина PPM")?;
    let h: u32 = next_token(bytes, &mut idx)?
        .parse()
        .context("Некорректная высота PPM")?;
    let maxval: u32 = next_token(bytes, &mut idx)?
        .parse()
        .context("Некорректный maxval PPM")?;
    if maxval != 255 || w == 0 || h == 0 {
        bail!("Неподдерживаемые параметры PPM ({w}x{h}, maxval={maxval})");
    }
    if idx >= bytes.len() || !bytes[idx].is_ascii_whitespace() {
        bail!("В PPM отсутствует разделитель перед пиксельными данными");
    }
    idx += 1;
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(3))
        .context("Переполнение размера буфера PPM")?;
    if bytes.len().saturating_sub(idx) < expected {
        bail!(
            "Буфер PPM усечён ({} < {expected} байт)",
            bytes.len().saturating_sub(idx)
        );
    }
    RgbImage::from_raw(w, h, bytes[idx..idx + expected].to_vec())
        .context("Не удалось создать RgbImage из PPM")
}

fn grab_raw_image(region: Option<(u32, u32, u32, u32)>, cancel: &Cancel) -> Result<RgbImage> {
    let mut ppm_cmd = Command::new("grim");
    ppm_cmd.args(["-t", "ppm"]);
    if let Some((x, y, w, h)) = region {
        ppm_cmd.arg("-g").arg(format!("{x},{y} {w}x{h}"));
    }
    ppm_cmd.arg("-");
    if let Ok((status, output)) = crate::process::capture_interruptible(
        ppm_cmd,
        Duration::from_secs(5),
        48 * 1024 * 1024,
        || cancel.is_cancelled(),
    ) && status.success()
        && let Ok(img) = parse_ppm_p6(&output)
    {
        return Ok(img);
    }

    let raw_bytes = grab_raw_png_bytes(region, cancel)?;
    Ok(image::load_from_memory(&raw_bytes)
        .context("Не удалось декодировать скриншот экрана")?
        .to_rgb8())
}

/// Вычисляет компактную 64×36 grayscale-миниатюру для быстрого сравнения кадров.
pub fn compute_frame_thumb(img: &RgbImage) -> Vec<u8> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(THUMB_W * THUMB_H);
    for ty in 0..THUMB_H {
        let y0 = (ty * h as usize) / THUMB_H;
        let y1 = (((ty + 1) * h as usize) / THUMB_H)
            .max(y0 + 1)
            .min(h as usize);
        for tx in 0..THUMB_W {
            let x0 = (tx * w as usize) / THUMB_W;
            let x1 = (((tx + 1) * w as usize) / THUMB_W)
                .max(x0 + 1)
                .min(w as usize);
            let mut sum = 0u64;
            let mut count = 0u64;
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = img.get_pixel(x as u32, y as u32);
                    // luma approximation
                    sum += (p[0] as u64 * 299 + p[1] as u64 * 587 + p[2] as u64 * 114) / 1000;
                    count += 1;
                }
            }
            out.push((sum / count.max(1)) as u8);
        }
    }
    out
}

/// Возвращает долю (0.0..=100.0%) ячеек миниатюры с разницей яркости > 12.
pub fn frame_diff_percent(prev: &[u8], curr: &[u8]) -> f32 {
    let n = prev.len().min(curr.len());
    if n == 0 {
        return 0.0;
    }
    let changed = prev[..n]
        .iter()
        .zip(&curr[..n])
        .filter(|(a, b)| a.abs_diff(**b) > 12)
        .count();
    (changed as f32 * 100.0) / (n as f32)
}

pub fn capture_frame_thumb_fast(cancel: &Cancel) -> Result<Vec<u8>> {
    let img = grab_raw_image(None, cancel)?;
    Ok(compute_frame_thumb(&img))
}

/// Рисует рамки Set-of-Mark и числовые бейджи `[1]..[N]` для интерактивных UI-элементов.
pub fn draw_ui_targets(
    img: &mut RgbImage,
    targets: &[UiTarget],
    origin_x: u32,
    origin_y: u32,
    capture_w: u32,
    capture_h: u32,
) {
    let (iw, ih) = img.dimensions();
    if iw < 16 || ih < 16 || capture_w == 0 || capture_h == 0 {
        return;
    }
    let border = Rgb([234, 88, 12]);
    let badge_bg = Rgb([234, 88, 12]);
    let badge_fg = Rgb([255, 255, 255]);
    let end_x = origin_x.saturating_add(capture_w);
    let end_y = origin_y.saturating_add(capture_h);

    for t in targets {
        let tx1 = t.x.saturating_add(t.w);
        let ty1 = t.y.saturating_add(t.h);
        if tx1 <= origin_x || t.x >= end_x || ty1 <= origin_y || t.y >= end_y {
            continue;
        }
        let sx0 = t.x.max(origin_x) - origin_x;
        let sy0 = t.y.max(origin_y) - origin_y;
        let sx1 = tx1.min(end_x) - origin_x;
        let sy1 = ty1.min(end_y) - origin_y;
        let px0 = (((sx0 as f32 / capture_w as f32) * (iw.saturating_sub(1) as f32)).round()
            as u32)
            .min(iw - 1);
        let py0 = (((sy0 as f32 / capture_h as f32) * (ih.saturating_sub(1) as f32)).round()
            as u32)
            .min(ih - 1);
        let px1 = (((sx1 as f32 / capture_w as f32) * (iw.saturating_sub(1) as f32)).round()
            as u32)
            .min(iw - 1);
        let py1 = (((sy1 as f32 / capture_h as f32) * (ih.saturating_sub(1) as f32)).round()
            as u32)
            .min(ih - 1);
        if px1 <= px0 + 2 || py1 <= py0 + 2 {
            continue;
        }
        for px in px0..=px1 {
            blend_pixel(img, px, py0, border, 0.85);
            blend_pixel(img, px, py1, border, 0.85);
        }
        for py in py0..=py1 {
            blend_pixel(img, px0, py, border, 0.85);
            blend_pixel(img, px1, py, border, 0.85);
        }
        draw_label(img, px0, py0, &t.id.to_string(), badge_bg, badge_fg);
    }
}

/// Рисует контрастное перекрестие в последней позиции курсора агента.
pub fn draw_pointer_crosshair(
    img: &mut RgbImage,
    screen_x: i32,
    screen_y: i32,
    origin_x: u32,
    origin_y: u32,
    capture_w: u32,
    capture_h: u32,
) {
    let (iw, ih) = img.dimensions();
    if iw < 16 || ih < 16 || capture_w == 0 || capture_h == 0 {
        return;
    }
    if screen_x < origin_x as i32
        || screen_y < origin_y as i32
        || screen_x >= (origin_x + capture_w) as i32
        || screen_y >= (origin_y + capture_h) as i32
    {
        return;
    }
    let rx = (screen_x - origin_x as i32) as f32 / capture_w as f32;
    let ry = (screen_y - origin_y as i32) as f32 / capture_h as f32;
    let cx = (rx * iw.saturating_sub(1) as f32).round() as i32;
    let cy = (ry * ih.saturating_sub(1) as f32).round() as i32;
    let ring = Rgb([56, 189, 248]);
    let core = Rgb([250, 250, 249]);
    for d in -10i32..=10 {
        let px = cx + d;
        let py = cy + d;
        if px >= 0 && px < iw as i32 {
            img.put_pixel(px as u32, cy as u32, ring);
        }
        if py >= 0 && py < ih as i32 {
            img.put_pixel(cx as u32, py as u32, ring);
        }
    }
    for dy in -1i32..=1 {
        for dx in -1i32..=1 {
            let px = cx + dx;
            let py = cy + dy;
            if px >= 0 && py >= 0 && px < iw as i32 && py < ih as i32 {
                img.put_pixel(px as u32, py as u32, core);
            }
        }
    }
}

fn draw_line(img: &mut RgbImage, x0: i32, y0: i32, x1: i32, y1: i32, color: Rgb<u8>, dashed: bool) {
    let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
    for i in 0..=steps {
        if dashed && (i / 6) % 2 == 1 {
            continue;
        }
        let px = x0 + ((x1 - x0) * i) / steps;
        let py = y0 + ((y1 - y0) * i) / steps;
        if px >= 0 && py >= 0 && (px as u32) < img.width() && (py as u32) < img.height() {
            img.put_pixel(px as u32, py as u32, color);
        }
    }
}

/// Строит безопасный dry-run превью-скриншот запланированных кликов/перетаскиваний без вызова `/dev/uinput`.
pub fn render_dry_run_preview(
    steps: &[Value],
    targets: &[UiTarget],
    cancel: &Cancel,
) -> Result<VisionCapture> {
    let t0 = Instant::now();
    let (screen_w, screen_h) = super::uinput_linux::detect_screen_size();
    let mut img = grab_raw_image(None, cancel)?;
    let frame_thumb = compute_frame_thumb(&img);
    let (iw, ih) = img.dimensions();
    if iw > MAX_VLM_DIM || ih > MAX_VLM_DIM {
        let scale = (MAX_VLM_DIM as f32 / iw as f32).min(MAX_VLM_DIM as f32 / ih as f32);
        let nw = ((iw as f32 * scale).round() as u32).max(1);
        let nh = ((ih as f32 * scale).round() as u32).max(1);
        img = DynamicImage::ImageRgb8(img)
            .resize_exact(nw, nh, FilterType::Triangle)
            .to_rgb8();
    }
    let (sw, sh) = img.dimensions();
    let to_px = |x: i32, y: i32| -> (i32, i32) {
        let px = ((x.clamp(0, screen_w as i32) as f32 / screen_w.max(1) as f32)
            * sw.saturating_sub(1) as f32)
            .round() as i32;
        let py = ((y.clamp(0, screen_h as i32) as f32 / screen_h.max(1) as f32)
            * sh.saturating_sub(1) as f32)
            .round() as i32;
        (px, py)
    };
    let marker = Rgb([234, 88, 12]);
    let fg = Rgb([255, 255, 255]);
    for (idx, step) in steps.iter().enumerate() {
        let action = step["action"].as_str().unwrap_or("");
        let point = match action {
            "click_target" => {
                let tid = step["target_id"].as_u64().map(|n| n as usize);
                let q = step["query"].as_str();
                super::dynamic_desktop::find_ui_target(targets, tid, q).map(UiTarget::center)
            }
            "move_to" | "click_at" | "double_click_at" | "triple_click_at" | "hover_at"
            | "scroll_at" | "drag_drop" => match (step["x"].as_i64(), step["y"].as_i64()) {
                (Some(x), Some(y)) => Some((x as i32, y as i32)),
                _ => None,
            },
            _ => None,
        };
        if let Some((x, y)) = point {
            let (px, py) = to_px(x, y);
            draw_pointer_crosshair(&mut img, x, y, 0, 0, screen_w, screen_h);
            draw_label(
                &mut img,
                (px.max(0) as u32).saturating_add(6),
                (py.max(0) as u32).saturating_add(6),
                &(idx + 1).to_string(),
                marker,
                fg,
            );
            if action == "drag_drop"
                && let (Some(tx), Some(ty)) = (step["to_x"].as_i64(), step["to_y"].as_i64())
            {
                let (ptx, pty) = to_px(tx as i32, ty as i32);
                draw_line(&mut img, px, py, ptx, pty, marker, true);
                draw_pointer_crosshair(&mut img, tx as i32, ty as i32, 0, 0, screen_w, screen_h);
            }
        }
    }
    let path = save_private_jpeg(&img, cancel)?;
    let capture_ms = t0.elapsed().as_millis() as u64;
    Ok(VisionCapture {
        path,
        screen_w,
        screen_h,
        origin_x: 0,
        origin_y: 0,
        capture_w: screen_w,
        capture_h: screen_h,
        grid_step: choose_grid_step(screen_w, screen_h),
        capture_ms,
        frame_thumb,
        ui_targets: targets.to_vec(),
        diff_from_prev_pct: None,
        context_summary: format!("Dry-run превью ({} шагов, {capture_ms} мс).", steps.len()),
    })
}

fn grab_raw_png_bytes(region: Option<(u32, u32, u32, u32)>, cancel: &Cancel) -> Result<Vec<u8>> {
    let mut cmd = Command::new("grim");
    cmd.args(["-t", "png"]);
    if let Some((x, y, w, h)) = region {
        cmd.arg("-g").arg(format!("{x},{y} {w}x{h}"));
    }
    cmd.arg("-");
    let (status, output) = crate::process::capture_interruptible(
        cmd,
        Duration::from_secs(5),
        32 * 1024 * 1024,
        || cancel.is_cancelled(),
    )
    .context("Не удалось захватить экран Wayland через `grim`")?;
    if !status.success() || output.is_empty() {
        bail!("`grim` не смог захватить экран (проверьте Wayland-сессию)");
    }
    Ok(output)
}

fn choose_grid_step(capture_w: u32, capture_h: u32) -> u32 {
    let max_span = capture_w.max(capture_h);
    if max_span >= 1400 {
        200
    } else if max_span >= 700 {
        100
    } else {
        50
    }
}

/// Накладывает координатную сетку Set-of-Mark с подписями реальных экранных координат `x` / `y`.
pub fn draw_coordinate_grid(
    img: &mut RgbImage,
    origin_x: u32,
    origin_y: u32,
    capture_w: u32,
    capture_h: u32,
    step: u32,
) {
    let (iw, ih) = img.dimensions();
    if iw < 32 || ih < 32 || capture_w == 0 || capture_h == 0 || step == 0 {
        return;
    }

    let line_color = Rgb([234, 88, 12]); // фирменный KAIC #EA580C
    let label_bg = Rgb([18, 16, 15]);
    let label_fg = Rgb([255, 240, 224]);

    let first_x = ((origin_x + step - 1) / step) * step;
    let end_x = origin_x + capture_w;
    let mut sx = first_x;
    while sx < end_x {
        let px = (((sx - origin_x) as f32 / capture_w as f32) * (iw.saturating_sub(1) as f32))
            .round() as u32;
        if px < iw {
            for py in 0..ih {
                blend_pixel(img, px, py, line_color, 0.32);
            }
            let txt = sx.to_string();
            draw_label(img, px.saturating_add(3), 3, &txt, label_bg, label_fg);
        }
        sx += step;
    }

    let first_y = ((origin_y + step - 1) / step) * step;
    let end_y = origin_y + capture_h;
    let mut sy = first_y;
    while sy < end_y {
        let py = (((sy - origin_y) as f32 / capture_h as f32) * (ih.saturating_sub(1) as f32))
            .round() as u32;
        if py < ih {
            for px in 0..iw {
                blend_pixel(img, px, py, line_color, 0.32);
            }
            let txt = sy.to_string();
            draw_label(img, 3, py.saturating_add(3), &txt, label_bg, label_fg);
        }
        sy += step;
    }
}

fn blend_pixel(img: &mut RgbImage, x: u32, y: u32, fg: Rgb<u8>, alpha: f32) {
    if x >= img.width() || y >= img.height() {
        return;
    }
    let bg = img.get_pixel(x, y);
    let inv = 1.0 - alpha;
    let r = (bg[0] as f32 * inv + fg[0] as f32 * alpha).round() as u8;
    let g = (bg[1] as f32 * inv + fg[1] as f32 * alpha).round() as u8;
    let b = (bg[2] as f32 * inv + fg[2] as f32 * alpha).round() as u8;
    img.put_pixel(x, y, Rgb([r, g, b]));
}

fn draw_label(img: &mut RgbImage, x0: u32, y0: u32, text: &str, bg: Rgb<u8>, fg: Rgb<u8>) {
    let char_w = 4u32;
    let total_w = (text.len() as u32) * char_w + 3;
    let total_h = 9u32;
    if x0 + total_w >= img.width() || y0 + total_h >= img.height() {
        return;
    }
    for dy in 0..total_h {
        for dx in 0..total_w {
            blend_pixel(img, x0 + dx, y0 + dy, bg, 0.80);
        }
    }
    let mut cx = x0 + 2;
    for ch in text.chars() {
        let glyph = digit_glyph_3x5(ch);
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3u32 {
                if (bits >> (2 - col)) & 1 == 1 {
                    img.put_pixel(cx + col, y0 + 2 + row as u32, fg);
                }
            }
        }
        cx += char_w;
    }
}

fn digit_glyph_3x5(ch: char) -> [u8; 5] {
    match ch {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b010, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        ',' => [0b000, 0b000, 0b000, 0b010, 0b100],
        _ => [0b000, 0b000, 0b000, 0b000, 0b000],
    }
}

#[allow(clippy::too_many_arguments)]
fn build_screen_context_summary(
    screen_w: u32,
    screen_h: u32,
    origin_x: u32,
    origin_y: u32,
    capture_w: u32,
    capture_h: u32,
    grid_step: u32,
    draw_grid: bool,
) -> String {
    let mut out = if origin_x == 0
        && origin_y == 0
        && capture_w == screen_w
        && capture_h == screen_h
    {
        format!(
            "Экран: {screen_w}x{screen_h} (полный скриншот{}).",
            if draw_grid {
                format!(
                    ", оранжевая координатная сетка каждые {grid_step}px в реальных координатах экрана"
                )
            } else {
                String::new()
            }
        )
    } else {
        format!(
            "Экран: {screen_w}x{screen_h}, зум-область: x={origin_x}..{}, y={origin_y}..{} ({capture_w}x{capture_h}{}).",
            origin_x + capture_w,
            origin_y + capture_h,
            if draw_grid {
                format!(", сетка {grid_step}px в глобальных координатах")
            } else {
                String::new()
            }
        )
    };

    if let Ok(win_text) = super::uinput_linux::list_compositor_windows() {
        let mut wins = Vec::new();
        let mut cur_id = String::new();
        let mut cur_title = String::new();
        let mut cur_app = String::new();
        let mut cur_focused = false;
        let flush = |wins: &mut Vec<String>,
                     id: &mut String,
                     title: &mut String,
                     app: &mut String,
                     focused: &mut bool| {
            if !id.is_empty() {
                let mark = if *focused { " [FOCUSED]" } else { "" };
                wins.push(format!("  - ID {id}{mark}: app={app} title={title}"));
            }
            id.clear();
            title.clear();
            app.clear();
            *focused = false;
        };
        for raw in win_text.lines() {
            let l = raw.trim();
            if let Some(rest) = l.strip_prefix("Window ID ") {
                flush(
                    &mut wins,
                    &mut cur_id,
                    &mut cur_title,
                    &mut cur_app,
                    &mut cur_focused,
                );
                cur_id = rest.trim_end_matches(':').trim().to_string();
                cur_focused = rest.contains("(focused)");
            } else if let Some(t) = l.strip_prefix("Title:") {
                cur_title = t.trim().to_string();
            } else if let Some(a) = l.strip_prefix("App ID:") {
                cur_app = a.trim().to_string();
            } else if l.contains("Is focused: yes") {
                cur_focused = true;
            }
        }
        flush(
            &mut wins,
            &mut cur_id,
            &mut cur_title,
            &mut cur_app,
            &mut cur_focused,
        );
        if !wins.is_empty() {
            let body = wins
                .iter()
                .take(12)
                .map(|w| super::dynamic_desktop::sanitize_untrusted_ui_text(w, 120))
                .collect::<Vec<_>>()
                .join("\n");
            out.push('\n');
            out.push_str(&super::dynamic_desktop::format_untrusted_desktop_block(
                "windows", &body,
            ));
            out.push('\n');
        }
    }
    out
}

pub fn latest_vision_image_path(messages: &[Value]) -> Option<PathBuf> {
    messages
        .iter()
        .rev()
        .filter_map(|m| m["kaic_image_path"].as_str())
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

pub(crate) const PHOTO_PATHS: &str = "kaic_photo_paths";

pub(crate) fn agent_message(message: &crate::storage::Message) -> Value {
    let mut wire = json!({"role": message.role, "content": message.content});
    let photos: Vec<_> = message
        .media
        .iter()
        .filter(|media| media.kind == "image")
        .map(|media| &media.path)
        .collect();
    if message.role == "user" && !photos.is_empty() {
        wire[PHOTO_PATHS] = json!(photos);
    }
    wire
}

#[derive(Clone, Copy)]
pub(crate) enum PhotoFormat {
    OpenAi,
    Anthropic,
    Ollama,
}

pub(crate) fn encode_user_photos(messages: &mut [Value], format: PhotoFormat) -> Result<()> {
    use std::io::Read;
    for message in messages {
        let Some(paths) = message.as_object_mut().and_then(|m| m.remove(PHOTO_PATHS)) else {
            continue;
        };
        let paths = paths.as_array().context("Некорректный список фото")?;
        let mut parts = Vec::new();
        if !matches!(format, PhotoFormat::Ollama) {
            parts.push(json!({"type":"text", "text":message["content"]}));
        }
        for path in paths {
            let path = Path::new(path.as_str().context("Некорректный путь фото")?);
            let path = crate::attachments::readable_path(path)?;
            let mut bytes = Vec::new();
            let limit = crate::attachments::MAX_IMAGE_BYTES;
            std::fs::File::open(&path)?
                .take((limit + 1) as u64)
                .read_to_end(&mut bytes)?;
            if bytes.len() > limit {
                bail!("Прикреплённое фото превышает 20 МиБ");
            }
            let mime = match image::guess_format(&bytes) {
                Ok(image::ImageFormat::Png) => "image/png",
                Ok(image::ImageFormat::Jpeg) => "image/jpeg",
                _ => bail!("Вложение должно быть изображением PNG или JPEG"),
            };
            let data = crate::attachments::base64_encode(&bytes);
            parts.push(match format {
                PhotoFormat::OpenAi => json!({"type":"image_url", "image_url":{"url":format!("data:{mime};base64,{data}")}}),
                PhotoFormat::Anthropic => json!({"type":"image", "source":{"type":"base64", "media_type":mime, "data":data}}),
                PhotoFormat::Ollama => json!(data),
            });
        }
        let field = if matches!(format, PhotoFormat::Ollama) {
            "images"
        } else {
            "content"
        };
        message[field] = json!(parts);
    }
    Ok(())
}

pub fn read_image_data_uri(path: &Path) -> Result<(String, &'static str)> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("Не удалось прочитать изображение {}", path.display()))?;
    let mime = if path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
    {
        "image/png"
    } else {
        "image/jpeg"
    };
    let b64 = crate::attachments::base64_encode(&bytes);
    Ok((b64, mime))
}

/// Удаляет служебное поле `kaic_image_path` без прикрепления пикселей (для text-only моделей).
pub fn strip_vision_image_markers(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .cloned()
        .map(|mut m| {
            if let Some(obj) = m.as_object_mut() {
                obj.remove("kaic_image_path");
                obj.remove("kaic_image_caption");
            }
            m
        })
        .collect()
}

/// Очищает служебные поля `kaic_image_path` / `kaic_image_caption` и прикрепляет самый свежий скриншот как
/// мультимодальный `image_url` (OpenAI-compatible / OpenRouter / Gemini / Ollama / LocalLlama).
pub fn prepare_openai_messages_with_vision(messages: &[Value]) -> Vec<Value> {
    let latest_img = messages
        .iter()
        .rev()
        .find_map(|m| {
            let p = m["kaic_image_path"].as_str()?;
            let pb = PathBuf::from(p);
            pb.is_file().then(|| {
                let caption = m["kaic_image_caption"]
                    .as_str()
                    .unwrap_or("[KAIC Vision] Актуальный скриншот экрана с координатной сеткой. Используй координаты сетки (x, y) для точных кликов move_to / click_at.")
                    .to_string();
                (pb, caption)
            })
        });
    let mut cleaned: Vec<Value> = messages
        .iter()
        .cloned()
        .map(|mut m| {
            if let Some(obj) = m.as_object_mut() {
                obj.remove("kaic_image_path");
                obj.remove("kaic_image_caption");
            }
            m
        })
        .collect();
    if let Some((path, caption)) = latest_img
        && let Ok((b64, mime)) = read_image_data_uri(&path)
    {
        cleaned.push(json!({
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": caption
                },
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{mime};base64,{b64}")
                    }
                }
            ]
        }));
    }
    cleaned
}

/// Прикрепляет самый свежий скриншот в формате Anthropic Messages API (`image` + `base64`).
pub fn append_anthropic_vision_block(out_msgs: &mut Vec<Value>, raw_messages: &[Value]) {
    let latest = raw_messages.iter().rev().find_map(|m| {
        let p = m["kaic_image_path"].as_str()?;
        let pb = PathBuf::from(p);
        pb.is_file().then(|| {
            let caption = m["kaic_image_caption"]
                .as_str()
                .unwrap_or("[KAIC Vision] Актуальный скриншот экрана с координатной сеткой. Используй координаты сетки (x, y) для точных кликов move_to / click_at.")
                .to_string();
            (pb, caption)
        })
    });
    if let Some((path, caption)) = latest
        && let Ok((b64, mime)) = read_image_data_uri(&path)
    {
        out_msgs.push(json!({
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime,
                        "data": b64
                    }
                },
                {
                    "type": "text",
                    "text": caption
                }
            ]
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_coordinate_grid_and_attaches_latest_vision_only() {
        let mut img = RgbImage::from_pixel(640, 360, Rgb([20, 20, 20]));
        draw_coordinate_grid(&mut img, 0, 0, 1920, 1080, 200);
        // Проверяем что сетка реально нарисована на картинке (пиксели изменились)
        let changed = img.pixels().any(|p| *p != Rgb([20, 20, 20]));
        assert!(changed);

        let tmp = tempfile::tempdir().unwrap();
        let shot = tmp.path().join("shot.jpg");
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(Vec::new()), ImageFormat::Jpeg)
            .unwrap();
        let mut buf = Cursor::new(Vec::new());
        let sample = RgbImage::from_pixel(64, 36, Rgb([40, 40, 40]));
        DynamicImage::ImageRgb8(sample)
            .write_to(&mut buf, ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(&shot, buf.into_inner()).unwrap();

        let msgs = vec![
            json!({"role": "user", "content": "click ok"}),
            json!({"role": "tool", "tool_call_id": "1", "content": "ok", "kaic_image_path": shot.display().to_string()}),
        ];
        let prepared = prepare_openai_messages_with_vision(&msgs);
        assert_eq!(prepared.len(), 3);
        assert!(prepared[1].get("kaic_image_path").is_none());
        let content = prepared[2]["content"].as_array().unwrap();
        assert_eq!(content[1]["type"], "image_url");
        assert!(
            content[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/jpeg;base64,")
        );
    }

    #[test]
    fn parses_ppm_p6_computes_frame_diff_and_draws_targets_and_crosshair() {
        let mut ppm = b"P6\n# grim comment\n2 2\n255\n".to_vec();
        ppm.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        let img = parse_ppm_p6(&ppm).unwrap();
        assert_eq!(img.dimensions(), (2, 2));
        assert_eq!(*img.get_pixel(0, 0), Rgb([255, 0, 0]));
        assert!(parse_ppm_p6(&ppm[..ppm.len() - 2]).is_err());

        let black = RgbImage::from_pixel(128, 72, Rgb([0, 0, 0]));
        let white = RgbImage::from_pixel(128, 72, Rgb([255, 255, 255]));
        let tb = compute_frame_thumb(&black);
        let tw = compute_frame_thumb(&white);
        assert_eq!(tb.len(), THUMB_W * THUMB_H);
        assert_eq!(frame_diff_percent(&tb, &tb), 0.0);
        assert!((frame_diff_percent(&tb, &tw) - 100.0).abs() < 0.01);

        let mut canvas = RgbImage::from_pixel(320, 180, Rgb([18, 18, 18]));
        let targets = vec![UiTarget {
            id: 1,
            role: "push button".into(),
            name: "OK".into(),
            app: "demo".into(),
            x: 100,
            y: 100,
            w: 200,
            h: 120,
            is_dialog: false,
        }];
        draw_ui_targets(&mut canvas, &targets, 0, 0, 1920, 1080);
        draw_pointer_crosshair(&mut canvas, 960, 540, 0, 0, 1920, 1080);
        assert!(canvas.pixels().any(|p| *p != Rgb([18, 18, 18])));
        assert_eq!(CaptureDetail::parse_opt(Some("low"), false).max_dim(), 960);
        assert_eq!(CaptureDetail::parse_opt(None, true).max_dim(), 1600);
        let stripped = strip_vision_image_markers(&[
            json!({"role":"tool","content":"ok","kaic_image_path":"/tmp/x.jpg"}),
        ]);
        assert!(stripped[0].get("kaic_image_path").is_none());
    }
}
