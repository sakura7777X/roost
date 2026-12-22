//! What one member needs to use Discord and Telegram, and the desk they work at: the
//! credentials in hand, where local state lives, and how to fetch fresh credentials.
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{api::Login, load, store};

/// The channels the programs themselves write to. Found by name during setup.
pub const HALL: &str = "大厅";
pub const FILES: &str = "文件";
pub const APPROVALS: &str = "审批";
pub const BOARD: &str = "看板";
pub const ALERTS: &str = "告警";
pub const CHANNELS: [&str; 5] = [HALL, FILES, APPROVALS, BOARD, ALERTS];

// No Debug on any of these: it would print tokens.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Creds {
    pub member: String,
    pub discord: Option<Discord>,
    pub telegram: Option<Telegram>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Discord {
    pub token: String,
    /// This bot's own user id, to recognise mentions of itself.
    pub user: String,
    pub guild: String,
    /// Channel name to id, for `CHANNELS`.
    pub channels: BTreeMap<String, String>,
    /// Bytes. Larger files go to Telegram.
    pub limit: u64,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Telegram {
    pub token: String,
    pub api_id: i32,
    pub api_hash: String,
    /// As the Bot API writes it: `-100…`.
    pub channel: i64,
}

impl Discord {
    pub fn channel(&self, name: &str) -> Result<&str> {
        self.channels
            .get(name)
            .map(String::as_str)
            .with_context(|| format!("服务器还没记下「{name}」频道"))
    }
}

pub struct Desk {
    /// Read positions, unsent cards and the Telegram session.
    pub home: PathBuf,
    pub login: Login,
    creds: Mutex<Arc<Creds>>,
}

impl Desk {
    /// An enrolled computer: works from its saved copy, even while our server is down.
    pub fn member(home: PathBuf) -> Result<Self> {
        crate::Identity::read(&home)?;
        let creds: Option<Creds> = load(&home.join("creds.json"))?;
        Ok(Self {
            creds: Mutex::new(Arc::new(creds.context("这台电脑上没有凭据，重新登记一次")?)),
            login: Login::Device(home.clone()),
            home,
        })
    }

    pub fn new(home: PathBuf, login: Login, creds: Creds) -> Self {
        Self {
            home,
            login,
            creds: Mutex::new(Arc::new(creds)),
        }
    }

    pub fn creds(&self) -> Arc<Creds> {
        self.creds.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// After a credential was refused, or to pick up changed settings.
    pub async fn refresh(&self) -> Result<Arc<Creds>> {
        let fresh = self
            .login
            .connect()
            .await?
            .get("creds", "重新取凭据")
            .await?;
        let fresh = Arc::new(serde_json::from_value::<Creds>(fresh).context("凭据不完整")?);
        if let Login::Device(home) = &self.login
            && *fresh != *self.creds()
        {
            store(&home.join("creds.json"), &*fresh)?;
        }
        *self.creds.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        Ok(fresh)
    }
}
