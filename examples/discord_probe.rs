//! Step 0 for Discord: can it be reached, can one bot read another, and how large may an
//! attachment be. `cargo run --example discord_probe -- --help`
mod common;

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use common::{record, secret, trial};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use shared::{api, discord};

const ROOT: &str = "https://discord.com/api/v10";

#[derive(Parser)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// D3：这台机器连不连得到 Discord。不需要任何凭据
    Reach,
    /// D1 和 D2：A 发 B 读；试 1、9、15、30 MB 的附件。发出的消息最后都会删掉
    Bots {
        #[arg(long)]
        guild: String,
        /// 在哪个频道里试
        #[arg(long, default_value = "大厅")]
        channel: String,
        #[arg(long)]
        a_token_file: PathBuf,
        #[arg(long)]
        b_token_file: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Args::parse().command {
        Command::Reach => {
            let request = api::client().get(format!("{ROOT}/gateway"));
            trial("D3", async {
                api::fetch(request, "连 Discord").await?;
                Ok(json!("连得到"))
            })
            .await?;
        }
        Command::Bots {
            guild,
            channel,
            a_token_file,
            b_token_file,
        } => {
            let (a, b) = (secret(&a_token_file)?, secret(&b_token_file)?);
            let found = discord::text_channels(&a, &guild).await?;
            let channel = found.into_iter().find(|c| c.name == channel);
            let channel = channel.context("群里没有这个频道")?.id;
            trial("D1", one_reads_the_other(&a, &b, &channel)).await?;
            let mut largest = 0;
            for size in [1, 9, 15, 30] {
                if attach(&a, &channel, size).await? {
                    largest = size;
                }
            }
            record("D2", largest > 0, json!({"largest_accepted_mb":largest}))?;
        }
    }
    Ok(())
}

fn call(token: &str, method: reqwest::Method, path: String) -> reqwest::RequestBuilder {
    api::client()
        .request(method, format!("{ROOT}{path}"))
        .header("authorization", format!("Bot {token}"))
}

async fn remove(token: &str, channel: &str, message: &Value) -> Result<()> {
    let id = message["id"].as_str().context("没有消息号")?;
    let path = format!("/channels/{channel}/messages/{id}");
    api::send(call(token, reqwest::Method::DELETE, path), "删消息").await?;
    Ok(())
}

async fn one_reads_the_other(a: &str, b: &str, channel: &str) -> Result<Value> {
    let words = format!("探针 {}", shared::now());
    let post = call(
        a,
        reqwest::Method::POST,
        format!("/channels/{channel}/messages"),
    )
    .json(&json!({"content":words,"embeds":[{"title":"卡片","footer":{"text":words}}]}));
    let sent = api::fetch(post, "A 发消息").await?;
    let id = sent["id"].as_str().context("没有消息号")?;
    let path = format!("/channels/{channel}/messages/{id}");
    let seen = api::fetch(call(b, reqwest::Method::GET, path), "B 读消息").await;
    remove(a, channel, &sent).await?;
    let seen = seen?;
    ensure!(
        seen["content"] == words.as_str(),
        "B 看到的正文是空的：B 的 Message Content Intent 没打开"
    );
    // File cards live in embeds, which the same switch hides.
    ensure!(
        seen["embeds"][0]["footer"]["text"] == words.as_str(),
        "B 看不到卡片"
    );
    Ok(json!("B 读得到 A 的正文和卡片"))
}

async fn attach(token: &str, channel: &str, mb: usize) -> Result<bool> {
    let part = Part::bytes(vec![0u8; mb << 20]).file_name(format!("{mb}mb.bin"));
    let form = Form::new()
        .text(
            "payload_json",
            json!({"content":format!("探针 {mb} MB")}).to_string(),
        )
        .part("files[0]", part);
    let path = format!("/channels/{channel}/messages");
    let post = call(token, reqwest::Method::POST, path).multipart(form);
    let test = format!("D2-{mb}MB");
    match api::fetch(post, "发附件").await {
        Ok(sent) => {
            record(&test, true, json!("收下了"))?;
            remove(token, channel, &sent).await?;
            Ok(true)
        }
        Err(e) => {
            let details = json!({"status":e.status,"code":e.code,
                "seen_as_too_large":e.is_too_large(),"error":e.to_string()});
            record(&test, false, details)?;
            Ok(false)
        }
    }
}
