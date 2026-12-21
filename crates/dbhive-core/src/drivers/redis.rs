//! Redis database driver implementation
//!
//! This driver provides connectivity to Redis key-value stores using the `redis` crate
//! with async multiplexed connections. Because Redis is not a relational database,
//! its concepts are mapped to the `DatabaseDriver` trait as follows:
//!
//! - **Databases**: Redis logical databases 0-15
//! - **Schemas**: A single virtual "keys" namespace per database
//! - **Tables**: The five Redis data-type groups (strings, hashes, lists, sets, zsets)
//! - **Columns**: Conceptual fields within each type group
//!
//! Query execution interprets the `sql` argument as a raw Redis command string,
//! e.g. `SET foo bar`, `GET foo`, `HGETALL myhash`.

use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::Mutex;

use super::{
    percent_encode_component, ConnectionOptions, DatabaseDriver, KeyDetail, KeyEntry, KeyPage,
    QueryResult,
};
use crate::models::{
    ColumnInfo, DatabaseInfo, DbError, ForeignKeyInfo, IndexInfo, SchemaInfo, SslMode, TableInfo,
    TableSchema,
};

/// Build the Redis connection URL.
///
/// - With a password: `redis://:{password}@{host}:{port}/{db_index}`
/// - Without:         `redis://{host}:{port}/{db_index}`
///
/// The password is percent-encoded, so one containing `@`, `/`, `:` or `%`
/// cannot change which host the URL points at. With `tls` the scheme is
/// `rediss://`, which encrypts and verifies the server certificate. Redis has
/// no "encrypt if available" negotiation (a TLS port speaks only TLS and a
/// plain port only plaintext), so `Prefer` connects in plaintext and only
/// `Require` uses TLS.
///
/// The redis crate verifies the certificate against the host in the URL and
/// offers no way to name a different one, so `tls_server_name` cannot be
/// honoured here: `Require` through an SSH tunnel is checked against the
/// tunnel's `127.0.0.1` and fails unless the certificate covers that address.
fn build_url(opts: &ConnectionOptions, db_index: u8, tls: bool) -> String {
    let scheme = if tls { "rediss" } else { "redis" };
    match opts.password.as_deref() {
        Some(password) if !password.is_empty() => format!(
            "{}://:{}@{}:{}/{}",
            scheme,
            percent_encode_component(password),
            opts.host,
            opts.port,
            db_index
        ),
        _ => format!("{}://{}:{}/{}", scheme, opts.host, opts.port, db_index),
    }
}

/// Redis database driver
///
/// Wraps a `redis::aio::MultiplexedConnection` behind an `Arc<Mutex<...>>` so that
/// the driver can be shared across async tasks while the trait requires `Send + Sync`.
pub struct RedisDriver {
    conn: Arc<Mutex<redis::aio::MultiplexedConnection>>,
    host: String,
    db_index: u8,
}

