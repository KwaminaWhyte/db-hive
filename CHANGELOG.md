# Changelog

## 0.24.1

- macOS: the window has no separate title bar any more. The app reaches the
  top edge and the window buttons sit in the top bar, as in Notes or Finder.
  Drag the empty part of the bar to move the window; double-click it to
  zoom. In full screen the bar uses the space the buttons leave.

## 0.24.0

- A new look across the whole app: calmer dark surfaces, softer text,
  rounded tabs, a clearer selected table in the schema tree, and more room
  for the data because the tools moved into the top bar.
- Two bundled fonts, Geist and Geist Mono, so the app looks the same on
  macOS, Windows and Linux. Data grids and the SQL editor use Geist Mono,
  whose digits line up. A font picked in Settings > Appearance still wins.
- Icon-only buttons show their name when the pointer rests on them.
- The Redis key browser opens from the top bar, and buttons added by plugins
  sit beside the tabs.
- Fixed: messages such as "Settings saved", "Copied cell" or "Could not
  connect" never appeared, because they were drawn below the window's edge.
  They now show at the bottom centre, above any open dialog.
- New messages: when you disconnect, when a refresh finishes, when a query
  finishes in another tab, when a snippet or template could not be saved,
  and why a shortcut or menu item cannot run right now.
- Settings no longer offers to download and install updates automatically;
  those switches never did anything. Update checks work as before.
- Shortcut hints show the keys of the system you are on: Ctrl on Windows and
  Linux.
- Fixed: on Linux the menu bar could be unreadable when the app's theme
  differed from the system's, and the first Redis value was cut off.
- Fixed: the window's title bar stayed white in the dark theme when the
  system was in light mode.
- Fixed: the connection form had a stray sideways scroll bar on Linux, and
  some connection errors said "Connection failed" twice.
- New download for Linux on ARM (`linux-arm64`).

## 0.23.3

- Dependencies upgraded: Slint 1.19, the Redis, SQLite, MySQL, SQL
  Server, Turso and MongoDB drivers, the PostgreSQL pool, networking and
  keyring. Saved passwords and settings carry over.
- Fixed by the upgrades: lists that went blank or stuttered while scrolling,
  text drawn one pixel off, and shortcuts such as Ctrl+V failing with Caps
  Lock on.
- On macOS the interface uses the real system font, San Francisco. Data
  grids stay on a font with equal-width digits so numbers line up; pick
  another in Settings > Appearance.

## 0.23.2

- Every dropdown with more than 8 entries now opens as a search box: tables,
  columns and column types in the designer, query builder, import, export and
  filters, fonts, AI models, connections and databases. Type to filter, move
  with the arrow keys, Enter to choose, Escape to close. Short lists keep the
  plain menu.
- Security: updated dependencies with known vulnerabilities. The SSH library
  goes from russh 0.45 to 0.66, and the spreadsheet importer and plugin
  engine no longer pull in old `zip` and `fast-float`. Trusted SSH hosts stay
  trusted.
- SSH logins with an RSA key sign with SHA-2 only, never SHA-1. A server too
  old to accept that refuses the key.

## 0.23.1

- A new SSH server's key is shown (type and SHA256 fingerprint) and must be
  accepted before it is trusted. Before, it was trusted silently on first
  connection. Hosts already trusted stay trusted; a changed key is still
  refused. Test in the connection editor and Reconnect do not ask: they say
  to connect once from the connections list to approve the key.
- The schema tree draws only the rows on screen, so a schema with thousands
  of tables no longer slows the sidebar.
- The database picker becomes a search box when a server has more than 8
  databases. Enter takes the first match.
- Open tabs and window positions are saved on a background thread, in order,
  and flushed on quit.
- Clicking outside a confirmation counts as Cancel.
- Removed two layouts whose size depended on itself (connections screen,
  assistant dock), which Slint warns can panic.

## 0.23.0

Security

- Connections are encrypted according to the profile's SSL mode on every
  driver. Before, SQL Server was always plaintext, MySQL, MongoDB and Redis
  ignored the setting, and PostgreSQL "Require" could fall back to plaintext.
  - Disable: no TLS. Prefer (the default): TLS when the server offers it,
    certificate not verified. Require: TLS or fail, certificate verified.
  - Redis has no opportunistic TLS, so Prefer is plaintext there.
  - Through an SSH tunnel the certificate is checked against the real host
    name on PostgreSQL, SQL Server and MySQL. MongoDB and Redis cannot do
    that yet, so Require through a tunnel fails on those two.
  - A server with a self-signed certificate is refused under Require; use
    Prefer for it.
- Fixed: SQL Server metadata queries bind schema and table names instead of
  placing them in the statement, and its rename and existence DDL escapes
  quotes. A table or schema name containing a quote could run SQL.
- PostgreSQL connections are built from typed settings, so a database name
  cannot smuggle in another host.
- The Gemini API key is sent in a header, not the URL, and network errors no
  longer include the URL.
- Plugins: redirects are followed only after each hop is checked, responses
  are capped at 5 MiB, host calls have size limits and a 30 second deadline,
  and bundled plugins are found next to the executable, never in the
  working directory.
- Store files are written owner-only (0600) and atomically; existing ones
  are tightened when opened.
- Backups: the MongoDB password file is created private with a random name,
  and table names can no longer be read as command options.
- The destructive-statement check reads past `WITH` and `EXPLAIN ANALYZE`,
  ignores a `WHERE` inside a subquery, and covers `DROP` of any object,
  `ALTER TABLE ... DROP`, `FLUSHALL` and `FLUSHDB`.
- MongoDB and Redis passwords with `@`, `/` or `:` no longer change the host
  the connection goes to.

Performance and memory

- Typing in the SQL editor no longer re-filters, re-sorts and rebuilds the
  result grid, and no longer resets its scroll position.
- A result is held once: the grid formats a cell when its row is shown
  instead of keeping a second copy of every row as text.
- The editor updates only the lines an edit changes.
- Settings > Appearance > Low memory rendering draws with the processor
  instead of the graphics card: much less memory, slower scrolling.
- PostgreSQL converts rows as they arrive, and lists tables with catalog
  estimates instead of counting never-analyzed tables. Turso no longer
  counts every table on connect.
- The export dialog counts rows instead of copying them.

Other

- Fixed: copying a lot of text (for example Copy as JSON on many rows) no
  longer pushes the pager, status line and any dialog off the bottom of the
  window.
- The editor's font picker lists fixed-width fonts only.
- Saved-query parameters are escaped for the database they run on.
- The release workflow publishes the builds, their checksums and
  `latest.json` for the update check.
- Added the MIT `LICENSE` file.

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
