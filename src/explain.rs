//! Postgres EXPLAIN (FORMAT JSON) parsed into a flat list of plan nodes for
//! the plan view: each node with its depth, cost/time share, and warnings
//! worth calling out (sequential scans over many rows, bad row estimates,
//! sorts spilling to disk).

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub depth: usize,
    /// "Seq Scan on orders o", "Hash Join", "Index Scan using orders_pkey on orders"...
    pub label: String,
    /// Extra lines: filters, join conditions, index conditions, sort keys.
    pub details: Vec<String>,
    /// Exclusive time in ms (ANALYZE) or exclusive cost (plain EXPLAIN).
    pub self_value: f64,
    /// Share of the plan's total (0..1), for the bar.
    pub share: f64,
    pub rows_estimated: f64,
    pub rows_actual: Option<f64>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    pub nodes: Vec<PlanNode>,
    pub analyzed: bool,
    pub planning_ms: Option<f64>,
    pub execution_ms: Option<f64>,
    pub total_cost: f64,
}

/// Wraps `sql` for a JSON plan. With `analyze`, the query really runs, so
/// callers only use it for reads (or inside a rolled-back transaction).
pub fn explain_sql(sql: &str, analyze: bool) -> String {
    let sql = sql.trim().trim_end_matches(';');
    if analyze {
        format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {sql}")
    } else {
        format!("EXPLAIN (FORMAT JSON) {sql}")
    }
}

pub fn parse(json: &str) -> Option<Plan> {
    let v: Value = serde_json::from_str(json).ok()?;
    let top = v.as_array()?.first()?;
    let root = top.get("Plan")?;
    let analyzed = root.get("Actual Total Time").is_some();
    let mut plan = Plan {
        analyzed,
        planning_ms: top.get("Planning Time").and_then(Value::as_f64),
        execution_ms: top.get("Execution Time").and_then(Value::as_f64),
        total_cost: root.get("Total Cost").and_then(Value::as_f64).unwrap_or(0.0),
        nodes: Vec::new(),
    };
    walk(root, 0, &mut plan.nodes, analyzed);
    let total: f64 = plan.nodes.iter().map(|n| n.self_value).sum::<f64>().max(f64::EPSILON);
    for n in &mut plan.nodes {
        n.share = (n.self_value / total).clamp(0.0, 1.0);
    }
    Some(plan)
}

