//! In-memory SQLite-backed `/internal/admin/d1/*` Unix-socket mock server for service unit tests.

use super::WorkerdTransport;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use tokio::net::UnixListener;

type MockD1Store = Arc<Mutex<BTreeMap<String, Connection>>>;

const ERROR_HEADER: &str = "x-open-compute-error-code";
const D1_DATABASE_HEADER: &str = "x-open-compute-d1-database";
const D1_SIZE_AFTER_HEADER: &str = "x-open-compute-d1-size-after";
const D1_NUM_STATEMENTS_HEADER: &str = "x-open-compute-d1-num-statements";
const D1_IMPORT_SESSION_HEADER: &str = "x-open-compute-d1-import-session";
const IMPORT_SESSIONS_TABLE: &str = "__open_compute_d1_import_sessions";
const IMPORT_SESSIONS_DDL: &str = "\
    CREATE TABLE IF NOT EXISTS __open_compute_d1_import_sessions (\
      session_id TEXT PRIMARY KEY, \
      num_queries INTEGER NOT NULL, \
      duration_ms REAL NOT NULL, \
      rows_read INTEGER NOT NULL, \
      rows_written INTEGER NOT NULL, \
      size_after INTEGER NOT NULL\
    )";

/// Spawn a faithful in-memory SQLite `/internal/admin/d1/*` mock server and return a bound `WorkerdTransport`.
pub(crate) async fn spawn_mock_d1_admin_transport() -> (tempfile::TempDir, WorkerdTransport) {
    let store: MockD1Store = Arc::new(Mutex::new(BTreeMap::new()));
    let app = Router::new()
        .route("/internal/admin/d1/query", post(query))
        .route("/internal/admin/d1/raw", post(query))
        .route("/internal/admin/d1/export", post(export_db))
        .route("/internal/admin/d1/import", post(import_db))
        .route("/internal/admin/d1/restore", post(restore_db))
        .route("/internal/admin/d1/stats", post(stats_db))
        .route("/internal/admin/d1/delete", post(delete_db))
        .with_state(store);
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let socket = dir.path().join("d1-admin.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (dir, WorkerdTransport::for_test_endpoint(&socket))
}

fn with_db<T>(store: &MockD1Store, name: &str, f: impl FnOnce(&mut Connection) -> T) -> T {
    let mut guard = store.lock().unwrap();
    let conn = guard
        .entry(name.to_owned())
        .or_insert_with(|| Connection::open_in_memory().unwrap());
    f(conn)
}

fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    let mut resp = (
        status,
        axum::Json(json!({ "error": { "code": code, "message": message } })),
    )
        .into_response();
    resp.headers_mut().insert(
        HeaderName::from_static(ERROR_HEADER),
        HeaderValue::from_str(code).unwrap(),
    );
    resp
}

fn db_size(conn: &Connection) -> u64 {
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap_or(0);
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap_or(4096);
    u64::try_from(page_count.saturating_mul(page_size)).unwrap_or(0)
}

fn user_table_count(conn: &Connection) -> u64 {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%' \
             AND name != ?1",
            [IMPORT_SESSIONS_TABLE],
            |row| row.get(0),
        )
        .unwrap_or(0);
    u64::try_from(count).unwrap_or(0)
}

fn json_to_sql(value: &Value) -> Result<SqlValue, String> {
    match value {
        Value::Null => Ok(SqlValue::Null),
        Value::Bool(b) => Ok(SqlValue::Integer(i64::from(*b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(SqlValue::Integer(i))
            } else if let Some(f) = n.as_f64().filter(|v| v.is_finite()) {
                Ok(SqlValue::Real(f))
            } else {
                Err("invalid numeric parameter".to_owned())
            }
        }
        Value::String(s) => Ok(SqlValue::Text(s.clone())),
        Value::Array(items) => {
            let mut bytes = Vec::with_capacity(items.len());
            for item in items {
                let b = item
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| "invalid blob byte".to_owned())?;
                bytes.push(b);
            }
            Ok(SqlValue::Blob(bytes))
        }
        Value::Object(_) => Err("object parameter unsupported".to_owned()),
    }
}

