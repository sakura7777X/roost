//! The real Telegram, over its own MTProto protocol. A bot moves up to 2 GB per file
//! this way, where the HTTP bot interface stops at 50 MB.
use std::{
    fs,
    future::Future,
    io::SeekFrom,
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{self, Poll},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::{StreamExt, stream};
use grammers_client::{Client, media::Media, message::InputMessage};
use grammers_mtsender::{
    AutoSleep, ConnectionParams, InvocationError, SenderPool, SenderPoolHandle,
};
use grammers_session::{
    Session, SessionData,
    storages::MemorySession,
    types::{DcOption, PeerId, PeerRef},
};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, ReadBuf};

use super::{Piece, Sink, Stored};
use crate::{
    creds::{Desk, Telegram},
    digest, setting, store,
};

/// Telegram's five data centres.
const DCS: std::ops::RangeInclusive<i32> = 1..=5;
/// What one download request brings.
const BLOCK: u64 = 512 * 1024;
/// Download requests in flight; grammers uses as many for uploads.
const LANES: usize = 4;
/// Nothing moving for this long means that the connection is gone.
const STALL: Duration = Duration::from_secs(180);
const RETRIES: u32 = 5;

pub struct Live {
    client: Client,
    channel: PeerRef,
    session: Arc<MemorySession>,
    /// Which token the session belongs to, as a digest.
    token: String,
    home: std::path::PathBuf,
    pool: SenderPoolHandle,
}

impl Drop for Live {
    fn drop(&mut self) {
        self.pool.quit();
    }
}

/// `tg.session`: what it takes to come back without signing in again.
#[derive(Serialize, Deserialize)]
struct Saved {
    token: String,
    home_dc: i32,
    dcs: Vec<DcOption>,
}

enum Refusal {
    /// The token or the saved session is no longer valid.
    Credentials(anyhow::Error),
    Other(anyhow::Error),
}

impl From<InvocationError> for Refusal {
    fn from(e: InvocationError) -> Self {
        let bad = match &e {
            InvocationError::Rpc(rpc) => rpc.code == 401 || rpc.is("ACCESS_TOKEN_*"),
            // How Telegram says that it does not know the saved key at all.
            InvocationError::Transport(_) => true,
            _ => false,
        };
        match bad {
            true => Self::Credentials(anyhow!("Telegram 不认这个 bot 的凭据：{e}")),
            false => Self::Other(anyhow!("Telegram：{e}")),
        }
    }
}
impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        Self::Other(e)
    }
}

fn plain(e: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("Telegram：{e}")
}

impl Live {
    pub async fn open(desk: &Desk) -> Result<Self> {
        // One at a time, or several commands starting together would each sign in anew.
        let lock = fs::File::create(desk.home.join("tg.lock"))?;
        let _lock = tokio::task::spawn_blocking(move || lock.lock().map(|_| lock)).await??;
        let attempt = async || {
            let wait = Duration::from_secs(60);
            tokio::time::timeout(wait, Self::enter(desk))
                .await
                .unwrap_or_else(|_| {
                    Err(Refusal::Other(anyhow!(
                        "一分钟都没连上 Telegram。这台机器可能连不到它，设 {}_TG_PROXY=socks5://主机:端口 再试",
                        crate::APP.to_uppercase()
                    )))
                })
        };
        match attempt().await {
            Ok(live) => Ok(live),
            Err(Refusal::Other(e)) => Err(e),
            Err(Refusal::Credentials(_)) => {
                let _ = fs::remove_file(desk.home.join("tg.session"));
                desk.refresh()
                    .await
                    .context("Telegram 凭据已失效，向服务器重新取也没成功")?;
                attempt().await.map_err(|e| match e {
                    Refusal::Credentials(e) | Refusal::Other(e) => e,
                })
            }
        }
    }

