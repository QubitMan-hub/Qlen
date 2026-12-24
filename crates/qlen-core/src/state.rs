use serde::{Deserialize, Serialize};

/// High-level lifecycle states of the Qlen recorder engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderState {
    /// Zero active capture/encode threads (0.00% CPU, <10 MB RAM).
    Idle,
    /// Instant Replay active: zero-copy GPU capture -> RAM ring (0 bytes disk I/O).
    Buffering,
    /// Active continuous session recording to disk (and optional replay ring).
    Recording,
    /// Recoverable error state (e.g., capture target lost).
    Error,
}
