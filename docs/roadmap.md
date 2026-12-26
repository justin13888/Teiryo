# Roadmap

## MVP (v1)

- `teiryod` + `teiryo` + the Claude adapter — single provider, but the account/window model is multi-provider and multi-account from the first line of code.
- SQLite storage and the **full** `Request`/`Response` set — it is the same complexity whether one or five accounts use it.
- Any number of accounts, each signed in to with `teiryod account add` — see [accounts.md](accounts.md).
- One TUI view: a live quota dashboard with a tabbed Trend/Activity/Health detail pane and three overlays (help, shutdown confirmation, settings). No screen stack.
- Settings are readable and editable from the TUI over the protocol, and `config.toml` hot-reloads — see [architecture.md](architecture.md).

## Deferred (post-MVP)

- Second provider adapter (ChatGPT).
- Notifications outside the TUI, e.g. for a login about to end.
- Encrypting stored logins at rest; they are 0600 files, like Claude Code's own on Linux.
- Config-file `[[account]]` entries for providers that cannot be auto-discovered.
- `ResetKind` fixed-calendar variant — add only when a provider actually needs it.
- Exact TLS-stack fingerprint (JA3) match — accepted gap in v1.
- Protocol backward-compatibility negotiation — the v1 handshake only fails loudly on mismatch.

## Open research items

Require direct inspection of the installed CLI/client, not an architecture call:

- The exact low-cost endpoint each provider's real client hits for usage/rate-limit data, and its header/UA fingerprint.
- ChatGPT's credential model (session cookie vs. token) and whether it is locally readable at all or needs an interactive `teiryo auth chatgpt` login flow.
