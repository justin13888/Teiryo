# Accounts

teiryod polls any number of accounts at once and keeps each one's history apart. It has its own logins: it neither reads nor changes the one Claude Code uses in `~/.claude`.

```bash
teiryod account add                  # sign in; repeat once per account
teiryod account ls                   # ids, labels, when each login ends, history
teiryod account label ACCOUNT NAME   # the label starts out as the email
teiryod account rm ACCOUNT           # delete the login, keep the history
```

`account rm` deletes teiryo's copy of the login but does not end the session at Anthropic; do that in your Claude account settings if the login may have leaked.

`ACCOUNT` is an id or a label. A running daemon notices each change within about 30 seconds. For a remote daemon, run these on its host.

## Signing in

`account add` runs Claude Code's own `claude auth login`, so `claude` has to be installed on that host. It works over SSH: open the printed URL anywhere and paste the code back. The browser decides which account that is, so use a private window for each. `--account ACCOUNT` refuses any account but that one.

The account is then recognised by its account and organization ids, not by its email or by which Unix user signed in. Signing in to an account that is already there renews its login and goes on with its history.

A long-lived token from `claude setup-token` is no substitute: it reportedly lacks the `user:profile` scope that reading usage and identifying the account need.

**A login ends on a fixed date.** teiryod renews the short-lived access token by itself, but no renewal moves that date. `account ls` shows it, and the TUI starts warning 7 days before. Run `teiryod account add` again before then; polling goes on without a gap.

**Before you rely on it:** Anthropic's [terms for Claude Code](https://code.claude.com/docs/en/legal-and-compliance) restrict third-party software that stores or uses Claude.ai credentials. teiryo stores these logins and uses them unattended, against an endpoint Anthropic does not document. Whether to is your decision.

## Always on

On Linux with systemd, `--service` keeps teiryod running without a TUI:

```bash
curl -fsSL https://raw.githubusercontent.com/justin13888/Teiryo/master/scripts/install.sh | sh -s -- --service
sudo loginctl enable-linger "$(id -un)"   # also from boot and after logout
```

If the installer stops because `~/.local/bin` is not on `PATH`, add it (a new login shell often does) and run the same command again, `--service` included.

The service uses the data and config directories, `TEIRYO_CLAUDE_ACCOUNTS`, `TEIRYOD_LOG`, proxy and `SSL_CERT_*` settings of the shell that installed it. Later installs keep the ones their shell does not set. To drop one, install with it set to nothing, such as `HTTPS_PROXY=`.

Stop it with `systemctl --user stop teiryod`. If a client stops the daemon instead, it is back within 30 seconds. If an open TUI started the daemon before the service did, the service waits for that one to end: quit `teiryo` and run `pkill -x -u "$USER" teiryod`.

## Importing history

`teiryod account import DIR` adds the history of another teiryo: another user's, another host's, or an old backup. `DIR` needs `teiryo.db`, and `teiryo.db-wal` if there is one. Every account in it is imported as itself, so a copy of `~/.local/share/teiryo` made with teiryod stopped is enough.

Versions that read `~/.claude` recorded any login as `claude:default`. For a history from one of those, `DIR` also needs `identity.json`, which says whose it is:

```json
{"accountUuid": "…", "organizationUuid": "…", "emailAddress": "…"}
```

To make one for user `$u`, whose Claude Code is signed in to the account that was polled:

```bash
umask 077; out=~/teiryo-export; mkdir -p "$out/$u"; h=$(getent passwd "$u" | cut -d: -f6)
sudo pkill -x -u "$u" teiryo; sudo pkill -x -u "$u" teiryod; sleep 2
sudo sh -c 'cp "$1"/.local/share/teiryo/teiryo.db* "$2"/' _ "$h" "$out/$u"
sudo python3 -I -c 'import json,sys; a=json.load(open(sys.argv[1])).get("oauthAccount") or {}; print(json.dumps({k: a.get(k) for k in ("accountUuid","organizationUuid","emailAddress")}))' "$h/.claude.json" > "$out/$u/identity.json"
sudo chown -R "$(id -un)": "$out"
```

This copies no login. Then, with teiryod stopped:

```bash
teiryod account import ~/teiryo-export/USER --dry-run
teiryod account import ~/teiryo-export/USER
systemctl --user start teiryod   # if it is a service; otherwise open teiryo
```

- The order does not matter: an account can be imported before or after it is added.
- Importing works on a copy, and importing again adds only what is missing.
- `(new here)` after an id means that no account had it before. If you expected one to, check the id before you import without `--dry-run`.
- `--into ACCOUNT` names the account of a `claude:default` history instead. It is refused when `identity.json` names a different one, or when the history already has an account id of its own.
- If `identity.json` has no ids (that user had logged out), pass `--into claude:NAME` to import under a made-up id, and `teiryod account merge claude:NAME ACCOUNT` once the account is known.
- `merge` cannot be undone. Copy `teiryo.db*` from `~/.local/share/teiryo` first if you are not sure of the account.
- An account with a history and no login is **archived**: shown last, with its last readings, and never polled.

### A history that mixes accounts

Versions that read `~/.claude` recorded every login as one account. If a user's Claude Code was ever switched to another account, that history mixes both. `import` warns where this is likely: where the weekly reset moved to another weekday or hour before it was due. It cannot see every switch, since two accounts may reset at the same time or one may show no weekly reset, and a reset that Anthropic rescheduled looks like one. So it only warns, and imports the history as asked.

**Use `--dry-run` first:** an import into the wrong account can only be undone by restoring a copy of teiryo's own `teiryo.db*`. Then import each part by itself, with the times the warning gives:

```bash
teiryod account import DIR --until 2026-03-02T09:14:05.120+01:00
teiryod account import DIR --from 2026-03-02T09:14:05.120+01:00 --until 2026-03-04T21:40:11.873+01:00 --into OTHER
teiryod account import DIR --from 2026-03-04T21:40:11.873+01:00
```

- A part starts at `--from` and ends just before `--until`, so parts that share a time share no poll. Leave one out for the beginning or the end of the history.
- An account that is not in use may show no weekly reset, so the switch may have been before the first reset that differs. The warning then also gives the first poll without a reset ("or as early as"). Use that time unless you know that the switch was later: a week that is under way normally has a reset.
- A time without an offset, such as `2026-03-02` or `2026-03-02T09:14`, is local.
- `--into` may name an account other than the one in `identity.json` here. Without it, a part is imported as that one. For an account that is not known yet, use its full id (`claude:ACCOUNT_UUID:ORGANIZATION_UUID`) or a made-up `claude:NAME`.
- Resets that were seen only against a poll before `--from` are left out. After a switch, they compare one account with another and never happened.
- A history that has an account id of its own is neither warned about nor given to another account, even in part.

## Upgrading from a version that read `~/.claude`

Those versions recorded everything as the account `claude:default`. After upgrading it is archived, and nothing is polled until you sign in:

```bash
teiryod account add
systemctl --user stop teiryod 2>/dev/null || pkill -x -u "$USER" teiryod   # after quitting teiryo
teiryod account merge claude:default ACCOUNT
systemctl --user start teiryod   # if it is a service; otherwise open teiryo
```

`merge` moves all of it to one account. If it [mixes accounts](#a-history-that-mixes-accounts), move `teiryo.db*` out of `~/.local/share/teiryo` to a folder of its own instead, with teiryod stopped, and import the parts from there, each with `--into`.