fn num(node: &Value, key: &str) -> f64 {
    node.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn children(node: &Value) -> impl Iterator<Item = &Value> {
    node.get("Plans").and_then(Value::as_array).into_iter().flatten()
}

/// Inclusive time (ANALYZE: actual total time x loops) or total cost.
fn inclusive(node: &Value, analyzed: bool) -> f64 {
    if analyzed {
        num(node, "Actual Total Time") * num(node, "Actual Loops").max(1.0)
    } else {
        num(node, "Total Cost")
    }
}

fn walk(node: &Value, depth: usize, out: &mut Vec<PlanNode>, analyzed: bool) {
    let kind = node.get("Node Type").and_then(Value::as_str).unwrap_or("?");
    let mut label = kind.to_string();
    if let Some(strategy) = node.get("Strategy").and_then(Value::as_str) {
        if kind == "Aggregate" && strategy != "Plain" {
            label = format!("{strategy} {label}");
        }
    }
    if let Some(join) = node.get("Join Type").and_then(Value::as_str) {
        if join != "Inner" {
            label = format!("{label} ({join})");
        }
    }
    if let Some(index) = node.get("Index Name").and_then(Value::as_str) {
        label.push_str(&format!(" using {index}"));
    }
    if let Some(rel) = node.get("Relation Name").and_then(Value::as_str) {
        label.push_str(&format!(" on {rel}"));
        if let Some(alias) = node.get("Alias").and_then(Value::as_str) {
            if alias != rel {
                label.push_str(&format!(" {alias}"));
            }
        }
    }
    let mut details = Vec::new();
    for key in ["Index Cond", "Hash Cond", "Merge Cond", "Join Filter", "Filter", "Recheck Cond"] {
        if let Some(c) = node.get(key).and_then(Value::as_str) {
            details.push(format!("{key}: {c}"));
        }
    }
    if let Some(keys) = node.get("Sort Key").and_then(Value::as_array) {
        let keys: Vec<&str> = keys.iter().filter_map(Value::as_str).collect();
        details.push(format!("Sort Key: {}", keys.join(", ")));
    }
    if let Some(keys) = node.get("Group Key").and_then(Value::as_array) {
        let keys: Vec<&str> = keys.iter().filter_map(Value::as_str).collect();
        details.push(format!("Group Key: {}", keys.join(", ")));
    }
    let removed = num(node, "Rows Removed by Filter");
    if removed > 0.0 {
        details.push(format!("Rows removed by filter: {}", fmt_rows(removed)));
    }

    let rows_estimated = num(node, "Plan Rows");
    let loops = num(node, "Actual Loops").max(1.0);
    let rows_actual = analyzed.then(|| num(node, "Actual Rows") * loops);
    let self_value =
        (inclusive(node, analyzed) - children(node).map(|c| inclusive(c, analyzed)).sum::<f64>()).max(0.0);

    let mut warnings = Vec::new();
    let scanned = rows_actual.unwrap_or(rows_estimated) + removed;
    if kind == "Seq Scan" && scanned >= 10_000.0 {
        warnings.push(format!("Sequential scan over ~{} rows: an index on the filter columns may help", fmt_rows(scanned)));
    }
    if let Some(actual) = rows_actual {
        let (lo, hi) = (actual.min(rows_estimated).max(1.0), actual.max(rows_estimated).max(1.0));
        if hi / lo >= 10.0 && hi >= 1_000.0 {
            warnings.push(format!(
                "Row estimate off by {:.0}x (planned {}, got {}): try ANALYZE on the table",
                hi / lo,
                fmt_rows(rows_estimated),
                fmt_rows(actual)
            ));
        }
    }
    if node.get("Sort Space Type").and_then(Value::as_str) == Some("Disk") {
        warnings.push("Sort spilled to disk: raise work_mem or sort fewer rows".into());
    }
    if num(node, "Temp Written Blocks") > 0.0 {
        warnings.push(format!("Wrote {} temp blocks to disk", num(node, "Temp Written Blocks")));
    }

    out.push(PlanNode { depth, label, details, self_value, share: 0.0, rows_estimated, rows_actual, warnings });
    for c in children(node) {
        walk(c, depth + 1, out, analyzed);
    }
}

pub fn fmt_rows(n: f64) -> String {
    match n {
        n if n >= 1e9 => format!("{:.1}B", n / 1e9),
        n if n >= 1e6 => format!("{:.1}M", n / 1e6),
        n if n >= 1e4 => format!("{:.0}k", n / 1e3),
        n => format!("{n:.0}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANALYZED: &str = r#"[{"Plan": {"Node Type": "Hash Join", "Join Type": "Inner", "Total Cost": 500.0,
        "Plan Rows": 100, "Actual Rows": 5000, "Actual Loops": 1, "Actual Total Time": 40.0,
        "Hash Cond": "(o.customer_id = c.id)",
        "Plans": [
          {"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "o", "Total Cost": 300.0,
           "Plan Rows": 20000, "Actual Rows": 20000, "Actual Loops": 1, "Actual Total Time": 25.0,
           "Filter": "(status = 'paid')", "Rows Removed by Filter": 5000},
          {"Node Type": "Hash", "Total Cost": 100.0, "Plan Rows": 5000, "Actual Rows": 5000,
           "Actual Loops": 1, "Actual Total Time": 5.0,
           "Plans": [{"Node Type": "Index Scan", "Index Name": "customers_pkey", "Relation Name": "customers",
                      "Alias": "c", "Total Cost": 90.0, "Plan Rows": 5000, "Actual Rows": 5000,
                      "Actual Loops": 1, "Actual Total Time": 4.0}]}
        ]},
      "Planning Time": 0.3, "Execution Time": 41.2}]"#;

    #[test]
    fn parses_tree_and_times() {
        let p = parse(ANALYZED).unwrap();
        assert!(p.analyzed);
        assert_eq!(p.execution_ms, Some(41.2));
        let labels: Vec<_> = p.nodes.iter().map(|n| (n.depth, n.label.as_str())).collect();
        assert_eq!(
            labels,
            vec![
                (0, "Hash Join"),
                (1, "Seq Scan on orders o"),
                (1, "Hash"),
                (2, "Index Scan using customers_pkey on customers c"),
            ]
        );
        // Exclusive time: join 40 - 25 - 5 = 10; seq scan 25 is the biggest share.
        assert!((p.nodes[0].self_value - 10.0).abs() < 1e-9);
        assert!(p.nodes[1].share > p.nodes[0].share);
        assert!(p.nodes[0].details.iter().any(|d| d.starts_with("Hash Cond")));
    }

    #[test]
    fn flags_seq_scans_and_bad_estimates() {
        let p = parse(ANALYZED).unwrap();
        assert!(p.nodes[1].warnings.iter().any(|w| w.contains("Sequential scan")));
        assert!(p.nodes[0].warnings.iter().any(|w| w.contains("estimate off by 50x")));
        assert!(p.nodes[3].warnings.is_empty());
    }

    #[test]
    fn wraps_queries() {
        assert_eq!(explain_sql("select 1;", false), "EXPLAIN (FORMAT JSON) select 1");
        assert!(explain_sql("select 1", true).starts_with("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)"));
    }
}

#[cfg(test)]
mod live {
    /// Real plans parse (plain and ANALYZE, and a rolled-back write):
    /// `PGBLUE_LIVE_PG=postgres://you@localhost:5432/shop cargo test explain_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn explain_live() {
        let url = std::env::var("PGBLUE_LIVE_PG").expect("PGBLUE_LIVE_PG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let db = crate::db::Db::connect(crate::config::ConnectionConfig { url, ..Default::default() }).await.unwrap();
            let q = "SELECT c.country, count(*) FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.status = 'paid' GROUP BY 1";
            for analyze in [false, true] {
                let out = db.run(&super::explain_sql(q, analyze)).await.unwrap();
                let json = out.result.unwrap().rows[0][0].clone().unwrap();
                let plan = super::parse(&json).unwrap();
                for n in &plan.nodes {
                    println!("{}{} [{:.0}%] {:?}", "  ".repeat(n.depth), n.label, n.share * 100.0, n.warnings);
                }
                assert!(plan.nodes.len() >= 3);
                assert_eq!(plan.analyzed, analyze);
            }
            // ANALYZE of a write inside BEGIN/ROLLBACK leaves no change.
            let before = db.run("SELECT count(*) FROM orders WHERE notes = 'explain-test'").await.unwrap();
            let sql = format!("BEGIN; {}; ROLLBACK;", super::explain_sql("UPDATE orders SET notes = 'explain-test' WHERE id < 10", true));
            db.run(&sql).await.unwrap();
            let after = db.run("SELECT count(*) FROM orders WHERE notes = 'explain-test'").await.unwrap();
            assert_eq!(before.result.unwrap().rows, after.result.unwrap().rows);
        });
    }
}
