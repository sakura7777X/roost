mod common;

use std::fs;

use common::*;
use serde_json::{Value, json};
use shared::{APP, digest};

const LIMIT: usize = 1 << 20;

/// Two members, a 1 MiB limit on Discord and pieces of 1,000,000 bytes on Telegram.
fn site() -> Site {
    let site = Site::new();
    site.setup_tg();
    site.admin(&["config", "set", "discord-limit-mib", "1"]);
    site.file("tg/chunk", "1000000");
    site.join("kai");
    site.join("mia");
    site
}

fn sample(site: &Site, name: &str, size: usize) -> Vec<u8> {
    let data: Vec<u8> = (0..size).map(|n| (n * 7 + n / 251) as u8).collect();
    fs::write(site.path(name), &data).unwrap();
    data
}

/// Files stored in the stand-in for Telegram.
fn stored(site: &Site) -> usize {
    let entries = fs::read_dir(site.path("tg")).unwrap();
    entries
        .filter(|e| e.as_ref().unwrap().path().extension() == Some("data".as_ref()))
        .count()
}

fn nothing_in(site: &Site, dir: &str) -> bool {
    fs::read_dir(site.path(dir)).map_or(true, |mut d| d.next().is_none())
}

#[test]
fn a_small_file_travels_on_discord() {
    let site = site();
    let data = sample(&site, "图 1.bin", 500_000);
    let put = site.run(
        "kai",
        &["put", "图 1.bin", "--to", "大厅", "--note", "第一版"],
    );
    assert_eq!(
        (&put["where"], &put["sha256"]),
        (&json!("discord"), &json!(digest(&data)))
    );
    let card = &site.discord.messages("文件")[0];
    assert_eq!(card["attachments"][0]["filename"], "图 1.bin");
    let text = card["embeds"][0]["description"].as_str().unwrap();
    assert!(
        text.contains("500.0 KB，kai 上传") && text.contains("第一版"),
        "{text}"
    );
    let told = site.discord.messages("大厅")[0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(told.contains(put["link"].as_str().unwrap()));

    let id = put["id"].as_str().unwrap();
    let got = site.text("mia", &["get", id, "--out", "in"]);
    assert!(got.starts_with("已校验"), "{got}");
    assert_eq!(fs::read(site.path("in/图 1.bin")).unwrap(), data);
    #[cfg(unix)]
    assert_eq!(mode(&site.path("in/图 1.bin")) & 0o111, 0);
    // Never over an existing file.
    fs::write(site.path("in/图 1.bin"), "mine").unwrap();
    let link = put["link"].as_str().unwrap();
    assert!(
        site.fails("mia", &["get", link, "--out", "in"])
            .contains("已经有同名文件")
    );
    assert_eq!(fs::read(site.path("in/图 1.bin")).unwrap(), b"mine");
}

#[test]
fn a_large_file_is_cut_up_checked_and_put_back_together() {
    let site = site();
    let data = sample(&site, "big.iso", 2_500_000);
    let put = site.run("kai", &["put", "big.iso"]);
    assert_eq!(put["where"], "telegram");
    assert_eq!(stored(&site), 3);
    let card = &site.discord.messages("文件")[0];
    assert_eq!(card["attachments"], json!([]));
    let embed = &card["embeds"][0];
    assert!(
        embed["description"]
            .as_str()
            .unwrap()
            .contains("[第 3 块](https://t.me/c/1234567890/3)")
    );
    let footer = embed["footer"]["text"].as_str().unwrap();
    let footer: Value =
        serde_json::from_str(footer.strip_prefix(&format!("{APP}:1 ")).unwrap()).unwrap();
    assert_eq!(
        footer,
        json!({"n":"big.iso","s":2_500_000,"h":digest(&data),"tg":[1,2,3]})
    );
    let note: Value = serde_json::from_slice(&fs::read(site.path("tg/2.json")).unwrap()).unwrap();
    assert_eq!(note["name"], "big.iso.002");
    let caption = note["caption"].as_str().unwrap();
    assert!(
        caption.contains("第 2/3 块") && caption.contains(&digest(&data)) && caption.len() < 1024
    );

    let id = put["id"].as_str().unwrap();
    assert!(
        site.text("mia", &["get", id, "--out", "in"])
            .starts_with("已校验")
    );
    assert_eq!(fs::read(site.path("in/big.iso")).unwrap(), data);

    // One altered byte, and nothing is kept.
    let mut piece = fs::read(site.path("tg/2.data")).unwrap();
    piece[10] ^= 1;
    fs::write(site.path("tg/2.data"), piece).unwrap();
    assert!(
        site.fails("mia", &["get", id, "--out", "bad"])
            .contains("校验不通过")
    );
    assert!(nothing_in(&site, "bad"));
    // A missing piece is named.
    fs::remove_file(site.path("tg/2.data")).unwrap();
    assert!(
        site.fails("mia", &["get", id, "--out", "bad"])
            .contains("缺了第 2 块")
    );
    assert!(nothing_in(&site, "bad"));
}

#[test]
fn whatever_way_discord_says_too_large_telegram_takes_it() {
    let site = site();
    let data = sample(&site, "a.bin", 900_000);
    for (n, refusal) in [(413, 0), (400, 40005), (400, 50045)]
        .into_iter()
        .enumerate()
    {
        site.discord.world().refuse_posts.push_back(refusal);
        let put = site.run("kai", &["put", "a.bin"]);
        assert_eq!(put["where"], "telegram", "{refusal:?}");
        let out = format!("in{n}");
        site.run("mia", &["get", put["id"].as_str().unwrap(), "--out", &out]);
        assert_eq!(fs::read(site.path(&out).join("a.bin")).unwrap(), data);
    }
    // Any other refusal is just that.
    site.discord.world().refuse_posts.push_back((403, 50013));
    assert!(site.fails("kai", &["put", "a.bin"]).contains("代码 50013"));
    assert_eq!(stored(&site), 3);
}

#[test]
fn an_upload_that_breaks_off_leaves_nothing() {
    let site = site();
    sample(&site, "big.iso", 2_500_000);
    site.file("tg/fail-at", "2");
    let said = site.fails("kai", &["put", "big.iso"]);
    assert!(
        said.contains("第 2/3 块没传成") && said.contains("已经清理掉"),
        "{said}"
    );
    assert_eq!(stored(&site), 0);
    assert!(site.discord.messages("文件").is_empty());
    assert_eq!(site.run("kai", &["check"])["pending_cards"], json!([]));
}

#[test]
fn a_card_that_did_not_go_out_can_be_sent_later() {
    let site = site();
    let data = sample(&site, "big.iso", 2_500_000);
    site.discord.world().refuse_posts.push_back((500, 0));
    let said = site.fails("kai", &["put", "big.iso", "--to", "大厅"]);
    assert!(said.contains("put --retry"), "{said}");
    assert_eq!(stored(&site), 3);
    assert!(
        site.text("kai", &["check"])
            .contains("「big.iso」传好了但卡片没发出去")
    );
    // Still no luck: the record stays.
    site.discord.world().refuse_posts.push_back((500, 0));
    assert!(site.fails("kai", &["put", "--retry"]).contains("记录还在"));
    let done = site.run("kai", &["put", "--retry"]);
    assert_eq!(site.discord.messages("大厅").len(), 1);
    assert_eq!(site.run("kai", &["check"])["pending_cards"], json!([]));
    assert!(
        site.text("kai", &["put", "--retry"])
            .contains("没有要补发的")
    );
    site.run(
        "mia",
        &["get", done[0]["id"].as_str().unwrap(), "--out", "in"],
    );
    assert_eq!(fs::read(site.path("in/big.iso")).unwrap(), data);
}

#[test]
fn files_from_people_arrive_unverified() {
    let site = site();
    // Put into the Telegram channel by hand, and linked to.
    site.file("tg/40.data", "from a phone");
    site.file("tg/40.json", r#"{"name":"视频.mp4","caption":""}"#);
    let got = site.text(
        "mia",
        &["get", "https://t.me/c/1234567890/40", "--out", "in"],
    );
    assert!(
        got.contains("未校验：没有原始校验码") && got.contains(&digest("from a phone")),
        "{got}"
    );
    assert!(
        site.fails("mia", &["get", "https://t.me/c/1234567890/41"])
            .contains("不存在")
    );
    assert!(
        site.fails("mia", &["get", "https://t.me/c/999/40"])
            .contains("指向别处")
    );

    // Attached to an ordinary message, two at once.
    let id = site
        .discord
        .person_says("大厅", "看", &[("a.txt", b"A"), ("b.txt", b"B")]);
    let link = shared::discord::link("900", &Fake::channel("大厅"), &id.to_string());
    let got = site.run("mia", &["get", &link, "--out", "in"]);
    assert_eq!(
        (&got[0]["verified"], &got[1]["sha256"]),
        (&json!(false), &json!(digest("B")))
    );
    let id = site.discord.person_says("大厅", "坏", &[("../evil", b"x")]);
    let link = shared::discord::link("900", &Fake::channel("大厅"), &id.to_string());
    assert!(
        site.fails("mia", &["get", &link, "--out", "in"])
            .contains("不合规")
    );
    let id = site.discord.person_says("大厅", "只有字", &[]);
    let link = shared::discord::link("900", &Fake::channel("大厅"), &id.to_string());
    assert!(site.fails("mia", &["get", &link]).contains("没有文件"));
    let other = link.replace("/900/", "/901/");
    assert!(site.fails("mia", &["get", &other]).contains("别的群"));
}

#[test]
fn what_cannot_be_sent_is_refused_up_front() {
    let site = site();
    sample(&site, "empty.bin", 0);
    assert!(site.fails("kai", &["put", "empty.bin"]).contains("空文件"));
    #[cfg(unix)]
    {
        // Takes no room here; Windows would set it all aside.
        let huge = fs::File::create(site.path("huge.bin")).unwrap();
        huge.set_len(60_000_000_000).unwrap();
        assert!(
            site.fails("kai", &["put", "huge.bin"])
                .contains("超过单个文件 50 GB 的上限")
        );
        sample(&site, "a:b.bin", 10);
        assert!(
            site.fails("kai", &["put", "a:b.bin"])
                .contains("文件名不合规")
        );
    }
    sample(&site, "a.bin", 10);
    assert!(
        site.fails("kai", &["put", "a.bin", "--to", "没有的"])
            .contains("没有「没有的」")
    );
    assert_eq!(stored(&site), 0);
    assert!(site.discord.messages("文件").is_empty());
}

#[test]
fn finding_files_and_sending_them_along_with_words() {
    let site = site();
    sample(&site, "small.txt", 100);
    sample(&site, "big.iso", LIMIT + 1);
    site.run(
        "kai",
        &[
            "say",
            "大厅",
            "两个文件",
            "--file",
            "small.txt",
            "--file",
            "big.iso",
        ],
    );
    let said = &site.discord.messages("大厅")[0];
    assert_eq!(said["attachments"].as_array().unwrap().len(), 1);
    let card = site.discord.messages("文件")[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(said["content"].as_str().unwrap().contains(&card));
    // The other side sees the attachment.
    let read = site.run("mia", &["read", "大厅", "--since", "1h"]);
    assert_eq!(
        read["messages"][0]["attachments"],
        json!([{"name":"small.txt","size":100}])
    );

    site.run("mia", &["put", "small.txt", "--note", "季度报告"]);
    for _ in 0..120 {
        site.discord.person_says("文件", "闲聊", &[]);
    }
    let all = site.run("mia", &["files"]);
    let names: Vec<_> = all
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["small.txt", "big.iso"]);
    assert_eq!(site.run("mia", &["files", "报告"])[0]["from"], "mia");
    assert_eq!(site.run("mia", &["files", "ISO"])[0]["where"], "telegram");
    assert_eq!(site.run("mia", &["files", "--limit", "50"]), json!([]));

    // Discord turns the attachment down after all: it goes out as a card instead.
    let mut world = site.discord.world();
    world.refuse_posts.push_back((413, 0));
    drop(world);
    site.run("kai", &["say", "大厅", "再来", "--file", "small.txt"]);
    let said = site.discord.messages("大厅").pop().unwrap();
    assert_eq!(said["attachments"], json!([]));
    assert!(
        said["content"]
            .as_str()
            .unwrap()
            .contains("small.txt https://discord.com/")
    );
}

/// The real sizes, on sparse files. Slow and large: `cargo test --release -- --ignored`.
#[test]
#[ignore = "writes several gigabytes"]
fn three_gigabytes_make_two_pieces() {
    let site = site();
    fs::remove_file(site.path("tg/chunk")).unwrap();
    let file = fs::File::create(site.path("3g.bin")).unwrap();
    file.set_len(3_000_000_000).unwrap();
    let put = site.run("kai", &["put", "3g.bin"]);
    assert_eq!(stored(&site), 2);
    assert_eq!(
        fs::metadata(site.path("tg/1.data")).unwrap().len(),
        2_000_000_000
    );
    let got = site.run("mia", &["get", put["id"].as_str().unwrap(), "--out", "in"]);
    assert_eq!(got[0]["verified"], true);
}
