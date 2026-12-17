//! 系统媒体会话（SMTC）后台线程。
//!
//! 只跟随 `GetCurrentSession()`（系统当前会话，即音量键/媒体键作用的那个），不自建多来源选择；
//! 所有 WinRT 调用都在这一条串行线程上完成（对照 AF Media Bar 把 SMTC 收口到串行宿主的结论），
//! UI 线程只读取不可变快照并通过命令通道回发控制。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Media::MediaPlaybackAutoRepeatMode;
use windows::Storage::Streams::DataReader;

use crate::model::{Artwork, MediaSnapshot};

/// 属性轮询间隔（元数据线程内；不阻塞主 SMTC 轮询）。
const PROPS_POLL_INTERVAL: Duration = Duration::from_millis(600);
/// 缩略图读取失败后的重试间隔（同一曲目最多每 1 秒重试一次）。
const ARTWORK_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// 停止等待上限：超时后放弃等待，避免 shutdown 被 WinRT 同步调用拖住。
const SMTC_STOP_TIMEOUT: Duration = Duration::from_millis(800);
const META_STOP_TIMEOUT: Duration = Duration::from_millis(300);

#[derive(Clone, Debug)]
pub enum SmtcCommand {
    TogglePlayPause,
    SkipNext,
    SkipPrevious,
    Seek { position_ms: i64 },
}

/// 缩略图重试节奏（纯逻辑，便于单测）：
/// 曲目 key 变化立即尝试；同一曲目失败后每 1s 重试一次；已有封面不再读取。
#[derive(Default)]
struct ArtworkRetry {
    key: String,
    last_attempt: Option<Instant>,
}

impl ArtworkRetry {
    fn reset(&mut self) {
        self.key.clear();
        self.last_attempt = None;
    }

    fn should_attempt(&mut self, key: &str, now: Instant, has_artwork: bool) -> bool {
        if has_artwork {
            return false;
        }
        if self.key != key {
            self.key = key.to_string();
            self.last_attempt = None;
        }
        match self.last_attempt {
            None => true,
            Some(t) => now.saturating_duration_since(t) >= ARTWORK_RETRY_INTERVAL,
        }
    }

    fn mark_attempt(&mut self, now: Instant) {
        self.last_attempt = Some(now);
    }
}

struct SessionSlot {
    session: GlobalSystemMediaTransportControlsSession,
    app_id: String,
}

/// 元数据线程发布给主 SMTC 线程的快照（标题 / 歌手 / 封面）。
#[derive(Clone, Default)]
struct MetaSnapshot {
    app_id: String,
    track_key: String,
    title: String,
    artist: String,
    artwork: Option<Arc<Artwork>>,
}

struct MetaShared {
    slot: Mutex<Option<SessionSlot>>,
    snapshot: Mutex<MetaSnapshot>,
    wake: Condvar,
    stop: AtomicBool,
}

/// 后台元数据线程：属性与缩略图读取可能各阻塞数百毫秒，
/// 单独放到一条线程里，主 SMTC 线程只做快速状态轮询与命令执行。
struct MetadataWorker {
    shared: Arc<MetaShared>,
    thread: Option<JoinHandle<()>>,
}

