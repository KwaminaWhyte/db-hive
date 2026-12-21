//! Asking before an SSH server's host key is trusted, driven through the
//! real window and controller against a real `sshd`.
//!
//! The server is the system's own `sshd` binary, started as the current user
//! on a free local port with a throwaway host key, a throwaway client key and
//! its own config and `authorized_keys`, all in a temp folder. Nothing under
//! `~/.ssh` and no system configuration is read or changed. The profile is a
//! SQLite file "behind" that tunnel, so accepting the key ends in a real,
//! open workspace.
//!
//! What must hold: the first connect asks instead of trusting, and stores
//! nothing; declining leaves a plain "not connected" with no error; accepting
//! records the fingerprint and connects again by itself.
//!
//! Where there is no `sshd` or `ssh-keygen` (or the server will not start as
//! this user) the test says so on stderr and passes without checking
//! anything; the decision logic and the prompt text have unit tests of their
//! own in `dbhive-core` and `dbhive-ui-model`.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use dbhive_core::models::connection::{SshAuthMethod, SshConfig};
use dbhive_core::models::{ConnectionProfile, DbDriver};
use dbhive_core::state::AppState;
use dbhive_slint::Screen;
use slint::{ComponentHandle, Model, Timer, TimerMode};

/// The throwaway server; killed when the test ends, however it ends.
struct Sshd {
    child: Child,
    port: u16,
    /// `SHA256:...` of the host key, as `ssh-keygen -lf` prints it.
    fingerprint: String,
    client_key: PathBuf,
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_binary(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn keygen(keygen: &Path, file: &Path) -> bool {
    Command::new(keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(file)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Start the server, or say why not.
fn start_sshd(dir: &Path) -> Result<Sshd, String> {
    let sshd = find_binary(&[
        "/usr/sbin/sshd",
        "/usr/local/sbin/sshd",
        "/opt/homebrew/sbin/sshd",
    ])
    .ok_or("no sshd binary")?;
    let keygen_bin = find_binary(&[
        "/usr/bin/ssh-keygen",
        "/usr/local/bin/ssh-keygen",
        "/opt/homebrew/bin/ssh-keygen",
    ])
    .ok_or("no ssh-keygen binary")?;

    let host_key = dir.join("host_key");
    let client_key = dir.join("client_key");
    if !keygen(&keygen_bin, &host_key) || !keygen(&keygen_bin, &client_key) {
        return Err("ssh-keygen failed".into());
    }
    let authorized = dir.join("authorized_keys");
    std::fs::copy(dir.join("client_key.pub"), &authorized).map_err(|e| e.to_string())?;

    let listed = Command::new(&keygen_bin)
        .arg("-lf")
        .arg(dir.join("host_key.pub"))
        .output()
        .map_err(|e| e.to_string())?;
    let fingerprint = String::from_utf8_lossy(&listed.stdout)
        .split_whitespace()
        .find(|w| w.starts_with("SHA256:"))
        .ok_or("ssh-keygen printed no fingerprint")?
        .to_string();

    let port = free_port();
    let config = dir.join("sshd_config");
    std::fs::write(
        &config,
        format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\n\
             PidFile {}\nStrictModes no\nUsePAM no\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nPubkeyAuthentication yes\nAllowTcpForwarding yes\n",
            host_key.display(),
            authorized.display(),
            dir.join("sshd.pid").display(),
        ),
    )
    .map_err(|e| e.to_string())?;

    let child = Command::new(&sshd)
        .args(["-D", "-e", "-f"])
        .arg(&config)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let server = Sshd {
        child,
        port,
        fingerprint,
        client_key,
    };

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(server);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("sshd did not start listening".into())
}

fn toasts_text(w: &dbhive_slint::AppWindow) -> String {
    w.get_toasts()
        .iter()
        .map(|t| t.text.to_string())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[test]
fn a_new_ssh_host_key_is_asked_about_before_it_is_trusted() {
    let dir = std::env::temp_dir().join(format!("dbhive-slint-hostkey-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let server = match start_sshd(&dir) {
        Ok(s) => s,
        Err(why) => {
            eprintln!("SKIPPED ssh_host_key_controller: {why}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
    };
    let Some(user) = std::env::var("USER").ok().filter(|u| !u.is_empty()) else {
        eprintln!("SKIPPED ssh_host_key_controller: no USER in the environment");
        return;
    };

    i_slint_backend_testing::init_integration_test_with_system_time();
    std::env::set_var(dbhive_core::storage::DATA_DIR_ENV, &dir);

    let db = dir.join("behind-the-tunnel.sqlite");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("CREATE TABLE t (id INTEGER)", [])
        .unwrap();

    {
        let mut state = AppState::new();
        let mut lite = ConnectionProfile::new(
            "tunnelled".to_string(),
            "Behind a tunnel".to_string(),
            DbDriver::Sqlite,
            String::new(),
            0,
            String::new(),
        );
        lite.database = Some(db.to_string_lossy().to_string());
        lite.ssh_tunnel = Some(SshConfig {
            host: "127.0.0.1".to_string(),
            port: server.port,
            username: user,
            auth_method: SshAuthMethod::PrivateKey,
            private_key_path: Some(server.client_key.to_string_lossy().to_string()),
            key_passphrase_keyring_key: None,
            local_port: 0,
        });
        state.add_profile(lite);
        state.save_profiles_to_store().unwrap();
    }

    let known_hosts = dir.join("ssh_known_hosts.json");
    let address = format!("127.0.0.1:{}", server.port);
    let fingerprint = server.fingerprint.clone();

    let w = dbhive_slint::app::build().unwrap();
    let failure: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let step = Rc::new(Cell::new(0u32));
    let started = Instant::now();
    let timer = Timer::default();

    let (weak, fail, step2) = (w.as_weak(), failure.clone(), step.clone());
    let (known2, address2, fingerprint2) = (known_hosts.clone(), address.clone(), fingerprint);
    timer.start(TimerMode::Repeated, Duration::from_millis(20), move || {
        let w = weak.upgrade().unwrap();
        let bail = |msg: String| {
            *fail.borrow_mut() = Some(msg);
            slint::quit_event_loop().unwrap();
        };
        if started.elapsed() > Duration::from_secs(60) {
            bail(format!(
                "timed out at step {}; error {:?}; toasts {:?}",
                step2.get(),
                w.get_connection_error(),
                toasts_text(&w)
            ));
            return;
        }
        match step2.get() {
            0 => {
                w.invoke_connect("tunnelled".into());
                step2.set(1);
            }
            // The first connect asks; it neither trusts nor fails.
            1 if w.get_show_confirm() => {
                let (title, message) = (w.get_confirm_title(), w.get_confirm_message());
                if title != "Trust this SSH server?" {
                    return bail(format!("title was {title:?}"));
                }
                for needed in [
                    address2.as_str(),
                    "ssh-ed25519",
                    fingerprint2.as_str(),
                    "Accept only if it matches the fingerprint the server's administrator gave you",
                ] {
                    if !message.contains(needed) {
                        return bail(format!("message lacks {needed:?}: {message:?}"));
                    }
                }
                if w.get_confirm_label() != "Trust and connect" {
                    return bail(format!("label was {:?}", w.get_confirm_label()));
                }
                if known2.exists() {
                    return bail("the key was stored before anyone accepted it".into());
                }
                if !w.get_connection_error().is_empty() || toasts_text(&w).contains("failed") {
                    return bail(format!(
                        "asking must not look like a failure: {:?} / {:?}",
                        w.get_connection_error(),
                        toasts_text(&w)
                    ));
                }
                // Decline, as the dialog's Cancel button does.
                w.set_show_confirm(false);
                w.invoke_confirm_cancelled();
                step2.set(2);
            }
            1 if !w.get_connection_error().is_empty() => {
                bail(format!(
                    "the connect failed instead of asking: {:?}",
                    w.get_connection_error()
                ));
            }
            2 => {
                let toasts = toasts_text(&w);
                if !toasts.contains("Not connected.") || !toasts.contains(address2.as_str()) {
                    return bail(format!("declining should say so plainly: {toasts:?}"));
                }
                if toasts.to_lowercase().contains("failed") || !w.get_connection_error().is_empty()
                {
                    return bail(format!(
                        "declining is not an error: {:?} / {toasts:?}",
                        w.get_connection_error()
                    ));
                }
                if w.get_screen() == Screen::Workspace || known2.exists() {
                    return bail("declining must neither connect nor store the key".into());
                }
                // Again; the question comes back, and this time it is accepted.
                w.invoke_connect("tunnelled".into());
                step2.set(3);
            }
            3 if w.get_show_confirm() => {
                if !w.get_confirm_message().contains(fingerprint2.as_str()) {
                    return bail("the second question lost the fingerprint".into());
                }
                w.set_show_confirm(false);
                w.invoke_confirm_accepted();
                step2.set(4);
            }
            // Accepting records the key and connects again by itself.
            4 if w.get_screen() == Screen::Workspace => {
                let stored: std::collections::HashMap<String, String> =
                    serde_json::from_str(&std::fs::read_to_string(&known2).unwrap_or_default())
                        .unwrap_or_default();
                let expected = fingerprint2.trim_start_matches("SHA256:");
                if stored.get(address2.as_str()).map(String::as_str) != Some(expected) {
                    return bail(format!("known hosts holds {stored:?}"));
                }
                if w.get_show_confirm() {
                    return bail("a trusted key must not be asked about again".into());
                }
                step2.set(5);
                slint::quit_event_loop().unwrap();
            }
            4 if !w.get_connection_error().is_empty() => {
                bail(format!(
                    "the retry after accepting failed: {:?}",
                    w.get_connection_error()
                ));
            }
            _ => {}
        }
    });

    slint::run_event_loop().unwrap();
    drop(timer);
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    if let Some(msg) = failure.borrow().clone() {
        panic!("{msg}");
    }
    assert_eq!(step.get(), 5);
}
