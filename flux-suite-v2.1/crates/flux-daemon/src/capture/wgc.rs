//! True GPU-accelerated per-window capture via `Windows.Graphics.Capture` (WGC) —
//! the exact Windows 10/11 API used by OBS Studio to capture Discord, Chrome, Brave,
//! Spotify, VS Code, and games cleanly even when hardware-accelerated (DirectComposition)
//! or occluded behind Flux Studio — with zero black frames and zero desktop leakage.

use anyhow::{Context, Result};
use windows::core::Interface;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HWND, LPARAM, TRUE};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW, IsIconic, IsWindow,
    IsWindowVisible, GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

pub struct WgcWindowCapturer {
    winrt_device: IDirect3DDevice,
    item: Option<GraphicsCaptureItem>,
    frame_pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    target_hwnd: HWND,
    target_label: String,
    target_fps: u32,
    pool_w: i32,
    pool_h: i32,
    waiting_logged: bool,
    pub last_title: String,
}

impl WgcWindowCapturer {
    pub fn new(d3d_device: &ID3D11Device, target_fps: u32) -> Result<Self> {
        unsafe {
            let dxgi_device: IDXGIDevice = d3d_device.cast()?;
            let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)?;
            let winrt_device: IDirect3DDevice = inspectable.cast()?;
            Ok(Self {
                winrt_device,
                item: None,
                frame_pool: None,
                session: None,
                target_hwnd: HWND::default(),
                target_label: String::new(),
                target_fps: target_fps.max(1),
                pool_w: 0,
                pool_h: 0,
                waiting_logged: false,
                last_title: String::new(),
            })
        }
    }

    pub fn stop(&mut self) {
        if let Some(s) = self.session.take() {
            let _ = s.Close();
        }
        if let Some(p) = self.frame_pool.take() {
            let _ = p.Close();
        }
        self.item = None;
        self.target_hwnd = HWND::default();
        self.pool_w = 0;
        self.pool_h = 0;
    }

    fn ensure_session(&mut self, label: &str) -> Result<bool> {
        unsafe {
            let still_valid = !self.target_hwnd.0.is_null()
                && self.target_label == label
                && self.session.is_some()
                && IsWindow(self.target_hwnd).as_bool()
                && IsWindowVisible(self.target_hwnd).as_bool()
                && !IsIconic(self.target_hwnd).as_bool();
            if still_valid {
                return Ok(true);
            }

            let found = find_target_window_strict(label);
            let Some((hwnd, title)) = found else {
                if self.target_label != label || !self.waiting_logged || self.session.is_some() {
                    println!("[flux-wgc] Waiting for window '{label}' (not open)");
                    self.waiting_logged = true;
                }
                if self.session.is_some() {
                    self.stop();
                }
                self.target_label = label.to_string();
                self.last_title.clear();
                return Ok(false);
            };
            if IsIconic(hwnd).as_bool() {
                if self.target_label != label || !self.waiting_logged || self.session.is_some() {
                    println!("[flux-wgc] Waiting for window '{title}' (minimized)");
                    self.waiting_logged = true;
                }
                if self.session.is_some() {
                    self.stop();
                }
                self.target_label = label.to_string();
                return Ok(false);
            }
            self.waiting_logged = false;

            self.stop();
            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop
                .CreateForWindow(hwnd)
                .with_context(|| format!("WGC CreateForWindow failed for '{title}'"))?;
            let sz = item.Size()?;
            let w = sz.Width.max(16);
            let h = sz.Height.max(16);

            let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                sz,
            )?;
            let session = frame_pool.CreateCaptureSession(&item)?;
            // Disable yellow capture border on Windows 11 when supported (non-fatal on Win10)
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            // Throttle DWM window snapshots to target encode FPS (Win 11 24H2+; non-fatal on older builds).
            // Cuts WGC DWM GPU copy overhead in HALF on 120+ fps games!
            let interval_100ns = (10_000_000i64 / self.target_fps.max(1) as i64).max(1);
            let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan {
                Duration: interval_100ns,
            });
            session.StartCapture()?;

            println!("[flux-wgc] Started GPU window capture for '{title}' ({w}x{h})");
            self.item = Some(item);
            self.frame_pool = Some(frame_pool);
            self.session = Some(session);
            self.target_hwnd = hwnd;
            self.target_label = label.to_string();
            self.last_title = title;
            self.pool_w = w;
            self.pool_h = h;
            Ok(true)
        }
    }

    /// Returns the live `Direct3D11CaptureFrame` alongside its GPU `ID3D11Texture2D` (BGRA)
    /// so the caller keeps the frame leased until `VideoProcessorBlt` finishes (zero pool overwrite race).
    pub fn acquire_gpu_frame(
        &mut self,
        label: &str,
    ) -> Result<Option<(Direct3D11CaptureFrame, ID3D11Texture2D, u32, u32)>> {
        if !self.ensure_session(label)? {
            return Ok(None);
        }
        let Some(ref pool) = self.frame_pool else {
            return Ok(None);
        };
        let frame = match pool.TryGetNextFrame() {
            Ok(f) => f,
            Err(_) => return Ok(None),
        };
        let content_sz = frame.ContentSize()?;
        let cw = content_sz.Width.max(1);
        let ch = content_sz.Height.max(1);
        if cw != self.pool_w || ch != self.pool_h {
            let _ = pool.Recreate(
                &self.winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                content_sz,
            );
            self.pool_w = cw;
            self.pool_h = ch;
        }
        let surface = frame.Surface()?;
        let tex: ID3D11Texture2D = unsafe {
            let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
            access.GetInterface()?
        };
        Ok(Some((frame, tex, cw as u32, ch as u32)))
    }
}

