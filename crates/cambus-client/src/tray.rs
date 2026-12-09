use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateBitmap, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
    FillRect, InvalidateRect, SelectObject, SetBkMode, SetTextColor, DT_CENTER, DT_SINGLELINE,
    DT_VCENTER, HBITMAP, HBRUSH, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, VK_BACK,
};
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetSystemMetrics,
    GetWindowLongPtrW, LoadCursorW, MessageBoxW, PeekMessageW, PostMessageW, PostQuitMessage,
    RegisterClassExW, SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW,
    ShowWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT, GWLP_USERDATA, HICON, HMENU,
    ICONINFO, IDC_ARROW, IDYES, LWA_ALPHA, MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING,
    MB_OK, MB_TOPMOST, MB_YESNO, MF_CHECKED,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, PM_REMOVE, SM_CXSCREEN, SW_HIDE, SW_SHOWNOACTIVATE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK,
    WM_PAINT, WM_RBUTTONUP, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_APP_REFRESH: u32 = WM_APP + 2;
const WM_APP_QUIT: u32 = WM_APP + 3;

const HOTKEY_PANIC_ID: i32 = 1;
const TRAY_UID: u32 = 1001;

const MENU_ID_PANIC: usize = 2001;
const MENU_ID_TOGGLE_FPS_LOCK: usize = 2002;
const MENU_ID_UNPAIR_ALL: usize = 2003;
const MENU_ID_QUIT: usize = 2004;
const MENU_ID_CHECK_UPDATES: usize = 2005;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientVisualState {
    Standby,
    ConnectedIdle,
    LiveStreaming,
    Killed,
}

#[derive(Debug, Clone)]
pub struct TrayStatus {
    pub state: ClientVisualState,
    pub peer_name: String,
    pub resolution: String,
    pub lock_smooth_fps: bool,
}

impl Default for TrayStatus {
    fn default() -> Self {
        Self {
            state: ClientVisualState::Standby,
            peer_name: String::new(),
            resolution: String::new(),
            lock_smooth_fps: true,
        }
    }
}

pub trait ClientTrayActions: Send + Sync {
    fn on_panic_kill(&self);
    fn on_toggle_fps_lock(&self, enabled: bool);
    fn on_unpair_all(&self) -> usize;
    fn on_quit(&self);
}

