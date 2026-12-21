use std::fs;
use std::path::Path;

use bytes::Bytes;
use qlen_core::{
    write_fast_start_mp4_to_path, AudioCodec, AudioTrackConfig, BitstreamFormat, EncodedPacket,
    MediaKind, MuxReport, VideoCodec, VideoTrackConfig,
};

use crate::{ExportError, ExportResult};

/// Pure-Rust, zero-dependency, keyframe-accurate lossless MP4 trimmer (Stage 3 #10).
///
/// Parses the input ISO BMFF MP4 sample tables (`stsd`, `stts`, `stss`, `stsz`, `stco`/`co64`),
/// anchors the cut point cleanly on the nearest video IDR keyframe at or before `start_ms`,
/// extracts all video and audio samples within `[anchored_start, end_ms]` with ZERO re-encoding
/// and ZERO quality loss, and writes a fresh Fast-Start MP4 directly.
pub fn lossless_trim_mp4(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
) -> ExportResult<MuxReport> {
    if end_ms <= start_ms {
        return Err(ExportError::Failed(
            "trim end_ms must be greater than start_ms".into(),
        ));
    }

    let raw = fs::read(input_path).map_err(|e| {
        ExportError::Failed(format!("failed to read {}: {e}", input_path.display()))
    })?;
    let parsed = parse_mp4_tracks(&raw)?;

    let video = parsed
        .video
        .ok_or_else(|| ExportError::Failed("input MP4 contains no supported video track".into()))?;
    if video.samples.is_empty() {
        return Err(ExportError::Failed("video track has zero samples".into()));
    }

    let start_us = (start_ms as i64) * 1_000;
    let end_us = (end_ms as i64) * 1_000;

    // Anchor on the latest IDR keyframe at or before start_us (fallback: sample 0).
    let mut start_sample_idx = 0usize;
    for (idx, s) in video.samples.iter().enumerate() {
        if s.is_keyframe && s.pts_us <= start_us {
            start_sample_idx = idx;
        }
    }

    let origin_pts_us = video.samples[start_sample_idx].pts_us;
    let mut packets: Vec<EncodedPacket> = Vec::new();

    for s in video.samples.iter().skip(start_sample_idx) {
        if s.pts_us > end_us && !packets.is_empty() {
            break;
        }
        let end = (s.offset as usize).saturating_add(s.size as usize);
        if end > raw.len() {
            return Err(ExportError::Failed(
                "MP4 sample offset out of bounds".into(),
            ));
        }
        let rebased_pts = s.pts_us.saturating_sub(origin_pts_us);
        packets.push(EncodedPacket {
            track_id: 0,
            media: MediaKind::Video,
            pts_us: rebased_pts,
            dts_us: rebased_pts,
            duration_us: s.duration_us,
            is_keyframe: s.is_keyframe,
            format: match video.config.codec {
                VideoCodec::Av1 => BitstreamFormat::Raw,
                VideoCodec::H264 | VideoCodec::Hevc => BitstreamFormat::LengthPrefixed4,
            },
            data: Bytes::copy_from_slice(&raw[s.offset as usize..end]),
        });
    }

    if packets.is_empty() {
        return Err(ExportError::Failed(
            "selected trim range contains zero video samples".into(),
        ));
    }

    let mut audio_cfgs = Vec::new();
    for (a_idx, atrack) in parsed.audio.iter().enumerate() {
        let track_id = (1 + a_idx) as u8;
        let mut cfg = atrack.config.clone();
        cfg.track_id = track_id;
        let mut added = false;

        for s in &atrack.samples {
            if s.pts_us < origin_pts_us {
                continue;
            }
            if s.pts_us > end_us {
                break;
            }
            let end = (s.offset as usize).saturating_add(s.size as usize);
            if end > raw.len() {
                continue;
            }
            let rebased_pts = s.pts_us.saturating_sub(origin_pts_us);
            packets.push(EncodedPacket {
                track_id,
                media: MediaKind::Audio,
                pts_us: rebased_pts,
                dts_us: rebased_pts,
                duration_us: s.duration_us,
                is_keyframe: true,
                format: BitstreamFormat::Raw,
                data: Bytes::copy_from_slice(&raw[s.offset as usize..end]),
            });
            added = true;
        }
        if added {
            audio_cfgs.push(cfg);
        }
    }

    write_fast_start_mp4_to_path(output_path, &video.config, &audio_cfgs, &packets)
        .map_err(|e| ExportError::Failed(format!("lossless trim mux failed: {e}")))
}

