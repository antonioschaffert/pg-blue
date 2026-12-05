//! Salesforce driver: SOQL over the REST API, **read-only by design**.
//!
//! Only HTTP GETs are ever sent (`/query`, `/sobjects/.../describe`,
//! `/limits/recordCount`), and anything other than a SOQL `SELECT` is refused
//! before it leaves the app. There are no write paths for Salesforce, and the
//! UI hides INSERT/UPDATE/DELETE templates for these connections.
//!
//! Sign-in reuses the Salesforce CLI: `sf org display --target-org <alias>`
//! hands us a session for an org you've already logged into with
//! `sf org login web`. Nothing is written to disk; tokens stay in memory.
//! Alternatively an instance URL plus an access token can be given directly.

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::Value;
use tokio::sync::{Mutex, Notify};

use super::{ColumnInfo, ForeignKey, JsonColumn, QueryOutcome, RelKind, Relation, ResultSet, Schema};
use crate::config::ConnectionConfig;
use crate::json_shape::JsonShape;

/// The single "schema" all sObjects live in.
pub const SCHEMA: &str = "sobjects";
/// Rows fetched for one query before stopping (following nextRecordsUrl).
const MAX_ROWS: usize = 50_000;
/// Objects described eagerly at connect; others are described on demand.
const EAGER_CUSTOM: usize = 150;
const COMMON_OBJECTS: &[&str] = &[
    "Account", "Contact", "Lead", "Opportunity", "OpportunityLineItem", "Case", "User", "Task",
    "Event", "Campaign", "CampaignMember", "Product2", "Pricebook2", "PricebookEntry", "Order",
    "OrderItem", "Contract", "Asset", "Quote", "Note", "ContentDocument", "Profile", "Group",
];

#[derive(Clone)]
struct Session {
    instance_url: String,
    access_token: String,
    api_version: String,
}

/// How requests reach Salesforce.
enum Transport {
    /// Direct HTTPS with a bearer token.
    Direct(Mutex<Session>),
    /// Through `sf api request rest -X GET`, for CLI versions that won't hand
    /// out the access token. The token never leaves the CLI.
    Cli { org: String, api_version: Mutex<String> },
}

pub struct Salesforce {
    http: reqwest::Client,
    transport: Transport,
    /// `sf` org alias/username, when the session came from the CLI (so it can refresh).
    org: Option<String>,
    cancel: Notify,
}

/// Where the session comes from, parsed from a connection config.
enum Auth {
    /// `sf` CLI org alias or username ("" = the CLI's default org).
    Cli(String),
    /// Instance URL + access token typed in by hand.
    Token { instance_url: String, token: String },
}

fn auth_for(cfg: &ConnectionConfig) -> Auth {
    let url = cfg.url.trim();
    if let Some((scheme, rest)) = url.split_once("://") {
        if matches!(scheme.to_lowercase().as_str(), "salesforce" | "sf") {
            return Auth::Cli(rest.trim_end_matches('/').to_string());
        }
        if matches!(scheme.to_lowercase().as_str(), "https" | "http") && !cfg.password.is_empty() {
            return Auth::Token { instance_url: url.trim_end_matches('/').to_string(), token: cfg.password.clone() };
        }
    }
    if !cfg.host.trim().is_empty() && !cfg.password.is_empty() {
        let host = cfg.host.trim().trim_end_matches('/');
        let instance_url = if host.starts_with("http") { host.to_string() } else { format!("https://{host}") };
        return Auth::Token { instance_url, token: cfg.password.clone() };
    }
    Auth::Cli(cfg.database.trim().to_string())
}

/// The org alias a config points at, for display.
pub fn org_label(cfg: &ConnectionConfig) -> String {
    match auth_for(cfg) {
        Auth::Cli(org) if org.is_empty() => "default sf org".into(),
        Auth::Cli(org) => org,
        Auth::Token { instance_url, .. } => instance_url.trim_start_matches("https://").to_string(),
    }
}

