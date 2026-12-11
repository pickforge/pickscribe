use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio::{self, Level, Recorder, SAMPLE_RATE};
use crate::cleanup;
use crate::config::{self, Config};
use crate::control::Command;
use crate::dictionary::Dictionary;
use crate::history::{self, Item, Mode};
use crate::live::{self, Assembly, Session};
use crate::output;
use crate::review;
use crate::status::{Hub, State, Timings};
use crate::transcribe::Transcriber;
use crate::update;

/// What the floating capsule shows. `Live` holds the end of the text heard so far while
/// recording. It goes to the screen and nowhere else.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    Listening { raw: bool },
    Thinking { raw: bool },
    Live(String),
    Hidden,
    Notice(String),
}

/// Recordings quieter than this hold no speech; Whisper would invent text for them.
const MIN_SPEECH_RMS: f32 = 0.008;
const MIN_SAMPLES: usize = SAMPLE_RATE as usize / 4;
const NO_SPEECH: &str = "No speech heard";
/// How long an update restart waits after a dictation, so the paste can finish.
const RESTART_AFTER_PASTE: Duration = Duration::from_secs(10);

struct Recording {
    recorder: Recorder,
    /// Transcribes parts while the user speaks. Dropping it cancels that work.
    worker: live::Worker,
    dictionary: Dictionary,
    lock: LockMonitor,
    raw: bool,
    started: Instant,
}

/// What one dictation produced, for the capsule and the status hub.
#[derive(Default)]
struct Outcome {
    notice: Option<&'static str>,
    timings: Option<Timings>,
    saved: bool,
}

impl Outcome {
    fn notice(notice: &'static str) -> Self {
        Self {
            notice: Some(notice),
            ..Self::default()
        }
    }
}

pub struct Controller {
    pub config: Config,
    pub transcriber: Arc<Transcriber>,
    /// Held by the worker of one recording at a time, until the transcriber forgot it.
    pub turn: Arc<Mutex<()>>,
    pub ui: async_channel::Sender<UiEvent>,
    pub level: Level,
    pub hub: Arc<Hub>,
    pub client: cleanup::Client,
    /// Set while a dictionary review runs in the background.
    pub reviewing: Arc<AtomicBool>,
    /// Set by the updater once a new binary is in place.
    pub restart: Arc<AtomicBool>,
}

impl Controller {
    pub fn run(self, commands: Receiver<Command>) {
        let limit = Duration::from_secs(self.config.max_recording_secs);
        let idle_unload = (self.config.idle_unload_secs > 0)
            .then(|| Duration::from_secs(self.config.idle_unload_secs));
        let mut active: Option<Recording> = None;
        let mut finished_at: Option<Instant> = None;
        let mut last_activity = Instant::now();
        let mut model_loaded = true;
        loop {
            // Recording, transcription, cleanup, and paste all happen while `active` is set
            // or inside `finish`, so this point is idle.
            if active.is_none() && self.restart_due(finished_at) {
                update::restart_now();
            }
            if active.is_none()
                && model_loaded
                && idle_unload.is_some_and(|after| last_activity.elapsed() >= after)
            {
                let _turn = self
                    .turn
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                self.transcriber.unload();
                model_loaded = false;
            }
            let unload_in = (active.is_none() && model_loaded)
                .then(|| idle_unload.map(|after| after.saturating_sub(last_activity.elapsed())))
                .flatten();
            let command = match self.next_command(&commands, &mut active, limit, unload_in) {
                Ok(Some(command)) => command,
                Ok(None) => continue,
                Err(_) => return,
            };
            match (command, active.take()) {
                (Command::Toggle { raw }, None) => {
                    active = self.start(raw);
                    if active.is_some() {
                        model_loaded = true;
                        last_activity = Instant::now();
                    }
                }
                (Command::Toggle { raw }, Some(mut recording)) => {
                    recording.raw = raw_at_either_tap(recording.raw, raw);
                    self.finish(recording);
                    finished_at = Some(Instant::now());
                    last_activity = Instant::now();
                    // Taps made while the text was processed are stale.
                    discard_commands(&commands);
                }
                (Command::Cancel, Some(recording)) => {
                    // Stops the worker before hiding, so no live text comes back.
                    drop(recording);
                    last_activity = Instant::now();
                    self.show(UiEvent::Hidden);
                    self.hub.finished(None, false);
                }
                (Command::Cancel, None) => {}
                // Only wakes the loop, which restarts at the top once idle.
                (Command::Restart, current) => active = current,
            }
        }
    }

