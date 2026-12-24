use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::codec::{AudioCodec, AudioTrackConfig, ColorSpace, VideoCodec, VideoTrackConfig};
use crate::error::{CoreError, CoreResult};
use crate::packet::{BitstreamFormat, EncodedPacket, MediaKind};

const VIDEO_TIMESCALE: u32 = 90_000;
const MOVIE_TIMESCALE: u32 = 90_000;

/// Metadata summary produced after muxing an MP4 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxReport {
    pub bytes_written: u64,
    pub video_samples: u32,
    pub video_keyframes: u32,
    pub audio_tracks: usize,
    pub duration_ms: u64,
    pub first_video_sample_is_keyframe: bool,
}

/// Where the bytes of a packet are in the file it comes from.
#[derive(Debug, Clone, Copy)]
pub struct FilePart {
    pub offset: u64,
    pub len: u32,
}

/// Summary parsed back from an MP4 file by `inspect_mp4` for automated verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Inspection {
    pub top_level_boxes: Vec<[u8; 4]>,
    pub fast_start: bool,
    pub movie_duration_ms: u64,
    pub track_count: usize,
    pub first_video_sync_sample: Option<u32>,
    pub video_sample_count: u32,
}

/// Finds the next `00 00 01` or `00 00 00 01` at or after `pos`: its position and length.
fn find_start_code(buf: &[u8], pos: usize) -> Option<(usize, usize)> {
    // Looks for the `01`. Any byte above 1 rules out the next two positions as well, so most of
    // the data is skipped.
    let mut i = pos + 2;
    while let Some(&byte) = buf.get(i) {
        match byte {
            0 => i += 1,
            1 if buf[i - 1] == 0 && buf[i - 2] == 0 => {
                return Some(if i >= pos + 3 && buf[i - 3] == 0 {
                    (i - 3, 4)
                } else {
                    (i - 2, 3)
                });
            }
            _ => i += 3,
        }
    }
    None
}

/// Splits an Annex-B byte stream into raw NAL slices (without `00 00 01` / `00 00 00 01` start codes).
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();

    if let Some((start, sc_len)) = find_start_code(data, 0) {
        let mut i = start + sc_len;
        while i < len {
            if let Some((next_start, next_sc_len)) = find_start_code(data, i) {
                nals.push(&data[i..next_start]);
                i = next_start + next_sc_len;
            } else {
                nals.push(&data[i..]);
                break;
            }
        }
        // Some drivers fill up with zeros. A unit itself never ends with one.
        for nal in &mut nals {
            *nal = &nal[..nal.iter().rposition(|&b| b != 0).map_or(0, |last| last + 1)];
        }
        nals.retain(|nal| !nal.is_empty());
    } else if !data.is_empty() {
        nals.push(data);
    }

    nals
}

/// The parts of one MP4 video sample, without copying them. Access unit delimiters are left out, and
/// parameter sets fill the lists that are still empty.
pub(crate) fn video_sample_nals<'a>(
    packet: &'a EncodedPacket,
    codec: VideoCodec,
    sps_out: &mut Vec<Vec<u8>>,
    pps_out: &mut Vec<Vec<u8>>,
    vps_out: &mut Vec<Vec<u8>>,
) -> SampleData<'a> {
    if codec == VideoCodec::Av1 || packet.format != BitstreamFormat::AnnexB {
        return SampleData::Ready(&packet.data);
    }
    let mut nals = split_annex_b_nals(&packet.data);
    nals.retain(|nal| {
        let (list, delimiter) = if codec == VideoCodec::Hevc {
            if nal.len() < 2 {
                return false;
            }
            let nal_type = (nal[0] >> 1) & 0x3F;
            let list = match nal_type {
                32 => Some(&mut *vps_out),
                33 => Some(&mut *sps_out),
                34 => Some(&mut *pps_out),
                _ => None,
            };
            (list, nal_type == 35)
        } else {
            let nal_type = nal[0] & 0x1F;
            let list = match nal_type {
                7 => Some(&mut *sps_out),
                8 => Some(&mut *pps_out),
                _ => None,
            };
            (list, nal_type == 9)
        };
        if let Some(list) = list.filter(|l| l.is_empty()) {
            list.push(nal.to_vec());
        }
        !delimiter
    });
    SampleData::Nals(nals)
}

/// Borrowed from the packets, so saving a clip does not need its size in memory a second time.
pub(crate) enum SampleData<'a> {
    /// Written as it is.
    Ready(&'a [u8]),
    /// Each unit is written behind its 4-byte length.
    Nals(Vec<&'a [u8]>),
    /// Copied from another file, so a long trim does not need its size in memory.
    InFile(&'a SourceFile<'a>, FilePart),
}

impl SampleData<'_> {
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Ready(data) => data.len(),
            Self::Nals(nals) => nals.iter().map(|nal| 4 + nal.len()).sum(),
            Self::InFile(_, part) => part.len as usize,
        }
    }
}

/// Writes the samples in this order. Neighbours in a source file are read together.
pub(crate) fn write_samples<'a>(
    samples: impl Iterator<Item = &'a SampleData<'a>>,
    writer: &mut impl Write,
) -> CoreResult<()> {
    const MAX_READ: u64 = 8 * 1024 * 1024;
    let mut samples = samples.peekable();
    while let Some(sample) = samples.next() {
        match sample {
            SampleData::Ready(data) => writer.write_all(data)?,
            SampleData::Nals(nals) => {
                for nal in nals {
                    writer
                        .write_all(&u32::try_from(nal.len()).unwrap_or(u32::MAX).to_be_bytes())?;
                    writer.write_all(nal)?;
                }
            }
            SampleData::InFile(source, part) => {
                let mut len = u64::from(part.len);
                while let Some(SampleData::InFile(_, next)) = samples.next_if(|next| {
                    let touches = |p: &FilePart| p.offset == part.offset + len;
                    len < MAX_READ && matches!(next, SampleData::InFile(_, p) if touches(p))
                }) {
                    len += u64::from(next.len);
                }
                if (source.cancelled)() {
                    return Err(CoreError::Mux("cancelled".into()));
                }
                let mut file = source.file;
                file.seek(SeekFrom::Start(part.offset))?;
                if std::io::copy(&mut file.take(len), writer)? < len {
                    return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
                }
            }
        }
    }
    Ok(())
}

struct PreparedSample<'a> {
    data: SampleData<'a>,
    duration_ticks: u32,
    cts_offset_ticks: i32,
    is_keyframe: bool,
    mdat_offset: u64,
}

struct PreparedAudioTrack<'a> {
    config: AudioTrackConfig,
    samples: Vec<PreparedSample<'a>>,
    total_ticks: u64,
}

/// Writes a spec-compliant Fast-Start (`ftyp` -> `moov` -> `mdat`) ISO BMFF MP4 file directly
/// from encoded packets in RAM, with 64-bit `co64` offsets and zero external FFmpeg dependency.
pub fn write_fast_start_mp4_to_path(
    path: &Path,
    video_cfg: &VideoTrackConfig,
    audio_cfgs: &[AudioTrackConfig],
    packets: &[EncodedPacket],
) -> CoreResult<MuxReport> {
    save_to_path(path, video_cfg, audio_cfgs, packets, None)
}

