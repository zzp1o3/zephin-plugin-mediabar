//! 媒体栏 UI 线程：任务栏停靠窗口、悬停卡片窗口、消息循环、定时渲染与输入处理。
//!
//! 单 UI 线程 + 两个分层窗口（栏体是任务栏子窗口；悬停卡片是独立顶层 NOACTIVATE 窗口）。
//! 所有 Win32 调用都在这里收敛；SMTC / 回环采集 / 会话音量在各自后台线程，
//! UI 只读快照并通过通道下发控制命令。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, GetWindowLongPtrW, PostQuitMessage,
    SetWindowLongPtrW, TranslateMessage, GWLP_USERDATA, HWND_TOPMOST,
    MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WM_APP, WM_ERASEBKGND, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_TIMER, MA_NOACTIVATE,
};

use crate::audio::{AnalyzerConfig, AudioEngine, BAND_COUNT_MAX};
use crate::model::{Artwork, MediaSnapshot};
use crate::palette::{self, Palette};
use crate::platform::{
    self, LayeredPresenter, OccupiedProbe, RectI, TaskbarGeometry,
};
use crate::render::{
    self, CardButton, CardLayout, CardRenderInput, BarRenderInput,
};
use crate::settings::Settings;
use crate::smtc::{SmtcCommand, SmtcService};
use crate::volume::VolumeWorker;
use crate::wake;

const TIMER_ID: usize = 1;
const WM_APP_SETTINGS: u32 = WM_APP + 1;
const WM_APP_QUIT: u32 = WM_APP + 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
const CLASS_TICK: &str = "ZephinMediaBarTick";
const CLASS_BAR: &str = "ZephinMediaBarBar";
const CLASS_CARD: &str = "ZephinMediaBarCard";
const CARD_HIDE_DELAY: Duration = Duration::from_millis(300);
const SPECTRUM_STALL_TIMEOUT: Duration = Duration::from_secs(3);
const WHEEL_SKIP_GATE: Duration = Duration::from_millis(500);
const SMOOTH_TAU: f32 = 0.03;
/// UI 线程停止等待上限：超时后放弃等待（窗口销毁已在退出流程最前面 best-effort 完成）。
const UI_STOP_TIMEOUT: Duration = Duration::from_millis(2000);

pub struct UiService {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    wake_hwnd: Arc<AtomicIsize>,
}

impl UiService {
    pub fn start(settings: Arc<Mutex<Settings>>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake_hwnd = Arc::new(AtomicIsize::new(0));
        let settings_thread = settings.clone();
        let stop_thread = stop.clone();
        let wake_thread = wake_hwnd.clone();
        let thread = std::thread::Builder::new()
            .name("zephin-mediabar-ui".into())
            .spawn(move || ui_thread(settings_thread, stop_thread, wake_thread))
            .ok();
        Self {
            stop,
            thread,
            wake_hwnd,
        }
    }

    pub fn notify_settings_changed(&self) {
        let hwnd = self.wake_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            platform::post_message(hwnd, WM_APP_SETTINGS, 0, 0);
        }
    }

    pub fn stop(&mut self) {
        // 幂等：已停止或从未启动成功时直接返回
        let Some(thread) = self.thread.take() else {
            return;
        };
        self.stop.store(true, Ordering::SeqCst);
        let hwnd = self.wake_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 {
            platform::post_message(hwnd, WM_APP_QUIT, 0, 0);
        }
        if crate::join_with_timeout(thread, UI_STOP_TIMEOUT).is_none() {
            crate::log("媒体栏 UI 线程停止超时，已放弃等待");
        }
    }
}

impl Drop for UiService {
    fn drop(&mut self) {
        self.stop();
    }
}

fn ui_thread(settings: Arc<Mutex<Settings>>, stop: Arc<AtomicBool>, wake_out: Arc<AtomicIsize>) {
    let _ = platform::register_class(CLASS_TICK, wnd_proc);
    let _ = platform::register_class(CLASS_BAR, wnd_proc);
    let _ = platform::register_class(CLASS_CARD, wnd_proc);
    let tick = platform::create_message_window(CLASS_TICK, "ZephinMediaBarTick");
    if tick == 0 {
        crate::log("媒体栏 UI 线程：创建消息窗口失败");
        return;
    }
    wake_out.store(tick, Ordering::SeqCst);
    let mut state = Box::new(UiState::new(settings, stop, tick));
    unsafe {
        SetWindowLongPtrW(
            platform::hwnd(tick),
            GWLP_USERDATA,
            (&mut *state as *mut UiState) as isize,
        );
    }
    platform::set_timer(tick, TIMER_ID, 16);
    state.tick();
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    state.shutdown();
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let user = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if user != 0 {
        let state = unsafe { &mut *(user as *mut UiState) };
        if let Some(result) =
            state.handle_message(platform::hwnd_value(hwnd), msg, wparam.0, lparam.0)
        {
            return LRESULT(result);
        }
    }
    platform::default_wndproc(hwnd, msg, wparam, lparam)
}

struct UiState {
    settings: Arc<Mutex<Settings>>,
    last_settings: Settings,
    stop: Arc<AtomicBool>,
    tick_hwnd: isize,
    smtc: SmtcService,
    volume: VolumeWorker,
    engine: AudioEngine,
    probe: OccupiedProbe,

    bar_hwnd: isize,
    card_hwnd: isize,
    bar_presenter: Option<LayeredPresenter>,
    card_presenter: Option<LayeredPresenter>,

    taskbar: Option<TaskbarGeometry>,
    bar_local: RectI,
    bar_client_dst: (i32, i32),
    has_placement: bool,
    last_applied: Option<(RectI, i64, (i32, i32))>,
    taskbar_dark: bool,
    system_accent: [u8; 3],
    fullscreen_hidden: bool,
    last_geometry_tick: Instant,
    geometry_interval: Duration,

