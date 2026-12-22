//! The links that machines keep open to us, and the sessions relayed over them. Nothing
//! here reaches into a machine: it opens every socket itself and may refuse any session.
use std::{collections::HashMap, sync::MutexGuard, time::Duration};

use axum::{
    Json,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::HeaderMap,
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use shared::{APP, now, oversleeps, remote::closed, telemetry::Metrics};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};
use uuid::Uuid;

use super::{
    App,
    access::{APPROVAL, Pass, Visitor, enter, still_welcome},
    auth::actor,
    city,
    db::*,
    host::admit,
};

/// Both ends say something at least every 25 seconds.
const SILENCE: Duration = Duration::from_secs(90);
/// How often an open session is checked against the database, which administrators'
/// commands may have changed directly.
const RECHECK: Duration = Duration::from_secs(5);

/// Ends the sessions it applies to.
#[derive(Clone)]
pub enum Kill {
    Grant(i64),
}

struct Link {
    tx: mpsc::Sender<String>,
    epoch: u64,
    remote: bool,
    sessions: u64,
}

/// What a machine last reported. Outlives its link.
#[derive(Clone, Default)]
pub struct Probe {
    pub seen: i64,
    pub metrics: Option<Metrics>,
}

type Arrival = std::result::Result<WebSocket, String>;

#[derive(Default)]
pub struct Hub {
    links: HashMap<i64, Link>,
    waiting: HashMap<String, (i64, oneshot::Sender<Arrival>)>,
    probes: HashMap<i64, Probe>,
    epoch: u64,
}

impl App {
    fn hub(&self) -> MutexGuard<'_, Hub> {
        self.hub.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn tell(&self, device: i64, frame: &Value) -> bool {
        let hub = self.hub();
        let link = hub.links.get(&device);
        link.is_some_and(|l| l.tx.try_send(frame.to_string()).is_ok())
    }
    fn heard(&self, device: i64) {
        self.hub().probes.entry(device).or_default().seen = now();
    }
}

/// A machine as everyone sees it.
pub struct Machine {
    pub id: i64,
    pub member: String,
    pub label: String,
    pub place: String,
    pub seen: i64,
    pub online: bool,
    pub metrics: Option<Metrics>,
    pub about: Value,
}

pub async fn machines(app: &App) -> Result<Vec<Machine>> {
    let mut machines = app
        .db
        .run(|db| {
            Ok(rows(
                db,
                "SELECT id,member,label,place,seen,version,platform FROM devices
                 JOIN members ON name=member WHERE active=1 AND enabled=1 ORDER BY id",
                [],
                |r| {
                    Ok(Machine {
                        id: r.get(0)?,
                        member: r.get(1)?,
                        label: r.get(2)?,
                        place: r.get(3)?,
                        seen: r.get(4)?,
                        online: false,
                        metrics: None,
                        about: json!({"version":r.get::<_,String>(5)?,
                            "platform":r.get::<_,String>(6)?}),
                    })
                },
            )?)
        })
        .await?;
    let hub = app.hub();
    for m in &mut machines {
        if let Some(probe) = hub.probes.get(&m.id) {
            m.seen = m.seen.max(probe.seen);
            m.metrics = probe.metrics.clone();
        }
        if let Some(link) = hub.links.get(&m.id) {
            m.online = true;
            m.about["remote"] = json!(link.remote);
            m.about["sessions"] = json!(link.sessions);
        }
    }
    Ok(machines)
}

async fn listed(app: &App, me: &str) -> Data {
    let list: Vec<_> = machines(app)
        .await?
        .into_iter()
        .map(|m| {
            json!({"id":m.id,"member":m.member,"mine":m.member == me,"label":m.label,
                "place":m.place,"seen":m.seen,"online":m.online,"metrics":m.metrics,
                "remote":m.about["remote"],"sessions":m.about["sessions"],
                "version":m.about["version"],"platform":m.about["platform"]})
        })
        .collect();
    Ok(Json(json!(list)))
}

pub async fn devices(State(app): State<App>, h: HeaderMap) -> Data {
    let me = app.db.run(move |db| actor(db, &h)).await?;
    listed(&app, &me.name).await
}

pub async fn host_devices(State(app): State<App>, h: HeaderMap) -> Data {
    admit(&app, &h)?;
    listed(&app, "").await
}

