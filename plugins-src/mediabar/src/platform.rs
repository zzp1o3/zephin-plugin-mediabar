//! Windows 平台层：任务栏查找 / 停靠几何 / 占用段探测（UIA + Shell 兜底）/ 前台全屏判定 /
//! 分层窗口呈现（UpdateLayeredWindow）/ GDI 文字蒙版。
//!
//! 行为口径整体对照 PowerToys 媒体栏（`TaskbarDock` / `TaskbarPlacement` / `TaskbarOccupiedProbe` /
//! `MediaBarPalette`），只做机制移植，不引入任何上游二进制或 GPL 代码。

use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, DrawTextW, FF_DONTCARE, GetDC, GetPixel, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST,
    MonitorFromWindow, OUT_DEFAULT_PRECIS, ReleaseDC, ScreenToClient, SelectObject, SetBkColor,
    SetBkMode, SetTextColor, TRANSPARENT, CreateFontW, DT_CALCRECT, DT_END_ELLIPSIS, DT_NOPREFIX,
    DT_SINGLELINE,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, UIA_ButtonControlTypeId, UIA_ListItemControlTypeId,
    UIA_MenuItemControlTypeId, UIA_SplitButtonControlTypeId, TreeScope_Descendants,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowExW, FindWindowW, GetAncestor,
    GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsWindow,
    LoadCursorW, PostMessageW, RegisterClassExW,
    SetTimer, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW,
    GWL_STYLE, IDC_ARROW, SW_HIDE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WINDOW_STYLE, WS_POPUP,
};
use windows::core::PCWSTR;

pub fn hwnd(v: isize) -> HWND {
    HWND(v as *mut c_void)
}

