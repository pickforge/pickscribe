//! Transcribes a recording in parts while the user speaks. A worker thread cuts the audio at
//! pauses and transcribes each finished part, and the tail ahead of time when the user goes
//! quiet, so the stop tap leaves only the part in progress and the tail.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow};

use crate::audio::SAMPLE_RATE;
use crate::pauses::{FRAME, SpeechLevels};
use crate::transcribe::{Transcript, vocabulary_prompt};

/// How often the worker looks for new audio while it has nothing to do.
const POLL: Duration = Duration::from_millis(50);
/// A sound with less speech than this is a click, not a word, and is not transcribed.
const MIN_SPOKEN: usize = 4 * FRAME;
/// After a transcription failed, the next one waits for this much new audio, and for twice as
/// much after each further failure, up to eight seconds.
const RETRY_AFTER: usize = SAMPLE_RATE as usize;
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
    /// When `preview` is true, the engine may decode faster (e.g. greedy) since the text is
    /// only shown live and never enters the final transcript.
    fn transcribe(
        &self,
        pcm: &[f32],
        prompt: &str,
        language: Option<&str>,
        preview: bool,
    ) -> Result<Transcript>;

    /// Loads the model back into memory if it was unloaded while idle.
    fn warm_up(&self) {}

    /// Stops any transcription in progress.
    fn abort(&self) {}

    /// Clears a previous abort before the next transcription begins.
    fn clear_abort(&self) {}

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
    /// The failures in a row, and the audio that must be there before the next try. The stop
    /// tap tries the audio left at once.
    failures: u32,
    retry_at: usize,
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
            failures: 0,
            retry_at: 0,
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
        if self.levels.measured() < self.retry_at {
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

    /// Runs a job. A failed job loses no audio: it is tried again after more audio came, or
    /// at the stop tap.
    pub fn run(&mut self, job: Job, engine: &impl Engine) {
        let done = match job {
            Job::Part { end } => self.part(end, engine),
            Job::Tail { end } => {
                let start = self.part_start;
                self.transcribe(start, end, Use::Text, engine)
                    .map(|heard| self.tail = Some(Tail { start, end, heard }))
            }
            Job::Preview { end } => {
                let start = self.part_start.max(end.saturating_sub(PREVIEW_MAX));
                let heard = self.transcribe(start, end, Use::Preview, engine);
                // A preview is only shown, so a failed one keeps the text before it.
                let text = match &heard {
                    Ok(heard) => heard.as_ref().map(|heard| heard.text.clone()),
                    Err(_) => self.newest().cloned(),
                };
                self.preview = Some((end, text.unwrap_or_default()));
                // And it holds back no part or tail.
                if let Err(err) = heard {
                    eprintln!("pickscribe: preview failed: {err:#}");
                }
                return;
            }
        };
        match done {
            Ok(()) => self.failures = 0,
            Err(err) => {
                eprintln!("pickscribe: transcription failed, it is tried again: {err:#}");
                self.retry_at = self.levels.measured() + (RETRY_AFTER << self.failures.min(3));
                self.failures += 1;
            }
        }
    }

    /// Runs a job when no one watches the capsule. A preview changes only what the capsule
    /// shows, never the text, so it is skipped.
    fn run_unseen(&mut self, job: Job, engine: &impl Engine) {
        match job {
            Job::Preview { end } => self.preview = Some((end, String::new())),
            job => self.run(job, engine),
        }
    }

    /// Takes the dictionary terms as they are at the stop tap. When they changed since the
    /// start, the whole recording is heard again with them, as it was when the dictionary
    /// was read only at the stop tap.
    pub fn retune(&mut self, terms: &[&str]) {
        if vocabulary_prompt(terms) != self.glossary {
            *self = Self::new(terms);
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
        // The worker may be behind, or may wait after a failure, so the audio left is still cut
        // into parts.
        while let Some(end) = self.levels.cut(self.part_start) {
            self.part(end, engine)?;
        }
        let (start, end) = (self.part_start, self.audio.len());
        let ahead = self.tail.take().filter(|tail| {
            tail.start == start
                && self.wordless(tail.end, end)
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
        let tail = self.tail.take().filter(|tail| tail.start == start);
        let (end, heard) = match tail {
            // A tail transcribed in this same pause already holds the whole part, whether the
            // cut lies before or after the end of that tail.
            Some(tail) if self.wordless(tail.end.min(end), tail.end.max(end)) => (end, tail.heard),
            // The cut lies inside what the tail heard, as when a part is cut for its length.
            // The tail ends in quiet, so the part ends there.
            Some(tail) if end < tail.end => (tail.end, tail.heard),
            _ => (end, self.transcribe(start, end, Use::Text, engine)?),
        };
        // The part counts as done only now, so a failure leaves its audio for another try.
        self.part_start = end;
        self.preview = None;
        self.accept(heard);
        Ok(())
    }

    /// Whether samples `start` to `end` hold no word: quiet, or a click such as the key of the
    /// stop tap. A tail that was heard before them still holds.
    fn wordless(&self, start: usize, end: usize) -> bool {
        self.levels.spoken(start, end) < MIN_SPOKEN
    }

    /// Transcribes the speech between `start` and `end`. Silent spans and clicks are skipped,
    /// except a last one that would leave the recording with no text at all.
    fn transcribe(
        &mut self,
        start: usize,
        end: usize,
        used: Use,
        engine: &impl Engine,
    ) -> Result<Option<Transcript>> {
        let span = self.levels.speech(start, end).unwrap_or((start, start));
        let spoken = self.levels.spoken(span.0, span.1);
        let (from, to) = match used {
            _ if spoken >= MIN_SPOKEN => span,
            // Keep a real short single word (e.g. 90 ms "no") when no earlier part produced
            // text, but skip confirmed pure silence (`spoken == 0 && has_floor()`).
            Use::LastText if self.texts.is_empty() && spoken > 0 => span,
            Use::LastText if self.texts.is_empty() && !self.levels.has_floor() && end > start => {
                (start, end)
            }
            _ => return Ok(None),
        };
        let trust = match used {
            Use::Preview => Trust::Preview,
            _ if self.levels.loud(from, to) >= LANGUAGE_MIN => Trust::LongText,
            _ => Trust::ShortText,
        };
        let prompt = self.prompt();
        let known = self.language.as_ref().filter(|(held, _)| *held >= trust);
        let known = known.map(|(_, language)| language.as_str());
        let heard =
            engine.transcribe(&self.audio[from..to], &prompt, known, used == Use::Preview)?;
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
        // Text with no letter or digit is a noise that Whisper wrote as punctuation.
        if !heard.text.chars().any(char::is_alphanumeric) {
            return;
        }
        self.texts.push(heard.text);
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
    /// Tracks whether the worker is running a throwaway preview so `quiet()` can abort it
    /// without ever aborting a real part or `finish()`.
    previewing: Mutex<bool>,
    /// Open while live text may reach the capsule. Live text is sent with this held, so
    /// nothing is shown once it is closed.
    showing: Mutex<bool>,
}

impl Control {
    /// Whether a job may still start. The worker asks after it chose the job, so a stop tap
    /// or a cancel that came before this answer starts nothing.
    fn open(&self) -> bool {
        !self.stopping.load(Ordering::SeqCst) && !self.cancelled.load(Ordering::SeqCst)
    }

    fn close(&self) {
        *self.showing.lock().unwrap_or_else(PoisonError::into_inner) = false;
    }

    fn show(&self, send: impl FnOnce()) {
        let showing = self.showing.lock().unwrap_or_else(PoisonError::into_inner);
        if *showing && !self.cancelled.load(Ordering::SeqCst) {
            send();
        }
    }

    fn begin_preview(&self, engine: &impl Engine) -> bool {
        let mut previewing = self
            .previewing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.open() {
            return false;
        }
        engine.clear_abort();
        *previewing = true;
        true
    }

    fn end_preview(&self, engine: &impl Engine) {
        let mut previewing = self
            .previewing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *previewing = false;
        if !self.cancelled.load(Ordering::SeqCst) {
            engine.clear_abort();
        }
    }
}

/// The whole recording and the dictionary terms, as they are at the stop tap.
type Stop = (Vec<f32>, Vec<String>);

/// The background transcription of one recording. Dropping it cancels the work: the part in
/// progress is aborted on its own thread and its result is dropped.
pub struct Worker {
    control: Arc<Control>,
    abort: Arc<dyn Fn() + Send + Sync>,
    stop: Sender<Stop>,
    done: Receiver<Result<Option<Assembly>>>,
    finished: bool,
}

impl Worker {
    /// `source` returns the 16 kHz samples recorded from an index on, and `show` gets the
    /// text so far after each transcription. `turn` gives one recording at a time the
    /// engine: the next one waits until the engine forgot this one.
    pub fn start<E: Engine>(
        engine: Arc<E>,
        turn: Arc<Mutex<()>>,
        session: Session,
        source: impl FnMut(usize) -> Vec<f32> + Send + 'static,
        show: impl Fn(String) + Send + 'static,
    ) -> Self {
        let control = Arc::new(Control {
            cancelled: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            previewing: Mutex::new(false),
            showing: Mutex::new(true),
        });
        let (stop, stopped) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let shared = Arc::clone(&control);
        let aborter = Arc::clone(&engine);
        let abort: Arc<dyn Fn() + Send + Sync> = Arc::new(move || aborter.abort());
        std::thread::spawn(move || {
            let _turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
            // Runs after the text is handed over, and also when the work panics.
            let _forget = Forget(&*engine);
            engine.clear_abort();
            engine.warm_up();
            let result = work(&*engine, session, source, show, &shared, &stopped);
            // No one waits for the result of a cancelled recording.
            let _ = finished.send(result);
        });
        Self {
            control,
            abort,
            stop,
            done,
            finished: false,
        }
    }

    /// Stops live text and new jobs, for the stop tap. Any throwaway preview in progress is
    /// aborted at once; a real part in progress still ends.
    pub fn quiet(&self) {
        let previewing = self
            .control
            .previewing
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.control.stopping.store(true, Ordering::SeqCst);
        if *previewing {
            (self.abort)();
        }
        drop(previewing);
        self.control.close();
    }

    /// Hands over the whole recording and the dictionary terms as they are now, and waits
    /// for the part in progress and the tail.
    pub fn finish(mut self, recording: Vec<f32>, terms: &[&str]) -> Result<Assembly> {
        self.finished = true;
        self.quiet();
        let terms = terms.iter().map(|term| term.to_string()).collect();
        // A worker that panicked has hung up; the missing result reports that.
        let _ = self.stop.send((recording, terms));
        match self.done.recv() {
            Ok(Ok(Some(assembly))) => Ok(assembly),
            Ok(Ok(None)) => Err(anyhow!("transcription was cancelled")),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(anyhow!("transcription worker panicked")),
        }
    }
}

/// Makes the engine forget a recording when its worker ends.
struct Forget<'a, E: Engine>(&'a E);

impl<E: Engine> Drop for Forget<'_, E> {
    fn drop(&mut self) {
        self.0.forget();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.control.cancelled.store(true, Ordering::SeqCst);
        (self.abort)();
        self.control.close();
    }
}

fn work<E: Engine>(
    engine: &E,
    mut session: Session,
    mut source: impl FnMut(usize) -> Vec<f32>,
    show: impl Fn(String),
    control: &Control,
    stopped: &Receiver<Stop>,
) -> Result<Option<Assembly>> {
    let finish = |mut session: Session, (recording, terms): Stop| {
        if control.cancelled.load(Ordering::SeqCst) {
            return Ok(None);
        }
        engine.clear_abort();
        let terms: Vec<_> = terms.iter().map(String::as_str).collect();
        session.retune(&terms);
        session.finish(&recording, engine).map(Some)
    };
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
            Ok(stop) => return finish(session, stop),
            Err(TryRecvError::Disconnected) => return Ok(None),
            Err(TryRecvError::Empty) => {}
        }
        let fresh = source(session.len());
        session.extend(&fresh);
        if let Some(job) = session.next_job().filter(|_| control.open()) {
            run_job(&mut session, job, engine, control);
            control.show(|| show(session.live_text()));
            continue;
        }
        match stopped.recv_timeout(POLL) {
            Ok(stop) => return finish(session, stop),
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn run_job<E: Engine>(session: &mut Session, job: Job, engine: &E, control: &Control) {
    if matches!(job, Job::Preview { .. }) {
        if !control.begin_preview(engine) {
            return;
        }
        session.run(job, engine);
        control.end_preview(engine);
    } else {
        session.run(job, engine);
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
            _preview: bool,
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
    fn a_click_after_the_pause_keeps_the_tail_transcribed_ahead_of_time() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.5, false)]);
        let engine = Script::new(&["ahead", "late"]);
        let mut session = Session::new(&[]);
        drive(&mut session, &audio, &engine);
        let mut ended = audio.clone();
        ended.extend(recording(&[(0.03, true), (0.02, false)]));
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
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>, _: bool) -> Result<Transcript> {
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

    /// Counts the calls. Fails the first and answers the rest.
    struct FailsOnce(Mutex<usize>);

    impl Engine for FailsOnce {
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>, _: bool) -> Result<Transcript> {
            let mut calls = self.0.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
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
        let engine = FailsOnce(Mutex::default());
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
    fn two_short_phrases_with_a_gap_do_not_pick_the_language() {
        let audio = recording(&[
            (0.5, false),
            (1.8, true),
            (0.45, false),
            (1.8, true),
            (3.0, false),
            (5.0, true),
            (1.0, false),
        ]);
        // The tail is transcribed in the gap, and again after the second phrase.
        let engine = Script::new(&["early", "one", "two"]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert_eq!(assembly.text, "one two");
        let calls = engine.calls();
        assert!(calls[1].0 >= LANGUAGE_MIN);
        let languages: Vec<_> = calls.into_iter().map(|call| call.1).collect();
        assert_eq!(languages, [None, Some("pt".to_string()), None]);
    }

    #[test]
    fn a_short_last_word_is_kept_and_a_click_is_not() {
        for (last, text) in [(0.16, "one two"), (0.06, "one")] {
            let audio = recording(&[(5.0, true), (1.0, false), (last, true)]);
            let engine = Script::new(&["one", "two"]);
            assert_eq!(replay(&engine, &[], &audio).unwrap().text, text);
        }
    }

    #[test]
    fn a_cut_for_length_inside_what_the_tail_heard_keeps_the_tail() {
        // The pause starts so late that it ends after the longest part.
        let audio = recording(&[(24.6, true), (0.45, false)]);
        let engine = Script::new(&["whole", "never"]);
        let mut session = Session::new(&[]);
        drive(&mut session, &audio, &engine);
        let mut ended = audio.clone();
        ended.extend(recording(&[(5.0, false)]));
        let assembly = session.finish(&ended, &engine).unwrap();
        assert_eq!(assembly.text, "whole");
        assert_eq!(engine.calls().len(), 1);
    }

    #[test]
    fn terms_that_changed_while_recording_are_heard_at_the_stop_tap() {
        let audio = recording(&[(5.0, true), (1.0, false), (2.0, true), (0.5, false)]);
        let engine = Script::new(&["old one", "old two", "new one", "new two"]);
        let mut session = Session::new(&["Bitforge"]);
        drive(&mut session, &audio, &engine);
        session.retune(&["Bitforge"]);
        assert_eq!(session.live_text(), "old one old two");
        session.retune(&["Bitforge", "Pickforge"]);
        let assembly = session.finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "new one new two");
        assert_eq!(assembly.doubtful, ["new one?", "new two?"]);
        let prompts: Vec<_> = engine.calls().into_iter().map(|call| call.2).collect();
        assert_eq!(prompts[2], "Glossary: Bitforge, Pickforge.");
        assert_eq!(prompts[3], "Glossary: Bitforge, Pickforge. new one");
    }

    #[test]
    fn a_noise_that_comes_out_as_punctuation_adds_nothing() {
        let audio = recording(&[(5.0, true), (1.0, false), (0.3, true), (0.4, false)]);
        let engine = Script::new(&["One.", " ."]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert_eq!(assembly.text, "One.");
        assert_eq!(assembly.doubtful, ["One.?"]);
        assert_eq!(assembly.parts, 2);
    }

    #[test]
    fn audio_that_waits_at_the_stop_tap_is_still_cut_into_parts() {
        let audio = recording(&[(40.0, true), (1.0, false), (5.0, true)]);
        let engine = Script::new(&[]);
        let assembly = Session::new(&[]).finish(&audio, &engine).unwrap();
        let lengths: Vec<_> = engine.calls().into_iter().map(|call| call.0).collect();
        assert_eq!(assembly.parts, lengths.len());
        let longest = 25 * SAMPLE_RATE as usize;
        assert!(lengths.iter().all(|length| *length <= longest));
        // Every part is heard: only quiet from the one pause may be left out.
        let heard: usize = lengths.iter().sum();
        assert!(heard >= audio.len() - SAMPLE_RATE as usize, "{lengths:?}");
    }

    #[test]
    fn a_failed_part_is_tried_again_while_the_recording_runs() {
        let audio = recording(&[
            (5.0, true),
            (1.0, false),
            (5.0, true),
            (1.0, false),
            (2.0, true),
            (0.5, false),
        ]);
        let engine = FailsOnce(Mutex::default());
        let mut session = Session::new(&[]);
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                session.run_unseen(job, &engine);
            }
        }
        // The tail in the first pause failed. The next try got its audio, and the work went on.
        assert_eq!(session.live_text(), "heard heard heard");
        let calls = *engine.0.lock().unwrap();
        let assembly = session.finish(&audio, &engine).unwrap();
        assert_eq!(assembly.text, "heard heard heard");
        assert_eq!(assembly.parts, 3);
        assert_eq!(*engine.0.lock().unwrap(), calls);
    }

    /// Fails every call.
    struct Broken;

    impl Engine for Broken {
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>, _: bool) -> Result<Transcript> {
            Err(anyhow!("no memory"))
        }
    }

    #[test]
    fn after_a_failure_the_next_try_waits_for_more_audio_each_time() {
        let audio = recording(&[(5.0, true), (5.0, false)]);
        let mut session = Session::new(&[]);
        let mut tries = Vec::new();
        for chunk in audio.chunks(1_600) {
            session.extend(chunk);
            while let Some(job) = session.next_job() {
                if !matches!(job, Job::Preview { .. }) {
                    tries.push(session.len());
                }
                session.run_unseen(job, &Broken);
            }
        }
        let waits: Vec<_> = tries.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(waits.len(), 2);
        assert!((16_000..=17_600).contains(&waits[0]), "{waits:?}");
        assert!((32_000..=33_600).contains(&waits[1]), "{waits:?}");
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
        fn transcribe(&self, _: &[f32], _: &str, _: Option<&str>, _: bool) -> Result<Transcript> {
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
            Arc::default(),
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
            Arc::default(),
            Session::new(&[]),
            move |from| source.get(from..).unwrap_or_default().to_vec(),
            move |text| shown.send(text).unwrap(),
        );
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        worker.quiet();
        release.send(()).unwrap();
        let assembly = worker.finish(audio, &[]).unwrap();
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
            Arc::default(),
            Session::new(&[]),
            move |from| source.get(from..).unwrap_or_default().to_vec(),
            move |text| shown.send(text).unwrap(),
        );
        assert_eq!(
            live.recv_timeout(Duration::from_secs(2)).unwrap(),
            "hello there"
        );
        let assembly = worker.finish(audio, &[]).unwrap();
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
            Arc::default(),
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
        let assembly = worker.finish(audio, &[]).unwrap();
        assert_eq!(assembly.text, "whole");
        assert_eq!(engine.calls().len(), 1);
        assert!(live.try_recv().is_err());
    }

    /// Tells the test when it is asked to forget, and whether the turn was still held then.
    struct Forgetful {
        turn: Arc<Mutex<()>>,
        forgot: Mutex<Sender<bool>>,
        panics: bool,
    }

    impl Engine for Forgetful {
        fn transcribe(
            &self,
            _: &[f32],
            _: &str,
            language: Option<&str>,
            _: bool,
        ) -> Result<Transcript> {
            assert!(!self.panics, "the engine broke");
            Ok(Transcript {
                text: "heard".into(),
                doubtful: Vec::new(),
                language: language.unwrap_or("pt").into(),
            })
        }

        fn forget(&self) {
            let held = self.turn.try_lock().is_err();
            self.forgot.lock().unwrap().send(held).unwrap();
        }
    }

    #[test]
    fn the_engine_forgets_a_recording_before_the_next_one_may_use_it() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.5, false)]);
        for (cancel, panics) in [(false, false), (true, false), (false, true)] {
            let turn = Arc::<Mutex<()>>::default();
            let (forgot, forgotten) = mpsc::channel();
            let source = audio.clone();
            let worker = Worker::start(
                Arc::new(Forgetful {
                    turn: Arc::clone(&turn),
                    forgot: Mutex::new(forgot),
                    panics,
                }),
                turn,
                Session::new(&[]),
                move |from| source.get(from..).unwrap_or_default().to_vec(),
                |_| {},
            );
            if cancel {
                drop(worker);
            } else {
                let heard = worker
                    .finish(audio.clone(), &[])
                    .map(|assembly| assembly.text);
                assert_eq!(heard.ok(), (!panics).then(|| "heard".to_string()));
            }
            assert!(forgotten.recv_timeout(Duration::from_secs(2)).unwrap());
        }
    }

    #[test]
    fn a_recording_waits_for_its_turn_with_the_engine() {
        let audio = recording(&[(1.0, false), (2.0, true), (0.5, false)]);
        let engine = Arc::new(Script::new(&["hello"]));
        let turn = Arc::<Mutex<()>>::default();
        let earlier = turn.lock().unwrap();
        let source = audio.clone();
        let worker = Worker::start(
            Arc::clone(&engine),
            Arc::clone(&turn),
            Session::new(&[]),
            move |from| source.get(from..).unwrap_or_default().to_vec(),
            |_| {},
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(engine.calls().is_empty());
        drop(earlier);
        assert_eq!(worker.finish(audio, &[]).unwrap().text, "hello");
    }

    #[test]
    fn confirmed_silence_is_not_sent_to_the_engine_on_finish() {
        let audio = recording(&[(3.0, false)]);
        let engine = Script::new(&["hallucination"]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert!(assembly.text.is_empty());
        assert!(engine.calls().is_empty());
    }

    #[test]
    fn a_short_single_word_surrounded_by_silence_is_still_transcribed() {
        let audio = recording(&[(0.3, false), (0.09, true), (0.81, false)]);
        let engine = Script::new(&["no"]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert_eq!(assembly.text, "no");
        assert_eq!(engine.calls().len(), 1);
    }

    #[test]
    fn intentionally_repeated_phrases_across_separate_parts_are_kept() {
        let audio = recording(&[(5.0, true), (1.0, false), (5.0, true), (0.5, false)]);
        let engine = Script::new(&["I said no.", "I said no."]);
        let assembly = replay(&engine, &[], &audio).unwrap();
        assert_eq!(assembly.text, "I said no. I said no.");
    }

    /// Blocks inside preview calls until aborted, then succeeds on the final call.
    struct PreviewAbort {
        entered: Mutex<Sender<()>>,
        aborted: AtomicBool,
        saw_preview: AtomicBool,
    }

    impl Engine for PreviewAbort {
        fn transcribe(
            &self,
            _: &[f32],
            _: &str,
            language: Option<&str>,
            preview: bool,
        ) -> Result<Transcript> {
            if preview {
                self.saw_preview.store(true, Ordering::SeqCst);
                let _ = self.entered.lock().unwrap().send(());
                while !self.aborted.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err(anyhow!("aborted"));
            }
            assert!(!self.aborted.load(Ordering::SeqCst));
            Ok(Transcript {
                text: "final".into(),
                doubtful: Vec::new(),
                language: language.unwrap_or("pt").into(),
            })
        }

        fn abort(&self) {
            self.aborted.store(true, Ordering::SeqCst);
        }

        fn clear_abort(&self) {
            self.aborted.store(false, Ordering::SeqCst);
        }
    }

    #[test]
    fn stop_tap_aborts_an_in_flight_preview_and_still_transcribes_the_final_text() {
        let audio = recording(&[(4.0, true)]);
        let (entered, started) = mpsc::channel();
        let engine = Arc::new(PreviewAbort {
            entered: Mutex::new(entered),
            aborted: AtomicBool::new(false),
            saw_preview: AtomicBool::new(false),
        });
        let source = audio.clone();
        let worker = Worker::start(
            Arc::clone(&engine),
            Arc::default(),
            Session::new(&[]),
            move |from| source.get(from..).unwrap_or_default().to_vec(),
            |_| {},
        );
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let assembly = worker.finish(audio, &[]).unwrap();
        assert!(engine.saw_preview.load(Ordering::SeqCst));
        assert_eq!(assembly.text, "final");
    }
}