/// A machine's background service connects.
pub async fn link(
    State(app): State<App>,
    h: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response> {
    let headers = h.clone();
    let me = app.db.run(move |db| actor(db, &h)).await?;
    city::note(&app, me.device, &headers);
    Ok(upgrade
        .max_message_size(65536)
        .on_upgrade(async move |ws| serve(&app, me.device, ws).await))
}

async fn serve(app: &App, device: i64, mut ws: WebSocket) {
    let (tx, mut rx) = mpsc::channel(64);
    let epoch = {
        let mut hub = app.hub();
        hub.epoch += 1;
        let link = Link {
            tx,
            epoch: hub.epoch,
            remote: false,
            sessions: 0,
        };
        // A reconnect replaces the old link, whose loop ends as its sender is dropped.
        hub.links.insert(device, link);
        hub.epoch
    };
    app.heard(device);
    let mut tick = tokio::time::interval(Duration::from_secs(20));
    loop {
        let out = tokio::select! {
            _ = tick.tick() => {
                let silent = app.hub().probes.get(&device).map_or(0, |p| now() - p.seen);
                if silent > SILENCE.as_secs() as i64 || !matches!(note(app, device).await, Ok(true)) {
                    break;
                }
                Message::Ping(Default::default())
            }
            text = rx.recv() => match text {
                Some(text) => Message::Text(text.into()),
                None => break,
            },
            frame = ws.recv() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        app.heard(device);
                        if inbound(app, device, &text).await.is_err() { break }
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => app.heard(device),
                    _ => break,
                }
                continue;
            }
        };
        let sent = timeout(Duration::from_secs(5), ws.send(out)).await;
        if !matches!(sent, Ok(Ok(()))) {
            break;
        }
    }
    let _ = note(app, device).await;
    let mut hub = app.hub();
    if hub.links.get(&device).is_some_and(|l| l.epoch == epoch) {
        hub.links.remove(&device);
        hub.waiting.retain(|_, (target, _)| *target != device);
    }
}

/// Writes down the last heartbeat; answers whether the machine is still enrolled.
async fn note(app: &App, device: i64) -> Result<bool> {
    let seen = app.hub().probes.get(&device).map_or(0, |p| p.seen);
    app.db
        .run(move |db| {
            Ok(db.execute(
                "UPDATE devices SET seen=max(seen,?) WHERE id=? AND active=1
                 AND EXISTS(SELECT 1 FROM members WHERE name=member AND enabled=1)",
                [seen, device],
            )? == 1)
        })
        .await
}

