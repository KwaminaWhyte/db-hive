//! Database driver implementations
//!
//! This module provides the unified `DatabaseDriver` trait and implementations
//! for various database systems. Each driver handles connection management,
//! query execution, and metadata retrieval specific to its database type.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::models::{
    DatabaseInfo, DbError, ForeignKeyInfo, SchemaInfo, SslMode, TableInfo, TableSchema,
};

pub mod mongodb;
pub mod mysql;
pub mod postgres;
pub mod redis;
pub mod sqlite;
pub mod sqlserver;
pub mod turso;

/// Hard cap on the number of rows materialized from a single `execute_query`
/// call. Raw user SQL (e.g. `SELECT * FROM huge_table`) has no inherent bound;
/// without this cap a driver would collect every row into a `Vec` and the UI
/// model would copy it again: enough to exhaust memory on large tables.
///
/// Each driver enforces this cap inside its row-collection loop, fetching at
/// most `MAX_RESULT_ROWS + 1` rows so that
/// `QueryExecutionResult::from_query_result` can detect
/// the overflow sentinel row, truncate to `MAX_RESULT_ROWS`, and set the
/// `truncated` flag for the UI ("add a LIMIT clause" hint).
pub const MAX_RESULT_ROWS: usize = 50_000;

/// Connection options for establishing a database connection
///
/// Contains all the necessary information to connect to a database,
/// extracted from a ConnectionProfile.
#[derive(Debug, Clone, Default)]
pub struct ConnectionOptions {
    /// Database server hostname or IP address
    pub host: String,

    /// Database server port
    pub port: u16,

    /// Username for authentication
    pub username: String,

    /// Password for authentication
    pub password: Option<String>,

    /// Default database to connect to
    pub database: Option<String>,

    /// Connection timeout in seconds
    pub timeout: Option<u64>,

    /// Whether to require TLS/SSL regardless of [`ssl_mode`](Self::ssl_mode).
    /// Set for hosted services that only accept encrypted connections.
    pub require_tls: bool,

    /// The profile's SSL mode. Drivers read it through
    /// [`effective_ssl_mode`](Self::effective_ssl_mode), never directly.
    pub ssl_mode: SslMode,

    /// The database server's real host name, when `host` is not it.
    ///
    /// Set when the connection goes through an SSH tunnel: `host` is then the
    /// tunnel's local address (`127.0.0.1`), and a certificate must be
    /// verified against the name the user typed, not the loopback address.
    /// `None` means `host` is the real name.
    pub tls_server_name: Option<String>,
}

impl ConnectionOptions {
    /// The SSL mode a driver must honour: `Require` when
    /// [`require_tls`](Self::require_tls) forces it, otherwise the profile's
    /// own mode.
    ///
    /// The model has no verify-ca / verify-full modes, so drivers treat the
    /// three modes like this:
    /// - `Disable`: never encrypt.
    /// - `Prefer`: encrypt when the server offers it, without verifying the
    ///   certificate. A mode that is willing to fall back to plaintext gains
    ///   nothing from verification, and skipping it keeps self-signed local
    ///   servers reachable.
    /// - `Require`: encrypt or fail, and verify the server certificate.
    ///
    /// Drivers without an "encrypt when offered" negotiation (MongoDB,
    /// Redis) connect in plaintext for `Prefer`.
    pub fn effective_ssl_mode(&self) -> SslMode {
        if self.require_tls {
            SslMode::Require
        } else {
            self.ssl_mode.clone()
        }
    }

    /// The host name a server certificate is verified against: the real
    /// server name when the connection is tunnelled, otherwise `host`.
    pub fn tls_host(&self) -> &str {
        self.tls_server_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.host)
    }
}

/// Percent-encode `value` for the userinfo or path part of a connection URL.
///
/// Everything except the RFC 3986 unreserved characters is encoded, so a
/// password containing `@`, `/`, `:`, `?`, `#` or `%` cannot change which
/// host, port or database the URL parses to.
pub(crate) fn percent_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{:02X}", other)),
        }
    }
    out
}

/// Why a transaction did not commit: which statement failed (0-based, in the
/// order given) and the database's error. Nothing was applied.
#[derive(Debug)]
pub struct TransactionFailure {
    pub index: usize,
    pub error: DbError,
}

