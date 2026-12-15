// Basalt 启动器 — 纯 Rust / Slint 1.19 重写
// ---------------------------------------------------------------------------
// 功能对齐 Tauri 版（业务逻辑逐段搬运，前端从 WebView2 换成 Slint 原生渲染）：
//   - 启停服务（start.cmd silent / stop.cmd，启动链可被掐掉）
//   - 状态机 running/loading/starting/stopping/error/stopped（1.2s tick 线程）
//   - /health + logs\serve.pid + /metrics（3.6s）：tok/s、prefill、GPU、温度、显存
//   - 模型下拉（bin\model-select.txt + 运行中自动 stop→start）
//   - 自绘 Win32 托盘（tray.rs）：状态着色 + 整幅数字，单击=面板、双击=窗口
//   - 监控面板 tray\tray.py（--no-tray）收放（按类名 BasaltTrayPanel 找窗口）
//   - 两条开机自启（BasaltLocalAI / BasaltLauncher）
//   - 单实例：与 WPF/Tauri 版共用 Local\BasaltLauncher 互斥体和 show.request
//   - 主题（深/浅/跟随系统）+ 材质（实色/Mica/亚克力/壁纸取色）——Mica/亚克力
//     直接 DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE)，Slint 自绘其余
//   - 告警（温度 85°C / 显存 98.5% / 内存 95%，同键 15 分钟去重）走系统通知
// 线程模型：worker 线程跑 tick_loop 写 st.ui 快照；UI 线程 1200ms 把快照推进
// Slint global；150ms 控制定时器消费托盘线程置的 pending_show/exit 并找 HWND。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod tray;

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, VecModel, Weak};

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, FILETIME, HANDLE, HWND, LPARAM, POINT, RECT,
    WAIT_ABANDONED, WAIT_EVENT, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    CreateMutexW, CreateProcessW, GetCurrentThreadId, GetExitCodeProcess, GetProcessTimes,
    OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, CREATE_NO_WINDOW,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows::UI::ViewManagement::{UIColorType, UISettings};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, FindWindowW, GetCursorPos, GetSystemMetrics, GetWindowTextW, GetWindowRect,
    HICON, ICON_BIG, ICON_SMALL, IsWindowVisible, MessageBoxW, SendMessageW, SetForegroundWindow,
    SetWindowPos, ShowWindow, SystemParametersInfoW, WindowFromPoint, HWND_NOTOPMOST, HWND_TOP,
    HWND_TOPMOST, MB_ICONERROR, MB_OK, SM_CXSMICON, SM_SHUTTINGDOWN, SPI_GETDESKWALLPAPER, SW_HIDE,
    SW_MINIMIZE, SW_RESTORE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_SETICON,
};

slint::include_modules!();

const AUMID: &str = "Yimuer.Basalt.Launcher";
const MUTEX_NAME: &str = "Local\\BasaltLauncher"; // 与 WPF/Tauri 版共用 = 三版互斥
const WINDOW_TITLE: &str = "Basalt 启动器";
const PANEL_CLASS: &str = "BasaltTrayPanel";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const STILL_ACTIVE: u32 = 259;
const EPOCH_1601_TO_1970: u64 = 116_444_7360_0000_000; // 100ns 单位
pub(crate) const MSG_META_MAX: usize = 60;

pub(crate) static ST: OnceLock<Arc<St>> = OnceLock::new();
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

fn main_hwnd() -> Option<HWND> {
    let v = MAIN_HWND.load(Ordering::SeqCst);
    if v == 0 {
        None
    } else {
        Some(HWND(v as *mut c_void))
    }
}

// ---- 标题栏手动拖拽 ----
// 不用 WindowMoveArea / winit drag_window：它们最终走 WM_NCLBUTTONDOWN + HTCAPTION，
// 由 DefWindowProc 进入「模态移动循环」。该循环一旦丢失鼠标抬起（WM_LBUTTONUP）或
// 捕获被打断，整个 UI 线程就卡在那个嵌套消息循环里——表现为所有按钮点了没反应、
// 标题栏出现 (未响应)、原生标题栏重新冒出来（WM_NCCALCSIZE 不再被处理）。
// 改为：Slint TouchArea 只负责「按下」→ drag_start 记录光标-窗口偏移并置位 DRAGGING；
// 一个独立工作线程轮询光标位置 + SetWindowPos 移动窗口；GetAsyncKeyState 检测到左键
// 松开即停。全程不进入任何 DefWindowProc 模态循环，UI 线程永远可响应。
static DRAGGING: AtomicBool = AtomicBool::new(false);
static DRAG_OFF_X: AtomicI32 = AtomicI32::new(0);
static DRAG_OFF_Y: AtomicI32 = AtomicI32::new(0);

fn drag_start() {
    let Some(h) = main_hwnd() else { return };
    let mut cur = POINT::default();
    if unsafe { GetCursorPos(&mut cur) }.is_err() {
        return;
    }
    let mut wr = RECT::default();
    if unsafe { GetWindowRect(h, &mut wr) }.is_err() {
        return;
    }
    DRAG_OFF_X.store(cur.x - wr.left, Ordering::SeqCst);
    DRAG_OFF_Y.store(cur.y - wr.top, Ordering::SeqCst);
    DRAGGING.store(true, Ordering::SeqCst);
}

fn drag_loop() {
    loop {
        if DRAGGING.load(Ordering::SeqCst) {
            // 左键还按着吗？松开即结束拖拽（不依赖鼠标消息送达，杜绝丢消息卡死）
            let down = (unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16) & 0x8000 != 0;
            if !down {
                DRAGGING.store(false, Ordering::SeqCst);
                continue;
            }
            if let Some(h) = main_hwnd() {
                let mut cur = POINT::default();
                if unsafe { GetCursorPos(&mut cur) }.is_ok() {
                    let x = cur.x - DRAG_OFF_X.load(Ordering::SeqCst);
                    let y = cur.y - DRAG_OFF_Y.load(Ordering::SeqCst);
                    let _ = unsafe {
                        SetWindowPos(
                            h,
                            Some(HWND_TOP),
                            x,
                            y,
                            0,
                            0,
                            SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOSIZE,
                        )
                    };
                }
            }
        }
        std::thread::sleep(Duration::from_millis(8));
    }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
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
    let (h, pid) = spawn_tracked(cmdline, cwd)?;
    close_handle(h);
    Some(pid)
}

