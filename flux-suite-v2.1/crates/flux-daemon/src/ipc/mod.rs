use anyhow::Result;
use crossbeam_channel::Sender;
use flux_protocol::{
    DaemonConfigSnapshot, DaemonStateSnapshot, IpcRequest, IpcResponse, PIPE_NAME,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex,
};
use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED};
use windows::Win32::Storage::FileSystem::{
    FlushFileBuffers, ReadFile, WriteFile, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE,
    PIPE_TYPE_MESSAGE, PIPE_WAIT,
};

use crate::config::AppConfig;
use crate::hotkeys::DaemonCommand;

pub struct IpcServer {
    running: Arc<AtomicBool>,
    state: Arc<Mutex<DaemonStateSnapshot>>,
    config: Arc<Mutex<AppConfig>>,
    last_viewer_ping_ms: Arc<AtomicU64>,
    epoch: std::time::Instant,
    cmd_tx: Sender<DaemonCommand>,
}

impl IpcServer {
    pub fn new(
        running: Arc<AtomicBool>,
        state: Arc<Mutex<DaemonStateSnapshot>>,
        config: Arc<Mutex<AppConfig>>,
        last_viewer_ping_ms: Arc<AtomicU64>,
        epoch: std::time::Instant,
        cmd_tx: Sender<DaemonCommand>,
    ) -> Self {
        Self {
            running,
            state,
            config,
            last_viewer_ping_ms,
            epoch,
            cmd_tx,
        }
    }

    pub fn run(&self) -> Result<()> {
        let pipe_hstr = HSTRING::from(PIPE_NAME);
        while self.running.load(Ordering::Relaxed) {
            unsafe {
                let handle = CreateNamedPipeW(
                    &pipe_hstr,
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
                    4,
                    65536,
                    65536,
                    0,
                    None,
                );
                if handle.is_invalid() {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    continue;
                }

                let connected = match ConnectNamedPipe(handle, None) {
                    Ok(()) => true,
                    Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => true,
                    Err(e) => {
                        eprintln!(
                            "[flux-ipc] ConnectNamedPipe error: {e} (0x{:08X})",
                            e.code().0 as u32
                        );
                        false
                    }
                };
                if connected {
                    if !self.running.load(Ordering::Relaxed) {
                        let _ = DisconnectNamedPipe(handle);
                        let _ = CloseHandle(handle);
                        break;
                    }
                    let mut buf = vec![0u8; 65536];
                    let mut bytes_read = 0u32;
                    if ReadFile(handle, Some(&mut buf), Some(&mut bytes_read), None).is_ok()
                        && bytes_read > 0
                    {
                        let req_str = String::from_utf8_lossy(&buf[..bytes_read as usize]);
                        let resp = self.dispatch(&req_str);
                        let resp_json = serde_json::to_string(&resp).unwrap_or_default();
                        let mut written = 0u32;
                        let _ = WriteFile(
                            handle,
                            Some(resp_json.as_bytes()),
                            Some(&mut written),
                            None,
                        );
                        // Ensure client receives reply bytes before disconnecting pipe
                        let _ = FlushFileBuffers(handle);
                    }
                    let _ = DisconnectNamedPipe(handle);
                }
                let _ = CloseHandle(handle);
            }
        }
        Ok(())
    }

    pub fn wake_shutdown() {
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(PIPE_NAME);
    }