/// Short, harmless text from a machine, or nothing.
fn short(v: &Value) -> String {
    v.as_str()
        .filter(|s| s.len() <= 40 && s.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or_default()
        .to_owned()
}

async fn inbound(app: &App, device: i64, text: &str) -> Result<()> {
    let v: Value = serde_json::from_str(text).map_err(|_| BAD)?;
    match v["t"].as_str() {
        Some("state") => {
            if let Some(link) = app.hub().links.get_mut(&device) {
                link.remote = v["remote"] == true;
                link.sessions = v["sessions"].as_u64().unwrap_or_default();
            }
            let (version, platform) = (short(&v["version"]), short(&v["platform"]));
            app.db
                .run(move |db| {
                    db.execute(
                        "UPDATE devices SET version=?,platform=? WHERE id=?",
                        params![version, platform, device],
                    )?;
                    Ok(())
                })
                .await?;
        }
        Some("metrics") => {
            let metrics: Metrics = serde_json::from_value(v["sample"].clone()).map_err(|_| BAD)?;
            app.hub().probes.entry(device).or_default().metrics = Some(metrics);
        }
        Some("reject") => {
            let session = v["session"].as_str().unwrap_or_default();
            let mut hub = app.hub();
            if hub.waiting.get(session).is_some_and(|w| w.0 == device)
                && let Some((_, tx)) = hub.waiting.remove(session)
            {
                let _ = tx.send(Err(short(&v["reason"])));
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Deserialize)]
struct Open {
    session: String,
    device: i64,
    kind: String,
    #[serde(default)]
    args: Value,
}

struct Session {
    id: String,
    visitor: Visitor,
    device: i64,
    pass: Pass,
}

pub async fn open(
    State(app): State<App>,
    h: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response> {
    let me = app.db.run(move |db| actor(db, &h)).await?;
    receive(app, Visitor::Member(me), upgrade)
}

pub async fn host_open(
    State(app): State<App>,
    h: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Result<Response> {
    admit(&app, &h)?;
    receive(app, Visitor::Server, upgrade)
}

/// The controlling side: hears what it wants, asks the machine, and joins the two.
fn receive(app: App, visitor: Visitor, upgrade: WebSocketUpgrade) -> Result<Response> {
    let slot = app.slots.clone().try_acquire_owned().map_err(|_| BUSY)?;
    Ok(upgrade
        .max_message_size(1 << 20)
        .on_upgrade(async move |mut ws| {
            let _slot = slot;
            let first = timeout(Duration::from_secs(10), ws.recv()).await;
            let Ok(Some(Ok(Message::Text(text)))) = first else {
                return;
            };
            let begun = match serde_json::from_str::<Open>(&text) {
                Ok(open) => begin(&app, visitor, open).await,
                Err(_) => Err("invalid_request".into()),
            };
            match begun {
                Ok((session, peer)) => {
                    let ready = json!({"t":"ready","until":session.pass.until}).to_string();
                    let outcome = match ws.send(Message::Text(ready.into())).await {
                        Ok(()) => relay(&app, &session, ws, peer).await,
                        Err(_) => "closed".into(),
                    };
                    finish(&app, &session.id, outcome).await;
                }
                Err(reason) => {
                    let text = json!({"t":"error","reason":reason}).to_string();
                    let _ = ws.send(Message::Text(text.into())).await;
                    let _ = ws.send(Message::Close(None)).await;
                }
            }
        }))
}

async fn begin(
    app: &App,
    visitor: Visitor,
    open: Open,
) -> std::result::Result<(Session, WebSocket), String> {
    let known = matches!(open.kind.as_str(), "exec" | "shell" | "tcp" | "ps");
    if !known || Uuid::parse_str(&open.session).is_err() || open.args.to_string().len() > 65536 {
        return Err("invalid_request".into());
    }
    let command = open.args["command"].as_str().unwrap_or_default();
    let summary: String = command.chars().take(200).collect();
    let (who, id, kind, device) = (
        visitor.clone(),
        open.session.clone(),
        open.kind.clone(),
        open.device,
    );
    let (pass, label) = app
        .db
        .run(move |db| {
            let pass = enter(db, &who, device)?;
            db.execute(
                "INSERT INTO remote_sessions(id,who,device,kind,summary) VALUES(?,?,?,?,?)",
                params![id, who.name(), device, kind, summary],
            )?;
            audit(db, who.name(), &format!("remote_{kind}"), device)?;
            let label = match who {
                Visitor::Server => "服务器".into(),
                Visitor::Member(me) => {
                    let sql = "SELECT label FROM devices WHERE id=?";
                    db.query_row(sql, [me.device], |r| r.get::<_, String>(0))?
                }
            };
            Ok((pass, label))
        })
        .await
        .map_err(|e| match e {
            APPROVAL => "approval_required",
            MISSING => "not_found",
            CONFLICT => "invalid_request",
            _ => "unavailable",
        })?;
    let session = Session {
        id: open.session,
        visitor,
        device,
        pass,
    };
    let left = pass.until.map(|until| until - now());
    let frame = json!({"t":"open","session":session.id,"kind":open.kind,"args":open.args,
        "until":pass.until,"left":left,
        "from":{"member":session.visitor.name(),"label":label}});
    let (tx, rx) = oneshot::channel();
    app.hub().waiting.insert(session.id.clone(), (device, tx));
    let arrival = match app.tell(device, &frame) {
        false => Err("offline".into()),
        true => match timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(arrival)) => arrival,
            _ => Err("no_answer".into()),
        },
    };
    app.hub().waiting.remove(&session.id);
    match arrival {
        Ok(ws) => Ok((session, ws)),
        Err(reason) => {
            finish(app, &session.id, reason.clone()).await;
            Err(reason)
        }
    }
}

async fn finish(app: &App, session: &str, outcome: String) {
    let session = session.to_owned();
    let _ = app
        .db
        .run(move |db| {
            db.execute(
                "UPDATE remote_sessions SET ended=unixepoch(),outcome=? WHERE id=?",
                params![outcome, session],
            )?;
            Ok(())
        })
        .await;
}

/// The controlled machine answers an `open` by dialing back for that one session.
pub async fn accept(
    State(app): State<App>,
    h: HeaderMap,
    Path(session): Path<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response> {
    let me = app.db.run(move |db| actor(db, &h)).await?;
    let tx = {
        let mut hub = app.hub();
        if hub.waiting.get(&session).is_none_or(|w| w.0 != me.device) {
            return Err(MISSING);
        }
        hub.waiting.remove(&session).ok_or(MISSING)?.1
    };
    Ok(upgrade
        .max_message_size(1 << 20)
        .on_upgrade(async move |ws| {
            let _ = tx.send(Ok(ws));
        }))
}

/// Why the machine ended the session, if this is its frame for that.
fn verdict(m: &Message) -> Option<String> {
    let Message::Text(text) = m else { return None };
    let v: Value = serde_json::from_str(text).ok()?;
    v[APP].as_str()?;
    Some(short(&v["reason"])).filter(|r| !r.is_empty())
}

/// Passes frames both ways until one side leaves or the visit has to end.
async fn relay(app: &App, session: &Session, a: WebSocket, b: WebSocket) -> String {
    let (mut atx, mut arx) = a.split();
    let (mut btx, mut brx) = b.split();
    // Two independent directions: a reader that stalls on one side must not stop the
    // other. Pings travel too, so that no part of a quiet connection looks dead.
    let forward = async {
        while let Ok(Some(Ok(m))) = timeout(SILENCE, arx.next()).await {
            let last = matches!(m, Message::Close(_));
            if last || (!matches!(m, Message::Pong(_)) && btx.send(m).await.is_err()) {
                break;
            }
        }
    };
    let backward = async {
        while let Some(Ok(m)) = brx.next().await {
            let reason = verdict(&m);
            let last = matches!(m, Message::Close(_));
            if last || (!matches!(m, Message::Pong(_)) && atx.send(m).await.is_err()) {
                break;
            }
            if reason.is_some() {
                return reason;
            }
        }
        None
    };
    let ended: std::result::Result<Option<String>, &str> = tokio::select! {
        _ = forward => Ok(None),
        reason = backward => Ok(reason),
        reason = guard(app, session) => Err(reason),
    };
    if let Err(reason) = ended {
        app.tell(
            session.device,
            &json!({"t":"close","session":session.id,"reason":reason}),
        );
        let text = Message::Text(closed(reason).to_string().into());
        let _ = timeout(Duration::from_secs(3), atx.send(text)).await;
    }
    // Wait for both to hang up: dropping a socket with unread input resets it, and can
    // lose the last frame that was passed on.
    let farewell = async {
        let _ = tokio::join!(atx.close(), btx.close());
        tokio::join!(
            async { while let Some(Ok(_)) = arx.next().await {} },
            async { while let Some(Ok(_)) = brx.next().await {} }
        )
    };
    let _ = timeout(Duration::from_secs(3), farewell).await;
    match ended {
        Ok(None) => "closed".into(),
        Ok(Some(reason)) => reason,
        Err(reason) => reason.into(),
    }
}

/// Returns once the session may no longer go on, with the reason.
async fn guard(app: &App, session: &Session) -> &'static str {
    let mut kills = app.kills.subscribe();
    let mut recheck = tokio::time::interval(RECHECK);
    let limit = async {
        match session.pass.until {
            Some(until) if !oversleeps("server") => {
                let left = (until - now()).max(0) as u64;
                tokio::time::sleep(Duration::from_secs(left)).await
            }
            _ => std::future::pending().await,
        }
    };
    tokio::pin!(limit);
    loop {
        tokio::select! {
            _ = &mut limit => return "expired",
            kill = kills.recv() => match kill {
                Ok(Kill::Grant(id)) if session.pass.grant == Some(id) => return "revoked",
                // Missed some: the check below will tell.
                _ => {}
            },
            _ = recheck.tick() => {
                let (visitor, device, pass) =
                    (session.visitor.clone(), session.device, session.pass);
                let welcome = app
                    .db
                    .run(move |db| still_welcome(db, &visitor, device, pass))
                    .await;
                if matches!(welcome, Ok(false)) {
                    return "revoked";
                }
            }
        }
    }
}
