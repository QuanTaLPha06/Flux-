use anyhow::Result;
use flux_protocol::{IpcRequest, IpcResponse, PIPE_NAME};
use std::fs::OpenOptions;
use std::io::{Read, Write};

pub fn send_request(req: &IpcRequest) -> Result<IpcResponse> {
    let mut pipe = OpenOptions::new().read(true).write(true).open(PIPE_NAME)?;
    pipe.write_all(&serde_json::to_vec(req)?)?;
    pipe.flush()?;
    let mut buf = vec![0u8; 16384];
    let n = pipe.read(&mut buf)?;
    Ok(serde_json::from_slice(&buf[..n])?)
}
