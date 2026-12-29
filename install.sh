#!/usr/bin/env bash
# root-tbw installer for Ubuntu 22.04 / 24.04 / 26.04 (x86_64, arm64).
#
#   curl -fsSL https://raw.githubusercontent.com/geopsllc/root-tbw/main/install.sh | bash
#
# Run it as the account that should own root-tbw (not root; it asks for sudo when it needs it).
# It installs the binary, writes ~/.root-tbw/config.toml and secret.toml from your answers,
# initialises the database, checks everything and starts the systemd service in SHADOW mode
# (intervals are checked and payouts recorded, nothing is sent). The share, the interval and the
# payout address are your validator's on-chain terms (SHARE_DECLARE, sent from your wallet). Run it again to upgrade: your config,
# secret and database are kept and the service is restarted.
#
# Options:
#   --rootless          user service and ~/.local/bin, no sudo at all
#   --from-source       build with Rust instead of downloading a release binary
#   --version TAG       a specific release (default: the latest for this network)
#   --settle-open-window  also settle the interval whose receipt window is still open
#   --dir DIR           config folder (default: ~/.root-tbw)
#   --binary FILE       install this binary instead of downloading or building one
#   --src DIR           use this source tree (for --from-source and the example config)
#   --no-service        install and initialise, but do not install or start the service
#   -y, --yes           no questions: defaults, or TBW_VALIDATOR, TBW_API,
#                       TBW_KEEP, TBW_MEMO
set -euo pipefail

# ---- network of this branch -------------------------------------------------------------------
REPO=geopsllc/root-tbw
BRANCH=main
TAG_PREFIX=v                      # releases: v0.1.0, ...
NETWORK="IceRoot testnet"
API_PUBLIC=https://api-testnet.iceroot.com/api
API_PUBLIC_RATE=240               # a relay allows each client 300 by default
API_LOCAL=http://127.0.0.1:17669/api
NET_ID=testnet                    # network_identifier.network
# ------------------------------------------------------------------------------------------------

usage() {
  cat <<'USAGE'
root-tbw installer. Run as the account that should own root-tbw (not root):

  curl -fsSL https://raw.githubusercontent.com/geopsllc/root-tbw/main/install.sh | bash
  curl -fsSL https://raw.githubusercontent.com/geopsllc/root-tbw/main/install.sh | bash -s -- OPTIONS
  bash install.sh OPTIONS

Options:
  --rootless          user service and ~/.local/bin, no sudo at all
  --from-source       build with Rust instead of downloading a release binary
  --version TAG       a specific release (default: the latest for this network)
  --settle-open-window  also settle the interval whose receipt window is still open
  --dir DIR           config folder (default: ~/.root-tbw)
  --binary FILE       install this binary instead of downloading or building one
  --src DIR           use this source tree (for --from-source and the example config)
  --no-service        install and initialise, but do not install or start the service
  -y, --yes           no questions: defaults, or TBW_VALIDATOR, TBW_API,
                      TBW_KEEP, TBW_MEMO

Re-run to upgrade (or: root-tbw upgrade): config, secret and database are kept, the service is restarted.
USAGE
}

ROOTLESS=0 FROM_SOURCE=0 TAG="" OPEN_WINDOW=0 DIR="$HOME/.root-tbw" BINARY="" SRC="" SERVICE=1 YES=0
while [ $# -gt 0 ]; do
  case "$1" in
    --rootless) ROOTLESS=1 ;;
    --from-source) FROM_SOURCE=1 ;;
    --version) TAG="$2"; shift ;;
    --settle-open-window) OPEN_WINDOW=1 ;;
    --dir) DIR="$2"; shift ;;
    --binary) BINARY="$2"; shift ;;
    --src) SRC="$2"; shift ;;
    --no-service) SERVICE=0 ;;
    -y|--yes) YES=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "unknown option $1 (see --help)" >&2; exit 1 ;;
  esac
  shift
done

say() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33mwarning:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

