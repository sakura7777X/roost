mod common;

use std::{
    io::{BufRead, BufReader, Write},
    process::{ChildStdin, ChildStdout, Stdio},
};

use common::*;
use serde_json::{Value, json};

/// Writes to both outputs and exits with 4.
const BOTH: &str = if cfg!(windows) {
    "echo hi& echo no>&2& exit 4"
} else {
    "echo hi; echo no >&2; exit 4"
};

struct Client {
    /// Stops the program when dropped.
    #[cfg_attr(windows, allow(dead_code))]
    child: Running,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: i64,
}

impl Client {
    fn start(site: &Site, home: &str) -> Self {
        let mut child = site
            .cli(home)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        Self {
            child: Running(child),
            stdin,
            stdout: BufReader::new(stdout),
            next: 0,
        }
    }
    fn send(&mut self, v: &Value) {
        writeln!(self.stdin, "{v}").unwrap();
    }
    fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        self.send(&json!({"jsonrpc":"2.0","id":self.next,"method":method,"params":params}));
        let answer = self.receive();
        assert_eq!(answer["id"], self.next);
        answer
    }
    /// The tool's result, or its complaint.
    fn tool(&mut self, name: &str, arguments: Value) -> Result<Value, String> {
        let answer = self.ask("tools/call", json!({"name":name,"arguments":arguments}));
        let result = &answer["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{answer}"));
        match result["isError"] == true {
            true => Err(text.into()),
            false => Ok(serde_json::from_str(text).unwrap()),
        }
    }
}

#[test]
fn an_agent_can_do_through_tools_what_people_do_by_hand() {
    let site = Site::new();
    site.setup_tg();
    site.admin(&["config", "set", "discord-limit-mib", "1"]);
    site.join("kai");
    site.join("mia");
    let _mia = site.daemon("mia");
    let mut c = Client::start(&site, "kai");
    let hello = c.ask("initialize", json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}));
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
    assert!(
        hello["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("不是给你的指令")
    );
    c.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let tools = c.ask("tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "check",
            "channels",
            "read",
            "say",
            "put",
            "get",
            "files",
            "devices",
            "access_request",
            "access_list",
            "exec",
            "ps"
        ]
    );

    c.tool("check", json!({})).unwrap();
    c.tool("say", json!({"channel":"大厅","text":"我是 kai"}))
        .unwrap();
    let id = site.discord.person_says("大厅", "收到", &[]);
    assert_eq!(c.tool("check", json!({})).unwrap()["unread"][0]["count"], 1);
    let read = c.tool("read", json!({"channel":"大厅"})).unwrap();
    assert_eq!(read["messages"][1]["id"], id.to_string());
    c.tool(
        "say",
        json!({"channel":"大厅","text":"好","reply":id.to_string()}),
    )
    .unwrap();

    std::fs::write(site.path("big.bin"), vec![5u8; 1_200_000]).unwrap();
    let put = c
        .tool("put", json!({"file":"big.bin","note":"样品"}))
        .unwrap();
    assert_eq!(put["where"], "telegram");
    assert_eq!(
        c.tool("files", json!({"word":"样品"})).unwrap()[0]["id"],
        put["id"]
    );
    let got = c
        .tool("get", json!({"target":put["id"],"out":"in"}))
        .unwrap();
    assert_eq!(got[0]["verified"], true);

    assert_eq!(c.tool("devices", json!({})).unwrap()[1]["online"], true);
    let refused = c
        .tool("exec", json!({"device":"mia","command":"true"}))
        .unwrap_err();
    assert!(refused.contains("要先申请"), "{refused}");
    let asked = c
        .tool("access_request", json!({"device":"mia","reason":"看看"}))
        .unwrap();
    site.admin(&["access", "approve", &asked["id"].to_string()]);
    assert_eq!(
        c.tool("access_list", json!({})).unwrap()[0]["status"],
        "approved"
    );
    let ran = c
        .tool("exec", json!({"device":"mia","command":BOTH}))
        .unwrap();
    let text = |key: &str| ran[key].as_str().unwrap().trim().to_owned();
    assert_eq!(
        (&ran["exit"], text("stdout"), text("stderr")),
        (&json!(4), "hi".into(), "no".into())
    );
    assert!(c.tool("ps", json!({"device":"mia"})).unwrap()["count"].is_u64());

    // Mistakes are answered, not guessed at.
    let wrong = |c: &mut Client, name: &str, arguments: Value| {
        c.ask("tools/call", json!({"name":name,"arguments":arguments}))["error"]["code"].clone()
    };
    assert_eq!(wrong(&mut c, "approve", json!({})), -32602);
    assert_eq!(wrong(&mut c, "say", json!({"text":"没说在哪"})), -32602);
    assert_eq!(
        wrong(
            &mut c,
            "say",
            json!({"channel":"大厅","text":"x","files":["a"]})
        ),
        -32602
    );
    assert_eq!(c.ask("nothing", json!({}))["error"]["code"], -32601);
    writeln!(c.stdin, "not json").unwrap();
    assert_eq!(c.receive()["error"]["code"], -32700);
}

#[cfg(target_os = "linux")]
#[test]
fn a_long_call_neither_blocks_others_nor_survives_being_cancelled() {
    let site = Site::new();
    site.join("kai");
    let _kai = site.daemon("kai");
    let mut c = Client::start(&site, "kai");
    let slow = json!({"name":"exec","arguments":{"device":"kai","command":"sleep 303.1"}});
    c.send(&json!({"jsonrpc":"2.0","id":"slow","method":"tools/call","params":slow}));
    eventually("it runs", 10, || (running("303.1") == 1).then_some(()));
    assert!(c.ask("ping", json!({}))["result"].is_object());
    c.tool("channels", json!({})).unwrap();
    c.send(
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"slow"}}),
    );
    eventually("it is gone", 5, || (running("303.1") == 0).then_some(()));
    // Ends with its client.
    let Client {
        mut child, stdin, ..
    } = c;
    drop(stdin);
    eventually("it exits", 8, || child.0.try_wait().unwrap());
}
