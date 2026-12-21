pub mod aac;
pub mod pipewire_audio;

use std::process::Command;

use crate::dsp::classify_speaker_layout;
use crate::{
    AudioBackend, AudioCaptureStream, AudioDeviceInfo, AudioEncoder, AudioResult, AudioSourceSpec,
};

/// Native Linux PipeWire audio capture + in-process 48 kHz AAC-LC encoder backend.
#[derive(Debug, Default)]
pub struct LinuxAudioBackend;

impl AudioBackend for LinuxAudioBackend {
    fn name(&self) -> &'static str {
        "linux-pipewire"
    }

    fn list_devices(&self) -> AudioResult<Vec<AudioDeviceInfo>> {
        let mut out = Vec::new();
        for (kind, is_input) in [("sinks", false), ("sources", true)] {
            let Ok(output) = Command::new("pactl").args(["list", "short", kind]).output() else {
                continue;
            };
            if !output.status.success() {
                continue;
            }
            let text = String::from_utf8_lossy(&output.stdout);
            for (idx, line) in text.lines().enumerate() {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() < 4 {
                    continue;
                }
                let id = cols[1].to_string();
                if is_input && id.ends_with(".monitor") {
                    continue;
                }
                let lower = id.to_ascii_lowercase();
                let is_bluetooth = lower.contains("bluez");
                let (channels, rate) = parse_pactl_spec(cols[3]);
                out.push(AudioDeviceInfo {
                    id: id.clone(),
                    name: id,
                    is_input,
                    is_default: idx == 0,
                    is_bluetooth,
                    native_sample_rate_hz: rate,
                    native_channels: channels,
                    layout: classify_speaker_layout(channels, 0),
                });
            }
        }
        Ok(out)
    }

    fn bluetooth_headset_warning(&self) -> Option<String> {
        let devs = self.list_devices().ok()?;
        let def_out = devs
            .iter()
            .find(|d| !d.is_input && d.is_default && d.is_bluetooth)?;
        let def_in = devs
            .iter()
            .find(|d| d.is_input && d.is_default && d.is_bluetooth)?;
        Some(format!(
            "PipeWire default output ({}) and input ({}) are Bluetooth; set Microphone to None to keep A2DP Hi-Fi.",
            def_out.name, def_in.name
        ))
    }

    fn start_capture(
        &self,
        source: AudioSourceSpec,
        xlr_auto_center: bool,
        mic_gate_enabled: bool,
        clean_mic_rnnoise: bool,
    ) -> AudioResult<Box<dyn AudioCaptureStream>> {
        let stream = pipewire_audio::PipeWireAudioStream::start(
            source,
            xlr_auto_center,
            mic_gate_enabled,
            clean_mic_rnnoise,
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
        let enc = aac::LinuxAacEncoder::new(track_id, track_name, sample_rate, bitrate_bps)?;
        Ok(Box::new(enc))
    }
}

fn parse_pactl_spec(spec: &str) -> (u16, u32) {
    let mut channels = 2u16;
    let mut rate = 48_000u32;
    for tok in spec.split_whitespace() {
        if let Some(ch) = tok.strip_suffix("ch") {
            if let Ok(v) = ch.parse::<u16>() {
                channels = v;
            }
        } else if let Some(hz) = tok.strip_suffix("Hz") {
            if let Ok(v) = hz.parse::<u32>() {
                rate = v;
            }
        }
    }
    (channels, rate)
}
