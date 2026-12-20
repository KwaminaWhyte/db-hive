# Changelog

## Unreleased

- Fixed: copying a lot of text (for example Copy as JSON on many rows) no
  longer pushes the pager, status line and any dialog off the bottom of the
  window.
- The release workflow publishes the builds, their checksums and
  `latest.json` for the update check.

## 0.22.0

- Fixed: saved passwords and API keys now reach the OS keyring (Keychain,
  Credential Manager, Secret Service). No keyring backend was compiled in
  before, so they were held in memory and asked for again after a restart.
- The top bar carries the way back and the connection's name, with the
  command search centred; the "DB Hive" label is gone.
- Settings > Appearance picks a font from the installed ones for the
  interface, for data grids and for the editor (which code shown elsewhere
  follows).
- The schema sidebar shows only the open database, with a picker above the
  tree for the others, so a stray click can no longer switch database and
  close your open tables.
- The tab strip scrolls once tabs outgrow it instead of widening the window.
- Number columns are right-aligned in result and table grids.
- The connections screen lists recent queries: picking one connects and
  opens the statement in a tab, without running it. Clicking a connection
  that is already open goes back to its workspace.

## 0.21.0

DB Hive is a native Rust desktop app on Slint. One binary, one window server
connection, no WebView and no bundler.

- PostgreSQL, MySQL, SQLite, MongoDB, Redis, SQL Server and Turso drivers
  over one shared core, with a Redis key browser (pattern scan, type filter,
  per-type value readers, logical database switch).
- Saved connections in folders, SSH tunnels, OS keyring for every secret,
  password prompt when none is cached, and a Connection Lost screen that can
  reconnect without losing open tabs.
- SQL editor with syntax highlighting, autocomplete across schemas, Stop and
  Clear, query tabs with a right-click menu and a remembered pane layout.
- Results grid with filters, sort, inline edits reviewed before commit, copy
  cell/row/column, CSV and JSON export, text and JSON views, a query plan
  view, and Bar, Line, Area or Scatter charts.
- Schema tree with schemas, tables, views, routines, context menus, Create
  Database and Drop Table behind a typed confirmation. Tables page by
  primary key, so deep pages do not slow down.
- Visual query builder, table create/edit dialogs, ER diagram and schema
  designer.
- Import CSV, TSV, TXT, XLSX and XLS, run a `.sql` file, export a SQL dump,
  and back up and restore with `pg_dump`, `mysqldump` and `psql`.
- Activity monitor, schema migrations, plugins with a native UI schema, and
  an AI assistant (Ollama, OpenAI, Claude, Gemini, OpenRouter) that never
  runs a generated statement for you.
- Multiple windows over one engine, each with its own screen, tabs and saved
  geometry, sharing the same connections and credential store.
- Light, dark and system themes; live shortcut rebinding; command palette.
