use anyhow::{bail, Result};
use crossbeam_channel::Sender;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    VK_F10, VK_F11, VK_F12, VK_Q, VK_Z,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, TranslateMessage, MSG, WM_HOTKEY,
};

pub const ID_SAVE_REPLAY: i32 = 1;
pub const ID_TOGGLE_RECORD: i32 = 2;
pub const ID_TOGGLE_OVERLAY: i32 = 3;
pub const ID_TOGGLE_STREAM: i32 = 4;
pub const ID_QUIT: i32 = 5;

#[derive(Debug, Clone, Copy)]
pub enum DaemonCommand {
    SaveReplay,
    ToggleReplay,
    ToggleRecording,
    ToggleMultistream,
    ToggleOverlay,
    ToggleMicMute,
    ToggleDesktopMute,
    SetReplaySeconds(u32),
    SetPreviewEnabled(bool),
    SetCaptureOutput(u32),
    Quit,
}

pub struct HotkeyManager {
    hwnd: HWND,
    registered_ids: Vec<i32>,
}

impl HotkeyManager {
    pub fn register_defaults(hwnd: HWND) -> Result<Self> {
        let mut registered = Vec::new();
        let bindings = [
            (ID_SAVE_REPLAY, MOD_ALT | MOD_NOREPEAT, VK_F10.0 as u32, "Alt+F10"),
            (ID_TOGGLE_RECORD, MOD_ALT | MOD_NOREPEAT, VK_F11.0 as u32, "Alt+F11"),
            (ID_TOGGLE_STREAM, MOD_ALT | MOD_NOREPEAT, VK_F12.0 as u32, "Alt+F12"),
            (ID_TOGGLE_OVERLAY, MOD_ALT | MOD_NOREPEAT, VK_Z.0 as u32, "Alt+Z"),
            (ID_QUIT, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_Q.0 as u32, "Ctrl+Alt+Q"),
        ];

        for (id, mods, vk, label) in bindings {
            let ok = unsafe { RegisterHotKey(hwnd, id, HOT_KEY_MODIFIERS(mods.0), vk) };
            match ok {
                Ok(()) => {
                    println!("[flux-hotkeys] Registered {label} (id={id})");
                    registered.push(id);
                }
                Err(e) => eprintln!("[flux-hotkeys] Warning: could not bind {label}: {e}"),
            }
        }

        if registered.is_empty() {
            bail!("Failed to register any global hotkeys.");
        }
        Ok(Self {
            hwnd,
            registered_ids: registered,
        })
    }

    pub fn run_message_loop(
        &self,
        running: Arc<AtomicBool>,
        tx: Sender<DaemonCommand>,
    ) -> Result<()> {
        let mut msg = MSG::default();
        while running.load(Ordering::Relaxed) {
            let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
            if ret.0 <= 0 {
                break;
            }
            if msg.message == WM_HOTKEY {
                let cmd = match msg.wParam.0 as i32 {
                    ID_SAVE_REPLAY => Some(DaemonCommand::SaveReplay),
                    ID_TOGGLE_RECORD => Some(DaemonCommand::ToggleRecording),
                    ID_TOGGLE_STREAM => Some(DaemonCommand::ToggleMultistream),
                    ID_TOGGLE_OVERLAY => Some(DaemonCommand::ToggleOverlay),
                    ID_QUIT => {
                        running.store(false, Ordering::SeqCst);
                        Some(DaemonCommand::Quit)
                    }
                    _ => None,
                };
                if let Some(c) = cmd {
                    println!("[flux-hotkeys] Triggered {:?}", c);
                    let _ = tx.try_send(c);
                    if matches!(c, DaemonCommand::Quit) {
                        break;
                    }
                }
            } else {
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
        Ok(())
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        for &id in &self.registered_ids {
            unsafe {
                let _ = UnregisterHotKey(self.hwnd, id);
            }
        }
    }
}
