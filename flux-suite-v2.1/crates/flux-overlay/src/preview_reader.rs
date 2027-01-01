use flux_protocol::{
    PREVIEW_HEADER_BYTES, PREVIEW_MAGIC, PREVIEW_MAX_H, PREVIEW_MAX_W, PREVIEW_SHM_BYTES,
    PREVIEW_SHM_NAME,
};
use std::sync::atomic::{AtomicU32, Ordering};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT};
use windows::Win32::Graphics::Gdi::{
    SetStretchBltMode, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLORONCOLOR,
    DIB_RGB_COLORS, HDC, SRCCOPY,
};
use windows::Win32::System::Memory::{
    MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
};

pub struct PreviewReader {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    last_seq: u32,
    pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub src_width: u32,
    pub src_height: u32,
    pub has_frame: bool,
}

unsafe impl Send for PreviewReader {}

impl PreviewReader {
    pub fn try_open() -> Option<Self> {
        unsafe {
            let name = HSTRING::from(PREVIEW_SHM_NAME);
            let handle = OpenFileMappingW(FILE_MAP_READ.0, false, &name).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, PREVIEW_SHM_BYTES);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self {
                handle,
                view,
                last_seq: 0,
                pixels: vec![0u8; (PREVIEW_MAX_W * PREVIEW_MAX_H * 4) as usize],
                width: 0,
                height: 0,
                src_width: 0,
                src_height: 0,
                has_frame: false,
            })
        }
    }

    /// Returns `true` if a newer preview frame was read into `self.pixels`.
    pub fn poll_new_frame(&mut self) -> bool {
        if self.view.Value.is_null() {
            return false;
        }
        unsafe {
            let base = self.view.Value as *const u8;
            let hdr = base as *const u32;
            let magic = hdr.read_volatile();
            if magic != PREVIEW_MAGIC {
                return false;
            }
            let seq = (&*(hdr.add(1) as *const AtomicU32)).load(Ordering::Acquire);
            if seq == 0 || seq == self.last_seq {
                return false;
            }
            let w = hdr.add(2).read_volatile();
            let h = hdr.add(3).read_volatile();
            let stride = hdr.add(4).read_volatile();
            let sw = hdr.add(5).read_volatile();
            let sh = hdr.add(6).read_volatile();
            if w == 0 || h == 0 {
                // Daemon explicitly cleared the preview (scene switch or target minimized/closed)
                self.last_seq = seq;
                self.width = 0;
                self.height = 0;
                self.has_frame = false;
                return true;
            }
            if w > PREVIEW_MAX_W || h > PREVIEW_MAX_H {
                return false;
            }
            let copy_len = (stride as usize).saturating_mul(h as usize);
            if copy_len == 0 || PREVIEW_HEADER_BYTES + copy_len > PREVIEW_SHM_BYTES {
                return false;
            }
            std::ptr::copy_nonoverlapping(
                base.add(PREVIEW_HEADER_BYTES),
                self.pixels.as_mut_ptr(),
                copy_len,
            );
            // Only accept frame if seq did not change mid-copy
            let seq_after = (&*(hdr.add(1) as *const AtomicU32)).load(Ordering::Acquire);
            if seq_after != seq {
                return false;
            }
            self.last_seq = seq;
            self.width = w;
            self.height = h;
            self.src_width = sw;
            self.src_height = sh;
            self.has_frame = true;
            true
        }
    }

    /// Draws the latest frame letterboxed with preserved aspect ratio inside `dest`.
    pub unsafe fn draw_fit(&self, hdc: HDC, dest: RECT) {
        if !self.has_frame || self.width == 0 || self.height == 0 {
            return;
        }
        let dw = (dest.right - dest.left).max(1);
        let dh = (dest.bottom - dest.top).max(1);
        let scale = (dw as f64 / self.width as f64).min(dh as f64 / self.height as f64);
        let fit_w = ((self.width as f64 * scale).round() as i32).max(1);
        let fit_h = ((self.height as f64 * scale).round() as i32).max(1);
        let dx = dest.left + (dw - fit_w) / 2;
        let dy = dest.top + (dh - fit_h) / 2;

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.width as i32,
                biHeight: -(self.height as i32), // top-down BGRA
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        // COLORONCOLOR is 5-10x faster than CPU HALFTONE on 2560x1600 windows;
        // DXGI VideoProcessorBlt already hardware-filtered the 864x540 preview surface.
        let _ = SetStretchBltMode(hdc, COLORONCOLOR);
        let _ = StretchDIBits(
            hdc,
            dx,
            dy,
            fit_w,
            fit_h,
            0,
            0,
            self.width as i32,
            self.height as i32,
            Some(self.pixels.as_ptr() as *const _),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

impl Drop for PreviewReader {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
