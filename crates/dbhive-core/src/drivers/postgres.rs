//! PostgreSQL database driver implementation
//!
//! This module provides the PostgreSQL implementation of the DatabaseDriver trait
//! using tokio-postgres for async database operations.

use async_trait::async_trait;
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use futures_util::TryStreamExt;
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::NoTls;

use super::{ConnectionOptions, DatabaseDriver, QueryResult, TransactionFailure, MAX_RESULT_ROWS};
use crate::models::{
    ColumnInfo, DatabaseInfo, DbError, ForeignKeyInfo, IndexInfo, SchemaInfo, SslMode, TableInfo,
    TableSchema,
};

/// Count the top-level SQL statements in `sql` (PERF-11).
///
/// The previous heuristic was `sql.matches(';').count() > 1`, which misrouted
/// a single statement containing semicolons inside string literals (or
/// comments, or dollar-quoted bodies) to `batch_execute`: silently returning
/// no rows. This scanner ignores semicolons inside:
///
/// - single-quoted string literals (`'it''s'`: doubled-quote escape)
/// - double-quoted identifiers (`"weird;name"`)
/// - dollar-quoted strings (`$$ ... $$`, `$tag$ ... $tag$`)
/// - line comments (`-- ...`) and nested block comments (`/* ... */`)
///
/// A statement is only counted if it contains non-whitespace content, so a
/// trailing semicolon (`SELECT 1;`) still counts as one statement.
fn count_statements(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut statements = 0;
    // Whether the current segment (since the last top-level ';') has content.
    let mut has_content = false;

    while i < bytes.len() {
        match bytes[i] {
            b';' => {
                if has_content {
                    statements += 1;
                    has_content = false;
                }
                i += 1;
            }
            // Line comment: skip to end of line.
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            // Block comment: skip to matching close, honoring nesting
            // (PostgreSQL block comments nest).
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                let mut depth = 1;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            // Single-quoted string literal; '' is an escaped quote.
            b'\'' => {
                has_content = true;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2; // escaped quote, stay in string
                        } else {
                            i += 1; // closing quote
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            // Double-quoted identifier; "" is an escaped quote.
            b'"' => {
                has_content = true;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            i += 2;
                        } else {
                            i += 1;
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            // Possible dollar-quote opener: `$tag$` where tag is empty or
            // alphanumeric/underscore. If it doesn't parse as a delimiter
            // (e.g. `$1` positional parameter), treat the `$` as plain text.
            b'$' => {
                let tag_start = i + 1;
                let mut j = tag_start;
                while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'$' {
                    has_content = true;
                    let delim = &sql[i..=j];
                    // Scan for the matching closing delimiter.
                    let body_start = j + 1;
                    match sql[body_start..].find(delim) {
                        Some(pos) => i = body_start + pos + delim.len(),
                        None => i = bytes.len(), // unterminated: consume the rest
                    }
                } else {
                    has_content = true;
                    i += 1;
                }
            }
            c => {
                if !c.is_ascii_whitespace() {
                    has_content = true;
                }
                i += 1;
            }
        }
    }

    if has_content {
        statements += 1;
    }

    statements
}

/// PostgreSQL database driver
///
/// Manages connections to PostgreSQL databases and provides query execution
/// and metadata retrieval capabilities.
pub struct PostgresDriver {
    /// Connection pool backing all queries.
    ///
    /// Using a pool (instead of a single shared `Client`) means concurrent
    /// queries from multiple tabs no longer serialize on one connection, and a
    /// single dropped connection no longer kills the whole driver: deadpool
    /// recycles/recreates connections transparently.
    pool: Pool,
}

/// Default maximum number of pooled connections.
const POOL_MAX_SIZE: usize = 8;

impl PostgresDriver {
    /// Build the connection config from options.
    ///
    /// Every value goes through a typed setter. Nothing is formatted into a
    /// `key=value` string, so a database name such as `x host=evil` stays a
    /// database name and cannot add or replace a connection parameter.
    ///
    /// An empty user, password or database is left unset, as before.
    fn build_config(opts: &ConnectionOptions) -> tokio_postgres::Config {
        let mut config = tokio_postgres::Config::new();

        // Through an SSH tunnel `host` is the tunnel's local address. Like
        // libpq's `hostaddr`, the socket goes to that address while `host`
        // stays the server's real name, which is what the certificate is
        // verified against. No lookup is done on the name.
        match (
            opts.tls_server_name.as_deref().filter(|n| !n.is_empty()),
            opts.host.parse::<std::net::IpAddr>(),
        ) {
            (Some(name), Ok(addr)) => {
                config.host(name);
                config.hostaddr(addr);
            }
            _ => {
                config.host(&opts.host);
            }
        }
        config.port(opts.port);

        if !opts.username.is_empty() {
            config.user(&opts.username);
        }

        if let Some(password) = opts.password.as_deref().filter(|p| !p.is_empty()) {
            config.password(password);
        }

        if let Some(database) = opts.database.as_deref().filter(|d| !d.is_empty()) {
            config.dbname(database);
        }

        if let Some(timeout) = opts.timeout {
            config.connect_timeout(std::time::Duration::from_secs(timeout));
        }

        // Require has no plaintext fallback: without this the client would
        // quietly continue unencrypted when the server declines TLS.
        config.ssl_mode(match opts.effective_ssl_mode() {
            SslMode::Disable => PgSslMode::Disable,
            SslMode::Prefer => PgSslMode::Prefer,
            SslMode::Require => PgSslMode::Require,
        });

        config
    }

    /// The TLS connector for an SSL mode, or `None` for `Disable`.
    ///
    /// `Require` verifies the certificate chain and host name against the
    /// system trust store. `Prefer` does not verify: it already accepts a
    /// plaintext connection, so verification would add no protection and
    /// would lock out servers with a self-signed certificate.
    fn tls_connector(
        mode: &SslMode,
    ) -> Result<Option<postgres_native_tls::MakeTlsConnector>, DbError> {
        let mut builder = native_tls::TlsConnector::builder();
        match mode {
            SslMode::Disable => return Ok(None),
            SslMode::Prefer => {
                builder
                    .danger_accept_invalid_certs(true)
                    .danger_accept_invalid_hostnames(true);
            }
            SslMode::Require => {}
        }
        let connector = builder
            .build()
            .map_err(|e| DbError::ConnectionError(format!("TLS init failed: {}", e)))?;
        Ok(Some(postgres_native_tls::MakeTlsConnector::new(connector)))
    }

    /// Acquire a pooled client.
    ///
    /// Pool acquisition failures are mapped to `DbError::ConnectionError`
    /// (matching the variants already used elsewhere in this file).
    async fn client(&self) -> Result<deadpool_postgres::Client, DbError> {
        self.pool
            .get()
            .await
            .map_err(|e| DbError::ConnectionError(format!("Failed to acquire connection: {}", e)))
    }

    /// Convert a postgres::Row to a Vec of JSON values
    fn row_to_json_vec(row: &tokio_postgres::Row) -> Vec<serde_json::Value> {
        let mut values = Vec::new();

        for i in 0..row.len() {
            // Get column type
            let column = &row.columns()[i];
            let type_name = column.type_().name();

            // Try to convert the value based on its type
            let value = match type_name {
                "bool" => row
                    .try_get::<_, Option<bool>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::Bool(v))
                    .unwrap_or(serde_json::Value::Null),
                "int2" | "int4" => row
                    .try_get::<_, Option<i32>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::Number(v.into()))
                    .unwrap_or(serde_json::Value::Null),
                "int8" => row
                    .try_get::<_, Option<i64>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::Number(v.into()))
                    .unwrap_or(serde_json::Value::Null),
                "float4" => row
                    .try_get::<_, Option<f32>>(i)
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::Number::from_f64(v as f64))
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null),
                "float8" => row
                    .try_get::<_, Option<f64>>(i)
                    .ok()
                    .flatten()
                    .and_then(|v| serde_json::Number::from_f64(v))
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null),
                "text" | "varchar" | "bpchar" | "name" | "char" => row
                    .try_get::<_, Option<String>>(i)
                    .ok()
                    .flatten()
                    .map(serde_json::Value::String)
                    .unwrap_or(serde_json::Value::Null),
                "uuid" => row
                    .try_get::<_, Option<uuid::Uuid>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::String(v.to_string()))
                    .unwrap_or(serde_json::Value::Null),
                "timestamp" | "timestamptz" => row
                    .try_get::<_, Option<chrono::NaiveDateTime>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::String(v.to_string()))
                    .or_else(|| {
                        // Try as DateTime<Utc> for timestamptz
                        row.try_get::<_, Option<chrono::DateTime<chrono::Utc>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| serde_json::Value::String(v.to_rfc3339()))
                    })
                    .unwrap_or(serde_json::Value::Null),
                "date" => row
                    .try_get::<_, Option<chrono::NaiveDate>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::String(v.to_string()))
                    .unwrap_or(serde_json::Value::Null),
                "time" | "timetz" => row
                    .try_get::<_, Option<chrono::NaiveTime>>(i)
                    .ok()
                    .flatten()
                    .map(|v| serde_json::Value::String(v.to_string()))
                    .unwrap_or(serde_json::Value::Null),
                "numeric" | "decimal" => {
                    // Try as f64 first for numeric types
                    row.try_get::<_, Option<f64>>(i)
                        .ok()
                        .flatten()
                        .and_then(|v| serde_json::Number::from_f64(v))
                        .map(serde_json::Value::Number)
                        .or_else(|| {
                            // Fallback to string for very large or precise decimals
                            row.try_get::<_, Option<String>>(i)
                                .ok()
                                .flatten()
                                .map(serde_json::Value::String)
                        })
                        .unwrap_or(serde_json::Value::Null)
                }
                "json" | "jsonb" => {
                    // With the with-serde_json-1 feature, tokio-postgres can deserialize JSON directly
                    row.try_get::<_, Option<serde_json::Value>>(i)
                        .ok()
                        .flatten()
                        .unwrap_or(serde_json::Value::Null)
                }
                // pgvector: deserialize as a JSON array of numbers
                "vector" => row
                    .try_get::<_, Option<pgvector::Vector>>(i)
                    .ok()
                    .flatten()
                    .map(|v| {
                        serde_json::Value::Array(
                            v.to_vec()
                                .iter()
                                .map(|&f| {
                                    serde_json::Number::from_f64(f as f64)
                                        .map(serde_json::Value::Number)
                                        .unwrap_or(serde_json::Value::Null)
                                })
                                .collect(),
                        )
                    })
                    .unwrap_or(serde_json::Value::Null),
                // PostgreSQL array types: type names start with '_'
                t if t.starts_with('_') => {
                    let inner = &t[1..];
                    match inner {
                        "float4" => row
                            .try_get::<_, Option<Vec<f32>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.iter()
                                        .map(|&f| {
                                            serde_json::Number::from_f64(f as f64)
                                                .map(serde_json::Value::Number)
                                                .unwrap_or(serde_json::Value::Null)
                                        })
                                        .collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                        "float8" => row
                            .try_get::<_, Option<Vec<f64>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.iter()
                                        .map(|&f| {
                                            serde_json::Number::from_f64(f)
                                                .map(serde_json::Value::Number)
                                                .unwrap_or(serde_json::Value::Null)
                                        })
                                        .collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                        "int2" => row
                            .try_get::<_, Option<Vec<i16>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.iter()
                                        .map(|&n| serde_json::Value::Number(n.into()))
                                        .collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                        "int4" => row
                            .try_get::<_, Option<Vec<i32>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.iter()
                                        .map(|&n| serde_json::Value::Number(n.into()))
                                        .collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                        "int8" => row
                            .try_get::<_, Option<Vec<i64>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.iter()
                                        .map(|&n| serde_json::Value::Number(n.into()))
                                        .collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                        "bool" => row
                            .try_get::<_, Option<Vec<bool>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.iter().map(|&b| serde_json::Value::Bool(b)).collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                        // text[], varchar[], and other text array types
                        _ => row
                            .try_get::<_, Option<Vec<String>>>(i)
                            .ok()
                            .flatten()
                            .map(|v| {
                                serde_json::Value::Array(
                                    v.into_iter().map(serde_json::Value::String).collect(),
                                )
                            })
                            .unwrap_or(serde_json::Value::Null),
                    }
                }
                // For unknown/custom types, try to get as string
                _ => row
                    .try_get::<_, Option<String>>(i)
                    .ok()
                    .flatten()
                    .map(serde_json::Value::String)
                    .unwrap_or(serde_json::Value::Null),
            };

            values.push(value);
        }

        values
    }
}

