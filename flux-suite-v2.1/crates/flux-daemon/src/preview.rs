use anyhow::{Context, Result};
use flux_protocol::{
    PREVIEW_HEADER_BYTES, PREVIEW_MAGIC, PREVIEW_MAX_H, PREVIEW_MAX_W, PREVIEW_SHM_BYTES,
    PREVIEW_SHM_NAME,
};
use std::sync::atomic::{AtomicU32, Ordering};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

/// Shared-memory ring slot (`Local\FluxPreviewFrameV1`) carrying GPU-downscaled BGRA
/// preview frames to `Flux Studio`. Zero writes occur when the UI is closed or preview is off.
pub struct PreviewShmWriter {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    seq: u32,
}

unsafe impl Send for PreviewShmWriter {}

impl PreviewShmWriter {
    pub fn create() -> Result<Self> {
        unsafe {
            let name = HSTRING::from(PREVIEW_SHM_NAME);
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                PREVIEW_SHM_BYTES as u32,
                &name,
            )
            .context("CreateFileMappingW for preview shm failed")?;

            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, PREVIEW_SHM_BYTES);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                anyhow::bail!("MapViewOfFile for preview shm returned null");
            }

            // Initialize magic and seq=0
            let hdr = view.Value as *mut u32;
            hdr.write_volatile(PREVIEW_MAGIC);
            hdr.add(1).write_volatile(0);

            Ok(Self {
                handle,
                view,
                seq: 0,
            })
        }
    }

    pub fn write_bgra(
        &mut self,
        src_ptr: *const u8,
        src_pitch: usize,
        width: u32,
        height: u32,
        src_width: u32,
        src_height: u32,
    ) {
        if src_ptr.is_null() || width == 0 || height == 0 {
            return;
        }
        let w = width.min(PREVIEW_MAX_W);
        let h = height.min(PREVIEW_MAX_H);
        let row_bytes = (w * 4) as usize;

        unsafe {
            let base = self.view.Value as *mut u8;
            let dst_pixels = base.add(PREVIEW_HEADER_BYTES);
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    src_ptr.add(y * src_pitch),
                    dst_pixels.add(y * row_bytes),
                    row_bytes,
                );
            }

            let hdr = base as *mut u32;
            hdr.write_volatile(PREVIEW_MAGIC);
            hdr.add(2).write_volatile(w);
            hdr.add(3).write_volatile(h);
            hdr.add(4).write_volatile(row_bytes as u32);
            hdr.add(5).write_volatile(src_width);
            hdr.add(6).write_volatile(src_height);
            hdr.add(7).write_volatile(0);

            self.seq = self.seq.wrapping_add(1).max(1);
            let seq_atomic = &*(hdr.add(1) as *const AtomicU32);
            seq_atomic.store(self.seq, Ordering::Release);
        }
    }

    /// Clears the shared preview slot so `Flux Studio` immediately drops stale frames
    /// when switching scenes or when a Window/Game target is minimized or closed.
    pub fn clear(&mut self) {
        unsafe {
            let hdr = self.view.Value as *mut u32;
            hdr.write_volatile(PREVIEW_MAGIC);
            hdr.add(2).write_volatile(0);
            hdr.add(3).write_volatile(0);
            hdr.add(4).write_volatile(0);
            self.seq = self.seq.wrapping_add(1).max(1);
            let seq_atomic = &*(hdr.add(1) as *const AtomicU32);
            seq_atomic.store(self.seq, Ordering::Release);
        }
    }
}

impl Drop for PreviewShmWriter {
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
