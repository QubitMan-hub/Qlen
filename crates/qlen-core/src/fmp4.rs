use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::codec::{AudioCodec, AudioTrackConfig, ColorSpace, VideoCodec, VideoTrackConfig};
use crate::error::{CoreError, CoreResult};
use crate::mp4::{build_audio_sample_entry, build_colr_box, split_annex_b_nals};
use crate::packet::{BitstreamFormat, EncodedPacket, MediaKind};

const TIMESCALE: u32 = 90_000;
const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MOOF_BYTES: u64 = 16 * 1024 * 1024;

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

type AudioFragment = (u32, u64, Vec<(Vec<u8>, u32)>);

struct Fmp4AudioState {
    config: AudioTrackConfig,
    mp4_track_id: u32,
    base_decode_time_ticks: u64,
    pending: Vec<EncodedPacket>,
}

/// Streaming crash-safe fragmented MP4 (`ftyp` + `moov[mvex]` + GOP `moof`/`mdat` segments) writer
/// supporting video + multi-track audio.
///
/// Every GOP fragment is flushed cleanly so a power cut, GPU reset, or process kill leaves all
/// previously flushed GOPs intact on disk. `finalize()` patches the header duration in place
/// without copying or re-encoding payload bytes; if a crash skips `finalize()`, startup calls
/// `repair_fmp4_in_place()` to truncate any partial tail and patch the exact duration in place.
pub struct Fmp4Writer {
    file: File,
    video_cfg: VideoTrackConfig,
    audio_tracks: BTreeMap<u8, Fmp4AudioState>,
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
        Self::create_with_audio(path, video_cfg, Vec::new())
    }

    pub fn create_with_audio(
        path: &Path,
        video_cfg: VideoTrackConfig,
        audio_cfgs: Vec<AudioTrackConfig>,
    ) -> CoreResult<Self> {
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

        let mut audio_tracks = BTreeMap::new();
        for (idx, cfg) in audio_cfgs.into_iter().enumerate() {
            let mp4_track_id = 2 + idx as u32;
            audio_tracks.insert(
                cfg.track_id,
                Fmp4AudioState {
                    config: cfg,
                    mp4_track_id,
                    base_decode_time_ticks: 0,
                    pending: Vec::with_capacity(128),
                },
            );
        }

        Ok(Self {
            file,
            video_cfg,
            audio_tracks,
            header_written: false,
            sequence_number: 1,
            base_decode_time_ticks: 0,
            first_pts_us: None,
            pending_gop: Vec::with_capacity(128),
            total_samples: 0,
            default_sample_ticks,
        })
    }

    /// Pushes an encoded video or audio packet. Automatically flushes a crash-safe `moof`/`mdat`
    /// fragment at every video IDR keyframe boundary so at most 1 GOP is ever in flight.
    pub fn push_packet(&mut self, packet: EncodedPacket) -> CoreResult<()> {
        match packet.media {
            MediaKind::Video => {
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
            MediaKind::Audio => {
                let Some(first_pts) = self.first_pts_us else {
                    return Ok(());
                };
                // Drop audio packets strictly predating the first video keyframe by more than 1 frame.
                if packet.pts_us + 25_000 < first_pts {
                    return Ok(());
                }
                if let Some(track) = self.audio_tracks.get_mut(&packet.track_id) {
                    track.pending.push(packet);
                }
                Ok(())
            }
        }
    }

    /// Flushes the currently buffered GOP (video + audio tracks) as one atomic `moof` + `mdat` fragment.
    pub fn flush_pending_gop(&mut self) -> CoreResult<()> {
        if self.pending_gop.is_empty() {
            return Ok(());
        }

        let packets = std::mem::take(&mut self.pending_gop);
        let mut normalized_video: Vec<(Vec<u8>, u32, bool)> = Vec::with_capacity(packets.len());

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
                let raw = ((u128::from(dur_us) * u128::from(TIMESCALE) + 500_000u128)
                    / 1_000_000u128)
                    .max(1) as u32;
                // Snap normal OS/MFT wakeup jitter (<= 1.5x frame period) to exact CFR ticks so
                // players, FFmpeg, and editors see exact 60/1 fps with zero DTS rounding collisions.
                let nom = self.default_sample_ticks.max(1);
                if raw <= nom.saturating_add(nom / 2) {
                    nom
                } else {
                    raw
                }
            } else {
                self.default_sample_ticks
            };
            normalized_video.push((payload, dur_ticks, pkt.is_keyframe));
        }

        if normalized_video.is_empty() {
            return Ok(());
        }

        if !self.header_written {
            let audio_cfgs: Vec<(u32, &AudioTrackConfig)> = self
                .audio_tracks
                .values()
                .map(|t| (t.mp4_track_id, &t.config))
                .collect();
            let ftyp = build_fmp4_ftyp(self.video_cfg.codec);
            let moov = build_fmp4_init_moov(&self.video_cfg, &audio_cfgs);
            self.file.write_all(&ftyp)?;
            self.file.write_all(&moov)?;
            self.header_written = true;
        }

        let seq = self.sequence_number;
        let video_base_dts = self.base_decode_time_ticks;
        let frag_ticks: u64 = normalized_video.iter().map(|(_, d, _)| u64::from(*d)).sum();

        // Prepare audio track payloads for this fragment (commit base_decode_time_ticks only after I/O succeeds).
        let mut audio_frags: Vec<AudioFragment> = Vec::new();
        let mut audio_tick_deltas: Vec<(u8, u64)> = Vec::new();
        for (&tid, track) in &mut self.audio_tracks {
            if track.pending.is_empty() {
                continue;
            }
            let raw_audio = std::mem::take(&mut track.pending);
            let sr = track.config.sample_rate.max(8_000);
            let mut samples = Vec::with_capacity(raw_audio.len());
            let base_dts = track.base_decode_time_ticks;
            let mut track_frag_ticks = 0u64;
            for pkt in raw_audio {
                if pkt.data.is_empty() {
                    continue;
                }
                let dur_ticks = match track.config.codec {
                    // Exact 1024 sample ticks per AAC-LC access unit -> 0.000 s/hr drift.
                    AudioCodec::AacLc => 1024u32,
                    AudioCodec::Opus => {
                        if pkt.duration_us > 0 {
                            ((u128::from(pkt.duration_us) * u128::from(sr) + 500_000u128)
                                / 1_000_000u128)
                                .max(1) as u32
                        } else {
                            960u32
                        }
                    }
                };
                track_frag_ticks = track_frag_ticks.saturating_add(u64::from(dur_ticks));
                samples.push((pkt.data.to_vec(), dur_ticks));
            }
            if !samples.is_empty() {
                audio_tick_deltas.push((tid, track_frag_ticks));
                audio_frags.push((track.mp4_track_id, base_dts, samples));
            }
        }

        let moof = build_moof_multitrack(seq, video_base_dts, &normalized_video, &audio_frags);

        let video_payload_len: usize = normalized_video.iter().map(|(d, _, _)| d.len()).sum();
        let audio_payload_len: usize = audio_frags
            .iter()
            .flat_map(|(_, _, samples)| samples.iter())
            .map(|(d, _)| d.len())
            .sum();
        let mdat_payload_len = video_payload_len.saturating_add(audio_payload_len);
        let mdat_size = u32::try_from(8 + mdat_payload_len)
            .map_err(|_| CoreError::Mux("fragment exceeds 4 GiB".into()))?;

        // Snapshot file offset before writing so a disk-full (ENOSPC) partial write rolls back cleanly.
        let pre_frag_pos = self.file.stream_position()?;
        let write_res: std::io::Result<()> = (|| {
            self.file.write_all(&moof)?;
            self.file.write_all(&mdat_size.to_be_bytes())?;
            self.file.write_all(b"mdat")?;
            for (data, _, _) in &normalized_video {
                self.file.write_all(data)?;
            }
            for (_, _, samples) in &audio_frags {
                for (data, _) in samples {
                    self.file.write_all(data)?;
                }
            }
            self.file.flush()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = self.file.set_len(pre_frag_pos);
            let _ = self.file.seek(SeekFrom::Start(pre_frag_pos));
            return Err(err.into());
        }

        // Commit fragment counters only after the full fragment is safely on disk.
        self.sequence_number = self.sequence_number.saturating_add(1);
        self.base_decode_time_ticks = self.base_decode_time_ticks.saturating_add(frag_ticks);
        self.total_samples = self
            .total_samples
            .saturating_add(normalized_video.len() as u32);
        for (tid, delta) in audio_tick_deltas {
            if let Some(track) = self.audio_tracks.get_mut(&tid) {
                track.base_decode_time_ticks = track.base_decode_time_ticks.saturating_add(delta);
            }
        }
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

/// Scans an unfinalized or crash-interrupted fragmented `.mp4` (fMP4) **in place** without copying
/// or re-encoding payload bytes:
/// - **Safety guard:** Verifies that `moov` actually contains an `mvex` box before modifying
///   anything. Normal finalized Fast-Start MP4s (`ftyp` + `moov` + `mdat` with no `mvex`) are
///   returned immediately with `was_modified: false` and NEVER truncated!
/// - Validates `ftyp` + `moov[mvex]` and every complete `moof` + `mdat` fragment pair (including
///   checking `mdat` payload length against declared `trun` sample byte sizes).
/// - Caps `moov` / `moof` allocations so corrupted box sizes cannot OOM.
/// - Truncates any half-written/corrupt trailing fragment cleanly and patches `mvhd` + `mehd`.
pub fn repair_fmp4_in_place(path: &Path) -> CoreResult<Fmp4RepairReport> {
    // Open read-only first so finalized Fast-Start MP4s (and read-only/locked clips) are never
    // opened for write unless they are genuinely fragmented (`moov[mvex]`) and require repair.
    let mut file = File::open(path)?;
    let original_size = file.metadata()?.len();
    if original_size < 16 {
        return Err(CoreError::Mux("file too small to be a valid fMP4".into()));
    }

    let mut pos: u64 = 0;
    let mut saw_ftyp = false;
    let mut saw_moov = false;
    let mut is_fragmented = false;
    let mut non_frag_duration_ms: u64 = 0;
    let mut last_valid_end: u64 = 0;
    let mut pending_moof: Option<MoofSummary> = None;
    let mut valid_fragments: u32 = 0;
    let mut total_video_ticks: u64 = 0;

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
                let payload_len = box_size - header_len;
                if payload_len > MAX_MOOV_BYTES {
                    return Err(CoreError::Mux(
                        "moov box exceeds safety limit (32 MiB)".into(),
                    ));
                }
                let mut moov_payload = vec![0u8; payload_len as usize];
                file.seek(SeekFrom::Start(pos + header_len))?;
                file.read_exact(&mut moov_payload)?;
                is_fragmented = moov_contains_mvex(&moov_payload);
                non_frag_duration_ms = parse_mvhd_duration_ms(&moov_payload);
                last_valid_end = pos + box_size;

                // CRITICAL DATA-LOSS GUARD: Non-fragmented MP4s (`ftyp + moov + mdat` with no
                // `mvex`) are finalized standard MP4 files and must NEVER be truncated!
                if !is_fragmented {
                    return Ok(Fmp4RepairReport {
                        was_modified: false,
                        original_size,
                        repaired_size: original_size,
                        truncated_bytes: 0,
                        valid_fragments: 0,
                        duration_ms: non_frag_duration_ms,
                    });
                }
            }
            b"moof" => {
                if !is_fragmented {
                    break;
                }
                let payload_len = box_size - header_len;
                if payload_len > MAX_MOOF_BYTES {
                    break; // Corrupt/oversized moof -> stop cleanly at last valid fragment.
                }
                let mut moof_payload = vec![0u8; payload_len as usize];
                file.seek(SeekFrom::Start(pos + header_len))?;
                file.read_exact(&mut moof_payload)?;
                pending_moof = Some(inspect_moof(&moof_payload));
            }
            b"mdat" => {
                if !is_fragmented {
                    // Normal MP4 where `mdat` appeared before `moov` (non-fast-start MP4).
                    // Never truncate standard MP4s!
                    return Ok(Fmp4RepairReport {
                        was_modified: false,
                        original_size,
                        repaired_size: original_size,
                        truncated_bytes: 0,
                        valid_fragments: 0,
                        duration_ms: non_frag_duration_ms,
                    });
                }
                if let Some(summary) = pending_moof.take() {
                    let mdat_payload_bytes = box_size - header_len;
                    if mdat_payload_bytes < summary.total_sample_bytes {
                        // Declared samples do not fit inside mdat -> corrupt/truncated fragment.
                        break;
                    }
                    total_video_ticks =
                        total_video_ticks.saturating_add(summary.video_duration_ticks);
                    valid_fragments = valid_fragments.saturating_add(1);
                    last_valid_end = pos + box_size;
                } else {
                    // Orphan mdat without preceding moof in an fMP4 -> stop before it.
                    break;
                }
            }
            b"free" | b"skip" | b"mfra" | b"sidx" => {
                if pending_moof.is_none() {
                    last_valid_end = pos + box_size;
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

    if !is_fragmented {
        return Ok(Fmp4RepairReport {
            was_modified: false,
            original_size,
            repaired_size: original_size,
            truncated_bytes: 0,
            valid_fragments: 0,
            duration_ms: non_frag_duration_ms,
        });
    }

    // Only open read-write once we have verified this is a fragmented MP4 (`moov` -> `mvex`).
    drop(file);
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;

    let truncated_bytes = original_size.saturating_sub(last_valid_end);
    let mut was_modified = false;

    if truncated_bytes > 0 {
        file.set_len(last_valid_end)?;
        was_modified = true;
    }

    let patched = patch_fmp4_header_durations(&mut file, total_video_ticks)?;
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
        duration_ms: (total_video_ticks * 1_000) / u64::from(TIMESCALE),
    })
}

