//! Reading and writing channels, and what is still unread.
use std::{collections::BTreeMap, path::Path};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    creds::Desk,
    discord::{self, Channel, Discord, number, sent_at, snowflake},
    files, load, now, store,
};

/// Discord's limit for the text of one message.
const TEXT: usize = 2000;
/// `check` stops counting a channel's unread messages here.
const COUNTED: usize = 300;

/// How far each channel has been read. A channel not read yet starts at `base`, the
/// moment of joining, so that nobody gets the whole history poured out, and nothing said
/// between joining and the first look is missed.
#[derive(Default, Serialize, Deserialize)]
struct Cursors {
    base: u64,
    read: BTreeMap<String, u64>,
}

impl Cursors {
    fn open(home: &Path) -> Result<Self> {
        let path = home.join("cursors.json");
        let mut cursors: Self = load(&path)?;
        if cursors.base == 0 {
            cursors.base = snowflake(now());
            store(&path, &cursors)?;
        }
        Ok(cursors)
    }
    fn of(&self, channel: &str) -> u64 {
        self.read.get(channel).copied().unwrap_or(self.base)
    }
    fn advance(desk: &Desk, channel: &str, id: u64) -> Result<()> {
        // Read again right before writing: another command may have moved other channels.
        let mut cursors = Self::open(&desk.home)?;
        if cursors.of(channel) < id {
            cursors.read.insert(channel.into(), id);
            store(&desk.home.join("cursors.json"), &cursors)?;
        }
        Ok(())
    }
}

/// Starts counting what is unread, unless that began before.
pub fn begin(home: &Path) -> Result<()> {
    Cursors::open(home).map(drop)
}

/// Accepts `大厅`, `#大厅` or a channel id.
pub async fn find(discord: &Discord<'_>, name: &str) -> Result<Channel> {
    let wanted = name.trim().trim_start_matches('#');
    let mut all = discord.channels().await?;
    match all.iter().position(|c| c.name == wanted || c.id == wanted) {
        Some(at) => Ok(all.swap_remove(at)),
        None => {
            let names: Vec<_> = all.into_iter().map(|c| c.name).collect();
            anyhow::bail!("没有「{wanted}」这个频道。现有：{}", names.join("、"))
        }
    }
}

pub async fn channels(desk: &Desk) -> Result<Value> {
    let list = Discord::new(desk).channels().await?;
    Ok(json!(
        list.iter()
            .map(|c| json!({"id":c.id,"name":c.name}))
            .collect::<Vec<_>>()
    ))
}

