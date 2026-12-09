use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, MessageBoxW, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetForegroundWindow, SetWindowLongPtrW, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT,
    GWLP_USERDATA, HICON, HMENU, ICONINFO, IDYES, MB_ICONINFORMATION, MB_ICONQUESTION,
    MB_ICONWARNING, MB_OK, MB_TOPMOST, MB_YESNO, MF_SEPARATOR, MF_STRING, MSG, PM_REMOVE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_QUIT, WM_RBUTTONUP, WNDCLASSEXW,
};

use crate::dshow::{detect_dshow_status, register_dshow_dlls, unregister_dshow_dlls};

const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_APP_REFRESH: u32 = WM_APP + 2;
const WM_APP_QUIT: u32 = WM_APP + 3;
const TRAY_UID: u32 = 2001;

const MENU_ID_REG_DSHOW: usize = 3001;
const MENU_ID_UNREG_DSHOW: usize = 3002;
const MENU_ID_DIAGNOSTICS: usize = 3003;
const MENU_ID_UNPAIR_ALL: usize = 3004;
const MENU_ID_QUIT: usize = 3005;
const MENU_ID_CHECK_UPDATES: usize = 3006;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerVisualState {
    WaitingForClient,
    ClientIdle,
    Streaming,
}

#[derive(Debug, Clone)]
pub struct ServerTrayStatus {
    pub state: ServerVisualState,
    pub peer_name: String,
    pub resolution: String,
    pub consumers: i32,
    pub rtt_ms: f32,
    pub bitrate_kbps: u32,
}

impl Default for ServerTrayStatus {
    fn default() -> Self {
        Self {
            state: ServerVisualState::WaitingForClient,
            peer_name: String::new(),
            resolution: String::new(),
            consumers: 0,
            rtt_ms: 0.0,
            bitrate_kbps: 0,
        }
    }
}

pub trait ServerTrayActions: Send + Sync {
    fn on_unpair_all(&self) -> usize;
    fn on_quit(&self);
}

