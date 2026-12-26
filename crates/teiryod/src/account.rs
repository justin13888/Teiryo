//! `teiryod account`: signing in to accounts, and moving their history.
//!
//! Commands of the daemon's binary rather than requests to a running daemon:
//! signing in needs a terminal, and the daemon must not need one. Logins are
//! files the daemon looks at again every so often, so adding, renaming and
//! removing work while it runs. Moving history rewrites what a running daemon
//! holds in memory, so that needs it stopped, and keeps it stopped by holding
//! its instance lock.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context};
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use teiryo_core::{Account, AccountId, HistoryExtent, Storage, Transfer};
use teiryo_providers::claude::login::SignIn;
use teiryo_providers::claude::store::{AccountStore, Identity};
use teiryo_providers::claude::{ClaudeAdapter, PROVIDER_ID};

use crate::paths::{instance_lock, Paths};

/// `teiryod account --help`.
pub const HELP: &str = "\
Manage the Claude accounts teiryod polls

Usage: teiryod account <COMMAND>

Commands:
  add [--label NAME] [--email EMAIL] [--account ACCOUNT]
          Sign in to an account in the browser (runs `claude auth login`), or
          renew the login of one that was added before. With --account, any
          other account is refused
  ls      List the accounts, when their logins end, and their history
  label ACCOUNT NAME
          Rename an account
  rm ACCOUNT
          Delete an account's login and stop polling it. Its history stays
  import DIR [--into ACCOUNT] [--label NAME] [--dry-run]
          Import the teiryo.db in DIR, as the account its identity.json names
  merge FROM INTO
          Move all history of one account to another

ACCOUNT is an id or a label that `ls` shows. `import` and `merge` need teiryod
stopped.";

/// One parsed `teiryod account` command line.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Add {
        label: Option<String>,
        email: Option<String>,
        account: Option<String>,
    },
    List,
    Label {
        account: String,
        name: String,
    },
    Remove {
        account: String,
    },
    Import {
        dir: PathBuf,
        into: Option<String>,
        label: Option<String>,
        dry_run: bool,
    },
    Merge {
        from: String,
        into: String,
    },
}

/// A command line split into operands and the options it was allowed.
struct Split {
    operands: Vec<OsString>,
    options: BTreeMap<&'static str, String>,
}

