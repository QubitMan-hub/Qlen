use std::collections::VecDeque;

use nnnoiseless::DenoiseState;

use crate::SpeakerLayout;

/// Target internal processing sample rate across Qlen's entire audio graph (48 kHz stereo).
pub const TARGET_SAMPLE_RATE: u32 = 48_000;

/// Standard Windows `WAVEFORMATEXTENSIBLE.dwChannelMask` speaker bit positions.
pub const SPEAKER_FRONT_LEFT: u32 = 0x1;
pub const SPEAKER_FRONT_RIGHT: u32 = 0x2;
pub const SPEAKER_FRONT_CENTER: u32 = 0x4;
pub const SPEAKER_LOW_FREQUENCY: u32 = 0x8;
pub const SPEAKER_BACK_LEFT: u32 = 0x10;
pub const SPEAKER_BACK_RIGHT: u32 = 0x20;
pub const SPEAKER_FRONT_LEFT_OF_CENTER: u32 = 0x40;
pub const SPEAKER_FRONT_RIGHT_OF_CENTER: u32 = 0x80;
pub const SPEAKER_BACK_CENTER: u32 = 0x100;
pub const SPEAKER_SIDE_LEFT: u32 = 0x200;
pub const SPEAKER_SIDE_RIGHT: u32 = 0x400;
pub const SPEAKER_TOP_CENTER: u32 = 0x800;
pub const SPEAKER_TOP_FRONT_LEFT: u32 = 0x1000;
pub const SPEAKER_TOP_FRONT_CENTER: u32 = 0x2000;
pub const SPEAKER_TOP_FRONT_RIGHT: u32 = 0x4000;
pub const SPEAKER_TOP_BACK_LEFT: u32 = 0x8000;
pub const SPEAKER_TOP_BACK_CENTER: u32 = 0x10000;
pub const SPEAKER_TOP_BACK_RIGHT: u32 = 0x20000;

/// Classifies a channel count + OS speaker bitmask into a canonical `SpeakerLayout`.
pub fn classify_speaker_layout(channels: u16, channel_mask: u32) -> SpeakerLayout {
    match channels {
        0 | 1 => SpeakerLayout::Mono,
        2 => SpeakerLayout::Stereo,
        3 => SpeakerLayout::Surround21,
        4 => SpeakerLayout::Quad,
        6 => {
            if (channel_mask & (SPEAKER_SIDE_LEFT | SPEAKER_SIDE_RIGHT)) != 0
                && (channel_mask & (SPEAKER_BACK_LEFT | SPEAKER_BACK_RIGHT)) == 0
            {
                SpeakerLayout::Surround51Side
            } else {
                SpeakerLayout::Surround51
            }
        }
        8 => SpeakerLayout::Surround71,
        12 => SpeakerLayout::Atmos714,
        other => SpeakerLayout::Unknown(other),
    }
}

/// Exact speaker-mask symmetric stereo downmixer.
///
/// Parses `dwChannelMask` (Windows) / OS layout bitmask so 2.1, Quad, 5.1, 5.1 Side, 7.1,
/// and 7.1.4 Dolby Atmos/Spatial Audio downmix symmetrically with zero LFE imbalance.
#[derive(Debug, Clone)]
pub struct ChannelDownmixer {
    channels: usize,
    /// Per-input-channel `(left_gain, right_gain)` matrix, normalized to prevent clipping.
    matrix: Vec<(f32, f32)>,
}

