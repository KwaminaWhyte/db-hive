//! What each SSL mode does on the wire for MySQL and Redis, against real
//! servers.
//!
//! Ignored by default: it needs a MySQL on localhost:3306 that accepts `root`
//! without a password, and a Redis on localhost:6379.
//!
//!     cargo test -p dbhive-core --test tls_modes_live -- --ignored
//!
//! It only connects and reads status; it creates and changes nothing.
//!
//! Environment:
//! - `DBHIVE_MYSQL_PORT`: another MySQL port, for example a throwaway server
//!   started with `--tls-version=''` (no TLS), which is the only way to see
//!   Prefer fall back to plaintext and Require refuse.
//! - `DBHIVE_REDIS_PORT`: another plaintext Redis port.
//! - `DBHIVE_REDIS_TLS_PORT`: a Redis TLS port (`redis-server --tls-port`),
//!   which adds the TLS half of the Redis test.
//!
//! What it proves that the unit tests cannot:
//! - MySQL: Disable is plaintext; Prefer always connects and is encrypted
//!   exactly when the server offers TLS; Require is encrypted or refused,
//!   never plaintext.
//! - Redis: Disable and Prefer are plaintext; Require speaks TLS, so it fails
//!   on a plaintext port and gets as far as the certificate on a TLS port.

use dbhive_core::drivers::mysql::MysqlDriver;
use dbhive_core::drivers::redis::RedisDriver;
use dbhive_core::drivers::{ConnectionOptions, DatabaseDriver};
use dbhive_core::models::SslMode;
use std::time::Duration;

fn port(var: &str, default: u16) -> u16 {
    std::env::var(var)
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(default)
}

fn mysql_opts(ssl_mode: SslMode) -> ConnectionOptions {
    ConnectionOptions {
        host: "127.0.0.1".to_string(),
        port: port("DBHIVE_MYSQL_PORT", 3306),
        username: "root".to_string(),
        password: None,
        database: None,
        timeout: Some(10),
        require_tls: false,
        ssl_mode,
        // Naming the server keeps the driver on the TCP connection. Without
        // it mysql_async moves a loopback connection onto the server's Unix
        // socket after connecting, and the session then reports no cipher
        // whatever happened on the wire.
        tls_server_name: Some("localhost".to_string()),
    }
}

async fn mysql_status(d: &MysqlDriver, sql: &str) -> String {
    let r = d
        .execute_query(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    match r.rows.first().and_then(|row| row.get(1)) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

async fn mysql_session_is_encrypted(d: &MysqlDriver) -> bool {
    !mysql_status(d, "SHOW SESSION STATUS LIKE 'Ssl_cipher'")
        .await
        .is_empty()
}

#[tokio::test]
#[ignore = "needs a local MySQL on localhost:3306 (root, no password)"]
async fn mysql_each_ssl_mode_does_what_it_says_on_the_wire() {
    let plain = MysqlDriver::connect(mysql_opts(SslMode::Disable))
        .await
        .expect("Disable connects");
    assert!(
        !mysql_session_is_encrypted(&plain).await,
        "Disable must not encrypt"
    );
    let server_has_tls = !mysql_status(&plain, "SHOW GLOBAL STATUS LIKE 'Current_tls_version'")
        .await
        .is_empty();
    println!("mysql server TLS: {server_has_tls}");

    // Prefer: always connects, encrypted exactly when the server can (a
    // self-signed certificate is accepted).
    let prefer = MysqlDriver::connect(mysql_opts(SslMode::Prefer))
        .await
        .expect("Prefer connects whether or not the server has TLS");
    assert_eq!(mysql_session_is_encrypted(&prefer).await, server_has_tls);

    // The default shape of a profile (no server name given) connects too.
    let mut default_shape = mysql_opts(SslMode::Prefer);
    default_shape.tls_server_name = None;
    MysqlDriver::connect(default_shape)
        .await
        .expect("Prefer without a server name connects")
        .test_connection()
        .await
        .unwrap();

    // Require: never plaintext.
    match MysqlDriver::connect(mysql_opts(SslMode::Require)).await {
        Ok(required) => {
            assert!(server_has_tls, "Require connected to a server without TLS");
            assert!(mysql_session_is_encrypted(&required).await);
        }
        Err(e) => println!("mysql Require refused (server TLS: {server_has_tls}): {e}"),
    }

    // Require with a name the certificate cannot carry: the name is what is
    // verified, so this must never succeed.
    let mut wrong_name = mysql_opts(SslMode::Require);
    wrong_name.tls_server_name = Some("wrong-name.invalid".to_string());
    assert!(MysqlDriver::connect(wrong_name).await.is_err());
}

fn redis_opts(port: u16, ssl_mode: SslMode) -> ConnectionOptions {
    ConnectionOptions {
        host: "127.0.0.1".to_string(),
        port,
        username: String::new(),
        password: None,
        database: Some("15".to_string()),
        timeout: Some(3),
        require_tls: false,
        ssl_mode,
        tls_server_name: None,
    }
}

/// Connect and ping. A server that never answers counts as a failure.
async fn redis_ping(port: u16, ssl_mode: SslMode) -> Result<(), String> {
    let attempt = async {
        let d = RedisDriver::connect(redis_opts(port, ssl_mode))
            .await
            .map_err(|e| e.to_string())?;
        d.test_connection().await.map_err(|e| e.to_string())
    };
    // The driver gives up by itself after `timeout` (3 seconds here); this
    // outer limit only stops the test from hanging if it does not.
    match tokio::time::timeout(Duration::from_secs(20), attempt).await {
        Ok(result) => result,
        Err(_) => panic!("the driver did not give up within its own connect timeout"),
    }
}

#[tokio::test]
#[ignore = "needs a local Redis on localhost:6379"]
async fn redis_each_ssl_mode_does_what_it_says_on_the_wire() {
    let plain_port = port("DBHIVE_REDIS_PORT", 6379);

    // A plaintext port: Disable and Prefer work, Require must not.
    redis_ping(plain_port, SslMode::Disable)
        .await
        .expect("Disable connects to a plaintext port");
    redis_ping(plain_port, SslMode::Prefer)
        .await
        .expect("Prefer connects to a plaintext port");
    let refused = redis_ping(plain_port, SslMode::Require)
        .await
        .expect_err("Require must not connect to a plaintext port");
    assert!(
        !refused.contains("feature is not enabled"),
        "TLS support is not compiled in: {refused}"
    );
    println!("redis Require on the plaintext port: {refused}");

    // A TLS port, when one is given: plaintext modes cannot talk to it, and
    // Require either verifies the certificate and works or refuses it.
    let Some(tls_port) = std::env::var("DBHIVE_REDIS_TLS_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
    else {
        println!("DBHIVE_REDIS_TLS_PORT not set: TLS port not tested");
        return;
    };
    assert!(redis_ping(tls_port, SslMode::Disable).await.is_err());
    assert!(redis_ping(tls_port, SslMode::Prefer).await.is_err());
    match redis_ping(tls_port, SslMode::Require).await {
        Ok(()) => println!("redis Require on the TLS port: connected, certificate trusted"),
        Err(e) => {
            assert!(!e.contains("feature is not enabled"), "{e}");
            println!("redis Require on the TLS port refused: {e}");
        }
    }
}
