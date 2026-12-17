//! 按来源应用调音量：只改播放来源那个应用的音频会话（Core Audio 会话音量），不碰系统总音量。
//!
//! 口径对照 PowerToys 媒体栏 `AppVolume`：一个应用可能有多路会话（旧会话可能已过期），
//! 读取取「活动」排在前面那一路、写入覆盖该应用全部匹配会话；匹配用 AUMID 归整出的 exe 名。
//! 另支持应用会话静音开关（卡片音量按钮点击 = 静音/取消静音）。

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::Interface as _;
use windows::Win32::Media::Audio::{
    AudioSessionState, AudioSessionStateActive, AudioSessionStateInactive, IAudioSessionControl2,
    IAudioSessionManager2, ISimpleAudioVolume, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VolumeInfo {
    pub volume: f32,
    pub muted: bool,
}

struct SessionMatch {
    volume: ISimpleAudioVolume,
    state: AudioSessionState,
}

pub fn query_volume(app_id: &str) -> Option<VolumeInfo> {
    unsafe {
        let matches = find_sessions(app_id);
        let first = matches.first()?;
        let volume = first.volume.GetMasterVolume().ok()?;
        let muted = first.volume.GetMute().map(|v| v.as_bool()).unwrap_or(false);
        Some(VolumeInfo {
            volume: volume.clamp(0.0, 1.0),
            muted,
        })
    }
}

fn apply_volume(app_id: &str, value: f32) -> Option<VolumeInfo> {
    unsafe {
        let matches = find_sessions(app_id);
        if matches.is_empty() {
            return None;
        }
        let value = value.clamp(0.0, 1.0);
        let mut ok = true;
        for m in &matches {
            if let Err(err) = m.volume.SetMasterVolume(value, std::ptr::null()) {
                crate::log(&format!("调音量失败：{err}"));
                ok = false;
            }
            // 调到 0 以上时解除静音（与常见播放器滑杆语义一致）
            if value > 0.001 {
                let _ = m.volume.SetMute(false, std::ptr::null());
            }
        }
        if !ok {
            return None;
        }
        Some(VolumeInfo {
            volume: value,
            muted: value <= 0.001 && matches[0]
                .volume
                .GetMute()
                .map(|v| v.as_bool())
                .unwrap_or(false),
        })
    }
}

fn toggle_mute(app_id: &str) -> Option<VolumeInfo> {
    unsafe {
        let matches = find_sessions(app_id);
        let first = matches.first()?;
        let current_mute = first
            .volume
            .GetMute()
            .map(|v| v.as_bool())
            .unwrap_or(false);
        let target = !current_mute;
        let mut ok = true;
        for m in &matches {
            if let Err(err) = m.volume.SetMute(target, std::ptr::null()) {
                crate::log(&format!("切换静音失败：{err}"));
                ok = false;
            }
        }
        if !ok {
            return None;
        }
        let volume = first
            .volume
            .GetMasterVolume()
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(0.0);
        Some(VolumeInfo {
            volume,
            muted: target,
        })
    }
}

/// Windows 为没有显式 AppUserModelID 的进程生成的隐式 AUMID：16 位十六进制字符串
/// （例如 Firefox 内核的 Zen Browser 在 SMTC 里上报 `F0DC299D809B9700`）。
fn looks_like_implicit_aumid(value: &str) -> bool {
    let t = value.trim();
    t.len() == 16 && t.chars().all(|c| c.is_ascii_hexdigit())
}

/// 用窗口的 `PKEY_AppUserModel_ID` 属性把隐式 AUMID 反查回实际进程 exe 名。
unsafe fn resolve_exe_from_window_aumid(aumid: &str) -> Option<String> {
    use windows::Win32::Foundation::{HWND, LPARAM, PROPERTYKEY};
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Com::StructuredStorage::{
        PropVariantClear, PropVariantToStringAlloc,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::{
        IPropertyStore, SHGetPropertyStoreForWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};
    use windows::core::{BOOL, GUID};

    const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };

    struct Ctx {
        wanted: String,
        pids: Vec<u32>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return BOOL(1);
            }
            if let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) {
                if let Ok(mut pv) = store.GetValue(&PKEY_APP_USER_MODEL_ID) {
                    let mut matched = false;
                    if let Ok(pw) = PropVariantToStringAlloc(&pv) {
                        matched = pw
                            .to_string()
                            .map(|s| s.trim().eq_ignore_ascii_case(&ctx.wanted))
                            .unwrap_or(false);
                        CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
                    }
                    let _ = PropVariantClear(&mut pv);
                    if matched {
                        ctx.pids.push(pid);
                    }
                }
            }
            BOOL(1)
        }
    }

    let mut ctx = Ctx {
        wanted: aumid.trim().to_ascii_lowercase(),
        pids: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx as isize));
        for pid in ctx.pids {
            if let Some(name) = process_exe_name(pid) {
                if !name.is_empty() {
                    return Some(name);
                }
            }
        }
    }
    None
}

