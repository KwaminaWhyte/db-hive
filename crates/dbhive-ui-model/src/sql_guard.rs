//! Warns before a statement that can destroy data runs.
//!
//! Covers `DELETE` or `UPDATE` with no top-level `WHERE`, `DROP` of any
//! object, `TRUNCATE`, `ALTER TABLE ... DROP ...` and the Redis commands
//! `FLUSHALL` and `FLUSHDB`. Keywords that appear inside string literals,
//! quoted identifiers, dollar-quoted bodies or comments never count:
//! `SELECT 'DROP TABLE x'` is safe.
//!
//! This is a speed bump, not a parser. It reads one statement at a time as a
//! stream of words with their parenthesis depth, which is enough to catch the
//! mistakes people actually make (forgetting a `WHERE`) and to see through a
//! leading `WITH ...` or `EXPLAIN ANALYZE`, without pretending to understand
//! every dialect.
//!
//! The guard is not told which database the text is for, and the dialects
//! disagree about what is a string: a backslash escapes a quote in MySQL but
//! not in standard SQL, `#` starts a comment in MySQL and is an operator in
//! PostgreSQL, `"x"` is a string in MySQL and a name elsewhere. So the text is
//! read both ways and a statement is reported when either reading finds it
//! risky. Being asked once too often is the cheap mistake here.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    DeleteWithoutWhere,
    UpdateWithoutWhere,
    DropObject,
    Truncate,
    DropColumn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub kind: Kind,
    /// One line saying what will happen, e.g. "DELETE without WHERE removes every row of users".
    pub description: String,
    /// The statement, trimmed, for showing in the confirmation.
    pub statement: String,
}

/// How quoting and comments are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    /// Only `'...'` strings and `--`, `/* */` comments: what [`masked`] has
    /// always produced, and what the completion logic is written against.
    Plain,
    /// Standard SQL as PostgreSQL, SQLite and SQL Server read it: `"x"` is a
    /// name, `$tag$...$tag$` is a string, a backslash is an ordinary
    /// character except in `E'...'`, block comments nest.
    Standard,
    /// MySQL and MariaDB: a backslash escapes, `"x"` is a string, `#` starts
    /// a comment, and `/*! ... */` is code the server runs. Dollar quoting is
    /// honoured here too although MySQL has none: nobody writes `$$` in a
    /// MySQL script, and without it every PostgreSQL function body would be
    /// reported for the statements inside it.
    MySql,
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// Blank a quoted string starting at `i` (the opening quote). Returns the
/// index after it. One space per byte keeps offsets aligned with the
/// original.
fn blank_quoted(b: &[u8], mut i: usize, quote: u8, backslash: bool, out: &mut String) -> usize {
    out.push(' ');
    i += 1;
    while i < b.len() {
        if backslash && b[i] == b'\\' && i + 1 < b.len() {
            out.push_str("  ");
            i += 2;
            continue;
        }
        if b[i] == quote {
            if i + 1 < b.len() && b[i + 1] == quote {
                out.push_str("  ");
                i += 2;
                continue;
            }
            out.push(' ');
            i += 1;
            break;
        }
        out.push(' ');
        i += 1;
    }
    i
}

/// Neutralise a quoted identifier starting at `i`: the quotes stay and every
/// byte between them becomes `_`, so it is still one word at the same
/// offsets (the caller reads the real name from the original text) but can
/// no longer be mistaken for a keyword, a `;` or a parenthesis.
fn keep_identifier(b: &[u8], mut i: usize, quote: u8, out: &mut String) -> usize {
    out.push(quote as char);
    i += 1;
    while i < b.len() {
        if b[i] == quote {
            if i + 1 < b.len() && b[i + 1] == quote {
                out.push_str("__");
                i += 2;
                continue;
            }
            out.push(quote as char);
            i += 1;
            break;
        }
        out.push('_');
        i += 1;
    }
    i
}

