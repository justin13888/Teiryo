//! Moving recorded history between accounts and between databases.
//!
//! Both operations are one transaction: they either move everything they
//! counted or leave the database as it was. Poll ids are ULIDs, unique across
//! machines, which is what makes an import safe to repeat and a mix-up
//! between two accounts detectable.

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use super::{millis_to_ts, Storage, StorageError};
use crate::domain::{Account, AccountId};

/// How much history one account has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryExtent {
    /// Recorded polls, failed ones included.
    pub polls: u64,
    /// Window readings those polls produced.
    pub snapshots: u64,
    /// When the oldest poll completed; `None` without any.
    pub first: Option<DateTime<Utc>>,
    /// When the newest poll completed; `None` without any.
    pub last: Option<DateTime<Utc>>,
}

/// What an import or a merge moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    /// The account the history was recorded under.
    pub from: AccountId,
    /// The source history, all of which the destination now holds.
    pub extent: HistoryExtent,
    /// Polls the destination did not hold before.
    pub added: u64,
}

fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// The extent of `account` in the attached database `schema`.
fn extent_in(
    conn: &Connection,
    schema: &'static str,
    account: &AccountId,
) -> Result<HistoryExtent, StorageError> {
    let (polls, first, last): (i64, Option<i64>, Option<i64>) = conn.query_row(
        &format!(
            "SELECT COUNT(*), MIN(ts), MAX(ts) FROM {schema}.poll_event WHERE account_id = ?1"
        ),
        params![account.0],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let snapshots: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM {schema}.quota_snapshot s
             JOIN {schema}.poll_event e ON e.id = s.poll_id WHERE e.account_id = ?1"
        ),
        params![account.0],
        |row| row.get(0),
    )?;
    Ok(HistoryExtent {
        polls: count(polls),
        snapshots: count(snapshots),
        first: first.map(millis_to_ts),
        last: last.map(millis_to_ts),
    })
}

impl Storage {
    /// How much history `account` has.
    pub fn extent(&self, account: &AccountId) -> Result<HistoryExtent, StorageError> {
        extent_in(&self.conn, "main", account)
    }

    /// Add the account row if there is none, leaving an existing one alone.
    fn ensure_account(conn: &Connection, account: &Account) -> Result<(), StorageError> {
        conn.execute(
            "INSERT INTO account (id, provider, label) VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO NOTHING",
            params![account.id.0, account.provider, account.label],
        )?;
        Ok(())
    }

    /// Copy the history in the database at `source` into this one, recorded
    /// as `into`'s. With `dry_run`, everything is checked and nothing is kept.
    ///
    /// `source` is opened for writing, to bring an older schema up to date:
    /// **pass a copy**, never the only one. It must hold the history of
    /// exactly one account, of `into`'s provider.
    ///
    /// Safe to repeat: polls already here are skipped. A poll already here
    /// under a *different* account refuses the import, because the same
    /// history cannot belong to both.
    pub fn import_history(
        &mut self,
        source: &Path,
        into: &Account,
        dry_run: bool,
    ) -> Result<Transfer, StorageError> {
        let from = prepare_source(source, into)?;
        let path = source
            .to_str()
            .ok_or_else(|| StorageError::Transfer("the database path is not UTF-8".into()))?;
        self.conn
            .execute("ATTACH DATABASE ?1 AS source", params![path])?;
        let result = self.copy_attached(&from, into, dry_run);
        // The transaction inside is over either way, so this only fails when
        // the connection itself has: report the import's own error first.
        let detached = self.conn.execute("DETACH DATABASE source", []);
        let transfer = result?;
        detached?;
        Ok(transfer)
    }

