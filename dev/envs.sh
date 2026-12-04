#!/usr/bin/env bash
# Local demo databases for pg-blue.
#
#   dev    localhost:5432/shop  the Homebrew postgresql@17 service (see onboard.sh)
#   qa     localhost:5433/shop  a second cluster under .local/pg-qa, seeded from
#                               dev/seed.sql plus dev/qa-seed.sql (one release ahead)
#   mysql  localhost:3306/shop  Homebrew MySQL, seeded from dev/mysql-seed.sql
#                               (only if MySQL is installed: brew install mysql)
#
# Saved in pg-blue as "Shop dev", "Shop QA" and "Shop MySQL".
#
# Usage:
#   dev/envs.sh up        # create/start both, seed, save connections (default)
#   dev/envs.sh open      # ...then open pg-blue with both as tabs
#   dev/envs.sh reseed    # rebuild both shop databases from the seed files
#   dev/envs.sh status
#   dev/envs.sh down      # stop the QA cluster (dev is the shared Homebrew service)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PG_FORMULA=postgresql@17
DB=shop
DEV_PORT=5432
QA_PORT=5433
QA_DATA="$ROOT/.local/pg-qa"
QA_LOG="$ROOT/.local/pg-qa.log"
DEV_NAME="Shop dev"
QA_NAME="Shop QA"
MYSQL_NAME="Shop MySQL"
MYSQL_PORT=3306
APP="$ROOT/target/release/pg-blue"
# Prefer the packaged app (has the Dock icon) when it has been built.
BUNDLE="$ROOT/dist/pg-blue.app"
MYSQL_BIN="$(brew --prefix mysql 2>/dev/null)/bin"
have_mysql() { [[ -x "$MYSQL_BIN/mysqld" ]]; }

export PATH="$(brew --prefix "$PG_FORMULA")/bin:$PATH"

step() { printf '\n\033[1;34m==>\033[0m %s\n' "$*"; }
ok()   { printf '    \033[32m✓\033[0m %s\n' "$*"; }

url() { echo "postgres://$USER@localhost:$1/$DB"; }

db_exists() { psql -h localhost -p "$1" -d postgres -tAc "SELECT 1 FROM pg_database WHERE datname='$DB'" | grep -q 1; }

seed() { # port, extra seed files...
  local port=$1; shift
  createdb -h localhost -p "$port" "$DB"
  for f in "$ROOT/dev/seed.sql" "$@"; do
    psql -h localhost -p "$port" -d "$DB" -v ON_ERROR_STOP=1 -q -f "$f" >/dev/null
  done
}

ensure_dev() {
  step "dev  (localhost:$DEV_PORT, Homebrew $PG_FORMULA)"
  brew services start "$PG_FORMULA" >/dev/null 2>&1 || true
  for _ in $(seq 1 30); do pg_isready -q -h localhost -p "$DEV_PORT" && break; sleep 1; done
  pg_isready -q -h localhost -p "$DEV_PORT" || { echo "dev Postgres not reachable; run dev/onboard.sh" >&2; exit 1; }
  if [[ ${RESEED:-0} == 1 ]] && db_exists "$DEV_PORT"; then dropdb -h localhost -p "$DEV_PORT" "$DB"; fi
  if db_exists "$DEV_PORT"; then ok "database '$DB' ready"; else seed "$DEV_PORT"; ok "created and seeded '$DB'"; fi
}

ensure_qa() {
  step "qa   (localhost:$QA_PORT, cluster in .local/pg-qa)"
  if [[ ! -f "$QA_DATA/PG_VERSION" ]]; then
    mkdir -p "$(dirname "$QA_DATA")"
    initdb -D "$QA_DATA" -U "$USER" --auth=trust --encoding=UTF8 >/dev/null
    ok "initialized cluster"
  fi
  if ! pg_ctl -D "$QA_DATA" status >/dev/null 2>&1; then
    pg_ctl -D "$QA_DATA" -l "$QA_LOG" -o "-p $QA_PORT -k /tmp" -w start >/dev/null
    ok "started"
  else
    ok "already running"
  fi
  if [[ ${RESEED:-0} == 1 ]] && db_exists "$QA_PORT"; then dropdb -h localhost -p "$QA_PORT" "$DB"; fi
  if db_exists "$QA_PORT"; then
    ok "database '$DB' ready"
  else
    seed "$QA_PORT" "$ROOT/dev/qa-seed.sql"
    ok "created and seeded '$DB' (with QA drift: refunds table, loyalty_tier, new JSON keys)"
  fi
}

