//! SQL Server database driver implementation
//!
//! This module provides the SQL Server implementation of the DatabaseDriver trait
//! using tiberius for async database operations with Microsoft SQL Server.

use async_trait::async_trait;
use futures_util::TryStreamExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, QueryItem};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_util::compat::TokioAsyncWriteCompatExt;

use super::{ConnectionOptions, DatabaseDriver, QueryResult, MAX_RESULT_ROWS};
use crate::models::{
    ColumnInfo, DatabaseInfo, DbError, ForeignKeyInfo, IndexInfo, SchemaInfo, SslMode, TableInfo,
    TableSchema,
};

/// A tiberius client over a compat-wrapped Tokio TCP stream.
type SqlServerClient = Client<tokio_util::compat::Compat<TcpStream>>;

/// Number of connections in the round-robin pool (PERF-07).
///
/// tiberius has no built-in connection pool, so the driver keeps a small
/// fixed set of clients and hands them out round-robin. Each client is still
/// guarded by its own mutex (the tiberius protocol is strictly
/// request/response per connection), but a long-running user query now only
/// blocks 1 of N connections instead of serializing every metadata call and
/// activity poll behind it.
const POOL_SIZE: usize = 4;

/// Lists the tables of one schema. The schema name is bound as `@P1`.
const TABLES_SQL: &str = "SELECT t.name, t.type_desc
             FROM sys.tables t
             INNER JOIN sys.schemas s ON t.schema_id = s.schema_id
             WHERE s.name = @P1
             ORDER BY t.name";

/// SQL Server database driver
///
/// Manages connections to Microsoft SQL Server databases and provides query execution
/// and metadata retrieval capabilities.
pub struct SqlServerDriver {
    /// Fixed round-robin pool of client connections (see `POOL_SIZE`).
    clients: Vec<Arc<Mutex<SqlServerClient>>>,

    /// Round-robin cursor into `clients`.
    next: AtomicUsize,
}

impl SqlServerDriver {
    /// Pick the next client in round-robin order.
    ///
    /// Returns the `Arc` (rather than a guard) so callers can hold the lock
    /// across their query without borrowing `self.clients`.
    fn client(&self) -> Arc<Mutex<SqlServerClient>> {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        Arc::clone(&self.clients[idx])
    }

    /// The tiberius encryption level for an SSL mode, and whether the server
    /// certificate is trusted without verification.
    ///
    /// - `Disable`: no TLS at all (`NotSupported`).
    /// - `Prefer`: `Required` without certificate verification, and `connect`
    ///   retries in plaintext when the TLS handshake cannot be completed. A
    ///   mode that accepts plaintext gains nothing from verification, and SQL
    ///   Server ships with a self-signed certificate.
    /// - `Require`: `Required`, with the certificate verified against the
    ///   system trust store. There is no plaintext fallback.
    ///
    /// `EncryptionLevel::On` is never used: tiberius panics on it ("Server
    /// does not allow the requested encryption level") when the server
    /// answers the prelogin without TLS support. `Required` takes the same
    /// encrypted path against a server that has TLS and fails with an
    /// ordinary error against one that does not.
    fn encryption_for(mode: &SslMode) -> (EncryptionLevel, bool) {
        match mode {
            SslMode::Disable => (EncryptionLevel::NotSupported, false),
            SslMode::Prefer => (EncryptionLevel::Required, true),
            SslMode::Require => (EncryptionLevel::Required, false),
        }
    }

    /// The address the TCP connection goes to.
    ///
    /// Normally the configured host. Through an SSH tunnel it is the tunnel's
    /// local address (`opts.host`), while the config keeps the server's real
    /// name for the TLS handshake (see `build_config`).
    fn tcp_addr(opts: &ConnectionOptions, config: &Config) -> String {
        if opts.tls_server_name.is_some() {
            format!("{}:{}", opts.host, opts.port)
        } else {
            config.get_addr()
        }
    }

