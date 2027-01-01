use anyhow::{bail, Context, Result};
use flux_protocol::h264::{contains_idr, extract_sps_pps};
use flux_protocol::{EncodedPacket, VideoCodec};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use windows::core::{implement, Interface, GUID, VARIANT};
use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMFActivate, IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFSample, IMFTrackedSample, IMFTransform,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateTrackedSample, MFTEnumEx, MFMediaType_Video,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NONE, MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;

use crate::capture::dxgi::Nv12Frame;

/// Invoked by Media Foundation (`IMFTrackedSample::SetAllocator`) at the exact moment
/// all references to an input sample (including NVENC's async reference) have been released.
#[implement(IMFAsyncCallback)]
struct SlotReleaseCallback {
    in_flight: Arc<AtomicBool>,
    released_count: Arc<AtomicU64>,
}

impl IMFAsyncCallback_Impl for SlotReleaseCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, _pasyncresult: Option<&IMFAsyncResult>) -> windows::core::Result<()> {
        self.in_flight.store(false, Ordering::Release);
        self.released_count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

// Standard Media Foundation ICodecAPI GUIDs (zero-latency NVENC ASIC tuning)
const CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE: GUID =
    GUID::from_u128(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const CODECAPI_AVENC_COMMON_MEAN_BITRATE: GUID =
    GUID::from_u128(0xf7222374_2144_4815_b550_a37f8e12ee52);
const CODECAPI_AVENC_MPV_GOP_SIZE: GUID =
    GUID::from_u128(0x95f31b26_95a4_41aa_9303_246a7fc6eef1);
const CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT: GUID =
    GUID::from_u128(0x8d390aac_dc5c_4200_b57f_814d04babab2);
const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9c27891a_ed7a_40e1_88e8_b22727a024ee);

/// Single persistent Hardware NVENC MFT (initialized ONCE — zero 2-second teardown spikes).
/// Feeds GPU-resident NV12 textures directly into NVENC ASIC silicon with Lookahead=OFF and B-frames=0.
pub struct PersistentHardwareEncoder {
    mft: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    pending_need_input: u32,
    pending_have_output: u32,
    slots_submitted: u64,
    slots_released: Arc<AtomicU64>,
    _dxgi_manager: IMFDXGIDeviceManager,
    provides_samples: bool,
    output_buf_size: u32,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    fps: u32,
}

impl PersistentHardwareEncoder {
    pub fn new(
        d3d_device: &ID3D11Device,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        gop_secs: u32,
    ) -> Result<Self> {
        unsafe {
            let mut reset_token = 0u32;
            let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)?;
            let dxgi_manager = dxgi_manager.context("Null IMFDXGIDeviceManager")?;
            dxgi_manager.ResetDevice(d3d_device, reset_token)?;

            let input_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_NV12,
            };
            let output_info = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Video,
                guidSubtype: MFVideoFormat_H264,
            };

