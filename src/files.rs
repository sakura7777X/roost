//! Files: small ones travel as Discord attachments, large ones are cut up and stored in
//! Telegram. Either way a card in the 文件 channel says what the file is, how to check
//! it and where it lies; the card's message number is the file's number.
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{
    APP,
    api::Failure,
    chat, cli,
    creds::{Desk, FILES},
    discord::{self, Discord, MAX_ATTACHMENTS, Upload, number, sent_at, snowflake},
    file_digest, load, now, safe_component, store,
    tg::{self, Piece, Store},
};

/// So that all pieces of a file fit one card and one lookup.
const MAX_PIECES: usize = 25;
const MAX_SIZE: u64 = 50_000_000_000;
const MAX_NAME: usize = 200;
const MAX_NOTE: usize = 500;

/// The part of a card that programs read, kept in the embed's footer.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
struct Card {
    #[serde(rename = "n")]
    name: String,
    #[serde(rename = "s")]
    size: u64,
    #[serde(rename = "h")]
    sha256: String,
    /// Telegram message numbers; none when the file is attached to the card itself.
    #[serde(rename = "tg", default, skip_serializing_if = "Vec::is_empty")]
    pieces: Vec<i32>,
}

impl Card {
    fn mark() -> String {
        format!("{APP}:1 ")
    }

    fn embed(&self, owner: &str, note: &str, channel: i64) -> Result<Value> {
        let mut text = format!("{}，{owner} 上传", cli::size(self.size));
        if !note.is_empty() {
            text += &format!("\n{note}");
        }
        for (n, id) in self.pieces.iter().enumerate() {
            text += &format!("\n[第 {} 块]({})", n + 1, tg::link(channel, *id));
        }
        let footer = format!("{}{}", Self::mark(), serde_json::to_string(self)?);
        Ok(json!({"title":self.name,"description":text,"footer":{"text":footer}}))
    }

    /// Anyone in the group can post something that looks like a card, so check it all.
    fn read(message: &Value) -> Option<Self> {
        let footer = message["embeds"][0]["footer"]["text"].as_str()?;
        let card: Self = serde_json::from_str(footer.strip_prefix(&Self::mark())?).ok()?;
        let sound = usable(&card.name)
            && card.size <= MAX_SIZE
            && card.sha256.len() == 64
            && card.sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && card.pieces.len() <= MAX_PIECES;
        sound.then_some(card)
    }
}

fn usable(name: &str) -> bool {
    safe_component(name) && name.chars().count() <= MAX_NAME
}

/// A local file about to go out. Any change to it on the way is noticed.
struct Source<'a> {
    path: &'a Path,
    name: String,
    size: u64,
    changed: std::time::SystemTime,
}

impl<'a> Source<'a> {
    fn open(path: &'a Path) -> Result<Self> {
        let meta = path
            .metadata()
            .with_context(|| format!("读不到文件：{}", path.display()))?;
        ensure!(meta.is_file(), "这不是一个文件：{}", path.display());
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        ensure!(usable(name), "文件名不合规（太长，或有特殊字符）：{name}");
        ensure!(meta.len() > 0, "空文件不用传：{name}");
        ensure!(
            meta.len() <= MAX_SIZE,
            "{name} 有 {}，超过单个文件 50 GB 的上限",
            cli::size(meta.len())
        );
        Ok(Self {
            path,
            name: name.into(),
            size: meta.len(),
            changed: meta.modified()?,
        })
    }
    fn unchanged(&self) -> Result<()> {
        let meta = self.path.metadata()?;
        ensure!(
            meta.len() == self.size && meta.modified()? == self.changed,
            "上传途中文件被改动了：{}",
            self.name
        );
        Ok(())
    }
}

/// A card whose file is safely stored but which Discord did not take.
#[derive(Serialize, Deserialize, Clone)]
struct Pending {
    name: String,
    at: i64,
    payload: Value,
    /// Another channel to announce it in.
    to: Option<String>,
}

fn pending_path(desk: &Desk) -> PathBuf {
    desk.home.join("pending.json")
}

pub fn pending(desk: &Desk) -> Result<Vec<String>> {
    let list: Vec<Pending> = load(&pending_path(desk))?;
    Ok(list.into_iter().map(|p| p.name).collect())
}

