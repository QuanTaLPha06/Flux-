pub mod h264;
pub mod pool;

use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const PIPE_NAME: &str = r"\\.\pipe\flux_daemon_v1";
pub const PREVIEW_SHM_NAME: &str = r"Local\FluxPreviewFrameV1";
pub const PREVIEW_MAGIC: u32 = 0x5855_4C46; // "FLUX"
pub const PREVIEW_MAX_W: u32 = 960;
pub const PREVIEW_MAX_H: u32 = 540;
pub const PREVIEW_HEADER_BYTES: usize = 32;
pub const PREVIEW_SHM_BYTES: usize =
    PREVIEW_HEADER_BYTES + (PREVIEW_MAX_W * PREVIEW_MAX_H * 4) as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamPlatform {
    Twitch,
    YouTube,
    Kick,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    DisplayCapture,
    WindowCapture,
    GameCapture,
    AudioOutputCapture,
    AudioInputCapture,
    TextOverlay,
    ImageOverlay,
    ColorSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverlayAnchor {
    Full,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Center,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceItem {
    pub id: String,
    pub name: String,
    pub kind: SourceKind,
    pub visible: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub target_index: u32,
    #[serde(default)]
    pub target_label: String,
    #[serde(default = "default_anchor")]
    pub anchor: OverlayAnchor,
    #[serde(default = "default_color_hex")]
    pub color_hex: String,
    #[serde(default = "default_scale_pct")]
    pub scale_pct: u32,
}

fn default_anchor() -> OverlayAnchor {
    OverlayAnchor::Full
}
fn default_color_hex() -> String {
    "#0D1218".into()
}
fn default_scale_pct() -> u32 {
    100
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SceneConfig {
    pub name: String,
    pub sources: Vec<SourceItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnumeratedSources {
    pub displays: Vec<String>,
    pub windows: Vec<String>,
    pub audio_outputs: Vec<String>,
    pub audio_inputs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamTargetConfig {
    pub name: String,
    pub platform: StreamPlatform,
    pub ingest_url: String,
    pub stream_key: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamTargetHealth {
    pub name: String,
    pub platform: StreamPlatform,
    pub connected: bool,
    pub kbps_out: u32,
    pub dropped_frames: u64,
    pub last_error: Option<String>,
}

/// Zero-copy encoded bitstream packet shared across Native fMP4 Ring, Recorder, and Multistreamer.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub pts_ms: u64,
    pub dts_ms: u64,
    pub duration_ms: u32,
    pub is_keyframe: bool,
    pub codec: VideoCodec,
    pub data: Arc<[u8]>,
}

/// Zero-copy encoded AAC-LC raw access unit (no ADTS header).
#[derive(Debug, Clone)]
pub struct EncodedAudioPacket {
    pub pts_ms: u64,
    pub duration_samples: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub data: Arc<[u8]>,
}

/// ISO/IEC 14496-3 AudioSpecificConfig (2 bytes) for AAC-LC (object type 2).
pub fn build_aac_audio_specific_config(sample_rate: u32, channels: u16) -> [u8; 2] {
    let sr_idx: u8 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        _ => 3, // default 48 kHz
    };
    let ch = (channels as u8).clamp(1, 8);
    // 5 bits object type (2 = AAC-LC), 4 bits sample rate index, 4 bits channel config, 3 bits 0
    let b0 = (2 << 3) | (sr_idx >> 1);
    let b1 = ((sr_idx & 1) << 7) | (ch << 3);
    [b0, b1]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStateSnapshot {
    pub replay_enabled: bool,
    pub recording_active: bool,
    pub streaming_active: bool,
    pub mic_muted: bool,
    pub desktop_muted: bool,
    #[serde(default)]
    pub preview_enabled: bool,
    #[serde(default)]
    pub desktop_audio_level: f32,
    #[serde(default)]
    pub recording_secs: u64,
    #[serde(default)]
    pub streaming_secs: u64,
    #[serde(default)]
    pub capture_width: u32,
    #[serde(default)]
    pub capture_height: u32,
    pub replay_seconds: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub private_ram_mb: f64,
    pub working_set_mb: f64,
    pub process_cpu_pct: f64,
    pub ring_segments: usize,
    pub dropped_frames_total: u64,
    pub free_disk_gb: f64,
    pub stream_health: Vec<StreamTargetHealth>,
    #[serde(default)]
    pub recording_pending: bool,
    #[serde(default)]
    pub last_notice: String,
    #[serde(default)]
    pub last_notice_is_error: bool,
    #[serde(default)]
    pub last_notice_seq: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfigSnapshot {
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub replay_duration_secs: u32,
    pub gop_secs: u32,
    #[serde(default)]
    pub output_index: u32,
    pub output_folder: String,
    #[serde(default)]
    pub config_path: String,
    #[serde(default)]
    pub multistream_mode: bool,
    #[serde(default = "default_primary_stream_index")]
    pub primary_stream_index: usize,
    #[serde(default)]
    pub google_oauth_client_id: String,
    #[serde(default)]
    pub youtube_channel_name: String,
    #[serde(default)]
    pub active_scene_index: usize,
    #[serde(default)]
    pub scenes: Vec<SceneConfig>,
    pub stream_targets: Vec<StreamTargetConfig>,
}

fn default_primary_stream_index() -> usize {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd")]
pub enum IpcRequest {
    GetStatus,
    GetConfig,
    SaveReplay,
    ToggleReplay,
    ToggleRecording,
    ToggleMultistream,
    ToggleMicMute,
    ToggleDesktopMute,
    SetPreviewEnabled { enabled: bool },
    SetCaptureOutput { output_index: u32 },
    SetReplaySeconds { seconds: u32 },
    SetStreamTarget {
        index: usize,
        enabled: bool,
        ingest_url: String,
        stream_key: String,
    },
    SetStreamMode {
        multistream: bool,
        primary_index: usize,
    },
    SetGoogleOAuthClient {
        client_id: String,
        client_secret: String,
    },
    LinkYouTubeAccount,
    UnlinkYouTubeAccount,
    ListAvailableSources,
    SelectScene { index: usize },
    AddScene { name: String },
    RemoveScene { index: usize },
    AddSource { source: SourceItem },
    RemoveSource { source_id: String },
    ToggleSourceVisible { source_id: String },
    ToggleSourceLocked { source_id: String },
    MoveSourceOrder { source_id: String, delta: i32 },
    UpdateSource { source: SourceItem },
    SetEncoderSettings {
        fps: u32,
        bitrate_kbps: u32,
    },
    Ping,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum IpcResponse {
    Status(DaemonStateSnapshot),
    Config(DaemonConfigSnapshot),
    AvailableSources(EnumeratedSources),
    Ack { ok: bool, message: String },
    Error { message: String },
}
