#!/usr/bin/env bash
# The demo's helper commands (docs/DEMO.md walks through them). Every command
# is safe to run again, prints what it does, and pays nothing: on mainnet
# only the presenter's own `git push` and the archive page's zip pay, after
# `quote` has shown what they cost. --local (the default) is the local test
# network; --mainnet must be said.
#
#   scripts/demo.sh preflight [--local|--mainnet]
#       checks this machine (tools, versions, disk, ports, leftovers); changes nothing
#   scripts/demo.sh setup [--rehearsal]
#       builds antforge (Cargo.lock, --locked); --rehearsal also installs the
#       browser tests' pinned tools (tests/e2e/package-lock.json, Chromium)
#   scripts/demo.sh project [--small] [DIR]
#       the project to push: a clone of this checkout (default
#       .local/demo/project), or with --small a tiny one
#   scripts/demo.sh quote [--local|--mainnet] [DIR]
#       what archiving DIR's history and one public zip of it would cost now
#       (live quotes), the upload limits and the wallet's balance: nothing is paid
#   scripts/demo.sh user NAME [--local|--mainnet]
#       a second account (it cannot spend) and a one-time sign-in link, for
#       a private browser window
#   scripts/demo.sh download ADDRESS [--local|--mainnet] [--compare DIR]
#       a public zip by its address alone; --compare checks it holds exactly
#       DIR's committed files at its commit
#   scripts/demo.sh restore [--local|--mainnet] [--yes] [--compare DIR]
#       copies the backup (recovery root and cards) to ~/.antforge/demo-backups
#       (ANTFORGE_DEMO_BACKUPS), stops the forge, moves every local copy of
#       the history to the Trash, and rebuilds every repository from Autonomi
#       alone; --compare checks DIR's branches and tags came back
#   scripts/demo.sh reset [--local|--mainnet] [--yes] [--forget-key] [--browser]
#       tears the demo down for a clean start: stops, moves the instance and
#       the demo's folders to the Trash, removes the Git credential helper
#       this checkout set; --forget-key also moves the kept mainnet wallet
#       key to the system Trash (unread); --browser clears the forge's site
#       data in your default browser (backups made by restore are kept)
#   scripts/demo.sh rehearse [--try-address ADDRESS] [--keep]
#       the whole demo on a local test network, by itself, in this checkout:
#       browsers driven by Playwright, ordinary git (free)
set +x
set -euo pipefail
umask 077

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
SCRIPTS=$ROOT/scripts
DEMO=$ROOT/.local/demo
# The folder ./run.sh keeps the mainnet wallet key in, chosen as it does:
# ~/.antforge, or ~/.gittonomi (from before the project was renamed) while
# that one exists and ~/.antforge does not.
USER_DIR=$HOME/.antforge
if [ ! -d "$USER_DIR" ] && [ -d "$HOME/.gittonomi" ]; then USER_DIR=$HOME/.gittonomi; fi
KEY_FILE=$USER_DIR/mainnet-wallet.key
# Where restore keeps the backups it makes (outside every checkout). The
# former name of the setting, GITTONOMI_DEMO_BACKUPS, is still read.
BACKUPS=${ANTFORGE_DEMO_BACKUPS:-${GITTONOMI_DEMO_BACKUPS:-$USER_DIR/demo-backups}}
MOVED_TO=""

say() { printf '%s\n' "$*"; }
step() { printf '\n== %s\n' "$*"; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }
usage() { sed -n '2,/^[^#]/p' "$SCRIPTS/demo.sh" | sed '$d' | sed 's/^# \{0,1\}//'; }

# A private key never goes on a command line: refused unechoed. A public
# zip's address is 64 hex characters too: allowed only where one is taken
# (download's address, rehearse's --try-address), lowercase and without 0x.
prev=""
for arg in "$@"; do
  if printf '%s' "$arg" | grep -Eq '[0-9a-fA-F]{65,}|^(0x)?[0-9a-fA-F]{64}$'; then
    address=0
    printf '%s' "$arg" | grep -Eq '^[0-9a-f]{64}$' && address=1
    if [ "$address" = 1 ] && { [ "${1:-}" = download ] || [ "$prev" = --try-address ]; }; then
      prev=$arg
      continue
    fi
    die "an argument looks like a private key (not printed): no demo command takes a key"
  fi
  prev=$arg
done

CMD=${1:-}
[ -n "$CMD" ] || { usage; exit 2; }
shift
MODE=local YES=0 SMALL=0 FORGET_KEY=0 BROWSER=0 COMPARE="" POS=()
REHEARSAL=0
PASS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --local) MODE=local ;;
    --mainnet) MODE=mainnet ;;
    --yes) YES=1 ;;
    --small) SMALL=1 ;;
    --forget-key) FORGET_KEY=1 ;;
    --browser) BROWSER=1 ;;
    --rehearsal) REHEARSAL=1 ;;
    --compare) COMPARE=${2:?--compare needs a folder}; shift ;;
    --try-address|--keep)
      [ "$CMD" = rehearse ] || die "$1 is for rehearse"
      PASS+=("$1"); [ "$1" = --keep ] || { PASS+=("${2:?$1 needs a value}"); shift; } ;;
    -h|--help) usage; exit 0 ;;
    -*) die "unknown option: $1 (scripts/demo.sh --help)" ;;
    *) POS+=("$1") ;;
  esac
  shift
done
pos() { [ "${#POS[@]}" -gt "$1" ] && printf '%s' "${POS[$1]}"; }

if [ "$MODE" = mainnet ]; then
  HOME_DIR=$ROOT/.local/forge-mainnet GITEA_PORT=3400 SSH_PORT=3422 ARCHIVER_PORT=3480
else
  HOME_DIR=$ROOT/.local/forge GITEA_PORT=3300 SSH_PORT=3322 ARCHIVER_PORT=3380
