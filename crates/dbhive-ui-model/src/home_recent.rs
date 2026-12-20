//! Recent queries for the connections screen.
//!
//! The screen's side panel lists the last few statements that were run, so a
//! person coming back to the app can pick up where they stopped. Each row
//! names the connection it ran on; opening one connects (if needed) and puts
//! the statement in a new query tab. It is never run automatically.
//!
//! History outlives the profile it was recorded on, and it records every run,
//! so two rules keep the list useful: an entry whose connection was deleted
//! is left out (there is nothing to open it on), and the same statement on
//! the same connection is listed once, at its latest run.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use dbhive_core::models::{ConnectionProfile, QueryHistory};

use crate::history::{first_line, format_relative};

/// How many rows the panel shows.
pub const RECENT_LIMIT: usize = 8;

/// Longest summary kept; the row elides to its width anyway.
const SUMMARY_CHARS: usize = 120;

/// One row of the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentQuery {
    /// The history entry's id.
    pub id: String,
    pub connection_id: String,
    /// The first non-blank line of the statement.
    pub summary: String,
    /// The connection's name as it is today, not as it was recorded.
    pub connection_name: String,
    /// "5m ago" and friends.
    pub when: String,
}

/// The newest `limit` distinct statements whose connection still exists.
pub fn recent_queries(
    history: &[QueryHistory],
    profiles: &[ConnectionProfile],
    now: DateTime<Utc>,
    limit: usize,
) -> Vec<RecentQuery> {
    let mut entries: Vec<&QueryHistory> = history
        .iter()
        .filter(|h| !h.query.trim().is_empty())
        .collect();
    // ISO 8601 timestamps sort as text (see `history::filter_history`). The
    // sort is stable, so entries with equal stamps keep their stored order.
    entries.sort_by(|a, b| b.executed_at.cmp(&a.executed_at));

    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    let mut out = Vec::new();
    for h in entries {
        if out.len() >= limit {
            break;
        }
        let Some(profile) = profiles.iter().find(|p| p.id == h.connection_id) else {
            continue;
        };
        if !seen.insert((h.connection_id.as_str(), h.query.trim())) {
            continue;
        }
        out.push(RecentQuery {
            id: h.id.clone(),
            connection_id: h.connection_id.clone(),
            summary: first_line(&h.query, SUMMARY_CHARS),
            connection_name: profile.name.clone(),
            when: format_relative(&h.executed_at, now),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use dbhive_core::models::DbDriver;

    fn profile(id: &str, name: &str) -> ConnectionProfile {
        ConnectionProfile::new(
            id.to_string(),
            name.to_string(),
            DbDriver::Sqlite,
            String::new(),
            0,
            String::new(),
        )
    }

    fn entry(id: &str, conn: &str, sql: &str, at: &str) -> QueryHistory {
        let mut h = QueryHistory::new(
            conn.to_string(),
            "recorded name".to_string(),
            "main".to_string(),
            sql.to_string(),
            at.to_string(),
        );
        h.id = id.to_string();
        h
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 12, 0, 0).unwrap()
    }

    #[test]
    fn newest_first_with_todays_connection_name() {
        let profiles = [profile("a", "Analytics")];
        let history = [
            entry("1", "a", "SELECT 1", "2026-12-20T11:00:00Z"),
            entry("2", "a", "SELECT 2", "2026-12-20T11:55:00Z"),
        ];
        let rows = recent_queries(&history, &profiles, now(), RECENT_LIMIT);
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["2", "1"]
        );
        assert_eq!(rows[0].connection_name, "Analytics");
        assert_eq!(rows[0].when, "5m ago");
        assert_eq!(rows[1].when, "1h ago");
    }

    #[test]
    fn a_deleted_connection_is_left_out() {
        let profiles = [profile("a", "Analytics")];
        let history = [
            entry("1", "gone", "SELECT 1", "2026-12-20T11:59:00Z"),
            entry("2", "a", "SELECT 2", "2026-12-20T11:00:00Z"),
        ];
        let rows = recent_queries(&history, &profiles, now(), RECENT_LIMIT);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "2");
    }

    #[test]
    fn a_repeated_statement_is_listed_once_at_its_latest_run() {
        let profiles = [profile("a", "A"), profile("b", "B")];
        let history = [
            entry("1", "a", "SELECT 1", "2026-12-20T09:00:00Z"),
            entry("2", "a", "  SELECT 1\n", "2026-12-20T11:00:00Z"),
            // The same text on another connection is a different row.
            entry("3", "b", "SELECT 1", "2026-12-20T10:00:00Z"),
        ];
        let rows = recent_queries(&history, &profiles, now(), RECENT_LIMIT);
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["2", "3"]
        );
    }

    #[test]
    fn the_limit_counts_rows_shown_not_entries_read() {
        let profiles = [profile("a", "A")];
        let history: Vec<QueryHistory> = (0..20)
            .map(|i| {
                entry(
                    &i.to_string(),
                    if i % 2 == 0 { "a" } else { "gone" },
                    &format!("SELECT {}", i),
                    &format!("2026-12-20T10:{:02}:00Z", i),
                )
            })
            .collect();
        let rows = recent_queries(&history, &profiles, now(), 3);
        assert_eq!(
            rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            ["18", "16", "14"]
        );
    }

    #[test]
    fn the_summary_is_the_first_non_blank_line() {
        let profiles = [profile("a", "A")];
        let history = [
            entry(
                "1",
                "a",
                "\n\n  SELECT id\n    FROM t",
                "2026-12-20T11:00:00Z",
            ),
            entry("2", "a", "   \n ", "2026-12-20T11:30:00Z"),
        ];
        let rows = recent_queries(&history, &profiles, now(), RECENT_LIMIT);
        assert_eq!(rows.len(), 1, "a blank statement is not worth a row");
        assert_eq!(rows[0].summary, "SELECT id");
    }
}
