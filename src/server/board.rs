//! What the server says on Discord by itself: one board message that it keeps current,
//! an alert when a machine's condition changes, and a line for every step of a request.
use std::{collections::BTreeMap, time::Duration};

use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shared::{
    APP,
    api::{Failure, Login},
    cli::word,
    creds::{ALERTS, APPROVALS, BOARD, Desk},
    discord::{Discord, number},
    now, private_dir, setting as environment,
};

use super::{
    App,
    creds::{self, key},
    db::{set, setting},
    hub::{Machine, machines},
};

/// Seconds between updates. Debug builds may hurry, for the tests.
fn pace() -> i64 {
    let given = environment("TEST_PACE").filter(|_| cfg!(debug_assertions));
    given.and_then(|v| v.parse().ok()).unwrap_or(60)
}

/// Percent of the disk in use that raises an alert, and that ends it. The gap keeps a
/// machine that hovers around the line from alternating between the two.
const DISK_FULL: u64 = 90;
const DISK_FINE: u64 = 88;

/// The server's own bot, with whatever credentials are stored right now. `None` until
/// Discord has been set up.
async fn desk(app: &App) -> Result<Option<Desk>> {
    let creds = app.db.run(creds::server).await?;
    if creds.discord.is_none() {
        return Ok(None);
    }
    let home = app.data.join("bot");
    private_dir(&home)?;
    Ok(Some(Desk::new(home, Login::Host(app.data.clone()), creds)))
}

async fn post(desk: &Desk, channel: &str, text: &str, mention: Option<&str>) -> Result<Value> {
    let discord = Discord::new(desk);
    let account = discord.account()?;
    let payload = json!({"content":text,"allowed_mentions":{"users":Vec::from_iter(mention)}});
    discord.post(account.channel(channel)?, &payload, &[]).await
}

pub async fn run(app: App) {
    let (pace, started) = (pace(), now());
    // Machines need a moment to reconnect after the server has restarted.
    tokio::time::sleep(Duration::from_secs(pace.min(10) as u64)).await;
    let mut tick = tokio::time::interval(Duration::from_secs(pace as u64));
    loop {
        tick.tick().await;
        if let Err(e) = round(&app, started, pace * 3).await {
            eprintln!("看板没更新：{e:#}");
        }
    }
}

async fn round(app: &App, started: i64, patience: i64) -> Result<()> {
    let Some(desk) = desk(app).await? else {
        return Ok(());
    };
    let machines = machines(app).await?;
    // Neither may hold up the other.
    let shown = show(app, &desk, &machines).await;
    let warned = alert(app, &desk, &machines, started, patience).await;
    shown.and(warned)
}

async fn show(app: &App, desk: &Desk, machines: &[Machine]) -> Result<()> {
    let text = table(machines, now());
    let saved = app.db.run(|db| Ok(setting(db, key::BOARD)?)).await?;
    if let Some(id) = saved.and_then(|v| v.parse().ok()) {
        let discord = Discord::new(desk);
        let account = discord.account()?;
        let payload = json!({"content":text,"allowed_mentions":{"parse":[]}});
        let edited = discord.edit(account.channel(BOARD)?, id, &payload).await;
        match edited {
            Err(e) if e.downcast_ref::<Failure>().and_then(|f| f.status) == Some(404) => {}
            done => return done,
        }
    }
    let message = post(desk, BOARD, &text, None).await?;
    let id = number(&message["id"]);
    app.db.run(move |db| Ok(set(db, key::BOARD, id)?)).await?;
    Ok(())
}

fn percent(used: u64, total: u64) -> u64 {
    match total {
        0 => 0,
        total => (used as f64 * 100. / total as f64).round() as u64,
    }
}

fn disk(m: &Machine) -> Option<u64> {
    let metrics = m.metrics.as_ref().filter(|_| m.online)?;
    let total = metrics.disk_total?;
    Some(percent(total.saturating_sub(metrics.disk_free), total))
}

/// `12s`, `3m`, `5h` or `2d`.
fn span(seconds: i64) -> String {
    match seconds.max(0) {
        s @ ..60 => format!("{s}s"),
        s @ ..3600 => format!("{}m", s / 60),
        s @ ..86400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86400),
    }
}

