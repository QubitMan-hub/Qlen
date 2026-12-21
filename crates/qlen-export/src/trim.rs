use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use bytes::Bytes;
use qlen_core::{
    write_fast_start_mp4_to_path, AudioCodec, AudioTrackConfig, BitstreamFormat, EncodedPacket,
    MediaKind, MuxReport, VideoCodec, VideoTrackConfig,
};

use crate::{ExportError, ExportResult};

const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MOOF_BYTES: u64 = 16 * 1024 * 1024;

/// Pure-Rust, zero-dependency, streaming keyframe-accurate lossless MP4 & fMP4 trimmer.
///
/// Streams directly from disk (never calls `fs::read()` on multi-GB recordings) and supports BOTH
/// standard Fast-Start MP4s (`stsz`/`stco`/`co64`) and fragmented fMP4s (`moof`/`traf`/`trun`),
/// anchoring the cut cleanly on the nearest video IDR keyframe at or before `start_ms`.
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

    let mut file = File::open(input_path).map_err(|e| {
        ExportError::Failed(format!("failed to open {}: {e}", input_path.display()))
    })?;
    let file_len = file
        .metadata()
        .map_err(|e| ExportError::Failed(format!("metadata failed: {e}")))?
        .len();

    let parsed = parse_mp4_tracks_streaming(&mut file, file_len)?;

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
        let end = s.offset.saturating_add(u64::from(s.size));
        if end > file_len {
            return Err(ExportError::Failed(
                "MP4 sample offset out of bounds".into(),
            ));
        }
        let mut buf = vec![0u8; s.size as usize];
        file.seek(SeekFrom::Start(s.offset))
            .map_err(|e| ExportError::Failed(format!("seek video sample: {e}")))?;
        file.read_exact(&mut buf)
            .map_err(|e| ExportError::Failed(format!("read video sample: {e}")))?;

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
            data: Bytes::from(buf),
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
            let end = s.offset.saturating_add(u64::from(s.size));
            if end > file_len {
                continue;
            }
            let mut buf = vec![0u8; s.size as usize];
            if file.seek(SeekFrom::Start(s.offset)).is_err() || file.read_exact(&mut buf).is_err() {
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
                data: Bytes::from(buf),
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
    mp4_track_id: u32,
    timescale: u32,
    config: VideoTrackConfig,
    samples: Vec<ParsedSample>,
}

struct ParsedAudioTrack {
    mp4_track_id: u32,
    timescale: u32,
    config: AudioTrackConfig,
    samples: Vec<ParsedSample>,
}

struct ParsedMp4 {
    video: Option<ParsedVideoTrack>,
    audio: Vec<ParsedAudioTrack>,
}

fn read_file_box_hdr(
    file: &mut File,
    pos: u64,
    file_len: u64,
) -> ExportResult<([u8; 4], u64, u64)> {
    let mut hdr = [0u8; 16];
    let to_read = (file_len - pos).min(16) as usize;
    file.seek(SeekFrom::Start(pos))
        .map_err(|e| ExportError::Failed(format!("seek box header: {e}")))?;
    file.read_exact(&mut hdr[..to_read])
        .map_err(|e| ExportError::Failed(format!("read box header: {e}")))?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let fourcc = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (box_size, hdr_len) = if size32 == 1 {
        if to_read < 16 {
            return Err(ExportError::Failed("truncated 64-bit box header".into()));
        }
        let sz = u64::from_be_bytes([
            hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
        ]);
        (sz, 16u64)
    } else if size32 == 0 {
        (file_len - pos, 8u64)
    } else {
        (u64::from(size32), 8u64)
    };
    if box_size < hdr_len || pos.saturating_add(box_size) > file_len {
        return Err(ExportError::Failed("corrupt MP4 box bounds".into()));
    }
    Ok((fourcc, hdr_len, box_size))
}

