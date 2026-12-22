//! The background service. It dials out to our server, reports that this machine is
//! alive and how it is doing, and serves sessions as far as the local switch allows.
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use shared::{
    Identity, VERSION,
    api::{Api, Login},
    creds::Desk,
    now, oversleeps, platform,
    policy::Policy,
    remote::{dial, text},
    telemetry::Sampler,
};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

use super::serve;

/// Sign-ins last 15 minutes. A socket needs one only while it is being opened.
const SIGN_IN: Duration = Duration::from_secs(600);
/// How often to look for changed credentials and settings.
const REFRESH: Duration = Duration::from_secs(600);
/// The server pings every 20 seconds; without a word for this long it is gone.
const QUIET: Duration = Duration::from_secs(75);

#[derive(Deserialize)]
struct Guest {
    member: String,
    label: String,
}

#[derive(Deserialize)]
struct Open {
    session: String,
    kind: String,
    args: Value,
    /// Seconds left, rather than a time of day: this machine's clock may be wrong.
    left: Option<i64>,
    from: Guest,
}

struct Live {
    cut: oneshot::Sender<&'static str>,
    /// By this machine's own clock.
    deadline: Option<i64>,
}

struct Shared {
    home: std::path::PathBuf,
    login: Login,
    sessions: Mutex<HashMap<String, Live>>,
    api: tokio::sync::Mutex<Option<(Arc<Api>, Instant)>>,
}

impl Shared {
    async fn api(&self) -> Result<Arc<Api>> {
        let mut slot = self.api.lock().await;
        if let Some((api, at)) = slot.as_ref()
            && at.elapsed() < SIGN_IN
        {
            return Ok(api.clone());
        }
        let api = Arc::new(self.login.connect().await?);
        *slot = Some((api.clone(), Instant::now()));
        Ok(api)
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<String, Live>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Cuts every session for which `reason` gives a reason.
    fn cut(&self, reason: impl Fn(&str, &Live) -> Option<&'static str>) {
        let mut sessions = self.sessions();
        let doomed: Vec<_> = sessions
            .iter()
            .filter_map(|(id, live)| Some((id.clone(), reason(id, live)?)))
            .collect();
        for (id, reason) in doomed {
            if let Some(live) = sessions.remove(&id) {
                let _ = live.cut.send(reason);
            }
        }
    }

    /// This machine's own word on its sessions, whatever the server does or fails to do.
    fn enforce(&self) {
        let open = Policy::read(&self.home).remote;
        let now = now();
        let late = |live: &Live| live.deadline.is_some_and(|at| at <= now) && !oversleeps("daemon");
        self.cut(|_, live| match () {
            _ if !open => Some("remote_off"),
            _ if late(live) => Some("expired"),
            _ => None,
        });
    }
}

fn begin(shared: &Arc<Shared>, open: Open, ssh_port: u16) {
    let (cut, cutting) = oneshot::channel();
    let deadline = open.left.map(|left| now() + left);
    let live = Live { cut, deadline };
    shared.sessions().insert(open.session.clone(), live);
    let shared = shared.clone();
    tokio::spawn(async move {
        let route = format!("remote/accept/{}", open.session);
        let dialed = async { dial(&shared.login, &*shared.api().await?, &route).await }.await;
        match dialed {
            Ok(ws) => {
                let guest = &open.from;
                eprintln!("{}：{}（{}）进来了", open.kind, guest.member, guest.label);
                serve::session(&open.kind, &open.args, ssh_port, &guest.member, ws, cutting).await;
            }
            Err(e) => eprintln!("会话没接上：{e:#}"),
        }
        shared.sessions().remove(&open.session);
    });
}

async fn link(shared: &Arc<Shared>) -> Result<()> {
    let ws = dial(&shared.login, &*shared.api().await?, "link").await?;
    let (mut tx, mut rx) = ws.split();
    eprintln!("连上服务器了");
    let mut sampler = Sampler::new().ok();
    let mut told = Value::Null;
    let mut every = tokio::time::interval(Duration::from_secs(1));
    let (mut ticks, mut heard) = (0u64, Instant::now());
    loop {
        tokio::select! {
            _ = every.tick() => {
                ensure!(heard.elapsed() < QUIET, "服务器没有声音了");
                let state = json!({"t":"state","version":VERSION,"platform":platform(),
                    "remote":Policy::read(&shared.home).remote,"sessions":shared.sessions().len()});
                if state != told {
                    tx.send(text(state.clone())).await?;
                    told = state;
                }
                // The first sample comes a second after the sampler, as load is measured
                // between two looks.
                if ticks % 15 == 1
                    && let Some(sample) = sampler.as_mut().and_then(|s| s.sample(&shared.home).ok())
                {
                    tx.send(text(json!({"t":"metrics","sample":sample}))).await?;
                }
                ticks += 1;
            }
            frame = rx.next() => {
                heard = Instant::now();
                let t = match frame {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None => bail!("服务器断开了"),
                    Some(Err(_)) => bail!("连接断了"),
                    _ => continue,
                };
                let v: Value = serde_json::from_str(&t)?;
                match v["t"].as_str() {
                    Some("open") => {
                        let Ok(open) = serde_json::from_value::<Open>(v) else { continue };
                        let policy = Policy::read(&shared.home);
                        if policy.remote {
                            begin(shared, open, policy.ssh_port.unwrap_or(22));
                        } else {
                            let session = open.session;
                            tx.send(text(json!({"t":"reject","session":session,"reason":"remote_off"})))
                                .await?;
                        }
                    }
                    // The server ended a session. It closes the socket as well, but that
                    // can go unnoticed for as long as a command does not read its input.
                    Some("close") => {
                        let reason = match v["reason"].as_str() {
                            Some("expired") => "expired",
                            _ => "revoked",
                        };
                        shared.cut(|id, _| (v["session"] == id).then_some(reason));
                    }
                    _ => {}
                }
            }
        }
    }
}

pub async fn run(home: &Path) -> Result<()> {
    Identity::read(home)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("daemon.lock"))?;
    lock.try_lock().context("后台服务已经在跑了")?;
    let shared = Arc::new(Shared {
        home: home.to_owned(),
        login: Login::Device(home.to_owned()),
        sessions: Default::default(),
        api: Default::default(),
    });
    // Apart from the link: the switch and the deadlines count even while it is down.
    let watch = shared.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            watch.enforce();
        }
    });
    // Changed settings and tokens arrive here before anything stumbles over the old ones.
    let desk = Desk::member(home.to_owned())?;
    tokio::spawn(async move {
        loop {
            let _ = desk.refresh().await;
            tokio::time::sleep(REFRESH).await;
        }
    });
    let mut backoff = 2;
    loop {
        let started = Instant::now();
        if let Err(e) = link(&shared).await {
            eprintln!("没连上服务器：{e:#}");
        }
        if started.elapsed() > Duration::from_secs(30) {
            backoff = 2;
        }
        let jitter = uuid::Uuid::new_v4().as_u128() % 1000;
        tokio::time::sleep(Duration::from_millis(backoff * 1000 + jitter as u64)).await;
        backoff = (backoff * 2).min(60);
    }
}
