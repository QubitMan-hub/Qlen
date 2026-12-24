use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use bytes::Bytes;

use crate::codec::{AudioCodec, AudioTrackConfig, VideoCodec, VideoTrackConfig};
use crate::error::{CoreError, CoreResult};
use crate::mp4::{
    build_audio_sample_entry, build_video_sample_entry, fill_av1_config, video_sample_nals,
    video_sample_ticks, write_samples, SampleData,
};
use crate::packet::{EncodedPacket, MediaKind};

const TIMESCALE: u32 = 90_000;
const MAX_MOOV_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MOOF_BYTES: u64 = 16 * 1024 * 1024;
/// Entries in the index of a recording. In a longer one, each entry covers several fragments.
const INDEX_ENTRIES: usize = 5_000;
/// Room kept free for the index: an empty box that fills the rest, its fixed part, and the entries.
const INDEX_ROOM: usize = 8 + 40 + 12 * INDEX_ENTRIES;

/// Summary of an in-place fMP4 crash recovery repair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fmp4RepairReport {
    pub was_modified: bool,
    pub original_size: u64,
    pub repaired_size: u64,
    pub truncated_bytes: u64,
    pub valid_fragments: u32,
    pub duration_ms: u64,
}

type AudioFragment = (u32, u64, Vec<(Bytes, u32)>);

struct Fmp4AudioState {
    config: AudioTrackConfig,
    mp4_track_id: u32,
    base_decode_time_ticks: u64,
    pending: Vec<EncodedPacket>,
}

