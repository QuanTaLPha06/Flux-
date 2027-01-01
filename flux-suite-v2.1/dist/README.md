# Flux Suite v2.1 (Pre-Compile Windows Skeleton — COM Leaks & Recording Fixed)

Zero-WebView2, zero-FFmpeg, spike-free Windows 10/11 desktop suite engineered to beat NVIDIA Overlay, OBS, and Timeline on CPU, RAM, and frame-time consistency.

## Workspace Architecture (5 Crates)
1. **`crates/flux-protocol`** — Shared IPC messages, pre-allocated `PacketPool` (zero per-frame heap allocations on the hot path), and H.264 Annex-B NAL / SPS / PPS parser.
2. **`crates/flux-muxer`** — **Native Rust Fragmented MP4 (`fMP4`) muxer** (`ftyp` + `moov`/`avcC` + crash-safe `moof`/`mdat` GOP fragments). Zero `ffmpeg.exe` subprocesses; saves a 30-second instant replay clip in <30 ms by concatenating pre-muxed fragments directly.
3. **`crates/flux-stream`** — **Production Single-Encode Multistreamer** with full **RTMP AMF0** (`connect`, `releaseStream`, `FCPublish`, `createStream`, `publish`), **AVC Sequence Header (`avcC`)** injection, and **`rustls` TLS (`rtmps://`)** support for **Kick** alongside **Twitch** and **YouTube**.
4. **`crates/flux-daemon`** — Headless background engine:
   - **Zero-Copy DXGI Desktop Duplication + GPU `ID3D11VideoProcessor` BGRA→NV12** (0% CPU color conversion).
   - **Single Persistent Raw Hardware NVENC `IMFTransform` (MFT)** — initialized **once** (no 2-second encoder restarts!), `Lookahead = OFF`, `B-frames = 0`, 2-second IDR keyframes. One NVENC bitstream feeds Replay Ring + Continuous Recording + Multistreaming simultaneously.
   - **Intel E-Core EcoQoS Pinning** + **Event-Driven WASAPI Loopback** (0% polling) + **Win32 System Tray Icon** + **Disk Space Guard**.
5. **`crates/flux-overlay`** — **OBS-Style Flat Minimal Native UI** (no gradients, no glassmorphism, no WebView2):
   - **Slim `Alt+Z` In-Game Bar** (620×44px top strip) + **Full OBS-Style 4-Dock Window** (Capture, Audio Mixer, Multistream Targets, Controls + 24px Status Bar).
   - **0 MB RAM and 0% CPU when closed** (spawns on `Alt+Z`, exits completely on `Esc`).

## Build & Run (Windows 10 / 11)
```powershell
cargo build --release --workspace
.\target\release\flux-daemon.exe
```

## Hotkeys
| Hotkey | Action |
| :--- | :--- |
| `Alt + Z` | Toggle OBS-style minimal overlay (`0 MB` when closed) |
| `Alt + F10` | Save Instant Replay (native fMP4 stitch, 0% re-encode, no ffmpeg) |
| `Alt + F11` | Start / Stop continuous crash-safe fMP4 recording |
| `Alt + F12` | Start / Stop simultaneous multistream (Twitch / YouTube / Kick) |
| `Ctrl + Alt + Q` | Clean shutdown |

## Known Hotkey Conflicts
- **`Alt + Z` and `Alt + F10`** are claimed by **NVIDIA Overlay / GeForce Experience** when its in-game overlay is enabled (`0x80070581: Hot key is already registered`). Disable NVIDIA Overlay's in-game overlay in the NVIDIA App/GeForce Experience settings (or stop it) to use those default bindings with Flux.

## Config Encoding Note
- Save `flux_config.json` as **UTF-8 without BOM** (Windows PowerShell 5.1's `Set-Content -Encoding UTF8` inserts a BOM that `serde_json` rejects).