/// Where packets without data have it.
pub struct SourceFile<'a> {
    pub file: &'a File,
    /// The part of the file that belongs to each packet.
    pub parts: &'a [FilePart],
    /// Asked every few megabytes. The copy stops when it says yes.
    pub cancelled: &'a dyn Fn() -> bool,
}

/// Like `write_fast_start_mp4_to_path`, for packets without data.
pub fn copy_to_fast_start_mp4(
    path: &Path,
    video_cfg: &VideoTrackConfig,
    audio_cfgs: &[AudioTrackConfig],
    packets: &[EncodedPacket],
    source: &SourceFile,
) -> CoreResult<MuxReport> {
    if source.parts.len() != packets.len() {
        return Err(CoreError::Mux("every packet needs its place".into()));
    }
    save_to_path(path, video_cfg, audio_cfgs, packets, Some(source))
}

fn save_to_path(
    path: &Path,
    video_cfg: &VideoTrackConfig,
    audio_cfgs: &[AudioTrackConfig],
    packets: &[EncodedPacket],
    source: Option<&SourceFile>,
) -> CoreResult<MuxReport> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let tmp_path = {
        let mut s = path.as_os_str().to_os_string();
        s.push(".tmp");
        std::path::PathBuf::from(s)
    };

    let write = || {
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        let report = mux_fast_start(&mut writer, video_cfg, audio_cfgs, packets, source)?;
        writer.flush()?;
        Ok(report)
    };
    let saved = write().and_then(|report| {
        crate::config::atomic_rename_with_retry(&tmp_path, path)?;
        Ok(report)
    });
    if saved.is_err() {
        // Half a clip is of no use, and it may be what fills the drive.
        let _ = std::fs::remove_file(&tmp_path);
    }
    saved
}

/// Writes a Fast-Start MP4 to any `Write` sink.
pub fn write_fast_start_mp4<W: Write>(
    writer: &mut W,
    video_cfg: &VideoTrackConfig,
    audio_cfgs: &[AudioTrackConfig],
    packets: &[EncodedPacket],
) -> CoreResult<MuxReport> {
    mux_fast_start(writer, video_cfg, audio_cfgs, packets, None)
}

fn mux_fast_start<W: Write>(
    writer: &mut W,
    video_cfg: &VideoTrackConfig,
    audio_cfgs: &[AudioTrackConfig],
    packets: &[EncodedPacket],
    source: Option<&SourceFile>,
) -> CoreResult<MuxReport> {
    let mut effective_video = video_cfg.clone();
    let in_file = |index: usize| {
        let source = source?;
        Some(SampleData::InFile(source, *source.parts.get(index)?))
    };

    let (video_at, raw_video): (Vec<usize>, Vec<&EncodedPacket>) = packets
        .iter()
        .enumerate()
        .filter(|(_, p)| p.media == MediaKind::Video)
        .unzip();
    if raw_video.is_empty() {
        return Err(CoreError::Mux(
            "cannot mux MP4 with zero video packets".into(),
        ));
    }

    let first_video_sample_is_keyframe = raw_video[0].is_keyframe;
    let default_v_dur_ticks = if effective_video.fps_num > 0 {
        ((u64::from(VIDEO_TIMESCALE) * u64::from(effective_video.fps_den.max(1)))
            / u64::from(effective_video.fps_num))
        .max(1) as u32
    } else {
        1500 // 60 fps in 90kHz ticks
    };

    let mut video_samples = Vec::with_capacity(raw_video.len());
    let mut video_keyframes = 0u32;
    let mut video_total_ticks = 0u64;

    for (idx, pkt) in raw_video.iter().enumerate() {
        let payload = in_file(video_at[idx]).unwrap_or_else(|| {
            video_sample_nals(
                pkt,
                effective_video.codec,
                &mut effective_video.sps,
                &mut effective_video.pps,
                &mut effective_video.vps,
            )
        });
        if payload.len() == 0 {
            continue;
        }
        let next = raw_video.get(idx + 1).map(|p| p.dts_us);
        let dur_ticks = video_sample_ticks(pkt, next, default_v_dur_ticks);
        let cts_offset_us = pkt.pts_us.saturating_sub(pkt.dts_us);
        let cts_offset_ticks = ((cts_offset_us * i64::from(VIDEO_TIMESCALE)) / 1_000_000)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;

        if pkt.is_keyframe {
            video_keyframes = video_keyframes.saturating_add(1);
        }
        video_total_ticks = video_total_ticks.saturating_add(u64::from(dur_ticks));
        video_samples.push(PreparedSample {
            data: payload,
            duration_ticks: dur_ticks,
            cts_offset_ticks,
            is_keyframe: pkt.is_keyframe,
            mdat_offset: 0,
        });
    }

    fill_av1_config(&mut effective_video, &raw_video[0].data);

    if video_samples.is_empty() {
        return Err(CoreError::Mux(
            "all video packets produced empty payloads after NAL normalization".into(),
        ));
    }

    // Group audio packets by track_id.
    let mut audio_map: BTreeMap<u8, Vec<(usize, &EncodedPacket)>> = BTreeMap::new();
    let audio = packets.iter().enumerate();
    for (at, pkt) in audio.filter(|(_, p)| p.media == MediaKind::Audio) {
        audio_map.entry(pkt.track_id).or_default().push((at, pkt));
    }

    let mut prepared_audio = Vec::new();
    for cfg in audio_cfgs {
        let Some(pkts) = audio_map.get(&cfg.track_id) else {
            continue;
        };
        if pkts.is_empty() {
            continue;
        }
        let sr = cfg.sample_rate.max(8_000);
        let default_a_ticks = match cfg.codec {
            AudioCodec::AacLc => 1024u32,
            AudioCodec::Opus => 960u32,
        };
        let mut samples = Vec::with_capacity(pkts.len());
        let mut total_ticks = 0u64;
        for (idx, &(at, pkt)) in pkts.iter().enumerate() {
            let dur_ticks = match cfg.codec {
                // AAC-LC access units are always exact 1024 PCM samples; avoid 21333us -> 1023 tick
                // truncation that causes 3.52 s/hr drift at 48 kHz.
                AudioCodec::AacLc => 1024u32,
                AudioCodec::Opus => {
                    if pkt.duration_us > 0 {
                        us_to_ticks(u64::from(pkt.duration_us), sr).max(1) as u32
                    } else if idx + 1 < pkts.len() {
                        let d = pkts[idx + 1].1.pts_us.saturating_sub(pkt.pts_us);
                        if d > 0 {
                            us_to_ticks(d as u64, sr).max(1) as u32
                        } else {
                            default_a_ticks
                        }
                    } else {
                        default_a_ticks
                    }
                }
            };
            total_ticks = total_ticks.saturating_add(u64::from(dur_ticks));
            samples.push(PreparedSample {
                data: in_file(at).unwrap_or(SampleData::Ready(&pkt.data)),
                duration_ticks: dur_ticks,
                cts_offset_ticks: 0,
                is_keyframe: true,
                mdat_offset: 0,
            });
        }
        prepared_audio.push(PreparedAudioTrack {
            config: cfg.clone(),
            samples,
            total_ticks,
        });
    }

    let movie_duration_ticks = video_total_ticks.max(1);
    let ftyp = build_ftyp(effective_video.codec);

    // Pass 1: build moov with zero offsets to determine exact moov byte size.
    let placeholder_moov = build_moov(
        &effective_video,
        &video_samples,
        video_total_ticks,
        &prepared_audio,
        movie_duration_ticks,
    )?;

    let mdat_header_size: u64 = 16; // 64-bit extended size mdat box (`size=1`, `mdat`, `u64 largesize`)
    let mut cursor = ftyp.len() as u64 + placeholder_moov.len() as u64 + mdat_header_size;

    // Assign exact absolute byte offsets for every sample inside mdat.
    for s in &mut video_samples {
        s.mdat_offset = cursor;
        cursor = cursor.saturating_add(s.data.len() as u64);
    }
    for track in &mut prepared_audio {
        for s in &mut track.samples {
            s.mdat_offset = cursor;
            cursor = cursor.saturating_add(s.data.len() as u64);
        }
    }
    let mdat_payload_len =
        cursor - (ftyp.len() as u64 + placeholder_moov.len() as u64 + mdat_header_size);

    // Pass 2: rebuild moov with exact 64-bit `co64` offsets (identical byte length).
    let final_moov = build_moov(
        &effective_video,
        &video_samples,
        video_total_ticks,
        &prepared_audio,
        movie_duration_ticks,
    )?;
    if final_moov.len() != placeholder_moov.len() {
        return Err(CoreError::Mux(
            "internal error: moov size changed between offset passes".into(),
        ));
    }

    writer.write_all(&ftyp)?;
    writer.write_all(&final_moov)?;

    // Write 64-bit extended-size mdat header so recordings > 4 GB work seamlessly.
    let mdat_total_size = mdat_header_size + mdat_payload_len;
    writer.write_all(&1u32.to_be_bytes())?;
    writer.write_all(b"mdat")?;
    writer.write_all(&mdat_total_size.to_be_bytes())?;

    let audio_samples = prepared_audio.iter().flat_map(|track| &track.samples);
    let samples = video_samples.iter().chain(audio_samples);
    write_samples(samples.map(|s| &s.data), writer)?;

    let bytes_written = ftyp.len() as u64 + final_moov.len() as u64 + mdat_total_size;
    let duration_ms = (movie_duration_ticks * 1_000) / u64::from(MOVIE_TIMESCALE);

    Ok(MuxReport {
        bytes_written,
        video_samples: u32::try_from(video_samples.len()).unwrap_or(u32::MAX),
        video_keyframes,
        audio_tracks: prepared_audio.len(),
        duration_ms,
        first_video_sample_is_keyframe,
    })
}

