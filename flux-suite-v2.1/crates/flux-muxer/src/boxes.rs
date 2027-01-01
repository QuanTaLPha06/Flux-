use flux_protocol::h264::build_avcc_record;

pub struct FragmentSample {
    pub duration: u32,
    pub size: u32,
    pub is_sync: bool,
}

#[derive(Clone)]
pub struct AudioTrackConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub audio_specific_config: Vec<u8>,
}

fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(payload);
    out
}

fn full_box(tag: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(4 + payload.len());
    body.push(version);
    body.push(((flags >> 16) & 0xFF) as u8);
    body.push(((flags >> 8) & 0xFF) as u8);
    body.push((flags & 0xFF) as u8);
    body.extend_from_slice(payload);
    mp4_box(tag, &body)
}

/// Builds an ISO/IEC 14496-1 `esds` box for AAC-LC (`mp4a`).
fn build_esds_box(asc: &[u8]) -> Vec<u8> {
    let asc_len = asc.len() as u8;
    // DecoderSpecificInfo (tag 0x05)
    let mut dsi = Vec::with_capacity(2 + asc.len());
    dsi.push(0x05);
    dsi.push(asc_len);
    dsi.extend_from_slice(asc);

    // DecoderConfigDescriptor (tag 0x04)
    let mut dcd = Vec::with_capacity(15 + dsi.len());
    dcd.push(0x04);
    dcd.push((13 + dsi.len()) as u8);
    dcd.push(0x40); // objectTypeIndication: Audio ISO/IEC 14496-3 (AAC)
    dcd.push(0x15); // streamType: Audio (5 << 2 | 1)
    dcd.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    dcd.extend_from_slice(&160_000u32.to_be_bytes()); // maxBitrate
    dcd.extend_from_slice(&160_000u32.to_be_bytes()); // avgBitrate
    dcd.extend_from_slice(&dsi);

    // SLConfigDescriptor (tag 0x06)
    let sl = [0x06u8, 0x01, 0x02];

    // ES_Descriptor (tag 0x03)
    let mut es = Vec::with_capacity(5 + dcd.len() + sl.len());
    es.push(0x03);
    es.push((3 + dcd.len() + sl.len()) as u8);
    es.extend_from_slice(&2u16.to_be_bytes()); // ES_ID = 2
    es.push(0x00); // flags
    es.extend_from_slice(&dcd);
    es.extend_from_slice(&sl);

    full_box(b"esds", 0, 0, &es)
}

fn build_audio_trak(cfg: &AudioTrackConfig) -> Vec<u8> {
    let mut tkhd_body = vec![0u8; 80];
    tkhd_body[8..12].copy_from_slice(&2u32.to_be_bytes()); // track_id = 2
    tkhd_body[32..34].copy_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0 (audio track)
    tkhd_body[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    let tkhd = full_box(b"tkhd", 0, 0x000003, &tkhd_body);

    let mut mdhd_body = vec![0u8; 20];
    mdhd_body[8..12].copy_from_slice(&cfg.sample_rate.to_be_bytes());
    mdhd_body[16..18].copy_from_slice(&0x55C4u16.to_be_bytes()); // 'und'
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);

    let mut hdlr_body = vec![0u8; 20];
    hdlr_body[4..8].copy_from_slice(b"soun");
    hdlr_body.extend_from_slice(b"Flux Audio\0");
    let hdlr = full_box(b"hdlr", 0, 0, &hdlr_body);

    let smhd = full_box(b"smhd", 0, 0, &[0u8; 4]);
    let url_box = full_box(b"url ", 0, 1, &[]);
    let mut dref_body = Vec::new();
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let dref = full_box(b"dref", 0, 0, &dref_body);
    let dinf = mp4_box(b"dinf", &dref);

    let esds = build_esds_box(&cfg.audio_specific_config);
    let mut mp4a_body = vec![0u8; 28];
    mp4a_body[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_reference_index
    mp4a_body[16..18].copy_from_slice(&cfg.channels.to_be_bytes());
    mp4a_body[18..20].copy_from_slice(&16u16.to_be_bytes()); // sampleSize = 16
    mp4a_body[24..28].copy_from_slice(&(cfg.sample_rate << 16).to_be_bytes());
    mp4a_body.extend_from_slice(&esds);
    let mp4a = mp4_box(b"mp4a", &mp4a_body);

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&mp4a);
    let stsd = full_box(b"stsd", 0, 0, &stsd_body);

    let empty_table = 0u32.to_be_bytes();
    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&full_box(b"stts", 0, 0, &empty_table));
    stbl_body.extend_from_slice(&full_box(b"stsc", 0, 0, &empty_table));
    stbl_body.extend_from_slice(&full_box(b"stsz", 0, 0, &[0u8; 8]));
    stbl_body.extend_from_slice(&full_box(b"stco", 0, 0, &empty_table));
    let stbl = mp4_box(b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&smhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    mp4_box(b"trak", &trak_body)
}

