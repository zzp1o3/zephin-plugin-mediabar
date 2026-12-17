//! 音频回环采集与频谱分析。
//!
//! - 采集：WASAPI loopback（默认播放设备混音，单声道 float），口径对照 PowerToys 媒体栏 `LoopbackCapture`。
//! - 分析：环形缓冲 + radix-2 FFT + 对数频段 + 相对 dB 窗口。
//!   窗函数 / FFT 点数 / 频段积分按 AF Media Bar 的 `SpectrumAnalysisPolicy`：
//!   Blackman 窗、按采样率选 1024~8192 点（目标 bin 宽 40 Hz）、功率谱按分数 bin 线性插值积分、
//!   1 kHz 参考的 +3 dB/倍频程倾斜补偿；电平映射沿用 PowerToys 的参考峰值（12 dB/s 衰减、40 dB 动态范围）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const BAND_COUNT_MAX: usize = 32;

const MIN_FFT_SIZE: usize = 1024;
const MAX_FFT_SIZE: usize = 8192;
const TARGET_BIN_WIDTH_HZ: f64 = 40.0;
const TILT_REFERENCE_HZ: f64 = 1000.0;
const TILT_DB_PER_OCTAVE: f64 = 3.0;
const DYNAMIC_RANGE_DB: f64 = 40.0;
const REFERENCE_DECAY_DB_PER_SECOND: f64 = 12.0;

#[derive(Clone, Debug, PartialEq)]
pub struct AnalyzerConfig {
    pub min_hz: f64,
    pub max_hz: f64,
    pub sensitivity_db: f64,
    pub band_count: usize,
}

impl Default for AnalyzerConfig {
    fn default() -> Self {
        Self {
            min_hz: 45.0,
            max_hz: 20_000.0,
            sensitivity_db: 0.0,
            band_count: BAND_COUNT_MAX,
        }
    }
}

pub struct SpectrumAnalyzer {
    ring: Vec<f32>,
    ring_count: usize,
    ring_write: usize,
    sample_rate: i32,
    fft_size: usize,
    window: Vec<f64>,
    windowed: Vec<f64>,
    real: Vec<f64>,
    imaginary: Vec<f64>,
    power: Vec<f64>,
    band_edges: Vec<f64>,

    min_hz: f64,
    max_hz: f64,
    sensitivity_db: f64,
    band_count: usize,

    reference_peak_db: f64,
    last_compute: Option<Instant>,
}

impl SpectrumAnalyzer {
    pub fn new() -> Self {
        let fft_size = resolve_fft_size(48_000);
        let mut analyzer = Self {
            ring: vec![0.0; MAX_FFT_SIZE * 4],
            ring_count: 0,
            ring_write: 0,
            sample_rate: 48_000,
            fft_size,
            window: vec![0.0; MAX_FFT_SIZE],
            windowed: vec![0.0; MAX_FFT_SIZE],
            real: vec![0.0; MAX_FFT_SIZE],
            imaginary: vec![0.0; MAX_FFT_SIZE],
            power: vec![0.0; MAX_FFT_SIZE / 2],
            band_edges: vec![0.0; BAND_COUNT_MAX + 1],
            min_hz: 45.0,
            max_hz: 20_000.0,
            sensitivity_db: 0.0,
            band_count: BAND_COUNT_MAX,
            reference_peak_db: -20.0,
            last_compute: None,
        };
        analyzer.rebuild_window();
        analyzer.rebuild_band_edges();
        analyzer
    }

    pub fn sample_rate(&self) -> i32 {
        self.sample_rate
    }

    pub fn set_sample_rate(&mut self, rate: i32) {
        if rate <= 0 || rate == self.sample_rate {
            return;
        }
        self.sample_rate = rate;
        self.fft_size = resolve_fft_size(rate);
        self.rebuild_window();
        self.ring_count = 0;
        self.ring_write = 0;
    }

