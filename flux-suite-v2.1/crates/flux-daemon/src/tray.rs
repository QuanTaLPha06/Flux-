use anyhow::Result;
use crossbeam_channel::Sender;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    GetCursorPos, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
    TrackPopupMenu, MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP,
    WM_COMMAND, WM_DESTROY, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
};

use crate::hotkeys::{
    DaemonCommand, ID_QUIT, ID_SAVE_REPLAY, ID_TOGGLE_OVERLAY, ID_TOGGLE_RECORD, ID_TOGGLE_STREAM,
};
use crate::overlay_launcher::OverlayProcessController;

const WM_TRAY_ICON: u32 = WM_APP + 1;
const TRAY_ICON_ID: u32 = 1;

const MENU_OPEN_OVERLAY: usize = 1001;
const MENU_SAVE_REPLAY: usize = 1002;
const MENU_TOGGLE_RECORD: usize = 1003;
const MENU_TOGGLE_STREAM: usize = 1004;
const MENU_OPEN_FOLDER: usize = 1005;
const MENU_EXIT: usize = 1006;

struct TrayContext {
    running: Arc<AtomicBool>,
    cmd_tx: Sender<DaemonCommand>,
    output_dir: PathBuf,
    recording_active: Arc<AtomicBool>,
    streaming_active: Arc<AtomicBool>,
}

static TRAY_CTX: OnceLock<TrayContext> = OnceLock::new();

pub struct SystemTray {
    hwnd: HWND,
    nid: NOTIFYICONDATAW,
}

impl SystemTray {
    pub fn create(
        running: Arc<AtomicBool>,
        cmd_tx: Sender<DaemonCommand>,
        output_dir: PathBuf,
        recording_active: Arc<AtomicBool>,
        streaming_active: Arc<AtomicBool>,
    ) -> Result<Self> {
        let _ = TRAY_CTX.set(TrayContext {
            running,
            cmd_tx,
            output_dir,
            recording_active,
            streaming_active,
        });

        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let cls = w!("FluxDaemonTrayClass");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: cls,
                ..Default::default()
            });

            // Message-only style hidden window receives both WM_HOTKEY and tray callbacks
            let hwnd = CreateWindowExW(
                Default::default(),
                cls,
                w!("Flux"),
                Default::default(),
                0,
                0,
                0,
                0,
                HWND::default(),
                None,
                hinst,
                None,
            )?;

            let hicon = LoadIconW(hinst, PCWSTR(1usize as *const u16))
                .or_else(|_| LoadIconW(None, windows::Win32::UI::WindowsAndMessaging::IDI_APPLICATION))?;

            let mut tip = [0u16; 128];
            let tip_text: Vec<u16> = "Flux — Capture & Replay".encode_utf16().collect();
            let copy_len = tip_text.len().min(tip.len() - 1);
            tip[..copy_len].copy_from_slice(&tip_text[..copy_len]);

            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: TRAY_ICON_ID,
                uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                uCallbackMessage: WM_TRAY_ICON,
                hIcon: hicon,
                szTip: tip,
                ..Default::default()
            };

            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            Ok(Self { hwnd, nid })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
}

impl Drop for SystemTray {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let Some(ctx) = TRAY_CTX.get() else {
        return;
    };
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };
    let rec_label = if ctx.recording_active.load(Ordering::Relaxed) {
        w!("Stop Recording (Alt+F11)")
    } else {
        w!("Start Recording (Alt+F11)")
    };
    let live_label = if ctx.streaming_active.load(Ordering::Relaxed) {
        w!("Stop Streaming (Alt+F12)")
    } else {
        w!("Start Streaming (Alt+F12)")
    };

    let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_OVERLAY, w!("Open Flux Studio"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, MENU_SAVE_REPLAY, w!("Save Instant Replay (Alt+F10)"));
    let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE_RECORD, rec_label);
    let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE_STREAM, live_label);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, MENU_OPEN_FOLDER, w!("Open Recordings Folder"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
    let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit Flux (Ctrl+Alt+Q)"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, None);
    // Win32 requirement so clicking outside the tray popup dismisses it reliably on Windows 11.
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            if let Some(ctx) = TRAY_CTX.get() {
                let cmd = match wparam.0 as i32 {
                    ID_SAVE_REPLAY => Some(DaemonCommand::SaveReplay),
                    ID_TOGGLE_RECORD => Some(DaemonCommand::ToggleRecording),
                    ID_TOGGLE_STREAM => Some(DaemonCommand::ToggleMultistream),
                    ID_TOGGLE_OVERLAY => Some(DaemonCommand::ToggleOverlay),
                    ID_QUIT => {
                        ctx.running.store(false, Ordering::SeqCst);
                        Some(DaemonCommand::Quit)
                    }
                    _ => None,
                };
                if let Some(c) = cmd {
                    let _ = ctx.cmd_tx.try_send(c);
                    if matches!(c, DaemonCommand::Quit) {
                        PostQuitMessage(0);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TRAY_ICON => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP {
                show_context_menu(hwnd);
            } else if ev == WM_LBUTTONDBLCLK {
                let _ = OverlayProcessController::open_studio();
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            if let Some(ctx) = TRAY_CTX.get() {
                match wparam.0 & 0xFFFF {
                    MENU_OPEN_OVERLAY => {
                        let _ = OverlayProcessController::open_studio();
                    }
                    MENU_SAVE_REPLAY => {
                        let _ = ctx.cmd_tx.try_send(DaemonCommand::SaveReplay);
                    }
                    MENU_TOGGLE_RECORD => {
                        let _ = ctx.cmd_tx.try_send(DaemonCommand::ToggleRecording);
                    }
                    MENU_TOGGLE_STREAM => {
                        let _ = ctx.cmd_tx.try_send(DaemonCommand::ToggleMultistream);
                    }
                    MENU_OPEN_FOLDER => {
                        let _ = std::fs::create_dir_all(&ctx.output_dir);
                        let path_h = HSTRING::from(ctx.output_dir.as_os_str());
                        let _ = ShellExecuteW(
                            hwnd,
                            w!("open"),
                            &path_h,
                            None,
                            None,
                            SW_SHOWNORMAL,
                        );
                    }
                    MENU_EXIT => {
                        ctx.running.store(false, Ordering::SeqCst);
                        let _ = ctx.cmd_tx.try_send(DaemonCommand::Quit);
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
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
