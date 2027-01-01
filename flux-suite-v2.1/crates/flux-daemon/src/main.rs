#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod config;
mod encoder;
mod hotkeys;
mod ipc;
mod overlay_launcher;
mod power;
mod preview;
mod secrets;
mod sources;
mod telemetry;
mod tray;
mod youtube_oauth;

use anyhow::Result;
use chrono::Local;
use crossbeam_channel::{bounded, Receiver, Sender};
use flux_muxer::{ContinuousRecorder, NativeFmp4Ring};
use flux_protocol::DaemonStateSnapshot;
use flux_stream::MultistreamHub;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use crate::capture::dxgi::DxgiCapturer;
use crate::config::AppConfig;
use crate::encoder::nvenc_mft::PersistentHardwareEncoder;
use crate::hotkeys::{DaemonCommand, HotkeyManager};
use crate::ipc::IpcServer;
use crate::overlay_launcher::OverlayProcessController;

pub fn push_notice(state: &Arc<Mutex<DaemonStateSnapshot>>, msg: impl Into<String>, is_error: bool) {
    if let Ok(mut g) = state.lock() {
        g.last_notice = msg.into();
        g.last_notice_is_error = is_error;
        g.last_notice_seq = g.last_notice_seq.wrapping_add(1).max(1);
    }
}

fn main() -> Result<()> {
    // Single-instance guard: double-clicking Flux while running simply opens the Studio UI
    let _instance_mutex = unsafe {
        use windows::core::w;
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        let m = CreateMutexW(None, false, w!("Global\\FluxDaemonSingleInstanceV1"))?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = OverlayProcessController::open_studio();
            return Ok(());
        }
        m
    };

    let config = AppConfig::load_or_create()?;
    let shared_config = Arc::new(Mutex::new(config.clone()));
    println!("[flux-daemon] v1.1.0 Spike-Free NVENC MFT + AAC-LC + Window Capture + Native fMP4");

    encoder::init_media_foundation()?;

    let running = Arc::new(AtomicBool::new(true));
    let recording_active = Arc::new(AtomicBool::new(false));
    let replay_enabled = Arc::new(AtomicBool::new(config.replay_enabled_on_start));
    let streaming_active = Arc::new(AtomicBool::new(false));
    let mic_muted = Arc::new(AtomicBool::new(false));
    let desktop_muted = Arc::new(AtomicBool::new(false));
    let preview_enabled = Arc::new(AtomicBool::new(true));
    let audio_level_bits = Arc::new(AtomicU32::new(0));
    let last_viewer_ping_ms = Arc::new(AtomicU64::new(0));
    let daemon_epoch = Instant::now();

    let shared_state = Arc::new(Mutex::new(DaemonStateSnapshot {
        replay_enabled: config.replay_enabled_on_start,
        recording_active: false,
        streaming_active: false,
        mic_muted: false,
        desktop_muted: false,
        preview_enabled: true,
        desktop_audio_level: 0.0,
        recording_secs: 0,
        streaming_secs: 0,
        capture_width: 0,
        capture_height: 0,
        replay_seconds: config.replay_duration_secs,
        fps: config.fps,
        bitrate_kbps: config.bitrate_kbps,
        private_ram_mb: telemetry::get_private_memory_mb().unwrap_or(0.0),
        working_set_mb: telemetry::get_working_set_mb().unwrap_or(0.0),
        process_cpu_pct: 0.0,
        ring_segments: 0,
        dropped_frames_total: 0,
        free_disk_gb: telemetry::get_free_disk_gb(&config.output_dir()),
        stream_health: Vec::new(),
        recording_pending: false,
        last_notice: String::new(),
        last_notice_is_error: false,
        last_notice_seq: 0,
    }));

    let (cmd_tx, cmd_rx): (Sender<DaemonCommand>, Receiver<DaemonCommand>) = bounded(32);
    let (audio_tx, audio_rx) = bounded::<flux_protocol::EncodedAudioPacket>(256);
    let audio_asc: Arc<Mutex<Option<(u32, u16, Vec<u8>)>>> = Arc::new(Mutex::new(None));

    // 1. Named Pipe IPC server (E-Core EcoQoS)
    let ipc_running = Arc::clone(&running);
    let ipc_state = Arc::clone(&shared_state);
    let ipc_cfg = Arc::clone(&shared_config);
    let ipc_ping = Arc::clone(&last_viewer_ping_ms);
    let ipc_cmd_tx = cmd_tx.clone();
    let ipc_handle = thread::Builder::new()
        .name("flux-ipc".into())
        .spawn(move || {
            power::set_current_thread_eco_qos();
            let _ = IpcServer::new(ipc_running, ipc_state, ipc_cfg, ipc_ping, daemon_epoch, ipc_cmd_tx).run();
        })?;

    // 2. Event-driven WASAPI Loopback -> AAC-LC encoder (E-Core EcoQoS, live peak meter)
    let audio_running = Arc::clone(&running);
    let audio_muted = Arc::clone(&desktop_muted);
    let audio_lvl = Arc::clone(&audio_level_bits);
    let audio_asc_w = Arc::clone(&audio_asc);
    let audio_handle = thread::Builder::new()
        .name("flux-audio".into())
        .spawn(move || {
            power::set_current_thread_eco_qos();
            let _ = audio::run_event_driven_loopback(
                audio_running,
                audio_muted,
                audio_lvl,
                audio_tx,
                audio_asc_w,
                daemon_epoch,
            );
        })?;

    // 3. Single Persistent GPU Pipeline (DXGI -> GPU NV12 -> Persistent NVENC MFT -> Native fMP4 + Multistream)
    let w_running = Arc::clone(&running);
    let w_rec = Arc::clone(&recording_active);
    let w_rep = Arc::clone(&replay_enabled);
    let w_str = Arc::clone(&streaming_active);
    let w_mic = Arc::clone(&mic_muted);
    let w_desk = Arc::clone(&desktop_muted);
    let w_prev = Arc::clone(&preview_enabled);
    let w_lvl = Arc::clone(&audio_level_bits);
    let w_ping = Arc::clone(&last_viewer_ping_ms);
    let w_state = Arc::clone(&shared_state);
    let w_shared_cfg = Arc::clone(&shared_config);
    let w_cfg = config.clone();
    let w_audio_asc = Arc::clone(&audio_asc);

    let worker_handle = thread::Builder::new()
        .name("flux-gpu-pipeline".into())
        .spawn(move || {
            if let Err(e) = run_spike_free_pipeline(
                w_cfg,
                w_shared_cfg,
                w_running,
                w_rec,
                w_rep,
                w_str,
                w_mic,
                w_desk,
                w_prev,
                w_lvl,
                w_ping,
                daemon_epoch,
                w_state,
                cmd_rx,
                audio_rx,
                w_audio_asc,
            ) {
                eprintln!("[flux-gpu-pipeline] Fatal error: {e:#}");
            }
        })?;

    // 4. Main thread: 0% CPU Win32 tray + global hotkey message loop
    power::set_current_thread_eco_qos();
    let system_tray = tray::SystemTray::create(
        Arc::clone(&running),
        cmd_tx.clone(),
        config.output_dir(),
        Arc::clone(&recording_active),
        Arc::clone(&streaming_active),
    )?;
    let hotkey_mgr = HotkeyManager::register_defaults(system_tray.hwnd())?;
    // Open the fullscreen Flux Studio UI immediately on launch unless started with --headless
    if !std::env::args().any(|a| a == "--headless") {
        let _ = OverlayProcessController::open_studio();
    }
    println!("[flux-daemon] Active. Alt+Z (OBS Overlay) | Alt+F10 (Save Replay) | Alt+F11 (Rec) | Alt+F12 (Multistream) | Ctrl+Alt+Q (Quit)");
    hotkey_mgr.run_message_loop(Arc::clone(&running), cmd_tx)?;
    drop(hotkey_mgr);
    drop(system_tray);

    running.store(false, Ordering::SeqCst);
    IpcServer::wake_shutdown();
    let _ = worker_handle.join();
    let _ = audio_handle.join();
    let _ = ipc_handle.join();
    encoder::shutdown_media_foundation();
    Ok(())
}

