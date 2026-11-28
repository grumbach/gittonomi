#!/usr/bin/env bash
# Start the real local Autonomi devnet (ant-node 0.24 + Anvil) in the background
# and wait until a store/fetch health probe passes. Local loopback only.
# Env: POC_STATE_DIR (where it keeps its records; default .poc/state),
# POC_DEVNET_NODES (default 25), POC_DEVNET_READY_TIMEOUT (default 180 s).
# The devnet runs in its own process group (recorded as pgid); a timed-out,
# interrupted or crashed start stops the whole group before exiting, and any
# leftovers of an earlier crash are stopped before a new devnet is launched.
. "$(dirname "$0")/lib.sh"
lifecycle_lock "$0" "$@"
command -v anvil >/dev/null || die "anvil not on PATH (install Foundry: https://getfoundry.sh)"
ensure_release_build || exit 1
DEV_DIR=$POC_STATE_DIR/devnet; mkdir -p "$DEV_DIR"
EXPECT="forge-devnet start --state-dir $POC_STATE_DIR"
if pid_is_ours "$DEV_DIR/pid" "$EXPECT"; then
  log "devnet already running (pid $(read_pid "$DEV_DIR/pid"))"
  exec "$(dirname "$0")/testnet-health.sh"
fi
# A previous devnet may have crashed and left its group (e.g. Anvil) alive.
stop_devnet "$DEV_DIR" "$EXPECT" 30 || die "leftover devnet processes survived; records kept in $DEV_DIR"
retire "$DEV_DIR/pid"; retire "$DEV_DIR/pid.identity"; retire "$DEV_DIR/pgid"; retire "$DEV_DIR/pgid.members"; retire "$DEV_DIR/manifest.json"
LOG=$POC_LOG_DIR/devnet.log; retire "$LOG"
READY=0; PID=""
cleanup_failed_start() {
  [ "$READY" = 1 ] && return 0
  [ -n "$PID" ] || return 0
  log "start did not complete: stopping devnet process group $PID"
  if stop_devnet "$DEV_DIR" "$EXPECT" 30; then
    wait "$PID" 2>/dev/null || true
    retire "$DEV_DIR/manifest.json"; retire "$DEV_DIR/pid"; retire "$DEV_DIR/pid.identity"; retire "$DEV_DIR/pgid"; retire "$DEV_DIR/pgid.members"
  else
    log "ERROR: devnet processes survived; records kept for scripts/testnet-stop.sh"
  fi
}
trap cleanup_failed_start EXIT
trap 'exit 130' INT TERM
launch() {
  log "starting devnet with ${POC_DEVNET_NODES:-25} nodes (log: $LOG)"
  # Job control gives the background job its own process group (pgid = its pid).
  set -m
  nohup "$POC_BIN/forge-devnet" start --state-dir "$POC_STATE_DIR" --nodes "${POC_DEVNET_NODES:-25}" > "$LOG" 2>&1 &
  PID=$!
  set +m
  echo "$PID" > "$DEV_DIR/pgid"
  echo "$PID" > "$DEV_DIR/pid"
  SAVED=$(exec_identity "$PID" "$EXPECT") || SAVED=""
  printf '%s\n' "$SAVED" > "$DEV_DIR/pid.identity"
  [ "$(ps -o pgid= -p "$PID" 2>/dev/null | tr -d ' ')" = "$PID" ] || log "warning: devnet is not its own process group leader"
  # Snapshot members right away (Anvil starts within milliseconds of launch).
  identity_matches "$PID" "$SAVED" "$EXPECT" && record_members "$PID" "$DEV_DIR/pgid.members"
}
# wait_ready: 0 = ready, 1 = timed out, 2 = the devnet exited before readiness.
wait_ready() {
  local i=0 limit=$(( ${POC_DEVNET_READY_TIMEOUT:-180} + 20 ))
  while [ $i -lt "$limit" ]; do
    # Snapshot group members (Anvil) while the verified leader is alive.
    identity_matches "$PID" "$SAVED" "$EXPECT" && record_members "$PID" "$DEV_DIR/pgid.members"
    grep -q FORGE_DEVNET_READY "$LOG" 2>/dev/null && return 0
    kill -0 "$PID" 2>/dev/null || return 2
    if [ $i -lt 25 ]; then sleep 0.2; else sleep 1; fi
    i=$((i + 1))
  done
  return 1
}
attempt=1
while :; do
  launch
  rc=0; wait_ready || rc=$?
  [ "$rc" = 0 ] && break
  tail -5 "$LOG" >&2
  # ant-node picks a random base port; a collision kills the devnet early. Retry once.
  if [ "$rc" = 2 ] && [ "$attempt" -lt 2 ]; then
    log "devnet exited before readiness (attempt $attempt); cleaning up and retrying"
    stop_devnet "$DEV_DIR" "$EXPECT" 30 || die "leftover devnet processes survived; records kept"
    wait "$PID" 2>/dev/null || true
    retire "$LOG"; retire "$DEV_DIR/manifest.json"
    attempt=$((attempt + 1))
    continue
  fi
  die "devnet did not become ready"
done
READY=1
trap - EXIT
record_members "$PID" "$DEV_DIR/pgid.members"
grep FORGE_DEVNET_READY "$LOG" >&2
exec "$(dirname "$0")/testnet-health.sh"
