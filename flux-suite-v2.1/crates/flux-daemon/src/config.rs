use anyhow::{Context, Result};
use flux_protocol::{OverlayAnchor, SceneConfig, SourceItem, SourceKind, StreamPlatform, StreamTargetConfig};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

fn default_primary_stream_index() -> usize {
    1 // YouTube default for OBS-style single-stream UX
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub adapter_index: u32,
    pub output_index: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub replay_enabled_on_start: bool,
    pub replay_duration_secs: u32,
    pub gop_secs: u32,
    pub min_free_disk_gb: f64,
    pub output_folder: String,
    pub ring_folder: String,
    #[serde(default)]
    pub multistream_mode: bool,
    #[serde(default = "default_primary_stream_index")]
    pub primary_stream_index: usize,
    #[serde(default)]
    pub google_oauth_client_id: String,
    #[serde(default)]
    pub google_oauth_client_secret: String,
    #[serde(default)]
    pub youtube_channel_name: String,
    #[serde(default)]
    pub active_scene_index: usize,
    #[serde(default)]
    pub scenes: Vec<SceneConfig>,
    pub stream_targets: Vec<StreamTargetConfig>,
}

pub fn default_scenes() -> Vec<SceneConfig> {
    vec![
        SceneConfig {
            name: "Gameplay".into(),
            sources: vec![
                SourceItem {
                    id: "disp-0".into(),
                    name: "Display Capture".into(),
                    kind: SourceKind::DisplayCapture,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "Display 0".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#0D1218".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "game-0".into(),
                    name: "Game Capture".into(),
                    kind: SourceKind::GameCapture,
                    visible: false,
                    locked: false,
                    target_index: 0,
                    target_label: "Auto Foreground".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#0D1218".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "aud-out-0".into(),
                    name: "Desktop Audio".into(),
                    kind: SourceKind::AudioOutputCapture,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "Default Output".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "aud-in-0".into(),
                    name: "Microphone".into(),
                    kind: SourceKind::AudioInputCapture,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "Default Mic".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 100,
                },
            ],
        },
        SceneConfig {
            name: "Just Chatting".into(),
            sources: vec![
                SourceItem {
                    id: "jc-disp".into(),
                    name: "Display Capture".into(),
                    kind: SourceKind::DisplayCapture,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "Display 0".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#0D1218".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "jc-text".into(),
                    name: "Chatting Badge".into(),
                    kind: SourceKind::TextOverlay,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "JUST CHATTING".into(),
                    anchor: OverlayAnchor::TopLeft,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "jc-aud-out".into(),
                    name: "Desktop Audio".into(),
                    kind: SourceKind::AudioOutputCapture,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "Default Output".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "jc-aud-in".into(),
                    name: "Microphone".into(),
                    kind: SourceKind::AudioInputCapture,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "Default Mic".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 100,
                },
            ],
        },
        SceneConfig {
            name: "Starting Soon".into(),
            sources: vec![
                SourceItem {
                    id: "ss-bg".into(),
                    name: "Background Color".into(),
                    kind: SourceKind::ColorSource,
                    visible: true,
                    locked: true,
                    target_index: 0,
                    target_label: "Obsidian Slate".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#0B1117".into(),
                    scale_pct: 100,
                },
                SourceItem {
                    id: "ss-title".into(),
                    name: "Banner Text".into(),
                    kind: SourceKind::TextOverlay,
                    visible: true,
                    locked: false,
                    target_index: 0,
                    target_label: "STARTING SOON".into(),
                    anchor: OverlayAnchor::Center,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 150,
                },
                SourceItem {
                    id: "ss-aud".into(),
                    name: "Desktop Audio".into(),
                    kind: SourceKind::AudioOutputCapture,
                    visible: false,
                    locked: false,
                    target_index: 0,
                    target_label: "Default Output".into(),
                    anchor: OverlayAnchor::Full,
                    color_hex: "#2CE57A".into(),
                    scale_pct: 100,
                },
            ],
        },
    ]
}

