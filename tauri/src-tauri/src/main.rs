// Basalt 启动器 — Tauri 2 / Rust 重写
// ---------------------------------------------------------------------------
// 功能对齐本仓库 WPF 版 launcher.ps1 与 WinUI 3 版：
//   - 启停服务（start.cmd silent / stop.cmd，启动链可被掐掉）
//   - 状态机 running/loading/starting/stopping/error/stopped（1.2s tick）
//   - /health + logs\serve.pid + /metrics（3.6s）：tok/s、prefill、GPU、温度、显存
//   - 模型下拉（bin\model-select.txt + 运行中自动 stop→start）
//   - 托盘：状态着色 + 整幅数字（reading=prefill k 值 / 其他=decode 整数），
//     单击叫监控面板、双击叫窗口、右键菜单与 WPF 一致
//   - 监控面板 tray\tray.py（--no-tray）收放（按类名 BasaltTrayPanel 找窗口）
//   - 两条开机自启（BasaltLocalAI / BasaltLauncher）
//   - 单实例：与 WPF 版共用 Local\BasaltLauncher 互斥体和 show.request 约定
//   - 主题（深/浅/跟随系统）+ 材质（实色/Mica/亚克力/壁纸取色）——Mica/亚克力走系统真材质
//   - 告警（温度 85°C / 显存 98.5% / 内存 95%，同键 15 分钟去重）走系统通知
// 界面在 ../src（HTML/CSS/JS，withGlobalTauri，无打包器）。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, State, WindowEvent};
use tauri_plugin_notification::NotificationExt;

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, FILETIME, HANDLE, HWND, POINT, RECT,
    WAIT_ABANDONED, WAIT_EVENT, WAIT_TIMEOUT,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateMutexW, CreateProcessW, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    QueryFullProcessImageNameW, WaitForSingleObject, CREATE_NO_WINDOW, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetSystemMetrics, GetWindowRect, IsWindowVisible, MessageBoxW, SetForegroundWindow,
    SetWindowPos, ShowWindow, SystemParametersInfoW, WindowFromPoint, HWND_NOTOPMOST, HWND_TOPMOST,
    MB_ICONERROR, MB_OK, SM_CXSMICON, SM_SHUTTINGDOWN, SPI_GETDESKWALLPAPER, SW_HIDE, SW_RESTORE,
    SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

const AUMID: &str = "Yimuer.Basalt.Launcher";
const MUTEX_NAME: &str = "Local\\BasaltLauncher"; // 与 WPF 版共用 = 两版互斥
const WINDOW_TITLE: &str = "Basalt 启动器";
const PANEL_CLASS: &str = "BasaltTrayPanel";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const STILL_ACTIVE: u32 = 259;
const EPOCH_1601_TO_1970: u64 = 116_444_7360_0000_000; // 100ns 单位

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

trait CommandQuiet {
    fn quiet(&mut self) -> std::io::Result<std::process::Output>;
}
impl CommandQuiet for Command {
    fn quiet(&mut self) -> std::io::Result<std::process::Output> {
        use std::os::windows::process::CommandExt;
        self.creation_flags(CREATE_NO_WINDOW.0).output()
    }
}

// ---------------------------------------------------------------- Win32 工具 --

fn spawn_tracked(cmdline: &str, cwd: Option<&Path>) -> Option<(isize, u32)> {
    // 手拼命令行（cmd /C "带空格路径" 参数不经 std 转义），返回 (hProcess 句柄值, PID)
    let mut buf = wide(cmdline);
    let cwd_w = cwd.map(|p| wide(&p.display().to_string()));
    let cwd_pcw = cwd_w
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());
    let mut si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let r = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(buf.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            cwd_pcw,
            &mut si,
            &mut pi,
        )
    };
    match r {
        Ok(_) => {
            unsafe {
                let _ = CloseHandle(pi.hThread);
            }
            Some((pi.hProcess.0 as isize, pi.dwProcessId))
        }
        Err(_) => None,
    }
}

fn spawn_hidden_cmdline(cmdline: &str, cwd: Option<&Path>) -> Option<u32> {
    // 短命工具（notepad/explorer/…）：起完就关跟踪句柄
    let (h, pid) = spawn_tracked(cmdline, cwd)?;
    close_handle(h);
    Some(pid)
}

fn proc_exited(handle: isize) -> Option<u32> {
    // Some(code) = 已退出；None = 还活着；句柄失效也当退出
    let h = HANDLE(handle as *mut c_void);
    let mut code = 0u32;
    unsafe {
        match GetExitCodeProcess(h, &mut code) {
            Ok(()) => {
                if code == STILL_ACTIVE {
                    None
                } else {
                    Some(code)
                }
            }
            Err(_) => Some(1),
        }
    }
}

fn close_handle(handle: isize) {
    unsafe {
        let _ = CloseHandle(HANDLE(handle as *mut c_void));
    }
}

fn taskkill_tree(pid: u32) {
    let _ = Command::new("taskkill.exe")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .quiet();
}

fn engine_proc_info(pid: u32) -> Option<(bool, Option<SystemTime>)> {
    // (名字=basalt.exe, 启动时间)；PID 复用防护同 WPF（校验进程名）
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut name_buf = [0u16; 520];
    let mut size = name_buf.len() as u32;
    let name_ok =
        unsafe { QueryFullProcessImageNameW(h, Default::default(), PWSTR(name_buf.as_mut_ptr()), &mut size) };
    let mut alive_name = false;
    if name_ok.is_ok() {
        let path = String::from_utf16_lossy(&name_buf[..size as usize]);
        if let Some(base) = path.rsplit(['\\', '/']).next() {
            alive_name = base.eq_ignore_ascii_case("basalt.exe");
        }
    }
    let mut start = None;
    if alive_name {
        let (mut c, mut x, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        if unsafe { GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u) }.is_ok() {
            let ft = ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64;
            let ns = ft.saturating_sub(EPOCH_1601_TO_1970).saturating_mul(100);
            start = UNIX_EPOCH.checked_add(Duration::from_nanos(ns));
        }
    }
    unsafe {
        let _ = CloseHandle(h);
    }
    if alive_name {
        Some((true, start))
    } else {
        None
    }
}

fn find_window(class: Option<&str>, title: Option<&str>) -> Option<HWND> {
    let cw = class.map(wide);
    let tw = title.map(wide);
    let pcw = cw
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());
    let ptw = tw
        .as_ref()
        .map(|v| PCWSTR(v.as_ptr()))
        .unwrap_or(PCWSTR::null());
    unsafe { FindWindowW(pcw, ptw).ok() }.filter(|h| !h.is_invalid())
}

fn reg_get_str(sub: &str, name: &str) -> Option<String> {
    let subw = wide(sub);
    let namew = wide(name);
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
        let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subw.as_ptr()),
            PCWSTR(namew.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut size),
        )
    };
    if r.ok().is_err() {
        return None;
    }
    let n = (size as usize / 2).saturating_sub(1).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn reg_get_dword(sub: &str, name: &str) -> Option<u32> {
    let subw = wide(sub);
    let namew = wide(name);
    let mut val: u32 = 0;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subw.as_ptr()),
            PCWSTR(namew.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    if r.ok().is_ok() {
        Some(val)
    } else {
        None
    }
}

fn reg_set_str(sub: &str, name: &str, value: &str) -> windows::core::Result<()> {
    let subw = wide(sub);
    let namew = wide(name);
    let v = wide(value);
    unsafe {
        let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, (v.len() - 1) * 2 + 2);
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subw.as_ptr()),
            PCWSTR(namew.as_ptr()),
            REG_SZ.0,
            Some(bytes.as_ptr() as *const c_void),
            bytes.len() as u32,
        )
        .ok()
    }
}

fn reg_del_value(sub: &str, name: &str) {
    let subw = wide(sub);
    let namew = wide(name);
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(subw.as_ptr()), PCWSTR(namew.as_ptr()));
    }
}

