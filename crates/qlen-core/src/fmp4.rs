use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::codec::{VideoCodec, VideoTrackConfig};
use crate::error::{CoreError, CoreResult};
use crate::mp4::split_annex_b_nals;
use crate::packet::{BitstreamFormat, EncodedPacket, MediaKind};

const TIMESCALE: u32 = 90_000;

/// Summary of an in-place fMP4 crash recovery repair (Stage 1 #1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4RepairReport {
    pub was_modified: bool,
    pub original_size: u64,
    pub repaired_size: u64,
    pub truncated_bytes: u64,
    pub valid_fragments: u32,
    pub duration_ms: u64,
}

/// Streaming crash-safe fragmented MP4 (`ftyp` + `moov[mvex]` + GOP `moof`/`mdat` segments) writer.
///
/// Every GOP fragment is flushed cleanly so a power cut, GPU reset, or process kill leaves all
/// previously flushed GOPs intact on disk. `finalize()` patches the header duration in place
/// without copying or re-encoding payload bytes; if a crash skips `finalize()`, startup calls
/// `repair_fmp4_in_place()` to truncate any partial tail and patch the exact duration in place.
pub struct Fmp4Writer {
    file: File,
    video_cfg: VideoTrackConfig,
    header_written: bool,
    sequence_number: u32,
    base_decode_time_ticks: u64,
    first_pts_us: Option<i64>,
    pending_gop: Vec<EncodedPacket>,
    total_samples: u32,
    default_sample_ticks: u32,
}

impl Fmp4Writer {
    pub fn create(path: &Path, video_cfg: VideoTrackConfig) -> CoreResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)?;

        let default_sample_ticks = if video_cfg.fps_num > 0 {
            ((u64::from(TIMESCALE) * u64::from(video_cfg.fps_den.max(1)))
                / u64::from(video_cfg.fps_num))
            .max(1) as u32
        } else {
            1500
        };

        Ok(Self {
            file,
            video_cfg,
            header_written: false,
            sequence_number: 1,
            base_decode_time_ticks: 0,
            first_pts_us: None,
            pending_gop: Vec::with_capacity(128),
            total_samples: 0,
            default_sample_ticks,
        })
    }

    /// Pushes an encoded video packet. Automatically flushes a crash-safe `moof`/`mdat` fragment
    /// at every IDR keyframe boundary so at most 1 GOP is ever in flight.
    pub fn push_packet(&mut self, packet: EncodedPacket) -> CoreResult<()> {
        if packet.media != MediaKind::Video {
            return Ok(());
        }
        if self.first_pts_us.is_none() {
            if !packet.is_keyframe {
                return Ok(());
            }
            self.first_pts_us = Some(packet.pts_us);
        }

        // Flush completed GOP whenever a new IDR keyframe arrives.
        if packet.is_keyframe && !self.pending_gop.is_empty() {
            self.flush_pending_gop()?;
        }
        self.pending_gop.push(packet);
        Ok(())
    }

    /// Flushes the currently buffered GOP as one atomic `moof` + `mdat` fragment on disk.
    pub fn flush_pending_gop(&mut self) -> CoreResult<()> {
        if self.pending_gop.is_empty() {
            return Ok(());
        }

        let packets = std::mem::take(&mut self.pending_gop);
        let mut normalized: Vec<(Vec<u8>, u32, bool)> = Vec::with_capacity(packets.len());

        for (idx, pkt) in packets.iter().enumerate() {
            let payload = normalize_fmp4_video_sample(pkt, &mut self.video_cfg);
            if payload.is_empty() {
                continue;
            }
            let dur_us = if idx + 1 < packets.len() {
                let delta = packets[idx + 1].dts_us.saturating_sub(pkt.dts_us);
                if delta > 0 {
                    delta as u64
                } else {
                    u64::from(pkt.duration_us)
                }
            } else {
                u64::from(pkt.duration_us)
            };
            let dur_ticks = if dur_us > 0 {
                ((u128::from(dur_us) * u128::from(TIMESCALE)) / 1_000_000u128).max(1) as u32
            } else {
                self.default_sample_ticks
            };
            normalized.push((payload, dur_ticks, pkt.is_keyframe));
        }

        if normalized.is_empty() {
            return Ok(());
        }

        if !self.header_written {
            let ftyp = build_fmp4_ftyp(self.video_cfg.codec);
            let moov = build_fmp4_init_moov(&self.video_cfg);
            self.file.write_all(&ftyp)?;
            self.file.write_all(&moov)?;
            self.header_written = true;
        }

        let seq = self.sequence_number;
        self.sequence_number = self.sequence_number.saturating_add(1);
        let base_dts = self.base_decode_time_ticks;
        let frag_ticks: u64 = normalized.iter().map(|(_, d, _)| u64::from(*d)).sum();
        self.base_decode_time_ticks = self.base_decode_time_ticks.saturating_add(frag_ticks);
        self.total_samples = self.total_samples.saturating_add(normalized.len() as u32);

        let moof = build_moof(seq, base_dts, &normalized);
        let mdat_payload_len: usize = normalized.iter().map(|(d, _, _)| d.len()).sum();
        let mdat_size = u32::try_from(8 + mdat_payload_len)
            .map_err(|_| CoreError::Mux("fragment exceeds 4 GiB".into()))?;

        self.file.write_all(&moof)?;
        self.file.write_all(&mdat_size.to_be_bytes())?;
        self.file.write_all(b"mdat")?;
        for (data, _, _) in &normalized {
            self.file.write_all(data)?;
        }
        self.file.flush()?;
        Ok(())
    }

    /// Flushes remaining packets, patches exact duration in `mvhd` and `mehd` in place, and syncs.
    pub fn finalize(mut self) -> CoreResult<u64> {
        self.flush_pending_gop()?;
        let total_ticks = self.base_decode_time_ticks;
        patch_fmp4_header_durations(&mut self.file, total_ticks)?;
        self.file.sync_all()?;
        Ok((total_ticks * 1_000) / u64::from(TIMESCALE))
    }
}

