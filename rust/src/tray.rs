// 自绘 Win32 托盘：消息窗口 + Shell_NotifyIcon + TrackPopupMenuEx。
// 行为对齐 Tauri 版：左键单击（260ms 防抖）= 监控面板、双击 = 叫回窗口、
// 右键 = 菜单（每次现建，勾选/禁用现算）；图标按状态色 + 整幅读数现画。
#![allow(clippy::too_many_arguments)]

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Arc;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, GetDC, ReleaseDC, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CheckMenuItem, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, EnableMenuItem,
    GetCursorPos, GetMessageW, HICON, HMENU, ICONINFO, KillTimer, MSG, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, PostQuitMessage, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TranslateMessage, TrackPopupMenuEx, WNDCLASSEXW, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASS_STYLES,
    WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::Win32::UI::Shell::NOTIFY_ICON_DATA_FLAGS;
use windows::Win32::UI::WindowsAndMessaging::{HWND_MESSAGE, SetForegroundWindow, SetTimer};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::{
    autostart_info, notify_now, open_web, refresh_ui, render_tray_icon, save_settings,
    set_launcher_autostart_inner, show_monitor_panel, start_service, state_label, stop_service,
    toggle_monitor_panel, tray_color_hex, tray_icon_size, tray_number, wide, St, MSG_META_MAX,
};

const WM_TRAY_MSG: u32 = WM_APP + 1;
const WM_SET_VISUAL: u32 = WM_APP + 2;
const TIMER_SINGLE: usize = 1;
const TRAY_UID: u32 = 1;

// 菜单命令 ID
const ID_SHOW: usize = 1;
const ID_START: usize = 2;
const ID_STOP: usize = 3;
const ID_OPEN: usize = 4;
const ID_PANEL: usize = 5;
const ID_LAUNCHER_AUTO: usize = 6;
const ID_CLOSE_TRAY: usize = 7;
const ID_QUIT: usize = 8;

static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
static TRAY_HICON: AtomicIsize = AtomicIsize::new(0);

fn tray_hwnd() -> Option<HWND> {
    let v = TRAY_HWND.load(Ordering::SeqCst);
    if v == 0 {
        None
    } else {
        Some(HWND(v as *mut c_void))
    }
}

/// 托盘是否已挂上图标（收托盘前的兜底判据）
pub fn alive() -> Option<HWND> {
    tray_hwnd()
}

// 主线程 tick 里调：通知托盘线程按最新状态重画图标 + 提示
pub fn refresh_visual() {
    if let Some(h) = tray_hwnd() {
        unsafe {
            let _ = post(h, WM_SET_VISUAL);
        }
    }
}

/// 退出前摘图标（异步发 WM_CLOSE，托盘线程自己收尾）
pub fn shutdown() {
    if let Some(h) = tray_hwnd() {
        unsafe {
            let _ = post(h, WM_CLOSE);
        }
    }
}

/// PostMessageW 小封装（0.61 的 msg 参数是 u32）
unsafe fn post(h: HWND, msg: u32) -> windows::core::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    PostMessageW(Some(h), msg, WPARAM(0), LPARAM(0))
}