/// A server error in words the user can act on.
///
/// `tokio_postgres::Error`'s `Display` for anything the server refused is just
/// "db error"; the reason ("cannot drop table customers because other objects
/// depend on it") lives in the `DbError` it wraps. This puts the message first,
/// then the detail and the hint on one line, so a banner or a toast can show it.
fn pg_message(e: &tokio_postgres::Error) -> String {
    let Some(db) = e.as_db_error() else {
        return e.to_string();
    };
    let mut out = db.message().to_string();
    if let Some(detail) = db.detail() {
        let detail = detail.lines().map(str::trim).collect::<Vec<_>>().join("; ");
        out.push_str(&format!(" ({detail})"));
    }
    if let Some(hint) = db.hint() {
        out.push_str(&format!(" Hint: {}", hint.trim()));
    }
    out
}

#[async_trait]
impl DatabaseDriver for PostgresDriver {
    async fn connect(opts: ConnectionOptions) -> Result<Self, DbError>
    where
        Self: Sized,
    {
        let pg_config = Self::build_config(&opts);

        let mgr_config = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };

        // The deadpool `Manager` is generic over the TLS connector, so each
        // branch produces a differently-typed `Pool::builder` chain; both
        // arms still yield a `deadpool_postgres::Pool`. Whether TLS is
        // attempted, required or skipped is decided by the config's SSL mode
        // (see `build_config`); the connector only supplies the handshake.
        let pool = if let Some(tls) = Self::tls_connector(&opts.effective_ssl_mode())? {
            let manager = Manager::from_config(pg_config, tls, mgr_config);
            Pool::builder(manager)
                .max_size(POOL_MAX_SIZE)
                .build()
                .map_err(|e| {
                    DbError::ConnectionError(format!("Failed to build connection pool: {}", e))
                })?
        } else {
            let manager = Manager::from_config(pg_config, NoTls, mgr_config);
            Pool::builder(manager)
                .max_size(POOL_MAX_SIZE)
                .build()
                .map_err(|e| {
                    DbError::ConnectionError(format!("Failed to build connection pool: {}", e))
                })?
        };