/// How long a picture stays, up to the next one. Rounds the two moments and not the gap between
/// them, so the errors never add up and the picture stays with the sound.
pub(crate) fn video_sample_ticks(pkt: &EncodedPacket, next_us: Option<i64>, default: u32) -> u32 {
    let at =
        |us: i64| (i128::from(us) * i128::from(VIDEO_TIMESCALE) + 500_000).div_euclid(1_000_000);
    let end_us = next_us
        .filter(|&next| next > pkt.dts_us)
        .unwrap_or(pkt.dts_us.saturating_add(i64::from(pkt.duration_us)));
    match u32::try_from(at(end_us) - at(pkt.dts_us)) {
        Ok(ticks) if ticks > 0 => ticks,
        _ => default,
    }
}

fn us_to_ticks(us: u64, timescale: u32) -> u64 {
    ((u128::from(us) * u128::from(timescale) + 500_000u128) / 1_000_000u128) as u64
}

fn wrap_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let total = (8 + payload.len()) as u32;
    let mut buf = Vec::with_capacity(8 + payload.len());
    buf.extend_from_slice(&total.to_be_bytes());
    buf.extend_from_slice(fourcc);
    buf.extend_from_slice(payload);
    buf
}

fn wrap_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let total = (12 + payload.len()) as u32;
    let mut buf = Vec::with_capacity(12 + payload.len());
    buf.extend_from_slice(&total.to_be_bytes());
    buf.extend_from_slice(fourcc);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    buf.extend_from_slice(&vf.to_be_bytes());
    buf.extend_from_slice(payload);
    buf
}

fn build_ftyp(codec: VideoCodec) -> Vec<u8> {
    let mut p = Vec::with_capacity(32);
    p.extend_from_slice(b"isom");
    p.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    match codec {
        VideoCodec::H264 => p.extend_from_slice(b"avc1"),
        VideoCodec::Hevc => p.extend_from_slice(b"hvc1"),
        VideoCodec::Av1 => p.extend_from_slice(b"av01"),
    }
    p.extend_from_slice(b"mp41");
    wrap_box(b"ftyp", &p)
}

fn build_moov(
    video_cfg: &VideoTrackConfig,
    video_samples: &[PreparedSample],
    video_total_ticks: u64,
    audio_tracks: &[PreparedAudioTrack],
    movie_duration_ticks: u64,
) -> CoreResult<Vec<u8>> {
    let mut payload = Vec::new();
    let next_track_id = (2 + audio_tracks.len()) as u32;
    payload.extend_from_slice(&build_mvhd(movie_duration_ticks, next_track_id));
    payload.extend_from_slice(&build_video_trak(
        1,
        video_cfg,
        video_samples,
        video_total_ticks,
        movie_duration_ticks,
    )?);

    for (idx, atrack) in audio_tracks.iter().enumerate() {
        let track_id = (2 + idx) as u32;
        payload.extend_from_slice(&build_audio_trak(track_id, atrack, movie_duration_ticks));
    }

    Ok(wrap_box(b"moov", &payload))
}

fn build_mvhd(duration_ticks: u64, next_track_id: u32) -> Vec<u8> {
    // Version 1 uses 64-bit creation/mod/duration fields.
    let mut p = Vec::with_capacity(108);
    p.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    p.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    p.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
    p.extend_from_slice(&duration_ticks.to_be_bytes());
    p.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    p.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    p.extend_from_slice(&[0u8; 10]); // reserved
                                     // Unity 3x3 matrix
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        p.extend_from_slice(&v.to_be_bytes());
    }
    p.extend_from_slice(&[0u8; 24]); // pre_defined
    p.extend_from_slice(&next_track_id.to_be_bytes());
    wrap_full_box(b"mvhd", 1, 0, &p)
}

