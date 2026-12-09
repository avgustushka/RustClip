use std::f32::consts::TAU;

#[cfg_attr(not(windows), allow(dead_code))]
pub const CHIME_SAMPLE_RATE: u32 = 48_000;
#[cfg_attr(not(windows), allow(dead_code))]
const CHIME_DURATION_MS: u32 = 150;

/// Synthesizes a soft ~150 ms major-triad chime in memory (zero `.wav` assets required).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn synthesize_save_chime(sample_rate: u32) -> Vec<f32> {
    let total_samples = (sample_rate as usize * CHIME_DURATION_MS as usize) / 1000;
    let mut samples = Vec::with_capacity(total_samples);

    let fade_in_len = (total_samples / 12).max(1);
    for i in 0..total_samples {
        let t = i as f32 / sample_rate as f32;
        // Soft C6 + E6 + G6 triad
        let raw = 0.50 * (TAU * 1046.5 * t).sin()
            + 0.32 * (TAU * 1318.5 * t).sin()
            + 0.18 * (TAU * 1568.0 * t).sin();

        let fade_in = if i < fade_in_len {
            i as f32 / fade_in_len as f32
        } else {
            1.0
        };
        let progress = i as f32 / total_samples.max(1) as f32;
        let fade_out = (1.0 - progress).powf(1.8);

        samples.push(raw * 0.22 * fade_in * fade_out);
    }

    samples
}

/// Plays the synthesized clip-saved chime asynchronously without blocking the caller.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn play_save_chime_async() {
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("rustclip-chime".to_string())
            .spawn(|| {
                use rodio::buffer::SamplesBuffer;
                use rodio::{OutputStream, Sink};

                let Ok((_stream, handle)) = OutputStream::try_default() else {
                    tracing::debug!("no audio output device available for save chime");
                    return;
                };
                let Ok(sink) = Sink::try_new(&handle) else {
                    return;
                };

                let samples = synthesize_save_chime(CHIME_SAMPLE_RATE);
                sink.append(SamplesBuffer::new(1, CHIME_SAMPLE_RATE, samples));
                sink.sleep_until_end();
            })
            .ok();
    }
    #[cfg(not(windows))]
    {
        tracing::debug!("save chime playback skipped on non-Windows host");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesized_chime_has_expected_length_and_smooth_envelope() {
        let samples = synthesize_save_chime(CHIME_SAMPLE_RATE);
        assert_eq!(samples.len(), 7_200);
        assert!(samples[0].abs() < 1e-6);
        assert!(samples.last().copied().unwrap_or(1.0).abs() < 1e-3);
        let peak = samples.iter().copied().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.05 && peak <= 0.25);
    }
}
