//! What this machine does for a session it has let in.
use std::{
    io::{Read, Write},
    process::Stdio,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use shared::{
    APP,
    remote::{Rx, Socket, Tx, closed, pump, text},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::tungstenite::Message;

/// The session's last frame. `None` when the other side is gone; `Err` is a short reason
/// for it, never text from this machine such as a path.
type Last = Result<Option<Value>, &'static str>;

/// Serves one session until it ends by itself or `cut` says why it must. Everything the
/// session started here is stopped before the other side hears about it.
pub async fn session(
    kind: &str,
    args: &Value,
    ssh_port: u16,
    guest: &str,
    ws: Socket,
    cut: oneshot::Receiver<&'static str>,
) {
    let (mut tx, mut rx) = ws.split();
    let work = async {
        match kind {
            "ps" => tokio::task::spawn_blocking(processes)
                .await
                .map_err(|_| "failed")?
                .map(Some),
            "tcp" => tunnel(ssh_port, &mut tx, &mut rx).await,
            "exec" => exec(args, guest, &mut tx, &mut rx).await,
            "shell" => shell(args, guest, &mut tx, &mut rx).await,
            _ => Err("unsupported"),
        }
    };
    // Whichever branch wins, `work` is dropped here, and its guards kill what it started.
    let last = tokio::select! {
        last = work => last.unwrap_or_else(|reason| Some(json!({"error":reason}))),
        reason = cut => reason.ok().map(closed),
    };
    let goodbye = async {
        if let Some(last) = last {
            let _ = tx.send(text(last)).await;
        }
        // Wait for the other side to hang up too: dropping a socket with unread input
        // resets the connection, which can lose the frame just sent.
        let _ = tx.close().await;
        while let Some(Ok(_)) = rx.next().await {}
    };
    let _ = timeout(Duration::from_secs(3), goodbye).await;
}

/// Names and totals only: no command lines, paths or users.
fn processes() -> Result<Value, &'static str> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System};
    let mut sys = System::new().map_err(|_| "unavailable")?;
    let kind = ProcessRefreshKind::nothing().with_cpu().with_memory();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.max(Duration::from_millis(400)));
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f32;
    let mut all: Vec<_> = sys
        .processes()
        .values()
        .map(|p| {
            (
                p.pid().as_u32(),
                p.name(),
                p.cpu_usage() / cores,
                p.memory(),
            )
        })
        .collect();
    // The busiest twenty, then whichever hold the most memory.
    all.sort_by(|a, b| b.2.total_cmp(&a.2).then(b.3.cmp(&a.3)));
    let rest = all.len().min(20);
    all[rest..].sort_by_key(|p| std::cmp::Reverse(p.3));
    let items: Vec<_> = all
        .iter()
        .take(30)
        .map(|(pid, name, cpu, mem)| {
            json!({"pid":pid,"name":name.to_string_lossy(),"mem":mem,
                "cpu":(*cpu as f64 * 10.).round() / 10.})
        })
        .collect();
    Ok(json!({"count":all.len(),"items":items}))
}

/// Only this machine's own SSH service: never another host, never a port of the
/// guest's choosing.
async fn tunnel(port: u16, tx: &mut Tx, rx: &mut Rx) -> Last {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|_| "ssh_unavailable")?;
    let (from, to) = stream.into_split();
    let _ = pump(tx, rx, from, to, Duration::ZERO).await;
    Ok(None)
}

/// A command and everything it starts, killed when dropped.
#[cfg(unix)]
struct Group(i32);
#[cfg(unix)]
impl Group {
    fn of(child: &tokio::process::Child) -> Option<Self> {
        child.id().map(|pid| Self(pid as i32))
    }
}
#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: signals the group that this session created for its own command.
        unsafe {
            libc::kill(-self.0, libc::SIGKILL);
        }
    }
}

/// On Windows, a job: whatever its members start belongs to it, and Windows ends them all
/// as soon as the last handle to it, this one, is closed.
#[cfg(windows)]
struct Group(#[allow(dead_code)] std::os::windows::io::OwnedHandle);
#[cfg(windows)]
impl Group {
    fn of(child: &tokio::process::Child) -> Option<Self> {
        Self::around(child.raw_handle()?)
    }
    /// Joins a process that was started a moment ago.
    fn around(process: std::os::windows::io::RawHandle) -> Option<Self> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        let mut rules = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        rules.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the new handle is checked and then owned; `rules` is what this kind of
        // call expects, with its size; `process` is a live child of ours.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let job = OwnedHandle::from_raw_handle(job);
            let ready = SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const rules).cast(),
                size_of_val(&rules) as u32,
            ) != 0
                && AssignProcessToJobObject(job.as_raw_handle(), process) != 0;
            ready.then_some(Self(job))
        }
    }
}

