//! Tracks how loud a recording is, 30 ms at a time, to find the pauses where a dictation can
//! be cut into parts that are transcribed while the user keeps speaking.

use crate::audio::SAMPLE_RATE;

pub const FRAME: usize = 480;

/// A part is at least this long before a pause may end it, since short parts lose context.
const MIN_PART: usize = 4 * SAMPLE_RATE as usize;
/// A part with no pause is cut at its quietest moment after this long, inside Whisper's 30 s
/// window.
const MAX_PART: usize = 25 * SAMPLE_RATE as usize;
/// A pause of at least 500 ms ends a part.
const PAUSE_FRAMES: usize = 17;
/// This much quiet after speech makes the tail worth transcribing ahead of time.
const SETTLED_FRAMES: usize = 10;
/// The quiet kept around trimmed speech.
const PADDING: usize = 6_400;
/// A recording with nothing louder than this is silence, even with no contrast in it.
const SILENCE: f32 = -50.0;

#[derive(Default)]
pub struct SpeechLevels {
    levels: Vec<f32>,
}

impl SpeechLevels {
    /// Measures the complete frames of `audio` that are not measured yet.
    pub fn add(&mut self, audio: &[f32]) {
        let mut start = self.levels.len() * FRAME;
        while start + FRAME <= audio.len() {
            let sum: f32 = audio[start..start + FRAME].iter().map(|s| s * s).sum();
            self.levels
                .push(10.0 * (sum / FRAME as f32 + 1e-10).log10());
            start += FRAME;
        }
    }

    /// The samples measured so far.
    pub fn measured(&self) -> usize {
        self.levels.len() * FRAME
    }

    /// The loudness between silence and speech in this recording, in dB, or `None` when the
    /// two are too close to tell apart, as in loud noise or a recording with no pause. A quiet
    /// recording with no contrast is all silence so far.
    pub fn threshold(&self) -> Option<f32> {
        self.above_quiet(12.0)
    }

    /// The loudness below which audio is left out of what Whisper hears. It is lower than
    /// `threshold`, so a soft last phrase is kept even over a noisy room: a cut in the wrong
    /// place costs little, but trimmed speech is lost text.
    fn floor(&self) -> Option<f32> {
        self.above_quiet(6.0)
    }

    fn above_quiet(&self, margin: f32) -> Option<f32> {
        if self.levels.len() < 33 {
            return None;
        }
        let mut sorted = self.levels.clone();
        sorted.sort_by(f32::total_cmp);
        let quiet = sorted[sorted.len() / 10];
        let loud = sorted[sorted.len() * 9 / 10];
        if loud - quiet < 15.0 {
            return (loud < SILENCE).then_some(SILENCE);
        }
        Some((quiet + margin).min(loud - 10.0))
    }

    /// Where to end the part that starts at sample `start`, or `None` to keep listening. A
    /// part ends in the middle of the first long pause after `MIN_PART`, or at its quietest
    /// moment once it reaches `MAX_PART`.
    pub fn cut(&self, start: usize) -> Option<usize> {
        let first = start / FRAME;
        let len = self.levels.len();
        if len.saturating_sub(first) * FRAME < MIN_PART {
            return None;
        }
        if let Some(threshold) = self.threshold() {
            let mut quiet = 0;
            let levels = self.levels.iter().enumerate();
            for (i, level) in levels.skip(first + MIN_PART / FRAME) {
                quiet = if *level < threshold { quiet + 1 } else { 0 };
                if quiet == PAUSE_FRAMES {
                    return Some((i + 1 - PAUSE_FRAMES / 2) * FRAME);
                }
            }
        }
        if (len - first) * FRAME < MAX_PART {
            return None;
        }
        Some(self.quietest(first + MIN_PART / FRAME, len) * FRAME)
    }

