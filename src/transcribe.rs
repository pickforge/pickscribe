use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

use crate::audio::SAMPLE_RATE;
use crate::config::Config;

/// Words Whisper gave less than this probability are worth a second look.
const DOUBT_BELOW: f32 = 0.4;
/// Segments Whisper marks as non-speech at or above this probability are dropped.
const NO_SPEECH_DROP: f32 = 0.80;
/// Very short clips (<= 1 s, such as trailing noise bursts or breaths) whose average token
/// confidence is below this threshold are hallucinations rather than real words.
const SHORT_CLIP_MAX_SAMPLES: usize = SAMPLE_RATE as usize;
const SHORT_CLIP_MIN_AVG_PROB: f32 = 0.65;
/// Short clips (<= 1.5 s) that emit physically impossible character rates (> 35 chars/s + 18)
/// below this confidence are prompt-echo hallucinations, not spoken speech.
const ECHO_CLIP_MAX_SAMPLES: usize = SAMPLE_RATE as usize * 3 / 2;
const ECHO_CLIP_MIN_AVG_PROB: f32 = 0.80;
/// Minimum samples whisper.cpp encodes (100 ms); shorter clips would reuse stale mel state.
const MIN_AUDIO_SAMPLES: usize = SAMPLE_RATE as usize / 10;

pub struct Transcript {
    pub text: String,
    /// Words Whisper was unsure about, for the dictionary review.
    pub doubtful: Vec<String>,
    pub language: String,
}

struct Loaded {
    context: WhisperContext,
    /// Allocated lazily on the first transcription of a recording and dropped by `forget`,
    /// so compute buffers are never held between recordings.
    state: Option<WhisperState>,
}

/// Keeps the Whisper model loaded on the GPU while active, and can unload it when idle to
/// release VRAM and system RAM.
pub struct Transcriber {
    model_path: PathBuf,
    loaded: Mutex<Option<Loaded>>,
    abort: Arc<AtomicBool>,
    languages: Vec<String>,
    threads: usize,
}

impl Transcriber {
    pub fn load(config: &Config) -> Result<Self> {
        if !config.whisper_model.is_file() {
            bail!(
                "Whisper model not found at {}",
                config.whisper_model.display()
            );
        }
        for language in &config.languages {
            if whisper_rs::get_lang_id(language).is_none() {
                bail!("unknown language code {language:?} in languages");
            }
        }
        // Route whisper.cpp logs into the `log` facade, which stays silent here.
        whisper_rs::install_logging_hooks();
        let context = load_context(&config.whisper_model)?;
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
        Ok(Self {
            model_path: config.whisper_model.clone(),
            loaded: Mutex::new(Some(Loaded {
                context,
                state: None,
            })),
            abort: Arc::new(AtomicBool::new(false)),
            languages: config.languages.clone(),
            threads,
        })
    }

    /// Loads the model back onto the GPU if it was unloaded while idle.
    pub fn warm_up(&self) -> Result<()> {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if loaded.is_none() {
            let context = load_context(&self.model_path)?;
            *loaded = Some(Loaded {
                context,
                state: None,
            });
        }
        Ok(())
    }

    /// Drops the loaded model and decoding state to release GPU VRAM and system RAM while idle.
    pub fn unload(&self) {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        *loaded = None;
    }

    /// Stops any transcription in progress at the next whisper.cpp abort check.
    pub fn abort(&self) {
        self.abort.store(true, Ordering::Relaxed);
    }

    /// Clears a previous abort request before the next transcription begins.
    pub fn clear_abort(&self) {
        self.abort.store(false, Ordering::Relaxed);
    }

    /// Transcribes 16 kHz mono audio after `prompt`, which holds the glossary and the text
    /// before it. Without a language, it picks one of the configured languages.
    pub fn transcribe(
        &self,
        pcm: &[f32],
        prompt: &str,
        language: Option<&str>,
        preview: bool,
    ) -> Result<Transcript> {
        if self.abort.load(Ordering::Relaxed) {
            bail!("transcription aborted");
        }
        if pcm.len() < MIN_AUDIO_SAMPLES {
            return Ok(Transcript {
                text: String::new(),
                doubtful: Vec::new(),
                language: language.unwrap_or("auto").to_string(),
            });
        }
        let mut guard = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        let loaded = match guard.as_mut() {
            Some(loaded) => loaded,
            None => guard.insert(Loaded {
                context: load_context(&self.model_path)?,
                state: None,
            }),
        };
        let state = match loaded.state.as_mut() {
            Some(state) => state,
            None => loaded.state.insert(loaded.context.create_state()?),
        };
        let language = match language {
            Some(language) => language,
            None => self.pick_language(state, pcm)?,
        };
        if self.abort.load(Ordering::Relaxed) {
            bail!("transcription aborted");
        }
        // Not `set_initial_prompt`, which never frees its copy of the text.
        let prompt_tokens = loaded.context.tokenize(prompt, prompt.len() + 1)?;
        let params =
            self.build_params(language, &prompt_tokens, max_tokens_for(pcm.len()), preview);
        state.full(params, pcm)?;
        if self.abort.load(Ordering::Relaxed) {
            bail!("transcription aborted");
        }
        extract_transcript(&loaded.context, state, language, pcm.len())
    }

