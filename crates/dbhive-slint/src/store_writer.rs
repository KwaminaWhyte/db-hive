//! Writes of the small JSON stores, off the UI thread.
//!
//! The autosave timers (workspace tabs, window geometry) decide what to save
//! on the UI thread, because that reads window state. Putting it on disk is
//! a serialize, a write, an fsync and a rename; that part runs here, on one
//! dedicated thread.
//!
//! Guarantees:
//!
//! * **Order.** One thread runs the writes in the order they were submitted,
//!   so an older snapshot can never land after a newer one.
//! * **Coalescing.** Each write names a slot (a store, or one key of a
//!   store). A write that is still waiting is replaced by a newer write to
//!   the same slot: only the latest value is worth the disk.
//! * **Nothing lost on quit.** [`flush`] returns once every submitted write
//!   has finished. The app calls it when the last window closes and again
//!   when the event loop returns.
//!
//! A write is a closure, so this module knows nothing about file names or
//! formats: the caller keeps using `JsonStore` exactly as before.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

/// One write. Runs on the writer thread; reports its own failures.
pub type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Default)]
struct Queue {
    /// Waiting writes, oldest first, at most one per slot.
    waiting: VecDeque<(String, Job)>,
    /// A write is running right now.
    busy: bool,
    /// No more writes are coming; the thread ends once the queue is empty.
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when a write arrives, when one finishes, and on close.
    changed: Condvar,
}

impl Shared {
    /// The queue, even after a write panicked: its state is three plain
    /// fields that are never left half updated.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A queue of writes drained by one thread.
pub struct StoreWriter {
    shared: Arc<Shared>,
    /// False when the thread could not be started: writes then run inline.
    threaded: bool,
}

impl StoreWriter {
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            changed: Condvar::new(),
        });
        let worker = shared.clone();
        let threaded = std::thread::Builder::new()
            .name("dbhive-store-writer".to_string())
            .spawn(move || run(&worker))
            .is_ok();
        Self { shared, threaded }
    }

    /// Queue `job` as the latest write for `slot`. A write for the same slot
    /// that has not started yet is dropped in its favour, keeping its place
    /// in the queue.
    pub fn submit(&self, slot: &str, job: Job) {
        if !self.threaded {
            // No thread to hand it to: late is better than never.
            return job();
        }
        let mut q = self.shared.lock();
        match q.waiting.iter_mut().find(|(s, _)| s == slot) {
            Some(entry) => entry.1 = job,
            None => q.waiting.push_back((slot.to_string(), job)),
        }
        drop(q);
        self.shared.changed.notify_all();
    }

    /// Block until every write submitted so far has finished.
    pub fn flush(&self) {
        let mut q = self.shared.lock();
        while q.busy || !q.waiting.is_empty() {
            q = self
                .shared
                .changed
                .wait(q)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Writes submitted and not yet finished.
    pub fn pending(&self) -> usize {
        let q = self.shared.lock();
        q.waiting.len() + usize::from(q.busy)
    }
}

impl Default for StoreWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for StoreWriter {
    fn drop(&mut self) {
        // Finish what was asked for, then let the thread end.
        self.flush();
        self.shared.lock().closed = true;
        self.shared.changed.notify_all();
    }
}

/// Clears `busy` when a write ends, even by panicking, so `flush` can never
/// wait on a write that is no longer running.
struct Running<'a>(&'a Shared);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.lock().busy = false;
        self.0.changed.notify_all();
    }
}

fn run(shared: &Shared) {
    loop {
        let job = {
            let mut q = shared.lock();
            loop {
                if let Some((_, job)) = q.waiting.pop_front() {
                    q.busy = true;
                    break job;
                }
                if q.closed {
                    return;
                }
                q = shared.changed.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        let _running = Running(shared);
        // A write that panics loses that write, not the thread: later saves
        // must still reach the disk.
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
            eprintln!("dbhive: a store write panicked; later writes continue");
        }
    }
}

static WRITER: OnceLock<StoreWriter> = OnceLock::new();

fn writer() -> &'static StoreWriter {
    WRITER.get_or_init(StoreWriter::new)
}

/// Queue a write on the app's writer thread. See [`StoreWriter::submit`].
pub fn submit(slot: &str, job: impl FnOnce() + Send + 'static) {
    writer().submit(slot, Box::new(job));
}