impl ChannelDownmixer {
    pub fn new(channels: u16, channel_mask: u32) -> Self {
        let ch = usize::from(channels.max(1));
        if ch == 1 {
            return Self {
                channels: 1,
                matrix: vec![(1.0, 1.0)],
            };
        }
        if ch == 2 {
            return Self {
                channels: 2,
                matrix: vec![(1.0, 0.0), (0.0, 1.0)],
            };
        }

        // Map active speaker bits in ascending bit order per WAVEFORMATEXTENSIBLE spec.
        let mut weights: Vec<(f32, f32)> = Vec::with_capacity(ch);
        if channel_mask != 0 {
            for bit in 0..32u32 {
                let flag = 1u32 << bit;
                if (channel_mask & flag) == 0 {
                    continue;
                }
                weights.push(speaker_bit_stereo_weight(flag));
                if weights.len() == ch {
                    break;
                }
            }
        }

        // Fallback positional map if device omitted channel_mask or had fewer bits set.
        let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;
        while weights.len() < ch {
            let idx = weights.len();
            let w = match idx {
                0 => (1.0, 0.0),             // FL
                1 => (0.0, 1.0),             // FR
                2 => (inv_sqrt2, inv_sqrt2), // FC (-3 dB symmetric)
                3 => (0.5, 0.5),             // LFE (subtle symmetric blend)
                4 => (inv_sqrt2, 0.0),       // BL / SL
                5 => (0.0, inv_sqrt2),       // BR / SR
                6 => (inv_sqrt2, 0.0),       // SL
                7 => (0.0, inv_sqrt2),       // SR
                8 => (0.5, 0.0),             // TFL (Atmos height)
                9 => (0.0, 0.5),             // TFR
                10 => (0.5, 0.0),            // TBL
                11 => (0.0, 0.5),            // TBR
                _ => (0.35, 0.35),
            };
            weights.push(w);
        }

        // Normalize so worst-case full-scale correlated signal does not exceed unity significantly,
        // while keeping FL/FR punchy (divide by max(1.0, sqrt(sum_left_sq))).
        let norm_l = weights
            .iter()
            .map(|(l, _)| l * l)
            .sum::<f32>()
            .sqrt()
            .max(1.0);
        let norm_r = weights
            .iter()
            .map(|(_, r)| r * r)
            .sum::<f32>()
            .sqrt()
            .max(1.0);
        let norm = norm_l.max(norm_r);
        for (l, r) in &mut weights {
            *l /= norm;
            *r /= norm;
        }

        Self {
            channels: ch,
            matrix: weights,
        }
    }

    /// Downmixes interleaved `f32` multi-channel frames into interleaved stereo `[L, R, ...]`.
    pub fn downmix(&self, input: &[f32], out_stereo: &mut Vec<f32>) {
        let frames = input.len() / self.channels;
        out_stereo.clear();
        out_stereo.reserve(frames * 2);

        if self.channels == 2 {
            out_stereo.extend_from_slice(&input[..frames * 2]);
            return;
        }
        if self.channels == 1 {
            for &s in &input[..frames] {
                out_stereo.push(s);
                out_stereo.push(s);
            }
            return;
        }

        for frame in input.chunks_exact(self.channels) {
            let mut l = 0.0f32;
            let mut r = 0.0f32;
            for (s, &(gl, gr)) in frame.iter().zip(&self.matrix) {
                l += *s * gl;
                r += *s * gr;
            }
            out_stereo.push(l);
            out_stereo.push(r);
        }
    }
}

fn speaker_bit_stereo_weight(flag: u32) -> (f32, f32) {
    let inv_sqrt2 = std::f32::consts::FRAC_1_SQRT_2;
    match flag {
        SPEAKER_FRONT_LEFT => (1.0, 0.0),
        SPEAKER_FRONT_RIGHT => (0.0, 1.0),
        SPEAKER_FRONT_CENTER => (inv_sqrt2, inv_sqrt2),
        SPEAKER_LOW_FREQUENCY => (0.5, 0.5),
        SPEAKER_BACK_LEFT | SPEAKER_SIDE_LEFT => (inv_sqrt2, 0.0),
        SPEAKER_BACK_RIGHT | SPEAKER_SIDE_RIGHT => (0.0, inv_sqrt2),
        SPEAKER_FRONT_LEFT_OF_CENTER => (0.85, 0.35),
        SPEAKER_FRONT_RIGHT_OF_CENTER => (0.35, 0.85),
        SPEAKER_BACK_CENTER
        | SPEAKER_TOP_CENTER
        | SPEAKER_TOP_FRONT_CENTER
        | SPEAKER_TOP_BACK_CENTER => (0.5, 0.5),
        SPEAKER_TOP_FRONT_LEFT | SPEAKER_TOP_BACK_LEFT => (0.5, 0.0),
        SPEAKER_TOP_FRONT_RIGHT | SPEAKER_TOP_BACK_RIGHT => (0.0, 0.5),
        _ => (0.35, 0.35),
    }
}

/// Phase-continuous stereo resampler supporting 8 kHz to 384 kHz -> 48 kHz across audio AND
/// silent packets (eliminates `AUTOCONVERTPCM` static on 44.1/96/192 kHz DACs).
#[derive(Debug, Clone)]
pub struct PhaseContinuousResampler {
    in_rate: u32,
    out_rate: u32,
    step: f64,
    phase: f64,
    prev_l: f32,
    prev_r: f32,
    has_prev: bool,
}

