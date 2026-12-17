//! Zephin 媒体栏插件（`com.zephin.mediabar`）：JSON-RPC over stdio 与宿主通信；
//! 自身是常驻进程：UI 线程维护任务栏子窗口与悬停卡片，SMTC / 回环采集 / 会话音量各自后台线程。
//!
//! 形态对齐 PowerToys 精简版媒体栏；频谱分析与外观融合 AF Media Bar 的功能（见 package/README.md）。

mod audio;
mod bar_ui;
mod model;
mod palette;
mod platform;
mod render;
mod settings;
mod smtc;
mod volume;
mod wake;

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::settings::Settings;
use crate::smtc::SmtcService;

const PLUGIN_ID: &str = "com.zephin.mediabar";

static RPC_MODE: AtomicBool = AtomicBool::new(false);
static STDOUT_LOCK: Mutex<()> = Mutex::new(());

/// 输出一行到 stdout（JSON-RPC 帧与日志共用同一把锁，避免多线程写串行）。
pub fn send_line(line: &str) {
    let _guard = STDOUT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// 带超时地回收后台线程：超时后放弃等待（`JoinHandle` 被丢弃，线程结束时自行释放资源）。
/// 返回 `None` 表示超时未结束，调用方负责记录日志。
pub(crate) fn join_with_timeout<T>(
    handle: std::thread::JoinHandle<T>,
    timeout: Duration,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    handle.join().ok()
}

/// 日志：RPC 模式下以 `host.log` 通知写给宿主（进入插件日志面板）；CLI 模式下写 stderr。
pub fn log(message: &str) {
    if RPC_MODE.load(Ordering::Relaxed) {
        let escaped = serde_json::to_string(message).unwrap_or_else(|_| "\"\"".into());
        send_line(&format!(
            r#"{{"jsonrpc":"2.0","method":"host.log","params":{{"message":{escaped}}}}}"#
        ));
    } else {
        eprintln!("[mediabar] {message}");
    }
}

struct Runner {
    settings: Arc<Mutex<Settings>>,
    ui: Option<bar_ui::UiService>,
    data_dir: PathBuf,
    /// 上一次由宿主下发的 player_path：用于区分「用户改了设置页」与「宿主重发旧值」
    last_host_player_path: Option<String>,
}

impl Runner {
    fn new() -> Self {
        Self {
            settings: Arc::new(Mutex::new(Settings::default())),
            ui: None,
            data_dir: PathBuf::from("."),
            last_host_player_path: None,
        }
    }

    /// 插件内部保存的播放器路径覆盖（宿主通用按钮无法直接写宿主设置，只能插件自己记住）。
    fn override_file(&self) -> PathBuf {
        self.data_dir.join("player_path_override.txt")
    }

    /// 读取内部覆盖：`Some("")` 表示插件主动「清除关联」，`None` 表示没有覆盖。
    fn load_override(&self) -> Option<String> {
        std::fs::read_to_string(self.override_file())
            .ok()
            .map(|s| s.trim().to_string())
    }

    fn save_override(&self, path: &str) {
        let _ = std::fs::create_dir_all(&self.data_dir);
        let _ = std::fs::write(self.override_file(), path.trim());
    }

    fn clear_override(&self) {
        let _ = std::fs::remove_file(self.override_file());
    }

    fn apply_settings(&mut self, params: &Value) {
        if let Some(dir) = params.get("data_dir").and_then(Value::as_str) {
            if !dir.trim().is_empty() {
                self.data_dir = PathBuf::from(dir);
            }
        }
        if let Some(value) = params.get("settings") {
            let mut parsed = Settings::from_value(value);
            let host_path = parsed.player_path.trim().to_string();
            if let Some(saved) = self.load_override() {
                let host_changed = matches!(
                    &self.last_host_player_path,
                    Some(prev) if prev.trim() != host_path
                );
                if host_changed {
                    // 用户在宿主设置页主动改写了路径：以宿主值为准并移除内部覆盖
                    self.clear_override();
                } else {
                    // 宿主未改动（或首次加载）：沿用插件「扫描网易云」得到的路径
                    parsed.player_path = saved;
                }
            }
            self.last_host_player_path = Some(host_path);
            if let Ok(mut guard) = self.settings.lock() {
                *guard = parsed;
            }
            if let Some(ui) = self.ui.as_ref() {
                ui.notify_settings_changed();
            }
        }
    }

    fn ensure_ui(&mut self) -> Result<(), String> {
        if self.ui.is_some() {
            return Ok(());
        }
        let service = bar_ui::UiService::start(self.settings.clone());
        self.ui = Some(service);
        Ok(())
    }

    fn stop_ui(&mut self) {
        if let Some(mut ui) = self.ui.take() {
            ui.stop();
        }
    }

    fn set_player_path(&self, path: &str) {
        if let Ok(mut guard) = self.settings.lock() {
            guard.player_path = path.to_string();
        }
        if let Some(ui) = self.ui.as_ref() {
            ui.notify_settings_changed();
        }
    }

    fn invoke(&mut self, command: &str, _args: Value) -> Value {
        match command {
            "scan_player" => {
                let path = wake::find();
                if path.is_empty() {
                    json!({ "ok": false, "message": "本机没扫到网易云音乐，请手动填写播放器路径" })
                } else {
                    self.set_player_path(&path);
                    // 插件内部持久化覆盖路径，宿主重发旧设置时不会被回退
                    self.save_override(&path);
                    json!({
                        "ok": true,
                        "path": path,
                        "message": format!("已关联播放器：{path}")
                    })
                }
            }
            "clear_player" => {
                self.set_player_path("");
                // 写成空覆盖而不是删除文件：避免宿主随后重发旧的 player_path 把关联又带回来
                self.save_override("");
                json!({ "ok": true, "path": "", "message": "已清除播放器关联" })
            }
            "state" => {
                let settings = self
                    .settings
                    .lock()
                    .map(|s| serde_json::to_value(serde_json::json!({
                        "position": s.position,
                        "style": s.spectrum_style,
                        "band_count": s.band_count,
                        "color": s.spectrum_color,
                        "progress_style": s.progress_style,
                        "player_path": s.player_path,
                        "running": self.ui.is_some(),
                    }))
                    .unwrap_or(Value::Null))
                    .unwrap_or(Value::Null);
                json!({ "ok": true, "state": settings })
            }
            other => json!({ "ok": false, "message": format!("未知命令 {other}") }),
        }
    }
}

fn respond(id: &Value, result: Value) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "result": result });
    send_line(&msg.to_string());
}