pub fn hwnd_value(h: HWND) -> isize {
    h.0 as isize
}

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RectI {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectI {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn from_rect(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TaskbarGeometry {
    pub hwnd: isize,
    /// 任务栏窗口矩形（屏幕物理像素）。
    pub rect: RectI,
    pub dpi_scale: f64,
    pub vertical: bool,
}

pub fn find_taskbar() -> isize {
    unsafe {
        let wide = to_wide("Shell_TrayWnd");
        FindWindowW(PCWSTR(wide.as_ptr()), PCWSTR::null())
            .map(hwnd_value)
            .unwrap_or(0)
    }
}

pub fn refresh_taskbar_geometry(taskbar: isize) -> Option<TaskbarGeometry> {
    if taskbar == 0 || !unsafe { IsWindow(Some(hwnd(taskbar))) }.as_bool() {
        return None;
    }
    let h = hwnd(taskbar);
    let mut rect = RECT::default();
    unsafe { GetWindowRect(h, &mut rect) }.ok()?;
    let dpi = unsafe { GetDpiForWindow(h) };
    let scale = if dpi == 0 { 1.0 } else { dpi as f64 / 96.0 };
    let r = RectI::from_rect(rect);
    Some(TaskbarGeometry {
        hwnd: taskbar,
        rect: r,
        dpi_scale: scale,
        vertical: r.height() > r.width(),
    })
}

pub fn is_window_alive(h: isize) -> bool {
    h != 0 && unsafe { IsWindow(Some(hwnd(h))) }.as_bool()
}

pub fn window_parent(h: isize) -> isize {
    if h == 0 {
        return 0;
    }
    unsafe { hwnd_value(GetAncestor(hwnd(h), windows::Win32::UI::WindowsAndMessaging::GA_PARENT)) }
}

pub fn screen_to_client(parent: isize, screen_x: i32, screen_y: i32) -> (i32, i32) {
    let mut pt = POINT {
        x: screen_x,
        y: screen_y,
    };
    unsafe {
        let _ = ScreenToClient(hwnd(parent), &mut pt);
    }
    (pt.x, pt.y)
}

pub fn destroy_window(h: isize) {
    if is_window_alive(h) {
        unsafe {
            let _ = DestroyWindow(hwnd(h));
        }
    }
}

pub fn show_window(h: isize, show: bool) {
    if !is_window_alive(h) {
        return;
    }
    unsafe {
        let _ = ShowWindow(hwnd(h), if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
    }
}

pub fn set_timer(h: isize, id: usize, ms: u32) {
    unsafe {
        SetTimer(Some(hwnd(h)), id, ms, None);
    }
}

pub fn post_message(h: isize, msg: u32, wparam: usize, lparam: isize) {
    if is_window_alive(h) {
        unsafe {
            let _ = PostMessageW(Some(hwnd(h)), msg, WPARAM(wparam), LPARAM(lparam));
        }
    }
}

pub fn default_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub fn register_class(name: &str, proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT) -> bool {
    unsafe {
        let instance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let class = to_wide(name);
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            hCursor: cursor,
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        let atom = RegisterClassExW(&wc);
        if atom == 0 {
            crate::log(&format!("注册窗口类 {name} 失败（err {}）", windows::Win32::Foundation::GetLastError().0));
        }
        atom != 0
    }
}

pub fn create_child_window(class: &str, parent: isize, ex_style: u32, style: u32, x: i32, y: i32, w: i32, h: i32) -> isize {
    unsafe {
        let instance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let class_w = to_wide(class);
        let title_w = to_wide("");
        CreateWindowExW(
            WINDOW_EX_STYLE(ex_style),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WINDOW_STYLE(style),
            x,
            y,
            w.max(1),
            h.max(1),
            if parent == 0 {
                None
            } else {
                Some(hwnd(parent))
            },
            None,
            Some(instance.into()),
            None,
        )
        .map(hwnd_value)
        .map_err(|e| crate::log(&format!("创建窗口 {class} 失败: {e}")))
        .unwrap_or(0)
    }
}

pub fn create_top_level_layered(class: &str, ex_style: u32, x: i32, y: i32, w: i32, h: i32) -> isize {
    create_child_window(class, 0, ex_style, WS_POPUP.0, x, y, w, h)
}

pub fn create_message_window(class: &str, title: &str) -> isize {
    unsafe {
        let instance = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let class_w = to_wide(class);
        let title_w = to_wide(title);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
        .map(hwnd_value)
        .unwrap_or(0)
    }
}

/// 把子窗口提到任务栏子窗口 z-order 最上面（任务栏的 XAML 内容也是子窗口，不提就会被盖住）。
pub fn raise_child_top(h: isize) {
    if !is_window_alive(h) {
        return;
    }
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd(h),
            Some(windows::Win32::UI::WindowsAndMessaging::HWND_TOP),
            0,
            0,
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
                | windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
        );
    }
}

/// 前台窗口是否真的全屏（全屏应用时媒体栏要让位）。
/// 排掉桌面（Progman/WorkerW）与任务栏自身；最大化窗口有标题栏/厚边框不算。
pub fn is_foreground_fullscreen(taskbar: isize) -> bool {
    if taskbar == 0 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg.0 as isize == taskbar {
            return false;
        }
        let class_name = class_name_of(fg);
        if matches!(
            class_name.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "SysListView32"
        ) {
            return false;
        }
        let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
        const WS_CAPTION: u32 = 0x00C0_0000;
        const WS_THICKFRAME: u32 = 0x0004_0000;
        if style & (WS_CAPTION | WS_THICKFRAME) != 0 {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd(taskbar), MONITOR_DEFAULTTONEAREST);
        if monitor.0.is_null() {
            return false;
        }
        let mut info = windows::Win32::Graphics::Gdi::MONITORINFO {
            cbSize: std::mem::size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32,
            ..Default::default()
        };
        if !windows::Win32::Graphics::Gdi::GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(fg, &mut rect).is_err() {
            return false;
        }
        let m = info.rcMonitor;
        rect.left <= m.left && rect.top <= m.top && rect.right >= m.right && rect.bottom >= m.bottom
    }
}

fn class_name_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(h, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// 采样任务栏像素判断深浅（不看系统主题：任务栏可能被第三方工具改过）。
pub fn taskbar_is_dark(rect: RectI, dpi_scale: f64) -> bool {
    unsafe {
        let dc = GetDC(None);
        if dc.0.is_null() {
            return crate::platform::system_prefers_dark_fallback();
        }
        let s = dpi_scale.max(1.0);
        let points = [
            (
                rect.left + rect.width() / 2,
                rect.bottom - (12.0 * s).round() as i32,
            ),
            (
                rect.left + rect.width() / 2,
                rect.bottom - (28.0 * s).round() as i32,
            ),
            (
                rect.left + (12.0 * s).round() as i32,
                rect.bottom - (12.0 * s).round() as i32,
            ),
        ];
        let mut lum_sum = 0.0f32;
        let mut count = 0usize;
        for (x, y) in points {
            if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
                continue;
            }
            let pixel = GetPixel(dc, x, y).0;
            if pixel == 0xFFFF_FFFF {
                continue;
            }
            let r = (pixel & 0xFF) as f32;
            let g = ((pixel >> 8) & 0xFF) as f32;
            let b = ((pixel >> 16) & 0xFF) as f32;
            lum_sum += 0.299 * r + 0.587 * g + 0.114 * b;
            count += 1;
        }
        let _ = ReleaseDC(None, dc);
        if count == 0 {
            return system_prefers_dark_fallback();
        }
        (lum_sum / count as f32) < 128.0
    }
}

fn system_prefers_dark_fallback() -> bool {
    zephin_core::win::system_prefers_dark()
}

/// 系统强调色（HKCU\Software\Microsoft\Windows\DWM\AccentColor，ABGR）。
pub fn system_accent_color() -> [u8; 3] {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ};
    if let Ok(key) =
        RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags("Software\\Microsoft\\Windows\\DWM", KEY_READ)
    {
        if let Ok(value) = key.get_value::<u32, _>("AccentColor") {
            return [
                (value & 0xFF) as u8,
                ((value >> 8) & 0xFF) as u8,
                ((value >> 16) & 0xFF) as u8,
            ];
        }
    }
    [0x4C, 0xC2, 0xFF]
}