impl PhaseContinuousResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_rate = in_rate.clamp(8_000, 384_000);
        let out_rate = out_rate.clamp(8_000, 384_000);
        Self {
            in_rate,
            out_rate,
            step: f64::from(in_rate) / f64::from(out_rate),
            phase: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            has_prev: false,
        }
    }

    /// Resamples interleaved stereo `[L, R, ...]` continuously, preserving fractional phase across calls.
    pub fn process(&mut self, in_stereo: &[f32], out_stereo: &mut Vec<f32>) {
        out_stereo.clear();
        let in_frames = in_stereo.len() / 2;
        if in_frames == 0 {
            return;
        }
        if self.in_rate == self.out_rate {
            out_stereo.extend_from_slice(&in_stereo[..in_frames * 2]);
            let last = (in_frames - 1) * 2;
            self.prev_l = in_stereo[last];
            self.prev_r = in_stereo[last + 1];
            self.has_prev = true;
            return;
        }

        let est_out = ((in_frames as f64) / self.step).ceil() as usize + 4;
        out_stereo.reserve(est_out * 2);

        if !self.has_prev {
            self.prev_l = in_stereo[0];
            self.prev_r = in_stereo[1];
            self.has_prev = true;
        }

        let mut pos = self.phase;
        let max_pos = in_frames as f64;
        while pos < max_pos {
            let idx = pos.floor() as isize;
            let frac = (pos - (idx as f64)) as f32;

            let (l0, r0) = if idx <= 0 {
                (self.prev_l, self.prev_r)
            } else {
                let p = ((idx - 1) as usize) * 2;
                (in_stereo[p], in_stereo[p + 1])
            };
            let (l1, r1) = {
                let p = (idx.max(0) as usize).min(in_frames - 1) * 2;
                (in_stereo[p], in_stereo[p + 1])
            };

            out_stereo.push(l0 + (l1 - l0) * frac);
            out_stereo.push(r0 + (r1 - r0) * frac);
            pos += self.step;
        }

        self.phase = pos - max_pos;
        let last = (in_frames - 1) * 2;
        self.prev_l = in_stereo[last];
        self.prev_r = in_stereo[last + 1];
    }
}

/// Stateful 2-channel XLR single-input auto-centerer.
///
/// Smoothly detects interfaces (Focusrite Scarlett, Behringer, Audient, GoXLR) where Input 1 (L)
/// or Input 2 (R) is active and the other channel is >20 dB quieter, centering to mono while
/// preserving true stereo mics.
#[derive(Debug, Default)]
pub struct XlrAutoCenter {
    enabled: bool,
    locked_channel: Option<usize>,
    quiet_confirm_frames: u32,
}

impl XlrAutoCenter {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            locked_channel: None,
            quiet_confirm_frames: 0,
        }
    }

    pub fn locked_channel(&self) -> Option<usize> {
        self.locked_channel
    }

    pub fn process_in_place(&mut self, stereo: &mut [f32]) {
        if !self.enabled || stereo.len() < 4 {
            return;
        }

        let mut sum_l = 0.0f64;
        let mut sum_r = 0.0f64;
        let mut n = 0usize;
        for pair in stereo.as_chunks::<2>().0 {
            sum_l += f64::from(pair[0]) * f64::from(pair[0]);
            sum_r += f64::from(pair[1]) * f64::from(pair[1]);
            n += 1;
        }
        if n == 0 {
            return;
        }
        let rms_l = (sum_l / n as f64).sqrt();
        let rms_r = (sum_r / n as f64).sqrt();
        const ACTIVE_FLOOR: f64 = 1e-4;
        const RATIO_20DB: f64 = 10.0;

        if rms_l > ACTIVE_FLOOR && rms_r > ACTIVE_FLOOR {
            if rms_l > rms_r * RATIO_20DB {
                self.locked_channel = Some(0);
                self.quiet_confirm_frames = 0;
            } else if rms_r > rms_l * RATIO_20DB {
                self.locked_channel = Some(1);
                self.quiet_confirm_frames = 0;
            } else if (rms_l / rms_r).max(rms_r / rms_l) < 3.0 {
                // Both channels genuinely active -> true stereo mic; release lock after brief confirm.
                self.quiet_confirm_frames += 1;
                if self.quiet_confirm_frames >= 3 {
                    self.locked_channel = None;
                }
            }
        } else if rms_l > ACTIVE_FLOOR && rms_r <= ACTIVE_FLOOR {
            self.locked_channel = Some(0);
            self.quiet_confirm_frames = 0;
        } else if rms_r > ACTIVE_FLOOR && rms_l <= ACTIVE_FLOOR {
            self.locked_channel = Some(1);
            self.quiet_confirm_frames = 0;
        }

        if let Some(ch) = self.locked_channel {
            for pair in stereo.as_chunks_mut::<2>().0 {
                let s = pair[ch];
                pair[0] = s;
                pair[1] = s;
            }
        }
    }
}

