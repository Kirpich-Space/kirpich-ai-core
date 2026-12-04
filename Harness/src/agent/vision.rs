//! Подсистема зрения KAIC Vision (Set-of-Mark координатная сетка, кроп/зум региона,
//! оптимизация под VLM и мультимодальная доставка для Codex/OpenAI/Anthropic/Ollama).

use crate::network::Cancel;
use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, imageops::FilterType};
use serde_json::{Value, json};
use std::io::{Cursor, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Максимальная сторона изображения, передаваемого VLM (оптимальный баланс точности и скорости).
const MAX_VLM_DIM: u32 = 1280;

pub struct VisionCapture {
    pub path: PathBuf,
    pub screen_w: u32,
    pub screen_h: u32,
    pub origin_x: u32,
    pub origin_y: u32,
    pub capture_w: u32,
    pub capture_h: u32,
    pub grid_step: u32,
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

    let raw_bytes = grab_raw_png_bytes(
        region.map(|_| (origin_x, origin_y, capture_w, capture_h)),
        cancel,
    )?;
    let mut img = image::load_from_memory(&raw_bytes)
        .context("Не удалось декодировать скриншот экрана")?
        .to_rgb8();

    // Масштабируем для быстрой обработки VLM, сохраняя привязку к реальным экранным координатам
    let (iw, ih) = img.dimensions();
    if iw > MAX_VLM_DIM || ih > MAX_VLM_DIM {
        let scale = (MAX_VLM_DIM as f32 / iw as f32).min(MAX_VLM_DIM as f32 / ih as f32);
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

    let mut jpeg_buf = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(img)
        .write_to(&mut jpeg_buf, ImageFormat::Jpeg)
        .context("Не удалось закодировать аннотированный JPEG скриншот")?;
    let context_summary = build_screen_context_summary(
        screen_w, screen_h, origin_x, origin_y, capture_w, capture_h, grid_step, draw_grid,
    );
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

    Ok(VisionCapture {
        path,
        screen_w,
        screen_h,
        origin_x,
        origin_y,
        capture_w,
        capture_h,
        grid_step,
        context_summary,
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
            out.push_str("\nОткрытые окна:\n");
            for w in wins.iter().take(12) {
                out.push_str(w);
                out.push('\n');
            }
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

/// Очищает служебное поле `kaic_image_path` и прикрепляет самый свежий скриншот как
/// мультимодальный `image_url` (OpenAI-compatible / OpenRouter / Gemini / Ollama / LocalLlama).
pub fn prepare_openai_messages_with_vision(messages: &[Value]) -> Vec<Value> {
    let latest_img = latest_vision_image_path(messages);
    let mut cleaned: Vec<Value> = messages
        .iter()
        .cloned()
        .map(|mut m| {
            if let Some(obj) = m.as_object_mut() {
                obj.remove("kaic_image_path");
            }
            m
        })
        .collect();
    if let Some(path) = latest_img
        && let Ok((b64, mime)) = read_image_data_uri(&path)
    {
        cleaned.push(json!({
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": "[KAIC Vision] Актуальный скриншот экрана с координатной сеткой. Используй координаты сетки (x, y) для точных кликов move_to / click_at."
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
    if let Some(path) = latest_vision_image_path(raw_messages)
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
                    "text": "[KAIC Vision] Актуальный скриншот экрана с координатной сеткой. Используй координаты сетки (x, y) для точных кликов move_to / click_at."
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
}