    /// The speech in samples `start` to `end`, with a little quiet kept around it, or `None`
    /// when that span is silent. Without a clear threshold, the whole span counts as speech.
    pub fn speech(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        let Some(threshold) = self.floor() else {
            return Some((start, end));
        };
        let last = (end / FRAME).min(self.levels.len());
        let mut span: Option<(usize, usize)> = None;
        let levels = self.levels.iter().enumerate().take(last);
        for (i, level) in levels.skip(start / FRAME) {
            if *level >= threshold {
                span = Some((span.map_or(i, |(from, _)| from), i + 1));
            }
        }
        let (from, to) = span?;
        let speech_end = if to == last {
            end
        } else {
            to * FRAME + PADDING
        };
        Some((
            (from * FRAME).saturating_sub(PADDING).max(start),
            speech_end.min(end),
        ))
    }

    /// Whether the frames that touch samples `start` to `end` hold speech. Without a clear
    /// threshold, any measured frame counts as speech.
    pub fn has_speech(&self, start: usize, end: usize) -> bool {
        let from = start / FRAME;
        let to = end.div_ceil(FRAME).min(self.levels.len());
        if from >= to {
            return false;
        }
        self.floor()
            .is_none_or(|threshold| self.levels[from..to].iter().any(|l| *l >= threshold))
    }

    /// Whether speech came after sample `since` and at least 300 ms of quiet follows it now.
    pub fn settled(&self, since: usize) -> bool {
        let Some(threshold) = self.threshold() else {
            return false;
        };
        let Some(quiet_from) = self.levels.len().checked_sub(SETTLED_FRAMES) else {
            return false;
        };
        self.levels[quiet_from..].iter().all(|l| *l < threshold)
            && self
                .levels
                .get(since / FRAME..quiet_from)
                .is_some_and(|spoken| spoken.iter().any(|l| *l >= threshold))
    }

    /// The middle of the quietest 300 ms between frames `from` and `to`.
    fn quietest(&self, from: usize, to: usize) -> usize {
        const WINDOW: usize = 10;
        let mut best = from;
        let mut best_sum = f32::INFINITY;
        let mut sum = 0.0;
        for i in from..to {
            sum += self.levels[i];
            if i - from >= WINDOW {
                sum -= self.levels[i - WINDOW];
            }
            if i - from + 1 >= WINDOW && sum < best_sum {
                best_sum = sum;
                best = i + 1 - WINDOW;
            }
        }
        best + WINDOW / 2
    }
}

