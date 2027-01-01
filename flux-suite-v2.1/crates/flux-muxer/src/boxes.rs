use flux_protocol::h264::build_avcc_record;

pub struct FragmentSample {
    pub duration: u32,
    pub size: u32,
    pub is_sync: bool,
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

/// Builds a compliant ISO BMFF initialization segment (`ftyp` + `moov` + `mvex`).
pub fn build_init_segment(
    width: u32,
    height: u32,
    timescale: u32,
    sps: &[u8],
    pps: &[u8],
) -> Vec<u8> {
    // 1. ftyp
    let mut ftyp_body = Vec::new();
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&512u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
    let ftyp = mp4_box(b"ftyp", &ftyp_body);

    // 2. mvhd (v0)
    let mut mvhd_body = vec![0u8; 96];
    mvhd_body[8..12].copy_from_slice(&timescale.to_be_bytes());
    mvhd_body[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_body[20..22].copy_from_slice(&0x0100u16.to_be_bytes());      // volume 1.0
    // Unity matrix
    mvhd_body[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd_body[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    mvhd_body[92..96].copy_from_slice(&2u32.to_be_bytes()); // next_track_id = 2
    let mvhd = full_box(b"mvhd", 0, 0, &mvhd_body);

    // 3. tkhd (v0, track enabled + in movie)
    let mut tkhd_body = vec![0u8; 80];
    tkhd_body[8..12].copy_from_slice(&1u32.to_be_bytes()); // track_id = 1
    tkhd_body[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    tkhd_body[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    tkhd_body[72..76].copy_from_slice(&(width << 16).to_be_bytes());
    tkhd_body[76..80].copy_from_slice(&(height << 16).to_be_bytes());
    let tkhd = full_box(b"tkhd", 0, 0x000003, &tkhd_body);

    // 4. mdhd
    let mut mdhd_body = vec![0u8; 20];
    mdhd_body[8..12].copy_from_slice(&timescale.to_be_bytes());
    mdhd_body[16..18].copy_from_slice(&0x55C4u16.to_be_bytes()); // 'und'
    let mdhd = full_box(b"mdhd", 0, 0, &mdhd_body);

    // 5. hdlr
    let mut hdlr_body = vec![0u8; 20];
    hdlr_body[4..8].copy_from_slice(b"vide");
    hdlr_body.extend_from_slice(b"Flux Video\0");
    let hdlr = full_box(b"hdlr", 0, 0, &hdlr_body);

    // 6. vmhd + dinf + dref
    let vmhd = full_box(b"vmhd", 0, 1, &[0u8; 8]);
    let url_box = full_box(b"url ", 0, 1, &[]);
    let mut dref_body = Vec::new();
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let dref = full_box(b"dref", 0, 0, &dref_body);
    let dinf = mp4_box(b"dinf", &dref);

    // 7. stsd -> avc1 -> avcC
    let avcc = mp4_box(b"avcC", &build_avcc_record(sps, pps));
    let mut avc1_body = vec![0u8; 78];
    avc1_body[6..8].copy_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1_body[24..26].copy_from_slice(&(width as u16).to_be_bytes());
    avc1_body[26..28].copy_from_slice(&(height as u16).to_be_bytes());
    avc1_body[28..32].copy_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    avc1_body[32..36].copy_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_body[40..42].copy_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1_body[74..76].copy_from_slice(&0x0018u16.to_be_bytes()); // depth 24
    avc1_body[76..78].copy_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
    avc1_body.extend_from_slice(&avcc);
    let avc1 = mp4_box(b"avc1", &avc1_body);

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&avc1);
    let stsd = full_box(b"stsd", 0, 0, &stsd_body);

    let empty_table = 0u32.to_be_bytes();
    let stts = full_box(b"stts", 0, 0, &empty_table);
    let stsc = full_box(b"stsc", 0, 0, &empty_table);
    let stsz = full_box(b"stsz", 0, 0, &[0u8; 8]);
    let stco = full_box(b"stco", 0, 0, &empty_table);

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&stco);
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
    let trak = mp4_box(b"trak", &trak_body);

    // 8. mvex -> trex (required for fragmented MP4)
    let mut trex_body = Vec::new();
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
    trex_body.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex_body.extend_from_slice(&0u32.to_be_bytes());
    trex_body.extend_from_slice(&0u32.to_be_bytes());
    trex_body.extend_from_slice(&0u32.to_be_bytes());
    let trex = full_box(b"trex", 0, 0, &trex_body);
    let mvex = mp4_box(b"mvex", &trex);

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&trak);
    moov_body.extend_from_slice(&mvex);
    let moov = mp4_box(b"moov", &moov_body);

    let mut out = Vec::with_capacity(ftyp.len() + moov.len());
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    out
}

/// Builds a self-contained crash-safe `moof` + `mdat` media fragment.
pub fn build_media_fragment(
    sequence_number: u32,
    base_decode_time: u64,
    samples: &[FragmentSample],
    mdat_payload: &[u8],
) -> Vec<u8> {
    let mfhd = full_box(b"mfhd", 0, 0, &sequence_number.to_be_bytes());
    // tfhd: default-base-is-moof (0x020000)
    let tfhd = full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
    // tfdt v1 (64-bit baseMediaDecodeTime)
    let tfdt = full_box(b"tfdt", 1, 0, &base_decode_time.to_be_bytes());

    // trun flags: data-offset-present (0x1) | sample-duration (0x100) | sample-size (0x200) | sample-flags (0x400)
    let trun_flags: u32 = 0x000701;
    let mut trun_body = Vec::with_capacity(8 + samples.len() * 12);
    trun_body.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    let data_offset_pos = trun_body.len();
    trun_body.extend_from_slice(&0i32.to_be_bytes()); // patched below once moof size is known

    for s in samples {
        trun_body.extend_from_slice(&s.duration.to_be_bytes());
        trun_body.extend_from_slice(&s.size.to_be_bytes());
        let flags: u32 = if s.is_sync { 0x0200_0000 } else { 0x0101_0000 };
        trun_body.extend_from_slice(&flags.to_be_bytes());
    }

    let trun_placeholder = full_box(b"trun", 0, trun_flags, &trun_body);
    let moof_len = 8 + mfhd.len() + 8 + tfhd.len() + tfdt.len() + trun_placeholder.len();
    let data_offset = (moof_len + 8) as i32; // +8 skips mdat box header
    trun_body[data_offset_pos..data_offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());

    let trun = full_box(b"trun", 0, trun_flags, &trun_body);

    let mut traf_body = Vec::new();
    traf_body.extend_from_slice(&tfhd);
    traf_body.extend_from_slice(&tfdt);
    traf_body.extend_from_slice(&trun);
    let traf = mp4_box(b"traf", &traf_body);

    let mut moof_body = Vec::new();
    moof_body.extend_from_slice(&mfhd);
    moof_body.extend_from_slice(&traf);
    let moof = mp4_box(b"moof", &moof_body);

    let mdat = mp4_box(b"mdat", mdat_payload);

    let mut out = Vec::with_capacity(moof.len() + mdat.len());
    out.extend_from_slice(&moof);
    out.extend_from_slice(&mdat);
    out
}
