use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::ensure;
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rusqlite::{Connection, OptionalExtension, Params, Row, TransactionBehavior, params};
use serde_json::{Value, json};
use shared::APP;

pub type Result<T> = std::result::Result<T, Error>;
pub type Data = Result<Json<Value>>;

/// An HTTP status and a short reason. The programs turn the reason into words.
#[derive(Debug, PartialEq, Eq)]
pub struct Error(pub StatusCode, pub &'static str);

pub const AUTH: Error = Error(StatusCode::UNAUTHORIZED, "authentication_required");
pub const MISSING: Error = Error(StatusCode::NOT_FOUND, "not_found");
pub const BAD: Error = Error(StatusCode::BAD_REQUEST, "invalid_input");
pub const CONFLICT: Error = Error(StatusCode::CONFLICT, "state_changed");
pub const BUSY: Error = Error(StatusCode::TOO_MANY_REQUESTS, "busy");
pub const INTERNAL: Error = Error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");

impl std::error::Error for Error {}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode::*;
        match e.sqlite_error_code() {
            Some(ConstraintViolation) => CONFLICT,
            Some(DatabaseBusy | DatabaseLocked) => BUSY,
            _ if matches!(e, rusqlite::Error::QueryReturnedNoRows) => MISSING,
            _ => {
                eprintln!("database: {e}");
                INTERNAL
            }
        }
    }
}

pub fn open(data: &Path, create: bool) -> anyhow::Result<Connection> {
    let path = data.join(format!("{APP}.sqlite"));
    ensure!(
        create != path.is_file(),
        "{}",
        match create {
            true => "这个数据目录里已经有数据库了",
            false => "这个数据目录里还没有数据库，先运行 init",
        }
    );
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
    )?;
    if create {
        conn.execute_batch(include_str!("schema.sql"))?;
    }
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    ensure!(version == 1, "数据库版本不认识");
    Ok(conn)
}

#[derive(Clone)]
pub struct Db(pub Arc<Mutex<Connection>>);

impl Db {
    /// Runs in one transaction, which an error rolls back. Never hold one over network I/O.
    pub async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = db.lock().map_err(|_| INTERNAL)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = f(&tx)?;
            tx.commit()?;
            Ok(result)
        })
        .await
        .map_err(|_| INTERNAL)?
    }
}

pub fn rows<T>(
    db: &Connection,
    sql: &str,
    args: impl Params,
    f: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    db.prepare(sql)?.query_map(args, f)?.collect()
}

pub fn audit(
    db: &Connection,
    actor: &str,
    action: &str,
    target: impl ToString,
) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO audit(actor,action,target) VALUES(?,?,?)",
        params![actor, action, target.to_string()],
    )?;
    Ok(())
}

pub fn setting(db: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    db.query_row("SELECT value FROM settings WHERE key=?", [key], |r| {
        r.get(0)
    })
    .optional()
}

pub fn set(db: &Connection, key: &str, value: impl ToString) -> rusqlite::Result<()> {
    db.execute(
        "INSERT INTO settings(key,value) VALUES(?1,?2)
         ON CONFLICT(key) DO UPDATE SET value=?2",
        params![key, value.to_string()],
    )?;
    Ok(())
}