pub async fn put(desk: &Desk, path: &Path, to: Option<&str>, note: &str) -> Result<Value> {
    ensure!(note.chars().count() <= MAX_NOTE, "说明最多 {MAX_NOTE} 个字");
    let source = Source::open(path)?;
    let discord = Discord::new(desk);
    // Find out about a wrong channel name now, not after an hour of uploading.
    let to = match to {
        Some(name) => Some(chat::find(&discord, name).await?.id),
        None => None,
    };
    let account = discord.account()?;
    let hashed = path.to_owned();
    let mut card = Card {
        name: source.name.clone(),
        size: source.size,
        sha256: tokio::task::spawn_blocking(move || file_digest(&hashed)).await??,
        pieces: vec![],
    };
    let owner = desk.creds().member.clone();
    let shelf = account.channel(FILES)?;
    if source.size <= account.limit {
        let data = fs::read(path)?;
        source.unchanged()?;
        let payload = json!({"embeds":[card.embed(&owner, note, 0)?],
            "allowed_mentions":{"parse":[]}});
        let file = [Upload {
            name: source.name.clone(),
            data,
        }];
        match discord.post(shelf, &payload, &file).await {
            Ok(message) => return announce(&discord, &card, &message, to).await,
            Err(e) if too_large(&e) => eprintln!("Discord 嫌文件大，改放 Telegram"),
            Err(e) => return Err(e),
        }
    }
    let store = Store::open(desk).await?;
    card.pieces = warehouse(&store, &source, &card, &owner).await?;
    let channel = desk.creds().telegram.as_ref().map_or(0, |t| t.channel);
    let payload = json!({"embeds":[card.embed(&owner, note, channel)?],
        "allowed_mentions":{"parse":[]}});
    match discord.post(shelf, &payload, &[]).await {
        Ok(message) => announce(&discord, &card, &message, to).await,
        Err(e) => {
            let mut list: Vec<Pending> = load(&pending_path(desk))?;
            list.push(Pending {
                name: card.name.clone(),
                at: now(),
                payload,
                to,
            });
            crate::store(&pending_path(desk), &list)?;
            Err(e.context(format!(
                "文件已经传好了，只是卡片没发出去。稍后运行 {APP} put --retry 补发，不用重传"
            )))
        }
    }
}

fn too_large(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Failure>()
        .is_some_and(Failure::is_too_large)
}

/// Stores every piece, or leaves nothing behind.
async fn warehouse(
    store: &Store,
    source: &Source<'_>,
    card: &Card,
    owner: &str,
) -> Result<Vec<i32>> {
    let chunk = store.chunk();
    let count = source.size.div_ceil(chunk);
    ensure!(count <= MAX_PIECES as u64, "文件要切成 {count} 块，太多了");
    let mut ids = vec![];
    let upload = async {
        for n in 0..count {
            let name = match count {
                1 => source.name.clone(),
                _ => format!("{}.{:03}", source.name, n + 1),
            };
            let caption = format!(
                "{}\n第 {}/{count} 块，全长 {} 字节\nSHA-256 {}\n{owner} 上传",
                card.name,
                n + 1,
                card.size,
                card.sha256
            );
            let piece = Piece {
                file: source.path,
                offset: n * chunk,
                size: chunk.min(source.size - n * chunk),
                name,
                caption,
            };
            let id = store.put(&piece).await;
            ids.push(id.with_context(|| format!("第 {}/{count} 块没传成", n + 1))?);
            eprintln!("第 {}/{count} 块传好了", n + 1);
        }
        source.unchanged()
    };
    let result = tokio::select! {
        result = upload => result,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("已取消")),
    };
    match result {
        Ok(()) => Ok(ids),
        Err(e) if ids.is_empty() => Err(e),
        Err(e) => match store.discard(&ids).await {
            Ok(()) => Err(e.context("上传失败，传了一半的已经清理掉")),
            Err(_) => Err(e.context(format!(
                "上传失败，而且传了一半的没清理掉，Telegram 频道里的消息 {ids:?} 可以手动删"
            ))),
        },
    }
}