    pub fn configure(&mut self, cfg: &AnalyzerConfig) {
        let min = cfg.min_hz.clamp(20.0, 5000.0);
        let max = cfg.max_hz.clamp((min * 2.0).max(200.0), 24_000.0);
        let sens = cfg.sensitivity_db.clamp(-24.0, 24.0);
        let count = cfg.band_count.clamp(crate::settings::BAND_COUNT_MIN, BAND_COUNT_MAX);
        if (min - self.min_hz).abs() < 0.01
            && (max - self.max_hz).abs() < 0.01
            && (sens - self.sensitivity_db).abs() < 0.001
            && count == self.band_count
        {
            return;
        }
        self.min_hz = min;
        self.max_hz = max;
        self.sensitivity_db = sens;
        self.band_count = count;
        self.rebuild_band_edges();
    }

    pub fn append(&mut self, data: &[f32]) {
        if data.is_empty() {
            return;
        }
        let cap = self.ring.len();
        let count = data.len().min(cap);
        let start = data.len() - count;
        for &sample in &data[start..] {
            self.ring[self.ring_write] = sample;
            self.ring_write = (self.ring_write + 1) % cap;
        }
        self.ring_count = (self.ring_count + count).min(cap);
    }

    pub fn reset(&mut self) {
        self.reference_peak_db = -20.0;
        self.ring_count = 0;
        self.ring_write = 0;
        self.last_compute = None;
    }

    /// 算一次原始频段幅度（未做 dB 归一化）；样本不够返回 None。
    pub fn compute_bands(&mut self, bands: &mut [f32]) -> Option<f64> {
        let now = Instant::now();
        let delta = self
            .last_compute
            .map(|t| now.saturating_duration_since(t).as_secs_f64().clamp(0.001, 0.5))
            .unwrap_or(0.05);
        self.last_compute = Some(now);

        let size = self.fft_size;
        if self.ring_count < size || bands.len() < self.band_count {
            return None;
        }
        let cap = self.ring.len();
        let start = (self.ring_write + cap - size) % cap;
        for i in 0..size {
            self.windowed[i] = self.ring[(start + i) % cap] as f64 * self.window[i];
        }
        let rate = self.sample_rate.max(1) as f64;

        for i in 0..size {
            self.real[i] = self.windowed[i];
            self.imaginary[i] = 0.0;
        }
        transform_fft(&mut self.real[..size], &mut self.imaginary[..size]);

        let half = size / 2;
        let scale = 1.0 / (rate * size as f64);
        let gain = 10f64.powf(self.sensitivity_db / 10.0);
        for i in 0..half {
            let re = self.real[i];
            let im = self.imaginary[i];
            self.power[i] = (re * re + im * im) * scale * gain;
        }
        let bin_width = rate / size as f64;
        for band in 0..self.band_count {
            let low = self.band_edges[band];
            let high = self.band_edges[band + 1];
            let mut integrated = integrate_band_power(&self.power[..half], bin_width, low, high);
            let center = (low * high).sqrt();
            let tilt = 10f64.powf(TILT_DB_PER_OCTAVE * (center / TILT_REFERENCE_HZ).log2() / 10.0);
            integrated *= tilt;
            bands[band] = integrated.max(0.0).sqrt() as f32;
        }
        Some(delta)
    }