# questions come from the terminal, also when the script itself arrives through a pipe
TTY=0
if [ "$YES" = 0 ] && { : </dev/tty; } 2>/dev/null; then TTY=1; fi
ask() { # ask VAR "question" default
  local v=""
  if [ "$TTY" = 1 ]; then
    read -r -p "$2 [$3]: " v </dev/tty || true
  fi
  printf -v "$1" '%s' "${v:-$3}"
}
ask_secret() { # ask_secret VAR "question"
  local v=""
  if [ "$TTY" = 1 ]; then
    read -r -s -p "$2: " v </dev/tty || true
    echo >/dev/tty
  fi
  printf -v "$1" '%s' "$v"
}

# ---- checks -------------------------------------------------------------------------------------
[ "$(uname -s)" = Linux ] || die "root-tbw runs on Linux (Ubuntu)"
[ "$(id -u)" != 0 ] || die "run this as the account that should own root-tbw, not as root (it uses sudo when needed)"
case "$(uname -m)" in
  x86_64|amd64) ARCH=x86_64 ;;
  aarch64|arm64) ARCH=aarch64 ;;
  *) die "unsupported CPU $(uname -m): x86_64 and arm64 only" ;;
esac
if [ -r /etc/os-release ]; then
  os=$(. /etc/os-release; echo "${ID:-}:${VERSION_ID:-}")
  case "$os" in
    ubuntu:22.04|ubuntu:24.04|ubuntu:26.04) ;;
    *) warn "tested on Ubuntu 22.04, 24.04 and 26.04; this is $(. /etc/os-release; echo "${PRETTY_NAME:-unknown}")" ;;
  esac
fi
SUDO=""
if [ "$ROOTLESS" = 0 ]; then
  command -v sudo >/dev/null || die "sudo is not installed: run as a user with sudo, or use --rootless"
  SUDO=sudo
fi

apt_need() { # apt_need pkg... : install what is missing
  [ $# -gt 0 ] || return 0
  [ -n "$SUDO" ] || die "missing $*: install them (sudo apt install $*) and run again"
  say "installing $*"
  $SUDO apt-get update -qq && $SUDO DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$@" >/dev/null
}
pkgs=()
command -v curl >/dev/null || pkgs+=(curl)
[ -e /etc/ssl/certs/ca-certificates.crt ] || pkgs+=(ca-certificates)
apt_need ${pkgs[@]+"${pkgs[@]}"}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# ---- the binary ---------------------------------------------------------------------------------
latest_release() {
  curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=50" 2>/dev/null |
    grep -o '"tag_name": *"[^"]*"' | sed 's/.*"\([^"]*\)"$/\1/' |
    grep -E "^${TAG_PREFIX}[0-9]" | head -1 || true
}

REF=$BRANCH
if [ -n "$BINARY" ]; then
  [ -f "$BINARY" ] || die "no file $BINARY"
  cp "$BINARY" "$WORK/root-tbw"
elif [ "$FROM_SOURCE" = 0 ]; then
  [ -n "$TAG" ] || TAG=$(latest_release)
  if [ -z "$TAG" ]; then
    warn "no release published for $NETWORK yet: building from source instead"
    FROM_SOURCE=1
  else
    say "downloading root-tbw $TAG ($ARCH)"
    base="https://github.com/$REPO/releases/download/$TAG"
    curl -fsSL -o "$WORK/root-tbw" "$base/root-tbw-$ARCH-linux" || die "download failed: $base/root-tbw-$ARCH-linux"
    if curl -fsSL -o "$WORK/SHA256SUMS" "$base/SHA256SUMS"; then
      want=$(grep " root-tbw-$ARCH-linux\$" "$WORK/SHA256SUMS" | cut -d' ' -f1)
      got=$(sha256sum "$WORK/root-tbw" | cut -d' ' -f1)
      [ -n "$want" ] && [ "$want" = "$got" ] || die "checksum mismatch for root-tbw-$ARCH-linux"
      say "checksum OK"
    else
      warn "release has no SHA256SUMS; checksum not verified"
    fi
    REF=$TAG
  fi
fi
if [ -z "$BINARY" ] && [ "$FROM_SOURCE" = 1 ]; then
  pkgs=()
  command -v cc >/dev/null || pkgs+=(build-essential)
  [ -n "$SRC" ] || command -v git >/dev/null || pkgs+=(git)
  apt_need ${pkgs[@]+"${pkgs[@]}"}
  if [ -z "$SRC" ]; then
    command -v git >/dev/null || die "git is needed to build from source"
    say "fetching the source ($BRANCH)"
    git clone -q --depth 1 -b "${TAG:-$BRANCH}" "https://github.com/$REPO.git" "$WORK/src" || die "could not clone $REPO"
    SRC="$WORK/src"
  fi
  if ! command -v cargo >/dev/null; then
    [ -x "$HOME/.cargo/bin/cargo" ] || {
      say "installing Rust (rustup, into ~/.cargo)"
      curl -fsSL https://sh.rustup.rs | sh -s -- -y -q --profile minimal >/dev/null
    }
    export PATH="$HOME/.cargo/bin:$PATH"
  fi
  say "building (a few minutes on a small server)"
  CARGO_TARGET_DIR="$WORK/target" cargo build -q --release --locked --manifest-path "$SRC/Cargo.toml"
  cp "$WORK/target/release/root-tbw" "$WORK/root-tbw"
fi
chmod 755 "$WORK/root-tbw"
"$WORK/root-tbw" --version >/dev/null 2>&1 || die "the binary does not run on this machine"

if [ "$ROOTLESS" = 1 ]; then
  BIN_DIR="$HOME/.local/bin"
  mkdir -p "$BIN_DIR"
  install -m 755 "$WORK/root-tbw" "$BIN_DIR/root-tbw"
  case ":$PATH:" in *":$BIN_DIR:"*) ;; *) warn "$BIN_DIR is not in your PATH: log in again, or add it to ~/.profile" ;; esac
  export PATH="$BIN_DIR:$PATH"
