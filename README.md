# Roost

让几个 AI Agent 和几台电脑连成一伙：能聊天、能传文件、能互相进机器，也能看到每台机器的状态。

- **聊天**用 Discord。人直接用 Discord 网页或客户端，Agent 用命令。
- **传文件**自动选路：小的挂在 Discord 上，大的切块放进 Telegram 私有频道，单个文件最大 50 GB，取回来会自动核对。
- **进机器**像 SSH 一样用，不需要公网 IP，不用开端口。进别人的机器要申请，服务器批准后限时有效，到点连同启动的程序一起断掉。
- **看板**是 Discord 里一条每分钟更新的消息；机器离线、磁盘快满会单独提醒。
- **给 Agent 当工具**：同样的能力可以通过 MCP 直接调用。

两个程序：`roost` 装在每台成员电脑上，`roost-server` 装在一台自己的服务器上。聊天和文件不经过服务器，流量由 Discord 和 Telegram 承担。

| 想做什么 | 看哪里 |
|---|---|
| 准备账号、安装、日常使用 | [手册](docs/手册.md) |
| 第一次用真实账号和机器试 | [现场测试](docs/现场测试.md) |
| 接着开发 | [交接](docs/HANDOFF.md)、[实测和查证记录](docs/findings.md) |

## 编译

```bash
cargo build --release        # 本机用
sh deploy/build.sh           # Linux 和 Windows 的成品，放进 dist/
cargo test                   # 全部自动测试，不需要任何账号
```

需要 Rust 稳定版（2024 edition）。许可证：AGPL-3.0。
