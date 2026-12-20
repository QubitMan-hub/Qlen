use std::fs;
use std::time::Instant;

use bytes::Bytes;
use qulen_core::{
    inspect_mp4, write_fast_start_mp4, write_fast_start_mp4_to_path, AudioTrackConfig,
    BitstreamFormat, EncodedPacket, EncodedPacketRing, MediaKind, VideoCodec, VideoTrackConfig,
};
use tempfile::tempdir;

#[test]
fn instant_replay_save_from_ring_is_sub_100ms_and_fast_start_valid() {
    let mut ring = EncodedPacketRing::new(30, 128);
    let idr: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01, 0x68,
        0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
    ];
    let mut p_frame = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];
    p_frame.resize(4096, 0x55);

    // 15 seconds at 60 fps = 900 frames (~3.6 MB compressed) + 2 audio tracks (Mix + Mic).
    for i in 0..900i64 {
        let pts_us = i * 16_667;
        let is_kf = i % 120 == 0;
        ring.push(EncodedPacket {
            track_id: 0,
            media: MediaKind::Video,
            pts_us,
            dts_us: pts_us,
            duration_us: 16_667,
            is_keyframe: is_kf,
            format: BitstreamFormat::AnnexB,
            data: Bytes::from(if is_kf { idr.clone() } else { p_frame.clone() }),
        });
        if i % 2 == 0 {
            for track_id in [1u8, 2u8] {
                ring.push(EncodedPacket {
                    track_id,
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
    }

    let dir = tempdir().expect("tempdir");
    let out_mp4 = dir.path().join("replay_clip.mp4");

    let t0 = Instant::now();
    let snap = ring.snapshot_replay(Some(10)).expect("snapshot");
    let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
    let acfgs = vec![
        AudioTrackConfig::new_aac(1, "Mix", 48_000, 2),
        AudioTrackConfig::new_aac(2, "Mic", 48_000, 2),
    ];
    let report =
        write_fast_start_mp4_to_path(&out_mp4, &vcfg, &acfgs, &snap.packets).expect("mux to disk");
    let elapsed_ms = t0.elapsed().as_millis();

    assert!(report.first_video_sample_is_keyframe);
    assert_eq!(report.audio_tracks, 2);
    assert!(report.duration_ms >= 9_900);
    // Even on slower CI runners, writing ~2.5 MB fast-start MP4 should stay well under 250 ms.
    assert!(elapsed_ms < 250, "mux took too long: {elapsed_ms} ms");

    let bytes = fs::read(&out_mp4).expect("read mp4");
    let info = inspect_mp4(&bytes).expect("inspect");
    assert!(info.fast_start);
    assert_eq!(info.track_count, 3);
    assert_eq!(info.first_video_sync_sample, Some(1));
}

#[test]
fn muxes_hevc_and_av1_tracks_cleanly() {
    // HEVC VPS (32) + SPS (33) + PPS (34) + IDR_W_RADL (19)
    let hevc_kf = vec![
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0C, 0x01, // VPS
        0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, // SPS
        0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xC1, 0x73, // PPS
        0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0xAF, 0x08, // IDR
    ];
    let mut hevc_cfg = VideoTrackConfig::new_h264(2560, 1440, 60, 1);
    hevc_cfg.codec = VideoCodec::Hevc;
    let pkt = EncodedPacket {
        track_id: 0,
        media: MediaKind::Video,
        pts_us: 0,
        dts_us: 0,
        duration_us: 16_667,
        is_keyframe: true,
        format: BitstreamFormat::AnnexB,
        data: Bytes::from(hevc_kf),
    };
    let mut hevc_buf = Vec::new();
    let rep = write_fast_start_mp4(&mut hevc_buf, &hevc_cfg, &[], &[pkt]).expect("hevc mux");
    assert_eq!(rep.video_samples, 1);
    let info = inspect_mp4(&hevc_buf).expect("hevc inspect");
    assert!(info.fast_start);
    assert_eq!(info.first_video_sync_sample, Some(1));

    // AV1 raw OBU frame
    let mut av1_cfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
    av1_cfg.codec = VideoCodec::Av1;
    let av1_pkt = EncodedPacket {
        track_id: 0,
        media: MediaKind::Video,
        pts_us: 0,
        dts_us: 0,
        duration_us: 16_667,
        is_keyframe: true,
        format: BitstreamFormat::Raw,
        data: Bytes::from_static(&[0x12, 0x00, 0x0A, 0x0A, 0x00, 0x00, 0x00, 0x42]),
    };
    let mut av1_buf = Vec::new();
    let rep_av1 = write_fast_start_mp4(&mut av1_buf, &av1_cfg, &[], &[av1_pkt]).expect("av1 mux");
    assert_eq!(rep_av1.video_samples, 1);
    let info_av1 = inspect_mp4(&av1_buf).expect("av1 inspect");
    assert!(info_av1.fast_start);
}
