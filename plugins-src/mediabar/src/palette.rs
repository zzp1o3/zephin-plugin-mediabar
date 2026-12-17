//! 配色解析：任务栏深浅决定前景；频谱颜色支持自适应 / 专辑封面取色 / 系统强调色 / 彩虹 / 自定义。
//!
//! 封面取色的主题对比度调整参考 AF Media Bar 的 `DominantColorCalculator` /
//! `AccentColorPolicy` 口径：深色底提亮暗色并略降饱和，浅色底压低过亮颜色，保证前景可读。

use crate::settings::Settings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn opaque(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub fn with_alpha(self, a: u8) -> Self {
        Self { a, ..self }
    }

    pub fn to_skia(self) -> tiny_skia::Color {
        tiny_skia::Color::from_rgba8(self.r, self.g, self.b, self.a)
    }
}

#[derive(Clone, Debug)]
pub struct Palette {
    /// 频谱画笔颜色（Rainbow 时用作基色 / 仅靠渐变着色）。
    pub spectrum: Rgba,
    pub spectrum_rainbow: bool,
    /// 水位 / 进度中性色。
    pub water: Rgba,
    /// 条底色。
    pub background: Rgba,
}

pub fn resolve(
    settings: &Settings,
    taskbar_dark: bool,
    cover_accent: Option<[u8; 3]>,
    system_accent: [u8; 3],
) -> Palette {
    let foreground = if taskbar_dark {
        Rgba::opaque(255, 255, 255)
    } else {
        Rgba::opaque(0x1A, 0x1A, 0x1A)
    };
    let mut palette = Palette {
        spectrum: foreground,
        spectrum_rainbow: false,
        water: foreground,
        background: Rgba::new(0, 0, 0, 0),
    };

    match settings.spectrum_color.as_str() {
        "Rainbow" => {
            palette.spectrum_rainbow = true;
            palette.spectrum = foreground;
        }
        "Accent" => {
            palette.spectrum = Rgba::opaque(
                system_accent[0],
                system_accent[1],
                system_accent[2],
            );
        }
        "Cover" => {
            let base = cover_accent.unwrap_or(system_accent);
            let adjusted = adjust_for_theme(base, taskbar_dark);
            palette.spectrum = Rgba::opaque(adjusted[0], adjusted[1], adjusted[2]);
        }
        "Custom" => {
            let parsed = parse_color(&settings.spectrum_custom);
            palette.spectrum = parsed.unwrap_or(foreground);
            palette.spectrum.a = 255;
        }
        _ => {}
    }

    match settings.background_color.as_str() {
        "Auto" => {
            palette.background = if taskbar_dark {
                Rgba::new(255, 255, 255, 0x1A)
            } else {
                Rgba::new(0, 0, 0, 0x12)
            };
        }
        "Custom" => {
            palette.background = parse_color(&settings.background_custom).unwrap_or(Rgba::new(0, 0, 0, 0));
        }
        _ => {
            palette.background = Rgba::new(0, 0, 0, 0);
        }
    }
    palette
}

/// 彩虹沿频率轴的 7 段色标（照 PowerToys 媒体栏的彩虹色板）。
pub const RAINBOW_STOPS: [Rgba; 7] = [
    Rgba::opaque(0xFF, 0x3B, 0x30),
    Rgba::opaque(0xFF, 0x95, 0x00),
    Rgba::opaque(0xFF, 0xD6, 0x0A),
    Rgba::opaque(0x34, 0xC7, 0x59),
    Rgba::opaque(0x32, 0xAD, 0xE6),
    Rgba::opaque(0x58, 0x56, 0xD6),
    Rgba::opaque(0xAF, 0x52, 0xDE),
];

/// 解析 `#RRGGBB` 或 `#AARRGGBB`；解析失败返回 None。
pub fn parse_color(text: &str) -> Option<Rgba> {
    let value = text.trim().trim_start_matches('#');
    let (hex, has_alpha) = match value.len() {
        6 => (value, false),
        8 => (value, true),
        _ => return None,
    };
    // 8 位格式按 #AARRGGBB 解析（与设置页提示、PowerToys 媒体栏一致）
    let (a_text, rgb_text) = if has_alpha {
        (&hex[0..2], &hex[2..8])
    } else {
        ("ff", hex)
    };
    let a = u8::from_str_radix(a_text, 16).ok()?;
    let r = u8::from_str_radix(&rgb_text[0..2], 16).ok()?;
    let g = u8::from_str_radix(&rgb_text[2..4], 16).ok()?;
    let b = u8::from_str_radix(&rgb_text[4..6], 16).ok()?;
    Some(Rgba::new(r, g, b, a))
}

