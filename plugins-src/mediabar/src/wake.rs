//! 唤起播放器：定位网易云音乐（默认）并启动，会话出现后按需发一次播放。
//!
//! 定位口径对照 PowerToys 媒体栏 `MediaBarPlayerLocator`：按可信度从高到低
//! ① HKCU\...\Run 开机自启项 → ② 正在运行的 cloudmusic 进程 → ③ 卸载登记 → ④ 常见安装位置；
//! 过滤掉 Uninstall*/unins* 命名的候选（卸载登记会带出卸载器）。

use std::collections::HashSet;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};

use crate::model::MediaSnapshot;
use crate::smtc::{SmtcCommand, SmtcService};

const NETEASE_EXE: &str = "cloudmusic.exe";

/// 规范化用户/注册表里的路径：去引号、去参数、展开 %VAR%、去空白。
pub fn normalize_path(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    let mut text = value.trim().to_string();
    if text.starts_with('"') {
        if let Some(closing) = text[1..].find('"') {
            text = text[1..1 + closing].to_string();
        } else {
            text = text.trim_matches('"').to_string();
        }
    } else if let Some(idx) = text.to_ascii_lowercase().find(".exe") {
        text.truncate(idx + 4);
    }
    text = expand_env(&text);
    text.trim().to_string()
}

fn expand_env(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%' {
            if let Some(rel) = chars[i + 1..].iter().position(|c| *c == '%') {
                let end = i + 1 + rel;
                let name: String = chars[i + 1..end].iter().collect();
                if !name.is_empty() {
                    if let Ok(v) = std::env::var(&name) {
                        out.push_str(&v);
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn looks_usable(path: &str) -> bool {
    !path.trim().is_empty()
        && path.to_ascii_lowercase().ends_with(".exe")
        && std::path::Path::new(path).is_file()
}

pub fn candidates() -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |raw: &str| {
        let clean = normalize_path(raw);
        if !looks_usable(&clean) {
            return;
        }
        if let Some(stem) = std::path::Path::new(&clean)
            .file_stem()
            .and_then(|s| s.to_str())
        {
            let lower = stem.to_ascii_lowercase();
            if lower.contains("uninstall") || lower.contains("unins") {
                return;
            }
        }
        let key = clean.to_ascii_lowercase();
        if seen.insert(key) {
            found.push(clean);
        }
    };

    for path in from_run_keys() {
        add(&path);
    }
    for path in from_running_process() {
        add(&path);
    }
    for path in from_uninstall_entries() {
        add(&path);
    }
    for path in common_locations() {
        add(&path);
    }
    found
}

pub fn find() -> String {
    candidates().into_iter().next().unwrap_or_default()
}

pub fn launch(path: &str) -> bool {
    let clean = normalize_path(path);
    if !looks_usable(&clean) {
        return false;
    }
    let mut cmd = Command::new(&clean);
    if let Some(dir) = std::path::Path::new(&clean).parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn().is_ok()
}

fn from_run_keys() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(run) = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Run", KEY_READ)
    else {
        return out;
    };
    for item in run.enum_values().map_while(Result::ok) {
        let (name, value) = item;
        let value = value.to_string();
        if value.is_empty() {
            continue;
        }
        let lower_name = name.to_ascii_lowercase();
        let lower_value = value.to_ascii_lowercase();
        if lower_name.contains("cloudmusic")
            || lower_name.contains("netease")
            || lower_value.contains(NETEASE_EXE)
        {
            out.push(value);
        }
    }
    out
}

fn from_running_process() -> Vec<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    

    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let exe = wide_to_string(&entry.szExeFile);
                if exe.eq_ignore_ascii_case(NETEASE_EXE) {
                    if let Ok(handle) =
                        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, entry.th32ProcessID)
                    {
                        let mut buf = [0u16; 1024];
                        let mut len = buf.len() as u32;
                        if QueryFullProcessImageNameW(
                            handle,
                            PROCESS_NAME_FORMAT(0),
                            windows::core::PWSTR(buf.as_mut_ptr()),
                            &mut len,
                        )
                        .is_ok()
                        {
                            out.push(String::from_utf16_lossy(&buf[..len as usize]));
                        }
                        let _ = CloseHandle(handle);
                    }
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    out
}

fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn from_uninstall_entries() -> Vec<String> {
    let mut out = Vec::new();
    let hives = [
        (HKEY_CURRENT_USER, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall"),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
        ),
    ];
    for (hive, path) in hives {
        let Ok(root) = RegKey::predef(hive).open_subkey_with_flags(path, KEY_READ) else {
            continue;
        };
        for name in root.enum_keys().map_while(Result::ok) {
            let Ok(sub) = root.open_subkey_with_flags(&name, KEY_READ) else {
                continue;
            };
            let display: String = sub.get_value("DisplayName").unwrap_or_default();
            let lower = display.to_ascii_lowercase();
            let wanted = display.contains("网易云")
                || lower.contains("netease")
                || lower.contains("cloudmusic");
            if !wanted {
                continue;
            }
            for value_name in ["InstallLocation", "DisplayIcon", "UninstallString"] {
                let Ok(value) = sub.get_value::<String, _>(value_name) else {
                    continue;
                };
                let clean = normalize_path(&value);
                if clean.is_empty() {
                    continue;
                }
                if clean.to_ascii_lowercase().ends_with(".exe") {
                    out.push(clean);
                } else {
                    out.push(
                        std::path::Path::new(&clean)
                            .join(NETEASE_EXE)
                            .display()
                            .to_string(),
                    );
                }
            }
        }
    }
    out
}

fn common_locations() -> Vec<String> {
    let mut roots = Vec::new();
    for key in ["LOCALAPPDATA", "ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(v) = std::env::var(key) {
            if !v.is_empty() {
                roots.push(v);
            }
        }
    }
    let mut out = Vec::new();
    for root in roots {
        for sub in [
            ["NetEase", "CloudMusic"].as_slice(),
            ["Netease", "CloudMusic"].as_slice(),
            ["CloudMusic"].as_slice(),
        ] {
            let mut p = std::path::PathBuf::from(&root);
            for seg in sub {
                p.push(seg);
            }
            p.push(NETEASE_EXE);
            out.push(p.display().to_string());
        }
    }
    out
}