fn moov_contains_mvex(moov_payload: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos + 8 <= moov_payload.len() {
        let size = u32::from_be_bytes([
            moov_payload[pos],
            moov_payload[pos + 1],
            moov_payload[pos + 2],
            moov_payload[pos + 3],
        ]) as usize;
        if size < 8 || pos + size > moov_payload.len() {
            break;
        }
        if &moov_payload[pos + 4..pos + 8] == b"mvex" {
            return true;
        }
        pos += size;
    }
    false
}

fn parse_mvhd_duration_ms(moov_payload: &[u8]) -> u64 {
    let mut pos = 0usize;
    while pos + 8 <= moov_payload.len() {
        let size = u32::from_be_bytes([
            moov_payload[pos],
            moov_payload[pos + 1],
            moov_payload[pos + 2],
            moov_payload[pos + 3],
        ]) as usize;
        if size < 8 || pos + size > moov_payload.len() {
            break;
        }
        if &moov_payload[pos + 4..pos + 8] == b"mvhd" {
            let p = &moov_payload[pos + 8..pos + size];
            if p.len() >= 32 && p[0] == 1 {
                let ts = u32::from_be_bytes([p[20], p[21], p[22], p[23]]);
                let dur =
                    u64::from_be_bytes([p[24], p[25], p[26], p[27], p[28], p[29], p[30], p[31]]);
                if ts > 0 {
                    return (dur.saturating_mul(1_000)) / u64::from(ts);
                }
            } else if p.len() >= 20 && p[0] == 0 {
                let ts = u32::from_be_bytes([p[12], p[13], p[14], p[15]]);
                let dur = u32::from_be_bytes([p[16], p[17], p[18], p[19]]);
                if ts > 0 {
                    return (u64::from(dur).saturating_mul(1_000)) / u64::from(ts);
                }
            }
        }
        pos += size;
    }
    0
}

