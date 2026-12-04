#!/usr/bin/env bash
# One antforge instance on this machine: a pinned Gitea (accounts, repositories,
# issues, pull requests, releases, search, the web UI, Git over HTTP and SSH), the
# archiver (every push and release attachment stored on Autonomi) and, unless it
# stores on Autonomi mainnet, a local Autonomi devnet. ./run.sh drives it; this is
# the operator's tool underneath.
#
#   scripts/forge.sh setup            fetch and verify Gitea, build, create the instance
#   scripts/forge.sh start [--new-network | --new-network-if-needed]
#                                     start the devnet, Gitea and the archiver (setup first if needed;
#                                     ./run.sh uses --new-network-if-needed: a devnet that stopped is
#                                     replaced, and every repository archived again)
#   scripts/forge.sh stop [--all]     stop Gitea and the archiver (--all: the devnet too, and with it
#                                     the local network's data: see start --new-network)
#   scripts/forge.sh status           health, addresses, archive state
#   scripts/forge.sh install-hooks    (re)install the archive hooks into every repository
#   scripts/forge.sh prove-restore --yes   destroy every local copy of the history, rebuild from Autonomi, verify
#   scripts/forge.sh restore          rebuild every repository Gitea is missing from Autonomi (instance stopped)
#   scripts/forge.sh reset --yes      stop everything, move the instance to the Trash, set up again
#   scripts/forge.sh test             the Gitea suites, each on a fresh instance of its own
#   scripts/forge.sh env              print the instance's addresses and secret file paths
#   scripts/forge.sh gitea ARGS...    run the instance's Gitea command line (its app.ini and work path),
#                                     e.g. gitea dump, gitea admin user change-password
#
# Environment (read at setup, remembered in $AF_HOME/forge.env):
#   AF_HOME            instance directory (default: .local/forge, git-ignored)
#   AF_GITEA_PORT      Gitea web/API port (default 3300)
#   AF_SSH_PORT        Gitea SSH port (default 3322)
#   AF_ARCHIVER_PORT   archiver port (default 3380)
#   AF_DEVNET_NODES    devnet size (default 25)
#   AF_ADMIN_USER      bootstrap admin login (default forge-admin)
#   AF_REGISTRATION    open | closed (default closed: the admin creates accounts)
#   AF_TEST_HOOKS=1    test suites only: lets them empty the archiver's caches
#                      (POST /api/debug/evict-caches)
#   AF_PULL_BATCH_SECS a change of pull-request heads alone is archived at most this
#                      often (default 3600; a push takes them at once); read at start
#   AF_NETWORK         devnet (default: a local Autonomi devnet paid with test tokens) or
#                      mainnet: Autonomi's public network, paid with real tokens from the
#                      operator's own wallet (docs/MAINNET.md; ./run.sh --mainnet sets
#                      these). With mainnet:
#   AF_WALLET_KEY_FILE      the wallet's private key, in a file only its owner can read
#   AF_SPEND_MIN_TOKENS_ATTO, AF_SPEND_MIN_GAS_WEI
#                      the floors: the archiver pays nothing while the wallet holds that
#                      many tokens or that much gas or less (required with mainnet,
#                      optional on the devnet)
#   AF_WALLET_ADDRESS  with mainnet: the wallet the key file must hold (its public address)
#   AF_SPEND_MAX_TOKENS_ATTO, AF_SPEND_MAX_GAS_WEI
#                      optional ceilings: nothing is paid while the wallet holds more
#   AF_SPEND_LEASE_FILE, AF_SPEND_LEASE_SECS
#                      optional: nothing is paid unless that file was touched within
#                      that many seconds (whatever keeps touching it keeps payments on)
# Everything listens on 127.0.0.1 only. This script deletes nothing of an
# instance: reset moves it to the Trash. (The archiver removes only its own
# partial downloads, keeping the latest set; the suites `test` runs remove
# their own test instances after a passing run.)
set +x
set -euo pipefail
SCRIPTS=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$SCRIPTS/.." && pwd)
# A wallet key given where its file's path or the wallet's address belongs
# is refused unechoed, before anything can print it.
if printf '%s' "${AF_WALLET_KEY_FILE:-}" | grep -Eq '[0-9a-fA-F]{64}'; then
  printf 'ERROR: AF_WALLET_KEY_FILE looks like a private key (not printed): give the path of a file holding it. It is now in your shell, so treat that wallet as exposed\n' >&2
  exit 1
fi
if printf '%s' "${AF_WALLET_ADDRESS:-}" | grep -Eq '[0-9a-fA-F]{64}'; then
  printf 'ERROR: AF_WALLET_ADDRESS looks like a private key (not printed): give the wallet'"'"'s public address. It is now in your shell, so treat that wallet as exposed\n' >&2
  exit 1