struct ParsedSample {
    offset: u64,
    size: u32,
    pts_us: i64,
    duration_us: u32,
    is_keyframe: bool,
}

struct ParsedVideoTrack {
    config: VideoTrackConfig,
    samples: Vec<ParsedSample>,
}

struct ParsedAudioTrack {
    config: AudioTrackConfig,
    samples: Vec<ParsedSample>,
}

struct ParsedMp4 {
    video: Option<ParsedVideoTrack>,
    audio: Vec<ParsedAudioTrack>,
}

fn parse_mp4_tracks(data: &[u8]) -> ExportResult<ParsedMp4> {
    let mut moov: Option<&[u8]> = None;
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let (fourcc, hdr_len, box_size) = read_box_hdr(data, pos)?;
        if &fourcc == b"moov" {
            moov = Some(&data[pos + hdr_len..pos + box_size]);
            break;
        }
        pos += box_size;
    }
    let moov = moov.ok_or_else(|| ExportError::Failed("missing moov box".into()))?;

    let mut video: Option<ParsedVideoTrack> = None;
    let mut audio: Vec<ParsedAudioTrack> = Vec::new();

    let mut mpos = 0usize;
    while mpos + 8 <= moov.len() {
        let (fourcc, hdr_len, box_size) = read_box_hdr(moov, mpos)?;
        if &fourcc == b"trak" {
            let trak_payload = &moov[mpos + hdr_len..mpos + box_size];
            if let Some(parsed) = parse_single_trak(trak_payload)? {
                match parsed {
                    SingleTrak::Video(v) if video.is_none() => video = Some(v),
                    SingleTrak::Audio(a) => audio.push(a),
                    _ => {}
                }
            }
        }
        mpos += box_size;
    }

    Ok(ParsedMp4 { video, audio })
}

enum SingleTrak {
    Video(ParsedVideoTrack),
    Audio(ParsedAudioTrack),
}

