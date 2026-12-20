use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use bytes::Bytes;

use crate::error::{CoreError, CoreResult};
use crate::packet::{BitstreamFormat, EncodedPacket, MediaKind};

/// Snapshot of packets extracted from a replay ring, guaranteed to begin on a video IDR keyframe.
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    /// Packets with timestamps rebased so the initial video keyframe starts at `pts_us == 0`.
    pub packets: Vec<EncodedPacket>,
    /// Original PTS (microseconds) of the starting video keyframe before rebasing.
    pub origin_pts_us: i64,
    /// Actual PTS span covered by the video track in microseconds (Lesson #3: exact PTS duration).
    pub video_duration_us: u64,
    /// Total encoded payload bytes in the snapshot.
    pub total_bytes: usize,
}

/// Live diagnostics for any replay buffer implementation (in-RAM or bounded disk ring).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RingStats {
    pub packet_count: usize,
    pub byte_len: usize,
    pub keyframe_count: usize,
    pub duration_us: u64,
    pub evicted_packets: u64,
    pub evicted_bytes: u64,
}

/// Unified replay ring contract (Stage 1 #3: Hybrid RAM-default + optional bounded disk-ring).
pub trait ReplayBuffer: Send {
    fn push(&mut self, packet: EncodedPacket) -> CoreResult<()>;
    fn stats(&self) -> RingStats;
    fn snapshot_replay(&self, requested_duration_secs: Option<u32>) -> CoreResult<ReplaySnapshot>;
    fn drain_from_first_keyframe(&mut self) -> CoreResult<ReplaySnapshot>;
    fn clear(&mut self);
}

/// Default bounded in-RAM circular ring buffer of compressed video/audio packets.
///
/// Guarantees:
/// - **Zero SSD wear while buffering** (everything stays in bounded RAM).
/// - **Keyframe-exact boundaries (Lesson #1):** Every `snapshot_replay` begins on byte 0
///   of an encoder-tagged video IDR keyframe (`is_keyframe == true`).
/// - **Atomic tail snapshot + drain (Lesson #2):** `drain_from_first_keyframe` returns all
///   buffered packets atomically after encoder flush so trailing frames are never dropped.
#[derive(Debug)]
pub struct EncodedPacketRing {
    packets: VecDeque<EncodedPacket>,
    max_duration_us: u64,
    max_bytes: usize,
    current_bytes: usize,
    keyframe_count: usize,
    evicted_packets: u64,
    evicted_bytes: u64,
}

impl EncodedPacketRing {
    pub fn new(max_duration_secs: u32, max_ram_mb: u32) -> Self {
        let max_duration_us = u64::from(max_duration_secs.max(1)) * 1_000_000;
        let max_bytes = usize::try_from(max_ram_mb.max(1))
            .unwrap_or(160)
            .saturating_mul(1024 * 1024);
        Self::with_limits(max_duration_us, max_bytes)
    }

    pub fn with_limits(max_duration_us: u64, max_bytes: usize) -> Self {
        Self {
            packets: VecDeque::with_capacity(4096),
            max_duration_us: max_duration_us.max(1_000_000),
            max_bytes: max_bytes.max(64 * 1024),
            current_bytes: 0,
            keyframe_count: 0,
            evicted_packets: 0,
            evicted_bytes: 0,
        }
    }

    /// Appends an encoded packet and evicts oldest packets outside duration/byte limits.
    pub fn push(&mut self, packet: EncodedPacket) {
        let latest_pts = packet.pts_us;
        self.current_bytes = self.current_bytes.saturating_add(packet.byte_len());
        if packet.is_video_keyframe() {
            self.keyframe_count = self.keyframe_count.saturating_add(1);
        }
        self.packets.push_back(packet);
        self.evict_expired(latest_pts);
    }

