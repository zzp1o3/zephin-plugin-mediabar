//! 自绘渲染：媒体栏本体与悬停控制卡片。
//!
//! 全部用 tiny-skia 光栅化到预乘 RGBA `Pixmap`，再由 `platform::LayeredPresenter` 提交给
//! 分层窗口（`UpdateLayeredWindow`）。图标来自 Lucide（ISC），由 resvg 按尺寸栅格化并缓存。

use std::cell::RefCell;
use std::collections::HashMap;

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LineCap, LineJoin, LinearGradient, Paint,
    Path, PathBuilder, Pixmap, PixmapPaint, Point, Rect, SpreadMode, Stroke, Transform,
};

use crate::model::{Artwork, MediaSnapshot};
use crate::palette::{Palette, RAINBOW_STOPS, Rgba};
use crate::settings::Settings;

// ───────────────────────────── 几何

#[derive(Clone, Copy, Debug, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BarLayout {
    pub cover: RectF,
    pub wave: RectF,
    pub cover_radius: f32,
    pub wave_radius: f32,
}

/// 媒体栏布局（全部按物理像素计算）：竖向任务栏封面在上、频谱在下；横向任务栏封面在左、频谱在右。
pub fn compute_bar_layout(width: f32, height: f32, dpi: f32) -> BarLayout {
    if width >= height {
        // 横向任务栏
        let cover = (height - 12.0 * dpi).clamp(18.0 * dpi, 44.0 * dpi);
        let x = 6.0 * dpi;
        let y = (height - cover) * 0.5;
        let wave_x = x + cover + 10.0 * dpi;
        let wave_w = (width - wave_x - 6.0 * dpi).max(4.0);
        let wave_h = cover;
        let wave_y = (height - wave_h) * 0.5;
        BarLayout {
            cover: RectF::new(x, y, cover, cover),
            wave: RectF::new(wave_x, wave_y, wave_w, wave_h),
            cover_radius: 0.0,
            wave_radius: 0.0,
        }
    } else {
        let cover = (width - 12.0 * dpi).clamp(18.0 * dpi, 44.0 * dpi);
        let cover = cover.min((height - 24.0 * dpi).max(18.0 * dpi));
        let x = (width - cover) * 0.5;
        let y = 6.0 * dpi;
        let wave_y = y + cover + 8.0 * dpi;
        let wave_h = (height - wave_y - 4.0 * dpi).max(4.0);
        let wave_x = (width - cover) * 0.5;
        BarLayout {
            cover: RectF::new(x, y, cover, cover),
            wave: RectF::new(wave_x, wave_y, cover, wave_h),
            cover_radius: 0.0,
            wave_radius: 0.0,
        }
    }
}

pub fn cover_radius_for(layout: &BarLayout, dpi: f32, cover_radius_setting: i32) -> f32 {
    let size = layout.cover.w;
    if cover_radius_setting <= 0 {
        (size * 0.15).round().max(2.0 * dpi)
    } else {
        (cover_radius_setting as f32 * dpi).min(size * 0.5)
    }
}

// ───────────────────────────── 封面缓存构建

/// 把封面缩放成 size×size（cover 裁剪）并应用圆角蒙版，得到可直接 draw_pixmap 的预乘 Pixmap。
pub fn build_cover_pixmap(artwork: &Artwork, size_px: u32, radius_px: f32) -> Option<Pixmap> {
    if size_px == 0 {
        return None;
    }
    let src = image::RgbaImage::from_raw(artwork.width, artwork.height, artwork.pixels.clone())?;
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 {
        return None;
    }
    // cover 裁剪：保持比例填满正方形后居中裁切
    let scale = (size_px as f32 / sw as f32).max(size_px as f32 / sh as f32);
    let nw = ((sw as f32 * scale).ceil() as u32).max(size_px);
    let nh = ((sh as f32 * scale).ceil() as u32).max(size_px);
    let resized = image::imageops::resize(&src, nw, nh, image::imageops::FilterType::Triangle);
    let ox = (nw - size_px) / 2;
    let oy = (nh - size_px) / 2;
    let mut pixmap = Pixmap::new(size_px, size_px)?;
    let out = pixmap.data_mut();
    let r = radius_px.clamp(0.0, size_px as f32 * 0.5);
    for y in 0..size_px {
        for x in 0..size_px {
            let src_px = resized.get_pixel(x + ox, y + oy);
            let cov = rounded_coverage(x as f32 + 0.5, y as f32 + 0.5, size_px as f32, size_px as f32, r);
            let a = (src_px[3] as f32 / 255.0) * cov;
            let idx = ((y * size_px + x) * 4) as usize;
            out[idx] = (src_px[0] as f32 * a + 0.5) as u8;
            out[idx + 1] = (src_px[1] as f32 * a + 0.5) as u8;
            out[idx + 2] = (src_px[2] as f32 * a + 0.5) as u8;
            out[idx + 3] = (a * 255.0 + 0.5) as u8;
        }
    }
    Some(pixmap)
}