fn proc_exited(handle: isize) -> Option<u32> {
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
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? };
    let mut name_buf = [0u16; 520];
    let mut size = name_buf.len() as u32;
    let name_ok = unsafe {
        QueryFullProcessImageNameW(h, Default::default(), PWSTR(name_buf.as_mut_ptr()), &mut size)
    };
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
    sock.read_to_end(&mut raw).ok()?;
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
                    && key
                        .chars()
                        .next()
                        .map(|c| c.is_ascii_alphabetic() || c == '_')
                        .unwrap_or(false)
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
            continue;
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
    // Engine selection lives beside model-select.txt. config.cmd reads it at
    // run time; the parser cannot evaluate the "if" that validates it, so read
    // the chosen profile here as well and merge it over the default call.
    if let Some(sel) = path
        .parent()
        .map(|d| d.join("engine-select.txt"))
        .filter(|f| f.exists())
        .and_then(|f| fs::read_to_string(f).ok())
    {
        let sel = sel.trim().to_ascii_lowercase();
        if sel == "basalt" || sel == "emerald" {
            map.insert("ENGINE_SELECT".into(), sel.clone());
            let engine_cmd = path
                .parent()
                .and_then(|p| p.parent())
                .map(|r| r.join("bin\\engines").join(format!("{}.cmd", sel)));
            if let Some(engine_cmd) = engine_cmd.filter(|p| p.is_file()) {
                if let Ok(bytes) = fs::read(&engine_cmd) {
                    if bytes.len() <= 1_000_000 {
                        let text = String::from_utf8_lossy(&bytes).to_string();
                        let _ = parse_set_lines(&text, &mut map);
                    }
                }
            }
        }
    }
    expand_map_pass(&mut map);
    map.entry("ENGINE_NAME".to_string())
        .or_insert_with(|| "Basalt".to_string());
    map.entry("BASALT_ROOT".to_string())
        .or_insert_with(|| {
            path.parent()
                .and_then(|p| p.parent())
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        });
    map
}

fn engine_version_of(root: &Path, exe: &str) -> String {
    if exe.is_empty() || !Path::new(exe).exists() {
        return String::new();
    }
    let mut cmd = Command::new(exe);
    cmd.arg("--version");
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(dir) = Path::new(exe).parent() {
        paths.push(dir.to_path_buf());
    }
    paths.push(root.join("cuda\\bin"));
    paths.push(root.join("cuda\\bin\\arm64"));
    if let Some(old) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&old));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
    match cmd.quiet() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .trim()
            .trim_start_matches('v')
            .to_string(),
        _ => String::new(),
    }
}

fn engine_label(name: &str, build: &str, version: &str) -> String {
    let name = if name.trim().is_empty() {
        "Basalt"
    } else {
        name.trim()
    };
    if !build.trim().is_empty() {
        format!("{} {}", name, build.trim())
    } else if !version.trim().is_empty() {
        format!("{} v{}", name, version.trim())
    } else {
        name.to_string()
    }
}

fn refresh_engine_version(st: &St) {
    let exe = cfg_get(st, "BASALT_EXE", "");
    let ver = engine_version_of(&st.root, &exe);
    *st.engine_version.lock().unwrap() = ver;
    refresh_ui(st);
}

// ------------------------------------------------------------------- 设置 --

fn load_settings(file: &Path) -> Value {
    fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}))
}

pub(crate) fn save_settings(file: &Path, data: &Value) {
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_vec(data) {
        let _ = fs::write(file, s);
    }
}

// ------------------------------------------------------------- 壁纸取色 --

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

/// 壁纸 → 88×54 中心裁剪缩放 → (w, h, RGBA 字节)。
/// 存像素而非 slint::Image：St 跨线程共享，slint::Image 非 Send。
fn wallpaper_image() -> Option<(u32, u32, Vec<u8>)> {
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
    Some((tw, th, small.into_raw())) // RGBA
}

// ---------------------------------------------------------------- 托盘图标 --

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

