//! `roost-server`: the service on our own host, and its administrator's commands.
mod access;
mod admin;
mod auth;
mod board;
mod city;
mod creds;
mod db;
mod host;
mod hub;

use std::{
    collections::HashMap,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use clap::{Parser, Subcommand};
use db::Db;
use serde_json::{Value, json};
use shared::{
    APP, VERSION,
    api::Login,
    cli::{self, DeskCommand, MachineCommand},
    creds::Desk,
    private_dir, setting, site_url,
};
use tokio::sync::{Semaphore, broadcast};
use url::Url;

#[derive(Parser)]
#[command(name = env!("CARGO_BIN_NAME"), version, about = "中心服务器：名册、凭据、许可、转发、看板")]
struct Args {
    /// 数据目录；默认 ./data
    #[arg(long, global = true)]
    data: Option<PathBuf>,
    /// 输出一行 JSON，给程序看
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 建数据库
    Init,
    /// 接上 Discord
    #[command(subcommand)]
    Setup(SetupCommand),
    /// 成员：增加、换 token、列出、停用
    #[command(subcommand)]
    Member(MemberCommand),
    /// 给成员发一个一次性邀请码，15 分钟有效
    Invite { name: String },
    /// 吊销一台设备（不会让它手里的 bot token 失效）
    Revoke { device: i64 },
    /// 看或改设置
    #[command(subcommand)]
    Config(ConfigCommand),
    /// 常驻服务，只监听本机
    Serve {
        /// 对外网址，如 https://example.com/roost
        #[arg(long)]
        origin: String,
        #[arg(long, default_value_t = 8790)]
        port: u16,
        /// 不查机器在哪个城市（查的话，机器的公网 IP 会发给 ipwho.is）
        #[arg(long)]
        no_city: bool,
    },
    /// 看申请、批准、拒绝、撤销
    Access {
        #[command(subcommand)]
        action: Option<AccessCommand>,
    },
    #[command(flatten)]
    Machine(MachineCommand),
    #[command(flatten)]
    Desk(DeskCommand),
}

#[derive(Subcommand)]
enum AccessCommand {
    List,
    /// 批准；从现在起算时长
    Approve {
        id: i64,
        /// 改成多少分钟；不写就按申请的来
        #[arg(long)]
        minutes: Option<i64>,
    },
    Deny {
        id: i64,
    },
    /// 收回已经批准的，正在用的会话马上断开
    Revoke {
        id: i64,
    },
}

#[derive(Subcommand)]
enum SetupCommand {
    /// 存服务器自己的 Discord bot，并按名字找到五个频道
    Discord {
        #[arg(long)]
        guild: String,
        #[arg(long)]
        token_file: PathBuf,
    },
    /// 存 Telegram 配置，并等你在仓库频道里发一条消息来认出它
    Tg {
        #[arg(long)]
        api_id: i32,
        #[arg(long)]
        api_hash_file: PathBuf,
        #[arg(long)]
        token_file: PathBuf,
    },
}

/// A member's bots. Tokens come in files, so that they never show on a command line.
#[derive(clap::Args)]
struct TokenFiles {
    #[arg(long)]
    discord_token_file: Option<PathBuf>,
    #[arg(long)]
    tg_token_file: Option<PathBuf>,
}

#[derive(Subcommand)]
enum MemberCommand {
    Add {
        name: String,
        #[command(flatten)]
        tokens: TokenFiles,
    },
    SetToken {
        name: String,
        #[command(flatten)]
        tokens: TokenFiles,
    },
    List,
    Disable {
        name: String,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    Show,
    Set {
        #[arg(value_parser = ["max-minutes", "discord-limit-mib"])]
        key: String,
        value: i64,
    },
}

/// The running service.
#[derive(Clone)]
struct App {
    db: Db,
    data: PathBuf,
    site: String,
    challenges: Arc<auth::Challenges>,
    host_key: Arc<str>,
    hub: Arc<Mutex<hub::Hub>>,
    /// Wakes every open session to check whether it may go on.
    changes: broadcast::Sender<()>,
    /// Sessions at the same time.
    slots: Arc<Semaphore>,
    /// Whether to look up which city machines connect from, and what was looked up.
    city: bool,
    addresses: Arc<Mutex<HashMap<i64, IpAddr>>>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let data = args
        .data
        .or_else(|| setting("DATA").map(PathBuf::from))
        .unwrap_or_else(|| "data".into());
    match args.command {
        Command::Serve {
            origin,
            port,
            no_city,
        } => serve(&data, &origin, port, !no_city).await,
        Command::Machine(command) => cli::machine(Login::Host(data), command, args.json).await,
        Command::Access { action } => {
            let list = decide(&data, action.unwrap_or(AccessCommand::List)).await?;
            cli::print(&list, args.json, cli::show_access);
            Ok(())
        }
        Command::Desk(command) => cli::desk(&desk(&data).await?, command, args.json).await,
        command => {
            let done = admin::execute(&data, command).await?;
            cli::print(&done, args.json, pretty);
            Ok(())
        }
    }
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

/// The server's own bot, working through the same code as any member's.
async fn desk(data: &Path) -> Result<Desk> {
    let login = Login::Host(data.into());
    let creds = login.connect().await?.get("creds", "取凭据").await?;
    let home = data.join("bot");
    private_dir(&home)?;
    let creds = serde_json::from_value(creds).context("凭据不完整")?;
    Ok(Desk::new(home, login, creds))
}

async fn decide(data: &Path, action: AccessCommand) -> Result<Value> {
    let api = Login::Host(data.into()).connect().await?;
    let (id, decision, minutes) = match action {
        AccessCommand::List => return Ok(api.get("access", "查申请").await?),
        AccessCommand::Approve { id, minutes } => (id, "approve", minutes),
        AccessCommand::Deny { id } => (id, "deny", None),
        AccessCommand::Revoke { id } => (id, "revoke", None),
    };
    let route = format!("access/{id}/{decision}");
    let settled = api.post(&route, json!({"minutes":minutes}), "处理申请");
    Ok(json!([settled.await?]))
}

async fn serve(data: &Path, origin: &str, port: u16, city: bool) -> Result<()> {
    let site = site_url(origin)?;
    let prefix = Url::parse(&site)?.path().trim_end_matches('/').to_owned();
    let _lock = admin::lock(data)?;
    let conn = db::open(data, false)?;
    conn.execute(
        "UPDATE remote_sessions SET ended=unixepoch(),outcome='server_restart' WHERE ended IS NULL",
        [],
    )?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("端口 {port} 用不了"))?;
    let app = App {
        db: Db(Arc::new(Mutex::new(conn))),
        data: data.into(),
        site: site.clone(),
        challenges: Default::default(),
        host_key: host::announce(data, listener.local_addr()?.port(), &prefix)?.into(),
        hub: Default::default(),
        changes: broadcast::channel(16).0,
        slots: Arc::new(Semaphore::new(64)),
        city,
        addresses: Default::default(),
    };
    tokio::spawn(board::run(app.clone()));
    let api = Router::new()
        .route("/health", get(async || Json(json!({"version":VERSION}))))
        .route("/enroll", post(auth::enroll))
        .route("/challenge", post(auth::challenge))
        .route("/session", post(auth::login))
        .route("/creds", get(creds::mine))
        .route("/devices", get(hub::devices))
        .route("/access", get(access::mine).post(access::ask))
        .route("/access/{id}/cancel", post(access::cancel))
        .route("/link", get(hub::link))
        .route("/remote/open", get(hub::open))
        .route("/remote/accept/{session}", get(hub::accept))
        .route("/host/creds", get(host::creds))
        .route("/host/devices", get(hub::host_devices))
        .route("/host/access", get(access::all))
        .route("/host/access/{id}/{decision}", post(access::decide))
        .route("/host/remote/open", get(hub::host_open))
        .layer(DefaultBodyLimit::max(65536))
        .with_state(app);
    let router = Router::new().nest(&format!("{prefix}/api/v1"), api);
    eprintln!("{APP} {VERSION}：{site} → {}", listener.local_addr()?);
    axum::serve(listener, router).await?;
    Ok(())
}
