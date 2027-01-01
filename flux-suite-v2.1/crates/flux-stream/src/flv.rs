use flux_protocol::h264::{annex_b_to_avcc, build_avcc_record};
use flux_protocol::EncodedPacket;

/// Builds the RTMP FLV AVC Sequence Header packet (SPS + PPS) sent once on connect.
pub fn build_avc_sequence_header(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let avcc = build_avcc_record(sps, pps);
    let mut out = Vec::with_capacity(5 + avcc.len());
    out.push(0x17); // Keyframe (1) | AVC (7)
    out.push(0x00); // AVC Sequence Header
    out.extend_from_slice(&[0x00, 0x00, 0x00]); // Composition time 0
    out.extend_from_slice(&avcc);
    out
}

/// Builds an RTMP FLV AVC NALU video tag from a compressed Annex-B packet.
pub fn build_flv_video_tag(packet: &EncodedPacket, avcc_scratch: &mut Vec<u8>) -> Vec<u8> {
    annex_b_to_avcc(&packet.data, avcc_scratch);
    let frame_type: u8 = if packet.is_keyframe { 1 } else { 2 };
    let mut out = Vec::with_capacity(5 + avcc_scratch.len());
    out.push((frame_type << 4) | 7);
    out.push(0x01); // AVC NALU
    out.extend_from_slice(&[0x00, 0x00, 0x00]);
    out.extend_from_slice(avcc_scratch);
    out
}
