//! SQL syntax highlighting as coloured runs per line.
//!
//! Slint's editable text cannot style spans (`TextInput` is one colour;
//! `StyledText` can colour spans but is read-only). The editor therefore
//! draws a layer of coloured runs underneath a transparent `TextInput`, and
//! this module produces that layer.
//!
//! Output is per line, never spanning a newline, because each line is laid
//! out as its own row at the input's exact line height. That is what keeps
//! the two layers aligned.

/// Token classes the palette distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyword,
    String,
    Number,
    Comment,
    Operator,
    Identifier,
    Whitespace,
}

/// A run of text on one line with one kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub kind: Kind,
}

const KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CHECK",
    "COLUMN",
    "COMMIT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "DATABASE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "ELSE",
    "END",
    "EXCEPT",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GROUP",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LEFT",
    "LIKE",
    "LIMIT",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "REFERENCES",
    "RETURNING",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "SELECT",
    "SET",
    "TABLE",
    "THEN",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WITH",
];

fn is_keyword(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    KEYWORDS.binary_search(&upper.as_str()).is_ok()
}

/// Split SQL into lines of runs.
///
/// Block comments and quoted strings may span lines; their state carries
/// across the newline so the continuation is coloured correctly.
pub fn highlight(sql: &str) -> Vec<Vec<Run>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Carry {
        None,
        BlockComment,
        Quote(char),
    }

    let mut lines = Vec::new();
    let mut carry = Carry::None;

    for raw_line in sql.split('\n') {
        let chars: Vec<char> = raw_line.chars().collect();
        let mut runs: Vec<Run> = Vec::new();
        let mut i = 0;

        let mut push = |runs: &mut Vec<Run>, text: String, kind: Kind| {
            if text.is_empty() {
                return;
            }
            match runs.last_mut() {
                Some(last) if last.kind == kind => last.text.push_str(&text),
                _ => runs.push(Run { text, kind }),
            }
        };

        while i < chars.len() {
            match carry {
                Carry::BlockComment => {
                    let start = i;
                    while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                        i += 1;
                    }
                    if i < chars.len() {
                        i += 2;
                        carry = Carry::None;
                    }
                    push(&mut runs, chars[start..i].iter().collect(), Kind::Comment);
                    continue;
                }
                Carry::Quote(q) => {
                    let start = i;
                    while i < chars.len() {
                        if chars[i] == q {
                            // A doubled quote is an escaped quote, not the end.
                            if chars.get(i + 1) == Some(&q) {
                                i += 2;
                                continue;
                            }
                            i += 1;
                            carry = Carry::None;
                            break;
                        }
                        i += 1;
                    }
                    push(&mut runs, chars[start..i].iter().collect(), Kind::String);
                    continue;
                }
                Carry::None => {}
            }

            let c = chars[i];
            if c == '-' && chars.get(i + 1) == Some(&'-') {
                push(&mut runs, chars[i..].iter().collect(), Kind::Comment);
                break;
            }
            if c == '/' && chars.get(i + 1) == Some(&'*') {
                carry = Carry::BlockComment;
                push(&mut runs, "/*".into(), Kind::Comment);
                i += 2;
                continue;
            }
            if c == '\'' || c == '"' || c == '`' {
                carry = Carry::Quote(c);
                push(&mut runs, c.to_string(), Kind::String);
                i += 1;
                continue;
            }
            if c.is_whitespace() {
                let start = i;
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
                push(
                    &mut runs,
                    chars[start..i].iter().collect(),
                    Kind::Whitespace,
                );
                continue;
            }
            if c.is_ascii_digit() {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    i += 1;
                }
                push(&mut runs, chars[start..i].iter().collect(), Kind::Number);
                continue;
            }
            if c.is_alphanumeric() || c == '_' {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let kind = if is_keyword(&word) {
                    Kind::Keyword
                } else {
                    Kind::Identifier
                };
                push(&mut runs, word, kind);
                continue;
            }
            push(&mut runs, c.to_string(), Kind::Operator);
            i += 1;
        }

        lines.push(runs);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &[Run]) -> Vec<(String, Kind)> {
        line.iter().map(|r| (r.text.clone(), r.kind)).collect()
    }

    #[test]
    fn keyword_list_is_sorted_for_binary_search() {
        let mut sorted = KEYWORDS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, KEYWORDS, "KEYWORDS must stay sorted");
    }

    #[test]
    fn classifies_a_simple_select() {
        let lines = highlight("SELECT id FROM users WHERE n = 10;");
        assert_eq!(lines.len(), 1);
        let k = kinds(&lines[0]);
        assert_eq!(k[0], ("SELECT".into(), Kind::Keyword));
        assert!(k.contains(&("users".into(), Kind::Identifier)));
        assert!(k.contains(&("10".into(), Kind::Number)));
    }

    #[test]
    fn runs_reassemble_to_exactly_the_input() {
        // The overlay only aligns if the coloured layer draws the same
        // characters as the input, in the same places.
        let sql = "select *\n  from t -- note\n\n/* a\n b */ where s = 'it''s'";
        let rebuilt: Vec<String> = highlight(sql)
            .iter()
            .map(|l| l.iter().map(|r| r.text.as_str()).collect::<String>())
            .collect();
        assert_eq!(rebuilt.join("\n"), sql);
    }

    #[test]
    fn empty_lines_are_kept_as_lines() {
        assert_eq!(highlight("a\n\nb").len(), 3);
        assert!(highlight("a\n\nb")[1].is_empty());
    }

    #[test]
    fn block_comments_and_strings_carry_across_lines() {
        let lines = highlight("/* one\ntwo */ x\n'multi\nline' y");
        assert_eq!(lines[1][0].kind, Kind::Comment);
        assert_eq!(lines[1][0].text, "two */");
        assert_eq!(lines[3][0].kind, Kind::String);
        assert_eq!(lines[3][0].text, "line'");
    }

    #[test]
    fn doubled_quotes_do_not_end_a_string() {
        let k = kinds(&highlight("'it''s' x")[0]);
        assert_eq!(k[0], ("'it''s'".into(), Kind::String));
    }

    #[test]
    fn keywords_are_case_insensitive() {
        assert_eq!(highlight("select")[0][0].kind, Kind::Keyword);
    }
}