/// Scans an unfinalized or crash-interrupted `.mp4` (fMP4) **in place** without copying or
/// re-encoding payload bytes:
/// - Validates `ftyp` + `moov` and every complete `moof` + `mdat` fragment pair.
/// - Truncates any half-written/corrupt trailing fragment cleanly.
/// - Sums exact fragment durations from `tfdt`/`trun` and patches `mvhd` + `mehd` in place.
pub fn repair_fmp4_in_place(path: &Path) -> CoreResult<Fmp4RepairReport> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let original_size = file.metadata()?.len();
    if original_size < 16 {
        return Err(CoreError::Mux("file too small to be a valid fMP4".into()));
    }

    let mut pos: u64 = 0;
    let mut saw_ftyp = false;
    let mut saw_moov = false;
    let mut last_valid_end: u64 = 0;
    let mut pending_moof_ticks: Option<u64> = None;
    let mut pending_moof_start: Option<u64> = None;
    let mut valid_fragments: u32 = 0;
    let mut total_ticks: u64 = 0;

    let mut hdr = [0u8; 16];
    while pos + 8 <= original_size {
        file.seek(SeekFrom::Start(pos))?;
        let to_read = ((original_size - pos).min(16)) as usize;
        file.read_exact(&mut hdr[..to_read])?;

        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_len) = if size32 == 1 {
            if to_read < 16 {
                break; // Truncated extended header
            }
            let sz = u64::from_be_bytes([
                hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
            ]);
            (sz, 16u64)
        } else if size32 == 0 {
            (original_size - pos, 8u64)
        } else {
            (u64::from(size32), 8u64)
        };

        if box_size < header_len || pos.saturating_add(box_size) > original_size {
            // Half-written trailing box from power cut/crash -> stop at last valid boundary!
            break;
        }

        match &fourcc {
            b"ftyp" => {
                saw_ftyp = true;
                last_valid_end = pos + box_size;
            }
            b"moov" => {
                saw_moov = true;
                last_valid_end = pos + box_size;
            }
            b"moof" => {
                // Read small moof metadata box to sum trun sample durations.
                let payload_len = (box_size - header_len) as usize;
                let mut moof_payload = vec![0u8; payload_len];
                file.seek(SeekFrom::Start(pos + header_len))?;
                file.read_exact(&mut moof_payload)?;
                pending_moof_ticks = Some(sum_moof_duration_ticks(&moof_payload));
                pending_moof_start = Some(pos);
            }
            b"mdat" => {
                if let Some(frag_ticks) = pending_moof_ticks.take() {
                    let _ = pending_moof_start.take();
                    total_ticks = total_ticks.saturating_add(frag_ticks);
                    valid_fragments = valid_fragments.saturating_add(1);
                    last_valid_end = pos + box_size;
                } else {
                    // Orphan mdat without preceding moof -> stop before it.
                    break;
                }
            }
            _ => {
                // Unknown/corrupt trailing box after moov (e.g. partial garbage).
                if saw_moov {
                    break;
                }
            }
        }

        pos += box_size;
    }

    if !saw_ftyp || !saw_moov {
        return Err(CoreError::Mux(
            "cannot repair fMP4: missing ftyp or moov initialization header".into(),
        ));
    }

    let truncated_bytes = original_size.saturating_sub(last_valid_end);
    let mut was_modified = false;

    if truncated_bytes > 0 {
        file.set_len(last_valid_end)?;
        was_modified = true;
    }

    let patched = patch_fmp4_header_durations(&mut file, total_ticks)?;
    if patched {
        was_modified = true;
    }
    if was_modified {
        file.sync_all()?;
    }

    Ok(Fmp4RepairReport {
        was_modified,
        original_size,
        repaired_size: last_valid_end,
        truncated_bytes,
        valid_fragments,
        duration_ms: (total_ticks * 1_000) / u64::from(TIMESCALE),
    })
}