/// Builds a compliant ISO BMFF initialization segment (`ftyp` + `moov` + `mvex`).
/// Includes Track 2 (AAC-LC audio) whenever `audio` is `Some(...)`.
pub fn build_init_segment(
    width: u32,
    height: u32,
    timescale: u32,
    sps: &[u8],
    pps: &[u8],
    audio: Option<&AudioTrackConfig>,
) -> Vec<u8> {
    let mut ftyp_body = Vec::new();
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&512u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
    let ftyp = mp4_box(b"ftyp", &ftyp_body);

    let mut mvhd_body = vec![0u8; 96];
    mvhd_body[8..12].copy_from_slice(&timescale.to_be_bytes());
    mvhd_body[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[20..22].copy_from_slice(&0x0100u16.to_be_bytes());
    mvhd_body[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    let next_track_id: u32 = if audio.is_some() { 3 } else { 2 };
    mvhd_body[92..96].copy_from_slice(&next_track_id.to_be_bytes());
    let mvhd = full_box(b"mvhd", 0, 0, &mvhd_body);

    let mut tkhd_body = vec![0u8; 80];
    tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes());
    tkhd_body[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    tkhd_body[72..76].copy_from_slice(&(width << 16).to_be_bytes());
    tkhd_body[76..80].copy_from_slice(&(height << 16).to_be_bytes());
    let tkhd = full_box(b"tkhd", 0, 0x000003, &tkhd_body);

    let mut mdhd_body = vec![0u8; 20];
    mdhd_body[8..12].copy_from_slice(&timescale.to_be_bytes());
    mdhd_body[16..18].copy_from_slice(&0x55C4u16.to_be_bytes());
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);

    let mut hdlr_body = vec![0u8; 20];
    hdlr_body[4..8].copy_from_slice(b"vide");
    hdlr_body.extend_from_slice(b"Flux Video\0");
    let hdlr = full_box(b"hdlr", 0, 0, &hdlr_body);

    let vmhd = full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let url_box = full_box(b"url ", 0, 1, &[]);
    let mut dref_body = Vec::new();
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let dref = full_box(b"dref", 0, 0, &dref_body);
    let dinf = mp4_box(b"dinf", &dref);

    let avcc = mp4_box(b"avcC", &build_avcc_record(sps, pps));
    let mut avc1_body = vec![0u8; 78];
    avc1_body[6..8].copy_from_slice(&1u16.to_be_bytes());
    avc1_body[24..26].copy_from_slice(&(width as u16).to_be_bytes());
    avc1_body[26..28].copy_from_slice(&(height as u16).to_be_bytes());
    avc1_body[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_body[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_body[40..42].copy_from_slice(&1u16.to_be_bytes());
    avc1_body[74..76].copy_from_slice(&0x0018u16.to_be_bytes());
    avc1_body[76..78].copy_from_slice(&0xFFFFu16.to_be_bytes());
    avc1_body.extend_from_slice(&avcc);
    let avc1 = mp4_box(b"avc1", &avc1_body);

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&avc1);
    let stsd = full_box(b"stsd", 0, 0, &stsd_body);

    let empty_table = 0u32.to_be_bytes();
    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&full_box(b"stts", 0, 0, &empty_table));
    stbl_body.extend_from_slice(&full_box(b"stsc", 0, 0, &empty_table));
    stbl_body.extend_from_slice(&full_box(b"stsz", 0, 0, &[0u8; 8]));
    stbl_body.extend_from_slice(&full_box(b"stco", 0, 0, &empty_table));
    let stbl = mp4_box(b"stbl", &stbl_body);

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&vmhd);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_body);

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_body);

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    let trak_video = mp4_box(b"trak", &trak_body);

    let mut mvex_body = Vec::new();
    let mut trex1_body = Vec::new();
    trex1_body.extend_from_slice(&1u32.to_be_bytes());
    trex1_body.extend_from_slice(&1u32.to_be_bytes());
    trex1_body.extend_from_slice(&[0u8; 12]);
    mvex_body.extend_from_slice(&full_box(b"trex", 0, 0, &trex1_body));

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&trak_video);

    if let Some(acfg) = audio {
        moov_body.extend_from_slice(&build_audio_trak(acfg));
        let mut trex2_body = Vec::new();
        trex2_body.extend_from_slice(&2u32.to_be_bytes());
        trex2_body.extend_from_slice(&1u32.to_be_bytes());
        trex2_body.extend_from_slice(&[0u8; 12]);
        mvex_body.extend_from_slice(&full_box(b"trex", 0, 0, &trex2_body));
    }

    moov_body.extend_from_slice(&mp4_box(b"mvex", &mvex_body));
    let moov = mp4_box(b"moov", &moov_body);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out
}