fi
AF_HOME=${AF_HOME:-$ROOT/.local/forge}
case "$AF_HOME" in /*) ;; *) AF_HOME=$PWD/$AF_HOME ;; esac
# One spelling of the instance's place: no trailing slash.
while [ "${#AF_HOME}" -gt 1 ] && [ "${AF_HOME%/}" != "$AF_HOME" ]; do AF_HOME=${AF_HOME%/}; done
export POC_STATE_DIR=$AF_HOME/autonomi
# shellcheck source=lib.sh
. "$SCRIPTS/lib.sh"

G=$AF_HOME/gitea
SECRETS=$AF_HOME/secrets
RUN=$AF_HOME/run
LOGS=$AF_HOME/logs
ENV_FILE=$AF_HOME/forge.env

# --------------------------------------------------------------------- helpers

shq() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }
random_hex() { od -An -tx1 -N"$1" /dev/urandom | /usr/bin/tr -d ' \n'; }
sha256_of() {
  if command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1" | cut -d' ' -f1
  else sha256sum "$1" | cut -d' ' -f1; fi
}
write_secret() { # FILE VALUE
  ( umask 077; printf '%s\n' "$2" > "$1.tmp" ) && mv "$1.tmp" "$1"
}

platform() {
  local os arch
  case "$(uname -s)" in Darwin) os=darwin;; Linux) os=linux;; *) die "unsupported OS $(uname -s)";; esac
  case "$(uname -m)" in arm64|aarch64) arch=arm64;; x86_64|amd64) arch=amd64;; *) die "unsupported CPU $(uname -m)";; esac
  printf '%s-%s' "$os" "$arch"
}

lock_value() { # KEY [PLATFORM]
  local key=$1 plat=${2:-}
  if [ -z "$plat" ]; then
    grep -E "^$key " "$SCRIPTS/gitea.lock" | head -1 | cut -d' ' -f2
  else
    grep -E "^$key $plat " "$SCRIPTS/gitea.lock" | head -1 | cut -d' ' -f3
  fi
}

load_env() {
  [ -f "$ENV_FILE" ] || return 0
  # The network, the wallet and the floors are the instance's own, recorded
  # at setup: a value in the environment that differs is refused, never
  # applied or ignored silently. An instance recorded before AF_NETWORK
  # existed is on the devnet.
  local env_net=${AF_NETWORK:-} env_key=${AF_WALLET_KEY_FILE:-} env_addr=${AF_WALLET_ADDRESS:-}
  local env_min_t=${AF_SPEND_MIN_TOKENS_ATTO:-} env_min_g=${AF_SPEND_MIN_GAS_WEI:-}
  local env_max_t=${AF_SPEND_MAX_TOKENS_ATTO:-} env_max_g=${AF_SPEND_MAX_GAS_WEI:-}
  local env_lease=${AF_SPEND_LEASE_FILE:-} env_lease_s=${AF_SPEND_LEASE_SECS:-}
  AF_NETWORK=devnet AF_WALLET_KEY_FILE='' AF_WALLET_ADDRESS='' AF_SPEND_MIN_TOKENS_ATTO='' AF_SPEND_MIN_GAS_WEI=''
  AF_SPEND_MAX_TOKENS_ATTO='' AF_SPEND_MAX_GAS_WEI='' AF_SPEND_LEASE_FILE='' AF_SPEND_LEASE_SECS=''
  # shellcheck disable=SC1090
  . "$ENV_FILE"
  recorded_only AF_NETWORK "$env_net" "$AF_NETWORK"
  recorded_only AF_WALLET_KEY_FILE "$env_key" "$AF_WALLET_KEY_FILE"
  recorded_only AF_WALLET_ADDRESS "$env_addr" "$AF_WALLET_ADDRESS"
  recorded_only AF_SPEND_MIN_TOKENS_ATTO "$env_min_t" "$AF_SPEND_MIN_TOKENS_ATTO"
  recorded_only AF_SPEND_MIN_GAS_WEI "$env_min_g" "$AF_SPEND_MIN_GAS_WEI"
  recorded_only AF_SPEND_MAX_TOKENS_ATTO "$env_max_t" "$AF_SPEND_MAX_TOKENS_ATTO"
  recorded_only AF_SPEND_MAX_GAS_WEI "$env_max_g" "$AF_SPEND_MAX_GAS_WEI"
  recorded_only AF_SPEND_LEASE_FILE "$env_lease" "$AF_SPEND_LEASE_FILE"
  recorded_only AF_SPEND_LEASE_SECS "$env_lease_s" "$AF_SPEND_LEASE_SECS"
}

# NAME ENVIRONMENT RECORDED: refuse an environment value that differs from
# the instance's recorded one.
recorded_only() {
  local given=$2 recorded=${3:-(none)}
  # Never echo a value that looks like a key.
  ! printf '%s' "$given" | grep -Eq '[0-9a-fA-F]{64}' || given="(a value that looks like a key, not printed)"
  ! printf '%s' "$recorded" | grep -Eq '[0-9a-fA-F]{64}' || recorded="(a value that looks like a key, not printed)"
  [ -z "$2" ] || [ "$2" = "$3" ] || die "$1=$given differs from this instance's recorded $recorded ($ENV_FILE): an instance keeps the network, wallet and floors it was set up with. To change the floors, edit $ENV_FILE while the instance is stopped (docs/MAINNET.md); for another network or wallet, set up a new instance (another AF_HOME)"
}

save_env() {
  ( umask 077
    {
      echo "# Written by scripts/forge.sh setup; read by start/stop/status."
      echo "AF_GITEA_PORT=$AF_GITEA_PORT"
      echo "AF_SSH_PORT=$AF_SSH_PORT"
      echo "AF_ARCHIVER_PORT=$AF_ARCHIVER_PORT"
      echo "AF_DEVNET_NODES=$AF_DEVNET_NODES"
      echo "AF_ADMIN_USER=$AF_ADMIN_USER"
      echo "AF_INSTANCE=$AF_INSTANCE"
      echo "AF_GITEA_VERSION=$AF_GITEA_VERSION"
      echo "AF_NETWORK=$AF_NETWORK"
      [ "$AF_NETWORK" = mainnet ] && echo "AF_WALLET_KEY_FILE=$(shq "$AF_WALLET_KEY_FILE")"
      [ -z "$AF_WALLET_ADDRESS" ] || echo "AF_WALLET_ADDRESS=$AF_WALLET_ADDRESS"
      if [ -n "$AF_SPEND_MIN_TOKENS_ATTO$AF_SPEND_MIN_GAS_WEI" ]; then
        echo "AF_SPEND_MIN_TOKENS_ATTO=$AF_SPEND_MIN_TOKENS_ATTO"
        echo "AF_SPEND_MIN_GAS_WEI=$AF_SPEND_MIN_GAS_WEI"
      fi
      if [ -n "$AF_SPEND_MAX_TOKENS_ATTO$AF_SPEND_MAX_GAS_WEI" ]; then
        echo "AF_SPEND_MAX_TOKENS_ATTO=$AF_SPEND_MAX_TOKENS_ATTO"
        echo "AF_SPEND_MAX_GAS_WEI=$AF_SPEND_MAX_GAS_WEI"
      fi
      if [ -n "$AF_SPEND_LEASE_FILE$AF_SPEND_LEASE_SECS" ]; then
        echo "AF_SPEND_LEASE_FILE=$(shq "$AF_SPEND_LEASE_FILE")"
        echo "AF_SPEND_LEASE_SECS=$AF_SPEND_LEASE_SECS"
      fi
    } > "$ENV_FILE.tmp" ) && mv "$ENV_FILE.tmp" "$ENV_FILE"
}

defaults() {
  AF_GITEA_PORT=${AF_GITEA_PORT:-3300}
  AF_SSH_PORT=${AF_SSH_PORT:-3322}
  AF_ARCHIVER_PORT=${AF_ARCHIVER_PORT:-3380}
  AF_DEVNET_NODES=${AF_DEVNET_NODES:-25}
  AF_ADMIN_USER=${AF_ADMIN_USER:-forge-admin}
  AF_REGISTRATION=${AF_REGISTRATION:-closed}
  AF_GITEA_VERSION=$(lock_value version)
  AF_NETWORK=${AF_NETWORK:-devnet}
  case "$AF_NETWORK" in devnet|mainnet) ;; *) die "AF_NETWORK must be devnet or mainnet (got: $AF_NETWORK)" ;; esac
  AF_WALLET_KEY_FILE=${AF_WALLET_KEY_FILE:-}
  AF_SPEND_MIN_TOKENS_ATTO=${AF_SPEND_MIN_TOKENS_ATTO:-}
  AF_SPEND_MIN_GAS_WEI=${AF_SPEND_MIN_GAS_WEI:-}
  AF_WALLET_ADDRESS=${AF_WALLET_ADDRESS:-}
  AF_SPEND_MAX_TOKENS_ATTO=${AF_SPEND_MAX_TOKENS_ATTO:-}
  AF_SPEND_MAX_GAS_WEI=${AF_SPEND_MAX_GAS_WEI:-}
  AF_SPEND_LEASE_FILE=${AF_SPEND_LEASE_FILE:-}
  AF_SPEND_LEASE_SECS=${AF_SPEND_LEASE_SECS:-}
  GITEA_ORIGIN=http://127.0.0.1:$AF_GITEA_PORT
  ARCHIVER_ORIGIN=http://127.0.0.1:$AF_ARCHIVER_PORT
}

# curl for this machine's services: no ~/.curlrc and no proxy (the admin's
# password and tokens never leave loopback).
lcurl() { curl -q --noproxy '*' "$@"; }

gitea_bin() { printf '%s/.local/tools/gitea-%s/gitea' "$ROOT" "$AF_GITEA_VERSION"; }

# The installed Gitea against scripts/gitea.lock: refused on mismatch. Run by
# setup, and every time Gitea is started or hooks are installed.
check_gitea() {
  local want bin got
  want=$(lock_value sha256 "$(platform)")
  [ -n "$want" ] || die "scripts/gitea.lock has no SHA-256 for $(platform)"
  bin=$(gitea_bin)
  [ -x "$bin" ] || die "Gitea $AF_GITEA_VERSION is not installed ($bin): run scripts/forge.sh setup"
  got=$(sha256_of "$bin")
  [ "$got" = "$want" ] || die "$bin does not match scripts/gitea.lock (got $got); move it away and run setup again"
}

# Fetch the pinned Gitea for this platform from dl.gitea.com and check it against
# scripts/gitea.lock (an installed one is checked, not fetched again).
fetch_gitea() {
  local plat want bin dir tmp got
  plat=$(platform)
  want=$(lock_value sha256 "$plat")
  [ -n "$want" ] || die "scripts/gitea.lock has no SHA-256 for $plat"
  bin=$(gitea_bin); dir=$(dirname "$bin")
  if [ -x "$bin" ]; then
    check_gitea
    return 0
  fi
  mkdir -p "$dir"
  tmp="$dir/gitea.download.$$"
  log "downloading Gitea $AF_GITEA_VERSION ($plat) from dl.gitea.com"
  curl -fsSL --proto '=https' --tlsv1.2 -m 600 -o "$tmp" \
    "https://dl.gitea.com/gitea/$AF_GITEA_VERSION/gitea-$AF_GITEA_VERSION-$plat" \
    || { retire "$tmp"; die "the Gitea download failed"; }
  got=$(sha256_of "$tmp")
  if [ "$got" != "$want" ]; then
    retire "$tmp"
    die "the downloaded Gitea does not match scripts/gitea.lock (got $got, want $want)"
  fi
  chmod 755 "$tmp" && mv "$tmp" "$bin"
  log "Gitea $AF_GITEA_VERSION verified ($want)"
}

# Gitea keeps its own Git configuration (under its work path): never the
# caller's, which GIT_CONFIG_GLOBAL or GIT_CONFIG_SYSTEM would hand it.
gitea_env() { env -u GIT_CONFIG_GLOBAL -u GIT_CONFIG_SYSTEM -u GIT_CONFIG_NOSYSTEM "$@"; }
gitea() { gitea_env "$(gitea_bin)" --config "$G/custom/conf/app.ini" --work-path "$G" "$@"; }

# The forge-server binary the hooks run: a copy, so a rebuild never swaps it
# under a running push.
install_binary() { # [PROGRAM...] (default: both)
  ensure_release_build || die "the build failed (see above)"
  mkdir -p "$AF_HOME/bin"
  local b
  for b in ${*:-forge-server forge-cli}; do
    cp "$POC_BIN/$b" "$AF_HOME/bin/$b.new"
    chmod 755 "$AF_HOME/bin/$b.new"
    mv "$AF_HOME/bin/$b.new" "$AF_HOME/bin/$b"
  done
}

write_app_ini() {
  local secret_key internal_token jwt_secret reg
  secret_key=$("$(gitea_bin)" generate secret SECRET_KEY)
  internal_token=$("$(gitea_bin)" generate secret INTERNAL_TOKEN)
  jwt_secret=$("$(gitea_bin)" generate secret JWT_SECRET)
  case "$AF_REGISTRATION" in open) reg=false;; closed) reg=true;; *) die "AF_REGISTRATION must be open or closed";; esac
  mkdir -p "$G/custom/conf" "$G/data" "$G/log"
  ( umask 077; cat > "$G/custom/conf/app.ini.tmp" <<EOF
; Written by scripts/forge.sh setup. Local instance: everything on 127.0.0.1.
APP_NAME = antforge
RUN_MODE = prod
RUN_USER = $(id -un)
WORK_PATH = $G

[server]
PROTOCOL = http
HTTP_ADDR = 127.0.0.1
HTTP_PORT = $AF_GITEA_PORT
DOMAIN = 127.0.0.1
ROOT_URL = http://127.0.0.1:$AF_GITEA_PORT/
START_SSH_SERVER = true
SSH_DOMAIN = 127.0.0.1
SSH_LISTEN_HOST = 127.0.0.1
SSH_PORT = $AF_SSH_PORT
SSH_LISTEN_PORT = $AF_SSH_PORT
; Clone addresses read ssh://git@..., whoever runs the instance.
BUILTIN_SSH_SERVER_USER = git
OFFLINE_MODE = true
LFS_START_SERVER = false
LANDING_PAGE = explore
ENABLE_PPROF = false

[database]
DB_TYPE = sqlite3
PATH = $G/data/gitea.db
SQLITE_JOURNAL_MODE = WAL

[repository]
ROOT = $G/data/repos
DEFAULT_BRANCH = main
DEFAULT_PRIVATE = last
ENABLE_PUSH_CREATE_USER = false
ENABLE_PUSH_CREATE_ORG = false
; Wikis are separate Git repositories the archive does not store; packages and
; Actions are not part of this forge.
DISABLED_REPO_UNITS = repo.wiki,repo.ext_wiki,repo.packages,repo.actions
; Imports are pushes: a push is measured and admitted (paid, within the
; archive's limits) before it is accepted, a migration is not.
DISABLE_MIGRATIONS = true

[repository.upload]
FILE_MAX_SIZE = 16
MAX_FILES = 10

[attachment]
ENABLED = true
MAX_SIZE = 64
MAX_FILES = 5
; Issue and comment attachments are not archived on Autonomi, so none are
; accepted (no file type matches this one); release attachments are archived.
ALLOWED_TYPES = application/x-autonomi-forge-not-archived

[repository.release]
ALLOWED_TYPES = */*

