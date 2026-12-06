//! Transcribes a recording in parts while the user speaks. A worker thread cuts the audio at
//! pauses and transcribes each finished part, and the tail ahead of time when the user goes
//! quiet, so the stop tap leaves only the part in progress and the tail.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow};

use crate::audio::SAMPLE_RATE;
use crate::pauses::SpeechLevels;
use crate::transcribe::{Transcript, vocabulary_prompt};

/// How often the worker looks for new audio while it has nothing to do.
const POLL: Duration = Duration::from_millis(50);
/// Speech shorter than this is a scrap, not worth a part of its own.
const MIN_SPAN: usize = SAMPLE_RATE as usize / 4;
/// The end of the text so far that each part gets as context.
const CONTEXT_CHARS: usize = 200;
/// While the user speaks with no pause, the part so far is transcribed again for the capsule
/// after this much new audio.
const PREVIEW_EVERY: usize = 5 * SAMPLE_RATE as usize / 2;
/// A preview covers at most the last seconds of a part, so its work never delays the stop
/// tap by much.
const PREVIEW_MAX: usize = 12 * SAMPLE_RATE as usize;
/// The language of a part with at least this much speech holds for the rest of the
/// recording. A guess from less audio is too often wrong for that.
const LANGUAGE_MIN: usize = 4 * SAMPLE_RATE as usize;

/// Speech to text, behind a trait so the parts logic runs in tests without a model.
pub trait Engine: Send + Sync + 'static {
    /// Transcribes 16 kHz mono audio. Without a language, the engine picks one and reports it.
    fn transcribe(&self, pcm: &[f32], prompt: &str, language: Option<&str>) -> Result<Transcript>;

    /// Drops what the engine keeps of the last recording.
    fn forget(&self) {}
}

/// The text of a whole recording.
#[derive(Debug, Default, PartialEq)]
pub struct Assembly {
    pub text: String,
    pub doubtful: Vec<String>,
    /// How many pieces of audio went to the engine for the final text.
    pub parts: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Job {
    /// Audio up to a pause, which no later speech changes.
    Part { end: usize },
    /// The audio so far, transcribed while the user is quiet in case the stop tap comes next.
    Tail { end: usize },
    /// The audio so far, transcribed while the user still speaks. Its text is only shown.
    Preview { end: usize },
}

/// What a transcription is for.
#[derive(Clone, Copy, PartialEq)]
enum Use {
    /// Text of the recording.
    Text,
    /// The last text of the recording.
    LastText,
    /// Text that is only shown.
    Preview,
}

/// How far a language guess can be trusted, by the audio it came from. A guess is replaced
/// only by one from better audio, so short phrases do not change language between them.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Trust {
    Preview,
    ShortText,
    LongText,
}

/// A tail transcribed ahead of time. It is only right while no speech follows `end`.
struct Tail {
    start: usize,
    end: usize,
    heard: Option<Transcript>,
}

/// The parts logic of one recording, without threads.
pub struct Session {
    audio: Vec<f32>,
    levels: SpeechLevels,
    glossary: String,
    /// Where the next part starts.
    part_start: usize,
    texts: Vec<String>,
    doubtful: Vec<String>,
    parts: usize,
    tail: Option<Tail>,
    /// Where the last preview ended, and its text.
    preview: Option<(usize, String)>,
    /// The language guess in use, and the audio it came from.
    language: Option<(Trust, String)>,
    /// Set after a transcription failed. The work then waits for the stop tap, which tries
    /// the audio left once more.
    paused: bool,
}

impl Session {
    pub fn new(glossary: &[&str]) -> Self {
        Self {
            audio: Vec::new(),
            levels: SpeechLevels::default(),
            glossary: vocabulary_prompt(glossary),
            part_start: 0,
            texts: Vec::new(),
            doubtful: Vec::new(),
            parts: 0,
            tail: None,
            preview: None,
            language: None,
            paused: false,
        }
    }

