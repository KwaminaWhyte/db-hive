# DB Hive

> A database client that is one native Rust binary. No WebView, no Node, no bundler.

![Version](https://img.shields.io/badge/version-0.23.3-blue)
![License](https://img.shields.io/badge/license-MIT-green)
![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Windows%20%7C%20Linux-lightgrey)

![The SQL editor with results](docs/screenshots/query-editor.png)

DB Hive connects to PostgreSQL, MySQL, SQLite, MongoDB, Redis, SQL Server and
Turso from a single window. It is built with [Slint](https://slint.dev/) on a
UI-independent Rust core, idles at 111 to 130 MB of memory, and keeps every
password in the operating system's keyring.

## Contents

- [Screenshots](#screenshots)
- [What it does](#what-it-does)
- [Supported databases](#supported-databases)
- [Install and run](#install-and-run)
- [Using it](#using-it)
- [Keyboard](#keyboard)
- [How it is built](#how-it-is-built)
- [Development](#development)
- [Security](#security)
- [Known limits](#known-limits)
- [Troubleshooting](#troubleshooting)

## Screenshots

| | |
|---|---|
| ![Saved connections with recent queries](docs/screenshots/connections.png) Saved connections, with the queries you ran last | ![Table data in the light theme](docs/screenshots/table-data-light.png) Table data, light theme |
| ![ER diagram](docs/screenshots/er-diagram.png) ER diagram with a selected table | ![Command palette](docs/screenshots/command-palette.png) Command palette |
| ![Settings, appearance](docs/screenshots/settings-appearance.png) Appearance: theme, accent and fonts per section | |

The screenshots are rendered from the app's own screens with sample data by
`crates/dbhive-slint/examples/snapshot.rs`, so they can be regenerated after a
UI change (see [Development](#development)).

## What it does

**Connections**
- Saved profiles in folders, with favourites, colour tags and environment badges.
- SSH tunnels with a password or a private key (passphrase supported).
- Passwords and API keys in the OS keyring, never in a file. A prompt appears
  when none is stored.
- A Connection Lost screen that reconnects without losing your open tabs.
- Recent queries on the start screen: pick one to connect and open it in a tab.
  It is never run for you.
- Several windows over one set of connections.

**SQL editor**
- Syntax highlighting, autocomplete across schemas, word wrap and a minimap.
- Query tabs that scroll when there are many, with a right-click menu, restored
  per connection the next time you open it.
- Stop a running query. Destructive statements ask before they run.
- History, snippets in folders, and parameterised templates.
- An AI assistant that writes SQL from a question, with your schema as context.

**Results**
- A grid for up to 50,000 rows with filter, sort, cell selection and copy.
  Number columns are right-aligned.
- Table, JSON and Text views, plus an EXPLAIN plan tree.
- Bar, Line, Area and Scatter charts from any result.
- Export to CSV or JSON.

**Tables and schema**
- A schema tree of the open database: schemas, tables, views and routines, with
  row counts. Other databases are in the picker above it, so a stray click
  cannot switch database and close your tables.
- Table inspector with structure, indexes and relations. Deep pages use keyset
  paging, so page 5,000 is as fast as page 1.
- Inline row editing. Changes are collected, reviewed as SQL, and committed in
  one transaction.
- Create and edit tables in a dialog, Create Database, and Drop Table behind a
  typed confirmation.
- Run stored procedures and functions with typed arguments.

**Design and data tools**
- ER diagram with automatic layout, relationship highlighting and SVG export.
- Schema designer and a visual query builder.
- Import CSV, TSV, TXT, XLSX and XLS through a wizard; run `.sql` files.
- SQL dump export, and backup and restore through `pg_dump`, `mysqldump`,
  `psql` and `mysql`.
- Migrations with a status view.
- Activity monitor for server sessions and the app's own query log.
- A Redis key browser: scan by pattern, filter by type, read each type, switch
  logical database.

**The app itself**
- Command palette (`Cmd/Ctrl+K`) with every action, and shortcuts you can rebind.
- Light, dark and system themes, a custom accent colour, and a font for the
  interface, the data grids and the editor.
- Plugins: sandboxed JavaScript that declares its UI as data, rendered natively.
- Update checks that tell you when a newer release exists.

## Supported databases

| Database | Status |
|---|---|
| PostgreSQL (and Supabase, Neon) | Exercised against a live server by the test suite |
| MySQL / MariaDB | Exercised against a live server by the test suite |
| SQLite | Every screen is covered by controller tests on real files |
| Redis | Key browser tested against a live server |
| SQL Server | Implemented, not yet run against a server |
| MongoDB | Implemented, not yet run against a server |
| Turso | Implemented, not yet run against a server |

## Install and run

You need a current stable [Rust toolchain](https://rustup.rs/). There is
nothing else to install.

```bash
git clone https://github.com/KwaminaWhyte/db-hive.git
cd db-hive
cargo run --release -p dbhive-slint
```

To build a binary or an app bundle:

```bash
cargo build --release -p dbhive-slint     # the binary: target/release/dbhive
./packaging/build-macos-app.sh            # macOS: assembles and signs "DB Hive.app"
```

The release profile uses fat LTO, so the first release build takes several
minutes. `cargo run -p dbhive-slint` (debug) starts much sooner and is fine
for trying it out.

Your connections, history and snippets live in the platform's application
data folder (`~/Library/Application Support/com.kwamina.db-hive/` on macOS).

## Using it

1. **Add a connection.** Press **New**, choose the driver, fill in host and
   credentials or paste a connection string, and press **Test connection**.
2. **Open it.** Click the connection. Its workspace opens on an empty query
   tab with the schema tree on the left.
3. **Run SQL.** Type a statement and press `Cmd/Ctrl+Enter`. Switch between
   Table, JSON, Text, Chart and Plan above the results.
4. **Browse a table.** Double-click it in the tree. Use **Filters**, click a
   header to sort, and double-click a cell to edit it. Review and commit your
   edits when you are ready.
5. **Switch database.** Use the picker at the top of the schema sidebar.
6. **Go back.** **Connections** in the top bar returns to the list. The
   connection stays open, and clicking it again returns to its workspace.

More detail is in [docs/user-guide.md](docs/user-guide.md).

## Keyboard

| Action | Shortcut |
|---|---|
| Command palette | `Cmd/Ctrl+K` |
| Run query | `Cmd/Ctrl+Enter` |
| Move between tabs (tab bar focused) | `Left` / `Right`, `Home` / `End` |
| Close the focused tab | `Delete` |
| Context menu on the focused tab or tree row | Menu key or `Shift+F10` |

Every command and its current shortcut is listed in the command palette and
under Settings > Keyboard Shortcuts, where each one can be rebound.

## How it is built

```
crates/dbhive-core      drivers, DDL, SSH, credentials, migrations, AI, plugins,
                        AppState, storage and the service layer. No UI types.
crates/dbhive-ui-model  view logic with no toolkit: SQL builders, validation,
                        layout, formatting, panel state machines. Unit tested.
crates/dbhive-slint     the app: .slint screens built from one kit, and one
                        controller per window over a shared AppState.
```

- **One process.** Database work runs on a shared Tokio runtime and never on
  the UI thread; results are routed back to the window that asked.
- **Logic outside the UI.** A screen draws state and reports intents. Anything
  worth testing lives in `dbhive-ui-model` or `dbhive-core`.
- **One design system.** Colours, radii and type sizes are generated from
  `tokens.rs`; screens are built only from `ui/kit/kit.slint`.
- **Safe SQL.** Every identifier goes through the driver's quoting and every
  literal through its escaping. A regression test builds a table named
  `t"; DROP TABLE users; --` in four dialects.

## Development

```bash
cargo fmt --all --check
cargo check --workspace
cargo clippy --workspace
cargo test --workspace -- --skip credentials::tests
scripts/check-ui-tokens.sh
```

The three `credentials::tests` exercise the real OS keyring, which macOS
denies to an unsigned test binary, so they are skipped as in CI.

Controller tests drive real windows against real SQLite files. The live
PostgreSQL and MySQL tests start scratch databases when the server binaries
are installed.

Render a screen without a display, then look at it:

```bash
cargo run -q -p dbhive-slint --example snapshot -- workspace-query /tmp/q.ppm 1280 800 2
sips -s format png /tmp/q.ppm --out /tmp/q.png      # macOS
```

Other aids:

- `cargo run -p dbhive-slint --example smoke -- "<connection name>"` runs the
  core paths end to end without a UI.
- `cargo run --release -p dbhive-slint --example modal_perf -- about scroll`
  with `SLINT_DEBUG_PERFORMANCE=refresh_full_speed,console` reports frame rate
  with a dialog open.
- `scripts/window-shot.sh <out.png>` captures the real GPU window.

Read [docs/ui-guidelines.md](docs/ui-guidelines.md) before changing the UI,
and [docs/plugin-development.md](docs/plugin-development.md) to write a plugin.
[docs/slint-migration/plan.md](docs/slint-migration/plan.md) records what is
built, what was verified and what is still open.

## Security

1. **Credentials** go to the OS keyring through the `keyring` crate. They are
   never written to the JSON stores, a log, a toast or a view.
2. **SQL** is built from quoted identifiers and escaped literals, never by
   concatenating user text.
3. **Network**: each connection's SSL mode decides encryption. Prefer (the
   default) uses TLS when the server offers it without checking the
   certificate; Require insists on TLS and a trusted certificate. SSH
   tunnelling is available for remote hosts.
4. **Plugins** run JavaScript on `boa_engine` in a sandbox and describe their
   UI as data, so a plugin cannot draw arbitrary UI or reach outside its
   declared permissions.

## Known limits

- Update checks report a newer release and link to it; they do not install it.
- The Turso client still depends on an old `rustls` with open advisories; no
  fixed release of it exists yet.
- Require does not work for MongoDB or Redis through an SSH tunnel, and no
  driver can yet be told to trust one specific self-signed certificate.
- SQL Server, MongoDB and Turso, and TLS on SQL Server and MongoDB, have not
  been run against a live server.
- Charts draw one series; there is no Pie chart or PNG export yet.
- Foreign keys in the schema designer are set with dropdowns, not by dragging.
- Switching database closes that database's open table tabs; query tabs stay.
- MySQL commits implicitly before DDL, so a migration's rollback there covers
  only the statements after its last DDL statement.

The full list is in [docs/slint-migration/plan.md](docs/slint-migration/plan.md).

## Troubleshooting

- **"Connection failed" with a correct password.** Check the host is reachable
  and whether the server needs TLS; for a remote host behind a bastion, set up
  the SSH tunnel in the connection editor.
- **Asked for a password every time.** Tick **Remember** in the prompt, and on
  Linux make sure a keyring service (GNOME Keyring or KWallet) is running.
- **A font you picked does not show.** The editor needs a monospace font and
  falls back to Geist Mono when the chosen one is proportional.
- **Backup or restore is unavailable.** Install the server's client tools
  (`pg_dump` and `psql`, or `mysqldump` and `mysql`) and put them on `PATH`.

## Contributing

Issues and pull requests are welcome at
[github.com/KwaminaWhyte/db-hive](https://github.com/KwaminaWhyte/db-hive/issues).
Run the commands under [Development](#development) before opening one, and
attach a rendered screenshot for any UI change.

## Acknowledgments

Inspired by [Beekeeper Studio](https://www.beekeeperstudio.io/),
[DbGate](https://dbgate.org/), [TablePlus](https://tableplus.com/) and
[DBeaver](https://dbeaver.io/). Built with [Slint](https://slint.dev/),
[Tokio](https://tokio.rs/) and [sqlx](https://github.com/launchbadge/sqlx).

## License

MIT. See [LICENSE](LICENSE). The bundled Geist and Geist Mono fonts are under
the [SIL Open Font License](crates/dbhive-slint/ui/fonts/OFL.txt).