[security]
INSTALL_LOCK = true
SECRET_KEY = $secret_key
INTERNAL_TOKEN = $internal_token
MIN_PASSWORD_LENGTH = 12
PASSWORD_COMPLEXITY = lower,upper,digit
PASSWORD_CHECK_PWN = false
LOGIN_REMEMBER_DAYS = 7
DISABLE_GIT_HOOKS = true
DISABLE_WEBHOOKS = false
; Outgoing requests (webhooks, imports): public hosts only, never this
; machine's or the local network's services (the archiver, the devnet's nodes
; and chain). No ALLOWED_HOST_LIST: nothing non-public is allowed.
EGRESS_MODE = lax
SUCCESSFUL_TOKENS_CACHE_SIZE = 20

[oauth2]
ENABLED = true
JWT_SECRET = $jwt_secret
ACCESS_TOKEN_EXPIRATION_TIME = 3600
REFRESH_TOKEN_EXPIRATION_TIME = 168

[service]
DISABLE_REGISTRATION = $reg
REQUIRE_SIGNIN_VIEW = false
DEFAULT_KEEP_EMAIL_PRIVATE = true
REGISTER_EMAIL_CONFIRM = false
ENABLE_NOTIFY_MAIL = false
ENABLE_CAPTCHA = false
; Every account, a user's or an organization's, gets a sponsored budget:
; only the admin creates organizations (and so new budgets).
DEFAULT_ALLOW_CREATE_ORGANIZATION = false

[admin]
DISABLE_REGULAR_ORG_CREATION = true

[session]
PROVIDER = db
COOKIE_NAME = af_gitea_session
; Plain HTTP on loopback: a deployment behind HTTPS must set COOKIE_SECURE = true.
COOKIE_SECURE = false
SAME_SITE = lax
SESSION_LIFE_TIME = 86400

[webhook]
DELIVER_TIMEOUT = 5
SKIP_TLS_VERIFY = false

[mirror]
; Pull mirrors update refs without push hooks; push mirrors copy elsewhere.
ENABLED = false

[packages]
ENABLED = false

[actions]
ENABLED = false

[indexer]
ISSUE_INDEXER_TYPE = bleve
REPO_INDEXER_ENABLED = true
REPO_INDEXER_PATH = indexers/repos.bleve

[mailer]
ENABLED = false

[openid]
ENABLE_OPENID_SIGNIN = false
ENABLE_OPENID_SIGNUP = false

[cors]
ENABLED = false

[other]
SHOW_FOOTER_VERSION = false
SHOW_FOOTER_TEMPLATE_LOAD_TIME = false

[log]
MODE = file
LEVEL = info
ROOT_PATH = $G/log

[git]
HOME_PATH = $G/data/home

[git.config]
; Every repository Gitea creates (new, import, fork) gets the archive's hooks.
init.templateDir = $G/git-template
; A push's pack is received whole before admission measures it: never more
; than 1 GiB of it (the disk is not the archive's limit).
receive.maxInputSize = 1073741824
EOF
  ) && mv "$G/custom/conf/app.ini.tmp" "$G/custom/conf/app.ini"
}

write_hooks() {
  local bin cfg t
  bin=$AF_HOME/bin/forge-server
  cfg=$AF_HOME/hook.json
  ( umask 077
    printf '{"archiver": "%s", "secret_file": "%s", "repo_root": "%s"}\n' \
      "$ARCHIVER_ORIGIN" "$SECRETS/hook-secret" "$G/data/repos" > "$cfg.tmp" ) && mv "$cfg.tmp" "$cfg"
  t=$G/git-template/hooks
  mkdir -p "$t/pre-receive.d" "$t/post-receive.d"
  printf '#!/bin/sh\n# Autonomi forge: ref policy and push admission (scripts/forge.sh).\nexec %s hook pre-receive --config %s\n' \
    "$(shq "$bin")" "$(shq "$cfg")" | put_hook "$t/pre-receive.d/zz-autonomi-forge"
  printf '#!/bin/sh\n# Autonomi forge: settle the push and archive it now (scripts/forge.sh).\nexec %s hook post-receive --config %s\n' \
    "$(shq "$bin")" "$(shq "$cfg")" | put_hook "$t/post-receive.d/zz-autonomi-forge"
  printf '#!/bin/sh\n# Autonomi forge: keep history a ref update drops (scripts/forge.sh).\nexec %s hook reference-transaction --config %s "$1"\n' \
    "$(shq "$bin")" "$(shq "$cfg")" | put_hook "$t/reference-transaction"
}