fn parse_single_trak(trak: &[u8]) -> ExportResult<Option<SingleTrak>> {
    let Some(mdia) = find_child_box(trak, b"mdia") else {
        return Ok(None);
    };
    let timescale = find_child_box(mdia, b"mdhd")
        .and_then(parse_mdhd_timescale)
        .unwrap_or(90_000)
        .max(1);
    let (handler_type, handler_name) = find_child_box(mdia, b"hdlr")
        .and_then(parse_hdlr)
        .unwrap_or((*b"unkn", String::new()));

    let Some(minf) = find_child_box(mdia, b"minf") else {
        return Ok(None);
    };
    let Some(stbl) = find_child_box(minf, b"stbl") else {
        return Ok(None);
    };
    let Some(stsd) = find_child_box(stbl, b"stsd") else {
        return Ok(None);
    };

    let sample_sizes = find_child_box(stbl, b"stsz")
        .map(parse_stsz)
        .unwrap_or_default();
    if sample_sizes.is_empty() {
        return Ok(None);
    }
    let sample_durations = find_child_box(stbl, b"stts")
        .map(parse_stts)
        .unwrap_or_default();
    let sync_set: std::collections::HashSet<u32> = find_child_box(stbl, b"stss")
        .map(parse_stss)
        .unwrap_or_default()
        .into_iter()
        .collect();
    let chunk_offsets = if let Some(co64) = find_child_box(stbl, b"co64") {
        parse_co64(co64)
    } else if let Some(stco) = find_child_box(stbl, b"stco") {
        parse_stco(stco)
    } else {
        Vec::new()
    };
    let stsc = find_child_box(stbl, b"stsc")
        .map(parse_stsc)
        .unwrap_or_default();

    let sample_offsets = expand_sample_offsets(&sample_sizes, &chunk_offsets, &stsc);
    if sample_offsets.len() != sample_sizes.len() {
        return Err(ExportError::Failed(
            "failed to reconstruct MP4 sample chunk offsets".into(),
        ));
    }

    let mut samples = Vec::with_capacity(sample_sizes.len());
    let mut cur_ticks = 0u64;
    for (idx, (&size, &offset)) in sample_sizes.iter().zip(&sample_offsets).enumerate() {
        let dur_ticks = sample_durations.get(idx).copied().unwrap_or(1500);
        let pts_us = ((u128::from(cur_ticks) * 1_000_000u128) / u128::from(timescale)) as i64;
        let duration_us =
            ((u128::from(dur_ticks) * 1_000_000u128) / u128::from(timescale)).max(1) as u32;
        let is_keyframe = sync_set.is_empty() || sync_set.contains(&((idx + 1) as u32));
        cur_ticks = cur_ticks.saturating_add(u64::from(dur_ticks));
        samples.push(ParsedSample {
            offset,
            size,
            pts_us,
            duration_us,
            is_keyframe,
        });
    }

    if &handler_type == b"vide" {
        let vcfg = parse_video_stsd(stsd)?;
        return Ok(Some(SingleTrak::Video(ParsedVideoTrack {
            config: vcfg,
            samples,
        })));
    }
    if &handler_type == b"soun" {
        let name = if handler_name.is_empty() {
            "Audio".to_string()
        } else {
            handler_name
        };
        let acfg = parse_audio_stsd(stsd, name, timescale)?;
        return Ok(Some(SingleTrak::Audio(ParsedAudioTrack {
            config: acfg,
            samples,
        })));
    }

    Ok(None)
}

fn parse_video_stsd(stsd: &[u8]) -> ExportResult<VideoTrackConfig> {
    if stsd.len() < 16 {
        return Err(ExportError::Failed("truncated video stsd".into()));
    }
    let entry_slice = &stsd[8..];
    let (fourcc, hdr_len, box_size) = read_box_hdr(entry_slice, 0)?;
    let entry = &entry_slice[hdr_len..box_size];
    if entry.len() < 78 {
        return Err(ExportError::Failed("truncated visual sample entry".into()));
    }
    let width = u32::from(u16::from_be_bytes([entry[24], entry[25]]));
    let height = u32::from(u16::from_be_bytes([entry[26], entry[27]]));
    let children = &entry[78..];

    let mut cfg = VideoTrackConfig::new_h264(width, height, 60, 1);
    match &fourcc {
        b"avc1" | b"avc3" => {
            cfg.codec = VideoCodec::H264;
            if let Some(avcc) = find_child_box(children, b"avcC") {
                parse_avcc(avcc, &mut cfg);
            }
        }
        b"hvc1" | b"hev1" => {
            cfg.codec = VideoCodec::Hevc;
            if let Some(hvcc) = find_child_box(children, b"hvcC") {
                parse_hvcc(hvcc, &mut cfg);
            }
        }
        b"av01" => {
            cfg.codec = VideoCodec::Av1;
            if let Some(av1c) = find_child_box(children, b"av1C") {
                cfg.av1_config = Some(av1c.to_vec());
            }
        }
        _ => {
            return Err(ExportError::Failed(format!(
                "unsupported video FourCC {:?}",
                String::from_utf8_lossy(&fourcc)
            )));
        }
    }
    Ok(cfg)
}

fn parse_avcc(avcc: &[u8], cfg: &mut VideoTrackConfig) {
    if avcc.len() < 7 {
        return;
    }
    let num_sps = (avcc[5] & 0x1F) as usize;
    let mut p = 6usize;
    for _ in 0..num_sps {
        if p + 2 > avcc.len() {
            return;
        }
        let len = u16::from_be_bytes([avcc[p], avcc[p + 1]]) as usize;
        p += 2;
        if p + len > avcc.len() {
            return;
        }
        cfg.sps.push(avcc[p..p + len].to_vec());
        p += len;
    }
    if p >= avcc.len() {
        return;
    }
    let num_pps = avcc[p] as usize;
    p += 1;
    for _ in 0..num_pps {
        if p + 2 > avcc.len() {
            return;
        }
        let len = u16::from_be_bytes([avcc[p], avcc[p + 1]]) as usize;
        p += 2;
        if p + len > avcc.len() {
            return;
        }
        cfg.pps.push(avcc[p..p + len].to_vec());
        p += len;
    }
}

