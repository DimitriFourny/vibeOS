//! Bounded-source stereo mixer, perceptual [`Volume`] curve, click-free ramps, and soft clipping.

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::math::{db_to_linear, round_f32};

/// Maximum number of concurrent mixer sources.
pub const MAX_SOURCES: usize = 16;

const SCRATCH_FRAMES: usize = 512;
const VOLUME_MAX_STEP: u8 = 100;
const DB_PER_STEP: f32 = 0.6;
const SOFT_CLIP_KNEE: f32 = 0.95;
const SOFT_CLIP_HEADROOM: f32 = 1.0 - SOFT_CLIP_KNEE;

/// Errors returned by [`Mixer`] operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MixError {
    /// Sample rate is zero or ramp duration is invalid/negative.
    InvalidConfig,
    /// All [`MAX_SOURCES`] mixer slots are currently occupied.
    TooManySources,
    /// Referenced [`SourceId`] is not active or has already been removed.
    UnknownSource,
    /// Stereo buffer length is not a multiple of 2.
    InvalidLength,
}

impl fmt::Display for MixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MixError::InvalidConfig => f.write_str("invalid mixer configuration"),
            MixError::TooManySources => f.write_str("mixer source table is full"),
            MixError::UnknownSource => f.write_str("unknown or inactive mixer source"),
            MixError::InvalidLength => f.write_str("stereo buffer length must be even"),
        }
    }
}

/// Opaque handle identifying a source slot inside a [`Mixer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceId {
    index: usize,
    generation: u32,
}

/// Perceptual volume control in uniform decibel steps (`0` = mute, `100` = `0.0 dB`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Volume(u8);

impl Volume {
    /// Complete silence (`0.0` linear gain).
    pub const MUTE: Self = Self(0);
    /// Unity gain (`0.0 dB`, `1.0` linear gain).
    pub const MAX: Self = Self(VOLUME_MAX_STEP);

    /// Creates a [`Volume`] from an integer step (`0..=100`, clamped).
    #[inline]
    pub const fn from_step(step: u8) -> Self {
        if step > VOLUME_MAX_STEP {
            Self(VOLUME_MAX_STEP)
        } else {
            Self(step)
        }
    }

    /// Quantizes a decibel value (`<= 0.0 dB`) to the nearest perceptual step.
    ///
    /// Values `<= -60.0 dB` (or NaN) map to [`Volume::MUTE`]; values `>= 0.0 dB` map to [`Volume::MAX`].
    pub fn from_db(db: f32) -> Self {
        if db.is_nan() || db <= -60.0 {
            return Self::MUTE;
        }
        if db >= 0.0 {
            return Self::MAX;
        }
        let steps_down = round_f32(-db / DB_PER_STEP) as i32;
        let step = (VOLUME_MAX_STEP as i32 - steps_down).clamp(1, VOLUME_MAX_STEP as i32);
        Self(step as u8)
    }

    /// Returns the integer step (`0..=100`).
    #[inline]
    pub const fn step(self) -> u8 {
        self.0
    }

    /// Returns `true` if the volume is muted (`step == 0`).
    #[inline]
    pub const fn is_muted(self) -> bool {
        self.0 == 0
    }

    /// Returns the attenuation in dB, or `None` when muted.
    #[inline]
    pub fn db(self) -> Option<f32> {
        if self.0 == 0 {
            None
        } else {
            Some(-DB_PER_STEP * ((VOLUME_MAX_STEP - self.0) as f32))
        }
    }

    /// Converts this perceptual volume step to a linear amplitude multiplier in `[0.0, 1.0]`.
    #[inline]
    pub fn gain(self) -> f32 {
        match self.0 {
            0 => 0.0,
            VOLUME_MAX_STEP => 1.0,
            s => db_to_linear(-DB_PER_STEP * ((VOLUME_MAX_STEP - s) as f32)),
        }
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self::MAX
    }
}