    fn evict_expired(&mut self, latest_pts_us: i64) {
        let horizon_us = self.max_duration_us.saturating_add(5_000_000);

        while self.packets.len() > 1 {
            let over_bytes = self.current_bytes > self.max_bytes;
            let over_time = self.packets.front().is_some_and(|front| {
                let span = latest_pts_us.saturating_sub(front.pts_us);
                span > 0 && (span as u64) > horizon_us
            });

            if !over_bytes && !over_time {
                break;
            }

            if !over_bytes
                && self.keyframe_count <= 1
                && self
                    .packets
                    .front()
                    .is_some_and(EncodedPacket::is_video_keyframe)
            {
                break;
            }

            if let Some(removed) = self.packets.pop_front() {
                let len = removed.byte_len();
                self.current_bytes = self.current_bytes.saturating_sub(len);
                if removed.is_video_keyframe() {
                    self.keyframe_count = self.keyframe_count.saturating_sub(1);
                }
                self.evicted_packets = self.evicted_packets.saturating_add(1);
                self.evicted_bytes = self.evicted_bytes.saturating_add(len as u64);
            }
        }
    }

    pub fn stats(&self) -> RingStats {
        let duration_us = match (self.packets.front(), self.packets.back()) {
            (Some(first), Some(last)) => {
                let diff = last.pts_us.saturating_sub(first.pts_us);
                if diff > 0 {
                    diff as u64
                } else {
                    0
                }
            }
            _ => 0,
        };
        RingStats {
            packet_count: self.packets.len(),
            byte_len: self.current_bytes,
            keyframe_count: self.keyframe_count,
            duration_us,
            evicted_packets: self.evicted_packets,
            evicted_bytes: self.evicted_bytes,
        }
    }

    pub fn snapshot_replay(
        &self,
        requested_duration_secs: Option<u32>,
    ) -> CoreResult<ReplaySnapshot> {
        let latest_video_pts = self
            .packets
            .iter()
            .rev()
            .find(|p| p.media == MediaKind::Video)
            .map(|p| p.pts_us)
            .ok_or(CoreError::NoKeyframeInRing)?;

        let target_start_pts = match requested_duration_secs {
            Some(secs) => latest_video_pts.saturating_sub(i64::from(secs) * 1_000_000),
            None => i64::MIN,
        };

        let mut chosen_kf_idx: Option<usize> = None;
        let mut earliest_kf_idx: Option<usize> = None;

        for (idx, pkt) in self.packets.iter().enumerate() {
            if pkt.is_video_keyframe() {
                if earliest_kf_idx.is_none() {
                    earliest_kf_idx = Some(idx);
                }
                if pkt.pts_us <= target_start_pts {
                    chosen_kf_idx = Some(idx);
                }
            }
        }

        let start_idx = chosen_kf_idx
            .or(earliest_kf_idx)
            .ok_or(CoreError::NoKeyframeInRing)?;
        let origin_pts_us = self.packets[start_idx].pts_us;

        Ok(build_rebased_snapshot(
            self.packets.iter().skip(start_idx),
            origin_pts_us,
        ))
    }

    pub fn drain_from_first_keyframe(&mut self) -> CoreResult<ReplaySnapshot> {
        let snap = self.snapshot_replay(None)?;
        self.clear();
        Ok(snap)
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.current_bytes = 0;
        self.keyframe_count = 0;
    }
}

impl ReplayBuffer for EncodedPacketRing {
    fn push(&mut self, packet: EncodedPacket) -> CoreResult<()> {
        EncodedPacketRing::push(self, packet);
        Ok(())
    }

    fn stats(&self) -> RingStats {
        EncodedPacketRing::stats(self)
    }

    fn snapshot_replay(&self, requested_duration_secs: Option<u32>) -> CoreResult<ReplaySnapshot> {
        EncodedPacketRing::snapshot_replay(self, requested_duration_secs)
    }

    fn drain_from_first_keyframe(&mut self) -> CoreResult<ReplaySnapshot> {
        EncodedPacketRing::drain_from_first_keyframe(self)
    }

    fn clear(&mut self) {
        EncodedPacketRing::clear(self);
    }
}