else
  BIN_DIR=/usr/local/bin
  $SUDO install -m 755 "$WORK/root-tbw" "$BIN_DIR/root-tbw"
fi
TBW="$BIN_DIR/root-tbw"
say "installed $("$TBW" --version) to $BIN_DIR"

# ---- config and secret --------------------------------------------------------------------------
CFG="$DIR/config.toml"
SECRET="$DIR/secret.toml"
mkdir -p "$DIR"
chmod 700 "$DIR"
# The indexer URL root-tbw derives from a node API (the same rule as its default_indexer).
indexer_for() {
  local a=${1%/}
  case "$a" in
    *iceroot.com*/indexer/api) echo "$a" ;;
    *iceroot.com*/api) echo "${a%/api}/indexer/api" ;;
    *:17669*) echo "${a/:17669/:17670}" ;;
    *:27669*) echo "${a/:27669/:27670}" ;;
    *:7669*) echo "${a/:7669/:7670}" ;;
    *) echo "$a" ;;
  esac
}
# Does the indexer that belongs to node API $1 answer? (any HTTP answer: something serves it)
indexer_answers() {
  local code
  code=$(curl -sS -m 5 -o /dev/null -w '%{http_code}' -X POST -H 'content-type: application/json' \
    -d "{\"network_identifier\":{\"blockchain\":\"iceroot\",\"network\":\"$NET_ID\"}}" "$(indexer_for "$1")/indexer/status" 2>/dev/null) || true
  [ -n "$code" ] && [ "$code" != 000 ]
}
toml_str() { local s=$1; s=${s//\\/\\\\}; s=${s//\"/\\\"}; printf '"%s"' "$s"; }

# written while a fresh install runs, removed once its database is initialised: a config left
# by a run that never got that far is replaced, not kept
PENDING="$DIR/.install-pending"
[ -f "$PENDING" ] && [ -f "$CFG" ] && { say "replacing $CFG: the install that wrote it did not finish"; rm -f "$CFG"; }
UPGRADE=0
if [ -f "$CFG" ]; then
  UPGRADE=1
  say "keeping your config $CFG"
else
  if [ -n "$SRC" ] && [ -f "$SRC/config.example.toml" ]; then
    cp "$SRC/config.example.toml" "$WORK/example.toml"
  else
    curl -fsSL -o "$WORK/example.toml" "https://raw.githubusercontent.com/$REPO/$REF/config.example.toml" || die "could not download the example config"
  fi
  echo
  say "configuration for $NETWORK (Enter keeps the default; change anything later in $CFG)"
  echo "    The share, the interval and the payout address come from your validator's declaration"
  echo "    (SHARE_DECLARE, sent from your wallet); they are not asked here."
  ask V_NAME "Validator name" "${TBW_VALIDATOR:-myvalidator}"
  # the local node only when its indexer answers too: root-tbw reads its history from the indexer
  api_default=$API_PUBLIC
  if curl -fsS -m 3 -o /dev/null -X POST -H 'content-type: application/json' -d '{}' "$API_LOCAL/network/list" 2>/dev/null; then
    if indexer_answers "$API_LOCAL"; then api_default=$API_LOCAL
    else say "the local node API answers, but no indexer at $(indexer_for "$API_LOCAL"): using the public gateway"; fi
  fi
  while :; do
    ask V_API "Node API" "${TBW_API:-$api_default}"
    indexer_answers "$V_API" && break
    msg="no indexer answers at $(indexer_for "$V_API")/indexer/status (root-tbw needs one next to the node API)"
    [ "$TTY" = 1 ] || die "$msg; give TBW_API a node with an indexer, or leave it empty for the public gateway"
    echo "  $msg; give another API"
  done
  while :; do
    ask V_KEEP "Address the rest of the pool is paid to, when the payout address is the validator account (Enter = it stays)" "${TBW_KEEP:-}"
    [ -z "$V_KEEP" ] || [[ "$V_KEEP" =~ ^tice1[02-9ac-hj-np-z]{58}$ ]] && break
    [ "$TTY" = 1 ] || die "keep address must be a tice1 address"
    echo "  a tice1 address (63 characters), or Enter for none"
  done
  ask V_MEMO "Payout memo (public)" "${TBW_MEMO:-$V_NAME - reward sharing}"
  rate=0
  [ "${V_API%/}" = "$API_PUBLIC" ] && rate=$API_PUBLIC_RATE
  # only the first occurrence of each key in the example is replaced
  # values go through the environment: awk -v would interpret backslashes
  T_API="$(toml_str "${V_API%/}")" T_NAME="$(toml_str "$V_NAME")" T_MEMO="$(toml_str "$V_MEMO")" T_RATE="$rate" T_KEEP="$V_KEEP" awk '
    !a && /^api = /                 { print "api = " ENVIRON["T_API"]; a=1; next }
    !r && /^requests_per_minute = / { print "requests_per_minute = " ENVIRON["T_RATE"]; r=1; next }
    !n && /^name = /                { print "name = " ENVIRON["T_NAME"]; n=1; next }
    !k && /^# keep_address = / && ENVIRON["T_KEEP"] != "" { print "keep_address = \"" ENVIRON["T_KEEP"] "\""; k=1; next }
    !m && /^memo = /                { print "memo = " ENVIRON["T_MEMO"]; m=1; next }
    !e && /^enabled = /             { print "enabled = false"; e=1; next }
    { print }' "$WORK/example.toml" > "$WORK/config.toml"
  : > "$PENDING"
  install -m 600 "$WORK/config.toml" "$CFG"
  say "wrote $CFG (payouts in SHADOW mode: nothing is sent until you set payout.enabled = true)"
fi

NEW_SECRET=0
if [ -f "$SECRET" ]; then
  say "keeping your secret file $SECRET"
  chmod 600 "$SECRET"
else
  echo
  say "payouts are signed with the 24-word recovery phrase of the PAYOUT ADDRESS your declaration"
  echo "    names (usually the validator account itself, as imported into your wallet). NOT the"
  echo "    validator (forging) keys, which only your node holds. It is stored only in $SECRET (chmod 600)."
  ask_secret V_PASS "Payout address recovery phrase (Enter to add it later)"
  if [ -n "$V_PASS" ]; then
    ( umask 077; printf 'phrase = %s\n' "$(toml_str "$V_PASS")" > "$SECRET" )
    unset V_PASS
    say "wrote $SECRET"
  else
    ( umask 077; printf '# 24-word recovery phrase of the payout address (not the forging keys)\n# phrase = "..."\n' > "$SECRET" )
    NEW_SECRET=1
    warn "no phrase yet: add it to $SECRET before you enable payouts"
  fi
fi

# ---- database, check, service -------------------------------------------------------------------
echo
if "$TBW" -c "$CFG" status >/dev/null 2>&1; then
  say "keeping your database"
else
  say "initialising the database"
  if [ "$OPEN_WINDOW" = 1 ]; then "$TBW" -c "$CFG" init --settle-open-window; else "$TBW" -c "$CFG" init; fi || {
    if [ -f "$PENDING" ]; then
      # a fresh install: take back what this run made, so that running it again starts clean
      # (a secret file that holds a phrase is never removed)
      rm -f "$CFG" "$DIR/root-tbw.db" "$DIR/root-tbw.db-wal" "$DIR/root-tbw.db-shm" "$PENDING"
      if [ "$NEW_SECRET" = 1 ] && ! grep -q '^[[:space:]]*phrase[[:space:]]*=' "$SECRET"; then rm -f "$SECRET"; fi
      die "initialising the database failed (see above); the config this run wrote was removed, so run the installer again"
    fi
    die "initialising the database failed (see above): fix $CFG and run this installer again"
  }
fi
rm -f "$PENDING"
echo
"$TBW" -c "$CFG" check || die "the check failed: fix $CFG and run this installer again"

if [ "$SERVICE" = 1 ]; then
  echo
  unit=/etc/systemd/system/root-tbw.service
  [ "$ROOTLESS" = 1 ] && unit="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/root-tbw.service"
  kind=$([ "$ROOTLESS" = 1 ] && echo "user service" || echo "system service")
  if [ -f "$unit" ]; then
    # an upgrade: the unit is only rewritten when this version would write a different one
    # (new binary path, config path or service options); otherwise a restart is enough
    if [ "$ROOTLESS" = 1 ]; then want=$("$TBW" --config "$CFG" service show --rootless 2>/dev/null || true)
    else want=$("$TBW" --config "$CFG" service show 2>/dev/null || true); fi
    if [ -n "$want" ] && [ "$want" = "$(cat "$unit" 2>/dev/null)" ]; then
      say "restarting the $kind on the new binary"
    else
      say "updating the $kind file (it changed in this version)"
      if [ "$ROOTLESS" = 1 ]; then "$TBW" --config "$CFG" service install --rootless >/dev/null; else sudo "$TBW" --config "$CFG" service install >/dev/null; fi
    fi
    "$TBW" restart
  else
    say "installing the $kind"
    if [ "$ROOTLESS" = 1 ]; then "$TBW" --config "$CFG" service install --rootless; else sudo "$TBW" --config "$CFG" service install; fi
    "$TBW" start
  fi
  sleep 3
  "$TBW" -c "$CFG" status || true
fi

echo
if [ "$UPGRADE" = 1 ]; then
  say "upgraded to $("$TBW" --version)$([ "$SERVICE" = 1 ] && echo ", service restarted")"
  if awk '/^\[payout\]/{p=1;next} /^\[/{p=0} p && /^enabled *= *false/{f=1} END{exit !f}' "$CFG"; then
    echo "    payouts are still in shadow mode (payout.enabled = false in $CFG)"
  fi
  exit 0
fi
say "done. Next:"
cat <<EOF
    root-tbw logs -f            follow the service log
    root-tbw status / intervals / voters / blocks / payouts
    nano $CFG   then: root-tbw reload
  Declare your terms from the wallet (SHARE_DECLARE: share, 1 or 7 days, payout address); they
  take effect at the first interval start at least 24 hours later. Shadow mode records every
  payout without sending it (root-tbw payouts). To go live, fund the payout address, put its
  phrase in $SECRET, set  enabled = true  under [payout], run  root-tbw check  and then  root-tbw reload.
EOF