/// Runs the Salesforce CLI with `args` and returns its JSON `result`.
/// GUI apps don't inherit the shell PATH, so this goes through a login shell
/// (where Homebrew's `sf` and `node` are on PATH). Arguments are passed as
/// positional parameters, never spliced into the command string.
async fn sf_cli(args: &[&str]) -> Result<Value> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let path = format!(
        "/opt/homebrew/bin:/usr/local/bin:{}",
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = tokio::process::Command::new(shell);
    cmd.arg("-lc").arg("sf \"$@\"").arg("sf").args(args).env("PATH", path).env("SF_AUTOUPDATE_DISABLE", "true");
    cmd.kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .context("the Salesforce CLI (sf) timed out")?
        .context("could not run the Salesforce CLI (sf). Install it with: brew install sf")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    // sf may print warnings before the JSON.
    let json_start = stdout.find('{').unwrap_or(0);
    let v: Value = serde_json::from_str(&stdout[json_start..]).map_err(|_| {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("command not found") {
            anyhow!("the Salesforce CLI (sf) isn't installed. Install it with: brew install sf")
        } else {
            anyhow!("sf {} failed: {}", args.first().unwrap_or(&""), err.trim())
        }
    })?;
    if v["status"].as_i64().unwrap_or(0) != 0 {
        let msg = v["message"].as_str().unwrap_or("unknown error");
        bail!("sf: {msg}");
    }
    Ok(v["result"].clone())
}

async fn cli_session(org: &str) -> Result<Session> {
    cli_session_opt(org).await?.ok_or_else(|| {
        anyhow!("the Salesforce CLI didn't return a usable session for '{org}'. Log in again: sf org login web --alias {org}")
    })
}

/// Like `cli_session`, but `Ok(None)` when `sf` knows the org yet won't
/// reveal a token (requests then go through `sf api request`).
async fn cli_session_opt(org: &str) -> Result<Option<Session>> {
    // Newer sf versions hide the access token in `org display` unless
    // --verbose is passed, so fall back to that. Only the access token and
    // instance URL are read; everything else (including sfdxAuthUrl) is dropped
    // and nothing is written to disk.
    let mut last_instance = String::new();
    for verbose in [false, true] {
        let mut args = vec!["org", "display", "--json"];
        if verbose {
            args.push("--verbose");
        }
        if !org.is_empty() {
            args.extend(["--target-org", org]);
        }
        let r = sf_cli(&args).await.with_context(|| {
            format!("could not get a session for '{org}'. Log in first with: sf org login web --alias {org}")
        })?;
        let field = |k: &str| r[k].as_str().unwrap_or_default().to_string();
        let (token, instance) = (field("accessToken"), field("instanceUrl"));
        last_instance = instance.clone();
        if instance.is_empty() || !looks_like_session(&token) {
            continue;
        }
        let v = field("apiVersion");
        return Ok(Some(Session {
            instance_url: instance,
            access_token: token,
            api_version: if v.is_empty() { "62.0".into() } else { v },
        }));
    }
    if last_instance.is_empty() {
        bail!("sf has no login for '{org}'. Log in with: sf org login web --alias {org}");
    }
    Ok(None)
}

/// `GET` through the CLI: `sf api request rest <path> -X GET -o <org>`.
/// The method is hard-coded to GET, keeping Salesforce read-only.
async fn sf_get(org: &str, path_and_query: &str) -> Result<Value> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let path = format!("/opt/homebrew/bin:/usr/local/bin:{}", std::env::var("PATH").unwrap_or_default());
    let mut cmd = tokio::process::Command::new(shell);
    cmd.arg("-lc")
        .arg("sf api request rest \"$1\" -X GET -o \"$2\"")
        .arg("sf")
        .arg(path_and_query)
        .arg(org)
        .env("PATH", path)
        .env("SF_AUTOUPDATE_DISABLE", "true")
        .env("SF_DISABLE_AUTOUPDATE", "true")
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(180), cmd.output())
        .await
        .context("the Salesforce CLI (sf) timed out")?
        .context("could not run the Salesforce CLI (sf)")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json_start = stdout.find(['[', '{']).unwrap_or(0);
    let body = &stdout[json_start..];
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    if !out.status.success() {
        if let Some(Value::Array(_)) = &parsed {
            return Err(api_error(reqwest::StatusCode::BAD_REQUEST, body));
        }
        let err = String::from_utf8_lossy(&out.stderr);
        let err: String = err.lines().filter(|l| !l.contains("update available")).collect::<Vec<_>>().join("\n");
        bail!("sf api request failed: {}", if err.trim().is_empty() { body.trim() } else { err.trim() });
    }
    parsed.context("Salesforce returned invalid JSON")
}