fn parse_hvcc(hvcc: &[u8], cfg: &mut VideoTrackConfig) {
    if hvcc.len() < 23 {
        return;
    }
    let num_arrays = hvcc[22] as usize;
    let mut p = 23usize;
    for _ in 0..num_arrays {
        if p + 3 > hvcc.len() {
            return;
        }
        let nal_type = hvcc[p] & 0x3F;
        let num_nalus = u16::from_be_bytes([hvcc[p + 1], hvcc[p + 2]]) as usize;
        p += 3;
        for _ in 0..num_nalus {
            if p + 2 > hvcc.len() {
                return;
            }
            let len = u16::from_be_bytes([hvcc[p], hvcc[p + 1]]) as usize;
            p += 2;
            if p + len > hvcc.len() {
                return;
            }
            let slice = hvcc[p..p + len].to_vec();
            match nal_type {
                32 => cfg.vps.push(slice),
                33 => cfg.sps.push(slice),
                34 => cfg.pps.push(slice),
                _ => {}
            }
            p += len;
        }
    }
}

fn parse_audio_stsd(stsd: &[u8], name: String, timescale: u32) -> ExportResult<AudioTrackConfig> {
    if stsd.len() < 16 {
        return Err(ExportError::Failed("truncated audio stsd".into()));
    }
    let entry_slice = &stsd[8..];
    let (fourcc, hdr_len, box_size) = read_box_hdr(entry_slice, 0)?;
    let entry = &entry_slice[hdr_len..box_size];
    if entry.len() < 28 {
        return Err(ExportError::Failed("truncated audio sample entry".into()));
    }
    let channels = u16::from_be_bytes([entry[16], entry[17]]).max(1);
    let sample_rate =
        (u32::from_be_bytes([entry[24], entry[25], entry[26], entry[27]]) >> 16).max(timescale);
    let codec = if &fourcc == b"Opus" {
        AudioCodec::Opus
    } else {
        AudioCodec::AacLc
    };
    let mut cfg = AudioTrackConfig::new_aac(1, name, sample_rate, channels);
    cfg.codec = codec;
    Ok(cfg)
}

fn read_box_hdr(buf: &[u8], pos: usize) -> ExportResult<([u8; 4], usize, usize)> {
    if pos + 8 > buf.len() {
        return Err(ExportError::Failed("truncated MP4 box header".into()));
    }
    let size32 = u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
    let fourcc = [buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]];
    let (hdr_len, box_size) = if size32 == 1 {
        if pos + 16 > buf.len() {
            return Err(ExportError::Failed("truncated 64-bit box header".into()));
        }
        let sz = u64::from_be_bytes([
            buf[pos + 8],
            buf[pos + 9],
            buf[pos + 10],
            buf[pos + 11],
            buf[pos + 12],
            buf[pos + 13],
            buf[pos + 14],
            buf[pos + 15],
        ]) as usize;
        (16, sz)
    } else if size32 == 0 {
        (8, buf.len() - pos)
    } else {
        (8, size32 as usize)
    };
    if box_size < hdr_len || pos + box_size > buf.len() {
        return Err(ExportError::Failed("corrupt MP4 box length".into()));
    }
    Ok((fourcc, hdr_len, box_size))
}

fn find_child_box<'a>(parent: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    let mut pos = 0usize;
    while pos + 8 <= parent.len() {
        let Ok((fourcc, hdr_len, box_size)) = read_box_hdr(parent, pos) else {
            break;
        };
        if &fourcc == target {
            return Some(&parent[pos + hdr_len..pos + box_size]);
        }
        pos += box_size;
    }
    None
}

