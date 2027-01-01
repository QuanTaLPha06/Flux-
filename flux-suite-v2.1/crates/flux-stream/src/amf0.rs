/// Minimal zero-dependency AMF0 encoder for RTMP connect / releaseStream / FCPublish / createStream / publish.
pub fn write_string(out: &mut Vec<u8>, s: &str) {
    out.push(0x02); // AMF0 String marker
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

pub fn write_number(out: &mut Vec<u8>, n: f64) {
    out.push(0x00); // AMF0 Number marker
    out.extend_from_slice(&n.to_be_bytes());
}

pub fn write_null(out: &mut Vec<u8>) {
    out.push(0x05);
}

pub fn write_object_prop_str(out: &mut Vec<u8>, key: &str, val: &str) {
    out.extend_from_slice(&(key.len() as u16).to_be_bytes());
    out.extend_from_slice(key.as_bytes());
    write_string(out, val);
}

pub fn write_object_prop_num(out: &mut Vec<u8>, key: &str, val: f64) {
    out.extend_from_slice(&(key.len() as u16).to_be_bytes());
    out.extend_from_slice(key.as_bytes());
    write_number(out, val);
}

pub fn build_connect_cmd(app: &str, tc_url: &str) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256);
    write_string(&mut buf, "connect");
    write_number(&mut buf, 1.0);
    buf.push(0x03); // Object start
    write_object_prop_str(&mut buf, "app", app);
    write_object_prop_str(&mut buf, "type", "nonprivate");
    write_object_prop_str(&mut buf, "flashVer", "FMLE/3.0 (compatible; Flux/1.0)");
    write_object_prop_str(&mut buf, "tcUrl", tc_url);
    write_object_prop_num(&mut buf, "fpad", 0.0);
    write_object_prop_num(&mut buf, "capabilities", 15.0);
    write_object_prop_num(&mut buf, "audioCodecs", 1024.0); // AAC
    write_object_prop_num(&mut buf, "videoCodecs", 128.0);  // H.264/AVC
    buf.extend_from_slice(&[0x00, 0x00, 0x09]); // Object end
    buf
}

pub fn build_release_stream_cmd(stream_key: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    write_string(&mut buf, "releaseStream");
    write_number(&mut buf, 2.0);
    write_null(&mut buf);
    write_string(&mut buf, stream_key);
    buf
}

pub fn build_fcpublish_cmd(stream_key: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    write_string(&mut buf, "FCPublish");
    write_number(&mut buf, 3.0);
    write_null(&mut buf);
    write_string(&mut buf, stream_key);
    buf
}

pub fn build_create_stream_cmd() -> Vec<u8> {
    let mut buf = Vec::new();
    write_string(&mut buf, "createStream");
    write_number(&mut buf, 4.0);
    write_null(&mut buf);
    buf
}

pub fn build_publish_cmd(stream_key: &str) -> Vec<u8> {
    let mut buf = Vec::new();
    write_string(&mut buf, "publish");
    write_number(&mut buf, 5.0);
    write_null(&mut buf);
    write_string(&mut buf, stream_key);
    write_string(&mut buf, "live");
    buf
}
