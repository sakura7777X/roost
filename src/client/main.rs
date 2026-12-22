//! `roost`: what a member's computer runs.
use std::{io::IsTerminal, path::PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use shared::{
    cli::{self, DeskCommand},
    creds::Desk,
    enroll, home_dir,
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
    },
    #[command(flatten)]
    Desk(DeskCommand),
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let home = home_dir(args.home)?;
    match args.command {
        Command::Enroll { server, label } => {
            let label = match label.or_else(|| sysinfo::System::host_name().ok()) {
                Some(label) => label,
                None => anyhow::bail!("请用 --label 给这台电脑起个名字"),
            };
            let done = enroll::enroll(&home, &server, &label, &invitation()?).await?;
            cli::print(&done, args.json, |v| {
                format!("登记好了：{}，设备号 {}", v["label"], v["device"])
            });
        }
        Command::Desk(command) => cli::desk(&Desk::member(home)?, command, args.json).await?,
    }
    Ok(())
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
