pub mod clock;
pub mod codec;
pub mod config;
pub mod error;
pub mod mp4;
pub mod packet;
pub mod ring;
pub mod state;

pub use clock::{FakeClock, MonotonicClock, SystemMonotonicClock};
pub use codec::{
    AudioCodec, AudioTrackConfig, ColorSpace, HdrMode, PixelFormat, VideoCodec, VideoTrackConfig,
};
pub use config::{
    atomic_write_bytes, atomic_write_json, load_or_init_config, save_config_atomic, AppConfig,
    AudioConfig, CaptureTargetConfig, ConfigLoadOutcome, HotkeyConfig, MicInputMode,
    CURRENT_CONFIG_VERSION,
};
pub use error::{CoreError, CoreResult};
pub use mp4::{
    inspect_mp4, split_annex_b_nals, write_fast_start_mp4, write_fast_start_mp4_to_path,
    Mp4Inspection, MuxReport,
};
pub use packet::{BitstreamFormat, EncodedPacket, MediaKind};
pub use ring::{EncodedPacketRing, ReplaySnapshot, RingStats};
pub use state::{ActiveSessionGuard, ActiveSessionRegistry, RecorderState, StateMachine};