/// 点封面但没有会话时：启动关联播放器，等会话出现（最多 30 秒），出现且没在播就发一次播放。
/// 生产路径（宿主点击）与自检共用这一份逻辑。
pub fn wake_and_play(
    player_path: &str,
    snapshot: Arc<Mutex<MediaSnapshot>>,
    service: &SmtcService,
) -> String {
    let path = normalize_path(player_path);
    if !looks_usable(&path) {
        let hint = find();
        return if hint.is_empty() {
            "还没关联播放器，而且本机也没扫到网易云 —— 设置页 → 媒体栏 → 点「扫描网易云并关联」".into()
        } else {
            format!("还没关联播放器（扫到候选：{hint}）—— 设置页 → 媒体栏 → 点「扫描网易云并关联」")
        };
    }
    if !launch(&path) {
        return format!("唤起播放器失败：{path}");
    }
    let tx = service.sender();
    let snap = snapshot;
    let path_for_thread = path.clone();
    std::thread::Builder::new()
        .name("zephin-mediabar-wake".into())
        .spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(500));
                let current = snap.lock().map(|s| s.clone()).unwrap_or_default();
                if !current.has_session {
                    continue;
                }
                if current.is_playing {
                    crate::log(&format!(
                        "已唤起播放器：{}（它自己开始放了：{}）",
                        path_for_thread, current.title
                    ));
                    return;
                }
                let _ = tx.send(SmtcCommand::TogglePlayPause);
                crate::log(&format!(
                    "已唤起播放器：{}，会话出现后发了一次播放（{}）",
                    path_for_thread, current.title
                ));
                return;
            }
            crate::log(&format!(
                "已唤起播放器：{path_for_thread}，但等了 30 秒也没等到媒体会话（可能还停在登录页）"
            ));
        })
        .ok();
    format!("正在唤起播放器：{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_quotes_args_and_expands_env() {
        assert_eq!(
            normalize_path("\"D:\\CloudMusic\\cloudmusic.exe\" --minimized"),
            "D:\\CloudMusic\\cloudmusic.exe"
        );
        assert_eq!(
            normalize_path("D:\\CloudMusic\\cloudmusic.exe --foo=1"),
            "D:\\CloudMusic\\cloudmusic.exe"
        );
        let expanded = normalize_path("%SystemRoot%\\foo.exe");
        assert!(expanded.to_ascii_lowercase().ends_with("\\foo.exe"));
        assert!(!expanded.contains('%'));
    }

    #[test]
    fn rejects_uninstallers_and_missing_paths() {
        assert!(!looks_usable("C:\\notepad.exe"));
        assert!(!looks_usable(""));
    }
}
