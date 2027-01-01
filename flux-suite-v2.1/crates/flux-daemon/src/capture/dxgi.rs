use anyhow::{Context, Result};
use flux_protocol::{PREVIEW_MAX_H, PREVIEW_MAX_W};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use crate::preview::PreviewShmWriter;

pub const NV12_RING_SLOTS: usize = 4;

/// A single GPU-resident NV12 frame acquired from the ring buffer.
/// `in_flight` stays `true` from before `ProcessInput` until Media Foundation's
/// `IMFTrackedSample` callback confirms all references to the sample are released.
pub struct Nv12Frame {
    pub texture: ID3D11Texture2D,
    pub in_flight: Arc<AtomicBool>,
}

struct Nv12Slot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    in_flight: Arc<AtomicBool>,
}

pub struct DxgiCapturer {
    adapter_index: u32,
    output_index: u32,
    device: ID3D11Device,
    _context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    vp_enum: ID3D11VideoProcessorEnumerator,
    video_processor: ID3D11VideoProcessor,
    preview_vp_enum: Option<ID3D11VideoProcessorEnumerator>,
    preview_vp: Option<ID3D11VideoProcessor>,
    preview_tex: Option<ID3D11Texture2D>,
    preview_out_view: Option<ID3D11VideoProcessorOutputView>,
    preview_staging: Option<[ID3D11Texture2D; 2]>,
    preview_stg_idx: usize,
    preview_stg_primed: bool,
    preview_w: u32,
    preview_h: u32,
    nv12_slots: Vec<Nv12Slot>,
    next_slot: usize,
    ring_full_skips: u64,
    duplication: Option<IDXGIOutputDuplication>,
    frame_held: bool,
    bgra_upload_tex: Option<ID3D11Texture2D>,
    bgra_staging_tex: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
}

impl DxgiCapturer {
    pub fn new(adapter_index: u32, output_index: u32) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let adapter = factory.EnumAdapters1(adapter_index)?;
            let output = adapter.EnumOutputs(output_index)?;
            let output1: IDXGIOutput1 = output.cast()?;
            let desc = output.GetDesc()?;

            let width = ((desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32) & !1;
            let height = ((desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32) & !1;

            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;

            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .context("D3D11CreateDevice failed")?;

            let device = device.context("Null D3D11Device")?;
            let context = context.context("Null D3D11DeviceContext")?;
            let multithread: ID3D11Multithread = device.cast()?;
            let _ = multithread.SetMultithreadProtected(true);
            // Yield WDDM GPU scheduling priority to the foreground 3D game while keeping NVENC fed.
            if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
                let _ = dxgi_dev.SetGPUThreadPriority(-4);
            }

            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;

            let vp_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                InputWidth: width,
                InputHeight: height,
                OutputFrameRate: DXGI_RATIONAL { Numerator: 60, Denominator: 1 },
                OutputWidth: width,
                OutputHeight: height,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };

            let vp_enum = video_device.CreateVideoProcessorEnumerator(&vp_desc)?;
            let video_processor = video_device.CreateVideoProcessor(&vp_enum, 0)?;

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };

            let mut nv12_slots = Vec::with_capacity(NV12_RING_SLOTS);
            for _ in 0..NV12_RING_SLOTS {
                let mut nv12_tex: Option<ID3D11Texture2D> = None;
                device.CreateTexture2D(&tex_desc, None, Some(&mut nv12_tex))?;
                let texture = nv12_tex.context("Failed to allocate NV12 VRAM surface")?;

                let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
                video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &vp_enum,
                    &out_view_desc,
                    Some(&mut out_view),
                )?;
                let output_view = out_view.context("Null output view")?;

                nv12_slots.push(Nv12Slot {
                    texture,
                    output_view,
                    in_flight: Arc::new(AtomicBool::new(false)),
                });
            }

            let duplication = output1.DuplicateOutput(&device)?;

            // Build optional GPU-downscaled BGRA preview surface (fits cleanly inside 960x540).
            // Never blits/maps unless Flux Studio is open and preview is enabled!
            let scale = (PREVIEW_MAX_W as f64 / width.max(1) as f64)
                .min(PREVIEW_MAX_H as f64 / height.max(1) as f64)
                .min(1.0);
            let preview_w = (((width as f64 * scale).round() as u32) & !1).clamp(2, PREVIEW_MAX_W);
            let preview_h = (((height as f64 * scale).round() as u32) & !1).clamp(2, PREVIEW_MAX_H);

            let (preview_vp_enum, preview_vp, preview_tex, preview_out_view, preview_staging) =
                init_preview_resources(&device, &video_device, width, height, preview_w, preview_h)
                    .unwrap_or_else(|e| {
                        eprintln!("[flux-preview] Disabled preview surface: {e:#}");
                        (None, None, None, None, None)
                    });

            println!(
                "[flux-dxgi] Initialized {NV12_RING_SLOTS}-slot NV12 VRAM ring ({width}x{height}, preview {preview_w}x{preview_h})"
            );

            Ok(Self {
                adapter_index,
                output_index,
                device,
                _context: context,
                video_device,
                video_context,
                vp_enum,
                video_processor,
                preview_vp_enum,
                preview_vp,
                preview_tex,
                preview_out_view,
                preview_staging,
                preview_stg_idx: 0,
                preview_stg_primed: false,
                preview_w,
                preview_h,
                nv12_slots,
                next_slot: 0,
                ring_full_skips: 0,
                duplication: Some(duplication),
                frame_held: false,
                bgra_upload_tex: None,
                bgra_staging_tex: None,
                width,
                height,
            })
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn d3d_device(&self) -> &ID3D11Device {
        &self.device
    }

    pub fn ring_full_skips(&self) -> u64 {
        self.ring_full_skips
    }

    /// Queries the current desktop resolution of the configured DXGI output.
    pub fn query_output_size(&self) -> Result<(u32, u32)> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let adapter = factory.EnumAdapters1(self.adapter_index)?;
            let output = adapter.EnumOutputs(self.output_index)?;
            let desc = output.GetDesc()?;
            let w = ((desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32) & !1;
            let h = ((desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32) & !1;
            Ok((w, h))
        }
    }

    /// Cheaply recreates only `IDXGIOutputDuplication` on the existing `ID3D11Device`
    /// when desktop resolution is unchanged. Returns `Ok(false)` if resolution changed
    /// (caller must rebuild capturer + NV12 ring + encoder together).
    pub fn reacquire_duplication(&mut self) -> Result<bool> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let adapter = factory.EnumAdapters1(self.adapter_index)?;
            let output = adapter.EnumOutputs(self.output_index)?;
            let desc = output.GetDesc()?;
            let w = ((desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32) & !1;
            let h = ((desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32) & !1;
            if w != self.width || h != self.height {
                return Ok(false);
            }
            // Release old duplication handle BEFORE calling DuplicateOutput so DXGI
            // does not hand back a handle attached to an invalidated transition state.
            self.frame_held = false;
            self.duplication = None;
            let output1: IDXGIOutput1 = output.cast()?;
            let new_dup = output1.DuplicateOutput(&self.device)?;
            self.duplication = Some(new_dup);
            Ok(true)
        }
    }

    /// Picks the next ring slot whose `in_flight` flag is `false` (NVENC released its sample).
    fn find_free_slot(&mut self) -> Option<usize> {
        let len = self.nv12_slots.len();
        for offset in 0..len {
            let idx = (self.next_slot + offset) % len;
            if !self.nv12_slots[idx].in_flight.load(Ordering::Acquire) {
                self.next_slot = (idx + 1) % len;
                return Some(idx);
            }
        }
        None
    }

    pub fn acquire_nv12_gpu_frame(
        &mut self,
        timeout_ms: u32,
        preview_writer: Option<&mut PreviewShmWriter>,
    ) -> Result<Option<Nv12Frame>> {
        // Never overwrite a VRAM slot while the async NVENC MFT still holds its sample
        let slot_idx = match self.find_free_slot() {
            Some(idx) => idx,
            None => {
                self.ring_full_skips += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
                return Ok(None);
            }
        };

        unsafe {
            let dup = self
                .duplication
                .as_ref()
                .context("DXGI output duplication not active")?;
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;

            match dup.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) {
                Ok(()) => {
                    if frame_info.AccumulatedFrames == 0 {
                        let _ = dup.ReleaseFrame();
                        return Ok(None);
                    }
                    let res = resource.context("Missing DXGI frame resource")?;
                    let bgra_tex: ID3D11Texture2D = res.cast()?;

                    let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: 0,
                            },
                        },
                    };

                    let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
                    self.video_device.CreateVideoProcessorInputView(
                        &bgra_tex,
                        &self.vp_enum,
                        &in_view_desc,
                        Some(&mut in_view),
                    )?;

                    let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                        Enable: true.into(),
                        pInputSurface: std::mem::ManuallyDrop::new(in_view),
                        ..Default::default()
                    }];

                    let slot = &self.nv12_slots[slot_idx];
                    let blt_res = self.video_context.VideoProcessorBlt(
                        &self.video_processor,
                        &slot.output_view,
                        0,
                        &streams,
                    );

                    // Release per-frame ID3D11VideoProcessorInputView COM object (prevents 60/sec leak)
                    std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                    blt_res?;

                    // Optional GPU-downscaled preview copy (double-buffered, DO_NOT_WAIT — zero GPU stall!)
                    if let Some(writer) = preview_writer {
                        if let (
                            Some(ref p_enum),
                            Some(ref p_vp),
                            Some(ref p_tex),
                            Some(ref p_out),
                            Some(ref p_stgs),
                        ) = (
                            &self.preview_vp_enum,
                            &self.preview_vp,
                            &self.preview_tex,
                            &self.preview_out_view,
                            &self.preview_staging,
                        ) {
                            let mut p_in_view: Option<ID3D11VideoProcessorInputView> = None;
                            if self
                                .video_device
                                .CreateVideoProcessorInputView(
                                    &bgra_tex,
                                    p_enum,
                                    &in_view_desc,
                                    Some(&mut p_in_view),
                                )
                                .is_ok()
                            {
                                let mut p_streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                                    Enable: true.into(),
                                    pInputSurface: std::mem::ManuallyDrop::new(p_in_view),
                                    ..Default::default()
                                }];
                                let p_res = self.video_context.VideoProcessorBlt(
                                    p_vp,
                                    p_out,
                                    0,
                                    &p_streams,
                                );
                                std::mem::ManuallyDrop::drop(&mut p_streams[0].pInputSurface);
                                if p_res.is_ok() {
                                    let write_idx = self.preview_stg_idx;
                                    let read_idx = 1 - write_idx;
                                    self._context.CopyResource(&p_stgs[write_idx], p_tex);
                                    if self.preview_stg_primed {
                                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                        if self
                                            ._context
                                            .Map(
                                                &p_stgs[read_idx],
                                                0,
                                                D3D11_MAP_READ,
                                                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                                                Some(&mut mapped),
                                            )
                                            .is_ok()
                                        {
                                            writer.write_bgra(
                                                mapped.pData as *const u8,
                                                mapped.RowPitch as usize,
                                                self.preview_w,
                                                self.preview_h,
                                                self.width,
                                                self.height,
                                            );
                                            self._context.Unmap(&p_stgs[read_idx], 0);
                                        }
                                    }
                                    self.preview_stg_primed = true;
                                    self.preview_stg_idx = read_idx;
                                }
                            }
                        }
                    }

                    // Release DWM's duplication frame IMMEDIATELY after VideoProcessorBlt!
                    // NVENC reads from our own NV12 ring texture, never from DXGI's surface.
                    let _ = dup.ReleaseFrame();
                    self.frame_held = false;

                    Ok(Some(Nv12Frame {
                        texture: slot.texture.clone(),
                        in_flight: Arc::clone(&slot.in_flight),
                    }))
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
    }

    /// Converts ANY GPU BGRA texture (e.g. from `Windows.Graphics.Capture` for Discord/Chrome/apps)
    /// directly into the 4-slot NV12 VRAM ring with aspect-preserved letterboxing — ZERO CPU copy!
    pub fn convert_gpu_bgra_to_nv12(
        &mut self,
        bgra_tex: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        preview_writer: Option<&mut PreviewShmWriter>,
    ) -> Result<Option<Nv12Frame>> {
        let slot_idx = match self.find_free_slot() {
            Some(idx) => idx,
            None => {
                self.ring_full_skips += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
                return Ok(None);
            }
        };

        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            bgra_tex.GetDesc(&mut desc);
            let tw = desc.Width.max(1);
            let th = desc.Height.max(1);
            let valid_w = src_w.clamp(1, tw);
            let valid_h = src_h.clamp(1, th);

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };

            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            self.video_device
                .CreateVideoProcessorInputView(
                    bgra_tex,
                    &self.vp_enum,
                    &in_view_desc,
                    Some(&mut in_view),
                )
                .context("WGC CreateVideoProcessorInputView failed")?;

            // Only apply aspect-preserving letterbox rects when source size differs from canvas.
            let need_rects = valid_w != self.width || valid_h != self.height;
            let src_rect = windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: valid_w as i32,
                bottom: valid_h as i32,
            };
            if need_rects {
                let scale = (self.width as f64 / valid_w as f64).min(self.height as f64 / valid_h as f64);
                let fit_w = ((valid_w as f64 * scale).round() as i32).clamp(1, self.width as i32);
                let fit_h = ((valid_h as f64 * scale).round() as i32).clamp(1, self.height as i32);
                let dx = (self.width as i32 - fit_w) / 2;
                let dy = (self.height as i32 - fit_h) / 2;
                let dst_rect = windows::Win32::Foundation::RECT {
                    left: dx,
                    top: dy,
                    right: dx + fit_w,
                    bottom: dy + fit_h,
                };
                self.video_context
                    .VideoProcessorSetStreamSourceRect(&self.video_processor, 0, true, Some(&src_rect));
                self.video_context
                    .VideoProcessorSetStreamDestRect(&self.video_processor, 0, true, Some(&dst_rect));
            }

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(in_view),
                ..Default::default()
            }];
            let slot = &self.nv12_slots[slot_idx];
            let blt_res = self
                .video_context
                .VideoProcessorBlt(&self.video_processor, &slot.output_view, 0, &streams)
                .context("WGC VideoProcessorBlt failed");
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            if need_rects {
                // Reset rects so DXGI Display Capture keeps using full canvas seamlessly
                self.video_context
                    .VideoProcessorSetStreamSourceRect(&self.video_processor, 0, false, None);
                self.video_context
                    .VideoProcessorSetStreamDestRect(&self.video_processor, 0, false, None);
            }
            blt_res?;

            if let Some(writer) = preview_writer {
                if let (
                    Some(ref p_enum),
                    Some(ref p_vp),
                    Some(ref p_tex),
                    Some(ref p_out),
                    Some(ref p_stgs),
                ) = (
                    &self.preview_vp_enum,
                    &self.preview_vp,
                    &self.preview_tex,
                    &self.preview_out_view,
                    &self.preview_staging,
                ) {
                    let mut p_in_view: Option<ID3D11VideoProcessorInputView> = None;
                    if self
                        .video_device
                        .CreateVideoProcessorInputView(
                            bgra_tex,
                            p_enum,
                            &in_view_desc,
                            Some(&mut p_in_view),
                        )
                        .is_ok()
                    {
                        if need_rects {
                            let p_scale = (self.preview_w as f64 / valid_w as f64)
                                .min(self.preview_h as f64 / valid_h as f64);
                            let pfw = ((valid_w as f64 * p_scale).round() as i32)
                                .clamp(1, self.preview_w as i32);
                            let pfh = ((valid_h as f64 * p_scale).round() as i32)
                                .clamp(1, self.preview_h as i32);
                            let pdx = (self.preview_w as i32 - pfw) / 2;
                            let pdy = (self.preview_h as i32 - pfh) / 2;
                            let pdst = windows::Win32::Foundation::RECT {
                                left: pdx,
                                top: pdy,
                                right: pdx + pfw,
                                bottom: pdy + pfh,
                            };
                            self.video_context
                                .VideoProcessorSetStreamSourceRect(p_vp, 0, true, Some(&src_rect));
                            self.video_context
                                .VideoProcessorSetStreamDestRect(p_vp, 0, true, Some(&pdst));
                        }
                        let mut p_streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                            Enable: true.into(),
                            pInputSurface: std::mem::ManuallyDrop::new(p_in_view),
                            ..Default::default()
                        }];
                        let p_res =
                            self.video_context
                                .VideoProcessorBlt(p_vp, p_out, 0, &p_streams);
                        std::mem::ManuallyDrop::drop(&mut p_streams[0].pInputSurface);
                        if need_rects {
                            self.video_context
                                .VideoProcessorSetStreamSourceRect(p_vp, 0, false, None);
                            self.video_context
                                .VideoProcessorSetStreamDestRect(p_vp, 0, false, None);
                        }
                        if p_res.is_ok() {
                            let write_idx = self.preview_stg_idx;
                            let read_idx = 1 - write_idx;
                            self._context.CopyResource(&p_stgs[write_idx], p_tex);
                            if self.preview_stg_primed {
                                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                if self
                                    ._context
                                    .Map(
                                        &p_stgs[read_idx],
                                        0,
                                        D3D11_MAP_READ,
                                        D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                                        Some(&mut mapped),
                                    )
                                    .is_ok()
                                {
                                    writer.write_bgra(
                                        mapped.pData as *const u8,
                                        mapped.RowPitch as usize,
                                        self.preview_w,
                                        self.preview_h,
                                        valid_w,
                                        valid_h,
                                    );
                                    self._context.Unmap(&p_stgs[read_idx], 0);
                                }
                            }
                            self.preview_stg_primed = true;
                            self.preview_stg_idx = read_idx;
                        }
                    }
                }
            }

            Ok(Some(Nv12Frame {
                texture: slot.texture.clone(),
                in_flight: Arc::clone(&slot.in_flight),
            }))
        }
    }

    /// Uploads a CPU-captured BGRA frame (e.g. `Window Capture` via `PrintWindow` or solid `Color Source`)
    /// into the lazy GPU upload texture, runs the exact same GPU `VideoProcessorBlt` -> NV12 VRAM ring,
    /// and optionally writes the downscaled preview surface.
    pub fn upload_bgra_to_nv12(
        &mut self,
        bgra_bytes: &[u8],
        preview_writer: Option<&mut PreviewShmWriter>,
    ) -> Result<Option<Nv12Frame>> {
        let slot_idx = match self.find_free_slot() {
            Some(idx) => idx,
            None => {
                self.ring_full_skips += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
                return Ok(None);
            }
        };

        unsafe {
            if self.bgra_upload_tex.is_none() || self.bgra_staging_tex.is_none() {
                let def_desc = D3D11_TEXTURE2D_DESC {
                    Width: self.width,
                    Height: self.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&def_desc, None, Some(&mut tex))
                    .context("bgra_upload_tex CreateTexture2D failed")?;
                self.bgra_upload_tex = tex;

                let stg_desc = D3D11_TEXTURE2D_DESC {
                    Width: self.width,
                    Height: self.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_WRITE.0 as u32,
                    MiscFlags: 0,
                };
                let mut stg: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&stg_desc, None, Some(&mut stg))
                    .context("bgra_staging_tex CreateTexture2D failed")?;
                self.bgra_staging_tex = stg;
            }
            let bgra_tex = self.bgra_upload_tex.as_ref().context("Null BGRA upload texture")?;
            let stg_tex = self.bgra_staging_tex.as_ref().context("Null BGRA staging texture")?;
            let src_pitch = (self.width as usize) * 4;
            let expected = src_pitch * (self.height as usize);
            if bgra_bytes.len() < expected {
                return Ok(None);
            }

            // Copy row-by-row into CPU-writable staging texture (zero deferred UpdateSubresource buffering!)
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self._context
                .Map(
                    stg_tex,
                    0,
                    windows::Win32::Graphics::Direct3D11::D3D11_MAP_WRITE,
                    0,
                    Some(&mut mapped),
                )
                .context("bgra_staging_tex Map failed")?;
            let dst_pitch = mapped.RowPitch as usize;
            let dst_base = mapped.pData as *mut u8;
            if dst_pitch == src_pitch {
                std::ptr::copy_nonoverlapping(bgra_bytes.as_ptr(), dst_base, expected);
            } else {
                for row in 0..self.height as usize {
                    std::ptr::copy_nonoverlapping(
                        bgra_bytes.as_ptr().add(row * src_pitch),
                        dst_base.add(row * dst_pitch),
                        src_pitch,
                    );
                }
            }
            self._context.Unmap(stg_tex, 0);
            self._context.CopyResource(bgra_tex, stg_tex);

            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };

            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            self.video_device
                .CreateVideoProcessorInputView(
                    bgra_tex,
                    &self.vp_enum,
                    &in_view_desc,
                    Some(&mut in_view),
                )
                .context("Window CreateVideoProcessorInputView failed")?;
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(in_view),
                ..Default::default()
            }];
            let slot = &self.nv12_slots[slot_idx];
            let blt_res = self
                .video_context
                .VideoProcessorBlt(&self.video_processor, &slot.output_view, 0, &streams)
                .context("Window VideoProcessorBlt failed");
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            blt_res?;

            if let Some(writer) = preview_writer {
                if let (
                    Some(ref p_enum),
                    Some(ref p_vp),
                    Some(ref p_tex),
                    Some(ref p_out),
                    Some(ref p_stgs),
                ) = (
                    &self.preview_vp_enum,
                    &self.preview_vp,
                    &self.preview_tex,
                    &self.preview_out_view,
                    &self.preview_staging,
                ) {
                    let mut p_in_view: Option<ID3D11VideoProcessorInputView> = None;
                    if self
                        .video_device
                        .CreateVideoProcessorInputView(
                            bgra_tex,
                            p_enum,
                            &in_view_desc,
                            Some(&mut p_in_view),
                        )
                        .is_ok()
                    {
                        let mut p_streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                            Enable: true.into(),
                            pInputSurface: std::mem::ManuallyDrop::new(p_in_view),
                            ..Default::default()
                        }];
                        let p_res = self.video_context.VideoProcessorBlt(
                            p_vp,
                            p_out,
                            0,
                            &p_streams,
                        );
                        std::mem::ManuallyDrop::drop(&mut p_streams[0].pInputSurface);
                        if p_res.is_ok() {
                            let write_idx = self.preview_stg_idx;
                            let read_idx = 1 - write_idx;
                            self._context.CopyResource(&p_stgs[write_idx], p_tex);
                            if self.preview_stg_primed {
                                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                if self
                                    ._context
                                    .Map(
                                        &p_stgs[read_idx],
                                        0,
                                        D3D11_MAP_READ,
                                        D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                                        Some(&mut mapped),
                                    )
                                    .is_ok()
                                {
                                    writer.write_bgra(
                                        mapped.pData as *const u8,
                                        mapped.RowPitch as usize,
                                        self.preview_w,
                                        self.preview_h,
                                        self.width,
                                        self.height,
                                    );
                                    self._context.Unmap(&p_stgs[read_idx], 0);
                                }
                            }
                            self.preview_stg_primed = true;
                            self.preview_stg_idx = read_idx;
                        }
                    }
                }
            }

            Ok(Some(Nv12Frame {
                texture: slot.texture.clone(),
                in_flight: Arc::clone(&slot.in_flight),
            }))
        }
    }

    pub fn release_frame(&mut self) {
        if self.frame_held {
            if let Some(ref dup) = self.duplication {
                unsafe {
                    let _ = dup.ReleaseFrame();
                }
            }
            self.frame_held = false;
        }
    }
}

