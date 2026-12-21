//! How the PostgreSQL driver connects, against a real PostgreSQL.
//!
//! Ignored by default: it needs a PostgreSQL on localhost:5432 that accepts the
//! current OS user without a password.
//!
//!     cargo test -p dbhive-core --test postgres_connect_live -- --ignored
//!
//! `DBHIVE_PG_PORT` points it at another port, for example a throwaway
//! cluster started with `ssl=on` and a self-signed certificate, which is the
//! only way to see Prefer encrypt and Require refuse an untrusted certificate.
//!
//! It never touches an existing database: the one test that writes creates a
//! database with a unique name, works only inside it, and drops it at the end
//! (also if an assertion fails, because the drop runs from a guard).
//!
//! What it proves that the unit tests cannot:
//! - each SSL mode does what it says on the wire: Disable is plaintext,
//!   Prefer encrypts exactly when the server offers TLS, and Require never
//!   falls back to plaintext;
//! - a database name that looks like connection parameters is sent to the
//!   server as a database name;
//! - listing tables reports the catalog estimate and never counts rows.

use dbhive_core::drivers::postgres::PostgresDriver;
use dbhive_core::drivers::{ConnectionOptions, DatabaseDriver};
use dbhive_core::models::SslMode;

fn opts(database: &str, ssl_mode: SslMode) -> ConnectionOptions {
    ConnectionOptions {
        host: "localhost".to_string(),
        port: std::env::var("DBHIVE_PG_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(5432),
        username: std::env::var("USER").unwrap_or_else(|_| "postgres".to_string()),
        password: None,
        database: Some(database.to_string()),
        timeout: Some(10),
        require_tls: false,
        ssl_mode,
        tls_server_name: None,
    }
}

/// Drops the scratch database when the test ends, however it ends.
struct Scratch {
    name: String,
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let name = self.name.clone();
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                if let Ok(admin) = PostgresDriver::connect(opts("postgres", SslMode::Disable)).await
                {
                    let _ = admin
                        .execute_query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
                        .await;
                }
            });
        })
        .join();
    }
}

