#!/usr/bin/env bash
# Health check: one real store + fetch round-trip against the local devnet.
# Prints a JSON report; exit 0 only if bytes round-trip identically.
. "$(dirname "$0")/lib.sh"
ensure_release_build || exit 1
require_process_inspection
pid_is_ours "$POC_STATE_DIR/devnet/pid" "forge-devnet start --state-dir $POC_STATE_DIR" \
  || die "devnet not running (no live, identity-matching pid in $POC_STATE_DIR/devnet/pid)"
# Only errors from the libraries: a failed check prints its one-line reason, not pages of WARN.
RUST_LOG=${RUST_LOG:-error} "$POC_BIN/forge-devnet" health --state-dir "$POC_STATE_DIR" --timeout-secs "${POC_HEALTH_TIMEOUT:-30}"
