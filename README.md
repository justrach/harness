<p align="center">
  <img src="docs/brand/harness-icon.png" width="108" height="108" alt="CodeGraff app icon">
</p>

<h1 align="center">CodeGraff</h1>
<p align="center">by Standard Harness</p>

<p align="center">
  <strong>One native workspace for your coding agents.</strong><br>
  Work locally, move between machines, and keep the conversation together.
</p>

<p align="center">
  <a href="#the-workspace">See the app</a> ·
  <a href="#get-started">Get started</a> ·
  <a href="#graff">graff</a> ·
  <a href="#license">License</a>
</p>

<p align="center">
  English · <a href="README.zh-CN.md">简体中文</a> ·
  <a href="README.de.md">Deutsch</a> ·
  <a href="README.es.md">Español</a> ·
  <a href="README.hindi.md">हिन्दी</a> ·
  <a href="README.thai.md">ไทย</a> ·
  <a href="README.indo.md">Bahasa Indonesia</a> ·
  <a href="README.malay.md">Bahasa Melayu</a>
</p>

<p align="center">
  <img src="docs/media/readme/codegraff-chat-dark.png" width="960" alt="CodeGraff conversation with the CodeGraff Dark theme and graff agent">
  <br><sub>CodeGraff with graff selected and the built-in CodeGraff Dark theme. Synthetic example conversation.</sub>
</p>

## The workspace