// ───────────────────────────── 任务栏占用段探测（UIA + Shell 兜底）

#[derive(Clone)]
pub struct OccupiedProbe {
    inner: Arc<Mutex<ProbeState>>,
}

struct ProbeState {
    latest: Vec<(i32, i32)>,
    has_result: bool,
    running: bool,
    last_start: Option<Instant>,
    interval: Duration,
}

impl OccupiedProbe {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ProbeState {
                latest: Vec::new(),
                has_result: false,
                running: false,
                last_start: None,
                interval: Duration::from_secs(2),
            })),
        }
    }

    /// UI 线程调用：立刻返回最近结果，绝不等待 UIA（UIA 跨进程可能被 explorer 拖住）。
    pub fn get(&self, taskbar: isize, vertical: bool, dpi_scale: f64) -> (Vec<(i32, i32)>, bool) {
        let Ok(mut state) = self.inner.lock() else {
            return (Vec::new(), false);
        };
        let now = Instant::now();
        let due = state
            .last_start
            .map(|t| now.duration_since(t) >= state.interval)
            .unwrap_or(true);
        if !state.running && due && taskbar != 0 {
            state.running = true;
            state.last_start = Some(now);
            let inner = self.inner.clone();
            let spawned = std::thread::Builder::new()
                .name("zephin-mediabar-uia".into())
                .spawn(move || {
                    let mut result = probe_uia(taskbar, vertical, dpi_scale).unwrap_or_default();
                    add_shell_fallback(taskbar, vertical, &mut result);
                    let result = merge_ranges(&result);
                    if let Ok(mut state) = inner.lock() {
                        if result.is_empty() {
                            state.interval =
                                Duration::from_secs_f64((state.interval.as_secs_f64() * 2.0).min(30.0));
                        } else {
                            state.latest = result;
                            state.has_result = true;
                            state.interval = Duration::from_secs(2);
                        }
                        state.running = false;
                    }
                });
            // 线程创建失败：复位 running，否则探测会永远卡在"进行中"
            if spawned.is_err() {
                state.running = false;
            }
        }
        (state.latest.clone(), state.has_result)
    }
}

impl Default for OccupiedProbe {
    fn default() -> Self {
        Self::new()
    }
}