#[derive(Debug, Default)]
struct MoofSummary {
    video_duration_ticks: u64,
    total_sample_bytes: u64,
}

fn inspect_moof(moof_payload: &[u8]) -> MoofSummary {
    let mut summary = MoofSummary::default();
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
        let fourcc = &moof_payload[pos + 4..pos + 8];
        let payload = &moof_payload[pos + 8..pos + size];
        if fourcc == b"traf" {
            let (track_id, dur_ticks, sample_bytes) = inspect_traf(payload);
            if track_id == 1 {
                summary.video_duration_ticks =
                    summary.video_duration_ticks.saturating_add(dur_ticks);
            }
            summary.total_sample_bytes = summary.total_sample_bytes.saturating_add(sample_bytes);
        }
        pos += size;
    }
    summary
}

fn inspect_traf(traf_payload: &[u8]) -> (u32, u64, u64) {
    let mut track_id = 1u32;
    let mut total_dur = 0u64;
    let mut total_bytes = 0u64;
    let mut pos = 0usize;

    while pos + 8 <= traf_payload.len() {
        let size = u32::from_be_bytes([
            traf_payload[pos],
            traf_payload[pos + 1],
            traf_payload[pos + 2],
            traf_payload[pos + 3],
        ]) as usize;
        if size < 8 || pos + size > traf_payload.len() {
            break;
        }
        let fourcc = &traf_payload[pos + 4..pos + 8];
        let payload = &traf_payload[pos + 8..pos + size];

        if fourcc == b"tfhd" && payload.len() >= 8 {
            track_id = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        } else if fourcc == b"trun" && payload.len() >= 8 {
            let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
            let sample_count =
                u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
            let mut cursor = 8usize;
            if (flags & 0x000001) != 0 {
                cursor += 4;
            }
            if (flags & 0x000004) != 0 {
                cursor += 4;
            }
            let has_dur = (flags & 0x000100) != 0;
            let has_size = (flags & 0x000200) != 0;
            let has_flags = (flags & 0x000400) != 0;
            let has_cto = (flags & 0x000800) != 0;

            for _ in 0..sample_count {
                if has_dur {
                    if cursor + 4 > payload.len() {
                        break;
                    }
                    let d = u32::from_be_bytes([
                        payload[cursor],
                        payload[cursor + 1],
                        payload[cursor + 2],
                        payload[cursor + 3],
                    ]);
                    total_dur = total_dur.saturating_add(u64::from(d));
                    cursor += 4;
                }
                if has_size {
                    if cursor + 4 > payload.len() {
                        break;
                    }
                    let sz = u32::from_be_bytes([
                        payload[cursor],
                        payload[cursor + 1],
                        payload[cursor + 2],
                        payload[cursor + 3],
                    ]);
                    total_bytes = total_bytes.saturating_add(u64::from(sz));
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

    (track_id, total_dur, total_bytes)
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
            let moov_len = size - 8;
            if moov_len > MAX_MOOV_BYTES {
                return Ok(false);
            }
            let mut moov = vec![0u8; moov_len as usize];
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

fn build_fmp4_init_moov(
    cfg: &VideoTrackConfig,
    audio_cfgs: &[(u32, &AudioTrackConfig)],
) -> Vec<u8> {
    let mut moov_p = Vec::new();
    let next_track_id = 2 + audio_cfgs.len() as u32;

    // mvhd v1 with duration = 0 (patched in place on finalize or crash repair).
    let mut mvhd = Vec::with_capacity(108);
    mvhd.extend_from_slice(&0u64.to_be_bytes());
    mvhd.extend_from_slice(&0u64.to_be_bytes());
    mvhd.extend_from_slice(&TIMESCALE.to_be_bytes());
    mvhd.extend_from_slice(&0u64.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes());
    mvhd.extend_from_slice(&[0u8; 10]);
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        mvhd.extend_from_slice(&v.to_be_bytes());
    }
    mvhd.extend_from_slice(&[0u8; 24]);
    mvhd.extend_from_slice(&next_track_id.to_be_bytes());
    moov_p.extend_from_slice(&wrap_full_box(b"mvhd", 1, 0, &mvhd));

    // Video trak (track_id = 1)
    moov_p.extend_from_slice(&build_fmp4_video_trak(cfg));

    // Audio traks (track_id = 2, 3, ...)
    for &(mp4_tid, acfg) in audio_cfgs {
        moov_p.extend_from_slice(&build_fmp4_audio_trak(mp4_tid, acfg));
    }

    // mvex: mehd (v1 64-bit fragment_duration) + trex for video and each audio track
    let mut mvex_p = Vec::new();
    mvex_p.extend_from_slice(&wrap_full_box(b"mehd", 1, 0, &0u64.to_be_bytes()));
    mvex_p.extend_from_slice(&build_trex(1, 1500, 0x0101_0000));
    for &(mp4_tid, acfg) in audio_cfgs {
        let def_dur = match acfg.codec {
            AudioCodec::AacLc => 1024u32,
            AudioCodec::Opus => 960u32,
        };
        mvex_p.extend_from_slice(&build_trex(mp4_tid, def_dur, 0x0200_0000));
    }
    moov_p.extend_from_slice(&wrap_box(b"mvex", &mvex_p));

    wrap_box(b"moov", &moov_p)
}

fn build_trex(track_id: u32, default_dur: u32, default_flags: u32) -> Vec<u8> {
    let mut trex = Vec::with_capacity(20);
    trex.extend_from_slice(&track_id.to_be_bytes());
    trex.extend_from_slice(&1u32.to_be_bytes());
    trex.extend_from_slice(&default_dur.to_be_bytes());
    trex.extend_from_slice(&0u32.to_be_bytes());
    trex.extend_from_slice(&default_flags.to_be_bytes());
    wrap_full_box(b"trex", 0, 0, &trex)
}

fn build_dinf() -> Vec<u8> {
    let url = wrap_full_box(b"url ", 0, 1, &[]);
    let mut dref_p = Vec::with_capacity(4 + url.len());
    dref_p.extend_from_slice(&1u32.to_be_bytes());
    dref_p.extend_from_slice(&url);
    wrap_box(b"dinf", &wrap_full_box(b"dref", 0, 0, &dref_p))
}

fn build_fmp4_video_trak(cfg: &VideoTrackConfig) -> Vec<u8> {
    let mut tkhd = Vec::with_capacity(96);
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&1u32.to_be_bytes());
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
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&wrap_box(b"stbl", &stbl_p));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&wrap_full_box(b"mdhd", 1, 0, &mdhd));
    mdia_p.extend_from_slice(&wrap_full_box(b"hdlr", 0, 0, &hdlr));
    mdia_p.extend_from_slice(&wrap_box(b"minf", &minf_p));

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&wrap_full_box(b"tkhd", 1, 3, &tkhd));
    trak_p.extend_from_slice(&wrap_box(b"mdia", &mdia_p));
    wrap_box(b"trak", &trak_p)
}

