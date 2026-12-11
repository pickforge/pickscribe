use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, StreamConfig};

pub const SAMPLE_RATE: u32 = 16_000;

/// Live input level (RMS of the latest buffer), stored as `f32` bits for the overlay.
pub type Level = Arc<AtomicU32>;

/// The microphone stays open only while a recording runs.
pub struct Recorder {
    stream: cpal::Stream,
    capture: Arc<Mutex<Capture>>,
}

/// The recording so far as 16 kHz mono, filled by the microphone callback.
struct Capture {
    pcm: Vec<f32>,
    resampler: Resampler,
    /// Scratch buffer reused for downmixing multi-channel input without allocating per callback.
    mono: Vec<f32>,
}

/// Reads the recording while it runs, so parts can be transcribed before the stop tap.
#[derive(Clone)]
pub struct Captured(Arc<Mutex<Capture>>);

impl Captured {
    /// The 16 kHz samples from index `from` on.
    pub fn since(&self, from: usize) -> Vec<f32> {
        let capture = self.0.lock().unwrap();
        capture
            .pcm
            .get(from..)
            .map(<[f32]>::to_vec)
            .unwrap_or_default()
    }
}

impl Recorder {
    pub fn start(level: Level, max_secs: u64) -> Result<Self> {
        let device = cpal::default_host()
            .default_input_device()
            .context("no microphone found")?;
        let wanted = StreamConfig {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            buffer_size: BufferSize::Default,
        };
        match Self::open(&device, wanted, Arc::clone(&level), max_secs) {
            Ok(recorder) => Ok(recorder),
            Err(_) => {
                let config = device
                    .default_input_config()
                    .context("microphone has no usable format")?
                    .config();
                Self::open(&device, config, level, max_secs)
            }
        }
    }

    fn open(
        device: &cpal::Device,
        config: StreamConfig,
        level: Level,
        max_secs: u64,
    ) -> Result<Self> {
        let capture = Arc::new(Mutex::new(Capture {
            pcm: Vec::new(),
            resampler: Resampler::new(config.sample_rate, SAMPLE_RATE),
            mono: Vec::new(),
        }));
        let sink = Arc::clone(&capture);
        let channels = usize::from(config.channels.max(1));
        let limit = u64::from(config.sample_rate) * max_secs;
        let stream = device.build_input_stream::<f32, _, _>(
            config,
            move |data, _| {
                if channels == 1 {
                    level.store(rms(data).to_bits(), Ordering::Relaxed);
                    let mut capture = sink.lock().unwrap();
                    let Capture { pcm, resampler, .. } = &mut *capture;
                    let room = usize::try_from(limit.saturating_sub(resampler.received))
                        .unwrap_or(usize::MAX);
                    resampler.push(&data[..data.len().min(room)], pcm);
                    return;
                }
                let mut capture = sink.lock().unwrap();
                let Capture {
                    pcm,
                    resampler,
                    mono,
                } = &mut *capture;
                mono.clear();
                mono.extend(
                    data.chunks(channels)
                        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32),
                );
                level.store(rms(mono).to_bits(), Ordering::Relaxed);
                let room =
                    usize::try_from(limit.saturating_sub(resampler.received)).unwrap_or(usize::MAX);
                resampler.push(&mono[..mono.len().min(room)], pcm);
            },
            |err| eprintln!("pickscribe: microphone error: {err}"),
            None,
        )?;
        stream.play()?;
        Ok(Self { stream, capture })
    }

    pub fn captured(&self) -> Captured {
        Captured(Arc::clone(&self.capture))
    }

    /// Closes the microphone and returns the recording as 16 kHz mono.
    pub fn finish(self) -> Vec<f32> {
        drop(self.stream);
        let mut capture = self.capture.lock().unwrap();
        let Capture { pcm, resampler, .. } = &mut *capture;
        resampler.finish(pcm);
        std::mem::take(pcm)
    }
}

pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

/// Loudest 100 ms window, used to skip recordings that hold no speech.
pub fn peak_window_rms(samples: &[f32]) -> f32 {
    samples
        .chunks(SAMPLE_RATE as usize / 10)
        .map(rms)
        .fold(0.0, f32::max)
}

