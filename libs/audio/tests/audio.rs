use std::time::Instant;

use vibe_audio::format::{
    convert_samples, f32_to_s16, f32_to_s16_dithered, f32_to_s24, f32_to_s32, f32_to_u8,
    s16_to_f32, s24_to_f32, s32_to_f32, u8_to_f32, DitherRng, SampleFormat, StreamFormat,
};
use vibe_audio::mix::{soft_clip, GainRamp, MixError, Mixer, Volume, MAX_SOURCES};
use vibe_audio::resample::{downmix_to_stereo, mono_to_stereo, stereo_to_mono, Resampler};
use vibe_audio::tone::{
    synthesize_sound, synthesize_sound_stereo, SoundSynth, SystemSound, ToneGenerator,
};
use vibe_audio::wav::{decode_wav, encode_wav, encode_wav_dithered, WavDecoder, WavError};

#[test]
fn format_golden_values_and_integer_roundtrips() {
    // U8 golden points & full 0..=255 roundtrip.
    assert_eq!(u8_to_f32(0), -1.0);
    assert_eq!(u8_to_f32(128), 0.0);
    assert_eq!(u8_to_f32(255), 127.0 / 128.0);
    assert_eq!(f32_to_u8(-1.5), 0);
    assert_eq!(f32_to_u8(1.0), 255);
    assert_eq!(f32_to_u8(f32::NAN), 128);
    for v in 0u8..=255 {
        assert_eq!(f32_to_u8(u8_to_f32(v)), v);
    }

    // S16LE golden points & exhaustive 16-bit roundtrip.
    assert_eq!(s16_to_f32(i16::MIN), -1.0);
    assert_eq!(s16_to_f32(0), 0.0);
    assert_eq!(s16_to_f32(16_384), 0.5);
    assert_eq!(s16_to_f32(-16_384), -0.5);
    assert_eq!(s16_to_f32(i16::MAX), 32_767.0 / 32_768.0);
    assert_eq!(f32_to_s16(1.0), i16::MAX);
    assert_eq!(f32_to_s16(2.0), i16::MAX);
    assert_eq!(f32_to_s16(-2.0), i16::MIN);
    assert_eq!(f32_to_s16(f32::NAN), 0);
    for v in i16::MIN..=i16::MAX {
        assert_eq!(f32_to_s16(s16_to_f32(v)), v);
    }

    // S24LE golden points & representative exact roundtrips.
    assert_eq!(s24_to_f32([0x00, 0x00, 0x80]), -1.0);
    assert_eq!(s24_to_f32([0x00, 0x00, 0x00]), 0.0);
    assert_eq!(s24_to_f32([0x00, 0x00, 0x40]), 0.5);
    assert_eq!(f32_to_s24(1.0), [0xFF, 0xFF, 0x7F]);
    assert_eq!(f32_to_s24(-1.0), [0x00, 0x00, 0x80]);
    for val in [-8_388_608i32, -4_194_304, -123_456, -1, 0, 1, 123_456, 4_194_304, 8_388_607] {
        let bytes = [val as u8, (val >> 8) as u8, (val >> 16) as u8];
        assert_eq!(f32_to_s24(s24_to_f32(bytes)), bytes);
    }

    // S32LE golden points & non-wrapping saturation.
    assert_eq!(s32_to_f32(i32::MIN), -1.0);
    assert_eq!(s32_to_f32(0), 0.0);
    assert_eq!(s32_to_f32(0x4000_0000), 0.5);
    assert_eq!(s32_to_f32(-0x4000_0000), -0.5);
    assert_eq!(f32_to_s32(-1.0), i32::MIN);
    assert_eq!(f32_to_s32(1.0), i32::MAX);
    assert_eq!(f32_to_s32(5.0), i32::MAX);
    assert_eq!(f32_to_s32(-5.0), i32::MIN);
    assert_eq!(f32_to_s32(0.5), 0x4000_0000);
    assert_eq!(f32_to_s32(f32::NAN), 0);

    // Direct buffer conversion golden path: U8 -> S16LE -> S24LE -> S16LE.
    let u8_in = [0u8, 64, 128, 192, 255];
    let mut s16_buf = [0u8; 10];
    let mut s24_buf = [0u8; 15];
    let mut s16_back = [0u8; 10];
    assert_eq!(
        convert_samples(SampleFormat::U8, &u8_in, SampleFormat::S16LE, &mut s16_buf, None).unwrap(),
        10
    );
    let expected_s16: Vec<i16> = vec![-32768, -16384, 0, 16384, 32512];
    for (i, &exp) in expected_s16.iter().enumerate() {
        let got = i16::from_le_bytes([s16_buf[i * 2], s16_buf[i * 2 + 1]]);
        assert_eq!(got, exp);
    }
    convert_samples(SampleFormat::S16LE, &s16_buf, SampleFormat::S24LE, &mut s24_buf, None).unwrap();
    convert_samples(SampleFormat::S24LE, &s24_buf, SampleFormat::S16LE, &mut s16_back, None).unwrap();
    assert_eq!(s16_buf, s16_back);
}