/// If a PostgreSQL dollar-quote tag (`$$` or `$name$`) opens at `i`, the
/// index one past its closing `$`. `$1` is a parameter, and a `$` inside a
/// name (`a$b`) is part of the name.
fn dollar_tag_end(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && (is_ident_byte(b[i - 1]) || b[i - 1] == b'$') {
        return None;
    }
    let mut j = i + 1;
    if j < b.len() && b[j].is_ascii_digit() {
        return None;
    }
    while j < b.len() && is_ident_byte(b[j]) {
        j += 1;
    }
    (j < b.len() && b[j] == b'$').then_some(j + 1)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Replace string literals and comments with spaces, keeping byte offsets, so
/// the result can be scanned for keywords and `;` without false hits. What
/// counts as a string or a comment depends on `flavor`.
fn mask(sql: &str, flavor: Flavor) -> String {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    // Inside a MySQL `/*! ... */`, whose content is code.
    let mut executable = false;
    while i < b.len() {
        let c = b[i];
        let next = b.get(i + 1).copied();
        if c == b'\'' {
            let backslash = match flavor {
                Flavor::Plain => false,
                Flavor::MySql => true,
                // E'...' is the one standard-flavoured string with escapes.
                Flavor::Standard => {
                    i > 0
                        && (b[i - 1] == b'e' || b[i - 1] == b'E')
                        && (i < 2 || !is_ident_byte(b[i - 2]))
                }
            };
            i = blank_quoted(b, i, b'\'', backslash, &mut out);
        } else if c == b'"' && flavor == Flavor::MySql {
            i = blank_quoted(b, i, b'"', true, &mut out);
        } else if (c == b'"' && flavor == Flavor::Standard)
            || (c == b'`' && flavor != Flavor::Plain)
        {
            i = keep_identifier(b, i, c, &mut out);
        } else if c == b'$' && flavor != Flavor::Plain && dollar_tag_end(b, i).is_some() {
            let body = dollar_tag_end(b, i).unwrap();
            let tag = &b[i..body];
            // Unterminated: everything to the end is inside the string.
            let end = find_bytes(&b[body..], tag)
                .map(|p| body + p + tag.len())
                .unwrap_or(b.len());
            for _ in i..end {
                out.push(' ');
            }
            i = end;
        } else if (c == b'-' && next == Some(b'-')) || (c == b'#' && flavor == Flavor::MySql) {
            while i < b.len() && b[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
        } else if executable && c == b'*' && next == Some(b'/') {
            out.push_str("  ");
            i += 2;
            executable = false;
        } else if c == b'/' && next == Some(b'*') {
            let bang = match (b.get(i + 2), b.get(i + 3)) {
                (Some(b'!'), _) => Some(3),
                (Some(b'M'), Some(b'!')) => Some(4), // MariaDB
                _ => None,
            };
            if let (Flavor::MySql, Some(len)) = (flavor, bang) {
                // Blank the opener and its version number, keep the code.
                let mut end = i + len;
                while end < b.len() && b[end].is_ascii_digit() {
                    end += 1;
                }
                for _ in i..end {
                    out.push(' ');
                }
                i = end;
                executable = true;
                continue;
            }
            out.push_str("  ");
            i += 2;
            let mut depth = 1;
            while i < b.len() {
                if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    out.push_str("  ");
                    i += 2;
                } else if flavor == Flavor::Standard && b[i] == b'/' && b.get(i + 1) == Some(&b'*')
                {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else {
                    out.push(if b[i] == b'\n' { '\n' } else { ' ' });
                    i += 1;
                }
            }
            if i < b.len() {
                out.push_str("  ");
                i += 2;
            }
        } else {
            // Copy whole characters, not bytes, so multi-byte text survives.
            let ch = sql[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// `sql` with string literals and comments blanked out, byte offsets intact.
/// Shared with the completion logic so both agree on what is code.
pub fn masked(sql: &str) -> String {
    mask(sql, Flavor::Plain)
}

/// Statements of `sql` as `(byte offset, trimmed text)`, split on every `;`
/// that `masked` (a masking of `sql`) still shows. Statements with nothing
/// to run, empty or only a comment, are dropped.
fn split_spans<'a>(sql: &'a str, masked: &str) -> Vec<(usize, &'a str)> {
    let mut out = Vec::new();
    let mut push = |start: usize, end: usize| {
        if masked[start..end].trim().is_empty() {
            return;
        }
        let raw = &sql[start..end];
        let lead = raw.len() - raw.trim_start().len();
        out.push((start + lead, raw.trim()));
    };
    let mut start = 0;
    for (i, c) in masked.char_indices() {
        if c == ';' {
            push(start, i);
            start = i + 1;
        }
    }
    push(start, sql.len());
    out
}

/// Statements of `sql`, split on `;` outside literals and comments. Empty
/// statements are dropped.
pub fn split_statements(sql: &str) -> Vec<String> {
    split_spans(sql, &mask(sql, Flavor::Standard))
        .into_iter()
        .map(|(_, s)| s.to_string())
        .collect()
}

/// One word of a masked statement.
struct Token {
    /// Upper-cased, for keyword comparison.
    up: String,
    start: usize,
    end: usize,
    /// Which pair of parentheses the word sits directly in: 0 is the
    /// statement itself, and every `(` opens a new number. Two words share a
    /// group only when they are at the same level of the same parentheses.
    group: usize,
    /// The first word after its group's `(`.
    opens_group: bool,
}

fn tokens(masked: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut stack = vec![0usize];
    let mut groups = 0usize;
    let mut fresh = false;
    let mut word: Option<usize> = None;
    let mut end_word = |from: &mut Option<usize>, to: usize, group: usize, fresh: &mut bool| {
        if let Some(start) = from.take() {
            out.push(Token {
                up: masked[start..to].to_ascii_uppercase(),
                start,
                end: to,
                group,
                opens_group: std::mem::take(fresh),
            });
        }
    };
    for (i, c) in masked.char_indices() {
        if c.is_whitespace() || c == '(' || c == ')' || c == ',' {
            end_word(&mut word, i, *stack.last().unwrap(), &mut fresh);
            if c == '(' {
                groups += 1;
                stack.push(groups);
                fresh = true;
            } else if c == ')' {
                if stack.len() > 1 {
                    stack.pop();
                }
                fresh = false;
            }
        } else if word.is_none() {
            word = Some(i);
        }
    }
    end_word(&mut word, masked.len(), *stack.last().unwrap(), &mut fresh);
    out
}

/// Words that can begin the statement proper after `WITH ...` or `EXPLAIN`.
const STATEMENT_KEYWORDS: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "VALUES", "REPLACE", "TABLE", "WITH",
    "TRUNCATE", "DROP", "ALTER", "CREATE", "EXECUTE", "DECLARE",
];

/// `ALTER TABLE ... DROP <this>` takes nothing away that holds data.
const HARMLESS_ALTER_DROPS: &[&str] = &["DEFAULT", "NOT", "IDENTITY", "EXPRESSION"];

/// The name following the word at `index`, read from the original text so a
/// quoted name comes out as written.
fn name_after(statement: &str, ts: &[Token], index: Option<usize>) -> String {
    index
        .and_then(|i| ts.get(i + 1))
        .map(|t| {
            statement[t.start..t.end]
                .trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']')
                .to_string()
        })
        .unwrap_or_default()
}

/// A `DELETE` or `UPDATE` at `at` with no `WHERE` of its own. A `WHERE`
/// inside a subquery belongs to the subquery: it sits in another group.
fn dml_without_where(statement: &str, ts: &[Token], at: usize) -> Option<(Kind, String)> {
    let group = ts[at].group;
    let own = |kw: &str| {
        ts.iter()
            .enumerate()
            .skip(at + 1)
            .find(|(_, t)| t.group == group && t.up == kw)
            .map(|(i, _)| i)
    };
    if own("WHERE").is_some() {
        return None;
    }
    match ts[at].up.as_str() {
        "DELETE" => Some((
            Kind::DeleteWithoutWhere,
            format!(
                "DELETE without WHERE removes every row of {}",
                name_after(statement, ts, own("FROM"))
            ),
        )),
        "UPDATE" => Some((
            Kind::UpdateWithoutWhere,
            format!(
                "UPDATE without WHERE changes every row of {}",
                name_after(statement, ts, Some(at))
            ),
        )),
        _ => None,
    }
}

/// Step over `EXPLAIN` and its options, at `at`. Returns the index of the
/// statement being explained when it will really run (`ANALYZE`), and `None`
/// when the plan is only shown.
fn explained_statement(ts: &[Token], at: usize) -> Option<usize> {
    let group = ts[at].group;
    let mut analyze = false;
    for (i, t) in ts.iter().enumerate().skip(at + 1) {
        if t.up == "ANALYZE" || t.up == "ANALYSE" {
            // `EXPLAIN (ANALYZE false)` switches it off again.
            let off = ts
                .get(i + 1)
                .is_some_and(|n| matches!(n.up.as_str(), "FALSE" | "OFF" | "0"));
            analyze = !off;
        } else if t.group == group && STATEMENT_KEYWORDS.contains(&t.up.as_str()) {
            return analyze.then_some(i);
        }
    }
    None
}

/// What is risky about one statement, if anything. `statement` is the
/// original text and `masked` the same bytes with literals blanked.
fn inspect(statement: &str, masked: &str) -> Option<(Kind, String)> {
    let ts = tokens(masked);
    let mut at = 0;
    // A data-changing statement inside a CTE, found on the way to the
    // statement proper: `WITH gone AS (DELETE FROM t RETURNING *) SELECT ...`.
    let mut in_cte: Option<(Kind, String)> = None;

    // Step over what can stand in front of the statement proper.
    loop {
        let first = ts.get(at)?;
        match first.up.as_str() {
            "EXPLAIN" => at = explained_statement(&ts, at)?,
            "WITH" => {
                let group = first.group;
                let main = ts.iter().enumerate().skip(at + 1).find(|(_, t)| {
                    t.group == group
                        && t.up != "WITH"
                        && STATEMENT_KEYWORDS.contains(&t.up.as_str())
                });
                let stop = main.map(|(i, _)| i).unwrap_or(ts.len());
                for i in at + 1..stop {
                    if in_cte.is_none() && ts[i].opens_group {
                        in_cte = dml_without_where(statement, &ts, i);
                    }
                }
                match main {
                    Some((i, _)) => at = i,
                    None => return in_cte,
                }
            }
            _ => break,
        }
    }

    let first = &ts[at];
    let group = first.group;
    let next = ts.get(at + 1).map(|t| t.up.as_str());
    let found = match first.up.as_str() {
        "DELETE" | "UPDATE" => dml_without_where(statement, &ts, at),
        "DROP" => next.map(|object| {
            // `DROP MATERIALIZED VIEW`, `DROP TEMPORARY TABLE`, ...
            let object = match (object, ts.get(at + 2)) {
                ("MATERIALIZED" | "TEMPORARY" | "TEMP" | "FOREIGN", Some(t)) => {
                    format!("{} {}", object, t.up)
                }
                _ => object.to_string(),
            };
            let holds_data = ["TABLE", "DATABASE", "SCHEMA"]
                .iter()
                .any(|k| object.ends_with(k));
            let description = if holds_data {
                format!("DROP {} permanently deletes it and its data", object)
            } else {
                format!("DROP {} permanently deletes it", object)
            };
            (Kind::DropObject, description)
        }),
        "TRUNCATE" => Some((
            Kind::Truncate,
            "TRUNCATE removes every row and cannot be rolled back on most databases".to_string(),
        )),
        // Redis. Only as the command itself: a key or value by that name is
        // not the first word.
        "FLUSHALL" | "FLUSHDB" => Some((
            Kind::Truncate,
            format!(
                "{} deletes every key of {}",
                first.up,
                if first.up == "FLUSHALL" {
                    "every database on the server"
                } else {
                    "the current database"
                }
            ),
        )),
        "ALTER" if ts.iter().any(|t| t.group == group && t.up == "TABLE") => ts
            .iter()
            .enumerate()
            .skip(at + 1)
            .filter(|(_, t)| t.group == group && t.up == "DROP")
            .find_map(|(i, _)| {
                let what = ts.get(i + 1).map(|t| t.up.as_str()).unwrap_or("");
                if HARMLESS_ALTER_DROPS.contains(&what) {
                    return None;
                }
                Some(match what {
                    "CONSTRAINT" | "PRIMARY" | "FOREIGN" | "INDEX" | "KEY" | "CHECK" => {
                        format!("ALTER TABLE ... DROP {} removes it from the table", what)
                    }
                    "PARTITION" => {
                        "ALTER TABLE ... DROP PARTITION deletes the partition and its rows"
                            .to_string()
                    }
                    _ => "ALTER TABLE ... DROP COLUMN deletes the column and its data".to_string(),
                })
            })
            .map(|description| (Kind::DropColumn, description)),
        _ => None,
    };
    found.or(in_cte)
}

/// Risky statements of `sql` under one reading of its quoting, with the byte
/// offset each starts at.
fn warnings_as(sql: &str, flavor: Flavor) -> Vec<(usize, Warning)> {
    let masked = mask(sql, flavor);
    split_spans(sql, &masked)
        .into_iter()
        .filter_map(|(start, statement)| {
            let (kind, description) = inspect(statement, &masked[start..start + statement.len()])?;
            Some((
                start,
                Warning {
                    kind,
                    description,
                    statement: statement.to_string(),
                },
            ))
        })
        .collect()
}

/// Everything in `sql` that deserves a second look, one entry per risky
/// statement, in the order they appear.
pub fn warnings(sql: &str) -> Vec<Warning> {
    let mut found = warnings_as(sql, Flavor::Standard);
    // The MySQL reading only adds what the standard one did not see.
    for (start, warning) in warnings_as(sql, Flavor::MySql) {
        let known = found
            .iter()
            .any(|(_, w)| w.kind == warning.kind && w.statement == warning.statement);
        if !known {
            found.push((start, warning));
        }
    }
    found.sort_by_key(|(start, _)| *start);
    found.into_iter().map(|(_, w)| w).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(sql: &str) -> Vec<Kind> {
        warnings(sql).into_iter().map(|w| w.kind).collect()
    }

    #[test]
    fn delete_and_update_without_where_warn_but_with_where_do_not() {
        assert_eq!(kinds("DELETE FROM users"), vec![Kind::DeleteWithoutWhere]);
        assert_eq!(
            kinds("update users set active = false"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert!(kinds("DELETE FROM users WHERE id = 1").is_empty());
        assert!(kinds("UPDATE users SET a = 1 WHERE id = 2").is_empty());
    }

    #[test]
    fn the_description_names_the_table() {
        let w = warnings("DELETE FROM \"audit_log\"");
        assert!(
            w[0].description.contains("audit_log"),
            "{}",
            w[0].description
        );
        let w = warnings("UPDATE orders SET x = 1");
        assert!(w[0].description.contains("orders"));
    }

    #[test]
    fn drops_truncate_and_drop_column_warn() {
        assert_eq!(kinds("DROP TABLE t"), vec![Kind::DropObject]);
        assert_eq!(kinds("drop database shop"), vec![Kind::DropObject]);
        assert_eq!(
            kinds("DROP SCHEMA IF EXISTS s CASCADE"),
            vec![Kind::DropObject]
        );
        assert_eq!(kinds("TRUNCATE TABLE logs"), vec![Kind::Truncate]);
        assert_eq!(kinds("ALTER TABLE t DROP COLUMN c"), vec![Kind::DropColumn]);
    }

    #[test]
    fn dropping_any_kind_of_object_is_flagged() {
        for sql in [
            "DROP INDEX idx",
            "DROP VIEW v",
            "DROP MATERIALIZED VIEW mv",
            "DROP FUNCTION f(int)",
            "DROP TRIGGER trg ON t",
            "DROP SEQUENCE s",
            "DROP TYPE mood",
            "DROP PROCEDURE p",
            "DROP TEMPORARY TABLE tmp",
            "drop role app",
        ] {
            assert_eq!(kinds(sql), vec![Kind::DropObject], "{sql}");
        }
        // Tables, schemas and databases still say that the data goes too.
        assert!(warnings("DROP TABLE t")[0].description.contains("its data"));
        assert!(!warnings("DROP INDEX i")[0].description.contains("its data"));
        assert!(warnings("DROP MATERIALIZED VIEW mv")[0]
            .description
            .contains("MATERIALIZED VIEW"));
        // A word, not a statement.
        assert!(kinds("SELECT drop_count FROM stats").is_empty());
        assert!(kinds("DROP").is_empty());
    }

    #[test]
    fn a_where_only_counts_at_the_top_level_of_its_own_statement() {
        // The WHERE of a subquery does not rescue the outer statement.
        assert_eq!(
            kinds("UPDATE t SET a=(SELECT 1 WHERE true)"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert_eq!(
            kinds("UPDATE t SET a = 1 FROM (SELECT id FROM s WHERE x > 1) q"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert_eq!(
            kinds("DELETE FROM t USING (SELECT 1 WHERE true) x"),
            vec![Kind::DeleteWithoutWhere]
        );
        // A top-level WHERE with subqueries inside it is fine.
        assert!(kinds("UPDATE t SET a=1 WHERE id IN (SELECT id FROM s)").is_empty());
        assert!(kinds("UPDATE t SET a=1 WHERE id IN (SELECT id FROM s WHERE y = 2)").is_empty());
        assert!(
            kinds("UPDATE t SET a=(SELECT max(x) FROM s WHERE s.id = t.id) WHERE t.id = 3")
                .is_empty()
        );
        assert!(kinds("DELETE FROM t WHERE(id = 1)").is_empty());
        assert!(kinds("DELETE FROM t\nWHERE\n  id = 1").is_empty());
        assert!(kinds("DELETE FROM t WHERE EXISTS (SELECT 1 FROM s)").is_empty());
        // Statements where UPDATE is not the statement are left alone.
        assert!(kinds("SELECT * FROM t FOR UPDATE").is_empty());
        assert!(kinds("INSERT INTO t VALUES (1) ON CONFLICT (id) DO UPDATE SET a = 1").is_empty());
        assert!(kinds("INSERT INTO t VALUES (1) ON DUPLICATE KEY UPDATE a = 1").is_empty());
    }

    #[test]
    fn a_cte_prefix_is_skipped_to_reach_the_real_statement() {
        assert_eq!(
            kinds("WITH old AS (SELECT id FROM t WHERE age > 9) DELETE FROM t"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert_eq!(
            kinds("with a as (select 1), b (x) as (select 2 where true) update t set y = 1"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert_eq!(
            kinds("WITH RECURSIVE r AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) DELETE FROM t"),
            vec![Kind::DeleteWithoutWhere]
        );
        let w = warnings("WITH old AS (SELECT 1) DELETE FROM \"audit log\"");
        assert!(
            w[0].description.contains("audit log"),
            "{}",
            w[0].description
        );

        // With its own WHERE the statement is fine, and so is a plain query.
        assert!(kinds(
            "WITH old AS (SELECT id FROM t) DELETE FROM t WHERE id IN (SELECT id FROM old)"
        )
        .is_empty());
        assert!(kinds("WITH a AS (SELECT 1 WHERE true) SELECT * FROM a").is_empty());
        assert!(kinds("WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a").is_empty());

        // PostgreSQL runs a DELETE or UPDATE written inside a CTE.
        assert_eq!(
            kinds("WITH gone AS (DELETE FROM t RETURNING *) SELECT count(*) FROM gone"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert!(kinds(
            "WITH gone AS (DELETE FROM t WHERE id = 1 RETURNING *) SELECT * FROM gone WHERE true"
        )
        .is_empty());
        // And a WHERE of the outer query does not excuse the one inside.
        assert_eq!(
            kinds("WITH up AS (UPDATE t SET a = 1 RETURNING *) SELECT * FROM up WHERE a = 1"),
            vec![Kind::UpdateWithoutWhere]
        );
    }

    #[test]
    fn explain_only_counts_when_it_runs_the_statement() {
        // Showing a plan changes nothing.
        assert!(kinds("EXPLAIN DELETE FROM t").is_empty());
        assert!(kinds("EXPLAIN (VERBOSE, FORMAT JSON) DELETE FROM t").is_empty());
        assert!(kinds("EXPLAIN (ANALYZE false) DELETE FROM t").is_empty());
        assert!(kinds("EXPLAIN QUERY PLAN DELETE FROM t").is_empty());
        assert!(kinds("explain format=json update t set a = 1").is_empty());
        // ANALYZE executes it.
        assert_eq!(
            kinds("EXPLAIN ANALYZE DELETE FROM t"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert_eq!(
            kinds("explain analyse verbose update t set a = 1"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert_eq!(
            kinds("EXPLAIN (ANALYZE, BUFFERS) UPDATE t SET a = 1"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert_eq!(
            kinds("EXPLAIN (ANALYZE true) WITH x AS (SELECT 1) DELETE FROM t"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert!(kinds("EXPLAIN ANALYZE DELETE FROM t WHERE id = 1").is_empty());
        assert!(kinds("EXPLAIN ANALYZE SELECT * FROM t").is_empty());
    }

    #[test]
    fn alter_table_drop_is_flagged_unless_it_drops_no_data() {
        for sql in [
            "ALTER TABLE t DROP COLUMN c",
            "ALTER TABLE t DROP c",
            "ALTER TABLE t DROP COLUMN IF EXISTS c CASCADE",
            "ALTER TABLE t DROP CONSTRAINT t_pkey",
            "ALTER TABLE t DROP PRIMARY KEY",
            "ALTER TABLE t DROP PARTITION p2019",
            "ALTER TABLE t ADD COLUMN d int, DROP COLUMN c",
            "alter table if exists only t drop constraint fk",
        ] {
            assert_eq!(kinds(sql), vec![Kind::DropColumn], "{sql}");
        }
        assert!(warnings("ALTER TABLE t DROP CONSTRAINT x")[0]
            .description
            .contains("CONSTRAINT"));
        for sql in [
            "ALTER TABLE t ALTER COLUMN c DROP DEFAULT",
            "ALTER TABLE t ALTER COLUMN c DROP NOT NULL",
            "ALTER TABLE t ADD COLUMN dropped_at timestamp",
            "ALTER TABLE t RENAME TO u",
            "ALTER TABLE t ADD CHECK (state <> 'DROP')",
            "ALTER INDEX i RENAME TO j",
        ] {
            assert!(kinds(sql).is_empty(), "{sql}");
        }
    }

    #[test]
    fn redis_flush_commands_are_flagged_only_as_the_command() {
        assert_eq!(kinds("FLUSHALL"), vec![Kind::Truncate]);
        assert_eq!(kinds("flushdb"), vec![Kind::Truncate]);
        assert_eq!(kinds("FLUSHALL ASYNC"), vec![Kind::Truncate]);
        assert!(warnings("FLUSHDB")[0].description.contains("FLUSHDB"));
        assert!(kinds("GET flushall").is_empty());
        assert!(kinds("SET key FLUSHDB").is_empty());
        assert!(kinds("SELECT flushall FROM t").is_empty());
    }

    #[test]
    fn dollar_quoted_bodies_are_not_code() {
        assert!(kinds("SELECT $$DROP TABLE x; DELETE FROM t$$").is_empty());
        assert!(kinds("SELECT $fn$ TRUNCATE t; $$ still inside $$ $fn$").is_empty());
        assert!(kinds(
            "CREATE FUNCTION f() RETURNS void AS $body$ BEGIN DELETE FROM t; END $body$ LANGUAGE plpgsql"
        )
        .is_empty());
        assert!(kinds("DO $$ BEGIN UPDATE t SET a = 1; END $$").is_empty());
        // A WHERE inside the body does not rescue the statement around it.
        assert_eq!(
            kinds("UPDATE t SET note = $$ WHERE $$"),
            vec![Kind::UpdateWithoutWhere]
        );
        // What follows the closing tag is code again.
        assert_eq!(
            kinds("SELECT $a$ x $a$; DROP TABLE t"),
            vec![Kind::DropObject]
        );
        // `$1` is a parameter and `a$b` a name: neither opens a string.
        assert_eq!(
            kinds("DELETE FROM t WHERE id = $1; DELETE FROM u"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert_eq!(
            kinds("SELECT a$b FROM t; TRUNCATE x; SELECT c$d FROM t"),
            vec![Kind::Truncate]
        );
        assert_eq!(
            split_statements("SELECT $$a;b$$; SELECT 2"),
            vec!["SELECT $$a;b$$", "SELECT 2"]
        );
    }

    #[test]
    fn quoted_identifiers_are_names_not_keywords() {
        assert!(kinds("SELECT \"DROP TABLE x\" FROM t").is_empty());
        assert!(kinds("SELECT `drop` FROM `truncate`").is_empty());
        assert!(kinds("SELECT 1 AS \"a; DELETE FROM t\"").is_empty());
        // A column called "where" is not a WHERE clause.
        assert_eq!(
            kinds("UPDATE t SET \"where\" = 1"),
            vec![Kind::UpdateWithoutWhere]
        );
        assert_eq!(kinds("DELETE FROM `where`"), vec![Kind::DeleteWithoutWhere]);
        // A parenthesis in a name does not confuse the depth.
        assert!(kinds("UPDATE t SET \"a(\" = 1 WHERE id = 2").is_empty());
        // The description still shows the name as written.
        let w = warnings("DELETE FROM `order items`");
        assert!(
            w[0].description.ends_with("order items"),
            "{}",
            w[0].description
        );
        let w = warnings("UPDATE \"Sales\" SET x = 1");
        assert!(w[0].description.ends_with("Sales"), "{}", w[0].description);
        assert!(kinds("DELETE FROM \"t\" WHERE \"id\" = 1").is_empty());
    }

    #[test]
    fn mysql_hash_comments_and_backslash_escapes_are_understood() {
        // A keyword after `#` is a comment in MySQL and nothing runs.
        assert!(kinds("SELECT 1 # DROP TABLE t").is_empty());
        assert!(kinds("# TRUNCATE t\nSELECT 1").is_empty());
        // A WHERE hidden in a `#` comment does not rescue the DELETE (MySQL),
        // though the standard reading sees a WHERE there.
        assert_eq!(
            kinds("DELETE FROM t # WHERE id = 1"),
            vec![Kind::DeleteWithoutWhere]
        );
        // A backslash keeps a MySQL string open across quotes and `;`.
        assert!(kinds(r#"SELECT "say \"hi\"; TRUNCATE t""#).is_empty());
        assert!(kinds(r"SELECT 'a\\'").is_empty());
        // The string ends at the second quote in MySQL: the DELETE is real.
        assert_eq!(
            kinds(r"SELECT 'it\'s'; DELETE FROM t"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert_eq!(kinds(r"SELECT 'a\\'; DROP TABLE t"), vec![Kind::DropObject]);
        // PostgreSQL escape strings follow the same rule.
        assert!(kinds(r"SELECT E'it\'s; DROP TABLE x'").is_empty());
    }

    #[test]
    fn when_the_dialects_disagree_the_risky_reading_wins() {
        // Standard SQL: the string is `a\` and the DROP runs. MySQL: all of
        // it is one string. The guard cannot know, so it asks.
        assert_eq!(
            kinds(r"SELECT 'a\'; DROP TABLE x; --'"),
            vec![Kind::DropObject]
        );
        // The same with the quote escaped in the middle: harmless in MySQL,
        // while the standard reading has the string end at `\'`.
        assert_eq!(
            kinds(r"SELECT 'it\'s; DROP TABLE x'"),
            vec![Kind::DropObject]
        );
        // PostgreSQL: `#` is an operator and the DROP runs. MySQL: a comment.
        assert_eq!(kinds("SELECT 5 # 3; DROP TABLE x"), vec![Kind::DropObject]);
        // MySQL runs the content of `/*! ... */`.
        assert_eq!(kinds("/*!50000 DROP TABLE x */"), vec![Kind::DropObject]);
        // MySQL ends a block comment at the first `*/`; PostgreSQL nests.
        assert_eq!(
            kinds("/* a /* b */ DROP TABLE x; /* */ SELECT 1"),
            vec![Kind::DropObject]
        );
        // One statement both readings agree on is reported once.
        assert_eq!(kinds("DELETE FROM t"), vec![Kind::DeleteWithoutWhere]);
        assert_eq!(
            kinds("DELETE FROM a; SELECT 'x\\y'; TRUNCATE b"),
            vec![Kind::DeleteWithoutWhere, Kind::Truncate]
        );
    }

    #[test]
    fn the_shared_mask_is_unchanged_for_completion() {
        // `masked` feeds completion, which needs quoted names and dollar
        // bodies left as they are.
        assert_eq!(masked("SELECT \"a\" FROM `b`"), "SELECT \"a\" FROM `b`");
        assert_eq!(masked("SELECT $$x$$ # y"), "SELECT $$x$$ # y");
        assert_eq!(masked("SELECT 'a''b' -- c"), "SELECT            ");
        assert_eq!(masked("a /* b\nc */ d"), "a     \n     d");
    }

    #[test]
    fn keywords_inside_strings_and_comments_do_not_count() {
        assert!(kinds("SELECT 'DROP TABLE x'").is_empty());
        assert!(kinds("SELECT 'it''s; DELETE FROM t'").is_empty());
        assert!(kinds("-- DROP TABLE t\nSELECT 1").is_empty());
        assert!(kinds("/* TRUNCATE t; */ SELECT 1").is_empty());
        // A WHERE hidden in a comment does not rescue the DELETE.
        assert_eq!(
            kinds("DELETE FROM t -- WHERE id = 1"),
            vec![Kind::DeleteWithoutWhere]
        );
        assert_eq!(
            kinds("DELETE FROM t WHERE_ok"),
            vec![Kind::DeleteWithoutWhere]
        );
    }

    #[test]
    fn every_risky_statement_in_a_script_is_reported_in_order() {
        let w = warnings("SELECT 1; DELETE FROM a; UPDATE b SET x=1 WHERE y=2; TRUNCATE c;");
        let k: Vec<Kind> = w.iter().map(|w| w.kind).collect();
        assert_eq!(k, vec![Kind::DeleteWithoutWhere, Kind::Truncate]);
        assert_eq!(w[0].statement, "DELETE FROM a");
    }

    #[test]
    fn splitting_ignores_semicolons_in_literals_and_comment_only_tails() {
        assert_eq!(
            split_statements("SELECT 'a;b'; SELECT 2;"),
            vec!["SELECT 'a;b'", "SELECT 2"]
        );
        assert_eq!(split_statements("SELECT 1; -- done"), vec!["SELECT 1"]);
        assert!(split_statements("   ").is_empty());
    }

    #[test]
    fn non_ascii_text_survives_masking() {
        assert!(kinds("SELECT 'café'; SELECT 'naïve -- x'").is_empty());
        assert_eq!(kinds("DELETE FROM résumés"), vec![Kind::DeleteWithoutWhere]);
    }
}
