#!/usr/bin/env bash
# antforge: a Git forge that keeps every push, encrypted, on Autonomi.
#
#   ./run.sh                start it: asks where to store (this machine's test
#                           network, or Autonomi mainnet)
#   ./run.sh --local        a local Autonomi test network, paid with test tokens
#   ./run.sh --mainnet      Autonomi's public network, paid from your wallet:
#                           it asks for the wallet's secret key (not shown), or
#                           takes it from SECRET_KEY, once
#   ./run.sh stop           stop everything set up here (the local test network
#                           then loses its data); stop --local or stop --mainnet
#                           stops only that one
#   ./run.sh status         is it running (status --local, status --mainnet: one)
#
# The first run sets everything up (a few minutes: it builds the forge). Each
# run then opens the forge in your browser, signed in, on "New repository":
# create one there, and push to it with the commands Gitea shows.
#
# Add --no-browser to print the sign-in link instead of opening it.
set +x
set -euo pipefail
ulimit -c 0 2>/dev/null || true
umask 077

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)
LOCAL_HOME=$ROOT/.local/forge
MAINNET_HOME=$ROOT/.local/forge-mainnet
# The wallet key, outside the checkout (never in a Git work tree or a synced
# folder), readable by you alone, in ~/.antforge. A setup from before the
# project was renamed keeps it in ~/.gittonomi, which stays in use while
# ~/.antforge does not exist: a mainnet instance records its key's path, and
# refuses another.
KEY_DIR=$HOME/.antforge
if [ ! -d "$KEY_DIR" ] && [ -d "$HOME/.gittonomi" ]; then KEY_DIR=$HOME/.gittonomi; fi
KEY_FILE=$KEY_DIR/mainnet-wallet.key

say() { printf '%s\n' "$*"; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }
usage() { sed -n '2,/^[^#]/p' "$ROOT/run.sh" | sed '$d' | sed 's/^# \{0,1\}//'; }

# A wallet key never goes on a command line: refused unechoed.
for arg in "$@"; do
  if printf '%s' "$arg" | grep -Eq '[0-9a-fA-F]{64}'; then
    die "an argument looks like a private key (not printed): never put the key on the command line; run ./run.sh --mainnet and paste it when asked. It is now in your shell's history, so move the wallet's funds to a new wallet"
  fi
done

MODE="" ACTION=start BROWSER=1
for arg in "$@"; do
  case "$arg" in
    --local) MODE=local ;;
    --mainnet) MODE=mainnet ;;
    --no-browser) BROWSER=0 ;;
    stop|status) ACTION=$arg ;;
    -h|--help|help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $arg" ;;
  esac
done

# ------------------------------------------------------------ the wallet key

