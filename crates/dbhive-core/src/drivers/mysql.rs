//! MySQL Database Driver Implementation
//!
//! This module provides a MySQL driver that implements the DatabaseDriver trait
//! for connecting to and interacting with MySQL databases using the mysql_async crate.

use async_trait::async_trait;
use mysql_async::prelude::*;
use mysql_async::{Conn, DriverError, OptsBuilder, Pool, SslOpts};
use std::sync::Arc;

use crate::drivers::{
    ConnectionOptions, DatabaseDriver, QueryResult, TransactionFailure, MAX_RESULT_ROWS,
};
use crate::models::{
    ColumnInfo, DatabaseInfo, DbError, ForeignKeyInfo, IndexInfo, SchemaInfo, SslMode, TableInfo,
    TableSchema,
};

pub struct MysqlDriver {
    /// Connection pool backing all queries (PERF-07).
    ///
    /// Every call checks a connection out of the pool instead of serializing
    /// on a single shared `Conn`, so a long-running user query no longer
    /// blocks metadata work (autocomplete, schema browsing, activity
    /// polling). The pool is built with `db_name`, so every pooled connection
    /// starts in the profile's database; `current_database` is the
    /// connect-time database used by parameterized metadata queries and does
    /// not depend on per-connection session state.
    pool: Arc<Pool>,
    current_database: String,
}

impl MysqlDriver {
    fn map_mysql_error(err: mysql_async::Error) -> DbError {
        DbError::QueryError(err.to_string())
    }

    /// TLS options for a connection, or `None` for a plaintext one.
    ///
    /// `Require` verifies the certificate and host name. `Prefer` does not:
    /// it already accepts plaintext (see `connect`), so verification would
    /// add no protection and would lock out self-signed servers.
    ///
    /// Through an SSH tunnel the TCP connection goes to the tunnel's local
    /// address, so the certificate is checked against the server's real name
    /// (`tls_server_name`) instead.
    fn ssl_opts_for(opts: &ConnectionOptions) -> Option<SslOpts> {
        let ssl_opts = match opts.effective_ssl_mode() {
            SslMode::Disable => return None,
            SslMode::Prefer => SslOpts::default()
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true),
            SslMode::Require => SslOpts::default(),
        };
        Some(match &opts.tls_server_name {
            Some(name) if !name.is_empty() => {
                ssl_opts.with_danger_tls_hostname_override(Some(name.clone()))
            }
            _ => ssl_opts,
        })
    }

    /// Check a connection out of the pool for one call (PERF-07).
    async fn get_conn(&self) -> Result<Conn, DbError> {
        self.pool
            .get_conn()
            .await
            .map_err(|e| DbError::ConnectionError(format!("Failed to get connection: {}", e)))
    }
}

#[async_trait]
impl DatabaseDriver for MysqlDriver {
    fn quote_identifier(&self, ident: &str) -> String {
        // MySQL/MariaDB quote identifiers with backticks; an embedded backtick
        // is escaped by doubling it.
        format!("`{}`", ident.replace('`', "``"))
    }

    fn escape_string_literal(&self, value: &str) -> String {
        // MySQL treats backslash as an escape character inside string
        // literals, so escape it in addition to doubling single quotes.
        value.replace('\\', "\\\\").replace('\'', "''")
    }

    async fn connect(opts: ConnectionOptions) -> Result<Self, DbError>
    where
        Self: Sized,
    {
        let host = &opts.host;
        let port = opts.port;
        let user = &opts.username;
        let password = opts.password.as_deref().unwrap_or("");
        let database = opts.database.as_deref().unwrap_or("mysql");

        let mode = opts.effective_ssl_mode();
        let ssl_opts = Self::ssl_opts_for(&opts);

        let mut opts_builder = OptsBuilder::default()
            .ip_or_hostname(host)
            .tcp_port(port)
            .user(Some(user))
            .pass(Some(password))
            .db_name(Some(database))
            .max_allowed_packet(Some(1073741824)); // 1GB: needed for large mysqldump imports

        // mysql_async, once connected to a loopback address, asks the server
        // for its Unix socket path and reconnects through that path. Through
        // an SSH tunnel the address is loopback but the server is remote:
        // the path is the remote machine's, and if a local MySQL happens to
        // listen on the same path the driver would end up talking to the
        // wrong server, unencrypted. Stay on the tunnel.
        if opts.tls_server_name.is_some() {
            opts_builder = opts_builder.prefer_socket(false);
        }

        let mut pool = Pool::new(opts_builder.clone().ssl_opts(ssl_opts.clone()));

        // Validate that we can actually establish a connection now, so
        // `connect()` still fails fast on bad credentials. The connection is
        // returned to the pool on drop.
        match pool.get_conn().await {
            Ok(_) => {}
            // mysql_async has no "encrypt if available" mode: with SslOpts
            // set it fails with this error when the server does not offer
            // TLS. For Prefer that is the one case where plaintext is
            // allowed, so reconnect without TLS. Require never gets here.
            Err(mysql_async::Error::Driver(DriverError::NoClientSslFlagFromServer))
                if ssl_opts.is_some() && mode == SslMode::Prefer =>
            {
                let _ = pool.disconnect().await;
                pool = Pool::new(opts_builder.ssl_opts(None::<SslOpts>));
                let _ = pool.get_conn().await.map_err(Self::map_mysql_error)?;
            }
            Err(e) => return Err(Self::map_mysql_error(e)),
        }

        Ok(Self {
            pool: Arc::new(pool),
            current_database: database.to_string(),
        })
    }

