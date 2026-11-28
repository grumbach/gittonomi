# Shared helpers for Gittonomi's scripts. Source, do not execute. bash 3.2 compatible.
# Nothing here deletes files: disposable artifacts are moved to ~/.Trash.
set -euo pipefail
POC_ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
POC_STATE_DIR=${POC_STATE_DIR:-$POC_ROOT/.poc/state}
POC_BIN=$POC_ROOT/target/release
POC_LOG_DIR=$POC_STATE_DIR/logs
mkdir -p "$POC_STATE_DIR" "$POC_LOG_DIR"

log() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*" >&2 || true; }
die() { log "ERROR: $*"; exit 1; }

# Move a path to the Trash into its own fresh directory (no name collisions,
# never overwrites). Never rm.
to_trash() {
  local p=$1 dest trash
  [ -e "$p" ] || return 0
  # AF_ASIDE_DIR: where a test's moved-aside copies go (removed with the test's
  # own directory after a passing run), unless it is inside what moves. Else
  # macOS has ~/.Trash; elsewhere a git-ignored folder in the repository.
  trash=''
  if [ -n "${AF_ASIDE_DIR:-}" ]; then
    case "$AF_ASIDE_DIR/" in "$p"/*) ;; /*) trash=$AF_ASIDE_DIR ;; esac
  fi
  if [ -n "$trash" ]; then (umask 077; mkdir -p "$trash")
  elif [ -d "$HOME/.Trash" ]; then trash=$HOME/.Trash
  else trash=$POC_ROOT/.local/trash; mkdir -p "$trash"; fi
  dest=$(mktemp -d "$trash/autonomi-forge-poc-$(date +%Y%m%d-%H%M%S)-XXXXXX") || die "cannot create a Trash directory"
  mv "$p" "$dest/" || die "could not move $p to $dest"
  log "moved $p -> $dest/"
}

pid_alive() { [ -n "${1:-}" ] && kill -0 "$1" 2>/dev/null; }

# Every "is it running?" decision needs ps and signals. Where they are denied
# (some sandboxes), every process would look gone, and a stop or clean would
# report success while the devnet keeps running. Fail closed instead.
require_process_inspection() {
  local me
  me=$(ps -o pid= -p $$ 2>/dev/null | tr -d ' ') || me=""
  if [ "$me" != "$$" ] || ! kill -0 $$ 2>/dev/null; then
    die "cannot inspect processes here (ps or signals are denied, as in some sandboxes); refusing to decide whether the forge's processes are running. Run this outside the sandbox."
  fi
}
read_pid() { [ -f "$1" ] && tr -d ' \n' < "$1" || true; }

# Process identity = start time + command line, recorded next to the pid file.
# Every signal goes to one saved PID, and only while that PID's live identity
# still equals the saved identity, so a reused PID is never touched.
identity_of() { { ps -o lstart= -p "$1"; ps -o command= -p "$1"; } 2>/dev/null; }
# exec_identity PID [EXPECTED_COMMAND_SUBSTRING]: the identity of a process
# just started in the background, once it runs its program. Until then its
# command line is the shell's or nohup's (which names the program too), and
# an identity taken then never matches again.
exec_identity() {
  local i=0 cmd
  while [ "$i" -lt 50 ]; do
    cmd=$(ps -o command= -p "$1" 2>/dev/null) || return 1
    [ -n "$cmd" ] || return 1
    case "$cmd" in
      nohup\ *) ;;
      *"${2:-}"*) identity_of "$1"; return 0 ;;
    esac
    sleep 0.1; i=$((i + 1))
  done
  return 1
}
record_identity() { # PIDFILE [EXPECTED_COMMAND_SUBSTRING]
  local pid id; pid=$(read_pid "$1")
  pid_alive "$pid" || return 1
  id=$(exec_identity "$pid" "${2:-}") || return 1
  printf '%s\n' "$id" > "$1.identity"
}
# identity_matches PID SAVED_IDENTITY EXPECTED_COMMAND_SUBSTRING
identity_matches() {
  [ -n "$1" ] && [ -n "$2" ] || return 1
  [ "$(identity_of "$1")" = "$2" ] || return 1
  case "$2" in *"$3"*) return 0;; *) return 1;; esac
}
pid_is_ours() { # PIDFILE EXPECTED_COMMAND_SUBSTRING
  local pid saved
  pid=$(read_pid "$1"); saved=$(cat "$1.identity" 2>/dev/null || true)
  identity_matches "$pid" "$saved" "$2"
}

# wait_gone PID IDENTITY SECS: wait until that identity is no longer alive.
wait_gone() {
  local i=0
  while [ "$(identity_of "$1")" = "$2" ] && [ "$i" -lt "$3" ]; do sleep 1; i=$((i + 1)); done
  [ "$(identity_of "$1")" != "$2" ]
}

# terminate_identity PID IDENTITY GRACE: CONT, TERM, wait, KILL, wait, every
# signal gated on the live identity still equalling IDENTITY. Fails if it survives.
terminate_identity() {
  local pid=$1 id=$2 grace=$3
  [ -n "$pid" ] && [ -n "$id" ] || return 0
  [ "$(identity_of "$pid")" = "$id" ] || return 0
  kill -CONT "$pid" 2>/dev/null || true   # a stopped process cannot handle SIGTERM
  [ "$(identity_of "$pid")" = "$id" ] && kill -TERM "$pid" 2>/dev/null || true
  wait_gone "$pid" "$id" "$grace" && return 0
  log "process $pid did not stop in ${grace}s, sending SIGKILL"
  [ "$(identity_of "$pid")" = "$id" ] && kill -KILL "$pid" 2>/dev/null || true
  wait_gone "$pid" "$id" 10 || { log "ERROR: process $pid survived SIGKILL"; return 1; }
}

# The devnet runs in its own process group (started with job control), so the
# group id owns every descendant (Anvil) even after the parent dies. A process
# group id cannot be reused while any member is alive, so signalling a non-empty
# group recorded by us is safe.
group_members() { ps -A -o pid=,pgid= 2>/dev/null | while read -r p g; do [ "$g" = "$1" ] && echo "$p"; done; }
group_alive() { [ -n "$(group_members "$1")" ]; }

# record_members PGID FILE: append identities of live group members not yet
# recorded ("pid<TAB>identity" per line). Called while the devnet runs.
record_members() {
  local k id
  for k in $(group_members "$1"); do
    grep -q "^$k	" "$2" 2>/dev/null && continue
    id=$(identity_of "$k" | tr '\n' ' ')
    [ -n "$id" ] && printf '%s\t%s\n' "$k" "$id" >> "$2"
  done
}

# group_owned PGID LEADER_PID LEADER_IDENTITY MEMBERS_FILE: true only if a live
# member of the group is provably ours (its identity matches a recorded one).
# While that member lives, the group id cannot have been reused, so signalling
# the group is safe. A bare persisted number never authorizes a signal.
group_owned() {
  local pgid=$1 lpid=$2 lid=$3 file=$4 k id
  [ -n "$pgid" ] || return 1
  if [ -n "$lid" ] && [ "$(ps -o pgid= -p "$lpid" 2>/dev/null | tr -d ' ')" = "$pgid" ] && [ "$(identity_of "$lpid")" = "$lid" ]; then
    return 0
  fi
  [ -f "$file" ] || return 1
  while IFS="$(printf '\t')" read -r k id; do
    [ "$(ps -o pgid= -p "$k" 2>/dev/null | tr -d ' ')" = "$pgid" ] || continue
    [ "$(identity_of "$k" | tr '\n' ' ')" = "$id" ] && return 0
  done < "$file"
  return 1
}

# stop_group PGID GRACE LEADER_PID LEADER_IDENTITY MEMBERS_FILE: CONT+TERM the
# group, wait, then KILL; every signal requires group_owned. Fails if an owned
# group survives. An unverifiable group is reported and left alone.
stop_group() {
  local pgid=$1 grace=${2:-60} lpid=$3 lid=$4 file=$5 i=0
  [ -n "$pgid" ] || return 0
  group_alive "$pgid" || return 0
  if ! group_owned "$pgid" "$lpid" "$lid" "$file"; then
    # Fail closed: never signal it, never claim it is gone, keep the records.
    log "ERROR: process group $pgid is alive but cannot be proven ours; not signalling it."
    log "       Inspect with: ps -A -o pid,pgid,lstart,command | grep ' $pgid '"
    log "       If it is not the devnet: POC_STATE_DIR=$POC_STATE_DIR scripts/testnet-stop.sh --forget (retires records, sends nothing)"
    return 1
  fi
  kill -CONT -- "-$pgid" 2>/dev/null || true
  kill -TERM -- "-$pgid" 2>/dev/null || true
  while group_alive "$pgid" && [ "$i" -lt "$grace" ]; do sleep 1; i=$((i + 1)); done
  if group_alive "$pgid" && group_owned "$pgid" "$lpid" "$lid" "$file"; then
    log "process group $pgid still alive after ${grace}s, sending SIGKILL"
    kill -KILL -- "-$pgid" 2>/dev/null || true
    i=0; while group_alive "$pgid" && [ "$i" -lt 10 ]; do sleep 1; i=$((i + 1)); done
  fi
  if group_alive "$pgid" && group_owned "$pgid" "$lpid" "$lid" "$file"; then
    log "ERROR: process group $pgid survived SIGKILL"; return 1
  fi
  return 0
}

# Stop the devnet recorded in DEV_DIR: identity-checked leader, then its process
# group (only while ownership is provable). Non-zero if an owned process survives.
# stop_devnet DEV_DIR EXPECT GRACE
stop_devnet() {
  local dir=$1 expect=$2 grace=${3:-60} pid saved pgid
  pid=$(read_pid "$dir/pid")
  saved=$(cat "$dir/pid.identity" 2>/dev/null || true)
  pgid=$(read_pid "$dir/pgid")
  if identity_matches "$pid" "$saved" "$expect"; then
    # The leader is verified: members found now are provably in our group.
    [ -n "$pgid" ] && record_members "$pgid" "$dir/pgid.members"
    terminate_identity "$pid" "$saved" "$grace" || true
  fi
  stop_group "$pgid" "$grace" "$pid" "$saved" "$dir/pgid.members"
}

# Serialize devnet lifecycle scripts (start/stop/ctl) on one lock file, shared
# by every devnet of this checkout; the lock file is never removed. Call as:
# lifecycle_lock "$0" "$@"
lifecycle_lock() {
  require_process_inspection
  [ -n "${POC_LIFECYCLE_LOCKED:-}" ] && return 0
  export POC_LIFECYCLE_LOCKED=1
  local lock=$POC_ROOT/.local/devnet-lifecycle.lock
  mkdir -p "$POC_ROOT/.local"
  : >> "$lock"
  if command -v lockf >/dev/null 2>&1; then exec lockf -k -t 180 "$lock" bash "$@"
  # --close: the lock descriptor must not leak into the long-running devnet.
  elif command -v flock >/dev/null 2>&1; then exec flock --close -w 180 "$lock" bash "$@"
  else log "warning: neither lockf nor flock found; running without the lifecycle lock"
  fi
}

# Rename a stale state file aside with a unique name (kept for inspection, in
# the instance's own folder). Refuses to overwrite.
retire() {
  [ -e "$1" ] || return 0
  local n=0 target
  while :; do
    target="$1.stale-$(date +%s)-$$-$n"
    [ -e "$target" ] || break
    n=$((n + 1))
  done
  mv -n "$1" "$target" || die "could not retire $1"
}

# Build the release binaries from the current sources (a no-op in about a
# second when nothing changed) and take their directory from Cargo's own
# report, whatever target directory or triple Cargo is configured with: the
# binaries launched are the ones just built. On failure it logs why and
# returns 1, so a caller can show the build's output first: call it as
# `ensure_release_build || exit 1` (or with a handler of its own).
ensure_release_build() {
  local messages exe
  messages=$(cd "$POC_ROOT" && cargo build --release --locked --workspace --bins --message-format=json-render-diagnostics) \
    || { log "ERROR: cargo build --release failed"; return 1; }
  # Cargo's JSON is parsed as JSON (a path may hold quotes or backslashes):
  # the last forge-devnet binary it reports.
  exe=$(printf '%s\n' "$messages" | node -e '
let s = "";
process.stdin.on("data", (d) => (s += d)).on("end", () => {
  let exe = "";
  for (const line of s.split("\n")) {
    if (!line.startsWith("{")) continue;
    let m;
    try { m = JSON.parse(line); } catch { continue; }
    if (m.reason === "compiler-artifact" && m.target?.name === "forge-devnet" && m.target?.kind?.includes("bin") && typeof m.executable === "string") exe = m.executable;
  }
  process.stdout.write(exe);
});') || exe=""
  [ -n "$exe" ] && [ -x "$exe" ] || { log "ERROR: cargo build --release did not report the forge-devnet executable"; return 1; }
  POC_BIN=$(dirname "$exe")
}

# The wallet key's file, checked without being read: a regular file (not a
# link, and with no other name) of this user's, mode 600 exactly, with no
# access list, the size of one key in hex, on a local disk, in folders that
# no other user can change all the way up, and outside every Git work tree
# (nothing can commit it), this checkout and synced or removable folders.
# KEY_FILE_REAL is then its path with no link in it: the one to use.
key_file_check() { # PATH
  local f=$1 dir d mode dmode owner downer size links mp
  [ ! -L "$f" ] || die "the wallet key file is a symbolic link: give the file itself ($f)"
  [ -f "$f" ] || die "the wallet key file is missing or not a regular file: $f"
  dir=$(cd "$(dirname "$f")" && pwd -P) || die "cannot open the wallet key file's folder"
  # Its real folder, through any link, is never named like a key either.
  ! printf '%s' "$dir" | grep -Eq '[0-9a-fA-F]{64}' \
    || die "the wallet key file's folder has a name that looks like a key (not printed): keep the file in another folder"
  KEY_FILE_REAL=$dir/$(basename "$f")
  if [ "$(uname -s)" = Darwin ]; then
    mode=$(stat -f %Lp "$f") owner=$(stat -f %u "$f") size=$(stat -f %z "$f") links=$(stat -f %l "$f")
    # An access list shows as entries after the first line.
    [ "$(ls -lde "$f" | wc -l | tr -d ' ')" = 1 ] || die "the wallet key file has an access list (ls -le $f): remove it with chmod -N"
  else
    mode=$(stat -c %a "$f") owner=$(stat -c %u "$f") size=$(stat -c %s "$f") links=$(stat -c %h "$f")
    case "$(ls -ld "$f" | cut -c11)" in +) die "the wallet key file has an access list (getfacl $f): remove it with setfacl -b" ;; esac
  fi
  [ "$owner" = "$(id -u)" ] || die "the wallet key file belongs to another user: it must be yours ($f)"
  [ "$mode" = 600 ] || die "the wallet key file's mode is $mode: it must be 600, readable and writable by you alone (chmod 600 $f)"
  [ "$links" = 1 ] || die "the wallet key file has other names (hard links): keep a single file ($f)"
  case "$size" in 64|65|66|67|68) ;; *) die "the wallet key file is $size bytes: it must hold one private key in hex (64 characters, an optional 0x and a newline) and nothing else" ;; esac
  # No other user can swap a folder on its way: each one, up to /, is root's
  # or yours, and only its owner can write to it.
  d=$dir
  while :; do
    if [ "$(uname -s)" = Darwin ]; then dmode=$(stat -f %Lp "$d") downer=$(stat -f %u "$d")
    else dmode=$(stat -c %a "$d") downer=$(stat -c %u "$d"); fi
    case "$downer" in 0|"$(id -u)") ;; *) die "a folder above the wallet key file belongs to another user ($d): keep the file under folders only you or the system own" ;; esac
    [ $((8#$dmode & 8#022)) = 0 ] || die "a folder above the wallet key file can be written by others ($d, mode $dmode): keep the file in folders only their owner can change"
    # An access list may deny (as macOS's home folders do), never allow.
    if [ "$(uname -s)" = Darwin ] && ls -lde "$d" | sed -n '2,$p' | grep -q ' allow '; then
      die "a folder above the wallet key file has an access list allowing others in ($d: ls -led $d): keep the file in folders without one"
    fi
    [ "$d" = / ] && break
    d=$(dirname "$d")
  done
  # A local disk: not a network, removable or synced folder.
  if [ "$(uname -s)" = Darwin ]; then
    mp=$(df -P "$dir" | tail -1 | sed 's/^.*[0-9]% *//')
    # "local" among the mount's own options (the last parentheses), exactly.
    local line opts
    line=$(mount | grep -F " on $mp (" | head -1)
    opts=${line##* (}
    opts=${opts%)}
    case ", $opts, " in
      *", local, "*) ;;
      *) die "the wallet key file is not on a local disk ($mp): keep it on this machine's own disk" ;;
    esac
  else
    # Only filesystems known to be local.
    local fstype
    fstype=$(stat -f -c %T "$dir" 2>/dev/null) || fstype=""
    case "$fstype" in
      ext2/ext3|ext4|xfs|btrfs|zfs|f2fs|bcachefs|jfs|reiserfs|tmpfs|overlayfs) ;;
      '') die "cannot tell which filesystem holds the wallet key file ($dir)" ;;
      *) die "the wallet key file is on a filesystem not known to be local ($fstype, $dir): keep it on this machine's own disk" ;;
    esac
  fi
  ! git -C "$dir" rev-parse --is-inside-work-tree >/dev/null 2>&1 \
    || die "the wallet key file is inside a Git work tree ($dir): move it out, where nothing can commit it"
  case "$dir/" in
    "$POC_ROOT"/*) die "the wallet key file is inside this checkout ($dir): move it out" ;;
    "$HOME/Library/Mobile Documents/"*|"$HOME/Library/CloudStorage/"*|"$HOME/Dropbox/"*|"$HOME/Google Drive/"*|"$HOME/OneDrive"*|/Volumes/*)
      die "the wallet key file is in a synced or removable folder ($dir): keep it on this machine's own disk" ;;
  esac
  if [ "$(uname -s)" = Darwin ]; then
    case "$dir/" in
      "$HOME/Desktop/"*|"$HOME/Documents/"*) die "the wallet key file is in ~/Desktop or ~/Documents, which iCloud may sync: keep it elsewhere, for example ~/.gittonomi/mainnet-wallet.key (where ./run.sh --mainnet keeps it)" ;;
    esac
  fi
}