/// Metadata for a single keyframe-aligned GOP segment file stored by `DiskReplayRing`.
#[derive(Debug)]
struct DiskGopSegment {
    path: PathBuf,
    start_pts_us: i64,
    end_pts_us: i64,
    packet_count: usize,
    byte_len: usize,
}

/// Optional bounded disk-backed circular GOP ring buffer (Stage 1 #3: for 8 GB RAM laptops or
/// 20+ minute rewind sessions). Stores completed GOPs as compact sequential files and keeps only
/// the current in-progress GOP in RAM; automatically evicts oldest segment files when over budget.
#[derive(Debug)]
pub struct DiskReplayRing {
    dir: PathBuf,
    max_duration_us: u64,
    max_bytes: usize,
    segments: VecDeque<DiskGopSegment>,
    active_gop: Vec<EncodedPacket>,
    active_bytes: usize,
    disk_bytes: usize,
    total_packets: usize,
    next_seg_id: u64,
    evicted_packets: u64,
    evicted_bytes: u64,
}

impl DiskReplayRing {
    pub fn new(
        dir: impl Into<PathBuf>,
        max_duration_secs: u32,
        max_disk_mb: u32,
    ) -> CoreResult<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let max_duration_us = u64::from(max_duration_secs.max(1)) * 1_000_000;
        let max_bytes = usize::try_from(max_disk_mb.max(1))
            .unwrap_or(4096)
            .saturating_mul(1024 * 1024);
        Self::with_limits(dir, max_duration_us, max_bytes)
    }

    pub fn with_limits(
        dir: impl Into<PathBuf>,
        max_duration_us: u64,
        max_bytes: usize,
    ) -> CoreResult<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            max_duration_us: max_duration_us.max(1_000_000),
            max_bytes: max_bytes.max(64 * 1024),
            segments: VecDeque::new(),
            active_gop: Vec::new(),
            active_bytes: 0,
            disk_bytes: 0,
            total_packets: 0,
            next_seg_id: 1,
            evicted_packets: 0,
            evicted_bytes: 0,
        })
    }

    fn flush_active_gop_to_disk(&mut self) -> CoreResult<()> {
        if self.active_gop.is_empty() {
            return Ok(());
        }
        let gop = std::mem::take(&mut self.active_gop);
        let gop_bytes = std::mem::take(&mut self.active_bytes);
        let start_pts_us = gop[0].pts_us;
        let end_pts_us = gop.last().map(|p| p.pts_us).unwrap_or(start_pts_us);
        let packet_count = gop.len();

        let seg_id = self.next_seg_id;
        self.next_seg_id = self.next_seg_id.saturating_add(1);
        let path = self.dir.join(format!("gop_{seg_id:08}.qseg"));

        write_gop_segment_file(&path, &gop)?;
        self.disk_bytes = self.disk_bytes.saturating_add(gop_bytes);
        self.segments.push_back(DiskGopSegment {
            path,
            start_pts_us,
            end_pts_us,
            packet_count,
            byte_len: gop_bytes,
        });
        self.evict_expired(end_pts_us);
        Ok(())
    }

    fn evict_expired(&mut self, latest_pts_us: i64) {
        let horizon_us = self.max_duration_us.saturating_add(5_000_000);
        while !self.segments.is_empty() {
            let total_bytes = self.disk_bytes.saturating_add(self.active_bytes);
            let over_bytes = total_bytes > self.max_bytes;
            let over_time = self.segments.front().is_some_and(|front| {
                let span = latest_pts_us.saturating_sub(front.start_pts_us);
                span > 0 && (span as u64) > horizon_us
            });
            if !over_bytes && !over_time {
                break;
            }
            if !over_bytes && self.segments.len() <= 1 && self.active_gop.is_empty() {
                break;
            }
            if let Some(seg) = self.segments.pop_front() {
                let _ = fs::remove_file(&seg.path);
                self.disk_bytes = self.disk_bytes.saturating_sub(seg.byte_len);
                self.total_packets = self.total_packets.saturating_sub(seg.packet_count);
                self.evicted_packets = self.evicted_packets.saturating_add(seg.packet_count as u64);
                self.evicted_bytes = self.evicted_bytes.saturating_add(seg.byte_len as u64);
            }
        }
    }
}

