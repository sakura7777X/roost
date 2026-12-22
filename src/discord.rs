//! Discord over plain REST: the handful of calls this project needs.
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{
    Client, Method, RequestBuilder, Response,
    multipart::{Form, Part},
};
use serde_json::{Value, json};

use crate::{
    APP, VERSION,
    api::{self, Failure},
    creds::Desk,
    now, setting,
};

/// Milliseconds since 1970 at which Discord's message numbers start.
const EPOCH: i64 = 1_420_070_400_000;
pub const PAGE: usize = 100;
/// Attachments one message can carry.
pub const MAX_ATTACHMENTS: usize = 10;

fn root() -> String {
    setting("DISCORD_API").unwrap_or_else(|| "https://discord.com/api/v10".into())
}

fn authorized(http: &Client, method: Method, path: &str, token: &str) -> RequestBuilder {
    http.request(method, format!("{}{path}", root()))
        .header("authorization", format!("Bot {token}"))
        .header(
            "user-agent",
            format!("DiscordBot (https://github.com/sakura7777X/{APP}, {VERSION})"),
        )
}

/// The smallest message number a message sent at that moment could have.
pub fn snowflake(at: i64) -> u64 {
    ((at * 1000 - EPOCH).max(0) as u64) << 22
}

/// Seconds since 1970 at which a message was sent.
pub fn sent_at(id: u64) -> i64 {
    ((id >> 22) as i64 + EPOCH) / 1000
}

pub fn number(v: &Value) -> u64 {
    v.as_str().and_then(|s| s.parse().ok()).unwrap_or_default()
}

/// Checks a token and returns the bot's own user id.
pub async fn whoami(token: &str) -> Result<String> {
    let me = api::fetch(
        authorized(&api::client(), Method::GET, "/users/@me", token),
        "验证 Discord token",
    )
    .await?;
    Ok(me["id"]
        .as_str()
        .context("Discord 的回答不完整")?
        .to_owned())
}

/// Text channels of a guild, as `(id, name, last message)`, in the order people see them.
pub async fn text_channels(token: &str, guild: &str) -> Result<Vec<Channel>> {
    let path = format!("/guilds/{guild}/channels");
    let list = api::fetch(
        authorized(&api::client(), Method::GET, &path, token),
        "列出 Discord 频道",
    )
    .await?;
    Ok(channels(&list))
}

#[derive(Clone)]
pub struct Channel {
    pub id: String,
    pub name: String,
    pub last: u64,
}

fn channels(list: &Value) -> Vec<Channel> {
    let mut found: Vec<_> = list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["type"] == 0)
        .map(|c| {
            (
                c["position"].as_i64(),
                Channel {
                    id: c["id"].as_str().unwrap_or_default().into(),
                    name: c["name"].as_str().unwrap_or_default().into(),
                    last: number(&c["last_message_id"]),
                },
            )
        })
        .collect();
    found.sort_by_key(|(position, c)| (*position, number(&json!(c.id))));
    found.into_iter().map(|(_, c)| c).collect()
}

/// A file going out with a message.
pub struct Upload {
    pub name: String,
    pub data: Vec<u8>,
}

pub struct Discord<'a> {
    desk: &'a Desk,
    http: Client,
}

impl<'a> Discord<'a> {
    pub fn new(desk: &'a Desk) -> Self {
        Self {
            desk,
            http: api::client(),
        }
    }

    pub fn account(&self) -> Result<crate::creds::Discord> {
        self.desk
            .creds()
            .discord
            .clone()
            .context("这个成员还没有配 Discord bot")
    }

    /// One call, repeated when Discord asks for patience, and once more with fresh
    /// credentials when it no longer accepts ours. `body` is rebuilt for every attempt.
    async fn call(
        &self,
        method: Method,
        path: &str,
        what: &'static str,
        body: impl Fn(RequestBuilder) -> RequestBuilder,
    ) -> Result<Response> {
        let (mut waits, mut refreshed) = (0, false);
        loop {
            let token = self.account()?.token;
            let request = authorized(&self.http, method.clone(), path, &token);
            let failure: Failure = match api::send(body(request), what).await {
                Ok(response) => return Ok(response),
                Err(failure) => failure,
            };
            match failure.retry_after {
                Some(seconds) if failure.status == Some(429) && waits < 3 && seconds <= 60. => {
                    waits += 1;
                    tokio::time::sleep(Duration::from_secs_f64(seconds.max(0.05))).await;
                }
                _ if failure.is_unauthorized() && !refreshed => {
                    refreshed = true;
                    self.desk
                        .refresh()
                        .await
                        .context("Discord token 已失效，向服务器重新取凭据也没成功")?;
                }
                _ => return Err(failure.into()),
            }
        }
    }

    async fn json(&self, method: Method, path: &str, what: &'static str) -> Result<Value> {
        let response = self.call(method, path, what, |r| r).await?;
        response.json().await.ok().context("Discord 的回答不完整")
    }