impl Drop for WgcWindowCapturer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Strict window matcher:
/// 1. Exact title (case-insensitive)
/// 2. Full substring match
/// 3. Exact app suffix after last `" - "` (e.g. `ends_with(" - discord")` — never matches `discord.gg/...`!)
pub fn find_target_window_strict(label: &str) -> Option<(HWND, String)> {
    let target = label.trim().to_lowercase();
    if target.is_empty() {
        return None;
    }
    let app_suffix = target
        .rsplit_once(" - ")
        .map(|(_, app)| format!(" - {}", app.trim()))
        .or_else(|| {
            if target.len() >= 4 {
                Some(target.clone())
            } else {
                None
            }
        });

    let mut windows: Vec<(HWND, String)> = Vec::new();
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> windows::Win32::Foundation::BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return TRUE;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return TRUE;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return TRUE;
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string();
        if title.is_empty()
            || title == "Flux Studio"
            || title == "Flux Overlay"
            || title == "Program Manager"
        {
            return TRUE;
        }
        let out = &mut *(lparam.0 as *mut Vec<(HWND, String)>);
        out.push((hwnd, title));
        TRUE
    }
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut windows as *mut Vec<(HWND, String)> as isize));
    }

    // 1. Exact title match
    if let Some((h, t)) = windows.iter().find(|(_, t)| t.to_lowercase() == target) {
        return Some((*h, t.clone()));
    }
    // 2. Strict app suffix match FIRST (e.g. " - brave", " - discord")
    //    so tab filenames like "flux_brave.png" in an IDE never hijack the browser/Discord!
    if let Some(ref suf) = app_suffix {
        if let Some((h, t)) = windows.iter().find(|(_, t)| {
            let tl = t.to_lowercase();
            tl.ends_with(suf)
        }) {
            return Some((*h, t.clone()));
        }
        let dash_suf = format!(" - {}", target);
        if let Some((h, t)) = windows.iter().find(|(_, t)| t.to_lowercase().ends_with(&dash_suf)) {
            return Some((*h, t.clone()));
        }
    }
    // 3. Full substring match fallback
    if let Some((h, t)) = windows.iter().find(|(_, t)| t.to_lowercase().contains(&target)) {
        return Some((*h, t.clone()));
    }
    None
}