#[test]
fn tpdf_dither_clamps_and_has_zero_mean_without_global_state() {
    let mut rng_a = DitherRng::new(0x1234_5678_9abc_def0);
    let mut rng_b = DitherRng::new(0x1234_5678_9abc_def0);

    // Identical seeds produce identical sequences; no global state interference.
    for _ in 0..100 {
        assert_eq!(
            f32_to_s16_dithered(0.12345, &mut rng_a),
            f32_to_s16_dithered(0.12345, &mut rng_b)
        );
    }

    // Clamping at ±1.0 never wraps even with positive/negative dither.
    for _ in 0..10_000 {
        let hi = f32_to_s16_dithered(1.0, &mut rng_a);
        let lo = f32_to_s16_dithered(-1.0, &mut rng_a);
        assert!(hi >= 32766);
        assert!(lo <= -32767);
    }

    // Dithering silence stays in [-1, 1] LSB with near-zero mean.
    let mut sum = 0i64;
    let n = 20_000;
    for _ in 0..n {
        let s = f32_to_s16_dithered(0.0, &mut rng_a);
        assert!((-1..=1).contains(&s));
        sum += s as i64;
    }
    let mean = (sum as f64) / (n as f64);
    assert!(mean.abs() < 0.03, "unexpected TPDF mean bias: {mean}");
}