    /// A review sends text to the API, so the restart waits for it too. The restart also
    /// waits a little after a dictation, because it ends the `wl-copy` that serves the paste.
    fn restart_due(&self, finished_at: Option<Instant>) -> bool {
        self.restart.load(Ordering::SeqCst)
            && !self.reviewing.load(Ordering::SeqCst)
            && finished_at.is_none_or(|at| at.elapsed() >= RESTART_AFTER_PASTE)
    }

    fn next_command(
        &self,
        commands: &Receiver<Command>,
        active: &mut Option<Recording>,
        limit: Duration,
        unload_in: Option<Duration>,
    ) -> Result<Option<Command>, mpsc::RecvError> {
        let Some(recording) = active else {
            let wait = idle_wait(self.restart.load(Ordering::SeqCst), unload_in);
            return match wait {
                None => commands.recv().map(Some),
                Some(timeout) => match commands.recv_timeout(timeout) {
                    Ok(command) => Ok(Some(command)),
                    Err(RecvTimeoutError::Timeout) => Ok(None),
                    Err(RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
                },
            };
        };
        if recording.lock.locked() {
            active.take();
            discard_commands(commands);
            self.show(UiEvent::Notice("Session locked".into()));
            self.hub.finished(None, false);
            return Ok(None);
        }
        match commands.recv_timeout(
            limit
                .saturating_sub(recording.started.elapsed())
                .min(Duration::from_secs(1)),
        ) {
            Ok(command) => Ok(Some(command)),
            // Reaching the length limit stops the recording as if the key was tapped.
            Err(RecvTimeoutError::Timeout) if recording.started.elapsed() >= limit => {
                Ok(Some(Command::Toggle { raw: recording.raw }))
            }
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
        }
    }

    fn start(&self, raw: bool) -> Option<Recording> {
        let lock = LockMonitor::start(session_locked);
        match Recorder::start(self.level.clone(), self.config.max_recording_secs) {
            Ok(recorder) => {
                self.show(UiEvent::Listening { raw });
                self.hub.set_state(State::Listening, raw);
                if !raw && config::api_key().is_some() {
                    self.client.warm_up();
                }
                let dictionary = Dictionary::load().unwrap_or_else(|err| {
                    eprintln!("pickscribe: {err:#}");
                    Dictionary::default()
                });
                let captured = recorder.captured();
                let ui = self.ui.clone();
                let corrections = dictionary.clone();
                let worker = live::Worker::start(
                    Arc::clone(&self.transcriber),
                    Arc::clone(&self.turn),
                    Session::new(&dictionary.terms()),
                    move |from| captured.since(from),
                    move |text| {
                        let _ = ui.send_blocking(UiEvent::Live(live_end(&corrections, &text)));
                    },
                );
                Some(Recording {
                    recorder,
                    worker,
                    dictionary,
                    lock,
                    raw,
                    started: Instant::now(),
                })
            }
            Err(err) => {
                eprintln!("pickscribe: {err:#}");
                self.show(UiEvent::Notice("Microphone unavailable".into()));
                None
            }
        }
    }

    fn finish(&self, recording: Recording) {
        let stopped = Instant::now();
        let Recording {
            recorder,
            worker,
            dictionary,
            lock,
            raw,
            ..
        } = recording;
        // First, so the worker starts no preview that the last transcription would wait for.
        worker.quiet();
        let pcm = recorder.finish();
        // Read again, so a term or a correction added while recording still applies to this
        // dictation.
        let dictionary = Dictionary::load().unwrap_or_else(|err| {
            eprintln!("pickscribe: {err:#}");
            dictionary
        });
        let focus = output::Focus::capture();
        self.show(UiEvent::Thinking { raw });
        self.hub.set_state(State::Thinking, raw);
        let outcome = match self.heard(worker, pcm, &dictionary) {
            Ok(heard) => self.process(heard, &dictionary, raw, stopped, &focus, &lock),
            Err(notice) => Outcome::notice(notice),
        };
        self.show(match outcome.notice {
            Some(notice) => UiEvent::Notice(notice.into()),
            None => UiEvent::Hidden,
        });
        self.hub.finished(outcome.timings, outcome.saved);
    }

    /// Waits for the part in progress and the tail, after the speech checks.
    fn heard(
        &self,
        worker: live::Worker,
        pcm: Vec<f32>,
        dictionary: &Dictionary,
    ) -> Result<Heard, &'static str> {
        if pcm.len() < MIN_SAMPLES || audio::peak_window_rms(&pcm) < MIN_SPEECH_RMS {
            return Err(NO_SPEECH);
        }
        let audio_ms = pcm.len() as u64 * 1000 / u64::from(SAMPLE_RATE);
        let started = Instant::now();
        match worker.finish(pcm, &dictionary.terms()) {
            Ok(assembly) if assembly.text.is_empty() => Err(NO_SPEECH),
            Ok(assembly) => Ok(Heard {
                assembly,
                audio_ms,
                transcribe_ms: millis(started.elapsed()),
            }),
            Err(err) => {
                eprintln!("pickscribe: transcription failed: {err:#}");
                Err("Transcription failed")
            }
        }
    }

