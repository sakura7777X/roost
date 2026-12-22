//! The controlling side of a session on another machine: commands, SSH tunnels and the
//! process list. Terminals build on it in `terminal.rs`. Members and the server itself
//! use the same code; they only knock at different doors.
use std::{
    io::Read,
    sync::OnceLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use reqwest::{Client, redirect::Policy};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::{Role, WebSocketConfig},
    },
};
use uuid::Uuid;

use crate::{
    APP,
    api::{self, Api, Login},
    slug,
};

pub type Socket = WebSocketStream<reqwest::Upgraded>;
pub type Tx = SplitSink<Socket, Message>;
pub type Rx = SplitStream<Socket>;

/// Silence longer than this could be mistaken for a dead connection along the way.
pub const BEAT: Duration = Duration::from_secs(25);

/// WebSockets travel over the same HTTPS port and proxy as every other request.
fn sockets(login: &Login) -> &'static Client {
    static WIDE: OnceLock<Client> = OnceLock::new();
    static LOCAL: OnceLock<Client> = OnceLock::new();
    let build = |local: bool| {
        let client = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .http1_only();
        let client = if local { client.no_proxy() } else { client };
        client.build().expect("TLS backend")
    };
    match login {
        Login::Device(_) => WIDE.get_or_init(|| build(false)),
        Login::Host(_) => LOCAL.get_or_init(|| build(true)),
    }
}

pub async fn dial(login: &Login, api: &Api, route: &str) -> Result<Socket> {
    let key = STANDARD.encode(Uuid::new_v4().as_bytes());
    let request = sockets(login)
        .get(format!("{}/{route}", api.base))
        .bearer_auth(&api.token)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", key);
    let wait = Duration::from_secs(25);
    let response = tokio::time::timeout(wait, api::send(request, "连接服务器"))
        .await
        .context("服务器没有回应")??;
    ensure!(
        response.status().as_u16() == 101,
        "服务器前面的代理不支持 WebSocket"
    );
    // No frame in the protocol comes near this; a server cannot make us buffer more.
    let limits = WebSocketConfig::default()
        .max_message_size(Some(2 << 20))
        .max_frame_size(Some(2 << 20));
    let stream = response.upgrade().await.ok().context("连接服务器失败")?;
    Ok(WebSocketStream::from_raw_socket(stream, Role::Client, Some(limits)).await)
}

pub fn text(v: Value) -> Message {
    Message::Text(v.to_string().into())
}

/// The last frame of a session that was ended rather than finished.
pub fn closed(reason: &str) -> Value {
    json!({APP:"closed","reason":reason})
}

/// Why a session was refused or ended, in words.
pub fn explain(reason: &str) -> String {
    match reason {
        "approval_required" => {
            format!("进这台机器要先申请：{APP} access request <设备> --minutes 60 --reason \"...\"")
        }
        "offline" => "这台机器不在线（后台服务没连上）".into(),
        "no_answer" => "这台机器没有回应".into(),
        "remote_off" => "这台机器的本机开关关着，不接受远程访问".into(),
        "ssh_unavailable" => "这台机器上没有开 SSH 服务".into(),
        "expired" => "许可到期，会话已断开".into(),
        "revoked" => "许可被撤销，会话已断开".into(),
        "not_found" => "没有这台机器".into(),
        "cannot_start" => "命令启动不了（目录不存在？）".into(),
        "busy" => "服务器上的会话太多了，稍后再试".into(),
        other => format!("对方拒绝了：{other}"),
    }
}

/// Fails if this frame says that the session was cut or went wrong.
fn verdict(v: &Value) -> Result<()> {
    let reason = match v[APP].as_str() {
        Some(_) => v["reason"].as_str(),
        None => v["error"].as_str(),
    };
    match reason {
        Some(reason) => bail!("{}", explain(reason)),
        None => Ok(()),
    }
}