            let mut activate_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input_info),
                Some(&output_info),
                &mut activate_ptr,
                &mut count,
            )?;

            if count == 0 || activate_ptr.is_null() {
                bail!("No hardware H.264 encoder MFT found (check GPU driver).");
            }

            let activates = std::slice::from_raw_parts_mut(activate_ptr, count as usize);
            let mut chosen_name = String::from("<unknown>");
            if let Some(a) = activates[0].as_ref() {
                let mut name_buf = [0u16; 256];
                let mut written = 0u32;
                if a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut name_buf, Some(&mut written))
                    .is_ok()
                {
                    let len = (written as usize).min(name_buf.len());
                    chosen_name = String::from_utf16_lossy(&name_buf[..len]);
                }
            }
            let activate_res: Result<IMFTransform> = activates[0]
                .as_ref()
                .context("First hardware MFT activate was null")
                .and_then(|a| Ok(a.ActivateObject()?));

            // Release every IMFActivate COM pointer and free the CoTaskMemAlloc array
            for slot in activates.iter_mut() {
                drop(slot.take());
            }
            CoTaskMemFree(Some(activate_ptr as *const _));

            let mft: IMFTransform = activate_res?;

            // Detect and unlock Asynchronous Hardware MFTs (required by NVENC H.264 MFT)
            let mut event_gen: Option<IMFMediaEventGenerator> = None;
            if let Ok(attrs) = mft.GetAttributes() {
                let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
                println!(
                    "[flux-enc] Activated MFT #{count} '{chosen_name}' (async={is_async})"
                );
                if is_async {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .context("Failed to set MF_TRANSFORM_ASYNC_UNLOCK=1")?;
                    let eg: IMFMediaEventGenerator = mft
                        .cast()
                        .context("Async MFT did not expose IMFMediaEventGenerator")?;
                    event_gen = Some(eg);
                }
            } else {
                println!("[flux-enc] Activated MFT #{count} '{chosen_name}' (no attributes)");
            }

            // Bind our D3D11 device so NVENC reads VRAM NV12 surfaces with zero CPU copy
            let d3d_res = mft.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                dxgi_manager.as_raw() as usize,
            );
            if let Err(ref e) = d3d_res {
                eprintln!("[flux-enc] Warning: MFT_MESSAGE_SET_D3D_MANAGER returned {e}");
            }

            // Configure low-latency, zero-B-frame, 2-second GOP via ICodecAPI (100% ASIC, 0% CUDA)
            if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
                let _ = codec_api.SetValue(&CODECAPI_AV_LOW_LATENCY_MODE, &VARIANT::from(true));
                let _ = codec_api.SetValue(
                    &CODECAPI_AVENC_COMMON_RATE_CONTROL_MODE,
                    &VARIANT::from(0u32), // CBR
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVENC_COMMON_MEAN_BITRATE,
                    &VARIANT::from(bitrate_kbps * 1000),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVENC_MPV_GOP_SIZE,
                    &VARIANT::from(fps.max(1) * gop_secs.max(1)),
                );
                let _ = codec_api.SetValue(
                    &CODECAPI_AVENC_MPV_DEFAULT_B_PICTURE_COUNT,
                    &VARIANT::from(0u32),
                );
            }

            // Set output type FIRST (required by MF H.264 hardware encoders)
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_kbps * 1000)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            mft.SetOutputType(0, &out_type, 0)
                .context("SetOutputType (H264) failed")?;

            // Set input type (VRAM NV12)
            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, 2)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
            mft.SetInputType(0, &in_type, 0)
                .context("SetInputType (NV12) failed")?;

            let stream_info = mft
                .GetOutputStreamInfo(0)
                .context("GetOutputStreamInfo(0) failed")?;
            let provides_samples =
                (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
            let output_buf_size = stream_info.cbSize.max(512 * 1024);
            println!(
                "[flux-enc] Configured {width}x{height}@{fps} {bitrate_kbps}kbps (provides_samples={provides_samples}, cbSize={output_buf_size})"
            );

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .context("NOTIFY_BEGIN_STREAMING failed")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .context("NOTIFY_START_OF_STREAM failed")?;

            Ok(Self {
                mft,
                event_gen,
                pending_need_input: 0,
                pending_have_output: 0,
                slots_submitted: 0,
                slots_released: Arc::new(AtomicU64::new(0)),
                _dxgi_manager: dxgi_manager,
                provides_samples,
                output_buf_size,
                sps: None,
                pps: None,
                fps: fps.max(1),
            })
        }
    }

    pub fn sps_pps(&self) -> Option<(&[u8], &[u8])> {
        match (&self.sps, &self.pps) {
            (Some(s), Some(p)) => Some((s.as_slice(), p.as_slice())),
            _ => None,
        }
    }

    pub fn ring_sync_stats(&self) -> (u64, u64) {
        (
            self.slots_submitted,
            self.slots_released.load(Ordering::Relaxed),
        )
    }

    /// Creates a tracked input sample whose `SlotReleaseCallback` clears `frame.in_flight`
    /// only after Media Foundation / NVENC releases every reference to the sample.
    unsafe fn build_tracked_sample(
        &self,
        frame: &Nv12Frame,
        pts_ms: u64,
        dur_ms: u32,
    ) -> Result<IMFSample> {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &frame.texture, 0, false)?;
        let tracked: IMFTrackedSample = MFCreateTrackedSample()?;
        let sample: IMFSample = tracked.cast()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime((pts_ms * 10_000) as i64)?;
        sample.SetSampleDuration((dur_ms as u64 * 10_000) as i64)?;

        frame.in_flight.store(true, Ordering::Release);
        let cb: IMFAsyncCallback = SlotReleaseCallback {
            in_flight: Arc::clone(&frame.in_flight),
            released_count: Arc::clone(&self.slots_released),
        }
        .into();
        if let Err(e) = tracked.SetAllocator(&cb, None) {
            frame.in_flight.store(false, Ordering::Release);
            return Err(e).context("IMFTrackedSample::SetAllocator failed");
        }
        Ok(sample)
    }

    /// Drains any queued async MFT outputs without submitting a new input frame.
    /// Prevents stalling when all NV12 ring slots are in flight or DXGI skips static frames.
    pub fn drain_pending_outputs(&mut self, pts_ms: u64) -> Result<Vec<EncodedPacket>> {
        if self.event_gen.is_none() {
            return Ok(Vec::new());
        }
        let mut packets = Vec::with_capacity(2);
        let dur_ms = (1000 / self.fps).max(1);
        self.poll_async_events(false, pts_ms, dur_ms, &mut packets)?;
        Ok(packets)
    }

    /// Submits one VRAM NV12 frame from the ring buffer and drains any ready Annex-B packets.
    /// Supports both Async MFTs (via `IMFMediaEventGenerator`) and Sync MFTs.
    pub fn encode_nv12_frame(
        &mut self,
        frame: &Nv12Frame,
        pts_ms: u64,
    ) -> Result<Vec<EncodedPacket>> {
        let mut packets = Vec::with_capacity(2);
        let dur_ms = (1000 / self.fps).max(1);

        if self.event_gen.is_some() {
            // 1. Drain any immediately queued events (non-blocking)
            self.poll_async_events(false, pts_ms, dur_ms, &mut packets)?;

            // 2. Block for METransformNeedInput while servicing any METransformHaveOutput
            while self.pending_need_input == 0 {
                self.poll_async_events(true, pts_ms, dur_ms, &mut packets)?;
            }

            // 3. Submit tracked input sample paired 1:1 with a METransformNeedInput event
            unsafe {
                let sample = self.build_tracked_sample(frame, pts_ms, dur_ms)?;
                self.pending_need_input -= 1;
                self.slots_submitted += 1;
                self.mft
                    .ProcessInput(0, &sample, 0)
                    .context("Async MFT ProcessInput failed")?;
            }

            // 4. Drain any outputs that became ready immediately after ProcessInput
            self.poll_async_events(false, pts_ms, dur_ms, &mut packets)?;
            return Ok(packets);
        }

        // Synchronous MFT fallback
        unsafe {
            let sample = self.build_tracked_sample(frame, pts_ms, dur_ms)?;
            self.slots_submitted += 1;
            self.mft.ProcessInput(0, &sample, 0)?;

            loop {
                match self.process_one_output(pts_ms, dur_ms, &mut packets) {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(e) => {
                        eprintln!("[flux-enc] Sync ProcessOutput error: {e:#}");
                        break;
                    }
                }
            }
        }
        Ok(packets)
    }

    fn poll_async_events(
        &mut self,
        wait_for_one: bool,
        fallback_pts_ms: u64,
        fallback_dur_ms: u32,
        packets: &mut Vec<EncodedPacket>,
    ) -> Result<()> {
        let eg = match self.event_gen.clone() {
            Some(eg) => eg,
            None => return Ok(()),
        };

        let mut waited = false;
        loop {
            let flag = if wait_for_one && !waited {
                MF_EVENT_FLAG_NONE
            } else {
                MF_EVENT_FLAG_NO_WAIT
            };
            let ev = match unsafe { eg.GetEvent(flag) } {
                Ok(ev) => ev,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => return Err(e).context("IMFMediaEventGenerator::GetEvent failed"),
            };
            waited = true;

            let ev_type = MF_EVENT_TYPE(unsafe { ev.GetType()? } as i32);
            if ev_type == METransformNeedInput {
                self.pending_need_input += 1;
            } else if ev_type == METransformHaveOutput {
                self.pending_have_output += 1;
                let _ = self.process_one_output(fallback_pts_ms, fallback_dur_ms, packets)?;
                self.pending_have_output = self.pending_have_output.saturating_sub(1);
            } else if ev_type == METransformDrainComplete {
                // Drain finished
            }

            if wait_for_one && self.pending_need_input > 0 {
                // Keep draining non-blocking ready events if available, otherwise return
                if self.pending_have_output == 0 {
                    // One quick non-blocking pass will exit via MF_E_NO_EVENTS_AVAILABLE
                    continue;
                }
            }
        }
        Ok(())
    }

    /// Calls `ProcessOutput` once and pushes the packet if produced.
    /// Returns `Ok(true)` if a sample was read, `Ok(false)` if `MF_E_TRANSFORM_NEED_MORE_INPUT`.
    fn process_one_output(
        &mut self,
        fallback_pts_ms: u64,
        fallback_dur_ms: u32,
        packets: &mut Vec<EncodedPacket>,
    ) -> Result<bool> {
        unsafe {
            let mut out_sample = None;
            if !self.provides_samples {
                let s = MFCreateSample()?;
                let mem = MFCreateMemoryBuffer(self.output_buf_size)?;
                s.AddBuffer(&mem)?;
                out_sample = Some(s);
            }

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(out_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let proc_res = self.mft.ProcessOutput(0, &mut out_buf, &mut status);
            // Always reclaim COM pointers from ManuallyDrop regardless of Ok/Err
            let returned_sample = std::mem::ManuallyDrop::into_inner(std::mem::replace(
                &mut out_buf[0].pSample,
                std::mem::ManuallyDrop::new(None),
            ));
            let _returned_events = std::mem::ManuallyDrop::into_inner(std::mem::replace(
                &mut out_buf[0].pEvents,
                std::mem::ManuallyDrop::new(None),
            ));

            match proc_res {
                Ok(()) => {
                    if let Some(s) = returned_sample {
                        let out_pts_ms = s
                            .GetSampleTime()
                            .map(|t| (t.max(0) as u64) / 10_000)
                            .unwrap_or(fallback_pts_ms);
                        let out_dur_ms = s
                            .GetSampleDuration()
                            .map(|d| ((d.max(0) as u64) / 10_000) as u32)
                            .unwrap_or(fallback_dur_ms)
                            .max(1);

                        let buf = s.ConvertToContiguousBuffer()?;
                        let mut ptr = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        buf.Lock(&mut ptr, None, Some(&mut cur_len))?;
                        let slice = std::slice::from_raw_parts(ptr, cur_len as usize);

                        if self.sps.is_none() || self.pps.is_none() {
                            let (sps, pps) = extract_sps_pps(slice);
                            if sps.is_some() {
                                self.sps = sps;
                            }
                            if pps.is_some() {
                                self.pps = pps;
                            }
                        }

                        let is_key = contains_idr(slice);
                        let shared_bytes: Arc<[u8]> = Arc::from(slice);
                        buf.Unlock()?;

                        packets.push(EncodedPacket {
                            pts_ms: out_pts_ms,
                            dts_ms: out_pts_ms,
                            duration_ms: out_dur_ms,
                            is_keyframe: is_key,
                            codec: VideoCodec::H264,
                            data: shared_bytes,
                        });
                    }
                    Ok(true)
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(false),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    if let Ok(new_type) = self.mft.GetOutputAvailableType(0, 0) {
                        let _ = self.mft.SetOutputType(0, &new_type, 0);
                        if let Ok(info) = self.mft.GetOutputStreamInfo(0) {
                            self.provides_samples =
                                (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
                            self.output_buf_size = info.cbSize.max(512 * 1024);
                        }
                        println!("[flux-enc] Handled MF_E_TRANSFORM_STREAM_CHANGE");
                    }
                    Ok(false)
                }
                Err(e) => Err(e).context("ProcessOutput failed"),
            }
        }
    }

    pub fn flush(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
        self.pending_need_input = 0;
        self.pending_have_output = 0;
    }
}

#[inline]
fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}