    fn copy_attached(
        &mut self,
        from: &AccountId,
        into: &Account,
        dry_run: bool,
    ) -> Result<Transfer, StorageError> {
        let tx = self.conn.transaction()?;
        let foreign: i64 = tx.query_row(
            "SELECT COUNT(*) FROM source.poll_event s
             JOIN main.poll_event m ON m.id = s.id WHERE m.account_id <> ?1",
            params![into.id.0],
            |row| row.get(0),
        )?;
        if foreign > 0 {
            return Err(StorageError::Transfer(format!(
                "{foreign} of these polls are already recorded under another account"
            )));
        }
        let source = extent_in(&tx, "source", from)?;
        Self::ensure_account(&tx, into)?;
        let added = tx.execute(
            "INSERT INTO main.poll_event
                 (id, ts, provider, account_id, trigger, outcome, latency_ms, error)
             SELECT id, ts, provider, ?1, trigger, outcome, latency_ms, error
             FROM source.poll_event WHERE account_id = ?2
             ON CONFLICT(id) DO NOTHING",
            params![into.id.0, from.0],
        )?;
        tx.execute(
            "INSERT INTO main.quota_snapshot
                 (poll_id, window_id, label, unit, used, limit_val, reset_at)
             SELECT s.poll_id, s.window_id, s.label, s.unit, s.used, s.limit_val, s.reset_at
             FROM source.quota_snapshot s
             JOIN source.poll_event e ON e.id = s.poll_id WHERE e.account_id = ?1
             ON CONFLICT(poll_id, window_id) DO NOTHING",
            params![from.0],
        )?;
        tx.execute(
            "INSERT INTO main.window_rollover
                 (poll_id, window_id, account_id, observed_at, kind, prev_reset_at,
                  new_reset_at, prev_used, new_used, prev_observed_at)
             SELECT poll_id, window_id, ?1, observed_at, kind, prev_reset_at,
                    new_reset_at, prev_used, new_used, prev_observed_at
             FROM source.window_rollover WHERE account_id = ?2
             ON CONFLICT(poll_id, window_id) DO NOTHING",
            params![into.id.0, from.0],
        )?;
        // Every source row must now be here, whether this run or an earlier
        // one brought it: the source may be deleted on the strength of this.
        let missing: i64 = tx.query_row(
            "SELECT
               (SELECT COUNT(*) FROM source.poll_event s WHERE NOT EXISTS
                  (SELECT 1 FROM main.poll_event m WHERE m.id = s.id AND m.account_id = ?1))
             + (SELECT COUNT(*) FROM source.quota_snapshot s WHERE NOT EXISTS
                  (SELECT 1 FROM main.quota_snapshot m
                   WHERE m.poll_id = s.poll_id AND m.window_id = s.window_id))
             + (SELECT COUNT(*) FROM source.window_rollover s WHERE NOT EXISTS
                  (SELECT 1 FROM main.window_rollover m
                   WHERE m.poll_id = s.poll_id AND m.window_id = s.window_id
                     AND m.account_id = ?1))",
            params![into.id.0],
            |row| row.get(0),
        )?;
        if missing > 0 {
            return Err(StorageError::Transfer(format!(
                "{missing} rows did not arrive; nothing was imported"
            )));
        }
        if dry_run {
            tx.rollback()?;
        } else {
            tx.commit()?;
        }
        Ok(Transfer {
            from: from.clone(),
            extent: source,
            added: added as u64,
        })
    }

    /// Record all of `from`'s history as `into`'s instead, and forget `from`.
    pub fn merge_account(
        &mut self,
        from: &AccountId,
        into: &Account,
    ) -> Result<Transfer, StorageError> {
        if *from == into.id {
            return Err(StorageError::Transfer(
                "an account cannot be merged into itself".into(),
            ));
        }
        let tx = self.conn.transaction()?;
        let provider: Option<String> = tx
            .query_row(
                "SELECT provider FROM account WHERE id = ?1",
                params![from.0],
                |row| row.get(0),
            )
            .optional()?;
        match provider {
            None => return Err(StorageError::Transfer(format!("no account {from}"))),
            Some(p) if p != into.provider => {
                return Err(StorageError::Transfer(format!(
                    "{from} is a {p} account, {} is not",
                    into.id
                )))
            }
            Some(_) => {}
        }
        let extent = extent_in(&tx, "main", from)?;
        Self::ensure_account(&tx, into)?;
        for table in ["poll_event", "window_rollover"] {
            tx.execute(
                &format!("UPDATE {table} SET account_id = ?1 WHERE account_id = ?2"),
                params![into.id.0, from.0],
            )?;
        }
        tx.execute("DELETE FROM account WHERE id = ?1", params![from.0])?;
        tx.commit()?;
        Ok(Transfer {
            from: from.clone(),
            added: extent.polls,
            extent,
        })
    }
}

