#![windows_subsystem = "windows"]

mod ipc_client;
mod preview_reader;

use anyhow::Result;
use flux_protocol::{
    DaemonConfigSnapshot, DaemonStateSnapshot, EnumeratedSources, IpcRequest, IpcResponse,
    OverlayAnchor, SceneConfig, SourceItem, SourceKind, StreamPlatform, StreamTargetConfig,
};
use preview_reader::PreviewReader;
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HGLOBAL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
    InvalidateRect, Rectangle, RoundRect, SelectObject, SetBkMode, SetTextColor, DRAW_TEXT_FORMAT,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    HBITMAP, HBRUSH, HDC, HFONT, HPEN, PAINTSTRUCT, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_BACK, VK_ESCAPE, VK_F10,
    VK_F11, VK_F12, VK_RETURN,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW, GetClientRect, GetMessageW,
    GetSystemMetrics, LoadCursorW, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW,
    SendMessageW, SetCursor, SetForegroundWindow, SetTimer, SetWindowLongW, SetWindowPos,
    ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, GWL_STYLE, HTCAPTION, HWND_NOTOPMOST,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_IBEAM, IDI_APPLICATION, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SW_MAXIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL, WM_APP,
    WM_CHAR, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NCLBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_SIZE, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
};

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_IPC_UPDATE: u32 = WM_APP + 10;
const CF_UNICODETEXT: u32 = 13;
const TIMER_PREVIEW: usize = 2; // 50 ms shared-memory sequence poll (only repaints on new frame)

// Crisp OBS Studio flat dark palette (Win32 BGR COLORREF)
const COL_BG: u32 = 0x00181818;         // #181818 backdrop
const COL_HEADER: u32 = 0x001F1F1F;     // #1F1F1F top bar / dock header
const COL_STAGE: u32 = 0x000D0D0D;      // #0D0D0D video canvas
const COL_PANEL: u32 = 0x00242424;      // #242424 dock surface
const COL_CARD: u32 = 0x002B2B2B;       // #2B2B2B nested card
const COL_INPUT: u32 = 0x00151515;      // #151515 stream key input
const COL_BTN: u32 = 0x00363636;        // #363636 neutral button
const COL_BTN_HOVER: u32 = 0x00474747;  // #474747 hover
const COL_BORDER: u32 = 0x003F3F3F;     // #3F3F3F hairline border
const COL_BORDER_HI: u32 = 0x006A6A6A;  // #6A6A6A hover / active border
const COL_STATUS: u32 = 0x00141414;     // #141414 status bar
const COL_TEXT: u32 = 0x00EAEAEA;       // #EAEAEA primary text
const COL_MUTED: u32 = 0x009B9B9B;      // #9B9B9B secondary text
const COL_RED: u32 = 0x002B2BC8;        // #C82B2B Live / Rec / Peak
const COL_RED_HOVER: u32 = 0x003A3ADA;
const COL_YELLOW: u32 = 0x0030C8E6;     // #E6C830 Audio mid-high zone
const COL_GREEN: u32 = 0x004C8B2E;      // #2E8B4C Replay / Active ON
const COL_GREEN_BRIGHT: u32 = 0x005EC040;
const COL_GREEN_HOVER: u32 = 0x005DA13B;
const COL_BLUE: u32 = 0x00D16B2D;       // #2D6BD1 Accent action
const COL_BLUE_HOVER: u32 = 0x00E07B3D;
// Platform brand dots (BGR)
const COL_TWITCH: u32 = 0x00FF4691;
const COL_YOUTUBE: u32 = 0x00303BFF;
const COL_KICK: u32 = 0x0018FC53;

#[derive(Clone, Copy, PartialEq, Eq)]
enum UiMode {
    Studio,   // Fullscreen OBS-grade desktop app with live preview
    Settings, // Clean dedicated Settings page
    SlimBar,  // Sleek 680x48 always-on-top Alt+Z strip
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ButtonId {
    SaveReplay,
    ToggleRec,
    ToggleLive,
    ToggleReplayEnabled,
    TogglePreview,
    ToggleMic,
    ToggleDesk,
    CycleFps,
    CycleBitrate,
    CycleReplaySecs,
    SelectDisplay(u32),
    OpenConfig,
    OpenClips,
    SwitchMode(UiMode),
    Close,
    TargetToggle(usize),
    TargetKeyField(usize),
    TargetShowKey(usize),
    TargetPasteKey(usize),
    TargetClearKey(usize),
    TargetUrlField(usize),
    SetStreamMode(bool),
    SelectService(usize),
    LinkYouTube,
    UnlinkYouTube,
    PasteOAuthClientId,
    ClearOAuthClientId,
    OpenGoogleConsole,
    SelectScene(usize),
    AddScene,
    RemoveScene,
    OpenAddSourceModal,
    CloseAddSourceModal,
    PickSourceKind(SourceKind),
    AddEnumeratedSource(usize),
    AddCustomPreset(usize),
    ToggleSourceVis(usize),
    ToggleSourceLock(usize),
    MoveSourceUp(usize),
    MoveSourceDown(usize),
    DeleteSource(usize),
    CycleSourceProp(usize),
}

struct HitBox {
    id: ButtonId,
    rect: RECT,
}

struct RenderCache {
    mem_dc: HDC,
    mem_bmp: HBITMAP,
    old_bmp: windows::Win32::Graphics::Gdi::HGDIOBJ,
    w: i32,
    h: i32,
    dpi: u32,
    f_sm: HFONT,
    f_md: HFONT,
    f_lg: HFONT,
    f_xl: HFONT,
    brushes: HashMap<u32, HBRUSH>,
    pens: HashMap<u32, HPEN>,
}

unsafe impl Send for RenderCache {}

impl RenderCache {
    fn new() -> Self {
        Self {
            mem_dc: HDC::default(),
            mem_bmp: HBITMAP::default(),
            old_bmp: windows::Win32::Graphics::Gdi::HGDIOBJ::default(),
            w: 0,
            h: 0,
            dpi: 0,
            f_sm: HFONT::default(),
            f_md: HFONT::default(),
            f_lg: HFONT::default(),
            f_xl: HFONT::default(),
            brushes: HashMap::with_capacity(24),
            pens: HashMap::with_capacity(16),
        }
    }

    unsafe fn ensure_target(&mut self, hdc_screen: HDC, w: i32, h: i32, dpi: u32) {
        if self.mem_dc.0.is_null() {
            self.mem_dc = CreateCompatibleDC(hdc_screen);
            SetBkMode(self.mem_dc, TRANSPARENT);
        }
        if self.w != w || self.h != h || self.mem_bmp.0.is_null() {
            if !self.mem_bmp.0.is_null() {
                SelectObject(self.mem_dc, self.old_bmp);
                let _ = DeleteObject(self.mem_bmp);
            }
            self.mem_bmp = CreateCompatibleBitmap(hdc_screen, w, h);
            self.old_bmp = SelectObject(self.mem_dc, self.mem_bmp);
            self.w = w;
            self.h = h;
        }
        if self.dpi != dpi || self.f_sm.0.is_null() {
            for f in [self.f_sm, self.f_md, self.f_lg, self.f_xl] {
                if !f.0.is_null() {
                    let _ = DeleteObject(f);
                }
            }
            // Negative height = exact character em height (crisp ClearType on Windows 11 HiDPI)
            self.f_sm = CreateFontW(-s(12, dpi), 0, 0, 0, 400, 0, 0, 0, 0, 0, 0, 5, 0, w!("Segoe UI"));
            self.f_md = CreateFontW(-s(13, dpi), 0, 0, 0, 500, 0, 0, 0, 0, 0, 0, 5, 0, w!("Segoe UI"));
            self.f_lg = CreateFontW(-s(16, dpi), 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 5, 0, w!("Segoe UI"));
            self.f_xl = CreateFontW(-s(20, dpi), 0, 0, 0, 700, 0, 0, 0, 0, 0, 0, 5, 0, w!("Segoe UI"));
            self.dpi = dpi;
        }
    }

    unsafe fn brush(&mut self, col: u32) -> HBRUSH {
        *self.brushes.entry(col).or_insert_with(|| CreateSolidBrush(COLORREF(col)))
    }

    unsafe fn pen(&mut self, col: u32) -> HPEN {
        *self.pens.entry(col).or_insert_with(|| CreatePen(PS_SOLID, 1, COLORREF(col)))
    }
}

enum BgJob {
    Send { req: IpcRequest, toast: Option<String>, refresh_cfg: bool },
    RefreshConfig,
    ListSources,
}

struct UiState {
    mode: UiMode,
    dpi: u32,
    hover: Option<ButtonId>,
    pressed: Option<ButtonId>,
    tracking_leave: bool,
    status: Option<DaemonStateSnapshot>,
    config: Option<DaemonConfigSnapshot>,
    preview: Option<PreviewReader>,
    preview_on: bool,
    show_key: [bool; 8],
    editing_target: Option<usize>,
    editing_url: bool,
    add_source_open: bool,
    add_source_kind: SourceKind,
    enum_sources: EnumeratedSources,
    toast: Option<(String, bool, std::time::Instant)>,
    last_seen_notice_seq: u64,
    optimistic_guard_until: Option<std::time::Instant>,
    hitboxes: Vec<HitBox>,
}

static STATE: std::sync::OnceLock<Arc<Mutex<UiState>>> = std::sync::OnceLock::new();
static IPC_TX: std::sync::OnceLock<mpsc::Sender<BgJob>> = std::sync::OnceLock::new();
static RENDER_CACHE: std::sync::OnceLock<Mutex<RenderCache>> = std::sync::OnceLock::new();
static UI_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn ui() -> &'static Arc<Mutex<UiState>> {
    STATE.get_or_init(|| {
        Arc::new(Mutex::new(UiState {
            mode: UiMode::Studio,
            dpi: 96,
            hover: None,
            pressed: None,
            tracking_leave: false,
            status: None,
            config: None,
            preview: PreviewReader::try_open(),
            preview_on: true,
            show_key: [false; 8],
            editing_target: None,
            editing_url: false,
            add_source_open: false,
            add_source_kind: SourceKind::DisplayCapture,
            enum_sources: EnumeratedSources::default(),
            toast: None,
            last_seen_notice_seq: 0,
            optimistic_guard_until: None,
            hitboxes: Vec::new(),
        }))
    })
}

fn cache() -> &'static Mutex<RenderCache> {
    RENDER_CACHE.get_or_init(|| Mutex::new(RenderCache::new()))
}

fn notify_ui_redraw() {
    let raw = UI_HWND.load(std::sync::atomic::Ordering::Acquire);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_APP_IPC_UPDATE, WPARAM(0), LPARAM(0));
        }
    }
}

fn s(px: i32, dpi: u32) -> i32 {
    ((px as i64 * dpi as i64) / 96) as i32
}

fn fmt_hms(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let sc = secs % 60;
    format!("{h:02}:{m:02}:{sc:02}")
}

fn set_toast(msg: impl Into<String>) {
    if let Ok(mut g) = ui().lock() {
        g.toast = Some((msg.into(), false, std::time::Instant::now()));
    }
}

fn set_toast_err(msg: impl Into<String>) {
    if let Ok(mut g) = ui().lock() {
        g.toast = Some((msg.into(), true, std::time::Instant::now()));
    }
}

fn arm_optimistic_guard() {
    if let Ok(mut g) = ui().lock() {
        g.optimistic_guard_until = Some(std::time::Instant::now() + std::time::Duration::from_millis(650));
    }
}

/// Merges a daemon status snapshot into `UiState` without letting stale polls overwrite
/// in-flight optimistic toggles — while immediately honoring any new daemon notice or error.
fn apply_daemon_status(mut st: DaemonStateSnapshot, force_redraw: bool) {
    let changed = {
        let Ok(mut g) = ui().lock() else { return };
        let mut saw_notice = false;
        if st.last_notice_seq > g.last_seen_notice_seq {
            g.last_seen_notice_seq = st.last_notice_seq;
            if !st.last_notice.is_empty() {
                g.toast = Some((st.last_notice.clone(), st.last_notice_is_error, std::time::Instant::now()));
            }
            // Real daemon outcome arrived: snap immediately to authoritative state!
            g.optimistic_guard_until = None;
            saw_notice = true;
        }
        let guard_active = g
            .optimistic_guard_until
            .map(|t| std::time::Instant::now() < t)
            .unwrap_or(false);
        if guard_active {
            if let Some(ref prev) = g.status {
                st.recording_active = prev.recording_active;
                st.streaming_active = prev.streaming_active;
                st.replay_enabled = prev.replay_enabled;
                st.mic_muted = prev.mic_muted;
                st.desktop_muted = prev.desktop_muted;
                st.preview_enabled = g.preview_on;
            }
        } else {
            g.optimistic_guard_until = None;
            g.preview_on = st.preview_enabled;
        }
        let prev_lvl = g.status.as_ref().map(|x| x.desktop_audio_level).unwrap_or(-1.0);
        let prev_rec = g.status.as_ref().map(|x| (x.recording_active, x.recording_pending, x.streaming_active, x.streaming_secs, x.replay_enabled, x.ring_segments));
        let prev_cpu = g.status.as_ref().map(|x| x.process_cpu_pct.to_bits()).unwrap_or(0);
        let cur_rec = Some((st.recording_active, st.recording_pending, st.streaming_active, st.streaming_secs, st.replay_enabled, st.ring_segments));
        let did_change = force_redraw
            || saw_notice
            || (st.desktop_audio_level - prev_lvl).abs() > 0.015
            || cur_rec != prev_rec
            || st.process_cpu_pct.to_bits() != prev_cpu
            || g.status.is_none();
        g.status = Some(st);
        did_change
    };
    if changed {
        notify_ui_redraw();
    }
}