impl Default for AppConfig {
    fn default() -> Self {
        let user_profile = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".to_string());
        let local_app_data = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".to_string());

        Self {
            adapter_index: 0,
            output_index: 0,
            fps: 60,
            bitrate_kbps: 15_000,
            replay_enabled_on_start: true,
            replay_duration_secs: 30,
            gop_secs: 2,
            min_free_disk_gb: 2.0,
            output_folder: format!(r"{user_profile}\Videos\Flux"),
            ring_folder: format!(r"{local_app_data}\Flux\ring"),
            multistream_mode: false,
            primary_stream_index: 1,
            google_oauth_client_id: String::new(),
            google_oauth_client_secret: String::new(),
            youtube_channel_name: String::new(),
            active_scene_index: 0,
            scenes: default_scenes(),
            stream_targets: vec![
                StreamTargetConfig {
                    name: "Twitch".into(),
                    platform: StreamPlatform::Twitch,
                    ingest_url: "rtmp://live.twitch.tv/app".into(),
                    stream_key: String::new(),
                    enabled: false,
                },
                StreamTargetConfig {
                    name: "YouTube".into(),
                    platform: StreamPlatform::YouTube,
                    ingest_url: "rtmp://a.rtmp.youtube.com/live2".into(),
                    stream_key: String::new(),
                    enabled: false,
                },
                StreamTargetConfig {
                    name: "Kick".into(),
                    platform: StreamPlatform::Kick,
                    ingest_url: "rtmps://fa723fc1b171.global-contribute.live-video.net:443/app".into(),
                    stream_key: String::new(),
                    enabled: false,
                },
                StreamTargetConfig {
                    name: "Custom".into(),
                    platform: StreamPlatform::Custom,
                    ingest_url: "rtmp://".into(),
                    stream_key: String::new(),
                    enabled: false,
                },
            ],
        }
    }
}

impl AppConfig {
    /// Portable mode: if `flux_config.json` already exists in CWD, keep using it.
    /// Installed mode (e.g. Program Files): store in `%LOCALAPPDATA%\Flux\flux_config.json`.
    pub fn config_path() -> PathBuf {
        let portable = PathBuf::from("flux_config.json");
        if portable.exists() {
            return portable;
        }
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            let dir = PathBuf::from(local_app_data).join("Flux");
            let _ = fs::create_dir_all(&dir);
            return dir.join("flux_config.json");
        }
        portable
    }

    pub fn load_or_create() -> Result<Self> {
        let path = Self::config_path();
        if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let clean = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            let mut cfg: Self = serde_json::from_str(clean)?;
            cfg.ensure_custom_slot();
            // Detect legacy plaintext secrets so we immediately migrate them to DPAPI on disk
            let had_plaintext = !crate::secrets::is_protected(&cfg.google_oauth_client_secret)
                || cfg.stream_targets.iter().any(|t| !crate::secrets::is_protected(&t.stream_key));
            cfg.google_oauth_client_secret =
                crate::secrets::unprotect_secret(&cfg.google_oauth_client_secret).unwrap_or_default();
            for t in &mut cfg.stream_targets {
                t.stream_key = crate::secrets::unprotect_secret(&t.stream_key).unwrap_or_default();
            }
            if had_plaintext {
                let _ = cfg.save();
            }
            return Ok(cfg);
        }
        let cfg = Self::default();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        fs::write(&path, serde_json::to_string_pretty(&cfg)?)?;
        Ok(cfg)
    }

    pub fn ensure_custom_slot(&mut self) {
        if !self.stream_targets.iter().any(|t| t.platform == StreamPlatform::Custom) {
            self.stream_targets.push(StreamTargetConfig {
                name: "Custom".into(),
                platform: StreamPlatform::Custom,
                ingest_url: "rtmp://".into(),
                stream_key: String::new(),
                enabled: false,
            });
        }
        if self.primary_stream_index >= self.stream_targets.len() {
            self.primary_stream_index = 0;
        }
        if self.scenes.is_empty() {
            self.scenes = default_scenes();
        }
        if self.active_scene_index >= self.scenes.len() {
            self.active_scene_index = 0;
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        // Encrypt stream keys & OAuth client secret with Windows DPAPI before writing to disk
        let mut on_disk = self.clone();
        on_disk.google_oauth_client_secret =
            crate::secrets::protect_secret(&on_disk.google_oauth_client_secret)?;
        for t in &mut on_disk.stream_targets {
            t.stream_key = crate::secrets::protect_secret(&t.stream_key)?;
        }
        let data = serde_json::to_string_pretty(&on_disk)?;
        // Atomic write so a sudden crash/power loss can never leave a half-written config.
        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, &data)?;
        if fs::rename(&tmp_path, &path).is_err() {
            fs::write(&path, &data)?;
            let _ = fs::remove_file(&tmp_path);
        }
        Ok(())
    }

    pub fn output_dir(&self) -> PathBuf {
        PathBuf::from(&self.output_folder)
    }

    pub fn ring_dir(&self) -> PathBuf {
        PathBuf::from(&self.ring_folder)
    }
}