impl MetadataWorker {
    fn start() -> Self {
        let shared = Arc::new(MetaShared {
            slot: Mutex::new(None),
            snapshot: Mutex::new(MetaSnapshot::default()),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("zephin-mediabar-meta".into())
            .spawn(move || metadata_thread(thread_shared))
            .ok();
        Self { shared, thread }
    }

    fn shared(&self) -> Arc<MetaShared> {
        self.shared.clone()
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
        if let Some(thread) = self.thread.take() {
            if crate::join_with_timeout(thread, META_STOP_TIMEOUT).is_none() {
                crate::log("SMTC 元数据线程停止超时，已放弃等待");
            }
        }
    }
}

impl Drop for MetadataWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct SmtcService {
    pub snapshot: Arc<Mutex<MediaSnapshot>>,
    tx: Sender<SmtcCommand>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    meta: MetadataWorker,
}

impl SmtcService {
    pub fn start() -> Self {
        let snapshot = Arc::new(Mutex::new(MediaSnapshot::default()));
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let meta = MetadataWorker::start();
        let meta_shared = meta.shared();
        let thread_snapshot = snapshot.clone();
        let thread_stop = stop.clone();
        let thread = std::thread::Builder::new()
            .name("zephin-mediabar-smtc".into())
            .spawn(move || smtc_thread(thread_snapshot, rx, thread_stop, meta_shared))
            .ok();
        Self {
            snapshot,
            tx,
            stop,
            thread,
            meta,
        }
    }

    pub fn send(&self, cmd: SmtcCommand) {
        let _ = self.tx.send(cmd);
    }

    /// 命令通道克隆（唤起播放器等待线程用）。
    pub fn sender(&self) -> Sender<SmtcCommand> {
        self.tx.clone()
    }

    pub fn current(&self) -> MediaSnapshot {
        self.snapshot
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    pub fn stop(&mut self) {
        // 幂等：重复调用时 thread 已取走，只做标志置位与元数据线程保底
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(SmtcCommand::TogglePlayPause);
        // 注意：上面的假命令只用来唤醒 recv_timeout；线程看到 stop 后直接退出，不会执行它。
        self.meta.stop();
        if let Some(thread) = self.thread.take() {
            if crate::join_with_timeout(thread, SMTC_STOP_TIMEOUT).is_none() {
                crate::log("SMTC 线程停止超时，已放弃等待");
            }
        }
    }
}

impl Drop for SmtcService {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait_async<T: Clone + windows::core::RuntimeType + 'static>(
    op: &windows_future::IAsyncOperation<T>,
    timeout: Duration,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = op.Status().map_err(|e| format!("异步状态失败: {e}"))?;
        if status != windows_future::AsyncStatus::Started {
            break;
        }
        if Instant::now() >= deadline {
            let _ = op.Cancel();
            return Err("异步操作超时".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    op.GetResults().map_err(|e| format!("异步结果失败: {e}"))
}

/// 可被 stop 取消的异步等待（后台元数据线程用，停止时不必等满超时）。
fn wait_async_until<T: Clone + windows::core::RuntimeType + 'static>(
    op: &windows_future::IAsyncOperation<T>,
    timeout: Duration,
    stop: &AtomicBool,
) -> Result<T, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = op.Cancel();
            return Err("已停止".into());
        }
        let status = op.Status().map_err(|e| format!("异步状态失败: {e}"))?;
        if status != windows_future::AsyncStatus::Started {
            break;
        }
        if Instant::now() >= deadline {
            let _ = op.Cancel();
            return Err("异步操作超时".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    op.GetResults().map_err(|e| format!("异步结果失败: {e}"))
}

fn smtc_thread(
    snapshot: Arc<Mutex<MediaSnapshot>>,
    rx: Receiver<SmtcCommand>,
    stop: Arc<AtomicBool>,
    meta: Arc<MetaShared>,
) {
    unsafe {
        use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }

    let mut manager: Option<GlobalSystemMediaTransportControlsSessionManager> = None;
    let mut last_manager_try: Option<Instant> = None;
    let mut next_poll = Instant::now();
    let mut last_meta_key = String::new();
    let mut timeline_tracker = TimelineTracker::default();

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        // 命令优先：有命令先处理，再补一次轮询
        let mut handled_command = false;
        while let Ok(cmd) = rx.try_recv() {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            execute_command(&manager, &snapshot, cmd);
            handled_command = true;
        }
        if handled_command {
            next_poll = Instant::now();
        }

        if Instant::now() >= next_poll {
            next_poll = Instant::now() + Duration::from_millis(250);
            poll_once(
                &mut manager,
                &mut last_manager_try,
                &snapshot,
                &meta,
                &mut timeline_tracker,
                &mut last_meta_key,
            );
        }

        let wait = next_poll
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(20));
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                execute_command(&manager, &snapshot, cmd);
                next_poll = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn ensure_manager(
    manager: &mut Option<GlobalSystemMediaTransportControlsSessionManager>,
    last_try: &mut Option<Instant>,
) -> bool {
    if manager.is_some() {
        return true;
    }
    let now = Instant::now();
    if let Some(t) = *last_try {
        if now.duration_since(t) < Duration::from_secs(3) {
            return false;
        }
    }
    *last_try = Some(now);
    match GlobalSystemMediaTransportControlsSessionManager::RequestAsync() {
        Ok(op) => match wait_async(&op, Duration::from_secs(2)) {
            Ok(m) => {
                *manager = Some(m);
                true
            }
            Err(err) => {
                crate::log(&format!("SMTC 会话管理器未就绪：{err}"));
                false
            }
        },
        Err(err) => {
            crate::log(&format!("请求 SMTC 会话管理器失败：{err}"));
            false
        }
    }
}

/// SMTC 时间线锚点跟踪：浏览器/部分播放器的 `GetTimelineProperties().Position` 不会在每次查询时都前进；
/// 如果每次轮询都把 PositionStamp 重置为 now，进度会永远停在旧值（表现为水波卡住/来回闪）。
/// 只有上报值真的变了（或会话/播放状态/时长变化）才重新锚定，其余时间让 PositionAt 自己外推。
#[derive(Default)]
struct TimelineTracker {
    last_reported_ms: Option<i64>,
    last_playing: Option<bool>,
}

impl TimelineTracker {
    /// 计算本轮应写入快照的 (position_ms, position_stamp, duration_ms)。
    /// 只有会话/曲目变化、播放状态变化、时长变化或上报位置真的变化时才重新锚定；
    /// 上报值停滞（浏览器常见）时保留旧锚点，让 `MediaSnapshot::position_at` 继续外推。
    fn resolve(
        &mut self,
        previous: &MediaSnapshot,
        source_app_id: &str,
        track_changed: bool,
        is_playing: bool,
        reported_position_ms: i64,
        reported_duration_ms: i64,
        now: Instant,
    ) -> (i64, Instant, i64) {
        let session_changed = !previous.has_session
            || track_changed
            || !previous.source_app_id.eq_ignore_ascii_case(source_app_id)
            || self.last_reported_ms.is_none();
        let duration_ms = if reported_duration_ms <= 0 && previous.duration_ms > 0 && !session_changed {
            previous.duration_ms
        } else {
            reported_duration_ms
        };
        let duration_changed = duration_ms != previous.duration_ms;
        let playing_changed = previous.is_playing != is_playing || self.last_playing != Some(is_playing);
        let reported_changed = Some(reported_position_ms) != self.last_reported_ms;
        let should_snap = session_changed || playing_changed || duration_changed || reported_changed;
        self.last_playing = Some(is_playing);
        if should_snap {
            self.last_reported_ms = Some(reported_position_ms);
            (reported_position_ms.max(0), now, duration_ms)
        } else {
            (previous.position_ms, previous.position_stamp, duration_ms)
        }
    }
}

fn poll_once(
    manager: &mut Option<GlobalSystemMediaTransportControlsSessionManager>,
    last_manager_try: &mut Option<Instant>,
    snapshot: &Arc<Mutex<MediaSnapshot>>,
    meta: &Arc<MetaShared>,
    tracker: &mut TimelineTracker,
    last_meta_key: &mut String,
) {
    if !ensure_manager(manager, last_manager_try) {
        return;
    }
    let mgr = manager.as_ref().expect("manager");
    let session = match mgr.GetCurrentSession() {
        Ok(s) => s,
        Err(_) => {
            // 没有当前会话：清空并保留无会话状态
            clear_meta_session(meta);
            if let Ok(mut guard) = snapshot.lock() {
                if guard.has_session {
                    *guard = MediaSnapshot::default();
                }
            }
            *last_meta_key = String::new();
            *tracker = TimelineTracker::default();
            return;
        }
    };

    let source_app_id = session
        .SourceAppUserModelId()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    // 只提交会话句柄，耗时的属性 / 缩略图读取在元数据线程里进行，不阻塞这里的快速轮询
    submit_meta_session(meta, session.clone(), source_app_id.clone());

    let (is_playing, can_next, can_prev, shuffle, repeat_mode) = read_playback(&session);
    let (reported_position_ms, reported_duration_ms) = read_timeline(&session);

    let now = Instant::now();
    let previous = snapshot.lock().map(|s| s.clone()).unwrap_or_default();
    let meta_snap = meta
        .snapshot
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();
    let app_changed = !previous.has_session
        || !previous.source_app_id.eq_ignore_ascii_case(&source_app_id);
    let mut track_changed = false;
    if meta_snap.app_id == source_app_id && meta_snap.track_key != *last_meta_key {
        *last_meta_key = meta_snap.track_key.clone();
        track_changed = true;
    }

    let (position_ms, position_stamp, duration_ms) = tracker.resolve(
        &previous,
        &source_app_id,
        track_changed,
        is_playing,
        reported_position_ms,
        reported_duration_ms,
        now,
    );

    let mut next = previous;
    // 换了来源应用时先清掉旧标题/封面，避免新会话短暂显示上一个应用的元数据
    if app_changed {
        next.title.clear();
        next.artist.clear();
        next.artwork = None;
    }
    if meta_snap.app_id == source_app_id {
        next.title = meta_snap.title;
        next.artist = meta_snap.artist;
        next.artwork = meta_snap.artwork;
    }
    next.has_session = true;
    next.source_app_id = source_app_id;
    next.is_playing = is_playing;
    next.can_skip_next = can_next;
    next.can_skip_previous = can_prev;
    next.shuffle = shuffle;
    next.repeat_mode = repeat_mode;
    next.duration_ms = duration_ms;
    next.position_ms = position_ms;
    next.position_stamp = position_stamp;
    if let Ok(mut guard) = snapshot.lock() {
        *guard = next;
    }
}

fn submit_meta_session(
    meta: &Arc<MetaShared>,
    session: GlobalSystemMediaTransportControlsSession,
    app_id: String,
) {
    let mut slot = meta.slot.lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(SessionSlot { session, app_id });
    drop(slot);
    meta.wake.notify_one();
}

fn clear_meta_session(meta: &Arc<MetaShared>) {
    let mut slot = meta.slot.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
    drop(slot);
    meta.wake.notify_one();
}

fn track_key(app_id: &str, title: &str, artist: &str) -> String {
    format!("{app_id}\u{1f}{title}\u{1f}{artist}")
}

fn publish_meta(shared: &MetaShared, snap: &MetaSnapshot) {
    if let Ok(mut guard) = shared.snapshot.lock() {
        *guard = snap.clone();
    }
}

fn publish_current(
    shared: &MetaShared,
    app_id: &str,
    last_key: &str,
    title: &str,
    artist: &str,
    artwork: &Option<Arc<Artwork>>,
) {
    publish_meta(
        shared,
        &MetaSnapshot {
            app_id: app_id.to_string(),
            track_key: if last_key.is_empty() {
                track_key(app_id, "", "")
            } else {
                last_key.to_string()
            },
            title: title.to_string(),
            artist: artist.to_string(),
            artwork: artwork.clone(),
        },
    );
}

fn next_meta_wait(
    next_props_poll: Instant,
    retry: &ArtworkRetry,
    has_artwork: bool,
    now: Instant,
) -> Duration {
    let props_wait = next_props_poll.saturating_duration_since(now);
    let art_wait = if has_artwork {
        props_wait
    } else {
        match retry.last_attempt {
            Some(t) => (t + ARTWORK_RETRY_INTERVAL).saturating_duration_since(now),
            None => Duration::ZERO,
        }
    };
    // 上限 200ms 保证 stop 标志能及时被看到；下限避免零等待忙转
    props_wait
        .min(art_wait)
        .clamp(Duration::from_millis(10), Duration::from_millis(200))
}

fn metadata_thread(shared: Arc<MetaShared>) {
    unsafe {
        use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let mut last_app = String::new();
    let mut last_key = String::new();
    let mut title = String::new();
    let mut artist = String::new();
    let mut artwork: Option<Arc<Artwork>> = None;
    let mut retry = ArtworkRetry::default();
    let mut next_props_poll = Instant::now();

    loop {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let current = {
            let slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.as_ref().map(|s| (s.session.clone(), s.app_id.clone()))
        };
        let Some((session, app_id)) = current else {
            // 没有会话：清掉状态并等待新会话提交
            if !last_app.is_empty() || !last_key.is_empty() || artwork.is_some() {
                last_app.clear();
                last_key.clear();
                title.clear();
                artist.clear();
                artwork = None;
                retry.reset();
                publish_meta(&shared, &MetaSnapshot::default());
            }
            let slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            let _ = shared.wake.wait_timeout(slot, Duration::from_millis(200));
            continue;
        };
        let now = Instant::now();
        if app_id != last_app {
            last_app = app_id.clone();
            last_key.clear();
            title.clear();
            artist.clear();
            artwork = None;
            retry.reset();
            next_props_poll = now;
            // 立刻清掉界面上先前会话的标题/封面
            publish_meta(
                &shared,
                &MetaSnapshot {
                    app_id: last_app.clone(),
                    track_key: track_key(&last_app, "", ""),
                    title: String::new(),
                    artist: String::new(),
                    artwork: None,
                },
            );
        }

        let mut dirty = false;
        if now >= next_props_poll {
            next_props_poll = now + PROPS_POLL_INTERVAL;
            if let Some((t, a)) = read_properties(&session, &shared.stop) {
                let key = track_key(&app_id, &t, &a);
                if key != last_key {
                    last_key = key;
                    title = t;
                    artist = a;
                    artwork = None;
                    retry.reset();
                    dirty = true;
                } else if t != title || a != artist {
                    title = t;
                    artist = a;
                    dirty = true;
                }
            }
        }
        if dirty {
            // 先发布已拿到的标题/歌手，缩略图下载可能还要阻塞数百毫秒
            publish_current(&shared, &app_id, &last_key, &title, &artist, &artwork);
            dirty = false;
        }
        if retry.should_attempt(&last_key, now, artwork.is_some()) {
            retry.mark_attempt(now);
            if let Some(bytes) = read_thumbnail(&session, &shared.stop) {
                if let Some(decoded) = decode_artwork(&bytes) {
                    artwork = Some(Arc::new(decoded));
                    dirty = true;
                }
            }
        }
        if dirty {
            publish_current(&shared, &app_id, &last_key, &title, &artist, &artwork);
        }

        let now = Instant::now();
        let wait = next_meta_wait(next_props_poll, &retry, artwork.is_some(), now);
        let slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        let _ = shared.wake.wait_timeout(slot, wait);
    }
}

fn read_playback(
    session: &GlobalSystemMediaTransportControlsSession,
) -> (bool, bool, bool, Option<bool>, String) {
    let Ok(info) = session.GetPlaybackInfo() else {
        return (false, false, false, None, String::new());
    };
    let is_playing = info
        .PlaybackStatus()
        .map(|s| s == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        .unwrap_or(false);
    let (mut can_next, mut can_prev) = (false, false);
    if let Ok(controls) = info.Controls() {
        can_next = controls.IsNextEnabled().unwrap_or(false);
        can_prev = controls.IsPreviousEnabled().unwrap_or(false);
    }
    let shuffle = info
        .IsShuffleActive()
        .ok()
        .and_then(|r| r.Value().ok());
    let repeat = info
        .AutoRepeatMode()
        .ok()
        .and_then(|r| r.Value().ok())
        .map(|mode| {
            if mode == MediaPlaybackAutoRepeatMode::Track {
                "Track".to_string()
            } else if mode == MediaPlaybackAutoRepeatMode::List {
                "List".to_string()
            } else {
                "None".to_string()
            }
        })
        .unwrap_or_default();
    (is_playing, can_next, can_prev, shuffle, repeat)
}

fn read_timeline(session: &GlobalSystemMediaTransportControlsSession) -> (i64, i64) {
    let Ok(timeline) = session.GetTimelineProperties() else {
        return (0, 0);
    };
    let position = timeline.Position().map(|t| t.duration / 10_000).unwrap_or(0);
    let start = timeline.StartTime().map(|t| t.duration / 10_000).unwrap_or(0);
    let end = timeline.EndTime().map(|t| t.duration / 10_000).unwrap_or(0);
    let duration = (end - start).max(0);
    (position.max(0), duration)
}

fn read_properties(
    session: &GlobalSystemMediaTransportControlsSession,
    stop: &AtomicBool,
) -> Option<(String, String)> {
    let op = session.TryGetMediaPropertiesAsync().ok()?;
    let props = wait_async_until(&op, Duration::from_millis(700), stop).ok()?;
    let title = props
        .Title()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let artist = props
        .Artist()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    Some((title, artist))
}

fn read_thumbnail(
    session: &GlobalSystemMediaTransportControlsSession,
    stop: &AtomicBool,
) -> Option<Vec<u8>> {
    let op = session.TryGetMediaPropertiesAsync().ok()?;
    let props = wait_async_until(&op, Duration::from_millis(700), stop).ok()?;
    let thumb = props.Thumbnail().ok()?;
    let stream_op = thumb.OpenReadAsync().ok()?;
    let stream = wait_async_until(&stream_op, Duration::from_millis(800), stop).ok()?;
    let size = stream.Size().ok()?;
    if size == 0 || size > 8 * 1024 * 1024 {
        return None;
    }
    let input = stream.GetInputStreamAt(0).ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    let load_op = reader.LoadAsync(size as u32).ok()?;
    wait_async_until(&load_op, Duration::from_millis(800), stop).ok()?;
    let mut bytes = vec![0u8; size as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    Some(bytes)
}

fn decode_artwork(bytes: &[u8]) -> Option<Artwork> {
    let image = image::load_from_memory(bytes).ok()?;
    let max_side = 256u32;
    let image = if image.width() > max_side || image.height() > max_side {
        image.resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let rgba = image.to_rgba8();
    let (width, height) = rgba.dimensions();
    let pixels = rgba.into_raw();
    let accent = crate::model::dominant_color(&pixels, width, height);
    Some(Artwork {
        pixels,
        width,
        height,
        accent,
    })
}

fn execute_command(
    manager: &Option<GlobalSystemMediaTransportControlsSessionManager>,
    snapshot: &Arc<Mutex<MediaSnapshot>>,
    cmd: SmtcCommand,
) {
    let _ = snapshot;
    let Some(mgr) = manager.as_ref() else {
        return;
    };
    let Ok(session) = mgr.GetCurrentSession() else {
        return;
    };
    let wait = Duration::from_millis(600);
    let result: Result<bool, String> = match cmd {
        SmtcCommand::TogglePlayPause => session
            .TryTogglePlayPauseAsync()
            .map_err(|e| e.to_string())
            .and_then(|op| wait_async(&op, wait)),
        SmtcCommand::SkipNext => session
            .TrySkipNextAsync()
            .map_err(|e| e.to_string())
            .and_then(|op| wait_async(&op, wait)),
        SmtcCommand::SkipPrevious => session
            .TrySkipPreviousAsync()
            .map_err(|e| e.to_string())
            .and_then(|op| wait_async(&op, wait)),
        SmtcCommand::Seek { position_ms } => {
            let target = position_ms.max(0).saturating_mul(10_000);
            session
                .TryChangePlaybackPositionAsync(target)
                .map_err(|e| e.to_string())
                .and_then(|op| wait_async(&op, wait))
        }
    };
    if let Ok(false) = result {
        crate::log("播放器拒绝了这次媒体控制请求");
    } else if let Err(err) = result {
        crate::log(&format!("媒体控制请求失败：{err}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn snapshot_at(app: &str, pos: i64, duration: i64, stamp: Instant) -> MediaSnapshot {
        MediaSnapshot {
            has_session: true,
            source_app_id: app.into(),
            is_playing: true,
            duration_ms: duration,
            position_ms: pos,
            position_stamp: stamp,
            ..Default::default()
        }
    }

    #[test]
    fn stale_reported_position_keeps_anchor_and_extrapolates() {
        let t0 = Instant::now();
        let prev = snapshot_at("chrome.exe", 10_000, 60_000, t0);
        let mut tracker = TimelineTracker {
            last_reported_ms: Some(10_000),
            last_playing: Some(true),
        };
        let now = t0 + Duration::from_millis(250);
        let (pos, stamp, dur) = tracker.resolve(
            &prev,
            "chrome.exe",
            false,
            true,
            10_000, // 浏览器上报位置停滞在旧值
            60_000,
            now,
        );
        assert_eq!(pos, 10_000);
        assert_eq!(stamp, t0, "stamp must not reset when reported position is unchanged");
        assert_eq!(dur, 60_000);
        // 外推仍在前进
        let mut live = prev.clone();
        live.position_ms = pos;
        live.position_stamp = stamp;
        assert_eq!(live.position_at(now), 10_250);
    }

    #[test]
    fn reported_change_or_playback_change_snaps_anchor() {
        let t0 = Instant::now();
        let prev = snapshot_at("chrome.exe", 10_000, 60_000, t0);
        let mut tracker = TimelineTracker {
            last_reported_ms: Some(10_000),
            last_playing: Some(true),
        };
        let now = t0 + Duration::from_millis(500);
        let (pos, stamp, _) = tracker.resolve(&prev, "chrome.exe", false, true, 12_000, 60_000, now);
        assert_eq!(pos, 12_000);
        assert_eq!(stamp, now);

        // 暂停再播放：即使上报值相同也要重新锚定
        let paused = MediaSnapshot { is_playing: false, ..prev.clone() };
        let now2 = now + Duration::from_millis(200);
        let (_, stamp2, _) = tracker.resolve(&paused, "chrome.exe", false, false, 12_000, 60_000, now2);
        assert_eq!(stamp2, now2);
    }

    #[test]
    fn transient_zero_duration_does_not_erase_known_duration() {
        let t0 = Instant::now();
        let prev = snapshot_at("chrome.exe", 10_000, 60_000, t0);
        let mut tracker = TimelineTracker {
            last_reported_ms: Some(10_000),
            last_playing: Some(true),
        };
        let now = t0 + Duration::from_millis(250);
        let (_, _, dur) = tracker.resolve(&prev, "chrome.exe", false, true, 10_000, 0, now);
        assert_eq!(dur, 60_000);
    }

    #[test]
    fn artwork_retry_waits_one_second_then_retries_and_resets_on_track_change() {
        let t0 = Instant::now();
        let mut retry = ArtworkRetry::default();
        // 首次立即尝试
        assert!(retry.should_attempt("k1", t0, false));
        retry.mark_attempt(t0);
        // 同一曲目失败后 1s 内不重复尝试
        assert!(!retry.should_attempt(
            "k1",
            t0 + Duration::from_millis(999),
            false
        ));
        assert!(retry.should_attempt("k1", t0 + Duration::from_secs(1), false));
        retry.mark_attempt(t0 + Duration::from_secs(1));
        // 切歌后不受上一首 1s 间隔限制，立即尝试
        assert!(retry.should_attempt(
            "k2",
            t0 + Duration::from_secs(1) + Duration::from_millis(50),
            false
        ));
        retry.mark_attempt(t0 + Duration::from_secs(1) + Duration::from_millis(50));
        // 已拿到封面就不再读取
        assert!(!retry.should_attempt("k2", t0 + Duration::from_secs(5), true));
        // reset 后立即可重试
        retry.reset();
        assert!(retry.should_attempt("k2", t0 + Duration::from_secs(5), false));
    }

    #[test]
    fn next_meta_wait_stops_promptly_and_retries_artwork() {
        let t0 = Instant::now();
        let mut retry = ArtworkRetry::default();
        retry.mark_attempt(t0);
        // 属性轮询在 600ms 后，但无封面时 1s 内的最近唤醒不会超过 200ms 上限
        let wait = next_meta_wait(
            t0 + Duration::from_millis(600),
            &retry,
            false,
            t0 + Duration::from_millis(100),
        );
        assert!(wait <= Duration::from_millis(200));
        // 封面就绪后按属性轮询节奏等（仍受 200ms 上限约束）
        let wait = next_meta_wait(
            t0 + Duration::from_millis(600),
            &retry,
            true,
            t0 + Duration::from_millis(100),
        );
        assert_eq!(wait, Duration::from_millis(200));
    }
}