fn accent_color() -> String {
    // UISettings.Accent（同 WPF）；失败退 DWM 着色键，再失败退 #0078D4
    if let Ok(ui) = UISettings::new() {
        if let Ok(c) = ui.GetColorValue(UIColorType::Accent) {
            if c.R != 0 || c.G != 0 || c.B != 0 {
                return format!("#{:02X}{:02X}{:02X}", c.R, c.G, c.B);
            }
        }
    }
    if let Some(v) = reg_get_dword("Software\\Microsoft\\Windows\\DWM", "ColorizationColor") {
        let (r, g, b) = ((v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF);
        if r != 0 || g != 0 || b != 0 {
            return format!("#{:02X}{:02X}{:02X}", r, g, b);
        }
    }
    "#0078D4".to_string()
}

// ------------------------------------------------------------------ HTTP --

fn http_get(host: &str, port: &str, path: &str, timeout: Duration) -> Option<String> {
    let dial_host = if host == "0.0.0.0" || host == "::" || host.is_empty() {
        "127.0.0.1".to_string()
    } else {
        host.to_string()
    };
    let addr = format!("{}:{}", dial_host, port);
    let mut sock =
        TcpStream::connect_timeout(&addr.parse().ok()?, Duration::from_millis(500).min(timeout))
            .ok()?;
    sock.set_read_timeout(Some(timeout)).ok()?;
    sock.set_write_timeout(Some(Duration::from_millis(500))).ok()?;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nAccept: */*\r\n\r\n",
        path, dial_host, port
    );
    sock.write_all(req.as_bytes()).ok()?;
    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).ok()?; // Connection: close → 读到 EOF
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
    let code: u16 = head
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    if code != 200 {
        return None;
    }
    Some(String::from_utf8_lossy(&raw[split + 4..]).to_string())
}

// --------------------------------------------------------- config.cmd 解析 --

fn parse_set_lines(text: &str, map: &mut HashMap<String, String>) -> Vec<String> {
    // .cmd 是 GBK，但 set/call 行全 ASCII；非 ASCII 字节已被上层 lossy 成 U+FFFD，不会误配
    let mut calls = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r').trim();
        let lower = line.to_ascii_lowercase();
        if let Some(rest_raw) = lower.strip_prefix("set ") {
            let _ = rest_raw;
            let rest_raw = &line[4..].trim_start();
            if let Some(eq) = rest_raw.find('=') {
                let key = rest_raw[..eq].trim().trim_matches('"').to_ascii_uppercase();
                if !key.is_empty()
                    && key.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false)
                    && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    let mut val = rest_raw[eq + 1..].to_string();
                    if val.ends_with('"') {
                        val.pop();
                    }
                    if val.starts_with('"') {
                        val.remove(0);
                    }
                    map.insert(key, val);
                }
            }
        } else if lower.starts_with("call ") {
            let mut target = line[5..].trim().to_string();
            if target.starts_with('"') && target.ends_with('"') && target.len() >= 2 {
                target = target[1..target.len() - 1].to_string();
            }
            if !target.is_empty() {
                calls.push(target);
            }
        }
    }
    calls
}

fn expand_vars(text: &str, map: &HashMap<String, String>) -> String {
    // %VAR% 先查 map，再查进程环境变量，都不中就原样留着（同 WPF）
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('%') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                let valid = !name.is_empty()
                    && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if valid {
                    if let Some(v) = map.get(&name.to_ascii_uppercase()) {
                        out.push_str(v);
                    } else if let Some(v) = std::env::var_os(name) {
                        out.push_str(&v.to_string_lossy());
                    } else {
                        out.push_str(&rest[pos..pos + end + 2]);
                    }
                    rest = &after[end + 1..];
                } else {
                    out.push('%');
                    rest = after;
                }
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn expand_map_pass(map: &mut HashMap<String, String>) {
    for _ in 0..4 {
        let mut changed = false;
        let snapshot = map.clone();
        for (_, v) in map.iter_mut() {
            if v.contains('%') {
                let nv = expand_vars(v, &snapshot);
                if nv != *v {
                    *v = nv;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }
}

fn read_basalt_config(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut pending: Vec<PathBuf> = vec![path.to_path_buf()];
    let mut seen = vec![path.to_path_buf()];
    while let Some(p) = pending.pop() {
        let Ok(bytes) = fs::read(&p) else { continue };
        if bytes.len() > 1_000_000 {
            continue; // 防环/防误读大文件
        }
        let text = String::from_utf8_lossy(&bytes).to_string();
        let calls = parse_set_lines(&text, &mut map);
        for c in calls {
            let target = expand_vars(&c, &map);
            let tp = if Path::new(&target).is_absolute() {
                PathBuf::from(&target)
            } else {
                p.parent().unwrap_or(Path::new(".")).join(&target)
            };
            if tp.is_file() && !seen.contains(&tp) {
                seen.push(tp.clone());
                pending.push(tp);
            }
        }
    }
    // 下拉框写的 bin\model-select.txt 覆盖 config 的默认 MODEL_SELECT，
    // 再重展开（call 行里的 %MODEL_SELECT% 才能指对档）——同 WPF 顺序
    if let Some(sel) = path
        .parent()
        .map(|d| d.join("model-select.txt"))
        .filter(|f| f.exists())
        .and_then(|f| fs::read_to_string(f).ok())
    {
        let sel = sel.trim().to_string();
        if !sel.is_empty() {
            map.insert("MODEL_SELECT".into(), sel);
        }
    }
    expand_map_pass(&mut map);
    map.entry("BASALT_ROOT".to_string())
        .or_insert_with(|| {
            path.parent()
                .and_then(|p| p.parent())
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        });
    map
}

// ------------------------------------------------------------------- 设置 --

fn load_settings(file: &Path) -> Value {
    fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_settings(file: &Path, data: &Value) {
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_vec(data) {
        let _ = fs::write(file, s); // 无 BOM UTF-8（WPF 版也吃这份）
    }
}

// ------------------------------------------------------------- 壁纸取色 --

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn wallpaper_path() -> Option<PathBuf> {
    let mut buf = [0u16; 300];
    let r = unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            300,
            Some(buf.as_mut_ptr() as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    let mut path = if r.is_ok() {
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let s = String::from_utf16_lossy(&buf[..n]);
        if !s.is_empty() && Path::new(&s).exists() {
            Some(PathBuf::from(s))
        } else {
            None
        }
    } else {
        None
    };
    if path.is_none() {
        path = reg_get_str("Control Panel\\Desktop", "WallPaper")
            .map(PathBuf::from)
            .filter(|p| p.exists());
    }
    if path.is_none() {
        // 聚焦锁屏资源目录：挑最大的一张（同 WPF）
        if let Some(dir) = std::env::var("LOCALAPPDATA").ok().map(|la| {
            PathBuf::from(la).join(
                "Packages\\Microsoft.Windows.ContentDeliveryManager_cw5n1h2txyewy\\LocalState\\Assets",
            )
        }) {
            if dir.exists() {
                let mut best: Option<(u64, PathBuf)> = None;
                if let Ok(rd) = fs::read_dir(dir) {
                    for e in rd.flatten() {
                        if let Ok(md) = e.metadata() {
                            if md.is_file() && md.len() > 300_000 {
                                if best.as_ref().map(|(s, _)| md.len() > *s).unwrap_or(true) {
                                    best = Some((md.len(), e.path()));
                                }
                            }
                        }
                    }
                }
                path = best.map(|(_, p)| p);
            }
        }
    }
    path
}

fn wallpaper_data_url() -> Option<String> {
    use image::GenericImageView;
    let p = wallpaper_path()?;
    let img = image::open(p).ok()?;
    let (w, h) = img.dimensions();
    let (tw, th) = (88u32, 54u32);
    let ratio = (tw as f64 / w as f64).max(th as f64 / h as f64);
    let cw = (((tw as f64) / ratio) as u32).clamp(1, w);
    let ch = (((th as f64) / ratio) as u32).clamp(1, h);
    let cx = (w - cw) / 2;
    let cy = (h - ch) / 2;
    let crop = img.crop_imm(cx, cy, cw, ch);
    let small = image::imageops::resize(&crop, tw, th, image::imageops::FilterType::Lanczos3);
    let mut png = Vec::new();
    small
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .ok()?;
    Some(format!("data:image/png;base64,{}", b64(&png)))
}

// ---------------------------------------------------------------- 托盘图标 --

// 5x7 像素字模（只画状态数字 / k / .）
fn glyph(ch: char) -> Option<[u8; 7]> {
    let g: &[&str; 7] = match ch {
        '0' => &["11111", "10001", "10011", "10101", "11001", "10001", "11111"],
        '1' => &["00100", "01100", "00100", "00100", "00100", "00100", "01110"],
        '2' => &["11111", "00001", "00001", "11111", "10000", "10000", "11111"],
        '3' => &["11111", "00001", "00001", "11111", "00001", "00001", "11111"],
        '4' => &["10001", "10001", "10001", "11111", "00001", "00001", "00001"],
        '5' => &["11111", "10000", "10000", "11111", "00001", "00001", "11111"],
        '6' => &["11111", "10000", "10000", "11111", "10001", "10001", "11111"],
        '7' => &["11111", "00001", "00010", "00100", "01000", "01000", "01000"],
        '8' => &["11111", "10001", "10001", "11111", "10001", "10001", "11111"],
        '9' => &["11111", "10001", "10001", "11111", "00001", "00001", "11111"],
        'k' => &["10001", "10010", "10100", "11000", "10100", "10010", "10001"],
        '.' => &["00000", "00000", "00000", "00000", "00000", "01100", "01100"],
        _ => return None,
    };
    let mut rows = [0u8; 7];
    for (y, row) in g.iter().enumerate() {
        for (x, c) in row.chars().enumerate() {
            if c == '1' {
                rows[y] |= 1 << x;
            }
        }
    }
    Some(rows)
}

fn render_tray_icon(hex: &str, num: Option<&str>, size: u32) -> Vec<u8> {
    // 圆角卡片 + 状态描边；有读数整幅只画一个数字，没读数退三根柱子（同 WPF）
    let h = hex.trim_start_matches('#');
    let (r, g, b) = (
        u8::from_str_radix(&h[0..2], 16).unwrap_or(0x6E),
        u8::from_str_radix(&h[2..4], 16).unwrap_or(0x6E),
        u8::from_str_radix(&h[4..6], 16).unwrap_or(0x6E),
    );
    let s = size as i32;
    let pad = (s / 16).max(1);
    let rad = (s / 5).max(2);
    let mut px = vec![0u8; (s * s * 4) as usize];
    let (x0, y0, x1, y1) = (pad, pad, s - pad, s - pad);
    let bw = ((s - 2 * pad) as f32 / 12.0).max(1.5);
    for yy in 0..s {
        for xx in 0..s {
            let cx = (xx as f32 + 0.5).clamp(x0 as f32 + rad as f32, x1 as f32 - rad as f32);
            let cy = (yy as f32 + 0.5).clamp(y0 as f32 + rad as f32, y1 as f32 - rad as f32);
            let dx = xx as f32 + 0.5 - cx;
            let dy = yy as f32 + 0.5 - cy;
            if dx * dx + dy * dy > (rad as f32) * (rad as f32) {
                continue; // 圆角外：透明
            }
            let border = (xx as f32) < x0 as f32 + bw
                || (xx as f32) >= x1 as f32 - bw
                || (yy as f32) < y0 as f32 + bw
                || (yy as f32) >= y1 as f32 - bw;
            let (cr, cg, cb) = if border { (r, g, b) } else { (22u8, 26u8, 32u8) };
            let i = ((yy * s + xx) * 4) as usize;
            px[i] = cr;
            px[i + 1] = cg;
            px[i + 2] = cb;
            px[i + 3] = 255;
        }
    }
    let put = |px: &mut Vec<u8>, x: i32, y: i32| {
        if x < 0 || y < 0 || x >= s || y >= s {
            return;
        }
        let i = ((y * s + x) * 4) as usize;
        px[i] = r;
        px[i + 1] = g;
        px[i + 2] = b;
        px[i + 3] = 255;
    };
    let fill = |px: &mut Vec<u8>, x: i32, y: i32, w: i32, hh: i32| {
        for yy in y..y + hh {
            for xx in x..x + w {
                put(px, xx, yy);
            }
        }
    };
    if let Some(txt) = num {
        let glyphs: Vec<[u8; 7]> = txt.chars().filter_map(glyph).collect();
        if glyphs.len() == txt.chars().count() && !glyphs.is_empty() {
            let n = glyphs.len() as i32;
            let cell = (((s - 2 * pad - 1) as f32) / (n as f32 * 6.0 - 1.0))
                .min(((s - 2 * pad - 1) as f32) / 7.0)
                .max(1.0) as i32;
            let gw = n * (cell * 5) + (n - 1) * cell;
            let gh = cell * 7;
            let ox = (s - gw) / 2;
            let oy = (s - gh) / 2;
            for (gi, gl) in glyphs.iter().enumerate() {
                for row in 0..7usize {
                    for col in 0..5usize {
                        if (gl[row] >> col) & 1 == 1 {
                            fill(
                                &mut px,
                                ox + gi as i32 * 6 * cell + col as i32 * cell,
                                oy + row as i32 * cell,
                                cell,
                                cell,
                            );
                        }
                    }
                }
            }
            return px;
        }
    }
    // 三根竖条在「内圈」（边框以内）居中。旧版从 x0+3 起自左向右排、固定 3px 缝：
    // 16px 时整组超宽，最右一根压过边框戳到框外，整组还偏左。改为：柱宽和缝随图标
    // 尺寸缩放，整组在内圈里四舍五入居中，最高柱的上下范围也在内圈垂直居中（矮柱
    // 仍底对齐同一基线）。与 Rust / WPF 版同一套几何。
    let iw = (x1 - x0) as f32 - 2.0 * bw;
    let ih = (y1 - y0) as f32 - 2.0 * bw;
    let barw = (s / 9).max(2) as f32;
    let gap = (s / 12).max(1) as f32;
    let group_w = 3.0 * barw + 2.0 * gap;
    let ox = (x0 as f32 + bw + (iw - group_w) / 2.0).round();
    let th_max = (ih * 0.62).round().max(1.0);
    let base_y = (y0 as f32 + bw + (ih + th_max) / 2.0).round();
    for (k, frac) in [0.42f32, 0.72, 1.0].iter().enumerate() {
        let th = (th_max * frac).round().max(1.0);
        let bx = (ox + k as f32 * (barw + gap)).round();
        fill(&mut px, bx as i32, (base_y - th).round() as i32, barw as i32, th as i32);
    }
    px
}

fn fmt_prefill_k(v: f64) -> String {
    if v >= 1000.0 {
        let k = v / 1000.0;
        let s = format!("{:.1}", k);
        s.trim_end_matches(".0").to_string() + "k"
    } else {
        format!("{}", v.round() as i64)
    }
}

// ------------------------------------------------------------------ 状态 --

struct TrayBundle {
    icon: TrayIcon,
    mi_start: MenuItem<tauri::Wry>,
    mi_stop: MenuItem<tauri::Wry>,
    mi_open: MenuItem<tauri::Wry>,
    mi_launcher_auto: CheckMenuItem<tauri::Wry>,
    mi_close_tray: CheckMenuItem<tauri::Wry>,
}

pub struct St {
    root: PathBuf,
    start_cmd: PathBuf,
    stop_cmd: PathBuf,
    config_cmd: PathBuf,
    settings_file: PathBuf,
    show_request: PathBuf,
    cfg: Mutex<HashMap<String, String>>,
    settings: Mutex<Value>,
    ui: Mutex<Value>, // tick 预渲染的整页快照（前端只搬 DOM）
    sel_model: Mutex<String>,
    state: Mutex<String>,
    prev_state: Mutex<String>,
    last_error: Mutex<String>,
    toast: Mutex<Option<(String, String, f64)>>, // text, kind, until(unix secs)
    start_proc: Mutex<Option<(isize, u32)>>,
    stop_proc: Mutex<Option<(isize, u32)>>,
    start_at: Mutex<Option<Instant>>,
    pending_start: Mutex<bool>,
    metrics: Mutex<Option<Value>>,
    live_state: Mutex<String>,
    warn_active: Mutex<bool>,
    alerted: Mutex<HashMap<String, Instant>>,
    metrics_next: Mutex<Option<Instant>>,
    snap_health: Mutex<bool>,
    snap_pid: Mutex<u32>,
    snap_alive: Mutex<bool>,
    snap_start: Mutex<Option<SystemTime>>,
    tray: Mutex<Option<TrayBundle>>,
    tray_icon_key: Mutex<String>,
    hidden: Mutex<bool>,
    exit_requested: Mutex<bool>,
    tray_hint_shown: Mutex<bool>,
    show_request_tick: Mutex<String>,
    app: Mutex<Option<AppHandle>>,
    theme_choice: Mutex<String>,
    material: Mutex<String>,
    resolved_theme: Mutex<String>,
    accent: Mutex<String>,
    wallpaper: Mutex<Option<String>>,
    wallpaper_tried: Mutex<bool>,
    engine_version: Mutex<String>,
    click_gen: Mutex<u64>,
    last_click: Mutex<Option<Instant>>,
}

type StArc = Arc<St>;

fn cfg_get(st: &St, key: &str, fallback: &str) -> String {
    let c = st.cfg.lock().unwrap();
    c.get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| fallback.to_string())
}

fn endpoint(st: &St) -> (String, String) {
    (cfg_get(st, "HOST", "127.0.0.1"), cfg_get(st, "PORT", "8080"))
}

fn test_health(st: &St) -> bool {
    let (host, port) = endpoint(st);
    http_get(&host, &port, "/health", Duration::from_millis(500)).is_some()
}

fn get_service_snapshot(st: &St) {
    let mut pid = 0u32;
    let mut alive = false;
    let mut start_time = None;
    let pidfile = cfg_get(st, "PIDFILE", "");
    if !pidfile.is_empty() && Path::new(&pidfile).exists() {
        if let Ok(raw) = fs::read_to_string(&pidfile) {
            if let Ok(n) = raw.trim().parse::<u32>() {
                if n > 0 {
                    pid = n;
                    if let Some((a, stime)) = engine_proc_info(n) {
                        alive = a;
                        start_time = stime;
                    }
                }
            }
        }
    }
    let health = test_health(st);
    *st.snap_health.lock().unwrap() = health;
    *st.snap_pid.lock().unwrap() = pid;
    *st.snap_alive.lock().unwrap() = alive;
    *st.snap_start.lock().unwrap() = start_time;
}

fn metrics_snapshot(st: &St) -> Option<Value> {
    let (host, port) = endpoint(st);
    let body = http_get(&host, &port, "/metrics", Duration::from_millis(900))?;
    let m: Value = serde_json::from_str(&body).ok()?;
    let gpu = m.get("hardware")?.get("gpus")?.as_array()?.first()?.clone();
    let state = m
        .get("live")
        .and_then(|l| l.get("state"))
        .and_then(|s| s.as_str())
        .unwrap_or("idle")
        .to_string();
    let mut tok = m
        .get("live")
        .and_then(|l| l.get("tok_s"))
        .and_then(|v| v.as_f64());
    if state != "generating" {
        if let Some(hist) = m
            .get("history")
            .and_then(|h| h.get("tok_s"))
            .and_then(|h| h.as_array())
        {
            let nz: Vec<f64> = hist.iter().filter_map(|v| v.as_f64()).filter(|v| *v > 0.0).collect();
            tok = nz.last().copied().or(tok);
        }
    }
    let mut pre = m
        .get("live")
        .and_then(|l| l.get("prefill_tok_s_mean"))
        .and_then(|v| v.as_f64());
    if pre.is_none() {
        if let Some(hist) = m
            .get("history")
            .and_then(|h| h.get("prefill_tok_s_mean"))
            .and_then(|h| h.as_array())
        {
            let nz: Vec<f64> = hist.iter().filter_map(|v| v.as_f64()).filter(|v| *v > 0.0).collect();
            pre = nz.last().copied();
        }
    }
    if pre.is_none() {
        pre = m
            .get("best")
            .and_then(|b| b.get("prefill"))
            .and_then(|p| p.get("tok_s"))
            .and_then(|v| v.as_f64());
    }
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let to_gib = |v: Option<&Value>| v.and_then(|x| x.as_f64()).map(|x| x / GIB);
    let mut mem_used = to_gib(gpu.get("mem_used"));
    let mem_total = to_gib(gpu.get("mem_total"));
    // 集显 N1X 走 NVML 报 0：退回引擎自己的 vram_parts（同 WPF）
    if mem_used.map(|v| v < 0.1).unwrap_or(true) {
        if let Some(parts) = gpu.get("vram_parts") {
            let mut sum = 0.0f64;
            for k in ["experts", "kv", "other"] {
                if let Some(v) = parts.get(k).and_then(|v| v.as_f64()) {
                    sum += v;
                }
            }
            if sum > 0.0 {
                mem_used = Some(sum / GIB);
            }
        }
    }
    Some(json!({
        "state": state, "tok": tok, "pre": pre,
        "util": gpu.get("util").and_then(|v| v.as_f64()),
        "temp": gpu.get("temp").and_then(|v| v.as_f64()),
        "memUsed": mem_used, "memTotal": mem_total,
        "ramUsed": to_gib(m.get("hardware").and_then(|h| h.get("ram_used"))),
        "ramTotal": to_gib(m.get("hardware").and_then(|h| h.get("ram_total"))),
    }))
}

fn fmt_duration(start: SystemTime) -> String {
    let secs = start.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn state_label(s: &str) -> &'static str {
    match s {
        "running" => "运行中",
        "loading" => "正在加载模型",
        "starting" => "正在启动",
        "stopping" => "正在停止",
        "error" => "启动失败",
        _ => "已停止",
    }
}

fn live_label(s: &str) -> &'static str {
    match s {
        "generating" => "生成中",
        "reading" => "读取中",
        "loading" => "加载中",
        "unloaded" => "未加载",
        "asleep" => "休眠中",
        _ => "空闲",
    }
}

fn fmt_num(v: f64) -> String {
    format!("{:.1}", v)
}

fn fmt_metrics_line(m: &Value, live: &str) -> String {
    let mut parts = vec![live_label(live).to_string()];
    if let Some(t) = m.get("tok").and_then(|v| v.as_f64()) {
        parts.push(format!("解码 {} tok/s", fmt_num(t)));
    }
    if let Some(t) = m.get("pre").and_then(|v| v.as_f64()) {
        parts.push(format!("prefill {} tok/s", fmt_num(t)));
    }
    if let Some(u) = m.get("util").and_then(|v| v.as_f64()) {
        parts.push(format!("GPU {}%", u as i64));
    }
    if let Some(t) = m.get("temp").and_then(|v| v.as_f64()) {
        parts.push(format!("{}°C", t as i64));
    }
    let mu = m.get("memUsed").and_then(|v| v.as_f64());
    let mt = m.get("memTotal").and_then(|v| v.as_f64());
    if let (Some(u), Some(t)) = (mu, mt) {
        if t > 0.0 {
            parts.push(format!("显存 {:.0}/{:.0}G", u, t));
        }
    }
    parts.join("   ·   ")
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn toast(st: &St, text: &str, kind: &str) {
    *st.toast.lock().unwrap() = Some((text.to_string(), kind.to_string(), now_epoch() + 5.0));
    // 收进托盘时界面里的提示行看不见：ok/error 转系统通知（同 WPF 的气泡分支）
    let hidden = *st.hidden.lock().unwrap();
    if hidden && (kind == "ok" || kind == "error") {
        notify_now(st, text);
    }
}

fn notify_now(st: &St, text: &str) {
    let app = st.app.lock().unwrap().clone();
    if let Some(app) = app {
        let _ = app.notification().builder().title("Basalt 启动器").body(text).show();
    }
}

fn tray_color_hex(st: &St) -> String {
    let state = st.state.lock().unwrap().clone();
    let live = st.live_state.lock().unwrap().clone();
    let warn = *st.warn_active.lock().unwrap();
    let accent = st.accent.lock().unwrap().clone();
    match state.as_str() {
        "error" => "#FF6264".into(),
        "starting" | "loading" | "stopping" => "#FFCD3D".into(),
        "running" => {
            if warn {
                "#FF6264".into()
            } else {
                match live.as_str() {
                    "generating" => "#6CCB5F".into(),
                    "reading" | "loading" => "#FFCD3D".into(),
                    "unloaded" => "#9A9A9A".into(),
                    _ => accent,
                }
            }
        }
        _ => "#6E6E6E".into(),
    }
}

fn tray_number(st: &St) -> Option<String> {
    if *st.state.lock().unwrap() != "running" {
        return None;
    }
    let m = st.metrics.lock().unwrap().clone()?;
    let live = st.live_state.lock().unwrap().clone();
    if live == "reading" {
        if let Some(p) = m.get("pre").and_then(|v| v.as_f64()) {
            return Some(fmt_prefill_k(p));
        }
    }
    if let Some(t) = m.get("tok").and_then(|v| v.as_f64()) {
        return Some(format!("{}", t.round() as i64));
    }
    if let Some(p) = m.get("pre").and_then(|v| v.as_f64()) {
        return Some(fmt_prefill_k(p));
    }
    None
}

fn tray_icon_size() -> u32 {
    let s = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if s < 12 {
        16
    } else {
        s as u32
    }
}

fn update_tray_visual(st: &St) {
    let guard = st.tray.lock().unwrap();
    let Some(tb) = guard.as_ref() else { return };
    let hex = tray_color_hex(st);
    let num = tray_number(st);
    let key = format!("{}|{}", hex, num.clone().unwrap_or_default());
    if key == *st.tray_icon_key.lock().unwrap() {
        return;
    }
    *st.tray_icon_key.lock().unwrap() = key;
    let size = tray_icon_size();
    let rgba = render_tray_icon(&hex, num.as_deref(), size);
    let img = Image::new_owned(rgba, size, size);
    let _ = tb.icon.set_icon(Some(img));
    // 悬停文字 63 字符上限，从尾部（温度）往上丢（同 WPF）
    let state = st.state.lock().unwrap().clone();
    let mut parts = vec![format!("Basalt 启动器 · 服务{}", state_label(&state))];
    if let Some(m) = st.metrics.lock().unwrap().clone() {
        let live = st.live_state.lock().unwrap().clone();
        parts.push(live_label(&live).to_string());
        let mut rate = Vec::new();
        if let Some(t) = m.get("tok").and_then(|v| v.as_f64()) {
            rate.push(format!("D{}", fmt_num(t)));
        }
        if let Some(p) = m.get("pre").and_then(|v| v.as_f64()) {
            rate.push(format!("P{}", fmt_num(p)));
        }
        if !rate.is_empty() {
            parts.push(format!("{} tok/s", rate.join(" ")));
        }
        if let Some(u) = m.get("util").and_then(|v| v.as_f64()) {
            parts.push(format!("GPU {}%", u as i64));
        }
        if let (Some(u), Some(t)) = (
            m.get("memUsed").and_then(|v| v.as_f64()),
            m.get("memTotal").and_then(|v| v.as_f64()),
        ) {
            if t > 0.0 {
                parts.push(format!("显存 {:.0}/{:.0}G", u, t));
            }
        }
        if let Some(t) = m.get("temp").and_then(|v| v.as_f64()) {
            parts.push(format!("{}°C", t as i64));
        }
    }
    let mut tip = parts.join(" · ");
    if tip.chars().count() > 60 {
        tip = parts[..parts.len().saturating_sub(2).max(1)].join(" · ");
    }
    if tip.chars().count() > 60 {
        tip = "Basalt 启动器".into();
    }
    let _ = tb.icon.set_tooltip(Some(tip));
}

fn update_tray_menu(st: &St) {
    let state = st.state.lock().unwrap().clone();
    let guard = st.tray.lock().unwrap();
    let Some(tb) = guard.as_ref() else { return };
    let running = ["running", "loading", "starting", "error"].contains(&state.as_str());
    let stopped = state == "stopped" || state == "error";
    let _ = tb.mi_start.set_enabled(stopped);
    let _ = tb.mi_stop.set_enabled(running);
    let _ = tb.mi_open.set_enabled(state == "running");
}

// ------------------------------------------------------------ 开机自启 --

fn autostart_info(_st: &St, value_name: &str) -> Value {
    match reg_get_str(RUN_KEY, value_name) {
        Some(cmd) => {
            let target = extract_quoted_or_path(&cmd);
            let missing = !target.is_empty() && !Path::new(&target).exists();
            let no_flag = value_name == "BasaltLauncher" && !cmd.contains("-StartInTray");
            json!({ "on": true, "command": cmd, "missing": missing, "noFlag": no_flag })
        }
        None => json!({ "on": false, "command": "", "missing": false, "noFlag": false }),
    }
}

fn extract_quoted_or_path(s: &str) -> String {
    if let Some(q1) = s.find('"') {
        if let Some(q2) = s[q1 + 1..].find('"') {
            return s[q1 + 1..q1 + 1 + q2].to_string();
        }
    }
    s.split_whitespace()
        .find(|t| {
            let l = t.to_ascii_lowercase();
            l.ends_with(".exe") || l.ends_with(".vbs")
        })
        .unwrap_or("")
        .to_string()
}

// ---------------------------------------------------------- 监控面板 --

fn panel_hwnd() -> Option<HWND> {
    find_window(Some(PANEL_CLASS), None)
}

fn panel_processes() -> Vec<u32> {
    // 只在「找不到窗口」的兜底路径跑一次 powershell（同 WPF 的 Get-CimInstance）
    Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-CimInstance Win32_Process -Filter \"Name='pythonw.exe' OR Name='python.exe'\" | Where-Object { $_.CommandLine -like '*tray.py*' } | Select-Object -ExpandProperty ProcessId)",
        ])
        .quiet()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn show_monitor_panel(st: &St) -> bool {
    let mut h = panel_hwnd();
    if h.is_none() {
        let procs = panel_processes();
        if !procs.is_empty() {
            toast(
                st,
                &format!(
                    "监控面板进程还在（PID {}），但找不到它的窗口；在面板右键菜单里退出它再点这里。",
                    procs
                        .iter()
                        .map(|p| p.to_string())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                "warn",
            );
            return false;
        }
        let py = st.root.join("venv\\Scripts\\pythonw.exe");
        let entry = st.root.join("tray\\tray.py");
        if !entry.exists() {
            toast(
                st,
                &format!("没找到监控面板入口：{}", entry.display()),
                "warn",
            );
            return false;
        }
        let exe = if py.exists() {
            py.display().to_string()
        } else {
            "pythonw.exe".to_string()
        };
        let cmdline = format!("\"{}\" \"{}\" --no-tray", exe, entry.display());
        if spawn_tracked(&cmdline, Some(&st.root)).is_none() {
            toast(st, "监控面板启动失败", "error");
            return false;
        }
        std::thread::sleep(Duration::from_millis(900));
        h = panel_hwnd();
        if h.is_none() {
            return true;
        }
    }
    let h = h.unwrap();
    unsafe {
        if !IsWindowVisible(h).as_bool() {
            let _ = ShowWindow(h, SW_SHOW);
        }
        // 先抬进置顶带、再按偏好落层（同 WPF：直接 NOTOPMOST 对不置顶窗口无效）
        let mut topmost = true;
        if let Ok(raw) = fs::read_to_string(st.root.join("tray\\panel.pos")) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                if let Some(t) = v.get("topmost").and_then(|t| t.as_bool()) {
                    topmost = t;
                }
            }
        }
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
        let after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
        let _ = SetWindowPos(h, Some(after), 0, 0, 0, 0, flags);
        let _ = SetForegroundWindow(h);
    }
    true
}

fn panel_in_front(h: HWND) -> bool {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(h, &mut r) }.is_err() {
        return false;
    }
    let pt = POINT {
        x: (r.left + r.right) / 2,
        y: (r.top + r.bottom) / 2,
    };
    let top = unsafe { WindowFromPoint(pt) };
    top == h
}

fn toggle_monitor_panel(st: &St) {
    if let Some(h) = panel_hwnd() {
        if unsafe { IsWindowVisible(h) }.as_bool() && panel_in_front(h) {
            unsafe {
                let _ = ShowWindow(h, SW_HIDE);
            }
            return;
        }
    }
    show_monitor_panel(st);
}

// ------------------------------------------------------------- 服务控制 --

fn fmt_start_error(code: Option<u32>) -> String {
    match code {
        Some(1) => "启动失败：引擎、模型包或 Python 环境缺失（代码 1）".into(),
        Some(2) => "启动超时：15 分钟仍未就绪（代码 2）".into(),
        Some(3) => "引擎启动失败（代码 3）".into(),
        Some(c) => format!("启动失败（代码 {}）", c),
        None => "启动失败".into(),
    }
}

fn start_service(st: &St) {
    {
        let mut sp = st.start_proc.lock().unwrap();
        if let Some((h, _)) = sp.as_ref() {
            if proc_exited(*h).is_none() {
                return; // 已在启动
            }
            close_handle(*h);
            *sp = None;
        }
    }
    if !st.start_cmd.exists() {
        toast(st, &format!("找不到 {}", st.start_cmd.display()), "error");
        return;
    }
    let exe = cfg_get(st, "BASALT_EXE", "");
    if !exe.is_empty() && !Path::new(&exe).exists() {
        toast(st, "引擎未编译：请先运行 build.cmd", "error");
        return;
    }
    let model = cfg_get(st, "MODEL", "");
    if !model.is_empty() && !Path::new(&model).exists() {
        toast(st, "模型包缺失：见 bin\\fetch-pack.sh 与 logs\\fetch-status.txt", "error");
        return;
    }
    let py = cfg_get(st, "PYTHON", "");
    if !py.is_empty() && !Path::new(&py).exists() {
        toast(st, "Python 环境缺失：请重建 venv", "error");
        return;
    }
    *st.last_error.lock().unwrap() = String::new();
    let cmdline = format!("cmd.exe /C \"\"{}\" silent\"", st.start_cmd.display());
    match spawn_tracked(&cmdline, Some(&st.root)) {
        Some(tr) => {
            *st.start_proc.lock().unwrap() = Some(tr);
            *st.start_at.lock().unwrap() = Some(Instant::now());
            toast(st, "正在启动引擎…", "info");
        }
        None => {
            *st.last_error.lock().unwrap() = "无法启动引擎".into();
            toast(st, "无法启动引擎", "error");
        }
    }
}

fn stop_service(st: &St) {
    {
        let mut sp = st.stop_proc.lock().unwrap();
        if let Some((h, _)) = sp.as_ref() {
            if proc_exited(*h).is_none() {
                return; // 已在停止
            }
            close_handle(*h);
            *sp = None;
        }
    }
    if !st.stop_cmd.exists() {
        toast(st, &format!("找不到 {}", st.stop_cmd.display()), "error");
        return;
    }
    // 启动还没完就先掐掉启动链（连同子进程，同 WPF）
    let mut sp = st.start_proc.lock().unwrap();
    if let Some((h, pid)) = sp.take() {
        if proc_exited(h).is_none() {
            taskkill_tree(pid);
        }
        close_handle(h);
    }
    drop(sp);
    let cmdline = format!("cmd.exe /C \"\"{}\"", st.stop_cmd.display());
    match spawn_tracked(&cmdline, Some(&st.root)) {
        Some(tr) => {
            *st.stop_proc.lock().unwrap() = Some(tr);
            toast(st, "正在停止服务…", "info");
        }
        None => toast(st, "停止失败", "error"),
    }
}

fn reload_cfg(st: &St) {
    let cfg = read_basalt_config(&st.config_cmd);
    *st.cfg.lock().unwrap() = cfg;
}

// --------------------------------------------------------- UI 快照 --

fn build_ui_snapshot(st: &St) -> Value {
    let state = st.state.lock().unwrap().clone();
    let toast_v = st.toast.lock().unwrap().clone();
    let (hint, hint_c) = match toast_v.as_ref() {
        Some((text, kind, _)) => {
            let c = match kind.as_str() {
                "ok" => "#6CCB5F".to_string(),
                "error" => "#FF99A4".to_string(),
                "warn" => "#FCE100".to_string(),
                _ => "#C8C8C8".to_string(),
            };
            (text.clone(), c)
        }
        None => match state.as_str() {
            "running" => ("OpenAI 兼容接口已就绪，任意客户端可用".into(), "#9A9A9A".into()),
            "loading" => (
                "正在读取模型权重，首次加载约 2–4 分钟，请稍候".into(),
                "#9A9A9A".into(),
            ),
            "starting" => ("正在拉起引擎进程…".into(), "#9A9A9A".into()),
            "stopping" => ("正在停止引擎，释放显存…".into(), "#9A9A9A".into()),
            "error" => (st.last_error.lock().unwrap().clone(), "#FF99A4".into()),
            _ => (
                "点击「启动服务」加载模型；首次加载约 2–4 分钟".into(),
                "#9A9A9A".into(),
            ),
        },
    };
    let (status_icon, icon_color) = match state.as_str() {
        "running" => ("\u{E930}", "#6CCB5F"),
        "loading" | "starting" | "stopping" => ("\u{E895}", "accent"),
        "error" => ("\u{E783}", "#FF99A4"),
        _ => ("\u{E7E8}", "#9A9A9A"),
    };
    let spin = matches!(state.as_str(), "starting" | "loading" | "stopping");

    let pid = *st.snap_pid.lock().unwrap();
    let start_time = st.snap_start.lock().unwrap().clone();
    let uptime = match (start_time, state.as_str()) {
        (Some(t), s) if s == "running" || s == "loading" => {
            let prefix = if s == "loading" { "加载中" } else { "已运行" };
            format!("{} {}", prefix, fmt_duration(t))
        }
        _ => String::new(),
    };

    let ctx_label = cfg_get(st, "MAX_CONTEXT", "")
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .map(|n| {
            if n >= 1024 && n % 1024 == 0 {
                format!("{}K 上下文", n / 1024)
            } else {
                format!("{} 上下文", n)
            }
        })
        .unwrap_or_default();
    let (host, port) = endpoint(st);
    let mut meta = vec![format!("{}:{}", host, port)];
    if !ctx_label.is_empty() {
        meta.push(ctx_label);
    }
    if pid > 0 {
        meta.push(format!("PID {}", pid));
    }

    let metrics = st.metrics.lock().unwrap().clone();
    let live = st.live_state.lock().unwrap().clone();
    let metrics_line = match metrics.as_ref() {
        Some(m) => fmt_metrics_line(m, &live),
        None => String::new(),
    };

    let model_name = {
        let c = st.cfg.lock().unwrap();
        c.get("MODEL_NAME")
            .cloned()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "qwen4-35b-a3b".into())
    };

    let settings = st.settings.lock().unwrap().clone();
    let busy = state == "stopping";
    json!({
        "state": state,
        "stateLabel": state_label(&state),
        "statusIcon": status_icon,
        "iconColor": icon_color,
        "spin": spin,
        "uptime": uptime,
        "meta": meta.join("   ·   "),
        "metrics": metrics_line,
        "hint": hint,
        "hintColor": hint_c,
        "modelName": model_name,
        "selectedModel": *st.sel_model.lock().unwrap(),
        "canStart": (state == "stopped" || state == "error") && !busy,
        "canStop": matches!(state.as_str(), "running" | "loading" | "starting" | "error") && !busy,
        "autostart": autostart_info(st, "BasaltLocalAI"),
        "launcherAutostart": autostart_info(st, "BasaltLauncher"),
        "closeToTray": settings.get("closeToTray").and_then(|v| v.as_bool()).unwrap_or(true),
        "theme": *st.theme_choice.lock().unwrap(),
        "resolvedTheme": *st.resolved_theme.lock().unwrap(),
        "material": *st.material.lock().unwrap(),
        "accent": *st.accent.lock().unwrap(),
        "wallpaper": st.wallpaper.lock().unwrap().clone(),
        "engineVersion": *st.engine_version.lock().unwrap(),
    })
}

fn refresh_ui(st: &St) {
    *st.ui.lock().unwrap() = build_ui_snapshot(st);
}

// --------------------------------------------------------------- tick --

fn tick(st: &St) {
    get_service_snapshot(st);
    let health = *st.snap_health.lock().unwrap();
    let alive = *st.snap_alive.lock().unwrap();
    let pid = *st.snap_pid.lock().unwrap();

    // 启动包装进程收尾
    {
        let mut sp = st.start_proc.lock().unwrap();
        if let Some((h, _)) = sp.as_ref() {
            if let Some(code) = proc_exited(*h) {
                if !health && code != 0 {
                    *st.last_error.lock().unwrap() = fmt_start_error(Some(code));
                }
                close_handle(*h);
                *sp = None;
            }
        }
        // 包装进程还活着但引擎已经没了：别让界面一直转圈（同 WPF）
        if sp.is_some() {
            let elapsed = st
                .start_at
                .lock()
                .unwrap()
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            let stale = pid > 0 && !alive && !health;
            let nopid = pid == 0 && !health && elapsed > 120.0;
            if (stale && elapsed > 30.0) || nopid {
                if let Some((h, pid2)) = sp.take() {
                    taskkill_tree(pid2);
                    close_handle(h);
                }
                *st.last_error.lock().unwrap() = "引擎进程已退出，请查看引擎日志".into();
                toast(st, "引擎进程已退出，请查看引擎日志", "error");
            }
        }
    }
    // 停止包装进程收尾
    {
        let mut sp = st.stop_proc.lock().unwrap();
        if let Some((h, _)) = sp.as_ref() {
            if proc_exited(*h).is_some() {
                close_handle(*h);
                *sp = None;
                if alive || health {
                    toast(st, "停止未完成，请重试或查看日志", "error");
                } else {
                    toast(st, "服务已停止，显存已释放", "ok");
                }
            }
        }
    }
    if health {
        *st.last_error.lock().unwrap() = String::new();
    }

    let has_stop = st.stop_proc.lock().unwrap().is_some();
    let has_start = st.start_proc.lock().unwrap().is_some();
    let has_err = !st.last_error.lock().unwrap().is_empty();
    let new_state = if health {
        "running"
    } else if alive {
        "loading"
    } else if has_stop {
        "stopping"
    } else if has_start {
        "starting"
    } else if has_err {
        "error"
    } else {
        "stopped"
    };
    let prev = st.state.lock().unwrap().clone();
    if prev == "running" && new_state != "running" && !has_stop {
        toast(
            st,
            "服务不在运行了（不是在启动器里停的），看看引擎日志",
            "error",
        );
    }
    *st.prev_state.lock().unwrap() = prev;
    *st.state.lock().unwrap() = new_state.to_string();

    if *st.pending_start.lock().unwrap() && new_state == "stopped" {
        *st.pending_start.lock().unwrap() = false;
        start_service(st);
    }

    // metrics：约 3.6s 一次（tick 1.2s，同 WPF 节奏）
    let due = match *st.metrics_next.lock().unwrap() {
        Some(t) => t <= Instant::now(),
        None => true,
    };
    if due {
        *st.metrics_next.lock().unwrap() = Some(Instant::now() + Duration::from_millis(3600));
        match metrics_snapshot(st) {
            Some(m) => {
                *st.live_state.lock().unwrap() = m
                    .get("state")
                    .and_then(|s| s.as_str())
                    .unwrap_or("idle")
                    .to_string();
                *st.metrics.lock().unwrap() = Some(m.clone());
                // 告警阈值同 tray.py：温度 85°C / 显存 98.5% / 内存 95%，同键 15 分钟一次
                let mut items: Vec<(String, String)> = Vec::new();
                if new_state == "running" {
                    if let Some(t) = m.get("temp").and_then(|v| v.as_f64()) {
                        if t >= 85.0 {
                            items.push((
                                "temp".into(),
                                format!("GPU 温度 {}°C，快到限频了，注意进风和散热", t as i64),
                            ));
                        }
                    }
                    if let (Some(u), Some(t)) = (
                        m.get("memUsed").and_then(|v| v.as_f64()),
                        m.get("memTotal").and_then(|v| v.as_f64()),
                    ) {
                        if t > 0.0 && u / t >= 0.985 {
                            items.push((
                                "mem".into(),
                                "显存几乎占满（>98.5%），再大的上下文或并行可能顶不住".into(),
                            ));
                        }
                    }
                    if let (Some(u), Some(t)) = (
                        m.get("ramUsed").and_then(|v| v.as_f64()),
                        m.get("ramTotal").and_then(|v| v.as_f64()),
                    ) {
                        if t > 0.0 && u / t >= 0.95 {
                            items.push((
                                "ram".into(),
                                "系统内存占用超过 95%，Windows 已经开始吃紧".into(),
                            ));
                        }
                    }
                }
                *st.warn_active.lock().unwrap() = !items.is_empty();
                if !items.is_empty() {
                    let mut alerted = st.alerted.lock().unwrap();
                    for (key, text) in items {
                        let fire = match alerted.get(&key) {
                            Some(t) => t.elapsed() >= Duration::from_secs(900),
                            None => true,
                        };
                        if fire {
                            alerted.insert(key, Instant::now());
                            notify_now(st, &text);
                        }
                    }
                }
            }
            None => {
                if new_state != "running" {
                    // 服务不在（或刚停）就清空；running 时留着上次读数免得数字乱跳（同 WPF）
                    *st.metrics.lock().unwrap() = None;
                    *st.live_state.lock().unwrap() = String::new();
                    *st.warn_active.lock().unwrap() = false;
                }
            }
        }
    } else {
        *st.warn_active.lock().unwrap() = false;
    }

    update_tray_visual(st);
    update_tray_menu(st);

    // toast 过期
    if let Some((_, _, until)) = st.toast.lock().unwrap().as_ref() {
        if now_epoch() >= *until {
            *st.toast.lock().unwrap() = None;
        }
    }

    refresh_ui(st);
}

fn tick_loop(st: &St) {
    // 跟随系统主题：3.6s 一档读注册表（同 WPF，不挂 WndProc 钩子）
    if *st.theme_choice.lock().unwrap() == "system" {
        let light = reg_get_dword(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
            "AppsUseLightTheme",
        )
        .unwrap_or(0);
        let want = if light == 1 { "light" } else { "dark" };
        if *st.resolved_theme.lock().unwrap() != want {
            *st.resolved_theme.lock().unwrap() = want.into();
        }
    }
    // 第二实例（含 WPF 版）留下的「请显示」凭据
    if *st.hidden.lock().unwrap() {
        if let Ok(md) = fs::metadata(&st.show_request) {
            let stamp = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64().to_string())
                .unwrap_or_default();
            if !stamp.is_empty() && stamp != *st.show_request_tick.lock().unwrap() {
                *st.show_request_tick.lock().unwrap() = stamp;
                let _ = fs::remove_file(&st.show_request);
                show_main_window(st);
            }
        }
    }
    tick(st);
}

// ------------------------------------------------------------ 窗口/托盘 --

fn apply_material(st: &St) {
    let mat = st.material.lock().unwrap().clone();
    let win = match st
        .app
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|a| a.get_webview_window("main"))
    {
        Some(w) => w,
        None => return,
    };
    use tauri::utils::config::WindowEffectsConfig;
    use tauri::utils::WindowEffect;
    let effects: Option<WindowEffectsConfig> = match mat.as_str() {
        "mica" => Some(WindowEffectsConfig {
            effects: vec![WindowEffect::Mica],
            ..Default::default()
        }),
        "acrylic" => Some(WindowEffectsConfig {
            effects: vec![WindowEffect::Acrylic],
            ..Default::default()
        }),
        _ => None,
    };
    let _ = win.set_effects(effects);
}

fn ensure_tray(st: &St) {
    if st.tray.lock().unwrap().is_some() {
        return;
    }
    let Some(app) = st.app.lock().unwrap().as_ref().cloned() else {
        return;
    };
    let r = (|| -> tauri::Result<TrayBundle> {
        let show = MenuItem::with_id(&app, "show", "显示主窗口", true, None::<&str>)?;
        let sep1 = PredefinedMenuItem::separator(&app)?;
        let start = MenuItem::with_id(&app, "start", "启动服务", true, None::<&str>)?;
        let stop = MenuItem::with_id(&app, "stop", "停止服务", true, None::<&str>)?;
        let open = MenuItem::with_id(&app, "open", "打开网页", true, None::<&str>)?;
        let panel = MenuItem::with_id(&app, "panel", "显示 / 隐藏监控面板", true, None::<&str>)?;
        let sep2 = PredefinedMenuItem::separator(&app)?;
        let launcher_auto_on = autostart_info(st, "BasaltLauncher")
            .get("on")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let close_tray_on = st
            .settings
            .lock()
            .unwrap()
            .get("closeToTray")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let launcher_auto = CheckMenuItem::with_id(
            &app,
            "launcher_auto",
            "登录时启动（藏在托盘）",
            launcher_auto_on,
            true,
            None::<&str>,
        )?;
        let close_tray = CheckMenuItem::with_id(
            &app,
            "close_tray",
            "关闭时收进托盘",
            close_tray_on,
            true,
            None::<&str>,
        )?;
        let sep3 = PredefinedMenuItem::separator(&app)?;
        let quit = MenuItem::with_id(&app, "quit", "退出", true, None::<&str>)?;
        let items: Vec<&dyn IsMenuItem<tauri::Wry>> = vec![
            &show, &sep1, &start, &stop, &open, &panel, &sep2, &launcher_auto, &close_tray, &sep3,
            &quit,
        ];
        let menu = Menu::with_items(&app, &items)?;

        let size = tray_icon_size();
        let rgba = render_tray_icon(&st.accent.lock().unwrap().clone(), None, size);
        let icon_img = Image::new_owned(rgba, size, size);

        let icon = TrayIconBuilder::with_id("basalt-tray")
            .menu(&menu)
            .show_menu_on_left_click(false)
            .tooltip("Basalt 启动器")
            .icon(icon_img)
            .on_menu_event(move |tray, ev: MenuEvent| {
                let st = tray.app_handle().state::<StArc>();
                match ev.id().as_ref() {
                    "show" => show_main_window(&st),
                    "start" => {
                        start_service(&st);
                        if *st.hidden.lock().unwrap() {
                            notify_now(&st, "已请求启动引擎，加载约 2–4 分钟；托盘提示会跟着变。");
                        }
                    }
                    "stop" => {
                        stop_service(&st);
                        if *st.hidden.lock().unwrap() {
                            notify_now(&st, "已请求停止服务。");
                        }
                    }
                    "open" => open_web(&st),
                    "panel" => toggle_monitor_panel(&st),
                    "launcher_auto" => {
                        let on = autostart_info(&st, "BasaltLauncher")
                            .get("on")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        set_launcher_autostart_inner(&st, !on);
                        if let Some(g) = st.tray.lock().unwrap().as_ref() {
                            g.mi_launcher_auto.set_checked(!on).ok();
                        }
                    }
                    "close_tray" => {
                        let now = {
                            let mut s = st.settings.lock().unwrap();
                            let cur = s
                                .get("closeToTray")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true);
                            if let Some(obj) = s.as_object_mut() {
                                obj.insert("closeToTray".into(), json!(!cur));
                            }
                            let f = st.settings_file.clone();
                            save_settings(&f, &s.clone());
                            !cur
                        };
                        if let Some(g) = st.tray.lock().unwrap().as_ref() {
                            g.mi_close_tray.set_checked(now).ok();
                        }
                        refresh_ui(&st);
                    }
                    "quit" => {
                        *st.exit_requested.lock().unwrap() = true;
                        if let Some(a) = st.app.lock().unwrap().as_ref() {
                            a.exit(0);
                        }
                    }
                    _ => {}
                }
            })
            .on_tray_icon_event(move |tray, ev| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = ev
                {
                    // 两下左键在 400ms 内 = 双击 → 叫回主窗口；否则 260ms 后 = 叫出监控面板
                    let st = tray.app_handle().state::<StArc>();
                    let gen = {
                        let mut g = st.click_gen.lock().unwrap();
                        *g += 1;
                        *g
                    };
                    let now = Instant::now();
                    let is_double = {
                        let mut last = st.last_click.lock().unwrap();
                        let d = last.map(|t| now.duration_since(t) < Duration::from_millis(400)).unwrap_or(false);
                        *last = Some(now);
                        d
                    };
                    if is_double {
                        // 先叫窗口；先前挂起的单击定时器会因 gen 变化作废
                        *st.last_click.lock().unwrap() = None;
                        show_main_window(&st);
                        return;
                    }
                    let st2: StArc = st.inner().clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(260));
                        if *st2.click_gen.lock().unwrap() == gen {
                            show_monitor_panel(&st2);
                        }
                    });
                }
            })
            .build(&app)?;
        Ok(TrayBundle {
            icon,
            mi_start: start,
            mi_stop: stop,
            mi_open: open,
            mi_launcher_auto: launcher_auto,
            mi_close_tray: close_tray,
        })
    })();
    match r {
        Ok(bundle) => {
            *st.tray.lock().unwrap() = Some(bundle);
            update_tray_visual(st);
            update_tray_menu(st);
        }
        Err(_) => {
            // 托盘建不起来：✕ 就正常退出（同 WPF 兜底）
        }
    }
}

fn show_main_window(st: &St) {
    *st.hidden.lock().unwrap() = false;
    if let Some(app) = st.app.lock().unwrap().as_ref() {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.show();
            let _ = win.unminimize();
            let _ = win.set_focus();
        }
    }
    refresh_ui(st);
}

fn hide_to_tray(st: &St, quiet: bool) {
    if *st.hidden.lock().unwrap() {
        return;
    }
    ensure_tray(st);
    if st.tray.lock().unwrap().is_none() {
        return; // 托盘建不起来就别把窗口藏没了（✕ 已放行真退出）
    }
    if let Some(app) = st.app.lock().unwrap().as_ref() {
        if let Some(win) = app.get_webview_window("main") {
            let _ = win.hide();
        }
    }
    *st.hidden.lock().unwrap() = true;
    refresh_ui(st);
    if !quiet && !*st.tray_hint_shown.lock().unwrap() {
        *st.tray_hint_shown.lock().unwrap() = true;
        notify_now(
            st,
            "点 ✕ 不再退出程序：服务继续跑，启动器待在右下角托盘。\n单击托盘图标 = 叫出监控面板；双击 = 叫回窗口；右键 = 菜单（「退出」才关程序）。",
        );
    }
}

fn open_web(st: &St) {
    if !*st.snap_health.lock().unwrap() {
        toast(st, "服务尚未就绪，请先启动服务", "warn");
        return;
    }
    let (host, port) = endpoint(st);
    let host = if host == "0.0.0.0" { "127.0.0.1".to_string() } else { host };
    let url = format!("http://{}:{}", host, port);
    let _ = spawn_hidden_cmdline(&format!("cmd.exe /C start \"\" \"{}\"", url), None);
}

fn open_log(st: &St) {
    let log = cfg_get(st, "LOG", "");
    if !log.is_empty() && Path::new(&log).exists() {
        let _ = spawn_hidden_cmdline(&format!("notepad.exe \"{}\"", log), None);
    } else {
        let dir = st.root.join("logs");
        if dir.exists() {
            let _ = spawn_hidden_cmdline(&format!("explorer.exe \"{}\"", dir.display()), None);
        } else {
            toast(st, "日志目录不存在", "warn");
        }
    }
}

fn open_config(st: &St) {
    let _ = spawn_hidden_cmdline(&format!("notepad.exe \"{}\"", st.config_cmd.display()), None);
}

fn set_launcher_autostart_inner(st: &St, enable: bool) {
    if enable {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let value = format!("\"{}\" -StartInTray", exe);
        if reg_set_str(RUN_KEY, "BasaltLauncher", &value).is_ok() {
            toast(st, "已开启：登录后启动器收在托盘里（只挂图标，不加载模型）", "ok");
        } else {
            toast(st, "设置失败：写注册表没成功", "error");
        }
    } else {
        reg_del_value(RUN_KEY, "BasaltLauncher");
        toast(st, "已关闭启动器开机自启（当前窗口和服务都不受影响）", "ok");
    }
    refresh_ui(st);
}

// ------------------------------------------------------------- IPC 命令 --

#[tauri::command]
fn refresh(st: State<StArc>) -> Value {
    st.ui.lock().unwrap().clone()
}

#[tauri::command]
fn start_service_cmd(st: State<StArc>) {
    start_service(&st);
    refresh_ui(&st);
}

#[tauri::command]
fn stop_service_cmd(st: State<StArc>) {
    stop_service(&st);
    refresh_ui(&st);
}

#[tauri::command]
fn set_model(st: State<StArc>, selection: String) {
    if selection != "qwen4" && selection != "flash-next" {
        return;
    }
    *st.sel_model.lock().unwrap() = selection.clone();
    let _ = fs::write(st.root.join("bin\\model-select.txt"), &selection); // ASCII 无换行（同 WPF）
    reload_cfg(&st);
    let model_name = {
        let c = st.cfg.lock().unwrap();
        c.get("MODEL_NAME").cloned().unwrap_or_else(|| selection.clone())
    };
    let state = st.state.lock().unwrap().clone();
    if ["running", "loading", "starting"].contains(&state.as_str()) {
        *st.pending_start.lock().unwrap() = true;
        stop_service(&st);
        toast(
            &st,
            &format!("已切换到 {}，正在重启服务…", model_name),
            "info",
        );
    } else {
        toast(
            &st,
            &format!("已选择 {}，点击启动服务生效", model_name),
            "info",
        );
    }
    refresh_ui(&st);
}

#[tauri::command]
fn open_web_cmd(st: State<StArc>) {
    open_web(&st);
}
#[tauri::command]
fn open_log_cmd(st: State<StArc>) {
    open_log(&st);
}
#[tauri::command]
fn open_config_cmd(st: State<StArc>) {
    open_config(&st);
}

#[tauri::command]
fn toggle_panel_cmd(st: State<StArc>) {
    toggle_monitor_panel(&st);
}

#[tauri::command]
fn set_autostart(st: State<StArc>, enable: bool) {
    if enable {
        let boot = st.root.join("bin\\boot.vbs");
        if !boot.exists() {
            toast(&st, "缺少 bin\\boot.vbs，无法注册自启动", "error");
            refresh_ui(&st);
            return;
        }
        let value = format!("wscript.exe \"{}\"", boot.display());
        if reg_set_str(RUN_KEY, "BasaltLocalAI", &value).is_ok() {
            toast(&st, "已开启：登录 Windows 后自动加载服务", "ok");
        } else {
            toast(&st, "设置失败：写注册表没成功", "error");
        }
    } else {
        reg_del_value(RUN_KEY, "BasaltLocalAI");
        toast(&st, "已关闭开机自启动（当前服务不受影响）", "ok");
    }
    refresh_ui(&st);
}

#[tauri::command]
fn set_launcher_autostart(st: State<StArc>, enable: bool) {
    set_launcher_autostart_inner(&st, enable);
    if let Some(g) = st.tray.lock().unwrap().as_ref() {
        g.mi_launcher_auto.set_checked(enable).ok();
    }
}

#[tauri::command]
fn set_pref(st: State<StArc>, key: String, value: Value) {
    match key.as_str() {
        "closeToTray" => {
            let mut s = st.settings.lock().unwrap();
            if let Some(obj) = s.as_object_mut() {
                obj.insert("closeToTray".into(), value.clone());
            }
            let f = st.settings_file.clone();
            save_settings(&f, &s.clone());
            if let Some(g) = st.tray.lock().unwrap().as_ref() {
                g.mi_close_tray
                    .set_checked(value.as_bool().unwrap_or(true))
                    .ok();
            }
        }
        "theme" => {
            let v = value.as_str().unwrap_or("system").to_string();
            if ["dark", "light", "system"].contains(&v.as_str()) {
                let light = reg_get_dword(
                    "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
                    "AppsUseLightTheme",
                )
                .unwrap_or(0);
                *st.resolved_theme.lock().unwrap() = match v.as_str() {
                    "dark" => "dark",
                    "light" => "light",
                    _ if light == 1 => "light",
                    _ => "dark",
                }
                .to_string();
                *st.theme_choice.lock().unwrap() = v.clone();
                let mut s = st.settings.lock().unwrap();
                if let Some(obj) = s.as_object_mut() {
                    obj.insert("theme".into(), json!(v));
                }
                let f = st.settings_file.clone();
                save_settings(&f, &s.clone());
            }
        }
        "material" => {
            let v = value.as_str().unwrap_or("mica").to_string();
            let stored = match v.as_str() {
                "translucent" => "acrylic".to_string(), // 旧值映射
                "opaque" | "mica" | "acrylic" | "wallpaper" => v.clone(),
                _ => String::new(),
            };
            if !stored.is_empty() {
                *st.material.lock().unwrap() = stored.clone();
                let mut s = st.settings.lock().unwrap();
                if let Some(obj) = s.as_object_mut() {
                    obj.insert("material".into(), json!(&stored));
                }
                let f = st.settings_file.clone();
                save_settings(&f, &s.clone());
                apply_material(&st);
                if stored == "wallpaper" {
                    let mut tried = st.wallpaper_tried.lock().unwrap();
                    if !*tried {
                        *tried = true;
                        let url = wallpaper_data_url();
                        *st.wallpaper.lock().unwrap() = url;
                    }
                }
            }
        }
        _ => {}
    }
    refresh_ui(&st);
}

#[tauri::command]
fn win_minimize(app: AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.minimize();
    }
}

#[tauri::command]
fn win_close(st: State<StArc>) {
    let close_to_tray = st
        .settings
        .lock()
        .unwrap()
        .get("closeToTray")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if close_to_tray {
        hide_to_tray(&st, false);
    } else {
        *st.exit_requested.lock().unwrap() = true;
        if let Some(a) = st.app.lock().unwrap().as_ref() {
            a.exit(0);
        }
    }
}

// ------------------------------------------------------------------ main --

// 互斥体归属探针：句柄还能等到什么结果（超时=活实例真持有）
fn wait_code(h: &HANDLE) -> WAIT_EVENT {
    if h.0.is_null() {
        return WAIT_ABANDONED;
    }
    unsafe { WaitForSingleObject(*h, 0) }
}

// 崩溃追踪：panic hook 落地 %TEMP%，排查闪退用（正常运行不写）
fn boot_log(msg: &str) {
    let dir = std::env::temp_dir().join("basalt-tauri-boot.log");
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&dir)
    {
        use std::io::Write;
        let _ = writeln!(f, "{:.3} {}", now_epoch(), msg);
    }
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        boot_log(&format!("PANIC: {}", info));
    }));
    // 根目录：-Root > BASALT_ROOT > exe 上一级（同 WPF）
    let args: Vec<String> = std::env::args().collect();
    let mut root: Option<PathBuf> = None;
    if let Some(pos) = args
        .iter()
        .position(|a| a.eq_ignore_ascii_case("-root") || a.eq_ignore_ascii_case("--root"))
    {
        if let Some(v) = args.get(pos + 1) {
            root = Some(PathBuf::from(v));
        }
    }
    if root.is_none() {
        root = std::env::var_os("BASALT_ROOT").map(PathBuf::from);
    }
    let start_in_tray = args
        .iter()
        .any(|a| a.eq_ignore_ascii_case("-StartInTray"));
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    if root.is_none() {
        let guess = exe_dir.parent().unwrap_or(Path::new("."));
        if guess.join("bin\\config.cmd").is_file() {
            root = Some(guess.to_path_buf());
        } else if exe_dir.join("bin\\config.cmd").is_file() {
            root = Some(exe_dir.clone());
        }
    }
    let root_ok = root.as_ref().map(|r| r.join("bin\\config.cmd").is_file());
    if !root_ok.unwrap_or(false) {
        let detail = format!(
            "没有找到 Basalt 配置：\n{}\n\n请把 launcher 目录放进 Basalt 根目录，\n或用 -Root 参数指定根目录（也可以先设置 BASALT_ROOT 环境变量）。",
            root.map(|r| r.display().to_string())
                .unwrap_or_else(|| exe_dir.display().to_string())
        );
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(wide(&detail).as_ptr()),
                w!("Basalt 启动器"),
                MB_OK | MB_ICONERROR,
            );
        }
        std::process::exit(1);
    }
    let root = root.unwrap();

    // 通知身份：HKCU 注册 AUMID 的 DisplayName/IconUri + 进程 AUMID
    // （WPF 版踩过的坑：不注册则 Win11 通知抬头乱码且无图标）
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(PCWSTR(wide(AUMID).as_ptr())) };
    let _ = reg_set_str(
        &format!("Software\\Classes\\AppUserModelId\\{}", AUMID),
        "DisplayName",
        "Basalt 启动器",
    );
    for png in [exe_dir.join("launcher.png"), exe_dir.join("..\\launcher\\launcher.png")] {
        if png.exists() {
            if let Ok(abs) = png.canonicalize() {
                let _ = reg_set_str(
                    &format!("Software\\Classes\\AppUserModelId\\{}", AUMID),
                    "IconUri",
                    &abs.display().to_string(),
                );
            }
            break;
        }
    }

    // 单实例：与 WPF 版共用 Local\BasaltLauncher（谁先起来谁赢）。
    // 只看 ERROR_ALREADY_EXISTS 会被“句柄泄漏”骗死：持有者线程早已退出，
    // 但可继承句柄被服务启动链的后代进程复制走了 → 对象永远“存在”。
    // 用 WaitForSingleObject(0) 判归属：WAIT_TIMEOUT=活实例真持有（二实例）；
    // WAIT_ABANDONED/WAIT_OBJECT_0=原主已死或无人持有 → 接管（本进程保持所有权）。
    let mutex_h =
        unsafe { CreateMutexW(None, true.into(), PCWSTR(wide(MUTEX_NAME).as_ptr())) }
            .unwrap_or(HANDLE::default());
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already && wait_code(&mutex_h) == WAIT_TIMEOUT {
        if start_in_tray {
            std::process::exit(0); // 登录自启撞上已跑实例：安静退出（同 WPF）
        }
        if let Some(h) = find_window(None, Some(WINDOW_TITLE)) {
            if unsafe { IsWindowVisible(h) }.as_bool() {
                unsafe {
                    let _ = ShowWindow(h, SW_RESTORE);
                    let _ = SetForegroundWindow(h);
                }
            } else {
                // 窗口收在托盘：留「请显示」凭据，由在跑的实例轮询显示（跨 WPF/Tauri 通用）
                let appdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
                let req = PathBuf::from(appdata).join("BasaltLauncher\\show.request");
                let _ = fs::create_dir_all(req.parent().unwrap());
                let _ = fs::write(&req, now_epoch().to_string());
            }
        }
        std::process::exit(0);
    }
    let _mutex = mutex_h; // 句柄保活到进程退出（所有权随进程释放）

    let appdata = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    let settings_file = PathBuf::from(&appdata).join("BasaltLauncher\\settings.json");
    let show_request = PathBuf::from(&appdata).join("BasaltLauncher\\show.request");
    let settings = load_settings(&settings_file);

    let theme_choice = settings
        .get("theme")
        .and_then(|v| v.as_str())
        .filter(|v| ["dark", "light", "system"].contains(v))
        .unwrap_or("system")
        .to_string();
    let material = settings
        .get("material")
        .and_then(|v| v.as_str())
        .map(|v| match v {
            "translucent" => "acrylic".to_string(), // 旧值映射（Tauri 有真亚克力）
            "opaque" | "mica" | "acrylic" | "wallpaper" => v.to_string(),
            _ => "mica".to_string(),
        })
        .unwrap_or_else(|| "mica".to_string());
    let resolved_theme = match theme_choice.as_str() {
        "dark" => "dark",
        "light" => "light",
        _ => {
            if reg_get_dword(
                "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
                "AppsUseLightTheme",
            )
            .unwrap_or(0)
                == 1
            {
                "light"
            } else {
                "dark"
            }
        }
    }
    .to_string();

    let cfg = read_basalt_config(&root.join("bin\\config.cmd"));
    let sel_model = cfg
        .get("MODEL_SELECT")
        .cloned()
        .filter(|v| v == "qwen4" || v == "flash-next")
        .or_else(|| {
            fs::read_to_string(root.join("bin\\model-select.txt"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| s == "qwen4" || s == "flash-next")
        })
        .unwrap_or_else(|| "qwen4".to_string());

    let st = Arc::new(St {
        root: root.clone(),
        start_cmd: root.join("start.cmd"),
        stop_cmd: root.join("stop.cmd"),
        config_cmd: root.join("bin\\config.cmd"),
        settings_file,
        show_request,
        cfg: Mutex::new(cfg),
        settings: Mutex::new(settings),
        ui: Mutex::new(json!({})),
        sel_model: Mutex::new(sel_model),
        state: Mutex::new("stopped".into()),
        prev_state: Mutex::new("".into()),
        last_error: Mutex::new(String::new()),
        toast: Mutex::new(None),
        start_proc: Mutex::new(None),
        stop_proc: Mutex::new(None),
        start_at: Mutex::new(None),
        pending_start: Mutex::new(false),
        metrics: Mutex::new(None),
        live_state: Mutex::new(String::new()),
        warn_active: Mutex::new(false),
        alerted: Mutex::new(HashMap::new()),
        metrics_next: Mutex::new(None),
        snap_health: Mutex::new(false),
        snap_pid: Mutex::new(0),
        snap_alive: Mutex::new(false),
        snap_start: Mutex::new(None),
        tray: Mutex::new(None),
        tray_icon_key: Mutex::new(String::new()),
        hidden: Mutex::new(false),
        exit_requested: Mutex::new(false),
        tray_hint_shown: Mutex::new(false),
        show_request_tick: Mutex::new(String::new()),
        app: Mutex::new(None),
        theme_choice: Mutex::new(theme_choice),
        material: Mutex::new(material),
        resolved_theme: Mutex::new(resolved_theme),
        accent: Mutex::new(accent_color()),
        wallpaper: Mutex::new(None),
        wallpaper_tried: Mutex::new(false),
        engine_version: Mutex::new(String::new()),
        click_gen: Mutex::new(0),
        last_click: Mutex::new(None),
    });

    if *st.material.lock().unwrap() == "wallpaper" {
        *st.wallpaper_tried.lock().unwrap() = true;
        *st.wallpaper.lock().unwrap() = wallpaper_data_url();
    }

    // 页脚引擎版本：后台一次 PowerShell，读不到退 0.4.1（同 WPF）
    {
        let st2 = st.clone();
        std::thread::spawn(move || {
            let exe = {
                let c = st2.cfg.lock().unwrap();
                c.get("BASALT_EXE").cloned().unwrap_or_default()
            };
            let mut ver = String::new();
            if !exe.is_empty() && Path::new(&exe).exists() {
                if let Ok(out) = Command::new("powershell.exe")
                    .args([
                        "-NoProfile",
                        "-Command",
                        &format!("(Get-Item -LiteralPath '{}').VersionInfo.FileVersion", exe),
                    ])
                    .quiet()
                {
                    ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
                }
            }
            if ver.is_empty() {
                ver = "0.4.1".into();
            }
            *st2.engine_version.lock().unwrap() = ver;
            refresh_ui(&st2);
        });
    }

    let st_setup = st.clone();
    // ✕ / Alt+F4：收托盘 or 真退；注销/关机（SM_SHUTTINGDOWN）必须放行
    let st_win = st.clone();
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .manage(st.clone())
        .on_window_event(move |window, event| {
            if window.label() != "main" {
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                if *st_win.exit_requested.lock().unwrap() {
                    return; // 托盘「退出」：放行
                }
                if unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) } != 0 {
                    *st_win.exit_requested.lock().unwrap() = true;
                    return; // 关机/注销：放行，别卡 Windows
                }
                let close_to_tray = st_win
                    .settings
                    .lock()
                    .unwrap()
                    .get("closeToTray")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if close_to_tray {
                    api.prevent_close();
                    hide_to_tray(&st_win, false);
                } else {
                    *st_win.exit_requested.lock().unwrap() = true;
                    if let Some(a) = st_win.app.lock().unwrap().as_ref() {
                        a.exit(0);
                    }
                }
            }
        })
        .setup(move |app| {
            let handle = app.handle().clone();
            *st_setup.app.lock().unwrap() = Some(handle.clone());
            apply_material(&st_setup);
            // 页面缩放钉死 1.0：WebView2 会把 Ctrl+滚轮的 zoom 持久化进用户数据目录，
            // 一旦漂到 150%，CSS 测量与窗口尺寸不再 1:1，autoResize 永远裁掉底部
            if let Some(w) = handle.get_webview_window("main") {
                let _ = w.set_zoom(1.0);
            }

            // -StartInTray：窗口一帧都不露面，直接挂托盘；否则显示
            if start_in_tray {
                *st_setup.hidden.lock().unwrap() = true;
                ensure_tray(&st_setup);
                if st_setup.tray.lock().unwrap().is_none() {
                    *st_setup.hidden.lock().unwrap() = false;
                    if let Some(w) = handle.get_webview_window("main") {
                        let _ = w.show();
                    }
                } else {
                    let shown = {
                        let s = st_setup.settings.lock().unwrap();
                        s.get("startTrayHintShown")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false)
                    };
                    if !shown {
                        let mut s = st_setup.settings.lock().unwrap();
                        if let Some(obj) = s.as_object_mut() {
                            obj.insert("startTrayHintShown".into(), json!(true));
                        }
                        let f = st_setup.settings_file.clone();
                        save_settings(&f, &s.clone());
                        drop(s);
                        notify_now(
                            &st_setup,
                            "窗口收在右下角托盘：双击 = 叫回启动器，单击 = 监控面板，右键 = 菜单。\n模型由「服务开机自启动」那条加载，这句提示只弹一次。",
                        );
                    }
                }
            } else if let Some(w) = handle.get_webview_window("main") {
                let _ = w.show();
                let _ = w.set_focus();
            }

            // 1.2s tick（同 WPF DispatcherTimer）：状态机 + 托盘 + show.request
            let st3 = st_setup.clone();
            std::thread::spawn(move || loop {
                tick_loop(&st3);
                std::thread::sleep(Duration::from_millis(1200));
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            refresh,
            start_service_cmd,
            stop_service_cmd,
            set_model,
            open_web_cmd,
            open_log_cmd,
            open_config_cmd,
            toggle_panel_cmd,
            set_autostart,
            set_launcher_autostart,
            set_pref,
            win_minimize,
            win_close
        ])
        .build(tauri::generate_context!())
        .expect("启动 Tauri 失败");

    let st4 = st.clone();
    app.run(move |_app, event| {
        if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
            // 窗口被意外关掉但没点「退出」→ 保住托盘进程；托盘退出/系统关机放行
            if code.is_none() && !*st4.exit_requested.lock().unwrap() {
                api.prevent_exit();
            }
        }
    });
}