/// Size and length of one `moof` + `mdat` pair.
struct Fragment {
    bytes: u64,
    ticks: u64,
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
    index_at: u64,
    fragments: Vec<Fragment>,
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
            index_at: 0,
            fragments: Vec::new(),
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
                    // The encoder returns a picture later than the sound of the same moment.
                    for track in self.audio_tracks.values_mut() {
                        track.pending.retain(|p| p.plays_after(packet.pts_us));
                    }
                }

                // Flush completed GOP whenever a new IDR keyframe arrives.
                if packet.is_keyframe && !self.pending_gop.is_empty() {
                    self.flush_pending_gop(Some(packet.dts_us))?;
                }
                self.pending_gop.push(packet);
                Ok(())
            }
            MediaKind::Audio => {
                if self
                    .first_pts_us
                    .is_some_and(|start| !packet.plays_after(start))
                {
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
    /// The last picture lasts until `next_dts_us`, when the next one is known.
    pub fn flush_pending_gop(&mut self, next_dts_us: Option<i64>) -> CoreResult<()> {
        if self.pending_gop.is_empty() {
            return Ok(());
        }

        let packets = std::mem::take(&mut self.pending_gop);
        let mut video: Vec<(SampleData, u32, bool)> = Vec::with_capacity(packets.len());

        for (idx, pkt) in packets.iter().enumerate() {
            let cfg = &mut self.video_cfg;
            let data = video_sample_nals(pkt, cfg.codec, &mut cfg.sps, &mut cfg.pps, &mut cfg.vps);
            if data.len() == 0 {
                continue;
            }
            let next = packets.get(idx + 1).map(|p| p.dts_us).or(next_dts_us);
            let dur_ticks = video_sample_ticks(pkt, next, self.default_sample_ticks);
            video.push((data, dur_ticks, pkt.is_keyframe));
        }

        if video.is_empty() {
            return Ok(());
        }

        let mut header = Vec::new();
        let mut index_at = self.index_at;
        if !self.header_written {
            if let SampleData::Ready(first) = video[0].0 {
                fill_av1_config(&mut self.video_cfg, first);
            }
            let audio_cfgs: Vec<(u32, &AudioTrackConfig)> = self
                .audio_tracks
                .values()
                .map(|t| (t.mp4_track_id, &t.config))
                .collect();
            header = build_fmp4_ftyp(self.video_cfg.codec);
            header.extend(build_fmp4_init_moov(&self.video_cfg, &audio_cfgs));
            index_at = header.len() as u64;
            header.extend(wrap_box(b"free", &[0; INDEX_ROOM - 8]));
        }

        let seq = self.sequence_number;
        let video_base_dts = self.base_decode_time_ticks;
        let frag_ticks: u64 = video.iter().map(|(_, d, _)| u64::from(*d)).sum();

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
                samples.push((pkt.data, dur_ticks));
            }
            if !samples.is_empty() {
                audio_tick_deltas.push((tid, track_frag_ticks));
                audio_frags.push((track.mp4_track_id, base_dts, samples));
            }
        }

        let moof = build_moof_multitrack(seq, video_base_dts, &video, &audio_frags);

        let video_payload_len: usize = video.iter().map(|(d, _, _)| d.len()).sum();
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
        let write_res: CoreResult<()> = (|| {
            let mut file = BufWriter::with_capacity(256 * 1024, &mut self.file);
            file.write_all(&header)?;
            file.write_all(&moof)?;
            file.write_all(&mdat_size.to_be_bytes())?;
            file.write_all(b"mdat")?;
            write_samples(video.iter().map(|(data, _, _)| data), &mut file)?;
            for (_, _, samples) in &audio_frags {
                for (data, _) in samples {
                    file.write_all(data)?;
                }
            }
            file.flush()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = self.file.set_len(pre_frag_pos);
            let _ = self.file.seek(SeekFrom::Start(pre_frag_pos));
            return Err(err);
        }

        // Commit fragment counters only after the full fragment is safely on disk.
        self.header_written = true;
        self.index_at = index_at;
        self.fragments.push(Fragment {
            bytes: moof.len() as u64 + u64::from(mdat_size),
            ticks: frag_ticks,
        });
        self.sequence_number = self.sequence_number.saturating_add(1);
        self.base_decode_time_ticks = self.base_decode_time_ticks.saturating_add(frag_ticks);
        self.total_samples = self.total_samples.saturating_add(video.len() as u32);
        for (tid, delta) in audio_tick_deltas {
            if let Some(track) = self.audio_tracks.get_mut(&tid) {
                track.base_decode_time_ticks = track.base_decode_time_ticks.saturating_add(delta);
            }
        }
        Ok(())
    }

    /// Flushes remaining packets, writes the index, patches exact duration in `mvhd` and `mehd` in
    /// place, and syncs. The duration comes last: it is what marks a recording as finished.
    pub fn finalize(mut self) -> CoreResult<u64> {
        self.flush_pending_gop(None)?;
        let total_ticks = self.base_decode_time_ticks;
        write_index(&mut self.file, self.index_at, &self.fragments)?;
        patch_fmp4_header_durations(&mut self.file, total_ticks)?;
        self.file.sync_all()?;
        Ok((total_ticks * 1_000) / u64::from(TIMESCALE))
    }
}

/// Puts a `sidx` box, which says where every fragment starts, at the end of the empty box at `at`.
/// Without it a player visits each fragment before it shows a picture: 16 s for one hour.
/// It must touch the first fragment, or FFmpeg and browsers do not trust it.
fn write_index(file: &mut File, at: u64, fragments: &[Fragment]) -> CoreResult<()> {
    let per_entry = fragments.len().div_ceil(INDEX_ENTRIES).max(1);
    let mut entries = Vec::with_capacity(INDEX_ROOM);
    for group in fragments.chunks(per_entry) {
        let bytes = i32::try_from(group.iter().map(|f| f.bytes).sum::<u64>());
        let ticks = u32::try_from(group.iter().map(|f| f.ticks).sum::<u64>());
        let (Ok(bytes), Ok(ticks)) = (bytes, ticks) else {
            return Ok(()); // Does not fit in an entry. The file plays without an index too.
        };
        entries.extend_from_slice(&bytes.to_be_bytes());
        entries.extend_from_slice(&ticks.to_be_bytes());
        entries.extend_from_slice(&0x9000_0000u32.to_be_bytes()); // starts with a keyframe
    }
    if entries.is_empty() {
        return Ok(());
    }

    let rest = INDEX_ROOM - 40 - entries.len();
    let mut p = Vec::with_capacity(INDEX_ROOM);
    p.extend_from_slice(&1u32.to_be_bytes()); // video track
    p.extend_from_slice(&TIMESCALE.to_be_bytes());
    p.extend_from_slice(&0u64.to_be_bytes()); // time of the first picture
    p.extend_from_slice(&0u64.to_be_bytes()); // the first fragment follows directly
    p.extend_from_slice(&((entries.len() / 12) as u32).to_be_bytes());
    p.extend_from_slice(&entries);

    // The index counts once the empty box ends before it. A power cut at any point leaves a file
    // that plays and can be repaired.
    file.seek(SeekFrom::Start(at + rest as u64))?;
    file.write_all(&wrap_full_box(b"sidx", 1, 0, &p))?;
    file.sync_all()?;
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&(rest as u32).to_be_bytes())?;
    Ok(())
}