/// Split `args`, accepting the options in `valued`, which take a value, and in
/// `plain`, which do not.
fn split(
    args: impl IntoIterator<Item = OsString>,
    valued: &[&'static str],
    plain: &[&'static str],
) -> Result<Split, String> {
    let mut operands = Vec::new();
    let mut options = BTreeMap::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let Some(text) = arg.to_str().filter(|text| text.starts_with('-')) else {
            operands.push(arg);
            continue;
        };
        let (name, inline) = match text.split_once('=') {
            Some((name, value)) => (name, Some(value.to_owned())),
            None => (text, None),
        };
        if let Some(name) = valued.iter().find(|n| **n == name) {
            let value = match inline {
                Some(value) => value,
                None => args
                    .next()
                    .ok_or_else(|| format!("'{name}' needs a value"))?
                    .into_string()
                    .map_err(|_| format!("the value of '{name}' is not valid UTF-8"))?,
            };
            if value.trim().is_empty() {
                return Err(format!("'{name}' needs a value"));
            }
            options.insert(*name, value);
        } else if let (Some(name), None) = (plain.iter().find(|n| **n == name), inline) {
            options.insert(*name, String::new());
        } else {
            return Err(format!("unexpected argument '{text}'"));
        }
    }
    Ok(Split { operands, options })
}

/// Exactly `N` operands, as text.
fn operands<const N: usize>(given: Vec<OsString>, names: &str) -> Result<[String; N], String> {
    let texts = given
        .into_iter()
        .map(|o| o.into_string().map_err(|_| "not valid UTF-8".to_owned()))
        .collect::<Result<Vec<_>, _>>()?;
    match <[String; N]>::try_from(texts) {
        Ok(texts) if texts.iter().all(|t| !t.trim().is_empty()) => Ok(texts),
        _ if N == 0 => Err("this command takes no arguments".into()),
        _ => Err(format!("this command takes {names}")),
    }
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.into_iter().peekable();
    let Some(command) = args.next() else {
        return Err("a command is needed".into());
    };
    let rest: Vec<OsString> = args.collect();
    let asks_help = |arg: &OsString| arg == "-h" || arg == "--help";
    if asks_help(&command) || rest.iter().any(asks_help) {
        return Ok(Command::Help);
    }
    match command.to_str() {
        Some("add") => {
            let mut s = split(rest, &["--label", "--email", "--account"], &[])?;
            let [] = operands(s.operands, "")?;
            Ok(Command::Add {
                label: s.options.remove("--label"),
                email: s.options.remove("--email"),
                account: s.options.remove("--account"),
            })
        }
        Some("ls") => {
            let [] = operands(split(rest, &[], &[])?.operands, "")?;
            Ok(Command::List)
        }
        Some("label") => {
            let [account, name] = operands(split(rest, &[], &[])?.operands, "ACCOUNT NAME")?;
            Ok(Command::Label { account, name })
        }
        Some("rm") => {
            let [account] = operands(split(rest, &[], &[])?.operands, "ACCOUNT")?;
            Ok(Command::Remove { account })
        }
        Some("import") => {
            let mut s = split(rest, &["--into", "--label"], &["--dry-run"])?;
            // A path, so taken as given rather than as text.
            let (Some(dir), true) = (s.operands.pop(), s.operands.is_empty()) else {
                return Err("this command takes DIR".into());
            };
            Ok(Command::Import {
                dir: dir.into(),
                into: s.options.remove("--into"),
                label: s.options.remove("--label"),
                dry_run: s.options.contains_key("--dry-run"),
            })
        }
        Some("merge") => {
            let [from, into] = operands(split(rest, &[], &[])?.operands, "FROM INTO")?;
            Ok(Command::Merge { from, into })
        }
        _ => Err(format!("no command '{}'", command.to_string_lossy())),
    }
}

/// Run `teiryod account` with `args`, those after the word `account`, and
/// return the exit status.
pub fn main(args: impl IntoIterator<Item = OsString>) -> i32 {
    let command = match parse(args) {
        Ok(command) => command,
        Err(message) => {
            eprintln!(
                "teiryod account: {message}\n\n\
                 For more information, try 'teiryod account --help'."
            );
            return 2;
        }
    };
    let ran = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("building the runtime")
        .and_then(|runtime| runtime.block_on(run(command)));
    match ran {
        Ok(output) => {
            println!("{output}");
            0
        }
        Err(e) => {
            eprintln!("teiryod account: {e:#}");
            1
        }
    }
}

async fn run(command: Command) -> anyhow::Result<String> {
    if command == Command::Help {
        return Ok(HELP.to_owned());
    }
    let paths = Paths::resolve().context("resolving XDG paths")?;
    let adapter = ClaudeAdapter::new();
    // Held until the command is done, before the database is opened.
    let _stopped = match command {
        Command::Import { .. } | Command::Merge { .. } => Some(daemon_stopped(&paths.socket)?),
        _ => None,
    };
    let mut storage = Storage::open(&paths.db).context("opening the database")?;
    let store = adapter.store();
    match command {
        Command::Help => unreachable!("answered above"),
        Command::Add {
            label,
            email,
            account,
        } => {
            let expected = account
                .map(|name| resolve(&name, &known(store, &storage)?))
                .transpose()?
                .map(|account| account.id);
            if let Some(id) = &expected {
                if Identity::from_account_id(id).is_none() {
                    bail!(
                        "{id} is a history without a known account, so no sign-in can match \
                         it; add the account without --account, then merge the history into it"
                    );
                }
            }
            let done = adapter
                .sign_in(SignIn {
                    program: None,
                    email,
                    expected,
                    label,
                })
                .await?;
            let Account { id, label, .. } = done.account;
            let verb = if done.replaced { "Renewed" } else { "Added" };
            let mut out = format!("{verb} {label}\n  {id}");
            if let Some(ends) = store.login_ends_at(&id) {
                write!(out, "\n  The login ends on {}", date(ends))?;
            }
            let extent = storage.extent(&id)?;
            if extent.polls > 0 {
                write!(out, "\n  Goes on from its {}", describe(&extent))?;
            }
            out.push_str("\nA running teiryod polls it within about 30 seconds.");
            Ok(out)
        }
        Command::List => list(store, &storage),
        Command::Label { account, name } => {
            let account = resolve(&account, &known(store, &storage)?)?;
            if store.contains(&account.id) {
                store.set_label(&account.id, &name).await?;
            }
            let out = format!("Renamed {} to {name}", account.label);
            storage.upsert_account(&Account {
                label: name,
                ..account
            })?;
            Ok(out)
        }
        Command::Remove { account } => {
            let account = resolve(&account, &known(store, &storage)?)?;
            store.remove(&account.id).await?;
            // Known by its label from here on, as an account with a history.
            storage.upsert_account(&account)?;
            Ok(format!(
                "Deleted teiryo's copy of the login of {}; Anthropic was not told to end it. \
                 Its history stays",
                account.label
            ))
        }
        Command::Import {
            dir,
            into,
            label,
            dry_run,
        } => {
            let into = import_target(&dir, into, label.as_deref(), &known(store, &storage)?)?;
            let done = import(&mut storage, &dir, &into, dry_run)?;
            if let (Some(_), false) = (label, dry_run) {
                storage.upsert_account(&into)?;
                if store.contains(&into.id) {
                    store.set_label(&into.id, &into.label).await?;
                }
            }
            Ok(imported(&done, &into, dry_run) + if dry_run { "" } else { START_AGAIN })
        }
        Command::Merge { from, into } => {
            let known = known(store, &storage)?;
            let (from, into) = (resolve(&from, &known)?, resolve(&into, &known)?);
            if store.contains(&from.id) {
                bail!(
                    "{} still has a login, and would come back; delete that first with \
                     `teiryod account rm`",
                    from.label
                );
            }
            let done = storage.merge_account(&from.id, &into)?;
            Ok(format!(
                "Moved {} from {} to {}\n  {}{START_AGAIN}",
                describe(&done.extent),
                from.label,
                into.label,
                into.id
            ))
        }
    }
}

/// Said after a command that needed the daemon stopped.
const START_AGAIN: &str = "\nteiryod is still stopped: open teiryo, or run \
                           `systemctl --user start teiryod` if it is a service";

/// Take the daemon's instance lock, so that none runs or starts meanwhile.
fn daemon_stopped(socket: &Path) -> anyhow::Result<std::fs::File> {
    instance_lock(socket)
        .context("taking the daemon's lock")?
        .ok_or_else(|| {
            anyhow!(
                "teiryod is running; quit every teiryo, then stop it with \
                 `systemctl --user stop teiryod` or `pkill -x -u $USER teiryod`"
            )
        })
}

/// Every account with a login or a history. A login's label wins: that is the
/// one the daemon goes by.
fn known(store: &AccountStore, storage: &Storage) -> anyhow::Result<Vec<Account>> {
    let mut accounts = store.list()?;
    for account in storage.accounts()? {
        if !accounts.iter().any(|a| a.id == account.id) {
            accounts.push(account);
        }
    }
    Ok(accounts)
}

/// The account called `name`, by its id or else by its label.
fn resolve(name: &str, known: &[Account]) -> anyhow::Result<Account> {
    if let Some(account) = known.iter().find(|a| a.id.0 == name) {
        return Ok(account.clone());
    }
    let mut named = known.iter().filter(|a| a.label == name);
    match (named.next(), named.next()) {
        (Some(account), None) => Ok(account.clone()),
        (None, _) => bail!("no account '{name}'; `teiryod account ls` lists them"),
        (Some(_), Some(_)) => bail!("several accounts are labelled '{name}'; give an id"),
    }
}

/// `identity.json`: whose history a folder holds. The field names are those of
/// `oauthAccount` in Claude Code's own `~/.claude.json`, where it comes from.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityFile {
    account_uuid: Option<String>,
    organization_uuid: Option<String>,
    email_address: Option<String>,
}

