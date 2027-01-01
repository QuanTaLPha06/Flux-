# Flux

Zero-overhead native Windows 10/11 capture, instant replay, and OBS-style streaming engine built in Rust + Win32 + DXGI + Async NVENC.

- **Website & Download:** https://flux-suite-ruby.vercel.app
- **Direct Installer:** [FluxSetup-1.1.0.exe](https://flux-suite-ruby.vercel.app/downloads/FluxSetup-1.1.0.exe) (`2.69 MB`, SHA-256 `0b74c06ee8f65a06601aec456c22cf0ae03fc386ff0987691803f7949590e8d0`)
- **Task Manager Name:** `Flux` (`Flux.exe`) and `Flux Studio` (`flux-overlay.exe`, only while open)

## Highlights
- **Active-vs-Active FiveM Benchmark (`1920Ã—1080 @ 60 fps`, RTX 5050 Laptop):**
  - **Flux** (active 60 fps Rec + Replay, 1 proc): `71.0â€“75.9 MB` WS, `109.2â€“114.2 MB` Priv, `0.40â€“0.55%` avg CPU (`0` ring skips)
  - **Flux + Studio UI open** (2 procs): `+16.2 MB` WS / `+3.9 MB` Priv
  - **NVIDIA Overlay + Helper** (6 procs, active Instant Replay): `397.5 MB` WS, `490.9 MB` Priv
  - **Full NVIDIA Stack (+4 `nvcontainer`, 10 procs):** `658.5 MB` WS, `857.3 MB` Priv
- **OBS-Style Scenes & Sources:** Multiple scenes (`Gameplay`, `Just Chatting`, `Starting Soon`) and real Win32 enumeration for Display Capture (DXGI), Window Capture (`EnumWindows`), Game Capture, Audio Output (WASAPI render), Audio Input (WASAPI mic), Text Overlay, Image Overlay, and Color Source â€” with show/hide, lock, and z-order controls.
- **OBS-Style Streaming:** Clean `Single` mode (`Twitch`, `YouTube`, `Kick`, `Custom RTMP`) with optional `Multi` simultaneous multistream switch + optional YouTube OAuth 2.0 PKCE loopback linking (requires your own Google Cloud Desktop Client ID in Settings).
- **Zero-Copy Pipeline:** DXGI â†’ 4-slot `IMFTrackedSample`-synced NV12 VRAM ring â†’ Persistent Async NVENC MFT â†’ Native fMP4 muxer (real wall-clock PTS durations) â†’ E-Core EcoQoS off-thread replay stitch.

## Build from Source (Windows)
```powershell
cd flux-suite-v2.1
cargo build --release --workspace
```

Installer script: `flux-suite-v2.1\installer\flux_setup.iss` (Inno Setup 6).

## Global Hotkeys
| Hotkey | Action |
|---|---|
| `Alt + Z` | Toggle slim overlay bar |
| `Alt + F10` | Save instant replay clip |
| `Alt + F11` | Start / stop recording |
| `Alt + F12` | Go Live / stop streaming |
| `Ctrl + Alt + Q` | Quit Flux completely |

> **Known Alpha Notes:** RTMP/RTMPS streaming is currently H.264 video only (AAC audio muxing on roadmap). The `.exe` installer is unsigned, so Windows SmartScreen may show *"Windows protected your PC"* â€” click **More info â†’ Run anyway** after verifying the SHA-256 checksum. NVIDIA Overlay also binds `Alt+Z` / `Alt+F10` by default.
