//! Which city a machine connects from, for the board. This sends the machine's public
//! address to an outside service (ipwho.is, over HTTPS); `serve --no-city` turns it off.
use std::{net::IpAddr, time::Duration};

use axum::http::HeaderMap;
use rusqlite::params;
use shared::{api, setting};

use super::App;

/// The address that the local reverse proxy saw. Private ones say nothing about a place.
fn public(h: &HeaderMap) -> Option<IpAddr> {
    let last = h.get_all("x-forwarded-for").iter().next_back()?;
    let ip = last.to_str().ok()?.rsplit(',').next()?.trim();
    let ip = ip.parse::<IpAddr>().ok()?.to_canonical();
    let global = match ip {
        IpAddr::V4(v) => {
            let shared = v.octets()[0] == 100 && v.octets()[1] & 0xc0 == 64;
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || shared)
        }
        IpAddr::V6(v) => {
            !(v.is_loopback()
                || v.is_unspecified()
                || v.is_unique_local()
                || v.is_unicast_link_local())
        }
    };
    global.then_some(ip)
}

async fn look_up(ip: IpAddr) -> Option<String> {
    let root = setting("CITY_API").unwrap_or_else(|| "https://ipwho.is".into());
    let request = api::client()
        .get(format!("{root}/{ip}"))
        .query(&[("lang", "zh-CN"), ("fields", "success,city,country")])
        .timeout(Duration::from_secs(10));
    let v = api::fetch(request, "查城市").await.ok()?;
    let clean = |key: &str| -> String {
        let text = v[key].as_str().unwrap_or_default();
        text.chars().filter(|c| !c.is_control()).take(20).collect()
    };
    let place = [clean("city"), clean("country")]
        .into_iter()
        .find(|s| !s.is_empty())?;
    (v["success"] == true).then_some(place)
}

/// Called when a machine links. Asks once per address, in the background; only the
/// city's name is stored.
pub fn note(app: &App, device: i64, h: &HeaderMap) {
    let Some(ip) = public(h).filter(|_| app.city) else {
        return;
    };
    let known = move |app: &App, ip: Option<IpAddr>| {
        let mut map = app.addresses.lock().unwrap_or_else(|e| e.into_inner());
        match ip {
            Some(ip) => map.insert(device, ip),
            None => map.remove(&device),
        }
    };
    if known(app, Some(ip)) == Some(ip) {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let Some(place) = look_up(ip).await else {
            // Ask again the next time it links.
            known(&app, None);
            return;
        };
        let _ = app
            .db
            .run(move |db| {
                let sql = "UPDATE devices SET place=? WHERE id=?";
                Ok(db.execute(sql, params![place, device])?)
            })
            .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_looked_up() {
        let from = |text: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-forwarded-for", text.parse().unwrap());
            public(&h).map(|ip| ip.to_string())
        };
        assert_eq!(from("8.8.8.8"), Some("8.8.8.8".into()));
        // What the client claims comes first; what our proxy saw comes last.
        assert_eq!(from("8.8.8.8, 1.1.1.1"), Some("1.1.1.1".into()));
        assert_eq!(from("::ffff:1.1.1.1"), Some("1.1.1.1".into()));
        for bad in [
            "10.0.0.1",
            "127.0.0.1",
            "100.64.1.1",
            "fe80::1",
            "fd00::1",
            "x",
        ] {
            assert_eq!(from(bad), None, "{bad}");
        }
        assert_eq!(public(&HeaderMap::new()), None);
    }
}