fn respond_error(id: &Value, code: i32, message: &str) {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
    send_line(&msg.to_string());
}

fn run_server() -> i32 {
    RPC_MODE.store(true, Ordering::Relaxed);
    let mut runner = Runner::new();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let has_id = msg.get("id").is_some();
                match method {
                    "initialize" => {
                        runner.apply_settings(&params);
                        if has_id {
                            respond(
                                &id,
                                json!({
                                    "ok": true,
                                    "protocol_version": 1,
                                    "plugin_id": PLUGIN_ID,
                                    "version": env!("CARGO_PKG_VERSION")
                                }),
                            );
                        }
                    }
                    "activate" => {
                        let result = match runner.ensure_ui() {
                            Ok(()) => json!({ "ok": true }),
                            Err(err) => json!({ "ok": false, "message": err }),
                        };
                        if has_id {
                            respond(&id, result);
                        }
                    }
                    "deactivate" => {
                        runner.stop_ui();
                        if has_id {
                            respond(&id, json!({ "ok": true }));
                        }
                    }
                    "settings_changed" => {
                        runner.apply_settings(&params);
                        if has_id {
                            respond(&id, json!({ "ok": true }));
                        }
                    }
                    "invoke" => {
                        let command = params
                            .get("command")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let args = params.get("args").cloned().unwrap_or(Value::Null);
                        let result = runner.invoke(command, args);
                        if has_id {
                            respond(&id, result);
                        }
                    }
                    "shutdown" => {
                        // 先回应宿主再收尾，避免停止超时拖慢 shutdown 应答；退出前 stop_ui 幂等
                        if has_id {
                            respond(&id, json!({ "ok": true }));
                        }
                        runner.stop_ui();
                        break;
                    }
                    _ => {
                        if has_id {
                            respond_error(&id, -32601, &format!("Method not found: {method}"));
                        }
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                runner.stop_ui();
                break;
            }
        }
    }
    runner.stop_ui();
    0
}

// ───────────────────────────── CLI（自检 / 预览 / 扫描）

