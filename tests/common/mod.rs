//! One server, a few computers and a stand-in for Discord, all on this machine.
#![allow(dead_code)]
pub mod discord;

use std::{
    fs,
    io::Write,
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

pub use discord::Fake;
use serde_json::Value;
use shared::APP;

/// Where Cargo put the programs under test.
fn program(name: &str) -> PathBuf {
    let tests = std::env::current_exe().unwrap();
    let bin = tests.parent().unwrap().parent().unwrap();
    bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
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
        let port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Self {
            root: tempfile::tempdir().unwrap(),
            discord: Fake::start(),
            port,
            server: None,
            server_env: vec![],
            client_env: vec![],
        }
    }

    pub fn url(&self) -> String {
        format!("http://localhost:{}/mount", self.port)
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
            .env(
                format!("{}_DISCORD_API", APP.to_uppercase()),
                &self.discord.url,
            );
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

    /// Creates a member with a Discord bot.
    pub fn member(&self, name: &str) {
        let token = self.file(&format!("{name}.token"), &self.discord.bot(name));
        self.admin(&["member", "add", name, "--discord-token-file", &token]);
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