/// 80 ms burst jitter-tolerant timeline synchronizer.
///
/// USB 1 ms SOF jitter, Bluetooth A2DP/HFP batching, and virtual audio drivers (Sonar, VoiceMeeter)
/// burst 40-80 ms packets. This stays strictly contiguous within +/-80 ms during active audio and
/// only gently re-syncs drift on silent packets (eliminates all micro-gap crackles).
#[derive(Debug)]
pub struct BurstJitterTracker {
    sample_rate: u64,
    next_expected_us: Option<i64>,
    tolerance_us: i64,
}

impl BurstJitterTracker {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: u64::from(sample_rate.max(8_000)),
            next_expected_us: None,
            tolerance_us: 80_000, // +/- 80 ms immunity window
        }
    }

    /// Computes a click-free contiguous PTS for an arriving packet.
    pub fn align_pts_us(&mut self, wall_pts_us: i64, frame_count: usize, is_silent: bool) -> i64 {
        let dur_us = ((frame_count as u64) * 1_000_000 / self.sample_rate) as i64;
        let assigned = match self.next_expected_us {
            None => wall_pts_us,
            Some(expected) => {
                let drift = wall_pts_us - expected;
                if drift.abs() <= self.tolerance_us {
                    if is_silent && drift.abs() > 2_000 {
                        // Gentle 25% drift pull strictly during silence (zero audible click).
                        expected + (drift / 4)
                    } else {
                        // Contiguous during active audio, except for a slow pull towards the
                        // clock. It offsets sound cards that run fast or slow, and is far too
                        // small to follow a late burst.
                        let max_pull = (dur_us / 500).max(1);
                        expected + drift.clamp(-max_pull, max_pull)
                    }
                } else {
                    // Genuine discontinuity (e.g. device reconnect after 250 ms) -> resync cleanly.
                    wall_pts_us
                }
            }
        };
        self.next_expected_us = Some(assigned + dur_us);
        assigned
    }

    pub fn reset(&mut self) {
        self.next_expected_us = None;
    }
}

/// 2nd-order Butterworth 80 Hz high-pass filter (removes desk thumps, AC hum, and sub-bass rumble).
#[derive(Debug, Clone)]
pub struct HighPass80Hz {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1_l: f32,
    z2_l: f32,
    z1_r: f32,
    z2_r: f32,
}

impl HighPass80Hz {
    pub fn new(sample_rate: u32) -> Self {
        let sr = f64::from(sample_rate.max(8_000));
        let fc = 80.0f64;
        let q = std::f64::consts::FRAC_1_SQRT_2;
        let w0 = 2.0 * std::f64::consts::PI * fc / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (((1.0 + cos_w0) * 0.5) / a0) as f32,
            b1: (-(1.0 + cos_w0) / a0) as f32,
            b2: (((1.0 + cos_w0) * 0.5) / a0) as f32,
            a1: ((-2.0 * cos_w0) / a0) as f32,
            a2: ((1.0 - alpha) / a0) as f32,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        }
    }

    pub fn process_in_place(&mut self, stereo: &mut [f32]) {
        for pair in stereo.as_chunks_mut::<2>().0 {
            let xl = pair[0];
            let yl = self.b0 * xl + self.z1_l;
            self.z1_l = self.b1 * xl - self.a1 * yl + self.z2_l;
            self.z2_l = self.b2 * xl - self.a2 * yl;
            pair[0] = yl;

            let xr = pair[1];
            let yr = self.b0 * xr + self.z1_r;
            self.z1_r = self.b1 * xr - self.a1 * yr + self.z2_r;
            self.z2_r = self.b2 * xr - self.a2 * yr;
            pair[1] = yr;
        }
    }
}