fn command(line: &str) -> tokio::process::Command {
    #[cfg(unix)]
    {
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(line).process_group(0);
        cmd
    }
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let variable = format!("{}_COMMAND", APP.to_uppercase());
        let mut cmd = tokio::process::Command::new("cmd.exe");
        // UTF-8 instead of the system's own code page, so that output can be read at the
        // other end. cmd.exe looks at the code page only as it starts, hence a second one.
        // The line reaches that one through a variable, put in after the first has done
        // its parsing: nothing in it needs quoting.
        cmd.args(["/D", "/V:ON", "/S", "/C"])
            .raw_arg(format!(
                "\"chcp 65001 >nul & cmd.exe /D /V:OFF /S /C \"!{variable}!\"\""
            ))
            .env(variable, line)
            .creation_flags(CREATE_NO_WINDOW);
        cmd
    }
}

/// Tells programs started here on whose behalf they run.
fn guest_variable() -> String {
    format!("{}_REMOTE_MEMBER", APP.to_uppercase())
}

async fn exec(args: &Value, guest: &str, tx: &mut Tx, rx: &mut Rx) -> Last {
    let line = args["command"].as_str().unwrap_or_default();
    if line.trim().is_empty() {
        return Err("invalid_request");
    }
    let mut cmd = command(line);
    if let Some(dir) = args["cwd"].as_str().map(Into::into).or_else(dirs::home_dir) {
        cmd.current_dir(dir);
    }
    let mut child = cmd
        .env(guest_variable(), guest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "cannot_start")?;
    // Everything the command started goes with it, also when it ends normally: what is
    // meant to stay has to leave this group on purpose (setsid, systemd, a scheduled task).
    let _group = Group::of(&child).ok_or("cannot_start")?;
    let mut stdin = child.stdin.take();
    let (chunks, mut output) = mpsc::channel(16);
    follow(1, child.stdout.take(), chunks.clone());
    follow(2, child.stderr.take(), chunks);

    // Two independent directions: a command that does not read its input must not keep
    // its output from being collected.
    let interrupt = Notify::new();
    let input = async {
        while let Some(Ok(message)) = rx.next().await {
            match message {
                Message::Binary(b) if b.first() == Some(&0) => {
                    if let Some(pipe) = stdin.as_mut()
                        && pipe.write_all(&b[1..]).await.is_err()
                    {
                        stdin = None;
                    }
                }
                Message::Text(t) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or_default();
                    if v["eof"] == true {
                        stdin = None;
                    } else if v["signal"].is_string() {
                        interrupt.notify_one();
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        Ok(None)
    };
    let result = async {
        let limit = args["timeout"].as_u64().unwrap_or(300).clamp(1, 86400);
        let deadline = tokio::time::sleep(Duration::from_secs(limit));
        tokio::pin!(deadline);
        let mut timed_out = false;
        let status = loop {
            tokio::select! {
                Some((channel, data)) = output.recv() => {
                    if send(tx, channel, &data).await.is_err() {
                        return Ok(None);
                    }
                }
                status = child.wait() => break status.map_err(|_| "failed")?,
                _ = interrupt.notified() => {
                    let _ = child.start_kill();
                }
                _ = &mut deadline, if !timed_out => {
                    timed_out = true;
                    let _ = child.start_kill();
                }
            }
        };
        // What it had already written is still in the pipes. They may never close, if it
        // left something running that holds them, so stop once nothing more comes.
        let drain = async {
            let pause = Duration::from_millis(300);
            while let Ok(Some((channel, data))) = timeout(pause, output.recv()).await {
                if send(tx, channel, &data).await.is_err() {
                    break;
                }
            }
        };
        let _ = timeout(Duration::from_secs(30), drain).await;
        // A command stopped at its deadline has no exit status of its own.
        let code = status.code().filter(|_| !timed_out);
        Ok(Some(json!({"exit":code,"timeout":timed_out})))
    };
    tokio::select! {
        last = result => last,
        last = input => last,
    }
}

async fn send(tx: &mut Tx, channel: u8, data: &[u8]) -> Result<(), ()> {
    let frame = [&[channel], data].concat();
    tx.send(Message::Binary(frame.into())).await.map_err(|_| ())
}

fn follow(
    channel: u8,
    pipe: Option<impl tokio::io::AsyncRead + Unpin + Send + 'static>,
    to: mpsc::Sender<(u8, Vec<u8>)>,
) {
    let Some(mut pipe) = pipe else { return };
    tokio::spawn(async move {
        let mut buf = vec![0u8; 16384];
        while let Ok(n) = pipe.read(&mut buf).await {
            if n == 0 || to.send((channel, buf[..n].to_vec())).await.is_err() {
                break;
            }
        }
    });
}

type Master = Box<dyn portable_pty::MasterPty + Send>;

/// Ends a terminal's shell, and whatever runs in its foreground, when dropped.
struct Hangup {
    master: Master,
    #[cfg(unix)]
    shell: Option<u32>,
    #[cfg(windows)]
    _group: Group,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
}

impl Drop for Hangup {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            let front = self.master.process_group_leader();
            let groups: Vec<_> = front
                .into_iter()
                .chain(self.shell.map(|pid| pid as i32))
                .filter(|group| *group > 1)
                .collect();
            let signal = move |number| {
                for group in &groups {
                    // SAFETY: groups that belong to the terminal this session opened.
                    unsafe {
                        libc::kill(-group, number);
                    }
                }
            };
            // A shell that is hung up on passes it on to its background jobs; one that
            // is killed outright cannot. So ask first, and then insist.
            signal(libc::SIGHUP);
            std::thread::sleep(Duration::from_millis(200));
            signal(libc::SIGKILL);
        }
        let _ = self.killer.kill();
    }
}

async fn shell(args: &Value, guest: &str, tx: &mut Tx, rx: &mut Rx) -> Last {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};
    let size = |cols: &Value, rows: &Value| PtySize {
        cols: cols.as_u64().unwrap_or(80).clamp(20, 500) as u16,
        rows: rows.as_u64().unwrap_or(24).clamp(5, 300) as u16,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = native_pty_system()
        .openpty(size(&args["cols"], &args["rows"]))
        .map_err(|_| "cannot_start")?;
    let mut cmd = CommandBuilder::new_default_prog();
    cmd.env(guest_variable(), guest);
    #[cfg(unix)]
    cmd.env("TERM", "xterm-256color");
    if let Some(home) = dirs::home_dir() {
        cmd.cwd(home);
    }
    let mut child = pair.slave.spawn_command(cmd).map_err(|_| "cannot_start")?;
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().map_err(|_| "failed")?;
    let mut writer = pair.master.take_writer().map_err(|_| "failed")?;
    let terminal = Hangup {
        master: pair.master,
        #[cfg(unix)]
        shell: child.process_id(),
        #[cfg(windows)]
        _group: child
            .as_raw_handle()
            .and_then(Group::around)
            .ok_or("cannot_start")?,
        killer: child.clone_killer(),
    };
    // The terminal's own calls block, so each gets a thread. All end with the terminal.
    let (screen, mut shown) = mpsc::channel::<Vec<u8>>(64);
    std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || screen.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let (keys, typed) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        while let Ok(data) = typed.recv() {
            if writer
                .write_all(&data)
                .and_then(|()| writer.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let (done, mut exited) = oneshot::channel();
    std::thread::spawn(move || {
        let _ = done.send(child.wait().map_or(1, |status| status.exit_code()));
    });
    let mut answered = false;
    let status = loop {
        tokio::select! {
            data = shown.recv() => match data {
                Some(mut data) => {
                    // The Windows console opens by asking the terminal where its cursor
                    // is, and shows nothing until told. Answer once, here, so that it
                    // does not depend on the terminal at the other end.
                    if cfg!(windows)
                        && !answered
                        && let Some(at) = data.windows(4).position(|w| w == b"\x1b[6n")
                    {
                        answered = true;
                        data.drain(at..at + 4);
                        let _ = keys.send(b"\x1b[1;1R".to_vec());
                    }
                    if tx.send(Message::Binary(data.into())).await.is_err() {
                        return Ok(None);
                    }
                }
                // On Unix the terminal closes as the shell exits, often before its
                // status has been collected.
                None => break timeout(Duration::from_secs(3), exited).await.ok().and_then(Result::ok),
            },
            message = rx.next() => match message {
                Some(Ok(Message::Binary(b))) => {
                    let _ = keys.send(b.to_vec());
                }
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap_or_default();
                    if v["resize"].is_array() {
                        let _ = terminal.master.resize(size(&v["resize"][0], &v["resize"][1]));
                    }
                }
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Ok(None),
                _ => {}
            },
            code = &mut exited => {
                // Let the last screenful through before reporting the exit.
                let pause = Duration::from_millis(150);
                while let Ok(Some(data)) = timeout(pause, shown.recv()).await {
                    let _ = tx.send(Message::Binary(data.into())).await;
                }
                break code.ok();
            }
        }
    };
    Ok(Some(json!({"exit":status.unwrap_or(1)})))
}
