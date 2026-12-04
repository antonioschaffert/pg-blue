<p align="center"><img src="assets/logo.jpg" alt="pg-blue logo: a neon blue and gold golden retriever" width="240"></p>

# pg-blue

A fast, keyboard-first Postgres client written in Rust with GPUI (the GPU UI framework behind Zed) and the `gpui-kit` component library. Builds for macOS; the same code should compile on Windows (not yet tested there).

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
| `Cmd+T` | New query tab |
| `Cmd+W` | Close tab |
| `Cmd+P` / `Cmd+K` | Jump to table |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab |
| `Cmd+Shift+R` | Reload schema |
| `Cmd+Enter` | Run statement |

On Windows/Linux, use `Ctrl` instead of `Cmd`.

## Notes

- Saved connections, including passwords, are stored in plain JSON at `~/Library/Application Support/pg-blue/connections.json` (file mode 0600). Moving them to the OS keychain is a planned improvement.
- TLS is used when the server offers it, without verifying the certificate (like libpq's `sslmode=prefer`).
- Query results are loaded fully into memory, so add a `LIMIT` to very large ad-hoc queries.

## Dev database

```sh
docker run -d --name pgblue-test -p 54329:5432 -e POSTGRES_PASSWORD=pgblue -e POSTGRES_DB=shop postgres:17
docker exec -i pgblue-test psql -U postgres -d shop < dev/seed.sql
PGBLUE_URL=postgres://postgres:pgblue@localhost:54329/shop cargo run
```