fn parse_mp4_tracks_streaming(file: &mut File, file_len: u64) -> ExportResult<ParsedMp4> {
    let mut moov_buf: Option<Vec<u8>> = None;
    let mut moof_positions: Vec<(u64, u64, u64)> = Vec::new(); // (moof_start, payload_start, payload_len)

    let mut pos: u64 = 0;
    while pos + 8 <= file_len {
        let Ok((fourcc, hdr_len, box_size)) = read_file_box_hdr(file, pos, file_len) else {
            break;
        };
        if &fourcc == b"moov" {
            let payload_len = box_size - hdr_len;
            if payload_len > MAX_MOOV_BYTES {
                return Err(ExportError::Failed("moov exceeds 32 MiB limit".into()));
            }
            let mut buf = vec![0u8; payload_len as usize];
            file.seek(SeekFrom::Start(pos + hdr_len))
                .map_err(|e| ExportError::Failed(format!("seek moov: {e}")))?;
            file.read_exact(&mut buf)
                .map_err(|e| ExportError::Failed(format!("read moov: {e}")))?;
            moov_buf = Some(buf);
        } else if &fourcc == b"moof" {
            let payload_len = box_size - hdr_len;
            if payload_len <= MAX_MOOF_BYTES {
                moof_positions.push((pos, pos + hdr_len, payload_len));
            }
        }
        pos += box_size;
    }

    let moov = moov_buf.ok_or_else(|| ExportError::Failed("missing moov box".into()))?;
    let mut video: Option<ParsedVideoTrack> = None;
    let mut audio: Vec<ParsedAudioTrack> = Vec::new();
    let mut trex_defaults: HashMap<u32, (u32, u32, u32)> = HashMap::new(); // tid -> (dur, size, flags)

    let mut mpos = 0usize;
    while mpos + 8 <= moov.len() {
        let (fourcc, hdr_len, box_size) = read_box_hdr(&moov, mpos)?;
        let payload = &moov[mpos + hdr_len..mpos + box_size];
        if &fourcc == b"trak" {
            if let Some(parsed) = parse_single_trak(payload)? {
                match parsed {
                    SingleTrak::Video(v) if video.is_none() => video = Some(v),
                    SingleTrak::Audio(a) => audio.push(a),
                    _ => {}
                }
            }
        } else if &fourcc == b"mvex" {
            parse_mvex_defaults(payload, &mut trex_defaults);
        }
        mpos += box_size;
    }

    // If fragmented fMP4 (`moof` boxes present), populate samples directly from every `moof`/`traf`.
    if !moof_positions.is_empty() {
        for (moof_start, payload_start, payload_len) in moof_positions {
            let mut moof_data = vec![0u8; payload_len as usize];
            file.seek(SeekFrom::Start(payload_start))
                .map_err(|e| ExportError::Failed(format!("seek moof: {e}")))?;
            file.read_exact(&mut moof_data)
                .map_err(|e| ExportError::Failed(format!("read moof: {e}")))?;
            append_moof_samples(
                moof_start,
                &moof_data,
                &trex_defaults,
                video.as_mut(),
                &mut audio,
            )?;
        }
    }

    Ok(ParsedMp4 { video, audio })
}

fn parse_mvex_defaults(mvex: &[u8], out: &mut HashMap<u32, (u32, u32, u32)>) {
    let mut pos = 0usize;
    while pos + 8 <= mvex.len() {
        let Ok((fourcc, hdr_len, box_size)) = read_box_hdr(mvex, pos) else {
            break;
        };
        let payload = &mvex[pos + hdr_len..pos + box_size];
        if &fourcc == b"trex" && payload.len() >= 24 {
            let tid = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let def_dur = u32::from_be_bytes([payload[12], payload[13], payload[14], payload[15]]);
            let def_sz = u32::from_be_bytes([payload[16], payload[17], payload[18], payload[19]]);
            let def_fl = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
            out.insert(tid, (def_dur, def_sz, def_fl));
        }
        pos += box_size;
    }
}

fn append_moof_samples(
    moof_start: u64,
    moof_payload: &[u8],
    trex_defaults: &HashMap<u32, (u32, u32, u32)>,
    mut video: Option<&mut ParsedVideoTrack>,
    audio: &mut [ParsedAudioTrack],
) -> ExportResult<()> {
    let mut pos = 0usize;
    while pos + 8 <= moof_payload.len() {
        let (fourcc, hdr_len, box_size) = read_box_hdr(moof_payload, pos)?;
        if &fourcc == b"traf" {
            let traf = &moof_payload[pos + hdr_len..pos + box_size];
            parse_traf_into_tracks(moof_start, traf, trex_defaults, video.as_deref_mut(), audio)?;
        }
        pos += box_size;
    }
    Ok(())
}

