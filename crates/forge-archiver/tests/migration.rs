//! U-migrate: an `archive.db` written before release attachments existed
//! (no `artifacts` table, no `archives.record_artifacts` column) opens with
//! this version: the schema is migrated in place, the existing archive keeps
//! its state, and the new data can be written.

mod common;

use common::fail;
use forge_archive::scratch::fresh_dir;
use forge_archiver::db::{ArtifactRow, Db};
use rusqlite::Connection;

fn columns(conn: &Connection, table: &str) -> Vec<String> {
    let mut q = conn
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    let rows = q
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap_or_else(|e| fail(&format!("{e}")));
    rows.flatten().collect()
}

#[test]
fn u_migrate_an_older_archive_db_gains_the_artifact_schema() {
    let path = fresh_dir("migrate").join("archive.db");
    // A database made by this version, then taken back to the previous
    // schema, with one archive in it.
    {
        let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("open: {e}")));
        db.bump_generation("aa", 7, 1)
            .unwrap_or_else(|e| fail(&format!("bump: {e}")));
    }
    {
        let conn = Connection::open(&path).unwrap_or_else(|e| fail(&format!("{e}")));
        conn.execute_batch(
            "DROP TABLE artifacts; ALTER TABLE archives DROP COLUMN record_artifacts;",
        )
        .unwrap_or_else(|e| fail(&format!("downgrade: {e}")));
        assert!(!columns(&conn, "archives")
            .iter()
            .any(|c| c == "record_artifacts"));
    }
    let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("reopen: {e}")));
    let ids = db.archive_ids().unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(ids, vec!["aa".to_string()], "the existing archive survives");
    assert_eq!(
        db.record_artifacts("aa")
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        0
    );
    let row = ArtifactRow {
        uuid: "0f8fad5b-d9cb-469f-a165-70867728950e".to_string(),
        asset_id: 1,
        release_id: 1,
        tag: "v1".to_string(),
        release_name: "First".to_string(),
        name: "a.bin".to_string(),
        size: 3,
        sha256: "00".repeat(32),
        stored_sha256: "11".repeat(32),
        datamap: vec![1, 2, 3],
        archived_at: 5,
        draft: false,
    };
    db.insert_artifact("aa", &row)
        .unwrap_or_else(|e| fail(&format!("insert: {e}")));
    db.insert_artifact("aa", &row)
        .unwrap_or_else(|e| fail(&format!("insert twice: {e}")));
    assert_eq!(
        db.artifacts("aa").unwrap_or_else(|e| fail(&format!("{e}"))),
        vec![row]
    );
    db.set_record_artifacts("aa", 1)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        db.record_artifacts("aa")
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        1
    );
}

/// U-backlog: the time changes have waited to be archived is kept from the
/// first pending generation, not reset by later bumps (every reconcile pass
/// bumps every generation), and cleared once the archive is clean.
#[test]
fn u_backlog_age_survives_bumps_and_clears_when_clean() {
    let path = fresh_dir("backlog").join("archive.db");
    let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("open: {e}")));
    let gen = db
        .bump_generation("bb", 9, 1)
        .unwrap_or_else(|e| fail(&format!("bump: {e}")));
    let first = db
        .archive("bb")
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .and_then(|r| r.backlog_since)
        .unwrap_or_else(|| fail("no backlog time after a bump"));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let gen2 = db
        .bump_generation("bb", 9, 2)
        .unwrap_or_else(|e| fail(&format!("bump: {e}")));
    assert!(gen2 > gen);
    let again = db
        .archive("bb")
        .ok()
        .flatten()
        .and_then(|r| r.backlog_since);
    assert_eq!(again, Some(first), "a later bump keeps the first time");
    assert!(db
        .mark_clean("bb", gen2)
        .unwrap_or_else(|e| fail(&format!("{e}"))));
    let cleared = db
        .archive("bb")
        .ok()
        .flatten()
        .and_then(|r| r.backlog_since);
    assert_eq!(cleared, None);
}

