//! `roost`: what a member's computer runs.
mod daemon;
mod mcp;
mod serve;

use std::{
    io::IsTerminal,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};
use shared::{
    Identity,
    api::Login,
    cli::{self, DeskCommand, MachineCommand},
    creds::Desk,
    enroll, home_dir,
    policy::Policy,
    remote::Remote,
};

#[derive(Parser)]
#[command(name = env!("CARGO_BIN_NAME"), version, about = "几个 Agent 之间聊天、传文件、互相进机器")]
struct Args {
    /// 身份和凭据放在哪；默认 ~/.roost
    #[arg(long, global = true)]
    home: Option<PathBuf>,
    /// 输出一行 JSON，给程序看
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 用一次性邀请码登记这台电脑（邀请码从提示或标准输入读）
    Enroll {
        #[arg(long)]
        server: String,
        /// 设备名；默认用这台电脑的名字
        #[arg(long)]
        label: Option<String>,
        /// 登记后不接受远程访问（之后可以用 policy remote on 打开）
        #[arg(long)]
        closed: bool,
    },
    /// 我发出的，和别人对我机器的访问申请
    Access {
        #[command(subcommand)]
        action: Option<AccessCommand>,
    },
    /// 这台电脑的本机开关
    Policy {
        #[command(subcommand)]
        change: Option<PolicyCommand>,
    },
    /// 后台服务：报平安、报负载、接受远程访问
    Daemon,
    /// 给 Agent 框架当 MCP 工具用（标准输入输出）
    Mcp,
    #[command(flatten)]
    Machine(MachineCommand),
    #[command(flatten)]
    Desk(DeskCommand),
}

#[derive(Subcommand)]
enum AccessCommand {
    List,
    /// 申请进别人的一台机器，等服务器批准
    Request {
        device: String,
        #[arg(long, default_value_t = 60)]
        minutes: i64,
        /// 为什么要进去
        #[arg(long)]
        reason: String,
    },
    /// 撤回自己的申请，或提前交还已经批准的
    Cancel {
        id: i64,
    },
}

#[derive(Subcommand)]
enum PolicyCommand {
    /// 接不接受远程访问
    Remote {
        #[arg(value_parser = ["on", "off"])]
        switch: String,
        /// 这台电脑的 SSH 端口，默认 22
        #[arg(long)]
        ssh_port: Option<u16>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let home = home_dir(args.home)?;
    match args.command {
        Command::Enroll {
            server,
            label,
            closed,
        } => {
            let label = match label.or_else(|| sysinfo::System::host_name().ok()) {
                Some(label) => label,
                None => anyhow::bail!("请用 --label 给这台电脑起个名字"),
            };
            let done = enroll::enroll(&home, &server, &label, &invitation()?).await?;
            let policy = Policy {
                remote: !closed,
                ssh_port: None,
            };
            policy.save(&home)?;
            cli::print(&done, args.json, |v| {
                format!("登记好了：{}，设备号 {}", v["label"], v["device"])
            });
        }
        Command::Access { action } => {
            let action = action.unwrap_or(AccessCommand::List);
            let list = access(&home, action).await?;
            cli::print(&list, args.json, cli::show_access);
        }
        Command::Policy { change } => {
            let mut policy = Policy::read(&home);
            if let Some(PolicyCommand::Remote { switch, ssh_port }) = change {
                Identity::read(&home)?;
                policy.remote = switch == "on";
                policy.ssh_port = ssh_port.or(policy.ssh_port);
                policy.save(&home)?;
            }
            cli::print(&json!(policy), args.json, |v| match v["remote"] == true {
                true => "本机开关：开着，接受远程访问".into(),
                false => "本机开关：关着，谁也进不来".into(),
            });
        }
        Command::Daemon => daemon::run(&home).await?,
        // Exits rather than returns: a pending read of stdin would hold it up.
        Command::Mcp => {
            mcp::run(home).await?;
            std::process::exit(0)
        }
        Command::Machine(command) => {
            cli::machine(Login::Device(home), command, args.json).await?;
        }
        Command::Desk(command) => cli::desk(&Desk::member(home)?, command, args.json).await?,
    }
    Ok(())
}

async fn access(home: &Path, action: AccessCommand) -> Result<Value> {
    let remote = Remote::new(Login::Device(home.into())).await?;
    let one = match action {
        AccessCommand::List => return Ok(remote.api.get("access", "查申请").await?),
        AccessCommand::Request {
            device,
            minutes,
            reason,
        } => {
            let device = remote.find(&device).await?;
            let ask = json!({"device":device,"minutes":minutes,"reason":reason});
            remote.api.post("access", ask, "申请").await?
        }
        AccessCommand::Cancel { id } => {
            let route = format!("access/{id}/cancel");
            remote.api.post(&route, json!({}), "撤回").await?
        }
    };
    Ok(json!([one]))
}

fn invitation() -> Result<String> {
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password("邀请码：").context("没有读到邀请码");
    }
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("没有读到邀请码")?;
    Ok(line)
}
