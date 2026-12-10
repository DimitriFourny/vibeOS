//! Phase-continuous sine test tone generator and parameterized system sound synthesis.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::math::{exp_f32, floor_f64, sin_f64};

/// Errors returned by tone generation and system sound synthesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToneError {
    /// Sample rate is zero.
    InvalidSampleRate,
    /// Frequency is negative or non-finite.
    InvalidFrequency,
    /// Level is outside `0.0..=1.0` or non-finite.
    InvalidLevel,
    /// Stereo output buffer length is not even.
    InvalidLength,
}

impl fmt::Display for ToneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToneError::InvalidSampleRate => f.write_str("sample rate must be non-zero"),
            ToneError::InvalidFrequency => f.write_str("frequency must be finite and >= 0"),
            ToneError::InvalidLevel => f.write_str("level must be in 0.0..=1.0"),
            ToneError::InvalidLength => f.write_str("stereo buffer length must be even"),
        }
    }
}

/// Phase-continuous sine wave generator.
///
/// Tracks phase as a normalized `f64` fraction in `[0.0, 1.0)` so repeated calls and
/// frequency updates remain phase-continuous without precision drift.
#[derive(Clone, Debug)]
pub struct ToneGenerator {
    sample_rate: u32,
    freq_hz: f32,
    level: f32,
    phase: f64,
    phase_inc: f64,
}

impl ToneGenerator {
    /// Creates a new sine generator at `sample_rate` Hz, frequency `freq_hz`, and amplitude `level` (`0.0..=1.0`).
    pub fn new(sample_rate: u32, freq_hz: f32, level: f32) -> Result<Self, ToneError> {
        if sample_rate == 0 {
            return Err(ToneError::InvalidSampleRate);
        }
        if !freq_hz.is_finite() || freq_hz < 0.0 {
            return Err(ToneError::InvalidFrequency);
        }
        if !level.is_finite() || !(0.0..=1.0).contains(&level) {
            return Err(ToneError::InvalidLevel);
        }
        Ok(Self {
            sample_rate,
            freq_hz,
            level,
            phase: 0.0,
            phase_inc: (freq_hz as f64) / (sample_rate as f64),
        })
    }

    /// Updates frequency without resetting phase (phase-continuous).
    pub fn set_frequency(&mut self, freq_hz: f32) -> Result<(), ToneError> {
        if !freq_hz.is_finite() || freq_hz < 0.0 {
            return Err(ToneError::InvalidFrequency);
        }
        self.freq_hz = freq_hz;
        self.phase_inc = (freq_hz as f64) / (self.sample_rate as f64);
        Ok(())
    }

    /// Updates linear output amplitude (`0.0..=1.0`).
    pub fn set_level(&mut self, level: f32) -> Result<(), ToneError> {
        if !level.is_finite() || !(0.0..=1.0).contains(&level) {
            return Err(ToneError::InvalidLevel);
        }
        self.level = level;
        Ok(())
    }

    /// Returns the current phase in cycles `[0.0, 1.0)`.
    #[inline]
    pub const fn phase(&self) -> f64 {
        self.phase
    }

    /// Returns the current frequency in Hz.
    #[inline]
    pub const fn frequency(&self) -> f32 {
        self.freq_hz
    }

    /// Returns the current linear amplitude.
    #[inline]
    pub const fn level(&self) -> f32 {
        self.level
    }

    /// Generates the next single mono sample.
    #[inline]
    pub fn next_sample(&mut self) -> f32 {
        let s = (sin_f64(self.phase * core::f64::consts::TAU) as f32) * self.level;
        self.phase += self.phase_inc;
        if self.phase >= 1.0 {
            self.phase -= floor_f64(self.phase);
        }
        s
    }

    /// Fills `out` with mono sine samples.
    pub fn generate(&mut self, out: &mut [f32]) {
        for slot in out.iter_mut() {
            *slot = self.next_sample();
        }
    }

    /// Fills `out` with interleaved stereo `[L, R, ...]` samples (`L == R`).
    pub fn generate_stereo(&mut self, out: &mut [f32]) -> Result<(), ToneError> {
        if !out.len().is_multiple_of(2) {
            return Err(ToneError::InvalidLength);
        }
        for pair in out.as_chunks_mut::<2>().0 {
            let s = self.next_sample();
            pair[0] = s;
            pair[1] = s;
        }
        Ok(())
    }
}

/// Built-in parameterized system sounds (no external audio assets required).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SystemSound {
    /// Short tactile UI click (~12 ms).
    Click,
    /// Two-note rising chime for notifications (~320 ms).
    Notification,
    /// Double low-mid alert tone for errors (~260 ms).
    ErrorBeep,
}

/// Streaming synthesizer for [`SystemSound`] effects.
#[derive(Clone, Debug)]
pub struct SoundSynth {
    sound: SystemSound,
    sample_rate: u32,
    frame: u32,
    total_frames: u32,
}

impl SoundSynth {
    /// Creates a streaming synthesizer for `sound` at `sample_rate` Hz.
    pub fn new(sound: SystemSound, sample_rate: u32) -> Result<Self, ToneError> {
        if sample_rate == 0 {
            return Err(ToneError::InvalidSampleRate);
        }
        let duration_ms = match sound {
            SystemSound::Click => 12,
            SystemSound::Notification => 320,
            SystemSound::ErrorBeep => 260,
        };
        let total_frames = ((sample_rate as u64 * duration_ms) / 1000).max(1) as u32;
        Ok(Self {
            sound,
            sample_rate,
            frame: 0,
            total_frames,
        })
    }