pub struct ClientTrayController {
    hwnd_raw: Arc<AtomicIsize>,
    status: Arc<Mutex<TrayStatus>>,
    closed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ClientTrayController {
    pub fn start(
        show_badge: bool,
        initial_lock_fps: bool,
        actions: Arc<dyn ClientTrayActions>,
    ) -> Self {
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let status = Arc::new(Mutex::new(TrayStatus {
            lock_smooth_fps: initial_lock_fps,
            ..Default::default()
        }));
        let closed = Arc::new(AtomicBool::new(false));

        let hwnd_clone = Arc::clone(&hwnd_raw);
        let status_clone = Arc::clone(&status);
        let closed_clone = Arc::clone(&closed);

        let thread = std::thread::Builder::new()
            .name("cambus-client-tray".into())
            .spawn(move || {
                run_tray_thread(hwnd_clone, status_clone, closed_clone, show_badge, actions);
            })
            .ok();

        Self {
            hwnd_raw,
            status,
            closed,
            thread,
        }
    }

    pub fn update_status(&self, state: ClientVisualState, peer_name: &str, resolution: &str) {
        if let Ok(mut guard) = self.status.lock() {
            guard.state = state;
            guard.peer_name = peer_name.to_string();
            guard.resolution = resolution.to_string();
        }
        self.post(WM_APP_REFRESH);
    }

    pub fn set_lock_fps(&self, enabled: bool) {
        if let Ok(mut guard) = self.status.lock() {
            guard.lock_smooth_fps = enabled;
        }
        self.post(WM_APP_REFRESH);
    }

    fn post(&self, msg: u32) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            let hwnd = HWND(raw as *mut std::ffi::c_void);
            unsafe {
                let _ = PostMessageW(hwnd, msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn shutdown(&mut self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.post(WM_APP_QUIT);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for ClientTrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Interactive Win32 SAS confirmation prompt for GUI mode (`MessageBoxW`).
pub fn confirm_sas_dialog(peer_name: &str, sas_pin: &str) -> bool {
    let title: Vec<u16> = "CamBus Pairing Request"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let body_text = format!(
        "Pair with CamBus peer '{peer_name}'?\n\nVerify 6-digit SAS PIN matches:\n\n    {sas_pin}\n\nAccept connection?"
    );
    let body: Vec<u16> = body_text.encode_utf16().chain(std::iter::once(0)).collect();
    let res = unsafe {
        MessageBoxW(
            HWND::default(),
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION | MB_TOPMOST,
        )
    };
    res == IDYES
}

unsafe fn confirm_unpair_all_dialog(hwnd: HWND) -> bool {
    let title: Vec<u16> = "CamBus Unpair All Devices"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let body: Vec<u16> = "Revoke all paired CamBus servers? You will need to re-confirm the 6-digit SAS PIN on next connect."
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    MessageBoxW(
        hwnd,
        PCWSTR(body.as_ptr()),
        PCWSTR(title.as_ptr()),
        MB_YESNO | MB_ICONQUESTION | MB_TOPMOST,
    ) == IDYES
}

struct TrayContext {
    status: Arc<Mutex<TrayStatus>>,
    actions: Arc<dyn ClientTrayActions>,
    idle_icon: HICON,
    live_icon: HICON,
    killed_icon: HICON,
    badge_hwnd: HWND,
    show_badge: bool,
    nid: NOTIFYICONDATAW,
}

impl Drop for TrayContext {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid);
            if !self.badge_hwnd.0.is_null() {
                let _ = DestroyWindow(self.badge_hwnd);
            }
            if !self.idle_icon.is_invalid() {
                let _ = DestroyIcon(self.idle_icon);
            }
            if !self.live_icon.is_invalid() {
                let _ = DestroyIcon(self.live_icon);
            }
            if !self.killed_icon.is_invalid() {
                let _ = DestroyIcon(self.killed_icon);
            }
        }
    }
}

fn run_tray_thread(
    hwnd_out: Arc<AtomicIsize>,
    status: Arc<Mutex<TrayStatus>>,
    closed: Arc<AtomicBool>,
    show_badge: bool,
    actions: Arc<dyn ClientTrayActions>,
) {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let tray_cls = w!("CamBusClientTrayWnd");
        let badge_cls = w!("CamBusClientLiveBadge");

        let wc_tray = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: tray_cls,
            ..Default::default()
        };
        RegisterClassExW(&wc_tray);

        let wc_badge = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(badge_wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: badge_cls,
            ..Default::default()
        };
        RegisterClassExW(&wc_badge);

        let hwnd = match CreateWindowExW(
            Default::default(),
            tray_cls,
            w!("CamBus Client"),
            Default::default(),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(_) => {
                closed.store(true, Ordering::Release);
                return;
            }
        };

        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let badge_w = 230;
        let badge_h = 34;
        let badge_x = (screen_w - badge_w - 20).max(16);
        let badge_y = 20;
        let badge_hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            badge_cls,
            w!("CAM LIVE"),
            WS_POPUP,
            badge_x,
            badge_y,
            badge_w,
            badge_h,
            None,
            None,
            hinstance,
            None,
        )
        .unwrap_or_default();

        if !badge_hwnd.0.is_null() {
            let _ = SetLayeredWindowAttributes(badge_hwnd, COLORREF(0), 220, LWA_ALPHA);
        }

