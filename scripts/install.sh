#!/usr/bin/env sh
# Installs Pickforge Lalia as a systemd user service, downloads the Whisper model once, and starts
# it. By default it installs the latest release. With --from-source it builds this checkout.
# Keeps `pickscribe` working as a symlink alias and `pickscribe.service` as a unit alias.
# Never uses sudo and never moves or deletes existing user data in ~/.config/pickscribe or
# ~/.local/share/pickscribe.
#
#   curl -fsSL https://pickforge.dev/lalia/install.sh | sh
#   scripts/install.sh [--from-source] [--version X.Y.Z]
set -eu

# Everything runs from main, so `curl | sh` never runs a script cut off mid-download.
main() {
  repo_url=https://github.com/pickforge/pickscribe
  target_name=lalia-x86_64-unknown-linux-gnu
  update_pubkey=RWSRmtBvYkZmFJvRqSVURXOJbeH8FGSyIULZ3mftkTt7AkFRVWVjMwDA
  bin_dir=${LALIA_BIN_DIR:-${PICKSCRIBE_BIN_DIR:-$HOME/.local/bin}}
  config_dir=${XDG_CONFIG_HOME:-$HOME/.config}
  unit_dir=$config_dir/systemd/user
  plugin_dir=$config_dir/omarchy/plugins/pickforge.lalia
  legacy_plugin_dir=$config_dir/omarchy/plugins/pickforge.pickscribe
  # Keep existing local data path untouched so user models/config/history never move silently.
  model=${XDG_DATA_HOME:-$HOME/.local/share}/pickscribe/models/ggml-large-v3-turbo.bin
  model_url=https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin
  model_sha256=1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69

  from_source=false
  version=${LALIA_VERSION:-${PICKSCRIBE_VERSION:-}}
  while [ $# -gt 0 ]; do
    case $1 in
      --from-source) from_source=true ;;
      --version)
        [ $# -ge 2 ] || { echo "lalia: --version needs a value" >&2; exit 2; }
        version=$2
        shift
        ;;
      --version=*) version=${1#--version=} ;;
      -h | --help) sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
      *) echo "lalia: unknown option $1" >&2; exit 2 ;;
    esac
    shift
  done

  die() { echo "lalia: $*" >&2; exit 1; }
  need() { for tool in "$@"; do command -v "$tool" >/dev/null 2>&1 || die "missing $tool"; done; }

  need curl sha256sum systemctl wl-copy wtype
  if ! id -nG | tr ' ' '\n' | grep -qx input; then
    echo "lalia: the Right Alt shortcut needs the input group:" >&2
    echo "  sudo usermod -aG input \"\$USER\"  (then log out and back in)" >&2
  fi

  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT

  if $from_source; then
    repo=$(cd "$(dirname "$0")/.." && pwd)
    [ -f "$repo/Cargo.toml" ] || die "--from-source runs from a checkout: git clone $repo_url"
    need cargo
    cargo build --release --locked --manifest-path "$repo/Cargo.toml"
    src=$work/$target_name
    mkdir -p "$src/omarchy"
    cp "${CARGO_TARGET_DIR:-$repo/target}/release/lalia" "$src/"
    cp "$repo/packaging/lalia.service" "$src/"
    cp "$repo/omarchy/manifest.json" "$repo/omarchy/Panel.qml" "$src/omarchy/"
  else
    [ "$(uname -sm)" = "Linux x86_64" ] || die "release builds are for x86_64 Linux; use --from-source"
    grep -qw avx2 /proc/cpuinfo || die "release builds need a CPU with AVX2; use --from-source"
    need tar xz
    if command -v minisign >/dev/null 2>&1; then
      verify_tool=minisign
    elif command -v rsign >/dev/null 2>&1; then
      verify_tool=rsign
    else
      die "missing minisign (required to verify release signatures); install minisign or use --from-source"
    fi
    if [ -n "$version" ]; then
      base=$repo_url/releases/download/v${version#v}
    else
      base=$repo_url/releases/latest/download
    fi
    echo "lalia: downloading ${version:-the latest release}"
    curl -fsSL -o "$work/update.json" "$base/update.json"
    curl -fsSL -o "$work/update.json.minisig" "$base/update.json.minisig"
    if [ "$verify_tool" = minisign ]; then
      minisign -Vm "$work/update.json" -P "$update_pubkey" >/dev/null 2>&1 \
        || die "the release manifest signature does not match"
    else
      rsign verify "$work/update.json" -x "$work/update.json.minisig" -P "$update_pubkey" >/dev/null 2>&1 \
        || die "the release manifest signature does not match"
    fi
    expected=$(awk -v asset="\"$target_name.tar.xz\"" '
      index($0, asset) { in_asset = 1; next }
      in_asset && match($0, /"sha256"[[:space:]]*:[[:space:]]*"[0-9a-fA-F]+"/) {
        val = substr($0, RSTART, RLENGTH)
        sub(/.*"sha256"[[:space:]]*:[[:space:]]*"/, "", val)
        sub(/"$/, "", val)
        print val
        exit
      }
      in_asset && /\}/ { in_asset = 0 }
    ' "$work/update.json")
    [ "${#expected}" -eq 64 ] \
      || die "the signed release manifest has no SHA-256 for $target_name.tar.xz"
    curl -fsSL -o "$work/$target_name.tar.xz" "$base/$target_name.tar.xz"
    printf '%s  %s\n' "$expected" "$work/$target_name.tar.xz" | sha256sum --check --quiet - \
      || die "the download does not match the signed SHA-256"
    tar -xJf "$work/$target_name.tar.xz" -C "$work"
    src=$work/$target_name
    [ -x "$src/lalia" ] || die "the release archive has no lalia binary"
    missing=$(ldd "$src/lalia" | awk '/not found/ {print $1}' || true)
    [ -z "$missing" ] || die "missing system libraries: $(echo "$missing"). Install gtk4, gtk4-layer-shell, and vulkan-icd-loader, or use --from-source"
    "$src/lalia" --version >/dev/null 2>&1 || die "the release build does not run on this system; use --from-source"
  fi

  if [ ! -f "$model" ]; then
    mkdir -p "$(dirname "$model")"
    curl -fL --progress-bar -o "$model.part" "$model_url"
    printf '%s  %s\n' "$model_sha256" "$model.part" | sha256sum --check --quiet -
    mv "$model.part" "$model"
  fi

  mkdir -p "$bin_dir" "$unit_dir"
  # Replace the binary atomically, so a running `lalia` never sees a half-written file.
  # Keeps the previous version, not a copy of this one when the same version is installed again.
  if [ -f "$bin_dir/lalia" ] && ! cmp -s "$bin_dir/lalia" "$src/lalia"; then
    cp -p "$bin_dir/lalia" "$bin_dir/lalia.prev"
  fi
  install -m 755 "$src/lalia" "$bin_dir/.lalia.new"
  mv -f "$bin_dir/.lalia.new" "$bin_dir/lalia"

  # Maintain `pickscribe` as a backward-compatible symlink alias (preserve any prior binary once).
  if [ -f "$bin_dir/pickscribe" ] && [ ! -L "$bin_dir/pickscribe" ]; then
    cp -p "$bin_dir/pickscribe" "$bin_dir/pickscribe.prev"
  fi
  ln -sfn "$bin_dir/lalia" "$bin_dir/pickscribe"

  # Transition any legacy non-symlink pickscribe.service cleanly so only one daemon runs.
  if [ -f "$unit_dir/pickscribe.service" ] && [ ! -L "$unit_dir/pickscribe.service" ]; then
    systemctl --user disable --now pickscribe.service >/dev/null 2>&1 || true
    rm -f "$unit_dir/pickscribe.service"
  fi
  sed "s|@BIN@|$bin_dir/lalia|" "$src/lalia.service" > "$unit_dir/lalia.service"

  # On Omarchy, refresh the bar widget too. The shell reloads plugin files on its own.
  # Preserve existing `pickforge.pickscribe` placements in place so the widget never vanishes.
  if command -v omarchy-shell >/dev/null 2>&1 || [ -d "$config_dir/omarchy" ]; then
    if [ -d "$legacy_plugin_dir" ]; then
      sed 's/pickforge\.lalia/pickforge.pickscribe/g' "$src/omarchy/manifest.json" > "$legacy_plugin_dir/.manifest.json.tmp"
      mv -f "$legacy_plugin_dir/.manifest.json.tmp" "$legacy_plugin_dir/manifest.json"
      sed 's/pickforge\.lalia/pickforge.pickscribe/g' "$src/omarchy/Panel.qml" > "$legacy_plugin_dir/.Panel.qml.tmp"
      mv -f "$legacy_plugin_dir/.Panel.qml.tmp" "$legacy_plugin_dir/Panel.qml"
    fi
    if [ -d "$plugin_dir" ] || [ ! -d "$legacy_plugin_dir" ]; then
      mkdir -p "$plugin_dir"
      install -m 644 "$src/omarchy/manifest.json" "$src/omarchy/Panel.qml" "$plugin_dir/"
    fi
  fi

  systemctl --user daemon-reload
  systemctl --user enable lalia.service >/dev/null
  systemctl --user restart lalia.service
  echo "Pickforge Lalia is running. Tap Right Alt, speak, and tap it again."
}

main "$@"