    fn dispatch(&self, raw: &str) -> IpcResponse {
        match serde_json::from_str::<IpcRequest>(raw.trim()) {
            Ok(IpcRequest::GetStatus) => {
                // Heartbeat: keeps GPU preview blitting active only while Flux Studio is open
                self.last_viewer_ping_ms
                    .store(self.epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
                match self.state.lock() {
                    Ok(g) => IpcResponse::Status(g.clone()),
                    Err(_) => IpcResponse::Error { message: "State lock poisoned".into() },
                }
            },
            Ok(IpcRequest::GetConfig) => match self.config.lock() {
                Ok(c) => IpcResponse::Config(DaemonConfigSnapshot {
                    fps: c.fps,
                    bitrate_kbps: c.bitrate_kbps,
                    replay_duration_secs: c.replay_duration_secs,
                    gop_secs: c.gop_secs,
                    output_index: c.output_index,
                    output_folder: c.output_folder.clone(),
                    config_path: AppConfig::config_path().to_string_lossy().to_string(),
                    multistream_mode: c.multistream_mode,
                    primary_stream_index: c.primary_stream_index,
                    google_oauth_client_id: c.google_oauth_client_id.clone(),
                    youtube_channel_name: c.youtube_channel_name.clone(),
                    active_scene_index: c.active_scene_index,
                    scenes: c.scenes.clone(),
                    stream_targets: c.stream_targets.clone(),
                }),
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::SetPreviewEnabled { enabled }) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::SetPreviewEnabled(enabled));
                if let Ok(mut st) = self.state.lock() {
                    st.preview_enabled = enabled;
                }
                IpcResponse::Ack {
                    ok: true,
                    message: if enabled { "Preview enabled".into() } else { "Preview paused (0% GPU)".into() },
                }
            }
            Ok(IpcRequest::SetCaptureOutput { output_index }) => {
                // Validate output_index against real DXGI displays so a 1-monitor user cannot
                // accidentally brick flux_config.json by selecting Display 1.
                let disp_count = crate::sources::display_count().max(1);
                if output_index >= disp_count {
                    return IpcResponse::Error {
                        message: format!("Display {output_index} not found ({disp_count} display{} connected)", if disp_count == 1 { "" } else { "s" }),
                    };
                }
                if let Ok(mut c) = self.config.lock() {
                    c.output_index = output_index;
                    let idx = c.active_scene_index;
                    if let Some(sc) = c.scenes.get_mut(idx) {
                        for s in &mut sc.sources {
                            if s.kind == flux_protocol::SourceKind::DisplayCapture && s.visible {
                                s.target_index = output_index;
                                s.target_label = format!("Display {output_index}");
                            }
                        }
                    }
                    let _ = c.save();
                }
                let _ = self.cmd_tx.try_send(DaemonCommand::SetCaptureOutput(output_index));
                IpcResponse::Ack {
                    ok: true,
                    message: format!("Switched to Display {output_index}"),
                }
            }
            Ok(IpcRequest::SetStreamTarget {
                index,
                enabled,
                ingest_url,
                stream_key,
            }) => match self.config.lock() {
                Ok(mut c) => {
                    if let Some(t) = c.stream_targets.get_mut(index) {
                        t.enabled = enabled;
                        if !ingest_url.trim().is_empty() {
                            t.ingest_url = ingest_url.trim().to_string();
                        }
                        t.stream_key = stream_key;
                        let _ = c.save();
                        IpcResponse::Ack {
                            ok: true,
                            message: "Stream target saved".into(),
                        }
                    } else {
                        IpcResponse::Error {
                            message: format!("Invalid target index {index}"),
                        }
                    }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::SetStreamMode {
                multistream,
                primary_index,
            }) => match self.config.lock() {
                Ok(mut c) => {
                    c.multistream_mode = multistream;
                    if primary_index < c.stream_targets.len() {
                        c.primary_stream_index = primary_index;
                    }
                    let _ = c.save();
                    IpcResponse::Ack {
                        ok: true,
                        message: if multistream {
                            "Multistream mode enabled".into()
                        } else {
                            "Single-service mode enabled".into()
                        },
                    }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::SetGoogleOAuthClient {
                client_id,
                client_secret,
            }) => match self.config.lock() {
                Ok(mut c) => {
                    c.google_oauth_client_id = client_id.trim().to_string();
                    c.google_oauth_client_secret = client_secret.trim().to_string();
                    let _ = c.save();
                    IpcResponse::Ack {
                        ok: true,
                        message: if c.google_oauth_client_id.is_empty() {
                            "Google OAuth Client ID cleared".into()
                        } else {
                            "Google OAuth Client ID saved".into()
                        },
                    }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::LinkYouTubeAccount) => {
                let (cid, csec) = match self.config.lock() {
                    Ok(c) => (c.google_oauth_client_id.clone(), c.google_oauth_client_secret.clone()),
                    Err(_) => return IpcResponse::Error { message: "Config lock poisoned".into() },
                };
                if cid.trim().is_empty() {
                    return IpcResponse::Error {
                        message: "Add your Google OAuth Client ID in Settings first, or paste your YouTube Stream Key directly.".into(),
                    };
                }
                let cfg_ref = Arc::clone(&self.config);
                let st_ref = Arc::clone(&self.state);
                std::thread::Builder::new()
                    .name("flux-youtube-oauth".into())
                    .spawn(move || match crate::youtube_oauth::link_youtube_account(&cid, &csec) {
                        Ok(res) => {
                            if let Ok(mut c) = cfg_ref.lock() {
                                c.youtube_channel_name = res.channel_name.clone();
                                if let Some(yt) = c.stream_targets.iter_mut().find(|t| t.platform == flux_protocol::StreamPlatform::YouTube) {
                                    yt.ingest_url = res.ingest_url;
                                    yt.stream_key = res.stream_key;
                                    yt.enabled = true;
                                }
                                let _ = c.save();
                                println!("[flux-oauth] Linked YouTube channel: {}", res.channel_name);
                                crate::push_notice(&st_ref, format!("Linked YouTube: {}", res.channel_name), false);
                            }
                        }
                        Err(e) => {
                            eprintln!("[flux-oauth] YouTube link failed: {e:#}");
                            crate::push_notice(&st_ref, format!("YouTube link failed: {e}"), true);
                        }
                    })
                    .ok();
                IpcResponse::Ack {
                    ok: true,
                    message: "Opening browser for Google sign-in...".into(),
                }
            }
            Ok(IpcRequest::UnlinkYouTubeAccount) => match self.config.lock() {
                Ok(mut c) => {
                    c.youtube_channel_name.clear();
                    if let Some(yt) = c.stream_targets.iter_mut().find(|t| t.platform == flux_protocol::StreamPlatform::YouTube) {
                        yt.stream_key.clear();
                        yt.enabled = false;
                    }
                    let _ = c.save();
                    IpcResponse::Ack {
                        ok: true,
                        message: "YouTube account unlinked".into(),
                    }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::ListAvailableSources) => {
                IpcResponse::AvailableSources(crate::sources::list_available_sources())
            }
            Ok(IpcRequest::SelectScene { index }) => {
                let mut switch_disp: Option<u32> = None;
                let mut scene_name = String::new();
                let mut desk_vis: Option<bool> = None;
                let mut mic_vis: Option<bool> = None;
                if let Ok(mut c) = self.config.lock() {
                    if let Some(sc) = c.scenes.get(index) {
                        scene_name = sc.name.clone();
                        for s in &sc.sources {
                            match s.kind {
                                flux_protocol::SourceKind::DisplayCapture if s.visible => {
                                    switch_disp = Some(s.target_index);
                                }
                                flux_protocol::SourceKind::AudioOutputCapture => {
                                    desk_vis = Some(s.visible);
                                }
                                flux_protocol::SourceKind::AudioInputCapture => {
                                    mic_vis = Some(s.visible);
                                }
                                _ => {}
                            }
                        }
                        c.active_scene_index = index;
                        if let Some(d) = switch_disp {
                            c.output_index = d;
                        }
                        let _ = c.save();
                    } else {
                        return IpcResponse::Error { message: "Invalid scene index".into() };
                    }
                }
                if let Some(d) = switch_disp {
                    let _ = self.cmd_tx.try_send(DaemonCommand::SetCaptureOutput(d));
                }
                if let Some(vis) = desk_vis {
                    if let Ok(st) = self.state.lock() {
                        if st.desktop_muted == vis {
                            let _ = self.cmd_tx.try_send(DaemonCommand::ToggleDesktopMute);
                        }
                    }
                }
                if let Some(vis) = mic_vis {
                    if let Ok(st) = self.state.lock() {
                        if st.mic_muted == vis {
                            let _ = self.cmd_tx.try_send(DaemonCommand::ToggleMicMute);
                        }
                    }
                }
                IpcResponse::Ack {
                    ok: true,
                    message: format!("Scene: {scene_name}"),
                }
            }
            Ok(IpcRequest::AddScene { name }) => match self.config.lock() {
                Ok(mut c) => {
                    let trimmed = name.trim();
                    let label = if trimmed.is_empty() {
                        format!("Scene {}", c.scenes.len() + 1)
                    } else {
                        trimmed.to_string()
                    };
                    let out_idx = c.output_index;
                    c.scenes.push(flux_protocol::SceneConfig {
                        name: label.clone(),
                        sources: vec![
                            flux_protocol::SourceItem {
                                id: format!("disp-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)),
                                name: "Display Capture".into(),
                                kind: flux_protocol::SourceKind::DisplayCapture,
                                visible: true,
                                locked: false,
                                target_index: out_idx,
                                target_label: format!("Display {out_idx}"),
                                anchor: flux_protocol::OverlayAnchor::Full,
                                color_hex: "#0D1218".into(),
                                scale_pct: 100,
                            },
                        ],
                    });
                    c.active_scene_index = c.scenes.len() - 1;
                    let _ = c.save();
                    IpcResponse::Ack { ok: true, message: format!("Added scene: {label}") }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::RemoveScene { index }) => {
                let mut switch_disp: Option<u32> = None;
                let mut desk_vis: Option<bool> = None;
                let mut mic_vis: Option<bool> = None;
                let removed_name = match self.config.lock() {
                    Ok(mut c) => {
                        if c.scenes.len() <= 1 {
                            return IpcResponse::Error { message: "Keep at least one scene".into() };
                        }
                        if index < c.scenes.len() {
                            let removed = c.scenes.remove(index);
                            if c.active_scene_index >= c.scenes.len() {
                                c.active_scene_index = c.scenes.len() - 1;
                            }
                            if let Some(sc) = c.scenes.get(c.active_scene_index) {
                                for s in &sc.sources {
                                    match s.kind {
                                        flux_protocol::SourceKind::DisplayCapture if s.visible => {
                                            switch_disp = Some(s.target_index);
                                        }
                                        flux_protocol::SourceKind::AudioOutputCapture => {
                                            desk_vis = Some(s.visible);
                                        }
                                        flux_protocol::SourceKind::AudioInputCapture => {
                                            mic_vis = Some(s.visible);
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            if let Some(d) = switch_disp {
                                c.output_index = d;
                            }
                            let _ = c.save();
                            removed.name
                        } else {
                            return IpcResponse::Error { message: "Invalid scene index".into() };
                        }
                    }
                    Err(_) => return IpcResponse::Error { message: "Config lock poisoned".into() },
                };
                if let Some(d) = switch_disp {
                    let _ = self.cmd_tx.try_send(DaemonCommand::SetCaptureOutput(d));
                }
                if let Some(vis) = desk_vis {
                    if let Ok(st) = self.state.lock() {
                        if st.desktop_muted == vis {
                            let _ = self.cmd_tx.try_send(DaemonCommand::ToggleDesktopMute);
                        }
                    }
                }
                if let Some(vis) = mic_vis {
                    if let Ok(st) = self.state.lock() {
                        if st.mic_muted == vis {
                            let _ = self.cmd_tx.try_send(DaemonCommand::ToggleMicMute);
                        }
                    }
                }
                IpcResponse::Ack { ok: true, message: format!("Removed scene: {removed_name}") }
            }
            Ok(IpcRequest::AddSource { source }) => {
                let mut switch_disp = None;
                let msg = match self.config.lock() {
                    Ok(mut c) => {
                        let idx = c.active_scene_index;
                        let new_disp = (source.kind == flux_protocol::SourceKind::DisplayCapture && source.visible)
                            .then_some(source.target_index);
                        let label = source.name.clone();
                        if let Some(sc) = c.scenes.get_mut(idx) {
                            sc.sources.push(source);
                            if let Some(d) = new_disp {
                                switch_disp = Some(d);
                                c.output_index = d;
                            }
                            let _ = c.save();
                            format!("Added source: {label}")
                        } else {
                            return IpcResponse::Error { message: "No active scene".into() };
                        }
                    }
                    Err(_) => return IpcResponse::Error { message: "Config lock poisoned".into() },
                };
                if let Some(d) = switch_disp {
                    let _ = self.cmd_tx.try_send(DaemonCommand::SetCaptureOutput(d));
                }
                IpcResponse::Ack { ok: true, message: msg }
            }
            Ok(IpcRequest::RemoveSource { source_id }) => match self.config.lock() {
                Ok(mut c) => {
                    let idx = c.active_scene_index;
                    if let Some(sc) = c.scenes.get_mut(idx) {
                        sc.sources.retain(|s| s.id != source_id);
                        let _ = c.save();
                        IpcResponse::Ack { ok: true, message: "Source removed".into() }
                    } else {
                        IpcResponse::Error { message: "No active scene".into() }
                    }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::ToggleSourceVisible { source_id }) => {
                let mut toggle_desk = false;
                let mut toggle_mic = false;
                let mut switch_disp = None;
                let vis_res = match self.config.lock() {
                    Ok(mut c) => {
                        let idx = c.active_scene_index;
                        let mut out_vis = false;
                        if let Some(sc) = c.scenes.get_mut(idx) {
                            if let Some(s) = sc.sources.iter_mut().find(|s| s.id == source_id) {
                                s.visible = !s.visible;
                                out_vis = s.visible;
                                match s.kind {
                                    flux_protocol::SourceKind::AudioOutputCapture => toggle_desk = true,
                                    flux_protocol::SourceKind::AudioInputCapture => toggle_mic = true,
                                    flux_protocol::SourceKind::DisplayCapture if s.visible => {
                                        switch_disp = Some(s.target_index);
                                    }
                                    _ => {}
                                }
                                let _ = c.save();
                            }
                        }
                        out_vis
                    }
                    Err(_) => return IpcResponse::Error { message: "Config lock poisoned".into() },
                };
                if toggle_desk {
                    if let Ok(st) = self.state.lock() {
                        if st.desktop_muted == vis_res {
                            let _ = self.cmd_tx.try_send(DaemonCommand::ToggleDesktopMute);
                        }
                    }
                }
                if toggle_mic {
                    if let Ok(st) = self.state.lock() {
                        if st.mic_muted == vis_res {
                            let _ = self.cmd_tx.try_send(DaemonCommand::ToggleMicMute);
                        }
                    }
                }
                if let Some(d) = switch_disp {
                    let _ = self.cmd_tx.try_send(DaemonCommand::SetCaptureOutput(d));
                }
                IpcResponse::Ack {
                    ok: true,
                    message: if vis_res { "Source shown".into() } else { "Source hidden".into() },
                }
            }
            Ok(IpcRequest::ToggleSourceLocked { source_id }) => match self.config.lock() {
                Ok(mut c) => {
                    let idx = c.active_scene_index;
                    if let Some(sc) = c.scenes.get_mut(idx) {
                        if let Some(s) = sc.sources.iter_mut().find(|s| s.id == source_id) {
                            s.locked = !s.locked;
                            let _ = c.save();
                        }
                    }
                    IpcResponse::Ack { ok: true, message: "Source lock toggled".into() }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::MoveSourceOrder { source_id, delta }) => match self.config.lock() {
                Ok(mut c) => {
                    let idx = c.active_scene_index;
                    if let Some(sc) = c.scenes.get_mut(idx) {
                        if let Some(pos) = sc.sources.iter().position(|s| s.id == source_id) {
                            let target = (pos as i32 + delta).clamp(0, sc.sources.len().saturating_sub(1) as i32) as usize;
                            if target != pos {
                                let item = sc.sources.remove(pos);
                                sc.sources.insert(target, item);
                                let _ = c.save();
                            }
                        }
                    }
                    IpcResponse::Ack { ok: true, message: "Source order updated".into() }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::UpdateSource { source }) => {
                let mut switch_disp = None;
                match self.config.lock() {
                    Ok(mut c) => {
                        let idx = c.active_scene_index;
                        let new_disp = (source.kind == flux_protocol::SourceKind::DisplayCapture && source.visible)
                            .then_some(source.target_index);
                        if let Some(sc) = c.scenes.get_mut(idx) {
                            if let Some(s) = sc.sources.iter_mut().find(|s| s.id == source.id) {
                                *s = source;
                                if let Some(d) = new_disp {
                                    switch_disp = Some(d);
                                    c.output_index = d;
                                }
                                let _ = c.save();
                            }
                        }
                    }
                    Err(_) => return IpcResponse::Error { message: "Config lock poisoned".into() },
                }
                if let Some(d) = switch_disp {
                    let _ = self.cmd_tx.try_send(DaemonCommand::SetCaptureOutput(d));
                }
                IpcResponse::Ack { ok: true, message: "Source updated".into() }
            }
            Ok(IpcRequest::SetEncoderSettings { fps, bitrate_kbps }) => match self.config.lock() {
                Ok(mut c) => {
                    c.fps = fps.clamp(15, 120);
                    c.bitrate_kbps = bitrate_kbps.clamp(1000, 100_000);
                    let _ = c.save();
                    // Do NOT mutate shared_state.fps/bitrate_kbps here — status bar must report
                    // the actual running encoder values until Flux restarts and applies them.
                    IpcResponse::Ack {
                        ok: true,
                        message: "Encoder settings saved (restart Flux to apply)".into(),
                    }
                }
                Err(_) => IpcResponse::Error { message: "Config lock poisoned".into() },
            },
            Ok(IpcRequest::SaveReplay) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::SaveReplay);
                IpcResponse::Ack { ok: true, message: String::new() }
            }
            Ok(IpcRequest::ToggleReplay) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::ToggleReplay);
                IpcResponse::Ack { ok: true, message: String::new() }
            }
            Ok(IpcRequest::ToggleRecording) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::ToggleRecording);
                IpcResponse::Ack { ok: true, message: String::new() }
            }
            Ok(IpcRequest::ToggleMultistream) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::ToggleMultistream);
                IpcResponse::Ack { ok: true, message: String::new() }
            }
            Ok(IpcRequest::ToggleMicMute) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::ToggleMicMute);
                IpcResponse::Ack { ok: true, message: String::new() }
            }
            Ok(IpcRequest::ToggleDesktopMute) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::ToggleDesktopMute);
                IpcResponse::Ack { ok: true, message: String::new() }
            }
            Ok(IpcRequest::SetReplaySeconds { seconds }) => {
                let _ = self.cmd_tx.try_send(DaemonCommand::SetReplaySeconds(seconds));
                IpcResponse::Ack { ok: true, message: format!("Replay set to {seconds}s") }
            }
            Ok(IpcRequest::Ping) => IpcResponse::Ack { ok: true, message: "pong".into() },
            Err(e) => IpcResponse::Error { message: e.to_string() },
        }
    }
}