fn parse_mdhd_timescale(mdhd: &[u8]) -> Option<u32> {
    if mdhd.is_empty() {
        return None;
    }
    if mdhd[0] == 1 && mdhd.len() >= 24 {
        Some(u32::from_be_bytes([mdhd[20], mdhd[21], mdhd[22], mdhd[23]]))
    } else if mdhd.len() >= 16 {
        Some(u32::from_be_bytes([mdhd[12], mdhd[13], mdhd[14], mdhd[15]]))
    } else {
        None
    }
}

fn parse_hdlr(hdlr: &[u8]) -> Option<([u8; 4], String)> {
    if hdlr.len() < 24 {
        return None;
    }
    let fourcc = [hdlr[8], hdlr[9], hdlr[10], hdlr[11]];
    let name_bytes = &hdlr[24..];
    let end = name_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(name_bytes.len());
    let name = String::from_utf8_lossy(&name_bytes[..end]).into_owned();
    Some((fourcc, name))
}

fn parse_stsz(stsz: &[u8]) -> Vec<u32> {
    if stsz.len() < 12 {
        return Vec::new();
    }
    let uniform = u32::from_be_bytes([stsz[4], stsz[5], stsz[6], stsz[7]]);
    let count = u32::from_be_bytes([stsz[8], stsz[9], stsz[10], stsz[11]]) as usize;
    if uniform != 0 {
        return vec![uniform; count];
    }
    let mut out = Vec::with_capacity(count);
    let mut p = 12usize;
    for _ in 0..count {
        if p + 4 > stsz.len() {
            break;
        }
        out.push(u32::from_be_bytes([
            stsz[p],
            stsz[p + 1],
            stsz[p + 2],
            stsz[p + 3],
        ]));
        p += 4;
    }
    out
}

fn parse_stts(stts: &[u8]) -> Vec<u32> {
    if stts.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([stts[4], stts[5], stts[6], stts[7]]) as usize;
    let mut out = Vec::new();
    let mut p = 8usize;
    for _ in 0..count {
        if p + 8 > stts.len() {
            break;
        }
        let n = u32::from_be_bytes([stts[p], stts[p + 1], stts[p + 2], stts[p + 3]]);
        let d = u32::from_be_bytes([stts[p + 4], stts[p + 5], stts[p + 6], stts[p + 7]]);
        p += 8;
        out.extend(std::iter::repeat_n(d, n as usize));
    }
    out
}

fn parse_stss(stss: &[u8]) -> Vec<u32> {
    if stss.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([stss[4], stss[5], stss[6], stss[7]]) as usize;
    let mut out = Vec::with_capacity(count);
    let mut p = 8usize;
    for _ in 0..count {
        if p + 4 > stss.len() {
            break;
        }
        out.push(u32::from_be_bytes([
            stss[p],
            stss[p + 1],
            stss[p + 2],
            stss[p + 3],
        ]));
        p += 4;
    }
    out
}

fn parse_stco(stco: &[u8]) -> Vec<u64> {
    if stco.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([stco[4], stco[5], stco[6], stco[7]]) as usize;
    let mut out = Vec::with_capacity(count);
    let mut p = 8usize;
    for _ in 0..count {
        if p + 4 > stco.len() {
            break;
        }
        out.push(u64::from(u32::from_be_bytes([
            stco[p],
            stco[p + 1],
            stco[p + 2],
            stco[p + 3],
        ])));
        p += 4;
    }
    out
}

fn parse_co64(co64: &[u8]) -> Vec<u64> {
    if co64.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([co64[4], co64[5], co64[6], co64[7]]) as usize;
    let mut out = Vec::with_capacity(count);
    let mut p = 8usize;
    for _ in 0..count {
        if p + 8 > co64.len() {
            break;
        }
        out.push(u64::from_be_bytes([
            co64[p],
            co64[p + 1],
            co64[p + 2],
            co64[p + 3],
            co64[p + 4],
            co64[p + 5],
            co64[p + 6],
            co64[p + 7],
        ]));
        p += 8;
    }
    out
}