# put_hook DEST: write stdin to DEST as an executable hook, atomically (a
# push running meanwhile runs the old hook or the new one, never a partly
# written file, which the shell would run as an empty script).
put_hook() {
  local tmp="$1.tmp.$$"
  cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1"
}

# What the custom templates hold now (Gitea reads them when it starts).
templates_digest() {
  local f
  for f in "$G/custom/templates/custom/"*.tmpl; do
    [ -f "$f" ] || continue
    printf '%s\n' "$f" && cat "$f"
  done | { if command -v shasum >/dev/null 2>&1; then shasum -a 256; else sha256sum; fi; } | cut -d' ' -f1
}

# Links from Gitea's pages to the archive: a navbar entry and, on every
# repository, an "Archive" tab (Gitea's custom templates). Sets
# TEMPLATES_CHANGED=1 when they differ from what was there.
TEMPLATES_CHANGED=0
write_templates() {
  local t=$G/custom/templates/custom before
  mkdir -p "$t"
  before=$(templates_digest)
  printf '<a class="item" href="%s/" title="Every push is stored on Autonomi: verify and browse it there">Autonomi archive</a>\n' "$ARCHIVER_ORIGIN" > "$t/extra_links.tmpl"
  printf '{{if .Repository}}<a class="item" href="%s/#/{{.Repository.OwnerName}}/{{.Repository.Name}}" title="This repository as stored on Autonomi">Archive</a>{{end}}\n' "$ARCHIVER_ORIGIN" > "$t/extra_tabs.tmpl"
  # Warnings where the action is taken, in Gitea's own pages:
  # - a private repository's settings, when it has forks: Gitea gives forks
  #   their parent's visibility, so making it public makes its private forks
  #   (and what their owners pushed there) public too;
  # - a comparison from a fork: such a pull request is refused (its commits
  #   would come without a push the archive measured), and Gitea shows that
  #   only as an error: its "New Pull Request" control is hidden there.
  cat > "$t/body_inner_pre.tmpl" <<'TMPL'
{{if and .Repository .PageIsSettingsOptions .Repository.IsPrivate (gt .Repository.NumForks 0)}}<div class="ui container" id="af-forks-warning"><div class="ui warning message">Before you use <em>Danger Zone &rarr; Make Public</em> below: this private repository has {{.Repository.NumForks}} fork(s), and Gitea gives forks their parent's visibility. Making this repository public makes its private forks public too, with every branch their owners pushed to them (Gitea's own dialog does not say so). Ask their owners first, or have them delete their forks.</div></div>{{end}}
{{if and .PageIsComparePull .HeadRepo .Repository (ne .HeadRepo.ID .Repository.ID)}}<style id="af-fork-pull-hide">.pullrequest-form-toggle, .pullrequest-form { display: none !important; }</style><div class="ui container" id="af-fork-pull-warning"><div class="ui warning message">A pull request from a fork cannot be created on this forge: its commits would enter the repository without a push the Autonomi archive measured, so Gitea refuses it with an error. With write access to {{.Repository.FullName}}, push the branch there and open the pull request from it; without it, send the maintainers a patch (<code>git format-patch</code>, applied with <code>git am</code>).</div></div>{{end}}
TMPL
  [ "$before" = "$(templates_digest)" ] || TEMPLATES_CHANGED=1
}

# Copy the template hooks into every repository (Gitea writes its own hooks at
# creation and on `gitea admin regenerate hooks`; ours are added next to them).
# The repositories whose Gitea hooks are missing (Gitea's delegate hooks run
# ours: without them, a push would skip Gitea's checks and the archive's).
gitea_hooks_missing() {
  local d
  for d in "$G"/data/repos/*/*.git "$G"/data/repos/*/.*.git; do
    [ -d "$d" ] || continue
    case "$d" in *.wiki.git) continue;; esac
    { [ -x "$d/hooks/pre-receive" ] && [ -x "$d/hooks/post-receive" ]; } || printf '%s\n' "$d"
  done
}

install_hooks() {
  local t=$G/git-template/hooks n=0 d missing
  [ -d "$G/data/repos" ] || return 0
  check_gitea
  # A repository put back by hand (or by an interrupted restore) has none:
  # Gitea writes them again; if it cannot, nothing starts.
  if [ -n "$(gitea_hooks_missing)" ]; then
    log "some repositories have no Gitea hooks: rewriting them (gitea admin regenerate hooks)"
    gitea admin regenerate hooks >> "$LOGS/setup.log" 2>&1 || die "gitea admin regenerate hooks failed (see $LOGS/setup.log)"
    missing=$(gitea_hooks_missing)
    [ -z "$missing" ] || die "these repositories still have no Gitea hooks, so pushes to them would skip every check: $(printf '%s' "$missing" | tr '\n' ' ')"
  fi
  for d in "$G"/data/repos/*/*.git "$G"/data/repos/*/.*.git; do
    [ -d "$d/hooks" ] || continue
    case "$d" in *.wiki.git) continue;; esac
    mkdir -p "$d/hooks/pre-receive.d" "$d/hooks/post-receive.d"
    put_hook "$d/hooks/pre-receive.d/zz-autonomi-forge" < "$t/pre-receive.d/zz-autonomi-forge"
    put_hook "$d/hooks/post-receive.d/zz-autonomi-forge" < "$t/post-receive.d/zz-autonomi-forge"
    put_hook "$d/hooks/reference-transaction" < "$t/reference-transaction"
    n=$((n + 1))
  done
  log "archive hooks installed in $n repositories"
}

# Git 2.39 or later: the archive's reference-transaction hook (retention, the
# ref limit, Gitea's own changes) runs only from Git 2.28 on, and the suites
# run 2.39.
git_new_enough() {
  local v major minor
  v=$(git --version 2>/dev/null | sed -n 's/^git version \([0-9][0-9]*\)\.\([0-9][0-9]*\).*/\1 \2/p')
  [ -n "$v" ] || return 1
  major=${v% *}; minor=${v#* }
  [ "$major" -gt 2 ] || { [ "$major" -eq 2 ] && [ "$minor" -ge 39 ]; }
}

is_set_up() { [ -f "$G/custom/conf/app.ini" ] && [ -f "$SECRETS/service-token" ] && [ -f "$ENV_FILE" ]; }

# Where Gitea's directory was when app.ini was written, if it has moved since
# (the checkout renamed or moved, or AF_HOME changed): app.ini, the hooks and
# Gitea's own hooks in every repository hold absolute paths.
moved_from() {
  local p
  p=$(sed -n 's/^WORK_PATH = //p' "$G/custom/conf/app.ini" 2>/dev/null | head -1)
  [ -n "$p" ] && [ "$p" != "$G" ] || return 1
  # The same place spelled another way (through a symlink) is no move.
  if [ -d "$p" ] && [ "$(cd "$p" && pwd -P)" = "$(cd "$G" && pwd -P)" ]; then
    return 1
  fi
  printf '%s\n' "$p"
}

# After a move: refuse while processes started at the old place still run
# (they use the old paths), then point app.ini at the new place (secrets
# kept) and rewrite Gitea's own hooks in every repository; start rewrites the
# archive's hooks. The devnet does not survive the move (it was stopped): the
# next start is on a new network (start --new-network).
relocate_if_moved() {
  local old ini=$G/custom/conf/app.ini line
  old=$(moved_from) || return 0
  if gitea_running || archiver_running || pid_is_ours "$POC_STATE_DIR/devnet/pid" "forge-devnet start"; then
    die "this instance moved from $old to $G, and processes started there still run: run scripts/forge.sh stop --all first"
  fi
  log "this instance moved from $old: updating the paths in its configuration"
  ( umask 077
    while IFS= read -r line || [ -n "$line" ]; do
      case "$line" in
        *"$old"*) printf '%s%s%s\n' "${line%%"$old"*}" "$G" "${line#*"$old"}" ;;
        *) printf '%s\n' "$line" ;;
      esac
    done < "$ini" > "$ini.tmp" ) && mv "$ini.tmp" "$ini" || die "cannot rewrite $ini"
  [ -z "$(moved_from)" ] || die "$ini still names $old"
  gitea admin regenerate hooks >> "$LOGS/setup.log" 2>&1 \
    || die "rewriting Gitea's repository hooks failed (see $LOGS/setup.log)"
}