pub fn conservative_ranges(primary_length: i32) -> Vec<(i32, i32)> {
    if primary_length > 0 {
        vec![((primary_length as f64 * 0.80) as i32, primary_length)]
    } else {
        Vec::new()
    }
}

fn probe_uia(taskbar: isize, vertical: bool, dpi_scale: f64) -> Option<Vec<(i32, i32)>> {
    let mut taskbar_rect = RECT::default();
    unsafe { GetWindowRect(hwnd(taskbar), &mut taskbar_rect) }.ok()?;
    let taskbar_rect = RectI::from_rect(taskbar_rect);
    let primary_length = if vertical {
        taskbar_rect.height()
    } else {
        taskbar_rect.width()
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
        let root = automation.ElementFromHandle(hwnd(taskbar)).ok()?;
        let condition = automation.CreateTrueCondition().ok()?;
        let elements = root.FindAll(TreeScope_Descendants, &condition).ok()?;
        let count = elements.Length().unwrap_or(0);
        let mut ranges = Vec::new();
        let max_len = (primary_length as f32 * 0.45) as i32;
        for i in 0..count {
            let Ok(el) = elements.GetElement(i) else {
                continue;
            };
            let control = match el.CurrentControlType() {
                Ok(c) => c,
                Err(_) => continue,
            };
            if control != UIA_ButtonControlTypeId
                && control != UIA_SplitButtonControlTypeId
                && control != UIA_MenuItemControlTypeId
                && control != UIA_ListItemControlTypeId
            {
                continue;
            }
            if el.CurrentIsOffscreen().map(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let Ok(bounds) = el.CurrentBoundingRectangle() else {
                continue;
            };
            if bounds.right <= bounds.left || bounds.bottom <= bounds.top {
                continue;
            }
            let start = if vertical {
                bounds.top - taskbar_rect.top
            } else {
                bounds.left - taskbar_rect.left
            };
            let length = if vertical {
                bounds.bottom - bounds.top
            } else {
                bounds.right - bounds.left
            };
            if length < (8.0 * dpi_scale).round().max(1.0) as i32 || length > max_len.min(260) {
                continue;
            }
            ranges.push((start, start + length));
        }
        Some(ranges)
    }
}

fn add_shell_fallback(taskbar: isize, vertical: bool, ranges: &mut Vec<(i32, i32)>) {
    let mut taskbar_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd(taskbar), &mut taskbar_rect) }.is_err() {
        return;
    }
    let taskbar_rect = RectI::from_rect(taskbar_rect);
    let primary_length = if vertical {
        taskbar_rect.height()
    } else {
        taskbar_rect.width()
    };
    for class in [
        "TrayNotifyWnd",
        "MSTaskSwWClass",
        "MSTaskListWClass",
        "ReBarWindow32",
        "Start",
    ] {
        let wide = to_wide(class);
        let Ok(child) = (unsafe {
            FindWindowExW(
                Some(hwnd(taskbar)),
                None,
                PCWSTR(wide.as_ptr()),
                PCWSTR::null(),
            )
        }) else {
            continue;
        };
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(child, &mut rect) }.is_err() {
            continue;
        }
        let r = RectI::from_rect(rect);
        let start = if vertical {
            r.top - taskbar_rect.top
        } else {
            r.left - taskbar_rect.left
        };
        let length = if vertical { r.height() } else { r.width() };
        if length <= 0 {
            continue;
        }
        let s = start.clamp(0, primary_length);
        let e = (start + length).clamp(0, primary_length);
        if e > s {
            ranges.push((s, e));
        }
    }
}

pub fn merge_ranges(ranges: &[(i32, i32)]) -> Vec<(i32, i32)> {
    let mut sorted: Vec<(i32, i32)> = ranges.to_vec();
    sorted.sort_by_key(|r| r.0);
    let mut merged: Vec<(i32, i32)> = Vec::new();
    for range in sorted {
        if let Some(last) = merged.last_mut() {
            if range.0 <= last.1 {
                last.1 = last.1.max(range.1);
                continue;
            }
        }
        merged.push(range);
    }
    merged
}