pub(crate) fn render_tray_icon(hex: &str, num: Option<&str>, size: u32) -> Vec<u8> {
    let h = hex.trim_start_matches('#');
    let (r, g, b) = (
        u8::from_str_radix(&h[0..2], 16).unwrap_or(0x6E),
        u8::from_str_radix(&h[2..4], 16).unwrap_or(0x6E),
        u8::from_str_radix(&h[4..6], 16).unwrap_or(0x6E),
    );
    let s = size as i32;
    let pad = (s / 24).max(1);
    let rad = (s / 5).max(2);
    let mut px = vec![0u8; (s * s * 4) as usize];
    let (x0, y0, x1, y1) = (pad, pad, s - pad, s - pad);
    // 边框收薄：给数字留出足够的「边框内圈」，3 位数才不顶穿边框
    let bw = ((s - 2 * pad) as f32 / 24.0).max(1.0);
    for yy in 0..s {
        for xx in 0..s {
            let cx = (xx as f32 + 0.5).clamp(x0 as f32 + rad as f32, x1 as f32 - rad as f32);
            let cy = (yy as f32 + 0.5).clamp(y0 as f32 + rad as f32, y1 as f32 - rad as f32);
            let dx = xx as f32 + 0.5 - cx;
            let dy = yy as f32 + 0.5 - cy;
            if dx * dx + dy * dy > (rad as f32) * (rad as f32) {
                continue;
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
        let mut glyphs: Vec<[u8; 7]> = txt.chars().filter_map(glyph).collect();
        if glyphs.len() == txt.chars().count() && !glyphs.is_empty() {
            // 数字要放进「边框内圈」：inner = 整边 - 2*pad - 2*bw。
            // 旧版 cell/居中按含边框的整块 (s-2*pad-1) 算且整数截断——3 位数顶穿/贴住
            // 边框、居中差 ~1px。改为按内圈算 + 四舍五入居中 + 超宽截断。
            let inner = ((s - 2 * pad) as f32) - 2.0 * bw;
            let n_max = ((inner + 1.0) / 6.0).max(1.0) as i32;
            if (glyphs.len() as i32) > n_max {
                glyphs.truncate(n_max as usize);
            }
            let n = glyphs.len() as i32;
            let cell = (inner / (n as f32 * 6.0 - 1.0))
                .min((inner - 1.0) / 7.0)
                .max(1.0) as i32;
            let gw = n * (cell * 5) + (n - 1) * cell;
            let gh = cell * 7;
            let base = (pad as f32) + bw; // 内圈左上角
            let ox = (base + (inner - gw as f32) / 2.0).round() as i32;
            let oy = (base + (inner - gh as f32) / 2.0).round() as i32;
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
    // 仍底对齐同一基线）。与 Tauri / WPF 版同一套几何。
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

pub(crate) fn fmt_prefill_k(v: f64) -> String {
    if v >= 1000.0 {
        // 托盘读数限 ≤3 字符（"2k" 而非 "2.1k"），否则 4 字符在 24px 图标里放不下
        format!("{}k", (v / 1000.0).round() as i64)
    } else {
        format!("{}", v.round() as i64)
    }
}

// ------------------------------------------------------------------ 状态 --

pub(crate) struct St {
    root: PathBuf,
    start_cmd: PathBuf,
    stop_cmd: PathBuf,
    config_cmd: PathBuf,
    settings_file: PathBuf,
    show_request: PathBuf,
    cfg: Mutex<HashMap<String, String>>,
    pub settings: Mutex<Value>,
    ui: Mutex<Value>,
    sel_model: Mutex<String>,
    pub state: Mutex<String>,
    prev_state: Mutex<String>,
    last_error: Mutex<String>,
    toast: Mutex<Option<(String, String, f64)>>,
    start_proc: Mutex<Option<(isize, u32)>>,
    stop_proc: Mutex<Option<(isize, u32)>>,
    start_at: Mutex<Option<Instant>>,
    pending_start: Mutex<bool>,
    pub metrics: Mutex<Option<Value>>,
    pub live_state: Mutex<String>,
    warn_active: Mutex<bool>,
    alerted: Mutex<HashMap<String, Instant>>,
    metrics_next: Mutex<Option<Instant>>,
    snap_health: Mutex<bool>,
    snap_pid: Mutex<u32>,
    snap_alive: Mutex<bool>,
    snap_start: Mutex<Option<SystemTime>>,
    pub tray_icon_key: Mutex<String>,
    pub hidden: Mutex<bool>,
    pub exit_requested: Mutex<bool>,
    tray_hint_shown: Mutex<bool>,
    show_request_tick: Mutex<String>,
    pub theme_choice: Mutex<String>,
    pub material: Mutex<String>,
    pub resolved_theme: Mutex<String>,
    pub accent: Mutex<String>,
    wallpaper_tried: Mutex<bool>,
    wallpaper_ok: Mutex<bool>,
    pub wallpaper_img: Mutex<Option<(u32, u32, Vec<u8>)>>,
    pub engine_version: Mutex<String>,
    // UI 线程控制通道（托盘线程置标志，UI 150ms 定时器消费）
    pub pending_show: Mutex<bool>,
    pub pending_exit: Mutex<bool>,
}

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

pub(crate) fn state_label(s: &str) -> &'static str {
    match s {
        "running" => "运行中",
        "loading" => "正在加载模型",
        "starting" => "正在启动",
        "stopping" => "正在停止",
        "error" => "启动失败",
        _ => "已停止",
    }
}

pub(crate) fn live_label(s: &str) -> &'static str {
    match s {
        "generating" => "生成中",
        "reading" => "读取中",
        "loading" => "加载中",
        "unloaded" => "未加载",
        "asleep" => "休眠中",
        _ => "空闲",
    }
}

pub(crate) fn fmt_num(v: f64) -> String {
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
    parts.join(" · ")
}

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn toast(st: &St, text: &str, kind: &str) {
    *st.toast.lock().unwrap() = Some((text.to_string(), kind.to_string(), now_epoch() + 5.0));
    let hidden = *st.hidden.lock().unwrap();
    if hidden && (kind == "ok" || kind == "error") {
        notify_now(st, text);
    }
}

pub(crate) fn notify_now(_st: &St, text: &str) {
    // AUMID 已在进程级注册；抬头/图标走 HKCU 的 AppUserModelId 键
    let _ = notify_rust::Notification::new()
        .summary("Basalt 启动器")
        .body(text)
        .show();
}

pub(crate) fn tray_color_hex(st: &St) -> String {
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

pub(crate) fn tray_number(st: &St) -> Option<String> {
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

pub(crate) fn tray_icon_size() -> u32 {
    let s = unsafe { GetSystemMetrics(SM_CXSMICON) };
    if s < 12 {
        16
    } else {
        s as u32
    }
}

// ------------------------------------------------------------ 开机自启 --

pub(crate) fn autostart_info(_st: &St, value_name: &str) -> Value {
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

pub(crate) fn show_monitor_panel(st: &St) -> bool {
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
            toast(st, &format!("没找到监控面板入口：{}", entry.display()), "warn");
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

pub(crate) fn toggle_monitor_panel(st: &St) {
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

pub(crate) fn start_service(st: &St) {
    {
        let mut sp = st.start_proc.lock().unwrap();
        if let Some((h, _)) = sp.as_ref() {
            if proc_exited(*h).is_none() {
                return;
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

pub(crate) fn stop_service(st: &St) {
    {
        let mut sp = st.stop_proc.lock().unwrap();
        if let Some((h, _)) = sp.as_ref() {
            if proc_exited(*h).is_none() {
                return;
            }
            close_handle(*h);
            *sp = None;
        }
    }
    if !st.stop_cmd.exists() {
        toast(st, &format!("找不到 {}", st.stop_cmd.display()), "error");
        return;
    }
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

    let engine_id = cfg_get(st, "ENGINE_SELECT", "basalt");
    let engine_name = cfg_get(st, "ENGINE_NAME", "Basalt");
    let engine_build = cfg_get(st, "ENGINE_BUILD", "");
    let settings = st.settings.lock().unwrap().clone();
    let busy = state == "stopping";
    json!({
        "state": state,
        "stateLabel": state_label(&state),
        "statusIcon": status_icon,
        "iconColor": icon_color,
        "uptime": uptime,
        "meta": meta.join(" · "),
        "metrics": metrics_line,
        "hint": hint,
        "hintColor": hint_c,
        "modelName": model_name,
        "selectedModel": *st.sel_model.lock().unwrap(),
        "selectedEngine": engine_id,
        "engineName": engine_name,
        "engineBuild": engine_build,
        "canStart": (state == "stopped" || state == "error") && !busy,
        "canStop": matches!(state.as_str(), "running" | "loading" | "starting" | "error") && !busy,
        "autostart": autostart_info(st, "BasaltLocalAI"),
        "launcherAutostart": autostart_info(st, "BasaltLauncher"),
        "closeToTray": settings.get("closeToTray").and_then(|v| v.as_bool()).unwrap_or(true),
        "theme": *st.theme_choice.lock().unwrap(),
        "resolvedTheme": *st.resolved_theme.lock().unwrap(),
        "material": *st.material.lock().unwrap(),
        "accent": *st.accent.lock().unwrap(),
        "wallpaper": *st.wallpaper_ok.lock().unwrap(),
        "engineVersion": *st.engine_version.lock().unwrap(),
    })
}

pub(crate) fn refresh_ui(st: &St) {
    *st.ui.lock().unwrap() = build_ui_snapshot(st);
}

// --------------------------------------------------------------- tick --

fn tick(st: &St) {
    get_service_snapshot(st);
    let health = *st.snap_health.lock().unwrap();
    let alive = *st.snap_alive.lock().unwrap();
    let pid = *st.snap_pid.lock().unwrap();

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
                    *st.metrics.lock().unwrap() = None;
                    *st.live_state.lock().unwrap() = String::new();
                    *st.warn_active.lock().unwrap() = false;
                }
            }
        }
    } else {
        *st.warn_active.lock().unwrap() = false;
    }

    tray::refresh_visual();

    // 过期清理：if-let 的 scrutinee 守卫会活到块尾（借用 until 需要），
    // 块内再 lock 同一把 toast 锁 = 同线程重入死锁（std Mutex 不可重入）。
    // 2026-12-08「点主题切深色整个 UI 卡死」根因：toast 过期后 tick 工作线程
    // 在这里抱着 toast 锁自死锁，UI 线程 build_ui_snapshot 锁同一把 → 全卡。
    // 改成「块内只判断、出块再清」。
    let toast_expired = {
        let t = st.toast.lock().unwrap();
        match t.as_ref() {
            Some((_, _, until)) => now_epoch() >= *until,
            None => false,
        }
    };
    if toast_expired {
        *st.toast.lock().unwrap() = None;
    }

    refresh_ui(st);
}

fn tick_loop(st: &St) {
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
                *st.pending_show.lock().unwrap() = true;
            }
        }
    }
    tick(st);
}

// ------------------------------------------------------------ 窗口/材质 --

// 材质/主题变更检测键，避免每次 tick 重设 DWM 属性导致 Mica 重绘闪烁
static LAST_MAT_KEY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);

fn apply_material() {
    let Some(st) = ST.get() else { return };
    let mat = st.material.lock().unwrap().clone();
    let dark = *st.resolved_theme.lock().unwrap() != "light";
    let key: usize = match mat.as_str() {
        "mica" => 1,
        "acrylic" => 2,
        "wallpaper" => 3,
        _ => 0,
    } | ((dark as usize) << 4);
    if LAST_MAT_KEY.load(Ordering::SeqCst) == key {
        return;
    }
    let Some(hwnd) = main_hwnd() else { return };
    LAST_MAT_KEY.store(key, Ordering::SeqCst);
    // DWMWA_SYSTEMBACKDROP_TYPE=38：1=None 2=Mica 3=Acrylic
    let v: u32 = match mat.as_str() {
        "mica" => 2,
        "acrylic" => 3,
        _ => 1,
    };
    // 关键：深色主题要设 DWMWA_USE_IMMERSIVE_DARK_MODE=20，否则 Win11 按系统
    // 浅色给窗口上浅 Mica 底，深色白字贴浅底完全不可读（应用深浅色独立于系统时）
    let use_dark: i32 = if dark { 1 } else { 0 };
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &v as *const u32 as *const c_void,
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &use_dark as *const i32 as *const c_void,
            4,
        );
    }
}

/// 窗口外观一次性设置：DWM 圆角 + 任务栏/Alt-Tab 图标（WM_SETICON）。
/// 控制定时器认领主 HWND 时调用一次。图标源 launcher.png（exe 目录或上级
/// launcher\），缺失则退化为状态色托盘图，保证任务栏永远有图标。
fn setup_window_chrome(hwnd: HWND) {
    // 圆角：DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND（显式锁定 Win11 圆角）
    unsafe {
        let v: i32 = DWMWCP_ROUND.0;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &v as *const i32 as *const c_void,
            4,
        );
    }
    // 图标：launcher.png → 64×64 → HICON，WM_SETICON 小/大两档
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_default();
    let mut hicon: Option<HICON> = None;
    for png in [exe_dir.join("launcher.png"), exe_dir.join("..\\launcher\\launcher.png")] {
        if png.is_file() {
            if let Ok(img) = image::open(&png) {
                let scaled =
                    image::imageops::resize(&img, 64, 64, image::imageops::FilterType::Lanczos3);
                hicon = tray::make_icon(&scaled.into_raw(), 64);
            }
            if hicon.is_some() {
                break;
            }
        }
    }
    if hicon.is_none() {
        let accent = ST
            .get()
            .map(|st| st.accent.lock().unwrap().clone())
            .unwrap_or_else(|| "#0078D4".to_string());
        let rgba = render_tray_icon(&accent, None, 64);
        hicon = tray::make_icon(&rgba, 64);
    }
    if let Some(h) = hicon {
        unsafe {
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(h.0 as isize)),
            );
            let _ = SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(h.0 as isize)),
            );
        }
        boot_log("CHROME: 圆角 + WM_SETICON 已应用");
    } else {
        boot_log("CHROME: 图标构建失败（圆角仍已设置）");
    }
}