fi
GITEA=http://127.0.0.1:$GITEA_PORT
ARCHIVER=http://127.0.0.1:$ARCHIVER_PORT
CLI=${CARGO_TARGET_DIR:-$ROOT/target}/release/forge-cli
# Where forge-cli reads: the local network's state, or mainnet.
if [ "$MODE" = mainnet ]; then NET=(--mainnet); else NET=(--devnet-state-dir "$HOME_DIR/autonomi"); fi

# lib.sh only where something is moved to the Trash or built: sourcing it
# creates the test network's state folder.
lib() { POC_STATE_DIR=$ROOT/.poc/state . "$SCRIPTS/lib.sh"; }

set_up() { [ -f "$HOME_DIR/forge.env" ]; }
running() { curl -q --noproxy '*' -fsS -m 3 -o /dev/null "$ARCHIVER/api/health" 2>/dev/null; }
# Nothing of the instance's Gitea or archiver may still run before its
# folders move: a start that was interrupted can leave a live service with
# no identity record, which stop does not recognize as its own.
assert_stopped() {
  local p f pid
  for p in "$GITEA_PORT" "$SSH_PORT" "$ARCHIVER_PORT"; do
    ! lsof -nP -iTCP:"$p" -sTCP:LISTEN -t >/dev/null 2>&1 \
      || die "something still listens on port $p: stop it first (./run.sh stop --$MODE, or the program lsof -iTCP:$p names); nothing was moved"
  done
  for f in "$HOME_DIR/run/gitea.pid" "$HOME_DIR/run/archiver.pid"; do
    [ -f "$f" ] || continue
    IFS= read -r pid < "$f" || pid=""
    case "$pid" in ''|*[!0-9]*) continue ;; esac
    if ps -o args= -p "$pid" 2>/dev/null | grep -qE 'gitea|forge-server'; then
      die "process $pid (recorded in ${f#"$ROOT"/}) still runs: stop it first; nothing was moved"
    fi
  done
}
need_running() {
  running || die "the $MODE forge is not running: start it with ./run.sh --$MODE"
}
need_cli() {
  # Where cargo itself puts it (a configured target folder or triple
  # included): asked of cargo, which builds what changed.
  lib
  ensure_release_build >/dev/null 2>&1 || die "the build failed: run scripts/demo.sh setup to see why"
  CLI=$POC_BIN/forge-cli
  [ -x "$CLI" ] || die "forge-cli is not built: run scripts/demo.sh setup"
}
# A JSON field of a file or stdin, with node (no jq needed).
json_field() { # FIELD [FILE]
  node -e 'let s = ""; const f = process.argv[2];
    const done = (t) => { const v = process.argv[1].split(".").reduce((o, k) => (o == null ? o : o[k]), JSON.parse(t)); process.stdout.write(v == null ? "" : String(v)); };
    if (f) done(require("fs").readFileSync(f, "utf8")); else process.stdin.on("data", (d) => (s += d)).on("end", () => done(s));' "$@"
}
# atto or wei (a decimal string) as tokens with 6 decimals.
units() { node -e 'const v = BigInt(process.argv[1] || "0"); const w = v / 10n ** 18n, f = (v % 10n ** 18n).toString().padStart(18, "0").slice(0, 6).replace(/0+$/, ""); process.stdout.write(f ? `${w}.${f}` : `${w}`);' "$1"; }
version_ge() { # HAVE NEED: dotted numbers
  local IFS=. i have need
  read -r -a have <<< "$1"; read -r -a need <<< "$2"
  for i in 0 1 2; do
    [ "${have[$i]:-0}" -gt "${need[$i]:-0}" ] && return 0
    [ "${have[$i]:-0}" -lt "${need[$i]:-0}" ] && return 1
  done
  return 0
}
confirm() { # WORD WHAT
  [ "$YES" = 1 ] && return 0
  [ -t 0 ] || die "$2: add --yes to confirm (or run it in a terminal)"
  local answer=""
  read -r -p "$2. Type $1 to go on: " answer || true
  [ "$answer" = "$1" ] || die "not confirmed: nothing was changed"
}
new_dir() { # PREFIX: a new folder under .local/demo, private
  local d
  mkdir -p "$DEMO"
  d=$DEMO/$1-$(date +%Y%m%d-%H%M%S)
  [ ! -e "$d" ] || d=$d-$$
  mkdir -p "$d"
  printf '%s' "$d"
}

# ------------------------------------------------------------------ preflight

