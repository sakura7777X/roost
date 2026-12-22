mod common;

use std::{
    io::{Read, Write},
    net::TcpListener,
    process::Stdio,
    thread,
    time::Duration,
};

use common::*;
use serde_json::json;
use shared::APP;

/// Two members, each with a machine online.
fn site() -> (Site, Running, Running) {
    let site = Site::new();
    site.join("kai");
    site.join("mia");
    let (kai, mia) = (site.daemon("kai"), site.daemon("mia"));
    (site, kai, mia)
}

/// Something that takes half a minute.
const SLOW: &str = if cfg!(windows) {
    "ping -n 30 127.0.0.1"
} else {
    "sleep 30"
};

fn printed(out: std::process::Output) -> String {
    success(out)
}

#[cfg(unix)]
#[test]
fn the_server_enters_machines_that_are_open_and_members_their_own() {
    let (site, _kai, _mia) = site();
    let run = |args: &[&str]| site.server().args(args).output().unwrap();
    assert_eq!(
        printed(run(&["exec", "mia", "--", "echo", "来自", "mia"])),
        "来自 mia"
    );
    let out = run(&["exec", &format!("{APP}-MIA"), "--", "echo oops >&2; exit 7"]);
    assert_eq!(
        (out.status.code(), &out.stderr[..]),
        (Some(7), &b"oops\n"[..])
    );
    let ps = site.admin(&["ps", "mia"]);
    assert!(ps["count"].as_u64().unwrap() > 0 && ps["items"][0]["name"].is_string());
    // Input, a directory, a deadline, and a result in one piece.
    let mut cat = site
        .server()
        .args(["exec", "mia", "--", "cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    cat.stdin.take().unwrap().write_all(&[7; 300_000]).unwrap();
    assert_eq!(cat.wait_with_output().unwrap().stdout, vec![7; 300_000]);
    assert_eq!(
        printed(run(&["exec", "mia", "--cwd", "/", "--", "pwd"])),
        "/"
    );
    assert!(failure(run(&["exec", "mia", "--cwd", "/nowhere", "--", "pwd"])).contains("启动不了"));
    let out = run(&[
        "--json",
        "exec",
        "mia",
        "--timeout",
        "1",
        "--",
        "echo 开始; sleep 20",
    ]);
    assert_eq!(out.status.code(), Some(124));
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        result,
        json!({"exit":124,"timeout":true,"truncated":false,"stdout":"开始\n","stderr":""})
    );
    let out = run(&["--json", "exec", "mia", "--", "head -c 400000 /dev/zero"]);
    let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (
            &result["truncated"],
            result["stdout"].as_str().unwrap().len()
        ),
        (&json!(true), 256 * 1024)
    );

    assert_eq!(
        printed(site.output("mia", &["exec", "mia", "--", "echo", "自己"])),
        "自己"
    );
    // A failure of ours is told apart from one of the command's.
    let refused = site.output("kai", &["exec", "mia", "--", "true"]);
    assert_eq!(refused.status.code(), Some(255));
    assert!(failure(refused).contains("要先申请"));
    for kind in ["ps", "proxy"] {
        assert!(
            site.fails("kai", &[kind, "mia"]).contains("要先申请"),
            "{kind}"
        );
    }

    // The machine's own switch stops everyone, the server included.
    site.run("mia", &["policy", "remote", "off"]);
    assert!(failure(run(&["exec", "mia", "--", "true"])).contains("本机开关关着"));
    assert!(site.fails("mia", &["ps", "mia"]).contains("本机开关关着"));
    eventually("the list shows it", 5, || {
        (site.seen("mia")["remote"] == false).then_some(())
    });
    // And a machine enrolled as closed starts that way.
    success(site.enroll("closed", &site.invite("kai"), &["--closed"]));
    let _closed = site.daemon("closed");
    assert!(failure(run(&["exec", "closed", "--", "true"])).contains("本机开关关着"));
    assert!(failure(run(&["exec", "nobody", "--", "true"])).contains("没有叫 nobody"));
    let history: i64 = site
        .db()
        .query_row(
            "SELECT count(*) FROM remote_sessions WHERE who='@server' AND outcome='remote_off'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(history, 2);
}

#[test]
fn asking_approving_and_giving_back() {
    let (site, _kai, _mia) = site();
    let ask = |minutes: &str| {
        let out = site.output(
            "kai",
            &[
                "--json",
                "access",
                "request",
                "mia",
                "--minutes",
                minutes,
                "--reason",
                "修 构建",
            ],
        );
        match out.status.success() {
            true => {
                Ok(serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()[0].clone())
            }
            false => Err(failure(out)),
        }
    };
    assert!(ask("121").unwrap_err().contains("超过上限"));
    site.admin(&["config", "set", "max-minutes", "200"]);
    let asked = ask("121").unwrap();
    assert_eq!(
        (&asked["status"], &asked["owner"], &asked["reason"]),
        (&json!("pending"), &json!("mia"), &json!("修 构建"))
    );
    assert!(ask("5").unwrap_err().contains("已经有一条"));
    let id = asked["id"].to_string();
    // Members cannot approve, whichever way they try.
    assert!(
        !site
            .output("mia", &["access", "approve", &id])
            .status
            .success()
    );
    assert!(
        site.fails("kai", &["exec", "mia", "--", "true"])
            .contains("要先申请")
    );
    for member in ["kai", "mia"] {
        assert!(site.text(member, &["check"]).contains("等批准"), "{member}");
    }
    let approved = &site.admin(&["access", "approve", &id, "--minutes", "30"])[0];
    assert_eq!(
        (&approved["status"], &approved["minutes"]),
        (&json!("approved"), &json!(30))
    );
    let length = approved["expires"].as_i64().unwrap() - approved["decided"].as_i64().unwrap();
    assert_eq!(length, 1800);
    assert_eq!(
        printed(site.output("kai", &["exec", "mia", "--", "echo 进来了"])),
        "进来了"
    );
    assert!(site.text("kai", &["check"]).contains("已批准"));
    // The approval is for this machine and this member only.
    assert!(
        site.fails("mia", &["exec", "kai", "--", "true"])
            .contains("要先申请")
    );
    site.run("kai", &["access", "cancel", &id]);
    assert!(
        site.fails("kai", &["exec", "mia", "--", "true"])
            .contains("要先申请")
    );
    assert!(
        site.admin_fails(&["access", "approve", &id])
            .contains("状态已经变了")
    );

    let id = ask("5").unwrap()["id"].to_string();
    assert!(
        site.fails("mia", &["access", "cancel", &id])
            .contains("没有这个东西")
    );
    assert_eq!(site.admin(&["access", "deny", &id])[0]["status"], "denied");
    // One that nobody answers lapses by itself; nothing approves it.
    let id = ask("5").unwrap()["id"].to_string();
    site.db()
        .execute("UPDATE grants SET expires=unixepoch()-1 WHERE id=?", [&id])
        .unwrap();
    assert_eq!(site.run("kai", &["access"])[0]["status"], "lapsed");
    assert!(
        site.admin_fails(&["access", "approve", &id])
            .contains("状态已经变了")
    );
    assert!(
        site.fails("kai", &["exec", "mia", "--", "true"])
            .contains("要先申请")
    );
    assert!(
        site.fails("kai", &["access", "request", "kai", "--reason", "x"])
            .contains("自己的机器")
    );
    assert!(
        site.fails("kai", &["access", "request", "mia", "--reason", " "])
            .contains("写理由")
    );
}

/// Takes half a minute, in a program that no other test starts.
#[cfg(windows)]
const WAIT: &str = "waitfor /T 30 nothing";
#[cfg(windows)]
fn waiting() -> bool {
    let out = std::process::Command::new("tasklist").output().unwrap();
    String::from_utf8_lossy(&out.stdout).contains("waitfor.exe")
}

/// The same ground on Windows, where commands go to cmd.exe.
#[cfg(windows)]
#[test]
fn commands_run_on_windows_too() {
    let (site, _kai, _mia) = site();
    let run = |args: &[&str]| site.server().args(args).output().unwrap();
    assert_eq!(
        printed(run(&["exec", "mia", "--", "echo", "来自", "mia"])),
        "来自 mia"
    );
    let out = run(&["exec", "mia", "--", "echo oops>&2 & exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    assert!(String::from_utf8_lossy(&out.stderr).contains("oops"));
    let out = run(&["exec", "mia", "--timeout", "1", "--", WAIT]);
    assert_eq!(out.status.code(), Some(124));
    eventually("the late command is gone", 3, || (!waiting()).then_some(()));
    let out = run(&["exec", "mia", "--", r#"echo "a & b" 100%% !x! ^& c"#]);
    assert_eq!(printed(out), r#""a & b" 100%% !x! & c"#);
    assert!(site.admin(&["ps", "mia"])["count"].as_u64().unwrap() > 0);
    // Cutting a session ends what it started, not only the cmd.exe around it.
    let mut child = site
        .server()
        .args(["exec", "mia", "--", WAIT])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    eventually("the command runs", 10, || waiting().then_some(()));
    site.run("mia", &["policy", "remote", "off"]);
    eventually("the session is cut", 5, || child.try_wait().unwrap());
    eventually("the processes are gone", 3, || (!waiting()).then_some(()));
    assert!(failure(run(&["exec", "mia", "--", "echo"])).contains("本机开关关着"));
}

/// Starts `sleep <length>` on mia's machine from kai's, plus a child of its own.
#[cfg(target_os = "linux")]
fn long_command(site: &Site, length: &str) -> std::process::Child {
    let line = format!("sleep {length} & sleep {length}");
    let child = site
        .cli("kai")
        .args(["exec", "mia", "--", &line])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    eventually("the command runs", 10, || {
        (running(length) == 2).then_some(())
    });
    child
}

/// The controlling side hears why, and the processes are really gone.
#[cfg(target_os = "linux")]
fn ends_with(child: std::process::Child, length: &str, reason: &str, within: u64) {
    let started = std::time::Instant::now();
    let out = child.wait_with_output().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(within),
        "{:?}",
        started.elapsed()
    );
    let said = failure(out);
    assert!(said.contains(reason), "{said}");
    eventually("the processes are gone", 3, || {
        (running(length) == 0).then_some(())
    });
}

#[cfg(target_os = "linux")]
fn shorten(site: &Site, grant: &str, seconds: i64) {
    site.db()
        .execute(
            "UPDATE grants SET expires=unixepoch()+? WHERE id=?",
            rusqlite::params![seconds, grant],
        )
        .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn an_approval_that_runs_out_stops_what_it_started() {
    let (site, _kai, _mia) = site();
    let id = site.grant("kai", "mia", "5");
    shorten(&site, &id, 4);
    ends_with(long_command(&site, "301.1"), "301.1", "许可到期", 8);
    assert!(
        site.fails("kai", &["exec", "mia", "--", "true"])
            .contains("要先申请")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_revoked_approval_stops_what_it_started() {
    let (site, _kai, _mia) = site();
    let id = site.grant("kai", "mia", "5");
    let child = long_command(&site, "301.2");
    // A second approval does not keep the door open once access is withdrawn.
    site.grant("kai", "mia", "10");
    site.admin(&["access", "revoke", &id]);
    ends_with(child, "301.2", "许可被撤销", 4);
    assert!(
        site.fails("kai", &["exec", "mia", "--", "true"])
            .contains("要先申请")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_local_switch_stops_what_is_running() {
    let (site, _kai, _mia) = site();
    site.grant("kai", "mia", "5");
    let child = long_command(&site, "301.3");
    site.run("mia", &["policy", "remote", "off"]);
    ends_with(child, "301.3", "本机开关关着", 4);
}

#[cfg(target_os = "linux")]
#[test]
fn either_side_alone_enforces_the_deadline() {
    for (side, length) in [("server", "301.4"), ("daemon", "301.5")] {
        let mut site = Site::new();
        let lax = vec![(variable("TEST_OVERSLEEP"), side.to_owned())];
        site.stop();
        site.server_env = lax.clone();
        site.start();
        site.join("kai");
        site.join("mia");
        site.client_env = lax;
        let _mia = site.daemon("mia");
        let id = site.grant("kai", "mia", "5");
        shorten(&site, &id, 4);
        ends_with(long_command(&site, length), length, "许可到期", 8);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_stops_with_its_connection_even_if_it_never_reads() {
    let (site, _kai, _mia) = site();
    let id = site.grant("kai", "mia", "5");
    // Somebody pulls the plug.
    let mut child = long_command(&site, "301.6");
    child.kill().unwrap();
    child.wait().unwrap();
    eventually("the processes are gone", 5, || {
        (running("301.6") == 0).then_some(())
    });

    // Input piles up in front of a command that does not take it; revoking still works.
    let mut child = site
        .cli("kai")
        .args(["exec", "mia", "--", "sleep 301.7"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let feeder = thread::spawn(move || while stdin.write_all(&[0; 65536]).is_ok() {});
    eventually("the command runs", 10, || {
        (running("301.7") == 1).then_some(())
    });
    thread::sleep(Duration::from_secs(1));
    site.admin(&["access", "revoke", &id]);
    eventually("the process is gone", 5, || {
        (running("301.7") == 0).then_some(())
    });
    let _ = child.kill();
    child.wait().unwrap();
    feeder.join().unwrap();

    // What a finished command left behind goes too, unless it was detached on purpose.
    site.run(
        "mia",
        &[
            "exec",
            "mia",
            "--",
            "sleep 301.8 & setsid sleep 301.9 >/dev/null 2>&1 &",
        ],
    );
    eventually("only the detached one stays", 3, || {
        (running("301.8") == 0 && running("301.9") == 1).then_some(())
    });
    let _ = std::process::Command::new("pkill")
        .args(["-f", "sleep 301.9"])
        .status();
}

#[test]
fn a_revoked_machine_or_member_is_out() {
    let (site, _kai, _mia) = site();
    site.grant("kai", "mia", "5");
    let mut child = site
        .cli("kai")
        .args(["exec", "mia", "--", SLOW])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_secs(1));
    // The machine that is doing the controlling.
    site.admin(&["revoke", &site.device("kai").to_string()]);
    let gone = eventually("the session is cut", 9, || child.try_wait().unwrap());
    assert!(!gone.success());
    assert!(site.fails("kai", &["devices"]).contains("401"));
    site.admin(&["member", "disable", "mia"]);
    assert!(
        site.admin_fails(&["exec", "mia", "--", "true"])
            .contains("没有叫 mia")
    );
}

#[test]
fn tunnels_reach_only_the_ssh_port_of_the_machine_itself() {
    let (site, _kai, _mia) = site();
    // Stands in for the SSH service.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream.write_all(b"SSH-2.0-test\r\n").unwrap();
            let mut buf = [0u8; 5];
            if stream.read_exact(&mut buf).is_ok() {
                let _ = stream.write_all(&buf.map(|b| b.to_ascii_uppercase()));
            }
        }
    });
    site.run("mia", &["policy", "remote", "on", "--ssh-port", "1"]);
    assert!(
        site.admin_fails(&["proxy", &format!("{APP}-mia")])
            .contains("没有开 SSH")
    );
    site.run("mia", &["policy", "remote", "on", "--ssh-port", &port]);
    let mut child = site
        .server()
        .args(["proxy", &format!("{APP}-mia")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"hello").unwrap();
    let mut text = [0u8; 19];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut text)
        .unwrap();
    assert_eq!(&text, b"SSH-2.0-test\r\nHELLO");
    child.kill().unwrap();
    child.wait().unwrap();
    // The switch closes an open tunnel as well.
    let mut child = site
        .server()
        .args(["proxy", "mia"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut text[..14])
        .unwrap();
    site.run("mia", &["policy", "remote", "off"]);
    eventually("the tunnel closes", 5, || child.try_wait().unwrap());
}

#[test]
fn the_hosts_own_door_stays_shut_for_everyone_else() {
    let site = Site::new();
    let door: serde_json::Value =
        serde_json::from_slice(&std::fs::read(site.path("data/host.json")).unwrap()).unwrap();
    let (url, key) = (door["url"].as_str().unwrap(), door["key"].as_str().unwrap());
    let ask = |key: &str, header: Option<(&str, &str)>| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut request = client.get(format!("{url}/access")).bearer_auth(key);
            if let Some((name, value)) = header {
                request = request.header(name, value);
            }
            request.send().await.unwrap().status().as_u16()
        })
    };
    assert_eq!(ask(key, None), 200);
    assert_eq!(ask("wrong", None), 404);
    assert_eq!(ask(key, Some(("x-forwarded-for", "1.2.3.4"))), 404);
    assert_eq!(ask(key, Some(("forwarded", "for=1.2.3.4"))), 404);
}

/// A real terminal in front of `shell`, as a person would have.
#[cfg(target_os = "linux")]
#[test]
fn a_terminal_works_and_ends_with_everything_in_it() {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    use std::sync::{Arc, Mutex};
    let (site, _kai, _mia) = site();
    let id = site.grant("kai", "mia", "5");
    let open = || {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let plain = site.cli("kai");
        let mut cmd = CommandBuilder::new(plain.get_program());
        cmd.args(plain.get_args().chain(["shell".as_ref(), "mia".as_ref()]));
        cmd.cwd(site.root.path());
        for (key, value) in plain.get_envs() {
            cmd.env(key, value.unwrap());
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        let (mut reader, writer) = (
            pair.master.try_clone_reader().unwrap(),
            pair.master.take_writer().unwrap(),
        );
        let screen = Arc::new(Mutex::new(String::new()));
        let shown = screen.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                shown
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        // Keep the master: the terminal would close without it.
        (child, writer, screen, pair.master)
    };
    let (mut child, mut keys, screen, _master) = open();
    let shows = |screen: &Arc<Mutex<String>>, text: &str| {
        let what = format!("the terminal shows {text}");
        eventually(&what, 10, || {
            screen.lock().unwrap().contains(text).then_some(())
        });
    };
    keys.write_all(b"echo $((40+2)) by $ROOST_REMOTE_MEMBER\r")
        .unwrap();
    shows(&screen, "42 by kai");
    keys.write_all(b"exit 3\r").unwrap();
    assert_eq!(child.wait().unwrap().exit_code(), 3);

    let (mut child, mut keys, screen, _master) = open();
    keys.write_all(b"sleep 302.1 &\rsleep 302.2\r").unwrap();
    eventually("both run", 10, || {
        (running("302.1") == 1 && running("302.2") == 1).then_some(())
    });
    site.admin(&["access", "revoke", &id]);
    shows(&screen, "许可被撤销");
    assert_eq!(child.wait().unwrap().exit_code(), 255);
    eventually("both are gone", 3, || {
        (running("302.1") + running("302.2") == 0).then_some(())
    });
}

/// The real thing, where OpenSSH is installed: a login, a copy each way, and rsync.
#[cfg(target_os = "linux")]
#[test]
fn ordinary_ssh_tools_work_through_the_tunnel() {
    use std::{fs, net::TcpStream, path::Path, process::Command};
    if !["/usr/sbin/sshd", "/usr/bin/ssh", "/usr/bin/rsync"]
        .iter()
        .all(|p| Path::new(p).exists())
    {
        eprintln!("skipped: OpenSSH or rsync is not installed");
        return;
    }
    let (site, _kai, _mia) = site();
    let port = free_port().to_string();
    let at = |name: &str| site.path(name).to_str().unwrap().to_owned();
    for key in ["host_key", "user_key"] {
        let args = ["-q", "-t", "ed25519", "-N", "", "-f", &at(key)];
        assert!(
            Command::new("ssh-keygen")
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    site.file("sshd_config", &format!(
        "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\n\
         StrictModes no\nUsePAM no\nPidFile none\nPermitRootLogin yes\nSubsystem sftp internal-sftp\n",
        at("host_key"), at("user_key.pub")));
    // Left over from the system's service on some machines, missing on others.
    let _ = fs::create_dir_all("/run/sshd");
    let sshd = Command::new("/usr/sbin/sshd")
        .args(["-D", "-e", "-f", &at("sshd_config")])
        .stderr(fs::File::create(site.path("sshd.log")).unwrap())
        .spawn()
        .unwrap();
    let _sshd = Running(sshd);
    eventually("sshd listens", 10, || {
        TcpStream::connect(format!("127.0.0.1:{port}")).ok()
    });
    site.run("mia", &["policy", "remote", "on", "--ssh-port", &port]);
    site.grant("kai", "mia", "5");

    // The two lines from the handbook, plus what keeps this test to itself.
    let plain = site.cli("kai");
    let program = plain.get_program().to_str().unwrap();
    let config = site.file(
        "ssh_config",
        &format!(
            "Host {APP}-*\n  ProxyCommand {program} --home {} proxy %n\n  IdentityFile {}\n\
         \x20 StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  LogLevel ERROR\n",
            at("kai"),
            at("user_key")
        ),
    );
    let run = |name: &str, args: &[&str]| {
        let mut c = Command::new(name);
        c.current_dir(site.root.path()).stdin(Stdio::null());
        for (key, value) in plain.get_envs() {
            c.env(key, value.unwrap());
        }
        success(c.args(args).output().unwrap())
    };
    let host = format!("{APP}-mia");
    assert_eq!(
        run("ssh", &["-F", &config, &host, "echo", "through"]),
        "through"
    );
    let data: Vec<u8> = (0..3_000_000u32).map(|n| (n * 31 / 7) as u8).collect();
    fs::write(site.path("sent"), &data).unwrap();
    run(
        "scp",
        &["-F", &config, "sent", &format!("{host}:{}", at("there"))],
    );
    run(
        "scp",
        &["-F", &config, &format!("{host}:{}", at("there")), "back"],
    );
    assert_eq!(fs::read(site.path("back")).unwrap(), data);
    run(
        "rsync",
        &[
            "-e",
            &format!("ssh -F {config}"),
            "sent",
            &format!("{host}:{}", at("synced")),
        ],
    );
    assert_eq!(fs::read(site.path("synced")).unwrap(), data);
}