fn show_main_window(st: &St, weak: &Weak<MainWindow>) {
    *st.hidden.lock().unwrap() = false;
    if let Some(ui) = weak.upgrade() {
        let _ = ui.window().show();
    }
    if let Some(h) = main_hwnd() {
        unsafe {
            // Slint show() 之后再补一次 RESTORE：从最小化状态叫回时需要
            let _ = ShowWindow(h, SW_RESTORE);
            let _ = SetForegroundWindow(h);
        }
    }
    refresh_ui(st);
}

fn hide_to_tray(st: &St, weak: &Weak<MainWindow>, quiet: bool) {
    if *st.hidden.lock().unwrap() {
        return;
    }
    if tray::alive().is_none() {
        boot_log("HIDE: 托盘不在，拒绝隐藏（否则会丢窗口）");
        return; // 托盘没起来就别把窗口藏没了
    }
    *st.hidden.lock().unwrap() = true;
    if let Some(ui) = weak.upgrade() {
        let _ = ui.window().hide();
    }
    refresh_ui(st);
    if !quiet && !*st.tray_hint_shown.lock().unwrap() {
        *st.tray_hint_shown.lock().unwrap() = true;
        notify_now(
            st,
            "点 ✕ 不再退出程序：服务继续跑，启动器待在右下角托盘。\n单击托盘图标 = 叫出监控面板；双击 = 叫回窗口；右键 = 菜单（「退出」才关程序）。",
        );
    }
}