    async fn execute_query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let mut conn = self.get_conn().await?;

        let mut result = conn.query_iter(sql).await.map_err(Self::map_mysql_error)?;

        // Capture columns before consuming rows (must be read before iteration)
        let maybe_columns = result.columns();

        if let Some(columns) = maybe_columns {
            let column_names: Vec<String> = columns
                .iter()
                .map(|col| col.name_str().to_string())
                .collect();

            let mut rows_data = Vec::new();

            while let Some(row) = result.next().await.map_err(Self::map_mysql_error)? {
                let mut values = Vec::new();
                for i in 0..column_names.len() {
                    let value: mysql_async::Value = row.get(i).unwrap_or(mysql_async::Value::NULL);
                    values.push(Self::mysql_value_to_json(value));
                }
                rows_data.push(values);

                // Enforce the row cap inside the fetch loop so an unbounded
                // SELECT never materializes the full result set (PERF-03).
                // One extra row past the cap lets the caller flag truncation;
                // drop_result() below skips the remaining rows on the wire.
                if rows_data.len() > MAX_RESULT_ROWS {
                    break;
                }
            }

            // REQUIRED: release the connection back to a clean protocol state.
            // Without this, mysql_async leaves the connection's state machine mid-stream
            // and every subsequent query on this connection fails with "Connection closed".
            result.drop_result().await.map_err(Self::map_mysql_error)?;

            Ok(QueryResult::with_data(column_names, rows_data))
        } else {
            // DML statement (INSERT, UPDATE, DELETE, SET, etc.)
            let affected_rows = result.affected_rows();

            // REQUIRED: same reason as above: must always call drop_result()
            result.drop_result().await.map_err(Self::map_mysql_error)?;

            Ok(QueryResult::with_affected(affected_rows))
        }
    }

    fn supports_transactions(&self) -> bool {
        true
    }

    async fn execute_transaction(
        &self,
        statements: &[String],
    ) -> Result<Vec<u64>, TransactionFailure> {
        let mut conn = self
            .get_conn()
            .await
            .map_err(|error| TransactionFailure { index: 0, error })?;
        // One checked-out connection for the whole transaction.
        let mut tx = conn
            .start_transaction(mysql_async::TxOpts::default())
            .await
            .map_err(|e| TransactionFailure {
                index: 0,
                error: DbError::QueryError(format!("Failed to start a transaction: {}", e)),
            })?;
        let mut affected = Vec::with_capacity(statements.len());
        for (index, sql) in statements.iter().enumerate() {
            match tx.query_drop(sql.as_str()).await {
                Ok(()) => affected.push(tx.affected_rows()),
                Err(e) => {
                    let _ = tx.rollback().await;
                    return Err(TransactionFailure {
                        index,
                        error: Self::map_mysql_error(e),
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
        let mut conn = self.get_conn().await?;

        let databases: Vec<String> = conn
            .query("SHOW DATABASES")
            .await
            .map_err(Self::map_mysql_error)?;

        Ok(databases
            .into_iter()
            .map(|name| DatabaseInfo {
                name,
                owner: None,
                size: None,
            })
            .collect())
    }

    async fn get_schemas(&self, _database: &str) -> Result<Vec<SchemaInfo>, DbError> {
        // MySQL doesn't have schemas like PostgreSQL
        // Databases are essentially schemas in MySQL
        // Return the current database as the only schema
        Ok(vec![SchemaInfo {
            name: self.current_database.clone(),
            database: self.current_database.clone(),
        }])
    }

    async fn get_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        let mut conn = self.get_conn().await?;
        // The argument is the database: MySQL qualifies a table as
        // `database.table`, and an empty one means the connection's own.
        let database = if schema.is_empty() {
            self.current_database.as_str()
        } else {
            schema
        };

        // Use parameterized query to prevent SQL injection
        let query = r#"
            SELECT TABLE_NAME, TABLE_TYPE, TABLE_ROWS, TABLE_COMMENT
            FROM information_schema.TABLES
            WHERE TABLE_SCHEMA = ?
            ORDER BY TABLE_NAME
        "#;

        let rows: Vec<(String, String, Option<u64>, Option<String>)> = conn
            .exec(query, (database,))
            .await
            .map_err(Self::map_mysql_error)?;

        Ok(rows
            .into_iter()
            .map(|(name, table_type, row_count, _comment)| TableInfo {
                schema: database.to_string(),
                name,
                table_type,
                row_count,
            })
            .collect())
    }

    async fn test_connection(&self) -> Result<(), DbError> {
        let mut conn = self.get_conn().await?;
        conn.ping().await.map_err(Self::map_mysql_error)?;
        Ok(())
    }

    async fn get_table_schema(
        &self,
        schema: &str,
        table_name: &str,
    ) -> Result<TableSchema, DbError> {
        let mut conn = self.get_conn().await?;
        // Like `get_tables`: the argument is the table's database.
        let database = if schema.is_empty() {
            self.current_database.as_str()
        } else {
            schema
        };

        // Get column information using parameterized query
        let column_query = r#"
            SELECT
                COLUMN_NAME,
                COLUMN_TYPE,
                IS_NULLABLE,
                COLUMN_DEFAULT,
                COLUMN_KEY,
                EXTRA
            FROM information_schema.COLUMNS
            WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
            ORDER BY ORDINAL_POSITION
        "#;

        let column_rows: Vec<(String, String, String, Option<String>, String, String)> = conn
            .exec(column_query, (database, table_name))
            .await
            .map_err(Self::map_mysql_error)?;

        let columns: Vec<ColumnInfo> = column_rows
            .into_iter()
            .map(
                |(name, column_type, is_nullable, default_value, column_key, extra)| {
                    let is_auto_increment = extra.to_lowercase().contains("auto_increment");

                    ColumnInfo {
                        name,
                        data_type: column_type,
                        nullable: is_nullable == "YES",
                        default_value,
                        is_primary_key: column_key == "PRI",
                        is_auto_increment,
                    }
                },
            )
            .collect();

        // Get index information using parameterized query
        let index_query = r#"
            SELECT
                INDEX_NAME,
                NON_UNIQUE,
                COLUMN_NAME
            FROM information_schema.STATISTICS
            WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ?
            ORDER BY INDEX_NAME, SEQ_IN_INDEX
        "#;

        let index_rows: Vec<(String, i64, String)> = conn
            .exec(index_query, (database, table_name))
            .await
            .map_err(Self::map_mysql_error)?;

        // Group columns by index name
        let mut indexes_map: std::collections::HashMap<String, (bool, Vec<String>)> =
            std::collections::HashMap::new();

        for (index_name, non_unique, column_name) in index_rows {
            let is_unique = non_unique == 0;
            indexes_map
                .entry(index_name)
                .or_insert((is_unique, Vec::new()))
                .1
                .push(column_name);
        }

        let indexes: Vec<IndexInfo> = indexes_map
            .into_iter()
            .map(|(name, (is_unique, columns))| {
                let is_primary = name == "PRIMARY";
                IndexInfo {
                    name,
                    columns,
                    is_unique,
                    is_primary,
                }
            })
            .collect();

        Ok(TableSchema {
            table: TableInfo {
                name: table_name.to_string(),
                schema: database.to_string(),
                row_count: None,
                table_type: "TABLE".to_string(),
            },
            columns,
            indexes,
        })
    }

    async fn get_foreign_keys(&self, schema: &str) -> Result<Vec<ForeignKeyInfo>, DbError> {
        let query = r#"
            SELECT
                kcu.CONSTRAINT_NAME as name,
                kcu.TABLE_NAME as `table`,
                kcu.TABLE_SCHEMA as `schema`,
                kcu.COLUMN_NAME as column_name,
                kcu.REFERENCED_TABLE_NAME as referenced_table,
                kcu.REFERENCED_TABLE_SCHEMA as referenced_schema,
                kcu.REFERENCED_COLUMN_NAME as referenced_column,
                rc.UPDATE_RULE as on_update,
                rc.DELETE_RULE as on_delete
            FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu
            JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS rc
                ON kcu.CONSTRAINT_NAME = rc.CONSTRAINT_NAME
                AND kcu.TABLE_SCHEMA = rc.CONSTRAINT_SCHEMA
            WHERE kcu.REFERENCED_TABLE_NAME IS NOT NULL
                AND kcu.TABLE_SCHEMA = ?
            ORDER BY kcu.TABLE_NAME, kcu.CONSTRAINT_NAME, kcu.ORDINAL_POSITION
        "#;

        let mut conn = self.get_conn().await?;

        let rows: Vec<(
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            String,
        )> = conn
            .exec(query, (schema,))
            .await
            .map_err(|e| DbError::QueryError(format!("Failed to fetch foreign keys: {}", e)))?;

        // Group foreign keys by constraint name (for composite foreign keys)
        use std::collections::HashMap;
        let mut fk_map: HashMap<String, (ForeignKeyInfo, Vec<String>, Vec<String>)> =
            HashMap::new();

        for (
            fk_name,
            table,
            schema,
            column,
            ref_table,
            ref_schema,
            ref_column,
            on_update,
            on_delete,
        ) in rows
        {
            fk_map
                .entry(fk_name.clone())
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
                        on_delete: Some(on_delete),
                        on_update: Some(on_update),
                    };
                    (fk, vec![column], vec![ref_column])
                });
        }

        // Convert HashMap to Vec, filling in the columns
        let foreign_keys: Vec<ForeignKeyInfo> = fk_map
            .into_iter()
            .map(|(_, (mut fk, cols, ref_cols))| {
                fk.columns = cols;
                fk.referenced_columns = ref_cols;
                fk
            })
            .collect();

        Ok(foreign_keys)
    }

    async fn close(&self) -> Result<(), DbError> {
        // MySQL connection pool will clean up automatically on drop
        Ok(())
    }
}

