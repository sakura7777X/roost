//! Enrolling computers and signing them in with their own keys.
use std::{collections::HashMap, sync::Mutex};

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
};
use ring::{
    hmac,
    signature::{ED25519, UnparsedPublicKey},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use serde_json::json;
use shared::{decode, digest, now, signing_input, slug};
use uuid::Uuid;

use super::{App, creds, db::*};

const SESSION: i64 = 15 * 60;
/// How long a challenge may be answered.
const ANSWER: i64 = 60;

pub fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// The computer behind a request, and whose it is.
#[derive(Clone)]
pub struct Actor {
    pub name: String,
    pub device: i64,
}

pub fn bearer(h: &HeaderMap) -> Option<&str> {
    h.get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
}

pub fn actor(db: &Connection, h: &HeaderMap) -> Result<Actor> {
    db.query_row(
        "SELECT m.name,d.id FROM sessions s JOIN devices d ON d.id=s.device
         JOIN members m ON m.name=d.member
         WHERE s.hash=? AND s.expires>unixepoch() AND d.active=1 AND m.enabled=1",
        [digest(bearer(h).ok_or(AUTH)?)],
        |r| {
            Ok(Actor {
                name: r.get(0)?,
                device: r.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or(AUTH)
}

/// Challenges are signed rather than stored, so that strangers asking for them cannot
/// use up anything. Only answered ones are remembered, until they would lapse anyway.
pub struct Challenges {
    key: hmac::Key,
    used: Mutex<HashMap<String, i64>>,
}

impl Default for Challenges {
    fn default() -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret().as_bytes()),
            used: Default::default(),
        }
    }
}

impl Challenges {
    fn issue(&self, device: i64) -> String {
        let body = format!("{device}.{}.{}", now(), Uuid::new_v4().simple());
        let seal = hmac::sign(&self.key, body.as_bytes());
        format!("{body}.{}", hex::encode(seal))
    }
    fn accept(&self, device: i64, nonce: &str) -> Result<()> {
        let (body, seal) = nonce.rsplit_once('.').ok_or(AUTH)?;
        let seal = hex::decode(seal).map_err(|_| AUTH)?;
        hmac::verify(&self.key, body.as_bytes(), &seal).map_err(|_| AUTH)?;
        let mut parts = body.split('.').map(str::parse::<i64>);
        let (Some(Ok(asked)), Some(Ok(at))) = (parts.next(), parts.next()) else {
            return Err(AUTH);
        };
        if asked != device || at + ANSWER < now() {
            return Err(AUTH);
        }
        let mut used = self.used.lock().map_err(|_| INTERNAL)?;
        used.retain(|_, at| *at + ANSWER >= now());
        match used.insert(nonce.into(), at) {
            Some(_) => Err(AUTH),
            None => Ok(()),
        }
    }
}

#[derive(Deserialize)]
pub struct Enrollment {
    invite: String,
    label: String,
    key: String,
    version: String,
}

pub async fn enroll(State(app): State<App>, Json(req): Json<Enrollment>) -> Data {
    app.db
        .run(move |db| {
            // An error below rolls everything back, so a refused name costs no invitation.
            let member = invited(db, &digest(req.invite.trim()))?;
            let device = register(db, &member, req.label.trim(), &req.key, &req.version)?;
            let creds = creds::member(db, &member)?;
            Ok(Json(json!({"device":device,"creds":creds})))
        })
        .await
}

fn invited(db: &Connection, hash: &str) -> Result<String> {
    let member = db
        .query_row(
            "SELECT name FROM invites JOIN members ON name=member
             WHERE hash=? AND expires>unixepoch() AND enabled=1",
            [hash],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(AUTH)?;
    db.execute(
        "DELETE FROM invites WHERE hash=? OR expires<=unixepoch()",
        [hash],
    )?;
    Ok(member)
}

fn register(db: &Connection, member: &str, label: &str, key: &str, version: &str) -> Result<i64> {
    let name = slug(label);
    let usable = (1..=60).contains(&label.chars().count())
        && !label.chars().any(char::is_control)
        && name.chars().any(|c| c != '-')
        // A bare number would be taken for a device id.
        && name.parse::<i64>().is_err();
    if !usable || version.len() > 40 || !decode(key).is_ok_and(|k| k.len() == 32) {
        return Err(BAD);
    }
    // Two computers answering to one name would send people into the wrong machine.
    let labels = rows(db, "SELECT label FROM devices WHERE active=1", [], |r| {
        r.get::<_, String>(0)
    })?;
    if labels.iter().any(|l| slug(l) == name) {
        return Err(Error(StatusCode::CONFLICT, "label_taken"));
    }
    db.execute(
        "INSERT INTO devices(member,label,key,version) VALUES(?,?,?,?)",
        params![member, label, key, version],
    )?;
    let id = db.last_insert_rowid();
    audit(db, member, "enroll", id)?;
    Ok(id)
}

#[derive(Deserialize)]
pub struct Knock {
    device: i64,
}

pub async fn challenge(State(app): State<App>, Json(req): Json<Knock>) -> Data {
    Ok(Json(json!({"nonce":app.challenges.issue(req.device)})))
}

#[derive(Deserialize)]
pub struct Answer {
    device: i64,
    nonce: String,
    signature: String,
    version: String,
}

pub async fn login(State(app): State<App>, Json(req): Json<Answer>) -> Data {
    if req.version.len() > 40 {
        return Err(BAD);
    }
    let input = signing_input(&app.site, req.device, &req.nonce);
    app.db
        .clone()
        .run(move |db| {
            verify(db, req.device, &input, &req.signature)?;
            app.challenges.accept(req.device, &req.nonce)?;
            db.execute(
                "UPDATE devices SET version=? WHERE id=?",
                params![req.version, req.device],
            )?;
            let token = secret();
            db.execute("DELETE FROM sessions WHERE expires<=unixepoch()", [])?;
            db.execute(
                "INSERT INTO sessions(hash,device,expires) VALUES(?,?,unixepoch()+?)",
                params![digest(&token), req.device, SESSION],
            )?;
            Ok(Json(json!({"token":token})))
        })
        .await
}

fn verify(db: &Connection, device: i64, input: &str, signature: &str) -> Result<()> {
    let key: String = db
        .query_row(
            "SELECT key FROM devices JOIN members ON name=member
             WHERE id=? AND active=1 AND enabled=1",
            [device],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(AUTH)?;
    UnparsedPublicKey::new(&ED25519, decode(&key).map_err(|_| AUTH)?)
        .verify(input.as_bytes(), &decode(signature).map_err(|_| AUTH)?)
        .map_err(|_| AUTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_challenge_works_once_for_one_device() {
        let c = Challenges::default();
        let nonce = c.issue(7);
        assert_eq!(c.accept(8, &nonce), Err(AUTH));
        assert_eq!(c.accept(7, &nonce), Ok(()));
        assert_eq!(c.accept(7, &nonce), Err(AUTH));
        // Another server's, a forged one, and an old one.
        assert_eq!(c.accept(7, &Challenges::default().issue(7)), Err(AUTH));
        assert_eq!(c.accept(7, "7.9999999999.x.00"), Err(AUTH));
        let old = format!("7.{}.x", now() - ANSWER - 1);
        let seal = hex::encode(hmac::sign(&c.key, old.as_bytes()));
        assert_eq!(c.accept(7, &format!("{old}.{seal}")), Err(AUTH));
    }
}