/// 已占用区间 → 空闲段（补集），两边各留 edge_padding、占用段两侧各扩 gap。
pub fn free_ranges(
    primary_length: i32,
    occupied: &[(i32, i32)],
    edge_padding: i32,
    gap: i32,
) -> Vec<(i32, i32)> {
    let mut free = Vec::new();
    let start = edge_padding.clamp(0, primary_length);
    let end = (primary_length - edge_padding).clamp(start, primary_length);
    if end <= start {
        return free;
    }
    let mut expanded = Vec::new();
    for &(s, e) in occupied {
        let rs = (s - gap).clamp(start, end);
        let re = (e + gap).clamp(start, end);
        if re > rs {
            expanded.push((rs, re));
        }
    }
    let mut cursor = start;
    for (rs, re) in merge_ranges(&expanded) {
        if rs > cursor {
            free.push((cursor, rs));
        }
        cursor = cursor.max(re);
    }
    if cursor < end {
        free.push((cursor, end));
    }
    free
}

/// 按位置设置挑落脚点：Start = 第一个放得下的空闲段、End = 最后一个（只要放得下目标长度的 1/4）、
/// Center = 最长的空闲段；全都放不下时退回最长的那段。Center 吃满时收成该段 60%，让三个位置真的落在不同地方。
pub fn try_select_placement(
    free: &[(i32, i32)],
    position: &str,
    desired_length: i32,
) -> Option<(i32, i32)> {
    if free.is_empty() {
        return None;
    }
    let mode = crate::settings::normalize_position(position);
    let mut chosen: Option<(i32, i32)> = None;
    match mode.as_str() {
        "End" => {
            let minimum = (desired_length / 4).max(1);
            for &range in free.iter().rev() {
                if range.1 - range.0 >= minimum {
                    chosen = Some(range);
                    break;
                }
            }
        }
        "Center" => {
            for &range in free {
                let len = range.1 - range.0;
                if len >= desired_length && chosen.map(|c| len > c.1 - c.0).unwrap_or(true) {
                    chosen = Some(range);
                }
            }
        }
        _ => {
            for &range in free {
                if range.1 - range.0 >= desired_length {
                    chosen = Some(range);
                    break;
                }
            }
        }
    }
    let target = chosen.or_else(|| {
        free.iter()
            .copied()
            .max_by_key(|r| r.1 - r.0)
    })?;
    let target_len = target.1 - target.0;
    let fitted = desired_length.min(target_len);
    let length = if mode == "Center" && fitted >= target_len {
        ((target_len as f64 * 0.6).round() as i32).max(1)
    } else {
        fitted
    };
    let start = match mode.as_str() {
        "End" => (target.1 - length).max(target.0),
        "Center" => target.0 + ((target_len - length) / 2).max(0),
        _ => target.0,
    };
    if length <= 0 {
        None
    } else {
        Some((start, length))
    }
}

/// 算媒体栏矩形（相对任务栏的本地坐标，物理像素）：主轴按选出的起点与长度，横轴居中并留边距。
pub fn compute_bar_rect(
    taskbar_rect: RectI,
    vertical: bool,
    primary_start: i32,
    bar_length: i32,
    cross_padding: i32,
) -> RectI {
    let primary_length = if vertical {
        taskbar_rect.height()
    } else {
        taskbar_rect.width()
    };
    let cross_length = if vertical {
        taskbar_rect.width()
    } else {
        taskbar_rect.height()
    };
    let clamped_start = primary_start.clamp(0, (primary_length - 1).max(0));
    let clamped_length = bar_length.clamp(1, (primary_length - clamped_start).max(1));
    let cross_start = cross_padding.clamp(0, (cross_length - 1).max(0));
    let cross_size = (cross_length - cross_start * 2).max(1);
    if vertical {
        RectI::new(
            cross_start,
            clamped_start,
            cross_start + cross_size,
            clamped_start + clamped_length,
        )
    } else {
        RectI::new(
            clamped_start,
            cross_start,
            clamped_start + clamped_length,
            cross_start + cross_size,
        )
    }
}

// ───────────────────────────── 分层窗口呈现（UpdateLayeredWindow）

