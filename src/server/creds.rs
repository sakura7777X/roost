//! Which credentials each member is handed, and the settings that go with them.
use axum::{Json, extract::State, http::HeaderMap};
use rusqlite::Connection;
use serde_json::json;
use shared::creds::{Creds, Discord, Telegram};

use super::{App, auth::actor, db::*};

/// What the server's own bot is called in `Creds`. Member names cannot contain `@`.
pub const SERVER: &str = "@server";

/// Keys of the `settings` table.
pub mod key {
    pub const DISCORD_TOKEN: &str = "discord_token";
    pub const DISCORD_USER: &str = "discord_user";
    pub const GUILD: &str = "guild";
    pub const CHANNELS: &str = "channels";
    pub const DISCORD_LIMIT_MIB: &str = "discord_limit_mib";
    pub const TG_TOKEN: &str = "tg_token";
    pub const TG_API_ID: &str = "tg_api_id";
    pub const TG_API_HASH: &str = "tg_api_hash";
    pub const TG_CHANNEL: &str = "tg_channel";
    pub const MAX_MINUTES: &str = "max_minutes";
    pub const BOARD: &str = "board_message";
    pub const ALERTS: &str = "alerts";
}

/// Discord's documents disagree on its limit (10 or 20 MiB), so start low; a file that
/// is still too large goes to Telegram on its own.
const DISCORD_LIMIT_MIB: u64 = 10;
const MAX_MINUTES: i64 = 120;

pub fn number(db: &Connection, key: &str) -> Result<Option<i64>> {
    Ok(setting(db, key)?.and_then(|v| v.parse().ok()))
}

pub fn max_minutes(db: &Connection) -> Result<i64> {
    Ok(number(db, key::MAX_MINUTES)?.unwrap_or(MAX_MINUTES))
}

pub fn discord_limit_mib(db: &Connection) -> Result<u64> {
    Ok(number(db, key::DISCORD_LIMIT_MIB)?.map_or(DISCORD_LIMIT_MIB, |v| v as u64))
}

struct Bots {
    discord: Option<(String, String)>,
    telegram: Option<String>,
}

fn assemble(db: &Connection, name: &str, bots: Bots) -> Result<Creds> {
    let guild = setting(db, key::GUILD)?;
    let channels = setting(db, key::CHANNELS)?.and_then(|v| serde_json::from_str(&v).ok());
    let discord = match (bots.discord, guild, channels) {
        (Some((token, user)), Some(guild), Some(channels)) => Some(Discord {
            token,
            user,
            guild,
            channels,
            limit: discord_limit_mib(db)? << 20,
        }),
        _ => None,
    };
    let telegram = match (
        bots.telegram,
        number(db, key::TG_API_ID)?,
        setting(db, key::TG_API_HASH)?,
        number(db, key::TG_CHANNEL)?,
    ) {
        (Some(token), Some(api_id), Some(api_hash), Some(channel)) => Some(Telegram {
            token,
            api_id: api_id as i32,
            api_hash,
            channel,
        }),
        _ => None,
    };
    Ok(Creds {
        member: name.into(),
        discord,
        telegram,
    })
}

pub fn member(db: &Connection, name: &str) -> Result<Creds> {
    let bots = db.query_row(
        "SELECT discord_token,discord_user,tg_token FROM members WHERE name=?",
        [name],
        |r| {
            Ok(Bots {
                discord: r
                    .get::<_, Option<String>>(0)?
                    .zip(r.get::<_, Option<String>>(1)?),
                telegram: r.get(2)?,
            })
        },
    )?;
    assemble(db, name, bots)
}

pub fn server(db: &Connection) -> Result<Creds> {
    let bots = Bots {
        discord: setting(db, key::DISCORD_TOKEN)?.zip(setting(db, key::DISCORD_USER)?),
        telegram: setting(db, key::TG_TOKEN)?,
    };
    assemble(db, SERVER, bots)
}

pub async fn mine(State(app): State<App>, h: HeaderMap) -> Data {
    app.db
        .run(move |db| {
            let me = actor(db, &h)?;
            Ok(Json(json!(member(db, &me.name)?)))
        })
        .await
}