/// 感知亮度（ITU-R BT.601），与 PowerToys 媒体栏的深浅判定口径一致。
pub fn luminance(rgb: [u8; 3]) -> f32 {
    0.299 * rgb[0] as f32 + 0.587 * rgb[1] as f32 + 0.114 * rgb[2] as f32
}

/// 按任务栏深浅调整封面主色，保证频谱在任务栏上有足够对比且不过曝。
pub fn adjust_for_theme(rgb: [u8; 3], dark_theme: bool) -> [u8; 3] {
    let (h, mut s, mut v) = rgb_to_hsv(rgb);
    if dark_theme {
        // 深色底：暗色提亮并略降饱和（照 AF：暗色在深色主题下提亮）
        if v < 0.62 {
            v = (v + 0.30).min(0.88);
        }
        if v > 0.96 {
            v = 0.96;
        }
        s = (s * 0.88).clamp(0.18, 0.95);
    } else {
        // 浅色底：压制过亮颜色，保证饱和度看得见
        if v > 0.72 {
            v = 0.66;
        }
        if v < 0.30 {
            v = 0.30;
        }
        s = s.clamp(0.40, 0.95);
    }
    // 相对亮度兜底：深底需要亮色、浅底需要暗色
    let mut out = hsv_to_rgb(h, s, v);
    let lum = luminance(out);
    if dark_theme && lum < 95.0 {
        v = (v + (95.0 - lum) / 255.0).min(0.92);
        out = hsv_to_rgb(h, s, v);
    } else if !dark_theme && lum > 165.0 {
        v = (v - (lum - 165.0) / 255.0).max(0.28);
        out = hsv_to_rgb(h, s, v);
    }
    out
}

fn rgb_to_hsv(rgb: [u8; 3]) -> (f32, f32, f32) {
    let r = rgb[0] as f32 / 255.0;
    let g = rgb[1] as f32 / 255.0;
    let b = rgb[2] as f32 / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let c = max - min;
    let h = if c <= 1e-6 {
        0.0
    } else if (max - r).abs() <= 1e-6 {
        ((g - b) / c).rem_euclid(6.0) / 6.0
    } else if (max - g).abs() <= 1e-6 {
        ((b - r) / c + 2.0) / 6.0
    } else {
        ((r - g) / c + 4.0) / 6.0
    };
    let s = if max <= 1e-6 { 0.0 } else { c / max };
    (h, s, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [u8; 3] {
    let h = h.rem_euclid(1.0) * 6.0;
    let i = h.floor() as i32;
    let f = h - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match i {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [
        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_color("#4CC2FF"), Some(Rgba::new(0x4C, 0xC2, 0xFF, 255)));
        assert_eq!(parse_color("26ffffff"), Some(Rgba::new(255, 255, 255, 0x26)));
        assert_eq!(parse_color("#12"), None);
    }

    #[test]
    fn adjust_lifts_dark_colors_on_dark_taskbar_and_separates_light() {
        let dark = adjust_for_theme([30, 20, 50], true);
        assert!(luminance(dark) > luminance([30, 20, 50]));
        let light = adjust_for_theme([240, 240, 240], false);
        assert!(luminance(light) < 190.0);
    }

    #[test]
    fn palette_fronts_and_backgrounds_follow_taskbar() {
        let s = Settings::default();
        let dark = resolve(&s, true, None, [0, 120, 212]);
        assert_eq!(dark.spectrum, Rgba::opaque(255, 255, 255));
        assert_eq!(dark.background.a, 0);
        let mut s2 = Settings::default();
        s2.background_color = "Auto".into();
        let light = resolve(&s2, false, None, [0, 120, 212]);
        assert_eq!(light.spectrum, Rgba::opaque(0x1A, 0x1A, 0x1A));
        assert_eq!(light.background, Rgba::new(0, 0, 0, 0x12));
    }
}
