//! Step 0 for Telegram, through the very code the programs use. Bots A and B are two
//! members' bots. Each keeps its session in `tg-probe/a` and `tg-probe/b`.
//! `cargo run --example tg_probe -- --help`
mod common;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use common::{record, trial};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shared::{
    api::Login,
    creds::{Creds, Desk, Telegram},
    file_digest, private_dir, secret,
    tg::{self, Piece, Store},
};

#[derive(Parser)]
struct Probe {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Bots {
    #[arg(long)]
    api_id: i32,
    #[arg(long)]
    api_hash_file: PathBuf,
    #[arg(long)]
    a_token_file: PathBuf,
    #[arg(long)]
    b_token_file: PathBuf,
    /// 仓库频道编号，-100 开头；用 channel 命令查
    #[arg(long, allow_negative_numbers = true)]
    channel: i64,
}

#[derive(Subcommand)]
enum Command {
    /// T9：这台机器连不连得到 Telegram 的五个机房。不需要任何凭据
    Reach,
    /// 查仓库频道编号：运行后在频道里随便发一条
    Channel {
        #[arg(long)]
        a_token_file: PathBuf,
    },
    /// T1 / T5：A 传一个文件，全新目录里的 B 取回来比对（也就验证了 T3）
    Round {
        #[command(flatten)]
        bots: Bots,
        /// T1 用 1500，T5 用 3000
        #[arg(long, default_value_t = 100)]
        mb: u64,
    },
    /// T2 第一步：A 传一个小文件，记下消息号。之后再把 B 加进频道
    Before {
        #[command(flatten)]
        bots: Bots,
    },
    /// T2 第二步：B 取加入之前的那条消息
    After {
        #[command(flatten)]
        bots: Bots,
        #[arg(long)]
        id: i32,
    },
    /// T4：同一个 bot 在两个目录里同时登录，各自上传下载
    Twice {
        #[command(flatten)]
        bots: Bots,
    },
    /// T6：删掉会话连续重新登录 5 次
    Relogin {
        #[command(flatten)]
        bots: Bots,
    },
    /// T7：A 删 B 发的消息，应该删不掉
    Delete {
        #[command(flatten)]
        bots: Bots,
    },
    /// T8：在 BotFather 里对 A 执行 /revoke 之后运行，看 A 原来的会话还能不能用
    Revoked {
        #[command(flatten)]
        bots: Bots,
    },
}

const HOME: &str = "tg-probe";

impl Bots {
    /// A bot working from its own directory, as if on its own machine.
    async fn open(&self, token: &Path, dir: &str) -> Result<Store> {
        let home = Path::new(HOME).join(dir);
        private_dir(&home)?;
        let creds = Creds {
            member: dir.into(),
            discord: None,
            telegram: Some(Telegram {
                token: secret(token)?,
                api_id: self.api_id,
                api_hash: secret(&self.api_hash_file)?,
                channel: self.channel,
            }),
        };
        // There is no server to fetch fresh credentials from: a refusal stays one.
        Store::open(&Desk::new(home.clone(), Login::Host(home), creds)).await
    }
    async fn a(&self) -> Result<Store> {
        self.open(&self.a_token_file, "a").await
    }
    async fn b(&self) -> Result<Store> {
        self.open(&self.b_token_file, "b").await
    }
}

fn forget(dir: &str) {
    let _ = fs::remove_file(Path::new(HOME).join(dir).join("tg.session"));
}

/// A file whose every megabyte differs.
fn sample(name: &str, mb: u64) -> Result<PathBuf> {
    fs::create_dir_all(HOME)?;
    let path = Path::new(HOME).join(name);
    let mut file = std::io::BufWriter::new(fs::File::create(&path)?);
    let mut block = vec![0u8; 1 << 20];
    for n in 0..mb {
        for (at, byte) in block.iter_mut().enumerate() {
            *byte = (at as u64 * 31 + n * 7 + at as u64 / 4096) as u8;
        }
        file.write_all(&block)?;
    }
    file.flush()?;
    Ok(path)
}

async fn upload(store: &Store, path: &Path) -> Result<Vec<i32>> {
    let size = fs::metadata(path)?.len();
    let mut ids = vec![];
    for n in 0..size.div_ceil(store.chunk()) {
        let offset = n * store.chunk();
        let piece = Piece {
            file: path,
            offset,
            size: store.chunk().min(size - offset),
            name: format!("probe.{:03}", n + 1),
            caption: "探针，可以删".into(),
        };
        ids.push(store.put(&piece).await?);
        println!("第 {} 块传上去了", n + 1);
    }
    Ok(ids)
}

async fn download(store: &Store, ids: &[i32]) -> Result<String> {
    let mut sha = Sha256::new();
    for id in ids {
        store
            .take(*id, &mut |data| {
                sha.update(data);
                Ok(())
            })
            .await?;
    }
    Ok(hex::encode(sha.finalize()))
}

fn speed(mb: u64, since: Instant) -> f64 {
    (mb as f64 / since.elapsed().as_secs_f64() * 10.).round() / 10.
}

async fn round(bots: &Bots, mb: u64) -> Result<Value> {
    let path = sample("round.bin", mb)?;
    let (a, started) = (bots.a().await?, Instant::now());
    let ids = upload(&a, &path).await?;
    let up = speed(mb, started);
    forget("b");
    let (b, started) = (bots.b().await?, Instant::now());
    let got = download(&b, &ids).await;
    let down = speed(mb, started);
    a.discard(&ids).await?;
    let same = got? == file_digest(&path)?;
    fs::remove_file(&path)?;
    ensure!(same, "B 取回来的和 A 传上去的不一样");
    Ok(json!({"mb":mb,"pieces":ids.len(),"up_mb_per_s":up,"down_mb_per_s":down}))
}

async fn twice(bots: &Bots) -> Result<Value> {
    let path = sample("twice.bin", 50)?;
    let expected = file_digest(&path)?;
    let one = async |dir: &str| -> Result<()> {
        let store = bots.open(&bots.a_token_file, dir).await?;
        let ids = upload(&store, &path).await?;
        let got = download(&store, &ids).await?;
        store.discard(&ids).await?;
        ensure!(got == expected, "{dir} 取回来的内容不对");
        Ok(())
    };
    tokio::try_join!(one("a"), one("a-second"))?;
    Ok(json!("两边互不影响"))
}

async fn relogin(bots: &Bots) -> Result<Value> {
    let mut seconds = vec![];
    for _ in 0..5 {
        forget("a");
        let started = Instant::now();
        bots.a().await?;
        seconds.push(started.elapsed().as_secs());
    }
    // A wait that Telegram asks for shows up as time; one over two minutes as an error.
    Ok(json!({"seconds":seconds}))
}

async fn delete(bots: &Bots) -> Result<Value> {
    let path = sample("delete.bin", 1)?;
    let (a, b) = (bots.a().await?, bots.b().await?);
    let ids = upload(&b, &path).await?;
    let said = a.discard(&ids).await.err().map(|e| e.to_string());
    let alive = b.look(&ids).await?[0].is_some();
    if alive {
        b.discard(&ids).await?;
    }
    ensure!(
        alive,
        "A 把 B 的消息删掉了：检查 bot 的频道权限是不是只勾了「发布消息」"
    );
    Ok(json!({"answer":said}))
}

/// Asks a data centre to begin a key exchange and checks that the answer is Telegram's.
/// An open port proves nothing: some networks accept every connection and drop it later.
async fn greet(address: std::net::SocketAddrV4) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let nonce = *uuid::Uuid::new_v4().as_bytes();
    let mut hello = vec![0xef, 10]; // the short framing, and 40 bytes in words of four
    hello.extend([0; 8]); // no key yet
    hello.extend(((shared::now() as u64) << 32).to_le_bytes());
    hello.extend(20u32.to_le_bytes());
    hello.extend(0xbe7e_8ef1_u32.to_le_bytes()); // req_pq_multi
    hello.extend(nonce);
    let mut stream = tokio::net::TcpStream::connect(address).await?;
    stream.write_all(&hello).await?;
    let mut answer = [0u8; 41];
    stream.read_exact(&mut answer).await?;
    let known = answer[21..25] == 0x0516_2463_u32.to_le_bytes() && answer[25..41] == nonce;
    ensure!(known, "对面不是 Telegram");
    Ok(())
}