/// Patches `mvhd` (version 1) and `mehd` (version 1 inside `mvex`) duration fields in place.
fn patch_fmp4_header_durations(file: &mut File, total_ticks: u64) -> CoreResult<bool> {
    let file_len = file.metadata()?.len();
    let mut pos: u64 = 0;
    let mut hdr = [0u8; 8];

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut hdr)?;
        let size = u64::from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]));
        let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
        if size < 8 || pos + size > file_len {
            break;
        }
        if &fourcc == b"moov" {
            let moov_start = pos + 8;
            let moov_len = (size - 8) as usize;
            let mut moov = vec![0u8; moov_len];
            file.seek(SeekFrom::Start(moov_start))?;
            file.read_exact(&mut moov)?;

            let mut changed = false;
            patch_moov_durations_in_buf(&mut moov, total_ticks, &mut changed);
            if changed {
                file.seek(SeekFrom::Start(moov_start))?;
                file.write_all(&moov)?;
            }
            return Ok(changed);
        }
        pos += size;
    }
    Ok(false)
}

fn patch_moov_durations_in_buf(buf: &mut [u8], total_ticks: u64, changed: &mut bool) {
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let size =
            u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        if size < 8 || pos + size > buf.len() {
            break;
        }
        let fourcc = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
        let payload = &mut buf[pos + 8..pos + size];
        if &fourcc == b"mvhd" && payload.len() >= 32 && payload[0] == 1 {
            // version(1)+flags(3)+creation(8)+mod(8)+timescale(4) = 24 -> duration is bytes 24..32
            let current = u64::from_be_bytes([
                payload[24],
                payload[25],
                payload[26],
                payload[27],
                payload[28],
                payload[29],
                payload[30],
                payload[31],
            ]);
            if current != total_ticks {
                payload[24..32].copy_from_slice(&total_ticks.to_be_bytes());
                *changed = true;
            }
        } else if &fourcc == b"mehd" && payload.len() >= 12 && payload[0] == 1 {
            // version(1)+flags(3) = 4 -> fragment_duration is bytes 4..12
            let current = u64::from_be_bytes([
                payload[4],
                payload[5],
                payload[6],
                payload[7],
                payload[8],
                payload[9],
                payload[10],
                payload[11],
            ]);
            if current != total_ticks {
                payload[4..12].copy_from_slice(&total_ticks.to_be_bytes());
                *changed = true;
            }
        } else if &fourcc == b"mvex" {
            patch_moov_durations_in_buf(payload, total_ticks, changed);
        }
        pos += size;
    }
}