    /// 把原始频段幅度映射成 0~1 显示电平（相对参考峰值，参考峰值按 12 dB/s 衰减）。
    pub fn apply_levels(&mut self, bands: &[f32], delta_seconds: f64, output: &mut [f32]) {
        let count = self.band_count.min(bands.len()).min(output.len());
        let mut max_db = f64::NEG_INFINITY;
        let mut dbs_inline = [0.0f64; BAND_COUNT_MAX];
        for i in 0..count {
            let db = 20.0 * ((bands[i] as f64) + 1e-7).log10();
            dbs_inline[i] = db;
            if db > max_db {
                max_db = db;
            }
        }
        if max_db > self.reference_peak_db {
            self.reference_peak_db = max_db;
        } else {
            self.reference_peak_db -= REFERENCE_DECAY_DB_PER_SECOND * delta_seconds;
            if max_db > self.reference_peak_db {
                self.reference_peak_db = max_db;
            }
        }
        let floor = self.reference_peak_db - DYNAMIC_RANGE_DB;
        for i in 0..count {
            let normalized = (dbs_inline[i] - floor) / DYNAMIC_RANGE_DB;
            output[i] = normalized.clamp(0.0, 1.0) as f32;
        }
    }

    #[cfg(test)]
    pub fn band_center_frequency(&self, index: usize) -> f64 {
        let low = self.band_edges[index.min(self.band_count - 1)];
        let high = self.band_edges[(index + 1).min(self.band_count)];
        (low * high).sqrt()
    }

    fn rebuild_window(&mut self) {
        let size = self.fft_size;
        for i in 0..size {
            let phase = 2.0 * std::f64::consts::PI * i as f64 / (size - 1) as f64;
            self.window[i] = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
        }
    }

    fn rebuild_band_edges(&mut self) {
        let count = self.band_count.max(1);
        let ratio = (self.max_hz / self.min_hz).powf(1.0 / count as f64);
        for i in 0..=count {
            self.band_edges[i] = self.min_hz * ratio.powi(i as i32);
        }
    }
}

impl Default for SpectrumAnalyzer {
    fn default() -> Self {
        Self::new()
    }
}

pub fn resolve_fft_size(sample_rate: i32) -> usize {
    if sample_rate <= 0 {
        return MIN_FFT_SIZE;
    }
    let desired = (sample_rate as f64 / TARGET_BIN_WIDTH_HZ).ceil() as usize;
    let mut size = MIN_FFT_SIZE;
    while size < desired && size < MAX_FFT_SIZE {
        size <<= 1;
    }
    size.min(MAX_FFT_SIZE)
}

/// 在功率谱上按频率区间积分并返回平均功率（AF `IntegrateBandPower` 口径：
/// bin i 的中心在 (i+0.5)·binWidth，区间内按不超过半个 bin 的间距采样并线性插值）。
fn integrate_band_power(power: &[f64], bin_width: f64, low_hz: f64, high_hz: f64) -> f64 {
    if power.is_empty() || !(bin_width > 0.0) || !low_hz.is_finite() || !high_hz.is_finite() {
        return 0.0;
    }
    let first_center = bin_width * 0.5;
    let last_center = (power.len() as f64 - 0.5) * bin_width;
    let low = low_hz.clamp(first_center, last_center);
    let high = high_hz.clamp(first_center, last_center);
    if high <= low {
        return interpolate_power(power, bin_width, low);
    }
    let samples = (((high - low) / (bin_width * 0.5)).ceil() as usize + 1).max(2);
    let mut sum = 0.0;
    for i in 0..samples {
        let freq = low + (high - low) * i as f64 / (samples - 1) as f64;
        sum += interpolate_power(power, bin_width, freq);
    }
    sum / samples as f64
}

fn interpolate_power(power: &[f64], bin_width: f64, frequency: f64) -> f64 {
    let position = frequency / bin_width - 0.5;
    let lower = position.floor() as isize;
    if lower < 0 {
        return power[0];
    }
    let lower = lower as usize;
    if lower >= power.len() - 1 {
        return *power.last().unwrap_or(&0.0);
    }
    let fraction = (position - lower as f64) as f64;
    let first = power[lower];
    let second = power[lower + 1];
    first + (second - first) * fraction
}

