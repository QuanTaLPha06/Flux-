use anyhow::{Context, Result};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

pub fn run_event_driven_loopback(
    running: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix_format = audio_client.GetMixFormat()?;
        let channels = (*mix_format).nChannels.max(1) as usize;
        let bits_per_sample = (*mix_format).wBitsPerSample;
        let event_handle = CreateEventW(None, false, false, None)?;

        let init_res = audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                200_000,
                0,
                mix_format,
                None,
            )
            .context("WASAPI loopback init failed");
        CoTaskMemFree(Some(mix_format as *const _));
        init_res?;

        audio_client.SetEventHandle(event_handle)?;
        let capture_client: IAudioCaptureClient = audio_client.GetService()?;
        audio_client.Start()?;

        let mut smoothed_peak = 0.0f32;
        while running.load(Ordering::Relaxed) {
            let _ = WaitForSingleObject(event_handle, 100);
            let is_muted = muted.load(Ordering::Relaxed);
            let mut packet_peak = 0.0f32;
            let mut saw_packet = false;

            while let Ok(packet_len) = capture_client.GetNextPacketSize() {
                if packet_len == 0 {
                    break;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                if capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                    .is_ok()
                {
                    saw_packet = true;
                    // AUDCLNT_BUFFERFLAGS_SILENT == 0x2
                    if !is_muted && (flags & 0x2) == 0 && !data_ptr.is_null() && num_frames > 0 {
                        let sample_count = (num_frames as usize) * channels;
                        if bits_per_sample == 32 {
                            let samples =
                                std::slice::from_raw_parts(data_ptr as *const f32, sample_count);
                            for &s in samples.iter().step_by(2.min(channels).max(1)) {
                                let a = s.abs();
                                if a.is_finite() && a > packet_peak {
                                    packet_peak = a;
                                }
                            }
                        } else if bits_per_sample == 16 {
                            let samples =
                                std::slice::from_raw_parts(data_ptr as *const i16, sample_count);
                            for &s in samples.iter().step_by(2.min(channels).max(1)) {
                                let a = (s as f32 / 32768.0).abs();
                                if a > packet_peak {
                                    packet_peak = a;
                                }
                            }
                        }
                    }
                    let _ = capture_client.ReleaseBuffer(num_frames);
                } else {
                    break;
                }
            }

            if is_muted {
                smoothed_peak = 0.0;
            } else if saw_packet {
                let p = packet_peak.clamp(0.0, 1.0);
                smoothed_peak = if p > smoothed_peak {
                    p
                } else {
                    (smoothed_peak * 0.78).max(0.0)
                };
            } else {
                smoothed_peak = (smoothed_peak * 0.80).max(0.0);
            }
            level_bits.store(smoothed_peak.to_bits(), Ordering::Relaxed);
        }
        let _ = audio_client.Stop();
        let _ = CloseHandle(event_handle);
    }
    Ok(())
}
