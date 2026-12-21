//! Lazy row model for the results grid.
//!
//! Slint asks a model for rows by index. Building every row up front would
//! allocate one Slint struct (and a nested cell model) per row, which for a
//! 50,000 row result is exactly the retained-memory problem to avoid
//! had. This model holds the raw strings once and builds a row only when the
//! ListView asks for it, which it does only for rows on screen.

use std::rc::Rc;
use std::sync::Arc;

use dbhive_core::drivers::QueryResult;
use dbhive_ui_model::results_grid::cell_text;
use slint::{Model, ModelNotify, ModelRc, ModelTracker, VecModel};

use crate::{GridCell, GridColumn, GridRow};

/// A cell value, with NULL kept distinct from the text "NULL".
pub type Cell = Option<String>;

/// What the editing layer knows about one row beyond its text: pending edits,
/// a pending delete, a row that is not in the table yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RowMark {
    pub deleted: bool,
    pub added: bool,
    /// Ticked in the checkbox column.
    pub checked: bool,
    /// Per cell: holds an uncommitted edit.
    pub modified: Vec<bool>,
    /// Per cell: shown as a hint ("default"), not a value.
    pub placeholder: Vec<bool>,
}

/// Where the grid's text comes from.
enum Source {
    /// Text built ahead: a table page with pending edits applied, or rows a
    /// caller assembled itself.
    Text(Rc<Vec<Vec<Cell>>>),
    /// A query result as the driver returned it, shown in `order` (the rows
    /// that pass the filter, sorted). A cell is formatted only when its row
    /// is asked for, so a 50,000 row result is never copied into strings.
    Result {
        result: Arc<QueryResult>,
        order: Rc<Vec<usize>>,
    },
}

pub struct LazyRows {
    source: Source,
    marks: Option<Rc<Vec<RowMark>>>,
    notify: ModelNotify,
}

impl LazyRows {
    pub fn new(rows: Rc<Vec<Vec<Cell>>>) -> Self {
        Self {
            source: Source::Text(rows),
            marks: None,
            notify: ModelNotify::default(),
        }
    }

    /// The rows of `result` at the indices in `order`, formatted on demand.
    pub fn from_result(result: Arc<QueryResult>, order: Rc<Vec<usize>>) -> Self {
        Self {
            source: Source::Result { result, order },
            marks: None,
            notify: ModelNotify::default(),
        }
    }

    /// The same rows with their edit marks, one `RowMark` per row.
    pub fn with_marks(rows: Rc<Vec<Vec<Cell>>>, marks: Rc<Vec<RowMark>>) -> Self {
        Self {
            source: Source::Text(rows),
            marks: Some(marks),
            notify: ModelNotify::default(),
        }
    }
}

impl Model for LazyRows {
    type Data = GridRow;

    fn row_count(&self) -> usize {
        match &self.source {
            Source::Text(rows) => rows.len(),
            Source::Result { order, .. } => order.len(),
        }
    }

    fn row_data(&self, row: usize) -> Option<GridRow> {
        let src = match &self.source {
            Source::Text(rows) => rows.get(row)?,
            Source::Result { result, order } => {
                let values = result.rows.get(*order.get(row)?)?;
                let cells: Vec<GridCell> = values
                    .iter()
                    .map(|v| {
                        let (text, is_null) = cell_text(v);
                        GridCell {
                            text: if is_null { "".into() } else { text.into() },
                            is_null,
                            modified: false,
                            placeholder: false,
                        }
                    })
                    .collect();
                return Some(GridRow {
                    cells: ModelRc::new(VecModel::from(cells)),
                    deleted: false,
                    added: false,
                    checked: false,
                });
            }
        };
        let mark = self.marks.as_ref().and_then(|m| m.get(row));
        let flag =
            |v: Option<&Vec<bool>>, i: usize| v.and_then(|v| v.get(i)).copied().unwrap_or(false);
        let cells: Vec<GridCell> = src
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let modified = flag(mark.map(|m| &m.modified), i);
                let placeholder = flag(mark.map(|m| &m.placeholder), i);
                match c {
                    Some(t) => GridCell {
                        text: t.as_str().into(),
                        is_null: false,
                        modified,
                        placeholder,
                    },
                    None => GridCell {
                        text: "".into(),
                        is_null: true,
                        modified,
                        placeholder,
                    },
                }
            })
            .collect();
        Some(GridRow {
            cells: ModelRc::new(VecModel::from(cells)),
            deleted: mark.is_some_and(|m| m.deleted),
            added: mark.is_some_and(|m| m.added),
            checked: mark.is_some_and(|m| m.checked),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

/// Lay columns out left to right. Returns the columns and the total width.
pub fn layout_columns(titles: &[String], widths: &[f32]) -> (ModelRc<GridColumn>, f32) {
    layout_columns_aligned(titles, widths, &[])
}

/// As [`layout_columns`], with the columns flagged in `numeric` right-aligned
/// (`dbhive_ui_model::results_grid::numeric_columns`). A column past the end
/// of `numeric` is left-aligned.
pub fn layout_columns_aligned(
    titles: &[String],
    widths: &[f32],
    numeric: &[bool],
) -> (ModelRc<GridColumn>, f32) {
    let mut x = 0.0_f32;
    let cols: Vec<GridColumn> = titles
        .iter()
        .zip(widths)
        .enumerate()
        .map(|(i, (t, w))| {
            let col = GridColumn {
                title: t.to_uppercase().into(),
                x,
                width: *w,
                numeric: numeric.get(i).copied().unwrap_or(false),
            };
            x += w;
            col
        })
        .collect();
    (ModelRc::new(VecModel::from(cols)), x)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_count_matches_without_building_rows() {
        let data = Rc::new(vec![vec![Some("a".to_string())]; 50_000]);
        let m = LazyRows::new(data);
        assert_eq!(m.row_count(), 50_000);
    }

    #[test]
    fn null_is_flagged_and_distinct_from_the_text_null() {
        let data = Rc::new(vec![vec![None, Some("NULL".to_string())]]);
        let row = LazyRows::new(data).row_data(0).unwrap();
        let a = row.cells.row_data(0).unwrap();
        let b = row.cells.row_data(1).unwrap();
        assert!(a.is_null);
        assert!(!b.is_null);
        assert_eq!(b.text, "NULL");
    }

    #[test]
    fn out_of_range_rows_are_none() {
        let data = Rc::new(vec![vec![Some("a".to_string())]]);
        assert!(LazyRows::new(data).row_data(5).is_none());
    }

    #[test]
    fn columns_are_laid_out_left_to_right() {
        let (cols, total) = layout_columns(&["a".into(), "b".into()], &[100.0, 50.0]);
        assert_eq!(cols.row_data(1).unwrap().x, 100.0);
        assert_eq!(total, 150.0);
    }
}