/// The account to import the history in `dir` as.
fn import_target(
    dir: &Path,
    into: Option<String>,
    label: Option<&str>,
    known: &[Account],
) -> anyhow::Result<Account> {
    let (id, email) = match into {
        Some(name) => match resolve(&name, known) {
            Ok(account) => (account.id, None),
            // An id nobody has yet is how a history without a known owner gets
            // one, to be merged into the right account later.
            Err(e) => match name.strip_prefix(&format!("{PROVIDER_ID}:")) {
                Some(rest) if !rest.is_empty() => (AccountId(name), None),
                _ => return Err(e),
            },
        },
        None => {
            let path = dir.join("identity.json");
            let hint = "; name the account with --into";
            let bytes = std::fs::read(&path)
                .with_context(|| format!("reading {}{hint}", path.display()))?;
            let file: IdentityFile = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}{hint}", path.display()))?;
            let identity = file
                .account_uuid
                .zip(file.organization_uuid)
                .and_then(|(account, org)| Identity::new(&account, &org, file.email_address))
                .ok_or_else(|| {
                    anyhow!(
                        "{} names no account and organization UUID{hint}",
                        path.display()
                    )
                })?;
            (identity.account_id(), identity.email)
        }
    };
    let label = label
        .map(str::to_owned)
        .or_else(|| known.iter().find(|a| a.id == id).map(|a| a.label.clone()))
        .or(email)
        .unwrap_or_else(|| id.0.clone());
    Ok(Account {
        id,
        provider: PROVIDER_ID.to_owned(),
        label,
    })
}