fn build_traf(track_id: u32, base_decode_time: u64, samples: &[FragmentSample], data_offset: i32, has_sync_flags: bool) -> Vec<u8> {
    let tfhd = full_box(b"tfhd", 0, 0x020000, &track_id.to_be_bytes());
    let tfdt = full_box(b"tfdt", 1, 0, &base_decode_time.to_be_bytes());
    let trun_flags: u32 = if has_sync_flags { 0x000701 } else { 0x000301 };
    let entry_bytes = if has_sync_flags { 12 } else { 8 };
    let mut trun_body = Vec::with_capacity(8 + samples.len() * entry_bytes);
    trun_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    trun_body.extend_from_slice(&data_offset.to_be_bytes());
    for s in samples {
        trun_body.extend_from_slice(&s.duration.to_be_bytes());
        trun_body.extend_from_slice(&s.size.to_be_bytes());
        if has_sync_flags {
            let flags: u32 = if s.is_sync { 0x0200_0000 } else { 0x0101_0000 };
            trun_body.extend_from_slice(&flags.to_be_bytes());
        }
    }
    let trun = full_box(b"trun", 0, trun_flags, &trun_body);
    let mut traf_body = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    mp4_box(b"traf", &traf_body)
}

/// Builds a self-contained crash-safe `moof` + `mdat` media fragment containing
/// Track 1 (H.264 video) and optional Track 2 (AAC-LC audio).
pub fn build_media_fragment(
    sequence_number: u32,
    base_decode_time: u64,
    samples: &[FragmentSample],
    mdat_payload: &[u8],
    audio_base_decode_time: u64,
    audio_samples: &[FragmentSample],
    audio_mdat_payload: &[u8],
) -> Vec<u8> {
    let mfhd = full_box(b"mfhd", 0, 0, &sequence_number.to_be_bytes());
    let has_audio = !audio_samples.is_empty() && !audio_mdat_payload.is_empty();

    // Compute exact moof byte size first so both track data_offsets are exact
    let v_traf_size = build_traf(1, base_decode_time, samples, 0, true).len();
    let a_traf_size = if has_audio {
        build_traf(2, audio_base_decode_time, audio_samples, 0, false).len()
    } else {
        0
    };
    let moof_len = 8 + mfhd.len() + v_traf_size + a_traf_size;
    let video_offset = (moof_len + 8) as i32;
    let audio_offset = video_offset + mdat_payload.len() as i32;

    let mut moof_body = Vec::with_capacity(moof_len - 8);
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&build_traf(1, base_decode_time, samples, video_offset, true));
    if has_audio {
        moof_body.extend_from_slice(&build_traf(2, audio_base_decode_time, audio_samples, audio_offset, false));
    }
    let moof = mp4_box(b"moof", &moof_body);

    let mut combined_mdat = Vec::with_capacity(mdat_payload.len() + audio_mdat_payload.len());
    combined_mdat.extend_from_slice(mdat_payload);
    if has_audio {
        combined_mdat.extend_from_slice(audio_mdat_payload);
    }
    let mdat = mp4_box(b"mdat", &combined_mdat);

    let mut out = Vec::with_capacity(moof.len() + mdat.len());
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_segment_with_audio_has_two_tracks() {
        let sps = [0x67, 0x42, 0xC0, 0x28];
        let pps = [0x68, 0xCE, 0x3C, 0x80];
        let acfg = AudioTrackConfig {
            sample_rate: 48_000,
            channels: 2,
            audio_specific_config: vec![0x11, 0x90],
        };
        let init = build_init_segment(1920, 1080, 1000, &sps, &pps, Some(&acfg));
        assert!(init.windows(4).any(|w| w == b"avc1"));
        assert!(init.windows(4).any(|w| w == b"mp4a"));
        assert!(init.windows(4).any(|w| w == b"esds"));
        assert!(init.windows(4).any(|w| w == b"soun"));
        assert_eq!(init.windows(4).filter(|w| *w == b"trex").count(), 2);
    }

    #[test]
    fn fragment_offsets_align_with_mdat() {
        let vs = [FragmentSample { duration: 16, size: 100, is_sync: true }];
        let vp = vec![0xAAu8; 100];
        let a_s = [FragmentSample { duration: 1024, size: 40, is_sync: true }];
        let ap = vec![0xBBu8; 40];
        let frag = build_media_fragment(1, 0, &vs, &vp, 0, &a_s, &ap);
        assert_eq!(frag.windows(4).filter(|w| *w == b"traf").count(), 2);
        let mdat_tag = frag.windows(4).position(|w| w == b"mdat").unwrap();
        let mdat_payload_start = mdat_tag + 4; // skip 'mdat' tag (4-byte size sits at mdat_tag - 4)
        assert_eq!(&frag[mdat_payload_start..mdat_payload_start + 100], &vp[..]);
        assert_eq!(&frag[mdat_payload_start + 100..mdat_payload_start + 140], &ap[..]);
        // Verify both trun data_offset fields point precisely to Track 1 & Track 2 payloads
        let moof_size = u32::from_be_bytes([frag[0], frag[1], frag[2], frag[3]]) as usize;
        assert_eq!(moof_size + 8, mdat_payload_start);
        let trun1 = frag.windows(4).position(|w| w == b"trun").unwrap();
        let off1 = i32::from_be_bytes(frag[trun1 + 12..trun1 + 16].try_into().unwrap()) as usize;
        assert_eq!(off1, mdat_payload_start);
        let trun2 = trun1 + 1 + frag[trun1 + 1..].windows(4).position(|w| w == b"trun").unwrap();
        let off2 = i32::from_be_bytes(frag[trun2 + 12..trun2 + 16].try_into().unwrap()) as usize;
        assert_eq!(off2, mdat_payload_start + 100);
    }
}