/// Result of a query execution
///
/// Contains the columns, rows, and affected row count from a query.
/// For SELECT queries, rows will contain data.
/// For INSERT/UPDATE/DELETE queries, rows_affected will contain the count.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResult {
    /// Column names in the result set
    pub columns: Vec<String>,

    /// Rows of data, each row is a vector of JSON values
    pub rows: Vec<Vec<serde_json::Value>>,

    /// Number of rows affected (for INSERT/UPDATE/DELETE)
    pub rows_affected: Option<u64>,
}

/// One key in a key-value store, as the browser lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub key: String,
    /// Lowercase Redis type: string, hash, list, set, zset, stream, none.
    pub kind: String,
    /// Seconds to live, or None when the key has no expiry.
    pub ttl: Option<i64>,
}

/// One page of a cursor scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyPage {
    /// Pass back to continue; 0 means the scan is complete.
    pub cursor: u64,
    pub entries: Vec<KeyEntry>,
}

/// One key's value, in rows of two text columns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyDetail {
    pub key: String,
    pub kind: String,
    pub ttl: Option<i64>,
    /// Column labels for [`rows`](Self::rows), e.g. "field" and "value".
    pub columns: (String, String),
    pub rows: Vec<(String, String)>,
    /// "Showing the first 500 of ..." or another honest limit note.
    pub note: String,
}

impl QueryResult {
    /// Create a new empty QueryResult
    pub fn empty() -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: None,
        }
    }

    /// Create a QueryResult for a data-returning query
    pub fn with_data(columns: Vec<String>, rows: Vec<Vec<serde_json::Value>>) -> Self {
        Self {
            columns,
            rows,
            rows_affected: None,
        }
    }

    /// Create a QueryResult for a command (INSERT/UPDATE/DELETE)
    pub fn with_affected(rows_affected: u64) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            rows_affected: Some(rows_affected),
        }
    }
}

/// Database driver trait
///
/// All database drivers must implement this trait to provide a unified
/// interface for connecting to and interacting with different database types.
///
/// # Thread Safety
///
/// Implementations must be both `Send` and `Sync` to enable safe use across
/// async tasks and threads.
///
/// # Example
///
/// ```rust,ignore
/// use db_hive::drivers::{DatabaseDriver, ConnectionOptions};
///
/// async fn connect_to_db() -> Result<Box<dyn DatabaseDriver>, DbError> {
///     let opts = ConnectionOptions {
///         host: "localhost".to_string(),
///         port: 5432,
///         username: "postgres".to_string(),
///         password: Some("password".to_string()),
///         database: Some("mydb".to_string()),
///         timeout: Some(30),
///     };
///
///     PostgresDriver::connect(opts).await
/// }
/// ```
#[async_trait]
pub trait DatabaseDriver: Send + Sync {
    /// Establish a connection to the database
    ///
    /// # Arguments
    ///
    /// * `opts` - Connection options including host, port, credentials, etc.
    ///
    /// # Returns
    ///
    /// Returns the connected driver instance or an error if connection fails.
    async fn connect(opts: ConnectionOptions) -> Result<Self, DbError>
    where
        Self: Sized;

    /// Test if the connection is still alive
    ///
    /// # Returns
    ///
    /// Returns Ok(()) if the connection is alive, or an error if it's dead.
    async fn test_connection(&self) -> Result<(), DbError>;

    /// Execute a SQL query
    ///
    /// # Arguments
    ///
    /// * `sql` - SQL query string to execute
    ///
    /// # Returns
    ///
    /// Returns query results including columns, rows, and affected row count.
    ///
    /// # Notes
    ///
    /// This method handles both data-returning queries (SELECT) and
    /// commands (INSERT/UPDATE/DELETE). The QueryResult will be populated
    /// accordingly.
    async fn execute_query(&self, sql: &str) -> Result<QueryResult, DbError>;

    /// Whether [`execute_transaction`](Self::execute_transaction) is real for
    /// this driver. Callers that need all-or-nothing writes (the data grid's
    /// commit) must check this and refuse otherwise, rather than fall back to
    /// running the statements one by one.
    fn supports_transactions(&self) -> bool {
        false
    }

    /// Run `statements` in order inside ONE transaction on ONE connection:
    /// either every statement takes effect or none does.
    ///
    /// Returns the rows affected by each statement. On failure the transaction
    /// is rolled back and the failing statement's index is reported.
    ///
    /// This exists because `execute_query("BEGIN")` over a connection pool
    /// does not guarantee the next call lands on the same connection.
    async fn execute_transaction(
        &self,
        statements: &[String],
    ) -> Result<Vec<u64>, TransactionFailure> {
        let _ = statements;
        Err(TransactionFailure {
            index: 0,
            error: DbError::InvalidInput(
                "This driver cannot run statements in a transaction".to_string(),
            ),
        })
    }