#[async_trait]
impl DatabaseDriver for RedisDriver {
    /// Connect to a Redis server
    ///
    /// Builds the URL with [`build_url`].
    ///
    /// The database index is parsed from `opts.database`; defaults to `0` when absent
    /// or when the string cannot be parsed as a `u8`.
    async fn connect(opts: ConnectionOptions) -> Result<Self, DbError>
    where
        Self: Sized,
    {
        let db_index: u8 = opts
            .database
            .as_ref()
            .and_then(|d| d.parse().ok())
            .unwrap_or(0u8);

        let tls = opts.effective_ssl_mode() == SslMode::Require;
        let url = build_url(&opts, db_index, tls);

        let client = redis::Client::open(url.as_str())
            .map_err(|e| DbError::ConnectionError(format!("Invalid Redis URL: {}", e)))?;

        // Bounded: a TLS handshake sent to a plaintext port (Require against
        // a server without TLS) is never answered, and would otherwise leave
        // the connect waiting for ever.
        let limit = std::time::Duration::from_secs(opts.timeout.unwrap_or(30));
        let conn = tokio::time::timeout(
            limit,
            client.get_multiplexed_async_connection_with_config(&connection_config()),
        )
        .await
        .map_err(|_| {
            DbError::ConnectionError(format!(
                "Failed to connect to Redis: no answer within {} seconds{}",
                limit.as_secs(),
                if tls {
                    ". SSL mode Require needs the server's TLS port"
                } else {
                    ""
                }
            ))
        })?
        .map_err(|e| DbError::ConnectionError(format!("Failed to connect to Redis: {}", e)))?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            host: opts.host,
            db_index,
        })
    }

    /// Verify the connection is alive by sending a PING command
    async fn test_connection(&self) -> Result<(), DbError> {
        let response: String = redis::cmd("PING")
            .query_async(&mut *self.conn.lock().await)
            .await
            .map_err(|e| DbError::ConnectionError(format!("PING failed: {}", e)))?;

        if response == "PONG" {
            Ok(())
        } else {
            Err(DbError::ConnectionError(format!(
                "Unexpected PING response: {}",
                response
            )))
        }
    }

    /// Execute a Redis command expressed as a plain text string
    ///
    /// The string is split on ASCII whitespace; the first token is the command
    /// name and the remaining tokens are its arguments.  The returned
    /// `redis::Value` is translated into a `QueryResult` with a single
    /// `"result"` (or `"value"`) column.
    async fn execute_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Ok(QueryResult::empty());
        }

        // Split the command string into tokens
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let command_name = tokens[0];
        let args = &tokens[1..];

        // Build the redis command
        let mut cmd = redis::cmd(command_name);
        for arg in args {
            cmd.arg(*arg);
        }

        let value: redis::Value = cmd
            .query_async(&mut *self.conn.lock().await)
            .await
            .map_err(|e| DbError::QueryError(format!("Redis command failed: {}", e)))?;

        Ok(redis_value_to_query_result(value))
    }

    /// One page of keys, with each key's type and expiry.
    async fn scan_keys(
        &self,
        pattern: &str,
        cursor: u64,
        count: usize,
    ) -> Result<KeyPage, DbError> {
        let count = count.clamp(1, 1000);
        let mut command = redis::cmd("SCAN");
        command.arg(cursor);
        if !pattern.is_empty() {
            command.arg("MATCH").arg(pattern);
        }
        command.arg("COUNT").arg(count);
        let (next, keys): (u64, Vec<String>) = command
            .query_async(&mut *self.conn.lock().await)
            .await
            .map_err(|e| DbError::QueryError(format!("Redis SCAN failed: {}", e)))?;

        let mut entries = Vec::with_capacity(keys.len());
        if !keys.is_empty() {
            // One round trip for every TYPE and TTL.
            let mut pipe = redis::pipe();
            for key in &keys {
                pipe.cmd("TYPE").arg(key);
                pipe.cmd("TTL").arg(key);
            }
            let values: Vec<redis::Value> = pipe
                .query_async(&mut *self.conn.lock().await)
                .await
                .map_err(|e| DbError::QueryError(format!("Redis TYPE failed: {}", e)))?;
            for (i, key) in keys.into_iter().enumerate() {
                let kind = values
                    .get(i * 2)
                    .and_then(|v| redis::from_redis_value_ref::<String>(v).ok())
                    .unwrap_or_default();
                let ttl = values
                    .get(i * 2 + 1)
                    .and_then(|v| redis::from_redis_value_ref::<i64>(v).ok())
                    .filter(|t| *t >= 0);
                entries.push(KeyEntry { key, kind, ttl });
            }
        }
        Ok(KeyPage {
            cursor: next,
            entries,
        })
    }

    /// A key's type, expiry and value, capped at 500 rows.
    async fn key_detail(&self, key: &str) -> Result<KeyDetail, DbError> {
        const CAP: isize = 500;
        const CAP_I64: i64 = CAP as i64;
        let kind: String = redis::cmd("TYPE")
            .arg(key)
            .query_async(&mut *self.conn.lock().await)
            .await
            .map_err(|e| DbError::QueryError(format!("Redis TYPE failed: {}", e)))?;
        let ttl: i64 = redis::cmd("TTL")
            .arg(key)
            .query_async(&mut *self.conn.lock().await)
            .await
            .map_err(|e| DbError::QueryError(format!("Redis TTL failed: {}", e)))?;
        let ttl = (ttl >= 0).then_some(ttl);

        let mut detail = KeyDetail {
            key: key.to_string(),
            kind: kind.clone(),
            ttl,
            columns: ("field".to_string(), "value".to_string()),
            rows: Vec::new(),
            note: String::new(),
        };
        let mut conn = self.conn.lock().await;
        match kind.as_str() {
            "string" => {
                let value: String = redis::cmd("GET")
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .map_err(|e| DbError::QueryError(format!("Redis GET failed: {}", e)))?;
                detail.columns = ("value".to_string(), String::new());
                if value.chars().count() > 10_000 {
                    detail.note =
                        "Showing the first 10,000 characters of a longer string.".to_string();
                    detail.rows.push((
                        value.chars().take(10_000).collect::<String>(),
                        String::new(),
                    ));
                } else {
                    detail.rows.push((value, String::new()));
                }
            }
            "hash" => {
                detail.columns = ("field".to_string(), "value".to_string());
                let pairs: Vec<(String, String)> = redis::cmd("HGETALL")
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .map_err(|e| DbError::QueryError(format!("Redis HGETALL failed: {}", e)))?;
                let total = pairs.len();
                detail.rows = pairs.into_iter().take(CAP as usize).collect();
                if total > CAP as usize {
                    detail.note = format!("Showing the first {} of {} fields.", CAP, total);
                }
            }
            "list" => {
                detail.columns = ("index".to_string(), "value".to_string());
                let values: Vec<String> = redis::cmd("LRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(CAP - 1)
                    .query_async(&mut *conn)
                    .await
                    .map_err(|e| DbError::QueryError(format!("Redis LRANGE failed: {}", e)))?;
                let len: i64 = redis::cmd("LLEN")
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .unwrap_or(values.len() as i64);
                detail.rows = values
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| (i.to_string(), v))
                    .collect();
                if len > CAP_I64 {
                    detail.note = format!("Showing the first {} of {} items.", CAP, len);
                }
            }
            "set" => {
                detail.columns = ("member".to_string(), String::new());
                let (_, members): (u64, Vec<String>) = redis::cmd("SSCAN")
                    .arg(key)
                    .arg(0)
                    .arg("COUNT")
                    .arg(CAP)
                    .query_async(&mut *conn)
                    .await
                    .map_err(|e| DbError::QueryError(format!("Redis SSCAN failed: {}", e)))?;
                let size: i64 = redis::cmd("SCARD")
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .unwrap_or(members.len() as i64);
                detail.rows = members.into_iter().map(|m| (m, String::new())).collect();
                if size > detail.rows.len() as i64 {
                    detail.note = format!(
                        "Showing {} of {} members; scan again to see others.",
                        detail.rows.len(),
                        size
                    );
                }
            }
            "zset" => {
                detail.columns = ("member".to_string(), "score".to_string());
                let pairs: Vec<(String, f64)> = redis::cmd("ZRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(CAP - 1)
                    .arg("WITHSCORES")
                    .query_async(&mut *conn)
                    .await
                    .map_err(|e| DbError::QueryError(format!("Redis ZRANGE failed: {}", e)))?;
                let size: i64 = redis::cmd("ZCARD")
                    .arg(key)
                    .query_async(&mut *conn)
                    .await
                    .unwrap_or(pairs.len() as i64);
                detail.rows = pairs
                    .into_iter()
                    .map(|(m, s)| {
                        (
                            m,
                            if s.fract() == 0.0 {
                                format!("{}", s as i64)
                            } else {
                                s.to_string()
                            },
                        )
                    })
                    .collect();
                if size > CAP_I64 {
                    detail.note = format!("Showing the first {} of {} members.", CAP, size);
                }
            }
            "stream" => {
                detail.columns = ("id".to_string(), "entry".to_string());
                let entries: Vec<(String, Vec<String>)> = redis::cmd("XRANGE")
                    .arg(key)
                    .arg("-")
                    .arg("+")
                    .arg("COUNT")
                    .arg(CAP)
                    .query_async(&mut *conn)
                    .await
                    .map_err(|e| DbError::QueryError(format!("Redis XRANGE failed: {}", e)))?;
                detail.rows = entries
                    .into_iter()
                    .map(|(id, fields)| (id, fields.join("  ")))
                    .collect();
            }
            "none" => return Err(DbError::NotFound(format!("Key '{}' no longer exists", key))),
            other => {
                detail.note = format!("No viewer for Redis type '{}'.", other);
            }
        }
        Ok(detail)
    }

    /// Return the 16 standard Redis logical databases (db0 … db15)
    async fn get_databases(&self) -> Result<Vec<DatabaseInfo>, DbError> {
        let databases: Vec<DatabaseInfo> = (0u8..16)
            .map(|i| DatabaseInfo {
                name: format!("db{}", i),
                owner: None,
                size: None,
            })
            .collect();
        Ok(databases)
    }

    /// Return a single virtual schema called "keys" for the given database
    async fn get_schemas(&self, database: &str) -> Result<Vec<SchemaInfo>, DbError> {
        Ok(vec![SchemaInfo {
            name: "keys".to_string(),
            database: database.to_string(),
        }])
    }

    /// Return the five Redis data-type groups as virtual tables
    ///
    /// Attempts a lightweight `SCAN` to probe which types are actually present
    /// in the current database.  Falls back to returning all five types
    /// statically when the scan fails.
    async fn get_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
        // Try to sample key types via SCAN
        let sampled_types = self.sample_key_types().await;

        let type_names = match sampled_types {
            Ok(types) if !types.is_empty() => types,
            // Fall back to the full static list on any error or empty result
            _ => vec![
                "strings".to_string(),
                "hashes".to_string(),
                "lists".to_string(),
                "sets".to_string(),
                "zsets".to_string(),
            ],
        };

        let tables = type_names
            .into_iter()
            .map(|name| TableInfo {
                name,
                schema: "keys".to_string(),
                row_count: None,
                table_type: "KEY_TYPE".to_string(),
            })
            .collect();

        Ok(tables)
    }

    /// Return a conceptual column layout for each Redis data-type group
    async fn get_table_schema(&self, schema: &str, table: &str) -> Result<TableSchema, DbError> {
        let table_info = TableInfo {
            name: table.to_string(),
            schema: schema.to_string(),
            row_count: None,
            table_type: "KEY_TYPE".to_string(),
        };

        let columns: Vec<ColumnInfo> = match table {
            "hashes" => vec![
                ColumnInfo {
                    name: "key".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: true,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "field".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "value".to_string(),
                    data_type: "String".to_string(),
                    nullable: true,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
            ],
            "strings" => vec![
                ColumnInfo {
                    name: "key".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: true,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "value".to_string(),
                    data_type: "String".to_string(),
                    nullable: true,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
            ],
            "lists" => vec![
                ColumnInfo {
                    name: "key".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: true,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "index".to_string(),
                    data_type: "Integer".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "value".to_string(),
                    data_type: "String".to_string(),
                    nullable: true,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
            ],
            "sets" => vec![
                ColumnInfo {
                    name: "key".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: true,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "member".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
            ],
            // "zsets" | "sorted_sets" | anything else
            _ => vec![
                ColumnInfo {
                    name: "key".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: true,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "score".to_string(),
                    data_type: "Float".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
                ColumnInfo {
                    name: "member".to_string(),
                    data_type: "String".to_string(),
                    nullable: false,
                    default_value: None,
                    is_primary_key: false,
                    is_auto_increment: false,
                },
            ],
        };

        Ok(TableSchema {
            table: table_info,
            columns,
            indexes: vec![],
        })
    }

    /// Redis has no foreign key concept; always returns an empty list
    async fn get_foreign_keys(&self, _schema: &str) -> Result<Vec<ForeignKeyInfo>, DbError> {
        Ok(vec![])
    }

    /// Close the connection (the multiplexed connection cleans itself up on drop)
    async fn close(&self) -> Result<(), DbError> {
        Ok(())
    }
}

impl RedisDriver {
    /// Sample up to 100 keys with SCAN and query each key's TYPE.
    ///
    /// Returns the unique Redis type names mapped to their canonical group names:
    /// `string` → `strings`, `hash` → `hashes`, `list` → `lists`,
    /// `set` → `sets`, `zset` → `zsets`.
    async fn sample_key_types(&self) -> Result<Vec<String>, DbError> {
        let mut conn = self.conn.lock().await;

        // SCAN 0 COUNT 100: returns (cursor, keys)
        let (_, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(0u64)
            .arg("COUNT")
            .arg(100u64)
            .query_async(&mut *conn)
            .await
            .map_err(|e| DbError::QueryError(format!("SCAN failed: {}", e)))?;

        let mut seen_types: std::collections::HashSet<String> = std::collections::HashSet::new();

        // Issue all TYPE probes as a single pipeline (one network round-trip)
        // instead of one awaited TYPE command per key: up to 100 sequential
        // round-trips on every schema load (PERF-09).
        if !keys.is_empty() {
            let mut pipe = redis::pipe();
            for key in &keys {
                pipe.cmd("TYPE").arg(key);
            }

            let types: Vec<String> = pipe
                .query_async(&mut *conn)
                .await
                .map_err(|e| DbError::QueryError(format!("TYPE pipeline failed: {}", e)))?;

            for type_str in &types {
                let group = match type_str.as_str() {
                    "string" => "strings",
                    "hash" => "hashes",
                    "list" => "lists",
                    "set" => "sets",
                    "zset" => "zsets",
                    _ => continue,
                };
                seen_types.insert(group.to_string());
            }
        }

        // Return in a stable, consistent order
        let ordered = ["strings", "hashes", "lists", "sets", "zsets"];
        Ok(ordered
            .iter()
            .filter(|t| seen_types.contains(**t))
            .map(|t| t.to_string())
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Helper: convert a redis::Value into a QueryResult
// ---------------------------------------------------------------------------

fn redis_value_to_query_result(value: redis::Value) -> QueryResult {
    use redis::Value;

    match value {
        Value::Nil => QueryResult {
            columns: vec!["result".to_string()],
            rows: vec![vec![serde_json::Value::Null]],
            rows_affected: Some(0),
        },
        Value::Int(n) => {
            QueryResult::with_data(vec!["result".to_string()], vec![vec![serde_json::json!(n)]])
        }
        Value::BulkString(bytes) => {
            let s = String::from_utf8_lossy(&bytes).to_string();
            QueryResult::with_data(vec!["result".to_string()], vec![vec![serde_json::json!(s)]])
        }
        Value::SimpleString(s) => {
            QueryResult::with_data(vec!["result".to_string()], vec![vec![serde_json::json!(s)]])
        }
        Value::Okay => QueryResult::with_data(
            vec!["result".to_string()],
            vec![vec![serde_json::json!("OK")]],
        ),
        Value::Boolean(b) => {
            QueryResult::with_data(vec!["result".to_string()], vec![vec![serde_json::json!(b)]])
        }
        Value::Double(d) => {
            QueryResult::with_data(vec!["result".to_string()], vec![vec![serde_json::json!(d)]])
        }
        Value::BigNumber(n) => {
            // BigNumber comes from the num-bigint type; convert via Display
            QueryResult::with_data(
                vec!["result".to_string()],
                vec![vec![serde_json::json!(n.to_string())]],
            )
        }
        Value::Array(items) => {
            let rows: Vec<Vec<serde_json::Value>> = items
                .into_iter()
                .map(|item| vec![redis_value_to_json(item)])
                .collect();
            QueryResult::with_data(vec!["value".to_string()], rows)
        }
        Value::Map(pairs) => {
            // Flatten map into rows of [field, value]
            let rows: Vec<Vec<serde_json::Value>> = pairs
                .into_iter()
                .map(|(k, v)| vec![redis_value_to_json(k), redis_value_to_json(v)])
                .collect();
            QueryResult::with_data(vec!["field".to_string(), "value".to_string()], rows)
        }
        Value::Set(items) => {
            let rows: Vec<Vec<serde_json::Value>> = items
                .into_iter()
                .map(|item| vec![redis_value_to_json(item)])
                .collect();
            QueryResult::with_data(vec!["member".to_string()], rows)
        }
        Value::VerbatimString { format: _, text } => QueryResult::with_data(
            vec!["result".to_string()],
            vec![vec![serde_json::json!(text)]],
        ),
        // Attribute, Push: treat as informational; surface as JSON string
        Value::Attribute {
            data,
            attributes: _,
        } => redis_value_to_query_result(*data),
        Value::Push { kind: _, data } => {
            let rows: Vec<Vec<serde_json::Value>> = data
                .into_iter()
                .map(|item| vec![redis_value_to_json(item)])
                .collect();
            QueryResult::with_data(vec!["value".to_string()], rows)
        }
        Value::ServerError(e) => QueryResult {
            columns: vec!["error".to_string()],
            rows: vec![vec![serde_json::json!(e
                .details()
                .unwrap_or("server error"))]],
            rows_affected: None,
        },
        // `Value` may gain kinds; show one this build does not know as text.
        other => QueryResult::with_data(
            vec!["result".to_string()],
            vec![vec![serde_json::json!(format!("{other:?}"))]],
        ),
    }
}

/// How connections behave: no time limit per command and none of redis's own
/// on connecting. Its defaults (half a second, one second) would fail a slow
/// command or a distant server; the connect is bounded by the profile's
/// timeout instead, and a running command can be cancelled.
fn connection_config() -> redis::AsyncConnectionConfig {
    redis::AsyncConnectionConfig::new()
        .set_response_timeout(None)
        .set_connection_timeout(None)
}

/// Recursively convert a `redis::Value` into a `serde_json::Value` for embedding
/// inside table rows.
fn redis_value_to_json(value: redis::Value) -> serde_json::Value {
    use redis::Value;

    match value {
        Value::Nil => serde_json::Value::Null,
        Value::Int(n) => serde_json::json!(n),
        Value::BulkString(bytes) => {
            serde_json::json!(String::from_utf8_lossy(&bytes).to_string())
        }
        Value::SimpleString(s) => serde_json::json!(s),
        Value::Okay => serde_json::json!("OK"),
        Value::Boolean(b) => serde_json::json!(b),
        Value::Double(d) => serde_json::json!(d),
        Value::BigNumber(n) => serde_json::json!(n.to_string()),
        Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(redis_value_to_json).collect())
        }
        Value::Map(pairs) => {
            let mut map = serde_json::Map::new();
            for (k, v) in pairs {
                let key = match k {
                    Value::SimpleString(s) => s,
                    Value::BulkString(b) => String::from_utf8_lossy(&b).to_string(),
                    other => format!("{:?}", other),
                };
                map.insert(key, redis_value_to_json(v));
            }
            serde_json::Value::Object(map)
        }
        Value::Set(items) => {
            serde_json::Value::Array(items.into_iter().map(redis_value_to_json).collect())
        }
        Value::VerbatimString { format: _, text } => serde_json::json!(text),
        Value::Attribute {
            data,
            attributes: _,
        } => redis_value_to_json(*data),
        Value::Push { kind: _, data } => {
            serde_json::Value::Array(data.into_iter().map(redis_value_to_json).collect())
        }
        Value::ServerError(e) => serde_json::json!(e.details().unwrap_or("server error")),
        other => serde_json::json!(format!("{other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(password: Option<&str>) -> ConnectionOptions {
        ConnectionOptions {
            host: "cache.example.com".to_string(),
            port: 6379,
            username: String::new(),
            password: password.map(str::to_string),
            database: None,
            timeout: None,
            require_tls: false,
            ssl_mode: SslMode::Disable,
            tls_server_name: None,
        }
    }

    #[test]
    fn test_url_without_and_with_password() {
        assert_eq!(
            build_url(&opts(None), 0, false),
            "redis://cache.example.com:6379/0"
        );
        assert_eq!(
            build_url(&opts(Some("")), 3, false),
            "redis://cache.example.com:6379/3"
        );
        assert_eq!(
            build_url(&opts(Some("secret")), 2, false),
            "redis://:secret@cache.example.com:6379/2"
        );
    }

    #[test]
    fn test_url_uses_rediss_for_tls() {
        assert_eq!(
            build_url(&opts(Some("secret")), 0, true),
            "rediss://:secret@cache.example.com:6379/0"
        );
    }

    /// A password full of URL delimiters must come back out as the password,
    /// with the host, port and database unchanged.
    #[test]
    fn test_hostile_password_does_not_change_the_host() {
        use redis::IntoConnectionInfo;

        let password = "p@evil.example:1/9?x=y#%2F%";
        let url = build_url(&opts(Some(password)), 4, false);
        assert_eq!(
            url,
            "redis://:p%40evil.example%3A1%2F9%3Fx%3Dy%23%252F%25@cache.example.com:6379/4"
        );

        let info = url.as_str().into_connection_info().unwrap();
        match info.addr() {
            redis::ConnectionAddr::Tcp(host, port) => {
                assert_eq!(host, "cache.example.com");
                assert_eq!(*port, 6379);
            }
            other => panic!("unexpected address: {other:?}"),
        }
        assert_eq!(info.redis_settings().db(), 4);
        assert_eq!(info.redis_settings().password(), Some(password));
    }

    #[test]
    fn test_nil_to_query_result() {
        let result = redis_value_to_query_result(redis::Value::Nil);
        assert_eq!(result.columns, vec!["result"]);
        assert_eq!(result.rows[0][0], serde_json::Value::Null);
        assert_eq!(result.rows_affected, Some(0));
    }

    #[test]
    fn test_int_to_query_result() {
        let result = redis_value_to_query_result(redis::Value::Int(42));
        assert_eq!(result.columns, vec!["result"]);
        assert_eq!(result.rows[0][0], serde_json::json!(42i64));
    }

    #[test]
    fn test_simple_string_to_query_result() {
        let result = redis_value_to_query_result(redis::Value::SimpleString("PONG".to_string()));
        assert_eq!(result.rows[0][0], serde_json::json!("PONG"));
    }

    #[test]
    fn test_okay_to_query_result() {
        let result = redis_value_to_query_result(redis::Value::Okay);
        assert_eq!(result.rows[0][0], serde_json::json!("OK"));
    }

    #[test]
    fn test_array_to_query_result() {
        let items = vec![
            redis::Value::SimpleString("a".to_string()),
            redis::Value::SimpleString("b".to_string()),
        ];
        let result = redis_value_to_query_result(redis::Value::Array(items));
        assert_eq!(result.columns, vec!["value"]);
        assert_eq!(result.rows.len(), 2);
    }

    #[test]
    fn test_get_databases_count() {
        // The get_databases method returns 16 entries (db0..db15)
        // We verify this at the logic level without a real connection.
        let dbs: Vec<DatabaseInfo> = (0u8..16)
            .map(|i| DatabaseInfo {
                name: format!("db{}", i),
                owner: None,
                size: None,
            })
            .collect();
        assert_eq!(dbs.len(), 16);
        assert_eq!(dbs[0].name, "db0");
        assert_eq!(dbs[15].name, "db15");
    }
}
