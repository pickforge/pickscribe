# Pickforge Lalia 0.4.0

PickScribe adopts Pickforge Studio Brand v3 ("Marble and Ember") and becomes
**Pickforge Lalia** (`lalia`), shipping a standalone installer, signed
self-update continuity across the rename, and refreshed desktop and Android
surfaces.

## Desktop

- **Brand v3 ("Marble and Ember") & rename to Pickforge Lalia**: Adopted the
  Brand v3 Plate artwork, studio Colophon, canonical Tablet icons, GTK4
  Presence/Plinth overlay styling, and Omarchy bar widget (`pickforge.lalia`).
- **Seamless rename continuity**: Crate `pickforge-lalia`, binary `lalia` with
  `pickscribe` symlink/argv[0] compatibility shim, `lalia.service` with
  `Alias=pickscribe.service`, automatic legacy v0.3.x binary/unit migration on
  startup, and transition release archive preserving existing
  `pickforge.pickscribe` Omarchy bar placements.
- **Standalone installer (`scripts/install.sh`)**: POSIX installer requiring no
  `sudo`, with mandatory `minisign` signature verification and exact SHA-256
  enforcement from the verified `update.json` manifest.

## Android

- **Brand v3 mobile refresh**: Marble and Ember theme, GFS Didot display
  typography, canonical Tablet launcher icons, and `CalliopeBust` artwork.
- **Display rename with upgrade continuity**: App display name updated to
  **Lalia** (`pickforge_lalia` Dart package) while preserving `applicationId`
  `dev.pickforge.pickscribe` for seamless in-place updates.