pub struct ServerTrayController {
    hwnd_raw: Arc<AtomicIsize>,
    status: Arc<Mutex<ServerTrayStatus>>,
    closed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ServerTrayController {
    pub fn start(actions: Arc<dyn ServerTrayActions>) -> Self {
        let hwnd_raw = Arc::new(AtomicIsize::new(0));
        let status = Arc::new(Mutex::new(ServerTrayStatus::default()));
        let closed = Arc::new(AtomicBool::new(false));

        let hwnd_clone = Arc::clone(&hwnd_raw);
        let status_clone = Arc::clone(&status);
        let closed_clone = Arc::clone(&closed);

        let thread = std::thread::Builder::new()
            .name("cambus-server-tray".into())
            .spawn(move || {
                run_server_tray_thread(hwnd_clone, status_clone, closed_clone, actions);
            })
            .ok();

        Self {
            hwnd_raw,
            status,
            closed,
            thread,
        }
    }

    pub fn update_status(
        &self,
        state: ServerVisualState,
        peer_name: &str,
        resolution: &str,
        consumers: i32,
        rtt_ms: f32,
        bitrate_kbps: u32,
    ) {
        if let Ok(mut guard) = self.status.lock() {
            guard.state = state;
            guard.peer_name = peer_name.to_string();
            guard.resolution = resolution.to_string();
            guard.consumers = consumers;
            guard.rtt_ms = rtt_ms;
            guard.bitrate_kbps = bitrate_kbps;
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

impl Drop for ServerTrayController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn confirm_sas_dialog(peer_name: &str, sas_pin: &str) -> bool {
    let title: Vec<u16> = "CamBus Server Pairing Request"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let body_text = format!(
        "Client '{peer_name}' wants to pair.\n\nConfirm 6-digit SAS PIN matches Client:\n\n    {sas_pin}\n\nAccept?"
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

struct ServerTrayContext {
    status: Arc<Mutex<ServerTrayStatus>>,
    actions: Arc<dyn ServerTrayActions>,
    idle_icon: HICON,
    connected_icon: HICON,
    live_icon: HICON,
    nid: NOTIFYICONDATAW,
}

impl Drop for ServerTrayContext {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid);
            if !self.idle_icon.is_invalid() {
                let _ = DestroyIcon(self.idle_icon);
            }
            if !self.connected_icon.is_invalid() {
                let _ = DestroyIcon(self.connected_icon);
            }
            if !self.live_icon.is_invalid() {
                let _ = DestroyIcon(self.live_icon);
            }
        }
    }
}

fn run_server_tray_thread(
    hwnd_out: Arc<AtomicIsize>,
    status: Arc<Mutex<ServerTrayStatus>>,
    closed: Arc<AtomicBool>,
    actions: Arc<dyn ServerTrayActions>,
) {
    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let cls = w!("CamBusServerTrayWnd");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(server_tray_wnd_proc),
            hInstance: hinstance,
            lpszClassName: cls,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let hwnd = match CreateWindowExW(
            Default::default(),
            cls,
            w!("CamBus Server"),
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

        let idle_icon = create_circle_icon(0xFF8E959E, 0xFF4B5158);
        let connected_icon = create_circle_icon(0xFF28B872, 0xFF145E3A);
        let live_icon = create_circle_icon(0xFF2589FF, 0xFF0E4B94);

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_UID,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: idle_icon,
            ..Default::default()
        };
        write_tip(&mut nid.szTip, "CamBus Server - Waiting for Client");
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        let ctx = Box::new(ServerTrayContext {
            status: Arc::clone(&status),
            actions: Arc::clone(&actions),
            idle_icon,
            connected_icon,
            live_icon,
            nid,
        });
        let ctx_ptr = Box::into_raw(ctx);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        hwnd_out.store(hwnd.0 as isize, Ordering::Release);
        spawn_update_check(hwnd.0 as isize, actions, Some(Arc::clone(&closed)), false);

        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if closed.load(Ordering::Acquire) {
                break;
            }
            let ret = GetMessageW(&mut msg, None, 0, 0);
            if ret.0 <= 0 {
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        hwnd_out.store(0, Ordering::Release);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(ctx_ptr));
        let _ = DestroyWindow(hwnd);
    }
}

unsafe extern "system" fn server_tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ServerTrayContext;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ctx = &mut *ptr;

    match msg {
        WM_APP_REFRESH => {
            let s = ctx.status.lock().unwrap().clone();
            let (icon, tip) = match s.state {
                ServerVisualState::WaitingForClient => (
                    ctx.idle_icon,
                    format!("CamBus Server - Waiting (consumers={})", s.consumers),
                ),
                ServerVisualState::ClientIdle => (
                    ctx.connected_icon,
                    format!(
                        "CamBus Server - {} connected (Standby, LED OFF)",
                        s.peer_name
                    ),
                ),
                ServerVisualState::Streaming => (
                    ctx.live_icon,
                    format!(
                        "CamBus Server - {} {} ({} kbps, RTT {:.1}ms, consumers={})",
                        s.peer_name, s.resolution, s.bitrate_kbps, s.rtt_ms, s.consumers
                    ),
                ),
            };
            ctx.nid.hIcon = icon;
            write_tip(&mut ctx.nid.szTip, &tip);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &ctx.nid);
            LRESULT(0)
        }
        WM_APP_QUIT => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_TRAY_CALLBACK => {
            let ev = lparam.0 as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONDBLCLK {
                show_server_menu(hwnd, ctx);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            match wparam.0 & 0xFFFF {
                MENU_ID_REG_DSHOW => {
                    let msg_txt = match register_dshow_dlls() {
                        Ok(st) => format!("Registered DirectShow Camera:\n{}", st.summary_line()),
                        Err(e) => format!("DirectShow registration failed:\n{e}"),
                    };
                    show_info_box(hwnd, "CamBus DirectShow", &msg_txt);
                }
                MENU_ID_UNREG_DSHOW => {
                    let msg_txt = match unregister_dshow_dlls() {
                        Ok(st) => format!("Unregistered DirectShow Camera:\n{}", st.summary_line()),
                        Err(e) => format!("DirectShow unregistration failed:\n{e}"),
                    };
                    show_info_box(hwnd, "CamBus DirectShow", &msg_txt);
                }
                MENU_ID_DIAGNOSTICS => {
                    let s = ctx.status.lock().unwrap().clone();
                    let dshow = detect_dshow_status();
                    let body = format!(
                        "State: {:?}\nPeer: {}\nResolution: {}\nConsumers: {}\nRTT: {:.2} ms | Bitrate: {} kbps\n\nDirectShow:\n{}",
                        s.state,
                        if s.peer_name.is_empty() { "<none>" } else { &s.peer_name },
                        if s.resolution.is_empty() { "<idle>" } else { &s.resolution },
                        s.consumers,
                        s.rtt_ms,
                        s.bitrate_kbps,
                        dshow.summary_line()
                    );
                    show_info_box(hwnd, "CamBus Server Diagnostics", &body);
                }
                MENU_ID_UNPAIR_ALL => {
                    if confirm_unpair_all_dialog(hwnd) {
                        let removed = ctx.actions.on_unpair_all();
                        show_info_box(
                            hwnd,
                            "CamBus Unpair All",
                            &format!("Revoked {removed} paired device(s)."),
                        );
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

unsafe fn show_server_menu(hwnd: HWND, ctx: &ServerTrayContext) {
    let Ok(menu): Result<HMENU, _> = CreatePopupMenu() else {
        return;
    };
    let s = ctx.status.lock().unwrap().clone();
    let header: Vec<u16> = format!("Server: {:?} (consumers={})", s.state, s.consumers)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let _ = AppendMenuW(menu, MF_STRING, 0, PCWSTR(header.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_ID_REG_DSHOW,
        w!("Register DirectShow Camera (x64/x86)"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_ID_UNREG_DSHOW,
        w!("Unregister DirectShow Camera"),
    );
    let _ = AppendMenuW(menu, MF_STRING, MENU_ID_DIAGNOSTICS, w!("Show Diagnostics"));
    let _ = AppendMenuW(menu, MF_STRING, MENU_ID_UNPAIR_ALL, w!("Unpair All Devices"));
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        MENU_ID_CHECK_UPDATES,
        w!("Check for Updates..."),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, MENU_ID_QUIT, w!("Quit CamBus Server"));

    let mut pt = Default::default();
    if GetCursorPos(&mut pt).is_ok() {
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
    }
    let _ = DestroyMenu(menu);
}

unsafe fn show_info_box(hwnd: HWND, title: &str, body: &str) {
    let t: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let b: Vec<u16> = body.encode_utf16().chain(std::iter::once(0)).collect();
    let _ = MessageBoxW(
        hwnd,
        PCWSTR(b.as_ptr()),
        PCWSTR(t.as_ptr()),
        MB_OK | MB_ICONINFORMATION,
    );
}

unsafe fn confirm_unpair_all_dialog(hwnd: HWND) -> bool {
    let t: Vec<u16> = "CamBus Unpair All Devices"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let b: Vec<u16> = "Revoke all paired CamBus clients? Clients will need to re-confirm the 6-digit SAS PIN on next connect."
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    MessageBoxW(
        hwnd,
        PCWSTR(b.as_ptr()),
        PCWSTR(t.as_ptr()),
        MB_YESNO | MB_ICONQUESTION | MB_TOPMOST,
    ) == IDYES
}

fn write_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (i, unit) in text.encode_utf16().take(127).enumerate() {
        dst[i] = unit;
    }
}

unsafe fn create_circle_icon(fill_argb: u32, border_argb: u32) -> HICON {
    let mut pixels = [0u32; 16 * 16];
    let cx = 7.5f32;
    let cy = 7.5f32;
    for y in 0..16 {
        for x in 0..16 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            pixels[y * 16 + x] = if dist <= 5.6 {
                fill_argb
            } else if dist <= 7.0 {
                border_argb
            } else {
                0
            };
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
    actions: Arc<dyn ServerTrayActions>,
    closed: Option<Arc<AtomicBool>>,
    interactive: bool,
) {
    std::thread::Builder::new()
        .name("cambus-server-updater".into())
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
                    let b: Vec<u16> = format!("CamBus Server {current} is up to date.")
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