cmd_preflight() {
  local problems=0 v p pid
  ok() { printf '  ok    %s\n' "$*"; }
  bad() { printf '  FIX   %s\n' "$*"; problems=$((problems + 1)); }
  note() { printf '  note  %s\n' "$*"; }
  step "Preflight for the $MODE demo (nothing is changed)"
  say "Tools (DEVELOPMENT.md lists the versions it was verified with):"
  if command -v git >/dev/null; then
    v=$(git --version | sed 's/[^0-9.]*\([0-9][0-9.]*\).*/\1/')
    if version_ge "$v" 2.39; then ok "git $v"; else bad "git $v: 2.39 or later is needed"; fi
  else bad "git is missing"; fi
  if command -v node >/dev/null; then
    v=$(node --version | tr -d v)
    if version_ge "$v" 22.13; then ok "node $v"; else bad "node $v: 22.13 or later is needed (https://nodejs.org)"; fi
  else bad "node is missing (22.13 or later: https://nodejs.org)"; fi
  if command -v cargo >/dev/null; then
    v=$(rustc --version 2>/dev/null | sed 's/^rustc \([0-9.]*\).*/\1/')
    ok "rust $v (verified with 1.100.0)"
  else bad "Rust is missing (https://rustup.rs)"; fi
  command -v cc >/dev/null && ok "C compiler" || bad "a C compiler is missing (macOS: xcode-select --install)"
  for t in curl lsof unzip; do command -v "$t" >/dev/null && ok "$t" || bad "$t is missing"; done
  if [ "$MODE" = local ]; then
    command -v anvil >/dev/null && ok "anvil $(anvil --version 2>/dev/null | sed -n '1s/^anvil \([^ ]*\).*/\1/p') (Foundry: the local chain)" \
      || bad "anvil is missing: the local test network needs Foundry (https://getfoundry.sh)"
  fi
  say "Pinned dependencies:"
  [ -f "$ROOT/Cargo.lock" ] && ok "Cargo.lock (builds use --locked)" || bad "Cargo.lock is missing: use a clean clone"
  v=$(sed -n 's/^version //p' "$SCRIPTS/gitea.lock" 2>/dev/null | head -1)
  [ -n "$v" ] && ok "Gitea $v, checked against the SHA-256 in scripts/gitea.lock" || bad "scripts/gitea.lock is missing"
  if [ -f "$ROOT/tests/e2e/node_modules/playwright/index.mjs" ]; then ok "Playwright (for rehearse only)"
  else note "Playwright is not installed: only scripts/demo.sh rehearse needs it (scripts/demo.sh setup --rehearsal)"; fi
  say "Build and disk:"
  if [ -x "$CLI" ] && [ -x "$ROOT/target/release/forge-server" ]; then ok "release build present (setup rebuilds what changed)"
  else note "not built yet: scripts/demo.sh setup (a few minutes the first time)"; fi
  v=$(df -Pk "$ROOT" | tail -1 | sed 's/  */ /g' | cut -d' ' -f4)
  if [ "$((v / 1024 / 1024))" -ge 10 ]; then ok "$((v / 1024 / 1024)) GB free"
  else bad "only $((v / 1024 / 1024)) GB free: a first build and a test network need about 10 GB"; fi
  say "Ports (127.0.0.1):"
  for p in "$GITEA_PORT" "$SSH_PORT" "$ARCHIVER_PORT"; do
    pid=$(lsof -nP -iTCP:"$p" -sTCP:LISTEN -t 2>/dev/null | head -1 || true)
    if [ -z "$pid" ]; then ok "$p free"
    elif set_up && ps -o command= -p "$pid" 2>/dev/null | grep -qF "$HOME_DIR"; then note "$p: this checkout's $MODE forge is running"
    else bad "$p is taken by another program (pid $pid): stop it first"; fi
  done
  say "Leftovers of an earlier demo:"
  if set_up; then note "an instance is set up in ${HOME_DIR#"$ROOT"/}: for a clean start, scripts/demo.sh reset --$MODE"
  else ok "no instance yet (./run.sh --$MODE sets one up)"; fi
  [ -d "$DEMO" ] && note ".local/demo exists (project, downloads, backups): reset moves it to the Trash" || true
  if git config --global --get-all "credential.$GITEA.helper" >/dev/null 2>&1; then
    note "Git has a credential helper for $GITEA (./run.sh sets it; reset removes it)"
  fi
  if [ "$MODE" = mainnet ]; then
    say "Mainnet wallet (real tokens):"
    if [ -f "$KEY_FILE" ]; then
      ok "a wallet key is kept in $KEY_FILE (not read here; forge-cli checks it)"
      if [ -x "$CLI" ]; then
        if v=$("$CLI" wallet --mainnet --wallet-key-file "$KEY_FILE" 2>/dev/null); then
          ok "wallet $(json_field address <<< "$v"): $(units "$(json_field tokens_atto <<< "$v")") ANT, $(units "$(json_field gas_wei <<< "$v")") ETH"
        else bad "the wallet could not be read (run: $CLI wallet --mainnet --wallet-key-file $KEY_FILE)"; fi
      fi
    else
      note "no wallet key kept yet: ./run.sh --mainnet asks for it once (docs/DEMO.md, Live on mainnet)"
    fi
    [ ! -e "$HOME_DIR/archiver/spending-halted" ] || bad "spending is halted on this instance (docs/MAINNET.md, If spending halts)"
  fi
  if [ "$problems" = 0 ]; then say ""; say "PREFLIGHT OK ($MODE)"; else say ""; die "$problems to fix (lines marked FIX)"; fi
}

# ------------------------------------------------------------------ setup

cmd_setup() {
  step "Building antforge (cargo build --release --locked; minutes the first time)"
  lib
  ensure_release_build || die "the build failed"
  say "built: $POC_BIN"
  if [ "$REHEARSAL" = 1 ]; then
    step "The rehearsal's browser tools (npm ci from tests/e2e/package-lock.json, then Chromium)"
    (cd "$ROOT/tests/e2e" && npm ci --no-audit --no-fund && npx playwright install chromium) \
      || die "could not install Playwright and Chromium (see above)"
  fi
  say "SETUP DONE"
}

# ------------------------------------------------------------------ project