fn sum_moof_duration_ticks(moof_payload: &[u8]) -> u64 {
    let mut total = 0u64;
    let mut pos = 0usize;
    while pos + 8 <= moof_payload.len() {
        let size = u32::from_be_bytes([
            moof_payload[pos],
            moof_payload[pos + 1],
            moof_payload[pos + 2],
            moof_payload[pos + 3],
        ]) as usize;
        if size < 8 || pos + size > moof_payload.len() {
            break;
        }
        let fourcc = [
            moof_payload[pos + 4],
            moof_payload[pos + 5],
            moof_payload[pos + 6],
            moof_payload[pos + 7],
        ];
        let payload = &moof_payload[pos + 8..pos + size];
        if &fourcc == b"traf" {
            total = total.saturating_add(sum_moof_duration_ticks(payload));
        } else if &fourcc == b"trun" && payload.len() >= 8 {
            let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
            let sample_count =
                u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
            let mut cursor = 8usize;
            if (flags & 0x000001) != 0 {
                cursor += 4; // data_offset
            }
            if (flags & 0x000004) != 0 {
                cursor += 4; // first_sample_flags
            }
            let has_dur = (flags & 0x000100) != 0;
            let has_size = (flags & 0x000200) != 0;
            let has_flags = (flags & 0x000400) != 0;
            let has_cto = (flags & 0x000800) != 0;
            for _ in 0..sample_count {
                if has_dur && cursor + 4 <= payload.len() {
                    let d = u32::from_be_bytes([
                        payload[cursor],
                        payload[cursor + 1],
                        payload[cursor + 2],
                        payload[cursor + 3],
                    ]);
                    total = total.saturating_add(u64::from(d));
                    cursor += 4;
                }
                if has_size {
                    cursor += 4;
                }
                if has_flags {
                    cursor += 4;
                }
                if has_cto {
                    cursor += 4;
                }
            }
        }
        pos += size;
    }
    total
}

fn normalize_fmp4_video_sample(pkt: &EncodedPacket, cfg: &mut VideoTrackConfig) -> Vec<u8> {
    match (cfg.codec, pkt.format) {
        (VideoCodec::Av1, _) | (_, BitstreamFormat::Raw | BitstreamFormat::LengthPrefixed4) => {
            pkt.data.to_vec()
        }
        (VideoCodec::H264, BitstreamFormat::AnnexB) => {
            let mut out = Vec::with_capacity(pkt.data.len() + 16);
            for nal in split_annex_b_nals(&pkt.data) {
                if nal.is_empty() {
                    continue;
                }
                let t = nal[0] & 0x1F;
                if t == 7 && cfg.sps.is_empty() {
                    cfg.sps.push(nal.to_vec());
                } else if t == 8 && cfg.pps.is_empty() {
                    cfg.pps.push(nal.to_vec());
                }
                if t == 9 {
                    continue;
                }
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
            out
        }
        (VideoCodec::Hevc, BitstreamFormat::AnnexB) => {
            let mut out = Vec::with_capacity(pkt.data.len() + 16);
            for nal in split_annex_b_nals(&pkt.data) {
                if nal.len() < 2 {
                    continue;
                }
                let t = (nal[0] >> 1) & 0x3F;
                if t == 32 && cfg.vps.is_empty() {
                    cfg.vps.push(nal.to_vec());
                } else if t == 33 && cfg.sps.is_empty() {
                    cfg.sps.push(nal.to_vec());
                } else if t == 34 && cfg.pps.is_empty() {
                    cfg.pps.push(nal.to_vec());
                }
                if t == 35 {
                    continue;
                }
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
            out
        }
    }
}

fn wrap_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut b = Vec::with_capacity(8 + payload.len());
    b.extend_from_slice(&total.to_be_bytes());
    b.extend_from_slice(fourcc);
    b.extend_from_slice(payload);
    b
}

fn wrap_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let total = (12 + payload.len()) as u32;
    let mut b = Vec::with_capacity(12 + payload.len());
    b.extend_from_slice(&total.to_be_bytes());
    b.extend_from_slice(fourcc);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    b.extend_from_slice(&vf.to_be_bytes());
    b.extend_from_slice(payload);
    b
}