impl MysqlDriver {
    fn mysql_value_to_json(value: mysql_async::Value) -> serde_json::Value {
        use mysql_async::Value;
        match value {
            Value::NULL => serde_json::Value::Null,
            Value::Bytes(b) => {
                // Try to convert bytes to UTF-8 string
                match String::from_utf8(b.clone()) {
                    Ok(s) => serde_json::Value::String(s),
                    Err(_) => {
                        // If not valid UTF-8, encode as base64 or hex
                        serde_json::Value::String(format!("0x{}", hex::encode(b)))
                    }
                }
            }
            Value::Int(i) => serde_json::json!(i),
            Value::UInt(u) => serde_json::json!(u),
            Value::Float(f) => serde_json::Number::from_f64(f as f64)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Value::Double(d) => serde_json::Number::from_f64(d)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Value::Date(year, month, day, hour, min, sec, _micro) => {
                // Format as ISO 8601 datetime
                serde_json::Value::String(format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                    year, month, day, hour, min, sec
                ))
            }
            Value::Time(is_negative, days, hours, minutes, seconds, _micro) => {
                let sign = if is_negative { "-" } else { "" };
                let total_hours = days * 24 + hours as u32;
                serde_json::Value::String(format!(
                    "{}{:02}:{:02}:{:02}",
                    sign, total_hours, minutes, seconds
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(ssl_mode: SslMode, tls_server_name: Option<&str>) -> ConnectionOptions {
        ConnectionOptions {
            host: "127.0.0.1".to_string(),
            port: 3306,
            username: "root".to_string(),
            password: None,
            database: None,
            timeout: None,
            require_tls: false,
            ssl_mode,
            tls_server_name: tls_server_name.map(str::to_string),
        }
    }

    #[test]
    fn ssl_opts_follow_the_ssl_mode() {
        assert!(MysqlDriver::ssl_opts_for(&opts(SslMode::Disable, None)).is_none());

        let prefer = MysqlDriver::ssl_opts_for(&opts(SslMode::Prefer, None)).unwrap();
        assert!(prefer.accept_invalid_certs());
        assert!(prefer.skip_domain_validation());
        assert_eq!(prefer.tls_hostname_override(), None);

        // Require must verify the certificate and the host name.
        let require = MysqlDriver::ssl_opts_for(&opts(SslMode::Require, None)).unwrap();
        assert!(!require.accept_invalid_certs());
        assert!(!require.skip_domain_validation());
        assert_eq!(require.tls_hostname_override(), None);
    }

    /// Through a tunnel the certificate is checked against the real server
    /// name, not the tunnel's loopback address.
    #[test]
    fn a_tunnelled_connection_verifies_against_the_real_host_name() {
        let require =
            MysqlDriver::ssl_opts_for(&opts(SslMode::Require, Some("db.example.com"))).unwrap();
        assert_eq!(require.tls_hostname_override(), Some("db.example.com"));
        assert!(!require.skip_domain_validation());

        assert!(
            MysqlDriver::ssl_opts_for(&opts(SslMode::Disable, Some("db.example.com"))).is_none()
        );
    }
}