pub(crate) fn open_web(st: &St) {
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

pub(crate) fn set_launcher_autostart_inner(st: &St, enable: bool) {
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

fn set_autostart(st: &St, enable: bool) {
    if enable {
        let boot = st.root.join("bin\\boot.vbs");
        if !boot.exists() {
            toast(st, "缺少 bin\\boot.vbs，无法注册自启动", "error");
            refresh_ui(st);
            return;
        }
        let value = format!("wscript.exe \"{}\"", boot.display());
        if reg_set_str(RUN_KEY, "BasaltLocalAI", &value).is_ok() {
            toast(st, "已开启：登录 Windows 后自动加载服务", "ok");
        } else {
            toast(st, "设置失败：写注册表没成功", "error");
        }
    } else {
        reg_del_value(RUN_KEY, "BasaltLocalAI");
        toast(st, "已关闭开机自启动（当前服务不受影响）", "ok");
    }
    refresh_ui(st);
}

fn set_model(st: &St, selection: &str) {
    if selection != "qwen4" && selection != "flash-next" {
        return;
    }
    if selection == "flash-next" && cfg_get(st, "ENGINE_SELECT", "basalt") == "emerald" {
        toast(st, "Emerald 只支持 Qwen4 破甲包；先切回 Basalt 引擎", "warn");
        return;
    }
    *st.sel_model.lock().unwrap() = selection.to_string();
    let _ = fs::write(st.root.join("bin\\model-select.txt"), selection);
    reload_cfg(st);
    refresh_engine_version(st);
    let model_name = {
        let c = st.cfg.lock().unwrap();
        c.get("MODEL_NAME").cloned().unwrap_or_else(|| selection.to_string())
    };
    let state = st.state.lock().unwrap().clone();
    if ["running", "loading", "starting"].contains(&state.as_str()) {
        *st.pending_start.lock().unwrap() = true;
        stop_service(st);
        toast(st, &format!("已切换到 {}，正在重启服务…", model_name), "info");
    } else {
        toast(st, &format!("已选择 {}，点击启动服务生效", model_name), "info");
    }
    refresh_ui(st);
}

fn set_engine(st: &St, selection: &str) {
    if selection != "basalt" && selection != "emerald" {
        return;
    }
    if cfg_get(st, "ENGINE_SELECT", "basalt") == selection {
        return;
    }
    if selection == "emerald" {
        if *st.sel_model.lock().unwrap() == "flash-next" {
            toast(st, "Emerald 只支持 Qwen4 破甲包；先把模型切到 Qwen4", "warn");
            return;
        }
        if !st.root.join("emerald-0.5.68\\bin\\basalt.exe").exists() {
            toast(st, "Emerald 未安装：emerald-0.5.68\\bin\\basalt.exe", "error");
            return;
        }
    }
    if fs::write(st.root.join("bin\\engine-select.txt"), selection).is_err() {
        toast(st, "写入引擎选择失败，检查 Program Files 权限", "error");
        return;
    }
    reload_cfg(st);
    refresh_engine_version(st);
    let engine = engine_label(
        &cfg_get(st, "ENGINE_NAME", "Basalt"),
        &cfg_get(st, "ENGINE_BUILD", ""),
        &st.engine_version.lock().unwrap().clone(),
    );
    let state = st.state.lock().unwrap().clone();
    if ["running", "loading", "starting"].contains(&state.as_str()) {
        *st.pending_start.lock().unwrap() = true;
        stop_service(st);
        toast(st, &format!("已切换到 {}，正在重启服务…", engine), "info");
    } else {
        toast(st, &format!("已切换到 {}，点击启动服务生效", engine), "info");
    }
    refresh_ui(st);
}

fn set_theme(st: &St, v: &str) {
    if !["dark", "light", "system"].contains(&v) {
        return;
    }
    let light = reg_get_dword(
        "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize",
        "AppsUseLightTheme",
    )
    .unwrap_or(0);
    *st.resolved_theme.lock().unwrap() = match v {
        "dark" => "dark",
        "light" => "light",
        _ if light == 1 => "light",
        _ => "dark",
    }
    .to_string();
    *st.theme_choice.lock().unwrap() = v.to_string();
    {
        // settings 锁限定在块内：refresh_ui → build_ui_snapshot 会再次锁 settings，
        // 同线程重入即死锁（std Mutex 不可重入）——「主题/材质按钮点了没反应 + (未响应)」
        // 的根因就是这里跨 refresh_ui 持锁。save_settings 在锁内先落盘，再出块刷新 UI。
        let mut s = st.settings.lock().unwrap();
        if let Some(obj) = s.as_object_mut() {
            obj.insert("theme".into(), json!(v));
        }
        let f = st.settings_file.clone();
        save_settings(&f, &s.clone());
    }
    refresh_ui(st);
}

fn set_material_pref(st: &St, v: &str) {
    let stored = match v {
        "translucent" => "acrylic".to_string(),
        "opaque" | "mica" | "acrylic" | "wallpaper" => v.to_string(),
        _ => String::new(),
    };
    if stored.is_empty() {
        return;
    }
    *st.material.lock().unwrap() = stored.clone();
    {
        // 同 set_theme：settings 锁限定块内，避免 refresh_ui → build_ui_snapshot 重入死锁
        let mut s = st.settings.lock().unwrap();
        if let Some(obj) = s.as_object_mut() {
            obj.insert("material".into(), json!(&stored));
        }
        let f = st.settings_file.clone();
        save_settings(&f, &s.clone());
    }
    if stored == "wallpaper" {
        let mut tried = st.wallpaper_tried.lock().unwrap();
        if !*tried {
            *tried = true;
            let img = wallpaper_image();
            *st.wallpaper_ok.lock().unwrap() = img.is_some();
            *st.wallpaper_img.lock().unwrap() = img;
        }
    }
    apply_material();
    refresh_ui(st);
}

fn request_close(st: &St, weak: &Weak<MainWindow>) -> bool {
    // true = 收进托盘；false = 真退出（调用方负责 quit_event_loop）
    if unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) } != 0 {
        *st.exit_requested.lock().unwrap() = true;
        return false;
    }
    let close_to_tray = st
        .settings
        .lock()
        .unwrap()
        .get("closeToTray")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    if close_to_tray {
        boot_log("CLOSE: closeToTray → hide_to_tray");
        hide_to_tray(st, weak, false);
        true
    } else {
        boot_log("CLOSE: closeToTray=false → 真退出");
        *st.exit_requested.lock().unwrap() = true;
        false
    }
}