fn transform_fft(real: &mut [f64], imaginary: &mut [f64]) {
    let size = real.len().min(imaginary.len());
    if size < 2 {
        return;
    }
    let mut j = 0usize;
    for i in 1..size {
        let mut bit = size >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            real.swap(i, j);
            imaginary.swap(i, j);
        }
    }
    let mut length = 2usize;
    while length <= size {
        let angle = -2.0 * std::f64::consts::PI / length as f64;
        let w_real = angle.cos();
        let w_imag = angle.sin();
        let mut i = 0usize;
        while i < size {
            let mut cur_real = 1.0;
            let mut cur_imag = 0.0;
            let half = length / 2;
            for j in 0..half {
                let even = i + j;
                let odd = even + half;
                let odd_real = real[odd] * cur_real - imaginary[odd] * cur_imag;
                let odd_imag = real[odd] * cur_imag + imaginary[odd] * cur_real;
                real[odd] = real[even] - odd_real;
                imaginary[odd] = imaginary[even] - odd_imag;
                real[even] += odd_real;
                imaginary[even] += odd_imag;
                let next_real = cur_real * w_real - cur_imag * w_imag;
                cur_imag = cur_real * w_imag + cur_imag * w_real;
                cur_real = next_real;
            }
            i += length;
        }
        length <<= 1;
    }
}

// ───────────────────────────── WASAPI 回环采集

const CAPTURE_BACKOFF_MIN: Duration = Duration::from_secs(2);
const CAPTURE_BACKOFF_MAX: Duration = Duration::from_secs(30);
const CAPTURE_STOP_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// 采集失败退避状态机（纯逻辑，便于单测）：2s 起步、指数翻倍、上限 30s；
/// 只有真正采集算出频谱成功后才复位，避免"启动失败 → 每 16ms 重试"风暴。
#[derive(Debug, Default)]
struct CaptureBackoff {
    delay: Duration,
    next_attempt: Option<Instant>,
}

impl CaptureBackoff {
    fn on_failure(&mut self, now: Instant) {
        self.delay = if self.delay.is_zero() {
            CAPTURE_BACKOFF_MIN
        } else {
            (self.delay * 2).min(CAPTURE_BACKOFF_MAX)
        };
        self.next_attempt = Some(now + self.delay);
    }

    fn on_success(&mut self) {
        self.delay = Duration::ZERO;
        self.next_attempt = None;
    }

    fn reset(&mut self) {
        self.delay = Duration::ZERO;
        self.next_attempt = None;
    }

    fn can_start(&self, now: Instant) -> bool {
        self.next_attempt.map(|t| now >= t).unwrap_or(true)
    }

    fn current_delay(&self) -> Duration {
        self.delay
    }
}

struct CaptureHandle {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<bool>>,
}

/// 回环采集引擎：UI 线程按需启停，采集线程把解码后的单声道样本塞进分析器。
pub struct AudioEngine {
    analyzer: Arc<Mutex<SpectrumAnalyzer>>,
    capture: Option<CaptureHandle>,
    backoff: CaptureBackoff,
}

impl AudioEngine {
    pub fn new() -> Self {
        Self {
            analyzer: Arc::new(Mutex::new(SpectrumAnalyzer::new())),
            capture: None,
            backoff: CaptureBackoff::default(),
        }
    }

    /// 回收已结束的采集线程；异常退出则按指数退避安排下次重试。
    fn reap(&mut self) {
        let finished = self
            .capture
            .as_ref()
            .and_then(|h| h.thread.as_ref())
            .map(|t| t.is_finished())
            .unwrap_or(false);
        if !finished {
            return;
        }
        let Some(handle) = self.capture.take() else {
            return;
        };
        let joined = handle
            .thread
            .map(|t| t.join().unwrap_or(false))
            .unwrap_or(false);
        if !joined {
            self.backoff.on_failure(Instant::now());
            crate::log(&format!(
                "回环采集失败，{} 秒后重试",
                self.backoff.current_delay().as_secs()
            ));
        }
    }

    pub fn is_running(&mut self) -> bool {
        self.reap();
        self.capture
            .as_ref()
            .and_then(|h| h.thread.as_ref())
            .map(|t| !t.is_finished())
            .unwrap_or(false)
    }

