#!/usr/bin/env bash
# One-shot dev setup for pg-blue on macOS:
#   - Rust toolchain (via Homebrew rustup)
#   - Local Postgres 17 (Homebrew service) with the seeded `shop` database
#   - Release build of pg-blue
#
# Safe to re-run: every step is skipped when it's already done.
#
# Usage:
#   dev/onboard.sh            # set everything up
#   dev/onboard.sh --run      # ...then launch pg-blue connected to the dev DB
#   dev/onboard.sh --reseed   # drop and re-create the `shop` database
set -euo pipefail

PG_FORMULA=postgresql@17
DB_NAME=shop
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

RUN=0
RESEED=0
for arg in "$@"; do
  case "$arg" in
    --run) RUN=1 ;;
    --reseed) RESEED=1 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown option: $arg" >&2; exit 2 ;;
  esac
done

step() { printf '\n\033[1;34m==>\033[0m %s\n' "$*"; }
ok()   { printf '    \033[32m✓\033[0m %s\n' "$*"; }

[[ "$(uname)" == Darwin ]] || { echo "This script targets macOS." >&2; exit 1; }

step "Xcode command-line tools"
if xcode-select -p >/dev/null 2>&1; then
  ok "installed at $(xcode-select -p)"
else
  xcode-select --install || true
  echo "Finish the Xcode tools installer, then re-run this script." >&2
  exit 1
fi

step "Homebrew"
if ! command -v brew >/dev/null 2>&1; then
  echo "Homebrew is required: https://brew.sh" >&2
  exit 1
fi
ok "$(brew --version | head -1)"

step "Rust toolchain"
if ! command -v cargo >/dev/null 2>&1 && [[ ! -x "$HOME/.cargo/bin/cargo" ]]; then
  brew list rustup >/dev/null 2>&1 || brew install rustup
fi
# Homebrew's rustup is keg-only (not on PATH) and no longer ships rustup-init.
export PATH="$HOME/.cargo/bin:$(brew --prefix rustup 2>/dev/null)/bin:$PATH"
if command -v rustup >/dev/null 2>&1 && ! rustup toolchain list 2>/dev/null | grep -q stable; then
  rustup default stable
fi
ok "$(cargo --version)"

step "Postgres ($PG_FORMULA)"
brew list "$PG_FORMULA" >/dev/null 2>&1 || brew install "$PG_FORMULA"
PG_BIN="$(brew --prefix "$PG_FORMULA")/bin"
export PATH="$PG_BIN:$PATH"
brew services start "$PG_FORMULA" >/dev/null 2>&1 || true
for _ in $(seq 1 30); do
  pg_isready -q -h localhost -p 5432 && break
  sleep 1
done
pg_isready -h localhost -p 5432 >/dev/null || { echo "Postgres did not start; see: brew services info $PG_FORMULA" >&2; exit 1; }
ok "$(postgres --version) running on localhost:5432"

step "Database '$DB_NAME'"
db_exists() { psql -h localhost -d postgres -tAc "SELECT 1 FROM pg_database WHERE datname='$DB_NAME'" | grep -q 1; }
if [[ $RESEED == 1 ]] && db_exists; then
  dropdb -h localhost "$DB_NAME"
  ok "dropped existing database"
fi
if db_exists; then
  ok "already exists (use --reseed to rebuild it)"
else
  createdb -h localhost "$DB_NAME"
  psql -h localhost -d "$DB_NAME" -v ON_ERROR_STOP=1 -q -f "$ROOT/dev/seed.sql" >/dev/null
  ok "created and seeded from dev/seed.sql"
fi

step "macOS SDK"
# A Command Line Tools linker older than the default SDK can't read its .tbd stubs
# ("tapi error: malformed file ... unknown architecture"). If a trivial link fails,
# fall back to the newest installed SDK that links.
can_link() {
  local tmp; tmp="$(mktemp -d)"
  echo 'int main(void){return 0;}' > "$tmp/t.c"
  SDKROOT="$1" cc "$tmp/t.c" -o "$tmp/t" >/dev/null 2>&1; local rc=$?
  rm -rf "$tmp"; return $rc
}
if [[ -z "${SDKROOT:-}" ]]; then
  default_sdk="$(xcrun --show-sdk-path)"
  if ! can_link "$default_sdk"; then
    sdk_dir="$(dirname "$default_sdk")"
    for sdk in $(ls -d "$sdk_dir"/MacOSX[0-9]*.[0-9]*.sdk 2>/dev/null | sort -t X -k2 -Vr); do
      if can_link "$sdk"; then export SDKROOT="$sdk"; break; fi
    done
    [[ -n "${SDKROOT:-}" ]] || { echo "No installed macOS SDK links; update the Command Line Tools (softwareupdate --list)." >&2; exit 1; }
    echo "    default SDK $(basename "$default_sdk") doesn't link with this toolchain"
  fi
fi
ok "using ${SDKROOT:-$(xcrun --show-sdk-path)}"

step "Build pg-blue (release)"
(cd "$ROOT" && cargo build --release)
ok "built target/release/pg-blue"

URL="postgres://$USER@localhost:5432/$DB_NAME"

step "Sample connection"
"$ROOT/target/release/pg-blue" --add-connection "Sample shop (local)" "$URL" | sed 's/^/    /'
ok "listed on pg-blue's connect screen"
step "Done"
echo "    Launch with:"
echo "      PGBLUE_URL=$URL ./target/release/pg-blue"
    echo "    (or: dev/onboard.sh --run)"

if [[ $RUN == 1 ]]; then
  cd "$ROOT"
  PGBLUE_URL="$URL" exec ./target/release/pg-blue
fi