    fn process(
        &self,
        heard: Heard,
        dictionary: &Dictionary,
        raw: bool,
        stopped: Instant,
        focus: &output::Focus,
        lock: &LockMonitor,
    ) -> Outcome {
        let Heard {
            assembly,
            audio_ms,
            transcribe_ms,
        } = heard;
        let transcript = dictionary.apply(&assembly.text);
        let started = Instant::now();
        let (text, mode, notice) = if raw {
            (transcript.clone(), Mode::Raw, None)
        } else {
            self.cleaned(dictionary, &transcript)
        };
        let cleanup_ms = (!raw).then(|| millis(started.elapsed()));
        if text.is_empty() {
            return Outcome::notice(NO_SPEECH);
        }
        let mut item = Item::new(mode, text, transcript, audio_ms);
        item.doubtful = assembly.doubtful;
        let delivery = output::deliver(
            &item.text,
            focus,
            || lock.locked(),
            || lock.check(session_locked),
        );
        item.delivered = delivery == output::Delivery::Pasted;
        let timings = Timings {
            audio_ms,
            transcribe_ms,
            cleanup_ms,
            total_ms: millis(stopped.elapsed()),
            mode,
        };
        eprintln!(
            "pickscribe: {audio_ms} ms of audio in {} parts, {transcribe_ms} ms of transcription after the stop, cleanup {} ms, pasted after {} ms",
            assembly.parts,
            cleanup_ms.unwrap_or(0),
            timings.total_ms
        );
        let saved = self.save(&item);
        let notice = delivery.notice(saved).or(notice);
        if saved && mode == Mode::Ai {
            self.review_later();
        }
        Outcome {
            notice,
            timings: Some(timings),
            saved,
        }
    }

    /// Starts a background dictionary review when enough AI dictations piled up.
    fn review_later(&self) {
        if self.config.review_every == 0 || self.reviewing.swap(true, Ordering::SeqCst) {
            return;
        }
        let reset = ReviewGuard(Arc::clone(&self.reviewing));
        let client = self.client.clone();
        let config = self.config.clone();
        let hub = Arc::clone(&self.hub);
        std::thread::spawn(move || {
            let _reset = reset;
            review::run_due(&client, &config, &hub);
        });
    }

    /// Cleanup problems never lose the dictation: the raw transcript is pasted instead.
    fn cleaned(
        &self,
        dictionary: &Dictionary,
        transcript: &str,
    ) -> (String, Mode, Option<&'static str>) {
        let Some(key) = config::api_key() else {
            return (
                transcript.to_string(),
                Mode::Raw,
                Some("No API key · raw text pasted"),
            );
        };
        match self
            .client
            .clean(&self.config, dictionary, &key, transcript)
        {
            Ok(text) => cleaned_text(dictionary, transcript, &text),
            Err(err) => {
                eprintln!("pickscribe: cleanup failed: {err:#}");
                let notice = if err.is::<cleanup::Answered>() {
                    "Cleanup answered instead · raw text pasted"
                } else {
                    "Cleanup failed · raw text pasted"
                };
                (transcript.to_string(), Mode::Raw, Some(notice))
            }
        }
    }

    fn save(&self, item: &Item) -> bool {
        if self.config.history_limit == 0 {
            return false;
        }
        match history::append(item, self.config.history_limit) {
            Ok(()) => true,
            Err(err) => {
                eprintln!("pickscribe: cannot save history: {err:#}");
                false
            }
        }
    }