    fn build_params<'a, 'b>(
        &self,
        language: &'a str,
        prompt: &'b [i32],
        max_tokens: i32,
        preview: bool,
    ) -> FullParams<'a, 'b> {
        let strategy = if preview {
            SamplingStrategy::Greedy { best_of: 1 }
        } else {
            SamplingStrategy::BeamSearch {
                beam_size: 5,
                patience: -1.0,
            }
        };
        let mut params = FullParams::new(strategy);
        params.set_language(Some(language));
        if !prompt.is_empty() {
            params.set_tokens(prompt);
        }
        params.set_n_threads(self.threads as i32);
        params.set_max_tokens(max_tokens);
        params.set_no_context(true);
        // Keep timestamps enabled internally (without printing them) so Whisper grounds
        // decoding to the real clip duration instead of rambling into trailing zero-padding.
        params.set_no_timestamps(false);
        params.set_suppress_blank(true);
        params.set_suppress_nst(true);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        // Use the raw C callback directly instead of whisper-rs 0.16's `set_abort_callback_safe`,
        // which double-boxes a trait object and casts user_data to `*mut F` (UB + leak).
        // SAFETY: `self.abort` is owned by `&self` and outlives `params` and `state.full`.
        unsafe {
            params.set_abort_callback(Some(abort_callback));
            params.set_abort_callback_user_data(
                std::ptr::from_ref(self.abort.as_ref()) as *mut std::ffi::c_void
            );
        }
        params
    }

    /// Drops the decoding state, which holds the last text, audio, and KV buffers, so nothing
    /// of a recording stays in memory after it ends. The next recording allocates a clean one.
    pub fn forget(&self) {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(loaded) = loaded.as_mut() {
            loaded.state = None;
        }
    }

    /// Picks the most likely of the configured languages. Free detection over all languages
    /// mislabels short Portuguese clips as Spanish or Galician too often. With no configured
    /// language, it names the one Whisper detects, so the caller can keep it.
    fn pick_language(&self, state: &mut WhisperState, pcm: &[f32]) -> Result<&str> {
        if let [only] = self.languages.as_slice() {
            return Ok(only);
        }
        state.pcm_to_mel(pcm, self.threads)?;
        let (detected, probabilities) = state.lang_detect(0, self.threads)?;
        if self.languages.is_empty() {
            return Ok(whisper_rs::get_lang_str(detected).unwrap_or("auto"));
        }
        let score = |language: &str| {
            whisper_rs::get_lang_id(language)
                .and_then(|id| probabilities.get(usize::try_from(id).ok()?).copied())
                .unwrap_or(0.0)
        };
        Ok(best_language(&self.languages, score))
    }
}

fn load_context(path: &std::path::Path) -> Result<WhisperContext> {
    let mut params = WhisperContextParameters::default();
    params.use_gpu(true);
    WhisperContext::new_with_params(path, params)
        .with_context(|| format!("cannot load {}", path.display()))
}

unsafe extern "C" fn abort_callback(user_data: *mut std::ffi::c_void) -> bool {
    // SAFETY: `user_data` points to `Transcriber::abort` for the duration of `state.full`.
    let flag = unsafe { &*(user_data as *const AtomicBool) };
    flag.load(Ordering::Relaxed)
}

fn extract_transcript(
    context: &WhisperContext,
    state: &WhisperState,
    language: &str,
    pcm_len: usize,
) -> Result<Transcript> {
    let eot = context.token_eot();
    let mut text = String::new();
    let mut tokens = Vec::new();
    for segment in state.as_iter() {
        if segment.no_speech_probability() >= NO_SPEECH_DROP {
            continue;
        }
        let seg_tokens = collect_segment_tokens(&segment, eot);
        let seg_text = segment.to_str_lossy()?;
        if is_short_hallucination(pcm_len, &seg_tokens, seg_text.trim().chars().count()) {
            continue;
        }
        text.push_str(&seg_text);
        tokens.extend(seg_tokens);
    }
    let cleaned = drop_repeats(text.trim());
    Ok(Transcript {
        text: cleaned,
        doubtful: doubtful_words(&tokens),
        language: language.to_string(),
    })
}