fn selftest_cli() -> i32 {
    let mut report = serde_json::Map::new();
    // 任务栏几何
    let taskbar = platform::find_taskbar();
    if let Some(geo) = platform::refresh_taskbar_geometry(taskbar) {
        report.insert(
            "taskbar".into(),
            json!({
                "hwnd": geo.hwnd,
                "rect": [geo.rect.left, geo.rect.top, geo.rect.width(), geo.rect.height()],
                "vertical": geo.vertical,
                "dpi_scale": geo.dpi_scale,
                "dark": platform::taskbar_is_dark(geo.rect, geo.dpi_scale),
            }),
        );
    } else {
        report.insert("taskbar".into(), Value::Null);
    }
    report.insert("system_accent".into(), json!(platform::system_accent_color()));

    // 媒体会话（最多等 1.2s 让管理器就绪）
    let mut smtc = SmtcService::start();
    let mut snap = smtc.current();
    let deadline = Instant::now() + Duration::from_millis(1200);
    while !snap.has_session && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        snap = smtc.current();
    }
    report.insert(
        "session".into(),
        json!({
            "has_session": snap.has_session,
            "title": snap.title,
            "artist": snap.artist,
            "source_app_id": snap.source_app_id,
            "is_playing": snap.is_playing,
            "can_skip_next": snap.can_skip_next,
            "can_skip_previous": snap.can_skip_previous,
            "shuffle": snap.shuffle,
            "repeat_mode": snap.repeat_mode,
            "duration_ms": snap.duration_ms,
            "position_ms": snap.position_ms,
            "artwork": snap.artwork.as_ref().map(|a| json!({
                "width": a.width,
                "height": a.height,
                "accent": a.accent,
            })),
        }),
    );
    smtc.stop();

    // 回环采集 + 频谱（采集 1.2 秒）
    let mut engine = audio::AudioEngine::new();
    engine.start();
    let cfg = audio::AnalyzerConfig::default();
    let mut max_level = 0.0f32;
    let mut got = false;
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(1200) {
        std::thread::sleep(Duration::from_millis(60));
        let mut bands = [0f32; audio::BAND_COUNT_MAX];
        let mut levels = [0f32; audio::BAND_COUNT_MAX];
        if engine.compute(&cfg, &mut bands, &mut levels) {
            got = true;
            for i in 0..cfg.band_count {
                if levels[i] > max_level {
                    max_level = levels[i];
                }
            }
        }
    }
    let sample_rate = engine.sample_rate();
    engine.stop();
    report.insert(
        "audio".into(),
        json!({
            "sample_rate": sample_rate,
            "computed": got,
            "max_level": max_level,
        }),
    );
    report.insert("scan_player".into(), json!(wake::find()));
    println!("{}", serde_json::to_string_pretty(&Value::Object(report)).unwrap_or_default());
    0
}

fn preview_render_cli(args: &[String]) -> i32 {
    // --preview-render <png> [style] [vertical:0/1]
    let Some(path) = args.first() else {
        eprintln!("用法: --preview-render <png> [style]");
        return 2;
    };
    let style = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| "Waveform".into());
    let progress = args
        .get(2)
        .cloned()
        .unwrap_or_else(|| "Water".into());
    let mut settings = Settings::default();
    settings.spectrum_style = crate::settings::normalize_style(&style);
    settings.progress_style = crate::settings::normalize_progress_style(&progress);
    let palette = palette::Palette {
        spectrum: palette::Rgba::opaque(255, 255, 255),
        spectrum_rainbow: false,
        water: palette::Rgba::opaque(255, 255, 255),
        background: palette::Rgba::new(0, 0, 0, 0),
    };
    let levels: Vec<f32> = (0..settings.band_count())
        .map(|i| {
            let t = i as f32 / (settings.band_count() - 1) as f32;
            0.18 + 0.65 * (-((t - 0.22) / 0.09).powi(2)).exp() + 0.28 * (-((t - 0.55) / 0.12).powi(2)).exp()
        })
        .collect();
    let peaks = levels.clone();
    let input = render::BarRenderInput {
        width: 72,
        height: 480,
        dpi: 1.5,
        vertical: true,
        settings: &settings,
        palette: &palette,
        cover: None,
        progress: 0.42,
        levels: &levels,
        peaks: &peaks,
        playing: true,
        cover_hover: 0.0,
        wave_phase: 0.0,
    };
    let Some(pixmap) = render::render_bar(&input) else {
        eprintln!("渲染失败");
        return 1;
    };
    if write_composited_png(path, &pixmap).is_err() {
        eprintln!("写入 PNG 失败");
        return 1;
    }
    println!("已输出 {path}");
    0
}