cmd_project() {
  local dir
  dir=$(pos 0) || true
  dir=${dir:-$DEMO/project}
  case "$dir" in /*) ;; *) dir=$PWD/$dir ;; esac
  if [ -d "$dir/.git" ]; then
    say "The demo project is already there: $dir ($(git -C "$dir" rev-list --count HEAD) commits, HEAD $(git -C "$dir" rev-parse --short HEAD))"
    return 0
  fi
  [ ! -e "$dir" ] || die "$dir exists and is not a Git repository: name a new folder"
  mkdir -p "$(dirname "$dir")"
  if [ "$SMALL" = 1 ]; then
    need_cli
    step "A small project (a deterministic fixture: a few commits, a tag)"
    "$CLI" fixture --out "$dir" --stage 1 >/dev/null
  else
    step "The demo project: a clone of this checkout's committed history"
    git clone -q --no-local "$ROOT" "$dir"
    git -C "$dir" remote remove origin
  fi
  git -C "$dir" checkout -q -B main
  # The demo commits and tags in it: an identity of its own when Git has
  # none (yours is used when it has one).
  if [ -z "$(git -C "$dir" config user.name || true)" ] || [ -z "$(git -C "$dir" config user.email || true)" ]; then
    git -C "$dir" config user.name "Demo Presenter"
    git -C "$dir" config user.email "presenter@demo.invalid"
  fi
  say "Ready: $dir"
  say "  $(git -C "$dir" rev-list --count HEAD) commits, HEAD $(git -C "$dir" rev-parse --short HEAD), $(du -sk "$dir/.git" | cut -f1) KB of history"
  say "  Stay in this checkout and use git -C ${dir#"$PWD"/} for the project (docs/DEMO.md)."
}

# ------------------------------------------------------------------ quote

cmd_quote() {
  local dir work bundle zip small name q z m w total gas
  dir=$(pos 0) || true
  if [ -z "$dir" ]; then
    dir=$DEMO/project
    [ -d "$dir/.git" ] || cmd_project
  fi
  [ -d "$dir/.git" ] || die "no Git project at $dir (scripts/demo.sh project makes one)"
  need_cli
  [ "$MODE" = mainnet ] || need_running
  work=$(new_dir quote)
  bundle=$work/history.bundle
  zip=$work/files.zip
  small=$work/small-write
  name=$(basename "$dir")
  git -C "$dir" bundle create -q "$bundle" --branches --tags 2>/dev/null
  TZ=UTC git -C "$dir" archive --format=zip --prefix="$name/" -o "$zip" HEAD
  head -c 4096 /dev/zero > "$small"
  step "Live quotes from $MODE (nothing is paid)"
  q=$("$CLI" quote --file "$bundle" "${NET[@]}") || die "no quote for the history (see above)"
  z=$("$CLI" quote --file "$zip" "${NET[@]}") || die "no quote for the zip (see above)"
  m=$("$CLI" quote --file "$small" "${NET[@]}") || die "no quote for a small write (see above)"
  # Every push also stores three small records (manifest, recovery record,
  # Pointer); a later push of a small change, one more small segment.
  local h zz s
  h=$(json_field storage_cost_atto <<< "$q"); zz=$(json_field storage_cost_atto <<< "$z"); s=$(json_field storage_cost_atto <<< "$m")
  sum() { node -e 'let t = 0n; for (const [n, v] of process.argv.slice(1).map((a) => a.split("x"))) t += BigInt(n) * BigInt(v || "0"); process.stdout.write(t.toString());' "$@"; }
  say "  the first push (its history, $(json_field file_size <<< "$q") bytes, and 3 small records): about $(units "$(sum "1x$h" "3x$s")") ANT"
  say "  a later push of a small change (4 small writes): about $(units "$(sum "4x$s")") ANT"
  say "  one public zip of its files ($(json_field file_size <<< "$z") bytes): about $(units "$zz") ANT"
  total=$(sum "1x$h" "7x$s" "2x$zz")
  gas=$(sum "10x$(json_field gas_cost_wei_estimate <<< "$m")")
  say "  the demo's paid steps (two pushes, two zips): about $(units "$total") ANT and $(units "$gas") ETH of gas"
  say "  confidence: $(json_field confidence <<< "$q"); quotes move, often by 2-3x within an hour:"
  say "  quote again right before each paid step"
  say "  The forge also admits a push only while the wallet holds the push's own cautious"
  say "  estimate (on its remote: line), which can be several times the live quote: on a new"
  say "  instance, up to about 0.8 ANT for a push of this repository. Keep at least 2 ANT more"
  say "  than the total above."
  step "Caps"
  say "  upload limits: the most one push may be estimated to cost (10 ANT and 0.01 ETH by"
  say "  default): the ones in force are on $ARCHIVER/#/account; git push refuses a push"
  say "  over them, before paying."
  say "  A public zip is not a push: no upload limit applies to it; the owner's budget and the"
  say "  wallet do."
  if [ "$MODE" = mainnet ]; then
    if [ -f "$KEY_FILE" ]; then
      w=$("$CLI" wallet --mainnet --wallet-key-file "$KEY_FILE") || die "the wallet could not be read"
      say "  wallet $(json_field address <<< "$w"): $(units "$(json_field tokens_atto <<< "$w")") ANT, $(units "$(json_field gas_wei <<< "$w")") ETH"
      say "  the wallet is the hard cap: the forge never spends more than it holds"
    else
      say "  no wallet key kept yet: ./run.sh --mainnet asks for it"
    fi
  else
    w=$("$CLI" wallet "${NET[@]}") || die "the test wallet could not be read"
    say "  test wallet: $(units "$(json_field tokens_atto <<< "$w")") test tokens (free)"
  fi
  say ""
  say "QUOTE ONLY: nothing was paid. On mainnet, the next git push pays."
}

# ------------------------------------------------------------------ user

cmd_user() {
  local name secrets pw out token
  name=$(pos 0) || true
  case "$name" in
    ''|*[!a-z0-9-]*|-*) die "give a lowercase account name: scripts/demo.sh user NAME" ;;
  esac
  set_up || die "no $MODE instance: start it with ./run.sh --$MODE"
  need_running
  secrets=$HOME_DIR/secrets
  pw=$secrets/demo-user-$name
  if [ ! -s "$pw" ]; then
    if curl -q --noproxy '*' -fsS -m 10 -o /dev/null "$GITEA/api/v1/users/$name" 2>/dev/null; then
      die "an account $name exists, without a password kept by this script: choose another name"
    fi
    step "Creating the account $name (a random password, kept in ${pw#"$ROOT"/})"
    out=$(AF_HOME=$HOME_DIR "$SCRIPTS/forge.sh" gitea admin user create --username "$name" --email "$name@demo.invalid" \
      --random-password --must-change-password=false 2>&1 </dev/null) || { printf '%s\n' "$out" >&2; die "Gitea did not create $name"; }
    printf '%s\n' "$out" | sed -n "s/.*generated random password is '\(.*\)'.*/\1/p" | head -1 > "$pw.tmp"
    [ -s "$pw.tmp" ] || die "Gitea did not report the new password"
    mv -f "$pw.tmp" "$pw"
  fi
  # It reads and shares over WebRTC; it never spends: a budget of 0.
  token=$(cat "$secrets/operator-token")
  printf '{"login":"%s","budget_atto":"0"}' "$name" > "$HOME_DIR/run/demo-budget.json"
  printf 'header = "x-operator-token: %s"\nheader = "content-type: application/json"\n' "$token" \
    | curl -q --noproxy '*' -fsS -m 30 -K - --data-binary "@$HOME_DIR/run/demo-budget.json" "$ARCHIVER/api/admin/budget" >/dev/null \
    || die "the archiver did not take $name's budget of 0"
  token=""
  mkdir -p "$HOME_DIR/run/demo-$name"
  out=$(node "$SCRIPTS/signin.mjs" --gitea "$GITEA" --user "$name" --password-file "$pw" \
    --then / --state-dir "$HOME_DIR/run/demo-$name") || die "could not make a sign-in link for $name"
  say ""
  say "Account $name: signed-in link (works once, for 10 minutes). Open it in a PRIVATE window"
  say "(a normal window would replace the admin's Gitea session):"
  say "  $out"
}

