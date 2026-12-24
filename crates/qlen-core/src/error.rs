use thiserror::Error;

/// Core errors returned by platform-agnostic Qlen engine components.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("config serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("replay buffer has no video keyframe available to save")]
    NoKeyframeInRing,

    #[error("MP4 muxer error: {0}")]
    Mux(String),
}

pub type CoreResult<T> = Result<T, CoreError>;
