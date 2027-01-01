pub mod aac;

use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use flux_protocol::EncodedAudioPacket;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc, Mutex,
};
use std::time::Instant;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::audio::aac::{AacEncoder, AAC_CHANNELS, AAC_SAMPLE_RATE};

pub fn run_event_driven_loopback(
    running: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    level_bits: Arc<AtomicU32>,
    audio_tx: Sender<EncodedAudioPacket>,
    audio_asc_out: Arc<Mutex<Option<(u32, u16, Vec<u8>)>>>,
    epoch: Instant,
) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    // Initialize Windows built-in AAC-LC encoder ONCE (persists across headset/device switches)
    let mut aac_enc = match AacEncoder::new(160_000) {
        Ok(enc) => {
            if let Ok(mut g) = audio_asc_out.lock() {
                *g = Some((AAC_SAMPLE_RATE, AAC_CHANNELS, enc.audio_specific_config().to_vec()));
            }
            Some(enc)
        }
        Err(e) => {
            eprintln!("[flux-aac] AAC encoder unavailable (falling back to video-only): {e:#}");
            None
        }
    };

    // Outer reconnect loop: automatically switches to the new default output device
    // when the user plugs/unplugs headphones or changes Windows Sound Output.
    while running.load(Ordering::Relaxed) {
        if let Err(e) = run_loopback_session(
            &running,
            &muted,
            &level_bits,
            &audio_tx,
            &mut aac_enc,
            epoch,
        ) {
            eprintln!("[flux-audio] Device session ended ({e:#}); reconnecting...");
            if running.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
    Ok(())
}

fn run_loopback_session(
    running: &Arc<AtomicBool>,
    muted: &Arc<AtomicBool>,
    level_bits: &Arc<AtomicU32>,
    audio_tx: &Sender<EncodedAudioPacket>,
    aac_enc: &mut Option<AacEncoder>,
    epoch: Instant,
) -> Result<()> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let audio_client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix_format = audio_client.GetMixFormat()?;
        let channels = (*mix_format).nChannels.max(1) as usize;
        let sample_rate = (*mix_format).nSamplesPerSec.max(1);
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
        if let Err(e) = init_res {
            let _ = CloseHandle(event_handle);
            return Err(e);
        }

        if let Err(e) = audio_client.SetEventHandle(event_handle) {
            let _ = CloseHandle(event_handle);
            return Err(e.into());
        }
        let capture_client: IAudioCaptureClient = match audio_client.GetService() {
            Ok(cc) => cc,
            Err(e) => {
                let _ = CloseHandle(event_handle);
                return Err(e.into());
            }
        };
        if let Err(e) = audio_client.Start() {
            let _ = CloseHandle(event_handle);
            return Err(e.into());
        }

        let mut smoothed_peak = 0.0f32;
        let mut pcm_scratch: Vec<i16> = Vec::with_capacity(4096);
        let mut resample_acc: f64 = 0.0;
        let step_ratio = sample_rate as f64 / AAC_SAMPLE_RATE as f64;
        let mut last_packet_at = Instant::now();
        let mut device_lost = false;
        const AUDCLNT_E_DEVICE_INVALIDATED: i32 = 0x8889_0004u32 as i32;

        while running.load(Ordering::Relaxed) && !device_lost {
            let _ = WaitForSingleObject(event_handle, 50);
            let is_muted = muted.load(Ordering::Relaxed);
            let mut packet_peak = 0.0f32;
            let mut saw_packet = false;
            pcm_scratch.clear();

            loop {
                let packet_len = match capture_client.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) => {
                        if e.code().0 == AUDCLNT_E_DEVICE_INVALIDATED {
                            device_lost = true;
                        }
                        break;
                    }
                };
                if packet_len == 0 {
                    break;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                match capture_client.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None) {
                    Ok(()) => {
                        saw_packet = true;
                        let silent = is_muted || (flags & 0x2) != 0 || data_ptr.is_null();
                        let frames = num_frames as usize;

                        if silent {
                            let out_frames = ((frames as f64) / step_ratio).round() as usize;
                            pcm_scratch.resize(pcm_scratch.len() + out_frames * 2, 0);
                        } else if bits_per_sample == 32 && frames > 0 {
                            let samples =
                                std::slice::from_raw_parts(data_ptr as *const f32, frames * channels);
                            while resample_acc < frames as f64 {
                                let i0 = resample_acc as usize;
                                let i1 = (i0 + 1).min(frames - 1);
                                let frac = (resample_acc - i0 as f64) as f32;
                                let b0 = i0 * channels;
                                let b1 = i1 * channels;
                                let l0 = samples[b0];
                                let r0 = if channels >= 2 { samples[b0 + 1] } else { l0 };
                                let l1 = samples[b1];
                                let r1 = if channels >= 2 { samples[b1 + 1] } else { l1 };
                                let l = l0 + (l1 - l0) * frac;
                                let r = r0 + (r1 - r0) * frac;
                                let lf = if l.is_finite() { l.clamp(-1.0, 1.0) } else { 0.0 };
                                let rf = if r.is_finite() { r.clamp(-1.0, 1.0) } else { 0.0 };
                                packet_peak = packet_peak.max(lf.abs().max(rf.abs()));
                                pcm_scratch.push((lf * 32767.0) as i16);
                                pcm_scratch.push((rf * 32767.0) as i16);
                                resample_acc += step_ratio;
                            }
                            resample_acc -= frames as f64;
                        } else if bits_per_sample == 16 && frames > 0 {
                            let samples =
                                std::slice::from_raw_parts(data_ptr as *const i16, frames * channels);
                            while resample_acc < frames as f64 {
                                let i0 = resample_acc as usize;
                                let i1 = (i0 + 1).min(frames - 1);
                                let frac = (resample_acc - i0 as f64) as f32;
                                let b0 = i0 * channels;
                                let b1 = i1 * channels;
                                let l0 = samples[b0] as f32;
                                let r0 = if channels >= 2 { samples[b0 + 1] as f32 } else { l0 };
                                let l1 = samples[b1] as f32;
                                let r1 = if channels >= 2 { samples[b1 + 1] as f32 } else { l1 };
                                let l = l0 + (l1 - l0) * frac;
                                let r = r0 + (r1 - r0) * frac;
                                packet_peak = packet_peak.max((l / 32768.0).abs().max((r / 32768.0).abs()));
                                pcm_scratch.push(l.clamp(-32768.0, 32767.0) as i16);
                                pcm_scratch.push(r.clamp(-32768.0, 32767.0) as i16);
                                resample_acc += step_ratio;
                            }
                            resample_acc -= frames as f64;
                        }
                        let _ = capture_client.ReleaseBuffer(num_frames);
                    }
                    Err(e) => {
                        if e.code().0 == AUDCLNT_E_DEVICE_INVALIDATED {
                            device_lost = true;
                        }
                        break;
                    }
                }
            }

            if saw_packet {
                last_packet_at = Instant::now();
            } else if last_packet_at.elapsed() >= std::time::Duration::from_millis(80) {
                // Inject bounded silence when Windows loopback pauses during quiet scenes
                // so audio track stays aligned with video timestamps.
                let gap_ms = last_packet_at.elapsed().as_millis().min(200) as usize;
                let silence_frames = (AAC_SAMPLE_RATE as usize * gap_ms) / 1000;
                pcm_scratch.resize(pcm_scratch.len() + silence_frames * 2, 0);
                last_packet_at = Instant::now();
            }

            if !pcm_scratch.is_empty() {
                if let Some(ref mut enc) = aac_enc {
                    let now_ms = epoch.elapsed().as_millis() as u64;
                    for pkt in enc.push_stereo_i16(&pcm_scratch, now_ms) {
                        let _ = audio_tx.try_send(pkt);
                    }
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
        if device_lost {
            anyhow::bail!("default audio output device changed or disconnected");
        }
    }
    Ok(())
}
