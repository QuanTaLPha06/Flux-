//! OAuth 2.0 + PKCE loopback helper for linking a Google / YouTube account.
//! Uses zero extra Rust crates: ephemeral 127.0.0.1 TcpListener + built-in Windows `curl.exe` (Schannel TLS).
//! Requires a user-supplied Google Cloud OAuth 2.0 Desktop App Client ID in Settings / `flux_config.json`.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::core::{w, HSTRING};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{HWND_TOP, SW_SHOWNORMAL};

pub struct YouTubeLinkResult {
    pub channel_name: String,
    pub ingest_url: String,
    pub stream_key: String,
}

pub fn link_youtube_account(client_id: &str, client_secret: &str) -> Result<YouTubeLinkResult> {
    let client_id = client_id.trim();
    if client_id.is_empty() {
        bail!("Set your Google OAuth Client ID in Settings first (or paste your YouTube Stream Key directly).");
    }

    let listener = TcpListener::bind("127.0.0.1:0").context("Failed to bind loopback callback")?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");

    let verifier = generate_token_string(48);
    let state = generate_token_string(24);
    let challenge = base64url_encode(&sha256(verifier.as_bytes()));

    let scope = "https://www.googleapis.com/auth/youtube.readonly";
    let auth_url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}&code_challenge={}&code_challenge_method=S256&access_type=offline&prompt=consent",
        url_encode(client_id),
        url_encode(&redirect_uri),
        url_encode(scope),
        url_encode(&state),
        url_encode(&challenge),
    );

    open_browser(&auth_url);
    let code = wait_for_oauth_code(&listener, &state, Duration::from_secs(120))?;

    // Exchange authorization code for access_token via built-in Windows curl.exe
    let mut form = format!(
        "grant_type=authorization_code&code={}&client_id={}&redirect_uri={}&code_verifier={}",
        url_encode(&code),
        url_encode(client_id),
        url_encode(&redirect_uri),
        url_encode(&verifier),
    );
    if !client_secret.trim().is_empty() {
        form.push_str(&format!("&client_secret={}", url_encode(client_secret.trim())));
    }

    let tok_json = curl_post_form("https://oauth2.googleapis.com/token", &form)?;
    let tok_val: Value = serde_json::from_str(&tok_json)
        .context("Invalid JSON returned by Google token endpoint")?;
    let access_token = tok_val
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            let err = tok_val
                .get("error_description")
                .or_else(|| tok_val.get("error"))
                .and_then(|v| v.as_str())
                .unwrap_or("missing access_token");
            anyhow::anyhow!("Google OAuth failed: {err}")
        })?;

    // 1. Fetch channel name
    let ch_raw = curl_get_bearer(
        "https://www.googleapis.com/youtube/v3/channels?part=snippet&mine=true",
        access_token,
    )?;
    let ch_val: Value = serde_json::from_str(&ch_raw).unwrap_or(Value::Null);
    let channel_name = ch_val
        .pointer("/items/0/snippet/title")
        .and_then(|v| v.as_str())
        .unwrap_or("YouTube Account")
        .to_string();

    // 2. Fetch primary YouTube Live stream ingest URL + stream key
    let st_raw = curl_get_bearer(
        "https://www.googleapis.com/youtube/v3/liveStreams?part=snippet,cdn&mine=true&maxResults=10",
        access_token,
    )?;
    let st_val: Value = serde_json::from_str(&st_raw)
        .context("Invalid JSON returned by YouTube liveStreams API")?;
    if let Some(err_msg) = st_val.pointer("/error/message").and_then(|v| v.as_str()) {
        bail!("YouTube API error: {err_msg}");
    }
    let item = st_val
        .pointer("/items/0")
        .ok_or_else(|| anyhow::anyhow!("No YouTube live stream found yet. Open YouTube Studio -> Go Live once to create your default stream key."))?;

    let ingest_url = item
        .pointer("/cdn/ingestionInfo/ingestionAddress")
        .and_then(|v| v.as_str())
        .unwrap_or("rtmp://a.rtmp.youtube.com/live2")
        .to_string();
    let stream_key = item
        .pointer("/cdn/ingestionInfo/streamName")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("YouTube stream key missing from API response"))?
        .to_string();

    Ok(YouTubeLinkResult {
        channel_name,
        ingest_url,
        stream_key,
    })
}