# ------------------------------------------------------------------ download

cmd_download() {
  local address out res sha dir work commit top want files
  address=$(pos 0) || true
  case "$address" in
    [0-9a-f]*) [ "${#address}" = 64 ] || die "an address is 64 hex characters" ;;
    *) die "give the zip's address (the archive page shows it): scripts/demo.sh download ADDRESS" ;;
  esac
  need_cli
  [ "$MODE" = mainnet ] || need_running
  work=$(new_dir download)
  out=$work/${address:0:12}.zip
  step "Downloading $address from $MODE by its address alone (nothing is paid)"
  res=$("$CLI" download --address "$address" --out "$out" "${NET[@]}") || die "the download failed (see above)"
  sha=$(json_field sha256 <<< "$res")
  say "  $out: $(json_field bytes <<< "$res") bytes, sha256 $sha"
  commit=$(unzip -z "$out" 2>/dev/null | sed -n '2p' | tr -d '[:space:]')
  [ -n "$commit" ] && say "  the zip names its commit: $commit"
  [ -n "$COMPARE" ] || return 0
  dir=$COMPARE
  [ -d "$dir/.git" ] || die "--compare: no Git project at $dir"
  [ -n "$commit" ] || die "--compare: the zip names no commit"
  git -C "$dir" cat-file -e "$commit^{commit}" 2>/dev/null || die "--compare: $dir does not have the commit $commit"
  step "Comparing with git archive of $commit in $dir"
  mkdir -p "$work/zip" "$work/git"
  unzip -q "$out" -d "$work/zip"
  files=$(find "$work/zip" -mindepth 1 -maxdepth 1 | wc -l | tr -d ' ')
  [ "$files" = 1 ] || die "the zip does not hold one top folder"
  top=$(find "$work/zip" -mindepth 1 -maxdepth 1)
  git -C "$dir" archive "$commit" | tar -x -C "$work/git"
  if diff -r "$top" "$work/git" >/dev/null; then
    want=$(find "$work/git" -type f | wc -l | tr -d ' ')
    say "IDENTICAL: the zip holds exactly the $want files of $commit"
  else
    diff -r "$top" "$work/git" | head -20 >&2
    die "the zip differs from $commit (see above)"
  fi
}

# ------------------------------------------------------------------ restore