impl Drop for DiskReplayRing {
    fn drop(&mut self) {
        self.clear();
    }
}

impl ReplayBuffer for DiskReplayRing {
    fn push(&mut self, packet: EncodedPacket) -> CoreResult<()> {
        // Ignore leading non-keyframe packets until first video IDR arrives.
        if self.segments.is_empty() && self.active_gop.is_empty() && !packet.is_video_keyframe() {
            return Ok(());
        }
        if packet.is_video_keyframe() && !self.active_gop.is_empty() {
            self.flush_active_gop_to_disk()?;
        }
        self.active_bytes = self.active_bytes.saturating_add(packet.byte_len());
        self.total_packets = self.total_packets.saturating_add(1);
        let latest_pts = packet.pts_us;
        self.active_gop.push(packet);
        self.evict_expired(latest_pts);
        Ok(())
    }

    fn stats(&self) -> RingStats {
        let first_pts = self
            .segments
            .front()
            .map(|s| s.start_pts_us)
            .or_else(|| self.active_gop.first().map(|p| p.pts_us));
        let last_pts = self
            .active_gop
            .last()
            .map(|p| p.pts_us)
            .or_else(|| self.segments.back().map(|s| s.end_pts_us));
        let duration_us = match (first_pts, last_pts) {
            (Some(a), Some(b)) if b > a => (b - a) as u64,
            _ => 0,
        };
        let active_kf = usize::from(
            self.active_gop
                .first()
                .is_some_and(EncodedPacket::is_video_keyframe),
        );
        RingStats {
            packet_count: self.total_packets,
            byte_len: self.disk_bytes.saturating_add(self.active_bytes),
            keyframe_count: self.segments.len() + active_kf,
            duration_us,
            evicted_packets: self.evicted_packets,
            evicted_bytes: self.evicted_bytes,
        }
    }

    fn snapshot_replay(&self, requested_duration_secs: Option<u32>) -> CoreResult<ReplaySnapshot> {
        let latest_pts = self
            .active_gop
            .iter()
            .rev()
            .find(|p| p.media == MediaKind::Video)
            .map(|p| p.pts_us)
            .or_else(|| self.segments.back().map(|s| s.end_pts_us))
            .ok_or(CoreError::NoKeyframeInRing)?;

        let target_start_pts = match requested_duration_secs {
            Some(secs) => latest_pts.saturating_sub(i64::from(secs) * 1_000_000),
            None => i64::MIN,
        };

        // Pick the latest GOP segment whose start_pts_us <= target_start_pts.
        let mut chosen_seg: Option<usize> = None;
        for (idx, seg) in self.segments.iter().enumerate() {
            if seg.start_pts_us <= target_start_pts {
                chosen_seg = Some(idx);
            }
        }

        let mut all_packets = Vec::new();
        let start_seg = chosen_seg.unwrap_or(0);
        if !self.segments.is_empty() {
            // If active GOP itself already covers target_start_pts and we had no segment <= target?
            // No, if chosen_seg is None, earliest segment (0) is the best anchor.
            let active_starts_before_target = self
                .active_gop
                .first()
                .is_some_and(|p| p.is_video_keyframe() && p.pts_us <= target_start_pts);
            if !active_starts_before_target {
                for seg in self.segments.iter().skip(start_seg) {
                    read_gop_segment_file(&seg.path, &mut all_packets)?;
                }
            }
        }
        all_packets.extend(self.active_gop.iter().cloned());

        let first_kf = all_packets
            .iter()
            .position(EncodedPacket::is_video_keyframe)
            .ok_or(CoreError::NoKeyframeInRing)?;
        let origin_pts_us = all_packets[first_kf].pts_us;
        Ok(build_rebased_snapshot(
            all_packets.iter().skip(first_kf),
            origin_pts_us,
        ))
    }

    fn drain_from_first_keyframe(&mut self) -> CoreResult<ReplaySnapshot> {
        let snap = self.snapshot_replay(None)?;
        self.clear();
        Ok(snap)
    }

