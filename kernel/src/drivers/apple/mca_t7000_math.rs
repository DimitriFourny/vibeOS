//! Pure tone and frame calculations shared by the MCA2 driver and host tests.

pub const SAMPLE_RATE: u32 = 48_000;
pub const TONE_HZ: u32 = 440;
pub const TONE_SECONDS: u64 = 10;
pub const TONE_FRAMES: u64 = SAMPLE_RATE as u64 * TONE_SECONDS;
pub const FRAME_WORDS: u8 = 4;
pub const FRAME_CFG_8X16: u32 = 0x0f10_7000 | (1 << 2);
pub const FRAME_MASTER: u32 = 1;

pub const fn frame_config(run: bool) -> u32 {
    FRAME_CFG_8X16 | FRAME_MASTER | if run { 1 << 1 } else { 0 }
}

pub const fn phase_step(frequency: u32, sample_rate: u32) -> u32 {
    (((frequency as u64) << 32) / sample_rate as u64) as u32
}

pub fn sine_q15(phase: u32) -> i32 {
    let t = (phase as i32 >> 16) as i64;
    let y = (4 * t * (32768 - t.abs())) >> 15;
    let correction = (7373 * (((y * y.abs()) >> 15) - y)) >> 15;
    (y + correction).clamp(-32768, 32767) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tdm_8x16_frame_configuration_is_stable() {
        assert_eq!(FRAME_WORDS, 4);
        assert_eq!(frame_config(false), 0x0f10_7005);
        assert_eq!(frame_config(true), 0x0f10_7007);
    }

    #[test]
    fn tone_phase_and_samples_are_bounded() {
        assert_eq!(phase_step(TONE_HZ, SAMPLE_RATE), 39_370_533);
        assert_eq!(sine_q15(0), 0);
        assert!((32_000..=32767).contains(&sine_q15(0x4000_0000)));
        assert!((-32768..=-32_000).contains(&sine_q15(0xc000_0000)));
    }
}
