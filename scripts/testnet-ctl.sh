#!/usr/bin/env bash
# Failure injection for the local devnet: `freeze` (SIGSTOP the whole devnet
# process, so every node stops answering but keeps its data) or `thaw` (SIGCONT).
. "$(dirname "$0")/lib.sh"
lifecycle_lock "$0" "$@"
PIDFILE=$POC_STATE_DIR/devnet/pid
PID=$(read_pid "$PIDFILE")
SAVED=$(cat "$PIDFILE.identity" 2>/dev/null || true)
identity_matches "$PID" "$SAVED" "forge-devnet start --state-dir $POC_STATE_DIR" || die "devnet not running"
case "${1:-}" in
  freeze) kill -STOP "$PID"; log "devnet frozen (pid $PID)";;
  thaw) kill -CONT "$PID"; log "devnet thawed (pid $PID)";;
  *) die "usage: testnet-ctl.sh freeze|thaw";;
esac