/// Bring the database at `source` up to the current schema, check it is
/// sound, and name the one account whose history it holds.
fn prepare_source(source: &Path, into: &Account) -> Result<AccountId, StorageError> {
    // `open` would create a missing file, and import nothing from it.
    if !source.is_file() {
        return Err(StorageError::Transfer(format!(
            "no database at {}",
            source.display()
        )));
    }
    let storage = Storage::open(source)?;
    let verdict: String = storage
        .conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if verdict != "ok" {
        return Err(StorageError::Corrupt(verdict));
    }
    let mut stmt = storage
        .conn
        .prepare("SELECT DISTINCT account_id, provider FROM poll_event ORDER BY account_id")?;
    let mut found: Vec<(String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    match found.len() {
        0 => Err(StorageError::Transfer(
            "the database holds no history".into(),
        )),
        1 => {
            let (account, provider) = found.remove(0);
            if provider != into.provider {
                return Err(StorageError::Transfer(format!(
                    "the history is of a {provider} account, {} is not",
                    into.id
                )));
            }
            Ok(AccountId(account))
        }
        _ => {
            let ids: Vec<_> = found.into_iter().map(|(id, _)| id).collect();
            Err(StorageError::Transfer(format!(
                "the database holds the history of several accounts: {}",
                ids.join(", ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;
    use crate::domain::{
        PollEvent, PollId, PollOutcome, PollTrigger, QuotaUnit, QuotaWindow, ResetKind, WindowId,
        WindowScope,
    };
    use crate::rollover::{RolloverKind, WindowRollover};

    fn account(id: &str) -> Account {
        Account {
            id: AccountId::from(id),
            provider: "claude".into(),
            label: format!("label of {id}"),
        }
    }

    fn event(id: &str, outcome: PollOutcome) -> PollEvent {
        PollEvent {
            id: PollId::generate(),
            ts: Utc::now(),
            provider: "claude".into(),
            account: AccountId::from(id),
            trigger: PollTrigger::Scheduled,
            outcome,
            latency_ms: 7,
        }
    }

    /// Two successes, the second with a rollover, and one failure.
    fn record(storage: &mut Storage, id: &str) {
        storage.upsert_account(&account(id)).unwrap();
        for used in [80.0, 2.0] {
            let windows = vec![QuotaWindow {
                id: WindowId::from("weekly"),
                label: "Weekly".into(),
                scope: WindowScope::AccountWide,
                reset_kind: ResetKind::Rolling(Duration::from_secs(7 * 86_400)),
                unit: QuotaUnit::Percent,
                used,
                limit: Some(100.0),
                reset_at: None,
            }];
            let e = event(
                id,
                PollOutcome::Success {
                    windows: windows.clone(),
                },
            );
            let rollovers: Vec<_> = (used < 10.0)
                .then(|| WindowRollover {
                    account: e.account.clone(),
                    window: WindowId::from("weekly"),
                    poll: e.id,
                    observed_at: e.ts,
                    kind: RolloverKind::Unannounced,
                    prev_reset_at: None,
                    new_reset_at: None,
                    prev_used: 80.0,
                    new_used: used,
                    prev_observed_at: None,
                })
                .into_iter()
                .collect();
            storage.record_poll(&e, &windows, &rollovers).unwrap();
        }
        let failed = event(id, PollOutcome::NetworkError("down".into()));
        storage.record_poll(&failed, &[], &[]).unwrap();
    }

    fn source(dir: &Path) -> PathBuf {
        let path = dir.join("source.db");
        record(&mut Storage::open(&path).unwrap(), "claude:default");
        path
    }

    fn rollovers(storage: &Storage, id: &str) -> usize {
        let day = chrono::Duration::days(1);
        storage
            .rollovers(
                &AccountId::from(id),
                None,
                Utc::now() - day,
                Utc::now() + day,
            )
            .unwrap()
            .len()
    }

    #[test]
    fn an_import_brings_every_row_under_the_new_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open(&dir.path().join("dest.db")).unwrap();
        record(&mut dest, "claude:other");

        let done = dest
            .import_history(&path, &account("claude:a:o"), false)
            .unwrap();

        assert_eq!(done.from, AccountId::from("claude:default"));
        assert_eq!(
            (done.added, done.extent.polls, done.extent.snapshots),
            (3, 3, 2)
        );
        let id = AccountId::from("claude:a:o");
        assert_eq!(dest.extent(&id).unwrap(), done.extent);
        assert_eq!(rollovers(&dest, "claude:a:o"), 1);
        assert_eq!(dest.consecutive_failures_for(&id).unwrap(), 1);
        assert_eq!(
            dest.latest_success_for(&id).unwrap().unwrap().account,
            id,
            "the restored poll names its new account"
        );
        let ids: Vec<_> = dest
            .accounts()
            .unwrap()
            .into_iter()
            .map(|a| a.id.0)
            .collect();
        assert_eq!(ids, ["claude:a:o", "claude:other"], "no row for the old id");
        assert_eq!(
            dest.extent(&AccountId::from("claude:other")).unwrap().polls,
            3
        );
    }

    #[test]
    fn a_repeated_import_adds_nothing_and_keeps_the_label() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        let mut into = account("claude:a:o");
        into.label = "mine".into();
        dest.import_history(&path, &into, false).unwrap();
        into.label = "other".into();
        let again = dest.import_history(&path, &into, false).unwrap();
        assert_eq!((again.added, again.extent.polls), (0, 3));
        assert_eq!(dest.extent(&into.id).unwrap().polls, 3);
        assert_eq!(dest.accounts().unwrap()[0].label, "mine");
    }

    #[test]
    fn a_dry_run_reports_the_same_and_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        let done = dest
            .import_history(&path, &account("claude:a:o"), true)
            .unwrap();
        assert_eq!((done.added, done.extent.polls), (3, 3));
        assert!(dest.accounts().unwrap().is_empty());
        assert_eq!(
            dest.extent(&AccountId::from("claude:a:o")).unwrap().polls,
            0
        );
    }

    #[test]
    fn history_already_recorded_for_another_account_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        dest.import_history(&path, &account("claude:a:o"), false)
            .unwrap();
        let err = dest
            .import_history(&path, &account("claude:b:o"), false)
            .unwrap_err();
        assert!(err.to_string().contains("another account"), "{err}");
        assert_eq!(dest.accounts().unwrap().len(), 1);
        assert_eq!(
            dest.extent(&AccountId::from("claude:a:o")).unwrap().polls,
            3
        );
    }

    /// A failure after the polls were copied takes them back out.
    #[test]
    fn an_import_that_fails_midway_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        dest.conn
            .execute_batch(
                "CREATE TRIGGER no_rollovers BEFORE INSERT ON window_rollover
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let into = account("claude:a:o");
        assert!(dest.import_history(&path, &into, false).is_err());
        assert!(dest.accounts().unwrap().is_empty());
        assert_eq!(dest.extent(&into.id).unwrap().polls, 0);

        // And the source was detached, so the next attempt can run.
        dest.conn
            .execute_batch("DROP TRIGGER no_rollovers")
            .unwrap();
        assert_eq!(dest.import_history(&path, &into, false).unwrap().added, 3);
    }

    /// Rows that silently do not arrive are an error too, not a short count.
    #[test]
    fn rows_that_do_not_arrive_roll_the_import_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        dest.conn
            .execute_batch(
                "CREATE TRIGGER lost BEFORE INSERT ON quota_snapshot
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .unwrap();
        let into = account("claude:a:o");
        let err = dest.import_history(&path, &into, false).unwrap_err();
        assert!(err.to_string().contains("2 rows"), "{err}");
        assert_eq!(dest.extent(&into.id).unwrap().polls, 0);
    }

    #[test]
    fn an_older_schema_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        Connection::open(&path)
            .unwrap()
            .execute_batch("ALTER TABLE window_rollover DROP COLUMN prev_observed_at")
            .unwrap();
        let mut dest = Storage::open_in_memory().unwrap();
        dest.import_history(&path, &account("claude:a:o"), false)
            .unwrap();
        assert_eq!(rollovers(&dest, "claude:a:o"), 1);
    }

    #[test]
    fn a_source_that_is_not_one_accounts_history_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut dest = Storage::open_in_memory().unwrap();
        let into = account("claude:a:o");
        let mut refusal = |path: &Path| {
            dest.import_history(path, &into, false)
                .unwrap_err()
                .to_string()
        };

        let missing = dir.path().join("missing.db");
        assert!(refusal(&missing).contains("no database"));
        assert!(!missing.exists(), "a missing source was created");

        let empty = dir.path().join("empty.db");
        Storage::open(&empty).unwrap();
        assert!(refusal(&empty).contains("no history"));

        let two = source(dir.path());
        record(&mut Storage::open(&two).unwrap(), "claude:second");
        assert!(refusal(&two).contains("claude:default, claude:second"));
    }

    #[test]
    fn a_merge_moves_the_history_and_drops_the_old_account() {
        let mut storage = Storage::open_in_memory().unwrap();
        record(&mut storage, "claude:default");
        record(&mut storage, "claude:a:o");
        let (old, new) = (AccountId::from("claude:default"), account("claude:a:o"));

        let done = storage.merge_account(&old, &new).unwrap();

        assert_eq!(done.added, 3);
        assert_eq!(storage.extent(&new.id).unwrap().polls, 6);
        assert_eq!(rollovers(&storage, "claude:a:o"), 2);
        assert_eq!(storage.accounts().unwrap(), [new]);
    }

    #[test]
    fn a_merge_of_an_unknown_account_or_into_itself_is_refused() {
        let mut storage = Storage::open_in_memory().unwrap();
        record(&mut storage, "claude:a:o");
        let a = account("claude:a:o");
        assert!(storage.merge_account(&a.id, &a).is_err());
        assert!(storage
            .merge_account(&AccountId::from("claude:nope"), &a)
            .is_err());
        assert_eq!(storage.extent(&a.id).unwrap().polls, 3);
    }
}