fn build_tkhd(
    track_id: u32,
    movie_duration_ticks: u64,
    width: u32,
    height: u32,
    is_audio: bool,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(96);
    p.extend_from_slice(&0u64.to_be_bytes()); // creation_time
    p.extend_from_slice(&0u64.to_be_bytes()); // modification_time
    p.extend_from_slice(&track_id.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes()); // reserved
    p.extend_from_slice(&movie_duration_ticks.to_be_bytes());
    p.extend_from_slice(&[0u8; 8]); // reserved
    p.extend_from_slice(&0u16.to_be_bytes()); // layer
    p.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
    let volume: u16 = if is_audio { 0x0100 } else { 0 };
    p.extend_from_slice(&volume.to_be_bytes());
    p.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        p.extend_from_slice(&v.to_be_bytes());
    }
    p.extend_from_slice(&(width << 16).to_be_bytes());
    p.extend_from_slice(&(height << 16).to_be_bytes());
    // flags: 0x03 = track_enabled | track_in_movie
    wrap_full_box(b"tkhd", 1, 0x0000_0003, &p)
}

fn build_mdhd(timescale: u32, duration_ticks: u64) -> Vec<u8> {
    let mut p = Vec::with_capacity(32);
    p.extend_from_slice(&0u64.to_be_bytes());
    p.extend_from_slice(&0u64.to_be_bytes());
    p.extend_from_slice(&timescale.to_be_bytes());
    p.extend_from_slice(&duration_ticks.to_be_bytes());
    p.extend_from_slice(&0x55C4u16.to_be_bytes()); // language 'und'
    p.extend_from_slice(&0u16.to_be_bytes());
    wrap_full_box(b"mdhd", 1, 0, &p)
}

fn build_hdlr(handler_type: &[u8; 4], name: &str) -> Vec<u8> {
    let mut p = Vec::with_capacity(24 + name.len());
    p.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    p.extend_from_slice(handler_type);
    p.extend_from_slice(&[0u8; 12]); // reserved
    p.extend_from_slice(name.as_bytes());
    p.push(0);
    wrap_full_box(b"hdlr", 0, 0, &p)
}

fn build_dinf() -> Vec<u8> {
    let url = wrap_full_box(b"url ", 0, 0x0000_0001, &[]);
    let mut dref_payload = Vec::with_capacity(4 + url.len());
    dref_payload.extend_from_slice(&1u32.to_be_bytes());
    dref_payload.extend_from_slice(&url);
    let dref = wrap_full_box(b"dref", 0, 0, &dref_payload);
    wrap_box(b"dinf", &dref)
}

fn build_video_trak(
    track_id: u32,
    cfg: &VideoTrackConfig,
    samples: &[PreparedSample],
    total_ticks: u64,
    movie_duration_ticks: u64,
) -> CoreResult<Vec<u8>> {
    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&build_tkhd(
        track_id,
        movie_duration_ticks,
        cfg.width,
        cfg.height,
        false,
    ));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&build_mdhd(VIDEO_TIMESCALE, total_ticks));
    mdia_p.extend_from_slice(&build_hdlr(b"vide", "Qlen Video"));

    let mut minf_p = Vec::new();
    // vmhd
    minf_p.extend_from_slice(&wrap_full_box(b"vmhd", 0, 1, &[0u8; 8]));
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&build_video_stbl(cfg, samples)?);
    mdia_p.extend_from_slice(&wrap_box(b"minf", &minf_p));

    trak_p.extend_from_slice(&wrap_box(b"mdia", &mdia_p));
    Ok(wrap_box(b"trak", &trak_p))
}

fn build_video_stbl(cfg: &VideoTrackConfig, samples: &[PreparedSample]) -> CoreResult<Vec<u8>> {
    let mut stbl_p = Vec::new();
    let sample_entry = build_video_sample_entry(cfg);
    let mut stsd_p = Vec::with_capacity(4 + sample_entry.len());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&sample_entry);
    stbl_p.extend_from_slice(&wrap_full_box(b"stsd", 0, 0, &stsd_p));

    stbl_p.extend_from_slice(&build_stts(samples));
    if samples.iter().any(|s| s.cts_offset_ticks != 0) {
        stbl_p.extend_from_slice(&build_ctts(samples));
    }
    stbl_p.extend_from_slice(&build_stss(samples));
    stbl_p.extend_from_slice(&build_stsc(samples.len()));
    stbl_p.extend_from_slice(&build_stsz(samples));
    stbl_p.extend_from_slice(&build_co64(samples));

    Ok(wrap_box(b"stbl", &stbl_p))
}

/// Builds the codec sample entry shared by the fast-start and fragmented writers.
pub(crate) fn build_video_sample_entry(cfg: &VideoTrackConfig) -> Vec<u8> {
    match cfg.codec {
        VideoCodec::H264 => build_avc1_entry(cfg),
        VideoCodec::Hevc => build_hvc1_entry(cfg),
        VideoCodec::Av1 => build_av01_entry(cfg),
    }
}

fn build_visual_sample_entry_header(width: u32, height: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(78);
    p.extend_from_slice(&[0u8; 6]); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    p.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    p.extend_from_slice(&(width as u16).to_be_bytes());
    p.extend_from_slice(&(height as u16).to_be_bytes());
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    p.extend_from_slice(&0u32.to_be_bytes()); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    p.extend_from_slice(&[0u8; 32]); // compressorname
    p.extend_from_slice(&0x0018u16.to_be_bytes()); // depth 24
    p.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined -1
    p
}

/// Builds an ISO BMFF `colr` (`nclx`) color signaling box for SDR Rec.709 or HDR10 PQ BT.2020.
fn build_colr_box(color_space: ColorSpace) -> Vec<u8> {
    let (primaries, transfer, matrix) = match color_space {
        ColorSpace::Hdr10PqRec2020 => (9u16, 16u16, 9u16), // BT.2020, SMPTE ST 2084 PQ, BT.2020nc
        ColorSpace::SdrRec709 | ColorSpace::ScRgbLinear => (1u16, 1u16, 1u16), // Rec.709
    };
    let mut p = Vec::with_capacity(11);
    p.extend_from_slice(b"nclx");
    p.extend_from_slice(&primaries.to_be_bytes());
    p.extend_from_slice(&transfer.to_be_bytes());
    p.extend_from_slice(&matrix.to_be_bytes());
    p.push(0x00); // studio / limited range
    wrap_box(b"colr", &p)
}

fn build_avc1_entry(cfg: &VideoTrackConfig) -> Vec<u8> {
    let mut p = build_visual_sample_entry_header(cfg.width, cfg.height);
    let mut avcc = Vec::new();
    let (profile, compat, level) = cfg
        .sps
        .first()
        .filter(|s| s.len() >= 4)
        .map(|s| (s[1], s[2], s[3]))
        .unwrap_or((100, 0, 41)); // High@L4.1 fallback if header-less test packet
    avcc.push(1); // configurationVersion
    avcc.push(profile);
    avcc.push(compat);
    avcc.push(level);
    avcc.push(0xFF); // 4-byte NAL length size minus one (3)
    avcc.push(0xE0 | (cfg.sps.len().min(31) as u8));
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
    p.extend_from_slice(&build_colr_box(cfg.color_space));
    wrap_box(b"avc1", &p)
}