    async fn enter(desk: &Desk) -> std::result::Result<Self, Refusal> {
        let account = desk.creds().telegram.clone();
        let account = account.context("还没有配 Telegram")?;
        let token = digest(&account.token);
        let session = Arc::new(MemorySession::from(remembered(&desk.home, &token)));
        let pool = SenderPool::with_configuration(
            session.clone(),
            account.api_id,
            ConnectionParams {
                proxy_url: proxy()?,
                retry_policy: Box::new(AutoSleep {
                    tries: RETRIES.try_into().expect("not zero"),
                    threshold: Duration::from_secs(120),
                    io_errors_as_flood_of: Some(Duration::from_secs(2)),
                }),
                ..Default::default()
            },
        );
        let thin = pool.handle.thin.clone();
        let client = Client::new(pool.handle);
        tokio::spawn(pool.runner.run());
        if !client.is_authorized().await? {
            client
                .bot_sign_in(&account.token, &account.api_hash)
                .await?;
        }
        let live = Self {
            channel: warehouse(&client, &account).await?,
            client,
            session,
            token,
            home: desk.home.clone(),
            pool: thin,
        };
        live.remember()?;
        Ok(live)
    }

    fn remember(&self) -> Result<()> {
        let dcs = DCS
            .filter_map(|id| self.session.dc_option(id).ok().flatten())
            .collect();
        let saved = Saved {
            token: self.token.clone(),
            home_dc: self.session.home_dc_id().map_err(plain)?,
            dcs,
        };
        store(&self.home.join("tg.session"), &saved)
    }

    pub async fn put(&self, piece: &Piece<'_>) -> Result<i32> {
        let mut file = tokio::fs::File::open(piece.file).await?;
        file.seek(SeekFrom::Start(piece.offset)).await?;
        let moved = Arc::new(AtomicU64::new(0));
        let mut source = Counted {
            inner: file.take(piece.size),
            moved: moved.clone(),
        };
        let size = piece.size as usize;
        let upload = self
            .client
            .upload_stream(&mut source, size, piece.name.clone());
        let uploaded = watched(&moved, upload).await?.map_err(plain)?;
        let message = InputMessage::new().text(&piece.caption).file(uploaded);
        let sent = tokio::time::timeout(STALL, self.client.send_message(self.channel, message))
            .await
            .context("Telegram 收下了文件，但没有确认消息")?
            .map_err(plain)?;
        // grammers reports 0 when it cannot find the message in Telegram's answer.
        ensure!(sent.id() != 0, "Telegram 没有给出消息号");
        Ok(sent.id())
    }

    async fn media(&self, ids: &[i32]) -> Result<Vec<Option<Media>>> {
        let ask = self.client.get_messages_by_id(self.channel, ids);
        let found = tokio::time::timeout(STALL, ask)
            .await
            .context("Telegram 没有回应")?
            .map_err(plain)?;
        // A deleted message may come back as an empty one.
        Ok(found
            .into_iter()
            .map(|m| m.and_then(|m| m.media()).filter(|m| m.size().is_some()))
            .collect())
    }

    pub async fn look(&self, ids: &[i32]) -> Result<Vec<Option<Stored>>> {
        let found = self.media(ids).await?;
        Ok(ids
            .iter()
            .zip(found)
            .map(|(id, media)| {
                let media = media?;
                let name = match &media {
                    Media::Document(d) => d.name().map(str::to_owned),
                    Media::Photo(_) => Some(format!("photo-{id}.jpg")),
                    _ => None,
                };
                Some(Stored {
                    name: name.unwrap_or_else(|| format!("file-{id}")),
                    size: media.size()? as u64,
                })
            })
            .collect())
    }

    /// Several requests travel at once and their blocks are put back in order. When one
    /// fails, the message is looked up again, since the permission to read its file lapses
    /// after a while, and the download goes on from where it was.
    pub async fn take(&self, id: i32, sink: Sink<'_>) -> Result<()> {
        let (mut done, mut failed) = (0u64, 0);
        loop {
            let media = self.media(&[id]).await?.pop().flatten();
            let media = media.context("没有这条消息")?;
            let size = media.size().unwrap_or_default() as u64;
            let mut blocks = stream::iter(done / BLOCK..size.div_ceil(BLOCK))
                .map(|n| {
                    let mut at = self
                        .client
                        .iter_download(&media)
                        .chunk_size(BLOCK as i32)
                        .skip_chunks(n as i32);
                    async move { tokio::time::timeout(STALL, at.next()).await }
                })
                .buffered(LANES);
            let trouble = loop {
                match blocks.next().await {
                    None => break None,
                    Some(Ok(Ok(Some(data)))) => {
                        sink(&data)?;
                        done += data.len() as u64;
                        failed = 0;
                    }
                    Some(Ok(Ok(None))) => break Some(anyhow!("Telegram 少给了内容")),
                    Some(Ok(Err(e))) => break Some(plain(e)),
                    Some(Err(_)) => break Some(anyhow!("Telegram 没有回应")),
                }
            };
            match trouble {
                None => {
                    ensure!(done == size, "Telegram 给的内容和它说的大小不一样");
                    // Other data centres may have been met on the way.
                    return self.remember();
                }
                Some(e) => {
                    failed += 1;
                    // Only a full block can be continued after.
                    if failed > RETRIES || !done.is_multiple_of(BLOCK) {
                        return Err(e);
                    }
                    tokio::time::sleep(Duration::from_secs(1 << failed)).await;
                }
            }
        }
    }