# Keep KEY (hex, with or without 0x) as the key file, or check it is the one
# kept already. Never printed.
keep_key() {
  local key=$1 kept
  key=${key//[[:space:]]/}
  key=${key#0x}; key=${key#0X}
  case "$key" in
    *[!0-9a-fA-F]*|'') die "that is not a wallet's secret key (64 hex characters, with or without 0x); it is not printed" ;;
  esac
  [ "${#key}" = 64 ] || die "that is not a wallet's secret key (64 hex characters, with or without 0x); it is not printed"
  # One spelling, whatever case it was pasted in (through a pipe: never in an argument).
  key=$(printf '%s' "$key" | tr 'A-F' 'a-f')
  if [ -f "$KEY_FILE" ]; then
    IFS= read -r kept < "$KEY_FILE" || kept=""
    kept=${kept#0x}; kept=${kept#0X}
    kept=$(printf '%s' "$kept" | tr 'A-F' 'a-f')
    [ "$kept" = "$key" ] || die "the mainnet forge already pays from another wallet (its key is in $KEY_FILE). To use another wallet, stop it (./run.sh stop) and move both $KEY_FILE and $MAINNET_HOME aside first"
    return 0
  fi
  mkdir -p "$KEY_DIR"
  chmod 700 "$KEY_DIR"
  # Where it goes, checked before a byte of it is written: a real folder of
  # yours, outside every Git work tree, this checkout and synced folders
  # (the full checks run again before every start).
  [ ! -L "$KEY_DIR" ] || die "$KEY_DIR is a symbolic link: make it a folder of its own; the key was not written"
  local where
  where=$(cd "$KEY_DIR" && pwd -P) || die "cannot open $KEY_DIR; the key was not written"
  [ "$(ls -ldn "$where" | sed 's/  */ /g' | cut -d' ' -f3)" = "$(id -u)" ] || die "$KEY_DIR is not yours; the key was not written"
  ! git -C "$where" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
    || die "$KEY_DIR is inside a Git work tree, where it could be committed; the key was not written"
  case "$where/" in
    "$ROOT"/*|"$HOME/Library/Mobile Documents/"*|"$HOME/Library/CloudStorage/"*|"$HOME/Dropbox/"*|"$HOME/Google Drive/"*|"$HOME/OneDrive"*|/Volumes/*)
      die "$KEY_DIR is in this checkout or a synced or removable folder; the key was not written" ;;
  esac
  ( set -o noclobber; printf '%s\n' "$key" > "$KEY_FILE" ) || die "cannot write $KEY_FILE"
  chmod 600 "$KEY_FILE"
  say "Your wallet's key is kept in $KEY_FILE (readable by you alone); the forge pays from it."
}

# SECRET_KEY, if given: kept, then this script starts again without it, so
# no process it starts (and nothing showing processes' environments) has it.
if [ -n "${SECRET_KEY:-}" ]; then
  [ "$MODE" != local ] || die "SECRET_KEY is for --mainnet: the local test network pays with test tokens"
  [ "$ACTION" = start ] || die "SECRET_KEY is only needed to start the mainnet forge"
  GIVEN=$SECRET_KEY
  unset SECRET_KEY
  keep_key "$GIVEN"
  GIVEN=""
  say "If SECRET_KEY is exported in your shell, remove it now: unset SECRET_KEY"
  exec /usr/bin/env -u SECRET_KEY "$BASH" "$ROOT/run.sh" --mainnet "$@"
fi
unset SECRET_KEY 2>/dev/null || true

# ------------------------------------------------------------ stop, status

# The background processes of an instance's sign-in links not used yet.
signin_pids() { # HOME
  ps -A -o pid= -o args= 2>/dev/null | grep -F "$ROOT/scripts/signin.mjs" \
    | grep -F -- "--state-dir $1/run" | sed 's/^ *\([0-9][0-9]*\).*/\1/' || true
}
# stop and status act on the instance --local or --mainnet names, else on
# both; exit non-zero when one fails (status: something is down or degraded).
if [ "$ACTION" = stop ] || [ "$ACTION" = status ]; then
  found=0 rc=0
  for which in local mainnet; do
    case "$MODE" in ''|"$which") ;; *) continue ;; esac
    if [ "$which" = local ]; then home=$LOCAL_HOME; else home=$MAINNET_HOME; fi
    [ -f "$home/forge.env" ] || continue
    found=1
    if [ "$ACTION" = status ]; then
      if [ "$which" = local ]; then say "== local test network"; else say "== Autonomi mainnet"; fi
      AF_HOME=$home AF_START_HINT="./run.sh --$which" "$ROOT/scripts/forge.sh" status || rc=1
      continue
    fi
    # The local test network stops too: it keeps nothing once stopped, and
    # the next start archives every repository again on a new one.
    if [ "$which" = local ]; then AF_HOME=$home "$ROOT/scripts/forge.sh" stop --all || rc=1
    else AF_HOME=$home "$ROOT/scripts/forge.sh" stop || rc=1; fi
    # Sign-in links not used yet die with it.
    for pid in $(signin_pids "$home"); do kill "$pid" 2>/dev/null || true; done
  done
  if [ "$found" = 0 ]; then
    say "Nothing is set up yet${MODE:+ for --$MODE}: run ./run.sh${MODE:+ --$MODE}"
    [ "$ACTION" = stop ] || rc=1
  fi
  exit "$rc"
fi

# ------------------------------------------------------------ which network

if [ -z "$MODE" ]; then
  [ -t 0 ] || { usage >&2; die "say where to store: ./run.sh --local or ./run.sh --mainnet"; }
  say "Where should the forge keep your repositories' history?"
  say "  1) on this machine, on a local Autonomi test network (free, test tokens; for trying it out)"
  say "  2) on Autonomi mainnet, the public network (real tokens, paid from your own wallet)"
  answer=""
  read -r -p "Choose 1 or 2: " answer || true
  case "$answer" in
    1) MODE=local ;;
    2) MODE=mainnet ;;
    *) die "choose 1 or 2 (or run ./run.sh --local or ./run.sh --mainnet)" ;;
  esac
fi

if [ "$MODE" = mainnet ] && [ ! -f "$KEY_FILE" ]; then
  [ -t 0 ] || die "the mainnet forge needs your wallet's secret key once: run ./run.sh --mainnet in a terminal and paste it when asked"
  say "Autonomi mainnet: the forge pays for every push from your wallet (ANT for storage, ETH on Arbitrum One for gas)."
  say "Use a wallet that holds only what you are willing to spend."
  key=""
  IFS= read -r -s -p "Paste your wallet's secret key (it is not shown): " key || true
  printf '\n'
  keep_key "$key"
  key=""