fn preview_card_cli(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("用法: --preview-card <png>");
        return 2;
    };
    let snapshot = crate::model::MediaSnapshot {
        has_session: true,
        title: "示例曲目 · 媒体栏预览".into(),
        artist: "Zephin MediaBar".into(),
        source_app_id: "CloudMusic.exe".into(),
        is_playing: true,
        can_skip_next: true,
        can_skip_previous: true,
        shuffle: Some(true),
        repeat_mode: "List".into(),
        duration_ms: 171_000,
        position_ms: 72_000,
        ..Default::default()
    };
    let input = render::CardRenderInput {
        width: 480,
        height: 240,
        dpi: 1.5,
        snapshot: &snapshot,
        cover: None,
        progress: 72.0 / 171.0,
        position_ms: snapshot.position_ms,
        duration_ms: snapshot.duration_ms,
        volume: Some(0.62),
        muted: false,
        volume_popover: false,
        dragging_progress: false,
        dragging_volume: false,
        glow: 0.65,
        accent: palette::Rgba::opaque(0x4C, 0xC2, 0xFF),
        hover_prev: 0.0,
        hover_play: 0.0,
        hover_next: 0.0,
        hover_volume: 0.0,
        hover_bar: 0.0,
        hover_volume_bar: 0.0,
    };
    let Some((pixmap, _layout)) = render::render_card(&input) else {
        eprintln!("渲染卡片失败");
        return 1;
    };
    if write_composited_png(path, &pixmap).is_err() {
        eprintln!("写入 PNG 失败");
        return 1;
    }
    println!("已输出 {path}");
    0
}


fn render_icon_cli(args: &[String]) -> i32 {
    let Some(path) = args.first() else {
        eprintln!("用法: --render-icon <png>");
        return 2;
    };
    // 200x200 圆角渐变底 + Lucide audio-lines（ISC），与其它插件侧边栏图标同一视觉口径
    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200" viewBox="0 0 200 200">
<defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#2F80ED"/><stop offset="1" stop-color="#56CCF2"/></linearGradient></defs>
<rect x="4" y="4" width="192" height="192" rx="48" fill="url(#bg)"/>
<g transform="translate(52,52) scale(4)" fill="none" stroke="#ffffff" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round">
<path d="M2 10v3"/><path d="M6 6v11"/><path d="M10 3v18"/><path d="M14 8v7"/><path d="M18 5v13"/><path d="M22 10v3"/>
</g></svg>"##;
    let Ok(tree) = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()) else {
        eprintln!("图标 SVG 解析失败");
        return 1;
    };
    let mut pixmap = tiny_skia::Pixmap::new(200, 200).expect("pixmap");
    resvg::render(&tree, tiny_skia::Transform::identity(), &mut pixmap.as_mut());
    // tiny-skia 是预乘 RGBA；PNG 需要直通 alpha，这里反预乘
    let mut rgba = pixmap.data().to_vec();
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = (px[0] as u32 * 255 / a).min(255) as u8;
            px[1] = (px[1] as u32 * 255 / a).min(255) as u8;
            px[2] = (px[2] as u32 * 255 / a).min(255) as u8;
        }
    }
    let Some(img) = image::RgbaImage::from_raw(200, 200, rgba) else {
        eprintln!("图片缓冲区失败");
        return 1;
    };
    if let Err(err) = img.save(path) {
        eprintln!("保存失败: {err}");
        return 1;
    }
    println!("已输出 {path}");
    0
}

fn write_composited_png(path: &str, pixmap: &tiny_skia::Pixmap) -> Result<(), String> {
    let w = pixmap.width();
    let h = pixmap.height();
    let mut rgba = pixmap.data().to_vec();
    // 合成到深色底，方便肉眼查看半透明条
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        let inv = 255 - a;
        let bg = 0x1F;
        px[0] = (px[0] as u32 + bg * inv / 255) as u8;
        px[1] = (px[1] as u32 + bg * inv / 255) as u8;
        px[2] = (px[2] as u32 + bg * inv / 255) as u8;
        px[3] = 255;
    }
    let img = image::RgbaImage::from_raw(w, h, rgba).ok_or_else(|| "图片缓冲区失败".to_string())?;
    img.save(path).map_err(|e| e.to_string())
}


fn main() {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--selftest") => selftest_cli(),
        Some("--scan-player") => {
            println!("{}", wake::find());
            0
        }
        Some("--audio-sessions") => {
            for line in volume::list_sessions_debug() {
                println!("{line}");
            }
            0
        }
        Some("--volume-probe") => {
            let app = args.get(1).cloned().unwrap_or_default();
            let value = volume::query_volume(&app);
            println!("{}", serde_json::json!({
                "app": app,
                "volume": value.map(|v| v.volume),
                "mute": value.map(|v| v.muted),
            }));
            0
        }
        Some("--preview-render") => preview_render_cli(&args[1..]),
        Some("--preview-card") => preview_card_cli(&args[1..]),
        Some("--render-icon") => render_icon_cli(&args[1..]),
        _ => run_server(),
    };
    std::process::exit(code);
}
