//! Commands of the host's administrator that work on the database directly. They take
//! effect whether or not the service is running.
use std::{
    collections::BTreeMap,
    fs::{self, File},
    path::Path,
};

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use shared::{creds::CHANNELS, digest, discord, now, private_dir, tg};
use uuid::Uuid;

use super::{
    Command, ConfigCommand, MemberCommand, SetupCommand, TokenFiles,
    creds::{self, SERVER, key},
    db::{self, audit, rows, set, setting},
};

/// Held by the running service, so that a second one cannot start on the same data.
pub fn lock(data: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("instance.lock"))?;
    file.try_lock().context("服务已经在这个数据目录上运行了")?;
    Ok(file)
}

/// Secrets come from files, never from the command line, where other users could see them.
fn secret(path: &Path) -> Result<String> {
    let text =
        fs::read_to_string(path).with_context(|| format!("读不到文件：{}", path.display()))?;
    let text = text.trim();
    ensure!(
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic()),
        "{} 里应该只有一串凭据",
        path.display()
    );
    Ok(text.to_owned())
}

fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.chars().count())
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
}

pub async fn execute(data: &Path, command: Command) -> Result<Value> {
    if matches!(command, Command::Init) {
        private_dir(data)?;
        db::open(data, true)?;
        return Ok(json!({"ok":true,"data":data}));
    }
    let conn = db::open(data, false)?;
    match command {
        Command::Setup(SetupCommand::Discord { guild, token_file }) => {
            setup_discord(&conn, &guild, &secret(&token_file)?).await
        }
        Command::Setup(SetupCommand::Tg {
            api_id,
            api_hash_file,
            token_file,
        }) => {
            setup_tg(
                &conn,
                api_id,
                &secret(&api_hash_file)?,
                &secret(&token_file)?,
            )
            .await
        }
        Command::Member(MemberCommand::Add { name, tokens }) => {
            ensure!(
                valid_name(&name),
                "成员名用 1 到 32 个文字、数字、- 或 _，不能有空格和 @"
            );
            // Check the token before creating anything.
            let bots = check(&tokens).await?;
            conn.execute("INSERT OR IGNORE INTO members(name) VALUES(?)", [&name])
                .and_then(|n| match n {
                    0 => Err(rusqlite::Error::QueryReturnedNoRows),
                    n => Ok(n),
                })
                .ok()
                .context("已经有同名的成员了")?;
            audit(&conn, SERVER, "member_add", &name)?;
            save(&conn, &name, bots)
        }
        Command::Member(MemberCommand::SetToken { name, tokens }) => {
            ensure!(
                tokens.discord_token_file.is_some() || tokens.tg_token_file.is_some(),
                "没有给新的 token 文件"
            );
            exists(&conn, &name)?;
            let bots = check(&tokens).await?;
            audit(&conn, SERVER, "set_token", &name)?;
            save(&conn, &name, bots)
        }
        Command::Member(MemberCommand::List) => Ok(json!(rows(
            &conn,
            "SELECT name,discord_token IS NOT NULL,tg_token IS NOT NULL,enabled,
                (SELECT count(*) FROM devices WHERE member=name AND active=1)
             FROM members ORDER BY name",
            [],
            |r| Ok(
                json!({"name":r.get::<_,String>(0)?,"discord":r.get::<_,bool>(1)?,
                "telegram":r.get::<_,bool>(2)?,"enabled":r.get::<_,bool>(3)?,
                "devices":r.get::<_,i64>(4)?})
            ),
        )?)),
        Command::Member(MemberCommand::Disable { name }) => {
            exists(&conn, &name)?;
            conn.execute("UPDATE members SET enabled=0 WHERE name=?", [&name])?;
            conn.execute("DELETE FROM invites WHERE member=?", [&name])?;
            audit(&conn, SERVER, "member_disable", &name)?;
            Ok(json!({"name":name,"enabled":false}))
        }
        Command::Invite { name } => {
            exists(&conn, &name)?;
            let code = Uuid::new_v4().simple().to_string();
            conn.execute(
                "INSERT INTO invites(hash,member,expires) VALUES(?,?,?)",
                params![digest(&code), name, now() + 900],
            )?;
            Ok(json!({"member":name,"invite":code,"minutes":15}))
        }
        Command::Revoke { device } => {
            let changed = conn.execute(
                "UPDATE devices SET active=0 WHERE id=? AND active=1",
                [device],
            )?;
            ensure!(changed == 1, "没有这台设备，或者已经吊销了");
            conn.execute("DELETE FROM sessions WHERE device=?", [device])?;
            audit(&conn, SERVER, "revoke", device)?;
            Ok(json!({"device":device,"active":false}))
        }
        Command::Config(ConfigCommand::Show) => config(&conn),
        Command::Config(ConfigCommand::Set { key, value }) => {
            let (key, range) = match key.as_str() {
                "max-minutes" => (key::MAX_MINUTES, 1..=43200),
                _ => (key::DISCORD_LIMIT_MIB, 1..=500),
            };
            ensure!(
                range.contains(&value),
                "数值要在 {} 到 {} 之间",
                range.start(),
                range.end()
            );
            set(&conn, key, value)?;
            audit(&conn, SERVER, "config", key)?;
            config(&conn)
        }
        _ => bail!("内部错误：命令没有接上"),
    }
}

