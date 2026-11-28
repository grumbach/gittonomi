#!/usr/bin/env bash
# Git credential helper for one Gittonomi instance: ./run.sh sets it in your
# global Git config for that forge's address alone, so `git push` to it needs
# no password. It answers `get` with the instance's admin and its push token
# (write access to repositories), and ignores `store` and `erase`.
#
#   git-credential.sh INSTANCE_DIR get|store|erase
set +x
set -eu
home=${1:-}
action=${2:-}
# Git sends the request on standard input; it is not needed.
cat >/dev/null || true
[ "$action" = get ] || exit 0
[ -n "$home" ] && [ -r "$home/secrets/push-token" ] || exit 0
user=$(sed -n 's/^AF_ADMIN_USER=//p' "$home/forge.env" 2>/dev/null | tail -1)
user=${user#\'}
user=${user%\'}
token=$(cat "$home/secrets/push-token")
printf 'username=%s\npassword=%s\n' "${user:-forge-admin}" "$token"