/// Colour for each token kind, dark palette.
pub fn colour(kind: Kind) -> slint::Color {
    colour_for(kind, true)
}

/// Colour for each token kind on a dark or light editor background. The
/// light palette is the dark one darkened until text stays readable on a
/// white card.
pub fn colour_for(kind: Kind, dark: bool) -> slint::Color {
    let (r, g, b) = match (kind, dark) {
        (Kind::Keyword, true) => (248, 176, 42),
        (Kind::String, true) => (126, 211, 142),
        (Kind::Number, true) => (240, 144, 110),
        (Kind::Comment, true) => (104, 108, 118),
        (Kind::Operator, true) => (150, 153, 162),
        (Kind::Identifier | Kind::Whitespace, true) => (240, 241, 244),
        (Kind::Keyword, false) => (160, 82, 0),
        (Kind::String, false) => (22, 112, 54),
        (Kind::Number, false) => (176, 62, 16),
        (Kind::Comment, false) => (104, 110, 122),
        (Kind::Operator, false) => (84, 88, 98),
        (Kind::Identifier | Kind::Whitespace, false) => (24, 26, 32),
    };
    slint::Color::from_rgb_u8(r, g, b)
}

/// Build the editor's colour layer for `sql`, dark palette.
pub fn to_model(sql: &str) -> slint::ModelRc<crate::HighlightLine> {
    to_model_for(sql, true)
}

/// Build the editor's colour layer for `sql` for the given theme.
pub fn to_model_for(sql: &str, dark: bool) -> slint::ModelRc<crate::HighlightLine> {
    to_model_wrapped(sql, dark, 0)
}

