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
/// The last two seconds, where a pause shows even after long speech with none.
const RECENT_FRAMES: usize = 66;

pub struct SpeechLevels {
    levels: Vec<f32>,
    /// The same levels in rising order, for the quiet and the loud level of the recording.
    sorted: Vec<f32>,
    /// The quiet level of the last two seconds.
    recent_quiet: f32,
    /// The loudest that two seconds of the recording have been. Long quiet after speech does
    /// not lower it, so the threshold stays.
    loudest: f32,
    /// The frames that end 500 ms of quiet, each with the frame to cut at. Each frame is
    /// judged when it comes, so a pause is found no matter how late the audio is read.
    pauses: Vec<(usize, usize)>,
}

impl Default for SpeechLevels {
    fn default() -> Self {
        Self {
            levels: Vec::new(),
            sorted: Vec::new(),
            recent_quiet: 0.0,
            loudest: f32::NEG_INFINITY,
            pauses: Vec::new(),
        }
    }
}

impl SpeechLevels {
    /// Measures the complete frames of `audio` that are not measured yet.
    pub fn add(&mut self, audio: &[f32]) {
        let mut start = self.levels.len() * FRAME;
        while start + FRAME <= audio.len() {
            self.push(level(&audio[start..start + FRAME]));
            start += FRAME;
        }
    }

    fn push(&mut self, level: f32) {
        let at = self.sorted.partition_point(|l| l.total_cmp(&level).is_lt());
        self.sorted.insert(at, level);
        self.levels.push(level);
        let len = self.levels.len();
        let window = &self.levels[len.saturating_sub(RECENT_FRAMES)..];
        let mut recent = [0.0f32; RECENT_FRAMES];
        let recent = &mut recent[..window.len()];
        recent.copy_from_slice(window);
        recent.sort_by(f32::total_cmp);
        self.recent_quiet = recent[recent.len() / 10];
        if recent.len() >= 33 {
            self.loudest = self.loudest.max(recent[recent.len() * 9 / 10]);
        }
        if len >= PAUSE_FRAMES
            && let Some(threshold) = self.threshold()
            && self.levels[len - PAUSE_FRAMES..]
                .iter()
                .all(|l| *l < threshold)
        {
            self.pauses.push((len - 1, self.boundary(len - 1)));
        }
    }

    /// The frame to cut at in the pause that ends at frame `end`: its middle, or the nearest
    /// place with quiet on both sides, so the cut splits no soft sound.
    fn boundary(&self, end: usize) -> usize {
        let middle = end + 1 - PAUSE_FRAMES / 2;
        let Some(floor) = self.floor() else {
            return middle;
        };
        let silent = |frame: usize| self.levels[frame] < floor;
        (end + 2 - PAUSE_FRAMES..=end)
            .filter(|cut| silent(cut - 1) && silent(*cut))
            .min_by_key(|cut| cut.abs_diff(middle))
            .unwrap_or(middle)
    }