    fn show(&self, event: UiEvent) {
        let _ = self.ui.send_blocking(event);
    }
}

/// The transcript of a stopped recording, before the dictionary and cleanup.
struct Heard {
    assembly: Assembly,
    audio_ms: u64,
    /// Spent after the stop tap.
    transcribe_ms: u64,
}

/// The capsule shows only the end of the text, with the dictionary corrections the pasted
/// text will have.
fn live_end(dictionary: &Dictionary, text: &str) -> String {
    const SHOWN_CHARS: usize = 240;
    let skip = text.chars().count().saturating_sub(SHOWN_CHARS);
    let start = text
        .char_indices()
        .nth(skip)
        .map_or(text.len(), |(at, _)| at);
    dictionary.apply(&text[start..])
}

fn discard_commands(commands: &Receiver<Command>) {
    while commands.try_recv().is_ok() {}
}

fn idle_wait(restarting: bool, unload_in: Option<Duration>) -> Option<Duration> {
    let restart_wait = restarting.then_some(Duration::from_secs(1));
    match (restart_wait, unload_in) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn raw_at_either_tap(start: bool, stop: bool) -> bool {
    start || stop
}

fn cleaned_text(
    dictionary: &Dictionary,
    transcript: &str,
    text: &str,
) -> (String, Mode, Option<&'static str>) {
    if text.trim().is_empty() {
        (
            transcript.to_string(),
            Mode::Raw,
            Some("Cleanup empty · raw text pasted"),
        )
    } else {
        (dictionary.apply(text), Mode::Ai, None)
    }
}

struct ReviewGuard(Arc<AtomicBool>);

impl Drop for ReviewGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Checks beside the microphone startup and remembers any lock through delivery.
struct LockMonitor {
    locked: Arc<AtomicBool>,
    stop: mpsc::Sender<()>,
}

impl LockMonitor {
    fn start(check: impl Fn() -> bool + Send + 'static) -> Self {
        let locked = Arc::new(AtomicBool::new(false));
        let state = Arc::clone(&locked);
        let (stop, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            loop {
                // A failed check must not allow delivery from an unchecked recording.
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(&check)).unwrap_or(true) {
                    state.store(true, Ordering::SeqCst);
                    return;
                }
                if receiver.recv_timeout(Duration::from_secs(1)) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
            }
        });
        Self { locked, stop }
    }

    fn locked(&self) -> bool {
        self.locked.load(Ordering::SeqCst)
    }

    fn check(&self, check: impl FnOnce() -> bool) -> bool {
        if self.locked() || check() {
            self.locked.store(true, Ordering::SeqCst);
        }
        self.locked()
    }

    fn stop(&self) -> bool {
        let _ = self.stop.send(());
        self.locked()
    }
}

impl Drop for LockMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock_value(program: &str, args: &[&str]) -> Option<bool> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| parse_lock_value(&String::from_utf8_lossy(&output.stdout)))
        .flatten()
}

fn parse_lock_value(value: &str) -> Option<bool> {
    match value.trim() {
        "true" | "yes" => Some(true),
        "false" | "no" => Some(false),
        _ => None,
    }
}

fn session_locked() -> bool {
    session_locked_from(lock_value("omarchy-shell", &["lock", "isLocked"]), || {
        let session = logind_session(std::env::var("XDG_SESSION_ID").ok());
        lock_value(
            "loginctl",
            &["show-session", &session, "--property=LockedHint", "--value"],
        )
    })
}

fn logind_session(session: Option<String>) -> String {
    session
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| "auto".into())
}