    bar_dirty: bool,
    bar_visible_target: bool,
    bar_shown: bool,
    bar_fade: f32,
    timer_interval_ms: u32,
    levels_target: [f32; BAND_COUNT_MAX],
    levels_display: [f32; BAND_COUNT_MAX],
    peaks: [f32; BAND_COUNT_MAX],
    peak_hold: [f32; BAND_COUNT_MAX],
    last_spectrum_at: Instant,
    last_spectrum_success: Instant,
    last_frame: Instant,
    wave_phase: f32,
    last_progress: f32,
    hovered: bool,
    cover_hovered: bool,
    cover_hover_anim: f32,
    wheel_gate: Instant,

    bar_cover: Option<(Arc<Artwork>, u32, u32, tiny_skia::Pixmap)>,
    card_cover: Option<(Arc<Artwork>, u32, u32, tiny_skia::Pixmap)>,

    card_visible: bool,
    card_hovered: bool,
    card_hide_deadline: Option<Instant>,
    card_layout: Option<CardLayout>,
    card_rect: RectI,
    card_dirty: bool,
    card_pointer: Option<(f32, f32)>,
    card_drag_progress: Option<f32>,
    card_drag_volume: Option<f32>,
    card_volume: Option<f32>,
    card_volume_muted: bool,
    card_volume_popover: bool,
    card_volume_app: String,
    card_last_key: String,
    card_last_progress: f32,
    /// 悬停卡片交互动效：[上一首, 播放, 下一首, 音量按钮, 进度条, 音量条]
    card_hover: [f32; 6],
    pressed_button: Option<CardButton>,
    present_error_logged: bool,
}

impl UiState {
    fn new(settings: Arc<Mutex<Settings>>, stop: Arc<AtomicBool>, tick_hwnd: isize) -> Self {
        let last_settings = settings.lock().map(|s| s.clone()).unwrap_or_default();
        let smtc = SmtcService::start();
        let now = Instant::now();
        Self {
            settings,
            last_settings,
            stop,
            tick_hwnd,
            smtc,
            volume: VolumeWorker::start(),
            engine: AudioEngine::new(),
            probe: OccupiedProbe::new(),
            bar_hwnd: 0,
            card_hwnd: 0,
            bar_presenter: LayeredPresenter::new().ok(),
            card_presenter: LayeredPresenter::new().ok(),
            taskbar: None,
            bar_local: RectI::default(),
            bar_client_dst: (0, 0),
            has_placement: false,
            last_applied: None,
            taskbar_dark: true,
            system_accent: platform::system_accent_color(),
            fullscreen_hidden: false,
            last_geometry_tick: now - Duration::from_secs(5),
            geometry_interval: Duration::from_millis(300),
            bar_dirty: true,
            bar_visible_target: false,
            bar_shown: false,
            bar_fade: 0.0,
            timer_interval_ms: 16,
            levels_target: [0.0; BAND_COUNT_MAX],
            levels_display: [0.0; BAND_COUNT_MAX],
            peaks: [0.0; BAND_COUNT_MAX],
            peak_hold: [0.0; BAND_COUNT_MAX],
            last_spectrum_at: now - Duration::from_secs(1),
            last_spectrum_success: now,
            last_frame: now,
            wave_phase: 0.0,
            last_progress: 0.0,
            hovered: false,
            cover_hovered: false,
            cover_hover_anim: 0.0,
            wheel_gate: now - WHEEL_SKIP_GATE,
            bar_cover: None,
            card_cover: None,
            card_visible: false,
            card_hovered: false,
            card_hide_deadline: None,
            card_layout: None,
            card_rect: RectI::default(),
            card_dirty: true,
            card_pointer: None,
            card_drag_progress: None,
            card_drag_volume: None,
            card_volume: None,
            card_volume_muted: false,
            card_volume_popover: false,
            card_volume_app: String::new(),
            card_last_key: String::new(),
            card_last_progress: -1.0,
            card_hover: [0.0; 6],
            pressed_button: None,
            present_error_logged: false,
        }
    }

    fn state_ptr(&mut self) -> isize {
        self as *mut UiState as isize
    }