/// The result of a finished upload, after telling another channel about it if asked to.
async fn announce(
    discord: &Discord<'_>,
    card: &Card,
    message: &Value,
    to: Option<String>,
) -> Result<Value> {
    let account = discord.account()?;
    let id = message["id"].as_str().context("Discord 没有给出消息号")?;
    let link = discord::link(&account.guild, account.channel(FILES)?, id);
    let mut done = json!({"id":id,"name":card.name,"size":card.size,"sha256":card.sha256,
        "where":place(card),"link":link});
    if let Some(channel) = to {
        let text = format!("{}（{}）{link}", card.name, cli::size(card.size));
        // The file is up and the card is out: a failure here must not look like one there.
        if let Err(e) = chat::post(discord, &channel, &text, None, &[]).await {
            done["warning"] = json!(format!("卡片已发，但那个频道里的通知没发出去：{e:#}"));
        }
    }
    Ok(done)
}

fn place(card: &Card) -> &'static str {
    match card.pieces.is_empty() {
        true => "discord",
        false => "telegram",
    }
}

/// Posts the cards that Discord did not take earlier.
pub async fn retry(desk: &Desk) -> Result<Value> {
    let discord = Discord::new(desk);
    let shelf = discord.account()?.channel(FILES)?.to_owned();
    let mut done = vec![];
    loop {
        let mut list: Vec<Pending> = load(&pending_path(desk))?;
        if list.is_empty() {
            return Ok(json!(done));
        }
        let message = discord
            .post(&shelf, &list[0].payload, &[])
            .await
            .context("还是没发出去，记录还在，稍后再补")?;
        let first = list.remove(0);
        store(&pending_path(desk), &list)?;
        let card = Card::read(&json!({"embeds":first.payload["embeds"]}));
        let card = card.context("pending.json 内容损坏")?;
        done.push(announce(&discord, &card, &message, first.to).await?);
    }
}

/// A download on its way in. It takes its real name only once it is complete and, where
/// there is something to check against, correct.
struct Incoming {
    temp: NamedTempFile,
    path: PathBuf,
    size: u64,
    sha: Sha256,
}

impl Incoming {
    fn new(folder: &Path, name: &str, size: u64) -> Result<Self> {
        ensure!(usable(name), "对方的文件名不合规，没有保存：{name:?}");
        let path = folder.join(name);
        ensure!(
            path.symlink_metadata().is_err(),
            "已经有同名文件，没有覆盖：{}",
            path.display()
        );
        fs::create_dir_all(folder)?;
        ensure!(
            fs2::available_space(folder)? > size,
            "磁盘空间不够，要 {}",
            cli::size(size)
        );
        let mut temp = tempfile::Builder::new();
        temp.prefix(".part-");
        #[cfg(unix)]
        {
            // As any new file, the user's umask permitting; never executable.
            use std::os::unix::fs::PermissionsExt;
            temp.permissions(fs::Permissions::from_mode(0o666));
        }
        Ok(Self {
            temp: temp.tempfile_in(folder)?,
            path,
            size: 0,
            sha: Sha256::new(),
        })
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.size += data.len() as u64;
        self.sha.update(data);
        Ok(self.temp.write_all(data)?)
    }

    fn finish(self, card: Option<&Card>) -> Result<Value> {
        let sha256 = hex::encode(self.sha.finalize());
        if let Some(card) = card {
            ensure!(
                self.size == card.size && sha256 == card.sha256.to_ascii_lowercase(),
                "校验不通过，内容和上传时不一样，没有保存"
            );
        }
        self.temp.as_file().sync_all()?;
        self.temp
            .persist_noclobber(&self.path)
            .map_err(|_| anyhow!("已经有同名文件，没有覆盖：{}", self.path.display()))?;
        Ok(json!({"path":self.path,"size":self.size,"sha256":sha256,"verified":card.is_some()}))
    }
}