/// Import the `teiryo.db` in `dir`, working on a copy: opening it brings its
/// schema up to date, and the original may be the only one there is.
fn import(
    storage: &mut Storage,
    dir: &Path,
    into: &Account,
    dry_run: bool,
) -> anyhow::Result<Transfer> {
    let copies = tempfile::tempdir().context("creating a temporary directory")?;
    let copy = copies.path().join("teiryo.db");
    let source = dir.join("teiryo.db");
    std::fs::copy(&source, &copy).with_context(|| format!("copying {}", source.display()))?;
    // Recent polls may still be only in the write-ahead log. The third file,
    // `-shm`, is an index of it that SQLite rebuilds.
    let wal = dir.join("teiryo.db-wal");
    if wal.exists() {
        std::fs::copy(&wal, copies.path().join("teiryo.db-wal"))
            .with_context(|| format!("copying {}", wal.display()))?;
    }
    storage
        .import_history(&copy, into, dry_run)
        .with_context(|| format!("importing {}", source.display()))
}

fn imported(done: &Transfer, into: &Account, dry_run: bool) -> String {
    let already = done.extent.polls - done.added;
    let verb = match (dry_run, done.added) {
        (_, 0) => "Already had",
        (true, _) => "Would import",
        (false, _) => "Imported",
    };
    let mut out = format!(
        "{verb} {} as {}\n  {}",
        describe(&done.extent),
        into.label,
        into.id
    );
    if already > 0 && done.added > 0 {
        let _ = write!(out, "\n  {already} of these polls are here already");
    }
    out
}

fn date(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local).format("%Y-%m-%d").to_string()
}

fn describe(extent: &HistoryExtent) -> String {
    match extent.first.zip(extent.last) {
        Some((first, last)) => format!(
            "{} polls ({} readings) from {} to {}",
            extent.polls,
            extent.snapshots,
            date(first),
            date(last)
        ),
        None => "no polls".to_owned(),
    }
}