/// Copies the 12-byte general profile, tier and level block out of an HEVC SPS NAL unit, so the
/// `hvcC` header states what the encoder really produced (1440p and 4K need a level above 4.0).
fn hevc_profile_tier_level(sps: &[u8]) -> Option<[u8; 12]> {
    // Drop emulation prevention bytes (00 00 03) in the part that is read.
    let mut rbsp = Vec::with_capacity(24);
    let mut zeros = 0;
    for &b in sps.iter().take(32) {
        if b == 3 && zeros == 2 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        rbsp.push(b);
    }
    // 2-byte NAL header, then 1 byte with vps id, sub-layer count and nesting flag.
    rbsp.get(3..15)?.try_into().ok()
}

fn build_hvc1_entry(cfg: &VideoTrackConfig) -> Vec<u8> {
    let mut p = build_visual_sample_entry_header(cfg.width, cfg.height);
    let is_10bit = cfg.color_space == ColorSpace::Hdr10PqRec2020;
    let profile_idc: u8 = if is_10bit { 0x02 } else { 0x01 }; // Main 10 vs Main
    let bit_depth_byte: u8 = if is_10bit { 0xFA } else { 0xF8 }; // 10-bit (minus8=2) vs 8-bit
    let mut hvcc = vec![
        1,           // configurationVersion
        profile_idc, // general_profile_space/tier/profile_idc
        0x60,
        0x00,
        0x00,
        0x00, // general_profile_compatibility_flags
        0x90,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00, // constraint_indicator_flags
        120,  // general_level_idc (4.0)
        0xF0,
        0x00,           // min_spatial_segmentation_idc
        0xFC,           // parallelismType
        0xFD,           // chromaFormat 4:2:0
        bit_depth_byte, // bitDepthLumaMinus8
        bit_depth_byte, // bitDepthChromaMinus8
        0x00,
        0x00, // avgFrameRate
        0x0F, // constantFrameRate/numTemporalLayers/temporalIdNested/lengthSizeMinusOne=3
    ];

    if let Some(ptl) = cfg.sps.first().and_then(|s| hevc_profile_tier_level(s)) {
        hvcc[1..13].copy_from_slice(&ptl);
    }

    let mut num_arrays = 0u8;
    if !cfg.vps.is_empty() {
        num_arrays += 1;
    }
    if !cfg.sps.is_empty() {
        num_arrays += 1;
    }
    if !cfg.pps.is_empty() {
        num_arrays += 1;
    }
    hvcc.push(num_arrays);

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
    p.extend_from_slice(&build_colr_box(cfg.color_space));
    wrap_box(b"hvc1", &p)
}

/// Builds the `av1C` header from the first picture, unless the encoder gave one. Some players
/// refuse a file whose header states a lower level than it needs.
pub(crate) fn fill_av1_config(cfg: &mut VideoTrackConfig, first_sample: &[u8]) {
    if cfg.codec == VideoCodec::Av1 && cfg.av1_config.is_none() {
        cfg.av1_config = av1_config_record(first_sample, cfg.color_space);
    }
}

fn av1_config_record(sample: &[u8], color_space: ColorSpace) -> Option<Vec<u8>> {
    // Walk the units up to the sequence header.
    let mut rest = sample;
    let (unit, body) = loop {
        let header = *rest.first()?;
        let size_at = if header & 0x04 != 0 { 2 } else { 1 };
        if header & 0x02 == 0 {
            return None; // no size field
        }
        let mut len = 0usize;
        let mut body_at = size_at;
        loop {
            let byte = *rest.get(body_at)?;
            len |= usize::from(byte & 0x7F) << (7 * (body_at - size_at));
            body_at += 1;
            if byte & 0x80 == 0 {
                break;
            }
            if body_at - size_at == 4 {
                return None;
            }
        }
        let end = body_at.checked_add(len)?;
        let unit = rest.get(..end)?;
        if (header >> 3) & 0x0F == 1 {
            break (unit, &unit[body_at..]);
        }
        rest = &rest[end..];
    };

    let mut pos = 0usize;
    let mut bits = |count: usize| {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *body.get(pos / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - pos % 8)) & 1);
            pos += 1;
        }
        Some(value)
    };
    let profile = bits(3)?;
    let _still_picture = bits(1)?;
    let mut tier = 0;
    let level;
    if bits(1)? == 1 {
        level = bits(5)?;
    } else {
        if bits(1)? == 1 {
            return None; // Timing info: no encoder Qlen uses writes it.
        }
        let _initial_display_delay = bits(1)?;
        let _operating_points = bits(5)?;
        let _operating_point = bits(12)?;
        level = bits(5)?;
        if level > 7 {
            tier = bits(1)?;
        }
    }
    let ten_bit = u32::from(color_space == ColorSpace::Hdr10PqRec2020);
    // 4:2:0, the only layout Qlen encodes.
    let layout = (tier << 7) | (ten_bit << 6) | 0x0C;
    let mut record = vec![0x81, ((profile << 5) | level) as u8, layout as u8, 0x00];
    record.extend_from_slice(unit);
    Some(record)
}

fn build_av01_entry(cfg: &VideoTrackConfig) -> Vec<u8> {
    let mut p = build_visual_sample_entry_header(cfg.width, cfg.height);
    let default_av1c = if cfg.color_space == ColorSpace::Hdr10PqRec2020 {
        vec![0x81, 0x08, 0x4C, 0x00] // Main Profile, high_bitdepth=1 (10-bit)
    } else {
        vec![0x81, 0x08, 0x0C, 0x00]
    };
    let av1c = cfg.av1_config.clone().unwrap_or(default_av1c);
    p.extend_from_slice(&wrap_box(b"av1C", &av1c));
    p.extend_from_slice(&build_colr_box(cfg.color_space));
    wrap_box(b"av01", &p)
}

fn build_audio_trak(
    track_id: u32,
    track: &PreparedAudioTrack,
    movie_duration_ticks: u64,
) -> Vec<u8> {
    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&build_tkhd(track_id, movie_duration_ticks, 0, 0, true));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&build_mdhd(track.config.sample_rate, track.total_ticks));
    mdia_p.extend_from_slice(&build_hdlr(b"soun", &track.config.name));

    let mut minf_p = Vec::new();
    // smhd
    minf_p.extend_from_slice(&wrap_full_box(b"smhd", 0, 0, &[0u8; 4]));
    minf_p.extend_from_slice(&build_dinf());

    let mut stbl_p = Vec::new();
    let sample_entry = build_audio_sample_entry(&track.config);
    let mut stsd_p = Vec::with_capacity(4 + sample_entry.len());
    stsd_p.extend_from_slice(&1u32.to_be_bytes());
    stsd_p.extend_from_slice(&sample_entry);
    stbl_p.extend_from_slice(&wrap_full_box(b"stsd", 0, 0, &stsd_p));
    stbl_p.extend_from_slice(&build_stts(&track.samples));
    stbl_p.extend_from_slice(&build_stsc(track.samples.len()));
    stbl_p.extend_from_slice(&build_stsz(&track.samples));
    stbl_p.extend_from_slice(&build_co64(&track.samples));

    minf_p.extend_from_slice(&wrap_box(b"stbl", &stbl_p));
    mdia_p.extend_from_slice(&wrap_box(b"minf", &minf_p));
    trak_p.extend_from_slice(&wrap_box(b"mdia", &mdia_p));
    wrap_box(b"trak", &trak_p)
}