    fn clear(&mut self) {
        for seg in self.segments.drain(..) {
            let _ = fs::remove_file(&seg.path);
        }
        self.active_gop.clear();
        self.active_bytes = 0;
        self.disk_bytes = 0;
        self.total_packets = 0;
    }
}

fn write_gop_segment_file(path: &Path, packets: &[EncodedPacket]) -> CoreResult<()> {
    let f = File::create(path)?;
    let mut w = BufWriter::with_capacity(64 * 1024, f);
    w.write_all(b"QSG1")?;
    w.write_all(&(packets.len() as u32).to_le_bytes())?;
    for p in packets {
        w.write_all(&[
            p.track_id,
            match p.media {
                MediaKind::Video => 0,
                MediaKind::Audio => 1,
            },
            u8::from(p.is_keyframe),
            match p.format {
                BitstreamFormat::AnnexB => 0,
                BitstreamFormat::LengthPrefixed4 => 1,
                BitstreamFormat::Raw => 2,
            },
        ])?;
        w.write_all(&p.pts_us.to_le_bytes())?;
        w.write_all(&p.dts_us.to_le_bytes())?;
        w.write_all(&p.duration_us.to_le_bytes())?;
        w.write_all(&(p.data.len() as u32).to_le_bytes())?;
        w.write_all(&p.data)?;
    }
    w.flush()?;
    Ok(())
}

fn read_gop_segment_file(path: &Path, out: &mut Vec<EncodedPacket>) -> CoreResult<()> {
    let f = File::open(path)?;
    let mut r = BufReader::with_capacity(64 * 1024, f);
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr)?;
    if &hdr[..4] != b"QSG1" {
        return Err(CoreError::InvalidMedia(
            "invalid QSG1 disk ring segment".into(),
        ));
    }
    let count = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    let mut phdr = [0u8; 28];
    for _ in 0..count {
        r.read_exact(&mut phdr)?;
        let track_id = phdr[0];
        let media = if phdr[1] == 0 {
            MediaKind::Video
        } else {
            MediaKind::Audio
        };
        let is_keyframe = phdr[2] != 0;
        let format = match phdr[3] {
            0 => BitstreamFormat::AnnexB,
            1 => BitstreamFormat::LengthPrefixed4,
            _ => BitstreamFormat::Raw,
        };
        let pts_us = i64::from_le_bytes(phdr[4..12].try_into().unwrap_or([0; 8]));
        let dts_us = i64::from_le_bytes(phdr[12..20].try_into().unwrap_or([0; 8]));
        let duration_us = u32::from_le_bytes(phdr[20..24].try_into().unwrap_or([0; 4]));
        let data_len = u32::from_le_bytes(phdr[24..28].try_into().unwrap_or([0; 4])) as usize;
        let mut buf = vec![0u8; data_len];
        r.read_exact(&mut buf)?;
        out.push(EncodedPacket {
            track_id,
            media,
            pts_us,
            dts_us,
            duration_us,
            is_keyframe,
            format,
            data: Bytes::from(buf),
        });
    }
    Ok(())
}