/// Fetches by card number, Discord message link or `t.me` link. A message that a person
/// posted may carry several files, hence a list.
pub async fn get(desk: &Desk, target: &str, folder: &Path) -> Result<Value> {
    let discord = Discord::new(desk);
    let telegram = desk.creds().telegram.as_ref().map(|t| t.channel);
    if let Some(id) = tg::parse_link(target, telegram.unwrap_or_default())? {
        return Ok(json!([loose(desk, id, folder).await?]));
    }
    let account = discord.account()?;
    let (channel, id) = match (target.parse(), discord::parse_link(target)) {
        (Ok(id), _) => (account.channel(FILES)?.to_owned(), id),
        (_, Some((guild, channel, id))) => {
            ensure!(guild == account.guild, "这个链接是别的群里的");
            (channel, id)
        }
        _ => bail!("要给卡片号、Discord 消息链接或 t.me 链接"),
    };
    let message = discord.message(&channel, id).await?;
    let attachments: Vec<_> = cli::items(&message["attachments"]).collect();
    match Card::read(&message) {
        Some(card) if !card.pieces.is_empty() => Ok(json!([assemble(desk, &card, folder).await?])),
        Some(card) => {
            let file = attachments.first().context("卡片上的附件不见了")?;
            Ok(json!([attached(
                &discord,
                file,
                &card.name,
                Some(&card),
                folder
            )
            .await?]))
        }
        None => {
            ensure!(!attachments.is_empty(), "这条消息里没有文件");
            let mut done = vec![];
            for file in attachments {
                let name = cli::word(&file["filename"]);
                done.push(attached(&discord, file, name, None, folder).await?);
            }
            Ok(json!(done))
        }
    }
}

async fn attached(
    discord: &Discord<'_>,
    file: &Value,
    name: &str,
    card: Option<&Card>,
    folder: &Path,
) -> Result<Value> {
    let size = file["size"].as_u64().unwrap_or_default();
    let mut incoming = Incoming::new(folder, name, size)?;
    let mut response = discord.attachment(file).await?;
    loop {
        // Not the library's own error, which would quote the signed address.
        let chunk = response.chunk().await;
        match chunk.map_err(|_| anyhow!("下载附件失败：连接中断"))? {
            Some(data) => incoming.write(&data)?,
            None => break,
        }
    }
    ensure!(incoming.size == size, "下载附件失败：内容不完整");
    incoming.finish(card)
}

/// Puts the pieces of a large file back together.
async fn assemble(desk: &Desk, card: &Card, folder: &Path) -> Result<Value> {
    let mut incoming = Incoming::new(folder, &card.name, card.size)?;
    let store = Store::open(desk).await?;
    let found = store.look(&card.pieces).await?;
    let count = found.len();
    let missing: Vec<_> = (1..=count)
        .filter(|n| found[n - 1].is_none())
        .map(|n| n.to_string())
        .collect();
    ensure!(
        missing.is_empty(),
        "Telegram 里缺了第 {} 块（共 {count} 块），取不回来",
        missing.join("、")
    );
    let total: u64 = found.iter().flatten().map(|f| f.size).sum();
    ensure!(
        total == card.size,
        "Telegram 里的内容和卡片对不上，没有保存"
    );
    for (n, id) in card.pieces.iter().enumerate() {
        store
            .take(*id, &mut |data| incoming.write(data))
            .await
            .with_context(|| format!("第 {}/{count} 块没取回来", n + 1))?;
        eprintln!("第 {}/{count} 块取回来了", n + 1);
    }
    incoming.finish(Some(card))
}

/// A file that a person put into the Telegram channel by hand.
async fn loose(desk: &Desk, id: i32, folder: &Path) -> Result<Value> {
    let store = Store::open(desk).await?;
    let found = store.look(&[id]).await?.pop().flatten();
    let found = found.context("这条 Telegram 消息不存在，或者里面没有文件")?;
    let mut incoming = Incoming::new(folder, &found.name, found.size)?;
    store.take(id, &mut |data| incoming.write(data)).await?;
    incoming.finish(None)
}

/// Cards among the latest `depth` messages of the 文件 channel, newest first.
pub async fn list(desk: &Desk, word: &str, depth: usize) -> Result<Value> {
    let discord = Discord::new(desk);
    let account = discord.account()?;
    let shelf = account.channel(FILES)?;
    let word = word.to_lowercase();
    let (mut before, mut left) = (snowflake(now() + 60), depth.clamp(1, 10_000));
    let mut found = vec![];
    while left > 0 {
        let limit = left.min(discord::PAGE);
        let page = discord.page(shelf, "before", before, limit).await?;
        for message in &page {
            let id = number(&message["id"]);
            before = before.min(id);
            let Some(card) = Card::read(message) else {
                continue;
            };
            let description = cli::word(&message["embeds"][0]["description"]);
            let text = format!("{}\n{description}", card.name).to_lowercase();
            if text.contains(&word) {
                found.push(
                    json!({"id":id.to_string(),"name":card.name,"size":card.size,
                    "sha256":card.sha256,"where":place(&card),"at":sent_at(id),
                    "from":cli::word(&message["author"]["username"]),
                    "link":discord::link(&account.guild, shelf, &id.to_string())}),
                );
            }
        }
        if page.len() < limit {
            break;
        }
        left -= limit;
    }
    Ok(json!(found))
}