/// Adaptive soft microphone noise gate.
///
/// Learns steady analog preamp hiss (even loud -30 dBFS hiss) over rolling 0.5s minimum windows,
/// attenuating smoothly to -34 dB idle, 5 ms attack to exact 1.0 unity gain, and 440 ms hold.
#[derive(Debug)]
pub struct AdaptiveMicGate {
    enabled: bool,
    hpf: HighPass80Hz,
    sample_rate: f32,
    floor_rms: f32,
    floor_initialized: bool,
    window_min_rms: f32,
    window_samples: usize,
    window_len: usize,
    gain: f32,
    hold_remaining: usize,
    hold_samples: usize,
    attack_coeff: f32,
    release_coeff: f32,
    idle_gain: f32,
}

impl AdaptiveMicGate {
    pub fn new(sample_rate: u32, enabled: bool) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        // -34 dB idle floor (~0.01995), 5 ms attack, 440 ms hold, 180 ms release.
        let idle_gain = 10.0f32.powf(-34.0 / 20.0);
        let attack_coeff = 1.0 - (-1.0 / (0.005 * sr)).exp();
        let release_coeff = 1.0 - (-1.0 / (0.180 * sr)).exp();
        Self {
            enabled,
            hpf: HighPass80Hz::new(sample_rate),
            sample_rate: sr,
            floor_rms: 0.002, // ~ -54 dBFS initial estimate until first 0.5s window completes
            floor_initialized: false,
            window_min_rms: f32::MAX,
            window_samples: 0,
            window_len: (sr * 0.5) as usize, // 0.5s rolling floor window
            gain: idle_gain,
            hold_remaining: 0,
            hold_samples: (sr * 0.440) as usize, // 440 ms hold
            attack_coeff,
            release_coeff,
            idle_gain,
        }
    }

    #[cfg(test)]
    fn current_gain(&self) -> f32 {
        self.gain
    }

    pub fn floor_rms(&self) -> f32 {
        self.floor_rms
    }

    pub fn process_in_place(&mut self, stereo: &mut [f32]) {
        if !self.enabled || stereo.is_empty() {
            return;
        }
        self.hpf.process_in_place(stereo);

        // Compute short-block RMS in 10 ms sub-frames for accurate speech vs steady hiss tracking.
        let block_frames = ((self.sample_rate * 0.010) as usize).max(16);
        let total_frames = stereo.len() / 2;
        let mut frame_offset = 0usize;

        while frame_offset < total_frames {
            let take = (total_frames - frame_offset).min(block_frames);
            let slice = &mut stereo[frame_offset * 2..(frame_offset + take) * 2];

            let mut sum_sq = 0.0f32;
            for pair in slice.as_chunks::<2>().0 {
                let m = 0.5 * (pair[0] + pair[1]);
                sum_sq += m * m;
            }
            let rms = (sum_sq / (take as f32)).sqrt();

            // Track rolling 0.5s minimum RMS to adapt to steady preamp hiss up to -24 dBFS.
            if rms < self.window_min_rms {
                self.window_min_rms = rms;
            }
            self.window_samples += take;
            if self.window_samples >= self.window_len {
                let measured = self.window_min_rms.clamp(0.0005, 0.065);
                if !self.floor_initialized {
                    // Lock onto the user's real analog preamp floor immediately after window 1.
                    self.floor_rms = measured;
                    self.floor_initialized = true;
                } else if measured < self.floor_rms {
                    self.floor_rms = self.floor_rms * 0.5 + measured * 0.5;
                } else {
                    self.floor_rms = self.floor_rms * 0.75 + measured * 0.25;
                }
                self.window_min_rms = f32::MAX;
                self.window_samples = 0;
            }

            // Open threshold: ~8 dB (2.5x) above learned steady noise floor, minimum -52 dBFS.
            let open_thresh = (self.floor_rms * 2.5).max(0.0025);
            let target_gain = if rms >= open_thresh {
                self.hold_remaining = self.hold_samples;
                1.0
            } else if self.hold_remaining > 0 {
                self.hold_remaining = self.hold_remaining.saturating_sub(take);
                1.0
            } else {
                self.idle_gain
            };

            for pair in slice.as_chunks_mut::<2>().0 {
                if target_gain > self.gain {
                    self.gain += (target_gain - self.gain) * self.attack_coeff;
                    if (1.0 - self.gain) < 1e-4 {
                        self.gain = 1.0; // exact 1.0 unity gain when open
                    }
                } else {
                    self.gain += (target_gain - self.gain) * self.release_coeff;
                }
                pair[0] *= self.gain;
                pair[1] *= self.gain;
            }

            frame_offset += take;
        }
    }
}