    /// Get list of databases
    ///
    /// # Returns
    ///
    /// Returns a list of all databases/catalogs on the server.
    async fn get_databases(&self) -> Result<Vec<DatabaseInfo>, DbError>;

    /// Get list of schemas in a database
    ///
    /// # Arguments
    ///
    /// * `database` - Database name to query schemas from
    ///
    /// # Returns
    ///
    /// Returns a list of schemas/namespaces in the specified database.
    async fn get_schemas(&self, database: &str) -> Result<Vec<SchemaInfo>, DbError>;

    /// Get list of tables in a schema
    ///
    /// # Arguments
    ///
    /// * `schema` - Schema name to query tables from
    ///
    /// # Returns
    ///
    /// Returns a list of tables and views in the specified schema.
    async fn get_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError>;

    /// Get detailed schema information for a table
    ///
    /// # Arguments
    ///
    /// * `schema` - Schema name containing the table
    /// * `table` - Table name to query
    ///
    /// # Returns
    ///
    /// Returns complete table schema including columns and indexes.
    async fn get_table_schema(&self, schema: &str, table: &str) -> Result<TableSchema, DbError>;

    /// Get foreign key relationships for a schema
    ///
    /// # Arguments
    ///
    /// * `schema` - Schema name to query foreign keys from
    ///
    /// # Returns
    ///
    /// Returns a list of all foreign key constraints in the specified schema.
    /// This is used for ER diagram generation and understanding table relationships.
    async fn get_foreign_keys(&self, schema: &str) -> Result<Vec<ForeignKeyInfo>, DbError>;

    /// Close the database connection
    ///
    /// # Returns
    ///
    /// Returns Ok(()) if the connection was closed successfully.
    ///
    /// # Notes
    ///
    /// Some drivers may not need explicit cleanup and can implement this as a no-op.
    async fn close(&self) -> Result<(), DbError>;

    /// Quote a SQL identifier (schema/table/column) for this dialect.
    ///
    /// The default uses standard SQL double-quote quoting (Postgres, SQLite,
    /// SQL Server with QUOTED_IDENTIFIER). MySQL overrides this with backticks
    /// and SQL Server with brackets. Any embedded quote char is doubled/escaped
    /// so the result is always a single safe identifier token. Used when the
    /// app interpolates identifiers into generated SQL (e.g. keyset pagination).
    fn quote_identifier(&self, ident: &str) -> String {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }

    /// Escape a string value for safe inclusion inside a single-quoted SQL
    /// string literal in this dialect.
    ///
    /// The default doubles single quotes (standard SQL, used by Postgres,
    /// SQLite and SQL Server). MySQL additionally treats backslash as an
    /// escape character inside string literals, so its driver overrides
    /// this to escape backslashes as well. Used when the app interpolates
    /// values into generated SQL (e.g. data import).
    fn escape_string_literal(&self, value: &str) -> String {
        value.replace('\'', "''")
    }

    /// Scan keys with a pattern, returning one page. Key-value stores only.
    ///
    /// `cursor` is opaque; pass 0 to start and the returned cursor to
    /// continue. `pattern` is the store's own glob syntax; empty means all.
    async fn scan_keys(
        &self,
        _pattern: &str,
        _cursor: u64,
        _count: usize,
    ) -> Result<KeyPage, DbError> {
        Err(DbError::InvalidInput(
            "This connection is not a key-value store".to_string(),
        ))
    }

    /// Read one key's type, expiry and value. Key-value stores only.
    async fn key_detail(&self, _key: &str) -> Result<KeyDetail, DbError> {
        Err(DbError::InvalidInput(
            "This connection is not a key-value store".to_string(),
        ))
    }

    /// Ask the server to stop the statement this connection is running, if
    /// the driver can. Returns whether an interrupt was sent.
    ///
    /// The caller still abandons its wait on the query (drops the future);
    /// this is what makes the database itself stop working on it. The
    /// default cannot interrupt: a pooled driver does not know which pooled
    /// connection a dropped future was using, so the statement there runs to
    /// completion on the server. SQLite overrides this with
    /// `sqlite3_interrupt` on its single connection.
    fn cancel_running(&self) -> bool {
        false
    }
}