fi

# ------------------------------------------------------------ prerequisites

need() { # COMMAND WHAT
  command -v "$1" >/dev/null 2>&1 || die "$2 is needed and was not found ($1)"
}
need git "Git 2.39 or later"
need curl "curl"
need node "Node.js 22.13 or later (https://nodejs.org)"
need cargo "Rust (https://rustup.rs)"
need cc "a C compiler (the Xcode Command Line Tools on macOS: xcode-select --install)"
[ "$MODE" = mainnet ] || need anvil "Foundry's anvil, the local test chain (https://getfoundry.sh)"

# ------------------------------------------------------------ the instance

export AF_HOME
if [ "$MODE" = local ]; then
  AF_HOME=$LOCAL_HOME
  # The local test network, whatever this shell holds: nothing of a mainnet
  # setting (a wallet, floors) reaches it.
  export AF_NETWORK=devnet
  unset AF_WALLET_KEY_FILE AF_WALLET_ADDRESS AF_SPEND_MIN_TOKENS_ATTO AF_SPEND_MIN_GAS_WEI
  START=(start --new-network-if-needed)
  WHERE="a local Autonomi test network (test tokens)"
else
  AF_HOME=$MAINNET_HOME
  # Its own ports: both kinds can run at once.
  export AF_NETWORK=mainnet AF_GITEA_PORT=3400 AF_SSH_PORT=3422 AF_ARCHIVER_PORT=3480
  # At setup, no floors: the forge may spend what the wallet holds; the upload
  # limits (on the archive's account page) bound each push. Once set up, the
  # instance keeps the floors recorded in its forge.env (docs/MAINNET.md).
  if [ ! -f "$MAINNET_HOME/forge.env" ]; then
    export AF_SPEND_MIN_TOKENS_ATTO=0 AF_SPEND_MIN_GAS_WEI=0
  fi
  START=(start)
  WHERE="Autonomi mainnet (real tokens, from your wallet)"
fi
# shellcheck source=scripts/lib.sh
POC_STATE_DIR=$AF_HOME/autonomi . "$ROOT/scripts/lib.sh"
mkdir -p "$ROOT/.local"
LOG=$ROOT/.local/run-$MODE.log

say "Building antforge (the first time takes a few minutes)..."
ensure_release_build > "$LOG" 2>&1 || { tail -20 "$LOG" >&2; die "the build failed (the whole output is in $LOG)"; }

if [ "$MODE" = mainnet ]; then
  key_file_check "$KEY_FILE"
  # Its path with no link in it: the one the instance records at setup.
  export AF_WALLET_KEY_FILE=$KEY_FILE_REAL
  WALLET=$("$POC_BIN/forge-cli" wallet --mainnet --wallet-key-file "$KEY_FILE_REAL" 2>>"$LOG") \
    || die "the wallet could not be read from Arbitrum One (see $LOG)"
  read -r AF_WALLET_ADDRESS TOKENS GAS <<EOF
$(printf '%s' "$WALLET" | node -e 'let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => { const w = JSON.parse(s); process.stdout.write(`${w.address} ${w.tokens_atto} ${w.gas_wei}`); });')
EOF
  export AF_WALLET_ADDRESS
  units() { node -e 'const v = BigInt(process.argv[1]); const w = v / 10n ** 18n, f = (v % 10n ** 18n).toString().padStart(18, "0").slice(0, 6).replace(/0+$/, ""); process.stdout.write(f ? `${w}.${f}` : `${w}`);' "$1"; }
  say "Wallet $AF_WALLET_ADDRESS holds $(units "$TOKENS") ANT and $(units "$GAS") ETH."
  if [ "$TOKENS" = 0 ] || [ "$(node -e 'process.stdout.write(BigInt(process.argv[1]) < 10n ** 15n ? "low" : "ok")' "$GAS")" = low ]; then
    say "Note: pushes are refused until it holds some ANT and at least 0.001 ETH (on Arbitrum One)."
  fi
fi

say "Starting the forge on $WHERE..."
set +e
"$ROOT/scripts/forge.sh" "${START[@]}" 2>&1 | tee -a "$LOG" | grep --line-buffered -E '^\[[0-9:]+\] ' | grep --line-buffered -v -E 'password in|already set up|already running'
rc=${PIPESTATUS[0]}
set -e
[ "$rc" = 0 ] || die "the forge did not start (the whole output is in $LOG)"