/// `roost-<name>`, a device id, a device name, or a member who has just one computer.
pub fn resolve(devices: &Value, target: &str) -> Result<i64> {
    let prefix = format!("{APP}-");
    let target = target.strip_prefix(&prefix).unwrap_or(target);
    let devices: Vec<_> = devices.as_array().into_iter().flatten().collect();
    if let Ok(id) = target.parse::<i64>() {
        ensure!(devices.iter().any(|d| d["id"] == id), "没有 {id} 号设备");
        return Ok(id);
    }
    let wanted = slug(target);
    for key in ["label", "member"] {
        let found: Vec<_> = devices
            .iter()
            .filter(|d| d[key].as_str().is_some_and(|s| slug(s) == wanted))
            .collect();
        match found[..] {
            [] => {}
            [one] => return one["id"].as_i64().context("服务器的回答不完整"),
            _ => bail!("{target} 有好几台机器，请用设备名或设备号（见 {APP} devices）"),
        }
    }
    bail!("没有叫 {target} 的机器（见 {APP} devices）")
}

pub struct Remote {
    login: Login,
    pub api: Api,
}

impl Remote {
    pub async fn new(login: Login) -> Result<Self> {
        let api = login.connect().await?;
        Ok(Self { login, api })
    }

    pub async fn devices(&self) -> Result<Value> {
        Ok(self.api.get("devices", "查设备").await?)
    }

    pub async fn find(&self, target: &str) -> Result<i64> {
        resolve(&self.devices().await?, target)
    }

    /// Asks to be let in, and waits for the machine itself to answer.
    pub async fn open(&self, device: i64, kind: &str, args: Value) -> Result<(Tx, Rx)> {
        let mut ws = dial(&self.login, &self.api, "remote/open").await?;
        let session = Uuid::new_v4().to_string();
        ws.send(text(
            json!({"session":session,"device":device,"kind":kind,"args":args}),
        ))
        .await?;
        match ws.next().await {
            Some(Ok(Message::Text(t))) => {
                let v: Value = serde_json::from_str(&t)?;
                let reason = v["reason"].as_str().unwrap_or("refused");
                ensure!(v["t"] == "ready", "{}", explain(reason));
                Ok(ws.split())
            }
            _ => bail!("服务器没有答复就断开了"),
        }
    }

    /// A question with a single answer.
    pub async fn ask(&self, device: i64, kind: &str) -> Result<Value> {
        let (_tx, mut rx) = self.open(device, kind, json!({})).await?;
        while let Some(message) = rx.next().await {
            if let Message::Text(t) = message? {
                let v: Value = serde_json::from_str(&t)?;
                verdict(&v)?;
                return Ok(v);
            }
        }
        bail!("那台机器没有回答就断开了")
    }

    /// SSH's `ProxyCommand`: nothing but the tunnel's bytes may reach stdout.
    pub async fn proxy(&self, device: i64) -> Result<()> {
        let (mut tx, mut rx) = self.open(device, "tcp", json!({})).await?;
        let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
        // Whoever closes stdin may still be waiting for the last bytes, or for the reason.
        let linger = Duration::from_secs(5);
        match pump(&mut tx, &mut rx, stdin, stdout, linger).await? {
            Some(v) => verdict(&v),
            None => Ok(()),
        }
    }

    /// Runs one command. `sink` receives stdout (1) and stderr (2) as they arrive.
    pub async fn exec(
        &self,
        device: i64,
        args: Value,
        forward_stdin: bool,
        mut sink: impl FnMut(u8, &[u8]) -> Result<()>,
    ) -> Result<Outcome> {
        const GONE: &str = "命令还没结束，连接就断了";
        let (mut tx, mut rx) = self.open(device, "exec", args).await?;
        let (keys, mut typed) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
        if forward_stdin {
            // A plain thread: a pending read must not keep the program from exiting.
            std::thread::spawn(move || {
                let mut buf = [0u8; 16384];
                let mut stdin = std::io::stdin().lock();
                while let Ok(n) = stdin.read(&mut buf) {
                    // An empty chunk tells the other side that input has ended.
                    if keys.blocking_send(buf[..n].to_vec()).is_err() || n == 0 {
                        break;
                    }
                }
            });
        } else {
            tx.send(text(json!({"eof":true}))).await?;
        }
        let mut beat = tokio::time::interval(BEAT);
        let mut interrupted: Option<Instant> = None;
        loop {
            tokio::select! {
                message = rx.next() => match message.context(GONE)?.context(GONE)? {
                    Message::Binary(b) if b.len() > 1 => sink(b[0], &b[1..])?,
                    Message::Text(t) => {
                        let v: Value = serde_json::from_str(&t)?;
                        verdict(&v)?;
                        return Ok(Outcome {
                            exit: v["exit"].as_i64(),
                            timed_out: v["timeout"] == true,
                        });
                    }
                    Message::Close(_) => bail!(GONE),
                    _ => {}
                },
                Some(data) = typed.recv() => {
                    let frame = match data.is_empty() {
                        true => text(json!({"eof":true})),
                        false => Message::Binary([&[0], &data[..]].concat().into()),
                    };
                    tx.send(frame).await?;
                }
                _ = tokio::signal::ctrl_c() => {
                    ensure!(interrupted.is_none(), "已中断，对面的命令可能还在收尾");
                    interrupted = Some(Instant::now());
                    tx.send(text(json!({"signal":"int"}))).await?;
                }
                _ = beat.tick() => tx.send(Message::Ping(Default::default())).await?,
            }
        }
    }

