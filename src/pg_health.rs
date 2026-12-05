//! Postgres "Activity & health": ready-made diagnostic queries from the
//! statistics views. All of them only read; the cancel/terminate templates
//! are commented out so nothing runs by accident.

pub struct Check {
    pub title: &'static str,
    pub sql: &'static str,
}

pub const CHECKS: &[Check] = &[
    Check {
        title: "Running queries (longest first)",
        sql: "SELECT pid, usename, application_name, client_addr, state,
       now() - query_start AS running_for, wait_event_type, wait_event,
       left(query, 200) AS query
FROM pg_stat_activity
WHERE state <> 'idle' AND pid <> pg_backend_pid()
ORDER BY query_start NULLS LAST;
-- To stop one (keeps the session):        SELECT pg_cancel_backend(<pid>);
-- To end the whole session:               SELECT pg_terminate_backend(<pid>);",
    },
    Check {
        title: "Blocked queries and who blocks them",
        sql: "SELECT blocked.pid AS blocked_pid, blocked.usename AS blocked_user,
       now() - blocked.query_start AS waiting_for, left(blocked.query, 120) AS blocked_query,
       blocking.pid AS blocking_pid, blocking.usename AS blocking_user,
       blocking.state AS blocking_state, left(blocking.query, 120) AS blocking_query
FROM pg_stat_activity blocked
JOIN LATERAL unnest(pg_blocking_pids(blocked.pid)) AS b(pid) ON true
JOIN pg_stat_activity blocking ON blocking.pid = b.pid
ORDER BY waiting_for DESC;",
    },
    Check {
        title: "Idle in transaction (holding locks)",
        sql: "SELECT pid, usename, application_name, now() - state_change AS idle_for,
       now() - xact_start AS transaction_age, left(query, 200) AS last_query
FROM pg_stat_activity
WHERE state LIKE 'idle in transaction%'
ORDER BY xact_start;",
    },
    Check {
        title: "Largest tables (with indexes and TOAST)",
        sql: "SELECT n.nspname AS schema, c.relname AS table,
       pg_size_pretty(pg_total_relation_size(c.oid)) AS total,
       pg_size_pretty(pg_relation_size(c.oid)) AS heap,
       pg_size_pretty(pg_indexes_size(c.oid)) AS indexes,
       c.reltuples::bigint AS est_rows
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
WHERE c.relkind IN ('r', 'p', 'm') AND n.nspname NOT IN ('pg_catalog', 'information_schema')
ORDER BY pg_total_relation_size(c.oid) DESC
LIMIT 30;",
    },
    Check {
        title: "Dead rows and vacuum status",
        sql: "SELECT schemaname AS schema, relname AS table, n_live_tup AS live, n_dead_tup AS dead,
       round(100.0 * n_dead_tup / greatest(n_live_tup + n_dead_tup, 1), 1) AS dead_pct,
       last_vacuum, last_autovacuum, last_analyze, last_autoanalyze
FROM pg_stat_user_tables
ORDER BY n_dead_tup DESC
LIMIT 30;",
    },
    Check {
        title: "Tables read mostly by sequential scans",
        sql: "SELECT schemaname AS schema, relname AS table, seq_scan, seq_tup_read,
       idx_scan, n_live_tup AS rows,
       round(seq_tup_read::numeric / greatest(seq_scan, 1)) AS avg_rows_per_seq_scan
FROM pg_stat_user_tables
WHERE seq_scan > 0 AND n_live_tup > 10000
ORDER BY seq_tup_read DESC
LIMIT 30;",
    },
    Check {
        title: "Unused indexes (never scanned since stats reset)",
        sql: "SELECT s.schemaname AS schema, s.relname AS table, s.indexrelname AS index,
       pg_size_pretty(pg_relation_size(s.indexrelid)) AS size, s.idx_scan
FROM pg_stat_user_indexes s
JOIN pg_index i ON i.indexrelid = s.indexrelid
WHERE s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisprimary
ORDER BY pg_relation_size(s.indexrelid) DESC;",
    },
    Check {
        title: "Foreign keys without an index",
        sql: "SELECT c.conrelid::regclass AS table, c.conname AS foreign_key,
       string_agg(a.attname, ', ' ORDER BY k.i) AS columns,
       'CREATE INDEX ON ' || c.conrelid::regclass || ' (' || string_agg(quote_ident(a.attname), ', ' ORDER BY k.i) || ');' AS suggested
FROM pg_constraint c
CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY k(attnum, i)
JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
WHERE c.contype = 'f'
  AND NOT EXISTS (
    SELECT 1 FROM pg_index ix
    WHERE ix.indrelid = c.conrelid
      AND (ix.indkey::int2[])[0:array_length(c.conkey, 1) - 1] @> c.conkey)
GROUP BY c.conrelid, c.conname
ORDER BY 1, 2;",
    },
    Check {
        title: "Cache hit ratio and database sizes",
        sql: "SELECT datname AS database, pg_size_pretty(pg_database_size(datname)) AS size,
       round(100.0 * blks_hit / greatest(blks_hit + blks_read, 1), 2) AS cache_hit_pct,
       numbackends AS connections, xact_commit AS commits, xact_rollback AS rollbacks,
       deadlocks, temp_files, pg_size_pretty(temp_bytes) AS temp_bytes
FROM pg_stat_database
WHERE datname IS NOT NULL
ORDER BY pg_database_size(datname) DESC;",
    },
    Check {
        title: "Slowest statements (pg_stat_statements)",
        sql: "-- Needs the pg_stat_statements extension: CREATE EXTENSION pg_stat_statements;
SELECT calls, round(total_exec_time::numeric, 1) AS total_ms,
       round(mean_exec_time::numeric, 2) AS mean_ms, rows,
       left(query, 200) AS query
FROM pg_stat_statements
ORDER BY total_exec_time DESC
LIMIT 25;",
    },
    Check {
        title: "Server settings worth checking",
        sql: "SELECT name, setting, unit, short_desc
FROM pg_settings
WHERE name IN ('server_version', 'max_connections', 'shared_buffers', 'work_mem',
               'maintenance_work_mem', 'effective_cache_size', 'random_page_cost',
               'statement_timeout', 'idle_in_transaction_session_timeout',
               'autovacuum', 'default_transaction_read_only', 'timezone')
ORDER BY name;",
    },
];

/// One tab with every check, each statement runnable on its own (Cmd+Enter).
pub fn script() -> String {
    let mut out = String::from(
        "-- PostgreSQL activity & health. Put the cursor in a query and press Cmd+Enter.\n-- All of these only read.\n",
    );
    for c in CHECKS {
        out.push_str(&format!("\n-- {}\n{}\n", c.title, c.sql));
    }
    out
}

#[cfg(test)]
mod live {
    /// Every health check parses and runs:
    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test pg_health_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pg_health_live() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = crate::db::Db::connect(crate::config::ConnectionConfig { url, ..Default::default() }).await.unwrap();
            let mut failures = 0;
            for c in super::CHECKS {
                match db.run(c.sql).await {
                    Ok(o) => println!("OK   {} ({})", c.title, o.summary),
                    // pg_stat_statements is optional.
                    Err(e) if c.sql.contains("pg_stat_statements") => println!("SKIP {} ({e:#})", c.title),
                    Err(e) => {
                        failures += 1;
                        println!("FAIL {}: {e:#}", c.title);
                    }
                }
            }
            assert_eq!(failures, 0);
        });
    }
}