fn collect_segment_tokens(
    segment: &whisper_rs::WhisperSegment<'_>,
    eot: i32,
) -> Vec<(Vec<u8>, f32)> {
    let mut tokens = Vec::new();
    for index in 0..segment.n_tokens() {
        let Some(token) = segment.get_token(index) else {
            continue;
        };
        // Ids from end-of-text up are special tokens (timestamps, language, EOT), not text.
        if token.token_id() >= eot {
            continue;
        }
        let bytes = token.to_bytes().unwrap_or_default().to_vec();
        tokens.push((bytes, token.token_probability()));
    }
    tokens
}

fn is_short_hallucination(pcm_len: usize, tokens: &[(Vec<u8>, f32)], chars: usize) -> bool {
    if pcm_len > ECHO_CLIP_MAX_SAMPLES || tokens.is_empty() {
        return false;
    }
    let avg = tokens.iter().map(|(_, p)| *p).sum::<f32>() / tokens.len() as f32;
    if pcm_len <= SHORT_CLIP_MAX_SAMPLES && avg < SHORT_CLIP_MIN_AVG_PROB {
        return true;
    }
    let max_plausible_chars = (pcm_len as f32 / SAMPLE_RATE as f32 * 35.0 + 18.0) as usize;
    chars > max_plausible_chars && avg < ECHO_CLIP_MIN_AVG_PROB
}

/// Caps decoded tokens proportionally to clip length so short silent or noisy tails cannot
/// spiral into long hallucinated paragraphs.
fn max_tokens_for(n_samples: usize) -> i32 {
    let seconds = n_samples as f32 / SAMPLE_RATE as f32;
    ((seconds * 16.0).ceil() as i32 + 24).clamp(48, 256)
}

impl crate::live::Engine for Transcriber {
    fn transcribe(
        &self,
        pcm: &[f32],
        prompt: &str,
        language: Option<&str>,
        preview: bool,
    ) -> Result<Transcript> {
        Transcriber::transcribe(self, pcm, prompt, language, preview)
    }

    fn warm_up(&self) {
        if let Err(err) = Transcriber::warm_up(self) {
            eprintln!("pickscribe: cannot warm up model: {err:#}");
        }
    }

    fn abort(&self) {
        Transcriber::abort(self);
    }

    fn clear_abort(&self) {
        Transcriber::clear_abort(self);
    }

    fn forget(&self) {
        Transcriber::forget(self);
    }
}

fn best_language(languages: &[String], score: impl Fn(&str) -> f32) -> &str {
    languages
        .iter()
        .max_by(|a, b| score(a).total_cmp(&score(b)))
        .map_or("auto", String::as_str)
}

/// Keeps one copy of a phrase of three or more words that comes again right after itself, and
/// drops dot-only words Whisper writes for pauses. Mirrors `dropRepeats` on Android.
pub fn drop_repeats(text: &str) -> String {
    let all: Vec<&str> = text.split_whitespace().collect();
    let mut words: Vec<&str> = all
        .iter()
        .copied()
        .filter(|word| !is_dots_only(word))
        .collect();
    let mut keys: Vec<String> = words.iter().map(|word| word_key(word)).collect();
    let mut changed = words.len() < all.len();
    while let Some((start, len)) = find_repeat(&keys) {
        words.drain(start + len..start + 2 * len);
        keys.drain(start + len..start + 2 * len);
        changed = true;
    }
    if changed {
        words.join(" ")
    } else {
        text.to_string()
    }
}

fn find_repeat(keys: &[String]) -> Option<(usize, usize)> {
    for len in (3..=keys.len() / 2).rev() {
        for start in 0..=keys.len() - 2 * len {
            // A block that is itself a short repeat, such as "não, não, não", is real speech.
            if repeat_period(keys, start, len) >= 3 && same_run(keys, start, start + len, len) {
                return Some((start, len));
            }
        }
    }
    None
}

fn is_dots_only(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|c| matches!(c, '.' | '…'))
}

fn word_key(word: &str) -> String {
    let lower = word.to_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    let mut start = 0;
    while start < chars.len() {
        let c = chars[start];
        let next_digit = chars.get(start + 1).is_some_and(|n| n.is_ascii_digit());
        if is_edge_punct(c) || (matches!(c, '.' | ',') && !next_digit) {
            start += 1;
        } else {
            break;
        }
    }
    let mut end = chars.len();
    while end > start && (is_edge_punct(chars[end - 1]) || matches!(chars[end - 1], '.' | ',')) {
        end -= 1;
    }
    chars[start..end].iter().collect()
}

fn is_edge_punct(c: char) -> bool {
    matches!(
        c,
        ';' | ':'
            | '!'
            | '?'
            | '…'
            | '"'
            | '\''
            | '“'
            | '”'
            | '‘'
            | '’'
            | '«'
            | '»'
            | '('
            | ')'
            | '['
            | ']'
    )
}

fn repeat_period(keys: &[String], start: usize, len: usize) -> usize {
    for period in 1..len {
        if len.is_multiple_of(period) && same_run(keys, start, start + period, len - period) {
            return period;
        }
    }
    len
}

