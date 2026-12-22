//! Who may enter which machine, and the requests that lead there. Approving happens on
//! this host only; there is no route for it that members could reach.
use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::{Value, json};
use shared::now;

use super::{
    App,
    auth::{Actor, actor},
    board::{Step, announce},
    creds::{SERVER, max_minutes},
    db::*,
    host::admit,
};

/// How long a request waits for an answer.
const PATIENCE: i64 = 24 * 3600;

pub const APPROVAL: Error = Error(StatusCode::FORBIDDEN, "approval_required");

/// Somebody at the door: the server itself, or a member at one of their computers.
#[derive(Clone)]
pub enum Visitor {
    Server,
    Member(Actor),
}

impl Visitor {
    pub fn name(&self) -> &str {
        match self {
            Self::Server => SERVER,
            Self::Member(me) => &me.name,
        }
    }
}

/// On what basis a visitor was let in.
#[derive(Clone, Copy)]
pub struct Pass {
    pub grant: Option<i64>,
    /// Without one, the visit has no end of its own.
    pub until: Option<i64>,
}

const OPEN_DOOR: Pass = Pass {
    grant: None,
    until: None,
};

fn owner(db: &Connection, device: i64) -> Result<String> {
    Ok(db.query_row(
        "SELECT member FROM devices JOIN members ON name=member
         WHERE id=? AND active=1 AND enabled=1",
        [device],
        |r| r.get(0),
    )?)
}

/// The rules: the server enters any machine, a member their own, and anyone else's with
/// an approval that has not run out. The machine's own switch comes after all this.
pub fn enter(db: &Connection, visitor: &Visitor, device: i64) -> Result<Pass> {
    let owner = owner(db, device)?;
    let me = match visitor {
        Visitor::Server => return Ok(OPEN_DOOR),
        Visitor::Member(me) if me.name == owner => return Ok(OPEN_DOOR),
        Visitor::Member(me) => me,
    };
    db.query_row(
        "SELECT id,expires FROM grants WHERE requester=? AND device=? AND status='approved'
         AND expires>unixepoch() ORDER BY expires DESC LIMIT 1",
        params![me.name, device],
        |r| {
            Ok(Pass {
                grant: Some(r.get(0)?),
                until: Some(r.get(1)?),
            })
        },
    )
    .optional()?
    .ok_or(APPROVAL)
}

/// Whether a visit that has begun may go on.
pub fn still_welcome(db: &Connection, visitor: &Visitor, device: i64, pass: Pass) -> Result<bool> {
    if owner(db, device).is_err() {
        return Ok(false);
    }
    if let Visitor::Member(me) = visitor
        && owner(db, me.device).is_err()
    {
        return Ok(false);
    }
    let Some(grant) = pass.grant else {
        return Ok(true);
    };
    Ok(db.query_row(
        "SELECT status='approved' FROM grants WHERE id=?",
        [grant],
        |r| r.get(0),
    )?)
}

const REQUEST: &str = "SELECT g.id,g.requester,g.device,d.label,d.member,g.reason,g.minutes,
    CASE WHEN g.status='pending' AND g.expires<=unixepoch() THEN 'lapsed'
         WHEN g.status='approved' AND g.expires<=unixepoch() THEN 'expired'
         ELSE g.status END,
    g.created,g.decided,g.expires
    FROM grants g JOIN devices d ON d.id=g.device";

fn request(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id":r.get::<_,i64>(0)?,"requester":r.get::<_,String>(1)?,
        "device":r.get::<_,i64>(2)?,"label":r.get::<_,String>(3)?,"owner":r.get::<_,String>(4)?,
        "reason":r.get::<_,String>(5)?,"minutes":r.get::<_,i64>(6)?,"status":r.get::<_,String>(7)?,
        "created":r.get::<_,i64>(8)?,"decided":r.get::<_,Option<i64>>(9)?,"expires":r.get::<_,i64>(10)?,
    }))
}

fn one(db: &Connection, id: i64) -> Result<Value> {
    Ok(db.query_row(&format!("{REQUEST} WHERE g.id=?"), [id], request)?)
}

/// A member's own requests and those for their machines.
pub async fn mine(State(app): State<App>, h: HeaderMap) -> Data {
    app.db
        .run(move |db| {
            let me = actor(db, &h)?;
            let sql = format!(
                "{REQUEST} WHERE g.requester=?1 OR d.member=?1 ORDER BY g.id DESC LIMIT 50"
            );
            Ok(Json(json!(rows(db, &sql, [me.name], request)?)))
        })
        .await
}

pub async fn all(State(app): State<App>, h: HeaderMap) -> Data {
    admit(&app, &h)?;
    app.db
        .run(|db| {
            let sql = format!("{REQUEST} ORDER BY g.id DESC LIMIT 50");
            Ok(Json(json!(rows(db, &sql, [], request)?)))
        })
        .await
}

