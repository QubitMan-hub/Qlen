pub mod aac;
pub mod devices;
pub mod wasapi;

use crate::{
    AudioBackend, AudioCaptureStream, AudioDeviceInfo, AudioEncoder, AudioResult, AudioSourceSpec,
};
use wasapi::CaptureDspOptions;

/// Production Windows WASAPI + Media Foundation AAC audio backend.
#[derive(Debug, Default)]
pub struct WinAudioBackend;

impl AudioBackend for WinAudioBackend {
    fn name(&self) -> &'static str {
        "windows-wasapi-mf"
    }

    fn list_devices(&self) -> AudioResult<Vec<AudioDeviceInfo>> {
        devices::list_wasapi_devices()
    }

    fn bluetooth_headset_warning(&self) -> Option<String> {
        let devs = devices::list_wasapi_devices().ok()?;
        devices::detect_same_bluetooth_headset(&devs)
    }

    fn start_capture(
        &self,
        source: AudioSourceSpec,
        xlr_auto_center: bool,
        mic_gate_enabled: bool,
        clean_mic_rnnoise: bool,
    ) -> AudioResult<Box<dyn AudioCaptureStream>> {
        let stream = wasapi::WasapiCaptureStream::start(
            source,
            CaptureDspOptions {
                xlr_auto_center,
                mic_gate_enabled,
                clean_mic_rnnoise,
            },
        )?;
        Ok(Box::new(stream))
    }

    fn create_aac_encoder(
        &self,
        track_id: u8,
        track_name: &str,
        sample_rate: u32,
        bitrate_bps: u32,
    ) -> AudioResult<Box<dyn AudioEncoder>> {
        let enc = aac::WinMfAacEncoder::new(track_id, track_name, sample_rate, bitrate_bps)?;
        Ok(Box::new(enc))
    }
}