fn sql_to_json(value: rusqlite::types::ValueRef<'_>) -> Value {
    match value {
        rusqlite::types::ValueRef::Null => Value::Null,
        rusqlite::types::ValueRef::Integer(i) => Value::from(i),
        rusqlite::types::ValueRef::Real(f) => {
            serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
        }
        rusqlite::types::ValueRef::Text(bytes) => {
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
        rusqlite::types::ValueRef::Blob(bytes) => {
            Value::Array(bytes.iter().copied().map(Value::from).collect())
        }
    }
}

fn split_sql_statements(sql: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut begin_depth: usize = 0;

    while let Some(ch) = chars.next() {
        if in_line_comment {
            current.push(ch);
            if ch == '\n' {
                in_line_comment = false;
            }
            continue;
        }
        if in_block_comment {
            current.push(ch);
            if ch == '*' && chars.peek() == Some(&'/') {
                current.push(chars.next().unwrap());
                in_block_comment = false;
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    current.push(chars.next().unwrap());
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        if in_double {
            current.push(ch);
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    current.push(chars.next().unwrap());
                } else {
                    in_double = false;
                }
            }
            continue;
        }
        if ch == '-' && chars.peek() == Some(&'-') {
            current.push(ch);
            current.push(chars.next().unwrap());
            in_line_comment = true;
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'*') {
            current.push(ch);
            current.push(chars.next().unwrap());
            in_block_comment = true;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            current.push(ch);
            continue;
        }
        if ch == '"' {
            in_double = true;
            current.push(ch);
            continue;
        }
        if ch == ';' && begin_depth == 0 {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                statements.push(trimmed.to_owned());
            }
            current.clear();
            continue;
        }
        current.push(ch);
        if !ch.is_ascii_alphanumeric() && ch != '_' {
            let upper = current.to_ascii_uppercase();
            let tokens: Vec<&str> = upper
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .filter(|t| !t.is_empty())
                .collect();
            if let Some(&last) = tokens.last() {
                if last == "BEGIN" && tokens.contains(&"TRIGGER") {
                    begin_depth = begin_depth.saturating_add(1);
                } else if last == "END" && begin_depth > 0 {
                    begin_depth -= 1;
                }
            }
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        statements.push(trimmed.to_owned());
    }
    statements
}

fn is_tx_control(stmt: &str) -> bool {
    let upper = stmt.trim().to_ascii_uppercase();
    upper.starts_with("BEGIN")
        || upper == "COMMIT"
        || upper == "COMMIT TRANSACTION"
        || upper == "END"
        || upper == "END TRANSACTION"
        || upper == "ROLLBACK"
        || upper == "ROLLBACK TRANSACTION"
}

fn exec_statement(conn: &Connection, sql: &str, params: &[SqlValue]) -> Result<Value, String> {
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let readonly = stmt.readonly();
    let columns: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let mut rows_out = Vec::new();
    let changes: u64;
    let last_row_id: i64;
    if columns.is_empty() {
        let count = stmt
            .execute(params_from_iter(params.iter()))
            .map_err(|e| e.to_string())?;
        changes = u64::try_from(count).unwrap_or(0);
        last_row_id = conn.last_insert_rowid();
    } else {
        let mut rows = stmt
            .query(params_from_iter(params.iter()))
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let mut vals = Vec::with_capacity(columns.len());
            for idx in 0..columns.len() {
                vals.push(sql_to_json(row.get_ref_unwrap(idx)));
            }
            rows_out.push(vals);
        }
        changes = if readonly { 0 } else { conn.changes() };
        last_row_id = conn.last_insert_rowid();
    }
    let rows_read = u64::try_from(rows_out.len()).unwrap_or(0);
    let size_after = db_size(conn);
    Ok(json!({
        "columns": columns,
        "rows": rows_out,
        "meta": {
            "duration": 0.1,
            "size_after": size_after,
            "rows_read": rows_read,
            "rows_written": changes,
            "last_row_id": last_row_id,
            "changed_db": !readonly,
            "changes": changes,
            "served_by_primary": true,
            "timings": { "sql_duration_ms": 0.1 },
            "total_attempts": 1
        }
    }))
}