pub(crate) fn build_audio_sample_entry(cfg: &AudioTrackConfig) -> Vec<u8> {
    let mut p = Vec::with_capacity(64);
    p.extend_from_slice(&[0u8; 6]); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    p.extend_from_slice(&[0u8; 8]); // reserved
    p.extend_from_slice(&cfg.channels.to_be_bytes());
    p.extend_from_slice(&16u16.to_be_bytes()); // sample size
    p.extend_from_slice(&[0u8; 4]); // pre_defined + reserved
    p.extend_from_slice(&(cfg.sample_rate << 16).to_be_bytes());

    match cfg.codec {
        AudioCodec::AacLc => {
            let asc = if cfg.audio_specific_config.is_empty() {
                crate::codec::build_aac_lc_audio_specific_config(cfg.sample_rate, cfg.channels)
            } else {
                cfg.audio_specific_config.clone()
            };
            let esds = build_esds(&asc);
            p.extend_from_slice(&esds);
            wrap_box(b"mp4a", &p)
        }
        AudioCodec::Opus => {
            let mut dops = Vec::with_capacity(11);
            dops.push(0); // Version
            dops.push(cfg.channels.clamp(1, 2) as u8);
            dops.extend_from_slice(&312u16.to_be_bytes()); // PreSkip
            dops.extend_from_slice(&cfg.sample_rate.to_be_bytes());
            dops.extend_from_slice(&0i16.to_be_bytes()); // OutputGain
            dops.push(0); // ChannelMappingFamily
            p.extend_from_slice(&wrap_box(b"dOps", &dops));
            wrap_box(b"Opus", &p)
        }
    }
}

fn build_esds(asc: &[u8]) -> Vec<u8> {
    let dec_spec_len = asc.len() as u8;
    let dec_cfg_len = 13 + 2 + dec_spec_len;
    let es_desc_len = 3 + 2 + dec_cfg_len + 3;

    let mut p = Vec::with_capacity(es_desc_len as usize + 2);
    // ES_Descriptor tag 0x03
    p.push(0x03);
    p.push(es_desc_len);
    p.extend_from_slice(&1u16.to_be_bytes()); // ES_ID
    p.push(0x00); // flags

    // DecoderConfigDescriptor tag 0x04
    p.push(0x04);
    p.push(dec_cfg_len);
    p.push(0x40); // MPEG-4 audio
    p.push(0x15); // streamType = audio
    p.extend_from_slice(&[0x00, 0x18, 0x00]); // bufferSizeDB
    p.extend_from_slice(&192_000u32.to_be_bytes()); // maxBitrate
    p.extend_from_slice(&192_000u32.to_be_bytes()); // avgBitrate

    // DecoderSpecificInfo tag 0x05
    p.push(0x05);
    p.push(dec_spec_len);
    p.extend_from_slice(asc);

    // SLConfigDescriptor tag 0x06
    p.push(0x06);
    p.push(0x01);
    p.push(0x02);

    wrap_full_box(b"esds", 0, 0, &p)
}

fn build_stts(samples: &[PreparedSample]) -> Vec<u8> {
    // Run-length encode sample durations.
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for s in samples {
        if let Some(last) = runs.last_mut() {
            if last.1 == s.duration_ticks {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, s.duration_ticks));
    }
    let mut p = Vec::with_capacity(4 + runs.len() * 8);
    p.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, delta) in runs {
        p.extend_from_slice(&count.to_be_bytes());
        p.extend_from_slice(&delta.to_be_bytes());
    }
    wrap_full_box(b"stts", 0, 0, &p)
}

fn build_ctts(samples: &[PreparedSample]) -> Vec<u8> {
    let mut runs: Vec<(u32, i32)> = Vec::new();
    for s in samples {
        if let Some(last) = runs.last_mut() {
            if last.1 == s.cts_offset_ticks {
                last.0 += 1;
                continue;
            }
        }
        runs.push((1, s.cts_offset_ticks));
    }
    let mut p = Vec::with_capacity(4 + runs.len() * 8);
    p.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, offset) in runs {
        p.extend_from_slice(&count.to_be_bytes());
        p.extend_from_slice(&offset.to_be_bytes());
    }
    wrap_full_box(b"ctts", 1, 0, &p)
}

fn build_stss(samples: &[PreparedSample]) -> Vec<u8> {
    let mut syncs = Vec::new();
    for (idx, s) in samples.iter().enumerate() {
        if s.is_keyframe {
            syncs.push((idx + 1) as u32); // 1-based sample number
        }
    }
    let mut p = Vec::with_capacity(4 + syncs.len() * 4);
    p.extend_from_slice(&(syncs.len() as u32).to_be_bytes());
    for sample_num in syncs {
        p.extend_from_slice(&sample_num.to_be_bytes());
    }
    wrap_full_box(b"stss", 0, 0, &p)
}

/// Samples that share one place in the list of places. With a place for each of them, the tables
/// of a recording of some hours get larger than Qlen and many players accept.
const SAMPLES_PER_CHUNK: usize = 32;

fn build_stsc(samples: usize) -> Vec<u8> {
    let full = samples / SAMPLES_PER_CHUNK;
    let runs = [
        (1, SAMPLES_PER_CHUNK, full > 0),
        (full + 1, samples % SAMPLES_PER_CHUNK, true),
    ];
    let runs = runs.iter().filter(|(_, len, used)| *len > 0 && *used);
    let mut p = Vec::with_capacity(28);
    p.extend_from_slice(&(runs.clone().count() as u32).to_be_bytes());
    for (first_chunk, samples_per_chunk, _) in runs {
        p.extend_from_slice(&(*first_chunk as u32).to_be_bytes());
        p.extend_from_slice(&(*samples_per_chunk as u32).to_be_bytes());
        p.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    }
    wrap_full_box(b"stsc", 0, 0, &p)
}

fn build_stsz(samples: &[PreparedSample]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + samples.len() * 4);
    p.extend_from_slice(&0u32.to_be_bytes()); // variable sample size
    p.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    for s in samples {
        p.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
    }
    wrap_full_box(b"stsz", 0, 0, &p)
}

fn build_co64(samples: &[PreparedSample]) -> Vec<u8> {
    let chunks = samples.len().div_ceil(SAMPLES_PER_CHUNK);
    let mut p = Vec::with_capacity(4 + chunks * 8);
    p.extend_from_slice(&(chunks as u32).to_be_bytes());
    for s in samples.iter().step_by(SAMPLES_PER_CHUNK) {
        p.extend_from_slice(&s.mdat_offset.to_be_bytes());
    }
    wrap_full_box(b"co64", 0, 0, &p)
}