// ------------------------------------------------------------ 快照 → Slint --

fn hex_rgb(h: &str) -> (u8, u8, u8) {
    let s = h.trim_start_matches('#');
    if s.len() < 6 {
        return (0x00, 0x78, 0xD4);
    }
    (
        u8::from_str_radix(&s[0..2], 16).unwrap_or(0),
        u8::from_str_radix(&s[2..4], 16).unwrap_or(0x78),
        u8::from_str_radix(&s[4..6], 16).unwrap_or(0xD4),
    )
}
fn mix(c: (u8, u8, u8), target: u8, t: f64) -> (u8, u8, u8) {
    (
        (c.0 as f64 + (target as f64 - c.0 as f64) * t).round() as u8,
        (c.1 as f64 + (target as f64 - c.1 as f64) * t).round() as u8,
        (c.2 as f64 + (target as f64 - c.2 as f64) * t).round() as u8,
    )
}
fn col(c: (u8, u8, u8)) -> slint::Color {
    slint::Color::from_argb_u8(255, c.0, c.1, c.2)
}

fn badge_text(on: bool, missing: bool, no_flag: bool) -> &'static str {
    if !on {
        "已关闭"
    } else if missing {
        "已开启 · 目标缺失"
    } else if no_flag {
        "已开启 · 会弹窗"
    } else {
        "已开启"
    }
}
fn badge_kind(on: bool, missing: bool, no_flag: bool) -> i32 {
    if !on {
        0
    } else if missing {
        2
    } else if no_flag {
        3
    } else {
        1
    }
}

fn push_ui(weak: &Weak<MainWindow>, st: &Arc<St>) {
    let Some(ui) = weak.upgrade() else { return };
    let u = st.ui.lock().unwrap().clone();
    if u.get("state").is_none() {
        return;
    }
    let g = ui.global::<UI>();
    let s = |k: &str| u.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let b = |k: &str| u.get(k).and_then(|v| v.as_bool()).unwrap_or(false);

    let accent = hex_rgb(&s("accent"));
    let dark = u
        .get("resolvedTheme")
        .and_then(|v| v.as_str())
        .map(|v| v != "light")
        .unwrap_or(true);
    g.set_accent(col(accent));
    g.set_accent_h(col(mix(accent, 255, 0.14)));
    g.set_accent_p(col(mix(accent, 0, 0.18)));
    let lum = (0.299 * accent.0 as f64 + 0.587 * accent.1 as f64 + 0.114 * accent.2 as f64) / 255.0;
    g.set_on_accent(if lum > 0.6 {
        slint::Color::from_argb_u8(255, 0, 0, 0)
    } else {
        slint::Color::from_argb_u8(255, 255, 255, 255)
    });
    g.set_accent_text(col(if dark {
        mix(accent, 255, 0.45)
    } else {
        mix(accent, 0, 0.25)
    }));

    g.set_theme_choice(SharedString::from(s("theme")));
    g.set_system_light(!dark);
    g.set_material(SharedString::from(s("material")));

    let mn = s("modelName");
    let engine = engine_label(&s("engineName"), &s("engineBuild"), &s("engineVersion"));
    g.set_subtitle(SharedString::from(format!(
        "{} · 模型 {} · OpenAI 兼容接口",
        engine,
        if mn.is_empty() { "—".to_string() } else { mn }
    )));
    g.set_status_icon(SharedString::from(s("statusIcon")));
    let icon_color = s("iconColor");
    g.set_icon_color(if icon_color == "accent" {
        col(accent)
    } else {
        col(hex_rgb(&icon_color))
    });
    g.set_state_label(SharedString::from(s("stateLabel")));
    g.set_uptime(SharedString::from(s("uptime")));
    let meta = s("meta");
    g.set_meta(SharedString::from(if meta.is_empty() { "—".to_string() } else { meta }));
    let metrics = s("metrics");
    g.set_metrics(SharedString::from(metrics.clone()));
    g.set_metrics_on(!metrics.is_empty());
    g.set_hint(SharedString::from(s("hint")));
    g.set_hint_color(col(hex_rgb(&s("hintColor"))));

    g.set_can_start(b("canStart"));
    g.set_can_stop(b("canStop"));
    g.set_model_index(if s("selectedModel") == "flash-next" { 1 } else { 0 });
    g.set_engine_index(if s("selectedEngine") == "emerald" { 1 } else { 0 });

    let auto = u.get("autostart").cloned().unwrap_or(json!({}));
    let a_on = auto.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
    let a_miss = auto.get("missing").and_then(|v| v.as_bool()).unwrap_or(false);
    g.set_autostart_on(a_on);
    g.set_autostart_badge(SharedString::from(badge_text(a_on, a_miss, false)));
    g.set_autostart_kind(badge_kind(a_on, a_miss, false));
    let la = u.get("launcherAutostart").cloned().unwrap_or(json!({}));
    let l_on = la.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
    let l_miss = la.get("missing").and_then(|v| v.as_bool()).unwrap_or(false);
    let l_noflag = la.get("noFlag").and_then(|v| v.as_bool()).unwrap_or(false);
    g.set_launcher_autostart_on(l_on);
    g.set_launcher_badge(SharedString::from(badge_text(l_on, l_miss, l_noflag)));
    g.set_launcher_kind(badge_kind(l_on, l_miss, l_noflag));

    let mat = s("material");
    let wp_ok = b("wallpaper");
    g.set_mat_hint(SharedString::from(match mat.as_str() {
        "wallpaper" if wp_ok => "壁纸调色 + 强调色（仿 Mica 观感）",
        "wallpaper" => "没读到桌面壁纸，先按实色显示",
        "mica" => "系统 Mica（Win11 真材质）",
        "acrylic" => "系统亚克力，能看穿到桌面",
        _ => "实色卡片，最省电",
    }));
    if mat == "wallpaper" {
        match st.wallpaper_img.lock().unwrap().clone() {
            Some((w, h, px)) => {
                let buf =
                    slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&px, w, h);
                g.set_wallpaper_img(slint::Image::from_rgba8(buf));
            }
            None => g.set_wallpaper_img(slint::Image::default()),
        }
    }

    g.set_close_hint(SharedString::from(if b("closeToTray") {
        // U+2715「✕」软件渲染无字形 → 用 × （U+00D7）
        "点 × 收进系统托盘，服务继续运行；托盘右键「退出」才关程序"
    } else {
        "关闭窗口不会停止服务"
    }));
    let label = engine_label(&s("engineName"), &s("engineBuild"), &s("engineVersion"));
    g.set_footer(SharedString::from(format!("{} · Launcher Rust 3.0", label)));
}