cmd_restore() {
  local kit dest aside f name branch want got failed=0
  set_up || die "no $MODE instance here: nothing to restore"
  [ -f "$HOME_DIR/archiver/recovery-root.key" ] || die "the instance has no recovery root: nothing was archived"
  ls "$HOME_DIR/archiver/recovery/"*.json >/dev/null 2>&1 || die "no recovery card yet: push something and wait until the Archive tab shows it archived"
  # Only once the running archiver says every push is on Autonomi: a
  # stopped one cannot say so, and what it had not stored would be lost.
  running || die "the $MODE forge is not running: start it (./run.sh --$MODE --no-browser) and wait until the Archive tab shows the last push archived; restore checks that before it removes anything"
  local health
  health=$(curl -q --noproxy '*' -fsS -m 10 "$ARCHIVER/api/health") || die "the archiver did not answer"
  [ "$(json_field archives.with_error <<< "$health")" = 0 ] && [ "$(json_field archives.frozen <<< "$health")" = 0 ] \
    || die "an archive reports an error or is frozen ($ARCHIVER/api/health; the Archive tab says why): restoring now would give back an older version; nothing was moved"
  [ "$(json_field archives.archiving <<< "$health")" = 0 ] && [ "$(json_field oldest_unarchived_push_secs <<< "$health")" = 0 ] \
    && [ "$(json_field pointers_pending <<< "$health")" = 0 ] \
    || die "the archive is still catching up with the last push ($ARCHIVER/api/health): wait a minute and run this again"
  lib
  step "1. The backup: the recovery root and the recovery cards"
  # Outside every checkout and Git work tree (it holds the recovery root),
  # private to you: checked on the folder's real path.
  case "$BACKUPS" in /*) ;; *) die "the backup folder (ANTFORGE_DEMO_BACKUPS) must be an absolute path: $BACKUPS" ;; esac
  mkdir -p "$BACKUPS"
  chmod 700 "$BACKUPS"
  local real
  real=$(cd "$BACKUPS" && pwd -P) || die "cannot open $BACKUPS"
  case "$real/" in "$ROOT"/*) die "the backup folder must be outside this checkout (ANTFORGE_DEMO_BACKUPS)" ;; esac
  ! git -C "$real" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
    || die "the backup folder $real is inside a Git work tree, where the recovery root could be committed: choose another (ANTFORGE_DEMO_BACKUPS)"
  kit=$real/backup-$(date +%Y%m%d-%H%M%S)
  [ ! -e "$kit" ] || kit=$kit-$$
  mkdir -p "$kit"
  chmod 700 "$kit"
  cp -p "$HOME_DIR/archiver/recovery-root.key" "$kit/"
  cp -pR "$HOME_DIR/archiver/recovery" "$kit/"
  cmp -s "$HOME_DIR/archiver/recovery-root.key" "$kit/recovery-root.key" || die "the backup copy differs"
  say "  $kit: recovery-root.key and $(ls "$kit/recovery/"*.json | wc -l | tr -d ' ') recovery card(s)"
  say "  (outside this checkout; in real life, off this machine: they alone rebuild everything)"
  # The Trash checked before anything is asked, stopped or moved.
  local trash
  trash=$(system_trash) || exit 1
  if [ "$MODE" = mainnet ]; then
    confirm DELETE "This stops the mainnet forge and moves the whole instance (${HOME_DIR#"$ROOT"/}: Gitea, its repositories, the archiver's database and caches) to the Trash; only the backup above and Autonomi remain"
  else
    confirm DELETE "This stops the local forge (its test network keeps running) and moves Gitea's and the archiver's folders, every local copy of the history, to the Trash"
  fi
  step "2. Losing the server"
  for pid in $(ps -A -o pid= -o args= 2>/dev/null | grep -F "$SCRIPTS/signin.mjs" | grep -F -- "--state-dir $HOME_DIR/run" | sed 's/^ *\([0-9][0-9]*\).*/\1/'); do
    kill "$pid" 2>/dev/null || true
  done
  AF_HOME=$HOME_DIR "$SCRIPTS/forge.sh" stop || die "the forge did not stop: nothing was moved"
  assert_stopped
  if [ "$MODE" = mainnet ]; then
    move_to_trash "$HOME_DIR" "$trash"
  else
    # The local network lives in the instance's autonomi/ and keeps running:
    # it stands for Autonomi here.
    aside=$(mktemp -d "$HOME_DIR/lost.XXXXXX")
    for f in gitea archiver bin hook.json secrets run; do
      [ ! -e "$HOME_DIR/$f" ] || mv "$HOME_DIR/$f" "$aside/"
    done
    move_to_trash "$aside" "$trash"
  fi
  say "  gone: Gitea's repositories, the archiver's database, mirrors and caches"
  step "3. Rebuilding every repository from Autonomi alone, with the backup (nothing is paid)"
  dest=$DEMO/recovered-$(date +%Y%m%d-%H%M%S)
  local again
  again="$(printf '%q ' "$SCRIPTS/mainnet-recover.sh" --kit "$kit")--dest $(printf '%q' "$DEMO")/recovered-\$(date +%Y%m%d-%H%M%S)"
  [ "$MODE" = mainnet ] || again="$again $(printf '%q ' --network devnet --devnet-state-dir "$HOME_DIR/autonomi")"
  local recover=("$SCRIPTS/mainnet-recover.sh" --kit "$kit" --dest "$dest")
  [ "$MODE" = mainnet ] || recover+=(--network devnet --devnet-state-dir "$HOME_DIR/autonomi")
  if ! "${recover[@]}"; then
    say ""
    say "The server's copies are in the Trash; the backup is kept in $kit."
    say "Once the network answers again, rebuild from the backup alone with:"
    say "  $again"
    die "the rebuild did not finish (see above). Or, to undo the demo's loss: $(undo_hint)"
  fi
  [ -n "$COMPARE" ] || return 0
  [ -d "$COMPARE/.git" ] || die "--compare: no Git project at $COMPARE"
  # The repository it was pushed to: its remote on this forge.
  name=$(git -C "$COMPARE" remote -v | sed -n "s|^[^[:space:]]*[[:space:]]*$GITEA/\([^/[:space:]]*\)/\([^[:space:]]*\)[[:space:]].*|\1__\2|p" | head -1)
  name=${name%.git}
  [ -n "$name" ] || die "--compare: $COMPARE has no remote on $GITEA (the one it was pushed to)"
  step "4. Comparing with $COMPARE"
  for f in "$dest"/*.git; do
    case "$(basename "$f")" in "$name".*) ;; *) continue ;; esac
    for branch in $(git -C "$COMPARE" for-each-ref --format='%(refname)' refs/heads refs/tags); do
      want=$(git -C "$COMPARE" rev-parse "$branch")
      got=$(git --git-dir="$f" rev-parse -q --verify "$branch" 2>/dev/null || true)
      if [ "$want" = "$got" ]; then say "  same   ${branch#refs/*/}  ${want:0:12}"
      else say "  DIFFERS ${branch#refs/*/}: project ${want:0:12}, recovered ${got:-missing}"; failed=1; fi
    done
    [ "$failed" = 0 ] && { say "RESTORED: every branch and tag of $COMPARE came back from Autonomi"; return 0; }
    die "some branches or tags did not come back (see above). $(undo_hint)"
  done
  die "no recovered repository is ${name/__//}. $(undo_hint)"
}

# How to put the server's own copies back after a restore that did not
# give everything back: they are in the Trash, untouched.
undo_hint() {
  if [ "$MODE" = mainnet ]; then
    printf 'The server was moved whole to %q: move it back to %q and start it (./run.sh --mainnet --no-browser)' "${MOVED_TO:-the Trash}" "$HOME_DIR"
  else
    printf 'The server'"'"'s folders are in %q: move them back into %q and start it (./run.sh --local --no-browser)' "${MOVED_TO:-the Trash}" "$HOME_DIR"
  fi
}

