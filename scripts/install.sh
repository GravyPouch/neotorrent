#!/usr/bin/env bash
set -euo pipefail

# Build NeoTorrent from source and install it into /Applications.
#
# From a checkout:   ./scripts/install.sh
# Without one:       curl -fsSL https://raw.githubusercontent.com/GravyPouch/neotorrent/feat/native-playback/scripts/install.sh | bash
#
# Environment:
#   NEOTORRENT_REPO   git URL to clone when not run from a checkout
#   NEOTORRENT_REF    branch or tag to clone
#   INSTALL_DIR       where the app goes (default: /Applications)
#   CONFIGURATION     Release (default) or Debug
#   SKIP_FFMPEG=1     don't install ffmpeg (needed to play non-MP4 files)

REPO="${NEOTORRENT_REPO:-https://github.com/GravyPouch/neotorrent.git}"
REF="${NEOTORRENT_REF:-feat/native-playback}"
INSTALL_DIR="${INSTALL_DIR:-/Applications}"
CONFIGURATION="${CONFIGURATION:-Release}"

say() { printf '==> %s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

[ "$(uname -s)" = "Darwin" ] || die "NeoTorrent only runs on macOS."
[ "$(uname -m)" = "arm64" ] || die "NeoTorrent only supports Apple Silicon."
case "$CONFIGURATION" in
    Release|Debug) ;;
    *) die "CONFIGURATION must be Release or Debug." ;;
esac

# xcodebuild only exists with the full Xcode, not the Command Line Tools.
if ! xcodebuild -version >/dev/null 2>&1; then
    die "Xcode is required. Install it from the App Store, open it once, then run:
       sudo xcode-select -s /Applications/Xcode.app"
fi

if ! command -v brew >/dev/null 2>&1; then
    for candidate in /opt/homebrew/bin/brew /usr/local/bin/brew; do
        [ -x "$candidate" ] && eval "$("$candidate" shellenv)" && break
    done
fi
command -v brew >/dev/null 2>&1 || die "Homebrew is required: https://brew.sh"

brew_install() {
    brew list --formula "$1" >/dev/null 2>&1 && return
    say "Installing $1"
    brew install "$1"
}

command -v xcodegen >/dev/null 2>&1 || brew_install xcodegen
command -v git >/dev/null 2>&1 || brew_install git
if [ -z "${SKIP_FFMPEG:-}" ] && ! command -v ffmpeg >/dev/null 2>&1; then
    brew_install ffmpeg
fi

# rustup picks up the toolchain pinned in rust-toolchain.toml.
export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v cargo >/dev/null 2>&1; then
    brew_install rustup
    export PATH="$(brew --prefix rustup)/bin:$PATH"
    rustup default stable
fi
export CARGO_BIN_DIR="$(dirname "$(command -v cargo)")"

# Use the checkout this script lives in, or clone one.
SOURCE=""
CLONED=""
if [ -n "${BASH_SOURCE[0]:-}" ] && [ -f "${BASH_SOURCE[0]}" ]; then
    candidate="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
    [ -f "$candidate/apps/NeoTorrent/project.yml" ] && SOURCE="$candidate"
fi
if [ -z "$SOURCE" ]; then
    CLONED="$(mktemp -d)"
    trap 'rm -rf "$CLONED"' EXIT
    say "Cloning $REPO ($REF)"
    git clone --depth 1 --branch "$REF" "$REPO" "$CLONED/neotorrent"
    SOURCE="$CLONED/neotorrent"
fi
cd "$SOURCE"

say "Building NeoTorrent ($CONFIGURATION); the first build takes a while"
(cd apps/NeoTorrent && xcodegen generate --quiet)
DERIVED="$SOURCE/build/install"
LOG="$(mktemp -t neotorrent-build)"
if ! xcodebuild \
    -project apps/NeoTorrent/NeoTorrent.xcodeproj \
    -scheme NeoTorrent \
    -configuration "$CONFIGURATION" \
    -destination 'platform=macOS,arch=arm64' \
    -derivedDataPath "$DERIVED" \
    build >"$LOG" 2>&1; then
    tail -40 "$LOG" >&2
    die "Build failed. Full log: $LOG"
fi
rm -f "$LOG"

APP="$DERIVED/Build/Products/$CONFIGURATION/NeoTorrent.app"
[ -d "$APP" ] || die "Build finished but $APP is missing."

TARGET="$INSTALL_DIR/NeoTorrent.app"
if pgrep -xq NeoTorrent; then
    say "Quitting the running NeoTorrent"
    osascript -e 'tell application "NeoTorrent" to quit' >/dev/null 2>&1 || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        pgrep -xq NeoTorrent || break
        sleep 0.5
    done
fi

say "Installing to $TARGET"
mkdir -p "$INSTALL_DIR" 2>/dev/null || true
if [ -w "$INSTALL_DIR" ]; then
    rm -rf "$TARGET"
    ditto "$APP" "$TARGET"
else
    sudo rm -rf "$TARGET"
    sudo ditto "$APP" "$TARGET"
fi

say "Installed. Open it with: open \"$TARGET\""