async fn query(State(store): State<MockD1Store>, axum::Json(body): axum::Json<Value>) -> Response {
    let db = body["database"].as_str().unwrap_or_default();
    let Some(statements) = body["statements"].as_array() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "D1_INVALID_BATCH",
            "missing statements",
        );
    };
    if statements.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "D1_SQL_INVALID",
            "empty statements",
        );
    }
    let result = with_db(&store, db, |conn| {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        let mut results = Vec::new();
        for item in statements {
            let sql = item["sql"].as_str().unwrap_or_default();
            let raw_params = item["params"].as_array().cloned().unwrap_or_default();
            let mut sql_params = Vec::with_capacity(raw_params.len());
            for param in &raw_params {
                match json_to_sql(param) {
                    Ok(val) => sql_params.push(val),
                    Err(err) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        return Err(err);
                    }
                }
            }
            let parts = if sql_params.is_empty() {
                split_sql_statements(sql)
            } else {
                vec![sql.to_owned()]
            };
            if parts.is_empty() {
                let _ = conn.execute_batch("ROLLBACK");
                return Err("empty SQL statement".to_owned());
            }
            for part in parts {
                match exec_statement(conn, &part, &sql_params) {
                    Ok(res) => results.push(res),
                    Err(err) => {
                        let _ = conn.execute_batch("ROLLBACK");
                        return Err(err);
                    }
                }
            }
        }
        conn.execute_batch("COMMIT").map_err(|e| e.to_string())?;
        Ok(results)
    });
    match result {
        Ok(results) => axum::Json(json!({ "results": results })).into_response(),
        Err(msg) => error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", &msg),
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn format_sql_literal(value: rusqlite::types::ValueRef<'_>) -> String {
    match value {
        rusqlite::types::ValueRef::Null => "NULL".to_owned(),
        rusqlite::types::ValueRef::Integer(i) => i.to_string(),
        rusqlite::types::ValueRef::Real(f) => format!("{f:?}"),
        rusqlite::types::ValueRef::Text(bytes) => {
            let s = String::from_utf8_lossy(bytes);
            format!("'{}'", s.replace('\'', "''"))
        }
        rusqlite::types::ValueRef::Blob(bytes) => format!("X'{}'", hex::encode_upper(bytes)),
    }
}

fn dump_sqlite(
    conn: &Connection,
    no_schema: bool,
    no_data: bool,
    tables: &BTreeSet<String>,
) -> Result<(String, u64), String> {
    let mut out = String::from("PRAGMA defer_foreign_keys=TRUE;\n");
    let mut num_statements = 1_u64;

    let mut stmt = conn
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_master \
             WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%' \
             AND name != ?1 AND tbl_name != ?1 \
             ORDER BY CASE type WHEN 'table' THEN 1 WHEN 'index' THEN 2 WHEN 'view' THEN 3 WHEN 'trigger' THEN 4 ELSE 5 END, rowid",
        )
        .map_err(|e| e.to_string())?;
    let objects: Vec<(String, String, String, String)> = stmt
        .query_map([IMPORT_SESSIONS_TABLE], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;

    for (kind, name, tbl_name, sql) in &objects {
        if !tables.is_empty() && !tables.contains(tbl_name) {
            continue;
        }
        if kind == "table" && !no_schema {
            out.push_str(sql);
            out.push_str(";\n");
            num_statements += 1;
        }
        if kind == "table" && !no_data {
            let mut select = conn
                .prepare(&format!("SELECT * FROM {}", quote_ident(name)))
                .map_err(|e| e.to_string())?;
            let col_count = select.column_count();
            let mut rows = select.query([]).map_err(|e| e.to_string())?;
            while let Some(row) = rows.next().map_err(|e| e.to_string())? {
                let mut vals = Vec::with_capacity(col_count);
                for idx in 0..col_count {
                    vals.push(format_sql_literal(row.get_ref_unwrap(idx)));
                }
                out.push_str(&format!(
                    "INSERT INTO {} VALUES({});\n",
                    quote_ident(name),
                    vals.join(",")
                ));
                num_statements += 1;
            }
        }
    }
    if !no_schema {
        for (kind, _name, tbl_name, sql) in &objects {
            if kind == "table" {
                continue;
            }
            if !tables.is_empty() && !tables.contains(tbl_name) {
                continue;
            }
            out.push_str(sql);
            out.push_str(";\n");
            num_statements += 1;
        }
    }
    Ok((out, num_statements))
}

async fn export_db(
    State(store): State<MockD1Store>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let db = body["database"].as_str().unwrap_or_default();
    let no_schema = body["no_schema"].as_bool().unwrap_or(false);
    let no_data = body["no_data"].as_bool().unwrap_or(false);
    let tables: BTreeSet<String> = body["tables"].as_array().map_or_default(|arr| {
        arr.iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    });

    let result = with_db(&store, db, |conn| {
        let (sql, count) = dump_sqlite(conn, no_schema, no_data, &tables)?;
        Ok::<_, String>((sql, count, db_size(conn)))
    });
    match result {
        Ok((sql, count, size)) => {
            let mut resp = (StatusCode::OK, sql).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/sql; charset=utf-8"),
            );
            resp.headers_mut().insert(
                HeaderName::from_static(D1_SIZE_AFTER_HEADER),
                HeaderValue::from_str(&size.to_string()).unwrap(),
            );
            resp.headers_mut().insert(
                HeaderName::from_static(D1_NUM_STATEMENTS_HEADER),
                HeaderValue::from_str(&count.to_string()).unwrap(),
            );
            resp
        }
        Err(msg) => error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", &msg),
    }
}

