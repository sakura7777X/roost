//! This terminal in raw mode, attached to a terminal on another machine.
use std::{
    io::{IsTerminal, Read, Write},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use crate::{
    APP,
    remote::{BEAT, Remote, explain, text},
};

#[cfg(unix)]
mod raw {
    pub struct Raw(libc::termios);
    impl Raw {
        pub fn enter() -> std::io::Result<Self> {
            // SAFETY: termios is plain data and fd 0 was checked to be a terminal.
            unsafe {
                let mut saved = std::mem::zeroed();
                if libc::tcgetattr(0, &mut saved) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut raw = saved;
                libc::cfmakeraw(&mut raw);
                if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(Self(saved))
            }
        }
    }
    impl Drop for Raw {
        fn drop(&mut self) {
            // SAFETY: restores the attributes read in `enter`.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.0);
            }
        }
    }
    pub fn size() -> (u16, u16) {
        // SAFETY: winsize is plain data; a failed ioctl leaves the zeroed default.
        let ws: libc::winsize = unsafe {
            let mut ws = std::mem::zeroed();
            libc::ioctl(1, libc::TIOCGWINSZ, &mut ws);
            ws
        };
        if ws.ws_col == 0 {
            (80, 24)
        } else {
            (ws.ws_col, ws.ws_row)
        }
    }
}

#[cfg(windows)]
mod raw {
    use windows_sys::Win32::System::Console::*;
    pub struct Raw(u32, u32);
    impl Raw {
        pub fn enter() -> std::io::Result<Self> {
            // SAFETY: standard handles of this process; modes are plain integers.
            unsafe {
                let (input, output) = (
                    GetStdHandle(STD_INPUT_HANDLE),
                    GetStdHandle(STD_OUTPUT_HANDLE),
                );
                let (mut i, mut o) = (0, 0);
                if GetConsoleMode(input, &mut i) == 0 || GetConsoleMode(output, &mut o) == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let keys = (i & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                if SetConsoleMode(input, keys) == 0
                    || SetConsoleMode(
                        output,
                        o | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT,
                    ) == 0
                {
                    let error = std::io::Error::last_os_error();
                    SetConsoleMode(input, i);
                    return Err(error);
                }
                Ok(Self(i, o))
            }
        }
    }
    impl Drop for Raw {
        fn drop(&mut self) {
            // SAFETY: restores the modes read in `enter`.
            unsafe {
                SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), self.0);
                SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), self.1);
            }
        }
    }
    pub fn size() -> (u16, u16) {
        // SAFETY: the buffer info struct is plain data, read only on success.
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) == 0 {
                return (80, 24);
            }
            let w = info.srWindow;
            (
                (w.Right - w.Left + 1).max(20) as u16,
                (w.Bottom - w.Top + 1).max(5) as u16,
            )
        }
    }
}

/// Returns the remote shell's exit status.
pub async fn shell(remote: &Remote, device: i64) -> Result<i32> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "shell 要在真正的终端里用；脚本请用 {APP} exec"
    );
    let mut size = raw::size();
    let args = json!({"cols":size.0,"rows":size.1});
    let (mut tx, mut rx) = remote.open(device, "shell", args).await?;
    let raw = raw::Raw::enter().context("这个终端切不到原始模式")?;
    let (keys, mut typed) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || keys.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut out = std::io::stdout();
    let mut resized = tokio::time::interval(Duration::from_millis(500));
    let mut beat = tokio::time::interval(BEAT);
    let last: Value = loop {
        tokio::select! {
            message = rx.next() => match message {
                Some(Ok(Message::Binary(b))) => {
                    out.write_all(&b)?;
                    out.flush()?;
                }
                Some(Ok(Message::Text(t))) => break serde_json::from_str(&t)?,
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break Value::Null,
                _ => {}
            },
            Some(data) = typed.recv() => tx.send(Message::Binary(data.into())).await?,
            _ = resized.tick() => {
                let now = raw::size();
                if now != size {
                    size = now;
                    tx.send(text(json!({"resize":[size.0,size.1]}))).await?;
                }
            }
            _ = beat.tick() => tx.send(Message::Ping(Default::default())).await?,
        }
    };
    // Back to normal before saying anything.
    drop(raw);
    if let Some(reason) = last["reason"].as_str().or(last["error"].as_str()) {
        bail!("{}", explain(reason));
    }
    match last["exit"].as_i64() {
        Some(code) => Ok(code as i32),
        None => bail!("连接断了"),
    }
}