fn start_ipc_worker() {
    let (tx, rx) = mpsc::channel::<BgJob>();
    let _ = IPC_TX.set(tx);
    std::thread::Builder::new()
        .name("flux-ui-ipc".into())
        .spawn(move || {
            // Immediate initial fetch so window opens populated without blocking main thread
            if let Ok(IpcResponse::Status(st)) = ipc_client::send_request(&IpcRequest::GetStatus) {
                if let Ok(mut g) = ui().lock() {
                    g.last_seen_notice_seq = st.last_notice_seq;
                    g.preview_on = st.preview_enabled;
                    g.status = Some(st);
                }
            }
            if let Ok(IpcResponse::Config(cfg)) = ipc_client::send_request(&IpcRequest::GetConfig) {
                if let Ok(mut g) = ui().lock() {
                    g.config = Some(cfg);
                }
            }
            notify_ui_redraw();

            loop {
                match rx.recv_timeout(std::time::Duration::from_millis(160)) {
                    Ok(BgJob::Send { req, toast, refresh_cfg }) => {
                        match ipc_client::send_request(&req) {
                            Ok(IpcResponse::Ack { ok: true, message }) => {
                                let text = toast.unwrap_or(message);
                                if !text.is_empty() {
                                    set_toast(text);
                                }
                            }
                            Ok(IpcResponse::Ack { ok: false, message }) => {
                                if let Ok(mut g) = ui().lock() {
                                    g.optimistic_guard_until = None;
                                }
                                set_toast_err(message);
                            }
                            Ok(IpcResponse::Error { message }) => {
                                if let Ok(mut g) = ui().lock() {
                                    g.optimistic_guard_until = None;
                                }
                                set_toast_err(format!("Error: {message}"));
                            }
                            Err(e) => {
                                if let Ok(mut g) = ui().lock() {
                                    g.optimistic_guard_until = None;
                                }
                                set_toast_err(format!("Daemon offline: {e}"));
                            }
                            _ => {}
                        }
                        if refresh_cfg {
                            if let Ok(IpcResponse::Config(cfg)) = ipc_client::send_request(&IpcRequest::GetConfig) {
                                if let Ok(mut g) = ui().lock() {
                                    g.config = Some(cfg);
                                }
                            }
                        }
                        if let Ok(IpcResponse::Status(st)) = ipc_client::send_request(&IpcRequest::GetStatus) {
                            apply_daemon_status(st, true);
                        } else {
                            notify_ui_redraw();
                        }
                    }
                    Ok(BgJob::RefreshConfig) => {
                        if let Ok(IpcResponse::Config(cfg)) = ipc_client::send_request(&IpcRequest::GetConfig) {
                            if let Ok(mut g) = ui().lock() {
                                g.config = Some(cfg);
                            }
                            notify_ui_redraw();
                        }
                    }
                    Ok(BgJob::ListSources) => {
                        if let Ok(IpcResponse::AvailableSources(es)) =
                            ipc_client::send_request(&IpcRequest::ListAvailableSources)
                        {
                            if let Ok(mut g) = ui().lock() {
                                g.enum_sources = es;
                            }
                            notify_ui_redraw();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let need_cfg = ui().lock().ok().map(|g| g.config.is_none()).unwrap_or(false);
                        if need_cfg {
                            if let Ok(IpcResponse::Config(cfg)) = ipc_client::send_request(&IpcRequest::GetConfig) {
                                if let Ok(mut g) = ui().lock() {
                                    g.config = Some(cfg);
                                }
                            }
                        }
                        if let Ok(IpcResponse::Status(st)) = ipc_client::send_request(&IpcRequest::GetStatus) {
                            apply_daemon_status(st, false);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .ok();
}

fn refresh_config() {
    if let Some(tx) = IPC_TX.get() {
        let _ = tx.send(BgJob::RefreshConfig);
    }
}

fn refresh_enum_sources() {
    if let Some(tx) = IPC_TX.get() {
        let _ = tx.send(BgJob::ListSources);
    }
}

fn source_kind_color(k: SourceKind) -> u32 {
    match k {
        SourceKind::DisplayCapture => 0x00E5B43C,     // cyan-blue
        SourceKind::WindowCapture => 0x00E675A8,      // violet
        SourceKind::GameCapture => 0x003BA6FF,        // amber-orange
        SourceKind::AudioOutputCapture => 0x005EC040, // emerald
        SourceKind::AudioInputCapture => 0x008AE070,  // light green
        SourceKind::TextOverlay => 0x0030C8E6,        // yellow
        SourceKind::ImageOverlay => 0x00FF9648,       // sky blue
        SourceKind::ColorSource => 0x009B9B9B,        // slate
    }
}

fn source_kind_name(k: SourceKind) -> &'static str {
    match k {
        SourceKind::DisplayCapture => "Display Capture",
        SourceKind::WindowCapture => "Window Capture",
        SourceKind::GameCapture => "Game Capture",
        SourceKind::AudioOutputCapture => "Audio Output",
        SourceKind::AudioInputCapture => "Audio Input (Mic)",
        SourceKind::TextOverlay => "Text Overlay",
        SourceKind::ImageOverlay => "Image Overlay",
        SourceKind::ColorSource => "Color Source",
    }
}

fn parse_hex_bgr(hex: &str, fallback: u32) -> u32 {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 {
        return fallback;
    }
    let Ok(r) = u8::from_str_radix(&h[0..2], 16) else { return fallback };
    let Ok(g) = u8::from_str_radix(&h[2..4], 16) else { return fallback };
    let Ok(b) = u8::from_str_radix(&h[4..6], 16) else { return fallback };
    ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
}

fn next_anchor(a: OverlayAnchor) -> OverlayAnchor {
    match a {
        OverlayAnchor::TopLeft => OverlayAnchor::TopRight,
        OverlayAnchor::TopRight => OverlayAnchor::BottomRight,
        OverlayAnchor::BottomRight => OverlayAnchor::BottomLeft,
        OverlayAnchor::BottomLeft => OverlayAnchor::Center,
        OverlayAnchor::Center => OverlayAnchor::Full,
        OverlayAnchor::Full => OverlayAnchor::TopLeft,
    }
}

fn new_source_id(prefix: &str) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{prefix}-{ms}")
}

fn send_req(req: IpcRequest, toast_on_ok: Option<&str>) {
    if let Some(tx) = IPC_TX.get() {
        let _ = tx.send(BgJob::Send {
            req,
            toast: toast_on_ok.map(|s| s.to_string()),
            refresh_cfg: false,
        });
    }
}

fn send_req_cfg(req: IpcRequest, toast_on_ok: Option<&str>) {
    if let Some(tx) = IPC_TX.get() {
        let _ = tx.send(BgJob::Send {
            req,
            toast: toast_on_ok.map(|s| s.to_string()),
            refresh_cfg: true,
        });
    }
}

fn save_target(idx: usize, t: StreamTargetConfig, toast: &str) {
    let req = IpcRequest::SetStreamTarget {
        index: idx,
        enabled: t.enabled,
        ingest_url: t.ingest_url,
        stream_key: t.stream_key,
    };
    send_req_cfg(req, Some(toast));
}

fn read_clipboard_text(hwnd: HWND) -> Option<String> {
    unsafe {
        if OpenClipboard(hwnd).is_err() {
            return None;
        }
        let result = (|| {
            let h = GetClipboardData(CF_UNICODETEXT).ok()?;
            let hg = HGLOBAL(h.0);
            let ptr = GlobalLock(hg) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            while *ptr.add(len) != 0 && len < 2048 {
                len += 1;
            }
            let st = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            let _ = GlobalUnlock(hg);
            let trimmed = st.trim().to_string();
            if trimmed.is_empty() { None } else { Some(trimmed) }
        })();
        let _ = CloseClipboard();
        result
    }
}

fn open_path(hwnd: HWND, target: &str) {
    let h = HSTRING::from(target);
    unsafe {
        let _ = ShellExecuteW(hwnd, w!("open"), &h, None, None, SW_SHOWNORMAL);
    }
}

fn main() -> Result<()> {
    let start_slim = std::env::args().any(|a| a == "--slim");
    if !start_slim {
        if let Ok(existing) = unsafe { FindWindowW(w!("FluxStudioNativeClass"), None) } {
            if !existing.0.is_null() {
                unsafe {
                    let _ = ShowWindow(existing, SW_RESTORE);
                    let _ = SetForegroundWindow(existing);
                }
                return Ok(());
            }
        }
    }
    let start_mode = if start_slim {
        UiMode::SlimBar
    } else {
        UiMode::Studio
    };
    if let Ok(mut g) = ui().lock() {
        g.mode = start_mode;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    start_ipc_worker();

    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let hicon = LoadIconW(hinst, PCWSTR(1usize as *const u16))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))?;
        let cls = w!("FluxStudioNativeClass");
        RegisterClassW(&WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hIcon: hicon,
            lpszClassName: cls,
            ..Default::default()
        });

        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        let hwnd = if start_mode == UiMode::Studio {
            CreateWindowExW(
                Default::default(),
                cls,
                w!("Flux Studio"),
                WS_OVERLAPPEDWINDOW,
                (sw - 1280).max(0) / 2,
                (sh - 760).max(0) / 2,
                1280.min(sw),
                760.min(sh),
                HWND::default(),
                None,
                hinst,
                None,
            )?
        } else {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                cls,
                w!("Flux Overlay"),
                WS_POPUP,
                (sw - 680) / 2,
                14,
                680,
                48,
                HWND::default(),
                None,
                hinst,
                None,
            )?
        };

        let dpi = GetDpiForWindow(hwnd).max(96);
        if let Ok(mut g) = ui().lock() {
            g.dpi = dpi;
        }
        UI_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Release);
        apply_window_mode(hwnd, start_mode, dpi);
        SetTimer(hwnd, TIMER_PREVIEW, 50, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

fn apply_window_mode(hwnd: HWND, mode: UiMode, dpi: u32) {
    unsafe {
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        match mode {
            UiMode::Studio | UiMode::Settings => {
                SetWindowLongW(hwnd, GWL_STYLE, WS_OVERLAPPEDWINDOW.0 as i32);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    sw,
                    sh,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
            UiMode::SlimBar => {
                let w = s(680, dpi);
                let h = s(48, dpi);
                SetWindowLongW(hwnd, GWL_STYLE, WS_POPUP.0 as i32);
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    (sw - w) / 2,
                    s(14, dpi),
                    w,
                    h,
                    SWP_FRAMECHANGED,
                );
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = SetForegroundWindow(hwnd);
            }
        }
        let _ = InvalidateRect(hwnd, None, true);
    }
}

unsafe fn draw_rect(hdc: HDC, r: RECT, fill: u32, border: u32) {
    let mut rc = cache().lock().unwrap();
    let pen = rc.pen(border);
    let brush = rc.brush(fill);
    let op = SelectObject(hdc, pen);
    let ob = SelectObject(hdc, brush);
    let _ = Rectangle(hdc, r.left, r.top, r.right, r.bottom);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
}

unsafe fn draw_round_rect(hdc: HDC, r: RECT, radius: i32, fill: u32, border: u32) {
    let mut rc = cache().lock().unwrap();
    let pen = rc.pen(border);
    let brush = rc.brush(fill);
    let op = SelectObject(hdc, pen);
    let ob = SelectObject(hdc, brush);
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
}

unsafe fn draw_dot(hdc: HDC, cx: i32, cy: i32, r: i32, color: u32) {
    let mut rc = cache().lock().unwrap();
    let pen = rc.pen(color);
    let brush = rc.brush(color);
    let op = SelectObject(hdc, pen);
    let ob = SelectObject(hdc, brush);
    let _ = Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
    SelectObject(hdc, op);
    SelectObject(hdc, ob);
}

unsafe fn draw_text(hdc: HDC, mut r: RECT, text: &str, color: u32, align: DRAW_TEXT_FORMAT) {
    SetTextColor(hdc, COLORREF(color));
    let mut w: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(
        hdc,
        &mut w,
        &mut r,
        align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
}

unsafe fn draw_btn(
    hdc: HDC,
    hits: &mut Vec<HitBox>,
    id: ButtonId,
    r: RECT,
    label: &str,
    base: u32,
    hover_col: u32,
    hover: Option<ButtonId>,
    radius: i32,
) {
    let is_h = hover == Some(id);
    draw_round_rect(
        hdc,
        r,
        radius,
        if is_h { hover_col } else { base },
        if is_h { COL_BORDER_HI } else { COL_BORDER },
    );
    draw_text(hdc, r, label, COL_TEXT, DT_CENTER);
    hits.push(HitBox { id, rect: r });
}

/// Draws a live OBS-style segmented horizontal peak meter (green -> yellow -> red).
unsafe fn draw_audio_meter(hdc: HDC, r: RECT, level: f32, muted: bool, gap: i32) {
    draw_rect(hdc, r, COL_INPUT, COL_BORDER);
    if muted {
        return;
    }
    let inner_w = (r.right - r.left - 2).max(1);
    let segs = 24;
    let seg_w = ((inner_w - gap * (segs - 1)) / segs).max(2);
    // Boost perceptual curve slightly so normal game audio fills mid green-yellow zone nicely
    let lit = ((level.sqrt().clamp(0.0, 1.0)) * segs as f32).round() as i32;
    for i in 0..segs {
        let sx = r.left + 1 + i * (seg_w + gap);
        let sr = RECT {
            left: sx,
            top: r.top + 1,
            right: (sx + seg_w).min(r.right - 1),
            bottom: r.bottom - 1,
        };
        let col = if i < lit {
            if i < 15 {
                COL_GREEN_BRIGHT
            } else if i < 20 {
                COL_YELLOW
            } else {
                COL_RED
            }
        } else {
            0x001D1D1D
        };
        draw_rect(hdc, sr, col, col);
    }
}

fn mask_key(key: &str, show: bool) -> String {
    if key.is_empty() {
        return "Click to type or use Paste Key".into();
    }
    if show {
        return key.to_string();
    }
    if key.len() <= 6 {
        return "*".repeat(key.len());
    }
    format!("{}****{}", "*".repeat((key.len() - 4).min(18)), &key[key.len() - 4..])
}

fn platform_color(p: StreamPlatform) -> u32 {
    match p {
        StreamPlatform::Twitch => COL_TWITCH,
        StreamPlatform::YouTube => COL_YOUTUBE,
        StreamPlatform::Kick => COL_KICK,
        StreamPlatform::Custom => COL_BLUE,
    }
}

unsafe fn paint_all(hwnd: HWND, hdc_screen: HDC) {
    let mut cr = RECT::default();
    let _ = GetClientRect(hwnd, &mut cr);
    let cw = (cr.right - cr.left).max(1);
    let ch = (cr.bottom - cr.top).max(1);

    let (mode, dpi, hover, snap, cfg, show_key, editing_target, editing_url, add_open, add_kind, enum_src, toast, prev_on) = {
        let g = ui().lock().unwrap();
        let active_toast = g.toast.as_ref().and_then(|(m, is_err, ts)| {
            let ttl = if *is_err { 6 } else { 4 };
            if ts.elapsed().as_secs() < ttl { Some((m.clone(), *is_err)) } else { None }
        });
        (
            g.mode,
            g.dpi,
            g.hover,
            g.status.clone(),
            g.config.clone(),
            g.show_key,
            g.editing_target,
            g.editing_url,
            g.add_source_open,
            g.add_source_kind,
            g.enum_sources.clone(),
            active_toast,
            g.preview_on,
        )
    };

    // Reuse persistent cached backbuffer bitmap + ClearType fonts + brushes/pens
    let (mem_dc, f_sm, f_md, f_lg, f_xl, bg_b) = {
        let mut rc = cache().lock().unwrap();
        rc.ensure_target(hdc_screen, cw, ch, dpi);
        let bg = rc.brush(COL_BG);
        (rc.mem_dc, rc.f_sm, rc.f_md, rc.f_lg, rc.f_xl, bg)
    };
    FillRect(mem_dc, &cr, bg_b);
    let old_f = SelectObject(mem_dc, f_md);

    let mut hits = Vec::with_capacity(48);

    let rec = snap.as_ref().map(|x| x.recording_active).unwrap_or(false);
    let rec_pending = snap.as_ref().map(|x| x.recording_pending).unwrap_or(false);
    let live = snap.as_ref().map(|x| x.streaming_active).unwrap_or(false);
    let rep_on = snap.as_ref().map(|x| x.replay_enabled).unwrap_or(true);
    let mic_m = snap.as_ref().map(|x| x.mic_muted).unwrap_or(false);
    let desk_m = snap.as_ref().map(|x| x.desktop_muted).unwrap_or(false);
    let desk_lvl = snap.as_ref().map(|x| x.desktop_audio_level).unwrap_or(0.0);
    let _rec_secs = snap.as_ref().map(|x| x.recording_secs).unwrap_or(0);
    let live_secs = snap.as_ref().map(|x| x.streaming_secs).unwrap_or(0);
    let cap_w = snap.as_ref().map(|x| x.capture_width).unwrap_or(0);
    let cap_h = snap.as_ref().map(|x| x.capture_height).unwrap_or(0);
    let fps = snap.as_ref().map(|x| x.fps).or_else(|| cfg.as_ref().map(|c| c.fps)).unwrap_or(60);
    let kbps = snap.as_ref().map(|x| x.bitrate_kbps).or_else(|| cfg.as_ref().map(|c| c.bitrate_kbps)).unwrap_or(15000);
    let rep_secs = snap.as_ref().map(|x| x.replay_seconds).or_else(|| cfg.as_ref().map(|c| c.replay_duration_secs)).unwrap_or(30);
    let out_idx = cfg.as_ref().map(|c| c.output_index).unwrap_or(0);
    let cpu_pct = snap.as_ref().map(|x| x.process_cpu_pct).unwrap_or(0.0);
    let ws_mb = snap.as_ref().map(|x| x.working_set_mb).unwrap_or(0.0);
    let priv_mb = snap.as_ref().map(|x| x.private_ram_mb).unwrap_or(0.0);
    let ring_segs = snap.as_ref().map(|x| x.ring_segments).unwrap_or(0);
    let dropped = snap.as_ref().map(|x| x.dropped_frames_total).unwrap_or(0);
    let free_gb = snap.as_ref().map(|x| x.free_disk_gb).unwrap_or(0.0);
    let rad = s(6, dpi);

    match mode {
        UiMode::SlimBar => {
            draw_rect(mem_dc, RECT { left: 0, top: 0, right: cw, bottom: ch }, COL_BG, COL_BORDER);
            let h = s(32, dpi);
            let y = (ch - h) / 2;
            SelectObject(mem_dc, f_md);
            draw_btn(mem_dc, &mut hits, ButtonId::SaveReplay, RECT { left: s(8, dpi), top: y, right: s(126, dpi), bottom: y + h }, "Save Replay", COL_GREEN, COL_GREEN_HOVER, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::ToggleRec, RECT { left: s(134, dpi), top: y, right: s(236, dpi), bottom: y + h }, if rec { "Stop Rec" } else { "Record" }, if rec { COL_RED } else { COL_BTN }, if rec { COL_RED_HOVER } else { COL_BTN_HOVER }, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::ToggleLive, RECT { left: s(244, dpi), top: y, right: s(350, dpi), bottom: y + h }, if live { "Stop Live" } else { "Go Live" }, if live { COL_RED } else { COL_BTN }, if live { COL_RED_HOVER } else { COL_BTN_HOVER }, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::ToggleMic, RECT { left: s(358, dpi), top: y, right: s(468, dpi), bottom: y + h }, if mic_m { "Mic: MUTED" } else { "Mic: ON" }, if mic_m { COL_RED } else { COL_BTN }, if mic_m { COL_RED_HOVER } else { COL_BTN_HOVER }, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::SwitchMode(UiMode::Studio), RECT { left: s(476, dpi), top: y, right: s(608, dpi), bottom: y + h }, "Open Studio", COL_BLUE, COL_BLUE_HOVER, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::Close, RECT { left: s(616, dpi), top: y, right: cw - s(8, dpi), bottom: y + h }, "Esc", COL_BTN, COL_BTN_HOVER, hover, rad);
        }
        UiMode::Studio | UiMode::Settings => {
            let pad = s(10, dpi);
            let hdr_h = s(50, dpi);
            let status_h = s(30, dpi);

            // === TOP HEADER BAR ===
            draw_rect(mem_dc, RECT { left: 0, top: 0, right: cw, bottom: hdr_h }, COL_HEADER, COL_BORDER);
            draw_dot(mem_dc, pad + s(12, dpi), hdr_h / 2, s(7, dpi), if live { COL_RED } else { COL_GREEN });
            SelectObject(mem_dc, f_lg);
            draw_text(mem_dc, RECT { left: pad + s(28, dpi), top: 0, right: s(195, dpi), bottom: hdr_h }, "FLUX STUDIO", COL_TEXT, DT_LEFT);

            // Studio | Settings view tabs
            SelectObject(mem_dc, f_md);
            let ty = (hdr_h - s(30, dpi)) / 2;
            let th = s(30, dpi);
            let mut tx = s(196, dpi);
            draw_btn(mem_dc, &mut hits, ButtonId::SwitchMode(UiMode::Studio), RECT { left: tx, top: ty, right: tx + s(82, dpi), bottom: ty + th }, "Studio", if mode == UiMode::Studio { COL_BLUE } else { COL_CARD }, if mode == UiMode::Studio { COL_BLUE_HOVER } else { COL_BTN_HOVER }, hover, s(5, dpi));
            tx += s(88, dpi);
            draw_btn(mem_dc, &mut hits, ButtonId::SwitchMode(UiMode::Settings), RECT { left: tx, top: ty, right: tx + s(90, dpi), bottom: ty + th }, "Settings", if mode == UiMode::Settings { COL_BLUE } else { COL_CARD }, if mode == UiMode::Settings { COL_BLUE_HOVER } else { COL_BTN_HOVER }, hover, s(5, dpi));
            tx += s(104, dpi);

            // Live status pills (no ticking timer on recording — controlled strictly by Start/Stop)
            SelectObject(mem_dc, f_sm);
            let pill_h = s(24, dpi);
            let pill_y = (hdr_h - pill_h) / 2;
            let live_lbl = if live { format!("LIVE {}", fmt_hms(live_secs)) } else { "STREAM OFF".into() };
            let rec_lbl = if rec && rec_pending { "REC (WAIT)" } else if rec { "RECORDING" } else { "REC OFF" };
            for (txt, col, w_px) in [
                (live_lbl.as_str(), if live { COL_RED } else { COL_CARD }, 110),
                (rec_lbl, if rec && rec_pending { 0x001D6E96 } else if rec { COL_RED } else { COL_CARD }, 104),
                (if rep_on { "REPLAY ON" } else { "REPLAY OFF" }, if rep_on { COL_GREEN } else { COL_CARD }, 96),
            ] {
                let pw = s(w_px, dpi);
                draw_round_rect(mem_dc, RECT { left: tx, top: pill_y, right: tx + pw, bottom: pill_y + pill_h }, s(4, dpi), col, COL_BORDER);
                draw_text(mem_dc, RECT { left: tx, top: pill_y, right: tx + pw, bottom: pill_y + pill_h }, txt, COL_TEXT, DT_CENTER);
                tx += pw + s(8, dpi);
            }

            // Right header buttons
            SelectObject(mem_dc, f_md);
            let bh = s(30, dpi);
            let by = (hdr_h - bh) / 2;
            let mut rx = cw - pad;
            let hb_close = RECT { left: rx - s(108, dpi), top: by, right: rx, bottom: by + bh }; rx = hb_close.left - s(8, dpi);
            let hb_slim = RECT { left: rx - s(134, dpi), top: by, right: rx, bottom: by + bh }; rx = hb_slim.left - s(8, dpi);
            let hb_clips = RECT { left: rx - s(102, dpi), top: by, right: rx, bottom: by + bh };
            draw_btn(mem_dc, &mut hits, ButtonId::Close, hb_close, "Hide to Tray", COL_BTN, COL_BTN_HOVER, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::SwitchMode(UiMode::SlimBar), hb_slim, "Slim Bar (Alt+Z)", COL_BTN, COL_BTN_HOVER, hover, rad);
            draw_btn(mem_dc, &mut hits, ButtonId::OpenClips, hb_clips, "Clips Folder", COL_BTN, COL_BTN_HOVER, hover, rad);

            if let Some((ref msg, is_err)) = toast {
                SelectObject(mem_dc, f_sm);
                let tr = RECT { left: tx + s(6, dpi), top: 0, right: hb_clips.left - s(10, dpi), bottom: hdr_h };
                if tr.right > tr.left + s(60, dpi) {
                    draw_text(mem_dc, tr, msg, if is_err { 0x006A6AFF } else { 0x0080E890 }, DT_CENTER);
                }
            }

            let body_top = hdr_h + pad;
            let body_bottom = ch - status_h - pad;

            if mode == UiMode::Settings {
                // === DEDICATED CLEAN SETTINGS PAGE ===
                let card_w = (cw - 2 * pad).min(s(880, dpi));
                let cx = (cw - card_w) / 2;
                let cy = body_top + s(12, dpi);
                let ch_card = (body_bottom - cy).min(s(570, dpi));
                let cr_s = RECT { left: cx, top: cy, right: cx + card_w, bottom: cy + ch_card };
                draw_round_rect(mem_dc, cr_s, s(8, dpi), COL_PANEL, COL_BORDER);
                let sh = RECT { left: cr_s.left, top: cr_s.top, right: cr_s.right, bottom: cr_s.top + s(44, dpi) };
                draw_rect(mem_dc, sh, COL_HEADER, COL_BORDER);
                SelectObject(mem_dc, f_lg);
                draw_text(mem_dc, RECT { left: sh.left + s(20, dpi), top: sh.top, right: sh.right - s(20, dpi), bottom: sh.bottom }, "Flux Settings", COL_TEXT, DT_LEFT);

                let oauth_cid = cfg.as_ref().map(|c| c.google_oauth_client_id.as_str()).unwrap_or("");
                let oauth_desc = if oauth_cid.is_empty() {
                    "Not set — paste Desktop App Client ID to enable 'Link Google Account'".to_string()
                } else {
                    let short = if oauth_cid.len() > 28 { format!("{}...{}", &oauth_cid[..14], &oauth_cid[oauth_cid.len()-12..]) } else { oauth_cid.to_string() };
                    format!("Configured: {short}")
                };
                let rows = [
                    ("Target Capture FPS", format!("{fps} fps (restart Flux to apply)"), ButtonId::CycleFps, format!("Switch to {}", if fps >= 60 { 30 } else { 60 })),
                    ("Video Bitrate (CBR)", format!("{kbps} kbps ({:.1} Mbps, restart to apply)", kbps as f64 / 1000.0), ButtonId::CycleBitrate, "Cycle Bitrate".to_string()),
                    ("Instant Replay Buffer", format!("{rep_secs} seconds ({ring_segs} active {})", if ring_segs == 1 { "frag" } else { "frags" }), ButtonId::CycleReplaySecs, "Cycle Length".to_string()),
                    ("Active Monitor / Output", format!("Display {out_idx} ({}x{})", cap_w, cap_h), ButtonId::SelectDisplay(if out_idx == 0 { 1 } else { 0 }), format!("Switch to Display {}", if out_idx == 0 { 1 } else { 0 })),
                    ("Live Video Preview", if prev_on { "ON (GPU downscale, <=20 fps, 0% when closed)".into() } else { "PAUSED (0% preview overhead)".into() }, ButtonId::TogglePreview, if prev_on { "Pause Preview".into() } else { "Enable Preview".into() }),
                    ("Google OAuth Client ID (YouTube)", oauth_desc, ButtonId::PasteOAuthClientId, "Paste Client ID".to_string()),
                ];
                let mut ry = sh.bottom + s(16, dpi);
                for (title, desc, btn_id, btn_lbl) in rows {
                    let row_r = RECT { left: cr_s.left + s(20, dpi), top: ry, right: cr_s.right - s(20, dpi), bottom: ry + s(58, dpi) };
                    draw_round_rect(mem_dc, row_r, s(6, dpi), COL_CARD, COL_BORDER);
                    SelectObject(mem_dc, f_md);
                    let right_pad = if btn_id == ButtonId::PasteOAuthClientId { s(310, dpi) } else { s(210, dpi) };
                    draw_text(mem_dc, RECT { left: row_r.left + s(16, dpi), top: row_r.top + s(6, dpi), right: row_r.right - right_pad, bottom: row_r.top + s(30, dpi) }, title, COL_TEXT, DT_LEFT);
                    SelectObject(mem_dc, f_sm);
                    draw_text(mem_dc, RECT { left: row_r.left + s(16, dpi), top: row_r.top + s(28, dpi), right: row_r.right - right_pad, bottom: row_r.bottom - s(6, dpi) }, &desc, COL_MUTED, DT_LEFT);
                    SelectObject(mem_dc, f_md);
                    if btn_id == ButtonId::PasteOAuthClientId {
                        draw_btn(mem_dc, &mut hits, ButtonId::OpenGoogleConsole, RECT { left: row_r.right - s(296, dpi), top: row_r.top + s(12, dpi), right: row_r.right - s(206, dpi), bottom: row_r.bottom - s(12, dpi) }, "Console", COL_BTN, COL_BTN_HOVER, hover, rad);
                        draw_btn(mem_dc, &mut hits, ButtonId::PasteOAuthClientId, RECT { left: row_r.right - s(200, dpi), top: row_r.top + s(12, dpi), right: row_r.right - s(76, dpi), bottom: row_r.bottom - s(12, dpi) }, "Paste ID", COL_BLUE, COL_BLUE_HOVER, hover, rad);
                        draw_btn(mem_dc, &mut hits, ButtonId::ClearOAuthClientId, RECT { left: row_r.right - s(70, dpi), top: row_r.top + s(12, dpi), right: row_r.right - s(14, dpi), bottom: row_r.bottom - s(12, dpi) }, "Clear", COL_BTN, COL_BTN_HOVER, hover, rad);
                    } else {
                        draw_btn(mem_dc, &mut hits, btn_id, RECT { left: row_r.right - s(192, dpi), top: row_r.top + s(12, dpi), right: row_r.right - s(14, dpi), bottom: row_r.bottom - s(12, dpi) }, &btn_lbl, COL_BTN, COL_BTN_HOVER, hover, rad);
                    }
                    ry += s(66, dpi);
                }

                let foot_y = cr_s.bottom - s(54, dpi);
                SelectObject(mem_dc, f_md);
                draw_btn(mem_dc, &mut hits, ButtonId::OpenConfig, RECT { left: cr_s.left + s(20, dpi), top: foot_y, right: cr_s.left + s(220, dpi), bottom: foot_y + s(36, dpi) }, "Open flux_config.json", COL_BTN, COL_BTN_HOVER, hover, rad);
                draw_btn(mem_dc, &mut hits, ButtonId::OpenClips, RECT { left: cr_s.left + s(232, dpi), top: foot_y, right: cr_s.left + s(432, dpi), bottom: foot_y + s(36, dpi) }, "Open Recordings Folder", COL_BTN, COL_BTN_HOVER, hover, rad);
                draw_btn(mem_dc, &mut hits, ButtonId::SwitchMode(UiMode::Studio), RECT { left: cr_s.right - s(180, dpi), top: foot_y, right: cr_s.right - s(20, dpi), bottom: foot_y + s(36, dpi) }, "Back to Studio", COL_BLUE, COL_BLUE_HOVER, hover, rad);
            } else {
                // === MAIN OBS STUDIO VIEW ===
                let body_h = (body_bottom - body_top).max(s(260, dpi));
                let stage_h = (body_h * 64) / 100;
                let dock_top = body_top + stage_h + pad;
                let dock_h = (body_bottom - dock_top).max(s(140, dpi));

                let stream_w = ((cw - 3 * pad) * 32 / 100).clamp(s(380, dpi), s(520, dpi));
                let stage_w = (cw - 3 * pad - stream_w).max(s(360, dpi));

                // === LEFT: LIVE VIDEO PREVIEW STAGE ===
                let stage_r = RECT { left: pad, top: body_top, right: pad + stage_w, bottom: body_top + stage_h };
                let stage_border = if live || rec { COL_RED } else { COL_BORDER };
                draw_round_rect(mem_dc, stage_r, s(6, dpi), COL_STAGE, stage_border);

                let scenes: Vec<SceneConfig> = cfg.as_ref().map(|c| c.scenes.clone()).unwrap_or_default();
                let active_scene_idx = cfg.as_ref().map(|c| c.active_scene_index).unwrap_or(0);
                let active_scene = scenes.get(active_scene_idx);
                let active_sources: Vec<SourceItem> = active_scene.map(|sc| sc.sources.clone()).unwrap_or_default();
                let active_scene_name = active_scene.map(|sc| sc.name.as_str()).unwrap_or("Gameplay");
                let win_cap_label = active_sources.iter().find(|s| s.visible && matches!(s.kind, SourceKind::WindowCapture | SourceKind::GameCapture)).map(|s| s.target_label.as_str());
                let full_color_bg = active_sources.iter().rev().find(|s| s.visible && s.kind == SourceKind::ColorSource && s.anchor == OverlayAnchor::Full).map(|s| parse_hex_bgr(&s.color_hex, COL_STAGE));

                let st_hdr = RECT { left: stage_r.left, top: stage_r.top, right: stage_r.right, bottom: stage_r.top + s(36, dpi) };
                draw_rect(mem_dc, st_hdr, COL_HEADER, COL_BORDER);
                SelectObject(mem_dc, f_sm);
                let src_lbl = if let Some(wc) = win_cap_label {
                    format!("LIVE PREVIEW  •  [{active_scene_name}]  •  Target: {wc}")
                } else if cap_w > 0 {
                    format!("LIVE PREVIEW  •  [{active_scene_name}]  •  Display {out_idx} ({cap_w}x{cap_h} @ {fps} fps)")
                } else {
                    format!("LIVE PREVIEW  •  [{active_scene_name}]  •  Waiting for capture...")
                };
                draw_text(mem_dc, RECT { left: st_hdr.left + s(12, dpi), top: st_hdr.top, right: st_hdr.right - s(160, dpi), bottom: st_hdr.bottom }, &src_lbl, COL_TEXT, DT_LEFT);
                draw_btn(
                    mem_dc,
                    &mut hits,
                    ButtonId::TogglePreview,
                    RECT { left: st_hdr.right - s(142, dpi), top: st_hdr.top + s(5, dpi), right: st_hdr.right - s(8, dpi), bottom: st_hdr.bottom - s(5, dpi) },
                    if prev_on { "Preview: ON" } else { "Preview: OFF" },
                    if prev_on { COL_GREEN } else { COL_BTN },
                    if prev_on { COL_GREEN_HOVER } else { COL_BTN_HOVER },
                    hover,
                    s(4, dpi),
                );

                // Preview frame area (letterboxed cleanly)
                let pv_rect = RECT {
                    left: stage_r.left + s(6, dpi),
                    top: st_hdr.bottom + s(4, dpi),
                    right: stage_r.right - s(6, dpi),
                    bottom: stage_r.bottom - s(6, dpi),
                };

                let mut drew_frame = false;
                if let Some(bg_col) = full_color_bg {
                    draw_rect(mem_dc, pv_rect, bg_col, bg_col);
                    drew_frame = true;
                } else if prev_on && active_sources.iter().any(|s| s.visible && matches!(s.kind, SourceKind::DisplayCapture | SourceKind::WindowCapture | SourceKind::GameCapture)) {
                    if let Ok(mut g) = ui().lock() {
                        if g.preview.is_none() {
                            g.preview = PreviewReader::try_open();
                        }
                        if let Some(ref p) = g.preview {
                            if p.has_frame {
                                p.draw_fit(mem_dc, pv_rect);
                                drew_frame = true;
                            }
                        }
                    }
                }
                if !drew_frame {
                    let wait_title = if !prev_on {
                        "Preview Paused — 0% GPU Overhead".to_string()
                    } else if let Some(wc) = win_cap_label {
                        format!("Waiting for '{wc}'")
                    } else {
                        "Waiting for live capture frame...".to_string()
                    };
                    let wait_sub = if !prev_on {
                        "Click 'Preview: ON' above to re-enable live monitor"
                    } else if win_cap_label.is_some() {
                        "Open or un-minimize the target window to resume GPU capture"
                    } else {
                        "Add or show a Display Capture / Color Source below"
                    };
                    SelectObject(mem_dc, f_xl);
                    draw_text(
                        mem_dc,
                        RECT { left: pv_rect.left, top: pv_rect.top, right: pv_rect.right, bottom: pv_rect.bottom - s(26, dpi) },
                        &wait_title,
                        COL_MUTED,
                        DT_CENTER,
                    );
                    SelectObject(mem_dc, f_sm);
                    draw_text(
                        mem_dc,
                        RECT { left: pv_rect.left, top: pv_rect.top + s(28, dpi), right: pv_rect.right, bottom: pv_rect.bottom },
                        wait_sub,
                        0x00707070,
                        DT_CENTER,
                    );
                }

                // Live scene overlay compositing on preview stage (Text / Image / partial Color)
                for src in &active_sources {
                    if !src.visible {
                        continue;
                    }
                    match src.kind {
                        SourceKind::TextOverlay => {
                            let label = if src.target_label.is_empty() { &src.name } else { &src.target_label };
                            let big = src.scale_pct >= 130;
                            SelectObject(mem_dc, if big { f_xl } else { f_md });
                            let tw = s(((label.len() as i32) * if big { 17 } else { 10 } + 36).clamp(110, 460), dpi);
                            let th = s(if big { 54 } else { 32 }, dpi);
                            let m = s(18, dpi);
                            let (bx, by) = match src.anchor {
                                OverlayAnchor::TopLeft => (pv_rect.left + m, pv_rect.top + m),
                                OverlayAnchor::TopRight => (pv_rect.right - tw - m, pv_rect.top + m),
                                OverlayAnchor::BottomLeft => (pv_rect.left + m, pv_rect.bottom - th - m),
                                OverlayAnchor::BottomRight => (pv_rect.right - tw - m, pv_rect.bottom - th - m),
                                OverlayAnchor::Center | OverlayAnchor::Full => (
                                    (pv_rect.left + pv_rect.right - tw) / 2,
                                    (pv_rect.top + pv_rect.bottom - th) / 2,
                                ),
                            };
                            let br = RECT { left: bx, top: by, right: bx + tw, bottom: by + th };
                            let accent = parse_hex_bgr(&src.color_hex, COL_GREEN_BRIGHT);
                            draw_round_rect(mem_dc, br, s(8, dpi), 0x0012161A, accent);
                            draw_text(mem_dc, br, label, COL_TEXT, DT_CENTER);
                        }
                        SourceKind::ImageOverlay => {
                            let m = s(18, dpi);
                            let bw = s(156, dpi);
                            let bh = s(44, dpi);
                            let (bx, by) = match src.anchor {
                                OverlayAnchor::TopLeft => (pv_rect.left + m, pv_rect.top + m),
                                OverlayAnchor::TopRight => (pv_rect.right - bw - m, pv_rect.top + m),
                                OverlayAnchor::BottomLeft => (pv_rect.left + m, pv_rect.bottom - bh - m),
                                OverlayAnchor::BottomRight => (pv_rect.right - bw - m, pv_rect.bottom - bh - m),
                                _ => ((pv_rect.left + pv_rect.right - bw) / 2, (pv_rect.top + pv_rect.bottom - bh) / 2),
                            };
                            let ir = RECT { left: bx, top: by, right: bx + bw, bottom: by + bh };
                            draw_round_rect(mem_dc, ir, s(6, dpi), 0x00161B22, 0x00FF9648);
                            SelectObject(mem_dc, f_sm);
                            draw_text(mem_dc, ir, &format!("IMG: {}", src.name), COL_TEXT, DT_CENTER);
                        }
                        SourceKind::ColorSource if src.anchor != OverlayAnchor::Full => {
                            let m = s(18, dpi);
                            let bw = s(180, dpi);
                            let bh = s(100, dpi);
                            let (bx, by) = match src.anchor {
                                OverlayAnchor::TopLeft => (pv_rect.left + m, pv_rect.top + m),
                                OverlayAnchor::TopRight => (pv_rect.right - bw - m, pv_rect.top + m),
                                OverlayAnchor::BottomLeft => (pv_rect.left + m, pv_rect.bottom - bh - m),
                                OverlayAnchor::BottomRight => (pv_rect.right - bw - m, pv_rect.bottom - bh - m),
                                _ => ((pv_rect.left + pv_rect.right - bw) / 2, (pv_rect.top + pv_rect.bottom - bh) / 2),
                            };
                            let ccol = parse_hex_bgr(&src.color_hex, COL_CARD);
                            draw_round_rect(mem_dc, RECT { left: bx, top: by, right: bx + bw, bottom: by + bh }, s(6, dpi), ccol, COL_BORDER_HI);
                        }
                        _ => {}
                    }
                }

                // === RIGHT: OBS-STYLE STREAM PANEL (SINGLE DEFAULT / OPTIONAL MULTISTREAM) ===
                let sp_r = RECT { left: stage_r.right + pad, top: body_top, right: cw - pad, bottom: body_top + stage_h };
                draw_round_rect(mem_dc, sp_r, s(6, dpi), COL_PANEL, COL_BORDER);
                let sp_hdr = RECT { left: sp_r.left, top: sp_r.top, right: sp_r.right, bottom: sp_r.top + s(36, dpi) };
                draw_rect(mem_dc, sp_hdr, COL_HEADER, COL_BORDER);
                let is_multi = cfg.as_ref().map(|c| c.multistream_mode).unwrap_or(false);
                let primary_idx = cfg.as_ref().map(|c| c.primary_stream_index).unwrap_or(1);
                let yt_channel = cfg.as_ref().map(|c| c.youtube_channel_name.as_str()).unwrap_or("");
                let has_oauth = cfg.as_ref().map(|c| !c.google_oauth_client_id.trim().is_empty()).unwrap_or(false);

                SelectObject(mem_dc, f_md);
                draw_text(
                    mem_dc,
                    RECT { left: sp_hdr.left + s(14, dpi), top: sp_hdr.top, right: sp_hdr.right - s(170, dpi), bottom: sp_hdr.bottom },
                    if is_multi { "MULTISTREAM" } else { "STREAM" },
                    COL_TEXT,
                    DT_LEFT,
                );
                // Single | Multi pill switch in header
                SelectObject(mem_dc, f_sm);
                draw_btn(
                    mem_dc,
                    &mut hits,
                    ButtonId::SetStreamMode(false),
                    RECT { left: sp_hdr.right - s(156, dpi), top: sp_hdr.top + s(6, dpi), right: sp_hdr.right - s(86, dpi), bottom: sp_hdr.bottom - s(6, dpi) },
                    "Single",
                    if !is_multi { COL_BLUE } else { COL_CARD },
                    if !is_multi { COL_BLUE_HOVER } else { COL_BTN_HOVER },
                    hover,
                    s(4, dpi),
                );
                draw_btn(
                    mem_dc,
                    &mut hits,
                    ButtonId::SetStreamMode(true),
                    RECT { left: sp_hdr.right - s(80, dpi), top: sp_hdr.top + s(6, dpi), right: sp_hdr.right - s(10, dpi), bottom: sp_hdr.bottom - s(6, dpi) },
                    "Multi",
                    if is_multi { COL_BLUE } else { COL_CARD },
                    if is_multi { COL_BLUE_HOVER } else { COL_BTN_HOVER },
                    hover,
                    s(4, dpi),
                );

                let gl_r = RECT { left: sp_r.left + s(12, dpi), top: sp_hdr.bottom + s(10, dpi), right: sp_r.right - s(12, dpi), bottom: sp_hdr.bottom + s(54, dpi) };
                SelectObject(mem_dc, f_lg);
                draw_btn(
                    mem_dc,
                    &mut hits,
                    ButtonId::ToggleLive,
                    gl_r,
                    if live { "STOP STREAMING  (Alt+F12)" } else { "GO LIVE  (Alt+F12)" },
                    if live { COL_RED } else { COL_BLUE },
                    if live { COL_RED_HOVER } else { COL_BLUE_HOVER },
                    hover,
                    rad,
                );

                let targets: Vec<StreamTargetConfig> = cfg.as_ref().map(|c| c.stream_targets.clone()).unwrap_or_default();
                let body_y0 = gl_r.bottom + s(10, dpi);

                if !is_multi && !targets.is_empty() {
                    // --- OBS-STYLE SINGLE SERVICE VIEW ---
                    let sel = primary_idx.min(targets.len() - 1);
                    let n_tabs = targets.len().min(4) as i32;
                    let tgap = s(6, dpi);
                    let tw = ((sp_r.right - sp_r.left - s(24, dpi) - tgap * (n_tabs - 1)) / n_tabs).max(s(60, dpi));
                    SelectObject(mem_dc, f_sm);
                    for (i, t) in targets.iter().enumerate().take(4) {
                        let tx0 = sp_r.left + s(12, dpi) + (i as i32) * (tw + tgap);
                        let tr = RECT { left: tx0, top: body_y0, right: tx0 + tw, bottom: body_y0 + s(32, dpi) };
                        let active = i == sel;
                        draw_btn(
                            mem_dc,
                            &mut hits,
                            ButtonId::SelectService(i),
                            tr,
                            &t.name,
                            if active { COL_CARD } else { COL_INPUT },
                            COL_BTN_HOVER,
                            hover,
                            s(5, dpi),
                        );
                        if active {
                            draw_dot(mem_dc, tr.left + s(10, dpi), (tr.top + tr.bottom) / 2, s(4, dpi), platform_color(t.platform));
                        }
                    }

                    let t = &targets[sel];
                    let card_r = RECT { left: sp_r.left + s(12, dpi), top: body_y0 + s(40, dpi), right: sp_r.right - s(12, dpi), bottom: sp_r.bottom - s(12, dpi) };
                    draw_round_rect(mem_dc, card_r, s(6, dpi), COL_CARD, if live { COL_RED } else { COL_BORDER });

                    let mut cy = card_r.top + s(12, dpi);
                    draw_dot(mem_dc, card_r.left + s(18, dpi), cy + s(10, dpi), s(6, dpi), platform_color(t.platform));
                    SelectObject(mem_dc, f_md);
                    draw_text(mem_dc, RECT { left: card_r.left + s(32, dpi), top: cy, right: card_r.left + s(180, dpi), bottom: cy + s(22, dpi) }, &t.name, COL_TEXT, DT_LEFT);

                    let health = snap.as_ref().and_then(|st| st.stream_health.iter().find(|h| h.name == t.name));
                    let (st_txt, st_col) = if let Some(h) = health {
                        if h.connected {
                            (format!("LIVE {}k  drop:{}", h.kbps_out, h.dropped_frames), 0x0080E890)
                        } else if let Some(ref err) = h.last_error {
                            (format!("ERR: {err}"), COL_RED)
                        } else {
                            ("CONNECTING...".into(), COL_MUTED)
                        }
                    } else if !t.stream_key.is_empty() {
                        ("READY".into(), 0x0080D088)
                    } else {
                        ("ENTER KEY OR LINK ACCOUNT".into(), COL_MUTED)
                    };
                    SelectObject(mem_dc, f_sm);
                    draw_text(mem_dc, RECT { left: card_r.left + s(140, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(22, dpi) }, &st_txt, st_col, DT_RIGHT);
                    cy += s(30, dpi);

                    // Server URL row
                    draw_text(mem_dc, RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(18, dpi) }, "Server (RTMP/RTMPS)", COL_MUTED, DT_LEFT);
                    cy += s(20, dpi);
                    let url_r = RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(30, dpi) };
                    let ed_url = editing_url && editing_target == Some(sel);
                    draw_round_rect(mem_dc, url_r, s(4, dpi), COL_INPUT, if ed_url { COL_BLUE } else { COL_BORDER });
                    let url_disp = if ed_url { format!("{}|", t.ingest_url) } else { t.ingest_url.clone() };
                    draw_text(mem_dc, RECT { left: url_r.left + s(8, dpi), top: url_r.top, right: url_r.right - s(8, dpi), bottom: url_r.bottom }, &url_disp, if t.platform == StreamPlatform::Custom { COL_TEXT } else { COL_MUTED }, DT_LEFT);
                    if t.platform == StreamPlatform::Custom {
                        hits.push(HitBox { id: ButtonId::TargetUrlField(sel), rect: url_r });
                    }
                    cy += s(38, dpi);

                    // Stream Key row
                    draw_text(mem_dc, RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(18, dpi) }, "Stream Key", COL_MUTED, DT_LEFT);
                    cy += s(20, dpi);
                    let is_ed = !editing_url && editing_target == Some(sel);
                    let key_r = RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(32, dpi) };
                    draw_round_rect(mem_dc, key_r, s(4, dpi), COL_INPUT, if is_ed { COL_BLUE } else { COL_BORDER });
                    let ktxt = mask_key(&t.stream_key, show_key.get(sel).copied().unwrap_or(false) || is_ed);
                    let kdisplay = if is_ed { format!("{ktxt}|") } else { ktxt };
                    let kcol = if t.stream_key.is_empty() { COL_MUTED } else { COL_TEXT };
                    draw_text(mem_dc, RECT { left: key_r.left + s(8, dpi), top: key_r.top, right: key_r.right - s(8, dpi), bottom: key_r.bottom }, &kdisplay, kcol, DT_LEFT);
                    hits.push(HitBox { id: ButtonId::TargetKeyField(sel), rect: key_r });
                    cy += s(40, dpi);

                    // Key action buttons
                    let ah = s(28, dpi);
                    SelectObject(mem_dc, f_sm);
                    draw_btn(mem_dc, &mut hits, ButtonId::TargetShowKey(sel), RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.left + s(88, dpi), bottom: cy + ah }, if show_key[sel] { "Hide" } else { "Show" }, COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));
                    draw_btn(mem_dc, &mut hits, ButtonId::TargetPasteKey(sel), RECT { left: card_r.left + s(96, dpi), top: cy, right: card_r.left + s(198, dpi), bottom: cy + ah }, "Paste Key", COL_BLUE, COL_BLUE_HOVER, hover, s(4, dpi));
                    draw_btn(mem_dc, &mut hits, ButtonId::TargetClearKey(sel), RECT { left: card_r.left + s(206, dpi), top: cy, right: card_r.left + s(274, dpi), bottom: cy + ah }, "Clear", COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));
                    cy += s(40, dpi);

                    // YouTube Google OAuth section
                    if t.platform == StreamPlatform::YouTube && cy + s(56, dpi) <= card_r.bottom {
                        let sep_r = RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + 1 };
                        draw_rect(mem_dc, sep_r, COL_BORDER, COL_BORDER);
                        cy += s(12, dpi);
                        if !yt_channel.is_empty() {
                            draw_text(mem_dc, RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(100, dpi), bottom: cy + s(28, dpi) }, &format!("Linked: {yt_channel}"), 0x0080E890, DT_LEFT);
                            draw_btn(mem_dc, &mut hits, ButtonId::UnlinkYouTube, RECT { left: card_r.right - s(94, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(28, dpi) }, "Unlink", COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));
                            cy += s(34, dpi);
                        } else {
                            draw_btn(
                                mem_dc,
                                &mut hits,
                                ButtonId::LinkYouTube,
                                RECT { left: card_r.left + s(14, dpi), top: cy, right: card_r.right - s(14, dpi), bottom: cy + s(32, dpi) },
                                if has_oauth { "Link Google Account (YouTube)" } else { "Link Google Account (Setup Client ID in Settings)" },
                                if has_oauth { COL_GREEN } else { COL_BTN },
                                if has_oauth { COL_GREEN_HOVER } else { COL_BTN_HOVER },
                                hover,
                                s(5, dpi),
                            );
                            cy += s(38, dpi);
                        }
                    }

                    // Honest capability note pinned at bottom of card
                    if card_r.bottom - s(24, dpi) >= cy {
                        draw_text(
                            mem_dc,
                            RECT { left: card_r.left + s(14, dpi), top: card_r.bottom - s(26, dpi), right: card_r.right - s(14, dpi), bottom: card_r.bottom - s(6, dpi) },
                            "Audio: 48 kHz stereo AAC-LC (live RTMP ingest test pending)",
                            0x007A808A,
                            DT_LEFT,
                        );
                    }
                } else {
                    // --- MULTISTREAM VIEW (SIMULTANEOUS TARGETS) ---
                    let card_top0 = body_y0;
                    let card_gap = s(8, dpi);
                    let n_targets = targets.len().max(1) as i32;
                    let avail_h = (sp_r.bottom - s(10, dpi) - card_top0 - card_gap * (n_targets - 1)).max(s(62, dpi));
                    let card_h = (avail_h / n_targets).min(s(108, dpi));

                    for (i, t) in targets.iter().enumerate().take(4) {
                        let cy = card_top0 + (i as i32) * (card_h + card_gap);
                        let card_r = RECT { left: sp_r.left + s(12, dpi), top: cy, right: sp_r.right - s(12, dpi), bottom: cy + card_h };
                        draw_round_rect(mem_dc, card_r, s(6, dpi), COL_CARD, if t.enabled { COL_BORDER_HI } else { COL_BORDER });

                        draw_dot(mem_dc, card_r.left + s(16, dpi), card_r.top + s(18, dpi), s(5, dpi), platform_color(t.platform));
                        SelectObject(mem_dc, f_md);
                        draw_text(mem_dc, RECT { left: card_r.left + s(28, dpi), top: card_r.top + s(4, dpi), right: card_r.left + s(120, dpi), bottom: card_r.top + s(32, dpi) }, &t.name, COL_TEXT, DT_LEFT);

                        let health = snap.as_ref().and_then(|st| st.stream_health.iter().find(|h| h.name == t.name));
                        let (st_txt, st_col) = if let Some(h) = health {
                            if h.connected {
                                (format!("LIVE {}k  drop:{}", h.kbps_out, h.dropped_frames), 0x0080E890)
                            } else if let Some(ref err) = h.last_error {
                                (format!("ERR: {err}"), COL_RED)
                            } else {
                                ("CONNECTING...".into(), COL_MUTED)
                            }
                        } else if t.enabled && !t.stream_key.is_empty() {
                            ("READY".into(), 0x0080D088)
                        } else if t.enabled {
                            ("NO KEY".into(), 0x0040B0FF)
                        } else {
                            ("OFF".into(), COL_MUTED)
                        };
                        SelectObject(mem_dc, f_sm);
                        draw_text(mem_dc, RECT { left: card_r.left + s(106, dpi), top: card_r.top + s(4, dpi), right: card_r.right - s(76, dpi), bottom: card_r.top + s(32, dpi) }, &st_txt, st_col, DT_RIGHT);

                        draw_btn(
                            mem_dc,
                            &mut hits,
                            ButtonId::TargetToggle(i),
                            RECT { left: card_r.right - s(66, dpi), top: card_r.top + s(6, dpi), right: card_r.right - s(10, dpi), bottom: card_r.top + s(28, dpi) },
                            if t.enabled { "ON" } else { "OFF" },
                            if t.enabled { COL_GREEN } else { COL_BTN },
                            if t.enabled { COL_GREEN_HOVER } else { COL_BTN_HOVER },
                            hover,
                            s(4, dpi),
                        );

                        let is_ed = !editing_url && editing_target == Some(i);
                        let key_r = RECT { left: card_r.left + s(10, dpi), top: card_r.top + s(34, dpi), right: card_r.right - s(10, dpi), bottom: card_r.top + s(60, dpi) };
                        draw_round_rect(mem_dc, key_r, s(4, dpi), COL_INPUT, if is_ed { COL_BLUE } else { COL_BORDER });
                        let ktxt = mask_key(&t.stream_key, show_key.get(i).copied().unwrap_or(false) || is_ed);
                        let kdisplay = if is_ed { format!("{ktxt}|") } else { ktxt };
                        let kcol = if t.stream_key.is_empty() { COL_MUTED } else { COL_TEXT };
                        draw_text(mem_dc, RECT { left: key_r.left + s(8, dpi), top: key_r.top, right: key_r.right - s(8, dpi), bottom: key_r.bottom }, &kdisplay, kcol, DT_LEFT);
                        hits.push(HitBox { id: ButtonId::TargetKeyField(i), rect: key_r });

                        if card_h >= s(90, dpi) {
                            let ay = card_r.top + s(66, dpi);
                            let ah = s(22, dpi);
                            draw_btn(mem_dc, &mut hits, ButtonId::TargetShowKey(i), RECT { left: card_r.left + s(10, dpi), top: ay, right: card_r.left + s(80, dpi), bottom: ay + ah }, if show_key[i] { "Hide" } else { "Show" }, COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));
                            draw_btn(mem_dc, &mut hits, ButtonId::TargetPasteKey(i), RECT { left: card_r.left + s(86, dpi), top: ay, right: card_r.left + s(174, dpi), bottom: ay + ah }, "Paste Key", COL_BLUE, COL_BLUE_HOVER, hover, s(4, dpi));
                            draw_btn(mem_dc, &mut hits, ButtonId::TargetClearKey(i), RECT { left: card_r.left + s(180, dpi), top: ay, right: card_r.left + s(240, dpi), bottom: ay + ah }, "Clear", COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));
                        }
                    }
                }

                // === BOTTOM 5-DOCK ROW (FULL OBS STUDIO: SCENES | SOURCES | AUDIO | REPLAY | CONTROLS) ===
                let d_gap = pad;
                let avail_w = cw - 2 * pad - 4 * d_gap;
                let w_scenes = (avail_w * 15) / 100;
                let w_sources = (avail_w * 29) / 100;
                let w_audio = (avail_w * 20) / 100;
                let w_replay = (avail_w * 18) / 100;
                let widths = [w_scenes, w_sources, w_audio, w_replay, avail_w - w_scenes - w_sources - w_audio - w_replay];
                let dock_titles = ["SCENES", "SOURCES", "AUDIO MIXER", "INSTANT REPLAY", "CONTROLS"];
                let mut dx = pad;
                let mut dock_rects = Vec::with_capacity(5);
                for (i, dw) in widths.iter().enumerate() {
                    dock_rects.push(RECT {
                        left: dx,
                        top: dock_top,
                        right: if i == 4 { cw - pad } else { dx + *dw },
                        bottom: dock_top + dock_h,
                    });
                    dx += *dw + d_gap;
                }

                for (r, title) in dock_rects.iter().zip(dock_titles.iter()) {
                    draw_round_rect(mem_dc, *r, s(6, dpi), COL_PANEL, COL_BORDER);
                    let dh = RECT { left: r.left, top: r.top, right: r.right, bottom: r.top + s(30, dpi) };
                    draw_rect(mem_dc, dh, COL_HEADER, COL_BORDER);
                    SelectObject(mem_dc, f_sm);
                    draw_text(mem_dc, RECT { left: dh.left + s(12, dpi), top: dh.top, right: dh.right - s(12, dpi), bottom: dh.bottom }, title, COL_TEXT, DT_LEFT);
                }

                let d_bh = s(32, dpi);
                let d_bgap = s(7, dpi);

                // Dock 1: SCENES (OBS scene switcher + Add/Delete toolbar)
                let d0 = dock_rects[0];
                let sc_foot_h = s(34, dpi);
                let sc_list_bot = d0.bottom - sc_foot_h - s(6, dpi);
                let mut sy = d0.top + s(38, dpi);
                let row_h_sc = s(28, dpi);
                SelectObject(mem_dc, f_sm);
                for (i, sc) in scenes.iter().enumerate() {
                    if sy + row_h_sc > sc_list_bot {
                        break;
                    }
                    let is_act = i == active_scene_idx;
                    draw_btn(
                        mem_dc,
                        &mut hits,
                        ButtonId::SelectScene(i),
                        RECT { left: d0.left + s(8, dpi), top: sy, right: d0.right - s(8, dpi), bottom: sy + row_h_sc },
                        &sc.name,
                        if is_act { COL_BLUE } else { COL_CARD },
                        if is_act { COL_BLUE_HOVER } else { COL_BTN_HOVER },
                        hover,
                        s(4, dpi),
                    );
                    sy += row_h_sc + s(5, dpi);
                }
                let sfy = d0.bottom - sc_foot_h;
                let sfw = (d0.right - d0.left - s(22, dpi)) / 2;
                draw_btn(mem_dc, &mut hits, ButtonId::AddScene, RECT { left: d0.left + s(8, dpi), top: sfy, right: d0.left + s(8, dpi) + sfw, bottom: d0.bottom - s(6, dpi) }, "+ Scene", COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));
                draw_btn(mem_dc, &mut hits, ButtonId::RemoveScene, RECT { left: d0.left + s(14, dpi) + sfw, top: sfy, right: d0.right - s(8, dpi), bottom: d0.bottom - s(6, dpi) }, "- Delete", COL_BTN, COL_BTN_HOVER, hover, s(4, dpi));

                // Dock 2: SOURCES (full z-ordered stack + visibility/order/lock/delete + Add Source)
                let d1 = dock_rects[1];
                let sr_foot_h = s(36, dpi);
                let sr_list_bot = d1.bottom - sr_foot_h - s(6, dpi);
                let mut y = d1.top + s(36, dpi);
                let sr_h = s(28, dpi);
                SelectObject(mem_dc, f_sm);
                for (i, src) in active_sources.iter().enumerate() {
                    if y + sr_h > sr_list_bot {
                        break;
                    }
                    let row_r = RECT { left: d1.left + s(8, dpi), top: y, right: d1.right - s(8, dpi), bottom: y + sr_h };
                    draw_round_rect(mem_dc, row_r, s(4, dpi), if src.visible { COL_CARD } else { 0x001B1B1B }, COL_BORDER);
                    draw_dot(mem_dc, row_r.left + s(11, dpi), (row_r.top + row_r.bottom) / 2, s(4, dpi), if src.visible { source_kind_color(src.kind) } else { 0x00505050 });
                    let tag = if src.target_label.is_empty() {
                        src.name.clone()
                    } else {
                        format!("{}  ({})", src.name, src.target_label)
                    };
                    let controls_w = s(134, dpi);
                    let lbl_r = RECT { left: row_r.left + s(21, dpi), top: row_r.top, right: row_r.right - controls_w, bottom: row_r.bottom };
                    draw_text(mem_dc, lbl_r, &tag, if src.visible { COL_TEXT } else { COL_MUTED }, DT_LEFT);
                    hits.push(HitBox { id: ButtonId::CycleSourceProp(i), rect: lbl_r });

                    let mut bx = row_r.right - s(4, dpi);
                    let bw_sm = s(22, dpi);
                    let by1 = row_r.top + s(3, dpi);
                    let by2 = row_r.bottom - s(3, dpi);
                    draw_btn(mem_dc, &mut hits, ButtonId::DeleteSource(i), RECT { left: bx - bw_sm, top: by1, right: bx, bottom: by2 }, "\u{00D7}", COL_BTN, COL_RED_HOVER, hover, s(3, dpi)); bx -= bw_sm + s(3, dpi);
                    draw_btn(mem_dc, &mut hits, ButtonId::ToggleSourceLock(i), RECT { left: bx - bw_sm, top: by1, right: bx, bottom: by2 }, if src.locked { "\u{25CF}" } else { "\u{25CB}" }, if src.locked { COL_YELLOW } else { COL_BTN }, COL_BTN_HOVER, hover, s(3, dpi)); bx -= bw_sm + s(3, dpi);
                    draw_btn(mem_dc, &mut hits, ButtonId::MoveSourceDown(i), RECT { left: bx - bw_sm, top: by1, right: bx, bottom: by2 }, "\u{25BC}", COL_BTN, COL_BTN_HOVER, hover, s(3, dpi)); bx -= bw_sm + s(3, dpi);
                    draw_btn(mem_dc, &mut hits, ButtonId::MoveSourceUp(i), RECT { left: bx - bw_sm, top: by1, right: bx, bottom: by2 }, "\u{25B2}", COL_BTN, COL_BTN_HOVER, hover, s(3, dpi)); bx -= bw_sm + s(3, dpi);
                    draw_btn(mem_dc, &mut hits, ButtonId::ToggleSourceVis(i), RECT { left: bx - s(32, dpi), top: by1, right: bx, bottom: by2 }, if src.visible { "ON" } else { "OFF" }, if src.visible { COL_GREEN } else { COL_INPUT }, if src.visible { COL_GREEN_HOVER } else { COL_BTN_HOVER }, hover, s(3, dpi));
                    y += sr_h + s(4, dpi);
                }
                SelectObject(mem_dc, f_md);
                draw_btn(
                    mem_dc,
                    &mut hits,
                    ButtonId::OpenAddSourceModal,
                    RECT { left: d1.left + s(8, dpi), top: d1.bottom - sr_foot_h, right: d1.right - s(8, dpi), bottom: d1.bottom - s(6, dpi) },
                    "+ Add Source  (Display / Window / Game / Audio / Text / Color)",
                    COL_BLUE,
                    COL_BLUE_HOVER,
                    hover,
                    s(5, dpi),
                );

                // Dock 3: Live Audio Mixer with real segmented peak meter!
                let d2 = dock_rects[2];
                let mut y = d2.top + s(40, dpi);
                let m_h = s(58, dpi);
                for (lbl, muted, lvl, id) in [
                    ("Desktop Audio", desk_m, desk_lvl, ButtonId::ToggleDesk),
                    ("Microphone", mic_m, 0.0f32, ButtonId::ToggleMic),
                ] {
                    let r = RECT { left: d2.left + s(10, dpi), top: y, right: d2.right - s(10, dpi), bottom: y + m_h };
                    let is_h = hover == Some(id);
                    draw_round_rect(mem_dc, r, rad, if is_h { COL_BTN_HOVER } else { COL_CARD }, if is_h { COL_BORDER_HI } else { COL_BORDER });
                    SelectObject(mem_dc, f_md);
                    draw_text(mem_dc, RECT { left: r.left + s(10, dpi), top: r.top + s(4, dpi), right: r.right - s(76, dpi), bottom: r.top + s(30, dpi) }, lbl, COL_TEXT, DT_LEFT);
                    SelectObject(mem_dc, f_sm);
                    draw_text(mem_dc, RECT { left: r.right - s(76, dpi), top: r.top + s(4, dpi), right: r.right - s(10, dpi), bottom: r.top + s(30, dpi) }, if muted { "MUTED" } else if id == ButtonId::ToggleMic { "READY" } else { "LIVE" }, if muted { COL_RED } else { 0x0080E890 }, DT_RIGHT);
                    let meter_r = RECT { left: r.left + s(10, dpi), top: r.bottom - s(20, dpi), right: r.right - s(10, dpi), bottom: r.bottom - s(8, dpi) };
                    draw_audio_meter(mem_dc, meter_r, lvl, muted, s(2, dpi));
                    hits.push(HitBox { id, rect: r });
                    y += m_h + s(10, dpi);
                }

                // Dock 4: Instant Replay
                let d3 = dock_rects[3];
                let mut y = d3.top + s(40, dpi);
                SelectObject(mem_dc, f_md);
                draw_btn(mem_dc, &mut hits, ButtonId::SaveReplay, RECT { left: d3.left + s(10, dpi), top: y, right: d3.right - s(10, dpi), bottom: y + s(40, dpi) }, "Save Replay (Alt+F10)", COL_GREEN, COL_GREEN_HOVER, hover, rad); y += s(48, dpi);
                draw_btn(mem_dc, &mut hits, ButtonId::ToggleReplayEnabled, RECT { left: d3.left + s(10, dpi), top: y, right: d3.right - s(10, dpi), bottom: y + d_bh }, if rep_on { "Replay Buffer: ON" } else { "Replay Buffer: OFF" }, if rep_on { COL_BTN } else { COL_CARD }, COL_BTN_HOVER, hover, rad); y += d_bh + d_bgap;
                draw_btn(mem_dc, &mut hits, ButtonId::CycleReplaySecs, RECT { left: d3.left + s(10, dpi), top: y, right: d3.right - s(10, dpi), bottom: y + d_bh }, &format!("Length: {rep_secs}s ({ring_segs} {})", if ring_segs == 1 { "frag" } else { "frags" }), COL_BTN, COL_BTN_HOVER, hover, rad);

                // Dock 5: Controls
                let d4 = dock_rects[4];
                let mut y = d4.top + s(40, dpi);
                SelectObject(mem_dc, f_md);
                draw_btn(mem_dc, &mut hits, ButtonId::ToggleLive, RECT { left: d4.left + s(10, dpi), top: y, right: d4.right - s(10, dpi), bottom: y + d_bh }, if live { "Stop Streaming" } else { "Start Streaming" }, if live { COL_RED } else { COL_BLUE }, if live { COL_RED_HOVER } else { COL_BLUE_HOVER }, hover, rad); y += d_bh + d_bgap;
                draw_btn(mem_dc, &mut hits, ButtonId::ToggleRec, RECT { left: d4.left + s(10, dpi), top: y, right: d4.right - s(10, dpi), bottom: y + d_bh }, if rec && rec_pending { "Cancel (Waiting...)" } else if rec { "Stop Recording" } else { "Start Recording" }, if rec && rec_pending { 0x001D6E96 } else if rec { COL_RED } else { COL_BTN }, if rec && rec_pending { 0x002685B5 } else if rec { COL_RED_HOVER } else { COL_BTN_HOVER }, hover, rad); y += d_bh + d_bgap;
                draw_btn(mem_dc, &mut hits, ButtonId::SwitchMode(UiMode::Settings), RECT { left: d4.left + s(10, dpi), top: y, right: d4.right - s(10, dpi), bottom: y + d_bh }, "Settings", COL_BTN, COL_BTN_HOVER, hover, rad); y += d_bh + d_bgap;
                draw_btn(mem_dc, &mut hits, ButtonId::Close, RECT { left: d4.left + s(10, dpi), top: y, right: d4.right - s(10, dpi), bottom: y + d_bh }, "Hide to Tray", COL_BTN, COL_BTN_HOVER, hover, rad);

                // === + ADD SOURCE OBS PICKER MODAL ===
                if add_open {
                    // Replace hitboxes while modal is open so clicks only interact with modal
                    hits.clear();
                    let mw = s(760, dpi).min(cw - s(40, dpi));
                    let mh = s(460, dpi).min(ch - s(80, dpi));
                    let mx = (cw - mw) / 2;
                    let my = (ch - mh) / 2;
                    let mr = RECT { left: mx, top: my, right: mx + mw, bottom: my + mh };
                    draw_round_rect(mem_dc, mr, s(10, dpi), COL_PANEL, COL_BORDER_HI);
                    let mhdr = RECT { left: mr.left, top: mr.top, right: mr.right, bottom: mr.top + s(44, dpi) };
                    draw_rect(mem_dc, mhdr, COL_HEADER, COL_BORDER);
                    SelectObject(mem_dc, f_lg);
                    draw_text(mem_dc, RECT { left: mhdr.left + s(18, dpi), top: mhdr.top, right: mhdr.right - s(120, dpi), bottom: mhdr.bottom }, &format!("Add Source to '{active_scene_name}'"), COL_TEXT, DT_LEFT);
                    SelectObject(mem_dc, f_md);
                    draw_btn(mem_dc, &mut hits, ButtonId::CloseAddSourceModal, RECT { left: mhdr.right - s(92, dpi), top: mhdr.top + s(7, dpi), right: mhdr.right - s(12, dpi), bottom: mhdr.bottom - s(7, dpi) }, "Close", COL_BTN, COL_BTN_HOVER, hover, s(5, dpi));

                    let all_kinds = [
                        SourceKind::DisplayCapture,
                        SourceKind::WindowCapture,
                        SourceKind::GameCapture,
                        SourceKind::AudioOutputCapture,
                        SourceKind::AudioInputCapture,
                        SourceKind::TextOverlay,
                        SourceKind::ImageOverlay,
                        SourceKind::ColorSource,
                    ];
                    let lx = mr.left + s(14, dpi);
                    let lw = s(220, dpi);
                    let mut ky = mhdr.bottom + s(14, dpi);
                    SelectObject(mem_dc, f_md);
                    for k in all_kinds {
                        let kr = RECT { left: lx, top: ky, right: lx + lw, bottom: ky + s(40, dpi) };
                        let sel = k == add_kind;
                        draw_btn(mem_dc, &mut hits, ButtonId::PickSourceKind(k), kr, source_kind_name(k), if sel { COL_BLUE } else { COL_CARD }, if sel { COL_BLUE_HOVER } else { COL_BTN_HOVER }, hover, s(5, dpi));
                        draw_dot(mem_dc, kr.left + s(14, dpi), (kr.top + kr.bottom) / 2, s(4, dpi), source_kind_color(k));
                        ky += s(46, dpi);
                    }

                    // Right column: real enumerated devices/windows or quick presets
                    let rx0 = lx + lw + s(16, dpi);
                    let rx1 = mr.right - s(16, dpi);
                    let mut ry0 = mhdr.bottom + s(14, dpi);
                    SelectObject(mem_dc, f_sm);
                    draw_text(mem_dc, RECT { left: rx0, top: ry0, right: rx1, bottom: ry0 + s(22, dpi) }, &format!("Select {} input (click to add):", source_kind_name(add_kind)), COL_MUTED, DT_LEFT);
                    ry0 += s(28, dpi);
                    SelectObject(mem_dc, f_md);

                    match add_kind {
                        SourceKind::DisplayCapture | SourceKind::WindowCapture | SourceKind::GameCapture | SourceKind::AudioOutputCapture | SourceKind::AudioInputCapture => {
                            let items: Vec<String> = match add_kind {
                                SourceKind::DisplayCapture => enum_src.displays.clone(),
                                SourceKind::WindowCapture => enum_src.windows.clone(),
                                SourceKind::GameCapture => {
                                    let mut v = vec!["Auto Foreground Game".into()];
                                    v.extend(enum_src.windows.iter().take(7).cloned());
                                    v
                                }
                                SourceKind::AudioOutputCapture => enum_src.audio_outputs.clone(),
                                SourceKind::AudioInputCapture => enum_src.audio_inputs.clone(),
                                _ => Vec::new(),
                            };
                            if items.is_empty() {
                                draw_text(mem_dc, RECT { left: rx0, top: ry0, right: rx1, bottom: ry0 + s(36, dpi) }, "No active inputs found yet.", COL_MUTED, DT_LEFT);
                            } else {
                                for (idx, item) in items.iter().enumerate().take(9) {
                                    if ry0 + s(36, dpi) > mr.bottom - s(16, dpi) {
                                        break;
                                    }
                                    draw_btn(mem_dc, &mut hits, ButtonId::AddEnumeratedSource(idx), RECT { left: rx0, top: ry0, right: rx1, bottom: ry0 + s(34, dpi) }, item, COL_CARD, COL_BLUE_HOVER, hover, s(5, dpi));
                                    ry0 += s(40, dpi);
                                }
                            }
                        }
                        SourceKind::TextOverlay => {
                            for (idx, lbl) in ["LIVE NOW", "JUST CHATTING", "STARTING SOON", "BE RIGHT BACK", "Paste Text from Clipboard"].iter().enumerate() {
                                draw_btn(mem_dc, &mut hits, ButtonId::AddCustomPreset(idx), RECT { left: rx0, top: ry0, right: rx1, bottom: ry0 + s(38, dpi) }, lbl, if idx == 4 { COL_BLUE } else { COL_CARD }, COL_BTN_HOVER, hover, s(5, dpi));
                                ry0 += s(46, dpi);
                            }
                        }
                        SourceKind::ImageOverlay => {
                            for (idx, lbl) in ["Paste Image File Path from Clipboard", "Logo Placeholder (Top-Right)"].iter().enumerate() {
                                draw_btn(mem_dc, &mut hits, ButtonId::AddCustomPreset(idx), RECT { left: rx0, top: ry0, right: rx1, bottom: ry0 + s(40, dpi) }, lbl, if idx == 0 { COL_BLUE } else { COL_CARD }, COL_BTN_HOVER, hover, s(5, dpi));
                                ry0 += s(48, dpi);
                            }
                        }
                        SourceKind::ColorSource => {
                            for (idx, lbl) in ["Obsidian Slate (#0B1117)", "Broadcast Navy (#0D1829)", "Emerald Dark (#0A1912)", "Crimson Dark (#1E0C10)", "Charcoal (#181818)"].iter().enumerate() {
                                draw_btn(mem_dc, &mut hits, ButtonId::AddCustomPreset(idx), RECT { left: rx0, top: ry0, right: rx1, bottom: ry0 + s(38, dpi) }, lbl, COL_CARD, COL_BTN_HOVER, hover, s(5, dpi));
                                ry0 += s(46, dpi);
                            }
                        }
                    }
                }
            }

            // === BOTTOM STATUS BAR ===
            let sb_r = RECT { left: 0, top: ch - status_h, right: cw, bottom: ch };
            draw_rect(mem_dc, sb_r, COL_STATUS, COL_BORDER);
            SelectObject(mem_dc, f_sm);
            let status_txt = if snap.is_some() {
                format!(
                    "  LIVE: {}   |   REC: {}   |   CPU: {:.2}%   |   WS: {:.1} MB (Priv: {:.1} MB)   |   {} fps @ {:.1} Mbps   |   Dropped: {}   |   Disk: {:.1} GB free",
                    if live { fmt_hms(live_secs) } else { "OFF".into() },
                    if rec && rec_pending { "WAIT" } else if rec { "ON" } else { "OFF" },
                    cpu_pct,
                    ws_mb,
                    priv_mb,
                    fps,
                    kbps as f64 / 1000.0,
                    dropped,
                    free_gb
                )
            } else {
                "  Connecting to flux-daemon...".into()
            };
            draw_text(mem_dc, sb_r, &status_txt, COL_MUTED, DT_LEFT);
        }
    }

    if let Ok(mut g) = ui().lock() {
        g.hitboxes = hits;
    }

    let _ = BitBlt(hdc_screen, 0, 0, cw, ch, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_f);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_APP_IPC_UPDATE => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hover = ui().lock().ok().and_then(|g| g.hover);
            let cur_id = match hover {
                Some(ButtonId::TargetKeyField(_)) | Some(ButtonId::TargetUrlField(_)) => IDC_IBEAM,
                Some(_) => IDC_HAND,
                None => IDC_ARROW,
            };
            if let Ok(c) = LoadCursorW(None, cur_id) {
                let _ = SetCursor(c);
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONUP => {
            if let Ok(mut g) = ui().lock() {
                if g.pressed.is_some() {
                    g.pressed = None;
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_PREVIEW {
                let got_frame = {
                    let mut g = ui().lock().unwrap();
                    if g.mode == UiMode::Studio && g.preview_on {
                        if g.preview.is_none() {
                            g.preview = PreviewReader::try_open();
                        }
                        g.preview
                            .as_mut()
                            .map(|p| p.poll_new_frame())
                            .unwrap_or(false)
                    } else {
                        false
                    }
                };
                if got_frame {
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_CHAR => {
            let ch = char::from_u32(wparam.0 as u32);
            let (editing, is_url) = ui().lock().ok().map(|g| (g.editing_target, g.editing_url)).unwrap_or((None, false));
            if let (Some(idx), Some(c)) = (editing, ch) {
                if !c.is_control() && c.is_ascii() {
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut cfg) = g.config {
                            if let Some(t) = cfg.stream_targets.get_mut(idx) {
                                if is_url {
                                    t.ingest_url.push(c);
                                } else {
                                    t.stream_key.push(c);
                                }
                            }
                        }
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            let (editing, is_url) = ui().lock().ok().map(|g| (g.editing_target, g.editing_url)).unwrap_or((None, false));
            if let Some(idx) = editing {
                if vk == VK_BACK.0 {
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut cfg) = g.config {
                            if let Some(t) = cfg.stream_targets.get_mut(idx) {
                                if is_url {
                                    t.ingest_url.pop();
                                } else {
                                    t.stream_key.pop();
                                }
                            }
                        }
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                    return LRESULT(0);
                } else if vk == VK_RETURN.0 {
                    let target = ui().lock().ok().and_then(|mut g| {
                        g.editing_target = None;
                        g.editing_url = false;
                        g.config.as_ref()?.stream_targets.get(idx).cloned()
                    });
                    if let Some(t) = target {
                        save_target(idx, t, if is_url { "Server URL saved" } else { "Stream key saved" });
                    }
                    let _ = InvalidateRect(hwnd, None, false);
                    return LRESULT(0);
                } else if vk == VK_ESCAPE.0 {
                    if let Ok(mut g) = ui().lock() {
                        g.editing_target = None;
                        g.editing_url = false;
                    }
                    refresh_config();
                    let _ = InvalidateRect(hwnd, None, false);
                    return LRESULT(0);
                }
            }

            if vk == VK_ESCAPE.0 {
                let closed_modal = ui().lock().ok().map(|mut g| {
                    if g.add_source_open {
                        g.add_source_open = false;
                        true
                    } else {
                        false
                    }
                }).unwrap_or(false);
                if closed_modal {
                    let _ = InvalidateRect(hwnd, None, false);
                } else {
                    PostQuitMessage(0);
                }
            } else if vk == VK_F10.0 {
                send_req(IpcRequest::SaveReplay, None);
                let _ = InvalidateRect(hwnd, None, false);
            } else if vk == VK_F11.0 {
                arm_optimistic_guard();
                if let Ok(mut g) = ui().lock() {
                    if let Some(ref mut st) = g.status {
                        st.recording_active = !st.recording_active;
                    }
                }
                send_req(IpcRequest::ToggleRecording, None);
                let _ = InvalidateRect(hwnd, None, false);
            } else if vk == VK_F12.0 {
                arm_optimistic_guard();
                if let Ok(mut g) = ui().lock() {
                    if let Some(ref mut st) = g.status {
                        st.streaming_active = !st.streaming_active;
                    }
                }
                send_req(IpcRequest::ToggleMultistream, None);
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let (prev_hover, tracking, found) = {
                let g = ui().lock().unwrap();
                let found = g
                    .hitboxes
                    .iter()
                    .rev()
                    .find(|b| x >= b.rect.left && x <= b.rect.right && y >= b.rect.top && y <= b.rect.bottom)
                    .map(|b| b.id);
                (g.hover, g.tracking_leave, found)
            };
            if !tracking {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                if let Ok(mut g) = ui().lock() {
                    g.tracking_leave = true;
                }
            }
            if found != prev_hover {
                if let Ok(mut g) = ui().lock() {
                    g.hover = found;
                }
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let mut changed = false;
            if let Ok(mut g) = ui().lock() {
                g.tracking_leave = false;
                if g.hover.is_some() {
                    g.hover = None;
                    changed = true;
                }
            }
            if changed {
                let _ = InvalidateRect(hwnd, None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let (mode, dpi, cur_rep, cur_fps, cur_kbps, cur_prev, clicked, prev_edit) = {
                let g = ui().lock().unwrap();
                let clicked = g
                    .hitboxes
                    .iter()
                    .rev()
                    .find(|b| x >= b.rect.left && x <= b.rect.right && y >= b.rect.top && y <= b.rect.bottom)
                    .map(|b| b.id);
                (
                    g.mode,
                    g.dpi,
                    g.status.as_ref().map(|x| x.replay_seconds).unwrap_or(30),
                    g.config.as_ref().map(|c| c.fps).unwrap_or(60),
                    g.config.as_ref().map(|c| c.bitrate_kbps).unwrap_or(15000),
                    g.preview_on,
                    clicked,
                    g.editing_target,
                )
            };

            if let Some(ei) = prev_edit {
                if clicked != Some(ButtonId::TargetKeyField(ei))
                    && clicked != Some(ButtonId::TargetUrlField(ei))
                {
                    let target = ui().lock().ok().and_then(|mut g| {
                        g.editing_target = None;
                        g.editing_url = false;
                        g.config.as_ref()?.stream_targets.get(ei).cloned()
                    });
                    if let Some(t) = target {
                        save_target(ei, t, "Stream settings saved");
                    }
                }
            }

            match clicked {
                Some(ButtonId::SaveReplay) => send_req(IpcRequest::SaveReplay, None),
                Some(ButtonId::ToggleRec) => {
                    arm_optimistic_guard();
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut st) = g.status {
                            st.recording_active = !st.recording_active;
                            if !st.recording_active {
                                st.recording_pending = false;
                            }
                        }
                    }
                    send_req(IpcRequest::ToggleRecording, None);
                }
                Some(ButtonId::ToggleLive) => {
                    arm_optimistic_guard();
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut st) = g.status {
                            st.streaming_active = !st.streaming_active;
                        }
                    }
                    send_req(IpcRequest::ToggleMultistream, None);
                }
                Some(ButtonId::ToggleReplayEnabled) => {
                    arm_optimistic_guard();
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut st) = g.status {
                            st.replay_enabled = !st.replay_enabled;
                        }
                    }
                    send_req(IpcRequest::ToggleReplay, None);
                }
                Some(ButtonId::TogglePreview) => {
                    let next = !cur_prev;
                    arm_optimistic_guard();
                    if let Ok(mut g) = ui().lock() {
                        g.preview_on = next;
                        if let Some(ref mut st) = g.status {
                            st.preview_enabled = next;
                        }
                    }
                    send_req(IpcRequest::SetPreviewEnabled { enabled: next }, None);
                }
                Some(ButtonId::ToggleMic) => {
                    arm_optimistic_guard();
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut st) = g.status {
                            st.mic_muted = !st.mic_muted;
                        }
                    }
                    send_req(IpcRequest::ToggleMicMute, None);
                }
                Some(ButtonId::ToggleDesk) => {
                    arm_optimistic_guard();
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut st) = g.status {
                            st.desktop_muted = !st.desktop_muted;
                        }
                    }
                    send_req(IpcRequest::ToggleDesktopMute, None);
                }
                Some(ButtonId::SelectDisplay(idx)) => {
                    send_req(IpcRequest::SetCaptureOutput { output_index: idx }, Some("Switching display..."));
                    refresh_config();
                }
                Some(ButtonId::CycleFps) => {
                    let next = if cur_fps >= 60 { 30 } else { 60 };
                    send_req(IpcRequest::SetEncoderSettings { fps: next, bitrate_kbps: cur_kbps }, Some("FPS saved (restart daemon to apply)"));
                    refresh_config();
                }
                Some(ButtonId::CycleBitrate) => {
                    let next = match cur_kbps {
                        0..=9000 => 15_000,
                        9001..=18000 => 25_000,
                        18001..=32000 => 40_000,
                        _ => 8_000,
                    };
                    send_req(IpcRequest::SetEncoderSettings { fps: cur_fps, bitrate_kbps: next }, Some("Bitrate saved (restart daemon to apply)"));
                    refresh_config();
                }
                Some(ButtonId::CycleReplaySecs) => {
                    let next = match cur_rep {
                        0..=20 => 30,
                        21..=45 => 60,
                        46..=90 => 120,
                        _ => 15,
                    };
                    send_req(IpcRequest::SetReplaySeconds { seconds: next }, None);
                    refresh_config();
                }
                Some(ButtonId::OpenConfig) => {
                    let path = ui()
                        .lock()
                        .ok()
                        .and_then(|g| g.config.as_ref().map(|c| c.config_path.clone()))
                        .filter(|p| !p.is_empty())
                        .unwrap_or_else(|| "flux_config.json".into());
                    open_path(hwnd, &path);
                }
                Some(ButtonId::OpenClips) => {
                    let folder = ui()
                        .lock()
                        .ok()
                        .and_then(|g| g.config.as_ref().map(|c| c.output_folder.clone()))
                        .unwrap_or_else(|| {
                            let up = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
                            format!(r"{up}\Videos\Flux")
                        });
                    let _ = std::fs::create_dir_all(&folder);
                    open_path(hwnd, &folder);
                }
                Some(ButtonId::TargetToggle(i)) => {
                    let target = ui().lock().ok().and_then(|mut g| {
                        let t = g.config.as_mut()?.stream_targets.get_mut(i)?;
                        t.enabled = !t.enabled;
                        Some(t.clone())
                    });
                    if let Some(t) = target {
                        let lbl = if t.enabled { "Target enabled" } else { "Target disabled" };
                        save_target(i, t, lbl);
                    }
                }
                Some(ButtonId::TargetKeyField(i)) => {
                    if let Ok(mut g) = ui().lock() {
                        g.editing_target = Some(i);
                        g.editing_url = false;
                    }
                }
                Some(ButtonId::TargetUrlField(i)) => {
                    if let Ok(mut g) = ui().lock() {
                        g.editing_target = Some(i);
                        g.editing_url = true;
                    }
                }
                Some(ButtonId::SetStreamMode(multi)) => {
                    let prim = ui()
                        .lock()
                        .ok()
                        .and_then(|mut g| {
                            let c = g.config.as_mut()?;
                            c.multistream_mode = multi;
                            Some(c.primary_stream_index)
                        })
                        .unwrap_or(1);
                    send_req_cfg(
                        IpcRequest::SetStreamMode {
                            multistream: multi,
                            primary_index: prim,
                        },
                        None,
                    );
                }
                Some(ButtonId::SelectService(i)) => {
                    let multi = ui()
                        .lock()
                        .ok()
                        .and_then(|mut g| {
                            let c = g.config.as_mut()?;
                            c.primary_stream_index = i;
                            Some(c.multistream_mode)
                        })
                        .unwrap_or(false);
                    send_req_cfg(
                        IpcRequest::SetStreamMode {
                            multistream: multi,
                            primary_index: i,
                        },
                        None,
                    );
                }
                Some(ButtonId::LinkYouTube) => {
                    let has_oauth = ui()
                        .lock()
                        .ok()
                        .and_then(|g| g.config.as_ref().map(|c| !c.google_oauth_client_id.trim().is_empty()))
                        .unwrap_or(false);
                    if has_oauth {
                        send_req(IpcRequest::LinkYouTubeAccount, Some("Opening browser for Google sign-in..."));
                    } else {
                        if let Ok(mut g) = ui().lock() {
                            g.mode = UiMode::Settings;
                        }
                        set_toast("Paste your Google OAuth Client ID here (or paste YouTube key directly)");
                    }
                }
                Some(ButtonId::UnlinkYouTube) => {
                    send_req(IpcRequest::UnlinkYouTubeAccount, Some("YouTube account unlinked"));
                    refresh_config();
                }
                Some(ButtonId::PasteOAuthClientId) => {
                    if let Some(cid) = read_clipboard_text(hwnd) {
                        send_req(
                            IpcRequest::SetGoogleOAuthClient {
                                client_id: cid,
                                client_secret: String::new(),
                            },
                            Some("Google OAuth Client ID saved!"),
                        );
                        refresh_config();
                    } else {
                        set_toast("Copy your Google OAuth Client ID first");
                    }
                }
                Some(ButtonId::ClearOAuthClientId) => {
                    send_req(
                        IpcRequest::SetGoogleOAuthClient {
                            client_id: String::new(),
                            client_secret: String::new(),
                        },
                        Some("Google OAuth Client ID cleared"),
                    );
                    refresh_config();
                }
                Some(ButtonId::OpenGoogleConsole) => {
                    open_path(hwnd, "https://console.cloud.google.com/apis/credentials");
                }
                Some(ButtonId::SelectScene(i)) => {
                    if let Ok(mut g) = ui().lock() {
                        if let Some(ref mut c) = g.config {
                            if i < c.scenes.len() {
                                c.active_scene_index = i;
                            }
                        }
                        if let Some(ref mut p) = g.preview {
                            p.has_frame = false;
                        }
                    }
                    send_req_cfg(IpcRequest::SelectScene { index: i }, None);
                }
                Some(ButtonId::AddScene) => {
                    let next_num = ui()
                        .lock()
                        .ok()
                        .and_then(|g| g.config.as_ref().map(|c| c.scenes.len() + 1))
                        .unwrap_or(1);
                    send_req(
                        IpcRequest::AddScene {
                            name: format!("Scene {next_num}"),
                        },
                        None,
                    );
                    refresh_config();
                }
                Some(ButtonId::RemoveScene) => {
                    let idx = ui()
                        .lock()
                        .ok()
                        .and_then(|mut g| {
                            if let Some(ref mut p) = g.preview {
                                p.has_frame = false;
                            }
                            g.config.as_ref().map(|c| c.active_scene_index)
                        })
                        .unwrap_or(0);
                    send_req_cfg(IpcRequest::RemoveScene { index: idx }, None);
                }
                Some(ButtonId::OpenAddSourceModal) => {
                    refresh_enum_sources();
                    if let Ok(mut g) = ui().lock() {
                        g.add_source_open = true;
                        g.add_source_kind = SourceKind::DisplayCapture;
                    }
                }
                Some(ButtonId::CloseAddSourceModal) => {
                    if let Ok(mut g) = ui().lock() {
                        g.add_source_open = false;
                    }
                }
                Some(ButtonId::PickSourceKind(k)) => {
                    if let Ok(mut g) = ui().lock() {
                        g.add_source_kind = k;
                    }
                }
                Some(ButtonId::AddEnumeratedSource(idx)) => {
                    let (kind, label) = {
                        let g = ui().lock().unwrap();
                        let k = g.add_source_kind;
                        let lbl = match k {
                            SourceKind::DisplayCapture => g.enum_sources.displays.get(idx).cloned().unwrap_or_else(|| format!("Display {idx}")),
                            SourceKind::WindowCapture => g.enum_sources.windows.get(idx).cloned().unwrap_or_default(),
                            SourceKind::GameCapture => {
                                if idx == 0 {
                                    "Auto Foreground Game".into()
                                } else {
                                    g.enum_sources.windows.get(idx - 1).cloned().unwrap_or_else(|| "Auto Foreground Game".into())
                                }
                            }
                            SourceKind::AudioOutputCapture => g.enum_sources.audio_outputs.get(idx).cloned().unwrap_or_else(|| "Desktop Audio".into()),
                            SourceKind::AudioInputCapture => g.enum_sources.audio_inputs.get(idx).cloned().unwrap_or_else(|| "Microphone".into()),
                            _ => String::new(),
                        };
                        (k, lbl)
                    };
                    let src = SourceItem {
                        id: new_source_id("src"),
                        name: source_kind_name(kind).into(),
                        kind,
                        visible: true,
                        locked: false,
                        target_index: idx as u32,
                        target_label: label,
                        anchor: OverlayAnchor::Full,
                        color_hex: "#2CE57A".into(),
                        scale_pct: 100,
                    };
                    send_req(IpcRequest::AddSource { source: src }, None);
                    if let Ok(mut g) = ui().lock() {
                        g.add_source_open = false;
                    }
                    refresh_config();
                }
                Some(ButtonId::AddCustomPreset(idx)) => {
                    let kind = ui().lock().ok().map(|g| g.add_source_kind).unwrap_or(SourceKind::TextOverlay);
                    let src = match kind {
                        SourceKind::TextOverlay => {
                            let (lbl, anchor, scale) = match idx {
                                0 => ("LIVE NOW".into(), OverlayAnchor::TopLeft, 100),
                                1 => ("JUST CHATTING".into(), OverlayAnchor::TopLeft, 100),
                                2 => ("STARTING SOON".into(), OverlayAnchor::Center, 150),
                                3 => ("BE RIGHT BACK".into(), OverlayAnchor::Center, 150),
                                _ => {
                                    let clip = read_clipboard_text(hwnd).unwrap_or_else(|| "CUSTOM TEXT".into());
                                    (clip, OverlayAnchor::TopRight, 100)
                                }
                            };
                            SourceItem {
                                id: new_source_id("txt"),
                                name: "Text Overlay".into(),
                                kind,
                                visible: true,
                                locked: false,
                                target_index: 0,
                                target_label: lbl,
                                anchor,
                                color_hex: "#2CE57A".into(),
                                scale_pct: scale,
                            }
                        }
                        SourceKind::ImageOverlay => {
                            let path = if idx == 0 {
                                read_clipboard_text(hwnd).unwrap_or_else(|| "logo.png".into())
                            } else {
                                "logo.png".into()
                            };
                            SourceItem {
                                id: new_source_id("img"),
                                name: "Image Overlay".into(),
                                kind,
                                visible: true,
                                locked: false,
                                target_index: 0,
                                target_label: path,
                                anchor: OverlayAnchor::TopRight,
                                color_hex: "#4896FF".into(),
                                scale_pct: 100,
                            }
                        }
                        _ => {
                            let (name, hex) = match idx {
                                0 => ("Obsidian Slate", "#0B1117"),
                                1 => ("Broadcast Navy", "#0D1829"),
                                2 => ("Emerald Dark", "#0A1912"),
                                3 => ("Crimson Dark", "#1E0C10"),
                                _ => ("Charcoal", "#181818"),
                            };
                            SourceItem {
                                id: new_source_id("col"),
                                name: name.into(),
                                kind: SourceKind::ColorSource,
                                visible: true,
                                locked: false,
                                target_index: 0,
                                target_label: name.into(),
                                anchor: OverlayAnchor::Full,
                                color_hex: hex.into(),
                                scale_pct: 100,
                            }
                        }
                    };
                    send_req(IpcRequest::AddSource { source: src }, None);
                    if let Ok(mut g) = ui().lock() {
                        g.add_source_open = false;
                    }
                    refresh_config();
                }
                Some(ButtonId::ToggleSourceVis(i)) => {
                    let sid = ui().lock().ok().and_then(|mut g| {
                        let c = g.config.as_mut()?;
                        let s_item = c.scenes.get_mut(c.active_scene_index)?.sources.get_mut(i)?;
                        s_item.visible = !s_item.visible;
                        let id = s_item.id.clone();
                        if let Some(ref mut p) = g.preview {
                            p.has_frame = false;
                        }
                        Some(id)
                    });
                    if let Some(id) = sid {
                        send_req_cfg(IpcRequest::ToggleSourceVisible { source_id: id }, None);
                    }
                }
                Some(ButtonId::ToggleSourceLock(i)) => {
                    let sid = ui().lock().ok().and_then(|mut g| {
                        let c = g.config.as_mut()?;
                        let s_item = c.scenes.get_mut(c.active_scene_index)?.sources.get_mut(i)?;
                        s_item.locked = !s_item.locked;
                        Some(s_item.id.clone())
                    });
                    if let Some(id) = sid {
                        send_req_cfg(IpcRequest::ToggleSourceLocked { source_id: id }, None);
                    }
                }
                Some(ButtonId::MoveSourceUp(i)) => {
                    let sid = ui().lock().ok().and_then(|mut g| {
                        let c = g.config.as_mut()?;
                        let sources = &mut c.scenes.get_mut(c.active_scene_index)?.sources;
                        let id = sources.get(i)?.id.clone();
                        if i > 0 {
                            sources.swap(i, i - 1);
                        }
                        Some(id)
                    });
                    if let Some(id) = sid {
                        send_req_cfg(IpcRequest::MoveSourceOrder { source_id: id, delta: -1 }, None);
                    }
                }
                Some(ButtonId::MoveSourceDown(i)) => {
                    let sid = ui().lock().ok().and_then(|mut g| {
                        let c = g.config.as_mut()?;
                        let sources = &mut c.scenes.get_mut(c.active_scene_index)?.sources;
                        let id = sources.get(i)?.id.clone();
                        if i + 1 < sources.len() {
                            sources.swap(i, i + 1);
                        }
                        Some(id)
                    });
                    if let Some(id) = sid {
                        send_req_cfg(IpcRequest::MoveSourceOrder { source_id: id, delta: 1 }, None);
                    }
                }
                Some(ButtonId::DeleteSource(i)) => {
                    let sid = ui().lock().ok().and_then(|mut g| {
                        let c = g.config.as_mut()?;
                        let sources = &mut c.scenes.get_mut(c.active_scene_index)?.sources;
                        if i < sources.len() {
                            let removed = sources.remove(i);
                            if matches!(removed.kind, SourceKind::DisplayCapture | SourceKind::WindowCapture | SourceKind::GameCapture) {
                                if let Some(ref mut p) = g.preview {
                                    p.has_frame = false;
                                }
                            }
                            Some(removed.id)
                        } else {
                            None
                        }
                    });
                    if let Some(id) = sid {
                        send_req_cfg(IpcRequest::RemoveSource { source_id: id }, None);
                    }
                }
                Some(ButtonId::CycleSourceProp(i)) => {
                    let src_opt = ui().lock().ok().and_then(|g| {
                        let c = g.config.as_ref()?;
                        c.scenes.get(c.active_scene_index)?.sources.get(i).cloned()
                    });
                    if let Some(mut s_item) = src_opt {
                        match s_item.kind {
                            SourceKind::DisplayCapture => {
                                s_item.target_index = if s_item.target_index == 0 { 1 } else { 0 };
                                s_item.target_label = format!("Display {}", s_item.target_index);
                            }
                            SourceKind::TextOverlay | SourceKind::ImageOverlay | SourceKind::ColorSource => {
                                s_item.anchor = next_anchor(s_item.anchor);
                            }
                            _ => {}
                        }
                        send_req(IpcRequest::UpdateSource { source: s_item }, Some("Source updated"));
                        refresh_config();
                    }
                }
                Some(ButtonId::TargetShowKey(i)) => {
                    if let Ok(mut g) = ui().lock() {
                        if i < g.show_key.len() {
                            g.show_key[i] = !g.show_key[i];
                        }
                    }
                }
                Some(ButtonId::TargetPasteKey(i)) => {
                    if let Some(key) = read_clipboard_text(hwnd) {
                        let target = ui().lock().ok().and_then(|mut g| {
                            let t = g.config.as_mut()?.stream_targets.get_mut(i)?;
                            t.stream_key = key;
                            t.enabled = true;
                            Some(t.clone())
                        });
                        if let Some(t) = target {
                            save_target(i, t, "Key pasted & target enabled!");
                        }
                    } else {
                        set_toast("Clipboard is empty");
                    }
                }
                Some(ButtonId::TargetClearKey(i)) => {
                    let target = ui().lock().ok().and_then(|mut g| {
                        let t = g.config.as_mut()?.stream_targets.get_mut(i)?;
                        t.stream_key.clear();
                        t.enabled = false;
                        Some(t.clone())
                    });
                    if let Some(t) = target {
                        save_target(i, t, "Stream key cleared");
                    }
                }
                Some(ButtonId::SwitchMode(next_mode)) => {
                    let style_changed = (mode == UiMode::SlimBar) != (next_mode == UiMode::SlimBar);
                    if let Ok(mut g) = ui().lock() {
                        g.mode = next_mode;
                        g.hover = None;
                        g.editing_target = None;
                        g.editing_url = false;
                        g.add_source_open = false;
                    }
                    if style_changed {
                        apply_window_mode(hwnd, next_mode, dpi);
                    }
                }
                Some(ButtonId::Close) => PostQuitMessage(0),
                None => {
                    if mode == UiMode::SlimBar {
                        let _ = ReleaseCapture();
                        let _ = SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
                    }
                }
            }
            let _ = InvalidateRect(hwnd, None, false);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            paint_all(hwnd, hdc);
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}
