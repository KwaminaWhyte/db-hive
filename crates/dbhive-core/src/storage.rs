//! JSON-backed key/value stores.
//!
//! The on-disk format and location are unchanged from earlier releases, so an
//! existing installation keeps its saved connections, history and snippets:
//!
//!   macOS    ~/Library/Application Support/com.kwamina.db-hive/<name>
//!   Linux    ~/.local/share/com.kwamina.db-hive/<name>
//!   Windows  %APPDATA%\com.kwamina.db-hive\<name>
//!
//! Each file is a flat JSON object. `profiles.json` holds a single
//! `"profiles"` key, and so on.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::models::DbError;

/// Application identifier. Changing this orphans every existing user's data,
/// so it is deliberately hard-coded rather than derived.
pub const APP_IDENTIFIER: &str = "com.kwamina.db-hive";

/// Environment variable that points every store at another directory. Unset
/// in normal use. Tests that run real operations (connect saves the profile
/// store, history saves the history store) set it to a temp dir so they never
/// overwrite the developer's own saved connections.
pub const DATA_DIR_ENV: &str = "DBHIVE_DATA_DIR";

/// Mode of every store file on Unix: the owner alone. The stores hold host
/// names, user names, query history and settings; none of it is anyone
/// else's to read.
#[cfg(unix)]
const FILE_MODE: u32 = 0o600;
/// Mode of a directory this module creates on Unix.
#[cfg(unix)]
const DIR_MODE: u32 = 0o700;

/// Create `dir` and any missing parents, private to the owner on Unix.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(DIR_MODE);
    }
    builder.create(dir)
}

/// Best effort: take group and other access away from something that
/// already exists. A failure (a file owned by someone else, a filesystem
/// without modes) is not worth refusing to start over.
#[cfg(unix)]
fn tighten(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path) {
        if meta.permissions().mode() & 0o777 != mode {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        }
    }
}

#[cfg(not(unix))]
fn tighten(_path: &Path, _mode: u32) {}

/// Whether this process is a cargo test binary. Those live in
/// `target/<profile>/deps`, unlike the app (`target/<profile>/dbhive*`) and
/// examples (`target/<profile>/examples`).
fn is_test_binary() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().and_then(|d| d.file_name().map(|n| n == "deps")))
        .unwrap_or(false)
}

/// Directory the stores live in, created if absent.
///
/// A test binary with no `DBHIVE_DATA_DIR` is refused: it would otherwise read
/// and rewrite the developer's real saved connections, history and settings.
/// That already happened once (a test replaced `profiles.json`), so the
/// refusal is an error rather than a convention.
pub fn app_data_dir() -> Result<PathBuf, DbError> {
    let mut default_location = false;
    let dir = match std::env::var_os(DATA_DIR_ENV) {
        Some(over) if !over.is_empty() => PathBuf::from(over),
        _ if is_test_binary() => {
            return Err(DbError::InternalError(format!(
                "refusing to use the real data directory from a test binary: set {DATA_DIR_ENV} to a temp dir"
            )));
        }
        _ => {
            let base = dirs::data_dir().ok_or_else(|| {
                DbError::InternalError("Could not resolve the platform data directory".into())
            })?;
            default_location = true;
            base.join(APP_IDENTIFIER)
        }
    };
    if !dir.exists() {
        create_private_dir(&dir).map_err(|e| {
            DbError::InternalError(format!("Failed to create {}: {}", dir.display(), e))
        })?;
    } else if default_location {
        // An installation from before the directory was created private.
        // Only the application's own folder: a directory named through the
        // override belongs to whoever named it.
        #[cfg(unix)]
        tighten(&dir, DIR_MODE);
    }
    Ok(dir)
}

/// One JSON file, loaded into memory and written back on `save`.
///
/// Reads are in-memory and cheap; `save` rewrites the whole file, which is
/// what the plugin did too. These files are small (profiles, history capped
/// at 1000 entries, snippets), so this stays well clear of mattering.
#[derive(Debug, Clone)]
pub struct JsonStore {
    path: PathBuf,
    data: HashMap<String, Value>,
}

impl JsonStore {
    /// Open the named store, e.g. `"profiles.json"`.
    ///
    /// A missing or unreadable file yields an empty store rather than an
    /// error: that is a first run, not a failure. A file that exists but
    /// holds invalid JSON *is* an error, because silently discarding a
    /// user's saved connections would be worse than refusing to start.
    pub fn open(name: &str) -> Result<Self, DbError> {
        let path = app_data_dir()?.join(name);
        Self::open_at(path)
    }

