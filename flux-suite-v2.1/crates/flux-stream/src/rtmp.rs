use crate::amf0;
use crate::flv::{
    build_aac_sequence_header, build_avc_sequence_header, build_flv_audio_tag, build_flv_video_tag,
};
use crate::RtmpMediaPacket;
use anyhow::{bail, Context, Result};
use crossbeam_channel::Receiver;
use flux_protocol::{StreamTargetConfig, StreamTargetHealth};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

enum RtmpTransport {
    Plain(TcpStream),
    Tls(StreamOwned<ClientConnection, TcpStream>),
}

impl Read for RtmpTransport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            RtmpTransport::Plain(s) => s.read(buf),
            RtmpTransport::Tls(s) => s.read(buf),
        }
    }
}

impl Write for RtmpTransport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            RtmpTransport::Plain(s) => s.write(buf),
            RtmpTransport::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            RtmpTransport::Plain(s) => s.flush(),
            RtmpTransport::Tls(s) => s.flush(),
        }
    }
}

fn parse_rtmp_url(url: &str) -> Result<(String, String, String, bool)> {
    let (is_tls, rest) = if let Some(r) = url.strip_prefix("rtmps://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("rtmp://") {
        (false, r)
    } else {
        bail!("Unsupported ingest scheme: {url}");
    };

    let (host_port, app) = rest.split_once('/').unwrap_or((rest, "live"));
    let host = host_port.split(':').next().unwrap_or(host_port).to_string();
    let addr = if host_port.contains(':') {
        host_port.to_string()
    } else if is_tls {
        format!("{host_port}:443")
    } else {
        format!("{host_port}:1935")
    };

    Ok((host, addr, app.trim_end_matches('/').to_string(), is_tls))
}

fn connect_transport(host: &str, addr: &str, is_tls: bool) -> Result<RtmpTransport> {
    let tcp = TcpStream::connect(addr).with_context(|| format!("TCP connect failed: {addr}"))?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
    let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));

    if !is_tls {
        return Ok(RtmpTransport::Plain(tcp));
    }

    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|_| anyhow::anyhow!("Invalid TLS hostname: {host}"))?;
    let conn = ClientConnection::new(Arc::new(tls_cfg), server_name)?;
    Ok(RtmpTransport::Tls(StreamOwned::new(conn, tcp)))
}

fn rtmp_handshake(stream: &mut RtmpTransport) -> Result<()> {
    let mut c0c1 = vec![0u8; 1 + 1536];
    c0c1[0] = 0x03;
    stream.write_all(&c0c1)?;
    stream.flush()?;

    let mut s0s1 = vec![0u8; 1 + 1536];
    stream.read_exact(&mut s0s1)?;
    if s0s1[0] != 0x03 {
        bail!("Invalid RTMP version byte: {}", s0s1[0]);
    }
    stream.write_all(&s0s1[1..])?;
    stream.flush()?;

    let mut s2 = vec![0u8; 1536];
    stream.read_exact(&mut s2)?;
    Ok(())
}

fn write_rtmp_message(
    stream: &mut RtmpTransport,
    csid: u8,
    msg_type: u8,
    msg_stream_id: u32,
    ts_ms: u32,
    payload: &[u8],
    chunk_size: usize,
) -> Result<()> {
    let len = payload.len() as u32;
    let use_ext_ts = ts_ms >= 0x00FF_FFFF;
    let ts_hdr = if use_ext_ts { 0x00FF_FFFF } else { ts_ms };
    let mut hdr = [0u8; 12];
    hdr[0] = csid; // fmt=0
    hdr[1] = ((ts_hdr >> 16) & 0xFF) as u8;
    hdr[2] = ((ts_hdr >> 8) & 0xFF) as u8;
    hdr[3] = (ts_hdr & 0xFF) as u8;
    hdr[4] = ((len >> 16) & 0xFF) as u8;
    hdr[5] = ((len >> 8) & 0xFF) as u8;
    hdr[6] = (len & 0xFF) as u8;
    hdr[7] = msg_type;
    hdr[8..12].copy_from_slice(&msg_stream_id.to_le_bytes());
    stream.write_all(&hdr)?;
    if use_ext_ts {
        stream.write_all(&ts_ms.to_be_bytes())?;
    }

    let mut offset = 0;
    while offset < payload.len() {
        if offset > 0 {
            stream.write_all(&[0xC0 | csid])?;
            if use_ext_ts {
                stream.write_all(&ts_ms.to_be_bytes())?;
            }
        }
        let end = (offset + chunk_size).min(payload.len());
        stream.write_all(&payload[offset..end])?;
        offset = end;
    }
    Ok(())
}

fn send_rtmp_publish_sequence(
    stream: &mut RtmpTransport,
    app: &str,
    tc_url: &str,
    stream_key: &str,
) -> Result<usize> {
    // Increase outgoing chunk size to 4096 bytes (dramatically reduces syscall & CPU overhead)
    let chunk_size: u32 = 4096;
    write_rtmp_message(stream, 2, 1, 0, 0, &chunk_size.to_be_bytes(), 128)?;

    let cs = chunk_size as usize;
    let connect_amf = amf0::build_connect_cmd(app, tc_url);
    write_rtmp_message(stream, 3, 20, 0, 0, &connect_amf, cs)?;
    let rel_amf = amf0::build_release_stream_cmd(stream_key);
    write_rtmp_message(stream, 3, 20, 0, 0, &rel_amf, cs)?;
    let fcp_amf = amf0::build_fcpublish_cmd(stream_key);
    write_rtmp_message(stream, 3, 20, 0, 0, &fcp_amf, cs)?;
    let create_amf = amf0::build_create_stream_cmd();
    write_rtmp_message(stream, 3, 20, 0, 0, &create_amf, cs)?;
    let pub_amf = amf0::build_publish_cmd(stream_key);
    write_rtmp_message(stream, 8, 20, 1, 0, &pub_amf, cs)?;
    stream.flush()?;
    Ok(cs)
}

