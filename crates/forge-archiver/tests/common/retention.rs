//! A stand-in for Gitea's `reference-transaction` hook, so a fixture
//! repository keeps what a rewind, a deletion or a moved tag drops under
//! `refs/retained/<oid>`, as a push to the forge does. The product's rule is
//! `forge-server hook reference-transaction` (crates/forge-server/src/hook.rs),
//! whose own tests cover its refusals; this shell copy only feeds fixtures.

use std::fs::Permissions;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// The hook: in the `prepared` phase, keep the object a branch or tag loses
/// (anything but a fast-forward) under `refs/retained/<oid>`.
pub const REFERENCE_TRANSACTION_HOOK: &str = r#"#!/bin/sh
# Keep history a ref update would drop.
[ "$1" = prepared ] || exit 0
command -v git >/dev/null 2>&1 || exit 1
z=0000000000000000000000000000000000000000
while read -r old new ref; do
  case "$ref" in refs/heads/*|refs/tags/*) ;; *) continue ;; esac
  if [ "$old" = "$z" ]; then
    cur=$(git for-each-ref --format='%(objectname)' "$ref") || exit 1
    [ -n "$cur" ] || continue
  else
    cur=$old
  fi
  [ "$cur" = "$new" ] && continue
  if [ "$new" != "$z" ]; then
    kind=$(git cat-file -t "$cur") || exit 1
    if [ "$kind" = commit ]; then
      git merge-base --is-ancestor "$cur" "$new"
      rc=$?
      [ "$rc" -eq 0 ] && continue
      [ "$rc" -eq 1 ] || exit 1
    fi
  fi
  git update-ref "refs/retained/$cur" "$cur" || exit 1
done
exit 0
"#;

/// Write the hook into `dir`, executable. Point Git at `dir` with
/// `core.hooksPath`.
pub fn install_hooks(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let dest = dir.join("reference-transaction");
    std::fs::write(&dest, REFERENCE_TRANSACTION_HOOK)?;
    std::fs::set_permissions(&dest, Permissions::from_mode(0o755))
}