fn build_rebased_snapshot<'a>(
    iter: impl Iterator<Item = &'a EncodedPacket>,
    origin_pts_us: i64,
) -> ReplaySnapshot {
    let mut packets = Vec::new();
    let mut total_bytes = 0usize;
    let mut max_video_end_us: u64 = 0;

    for pkt in iter {
        if pkt.pts_us < origin_pts_us {
            continue;
        }
        let rebased_pts = pkt.pts_us.saturating_sub(origin_pts_us);
        let rebased_dts = pkt.dts_us.saturating_sub(origin_pts_us);
        let mut cloned = pkt.clone();
        cloned.pts_us = rebased_pts;
        cloned.dts_us = rebased_dts;

        if cloned.media == MediaKind::Video {
            let end = (rebased_pts.max(0) as u64).saturating_add(u64::from(cloned.duration_us));
            if end > max_video_end_us {
                max_video_end_us = end;
            }
        }
        total_bytes = total_bytes.saturating_add(cloned.byte_len());
        packets.push(cloned);
    }

    ReplaySnapshot {
        packets,
        origin_pts_us,
        video_duration_us: max_video_end_us,
        total_bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_video(pts_ms: i64, is_keyframe: bool, size: usize) -> EncodedPacket {
        EncodedPacket {
            track_id: 0,
            media: MediaKind::Video,
            pts_us: pts_ms * 1_000,
            dts_us: pts_ms * 1_000,
            duration_us: 16_667,
            is_keyframe,
            format: BitstreamFormat::AnnexB,
            data: Bytes::from(vec![0xAB; size]),
        }
    }

    fn make_audio(pts_ms: i64, size: usize) -> EncodedPacket {
        EncodedPacket {
            track_id: 1,
            media: MediaKind::Audio,
            pts_us: pts_ms * 1_000,
            dts_us: pts_ms * 1_000,
            duration_us: 21_333,
            is_keyframe: true,
            format: BitstreamFormat::Raw,
            data: Bytes::from(vec![0xCD; size]),
        }
    }

    #[test]
    fn snapshot_always_starts_on_exact_video_keyframe_and_rebases_pts() {
        let mut ring = EncodedPacketRing::with_limits(30_000_000, 10 * 1024 * 1024);

        for i in 0..100 {
            let pts_ms = 50_000 + i * 100;
            let is_kf = i % 20 == 0;
            ring.push(make_video(pts_ms, is_kf, 1024));
            ring.push(make_audio(pts_ms, 256));
        }

        let snap = ring.snapshot_replay(Some(3)).expect("snapshot");
        assert_eq!(snap.origin_pts_us, 56_000_000);
        let first_video = snap
            .packets
            .iter()
            .find(|p| p.media == MediaKind::Video)
            .expect("first video");
        assert!(first_video.is_keyframe);
        assert_eq!(first_video.pts_us, 0);
        assert!(snap.packets.iter().all(|p| p.pts_us >= 0));
    }

    #[test]
    fn respects_ram_byte_cap_and_evicts_oldest() {
        let mut ring = EncodedPacketRing::with_limits(120_000_000, 100_000);
        for i in 0..50 {
            ring.push(make_video(i * 100, i % 5 == 0, 10_000));
        }
        let stats = ring.stats();
        assert!(stats.byte_len <= 100_000);
        assert!(stats.evicted_packets > 0);
        let snap = ring.snapshot_replay(None).expect("still has keyframe");
        assert!(snap.packets[0].is_video_keyframe());
    }

    #[test]
    fn returns_error_when_no_keyframe_present() {
        let mut ring = EncodedPacketRing::new(30, 16);
        ring.push(make_video(100, false, 512));
        ring.push(make_video(200, false, 512));
        assert!(matches!(
            ring.snapshot_replay(None),
            Err(CoreError::NoKeyframeInRing)
        ));
    }

    #[test]
    fn disk_replay_ring_plugs_into_same_trait_evicts_and_snapshots_keyframe_exact() {
        let dir = tempdir().expect("tempdir");
        let mut ring: Box<dyn ReplayBuffer> = Box::new(
            DiskReplayRing::with_limits(dir.path(), 30_000_000, 120_000).expect("disk ring"),
        );

        // Push 5 GOPs (10 packets each * 4000 bytes = 40 KB/GOP -> 200 KB total > 120 KB cap).
        for gop in 0..5i64 {
            for f in 0..10i64 {
                let pts_ms = (gop * 10 + f) * 100;
                ring.push(make_video(pts_ms, f == 0, 4_000))
                    .expect("push disk ring");
            }
        }

        let stats = ring.stats();
        assert!(stats.byte_len <= 120_000);
        assert!(stats.evicted_packets > 0);

        let snap = ring.snapshot_replay(Some(2)).expect("disk snapshot");
        assert!(snap.packets[0].is_video_keyframe());
        assert_eq!(snap.packets[0].pts_us, 0);
    }
}