# An instance set up before the project was renamed shows its former name,
# Gittonomi, in Gitea's page titles. That one line of app.ini is rewritten
# while Gitea is stopped (it reads app.ini when it starts; one running now
# takes the new name at its next start); nothing else in app.ini changes.
rename_app_if_old() {
  local ini=$G/custom/conf/app.ini line
  [ -f "$ini" ] && grep -qx 'APP_NAME = Gittonomi' "$ini" || return 0
  ! gitea_running || return 0
  log "the forge is now called antforge: renaming it in Gitea's settings"
  ( umask 077
    while IFS= read -r line || [ -n "$line" ]; do
      if [ "$line" = 'APP_NAME = Gittonomi' ]; then printf 'APP_NAME = antforge\n'
      else printf '%s\n' "$line"; fi
    done < "$ini" > "$ini.tmp" ) && mv "$ini.tmp" "$ini" || die "cannot rewrite $ini"
}

# ----------------------------------------------------------------- subcommands

# Mainnet only: the wallet key file and the spending floors. The archiver
# checks the key itself (owner-only file, one key) before it writes anything.
mainnet_settings() {
  [ -n "$AF_WALLET_KEY_FILE" ] || die "AF_NETWORK=mainnet needs AF_WALLET_KEY_FILE (docs/MAINNET.md; ./run.sh --mainnet sets it)"
  case "$AF_WALLET_KEY_FILE" in /*) ;; *) AF_WALLET_KEY_FILE=$PWD/$AF_WALLET_KEY_FILE ;; esac
  # The same rules as the mainnet scripts' (the archiver checks again), and
  # its path with no link in it, which is what the instance records.
  key_file_check "$AF_WALLET_KEY_FILE"
  AF_WALLET_KEY_FILE=$KEY_FILE_REAL
  case "$AF_WALLET_ADDRESS" in
    0x*) [ "${#AF_WALLET_ADDRESS}" = 42 ] && ! printf '%s' "${AF_WALLET_ADDRESS#0x}" | grep -q '[^0-9a-fA-F]' \
      || die "AF_WALLET_ADDRESS must be a wallet's public address (0x and 40 hex digits); what was given is not one, and is not printed" ;;
    '') ;;
    *) die "AF_WALLET_ADDRESS must be a wallet's public address (0x and 40 hex digits); what was given is not one, and is not printed" ;;
  esac
  [ -n "$AF_WALLET_ADDRESS" ] || die "AF_NETWORK=mainnet needs AF_WALLET_ADDRESS: the public address of the wallet the key file holds, the only one it may pay from (docs/MAINNET.md; ./run.sh --mainnet sets it)"
  spend_floors_valid || die "AF_NETWORK=mainnet needs AF_SPEND_MIN_TOKENS_ATTO and AF_SPEND_MIN_GAS_WEI, whole numbers: the balances at which new payments stop (docs/MAINNET.md)"
}

# Both spending floors set, as whole numbers.
spend_floors_valid() {
  local v
  for v in "$AF_SPEND_MIN_TOKENS_ATTO" "$AF_SPEND_MIN_GAS_WEI"; do
    case "$v" in ''|*[!0-9]*) return 1 ;; esac
  done
}

cmd_setup() {
  load_env
  defaults
  command -v git >/dev/null || die "git is required"
  git_new_enough || die "Git 2.39 or later is required (found: $(git --version)); the archive's reference-transaction hook needs it"
  command -v curl >/dev/null || die "curl is required"
  command -v node >/dev/null || die "node is required (build tooling)"
  if [ "$AF_NETWORK" = mainnet ]; then
    mainnet_settings
  else
    command -v anvil >/dev/null || die "anvil is required, the local test chain the devnet pays with (install Foundry: https://getfoundry.sh)"
  fi
  fetch_gitea
  if is_set_up; then
    # The pinned Gitea version may have moved (an upgrade): record it.
    save_env
    log "already set up in $AF_HOME"
    return 0
  fi
  if [ -e "$G/custom/conf/app.ini" ]; then
    [ "$AF_NETWORK" = devnet ] && die "$AF_HOME holds a half-made instance; run: scripts/forge.sh reset --yes"
    die "$AF_HOME holds a half-made instance (nothing was paid from it): stop it (AF_HOME='$AF_HOME' scripts/forge.sh stop --all), move it aside (mv '$AF_HOME' '$AF_HOME.half-made-$(date +%Y%m%d-%H%M%S)'), then set up again"
  fi
  # Everything the instance writes is private to this user (logs included).
  umask 077
  mkdir -p "$AF_HOME" "$SECRETS" "$RUN" "$LOGS" && chmod 700 "$AF_HOME" "$SECRETS" "$LOGS"
  AF_INSTANCE=gitea-$(random_hex 8)
  install_binary
  write_secret "$SECRETS/hook-secret" "$(random_hex 32)"
  write_app_ini
  write_hooks
  save_env
  log "creating the Gitea database"
  gitea migrate > "$LOGS/setup.log" 2>&1 || die "gitea migrate failed (see $LOGS/setup.log)"
  local out pw token
  out=$(gitea admin user create --admin --username "$AF_ADMIN_USER" --email "$AF_ADMIN_USER@localhost.invalid" \
    --random-password --random-password-length 24 --must-change-password=false 2>>"$LOGS/setup.log") \
    || die "creating the admin failed (see $LOGS/setup.log)"
  pw=$(printf '%s\n' "$out" | sed -n "s/^generated random password is '\(.*\)'$/\1/p")
  [ -n "$pw" ] || die "the admin's generated password was not reported"
  write_secret "$SECRETS/admin-password" "$pw"
  # The archiver's service account: a site admin (it reads every repository to
  # archive it), with a scoped token and a password nobody keeps.
  # Gitea prints the generated password on standard output: never kept.
  gitea admin user create --admin --username archiver --email archiver@localhost.invalid \
    --random-password --random-password-length 32 --must-change-password=false >/dev/null 2>>"$LOGS/setup.log" \
    || die "creating the archiver's account failed (see $LOGS/setup.log)"
  token=$(gitea admin user generate-access-token --username archiver --token-name archiver-service \
    --scopes read:repository,write:repository,read:user,read:admin,read:organization --raw 2>>"$LOGS/setup.log" | tail -1)
  [ "${#token}" -ge 40 ] || die "the archiver's token was not created (see $LOGS/setup.log)"
  write_secret "$SECRETS/service-token" "$token"
  log "set up in $AF_HOME"
  log "admin: $AF_ADMIN_USER, password in $SECRETS/admin-password (change it after the first sign-in)"
}

gitea_running() { pid_is_ours "$RUN/gitea.pid" "gitea"; }
archiver_running() { pid_is_ours "$RUN/archiver.pid" "forge-server archiver"; }

start_gitea() {
  if gitea_running; then log "Gitea already running"; return 0; fi
  local pid i=0
  check_gitea
  # Its own process group (job control), stopped as a whole. Gitea puts the
  # Git processes it runs in groups of their own and ends them itself on
  # shutdown; stop then waits until none holds a repository file.
  set -m
  nohup env -u GIT_CONFIG_GLOBAL -u GIT_CONFIG_SYSTEM -u GIT_CONFIG_NOSYSTEM "$(gitea_bin)" web --config "$G/custom/conf/app.ini" --work-path "$G" > "$LOGS/gitea.out" 2>&1 &
  pid=$!
  set +m
  echo "$pid" > "$RUN/gitea.pid"
  sleep 0.2
  record_identity "$RUN/gitea.pid" "gitea web" || die "Gitea exited at once (see $LOGS/gitea.out)"
  while [ $i -lt 60 ]; do
    if lcurl -fsS -m 2 "$GITEA_ORIGIN/api/healthz" >/dev/null 2>&1; then
      log "Gitea ready: $GITEA_ORIGIN (SSH 127.0.0.1:$AF_SSH_PORT)"
      return 0
    fi
    pid_alive "$pid" || die "Gitea stopped while starting (see $LOGS/gitea.out and $G/log)"
    sleep 1; i=$((i + 1))
  done
  die "Gitea did not become healthy in 60 s (see $LOGS/gitea.out)"
}

# The archive UI signs in with Gitea (OAuth2, authorization code + PKCE):
# register it once as a confidential client whose only redirect is the
# archiver's callback (needs Gitea running; the admin's credentials).
ensure_oauth_app() {
  [ -s "$SECRETS/oauth-client.json" ] && return 0
  local body out cred
  body=$(printf '{"name":"Autonomi archive","redirect_uris":["%s/auth/callback"],"confidential_client":true,"skip_secondary_authorization":true}' "$ARCHIVER_ORIGIN")
  # The credentials reach curl on standard input (a config line), never on
  # its command line, which other local users can read.
  cred="$AF_ADMIN_USER:$(cat "$SECRETS/admin-password")"
  cred=${cred//\\/\\\\}
  cred=${cred//\"/\\\"}
  local code
  out=$(printf 'user = "%s"\n' "$cred" | lcurl -sS -m 20 -K - -H 'content-type: application/json' \
    -w '\n%{http_code}' -d "$body" "$GITEA_ORIGIN/api/v1/user/applications/oauth2") \
    || die "registering the archive UI with Gitea (OAuth2) failed: Gitea did not answer"
  code=${out##*$'\n'}; out=${out%$'\n'*}
  case "$code" in
    201) ;;
    401) die "Gitea refused $AF_ADMIN_USER's password from $SECRETS/admin-password, needed once to register the archive UI's sign-in (OAuth2). If the password was changed since setup, write the current one into that file (one line, mode 0600), then run scripts/forge.sh start again" ;;
    403) die "Gitea refused $AF_ADMIN_USER the registration of the archive UI's sign-in (OAuth2): HTTP 403 ($(printf '%s' "$out" | head -c 300)). If Gitea requires $AF_ADMIN_USER to change its password, sign in to Gitea and change it (then write it into $SECRETS/admin-password), or clear the requirement: scripts/forge.sh gitea admin user change-password --username $AF_ADMIN_USER --password '...' --must-change-password=false" ;;
    *) die "registering the archive UI with Gitea (OAuth2) failed: HTTP $code ($(printf '%s' "$out" | head -c 300))" ;;
  esac
  printf '%s' "$out" | node -e '
let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => {
  const v = JSON.parse(s);
  if (!v.client_id || !v.client_secret) process.exit(1);
  process.stdout.write(JSON.stringify({ client_id: v.client_id, client_secret: v.client_secret }) + "\n");
});' > "$SECRETS/oauth-client.json.tmp" || die "Gitea did not return an OAuth2 client"
  chmod 600 "$SECRETS/oauth-client.json.tmp" && mv "$SECRETS/oauth-client.json.tmp" "$SECRETS/oauth-client.json"
  log "archive UI registered with Gitea for sign-in (OAuth2)"
}

start_archiver() {
  if archiver_running; then log "archiver already running"; return 0; fi
  # The operator's token for operator endpoints (budgets): created once.
  [ -s "$SECRETS/operator-token" ] || write_secret "$SECRETS/operator-token" "$(random_hex 32)"
  local pid log=$LOGS/archiver.log announce=$RUN/recovery-root-announcement
  # A recovery root the archiver is about to create is announced once it is
  # ready, even if this start fails before that (the next one says it).
  [ -f "$AF_HOME/archiver/recovery-root.key" ] || printf 'pending\n' > "$announce"
  retire "$log"
  # The network it stores on: the local devnet, or (opt-in) mainnet with the
  # operator's wallet and its floors.
  local net=(--devnet-state-dir "$POC_STATE_DIR")
  if [ "$AF_NETWORK" = mainnet ]; then
    mainnet_settings
    net=(--mainnet --wallet-key-file "$AF_WALLET_KEY_FILE"
      --spend-min-tokens-atto "$AF_SPEND_MIN_TOKENS_ATTO" --spend-min-gas-wei "$AF_SPEND_MIN_GAS_WEI")
    [ -z "$AF_WALLET_ADDRESS" ] || net+=(--wallet-address "$AF_WALLET_ADDRESS")
  elif [ -n "$AF_SPEND_MIN_TOKENS_ATTO$AF_SPEND_MIN_GAS_WEI" ]; then
    spend_floors_valid || die "AF_SPEND_MIN_TOKENS_ATTO and AF_SPEND_MIN_GAS_WEI go together, as whole numbers"
    net+=(--spend-min-tokens-atto "$AF_SPEND_MIN_TOKENS_ATTO" --spend-min-gas-wei "$AF_SPEND_MIN_GAS_WEI")
  fi
  # The ceilings and the run's lease (the archiver checks them as numbers).
  [ -z "$AF_SPEND_MAX_TOKENS_ATTO$AF_SPEND_MAX_GAS_WEI" ] \
    || net+=(--spend-max-tokens-atto "$AF_SPEND_MAX_TOKENS_ATTO" --spend-max-gas-wei "$AF_SPEND_MAX_GAS_WEI")
  [ -z "$AF_SPEND_LEASE_FILE$AF_SPEND_LEASE_SECS" ] \
    || net+=(--spend-lease-file "$AF_SPEND_LEASE_FILE" --spend-lease-secs "$AF_SPEND_LEASE_SECS")
  set -m
  nohup "$AF_HOME/bin/forge-server" archiver \
    --state-dir "$AF_HOME/archiver" --port "$AF_ARCHIVER_PORT" --origin "$ARCHIVER_ORIGIN" \
    --forge-origin "$GITEA_ORIGIN" --forge-instance "$AF_INSTANCE" --service-user archiver \
    --service-token-file "$SECRETS/service-token" --hook-secret-file "$SECRETS/hook-secret" \
    "${net[@]}" \
    --oauth-client-file "$SECRETS/oauth-client.json" --operator-token-file "$SECRETS/operator-token" \
    ${AF_PULL_BATCH_SECS:+--pull-batch-secs "$AF_PULL_BATCH_SECS"} \
    ${AF_TEST_HOOKS:+--test-hooks} > "$log" 2>&1 &
  pid=$!
  set +m
  echo "$pid" > "$RUN/archiver.pid"
  sleep 0.2
  record_identity "$RUN/archiver.pid" "forge-server archiver" || die "the archiver exited at once (see $log)"
  local i=0
  # Mainnet: connecting to the public network takes longer than the devnet
  # (it sends nothing).
  local wait_secs=180
  [ "$AF_NETWORK" = mainnet ] && wait_secs=600
  while [ $i -lt $wait_secs ]; do
    if grep -q "ARCHIVER_READY" "$log" 2>/dev/null; then
      log "archiver ready: $ARCHIVER_ORIGIN"
      if [ "$(cat "$announce" 2>/dev/null)" = pending ] && [ -f "$AF_HOME/archiver/recovery-root.key" ]; then
        log "BACK UP: a new recovery root was created, $AF_HOME/archiver/recovery-root.key; copy it off this machine with archiver/archive-key.hex and archiver/recovery/ (docs/OPERATIONS.md, Backups)"
        printf 'announced\n' > "$announce"
      fi
      return 0
    fi
    if ! pid_alive "$pid"; then
      # Its own reason, here rather than only in the log (the next start
      # renames the log).
      log "the archiver's last words:"
      grep -v '^[[:space:]]*$' "$log" 2>/dev/null | tail -5 | sed -e $'s/\033\\[[0-9;]*m//g' -e 's/^/    /' >&2 || true
      die "the archiver stopped while starting (its log: $log)"
    fi
    sleep 1; i=$((i + 1))
  done
  die "the archiver was not ready in $wait_secs s (see $log)"
}

# Stop a service and its whole process group (it was started as the group's
# leader); the stop fails if any of the group is left.
stop_one() { # NAME PIDFILE EXPECTED
  local pid id members
  pid_is_ours "$2" "$3" || { log "$1 not running"; return 0; }
  pid=$(read_pid "$2"); id=$(cat "$2.identity")
  members="$2.members"
  record_members "$pid" "$members"
  if [ "$(ps -o pgid= -p "$pid" 2>/dev/null | /usr/bin/tr -d ' ')" = "$pid" ]; then
    stop_group "$pid" 30 "$pid" "$id" "$members" || die "$1 (process group $pid) did not stop"
  else
    terminate_identity "$pid" "$id" 30 || die "$1 (pid $pid) did not stop"
  fi
  retire "$2"; retire "$2.identity"; retire "$members"
  log "$1 stopped"
}

# How many archives hold a version (the archiver's database, read-only).
# Fails, printing nothing, when that cannot be read: the caller must not take
# a failure for "none".
archived_count() {
  local n
  [ -f "$AF_HOME/archiver/archive.db" ] || { echo 0; return 0; }
  n=$(node --disable-warning=ExperimentalWarning -e '
try {
  const { DatabaseSync } = require("node:sqlite");
  const db = new DatabaseSync(process.argv[1], { readOnly: true });
  process.stdout.write(String(db.prepare("SELECT COUNT(*) AS n FROM archives WHERE head_version > 0").get().n));
} catch (e) {
  process.stderr.write(`${e.message}\n`);
  process.exit(1);
}' "$AF_HOME/archiver/archive.db") || return 1
  case "$n" in '' | *[!0-9]*) return 1 ;; esac
  echo "$n"
}

devnet_running() { pid_is_ours "$POC_STATE_DIR/devnet/pid" "forge-devnet start --state-dir $POC_STATE_DIR"; }

# A new local network: a new instance id (every repository starts a new
# archive, re-archived from Gitea at once) and the archive state of the old
# network set aside; the signing key, the recovery root and the wallets' key
# are kept.
new_network() {
  local d moved=()
  for d in archive.db archive.db-wal archive.db-shm mirrors views cache manifest-cache pending evicted quarantine recovery; do
    [ -e "$AF_HOME/archiver/$d" ] && moved+=("$AF_HOME/archiver/$d")
  done
  if [ "${#moved[@]}" -gt 0 ]; then
    local aside="$AF_HOME/archiver/previous-network-$(date +%Y%m%d-%H%M%S)"
    mkdir -p "$aside"
    mv "${moved[@]}" "$aside/"
    to_trash "$aside"
    log "the previous network's archive state (archive.db, recovery cards, caches) is in the Trash, in the folder named above"
  fi
  AF_INSTANCE=gitea-$(random_hex 8)
  save_env
  log "a new network: archives start again as $AF_INSTANCE; every repository is re-archived from Gitea"
  log "archive accounts start again too: budgets set with the operator token and payment history were the previous network's (set budgets again)"
  log "each repository's archive settings (granularity) are back to the default, 256: repository admins set them again in the archive UI"
  log "BACK UP AGAIN: every repository gets a new archive and a new recovery card in $AF_HOME/archiver/recovery/; the cards you copied off this machine before are the old network's. Copy the new ones once they appear (docs/OPERATIONS.md, Backups)"
}

cmd_start() {
  # Everything the services write is private to this user (the archiver's
  # database holds every sealed archive's key), whatever the caller's umask.
  umask 077
  git_new_enough || die "Git 2.39 or later is required (found: $(git --version)); the archive's reference-transaction hook needs it"
  load_env
  defaults
  is_set_up || cmd_setup
  load_env
  defaults
  relocate_if_moved
  # Gitea's hooks in every repository name its binary, whose path holds its
  # version: after an upgrade (scripts/gitea.lock moved) they are rewritten,
  # while Gitea is stopped.
  local hooks_for
  hooks_for=$(cat "$AF_HOME/gitea-hooks-version" 2>/dev/null || true)
  if [ "$hooks_for" != "$AF_GITEA_VERSION" ]; then
    if gitea_running; then
      [ -z "$hooks_for" ] || die "Gitea's hooks were written for Gitea $hooks_for: stop the instance first (scripts/forge.sh stop), then start it again"
    else
      fetch_gitea
      [ -z "$hooks_for" ] || log "Gitea $hooks_for -> $AF_GITEA_VERSION: rewriting Gitea's hooks in every repository"
      gitea admin regenerate hooks >> "$LOGS/setup.log" 2>&1 \
        || die "rewriting Gitea's repository hooks failed (see $LOGS/setup.log)"
      printf '%s\n' "$AF_GITEA_VERSION" > "$AF_HOME/gitea-hooks-version"
    fi
  fi
  # Records the pinned Gitea version, which an upgrade moves.
  save_env
  # A local devnet keeps its data only while it runs: a full stop or a reboot
  # loses it, and the next start is a new, empty network. Never under
  # existing archives without being asked.
  local count=0
  if [ "$AF_NETWORK" = mainnet ]; then
    [ "${1:-}" = "--new-network" ] && die "--new-network is for the local devnet: this instance archives on Autonomi mainnet, which keeps its archives"
  elif devnet_running; then
    [ "${1:-}" = "--new-network" ] && die "--new-network: the devnet is running, and its network holds the archives. To replace it anyway: scripts/forge.sh stop --all, then scripts/forge.sh start --new-network"
  else
    count=$(archived_count) || die "cannot read how many archives $AF_HOME/archiver/archive.db holds (Node.js 22.13 or later is needed); not starting a new network under them"
  fi
  if [ "$count" -gt 0 ]; then
    if [ "${1:-}" = "--new-network-if-needed" ]; then
      log "the local Autonomi devnet had stopped (it keeps nothing once stopped): starting a new one, and archiving every repository again on it"
    elif [ "${1:-}" != "--new-network" ]; then
      die "the local Autonomi devnet is not running, and a new one would be a new, empty network: the $count archives stored on the previous one cannot be read from it (a local devnet does not survive a full stop or a reboot). Gitea still has every repository: to start on a new network and archive them all again, run: scripts/forge.sh start --new-network"
    fi
    # Nothing may use the archiver's state while it moves: the archiver
    # restarts with the new instance id, and Gitea with it.
    stop_one archiver "$RUN/archiver.pid" "forge-server archiver"
    stop_one Gitea "$RUN/gitea.pid" "gitea"
    new_network
  fi
  # The hooks run the program installed now: an archiver still running an
  # older one is restarted with it (the two speak one protocol).
  ensure_release_build || die "the build failed (see above)"
  if archiver_running && [ -f "$AF_HOME/bin/forge-server" ] \
    && ! cmp -s "$POC_BIN/forge-server" "$AF_HOME/bin/forge-server"; then
    log "the archiver's program changed: restarting the archiver with it"
    stop_one archiver "$RUN/archiver.pid" "forge-server archiver"
  fi
  install_binary
  write_hooks
  write_templates
  if [ "$AF_NETWORK" = devnet ]; then
    devnet_running || log "starting the local Autonomi devnet ($AF_DEVNET_NODES nodes; first start takes a minute)"
    POC_DEVNET_NODES=$AF_DEVNET_NODES "$SCRIPTS/testnet-start.sh" >/dev/null
  else
    log "Autonomi MAINNET: every write is paid with real tokens from the wallet in $AF_WALLET_KEY_FILE, each push within its owner's upload limits (docs/MAINNET.md)"
  fi
  install_hooks
  # Gitea reads its templates when it starts (production mode): one running
  # from before an upgrade would go on without the forge's warnings.
  if [ "$TEMPLATES_CHANGED" = 1 ] && gitea_running; then
    log "the forge's page templates changed: restarting Gitea to load them"
    stop_one Gitea "$RUN/gitea.pid" "gitea"
  fi
  # After every stop above (a new network, new templates), before Gitea starts.
  rename_app_if_old
  start_gitea
  ensure_oauth_app
  start_archiver
  cmd_env
}

cmd_stop() {
  load_env
  defaults
  stop_one archiver "$RUN/archiver.pid" "forge-server archiver"
  stop_one Gitea "$RUN/gitea.pid" "gitea"
  repos_released
  if [ "${1:-}" = "--all" ] && [ "$AF_NETWORK" = devnet ]; then
    "$SCRIPTS/testnet-stop.sh"
  fi
}

# Wait (30 s at most) until no process holds a file in Gitea's repositories:
# the Git processes Gitea ran are in process groups of their own, which
# Gitea ends on shutdown. Reports any left (the restore proof then refuses
# to run).
repos_released() {
  local i=0 held=""
  [ -d "$G/data/repos" ] && command -v lsof >/dev/null || return 0
  while [ "$i" -lt 30 ]; do
    # lsof exits 1 when nothing is open: that is the answer awaited, not an
    # error (this script runs with errexit and pipefail).
    held=$(lsof -n -P -t +D "$G/data/repos" 2>/dev/null | sort -u | tr '\n' ' ') || true
    [ -z "$held" ] && return 0
    sleep 1; i=$((i + 1))
  done
  log "warning: processes still hold files in Gitea's repositories after the stop: $held"
}

# AF_START_HINT: the command that sets up and starts this instance, for the
# hints below (./run.sh sets it to itself; default scripts/forge.sh setup or
# start).
cmd_status() {
  load_env
  defaults
  local ok=0 again=${AF_START_HINT:-scripts/forge.sh start}
  is_set_up || { echo "not set up (run: ${AF_START_HINT:-scripts/forge.sh setup})"; return 1; }
  if gitea_running && lcurl -fsS -m 3 "$GITEA_ORIGIN/api/healthz" >/dev/null 2>&1; then
    echo "gitea     HEALTHY  $GITEA_ORIGIN  (ssh 127.0.0.1:$AF_SSH_PORT, Gitea $AF_GITEA_VERSION)"
  else
    echo "gitea     DOWN"; ok=1
  fi
  local health=""
  if archiver_running && lcurl -fsS -m 3 "$ARCHIVER_ORIGIN/api/info" >/dev/null 2>&1; then
    health=$(lcurl -fsS -m 5 "$ARCHIVER_ORIGIN/api/health" 2>/dev/null || true)
    # Degraded (a problem listed) is not healthy: the exit code says so.
    if printf '%s' "$health" | grep -q '"status":"ok"'; then
      echo "archiver  HEALTHY  $ARCHIVER_ORIGIN"
    else
      echo "archiver  DEGRADED $ARCHIVER_ORIGIN (problems below)"; ok=1
    fi
    printf '%s\n' "$health" | sed 's/^/          /'
  else
    echo "archiver  DOWN (every push is refused until it runs: $again)"; ok=1
  fi
  # No build and no write: the archiver's health above reports Autonomi
  # (its reads and writes); scripts/testnet-health.sh does a write round trip.
  if [ "$AF_NETWORK" = mainnet ]; then
    echo "autonomi  MAINNET  Autonomi's public network, real tokens (floors: $AF_SPEND_MIN_TOKENS_ATTO atto, $AF_SPEND_MIN_GAS_WEI wei)"
    if [ -e "$AF_HOME/archiver/spending-halted" ]; then
      # The marker is also every healthy payment's crash guard until its
      # result is recorded: a running archiver's health says which it is.
      if [ -n "$health" ] && ! printf '%s' "$health" | grep -q 'spending is halted'; then
        echo "          a payment is under way (its marker $AF_HOME/archiver/spending-halted stays until what it stored is recorded)"
      else
        echo "          SPENDING HALTED: $(cat "$AF_HOME/archiver/spending-halted" 2>/dev/null || true)"
        echo "          (look at what happened, then remove $AF_HOME/archiver/spending-halted to let it pay again)"
        ok=1
      fi
    fi
  elif devnet_running; then
    echo "autonomi  RUNNING  local devnet ($AF_DEVNET_NODES nodes)"
  else
    local held
    held=$(archived_count 2>/dev/null) || held=unknown
    if [ "$held" = 0 ]; then
      echo "autonomi  DOWN (nothing is archived yet: $again)"
    elif [ -n "${AF_START_HINT:-}" ]; then
      echo "autonomi  DOWN (a local devnet keeps nothing once stopped: $again starts a new one and archives every repository again)"
    else
      echo "autonomi  DOWN (a new devnet is a new, empty network: see scripts/forge.sh start --new-network)"
    fi
    ok=1
  fi
  return $ok
}

cmd_env() {
  load_env
  defaults
  cat <<EOF
GITEA=$GITEA_ORIGIN
GITEA_SSH=ssh://git@127.0.0.1:$AF_SSH_PORT
ARCHIVER=$ARCHIVER_ORIGIN
ADMIN_USER=$AF_ADMIN_USER
ADMIN_PASSWORD_FILE=$SECRETS/admin-password
AF_HOME=$AF_HOME
NETWORK=$AF_NETWORK
EOF
}

cmd_reset() {
  [ "${1:-}" = "--yes" ] || die "reset moves the whole instance ($AF_HOME: repositories, accounts, archive state, devnet) to the Trash; run: scripts/forge.sh reset --yes"
  load_env; defaults
  # On mainnet the instance holds the only recovery root of archives paid
  # for: never moved by a reset.
  [ "$AF_NETWORK" = devnet ] || die "reset is refused on a mainnet instance: it would move the only recovery root of archives already paid for to the Trash. Stop it (scripts/forge.sh stop), back up archiver/recovery-root.key and archiver/recovery/, then move $AF_HOME yourself (docs/MAINNET.md)"
  # Only once everything is confirmed stopped: a process that survived (or
  # whose ownership cannot be checked) keeps the instance where it is.
  cmd_stop --all || die "something did not stop; nothing was moved (see the messages above)"
  to_trash "$AF_HOME"
  cmd_setup
}

# The restore proof and restore read the local devnet; a mainnet instance is
# recovered with scripts/mainnet-recover.sh (reading, which pays nothing).
devnet_only() {
  [ "$AF_NETWORK" = devnet ] || die "$1 works on the local devnet; this instance archives on Autonomi mainnet: recover with scripts/mainnet-recover.sh (docs/MAINNET.md)"
}

cmd_prove_restore() {
  [ "${1:-}" = "--yes" ] || die "prove-restore stops the instance and moves every local copy of the history (Gitea's repositories and attachments, the archiver's mirrors and caches) to the Trash, then rebuilds it from Autonomi; run: scripts/forge.sh prove-restore --yes"
  load_env; defaults
  devnet_only prove-restore
  relocate_if_moved
  # Only the recovery tool: the hooks' program changes with start, which
  # restarts the archiver with it.
  install_binary forge-cli
  node --disable-warning=ExperimentalWarning "$SCRIPTS/restore-proof.mjs" prove --home "$AF_HOME"
}

cmd_restore() {
  load_env; defaults
  devnet_only restore
  relocate_if_moved
  install_binary forge-cli
  node --disable-warning=ExperimentalWarning "$SCRIPTS/restore-proof.mjs" restore --home "$AF_HOME"
}

# The suites start instances of their own (free ports, .local/test-runs/):
# the instance in $AF_HOME is never touched.
# The suites drive Chromium through Playwright (archive-e2e and webrtc-e2e
# sign in through Gitea's pages): checked before the first suite runs.
need_playwright() {
  local fix="cd tests/e2e && npm ci && npx playwright install chromium"
  [ -f "$ROOT/tests/e2e/node_modules/playwright/index.mjs" ] \
    || die "the Gitea suites need Playwright and its Chromium: $fix"
  (cd "$ROOT/tests/e2e" && node --input-type=module -e '
import { existsSync } from "node:fs";
const { chromium } = await import("playwright");
process.exit(existsSync(chromium.executablePath()) ? 0 : 1);
' >/dev/null 2>&1) || die "the Gitea suites need Playwright's Chromium, which is not installed: $fix"
}

cmd_test() {
  local s rc=0
  need_playwright
  for s in forge-e2e archive-e2e webrtc-e2e; do
    log "suite $s"
    (cd "$ROOT/tests/e2e" && env -u AF_HOME -u AF_GITEA_PORT -u AF_SSH_PORT -u AF_ARCHIVER_PORT node "gitea/$s.mjs") || rc=1
  done
  [ "$rc" = 0 ] && log "all Gitea suites passed" || die "a Gitea suite failed (see its output above; a suite that got as far as starting its instance keeps it under .local/test-runs/)"
}

case "${1:-}" in
  setup) cmd_setup ;;
  test) cmd_test ;;
  prove-restore) shift; cmd_prove_restore "${1:-}" ;;
  restore) cmd_restore ;;
  start) shift; cmd_start "${1:-}" ;;
  stop) shift; cmd_stop "${1:-}" ;;
  status) cmd_status ;;
  install-hooks) load_env; defaults; relocate_if_moved; write_hooks; install_hooks ;;
  reset) shift; cmd_reset "${1:-}" ;;
  env) cmd_env ;;
  gitea) shift; load_env; defaults; is_set_up || die "not set up (run: ${AF_START_HINT:-scripts/forge.sh setup})"; relocate_if_moved; check_gitea; gitea "$@" ;;
  *) sed -n '2,/^[^#]/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