fn parse_import_session_header(
    headers: &axum::http::HeaderMap,
) -> Result<Option<String>, Response> {
    let Some(value) = headers.get(D1_IMPORT_SESSION_HEADER) else {
        return Ok(None);
    };
    let text = value.to_str().map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            "D1_SQL_INVALID",
            "invalid D1 import session id",
        )
    })?;
    if text.is_empty() || text.len() > 128 || text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "D1_SQL_INVALID",
            "invalid D1 import session id",
        ));
    }
    Ok(Some(text.to_owned()))
}

async fn read_sql_request(
    request: Request,
) -> Result<(String, String, bool, bool, Option<u64>, Option<String>), Response> {
    let is_json = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let header_db = request
        .headers()
        .get(D1_DATABASE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let header_max = request
        .headers()
        .get("x-open-compute-d1-max-database-bytes")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let import_session_id = parse_import_session_header(request.headers())?;
    let bytes = to_bytes(request.into_body(), 64 * 1024 * 1024)
        .await
        .map_err(|_| {
            error_response(StatusCode::PAYLOAD_TOO_LARGE, "D1_LIMIT_ERROR", "too large")
        })?;
    if is_json {
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", "bad json"))?;
        let db = body["database"].as_str().unwrap_or_default().to_owned();
        let sql = body["sql"].as_str().unwrap_or_default().to_owned();
        let capture_previous = body["capture_previous"].as_bool().unwrap_or(false);
        let capture_result = body["capture_result"].as_bool().unwrap_or(false);
        let max_db_bytes = body["max_database_bytes"].as_u64();
        Ok((
            db,
            sql,
            capture_previous,
            capture_result,
            max_db_bytes,
            import_session_id,
        ))
    } else {
        let db = header_db.ok_or_else(|| {
            error_response(
                StatusCode::BAD_REQUEST,
                "D1_SQL_INVALID",
                "missing database header",
            )
        })?;
        let sql = String::from_utf8(bytes.to_vec()).map_err(|_| {
            error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", "invalid utf8")
        })?;
        Ok((db, sql, false, false, header_max, import_session_id))
    }
}

fn drop_all_user_objects(conn: &Connection) -> Result<u64, String> {
    let mut dropped = 0_u64;
    for kind in ["view", "trigger", "index", "table"] {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = ?1 \
                 AND sql IS NOT NULL AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '_cf_%' \
                 AND name != ?2 AND tbl_name != ?2",
            )
            .map_err(|e| e.to_string())?;
        let names: Vec<String> = stmt
            .query_map([kind, IMPORT_SESSIONS_TABLE], |row| row.get(0))
            .map_err(|e| e.to_string())?
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        for name in names {
            let keyword = kind.to_ascii_uppercase();
            conn.execute_batch(&format!("DROP {keyword} IF EXISTS {}", quote_ident(&name)))
                .map_err(|e| e.to_string())?;
            dropped += 1;
        }
    }
    let has_seq: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='sqlite_sequence'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_seq > 0 {
        let _ = conn.execute_batch("DELETE FROM sqlite_sequence");
    }
    Ok(dropped)
}

