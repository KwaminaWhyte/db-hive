//! SSH Tunnel Management
//!
//! This module provides SSH tunneling functionality for secure database connections.
//! It supports both password and key-based authentication and manages tunnel lifecycle.

use crate::models::connection::{SshAuthMethod, SshConfig};
use crate::models::{DbError, UnknownHostKey};
use russh::client;
use russh::keys::{Algorithm, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use std::collections::HashMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Active SSH tunnel information
struct TunnelInfo {
    /// Local port where tunnel is listening
    local_port: u16,
    /// Task handle for the tunnel listener
    task_handle: JoinHandle<()>,
    /// SSH session handle
    session: Arc<Mutex<client::Handle<SshClientHandler>>>,
}

/// SSH client handler
///
/// Verifies the server's host key against the known hosts store. A key that
/// matches the stored fingerprint is accepted. A key for a host that has no
/// entry is refused and reported, so the user can be asked; nothing is stored
/// until they accept (see [`trust_host_key`]). A key that differs from the
/// stored one is refused.
struct SshClientHandler {
    /// The SSH server's host, as written in the profile
    host: String,
    /// The SSH server's port
    port: u16,
    /// Set when the host key is refused, so `create_tunnel` can return a
    /// useful error instead of russh's generic one
    rejection: Arc<StdMutex<Option<DbError>>>,
}

impl client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let verdict = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, hash_alg } => {
                verify_host_key(&self.host, self.port, key, *hash_alg)
            }
            // Host certificates are never advertised (the default
            // `host_key_certificates` list is empty), so a server cannot
            // present one. Should that ever change, refuse: there is no
            // certificate authority to check it against.
            PublicKeyOrCertificate::Certificate(_) => Err(DbError::ConnectionError(
                "SSH host certificates are not supported".to_string(),
            )),
        };
        match verdict {
            Ok(()) => Ok(true),
            Err(error) => {
                // An unknown key is a question for the user, not a failure
                // worth a log line.
                if error.unknown_host_key().is_none() {
                    eprintln!("SSH host key verification failed: {}", error);
                }
                *self.rejection.lock().unwrap() = Some(error);
                Ok(false)
            }
        }
    }
}

/// File name of the known hosts store.
const KNOWN_HOSTS_FILE: &str = "ssh_known_hosts.json";

/// Path to the JSON file mapping "host:port" to trusted key fingerprints.
///
/// `DBHIVE_DATA_DIR`, when set, moves it under that directory like every
/// other store, so a test or a scratch profile never reads or writes the
/// user's real known hosts.
fn known_hosts_path() -> Option<PathBuf> {
    match std::env::var_os(crate::storage::DATA_DIR_ENV) {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir).join(KNOWN_HOSTS_FILE)),
        _ => dirs::data_dir().map(|d| d.join("db-hive").join(KNOWN_HOSTS_FILE)),
    }
}

/// The key the known hosts store files a server under.
fn known_hosts_key(host: &str, port: u16) -> String {
    format!("{}:{}", host, port)
}

/// What to do with a host key, given what the store holds for that host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostKeyDecision {
    /// The stored fingerprint matches: carry on.
    Trusted,
    /// Nothing is stored for this host: ask the user before trusting it.
    Unknown,
    /// A different fingerprint is stored: refuse.
    Changed {
        /// The fingerprint on record.
        stored: String,
    },
}

/// Decide whether a presented fingerprint is acceptable. Pure: no file, no
/// network.
pub fn decide_host_key(stored: Option<&str>, presented: &str) -> HostKeyDecision {
    match stored {
        Some(stored) if stored == presented => HostKeyDecision::Trusted,
        Some(stored) => HostKeyDecision::Changed {
            stored: stored.to_string(),
        },
        None => HostKeyDecision::Unknown,
    }
}