/// DIB 资源状态机（不碰 GDI，便于单测）：记录当前位图尺寸与是否有效。
/// 释放旧位图前先作废，只有新 DIB 完整就绪后才重新标记有效；
/// 这样 `CreateDIBSection` 失败后不会留下"旧尺寸 + 已释放指针"的假命中状态。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DibState {
    width: i32,
    height: i32,
    valid: bool,
}

impl DibState {
    fn needs_rebuild(&self, width: i32, height: i32) -> bool {
        !self.valid || self.width != width || self.height != height
    }

    fn invalidate(&mut self) {
        self.width = 0;
        self.height = 0;
        self.valid = false;
    }

    fn mark_ready(&mut self, width: i32, height: i32) {
        self.width = width;
        self.height = height;
        self.valid = true;
    }
}

pub struct LayeredPresenter {
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old_bitmap: HGDIOBJ,
    bits: *mut c_void,
    dib: DibState,
}

impl LayeredPresenter {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.0.is_null() {
                return Err("GetDC 失败".into());
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.0.is_null() {
                let _ = ReleaseDC(None, screen_dc);
                return Err("CreateCompatibleDC 失败".into());
            }
            Ok(Self {
                screen_dc,
                mem_dc,
                bitmap: windows::Win32::Graphics::Gdi::HBITMAP::default(),
                old_bitmap: HGDIOBJ::default(),
                bits: std::ptr::null_mut(),
                dib: DibState::default(),
            })
        }
    }

    /// 释放当前 DIB：先恢复 DC 原选入对象，再删除位图，并清空指针/尺寸/句柄状态。
    unsafe fn release_bitmap(&mut self) {
        self.dib.invalidate();
        self.bits = std::ptr::null_mut();
        unsafe {
            if !self.bitmap.0.is_null() {
                if !self.mem_dc.0.is_null() && !self.old_bitmap.0.is_null() {
                    let _ = SelectObject(self.mem_dc, self.old_bitmap);
                }
                let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                self.bitmap = windows::Win32::Graphics::Gdi::HBITMAP::default();
            }
        }
        self.old_bitmap = HGDIOBJ::default();
    }

    fn ensure_size(&mut self, width: i32, height: i32) -> Result<(), String> {
        if width <= 0 || height <= 0 {
            return Err(format!("无效位图尺寸: {width}x{height}"));
        }
        if !self.dib.needs_rebuild(width, height) && !self.bits.is_null() {
            return Ok(());
        }
        unsafe {
            // 先释放旧位图并把状态作废：下面任何一步失败，后续调用都会强制重建
            self.release_bitmap();
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: 0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(Some(self.mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
                .map_err(|e| format!("CreateDIBSection 失败: {e}"))?;
            if bits.is_null() {
                // 位图已创建但像素指针无效：立刻释放，保持未就绪状态
                let _ = DeleteObject(HGDIOBJ(bitmap.0));
                return Err("CreateDIBSection 返回空像素指针".into());
            }
            self.old_bitmap = SelectObject(self.mem_dc, HGDIOBJ(bitmap.0));
            self.bitmap = bitmap;
            self.bits = bits;
            self.dib.mark_ready(width, height);
        }
        Ok(())
    }

    /// 把 tiny-skia 的 RGBA 预乘像素转成 BGRA 预乘写入 DIB，并提交到分层窗口。
    /// - 子窗口（任务栏里的栏体）：dst 为父窗口客户区坐标；
    /// - 顶层窗口（悬停卡片）：dst 为屏幕坐标。
    pub fn present(
        &mut self,
        window: isize,
        dst_x: i32,
        dst_y: i32,
        pixmap: &tiny_skia::Pixmap,
        opacity: f32,
    ) -> Result<(), String> {
        if !is_window_alive(window) {
            return Ok(());
        }
        let width = pixmap.width() as i32;
        let height = pixmap.height() as i32;
        if width <= 0 || height <= 0 {
            return Ok(());
        }
        self.ensure_size(width, height)?;
        let src = pixmap.data();
        let expected = (width as usize) * (height as usize) * 4;
        if src.len() < expected {
            return Err(format!("像素数据长度不足: {} < {expected}", src.len()));
        }
        if self.bits.is_null() {
            return Err("DIB 像素缓冲未就绪".into());
        }
        let opacity = opacity.clamp(0.0, 1.0);
        let fade = (opacity * 255.0 + 0.5) as u32;
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.bits as *mut u8, expected);
            for (s, d) in src[..expected].chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                // tiny-skia: R G B A（预乘）→ DIB: B G R A（预乘）
                let a = (s[3] as u32 * fade / 255) as u8;
                let r = (s[0] as u32 * fade / 255) as u8;
                let g = (s[1] as u32 * fade / 255) as u8;
                let b = (s[2] as u32 * fade / 255) as u8;
                d[0] = b;
                d[1] = g;
                d[2] = r;
                d[3] = a;
            }
            let dst_pt = POINT {
                x: dst_x,
                y: dst_y,
            };
            let src_pt = POINT { x: 0, y: 0 };
            let size = SIZE {
                cx: width,
                cy: height,
            };
            let blend = BLENDFUNCTION {
                BlendOp: 0,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                hwnd(window),
                Some(self.screen_dc),
                Some(&dst_pt),
                Some(&size),
                Some(self.mem_dc),
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .map_err(|e| format!("UpdateLayeredWindow 失败: {e}"))?;
        }
        Ok(())
    }
}

