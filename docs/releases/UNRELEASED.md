PickScribe 0.3.0 replaces the Tauri desktop app with a lean Linux daemon, and adds the first Android release. From this version on, both update themselves from signed releases.

## Install or upgrade

```bash
curl -fsSL https://pickforge.dev/pickscribe/install.sh | bash
```

The Tauri app (v0.2.1) cannot update to this version on its own. Run the command above once. It leaves your old `config.toml`, `env`, and `pickscribe.db` untouched.

Release builds are for x86_64 CPUs with AVX2 (Intel since 2013, AMD since 2015). They link the system GTK4, gtk4-layer-shell, and Vulkan loader, so they need a current distribution such as Arch. On other systems, run `scripts/install.sh --from-source`.

On Android, download `pickscribe-android-arm64-v8a.apk` below and open it on the phone. If you installed a build of your own before, uninstall it first: this APK has a new signing key, and Android refuses to update across keys. Uninstalling removes the app's models, history, and settings.

## Desktop

- Tap Right Alt to dictate with Claude Haiku 5.5 cleanup, Shift + Right Alt for a raw transcript that stays on the machine, and Esc to cancel.
- A floating capsule in the Pickforge colors shows the sound waves while you speak and a pulse while PickScribe thinks. It never takes focus.
- Whisper `large-v3-turbo` stays loaded on the GPU through Vulkan. It transcribes while you speak, one part at each pause, so the stop tap waits only for the last part.
- Each recording picks the most likely of your configured languages.
- Cleanup rewrites a dictated question instead of answering it. If the model answers anyway, PickScribe pastes the raw text.
- A dictionary of terms and corrections in `~/.config/pickscribe/dictionary.txt`, editable with `pickscribe dict` and by AI agents through `pickscribe mcp`.
- Every 10 AI dictations, PickScribe looks for misheard words and suggests corrections. Nothing changes without your yes.
- A local history keeps recent dictations, so text is not lost when no field had focus.
- On Omarchy, a bar widget shows the state, the history, the dictionary, and a "Restart to update" button.
- Settings live in `~/.config/pickscribe/pickscribe.toml`.

## Android

- A bubble over text fields starts and stops dictation. Whisper Large Turbo transcribes on the phone and the text goes in at the cursor. The app has no AI cleanup yet.
- On Snapdragon phones, Whisper runs on the NPU, about five times faster than on the CPU.
- The text of each part shows beside the bubble at each pause.
- NVIDIA Nemotron 3.5 ASR streaming is an option that shows the text while you speak.
- The app uses less battery while you dictate and between dictations.
- Whisper no longer writes a phrase several times when it loops, or a run of dots for a pause.
- The bubble rests against the left or right edge, and keeps its place when the phone rotates or a foldable opens.

## Updates

- The daemon checks GitHub for a new release when it starts and every hour, and never downloads one on its own. Run `pickscribe update` or use the bar widget. It checks the release signature and the SHA-256, keeps the old binary as `pickscribe.prev`, and restarts when no dictation is running. Turn the check off with `update_check = false`.
- The Android app checks when you open it. One tap downloads the APK, checks its SHA-256, and opens the Android installer, which accepts only an APK with the same signing key.
- Each release carries `update.json`, signed with the Pickforge update key, and a SHA-256 file for every asset.
