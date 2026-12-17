//! 媒体栏插件设置：由宿主声明式设置页写入 `plugin-state/com.zephin.mediabar.json`，
//! 通过 `initialize` / `settings_changed` 推送给进程。所有字段都按容错口径解析并规范化。

use serde_json::Value;

pub const BAND_COUNT_MIN: usize = 9;
pub const BAND_COUNT_MAX: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// 悬停控制卡片（标题 / 歌手 / 可拖进度 / 播放控制 / 来源应用音量）。
    pub hover_card: bool,
    /// 悬停卡片玻璃光效强度（0~100，封面色渐变/发光强度）。
    pub card_glow: i32,
    /// 没有任何媒体会话时整条隐藏。
    pub hide_when_idle: bool,
    /// Start / Center / End（任务栏空闲段里的落点）。
    pub position: String,
    /// 频谱样式：Waveform / Area / Bars / MirroredBars / PixelBars / Dots。
    pub spectrum_style: String,
    /// 频段柱数（9~32）。
    pub band_count: usize,
    /// 固定频谱长度（DIP）；0 = 自适应占满空闲段。
    pub waveform_height: i32,
    /// 是否显示峰值标记（AF 风格，默认关闭）。
    pub show_peaks: bool,
    /// 频谱颜色：Auto / Cover / Accent / Rainbow / Custom。
    pub spectrum_color: String,
    /// 自定义频谱色 #RRGGBB。
    pub spectrum_custom: String,
    pub spectrum_min_hz: f64,
    pub spectrum_max_hz: f64,
    pub spectrum_sensitivity_db: f64,
    /// 刷新率（10/20/30/60）。
    pub spectrum_refresh_hz: i32,
    /// 底色：Transparent / Auto / Custom。
    pub background_color: String,
    /// 自定义底色 #AARRGGBB。
    pub background_custom: String,
    /// 进度样式：Water（水位）/ Edge（封面边缘线）/ Wave（双层水波）。
    pub progress_style: String,
    /// 封面圆角（DIP）；0 = 自动。
    pub cover_radius: i32,
    /// 鼠标停在栏上滚轮切歌。
    pub wheel_skip_track: bool,
    /// 无会话时点封面要唤起的播放器 exe。
    pub player_path: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hover_card: true,
            card_glow: 65,
            hide_when_idle: true,
            position: "Start".into(),
            spectrum_style: "Waveform".into(),
            band_count: BAND_COUNT_MAX,
            waveform_height: 0,
            show_peaks: false,
            spectrum_color: "Auto".into(),
            spectrum_custom: String::new(),
            spectrum_min_hz: 45.0,
            spectrum_max_hz: 20000.0,
            spectrum_sensitivity_db: 0.0,
            spectrum_refresh_hz: 20,
            background_color: "Transparent".into(),
            background_custom: String::new(),
            progress_style: "Water".into(),
            cover_radius: 0,
            wheel_skip_track: true,
            player_path: String::new(),
        }
    }
}

impl Settings {
    pub fn from_value(value: &Value) -> Self {
        let mut out = Self::default();
        let Some(obj) = value.as_object() else {
            return out;
        };
        let bool_of = |key: &str, fallback: bool| {
            obj.get(key).and_then(Value::as_bool).unwrap_or(fallback)
        };
        let str_of = |key: &str| -> Option<String> {
            obj.get(key).and_then(Value::as_str).map(|s| s.to_string())
        };
        let num_of = |key: &str| -> Option<f64> {
            obj.get(key).and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_i64().map(|i| i as f64))
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
        };

        out.hover_card = bool_of("hover_card", out.hover_card);
        if let Some(v) = num_of("card_glow") {
            out.card_glow = (v.round() as i64).clamp(0, 100) as i32;
        }
        out.hide_when_idle = bool_of("hide_when_idle", out.hide_when_idle);
        if let Some(v) = str_of("position") {
            out.position = normalize_position(&v);
        }
        if let Some(v) = str_of("spectrum_style") {
            out.spectrum_style = normalize_style(&v);
        }
        if let Some(v) = num_of("band_count") {
            out.band_count = (v.round() as i64).clamp(BAND_COUNT_MIN as i64, BAND_COUNT_MAX as i64) as usize;
        }
        if let Some(v) = num_of("waveform_height") {
            out.waveform_height = (v.round() as i64).clamp(0, 900) as i32;
        }
        out.show_peaks = bool_of("show_peaks", out.show_peaks);
        if let Some(v) = str_of("spectrum_color") {
            out.spectrum_color = normalize_color_mode(&v);
        }
        if let Some(v) = str_of("spectrum_custom") {
            out.spectrum_custom = v;
        }
        if let Some(v) = num_of("spectrum_min_hz") {
            out.spectrum_min_hz = v.clamp(20.0, 5000.0);
        }
        if let Some(v) = num_of("spectrum_max_hz") {
            out.spectrum_max_hz = v.clamp(200.0, 24000.0);
        }
        if out.spectrum_max_hz < out.spectrum_min_hz.max(20.0) * 2.0 {
            out.spectrum_max_hz = (out.spectrum_min_hz * 2.0).min(24000.0);
        }
        if let Some(v) = num_of("spectrum_sensitivity_db") {
            out.spectrum_sensitivity_db = v.clamp(-24.0, 24.0);
        }
        if let Some(v) = num_of("spectrum_refresh_hz") {
            out.spectrum_refresh_hz = normalize_refresh_hz(v.round() as i32);
        }
        if let Some(v) = str_of("background_color") {
            out.background_color = normalize_background(&v);
        }
        if let Some(v) = str_of("background_custom") {
            out.background_custom = v;
        }
        if let Some(v) = str_of("progress_style") {
            out.progress_style = normalize_progress_style(&v);
        }
        if let Some(v) = num_of("cover_radius") {
            out.cover_radius = (v.round() as i64).clamp(0, 64) as i32;
        }
        out.wheel_skip_track = bool_of("wheel_skip_track", out.wheel_skip_track);
        if let Some(v) = str_of("player_path") {
            out.player_path = crate::wake::normalize_path(&v);
        }
        out
    }

    pub fn refresh_hz(&self) -> i32 {
        normalize_refresh_hz(self.spectrum_refresh_hz)
    }

    pub fn band_count(&self) -> usize {
        self.band_count.clamp(BAND_COUNT_MIN, BAND_COUNT_MAX)
    }

}