fn rounded_coverage(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let r = r.clamp(0.0, w.min(h) * 0.5);
    let qx = (px - w * 0.5).abs() - (w * 0.5 - r);
    let qy = (py - h * 0.5).abs() - (h * 0.5 - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    let sdf = outside + inside - r;
    (0.5 - sdf).clamp(0.0, 1.0)
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, w * 0.5).clamp(0.0, h * 0.5);
    if r <= 0.1 {
        return Rect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }
    let mut pb = PathBuilder::new();
    let k = 0.552_284_8 * r;
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn fill_round_rect(pixmap: &mut Pixmap, rect: RectF, radius: f32, color: Rgba) {
    if color.a == 0 {
        return;
    }
    if let Some(path) = rounded_rect_path(rect.x, rect.y, rect.w, rect.h, radius) {
        let mut paint = Paint::default();
        paint.set_color(color.to_skia());
        paint.anti_alias = true;
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_round_rect(pixmap: &mut Pixmap, rect: RectF, radius: f32, color: Rgba, width: f32) {
    if color.a == 0 {
        return;
    }
    if let Some(path) = rounded_rect_path(rect.x, rect.y, rect.w, rect.h, radius) {
        let mut paint = Paint::default();
        paint.set_color(color.to_skia());
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

// ───────────────────────────── 频谱颜色与绘制

fn rainbow_color(t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0) * (RAINBOW_STOPS.len() - 1) as f32;
    let i = t.floor() as usize;
    let f = t - i as f32;
    let a = RAINBOW_STOPS[i.min(RAINBOW_STOPS.len() - 1)];
    let b = RAINBOW_STOPS[(i + 1).min(RAINBOW_STOPS.len() - 1)];
    Rgba::opaque(
        (a.r as f32 + (b.r as f32 - a.r as f32) * f).round() as u8,
        (a.g as f32 + (b.g as f32 - a.g as f32) * f).round() as u8,
        (a.b as f32 + (b.b as f32 - a.b as f32) * f).round() as u8,
    )
}

fn spectrum_color_at(palette: &Palette, t: f32) -> Rgba {
    if palette.spectrum_rainbow {
        rainbow_color(t)
    } else {
        palette.spectrum
    }
}

fn spectrum_shader(palette: &Palette, layout: &BarLayout, vertical: bool, alpha: u8) -> tiny_skia::Shader<'static> {
    if palette.spectrum_rainbow && layout.wave.w > 1.0 && layout.wave.h > 1.0 {
        let (start, end) = if vertical {
            (
                Point::from_xy(layout.wave.x + layout.wave.w * 0.5, layout.wave.y),
                Point::from_xy(
                    layout.wave.x + layout.wave.w * 0.5,
                    layout.wave.y + layout.wave.h,
                ),
            )
        } else {
            (
                Point::from_xy(layout.wave.x, layout.wave.y + layout.wave.h * 0.5),
                Point::from_xy(
                    layout.wave.x + layout.wave.w,
                    layout.wave.y + layout.wave.h * 0.5,
                ),
            )
        };
        let stops: Vec<GradientStop> = RAINBOW_STOPS
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let pos = i as f32 / (RAINBOW_STOPS.len() - 1) as f32;
                GradientStop::new(pos, Rgba::new(c.r, c.g, c.b, alpha).to_skia())
            })
            .collect();
        if let Some(shader) = LinearGradient::new(start, end, stops, SpreadMode::Pad, Transform::identity()) {
            return shader;
        }
    }
    let c = palette.spectrum;
    tiny_skia::Shader::SolidColor(Rgba::new(c.r, c.g, c.b, alpha).to_skia())
}

fn catmull_rom_sample(values: &[f32], subdivisions: usize) -> Vec<f32> {
    let count = values.len();
    if count == 0 {
        return Vec::new();
    }
    if count == 1 {
        return vec![values[0]];
    }
    let mut out = vec![0.0f32; (count - 1) * subdivisions + 1];
    for i in 0..count - 1 {
        let p0 = values[i.saturating_sub(1)];
        let p1 = values[i];
        let p2 = values[i + 1];
        let p3 = values[(i + 2).min(count - 1)];
        for step in 0..subdivisions {
            let t = step as f32 / subdivisions as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let value = 0.5
                * ((2.0 * p1)
                    + ((-p0 + p2) * t)
                    + ((2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2)
                    + ((-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3));
            out[i * subdivisions + step] = value;
        }
    }
    let last = out.len() - 1;
    out[last] = values[count - 1];
    out
}

fn fill_polygon(pixmap: &mut Pixmap, points: &[(f32, f32)], shader: tiny_skia::Shader<'static>) {
    if points.len() < 3 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(points[0].0, points[0].1);
    for &(x, y) in &points[1..] {
        pb.line_to(x, y);
    }
    pb.close();
    if let Some(path) = pb.finish() {
        let paint = Paint {
            shader,
            anti_alias: true,
            ..Default::default()
        };
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_polyline(pixmap: &mut Pixmap, points: &[(f32, f32)], shader: tiny_skia::Shader<'static>, width: f32) {
    if points.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(points[0].0, points[0].1);
    for &(x, y) in &points[1..] {
        pb.line_to(x, y);
    }
    if let Some(path) = pb.finish() {
        let paint = Paint {
            shader,
            anti_alias: true,
            ..Default::default()
        };
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

/// 画频谱（六种样式共用同一套频率轴口径：竖向任务栏频率从上到下、横向从左到右）。
fn draw_spectrum(
    pixmap: &mut Pixmap,
    palette: &Palette,
    layout: &BarLayout,
    vertical: bool,
    style: &str,
    levels: &[f32],
    peaks: &[f32],
    show_peaks: bool,
    dpi: f32,
) {
    let count = levels.len();
    if count == 0 || layout.wave.w <= 2.0 || layout.wave.h <= 2.0 {
        return;
    }
    let levels: Vec<f32> = levels.iter().map(|v| v.clamp(0.0, 1.0)).collect();
    let peaks: Vec<f32> = (0..count)
        .map(|i| peaks.get(i).copied().unwrap_or(0.0).clamp(0.0, 1.0))
        .collect();

    let clip = RectF::new(
        layout.wave.x - 2.0 * dpi,
        layout.wave.y - 2.0 * dpi,
        layout.wave.w + 4.0 * dpi,
        layout.wave.h + 4.0 * dpi,
    );
    let _ = clip;

    match style {
        "Area" => {
            let curve = catmull_rom_sample(&levels, 6);
            let n = curve.len();
            let mut points: Vec<(f32, f32)> = Vec::with_capacity(n + 2);
            if vertical {
                let base_x = layout.wave.x;
                let usable = layout.wave.w;
                points.push((base_x, layout.wave.y));
                for i in 0..n {
                    let t = if n == 1 { 0.0 } else { i as f32 / (n - 1) as f32 };
                    let y = layout.wave.y + t * layout.wave.h;
                    let x = base_x + curve[i] * usable;
                    points.push((x, y));
                }
                points.push((base_x, layout.wave.y + layout.wave.h));
            } else {
                let base_y = layout.wave.y + layout.wave.h;
                let usable = layout.wave.h;
                points.push((layout.wave.x, base_y));
                for i in 0..n {
                    let t = if n == 1 { 0.0 } else { i as f32 / (n - 1) as f32 };
                    let x = layout.wave.x + t * layout.wave.w;
                    let y = base_y - curve[i] * usable;
                    points.push((x, y));
                }
                points.push((layout.wave.x + layout.wave.w, base_y));
            }
            fill_polygon(pixmap, &points, spectrum_shader(palette, layout, vertical, 0x8C));
            // 顶缘高亮
            let edge: Vec<(f32, f32)> = points[1..points.len() - 1].to_vec();
            stroke_polyline(
                pixmap,
                &edge,
                spectrum_shader(palette, layout, vertical, 0xEB),
                (1.2 * dpi).max(1.0),
            );
        }
        "Bars" => {
            let pitch = if vertical {
                layout.wave.h / count as f32
            } else {
                layout.wave.w / count as f32
            };
            let thickness = (pitch * 0.68).max(1.0);
            let usable = if vertical { layout.wave.w } else { layout.wave.h };
            for i in 0..count {
                let level = levels[i];
                let length = (level * usable).max(if level > 0.001 { 1.5 * dpi } else { 0.0 });
                if length <= 0.0 {
                    continue;
                }
                let opacity = (0.55 + 0.45 * level) as u8;
                let color = spectrum_color_at(palette, i as f32 / (count - 1).max(1) as f32)
                    .with_alpha(((255.0 * opacity as f32 / 255.0) * 1.0) as u8);
                // 用真实 alpha：0.55~1.0 乘到 255
                let alpha = ((0.55 + 0.45 * level) * 255.0).round().clamp(0.0, 255.0) as u8;
                let color = color.with_alpha(alpha);
                let mid = (i as f32 + 0.5) * pitch;
                let (rect, radius) = if vertical {
                    let top = layout.wave.y + mid - thickness * 0.5;
                    let rect = RectF::new(layout.wave.x, top, length, thickness);
                    let radius = thickness.min(length) * 0.5;
                    (rect, radius)
                } else {
                    let left = layout.wave.x + mid - thickness * 0.5;
                    let rect = RectF::new(left, layout.wave.y + layout.wave.h - length, thickness, length);
                    let radius = thickness.min(length) * 0.5;
                    (rect, radius)
                };
                fill_round_rect(pixmap, rect, radius, color);
                if show_peaks && peaks[i] > 0.002 {
                    let peak_pos = peaks[i] * usable;
                    let cap = 2.0 * dpi;
                    let cap_color = color.with_alpha(230);
                    if vertical {
                        let top = layout.wave.y + mid - thickness * 0.5;
                        fill_round_rect(
                            pixmap,
                            RectF::new(layout.wave.x + peak_pos, top, cap.min(usable - peak_pos).max(1.0), thickness),
                            cap * 0.5,
                            cap_color,
                        );
                    } else {
                        let left = layout.wave.x + mid - thickness * 0.5;
                        let y = layout.wave.y + layout.wave.h - peak_pos - cap;
                        fill_round_rect(
                            pixmap,
                            RectF::new(left, y.max(layout.wave.y), thickness, cap.min(peak_pos).max(1.0)),
                            cap * 0.5,
                            cap_color,
                        );
                    }
                }
            }
        }
        "MirroredBars" => {
            let pitch = if vertical {
                layout.wave.h / count as f32
            } else {
                layout.wave.w / count as f32
            };
            let thickness = (pitch * 0.68).max(1.0);
            let half_usable = if vertical {
                layout.wave.w * 0.5
            } else {
                layout.wave.h * 0.5
            };
            let (cx, cy) = layout.wave.center();
            for i in 0..count {
                let level = levels[i];
                let half = (level * half_usable).max(if level > 0.001 { 0.75 * dpi } else { 0.0 });
                if half <= 0.0 {
                    continue;
                }
                let alpha = ((0.55 + 0.45 * level) * 255.0).round().clamp(0.0, 255.0) as u8;
                let color = spectrum_color_at(palette, i as f32 / (count - 1).max(1) as f32).with_alpha(alpha);
                let mid = (i as f32 + 0.5) * pitch;
                let (rect, radius) = if vertical {
                    let top = layout.wave.y + mid - thickness * 0.5;
                    (RectF::new(cx - half, top, half * 2.0, thickness), thickness.min(half * 2.0) * 0.5)
                } else {
                    let left = layout.wave.x + mid - thickness * 0.5;
                    (RectF::new(left, cy - half, thickness, half * 2.0), thickness.min(half * 2.0) * 0.5)
                };
                fill_round_rect(pixmap, rect, radius, color);
                if show_peaks && peaks[i] > 0.002 {
                    let peak_half = peaks[i] * half_usable;
                    let cap = 2.0 * dpi;
                    let cap_color = color.with_alpha(230);
                    if vertical {
                        let top = layout.wave.y + mid - thickness * 0.5;
                        for x in [cx - peak_half - cap, cx + peak_half] {
                            fill_round_rect(
                                pixmap,
                                RectF::new(
                                    x.clamp(layout.wave.x, layout.wave.x + layout.wave.w - 1.0),
                                    top,
                                    cap.min(2.0).max(1.0),
                                    thickness,
                                ),
                                cap * 0.5,
                                cap_color,
                            );
                        }
                    } else {
                        let left = layout.wave.x + mid - thickness * 0.5;
                        for y in [cy - peak_half - cap, cy + peak_half] {
                            fill_round_rect(
                                pixmap,
                                RectF::new(
                                    left,
                                    y.clamp(layout.wave.y, layout.wave.y + layout.wave.h - 1.0),
                                    2.0f32.min(cap),
                                    thickness,
                                ),
                                cap * 0.5,
                                cap_color,
                            );
                        }
                    }
                }
            }
        }
        "PixelBars" => {
            const CELLS: usize = 8;
            let pitch = if vertical {
                layout.wave.h / count as f32
            } else {
                layout.wave.w / count as f32
            };
            let thickness = (pitch * 0.68).max(1.0);
            let usable = if vertical { layout.wave.w } else { layout.wave.h };
            let cell = usable / CELLS as f32;
            let gap = (0.8 * dpi).max(0.5);
            for i in 0..count {
                let level = levels[i];
                let lit = (level * CELLS as f32 + 0.001).floor() as usize;
                let color = spectrum_color_at(palette, i as f32 / (count - 1).max(1) as f32);
                let alpha = ((0.55 + 0.45 * level) * 255.0).round().clamp(0.0, 255.0) as u8;
                let mid = (i as f32 + 0.5) * pitch;
                for c in 0..lit.min(CELLS) {
                    let start = c as f32 * cell;
                    let len = (cell - gap).max(1.0);
                    let (rect, radius) = if vertical {
                        let top = layout.wave.y + mid - thickness * 0.5;
                        (RectF::new(layout.wave.x + start, top, len, thickness), 1.0 * dpi)
                    } else {
                        let left = layout.wave.x + mid - thickness * 0.5;
                        (RectF::new(left, layout.wave.y + layout.wave.h - start - len, thickness, len), 1.0 * dpi)
                    };
                    fill_round_rect(pixmap, rect, radius, color.with_alpha(alpha));
                }
                if show_peaks && peaks[i] > 0.002 {
                    let lit_peak = (peaks[i] * CELLS as f32).floor() as usize;
                    let idx = lit_peak.min(CELLS - 1);
                    let start = idx as f32 * cell + cell * 0.35;
                    let len = (cell * 0.3).max(1.0);
                    let cap_color = color.with_alpha(230);
                    let (rect, radius) = if vertical {
                        let top = layout.wave.y + mid - thickness * 0.25;
                        (RectF::new(layout.wave.x + start, top, len, thickness * 0.5), len * 0.4)
                    } else {
                        let left = layout.wave.x + mid - thickness * 0.25;
                        (RectF::new(left, layout.wave.y + layout.wave.h - start - len, thickness * 0.5, len), len * 0.4)
                    };
                    fill_round_rect(pixmap, rect, radius, cap_color);
                }
            }
        }
        "Dots" => {
            let pitch = if vertical {
                layout.wave.h / count as f32
            } else {
                layout.wave.w / count as f32
            };
            let thickness = (pitch * 0.68).max(1.0);
            let radius = (thickness * 0.42).min(2.6 * dpi).max(1.0);
            let usable = if vertical {
                layout.wave.w - radius * 2.0
            } else {
                layout.wave.h - radius * 2.0
            }
            .max(0.0);
            for i in 0..count {
                let level = levels[i];
                let color = spectrum_color_at(palette, i as f32 / (count - 1).max(1) as f32).with_alpha(217);
                let mid = (i as f32 + 0.5) * pitch;
                let (cx, cy) = if vertical {
                    (
                        layout.wave.x + radius + level * usable,
                        layout.wave.y + mid,
                    )
                } else {
                    (
                        layout.wave.x + mid,
                        layout.wave.y + layout.wave.h - radius - level * usable,
                    )
                };
                if let Some(circle) = PathBuilder::from_circle(cx, cy, radius) {
                    let mut paint = Paint::default();
                    paint.set_color(color.to_skia());
                    paint.anti_alias = true;
                    pixmap.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
                }
                if show_peaks && peaks[i] > 0.002 {
                    let pr = radius * 0.55;
                    let (px, py) = if vertical {
                        (
                            layout.wave.x + radius + peaks[i] * usable,
                            layout.wave.y + mid,
                        )
                    } else {
                        (
                            layout.wave.x + mid,
                            layout.wave.y + layout.wave.h - radius - peaks[i] * usable,
                        )
                    };
                    if let Some(circle) = PathBuilder::from_circle(px, py, pr) {
                        let mut paint = Paint::default();
                        paint.set_color(color.with_alpha(166).to_skia());
                        paint.anti_alias = true;
                        pixmap.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
                    }
                }
            }
        }
        _ => {
            // Waveform：围绕中线的对称缎带（PowerToys 默认样式）
            let curve = catmull_rom_sample(&levels, 6);
            let n = curve.len();
            let mut points: Vec<(f32, f32)> = Vec::with_capacity(n * 2);
            let (cx, cy) = layout.wave.center();
            if vertical {
                let half_width = (layout.wave.w * 0.5 - 2.0 * dpi).max(1.0);
                for i in 0..n {
                    let t = if n == 1 { 0.0 } else { i as f32 / (n - 1) as f32 };
                    let y = layout.wave.y + t * layout.wave.h;
                    points.push((cx - curve[i] * half_width, y));
                }
                for i in (0..n).rev() {
                    let t = if n == 1 { 0.0 } else { i as f32 / (n - 1) as f32 };
                    let y = layout.wave.y + t * layout.wave.h;
                    points.push((cx + curve[i] * half_width, y));
                }
            } else {
                let half_height = (layout.wave.h * 0.5 - 2.0 * dpi).max(1.0);
                for i in 0..n {
                    let t = if n == 1 { 0.0 } else { i as f32 / (n - 1) as f32 };
                    let x = layout.wave.x + t * layout.wave.w;
                    points.push((x, cy - curve[i] * half_height));
                }
                for i in (0..n).rev() {
                    let t = if n == 1 { 0.0 } else { i as f32 / (n - 1) as f32 };
                    let x = layout.wave.x + t * layout.wave.w;
                    points.push((x, cy + curve[i] * half_height));
                }
            }
            fill_polygon(pixmap, &points, spectrum_shader(palette, layout, vertical, 0x3D));
            // 描边（闭合缎带）
            if !points.is_empty() {
                let mut closed = points.clone();
                closed.push(points[0]);
                stroke_polyline(
                    pixmap,
                    &closed,
                    spectrum_shader(palette, layout, vertical, 0xF2),
                    (1.2 * dpi).max(1.0),
                );
            }
        }
    }
}

fn draw_progress_water(
    pixmap: &mut Pixmap,
    palette: &Palette,
    layout: &BarLayout,
    vertical: bool,
    style: &str,
    progress: f32,
    wave_phase: f32,
    dpi: f32,
) {
    let ratio = progress.clamp(0.0, 1.0);
    let wave = layout.wave;
    let radius = layout.wave_radius;
    match style {
        "Edge" => {
            // 封面边缘进度环画在封面之上（见 draw_edge_progress），这里不再向波形区画东西
        }
        "Wave" => {
            // 双层滚动水波（仅播放时 wave_phase 推进；暂停保留相位）
            if ratio <= 0.001 {
                return;
            }
            let amp = (2.2 * dpi).min(wave.w.min(wave.h) * 0.15);
            let fill_color = palette.water.with_alpha(0x2E);
            let phase = wave_phase * 3.2;
            let steps = 24usize;
            let mut curve1: Vec<(f32, f32)> = Vec::with_capacity(steps + 1);
            let mut curve2: Vec<(f32, f32)> = Vec::with_capacity(steps + 1);
            let mut polygon: Vec<(f32, f32)> = Vec::with_capacity(steps + 4);
            if vertical {
                let surface = wave.y + wave.h * ratio;
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let x = wave.x + t * wave.w;
                    let a = (t * std::f32::consts::TAU * 2.0 + phase).sin() * amp;
                    let b = (t * std::f32::consts::TAU * 2.0 + phase + 1.7).sin() * amp * 0.8;
                    curve1.push((x, (surface + a).clamp(wave.y, wave.bottom())));
                    curve2.push((x, (surface + b).clamp(wave.y, wave.bottom())));
                }
                // 从上边界往下填到水面（与水位样式方向一致：进度越大水面越往下）
                polygon.push((wave.x, wave.y));
                polygon.push((wave.right(), wave.y));
                for &(x, y) in curve1.iter().rev() {
                    polygon.push((x, y));
                }
            } else {
                let surface = wave.x + wave.w * ratio;
                for i in 0..=steps {
                    let t = i as f32 / steps as f32;
                    let y = wave.bottom() - t * wave.h;
                    let a = (t * std::f32::consts::TAU * 2.0 + phase).sin() * amp;
                    let b = (t * std::f32::consts::TAU * 2.0 + phase + 1.7).sin() * amp * 0.8;
                    curve1.push(((surface + a).clamp(wave.x, wave.right()), y));
                    curve2.push(((surface + b).clamp(wave.x, wave.right()), y));
                }
                // 从左边界往右填到水面
                polygon.push((wave.x, wave.y));
                for &(x, y) in curve1.iter().rev() {
                    polygon.push((x, y));
                }
                polygon.push((wave.x, wave.bottom()));
            }
            fill_polygon(
                pixmap,
                &polygon,
                tiny_skia::Shader::SolidColor(fill_color.to_skia()),
            );
            stroke_polyline(
                pixmap,
                &curve1,
                tiny_skia::Shader::SolidColor(palette.water.with_alpha(0x8C).to_skia()),
                (1.2 * dpi).max(1.0),
            );
            stroke_polyline(
                pixmap,
                &curve2,
                tiny_skia::Shader::SolidColor(palette.water.with_alpha(0x4D).to_skia()),
                (1.0 * dpi).max(1.0),
            );
            let _ = radius;
        }
        _ => {
            // Water：水位填充（PowerToys 默认），画在波形下面
            if ratio <= 0.001 {
                return;
            }
            if vertical {
                let h = wave.h * ratio;
                let fill = RectF::new(wave.x, wave.y, wave.w, h);
                fill_round_rect(pixmap, fill, radius, palette.water.with_alpha(0x2E));
                let line_h = (1.0 * dpi).max(1.0);
                let line_y = (wave.y + h - line_h).clamp(wave.y, wave.bottom() - line_h);
                fill_round_rect(
                    pixmap,
                    RectF::new(wave.x, line_y, wave.w, line_h),
                    line_h * 0.5,
                    palette.water.with_alpha(0x8C),
                );
            } else {
                let w = wave.w * ratio;
                let fill = RectF::new(wave.x, wave.y, w, wave.h);
                fill_round_rect(pixmap, fill, radius, palette.water.with_alpha(0x2E));
                let line_w = (1.0 * dpi).max(1.0);
                let line_x = (wave.x + w - line_w).clamp(wave.x, wave.right() - line_w);
                fill_round_rect(
                    pixmap,
                    RectF::new(line_x, wave.y, line_w, wave.h),
                    line_w * 0.5,
                    palette.water.with_alpha(0x8C),
                );
            }
        }
    }
}

/// 圆角矩形周长上的采样点（从左上角直线段起点开始顺时针一圈，闭合回起点）。
fn rounded_rect_perimeter(x: f32, y: f32, w: f32, h: f32, radius: f32, arc_steps: usize) -> Vec<(f32, f32)> {
    let r = radius.clamp(0.0, w.min(h) * 0.5);
    let mut pts: Vec<(f32, f32)> = Vec::with_capacity(arc_steps * 4 + 8);
    pts.push((x + r, y));
    pts.push((x + w - r, y));
    // 右上角：-90° -> 0°
    for i in 1..=arc_steps {
        let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_2 * i as f32 / arc_steps as f32;
        pts.push((x + w - r + a.cos() * r, y + r + a.sin() * r));
    }
    pts.push((x + w, y + h - r));
    // 右下角：0° -> 90°
    for i in 1..=arc_steps {
        let a = std::f32::consts::FRAC_PI_2 * i as f32 / arc_steps as f32;
        pts.push((x + w - r + a.cos() * r, y + h - r + a.sin() * r));
    }
    pts.push((x + r, y + h));
    // 左下角：90° -> 180°
    for i in 1..=arc_steps {
        let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::FRAC_PI_2 * i as f32 / arc_steps as f32;
        pts.push((x + r + a.cos() * r, y + h - r + a.sin() * r));
    }
    pts.push((x, y + r));
    // 左上角：180° -> 270°
    for i in 1..=arc_steps {
        let a = std::f32::consts::PI + std::f32::consts::FRAC_PI_2 * i as f32 / arc_steps as f32;
        pts.push((x + r + a.cos() * r, y + r + a.sin() * r));
    }
    pts
}

/// 封面边缘进度环：画在封面之后（盖在封面上方），贴合封面圆角矩形/圆形轮廓；
/// 轨道整圈淡色 + 进度段高亮，圆角矩形与全圆形封面都能完整显示。
fn draw_edge_progress(
    pixmap: &mut Pixmap,
    palette: &Palette,
    layout: &BarLayout,
    progress: f32,
    dpi: f32,
) {
    let ratio = progress.clamp(0.0, 1.0);
    let cover = layout.cover;
    let line_w = (2.0 * dpi).max(1.2);
    let pad = line_w * 0.75;
    let x = cover.x - pad;
    let y = cover.y - pad;
    let w = cover.w + pad * 2.0;
    let h = cover.h + pad * 2.0;
    let r = (layout.cover_radius + pad).min(w.min(h) * 0.5);
    let points = rounded_rect_perimeter(x, y, w, h, r, 8);
    if points.len() < 2 {
        return;
    }
    let mut lengths: Vec<f32> = Vec::with_capacity(points.len());
    lengths.push(0.0);
    for i in 1..points.len() {
        let dx = points[i].0 - points[i - 1].0;
        let dy = points[i].1 - points[i - 1].1;
        lengths.push(lengths[i - 1] + (dx * dx + dy * dy).sqrt());
    }
    let dx = points[0].0 - points[points.len() - 1].0;
    let dy = points[0].1 - points[points.len() - 1].1;
    let total = lengths[lengths.len() - 1] + (dx * dx + dy * dy).sqrt();
    if total <= 0.0 {
        return;
    }

    let mut closed = points.clone();
    closed.push(points[0]);
    stroke_polyline(
        pixmap,
        &closed,
        tiny_skia::Shader::SolidColor(palette.water.with_alpha(0x40).to_skia()),
        line_w,
    );
    if ratio <= 0.001 {
        return;
    }

    let target = total * ratio;
    let mut partial: Vec<(f32, f32)> = Vec::new();
    partial.push(points[0]);
    for i in 1..points.len() {
        if lengths[i] <= target {
            partial.push(points[i]);
        } else {
            let seg = lengths[i] - lengths[i - 1];
            let frac = if seg > 1e-6 { (target - lengths[i - 1]) / seg } else { 0.0 };
            let px = points[i - 1].0 + (points[i].0 - points[i - 1].0) * frac;
            let py = points[i - 1].1 + (points[i].1 - points[i - 1].1) * frac;
            partial.push((px, py));
            break;
        }
    }
    if partial.len() >= 2 {
        stroke_polyline(
            pixmap,
            &partial,
            tiny_skia::Shader::SolidColor(palette.water.with_alpha(0xEB).to_skia()),
            line_w,
        );
    }
}

// ───────────────────────────── 图标（Lucide，ISC）

fn icon_svg(name: &str, color: Rgba) -> Option<String> {
    let hex = format!("#{:02x}{:02x}{:02x}", color.r, color.g, color.b);
    let opacity = color.a as f32 / 255.0;
    let body = match name {
        "music" => r#"<path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/>"#,
        "music-gradient" => {
            // 空闲占位图标：Lucide music + 七段彩虹渐变（对齐 PowerToys 媒体栏的彩虹占位）
            return Some(
                r##"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#FF5252"/><stop offset="0.17" stop-color="#FF9F43"/><stop offset="0.34" stop-color="#FFE14D"/><stop offset="0.5" stop-color="#5BE86B"/><stop offset="0.67" stop-color="#4DC9FF"/><stop offset="0.84" stop-color="#7A7BFF"/><stop offset="1" stop-color="#C86BFF"/></linearGradient></defs><g stroke="url(#g)"><path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/></g></svg>"##
                    .to_string(),
            );
        }
        "play" => {
            return Some(format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><polygon points="6 3 20 12 6 21 6 3" fill="{hex}" opacity="{opacity:.3}"/></svg>"#
            ));
        }
        "pause" => {
            return Some(format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><g fill="{hex}" opacity="{opacity:.3}"><rect x="14" y="4" width="4" height="16" rx="1"/><rect x="6" y="4" width="4" height="16" rx="1"/></g></svg>"#
            ));
        }
        "skip-back" => r#"<polygon points="19 20 9 12 19 4 19 20"/><line x1="5" x2="5" y1="4" y2="20"/>"#,
        "skip-forward" => r#"<polygon points="5 4 15 12 5 20 5 4"/><line x1="19" x2="19" y1="4" y2="20"/>"#,
        "shuffle" => r#"<path d="m18 14 4 4-4 4"/><path d="m18 2 4 4-4 4"/><path d="M2 18h1.973a4 4 0 0 0 3.3-1.7l5.454-8.6a4 4 0 0 1 3.3-1.7H22"/><path d="M2 6h1.972a4 4 0 0 1 3.6 2.2"/><path d="M22 18h-6.041a4 4 0 0 1-3.3-1.8l-.359-.45"/>"#,
        "repeat" => r#"<path d="m17 2 4 4-4 4"/><path d="M3 11v-1a4 4 0 0 1 4-4h14"/><path d="m7 22-4-4 4-4"/><path d="M21 13v1a4 4 0 0 1-4 4H3"/>"#,
        "volume" => r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M15.536 8.464a5 5 0 0 1 0 7.072"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/>"#,
        "volume-x" => r#"<polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><line x1="22" x2="16" y1="9" y2="15"/><line x1="16" x2="22" y1="9" y2="15"/>"#,
        _ => return None,
    };
    Some(format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="{hex}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><g opacity="{opacity:.3}">{body}</g></svg>"#
    ))
}

thread_local! {
    static ICON_CACHE: RefCell<HashMap<(String, u32, u8), RasterIcon>> = RefCell::new(HashMap::new());
}

struct RasterIcon {
    width: u32,
    height: u32,
    /// 预乘白色 RGBA（alpha 即覆盖率）。
    data: Vec<u8>,
}

fn raster_icon(name: &str, size_px: u32) -> Option<RasterIcon> {
    // 缓存键包含透明度：同一尺寸下不同 alpha 复用同一份覆盖率，所以 key 用 (name,size,0)
    let key = (name.to_string(), size_px, 0u8);
    if let Some(found) = ICON_CACHE.with(|c| c.borrow().get(&key).map(|i| RasterIcon {
        width: i.width,
        height: i.height,
        data: i.data.clone(),
    })) {
        return Some(found);
    }
    let svg = if name == "music-gradient" {
        icon_svg(name, Rgba::opaque(255, 255, 255))?
    } else {
        icon_svg(name, Rgba::opaque(255, 255, 255))?
    };
    let tree = resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default()).ok()?;
    let mut pixmap = Pixmap::new(size_px, size_px)?;
    let scale = size_px as f32 / 24.0;
    let ts = Transform::from_scale(scale, scale);
    resvg::render(&tree, ts, &mut pixmap.as_mut());
    let raster = RasterIcon {
        width: size_px,
        height: size_px,
        data: pixmap.data().to_vec(),
    };
    let cloned = RasterIcon {
        width: raster.width,
        height: raster.height,
        data: raster.data.clone(),
    };
    ICON_CACHE.with(|c| {
        c.borrow_mut().insert(key, raster);
    });
    Some(cloned)
}

/// 以指定颜色/透明度把图标合成到 pixmap 上（图标来自缓存覆盖率）。
fn draw_icon(pixmap: &mut Pixmap, name: &str, x: f32, y: f32, size_px: f32, color: Rgba) {
    if color.a == 0 || size_px < 1.0 {
        return;
    }
    let size = size_px.round().max(1.0) as u32;
    let Some(icon) = raster_icon(name, size) else {
        return;
    };
    let dst_w = pixmap.width() as i32;
    let dst_h = pixmap.height() as i32;
    let data = pixmap.data_mut();
    let x0 = x.round() as i32;
    let y0 = y.round() as i32;
    let multi = name == "music-gradient";
    for row in 0..icon.height as i32 {
        let py = y0 + row;
        if py < 0 || py >= dst_h {
            continue;
        }
        for col in 0..icon.width as i32 {
            let px = x0 + col;
            if px < 0 || px >= dst_w {
                continue;
            }
            let si = ((row as u32 * icon.width + col as u32) * 4) as usize;
            let cov = icon.data[si + 3] as u32;
            if cov == 0 {
                continue;
            }
            let (sr, sg, sb, sa) = if multi {
                // 渐变图标：resvg 输出本身是预乘 RGBA，仅再乘以调用方透明度
                let scale = color.a as u32;
                (
                    icon.data[si] as u32 * scale / 255,
                    icon.data[si + 1] as u32 * scale / 255,
                    icon.data[si + 2] as u32 * scale / 255,
                    cov * scale / 255,
                )
            } else {
                let alpha = cov * color.a as u32 / 255;
                (
                    color.r as u32 * alpha / 255,
                    color.g as u32 * alpha / 255,
                    color.b as u32 * alpha / 255,
                    alpha,
                )
            };
            blend_pixel(data, ((py * dst_w + px) * 4) as usize, sr, sg, sb, sa);
        }
    }
}

fn blend_pixel(data: &mut [u8], idx: usize, sr: u32, sg: u32, sb: u32, sa: u32) {
    let inv = 255 - sa;
    let dr = data[idx] as u32;
    let dg = data[idx + 1] as u32;
    let db = data[idx + 2] as u32;
    let da = data[idx + 3] as u32;
    data[idx] = (sr + dr * inv / 255).min(255) as u8;
    data[idx + 1] = (sg + dg * inv / 255).min(255) as u8;
    data[idx + 2] = (sb + db * inv / 255).min(255) as u8;
    data[idx + 3] = (sa + da * inv / 255).min(255) as u8;
}

/// 把 GDI 文字覆盖率蒙版以指定颜色合成到 pixmap 上。
fn draw_text(pixmap: &mut Pixmap, x: f32, y: f32, mask: &crate::platform::TextMask, color: Rgba) {
    if color.a == 0 {
        return;
    }
    let dst_w = pixmap.width() as i32;
    let dst_h = pixmap.height() as i32;
    let data = pixmap.data_mut();
    let x0 = x.round() as i32;
    let y0 = y.round() as i32;
    for row in 0..mask.height as i32 {
        let py = y0 + row;
        if py < 0 || py >= dst_h {
            continue;
        }
        for col in 0..mask.width as i32 {
            let px = x0 + col;
            if px < 0 || px >= dst_w {
                continue;
            }
            let cov = mask.coverage[(row as u32 * mask.width + col as u32) as usize] as u32;
            if cov == 0 {
                continue;
            }
            let alpha = cov * color.a as u32 / 255;
            let sr = color.r as u32 * alpha / 255;
            let sg = color.g as u32 * alpha / 255;
            let sb = color.b as u32 * alpha / 255;
            blend_pixel(data, ((py * dst_w + px) * 4) as usize, sr, sg, sb, alpha);
        }
    }
}

// ───────────────────────────── 媒体栏渲染

pub struct BarRenderInput<'a> {
    pub width: i32,
    pub height: i32,
    pub dpi: f32,
    pub vertical: bool,
    pub settings: &'a Settings,
    pub palette: &'a Palette,
    pub cover: Option<&'a Pixmap>,
    pub progress: f32,
    pub levels: &'a [f32],
    pub peaks: &'a [f32],
    pub playing: bool,
    pub cover_hover: f32,
    pub wave_phase: f32,
}

pub fn render_bar(input: &BarRenderInput) -> Option<Pixmap> {
    let w = input.width.max(1) as u32;
    let h = input.height.max(1) as u32;
    let mut pixmap = Pixmap::new(w, h)?;
    let dpi = input.dpi.max(0.5);
    let mut layout = compute_bar_layout(w as f32, h as f32, dpi);
    // 封面圆角按设置应用到布局（占位图裁剪、边缘进度环、水位圆角都共用同一半径）
    layout.cover_radius = cover_radius_for(&layout, dpi, input.settings.cover_radius);
    layout.wave_radius = layout.cover_radius;
    let palette = input.palette;

    // 条底色 / 边框
    if palette.background.a > 0 {
        let radius = 8.0 * dpi;
        fill_round_rect(
            &mut pixmap,
            RectF::new(0.0, 0.0, w as f32, h as f32),
            radius,
            palette.background,
        );
        let border = Rgba::new(
            palette.background.r,
            palette.background.g,
            palette.background.b,
            0x1F,
        );
        stroke_round_rect(
            &mut pixmap,
            RectF::new(0.5, 0.5, w as f32 - 1.0, h as f32 - 1.0),
            radius,
            border,
            dpi.max(1.0),
        );
    }

    // 进度（水位 / 封面边缘线 / 双层水波）在频谱下面
    draw_progress_water(
        &mut pixmap,
        palette,
        &layout,
        input.vertical,
        &input.settings.progress_style,
        input.progress,
        input.wave_phase,
        dpi,
    );

    // 频谱
    let band_count = input.settings.band_count();
    let levels = if input.levels.len() >= band_count {
        &input.levels[..band_count]
    } else {
        input.levels
    };
    let peaks = if input.peaks.len() >= band_count {
        &input.peaks[..band_count]
    } else {
        input.peaks
    };
    if input.playing || levels.iter().any(|v| *v > 0.001) {
        draw_spectrum(
            &mut pixmap,
            palette,
            &layout,
            input.vertical,
            &input.settings.spectrum_style,
            levels,
            peaks,
            input.settings.show_peaks,
            dpi,
        );
    }

    // 封面
    let cover = layout.cover;
    let radius = layout.cover_radius;
    if let Some(cover_pixmap) = input.cover {
        let paint = PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        pixmap.draw_pixmap(
            cover.x.round() as i32,
            cover.y.round() as i32,
            cover_pixmap.as_ref(),
            &paint,
            Transform::identity(),
            None,
        );
    } else {
        fill_round_rect(&mut pixmap, cover, radius, Rgba::new(0, 0, 0, 0x33));
        let icon_size = (cover.w * 0.55).clamp(14.0 * dpi, 28.0 * dpi);
        draw_icon(
            &mut pixmap,
            "music-gradient",
            cover.x + (cover.w - icon_size) * 0.5,
            cover.y + (cover.h - icon_size) * 0.5,
            icon_size,
            Rgba::opaque(255, 255, 255),
        );
    }

    // 封面边缘进度环必须画在封面之后，否则会被封面图片遮住
    if input.settings.progress_style == "Edge" {
        draw_edge_progress(&mut pixmap, palette, &layout, input.progress, dpi);
    }

    // 封面悬停：暗化 + ▶/❚❚
    if input.cover_hover > 0.01 {
        let alpha = (input.cover_hover.clamp(0.0, 1.0) * 0x99 as f32).round() as u8;
        fill_round_rect(&mut pixmap, cover, radius, Rgba::new(0, 0, 0, alpha));
        let icon_size = (cover.w * 0.5).clamp(14.0 * dpi, 26.0 * dpi);
        let glyph = if input.playing { "pause" } else { "play" };
        let alpha = (input.cover_hover.clamp(0.0, 1.0) * 255.0).round() as u8;
        draw_icon(
            &mut pixmap,
            glyph,
            cover.x + (cover.w - icon_size) * 0.5,
            cover.y + (cover.h - icon_size) * 0.5,
            icon_size,
            Rgba::new(255, 255, 255, alpha),
        );
    }

    Some(pixmap)
}

// ───────────────────────────── 悬停卡片

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardButton {
    Previous,
    PlayPause,
    Next,
    Volume,
}

#[derive(Clone, Copy, Debug)]
pub struct CardLayout {
    pub cover: RectF,
    pub progress_track: RectF,
    pub volume_track: RectF,
    pub volume_panel: RectF,
    pub volume_button: RectF,
    pub previous: RectF,
    pub play: RectF,
    pub next: RectF,
}

pub const CARD_WIDTH_DIP: f32 = 320.0;
pub const CARD_HEIGHT_DIP: f32 = 160.0;

pub fn card_size(dpi: f32) -> (i32, i32) {
    let d = dpi.max(0.5);
    (
        (CARD_WIDTH_DIP * d).round() as i32,
        (CARD_HEIGHT_DIP * d).round() as i32,
    )
}

/// 悬停卡片布局（按用户提供的参考播放器布局）：
/// 顶部封面 + 大标题/歌手；中部左音量按钮 + 居中上一首/播放(圆)/下一首；
/// 底部全宽进度条 + 左右时间；音量条悬停音量按钮时在底部行浮出（不常驻）。
pub fn card_layout(width: f32, _height: f32, dpi: f32) -> CardLayout {
    let d = dpi.max(0.5);
    let pad = 10.0 * d;
    let cover_size = 52.0 * d;
    let cover = RectF::new(pad, 10.0 * d, cover_size, cover_size);

    let mid_center_y = 92.0 * d;
    let volume_button = RectF::new(pad, mid_center_y - 16.0 * d, 32.0 * d, 32.0 * d);

    let center_x = width * 0.5;
    let play_size = 40.0 * d;
    let play = RectF::new(
        center_x - play_size * 0.5,
        mid_center_y - play_size * 0.5,
        play_size,
        play_size,
    );
    let guard_size = 32.0 * d;
    let guard_gap = 26.0 * d;
    let previous = RectF::new(
        play.x - guard_gap - guard_size,
        mid_center_y - guard_size * 0.5,
        guard_size,
        guard_size,
    );
    let next = RectF::new(
        play.right() + guard_gap,
        mid_center_y - guard_size * 0.5,
        guard_size,
        guard_size,
    );

    let track = RectF::new(pad, 116.0 * d, (width - pad * 2.0).max(20.0), 12.0 * d);

    // 音量浮出条：紧贴音量按钮右侧、横跨中部控制行（悬停时覆盖播放控制）
    let panel_h = 36.0 * d;
    let panel_x = volume_button.right() + 6.0 * d;
    let panel_w = (width - pad - panel_x).max(80.0 * d);
    let volume_panel = RectF::new(
        panel_x,
        mid_center_y - panel_h * 0.5,
        panel_w,
        panel_h,
    );
    let volume_track = RectF::new(
        panel_x + 14.0 * d,
        mid_center_y - 12.0 * d,
        (panel_w - 14.0 * d - 52.0 * d).max(20.0 * d),
        24.0 * d,
    );
    CardLayout {
        cover,
        progress_track: track,
        volume_track,
        volume_panel,
        volume_button,
        previous,
        play,
        next,
    }
}

pub struct CardRenderInput<'a> {
    pub width: i32,
    pub height: i32,
    pub dpi: f32,
    pub snapshot: &'a MediaSnapshot,
    pub cover: Option<&'a Pixmap>,
    pub progress: f32,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub volume: Option<f32>,
    pub muted: bool,
    pub volume_popover: bool,
    pub dragging_progress: bool,
    pub dragging_volume: bool,
    /// 卡片玻璃光效强度 0~1（设置 card_glow）。
    pub glow: f32,
    /// 封面取色（已按深色卡片调整对比度）或默认强调色。
    pub accent: Rgba,
    pub hover_prev: f32,
    pub hover_play: f32,
    pub hover_next: f32,
    pub hover_volume: f32,
    /// 进度条悬浮动效
    pub hover_bar: f32,
    /// 音量浮条悬浮动效
    pub hover_volume_bar: f32,
}

