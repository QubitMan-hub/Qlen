pub mod clock;
pub mod codec;
pub mod config;
pub mod error;
pub mod fmp4;
pub mod mp4;
pub mod packet;
pub mod ring;
pub mod sidecar;
pub mod state;
pub mod updater;

pub use clock::{shared_monotonic_us, FakeClock, MonotonicClock, SystemMonotonicClock};
pub use codec::{
    AudioCodec, AudioTrackConfig, ColorSpace, HdrMode, PixelFormat, VideoCodec, VideoTrackConfig,
};
pub use config::{
    atomic_write_bytes, atomic_write_json, default_clips_dir, default_config_dir,
    default_config_path, default_local_data_dir, load_or_init_config, resolve_unix_config_dir,
    save_config_atomic, AppConfig, AudioConfig, CaptureTargetConfig, ConfigLoadOutcome,
    HotkeyConfig, MicInputMode, ReplayStorageMode, CURRENT_CONFIG_VERSION,
};
pub use error::{CoreError, CoreResult};
pub use fmp4::{repair_fmp4_in_place, Fmp4RepairReport, Fmp4Writer};
pub use mp4::{
    inspect_mp4, split_annex_b_nals, write_fast_start_mp4, write_fast_start_mp4_to_path,
    Mp4Inspection, MuxReport,
};
pub use packet::{BitstreamFormat, EncodedPacket, MediaKind};
pub use ring::{DiskReplayRing, EncodedPacketRing, ReplayBuffer, ReplaySnapshot, RingStats};
pub use sidecar::{
    sidecar_path_for_clip, CaptureModeKind, ClipSidecar, CursorSample, MarkerKind, TimelineMarker,
    CURRENT_SIDECAR_VERSION,
};
pub use state::{ActiveSessionGuard, ActiveSessionRegistry, RecorderState, StateMachine};
pub use updater::{
    atomic_swap_binary_with_rollback, can_in_place_swap_asset, check_github_release,
    cleanup_stale_old_binary, download_verify_and_apply_update, evaluate_release,
    expected_asset_name, is_newer_version, lookup_sha256_in_manifest, parse_semver,
    resolve_macos_dmg_staging_dir, resolve_update_swap_target, sha256_file_hex, sha256_hex,
    verify_sha256_file, AppliedUpdateReport, GitHubRelease, ReleaseAsset, Sha256,
    UpdateCheckReport, UpdateError, UpdateResult, DEFAULT_GITHUB_REPO, SHA256SUMS_ASSET_NAME,
};