    fn handle_message(&mut self, hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> Option<isize> {
        match msg {
            WM_MOUSEACTIVATE => return Some(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => return Some(1),
            WM_TIMER => {
                if wparam == TIMER_ID {
                    self.tick();
                }
                return Some(0);
            }
            WM_APP_SETTINGS => {
                self.refresh_settings();
                return Some(0);
            }
            WM_APP_QUIT => {
                unsafe { PostQuitMessage(0) };
                return Some(0);
            }
            _ => {}
        }
        if hwnd != 0 && hwnd == self.bar_hwnd {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            match msg {
                WM_MOUSEMOVE => {
                    self.on_bar_mouse_move(x, y);
                    return Some(0);
                }
                WM_MOUSELEAVE => {
                    self.on_bar_mouse_leave();
                    return Some(0);
                }
                WM_LBUTTONUP => {
                    self.on_bar_click(x, y);
                    return Some(0);
                }
                WM_MOUSEWHEEL => {
                    let delta = ((wparam >> 16) & 0xFFFF) as i16;
                    self.on_bar_wheel(delta);
                    return Some(0);
                }
                _ => {}
            }
        }
        if hwnd != 0 && hwnd == self.card_hwnd {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            match msg {
                WM_MOUSEMOVE => {
                    self.on_card_mouse_move(x as f32, y as f32);
                    return Some(0);
                }
                WM_LBUTTONDOWN => {
                    self.on_card_mouse_down(x as f32, y as f32);
                    return Some(0);
                }
                WM_LBUTTONUP => {
                    self.on_card_mouse_up(x as f32, y as f32);
                    return Some(0);
                }
                WM_MOUSELEAVE => {
                    self.on_card_mouse_leave();
                    return Some(0);
                }
                _ => {}
            }
        }
        None
    }

    fn refresh_settings(&mut self) {
        let fresh = self.settings.lock().map(|s| s.clone()).unwrap_or_default();
        if fresh == self.last_settings {
            return;
        }
        self.last_settings = fresh;
        self.bar_dirty = true;
        self.card_dirty = true;
        // 位置 / 长度变化：作废已落地几何，立即重算
        self.last_applied = None;
        self.last_geometry_tick = Instant::now() - Duration::from_secs(5);
        self.card_cover = None;
        self.bar_cover = None;
        if !self.last_settings.hover_card {
            self.hide_card();
        }
        self.apply_timer_interval();
    }

    fn apply_timer_interval(&mut self) {
        let want = if (self.bar_shown || self.card_visible || self.bar_fade > 0.001) && self.bar_visible_target {
            16
        } else if self.bar_fade > 0.001 {
            16
        } else {
            80
        };
        if want != self.timer_interval_ms {
            self.timer_interval_ms = want;
            platform::set_timer(self.tick_hwnd, TIMER_ID, want);
        }
    }

    fn tick(&mut self) {
        if self.stop.load(Ordering::SeqCst) {
            unsafe { PostQuitMessage(0) };
            return;
        }
        let now = Instant::now();
        let dt = (now.saturating_duration_since(self.last_frame).as_secs_f32()).clamp(0.001, 0.25);
        self.last_frame = now;

        // 设置变更（即使没收到 WM_APP_SETTINGS 也读一次，保证热重载）
        let fresh = self.settings.lock().map(|s| s.clone()).unwrap_or_default();
        if fresh != self.last_settings {
            self.refresh_settings();
        }

        // 几何 / 任务栏自愈
        if now.saturating_duration_since(self.last_geometry_tick) >= self.geometry_interval {
            self.last_geometry_tick = now;
            self.tick_geometry(now);
        }

        let snapshot = self.smtc.current();
        let has_session = snapshot.has_session;
        let playing = snapshot.is_playing;

        // 可见性：启用（进程级）且（有会话或允许空闲显示）且非全屏且已找到落脚点
        let visible_target = self.has_placement
            && !self.fullscreen_hidden
            && (has_session || !self.last_settings.hide_when_idle)
            && self.bar_hwnd != 0;

        if visible_target != self.bar_visible_target {
            self.bar_visible_target = visible_target;
            if !visible_target {
                self.hide_card();
            }
        }

        // 频谱采集与计算（启动失败退避由 AudioEngine 内部维护，这里不反复重置看门狗基准）
        if visible_target && playing {
            let was_running = self.engine.is_running();
            self.engine.start();
            let running = self.engine.is_running();
            if !was_running && running {
                // 采集线程真正起来：给它攒样本的时间，重置看门狗基准，避免马上误判"无数据"重启
                self.last_spectrum_success = now;
                self.last_spectrum_at = now;
            }
            if !running {
                // 采集线程未运行（启动失败退避中 / 线程刚退出）：不进入看门狗，避免重启风暴
                self.levels_target = [0.0; BAND_COUNT_MAX];
            } else {
                let refresh = self.last_settings.refresh_hz().max(1) as f32;
                let interval = Duration::from_secs_f32(1.0 / refresh);
                if now.saturating_duration_since(self.last_spectrum_at) >= interval {
                    self.last_spectrum_at = now;
                    let cfg = AnalyzerConfig {
                        min_hz: self.last_settings.spectrum_min_hz,
                        max_hz: self.last_settings.spectrum_max_hz,
                        sensitivity_db: self.last_settings.spectrum_sensitivity_db,
                        band_count: self.last_settings.band_count(),
                    };
                    let mut bands = [0f32; BAND_COUNT_MAX];
                    let mut levels = [0f32; BAND_COUNT_MAX];
                    if self.engine.compute(&cfg, &mut bands, &mut levels) {
                        self.levels_target = levels;
                        self.last_spectrum_success = now;
                    } else if now.saturating_duration_since(self.last_spectrum_success) > SPECTRUM_STALL_TIMEOUT {
                        crate::log("采集连续无数据（默认播放设备被换掉了？），重启回环采集");
                        self.last_spectrum_success = now;
                        self.last_spectrum_at = now;
                        self.engine.restart();
                        self.levels_target = [0.0; BAND_COUNT_MAX];
                    }
                }
            }
        } else {
            if self.engine.is_running() {
                self.engine.stop();
            }
            self.levels_target = [0.0; BAND_COUNT_MAX];
        }

        // 平滑 + 峰值回落
        let alpha = 1.0 - (-dt / SMOOTH_TAU).exp();
        let mut levels_changed = false;
        for i in 0..BAND_COUNT_MAX {
            let target = if playing { self.levels_target[i] } else { 0.0 };
            let next = self.levels_display[i] + (target - self.levels_display[i]) * alpha;
            if (next - self.levels_display[i]).abs() > 0.0005 {
                levels_changed = true;
            }
            self.levels_display[i] = next;
            if next > self.peaks[i] {
                self.peaks[i] = next;
                self.peak_hold[i] = 0.45;
            } else if self.peak_hold[i] > 0.0 {
                self.peak_hold[i] = (self.peak_hold[i] - dt).max(0.0);
            } else {
                let fallen = (self.peaks[i] - 0.8 * dt).max(next);
                if (fallen - self.peaks[i]).abs() > 0.0005 {
                    levels_changed = true;
                }
                self.peaks[i] = fallen;
            }
        }
        if levels_changed {
            self.bar_dirty = true;
        }

        // 进度 / 水波相位
        let progress = if has_session {
            snapshot.progress_at(now)
        } else {
            0.0
        };
        if (progress - self.last_progress).abs() > 0.0005 {
            self.last_progress = progress;
            self.bar_dirty = true;
        }
        if self.last_settings.progress_style == "Wave" && playing && visible_target {
            self.wave_phase = (self.wave_phase + dt) % 1000.0;
            self.bar_dirty = true;
        }

        // 封面悬停动画
        let hover_target = if self.cover_hovered { 1.0 } else { 0.0 };
        if (hover_target - self.cover_hover_anim).abs() > 0.001 {
            let step = dt / 0.12;
            if hover_target > self.cover_hover_anim {
                self.cover_hover_anim = (self.cover_hover_anim + step).min(1.0);
            } else {
                self.cover_hover_anim = (self.cover_hover_anim - step).max(0.0);
            }
            self.bar_dirty = true;
        }

        // 栏体淡入淡出
        let fade_target = if visible_target { 1.0 } else { 0.0 };
        if (fade_target - self.bar_fade).abs() > 0.001 {
            let step = dt / 0.16;
            if fade_target > self.bar_fade {
                self.bar_fade = (self.bar_fade + step).min(1.0);
            } else {
                self.bar_fade = (self.bar_fade - step).max(0.0);
            }
            self.bar_dirty = true;
        }
        if visible_target && !self.bar_shown && platform::is_window_alive(self.bar_hwnd) {
            platform::show_window(self.bar_hwnd, true);
            platform::raise_child_top(self.bar_hwnd);
            self.bar_shown = true;
        }
        if !visible_target && self.bar_shown && self.bar_fade <= 0.001 {
            platform::show_window(self.bar_hwnd, false);
            self.bar_shown = false;
        }

        // 悬停卡片显示 / 隐藏
        if self.hovered
            && self.last_settings.hover_card
            && visible_target
            && has_session
            && !self.fullscreen_hidden
        {
            if !self.card_visible {
                self.show_card(&snapshot);
            } else {
                self.card_hide_deadline = None;
            }
        } else if self.card_visible && (!self.last_settings.hover_card || !visible_target || !has_session) {
            self.hide_card();
        }
        if self.card_visible
            && !self.hovered
            && !self.card_hovered
            && self.card_drag_progress.is_none()
            && self.card_drag_volume.is_none()
        {
            match self.card_hide_deadline {
                Some(deadline) if now >= deadline => self.hide_card(),
                None => self.card_hide_deadline = Some(now + CARD_HIDE_DELAY),
                _ => {}
            }
        }

        // 音量回读（音量 + 静音状态）
        if self.card_visible && self.card_drag_volume.is_none() {
            if let Some(info) = self.volume.current(&self.card_volume_app) {
                let vol_changed = self
                    .card_volume
                    .map(|v| (v - info.volume).abs() > 0.005)
                    .unwrap_or(true);
                let mute_changed = self.card_volume_muted != info.muted;
                if vol_changed || mute_changed {
                    self.card_volume = Some(info.volume);
                    self.card_volume_muted = info.muted;
                    self.card_dirty = true;
                }
            }
        }

        // 卡片脏标记：曲目/播放状态/进度变化
        if self.card_visible {
            let key = snapshot_key(&snapshot);
            if key != self.card_last_key {
                self.card_dirty = true;
            }
            let card_progress = self
                .card_drag_progress
                .unwrap_or(progress);
            if (card_progress - self.card_last_progress).abs() > 0.0015 {
                self.card_dirty = true;
            }
            // 按钮/进度条悬浮动效（指数平滑，约 70ms 时间常数）
            let mut targets = [0.0f32; 6];
            if let (Some(layout), Some((px, py))) = (self.card_layout, self.card_pointer) {
                targets[0] = if layout.previous.contains(px, py) && snapshot.can_skip_previous {
                    1.0
                } else {
                    0.0
                };
                targets[1] = if layout.play.contains(px, py) && snapshot.has_session {
                    1.0
                } else {
                    0.0
                };
                targets[2] = if layout.next.contains(px, py) && snapshot.can_skip_next {
                    1.0
                } else {
                    0.0
                };
                targets[3] = if layout.volume_button.contains(px, py)
                    && !self.card_volume_app.is_empty()
                {
                    1.0
                } else {
                    0.0
                };
                let progress_hover = !self.card_volume_popover
                    && layout.progress_track.contains(px, py)
                    && snapshot.duration_ms > 0;
                targets[4] = if progress_hover || self.card_drag_progress.is_some() {
                    1.0
                } else {
                    0.0
                };
                let volume_bar_hover = self.card_volume_popover
                    && layout.volume_panel.contains(px, py)
                    && !self.card_volume_app.is_empty();
                targets[5] = if volume_bar_hover || self.card_drag_volume.is_some() {
                    1.0
                } else {
                    0.0
                };
            }
            let hover_alpha = 1.0 - (-dt / 0.07).exp();
            let mut hover_changed = false;
            for i in 0..6 {
                let next = self.card_hover[i] + (targets[i] - self.card_hover[i]) * hover_alpha;
                if (next - self.card_hover[i]).abs() > 0.001 {
                    hover_changed = true;
                }
                self.card_hover[i] = next;
            }
            if hover_changed {
                self.card_dirty = true;
            }
            if self.card_dirty {
                self.render_card_now(&snapshot, now, progress);
            }
        }

        // 栏体渲染
        if self.bar_dirty && (self.bar_shown || self.bar_fade > 0.001) && platform::is_window_alive(self.bar_hwnd) {
            self.render_bar_now(&snapshot, now, progress);
        }

        self.apply_timer_interval();
    }

    // ───────────────────────────── 几何 / 停靠

    fn tick_geometry(&mut self, now: Instant) {
        let taskbar = platform::find_taskbar();
        let Some(geometry) = platform::refresh_taskbar_geometry(taskbar) else {
            crate::log(&format!("找不到任务栏窗口（hwnd={taskbar}）"));
            self.has_placement = false;
            self.drop_bar_window();
            self.taskbar = None;
            return;
        };
        let taskbar_changed = self.taskbar.map(|t| t.hwnd) != Some(geometry.hwnd);
        if taskbar_changed {
            self.drop_bar_window();
            self.last_applied = None;
            self.bar_shown = false;
            self.bar_fade = 0.0;
        }
        self.taskbar = Some(geometry);
        self.fullscreen_hidden = platform::is_foreground_fullscreen(geometry.hwnd);

        // 栏体窗口自愈：不存在 / 被 explorer 重启连坐销毁 / 被解挂 → 重建
        if self.bar_hwnd == 0
            || !platform::is_window_alive(self.bar_hwnd)
            || platform::window_parent(self.bar_hwnd) != geometry.hwnd
        {
            if self.bar_hwnd != 0 {
                platform::destroy_window(self.bar_hwnd);
            }
            self.bar_hwnd = platform::create_child_window(
                CLASS_BAR,
                geometry.hwnd,
                (windows::Win32::UI::WindowsAndMessaging::WS_EX_LAYERED
                    | windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE
                    | windows::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW)
                    .0,
                windows::Win32::UI::WindowsAndMessaging::WS_CHILD.0,
                0,
                0,
                1,
                1,
            );
            if self.bar_hwnd == 0 {
                crate::log("媒体栏子窗口创建失败");
                self.has_placement = false;
                return;
            }
            unsafe {
                SetWindowLongPtrW(
                    platform::hwnd(self.bar_hwnd),
                    GWLP_USERDATA,
                    self.state_ptr(),
                );
            }
            self.bar_shown = false;
            self.last_applied = None;
        }

        let dpi = geometry.dpi_scale;
        let vertical = geometry.vertical;
        let primary_length = if vertical {
            geometry.rect.height()
        } else {
            geometry.rect.width()
        };
        let thickness_dip = if vertical {
            geometry.rect.width() as f64
        } else {
            geometry.rect.height() as f64
        } / dpi;

        let (occupied, probed) = self.probe.get(geometry.hwnd, vertical, dpi);
        self.geometry_interval = if probed {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(300)
        };
        let occupied = if probed {
            occupied
        } else {
            platform::conservative_ranges(primary_length)
        };
        let edge_padding = (8.0 * dpi).round() as i32;
        let gap = (8.0 * dpi).round().max(8.0) as i32;
        let free = platform::free_ranges(primary_length, &occupied, edge_padding, gap);

        let cover_dip = (thickness_dip - 12.0).clamp(18.0, 44.0);
        let fixed_dip = if self.last_settings.waveform_height > 0 {
            self.last_settings.waveform_height.clamp(40, 900) as f64
        } else {
            0.0
        };
        let desired_px = if fixed_dip > 0.0 {
            ((cover_dip + 14.0 + fixed_dip) * dpi).round() as i32
        } else {
            let longest = free.iter().map(|(s, e)| e - s).max().unwrap_or(0);
            let cap = if probed {
                longest
            } else {
                (primary_length as f64 * 0.35) as i32
            };
            ((60.0 * dpi).round() as i32).max(longest.min(cap))
        };

        let Some((start, length)) =
            platform::try_select_placement(&free, &self.last_settings.position, desired_px)
        else {
            crate::log(&format!("任务栏没有可用空闲段（主轴 {primary_length}，需要 {desired_px}，占用={occupied:?}，空闲={free:?}）"));
            self.has_placement = false;
            self.bar_dirty = true;
            return;
        };
        let cross_padding = ((2.0 * dpi).round() as i32).max(2);
        let bar_local = platform::compute_bar_rect(geometry.rect, vertical, start, length, cross_padding);
        let client = platform::screen_to_client(
            geometry.hwnd,
            geometry.rect.left + bar_local.left,
            geometry.rect.top + bar_local.top,
        );
        let key = (bar_local, (dpi * 1000.0) as i64, client);
        if self.last_applied == Some(key) && self.has_placement {
            return;
        }
        self.last_applied = Some(key);
        self.bar_local = bar_local;
        self.bar_client_dst = client;
        self.has_placement = true;
        self.taskbar_dark = platform::taskbar_is_dark(geometry.rect, dpi);
        self.bar_dirty = true;
        if self.card_visible {
            self.position_card();
            self.card_dirty = true;
        }
        let _ = now;
    }

    fn drop_bar_window(&mut self) {
        if self.bar_hwnd != 0 {
            platform::destroy_window(self.bar_hwnd);
            self.bar_hwnd = 0;
        }
        self.bar_shown = false;
        self.bar_fade = 0.0;
        self.bar_visible_target = false;
        self.last_applied = None;
        self.has_placement = false;
        self.hide_card();
        if self.card_hwnd != 0 {
            platform::destroy_window(self.card_hwnd);
            self.card_hwnd = 0;
        }
        self.card_layout = None;
    }

    // ───────────────────────────── 栏体交互

    fn bar_geometry_current(&self) -> Option<(f32, f32, f32, bool)> {
        let taskbar = self.taskbar?;
        let rect = self.bar_local;
        let dpi = taskbar.dpi_scale as f32;
        let vertical = taskbar.vertical;
        Some((rect.width() as f32, rect.height() as f32, dpi, vertical))
    }

    fn on_bar_mouse_move(&mut self, x: i32, y: i32) {
        if self.bar_hwnd == 0 {
            return;
        }
        platform::track_mouse_leave(self.bar_hwnd);
        self.hovered = true;
        self.card_hide_deadline = None;
        let cover_hovered = self
            .bar_geometry_current()
            .map(|(w, h, dpi, _)| render::compute_bar_layout(w, h, dpi).cover.contains(x as f32, y as f32))
            .unwrap_or(false);
        if cover_hovered != self.cover_hovered {
            self.cover_hovered = cover_hovered;
            self.bar_dirty = true;
        }
    }

    fn on_bar_mouse_leave(&mut self) {
        self.hovered = false;
        if self.cover_hovered {
            self.cover_hovered = false;
            self.bar_dirty = true;
        }
        if self.card_visible && !self.card_hovered {
            self.card_hide_deadline = Some(Instant::now() + CARD_HIDE_DELAY);
        }
    }

    fn on_bar_click(&mut self, x: i32, y: i32) {
        let over_cover = self
            .bar_geometry_current()
            .map(|(w, h, dpi, _)| render::compute_bar_layout(w, h, dpi).cover.contains(x as f32, y as f32))
            .unwrap_or(false);
        if !over_cover {
            return;
        }
        let snapshot = self.smtc.current();
        if snapshot.has_session {
            self.smtc.send(SmtcCommand::TogglePlayPause);
        } else {
            let result = wake::wake_and_play(
                &self.last_settings.player_path,
                self.smtc.snapshot.clone(),
                &self.smtc,
            );
            crate::log(&result);
        }
    }

    fn on_bar_wheel(&mut self, delta: i16) {
        if delta == 0 || !self.last_settings.wheel_skip_track {
            return;
        }
        let now = Instant::now();
        if now.saturating_duration_since(self.wheel_gate) < WHEEL_SKIP_GATE {
            return;
        }
        self.wheel_gate = now;
        let next = delta < 0;
        crate::log(if next { "滚轮切歌：下一首" } else { "滚轮切歌：上一首" });
        self.smtc.send(if next {
            SmtcCommand::SkipNext
        } else {
            SmtcCommand::SkipPrevious
        });
    }

    // ───────────────────────────── 悬停卡片

    fn ensure_card_window(&mut self) -> bool {
        let Some(geometry) = self.taskbar else {
            return false;
        };
        let dpi = geometry.dpi_scale as f32;
        let (w, h) = render::card_size(dpi);
        if self.card_hwnd != 0 && platform::is_window_alive(self.card_hwnd) {
            return true;
        }
        let ex = (windows::Win32::UI::WindowsAndMessaging::WS_EX_LAYERED
            | windows::Win32::UI::WindowsAndMessaging::WS_EX_NOACTIVATE
            | windows::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW
            | windows::Win32::UI::WindowsAndMessaging::WS_EX_TOPMOST)
            .0;
        let hwnd = platform::create_top_level_layered(CLASS_CARD, ex, 0, 0, w, h);
        if hwnd == 0 {
            return false;
        }
        self.card_hwnd = hwnd;
        unsafe {
            SetWindowLongPtrW(platform::hwnd(hwnd), GWLP_USERDATA, self.state_ptr());
            let _ = SetWindowPos(
                platform::hwnd(hwnd),
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        self.card_layout = None;
        true
    }

    fn show_card(&mut self, snapshot: &MediaSnapshot) {
        if !self.ensure_card_window() {
            return;
        }
        self.position_card();
        platform::show_window(self.card_hwnd, true);
        self.card_visible = true;
        self.card_dirty = true;
        self.card_last_key.clear();
        self.card_last_progress = -1.0;
        self.card_pointer = None;
        self.card_hovered = false;
        self.card_volume_popover = false;
        let app = snapshot.source_app_id.clone();
        if !app.eq_ignore_ascii_case(&self.card_volume_app) {
            self.card_volume_app = app.clone();
            self.card_volume = None;
            self.card_volume_muted = false;
        }
        if !app.is_empty() {
            self.volume.request_get(&app);
        }
    }

    fn hide_card(&mut self) {
        if self.card_drag_progress.is_some() || self.card_drag_volume.is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        if self.card_visible && self.card_hwnd != 0 {
            platform::show_window(self.card_hwnd, false);
        }
        self.card_visible = false;
        self.card_hovered = false;
        self.card_drag_progress = None;
        self.card_drag_volume = None;
        self.card_hide_deadline = None;
        self.card_pointer = None;
        self.card_volume_popover = false;
        self.card_hover = [0.0; 6];
        self.pressed_button = None;
        self.card_dirty = false;
    }

    fn position_card(&mut self) {
        let Some(geometry) = self.taskbar else {
            return;
        };
        let dpi = geometry.dpi_scale as f32;
        let (cw, ch) = render::card_size(dpi);
        let bar = self.bar_local;
        let bar_left = geometry.rect.left + bar.left;
        let bar_top = geometry.rect.top + bar.top;
        let bar_w = bar.width();
        let bar_h = bar.height();
        let gap = (6.0 * dpi).round() as i32;

        let monitor = unsafe { MonitorFromWindow(platform::hwnd(geometry.hwnd), MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut work = RectI {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
            work = RectI::from_rect(info.rcWork);
        }
        let (left, top) = if geometry.vertical {
            let taskbar_on_left = geometry.rect.left <= work.left;
            let left = if taskbar_on_left {
                bar_left + bar_w + gap
            } else {
                bar_left - cw - gap
            };
            let max_top = (work.bottom - ch).max(work.top);
            let top = bar_top.clamp(work.top, max_top);
            (left, top)
        } else {
            let taskbar_at_bottom = geometry.rect.top > work.top + work.height() / 2;
            let top = if taskbar_at_bottom {
                bone_top_below(bar_top - ch - gap, bar_top + bar_h + gap, work, ch)
            } else {
                bar_top + bar_h + gap
            };
            let max_left = (work.right - cw).max(work.left);
            let left = (bar_left + (bar_w - cw) / 2).clamp(work.left, max_left);
            (left, top)
        };
        let max_left = (work.right - cw).max(work.left);
        let max_top = (work.bottom - ch).max(work.top);
        let left = left.clamp(work.left, max_left);
        let top = top.clamp(work.top, max_top);
        self.card_rect = RectI::new(left, top, left + cw, top + ch);
    }

    fn on_card_mouse_move(&mut self, x: f32, y: f32) {
        if self.card_hwnd == 0 {
            return;
        }
        platform::track_mouse_leave(self.card_hwnd);
        if let Some(layout) = self.card_layout {
            if self.card_drag_progress.is_some() {
                let track = layout.progress_track;
                let ratio = ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
                self.card_drag_progress = Some(ratio);
                self.card_dirty = true;
                return;
            }
            if self.card_drag_volume.is_some() {
                let track = layout.volume_track;
                let ratio = ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
                self.card_drag_volume = Some(ratio);
                self.card_volume = Some(ratio);
                if ratio > 0.001 {
                    self.card_volume_muted = false;
                }
                self.volume.request_set(&self.card_volume_app, ratio);
                self.card_dirty = true;
                return;
            }
            if self.card_pointer.map(|(px, py)| (px - x).abs() > 0.5 || (py - y).abs() > 0.5).unwrap_or(true) {
                self.card_pointer = Some((x, y));
                self.card_dirty = true;
            }
            // 音量按钮悬浮浮出音量条（覆盖中部控制行）；按钮与浮条在同一行带内保持展开
            let btn = layout.volume_button;
            let row_top = btn.y - 4.0;
            let row_bottom = layout.volume_panel.bottom() + 4.0;
            let over_volume = btn.contains(x, y)
                || (self.card_volume_popover && y >= row_top && y <= row_bottom);
            if over_volume != self.card_volume_popover {
                self.card_volume_popover = over_volume;
                self.card_dirty = true;
            }
        }
        self.card_hovered = true;
        self.card_hide_deadline = None;
    }

    fn on_card_mouse_leave(&mut self) {
        if self.card_drag_progress.is_some() || self.card_drag_volume.is_some() {
            return;
        }
        self.card_hovered = false;
        self.card_pointer = None;
        self.card_volume_popover = false;
        self.card_dirty = true;
        if !self.hovered {
            self.card_hide_deadline = Some(Instant::now() + CARD_HIDE_DELAY);
        }
    }

    fn on_card_mouse_down(&mut self, x: f32, y: f32) {
        let Some(layout) = self.card_layout else {
            return;
        };
        let snapshot = self.smtc.current();
        // 音量浮层打开时，浮条覆盖中部控制行
        if self.card_volume_popover
            && !self.card_volume_app.is_empty()
            && layout.volume_track.contains(x, y)
        {
            let track = layout.volume_track;
            let ratio = ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
            self.card_drag_volume = Some(ratio);
            self.card_volume = Some(ratio);
            if ratio > 0.001 {
                self.card_volume_muted = false;
            }
            self.volume.request_set(&self.card_volume_app, ratio);
            unsafe {
                SetCapture(platform::hwnd(self.card_hwnd));
            }
            self.card_dirty = true;
            return;
        }
        if layout.volume_button.contains(x, y) {
            self.pressed_button = Some(CardButton::Volume);
            self.card_dirty = true;
            return;
        }
        if self.card_volume_popover {
            // 浮条展开时中部控制行的播放按钮被覆盖，不响应
            return;
        }
        if !self.card_volume_popover && layout.progress_track.contains(x, y) && snapshot.duration_ms > 0 {
            let track = layout.progress_track;
            let ratio = ((x - track.x) / track.w.max(1.0)).clamp(0.0, 1.0);
            self.card_drag_progress = Some(ratio);
            unsafe {
                SetCapture(platform::hwnd(self.card_hwnd));
            }
            self.card_dirty = true;
            return;
        }
        if let Some(button) = render::hovered_button(&layout, x, y) {
            if button != CardButton::Volume {
                self.pressed_button = Some(button);
                self.card_dirty = true;
            }
        }
    }

    fn on_card_mouse_up(&mut self, x: f32, y: f32) {
        unsafe {
            let _ = ReleaseCapture();
        }
        if let Some(ratio) = self.card_drag_progress.take() {
            let snapshot = self.smtc.current();
            if snapshot.duration_ms > 0 {
                let position_ms = (snapshot.duration_ms as f64 * ratio as f64).round() as i64;
                self.smtc.send(SmtcCommand::Seek { position_ms });
            }
            self.card_dirty = true;
            return;
        }
        if let Some(ratio) = self.card_drag_volume.take() {
            self.card_volume = Some(ratio);
            if ratio > 0.001 {
                self.card_volume_muted = false;
            }
            self.volume.request_set(&self.card_volume_app, ratio);
            if let Some(layout) = self.card_layout {
                let btn = layout.volume_button;
                self.card_volume_popover = btn.contains(x, y)
                    || (y >= btn.y - 4.0 && y <= layout.volume_panel.bottom() + 4.0);
            }
            self.card_dirty = true;
            return;
        }
        if let Some(button) = self.pressed_button.take() {
            let Some(layout) = self.card_layout else {
                return;
            };
            if render::hovered_button(&layout, x, y) == Some(button) {
                match button {
                    CardButton::Previous => self.smtc.send(SmtcCommand::SkipPrevious),
                    CardButton::PlayPause => self.smtc.send(SmtcCommand::TogglePlayPause),
                    CardButton::Next => self.smtc.send(SmtcCommand::SkipNext),
                    CardButton::Volume => {
                        if !self.card_volume_app.is_empty() {
                            // 先乐观翻转显示，后台线程拿到真实状态后再校正
                            self.card_volume_muted = !self.card_volume_muted;
                            self.volume.request_toggle_mute(&self.card_volume_app);
                            self.card_dirty = true;
                        }
                    }
                }
            }
            self.card_dirty = true;
        }
    }

    // ───────────────────────────── 渲染

    fn cover_pixmap<'a>(
        cache: &'a mut Option<(Arc<Artwork>, u32, u32, tiny_skia::Pixmap)>,
        artwork: Option<&Arc<Artwork>>,
        size: u32,
        radius: f32,
    ) -> Option<&'a tiny_skia::Pixmap> {
        let artwork = artwork?;
        let radius_bits = radius.to_bits();
        let needs = match cache {
            Some((arc, s, r, _)) => !Arc::ptr_eq(arc, artwork) || *s != size || *r != radius_bits,
            None => true,
        };
        if needs {
            *cache = render::build_cover_pixmap(artwork, size, radius)
                .map(|p| (artwork.clone(), size, radius_bits, p));
        }
        cache.as_ref().map(|(_, _, _, p)| p)
    }

    fn render_bar_now(&mut self, snapshot: &MediaSnapshot, _now: Instant, progress: f32) {
        let Some(geometry) = self.taskbar else {
            return;
        };
        let Some(mut presenter) = self.bar_presenter.take() else {
            return;
        };
        let w = self.bar_local.width().max(1);
        let h = self.bar_local.height().max(1);
        let dpi = geometry.dpi_scale as f32;
        let vertical = geometry.vertical;
        let layout = render::compute_bar_layout(w as f32, h as f32, dpi);
        let radius = render::cover_radius_for(&layout, dpi, self.last_settings.cover_radius);
        let cover_size = layout.cover.w.round().max(1.0) as u32;
        let cover = Self::cover_pixmap(
            &mut self.bar_cover,
            snapshot.artwork.as_ref(),
            cover_size,
            radius,
        );
        let palette: Palette = palette::resolve(
            &self.last_settings,
            self.taskbar_dark,
            snapshot.artwork.as_ref().and_then(|a| a.accent),
            self.system_accent,
        );
        let input = BarRenderInput {
            width: w,
            height: h,
            dpi,
            vertical,
            settings: &self.last_settings,
            palette: &palette,
            cover,
            progress,
            levels: &self.levels_display,
            peaks: &self.peaks,
            playing: snapshot.is_playing,
            cover_hover: self.cover_hover_anim,
            wave_phase: self.wave_phase,
        };
        if let Some(pixmap) = render::render_bar(&input) {
            if let Err(err) = presenter.present(
                self.bar_hwnd,
                self.bar_client_dst.0,
                self.bar_client_dst.1,
                &pixmap,
                self.bar_fade,
            ) {
                if !self.present_error_logged {
                    self.present_error_logged = true;
                    crate::log(&format!("呈现媒体栏失败：{err}（dst={:?} size={}x{}）", self.bar_client_dst, w, h));
                }
            }
        }
        self.bar_presenter = Some(presenter);
        self.bar_dirty = false;
    }

    fn render_card_now(&mut self, snapshot: &MediaSnapshot, now: Instant, progress: f32) {
        if self.card_hwnd == 0 || !platform::is_window_alive(self.card_hwnd) {
            return;
        }
        let Some(geometry) = self.taskbar else {
            return;
        };
        let dpi = geometry.dpi_scale as f32;
        let (cw, ch) = render::card_size(dpi);
        let layout = render::card_layout(cw as f32, ch as f32, dpi);
        let cover_size = layout.cover.w.round().max(1.0) as u32;
        let cover = Self::cover_pixmap(
            &mut self.card_cover,
            snapshot.artwork.as_ref(),
            cover_size,
            8.0 * dpi,
        );
        let progress_value = self.card_drag_progress.unwrap_or(progress);
        let duration_ms = snapshot.duration_ms;
        let position_ms = if self.card_drag_progress.is_some() {
            (duration_ms.max(0) as f64 * progress_value as f64).round() as i64
        } else {
            snapshot.position_at(now)
        };
        let volume = self.card_drag_volume.or(self.card_volume);
        let muted = self.card_volume_muted
            && !(self.card_drag_volume.is_some() && volume.unwrap_or(0.0) > 0.001);
        let accent_rgb = snapshot
            .artwork
            .as_ref()
            .and_then(|a| a.accent)
            .map(|c| palette::adjust_for_theme(c, true))
            .unwrap_or(self.system_accent);
        let accent = crate::palette::Rgba::opaque(accent_rgb[0], accent_rgb[1], accent_rgb[2]);
        let glow = (self.last_settings.card_glow as f32 / 100.0).clamp(0.0, 1.0);
        let input = CardRenderInput {
            width: cw,
            height: ch,
            dpi,
            snapshot,
            cover,
            progress: progress_value,
            position_ms,
            duration_ms,
            volume,
            muted,
            volume_popover: self.card_volume_popover || self.card_drag_volume.is_some(),
            dragging_progress: self.card_drag_progress.is_some(),
            dragging_volume: self.card_drag_volume.is_some(),
            glow,
            accent,
            hover_prev: self.card_hover[0],
            hover_play: self.card_hover[1],
            hover_next: self.card_hover[2],
            hover_volume: self.card_hover[3],
            hover_bar: self.card_hover[4],
            hover_volume_bar: self.card_hover[5],
        };
        let Some((pixmap, layout)) = render::render_card(&input) else {
            return;
        };
        self.card_layout = Some(layout);
        if let Some(presenter) = self.card_presenter.as_mut() {
            let _ = presenter.present(
                self.card_hwnd,
                self.card_rect.left,
                self.card_rect.top,
                &pixmap,
                1.0,
            );
        }
        self.card_last_key = snapshot_key(snapshot);
        self.card_last_progress = progress_value;
        self.card_dirty = false;
    }

    fn shutdown(&mut self) {
        // 先销毁任务栏子窗口 / 悬停卡片：后续停止后台线程即使超时，也不会残留窗口
        self.hide_card();
        if self.bar_hwnd != 0 {
            platform::destroy_window(self.bar_hwnd);
            self.bar_hwnd = 0;
        }
        if self.card_hwnd != 0 {
            platform::destroy_window(self.card_hwnd);
            self.card_hwnd = 0;
        }
        self.engine.stop();
        self.smtc.stop();
        crate::log("媒体栏 UI 已退出");
    }
}

fn bone_top_below(above: i32, below: i32, work: RectI, ch: i32) -> i32 {
    if above >= work.top {
        above
    } else if below + ch <= work.bottom {
        below
    } else {
        above.max(work.top)
    }
}

fn snapshot_key(snapshot: &MediaSnapshot) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{:?}\u{1f}{}\u{1f}{}\u{1f}{}",
        snapshot.has_session,
        snapshot.title,
        snapshot.artist,
        snapshot.source_app_id,
        snapshot.is_playing,
        snapshot.can_skip_next,
        snapshot.shuffle,
        snapshot.repeat_mode,
        snapshot.can_skip_previous,
        snapshot
            .artwork
            .as_ref()
            .map(|a| std::sync::Arc::as_ptr(a) as usize)
            .unwrap_or(0)
    )
}