#[test]
fn wav_roundtrip_extensible_unknown_chunks_and_streaming() {
    let samples = vec![-1.0f32, -0.5, 0.0, 0.25, 0.5, 32767.0 / 32768.0];
    for &(fmt, ch) in &[
        (SampleFormat::U8, 1u8),
        (SampleFormat::S16LE, 2),
        (SampleFormat::S24LE, 3),
        (SampleFormat::S32LE, 2),
        (SampleFormat::F32LE, 2),
    ] {
        let sf = StreamFormat::new(48_000, ch, fmt).unwrap();
        let wav = encode_wav(sf, &samples).unwrap();
        let (dec_fmt, dec_samples) = decode_wav(&wav).unwrap();
        assert_eq!(dec_fmt, sf);
        assert_eq!(dec_samples.len(), samples.len());
        let tol = if fmt == SampleFormat::U8 {
            1.0 / 128.0 + 1e-6
        } else {
            1e-4
        };
        for (&a, &b) in samples.iter().zip(dec_samples.iter()) {
            assert!((a - b).abs() < tol, "mismatch for {fmt:?}: {a} vs {b}");
        }

        // Streamed decoding in tiny 1-byte and odd prime-sized pieces must match one-shot bit-for-bit.
        for &chunk_size in &[1usize, 3, 7, 17] {
            let mut dec = WavDecoder::new();
            let mut streamed = Vec::new();
            let mut scratch = [0.0f32; 5]; // deliberately odd scratch size
            let mut pos = 0;
            while pos < wav.len() {
                let end = (pos + chunk_size).min(wav.len());
                let mut slice = &wav[pos..end];
                loop {
                    let p = dec.decode(slice, &mut scratch).unwrap();
                    slice = &slice[p.consumed..];
                    streamed.extend_from_slice(&scratch[..p.produced]);
                    if p.consumed == 0 && p.produced == 0 {
                        break;
                    }
                    if p.done {
                        break;
                    }
                }
                pos = end;
            }
            dec.finish().unwrap();
            assert_eq!(
                streamed.iter().map(|x| x.to_bits()).collect::<Vec<_>>(),
                dec_samples.iter().map(|x| x.to_bits()).collect::<Vec<_>>()
            );
        }
    }

    // Dithered WAV encoding succeeds and decodes cleanly.
    let mut rng = DitherRng::new(7);
    let dithered_wav =
        encode_wav_dithered(StreamFormat::new(44_100, 1, SampleFormat::S16LE).unwrap(), &samples, &mut rng)
            .unwrap();
    let (_, dithered_dec) = decode_wav(&dithered_wav).unwrap();
    assert_eq!(dithered_dec.len(), samples.len());

    // Construct a WAV with odd-size unknown chunk ("JUNK" size 3 + 1 pad byte) and WAVE_FORMAT_EXTENSIBLE.
    let mut ext = Vec::new();
    ext.extend_from_slice(b"RIFF");
    let data_bytes = [0x00u8, 0x00, 0x00, 0x40]; // 2 samples S16LE: 0, 16384 (0.5)
    let riff_payload = 4 + (8 + 4) + (8 + 40) + (8 + data_bytes.len() as u32);
    ext.extend_from_slice(&riff_payload.to_le_bytes());
    ext.extend_from_slice(b"WAVE");
    ext.extend_from_slice(b"JUNK");
    ext.extend_from_slice(&3u32.to_le_bytes());
    ext.extend_from_slice(&[b'x', b'y', b'z', 0x00]); // 3 bytes + 1 pad byte
    ext.extend_from_slice(b"fmt ");
    ext.extend_from_slice(&40u32.to_le_bytes());
    ext.extend_from_slice(&0xFFFEu16.to_le_bytes()); // WAVE_FORMAT_EXTENSIBLE
    ext.extend_from_slice(&2u16.to_le_bytes()); // stereo
    ext.extend_from_slice(&48_000u32.to_le_bytes());
    ext.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
    ext.extend_from_slice(&4u16.to_le_bytes()); // block_align
    ext.extend_from_slice(&16u16.to_le_bytes()); // bits
    ext.extend_from_slice(&22u16.to_le_bytes()); // cbSize
    ext.extend_from_slice(&16u16.to_le_bytes()); // validBits
    ext.extend_from_slice(&3u32.to_le_bytes()); // channelMask
    ext.extend_from_slice(&[
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b,
        0x71,
    ]); // KSDATAFORMAT_SUBTYPE_PCM
    ext.extend_from_slice(b"data");
    ext.extend_from_slice(&(data_bytes.len() as u32).to_le_bytes());
    ext.extend_from_slice(&data_bytes);

    let (ext_fmt, ext_samples) = decode_wav(&ext).unwrap();
    assert_eq!(
        ext_fmt,
        StreamFormat::new(48_000, 2, SampleFormat::S16LE).unwrap()
    );
    assert_eq!(ext_samples, vec![0.0, 0.5]);
}

