# Pickforge Lalia for Omarchy

This folder is an Omarchy shell plugin that shows Lalia in the bar, with a panel for history, the dictionary, and timings.
`scripts/install.sh` copies `manifest.json` and `Panel.qml` into `~/.config/omarchy/plugins/pickforge.lalia/` when Omarchy is present (and also refreshes an existing `~/.config/omarchy/plugins/pickforge.pickscribe/` folder for backward compatibility).
Enable it once with `omarchy plugin enable pickforge.lalia`. The icon appears in the right section of the bar.
To check the panel without the daemon or your screen, run `PATH=<dir with dev/lalia-stub named lalia>:$PATH scripts/omarchy-lab up`.
