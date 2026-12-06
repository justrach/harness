<p align="center"><img src="docs/brand/harness-icon.png" alt="CodeGraff 应用图标" width="112"></p>

<h1 align="center">CodeGraff</h1>
<p align="center">by Standard Harness</p>

在你自己的机器上管理编码 agent 的原生桌面界面：Claude Code、Codex、Cursor、Devin、Grok、Hermes、graff、Pi、OpenCode、Antigravity。默认纯本地，需要时再打开多设备同步。

*[English](README.md) · 简体中文 · [Deutsch](README.de.md) · [Español](README.es.md) · [हिन्दी](README.hindi.md) · [ไทย](README.thai.md) · [Bahasa Indonesia](README.indo.md) · [Bahasa Melayu](README.malay.md)*

产品名是 **CodeGraff**（bundle id 仍是 `harness.codegraff.app`），命令行程序是 `harness`。同一个程序既能打开图形界面，也能作为无界面引擎运行。

## 看看 CodeGraff

| 选择编码 Agent | 使用 graff 工作 |
| :---: | :---: |
| <img src="docs/media/readme/codegraff-agents-dark.png" alt="CodeGraff Dark 主题下当前的 CodeGraff Agent 设置" width="520"> | <img src="docs/media/readme/codegraff-chat-dark.png" alt="CodeGraff Dark 主题下的 graff 示例会话" width="520"> |

CodeGraff 应用内置 [graff](https://github.com/justrach/codegraff) 适配器。下方标志和插画来自 graff 项目；来源和许可见[第三方声明](THIRD_PARTY_NOTICES.md)。

<p align="center"><img src="docs/brand/codegraff-emblem.png" alt="CodeGraff 标志" width="92"> <img src="docs/brand/codegraff-workshop.png" alt="CodeGraff 工作室插画" width="188"></p>

新安装默认使用 **CodeGraff** 主题（Warm Graphite：浅色是奶油+琥珀，深色是近黑+金）。设置 → 外观里仍有 CodeGraff、VS Code 目录，以及 VS Code 主题导入。

## 从源码运行

需要 `rust-toolchain.toml` 里的 Rust 工具链（当前是 1.97.1）。

### macOS

```bash
./scripts/run-macos-dev.sh
```

脚本会编译 `harness`，放到 `target/macos-dev/Harness.app`，再通过 Launch Services 打开，这样 TCC 记在应用上而不是终端上。开发数据在 `target/macos-dev/data`（可用 `HARNESS_DEV_DATA_DIR` 覆盖）；IPC 默认端口 `49777`。重建前先退出应用。

离线看效果、带种子会话：

```bash
./scripts/dev-demo.sh
```

### Linux

```bash
cargo build -p harness
./target/debug/harness
```

发行版式的本地安装仍然走守护进程：

```bash
harness status
harness daemon start|stop|restart|status
harness update
```

侧边栏浏览器需要 [Linux browser runtime](docs/reference/linux-browser.md)。

### Windows

解压便携 ZIP，运行 `harness.exe`，把 `harness-update.json` 放在旁边才能应用内更新。源码构建见 [Windows development](docs/reference/windows-development.md)。

```powershell
cargo run --locked -p harness
```

## 它怎么跑

每台设备跑一个小引擎，会话就存在这台设备上。新安装默认纯本地，不用账号，也不用联网。

- **带界面**（`harness`）：打开 GUI。如果守护进程已经在听 IPC 端口，就连上去；否则在进程内跑引擎，并在同一端口上给其他视口提供服务。
- **无界面**（`harness headless`）：只有引擎。VPS 可以在你合上笔记本之后继续跑 agent。
- **Agent** 从 `PATH` 发现（再加上文档里的 `*_EXECUTABLE` 覆盖）。设置 → Agents 会写明。新的 harness 是一个适配器，不是去 fork 这份 GUI。

详见 [ARCHITECTURE.md](ARCHITECTURE.md) 和 [docs/theme-system.md](docs/theme-system.md)。

## 可选：多设备同步

只有想打开账号下的同步工作区时才需要登录。登录会换掉引擎*下次*启动时用的 profile，所以改之前先停掉守护进程：

```bash
harness daemon stop
harness login
harness daemon start
```

之后可以在一台同步过的设备上起 agent，换另一台接着看、接着操作。

登录同一同步账号的设备彼此信任远程工作区访问。一台设备控制另一台设备上的工作区时，可以列出、读取和写入文件；打开 `Show ignored files` 也会让 `.env` 这类被 gitignore 的文件远程可见。`.git` 始终排除。只登录你信任能看到工作区全部内容的设备。

登录不会上传、搬走或导入已有的本地会话。它们留在本地 profile 下，切回纯本地模式时会回来：

```bash
harness daemon stop
harness logout
harness daemon start
```

如果有引擎正占着数据目录，`harness login` 和 `harness logout` 会拒绝改凭据。桌面应用同样遵守这条边界：profile 要等下次重启才切换。

macOS 上用桌面发行包，或者从源码构建 `harness` 再运行 `harness daemon install` 装 launchd 服务。

## 许可

CodeGraff 使用[修改版 GNU Affero General Public License 第 3 版](LICENSE)（AGPL-3.0 加附加条款），结构与 graff 的许可一致。通过网络使用会触发第 13 条。Standard Harness Pte. Ltd.、Rach Pradhan（justrach）和 Yu Xi Lim（yxlyx）保留就其拥有的原创 Harness 贡献提供专有版或托管版的权利。接收方的 AGPL 许可长期有效，除非其自身违约。不受 copyleft 约束的商业许可，只有在三方共同书面同意时才存在，并且可以撤销。已有代码和第三方材料仍保留各自的版权与许可声明，详见[第三方声明](THIRD_PARTY_NOTICES.md)。

**公司需要商业许可。** v0.2.108 之后的每个版本都增加一项条款。你的组织（连同控制它的、受它控制的，或与它处于共同控制下的组织一并计算）只要满足以下**任意一项**，任何形式使用 CodeGraff（包括在自己的机器、云、CI 和网络上）都需要商业许可：

- 累计从投资方或贷款方融资超过 **50 万美元**；
- 净资产或最近一次估值超过 **50 万美元**；
- 最近一个财年或任意连续 12 个月的毛收入超过 **10 万美元**。

越过任一门槛的公司须在 5 个工作日内与我们联系。个人无论收入多少，始终按 AGPL 使用 CodeGraff；不满足任何一项的组织也一样。v0.2.108 及更早版本仍适用其发布时附带的许可。不确定时，请视为需要许可，并联系 [rach@standardharness.com](mailto:rach@standardharness.com)。