enum ActiveCaptureMode {
    Display,
    Window(String),
    SolidColor([u8; 3]), // BGR
}

fn parse_hex_bgr_bytes(hex: &str) -> [u8; 3] {
    let h = hex.trim().trim_start_matches('#');
    if h.len() != 6 {
        return [0x17, 0x11, 0x0B];
    }
    let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(0x0B);
    let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(0x11);
    let b = u8::from_str_radix(&h[4..6], 16).unwrap_or(0x17);
    [b, g, r]
}

fn resolve_active_capture_mode(cfg: &AppConfig) -> ActiveCaptureMode {
    if let Some(sc) = cfg.scenes.get(cfg.active_scene_index) {
        // First visible visual capture source in the scene stack wins!
        for s in &sc.sources {
            if !s.visible {
                continue;
            }
            match s.kind {
                flux_protocol::SourceKind::WindowCapture => {
                    if !s.target_label.trim().is_empty() {
                        return ActiveCaptureMode::Window(s.target_label.clone());
                    }
                }
                flux_protocol::SourceKind::GameCapture => {
                    if !s.target_label.trim().is_empty()
                        && !s.target_label.eq_ignore_ascii_case("Auto Foreground Game")
                        && !s.target_label.eq_ignore_ascii_case("Auto Foreground")
                    {
                        return ActiveCaptureMode::Window(s.target_label.clone());
                    }
                    return ActiveCaptureMode::Display;
                }
                flux_protocol::SourceKind::DisplayCapture => {
                    return ActiveCaptureMode::Display;
                }
                _ => {}
            }
        }
        // If no Display/Window/Game capture is visible, render full ColorSource background!
        for s in sc.sources.iter().rev() {
            if s.visible
                && s.kind == flux_protocol::SourceKind::ColorSource
                && s.anchor == flux_protocol::OverlayAnchor::Full
            {
                return ActiveCaptureMode::SolidColor(parse_hex_bgr_bytes(&s.color_hex));
            }
        }
    }
    ActiveCaptureMode::Display
}