    /// Total duration of the sound in frames.
    #[inline]
    pub const fn total_frames(&self) -> u32 {
        self.total_frames
    }

    /// Remaining frames before the sound completes.
    #[inline]
    pub const fn remaining_frames(&self) -> u32 {
        self.total_frames.saturating_sub(self.frame)
    }

    /// Returns `true` once all frames have been generated.
    #[inline]
    pub const fn is_finished(&self) -> bool {
        self.frame >= self.total_frames
    }

    /// Generates the next mono sample, returning `0.0` once finished.
    pub fn next_sample(&mut self) -> f32 {
        if self.frame >= self.total_frames {
            return 0.0;
        }
        let t = (self.frame as f64) / (self.sample_rate as f64);
        let dur = (self.total_frames as f64) / (self.sample_rate as f64);
        self.frame += 1;

        match self.sound {
            SystemSound::Click => synth_click(t, dur),
            SystemSound::Notification => synth_notification(t),
            SystemSound::ErrorBeep => synth_error_beep(t),
        }
    }

    /// Writes up to `out.len()` mono samples and returns the number of samples written.
    pub fn generate(&mut self, out: &mut [f32]) -> usize {
        let count = out.len().min(self.remaining_frames() as usize);
        for slot in out[..count].iter_mut() {
            *slot = self.next_sample();
        }
        count
    }

    /// Writes interleaved stereo frames into `out` and returns the number of floats written.
    pub fn generate_stereo(&mut self, out: &mut [f32]) -> Result<usize, ToneError> {
        if !out.len().is_multiple_of(2) {
            return Err(ToneError::InvalidLength);
        }
        let frames = (out.len() / 2).min(self.remaining_frames() as usize);
        for pair in out[..frames * 2].as_chunks_mut::<2>().0 {
            let s = self.next_sample();
            pair[0] = s;
            pair[1] = s;
        }
        Ok(frames * 2)
    }
}

fn synth_click(t: f64, dur: f64) -> f32 {
    let attack = ((t / 0.0008) as f32).min(1.0);
    let release = (((dur - t) / 0.002) as f32).clamp(0.0, 1.0);
    let decay = exp_f32(-(t as f32) / 0.0025);
    let env = 0.55 * attack * release * decay;
    let s1 = sin_f64(core::f64::consts::TAU * 1300.0 * t) as f32;
    let s2 = sin_f64(core::f64::consts::TAU * 2600.0 * t) as f32;
    (env * (0.7 * s1 + 0.3 * s2)).clamp(-1.0, 1.0)
}

fn synth_notification(t: f64) -> f32 {
    const NOTE_SPLIT: f64 = 0.110;
    let (local_t, freq, note_dur) = if t < NOTE_SPLIT {
        (t, 880.0, NOTE_SPLIT)
    } else {
        (t - NOTE_SPLIT, 1318.51, 0.210)
    };
    let attack = ((local_t / 0.005) as f32).min(1.0);
    let release = (((note_dur - local_t) / 0.015) as f32).clamp(0.0, 1.0);
    let decay = exp_f32(-(local_t as f32) / 0.085);
    let env = 0.45 * attack * release * decay;
    let fund = sin_f64(core::f64::consts::TAU * freq * local_t) as f32;
    let harm = sin_f64(core::f64::consts::TAU * (freq * 2.0) * local_t) as f32;
    (env * (0.85 * fund + 0.15 * harm)).clamp(-1.0, 1.0)
}

fn synth_error_beep(t: f64) -> f32 {
    // Pulse 1: [0.000, 0.105), Silence: [0.105, 0.145), Pulse 2: [0.145, 0.260)
    let (local_t, pulse_dur) = if t < 0.105 {
        (t, 0.105)
    } else if t < 0.145 {
        return 0.0;
    } else {
        (t - 0.145, 0.115)
    };
    let attack = ((local_t / 0.004) as f32).min(1.0);
    let release = (((pulse_dur - local_t) / 0.008) as f32).clamp(0.0, 1.0);
    let env = 0.45 * attack * release;
    let f1 = sin_f64(core::f64::consts::TAU * 260.0 * local_t) as f32;
    let f2 = sin_f64(core::f64::consts::TAU * 390.0 * local_t) as f32;
    (env * (0.7 * f1 + 0.3 * f2)).clamp(-1.0, 1.0)
}

/// Synthesizes a complete mono [`SystemSound`] buffer at `sample_rate` Hz.
pub fn synthesize_sound(sound: SystemSound, sample_rate: u32) -> Result<Vec<f32>, ToneError> {
    let mut synth = SoundSynth::new(sound, sample_rate)?;
    let mut out = vec![0.0f32; synth.total_frames() as usize];
    synth.generate(&mut out);
    Ok(out)
}

/// Synthesizes a complete interleaved stereo [`SystemSound`] buffer at `sample_rate` Hz.
pub fn synthesize_sound_stereo(
    sound: SystemSound,
    sample_rate: u32,
) -> Result<Vec<f32>, ToneError> {
    let mut synth = SoundSynth::new(sound, sample_rate)?;
    let mut out = vec![0.0f32; (synth.total_frames() as usize) * 2];
    synth.generate_stereo(&mut out)?;
    Ok(out)
}