        let idle_icon = create_circle_icon(0xFF28B872, 0xFF145E3A); // green/emerald standby
        let live_icon = create_circle_icon(0xFFE52222, 0xFF8B0000); // solid red live indicator
        let killed_icon = create_circle_icon(0xFF70757A, 0xFF3A3D40); // gray killed/off

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: idle_icon,
            ..Default::default()
        };
        write_tip(&mut nid.szTip, "CamBus Client - Standby (LED OFF)");
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        // Register global panic hotkey: Ctrl + Alt + Backspace
        if let Err(err) = RegisterHotKey(
            hwnd,
            HOTKEY_PANIC_ID,
            MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
            VK_BACK.0 as u32,
        ) {
            tracing::warn!("RegisterHotKey(Ctrl+Alt+Backspace) failed: {err}");
        }

        let ctx = Box::new(TrayContext {
            status: Arc::clone(&status),
            actions: Arc::clone(&actions),
            idle_icon,
            live_icon,
            killed_icon,
            badge_hwnd,
            show_badge,
            nid,
        });
        let ctx_ptr = Box::into_raw(ctx);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        if !badge_hwnd.0.is_null() {
            SetWindowLongPtrW(badge_hwnd, GWLP_USERDATA, ctx_ptr as isize);
        }

        hwnd_out.store(hwnd.0 as isize, Ordering::Release);
        spawn_update_check(hwnd.0 as isize, actions, Some(Arc::clone(&closed)), false);

        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if closed.load(Ordering::Acquire) {
                break;
            }
            // Wait efficiently for next Win32 message.
            let ret = windows::Win32::UI::WindowsAndMessaging::GetMessageW(&mut msg, None, 0, 0);
            if ret.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnregisterHotKey(hwnd, HOTKEY_PANIC_ID);
        hwnd_out.store(0, Ordering::Release);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        if !badge_hwnd.0.is_null() {
            SetWindowLongPtrW(badge_hwnd, GWLP_USERDATA, 0);
        }
        drop(Box::from_raw(ctx_ptr));
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ctx = &mut *ptr;

    match msg {
        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_PANIC_ID {
                tracing::warn!("PANIC HOTKEY (Ctrl+Alt+Backspace) triggered! Killing camera.");
                ctx.actions.on_panic_kill();
                refresh_tray_visuals(ctx);
            }
            LRESULT(0)
        }
        WM_APP_REFRESH => {
            refresh_tray_visuals(ctx);
            LRESULT(0)
        }
        WM_APP_QUIT => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let event = lparam.0 as u32;
            if event == WM_RBUTTONUP || event == WM_LBUTTONDBLCLK {
                show_context_menu(hwnd, ctx);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let cmd = wparam.0 & 0xFFFF;
            match cmd {
                MENU_ID_PANIC => {
                    ctx.actions.on_panic_kill();
                    refresh_tray_visuals(ctx);
                }
                MENU_ID_TOGGLE_FPS_LOCK => {
                    let next = {
                        let mut guard = ctx.status.lock().unwrap();
                        guard.lock_smooth_fps = !guard.lock_smooth_fps;
                        guard.lock_smooth_fps
                    };
                    ctx.actions.on_toggle_fps_lock(next);
                    refresh_tray_visuals(ctx);
                }
                MENU_ID_UNPAIR_ALL => {
                    if confirm_unpair_all_dialog(hwnd) {
                        let removed = ctx.actions.on_unpair_all();
                        tracing::info!("Tray Unpair All revoked {removed} peer(s)");
                        refresh_tray_visuals(ctx);
                    }
                }
                MENU_ID_CHECK_UPDATES => {
                    spawn_update_check(hwnd.0 as isize, Arc::clone(&ctx.actions), None, true);
                }
                MENU_ID_QUIT => {
                    ctx.actions.on_quit();
                    PostQuitMessage(0);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn badge_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayContext;
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 230,
            bottom: 34,
        };
        let bg: HBRUSH = CreateSolidBrush(COLORREF(0x002020D8)); // BGR red
        FillRect(hdc, &rect, bg);
        let _ = DeleteObject(bg);

        let text = if !ptr.is_null() {
            let guard = (*ptr).status.lock().unwrap();
            if guard.peer_name.is_empty() {
                "CAM LIVE -> Server".to_string()
            } else {
                format!("CAM LIVE -> {}", guard.peer_name)
            }
        } else {
            "CAM LIVE -> Server".to_string()
        };

        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let font = CreateFontW(
            18,
            0,
            0,
            0,
            700,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            w!("Segoe UI"),
        );
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, COLORREF(0x00FFFFFF));
        DrawTextW(hdc, &mut wide, &mut rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        SelectObject(hdc, old);
        let _ = DeleteObject(font);
        let _ = EndPaint(hwnd, &ps);
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn refresh_tray_visuals(ctx: &mut TrayContext) {
    let snapshot = ctx.status.lock().unwrap().clone();
    let (icon, tip, badge_visible) = match snapshot.state {
        ClientVisualState::Standby => (
            ctx.idle_icon,
            "CamBus Client - Standby (Webcam LED OFF)".to_string(),
            false,
        ),
        ClientVisualState::ConnectedIdle => (
            ctx.idle_icon,
            format!("CamBus Client - Connected to {} (Idle)", snapshot.peer_name),
            false,
        ),
        ClientVisualState::LiveStreaming => (
            ctx.live_icon,
            format!(
                "CamBus Client - CAM LIVE -> {} ({})",
                if snapshot.peer_name.is_empty() {
                    "Server"
                } else {
                    &snapshot.peer_name
                },
                snapshot.resolution
            ),
            ctx.show_badge,
        ),
        ClientVisualState::Killed => (
            ctx.killed_icon,
            "CamBus Client - Camera Killed (Ctrl+Alt+Backspace)".to_string(),
            false,
        ),
    };

    ctx.nid.hIcon = icon;
    write_tip(&mut ctx.nid.szTip, &tip);
    let _ = Shell_NotifyIconW(NIM_MODIFY, &ctx.nid);

    if !ctx.badge_hwnd.0.is_null() {
        if badge_visible {
            let _ = ShowWindow(ctx.badge_hwnd, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(ctx.badge_hwnd, None, BOOL(1));
        } else {
            let _ = ShowWindow(ctx.badge_hwnd, SW_HIDE);
        }
    }
}

unsafe fn show_context_menu(hwnd: HWND, ctx: &TrayContext) {
    let menu: HMENU = match CreatePopupMenu() {
        Ok(m) => m,
        Err(_) => return,
    };
    let snapshot = ctx.status.lock().unwrap().clone();

    let status_text: Vec<u16> = format!(
        "State: {:?}{}",
        snapshot.state,
        if snapshot.resolution.is_empty() {
            String::new()
        } else {
            format!(" ({})", snapshot.resolution)
        }
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();

    let _ = AppendMenuW(menu, MF_STRING, 0, PCWSTR(status_text.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let fps_flag = if snapshot.lock_smooth_fps {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING | MF_UNCHECKED
    };
    let _ = AppendMenuW(
        menu,
        fps_flag,
        MENU_ID_TOGGLE_FPS_LOCK,
        w!("Lock Smooth FPS (Low-Light Fix)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_ID_PANIC,
        w!("Panic Kill Camera (Ctrl+Alt+Backspace)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_ID_UNPAIR_ALL,
        w!("Unpair All Devices"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_ID_CHECK_UPDATES,
        w!("Check for Updates..."),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, MENU_ID_QUIT, w!("Quit CamBus Client"));

    let mut pt = Default::default();
    if GetCursorPos(&mut pt).is_ok() {
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
    }
    let _ = DestroyMenu(menu);
}

fn write_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (i, unit) in text.encode_utf16().take(127).enumerate() {
        dst[i] = unit;
    }
}

/// Generates a crisp 16x16 ARGB circle HICON directly in memory (zero external `.ico` file dependency).
unsafe fn create_circle_icon(fill_argb: u32, border_argb: u32) -> HICON {
    let mut pixels = [0u32; 16 * 16];
    let cx = 7.5f32;
    let cy = 7.5f32;
    for y in 0..16 {
        for x in 0..16 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let px = if dist <= 5.6 {
                fill_argb
            } else if dist <= 7.0 {
                border_argb
            } else {
                0x0000_0000
            };
            pixels[y * 16 + x] = px;
        }
    }
    let mask = [0u16; 16];
    let color_bmp: HBITMAP = CreateBitmap(16, 16, 1, 32, Some(pixels.as_ptr().cast()));
    let mask_bmp: HBITMAP = CreateBitmap(16, 16, 1, 1, Some(mask.as_ptr().cast()));
    let ii = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let icon = CreateIconIndirect(&ii).unwrap_or_default();
    if !color_bmp.0.is_null() {
        let _ = DeleteObject(color_bmp);
    }
    if !mask_bmp.0.is_null() {
        let _ = DeleteObject(mask_bmp);
    }
    icon
}

fn spawn_update_check(
    hwnd_raw: isize,
    actions: Arc<dyn ClientTrayActions>,
    closed: Option<Arc<AtomicBool>>,
    interactive: bool,
) {
    std::thread::Builder::new()
        .name("cambus-client-updater".into())
        .spawn(move || {
            if !interactive {
                std::thread::sleep(std::time::Duration::from_secs(6));
                if closed.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                    return;
                }
            }
            let current = env!("CARGO_PKG_VERSION");
            match cambus_net::check_for_update(current) {
                Ok(Some(info)) => {
                    if closed.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                        return;
                    }
                    let title: Vec<u16> = "CamBus Update Available"
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    let body: Vec<u16> = format!(
                        "CamBus {} is available (installed: {}).\n\nDownload, SHA-256 verify, and install now?",
                        info.version, current
                    )
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                    let choice = unsafe {
                        MessageBoxW(
                            None,
                            PCWSTR(body.as_ptr()),
                            PCWSTR(title.as_ptr()),
                            MB_YESNO | MB_ICONINFORMATION | MB_TOPMOST,
                        )
                    };
                    if choice == IDYES {
                        let dir = cambus_net::default_updates_dir();
                        match cambus_net::download_and_verify_update(&info, &dir)
                            .and_then(|p| cambus_net::launch_silent_installer(&p))
                        {
                            Ok(()) => {
                                actions.on_quit();
                                unsafe {
                                    let _ = PostMessageW(
                                        HWND(hwnd_raw as *mut std::ffi::c_void),
                                        WM_APP_QUIT,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                            Err(e) => {
                                let err_t: Vec<u16> = "CamBus Update Failed"
                                    .encode_utf16()
                                    .chain(std::iter::once(0))
                                    .collect();
                                let err_b: Vec<u16> = format!("Failed to apply update:\n{e}")
                                    .encode_utf16()
                                    .chain(std::iter::once(0))
                                    .collect();
                                unsafe {
                                    let _ = MessageBoxW(
                                        None,
                                        PCWSTR(err_b.as_ptr()),
                                        PCWSTR(err_t.as_ptr()),
                                        MB_OK | MB_ICONWARNING | MB_TOPMOST,
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(None) if interactive => {
                    let t: Vec<u16> = "CamBus Updater"
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    let b: Vec<u16> = format!("CamBus Client {current} is up to date.")
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    unsafe {
                        let _ = MessageBoxW(
                            None,
                            PCWSTR(b.as_ptr()),
                            PCWSTR(t.as_ptr()),
                            MB_OK | MB_ICONINFORMATION | MB_TOPMOST,
                        );
                    }
                }
                Err(e) if interactive => {
                    let t: Vec<u16> = "CamBus Updater"
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    let b: Vec<u16> = format!("Could not check for updates:\n{e}")
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect();
                    unsafe {
                        let _ = MessageBoxW(
                            None,
                            PCWSTR(b.as_ptr()),
                            PCWSTR(t.as_ptr()),
                            MB_OK | MB_ICONWARNING | MB_TOPMOST,
                        );
                    }
                }
                _ => {}
            }
        });
}
