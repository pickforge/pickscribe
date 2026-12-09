#!/usr/bin/env bash
# Installs PickScribe as a systemd user service, downloads the Whisper model once, and starts
# it. By default it installs the latest release. With --from-source it builds this checkout.
#
#   curl -fsSL https://pickforge.dev/pickscribe/install.sh | bash
#   scripts/install.sh [--from-source] [--version X.Y.Z]
set -euo pipefail

# Everything runs from main, so `curl | bash` never runs a script cut off mid-download.
main() {
  repo_url=https://github.com/pickforge/pickscribe
  target_name=pickscribe-x86_64-unknown-linux-gnu
  bin_dir=${PICKSCRIBE_BIN_DIR:-$HOME/.local/bin}
  config_dir=${XDG_CONFIG_HOME:-$HOME/.config}
  unit_dir=$config_dir/systemd/user
  plugin_dir=$config_dir/omarchy/plugins/pickforge.pickscribe
  model=${XDG_DATA_HOME:-$HOME/.local/share}/pickscribe/models/ggml-large-v3-turbo.bin
  model_url=https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin
  model_sha256=1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69

  from_source=false
  version=${PICKSCRIBE_VERSION:-}
  while [ $# -gt 0 ]; do
    case $1 in
      --from-source) from_source=true ;;
      --version) version=${2:?--version needs a value}; shift ;;
      --version=*) version=${1#--version=} ;;
      -h | --help) sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
      *) echo "pickscribe: unknown option $1" >&2; exit 2 ;;
    esac
    shift
  done

  die() { echo "pickscribe: $*" >&2; exit 1; }
  need() { for tool; do command -v "$tool" >/dev/null || die "missing $tool"; done; }

  need curl sha256sum systemctl wl-copy wtype
  if ! id -nG | tr ' ' '\n' | grep -qx input; then
    echo "pickscribe: the Right Alt shortcut needs the input group:" >&2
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
    cp "${CARGO_TARGET_DIR:-$repo/target}/release/pickscribe" "$src/"
    cp "$repo/packaging/pickscribe.service" "$src/"
    cp "$repo/omarchy/manifest.json" "$repo/omarchy/Panel.qml" "$src/omarchy/"
  else
    [ "$(uname -sm)" = "Linux x86_64" ] || die "release builds are for x86_64 Linux; use --from-source"
    grep -qw avx2 /proc/cpuinfo || die "release builds need a CPU with AVX2; use --from-source"
    need tar xz
    if [ -n "$version" ]; then
      base=$repo_url/releases/download/v${version#v}
    else
      base=$repo_url/releases/latest/download
    fi
    echo "pickscribe: downloading ${version:-the latest release}"
    curl -fsSL -o "$work/$target_name.tar.xz" "$base/$target_name.tar.xz"
    curl -fsSL -o "$work/$target_name.tar.xz.sha256" "$base/$target_name.tar.xz.sha256"
    expected=$(cut -d' ' -f1 "$work/$target_name.tar.xz.sha256")
    echo "$expected  $work/$target_name.tar.xz" | sha256sum --check --quiet - \
      || die "the download does not match its SHA-256"
    tar -xJf "$work/$target_name.tar.xz" -C "$work"
    src=$work/$target_name
    [ -x "$src/pickscribe" ] || die "the release archive has no pickscribe binary"
    missing=$(ldd "$src/pickscribe" | awk '/not found/ {print $1}' || true)
    [ -z "$missing" ] || die "missing system libraries: $(echo $missing). Install gtk4, gtk4-layer-shell, and vulkan-icd-loader, or use --from-source"
    "$src/pickscribe" --version >/dev/null 2>&1 || die "the release build does not run on this system; use --from-source"
  fi

  if [ ! -f "$model" ]; then
    mkdir -p "$(dirname "$model")"
    curl -fL --progress-bar -o "$model.part" "$model_url"
    echo "$model_sha256  $model.part" | sha256sum --check --quiet -
    mv "$model.part" "$model"
  fi

  mkdir -p "$bin_dir" "$unit_dir"
  # Replace the binary atomically, so a running `pickscribe` never sees a half-written file.
  # Keeps the previous version, not a copy of this one when the same version is installed again.
  if [ -f "$bin_dir/pickscribe" ] && ! cmp -s "$bin_dir/pickscribe" "$src/pickscribe"; then
    cp -p "$bin_dir/pickscribe" "$bin_dir/pickscribe.prev"
  fi
  install -m 755 "$src/pickscribe" "$bin_dir/.pickscribe.new"
  mv -f "$bin_dir/.pickscribe.new" "$bin_dir/pickscribe"
  sed "s|@BIN@|$bin_dir/pickscribe|" "$src/pickscribe.service" > "$unit_dir/pickscribe.service"
  # On Omarchy, refresh the bar widget too. The shell reloads plugin files on its own.
  if command -v omarchy-shell >/dev/null || [ -d "$config_dir/omarchy" ]; then
    mkdir -p "$plugin_dir"
    install -m 644 "$src/omarchy/manifest.json" "$src/omarchy/Panel.qml" "$plugin_dir/"
  fi

  systemctl --user daemon-reload
  systemctl --user enable pickscribe.service >/dev/null
  systemctl --user restart pickscribe.service
  echo "PickScribe is running. Tap Right Alt, speak, and tap it again."
}

main "$@"