/// U-nonce: a hook request's nonce stays used after the archiver restarts
/// (the database is reopened) until its timestamp leaves the window.
#[test]
fn u_nonce_a_hook_nonce_stays_used_across_a_restart() {
    let path = fresh_dir("nonce").join("archive.db");
    {
        let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("open: {e}")));
        assert!(db
            .use_hook_nonce("n1", 1_000, 500)
            .unwrap_or_else(|e| fail(&format!("{e}"))));
        assert!(!db
            .use_hook_nonce("n1", 1_000, 501)
            .unwrap_or_else(|e| fail(&format!("{e}"))));
    }
    let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("reopen: {e}")));
    assert!(
        !db.use_hook_nonce("n1", 1_000, 600)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        "still used after a restart"
    );
    // Once out of the window it is forgotten (and its timestamp check refuses it anyway).
    assert!(db
        .use_hook_nonce("n1", 2_000, 1_001)
        .unwrap_or_else(|e| fail(&format!("{e}"))));
}

/// A sealed key as an old database held it: long and distinctive, so its
/// bytes can be looked for on disk afterwards.
const OLD_KEY: &[u8] =
    b"OLD-SEALED-UPLOAD-KEY-0123456789abcdef-OLD-SEALED-UPLOAD-KEY-fedcba9876543210";

/// Whether `needle` appears anywhere in the file at `path` (a missing file
/// holds nothing).
fn file_holds(path: &std::path::Path, needle: &[u8]) -> bool {
    std::fs::read(path).is_ok_and(|b| b.windows(needle.len()).any(|w| w == needle))
}

/// The reservations left, as (login, archive, paid_by, wallet), in order.
fn reservations(path: &std::path::Path) -> Vec<(String, String, String, String)> {
    let conn = Connection::open(path).unwrap_or_else(|e| fail(&format!("{e}")));
    conn.prepare("SELECT login, archive_id, paid_by, wallet FROM reservations ORDER BY id")
        .and_then(|mut q| {
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_else(|e| fail(&format!("{e}")))
}

/// U-migrate-keys: a database from before accounts' own upload keys were
/// removed opens with no key left in it, on disk (database and WAL) or in
/// its columns (gone), and without the payments of those keys or the devnet
/// faucet's holds. A reservation a key held becomes the sponsor's on no
/// wallet yet, so the next write checks and moves it; what the sponsor paid
/// and reserved, and the budgets, stay. Opening it again changes nothing.
#[test]
fn u_migrate_own_upload_keys_are_erased() {
    let path = fresh_dir("migrate-keys").join("archive.db");
    let wal = path.with_extension("db-wal");
    {
        let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("open: {e}")));
        db.set_budget("alice", Some(5), 1)
            .unwrap_or_else(|e| fail(&format!("budget: {e}")));
    }
    {
        // Back to the schema that held keys, with a key, its payment and
        // reservation, a faucet hold, and the sponsor's own rows.
        let conn = Connection::open(&path).unwrap_or_else(|e| fail(&format!("{e}")));
        conn.execute_batch(
            "ALTER TABLE accounts ADD COLUMN key_address TEXT;
             ALTER TABLE accounts ADD COLUMN key_sealed BLOB;
             INSERT INTO payments (at, login, archive_id, what, bytes, storage_atto, gas_wei, paid_by, wallet)
               VALUES (1, 'alice', 'aa', 'segment', 10, '7', '1', 'own_key', '0xkey'),
                      (2, 'alice', 'aa', 'segment', 10, '3', '1', 'sponsor', '0xsponsor');
             INSERT INTO reservations (login, archive_id, paid_by, wallet, atto, at)
               VALUES ('alice', 'aa', 'own_key', '0xkey', '9', 1),
                      ('(faucet)', '(faucet)', 'sponsor', '0xsponsor', '4', 1),
                      ('alice', 'ab', 'sponsor', '0xsponsor', '2', 1);",
        )
        .unwrap_or_else(|e| fail(&format!("downgrade: {e}")));
        conn.execute(
            "UPDATE accounts SET key_address = '0xkey', key_sealed = ?1 WHERE login = 'alice'",
            [OLD_KEY],
        )
        .unwrap_or_else(|e| fail(&format!("key: {e}")));
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap_or_else(|e| fail(&format!("checkpoint: {e}")));
    }
    assert!(file_holds(&path, OLD_KEY), "the old key is on disk before");
    let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("reopen: {e}")));
    assert!(db.wal_clean(), "the WAL was folded in and truncated");
    assert!(
        !file_holds(&path, OLD_KEY) && !file_holds(&wal, OLD_KEY),
        "no byte of the old key stays in archive.db or its WAL"
    );
    {
        let conn = Connection::open(&path).unwrap_or_else(|e| fail(&format!("{e}")));
        let cols = columns(&conn, "accounts");
        assert!(
            !cols.iter().any(|c| c == "key_address" || c == "key_sealed"),
            "{cols:?}"
        );
    }
    let sponsor = |login: &str, archive: &str, wallet: &str| {
        (
            login.to_string(),
            archive.to_string(),
            "sponsor".to_string(),
            wallet.to_string(),
        )
    };
    let expected = vec![
        sponsor("alice", "aa", ""),
        sponsor("alice", "ab", "0xsponsor"),
    ];
    assert_eq!(
        reservations(&path),
        expected,
        "converted, kept; the faucet hold gone"
    );
    let account = db
        .account("alice")
        .unwrap_or_else(|e| fail(&format!("{e}")))
        .unwrap_or_else(|| fail("alice's account"));
    assert_eq!(account.budget_atto, Some(5), "the budget stays");
    let paid = db
        .payment_totals(Some("alice"), None, None)
        .unwrap_or_else(|e| fail(&format!("{e}")));
    assert_eq!(
        (paid.writes, paid.storage_atto),
        (1, 3),
        "only the sponsor's payment"
    );
    drop(db);
    let again = Db::open(&path).unwrap_or_else(|e| fail(&format!("third open: {e}")));
    assert!(again.wal_clean());
    assert_eq!(
        reservations(&path),
        expected,
        "a later open changes nothing"
    );
}

