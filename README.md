<p align="center"><img src="assets/logo.jpg" alt="pg-blue logo: a neon blue and gold golden retriever" width="240"></p>

# pg-blue

A fast, keyboard-first client for Postgres, MySQL, SQL Server and Salesforce (read-only SOQL) written in Rust with GPUI (the GPU UI framework behind Zed) and the `gpui-kit` component library. Builds for macOS; the same code should compile on Windows (not yet tested there).

## Install (macOS)

1. Download `pg-blue-<version>-macos.dmg` from [Releases](../../releases). It runs on Apple Silicon and Intel, macOS 11 or later.
2. Open the DMG and drag **pg-blue** into **Applications**.
3. The app isn't notarized by Apple yet, so macOS blocks it the first time you open it. Either right-click the app and choose **Open**, or run:
   ```sh
   xattr -dr com.apple.quarantine /Applications/pg-blue.app
   ```

## Build an installer

```sh
packaging/package-macos.sh                 # universal .app + .dmg in dist/
ARCHS=aarch64 packaging/package-macos.sh   # Apple Silicon only, faster
```

Pushing a tag such as `v0.2.0` makes GitHub Actions build the DMG and attach it to a release. Set `SIGN_IDENTITY` to a Developer ID certificate to sign it for real. You also need notarization (`xcrun notarytool`) if you want to drop the Gatekeeper step.

## Run from source

```sh
cargo run --release
# or connect straight away:
PGBLUE_URL=postgres://user:pass@localhost:5432/db cargo run --release
```

## What it does

- **Connect** with a URL or host/port/user/password/database. Successful connections are saved (double-click to reconnect).
- **Schema sidebar** with fuzzy jump: `Cmd+P`, type `ordit`, Enter opens `order_items`. Up/Down move the highlighted table.
- **Table browser**: 500-row pages with infinite scroll, a raw SQL `WHERE` filter, and click-to-sort headers (sorting runs in Postgres).
- **SQL runner**: highlighted editor; `Cmd+Enter` runs the selection or the statement under the cursor; Cancel stops long queries.
- **Autocomplete** from the live schema: tables after FROM/JOIN, columns of the tables in the query, `alias.` and `schema.` prefixes, keywords, functions.
- Double-click any cell to copy it.

| Shortcut | Action |
| --- | --- |
| `Cmd+N` | New connection |
| `Cmd+1`…`Cmd+9` | Switch connection |
| `Cmd+Shift+W` | Disconnect current connection |
| `Cmd+T` | New query tab |
| `Cmd+W` | Close tab |
| `Cmd+P` / `Cmd+K` | Jump to table |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab |
| `Cmd+Shift+R` | Reload schema |
| `Cmd+Enter` | Run statement |
| `Ctrl+Space` | Show completions |
| `Tab` / `Enter` | Accept completion |

On Windows/Linux, use `Ctrl` instead of `Cmd`.

## Notes