#[allow(clippy::type_complexity)]
unsafe fn init_preview_resources(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    in_w: u32,
    in_h: u32,
    out_w: u32,
    out_h: u32,
) -> Result<(
    Option<ID3D11VideoProcessorEnumerator>,
    Option<ID3D11VideoProcessor>,
    Option<ID3D11Texture2D>,
    Option<ID3D11VideoProcessorOutputView>,
    Option<[ID3D11Texture2D; 2]>,
)> {
    let vp_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL { Numerator: 20, Denominator: 1 },
        InputWidth: in_w,
        InputHeight: in_h,
        OutputFrameRate: DXGI_RATIONAL { Numerator: 20, Denominator: 1 },
        OutputWidth: out_w,
        OutputHeight: out_h,
        Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
    };
    let vp_enum = video_device.CreateVideoProcessorEnumerator(&vp_desc)?;
    let vp = video_device.CreateVideoProcessor(&vp_enum, 0)?;

    let rt_desc = D3D11_TEXTURE2D_DESC {
        Width: out_w,
        Height: out_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut rt_tex: Option<ID3D11Texture2D> = None;
    device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))?;
    let rt_tex = rt_tex.context("Null preview RT texture")?;

    let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
    video_device.CreateVideoProcessorOutputView(&rt_tex, &vp_enum, &out_view_desc, Some(&mut out_view))?;
    let out_view = out_view.context("Null preview output view")?;

    let stg_desc = D3D11_TEXTURE2D_DESC {
        Width: out_w,
        Height: out_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut stg0: Option<ID3D11Texture2D> = None;
    device.CreateTexture2D(&stg_desc, None, Some(&mut stg0))?;
    let mut stg1: Option<ID3D11Texture2D> = None;
    device.CreateTexture2D(&stg_desc, None, Some(&mut stg1))?;
    let stgs = [
        stg0.context("Null preview staging texture 0")?,
        stg1.context("Null preview staging texture 1")?,
    ];

    Ok((Some(vp_enum), Some(vp), Some(rt_tex), Some(out_view), Some(stgs)))
}