impl Drop for LayeredPresenter {
    fn drop(&mut self) {
        unsafe {
            self.release_bitmap();
            if !self.mem_dc.0.is_null() {
                let _ = DeleteDC(self.mem_dc);
            }
            if !self.screen_dc.0.is_null() {
                let _ = ReleaseDC(None, self.screen_dc);
            }
        }
    }
}

// ───────────────────────────── GDI 文字蒙版（用于自绘卡片的中文/西文文字）

#[derive(Clone)]
pub struct TextMask {
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
}

thread_local! {
    static TEXT_MASK_CACHE: std::cell::RefCell<std::collections::HashMap<(String, i32, bool, i32), Option<TextMask>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// 带缓存的文字蒙版（卡片每帧重绘时避免反复走 GDI；同一文本/字号/宽度命中缓存）。
pub fn render_text_mask(text: &str, font_px: f32, bold: bool, max_width: Option<f32>) -> Option<TextMask> {
    if text.is_empty() {
        return None;
    }
    let key = (
        text.to_string(),
        (font_px * 100.0).round() as i32,
        bold,
        max_width.map(|v| (v * 100.0).round() as i32).unwrap_or(-1),
    );
    if let Some(found) = TEXT_MASK_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return found;
    }
    let result = render_text_mask_uncached(text, font_px, bold, max_width);
    TEXT_MASK_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() > 256 {
            map.clear();
        }
        map.insert(key, result.clone());
    });
    result
}

/// 用系统 Microsoft YaHei UI 渲染一段单行文字，返回灰度覆盖率（0~255）。
/// 用 ANTIALIASED_QUALITY 拿灰度抗锯齿（透明分层窗口上 ClearType 子像素会带色边）。
fn render_text_mask_uncached(text: &str, font_px: f32, bold: bool, max_width: Option<f32>) -> Option<TextMask> {
    if text.is_empty() {
        return None;
    }
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.0.is_null() {
            return None;
        }
        let face = to_wide("Microsoft YaHei UI");
        let font = CreateFontW(
            -(font_px.round().max(1.0) as i32),
            0,
            0,
            0,
            if bold { 700 } else { 400 },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(face.as_ptr()),
        );
        let old_font = SelectObject(screen_dc, HGDIOBJ(font.0));
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut measure = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        DrawTextW(
            screen_dc,
            &mut wide,
            &mut measure,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        let natural_w = (measure.right - measure.left).max(1);
        let natural_h = (measure.bottom - measure.top).max(1);
        let width = max_width
            .map(|m| natural_w.min(m.round().max(1.0) as i32))
            .unwrap_or(natural_w)
            .max(1);
        let height = natural_h.max(1);

        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(mem_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            SelectObject(screen_dc, old_font);
            let _ = DeleteObject(HGDIOBJ(font.0));
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return None;
        };
        let old_bitmap = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
        let old_mem_font = SelectObject(mem_dc, HGDIOBJ(font.0));
        std::ptr::write_bytes(bits as *mut u8, 0, (width * height * 4) as usize);
        let _ = SetBkMode(mem_dc, TRANSPARENT);
        let _ = SetBkColor(mem_dc, COLORREF(0));
        let _ = SetTextColor(mem_dc, COLORREF(0x00FF_FFFF));
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let mut format = DT_SINGLELINE | DT_NOPREFIX;
        if max_width.is_some() && natural_w > width {
            format |= DT_END_ELLIPSIS;
        }
        let mut draw_text: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(mem_dc, &mut draw_text, &mut rect, format);

        let mut coverage = vec![0u8; (width * height) as usize];
        let bytes = std::slice::from_raw_parts(bits as *const u8, (width * height * 4) as usize);
        for (i, px) in bytes.chunks_exact(4).enumerate() {
            let r = px[2];
            let g = px[1];
            let b = px[0];
            coverage[i] = r.max(g).max(b);
        }

        SelectObject(mem_dc, old_mem_font);
        SelectObject(mem_dc, old_bitmap);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(mem_dc);
        SelectObject(screen_dc, old_font);
        let _ = DeleteObject(HGDIOBJ(font.0));
        let _ = ReleaseDC(None, screen_dc);
        Some(TextMask {
            width: width as u32,
            height: height as u32,
            coverage,
        })
    }
}