/// Fixed-width columns first; names last, since Chinese characters are not exactly two
/// columns wide everywhere.
fn table(machines: &[Machine], at: i64) -> String {
    const LIMIT: usize = 2000;
    let online = machines.iter().filter(|m| m.online).count();
    let head = format!(
        "**机器 {online}/{} 在线**　更新于 <t:{at}:R>\n```\n状态   CPU  内存  磁盘  心跳  机器\n",
        machines.len()
    );
    let mut lines = vec![];
    for m in machines {
        let share = |v: Option<u64>| v.map_or("-".into(), |v| format!("{v}%"));
        let live = m.metrics.as_ref().filter(|_| m.online);
        let mut about = vec![m.member.as_str()];
        about.extend((!m.place.is_empty()).then_some(m.place.as_str()));
        let line = format!(
            "{}  {:>4}  {:>4}  {:>4}  {:>4}  {}（{}）\n",
            if m.online { "在线" } else { "离线" },
            share(live.map(|v| v.cpu.round() as u64)),
            share(live.map(|v| percent(v.mem_used, v.mem_total))),
            share(disk(m)),
            if m.seen == 0 {
                "-".into()
            } else {
                span(at - m.seen)
            },
            m.label,
            about.join("，"),
        );
        // A backtick would end the block early.
        lines.push(line.replace('`', "'"));
    }
    let mut text = head;
    for (n, line) in lines.iter().enumerate() {
        // Leaves room for the last line.
        if (text.chars().count() + line.chars().count()) > LIMIT - 40 {
            text += &format!("……还有 {} 台没列出\n", lines.len() - n);
            break;
        }
        text += line;
    }
    text + "```"
}

/// What has been announced about a machine and not yet taken back. Kept in the database,
/// or every restart would announce it again.
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Trouble {
    offline: bool,
    disk: bool,
}

/// Compares a machine with what was last said about it: the new state, and what to say.
fn judge(
    m: &Machine,
    was: Trouble,
    at: i64,
    started: i64,
    patience: i64,
) -> (Trouble, Vec<String>) {
    let mut now = was;
    let mut news = vec![];
    let who = format!("**{}**（{}）", plain(&m.label), plain(&m.member));
    if m.online {
        now.offline = false;
    } else if m.seen > 0 && at - m.seen.max(started) > patience {
        now.offline = true;
    }
    match (was.offline, now.offline) {
        (false, true) => news.push(format!("🔴 {who} 离线了，最后一次心跳 <t:{}:R>", m.seen)),
        (true, false) => news.push(format!("🟢 {who} 恢复在线")),
        _ => {}
    }
    match disk(m) {
        Some(used) if used > DISK_FULL && !was.disk => {
            now.disk = true;
            news.push(format!("🟠 {who} 磁盘快满了，已用 {used}%"));
        }
        Some(used) if used < DISK_FINE && was.disk => {
            now.disk = false;
            news.push(format!("🟢 {who} 磁盘降下来了，已用 {used}%"));
        }
        _ => {}
    }
    (now, news)
}

async fn alert(
    app: &App,
    desk: &Desk,
    machines: &[Machine],
    started: i64,
    patience: i64,
) -> Result<()> {
    let saved = app.db.run(|db| Ok(setting(db, key::ALERTS)?)).await?;
    let before: BTreeMap<i64, Trouble> = saved
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default();
    let mut after = BTreeMap::new();
    for m in machines {
        let was = before.get(&m.id).copied().unwrap_or_default();
        let (mut is, news) = judge(m, was, now(), started, patience);
        for line in &news {
            // Not said, so not settled: the next round tries again.
            if let Err(e) = post(desk, ALERTS, line, None).await {
                eprintln!("告警没发出去：{e:#}");
                is = was;
                break;
            }
        }
        if is != Trouble::default() {
            after.insert(m.id, is);
        }
    }
    if after != before {
        let text = serde_json::to_string(&after)?;
        app.db
            .run(move |db| Ok(set(db, key::ALERTS, text)?))
            .await?;
    }
    Ok(())
}

/// Names and reasons come from members: shown as they are, never as formatting.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(
                c,
                '`' | '*' | '_' | '~' | '|' | '<' | '>' | '[' | ']' | '\\'
            )
        })
        .collect()
}

pub enum Step {
    Asked,
    Approved,
    Denied,
    Revoked,
    Cancelled,
}

/// Posts a step of an access request, in the background. Purely a notice: whatever is
/// said in that channel changes nothing.
pub fn announce(app: &App, step: Step, request: &Value) {
    let (app, request) = (app.clone(), request.clone());
    tokio::spawn(async move {
        if let Err(e) = notify(&app, step, &request).await {
            eprintln!("审批通知没发出去：{e:#}");
        }
    });
}