unsafe fn find_sessions(app_id: &str) -> Vec<SessionMatch> {
    unsafe {
        let mut matches = Vec::new();
        let mut target = parse_app_target(app_id);
        if target.package_family.is_none() && looks_like_implicit_aumid(app_id) {
            if let Some(exe) = resolve_exe_from_window_aumid(app_id) {
                target.exe = exe;
            }
        }
        if target.exe.is_empty() && target.package_family.is_none() {
            return matches;
        }
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator): Result<windows::Win32::Media::Audio::IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return matches;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return matches;
        };
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return matches;
        };
        let Ok(sessions) = manager.GetSessionEnumerator() else {
            return matches;
        };
        let Ok(count) = sessions.GetCount() else {
            return matches;
        };
        for i in 0..count {
            let Ok(control) = sessions.GetSession(i) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = control2.GetProcessId() else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let name_match = process_exe_name(pid)
                .map(|n| !target.exe.is_empty() && n.eq_ignore_ascii_case(&target.exe))
                .unwrap_or(false);
            let pkg_match = if name_match {
                false
            } else if let Some(family) = target.package_family.as_deref() {
                process_package_family(pid)
                    .map(|f| f.eq_ignore_ascii_case(family))
                    .unwrap_or(false)
            } else {
                false
            };
            if !name_match && !pkg_match {
                continue;
            }
            let Ok(volume) = control2.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            let state = control2.GetState().unwrap_or(AudioSessionStateInactive);
            matches.push(SessionMatch { volume, state });
        }
        matches.sort_by_key(|m| rank_state(m.state));
        matches
    }
}

fn rank_state(state: AudioSessionState) -> u8 {
    let value = state.0;
    if value == AudioSessionStateActive.0 {
        0
    } else if value == AudioSessionStateInactive.0 {
        1
    } else {
        2
    }
}

struct AppTarget {
    /// 归整后的进程 exe 名（小写，带 .exe）
    exe: String,
    /// 打包应用（UWP/MSIX）的包族名（`AUMID` 里 `!` 之前带 `_` 的部分）
    package_family: Option<String>,
}

fn parse_app_target(app_id: &str) -> AppTarget {
    let mut value = app_id.trim().to_string();
    let mut package_family = None;
    if let Some(pos) = value.find('!') {
        let pkg = value[..pos].trim().to_string();
        if pkg.contains('_') {
            package_family = Some(pkg.to_ascii_lowercase());
        }
        value = value[pos + 1..].to_string();
    }
    if let Some(pos) = value.rfind('\\') {
        value = value[pos + 1..].to_string();
    }
    let mut exe = value.to_ascii_lowercase();
    if !exe.is_empty() && !exe.ends_with(".exe") {
        exe.push_str(".exe");
    }
    AppTarget { exe, package_family }
}

#[cfg(test)]
fn normalize_app_id(app_id: &str) -> String {
    parse_app_target(app_id).exe
}

/// 打包应用进程的包族名（非打包进程返回 None）。
fn process_package_family(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::Packaging::Appx::GetPackageFamilyName;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut len = 0u32;
        let _ = GetPackageFamilyName(handle, &mut len, None);
        if len == 0 {
            let _ = CloseHandle(handle);
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let err = GetPackageFamilyName(
            handle,
            &mut len,
            Some(windows::core::PWSTR(buf.as_mut_ptr())),
        );
        let _ = CloseHandle(handle);
        if err.0 != 0 {
            return None;
        }
        let end = (len as usize).min(buf.len());
        let name = String::from_utf16_lossy(&buf[..end]);
        Some(name.trim_end_matches('\0').to_ascii_lowercase())
    }
}

fn process_exe_name(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let name = full
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&full)
            .to_ascii_lowercase();
        Some(name)
    }
}


/// 诊断用：列出默认播放设备上所有 Core Audio 会话（进程名/pid/状态/音量/静音/显示名）。
pub fn list_sessions_debug() -> Vec<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut out = Vec::new();
        let Ok(enumerator): Result<windows::Win32::Media::Audio::IMMDeviceEnumerator, _> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return out;
        };
        let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) else {
            return out;
        };
        let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
            return out;
        };
        let Ok(sessions) = manager.GetSessionEnumerator() else {
            return out;
        };
        let Ok(count) = sessions.GetCount() else {
            return out;
        };
        for i in 0..count {
            let Ok(control) = sessions.GetSession(i) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let pid = control2.GetProcessId().unwrap_or(0);
            let name = process_exe_name(pid).unwrap_or_else(|| "?".into());
            let state = control2.GetState().map(|s| s.0).unwrap_or(-1);
            let volume = control2
                .cast::<ISimpleAudioVolume>()
                .ok()
                .and_then(|v| {
                    let vol = v.GetMasterVolume().ok()?;
                    let mute = v.GetMute().map(|m| m.as_bool()).unwrap_or(false);
                    Some((vol, mute))
                });
            let display = control
                .GetDisplayName()
                .map(|p| {
                    let s = p.to_string().unwrap_or_default();
                    windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
                    s
                })
                .unwrap_or_default();
            let (vol, mute) = volume.unwrap_or((0.0, false));
            out.push(format!(
                "pid={pid} exe={name} state={state} vol={vol:.3} mute={mute} display={display:?}"
            ));
        }
        out
    }
}

