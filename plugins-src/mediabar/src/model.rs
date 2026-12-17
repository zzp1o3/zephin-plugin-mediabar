//! 共享数据模型：媒体会话快照、封面与主色提取。

use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct Artwork {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// 封面主色（原始 RGB，未按主题调整；调色板解析时再按任务栏深浅调整）。
    pub accent: Option<[u8; 3]>,
}

/// 某一时刻的媒体会话快照（UI 只认这个，不直接碰 WinRT 对象）。
#[derive(Clone, Debug)]
pub struct MediaSnapshot {
    pub has_session: bool,
    pub title: String,
    pub artist: String,
    /// 发布会话的应用 AUMID（如 `CloudMusic.exe`）。
    pub source_app_id: String,
    pub artwork: Option<Arc<Artwork>>,
    pub is_playing: bool,
    pub can_skip_next: bool,
    pub can_skip_previous: bool,
    /// 随机播放开关（播放器不给时为 None → 按钮置灰）。
    pub shuffle: Option<bool>,
    /// 循环模式：None / Track / List；取不到为空串。
    pub repeat_mode: String,
    pub duration_ms: i64,
    pub position_ms: i64,
    pub position_stamp: Instant,
}

impl Default for MediaSnapshot {
    fn default() -> Self {
        Self {
            has_session: false,
            title: String::new(),
            artist: String::new(),
            source_app_id: String::new(),
            artwork: None,
            is_playing: false,
            can_skip_next: false,
            can_skip_previous: false,
            shuffle: None,
            repeat_mode: String::new(),
            duration_ms: 0,
            position_ms: 0,
            position_stamp: Instant::now(),
        }
    }
}

impl MediaSnapshot {
    /// 按时间外推出"此刻播到哪了"（毫秒）。
    pub fn position_at(&self, now: Instant) -> i64 {
        if !self.has_session {
            return 0;
        }
        if !self.is_playing {
            return self.position_ms.max(0);
        }
        let elapsed = now.saturating_duration_since(self.position_stamp).as_millis() as i64;
        let mut pos = self.position_ms.saturating_add(elapsed);
        if self.duration_ms > 0 {
            pos = pos.min(self.duration_ms);
        }
        pos.max(0)
    }

    /// 水位进度 0~1；没有时长（直播流）返回 0。
    pub fn progress_at(&self, now: Instant) -> f32 {
        if self.duration_ms <= 0 {
            return 0.0;
        }
        (self.position_at(now) as f64 / self.duration_ms as f64).clamp(0.0, 1.0) as f32
    }
}

/// 从 RGBA 像素提取封面主色（AF `DominantColorCalculator.FindHistogramPeak` 口径）：
/// 4 bit/通道量化直方图，按色度平方加权，跳过透明 / 近黑 / 近白 / 低饱和像素；
/// 返回量化桶中心处像素的平均色，空结果返回 None（调用方回退强调色）。
pub fn dominant_color(pixels: &[u8], width: u32, height: u32) -> Option<[u8; 3]> {
    if width == 0 || height == 0 || pixels.len() < (width as usize * height as usize * 4) {
        return None;
    }
    const BINS: usize = 16;
    let mut histogram = vec![0u32; BINS * BINS * BINS];
    let mut counts = vec![0u32; BINS * BINS * BINS];
    let mut sums = vec![[0u64; 3]; BINS * BINS * BINS];
    let total = (width as usize) * (height as usize);
    let step = (total / 4096).max(1);
    let mut index = 0usize;
    while index < total {
        let off = index * 4;
        let r = pixels[off];
        let g = pixels[off + 1];
        let b = pixels[off + 2];
        let a = pixels[off + 3];
        index += step;
        if a < 128 {
            continue;
        }
        let rf = r as f32 / 255.0;
        let gf = g as f32 / 255.0;
        let bf = b as f32 / 255.0;
        let max = rf.max(gf).max(bf);
        let min = rf.min(gf).min(bf);
        let chroma = max - min;
        let lightness = (max + min) * 0.5;
        if chroma < 0.15 || lightness < 0.15 || lightness > 0.85 {
            continue;
        }
        let weight = ((chroma * chroma) * 100.0) as u32;
        let ri = (r >> 4) as usize;
        let gi = (g >> 4) as usize;
        let bi = (b >> 4) as usize;
        let bin = (ri * BINS + gi) * BINS + bi;
        histogram[bin] = histogram[bin].saturating_add(weight);
        counts[bin] += 1;
        sums[bin][0] += r as u64;
        sums[bin][1] += g as u64;
        sums[bin][2] += b as u64;
    }
    let mut best = 0usize;
    let mut best_count = 0u32;
    for (i, &count) in histogram.iter().enumerate() {
        if count > best_count {
            best_count = count;
            best = i;
        }
    }
    if best_count == 0 {
        return None;
    }
    let n = counts[best].max(1) as u64;
    Some([
        (sums[best][0] / n) as u8,
        (sums[best][1] / n) as u8,
        (sums[best][2] / n) as u8,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_extrapolates_only_when_playing() {
        let mut s = MediaSnapshot {
            has_session: true,
            is_playing: true,
            duration_ms: 10_000,
            position_ms: 2_000,
            position_stamp: Instant::now(),
            ..Default::default()
        };
        let later = s.position_stamp + std::time::Duration::from_millis(1_500);
        assert_eq!(s.position_at(later), 3_500);
        assert!((s.progress_at(later) - 0.35).abs() < 1e-4);
        s.is_playing = false;
        assert_eq!(s.position_at(later), 2_000);
    }

    #[test]
    fn dominant_color_picks_vivid_cluster_and_ignores_grayscale() {
        let mut pixels = Vec::new();
        // 100 个亮红色像素
        for _ in 0..100 {
            pixels.extend_from_slice(&[220, 30, 40, 255]);
        }
        // 100 个灰色像素（低饱和，应被忽略）
        for _ in 0..100 {
            pixels.extend_from_slice(&[128, 128, 128, 255]);
        }
        let c = dominant_color(&pixels, 20, 10).expect("accent");
        assert_eq!(c, [220, 30, 40]);
        let gray_only = vec![128u8, 128, 128, 255].repeat(20);
        assert!(dominant_color(&gray_only, 10, 2).is_none());
    }
}