/// Lightweight ISO BMFF parser used in automated tests and self-checks to verify fast-start
/// layout, exact duration, track counts, and keyframe-at-sample-1 guarantees.
pub fn inspect_mp4(bytes: &[u8]) -> CoreResult<Mp4Inspection> {
    let mut top_level_boxes = Vec::new();
    let mut moov_slice: Option<&[u8]> = None;

    let mut pos = 0usize;
    while pos + 8 <= bytes.len() {
        let size32 =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        let fourcc = [
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ];
        let (box_size, header_len) = if size32 == 1 {
            if pos + 16 > bytes.len() {
                return Err(CoreError::Mux("truncated 64-bit box header".into()));
            }
            let sz = u64::from_be_bytes([
                bytes[pos + 8],
                bytes[pos + 9],
                bytes[pos + 10],
                bytes[pos + 11],
                bytes[pos + 12],
                bytes[pos + 13],
                bytes[pos + 14],
                bytes[pos + 15],
            ]) as usize;
            (sz, 16usize)
        } else if size32 == 0 {
            (bytes.len() - pos, 8usize)
        } else {
            (size32 as usize, 8usize)
        };
        if box_size < header_len || pos + box_size > bytes.len() {
            return Err(CoreError::Mux("corrupt MP4 box length".into()));
        }
        top_level_boxes.push(fourcc);
        if &fourcc == b"moov" {
            moov_slice = Some(&bytes[pos + header_len..pos + box_size]);
        }
        pos += box_size;
    }

    let moov_idx = top_level_boxes.iter().position(|b| b == b"moov");
    let mdat_idx = top_level_boxes.iter().position(|b| b == b"mdat");
    let fast_start = matches!((moov_idx, mdat_idx), (Some(m), Some(d)) if m < d);

    let moov = moov_slice.ok_or_else(|| CoreError::Mux("missing moov box".into()))?;
    let mut movie_duration_ms = 0u64;
    let mut track_count = 0usize;
    let mut first_video_sync_sample = None;
    let mut video_sample_count = 0u32;

    walk_boxes(moov, &mut |fourcc, payload| {
        if fourcc == b"mvhd" && payload.len() >= 32 {
            let version = payload[0];
            if version == 1 && payload.len() >= 32 {
                let ts = u32::from_be_bytes([payload[20], payload[21], payload[22], payload[23]]);
                let dur = u64::from_be_bytes([
                    payload[24],
                    payload[25],
                    payload[26],
                    payload[27],
                    payload[28],
                    payload[29],
                    payload[30],
                    payload[31],
                ]);
                if ts > 0 {
                    movie_duration_ms = (dur * 1_000) / u64::from(ts);
                }
            }
        } else if fourcc == b"trak" {
            track_count += 1;
            walk_boxes(payload, &mut |inner_cc, inner_p| {
                if inner_cc == b"stss" && inner_p.len() >= 12 {
                    let count =
                        u32::from_be_bytes([inner_p[4], inner_p[5], inner_p[6], inner_p[7]]);
                    if count > 0 && first_video_sync_sample.is_none() {
                        first_video_sync_sample = Some(u32::from_be_bytes([
                            inner_p[8],
                            inner_p[9],
                            inner_p[10],
                            inner_p[11],
                        ]));
                    }
                } else if inner_cc == b"stsz" && inner_p.len() >= 12 && video_sample_count == 0 {
                    video_sample_count =
                        u32::from_be_bytes([inner_p[8], inner_p[9], inner_p[10], inner_p[11]]);
                }
            });
        }
    });

    Ok(Mp4Inspection {
        top_level_boxes,
        fast_start,
        movie_duration_ms,
        track_count,
        first_video_sync_sample,
        video_sample_count,
    })
}

