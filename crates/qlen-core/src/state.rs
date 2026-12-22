use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult};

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
    /// Flushing replay ring snapshot to MP4 (<100 ms).
    SavingReplay,
    /// Draining encoder queue + atomic tail snapshot before closing session (Lesson #2).
    Stopping,
    /// Recoverable error state (e.g., capture target lost).
    Error,
}

/// Validates and tracks deterministic state transitions for the recorder engine.
#[derive(Debug)]
pub struct StateMachine {
    state: RecorderState,
}

impl StateMachine {
    pub fn new() -> Self {
        Self {
            state: RecorderState::Idle,
        }
    }

    pub fn state(&self) -> RecorderState {
        self.state
    }

    pub fn transition(&mut self, next: RecorderState) -> CoreResult<RecorderState> {
        let allowed = match (self.state, next) {
            (a, b) if a == b => true,
            (
                RecorderState::Idle,
                RecorderState::Buffering | RecorderState::Recording | RecorderState::Error,
            ) => true,
            (
                RecorderState::Buffering,
                RecorderState::SavingReplay
                | RecorderState::Recording
                | RecorderState::Stopping
                | RecorderState::Idle
                | RecorderState::Error,
            ) => true,
            (
                RecorderState::SavingReplay,
                RecorderState::Buffering | RecorderState::Recording | RecorderState::Error,
            ) => true,
            (RecorderState::Recording, RecorderState::Stopping | RecorderState::Error) => true,
            (
                RecorderState::Stopping,
                RecorderState::Idle | RecorderState::Buffering | RecorderState::Error,
            ) => true,
            (
                RecorderState::Error,
                RecorderState::Idle | RecorderState::Buffering | RecorderState::Recording,
            ) => true,
            _ => false,
        };

        if !allowed {
            return Err(CoreError::InvalidStateTransition {
                from: self.state,
                to: next,
            });
        }
        let prev = self.state;
        self.state = next;
        Ok(prev)
    }
}

impl Default for StateMachine {
    fn default() -> Self {
        Self::new()
    }
}

/// Tracks active recording directories so startup crash-recovery never touches a live session
/// (ZergVOD Lesson #4).
#[derive(Debug, Default)]
pub struct ActiveSessionRegistry {
    /// One entry per session: the last one may still be closing its file when the next starts.
    active_dirs: Mutex<Vec<PathBuf>>,
}

impl ActiveSessionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, dir: impl Into<PathBuf>) -> ActiveSessionGuard<'_> {
        let path = dir.into();
        self.active_dirs.lock().push(path.clone());
        ActiveSessionGuard {
            registry: self,
            path,
        }
    }

    pub fn is_active(&self, dir: &Path) -> bool {
        self.active_dirs.lock().iter().any(|d| d == dir)
    }

    pub fn active_count(&self) -> usize {
        self.active_dirs.lock().len()
    }
}

/// RAII guard that automatically unregisters an active session directory on drop.
#[derive(Debug)]
pub struct ActiveSessionGuard<'a> {
    registry: &'a ActiveSessionRegistry,
    path: PathBuf,
}

impl Drop for ActiveSessionGuard<'_> {
    fn drop(&mut self) {
        let mut dirs = self.registry.active_dirs.lock();
        if let Some(at) = dirs.iter().position(|d| *d == self.path) {
            dirs.swap_remove(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_state_transitions() {
        let mut sm = StateMachine::new();
        assert_eq!(sm.state(), RecorderState::Idle);
        sm.transition(RecorderState::Buffering)
            .expect("idle->buffering");
        sm.transition(RecorderState::SavingReplay)
            .expect("buffering->saving");
        sm.transition(RecorderState::Buffering)
            .expect("saving->buffering");
        assert!(sm.transition(RecorderState::Idle).is_ok());
        assert!(sm.transition(RecorderState::SavingReplay).is_err());
    }

    #[test]
    fn active_session_guard_unregisters_on_drop() {
        let reg = ActiveSessionRegistry::new();
        let dir = PathBuf::from("session_001");
        {
            let _guard = reg.register(dir.clone());
            assert!(reg.is_active(&dir));
            assert_eq!(reg.active_count(), 1);
        }
        assert!(!reg.is_active(&dir));
        assert_eq!(reg.active_count(), 0);
    }
}
