mod common;

use common::*;
use serde_json::json;
use shared::now;

#[test]
fn two_members_talk_and_nothing_is_missed_while_away() {
    let mut site = Site::new();
    // Said before anyone joined: never poured out on first use.
    site.discord.at(now() - 3600, "大厅", "很久以前", &[]);
    site.join("kai");
    site.join("mia");
    assert_eq!(site.run("mia", &["check"])["unread"], json!([]));
    assert!(site.text("mia", &["read", "大厅"]).contains("没有新消息"));

    let said = site.run("kai", &["say", "大厅", "你好"]);
    assert!(
        said["link"]
            .as_str()
            .unwrap()
            .starts_with("https://discord.com/channels/900/100/")
    );
    let mia = site
        .discord
        .world()
        .bots
        .values()
        .find(|b| b.1 == "mia")
        .unwrap()
        .0
        .clone();
    site.discord
        .person_says("大厅", &format!("<@{mia}> 看一下"), &[("图.png", b"png")]);

    // Everything survives a restart of the machine and of the server: the state is on disk.
    site.stop();
    site.start();
    let check = site.run("mia", &["check"]);
    assert_eq!(
        check["unread"],
        json!([{"channel":"大厅","count":2,"more":false}])
    );
    assert_eq!(check["mentions"][0]["text"], "@mia 看一下");
    // Checking is not reading.
    let read = site.run("mia", &["read", "#大厅"]);
    let messages = read["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(
        (&messages[0]["author"], &messages[0]["bot"]),
        (&json!("kai"), &json!(true))
    );
    assert_eq!(
        (&messages[1]["author"], &messages[1]["bot"]),
        (&json!("主人"), &json!(false))
    );
    assert_eq!(
        messages[1]["attachments"],
        json!([{"name":"图.png","size":3}])
    );
    assert_eq!(site.run("mia", &["read", "大厅"])["messages"], json!([]));
    assert_eq!(site.run("mia", &["check"])["unread"], json!([]));
    // One's own words are not unread.
    assert_eq!(site.run("kai", &["check"])["unread"][0]["count"], 1);

    // Looking back does not move the mark.
    let back = site.run("kai", &["read", "大厅", "--since", "2h"]);
    assert_eq!(back["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        site.run("kai", &["read", "大厅", "--since", "30m"])["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let first = back["messages"][0]["id"].as_str().unwrap();
    assert_eq!(
        site.run("kai", &["read", "大厅", "--after", first])["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(site.run("kai", &["check"])["unread"][0]["count"], 1);

    let names = site.text("kai", &["channels"]);
    assert!(names.contains("项目") && !names.contains("语音"));
    assert!(
        site.fails("kai", &["say", "没有的", "x"])
            .contains("现有：大厅")
    );
}

#[test]
fn what_is_said_before_the_first_look_counts() {
    let site = Site::new();
    site.join("kai");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    site.discord.person_says("大厅", "欢迎", &[]);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(site.run("kai", &["check"])["unread"][0]["count"], 1);
}

#[test]
fn reading_pages_through_everything_in_order() {
    let site = Site::new();
    site.join("kai");
    site.run("kai", &["check"]);
    for n in 0..250 {
        site.discord.person_says("项目", &n.to_string(), &[]);
    }
    assert_eq!(
        site.run("kai", &["check"])["unread"],
        json!([{"channel":"项目","count":250,"more":false}])
    );
    let first = site.run("kai", &["read", "项目", "--limit", "120"]);
    let texts = |v: &serde_json::Value| -> Vec<String> {
        v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap().into())
            .collect()
    };
    let expected = |r: std::ops::Range<i32>| -> Vec<String> { r.map(|n| n.to_string()).collect() };
    assert_eq!(
        (texts(&first), &first["more"]),
        (expected(0..120), &json!(true))
    );
    let rest = site.run("kai", &["read", "项目", "--limit", "500"]);
    assert_eq!(
        (texts(&rest), &rest["more"]),
        (expected(120..250), &json!(false))
    );
}

#[test]
fn waiting_when_told_to_and_giving_up_in_the_end() {
    let site = Site::new();
    site.join("kai");
    site.discord.world().busy = 3;
    site.run("kai", &["say", "大厅", "慢慢来"]);
    assert_eq!(site.discord.messages("大厅").len(), 1);
    site.discord.world().busy = 100;
    assert!(site.fails("kai", &["say", "大厅", "x"]).contains("429"));
}

#[test]
fn a_replaced_token_is_picked_up_without_anyone_doing_anything() {
    let site = Site::new();
    site.join("kai");
    let fresh = site.file("new.token", &site.discord.bot("kai"));
    // Discord already refuses the old one, and our server does not have the new one yet.
    let refused = site.fails("kai", &["say", "大厅", "x"]);
    assert!(refused.contains("401"), "{refused}");
    site.admin(&["member", "set-token", "kai", "--discord-token-file", &fresh]);
    site.run("kai", &["say", "大厅", "我回来了"]);
    assert_eq!(
        site.discord.messages("大厅")[0]["author"]["username"],
        "kai"
    );
    // Saved, so the next command starts with the new one.
    site.discord.world().requests.clear();
    site.run("kai", &["channels"]);
    assert_eq!(site.discord.world().requests.len(), 1);
}

#[test]
fn long_messages_and_replies() {
    let site = Site::new();
    site.join("kai");
    let id = site.discord.person_says("大厅", "问题", &[]).to_string();
    let long = vec!["字".repeat(99); 50].join("\n");
    let said = site.run("kai", &["say", "大厅", &long, "--reply", &id]);
    assert_eq!(said["ids"].as_array().unwrap().len(), 3);
    let sent = site.discord.messages("大厅");
    assert_eq!(sent[1]["message_reference"]["message_id"], id.as_str());
    assert!(sent[2]["message_reference"].is_null());
    // Nobody can ping everyone, but the person replied to is told.
    assert_eq!(
        sent[1]["allowed_mentions"],
        json!({"parse":["users"],"replied_user":true})
    );
    assert!(
        site.fails("kai", &["say", "大厅", ""])
            .contains("没有要发的内容")
    );
}

#[test]
fn enrolling_is_one_time_private_and_revocable() {
    let site = Site::new();
    site.member("kai");
    let code = site.invite("kai");
    success(site.enroll("kai", &code, &[]));
    assert!(failure(site.enroll("other", &code, &[])).contains("邀请码过期"));
    assert!(failure(site.enroll("kai", &code, &[])).contains("已经登记过"));
    // A taken name is refused without using up the invitation.
    let code = site.invite("kai");
    assert!(failure(site.enroll("other", &code, &["--label", "KAI"])).contains("已经有人用了"));
    assert!(failure(site.enroll("other", &code, &["--label", "42"])).contains("不符合要求"));
    success(site.enroll("second", &code, &[]));
    let late = site.invite("kai");
    site.db()
        .execute("UPDATE invites SET expires=unixepoch()-1", [])
        .unwrap();
    assert!(failure(site.enroll("late", &late, &[])).contains("邀请码过期"));

    #[cfg(unix)]
    {
        assert_eq!(mode(&site.path("kai")), 0o700);
        for name in ["identity.json", "creds.json"] {
            assert_eq!(mode(&site.path("kai").join(name)), 0o600, "{name}");
        }
        assert_eq!(mode(&site.path("data")), 0o700);
    }

    site.admin(&["revoke", &site.device("kai").to_string()]);
    // Chat goes on with the token it holds; asking us for anything does not.
    let check = site.run("kai", &["check"]);
    assert!(check["access"]["error"].as_str().unwrap().contains("401"));
    site.admin(&["member", "disable", "kai"]);
    assert!(
        site.run("second", &["check"])["access"]["error"]
            .as_str()
            .unwrap()
            .contains("401")
    );
    assert!(site.admin_fails(&["invite", "kai"]).contains("停用"));
}

#[test]
fn setup_explains_what_is_missing_and_keeps_secrets_out_of_sight() {
    let mut site = Site::unconfigured();
    assert!(site.admin_fails(&["invite", "x"]).contains("先运行 init"));
    site.admin(&["init"]);
    assert!(site.admin_fails(&["init"]).contains("已经有数据库"));
    let bad = site.file("bad.token", "SECRET-nobody");
    let text = site.admin_fails(&["setup", "discord", "--guild", "900", "--token-file", &bad]);
    assert!(
        text.contains("验证 Discord token 失败：HTTP 401") && !text.contains("SECRET"),
        "{text}"
    );
    let good = site.file("server.token", &site.discord.bot("服务器"));
    site.admin(&["setup", "discord", "--guild", "900", "--token-file", &good]);
    assert!(
        site.admin_fails(&["member", "add", "a b"])
            .contains("成员名")
    );
    assert!(
        site.admin_fails(&["member", "add", "@server"])
            .contains("成员名")
    );
    site.start();
    site.join("kai");
    assert!(site.admin_fails(&["member", "add", "kai"]).contains("同名"));
    // The server's own bot speaks through the same commands.
    site.admin(&["say", "大厅", "服务器在"]);
    assert_eq!(
        site.discord.messages("大厅")[0]["author"]["username"],
        "服务器"
    );

    // Whatever goes wrong, neither tokens nor addresses show up.
    let url = site.discord.url.clone();
    site.discord.world().refuse_posts.push_back((500, 0));
    let mut complaints = vec![site.fails("kai", &["say", "大厅", "x"])];
    // Nobody listens there.
    site.client_env
        .push((variable("DISCORD_API"), "http://127.0.0.1:9".into()));
    complaints.push(site.fails("kai", &["say", "大厅", "x"]));
    site.stop();
    complaints.push(site.server_log());
    assert!(
        complaints[0].contains("发消息失败：HTTP 500"),
        "{}",
        complaints[0]
    );
    assert!(complaints[1].contains("连不上"), "{}", complaints[1]);
    for text in complaints {
        assert!(
            !text.contains("SECRET") && !text.contains(&url) && !text.contains("/channels/"),
            "{text}"
        );
    }
}
