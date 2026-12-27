//! Moving recorded history between accounts and between databases.
//!
//! An import and a merge are one transaction each: they either move everything
//! they counted or leave the database as it was. An export only reads. Poll ids are ULIDs, unique across
//! machines, which is what makes an import safe to repeat and a mix-up
//! between two accounts detectable.

use std::path::Path;

use chrono::{DateTime, Utc};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::{millis_to_ts, ts_to_millis, Storage, StorageError};
use crate::domain::{Account, AccountId, WindowId};
use crate::rollover::RESET_TOLERANCE;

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
    /// The source history asked for, all of which the destination now holds.
    pub extent: HistoryExtent,
    /// Polls the destination did not hold before.
    pub added: u64,
    /// Rollovers left behind because the poll they were seen against is
    /// outside the range asked for.
    pub omitted_rollovers: u64,
}

/// The part of a history to import: polls completed at or after `from` and
/// before `until`. Parts that share a boundary share no poll. The default is
/// all of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryRange {
    /// The first instant included; `None` for the history's beginning.
    pub from: Option<DateTime<Utc>>,
    /// The first instant excluded; `None` for no end.
    pub until: Option<DateTime<Utc>>,
}

impl HistoryRange {
    /// Whether this is the whole of any history.
    pub fn is_all(&self) -> bool {
        *self == Self::default()
    }

    /// Both ends as the `ts` column has them.
    fn millis(&self) -> (Option<i64>, Option<i64>) {
        (self.from.map(ts_to_millis), self.until.map(ts_to_millis))
    }
}

/// A point where a history probably goes from one account to another: a
/// window's reset moved to another weekday or hour before it was due.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LikelySwitch {
    /// The last reading before it that has a reset.
    pub before: SwitchReading,
    /// The first reading after it that has a reset. The next account's part
    /// of the history begins at its `ts` at the latest.
    pub after: SwitchReading,
    /// When the next account's part begins at the earliest: the first
    /// successful poll after `before`.
    pub earliest: DateTime<Utc>,
    /// Successful polls from `earliest` until `after`. They show no reset, so
    /// they may be either account's.
    pub unclear: u64,
}

/// One side of a [`LikelySwitch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SwitchReading {
    /// When the poll completed.
    pub ts: DateTime<Utc>,
    /// Usage, in the window's unit.
    pub used: f64,
    /// When the window was to reset.
    pub reset_at: DateTime<Utc>,
}

impl LikelySwitch {
    /// Whether two consecutive readings of a weekly window look like two
    /// accounts'. A reset that was due says nothing, and one that moved by
    /// whole weeks kept its schedule.
    fn between(before: SwitchReading, after: SwitchReading) -> Option<Self> {
        let week = chrono::Duration::weeks(1).num_milliseconds();
        let tolerance = RESET_TOLERANCE.num_milliseconds();
        let moved = (after.reset_at - before.reset_at)
            .num_milliseconds()
            .rem_euclid(week);
        let rescheduled = moved > tolerance && moved < week - tolerance;
        let was_due = before.reset_at <= after.ts + RESET_TOLERANCE;
        (rescheduled && !was_due).then_some(Self {
            before,
            after,
            earliest: after.ts,
            unclear: 0,
        })
    }
}

fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

/// Selects the polls `e` of account `?2` between `?3` and `?4`, either of which
/// may be NULL. Every statement of an import goes by this one condition, so
/// what is copied and what is checked cannot differ.
const SELECTED: &str = "e.account_id = ?2
     AND (?3 IS NULL OR e.ts >= ?3) AND (?4 IS NULL OR e.ts < ?4)";

/// Whether the rollover `r` of the poll `e` was seen against a poll that is
/// itself selected. Rows from before `prev_observed_at` existed do not say
/// which poll that was; it is always the last successful one before.
const COMPARED_WITHIN: &str = "(?3 IS NULL OR COALESCE(r.prev_observed_at,
       (SELECT MAX(p.ts) FROM source.poll_event p
        WHERE p.account_id = e.account_id AND p.error IS NULL AND p.id < e.id),
       ?3 - 1) >= ?3)";