/// Per-sample linear gain ramp bounding step size to prevent audible clicks.
#[derive(Clone, Copy, Debug)]
pub struct GainRamp {
    current: f32,
    target: f32,
    max_step: f32,
}

impl GainRamp {
    /// Creates a ramp starting at `initial` with at most `1.0 / ramp_frames` change per frame.
    pub fn new(initial: f32, ramp_frames: u32) -> Self {
        let frames = ramp_frames.max(1);
        let init = if initial.is_nan() {
            0.0
        } else {
            initial.clamp(0.0, 1.0)
        };
        Self {
            current: init,
            target: init,
            max_step: 1.0 / (frames as f32),
        }
    }

    /// Sets a new target gain in `[0.0, 1.0]`.
    #[inline]
    pub fn set_target(&mut self, target: f32) {
        self.target = if target.is_nan() {
            0.0
        } else {
            target.clamp(0.0, 1.0)
        };
    }

    /// Returns the current gain value.
    #[inline]
    pub const fn current(&self) -> f32 {
        self.current
    }

    /// Returns the target gain value.
    #[inline]
    pub const fn target(&self) -> f32 {
        self.target
    }

    /// Maximum gain delta permitted on any single frame.
    #[inline]
    pub const fn max_step(&self) -> f32 {
        self.max_step
    }

    /// Returns `true` when `current == target`.
    #[inline]
    pub fn is_settled(&self) -> bool {
        self.current == self.target
    }

    /// Advances the ramp by one frame and returns the gain to apply.
    #[inline]
    pub fn next_gain(&mut self) -> f32 {
        let diff = self.target - self.current;
        if diff.abs() <= self.max_step {
            self.current = self.target;
        } else if diff > 0.0 {
            self.current += self.max_step;
        } else {
            self.current -= self.max_step;
        }
        self.current
    }
}

/// Smooth `C^1` knee soft-clipper guaranteeing output stays strictly within `[-1.0, 1.0]`.
///
/// Signals with `|x| <= 0.95` pass untouched (unity gain, zero distortion); peaks above `0.95`
/// smoothly compress toward `±1.0` without wrapping.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    if x.is_nan() {
        return 0.0;
    }
    let a = x.abs();
    if a <= SOFT_CLIP_KNEE {
        return x;
    }
    if !a.is_finite() {
        return x.signum();
    }
    let d = (a - SOFT_CLIP_KNEE) / SOFT_CLIP_HEADROOM;
    x.signum() * (SOFT_CLIP_KNEE + SOFT_CLIP_HEADROOM * (d / (1.0 + d)))
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    occupied: bool,
    stopping: bool,
    generation: u32,
    volume: Volume,
    pan: f32,
    left: GainRamp,
    right: GainRamp,
}

impl Slot {
    fn empty() -> Self {
        Self {
            occupied: false,
            stopping: false,
            generation: 0,
            volume: Volume::MUTE,
            pan: 0.0,
            left: GainRamp::new(0.0, 1),
            right: GainRamp::new(0.0, 1),
        }
    }

    fn update_targets(&mut self) {
        if self.stopping {
            self.left.set_target(0.0);
            self.right.set_target(0.0);
            return;
        }
        let g = self.volume.gain();
        let l_pan = (1.0 - self.pan).min(1.0);
        let r_pan = (1.0 + self.pan).min(1.0);
        self.left.set_target(g * l_pan);
        self.right.set_target(g * r_pan);
    }
}

/// Bounded-source interleaved stereo mixer with perceptual volume, panning, click-free
/// gain ramps, and soft clipping.
#[derive(Clone, Debug)]
pub struct Mixer {
    sample_rate: u32,
    ramp_frames: u32,
    master_volume: Volume,
    master_ramp: GainRamp,
    slots: [Slot; MAX_SOURCES],
    scratch: Vec<f32>,
}