fn format_time(ms: i64) -> String {
    let ms = ms.max(0);
    let total_secs = ms / 1000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u8
}

/// 玻璃材质卡片背景：以封面中心为发光点、按封面取色向周围渐弱扩散的辉光 +
/// 左上到右下的柔和光泽；带透明度（越强光效略更通透），边缘有一圈封面色调描边。
fn draw_glass_background(
    pixmap: &mut Pixmap,
    w: u32,
    h: u32,
    d: f32,
    accent: Rgba,
    glow: f32,
    cover: RectF,
) {
    let glow = glow.clamp(0.0, 1.0);
    let radius = 10.0 * d;
    let wf = w as f32;
    let hf = h as f32;
    let (ccx, ccy) = cover.center();
    let scale = wf.max(hf).max(1.0) * 0.58;
    let (ar, ag, ab) = (accent.r as f32, accent.g as f32, accent.b as f32);
    // 光效越强，底色略更通透（更像玻璃）；0 时接近纯深色
    let base_alpha = 1.0 - 0.015 * glow;
    let data = pixmap.data_mut();
    for y in 0..h {
        for x in 0..w {
            let cov = rounded_coverage(x as f32 + 0.5, y as f32 + 0.5, wf, hf, radius);
            if cov <= 0.001 {
                continue;
            }
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = (px - ccx) / scale;
            let dy = (py - ccy) / scale;
            let radial = (-(dx * dx + dy * dy) * 1.6).exp();
            let sheen = (1.0 - (0.45 * px / wf + 0.75 * py / hf)).clamp(0.0, 1.0);
            let tint = (glow * (0.46 * radial + 0.14 * sheen * sheen)).clamp(0.0, 0.85);
            let mut r = 18.0 * (1.0 - tint) + ar * tint;
            let mut g = 18.0 * (1.0 - tint) + ag * tint;
            let mut b = 21.0 * (1.0 - tint) + ab * tint;
            // 靠近封面的柔和高光 + 左上反光
            let spec = glow * (0.085 * radial * radial + 0.035 * sheen * sheen * sheen);
            r += (255.0 - r) * spec;
            g += (255.0 - g) * spec;
            b += (255.0 - b) * spec;
            let a = cov * base_alpha;
            let idx = ((y * w + x) * 4) as usize;
            data[idx] = (r.clamp(0.0, 255.0) * a).round() as u8;
            data[idx + 1] = (g.clamp(0.0, 255.0) * a).round() as u8;
            data[idx + 2] = (b.clamp(0.0, 255.0) * a).round() as u8;
            data[idx + 3] = (a * 255.0).round() as u8;
        }
    }
    let border = Rgba::new(
        lerp_u8(255, accent.r, glow * 0.6),
        lerp_u8(255, accent.g, glow * 0.6),
        lerp_u8(255, accent.b, glow * 0.6),
        (0x26 as f32 + 0x34 as f32 * glow).round().clamp(0.0, 255.0) as u8,
    );
    stroke_round_rect(
        pixmap,
        RectF::new(0.5, 0.5, wf - 1.0, hf - 1.0),
        radius,
        border,
        d.max(1.0),
    );
}

