PickScribe 0.3.1 focuses on lower idle battery and memory usage, faster transcription, and fewer Whisper hallucinations on trailing silence across both desktop and Android.

## Desktop

- **Zero idle wakeups**: The hidden overlay no longer ticks on monitor VSync (animations cap at 30 fps while active), and keyboard hotplug detection now uses Linux `inotify` + `eventfd` instead of polling `/dev/input` every 3 seconds.
- **Idle VRAM & RAM release**: The Whisper model automatically unloads after 5 minutes of inactivity (`idle_unload_secs = 300` in `~/.config/pickscribe/pickscribe.toml`, `0` to disable) and warms back up in the background when you start speaking. `WhisperState` is now allocated lazily after each recording.
- **Cleaner transcripts on silence**: Grounded Whisper decoding (`no_timestamps = false`), proportional token caps, `no_speech_prob` and short-clip low-confidence/prompt-echo guards, per-part phrase-loop cleanup (`drop_repeats`), and skipping confirmed zero-speech silence while preserving short real words.
- **Lower latency & overhead**: Live previews use greedy decoding and abort immediately on the stop tap, audio capture and pause tracking avoid per-frame allocations, and `history.jsonl` appends in place when under the entry limit.

## Android

- **Much lower idle battery drain**: `DictationService` narrows its accessibility event mask dynamically (0 events when the screen is off or dictating, `TYPE_WINDOWS_CHANGED` only when the keyboard is closed), debounces focus refreshes, and stops polling thermal status every 100 ms in favor of Android's thermal listener.
- **Immediate memory & NPU release**: Idle models and caches unload immediately when the screen turns off or Android reports memory pressure (`onTrimMemory` / `didHaveMemoryPressure`), and `Recorder` frees audio chunks as they stream instead of holding a duplicate copy in memory.
- **Cleaner transcripts & faster UI**: Mirrors the desktop Whisper silence and hallucination guards in `pickscribe_whisper.cpp` and `pipeline.dart`, reuses a persistent Whisper worker isolate with `TransferableTypedData`, slices live captions before dictionary replacement, and skips redrawing the bubble during silent pauses.
- **Missing-model check at the tap**: Tells you right when you tap the bubble if no speech model is downloaded yet, instead of recording first.