fn parse_traf_into_tracks(
    moof_start: u64,
    traf: &[u8],
    trex_defaults: &HashMap<u32, (u32, u32, u32)>,
    video: Option<&mut ParsedVideoTrack>,
    audio: &mut [ParsedAudioTrack],
) -> ExportResult<()> {
    let Some(tfhd) = find_child_box(traf, b"tfhd") else {
        return Ok(());
    };
    if tfhd.len() < 8 {
        return Ok(());
    }
    let tf_flags = u32::from_be_bytes([0, tfhd[1], tfhd[2], tfhd[3]]);
    let track_id = u32::from_be_bytes([tfhd[4], tfhd[5], tfhd[6], tfhd[7]]);
    let (mut def_dur, mut def_sz, mut def_fl) = trex_defaults
        .get(&track_id)
        .copied()
        .unwrap_or((1500, 0, 0));

    let mut cur = 8usize;
    let mut base_data_offset = moof_start;
    if (tf_flags & 0x000001) != 0 && cur + 8 <= tfhd.len() {
        base_data_offset = u64::from_be_bytes([
            tfhd[cur],
            tfhd[cur + 1],
            tfhd[cur + 2],
            tfhd[cur + 3],
            tfhd[cur + 4],
            tfhd[cur + 5],
            tfhd[cur + 6],
            tfhd[cur + 7],
        ]);
        cur += 8;
    }
    if (tf_flags & 0x000002) != 0 {
        cur += 4; // sample_description_index
    }
    if (tf_flags & 0x000008) != 0 && cur + 4 <= tfhd.len() {
        def_dur = u32::from_be_bytes([tfhd[cur], tfhd[cur + 1], tfhd[cur + 2], tfhd[cur + 3]]);
        cur += 4;
    }
    if (tf_flags & 0x000010) != 0 && cur + 4 <= tfhd.len() {
        def_sz = u32::from_be_bytes([tfhd[cur], tfhd[cur + 1], tfhd[cur + 2], tfhd[cur + 3]]);
        cur += 4;
    }
    if (tf_flags & 0x000020) != 0 && cur + 4 <= tfhd.len() {
        def_fl = u32::from_be_bytes([tfhd[cur], tfhd[cur + 1], tfhd[cur + 2], tfhd[cur + 3]]);
    }

    let base_dts_ticks: u64 = find_child_box(traf, b"tfdt")
        .and_then(|tfdt| {
            if tfdt.len() >= 12 && tfdt[0] == 1 {
                Some(u64::from_be_bytes([
                    tfdt[4], tfdt[5], tfdt[6], tfdt[7], tfdt[8], tfdt[9], tfdt[10], tfdt[11],
                ]))
            } else if tfdt.len() >= 8 && tfdt[0] == 0 {
                Some(u64::from(u32::from_be_bytes([
                    tfdt[4], tfdt[5], tfdt[6], tfdt[7],
                ])))
            } else {
                None
            }
        })
        .unwrap_or(0);

    let (timescale, samples_out, is_video): (u32, &mut Vec<ParsedSample>, bool) =
        if let Some(v) = video.filter(|v| v.mp4_track_id == track_id) {
            (v.timescale, &mut v.samples, true)
        } else if let Some(a) = audio.iter_mut().find(|a| a.mp4_track_id == track_id) {
            (a.timescale, &mut a.samples, false)
        } else {
            return Ok(());
        };

    let mut dts_ticks = base_dts_ticks;
    let mut tpos = 0usize;
    while tpos + 8 <= traf.len() {
        let (fourcc, hdr_len, box_size) = read_box_hdr(traf, tpos)?;
        if &fourcc == b"trun" {
            let trun = &traf[tpos + hdr_len..tpos + box_size];
            if trun.len() >= 8 {
                let flags = u32::from_be_bytes([0, trun[1], trun[2], trun[3]]);
                let count = u32::from_be_bytes([trun[4], trun[5], trun[6], trun[7]]) as usize;
                let mut c = 8usize;
                let data_offset: i64 = if (flags & 0x000001) != 0 && c + 4 <= trun.len() {
                    let v = i32::from_be_bytes([trun[c], trun[c + 1], trun[c + 2], trun[c + 3]]);
                    c += 4;
                    i64::from(v)
                } else {
                    0
                };
                let first_sample_flags = if (flags & 0x000004) != 0 && c + 4 <= trun.len() {
                    let v = u32::from_be_bytes([trun[c], trun[c + 1], trun[c + 2], trun[c + 3]]);
                    c += 4;
                    Some(v)
                } else {
                    None
                };

                let mut file_offset = if data_offset >= 0 {
                    base_data_offset.saturating_add(data_offset as u64)
                } else {
                    base_data_offset.saturating_sub(data_offset.unsigned_abs())
                };

                for idx in 0..count {
                    let dur = if (flags & 0x000100) != 0 && c + 4 <= trun.len() {
                        let v =
                            u32::from_be_bytes([trun[c], trun[c + 1], trun[c + 2], trun[c + 3]]);
                        c += 4;
                        v
                    } else {
                        def_dur
                    };
                    let size = if (flags & 0x000200) != 0 && c + 4 <= trun.len() {
                        let v =
                            u32::from_be_bytes([trun[c], trun[c + 1], trun[c + 2], trun[c + 3]]);
                        c += 4;
                        v
                    } else {
                        def_sz
                    };
                    let sample_flags = if (flags & 0x000400) != 0 && c + 4 <= trun.len() {
                        let v =
                            u32::from_be_bytes([trun[c], trun[c + 1], trun[c + 2], trun[c + 3]]);
                        c += 4;
                        v
                    } else if idx == 0 {
                        first_sample_flags.unwrap_or(def_fl)
                    } else {
                        def_fl
                    };
                    if (flags & 0x000800) != 0 {
                        c += 4; // composition time offset
                    }

                    let pts_us =
                        ((u128::from(dts_ticks) * 1_000_000u128) / u128::from(timescale)) as i64;
                    let duration_us = ((u128::from(dur) * 1_000_000u128
                        + u128::from(timescale) / 2)
                        / u128::from(timescale))
                    .max(1) as u32;
                    // In ISO BMFF sample_flags, bit 16 (0x00010000) = sample_is_non_sync_sample.
                    let is_keyframe = !is_video || ((sample_flags & 0x0001_0000) == 0);

                    samples_out.push(ParsedSample {
                        offset: file_offset,
                        size,
                        pts_us,
                        duration_us,
                        is_keyframe,
                    });
                    file_offset = file_offset.saturating_add(u64::from(size));
                    dts_ticks = dts_ticks.saturating_add(u64::from(dur));
                }
            }
        }
        tpos += box_size;
    }

    Ok(())
}

