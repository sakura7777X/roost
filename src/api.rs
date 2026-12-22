//! Every outbound HTTP request goes through here, and so does everything that may be
//! said about one that failed: a status, a code and our own words. Never an address,
//! a header or the library's error text, since any of those can carry a credential.
use std::{
    fmt,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use reqwest::{Client, RequestBuilder, Response, redirect::Policy};
use serde_json::{Value, json};

use crate::{Identity, VERSION, load, signing_input, site_url};

/// A request that did not succeed.
#[derive(Debug)]
pub struct Failure {
    what: &'static str,
    /// `None` when no answer arrived at all.
    pub status: Option<u16>,
    /// Discord's numeric code, when it sent one.
    pub code: Option<i64>,
    /// Our own server's short reason, such as `not_found`.
    pub reason: String,
    /// How long the service asked us to wait.
    pub retry_after: Option<f64>,
}

impl std::error::Error for Failure {}
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let gap = if self.what.ends_with(|c: char| c.is_ascii()) {
            " "
        } else {
            ""
        };
        write!(f, "{}{gap}失败：", self.what)?;
        match (self.status, self.code) {
            (None, _) => write!(f, "{}", self.reason),
            (Some(status), Some(code)) => write!(f, "HTTP {status}，代码 {code}"),
            (Some(status), None) if self.reason.is_empty() => write!(f, "HTTP {status}"),
            (Some(status), None) => write!(f, "HTTP {status}，{}", explain(&self.reason)),
        }
    }
}

/// Our own server's reasons, in words.
fn explain(reason: &str) -> &str {
    match reason {
        "authentication_required" => "身份无效（设备可能已被吊销，或邀请码过期）",
        "not_found" => "没有这个东西",
        "invalid_input" => "内容不符合要求",
        "state_changed" => "状态已经变了",
        "label_taken" => "这个设备名已经有人用了，换一个 --label，或先在服务器上吊销旧设备",
        "already_pending" => "已经有一条同样的申请在等批准",
        "own_device" => "这是你自己的机器，不用申请",
        "too_long" => "申请的时长超过上限",
        "no_reason" => "申请要写理由",
        "busy" => "服务器正忙，稍后再试",
        "internal_error" => "服务器内部错误",
        other => other,
    }
}

impl Failure {
    pub fn is_unauthorized(&self) -> bool {
        self.status == Some(401)
    }
    /// All three ways in which Discord says that a file is over its limit.
    pub fn is_too_large(&self) -> bool {
        self.status == Some(413) || matches!(self.code, Some(40005 | 50045))
    }
    fn unanswered(what: &'static str, error: reqwest::Error) -> Self {
        // The innermost cause is the operating system's or the TLS library's own message
        // ("connection refused", "unknown issuer"). Every layer above it may quote the URL.
        let error = error.without_url();
        let mut root: &dyn std::error::Error = &error;
        while let Some(next) = root.source() {
            root = next;
        }
        let cause = match std::ptr::eq(root, &error as &dyn std::error::Error) {
            true => String::new(),
            false => format!("（{root}）"),
        };
        let kind = match () {
            _ if error.is_timeout() => "等太久没有回应",
            _ if error.is_connect() => "连不上",
            _ => "连接中断",
        };
        Self {
            what,
            status: None,
            code: None,
            reason: format!("{kind}{cause}"),
            retry_after: None,
        }
    }
}

/// Sends a request. `what` names it in our own words, should it fail.
pub async fn send(
    request: RequestBuilder,
    what: &'static str,
) -> std::result::Result<Response, Failure> {
    let response = request
        .send()
        .await
        .map_err(|e| Failure::unanswered(what, e))?;
    if response.status().is_success() || response.status().as_u16() == 101 {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or_default();
    Err(Failure {
        what,
        status: Some(status),
        code: body["code"].as_i64(),
        reason: body["error"]
            .as_str()
            .filter(|s| s.len() <= 40)
            .unwrap_or_default()
            .to_owned(),
        retry_after: body["retry_after"].as_f64(),
    })
}

pub async fn fetch(
    request: RequestBuilder,
    what: &'static str,
) -> std::result::Result<Value, Failure> {
    let response = send(request, what).await?;
    response
        .json()
        .await
        .map_err(|e| Failure::unanswered(what, e))
}

/// For the wider network. Follows the system proxy and HTTPS_PROXY.
pub fn client() -> Client {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(300))
        .build()
        .expect("TLS backend")
}

/// Which way into our own server: as an enrolled computer, or by the door that only
/// administrators of the server's host can open.
#[derive(Clone)]
pub enum Login {
    Device(PathBuf),
    Host(PathBuf),
}

/// An open session with our own server.
pub struct Api {
    pub http: Client,
    pub base: String,
    pub token: String,
}

impl Login {
    pub async fn connect(&self) -> Result<Api> {
        match self {
            Self::Device(home) => Api::device(home).await,
            Self::Host(data) => Api::host(data),
        }
    }
}

impl Api {
    async fn device(home: &Path) -> Result<Self> {
        let me = Identity::read(home)?;
        let site = site_url(&me.server)?;
        let mut api = Self {
            http: client(),
            base: format!("{site}/api/v1"),
            token: String::new(),
        };
        let challenge = api
            .post("challenge", json!({"device":me.device}), "登录服务器")
            .await?;
        let nonce = challenge["nonce"].as_str().context("服务器的回答不完整")?;
        let signature = me.sign(&signing_input(&site, me.device, nonce))?;
        let login = api
            .post(
                "session",
                json!({"device":me.device,"nonce":nonce,"signature":signature,"version":VERSION}),
                "登录服务器",
            )
            .await?;
        api.token = login["token"]
            .as_str()
            .context("服务器的回答不完整")?
            .to_owned();
        Ok(api)
    }

    fn host(data: &Path) -> Result<Self> {
        let door: Value = load(&data.join("host.json"))?;
        let text = |key: &str| {
            door[key]
                .as_str()
                .map(str::to_owned)
                .context("服务没有在这个数据目录上运行，先启动 serve")
        };
        Ok(Self {
            // The service is on this machine: its key must never pass through a proxy.
            http: Client::builder()
                .redirect(Policy::none())
                .no_proxy()
                .connect_timeout(Duration::from_secs(5))
                .build()?,
            base: text("url")?,
            token: text("key")?,
        })
    }

    pub async fn get(&self, route: &str, what: &'static str) -> Result<Value, Failure> {
        let request = self.http.get(format!("{}/{route}", self.base));
        self.ask(request, what).await
    }
    pub async fn post(
        &self,
        route: &str,
        body: Value,
        what: &'static str,
    ) -> Result<Value, Failure> {
        let request = self.http.post(format!("{}/{route}", self.base)).json(&body);
        self.ask(request, what).await
    }
    async fn ask(&self, request: RequestBuilder, what: &'static str) -> Result<Value, Failure> {
        let request = request
            .bearer_auth(&self.token)
            .timeout(Duration::from_secs(30));
        fetch(request, what).await
    }
}