impl Mixer {
    /// Creates a new stereo mixer running at `sample_rate` Hz with `ramp_ms` ms gain ramps.
    pub fn new(sample_rate: u32, ramp_ms: f32) -> Result<Self, MixError> {
        if sample_rate == 0 || !ramp_ms.is_finite() || ramp_ms < 0.0 {
            return Err(MixError::InvalidConfig);
        }
        let ramp_frames = round_f32((sample_rate as f32) * (ramp_ms / 1000.0)).max(1.0) as u32;
        Ok(Self {
            sample_rate,
            ramp_frames,
            master_volume: Volume::MAX,
            master_ramp: GainRamp::new(1.0, ramp_frames),
            slots: [Slot::empty(); MAX_SOURCES],
            scratch: vec![0.0f32; SCRATCH_FRAMES * 2],
        })
    }

    /// Sample rate in Hz.
    #[inline]
    pub const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Number of frames spanned by a full `0.0 <-> 1.0` gain ramp.
    #[inline]
    pub const fn ramp_frames(&self) -> u32 {
        self.ramp_frames
    }

    /// Number of currently occupied source slots (including sources fading out).
    pub fn active_count(&self) -> usize {
        self.slots.iter().filter(|s| s.occupied).count()
    }

    /// Sets the master output volume, ramping smoothly from the current level.
    pub fn set_master_volume(&mut self, volume: Volume) {
        self.master_volume = volume;
        self.master_ramp.set_target(volume.gain());
    }

    /// Returns the target master [`Volume`].
    #[inline]
    pub const fn master_volume(&self) -> Volume {
        self.master_volume
    }

    /// Returns the current master linear gain.
    #[inline]
    pub const fn current_master_gain(&self) -> f32 {
        self.master_ramp.current()
    }