fn read_known_hosts(path: &Path) -> Result<HashMap<String, String>, DbError> {
    match std::fs::read_to_string(path) {
        Ok(contents) => serde_json::from_str(&contents).map_err(|e| {
            DbError::ConnectionError(format!(
                "Corrupt SSH known hosts file at {}: {}",
                path.display(),
                e
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(DbError::ConnectionError(format!(
            "Cannot read SSH known hosts file: {}",
            e
        ))),
    }
}

fn locate_known_hosts() -> Result<PathBuf, DbError> {
    known_hosts_path().ok_or_else(|| {
        DbError::ConnectionError("Cannot locate application data directory".to_string())
    })
}

/// Check a presented key against the known hosts file at `path`.
///
/// `Ok(())` only when the stored fingerprint matches. An unknown host yields
/// [`DbError::UnknownHostKey`] and stores nothing; a changed key yields a
/// `ConnectionError` that says so.
fn check_host_key_at(
    path: &Path,
    host: &str,
    port: u16,
    key_type: &str,
    fingerprint: &str,
) -> Result<(), DbError> {
    let hosts = read_known_hosts(path)?;
    let server_addr = known_hosts_key(host, port);
    match decide_host_key(hosts.get(&server_addr).map(String::as_str), fingerprint) {
        HostKeyDecision::Trusted => Ok(()),
        HostKeyDecision::Changed { stored } => Err(DbError::ConnectionError(format!(
            "Host key for {} has CHANGED (stored fingerprint {}, server presented {}). \
             This may indicate a man-in-the-middle attack. If the server's key was \
             legitimately rotated, remove the entry for this host from {} and reconnect.",
            server_addr,
            stored,
            fingerprint,
            path.display()
        ))),
        HostKeyDecision::Unknown => Err(DbError::UnknownHostKey(UnknownHostKey {
            host: host.to_string(),
            port,
            key_type: key_type.to_string(),
            fingerprint: fingerprint.to_string(),
        })),
    }
}

/// The fingerprint the known hosts store keeps for a key: the SHA-256 of the
/// key's SSH wire encoding, in unpadded standard base64, with no `SHA256:`
/// prefix.
///
/// This is the form every stored fingerprint has, so it must never change:
/// a different form would turn every trusted host into a "changed" one.
fn host_key_fingerprint(key: &PublicKey) -> String {
    let printed = key.fingerprint(HashAlg::Sha256).to_string();
    match printed.strip_prefix("SHA256:") {
        Some(bare) => bare.to_string(),
        None => printed,
    }
}

/// The key type shown to the user, such as `ssh-ed25519`. For an RSA key it
/// names the signature algorithm when the handshake reported one.
fn host_key_type(key: &PublicKey, hash_alg: Option<HashAlg>) -> String {
    match key.algorithm() {
        Algorithm::Rsa { hash } => Algorithm::Rsa {
            hash: hash_alg.or(hash),
        }
        .as_str()
        .to_string(),
        other => other.as_str().to_string(),
    }
}

/// Verify a server host key against the known hosts store.
fn verify_host_key(
    host: &str,
    port: u16,
    key: &PublicKey,
    hash_alg: Option<HashAlg>,
) -> Result<(), DbError> {
    let path = locate_known_hosts()?;
    check_host_key_at(
        &path,
        host,
        port,
        &host_key_type(key, hash_alg),
        &host_key_fingerprint(key),
    )
}

/// Record `fingerprint` as the trusted key of `host:port` in the file at
/// `path`.
///
/// Refuses to replace a different fingerprint already on record: approving a
/// new host must never be a way to wave through a changed key.
fn trust_host_key_at(path: &Path, host: &str, port: u16, fingerprint: &str) -> Result<(), DbError> {
    let fingerprint = fingerprint.trim();
    if host.trim().is_empty() || fingerprint.is_empty() {
        return Err(DbError::InvalidInput(
            "A host and a key fingerprint are required to trust an SSH host key".to_string(),
        ));
    }
    let mut hosts = read_known_hosts(path)?;
    let server_addr = known_hosts_key(host, port);
    match decide_host_key(hosts.get(&server_addr).map(String::as_str), fingerprint) {
        HostKeyDecision::Trusted => return Ok(()),
        HostKeyDecision::Changed { stored } => {
            return Err(DbError::ConnectionError(format!(
                "A different host key is already trusted for {} (stored fingerprint {}). \
                 If the server's key was legitimately rotated, remove the entry for this \
                 host from {} and reconnect.",
                server_addr,
                stored,
                path.display()
            )))
        }
        HostKeyDecision::Unknown => {}
    }
    hosts.insert(server_addr, fingerprint.to_string());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            DbError::ConnectionError(format!("Cannot create data directory: {}", e))
        })?;
    }
    let json = serde_json::to_string_pretty(&hosts).map_err(|e| {
        DbError::ConnectionError(format!("Cannot serialize SSH known hosts: {}", e))
    })?;
    std::fs::write(path, json)
        .map_err(|e| DbError::ConnectionError(format!("Cannot write SSH known hosts file: {}", e)))
}

/// Record an SSH server's host key as trusted, after the user approved it.
///
/// `fingerprint` is the value carried by [`DbError::UnknownHostKey`]. Blocking
/// file I/O: call it off the UI thread.
pub fn trust_host_key(host: &str, port: u16, fingerprint: &str) -> Result<(), DbError> {
    trust_host_key_at(&locate_known_hosts()?, host, port, fingerprint)
}

/// SSH Tunnel Manager
///
/// Manages SSH tunnel connections for database access
#[derive(Clone)]
pub struct SshTunnelManager {
    /// Active tunnels indexed by connection ID
    tunnels: Arc<Mutex<HashMap<String, TunnelInfo>>>,
}

impl SshTunnelManager {
    /// Create a new SSH tunnel manager
    pub fn new() -> Self {
        Self {
            tunnels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Create and start an SSH tunnel
    ///
    /// # Arguments
    ///
    /// * `connection_id` - Unique identifier for this connection
    /// * `config` - SSH tunnel configuration
    /// * `ssh_password` - Password for SSH authentication (if using password auth)
    /// * `db_host` - Target database host (from SSH server's perspective)
    /// * `db_port` - Target database port
    ///
    /// # Returns
    ///
    /// The local port where the tunnel is listening
    pub async fn create_tunnel(
        &self,
        connection_id: String,
        config: &SshConfig,
        ssh_password: Option<String>,
        db_host: String,
        db_port: u16,
    ) -> Result<u16, DbError> {
        // Check if tunnel already exists
        {
            let tunnels = self.tunnels.lock().await;
            if tunnels.contains_key(&connection_id) {
                return Err(DbError::ConnectionError(format!(
                    "SSH tunnel already exists for connection {}",
                    connection_id
                )));
            }
        }

        // Determine local port
        let local_port = if config.local_port == 0 {
            // Auto-assign a free port
            self.find_free_port()?
        } else {
            config.local_port
        };

        // Create SSH client configuration
        let ssh_config = Arc::new(client::Config::default());
        let ssh_addr = format!("{}:{}", config.host, config.port);
        let rejection: Arc<StdMutex<Option<DbError>>> = Arc::new(StdMutex::new(None));
        let sh = SshClientHandler {
            host: config.host.clone(),
            port: config.port,
            rejection: rejection.clone(),
        };

        // Connect to SSH server (host key is verified by the handler)
        let mut session = match client::connect(ssh_config, &ssh_addr, sh).await {
            Ok(session) => session,
            Err(e) => {
                // Prefer the host key rejection over russh's generic error
                let rejected = rejection.lock().unwrap().take();
                return Err(rejected.unwrap_or_else(|| {
                    DbError::ConnectionError(format!("SSH connection failed: {}", e))
                }));
            }
        };

        // Authenticate
        match &config.auth_method {
            SshAuthMethod::Password => {
                let password = ssh_password.ok_or_else(|| {
                    DbError::AuthError("SSH password required but not provided".to_string())
                })?;

                let auth_result = session
                    .authenticate_password(&config.username, &password)
                    .await
                    .map_err(|e| {
                        DbError::AuthError(format!("SSH password authentication failed: {}", e))
                    })?;

                if !auth_result.success() {
                    return Err(DbError::AuthError(
                        "SSH authentication failed: incorrect password".to_string(),
                    ));
                }
            }
            SshAuthMethod::PrivateKey => {
                let key_path = config.private_key_path.as_ref().ok_or_else(|| {
                    DbError::InvalidInput(
                        "Private key path required for key authentication".to_string(),
                    )
                })?;

                // Load private key
                let key_data = std::fs::read(key_path).map_err(|e| {
                    DbError::ConnectionError(format!("Failed to read private key: {}", e))
                })?;

                // The SSH secret doubles as the passphrase for an encrypted
                // key; empty or absent means the key is not encrypted.
                let passphrase = ssh_password.as_deref().filter(|p| !p.is_empty());
                let key = russh::keys::decode_secret_key(
                    std::str::from_utf8(&key_data).map_err(|e| {
                        DbError::AuthError(format!("Invalid UTF-8 in key file: {}", e))
                    })?,
                    passphrase,
                )
                .map_err(|e| DbError::AuthError(format!("Failed to parse private key: {}", e)))?;

                // An RSA key signs with the strongest SHA-2 hash the server
                // says it takes. A server that says nothing gets SHA-512, and
                // SHA-1 is never offered.
                let hash_alg = if key.algorithm().is_rsa() {
                    match session.best_supported_rsa_hash().await {
                        Ok(Some(Some(hash))) => Some(hash),
                        _ => Some(HashAlg::Sha512),
                    }
                } else {
                    None
                };

                let auth_result = session
                    .authenticate_publickey(
                        &config.username,
                        PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
                    )
                    .await
                    .map_err(|e| {
                        DbError::AuthError(format!("SSH key authentication failed: {}", e))
                    })?;

                if !auth_result.success() {
                    return Err(DbError::AuthError(
                        "SSH key authentication failed".to_string(),
                    ));
                }
            }
        }

        let session = Arc::new(Mutex::new(session));

        // Start local listener
        let listener = TcpListener::bind(format!("127.0.0.1:{}", local_port)).map_err(|e| {
            DbError::ConnectionError(format!("Failed to bind local port {}: {}", local_port, e))
        })?;

        let actual_port = listener
            .local_addr()
            .map_err(|e| DbError::InternalError(format!("Failed to get local address: {}", e)))?
            .port();

        // Spawn tunnel forwarding task
        let session_clone = session.clone();
        let db_host_clone = db_host.clone();
        let task_handle = tokio::spawn(async move {
            Self::run_tunnel_listener(listener, session_clone, db_host_clone, db_port).await;
        });

        // Store tunnel info
        let tunnel_info = TunnelInfo {
            local_port: actual_port,
            task_handle,
            session,
        };

        self.tunnels.lock().await.insert(connection_id, tunnel_info);

        Ok(actual_port)
    }

    /// Run the tunnel listener loop
    async fn run_tunnel_listener(
        listener: TcpListener,
        session: Arc<Mutex<client::Handle<SshClientHandler>>>,
        db_host: String,
        db_port: u16,
    ) {
        // Set non-blocking mode
        listener.set_nonblocking(true).ok();

        loop {
            // Accept incoming connection
            let stream = match TcpListener::accept(&listener) {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                    continue;
                }
                Err(e) => {
                    eprintln!("SSH tunnel listener error: {}", e);
                    break;
                }
            };

            // Convert to tokio TcpStream
            stream.set_nonblocking(false).ok();
            let tokio_stream = match TcpStream::from_std(stream) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("Failed to convert stream: {}", e);
                    continue;
                }
            };

            // Spawn handler for this connection
            let session_clone = session.clone();
            let db_host_clone = db_host.clone();
            tokio::spawn(async move {
                if let Err(e) = Self::handle_tunnel_connection(
                    tokio_stream,
                    session_clone,
                    db_host_clone,
                    db_port,
                )
                .await
                {
                    eprintln!("Tunnel connection error: {}", e);
                }
            });
        }
    }

    /// Handle a single tunneled connection
    async fn handle_tunnel_connection(
        mut local_stream: TcpStream,
        session: Arc<Mutex<client::Handle<SshClientHandler>>>,
        db_host: String,
        db_port: u16,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Open SSH channel for port forwarding
        let session_guard = session.lock().await;
        let mut channel = session_guard
            .channel_open_direct_tcpip(&db_host, db_port as u32, "127.0.0.1", 0)
            .await?;
        drop(session_guard);

        // Buffer for data transfer
        let mut local_buf = vec![0u8; 8192];

        loop {
            tokio::select! {
                // Read from local and write to remote
                result = local_stream.read(&mut local_buf) => {
                    match result {
                        Ok(0) => break, // Connection closed
                        Ok(n) => {
                            channel.data(&local_buf[..n]).await?;
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                // Read from remote and write to local
                result = channel.wait() => {
                    match result {
                        Some(russh::ChannelMsg::Data { data }) => {
                            local_stream.write_all(&data).await?;
                        }
                        Some(russh::ChannelMsg::Eof) | None => break,
                        _ => {}
                    }
                }
            }
        }

        Ok(())
    }

    /// Find a free local port
    fn find_free_port(&self) -> Result<u16, DbError> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| DbError::InternalError(format!("Failed to find free port: {}", e)))?;

        let port = listener
            .local_addr()
            .map_err(|e| DbError::InternalError(format!("Failed to get local address: {}", e)))?
            .port();

        Ok(port)
    }

    /// Close a tunnel by connection ID
    pub async fn close_tunnel(&self, connection_id: &str) -> Result<(), DbError> {
        let mut tunnels = self.tunnels.lock().await;

        if let Some(tunnel_info) = tunnels.remove(connection_id) {
            // Abort the listener task
            tunnel_info.task_handle.abort();

            // Close the SSH session
            let session = tunnel_info.session.lock().await;
            session
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await
                .map_err(|e| {
                    DbError::InternalError(format!("Failed to disconnect SSH session: {}", e))
                })?;
        }

        Ok(())
    }

    /// Check if a tunnel exists for a connection
    pub async fn has_tunnel(&self, connection_id: &str) -> bool {
        let tunnels = self.tunnels.lock().await;
        tunnels.contains_key(connection_id)
    }

    /// Get the local port for a tunnel
    pub async fn get_local_port(&self, connection_id: &str) -> Option<u16> {
        let tunnels = self.tunnels.lock().await;
        tunnels.get(connection_id).map(|t| t.local_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dbhive-core-hostkey-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("nested").join(KNOWN_HOSTS_FILE)
    }

    #[test]
    fn decision_covers_unknown_matching_and_changed() {
        assert_eq!(decide_host_key(None, "fp-a"), HostKeyDecision::Unknown);
        assert_eq!(
            decide_host_key(Some("fp-a"), "fp-a"),
            HostKeyDecision::Trusted
        );
        assert_eq!(
            decide_host_key(Some("fp-a"), "fp-b"),
            HostKeyDecision::Changed {
                stored: "fp-a".to_string()
            }
        );
    }

    #[test]
    fn an_unknown_host_is_reported_and_nothing_is_stored() {
        let path = scratch("unknown");
        let err = check_host_key_at(&path, "bastion", 22, "ssh-ed25519", "fp-a").unwrap_err();
        assert_eq!(
            err.unknown_host_key(),
            Some(&UnknownHostKey {
                host: "bastion".to_string(),
                port: 22,
                key_type: "ssh-ed25519".to_string(),
                fingerprint: "fp-a".to_string(),
            })
        );
        assert!(!path.exists(), "asking must not write the store");
        // Asking twice is still a question, never silent trust.
        assert!(
            check_host_key_at(&path, "bastion", 22, "ssh-ed25519", "fp-a")
                .unwrap_err()
                .unknown_host_key()
                .is_some()
        );
    }

    #[test]
    fn a_trusted_key_matches_and_a_changed_one_is_refused() {
        let path = scratch("trusted");
        trust_host_key_at(&path, "bastion", 22, "fp-a").unwrap();
        assert!(check_host_key_at(&path, "bastion", 22, "ssh-ed25519", "fp-a").is_ok());

        let err = check_host_key_at(&path, "bastion", 22, "ssh-ed25519", "fp-b").unwrap_err();
        assert!(err.unknown_host_key().is_none(), "changed is not unknown");
        let text = err.to_string();
        assert!(text.contains("has CHANGED"), "{text}");
        assert!(text.contains("fp-a") && text.contains("fp-b"), "{text}");

        // The same host on another port is a different server.
        assert!(
            check_host_key_at(&path, "bastion", 2222, "ssh-ed25519", "fp-a")
                .unwrap_err()
                .unknown_host_key()
                .is_some()
        );
    }

    #[test]
    fn trusting_keeps_the_file_format_and_never_replaces_a_key() {
        let path = scratch("format");
        trust_host_key_at(&path, "bastion", 22, "fp-a").unwrap();
        trust_host_key_at(&path, "other", 2222, "fp-c").unwrap();
        // Trusting the same key again is a no-op.
        trust_host_key_at(&path, "bastion", 22, "fp-a").unwrap();

        let stored: HashMap<String, String> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(stored["bastion:22"], "fp-a");
        assert_eq!(stored["other:2222"], "fp-c");

        let err = trust_host_key_at(&path, "bastion", 22, "fp-b").unwrap_err();
        assert!(err.to_string().contains("already trusted"), "{err}");
        assert!(check_host_key_at(&path, "bastion", 22, "ssh-ed25519", "fp-a").is_ok());

        assert!(trust_host_key_at(&path, "", 22, "fp-a").is_err());
        assert!(trust_host_key_at(&path, "bastion", 22, "  ").is_err());
    }

    /// Fixed public keys with the fingerprints russh-keys 0.45 produced for
    /// them (captured before the move to russh 0.66; the same values
    /// `ssh-keygen -lf` prints after `SHA256:`). Stored fingerprints were
    /// written in this form, so a change here would make every trusted host
    /// look like a changed one.
    #[test]
    fn fingerprints_keep_the_form_already_stored_in_known_hosts() {
        let cases = [
            (
                "AAAAC3NzaC1lZDI1NTE5AAAAIHxZV8mOEO26bjEAMH8G4jWCFZjMQlbcYGQMfSRRvZHP",
                "ssh-ed25519",
                "CGLPIf5VuDBl5KgUpqJCUDcN9O4h+yxqaZCwVFQoblM",
            ),
            (
                "AAAAB3NzaC1yc2EAAAADAQABAAABAQDW/J7eI8aWMNTb2+DtJmuHRgycFz5ZDjYYgaFQjxLv0SSX\
                 IFlFKIa/OKqFoJwqYoEGDfzdPp/vnIqrqTKNd/LmjgjLJ5E4/ylFBpFuN0E9lDLGurGMxSJCwdIu\
                 LXclL89jKBjkpD+fP3FDBdpZlTOHL2nlwcvBwze19C9D2+jeSX/YHsyADTZhCGr1lz14oIXGUrAk\
                 RzbUGwA8qd/kegNJ7Vb7rTzNVyey/h5y+ZfPeep2DWC6kMWZitgPTcqlc5faHZEGJrG8HcF4C4f9\
                 rsWqlw627voyUoQfwqDafkIyTFdoT6R3SNetpdOerXk1NEhbGLPh64KMiznVuk1oE5mn",
                "ssh-rsa",
                "TYmH41qQDXD/aQRG0hITp/Dwl1ro5aTLYXPv2VO1G+4",
            ),
            (
                "AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBC3TbImKMryXFprmpzhlPfQG\
                 4VZd7fZIIcqZivgtgmcOLZ/nEPo5AQbLl2O9ieqJurPvUOgm+MAfW8ijKuGM0jg=",
                "ecdsa-sha2-nistp256",
                "+GQJGv5+hYiRCii4ZsUIYnczjH1DeBgrcQnhmp3e4ik",
            ),
        ];
        for (blob, key_type, fingerprint) in cases {
            let key = russh::keys::parse_public_key_base64(blob).unwrap();
            assert_eq!(host_key_fingerprint(&key), fingerprint, "{key_type}");
            assert_eq!(host_key_type(&key, None), key_type);
            assert!(!host_key_fingerprint(&key).contains(':'), "no prefix");
            assert!(!host_key_fingerprint(&key).ends_with('='), "no padding");
        }
        // An RSA key is named after the signature algorithm when one is known.
        let rsa = russh::keys::parse_public_key_base64(cases[1].0).unwrap();
        assert_eq!(host_key_type(&rsa, Some(HashAlg::Sha256)), "rsa-sha2-256");
        assert_eq!(host_key_type(&rsa, Some(HashAlg::Sha512)), "rsa-sha2-512");
    }

    #[test]
    fn a_corrupt_store_is_an_error_not_an_empty_store() {
        let path = scratch("corrupt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let err = check_host_key_at(&path, "bastion", 22, "ssh-ed25519", "fp-a").unwrap_err();
        assert!(err.unknown_host_key().is_none());
        assert!(err.to_string().contains("Corrupt SSH known hosts"), "{err}");
        assert!(trust_host_key_at(&path, "bastion", 22, "fp-a").is_err());
    }
}