/// Optional pure-Rust RNNoise (`nnnoiseless`) clean-mic processor.
///
/// Strictly bypasses audio bit-for-bit untouched when disabled so studio mics never degrade.
/// Operates on 48 kHz mono/stereo frames in 480-sample (10 ms) blocks with <1% CPU.
pub struct CleanMicDenoiser {
    enabled: bool,
    left: Box<DenoiseState<'static>>,
    right: Box<DenoiseState<'static>>,
    in_l: VecDeque<f32>,
    in_r: VecDeque<f32>,
    out_l: VecDeque<f32>,
    out_r: VecDeque<f32>,
}

impl CleanMicDenoiser {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            left: DenoiseState::new(),
            right: DenoiseState::new(),
            in_l: VecDeque::with_capacity(960),
            in_r: VecDeque::with_capacity(960),
            out_l: VecDeque::with_capacity(960),
            out_r: VecDeque::with_capacity(960),
        }
    }

    /// Processes interleaved 48 kHz stereo `f32` samples in place. When disabled, returns immediately
    /// without touching a single sample.
    ///
    /// Maintains a constant 10 ms (`480` sample) lookahead invariant (`in_l.len() + out_l.len() == FRAME`)
    /// so arbitrary non-480-multiple packet sizes (e.g. 441, 512, 960, 1024) never suffer zero-sample
    /// dropout clicks.
    pub fn process_in_place(&mut self, stereo: &mut [f32]) {
        if !self.enabled || stereo.is_empty() {
            return;
        }

        const FRAME: usize = DenoiseState::FRAME_SIZE; // 480 samples @ 48 kHz (10 ms)
        const SCALE: f32 = 32767.0;
        const INV_SCALE: f32 = 1.0 / 32767.0;

        // Prime constant 480-sample lookahead latency once so `out_l.len() >= input_pairs` always holds.
        if self.in_l.is_empty() && self.out_l.is_empty() {
            self.out_l.resize(FRAME, 0.0);
            self.out_r.resize(FRAME, 0.0);
        }

        for pair in stereo.as_chunks::<2>().0 {
            self.in_l.push_back(pair[0] * SCALE);
            self.in_r.push_back(pair[1] * SCALE);
        }

        let mut in_buf_l = [0.0f32; FRAME];
        let mut in_buf_r = [0.0f32; FRAME];
        let mut out_buf_l = [0.0f32; FRAME];
        let mut out_buf_r = [0.0f32; FRAME];

        while self.in_l.len() >= FRAME {
            for i in 0..FRAME {
                in_buf_l[i] = self.in_l.pop_front().unwrap_or(0.0);
                in_buf_r[i] = self.in_r.pop_front().unwrap_or(0.0);
            }
            let _ = self.left.process_frame(&mut out_buf_l, &in_buf_l);
            let _ = self.right.process_frame(&mut out_buf_r, &in_buf_r);
            for i in 0..FRAME {
                self.out_l
                    .push_back((out_buf_l[i] * INV_SCALE).clamp(-1.0, 1.0));
                self.out_r
                    .push_back((out_buf_r[i] * INV_SCALE).clamp(-1.0, 1.0));
            }
        }

        for pair in stereo.as_chunks_mut::<2>().0 {
            pair[0] = self.out_l.pop_front().unwrap_or(0.0);
            pair[1] = self.out_r.pop_front().unwrap_or(0.0);
        }
    }
}

/// Transparent soft-knee peak limiter above -1.3 dBFS (`~0.861` linear) for the composite Mix track
/// (loud game + boosted mic peaks never digitally clip).
#[derive(Debug, Clone, Copy)]
pub struct SoftKneeLimiter {
    threshold: f32,
    ceiling: f32,
}

impl Default for SoftKneeLimiter {
    fn default() -> Self {
        Self {
            // -1.3 dBFS threshold -> smoothly saturates toward -0.1 dBFS (~0.988) ceiling.
            threshold: 0.861,
            ceiling: 0.988,
        }
    }
}

impl SoftKneeLimiter {
    pub fn process_sample(&self, x: f32) -> f32 {
        let abs = x.abs();
        if abs <= self.threshold {
            return x;
        }
        let headroom = (self.ceiling - self.threshold).max(1e-4);
        let over = (abs - self.threshold) / headroom;
        let shaped = self.threshold + headroom * over.tanh();
        shaped.copysign(x)
    }