/// Builds test audio from (seconds, loud) spans: loud spans are a tone near -20 dB, quiet ones
/// a noise floor near -65 dB.
#[cfg(test)]
pub fn recording(spans: &[(f32, bool)]) -> Vec<f32> {
    let mut seed: u32 = 1;
    let mut noise = move || {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
    };
    let rate = SAMPLE_RATE as f32;
    let mut samples = Vec::new();
    for &(seconds, loud) in spans {
        for i in 0..(seconds * rate) as usize {
            let floor = noise() * 0.002;
            let tone = 0.14 * (std::f32::consts::TAU * 220.0 * i as f32 / rate).sin();
            samples.push(if loud { tone + floor } else { floor });
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = SAMPLE_RATE as f32;

    fn measure(audio: &[f32]) -> SpeechLevels {
        let mut levels = SpeechLevels::default();
        levels.add(audio);
        levels
    }

    fn seconds(samples: usize) -> f32 {
        samples as f32 / RATE
    }

    #[test]
    fn cuts_in_the_middle_of_the_first_long_pause_after_four_seconds() {
        let audio = recording(&[
            (0.5, false),
            (3.0, true),
            (0.8, false),
            (2.0, true),
            (1.0, false),
            (2.0, true),
        ]);
        // The first pause starts before four seconds and has under 500 ms left after it. The
        // second runs from 6.3 s, and the cut lands 270 ms into it once 510 ms have passed.
        let cut = measure(&audio).cut(0).unwrap();
        assert!((seconds(cut) - 6.57).abs() < 0.05, "{}", seconds(cut));
    }

    #[test]
    fn keeps_listening_through_short_gaps_and_before_four_seconds() {
        let audio = recording(&[
            (2.0, true),
            (1.0, false),
            (1.0, true),
            (0.3, false),
            (1.5, true),
            (0.2, false),
        ]);
        assert_eq!(measure(&audio).cut(0), None);
    }

    #[test]
    fn cuts_a_part_with_no_pause_at_its_quietest_moment_after_twenty_five_seconds() {
        let mut spans = vec![(0.5, false)];
        for _ in 0..14 {
            spans.extend([(1.8, true), (0.15, false)]);
        }
        let audio = recording(&spans);
        let cut = measure(&audio).cut(0).unwrap();
        assert!(seconds(cut) > 4.0 && seconds(cut) < 25.5);
        assert_eq!(measure(&audio[..24 * SAMPLE_RATE as usize]).cut(0), None);
    }

    #[test]
    fn a_later_part_counts_from_its_own_start() {
        let audio = recording(&[(4.5, true), (1.0, false), (3.0, true)]);
        let levels = measure(&audio);
        let first = levels.cut(0).unwrap();
        assert!((seconds(first) - 4.77).abs() < 0.05);
        assert_eq!(levels.cut(first), None);
    }

    #[test]
    fn trims_silence_around_speech_and_finds_silent_spans() {
        let audio = recording(&[(2.0, false), (3.0, true), (2.0, false)]);
        let levels = measure(&audio);
        let (from, to) = levels.speech(0, audio.len()).unwrap();
        assert!((seconds(from) - 1.6).abs() < 0.05);
        assert!((seconds(to) - 5.4).abs() < 0.05);
        assert_eq!(levels.speech(6 * SAMPLE_RATE as usize, audio.len()), None);
        assert!(levels.has_speech(0, audio.len()));
        assert!(!levels.has_speech(6 * SAMPLE_RATE as usize, audio.len()));
    }

    #[test]
    fn a_soft_phrase_over_a_noisy_room_still_counts_as_speech() {
        // Noise near -45 dB, speech near -20 dB, then a closing phrase near -36 dB.
        let rate = SAMPLE_RATE as usize;
        let mut seed: u32 = 7;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.02
        };
        let tone =
            |i: usize, peak: f32| peak * (std::f32::consts::TAU * 220.0 * i as f32 / RATE).sin();
        let mut audio = Vec::new();
        audio.extend((0..rate).map(|_| noise()));
        audio.extend((0..3 * rate).map(|i| tone(i, 0.14) + noise()));
        audio.extend((0..rate).map(|_| noise()));
        audio.extend((0..rate).map(|i| tone(i, 0.022) + noise()));
        audio.extend((0..rate / 2).map(|_| noise()));
        let levels = measure(&audio);
        let soft = 5 * rate..6 * rate;
        assert!(levels.has_speech(soft.start, soft.end));
        let (_, to) = levels.speech(0, audio.len()).unwrap();
        assert!(
            to >= soft.end,
            "the soft phrase was trimmed at {}",
            seconds(to)
        );
        // The noise alone is still silence.
        assert!(!levels.has_speech(4 * rate + 4_800, 5 * rate - 4_800));
    }

    #[test]
    fn a_quiet_recording_with_no_contrast_is_silence() {
        let audio = recording(&[(8.0, false)]);
        let levels = measure(&audio);
        assert_eq!(levels.speech(0, audio.len()), None);
        let cut = levels.cut(0).unwrap();
        assert!((seconds(cut) - 4.26).abs() < 0.05, "{}", seconds(cut));
        assert!(!levels.settled(0));
    }

    #[test]
    fn without_a_clear_pause_everything_counts_as_speech() {
        let audio = recording(&[(5.0, true)]);
        let levels = measure(&audio);
        assert_eq!(levels.threshold(), None);
        assert_eq!(levels.speech(0, audio.len()), Some((0, audio.len())));
        assert!(!levels.settled(0));
    }

    #[test]
    fn settles_after_300_ms_of_quiet_that_follows_new_speech() {
        let speech = recording(&[(1.0, false), (2.0, true), (0.2, false)]);
        assert!(!measure(&speech).settled(0));
        let audio = recording(&[(1.0, false), (2.0, true), (0.35, false)]);
        let levels = measure(&audio);
        assert!(levels.settled(0));
        // Nothing new was said after the end of what was measured.
        assert!(!levels.settled(levels.measured() - FRAME * 10));
    }
}