// ───────────────────────────── 鼠标跟踪（WM_MOUSELEAVE）

pub fn track_mouse_leave(window: isize) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT};
    if window == 0 {
        return;
    }
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd(window),
        dwHoverTime: 0,
    };
    unsafe {
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::TrackMouseEvent(&mut tme);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_ranges_complement_with_gap_and_padding() {
        // 竖排任务栏 1440，占用段 [526,913) 与 [1155,1440)，边距 10，间距 10
        let free = free_ranges(1440, &[(526, 913), (1155, 1440)], 10, 10);
        assert_eq!(free, vec![(10, 516), (923, 1145)]);
    }

    #[test]
    fn placement_modes_land_on_distinct_positions() {
        // 模拟用户机器：空闲段 [10,434) 与 [1006,1145)，目标长度 = 424（吃满最长段）
        let free = vec![(10, 434), (1006, 1145)];
        let start = try_select_placement(&free, "Start", 424).unwrap();
        let center = try_select_placement(&free, "Center", 424).unwrap();
        let end = try_select_placement(&free, "End", 424).unwrap();
        assert_eq!(start, (10, 424));
        assert_eq!(center.0, 10 + (424 - 254) / 2);
        assert_eq!(center.1, 254);
        assert_eq!(end, (1006, 139));
        assert_ne!(start, center);
        assert_ne!(start, end);
        assert_ne!(center, end);
    }

    #[test]
    fn bar_rect_is_inside_taskbar_for_both_orientations() {
        let vertical_tb = RectI::new(2488, 0, 2560, 1600);
        let bar = compute_bar_rect(vertical_tb, true, 10, 400, 2);
        assert_eq!(bar, RectI::new(2, 10, 70, 410));
        let horizontal_tb = RectI::new(0, 1540, 2560, 1600);
        let bar = compute_bar_rect(horizontal_tb, false, 100, 300, 2);
        assert_eq!(bar, RectI::new(100, 2, 400, 58));
    }

    #[test]
    fn dib_state_invalidates_before_release_and_rebuilds_after_failure() {
        let mut state = DibState::default();
        // 初始未就绪 → 必须重建
        assert!(state.needs_rebuild(100, 50));
        state.mark_ready(100, 50);
        assert!(!state.needs_rebuild(100, 50));
        assert!(state.needs_rebuild(101, 50));
        assert!(state.needs_rebuild(100, 51));
        // 释放旧位图前先作废：即使随后创建 DIB 失败，同尺寸也不能被误判为可复用
        state.invalidate();
        assert!(state.needs_rebuild(100, 50));
        assert_eq!((state.width, state.height, state.valid), (0, 0, false));
        // 失败后再次成功重建，恢复可复用状态
        state.mark_ready(100, 50);
        assert!(!state.needs_rebuild(100, 50));
    }
}