ensure_mysql() {
  have_mysql || return 0
  step "mysql (localhost:$MYSQL_PORT, Homebrew mysql)"
  brew services start mysql >/dev/null 2>&1 || true
  for _ in $(seq 1 30); do "$MYSQL_BIN/mysqladmin" -uroot ping >/dev/null 2>&1 && break; sleep 1; done
  "$MYSQL_BIN/mysqladmin" -uroot ping >/dev/null 2>&1 || { echo "MySQL not reachable (root without password expected)" >&2; return 0; }
  local exists
  exists=$("$MYSQL_BIN/mysql" -uroot -N -e "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE SCHEMA_NAME='$DB'")
  if [[ ${RESEED:-0} == 1 || $exists == 0 ]]; then
    "$MYSQL_BIN/mysql" -uroot -e "DROP DATABASE IF EXISTS $DB; CREATE DATABASE $DB"
    "$MYSQL_BIN/mysql" -uroot "$DB" < "$ROOT/dev/mysql-seed.sql" >/dev/null
    ok "created and seeded '$DB'"
  else
    ok "database '$DB' ready"
  fi
}

save_connections() {
  step "pg-blue connections"
  [[ -x "$APP" ]] || { echo "build pg-blue first: dev/onboard.sh" >&2; exit 1; }
  "$APP" --add-connection "$DEV_NAME" "$(url $DEV_PORT)" | sed 's/^/    /'
  "$APP" --add-connection "$QA_NAME" "$(url $QA_PORT)" | sed 's/^/    /'
  if have_mysql; then
    "$APP" --add-connection "$MYSQL_NAME" "mysql://root@127.0.0.1:$MYSQL_PORT/$DB" | sed 's/^/    /'
  fi
}

launch() {
  local args=(--connect "$DEV_NAME" --connect "$QA_NAME")
  have_mysql && args+=(--connect "$MYSQL_NAME")
  if [[ -d "$BUNDLE" ]]; then
    open "$BUNDLE" --args "${args[@]}"
  else
    "$APP" "${args[@]}" >/dev/null 2>&1 &
  fi
}

status() {
  for env in dev qa; do
    port=$([[ $env == dev ]] && echo $DEV_PORT || echo $QA_PORT)
    if pg_isready -q -h localhost -p "$port"; then
      tables=$(psql -h localhost -p "$port" -d "$DB" -tAc "SELECT count(*) FROM pg_tables WHERE schemaname NOT IN ('pg_catalog','information_schema')" 2>/dev/null || echo "?")
      printf '    %-5s up    %s  (%s tables)\n' "$env" "$(url "$port")" "$tables"
    else
      printf '    %-5s down  %s\n' "$env" "$(url "$port")"
    fi
  done
  if have_mysql; then
    if "$MYSQL_BIN/mysqladmin" -uroot ping >/dev/null 2>&1; then
      tables=$("$MYSQL_BIN/mysql" -uroot -N -e "SELECT COUNT(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA='$DB'" 2>/dev/null || echo "?")
      printf '    %-5s up    mysql://root@127.0.0.1:%s/%s  (%s tables)\n' mysql "$MYSQL_PORT" "$DB" "$tables"
    else
      printf '    %-5s down  mysql://root@127.0.0.1:%s/%s\n' mysql "$MYSQL_PORT" "$DB"
    fi
  fi
}

cmd=${1:-up}
case "$cmd" in
  up|open|reseed)
    [[ $cmd == reseed ]] && RESEED=1
    ensure_dev
    ensure_qa
    ensure_mysql
    save_connections
    step "Status"; status
    if [[ $cmd == open ]]; then
      step "Opening pg-blue (one tab per database)"
      launch
      ok "launched"
    else
      echo
      echo "    Open both side by side:  dev/envs.sh open"
      echo "    or in pg-blue: Cmd+N (+ New connection) and pick one."
    fi
    ;;
  status) status ;;
  down)
    if [[ -f "$QA_DATA/PG_VERSION" ]] && pg_ctl -D "$QA_DATA" status >/dev/null 2>&1; then
      pg_ctl -D "$QA_DATA" -m fast stop >/dev/null && ok "qa stopped"
    else
      ok "qa not running"
    fi
    ;;
  *) sed -n '2,18p' "$0"; exit 2 ;;
esac
