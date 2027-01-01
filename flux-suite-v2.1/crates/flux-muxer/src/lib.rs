pub mod boxes;

use anyhow::{bail, Context, Result};
use chrono::Local;
use flux_protocol::h264::annex_b_to_avcc;
use flux_protocol::EncodedPacket;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::boxes::{
    build_init_segment, build_media_fragment, build_mfra_box, patch_init_segment_durations,
    read_fragment_decode_time, read_fragment_video_decode_time, rebase_fragment_decode_time,
    AudioTrackConfig, FragmentIndexEntry, FragmentSample,
};
use flux_protocol::EncodedAudioPacket;

/// Metadata returned with each flushed `moof+mdat` fragment so recorders can build
/// an exact ISO-BMFF `mfra` random-access seek table and duration headers.
pub struct FlushedFragment {
    pub bytes: Vec<u8>,
    pub video_start_ms: u64,
    pub video_duration_ms: u64,
    pub audio_duration_samples: u64,
}

/// Crash-safe continuous fMP4 writer that stays valid mid-recording and writes
/// full duration metadata (`mvhd`/`tkhd`/`mdhd`/`mehd`) + `mfra`/`tfra` random-access
/// seek index when finalized so Windows Media Player / Movies & TV / VLC / Chrome
/// seek instantaneously (±10s / ±30s / scrubber).
pub struct ContinuousRecorder {
    path: PathBuf,
    writer: BufWriter<File>,
    init_segment: Vec<u8>,
    bytes_written: u64,
    video_duration_ms: u64,
    audio_duration_samples: u64,
    base_video_dt: Option<u64>,
    base_audio_dt: Option<u64>,
    entries: Vec<FragmentIndexEntry>,
    finalized: bool,
}

impl ContinuousRecorder {
    pub fn write_fragment(&mut self, frag: &FlushedFragment) -> Result<()> {
        let moof_offset = self.bytes_written;
        let v_base = *self.base_video_dt.get_or_insert_with(|| {
            read_fragment_video_decode_time(&frag.bytes).unwrap_or(frag.video_start_ms)
        });
        let a_base = *self.base_audio_dt.get_or_insert_with(|| {
            read_fragment_decode_time(&frag.bytes, 2).unwrap_or(0)
        });
        if v_base > 0 || a_base > 0 {
            let mut rebased = frag.bytes.clone();
            rebase_fragment_decode_time(&mut rebased, 1, v_base);
            rebase_fragment_decode_time(&mut rebased, 2, a_base);
            self.writer.write_all(&rebased)?;
            self.bytes_written += rebased.len() as u64;
        } else {
            self.writer.write_all(&frag.bytes)?;
            self.bytes_written += frag.bytes.len() as u64;
        }
        self.writer.flush()?;
        self.video_duration_ms += frag.video_duration_ms;
        self.audio_duration_samples += frag.audio_duration_samples;
        self.entries.push(FragmentIndexEntry {
            time: frag.video_start_ms.saturating_sub(v_base),
            moof_offset,
        });
        Ok(())
    }

    pub fn finalize(mut self) -> Result<()> {
        if self.finalized {
            return Ok(());
        }
        self.finalized = true;
        // Append mfra/tfra random-access seek index at end of file (zero media rewrite)
        if !self.entries.is_empty() {
            let mfra = build_mfra_box(1, &self.entries);
            self.writer.write_all(&mfra)?;
        }
        self.writer.flush()?;
        drop(self.writer);

        // Patch fixed-size mvhd/tkhd/mdhd/mehd duration fields in-place at offset 0
        if self.video_duration_ms > 0 && !self.init_segment.is_empty() {
            patch_init_segment_durations(
                &mut self.init_segment,
                self.video_duration_ms,
                self.audio_duration_samples,
            );
            let mut rw = OpenOptions::new().read(true).write(true).open(&self.path)?;
            rw.seek(SeekFrom::Start(0))?;
            rw.write_all(&self.init_segment)?;
            rw.flush()?;
        }
        Ok(())
    }
}