    pub fn len(&self) -> usize {
        self.audio.len()
    }

    pub fn extend(&mut self, samples: &[f32]) {
        self.audio.extend_from_slice(samples);
        self.levels.add(&self.audio);
    }

    /// What to transcribe next, if anything, while the recording runs.
    pub fn next_job(&self) -> Option<Job> {
        if self.paused {
            return None;
        }
        if let Some(end) = self.levels.cut(self.part_start) {
            return Some(Job::Part { end });
        }
        let end = self.levels.measured();
        let since = self.tail.as_ref().map_or(self.part_start, |tail| tail.end);
        if self.levels.settled(since) {
            return Some(Job::Tail { end });
        }
        let shown = self
            .preview
            .as_ref()
            .map_or(since, |(end, _)| since.max(*end));
        let due = end.saturating_sub(shown) >= PREVIEW_EVERY && self.levels.has_speech(shown, end);
        due.then_some(Job::Preview { end })
    }

    /// Runs a job. A failed part or tail loses no audio: the work waits for the stop tap.
    pub fn run(&mut self, job: Job, engine: &impl Engine) {
        match job {
            Job::Part { end } => {
                if let Err(err) = self.part(end, engine) {
                    self.pause(&err);
                }
            }
            Job::Tail { end } => {
                let start = self.part_start;
                match self.transcribe(start, end, Use::Text, engine) {
                    Ok(heard) => self.tail = Some(Tail { start, end, heard }),
                    Err(err) => self.pause(&err),
                }
            }
            Job::Preview { end } => {
                let start = self.part_start.max(end.saturating_sub(PREVIEW_MAX));
                // A preview is only shown, so a failed one keeps the text before it and the
                // dictation goes on.
                let text = match self.transcribe(start, end, Use::Preview, engine) {
                    Ok(heard) => heard.map(|heard| heard.text).unwrap_or_default(),
                    Err(err) => {
                        eprintln!("pickscribe: preview failed: {err:#}");
                        self.newest().cloned().unwrap_or_default()
                    }
                };
                self.preview = Some((end, text));
            }
        }
    }

    fn pause(&mut self, err: &anyhow::Error) {
        eprintln!("pickscribe: transcription failed, the rest waits for the stop: {err:#}");
        self.paused = true;
    }

    /// Runs a job when no one watches the capsule. A preview changes only what the capsule
    /// shows, never the text, so it is skipped.
    fn run_unseen(&mut self, job: Job, engine: &impl Engine) {
        match job {
            Job::Preview { end } => self.preview = Some((end, String::new())),
            job => self.run(job, engine),
        }
    }

    /// The finished parts and the newest text of the part in progress, for the capsule.
    pub fn live_text(&self) -> String {
        join(self.texts.iter().chain(self.newest()))
    }

    /// The newest text of the part in progress, from the tail or a preview.
    fn newest(&self) -> Option<&String> {
        let tail = self
            .tail
            .as_ref()
            .and_then(|tail| Some((tail.end, &tail.heard.as_ref()?.text)));
        let preview = self.preview.as_ref().map(|(end, text)| (*end, text));
        let newest = tail.into_iter().chain(preview).max_by_key(|(end, _)| *end);
        newest.map(|(_, text)| text)
    }

    /// Adds the rest of `recording`, the whole 16 kHz recording, and transcribes the tail
    /// unless the one transcribed ahead of time still holds.
    pub fn finish(mut self, recording: &[f32], engine: &impl Engine) -> Result<Assembly> {
        if let Some(rest) = recording.get(self.audio.len()..) {
            self.extend(rest);
        }
        self.levels.add_rest(&self.audio);
        // The worker may be behind, or paused after a failure, so the audio left is still cut
        // into parts.
        while let Some(end) = self.levels.cut(self.part_start) {
            self.part(end, engine)?;
        }
        let (start, end) = (self.part_start, self.audio.len());
        let ahead = self.tail.take().filter(|tail| {
            tail.start == start
                && !self.levels.has_speech(tail.end, end)
                && (tail.heard.is_some() || !self.texts.is_empty())
        });
        let heard = match ahead {
            Some(tail) => tail.heard,
            None => self.transcribe(start, end, Use::LastText, engine)?,
        };
        self.accept(heard);
        Ok(Assembly {
            text: join(self.texts.iter()),
            doubtful: self.doubtful,
            parts: self.parts,
        })
    }

