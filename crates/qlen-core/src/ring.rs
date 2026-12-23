use std::collections::VecDeque;

use crate::error::{CoreError, CoreResult};
use crate::packet::{EncodedPacket, MediaKind};

/// Snapshot of packets extracted from a replay ring, guaranteed to begin on a video IDR keyframe.
#[derive(Debug, Clone)]
pub struct ReplaySnapshot {
    /// Packets with timestamps rebased so the initial video keyframe starts at `pts_us == 0`.
    pub packets: Vec<EncodedPacket>,
    /// Original PTS (microseconds) of the starting video keyframe before rebasing.
    pub origin_pts_us: i64,
    /// Actual PTS span covered by the video track in microseconds (exact PTS duration).
    pub video_duration_us: u64,
    /// Total encoded payload bytes in the snapshot.
    pub total_bytes: usize,
}

/// Live diagnostics of the replay ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RingStats {
    pub packet_count: usize,
    pub byte_len: usize,
    pub keyframe_count: usize,
    pub duration_us: u64,
    pub evicted_packets: u64,
    pub evicted_bytes: u64,
}

/// Default bounded in-RAM circular ring buffer of compressed video/audio packets.
///
/// Guarantees:
/// - **Zero SSD wear while buffering** (everything stays in bounded RAM).
/// - **Keyframe-exact boundaries:** Every `snapshot_replay` begins on byte 0
///   of an encoder-tagged video IDR keyframe (`is_keyframe == true`).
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

        // The memory limit drops the oldest packets first. That can be the sound of a keyframe that
        // is still there, so a clip starts where every audio track has its sound.
        let mut tracks_seen = [false; 256];
        let sound_from = self
            .packets
            .iter()
            .filter(|p| p.media == MediaKind::Audio)
            .filter(|p| !std::mem::replace(&mut tracks_seen[usize::from(p.track_id)], true))
            .map(|p| p.pts_us)
            .max()
            .unwrap_or(i64::MIN);

        let keyframes = || self.packets.iter().filter(|p| p.is_video_keyframe());
        let with_sound = || keyframes().filter(|p| p.pts_us.saturating_add(21_333) >= sound_from);
        let origin_pts_us = with_sound()
            .take_while(|p| p.pts_us <= target_start_pts)
            .last()
            .or_else(|| with_sound().next())
            .or_else(|| keyframes().next())
            .ok_or(CoreError::NoKeyframeInRing)?
            .pts_us;

        // Not only what is stored after the keyframe: the encoder returns a picture later than the
        // sound of the same moment.
        Ok(build_rebased_snapshot(&self.packets, origin_pts_us))
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.current_bytes = 0;
        self.keyframe_count = 0;
    }
}

fn build_rebased_snapshot(
    buffered: &VecDeque<EncodedPacket>,
    origin_pts_us: i64,
) -> ReplaySnapshot {
    let mut packets = Vec::new();
    let mut total_bytes = 0usize;
    let mut max_video_end_us: u64 = 0;

    for pkt in buffered {
        if !pkt.plays_after(origin_pts_us) {
            continue;
        }
        let rebased_pts = pkt.pts_us.saturating_sub(origin_pts_us).max(0);
        let rebased_dts = pkt.dts_us.saturating_sub(origin_pts_us).max(0);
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
    fn a_clip_keeps_the_sound_that_was_stored_before_its_keyframe() {
        // The encoder is 60 ms late, the sound is not.
        let mut ring = EncodedPacketRing::with_limits(10_000_000, 1024 * 1024);
        for pts_ms in [0, 21, 43, 64, 85, 107] {
            ring.push(make_audio(pts_ms, 16));
        }
        ring.push(make_video(50, true, 16));
        ring.push(make_video(67, false, 16));
        let sound: Vec<i64> = ring
            .snapshot_replay(None)
            .expect("snapshot")
            .packets
            .iter()
            .filter(|p| p.media == MediaKind::Audio)
            .map(|p| p.pts_us)
            .collect();
        assert_eq!(sound, [0, 14_000, 35_000, 57_000]);
    }

    #[test]
    fn a_clip_never_starts_where_the_memory_limit_already_dropped_the_sound() {
        let mut ring = EncodedPacketRing::with_limits(10_000_000, 64 * 1024);
        for start_ms in [0, 1_000] {
            for pts_ms in [0, 21, 43, 64, 85, 107] {
                ring.push(make_audio(start_ms + pts_ms, 1_000));
            }
            ring.push(make_video(start_ms + 50, true, 24_000));
            ring.push(make_video(start_ms + 67, false, 5_000));
        }
        let stats = ring.stats();
        assert_eq!((stats.keyframe_count, stats.evicted_packets), (2, 5));
        let snap = ring.snapshot_replay(None).expect("snapshot");
        assert_eq!(snap.origin_pts_us, 1_050_000);
        let sound = snap.packets.iter().find(|p| p.media == MediaKind::Audio);
        assert_eq!(sound.expect("sound").pts_us, 0);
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
}