# ------------------------------------------------------------------ reset

cmd_reset() {
  local have_archives=0 ours
  lib
  step "Tearing the $MODE demo down"
  if [ "$MODE" = mainnet ] && set_up && ls "$HOME_DIR/archiver/recovery/"*.json >/dev/null 2>&1; then
    have_archives=1
  fi
  if [ "$have_archives" = 1 ]; then
    say "  This instance has archives on mainnet, paid for: its recovery root (archiver/recovery-root.key)"
    say "  is the only key to them, unless a backup was made (scripts/demo.sh restore keeps one in"
    say "  $BACKUPS). It goes to the Trash with the instance."
  fi
  if [ "$MODE" = mainnet ]; then
    # Typed on mainnet, always (no --yes): what goes holds paid archives'
    # only recovery root, or the wallet's key.
    if [ -d "$HOME_DIR" ] || [ -d "$DEMO" ] || { [ "$FORGET_KEY" = 1 ] && [ -f "$KEY_FILE" ]; }; then
      YES=0 confirm DELETE "Move the mainnet instance (if any), .local/demo$([ "$FORGET_KEY" = 1 ] && printf ' and the kept wallet key') to the Trash"
    fi
  elif [ -d "$HOME_DIR" ] || [ -d "$DEMO" ]; then
    confirm RESET "Move the local instance and .local/demo to the Trash"
  fi
  local trash=""
  if [ -d "$HOME_DIR" ] || [ -d "$DEMO" ]; then
    trash=$(system_trash) || exit 1
  fi
  if set_up; then
    "$ROOT/run.sh" stop "--$MODE" || die "the forge did not stop: nothing was moved"
    assert_stopped
    move_to_trash "$HOME_DIR" "$trash"
  elif [ -d "$HOME_DIR" ]; then
    # A first start that stopped half way (no forge.env yet): moved aside
    # once nothing of it runs.
    if ps -A -o args= 2>/dev/null | grep -F -- "$HOME_DIR/" | grep -v grep >/dev/null; then
      die "a process still uses $HOME_DIR: stop it first (./run.sh stop --$MODE); nothing was moved"
    fi
    assert_stopped
    move_to_trash "$HOME_DIR" "$trash"
    say "  (a half set-up $MODE instance)"
  else
    say "  no $MODE instance set up in this checkout"
  fi
  [ ! -d "$DEMO" ] || move_to_trash "$DEMO" "$trash"
  # Git's credential helper for this forge's address: only the one this
  # checkout's ./run.sh set (another checkout's stays as it is).
  ours="!\"$ROOT/scripts/git-credential.sh\" \"$HOME_DIR\""
  if git config --global --get-all "credential.$GITEA.helper" 2>/dev/null | grep -qxF -- "$ours"; then
    git config --global --fixed-value --unset-all "credential.$GITEA.helper" "$ours"
    # The empty entry ./run.sh put first goes too, once nothing else is left.
    if [ -z "$(git config --global --get-all "credential.$GITEA.helper" 2>/dev/null | tr -d '[:space:]')" ]; then
      git config --global --unset-all "credential.$GITEA.helper" 2>/dev/null || true
    fi
    say "  removed this checkout's Git credential helper for $GITEA"
  elif git config --global --get-all "credential.$GITEA.helper" >/dev/null 2>&1; then
    say "  left Git's credential helpers for $GITEA as they are (not this checkout's)"
  fi
  if [ "$MODE" = mainnet ] && [ -f "$KEY_FILE" ]; then
    if [ "$FORGET_KEY" = 1 ]; then
      forget_key
    else
      say "  kept the wallet key in $KEY_FILE (--forget-key moves it to the Trash)"
    fi
  fi
  [ ! -d "$BACKUPS" ] || say "  backups made by restore are kept in $BACKUPS (each holds a recovery root)"
  [ "$BROWSER" = 0 ] || clear_browser
  say "RESET DONE: ./run.sh --$MODE starts from zero"
}

# The system's Trash (macOS ~/.Trash; elsewhere the XDG Trash), resolved to
# its real path: never inside this checkout or any Git work tree, where an
# instance's recovery root could be committed. Dies (nothing moved) else.
system_trash() {
  local trash real
  if [ -d "$HOME/.Trash" ]; then trash=$HOME/.Trash
  else
    trash=${XDG_DATA_HOME:-$HOME/.local/share}/Trash/files
    if [ ! -d "$trash" ]; then
      mkdir -p "$trash" && chmod 700 "${trash%/files}" "$trash" || die "cannot create the Trash $trash: nothing was moved"
    fi
  fi
  real=$(cd "$trash" 2>/dev/null && pwd -P) || die "cannot open the Trash ($trash): nothing was moved"
  case "$real/" in "$ROOT"/*) die "the Trash ($trash) is inside this checkout: nothing was moved" ;; esac
  ! git -C "$real" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
    || die "the Trash ($trash) resolves into a Git work tree ($real): nothing was moved; make it a folder of its own first"
  printf '%s' "$real"
}

# Move PATH into its own new folder of the checked Trash (TRASH, from
# system_trash). Never deleted.
move_to_trash() { # PATH TRASH
  local dest
  [ -e "$1" ] || return 0
  case "$2" in
    */Trash/files)
      # The XDG Trash (Linux): the entry under files/ and its .trashinfo
      # under info/, written first, so the desktop lists and restores it.
      local base name info from i=1
      base=$(basename "$1")
      info=${2%/files}/info
      mkdir -p "$info" && chmod 700 "$info" || die "cannot create $info"
      from=$(cd "$(dirname "$1")" && pwd -P)/$base
      name=$base
      while [ -e "$2/$name" ] || [ -e "$info/$name.trashinfo" ]; do name=$base.$i; i=$((i + 1)); done
      ( set -o noclobber
        printf '[Trash Info]\nPath=%s\nDeletionDate=%s\n' "$(uri_path "$from")" "$(date +%Y-%m-%dT%H:%M:%S)" > "$info/$name.trashinfo"
      ) || die "cannot write $info/$name.trashinfo"
      if ! mv "$1" "$2/$name"; then
        mv "$info/$name.trashinfo" "$info/.$name.trashinfo.unused" 2>/dev/null || true
        die "could not move $1 to $2"
      fi
      MOVED_TO=$2/$name
      ;;
    *)
      dest=$(mktemp -d "$2/antforge-$(date +%Y%m%d-%H%M%S)-XXXXXX") || die "cannot create a folder in $2"
      mv "$1" "$dest/" || die "could not move $1 to $dest"
      MOVED_TO=$dest/$(basename "$1")
      ;;
  esac
  say "  moved $1 -> $MOVED_TO"
}