fn list(store: &AccountStore, storage: &Storage) -> anyhow::Result<String> {
    let accounts = known(store, storage)?;
    if accounts.is_empty() {
        return Ok("No accounts yet. Add one with `teiryod account add`".to_owned());
    }
    let mut out = String::new();
    for account in accounts {
        let login = if store.contains(&account.id) {
            match store.login_ends_at(&account.id) {
                Some(ends) if ends <= Utc::now() => {
                    format!("login ended on {}; run `teiryod account add`", date(ends))
                }
                Some(ends) => format!("login ends on {}", date(ends)),
                None => "signed in; when the login ends is unknown".to_owned(),
            }
        } else {
            "archived: no login, so not polled".to_owned()
        };
        if !out.is_empty() {
            out.push('\n');
        }
        write!(
            out,
            "{}\n  {}\n  {login}\n  {}",
            account.label,
            account.id,
            describe(&storage.extent(&account.id)?)
        )?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(line: &str) -> Result<Command, String> {
        parse(line.split_whitespace().map(OsString::from))
    }

    #[test]
    fn command_lines_parse() {
        assert_eq!(
            parsed("add --label home --email=me@example.com"),
            Ok(Command::Add {
                label: Some("home".into()),
                email: Some("me@example.com".into()),
                account: None,
            })
        );
        assert_eq!(parsed("ls"), Ok(Command::List));
        assert_eq!(
            parsed("import --dry-run /x --into home"),
            Ok(Command::Import {
                dir: "/x".into(),
                into: Some("home".into()),
                label: None,
                dry_run: true,
            })
        );
        assert_eq!(
            parsed("merge a b"),
            Ok(Command::Merge {
                from: "a".into(),
                into: "b".into(),
            })
        );
        for line in ["--help", "-h", "import --help", "rm x -h"] {
            assert_eq!(parsed(line), Ok(Command::Help), "{line}");
        }
    }

    /// Nothing is guessed: these change or delete things.
    #[test]
    fn command_lines_with_anything_missing_or_extra_are_refused() {
        for line in [
            "",
            "frobnicate",
            "ls x",
            "add x",
            "add --label",
            "add --label=",
            "add --force",
            "rm",
            "rm a b",
            "rm --all",
            "label a",
            "merge a",
            "import",
            "import a b",
            "import a --dry-run=no",
        ] {
            assert!(parsed(line).is_err(), "{line:?} was accepted");
        }
    }

    fn account(id: &str, label: &str) -> Account {
        Account {
            id: AccountId::from(id),
            provider: PROVIDER_ID.into(),
            label: label.into(),
        }
    }

    #[test]
    fn an_account_is_found_by_id_first_and_by_an_unambiguous_label() {
        let known = [
            account("claude:1", "home"),
            account("claude:2", "work"),
            account("claude:3", "work"),
            account("claude:4", "claude:1"),
        ];
        assert_eq!(resolve("home", &known).unwrap().id.0, "claude:1");
        assert_eq!(resolve("claude:1", &known).unwrap().label, "home");
        assert!(resolve("work", &known).is_err());
        assert!(resolve("nope", &known).is_err());
    }

    #[test]
    fn an_import_is_labelled_by_choice_then_as_known_then_by_email() {
        let dir = tempfile::tempdir().unwrap();
        let uuid = "11111111-1111-4111-8111-111111111111";
        std::fs::write(
            dir.path().join("identity.json"),
            format!(
                r#"{{"accountUuid":"{uuid}","organizationUuid":"{uuid}","emailAddress":"me@example.com"}}"#
            ),
        )
        .unwrap();
        let id = format!("claude:{uuid}:{uuid}");
        let known = [account(&id, "home")];
        let label = |label, known: &[Account]| {
            let target = import_target(dir.path(), None, label, known).unwrap();
            assert_eq!(target.id.0, id);
            target.label
        };
        assert_eq!(label(Some("new"), &known), "new");
        assert_eq!(label(None, &known), "home");
        assert_eq!(label(None, &[]), "me@example.com");
    }

    #[test]
    fn a_folder_without_an_identity_needs_into() {
        let dir = tempfile::tempdir().unwrap();
        let target = |into: Option<&str>| {
            import_target(dir.path(), into.map(str::to_owned), None, &[])
                .map(|a| a.id.0)
                .map_err(|e| format!("{e:#}"))
        };
        assert!(target(None).unwrap_err().contains("--into"));
        // What the backup writes for a user who had logged out.
        let nulls = r#"{"accountUuid":null,"organizationUuid":null,"emailAddress":null}"#;
        std::fs::write(dir.path().join("identity.json"), nulls).unwrap();
        assert!(target(None).unwrap_err().contains("--into"));
        assert_eq!(target(Some("claude:old")).unwrap(), "claude:old");
        assert!(target(Some("claude:")).is_err());
        assert!(target(Some("typo")).is_err());
    }
}