async fn scalar(d: &PostgresDriver, sql: &str) -> String {
    let r = d
        .execute_query(sql)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    match &r.rows[0][0] {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Whether the session this driver hands out is encrypted.
async fn session_is_encrypted(d: &PostgresDriver) -> bool {
    scalar(
        d,
        "SELECT ssl::text FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
    )
    .await
        == "true"
}

#[tokio::test]
#[ignore = "needs a local PostgreSQL on localhost:5432 (trust auth)"]
async fn each_ssl_mode_does_what_it_says_on_the_wire() {
    let plain = PostgresDriver::connect(opts("postgres", SslMode::Disable))
        .await
        .expect("Disable connects");
    assert!(
        !session_is_encrypted(&plain).await,
        "Disable must not encrypt"
    );
    let server_has_tls = scalar(&plain, "SHOW ssl").await == "on";

    // Prefer: encrypted exactly when the server can, and it connects either
    // way (a self-signed certificate is accepted).
    let prefer = PostgresDriver::connect(opts("postgres", SslMode::Prefer))
        .await
        .expect("Prefer connects whether or not the server has TLS");
    assert_eq!(session_is_encrypted(&prefer).await, server_has_tls);

    // Require: never plaintext. Without TLS on the server it must fail; with
    // TLS it either verifies the certificate and encrypts, or fails.
    match PostgresDriver::connect(opts("postgres", SslMode::Require)).await {
        Ok(required) => {
            assert!(server_has_tls, "Require connected to a server without TLS");
            assert!(session_is_encrypted(&required).await);
        }
        Err(e) => println!("Require refused (server TLS: {server_has_tls}): {e}"),
    }

    // require_tls forces Require whatever the profile says.
    let mut forced = opts("postgres", SslMode::Disable);
    forced.require_tls = true;
    if let Ok(d) = PostgresDriver::connect(forced).await {
        assert!(session_is_encrypted(&d).await);
    } else {
        // Refused: fine, as long as it did not connect in plaintext.
    }
}

/// The shape of a connection through an SSH tunnel: the socket goes to a
/// loopback address, and the name kept for the certificate is the server's
/// real one. The name here does not resolve, so connecting at all proves the
/// address is what is dialled; and Require, which verifies against the name,
/// must never accept this server's certificate for it.
#[tokio::test]
#[ignore = "needs a local PostgreSQL on localhost:5432 (trust auth)"]
async fn a_tunnelled_connection_dials_the_address_and_verifies_the_name() {
    let tunnelled = |ssl_mode: SslMode| {
        let mut o = opts("postgres", ssl_mode);
        o.host = "127.0.0.1".to_string();
        o.tls_server_name = Some("db-behind-a-tunnel.invalid".to_string());
        o
    };

    let plain = PostgresDriver::connect(tunnelled(SslMode::Disable))
        .await
        .expect("the tunnel address is dialled, not the name");
    let server_has_tls = scalar(&plain, "SHOW ssl").await == "on";

    let prefer = PostgresDriver::connect(tunnelled(SslMode::Prefer))
        .await
        .expect("Prefer connects through the tunnel address");
    assert_eq!(session_is_encrypted(&prefer).await, server_has_tls);

    assert!(
        PostgresDriver::connect(tunnelled(SslMode::Require))
            .await
            .is_err(),
        "no certificate is valid for a name under .invalid"
    );
}

#[tokio::test]
#[ignore = "needs a local PostgreSQL on localhost:5432 (trust auth)"]
async fn a_database_name_cannot_add_connection_parameters() {
    // As a key=value string this would have redirected the connection to
    // 203.0.113.1 (a reserved, unroutable address) on port 1. As a typed
    // value it reaches the local server, which answers that no such database
    // exists. The timeout is short so a redirected attempt would fail as a
    // timeout, not as a server error.
    let name = "postgres host=203.0.113.1 port=1";
    let err = match PostgresDriver::connect(opts(name, SslMode::Disable)).await {
        Ok(_) => panic!("a database with that name should not exist"),
        Err(e) => e.to_string(),
    };
    // "db error" is the driver's wording for an error sent by a server. Only
    // the local server can have sent one: nothing answers at 203.0.113.1.
    assert!(
        err.contains("db error"),
        "expected the local server to reject the database name, got: {err}"
    );
}

#[tokio::test]
#[ignore = "needs a local PostgreSQL on localhost:5432 (trust auth)"]
async fn listing_tables_uses_the_catalog_estimate() {
    let name = format!("dbhive_connect_{}", std::process::id());
    let admin = PostgresDriver::connect(opts("postgres", SslMode::Disable))
        .await
        .expect("connect to postgres");
    admin
        .execute_query(&format!("DROP DATABASE IF EXISTS \"{name}\" WITH (FORCE)"))
        .await
        .unwrap();
    admin
        .execute_query(&format!("CREATE DATABASE \"{name}\""))
        .await
        .expect("create the scratch database");
    let _guard = Scratch { name: name.clone() };
    let d = PostgresDriver::connect(opts(&name, SslMode::Disable))
        .await
        .expect("connect to the scratch database");

    d.execute_query("CREATE TABLE analyzed (id int)")
        .await
        .unwrap();
    d.execute_query("INSERT INTO analyzed SELECT generate_series(1, 25)")
        .await
        .unwrap();
    d.execute_query("ANALYZE analyzed").await.unwrap();
    d.execute_query("CREATE TABLE untouched (id int)")
        .await
        .unwrap();
    d.execute_query("CREATE VIEW v AS SELECT * FROM analyzed")
        .await
        .unwrap();

    let tables = d.get_tables("public").await.unwrap();
    let count = |n: &str| tables.iter().find(|t| t.name == n).unwrap().row_count;

    assert_eq!(count("analyzed"), Some(25), "ANALYZE fills the estimate");
    // Never analyzed, no statistics: no estimate (PostgreSQL 14+), or an
    // estimate of 0 on older servers. Either way nothing was counted.
    assert!(
        matches!(count("untouched"), None | Some(0)),
        "{:?}",
        count("untouched")
    );
    assert_eq!(count("v"), None, "a view has no row count");
}