fn build_fmp4_ftyp(codec: VideoCodec) -> Vec<u8> {
    let mut p = Vec::with_capacity(32);
    p.extend_from_slice(b"iso5");
    p.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    p.extend_from_slice(b"iso5");
    p.extend_from_slice(b"iso6");
    match codec {
        VideoCodec::H264 => p.extend_from_slice(b"avc1"),
        VideoCodec::Hevc => p.extend_from_slice(b"hvc1"),
        VideoCodec::Av1 => p.extend_from_slice(b"av01"),
    }
    p.extend_from_slice(b"mp41");
    wrap_box(b"ftyp", &p)
}

fn build_fmp4_init_moov(cfg: &VideoTrackConfig) -> Vec<u8> {
    let mut moov_p = Vec::new();

    // mvhd v1 with duration = 0 (patched in place on finalize or crash repair).
    let mut mvhd = Vec::with_capacity(108);
    mvhd.extend_from_slice(&0u64.to_be_bytes());
    mvhd.extend_from_slice(&0u64.to_be_bytes());
    mvhd.extend_from_slice(&TIMESCALE.to_be_bytes());
    mvhd.extend_from_slice(&0u64.to_be_bytes()); // duration patched in place
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0u8; 10]);
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd.extend_from_slice(&v.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0u8; 24]);
    mvhd.extend_from_slice(&2u32.to_be_bytes());
    moov_p.extend_from_slice(&wrap_full_box(b"mvhd", 1, 0, &mvhd));

    // trak with empty sample tables (all samples live in moof/mdat fragments).
    let mut tkhd = Vec::with_capacity(96);
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&1u32.to_be_bytes()); // track_id = 1
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 8]);
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd.extend_from_slice(&v.to_be_bytes());
    }
    tkhd.extend_from_slice(&(cfg.width << 16).to_be_bytes());
    tkhd.extend_from_slice(&(cfg.height << 16).to_be_bytes());

    let mut mdhd = Vec::with_capacity(32);
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&TIMESCALE.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd.extend_from_slice(&0u16.to_be_bytes());

    let mut hdlr = Vec::with_capacity(40);
    hdlr.extend_from_slice(&0u32.to_be_bytes());
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(b"Qlen Video\0");

    let url = wrap_full_box(b"url ", 0, 1, &[]);
    let mut dref_p = Vec::with_capacity(4 + url.len());
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url);
    let dinf = wrap_box(b"dinf", &wrap_full_box(b"dref", 0, 0, &dref_p));

    let entry = build_sample_entry(cfg);
    let mut stsd_p = Vec::with_capacity(4 + entry.len());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&entry);

    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&wrap_full_box(b"stsd", 0, 0, &stsd_p));
    stbl_p.extend_from_slice(&wrap_full_box(b"stts", 0, 0, &0u32.to_be_bytes()));
    stbl_p.extend_from_slice(&wrap_full_box(b"stsc", 0, 0, &0u32.to_be_bytes()));
    stbl_p.extend_from_slice(&wrap_full_box(b"stsz", 0, 0, &[0u8; 8]));
    stbl_p.extend_from_slice(&wrap_full_box(b"stco", 0, 0, &0u32.to_be_bytes()));

    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&wrap_full_box(b"vmhd", 0, 1, &[0u8; 8]));
    minf_p.extend_from_slice(&dinf);
    minf_p.extend_from_slice(&wrap_box(b"stbl", &stbl_p));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&wrap_full_box(b"mdhd", 1, 0, &mdhd));
    mdia_p.extend_from_slice(&wrap_full_box(b"hdlr", 0, 0, &hdlr));
    mdia_p.extend_from_slice(&wrap_box(b"minf", &minf_p));

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&wrap_full_box(b"tkhd", 1, 3, &tkhd));
    trak_p.extend_from_slice(&wrap_box(b"mdia", &mdia_p));
    moov_p.extend_from_slice(&wrap_box(b"trak", &trak_p));

    // mvex: mehd (v1 64-bit fragment_duration) + trex (track 1 defaults)
    let mut mvex_p = Vec::new();
    mvex_p.extend_from_slice(&wrap_full_box(b"mehd", 1, 0, &0u64.to_be_bytes()));
    let mut trex = Vec::with_capacity(20);
    trex.extend_from_slice(&1u32.to_be_bytes()); // track_id
    trex.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
    trex.extend_from_slice(&1500u32.to_be_bytes()); // default_sample_duration
    trex.extend_from_slice(&0u32.to_be_bytes()); // default_sample_size
    trex.extend_from_slice(&0x0101_0000u32.to_be_bytes()); // default non-sync sample flags
    mvex_p.extend_from_slice(&wrap_full_box(b"trex", 0, 0, &trex));
    moov_p.extend_from_slice(&wrap_box(b"mvex", &mvex_p));

    wrap_box(b"moov", &moov_p)
}

