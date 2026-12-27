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
use teiryo_core::{Account, AccountId, HistoryExtent, HistoryRange, Storage, Transfer};
use teiryo_providers::claude::login::SignIn;
use teiryo_providers::claude::store::{AccountStore, Identity};
use teiryo_providers::claude::{ClaudeAdapter, PROVIDER_ID};

use crate::paths::{history_lock, instance_lock, HistoryUse, Paths};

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
          Import the teiryo.db in DIR: each account in it as itself, and one
          recorded before accounts had ids as the one identity.json names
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
        Command::Import { .. } | Command::Merge { .. } => Some(daemon_stopped(&paths)?),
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
            let known = known(store, &storage)?;
            let copy = Copied::of(&dir)?;
            let context = || format!("importing {}", dir.join("teiryo.db").display());
            let recorded = Storage::accounts_recorded_in(&copy.database).with_context(context)?;
            let targets =
                import_targets(&dir, &recorded, into.as_deref(), label.as_deref(), &known)?;
            let done = storage
                .import_history(&copy.database, &targets, &HistoryRange::default(), dry_run)
                .with_context(context)?;
            if let (Some(_), false) = (label, dry_run) {
                for (_, into) in &targets {
                    storage.upsert_account(into)?;
                    if store.contains(&into.id) {
                        store.set_label(&into.id, &into.label).await?;
                    }
                }
            }
            let mut out: Vec<_> = done
                .iter()
                .zip(&targets)
                .map(|(done, (_, into))| {
                    let new = !known.iter().any(|a| a.id == into.id);
                    imported(done, into, new, dry_run)
                })
                .collect();
            if !dry_run {
                out.push(START_AGAIN.trim_start().to_owned());
            }
            Ok(out.join("\n"))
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