    /// Establish a single client connection from connection options.
    ///
    /// On failure the flag says whether the TLS handshake itself failed (as
    /// opposed to the TCP connection, the login or anything after it), which
    /// is the only failure `Prefer` answers by retrying in plaintext.
    async fn connect_client(
        opts: &ConnectionOptions,
        encryption: EncryptionLevel,
        trust_cert: bool,
    ) -> Result<SqlServerClient, (DbError, bool)> {
        let config = Self::build_config(opts, encryption, trust_cert).map_err(|e| (e, false))?;

        // Create TCP connection
        let tcp = TcpStream::connect(Self::tcp_addr(opts, &config))
            .await
            .map_err(|e| {
                (
                    DbError::ConnectionError(format!("Failed to connect to SQL Server: {}", e)),
                    false,
                )
            })?;

        // Wrap in compat for tiberius
        tcp.set_nodelay(true).map_err(|e| {
            (
                DbError::ConnectionError(format!("Failed to set TCP nodelay: {}", e)),
                false,
            )
        })?;

        let tcp_compat = tcp.compat_write();

        // Connect to SQL Server
        Client::connect(config, tcp_compat).await.map_err(|e| {
            let tls_failed = Self::is_tls_failure(&e);
            // A certificate the system does not trust is the usual reason a
            // Require connection fails, so say what would fix it.
            let hint = if matches!(e, tiberius::error::Error::Tls(_)) && !trust_cert {
                ". SSL mode Require verifies the server certificate; install the server's \
                 certificate authority in the system trust store, or use SSL mode Prefer to \
                 encrypt without verification."
            } else {
                ""
            };
            (
                DbError::ConnectionError(format!("SQL Server connection failed: {}{}", e, hint)),
                tls_failed,
            )
        })
    }

    /// Whether a connect error means the TLS handshake could not be
    /// completed: tiberius reports a handshake failure as `Tls`, and a server
    /// that drops the connection when handed a TLS hello as `Io`. A refused
    /// login or any other server reply is not one.
    fn is_tls_failure(error: &tiberius::error::Error) -> bool {
        matches!(
            error,
            tiberius::error::Error::Tls(_) | tiberius::error::Error::Io { .. }
        )
    }

    /// Build SQL Server config from connection options
    fn build_config(
        opts: &ConnectionOptions,
        encryption: EncryptionLevel,
        trust_cert: bool,
    ) -> Result<Config, DbError> {
        let mut config = Config::new();

        // The name the certificate is verified against: the server's real
        // name even when the socket goes to an SSH tunnel (see `tcp_addr`).
        config.host(opts.tls_host());
        config.port(opts.port);

        // Set authentication (SQL Server authentication only, Windows auth requires integrated-auth-gssapi feature)
        if let Some(password) = &opts.password {
            config.authentication(AuthMethod::sql_server(&opts.username, password));
        } else {
            return Err(DbError::AuthError(
                "Password is required for SQL Server authentication".to_string(),
            ));
        }

        // Set database if provided
        if let Some(database) = &opts.database {
            config.database(database);
        }

        config.encryption(encryption);

        // Skip certificate verification only for the mode documented as not
        // verifying (see `encryption_for`).
        if trust_cert {
            config.trust_cert();
        }

        Ok(config)
    }

    /// Convert a tiberius Row to a Vec of JSON values
    fn row_to_json_vec(row: &tiberius::Row) -> Vec<serde_json::Value> {
        let mut values = Vec::new();

        for i in 0..row.len() {
            let value = match row.try_get::<&str, usize>(i) {
                Ok(Some(v)) => serde_json::Value::String(v.to_string()),
                Ok(None) => serde_json::Value::Null,
                Err(_) => {
                    // Try other types
                    if let Ok(Some(v)) = row.try_get::<i32, usize>(i) {
                        serde_json::Value::Number(v.into())
                    } else if let Ok(Some(v)) = row.try_get::<i64, usize>(i) {
                        serde_json::Value::Number(v.into())
                    } else if let Ok(Some(v)) = row.try_get::<f64, usize>(i) {
                        serde_json::Number::from_f64(v)
                            .map(serde_json::Value::Number)
                            .unwrap_or(serde_json::Value::Null)
                    } else if let Ok(Some(v)) = row.try_get::<bool, usize>(i) {
                        serde_json::Value::Bool(v)
                    } else if let Ok(Some(v)) = row.try_get::<uuid::Uuid, usize>(i) {
                        serde_json::Value::String(v.to_string())
                    } else if let Ok(Some(v)) = row.try_get::<chrono::NaiveDateTime, usize>(i) {
                        serde_json::Value::String(v.to_string())
                    } else {
                        // Fallback to null for unknown types
                        serde_json::Value::Null
                    }
                }
            };

            values.push(value);
        }

        values
    }
}