fn parse_stsc(stsc: &[u8]) -> Vec<(u32, u32)> {
    if stsc.len() < 8 {
        return Vec::new();
    }
    let count = u32::from_be_bytes([stsc[4], stsc[5], stsc[6], stsc[7]]) as usize;
    let mut out = Vec::with_capacity(count);
    let mut p = 8usize;
    for _ in 0..count {
        if p + 12 > stsc.len() {
            break;
        }
        let first_chunk = u32::from_be_bytes([stsc[p], stsc[p + 1], stsc[p + 2], stsc[p + 3]]);
        let spc = u32::from_be_bytes([stsc[p + 4], stsc[p + 5], stsc[p + 6], stsc[p + 7]]);
        p += 12;
        out.push((first_chunk, spc));
    }
    out
}

fn expand_sample_offsets(sizes: &[u32], chunk_offsets: &[u64], stsc: &[(u32, u32)]) -> Vec<u64> {
    if chunk_offsets.len() == sizes.len() {
        return chunk_offsets.to_vec();
    }
    let mut offsets = Vec::with_capacity(sizes.len());
    let mut sample_idx = 0usize;
    for (chunk_i, &chunk_off) in chunk_offsets.iter().enumerate() {
        let chunk_num = (chunk_i + 1) as u32;
        let spc = stsc
            .iter()
            .rev()
            .find(|(first, _)| *first <= chunk_num)
            .map(|(_, s)| *s as usize)
            .unwrap_or(1);
        let mut cur_off = chunk_off;
        for _ in 0..spc {
            if sample_idx >= sizes.len() {
                break;
            }
            offsets.push(cur_off);
            cur_off = cur_off.saturating_add(u64::from(sizes[sample_idx]));
            sample_idx += 1;
        }
    }
    offsets
}

#[cfg(test)]
mod tests {
    use super::*;
    use qlen_core::inspect_mp4;
    use tempfile::tempdir;

    #[test]
    fn lossless_trim_anchors_on_keyframe_and_preserves_audio_zero_reencode() {
        let dir = tempdir().expect("tempdir");
        let src = dir.path().join("source.mp4");
        let dst = dir.path().join("trimmed.mp4");

        let idr: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
        ];
        let p_frame: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];

        // 5 seconds at 30 fps (150 frames), keyframes every 1s (0s, 1s, 2s, 3s, 4s).
        let mut pkts = Vec::new();
        for i in 0..150i64 {
            let pts_us = i * 33_333;
            let is_kf = i % 30 == 0;
            pkts.push(EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us,
                dts_us: pts_us,
                duration_us: 33_333,
                is_keyframe: is_kf,
                format: BitstreamFormat::AnnexB,
                data: Bytes::from(if is_kf { idr.clone() } else { p_frame.clone() }),
            });
            pkts.push(EncodedPacket {
                track_id: 1,
                media: MediaKind::Audio,
                pts_us,
                dts_us: pts_us,
                duration_us: 33_333,
                is_keyframe: true,
                format: BitstreamFormat::Raw,
                data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            });
        }

        let vcfg = VideoTrackConfig::new_h264(1920, 1080, 30, 1);
        let acfg = vec![AudioTrackConfig::new_aac(1, "Mix", 48_000, 2)];
        write_fast_start_mp4_to_path(&src, &vcfg, &acfg, &pkts).expect("write src");

        // Trim [1500 ms, 4000 ms] -> anchors cleanly on 1000 ms IDR keyframe!
        let rep = lossless_trim_mp4(&src, &dst, 1_500, 4_000).expect("trim");
        assert!(rep.first_video_sample_is_keyframe);
        assert_eq!(rep.audio_tracks, 1);
        assert!((2900..=3200).contains(&rep.duration_ms));

        let trimmed_bytes = fs::read(&dst).expect("read trimmed");
        let info = inspect_mp4(&trimmed_bytes).expect("inspect trimmed");
        assert!(info.fast_start);
        assert_eq!(info.first_video_sync_sample, Some(1));
        assert_eq!(info.track_count, 2);
    }
}