pub fn spawn(st: Arc<St>) {
    std::thread::spawn(move || unsafe {
        let hinst = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(_) => return,
        };
        let cls = wide("BasaltTrayRustWnd");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(wndproc),
            hInstance: HINSTANCE(hinst.0),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        if register_class(&wc) == 0 {
            crate::boot_log("TRAY: RegisterClassExW 失败");
            return;
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            PCWSTR(cls.as_ptr()),
            PCWSTR(wide("BasaltTray").as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(HINSTANCE(hinst.0)),
            None,
        ) {
            Ok(h) => h,
            Err(_) => return,
        };
        TRAY_HWND.store(hwnd.0 as isize, Ordering::SeqCst);

        // NIM_ADD（登录初期 explorer 没就绪时重试几次）
        let size = tray_icon_size();
        let rgba = render_tray_icon(&st.accent.lock().unwrap().clone(), None, size);
        let hicon = match make_icon(&rgba, size) {
            Some(h) => h,
            None => return,
        };
        TRAY_HICON.store(hicon.0 as isize, Ordering::SeqCst);
        let mut added = false;
        for _ in 0..6 {
            let nid = base_nid(hwnd, NIF_MESSAGE | NIF_ICON | NIF_TIP, Some(hicon), "Basalt 启动器");
            if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                added = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if !added {
            crate::boot_log("TRAY: Shell_NotifyIconW(NIM_ADD) 六次都失败");
            TRAY_HWND.store(0, Ordering::SeqCst);
            return;
        }
        refresh_now(hwnd, &st);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        TRAY_HWND.store(0, Ordering::SeqCst);
    });
}

fn register_class(wc: *const WNDCLASSEXW) -> u16 {
    unsafe { windows::Win32::UI::WindowsAndMessaging::RegisterClassExW(wc) }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let st = match crate::ST.get() {
        Some(s) => s.clone(),
        None => return DefWindowProcW(hwnd, msg, wparam, lparam),
    };
    match msg {
        WM_TRAY_MSG => {
            let ev = (lparam.0 as u32) & 0xFFFF;
            if ev == WM_LBUTTONUP {
                // 先挂防抖：260ms 内没等到双击 = 单击开监控面板
                SetTimer(Some(hwnd), TIMER_SINGLE, 260, None);
            } else if ev == WM_LBUTTONDBLCLK {
                let _ = KillTimer(Some(hwnd), TIMER_SINGLE);
                // 叫回窗口：置标志，UI 线程 150ms 控制定时器执行
                *st.pending_show.lock().unwrap() = true;
            } else if ev == WM_RBUTTONUP {
                show_menu(hwnd, &st);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_SINGLE {
                let _ = KillTimer(Some(hwnd), TIMER_SINGLE);
                show_monitor_panel(&st);
            }
            LRESULT(0)
        }
        WM_SET_VISUAL => {
            refresh_now(hwnd, &st);
            LRESULT(0)
        }
        WM_CLOSE => {
            let nid = base_nid(hwnd, NIF_MESSAGE, None, "");
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            let old = TRAY_HICON.swap(0, Ordering::SeqCst);
            if old != 0 {
                let _ = DestroyIcon(HICON(
                    old as *mut c_void,
                ));
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn base_nid(hwnd: HWND, flags: NOTIFY_ICON_DATA_FLAGS, icon: Option<HICON>, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: flags,
        uCallbackMessage: WM_TRAY_MSG,
        hIcon: icon.unwrap_or_default(),
        ..Default::default()
    };
    let w = wide(tip);
    let n = w.len().min(127);
    nid.szTip[..n].copy_from_slice(&w[..n]);
    nid
}

fn refresh_now(hwnd: HWND, st: &Arc<St>) {
    let hex = tray_color_hex(st);
    let num = tray_number(st);
    // 尺寸也进 key：改系统缩放后 SM_CXSMICON 会变（100/125/150/200% → 16/20/24/32），
    // 否则旧 key 命中直接 return，托盘留着旧尺寸的位图被 DWM 拉伸。进了 key 之后
    // 下一个 tick（~900ms）就按新尺寸重绘，不用等状态变化或重启启动器。
    let size = tray_icon_size();
    let key = format!("{}|{}|{}", hex, num.clone().unwrap_or_default(), size);
    if key == *st.tray_icon_key.lock().unwrap() {
        return;
    }
    *st.tray_icon_key.lock().unwrap() = key;
    let rgba = render_tray_icon(&hex, num.as_deref(), size);
    let hicon = match make_icon(&rgba, size) {
        Some(h) => h,
        None => return,
    };
    unsafe {
        let old = TRAY_HICON.swap(hicon.0 as isize, Ordering::SeqCst);
        if old != 0 {
            let _ = DestroyIcon(HICON(
                old as *mut c_void,
            ));
        }
        // 悬停文字 63 字符上限，从尾部（温度）往上丢（同 WPF/Tauri）
        let state = st.state.lock().unwrap().clone();
        let mut parts = vec![format!("Basalt 启动器 · 服务{}", state_label(&state))];
        // 先出锁再进块：if-let 的守卫活到块尾，块尾还有 Shell_NotifyIconW，
        // 别让它抱着 metrics 锁等 explorer
        let metrics_snap = st.metrics.lock().unwrap().clone();
        if let Some(m) = metrics_snap {
            let live = st.live_state.lock().unwrap().clone();
            parts.push(crate::live_label(&live).to_string());
            let mut rate = Vec::new();
            if let Some(t) = m.get("tok").and_then(|v| v.as_f64()) {
                rate.push(format!("D{}", crate::fmt_num(t)));
            }
            if let Some(p) = m.get("pre").and_then(|v| v.as_f64()) {
                rate.push(format!("P{}", crate::fmt_num(p)));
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
        if tip.chars().count() > MSG_META_MAX {
            tip = parts[..parts.len().saturating_sub(2).max(1)].join(" · ");
        }
        if tip.chars().count() > MSG_META_MAX {
            tip = "Basalt 启动器".into();
        }
        let nid = base_nid(hwnd, NIF_MESSAGE | NIF_ICON | NIF_TIP, Some(hicon), &tip);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn show_menu(hwnd: HWND, st: &Arc<St>) {
    let menu = match CreatePopupMenu() {
        Ok(m) => m,
        Err(_) => return,
    };
    let state = st.state.lock().unwrap().clone();
    let running = ["running", "loading", "starting", "error"].contains(&state.as_str());
    let stopped = state == "stopped" || state == "error";
    let la_on = autostart_info(st, "BasaltLauncher")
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

    let sep = |m: HMENU, id: usize| {
        let _ = AppendMenuW(m, MF_SEPARATOR, id, PCWSTR::null());
    };
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_SHOW,
        PCWSTR(wide("显示主窗口").as_ptr()),
    );
    sep(menu, 101);
    let _ = AppendMenuW(
        menu,
        if stopped { MF_STRING } else { MF_STRING | MF_GRAYED },
        ID_START,
        PCWSTR(wide("启动服务").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        if running { MF_STRING } else { MF_STRING | MF_GRAYED },
        ID_STOP,
        PCWSTR(wide("停止服务").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        if state == "running" { MF_STRING } else { MF_STRING | MF_GRAYED },
        ID_OPEN,
        PCWSTR(wide("打开网页").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_PANEL,
        PCWSTR(wide("显示 / 隐藏监控面板").as_ptr()),
    );
    sep(menu, 102);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_LAUNCHER_AUTO,
        PCWSTR(wide("登录时启动（藏在托盘）").as_ptr()),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        ID_CLOSE_TRAY,
        PCWSTR(wide("关闭时收进托盘").as_ptr()),
    );
    CheckMenuItem(menu, ID_LAUNCHER_AUTO as u32, if la_on { MF_CHECKED.0 } else { 0 });
    CheckMenuItem(menu, ID_CLOSE_TRAY as u32, if close_tray_on { MF_CHECKED.0 } else { 0 });
    sep(menu, 103);
    let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, PCWSTR(wide("退出").as_ptr()));
    // 灰显（EnableMenuItem 的 id 是 u32）
    if !stopped {
        let _ = EnableMenuItem(menu, ID_START as u32, MF_GRAYED);
    }
    if !running {
        let _ = EnableMenuItem(menu, ID_STOP as u32, MF_GRAYED);
    }
    if state != "running" {
        let _ = EnableMenuItem(menu, ID_OPEN as u32, MF_GRAYED);
    }

    // 经典坑：不置前台则菜单点完不消失
    let _ = SetForegroundWindow(hwnd);
    let mut pt = POINT::default();
    if GetCursorPos(&mut pt).is_err() {
        pt = POINT { x: 0, y: 0 };
    }
    let cmd = TrackPopupMenuEx(
        menu,
        (TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD).0,
        pt.x,
        pt.y,
        hwnd,
        None,
    )
    .0
    .max(0) as usize;
    let _ = DestroyMenu(menu);
    let _ = post(hwnd, WM_NULL);

    match cmd {
        ID_SHOW => *st.pending_show.lock().unwrap() = true,
        ID_START => {
            start_service(st);
            if *st.hidden.lock().unwrap() {
                notify_now(st, "已请求启动引擎，加载约 2–4 分钟；托盘提示会跟着变。");
            }
        }
        ID_STOP => {
            stop_service(st);
            if *st.hidden.lock().unwrap() {
                notify_now(st, "已请求停止服务。");
            }
        }
        ID_OPEN => open_web(st),
        ID_PANEL => toggle_monitor_panel(st),
        ID_LAUNCHER_AUTO => {
            let on = autostart_info(st, "BasaltLauncher")
                .get("on")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            set_launcher_autostart_inner(st, !on);
        }
        ID_CLOSE_TRAY => {
            let cur = {
                let mut s = st.settings.lock().unwrap();
                let cur = s
                    .get("closeToTray")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if let Some(obj) = s.as_object_mut() {
                    obj.insert(
                        "closeToTray".into(),
                        serde_json::json!(!cur),
                    );
                }
                let f = st.settings_file.clone();
                save_settings(&f, &s.clone());
                cur
            };
            let _ = cur;
            refresh_ui(st);
        }
        ID_QUIT => {
            *st.exit_requested.lock().unwrap() = true;
            *st.pending_exit.lock().unwrap() = true;
        }
        _ => {}
    }
}

/// RGBA（render_tray_icon 产物）→ HICON（32bpp 顶-down DIB + 全零 AND 掩码）
pub(crate) fn make_icon(rgba: &[u8], size: u32) -> Option<HICON> {
    unsafe {
        let s = size as i32;
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: s,
                biHeight: -s, // 顶-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let hdc = GetDC(None);
        let color = match CreateDIBSection(Some(hdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(h) => h,
            Err(_) => {
                let _ = ReleaseDC(None, hdc);
                return None;
            }
        };
        let _ = ReleaseDC(None, hdc);
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (s * s * 4) as usize);
        for i in 0..(s * s) as usize {
            dst[i * 4] = rgba[i * 4 + 2];
            dst[i * 4 + 1] = rgba[i * 4 + 1];
            dst[i * 4 + 2] = rgba[i * 4];
            dst[i * 4 + 3] = rgba[i * 4 + 3];
        }
        let mask = CreateBitmap(s, s, 1, 1, None);
        let ii = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let hicon = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(HGDIOBJ(color.0));
        let _ = DeleteObject(HGDIOBJ(mask.0));
        hicon
    }
}

