#!/usr/bin/env bash
# Rebuild every repository of a mainnet instance from Autonomi alone, with a
# clone of this code and the backup ./run.sh --mainnet asks you to keep: the
# recovery root and the recovery cards. No wallet, no Gitea and no archiver
# database are needed, and reading pays nothing.
#
#   scripts/mainnet-recover.sh --kit DIR [--dest DIR]
#
# DIR holds recovery-root.key and the cards, in recovery/ as the instance keeps
# them (.local/forge-mainnet/archiver is such a folder) or in cards/. For each
# card it rebuilds the repository and its release attachments, opened with the
# recovery root, and checks it with `git fsck`. Exit 0 only when every one
# passes.
#
# Options:
#   --dest DIR   where the repositories go (default .local/recovered-<time>; must be new)
#   --network devnet --devnet-state-dir DIR
#                read from a running local devnet instead, for example a local
#                instance's: --kit .local/forge/archiver --network devnet
#                --devnet-state-dir .local/forge/autonomi
set +x
set -euo pipefail
SCRIPTS=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$SCRIPTS/.." && pwd)

fail() { printf '[%s] ERROR: %s\n' "$(date +%H:%M:%S)" "$*" >&2; exit 1; }
# A private key given as an argument is refused before anything can echo it.
for arg in "$@"; do
  if printf '%s' "$arg" | grep -Eq '[0-9a-fA-F]{64}'; then
    fail "an argument looks like a private key (not printed): this script needs no key. It is now in your shell's history, so treat that wallet as exposed and move its funds to a new one"
  fi
done
say() { printf '[%s] %s\n' "$(date +%H:%M:%S)" "$*"; }
KIT=""
DEST=""
NETWORK=mainnet
DEVNET=""
while [ $# -gt 0 ]; do
  case "$1" in
    --kit) KIT=${2:?}; shift 2 ;;
    --dest) DEST=${2:?}; shift 2 ;;
    --network) NETWORK=${2:?}; shift 2 ;;
    --devnet-state-dir) DEVNET=${2:?}; shift 2 ;;
    *) fail "unknown option $1 (see the top of $0)" ;;
  esac
done
[ -n "$KIT" ] || fail "--kit DIR is required: the folder holding recovery-root.key and the recovery cards (see the top of $0)"
[ -f "$KIT/recovery-root.key" ] || fail "$KIT/recovery-root.key is missing: it opens the sealed archives"
CARDS_DIR=""
for d in "$KIT/recovery" "$KIT/cards"; do
  ls "$d/"*.json >/dev/null 2>&1 || continue
  [ -z "$CARDS_DIR" ] || fail "$KIT holds recovery cards in both recovery/ and cards/: keep one of them"
  CARDS_DIR=$d
done
[ -n "$CARDS_DIR" ] || fail "$KIT holds no recovery card (in recovery/ or cards/)"
case "$NETWORK" in
  mainnet) NET_ARGS=(--mainnet) ;;
  devnet)
    [ -n "$DEVNET" ] || fail "--network devnet needs --devnet-state-dir DIR"
    NET_ARGS=(--devnet-state-dir "$DEVNET")
    ;;
  *) fail "--network must be mainnet or devnet" ;;
esac
DEST=${DEST:-$ROOT/.local/recovered-$(date +%Y%m%d-%H%M%S)}
case "$DEST" in /*) ;; *) DEST=$PWD/$DEST ;; esac
[ ! -e "$DEST" ] || fail "$DEST exists: recovery writes into a new directory"
for t in git node cargo; do command -v "$t" >/dev/null || fail "$t is required"; done

say "building the release binaries"
POC_STATE_DIR=$ROOT/.poc/state
# shellcheck source=lib.sh
. "$SCRIPTS/lib.sh"
ensure_release_build || exit 1
CLI=$POC_BIN/forge-cli
( umask 077; mkdir -p "$DEST" )

ok=1
for card in "$CARDS_DIR/"*.json; do
  name=$(node -e 'process.stdout.write(JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")).full_name || "")' "$card")
  [ -n "$name" ] || fail "$card names no repository"
  aid=$(node -e 'process.stdout.write(String(JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")).archive_id || ""))' "$card")
  case "$aid" in ''|*[!0-9a-f]*) fail "$card has no archive id" ;; esac
  # One folder per archive: two archives of one name (a repository deleted
  # and made again) do not meet.
  repo=$DEST/${name//\//__}.${aid:0:16}.git
  say "$name: reading it back from Autonomi ($NETWORK; nothing is paid)"
  if ! "$CLI" recover --card "$card" --recovery-key "$KIT/recovery-root.key" --dest "$repo" \
    --artifacts-dir "$repo.attachments" "${NET_ARGS[@]}"; then
    say "$name: FAILED to recover (see above)"; ok=0; continue
  fi
  # The same checks a restore applies (what the forge accepts, it restores),
  # run on that repository alone (--git-dir: never an enclosing checkout).
  if ! git --git-dir="$repo" -c fsck.badTimezone=ignore -c fsck.missingSpaceBeforeDate=ignore \
    -c fsck.zeroPaddedFilemode=ignore fsck --full --no-dangling --no-progress >/dev/null 2>&1; then
    say "$name: FAILED git fsck"; ok=0; continue
  fi
  refs=$(git --git-dir="$repo" for-each-ref --format='%(refname)' refs/heads refs/tags | wc -l | tr -d ' ')
  say "$name: RECOVERED into $repo: $refs branches and tags, git fsck clean, HEAD $(git --git-dir="$repo" rev-parse --short HEAD 2>/dev/null || echo none)"
done
[ "$ok" = 1 ] || fail "RECOVERY INCOMPLETE (see above)"
say "RECOVERY DONE: every repository is back from Autonomi alone, in $DEST"