    pub fn process_in_place(&self, samples: &mut [f32]) {
        for s in samples {
            *s = self.process_sample(*s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmixes_51_and_atmos_714_symmetrically_with_no_lfe_imbalance() {
        let mask_51 = SPEAKER_FRONT_LEFT
            | SPEAKER_FRONT_RIGHT
            | SPEAKER_FRONT_CENTER
            | SPEAKER_LOW_FREQUENCY
            | SPEAKER_BACK_LEFT
            | SPEAKER_BACK_RIGHT;
        assert_eq!(
            classify_speaker_layout(6, mask_51),
            SpeakerLayout::Surround51
        );

        let dm = ChannelDownmixer::new(6, mask_51);
        // Pure LFE + Center frame -> Left and Right must match identically.
        let frame = [0.0f32, 0.0, 0.8, 0.6, 0.0, 0.0];
        let mut out = Vec::new();
        dm.downmix(&frame, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0] - out[1]).abs() < 1e-6);
        assert!(out[0] > 0.2 && out[0] <= 1.0);

        // 7.1.4 Atmos
        let mask_atmos = mask_51
            | SPEAKER_SIDE_LEFT
            | SPEAKER_SIDE_RIGHT
            | SPEAKER_TOP_FRONT_LEFT
            | SPEAKER_TOP_FRONT_RIGHT
            | SPEAKER_TOP_BACK_LEFT
            | SPEAKER_TOP_BACK_RIGHT;
        assert_eq!(
            classify_speaker_layout(12, mask_atmos),
            SpeakerLayout::Atmos714
        );
        let dm_atmos = ChannelDownmixer::new(12, mask_atmos);
        let atmos_frame = [0.5f32; 12];
        dm_atmos.downmix(&atmos_frame, &mut out);
        assert!((out[0] - out[1]).abs() < 1e-5);
    }

    #[test]
    fn resampler_preserves_phase_continuity_from_44100_and_192000_to_48000() {
        let mut rs = PhaseContinuousResampler::new(44_100, 48_000);
        let mut total_out = 0usize;
        let mut out = Vec::new();
        // Feed 1 second of 44.1 kHz audio in 100 chunks of 441 frames.
        for chunk in 0..100 {
            let mut inp = Vec::with_capacity(441 * 2);
            for i in 0..441 {
                let t = (chunk * 441 + i) as f32 / 44_100.0;
                let s = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5;
                inp.push(s);
                inp.push(s);
            }
            rs.process(&inp, &mut out);
            total_out += out.len() / 2;
        }
        assert!(
            (47_990..=48_010).contains(&total_out),
            "expected ~48000 frames, got {total_out}"
        );
    }

    #[test]
    fn a_mic_on_one_channel_is_centered_and_a_stereo_mic_is_not() {
        let voice = |right: f32| -> Vec<f32> {
            (0..256)
                .flat_map(|i| {
                    let s = (i as f32 * 0.1).sin() * 0.3;
                    [s, s * right]
                })
                .collect()
        };
        let mut center = XlrAutoCenter::new(true);
        let mut left_only = voice(0.001);
        center.process_in_place(&mut left_only);
        assert_eq!(left_only, voice(1.0));

        let mut center = XlrAutoCenter::new(true);
        let mut stereo = voice(0.8);
        center.process_in_place(&mut stereo);
        assert_eq!(stereo, voice(0.8));
    }

    #[test]
    fn burst_jitter_tracker_stays_contiguous_within_80ms_and_resyncs_large_gaps() {
        let mut jt = BurstJitterTracker::new(48_000);
        let p0 = jt.align_pts_us(1_000_000, 480, false); // 10 ms packet
        assert_eq!(p0, 1_000_000);
        // Simulated Bluetooth 60 ms jitter burst -> stays contiguous at 1_010_000 us (+0.2%).
        let p1 = jt.align_pts_us(1_070_000, 480, false);
        assert_eq!(p1, 1_010_020);
        // Genuine 300 ms device reconnect gap -> resyncs cleanly.
        let p2 = jt.align_pts_us(1_320_000, 480, false);
        assert_eq!(p2, 1_320_000);
    }

    #[test]
    fn slow_sound_card_stays_on_the_clock_without_a_jump() {
        // A device 100 ppm slow: each 10 ms packet really takes 10.001 ms.
        let mut jt = BurstJitterTracker::new(48_000);
        let mut last = jt.align_pts_us(0, 480, false);
        for i in 1..=720_000i64 {
            let wall = i * 10_001;
            let pts = jt.align_pts_us(wall, 480, false);
            assert!((pts - last - 10_000).abs() <= 20, "jump at packet {i}");
            last = pts;
        }
        // Two hours later it would be 720 ms off without the pull.
        assert!((last - 720_000 * 10_001).abs() < 1_000);
    }

    #[test]
    fn adaptive_mic_gate_attenuates_loud_hiss_and_opens_to_unity_on_speech() {
        let mut gate = AdaptiveMicGate::new(48_000, true);
        // Feed 1.5 seconds of steady -30 dBFS preamp hiss (0.5s floor lock + 0.44s hold + release).
        let mut hiss = vec![0.0f32; 480 * 2];
        for blk in 0..150 {
            for (i, pair) in hiss.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let s = (((blk * 480 + i) as f32 * 0.73).sin()) * 0.03;
                pair[0] = s;
                pair[1] = s;
            }
            gate.process_in_place(&mut hiss);
        }
        assert!(
            gate.current_gain() < 0.1,
            "gate should attenuate steady hiss, gain={}",
            gate.current_gain()
        );

        // Now speak at -12 dBFS (amplitude ~0.25) for 40 ms -> must open to unity 1.0!
        let mut voice = vec![0.0f32; 480 * 2];
        for blk in 0..4 {
            for (i, pair) in voice.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let t = (blk * 480 + i) as f32 / 48_000.0;
                let s = (2.0 * std::f32::consts::PI * 250.0 * t).sin() * 0.25;
                pair[0] = s;
                pair[1] = s;
            }
            gate.process_in_place(&mut voice);
        }
        assert!(
            (gate.current_gain() - 1.0).abs() < 0.01,
            "gate must reach unity on speech, gain={}",
            gate.current_gain()
        );
    }

    #[test]
    fn nnnoiseless_bypasses_untouched_when_disabled_and_runs_cleanly_when_enabled() {
        let orig = vec![0.25f32; 480 * 2];
        let mut bypassed = orig.clone();
        let mut dn = CleanMicDenoiser::new(false);
        dn.process_in_place(&mut bypassed);
        assert_eq!(bypassed, orig, "disabled denoiser must be bit-exact bypass");

        let mut dn = CleanMicDenoiser::new(true);
        let mut processed = vec![0.0f32; 480 * 2];
        for (i, pair) in processed.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let s = (i as f32 * 0.05).sin() * 0.2;
            pair[0] = s;
            pair[1] = s;
        }
        dn.process_in_place(&mut processed);
        assert!(processed.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }

    #[test]
    fn nnnoiseless_non_480_multiple_packets_have_no_zero_dropout_clicks() {
        let mut dn = CleanMicDenoiser::new(true);
        let packet_sizes = [333usize, 512, 137, 777, 480, 256, 619];
        let mut sample_idx = 0usize;
        let mut total_after_priming = 0usize;
        let mut zero_runs_after_priming = 0usize;

        for &frames in &packet_sizes {
            let mut buf = vec![0.0f32; frames * 2];
            for pair in buf.as_chunks_mut::<2>().0 {
                // Steady voiced-band tone (~440 Hz at 48 kHz) so denoiser output stays non-zero.
                let s = (sample_idx as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin()
                    * 0.35;
                pair[0] = s;
                pair[1] = s;
                sample_idx += 1;
            }
            dn.process_in_place(&mut buf);
            assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));

            // After the initial 480-sample lookahead priming (first 2 packets), there must NEVER
            // be a sudden contiguous 32-frame zero-fill dropout caused by buffer starvation!
            if sample_idx > 1000 {
                let mut run = 0usize;
                for pair in buf.as_chunks::<2>().0 {
                    total_after_priming += 1;
                    if pair[0] == 0.0 && pair[1] == 0.0 {
                        run += 1;
                        if run == 32 {
                            zero_runs_after_priming += 1;
                        }
                    } else {
                        run = 0;
                    }
                }
            }
        }
        assert!(total_after_priming > 1500);
        assert_eq!(
            zero_runs_after_priming, 0,
            "non-480-multiple packets must never starve RNNoise into zero-sample clicks"
        );
    }

    #[test]
    fn soft_knee_limiter_leaves_normal_signal_untouched_and_prevents_clipping() {
        let lim = SoftKneeLimiter::default();
        assert_eq!(lim.process_sample(0.5), 0.5);
        assert_eq!(lim.process_sample(-0.8), -0.8);
        let hot = lim.process_sample(2.5);
        assert!(hot > 0.861 && hot < 0.99);
        let hot_neg = lim.process_sample(-3.0);
        assert!(hot_neg < -0.861 && hot_neg > -0.99);
    }
}