fn build_fmp4_audio_trak(mp4_track_id: u32, acfg: &AudioTrackConfig) -> Vec<u8> {
    let mut tkhd = Vec::with_capacity(96);
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&mp4_track_id.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&0u64.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 8]);
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // alternate_group = 0 (allow simultaneous multi-track playback)
    tkhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume = 1.0
    tkhd.extend_from_slice(&0u16.to_be_bytes());
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        tkhd.extend_from_slice(&v.to_be_bytes());
    }
    tkhd.extend_from_slice(&0u32.to_be_bytes());
    tkhd.extend_from_slice(&0u32.to_be_bytes());

    let mut mdhd = Vec::with_capacity(32);
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&acfg.sample_rate.max(8_000).to_be_bytes());
    mdhd.extend_from_slice(&0u64.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes());
    mdhd.extend_from_slice(&0u16.to_be_bytes());

    let mut hdlr = Vec::with_capacity(40 + acfg.name.len());
    hdlr.extend_from_slice(&0u32.to_be_bytes());
    hdlr.extend_from_slice(b"soun");
    hdlr.extend_from_slice(&[0u8; 12]);
    hdlr.extend_from_slice(acfg.name.as_bytes());
    hdlr.push(0);

    let entry = build_audio_sample_entry(acfg);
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
    minf_p.extend_from_slice(&wrap_full_box(b"smhd", 0, 0, &[0u8; 4]));
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&wrap_box(b"stbl", &stbl_p));

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&wrap_full_box(b"mdhd", 1, 0, &mdhd));
    mdia_p.extend_from_slice(&wrap_full_box(b"hdlr", 0, 0, &hdlr));
    mdia_p.extend_from_slice(&wrap_box(b"minf", &minf_p));

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&wrap_full_box(b"tkhd", 1, 3, &tkhd));
    trak_p.extend_from_slice(&wrap_box(b"mdia", &mdia_p));
    wrap_box(b"trak", &trak_p)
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
            p.extend_from_slice(&build_colr_box(cfg.color_space));
            wrap_box(b"avc1", &p)
        }
        VideoCodec::Hevc => {
            let is_10bit = cfg.color_space == ColorSpace::Hdr10PqRec2020;
            let profile_idc: u8 = if is_10bit { 0x02 } else { 0x01 };
            let bit_depth_byte: u8 = if is_10bit { 0xFA } else { 0xF8 };
            let mut hvcc = vec![
                1,
                profile_idc,
                0x60,
                0x00,
                0x00,
                0x00,
                0x90,
                0x00,
                0x00,
                0x00,
                0x00,
                0x00,
                120,
                0xF0,
                0x00,
                0xFC,
                0xFD,
                bit_depth_byte,
                bit_depth_byte,
                0x00,
                0x00,
                0x0F,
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
            p.extend_from_slice(&build_colr_box(cfg.color_space));
            wrap_box(b"hvc1", &p)
        }
        VideoCodec::Av1 => {
            let default_av1c = if cfg.color_space == ColorSpace::Hdr10PqRec2020 {
                vec![0x81, 0x08, 0x4C, 0x00]
            } else {
                vec![0x81, 0x08, 0x0C, 0x00]
            };
            let av1c = cfg.av1_config.clone().unwrap_or(default_av1c);
            p.extend_from_slice(&wrap_box(b"av1C", &av1c));
            p.extend_from_slice(&build_colr_box(cfg.color_space));
            wrap_box(b"av01", &p)
        }
    }
}