# Everything below needs the instance's own settings.
GITEA=$(AF_HOME=$AF_HOME "$ROOT/scripts/forge.sh" env | sed -n 's/^GITEA=//p')
ARCHIVER=$(AF_HOME=$AF_HOME "$ROOT/scripts/forge.sh" env | sed -n 's/^ARCHIVER=//p')
ADMIN=$(AF_HOME=$AF_HOME "$ROOT/scripts/forge.sh" env | sed -n 's/^ADMIN_USER=//p')
SECRETS=$AF_HOME/secrets

# The operator's own account: no budget limit (the wallet and the upload
# limits bound what it spends). The token reaches curl on standard input.
printf '{"login":"%s","budget_atto":"340282366920938463463374607431768211455"}' "$ADMIN" > "$AF_HOME/run/budget.json"
printf 'header = "x-operator-token: %s"\nheader = "content-type: application/json"\n' "$(cat "$SECRETS/operator-token")" \
  | curl -q --noproxy '*' -fsS -m 30 -K - --data-binary "@$AF_HOME/run/budget.json" "$ARCHIVER/api/admin/budget" >/dev/null \
  || die "the archiver did not take the admin's budget (see $AF_HOME/logs/archiver.log)"

# git push without a password: a token of the admin's (write access to its
# repositories), given to Git by a credential helper for this forge's address
# alone.
if [ ! -s "$SECRETS/push-token" ]; then
  token=$("$ROOT/scripts/forge.sh" gitea admin user generate-access-token --username "$ADMIN" \
    --token-name "git-push-$(date +%s)" --scopes write:repository,read:user --raw 2>>"$LOG" | tail -1) \
    || token=""
  [ "${#token}" -ge 40 ] || die "Gitea did not create a push token (see $LOG)"
  tmp=$(mktemp "$SECRETS/push-token.XXXXXX") || die "cannot write in $SECRETS"
  { printf '%s\n' "$token" > "$tmp" && mv -f "$tmp" "$SECRETS/push-token"; } || die "cannot write $SECRETS/push-token"
  token=""
fi
HELPER="!\"$ROOT/scripts/git-credential.sh\" \"$AF_HOME\""
if [ "$(git config --global --get-all "credential.$GITEA.helper" 2>/dev/null | tail -1)" != "$HELPER" ]; then
  git config --global --unset-all "credential.$GITEA.helper" 2>/dev/null || true
  # The empty entry first: no other credential helper answers for this forge.
  git config --global --add "credential.$GITEA.helper" ""
  git config --global --add "credential.$GITEA.helper" "$HELPER"
  say "Git is set up to push to $GITEA as $ADMIN (a credential helper for that address, in your global Git config)."
fi

# ------------------------------------------------------------ the browser

SIGNIN_URL=$(node "$ROOT/scripts/signin.mjs" --gitea "$GITEA" --user "$ADMIN" \
  --password-file "$SECRETS/admin-password" --then /repo/create --state-dir "$AF_HOME/run" 2>>"$LOG") \
  || SIGNIN_URL=""

opened=0
if [ -n "$SIGNIN_URL" ] && [ "$BROWSER" = 1 ]; then
  if [ "$(uname -s)" = Darwin ] && command -v open >/dev/null 2>&1; then
    open "$AF_HOME/run/signin.html" && opened=1
  elif command -v xdg-open >/dev/null 2>&1 && [ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]; then
    xdg-open "$AF_HOME/run/signin.html" >/dev/null 2>&1 && opened=1
  fi
fi

say ""
say "antforge is running, on $WHERE."
if [ "$opened" = 1 ]; then
  say "  Your browser shows Gitea's \"New repository\" page, signed in as $ADMIN."
elif [ -n "$SIGNIN_URL" ]; then
  say "  Open this link to sign in (it works once, for 10 minutes): $SIGNIN_URL"
else
  say "  Could not sign a browser in for you (see $LOG): open $GITEA/repo/create and"
  say "  sign in as $ADMIN, with the password in $SECRETS/admin-password."
fi
say "  1. Create a repository there."
say "  2. Push to it with the commands Gitea then shows, for example:"
say "       git remote add antforge $GITEA/$ADMIN/NAME.git"
say "       git push antforge main"
say "  Every push is archived on Autonomi a moment later: see the repository's Archive tab."
say "  Upload limits (the most one push may cost): $ARCHIVER/#/account"
if [ "$MODE" = mainnet ]; then
  say "  Back up $AF_HOME/archiver/recovery-root.key, archive-key.hex and recovery/"
  say "  off this machine: with them, your repositories can be rebuilt from Autonomi alone"
  say "  (docs/OPERATIONS.md, Backups)."
fi
say "  Stop it with: ./run.sh stop --$MODE"