/// Linear resampling in chunks. It keeps the position between chunks, so the output equals
/// resampling the whole recording at once, with no gap or repeat at chunk edges.
struct Resampler {
    step: f64,
    /// Input from index `base` on, which later output samples still need.
    pending: Vec<f32>,
    base: u64,
    received: u64,
    /// Index of the next output sample.
    next: u64,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self {
            step: f64::from(from) / f64::from(to),
            pending: Vec::new(),
            base: 0,
            received: 0,
            next: 0,
        }
    }

    fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.received += input.len() as u64;
        if self.step == 1.0 {
            out.extend_from_slice(input);
            self.next = self.received;
            return;
        }
        self.pending.extend_from_slice(input);
        // The last input sample may still pair with the next chunk.
        while self.position().1 + 1 < self.received {
            out.push(self.sample());
        }
        let needed = self.position().1.min(self.received) - self.base;
        self.pending
            .drain(..usize::try_from(needed).unwrap_or(usize::MAX));
        self.base += needed;
    }

    /// Adds the output samples that wait for input that will never come.
    fn finish(&mut self, out: &mut Vec<f32>) {
        while self.position().0 < self.received as f64 {
            out.push(self.sample());
        }
    }

    fn position(&self) -> (f64, u64) {
        let pos = self.next as f64 * self.step;
        (pos, pos as u64)
    }

    fn sample(&mut self) -> f32 {
        let (pos, index) = self.position();
        let at = |index: u64| {
            usize::try_from(index - self.base)
                .ok()
                .and_then(|i| self.pending.get(i).copied())
        };
        let current = at(index).unwrap_or_default();
        let next = at(index + 1).unwrap_or(current);
        let frac = (pos - index as f64) as f32;
        self.next += 1;
        current + (next - current) * frac
    }
}

/// The whole-buffer form of `Resampler`, for comparison.
#[cfg(test)]
fn resample(samples: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || samples.is_empty() {
        return samples.to_vec();
    }
    let step = f64::from(from) / f64::from(to);
    (0..)
        .map(|i| i as f64 * step)
        .take_while(|pos| *pos < samples.len() as f64)
        .map(|pos| {
            let index = pos as usize;
            let next = samples.get(index + 1).copied().unwrap_or(samples[index]);
            let frac = (pos - index as f64) as f32;
            samples[index] + (next - samples[index]) * frac
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_keeps_duration_and_shape() {
        let input: Vec<f32> = (0..48_000).map(|i| (i as f32 / 48_000.0).sin()).collect();
        let output = resample(&input, 48_000, SAMPLE_RATE);
        assert_eq!(output.len(), 16_000);
        assert!((output[8_000] - input[24_000]).abs() < 1e-4);
        assert_eq!(
            resample(&input[..10], SAMPLE_RATE, SAMPLE_RATE),
            &input[..10]
        );
    }

    #[test]
    fn chunked_resampling_equals_whole_buffer_resampling() {
        let input: Vec<f32> = (0..20_000).map(|i| (i as f32 * 0.013).sin()).collect();
        for rate in [44_100, 48_000, 22_050, 8_000, SAMPLE_RATE] {
            let whole = resample(&input, rate, SAMPLE_RATE);
            for chunk in [1, 7, 441, 480, 1_024, 4_801] {
                let mut resampler = Resampler::new(rate, SAMPLE_RATE);
                let mut out = Vec::new();
                for piece in input.chunks(chunk) {
                    resampler.push(piece, &mut out);
                }
                resampler.finish(&mut out);
                assert_eq!(out, whole, "{rate} Hz in chunks of {chunk}");
            }
        }
    }

    #[test]
    fn silence_has_no_peak_and_speech_does() {
        assert_eq!(peak_window_rms(&[0.0; 32_000]), 0.0);
        let mut audio = vec![0.0; 32_000];
        audio[16_000..17_600].fill(0.5);
        assert!((peak_window_rms(&audio) - 0.5).abs() < 1e-6);
    }
}