fn build_moof_multitrack(
    seq: u32,
    video_base_dts: u64,
    video_samples: &[(Vec<u8>, u32, bool)],
    audio_frags: &[AudioFragment],
) -> Vec<u8> {
    let mfhd = wrap_full_box(b"mfhd", 0, 0, &seq.to_be_bytes());

    let build_video_traf = |data_offset: i32| {
        let tfhd = wrap_full_box(b"tfhd", 0, 0x020000, &1u32.to_be_bytes());
        let tfdt = wrap_full_box(b"tfdt", 1, 0, &video_base_dts.to_be_bytes());
        let trun_flags: u32 = 0x000001 | 0x000100 | 0x000200 | 0x000400;
        let mut p = Vec::with_capacity(8 + video_samples.len() * 12);
        p.extend_from_slice(&(video_samples.len() as u32).to_be_bytes());
        p.extend_from_slice(&data_offset.to_be_bytes());
        for (data, dur, is_kf) in video_samples {
            p.extend_from_slice(&dur.to_be_bytes());
            p.extend_from_slice(&(data.len() as u32).to_be_bytes());
            let sample_flags: u32 = if *is_kf { 0x0200_0000 } else { 0x0101_0000 };
            p.extend_from_slice(&sample_flags.to_be_bytes());
        }
        let trun = wrap_full_box(b"trun", 0, trun_flags, &p);
        let mut traf_p = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
        traf_p.extend_from_slice(&tfhd);
        traf_p.extend_from_slice(&tfdt);
        traf_p.extend_from_slice(&trun);
        wrap_box(b"traf", &traf_p)
    };

    let build_audio_traf =
        |mp4_tid: u32, base_dts: u64, samples: &[(Vec<u8>, u32)], data_offset: i32| {
            let tfhd = wrap_full_box(b"tfhd", 0, 0x020000, &mp4_tid.to_be_bytes());
            let tfdt = wrap_full_box(b"tfdt", 1, 0, &base_dts.to_be_bytes());
            let trun_flags: u32 = 0x000001 | 0x000100 | 0x000200;
            let mut p = Vec::with_capacity(8 + samples.len() * 8);
            p.extend_from_slice(&(samples.len() as u32).to_be_bytes());
            p.extend_from_slice(&data_offset.to_be_bytes());
            for (data, dur) in samples {
                p.extend_from_slice(&dur.to_be_bytes());
                p.extend_from_slice(&(data.len() as u32).to_be_bytes());
            }
            let trun = wrap_full_box(b"trun", 0, trun_flags, &p);
            let mut traf_p = Vec::with_capacity(tfhd.len() + tfdt.len() + trun.len());
            traf_p.extend_from_slice(&tfhd);
            traf_p.extend_from_slice(&tfdt);
            traf_p.extend_from_slice(&trun);
            wrap_box(b"traf", &traf_p)
        };

    // Pass 1: measure total moof size using placeholder data_offsets (fixed 4-byte i32).
    let mut placeholder_len = 8 + mfhd.len() + build_video_traf(0).len();
    for (tid, base_dts, samples) in audio_frags {
        placeholder_len += build_audio_traf(*tid, *base_dts, samples, 0).len();
    }

    // Pass 2: compute exact data_offset per traf relative to start of moof.
    let mut mdat_cursor = (placeholder_len + 8) as i32; // +8 skips mdat box header
    let mut moof_p = Vec::with_capacity(placeholder_len);
    moof_p.extend_from_slice(&mfhd);
    moof_p.extend_from_slice(&build_video_traf(mdat_cursor));
    let video_bytes: usize = video_samples.iter().map(|(d, _, _)| d.len()).sum();
    mdat_cursor += video_bytes as i32;

    for (tid, base_dts, samples) in audio_frags {
        moof_p.extend_from_slice(&build_audio_traf(*tid, *base_dts, samples, mdat_cursor));
        let audio_bytes: usize = samples.iter().map(|(d, _)| d.len()).sum();
        mdat_cursor += audio_bytes as i32;
    }

    wrap_box(b"moof", &moof_p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::{inspect_mp4, write_fast_start_mp4_to_path};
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
        let aac_frame: Vec<u8> = vec![0x21, 0x10, 0x04, 0x60, 0x8C, 0x1C];

        // Write 3 full 1-second GOPs (180 frames at 60 fps + audio) and simulate crash by NOT calling finalize().
        {
            let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
            let acfg = AudioTrackConfig::new_aac(1, "System Audio", 48_000, 2);
            let mut writer =
                Fmp4Writer::create_with_audio(&path, vcfg, vec![acfg]).expect("create fmp4");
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
                    .expect("push video");
                if i % 2 == 0 {
                    writer
                        .push_packet(EncodedPacket {
                            track_id: 1,
                            media: MediaKind::Audio,
                            pts_us: (i / 2) * 21_333,
                            dts_us: (i / 2) * 21_333,
                            duration_us: 21_333,
                            is_keyframe: true,
                            format: BitstreamFormat::Raw,
                            data: Bytes::from(aac_frame.clone()),
                        })
                        .expect("push audio");
                }
            }
            writer.flush_pending_gop().expect("flush 3rd gop");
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
        assert!(report.duration_ms >= 2990 && report.duration_ms <= 3010);

        let inspected =
            inspect_mp4(&std::fs::read(&path).expect("read repaired")).expect("inspect");
        assert!(inspected.fast_start);
        assert!(inspected.movie_duration_ms >= 2990);
        assert_eq!(inspected.track_count, 2);
    }

    #[test]
    fn repair_never_truncates_finalized_fast_start_mp4() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("saved_clip.mp4");

        let idr: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
        ];
        let p_frame: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];
        let mut pkts = Vec::new();
        for i in 0..60i64 {
            pkts.push(EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us: i * 16_667,
                dts_us: i * 16_667,
                duration_us: 16_667,
                is_keyframe: i == 0,
                format: BitstreamFormat::AnnexB,
                data: Bytes::from(if i == 0 { idr.clone() } else { p_frame.clone() }),
            });
        }
        let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
        write_fast_start_mp4_to_path(&path, &vcfg, &[], &pkts).expect("mux fast-start mp4");
        let original_bytes = std::fs::read(&path).expect("read original");

        // Running startup repair MUST leave normal Fast-Start MP4s 100% byte-for-byte untouched,
        // even when the file is read-only!
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).expect("set readonly");

        let report = repair_fmp4_in_place(&path).expect("repair check on readonly fast-start");
        assert!(!report.was_modified);
        assert_eq!(report.truncated_bytes, 0);
        assert_eq!(report.repaired_size, original_bytes.len() as u64);
        assert_eq!(std::fs::read(&path).expect("read after"), original_bytes);

        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut rw = std::fs::metadata(&path).expect("meta").permissions();
            rw.set_readonly(false);
            let _ = std::fs::set_permissions(&path, rw);
        }
    }

    #[test]
    fn fmp4_audio_tkhd_uses_zero_alternate_group_for_multi_track_playback() {
        let acfg = AudioTrackConfig::new_aac(1, "System Audio", 48_000, 2);
        let trak = build_fmp4_audio_trak(2, &acfg);
        // `trak` header (8) -> `tkhd` v1 full box: header(8) + vf(4) + creation(8) + mod(8) +
        // track_id(4) + res(4) + duration(8) + res2(8) + layer(2) = offset 62 -> alternate_group (2).
        assert_eq!(&trak[4..8], b"trak");
        assert_eq!(&trak[12..16], b"tkhd");
        let alt_group = u16::from_be_bytes([trak[62], trak[63]]);
        assert_eq!(
            alt_group, 0,
            "audio alternate_group must be 0 so all audio tracks stay active"
        );
    }
}