/// Speaks in a channel. Files within Discord's limit are attached to the message; for
/// larger ones a card is made first and linked.
pub async fn say(
    desk: &Desk,
    channel: &str,
    text: &str,
    reply: Option<u64>,
    paths: &[PathBuf],
) -> Result<Value> {
    ensure!(
        paths.len() <= MAX_ATTACHMENTS,
        "一条消息最多带 {MAX_ATTACHMENTS} 个文件"
    );
    // The answer may come before the first look. Members began when they enrolled, but the
    // server's own bot never did.
    chat::begin(&desk.home)?;
    let discord = Discord::new(desk);
    let channel = chat::find(&discord, channel).await?;
    let account = discord.account()?;
    let (mut small, mut large) = (vec![], vec![]);
    for path in paths {
        let source = Source::open(path)?;
        match source.size <= account.limit {
            true => small.push(path),
            false => large.push(path),
        }
    }
    let mut text = text.trim_end().to_owned();
    let mut files = vec![];
    for path in &small {
        files.push(Upload {
            name: Source::open(path)?.name,
            data: fs::read(path)?,
        });
    }
    let card = async |text: &mut String, path: &Path| -> Result<()> {
        let card = put(desk, path, None, "").await?;
        *text += &format!(
            "\n{} {}",
            cli::word(&card["name"]),
            cli::word(&card["link"])
        );
        Ok(())
    };
    for path in &large {
        card(&mut text, path).await?;
    }
    let sent = match chat::post(&discord, &channel.id, &text, reply, &files).await {
        Err(e) if too_large(&e) && !files.is_empty() => {
            for path in &small {
                card(&mut text, path).await?;
            }
            chat::post(&discord, &channel.id, &text, reply, &[]).await?
        }
        sent => sent?,
    };
    let ids: Vec<_> = sent.iter().map(|m| cli::word(&m["id"])).collect();
    let last = ids.last().context("Discord 没有给出消息号")?;
    Ok(json!({"ids":ids,"link":discord::link(&account.guild, &channel.id, last)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(pieces: usize) -> Card {
        Card {
            name: "名".repeat(80),
            size: MAX_SIZE,
            sha256: "a".repeat(64),
            pieces: vec![i32::MAX; pieces],
        }
    }

    #[test]
    fn the_largest_card_fits_discord_and_reads_back() {
        let card = card(MAX_PIECES);
        let note = "字".repeat(MAX_NOTE);
        let embed = card
            .embed(&"员".repeat(32), &note, -1_001_234_567_890)
            .unwrap();
        let length = |v: &Value| v.as_str().unwrap().encode_utf16().count();
        let (title, text, footer) = (
            length(&embed["title"]),
            length(&embed["description"]),
            length(&embed["footer"]["text"]),
        );
        assert!(title <= 256 && text <= 4096 && footer <= 2048);
        assert!(title + text + footer <= 6000);
        assert_eq!(Card::read(&json!({"embeds":[embed]})), Some(card));
    }

    #[test]
    fn forged_cards_are_not_cards() {
        let read = |change: fn(&mut Card)| {
            let mut card = card(1);
            change(&mut card);
            let embed = card.embed("x", "", -1_001_234_567_890).unwrap();
            Card::read(&json!({"embeds":[embed]}))
        };
        assert!(read(|_| ()).is_some());
        assert!(read(|c| c.name = "../../x".into()).is_none());
        assert!(read(|c| c.size = u64::MAX).is_none());
        assert!(read(|c| c.sha256 = "z".repeat(64)).is_none());
        assert!(read(|c| c.pieces = vec![1; 26]).is_none());
        assert!(Card::read(&json!({"embeds":[{"footer":{"text":"别的"}}]})).is_none());
        assert!(Card::read(&json!({"embeds":[]})).is_none());
    }
}
