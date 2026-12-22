mod common;

use common::*;
use shared::discord::number;

/// The board's only message.
fn board(site: &Site) -> Option<(u64, String)> {
    let messages = site.discord.messages("看板");
    assert!(messages.len() <= 1, "{messages:?}");
    let m = messages.first()?;
    Some((number(&m["id"]), m["content"].as_str()?.to_owned()))
}

fn texts(site: &Site, channel: &str) -> Vec<String> {
    let messages = site.discord.messages(channel);
    messages
        .iter()
        .map(|m| m["content"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn one_board_message_that_stays_current_and_alerts_on_changes() {
    let mut site = Site::unconfigured();
    site.server_env.push((variable("TEST_PACE"), "1".into()));
    site.admin(&["init"]);
    let token = site.file("server.token", &site.discord.bot("服务器"));
    site.admin(&["setup", "discord", "--guild", "900", "--token-file", &token]);
    site.start();
    site.join("kai");
    site.join("mia");
    let kai = site.daemon("kai");
    let _mia = site.daemon("mia");
    let shows = |what: &str, text: &str| {
        eventually(what, 10, || board(&site).filter(|b| b.1.contains(text)))
    };
    let (first, text) = shows("both are listed", "机器 2/2 在线");
    assert!(
        text.contains("kai（kai）") && text.contains("mia（mia）"),
        "{text}"
    );
    // Load, memory and disk arrive with the first sample.
    eventually("the figures are there", 10, || {
        let row = board(&site)?
            .1
            .lines()
            .find(|l| l.contains("mia（"))?
            .to_owned();
        (row.matches('%').count() == 3).then_some(())
    });

    // Deleted by somebody: it comes back, still as a single message.
    site.discord.world().messages.remove(&Fake::channel("看板"));
    let (second, _) = shows("the board is back", "机器 2/2 在线");
    assert_ne!(first, second);

    drop(kai);
    shows("one has gone", "机器 1/2 在线");
    eventually("an alert", 10, || {
        (texts(&site, "告警").len() == 1).then_some(())
    });
    assert!(texts(&site, "告警")[0].contains("**kai**（kai） 离线了"));
    // Neither time nor a restart of the server repeats it. (Being stopped between saying it
    // and writing that down would: twice is better than never.)
    std::thread::sleep(std::time::Duration::from_secs(2));
    site.stop();
    site.start();
    std::thread::sleep(std::time::Duration::from_secs(6));
    let alerts = texts(&site, "告警");
    let about_kai = |alerts: &[String]| alerts.iter().filter(|t| t.contains("kai")).count();
    assert_eq!(about_kai(&alerts), 1, "{alerts:?}");
    assert_eq!(board(&site).unwrap().0, second);
    let _kai = site.daemon("kai");
    eventually("the all-clear", 10, || {
        texts(&site, "告警")
            .pop()
            .filter(|t| t.contains("**kai**（kai） 恢复在线"))
    });
}

#[test]
fn every_step_of_a_request_is_told_once() {
    let site = Site::new();
    site.join("kai");
    site.join("mia");
    let step = |count: usize, text: &str| {
        let what = format!("notice {count}: {text}");
        let all = eventually(&what, 5, || {
            Some(texts(&site, "审批")).filter(|t| t.len() == count)
        });
        assert!(all[count - 1].contains(text), "{all:?}");
        all[count - 1].clone()
    };
    let ask = || {
        site.run(
            "kai",
            &[
                "access",
                "request",
                "mia",
                "--reason",
                "看日志 `@everyone` [x](http://y)",
            ],
        )[0]["id"]
            .to_string()
    };
    let id = ask();
    let said = step(1, "kai 申请进 **mia**（mia），60 分钟");
    // A reason cannot dress itself up.
    assert!(
        said.contains("看日志 @everyone x(http://y)")
            && said.contains(&format!("access approve {id}")),
        "{said}"
    );
    let m = &site.discord.messages("审批")[0];
    assert_eq!(m["allowed_mentions"], serde_json::json!({"users":[]}));
    site.admin(&["access", "approve", &id]);
    step(2, "已批准：kai 可以进 **mia**（mia），60 分钟");
    // The requester's own check brings the answer up.
    assert!(site.text("kai", &["check"]).contains("@我　审批"));
    site.admin(&["access", "revoke", &id]);
    step(3, "已撤销");
    let id = ask();
    step(4, "申请进");
    site.admin(&["access", "deny", &id]);
    step(5, "没有批准");
    let id = ask();
    step(6, "申请进");
    site.run("kai", &["access", "cancel", &id]);
    step(7, "撤回");
}

#[test]
fn the_city_comes_from_the_address_and_can_be_left_out() {
    let mut site = Site::unconfigured();
    site.behind_proxy("8.8.8.8");
    site.admin(&["init"]);
    let token = site.file("server.token", &site.discord.bot("服务器"));
    site.admin(&["setup", "discord", "--guild", "900", "--token-file", &token]);
    site.start();
    site.join("kai");
    let daemon = site.daemon("kai");
    eventually("the city is known", 5, || {
        (site.seen("kai")["place"] == "柏林").then_some(())
    });
    let asked = |site: &Site| {
        site.discord
            .world()
            .requests
            .iter()
            .filter(|r| *r == "city 8.8.8.8")
            .count()
    };
    // Asked once per address, not once per connection.
    drop(daemon);
    let daemon = site.daemon("kai");
    assert_eq!(asked(&site), 1);
    // The address itself is written down nowhere.
    let stored = std::fs::read(site.path("data").join(format!("{}.sqlite", shared::APP))).unwrap();
    assert!(!stored.windows(7).any(|w| w == b"8.8.8.8"));
    drop(daemon);
}