/// U-migrate-drafts: stored attachments from before their release's draft
/// status was kept count as drafts (listed to writers only) until the forge
/// lists them again, which sets the status; a status already known is not
/// written again.
#[test]
fn u_migrate_attachments_of_unknown_status_count_as_drafts() {
    let path = fresh_dir("migrate-drafts").join("archive.db");
    let row = ArtifactRow {
        uuid: "6fa459ea-ee8a-3ca4-894e-db77e160355e".to_string(),
        asset_id: 2,
        release_id: 2,
        tag: "v2".to_string(),
        release_name: "Second".to_string(),
        name: "b.bin".to_string(),
        size: 4,
        sha256: "22".repeat(32),
        stored_sha256: "33".repeat(32),
        datamap: vec![4, 5, 6],
        archived_at: 6,
        draft: false,
    };
    {
        let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("open: {e}")));
        db.insert_artifact("aa", &row)
            .unwrap_or_else(|e| fail(&format!("insert: {e}")));
    }
    {
        let conn = Connection::open(&path).unwrap_or_else(|e| fail(&format!("{e}")));
        conn.execute_batch("ALTER TABLE artifacts DROP COLUMN draft;")
            .unwrap_or_else(|e| fail(&format!("downgrade: {e}")));
    }
    let db = Db::open(&path).unwrap_or_else(|e| fail(&format!("reopen: {e}")));
    let drafts = |db: &Db| -> Vec<bool> {
        db.artifacts("aa")
            .unwrap_or_else(|e| fail(&format!("{e}")))
            .iter()
            .map(|a| a.draft)
            .collect()
    };
    assert_eq!(drafts(&db), vec![true], "unknown: a draft until listed");
    let listed = [
        (row.uuid.clone(), false),
        ("unknown-uuid".to_string(), false),
    ];
    assert_eq!(
        db.set_artifact_drafts("aa", &listed)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        1,
        "only the stored attachment changes"
    );
    assert_eq!(drafts(&db), vec![false]);
    assert_eq!(
        db.set_artifact_drafts("aa", &listed)
            .unwrap_or_else(|e| fail(&format!("{e}"))),
        0,
        "nothing written when nothing changed"
    );
}
