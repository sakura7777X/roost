//! One server, a few computers and a stand-in for Discord, all on this machine.
#![allow(dead_code)]
pub mod discord;

use std::{
    fs,
    io::Write,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicU16, Ordering},
    thread,
    time::{Duration, Instant},
};

pub use discord::Fake;
use serde_json::Value;
use shared::APP;

/// Where Cargo put the programs under test: beside the directory it gives tests to use.
fn program(name: &str) -> PathBuf {
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    target
        .join(profile)
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Each test process counts through its own few ports, below those the system hands out.
/// Asking the system for a free one and closing it again lets two servers get the same.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let first = 20_000 + (std::process::id() % 800) as u16 * 15;
    loop {
        let port = first + NEXT.fetch_add(1, Ordering::Relaxed);
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

pub fn success(out: Output) -> String {
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}

pub fn failure(out: Output) -> String {
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).into()
}

/// `ROOST_<NAME>`.
pub fn variable(name: &str) -> String {
    format!("{}_{name}", APP.to_uppercase())
}

/// Waits for something that happens on its own.
pub fn eventually<T>(what: &str, seconds: u64, mut probe: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < end, "never happened: {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// A process that dies with the test.
pub struct Running(pub Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub struct Site {
    pub root: tempfile::TempDir,
    pub discord: Fake,
    port: u16,
    /// Where the outside world finds the server, if not directly at `port`.
    front: Option<u16>,
    server: Option<Running>,
    pub server_env: Vec<(String, String)>,
    pub client_env: Vec<(String, String)>,
}

impl Site {
    /// A configured server, running, with no members yet.
    pub fn new() -> Self {
        let mut site = Self::unconfigured();
        site.admin(&["init"]);
        let token = site.file("server.token", &site.discord.bot("服务器"));
        site.admin(&["setup", "discord", "--guild", "900", "--token-file", &token]);
        site.start();
        site
    }

    pub fn unconfigured() -> Self {
        let port = free_port();
        Self {
            root: tempfile::tempdir().unwrap(),
            discord: Fake::start(),
            port,
            front: None,
            server: None,
            server_env: vec![],
            client_env: vec![],
        }
    }

    pub fn url(&self) -> String {
        format!("http://localhost:{}/mount", self.front.unwrap_or(self.port))
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
    /// Writes a file and returns its path as text.
    pub fn file(&self, name: &str, text: &str) -> String {
        fs::write(self.path(name), text).unwrap();
        self.path(name).to_str().unwrap().into()
    }

    fn command(&self, name: &str) -> Command {
        let mut c = Command::new(program(name));
        c.current_dir(self.root.path())
            .stdin(Stdio::null())
            .env("NO_PROXY", "localhost,127.0.0.1")
            .env(variable("DISCORD_API"), &self.discord.url)
            .env(variable("TG_API"), &self.discord.url)
            .env(variable("CITY_API"), format!("{}/city", self.discord.url))
            .env(variable("TG_FAKE"), self.path("tg"));
        c
    }

    pub fn server(&self) -> Command {
        let mut c = self.command(&format!("{APP}-server"));
        c.envs(self.server_env.iter().cloned())
            .arg("--data")
            .arg(self.path("data"));
        c
    }
    pub fn admin(&self, args: &[&str]) -> Value {
        let out = self.server().arg("--json").args(args).output().unwrap();
        serde_json::from_str(&success(out)).unwrap()
    }
    pub fn admin_fails(&self, args: &[&str]) -> String {
        failure(self.server().args(args).output().unwrap())
    }

    pub fn start(&mut self) {
        let log = fs::File::options()
            .create(true)
            .append(true)
            .open(self.path("server.log"))
            .unwrap();
        let child = self
            .server()
            .args(["serve", "--port", &self.port.to_string()])
            .args(["--origin", &self.url()])
            .stderr(log)
            .spawn()
            .unwrap();
        self.server = Some(Running(child));
        eventually("the server listens", 10, || {
            TcpStream::connect(("127.0.0.1", self.port)).ok()
        });
        let ended = self.server.as_mut().unwrap().0.try_wait().unwrap();
        assert!(ended.is_none(), "somebody else listens on {}", self.port);
    }
    /// Puts a reverse proxy in front, which adds the visitor's address as Caddy does.
    /// Call before the server starts.
    pub fn behind_proxy(&mut self, visitor: &'static str) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        self.front = Some(listener.local_addr().unwrap().port());
        let port = self.port;
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                thread::spawn(move || forward(client, port, visitor));
            }
        });
    }
    pub fn stop(&mut self) {
        self.server = None;
    }

    pub fn cli(&self, home: &str) -> Command {
        let mut c = self.command(APP);
        c.envs(self.client_env.iter().cloned())
            .args(["--home", home]);
        c
    }
    pub fn output(&self, home: &str, args: &[&str]) -> Output {
        self.cli(home).args(args).output().unwrap()
    }
    /// The command's JSON result.
    pub fn run(&self, home: &str, args: &[&str]) -> Value {
        let out = self.cli(home).arg("--json").args(args).output().unwrap();
        serde_json::from_str(&success(out)).unwrap()
    }
    /// The command's text, as people see it.
    pub fn text(&self, home: &str, args: &[&str]) -> String {
        success(self.output(home, args))
    }
    /// The complaint of a command that must fail.
    pub fn fails(&self, home: &str, args: &[&str]) -> String {
        failure(self.output(home, args))
    }

    /// Creates a member with both bots.
    pub fn member(&self, name: &str) {
        let discord = self.file(&format!("{name}.token"), &self.discord.bot(name));
        let tg = self.file(&format!("{name}.tg"), &format!("TG-SECRET-{name}"));
        self.admin(&[
            "member",
            "add",
            name,
            "--discord-token-file",
            &discord,
            "--tg-token-file",
            &tg,
        ]);
    }

    /// Connects the warehouse channel, as an administrator would by posting in it.
    pub fn setup_tg(&self) {
        std::fs::create_dir_all(self.path("tg")).unwrap();
        let post = |id: i64, chat: i64, kind: &str| {
            serde_json::json!({"update_id":id,
                "channel_post":{"chat":{"id":chat,"type":kind,"title":"仓库"}}})
        };
        // An old post from some other channel must not be mistaken for the answer.
        self.discord.world().tg_updates = vec![post(5, -1009, "channel")];
        let (hash, token) = (
            self.file("tg.hash", "HASH-SECRET"),
            self.file("tg.token", "TG-SECRET-server"),
        );
        let discord = self.discord.clone();
        let poster = thread::spawn(move || {
            thread::sleep(Duration::from_millis(500));
            let mut world = discord.world();
            world.tg_updates.push(post(6, -5, "group"));
            world.tg_updates.push(post(7, -1001234567890, "channel"));
        });
        let done = self.admin(&[
            "setup",
            "tg",
            "--api-id",
            "12345",
            "--api-hash-file",
            &hash,
            "--token-file",
            &token,
        ]);
        poster.join().unwrap();
        assert_eq!(done["channel"], -1001234567890i64);
    }
    pub fn invite(&self, name: &str) -> String {
        self.admin(&["invite", name])["invite"]
            .as_str()
            .unwrap()
            .into()
    }
    pub fn enroll(&self, home: &str, code: &str, extra: &[&str]) -> Output {
        let mut child = self
            .cli(home)
            .args(["enroll", "--server", &self.url()])
            .args(
                (!extra.contains(&"--label"))
                    .then_some(["--label", home])
                    .into_iter()
                    .flatten(),
            )
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{code}").unwrap();
        child.wait_with_output().unwrap()
    }
    /// A member with one computer, whose home directory and label are the member's name.
    pub fn join(&self, name: &str) {
        self.member(name);
        success(self.enroll(name, &self.invite(name), &[]));
    }
    pub fn device(&self, home: &str) -> i64 {
        let text = fs::read(self.path(home).join("identity.json")).unwrap();
        serde_json::from_slice::<Value>(&text).unwrap()["device"]
            .as_i64()
            .unwrap()
    }
    pub fn db(&self) -> rusqlite::Connection {
        let db =
            rusqlite::Connection::open(self.path("data").join(format!("{APP}.sqlite"))).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db
    }
    pub fn server_log(&self) -> String {
        fs::read_to_string(self.path("server.log")).unwrap_or_default()
    }
}

impl Site {
    /// Starts a machine's background service and waits until the server sees it.
    pub fn daemon(&self, home: &str) -> Running {
        let log = fs::File::create(self.path(&format!("{home}.log"))).unwrap();
        let child = self.cli(home).arg("daemon").stderr(log).spawn().unwrap();
        let daemon = Running(child);
        eventually(&format!("{home} is online"), 20, || {
            let d = self.seen(home);
            // `remote` arrives with the first report, a moment after the link.
            (d["online"] == true && !d["remote"].is_null() && !d["platform"].as_str()?.is_empty())
                .then_some(())
        });
        daemon
    }
    /// How the server lists this machine.
    pub fn seen(&self, home: &str) -> Value {
        let id = self.device(home);
        let list = self.admin(&["devices"]);
        let mut found = list.as_array().unwrap().iter().filter(|d| d["id"] == id);
        found.next().cloned().unwrap_or_default()
    }
    /// Requests access, has the server approve it, and returns the request's number.
    pub fn grant(&self, from: &str, to: &str, minutes: &str) -> String {
        let ask = [
            "access",
            "request",
            to,
            "--minutes",
            minutes,
            "--reason",
            "测试",
        ];
        let id = self.run(from, &ask)[0]["id"].to_string();
        assert_eq!(
            self.admin(&["access", "approve", &id])[0]["status"],
            "approved"
        );
        id
    }
}

/// Passes one connection on, with an address added to its first request.
fn forward(mut client: TcpStream, port: u16, visitor: &str) -> Option<()> {
    use std::io::Read;
    let mut server = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let (mut head, mut buf) = (vec![], [0u8; 4096]);
    let end = loop {
        let n = client.read(&mut buf).ok().filter(|n| *n > 0)?;
        head.extend_from_slice(&buf[..n]);
        if let Some(at) = head.windows(2).position(|w| w == b"\r\n") {
            break at + 2;
        }
    };
    server.write_all(&head[..end]).ok()?;
    write!(server, "X-Forwarded-For: {visitor}\r\n").ok()?;
    server.write_all(&head[end..]).ok()?;
    let (mut from, mut to) = (server.try_clone().ok()?, client.try_clone().ok()?);
    thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = to.shutdown(std::net::Shutdown::Both);
    });
    let _ = std::io::copy(&mut client, &mut server);
    let _ = server.shutdown(std::net::Shutdown::Both);
    Some(())
}

/// How many processes have this text among their arguments, apart from our own tools.
#[cfg(target_os = "linux")]
pub fn running(argument: &str) -> usize {
    let commands = fs::read_dir("/proc").unwrap().flatten().filter_map(|e| {
        let text = fs::read(e.path().join("cmdline")).ok()?;
        let parts: Vec<_> = text.split(|b| *b == 0).map(<[u8]>::to_vec).collect();
        Some(parts)
    });
    commands
        .filter(|c| c[0].ends_with(b"sleep") && c.iter().any(|a| a == argument.as_bytes()))
        .count()
}

pub fn mode(path: &Path) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata().unwrap().permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        0
    }
}