fn build_sample_entry(cfg: &VideoTrackConfig) -> Vec<u8> {
    let mut p = Vec::with_capacity(96);
    p.extend_from_slice(&[0u8; 6]);
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&[0u8; 16]);
    p.extend_from_slice(&(cfg.width as u16).to_be_bytes());
    p.extend_from_slice(&(cfg.height as u16).to_be_bytes());
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(&1u16.to_be_bytes());
    p.extend_from_slice(&[0u8; 32]);
    p.extend_from_slice(&0x0018u16.to_be_bytes());
    p.extend_from_slice(&0xFFFFu16.to_be_bytes());

    match cfg.codec {
        VideoCodec::H264 => {
            let mut avcc = Vec::new();
            let (profile, compat, level) = cfg
                .sps
                .first()
                .filter(|s| s.len() >= 4)
                .map(|s| (s[1], s[2], s[3]))
                .unwrap_or((100, 0, 41));
            avcc.extend_from_slice(&[
                1,
                profile,
                compat,
                level,
                0xFF,
                0xE0 | (cfg.sps.len().min(31) as u8),
            ]);
            for sps in cfg.sps.iter().take(31) {
                avcc.extend_from_slice(&(sps.len() as u16).to_be_bytes());
                avcc.extend_from_slice(sps);
            }
            avcc.push(cfg.pps.len().min(255) as u8);
            for pps in cfg.pps.iter().take(255) {
                avcc.extend_from_slice(&(pps.len() as u16).to_be_bytes());
                avcc.extend_from_slice(pps);
            }
            p.extend_from_slice(&wrap_box(b"avcC", &avcc));
            wrap_box(b"avc1", &p)
        }
        VideoCodec::Hevc => {
            let mut hvcc = vec![
                1, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 120, 0xF0,
                0x00, 0xFC, 0xFD, 0xF8, 0xF8, 0x00, 0x00, 0x0F,
            ];
            let arrays = [
                !cfg.vps.is_empty(),
                !cfg.sps.is_empty(),
                !cfg.pps.is_empty(),
            ]
            .into_iter()
            .filter(|&b| b)
            .count() as u8;
            hvcc.push(arrays);
            for (nal_type, list) in [(32u8, &cfg.vps), (33u8, &cfg.sps), (34u8, &cfg.pps)] {
                if list.is_empty() {
                    continue;
                }
                hvcc.push(0x80 | nal_type);
                hvcc.extend_from_slice(&(list.len() as u16).to_be_bytes());
                for nal in list {
                    hvcc.extend_from_slice(&(nal.len() as u16).to_be_bytes());
                    hvcc.extend_from_slice(nal);
                }
            }
            p.extend_from_slice(&wrap_box(b"hvcC", &hvcc));
            wrap_box(b"hvc1", &p)
        }
        VideoCodec::Av1 => {
            let av1c = cfg
                .av1_config
                .clone()
                .unwrap_or_else(|| vec![0x81, 0x08, 0x0C, 0x00]);
            p.extend_from_slice(&wrap_box(b"av1C", &av1c));
            wrap_box(b"av01", &p)
        }
    }
}

