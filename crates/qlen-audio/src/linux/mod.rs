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
        for (list, default, is_input) in [
            ("sinks", "get-default-sink", false),
            ("sources", "get-default-source", true),
        ] {
            let text = pactl(&["list", list]);
            out.extend(parse_pactl_list(&text, pactl(&[default]).trim(), is_input));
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

/// What `pactl` prints, or nothing if it is not installed.
fn pactl(args: &[&str]) -> String {
    let output = Command::new("pactl").env("LC_ALL", "C").args(args).output();
    output.map_or_else(
        |_| String::new(),
        |o| String::from_utf8_lossy(&o.stdout).into_owned(),
    )
}

fn parse_pactl_list(text: &str, default: &str, is_input: bool) -> Vec<AudioDeviceInfo> {
    let mut out = Vec::new();
    for device in text.split("\n\n") {
        let field = |name: &str| {
            let mut lines = device.lines();
            lines.find_map(|l| l.strip_prefix('\t')?.strip_prefix(name)?.strip_prefix(": "))
        };
        // The sound of an output device can be recorded too. Those are no microphones.
        let Some(id) = field("Name").filter(|id| !(is_input && id.ends_with(".monitor"))) else {
            continue;
        };
        let (channels, rate) = parse_pactl_spec(field("Sample Specification").unwrap_or(""));
        out.push(AudioDeviceInfo {
            id: id.to_string(),
            name: field("Description").unwrap_or(id).to_string(),
            is_input,
            is_default: id == default,
            is_bluetooth: id.to_ascii_lowercase().contains("bluez"),
            native_sample_rate_hz: rate,
            native_channels: channels,
            layout: classify_speaker_layout(channels, 0),
        });
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_names_and_the_default_from_pactl() {
        let text = "Source #1\n\tState: IDLE\n\tName: alsa_output.hdmi.monitor\n\tDescription: Monitor of HDMI\n\n\
                    Source #2\n\tName: alsa_input.usb\n\tDescription: Blue Yeti\n\tSample Specification: s16le 1ch 44100Hz\n\
                    \tProperties:\n\t\tdevice.description = \"x\"\n\n\
                    Source #3\n\tName: bluez_input.AA\n\tDescription: Headset\n\tSample Specification: s16le 1ch 16000Hz\n";
        let mics = parse_pactl_list(text, "bluez_input.AA", true);
        let short: Vec<_> = mics
            .iter()
            .map(|d| {
                (
                    &*d.id,
                    &*d.name,
                    d.is_default,
                    d.is_bluetooth,
                    d.native_sample_rate_hz,
                )
            })
            .collect();
        assert_eq!(
            short,
            [
                ("alsa_input.usb", "Blue Yeti", false, false, 44_100),
                ("bluez_input.AA", "Headset", true, true, 16_000),
            ]
        );
        assert!(parse_pactl_list("", "", false).is_empty());
    }
}