    /// For scripts and agents: the whole result as one JSON value, long output cut off.
    pub async fn capture(&self, device: i64, args: Value) -> Result<Value> {
        const CAP: usize = 256 * 1024;
        let (mut out, mut err, mut truncated) = (vec![], vec![], false);
        let outcome = self
            .exec(device, args, false, |channel, data| {
                let kept: &mut Vec<u8> = if channel == 1 { &mut out } else { &mut err };
                let room = CAP - kept.len();
                truncated |= data.len() > room;
                kept.extend_from_slice(&data[..data.len().min(room)]);
                Ok(())
            })
            .await?;
        Ok(
            json!({"exit":outcome.code(),"timeout":outcome.timed_out,"truncated":truncated,
            "stdout":String::from_utf8_lossy(&out),"stderr":String::from_utf8_lossy(&err)}),
        )
    }
}

pub struct Outcome {
    exit: Option<i64>,
    pub timed_out: bool,
}

impl Outcome {
    /// What `exec` exits with: the command's own status, or 124 after a timeout, as
    /// `timeout(1)` does.
    pub fn code(&self) -> i32 {
        match self.exit {
            Some(code) => code as i32,
            None if self.timed_out => 124,
            None => 1,
        }
    }
}

/// Raw bytes both ways until either side ends; after our own side has, the other gets
/// `linger` to finish. Returns the closing frame, if one came.
pub async fn pump(
    tx: &mut Tx,
    rx: &mut Rx,
    mut from: impl AsyncRead + Unpin,
    mut to: impl AsyncWrite + Unpin,
    linger: Duration,
) -> Result<Option<Value>> {
    let up = async {
        let mut buf = vec![0u8; 32768];
        let mut beat = tokio::time::interval(BEAT);
        loop {
            tokio::select! {
                n = from.read(&mut buf) => match n? {
                    0 => {
                        tokio::time::sleep(linger).await;
                        return anyhow::Ok(None);
                    }
                    n => tx.send(Message::Binary(buf[..n].to_vec().into())).await?,
                },
                _ = beat.tick() => tx.send(Message::Ping(Default::default())).await?,
            }
        }
    };
    let down = async {
        while let Some(message) = rx.next().await {
            match message? {
                Message::Binary(b) => {
                    to.write_all(&b).await?;
                    to.flush().await?;
                }
                Message::Text(t) => return Ok(Some(serde_json::from_str(&t)?)),
                Message::Close(_) => break,
                _ => {}
            }
        }
        Ok(None)
    };
    tokio::select! {
        ended = up => ended,
        ended = down => ended,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_are_found_by_id_name_or_owner() {
        let devices = json!([
            {"id":1,"label":"Sydney 7","member":"kai"},
            {"id":2,"label":"客厅 PC","member":"mia"},
            {"id":3,"label":"lab","member":"mia"},
        ]);
        for (target, id) in [
            ("1", 1),
            ("roost-sydney-7", 1),
            ("Sydney 7", 1),
            ("KAI", 1),
            ("客厅-pc", 2),
        ] {
            assert_eq!(resolve(&devices, target).unwrap(), id, "{target}");
        }
        for target in ["9", "mia", "nobody"] {
            assert!(resolve(&devices, target).is_err(), "{target}");
        }
    }
}