    pub fn open_at(path: PathBuf) -> Result<Self, DbError> {
        let data = if path.exists() {
            // A store written by an earlier release is world-readable until
            // its next save; close that now.
            #[cfg(unix)]
            tighten(&path, FILE_MODE);
            let raw = fs::read_to_string(&path).map_err(|e| {
                DbError::InternalError(format!("Failed to read {}: {}", path.display(), e))
            })?;
            if raw.trim().is_empty() {
                HashMap::new()
            } else {
                serde_json::from_str(&raw).map_err(|e| {
                    DbError::InternalError(format!(
                        "{} is not valid JSON: {}. Refusing to overwrite it.",
                        path.display(),
                        e
                    ))
                })?
            }
        } else {
            HashMap::new()
        };
        Ok(Self { path, data })
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    pub fn set(&mut self, key: impl Into<String>, value: Value) {
        self.data.insert(key.into(), value);
    }

    pub fn delete(&mut self, key: &str) -> Option<Value> {
        self.data.remove(key)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write the store back to disk.
    ///
    /// Writes to a sibling temp file and renames over the target, so an
    /// interrupted write cannot leave a user with a truncated profiles.json.
    /// On Unix the temp file is created with mode 0600, so the store is
    /// never readable by another user, not even while it is being written,
    /// and replacing the target also replaces whatever looser mode an older
    /// file had.
    pub fn save(&self) -> Result<(), DbError> {
        let serialized = serde_json::to_string_pretty(&self.data)
            .map_err(|e| DbError::InternalError(format!("Failed to serialize store: {}", e)))?;

        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                create_private_dir(parent).map_err(|e| {
                    DbError::InternalError(format!("Failed to create {}: {}", parent.display(), e))
                })?;
            }
        }

        // A name of its own for every write: two saves of the same store
        // cannot share a temp file, and `create_new` refuses anything that
        // is already there, a planted symlink included.
        let tmp = self
            .path
            .with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
        let written = write_private(&tmp, serialized.as_bytes()).map_err(|e| {
            DbError::InternalError(format!("Failed to write {}: {}", tmp.display(), e))
        });
        let replaced = written.and_then(|()| {
            fs::rename(&tmp, &self.path).map_err(|e| {
                DbError::InternalError(format!("Failed to replace {}: {}", self.path.display(), e))
            })
        });
        if replaced.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        replaced
    }
}

/// Create `path` exclusively, owner-only on Unix, and write `bytes` to it,
/// flushed to the device so the rename that follows never publishes a file
/// whose contents are still in a cache.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(FILE_MODE);
    }
    let mut file = options.open(path)?;
    // The mode given to `open` is still filtered by the umask, which can
    // only take bits away. Set it exactly.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(FILE_MODE))?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_binary_is_refused_the_real_data_dir_without_an_override() {
        // Nothing in this crate's tests sets the override, so under cargo test
        // it is unset and the guard must refuse.
        assert!(std::env::var_os(DATA_DIR_ENV).is_none());
        assert!(is_test_binary());
        let err = app_data_dir().unwrap_err().to_string();
        assert!(err.contains(DATA_DIR_ENV), "{err}");
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("dbhive-store-test-{}-{}", std::process::id(), name))
    }

    #[test]
    fn missing_file_opens_empty() {
        let p = temp_path("missing.json");
        let _ = fs::remove_file(&p);
        let store = JsonStore::open_at(p).unwrap();
        assert!(store.get("profiles").is_none());
    }

    #[test]
    fn round_trips_through_disk() {
        let p = temp_path("roundtrip.json");
        let _ = fs::remove_file(&p);

        let mut store = JsonStore::open_at(p.clone()).unwrap();
        store.set("profiles", serde_json::json!([{"id": "a"}]));
        store.save().unwrap();

        let reopened = JsonStore::open_at(p.clone()).unwrap();
        assert_eq!(
            reopened.get("profiles").unwrap(),
            &serde_json::json!([{"id": "a"}])
        );
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn corrupt_file_errors_rather_than_silently_emptying() {
        let p = temp_path("corrupt.json");
        fs::write(&p, "{not json").unwrap();
        assert!(JsonStore::open_at(p.clone()).is_err());
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn empty_file_is_treated_as_empty_store() {
        let p = temp_path("empty.json");
        fs::write(&p, "").unwrap();
        assert!(JsonStore::open_at(p.clone()).unwrap().get("x").is_none());
        let _ = fs::remove_file(&p);
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_store_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_path("modes");
        let _ = fs::remove_dir_all(&dir);
        // The parent does not exist: save creates it, private.
        let p = dir.join("nested").join("profiles.json");

        let mut store = JsonStore::open_at(p.clone()).unwrap();
        store.set("profiles", serde_json::json!([{"id": "a"}]));
        store.save().unwrap();
        assert_eq!(mode_of(&p), 0o600);
        assert_eq!(mode_of(p.parent().unwrap()), 0o700);

        // A file from an earlier release, world-readable: opening it closes
        // it, and so does the next save.
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        let mut store = JsonStore::open_at(p.clone()).unwrap();
        assert_eq!(mode_of(&p), 0o600, "tightened on open");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        store.set("profiles", serde_json::json!([{"id": "b"}]));
        store.save().unwrap();
        assert_eq!(mode_of(&p), 0o600, "tightened on save");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_leaves_only_the_store_and_keeps_its_format() {
        let dir = temp_path("atomic");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join("history.json");

        let mut store = JsonStore::open_at(p.clone()).unwrap();
        store.set("history", serde_json::json!([1, 2]));
        store.save().unwrap();
        store.save().unwrap();

        // No temp file is left behind, and the name is unchanged.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["history.json"]);
        // The exact bytes earlier releases wrote: pretty JSON, flat object.
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "{\n  \"history\": [\n    1,\n    2\n  ]\n}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_save_keeps_the_old_file_and_removes_its_temp_file() {
        let dir = temp_path("failed");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // The target is a directory, so the rename over it must fail.
        let p = dir.join("store.json");
        fs::create_dir_all(p.join("occupied")).unwrap();

        let store = JsonStore {
            path: p.clone(),
            data: HashMap::new(),
        };
        assert!(store.save().is_err());
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["store.json"], "the temp file was cleaned up");

        let _ = fs::remove_dir_all(&dir);
    }
}
