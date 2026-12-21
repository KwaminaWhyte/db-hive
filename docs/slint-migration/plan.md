# The Slint app

DB Hive is one native binary on Slint 1.19. This file records what exists, how
it is verified, and what is still open. UI rules are in `docs/ui-guidelines.md`.

## Shape

```
crates/dbhive-core      drivers, DDL, SSH, credentials, migrations, AI,
                        plugins, AppState, storage, service_* operations
crates/dbhive-ui-model  SQL builders, validation, layout, formatting, panel
                        state machines. No Slint types; unit tested
crates/dbhive-slint     the app: ui/kit (the only parts a screen uses),
                        ui/screens, src/ controllers, tests/
```

- **One engine, many windows.** Windows share `AppState`, the Tokio runtime
  and the connection pool; each has its own controller, screen, tabs and
  toasts, because Slint keeps globals per component instance. Async results
  carry the window id back (`runtime::spawn`), timers tick their own window.
- **Geometry is remembered.** `window-state.json` holds each window's size,
  position and maximized state, keyed `main`, `window-2`, and so on.
  `layout.json` holds the schema sidebar width and editor height.
- **Nothing blocks the UI.** Work runs on Tokio and lands through
  `invoke_from_event_loop`; the `AppState` lock is never held across an await.

## Verification

```bash
cargo fmt --all --check
cargo check --workspace
cargo clippy --workspace                      # 171 warnings today; add none
cargo test --workspace -- --skip credentials::tests   # 1803 pass
scripts/check-ui-tokens.sh                    # ratchet, 5 known literals
```

- Controller tests build the real window with `i_slint_backend_testing` and
  drive callbacks, pointer and key events against real SQLite files; live
  PostgreSQL and MySQL tests are `#[ignore]` and use scratch databases.
- Snapshots come from `examples/snapshot.rs` (dark and light, 1280x800 and
  1000x640) and are looked at, per the guidelines.
- `scripts/window-shot.sh` and `scripts/window-bounds.sh` capture and locate
  the real GPU window. The Redis browser, the button fix and the plan pane
  were walked through in that window on 2026-11-09 against the local Redis
  server and a local PostgreSQL server.
  `cargo run -p dbhive-slint --example smoke -- "Local Post"` runs the core
  paths end to end without a UI.

## What is built

Connections (folders, favourites, SSH tunnels, colour tags, password prompt,
keychain, connection-lost recovery, recent queries on the connections screen
that connect and open in a tab without running), multi-window, command palette with live
rebindable shortcuts, SQL editor with autocomplete and Stop, query tabs with
context menu and remembered layout, results grid with filter and sort, cell
selection and copy, CSV and JSON export, text and JSON views, Bar, Line, Area
and Scatter charts, an EXPLAIN plan tree, inline
row editing with a reviewed atomic commit, table inspector with structure and
keyset paging (offset only when a filter or a non-key sort is in play),
schema tree of the open database only with schemas, views, routines, context menus, Import Data, Create
Database and Drop Table behind a typed confirmation, routine execution with
arguments, query builder, table create/edit dialogs, ER diagram, schema
designer, import wizard (CSV/TSV/TXT/XLSX/XLS and `.sql` files), SQL dump
export, backup and restore, migrations, activity monitor, settings, history,
snippets with folders, query templates, plugins with a schema-driven UI, AI
assistant with free-form chat, About with the Slint credit, update checks, and
a Redis key browser (scan by pattern, filter by type, per-type value readers,
logical database switching, copy). Connections support folders, colour tags,
an SSH local port and an encrypted key's passphrase. Light, dark and system
themes.

## Live database coverage

SQLite is covered by controller tests for every screen. Live tests cover, on
PostgreSQL: transactions, DDL, inspector, filters, sort, typed row edits,
rejected commits, SQL dump round trips, import, activity monitor, cross-schema
foreign keys and drops, database switching and creation, routine execution.
On MySQL: transactions, DDL, the same inspector and row-edit scenario, dump
round trips and import. Backup and restore ran on both with the real
`pg_dump`, `mysqldump`, `psql` and `mysql`. On Redis: the key browser's scan,
type filter, per-type detail readers and expiry against a local server. Not
run against a server: SQL Server, MongoDB and Turso; the query builder and ER
diagram on a non-default schema.

## Known limits and open work

- Update checks report a newer release and link to it; they do not download
  or install.
- Foreign keys in the schema designer are set with dropdowns, not by dragging
  between handles.
- Charts: one series, no Pie, no multi-series Y, no PNG export.
- MySQL commits implicitly before DDL, so a migration's rollback there covers
  only the statements after its last DDL statement (the server's rule).
- Foreign key targets in generated DDL are written unqualified, so a
  non-default PostgreSQL schema relies on the search path.
- Two windows editing Settings at once: opening Settings reloads the file
  unless the draft is dirty, but a window that never opens it keeps its
  startup copy for behavior such as the query timeout.
- Number columns are right-aligned by the type of the values the driver
  returned (first 200 rows). A NUMERIC too large for a float arrives as text
  and makes its column left-aligned.
- The schema tree lists only the open database; the others are in the picker
  above the tree and in the database's right-click menu (at most 20 there).
  The picker is a plain menu with no search, and it was rendered, not clicked
  in the real window.
- Fonts are picked per section from the installed families (read once on a
  worker thread at launch). The editor's list is not limited to monospace
  fonts; a proportional pick falls back. The native menu bar follows the
  system. The pickers were rendered, not clicked in the real window.
- Dialog scrolling was reported as slow. `examples/modal_perf.rs` holds 108
  to 120 frames a second on the GPU renderer with About or Settings open,
  being scrolled, over a 5,000 row grid, in a debug build. The cause was not
  found by measurement; it needs a hands-on check.
- The tab strip scrolls sideways and follows the active tab. Checked in
  snapshots with 14 tabs; wheel and trackpad scrolling were not tried in the
  real window.
- Recent queries were checked in snapshots and by a controller test on
  SQLite, not clicked in the real window or against a connection that asks
  for a password.
- Menus and keyboard focus were not clicked through in the real window; the
  button and Redis paths were. Repeat that walkthrough after a menu change.

## Development aids

- `DBHIVE_PLUGIN_SOURCES`: extra folders searched for bundled plugins.
- `DBHIVE_DATA_DIR`: point every store at a scratch folder (tests do this).
