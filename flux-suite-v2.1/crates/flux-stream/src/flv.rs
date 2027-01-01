use flux_protocol::{
    h264::{annex_b_to_avcc, build_avcc_record},
    EncodedAudioPacket, EncodedPacket,
};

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

/// Builds the RTMP FLV AAC Sequence Header (`AudioSpecificConfig`) sent once on connect.
pub fn build_aac_sequence_header(audio_specific_config: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + audio_specific_config.len());
    out.push(0xAF); // AAC (10) | 44/48kHz (3) | 16-bit (1) | Stereo (1)
    out.push(0x00); // AAC Sequence Header
    out.extend_from_slice(audio_specific_config);
    out
}

/// Builds an RTMP FLV AAC Raw audio tag (no ADTS header).
pub fn build_flv_audio_tag(packet: &EncodedAudioPacket) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + packet.data.len());
    out.push(0xAF);
    out.push(0x01); // AAC Raw
    out.extend_from_slice(&packet.data);
    out
}