pub fn run_rtmp_target_loop(
    idx: usize,
    target: StreamTargetConfig,
    rx: Receiver<RtmpMediaPacket>,
    sps_pps: Arc<Mutex<Option<(Vec<u8>, Vec<u8>)>>>,
    audio_cfg: Arc<Mutex<Option<Vec<u8>>>>,
    active: Arc<AtomicBool>,
    health: Arc<Mutex<Vec<StreamTargetHealth>>>,
) {
    let mut backoff_secs = 2u64;
    let mut avcc_scratch = Vec::with_capacity(256 * 1024);

    while active.load(Ordering::Relaxed) {
        let (host, addr, app, is_tls) = match parse_rtmp_url(&target.ingest_url) {
            Ok(p) => p,
            Err(e) => {
                set_health(&health, idx, false, 0, Some(e.to_string()));
                return;
            }
        };

        let mut transport = match connect_transport(&host, &addr, is_tls) {
            Ok(t) => t,
            Err(e) => {
                set_health(&health, idx, false, 0, Some(e.to_string()));
                std::thread::sleep(Duration::from_secs(backoff_secs));
                backoff_secs = (backoff_secs * 2).min(30);
                continue;
            }
        };

        if let Err(e) = rtmp_handshake(&mut transport) {
            set_health(&health, idx, false, 0, Some(format!("Handshake: {e}")));
            std::thread::sleep(Duration::from_secs(backoff_secs));
            backoff_secs = (backoff_secs * 2).min(30);
            continue;
        }

        let chunk_size = match send_rtmp_publish_sequence(
            &mut transport,
            &app,
            &target.ingest_url,
            &target.stream_key,
        ) {
            Ok(cs) => cs,
            Err(e) => {
                set_health(&health, idx, false, 0, Some(format!("Publish: {e}")));
                std::thread::sleep(Duration::from_secs(backoff_secs));
                continue;
            }
        };

        backoff_secs = 2;
        set_health(&health, idx, true, 0, None);

        let mut seq_hdr_sent = false;
        let mut audio_hdr_sent = false;
        let mut bytes_window: u64 = 0;
        let mut window_start = Instant::now();

        while active.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(RtmpMediaPacket::Video(pkt)) => {
                    if !seq_hdr_sent {
                        if let Ok(guard) = sps_pps.lock() {
                            if let Some((ref sps, ref pps)) = *guard {
                                let seq_tag = build_avc_sequence_header(sps, pps);
                                if let Err(e) = write_rtmp_message(
                                    &mut transport,
                                    6,
                                    9,
                                    1,
                                    0,
                                    &seq_tag,
                                    chunk_size,
                                ) {
                                    set_health(&health, idx, false, 0, Some(e.to_string()));
                                    break;
                                }
                                seq_hdr_sent = true;
                            } else {
                                continue;
                            }
                        }
                    }

                    let tag = build_flv_video_tag(&pkt, &mut avcc_scratch);
                    if let Err(e) = write_rtmp_message(
                        &mut transport,
                        6,
                        9,
                        1,
                        pkt.pts_ms as u32,
                        &tag,
                        chunk_size,
                    ) {
                        set_health(&health, idx, false, 0, Some(format!("Send: {e}")));
                        break;
                    }

                    bytes_window += tag.len() as u64;
                    if window_start.elapsed() >= Duration::from_secs(2) {
                        let kbps = ((bytes_window * 8) / 2000) as u32;
                        set_health(&health, idx, true, kbps, None);
                        bytes_window = 0;
                        window_start = Instant::now();
                    }
                }
                Ok(RtmpMediaPacket::Audio(apkt)) => {
                    if !seq_hdr_sent {
                        continue; // Send video AVC header first for strict RTMP ingest compatibility
                    }
                    if !audio_hdr_sent {
                        if let Ok(guard) = audio_cfg.lock() {
                            if let Some(ref asc) = *guard {
                                let hdr_tag = build_aac_sequence_header(asc);
                                if let Err(e) = write_rtmp_message(
                                    &mut transport,
                                    4,
                                    8,
                                    1,
                                    0,
                                    &hdr_tag,
                                    chunk_size,
                                ) {
                                    set_health(&health, idx, false, 0, Some(e.to_string()));
                                    break;
                                }
                                audio_hdr_sent = true;
                            } else {
                                continue;
                            }
                        }
                    }
                    let tag = build_flv_audio_tag(&apkt);
                    if let Err(e) = write_rtmp_message(
                        &mut transport,
                        4,
                        8,
                        1,
                        apkt.pts_ms as u32,
                        &tag,
                        chunk_size,
                    ) {
                        set_health(&health, idx, false, 0, Some(format!("Send audio: {e}")));
                        break;
                    }
                    bytes_window += tag.len() as u64;
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

fn set_health(
    health: &Arc<Mutex<Vec<StreamTargetHealth>>>,
    idx: usize,
    connected: bool,
    kbps_out: u32,
    last_error: Option<String>,
) {
    if let Ok(mut guard) = health.lock() {
        if let Some(h) = guard.get_mut(idx) {
            h.connected = connected;
            h.kbps_out = kbps_out;
            h.last_error = last_error;
        }
    }
}
