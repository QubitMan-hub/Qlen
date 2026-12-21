pub mod aac;
pub mod coreaudio;
pub mod mic;

use qlen_capture::mac::MacSckAudioTap;

use crate::dsp::{BurstJitterTracker, TARGET_SAMPLE_RATE};
use crate::{
    AudioBackend, AudioCaptureStream, AudioDeviceInfo, AudioEncoder, AudioError, AudioPacketPcm,
    AudioResult, AudioSourceSpec,
};

struct SckAudioCaptureStream {
    tap: MacSckAudioTap,
    jitter: BurstJitterTracker,
}

impl AudioCaptureStream for SckAudioCaptureStream {
    fn drain_packets(&mut self) -> Vec<AudioPacketPcm> {
        let chunks = self.tap.drain_chunks();
        let mut out = Vec::with_capacity(chunks.len());
        for c in chunks {
            let frames = c.stereo_f32.len() / 2;
            if frames == 0 {
                continue;
            }
            let is_silent = c.stereo_f32.iter().all(|&s| s.abs() < 1e-5);
            let pts_us = self.jitter.align_pts_us(c.pts_us, frames, is_silent);
            out.push(AudioPacketPcm {
                pts_us,
                sample_rate: TARGET_SAMPLE_RATE,
                stereo_f32: c.stereo_f32,
            });
        }
        out
    }

    fn stop(&mut self) {
        self.tap.stop();
    }
}

/// Native macOS CoreAudio + driver-free ScreenCaptureKit audio + AudioToolbox AAC-LC backend.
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
        source: AudioSourceSpec,
        xlr_auto_center: bool,
        mic_gate_enabled: bool,
        clean_mic_rnnoise: bool,
    ) -> AudioResult<Box<dyn AudioCaptureStream>> {
        match source {
            AudioSourceSpec::SystemLoopback | AudioSourceSpec::LoopbackDevice(_) => {
                let tap = MacSckAudioTap::start(None)
                    .map_err(|e| AudioError::InitFailed(e.to_string()))?;
                Ok(Box::new(SckAudioCaptureStream {
                    tap,
                    jitter: BurstJitterTracker::new(TARGET_SAMPLE_RATE),
                }))
            }
            AudioSourceSpec::ProcessLoopback { pid, .. } => {
                let tap = MacSckAudioTap::start(Some(pid))
                    .map_err(|e| AudioError::InitFailed(e.to_string()))?;
                Ok(Box::new(SckAudioCaptureStream {
                    tap,
                    jitter: BurstJitterTracker::new(TARGET_SAMPLE_RATE),
                }))
            }
            AudioSourceSpec::DefaultMic => {
                let stream = mic::CoreAudioMicStream::start(
                    None,
                    xlr_auto_center,
                    mic_gate_enabled,
                    clean_mic_rnnoise,
                )?;
                Ok(Box::new(stream))
            }
            AudioSourceSpec::MicDevice(id) => {
                let stream = mic::CoreAudioMicStream::start(
                    Some(&id),
                    xlr_auto_center,
                    mic_gate_enabled,
                    clean_mic_rnnoise,
                )?;
                Ok(Box::new(stream))
            }
        }
    }

    fn create_aac_encoder(
        &self,
        track_id: u8,
        track_name: &str,
        sample_rate: u32,
        bitrate_bps: u32,
    ) -> AudioResult<Box<dyn AudioEncoder>> {
        let enc =
            aac::MacAudioToolboxAacEncoder::new(track_id, track_name, sample_rate, bitrate_bps)?;
        Ok(Box::new(enc))
    }
}