/// Block until every queued write is on disk. Cheap when nothing is queued.
///
/// Called before a store is read back, when the last window closes, and
/// before the process ends. A test that reads a store file right after an
/// action calls it first.
pub fn flush() {
    if let Some(w) = WRITER.get() {
        w.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    type Log = Arc<Mutex<Vec<String>>>;

    fn record(log: &Log, text: &str) -> Job {
        let (log, text) = (log.clone(), text.to_string());
        Box::new(move || log.lock().unwrap().push(text))
    }

    /// A writer whose thread is held inside a first write until `release`
    /// is sent, so everything submitted meanwhile is still waiting.
    fn held(log: &Log) -> (StoreWriter, mpsc::Sender<()>) {
        let writer = StoreWriter::new();
        let (release, gate) = mpsc::channel::<()>();
        let (started, has_started) = mpsc::channel::<()>();
        let first = log.clone();
        writer.submit(
            "gate",
            Box::new(move || {
                started.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(10)).unwrap();
                first.lock().unwrap().push("gate".to_string());
            }),
        );
        has_started
            .recv_timeout(Duration::from_secs(10))
            .expect("the writer thread picks up the first write");
        (writer, release)
    }

    #[test]
    fn writes_run_in_the_order_they_were_submitted() {
        let log: Log = Arc::default();
        let (writer, release) = held(&log);
        for n in 0..20 {
            writer.submit(&format!("slot-{n}"), record(&log, &format!("w{n}")));
        }
        assert_eq!(writer.pending(), 21);
        release.send(()).unwrap();
        writer.flush();

        let mut expected = vec!["gate".to_string()];
        expected.extend((0..20).map(|n| format!("w{n}")));
        assert_eq!(*log.lock().unwrap(), expected);
        assert_eq!(writer.pending(), 0);
    }

    #[test]
    fn a_waiting_write_is_replaced_by_a_newer_one_for_the_same_slot() {
        let log: Log = Arc::default();
        let (writer, release) = held(&log);
        writer.submit("tabs", record(&log, "tabs v1"));
        writer.submit("geometry", record(&log, "geometry v1"));
        writer.submit("tabs", record(&log, "tabs v2"));
        writer.submit("tabs", record(&log, "tabs v3"));
        writer.submit("geometry", record(&log, "geometry v2"));
        // The held write, plus one per slot.
        assert_eq!(writer.pending(), 3);
        release.send(()).unwrap();
        writer.flush();

        // Only the newest value of each slot was written, and nothing older
        // ran after it.
        assert_eq!(*log.lock().unwrap(), vec!["gate", "tabs v3", "geometry v2"]);
    }

    #[test]
    fn a_write_that_already_started_is_followed_not_replaced() {
        let log: Log = Arc::default();
        let (writer, release) = held(&log);
        // "gate" is running: a newer write to the same slot must wait for it
        // and then run, so the newest value is what ends up on disk.
        writer.submit("gate", record(&log, "gate v2"));
        release.send(()).unwrap();
        writer.flush();
        assert_eq!(*log.lock().unwrap(), vec!["gate", "gate v2"]);
    }

    #[test]
    fn the_newest_value_wins_on_disk() {
        let dir = std::env::temp_dir().join(format!("dbhive-store-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("value.txt");

        let writer = StoreWriter::new();
        for n in 0..200 {
            let path = path.clone();
            writer.submit(
                "value",
                Box::new(move || std::fs::write(path, n.to_string()).unwrap()),
            );
        }
        writer.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "199");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_returns_at_once_when_nothing_is_queued() {
        let writer = StoreWriter::new();
        writer.flush();
        assert_eq!(writer.pending(), 0);
    }

    #[test]
    fn a_panicking_write_does_not_stop_later_ones() {
        let log: Log = Arc::default();
        let writer = StoreWriter::new();
        writer.submit("bad", Box::new(|| panic!("disk on fire")));
        writer.flush();
        writer.submit("good", record(&log, "after"));
        writer.flush();
        assert_eq!(*log.lock().unwrap(), vec!["after"]);
    }

    #[test]
    fn dropping_the_writer_finishes_what_was_queued() {
        let log: Log = Arc::default();
        let (writer, release) = held(&log);
        writer.submit("tabs", record(&log, "tabs"));
        release.send(()).unwrap();
        drop(writer);
        assert_eq!(*log.lock().unwrap(), vec!["gate", "tabs"]);
    }
}