fn session_locked_from(omarchy: Option<bool>, logind: impl FnOnce() -> Option<bool>) -> bool {
    omarchy.or_else(logind).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_at_either_tap_skips_cleanup() {
        for (start, stop, raw) in [
            (false, false, false),
            (true, false, true),
            (false, true, true),
            (true, true, true),
        ] {
            assert_eq!(raw_at_either_tap(start, stop), raw);
        }
    }

    #[test]
    fn empty_cleanup_keeps_the_transcript() {
        let (text, mode, notice) = cleaned_text(&Dictionary::default(), "hello", " ");
        assert_eq!(text, "hello");
        assert_eq!(mode, Mode::Raw);
        assert!(notice.is_some());
    }

    #[test]
    fn review_flag_resets_on_return_and_panic() {
        let flag = Arc::new(AtomicBool::new(true));
        {
            let _guard = ReviewGuard(Arc::clone(&flag));
        }
        assert!(!flag.load(Ordering::SeqCst));
        flag.store(true, Ordering::SeqCst);
        let _ = std::panic::catch_unwind(|| {
            let _guard = ReviewGuard(Arc::clone(&flag));
            panic!("review failed");
        });
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn lock_checks_prefer_omarchy_and_allow_unreadable_state() {
        assert!(session_locked_from(Some(true), || panic!(
            "unexpected fallback"
        )));
        assert!(!session_locked_from(Some(false), || panic!(
            "unexpected fallback"
        )));
        assert!(session_locked_from(None, || Some(true)));
        assert!(!session_locked_from(None, || Some(false)));
        assert!(!session_locked_from(None, || None));
    }

    #[test]
    fn lock_replies_accept_both_services() {
        assert_eq!(parse_lock_value("true\n"), Some(true));
        assert_eq!(parse_lock_value("yes\n"), Some(true));
        assert_eq!(parse_lock_value("false"), Some(false));
        assert_eq!(parse_lock_value("no"), Some(false));
        assert_eq!(parse_lock_value(""), None);
        assert_eq!(parse_lock_value("error"), None);
    }

    #[test]
    fn logind_uses_auto_without_a_session_id() {
        assert_eq!(logind_session(None), "auto");
        assert_eq!(logind_session(Some(String::new())), "auto");
        assert_eq!(logind_session(Some("7".into())), "7");
    }

    fn wait_for_lock(monitor: &LockMonitor) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !monitor.locked() {
            assert!(Instant::now() < deadline, "lock was not latched");
            std::thread::yield_now();
        }
    }

    #[test]
    fn lock_monitor_stop_and_drop_do_not_wait_for_an_in_flight_poll() {
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let monitor = LockMonitor::start(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap()
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let (stopped, result) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let locked = monitor.stop();
            drop(monitor);
            stopped.send(locked).unwrap();
        });
        let locked = result.recv_timeout(Duration::from_millis(500));
        release.send(false).unwrap();
        worker.join().unwrap();
        assert!(!locked.expect("stop waited for the poll"));
    }

    #[test]
    fn lock_monitor_latches_a_lock_and_unlock_during_processing() {
        let (entered, started) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let monitor = LockMonitor::start(move || {
            entered.send(()).unwrap();
            wait.recv().unwrap()
        });
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        // Processing runs while the poll is in flight.
        release.send(true).unwrap();
        wait_for_lock(&monitor);
        // The session has unlocked by the time delivery checks it again.
        assert!(monitor.check(|| panic!("a latched lock must not wait for another check")));
        let delivery = output::deliver(
            "processed dictation",
            &output::Focus::default(),
            || monitor.locked(),
            || panic!("a latched lock must not reach dispatch"),
        );
        assert_eq!(delivery, output::Delivery::SessionLocked { copied: false });
        assert_eq!(
            delivery.notice(true),
            Some("Session locked · text in history")
        );
        assert!(monitor.stop());
    }

    #[test]
    fn lock_cancel_discards_queued_taps_but_keeps_future_commands() {
        let monitor = LockMonitor::start(|| true);
        wait_for_lock(&monitor);
        let (sender, commands) = mpsc::channel();
        sender.send(Command::Toggle { raw: false }).unwrap();
        sender.send(Command::Cancel).unwrap();
        sender.send(Command::Toggle { raw: true }).unwrap();
        assert!(monitor.locked());
        discard_commands(&commands);
        assert!(matches!(
            commands.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        sender.send(Command::Toggle { raw: false }).unwrap();
        assert!(matches!(
            commands.recv().unwrap(),
            Command::Toggle { raw: false }
        ));
    }

    #[test]
    fn lock_monitor_cancels_when_the_session_locks_during_recording() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let checks = Arc::clone(&calls);
        let (checked, replies) = mpsc::channel();
        let monitor = LockMonitor::start(move || {
            let locked = checks.fetch_add(1, Ordering::SeqCst) > 0;
            checked.send(locked).unwrap();
            locked
        });
        assert!(!replies.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(replies.recv_timeout(Duration::from_secs(2)).unwrap());
        wait_for_lock(&monitor);
        assert!(monitor.stop());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
