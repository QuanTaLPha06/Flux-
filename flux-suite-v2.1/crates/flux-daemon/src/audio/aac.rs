//! Built-in Windows Media Foundation AAC-LC Encoder (`CLSID_AACMFTEncoder`).
//! Encodes 48 kHz 16-bit stereo PCM into raw AAC-LC access units (`MF_MT_AAC_PAYLOAD_TYPE = 0`,
//! no ADTS header) ready for both fMP4 (`mp4a`/`esds`) and RTMP FLV (`0xAF 0x01`).
//! Zero external DLLs or crates.

use anyhow::{Context, Result};
use flux_protocol::{build_aac_audio_specific_config, EncodedAudioPacket};
use std::sync::Arc;
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Audio, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_USER_DATA,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

const CLSID_AAC_MFT_ENCODER: GUID = GUID::from_u128(0x93AF0C51_2275_45d2_A35B_F2BA21CAED00);
pub const AAC_SAMPLE_RATE: u32 = 48_000;
pub const AAC_CHANNELS: u16 = 2;
pub const AAC_FRAME_SAMPLES: usize = 1024; // 21.33 ms @ 48 kHz

pub struct AacEncoder {
    mft: IMFTransform,
    asc: Vec<u8>,
    pcm_fifo: Vec<i16>,
    out_buf_size: usize,
    total_frames_encoded: u64,
}

impl AacEncoder {
    pub fn new(bitrate_bps: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_AAC_MFT_ENCODER, None, CLSCTX_INPROC_SERVER)
                    .context("Failed to create Windows AAC Encoder MFT")?;

            // Input type: 48 kHz, 16-bit signed PCM, stereo
            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            in_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AAC_SAMPLE_RATE)?;
            in_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AAC_CHANNELS as u32)?;
            in_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            mft.SetInputType(0, &in_type, 0)
                .context("AAC MFT SetInputType failed")?;

            // Output type: AAC-LC raw access units (no ADTS header)
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AAC_SAMPLE_RATE)?;
            out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, AAC_CHANNELS as u32)?;
            out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, (bitrate_bps / 8).max(12_000))?;
            out_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw_data_block (no ADTS)
            out_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?; // AAC-LC L2
            mft.SetOutputType(0, &out_type, 0)
                .context("AAC MFT SetOutputType failed")?;

            // Read actual AudioSpecificConfig from MF_MT_USER_DATA (follows 12-byte HEAACWAVEINFO)
            let negotiated = mft.GetOutputCurrentType(0)?;
            let mut asc = build_aac_audio_specific_config(AAC_SAMPLE_RATE, AAC_CHANNELS).to_vec();
            if let Ok(blob_len) = negotiated.GetBlobSize(&MF_MT_USER_DATA) {
                let mut blob = vec![0u8; blob_len as usize];
                if negotiated.GetBlob(&MF_MT_USER_DATA, &mut blob, None).is_ok() && blob.len() >= 14 {
                    asc = blob[12..14].to_vec();
                }
            }

            let info = mft.GetOutputStreamInfo(0)?;
            let out_buf_size = (info.cbSize as usize).max(4096);

            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);

            println!(
                "[flux-aac] Initialized Windows AAC-LC MFT ({AAC_SAMPLE_RATE}Hz {AAC_CHANNELS}ch {}kbps, asc={asc:02X?})",
                bitrate_bps / 1000
            );

            Ok(Self {
                mft,
                asc,
                pcm_fifo: Vec::with_capacity(AAC_FRAME_SAMPLES * AAC_CHANNELS as usize * 4),
                out_buf_size,
                total_frames_encoded: 0,
            })
        }
    }

    pub fn audio_specific_config(&self) -> &[u8] {
        &self.asc
    }

    /// Feeds interleaved stereo `i16` PCM samples at 48 kHz and returns any produced AAC-LC frames.
    pub fn push_stereo_i16(&mut self, samples: &[i16], base_pts_ms: u64) -> Vec<EncodedAudioPacket> {
        self.pcm_fifo.extend_from_slice(samples);
        let chunk_len = AAC_FRAME_SAMPLES * AAC_CHANNELS as usize;
        let mut out_packets = Vec::new();

        while self.pcm_fifo.len() >= chunk_len {
            let chunk: Vec<i16> = self.pcm_fifo.drain(..chunk_len).collect();
            let pts_100ns = ((self.total_frames_encoded * AAC_FRAME_SAMPLES as u64) * 10_000_000)
                / AAC_SAMPLE_RATE as u64;
            let frame_pts_ms = base_pts_ms.max(pts_100ns / 10_000);
            self.total_frames_encoded += 1;

            if let Ok(pkts) = self.encode_chunk(&chunk, pts_100ns as i64, frame_pts_ms) {
                out_packets.extend(pkts);
            }
        }
        out_packets
    }

    fn encode_chunk(&self, pcm: &[i16], pts_100ns: i64, pts_ms: u64) -> Result<Vec<EncodedAudioPacket>> {
        unsafe {
            let byte_len = (pcm.len() * 2) as u32;
            let buf = MFCreateMemoryBuffer(byte_len)?;
            let mut dst_ptr = std::ptr::null_mut();
            buf.Lock(&mut dst_ptr, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, dst_ptr, byte_len as usize);
            buf.Unlock()?;
            buf.SetCurrentLength(byte_len)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(pts_100ns)?;
            let dur_100ns = ((AAC_FRAME_SAMPLES as i64) * 10_000_000) / AAC_SAMPLE_RATE as i64;
            sample.SetSampleDuration(dur_100ns)?;

            self.mft.ProcessInput(0, &sample, 0)?;

            let mut out_pkts = Vec::new();
            loop {
                let out_mem = MFCreateMemoryBuffer(self.out_buf_size as u32)?;
                let out_sample = MFCreateSample()?;
                out_sample.AddBuffer(&out_mem)?;

                let mut odb = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.mft.ProcessOutput(0, &mut odb, &mut status);
                let reclaimed_sample = std::mem::ManuallyDrop::take(&mut odb[0].pSample);
                let _reclaimed_events = std::mem::ManuallyDrop::take(&mut odb[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(os) = reclaimed_sample {
                            if let Ok(contiguous) = os.ConvertToContiguousBuffer() {
                                let mut ptr = std::ptr::null_mut();
                                let mut cur_len = 0u32;
                                if contiguous.Lock(&mut ptr, None, Some(&mut cur_len)).is_ok() {
                                    if cur_len > 0 && !ptr.is_null() {
                                        let data = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
                                        out_pkts.push(EncodedAudioPacket {
                                            pts_ms,
                                            duration_samples: AAC_FRAME_SAMPLES as u32,
                                            sample_rate: AAC_SAMPLE_RATE,
                                            channels: AAC_CHANNELS,
                                            data: Arc::from(data),
                                        });
                                    }
                                    let _ = contiguous.Unlock();
                                }
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(_) => break,
                }
            }
            Ok(out_pkts)
        }
    }
}