    fn part(&mut self, end: usize, engine: &impl Engine) -> Result<()> {
        let start = self.part_start;
        // A tail transcribed in this same pause already holds the whole part, whether the cut
        // lies before or after the end of that tail.
        let ahead = self.tail.take().filter(|tail| {
            tail.start == start && !self.levels.has_speech(tail.end.min(end), tail.end.max(end))
        });
        let heard = match ahead {
            Some(tail) => tail.heard,
            None => self.transcribe(start, end, Use::Text, engine)?,
        };
        // The part counts as done only now, so a failure leaves its audio for another try.
        self.part_start = end;
        self.preview = None;
        self.accept(heard);
        Ok(())
    }

    /// Transcribes the speech between `start` and `end`. Silent spans and scraps are skipped,
    /// except a last one that would leave the recording with no text at all.
    fn transcribe(
        &mut self,
        start: usize,
        end: usize,
        used: Use,
        engine: &impl Engine,
    ) -> Result<Option<Transcript>> {
        let (from, to) = match self.levels.speech(start, end) {
            Some((from, to)) if to - from >= MIN_SPAN => (from, to),
            _ if used == Use::LastText && self.texts.is_empty() && end > start => (start, end),
            _ => return Ok(None),
        };
        let spoken = self
            .levels
            .voiced(from, to)
            .map_or(0, |(first, last)| last - first);
        let trust = match used {
            Use::Preview => Trust::Preview,
            _ if spoken >= LANGUAGE_MIN => Trust::LongText,
            _ => Trust::ShortText,
        };
        let prompt = self.prompt();
        let known = self.language.as_ref().filter(|(held, _)| *held >= trust);
        let known = known.map(|(_, language)| language.as_str());
        let heard = engine.transcribe(&self.audio[from..to], &prompt, known)?;
        if known.is_none() {
            self.language = Some((trust, heard.language.clone()));
        }
        Ok(Some(heard))
    }

    /// The glossary, then the end of the text so far, so the next part continues the sentence.
    fn prompt(&self) -> String {
        let text = join(self.texts.iter());
        let skip = text.chars().count().saturating_sub(CONTEXT_CHARS);
        let context: String = text.chars().skip(skip).collect();
        join([&self.glossary, &context].into_iter())
    }

    fn accept(&mut self, heard: Option<Transcript>) {
        let Some(heard) = heard else {
            return;
        };
        self.parts += 1;
        if !heard.text.is_empty() {
            self.texts.push(heard.text);
        }
        for word in heard.doubtful {
            if !self.doubtful.iter().any(|w| w.eq_ignore_ascii_case(&word)) {
                self.doubtful.push(word);
            }
        }
    }
}