async fn notify(app: &App, step: Step, g: &Value) -> Result<()> {
    let Some(desk) = desk(app).await? else {
        return Ok(());
    };
    let (id, minutes) = (&g["id"], &g["minutes"]);
    let who = plain(word(&g["requester"]));
    let machine = format!(
        "**{}**（{}）",
        plain(word(&g["label"])),
        plain(word(&g["owner"]))
    );
    let requester = word(&g["requester"]).to_owned();
    let bot: Option<String> = app
        .db
        .run(move |db| {
            let sql = "SELECT discord_user FROM members WHERE name=?";
            let user = db.query_row(sql, [requester], |r| r.get(0)).optional()?;
            Ok(user.flatten())
        })
        .await?;
    // So that `check` on the requester's side brings the answer up.
    let call = bot.as_ref().map_or(String::new(), |id| format!("<@{id}> "));
    let (text, mention) = match step {
        Step::Asked => (
            format!(
                "#{id}　{who} 申请进 {machine}，{minutes} 分钟\n理由：{}\n批准：`{APP}-host access approve {id}`　拒绝：`{APP}-host access deny {id}`",
                plain(word(&g["reason"])),
            ),
            None,
        ),
        Step::Approved => (
            format!(
                "{call}#{id}　已批准：{who} 可以进 {machine}，{minutes} 分钟，到 <t:{}:t> 为止",
                g["expires"]
            ),
            bot.as_deref(),
        ),
        Step::Denied => (
            format!("{call}#{id}　没有批准 {who} 进 {machine}"),
            bot.as_deref(),
        ),
        Step::Revoked => (
            format!("{call}#{id}　已撤销：{who} 不能再进 {machine}，正在用的会话已断开"),
            bot.as_deref(),
        ),
        Step::Cancelled => (format!("#{id}　{who} 撤回了进 {machine} 的申请"), None),
    };
    post(&desk, APPROVALS, &text, mention)
        .await
        .context("Discord 没收")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::telemetry::Metrics;

    fn machine(id: i64, online: bool, seen: i64, disk_used: u64) -> Machine {
        let metrics: Metrics =
            serde_json::from_value(json!({"cpu":12.4,"mem_used":3,"mem_total":4,
            "disk_free":100 - disk_used,"disk_total":100,"uptime":1,"rx":null,"tx":null}))
            .unwrap();
        Machine {
            id,
            member: "kai".into(),
            label: format!("机器`{id}"),
            place: "柏林".into(),
            seen,
            online,
            metrics: Some(metrics),
            about: Value::Null,
        }
    }

    #[test]
    fn the_board_lists_machines_and_always_fits_one_message() {
        let text = table(
            &[
                machine(1, true, 990, 50),
                machine(2, false, 1000 - 7200, 50),
            ],
            1000,
        );
        assert!(text.contains("机器 1/2 在线"), "{text}");
        assert!(
            text.contains("在线   12%   75%   50%   10s  机器'1（kai，柏林）"),
            "{text}"
        );
        assert!(
            text.contains("离线     -     -     -    2h  机器'2（kai，柏林）"),
            "{text}"
        );
        let many: Vec<_> = (0..200).map(|n| machine(n, true, 990, 50)).collect();
        let text = table(&many, 1000);
        assert!(
            text.chars().count() <= 2000 && text.ends_with("台没列出\n```"),
            "{text}"
        );
    }

    #[test]
    fn alerts_come_once_per_change() {
        let calm = Trouble::default();
        let say = |m: &Machine, was| judge(m, was, 1000, 0, 180);
        // Quiet for a while is not offline yet, nor is a machine that was never on.
        assert!(say(&machine(1, false, 900, 50), calm).1.is_empty());
        assert!(say(&machine(1, false, 0, 50), calm).1.is_empty());
        // Nor is anything, right after the server itself came up.
        assert!(
            judge(&machine(1, false, 100, 50), calm, 1000, 950, 180)
                .1
                .is_empty()
        );
        let (down, news) = say(&machine(1, false, 800, 50), calm);
        assert!(down.offline && news[0].contains("离线了"));
        assert!(say(&machine(1, false, 800, 50), down).1.is_empty());
        let (up, news) = say(&machine(1, true, 1000, 50), down);
        assert!(up == calm && news[0].contains("恢复在线"));

        let (full, news) = say(&machine(1, true, 1000, 91), calm);
        assert!(full.disk && news[0].contains("91%"));
        assert!(say(&machine(1, true, 1000, 95), full).1.is_empty());
        assert!(say(&machine(1, true, 1000, 89), full).1.is_empty());
        let (fine, news) = say(&machine(1, true, 1000, 80), full);
        assert!(fine == calm && news[0].contains("降下来"));
    }
}