/// Scans an unfinalized or crash-interrupted fragmented `.mp4` (fMP4) **in place** without copying
/// or re-encoding payload bytes:
/// - **Safety guard:** Verifies that `moov` actually contains an `mvex` box before modifying
///   anything. Normal finalized Fast-Start MP4s (`ftyp` + `moov` + `mdat` with no `mvex`) are
///   returned immediately with `was_modified: false` and NEVER truncated!
/// - Validates `ftyp` + `moov[mvex]` and every complete `moof` + `mdat` fragment pair (including
///   checking `mdat` payload length against declared `trun` sample byte sizes).
/// - Caps `moov` / `moof` allocations so corrupted box sizes cannot OOM.
/// - Truncates any half-written/corrupt trailing fragment cleanly, patches `mvhd` + `mehd`, and
///   writes the index.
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
    let mut pending_moof: Option<(u64, MoofSummary)> = None;
    let mut index_at: Option<u64> = None;
    let mut fragments: Vec<Fragment> = Vec::new();
    let mut valid_fragments: u32 = 0;
    let mut total_video_ticks: u64 = 0;
    let mut moov = Vec::new();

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
                moov = moov_payload;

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
                pending_moof = Some((pos, inspect_moof(&moof_payload)));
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
                if let Some((moof_at, summary)) = pending_moof.take() {
                    let mdat_payload_bytes = box_size - header_len;
                    if mdat_payload_bytes < summary.total_sample_bytes {
                        // Declared samples do not fit inside mdat -> corrupt/truncated fragment.
                        break;
                    }
                    total_video_ticks =
                        total_video_ticks.saturating_add(summary.video_duration_ticks);
                    valid_fragments = valid_fragments.saturating_add(1);
                    last_valid_end = pos + box_size;
                    fragments.push(Fragment {
                        bytes: last_valid_end - moof_at,
                        ticks: summary.video_duration_ticks,
                    });
                } else {
                    // Orphan mdat without preceding moof in an fMP4 -> stop before it.
                    break;
                }
            }
            // The index is written after everything else is safe on the disk, and the duration after
            // the index. Reading every fragment of every recording would slow down each start.
            b"sidx" if fragments.is_empty() && non_frag_duration_ms > 0 => {
                return Ok(Fmp4RepairReport {
                    was_modified: false,
                    original_size,
                    repaired_size: original_size,
                    truncated_bytes: 0,
                    valid_fragments: 0,
                    duration_ms: non_frag_duration_ms,
                });
            }
            b"free" | b"skip" | b"mfra" | b"sidx" => {
                if pending_moof.is_none() {
                    last_valid_end = pos + box_size;
                }
                if &fourcc == b"free" && box_size == INDEX_ROOM as u64 && fragments.is_empty() {
                    index_at = Some(pos);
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

    // Only open read-write once we have verified this is a fragmented MP4 (`moov` -> `mvex`) that
    // was not finished.
    drop(file);
    let truncated_bytes = original_size.saturating_sub(last_valid_end);
    let mut was_modified = truncated_bytes > 0;
    patch_moov_durations_in_buf(&mut moov, total_video_ticks, &mut was_modified);
    if was_modified {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        file.set_len(last_valid_end)?;
        if let Some(at) = index_at {
            write_index(&mut file, at, &fragments)?;
        }
        patch_fmp4_header_durations(&mut file, total_video_ticks)?;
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

            // A corrupt count must not loop billions of times.
            for _ in 0..sample_count.min(payload.len()) {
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

    let entry = build_video_sample_entry(cfg);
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

fn build_moof_multitrack(
    seq: u32,
    video_base_dts: u64,
    video_samples: &[(SampleData, u32, bool)],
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
        |mp4_tid: u32, base_dts: u64, samples: &[(Bytes, u32)], data_offset: i32| {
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
    use crate::packet::BitstreamFormat;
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
            writer.flush_pending_gop(None).expect("flush 3rd gop");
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

        assert_eq!(index_entries(&path), 3);

        // Now it is finished, and the next start does not even open it for writing.
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        let writable = perms.clone();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).expect("set readonly");
        let again = repair_fmp4_in_place(&path);
        std::fs::set_permissions(&path, writable).expect("set writable");
        let again = again.expect("a finished file needs no repair");
        assert!(!again.was_modified);
        assert_eq!(again.duration_ms, report.duration_ms);
    }

    /// Follows the index of a recording through the whole file and returns its number of entries.
    fn index_entries(path: &Path) -> usize {
        let file = std::fs::read(path).expect("read");
        let word = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().expect("4 bytes"));
        let mut at = 0;
        while &file[at + 4..at + 8] != b"sidx" {
            at += word(at) as usize;
        }
        let entries = at + 40..at + word(at) as usize;
        let (mut fragment, mut ticks) = (entries.end, 0);
        for entry in entries.clone().step_by(12) {
            assert_eq!(&file[fragment + 4..fragment + 8], b"moof");
            fragment += word(entry) as usize;
            ticks += u64::from(word(entry + 4));
        }
        assert_eq!(fragment, file.len());
        let info = inspect_mp4(&file).expect("inspect");
        assert_eq!(ticks * 1_000 / u64::from(TIMESCALE), info.movie_duration_ms);
        let count = entries.len() / 12;
        assert_eq!(word(at + 36) as usize, count);
        count
    }

    #[test]
    fn a_finished_recording_has_an_index_however_long_it_is() {
        let dir = tempdir().expect("tempdir");
        for (fragments, entries) in [
            (1, 1),
            (INDEX_ENTRIES, INDEX_ENTRIES),
            (INDEX_ENTRIES + 1, INDEX_ENTRIES / 2 + 1),
        ] {
            let path = dir.path().join(format!("{fragments}.mp4"));
            let mut vcfg = VideoTrackConfig::new_h264(64, 64, 60, 1);
            vcfg.sps = vec![vec![0x67, 0x64, 0x00, 0x29, 0xAC]];
            vcfg.pps = vec![vec![0x68, 0xEE, 0x3C, 0xB0]];
            let mut writer = Fmp4Writer::create(&path, vcfg).expect("writer");
            for i in 0..fragments as i64 {
                writer
                    .push_packet(EncodedPacket {
                        track_id: 0,
                        media: MediaKind::Video,
                        pts_us: i * 1_000_000 / 60,
                        dts_us: i * 1_000_000 / 60,
                        duration_us: 16_666,
                        is_keyframe: true,
                        format: BitstreamFormat::AnnexB,
                        data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88, 0x84]),
                    })
                    .expect("picture");
            }
            writer.finalize().expect("finalize");
            assert_eq!(index_entries(&path), entries);
        }
    }

    #[test]
    fn sound_that_arrives_before_the_first_picture_is_kept() {
        let dir = tempdir().expect("tempdir");
        let mut writer = Fmp4Writer::create_with_audio(
            &dir.path().join("late_video.mp4"),
            VideoTrackConfig::new_h264(1920, 1080, 60, 1),
            vec![AudioTrackConfig::new_aac(1, "System Audio", 48_000, 2)],
        )
        .expect("writer");
        let packet = |media, pts_us| EncodedPacket {
            track_id: u8::from(media == MediaKind::Audio),
            media,
            pts_us,
            dts_us: pts_us,
            duration_us: 21_333,
            is_keyframe: true,
            format: BitstreamFormat::Raw,
            data: Bytes::from_static(&[1, 2, 3, 4]),
        };
        // The encoder is 60 ms late, the sound is not.
        for i in 0..6 {
            writer
                .push_packet(packet(MediaKind::Audio, i * 21_333))
                .expect("sound");
        }
        writer
            .push_packet(packet(MediaKind::Video, 50_000))
            .expect("picture");
        let kept = &writer.audio_tracks[&1].pending;
        assert_eq!(kept.len(), 4);
        assert_eq!(kept[0].pts_us, 42_666);
    }

    #[test]
    fn a_skip_right_before_a_keyframe_keeps_picture_and_sound_together() {
        let dir = tempdir().expect("tempdir");
        let mut vcfg = VideoTrackConfig::new_h264(64, 64, 60, 1);
        vcfg.sps = vec![vec![0x67, 0x64, 0x00, 0x29, 0xAC]];
        vcfg.pps = vec![vec![0x68, 0xEE, 0x3C, 0xB0]];
        let mut writer =
            Fmp4Writer::create_with_audio(&dir.path().join("skip.mp4"), vcfg, Vec::new())
                .expect("writer");
        // Three groups of 30 pictures. The last 5 of the first group are missing.
        for i in (0..90i64).filter(|i| !(25..30).contains(i)) {
            let nal = if i % 30 == 0 { 0x65 } else { 0x41 };
            writer
                .push_packet(EncodedPacket {
                    track_id: 0,
                    media: MediaKind::Video,
                    pts_us: i * 1_000_000 / 60,
                    dts_us: i * 1_000_000 / 60,
                    duration_us: 16_666,
                    is_keyframe: i % 30 == 0,
                    format: BitstreamFormat::AnnexB,
                    data: Bytes::from(vec![0, 0, 0, 1, nal, 0x88, 0x84]),
                })
                .expect("picture");
        }
        let ms = writer.finalize().expect("finalize");
        assert!((1_499..=1_501).contains(&ms), "{ms} ms");
    }

    #[test]
    fn uneven_frame_times_keep_their_length_in_both_writers() {
        let dir = tempdir().expect("tempdir");
        // Gaps of 10 and 24 ms at "60 fps", and a frame rate that does not divide the clock.
        let uneven: Vec<i64> = (0..100).map(|i| i * 17_000 - i % 2 * 7_000).collect();
        let odd_rate: Vec<i64> = (0..1_650).map(|i| i * 1_000_000 / 165).collect();
        for (fps, times, want_ms) in [(60, uneven, 1_700), (165, odd_rate, 10_000)] {
            let mut vcfg = VideoTrackConfig::new_h264(64, 64, fps, 1);
            vcfg.sps = vec![vec![0x67, 0x64, 0x00, 0x29, 0xAC]];
            vcfg.pps = vec![vec![0x68, 0xEE, 0x3C, 0xB0]];
            let packets: Vec<EncodedPacket> = (0..times.len())
                .map(|i| EncodedPacket {
                    track_id: 0,
                    media: MediaKind::Video,
                    pts_us: times[i],
                    dts_us: times[i],
                    duration_us: 1_000_000 / fps,
                    is_keyframe: i % 30 == 0,
                    format: BitstreamFormat::AnnexB,
                    data: Bytes::from(vec![0, 0, 0, 1, if i % 30 == 0 { 0x65 } else { 0x41 }, 8]),
                })
                .collect();
            let clip = dir.path().join("clip.mp4");
            let report = write_fast_start_mp4_to_path(&clip, &vcfg, &[], &packets).expect("clip");
            let mut writer = Fmp4Writer::create(&dir.path().join("rec.mp4"), vcfg).expect("rec");
            for packet in packets {
                writer.push_packet(packet).expect("picture");
            }
            for ms in [report.duration_ms, writer.finalize().expect("finalize")] {
                assert!(
                    ms.abs_diff(want_ms) <= 8,
                    "{fps} fps: {ms} ms, not {want_ms}"
                );
            }
        }
    }

    #[test]
    fn a_corrupt_sample_count_does_not_hang_the_repair() {
        let mut trun = vec![0u8; 8];
        trun[4..8].copy_from_slice(&u32::MAX.to_be_bytes());
        let started = std::time::Instant::now();
        inspect_traf(&wrap_box(b"trun", &trun));
        assert!(started.elapsed().as_millis() < 500);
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