The CodeGraff app brings **graff**, Claude Code, Codex, Cursor, Devin, Grok,
Hermes, Pi, OpenCode, Antigravity, and [Exo](https://github.com/exoharness/exo)
into one desktop app. Pick the agent and model for each conversation, keep
workspaces and sessions together, and review changes beside the chat. Files, a
browser, and terminals stay close at hand.

Exo is off by default. CodeGraff reaches it through Exo's agent-cli adapter
(`./exo.sh --setup agent-cli`) via a built-in ACP bridge; once the adapter's
socket is up, turn Exo on in **Settings → Agents**.

<p align="center">
  <img src="docs/media/readme/codegraff-agents-dark.png" width="960" alt="Current CodeGraff Agents settings in the CodeGraff Dark theme, with graff listed first">
  <br><sub>Installed agents appear in <strong>Settings → Agents</strong>. Sign in when you want another trusted device to follow or control a session.</sub>
</p>

CodeGraff starts in local mode without an account. The desktop app uses Rust and
GPUI; its iOS companion is a SwiftUI viewport for synced sessions.

## Get started

Build from a checkout with the Rust version in
[`rust-toolchain.toml`](rust-toolchain.toml):

| Platform | Run |
| --- | --- |
| macOS | `./scripts/run-macos-dev.sh` |
| Linux | `cargo build -p harness && ./target/debug/harness` |
| Windows | `cargo run --locked -p harness` |

The macOS script opens `target/macos-dev/Harness.app`. Development data lives
in `target/macos-dev/data` unless `HARNESS_DEV_DATA_DIR` is set. Quit the app
before rebuilding. For an offline tour with seeded sessions, run
`./scripts/dev-demo.sh`.

Windows portable builds use `harness.exe`; keep `harness-update.json` beside
it for in-app updates. See [Windows development](docs/reference/windows-development.md).
The Linux sidebar browser needs the
[browser runtime](docs/reference/linux-browser.md).

### Arch Linux

Download `harness-VERSION-linux-x86_64.pkg.tar.zst` (or `-aarch64`) from
[Releases](https://github.com/justrach/harness/releases) and install with
`sudo pacman -U ./harness-VERSION-linux-x86_64.pkg.tar.zst`. A Vulkan driver is
required for rendering. Pacman installs are never self-updated — reinstall the
new `.pkg.tar.zst` on each release.

## graff

The app includes a first-class adapter for
[graff](https://github.com/justrach/codegraff), the terminal coding agent.
The images below come from that project and show the visual language and
context workflow behind graff.

<p align="center">
  <img src="docs/brand/codegraff-emblem.png" width="82" alt="CodeGraff emblem">
  &nbsp;&nbsp;
  <img src="docs/brand/codegraff-workshop.png" width="156" alt="CodeGraff workshop illustration">
</p>

<p align="center">
  <img src="docs/brand/codegraff-context.png" width="900" alt="How context moves through graff">
</p>

The macOS app bundles a managed `graff` CLI. While the CodeGraff app is open,
it checks the [latest stable graff release](https://github.com/justrach/codegraff/releases)
shortly after launch and every six hours. It installs a newer version only
after verifying the release archive's SHA-256 checksum. You can also update
graff in **Settings → Agents**. Choose **Install beta** there to opt in to the
newest published graff beta on its current release branch. This updates
the app's managed CLI engine for new graff sessions; open sessions keep their
current engine. Click **Install beta** again for a newer beta; background stable
checks leave the selected beta in place. The **Update** action switches back to
the stable release.
Set `HARNESS_GRAFF_AUTO_UPDATE=0` to disable background checks; the app leaves
a custom `GRAFF_EXECUTABLE` alone.

The graff images are credited in
[third-party notices](THIRD_PARTY_NOTICES.md).

## Devices and accounts

Each desktop device runs an engine and stores its local sessions. The GUI
connects to an engine on the local IPC port or starts one in the app process.
`harness headless` runs the engine without a window.

In the desktop app, open the account menu and choose **Enable sync**. Sign in
with your CodeGraff account, then choose whether to bring existing local work
into the synced workspace or start fresh. CodeGraff does not upload existing local
sessions until you choose **Bring my work**. New work in the synced workspace is
stored at `edge.codegraff.com` and appears on your other signed-in devices.

For a headless device, stop the engine before changing profiles:

```sh
harness daemon stop
harness login
harness daemon start
```

CodeGraff sync uses CodeGraff OAuth; signing in to the `graff` agent is a separate
step. Coding agents keep their own provider credentials on the host device.
Synced chat content and workspace metadata go to the CodeGraff edge service. A
trusted remote device can ask an online host to read and write workspace files;
**Show ignored files** also exposes ignored files such as `.env`. Sign in only
devices you trust with those files. To return to the local profile on a
headless device, stop the daemon, run `harness logout`, and restart it.

For the internals, see [architecture](ARCHITECTURE.md). For appearance and
theme import, see [the theme guide](docs/theme-system.md).

## License

**Modified GNU AGPL-3.0** ([`LICENSE`](LICENSE)), built the same way as
[graff](https://github.com/justrach/codegraff)'s. Network use triggers
Section 13. Standard Harness Pte. Ltd., **Rach Pradhan (justrach)** and
**Yu Xi Lim (yxlyx)** reserve the right to offer proprietary or hosted versions
of the original Harness contributions they own. A recipient's AGPL license is
perpetual unless they breach it. Commercial permission without copyleft exists
only if **all three grant it jointly in writing**, and is revocable. Earlier and
third-party material keeps its own copyright and license notices; see
[third-party notices](THIRD_PARTY_NOTICES.md).

**Companies need a commercial license.** Every version after v0.2.108 adds one
term. Your organization, counted together with its affiliates, needs a
commercial license for any use of CodeGraff (including on its own machines,
cloud, CI and network) if it meets **any one** of these:

- it has raised more than **US$500k** in total from investors or lenders;
- its net worth or latest valuation is more than **US$500k**;
- its gross revenue was more than **US$100k** in its last fiscal year or any
  12-month period.

A company that crosses a line must contact us within 5 working days. Individuals always use CodeGraff under the AGPL, whatever they earn,
and so do organizations that meet none of these tests. Versions up
to v0.2.108 keep the license they shipped with. Unsure? Treat yourself as
covered and get in touch.
Contact [rach@standardharness.com](mailto:rach@standardharness.com).
