//! The server's own door: whoever administers this host works through the running
//! service with a key that only local processes able to read the data directory have.
//! Requests relayed by the public reverse proxy are refused even with the right key.
use std::path::Path;

use axum::{Json, extract::State, http::HeaderMap};
use serde_json::json;
use shared::{digest, store};

use super::{
    App,
    auth::{bearer, secret},
    creds,
    db::*,
};

/// Written at every start: where the service listens, and the key for this run.
pub fn announce(data: &Path, port: u16, prefix: &str) -> anyhow::Result<String> {
    let key = secret();
    let url = format!("http://127.0.0.1:{port}{prefix}/api/v1/host");
    store(&data.join("host.json"), &json!({"url":url,"key":key}))?;
    Ok(key)
}

pub fn admit(app: &App, h: &HeaderMap) -> Result<()> {
    let relayed = ["x-forwarded-for", "forwarded", "x-real-ip", "via"]
        .iter()
        .any(|name| h.contains_key(*name));
    // Compared as digests, so that timing says nothing about the key.
    let known = bearer(h).is_some_and(|given| digest(given) == digest(&*app.host_key));
    match known && !relayed {
        true => Ok(()),
        false => Err(MISSING),
    }
}

pub async fn creds(State(app): State<App>, h: HeaderMap) -> Data {
    admit(&app, &h)?;
    app.db.run(|db| Ok(Json(json!(creds::server(db)?)))).await
}