    /// Measures the end of a finished recording too, which may not fill a frame.
    pub fn add_rest(&mut self, audio: &[f32]) {
        self.add(audio);
        if let Some(rest) = audio.get(self.levels.len() * FRAME..)
            && !rest.is_empty()
        {
            self.push(level(rest));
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

    /// Whether a silence floor has been established for this recording. When true and a span
    /// has no speech, it is confirmed quiet rather than an uncalibrated start.
    pub fn has_floor(&self) -> bool {
        self.floor().is_some()
    }

    /// The loudness below which audio is left out of what Whisper hears. It is lower than
    /// `threshold`, so a soft last phrase is kept even over a noisy room: a cut in the wrong
    /// place costs little, but trimmed speech is lost text.
    fn floor(&self) -> Option<f32> {
        self.above_quiet(6.0)
    }

    fn above_quiet(&self, margin: f32) -> Option<f32> {
        let len = self.levels.len();
        if len < 33 {
            return None;
        }
        // Speech that is a small share of the recording still sets the loud level, and a
        // pause after long speech with none still sets the quiet one.
        let loud = self.sorted[len * 9 / 10].max(self.loudest);
        let quiet = self.sorted[len / 10].min(self.recent_quiet);
        if loud - quiet < 15.0 {
            return (loud < SILENCE).then_some(SILENCE);
        }
        Some((quiet + margin).min(loud - 10.0))
    }

    /// Where to end the part that starts at sample `start`, or `None` to keep listening. A
    /// part ends in the middle of the first long pause after `MIN_PART`, or at its quietest
    /// moment once it reaches `MAX_PART`. No part is longer than `MAX_PART`, even when much
    /// more audio waits.
    pub fn cut(&self, start: usize) -> Option<usize> {
        let first = start / FRAME;
        let len = self.levels.len();
        if len.saturating_sub(first) * FRAME < MIN_PART {
            return None;
        }
        let limit = len.min(first + MAX_PART / FRAME);
        // A pause counts when all of it comes after the shortest part.
        let earliest = first + MIN_PART / FRAME + PAUSE_FRAMES - 1;
        let next = self.pauses.partition_point(|(end, _)| *end < earliest);
        if let Some((_, cut)) = self.pauses.get(next).filter(|(end, _)| *end < limit) {
            return Some(cut * FRAME);
        }
        if (len - first) * FRAME < MAX_PART {
            return None;
        }
        Some(self.quietest(first + MIN_PART / FRAME, limit) * FRAME)
    }

    /// From the first to the last loud moment in samples `start` to `end`, or `None` when
    /// that span is silent. Without a clear threshold, the whole span counts.
    fn voiced(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        let Some(threshold) = self.floor() else {
            return Some((start, end));
        };
        let last = end.div_ceil(FRAME).min(self.levels.len());
        let mut loud = (start / FRAME..last).filter(|frame| self.levels[*frame] >= threshold);
        let first = loud.next()?;
        let last = loud.next_back().unwrap_or(first);
        Some(((first * FRAME).max(start), ((last + 1) * FRAME).min(end)))
    }

    /// The speech in samples `start` to `end`, with a little quiet kept around it, or `None`
    /// when that span is silent.
    pub fn speech(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        let (from, to) = self.voiced(start, end)?;
        Some((
            from.saturating_sub(PADDING).max(start),
            (to + PADDING).min(end),
        ))
    }

    /// How many of samples `start` to `end` are speech, soft sounds too, without the quiet
    /// between words. Without a clear threshold, all of them count.
    pub fn spoken(&self, start: usize, end: usize) -> usize {
        self.above(self.floor(), start, end)
    }

    /// How many of samples `start` to `end` are clearly speech: soft sounds do not count.
    /// Without a clear threshold, all of them count.
    pub fn loud(&self, start: usize, end: usize) -> usize {
        self.above(self.threshold(), start, end)
    }

    fn above(&self, threshold: Option<f32>, start: usize, end: usize) -> usize {
        let Some(threshold) = threshold else {
            return end.saturating_sub(start);
        };
        let last = end.div_ceil(FRAME).min(self.levels.len());
        let samples = |frame: usize| ((frame + 1) * FRAME).min(end) - (frame * FRAME).max(start);
        (start / FRAME..last)
            .filter(|frame| self.levels[*frame] >= threshold)
            .map(samples)
            .sum()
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

fn level(frame: &[f32]) -> f32 {
    let sum: f32 = frame.iter().map(|s| s * s).sum();
    10.0 * (sum / frame.len() as f32 + 1e-10).log10()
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

/// Builds a soft sound near -56 dB for tests: over the quiet of `recording`, but under its
/// pause threshold.
#[cfg(test)]
pub fn soft(seconds: f32) -> Vec<f32> {
    let rate = SAMPLE_RATE as f32;
    (0..(seconds * rate) as usize)
        .map(|i| 0.0022 * (std::f32::consts::TAU * 220.0 * i as f32 / rate).sin())
        .collect()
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
    fn a_pause_after_long_speech_with_none_is_found() {
        let audio = recording(&[(10.0, true), (0.6, false)]);
        let levels = measure(&audio);
        assert!(levels.settled(0));
        let cut = levels.cut(0).unwrap();
        assert!((seconds(cut) - 10.27).abs() < 0.05, "{}", seconds(cut));
        let (from, to) = levels.voiced(0, audio.len()).unwrap();
        assert_eq!(from, 0);
        assert!((seconds(to) - 10.0).abs() < 0.05, "{}", seconds(to));
    }

    #[test]
    fn a_pause_is_found_when_the_audio_after_it_is_read_late() {
        let audio = recording(&[(10.0, true), (0.6, false), (2.5, true)]);
        let cut = measure(&audio).cut(0).unwrap();
        assert!((seconds(cut) - 10.27).abs() < 0.05, "{}", seconds(cut));
    }

    #[test]
    fn the_quiet_between_words_is_not_spoken_time() {
        let audio = recording(&[
            (0.6, false),
            (1.8, true),
            (0.45, false),
            (1.8, true),
            (0.6, false),
        ]);
        let levels = measure(&audio);
        let (from, to) = levels.speech(0, audio.len()).unwrap();
        assert!(to - from > 4 * SAMPLE_RATE as usize);
        let spoken = seconds(levels.spoken(from, to));
        assert!((spoken - 3.6).abs() < 0.1, "{spoken}");
        assert_eq!(levels.spoken(0, 9_600), 0);
    }

    #[test]
    fn a_soft_sound_between_words_is_spoken_but_not_loud() {
        let mut audio = recording(&[(0.6, false), (1.8, true)]);
        audio.extend(soft(0.45));
        audio.extend(recording(&[(1.8, true), (0.6, false)]));
        let levels = measure(&audio);
        let loud = seconds(levels.loud(0, audio.len()));
        assert!((loud - 3.6).abs() < 0.1, "{loud}");
        let spoken = seconds(levels.spoken(0, audio.len()));
        assert!((spoken - 4.05).abs() < 0.1, "{spoken}");
    }

    #[test]
    fn a_last_frame_that_is_not_full_counts_only_its_samples() {
        let audio = recording(&[(1.2, false), (3.99, true)]);
        let mut levels = measure(&audio);
        levels.add_rest(&audio);
        assert_eq!(levels.loud(0, audio.len()), audio.len() - 19_200);
        assert_eq!(levels.spoken(19_300, 19_400), 100);
    }

    #[test]
    fn a_cut_in_a_pause_splits_no_soft_sound() {
        // The soft sound lies over the middle of the pause, where the cut would be.
        let mut audio = recording(&[(5.0, true), (0.18, false)]);
        let soft_start = audio.len();
        audio.extend(soft(0.18));
        let soft_end = audio.len();
        audio.extend(recording(&[(0.64, false), (2.0, true)]));
        let levels = measure(&audio);
        let cut = levels.cut(0).unwrap();
        assert!(cut > 5 * SAMPLE_RATE as usize && cut < 6 * SAMPLE_RATE as usize);
        assert!(cut <= soft_start || cut >= soft_end, "{}", seconds(cut));
        // The middle of the pause, where the cut would be with no soft sound, lies inside it.
        let plain = recording(&[(5.0, true), (1.0, false), (2.0, true)]);
        let middle = measure(&plain).cut(0).unwrap();
        assert!(soft_start < middle && middle < soft_end);
    }

    #[test]
    fn long_quiet_in_a_noisy_room_keeps_the_threshold() {
        // Two seconds of speech, then half a minute of room noise near -45 dB.
        let mut seed: u32 = 7;
        let mut noise = move || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.02
        };
        let rate = SAMPLE_RATE as usize;
        let tone = |i: usize| 0.14 * (std::f32::consts::TAU * 220.0 * i as f32 / RATE).sin();
        let mut audio: Vec<f32> = (0..rate).map(|_| noise()).collect();
        audio.extend((0..2 * rate).map(|i| tone(i) + noise()));
        audio.extend((0..30 * rate).map(|_| noise()));
        let levels = measure(&audio);
        assert!(levels.threshold().is_some());
        assert!(!levels.has_speech(10 * rate, audio.len()));
        let cut = levels.cut(0).unwrap();
        assert!(seconds(cut) < 5.0, "{}", seconds(cut));
    }

    #[test]
    fn no_part_is_longer_than_the_limit_when_much_audio_waits() {
        let audio = recording(&[(40.0, true), (1.0, false), (5.0, true)]);
        let levels = measure(&audio);
        let cut = levels.cut(0).unwrap();
        assert!(
            seconds(cut) > 4.0 && seconds(cut) <= 25.0,
            "{}",
            seconds(cut)
        );
    }

    #[test]
    fn the_end_of_a_recording_counts_even_when_it_does_not_fill_a_frame() {
        let mut audio = recording(&[(1.2, false), (1.8, true), (0.9, false)]);
        let quiet_end = audio.len();
        assert_eq!(quiet_end % FRAME, 0);
        audio.extend(recording(&[(0.029, true)]));
        let mut levels = measure(&audio);
        assert!(!levels.has_speech(quiet_end, audio.len()));
        levels.add_rest(&audio);
        assert!(levels.has_speech(quiet_end, audio.len()));
        assert_eq!(
            levels.speech(quiet_end, audio.len()).unwrap().1,
            audio.len()
        );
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

    #[test]
    fn a_short_real_word_after_a_pause_is_still_kept() {
        // 90 ms monosyllabic word ("no") after >1 s pause must not be trimmed.
        let audio = recording(&[(2.4, true), (1.02, false), (0.09, true), (0.3, false)]);
        let levels = measure(&audio);
        let (_, to) = levels.speech(0, audio.len()).unwrap();
        assert!(seconds(to) >= 3.50, "{}", seconds(to));
    }
}
