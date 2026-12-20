use std::collections::VecDeque;

use crate::error::{CoreError, CoreResult};
use crate::packet::{EncodedPacket, MediaKind};

/// Snapshot of packets extracted from the RAM ring, guaranteed to begin on a video IDR keyframe.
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

/// Live diagnostics for the bounded in-RAM packet ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RingStats {
    pub packet_count: usize,
    pub byte_len: usize,
    pub keyframe_count: usize,
    pub duration_us: u64,
    pub evicted_packets: u64,
    pub evicted_bytes: u64,
}

/// Bounded in-RAM circular ring buffer of compressed video/audio packets.
///
/// Guarantees:
/// - **Zero SSD wear while buffering** (everything stays in bounded RAM).
/// - **Keyframe-exact boundaries (Lesson #1):** Every `snapshot_replay` begins on byte 0
///   of an encoder-tagged video IDR keyframe (`is_keyframe == true`).
/// - **Atomic tail snapshot + drain (Lesson #2):** `drain_all` returns all buffered packets
///   atomically after encoder flush so trailing frames are never dropped on stop.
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
        // Keep one extra GOP margin above max_duration_us when byte budget allows so
        // snapshot_replay can always anchor on a keyframe covering the full requested window.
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

            // If evicting strictly for time (not hard RAM cap), stop if it would leave 0 keyframes.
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

    /// Returns current ring diagnostics.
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

    /// Extracts a non-destructive replay snapshot covering up to `requested_duration_secs`
    /// (or the entire buffered ring if `None`), anchored strictly on an IDR video keyframe.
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

        // Find the latest video keyframe at or before target_start_pts so we cover >= requested window.
        // If none exists at or before target_start_pts, fall back to the earliest keyframe in the ring.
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

    /// Atomically drains the entire ring (anchored on the first video keyframe) for session stop
    /// (Lesson #2: atomic tail snapshot + drain so final seconds are never lost).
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

fn build_rebased_snapshot<'a>(
    iter: impl Iterator<Item = &'a EncodedPacket>,
    origin_pts_us: i64,
) -> ReplaySnapshot {
    let mut packets = Vec::new();
    let mut total_bytes = 0usize;
    let mut max_video_end_us: u64 = 0;

    for pkt in iter {
        // Drop any stray audio packet that precedes the starting video IDR keyframe.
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
    use crate::packet::BitstreamFormat;
    use bytes::Bytes;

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

        // Push 10 seconds at 10 fps with keyframes every 2 seconds (0s, 2s, 4s, 6s, 8s).
        for i in 0..100 {
            let pts_ms = 50_000 + i * 100;
            let is_kf = i % 20 == 0;
            ring.push(make_video(pts_ms, is_kf, 1024));
            ring.push(make_audio(pts_ms, 256));
        }

        // Request last 3 seconds -> latest pts is 59_900 ms; target_start = 56_900 ms -> anchors on 56_000 ms KF!
        let snap = ring.snapshot_replay(Some(3)).expect("snapshot");
        assert_eq!(snap.origin_pts_us, 56_000_000);
        let first_video = snap
            .packets
            .iter()
            .find(|p| p.media == MediaKind::Video)
            .expect("first video");
        assert!(first_video.is_keyframe);
        assert_eq!(first_video.pts_us, 0);
        // No packet has negative PTS.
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
}