    pub fn start(&mut self) {
        self.reap();
        if self.is_running() {
            return;
        }
        let now = Instant::now();
        if !self.backoff.can_start(now) {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let analyzer = self.analyzer.clone();
        let stop_thread = stop.clone();
        match std::thread::Builder::new()
            .name("zephin-mediabar-loopback".into())
            .spawn(move || capture_thread(analyzer, stop_thread))
        {
            Ok(thread) => {
                self.capture = Some(CaptureHandle {
                    stop,
                    thread: Some(thread),
                });
            }
            Err(err) => {
                self.backoff.on_failure(Instant::now());
                crate::log(&format!(
                    "创建回环采集线程失败：{err}（{} 秒后重试）",
                    self.backoff.current_delay().as_secs()
                ));
            }
        }
    }

    pub fn stop(&mut self) {
        self.backoff.reset();
        if let Some(mut handle) = self.capture.take() {
            handle.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = handle.thread.take() {
                if crate::join_with_timeout(thread, CAPTURE_STOP_JOIN_TIMEOUT).is_none() {
                    crate::log("回环采集线程停止超时，已放弃等待");
                }
            }
            if let Ok(mut analyzer) = self.analyzer.lock() {
                analyzer.reset();
            }
        }
    }

    pub fn restart(&mut self) {
        self.stop();
        self.start();
    }

    /// 计算一轮频段与显示电平；返回 false 表示采集还没攒够样本。
    pub fn compute(
        &mut self,
        cfg: &AnalyzerConfig,
        bands: &mut [f32; BAND_COUNT_MAX],
        levels: &mut [f32; BAND_COUNT_MAX],
    ) -> bool {
        let Ok(mut analyzer) = self.analyzer.lock() else {
            return false;
        };
        analyzer.configure(cfg);
        match analyzer.compute_bands(bands) {
            Some(delta) => {
                analyzer.apply_levels(bands, delta, levels);
                // 真正采到数据才算成功，复位失败退避
                self.backoff.on_success();
                true
            }
            None => false,
        }
    }

    pub fn sample_rate(&self) -> i32 {
        self.analyzer
            .lock()
            .map(|a| a.sample_rate())
            .unwrap_or(0)
    }

    #[cfg(test)]
    fn force_backoff_for_test(&mut self, now: Instant) {
        self.backoff.on_failure(now);
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 返回 true 表示正常停止（`stop` 已置位或采集循环正常退出），false 表示启动/运行期失败。
fn capture_thread(analyzer: Arc<Mutex<SpectrumAnalyzer>>, stop: Arc<AtomicBool>) -> bool {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let ok = match run_capture(&analyzer, &stop) {
        Ok(()) => true,
        Err(err) => {
            if !stop.load(Ordering::SeqCst) {
                crate::log(&format!("回环采集失败：{err}"));
            }
            false
        }
    };
    if hr.is_ok() {
        unsafe { CoUninitialize() };
    }
    ok
}

fn run_capture(
    analyzer: &Arc<Mutex<SpectrumAnalyzer>>,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    use windows::Win32::Media::Audio::{
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
        IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, CoCreateInstance, CoTaskMemFree,
    };

    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("创建音频设备枚举器失败: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("获取默认播放设备失败: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("激活 IAudioClient 失败: {e}"))?;
        let fmt_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("获取混音格式失败: {e}"))?;
        struct FormatGuard(*mut windows::Win32::Media::Audio::WAVEFORMATEX);
        impl Drop for FormatGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { CoTaskMemFree(Some(self.0 as *const std::ffi::c_void)) };
                }
            }
        }
        let _guard = FormatGuard(fmt_ptr);
        let format = *fmt_ptr;
        let channels = format.nChannels.max(1) as usize;
        let sample_rate = format.nSamplesPerSec;
        let bits = format.wBitsPerSample as usize;
        let mut is_float = format.wFormatTag == 3;
        if format.wFormatTag == 0xFFFE && format.cbSize >= 22 {
            let sub_tag = *(fmt_ptr
                .cast::<u8>()
                .add(24)
                .cast::<u32>());
            is_float = sub_tag == 3;
        }

        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                fmt_ptr,
                None,
            )
            .map_err(|e| format!("初始化回环流失败: {e}"))?;
        let capture: IAudioCaptureClient = client
            .GetService()
            .map_err(|e| format!("获取 IAudioCaptureClient 失败: {e}"))?;
        if let Ok(mut a) = analyzer.lock() {
            a.set_sample_rate(sample_rate as i32);
            a.reset();
        }
        client.Start().map_err(|e| format!("启动回环流失败: {e}"))?;
        crate::log(&format!(
            "回环采集已启动：{sample_rate} Hz / {channels} 声道 / {bits} 位{}",
            if is_float { " 浮点" } else { " 整数" }
        ));

        let stride = (bits / 8).max(1);
        let mut buffer = vec![0f32; 16384];
        let mut result = Ok(());
        while !stop.load(Ordering::SeqCst) {
            let mut wrote = 0usize;
            loop {
                if wrote >= buffer.len() {
                    break;
                }
                let packet = match capture.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(err) => {
                        result = Err(format!("取包大小失败（默认播放设备被换掉？）: {err}"));
                        break;
                    }
                };
                if packet == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                if let Err(err) = capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None) {
                    result = Err(format!("取包失败: {err}"));
                    break;
                }
                if data.is_null() || frames == 0 {
                    let _ = capture.ReleaseBuffer(frames);
                    continue;
                }
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                let frame_count = frames as usize;
                for frame in 0..frame_count {
                    if wrote >= buffer.len() {
                        break;
                    }
                    let mut sum = 0f32;
                    if !silent {
                        for ch in 0..channels {
                            let offset = (frame * channels + ch) * stride;
                            sum += read_sample(data, offset, bits, is_float);
                        }
                    }
                    buffer[wrote] = sum / channels as f32;
                    wrote += 1;
                }
                let _ = capture.ReleaseBuffer(frames);
            }
            if wrote > 0 {
                if let Ok(mut a) = analyzer.lock() {
                    a.append(&buffer[..wrote]);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
            if result.is_err() {
                break;
            }
        }
        let _ = client.Stop();
        if result.is_err() {
            crate::log(&format!("回环采集停止：{:?}", result.as_ref().err()));
            result
        } else {
            crate::log("回环采集已停止");
            Ok(())
        }
    }
}