// ------------------------------------------------------------- 找自己的 HWND --

unsafe extern "system" fn enum_cb(h: HWND, l: LPARAM) -> windows::core::BOOL {
    let buf = &mut *(l.0 as *mut Vec<HWND>);
    let mut text = [0u16; 128];
    let n = GetWindowTextW(h, &mut text) as usize;
    let s = String::from_utf16_lossy(&text[..n.min(128)]);
    if s == WINDOW_TITLE {
        buf.push(h);
    }
    true.into()
}

fn find_main_hwnd() -> Option<HWND> {
    let mut hits: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumThreadWindows(
            GetCurrentThreadId(),
            Some(enum_cb),
            LPARAM(&mut hits as *mut Vec<HWND> as isize),
        );
    }
    hits.into_iter().next()
}

// ------------------------------------------------------------------ 启动 --

pub(crate) fn boot_log(msg: &str) {
    let dir = std::env::temp_dir().join("basalt-rust-boot.log");
    if let Ok(mut f) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&dir)
    {
        let _ = writeln!(f, "{:.3} {}", now_epoch(), msg);
    }
}

// 互斥体归属探针
fn wait_code(h: &HANDLE) -> WAIT_EVENT {
    if h.0.is_null() {
        return WAIT_ABANDONED;
    }
    unsafe { WaitForSingleObject(*h, 0) }
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        boot_log(&format!("PANIC: {}", info));
    }));
    // 进程级 DPI 感知先于一切（托盘 SM_CXSMICON / Slint 缩放都吃这个）
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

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
    let start_in_tray = args.iter().any(|a| a.eq_ignore_ascii_case("-StartInTray"));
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

    // 单实例（WaitForSingleObject 归属判定，防句柄泄漏假阳性）
    let mutex_h =
        unsafe { CreateMutexW(None, true.into(), PCWSTR(wide(MUTEX_NAME).as_ptr())) }
            .unwrap_or(HANDLE::default());
    let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if already && wait_code(&mutex_h) == WAIT_TIMEOUT {
        if start_in_tray {
            std::process::exit(0);
        }
        if let Some(h) = find_window(None, Some(WINDOW_TITLE)) {
            if unsafe { IsWindowVisible(h) }.as_bool() {
                unsafe {
                    let _ = ShowWindow(h, SW_RESTORE);
                    let _ = SetForegroundWindow(h);
                }
            } else {
                let appdata = std::env::var("LOCALAPPDATA").unwrap_or_default();
                let req = PathBuf::from(appdata).join("BasaltLauncher\\show.request");
                let _ = fs::create_dir_all(req.parent().unwrap());
                let _ = fs::write(&req, now_epoch().to_string());
            }
        }
        std::process::exit(0);
    }
    let _mutex = mutex_h;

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
            "translucent" => "acrylic".to_string(),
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
        tray_icon_key: Mutex::new(String::new()),
        hidden: Mutex::new(false),
        exit_requested: Mutex::new(false),
        tray_hint_shown: Mutex::new(false),
        show_request_tick: Mutex::new(String::new()),
        theme_choice: Mutex::new(theme_choice),
        material: Mutex::new(material),
        resolved_theme: Mutex::new(resolved_theme),
        accent: Mutex::new(accent_color()),
        wallpaper_tried: Mutex::new(false),
        wallpaper_ok: Mutex::new(false),
        wallpaper_img: Mutex::new(None),
        engine_version: Mutex::new(String::new()),
        pending_show: Mutex::new(false),
        pending_exit: Mutex::new(false),
    });
    let _ = ST.set(st.clone());

    if *st.material.lock().unwrap() == "wallpaper" {
        *st.wallpaper_tried.lock().unwrap() = true;
        let img = wallpaper_image();
        *st.wallpaper_ok.lock().unwrap() = img.is_some();
        *st.wallpaper_img.lock().unwrap() = img;
    }

    {
        let st2 = st.clone();
        std::thread::spawn(move || refresh_engine_version(&st2));
    }

    // ---- Slint 窗口 ----
    let ui = match MainWindow::new() {
        Ok(u) => u,
        Err(e) => {
            boot_log(&format!("SLINT-NEW: {}", e));
            std::process::exit(1);
        }
    };
    let weak = ui.as_weak();

    // 模型下拉（常量两项；index 由快照推）
    let names: ModelRc<SharedString> = ModelRc::from(std::rc::Rc::new(VecModel::from(vec![
        SharedString::from("Qwen4-35B-A3B (1M)"),
        SharedString::from("Qwen3.8-Flash-Next (262k)"),
    ])));
    ui.global::<UI>().set_model_names(names);

    // 引擎下拉：官方 Basalt 与 Emerald N1X 分支，选择写入 bin\engine-select.txt
    let engine_names: ModelRc<SharedString> = ModelRc::from(std::rc::Rc::new(VecModel::from(vec![
        SharedString::from("Basalt（官方）"),
        SharedString::from("Emerald 0.5.68（N1X）"),
    ])));
    ui.global::<UI>().set_engine_names(engine_names);

    // ---- 回调（global UI） ----
    let g = ui.global::<UI>();
    {
        let st = st.clone();
        g.on_start_service(move || start_service(&st));
    }
    {
        let st = st.clone();
        g.on_stop_service(move || stop_service(&st));
    }
    {
        let st = st.clone();
        g.on_open_web(move || open_web(&st));
    }
    {
        let st = st.clone();
        g.on_open_log(move || open_log(&st));
    }
    {
        let st = st.clone();
        g.on_open_cfg(move || open_config(&st));
    }
    {
        let st = st.clone();
        g.on_toggle_panel(move || toggle_monitor_panel(&st));
    }
    g.on_min_window(|| {
        if let Some(h) = main_hwnd() {
            unsafe {
                let _ = ShowWindow(h, SW_MINIMIZE);
            }
        }
    });
    {
        let st = st.clone();
        let wk = weak.clone();
        g.on_close_window(move || {
            if !request_close(&st, &wk) {
                let _ = slint::quit_event_loop();
            }
        });
    }
    g.on_drag_start(|| drag_start());
    {
        let st = st.clone();
        g.on_theme_picked(move |v| set_theme(&st, v.as_str()));
    }
    {
        let st = st.clone();
        g.on_material_picked(move |v| set_material_pref(&st, v.as_str()));
    }
    {
        let st = st.clone();
        g.on_autostart_toggled(move |on| set_autostart(&st, on));
    }
    {
        let st = st.clone();
        g.on_launcher_autostart_toggled(move |on| set_launcher_autostart_inner(&st, on));
    }
    {
        let st = st.clone();
        g.on_model_picked(move |i| set_model(&st, if i == 1 { "flash-next" } else { "qwen4" }));
    }
    {
        let st = st.clone();
        g.on_engine_picked(move |i| set_engine(&st, if i == 1 { "emerald" } else { "basalt" }));
    }

    // ---- 关窗请求（Alt+F4 / 系统） ----
    {
        let st = st.clone();
        let wk = weak.clone();
        ui.window().on_close_requested(move || {
            if *st.exit_requested.lock().unwrap() {
                return CloseRequestResponse::HideWindow;
            }
            if request_close(&st, &wk) {
                CloseRequestResponse::HideWindow
            } else {
                let _ = slint::quit_event_loop();
                CloseRequestResponse::HideWindow
            }
        });
    }

    // ---- 托盘线程 ----
    tray::spawn(st.clone());
    // 等托盘就绪（最多 ~1.5s）：start_in_tray 时决定是否需要退路显示窗口
    let mut tray_up = false;
    for _ in 0..30 {
        if tray::alive().is_some() {
            tray_up = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    if start_in_tray && tray_up {
        *st.hidden.lock().unwrap() = true;
    } else if start_in_tray {
        boot_log("TRAY-UNAVAILABLE: start-in-tray 退化为显示窗口");
    }
    boot_log(&format!("STARTED: tray_up={} start_in_tray={}", tray_up, start_in_tray));

    // Slint 没有“自动显示”：只有下面这句 show() 会让窗口出现；
    // -StartInTray（hidden=true）跳过 show()，窗口整个生命周期都不显示
    if !(*st.hidden.lock().unwrap()) {
        let _ = ui.window().show();
    } else {
        let shown = {
            let s = st.settings.lock().unwrap();
            s.get("startTrayHintShown").and_then(|v| v.as_bool()).unwrap_or(false)
        };
        if !shown {
            let mut s = st.settings.lock().unwrap();
            if let Some(obj) = s.as_object_mut() {
                obj.insert("startTrayHintShown".into(), json!(true));
            }
            let f = st.settings_file.clone();
            save_settings(&f, &s.clone());
            drop(s);
            notify_now(
                &st,
                "窗口收在右下角托盘：双击 = 叫回启动器，单击 = 监控面板，右键 = 菜单。\n模型由「服务开机自启动」那条加载，这句提示只弹一次。",
            );
        }
    }

    // ---- 控制定时器（150ms，UI 线程）：HWND 认领 / pending_show / exit / 关机看门狗 ----
    // 注意：Slint Timer 一 drop 就自动停——必须绑在 main 作用域活到事件循环结束
    let _control_timer = slint::Timer::default();
    {
        let st = st.clone();
        let wk = weak.clone();
        _control_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(150),
            move || {
                if MAIN_HWND.load(Ordering::SeqCst) == 0 {
                    if let Some(h) = find_main_hwnd() {
                        MAIN_HWND.store(h.0 as isize, Ordering::SeqCst);
                        setup_window_chrome(h); // 圆角 + 任务栏图标，认领时一次
                    }
                }
                apply_material(); // 内置变更检测，材质/深浅色一改就跟上
                if unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) } != 0 {
                    *st.exit_requested.lock().unwrap() = true;
                }
                if *st.pending_exit.lock().unwrap() {
                    tray::shutdown();
                    if let Some(ui) = wk.upgrade() {
                        let _ = ui.window().hide();
                    }
                    *st.pending_exit.lock().unwrap() = false;
                    std::thread::sleep(Duration::from_millis(120)); // 让托盘线程摘图标
                    let _ = slint::quit_event_loop();
                }
                if *st.pending_show.lock().unwrap() {
                    *st.pending_show.lock().unwrap() = false;
                    show_main_window(&st, &wk);
                }
            },
        );
    }

    // ---- 快照推送（1200ms，对齐 worker tick 节奏） ----
    let _push_timer = slint::Timer::default();
    {
        let st = st.clone();
        let wk = weak.clone();
        _push_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(1200),
            move || push_ui(&wk, &st),
        );
    }

    // ---- 1.2s tick 工作线程（同 WPF/Tauri） ----
    {
        let st3 = st.clone();
        std::thread::spawn(move || loop {
            tick_loop(&st3);
            std::thread::sleep(Duration::from_millis(1200));
        });
    }

    // ---- 标题栏拖拽轮询线程（手动 SetWindowPos，无模态循环） ----
    std::thread::spawn(drag_loop);

    // 托盘常驻：必须用 until_quit —— 普通 run_event_loop 会在“最后一个窗口
    // 关闭/隐藏”时自动返回，导致收进托盘=进程退出
    if let Err(e) = slint::run_event_loop_until_quit() {
        boot_log(&format!("EVENTLOOP: {}", e));
    }
}
