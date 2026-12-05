//! A small, conservative SQL formatter: uppercases keywords and puts major
//! clauses on their own lines. It never touches string literals, quoted
//! identifiers or comments, so the statement's meaning can't change.

const CLAUSES: &[&str] = &[
    "SELECT", "FROM", "WHERE", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET", "UNION ALL", "UNION",
    "INTERSECT", "EXCEPT", "VALUES", "SET", "RETURNING", "OUTPUT", "LEFT JOIN", "RIGHT JOIN", "INNER JOIN",
    "FULL JOIN", "CROSS JOIN", "JOIN", "INSERT INTO", "UPDATE", "DELETE FROM", "WITH",
];

const KEYWORDS: &[&str] = &[
    "select", "from", "where", "and", "or", "not", "null", "is", "in", "exists", "between", "like", "ilike",
    "join", "left", "right", "inner", "full", "outer", "cross", "on", "using", "group", "order", "by", "having",
    "limit", "offset", "as", "distinct", "union", "all", "intersect", "except", "insert", "into", "values",
    "update", "set", "delete", "returning", "with", "case", "when", "then", "else", "end", "asc", "desc",
    "nulls", "first", "last", "true", "false", "begin", "commit", "rollback", "top", "output", "over",
    "partition", "window", "lateral", "fetch", "next", "rows", "only", "count", "sum", "avg", "min", "max",
    "coalesce", "cast", "interval",
];

enum Tok {
    Word(String),
    Other(String),
}

fn lex(sql: &str) -> Vec<Tok> {
    let chars: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        if c == '\'' || c == '"' || c == '`' || c == '[' {
            let close = if c == '[' { ']' } else { c };
            i += 1;
            while i < chars.len() && chars[i] != close {
                i += 1;
            }
            i = (i + 1).min(chars.len());
            out.push(Tok::Other(chars[start..i].iter().collect()));
        } else if c == '-' && chars.get(i + 1) == Some(&'-') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            out.push(Tok::Other(chars[start..i].iter().collect()));
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            out.push(Tok::Other(chars[start..i].iter().collect()));
        } else if c.is_alphanumeric() || c == '_' {
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '$') {
                i += 1;
            }
            out.push(Tok::Word(chars[start..i].iter().collect()));
        } else if c.is_whitespace() {
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            out.push(Tok::Other(" ".into()));
        } else {
            i += 1;
            out.push(Tok::Other(c.to_string()));
        }
    }
    out
}

/// Formats one or more statements. Returns the input unchanged if it holds
/// a comment (keeps the author's layout around their notes).
pub fn format(sql: &str) -> String {
    let toks = lex(sql);
    if toks.iter().any(|t| matches!(t, Tok::Other(s) if s.starts_with("--") || s.starts_with("/*"))) {
        return sql.to_string();
    }
    // Uppercase keywords, keep everything else.
    let words: Vec<String> = toks
        .iter()
        .map(|t| match t {
            Tok::Word(w) if KEYWORDS.contains(&w.to_lowercase().as_str()) => w.to_uppercase(),
            Tok::Word(w) | Tok::Other(w) => w.clone(),
        })
        .collect();
    let mut out = String::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < words.len() {
        let w = &words[i];
        match w.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            _ => {}
        }
        // A clause keyword (possibly two words) at paren depth 0 starts a line
        // (unless it already opens one, e.g. right after a statement break).
        if depth == 0 && matches!(toks[i], Tok::Word(_)) && !out.ends_with('\n') {
            let next_word = words[i + 1..].iter().find(|x| x.as_str() != " ").cloned().unwrap_or_default();
            let two = format!("{w} {next_word}");
            let is_clause = CLAUSES.contains(&two.as_str()) || CLAUSES.contains(&w.as_str());
            // Don't break `ORDER BY` / `GROUP BY` inside window specs or `INSERT INTO` mid-word.
            if is_clause && !out.trim_end().is_empty() && !out.trim_end().ends_with('(') {
                let joins_left = matches!(w.as_str(), "LEFT" | "RIGHT" | "INNER" | "FULL" | "CROSS");
                let prev = out.trim_end().split_whitespace().last().unwrap_or("").to_string();
                let after_join_word = matches!(prev.as_str(), "LEFT" | "RIGHT" | "INNER" | "FULL" | "CROSS" | "UNION" | "INSERT" | "DELETE" | "ORDER" | "GROUP");
                if !after_join_word || joins_left {
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push('\n');
                    out.push_str(w);
                    i += 1;
                    continue;
                }
            }
        }
        if w == " " {
            if !out.ends_with(' ') && !out.ends_with('\n') && !out.ends_with('(') {
                out.push(' ');
            }
        } else if w == ";" {
            while out.ends_with(' ') {
                out.pop();
            }
            out.push_str(";\n");
            // Skip whitespace after a statement end.
            while words.get(i + 1).is_some_and(|x| x == " ") {
                i += 1;
            }
            if i + 1 < words.len() {
                out.push('\n');
            }
        } else {
            if w == ")" {
                while out.ends_with(' ') {
                    out.pop();
                }
            }
            out.push_str(w);
        }
        i += 1;
    }
    let mut out = out.trim().to_string();
    // Comma-separated select lists: one column per line when long.
    out = out
        .lines()
        .map(|l| {
            if l.starts_with("SELECT ") && l.len() > 80 {
                split_top_level_commas(l)
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    out
}

fn split_top_level_commas(line: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    let mut in_str: Option<char> = None;
    for c in line.chars() {
        match in_str {
            Some(q) => {
                out.push(c);
                if c == q {
                    in_str = None;
                }
                continue;
            }
            None if matches!(c, '\'' | '"' | '`') => {
                in_str = Some(c);
                out.push(c);
                continue;
            }
            None => {}
        }
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if c == ',' && depth == 0 {
            out.push_str(",\n ");
        } else {
            out.push(c);
        }
    }
    out.replace("\n  ", "\n  ")
}

#[cfg(test)]
mod tests {
    use super::format;

    #[test]
    fn formats_clauses_and_keywords() {
        assert_eq!(
            format("select id, name from users u left join orders o on o.user_id = u.id where u.active and o.total > 10 order by id desc limit 5"),
            "SELECT id, name\nFROM users u\nLEFT JOIN orders o ON o.user_id = u.id\nWHERE u.active AND o.total > 10\nORDER BY id DESC\nLIMIT 5"
        );
    }

    #[test]
    fn leaves_literals_and_quoted_names_alone() {
        let out = format("select \"From\", 'where x' from t where a = 'select'");
        assert_eq!(out, "SELECT \"From\", 'where x'\nFROM t\nWHERE a = 'select'");
    }

    #[test]
    fn subqueries_stay_inline() {
        assert_eq!(
            format("select * from t where id in (select id from u where x = 1)"),
            "SELECT *\nFROM t\nWHERE id IN (SELECT id FROM u WHERE x = 1)"
        );
    }

    #[test]
    fn keeps_commented_sql_untouched() {
        let sql = "-- note\nselect 1";
        assert_eq!(format(sql), sql);
    }

    #[test]
    fn multiple_statements() {
        assert_eq!(format("select 1; select 2;"), "SELECT 1;\n\nSELECT 2;");
    }
}
