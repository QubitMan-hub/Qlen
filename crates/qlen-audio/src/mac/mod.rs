pub mod coreaudio;

use crate::{
    AudioBackend, AudioCaptureStream, AudioDeviceInfo, AudioEncoder, AudioError, AudioResult,
    AudioSourceSpec,
};

/// Native macOS CoreAudio + ScreenCaptureKit audio backend.
#[derive(Debug, Default)]
pub struct MacAudioBackend;

impl AudioBackend for MacAudioBackend {
    fn name(&self) -> &'static str {
        "macos-coreaudio-sck"
    }

    fn list_devices(&self) -> AudioResult<Vec<AudioDeviceInfo>> {
        coreaudio::list_coreaudio_devices()
    }

    fn bluetooth_headset_warning(&self) -> Option<String> {
        let devs = coreaudio::list_coreaudio_devices().ok()?;
        let def_out = devs
            .iter()
            .find(|d| !d.is_input && d.is_default && d.is_bluetooth)?;
        let def_in = devs
            .iter()
            .find(|d| d.is_input && d.is_default && d.is_bluetooth)?;
        if def_out.name.eq_ignore_ascii_case(&def_in.name) {
            return Some(format!(
                "Playback and Microphone are both routed to Bluetooth headset '{}'. Set Microphone to None to keep Hi-Fi stereo.",
                def_out.name
            ));
        }
        None
    }

    fn start_capture(
        &self,
        _source: AudioSourceSpec,
        _xlr_auto_center: bool,
        _mic_gate_enabled: bool,
        _clean_mic_rnnoise: bool,
    ) -> AudioResult<Box<dyn AudioCaptureStream>> {
        Err(AudioError::InitFailed(
            "ScreenCaptureKit live audio stream requires macOS interactive Screen Recording permission".into(),
        ))
    }

    fn create_aac_encoder(
        &self,
        _track_id: u8,
        _track_name: &str,
        _sample_rate: u32,
        _bitrate_bps: u32,
    ) -> AudioResult<Box<dyn AudioEncoder>> {
        Err(AudioError::InitFailed(
            "AudioToolbox AAC encoder activates alongside live SCK audio session".into(),
        ))
    }
}
