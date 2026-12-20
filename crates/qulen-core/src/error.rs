use thiserror::Error;

/// Core errors returned by platform-agnostic Qulen engine components.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("config serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("invalid state transition from {from:?} to {to:?}")]
    InvalidStateTransition {
        from: crate::state::RecorderState,
        to: crate::state::RecorderState,
    },

    #[error("replay buffer has no video keyframe available to save")]
    NoKeyframeInRing,

    #[error("invalid media packet or codec configuration: {0}")]
    InvalidMedia(String),

    #[error("MP4 muxer error: {0}")]
    Mux(String),
}

pub type CoreResult<T> = Result<T, CoreError>;