async fn import_db(State(store): State<MockD1Store>, request: Request) -> Response {
    let (db, sql, _, _, max_db_bytes, import_session_id) = match read_sql_request(request).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let statements: Vec<String> = split_sql_statements(&sql)
        .into_iter()
        .filter(|s| !is_tx_control(s))
        .collect();
    let result = with_db(&store, &db, |conn| {
        if let Some(session_id) = import_session_id.as_deref() {
            conn.execute_batch(IMPORT_SESSIONS_DDL)
                .map_err(|e| e.to_string())?;
            if let Ok(existing) = conn.query_row(
                "SELECT num_queries, duration_ms, rows_read, rows_written, size_after \
                 FROM __open_compute_d1_import_sessions WHERE session_id = ?1",
                [session_id],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, u64>(2)?,
                        row.get::<_, u64>(3)?,
                        row.get::<_, u64>(4)?,
                    ))
                },
            ) {
                return Ok::<_, String>((
                    existing.0, existing.1, existing.2, existing.3, existing.4,
                ));
            }
        }
        conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        let mut num_queries = 0_u64;
        let mut rows_written = 0_u64;
        for stmt in &statements {
            if let Err(err) = conn.execute_batch(stmt) {
                let _ = conn.execute_batch("ROLLBACK; PRAGMA foreign_keys = ON");
                return Err(err.to_string());
            }
            num_queries += 1;
            rows_written = rows_written.saturating_add(conn.changes());
        }
        let size_after = db_size(conn);
        if let Some(session_id) = import_session_id.as_deref()
            && let Err(err) = conn.execute(
                "INSERT INTO __open_compute_d1_import_sessions \
                 (session_id, num_queries, duration_ms, rows_read, rows_written, size_after) \
                 VALUES (?1, ?2, 0.1, 0, ?3, ?4)",
                rusqlite::params![session_id, num_queries, rows_written, size_after],
            )
        {
            let _ = conn.execute_batch("ROLLBACK; PRAGMA foreign_keys = ON");
            return Err(err.to_string());
        }
        conn.execute_batch("COMMIT; PRAGMA foreign_keys = ON")
            .map_err(|e| e.to_string())?;
        Ok::<_, String>((num_queries, 0.1, 0, rows_written, size_after))
    });
    match result {
        Ok((num_queries, duration_ms, rows_read, rows_written, size_after)) => {
            if max_db_bytes.is_some_and(|limit| size_after > limit) {
                return error_response(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "D1_DATABASE_FULL",
                    "database exceeds max_database_bytes limit",
                );
            }
            axum::Json(json!({
                "num_queries": num_queries,
                "duration_ms": duration_ms,
                "rows_read": rows_read,
                "rows_written": rows_written,
                "size_after": size_after
            }))
            .into_response()
        }
        Err(msg) => error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", &msg),
    }
}

