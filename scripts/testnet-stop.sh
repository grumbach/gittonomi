#!/usr/bin/env bash
# Stop the local devnet: identity-checked SIGTERM to the leader, then the whole
# recorded process group (Anvil included), escalating to SIGKILL. Records are
# kept, and the script fails, if anything survives.
# Node data stays in $POC_STATE_DIR/devnet/runs/, one folder per devnet.
. "$(dirname "$0")/lib.sh"
lifecycle_lock "$0" "$@"
DEV_DIR=$POC_STATE_DIR/devnet
if [ "${1:-}" = "--forget" ]; then
  # Operator asserts the recorded processes are not the devnet: retire records, signal nothing.
  retire "$DEV_DIR/manifest.json"; retire "$DEV_DIR/pid"; retire "$DEV_DIR/pid.identity"; retire "$DEV_DIR/pgid"; retire "$DEV_DIR/pgid.members"
  log "devnet records retired without sending any signal"
  exit 0
fi
EXPECT="forge-devnet start --state-dir $POC_STATE_DIR"
if ! pid_is_ours "$DEV_DIR/pid" "$EXPECT" && ! group_alive "$(read_pid "$DEV_DIR/pgid")"; then
  log "devnet not running"
  retire "$DEV_DIR/manifest.json"; retire "$DEV_DIR/pid"; retire "$DEV_DIR/pid.identity"; retire "$DEV_DIR/pgid"; retire "$DEV_DIR/pgid.members"
  exit 0
fi
stop_devnet "$DEV_DIR" "$EXPECT" 60 || die "devnet processes survived; records kept (inspect with ps, then retry)"
retire "$DEV_DIR/manifest.json"; retire "$DEV_DIR/pid"; retire "$DEV_DIR/pid.identity"; retire "$DEV_DIR/pgid"; retire "$DEV_DIR/pgid.members"
log "devnet stopped"