- Saved connections are stored at `~/Library/Application Support/pg-blue/connections.json` (file mode 0600). On macOS, passwords, including a password inside a connection URL, are kept in the Keychain (service `pg-blue`, one item per connection) and never written to that file. Passwords saved by older versions move to the Keychain the first time the app starts. On other platforms the password still lives in the file.
- TLS is used when the server offers it, without verifying the certificate (like libpq's `sslmode=prefer`).
- Query results are loaded fully into memory, so add a `LIMIT` to very large ad-hoc queries.

## Multiple connections

Each connection opens as a tab along the top of the window. Click **+ New connection** (or `Cmd+N`) to connect another one; `Cmd+1`…`Cmd+9` switch between them and `Cmd+Shift+W` disconnects the current one. Each connection can have a badge, picked under **Badge** on the connect form: **Auto** guesses from the name (`dev`/`local` → blue DEV, `qa`/`test` → violet QA, `staging` → amber, `prod` → red PROD), or you can force an environment, pick a custom color (labelled with the name's initials) or choose None. The badge shows on the connection tab, in the sidebar and in the window title. `Cmd+Shift+N` still opens a separate window if you want two side by side.

```sh
pg-blue --connect "Shop dev" --connect "Shop QA"    # both as tabs in one window
pg-blue --add-connection NAME URL                   # save a connection without opening the UI
```

## Saved queries

Query tabs are saved automatically, per connection, half a second after you stop typing, and reopen the next time you connect. Closing a query tab removes it. They live in `~/Library/Application Support/pg-blue/queries/`.

## Query suggestions and boilerplate

Right-click a table in the sidebar:

- **Suggest queries**: read queries built from the schema (latest rows, joins along foreign keys, breakdowns, stats, JSON keys) plus INSERT/UPDATE/DELETE templates. Cached per connection and rebuilt automatically when the table changes.
- **New INSERT / UPDATE / DELETE**: a single template with typed placeholders. INSERT lists the required columns and leaves out the ones with defaults; UPDATE and DELETE target one row by primary key inside `BEGIN;` so you can check `RETURNING *` and then `COMMIT;` or `ROLLBACK;`.
- **Rebuild suggestions (skip cache)**: throw away the cached list for that table and rebuild it now.

## Databases

PostgreSQL and MySQL (8+, or MariaDB). Pick the type at the top of the connect form, or paste a `mysql://user:password@host:3306/db` URL and the form switches to MySQL. On MySQL, the sidebar's "schemas" are databases; the connected database is the default one. Autocomplete, suggestions and INSERT/UPDATE/DELETE boilerplate use the right dialect: backticks, `START TRANSACTION`, `LAST_INSERT_ID()`, and `->>'$.key'` for JSON. Cancel sends `KILL QUERY` from a second connection.

### Salesforce (read-only SOQL)

Salesforce connections are **read-only, permanently**. Only SOQL `SELECT` runs; anything else is refused before it leaves the app. The app sends only HTTP GETs, and the INSERT/UPDATE/DELETE menu items are hidden.

- **Sign in** with the Salesforce CLI: `sf org login web --alias my-org`. Then pick **Salesforce** on the connect form and click the org in the list. That stores `salesforce://my-org`. pg-blue asks `sf` for a session each time it connects and refreshes it when it expires. No token is saved.
- You can also paste an instance (`acme.my.salesforce.com`) and an access token. The token goes to the Keychain.
- **Sidebar**: every queryable sObject, with record counts. Common and custom objects are described up front; others load their fields when you expand, open or query them.
- **Autocomplete**: fields of the FROM object, relationship paths (`Account.Owner.Name`), child subqueries (`(SELECT LastName FROM Contacts)`), SOQL functions and date literals (`LAST_N_DAYS:30`).
- **Results**: parent fields flatten into `Account.Name` columns, and child subqueries show as JSON. Up to 50,000 rows are fetched per query.
- **Suggest queries** builds SOQL reads only: latest records, counts, per-month counts, picklist breakdowns, related names and child subqueries.
- To run the opt-in live test: `PGBLUE_SF_ORG=my-org cargo test salesforce_live -- --ignored --nocapture`. It is read-only and checks that a DELETE gets refused.

### SQL Server

SQL Server 2012+ and Azure SQL, over TDS (`tiberius`). Use a URL like `mssql://user:password@host:1433/db`, `sqlserver://…`, or an ADO.NET string such as `Server=tcp:host,1433;User Id=…;Password=…`. Add `?encrypt=false` or `?trust_cert=false` to change the TLS defaults. Local hosts connect without TLS; remote hosts require it and trust the server certificate.

- The sidebar shows every schema; `dbo` is the default one.
- Templates use T-SQL: `[brackets]`, `TOP (n)`, `OFFSET … FETCH`, and `BEGIN TRAN` with `OUTPUT inserted.*` / `deleted.*`.
- JSON stored in `nvarchar(max)` columns gets key suggestions through `OPENJSON` and `JSON_VALUE`.
- Cancel sends the in-band attention signal, so the connection stays usable afterwards.

## Working with results and queries

- **Right-click a result row**: Copy value, Copy row as JSON / TSV, Copy row as INSERT (table tabs), Copy all rows as TSV.
- **Export** (toolbar, or `Shift+Cmd+E`) saves the results as CSV or JSON.
- **Format** (`Shift+Cmd+F`) uppercases keywords and puts each clause on its own line. Strings and quoted names are never changed, and SQL with comments is left as written.
- **History** lists the last 200 statements per connection, with ✓/✗, a summary and how long ago they ran. Click one to load it.
- **Errors** show the line and column, with a caret under the problem (Postgres).
- **Production guard**: on a connection badged (or named) prod, a write (INSERT, UPDATE, DELETE, DROP, ALTER, ...) asks for confirmation first.
- **Star** a table (right-click → Star) to pin it under ★ Starred at the top of the sidebar.
- **Reconnect**: a dropped Postgres connection reconnects on the next query, for example after a server restart or an idle timeout.
- **Name safety**: connecting with a name that's already used by a connection pointing somewhere else saves it as "Name (2)" instead of overwriting the old one.

## Editing rows in the grid

Table tabs on tables with a primary key are editable (not on read-only or Salesforce connections).

- **Edit a cell**: double-click it, type the new value, then press Enter or **Set**. **NULL** sets it to NULL.
- **Right-click a row** to edit, set NULL, delete the row, revert its changes, or add a row. The **+** button also adds a row.
- **Changes are staged, not saved right away.** Edited cells turn amber, new rows green, and deleted rows are struck out. A bar shows how many changes are pending, with three buttons:
  - **Save changes** shows the SQL, asks first, and runs it all in one transaction. If anything fails, nothing is saved.
  - **Copy SQL** copies that SQL instead of running it.
  - **Discard** drops the pending changes.
- Every UPDATE and DELETE targets one row by its primary key.

### Filtering and counting

- Right-click a cell and choose **Filter: column = this value** (or `<>`). The condition is added to the WHERE filter; NULL cells use `IS NULL`.
- **Count rows** in the footer runs an exact `count(*)` for the current filter. Without it you see the planner's estimate.
- Press **⌘S** to save staged grid edits. **Esc** cancels the cell being edited.

## Managing tables

Right-click a table and open **Manage** to get editable SQL in a new tab. Nothing runs until you press Run.

- Change columns: add, rename, change the type, set NOT NULL or a default, add comments.
- Add an index (`CONCURRENTLY` on Postgres), a foreign key (`NOT VALID` first, so there's no long lock) or a check constraint.
- Rename the table, grant read access, or copy its structure.
- Truncate or drop the table. On Postgres these are wrapped in `BEGIN …`, so you can roll back.

The DBA tab's **Templates** menu has the server-level ones:
- create a login user, a read-only role or a read-write role (with default privileges);
- change a password or a role's timeouts, and show a role's privileges;
- create a database or schema, install an extension, and `ALTER SYSTEM` with a config reload;
- drop a role or a database.

## Destructive statement guard

Before running a statement, pg-blue checks it on every connection. It asks first, with the reason, when it finds any of these:
- `DROP`
- `TRUNCATE`
- `DELETE` or `UPDATE` with no `WHERE`, or with an always-true one (`WHERE 1=1`)
- `ALTER … DROP` and renames
- `VACUUM FULL`, `REINDEX` and `CLUSTER`, which lock tables
- `REVOKE`

Text inside string literals and comments doesn't count. While you type, a red **Destructive** badge in the toolbar marks the statement under the cursor. On production connections, writes also get the production prompt.

## DBA tab (PostgreSQL)

The gear button in the sidebar opens a DBA tab with these sections:

| Section | What it shows | Actions |
|---|---|---|
| Overview | Version, uptime, primary or standby, sizes, connections used out of the maximum, active and waiting queries, cache hit ratio, key settings, extensions | — |
| Databases | Owner, size, encoding, connections, transaction ID (XID) age (wraparound risk), cache hit ratio | — |
| Roles & users | Login and superuser attributes, memberships, password expiry, sessions | — |
| Sessions | Every session | Cancel query; Terminate session; End idle-in-transaction sessions |
| Locks | Relation locks and waiting locks, with who blocks whom | Terminate session |
| Tables & maintenance | Size, live and dead rows, last vacuum and analyze, XID age | `VACUUM`, `VACUUM ANALYZE`, `ANALYZE`, `VACUUM FREEZE`, `VACUUM FULL`, `REINDEX CONCURRENTLY`; whole-database `VACUUM ANALYZE` |
| Indexes | Size, scans, validity, definition | `REINDEX CONCURRENTLY` |
| Extensions | Installed and available versions | Update extension |
| Settings | Settings changed from their defaults, plus key ones | Reload configuration |
| Replication | Replicas, lag, slots | — |

Every action shows its SQL and asks before running. The ones that lock or kill are red. Their output, such as `VACUUM VERBOSE` messages, appears below the grid. On read-only connections, actions are turned off.

## PostgreSQL extras

- **Visual EXPLAIN** (Cmd+E, or Opt+Cmd+E for ANALYZE) shows the plan as a tree.
  - Each step gets a bar for its share of the time or cost, and steps taking 30% or more are highlighted.
  - It also flags sequential scans over many rows, row estimates that are off by 10x or more, and sorts that spill to disk.
  - EXPLAIN ANALYZE of a write runs inside `BEGIN … ROLLBACK`, so nothing changes.
- **Transactions**: after `BEGIN`, a banner says the transaction is open, with Commit and Roll back buttons. If a statement fails inside it, the banner turns red and says so.
- **Server notices**: `RAISE NOTICE`, warnings and info messages appear above the results.
- **Read-only connections** (a checkbox on the connect form): Postgres enforces it on the server with `default_transaction_read_only`. Other databases are checked in the app, and the write templates are hidden.
- **Show definition (DDL)**: right-click a table or view to get its CREATE script, rebuilt from the system catalogs. It includes columns, defaults, identity columns, constraints, indexes, comments and the size on disk.
- **Activity & health** (chart button in the sidebar) opens one tab of read-only diagnostics:
  - running and blocked queries, and sessions idle in a transaction;
  - largest tables, dead rows and vacuum status;
  - tables read mostly by sequential scans, unused indexes, and foreign keys without an index (with a suggested `CREATE INDEX`);
  - cache hit ratio, `pg_stat_statements`, and the settings worth checking.
- **Enum autocomplete**: after `status = '`, `<> '` or `IN ('`, suggestions offer the enum's values in order.
- **Column comments** (`COMMENT ON COLUMN`) appear in autocomplete and in the sidebar tooltips.

## Caching and loading

Each connection's last schema is cached on disk at `<config dir>/pg-blue/schemas/`. The sidebar and autocomplete work as soon as you connect, showing "cached 5 min ago · refreshing…", and the live schema replaces it in the background. For Salesforce, fields that were loaded on demand are cached too. The blue logo spinner shows while connecting, while the schema loads, and while a query or table page runs.

## Local dev + QA demo

```sh
dev/onboard.sh      # Rust, Postgres 17, build (once)
brew install mysql  # optional: adds a MySQL tab
brew install colima docker  # optional: adds a SQL Server tab
dev/envs.sh open    # dev :5432, QA :5433, MySQL :3306, SQL Server :1433, all seeded, one tab each
```

MySQL is seeded from `dev/mysql-seed.sql`, the same shop data in MySQL syntax. `envs.sh` skips it if MySQL isn't installed.

SQL Server runs as Azure SQL Edge in Docker (colima), bound to localhost with a demo `sa` password. It is the SQL Server engine built for ARM; the full SQL Server image crashes under emulation on Apple Silicon. It's seeded from `dev/mssql-seed.sql` using `pg-blue --exec-sql URL FILE`, which splits batches on `GO`.

QA is seeded from `dev/seed.sql` plus `dev/qa-seed.sql`, which puts it one release ahead: a `refunds` table, a `customers.loyalty_tier` column, `warranty`/`badges` JSON keys on products, and 10% higher prices. `dev/envs.sh status`, `reseed` and `down` manage them.

## Dev database

```sh
docker run -d --name pgblue-test -p 54329:5432 -e POSTGRES_PASSWORD=pgblue -e POSTGRES_DB=shop postgres:17
docker exec -i pgblue-test psql -U postgres -d shop < dev/seed.sql
PGBLUE_URL=postgres://postgres:pgblue@localhost:54329/shop cargo run
```