/// The extent of `account` in the attached database `schema`, within `range`.
fn extent_in(
    conn: &Connection,
    schema: &'static str,
    account: &AccountId,
    range: &HistoryRange,
) -> Result<HistoryExtent, StorageError> {
    let (from, until) = range.millis();
    // `?1` is the destination's id in an import's statements, unused here.
    let selected = params![None::<String>, account.0, from, until];
    let (polls, first, last): (i64, Option<i64>, Option<i64>) = conn.query_row(
        &format!(
            "SELECT COUNT(*), MIN(e.ts), MAX(e.ts) FROM {schema}.poll_event e WHERE {SELECTED}"
        ),
        selected,
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let snapshots: i64 = conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM {schema}.quota_snapshot s
             JOIN {schema}.poll_event e ON e.id = s.poll_id WHERE {SELECTED}"
        ),
        selected,
        |row| row.get(0),
    )?;
    Ok(HistoryExtent {
        polls: count(polls),
        snapshots: count(snapshots),
        first: first.map(millis_to_ts),
        last: last.map(millis_to_ts),
    })
}

/// Refuse a path without a database, which opening it would create.
fn check_exists(database: &Path) -> Result<(), StorageError> {
    if database.is_file() {
        return Ok(());
    }
    Err(StorageError::Transfer(format!(
        "no database at {}",
        database.display()
    )))
}

