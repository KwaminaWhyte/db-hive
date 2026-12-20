//! The connections screen's recent queries, driven end to end: the real
//! window, the real controller, a real SQLite file.
//!
//! The list shows the newest distinct statements of connections that still
//! exist. Picking one connects and puts the statement in the workspace's
//! blank tab without running it. Picking another while the connection is
//! still open goes straight back in and adds a tab beside the ones that were
//! there. A plain click on an open connection also goes back in, and opens
//! nothing extra.
//!
//! Every store is redirected to a temp directory first, so this never touches
//! the developer's own history or connections.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use dbhive_core::models::{ConnectionProfile, DbDriver, QueryHistory};
use dbhive_core::state::AppState;
use dbhive_slint::{ConnectionsState, Screen};
use slint::{ComponentHandle, Model, Timer, TimerMode};

const NEWEST: &str = "SELECT name FROM widgets ORDER BY id";
const OLDER: &str = "SELECT 1 AS old";

#[test]
fn a_recent_query_connects_and_opens_in_a_tab_without_running() {
    i_slint_backend_testing::init_integration_test_with_system_time();

    let dir = std::env::temp_dir().join(format!("dbhive-slint-recent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_var(dbhive_core::storage::DATA_DIR_ENV, &dir);

    let db = dir.join("widgets.sqlite");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE widgets (id INTEGER PRIMARY KEY, name TEXT)",
            [],
        )
        .unwrap();
    }
    let db_name = db.to_string_lossy().to_string();

    {
        let mut profile = ConnectionProfile::new(
            "widgets-db".to_string(),
            "Widgets".to_string(),
            DbDriver::Sqlite,
            String::new(),
            0,
            String::new(),
        );
        profile.database = Some(db_name.clone());
        let mut state = AppState::new();
        state.add_profile(profile);
        state.save_profiles_to_store().unwrap();

        let at = |mins: i64| (chrono::Utc::now() - chrono::Duration::minutes(mins)).to_rfc3339();
        let mk = |conn: &str, sql: &str, mins: i64| {
            QueryHistory::new(
                conn.into(),
                "Recorded name".into(),
                db_name.clone(),
                sql.into(),
                at(mins),
            )
            .with_success(1, Some(1))
        };
        let history = vec![
            mk("widgets-db", OLDER, 60),
            // The same statement twice: one row, at its latest run.
            mk("widgets-db", NEWEST, 40),
            mk("widgets-db", NEWEST, 10),
            // Its connection was deleted: nothing to open it on.
            mk("deleted-db", "SELECT 'orphan'", 5),
        ];
        AppState::save_history_to_store(&history).unwrap();
    }

    let w = dbhive_slint::app::build().unwrap();
    let failure: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let step = Rc::new(Cell::new(0u32));
    let started = Instant::now();
    let timer = Timer::default();

    let (weak, fail, step2) = (w.as_weak(), failure.clone(), step.clone());
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        let w = weak.upgrade().unwrap();
        let c = w.global::<ConnectionsState>();
        let bail = |msg: String| {
            *fail.borrow_mut() = Some(msg);
            slint::quit_event_loop().unwrap();
        };
        if started.elapsed() > Duration::from_secs(30) {
            bail(format!("timed out at step {}", step2.get()));
            return;
        }
        let recent_id = |sql: &str| {
            c.get_recent()
                .iter()
                .find(|r| r.summary == sql)
                .map(|r| r.id)
        };
        match step2.get() {
            // The list: two rows, newest first, named after today's profile.
            0 => {
                let rows: Vec<_> = c.get_recent().iter().collect();
                let titles: Vec<String> = rows.iter().map(|r| r.summary.to_string()).collect();
                if titles != [NEWEST, OLDER] {
                    return bail(format!(
                        "recent should be newest then older, got {titles:?}"
                    ));
                }
                if !rows[0].detail.starts_with("Widgets") || !rows[0].detail.contains("10m ago") {
                    return bail(format!(
                        "row should name the connection and age: {:?}",
                        rows[0].detail
                    ));
                }
                c.invoke_open_recent(rows[0].id.clone());
                step2.set(1);
            }
            // Connected: the statement fills the blank tab, and is not run.
            1 if w.get_screen() == Screen::Workspace && w.get_workspace_editor_text() == NEWEST => {
                if w.get_workspace_tabs().row_count() != 1 {
                    return bail(format!(
                        "the blank tab should have been filled, tabs={}",
                        w.get_workspace_tabs().row_count()
                    ));
                }
                if w.get_workspace_has_result() || w.get_workspace_running() {
                    return bail("a recent query must not run by itself".into());
                }
                w.invoke_workspace_back();
                if w.get_screen() != Screen::Connections {
                    return bail("back should return to the connections".into());
                }
                // The connection stays open; pick the older statement.
                let Some(id) = recent_id(OLDER) else {
                    return bail("the older statement left the list".into());
                };
                c.invoke_open_recent(id);
                if w.get_screen() != Screen::Workspace {
                    return bail("an open connection should be entered at once".into());
                }
                step2.set(2);
            }
            // The earlier tab came back and the picked one sits beside it.
            2 if w.get_workspace_editor_text() == OLDER => {
                if w.get_workspace_tabs().row_count() != 2 {
                    return bail(format!(
                        "expected the restored tab plus the picked one, tabs={}",
                        w.get_workspace_tabs().row_count()
                    ));
                }
                w.invoke_workspace_tab_selected(0);
                if w.get_workspace_editor_text() != NEWEST {
                    return bail("the restored tab lost its SQL".into());
                }
                w.invoke_workspace_back();
                // A plain click on the open connection: back in, nothing added.
                w.invoke_connect("widgets-db".into());
                if w.get_screen() != Screen::Workspace {
                    return bail("clicking an open connection should enter its workspace".into());
                }
                step2.set(3);
            }
            3 if w.get_workspace_tabs().row_count() == 2 => {
                step2.set(4);
            }
            // Give a stray pending statement time to show up as a third tab.
            4 => step2.set(5),
            5 => step2.set(6),
            6 => {
                if w.get_workspace_tabs().row_count() != 2 {
                    return bail(format!(
                        "a plain connect opened an extra tab, tabs={}",
                        w.get_workspace_tabs().row_count()
                    ));
                }
                step2.set(99);
                slint::quit_event_loop().unwrap();
            }
            _ => {}
        }
    });

    w.run().unwrap();
    drop(timer);
    let _ = std::fs::remove_dir_all(&dir);

    if let Some(msg) = failure.borrow().as_ref() {
        panic!("{msg}");
    }
    assert_eq!(step.get(), 99, "the scenario did not run to its end");
}