#[derive(Deserialize)]
pub struct Ask {
    device: i64,
    minutes: i64,
    reason: String,
}

pub async fn ask(State(app): State<App>, h: HeaderMap, Json(ask): Json<Ask>) -> Data {
    let made = app
        .db
        .run(move |db| {
            let me = actor(db, &h)?;
            // It is shown to others, on one line.
            let reason: String = ask.reason.split_whitespace().collect::<Vec<_>>().join(" ");
            if reason.is_empty() {
                return Err(Error(StatusCode::BAD_REQUEST, "no_reason"));
            }
            if reason.chars().count() > 300 || reason.chars().any(char::is_control) {
                return Err(BAD);
            }
            if owner(db, ask.device)? == me.name {
                return Err(Error(StatusCode::BAD_REQUEST, "own_device"));
            }
            within(db, ask.minutes)?;
            let waiting: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM grants WHERE requester=? AND device=?
                 AND status='pending' AND expires>unixepoch())",
                params![me.name, ask.device],
                |r| r.get(0),
            )?;
            if waiting {
                return Err(Error(StatusCode::CONFLICT, "already_pending"));
            }
            db.execute(
                "INSERT INTO grants(requester,device,reason,minutes,expires) VALUES(?,?,?,?,?)",
                params![me.name, ask.device, reason, ask.minutes, now() + PATIENCE],
            )?;
            let id = db.last_insert_rowid();
            audit(db, &me.name, "access_request", id)?;
            one(db, id)
        })
        .await?;
    announce(&app, Step::Asked, &made);
    Ok(Json(made))
}

fn within(db: &Connection, minutes: i64) -> Result<()> {
    match minutes {
        ..1 => Err(BAD),
        _ if minutes > max_minutes(db)? => Err(Error(StatusCode::BAD_REQUEST, "too_long")),
        _ => Ok(()),
    }
}

/// The requester takes it back, whether or not it was approved.
pub async fn cancel(State(app): State<App>, h: HeaderMap, Path(id): Path<i64>) -> Data {
    let ended = app
        .db
        .run(move |db| {
            let me = actor(db, &h)?;
            let mine: String =
                db.query_row("SELECT requester FROM grants WHERE id=?", [id], |r| {
                    r.get(0)
                })?;
            if mine != me.name {
                return Err(MISSING);
            }
            withdraw(db, id)?;
            audit(db, &me.name, "access_cancel", id)?;
            one(db, id)
        })
        .await?;
    let _ = app.changes.send(());
    announce(&app, Step::Cancelled, &ended);
    Ok(Json(ended))
}

fn withdraw(db: &Connection, id: i64) -> Result<()> {
    let changed = db.execute(
        "UPDATE grants SET status='revoked',decided=unixepoch()
         WHERE id=? AND status IN ('pending','approved') AND expires>unixepoch()",
        [id],
    )?;
    if changed == 0 { Err(CONFLICT) } else { Ok(()) }
}

#[derive(Deserialize)]
pub struct Terms {
    minutes: Option<i64>,
}

pub async fn decide(
    State(app): State<App>,
    h: HeaderMap,
    Path((id, decision)): Path<(i64, String)>,
    Json(terms): Json<Terms>,
) -> Data {
    admit(&app, &h)?;
    let action = decision.clone();
    let settled = app
        .db
        .run(move |db| {
            let before = one(db, id)?;
            match action.as_str() {
                "approve" | "deny" if before["status"] != "pending" => return Err(CONFLICT),
                "approve" => {
                    // Both may have changed while the request was waiting.
                    owner(db, before["device"].as_i64().unwrap_or_default())?;
                    let asked = before["minutes"].as_i64().unwrap_or_default();
                    let minutes = terms.minutes.unwrap_or(asked);
                    within(db, minutes)?;
                    db.execute(
                        "UPDATE grants SET status='approved',minutes=?1,decided=unixepoch(),
                         expires=unixepoch()+?1*60 WHERE id=?2",
                        [minutes, id],
                    )?;
                }
                "deny" => {
                    db.execute(
                        "UPDATE grants SET status='denied',decided=unixepoch() WHERE id=?",
                        [id],
                    )?;
                }
                "revoke" => {
                    withdraw(db, id)?;
                    // Out means out, also when an earlier approval is still running.
                    db.execute(
                        "UPDATE grants SET status='revoked',decided=unixepoch()
                         WHERE status='approved' AND expires>unixepoch() AND (requester,device)=
                            (SELECT requester,device FROM grants WHERE id=?)",
                        [id],
                    )?;
                }
                _ => return Err(MISSING),
            }
            audit(db, SERVER, &format!("access_{action}"), id)?;
            one(db, id)
        })
        .await?;
    let step = match decision.as_str() {
        "approve" => Step::Approved,
        "deny" => Step::Denied,
        _ => {
            let _ = app.changes.send(());
            Step::Revoked
        }
    };
    announce(&app, step, &settled);
    Ok(Json(settled))
}
