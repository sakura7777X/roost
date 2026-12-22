//! Telegram as a warehouse for large files: put a piece in, look pieces up by message
//! number, take them out, throw one's own away. Nothing else of Telegram is visible
//! outside this directory, so another warehouse could take its place.
mod fake;
mod live;

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{api, creds::Desk, setting};

/// One message holds a file of at most 2000 MiB; this leaves some room.
const CHUNK: u64 = 2_000_000_000;

/// A stretch of a local file, stored as one message.
pub struct Piece<'a> {
    pub file: &'a Path,
    pub offset: u64,
    pub size: u64,
    pub name: String,
    pub caption: String,
}

/// A stored file, as its message describes it.
#[derive(Clone)]
pub struct Stored {
    pub name: String,
    pub size: u64,
}

/// Receives a download in order.
pub type Sink<'a> = &'a mut (dyn FnMut(&[u8]) -> Result<()> + Send);

pub enum Store {
    Live(Box<live::Live>),
    Fake(fake::Fake),
}

impl Store {
    pub async fn open(desk: &Desk) -> Result<Self> {
        Ok(match setting("TG_FAKE") {
            Some(dir) => Self::Fake(fake::Fake::open(dir.into())),
            None => Self::Live(Box::new(live::Live::open(desk).await?)),
        })
    }

    /// The largest piece it takes.
    pub fn chunk(&self) -> u64 {
        match self {
            Self::Live(_) => CHUNK,
            Self::Fake(fake) => fake.knob("chunk").unwrap_or(CHUNK),
        }
    }

    /// Stores a piece and returns its message number.
    pub async fn put(&self, piece: &Piece<'_>) -> Result<i32> {
        match self {
            Self::Live(live) => live.put(piece).await,
            Self::Fake(fake) => fake.put(piece),
        }
    }

    /// What each message holds; `None` where there is no such message, or no file in it.
    pub async fn look(&self, ids: &[i32]) -> Result<Vec<Option<Stored>>> {
        match self {
            Self::Live(live) => live.look(ids).await,
            Self::Fake(fake) => fake.look(ids),
        }
    }

    pub async fn take(&self, id: i32, sink: Sink<'_>) -> Result<()> {
        match self {
            Self::Live(live) => live.take(id, sink).await,
            Self::Fake(fake) => fake.take(id, sink),
        }
    }

    /// Deletes messages of our own.
    pub async fn discard(&self, ids: &[i32]) -> Result<()> {
        match self {
            Self::Live(live) => live.discard(ids).await,
            Self::Fake(fake) => fake.discard(ids),
        }
    }
}

/// `t.me/c/` addresses name a channel by its number without the leading `-100`.
fn inner(channel: i64) -> i64 {
    -channel - 1_000_000_000_000
}

pub fn link(channel: i64, message: i32) -> String {
    format!("https://t.me/c/{}/{message}", inner(channel))
}

/// The message number, if the address points into this very channel.
pub fn parse_link(text: &str, channel: i64) -> Result<Option<i32>> {
    let Ok(url) = url::Url::parse(text) else {
        return Ok(None);
    };
    if url.host_str() != Some("t.me") {
        return Ok(None);
    }
    let parts: Vec<_> = url.path_segments().into_iter().flatten().collect();
    match parts[..] {
        ["c", place, message] if place == inner(channel).to_string() => {
            Ok(Some(message.parse().context("这个 t.me 链接不完整")?))
        }
        _ => bail!("只能取我们自己仓库频道里的文件，这个链接指向别处"),
    }
}

/// The plain HTTP side of a bot, enough to set things up. Its address contains the
/// token, which is one more reason why errors never quote an address.
async fn bot(token: &str, method: &str, body: Value) -> Result<Value> {
    let root = setting("TG_API").unwrap_or_else(|| "https://api.telegram.org".into());
    let request = api::client()
        .post(format!("{root}/bot{token}/{method}"))
        .json(&body)
        .timeout(Duration::from_secs(90));
    let answer = api::fetch(request, "询问 Telegram").await?;
    Ok(answer["result"].clone())
}

/// Checks a token and returns the bot's user name.
pub async fn whoami(token: &str) -> Result<String> {
    let me = bot(token, "getMe", json!({})).await?;
    Ok(me["username"].as_str().unwrap_or_default().into())
}

/// Waits for somebody to post in a channel this bot administers, and returns that
/// channel's number and title.
pub async fn await_channel(token: &str) -> Result<(i64, String)> {
    let ask = async |offset: i64, timeout: u32| {
        let body = json!({"offset":offset,"timeout":timeout,"allowed_updates":["channel_post"]});
        bot(token, "getUpdates", body).await
    };
    let last = |updates: &Value| updates[0]["update_id"].as_i64();
    // Skip whatever was posted before now, which may have been another channel.
    let mut offset = last(&ask(-1, 0).await?).map_or(0, |id| id + 1);
    for _ in 0..12 {
        for update in ask(offset, 50).await?.as_array().into_iter().flatten() {
            offset = update["update_id"].as_i64().unwrap_or_default() + 1;
            let chat = &update["channel_post"]["chat"];
            if let (Some(id), "channel") =
                (chat["id"].as_i64(), chat["type"].as_str().unwrap_or(""))
            {
                // Tells Telegram that this one has been dealt with.
                let _ = ask(offset, 0).await;
                return Ok((id, chat["title"].as_str().unwrap_or_default().into()));
            }
        }
    }
    bail!("等了十分钟也没看到频道里有新消息。确认这个 bot 是频道管理员，再来一次")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_point_into_our_channel_only() {
        let channel = -1001234567890;
        assert_eq!(link(channel, 5), "https://t.me/c/1234567890/5");
        assert_eq!(
            parse_link("https://t.me/c/1234567890/5", channel).unwrap(),
            Some(5)
        );
        assert!(parse_link("https://t.me/c/999/5", channel).is_err());
        assert!(parse_link("https://t.me/somebody/5", channel).is_err());
        assert_eq!(parse_link("123", channel).unwrap(), None);
        assert_eq!(parse_link("https://discord.com/x", channel).unwrap(), None);
    }
}