fn same_run(keys: &[String], a: usize, b: usize, len: usize) -> bool {
    keys[a..a + len] == keys[b..b + len]
}

/// Joins tokens into words, since a token that starts with a space starts a word, and keeps
/// the words whose least likely token is below `DOUBT_BELOW`.
fn doubtful_words(tokens: &[(Vec<u8>, f32)]) -> Vec<String> {
    let mut words: Vec<(Vec<u8>, f32)> = Vec::new();
    for (bytes, probability) in tokens {
        match words.last_mut() {
            Some((word, lowest)) if !bytes.starts_with(b" ") => {
                word.extend_from_slice(bytes);
                *lowest = lowest.min(*probability);
            }
            _ => words.push((bytes.clone(), *probability)),
        }
    }
    let mut doubtful: Vec<String> = Vec::new();
    for (bytes, lowest) in words {
        let word = String::from_utf8_lossy(&bytes);
        let word = word.trim_matches(|c: char| !c.is_alphanumeric());
        if lowest < DOUBT_BELOW
            && word.chars().any(char::is_alphabetic)
            && !doubtful
                .iter()
                .any(|known| known.eq_ignore_ascii_case(word))
        {
            doubtful.push(word.to_string());
        }
    }
    doubtful
}

/// Whisper copies the spelling it sees in the initial prompt.
pub fn vocabulary_prompt(vocabulary: &[&str]) -> String {
    if vocabulary.is_empty() {
        return String::new();
    }
    format!("Glossary: {}.", vocabulary.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_language_picks_the_highest_configured_score() {
        let languages = vec!["pt".to_string(), "en".to_string()];
        let score = |language: &str| match language {
            "pt" => 0.2,
            "en" => 0.7,
            _ => 0.0,
        };
        assert_eq!(best_language(&languages, score), "en");
        assert_eq!(best_language(&[], score), "auto");
    }

    #[test]
    fn doubtful_words_join_tokens_and_use_the_lowest_probability() {
        let token = |text: &str, p: f32| (text.as_bytes().to_vec(), p);
        let tokens = [
            token(" O", 0.99),
            token(" Bit", 0.9),
            token("forge", 0.2),
            token(",", 0.1),
            token(" bitforge", 0.3),
            token(" é", 0.95),
        ];
        assert_eq!(doubtful_words(&tokens), ["Bitforge"]);
    }

    #[test]
    fn vocabulary_becomes_a_glossary_prompt() {
        assert_eq!(vocabulary_prompt(&[]), "");
        assert_eq!(
            vocabulary_prompt(&["Pickforge", "Prova Clara"]),
            "Glossary: Pickforge, Prova Clara."
        );
    }

    #[test]
    fn max_tokens_and_short_hallucination_guard_behave_as_expected() {
        assert_eq!(max_tokens_for(16_000), 48);
        assert_eq!(max_tokens_for(16_000 * 10), 184);
        assert_eq!(max_tokens_for(16_000 * 25), 256);
        let low = vec![(b" Thank".to_vec(), 0.55), (b" you.".to_vec(), 0.62)];
        let high = vec![(b" Sim".to_vec(), 0.92)];
        let echo = vec![(b" echo".to_vec(), 0.66)];
        assert!(is_short_hallucination(8_000, &low, 10));
        assert!(!is_short_hallucination(8_000, &high, 3));
        assert!(!is_short_hallucination(32_000, &low, 10));
        assert!(is_short_hallucination(15_000, &echo, 72));
        assert!(!is_short_hallucination(15_000, &echo, 10));
    }

    #[test]
    fn drop_repeats_keeps_one_copy_of_looped_phrases_and_drops_pause_dots() {
        let phrase = "E aí, a gente vai testar, grava aí 20 segundos.";
        assert_eq!(
            drop_repeats(&format!("Último cenário. {phrase} {phrase} {phrase}")),
            format!("Último cenário. {phrase}")
        );
        assert_eq!(
            drop_repeats("vai testar agora, Vai testar agora. Pronto"),
            "vai testar agora, Pronto"
        );
        assert_eq!(drop_repeats("não, não, não. Sim"), "não, não, não. Sim");
        assert_eq!(drop_repeats("Tá vendo? ... ... … Então"), "Tá vendo? Então");
        assert_eq!(drop_repeats("... ..."), "");
        assert_eq!(
            drop_repeats("A temperatura é -5. A temperatura é 5."),
            "A temperatura é -5. A temperatura é 5."
        );
        assert_eq!(
            drop_repeats("A dose é .5. A dose é 5."),
            "A dose é .5. A dose é 5."
        );
        assert_eq!(drop_repeats("Vai ou vai. Vai ou vai."), "Vai ou vai.");
    }
}