/// Snapshot passed to a background thread so `save_replay_clip` disk I/O never stalls capture.
pub struct ReplaySnapshot {
    pub init_segment: Vec<u8>,
    pub fragment_paths: Vec<PathBuf>,
    pub output_path: PathBuf,
    pinned: Arc<Mutex<HashMap<PathBuf, usize>>>,
}

impl ReplaySnapshot {
    /// Stitches `[ftyp + moov]` + all pinned `moof+mdat` fragments into a playable MP4
    /// with patched duration headers and an appended `mfra`/`tfra` random-access seek index.
    /// Releases fragment pins automatically when done (even on error).
    pub fn write_clip(mut self) -> Result<PathBuf> {
        let mut out = BufWriter::with_capacity(512 * 1024, File::create(&self.output_path)?);
        let init_len = self.init_segment.len() as u64;
        out.write_all(&self.init_segment)?;

        let mut offset = init_len;
        let mut entries = Vec::with_capacity(self.fragment_paths.len());
        let mut total_v_dur = 0u64;
        let mut total_a_dur = 0u64;
        let mut base_v_dt: Option<u64> = None;
        let mut base_a_dt: Option<u64> = None;
        let mut frag_buf = Vec::with_capacity(512 * 1024);

        for frag_path in &self.fragment_paths {
            if let Ok(mut f) = File::open(frag_path) {
                frag_buf.clear();
                if f.read_to_end(&mut frag_buf).is_ok() && !frag_buf.is_empty() {
                    let raw_dt = read_fragment_video_decode_time(&frag_buf).unwrap_or(total_v_dur);
                    let vb = *base_v_dt.get_or_insert(raw_dt);
                    let ab = *base_a_dt.get_or_insert_with(|| {
                        read_fragment_decode_time(&frag_buf, 2).unwrap_or(0)
                    });
                    if vb > 0 || ab > 0 {
                        rebase_fragment_decode_time(&mut frag_buf, 1, vb);
                        rebase_fragment_decode_time(&mut frag_buf, 2, ab);
                    }
                    let (vd, ad) = sum_fragment_durations(&frag_buf);
                    entries.push(FragmentIndexEntry {
                        time: raw_dt.saturating_sub(vb),
                        moof_offset: offset,
                    });
                    out.write_all(&frag_buf)?;
                    offset += frag_buf.len() as u64;
                    total_v_dur += vd;
                    total_a_dur += ad;
                }
            }
        }

        if !entries.is_empty() {
            let mfra = build_mfra_box(1, &entries);
            out.write_all(&mfra)?;
        }
        out.flush()?;
        drop(out);

        if total_v_dur > 0 && !self.init_segment.is_empty() {
            patch_init_segment_durations(&mut self.init_segment, total_v_dur, total_a_dur);
            if let Ok(mut rw) = OpenOptions::new().read(true).write(true).open(&self.output_path) {
                let _ = rw.seek(SeekFrom::Start(0));
                let _ = rw.write_all(&self.init_segment);
                let _ = rw.flush();
            }
        }
        Ok(self.output_path.clone())
    }
}

impl Drop for ReplaySnapshot {
    fn drop(&mut self) {
        if let Ok(mut map) = self.pinned.lock() {
            for p in &self.fragment_paths {
                if let Some(cnt) = map.get_mut(p) {
                    *cnt = cnt.saturating_sub(1);
                    if *cnt == 0 {
                        map.remove(p);
                    }
                }
            }
        }
    }
}