pub fn render_card(input: &CardRenderInput) -> Option<(Pixmap, CardLayout)> {
    let w = input.width.max(1) as u32;
    let h = input.height.max(1) as u32;
    let mut pixmap = Pixmap::new(w, h)?;
    let d = input.dpi.max(0.5);
    let wf = w as f32;
    let layout = card_layout(wf, h as f32, d);
    let white = Rgba::opaque(255, 255, 255);
    let accent = input.accent;
    let dark = Rgba::opaque(0x14, 0x14, 0x16);

    // 玻璃/发光背景
    draw_glass_background(&mut pixmap, w, h, d, accent, input.glow, layout.cover);

    // 封面
    let cover = layout.cover;
    if let Some(cover_pixmap) = input.cover {
        let paint = PixmapPaint {
            quality: FilterQuality::Bilinear,
            ..Default::default()
        };
        pixmap.draw_pixmap(
            cover.x.round() as i32,
            cover.y.round() as i32,
            cover_pixmap.as_ref(),
            &paint,
            Transform::identity(),
            None,
        );
    } else {
        fill_round_rect(&mut pixmap, cover, 8.0 * d, Rgba::new(255, 255, 255, 0x12));
        let icon = 24.0 * d;
        draw_icon(
            &mut pixmap,
            "music-gradient",
            cover.x + (cover.w - icon) * 0.5,
            cover.y + (cover.h - icon) * 0.5,
            icon,
            white,
        );
    }

    let snap = input.snapshot;
    let col_x = cover.right() + 12.0 * d;
    let col_w = (wf - col_x - 10.0 * d).max(20.0);
    let title = if snap.title.trim().is_empty() {
        "未知曲目"
    } else {
        snap.title.as_str()
    };
    if let Some(mask) = crate::platform::render_text_mask(title, 20.0 * d, false, Some(col_w)) {
        draw_text(
            &mut pixmap,
            col_x,
            7.0 * d,
            &mask,
            Rgba::new(255, 255, 255, 0xF5),
        );
    }
    if !snap.artist.trim().is_empty() {
        if let Some(mask) =
            crate::platform::render_text_mask(&snap.artist, 12.5 * d, false, Some(col_w))
        {
            draw_text(
                &mut pixmap,
                col_x,
                34.0 * d,
                &mask,
                Rgba::new(255, 255, 255, 0xAA),
            );
        }
    }

    // 音量按钮（左侧；点击静音/取消静音；悬浮浮出音量条）
    let vol_btn = layout.volume_button;
    let vh = input.hover_volume.clamp(0.0, 1.0);
    let no_volume = input.volume.is_none();
    if vh > 0.01 && !no_volume {
        let grow = 3.0 * d * vh;
        fill_round_rect(
            &mut pixmap,
            RectF::new(
                vol_btn.x - grow,
                vol_btn.y - grow,
                vol_btn.w + grow * 2.0,
                vol_btn.h + grow * 2.0,
            ),
            8.0 * d,
            Rgba::new(255, 255, 255, (0x2C as f32 * vh).round() as u8),
        );
    }
    let vol_glyph = if input.muted || no_volume || input.volume.unwrap_or(1.0) <= 0.001 {
        "volume-x"
    } else {
        "volume"
    };
    let vol_alpha = if no_volume {
        0x5A
    } else if input.muted {
        0x8F
    } else {
        lerp_u8(0xE6, 0xFF, vh)
    };
    let v_icon = 21.0 * d * (1.0 + 0.07 * vh);
    let (vbx, vby) = vol_btn.center();
    draw_icon(
        &mut pixmap,
        vol_glyph,
        vbx - v_icon * 0.5,
        vby - v_icon * 0.5,
        v_icon,
        Rgba::new(255, 255, 255, vol_alpha),
    );

    // 悬浮音量：在音量按钮右侧浮出横跨中部控制行的音量条（覆盖播放控制行），移开即收起
    if input.volume_popover {
        let panel = layout.volume_panel;
        let panel_fill = Rgba::new(20, 20, 24, 0xE8);
        fill_round_rect(&mut pixmap, panel, panel.h * 0.5, panel_fill);
        let panel_border = Rgba::new(
            lerp_u8(255, accent.r, 0.55),
            lerp_u8(255, accent.g, 0.55),
            lerp_u8(255, accent.b, 0.55),
            0x55,
        );
        stroke_round_rect(&mut pixmap, panel, panel.h * 0.5, panel_border, d.max(1.0));

        let track = layout.volume_track;
        let hover = if input.dragging_volume { 1.0 } else { input.hover_volume_bar.clamp(0.0, 1.0) };
        let height = (5.0 + 2.0 * hover) * d;
        let bar_y = track.y + (track.h - height) * 0.5;
        fill_round_rect(
            &mut pixmap,
            RectF::new(track.x, bar_y, track.w, height),
            height * 0.5,
            Rgba::new(255, 255, 255, (0x40 as f32 + 0x24 as f32 * hover).round() as u8),
        );
        if let Some(value) = input.volume {
            let ratio = value.clamp(0.0, 1.0);
            if ratio > 0.0 {
                let fill_color = if input.muted {
                    accent.with_alpha(0x66)
                } else {
                    accent
                };
                fill_round_rect(
                    &mut pixmap,
                    RectF::new(track.x, bar_y, track.w * ratio, height),
                    height * 0.5,
                    fill_color,
                );
            }
            if input.dragging_volume || hover > 0.02 {
                let radius = 5.0 * d * if input.dragging_volume { 1.0 } else { hover };
                let (cx, cy) = (track.x + track.w * ratio, track.y + track.h * 0.5);
                if radius > 0.5 {
                    if let Some(circle) = PathBuilder::from_circle(cx, cy, radius) {
                        let mut paint = Paint::default();
                        paint.set_color(Color::WHITE);
                        paint.anti_alias = true;
                        pixmap.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
                    }
                }
            }
        }
        let right_text = if input.muted {
            "已静音".to_string()
        } else if let Some(value) = input.volume {
            format!("{}%", (value.clamp(0.0, 1.0) * 100.0).round() as i32)
        } else {
            "--".to_string()
        };
        if let Some(mask) = crate::platform::render_text_mask(&right_text, 10.5 * d, false, None) {
            let tx = panel.right() - 10.0 * d - mask.width as f32;
            let ty = panel.y + (panel.h - mask.height as f32) * 0.5;
            draw_text(&mut pixmap, tx, ty, &mask, Rgba::new(255, 255, 255, 0xD0));
        }
    } else {
        // 上一首
        let prev_h = input.hover_prev.clamp(0.0, 1.0);
        let prev_enabled = snap.can_skip_previous;
        if prev_h > 0.01 && prev_enabled {
            let grow = 2.0 * d * prev_h;
            fill_round_rect(
                &mut pixmap,
                RectF::new(
                    layout.previous.x - grow,
                    layout.previous.y - grow,
                    layout.previous.w + grow * 2.0,
                    layout.previous.h + grow * 2.0,
                ),
                16.0 * d,
                Rgba::new(255, 255, 255, (0x28 as f32 * prev_h).round() as u8),
            );
        }
        let (pcx, pcy) = layout.previous.center();
        let guard_icon = 20.0 * d * (1.0 + 0.08 * prev_h);
        draw_icon(
            &mut pixmap,
            "skip-back",
            pcx - guard_icon * 0.5,
            pcy - guard_icon * 0.5,
            guard_icon,
            Rgba::new(
                255,
                255,
                255,
                if prev_enabled {
                    lerp_u8(0xEB, 0xFF, prev_h)
                } else {
                    0x3D
                },
            ),
        );

        // 下一首
        let next_h = input.hover_next.clamp(0.0, 1.0);
        let next_enabled = snap.can_skip_next;
        if next_h > 0.01 && next_enabled {
            let grow = 2.0 * d * next_h;
            fill_round_rect(
                &mut pixmap,
                RectF::new(
                    layout.next.x - grow,
                    layout.next.y - grow,
                    layout.next.w + grow * 2.0,
                    layout.next.h + grow * 2.0,
                ),
                16.0 * d,
                Rgba::new(255, 255, 255, (0x28 as f32 * next_h).round() as u8),
            );
        }
        let (ncx, ncy) = layout.next.center();
        let next_icon = 20.0 * d * (1.0 + 0.08 * next_h);
        draw_icon(
            &mut pixmap,
            "skip-forward",
            ncx - next_icon * 0.5,
            ncy - next_icon * 0.5,
            next_icon,
            Rgba::new(
                255,
                255,
                255,
                if next_enabled {
                    lerp_u8(0xEB, 0xFF, next_h)
                } else {
                    0x3D
                },
            ),
        );

        // 播放/暂停（白色圆底，悬浮轻微放大并提高亮度）
        let play_h = input.hover_play.clamp(0.0, 1.0);
        let play_enabled = snap.has_session;
        let (plcx, plcy) = layout.play.center();
        let play_radius = layout.play.w * 0.5 * (1.0 + 0.06 * play_h);
        if let Some(circle) = PathBuilder::from_circle(plcx, plcy, play_radius) {
            let mut paint = Paint::default();
            let circle_color = if play_enabled {
                Rgba::new(255, 255, 255, lerp_u8(0xF2, 0xFF, play_h))
            } else {
                Rgba::new(255, 255, 255, 0x30)
            };
            paint.set_color(circle_color.to_skia());
            paint.anti_alias = true;
            pixmap.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
        }
        let play_icon = 18.0 * d * (1.0 + 0.06 * play_h);
        let play_color = if play_enabled {
            dark
        } else {
            Rgba::new(255, 255, 255, 0x66)
        };
        let glyph = if snap.is_playing { "pause" } else { "play" };
        draw_icon(
            &mut pixmap,
            glyph,
            plcx - play_icon * 0.5,
            plcy - play_icon * 0.5,
            play_icon,
            play_color,
        );
    }

    let bar_h = input.hover_bar.clamp(0.0, 1.0);
    // 进度条（全宽）
    let track = layout.progress_track;
    let hover = if input.dragging_progress { 1.0 } else { bar_h };
    let height = (4.0 + 2.5 * hover) * d;
    let bar_y = track.y + (track.h - height) * 0.5;
    fill_round_rect(
        &mut pixmap,
        RectF::new(track.x, bar_y, track.w, height),
        height * 0.5,
        Rgba::new(255, 255, 255, (0x3D as f32 + 0x24 as f32 * hover).round() as u8),
    );
    let ratio = input.progress.clamp(0.0, 1.0);
    if ratio > 0.0 {
        fill_round_rect(
            &mut pixmap,
            RectF::new(track.x, bar_y, track.w * ratio, height),
            height * 0.5,
            accent,
        );
    }
    if input.dragging_progress || hover > 0.02 {
        let radius = 5.0 * d * if input.dragging_progress { 1.0 } else { hover };
        let (cx, cy) = (track.x + track.w * ratio, track.y + track.h * 0.5);
        if radius > 0.5 {
            if let Some(circle) = PathBuilder::from_circle(cx, cy, radius) {
                let mut paint = Paint::default();
                paint.set_color(Color::WHITE);
                paint.anti_alias = true;
                pixmap.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
    }
    // 时间：左下已播 / 右下总时长
    if let Some(mask) =
        crate::platform::render_text_mask(&format_time(input.position_ms), 10.5 * d, false, None)
    {
        draw_text(
            &mut pixmap,
            track.x,
            132.0 * d,
            &mask,
            Rgba::new(255, 255, 255, 0xAA),
        );
    }
    let total_text = if input.duration_ms > 0 {
        format_time(input.duration_ms)
    } else {
        "--:--".to_string()
    };
    if let Some(mask) = crate::platform::render_text_mask(&total_text, 10.5 * d, false, None) {
        let tx = wf - 10.0 * d - mask.width as f32;
        draw_text(
            &mut pixmap,
            tx,
            132.0 * d,
            &mask,
            Rgba::new(255, 255, 255, 0xAA),
        );
    }

    Some((pixmap, layout))
}

pub fn hovered_button(layout: &CardLayout, x: f32, y: f32) -> Option<CardButton> {
    for (button, rect) in [
        (CardButton::Previous, layout.previous),
        (CardButton::PlayPause, layout.play),
        (CardButton::Next, layout.next),
        (CardButton::Volume, layout.volume_button),
    ] {
        if rect.contains(x, y) {
            return Some(button);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    #[test]
    fn bar_layout_vertical_matches_powertoys_proportions() {
        // 150% DPI 竖向任务栏：72 物理宽、700 物理高 => 48 DIP 宽
        let layout = compute_bar_layout(72.0, 700.0, 1.5);
        // 封面 = clamp(48-12,18,44)=36 DIP = 54 px
        assert!((layout.cover.w - 54.0).abs() < 0.01);
        assert!((layout.cover.x - 9.0).abs() < 0.01);
        assert!((layout.wave.w - 54.0).abs() < 0.01);
        assert!((layout.wave.x - 9.0).abs() < 0.01);
    }

    #[test]
    fn empty_card_svg_icons_parse() {
        for name in [
            "music",
            "music-gradient",
            "play",
            "pause",
            "skip-back",
            "skip-forward",
            "shuffle",
            "repeat",
            "volume",
            "volume-x",
        ] {
            let svg = icon_svg(name, Rgba::opaque(255, 255, 255)).unwrap();
            assert!(
                resvg::usvg::Tree::from_str(&svg, &resvg::usvg::Options::default()).is_ok(),
                "icon {name} svg should parse"
            );
        }
    }

    #[test]
    fn card_layout_hits_progress_and_buttons() {
        let layout = card_layout(480.0, 240.0, 1.5);
        assert!(layout.progress_track.w > 300.0);
        assert!(hovered_button(&layout, layout.play.x + 2.0, layout.play.y + 2.0) == Some(CardButton::PlayPause));
        assert!(hovered_button(&layout, layout.volume_button.x + 2.0, layout.volume_button.y + 2.0) == Some(CardButton::Volume));
        let outside_x = layout.previous.x - 50.0;
        assert!(hovered_button(&layout, outside_x, layout.play.y + 2.0).is_none());
    }

    #[test]
    fn edge_progress_ring_has_positive_length_for_rounded_and_circle() {
        let pts = rounded_rect_perimeter(0.0, 0.0, 40.0, 40.0, 6.0, 6);
        assert!(pts.len() > 20);
        let circle = rounded_rect_perimeter(0.0, 0.0, 40.0, 40.0, 20.0, 8);
        assert!(circle.len() > 30);
    }

    #[test]
    fn render_bar_produces_non_empty_pixels_for_all_styles() {
        let settings = Settings::default();
        let palette = Palette {
            spectrum: Rgba::opaque(255, 255, 255),
            spectrum_rainbow: false,
            water: Rgba::opaque(255, 255, 255),
            background: Rgba::new(0, 0, 0, 0),
        };
        let levels: Vec<f32> = (0..32).map(|i| 0.2 + 0.6 * ((i as f32) / 31.0)).collect();
        let peaks = levels.clone();
        for style in ["Waveform", "Area", "Bars", "MirroredBars", "PixelBars", "Dots"] {
            let mut s = settings.clone();
            s.spectrum_style = style.into();
            let input = BarRenderInput {
                width: 72,
                height: 480,
                dpi: 1.5,
                vertical: true,
                settings: &s,
                palette: &palette,
                cover: None,
                progress: 0.4,
                levels: &levels,
                peaks: &peaks,
                playing: true,
                cover_hover: 0.0,
                wave_phase: 0.0,
            };
            let pixmap = render_bar(&input).expect("pixmap");
            let ink = pixmap.data().chunks_exact(4).filter(|p| p[3] > 30).count();
            assert!(ink > 500, "style {style} should draw visible pixels, got {ink}");
        }
    }
}