/// The parts of a Discord message worth showing.
pub fn brief(guild: &str, me: &str, channel: &Channel, m: &Value) -> Value {
    let author = &m["author"];
    let id = m["id"].as_str().unwrap_or_default();
    let names: Vec<_> = m["mentions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|u| (u["id"].as_str().unwrap_or_default(), display_name(u)))
        .collect();
    // `<@123>` means nothing to a reader; the name does.
    let text = names.iter().fold(
        m["content"].as_str().unwrap_or_default().to_owned(),
        |text, (id, name)| {
            text.replace(&format!("<@{id}>"), &format!("@{name}"))
                .replace(&format!("<@!{id}>"), &format!("@{name}"))
        },
    );
    let attachments: Vec<_> = m["attachments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| json!({"name":a["filename"],"size":a["size"]}))
        .collect();
    let embeds: Vec<_> = m["embeds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["title"].is_string() || e["description"].is_string())
        .map(|e| json!({"title":e["title"],"text":e["description"]}))
        .collect();
    json!({
        "id":id,"channel":channel.name,"at":sent_at(number(&m["id"])),
        "author":display_name(author),"bot":author["bot"] == true,
        "mine":author["id"] == me,"mentions_me":names.iter().any(|(id, _)| *id == me),
        "text":text,"attachments":attachments,"embeds":embeds,
        "reply_to":m["message_reference"]["message_id"],
        "link":discord::link(guild, &channel.id, id),
    })
}

fn display_name(user: &Value) -> &str {
    user["global_name"]
        .as_str()
        .or(user["username"].as_str())
        .unwrap_or("?")
}

pub enum From {
    /// Whatever has not been read yet; afterwards it counts as read.
    Unread,
    /// Just looking: nothing is marked as read.
    Since(i64),
    After(u64),
}

pub async fn read(desk: &Desk, channel: &str, from: From, limit: usize) -> Result<Value> {
    let limit = limit.clamp(1, 1000);
    let discord = Discord::new(desk);
    let channel = find(&discord, channel).await?;
    let start = match from {
        From::Unread => Cursors::open(&desk.home)?.of(&channel.id),
        From::Since(at) => snowflake(at).saturating_sub(1),
        From::After(id) => id,
    };
    let (messages, more) = match channel.last > start {
        true => discord.after(&channel.id, start, limit).await?,
        false => (vec![], false),
    };
    let me = discord.account()?;
    let items: Vec<_> = messages
        .iter()
        .map(|m| brief(&me.guild, &me.user, &channel, m))
        .collect();
    if let (From::Unread, Some(last)) = (from, messages.last()) {
        Cursors::advance(desk, &channel.id, number(&last["id"]))?;
    }
    Ok(json!({"channel":channel.name,"messages":items,"more":more}))
}

/// Unread counts, mentions, access requests and cards that still have to be posted.
pub async fn check(desk: &Desk) -> Result<Value> {
    let discord = Discord::new(desk);
    let cursors = Cursors::open(&desk.home)?;
    let list = discord.channels().await?;
    let me = discord.account()?;
    let (mut unread, mut mentions) = (vec![], vec![]);
    for channel in &list {
        let start = cursors.of(&channel.id);
        if channel.last <= start {
            continue;
        }
        let (messages, more) = discord.after(&channel.id, start, COUNTED).await?;
        let others: Vec<_> = messages
            .iter()
            .map(|m| brief(&me.guild, &me.user, channel, m))
            .filter(|m| m["mine"] != true)
            .collect();
        if !others.is_empty() {
            unread.push(json!({"channel":channel.name,"count":others.len(),"more":more}));
        }
        mentions.extend(others.into_iter().filter(|m| m["mentions_me"] == true));
    }
    // Chat keeps working while our own server is away; say so instead of failing.
    let access = match desk.login.connect().await {
        Ok(api) => match api.get("access", "查申请").await {
            Ok(list) => list,
            Err(e) => json!({"error":e.to_string()}),
        },
        Err(e) => json!({"error":format!("{e:#}")}),
    };
    Ok(json!({"unread":unread,"mentions":mentions,"access":access,
        "pending_cards":files::pending(desk)?}))
}

/// What Discord counts as one character is not documented; UTF-16 units never undercount.
fn width(c: char) -> usize {
    c.len_utf16()
}

/// Splits a long text, at line breaks where it can.
pub fn split(text: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut rest = text.trim_end();
    while !rest.is_empty() {
        let mut used = 0;
        let end = rest
            .char_indices()
            .find(|(_, c)| {
                used += width(*c);
                used > TEXT
            })
            .map_or(rest.len(), |(at, _)| at);
        let cut = match end == rest.len() {
            true => end,
            false => rest[..end].rfind('\n').filter(|at| *at > 0).unwrap_or(end),
        };
        parts.push(rest[..cut].to_owned());
        rest = rest[cut..].trim_start_matches('\n');
    }
    parts
}

/// People and bots may be mentioned; everyone at once may not.
pub fn mentions() -> Value {
    json!({"parse":["users"],"replied_user":true})
}

/// Posts text, as several messages if it is long. The files go with the last one.
pub async fn post(
    discord: &Discord<'_>,
    channel: &str,
    text: &str,
    reply: Option<u64>,
    files: &[discord::Upload],
) -> Result<Vec<Value>> {
    let mut parts = split(text);
    ensure!(!parts.is_empty() || !files.is_empty(), "没有要发的内容");
    if parts.is_empty() {
        parts.push(String::new());
    }
    let last = parts.len() - 1;
    let mut sent = vec![];
    for (n, part) in parts.iter().enumerate() {
        let mut payload = json!({"content":part,"allowed_mentions":mentions()});
        if let (0, Some(id)) = (n, reply) {
            payload["message_reference"] =
                json!({"message_id":id.to_string(),"fail_if_not_exists":false});
        }
        let files = if n == last { files } else { &[] };
        let message = discord
            .post(channel, &payload, files)
            .await
            .with_context(|| match n {
                0 => "没有发出去".to_owned(),
                n => format!("这条太长，拆成了 {} 段，只发出了前 {n} 段", last + 1),
            })?;
        sent.push(message);
    }
    Ok(sent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_texts_split_at_line_breaks_and_lose_nothing() {
        let line = "一".repeat(99);
        let text = vec![line.as_str(); 50].join("\n");
        let parts = split(&text);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|p| p.chars().count() <= TEXT));
        assert_eq!(parts.join("\n"), text);
        // Without a line break it still has to go somewhere.
        let solid = "😀".repeat(1500);
        assert_eq!(split(&solid).concat(), solid);
        assert_eq!(split(&solid).len(), 2);
        assert!(split("  \n").is_empty());
    }
}
