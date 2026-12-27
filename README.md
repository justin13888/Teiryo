# Teiryo

Teiryō (定量) probes and records LLM subscription quotas for you.

A daemon (`teiryod`) polls subscription usage across LLM providers and accounts, keeps history in SQLite, and serves it over a Unix socket. A TUI (`teiryo`) shows live quota dashboards on top. See [docs/](docs/) for the architecture.

> Status (Sept 8, 2026): I'm the main user of this tool, so releases are occasional dated snapshots of `master`. You may find it useful for yourself too. Feature requests are accepted as long as they are actionable.

## Quick Start

Prebuilt binaries cover x86_64/aarch64 Linux (glibc 2.35+) and Apple-silicon macOS. The same command installs and upgrades:

```bash
curl -fsSL https://raw.githubusercontent.com/justin13888/Teiryo/master/scripts/install.sh | sh
# curl -fsSL https://raw.githubusercontent.com/justin13888/Teiryo/master/scripts/install.sh | sh -s -- --version <version>
teiryod account add   # sign in; once per Claude account (needs Claude Code installed)
teiryo
```

See [docs/accounts.md](docs/accounts.md) for several accounts, running the daemon around the clock (`--service`), and importing or moving history. **Upgrading from a version that read `~/.claude`?** Sign in as above, then [merge your old history](docs/accounts.md#upgrading-from-a-version-that-read-claude).

The installer puts `teiryo` and `teiryod` in `~/.local/bin` (or `--dir`, `$TEIRYO_INSTALL_DIR`) and restarts your daemon; other users' daemons on a shared host are left alone. Open TUIs keep running the old build until you relaunch them. If a daemon from an older version is still running anyway (an upgrade by other means, or a remote host), `teiryo` replaces it on launch.

Example version:

```console
$ teiryo -V
teiryo 2026.10.17-f78c2ce0f940
commit:   f78c2ce0f940 (2026-10-17T17:52:31+02:00)
profile:  release
rustc:    rustc 1.99.1 (58cf8f9c3 2026-10-13)
built:    2026-10-18T19:55:42Z
protocol: v11
```

To uninstall, quit `teiryo`, run `pkill -x -u "$USER" teiryod`, and delete `teiryo` and `teiryod` from the install directory. If you installed the service, first run `systemctl --user disable --now teiryod` and delete `~/.config/systemd/user/teiryod.service`. Logins and history stay in `~/.local/share/teiryo` (`teiryod account rm` deletes a login).

> [!NOTE]
> - macOS browser downloads are quarantined (binaries aren't notarized): `xattr -d com.apple.quarantine teiryo teiryod`.
> - Don't install via mise's github backend. It never restarts the daemon on upgrade, and its binaries aren't on `PATH` for the non-interactive shell `teiryo --ssh` uses.

### Remote daemon over SSH

Install (or upgrade) Teiryo on the remote host to the same version, then:

```bash
teiryo --ssh user@host
```

The host must accept key or agent login. Use `--remote-daemon PATH` if `teiryod` isn't on the remote non-interactive `PATH`, and `--ssh-command CMD` (or `$TEIRYO_SSH`) for another ssh client.

## Development

Prerequisites: [rustup](https://rustup.rs), [mise](https://mise.jdx.dev), and a C compiler (SQLite is built from source).

```bash
mise install   # pinned tools
hk install     # git hooks
mise run tui   # run the TUI (spawns the daemon on demand)
```

`mise run install` / `mise run uninstall` build from source into `~/.cargo/bin` and manage the daemon. See `mise tasks` for the rest.

Releases: `mise run release` tags `origin/master`'s head as a signed release once CI is green; the release workflow builds and publishes the archives.

## License

MIT
