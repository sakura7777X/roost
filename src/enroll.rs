//! Turning a one-time invitation into this computer's identity.
use std::path::Path;

use anyhow::{Context, Result, ensure};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use serde_json::{Value, json};

use crate::{Identity, VERSION, api, chat, creds::Creds, encode, private_dir, site_url, store};

pub async fn enroll(home: &Path, server: &str, label: &str, invite: &str) -> Result<Value> {
    ensure!(
        !home.join("identity.json").try_exists()?,
        "这台电脑已经登记过了；要当另一台设备用，请换一个 --home"
    );
    let server = site_url(server)?;
    // Before contacting anyone: without a private place there is nowhere to keep the answer.
    private_dir(home)?;
    let secret = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("生成密钥失败"))?;
    let pair =
        Ed25519KeyPair::from_pkcs8(secret.as_ref()).map_err(|_| anyhow::anyhow!("设备密钥无效"))?;
    let request = api::client()
        .post(format!("{server}/api/v1/enroll"))
        .json(&json!({
            "invite":invite.trim(),"label":label,"key":encode(pair.public_key()),"version":VERSION
        }));
    let answer = api::fetch(request, "登记").await?;
    let device = answer["device"].as_i64().context("服务器的回答不完整")?;
    let creds: Creds = serde_json::from_value(answer["creds"].clone()).context("凭据不完整")?;
    store(&home.join("creds.json"), &creds)?;
    chat::begin(home)?;
    // Last, because its presence is what "enrolled" means.
    store(
        &home.join("identity.json"),
        &Identity {
            server,
            device,
            private_key: encode(secret),
        },
    )?;
    Ok(json!({"device":device,"member":creds.member,"label":label}))
}