fn exists(db: &Connection, name: &str) -> Result<()> {
    db.query_row(
        "SELECT 1 FROM members WHERE name=? AND enabled=1",
        [name],
        |_| Ok(()),
    )
    .ok()
    .with_context(|| format!("没有「{name}」这个成员，或者已经停用"))
}

/// New credentials, already checked with their service.
struct Bots {
    discord: Option<(String, String)>,
    telegram: Option<String>,
}

async fn check(files: &TokenFiles) -> Result<Bots> {
    let mut bots = Bots {
        discord: None,
        telegram: None,
    };
    if let Some(path) = &files.discord_token_file {
        let token = secret(path)?;
        let user = discord::whoami(&token).await?;
        bots.discord = Some((token, user));
    }
    if let Some(path) = &files.tg_token_file {
        let token = secret(path)?;
        tg::whoami(&token).await?;
        bots.telegram = Some(token);
    }
    Ok(bots)
}

fn save(db: &Connection, name: &str, bots: Bots) -> Result<Value> {
    if let Some((token, user)) = &bots.discord {
        db.execute(
            "UPDATE members SET discord_token=?,discord_user=? WHERE name=?",
            [token, user, name],
        )?;
    }
    if let Some(token) = &bots.telegram {
        db.execute("UPDATE members SET tg_token=? WHERE name=?", [token, name])?;
    }
    Ok(json!({"name":name,"discord":bots.discord.is_some(),"telegram":bots.telegram.is_some()}))
}

async fn setup_discord(db: &Connection, guild: &str, token: &str) -> Result<Value> {
    let user = discord::whoami(token).await?;
    let found = discord::text_channels(token, guild).await?;
    let mut channels = BTreeMap::new();
    for name in CHANNELS {
        let channel = found
            .iter()
            .find(|c| c.name == name)
            .with_context(|| format!("群里没有「{name}」这个文字频道，建好再来一次"))?;
        channels.insert(name, channel.id.as_str());
    }
    set(db, key::DISCORD_TOKEN, token)?;
    set(db, key::DISCORD_USER, &user)?;
    set(db, key::GUILD, guild)?;
    set(db, key::CHANNELS, serde_json::to_string(&channels)?)?;
    audit(db, SERVER, "setup_discord", guild)?;
    Ok(json!({"ok":true,"channels":channels}))
}

async fn setup_tg(db: &Connection, api_id: i32, api_hash: &str, token: &str) -> Result<Value> {
    let bot = tg::whoami(token).await?;
    eprintln!("@{bot} 能用。现在请在仓库频道里随便发一条消息……");
    let (channel, title) = tg::await_channel(token).await?;
    set(db, key::TG_API_ID, api_id)?;
    set(db, key::TG_API_HASH, api_hash)?;
    set(db, key::TG_TOKEN, token)?;
    set(db, key::TG_CHANNEL, channel)?;
    audit(db, SERVER, "setup_tg", channel)?;
    Ok(json!({"ok":true,"channel":channel,"title":title}))
}

fn config(db: &Connection) -> Result<Value> {
    Ok(json!({
        "max-minutes":creds::max_minutes(db)?,
        "discord-limit-mib":creds::discord_limit_mib(db)?,
        "discord":setting(db, key::GUILD)?.is_some(),
        "telegram":setting(db, key::TG_CHANNEL)?.is_some(),
    }))
}