    /// Allocates a source slot starting from `0.0` gain and ramping up to `(volume, pan)`.
    ///
    /// `pan` is clamped to `-1.0` (left) .. `+1.0` (right), with `0.0` centered at unity gain.
    pub fn add_source(&mut self, volume: Volume, pan: f32) -> Result<SourceId, MixError> {
        let clamped_pan = if pan.is_nan() {
            0.0
        } else {
            pan.clamp(-1.0, 1.0)
        };
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if !slot.occupied {
                slot.generation = slot.generation.wrapping_add(1);
                slot.occupied = true;
                slot.stopping = false;
                slot.volume = volume;
                slot.pan = clamped_pan;
                slot.left = GainRamp::new(0.0, self.ramp_frames);
                slot.right = GainRamp::new(0.0, self.ramp_frames);
                slot.update_targets();
                return Ok(SourceId {
                    index: idx,
                    generation: slot.generation,
                });
            }
        }
        Err(MixError::TooManySources)
    }

    fn slot_mut(&mut self, id: SourceId) -> Result<&mut Slot, MixError> {
        let slot = self.slots.get_mut(id.index).ok_or(MixError::UnknownSource)?;
        if !slot.occupied || slot.stopping || slot.generation != id.generation {
            return Err(MixError::UnknownSource);
        }
        Ok(slot)
    }

    /// Updates a source's volume with a click-free ramp.
    pub fn set_source_volume(&mut self, id: SourceId, volume: Volume) -> Result<(), MixError> {
        let slot = self.slot_mut(id)?;
        slot.volume = volume;
        slot.update_targets();
        Ok(())
    }

    /// Updates a source's stereo pan (`-1.0..=1.0`) with a click-free ramp.
    pub fn set_source_pan(&mut self, id: SourceId, pan: f32) -> Result<(), MixError> {
        let clamped_pan = if pan.is_nan() {
            0.0
        } else {
            pan.clamp(-1.0, 1.0)
        };
        let slot = self.slot_mut(id)?;
        slot.pan = clamped_pan;
        slot.update_targets();
        Ok(())
    }

    /// Begins a click-free fade-out on `id`; the slot is reclaimed automatically once silent.
    pub fn remove_source(&mut self, id: SourceId) -> Result<(), MixError> {
        let slot = self.slot_mut(id)?;
        slot.stopping = true;
        slot.update_targets();
        Ok(())
    }

    /// Immediately frees `id` without fading out.
    pub fn remove_source_immediate(&mut self, id: SourceId) -> Result<(), MixError> {
        let slot = self.slots.get_mut(id.index).ok_or(MixError::UnknownSource)?;
        if !slot.occupied || slot.generation != id.generation {
            return Err(MixError::UnknownSource);
        }
        slot.occupied = false;
        slot.stopping = false;
        Ok(())
    }

    /// Returns the current `(left, right)` ramped gains of an active source.
    pub fn source_gains(&self, id: SourceId) -> Option<(f32, f32)> {
        let slot = self.slots.get(id.index)?;
        if slot.occupied && slot.generation == id.generation {
            Some((slot.left.current(), slot.right.current()))
        } else {
            None
        }
    }

    /// Mixes all active sources into `out_stereo` (interleaved `[L, R, ...]`).
    ///
    /// For each active source, `pull(id, buf)` is called with a stereo buffer up to
    /// `1024` floats and must return the number of interleaved `f32` samples written.
    /// Any remaining tail when a source returns fewer samples is treated as silence.
    pub fn mix(
        &mut self,
        out_stereo: &mut [f32],
        mut pull: impl FnMut(SourceId, &mut [f32]) -> usize,
    ) -> Result<(), MixError> {
        if !out_stereo.len().is_multiple_of(2) {
            return Err(MixError::InvalidLength);
        }

        let mut offset = 0usize;
        while offset < out_stereo.len() {
            let chunk_samples = (out_stereo.len() - offset).min(SCRATCH_FRAMES * 2);
            let chunk_frames = chunk_samples / 2;
            let out_chunk = &mut out_stereo[offset..offset + chunk_samples];
            out_chunk.fill(0.0);

            for idx in 0..MAX_SOURCES {
                if !self.slots[idx].occupied {
                    continue;
                }
                let id = SourceId {
                    index: idx,
                    generation: self.slots[idx].generation,
                };
                let buf = &mut self.scratch[..chunk_samples];
                let got = pull(id, buf).min(chunk_samples) & !1;
                if got < chunk_samples {
                    buf[got..].fill(0.0);
                }

                let slot = &mut self.slots[idx];
                for f in 0..chunk_frames {
                    let gl = slot.left.next_gain();
                    let gr = slot.right.next_gain();
                    let s_idx = f * 2;
                    out_chunk[s_idx] += buf[s_idx] * gl;
                    out_chunk[s_idx + 1] += buf[s_idx + 1] * gr;
                }

                if slot.stopping && slot.left.is_settled() && slot.right.is_settled() {
                    slot.occupied = false;
                    slot.stopping = false;
                }
            }

            for f in 0..chunk_frames {
                let m = self.master_ramp.next_gain();
                let s_idx = f * 2;
                out_chunk[s_idx] = soft_clip(out_chunk[s_idx] * m);
                out_chunk[s_idx + 1] = soft_clip(out_chunk[s_idx + 1] * m);
            }

            offset += chunk_samples;
        }

        Ok(())
    }

    /// Convenience helper that mixes a slice of `(SourceId, &[f32])` stereo buffers.
    pub fn mix_slices(
        &mut self,
        out_stereo: &mut [f32],
        sources: &[(SourceId, &[f32])],
    ) -> Result<(), MixError> {
        let mut cursors = [0usize; MAX_SOURCES];
        self.mix(out_stereo, |id, dst| {
            let Some((_, src)) = sources.iter().find(|(sid, _)| *sid == id) else {
                return 0;
            };
            let pos = cursors[id.index];
            let avail = src.len().saturating_sub(pos);
            let n = (avail.min(dst.len())) & !1;
            if n > 0 {
                dst[..n].copy_from_slice(&src[pos..pos + n]);
                cursors[id.index] = pos + n;
            }
            n
        })
    }
}