async fn reach() -> Result<()> {
    let known = grammers_session::SessionData::default().dc_options;
    for id in 1..=5 {
        let started = Instant::now();
        let work = async {
            let wait = Duration::from_secs(10);
            let answer = tokio::time::timeout(wait, greet(known[&id].ipv4)).await;
            answer.context("十秒没有回应")??;
            Ok(json!({"milliseconds":started.elapsed().as_millis() as u64}))
        };
        trial(&format!("T9-dc{id}"), work).await?;
    }
    println!(
        "有一个没过就不算通。可以设 ROOST_TG_PROXY=socks5://主机:端口，再用 round 试（reach 只测直连）"
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    match Probe::parse().command {
        Command::Reach => reach().await?,
        Command::Channel { a_token_file } => {
            println!("现在请在仓库频道里随便发一条消息……");
            let (id, title) = tg::await_channel(&secret(&a_token_file)?).await?;
            println!("「{title}」的编号是 {id}");
        }
        Command::Round { bots, mb } => {
            let test = if mb > 2000 { "T5" } else { "T1+T3" };
            trial(test, round(&bots, mb)).await?;
        }
        Command::Before { bots } => {
            let path = sample("late.bin", 1)?;
            let id = upload(&bots.a().await?, &path).await?[0];
            println!("消息号 {id}。现在把 B 加为频道管理员，然后运行 after --id {id}");
        }
        Command::After { bots, id } => {
            let work = async {
                let got = download(&bots.b().await?, &[id]).await?;
                let expected = file_digest(&Path::new(HOME).join("late.bin"));
                ensure!(got == expected.context("先运行 before")?, "内容不对");
                bots.a().await?.discard(&[id]).await?;
                Ok(json!("取得到加入之前的消息"))
            };
            trial("T2", work).await?;
        }
        Command::Twice { bots } => {
            trial("T4", twice(&bots)).await?;
        }
        Command::Relogin { bots } => {
            trial("T6", relogin(&bots)).await?;
        }
        Command::Delete { bots } => {
            trial("T7", delete(&bots)).await?;
        }
        Command::Revoked { bots } => {
            let saved = Path::new(HOME).join("a/tg.session").exists();
            ensure!(saved, "没有 A 原来的会话，先在 /revoke 之前跑一次别的测试");
            // Works only if the old session does: the old token can no longer sign in.
            let alive = bots.a().await;
            let cut = alive.is_err();
            let said = alive.err().map(|e| format!("{e:#}"));
            record("T8", cut, json!({"old_session_cut_off":cut,"answer":said}))?;
        }
    }
    Ok(())
}