unsafe fn read_sample(data: *mut u8, offset: usize, bits: usize, is_float: bool) -> f32 {
    unsafe {
        let ptr = data.add(offset);
        if is_float && bits == 32 {
            let raw = std::ptr::read_unaligned(ptr.cast::<i32>());
            f32::from_bits(raw as u32)
        } else {
            match bits {
                16 => std::ptr::read_unaligned(ptr.cast::<i16>()) as f32 / 32768.0,
                24 => {
                    let b0 = *ptr as i32;
                    let b1 = *ptr.add(1) as i32;
                    let b2 = *ptr.add(2) as i32;
                    let mut value = (b2 << 16) | (b1 << 8) | b0;
                    if value & 0x80_0000 != 0 {
                        value |= 0xFF00_0000u32 as i32;
                    }
                    value as f32 / 8_388_608.0
                }
                32 => {
                    let value = std::ptr::read_unaligned(ptr.cast::<i32>());
                    value as f32 / 2_147_483_648.0
                }
                _ => 0.0,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_size_follows_sample_rate_and_stays_in_range() {
        assert_eq!(resolve_fft_size(44_100), 2048);
        assert_eq!(resolve_fft_size(48_000), 2048);
        assert_eq!(resolve_fft_size(96_000), 4096);
        assert_eq!(resolve_fft_size(192_000), 8192);
        assert_eq!(resolve_fft_size(8_000), 1024);
    }

    #[test]
    fn sine_wave_peaks_at_matching_band() {
        let mut analyzer = SpectrumAnalyzer::new();
        analyzer.set_sample_rate(48_000);
        analyzer.configure(&AnalyzerConfig::default());
        // 1 秒 1 kHz 正弦（0.5 幅度）
        let rate = 48_000usize;
        let freq = 1_000.0f64;
        let samples: Vec<f32> = (0..rate)
            .map(|i| (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin() as f32 * 0.5)
            .collect();
        analyzer.append(&samples);
        let mut bands = [0f32; BAND_COUNT_MAX];
        assert!(analyzer.compute_bands(&mut bands).is_some());
        let mut levels = [0f32; BAND_COUNT_MAX];
        analyzer.apply_levels(&bands, 0.05, &mut levels);
        let peak = bands[..analyzer.band_count]
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .map(|(i, _)| i)
            .unwrap();
        let center = analyzer.band_center_frequency(peak);
        assert!(
            (center - 1_000.0).abs() / 1_000.0 < 0.25,
            "peak band center {center} Hz should be near 1 kHz"
        );
        assert!(levels[peak] > 0.5, "peak level should stand out: {}", levels[peak]);
    }

    #[test]
    fn silence_levels_stay_zero() {
        let mut analyzer = SpectrumAnalyzer::new();
        analyzer.set_sample_rate(48_000);
        analyzer.configure(&AnalyzerConfig::default());
        analyzer.append(&vec![0f32; 48_000]);
        let mut bands = [0f32; BAND_COUNT_MAX];
        assert!(analyzer.compute_bands(&mut bands).is_some());
        let mut levels = [0f32; BAND_COUNT_MAX];
        analyzer.apply_levels(&bands, 0.05, &mut levels);
        assert!(levels.iter().all(|v| *v < 0.01));
    }

    #[test]
    fn capture_backoff_grows_exponentially_and_caps_at_30s() {
        let t0 = Instant::now();
        let mut backoff = CaptureBackoff::default();
        assert!(backoff.can_start(t0));
        backoff.on_failure(t0);
        assert_eq!(backoff.current_delay(), Duration::from_secs(2));
        assert!(!backoff.can_start(t0 + Duration::from_millis(1_999)));
        assert!(backoff.can_start(t0 + Duration::from_secs(2)));
        let mut now = t0;
        let expected = [4u64, 8, 16, 30, 30];
        for secs in expected {
            now += backoff.current_delay();
            backoff.on_failure(now);
            assert_eq!(backoff.current_delay(), Duration::from_secs(secs));
            assert!(!backoff.can_start(now));
            assert!(backoff.can_start(now + Duration::from_secs(secs)));
        }
    }

    #[test]
    fn capture_backoff_resets_only_after_success() {
        let t0 = Instant::now();
        let mut backoff = CaptureBackoff::default();
        backoff.on_failure(t0);
        let t1 = t0 + Duration::from_secs(2);
        backoff.on_failure(t1);
        assert_eq!(backoff.current_delay(), Duration::from_secs(4));
        backoff.on_success();
        assert_eq!(backoff.current_delay(), Duration::ZERO);
        assert!(backoff.can_start(t1));
        // 成功后再失败重新从 2s 起步
        backoff.on_failure(t1);
        assert_eq!(backoff.current_delay(), Duration::from_secs(2));
    }

    #[test]
    fn engine_does_not_spawn_capture_thread_during_backoff() {
        let now = Instant::now();
        let mut engine = AudioEngine::new();
        engine.force_backoff_for_test(now);
        engine.start();
        assert!(engine.capture.is_none(), "退避窗口内不应重复起采集线程");
        assert!(!engine.is_running());
    }
}