    pub async fn channels(&self) -> Result<Vec<Channel>> {
        let guild = self.account()?.guild;
        let path = format!("/guilds/{guild}/channels");
        Ok(channels(&self.json(Method::GET, &path, "列出频道").await?))
    }

    /// One page of messages, newest first, as Discord returns them.
    pub async fn page(
        &self,
        channel: &str,
        side: &str,
        id: u64,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let path = format!("/channels/{channel}/messages");
        let query = [(side, id.to_string()), ("limit", limit.to_string())];
        let response = self
            .call(Method::GET, &path, "读消息", |r| r.query(&query))
            .await?;
        response.json().await.ok().context("Discord 的回答不完整")
    }

    /// Up to `limit` messages after `id`, oldest first, and whether there are more.
    pub async fn after(&self, channel: &str, id: u64, limit: usize) -> Result<(Vec<Value>, bool)> {
        let (mut found, mut from) = (vec![], id);
        loop {
            let mut page = self.page(channel, "after", from, PAGE).await?;
            let full = page.len() == PAGE;
            page.sort_by_key(|m| number(&m["id"]));
            let Some(last) = page.last() else {
                return Ok((found, false));
            };
            from = number(&last["id"]);
            found.append(&mut page);
            if found.len() > limit || !full {
                let more = found.len() > limit;
                found.truncate(limit);
                return Ok((found, more));
            }
        }
    }

    pub async fn message(&self, channel: &str, id: u64) -> Result<Value> {
        let path = format!("/channels/{channel}/messages/{id}");
        self.json(Method::GET, &path, "取消息").await
    }

    /// Posts a message, with files if there are any.
    pub async fn post(&self, channel: &str, payload: &Value, files: &[Upload]) -> Result<Value> {
        let path = format!("/channels/{channel}/messages");
        let response = self
            .call(Method::POST, &path, "发消息", |r| {
                if files.is_empty() {
                    return r.json(payload);
                }
                let form = Form::new().text("payload_json", payload.to_string());
                r.multipart(files.iter().enumerate().fold(form, |form, (n, file)| {
                    let part = Part::bytes(file.data.clone()).file_name(file.name.clone());
                    form.part(format!("files[{n}]"), part)
                }))
            })
            .await?;
        response.json().await.ok().context("Discord 的回答不完整")
    }

    pub async fn edit(&self, channel: &str, id: u64, payload: &Value) -> Result<()> {
        let path = format!("/channels/{channel}/messages/{id}");
        self.call(Method::PATCH, &path, "改消息", |r| r.json(payload))
            .await
            .map(|_| ())
    }

    /// Downloads an attachment. Its address is signed, so it is never shown, and it lives
    /// on another host, so our token is not sent along.
    pub async fn attachment(&self, attachment: &Value) -> Result<Response> {
        let url = attachment["url"].as_str().context("附件没有下载地址")?;
        Ok(api::send(self.http.get(url), "下载附件").await?)
    }
}

/// The address people open for a message.
pub fn link(guild: &str, channel: &str, message: &str) -> String {
    format!("https://discord.com/channels/{guild}/{channel}/{message}")
}

/// `(guild, channel, message)` from such an address.
pub fn parse_link(text: &str) -> Option<(String, String, u64)> {
    let url = url::Url::parse(text).ok()?;
    let host = url.host_str()?;
    (host == "discord.com" || host.ends_with(".discord.com") || host == "discordapp.com")
        .then_some(())?;
    let parts: Vec<_> = url.path_segments()?.collect();
    match parts[..] {
        ["channels", guild, channel, message] => {
            Some((guild.into(), channel.into(), message.parse().ok()?))
        }
        _ => None,
    }
}

/// `90s`, `30m`, `2h` or `7d`, as the moment that long ago.
pub fn since(text: &str) -> Result<i64> {
    let wrong = "--since 的写法是 30m、2h、7d 这样";
    let unit = text.chars().next_back().context(wrong)?;
    let scale = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => anyhow::bail!(wrong),
    };
    let count: i64 = text[..text.len() - 1].parse().ok().context(wrong)?;
    anyhow::ensure!((0..=3650 * 86400 / scale).contains(&count), wrong);
    Ok(now() - count * scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_numbers_carry_their_time() {
        // The example in Discord's own documentation.
        assert_eq!(sent_at(175928847299117063), 1462015105);
        let id = snowflake(1462015105);
        assert!(id <= 175928847299117063 && sent_at(id) == 1462015105);
    }

    #[test]
    fn since_accepts_short_spans_only() {
        assert!((now() - since("2h").unwrap() - 7200).abs() <= 1);
        for bad in ["", "2", "h", "-1h", "2w", "两h", "99999999999999d"] {
            assert!(since(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_discord_links_are_message_links() {
        assert_eq!(
            parse_link("https://discord.com/channels/1/2/3"),
            Some(("1".into(), "2".into(), 3))
        );
        assert!(parse_link("https://ptb.discord.com/channels/1/2/3").is_some());
        assert!(parse_link("https://evildiscord.com/channels/1/2/3").is_none());
        assert!(parse_link("https://discord.com/channels/1/2").is_none());
    }
}