/// The editor's colour layer, wrapped at `wrap` columns (0: one row per
/// line) exactly as `dbhive_ui_model::editor_prefs::wrap_lines` splits the
/// text. Whitespace runs are left out: they draw nothing in the layer, and
/// the minimap would show them as bars.
pub fn to_model_wrapped(
    sql: &str,
    dark: bool,
    wrap: usize,
) -> slint::ModelRc<crate::HighlightLine> {
    use slint::{ModelRc, VecModel};

    let lines: Vec<Vec<(String, Kind)>> = highlight(sql)
        .into_iter()
        .map(|runs| runs.into_iter().map(|r| (r.text, r.kind)).collect())
        .collect();
    let rows: Vec<crate::HighlightLine> = dbhive_ui_model::editor_prefs::wrap_lines(&lines, wrap)
        .into_iter()
        .map(|row| {
            let items: Vec<crate::HighlightRun> = row
                .pieces
                .into_iter()
                .filter(|(_, _, kind)| *kind != Kind::Whitespace)
                .map(|(text, col, kind)| crate::HighlightRun {
                    col: col as i32,
                    color: colour_for(kind, dark),
                    text: text.as_str().into(),
                })
                .collect();
            crate::HighlightLine {
                runs: ModelRc::new(VecModel::from(items)),
                number: row.number as i32,
            }
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

/// One drawn row as plain data: its line number and its coloured pieces.
type RowSig = (usize, Vec<(String, usize, Kind)>);

fn row_sigs(sql: &str, wrap: usize) -> Vec<RowSig> {
    let lines: Vec<Vec<(String, Kind)>> = highlight(sql)
        .into_iter()
        .map(|runs| runs.into_iter().map(|r| (r.text, r.kind)).collect())
        .collect();
    dbhive_ui_model::editor_prefs::wrap_lines(&lines, wrap)
        .into_iter()
        .map(|row| {
            let pieces = row
                .pieces
                .into_iter()
                .filter(|(_, _, kind)| *kind != Kind::Whitespace)
                .collect();
            (row.number, pieces)
        })
        .collect()
}

fn line_for(sig: &RowSig, dark: bool) -> crate::HighlightLine {
    use slint::{ModelRc, VecModel};
    let items: Vec<crate::HighlightRun> = sig
        .1
        .iter()
        .map(|(text, col, kind)| crate::HighlightRun {
            col: *col as i32,
            color: colour_for(*kind, dark),
            text: text.as_str().into(),
        })
        .collect();
    crate::HighlightLine {
        runs: ModelRc::new(VecModel::from(items)),
        number: sig.0 as i32,
    }
}

/// The editor's colour layer kept between keystrokes.
///
/// The editor draws every row three times (gutter, colour layer, minimap).
/// Handing it a new model on each key made it destroy and recreate all of
/// them; this keeps one model and touches only the rows a change affects:
/// the rows before and after an edit are left alone (a row after it only
/// has its line number corrected when lines were added or removed).
pub struct LineCache {
    model: std::rc::Rc<slint::VecModel<crate::HighlightLine>>,
    rows: Vec<RowSig>,
    built: Option<(String, bool, usize)>,
}

impl Default for LineCache {
    fn default() -> Self {
        Self {
            model: std::rc::Rc::new(slint::VecModel::default()),
            rows: Vec::new(),
            built: None,
        }
    }
}

impl LineCache {
    /// The model to bind the editor to. Always the same one.
    pub fn model(&self) -> slint::ModelRc<crate::HighlightLine> {
        self.model.clone().into()
    }

    /// Bring the model in line with `sql`. Returns how many rows it touched.
    pub fn update(&mut self, sql: &str, dark: bool, wrap: usize) -> usize {
        use slint::Model;

        if self
            .built
            .as_ref()
            .is_some_and(|(s, d, w)| s == sql && *d == dark && *w == wrap)
        {
            return 0;
        }
        let new = row_sigs(sql, wrap);
        let theme_changed = self.built.as_ref().is_some_and(|b| b.1 != dark);
        self.built = Some((sql.to_string(), dark, wrap));
        if theme_changed {
            // Every colour is different: rebuild in place.
            let lines: Vec<crate::HighlightLine> =
                new.iter().map(|sig| line_for(sig, dark)).collect();
            let touched = lines.len();
            self.model.set_vec(lines);
            self.rows = new;
            return touched;
        }

        let old = std::mem::take(&mut self.rows);
        // Rows that are the same at the start, number included.
        let prefix = old
            .iter()
            .zip(new.iter())
            .take_while(|(a, b)| a == b)
            .count();
        // Rows that are the same at the end. Their numbers may have shifted,
        // so compare the pieces, and whether each starts a line.
        let same_tail = |a: &RowSig, b: &RowSig| a.1 == b.1 && (a.0 == 0) == (b.0 == 0);
        let max_suffix = old.len().min(new.len()) - prefix;
        let suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take(max_suffix)
            .take_while(|(a, b)| same_tail(a, b))
            .count();

        let mut touched = 0;
        let old_mid = old.len() - prefix - suffix;
        let new_mid = new.len() - prefix - suffix;
        // Replace the middle: rewrite what overlaps, then add or remove.
        let overlap = old_mid.min(new_mid);
        for i in 0..overlap {
            self.model
                .set_row_data(prefix + i, line_for(&new[prefix + i], dark));
            touched += 1;
        }
        for i in overlap..new_mid {
            self.model
                .insert(prefix + i, line_for(&new[prefix + i], dark));
            touched += 1;
        }
        for _ in overlap..old_mid {
            self.model.remove(prefix + overlap);
            touched += 1;
        }
        // The tail kept its pieces; correct a line number that moved, reusing
        // the row's runs so its text is not rebuilt.
        let tail_start_new = new.len() - suffix;
        let tail_start_old = old.len() - suffix;
        for i in 0..suffix {
            let number = new[tail_start_new + i].0;
            if old[tail_start_old + i].0 != number {
                if let Some(mut line) = self.model.row_data(tail_start_new + i) {
                    line.number = number as i32;
                    self.model.set_row_data(tail_start_new + i, line);
                    touched += 1;
                }
            }
        }
        self.rows = new;
        touched
    }
}

#[cfg(test)]
mod line_cache_tests {
    use super::*;
    use slint::Model;

    fn texts(c: &LineCache) -> Vec<(i32, String)> {
        c.model()
            .iter()
            .map(|l| {
                let t: Vec<String> = l.runs.iter().map(|r| r.text.to_string()).collect();
                (l.number, t.join(" "))
            })
            .collect()
    }

    /// Whatever the edit, the kept model must equal a model built from
    /// scratch.
    fn assert_matches_fresh(c: &LineCache, sql: &str, wrap: usize) {
        let fresh: Vec<(i32, String)> = to_model_wrapped(sql, true, wrap)
            .iter()
            .map(|l| {
                let t: Vec<String> = l.runs.iter().map(|r| r.text.to_string()).collect();
                (l.number, t.join(" "))
            })
            .collect();
        assert_eq!(texts(c), fresh, "for {sql:?}");
    }

    #[test]
    fn an_edit_touches_only_the_rows_it_changes() {
        let mut c = LineCache::default();
        let sql = "SELECT 1\nFROM a\nWHERE x = 1\nORDER BY 1";
        assert_eq!(c.update(sql, true, 0), 4);
        // The same text again is free.
        assert_eq!(c.update(sql, true, 0), 0);
        // One character on the second line: one row.
        let edited = "SELECT 1\nFROM ab\nWHERE x = 1\nORDER BY 1";
        assert_eq!(c.update(edited, true, 0), 1);
        assert_matches_fresh(&c, edited, 0);
    }

    #[test]
    fn adding_and_removing_lines_keeps_the_model_right() {
        let mut c = LineCache::default();
        let steps = [
            "SELECT 1\nFROM a\nWHERE x = 1",
            "SELECT 1\n\nFROM a\nWHERE x = 1",
            "SELECT 1\n-- note\n-- more\nFROM a\nWHERE x = 1",
            "FROM a\nWHERE x = 1",
            "",
            "SELECT 'a\nb'\nFROM t",
            "SELECT 'a\nb'\nFROM t\n",
        ];
        for sql in steps {
            c.update(sql, true, 0);
            assert_matches_fresh(&c, sql, 0);
        }
        // A new line in the middle: the inserted row, plus a number
        // correction for each row after it, and nothing before it.
        let mut c = LineCache::default();
        c.update("a\nb\nc\nd", true, 0);
        assert_eq!(c.update("a\nx\nb\nc\nd", true, 0), 4);
    }

    #[test]
    fn wrapping_and_theme_changes_rebuild_correctly() {
        let mut c = LineCache::default();
        let sql =
            "SELECT a_long_column_name, another_long_column_name FROM some_table\nWHERE x = 1";
        c.update(sql, true, 0);
        c.update(sql, true, 20);
        assert_matches_fresh(&c, sql, 20);
        c.update(sql, false, 20);
        assert_eq!(
            texts(&c).len(),
            to_model_wrapped(sql, false, 20).row_count()
        );
        c.update(sql, false, 0);
        assert_matches_fresh(&c, sql, 0);
    }
}

#[cfg(test)]
mod contrast_tests {
    use super::*;
    use dbhive_ui_model::tokens::{DARK, LIGHT};

    fn lum(r: u8, g: u8, b: u8) -> f64 {
        let f = |c: u8| {
            let c = c as f64 / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)
    }

    fn ratio(fg: slint::Color, bg: (u8, u8, u8)) -> f64 {
        let a = lum(fg.red(), fg.green(), fg.blue());
        let b = lum(bg.0, bg.1, bg.2);
        let (hi, lo) = if a > b { (a, b) } else { (b, a) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn every_token_kind_is_readable_on_the_card_in_both_themes() {
        let kinds = [
            Kind::Keyword,
            Kind::String,
            Kind::Number,
            Kind::Comment,
            Kind::Operator,
            Kind::Identifier,
        ];
        for (dark, card) in [(true, DARK.card), (false, LIGHT.card)] {
            for kind in kinds {
                // Comments are meant to recede, so they only need to be legible.
                let floor = if kind == Kind::Comment { 3.0 } else { 4.5 };
                let r = ratio(colour_for(kind, dark), (card.0, card.1, card.2));
                assert!(r >= floor, "{kind:?} dark={dark}: {r:.2} < {floor}");
            }
        }
    }
}