/// Take the locks a daemon holds, so that none runs or starts meanwhile. Two
/// of them: which instance lock a process looks at depends on its
/// `XDG_RUNTIME_DIR`, which a shell from `su` does not have, while the one
/// beside the database is the same for everyone who would open it.
fn daemon_stopped(paths: &Paths) -> anyhow::Result<[std::fs::File; 2]> {
    let running = || {
        anyhow!(
            "teiryod is running; quit every teiryo, then stop it with \
             `systemctl --user stop teiryod` or `pkill -x -u $USER teiryod`"
        )
    };
    let instance = instance_lock(&paths.socket)
        .context("taking the daemon's lock")?
        .ok_or_else(running)?;
    let history = history_lock(&paths.history_lock, HistoryUse::Alone)
        .context("taking the history's lock")?
        .ok_or_else(running)?;
    Ok([instance, history])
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

/// The id every login was recorded under before accounts were told apart.
const BEFORE_IDS: &str = "claude:default";

/// Whose login `dir`'s `identity.json` names; `None` if there is no such file
/// or it leaves an id out.
fn identity_in(dir: &Path) -> anyhow::Result<Option<Identity>> {
    let path = dir.join("identity.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let file: IdentityFile =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    Ok(file
        .account_uuid
        .zip(file.organization_uuid)
        .and_then(|(account, org)| Identity::new(&account, &org, file.email_address)))
}

/// The id `--into name` means.
fn into_id(name: &str, dir: &Path, known: &[Account]) -> anyhow::Result<AccountId> {
    let id = match resolve(name, known) {
        Ok(account) => account.id,
        // An id nobody has yet is how a history without a known owner gets
        // one, to be merged into the right account later. One that looks like
        // a real account's must be one: anything else is a typing error.
        Err(e) => match name.strip_prefix(&format!("{PROVIDER_ID}:")) {
            Some(rest) if !rest.is_empty() => {
                let id = AccountId(name.to_owned());
                if rest.contains(':') && Identity::from_account_id(&id).is_none() {
                    bail!("'{name}' is not an account id; `teiryod account ls` lists them");
                }
                id
            }
            _ => return Err(e),
        },
    };
    // An import into the wrong account cannot be taken back.
    if Identity::from_account_id(&id).is_some() {
        if let Some(named) = identity_in(dir)?.filter(|named| named.account_id() != id) {
            bail!(
                "{} says this is the history of {}{}, not {id}; if it is wrong, delete it \
                 and try again",
                dir.join("identity.json").display(),
                named.account_id(),
                named
                    .email
                    .map_or_else(String::new, |email| format!(" ({email})")),
            );
        }
    }
    Ok(id)
}

/// What each account `recorded` in `dir`'s database is imported as.
///
/// An account is itself wherever its history goes, except under the one id
/// that once stood for any login: `identity.json` says whose that was.
/// `into` overrides that, and names the owner of a history of one account
/// whatever it was recorded as.
fn import_targets(
    dir: &Path,
    recorded: &[Account],
    into: Option<&str>,
    label: Option<&str>,
    known: &[Account],
) -> anyhow::Result<Vec<(AccountId, Account)>> {
    let unnamed = |account: &Account| account.id.0 == BEFORE_IDS;
    let alone = recorded.len() == 1;
    if into.is_some() && !alone && !recorded.iter().any(unnamed) {
        bail!("this is the history of several accounts, each with its own id; leave --into out");
    }
    if label.is_some() && !alone {
        bail!(
            "this is the history of several accounts, so --label fits none; rename them later \
             with `teiryod account label`"
        );
    }
    let mut targets = Vec::new();
    for from in recorded {
        // Recorded under a sign-in's own id, so whose it is is known.
        if let (Some(name), true, Some(_)) = (into, alone, Identity::from_account_id(&from.id)) {
            if into_id(name, dir, known)? != from.id {
                bail!(
                    "this history was recorded as {} ({}), not {name}; leave --into out",
                    from.id,
                    from.label
                );
            }
        }
        let (id, own_label) = match into {
            Some(name) if alone || unnamed(from) => (into_id(name, dir, known)?, None),
            _ if unnamed(from) => {
                let identity = identity_in(dir)?.ok_or_else(|| {
                    anyhow!(
                        "{} names no account and organization UUID; name the account with --into",
                        dir.join("identity.json").display()
                    )
                })?;
                (identity.account_id(), identity.email)
            }
            _ => (from.id.clone(), Some(from.label.clone())),
        };
        let label = label
            .map(str::to_owned)
            .or_else(|| known.iter().find(|a| a.id == id).map(|a| a.label.clone()))
            .or(own_label)
            .unwrap_or_else(|| id.0.clone());
        let account = Account {
            id,
            provider: PROVIDER_ID.to_owned(),
            label,
        };
        targets.push((from.id.clone(), account));
    }
    Ok(targets)
}

/// A copy of a folder's database to work on: opening it brings its schema up
/// to date, and the original may be the only one there is.
struct Copied {
    database: PathBuf,
    /// Deleted with this.
    _dir: tempfile::TempDir,
}

impl Copied {
    fn of(dir: &Path) -> anyhow::Result<Self> {
        let copies = tempfile::tempdir().context("creating a temporary directory")?;
        let copy = |name: &str| {
            let source = dir.join(name);
            std::fs::copy(&source, copies.path().join(name))
                .with_context(|| format!("copying {}", source.display()))
        };
        copy("teiryo.db")?;
        // Recent polls may still be only in the write-ahead log. The third
        // file, `-shm`, is an index of it that SQLite rebuilds.
        if dir.join("teiryo.db-wal").exists() {
            copy("teiryo.db-wal")?;
        }
        Ok(Self {
            database: copies.path().join("teiryo.db"),
            _dir: copies,
        })
    }
}

/// `new` is whether nothing here had the account before.
fn imported(done: &Transfer, into: &Account, new: bool, dry_run: bool) -> String {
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
    if new {
        out.push_str(" (new here)");
    }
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
            let old = [account(BEFORE_IDS, "default")];
            let targets = import_targets(dir.path(), &old, None, label, known).unwrap();
            let [(from, target)] = &targets[..] else {
                panic!("one account became {}", targets.len());
            };
            assert_eq!(from.0, BEFORE_IDS);
            assert_eq!(target.id.0, id);
            target.label.clone()
        };
        assert_eq!(label(Some("new"), &known), "new");
        assert_eq!(label(None, &known), "home");
        assert_eq!(label(None, &[]), "me@example.com");
    }

    #[test]
    fn a_folder_without_an_identity_needs_into() {
        let dir = tempfile::tempdir().unwrap();
        let target = |into: Option<&str>| {
            let old = [account(BEFORE_IDS, "default")];
            import_targets(dir.path(), &old, into, None, &[])
                .map(|targets| targets[0].1.id.0.clone())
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

    const HOME: &str =
        "claude:11111111-1111-4111-8111-111111111111:11111111-1111-4111-8111-111111111111";
    const WORK: &str =
        "claude:22222222-2222-4222-8222-222222222222:22222222-2222-4222-8222-222222222222";

    fn names_home(dir: &Path) {
        let uuid = "11111111-1111-4111-8111-111111111111";
        let json = format!(r#"{{"accountUuid":"{uuid}","organizationUuid":"{uuid}"}}"#);
        std::fs::write(dir.join("identity.json"), json).unwrap();
    }

    /// A mix-up of accounts cannot be undone, so `--into` does not overrule
    /// what the folder says of itself, nor take a mistyped id for a new one.
    #[test]
    fn into_neither_contradicts_the_identity_nor_accepts_a_mistyped_id() {
        let dir = tempfile::tempdir().unwrap();
        names_home(dir.path());
        let old = [account(BEFORE_IDS, "default")];
        let known = [account(WORK, "work")];
        let target = |into: &str| {
            import_targets(dir.path(), &old, Some(into), None, &known)
                .map(|targets| targets[0].1.id.0.clone())
                .map_err(|e| format!("{e:#}"))
        };
        assert!(target("work").unwrap_err().contains(HOME));
        assert_eq!(target(HOME).unwrap(), HOME);
        assert_eq!(target("claude:unsure").unwrap(), "claude:unsure");
        assert!(target(&HOME[..HOME.len() - 1]).is_err());
        std::fs::remove_file(dir.path().join("identity.json")).unwrap();
        assert_eq!(target("work").unwrap(), WORK);
    }

    #[test]
    fn accounts_with_ids_are_imported_as_themselves() {
        let dir = tempfile::tempdir().unwrap();
        let targets = |recorded: &[Account], into, label| {
            import_targets(dir.path(), recorded, into, label, &[])
                .map(|t| {
                    t.into_iter()
                        .map(|(_, a)| (a.id.0, a.label))
                        .collect::<Vec<_>>()
                })
                .map_err(|e| format!("{e:#}"))
        };
        let pair = |id: &str, label: &str| (id.to_owned(), label.to_owned());
        let (home, work) = (account(HOME, "home"), account(WORK, "work"));
        let both = [home.clone(), work.clone()];
        assert_eq!(
            targets(&both, None, None).unwrap(),
            [pair(HOME, "home"), pair(WORK, "work")]
        );
        assert!(targets(&both, Some("claude:x"), None).is_err());
        assert!(targets(&both, None, Some("x")).is_err());
        assert_eq!(
            targets(std::slice::from_ref(&work), None, None).unwrap(),
            [pair(WORK, "work")]
        );

        let alone = |into| targets(std::slice::from_ref(&home), Some(into), None);
        assert!(alone(WORK).unwrap_err().contains("recorded as"));
        assert!(alone("claude:unsure").is_err());
        assert_eq!(alone(HOME).unwrap(), [pair(HOME, HOME)]);

        // With one from before ids among them, that one's owner is needed.
        let mixed = [account(BEFORE_IDS, "default"), work];
        assert!(targets(&mixed, None, None).unwrap_err().contains("--into"));
        assert_eq!(
            targets(&mixed, Some("claude:x"), None).unwrap(),
            [pair("claude:x", "claude:x"), pair(WORK, "work")]
        );
        names_home(dir.path());
        assert_eq!(targets(&mixed, None, None).unwrap()[0].0, HOME);
    }
}