#[async_trait]
impl DatabaseDriver for SqlServerDriver {
    fn quote_identifier(&self, ident: &str) -> String {
        // SQL Server uses bracket-delimited identifiers; a closing bracket is
        // escaped by doubling it.
        format!("[{}]", ident.replace(']', "]]"))
    }

    async fn connect(opts: ConnectionOptions) -> Result<Self, DbError>
    where
        Self: Sized,
    {
        // Build the round-robin pool (PERF-07). All connections are opened up
        // front so `connect()` still fails fast on bad credentials.
        let mode = opts.effective_ssl_mode();
        let (mut encryption, trust_cert) = Self::encryption_for(&mode);

        // Prefer: try encrypted first. If the handshake cannot be completed
        // (the server has no TLS, or none this client can speak) settle on
        // plaintext for the whole pool. A refused login or any other error
        // is returned as it is, and Require never retries.
        let first = match Self::connect_client(&opts, encryption, trust_cert).await {
            Ok(client) => client,
            Err((_, true)) if mode == SslMode::Prefer => {
                encryption = EncryptionLevel::NotSupported;
                Self::connect_client(&opts, encryption, trust_cert)
                    .await
                    .map_err(|(e, _)| e)?
            }
            Err((e, _)) => return Err(e),
        };

        let mut clients = Vec::with_capacity(POOL_SIZE);
        clients.push(Arc::new(Mutex::new(first)));
        for _ in 1..POOL_SIZE {
            let client = Self::connect_client(&opts, encryption, trust_cert)
                .await
                .map_err(|(e, _)| e)?;
            clients.push(Arc::new(Mutex::new(client)));
        }

        Ok(Self {
            clients,
            next: AtomicUsize::new(0),
        })
    }

    async fn test_connection(&self) -> Result<(), DbError> {
        // SQL Server uses SELECT 1 for connection testing
        let client = self.client();
        let mut client = client.lock().await;
        let _ = client
            .query("SELECT 1", &[])
            .await
            .map_err(|e| DbError::ConnectionError(format!("Connection test failed: {}", e)))?;

        Ok(())
    }

    async fn execute_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let client = self.client();
        let mut client = client.lock().await;

        // Execute query
        let mut stream = client
            .query(sql, &[])
            .await
            .map_err(|e| DbError::QueryError(format!("Query execution failed: {}", e)))?;

        // Get column names
        let columns = stream
            .columns()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get columns: {}", e)))?
            .unwrap_or(&[]);

        let column_names: Vec<String> = columns.iter().map(|col| col.name().to_string()).collect();

        // Stream rows from the first result set instead of materializing the
        // entire response via `into_first_result()` (PERF-03). Conversion
        // stops at MAX_RESULT_ROWS + 1 (the extra row lets the caller flag
        // truncation), but the stream is still drained to completion because
        // tiberius requires the result stream to be fully consumed before the
        // connection can execute another query. Drained rows are dropped
        // without JSON conversion, so memory stays bounded.
        let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
        let mut capped = false;
        while let Some(item) = stream
            .try_next()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read query results: {}", e)))?
        {
            if let QueryItem::Row(row) = item {
                // Match the previous `into_first_result()` behavior: only
                // rows from the first result set are returned.
                if row.result_index() == 0 && !capped {
                    rows.push(Self::row_to_json_vec(&row));
                    if rows.len() > MAX_RESULT_ROWS {
                        capped = true;
                    }
                }
            }
        }