/// The accounts with a history in the database `conn` is open on, after
/// checking that it is sound.
fn accounts_with_history(conn: &Connection) -> Result<Vec<Account>, StorageError> {
    let verdict: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if verdict != "ok" {
        return Err(StorageError::Corrupt(verdict));
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT e.account_id, e.provider, COALESCE(a.label, e.account_id)
         FROM poll_event e LEFT JOIN account a ON a.id = e.account_id
         ORDER BY e.account_id",
    )?;
    let found: Vec<Account> = stmt
        .query_map([], |row| {
            Ok(Account {
                id: AccountId(row.get(0)?),
                provider: row.get(1)?,
                label: row.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    if found.is_empty() {
        return Err(StorageError::Transfer(
            "the database holds no history".into(),
        ));
    }
    Ok(found)
}

impl Storage {
    /// Write a copy of the database at `source` to `dest`, a new file, and
    /// return the accounts with a history in it and how much each has.
    ///
    /// The copy is one consistent state, whatever is writing to `source`
    /// meanwhile, and needs no write-ahead log beside it. `source` is only
    /// read: its schema stays as it is, and so does the copy's.
    pub fn export(
        source: &Path,
        dest: &Path,
    ) -> Result<Vec<(Account, HistoryExtent)>, StorageError> {
        check_exists(source)?;
        if dest.exists() {
            return Err(StorageError::Transfer(format!(
                "{} exists already",
                dest.display()
            )));
        }
        let from = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let mut to = Connection::open(dest)?;
        // Every page in one step, so under one read lock: between steps, a
        // write by another process would start the copy over.
        let step = Backup::new(&from, &mut to)?.step(-1)?;
        if step != StepResult::Done {
            return Err(StorageError::Transfer(format!(
                "the database is in use ({step:?}); try again"
            )));
        }
        accounts_with_history(&to)?
            .into_iter()
            .map(|account| {
                let extent = extent_in(&to, "main", &account.id, &HistoryRange::default())?;
                Ok((account, extent))
            })
            .collect()
    }

    /// How much history `account` has.
    pub fn extent(&self, account: &AccountId) -> Result<HistoryExtent, StorageError> {
        extent_in(&self.conn, "main", account, &HistoryRange::default())
    }

    /// Where the history of `account` in the database at `source` probably
    /// changes accounts within `range`, judging by its weekly window `window`.
    /// Accounts that reset at the same time look like one, so finding nothing
    /// proves nothing, and a provider that reschedules an account looks like
    /// a switch.
    ///
    /// `source` is opened for writing: **pass a copy**, never the only one.
    pub fn likely_switches(
        source: &Path,
        account: &AccountId,
        window: &WindowId,
        range: &HistoryRange,
    ) -> Result<Vec<LikelySwitch>, StorageError> {
        let storage = Storage::open(source)?;
        let (from, until) = range.millis();
        // Every successful poll, also one without the window.
        let mut stmt = storage.conn.prepare(&format!(
            "SELECT e.ts, s.used, s.reset_at FROM poll_event e
             LEFT JOIN quota_snapshot s ON s.poll_id = e.id AND s.window_id = ?1
             WHERE e.error IS NULL AND {SELECTED}
             ORDER BY e.id"
        ))?;
        let mut rows = stmt.query(params![window.0, account.0, from, until])?;
        let mut switches = Vec::new();
        let mut before: Option<SwitchReading> = None;
        // Polls without a reset have nothing to compare, as an account that
        // is not in use may publish none. The first since `before`, and how
        // many there are: a switch may have been at any of them.
        let mut unclear: Option<(DateTime<Utc>, u64)> = None;
        while let Some(row) = rows.next()? {
            let ts = millis_to_ts(row.get(0)?);
            let Some(reset_at) = row.get::<_, Option<i64>>(2)? else {
                unclear = Some(unclear.map_or((ts, 1), |(first, n)| (first, n + 1)));
                continue;
            };
            let after = SwitchReading {
                ts,
                used: row.get(1)?,
                reset_at: millis_to_ts(reset_at),
            };
            let switch = before.and_then(|before| LikelySwitch::between(before, after));
            if let Some(mut switch) = switch {
                if let Some((first, n)) = unclear {
                    (switch.earliest, switch.unclear) = (first, n);
                }
                switches.push(switch);
            }
            before = Some(after);
            unclear = None;
        }
        Ok(switches)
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

    /// The accounts with a history in the database at `source`, after bringing
    /// it up to the current schema and checking that it is sound.
    ///
    /// `source` is opened for writing: **pass a copy**, never the only one.
    pub fn accounts_recorded_in(source: &Path) -> Result<Vec<Account>, StorageError> {
        check_exists(source)?;
        accounts_with_history(&Storage::open(source)?.conn)
    }

    /// Copy the history in the database at `source` into this one. `targets`
    /// names every account recorded there and the one here, of the same
    /// provider, that its history becomes. With `dry_run`, everything is
    /// checked and nothing is kept.
    ///
    /// Of each history only `range` is taken, without the rollovers seen
    /// against a poll outside it: where two accounts' histories meet, those
    /// are the difference between the accounts. A range without any poll is
    /// refused; an account without one in it is returned with no polls.
    ///
    /// `source` is opened for writing, to bring an older schema up to date:
    /// **pass a copy**, never the only one.
    ///
    /// Safe to repeat: polls already here are skipped. A poll already here
    /// under a *different* account refuses the import, because the same
    /// history cannot belong to both.
    pub fn import_history(
        &mut self,
        source: &Path,
        targets: &[(AccountId, Account)],
        range: &HistoryRange,
        dry_run: bool,
    ) -> Result<Vec<Transfer>, StorageError> {
        let recorded = Self::accounts_recorded_in(source)?;
        for account in &recorded {
            match targets.iter().find(|(from, _)| *from == account.id) {
                None => {
                    return Err(StorageError::Transfer(format!(
                        "nothing says whose the history of {} is",
                        account.id
                    )))
                }
                Some((_, into)) if into.provider != account.provider => {
                    return Err(StorageError::Transfer(format!(
                        "the history is of a {} account, {} is not",
                        account.provider, into.id
                    )))
                }
                Some(_) => {}
            }
        }
        let path = source
            .to_str()
            .ok_or_else(|| StorageError::Transfer("the database path is not UTF-8".into()))?;
        self.conn
            .execute("ATTACH DATABASE ?1 AS source", params![path])?;
        let result = self.copy_attached(targets, range, dry_run);
        // The transaction inside is over either way, so this only fails when
        // the connection itself has: report the import's own error first.
        let detached = self.conn.execute("DETACH DATABASE source", []);
        let transfers = result?;
        detached?;
        Ok(transfers)
    }

    fn copy_attached(
        &mut self,
        targets: &[(AccountId, Account)],
        range: &HistoryRange,
        dry_run: bool,
    ) -> Result<Vec<Transfer>, StorageError> {
        let tx = self.conn.transaction()?;
        let transfers = targets
            .iter()
            .map(|(from, into)| Self::copy_account(&tx, from, into, range))
            .collect::<Result<Vec<_>, _>>()?;
        if transfers.iter().all(|t| t.extent.polls == 0) {
            return Err(StorageError::Transfer(
                "the history has no polls in that time range".into(),
            ));
        }
        if dry_run {
            tx.rollback()?;
        } else {
            tx.commit()?;
        }
        Ok(transfers)
    }

    /// Copy one account's history out of the attached `source`.
    fn copy_account(
        tx: &Connection,
        from: &AccountId,
        into: &Account,
        range: &HistoryRange,
    ) -> Result<Transfer, StorageError> {
        let source = extent_in(tx, "source", from, range)?;
        if source.polls == 0 {
            // Not even an account row, for one that has nothing here.
            return Ok(Transfer {
                from: from.clone(),
                extent: source,
                added: 0,
                omitted_rollovers: 0,
            });
        }
        let (since, until) = range.millis();
        let selected = params![into.id.0, from.0, since, until];
        let foreign: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM source.poll_event e
                 JOIN main.poll_event m ON m.id = e.id
                 WHERE {SELECTED} AND m.account_id <> ?1"
            ),
            selected,
            |row| row.get(0),
        )?;
        if foreign > 0 {
            return Err(StorageError::Transfer(format!(
                "{foreign} of these polls are already recorded under another account"
            )));
        }
        Self::ensure_account(tx, into)?;
        let added = tx.execute(
            &format!(
                "INSERT INTO main.poll_event
                     (id, ts, provider, account_id, trigger, outcome, latency_ms, error)
                 SELECT e.id, e.ts, e.provider, ?1, e.trigger, e.outcome, e.latency_ms, e.error
                 FROM source.poll_event e WHERE {SELECTED}
                 ON CONFLICT(id) DO NOTHING"
            ),
            selected,
        )?;
        tx.execute(
            &format!(
                "INSERT INTO main.quota_snapshot
                     (poll_id, window_id, label, unit, used, limit_val, reset_at)
                 SELECT s.poll_id, s.window_id, s.label, s.unit, s.used, s.limit_val, s.reset_at
                 FROM source.quota_snapshot s
                 JOIN source.poll_event e ON e.id = s.poll_id WHERE {SELECTED}
                 ON CONFLICT(poll_id, window_id) DO NOTHING"
            ),
            selected,
        )?;
        tx.execute(
            &format!(
                "INSERT INTO main.window_rollover
                     (poll_id, window_id, account_id, observed_at, kind, prev_reset_at,
                      new_reset_at, prev_used, new_used, prev_observed_at)
                 SELECT r.poll_id, r.window_id, ?1, r.observed_at, r.kind, r.prev_reset_at,
                        r.new_reset_at, r.prev_used, r.new_used, r.prev_observed_at
                 FROM source.window_rollover r
                 JOIN source.poll_event e ON e.id = r.poll_id
                 WHERE {SELECTED} AND {COMPARED_WITHIN}
                 ON CONFLICT(poll_id, window_id) DO NOTHING"
            ),
            selected,
        )?;
        let omitted: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM source.window_rollover r
                 JOIN source.poll_event e ON e.id = r.poll_id
                 WHERE {SELECTED} AND NOT {COMPARED_WITHIN}"
            ),
            selected,
            |row| row.get(0),
        )?;
        // Every source row asked for must now be here, whether this run or an
        // earlier one brought it: the source may be deleted on the strength of
        // this.
        let missing: i64 = tx.query_row(
            &format!(
                "SELECT
                   (SELECT COUNT(*) FROM source.poll_event e
                    WHERE {SELECTED} AND NOT EXISTS
                      (SELECT 1 FROM main.poll_event m WHERE m.id = e.id AND m.account_id = ?1))
                 + (SELECT COUNT(*) FROM source.quota_snapshot s
                    JOIN source.poll_event e ON e.id = s.poll_id
                    WHERE {SELECTED} AND NOT EXISTS
                      (SELECT 1 FROM main.quota_snapshot m
                       WHERE m.poll_id = s.poll_id AND m.window_id = s.window_id))
                 + (SELECT COUNT(*) FROM source.window_rollover r
                    JOIN source.poll_event e ON e.id = r.poll_id
                    WHERE {SELECTED} AND {COMPARED_WITHIN} AND NOT EXISTS
                      (SELECT 1 FROM main.window_rollover m
                       WHERE m.poll_id = r.poll_id AND m.window_id = r.window_id
                         AND m.account_id = ?1))"
            ),
            selected,
            |row| row.get(0),
        )?;
        if missing > 0 {
            return Err(StorageError::Transfer(format!(
                "{missing} rows did not arrive; nothing was imported"
            )));
        }
        Ok(Transfer {
            from: from.clone(),
            extent: source,
            added: added as u64,
            omitted_rollovers: count(omitted),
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
        let extent = extent_in(&tx, "main", from, &HistoryRange::default())?;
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
            omitted_rollovers: 0,
        })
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

    /// Import [`source`]'s one account as `into`.
    fn import(
        dest: &mut Storage,
        path: &Path,
        into: &Account,
        dry_run: bool,
    ) -> Result<Transfer, StorageError> {
        let targets = [(AccountId::from("claude:default"), into.clone())];
        let mut done = dest.import_history(path, &targets, &HistoryRange::default(), dry_run)?;
        assert_eq!(done.len(), 1);
        Ok(done.remove(0))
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

        let done = import(&mut dest, &path, &account("claude:a:o"), false).unwrap();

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
        import(&mut dest, &path, &into, false).unwrap();
        into.label = "other".into();
        let again = import(&mut dest, &path, &into, false).unwrap();
        assert_eq!((again.added, again.extent.polls), (0, 3));
        assert_eq!(dest.extent(&into.id).unwrap().polls, 3);
        assert_eq!(dest.accounts().unwrap()[0].label, "mine");
    }

    #[test]
    fn a_dry_run_reports_the_same_and_keeps_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        let done = import(&mut dest, &path, &account("claude:a:o"), true).unwrap();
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
        import(&mut dest, &path, &account("claude:a:o"), false).unwrap();
        let err = import(&mut dest, &path, &account("claude:b:o"), false).unwrap_err();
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
        assert!(import(&mut dest, &path, &into, false).is_err());
        assert!(dest.accounts().unwrap().is_empty());
        assert_eq!(dest.extent(&into.id).unwrap().polls, 0);

        // And the source was detached, so the next attempt can run.
        dest.conn
            .execute_batch("DROP TRIGGER no_rollovers")
            .unwrap();
        assert_eq!(import(&mut dest, &path, &into, false).unwrap().added, 3);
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
        let err = import(&mut dest, &path, &into, false).unwrap_err();
        assert!(err.to_string().contains("2 rows"), "{err}");
        assert_eq!(dest.extent(&into.id).unwrap().polls, 0);
    }

    /// Also of a database a daemon is in the middle of writing to, whose last
    /// polls are only in the write-ahead log.
    #[test]
    fn an_export_is_what_was_committed_and_leaves_the_source_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let mut writer = Storage::open(&path).unwrap();
        record(&mut writer, "claude:default");
        // The schema of an older daemon.
        writer
            .conn
            .execute_batch("ALTER TABLE window_rollover DROP COLUMN prev_observed_at")
            .unwrap();
        let wal = dir.path().join("source.db-wal");
        let read = || (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
        let tx = writer.conn.transaction().unwrap();
        tx.execute("DELETE FROM window_rollover", []).unwrap();
        let before = read();
        assert!(!before.1.is_empty());

        let copy = dir.path().join("copy.db");
        let exported = Storage::export(&path, &copy).unwrap();

        assert_eq!(read(), before, "the source was written to");
        assert!(!dir.path().join("copy.db-wal").exists());
        let [(of, extent)] = &exported[..] else {
            panic!("one account became {}", exported.len());
        };
        assert_eq!(*of, account("claude:default"));
        assert_eq!((extent.polls, extent.snapshots), (3, 2));
        tx.rollback().unwrap();

        let mut dest = Storage::open_in_memory().unwrap();
        let done = import(&mut dest, &copy, &account("claude:a:o"), false).unwrap();
        assert_eq!(done.extent, *extent);
        assert_eq!(rollovers(&dest, "claude:a:o"), 1);
    }

    #[test]
    fn an_export_needs_a_history_and_replaces_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let (none, copy) = (dir.path().join("none.db"), dir.path().join("copy.db"));
        let err = Storage::export(&none, &copy).unwrap_err();
        assert!(err.to_string().contains("no database"), "{err}");
        assert!(!none.exists() && !copy.exists());

        let empty = dir.path().join("empty.db");
        drop(Storage::open(&empty).unwrap());
        let err = Storage::export(&empty, &copy).unwrap_err();
        assert!(err.to_string().contains("no history"), "{err}");

        let path = source(dir.path());
        std::fs::write(&copy, "kept").unwrap();
        assert!(Storage::export(&path, &copy).is_err());
        assert_eq!(std::fs::read(&copy).unwrap(), b"kept");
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
        import(&mut dest, &path, &account("claude:a:o"), false).unwrap();
        assert_eq!(rollovers(&dest, "claude:a:o"), 1);
    }

    #[test]
    fn a_source_without_a_history_or_an_owner_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut dest = Storage::open_in_memory().unwrap();
        let into = account("claude:a:o");
        let mut refusal = |path: &Path| {
            import(&mut dest, path, &into, false)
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
        assert!(refusal(&two).contains("whose the history of claude:second is"));
        assert!(dest.accounts().unwrap().is_empty());
    }

    /// Several accounts at once, all or none, each under the id it is given.
    #[test]
    fn every_account_of_a_source_is_imported_together() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        record(&mut Storage::open(&path).unwrap(), "claude:second");
        let recorded = Storage::accounts_recorded_in(&path).unwrap();
        assert_eq!(
            recorded,
            [account("claude:default"), account("claude:second")]
        );
        let targets = [
            (recorded[0].id.clone(), account("claude:a:o")),
            (recorded[1].id.clone(), recorded[1].clone()),
        ];
        let mut dest = Storage::open_in_memory().unwrap();
        // The second account's polls are here as someone else's.
        let into_other = [
            targets[0].clone(),
            (recorded[1].id.clone(), account("claude:x")),
        ];
        dest.import_history(&path, &into_other, &HistoryRange::default(), false)
            .unwrap();
        dest.merge_account(&AccountId::from("claude:a:o"), &account("claude:x"))
            .unwrap();
        assert!(dest
            .import_history(&path, &targets, &HistoryRange::default(), false)
            .is_err());

        let mut dest = Storage::open_in_memory().unwrap();
        let done = dest
            .import_history(&path, &targets, &HistoryRange::default(), false)
            .unwrap();
        assert_eq!(done.iter().map(|t| t.added).collect::<Vec<_>>(), [3, 3]);
        for id in ["claude:a:o", "claude:second"] {
            let extent = dest.extent(&AccountId::from(id)).unwrap();
            assert_eq!((extent.polls, extent.snapshots), (3, 2), "{id}");
            assert_eq!(rollovers(&dest, id), 1, "{id}");
        }
        let again = dest
            .import_history(&path, &targets, &HistoryRange::default(), false)
            .unwrap();
        assert!(again.iter().all(|t| t.added == 0));

        // Two of them may turn out to be one account.
        let mut dest = Storage::open_in_memory().unwrap();
        let one = account("claude:second");
        let targets = targets.map(|(from, _)| (from, one.clone()));
        let done = dest
            .import_history(&path, &targets, &HistoryRange::default(), false)
            .unwrap();
        assert_eq!(done.iter().map(|t| t.added).collect::<Vec<_>>(), [3, 3]);
        assert_eq!(dest.extent(&one.id).unwrap().polls, 6);
    }

    #[test]
    fn a_history_never_crosses_providers() {
        let dir = tempfile::tempdir().unwrap();
        let path = source(dir.path());
        let mut dest = Storage::open_in_memory().unwrap();
        record(&mut dest, "claude:old");
        let other = Account {
            provider: "other".into(),
            ..account("other:a")
        };
        assert!(import(&mut dest, &path, &other, false).is_err());
        let old = AccountId::from("claude:old");
        assert!(dest.merge_account(&old, &other).is_err());
        assert_eq!(dest.extent(&old).unwrap().polls, 3);
        assert_eq!(dest.accounts().unwrap().len(), 1);
    }

    #[test]
    fn a_merge_that_fails_midway_changes_nothing() {
        let mut storage = Storage::open_in_memory().unwrap();
        record(&mut storage, "claude:default");
        storage
            .conn
            .execute_batch(
                "CREATE TRIGGER stuck BEFORE UPDATE ON window_rollover
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        let old = AccountId::from("claude:default");
        assert!(storage.merge_account(&old, &account("claude:a:o")).is_err());
        assert_eq!(storage.extent(&old).unwrap().polls, 3);
        assert_eq!(storage.accounts().unwrap(), [account("claude:default")]);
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

    /// Hour `hour` of a made-up history.
    fn at(hour: i64) -> DateTime<Utc> {
        millis_to_ts(1_785_000_000_000) + chrono::Duration::hours(hour)
    }

    fn hours(from: Option<i64>, until: Option<i64>) -> HistoryRange {
        HistoryRange {
            from: from.map(at),
            until: until.map(at),
        }
    }

    /// A successful poll at each `(hour, used, reset hour)`, with the rollovers
    /// the daemon would have detected.
    fn readings(path: &Path, polls: &[(i64, f64, Option<i64>)]) {
        let mut storage = Storage::open(path).unwrap();
        storage.upsert_account(&account("claude:default")).unwrap();
        let mut prev: Option<(DateTime<Utc>, Vec<QuotaWindow>)> = None;
        for (hour, used, reset) in polls {
            let windows = vec![QuotaWindow {
                id: WindowId::from("weekly"),
                label: "Weekly".into(),
                scope: WindowScope::AccountWide,
                reset_kind: ResetKind::Rolling(Duration::from_secs(7 * 86_400)),
                unit: QuotaUnit::Percent,
                used: *used,
                limit: Some(100.0),
                reset_at: reset.map(at),
            }];
            let outcome = PollOutcome::Success {
                windows: windows.clone(),
            };
            let mut e = event("claude:default", outcome);
            e.ts = at(*hour);
            e.id = PollId(ulid::Ulid::from_parts(
                e.ts.timestamp_millis() as u64,
                ulid::Ulid::new().random(),
            ));
            let rollovers = prev.as_ref().map_or_else(Vec::new, |(ts, before)| {
                crate::rollover::detect(&e.account, before, &windows, e.id, Some(*ts), e.ts)
            });
            storage.record_poll(&e, &windows, &rollovers).unwrap();
            prev = Some((e.ts, windows));
        }
    }

    /// One account, another from hour 2 to hour 4, and the first again, whose
    /// week then ends on schedule.
    const MIXED: [(i64, f64, Option<i64>); 7] = [
        (0, 40.0, Some(100)),
        (1, 41.0, Some(100)),
        (2, 5.0, Some(60)),
        (3, 6.0, Some(60)),
        (4, 42.0, Some(100)),
        (5, 43.0, Some(100)),
        (101, 1.0, Some(268)),
    ];

    fn switches(path: &Path, range: &HistoryRange) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
        let account = AccountId::from("claude:default");
        Storage::likely_switches(path, &account, &WindowId::from("weekly"), range)
            .unwrap()
            .into_iter()
            .map(|s| (s.before.ts, s.after.ts))
            .collect()
    }

    fn import_range(
        dest: &mut Storage,
        path: &Path,
        into: &str,
        range: &HistoryRange,
    ) -> Result<Transfer, StorageError> {
        let targets = [(AccountId::from("claude:default"), account(into))];
        Ok(dest.import_history(path, &targets, range, false)?.remove(0))
    }

    /// Every rollover recorded for `id`, by the hour it was seen at.
    fn rollover_times(storage: &Storage, id: &str) -> Vec<DateTime<Utc>> {
        storage
            .rollovers(&AccountId::from(id), None, at(-1), at(1000))
            .unwrap()
            .into_iter()
            .map(|r| r.observed_at)
            .collect()
    }

    #[test]
    fn a_mixed_history_is_split_without_the_resets_between_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        readings(&path, &MIXED);
        let mut dest = Storage::open_in_memory().unwrap();

        let parts = [
            ("claude:a:o", hours(None, Some(2)), (2, 0)),
            ("claude:b:o", hours(Some(2), Some(4)), (2, 1)),
            ("claude:a:o", hours(Some(4), None), (3, 1)),
        ];
        for (into, range, expected) in &parts {
            let done = import_range(&mut dest, &path, into, range).unwrap();
            assert_eq!((done.added, done.omitted_rollovers), *expected, "{range:?}");
            assert_eq!(done.extent.polls, done.extent.snapshots);
            let again = import_range(&mut dest, &path, into, range).unwrap();
            assert_eq!((again.added, again.extent), (0, done.extent));
        }
        let extent = |id| dest.extent(&AccountId::from(id)).unwrap();
        assert_eq!(extent("claude:a:o").polls, 5);
        assert_eq!(extent("claude:b:o").polls, 2);
        assert_eq!(
            rollover_times(&dest, "claude:a:o"),
            [at(101)],
            "the real reset stays, the switch back does not"
        );
        assert!(rollover_times(&dest, "claude:b:o").is_empty());

        // The whole of it, imported as one, keeps all three.
        let mut whole = Storage::open_in_memory().unwrap();
        let done = import_range(&mut whole, &path, "claude:x", &HistoryRange::default()).unwrap();
        assert_eq!((done.added, done.omitted_rollovers), (7, 0));
        assert_eq!(rollover_times(&whole, "claude:x"), [at(2), at(4), at(101)]);
    }

    /// Rows older than the column that says what they were compared with.
    #[test]
    fn a_rollover_without_a_recorded_predecessor_is_judged_by_the_poll_before() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        readings(&path, &MIXED);
        Connection::open(&path)
            .unwrap()
            .execute_batch("UPDATE window_rollover SET prev_observed_at = NULL")
            .unwrap();
        let mut dest = Storage::open_in_memory().unwrap();
        let range = hours(Some(4), None);
        let done = import_range(&mut dest, &path, "claude:a:o", &range).unwrap();
        assert_eq!((done.added, done.omitted_rollovers), (3, 1));
        assert_eq!(rollover_times(&dest, "claude:a:o"), [at(101)]);
    }

    /// Only the polls asked for count as someone else's.
    #[test]
    fn a_part_is_refused_only_for_polls_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        readings(&path, &MIXED);
        let mut dest = Storage::open_in_memory().unwrap();
        import_range(&mut dest, &path, "claude:a:o", &hours(None, Some(2))).unwrap();
        let overlapping = hours(Some(1), Some(4));
        let err = import_range(&mut dest, &path, "claude:b:o", &overlapping).unwrap_err();
        assert!(err.to_string().starts_with("1 of these polls"), "{err}");
        assert_eq!(dest.accounts().unwrap().len(), 1);
        import_range(&mut dest, &path, "claude:b:o", &hours(Some(2), Some(4))).unwrap();
    }

    #[test]
    fn a_range_takes_only_the_accounts_with_polls_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        readings(&path, &MIXED);
        // Recorded now, long after the others.
        record(&mut Storage::open(&path).unwrap(), "claude:second");
        let targets = [
            (AccountId::from("claude:default"), account("claude:a:o")),
            (AccountId::from("claude:second"), account("claude:second")),
        ];
        let mut dest = Storage::open_in_memory().unwrap();
        let mut run = |range| dest.import_history(&path, &targets, &range, false);
        let err = run(hours(Some(6), Some(7))).unwrap_err();
        assert!(err.to_string().contains("no polls"), "{err}");
        let done = run(hours(None, Some(2))).unwrap();
        assert_eq!(done.iter().map(|t| t.added).collect::<Vec<_>>(), [2, 0]);
        assert_eq!(dest.accounts().unwrap(), [account("claude:a:o")]);
    }

    #[test]
    fn a_reset_that_moves_before_it_is_due_is_a_likely_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        readings(&path, &MIXED);
        assert_eq!(
            switches(&path, &HistoryRange::default()),
            [(at(1), at(2)), (at(3), at(4))]
        );
        // A boundary already declared is not reported again.
        assert_eq!(switches(&path, &hours(None, Some(4))), [(at(1), at(2))]);
        assert!(switches(&path, &hours(Some(4), None)).is_empty());
    }

    #[test]
    fn what_one_account_does_is_not_a_likely_switch() {
        let dir = tempfile::tempdir().unwrap();
        for (name, polls) in [
            // Due, then idle until the next week starts at another hour.
            ("idle", vec![(0, 90.0, Some(10)), (30, 1.0, Some(198))]),
            // The same schedule, a week early.
            ("early", vec![(0, 90.0, Some(10)), (1, 0.0, Some(178))]),
            ("collapsed", vec![(0, 90.0, Some(10)), (1, 0.0, Some(10))]),
            ("unpublished", vec![(0, 90.0, None), (1, 0.0, Some(10))]),
        ] {
            let path = dir.path().join(name);
            readings(&path, &polls);
            assert!(
                switches(&path, &HistoryRange::default()).is_empty(),
                "{name}"
            );
        }
        // Drift within the tolerance, on either side of a whole week.
        let reading = |reset_at| SwitchReading {
            ts: at(0),
            used: 1.0,
            reset_at,
        };
        for minutes in [-1, 1, 7 * 24 * 60 - 1, 7 * 24 * 60 + 1] {
            let moved = at(100) + chrono::Duration::minutes(minutes);
            assert_eq!(
                LikelySwitch::between(reading(at(100)), reading(moved)),
                None,
                "{minutes}"
            );
        }
        // Another account need not have used a different share of its week.
        assert!(LikelySwitch::between(reading(at(100)), reading(at(90))).is_some());
    }

    /// The polls in between may be either account's, so the first of them is
    /// the earliest point of the switch: also where the weekly window itself
    /// is missing, but not where the poll failed.
    #[test]
    fn a_switch_is_found_across_readings_without_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        readings(
            &path,
            &[
                (-1, 39.0, None),
                (0, 40.0, Some(100)),
                (1, 0.0, Some(100)),
                (2, 0.0, None),
                (3, 0.0, None),
                (4, 1.0, Some(170)),
                (5, 41.0, Some(100)),
            ],
        );
        let db = Connection::open(&path).unwrap();
        let hour = |hour| ts_to_millis(at(hour));
        db.execute(
            "UPDATE poll_event SET error = 'timeout' WHERE ts = ?1",
            [hour(1)],
        )
        .unwrap();
        db.execute(
            "DELETE FROM quota_snapshot
             WHERE poll_id IN (SELECT id FROM poll_event WHERE ts IN (?1, ?2))",
            [hour(1), hour(2)],
        )
        .unwrap();
        let found: Vec<_> = Storage::likely_switches(
            &path,
            &AccountId::from("claude:default"),
            &WindowId::from("weekly"),
            &HistoryRange::default(),
        )
        .unwrap()
        .into_iter()
        .map(|s| (s.before.ts, s.earliest, s.unclear, s.after.ts))
        .collect();
        assert_eq!(found, [(at(0), at(2), 2, at(4)), (at(4), at(5), 0, at(5))]);
    }
}
