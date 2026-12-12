# Security policy

Pickforge Lalia (formerly PickScribe) is a Linux dictation daemon with an Android app in development. The daemon records your microphone while you dictate, transcribes the audio locally with Whisper, optionally cleans the transcript with Claude, and pastes the result into the focused app.

## What leaves the machine, and when

| Data | Leaves the machine? | When |
| --- | --- | --- |
| Microphone audio | Never | Transcribed locally. The microphone is open only while a recording runs. |
| Transcript text | Only after Right Alt (cleanup mode) | Sent to the Anthropic Messages API for cleanup. Shift + Right Alt at either tap never sends it. |
| Dictionary | Only after Right Alt (cleanup mode) | Its terms and corrections go with the transcript, to guide the cleanup. |
| AI dictations, again | Every `review_every` AI dictations | Sent once more, with the words Whisper was unsure about, to look for misheard words. Raw dictations never are. Set `review_every = 0` to stop it. |
| History | Never | The last `history_limit` dictations, in `~/.local/share/pickscribe/history.jsonl` with mode 600. |
| API key | Only to the Anthropic API | Read from `~/.config/pickscribe/env` or `ANTHROPIC_API_KEY`. Never logged. |
| Settings | Never | `~/.config/pickscribe/pickscribe.toml` |
| Update check | Release builds, at start and every hour (or manually via `lalia update --check`) | A request to `github.com/pickforge/pickscribe/releases/latest/download/update.json`. GitHub sees your IP address and a `lalia/<version>` user agent. No text, audio, or settings go with it. Set `update_check = false` or `LALIA_NO_UPDATE_CHECK=1` (legacy `PICKSCRIBE_NO_UPDATE_CHECK=1` also works) to stop automatic checks. |

AI mode opens the HTTPS connection to Anthropic when recording starts, before any text exists. This connection sends no transcript or API key.

Lalia sends no telemetry or crash reports. Logs contain errors and timings only, never transcripts. History keeps text, never audio; set `history_limit = 0` to keep none.

## Updates

Release builds replace their own binary, and that binary can read the keyboard and the microphone. So an update installs only when the manifest `update.json` has a valid minisign (Ed25519) signature from the Pickforge update key, whose public key is built into Lalia. The manifest names the version and the SHA-256 of each file. Lalia never installs an older or equal version, checks the version again just before it installs, and keeps the old binary as `lalia.prev`. The update key signs only in the release workflow on a version tag. Builds from source never update themselves.

The Android app is signed with the Pickforge release key, and Android refuses an update signed with any other key. The app checks the SHA-256 from the manifest before it opens the system installer, which asks you to confirm. It needs the "install unknown apps" permission for that.

## Local access

- Right Alt is read from `/dev/input`, which needs membership in the `input` group. That group can read every keystroke, so Lalia tracks held keys to detect Right Alt taps. It stores no keystrokes.
- The pasted text stays on the Wayland clipboard until something else replaces it. Clipboard managers, such as Omarchy's clipboard history, keep their own copy.
- The control socket lives in `$XDG_RUNTIME_DIR`, which only your user can open. Its status stream holds state and timings, never text.
- The capsule shows the text heard so far while you dictate, in both modes. That text stays in the daemon and on your screen, so a screen share or a screen recording shows it.
- `lalia mcp` (and legacy `pickscribe mcp`) lets AI agents you register read and edit the dictionary. It cannot read history or record audio.
- Keep `~/.config/pickscribe/env` at mode `600`. Use a dedicated Anthropic key with a spend limit.

## Android app

The Android app in `mobile/` records and transcribes on the phone, and never saves audio. Only the update check and download on GitHub and the model downloads from Hugging Face reach the network, and they carry no audio or text. The update check runs when you open the app, and the download only after you tap it. Whisper models come from [ggerganov/whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp). NVIDIA Nemotron 3.5 ASR streaming comes from [csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11](https://huggingface.co/csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11), pinned to one commit, under the [OpenMDW-1.1](https://openmdw.ai/license/1-1/) license. Each file must match its SHA-256 before the app loads it. History, the dictionary, and settings stay in the app's private storage, and Android backups exclude them.

- To insert text, the app puts it on the clipboard and pastes it. The text stays on the clipboard until something else replaces it, as on the desktop. Android does not let the app check later whether the clip is still its own, so it never clears the clipboard. The clip is marked sensitive, but Android does not enforce that mark. A keyboard's clipboard history or a cross-device clipboard sync, such as Link to Windows, may keep a copy.
- With the streaming model, the text so far shows in a caption beside the bubble. Screenshots and screen recordings can capture it.
- Logs hold app names, reasons, and timings, never text.

## Reporting a vulnerability

Please report security issues privately:

- GitHub security advisories: <https://github.com/pickforge/pickscribe/security/advisories/new>
- Email: <security@pickforge.dev>

Do not open public issues for security reports. We aim to acknowledge within a few days.