#[allow(clippy::too_many_arguments)]
fn run_spike_free_pipeline(
    mut config: AppConfig,
    shared_config: Arc<Mutex<AppConfig>>,
    running: Arc<AtomicBool>,
    recording_active: Arc<AtomicBool>,
    replay_enabled: Arc<AtomicBool>,
    streaming_active: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    desktop_muted: Arc<AtomicBool>,
    preview_enabled: Arc<AtomicBool>,
    audio_level_bits: Arc<AtomicU32>,
    last_viewer_ping_ms: Arc<AtomicU64>,
    daemon_epoch: Instant,
    shared_state: Arc<Mutex<DaemonStateSnapshot>>,
    cmd_rx: Receiver<DaemonCommand>,
    audio_rx: Receiver<flux_protocol::EncodedAudioPacket>,
    audio_asc: Arc<Mutex<Option<(u32, u16, Vec<u8>)>>>,
) -> Result<()> {
    let mut capturer = DxgiCapturer::new(config.adapter_index, config.output_index)?;
    let (width, height) = capturer.dimensions();
    let mut wgc_capturer: Option<crate::capture::wgc::WgcWindowCapturer> = None;
    let mut solid_bgra_buf: Vec<u8> = Vec::new();
    let mut last_logged_win: String = String::new();
    if let Ok(mut g) = shared_state.lock() {
        g.capture_width = width;
        g.capture_height = height;
    }
    let mut preview_writer = preview::PreviewShmWriter::create()
        .map_err(|e| eprintln!("[flux-preview] Shm init failed: {e:#}"))
        .ok();

    // Persistent Hardware NVENC MFT initialized ONCE (zero 2-second teardown spikes!)
    let mut encoder = PersistentHardwareEncoder::new(
        capturer.d3d_device(),
        width,
        height,
        config.fps,
        config.bitrate_kbps,
        config.gop_secs,
    )?;

    let mut ring = NativeFmp4Ring::new(
        config.ring_dir(),
        config.output_dir(),
        width,
        height,
        config.replay_duration_secs,
        config.gop_secs,
    )?;

    let mut multistream = MultistreamHub::new();
    let mut audio_synced = false;
    let mut overlay_ctrl = OverlayProcessController::new();
    let mut cpu_meter = telemetry::ProcessCpuMeter::new();
    let mut continuous_file: Option<ContinuousRecorder> = None;
    let mut sps_synced = false;
    let mut pending_start_recording = false;
    let mut pending_resume_recording = false;
    let mut awaiting_post_rebuild_frame = false;
    let mut recover_backoff_ms = 250u64;
    let mut last_dxgi_err_log = Instant::now() - Duration::from_secs(10);
    let mut rebuild_window_start = Instant::now();
    let mut rebuilds_in_window = 0u32;
    let mut consecutive_reacquire_errs = 0u32;
    // Debounce resolution changes (~1.2s): avoids rebuilding on quick Alt-Tabs while never encoding stale frames.
    let mut pending_rebuild: Option<((u32, u32), Instant, String)> = None;
    let mut stitch_handles: Vec<thread::JoinHandle<()>> = Vec::new();
    const RES_DEBOUNCE: Duration = Duration::from_millis(1200);
    let mut rec_started_at: Option<Instant> = None;
    let mut stream_started_at: Option<Instant> = None;
    let mut last_preview_write = Instant::now() - Duration::from_secs(1);
    let mut last_fast_ui_sync = Instant::now();
    let mut force_rebuild_reason: Option<String> = None;

    let frame_interval = Duration::from_secs_f64(1.0 / config.fps.max(1) as f64);
    let frame_budget_ms = (1000 / config.fps.max(1)).max(1);
    let pipeline_start = Instant::now();
    let mut next_frame_at = pipeline_start;
    let mut last_telemetry = Instant::now();
    let mut tel_frames = 0u64;
    let mut tel_blt_us = 0u64;
    let mut tel_enc_us = 0u64;

    while running.load(Ordering::Relaxed) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                DaemonCommand::SaveReplay => {
                    if !replay_enabled.load(Ordering::Relaxed) && ring.fragment_count() == 0 {
                        push_notice(
                            &shared_state,
                            "Replay Buffer is OFF — turn it ON to save replays",
                            true,
                        );
                    } else {
                        match ring.prepare_replay_snapshot() {
                            Ok((snapshot, flushed)) => {
                                if let Some(ref frag) = flushed {
                                    if let Some(ref mut rec_writer) = continuous_file {
                                        if let Err(we) = rec_writer.write_fragment(frag) {
                                            eprintln!("[flux-rec] Disk write error during replay flush: {we:#}");
                                            continuous_file = None;
                                            pending_start_recording = false;
                                            pending_resume_recording = false;
                                            rec_started_at = None;
                                            recording_active.store(false, Ordering::SeqCst);
                                            push_notice(&shared_state, format!("Recording stopped (disk error): {we}"), true);
                                        }
                                    }
                                }
                                stitch_handles.retain(|h| !h.is_finished());
                                let st_ref = Arc::clone(&shared_state);
                                if let Ok(h) = thread::Builder::new()
                                    .name("flux-replay-stitch".into())
                                    .spawn(move || {
                                        power::set_current_thread_eco_qos();
                                        match snapshot.write_clip() {
                                            Ok(p) => {
                                                let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("clip.mp4");
                                                println!("[flux-replay] Saved native fMP4 clip: {}", p.display());
                                                push_notice(&st_ref, format!("Saved replay: {name}"), false);
                                            }
                                            Err(e) => {
                                                eprintln!("[flux-replay] Stitch error: {e:#}");
                                                push_notice(&st_ref, format!("Replay save failed: {e}"), true);
                                            }
                                        }
                                    })
                                {
                                    stitch_handles.push(h);
                                }
                            }
                            Err(e) => {
                                eprintln!("[flux-replay] Save error: {e:#}");
                                push_notice(&shared_state, format!("Cannot save replay: {e}"), true);
                            }
                        }
                    }
                }
                DaemonCommand::ToggleReplay => {
                    let next = !replay_enabled.load(Ordering::SeqCst);
                    replay_enabled.store(next, Ordering::SeqCst);
                    if let Ok(mut g) = shared_state.lock() {
                        g.replay_enabled = next;
                    }
                    push_notice(
                        &shared_state,
                        if next { "Replay Buffer enabled" } else { "Replay Buffer disabled" },
                        false,
                    );
                }
                DaemonCommand::ToggleRecording => {
                    let next = !recording_active.load(Ordering::SeqCst);
                    if next {
                        if sps_synced && ring.has_init_segment() {
                            let ts = Local::now().format("%Y-%m-%d_%H-%M-%S");
                            let fname = format!("Rec_{ts}.mp4");
                            let rec_path = config.output_dir().join(&fname);
                            match ring.start_continuous_recording(&rec_path) {
                                Ok(w) => {
                                    continuous_file = Some(w);
                                    pending_start_recording = false;
                                    pending_resume_recording = false;
                                    rec_started_at = Some(Instant::now());
                                    recording_active.store(true, Ordering::SeqCst);
                                    println!("[flux-rec] Started crash-safe fMP4: {}", rec_path.display());
                                    push_notice(&shared_state, format!("Recording started: {fname}"), false);
                                }
                                Err(e) => {
                                    eprintln!("[flux-rec] Start failed: {e:#}");
                                    continuous_file = None;
                                    pending_start_recording = false;
                                    pending_resume_recording = false;
                                    rec_started_at = None;
                                    recording_active.store(false, Ordering::SeqCst);
                                    push_notice(&shared_state, format!("Recording failed: {e}"), true);
                                }
                            }
                        } else {
                            // Queue recording & wake up the capture/encode pipeline immediately.
                            // As soon as the first NVENC SPS/PPS keyframe arrives, Rec_*.mp4 opens automatically.
                            pending_start_recording = true;
                            pending_resume_recording = false;
                            rec_started_at = Some(Instant::now());
                            recording_active.store(true, Ordering::SeqCst);
                            println!("[flux-rec] Queued recording — waiting for first video keyframe.");
                            push_notice(&shared_state, "Recording queued — waiting for first video frame", false);
                        }
                        if let Ok(mut g) = shared_state.lock() {
                            g.recording_active = recording_active.load(Ordering::Relaxed);
                            g.recording_pending = pending_start_recording || pending_resume_recording;
                        }
                    } else {
                        let was_waiting = pending_start_recording && continuous_file.is_none();
                        let mut write_err: Option<String> = None;
                        if let Some(mut rec_writer) = continuous_file.take() {
                            if let Ok(Some(ref frag)) = ring.flush_fragment(replay_enabled.load(Ordering::Relaxed)) {
                                if let Err(we) = rec_writer.write_fragment(frag) {
                                    write_err = Some(we.to_string());
                                }
                            }
                            if let Err(fe) = rec_writer.finalize() {
                                if write_err.is_none() {
                                    write_err = Some(fe.to_string());
                                }
                            }
                        }
                        pending_start_recording = false;
                        pending_resume_recording = false;
                        rec_started_at = None;
                        recording_active.store(false, Ordering::SeqCst);
                        if let Ok(mut g) = shared_state.lock() {
                            g.recording_active = false;
                            g.recording_pending = false;
                            g.recording_secs = 0;
                        }
                        if was_waiting {
                            println!("[flux-rec] Cancelled queued recording.");
                            push_notice(&shared_state, "Recording cancelled", false);
                        } else if let Some(we) = write_err {
                            eprintln!("[flux-rec] Error finalizing recording: {we}");
                            push_notice(&shared_state, format!("Recording stopped with disk error: {we}"), true);
                        } else {
                            println!("[flux-rec] Stopped recording.");
                            push_notice(&shared_state, "Recording saved", false);
                        }
                    }
                }
                DaemonCommand::ToggleMultistream => {
                    if multistream.is_active() {
                        multistream.stop();
                        stream_started_at = None;
                        streaming_active.store(false, Ordering::SeqCst);
                        if let Ok(mut g) = shared_state.lock() {
                            g.streaming_active = false;
                            g.streaming_secs = 0;
                        }
                        push_notice(&shared_state, "Streaming stopped", false);
                    } else {
                        let (is_multi, targets) = shared_config
                            .lock()
                            .map(|c| {
                                if c.multistream_mode {
                                    (true, c.stream_targets.clone())
                                } else if let Some(t) = c.stream_targets.get(c.primary_stream_index) {
                                    let mut single = t.clone();
                                    // In OBS single-stream mode, always stream the selected service if it has a key
                                    single.enabled = !single.stream_key.trim().is_empty();
                                    (false, vec![single])
                                } else {
                                    (false, Vec::new())
                                }
                            })
                            .unwrap_or_else(|_| (true, config.stream_targets.clone()));
                        match multistream.start(&targets) {
                            Ok(count) if count > 0 => {
                                stream_started_at = Some(Instant::now());
                                streaming_active.store(true, Ordering::SeqCst);
                                if let Ok(mut g) = shared_state.lock() {
                                    g.streaming_active = true;
                                }
                                push_notice(&shared_state, format!("Streaming started ({count} target{})", if count == 1 { "" } else { "s" }), false);
                            }
                            Ok(_) => {
                                stream_started_at = None;
                                streaming_active.store(false, Ordering::SeqCst);
                                if let Ok(mut g) = shared_state.lock() {
                                    g.streaming_active = false;
                                }
                                let msg = if is_multi {
                                    "Enable at least one stream target with a key first"
                                } else {
                                    "Add a stream key (or link YouTube) before going live"
                                };
                                push_notice(&shared_state, msg, true);
                            }
                            Err(e) => {
                                eprintln!("[flux-stream] Start failed: {e:#}");
                                stream_started_at = None;
                                streaming_active.store(false, Ordering::SeqCst);
                                if let Ok(mut g) = shared_state.lock() {
                                    g.streaming_active = false;
                                }
                                push_notice(&shared_state, format!("Stream start failed: {e}"), true);
                            }
                        }
                    }
                }
                DaemonCommand::SetPreviewEnabled(enabled) => {
                    preview_enabled.store(enabled, Ordering::SeqCst);
                }
                DaemonCommand::SetCaptureOutput(out_idx) => {
                    if out_idx != config.output_index {
                        config.output_index = out_idx;
                        force_rebuild_reason = Some(format!("user switched display to output {out_idx}"));
                    }
                }
                DaemonCommand::ToggleOverlay => {
                    let _ = overlay_ctrl.toggle();
                }
                DaemonCommand::ToggleMicMute => {
                    let next = !mic_muted.load(Ordering::SeqCst);
                    mic_muted.store(next, Ordering::SeqCst);
                }
                DaemonCommand::ToggleDesktopMute => {
                    let next = !desktop_muted.load(Ordering::SeqCst);
                    desktop_muted.store(next, Ordering::SeqCst);
                }
                DaemonCommand::SetReplaySeconds(secs) => {
                    ring.set_replay_duration_secs(secs, config.gop_secs);
                    if let Ok(mut g) = shared_state.lock() {
                        g.replay_seconds = secs;
                    }
                }
                DaemonCommand::Quit => {
                    running.store(false, Ordering::SeqCst);
                }
            }
        }

        if !running.load(Ordering::Relaxed) {
            break;
        }

        let needed = replay_enabled.load(Ordering::Relaxed)
            || recording_active.load(Ordering::Relaxed)
            || streaming_active.load(Ordering::Relaxed);

        if needed {
            // Frame-rate pacer: cap capture to config.fps even when a game runs at 120-240+ fps.
            // Sleep in <=5ms slices so commands/hotkeys/telemetry stay responsive.
            let now = Instant::now();
            if now < next_frame_at {
                let rem = next_frame_at - now;
                thread::sleep(rem.min(Duration::from_millis(5)));
                continue;
            }
            next_frame_at += frame_interval;
            if next_frame_at < now {
                // Never fire back-to-back catch-up frames closer than 1 frame_interval
                // (prevents 5-6ms PTS bursts that quantize together in 60Hz players/muxers).
                next_frame_at = now + frame_interval;
            }

            let pts_ms = pipeline_start.elapsed().as_millis() as u64;
            let mut need_full_rebuild_reason: Option<String> = force_rebuild_reason.take();

            // Zero-overhead preview gating: only blit/copy when Preview is ON,
            // Flux Studio sent a heartbeat in the last 3s, and <=20 fps elapsed.
            let now_ms = daemon_epoch.elapsed().as_millis() as u64;
            let viewer_alive = now_ms.saturating_sub(last_viewer_ping_ms.load(Ordering::Relaxed)) < 3000;
            let want_preview = preview_enabled.load(Ordering::Relaxed)
                && viewer_alive
                && last_preview_write.elapsed() >= Duration::from_millis(50);

            // If a resolution change is debouncing, pause capture cleanly (never encode stale frames).
            // Reset/extend timer if resolution changes again; cancel rebuild if it snaps back!
            let skip_capture_for_debounce = if need_full_rebuild_reason.is_some() {
                true
            } else if let Some((pending_res, stable_since, ref reason)) = pending_rebuild.clone() {
                let cur_res = capturer.query_output_size().ok().unwrap_or(pending_res);
                if cur_res == capturer.dimensions() {
                    if let Ok(true) = capturer.reacquire_duplication() {
                        println!(
                            "[flux-pipeline] Resolution returned to {}x{} within debounce; skipped rebuild.",
                            cur_res.0, cur_res.1
                        );
                        pending_rebuild = None;
                        consecutive_reacquire_errs = 0;
                        false
                    } else {
                        thread::sleep(Duration::from_millis(80));
                        true
                    }
                } else if cur_res != pending_res {
                    println!(
                        "[flux-pipeline] Resolution shifted again ({}x{} -> {}x{}); extending debounce.",
                        pending_res.0, pending_res.1, cur_res.0, cur_res.1
                    );
                    pending_rebuild = Some((cur_res, Instant::now(), reason.clone()));
                    thread::sleep(Duration::from_millis(80));
                    true
                } else if stable_since.elapsed() >= RES_DEBOUNCE {
                    pending_rebuild = None;
                    need_full_rebuild_reason = Some(reason.clone());
                    true
                } else {
                    thread::sleep(Duration::from_millis(80));
                    true
                }
            } else {
                false
            };

            let active_mode = shared_config
                .lock()
                .map(|c| resolve_active_capture_mode(&c))
                .unwrap_or(ActiveCaptureMode::Display);

            let packets_opt = match active_mode {
                ActiveCaptureMode::Window(ref win_label) => {
                    if last_logged_win != *win_label {
                        println!("[flux-capture] Switching to GPU WGC Window Capture: '{win_label}'");
                        last_logged_win = win_label.clone();
                        // Immediately clear stale Display Capture pixels from preview SHM!
                        if let Some(ref mut pw) = preview_writer {
                            pw.clear();
                        }
                    }
                    if wgc_capturer.is_none() {
                        wgc_capturer = crate::capture::wgc::WgcWindowCapturer::new(capturer.d3d_device(), config.fps)
                            .map_err(|e| eprintln!("[flux-wgc] WgcWindowCapturer init failed: {e:#}"))
                            .ok();
                    }
                    let p_opt = if want_preview {
                        preview_writer.as_mut()
                    } else {
                        None
                    };
                    if let Some(ref mut wgc) = wgc_capturer {
                        match wgc.acquire_gpu_frame(win_label) {
                            Ok(Some((wgc_frame, wgc_tex, sw, sh))) => {
                                if p_opt.is_some() {
                                    last_preview_write = Instant::now();
                                }
                                let t_blt = Instant::now();
                                let blt_out = capturer.convert_gpu_bgra_to_nv12(&wgc_tex, sw, sh, p_opt);
                                tel_blt_us += t_blt.elapsed().as_micros() as u64;
                                // Explicitly drop WGC frame now that VideoProcessorBlt finished.
                                drop(wgc_frame);
                                match blt_out {
                                    Ok(Some(nv12_frame)) => {
                                        let t_enc = Instant::now();
                                        let enc_out = encoder.encode_nv12_frame(&nv12_frame, pts_ms);
                                        tel_enc_us += t_enc.elapsed().as_micros() as u64;
                                        match enc_out {
                                            Ok(packets) => {
                                                tel_frames += 1;
                                                Some(packets)
                                            }
                                            Err(e) => {
                                                eprintln!("[flux-enc] wgc encode error: {e:#}");
                                                None
                                            }
                                        }
                                    }
                                    Ok(None) => encoder.drain_pending_outputs(pts_ms).ok().filter(|p| !p.is_empty()),
                                    Err(e) => {
                                        if last_dxgi_err_log.elapsed() >= Duration::from_secs(2) {
                                            eprintln!("[flux-wgc] convert_gpu_bgra_to_nv12 error: {e:#}");
                                            last_dxgi_err_log = Instant::now();
                                        }
                                        None
                                    }
                                }
                            }
                            Ok(None) => encoder.drain_pending_outputs(pts_ms).ok().filter(|p| !p.is_empty()),
                            Err(e) => {
                                if last_dxgi_err_log.elapsed() >= Duration::from_secs(2) {
                                    eprintln!("[flux-wgc] acquire_gpu_frame error: {e:#}");
                                    last_dxgi_err_log = Instant::now();
                                }
                                None
                            }
                        }
                    } else {
                        None
                    }
                }
                ActiveCaptureMode::SolidColor(bgr) => {
                    if !last_logged_win.is_empty() {
                        if let Some(ref mut wgc) = wgc_capturer {
                            wgc.stop();
                        }
                        if let Some(ref mut pw) = preview_writer {
                            pw.clear();
                        }
                        last_logged_win.clear();
                    }
                    let (cw_out, ch_out) = capturer.dimensions();
                    let need = (cw_out as usize) * (ch_out as usize) * 4;
                    if solid_bgra_buf.len() != need {
                        solid_bgra_buf.resize(need, 0xFF);
                    }
                    for px in solid_bgra_buf.chunks_exact_mut(4) {
                        px[0] = bgr[0];
                        px[1] = bgr[1];
                        px[2] = bgr[2];
                        px[3] = 0xFF;
                    }
                    let p_opt = if want_preview { preview_writer.as_mut() } else { None };
                    if p_opt.is_some() {
                        last_preview_write = Instant::now();
                    }
                    match capturer.upload_bgra_to_nv12(&solid_bgra_buf, p_opt) {
                        Ok(Some(nv12_frame)) => encoder.encode_nv12_frame(&nv12_frame, pts_ms).ok(),
                        _ => encoder.drain_pending_outputs(pts_ms).ok().filter(|p| !p.is_empty()),
                    }
                }
                ActiveCaptureMode::Display => {
                    if !last_logged_win.is_empty() {
                        if let Some(ref mut wgc) = wgc_capturer {
                            wgc.stop();
                        }
                        if let Some(ref mut pw) = preview_writer {
                            pw.clear();
                        }
                        println!("[flux-capture] Switched back to Display Capture");
                        last_logged_win.clear();
                    }
                    if skip_capture_for_debounce {
                        None
                    } else {
                let p_opt = if want_preview {
                    preview_writer.as_mut()
                } else {
                    None
                };
                if p_opt.is_some() {
                    last_preview_write = Instant::now();
                }
                let t_blt = Instant::now();
                let dxgi_out = capturer.acquire_nv12_gpu_frame(frame_budget_ms, p_opt);
                tel_blt_us += t_blt.elapsed().as_micros() as u64;
                match dxgi_out {
                Ok(Some(nv12_frame)) => {
                    let t_enc = Instant::now();
                    let enc_out = encoder.encode_nv12_frame(&nv12_frame, pts_ms);
                    tel_enc_us += t_enc.elapsed().as_micros() as u64;
                    match enc_out {
                        Ok(packets) => {
                            capturer.release_frame();
                            tel_frames += 1;
                            recover_backoff_ms = 250;
                            consecutive_reacquire_errs = 0;
                            if awaiting_post_rebuild_frame && !packets.is_empty() {
                                println!(
                                    "[flux-pipeline] Post-rebuild first frame encoded OK ({}x{}, pts={}ms, pkts={})",
                                    capturer.dimensions().0,
                                    capturer.dimensions().1,
                                    pts_ms,
                                    packets.len()
                                );
                                awaiting_post_rebuild_frame = false;
                            }
                            Some(packets)
                        }
                        Err(e) => {
                            capturer.release_frame();
                            eprintln!("[flux-enc] encode_nv12_frame error: {e:#}");
                            need_full_rebuild_reason = Some(format!("encoder error: {e}"));
                            None
                        }
                    }
                }
                Ok(None) => {
                    // Always pump ready async outputs even when DXGI is static or ring is full
                    // so NVENC finishes & releases in-flight input samples promptly.
                    match encoder.drain_pending_outputs(pts_ms) {
                        Ok(packets) => {
                            if awaiting_post_rebuild_frame && !packets.is_empty() {
                                println!(
                                    "[flux-pipeline] Post-rebuild first frame encoded OK ({}x{}, pts={}ms, pkts={})",
                                    capturer.dimensions().0,
                                    capturer.dimensions().1,
                                    pts_ms,
                                    packets.len()
                                );
                                awaiting_post_rebuild_frame = false;
                            }
                            if packets.is_empty() { None } else { Some(packets) }
                        }
                        Err(e) => {
                            eprintln!("[flux-enc] drain_pending_outputs error: {e:#}");
                            need_full_rebuild_reason = Some(format!("encoder drain error: {e}"));
                            None
                        }
                    }
                }
                Err(e) => {
                    let should_log = last_dxgi_err_log.elapsed() >= Duration::from_secs(2);
                    if should_log {
                        eprintln!("[flux-dxgi] Capture error: {e:#}");
                        last_dxgi_err_log = Instant::now();
                    }

                    // 1. Cheap path: recreate only IDXGIOutputDuplication if resolution is unchanged.
                    // Only escalate after 3 consecutive *error -> reacquire Ok(true)* cycles without
                    // a single delivered frame (static desktop Ok(None) never increments this counter).
                    match capturer.reacquire_duplication() {
                        Ok(true) => {
                            consecutive_reacquire_errs += 1;
                            if consecutive_reacquire_errs >= 3 {
                                consecutive_reacquire_errs = 0;
                                need_full_rebuild_reason = Some(format!(
                                    "reacquire returned Ok(true) 3x without producing a frame (last err: {e})"
                                ));
                            } else {
                                if should_log {
                                    println!(
                                        "[flux-dxgi] Reacquired duplication on existing device ({}x{}, attempt {consecutive_reacquire_errs}/3)",
                                        capturer.dimensions().0,
                                        capturer.dimensions().1
                                    );
                                }
                                thread::sleep(Duration::from_millis(100));
                            }
                        }
                        Ok(false) => {
                            consecutive_reacquire_errs = 0;
                            let target_res = capturer.query_output_size().ok().unwrap_or((0, 0));
                            println!(
                                "[flux-pipeline] Resolution change detected ({}x{} -> {}x{}); debouncing {}ms.",
                                capturer.dimensions().0,
                                capturer.dimensions().1,
                                target_res.0,
                                target_res.1,
                                RES_DEBOUNCE.as_millis()
                            );
                            pending_rebuild = Some((
                                target_res,
                                Instant::now(),
                                format!("resolution changed ({e})"),
                            ));
                        }
                        Err(re_err) => {
                            consecutive_reacquire_errs = 0;
                            need_full_rebuild_reason = Some(format!("reacquire failed: {re_err} (orig: {e})"));
                        }
                    }
                    None
                }
            }
            }
            }
            };

            if let Some(reason) = need_full_rebuild_reason {
                if rebuild_window_start.elapsed() >= Duration::from_secs(60) {
                    rebuild_window_start = Instant::now();
                    rebuilds_in_window = 0;
                }
                rebuilds_in_window += 1;
                if rebuilds_in_window > 5 {
                    eprintln!(
                        "[flux-guard] Safety circuit-breaker: {rebuilds_in_window} pipeline rebuilds in <60s; cooling off 5s to protect GPU driver."
                    );
                    thread::sleep(Duration::from_secs(5));
                    rebuild_window_start = Instant::now();
                    rebuilds_in_window = 0;
                    continue;
                }

                let (old_w, old_h) = capturer.dimensions();
                thread::sleep(Duration::from_millis(recover_backoff_ms));
                recover_backoff_ms = (recover_backoff_ms * 2).min(1000);

                // Query target resolution before tearing down the live pipeline
                let target_size = capturer.query_output_size().ok();
                if let Some((new_w, new_h)) = target_size {
                    println!(
                        "[flux-pipeline] Rebuilding capturer + encoder + ring ({old_w}x{old_h} -> {new_w}x{new_h}): {reason}"
                    );
                } else {
                    println!(
                        "[flux-pipeline] Rebuilding capturer + encoder + ring (from {old_w}x{old_h}): {reason}"
                    );
                }

                // Finalize any active continuous recording before resetting the ring
                if let Some(mut rec_writer) = continuous_file.take() {
                    if let Ok(Some(ref frag)) = ring.flush_fragment(replay_enabled.load(Ordering::Relaxed)) {
                        let _ = rec_writer.write_fragment(frag);
                    }
                    let _ = rec_writer.finalize();
                    pending_resume_recording = true;
                    println!("[flux-rec] Finalized previous recording segment for pipeline rebuild.");
                }

                encoder.flush();
                match DxgiCapturer::new(config.adapter_index, config.output_index) {
                    Ok(rebuilt_cap) => {
                        let (new_w, new_h) = rebuilt_cap.dimensions();
                        match PersistentHardwareEncoder::new(
                            rebuilt_cap.d3d_device(),
                            new_w,
                            new_h,
                            config.fps,
                            config.bitrate_kbps,
                            config.gop_secs,
                        ) {
                            Ok(rebuilt_enc) => {
                                capturer = rebuilt_cap;
                                encoder = rebuilt_enc;
                                // Drop WGC capturer so it never holds the OLD ID3D11Device!
                                wgc_capturer = None;
                                last_logged_win.clear();
                                if let Some(ref mut pw) = preview_writer {
                                    pw.clear();
                                }
                                ring.reset_for_resolution(new_w, new_h);
                                if let Ok(mut g) = shared_state.lock() {
                                    g.capture_width = new_w;
                                    g.capture_height = new_h;
                                }
                                sps_synced = false;
                                awaiting_post_rebuild_frame = true;
                                recover_backoff_ms = 250;
                                println!("[flux-pipeline] Rebuild complete ({new_w}x{new_h}); awaiting first encoded frame.");
                            }
                            Err(e) => {
                                eprintln!("[flux-pipeline] Encoder rebuild failed ({new_w}x{new_h}): {e:#}");
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("[flux-pipeline] Capturer rebuild failed: {e:#}");
                    }
                }
            }

            if let Some(packets) = packets_opt {
                if !audio_synced {
                    if let Ok(g) = audio_asc.lock() {
                        if let Some((sr, ch, ref asc)) = *g {
                            ring.set_audio_config(sr, ch, asc.clone());
                            multistream.set_audio_config(asc.clone());
                            audio_synced = true;
                        }
                    }
                }
                if !sps_synced {
                    let allow_video_only = pipeline_start.elapsed() >= Duration::from_millis(800);
                    if audio_synced || allow_video_only {
                        if let Some((sps, pps)) = encoder.sps_pps() {
                            ring.set_sps_pps(sps, pps);
                            multistream.set_sps_pps(sps.to_vec(), pps.to_vec());
                            sps_synced = true;
                            if pending_start_recording || pending_resume_recording {
                                let ts = Local::now().format("%Y-%m-%d_%H-%M-%S");
                                let suffix = if pending_resume_recording { "_res" } else { "" };
                                let fname = format!("Rec_{ts}{suffix}.mp4");
                                let rec_path = config.output_dir().join(&fname);
                                match ring.start_continuous_recording(&rec_path) {
                                    Ok(w) => {
                                        continuous_file = Some(w);
                                        let was_resume = pending_resume_recording;
                                        pending_start_recording = false;
                                        pending_resume_recording = false;
                                        if rec_started_at.is_none() {
                                            rec_started_at = Some(Instant::now());
                                        }
                                        recording_active.store(true, Ordering::SeqCst);
                                        if was_resume {
                                            println!("[flux-rec] Resumed recording on new segment: {}", rec_path.display());
                                            push_notice(&shared_state, format!("Recording resumed: {fname}"), false);
                                        } else {
                                            println!("[flux-rec] Started queued recording: {}", rec_path.display());
                                            push_notice(&shared_state, format!("Recording started: {fname}"), false);
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!("[flux-rec] Start/resume failed: {e:#}");
                                        pending_start_recording = false;
                                        pending_resume_recording = false;
                                        rec_started_at = None;
                                        recording_active.store(false, Ordering::SeqCst);
                                        push_notice(&shared_state, format!("Recording failed: {e}"), true);
                                    }
                                }
                            }
                        }
                    }
                }

                // One single NVENC bitstream fans out to Replay Ring + Continuous Recording + Multistream
                let rep_on = replay_enabled.load(Ordering::Relaxed);
                let rec_on = recording_active.load(Ordering::Relaxed);
                let live_on = streaming_active.load(Ordering::Relaxed);

                // Drain encoded AAC-LC audio frames into both fMP4 muxer & RTMP hub
                while let Ok(apkt) = audio_rx.try_recv() {
                    if sps_synced && (rep_on || rec_on) {
                        ring.push_audio_packet(&apkt);
                    }
                    if live_on {
                        multistream.broadcast_audio(&apkt);
                    }
                }

                for pkt in &packets {
                    if rep_on || rec_on {
                        if let Ok(Some(ref frag)) = ring.push_packet(pkt, rep_on) {
                            if let Some(ref mut rec_writer) = continuous_file {
                                if let Err(we) = rec_writer.write_fragment(frag) {
                                    eprintln!("[flux-rec] Disk write error: {we:#}");
                                    continuous_file = None;
                                    pending_start_recording = false;
                                    pending_resume_recording = false;
                                    rec_started_at = None;
                                    recording_active.store(false, Ordering::SeqCst);
                                    push_notice(&shared_state, format!("Recording stopped (disk error): {we}"), true);
                                }
                            }
                        }
                    }
                    if live_on {
                        multistream.broadcast(pkt);
                    }
                }
            } else {
                // Always keep AAC audio flowing into active recordings/streams even when WGC/DXGI
                // holds a static window frame!
                let rep_on = replay_enabled.load(Ordering::Relaxed);
                let rec_on = recording_active.load(Ordering::Relaxed);
                let live_on = streaming_active.load(Ordering::Relaxed);
                while let Ok(apkt) = audio_rx.try_recv() {
                    if sps_synced && (rep_on || rec_on) {
                        ring.push_audio_packet(&apkt);
                    }
                    if live_on {
                        multistream.broadcast_audio(&apkt);
                    }
                }
            }
        } else {
            // Discard stale audio packets while idle so a freshly started recording never opens
            // with seconds-old audio from before the user clicked Record.
            while audio_rx.try_recv().is_ok() {}
            thread::sleep(Duration::from_millis(100));
        }

        // Lightweight 10 Hz sync for live audio peak meter and OBS Rec/Live timers
        if last_fast_ui_sync.elapsed() >= Duration::from_millis(100) {
            let lvl = f32::from_bits(audio_level_bits.load(Ordering::Relaxed));
            let rec_s = rec_started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            let live_s = stream_started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            if let Ok(mut g) = shared_state.lock() {
                g.desktop_audio_level = lvl;
                g.recording_secs = rec_s;
                g.streaming_secs = live_s;
                g.recording_active = recording_active.load(Ordering::Relaxed);
                g.recording_pending = pending_start_recording || pending_resume_recording;
                g.streaming_active = streaming_active.load(Ordering::Relaxed);
                g.replay_enabled = replay_enabled.load(Ordering::Relaxed);
                g.preview_enabled = preview_enabled.load(Ordering::Relaxed);
                g.mic_muted = mic_muted.load(Ordering::Relaxed);
                g.desktop_muted = desktop_muted.load(Ordering::Relaxed);
                g.ring_segments = ring.fragment_count();
                g.stream_health = multistream.health_snapshot();
            }
            last_fast_ui_sync = Instant::now();
        }

        if last_telemetry.elapsed() >= Duration::from_secs(5) {
            let priv_mb = telemetry::get_private_memory_mb().unwrap_or(0.0);
            let ws_mb = telemetry::get_working_set_mb().unwrap_or(0.0);
            let cpu_pct = cpu_meter.sample_cpu_percent();
            let free_gb = telemetry::get_free_disk_gb(&config.output_dir());
            let (submitted, released) = encoder.ring_sync_stats();
            let ring_skips = capturer.ring_full_skips();
            let elapsed_s = last_telemetry.elapsed().as_secs_f64().max(0.001);
            let avg_blt_ms = if tel_frames > 0 { (tel_blt_us as f64 / tel_frames as f64) / 1000.0 } else { 0.0 };
            let avg_enc_ms = if tel_frames > 0 { (tel_enc_us as f64 / tel_frames as f64) / 1000.0 } else { 0.0 };
            let enc_fps = tel_frames as f64 / elapsed_s;
            println!(
                "[flux-telemetry] cpu={cpu_pct:.2}% ws={ws_mb:.1}MB priv={priv_mb:.1}MB fps={enc_fps:.1} blt={avg_blt_ms:.2}ms enc={avg_enc_ms:.2}ms slots_sub={submitted} slots_rel={released} in_flight={} ring_skips={ring_skips} ring_frags={}",
                submitted.saturating_sub(released),
                ring.fragment_count()
            );
            tel_frames = 0;
            tel_blt_us = 0;
            tel_enc_us = 0;

            // Disk guard: auto-pause recording if free disk drops below threshold
            if free_gb > 0.0 && free_gb < config.min_free_disk_gb && recording_active.load(Ordering::Relaxed) {
                if let Some(mut rec_writer) = continuous_file.take() {
                    if let Ok(Some(ref frag)) = ring.flush_fragment(replay_enabled.load(Ordering::Relaxed)) {
                        let _ = rec_writer.write_fragment(frag);
                    }
                    let _ = rec_writer.finalize();
                }
                pending_start_recording = false;
                pending_resume_recording = false;
                rec_started_at = None;
                recording_active.store(false, Ordering::SeqCst);
                eprintln!("[flux-guard] Low disk space ({free_gb:.2} GB) — flushed & stopped recording safely.");
                push_notice(
                    &shared_state,
                    format!("Low disk space ({free_gb:.1} GB) — recording stopped safely"),
                    true,
                );
            }

            if let Ok(mut g) = shared_state.lock() {
                g.private_ram_mb = priv_mb;
                g.working_set_mb = ws_mb;
                g.process_cpu_pct = cpu_pct;
                g.recording_active = recording_active.load(Ordering::Relaxed);
                g.recording_pending = pending_start_recording || pending_resume_recording;
                g.replay_enabled = replay_enabled.load(Ordering::Relaxed);
                g.streaming_active = streaming_active.load(Ordering::Relaxed);
                g.mic_muted = mic_muted.load(Ordering::Relaxed);
                g.desktop_muted = desktop_muted.load(Ordering::Relaxed);
                g.ring_segments = ring.fragment_count();
                g.dropped_frames_total = multistream.total_dropped();
                g.free_disk_gb = free_gb;
                g.stream_health = multistream.health_snapshot();
            }
            last_telemetry = Instant::now();
        }
    }

    if let Some(mut rec_writer) = continuous_file.take() {
        if let Ok(Some(ref frag)) = ring.flush_fragment(replay_enabled.load(Ordering::Relaxed)) {
            let _ = rec_writer.write_fragment(frag);
        }
        let _ = rec_writer.finalize();
    }
    for h in stitch_handles {
        let _ = h.join();
    }
    multistream.stop();
    overlay_ctrl.kill_if_running();
    encoder.flush();
    Ok(())
}