/// Native Rust crash-safe Fragmented MP4 (fMP4) disk ring & clip stitcher.
/// Zero ffmpeg subprocesses, zero re-encoding, and flat RAM regardless of replay duration.
pub struct NativeFmp4Ring {
    ring_dir: PathBuf,
    output_dir: PathBuf,
    width: u32,
    height: u32,
    timescale: u32,
    max_fragments: usize,
    seq_number: u32,
    init_segment: Option<Vec<u8>>,
    fragments: VecDeque<PathBuf>,
    pinned_fragments: Arc<Mutex<HashMap<PathBuf, usize>>>,
    deferred_deletes: Vec<PathBuf>,
    pending_samples: Vec<FragmentSample>,
    pending_mdat: Vec<u8>,
    pending_audio_samples: Vec<FragmentSample>,
    pending_audio_mdat: Vec<u8>,
    scratch_avcc: Vec<u8>,
    base_decode_time: u64,
    audio_base_decode_time: u64,
    audio_config: Option<AudioTrackConfig>,
    init_has_audio: bool,
    prev_pkt_pts_ms: Option<u64>,
}

impl NativeFmp4Ring {
    pub fn new(
        ring_dir: PathBuf,
        output_dir: PathBuf,
        width: u32,
        height: u32,
        replay_duration_secs: u32,
        gop_secs: u32,
    ) -> Result<Self> {
        fs::create_dir_all(&ring_dir).context("Failed to create ring directory")?;
        fs::create_dir_all(&output_dir).context("Failed to create output directory")?;

        // Clean leftover ring fragments from prior runs
        if let Ok(entries) = fs::read_dir(&ring_dir) {
            for e in entries.flatten() {
                if e.path().extension().and_then(|s| s.to_str()) == Some("m4s") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }

        let max_fragments = ((replay_duration_secs + gop_secs - 1) / gop_secs.max(1)) as usize + 1;

        Ok(Self {
            ring_dir,
            output_dir,
            width,
            height,
            timescale: 1000, // millisecond timescale
            max_fragments,
            seq_number: 0,
            init_segment: None,
            fragments: VecDeque::with_capacity(max_fragments + 2),
            pinned_fragments: Arc::new(Mutex::new(HashMap::new())),
            deferred_deletes: Vec::new(),
            pending_samples: Vec::with_capacity(128),
            pending_mdat: Vec::with_capacity(4 * 1024 * 1024),
            pending_audio_samples: Vec::with_capacity(128),
            pending_audio_mdat: Vec::with_capacity(128 * 1024),
            scratch_avcc: Vec::with_capacity(256 * 1024),
            base_decode_time: 0,
            audio_base_decode_time: 0,
            audio_config: None,
            init_has_audio: false,
            prev_pkt_pts_ms: None,
        })
    }

    pub fn set_audio_config(&mut self, sample_rate: u32, channels: u16, audio_specific_config: Vec<u8>) {
        self.audio_config = Some(AudioTrackConfig {
            sample_rate,
            channels,
            audio_specific_config,
        });
    }

    pub fn set_sps_pps(&mut self, sps: &[u8], pps: &[u8]) {
        if self.init_segment.is_none() {
            let has_audio = self.audio_config.is_some();
            self.init_segment = Some(build_init_segment(
                self.width,
                self.height,
                self.timescale,
                sps,
                pps,
                self.audio_config.as_ref(),
            ));
            self.init_has_audio = has_audio;
        }
    }

    pub fn has_init_segment(&self) -> bool {
        self.init_segment.is_some()
    }

    pub fn has_audio_track(&self) -> bool {
        self.init_has_audio
    }

    pub fn push_audio_packet(&mut self, pkt: &EncodedAudioPacket) {
        // Only append audio samples if the active init segment actually declares track_id=2 (mp4a).
        if !self.init_has_audio || self.audio_config.is_none() || pkt.data.is_empty() {
            return;
        }
        self.pending_audio_mdat.extend_from_slice(&pkt.data);
        self.pending_audio_samples.push(FragmentSample {
            duration: pkt.duration_samples.max(1),
            size: pkt.data.len() as u32,
            is_sync: true,
        });
    }

    pub fn set_replay_duration_secs(&mut self, secs: u32, gop_secs: u32) {
        self.max_fragments =
            ((secs.clamp(5, 600) + gop_secs - 1) / gop_secs.max(1)) as usize + 1;
        while self.fragments.len() > self.max_fragments {
            if let Some(old) = self.fragments.pop_front() {
                self.remove_or_defer(old);
            }
        }
        self.sweep_deferred_deletes();
    }

    fn remove_or_defer(&mut self, path: PathBuf) {
        let is_pinned = self
            .pinned_fragments
            .lock()
            .map(|m| m.get(&path).copied().unwrap_or(0) > 0)
            .unwrap_or(false);
        if is_pinned {
            self.deferred_deletes.push(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }

    fn sweep_deferred_deletes(&mut self) {
        if self.deferred_deletes.is_empty() {
            return;
        }
        let Ok(map) = self.pinned_fragments.lock() else {
            return;
        };
        self.deferred_deletes.retain(|p| {
            if map.get(p).copied().unwrap_or(0) == 0 {
                let _ = fs::remove_file(p);
                false
            } else {
                true
            }
        });
    }

    /// Pushes a compressed NVENC frame. Returns the freshly flushed `moof+mdat` fragment
    /// bytes + timing metadata whenever a GOP boundary completes so continuous recording can
    /// append them and build a full `mfra` seek index.
    /// Uses real wall-clock PTS deltas for sample durations (no 2s cap!) so video never drifts
    /// behind audio during loading screens, alt-tabs, or static frames.
    pub fn push_packet(&mut self, pkt: &EncodedPacket, write_to_ring: bool) -> Result<Option<FlushedFragment>> {
        // Patch the previous sample's duration using the true elapsed PTS delta
        // before potentially flushing its GOP fragment.
        if let Some(prev_pts) = self.prev_pkt_pts_ms {
            let delta = pkt.pts_ms.saturating_sub(prev_pts).clamp(1, 60_000) as u32;
            if let Some(last) = self.pending_samples.last_mut() {
                last.duration = delta;
            }
        }

        let mut flushed = None;
        if pkt.is_keyframe && !self.pending_samples.is_empty() {
            flushed = self.flush_fragment(write_to_ring)?;
        }

        annex_b_to_avcc(&pkt.data, &mut self.scratch_avcc);
        if self.scratch_avcc.is_empty() {
            return Ok(flushed);
        }

        self.prev_pkt_pts_ms = Some(pkt.pts_ms);
        self.pending_mdat.extend_from_slice(&self.scratch_avcc);
        self.pending_samples.push(FragmentSample {
            duration: pkt.duration_ms.max(1), // fallback if this is the final sample before close
            size: self.scratch_avcc.len() as u32,
            is_sync: pkt.is_keyframe,
        });
        Ok(flushed)
    }

    pub fn flush_fragment(&mut self, write_to_ring: bool) -> Result<Option<FlushedFragment>> {
        if self.pending_samples.is_empty() {
            return Ok(None);
        }

        let video_start_ms = self.base_decode_time;
        self.seq_number += 1;
        let frag_bytes = build_media_fragment(
            self.seq_number,
            self.base_decode_time,
            &self.pending_samples,
            &self.pending_mdat,
            self.audio_base_decode_time,
            &self.pending_audio_samples,
            &self.pending_audio_mdat,
        );

        let total_dur: u64 = self.pending_samples.iter().map(|s| s.duration as u64).sum();
        self.base_decode_time += total_dur;
        let total_audio_dur: u64 = self.pending_audio_samples.iter().map(|s| s.duration as u64).sum();
        self.audio_base_decode_time += total_audio_dur;

        if write_to_ring {
            let path = self.ring_dir.join(format!("frag_{:08}.m4s", self.seq_number));
            let mut f = BufWriter::with_capacity(256 * 1024, File::create(&path)?);
            f.write_all(&frag_bytes)?;
            f.flush()?;

            self.fragments.push_back(path);
            while self.fragments.len() > self.max_fragments {
                if let Some(old) = self.fragments.pop_front() {
                    self.remove_or_defer(old);
                }
            }
            self.sweep_deferred_deletes();
        }

        self.pending_samples.clear();
        self.pending_mdat.clear();
        self.pending_audio_samples.clear();
        self.pending_audio_mdat.clear();
        Ok(Some(FlushedFragment {
            bytes: frag_bytes,
            video_start_ms,
            video_duration_ms: total_dur,
            audio_duration_samples: total_audio_dur,
        }))
    }

    /// Resets the muxer for a new capture resolution (flushes nothing — caller should flush first).
    pub fn reset_for_resolution(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        self.init_segment = None;
        self.init_has_audio = false;
        self.pending_samples.clear();
        self.pending_mdat.clear();
        self.pending_audio_samples.clear();
        self.pending_audio_mdat.clear();
        self.base_decode_time = 0;
        self.audio_base_decode_time = 0;
        self.seq_number = 0;
        self.prev_pkt_pts_ms = None;
        while let Some(old) = self.fragments.pop_front() {
            self.remove_or_defer(old);
        }
        self.sweep_deferred_deletes();
    }

    pub fn fragment_count(&self) -> usize {
        self.fragments.len()
    }

    /// Captures a pinned snapshot of the current replay ring so disk stitching can run
    /// on a background worker thread without blocking the capture/encode loop.
    /// Returns `(ReplaySnapshot, flushed_fragment_bytes)` so an active continuous recording
    /// can append the freshly flushed GOP fragment immediately.
    pub fn prepare_replay_snapshot(&mut self) -> Result<(ReplaySnapshot, Option<FlushedFragment>)> {
        let flushed = self.flush_fragment(true)?;

        let init_segment = self
            .init_segment
            .as_ref()
            .context("Cannot save clip before SPS/PPS init segment is captured")?
            .clone();

        if self.fragments.is_empty() {
            bail!("No fragments available in replay ring.");
        }

        let fragment_paths: Vec<PathBuf> = self.fragments.iter().cloned().collect();
        if let Ok(mut map) = self.pinned_fragments.lock() {
            for p in &fragment_paths {
                *map.entry(p.clone()).or_insert(0) += 1;
            }
        }

        let ts = Local::now().format("%Y-%m-%d_%H-%M-%S");
        let output_path = self.output_dir.join(format!("Clip_{ts}.mp4"));

        Ok((
            ReplaySnapshot {
                init_segment,
                fragment_paths,
                output_path,
                pinned: Arc::clone(&self.pinned_fragments),
            },
            flushed,
        ))
    }

    /// Synchronous convenience wrapper around `prepare_replay_snapshot` + `write_clip`.
    #[allow(dead_code)]
    pub fn save_replay_clip(&mut self) -> Result<(PathBuf, Option<FlushedFragment>)> {
        let (snap, flushed) = self.prepare_replay_snapshot()?;
        let path = snap.write_clip()?;
        Ok((path, flushed))
    }

    /// Opens a continuous crash-safe fMP4 recording file with duration patching & `mfra` seek index.
    pub fn start_continuous_recording(&self, path: &Path) -> Result<ContinuousRecorder> {
        let init = self
            .init_segment
            .as_ref()
            .context("Waiting for first NVENC keyframe (SPS/PPS)")?
            .clone();
        let mut w = BufWriter::with_capacity(512 * 1024, File::create(path)?);
        w.write_all(&init)?;
        w.flush()?;
        let bytes_written = init.len() as u64;
        Ok(ContinuousRecorder {
            path: path.to_path_buf(),
            writer: w,
            init_segment: init,
            bytes_written,
            video_duration_ms: 0,
            audio_duration_samples: 0,
            base_video_dt: None,
            base_audio_dt: None,
            entries: Vec::with_capacity(256),
            finalized: false,
        })
    }
}

/// Sums Track 1 (video ms) and Track 2 (audio samples) durations inside a `moof+mdat` fragment.
fn sum_fragment_durations(frag: &[u8]) -> (u64, u64) {
    if frag.len() < 16 || &frag[4..8] != b"moof" {
        return (0, 0);
    }
    let moof_size = u32::from_be_bytes([frag[0], frag[1], frag[2], frag[3]]) as usize;
    let moof = &frag[8..moof_size.min(frag.len())];
    let (mut v_dur, mut a_dur) = (0u64, 0u64);
    let mut pos = 0usize;
    while pos + 8 <= moof.len() {
        let bsz = u32::from_be_bytes([moof[pos], moof[pos + 1], moof[pos + 2], moof[pos + 3]]) as usize;
        if bsz < 8 || pos + bsz > moof.len() {
            break;
        }
        if &moof[pos + 4..pos + 8] == b"traf" {
            let traf = &moof[pos + 8..pos + bsz];
            let mut tp = 0usize;
            let mut tid = 0u32;
            while tp + 8 <= traf.len() {
                let tsz = u32::from_be_bytes([traf[tp], traf[tp + 1], traf[tp + 2], traf[tp + 3]]) as usize;
                if tsz < 8 || tp + tsz > traf.len() {
                    break;
                }
                let tag = &traf[tp + 4..tp + 8];
                if tag == b"tfhd" && tsz >= 16 {
                    tid = u32::from_be_bytes([traf[tp + 12], traf[tp + 13], traf[tp + 14], traf[tp + 15]]);
                } else if tag == b"trun" && tsz >= 16 {
                    let flags = ((traf[tp + 9] as u32) << 16) | ((traf[tp + 10] as u32) << 8) | (traf[tp + 11] as u32);
                    let count = u32::from_be_bytes([traf[tp + 12], traf[tp + 13], traf[tp + 14], traf[tp + 15]]) as usize;
                    let has_data_offset = (flags & 0x000001) != 0;
                    let has_first_flags = (flags & 0x000004) != 0;
                    let has_dur = (flags & 0x000100) != 0;
                    let has_size = (flags & 0x000200) != 0;
                    let has_sflags = (flags & 0x000400) != 0;
                    let has_cto = (flags & 0x000800) != 0;
                    let mut ep = tp + 16 + if has_data_offset { 4 } else { 0 } + if has_first_flags { 4 } else { 0 };
                    let entry_sz = (if has_dur { 4 } else { 0 })
                        + (if has_size { 4 } else { 0 })
                        + (if has_sflags { 4 } else { 0 })
                        + (if has_cto { 4 } else { 0 });
                    if has_dur {
                        let mut sum = 0u64;
                        for _ in 0..count {
                            if ep + 4 > tp + tsz {
                                break;
                            }
                            sum += u32::from_be_bytes([traf[ep], traf[ep + 1], traf[ep + 2], traf[ep + 3]]) as u64;
                            ep += entry_sz;
                        }
                        if tid == 1 {
                            v_dur += sum;
                        } else if tid == 2 {
                            a_dur += sum;
                        }
                    }
                }
                tp += tsz;
            }
        }
        pos += bsz;
    }
    (v_dur, a_dur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn audio_is_ignored_when_init_segment_has_no_audio_track() {
        let tmp = std::env::temp_dir().join(format!("flux_muxer_test_{}", std::process::id()));
        let mut ring = NativeFmp4Ring::new(tmp.join("ring"), tmp.join("out"), 1280, 720, 30, 2).unwrap();
        // Build init segment WITHOUT audio config first
        let fake_sps = [0x67, 0x42, 0x00, 0x1F, 0xE9, 0x01, 0x40, 0x7B, 0x20];
        let fake_pps = [0x68, 0xCE, 0x3C, 0x80];
        ring.set_sps_pps(&fake_sps, &fake_pps);
        assert!(ring.has_init_segment());
        assert!(!ring.has_audio_track());

        // Late audio config arrives after moov was already written without mp4a
        ring.set_audio_config(48_000, 2, vec![0x11, 0x90]);
        let apkt = EncodedAudioPacket {
            pts_ms: 0,
            duration_samples: 1024,
            sample_rate: 48_000,
            channels: 2,
            data: Arc::from([0xDE, 0xAD, 0xBE, 0xEF].as_slice()),
        };
        ring.push_audio_packet(&apkt);
        assert!(ring.pending_audio_samples.is_empty());
        let _ = fs::remove_dir_all(&tmp);
    }
}
