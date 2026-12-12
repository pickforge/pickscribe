<p align="center">
  <img src="assets/branding/pickscribe-hero-plate.svg" alt="PickScribe" width="100%">
</p>

# PickScribe

Dictation for Linux. Tap Right Alt, speak, and tap it again. PickScribe transcribes your speech on your own GPU, cleans the text with Claude, and pastes it into the app you are using. An [Android app](#android) is in development.

<p align="center">
  <img src="assets/branding/pickscribe-diptych-plate.svg" alt="Calliope writing on a marble tablet" width="100%">
</p>

A small capsule floats at the bottom of the screen while you dictate. It shows the sound waves while it listens and a moving pulse while it thinks. While you speak, it also shows the end of the text heard so far, since Whisper transcribes during the recording and not only after it. It never takes keyboard focus, and clicks pass through it.

| Shortcut | What it does |
| --- | --- |
| Right Alt | Start or stop dictation. The text goes through AI cleanup. Accent-colored bars. |
| Shift + Right Alt | Start or stop dictation. The raw transcript is pasted and never leaves your machine. Text-colored bars. |
| Esc | Discard the current recording. |

Right Alt only counts when you tap it alone, so AltGr characters and Alt shortcuts keep working. Shift selects raw mode.

Esc also reaches the focused app. It does nothing in PickScribe while the capsule is thinking.

The capsule uses the Pickforge colors, as the phone does.

## Requirements

PickScribe needs Wayland with wlr-layer-shell support: Hyprland, other wlroots compositors, or KDE. It reads the focused window from Hyprland to choose the paste shortcut; on other compositors it always pastes with Ctrl+V. The focus guard only runs on Hyprland.

On Arch Linux:

```bash
sudo pacman -S --needed rust cmake clang shaderc vulkan-headers vulkan-icd-loader gtk4 gtk4-layer-shell pipewire alsa-lib wl-clipboard wtype
sudo usermod -aG input "$USER"
```

Log out and back in after joining the `input` group. PickScribe reads Right Alt directly from the keyboard, so the shortcut needs no compositor setup.

You also need a Vulkan driver for your GPU, such as `vulkan-radeon` for AMD.

## Install

```bash
curl -fsSL https://pickforge.dev/pickscribe/install.sh | bash
```

The script downloads the latest release and checks its SHA-256. It also downloads the Whisper `large-v3-turbo` model (1.6 GB, checked against its SHA-256), installs `~/.local/bin/pickscribe`, and starts it as the `pickscribe` systemd user service. Release builds are for x86_64 CPUs with AVX2 (Intel since 2013, AMD since 2015) and link the system GTK4, gtk4-layer-shell, and Vulkan loader, so they need a current distribution such as Arch.

To build from source instead, clone the repository and run `scripts/install.sh --from-source`. Run it again after `git pull` to update.

## Updates

A release build checks for a new version when it starts and every hour. It never downloads one on its own. When a new version exists, `pickscribe status` and the Omarchy bar widget show it. Run `pickscribe update`, or use "Restart to update" in the widget. PickScribe checks the release signature and the SHA-256 of the download, replaces the binary, keeps the old one as `pickscribe.prev`, and restarts when no dictation is running. Set `update_check = false` in `pickscribe.toml`, or `PICKSCRIBE_NO_UPDATE_CHECK=1`, to turn the check off. Builds from source never update themselves.

For AI cleanup, create an Anthropic API key in the [Anthropic console](https://console.anthropic.com/). A dedicated key with a low spend limit is safest. Put it in `~/.config/pickscribe/env`:

```bash
mkdir -p ~/.config/pickscribe
printf 'ANTHROPIC_API_KEY=%s\n' 'sk-ant-...' >> ~/.config/pickscribe/env
chmod 600 ~/.config/pickscribe/env
```

PickScribe reads the key for each dictation, so no restart is needed. Without a key, Right Alt pastes the raw transcript and the capsule says so.

## Settings

Settings live in `~/.config/pickscribe/pickscribe.toml`. Every setting is optional:

```toml
# Languages you speak. PickScribe picks the most likely one for each recording.
languages = ["pt", "en"]

# Extra cleanup rules, added to the built-in ones.
cleanup_instructions = "Write numbers as digits."

cleanup_model = "claude-haiku-5-5"
# low, medium, high, xhigh, or max. xhigh and max need cleanup_thinking = true.
cleanup_effort = "low"
cleanup_thinking = false

# Recent dictations to keep. 0 keeps none.
history_limit = 500

# Look for misheard words after this many AI dictations. 0 turns it off.
review_every = 10

whisper_model = "/home/you/.local/share/pickscribe/models/ggml-large-v3-turbo.bin"
max_recording_secs = 300
```

Restart the service after you change settings: `systemctl --user restart pickscribe`.

## Dictionary

`~/.config/pickscribe/dictionary.txt` holds names and terms to spell exactly, one per line. A line like `Bitforge -> Pickforge` is a correction: Whisper heard the left side, you meant the right side. PickScribe gives the terms to Whisper, replaces each correction in the text, and tells the cleanup about both. Changes apply to the next dictation.

```bash
pickscribe dict add Pickforge
pickscribe dict add Pickforge --heard Bitforge
pickscribe dict remove Pickforge --heard Bitforge
```

AI coding agents can keep the dictionary for you. `pickscribe mcp` is an MCP server with tools to list, add, and remove entries. Register it once:

```bash
claude mcp add --scope user pickscribe -- ~/.local/bin/pickscribe mcp
codex mcp add pickscribe -- ~/.local/bin/pickscribe mcp
```

The server asks agents to check with you when a word in your message looks misheard, and to record the correction only after you confirm it.

PickScribe also looks for misheard words on its own. After every 10 AI dictations, it sends them to Claude with the words Whisper was unsure about, and asks which ones look like a misheard name or term. Each finding becomes a notification. Clicking it opens the Omarchy panel, where you add it to the dictionary or ignore it. Nothing changes until you add it, and ignored suggestions never come back. Raw dictations are never reviewed. Without Omarchy, use `pickscribe suggestions`, then `pickscribe suggestions accept ID` or `ignore ID`. `pickscribe review` runs a review now.

## History

PickScribe keeps your recent dictations, so text is not lost when no text field had focus. `pickscribe history` lists them, and `pickscribe history copy ID` puts one back on the clipboard. `pickscribe history delete ID` and `pickscribe history clear` remove them.

## Omarchy

On Omarchy, the install script also installs a bar widget. Enable it once with `omarchy plugin enable pickforge.pickscribe`. The icon shows whether PickScribe is listening or thinking. Its panel holds the history, the dictionary, the suggested corrections, and the timings of recent dictations.

## Android

The Android app in `mobile/` shows a bubble over the text field you type in. Tap the bubble, speak, and tap it again. Whisper Large Turbo transcribes on the phone, one part at each pause while you speak, and the final text goes in at the cursor. The faster Nemotron streaming model is an option, and it shows the text so far beside the bubble. The app has no AI cleanup yet. Drag the bubble onto the X to snooze it or hide it in one app. Dropped anywhere else, it slides to the nearest side of the screen, so it never rests over the text. Password fields never show it.

Download `pickscribe-android-arm64-v8a.apk` from the [latest release](https://github.com/pickforge/pickscribe/releases/latest) and open it on the phone. The app checks for a new version when you open it, and one tap downloads it, checks its SHA-256, and opens the Android installer.

To build it yourself, set up the Android SDK with the NDK, CMake 4.1.2, and [fvm](https://fvm.app), connect a phone, and run:

```bash
cd mobile
fvm flutter run --release
```

On Snapdragon phones, Whisper runs on the NPU about five times faster than on the CPU. That needs Qualcomm's Hexagon SDK at build time, in `HEXAGON_SDK_ROOT`. One copy is `/opt/hexagon/6.7.0.0` in the `ghcr.io/snapdragon-toolchain/arm64-android:v0.8` image. Builds without it run Whisper on the CPU.

The setup screen asks for the microphone, the accessibility service that draws the bubble, and a model to download.

## Commands

```bash
pickscribe                         # run the daemon (the service does this)
pickscribe toggle [--raw]          # same as tapping Right Alt (or Shift + Right Alt)
pickscribe cancel                  # same as Esc
pickscribe transcribe file.wav     # transcribe a 16 kHz mono WAV and print the text
pickscribe transcribe --clean f.wav  # same, with AI cleanup
pickscribe clean [--effort low] < t.txt  # clean a transcript from stdin
pickscribe status                  # the daemon state as one JSON line
pickscribe watch                   # the same, live, one line per change
pickscribe update                  # install a new release and restart
```

`toggle` and `cancel` let you bind other keys in your compositor. Logs go to the journal: `journalctl --user -u pickscribe`.

## Privacy

Audio never leaves your machine. With Right Alt, the transcript text and your dictionary go to the Anthropic API for cleanup, and again later for the misheard word review. With Shift + Right Alt at either tap, transcript text never leaves your machine. AI mode opens the HTTPS connection to Anthropic when recording starts, before any text exists.

A release build asks GitHub for the latest release manifest when it starts and every hour, and downloads an update only when you ask for one. GitHub sees your IP address and the PickScribe version, nothing else. Turn it off with `update_check = false`.

Recent dictations stay in `~/.local/share/pickscribe/history.jsonl`, readable only by you. Set `history_limit = 0` to keep none. Clipboard managers, such as Omarchy's clipboard history, keep their own copy of pasted text. See [SECURITY.md](SECURITY.md).

The Android app in `mobile/` keeps audio and text on the phone, and never saves audio. Its network traffic is the update check on GitHub when you open the app, the update download when you tap it, and model downloads from Hugging Face: Whisper models from [ggerganov/whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp), and NVIDIA Nemotron 3.5 ASR streaming from [csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11](https://huggingface.co/csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11), under the [OpenMDW-1.1](https://openmdw.ai/license/1-1/) license. It pastes through the clipboard and leaves the text there, so a keyboard's clipboard history or a cross-device clipboard sync may keep a copy. See [SECURITY.md](SECURITY.md#android-app).

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

For the Android app, in `mobile/`:

```bash
fvm dart format --output=none --set-exit-if-changed .
fvm flutter analyze
fvm flutter test
```

## License

MIT © 2026 Pickforge Studio

---

<p align="center">
  <a href="https://pickforge.dev">
    <img src="assets/branding/pickforge-studio-footer.svg" alt="Pickforge Studio" width="100%">
  </a>
</p>