fn join<'a>(texts: impl Iterator<Item = &'a String>) -> String {
    texts
        .map(|text| text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Feeds a whole recording through the same parts as a live one, 100 ms at a time, as if the
/// worker kept up with the microphone. Previews are skipped.
pub fn replay(engine: &impl Engine, glossary: &[&str], pcm: &[f32]) -> Result<Assembly> {
    let mut session = Session::new(glossary);
    for chunk in pcm.chunks(SAMPLE_RATE as usize / 10) {
        session.extend(chunk);
        while let Some(job) = session.next_job() {
            session.run_unseen(job, engine);
        }
    }
    session.finish(pcm, engine)
}

/// Shared between the controller and the worker thread.
struct Control {
    cancelled: AtomicBool,
    /// Set at the stop tap. The worker then starts no new job and waits for the recording.
    stopping: AtomicBool,
    /// Open while live text may reach the capsule. Live text is sent with this held, so
    /// nothing is shown once it is closed.
    showing: Mutex<bool>,
}

impl Control {
    fn close(&self) {
        *self.showing.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }

    fn show(&self, send: impl FnOnce()) {
        let showing = self.showing.lock().unwrap_or_else(PoisonError::into_inner);
        if *showing && !self.cancelled.load(Ordering::SeqCst) {
            send();
        }
    }
}

/// The background transcription of one recording. Dropping it cancels the work: the part in
/// progress runs out on its own thread and its result is dropped.
pub struct Worker {
    control: Arc<Control>,
    stop: Sender<Vec<f32>>,
    done: Receiver<Result<Option<Assembly>>>,
}

impl Worker {
    /// `source` returns the 16 kHz samples recorded from an index on, and `show` gets the
    /// text so far after each transcription.
    pub fn start<E: Engine>(
        engine: Arc<E>,
        session: Session,
        source: impl FnMut(usize) -> Vec<f32> + Send + 'static,
        show: impl Fn(String) + Send + 'static,
    ) -> Self {
        let control = Arc::new(Control {
            cancelled: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            showing: Mutex::new(true),
        });
        let (stop, stopped) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let shared = Arc::clone(&control);
        std::thread::spawn(move || {
            let result = work(&*engine, session, source, show, &shared, &stopped);
            // No one waits for the result of a cancelled recording.
            let _ = finished.send(result);
            // The text is handed over, so the engine keeps nothing of this recording.
            engine.forget();
        });
        Self {
            control,
            stop,
            done,
        }
    }

    /// Stops live text and new jobs, for the stop tap. The job in progress still ends.
    pub fn quiet(&self) {
        self.control.stopping.store(true, Ordering::SeqCst);
        self.control.close();
    }

    /// Hands over the whole recording and waits for the part in progress and the tail.
    pub fn finish(self, recording: Vec<f32>) -> Result<Assembly> {
        self.quiet();
        // A worker that panicked has hung up; the missing result reports that.
        let _ = self.stop.send(recording);
        match self.done.recv() {
            Ok(Ok(Some(assembly))) => Ok(assembly),
            Ok(Ok(None)) => Err(anyhow!("transcription was cancelled")),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(anyhow!("transcription worker panicked")),
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.control.cancelled.store(true, Ordering::SeqCst);
        self.control.close();
    }
}

fn work<E: Engine>(
    engine: &E,
    mut session: Session,
    mut source: impl FnMut(usize) -> Vec<f32>,
    show: impl Fn(String),
    control: &Control,
    stopped: &Receiver<Vec<f32>>,
) -> Result<Option<Assembly>> {
    loop {
        if control.cancelled.load(Ordering::SeqCst) {
            return Ok(None);
        }
        // The stop tap wins over any job that has not started yet. Once it came, the worker
        // only waits for the recording.
        let stop = if control.stopping.load(Ordering::SeqCst) {
            stopped.recv().map_err(|_| TryRecvError::Disconnected)
        } else {
            stopped.try_recv()
        };
        match stop {
            Ok(recording) => return session.finish(&recording, engine).map(Some),
            Err(TryRecvError::Disconnected) => return Ok(None),
            Err(TryRecvError::Empty) => {}
        }
        let fresh = source(session.len());
        session.extend(&fresh);
        let stopping = control.stopping.load(Ordering::SeqCst);
        if let Some(job) = session.next_job().filter(|_| !stopping) {
            session.run(job, engine);
            control.show(|| show(session.live_text()));
            continue;
        }
        match stopped.recv_timeout(POLL) {
            Ok(recording) => return session.finish(&recording, engine).map(Some),
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pauses::recording;

    /// Answers each call with the next text, and records the audio length and language asked.
    struct Script {
        texts: Vec<&'static str>,
        calls: Mutex<Vec<(usize, Option<String>, String)>>,
    }

    impl Script {
        fn new(texts: &[&'static str]) -> Self {
            Self {
                texts: texts.to_vec(),
                calls: Mutex::default(),
            }
        }

        fn calls(&self) -> Vec<(usize, Option<String>, String)> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Engine for Script {
        fn transcribe(
            &self,
            pcm: &[f32],
            prompt: &str,
            language: Option<&str>,
        ) -> Result<Transcript> {
            let mut calls = self.calls.lock().unwrap();
            let text = self.texts.get(calls.len()).copied().unwrap_or("extra");
            calls.push((pcm.len(), language.map(String::from), prompt.to_string()));
            Ok(Transcript {
                text: text.to_string(),
                doubtful: vec![format!("{text}?")],
                language: language.unwrap_or("pt").to_string(),
            })
        }
    }

    fn drive(session: &mut Session, audio: &[f32], engine: &Script) {
        let from = session.len();
        for chunk in audio[from..].chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                session.run_unseen(job, engine);
            }
        }
    }

    #[test]
    fn parts_are_joined_in_order() {
        let audio = recording(&[
            (5.0, true),
            (0.25, false),
            (0.6, false),
            (5.0, true),
            (0.8, false),
            (2.0, true),
        ]);
        let engine = Script::new(&["One,", "two", "three."]);
        let assembly = replay(&engine, &["Pickforge"], &audio).unwrap();
        assert_eq!(assembly.text, "One, two three.");
        assert_eq!(assembly.doubtful, ["One,?", "two?", "three.?"]);
        let calls = engine.calls();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].2, "Glossary: Pickforge.");
        assert_eq!(calls[2].2, "Glossary: Pickforge. One, two");
    }

    #[test]
    fn the_language_is_detected_once_and_reused() {
        let audio = recording(&[(5.0, true), (0.8, false), (5.0, true), (0.8, false)]);
        let engine = Script::new(&["one", "two", "three"]);
        replay(&engine, &[], &audio).unwrap();
        let languages: Vec<_> = engine.calls().into_iter().map(|call| call.1).collect();
        assert_eq!(languages[0], None);
        assert!(languages[1..].iter().all(|l| l.as_deref() == Some("pt")));
    }

    #[test]
    fn a_tail_transcribed_ahead_of_time_is_used_when_no_speech_follows() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.4, false)]);
        let engine = Script::new(&["ahead", "late"]);
        let mut session = Session::new(&[]);
        drive(&mut session, &audio, &engine);
        assert_eq!(session.live_text(), "ahead");
        let mut ended = audio.clone();
        ended.extend(recording(&[(0.3, false)]));
        let assembly = session.finish(&ended, &engine).unwrap();
        assert_eq!(assembly.text, "ahead");
        assert_eq!(engine.calls().len(), 1);
    }

    #[test]
    fn a_tail_transcribed_ahead_of_time_is_dropped_when_speech_follows() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.4, false)]);
        let engine = Script::new(&["ahead", "late"]);
        let mut session = Session::new(&[]);
        drive(&mut session, &audio, &engine);
        let mut ended = audio.clone();
        ended.extend(recording(&[(0.6, true), (0.1, false)]));
        let assembly = session.finish(&ended, &engine).unwrap();
        assert_eq!(assembly.text, "late");
        assert_eq!(assembly.doubtful, ["late?"]);
        let calls = engine.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls[1].0 > calls[0].0);
    }

    #[test]
    fn speech_with_no_pause_is_previewed_and_the_previews_never_reach_the_text() {
        let audio = recording(&[(6.0, true)]);
        let engine = Script::new(&["So far", "So far so", "So far so good."]);
        let mut session = Session::new(&[]);
        let mut seen = Vec::new();
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                assert!(matches!(job, Job::Preview { .. }));
                session.run(job, &engine);
                seen.push(session.live_text());
            }
        }
        assert_eq!(seen, ["So far", "So far so"]);
        let assembly = session.finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "So far so good.");
        assert_eq!(assembly.doubtful, ["So far so good.?"]);
        assert_eq!(assembly.parts, 1);
        let lengths: Vec<_> = engine.calls().into_iter().map(|call| call.0).collect();
        assert_eq!(lengths, [41_280, 81_600, 96_000]);
    }

    #[test]
    fn a_long_part_is_previewed_by_its_last_seconds() {
        let audio = recording(&[(16.0, true)]);
        let engine = Script::new(&[]);
        let mut session = Session::new(&[]);
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                session.run(job, &engine);
            }
        }
        let calls = engine.calls();
        assert_eq!(calls.len(), 6);
        assert!(calls[..4].iter().all(|call| call.0 < PREVIEW_MAX));
        assert!(calls[4..].iter().all(|call| call.0 == PREVIEW_MAX));
        // Previews share one guess, but the text never trusts it.
        assert_eq!(calls[0].1, None);
        assert!(
            calls[1..]
                .iter()
                .all(|call| call.1.as_deref() == Some("pt"))
        );
        session.finish(&audio, &engine).unwrap();
        assert_eq!(engine.calls()[6].1, None);
    }

    #[test]
    fn short_phrases_keep_one_language_until_a_long_part_picks_it_again() {
        let audio = recording(&[
            (0.5, false),
            (2.0, true),
            (3.0, false),
            (2.0, true),
            (3.0, false),
            (5.0, true),
            (1.0, false),
            (2.0, true),
            (0.3, false),
        ]);
        let engine = Script::new(&["one", "two", "three", "four"]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert_eq!(assembly.text, "one two three four");
        let languages: Vec<_> = engine.calls().into_iter().map(|call| call.1).collect();
        let pt = Some("pt".to_string());
        assert_eq!(languages, [None, pt.clone(), None, pt]);
    }

    /// Answers the first call and fails the rest.
    struct FailsLater(Mutex<bool>);

    impl Engine for FailsLater {
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>) -> Result<Transcript> {
            if std::mem::replace(&mut *self.0.lock().unwrap(), true) {
                return Err(anyhow!("no memory"));
            }
            Ok(Transcript {
                text: "ahead".into(),
                doubtful: Vec::new(),
                language: "pt".into(),
            })
        }
    }

    #[test]
    fn a_failed_preview_keeps_the_text_of_the_tail() {
        let audio = recording(&[(0.3, false), (1.5, true), (0.4, false), (3.0, true)]);
        let engine = FailsLater(Mutex::new(false));
        let mut session = Session::new(&[]);
        let mut jobs = Vec::new();
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                session.run(job, &engine);
                jobs.push(std::mem::discriminant(&job));
            }
        }
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1], std::mem::discriminant(&Job::Preview { end: 0 }));
        assert_eq!(session.live_text(), "ahead");
    }

    /// Fails the first call and answers the rest.
    struct FailsOnce(Mutex<bool>);

    impl Engine for FailsOnce {
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>) -> Result<Transcript> {
            if !std::mem::replace(&mut *self.0.lock().unwrap(), true) {
                return Err(anyhow!("no memory"));
            }
            Ok(Transcript {
                text: "heard".into(),
                doubtful: Vec::new(),
                language: "pt".into(),
            })
        }
    }

    #[test]
    fn a_failed_preview_does_not_end_the_dictation() {
        let audio = recording(&[(6.0, true)]);
        let engine = FailsOnce(Mutex::new(false));
        let mut session = Session::new(&[]);
        let mut seen = Vec::new();
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                session.run(job, &engine);
                seen.push(session.live_text());
            }
        }
        assert_eq!(seen, ["", "heard"]);
        assert_eq!(session.finish(&audio, &engine).unwrap().text, "heard");
    }

    #[test]
    fn a_tail_from_the_same_pause_serves_as_the_part() {
        let audio = recording(&[(5.0, true), (1.0, false)]);
        let engine = Script::new(&["whole", "never"]);
        let mut session = Session::new(&[]);
        drive(&mut session, &audio, &engine);
        assert!(session.part_start > 5 * SAMPLE_RATE as usize);
        let assembly = session.finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "whole");
        assert_eq!(engine.calls().len(), 1);
    }

    #[test]
    fn a_tail_from_before_the_cut_serves_as_the_part() {
        let audio = recording(&[(2.0, true), (3.0, false)]);
        let engine = Script::new(&["short", "never"]);
        let mut session = Session::new(&[]);
        drive(&mut session, &audio, &engine);
        assert!(session.part_start > 4 * SAMPLE_RATE as usize);
        let assembly = session.finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "short");
        assert_eq!(engine.calls().len(), 1);
    }

    #[test]
    fn a_short_phrase_with_quiet_around_it_does_not_pick_the_language() {
        // The first part holds 3.5 s of speech, which is over four seconds with the quiet
        // kept around it.
        let audio = recording(&[
            (0.5, false),
            (3.5, true),
            (3.0, false),
            (5.0, true),
            (1.0, false),
        ]);
        let engine = Script::new(&["one", "two"]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert_eq!(assembly.text, "one two");
        let calls = engine.calls();
        assert!(calls[0].0 >= LANGUAGE_MIN);
        assert_eq!([&calls[0].1, &calls[1].1], [&None, &None]);
    }

    #[test]
    fn audio_that_waits_at_the_stop_tap_is_still_cut_into_parts() {
        let audio = recording(&[(40.0, true), (1.0, false), (5.0, true)]);
        let engine = Script::new(&["one", "two", "three"]);
        let assembly = Session::new(&[]).finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "one two three");
        assert_eq!(assembly.parts, 3);
        let longest = 25 * SAMPLE_RATE as usize;
        assert!(engine.calls().iter().all(|call| call.0 <= longest));
    }

    #[test]
    fn a_failed_part_waits_for_the_stop_tap_and_loses_no_audio() {
        let audio = recording(&[(5.0, true), (1.0, false), (2.0, true), (0.3, false)]);
        let engine = FailsOnce(Mutex::new(false));
        let mut session = Session::new(&[]);
        let mut jobs = 0;
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                session.run_unseen(job, &engine);
                jobs += usize::from(!matches!(job, Job::Preview { .. }));
            }
        }
        // The tail in the first pause fails, and nothing more is tried before the stop tap.
        assert_eq!(jobs, 1);
        assert_eq!(session.live_text(), "");
        let assembly = session.finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "heard heard");
        assert_eq!(assembly.parts, 2);
    }

    /// Fails every call.
    struct Broken;

    impl Engine for Broken {
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>) -> Result<Transcript> {
            Err(anyhow!("no memory"))
        }
    }

    #[test]
    fn a_part_that_fails_again_at_the_stop_tap_is_an_error() {
        let audio = recording(&[(5.0, true), (1.0, false)]);
        let mut session = Session::new(&[]);
        session.extend(&audio);
        let job = session.next_job().unwrap();
        session.run(job, &Broken);
        assert_eq!(session.next_job(), None);
        assert!(session.finish(&audio, &Broken).is_err());
    }

    /// Blocks inside each call until the test lets it finish.
    struct Gate {
        entered: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
    }

    impl Engine for Gate {
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>) -> Result<Transcript> {
            self.entered.lock().unwrap().send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
            Ok(Transcript {
                text: "late".into(),
                doubtful: Vec::new(),
                language: "en".into(),
            })
        }
    }

    #[test]
    fn cancel_drops_a_result_that_arrives_late() {
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let engine = Arc::new(Gate {
            entered: Mutex::new(entered),
            release: Mutex::new(wait),
        });
        let audio = recording(&[(5.0, true), (1.0, false)]);
        let (shown, live) = mpsc::channel();
        let worker = Worker::start(
            engine,
            Session::new(&[]),
            move |from| audio.get(from..).unwrap_or_default().to_vec(),
            move |text| shown.send(text).unwrap(),
        );
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(worker);
        release.send(()).unwrap();
        assert!(live.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn a_stop_tap_during_a_part_keeps_its_text_and_shows_nothing_more() {
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let engine = Arc::new(Gate {
            entered: Mutex::new(entered),
            release: Mutex::new(wait),
        });
        let audio = recording(&[(5.0, true), (1.0, false)]);
        let (shown, live) = mpsc::channel();
        let source = audio.clone();
        let worker = Worker::start(
            engine,
            Session::new(&[]),
            move |from| source.get(from..).unwrap_or_default().to_vec(),
            move |text| shown.send(text).unwrap(),
        );
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.quiet();
        release.send(()).unwrap();
        let assembly = worker.finish(audio).unwrap();
        assert_eq!(assembly.text, "late");
        assert_eq!(assembly.parts, 1);
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn the_worker_shows_live_text_and_finishes_with_the_tail() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.5, false)]);
        let engine = Arc::new(Script::new(&["hello there"]));
        let (shown, live) = mpsc::channel();
        let source = audio.clone();
        let worker = Worker::start(
            Arc::clone(&engine),
            Session::new(&[]),
            move |from| source.get(from..).unwrap_or_default().to_vec(),
            move |text| shown.send(text).unwrap(),
        );
        assert_eq!(
            live.recv_timeout(Duration::from_secs(2)).unwrap(),
            "hello there"
        );
        let assembly = worker.finish(audio).unwrap();
        assert_eq!(assembly.text, "hello there");
        assert_eq!(engine.calls().len(), 1);
    }

    #[test]
    fn audio_that_arrives_with_the_stop_tap_starts_no_preview() {
        let audio = recording(&[(6.0, true)]);
        let engine = Arc::new(Script::new(&["whole"]));
        let (asked, asking) = mpsc::channel();
        let (go, wait) = mpsc::channel::<()>();
        let (shown, live) = mpsc::channel();
        let source = audio.clone();
        let worker = Worker::start(
            Arc::clone(&engine),
            Session::new(&[]),
            move |from| {
                // The worker reads the microphone while the stop tap comes.
                asked.send(()).unwrap();
                let _ = wait.recv();
                source.get(from..).unwrap_or_default().to_vec()
            },
            move |text| shown.send(text).unwrap(),
        );
        asking.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.quiet();
        go.send(()).unwrap();
        let assembly = worker.finish(audio).unwrap();
        assert_eq!(assembly.text, "whole");
        assert_eq!(engine.calls().len(), 1);
        assert!(live.try_recv().is_err());
    }

    /// Tells the test when it is asked to forget.
    struct Forgetful(Mutex<Sender<()>>);

    impl Engine for Forgetful {
        fn transcribe(&self, _: &[f32], _: &str, language: Option<&str>) -> Result<Transcript> {
            Ok(Transcript {
                text: "heard".into(),
                doubtful: Vec::new(),
                language: language.unwrap_or("pt").into(),
            })
        }

        fn forget(&self) {
            self.0.lock().unwrap().send(()).unwrap();
        }
    }

    #[test]
    fn the_engine_forgets_a_recording_after_the_stop_tap_and_after_a_cancel() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.5, false)]);
        for cancel in [false, true] {
            let (forgot, forgotten) = mpsc::channel();
            let source = audio.clone();
            let worker = Worker::start(
                Arc::new(Forgetful(Mutex::new(forgot))),
                Session::new(&[]),
                move |from| source.get(from..).unwrap_or_default().to_vec(),
                |_| {},
            );
            assert!(forgotten.try_recv().is_err());
            if cancel {
                drop(worker);
            } else {
                assert_eq!(worker.finish(audio.clone()).unwrap().text, "heard");
            }
            forgotten.recv_timeout(Duration::from_secs(2)).unwrap();
        }
    }
}