#[test]
fn wav_hostile_inputs_never_panic() {
    let valid = encode_wav(
        StreamFormat::new(48_000, 2, SampleFormat::S16LE).unwrap(),
        &[0.0, 0.0, 0.5, -0.5],
    )
    .unwrap();

    // 1. Truncated at every prefix length.
    for len in 0..valid.len() {
        assert!(decode_wav(&valid[..len]).is_err(), "truncated at {len}");
    }

    // 2. Data size past end of buffer & past RIFF size.
    let mut past_end = valid.clone();
    past_end[40..44].copy_from_slice(&0x1000_0000u32.to_le_bytes());
    assert!(matches!(decode_wav(&past_end), Err(WavError::Invalid(_))));

    // 3. Zero channels.
    let mut zero_ch = valid.clone();
    zero_ch[22..24].copy_from_slice(&0u16.to_le_bytes());
    assert!(decode_wav(&zero_ch).is_err());

    // 4. Huge sample rate.
    let mut huge_rate = valid.clone();
    huge_rate[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(decode_wav(&huge_rate).is_err());

    // 5. Huge fmt chunk size (no OOM, immediate error).
    let mut huge_fmt = valid.clone();
    huge_fmt[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(decode_wav(&huge_fmt).is_err());

    // 6. Unknown chunk with u32::MAX size (no u32 overflow / chunk loop).
    let mut overflow_chunk = Vec::new();
    overflow_chunk.extend_from_slice(b"RIFF");
    overflow_chunk.extend_from_slice(&100u32.to_le_bytes());
    overflow_chunk.extend_from_slice(b"WAVE");
    overflow_chunk.extend_from_slice(b"JUNK");
    overflow_chunk.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(decode_wav(&overflow_chunk).is_err());

    // 7. Chunk loop (> MAX_CHUNKS empty chunks).
    let mut many_chunks = Vec::new();
    many_chunks.extend_from_slice(b"RIFF");
    many_chunks.extend_from_slice(&(4 + 5000 * 8u32).to_le_bytes());
    many_chunks.extend_from_slice(b"WAVE");
    for _ in 0..5000 {
        many_chunks.extend_from_slice(b"JUNK");
        many_chunks.extend_from_slice(&0u32.to_le_bytes());
    }
    assert!(decode_wav(&many_chunks).is_err());

    // 8. Data chunk before fmt chunk.
    let mut data_first = Vec::new();
    data_first.extend_from_slice(b"RIFF");
    data_first.extend_from_slice(&20u32.to_le_bytes());
    data_first.extend_from_slice(b"WAVE");
    data_first.extend_from_slice(b"data");
    data_first.extend_from_slice(&0u32.to_le_bytes());
    assert!(decode_wav(&data_first).is_err());

    // 9. Unaligned data size for stereo S16LE (frame = 4 bytes, data = 3 bytes).
    let mut unaligned = valid.clone();
    unaligned[40..44].copy_from_slice(&3u32.to_le_bytes());
    assert!(decode_wav(&unaligned).is_err());
}

fn rms(slice: &[f32]) -> f64 {
    let sum: f64 = slice.iter().map(|&x| (x as f64) * (x as f64)).sum();
    (sum / (slice.len() as f64)).sqrt()
}

fn count_positive_zero_crossings(slice: &[f32]) -> usize {
    let mut count = 0usize;
    for w in slice.windows(2) {
        if w[0] <= 0.0 && w[1] > 0.0 {
            count += 1;
        }
    }
    count
}

#[test]
fn resampler_44100_to_48000_sine_frequency_level_and_chunk_exactness() {
    let mut tone = ToneGenerator::new(44_100, 1000.0, 0.8).unwrap();
    let mut input = vec![0.0f32; 44_100 * 2];
    tone.generate_stereo(&mut input).unwrap();

    let mut r_oneshot = Resampler::new(44_100, 48_000, 2).unwrap();
    let oneshot = r_oneshot.process_all(&input).unwrap();
    assert_eq!(oneshot.len(), 48_000 * 2);

    // Steady-state middle 80% avoids startup/tail filter edges.
    let start = 4800;
    let end = 48_000 - 4800;
    let left_mid: Vec<f32> = oneshot[start * 2..end * 2]
        .iter()
        .step_by(2)
        .copied()
        .collect();
    let crossings = count_positive_zero_crossings(&left_mid);
    let expected_cycles = 1000.0 * ((end - start) as f64 / 48_000.0);
    assert!(
        ((crossings as f64) - expected_cycles).abs() <= 1.0,
        "zero crossings {crossings} vs expected {expected_cycles}"
    );

    let in_left_mid: Vec<f32> = input[4410 * 2..(44_100 - 4410) * 2]
        .iter()
        .step_by(2)
        .copied()
        .collect();
    let level_db = 20.0 * (rms(&left_mid) / rms(&in_left_mid)).log10();
    assert!(
        level_db.abs() < 0.1,
        "level drift {level_db:.4} dB exceeds 0.1 dB"
    );

    // Chunked streaming with irregular input and output chunks must match one-shot bit-for-bit.
    let mut r_chunked = Resampler::new(44_100, 48_000, 2).unwrap();
    let mut chunked = Vec::new();
    let in_chunk_frames = [1usize, 3, 7, 19, 101, 513];
    let mut in_pos = 0usize;
    let mut step = 0usize;
    let mut out_buf = [0.0f32; 14]; // 7 stereo frames per output drain

    while in_pos < input.len() {
        let frames = in_chunk_frames[step % in_chunk_frames.len()];
        step += 1;
        let end = (in_pos + frames * 2).min(input.len());
        let mut slice = &input[in_pos..end];
        while !slice.is_empty() {
            let p = r_chunked.process(slice, &mut out_buf).unwrap();
            slice = &slice[p.consumed..];
            chunked.extend_from_slice(&out_buf[..p.produced]);
            if p.consumed == 0 && p.produced == 0 {
                break;
            }
        }
        in_pos = end;
    }
    loop {
        let p = r_chunked.flush(&mut out_buf).unwrap();
        chunked.extend_from_slice(&out_buf[..p.produced]);
        if p.produced == 0 {
            break;
        }
    }

    assert_eq!(chunked.len(), oneshot.len());
    for (i, (&a, &b)) in chunked.iter().zip(oneshot.iter()).enumerate() {
        assert_eq!(
            a.to_bits(),
            b.to_bits(),
            "chunked vs one-shot bit mismatch at sample {i}"
        );
    }
}

#[test]
fn resampler_alias_rejection_and_arbitrary_rates() {
    // 1. Downsampling 48000 -> 44100: a 23 kHz tone (above 22.05 kHz Nyquist) must be strongly attenuated.
    let mut high_tone = ToneGenerator::new(48_000, 23_000.0, 1.0).unwrap();
    let mut src = vec![0.0f32; 48_000];
    high_tone.generate(&mut src);

    let mut down = Resampler::new(48_000, 44_100, 1).unwrap();
    let dst = down.process_all(&src).unwrap();
    assert_eq!(dst.len(), 44_100);
    let mid = &dst[4410..44_100 - 4410];
    let rejection_db = 20.0 * (rms(mid) / rms(&src[4800..48_000 - 4800])).log10();
    assert!(
        rejection_db < -60.0,
        "23 kHz alias rejection {rejection_db:.2} dB is worse than -60 dB"
    );

    // 2. Upsampling 44100 -> 48000: a 19 kHz tone preserves fundamental and rejects 25.1 kHz image (folded to 22.9 kHz).
    let mut tone_19k = ToneGenerator::new(44_100, 19_000.0, 1.0).unwrap();
    let mut src_up = vec![0.0f32; 44_100];
    tone_19k.generate(&mut src_up);
    let mut up = Resampler::new(44_100, 48_000, 1).unwrap();
    let dst_up = up.process_all(&src_up).unwrap();
    let mid_up = &dst_up[4800..48_000 - 4800];
    let dft_mag = |freq: f64| -> f64 {
        let mut re = 0.0f64;
        let mut im = 0.0f64;
        for (i, &x) in mid_up.iter().enumerate() {
            let a = core::f64::consts::TAU * freq * (i as f64) / 48_000.0;
            re += (x as f64) * a.cos();
            im -= (x as f64) * a.sin();
        }
        (re * re + im * im).sqrt() / (mid_up.len() as f64)
    };
    let fund = dft_mag(19_000.0);
    let image = dft_mag(22_900.0); // 44100 - 19000 = 25100 Hz aliases around 24000 Hz to 22900 Hz
    let image_db = 20.0 * (image / fund).log10();
    assert!(
        image_db < -60.0,
        "19 kHz upsampling image rejection {image_db:.2} dB is worse than -60 dB"
    );

    // 3. Interpolated-phase fallback (non-reduced rate pair) + extreme downsampling 192k -> 8k.
    let mut r_odd = Resampler::new(44_100, 48_001, 1).unwrap();
    let out_odd = r_odd.process_all(&src_up[..4410]).unwrap();
    assert!(!out_odd.is_empty());

    let mut r_extreme = Resampler::new(192_000, 8_000, 2).unwrap();
    let out_ext = r_extreme.process_all(&vec![0.25f32; 19_200 * 2]).unwrap();
    assert_eq!(out_ext.len(), 800 * 2);

    // Out-of-range rates rejected.
    assert!(Resampler::new(7_999, 48_000, 2).is_err());
    assert!(Resampler::new(48_000, 192_001, 2).is_err());
}

#[test]
fn channel_mapping_and_surround_downmix() {
    let mono = [0.25f32, -0.5, 0.75];
    let mut stereo = [0.0f32; 6];
    assert_eq!(mono_to_stereo(&mono, &mut stereo).unwrap(), 6);
    assert_eq!(stereo, [0.25, 0.25, -0.5, -0.5, 0.75, 0.75]);

    let mut mono_back = [0.0f32; 3];
    assert_eq!(stereo_to_mono(&stereo, &mut mono_back).unwrap(), 3);
    assert_eq!(mono_back, mono);

    // 7.1 surround downmix (8 channels -> stereo).
    let frame_7_1 = [0.5f32, -0.5, 0.2, 0.4, 0.1, -0.1, 0.1, -0.1];
    let mut out = [0.0f32; 2];
    assert_eq!(downmix_to_stereo(&frame_7_1, 8, &mut out).unwrap(), 2);
    let c_lfe = core::f32::consts::FRAC_1_SQRT_2 * 0.2 + 0.5 * 0.4;
    let exp_l = 0.5 + c_lfe + core::f32::consts::FRAC_1_SQRT_2 * 0.2;
    let exp_r = -0.5 + c_lfe + core::f32::consts::FRAC_1_SQRT_2 * -0.2;
    assert!((out[0] - exp_l).abs() < 1e-6);
    assert!((out[1] - exp_r).abs() < 1e-6);
}

#[test]
fn mixer_soft_clip_never_wraps_and_ramps_are_bounded() {
    // 1. Volume perceptual curve: 0 = mute, monotonic, 100 = unity.
    assert_eq!(Volume::MUTE.gain(), 0.0);
    assert!(Volume::MUTE.is_muted());
    assert_eq!(Volume::MAX.gain(), 1.0);
    let mut prev = 0.0f32;
    for step in 1..=100 {
        let g = Volume::from_step(step).gain();
        assert!(g > prev, "non-monotonic volume at step {step}");
        prev = g;
    }

    // 2. GainRamp never steps larger than 1 / ramp_frames.
    let mut ramp = GainRamp::new(0.0, 240);
    let max_step = ramp.max_step();
    ramp.set_target(1.0);
    let mut prev_g = ramp.current();
    for i in 0..300 {
        let g = ramp.next_gain();
        assert!(
            (g - prev_g).abs() <= max_step + 1e-7,
            "step too large up at {i}: {} -> {}",
            prev_g,
            g
        );
        prev_g = g;
        if i == 100 {
            ramp.set_target(0.25);
        }
        if i == 150 {
            ramp.set_target(0.0);
        }
    }
    assert_eq!(ramp.current(), 0.0);

    // 3. Two full-scale sources never wrap and remain strictly in [-1.0, 1.0].
    let mut mixer = Mixer::new(48_000, 5.0).unwrap();
    let s1 = mixer.add_source(Volume::MAX, 0.0).unwrap();
    let s2 = mixer.add_source(Volume::MAX, 0.0).unwrap();

    let n_frames = 1024;
    let pos_full = vec![1.0f32; n_frames * 2];
    let neg_full = vec![-1.0f32; n_frames * 2];
    let mut out = vec![0.0f32; n_frames * 2];

    mixer
        .mix_slices(&mut out, &[(s1, &pos_full), (s2, &pos_full)])
        .unwrap();
    for (i, &x) in out.iter().enumerate() {
        assert!(
            (-1.0..=1.0).contains(&x) && x.is_finite(),
            "positive sum out of bounds at {i}: {x}"
        );
    }
    assert!(out[out.len() - 1] > 0.95 && out[out.len() - 1] < 1.0);

    mixer
        .mix_slices(&mut out, &[(s1, &neg_full), (s2, &neg_full)])
        .unwrap();
    for (i, &x) in out.iter().enumerate() {
        assert!(
            (-1.0..=1.0).contains(&x) && x.is_finite(),
            "negative sum out of bounds at {i}: {x}"
        );
    }
    assert!(out[out.len() - 1] < -0.95 && out[out.len() - 1] > -1.0);

    // 4. Ramp step check through Mixer::source_gains over fade-in, change, and fade-out.
    let mut mixer2 = Mixer::new(48_000, 5.0).unwrap();
    let id = mixer2.add_source(Volume::MAX, 0.0).unwrap();
    let allowed = 1.0 / (mixer2.ramp_frames() as f32) + 1e-6;
    let mut one_frame = [0.0f32; 2];
    let mut last_l = 0.0f32;
    for f in 0..800 {
        if f == 300 {
            mixer2.set_source_volume(id, Volume::from_step(50)).unwrap();
        }
        if f == 500 {
            mixer2.remove_source(id).unwrap();
        }
        mixer2
            .mix(&mut one_frame, |_, dst| {
                dst.fill(1.0);
                2
            })
            .unwrap();
        if let Some((gl, _)) = mixer2.source_gains(id) {
            assert!(
                (gl - last_l).abs() <= allowed,
                "mixer ramp jump at frame {f}: {last_l} -> {gl} (max {allowed})"
            );
            last_l = gl;
        } else {
            assert!(last_l <= allowed, "source vanished before settling to 0: {last_l}");
            last_l = 0.0;
        }
    }
    assert_eq!(mixer2.active_count(), 0);

    // 5. Bounded MAX_SOURCES check + soft_clip properties.
    let mut full_mixer = Mixer::new(48_000, 2.0).unwrap();
    for _ in 0..MAX_SOURCES {
        full_mixer.add_source(Volume::MAX, 0.0).unwrap();
    }
    assert_eq!(
        full_mixer.add_source(Volume::MAX, 0.0),
        Err(MixError::TooManySources)
    );
    assert_eq!(soft_clip(0.5), 0.5);
    assert_eq!(soft_clip(f32::NAN), 0.0);
}

#[test]
fn tone_phase_continuous_and_system_sounds_valid() {
    // Phase continuity across chunked calls and frequency change.
    let mut g_one = ToneGenerator::new(48_000, 1000.0, 0.5).unwrap();
    let mut one = vec![0.0f32; 500];
    g_one.generate(&mut one);

    let mut g_chunk = ToneGenerator::new(48_000, 1000.0, 0.5).unwrap();
    let mut chunked = vec![0.0f32; 500];
    g_chunk.generate(&mut chunked[..13]);
    g_chunk.generate(&mut chunked[13..197]);
    g_chunk.generate(&mut chunked[197..]);
    assert_eq!(one, chunked);

    // Frequency transition has no jump discontinuity.
    let prev = g_chunk.next_sample();
    g_chunk.set_frequency(2000.0).unwrap();
    let next = g_chunk.next_sample();
    let max_step = 0.5 * (core::f32::consts::TAU * 2000.0 / 48_000.0) + 1e-4;
    assert!((next - prev).abs() <= max_step);

    // System sounds synthesize cleanly, stay within [-1, 1], and stream identically.
    for &sound in &[
        SystemSound::Click,
        SystemSound::Notification,
        SystemSound::ErrorBeep,
    ] {
        let mono = synthesize_sound(sound, 48_000).unwrap();
        let stereo = synthesize_sound_stereo(sound, 48_000).unwrap();
        assert!(!mono.is_empty());
        assert_eq!(stereo.len(), mono.len() * 2);
        assert!(mono[0].abs() < 1e-4, "non-zero start in {sound:?}");
        assert!(
            mono[mono.len() - 1].abs() < 0.05,
            "abrupt end in {sound:?}: {}",
            mono[mono.len() - 1]
        );
        for &s in &mono {
            assert!((-1.0..=1.0).contains(&s) && s.is_finite());
        }

        let mut synth = SoundSynth::new(sound, 48_000).unwrap();
        let mut streamed = Vec::new();
        let mut buf = [0.0f32; 37];
        while !synth.is_finished() {
            let n = synth.generate(&mut buf);
            streamed.extend_from_slice(&buf[..n]);
        }
        assert_eq!(streamed, mono);
    }
}

#[test]
#[ignore]
fn bench_resample_44100_to_48000_stereo() {
    let mut tone = ToneGenerator::new(44_100, 1000.0, 0.8).unwrap();
    let mut input = vec![0.0f32; 44_100 * 2];
    tone.generate_stereo(&mut input).unwrap();

    let mut resampler = Resampler::new(44_100, 48_000, 2).unwrap();
    let mut output = vec![0.0f32; resampler.max_output_len(input.len())];

    let iterations = 100u64;
    let start = Instant::now();
    let mut total_out_samples = 0u64;
    for _ in 0..iterations {
        resampler.reset();
        let p = resampler.process(&input, &mut output).unwrap();
        let f = resampler.flush(&mut output[p.produced..]).unwrap();
        total_out_samples += (p.produced + f.produced) as u64;
    }
    let elapsed = start.elapsed().as_secs_f64();
    let samples_per_sec = (total_out_samples as f64) / elapsed;
    eprintln!(
        "resample 44100->48000 stereo: {total_out_samples} samples in {elapsed:.4} s ({:.2} Msamples/s)",
        samples_per_sec / 1e6
    );
}
