//! The commands both programs offer, and how their results read in a terminal.
use std::io::Read;

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde_json::{Value, json};

use crate::{
    APP, chat,
    creds::Desk,
    discord::{self, Discord},
};

#[derive(Subcommand)]
pub enum DeskCommand {
    /// 各频道未读数、@我的消息、访问申请、有没有待补发的卡片
    Check,
    /// 群里有哪些频道
    Channels,
    /// 读一个频道；不带 --since / --after 就是读未读，读完算已读
    Read {
        channel: String,
        /// 多久以内的，如 30m、2h、7d（只看，不改已读位置）
        #[arg(long, conflicts_with = "after")]
        since: Option<String>,
        /// 这个消息号之后的（只看，不改已读位置）
        #[arg(long)]
        after: Option<u64>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// 在频道里说话；文字写 - 就从标准输入读
    Say {
        channel: String,
        #[arg(default_value = "")]
        text: String,
        /// 回复哪条消息
        #[arg(long)]
        reply: Option<u64>,
    },
}

/// Runs one command and prints its result, as text or as one JSON value.
pub async fn desk(desk: &Desk, command: DeskCommand, as_json: bool) -> Result<()> {
    let (value, text): (Value, fn(&Value) -> String) = match command {
        DeskCommand::Check => (chat::check(desk).await?, show_check),
        DeskCommand::Channels => (chat::channels(desk).await?, show_channels),
        DeskCommand::Read {
            channel,
            since,
            after,
            limit,
        } => {
            let from = match (since, after) {
                (Some(span), _) => chat::From::Since(discord::since(&span)?),
                (_, Some(id)) => chat::From::After(id),
                _ => chat::From::Unread,
            };
            (chat::read(desk, &channel, from, limit).await?, show_read)
        }
        DeskCommand::Say {
            channel,
            text,
            reply,
        } => (
            say(desk, &channel, stdin_or(text)?, reply).await?,
            show_said,
        ),
    };
    print(&value, as_json, text);
    Ok(())
}

pub fn print(value: &Value, as_json: bool, text: fn(&Value) -> String) {
    match as_json {
        true => println!("{value}"),
        false => println!("{}", text(value).trim_end()),
    }
}

fn stdin_or(text: String) -> Result<String> {
    if text != "-" {
        return Ok(text);
    }
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .context("标准输入不是文字")?;
    Ok(text)
}

async fn say(desk: &Desk, channel: &str, text: String, reply: Option<u64>) -> Result<Value> {
    let discord = Discord::new(desk);
    let channel = chat::find(&discord, channel).await?;
    let sent = chat::post(&discord, &channel.id, &text, reply, &[]).await?;
    let guild = discord.account()?.guild;
    let ids: Vec<_> = sent.iter().filter_map(|m| m["id"].as_str()).collect();
    let Some(last) = ids.last() else {
        bail!("Discord 没有给出消息号")
    };
    Ok(json!({"ids":ids,"link":discord::link(&guild, &channel.id, last)}))
}

/// Local time, for people.
pub fn clock(at: i64) -> String {
    jiff::Timestamp::from_second(at)
        .map(|t| {
            t.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

pub fn size(bytes: u64) -> String {
    let units = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} 字节");
    }
    let mut value = bytes as f64 / 1000.;
    let mut unit = 0;
    while value >= 999.95 && unit < units.len() - 1 {
        value /= 1000.;
        unit += 1;
    }
    format!("{value:.1} {}", units[unit])
}

pub fn items(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

pub fn word(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn show_channels(v: &Value) -> String {
    items(v)
        .map(|c| format!("{}\t{}\n", word(&c["name"]), word(&c["id"])))
        .collect()
}

fn show_message(m: &Value) -> String {
    let mut out = format!(
        "[{}] {}{}：{}  (#{})\n",
        clock(m["at"].as_i64().unwrap_or_default()),
        word(&m["author"]),
        if m["mentions_me"] == true {
            "（@我）"
        } else {
            ""
        },
        word(&m["text"]),
        word(&m["id"]),
    );
    for a in items(&m["attachments"]) {
        let bytes = a["size"].as_u64().unwrap_or_default();
        out += &format!("    附件 {}，{}\n", word(&a["name"]), size(bytes));
    }
    for e in items(&m["embeds"]) {
        let text = word(&e["text"]).replace('\n', "\n    ");
        out += &format!("    {}\n    {text}\n", word(&e["title"]));
    }
    out
}

fn show_read(v: &Value) -> String {
    let messages: Vec<_> = items(&v["messages"]).collect();
    if messages.is_empty() {
        return "没有新消息。想看以前的，加 --since 2h".into();
    }
    let mut out: String = messages.iter().map(|m| show_message(m)).collect();
    if v["more"] == true {
        out += "……后面还有，再读一次\n";
    }
    out
}

fn show_said(v: &Value) -> String {
    format!("已发出：{}", word(&v["link"]))
}

fn show_check(v: &Value) -> String {
    let mut out = String::new();
    for u in items(&v["unread"]) {
        let plus = if u["more"] == true { "+" } else { "" };
        out += &format!("未读　{} {}{plus} 条\n", word(&u["channel"]), u["count"]);
    }
    for m in items(&v["mentions"]) {
        out += &format!("@我　{}　{}", word(&m["channel"]), show_message(m));
    }
    if let Some(error) = v["access"]["error"].as_str() {
        out += &format!("申请情况查不到：{error}\n");
    }
    if out.is_empty() {
        return format!("没有新东西。（{APP} read 频道名 --since 2h 可以看以前的）");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(size(999), "999 字节");
        assert_eq!(size(1_500_000), "1.5 MB");
        assert_eq!(size(50_000_000_000), "50.0 GB");
    }
}