/// A Salesforce session ID / OAuth access token: `<15-18 char org id>!<secret>`.
fn looks_like_session(token: &str) -> bool {
    match token.split_once('!') {
        Some((org, secret)) => {
            org.starts_with("00D")
                && org.len() >= 15
                && org.chars().all(|c| c.is_ascii_alphanumeric())
                && secret.len() >= 20
                && !secret.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

/// Orgs the Salesforce CLI is logged into, as (alias or username, username).
pub async fn list_cli_orgs() -> Result<Vec<(String, String)>> {
    let r = sf_cli(&["org", "list", "--json"]).await?;
    let mut out: Vec<(String, String)> = Vec::new();
    if let Some(groups) = r.as_object() {
        for list in groups.values().filter_map(Value::as_array) {
            for o in list {
                let user = o["username"].as_str().unwrap_or_default().to_string();
                if user.is_empty() || out.iter().any(|(_, u)| *u == user) {
                    continue;
                }
                let alias = o["alias"].as_str().filter(|a| !a.is_empty()).unwrap_or(&user).to_string();
                out.push((alias, user));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Removes `--` line comments and `/* */` blocks (outside string literals),
/// which SOQL doesn't accept but the editor's templates use.
fn strip_comments(sql: &str) -> String {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                let start = i;
                i += 1;
                while i < b.len() && b[i] != b'\'' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i = (i + 1).min(b.len());
                out.push_str(&sql[start..i]);
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                out.push(' ');
            }
            _ => {
                let ch = sql[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

/// Splits on `;` outside string literals.
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_str = false;
    let mut escaped = false;
    for c in sql.chars() {
        if in_str {
            cur.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '\'' {
                in_str = false;
            }
            continue;
        }
        match c {
            '\'' => {
                in_str = true;
                cur.push(c);
            }
            ';' => out.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    out.push(cur);
    out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// The read-only guard: every statement must be a SOQL SELECT.
pub fn read_only_statements(sql: &str) -> Result<Vec<String>> {
    let stmts = split_statements(&strip_comments(sql));
    if stmts.is_empty() {
        bail!("nothing to run");
    }
    for s in &stmts {
        let first = s.split_whitespace().next().unwrap_or_default().to_uppercase();
        if first != "SELECT" {
            bail!(
                "Salesforce connections are read-only: only SOQL SELECT queries run here \
                 (got {first}). pg-blue never writes to Salesforce."
            );
        }
    }
    Ok(stmts)
}

/// Formats a Salesforce REST error body (`[{"errorCode", "message"}]`).
fn api_error(status: reqwest::StatusCode, body: &str) -> anyhow::Error {
    if let Ok(Value::Array(errs)) = serde_json::from_str::<Value>(body) {
        let msgs: Vec<String> = errs
            .iter()
            .map(|e| {
                format!(
                    "{}: {}",
                    e["errorCode"].as_str().unwrap_or("ERROR"),
                    e["message"].as_str().unwrap_or("").trim()
                )
            })
            .collect();
        if !msgs.is_empty() {
            return anyhow!(msgs.join("\n"));
        }
    }
    anyhow!("Salesforce returned HTTP {status}: {}", body.chars().take(300).collect::<String>())
}

/// A record field value as display text; nested parent records are
/// flattened into `Parent.Field` columns by `flatten`.
fn value_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

/// Flattens one record into (column, value) pairs in field order:
/// parent relationships become `Account.Name`, child subqueries a JSON
/// list of their records, and `attributes` is dropped.
fn flatten(prefix: &str, record: &serde_json::Map<String, Value>, out: &mut Vec<(String, Option<String>)>) {
    for (k, v) in record {
        if k == "attributes" {
            continue;
        }
        let name = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            Value::Object(o) if o.contains_key("records") && o.contains_key("totalSize") => {
                let records: Vec<Value> = o["records"]
                    .as_array()
                    .map(|rs| {
                        rs.iter()
                            .map(|r| {
                                let mut r = r.clone();
                                if let Some(m) = r.as_object_mut() {
                                    m.remove("attributes");
                                }
                                r
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push((name, Some(Value::Array(records).to_string())));
            }
            Value::Object(o) if o.contains_key("attributes") => flatten(&name, o, out),
            other => out.push((name, value_text(other))),
        }
    }
}

/// Turns query records into a result grid; columns are the union of
/// flattened fields in first-seen order.
fn records_to_result(records: &[Value], soql: &str) -> ResultSet {
    let mut columns: Vec<String> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut flat_rows = Vec::with_capacity(records.len());
    for r in records {
        let mut pairs = Vec::new();
        if let Some(o) = r.as_object() {
            flatten("", o, &mut pairs);
        }
        for (c, _) in &pairs {
            if !index.contains_key(c) {
                index.insert(c.clone(), columns.len());
                columns.push(c.clone());
            }
        }
        flat_rows.push(pairs);
    }
    if columns.is_empty() {
        columns = select_list(soql);
    }
    let rows = flat_rows
        .into_iter()
        .map(|pairs| {
            let mut row = vec![None; columns.len()];
            for (c, v) in pairs {
                if let Some(&i) = index.get(&c) {
                    row[i] = v;
                }
            }
            row
        })
        .collect();
    ResultSet { columns, rows }
}

/// Field names in a SELECT list (top-level commas), for empty results.
fn select_list(soql: &str) -> Vec<String> {
    let lc = soql.to_lowercase();
    let Some(start) = lc.find("select") else { return Vec::new() };
    let mut depth = 0i32;
    let mut fields = Vec::new();
    let mut cur = String::new();
    let body = &soql[start + 6..];
    let lc_body = &lc[start + 6..];
    for (i, c) in body.char_indices() {
        if depth == 0 && lc_body[i..].starts_with(" from ") || depth == 0 && lc_body[i..].starts_with("\nfrom") {
            break;
        }
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                fields.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    fields.push(cur);
    fields
        .into_iter()
        .map(|f| f.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|f| !f.is_empty())
        .collect()
}

impl Salesforce {
    pub async fn connect(cfg: &ConnectionConfig) -> Result<Salesforce> {
        let (transport, org) = match auth_for(cfg) {
            Auth::Cli(org) => match cli_session_opt(&org).await? {
                Some(session) => (Transport::Direct(Mutex::new(session)), Some(org)),
                None => (Transport::Cli { org: org.clone(), api_version: Mutex::new("62.0".into()) }, Some(org)),
            },
            Auth::Token { instance_url, token } => (
                Transport::Direct(Mutex::new(Session { instance_url, access_token: token, api_version: "62.0".into() })),
                None,
            ),
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(120))
            .user_agent("pg-blue")
            .build()?;
        let sf = Salesforce { http, transport, org, cancel: Notify::new() };
        // Check the session works (and settle the API version) before showing the workspace.
        let versions = sf.get_json("/services/data/").await?;
        if let Some(latest) = versions.as_array().and_then(|v| v.last()).and_then(|v| v["version"].as_str()) {
            match &sf.transport {
                Transport::Direct(s) => {
                    let mut s = s.lock().await;
                    if s.api_version.parse::<f32>().unwrap_or(0.0) > latest.parse::<f32>().unwrap_or(0.0) {
                        s.api_version = latest.to_string();
                    }
                }
                Transport::Cli { api_version, .. } => *api_version.lock().await = latest.to_string(),
            }
        }
        Ok(sf)
    }

    /// `GET` a path (absolute `/services/...`) with the session token,
    /// refreshing the session once through `sf` if it expired.
    async fn get_json(&self, path: &str) -> Result<Value> {
        self.get_with_query(path, &[]).await
    }

    async fn get_with_query(&self, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let session = match &self.transport {
            Transport::Cli { org, .. } => {
                let url = reqwest::Url::parse_with_params(&format!("https://x{path}"), query)?;
                let pq = match url.query() {
                    Some(q) => format!("{}?{q}", url.path()),
                    None => url.path().to_string(),
                };
                return sf_get(org, &pq).await;
            }
            Transport::Direct(s) => s,
        };
        for attempt in 0..2 {
            let s = session.lock().await.clone();
            let resp = self
                .http
                .get(format!("{}{path}", s.instance_url))
                .query(query)
                .bearer_auth(&s.access_token)
                .header("Accept", "application/json")
                .send()
                .await
                .with_context(|| format!("could not reach {}", s.instance_url))?;
            let status = resp.status();
            let body = resp.text().await?;
            if status == reqwest::StatusCode::UNAUTHORIZED && attempt == 0 {
                if let Some(org) = &self.org {
                    let fresh = cli_session(org).await?;
                    *session.lock().await = fresh;
                    continue;
                }
                bail!("the Salesforce session expired; paste a fresh access token");
            }
            if !status.is_success() {
                return Err(api_error(status, &body));
            }
            return serde_json::from_str(&body).context("Salesforce returned invalid JSON");
        }
        unreachable!()
    }

    async fn api(&self, rest: &str) -> String {
        let v = match &self.transport {
            Transport::Direct(s) => s.lock().await.api_version.clone(),
            Transport::Cli { api_version, .. } => api_version.lock().await.clone(),
        };
        format!("/services/data/v{v}{rest}")
    }

    pub async fn cancel(&self) -> Result<()> {
        // The REST query is one HTTP request (plus pages); dropping it stops it.
        self.cancel.notify_waiters();
        Ok(())
    }

    pub async fn run(&self, sql: &str) -> Result<QueryOutcome> {
        let started = Instant::now();
        let stmts = read_only_statements(sql)?;
        let cancelled = self.cancel.notified();
        tokio::pin!(cancelled);
        let mut last = None;
        let mut summary = String::new();
        for soql in stmts {
            let fetch = self.query_all(&soql);
            let (records, total, truncated) = tokio::select! {
                r = fetch => r?,
                _ = &mut cancelled => bail!("query cancelled"),
            };
            // `SELECT COUNT() FROM X` has no records, only totalSize.
            let set = if records.is_empty() && soql.to_lowercase().contains("count()") {
                ResultSet { columns: vec!["count".into()], rows: vec![vec![Some(total.to_string())]] }
            } else {
                records_to_result(&records, &soql)
            };
            summary = if truncated {
                format!("{} of {total} records (stopped at {MAX_ROWS})", set.rows.len())
            } else {
                format!("{} records", (total as usize).max(set.rows.len()))
            };
            last = Some(set);
        }
        Ok(QueryOutcome { result: last, summary, elapsed: started.elapsed(), notices: Vec::new(), txn: Default::default() })
    }

    /// Runs one SOQL query, following `nextRecordsUrl` up to `MAX_ROWS`.
    async fn query_all(&self, soql: &str) -> Result<(Vec<Value>, u64, bool)> {
        let path = self.api("/query").await;
        let mut page = self.get_with_query(&path, &[("q", soql)]).await?;
        let total = page["totalSize"].as_u64().unwrap_or(0);
        let mut records: Vec<Value> = Vec::new();
        loop {
            if let Some(rs) = page["records"].as_array() {
                records.extend(rs.iter().cloned());
            }
            let done = page["done"].as_bool().unwrap_or(true);
            let next = page["nextRecordsUrl"].as_str().map(str::to_string);
            match next {
                Some(next) if !done && records.len() < MAX_ROWS => page = self.get_json(&next).await?,
                Some(_) if !done => return Ok((records, total, true)),
                _ => return Ok((records, total, false)),
            }
        }
    }

    /// Lists queryable sObjects; describes the common ones and custom objects
    /// up front, the rest when they're opened (see `describe`).
    pub async fn load_schema(&self) -> Result<Schema> {
        let global = self.get_json(&self.api("/sobjects").await).await?;
        let mut names: Vec<(String, bool)> = global["sobjects"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|o| o["queryable"].as_bool() == Some(true))
            .filter_map(|o| Some((o["name"].as_str()?.to_string(), o["custom"].as_bool().unwrap_or(false))))
            .collect();
        names.sort();

        let counts: HashMap<String, i64> = match self.get_json(&self.api("/limits/recordCount").await).await {
            Ok(v) => v["sObjects"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| Some((o["name"].as_str()?.to_string(), o["count"].as_i64()?)))
                .collect(),
            Err(_) => HashMap::new(),
        };

        let mut eager: Vec<String> = COMMON_OBJECTS
            .iter()
            .filter(|n| names.iter().any(|(x, _)| x == *n))
            .map(|n| n.to_string())
            .collect();
        eager.extend(
            names
                .iter()
                .filter(|(n, custom)| *custom && n.ends_with("__c"))
                .take(if matches!(self.transport, Transport::Cli { .. }) { 0 } else { EAGER_CUSTOM })
                .map(|(n, _)| n.clone()),
        );

        let mut schema = Schema::default();
        let mut relations: BTreeMap<String, Relation> = names
            .iter()
            .map(|(n, _)| {
                (
                    n.clone(),
                    Relation {
                        schema: SCHEMA.into(),
                        name: n.clone(),
                        kind: RelKind::Table,
                        columns: Vec::new(),
                        estimated_rows: counts.get(n).copied().unwrap_or(0),
                    },
                )
            })
            .collect();

        // Describe in parallel, a few at a time.
        use futures::StreamExt as _;
        let described: Vec<(String, Result<Value>)> = futures::stream::iter(eager)
            .map(|n| async move {
                let path = self.api(&format!("/sobjects/{n}/describe")).await;
                let r = self.get_json(&path).await;
                (n, r)
            })
            .buffer_unordered(if matches!(self.transport, Transport::Cli { .. }) { 6 } else { 8 })
            .collect()
            .await;
        for (name, desc) in described {
            if let (Ok(desc), Some(rel)) = (desc, relations.get_mut(&name)) {
                apply_describe(&mut schema, rel, &desc);
            }
        }
        schema.schemas.insert(SCHEMA.into(), relations.into_values().collect());
        Ok(schema)
    }

    /// Describes one sObject (fields, lookups, child relationships).
    pub async fn describe(&self, name: &str) -> Result<(Relation, Schema)> {
        let path = self.api(&format!("/sobjects/{name}/describe")).await;
        let desc = self.get_json(&path).await?;
        let mut rel = Relation {
            schema: SCHEMA.into(),
            name: desc["name"].as_str().unwrap_or(name).to_string(),
            kind: RelKind::Table,
            columns: Vec::new(),
            estimated_rows: 0,
        };
        let mut extra = Schema::default();
        apply_describe(&mut extra, &mut rel, &desc);
        Ok((rel, extra))
    }

    pub async fn load_json_shapes(&self, _columns: Vec<JsonColumn>) -> HashMap<JsonColumn, JsonShape> {
        HashMap::new()
    }
}

/// Fills a relation's columns from a describe result, and records its
/// lookups (as foreign keys plus relationship names) and child relationships.
fn apply_describe(schema: &mut Schema, rel: &mut Relation, desc: &Value) {
    rel.columns.clear();
    for f in desc["fields"].as_array().into_iter().flatten() {
        let Some(name) = f["name"].as_str() else { continue };
        let ty = f["type"].as_str().unwrap_or("string").to_string();
        rel.columns.push(ColumnInfo {
            name: name.to_string(),
            data_type: ty.clone(),
            has_default: f["defaultedOnCreate"].as_bool().unwrap_or(false) || !f["createable"].as_bool().unwrap_or(true),
            not_null: !f["nillable"].as_bool().unwrap_or(true),
            comment: f["label"].as_str().filter(|l| *l != name).map(str::to_string),
        });
        if ty == "reference" {
            let target = f["referenceTo"].as_array().and_then(|t| t.first()).and_then(Value::as_str);
            if let Some(target) = target {
                schema.foreign_keys.push(ForeignKey {
                    from_schema: SCHEMA.into(),
                    from_table: rel.name.clone(),
                    from_columns: vec![name.to_string()],
                    to_schema: SCHEMA.into(),
                    to_table: target.to_string(),
                    to_columns: vec!["Id".into()],
                });
            }
            if let Some(rn) = f["relationshipName"].as_str() {
                schema.sf_parents.insert(
                    (rel.name.to_lowercase(), rn.to_lowercase()),
                    (rn.to_string(), target.unwrap_or_default().to_string()),
                );
            }
        }
    }
    let children: Vec<(String, String)> = desc["childRelationships"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| Some((c["relationshipName"].as_str()?.to_string(), c["childSObject"].as_str()?.to_string())))
        .collect();
    if !children.is_empty() {
        schema.sf_children.insert(rel.name.clone(), children);
    }
    schema.primary_keys.insert((SCHEMA.into(), rel.name.clone()), vec!["Id".into()]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_selects_get_through() {
        assert_eq!(
            read_only_statements("-- Recent accounts\nSELECT Id FROM Account LIMIT 5;").unwrap(),
            vec!["SELECT Id FROM Account LIMIT 5"]
        );
        for write in [
            "DELETE FROM Account",
            "update Account set Name = 'x'",
            "SELECT Id FROM Account; DELETE FROM Contact",
            "INSERT INTO Lead (LastName) VALUES ('x')",
            "/* SELECT */ UPSERT Account",
        ] {
            let err = read_only_statements(write).unwrap_err().to_string();
            assert!(err.contains("read-only"), "{write}: {err}");
        }
        // Semicolons and dashes inside literals don't split or strip.
        assert_eq!(
            read_only_statements("SELECT Id FROM Case WHERE Subject = 'a; -- b'").unwrap(),
            vec!["SELECT Id FROM Case WHERE Subject = 'a; -- b'"]
        );
    }

    #[test]
    fn records_flatten_parents_and_children() {
        let records: Vec<Value> = serde_json::from_str(
            r#"[
              {"attributes": {"type": "Contact"}, "Id": "003A", "Name": "Ada",
               "Account": {"attributes": {"type": "Account"}, "Name": "Acme", "Owner": {"attributes": {}, "Alias": "jdoe"}},
               "Cases": {"totalSize": 1, "done": true, "records": [{"attributes": {}, "Subject": "Help"}]}},
              {"attributes": {"type": "Contact"}, "Id": "003B", "Name": null, "Account": null, "Cases": null}
            ]"#,
        )
        .unwrap();
        let rs = records_to_result(&records, "SELECT Id FROM Contact");
        assert_eq!(rs.columns, vec!["Id", "Name", "Account.Name", "Account.Owner.Alias", "Cases", "Account"]);
        assert_eq!(rs.rows[0][2].as_deref(), Some("Acme"));
        assert_eq!(rs.rows[0][3].as_deref(), Some("jdoe"));
        assert_eq!(rs.rows[0][4].as_deref(), Some(r#"[{"Subject":"Help"}]"#));
        assert_eq!(rs.rows[1][1], None);
    }

    #[test]
    fn empty_results_keep_the_select_list() {
        let rs = records_to_result(&[], "SELECT Id, Account.Name, (SELECT Id FROM Cases), COUNT(Id) FROM Contact");
        assert_eq!(rs.columns, vec!["Id", "Account.Name", "(SELECT Id FROM Cases)", "COUNT(Id)"]);
    }

    #[test]
    fn session_tokens_are_recognised() {
        assert!(looks_like_session("00D5g000004abcD!AQ0AQExampleExampleExampleExample.xyz"));
        assert!(!looks_like_session("[some placeholder text instead of a token]"));
        assert!(!looks_like_session(""));
        assert!(!looks_like_session("00D5g000004abcD!short"));
    }

    #[test]
    fn auth_from_config() {
        let cfg = |url: &str, host: &str, pw: &str, db: &str| ConnectionConfig {
            url: url.into(),
            host: host.into(),
            password: pw.into(),
            database: db.into(),
            ..Default::default()
        };
        assert!(matches!(auth_for(&cfg("salesforce://my-org", "", "", "")), Auth::Cli(o) if o == "my-org"));
        assert!(matches!(auth_for(&cfg("", "", "", "dev")), Auth::Cli(o) if o == "dev"));
        assert!(matches!(
            auth_for(&cfg("", "acme.my.salesforce.com", "tok", "")),
            Auth::Token { instance_url, .. } if instance_url == "https://acme.my.salesforce.com"
        ));
    }
}

#[cfg(test)]
mod live {
    use crate::config::{ConnectionConfig, DbKind};
    use crate::db::Db;

    /// Read-only smoke test against a real org you're logged into with `sf`:
    /// `PGBLUE_SF_ORG=my-alias cargo test salesforce_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn salesforce_live() {
        let org = std::env::var("PGBLUE_SF_ORG").expect("PGBLUE_SF_ORG");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let cfg = ConnectionConfig { kind: DbKind::Salesforce, url: format!("salesforce://{org}"), ..Default::default() };
            let db = Db::connect(cfg).await.unwrap();
            let schema = db.load_schema().await.unwrap();
            let account = schema.find(None, "Account").expect("Account object");
            assert!(account.columns.iter().any(|c| c.name == "Name"));
            println!("{} objects; Account has {} fields", schema.relations().count(), account.columns.len());
            let out = db.run("SELECT Id, Name, Owner.Name FROM Account ORDER BY Name LIMIT 5").await.unwrap();
            println!("{} -> {:?}", out.summary, out.result.as_ref().map(|r| &r.columns));
            assert!(db.run("DELETE FROM Account").await.is_err(), "writes are refused");
        });
    }
}