async fn restore_db(State(store): State<MockD1Store>, request: Request) -> Response {
    let (db, sql, capture_previous, capture_result, max_db_bytes, _) =
        match read_sql_request(request).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };
    let statements: Vec<String> = split_sql_statements(&sql)
        .into_iter()
        .filter(|s| !is_tx_control(s))
        .collect();
    let result = with_db(&store, &db, |conn| {
        let previous = if capture_previous {
            let (prev_sql, prev_count) = dump_sqlite(conn, false, false, &BTreeSet::new())?;
            Some((prev_sql, db_size(conn), prev_count))
        } else {
            None
        };
        conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        if let Err(err) = drop_all_user_objects(conn) {
            let _ = conn.execute_batch("ROLLBACK; PRAGMA foreign_keys = ON");
            return Err(err);
        }
        for stmt in &statements {
            if let Err(err) = conn.execute_batch(stmt) {
                let _ = conn.execute_batch("ROLLBACK; PRAGMA foreign_keys = ON");
                return Err(err.to_string());
            }
        }
        conn.execute_batch("COMMIT; PRAGMA foreign_keys = ON")
            .map_err(|e| e.to_string())?;
        let size_after = db_size(conn);
        let num_tables = user_table_count(conn);
        let result_dump = if capture_result {
            Some(dump_sqlite(conn, false, false, &BTreeSet::new())?)
        } else {
            None
        };
        Ok::<_, String>((size_after, num_tables, previous, result_dump))
    });
    match result {
        Ok((size_after, num_tables, previous, result_dump)) => {
            if max_db_bytes.is_some_and(|limit| size_after > limit) {
                return error_response(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "D1_DATABASE_FULL",
                    "database exceeds max_database_bytes limit",
                );
            }
            let mut body = json!({
                "success": true,
                "size_after": size_after,
                "num_tables": num_tables
            });
            if let Some((prev_sql, prev_size, prev_count)) = previous {
                body["previous_sql"] = Value::String(prev_sql);
                body["previous_size_after"] = Value::from(prev_size);
                body["previous_num_statements"] = Value::from(prev_count);
            }
            if let Some((res_sql, res_count)) = result_dump {
                body["result_sql"] = Value::String(res_sql);
                body["result_num_statements"] = Value::from(res_count);
            }
            axum::Json(body).into_response()
        }
        Err(msg) => error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", &msg),
    }
}

async fn stats_db(
    State(store): State<MockD1Store>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let db = body["database"].as_str().unwrap_or_default();
    let (num_tables, file_size) =
        with_db(&store, db, |conn| (user_table_count(conn), db_size(conn)));
    axum::Json(json!({ "num_tables": num_tables, "file_size": file_size })).into_response()
}

async fn delete_db(
    State(store): State<MockD1Store>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let db = body["database"].as_str().unwrap_or_default();
    let result = with_db(&store, db, |conn| {
        conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN IMMEDIATE")
            .map_err(|e| e.to_string())?;
        let dropped = drop_all_user_objects(conn)?;
        conn.execute_batch("COMMIT; PRAGMA foreign_keys = ON")
            .map_err(|e| e.to_string())?;
        Ok::<_, String>(dropped)
    });
    match result {
        Ok(deleted_objects) => axum::Json(json!({
            "success": true,
            "deleted_objects": deleted_objects
        }))
        .into_response(),
        Err(msg) => error_response(StatusCode::BAD_REQUEST, "D1_SQL_INVALID", &msg),
    }
}
