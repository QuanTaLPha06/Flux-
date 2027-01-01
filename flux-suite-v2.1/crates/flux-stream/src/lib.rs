pub mod amf0;
pub mod flv;
pub mod rtmp;

use anyhow::Result;
use crossbeam_channel::{bounded, Sender};
use flux_protocol::{EncodedAudioPacket, EncodedPacket, StreamTargetConfig, StreamTargetHealth};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};

pub enum RtmpMediaPacket {
    Video(EncodedPacket),
    Audio(EncodedAudioPacket),
}

struct TargetWorker {
    tx: Sender<RtmpMediaPacket>,
    handle: JoinHandle<()>,
}

pub struct MultistreamHub {
    active: Arc<AtomicBool>,
    workers: Vec<TargetWorker>,
    health: Arc<Mutex<Vec<StreamTargetHealth>>>,
    sps_pps: Arc<Mutex<Option<(Vec<u8>, Vec<u8>)>>>,
    audio_cfg: Arc<Mutex<Option<Vec<u8>>>>,
}

impl MultistreamHub {
    pub fn new() -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            workers: Vec::new(),
            health: Arc::new(Mutex::new(Vec::new())),
            sps_pps: Arc::new(Mutex::new(None)),
            audio_cfg: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_sps_pps(&self, sps: Vec<u8>, pps: Vec<u8>) {
        if let Ok(mut g) = self.sps_pps.lock() {
            *g = Some((sps, pps));
        }
    }

    pub fn set_audio_config(&self, audio_specific_config: Vec<u8>) {
        if let Ok(mut g) = self.audio_cfg.lock() {
            *g = Some(audio_specific_config);
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub fn start(&mut self, targets: &[StreamTargetConfig]) -> Result<usize> {
        self.stop();
        let enabled: Vec<StreamTargetConfig> = targets
            .iter()
            .filter(|t| t.enabled && !t.stream_key.trim().is_empty())
            .cloned()
            .collect();

        if enabled.is_empty() {
            return Ok(0);
        }

        self.active.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.health.lock() {
            *g = enabled
                .iter()
                .map(|t| StreamTargetHealth {
                    name: t.name.clone(),
                    platform: t.platform,
                    connected: false,
                    kbps_out: 0,
                    dropped_frames: 0,
                    last_error: None,
                })
                .collect();
        }

        for (idx, target) in enabled.into_iter().enumerate() {
            let (tx, rx) = bounded::<RtmpMediaPacket>(180);
            let active_flag = Arc::clone(&self.active);
            let health_ref = Arc::clone(&self.health);
            let sps_ref = Arc::clone(&self.sps_pps);
            let audio_ref = Arc::clone(&self.audio_cfg);

            let handle = thread::Builder::new()
                .name(format!("flux-rtmp-{}", target.name))
                .spawn(move || {
                    rtmp::run_rtmp_target_loop(
                        idx,
                        target,
                        rx,
                        sps_ref,
                        audio_ref,
                        active_flag,
                        health_ref,
                    );
                })?;

            self.workers.push(TargetWorker { tx, handle });
        }
        Ok(self.workers.len())
    }

    pub fn broadcast(&self, packet: &EncodedPacket) {
        if !self.is_active() {
            return;
        }
        for (idx, w) in self.workers.iter().enumerate() {
            if w.tx.try_send(RtmpMediaPacket::Video(packet.clone())).is_err() {
                if let Ok(mut g) = self.health.lock() {
                    if let Some(h) = g.get_mut(idx) {
                        h.dropped_frames += 1;
                    }
                }
            }
        }
    }

    pub fn broadcast_audio(&self, packet: &EncodedAudioPacket) {
        if !self.is_active() {
            return;
        }
        for w in &self.workers {
            let _ = w.tx.try_send(RtmpMediaPacket::Audio(packet.clone()));
        }
    }

    pub fn health_snapshot(&self) -> Vec<StreamTargetHealth> {
        self.health.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn total_dropped(&self) -> u64 {
        self.health
            .lock()
            .map(|g| g.iter().map(|h| h.dropped_frames).sum())
            .unwrap_or(0)
    }

    pub fn stop(&mut self) {
        self.active.store(false, Ordering::SeqCst);
        let workers = std::mem::take(&mut self.workers);
        for w in workers {
            drop(w.tx);
            let _ = w.handle.join();
        }
        if let Ok(mut g) = self.health.lock() {
            for h in g.iter_mut() {
                h.connected = false;
                h.kbps_out = 0;
            }
        }
    }
}

impl Default for MultistreamHub {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for MultistreamHub {
    fn drop(&mut self) {
        self.stop();
    }
}
