//! Current-user Windows DPAPI secret storage for stream keys & OAuth secrets.
//! Stored on disk as `dpapi:<standard-base64>` and bound to the signed-in Windows user account.
//! Zero extra crates and zero hardcoded encryption keys.

use anyhow::{bail, Result};
use windows::Win32::Foundation::LocalFree;
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

const PREFIX: &str = "dpapi:";

/// Encrypts a plaintext secret for disk storage. Empty strings stay empty.
/// Already-encrypted strings (`dpapi:...`) are returned unchanged.
pub fn protect_secret(plain: &str) -> Result<String> {
    if plain.is_empty() || plain.starts_with(PREFIX) {
        return Ok(plain.to_string());
    }
    let bytes = plain.as_bytes();
    unsafe {
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(
            &in_blob,
            windows::core::w!("Flux Credential"),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )?;
        let enc = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let b64 = base64_encode(enc);
        let _ = LocalFree(windows::Win32::Foundation::HLOCAL(out_blob.pbData as *mut _));
        Ok(format!("{PREFIX}{b64}"))
    }
}

/// Decrypts a `dpapi:...` secret loaded from disk.
/// Legacy plaintext values pass through cleanly so upgrades never lose saved keys
/// (and get automatically encrypted on the next `AppConfig::save()`).
pub fn unprotect_secret(stored: &str) -> Result<String> {
    let Some(b64) = stored.strip_prefix(PREFIX) else {
        return Ok(stored.to_string());
    };
    let raw = base64_decode(b64)?;
    unsafe {
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: raw.len() as u32,
            pbData: raw.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(
            &in_blob,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )?;
        let dec = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
        let out = String::from_utf8(dec.to_vec())?;
        let _ = LocalFree(windows::Win32::Foundation::HLOCAL(out_blob.pbData as *mut _));
        Ok(out)
    }
}

pub fn is_protected(stored: &str) -> bool {
    stored.is_empty() || stored.starts_with(PREFIX)
}

fn base64_encode(data: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(((data.len() + 2) / 3) * 4);
    let mut i = 0;
    while i < data.len() {
        let b0 = data[i] as u32;
        let b1 = if i + 1 < data.len() { data[i + 1] as u32 } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((n >> 18) & 63) as usize] as char);
        out.push(TBL[((n >> 12) & 63) as usize] as char);
        out.push(if i + 1 < data.len() { TBL[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if i + 2 < data.len() { TBL[(n & 63) as usize] as char } else { '=' });
        i += 3;
    }
    out
}

fn base64_decode(s: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        bail!("Invalid DPAPI base64 length");
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0]).ok_or_else(|| anyhow::anyhow!("Invalid base64 char"))?;
        let b = val(chunk[1]).ok_or_else(|| anyhow::anyhow!("Invalid base64 char"))?;
        let c = if chunk[2] == b'=' { None } else { Some(val(chunk[2]).ok_or_else(|| anyhow::anyhow!("Invalid base64 char"))?) };
        let d = if chunk[3] == b'=' { None } else { Some(val(chunk[3]).ok_or_else(|| anyhow::anyhow!("Invalid base64 char"))?) };
        let n = (a << 18) | (b << 12) | (c.unwrap_or(0) << 6) | d.unwrap_or(0);
        out.push(((n >> 16) & 0xFF) as u8);
        if c.is_some() {
            out.push(((n >> 8) & 0xFF) as u8);
        }
        if d.is_some() {
            out.push((n & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip() {
        let secret = "live_123456789_super_secret_key!";
        let enc = protect_secret(secret).expect("protect failed");
        assert!(enc.starts_with(PREFIX));
        assert!(!enc.contains("super_secret"));
        let dec = unprotect_secret(&enc).expect("unprotect failed");
        assert_eq!(dec, secret);
    }

    #[test]
    fn legacy_plaintext_passthrough() {
        assert_eq!(unprotect_secret("plain_key").unwrap(), "plain_key");
        assert_eq!(protect_secret("").unwrap(), "");
    }
}