fn open_browser(url: &str) {
    let h = HSTRING::from(url);
    unsafe {
        let _ = ShellExecuteW(HWND_TOP, w!("open"), &h, None, None, SW_SHOWNORMAL);
    }
}

fn wait_for_oauth_code(listener: &TcpListener, expected_state: &str, timeout: Duration) -> Result<String> {
    listener.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if std::time::Instant::now() >= deadline {
            bail!("Timed out waiting for Google sign-in in browser (120s).");
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                if !path.starts_with("/callback") {
                    let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    continue;
                }
                let query = path.split_once('?').map(|(_, q)| q).unwrap_or("");
                let mut code = None;
                let mut state = None;
                let mut err = None;
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        match k {
                            "code" => code = Some(url_decode(v)),
                            "state" => state = Some(url_decode(v)),
                            "error" => err = Some(url_decode(v)),
                            _ => {}
                        }
                    }
                }

                let (ok, msg) = if let Some(e) = err {
                    (false, format!("Sign-in cancelled or failed: {e}"))
                } else if state.as_deref() != Some(expected_state) {
                    (false, "Security state mismatch — please try again from Flux.".into())
                } else if code.is_some() {
                    (true, "YouTube account linked! You can close this tab and return to Flux.".into())
                } else {
                    (false, "No authorization code received from Google.".into())
                };

                let accent = if ok { "#2CE57A" } else { "#FF453A" };
                let body = format!(
                    "<!doctype html><html><body style='background:#0B0D0F;color:#EAEAEA;font-family:Segoe UI,sans-serif;display:flex;align-items:center;justify-content:center;height:100vh;margin:0'><div style='background:#15181C;border:1px solid #2A3038;border-radius:10px;padding:32px 40px;text-align:center'><h2 style='color:{accent};margin:0 0 10px'>Flux</h2><p style='margin:0;color:#B5BDC8'>{msg}</p></div></body></html>"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();

                if ok {
                    return Ok(code.unwrap());
                } else {
                    bail!("{msg}");
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(120));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn escape_curl_cfg(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "")
        .replace('\n', "")
}

/// Passes form body (authorization code, verifier, client_secret) exclusively via `stdin`
/// using `curl.exe --config -` so secrets NEVER appear in process command-line arguments.
fn curl_post_form(url: &str, form_body: &str) -> Result<String> {
    use std::process::Stdio;
    let cfg = format!(
        "silent\nshow-error\nrequest = \"POST\"\nheader = \"Content-Type: application/x-www-form-urlencoded\"\ndata = \"{}\"\nurl = \"{}\"\n",
        escape_curl_cfg(form_body),
        escape_curl_cfg(url),
    );
    let mut child = Command::new("curl.exe")
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn Windows curl.exe")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(cfg.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("curl POST failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Passes `Authorization: Bearer <token>` exclusively via `stdin` using `curl.exe --config -`
/// so OAuth access tokens NEVER appear in process command-line arguments.
fn curl_get_bearer(url: &str, bearer: &str) -> Result<String> {
    use std::process::Stdio;
    let cfg = format!(
        "silent\nshow-error\nheader = \"Authorization: Bearer {}\"\nurl = \"{}\"\n",
        escape_curl_cfg(bearer),
        escape_curl_cfg(url),
    );
    let mut child = Command::new("curl.exe")
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to spawn Windows curl.exe")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(cfg.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("curl GET failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn generate_token_string(len: usize) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mut seed = nanos ^ (pid << 64) ^ 0x9E37_79B9_7F4A_7C15_D1B5_4A32_D192_ED03u128;
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        let idx = (seed as usize) % alphabet.len();
        out.push(alphabet[idx] as char);
    }
    out
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn base64url_encode(data: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((data.len() * 4 + 2) / 3);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() { data[i + 1] as u32 } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        if i + 1 < data.len() {
            out.push(TBL[((n >> 6) & 63) as usize] as char);
        }
        if i + 2 < data.len() {
            out.push(TBL[(n & 63) as usize] as char);
        }
        i += 3;
    }
    out
}

/// Minimal FIPS 180-4 SHA-256 for PKCE S256 challenge.
fn sha256(msg: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (msg.len() as u64) * 8;
    let mut data = msg.to_vec();
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g; g = f; f = e; e = d.wrapping_add(t1);
            d = c; c = b; b = a; a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c); h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e); h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g); h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