# A path as a .trashinfo writes it: every byte but unreserved ones and /
# percent-encoded.
uri_path() {
  local LC_ALL=C s=$1 out="" c
  while [ -n "$s" ]; do
    c=${s:0:1}; s=${s:1}
    case "$c" in
      [A-Za-z0-9/._~-]) out+=$c ;;
      *) out+=$(printf '%%%02X' "$(( $(printf '%d' "'$c") & 255 ))") ;;
    esac
  done
  printf '%s' "$out"
}

# The kept wallet key (and only it) to the system's Trash, unread: never
# into a folder of a checkout. Refused where there is no such Trash.
forget_key() {
  local trash
  # The same checked Trash as everything else; when it is not safe, the
  # key stays where it is.
  if ! trash=$(system_trash 2>/dev/null); then
    say "  the Trash is missing or not a safe place for the key (inside a checkout or a Git work tree): $KEY_FILE was left as it is; move it yourself"
    return 0
  fi
  move_to_trash "$KEY_FILE" "$trash"
  say "  (the kept wallet key, unread: ./run.sh --mainnet asks for a key again)"
}

# The archive page pins the archive's signing key in the browser (trust on
# first use): a new instance on the same port is refused until that site's
# data is cleared. This serves, on the forge's own (now free) ports, a page
# that clears it, and opens it in the default browser.
clear_browser() {
  local p
  for p in "$GITEA_PORT" "$ARCHIVER_PORT"; do
    ! lsof -nP -iTCP:"$p" -sTCP:LISTEN -t >/dev/null 2>&1 || die "port $p is in use: stop the forge first"
  done
  step "Clearing the browser's data for 127.0.0.1:$GITEA_PORT and :$ARCHIVER_PORT"
  node - "$GITEA_PORT" "$ARCHIVER_PORT" <<'JS' &
const http = require('node:http');
const page = `<!doctype html><meta charset=utf-8><title>cleared</title><body style="font:16px system-ui;margin:40px">
<p id=s>Clearing...</p><script>
(async () => {
  try { localStorage.clear(); sessionStorage.clear(); } catch {}
  try { for (const d of (await indexedDB.databases?.()) || []) if (d.name) indexedDB.deleteDatabase(d.name); } catch {}
  try { for (const k of await caches.keys()) await caches.delete(k); } catch {}
  document.getElementById('s').textContent = 'This site\\'s data is cleared (' + location.host + '). You can close this tab.';
  fetch('/done').catch(() => {});
})();
</script>`;
const left = new Set(process.argv.slice(2));
const servers = [];
for (const port of left) {
  const s = http.createServer((req, res) => {
    if (req.url === '/done') {
      res.end();
      left.delete(port);
      if (left.size === 0) { servers.forEach((x) => x.close()); process.exit(0); }
      return;
    }
    // This origin's storage only (where the archive's key is remembered):
    // cookies are shared by every port of 127.0.0.1, other services' too.
    res.writeHead(200, { 'content-type': 'text/html', 'clear-site-data': '"storage"', 'cache-control': 'no-store' });
    res.end(page);
  }).listen(Number(port), '127.0.0.1');
  servers.push(s);
}
setTimeout(() => process.exit(1), 120000);
JS
  local server=$!
  sleep 1
  for p in "$GITEA_PORT" "$ARCHIVER_PORT"; do
    if [ "$(uname -s)" = Darwin ]; then open "http://127.0.0.1:$p/"
    elif command -v xdg-open >/dev/null 2>&1; then xdg-open "http://127.0.0.1:$p/" >/dev/null 2>&1
    else say "  open http://127.0.0.1:$p/ in your browser"; fi
  done
  if wait "$server"; then say "  cleared in the default browser (other browsers: clear this site's data by hand)"
  else say "  the browser did not load both pages within 2 minutes: clear the site data of 127.0.0.1 by hand"; fi
}

# ------------------------------------------------------------------ rehearse

cmd_rehearse() {
  [ -f "$ROOT/tests/e2e/node_modules/playwright/index.mjs" ] \
    || die "the rehearsal drives Chromium with Playwright: run scripts/demo.sh setup --rehearsal"
  [ ! -e "$ROOT/.local/forge" ] \
    || die "a local instance is set up in this checkout: the rehearsal starts from zero; run scripts/demo.sh reset --local first, or rehearse in a fresh clone"
  [ ! -e "$DEMO" ] || die ".local/demo exists: run scripts/demo.sh reset --local first"
  exec node "$ROOT/tests/e2e/gitea/demo-e2e.mjs" "${PASS[@]+"${PASS[@]}"}"
}

case "$CMD" in
  preflight) cmd_preflight ;;
  setup) cmd_setup ;;
  project) cmd_project ;;
  quote) cmd_quote ;;
  user) cmd_user ;;
  download) cmd_download ;;
  restore) cmd_restore ;;
  reset) cmd_reset ;;
  rehearse) cmd_rehearse ;;
  -h|--help|help) usage ;;
  *) usage >&2; die "unknown command: $CMD" ;;
esac