    pub async fn discard(&self, ids: &[i32]) -> Result<()> {
        self.client
            .delete_messages(self.channel, ids)
            .await
            .map_err(plain)?;
        Ok(())
    }
}

/// The saved session, unless it is missing, unreadable or belongs to an earlier token.
fn remembered(home: &Path, token: &str) -> SessionData {
    let mut data = SessionData::default();
    let saved = fs::read(home.join("tg.session")).ok();
    let saved: Option<Saved> = saved.and_then(|text| serde_json::from_slice(&text).ok());
    if let Some(saved) = saved.filter(|s| s.token == token && DCS.contains(&s.home_dc)) {
        data.home_dc = saved.home_dc;
        data.dc_options
            .extend(saved.dcs.into_iter().map(|dc| (dc.id, dc)));
    }
    data
}

/// Telegram does not follow the system proxy, so it has a setting of its own.
fn proxy() -> Result<Option<String>> {
    let Some(text) = setting("TG_PROXY") else {
        return Ok(None);
    };
    let good = url::Url::parse(&text)
        .is_ok_and(|u| u.scheme() == "socks5" && u.host().is_some() && u.port().is_some());
    ensure!(
        good,
        "{}_TG_PROXY 要写成 socks5://主机:端口",
        crate::APP.to_uppercase()
    );
    Ok(Some(text))
}

/// A bot may name a channel it belongs to without knowing its access hash; Telegram's
/// answer then contains the real one, which differs for every bot.
async fn warehouse(client: &Client, account: &Telegram) -> std::result::Result<PeerRef, Refusal> {
    let id = PeerId::from_bot_api_dialog_id(account.channel).context("Telegram 频道编号不对")?;
    let peer = client.resolve_peer(id.to_ambient_ref()).await?;
    let peer = peer.to_ref().await.map_err(plain)?;
    Ok(peer.context("这个 bot 进不了仓库频道，确认它是频道管理员")?)
}

/// Runs an upload for as long as bytes keep leaving.
async fn watched<T>(moved: &AtomicU64, work: impl Future<Output = T>) -> Result<T> {
    tokio::pin!(work);
    loop {
        let before = moved.load(Ordering::Relaxed);
        tokio::select! {
            result = &mut work => return Ok(result),
            _ = tokio::time::sleep(STALL) => {
                if moved.load(Ordering::Relaxed) == before {
                    bail!("上传停住不动了，连接可能断了");
                }
            }
        }
    }
}

struct Counted<R> {
    inner: R,
    moved: Arc<AtomicU64>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Counted<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        let read = buf.filled().len() - before;
        self.moved.fetch_add(read as u64, Ordering::Relaxed);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_is_kept_for_its_own_token_only() {
        let home = tempfile::tempdir().unwrap();
        let mut dc = SessionData::default().dc_options[&4].clone();
        dc.auth_key = Some([7; 256]);
        let saved = Saved {
            token: digest("a"),
            home_dc: 4,
            dcs: vec![dc],
        };
        store(&home.path().join("tg.session"), &saved).unwrap();
        let same = remembered(home.path(), &digest("a"));
        assert_eq!(same.home_dc, 4);
        assert_eq!(same.dc_options[&4].auth_key, Some([7; 256]));
        assert_eq!(same.dc_options.len(), 5);
        let other = remembered(home.path(), &digest("b"));
        assert!(other.dc_options.values().all(|dc| dc.auth_key.is_none()));
    }
}