enum SingleTrak {
    Video(ParsedVideoTrack),
    Audio(ParsedAudioTrack),
}

fn parse_tkhd_track_id(tkhd: &[u8]) -> u32 {
    if tkhd.len() >= 24 && tkhd[0] == 1 {
        u32::from_be_bytes([tkhd[20], tkhd[21], tkhd[22], tkhd[23]])
    } else if tkhd.len() >= 16 && tkhd[0] == 0 {
        u32::from_be_bytes([tkhd[12], tkhd[13], tkhd[14], tkhd[15]])
    } else {
        1
    }
}

fn parse_single_trak(trak: &[u8]) -> ExportResult<Option<SingleTrak>> {
    let mp4_track_id = find_child_box(trak, b"tkhd")
        .map(parse_tkhd_track_id)
        .unwrap_or(1);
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

    let mut samples = Vec::with_capacity(sample_sizes.len());
    if !sample_sizes.is_empty() {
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

        let mut cur_ticks = 0u64;
        for (idx, (&size, &offset)) in sample_sizes.iter().zip(&sample_offsets).enumerate() {
            let dur_ticks = sample_durations.get(idx).copied().unwrap_or(1500);
            let pts_us = ((u128::from(cur_ticks) * 1_000_000u128) / u128::from(timescale)) as i64;
            let duration_us = ((u128::from(dur_ticks) * 1_000_000u128 + u128::from(timescale) / 2)
                / u128::from(timescale))
            .max(1) as u32;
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
    }

    if &handler_type == b"vide" {
        let vcfg = parse_video_stsd(stsd)?;
        return Ok(Some(SingleTrak::Video(ParsedVideoTrack {
            mp4_track_id,
            timescale,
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
            mp4_track_id,
            timescale,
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

        let trimmed_bytes = std::fs::read(&dst).expect("read trimmed");
        let info = inspect_mp4(&trimmed_bytes).expect("inspect trimmed");
        assert!(info.fast_start);
        assert_eq!(info.first_video_sync_sample, Some(1));
        assert_eq!(info.track_count, 2);
    }

    #[test]
    fn lossless_trim_supports_fragmented_fmp4_streaming() {
        let dir = tempdir().expect("tempdir");
        let src = dir.path().join("frag_source.mp4");
        let dst = dir.path().join("frag_trimmed.mp4");

        let idr: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
        ];
        let p_frame: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];

        let vcfg = VideoTrackConfig::new_h264(1920, 1080, 30, 1);
        let acfg = vec![AudioTrackConfig::new_aac(1, "System Audio", 48_000, 2)];
        let mut fw = qlen_core::Fmp4Writer::create_with_audio(&src, vcfg, acfg).expect("fmp4");
        for i in 0..90i64 {
            let pts_us = i * 33_333;
            let is_kf = i % 30 == 0;
            fw.push_packet(EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us,
                dts_us: pts_us,
                duration_us: 33_333,
                is_keyframe: is_kf,
                format: BitstreamFormat::AnnexB,
                data: Bytes::from(if is_kf { idr.clone() } else { p_frame.clone() }),
            })
            .expect("push video");
            fw.push_packet(EncodedPacket {
                track_id: 1,
                media: MediaKind::Audio,
                pts_us,
                dts_us: pts_us,
                duration_us: 21_333,
                is_keyframe: true,
                format: BitstreamFormat::Raw,
                data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
            })
            .expect("push audio");
        }
        fw.finalize().expect("finalize fmp4");

        let rep = lossless_trim_mp4(&src, &dst, 1_100, 2_900).expect("trim fmp4");
        assert!(rep.first_video_sample_is_keyframe);
        assert_eq!(rep.audio_tracks, 1);
        let info = inspect_mp4(&std::fs::read(&dst).expect("read dst")).expect("inspect dst");
        assert!(info.fast_start);
        assert_eq!(info.track_count, 2);
    }
}