        // For DML statements, get rows affected
        let rows_affected = if column_names.is_empty() {
            Some(rows.len() as u64)
        } else {
            None
        };

        Ok(QueryResult {
            columns: column_names,
            rows,
            rows_affected,
        })
    }

    async fn get_databases(&self) -> Result<Vec<DatabaseInfo>, DbError> {
        let sql = "SELECT name FROM sys.databases WHERE name NOT IN ('master', 'tempdb', 'model', 'msdb') ORDER BY name";

        let client = self.client();
        let mut client = client.lock().await;

        let stream = client
            .query(sql, &[])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get databases: {}", e)))?;

        let row_stream = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read databases: {}", e)))?;

        let mut databases = Vec::new();
        for row in row_stream {
            let name: &str = row
                .try_get(0)
                .map_err(|e| DbError::QueryError(format!("Failed to parse database name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Database name is null".to_string()))?;

            databases.push(DatabaseInfo {
                name: name.to_string(),
                owner: None,
                size: None,
            });
        }

        Ok(databases)
    }

    async fn get_schemas(&self, _database: &str) -> Result<Vec<SchemaInfo>, DbError> {
        // SQL Server stores schemas in sys.schemas
        let sql = "SELECT name FROM sys.schemas WHERE name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest', 'db_owner', 'db_accessadmin', 'db_securityadmin', 'db_ddladmin', 'db_backupoperator', 'db_datareader', 'db_datawriter', 'db_denydatareader', 'db_denydatawriter') ORDER BY name";

        let client = self.client();
        let mut client = client.lock().await;

        let stream = client
            .query(sql, &[])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get schemas: {}", e)))?;

        let row_stream = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read schemas: {}", e)))?;

        let mut schemas = Vec::new();
        for row in row_stream {
            let name: &str = row
                .try_get(0)
                .map_err(|e| DbError::QueryError(format!("Failed to parse schema name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Schema name is null".to_string()))?;

            schemas.push(SchemaInfo {
                name: name.to_string(),
                database: _database.to_string(),
            });
        }

        Ok(schemas)
    }

    async fn get_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        let sql = TABLES_SQL;

        let client = self.client();
        let mut client = client.lock().await;

        let stream = client
            .query(sql, &[&schema])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get tables: {}", e)))?;

        let row_stream = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read tables: {}", e)))?;

        let mut tables = Vec::new();
        for row in row_stream {
            let name: &str = row
                .try_get(0)
                .map_err(|e| DbError::QueryError(format!("Failed to parse table name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Table name is null".to_string()))?;

            let type_desc: &str = row
                .try_get(1)
                .map_err(|e| DbError::QueryError(format!("Failed to parse table type: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Table type is null".to_string()))?;

            tables.push(TableInfo {
                name: name.to_string(),
                schema: schema.to_string(),
                row_count: None,
                table_type: type_desc.to_string(),
            });
        }

        Ok(tables)
    }

    async fn get_table_schema(&self, schema: &str, table: &str) -> Result<TableSchema, DbError> {
        // Get columns
        let columns_sql = "SELECT
                c.name,
                t.name AS data_type,
                c.is_nullable,
                dc.definition AS default_value,
                CASE WHEN pk.column_id IS NOT NULL THEN 1 ELSE 0 END AS is_primary_key,
                c.is_identity AS is_auto_increment
             FROM sys.columns c
             INNER JOIN sys.types t ON c.user_type_id = t.user_type_id
             LEFT JOIN sys.default_constraints dc ON c.default_object_id = dc.object_id
             LEFT JOIN (
                 SELECT ic.object_id, ic.column_id
                 FROM sys.index_columns ic
                 INNER JOIN sys.indexes i ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                 WHERE i.is_primary_key = 1
             ) pk ON c.object_id = pk.object_id AND c.column_id = pk.column_id
             WHERE c.object_id = OBJECT_ID(QUOTENAME(@P1) + N'.' + QUOTENAME(@P2))
             ORDER BY c.column_id";

        let client = self.client();
        let mut client = client.lock().await;

        let stream = client
            .query(columns_sql, &[&schema, &table])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get columns: {}", e)))?;

        let row_stream = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read columns: {}", e)))?;

        let mut columns = Vec::new();
        for row in row_stream {
            let name: &str = row
                .try_get(0)
                .map_err(|e| DbError::QueryError(format!("Failed to parse column name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Column name is null".to_string()))?;

            let data_type: &str = row
                .try_get(1)
                .map_err(|e| DbError::QueryError(format!("Failed to parse data type: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Data type is null".to_string()))?;

            let is_nullable: bool = row
                .try_get(2)
                .map_err(|e| DbError::QueryError(format!("Failed to parse nullable: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Nullable is null".to_string()))?;

            let default_value: Option<&str> = row.try_get(3).map_err(|e| {
                DbError::QueryError(format!("Failed to parse default value: {}", e))
            })?;

            let is_primary_key: i32 = row
                .try_get(4)
                .map_err(|e| DbError::QueryError(format!("Failed to parse is_primary_key: {}", e)))?
                .ok_or_else(|| DbError::QueryError("is_primary_key is null".to_string()))?;

            let is_auto_increment: bool = row
                .try_get(5)
                .map_err(|e| DbError::QueryError(format!("Failed to parse is_identity: {}", e)))?
                .ok_or_else(|| DbError::QueryError("is_identity is null".to_string()))?;

            columns.push(ColumnInfo {
                name: name.to_string(),
                data_type: data_type.to_string(),
                nullable: is_nullable,
                default_value: default_value.map(|s| s.to_string()),
                is_primary_key: is_primary_key == 1,
                is_auto_increment,
            });
        }

        // Get indexes - Note: STRING_AGG requires SQL Server 2017+
        // For compatibility, we'll use a simpler query
        let indexes_sql = "SELECT DISTINCT
                i.name,
                i.is_unique,
                i.is_primary_key
             FROM sys.indexes i
             WHERE i.object_id = OBJECT_ID(QUOTENAME(@P1) + N'.' + QUOTENAME(@P2))
             AND i.name IS NOT NULL
             ORDER BY i.name";

        let stream = client
            .query(indexes_sql, &[&schema, &table])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get indexes: {}", e)))?;

        let row_stream = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read indexes: {}", e)))?;

        let mut indexes = Vec::new();
        for row in row_stream {
            let name: &str = row
                .try_get(0)
                .map_err(|e| DbError::QueryError(format!("Failed to parse index name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Index name is null".to_string()))?;

            let is_unique: bool = row
                .try_get(1)
                .map_err(|e| DbError::QueryError(format!("Failed to parse is_unique: {}", e)))?
                .ok_or_else(|| DbError::QueryError("is_unique is null".to_string()))?;

            let is_primary: bool = row
                .try_get(2)
                .map_err(|e| DbError::QueryError(format!("Failed to parse is_primary_key: {}", e)))?
                .ok_or_else(|| DbError::QueryError("is_primary_key is null".to_string()))?;

            // For now, we'll leave columns empty as getting them requires a more complex query
            indexes.push(IndexInfo {
                name: name.to_string(),
                columns: Vec::new(),
                is_unique,
                is_primary,
            });
        }

        Ok(TableSchema {
            table: TableInfo {
                name: table.to_string(),
                schema: schema.to_string(),
                row_count: None,
                table_type: "TABLE".to_string(),
            },
            columns,
            indexes,
        })
    }

    async fn get_foreign_keys(&self, schema: &str) -> Result<Vec<ForeignKeyInfo>, DbError> {
        let sql = "SELECT
                fk.name AS constraint_name,
                OBJECT_NAME(fk.parent_object_id) AS table_name,
                s1.name AS schema_name,
                COL_NAME(fkc.parent_object_id, fkc.parent_column_id) AS column_name,
                OBJECT_NAME(fk.referenced_object_id) AS referenced_table_name,
                s2.name AS referenced_schema_name,
                COL_NAME(fkc.referenced_object_id, fkc.referenced_column_id) AS referenced_column_name,
                fk.delete_referential_action_desc,
                fk.update_referential_action_desc
             FROM sys.foreign_keys fk
             INNER JOIN sys.foreign_key_columns fkc ON fk.object_id = fkc.constraint_object_id
             INNER JOIN sys.schemas s1 ON fk.schema_id = s1.schema_id
             INNER JOIN sys.schemas s2 ON OBJECT_SCHEMA_NAME(fk.referenced_object_id) = s2.name
             WHERE s1.name = @P1
             ORDER BY fk.name, fkc.constraint_column_id";

        let client = self.client();
        let mut client = client.lock().await;

        let stream = client
            .query(sql, &[&schema])
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to get foreign keys: {}", e)))?;

        let row_stream = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to read foreign keys: {}", e)))?;

        // Group by constraint name
        let mut fk_map: std::collections::HashMap<String, ForeignKeyInfo> =
            std::collections::HashMap::new();

        for row in row_stream {
            let constraint_name: &str = row
                .try_get(0)
                .map_err(|e| {
                    DbError::QueryError(format!("Failed to parse constraint name: {}", e))
                })?
                .ok_or_else(|| DbError::QueryError("Constraint name is null".to_string()))?;

            let table_name: &str = row
                .try_get(1)
                .map_err(|e| DbError::QueryError(format!("Failed to parse table name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Table name is null".to_string()))?;

            let schema_name: &str = row
                .try_get(2)
                .map_err(|e| DbError::QueryError(format!("Failed to parse schema name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Schema name is null".to_string()))?;

            let column_name: &str = row
                .try_get(3)
                .map_err(|e| DbError::QueryError(format!("Failed to parse column name: {}", e)))?
                .ok_or_else(|| DbError::QueryError("Column name is null".to_string()))?;

            let referenced_table_name: &str = row
                .try_get(4)
                .map_err(|e| {
                    DbError::QueryError(format!("Failed to parse referenced table name: {}", e))
                })?
                .ok_or_else(|| DbError::QueryError("Referenced table name is null".to_string()))?;

            let referenced_schema_name: &str = row
                .try_get(5)
                .map_err(|e| {
                    DbError::QueryError(format!("Failed to parse referenced schema name: {}", e))
                })?
                .ok_or_else(|| DbError::QueryError("Referenced schema name is null".to_string()))?;

            let referenced_column_name: &str = row
                .try_get(6)
                .map_err(|e| {
                    DbError::QueryError(format!("Failed to parse referenced column name: {}", e))
                })?
                .ok_or_else(|| DbError::QueryError("Referenced column name is null".to_string()))?;

            let on_delete: Option<&str> = row
                .try_get(7)
                .map_err(|e| DbError::QueryError(format!("Failed to parse on_delete: {}", e)))?;

            let on_update: Option<&str> = row
                .try_get(8)
                .map_err(|e| DbError::QueryError(format!("Failed to parse on_update: {}", e)))?;

            // Get or create ForeignKeyInfo
            let fk_info = fk_map
                .entry(constraint_name.to_string())
                .or_insert_with(|| ForeignKeyInfo {
                    name: constraint_name.to_string(),
                    table: table_name.to_string(),
                    schema: schema_name.to_string(),
                    columns: Vec::new(),
                    referenced_table: referenced_table_name.to_string(),
                    referenced_schema: referenced_schema_name.to_string(),
                    referenced_columns: Vec::new(),
                    on_delete: on_delete.map(|s| s.to_string()),
                    on_update: on_update.map(|s| s.to_string()),
                });

            // Add columns
            fk_info.columns.push(column_name.to_string());
            fk_info
                .referenced_columns
                .push(referenced_column_name.to_string());
        }

        Ok(fk_map.into_values().collect())
    }

    async fn close(&self) -> Result<(), DbError> {
        // Tiberius client doesn't need explicit close
        // Connection will be closed when dropped
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(ssl_mode: SslMode, require_tls: bool) -> ConnectionOptions {
        ConnectionOptions {
            host: "db.example.com".to_string(),
            port: 1433,
            username: "sa".to_string(),
            password: Some("secret".to_string()),
            database: Some("app".to_string()),
            timeout: Some(30),
            require_tls,
            ssl_mode,
            tls_server_name: None,
        }
    }

    #[test]
    fn encryption_follows_the_ssl_mode() {
        assert!(matches!(
            SqlServerDriver::encryption_for(&SslMode::Disable),
            (EncryptionLevel::NotSupported, false)
        ));
        assert!(matches!(
            SqlServerDriver::encryption_for(&SslMode::Prefer),
            (EncryptionLevel::Required, true)
        ));
        // Require must never trust an unverified certificate.
        assert!(matches!(
            SqlServerDriver::encryption_for(&SslMode::Require),
            (EncryptionLevel::Required, false)
        ));
        // `On` makes tiberius panic against a server without TLS.
        for mode in [SslMode::Disable, SslMode::Prefer, SslMode::Require] {
            assert!(!matches!(
                SqlServerDriver::encryption_for(&mode).0,
                EncryptionLevel::On
            ));
        }
    }

    #[test]
    fn only_a_failed_handshake_counts_as_a_tls_failure() {
        use tiberius::error::Error;
        assert!(SqlServerDriver::is_tls_failure(&Error::Tls("x".into())));
        assert!(SqlServerDriver::is_tls_failure(&Error::Io {
            kind: std::io::ErrorKind::UnexpectedEof,
            message: "closed".into(),
        }));
        assert!(!SqlServerDriver::is_tls_failure(&Error::Protocol(
            "x".into()
        )));
    }

    /// Through a tunnel the socket goes to the tunnel address and the
    /// certificate is checked against the real server name.
    #[test]
    fn a_tunnelled_connection_keeps_the_real_host_name_for_tls() {
        let mut o = opts(SslMode::Require, false);
        o.host = "127.0.0.1".to_string();
        o.port = 50123;
        o.tls_server_name = Some("db.example.com".to_string());
        let config = SqlServerDriver::build_config(&o, EncryptionLevel::Required, false).unwrap();
        assert_eq!(config.get_addr(), "db.example.com:50123");
        assert_eq!(SqlServerDriver::tcp_addr(&o, &config), "127.0.0.1:50123");

        // Without a tunnel both are the configured host.
        let o = opts(SslMode::Require, false);
        let config = SqlServerDriver::build_config(&o, EncryptionLevel::Required, false).unwrap();
        assert_eq!(config.get_addr(), "db.example.com:1433");
        assert_eq!(
            SqlServerDriver::tcp_addr(&o, &config),
            "db.example.com:1433"
        );
    }

    #[test]
    fn require_tls_overrides_the_profile_mode() {
        let mode = opts(SslMode::Disable, true).effective_ssl_mode();
        assert!(matches!(
            SqlServerDriver::encryption_for(&mode),
            (EncryptionLevel::Required, false)
        ));
    }

    #[test]
    fn config_needs_a_password() {
        let mut o = opts(SslMode::Disable, false);
        o.password = None;
        assert!(SqlServerDriver::build_config(&o, EncryptionLevel::NotSupported, false).is_err());
    }

    /// The metadata queries take names as bound parameters; nothing in this
    /// file may splice a name into a quoted T-SQL literal again.
    #[test]
    fn metadata_queries_do_not_interpolate_names() {
        let source = include_str!("sqlserver.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        let needle = ["'", "{}"].concat();
        assert!(
            !production.contains(&needle),
            "a name is interpolated inside a string literal"
        );
        assert!(TABLES_SQL.contains("@P1"));
    }
}
