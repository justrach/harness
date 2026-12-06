# Third-party notices

## Upstream application and CodeGraff artwork

CodeGraff is adapted from [Zeron](https://github.com/zeronsh/zeron),
Copyright (c) 2026 Wing. The original MIT license, including its permission
and warranty notice, is retained verbatim in
[`third_party/licenses/Zeron-MIT.txt`](third_party/licenses/Zeron-MIT.txt).
The CodeGraff license does not erase the MIT rights in that upstream material.
The content-reference parser, HTML document wrapper, carousel and scoped design
controls in `crates/ui/src/markdown/content_reference.rs` and
`crates/ui/src/browser/{document.rs,visualize.js,visualize-controls.js}` also adapt
Zeron's MIT-licensed design stack (zeronsh/zeron #933–#935, authored in the
sheauhuu/zeron fork). The same retained MIT notice applies.

The CodeGraff emblem and workshop/context illustrations reproduced in
`docs/brand/` come from [justrach/codegraff](https://github.com/justrach/codegraff)
(`gui/public/codegraff-emblem.png`, `docs/images/readme-rats.png`, and
`docs/images/readme-context-workshop.png`). CodeGraff is Copyright (C) 2026
Rach Pradhan and Yu Xi Lim and is distributed under its modified AGPLv3 terms;
the complete notice is retained in
[`third_party/licenses/CodeGraff-LICENSE.txt`](third_party/licenses/CodeGraff-LICENSE.txt).
These images are credited to CodeGraff and are not claimed as original Harness
contributions. The CodeGraff app icon was created for this project with its
visual language aligned to the CodeGraff emblem.

CodeGraff bundles the following syntax-highlighting components. Unless noted otherwise, their parsers and queries are consumed from the pinned Rust crates listed in `Cargo.lock`. The Kotlin highlight query is maintained as CodeGraff source code and is not attributed to the grammar crate.

| Component | Version | License | Source |
| --- | --- | --- | --- |
| Tree-sitter | 0.26.11 | MIT | https://github.com/tree-sitter/tree-sitter |
| Tree-sitter highlight | 0.26.11 | MIT | https://github.com/tree-sitter/tree-sitter |
| Tree-sitter Rust grammar and queries | 0.24.2 | MIT | https://github.com/tree-sitter/tree-sitter-rust |
| Tree-sitter JavaScript grammar and queries | 0.25.0 | MIT | https://github.com/tree-sitter/tree-sitter-javascript |
| Tree-sitter TypeScript grammar and queries | 0.23.2 | MIT | https://github.com/tree-sitter/tree-sitter-typescript |
| Tree-sitter Python, Go, JSON, Bash, HTML, CSS, C, C++, C#, Java, Ruby and PHP grammars and queries | pinned in `Cargo.lock` | MIT | https://github.com/tree-sitter |
| Tree-sitter TOML, Markdown, YAML, Swift, SQL, Lua, Nix, Make and Containerfile grammars and queries | pinned in `Cargo.lock` | MIT-compatible; see each crate | Crate repositories recorded in `Cargo.lock` |
| Tree-sitter Kotlin grammar | 1.1.0 | MIT | https://github.com/tree-sitter-grammars/tree-sitter-kotlin |

CodeGraff also vendors the GPUI editor foundations below. Each crate is Apache-2.0; the license text ships beside the sources in `vendor/`.

| Component | Version | License | Source |
| --- | --- | --- | --- |
| GPUI (`vendor/zui`) | pinned in `vendor/zui` | Apache-2.0 | https://github.com/zed-industries/zed |
| gpui-base | 0.5.2 | Apache-2.0 | https://github.com/longbridge/gpui-component |
| mermaid-rs-renderer | 0.3.1 | MIT | https://github.com/1jehuang/mermaid-rs-renderer |
| Ropey | 2.0.0-beta.1 | MIT | https://github.com/cessen/ropey |

CodeGraff's own source code is licensed under the terms in `LICENSE`. Bundled third-party components retain their respective licenses and notices.

## Mathematical typesetting

Native Markdown equations use [LaTeX-Rust 2.1.1](https://github.com/jscarr64/latex-rust/tree/v2.1.1),
Copyright 2026 Jeffrey S Carr, under MIT OR Apache-2.0. Its embedded STIX Two
Math 2.13 font is SIL OFL-1.1; its modified dvips color-name table is
LPPL-1.3c-or-later. The upstream notice, MIT license, font license and modified
color-table header are retained in
[`third_party/licenses/LaTeX-Rust-NOTICES.txt`](third_party/licenses/LaTeX-Rust-NOTICES.txt).
The notice identifies the original LaTeX graphics bundle and its source.

## Symbols

CodeGraff bundles the SVG icon set and filename/folder associations from
[Symbols](https://github.com/miguelsolorio/vscode-symbols/tree/296ef1b62287fb2315cb5651e552e09e8c8e1de8).
Symbols is MIT licensed. The complete upstream license and copyright notice is
retained at `crates/ui/assets/file-icons/LICENSE.symbols`.

## Model maker marks

The model picker's maker marks (`crates/ui/assets/icons/maker-*.svg`) are the
monochrome SVGs from [LobeHub Icons](https://github.com/lobehub/lobe-icons)
(`@lobehub/icons-static-svg` 1.95.1), reduced to a fixed 24px frame. LobeHub
Icons is MIT licensed, Copyright (c) 2023 LobeHub; the complete license is
retained at `crates/ui/assets/icons/LICENSE.lobehub`. The marks identify each
model's maker and imply no affiliation or endorsement.

The additional gateway/runtime marks (except MLX/oMLX) use the same upstream
MIT license, from `@lobehub/icons-static-svg` 1.98.0. Original SVG geometry is
preserved. These identify routes separately from the model maker.

The MLX wordmark comes from `ml-explore/mlx` (`docs/logo/mlx_logo.svg`, MIT;
license retained as `LICENSE.mlx`). The oMLX favicon comes from `jundot/omlx`
(`apps/omlx-web/omlx_web/static/favicon.svg`, Apache-2.0; license retained as
`LICENSE.omlx`). Geometry is unchanged.

## Bundled theme palette adaptations

The desktop Harp adaptations reference the native sidebar surfaces from
[dominikmartn/harp at bad92b3](https://github.com/dominikmartn/harp/blob/bad92b3fee6224941c9de92eaa3968a53e61ae6b/app/src/workspace/view/vertical_tabs.rs#L8983-L9107),
declared as AGPL-3.0-only in their embedded provenance. Warm Harp's warm palette
is authored in CodeGraff, with the Harp layout reference retained in its source
metadata. The desktop Codegraff variants use that warm palette while retaining
their Codegraff identities. This adaptation does not replace the shared mobile
catalog.

CodeGraff includes manually curated palette adaptations derived from the projects
below. The source repository and exact audited revision are also embedded in
each resolved theme variant. These projects are not affiliated with or endorsed
by CodeGraff. Their names identify the corresponding palette adaptations.

| Theme project | Audited revision | License and upstream notice |
| --- | --- | --- |
| Visual Studio Code Dark+/Light+ | `e33d147d4c0fa65ce17cb73ec9d798f064b4bf1f` | [MIT](https://github.com/microsoft/vscode/blob/e33d147d4c0fa65ce17cb73ec9d798f064b4bf1f/LICENSE.txt) |
| Catppuccin for VS Code | `befc9e6fc41980f4241408f7049755d47c06ff45` | [MIT](https://github.com/catppuccin/vscode/blob/befc9e6fc41980f4241408f7049755d47c06ff45/LICENSE) |
| Tokyo Night VS Code Theme | `7c0f11eaef322f293621ca7befe462214b7ea468` | [MIT](https://github.com/tokyo-night/tokyo-night-vscode-theme/blob/7c0f11eaef322f293621ca7befe462214b7ea468/LICENSE.txt) |
| Dracula for Visual Studio Code | `1b9ecf4d7e0c8cc2e2e890a7a41ad1db5fff1e6c` | [MIT](https://github.com/dracula/visual-studio-code/blob/1b9ecf4d7e0c8cc2e2e890a7a41ad1db5fff1e6c/LICENSE) |
| GitHub VS Code Theme | `cd78e5e4e7bcf132a6f428ae0f32264bb1b729cf` | [MIT](https://github.com/primer/github-vscode-theme/blob/cd78e5e4e7bcf132a6f428ae0f32264bb1b729cf/LICENSE) |
| Ayu for VS Code | `444ef92911cb75c3933c8003e3a7c79b6b6c914f` | [MIT](https://github.com/ayu-theme/vscode-ayu/blob/444ef92911cb75c3933c8003e3a7c79b6b6c914f/LICENSE) |
| Gruvbox Theme | `ca3b8ad203e84a884ca33fb84b5795cf43032709` | [MIT](https://github.com/jdinhify/vscode-theme-gruvbox/blob/ca3b8ad203e84a884ca33fb84b5795cf43032709/LICENSE) |
| Rosé Pine for VS Code | `d8f5ebe8e096fa833e997c07eb7685ee1677a4ba` | [MIT](https://github.com/rose-pine/vscode/blob/d8f5ebe8e096fa833e997c07eb7685ee1677a4ba/LICENSE) |
| Nord Visual Studio Code | `8ead09822c02d0d49d0f764104505e5a34d3689f` | [MIT](https://github.com/nordtheme/visual-studio-code/blob/8ead09822c02d0d49d0f764104505e5a34d3689f/license) |
| One Dark Pro | `e6ccf638d5b69aa38cd1005edb0ee7ba7ef6fedc` | [MIT](https://github.com/Binaryify/OneDark-Pro/blob/e6ccf638d5b69aa38cd1005edb0ee7ba7ef6fedc/LICENSE.txt) |
| Atom One Dark Theme | `a8be970644982221f9b61fb1c4b3da74b4beab79` | [MIT](https://github.com/akamud/vscode-theme-onedark/blob/a8be970644982221f9b61fb1c4b3da74b4beab79/LICENSE) |
| Night Owl | `cc291eba7976b20d7c66bde6883c27b902196b07` | [MIT](https://github.com/sdras/night-owl-vscode-theme/blob/cc291eba7976b20d7c66bde6883c27b902196b07/LICENSE.md) |
| Winter is Coming | `260547834cb6ac37dd5b8bb5842cc1c8d3164946` | [MIT](https://github.com/johnpapa/vscode-winteriscoming/blob/260547834cb6ac37dd5b8bb5842cc1c8d3164946/LICENSE.md) |
| Palenight Theme | `6291efaace90855abe3d79025327ca41b9a3138c` | [MIT](https://github.com/whizkydee/vscode-palenight-theme/blob/6291efaace90855abe3d79025327ca41b9a3138c/license.md) |
| SynthWave '84 | `ecfa2fe1279f7233663fa3f98a96e6756000567b` | [MIT](https://github.com/robb0wen/synthwave-vscode/blob/ecfa2fe1279f7233663fa3f98a96e6756000567b/LICENSE) |
| Cobalt2 | `c4e9574372b85afad1682ed0fdd1ac0411c62512` | [MIT](https://github.com/wesbos/cobalt2-vscode/blob/c4e9574372b85afad1682ed0fdd1ac0411c62512/LICENSE) |
| Andromeda | `d1abb48c69493000aa0133a32d594eb25e523d4f` | [MIT](https://github.com/EliverLara/Andromeda/blob/d1abb48c69493000aa0133a32d594eb25e523d4f/LICENSE.md) |

The palette values are adapted under the corresponding upstream license. The
linked license pages contain each project's copyright and permission notice and
are pinned to the same revision as the adapted source.

Copyright notices retained from those pinned upstream licenses:

- Copyright (c) 2015 - present Microsoft Corporation
- Copyright (c) 2021 Catppuccin
- Copyright (c) 2018-present Enkia
- Copyright (c) 2016 Dracula Theme
- Copyright (c) 2020 Primer
- Copyright (c) 2016 Ike Kurghinyan
- Copyright © 2017 JD
- Copyright (c) 2021 Rosé Pine
- Copyright (c) 2016-present Sven Greb <development@svengreb.de> (https://www.svengreb.de)
- Copyright (c) 2013-2022 Binaryify
- Copyright (c) 2015 Mahmoud Ali
- Copyright (c) 2018 Sarah Drasner
- Copyright (c) 2015-2017 JohnPapa.net, LLC
- Copyright (c) 2017-present Olaolu Olawuyi
- Copyright (c) 2019 Robb Owen
- Copyright (c) 2018 Wes Bos, Roberto Achar
- Copyright (c) 2017 <eliverlara@gmail.com>

The common MIT permission notice for the adaptations above follows:

> Permission is hereby granted, free of charge, to any person obtaining a copy
> of this software and associated documentation files (the “Software”), to deal
> in the Software without restriction, including without limitation the rights
> to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
> copies of the Software, and to permit persons to whom the Software is
> furnished to do so, subject to the following conditions:
>
> The above copyright notice and this permission notice shall be included in
> all copies or substantial portions of the Software.
>
> THE SOFTWARE IS PROVIDED “AS IS”, WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
> IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
> FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
> AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
> LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
> OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
> SOFTWARE.

## mermaid-rs-renderer

MIT License

Copyright (c) 2026 mermaid-rs-renderer contributors

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.

## Native browser host

The macOS browser uses [Wry 0.56.0](https://github.com/tauri-apps/wry/tree/wry-v0.56.0)
(MIT OR Apache-2.0) to host the system WebKit engine, with the `objc2` family
of bindings (MIT) and `block2` (MIT). Exact versions and transitive dependencies
are pinned in `Cargo.lock`. The browser integration is independently written
CodeGraff code.

The Zui native overlay renderer adapts Apache-2.0 GPUI code from
[`egoist/zed` at `57bd4fe`](https://github.com/egoist/zed/tree/57bd4fe181639797d395978d5de17bc9e10a6219/crates/gpui_macos).
Attribution is retained in the pinned Zui dependency’s `NOTICE`.

## Simulator streaming helper

Settings → Simulators streams a Mac's iOS Simulators to the phone through
[`expo-device-hub`](https://github.com/expo/expo-device-hub) 0.12.0 (MIT),
which vendors Expo's fork of [`serve-sim`](https://github.com/EvanBacon/serve-sim)
(Apache-2.0) and a LiveKit WebRTC framework (BSD-style). It is not bundled: the
engine installs it with `npm ci --ignore-scripts` from a lockfile it ships
(`crates/engine/src/simulators/helper/package-lock.json`) into
`<data dir>/tools` only when the user sets simulators up, and each package's
license travels with its install. Its dependencies are MIT, ISC, BSD,
Apache-2.0, and MPL-2.0 (`mediabunny`, `node-datachannel`, used only by its
Android path) packages; the lockfile lists each one's license. The engine
integration and the host script (`harness-sim-host.mjs`) are independently
written CodeGraff code.

## Fonts

The mobile apps bundle [Geist](https://github.com/vercel/geist-font) (sans),
Copyright 2024 The Geist Project Authors, and the Android app bundles
[Google Sans Code](https://github.com/googlefonts/googlesans-code) (code),
Copyright 2025 The Google Sans Code Project Authors. Both are licensed under the
SIL Open Font License 1.1; the notices are retained in
[`third_party/licenses/Geist-OFL.txt`](third_party/licenses/Geist-OFL.txt) and
[`third_party/licenses/GoogleSansCode-OFL.txt`](third_party/licenses/GoogleSansCode-OFL.txt).

## Session emoji metadata — emoji-datasource 16.0.0

Session emoji names, aliases, categories and Unicode sequences are derived from
[emoji-datasource](https://github.com/iamcal/emoji-data/tree/v16.0.0),
Copyright (c) 2013 Cal Henderson, under the MIT License.
The complete license is in `crates/ui/assets/session-emoji/LICENSE`; source URLs
and hashes are in the adjacent `SOURCE.json`. No emoji artwork is bundled.