// ───────────────────────────── 后台音量线程（避免 UI 线程被 COM 阻塞）

pub enum VolCmd {
    Get { app: String },
    Set { app: String, value: f32 },
    ToggleMute { app: String },
}

pub struct VolumeWorker {
    tx: Sender<VolCmd>,
    pub latest: Arc<Mutex<(String, Option<VolumeInfo>)>>,
}

impl VolumeWorker {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<VolCmd>();
        let latest = Arc::new(Mutex::new((String::new(), None)));
        let thread_latest = latest.clone();
        let _ = std::thread::Builder::new()
            .name("zephin-mediabar-volume".into())
            .spawn(move || volume_loop(rx, thread_latest));
        Self { tx, latest }
    }

    pub fn request_get(&self, app_id: &str) {
        if app_id.trim().is_empty() {
            return;
        }
        let _ = self.tx.send(VolCmd::Get {
            app: app_id.to_string(),
        });
    }

    pub fn request_set(&self, app_id: &str, value: f32) {
        if app_id.trim().is_empty() {
            return;
        }
        let _ = self.tx.send(VolCmd::Set {
            app: app_id.to_string(),
            value: value.clamp(0.0, 1.0),
        });
    }

    pub fn request_toggle_mute(&self, app_id: &str) {
        if app_id.trim().is_empty() {
            return;
        }
        let _ = self.tx.send(VolCmd::ToggleMute {
            app: app_id.to_string(),
        });
    }

    /// UI 线程读取某应用最近一次已知音量/静音状态（匹配不到返回 None）。
    pub fn current(&self, app_id: &str) -> Option<VolumeInfo> {
        if app_id.trim().is_empty() {
            return None;
        }
        let Ok(guard) = self.latest.lock() else {
            return None;
        };
        if guard.0.eq_ignore_ascii_case(app_id) {
            guard.1
        } else {
            None
        }
    }
}

fn volume_loop(rx: Receiver<VolCmd>, latest: Arc<Mutex<(String, Option<VolumeInfo>)>>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    loop {
        let Ok(first) = rx.recv() else {
            break;
        };
        let mut cmds = vec![first];
        while let Ok(next) = rx.try_recv() {
            cmds.push(next);
        }
        // 合并同一应用的多次 Set（滑块拖动时只落最后一次）；Get / Set / ToggleMute 分别执行
        let mut last_sets: Vec<(String, f32)> = Vec::new();
        let mut mutes: Vec<String> = Vec::new();
        for cmd in cmds {
            match cmd {
                VolCmd::Get { app } => {
                    let value = query_volume(&app);
                    if let Ok(mut guard) = latest.lock() {
                        *guard = (app, value);
                    }
                }
                VolCmd::Set { app, value } => {
                    if let Some(slot) = last_sets
                        .iter_mut()
                        .find(|(a, _)| a.eq_ignore_ascii_case(&app))
                    {
                        slot.1 = value;
                    } else {
                        last_sets.push((app, value));
                    }
                }
                VolCmd::ToggleMute { app } => mutes.push(app),
            }
        }
        for (app, value) in last_sets {
            if let Some(info) = apply_volume(&app, value) {
                if let Ok(mut guard) = latest.lock() {
                    *guard = (app, Some(info));
                }
            }
        }
        for app in mutes {
            if let Some(info) = toggle_mute(&app) {
                if let Ok(mut guard) = latest.lock() {
                    *guard = (app, Some(info));
                }
            }
        }
        // 拖动停止后稍作停顿，避免空闲线程忙转
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_id_normalization_matches_exe_names() {
        assert_eq!(normalize_app_id("CloudMusic.exe"), "cloudmusic.exe");
        assert_eq!(normalize_app_id("C:\\Apps\\cloudmusic.EXE"), "cloudmusic.exe");
        assert_eq!(normalize_app_id("Package!App"), "app.exe");
        assert_eq!(normalize_app_id(""), "");
        let t = parse_app_target("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic");
        assert_eq!(t.exe, "microsoft.zunemusic.exe");
        assert_eq!(t.package_family.as_deref(), Some("microsoft.zunemusic_8wekyb3d8bbwe"));
        assert!(looks_like_implicit_aumid("F0DC299D809B9700"));
        assert!(!looks_like_implicit_aumid("zen.exe"));
        assert!(!looks_like_implicit_aumid("F0DC299D809B970"));
    }
}