fn walk_boxes<F: FnMut(&[u8; 4], &[u8])>(data: &[u8], cb: &mut F) {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        if size < 8 || pos + size > data.len() {
            break;
        }
        let fourcc = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
        let payload = &data[pos + 8..pos + size];
        cb(&fourcc, payload);
        if matches!(&fourcc, b"mdia" | b"minf" | b"stbl") {
            walk_boxes(payload, cb);
        }
        pos += size;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ring::EncodedPacketRing;
    use bytes::Bytes;

    #[test]
    fn start_codes_are_found_at_every_position() {
        // Every byte string of length 9 made of 0, 1 and 2, against the obvious search.
        for n in 0..3usize.pow(9) {
            let data: Vec<u8> = (0..9).map(|d| (n / 3usize.pow(d) % 3) as u8).collect();
            for pos in 0..3 {
                let expected = (pos..data.len()).find_map(|p| {
                    if data[p..].starts_with(&[0, 0, 1]) {
                        Some((p, 3))
                    } else if data[p..].starts_with(&[0, 0, 0, 1]) {
                        Some((p, 4))
                    } else {
                        None
                    }
                });
                assert_eq!(find_start_code(&data, pos), expected, "{data:?} from {pos}");
            }
        }
    }

    #[test]
    fn zeros_between_units_are_not_part_of_them() {
        let data = [0, 0, 1, 8, 7, 0, 0, 0, 0, 0, 0, 0, 1, 5, 0, 9, 0, 0, 0, 1];
        assert_eq!(split_annex_b_nals(&data), [&[8, 7][..], &[5, 0, 9]]);
    }

    #[test]
    fn hevc_header_states_the_profile_and_level_of_the_stream() {
        // Main 10, level 5.1, with an emulation prevention byte inside the zeros.
        let sps = [
            0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x99, 0xA0,
        ];
        assert_eq!(
            hevc_profile_tier_level(&sps),
            Some([0x02, 0x20, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x99])
        );
        assert_eq!(hevc_profile_tier_level(&sps[..8]), None);
        // A real 3 behind the inserted one stays.
        let sps = [
            0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x03, 0x90, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x99, 0xA0,
        ];
        assert_eq!(
            hevc_profile_tier_level(&sps),
            Some([0x02, 0x20, 0, 0, 3, 0x90, 0, 0, 0, 0, 0, 0x99])
        );
    }

    #[test]
    fn av1_header_states_the_level_of_the_stream() {
        // The first bytes that SVT-AV1 writes for 4K60 and for 1440p120 in 10 bits.
        let uhd = [
            0x12, 0x00, 0x0A, 0x0C, 0x02, 0x00, 0x00, 0x6A, 0x97, 0x7D, 0xFF, 0x0D, 0xE2, 0x57,
            0xC8, 0x02, 0x32, 0xD9,
        ];
        let header = av1_config_record(&uhd, ColorSpace::SdrRec709).expect("header");
        assert_eq!(header[..4], [0x81, 0x0D, 0x0C, 0x00]); // level 5.1
        assert_eq!(header[4..], uhd[2..16]);
        let hdr = av1_config_record(&uhd, ColorSpace::Hdr10PqRec2020).expect("header");
        assert_eq!(hdr[2], 0x4C);
        // Never reads past the end.
        for cut in 0..16 {
            assert_eq!(av1_config_record(&uhd[..cut], ColorSpace::SdrRec709), None);
        }
        assert_eq!(
            av1_config_record(&[0x0A, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], ColorSpace::SdrRec709),
            None
        );
    }

    #[test]
    fn muxes_fast_start_mp4_from_ram_ring_with_sps_pps_and_audio() {
        let mut ring = EncodedPacketRing::new(30, 32);

        // Minimal Annex-B H.264 SPS + PPS + IDR keyframe.
        let idr_annex_b: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0xB0, // PPS
            0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0, // IDR slice
        ];
        let p_frame_annex_b: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];

        for i in 0..60 {
            let pts_us = i * 16_667;
            let is_kf = i % 30 == 0;
            ring.push(EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us,
                dts_us: pts_us,
                duration_us: 16_667,
                is_keyframe: is_kf,
                format: BitstreamFormat::AnnexB,
                data: Bytes::from(if is_kf {
                    idr_annex_b.clone()
                } else {
                    p_frame_annex_b.clone()
                }),
            });
            if i % 2 == 0 {
                ring.push(EncodedPacket {
                    track_id: 1,
                    media: MediaKind::Audio,
                    pts_us,
                    dts_us: pts_us,
                    duration_us: 21_333,
                    is_keyframe: true,
                    format: BitstreamFormat::Raw,
                    data: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C]),
                });
            }
        }

        let snap = ring.snapshot_replay(None).expect("snapshot");
        let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
        let acfg = vec![AudioTrackConfig::new_aac(1, "Mix", 48_000, 2)];

        let mut buf = Vec::new();
        let report = write_fast_start_mp4(&mut buf, &vcfg, &acfg, &snap.packets).expect("mux");
        assert_eq!(report.video_samples, 60);
        assert_eq!(report.video_keyframes, 2);
        assert_eq!(report.audio_tracks, 1);
        assert!(report.first_video_sample_is_keyframe);
        assert!((980..=1020).contains(&report.duration_ms));

        let info = inspect_mp4(&buf).expect("inspect");
        assert!(info.fast_start, "moov must precede mdat");
        assert_eq!(info.top_level_boxes, vec![*b"ftyp", *b"moov", *b"mdat"]);
        assert_eq!(info.track_count, 2);
        assert_eq!(info.first_video_sync_sample, Some(1));
        assert_eq!(info.video_sample_count, 60);
    }

    /// Two pictures and two sound packets as they are in a file, all with different content.
    fn small_packets() -> Vec<EncodedPacket> {
        [
            (MediaKind::Video, 0, vec![0, 0, 0, 2, 0x65, 1]),
            (MediaKind::Audio, 0, vec![0x21, 7]),
            (MediaKind::Video, 16_667, vec![0, 0, 0, 3, 0x41, 2, 3]),
            (MediaKind::Audio, 21_333, vec![0x21, 8, 9]),
        ]
        .map(|(media, pts_us, data)| EncodedPacket {
            track_id: u8::from(media == MediaKind::Audio),
            media,
            pts_us,
            dts_us: pts_us,
            duration_us: 16_667,
            is_keyframe: pts_us == 0,
            format: match media {
                MediaKind::Video => BitstreamFormat::LengthPrefixed4,
                MediaKind::Audio => BitstreamFormat::Raw,
            },
            data: data.into(),
        })
        .into()
    }

    fn small_config() -> (VideoTrackConfig, [AudioTrackConfig; 1]) {
        let mut video = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
        video.sps = vec![vec![0x67, 0x64, 0x00, 0x29, 0xAC]];
        video.pps = vec![vec![0x68, 0xEE, 0x3C, 0xB0]];
        (video, [AudioTrackConfig::new_aac(1, "Mix", 48_000, 2)])
    }

    #[test]
    fn packets_left_in_a_file_give_the_same_clip_as_packets_in_memory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (video, audio) = small_config();
        let mut packets = small_packets();
        let from_memory = dir.path().join("memory.mp4");
        write_fast_start_mp4_to_path(&from_memory, &video, &audio, &packets).expect("memory");

        // The same bytes with gaps between them, and no longer in memory.
        let (mut bytes, mut parts) = (Vec::new(), Vec::new());
        for p in &mut packets {
            bytes.extend_from_slice(b"gap");
            parts.push(FilePart {
                offset: bytes.len() as u64,
                len: p.data.len() as u32,
            });
            bytes.extend_from_slice(&std::mem::take(&mut p.data));
        }
        let source = dir.path().join("source.bin");
        std::fs::write(&source, bytes).expect("source");
        let source = File::open(source).expect("open source");
        let from_file = dir.path().join("file.mp4");
        let source = |cancelled| SourceFile {
            file: &source,
            parts: &parts,
            cancelled,
        };
        copy_to_fast_start_mp4(&from_file, &video, &audio, &packets, &source(&|| false))
            .expect("file");
        let stopped = dir.path().join("stopped.mp4");
        copy_to_fast_start_mp4(&stopped, &video, &audio, &packets, &source(&|| true))
            .expect_err("cancelled");
        assert!(!stopped.exists());

        let read = |path| std::fs::read(path).expect("read");
        assert_eq!(read(from_file), read(from_memory));
    }

    #[test]
    fn a_failed_save_leaves_no_file_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (video, audio) = small_config();
        let packets = small_packets();
        let source = SourceFile {
            file: &tempfile::tempfile().expect("empty source"),
            parts: &vec![FilePart { offset: 0, len: 9 }; packets.len()],
            cancelled: &|| false,
        };
        let out = dir.path().join("clip.mp4");
        copy_to_fast_start_mp4(&out, &video, &audio, &packets, &source)
            .expect_err("the source is too short");
        assert_eq!(std::fs::read_dir(dir.path()).expect("list").count(), 0);
    }

    #[test]
    fn hdr10_hevc_mp4_writes_main10_hvcc_and_bt2020_pq_colr_box() {
        let mut vcfg = VideoTrackConfig::new_h264(3840, 2160, 60, 1);
        vcfg.codec = VideoCodec::Hevc;
        vcfg.color_space = ColorSpace::Hdr10PqRec2020;
        let pkt = EncodedPacket {
            track_id: 0,
            media: MediaKind::Video,
            pts_us: 0,
            dts_us: 0,
            duration_us: 16_667,
            is_keyframe: true,
            format: BitstreamFormat::AnnexB,
            data: Bytes::from_static(&[
                0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, // VPS
                0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x02, // SPS
                0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x73, // PPS
                0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, 0x08, // IDR_W_RADL
            ]),
        };
        let mut buf = Vec::new();
        write_fast_start_mp4(&mut buf, &vcfg, &[], &[pkt]).expect("hdr10 mux");

        // Verify ISO BMFF colr/nclx (9=BT.2020, 16=SMPTE ST 2084 PQ, 9=BT.2020nc, studio range=0)
        let expected_colr: &[u8] = &[
            b'c', b'o', b'l', b'r', b'n', b'c', b'l', b'x', 0x00, 0x09, 0x00, 0x10, 0x00, 0x09,
            0x00,
        ];
        assert!(
            buf.windows(expected_colr.len()).any(|w| w == expected_colr),
            "expected HDR10 BT.2020/PQ colr box in MP4"
        );
        // Verify Main10 profile_idc = 0x02 in hvcC
        let hvcc_pos = buf
            .windows(4)
            .position(|w| w == b"hvcC")
            .expect("hvcC box present");
        assert_eq!(buf[hvcc_pos + 5], 0x02, "expected HEVC Main10 profile_idc");
    }
}