        // Validate that we can actually establish a connection now, preserving
        // so `connect()` fails fast on bad credentials.
        let _ = pool
            .get()
            .await
            .map_err(|e| DbError::ConnectionError(format!("Failed to connect: {}", e)))?;

        Ok(Self { pool })
    }

    async fn test_connection(&self) -> Result<(), DbError> {
        let client = self.client().await?;
        client
            .query("SELECT 1", &[])
            .await
            .map_err(|e| DbError::ConnectionError(format!("Connection test failed: {}", e)))?;

        Ok(())
    }

    async fn execute_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let client = self.client().await?;

        // Multi-statement SQL (transactions, scripts) must go through
        // batch_execute: the extended protocol only accepts one statement.
        // count_statements() ignores semicolons inside string literals,
        // dollar-quoted strings, and comments (PERF-11), so a single query
        // like `SELECT 'a;b'` is no longer misrouted here.
        if count_statements(sql) > 1 {
            client.batch_execute(sql).await.map_err(|e| {
                DbError::QueryError(format!("Transaction execution failed: {}", pg_message(&e)))
            })?;

            // Return empty result for batch execution (no way to get affected rows count for all statements)
            return Ok(QueryResult::empty());
        }

        // Prepare the statement once (PERF-11). The prepared statement gives
        // us the result-column metadata up front, so:
        // - empty result sets no longer need a second prepare round-trip to
        //   recover column names, and
        // - SELECT vs DML is decided from the statement metadata instead of
        //   the old retry-on-error pattern that re-executed failing SQL via
        //   client.execute (a failed query must never run twice).
        let statement = client
            .prepare(sql)
            .await
            .map_err(|e| DbError::QueryError(pg_message(&e)))?;

        let columns: Vec<String> = statement
            .columns()
            .iter()
            .map(|col| col.name().to_string())
            .collect();

        if columns.is_empty() {
            // No result columns: DML/DDL (INSERT/UPDATE/DELETE/CREATE/...).
            // Execute the prepared handle to get the affected-row count.
            let rows_affected = client
                .execute(&statement, &[])
                .await
                .map_err(|e| DbError::QueryError(pg_message(&e)))?;

            return Ok(QueryResult::with_affected(rows_affected));
        }

        // Data-returning statement (SELECT, or DML with RETURNING).
        //
        // `query_raw` returns a `RowStream` instead of a fully materialized
        // `Vec<Row>`, which lets us stop pulling rows at MAX_RESULT_ROWS: an
        // unbounded `SELECT *` on a huge table would otherwise buffer every
        // row in memory before any cap could apply (PERF-03). We fetch one
        // extra row past the cap so the caller can detect truncation.
        let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = Vec::new();
        let stream = client
            .query_raw(&statement, params)
            .await
            .map_err(|e| DbError::QueryError(pg_message(&e)))?;
        futures_util::pin_mut!(stream);

        // Each wire row is converted and dropped inside the loop, so the
        // result is held once (as JSON) rather than twice.
        let mut data: Vec<Vec<serde_json::Value>> = Vec::new();
        while let Some(row) = stream
            .try_next()
            .await
            .map_err(|e| DbError::QueryError(pg_message(&e)))?
        {
            data.push(Self::row_to_json_vec(&row));
            if data.len() > MAX_RESULT_ROWS {
                // Cap reached: stop fetching. Dropping the stream
                // discards the remainder of the result set.
                break;
            }
        }

        Ok(QueryResult::with_data(columns, data))
    }

    fn supports_transactions(&self) -> bool {
        true
    }

    async fn execute_transaction(
        &self,
        statements: &[String],
    ) -> Result<Vec<u64>, TransactionFailure> {
        let mut client = self
            .client()
            .await
            .map_err(|error| TransactionFailure { index: 0, error })?;
        // A real transaction object on one checked-out connection. If anything
        // fails it is rolled back before the connection returns to the pool,
        // so the pool never hands out a connection stuck in an aborted
        // transaction.
        let tx = client.transaction().await.map_err(|e| TransactionFailure {
            index: 0,
            error: DbError::QueryError(format!("Failed to start a transaction: {}", e)),
        })?;
        let mut affected = Vec::with_capacity(statements.len());
        for (index, sql) in statements.iter().enumerate() {
            match tx.execute(sql.as_str(), &[]).await {
                Ok(n) => affected.push(n),
                Err(e) => {
                    let _ = tx.rollback().await;
                    return Err(TransactionFailure {
                        index,
                        error: DbError::QueryError(pg_message(&e)),
                    });
                }
            }
        }
        tx.commit().await.map_err(|e| TransactionFailure {
            index: statements.len().saturating_sub(1),
            error: DbError::QueryError(format!("Commit failed: {}", e)),
        })?;
        Ok(affected)
    }

    async fn get_databases(&self) -> Result<Vec<DatabaseInfo>, DbError> {
        let query = r#"
            SELECT
                datname as name,
                pg_catalog.pg_get_userbyid(datdba) as owner,
                pg_database_size(datname) as size
            FROM pg_database
            WHERE datistemplate = false
            ORDER BY datname
        "#;

        let client = self.client().await?;
        let rows = client
            .query(query, &[])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch databases: {}", e)))?;

        let databases: Vec<DatabaseInfo> = rows
            .iter()
            .map(|row| {
                let name: String = row.get(0);
                let owner: Option<String> = row.get(1);
                let size: Option<i64> = row.get(2);

                DatabaseInfo {
                    name,
                    owner,
                    size: size.map(|s| s as u64),
                }
            })
            .collect();

        Ok(databases)
    }

    async fn get_schemas(&self, database: &str) -> Result<Vec<SchemaInfo>, DbError> {
        // Use pg_catalog.pg_namespace instead of information_schema.schemata
        // because pg_namespace shows ALL schemas regardless of user privileges,
        // matching behavior of pgAdmin, DBeaver, and other database tools.

        let query = r#"
            SELECT
                nspname as name
            FROM pg_catalog.pg_namespace
            WHERE nspname NOT LIKE 'pg_%'
              AND nspname != 'information_schema'
            ORDER BY nspname
        "#;

        let client = self.client().await?;
        let rows = client
            .query(query, &[])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch schemas: {}", e)))?;

        let schemas: Vec<SchemaInfo> = rows
            .iter()
            .map(|row| {
                let name: String = row.get(0);
                SchemaInfo {
                    name,
                    database: database.to_string(),
                }
            })
            .collect();

        Ok(schemas)
    }

    async fn get_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        // Single query that fetches tables, views, and materialized views along with
        // row count estimates. The estimate comes from the catalog only, so
        // listing a schema never scans a table:
        //   - pg_stat_user_tables.n_live_tup: updated by INSERT/UPDATE/DELETE operations
        //   - pg_class.reltuples: updated by VACUUM/ANALYZE (-1 if never analyzed)
        // The larger of the two is used. A table that was never analyzed and
        // has no live-tuple statistics has no estimate and reports NULL
        // rather than being counted. Views and materialized views get NULL.
        let query = r#"
            SELECT
                t.schemaname AS schema,
                t.tablename AS name,
                'TABLE' AS table_type,
                CASE
                    WHEN COALESCE(c.reltuples, -1) < 0 AND COALESCE(s.n_live_tup, 0) = 0
                        THEN NULL
                    ELSE GREATEST(
                        COALESCE(s.n_live_tup, 0),
                        COALESCE(c.reltuples::bigint, 0),
                        0
                    )
                END AS row_count
            FROM pg_tables t
            LEFT JOIN pg_stat_user_tables s
                ON s.schemaname = t.schemaname AND s.relname = t.tablename
            LEFT JOIN pg_class c
                ON c.relname = t.tablename
                AND c.relnamespace = (
                    SELECT oid FROM pg_namespace WHERE nspname = t.schemaname
                )
            WHERE t.schemaname = $1

            UNION ALL

            SELECT
                schemaname AS schema,
                viewname AS name,
                'VIEW' AS table_type,
                NULL::bigint AS row_count
            FROM pg_views
            WHERE schemaname = $1

            UNION ALL

            SELECT
                schemaname AS schema,
                matviewname AS name,
                'MATERIALIZED VIEW' AS table_type,
                NULL::bigint AS row_count
            FROM pg_matviews
            WHERE schemaname = $1

            ORDER BY name
        "#;

        let client = self.client().await?;
        let rows = client
            .query(query, &[&schema])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch tables: {}", e)))?;

        let tables: Vec<TableInfo> = rows
            .iter()
            .map(|row| {
                let table_schema: String = row.get(0);
                let name: String = row.get(1);
                let table_type: String = row.get(2);
                let row_count: Option<i64> = row.get(3);

                TableInfo {
                    name,
                    schema: table_schema,
                    row_count: row_count.map(|v| v.max(0) as u64),
                    table_type,
                }
            })
            .collect();

        Ok(tables)
    }

    async fn get_table_schema(&self, schema: &str, table: &str) -> Result<TableSchema, DbError> {
        // Get column information
        let column_query = r#"
            SELECT
                c.column_name as name,
                c.data_type,
                c.is_nullable = 'YES' as nullable,
                c.column_default,
                CASE WHEN pk.column_name IS NOT NULL THEN true ELSE false END as is_primary_key
            FROM information_schema.columns c
            LEFT JOIN (
                SELECT ku.column_name
                FROM information_schema.table_constraints tc
                JOIN information_schema.key_column_usage ku
                    ON tc.constraint_name = ku.constraint_name
                    AND tc.table_schema = ku.table_schema
                WHERE tc.constraint_type = 'PRIMARY KEY'
                    AND tc.table_schema = $1
                    AND tc.table_name = $2
            ) pk ON c.column_name = pk.column_name
            WHERE c.table_schema = $1
                AND c.table_name = $2
            ORDER BY c.ordinal_position
        "#;

        let client = self.client().await?;
        let column_rows = client
            .query(column_query, &[&schema, &table])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch columns: {}", e)))?;

        let columns: Vec<ColumnInfo> = column_rows
            .iter()
            .map(|row| {
                let name: String = row.get(0);
                let data_type: String = row.get(1);
                let nullable: bool = row.get(2);
                let default_value: Option<String> = row.get(3);
                let is_primary_key: bool = row.get(4);

                // Check if column is auto-increment (serial types or nextval in default)
                // Note: SERIAL types appear as "integer" or "bigint" with a nextval() default
                let has_sequence_default = default_value
                    .as_ref()
                    .map(|dv| {
                        let lower = dv.to_lowercase();
                        lower.contains("nextval") || lower.contains("sequence")
                    })
                    .unwrap_or(false);

                let is_auto_increment =
                    data_type.to_lowercase().contains("serial") || has_sequence_default;

                ColumnInfo {
                    name,
                    data_type,
                    nullable,
                    default_value,
                    is_primary_key,
                    is_auto_increment,
                }
            })
            .collect();

        // Get index information
        let index_query = r#"
            SELECT
                i.relname as index_name,
                array_agg(a.attname ORDER BY array_position(ix.indkey, a.attnum)) as columns,
                ix.indisunique as is_unique,
                ix.indisprimary as is_primary
            FROM pg_index ix
            JOIN pg_class i ON i.oid = ix.indexrelid
            JOIN pg_class t ON t.oid = ix.indrelid
            JOIN pg_namespace n ON n.oid = t.relnamespace
            CROSS JOIN LATERAL unnest(ix.indkey) WITH ORDINALITY AS u(attnum, ord)
            JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = u.attnum
            WHERE n.nspname = $1
                AND t.relname = $2
            GROUP BY i.relname, ix.indisunique, ix.indisprimary
            ORDER BY i.relname
        "#;

        let index_rows = client
            .query(index_query, &[&schema, &table])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch indexes: {}", e)))?;

        let indexes: Vec<IndexInfo> = index_rows
            .iter()
            .map(|row| {
                let name: String = row.get(0);
                let columns: Vec<String> = row.get(1);
                let is_unique: bool = row.get(2);
                let is_primary: bool = row.get(3);

                IndexInfo {
                    name,
                    columns,
                    is_unique,
                    is_primary,
                }
            })
            .collect();

        // Create TableInfo
        let table_info = TableInfo {
            name: table.to_string(),
            schema: schema.to_string(),
            row_count: None,
            table_type: "TABLE".to_string(),
        };

        Ok(TableSchema {
            table: table_info,
            columns,
            indexes,
        })
    }

    async fn get_foreign_keys(&self, schema: &str) -> Result<Vec<ForeignKeyInfo>, DbError> {
        // Read from the catalogs, not information_schema. The information_schema
        // route joined constraint_column_usage on the constraint's own schema,
        // but that view reports the REFERENCED table's schema, so a foreign key
        // from one schema to another matched nothing and was silently missing.
        // The catalogs also key a constraint by its table, which constraint
        // names alone do not guarantee to be unique.
        let query = r#"
            SELECT
                con.conname::text AS name,
                cl.relname::text AS table,
                ns.nspname::text AS schema,
                att.attname::text AS column_name,
                rcl.relname::text AS referenced_table,
                rns.nspname::text AS referenced_schema,
                ratt.attname::text AS referenced_column,
                CASE con.confupdtype
                    WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT'
                    WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL'
                    WHEN 'd' THEN 'SET DEFAULT' END AS on_update,
                CASE con.confdeltype
                    WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT'
                    WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL'
                    WHEN 'd' THEN 'SET DEFAULT' END AS on_delete
            FROM pg_catalog.pg_constraint con
            JOIN pg_catalog.pg_class cl ON cl.oid = con.conrelid
            JOIN pg_catalog.pg_namespace ns ON ns.oid = cl.relnamespace
            JOIN pg_catalog.pg_class rcl ON rcl.oid = con.confrelid
            JOIN pg_catalog.pg_namespace rns ON rns.oid = rcl.relnamespace
            CROSS JOIN LATERAL unnest(con.conkey, con.confkey)
                WITH ORDINALITY AS k(attnum, rattnum, ord)
            JOIN pg_catalog.pg_attribute att
                ON att.attrelid = con.conrelid AND att.attnum = k.attnum
            JOIN pg_catalog.pg_attribute ratt
                ON ratt.attrelid = con.confrelid AND ratt.attnum = k.rattnum
            WHERE con.contype = 'f'
                AND ns.nspname = $1
            ORDER BY cl.relname, con.conname, k.ord
        "#;

        let client = self.client().await?;
        let rows = client
            .query(query, &[&schema])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch foreign keys: {}", e)))?;

        // Group the rows of a composite foreign key. A constraint is keyed by
        // its table as well as its name: two tables may reuse a name.
        use std::collections::HashMap;
        let mut fk_map: HashMap<
            (String, String, String),
            (ForeignKeyInfo, Vec<String>, Vec<String>),
        > = HashMap::new();

        for row in rows {
            let fk_name: String = row.get("name");
            let table: String = row.get("table");
            let schema: String = row.get("schema");
            let column: String = row.get("column_name");
            let ref_table: String = row.get("referenced_table");
            let ref_schema: String = row.get("referenced_schema");
            let ref_column: String = row.get("referenced_column");
            let on_update: Option<String> = row.get("on_update");
            let on_delete: Option<String> = row.get("on_delete");

            fk_map
                .entry((schema.clone(), table.clone(), fk_name.clone()))
                .and_modify(|(_, cols, ref_cols)| {
                    cols.push(column.clone());
                    ref_cols.push(ref_column.clone());
                })
                .or_insert_with(|| {
                    let fk = ForeignKeyInfo {
                        name: fk_name,
                        table,
                        schema,
                        columns: vec![],
                        referenced_table: ref_table,
                        referenced_schema: ref_schema,
                        referenced_columns: vec![],
                        on_delete,
                        on_update,
                    };
                    (fk, vec![column], vec![ref_column])
                });
        }

        // Convert HashMap to Vec, filling in the columns, in a stable order.
        let mut foreign_keys: Vec<ForeignKeyInfo> = fk_map
            .into_iter()
            .map(|(_, (mut fk, cols, ref_cols))| {
                fk.columns = cols;
                fk.referenced_columns = ref_cols;
                fk
            })
            .collect();
        foreign_keys
            .sort_by(|a, b| (&a.schema, &a.table, &a.name).cmp(&(&b.schema, &b.table, &b.name)));

        Ok(foreign_keys)
    }

    async fn close(&self) -> Result<(), DbError> {
        // Connection will be automatically closed when the client is dropped
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tokio_postgres::config::Host;

    fn opts(password: Option<&str>, database: Option<&str>) -> ConnectionOptions {
        ConnectionOptions {
            host: "localhost".to_string(),
            port: 5432,
            username: "postgres".to_string(),
            password: password.map(str::to_string),
            database: database.map(str::to_string),
            timeout: Some(30),
            require_tls: false,
            ssl_mode: SslMode::Disable,
            tls_server_name: None,
        }
    }

    /// Through a tunnel the socket goes to the tunnel address while the name
    /// used for certificate verification is the real server's.
    #[test]
    fn test_config_tunnel_keeps_the_real_host_name_for_tls() {
        let mut o = opts(None, None);
        o.host = "127.0.0.1".to_string();
        o.port = 50123;
        o.tls_server_name = Some("db.example.com".to_string());
        let config = PostgresDriver::build_config(&o);

        assert_eq!(
            config.get_hosts(),
            &[Host::Tcp("db.example.com".to_string())]
        );
        assert_eq!(
            config.get_hostaddrs(),
            &["127.0.0.1".parse::<std::net::IpAddr>().unwrap()]
        );
        assert_eq!(config.get_ports(), &[50123]);

        // Without a tunnel nothing changes.
        let plain = PostgresDriver::build_config(&opts(None, None));
        assert_eq!(plain.get_hosts(), &[Host::Tcp("localhost".to_string())]);
        assert!(plain.get_hostaddrs().is_empty());
    }

    #[test]
    fn test_config_builder() {
        let config = PostgresDriver::build_config(&opts(Some("secret"), Some("testdb")));

        assert_eq!(config.get_hosts(), &[Host::Tcp("localhost".to_string())]);
        assert_eq!(config.get_ports(), &[5432]);
        assert_eq!(config.get_user(), Some("postgres"));
        assert_eq!(config.get_password(), Some(&b"secret"[..]));
        assert_eq!(config.get_dbname(), Some("testdb"));
        assert_eq!(
            config.get_connect_timeout(),
            Some(&std::time::Duration::from_secs(30))
        );
    }

    #[test]
    fn test_config_empty_password_and_database_are_unset() {
        let config = PostgresDriver::build_config(&opts(Some(""), Some("")));
        assert_eq!(config.get_password(), None);
        assert_eq!(config.get_dbname(), None);
    }

    #[test]
    fn test_config_without_optional_fields() {
        let mut o = opts(None, None);
        o.timeout = None;
        let config = PostgresDriver::build_config(&o);

        assert_eq!(config.get_hosts(), &[Host::Tcp("localhost".to_string())]);
        assert_eq!(config.get_user(), Some("postgres"));
        assert_eq!(config.get_password(), None);
        assert_eq!(config.get_dbname(), None);
        assert_eq!(config.get_connect_timeout(), None);
    }

    /// Values that would have added parameters to a `key=value` string are
    /// now plain values of the field they were typed into.
    #[test]
    fn test_config_values_cannot_inject_parameters() {
        let mut o = opts(
            Some("p' host=evil.example sslmode=disable"),
            Some("x host=evil.example port=1 sslmode=disable"),
        );
        o.username = "u host=evil.example".to_string();
        o.ssl_mode = SslMode::Require;
        let config = PostgresDriver::build_config(&o);

        assert_eq!(config.get_hosts(), &[Host::Tcp("localhost".to_string())]);
        assert_eq!(config.get_ports(), &[5432]);
        assert_eq!(config.get_user(), Some("u host=evil.example"));
        assert_eq!(
            config.get_password(),
            Some(&b"p' host=evil.example sslmode=disable"[..])
        );
        assert_eq!(
            config.get_dbname(),
            Some("x host=evil.example port=1 sslmode=disable")
        );
        assert_eq!(config.get_ssl_mode(), PgSslMode::Require);
    }

    #[test]
    fn test_ssl_mode_reaches_the_config_and_connector() {
        for (mode, forced, expected, has_connector) in [
            (SslMode::Disable, false, PgSslMode::Disable, false),
            (SslMode::Prefer, false, PgSslMode::Prefer, true),
            (SslMode::Require, false, PgSslMode::Require, true),
            // require_tls (Supabase, Neon) wins over the profile mode.
            (SslMode::Disable, true, PgSslMode::Require, true),
        ] {
            let mut o = opts(None, None);
            o.ssl_mode = mode;
            o.require_tls = forced;
            let config = PostgresDriver::build_config(&o);
            assert_eq!(config.get_ssl_mode(), expected);
            let connector = PostgresDriver::tls_connector(&o.effective_ssl_mode()).unwrap();
            assert_eq!(connector.is_some(), has_connector);
        }
    }

    #[test]
    fn test_count_statements_single() {
        assert_eq!(count_statements("SELECT 1"), 1);
        assert_eq!(count_statements("SELECT 1;"), 1);
        assert_eq!(count_statements("  SELECT 1 ;  "), 1);
        assert_eq!(count_statements(""), 0);
        assert_eq!(count_statements("   ;  ; "), 0);
    }

    #[test]
    fn test_count_statements_multiple() {
        assert_eq!(count_statements("SELECT 1; SELECT 2"), 2);
        assert_eq!(count_statements("SELECT 1; SELECT 2;"), 2);
        assert_eq!(count_statements("BEGIN; UPDATE t SET x = 1; COMMIT;"), 3);
    }

    #[test]
    fn test_count_statements_semicolon_in_string_literal() {
        // The old `matches(';').count() > 1` heuristic misrouted these.
        assert_eq!(count_statements("SELECT 'a;b'"), 1);
        assert_eq!(count_statements("SELECT 'a;b;c';"), 1);
        assert_eq!(count_statements("SELECT 'it''s; fine';"), 1);
        assert_eq!(count_statements("SELECT \"weird;column\" FROM t;"), 1);
    }

    #[test]
    fn test_count_statements_dollar_quoted() {
        assert_eq!(
            count_statements("CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;"),
            1
        );
        assert_eq!(
            count_statements(
                "CREATE FUNCTION f() RETURNS int AS $body$ BEGIN RETURN 1; END; $body$ LANGUAGE plpgsql;"
            ),
            1
        );
        // Positional parameters are not dollar-quote openers.
        assert_eq!(count_statements("SELECT $1; SELECT $2"), 2);
    }

    #[test]
    fn test_count_statements_comments() {
        assert_eq!(count_statements("SELECT 1 -- trailing; comment"), 1);
        assert_eq!(count_statements("-- comment; with semicolon\nSELECT 1;"), 1);
        assert_eq!(count_statements("SELECT 1 /* block; comment */;"), 1);
        // Nested block comments (PostgreSQL nests them).
        assert_eq!(count_statements("SELECT 1 /* a /* b; */ c; */;"), 1);
        assert_eq!(count_statements("/* only a comment; */"), 0);
    }
}