pub fn normalize_position(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "center" => "Center".into(),
        "end" => "End".into(),
        _ => "Start".into(),
    }
}

pub fn normalize_refresh_hz(value: i32) -> i32 {
    match value {
        10 | 20 | 30 | 60 => value,
        _ => 20,
    }
}

pub fn normalize_style(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "area" => "Area",
        "bars" => "Bars",
        "mirroredbars" | "mirrored_bars" | "mirrored-bars" => "MirroredBars",
        "pixelbars" | "pixel_bars" | "pixel-bars" => "PixelBars",
        "dots" => "Dots",
        _ => "Waveform",
    }
    .into()
}

pub fn normalize_color_mode(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "cover" => "Cover",
        "accent" => "Accent",
        "rainbow" => "Rainbow",
        "custom" => "Custom",
        _ => "Auto",
    }
    .into()
}

pub fn normalize_background(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => "Auto",
        "custom" => "Custom",
        _ => "Transparent",
    }
    .into()
}

pub fn normalize_progress_style(value: &str) -> String {
    match value.trim().to_ascii_lowercase().as_str() {
        "edge" => "Edge",
        "wave" => "Wave",
        _ => "Water",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_normalizes_manifest_settings() {
        let s = Settings::from_value(&json!({
            "hover_card": false,
            "card_glow": 150,
            "hide_when_idle": false,
            "position": "end",
            "spectrum_style": "mirrored_bars",
            "band_count": 99,
            "waveform_height": -5,
            "show_peaks": true,
            "spectrum_color": "cover",
            "spectrum_custom": "#4CC2FF",
            "spectrum_min_hz": 5000.0,
            "spectrum_max_hz": 2000.0,
            "spectrum_sensitivity_db": 50.0,
            "spectrum_refresh_hz": "30",
            "background_color": "auto",
            "background_custom": "#26FFFFFF",
            "progress_style": "wave",
            "cover_radius": 100,
            "wheel_skip_track": false,
            "player_path": "\"D:\\CloudMusic\\cloudmusic.exe\" --foo"
        }));
        assert!(!s.hover_card);
        assert_eq!(s.card_glow, 100);
        assert!(!s.hide_when_idle);
        assert_eq!(s.position, "End");
        assert_eq!(s.spectrum_style, "MirroredBars");
        assert_eq!(s.band_count, BAND_COUNT_MAX);
        assert_eq!(s.waveform_height, 0);
        assert!(s.show_peaks);
        assert_eq!(s.spectrum_color, "Cover");
        assert_eq!(s.spectrum_min_hz, 5000.0);
        assert_eq!(s.spectrum_max_hz, 10000.0);
        assert_eq!(s.spectrum_sensitivity_db, 24.0);
        assert_eq!(s.spectrum_refresh_hz, 30);
        assert_eq!(s.background_color, "Auto");
        assert_eq!(s.progress_style, "Wave");
        assert_eq!(s.cover_radius, 64);
        assert!(!s.wheel_skip_track);
        assert_eq!(s.player_path, "D:\\CloudMusic\\cloudmusic.exe");
    }

    #[test]
    fn unknown_values_fall_back_to_defaults() {
        let s = Settings::from_value(&json!({
            "position": "weird",
            "spectrum_style": "nope",
            "spectrum_color": "nope",
            "progress_style": "nope",
            "spectrum_refresh_hz": 17
        }));
        assert_eq!(s.position, "Start");
        assert_eq!(s.spectrum_style, "Waveform");
        assert_eq!(s.spectrum_color, "Auto");
        assert_eq!(s.progress_style, "Water");
        assert_eq!(s.spectrum_refresh_hz, 20);
    }
}