fn build_moof(seq: u32, base_decode_time_ticks: u64, samples: &[(Vec<u8>, u32, bool)]) -> Vec<u8> {
    let mfhd = wrap_full_box(b"mfhd", 0, 0, &seq.to_be_bytes());

    // tfhd flags: 0x020000 (default-base-is-moof)
    let tfhd = wrap_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
    // tfdt version 1 (64-bit baseMediaDecodeTime)
    let tfdt = wrap_full_box(b"tfdt", 1, 0, &base_decode_time_ticks.to_be_bytes());

    // trun flags: data_offset (0x01) + duration (0x100) + size (0x200) + flags (0x400)
    let trun_flags: u32 = 0x000001 | 0x000100 | 0x000200 | 0x000400;
    let build_trun_with_offset = |data_offset: i32| {
        let mut p = Vec::with_capacity(8 + samples.len() * 12);
        p.extend_from_slice(&(samples.len() as u32).to_be_bytes());
        p.extend_from_slice(&data_offset.to_be_bytes());
        for (data, dur, is_kf) in samples {
            p.extend_from_slice(&dur.to_be_bytes());
            p.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let sample_flags: u32 = if *is_kf { 0x0200_0000 } else { 0x0101_0000 };
            p.extend_from_slice(&sample_flags.to_be_bytes());
        }
        wrap_full_box(b"trun", 0, trun_flags, &p)
    };

    // Pass 1 to compute exact moof byte size so `data_offset = moof_size + 8` points to mdat payload.
    let trun_placeholder = build_trun_with_offset(0);
    let mut traf_p = Vec::with_capacity(tfhd.len() + tfdt.len() + trun_placeholder.len());
    traf_p.extend_from_slice(&tfhd);
    traf_p.extend_from_slice(&tfdt);
    traf_p.extend_from_slice(&trun_placeholder);
    let moof_size = (8 + mfhd.len() + 8 + traf_p.len()) as i32;

    let trun_final = build_trun_with_offset(moof_size + 8);
    let mut traf_final = Vec::with_capacity(tfhd.len() + tfdt.len() + trun_final.len());
    traf_final.extend_from_slice(&tfhd);
    traf_final.extend_from_slice(&tfdt);
    traf_final.extend_from_slice(&trun_final);
    let traf = wrap_box(b"traf", &traf_final);

    let mut moof_p = Vec::with_capacity(mfhd.len() + traf.len());
    moof_p.extend_from_slice(&mfhd);
    moof_p.extend_from_slice(&traf);
    wrap_box(b"moof", &moof_p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::inspect_mp4;
    use bytes::Bytes;
    use tempfile::tempdir;

    #[test]
    fn fmp4_survives_simulated_power_cut_and_repairs_in_place() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("crash_session.mp4");

        let idr: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
        ];
        let p_frame: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];

        // Write 3 full 1-second GOPs (180 frames at 60 fps) and simulate crash by NOT calling finalize().
        {
            let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
            let mut writer = Fmp4Writer::create(&path, vcfg).expect("create fmp4");
            for i in 0..180i64 {
                let is_kf = i % 60 == 0;
                writer
                    .push_packet(EncodedPacket {
                        track_id: 0,
                        media: MediaKind::Video,
                        pts_us: i * 16_667,
                        dts_us: i * 16_667,
                        duration_us: 16_667,
                        is_keyframe: is_kf,
                        format: BitstreamFormat::AnnexB,
                        data: Bytes::from(if is_kf { idr.clone() } else { p_frame.clone() }),
                    })
                    .expect("push");
            }
            writer.flush_pending_gop().expect("flush 3rd gop");
            // Drop without finalize() -> mvhd/mehd duration is still 0!
        }

        // Append a simulated half-written corrupt trailing moof fragment (power loss mid-write).
        let valid_len = std::fs::metadata(&path).expect("meta").len();
        {
            let mut f = OpenOptions::new().append(true).open(&path).expect("append");
            f.write_all(&9999u32.to_be_bytes()).expect("corrupt hdr");
            f.write_all(b"moof").expect("corrupt tag");
            f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x00, 0x11])
                .expect("partial bytes");
        }

        let report = repair_fmp4_in_place(&path).expect("repair in place");
        assert!(report.was_modified);
        assert_eq!(report.valid_fragments, 3);
        assert_eq!(report.repaired_size, valid_len);
        assert_eq!(report.truncated_bytes, 14);
        assert!((2950..=3050).contains(&report.duration_ms));

        let bytes = std::fs::read(&path).expect("read repaired");
        let info = inspect_mp4(&bytes).expect("inspect repaired");
        assert!(info.fast_start);
        assert!((2950..=3050).contains(&info.movie_duration_ms));
    }
}
