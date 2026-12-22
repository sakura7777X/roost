//! Commands that reach other machines.
use std::io::{self, IsTerminal, Write};

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use super::{clock, items, print, size, word};
use crate::{api::Login, remote::Remote, terminal};

#[derive(Subcommand)]
pub enum MachineCommand {
    /// 所有机器：谁的、在不在线、开关开没开
    Devices,
    /// 在一台机器上跑一条命令，退出码原样返回
    Exec {
        device: String,
        /// 最多跑多少秒
        #[arg(long, default_value_t = 300)]
        timeout: u64,
        /// 在哪个目录里跑；默认是用户目录
        #[arg(long)]
        cwd: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// 打开一台机器的终端
    Shell { device: String },
    /// 看一台机器上最忙的进程
    Ps { device: String },
    /// 给 SSH 当 ProxyCommand 用
    Proxy { device: String },
}

/// What `exec` exits with when the command could not be run at all, as ssh does.
const TROUBLE: i32 = 255;

pub async fn machine(login: Login, command: MachineCommand, as_json: bool) -> Result<()> {
    let session = matches!(
        command,
        MachineCommand::Exec { .. } | MachineCommand::Shell { .. } | MachineCommand::Proxy { .. }
    );
    let code = match run(login, command, as_json).await {
        Ok(None) => return Ok(()),
        Ok(Some(code)) => code,
        Err(e) if session => {
            eprintln!("Error: {e:#}");
            TROUBLE
        }
        Err(e) => return Err(e),
    };
    // Leave at once: a thread may still be waiting for keys that nobody will press.
    std::process::exit(code)
}

async fn run(login: Login, command: MachineCommand, as_json: bool) -> Result<Option<i32>> {
    let remote = Remote::new(login).await?;
    match command {
        MachineCommand::Devices => {
            print(&remote.devices().await?, as_json, show_devices);
            Ok(None)
        }
        MachineCommand::Ps { device } => {
            let device = remote.find(&device).await?;
            print(&remote.ask(device, "ps").await?, as_json, show_processes);
            Ok(None)
        }
        MachineCommand::Proxy { device } => {
            let device = remote.find(&device).await?;
            remote.proxy(device).await.map(|()| Some(0))
        }
        MachineCommand::Shell { device } => {
            let device = remote.find(&device).await?;
            terminal::shell(&remote, device).await.map(Some)
        }
        MachineCommand::Exec {
            device,
            timeout,
            cwd,
            command,
        } => {
            let device = remote.find(&device).await?;
            let args = json!({"command":command.join(" "),"cwd":cwd,"timeout":timeout});
            if as_json {
                let result = remote.capture(device, args).await?;
                println!("{result}");
                return Ok(Some(result["exit"].as_i64().unwrap_or(1) as i32));
            }
            let forward = !io::stdin().is_terminal();
            let outcome = remote.exec(device, args, forward, relay).await?;
            if outcome.timed_out {
                eprintln!("超过 {timeout} 秒，命令已停掉");
            }
            Ok(Some(outcome.code()))
        }
    }
}

fn relay(channel: u8, data: &[u8]) -> Result<()> {
    if channel == 1 {
        let mut out = io::stdout().lock();
        out.write_all(data)?;
        out.flush()?;
    } else {
        io::stderr().write_all(data)?;
    }
    Ok(())
}

fn show_devices(v: &Value) -> String {
    let mut out: String = items(v)
        .map(|d| {
            let state = match (d["online"] == true, d["remote"] == true) {
                (true, true) => "在线",
                (true, false) => "在线，开关关着",
                (false, _) => "离线",
            };
            let seen = match d["seen"].as_i64().unwrap_or_default() {
                0 => "从未上线".into(),
                at => format!("最近心跳 {}", clock(at)),
            };
            format!(
                "{}　{}　{}{}　{state}　{seen}　{}\n",
                d["id"],
                word(&d["label"]),
                word(&d["member"]),
                if d["mine"] == true { "（我）" } else { "" },
                word(&d["place"]),
            )
        })
        .collect();
    if out.is_empty() {
        out += "还没有登记过机器";
    }
    out
}

fn show_processes(v: &Value) -> String {
    let mut out = format!("共 {} 个进程，最忙的是：\n", v["count"]);
    for p in items(&v["items"]) {
        out += &format!(
            "{:>8}  {:>5}%  {:>9}  {}\n",
            p["pid"].as_u64().unwrap_or_default(),
            p["cpu"],
            size(p["mem"].as_u64().unwrap_or_default()),
            word(&p["name"]),
        );
    }
    out
}
