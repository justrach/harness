# CodeGraff for iOS

A native SwiftUI viewport onto the CodeGraff sync mesh. The phone is a **peer
device**: it joins the same Loro CRDT rooms as every other device (workspace
doc + per-chat session docs over the edge's Durable Objects), renders the
mirrors, and drives remote engines through the durable command queue. No
engine runs on the phone.

## Build & run

Requires Xcode 26+ (iOS 26 SDK — Liquid Glass APIs).

```sh
cd apps/ios
xcodebuild -project Harness.xcodeproj -scheme Harness \
  -destination 'platform=iOS Simulator,name=iPhone 17 Pro' build
```

Or open `Harness.xcodeproj` in Xcode and run. Dependencies (SPM, resolved
automatically): [loro-swift 1.13.x](https://github.com/loro-dev/loro-swift)
(matches the engine's loro 1.13), [swift-markdown](https://github.com/swiftlang/swift-markdown)
(cmark-gfm: tables/strikethrough/tasklists — the same feature set as the
desktop's pulldown-cmark config).

The Xcode project and scheme stay Harness; the display name is CodeGraff.

### Walk through the app after a change

```sh
scripts/ios-walkthrough.sh --open
```

Installs the app fresh on a simulator, walks it the way a new install meets
it (Home, a session, Settings → Split view → Auto, typing and sending,
rotating) in the offline demo, and writes a
numbered screenshot per step plus notes on what got in the way to
`apps/ios/build/walkthrough/<time>/`. Notes don't fail the run; they are for
reading. `--args "-phoneSplit sideBySide"` adds launch arguments, and
`--device "iPhone 17"` picks another simulator. The walk itself is
`HarnessUITests/WalkthroughUITests`.

## TestFlight release

Run the **TestFlight** workflow from GitHub Actions on `main`. It compiles the
iOS app and tests, selects the next numeric build number from App Store
Connect, archives with automatic signing, uploads an internal-only TestFlight
build, and waits for Apple processing to report `VALID`. Select `external`
to upload an externally distributable build, add it to the external beta
group, and submit it for TestFlight review. Internal-only builds cannot later
be made external; upload a new build with the correct audience.

The workflow executes the mobile contract/parity and performance tests before
archiving, including the requirement for explicit performance-sharing consent.
The broader iOS job in `ui-tests.yml` is still disabled; passing this narrow
release check does not establish that every layout/UI test passes.

### Privacy and beta metadata

- Privacy policy: https://codegraff.com/privacy#harness
- Support: https://codegraff.com/support
- Feedback and privacy contact: rach@codegraff.com

The pages are static assets in `apps/landing/public`. Sign-in and Settings link
to them. `CodeGraff/PrivacyInfo.xcprivacy` is included by the project's synchronized
app folder and declares app-local UserDefaults (`CA92.1`) and elapsed-time
measurement (`35F9.1`). Check the built app contains the manifest after changing
project membership or packaging.

App Store privacy answers describe name/email, account and app-generated device
IDs, messages, photos, other user content, support requests, and interaction
metadata as linked to the user for app functionality. Optional performance
reports are unlinked analytics. None of these categories is used for advertising
tracking. Keep the manifest, public policy, and App Store Connect answers aligned
when changing collection or providers.

iOS performance sharing starts off under `share-performance-consent-v1` and is
enabled only by choosing the toggle in Settings → Diagnostics → Performance.
The older `share-performance` setting is not treated as consent. Reports contain
histograms, app/OS versions, hardware model, refresh rate, and a per-launch random
ID, and the statistics service retains them for 90 days. Android's existing
default remains represented separately in the shared parity fixtures.

Before submitting a build, check TestFlight's beta description, feedback email,
privacy URL, review contact, review notes, and build-specific What to Test. Live
review requires a working CodeGraff account and an online execution host with
an enabled agent. Offline launch-argument fixtures are not reviewer credentials.
Never put credentials in this repository. App Store Connect's final privacy
Publish action also includes an accuracy/compliance agreement; saved draft
answers and published responses are different states.

The app is **CodeGraff by Standard Harness** (App Store Connect app 6816844026) on
team `WWP9DLJ27P`. The workflow uses the `IOS_AC_API_KEY_P8`,
`IOS_AC_API_KEY_ID`, and `IOS_AC_API_ISSUER_ID` repository secrets: an App
Store Connect API key with the Admin role, which automatic signing needs to
create the distribution certificate and profiles. They are separate from the
Developer-role `AC_API_KEY_*` secrets the macOS release notarizes with.

### Connecting

- **CodeGraff**: the native sign-in button opens CodeGraff OAuth with PKCE.
  The `harness://callback` response is exchanged at the CodeGraff edge; the
  account receives a personal sync workspace and short-lived CodeGraff bearer.
- **Dev**: against an `AUTH_MODE=dev` edge (e.g. `wrangler dev`), enter a user
  id + org id; the bearer is `userId@orgId`.
- **Demo mode**: fully offline dataset with a scripted streaming reply —
  explore the UI with no infrastructure. Launch args for screenshot rigs:
  `-demo [-route chat:<id>|space:<id>] [-stream]`.

### Sessions without a project

Home's **+ → Session without a project…** opens the execution-device picker,
including when the account has no projects. Choose a desktop host (offline
hosts are allowed); the draft shows **No project** and the host name. Tap the
host above the composer to change it before sending. Catalogs and attachment
delivery use that host, and Git/ref/worktree controls are hidden.

Creation uses the same local registry outbox and durable session command
ledger as project sessions: `spaceId` is omitted, `deviceId` names the selected
host, `cwd` is `"~"`, and `roomGen` is `2`. Home's **All** list includes these
sessions, including ones synchronized from desktop. A project filter excludes
them. Active sessions pointing to a deleted/missing project remain hidden;
the archived shelf retains its existing behavior.

Regression coverage lives in `ProjectlessSessionTests` (registry persistence,
incoming desktop rows, destination selection, configuration and first command)
and `ProjectlessSessionUITests` (create/send/reopen, empty accounts, host changes,
project filters and the existing project flow). Run on an Xcode 26+ Mac:

```sh
cd apps/ios
xcodebuild -project Harness.xcodeproj -scheme Harness \
  -destination 'platform=iOS Simulator,name=iPhone 17 Pro' \
  -only-testing:HarnessTests/ProjectlessSessionTests \
  -only-testing:HarnessUITests/ProjectlessSessionUITests test
```

Demo fixtures accept `-no-projects` (empty spaces/chats), `-ios-only` (no
execution hosts), and `-sethomefilter <spaceId>` (an empty value selects All).

## Architecture

```
Sync/
  LoroProtocol.swift    loro-protocol 0.3 wire codec (byte-compatible port of
                        the crate's encoding.rs: magic/varBytes/type/payload)
  RoomClient.swift      room.rs port: join with oplog VV, snapshot backfill,
                        resubmit-from-server-VV, DocUpdate+Ack, fragments,
                        %EPH presence sub-room, ping/pong lease, backoff
  WorkspaceStore.swift  ws3/{org}/{user} mirror: devices/spaces/chats/sessions
                        rows, presence heartbeats, viewer-side writes
                        (createChat, archive, lastSeenAt, own device row)
  SessionStore.swift    session doc mirror: entries/parts (continuations
                        joined), command ledger appends (rule 1), host nudge
Markdown/
  MarkdownModel.swift   block model + incremental tail re-parser (re-parse
                        from the 2nd-to-last top-level block; link-defs force
                        full parses) — parser.rs port
  Highlight.swift       line tokenizer with carry state, paint-only
  MarkdownBlockView.swift  mobile metrics: body 17/26, headings 23/31…17/26,
                        code 14/21 (Dynamic Type scaled line rows), violet inline code,
                        accent blockquotes, hairline tables
Transcript/
  TranscriptRows.swift  rows_for_entry port: block-granularity rows, stable
                        ids ({msg}#{part}.{block}, {msg}#g{n}), fingerprint
                        versions, consecutive-tool grouping
  NativeTranscriptTable.swift  UIKit row reuse, gesture anchoring and
                        animated local-send runway retained across navigation
  TranscriptView.swift  SwiftUI message content, user-message folding, follow
                        (70pt re-engage, 140pt jump), tool activity rail
  Veil.swift            paint-only streaming fade (EMA-tracked duration,
                        1−(1−p)^1.6 curve)
Composer/               glass pill, Send→Steer→Stop morph, QuestionPanel
                        (paged, numbered options, 220ms auto-advance)
Theme/                  theme.rs port: oklch→sRGB converter, exact palette,
                        Geist/Geist Mono, motion timings + flavour words
```

### Parity notes (desktop ⇄ mobile translations)

| Desktop | iOS |
| --- | --- |
| Sidebar: Spaces + attention-sorted Sessions | Home screen sections (same sort ranks: awaiting > errored > working > completed > idle) |
| Horizontal session tabs per space | Space detail: vertical session list (creation order) |
| Tab close = archive | Swipe-to-archive |
| Archived shelf under the sidebar list (open by default, Show-more paging, hover-swap Unarchive) | Same shelf under Home/space lists; unarchive is swipe-to-unarchive |
| Status word in the row corner (muted dots; Done keeps its pop; spinner rides bottom-right) | Same, same colors |
| Composer `white_alpha(0.03)` pill + hairline | Liquid Glass pill (`glassEffect`) + hairline |
| CodeGraff brand SVG marks (icons.rs) | Same path data via a native SVG path parser (`BrandMarks.swift`) |
| CodeGraff/model picker popover + curated catalogs | Brand-mark cards + catalog menu + reasoning-ladder chips (`HarnessCatalog.swift`, ported from crates/harness) |
| Add-space palette (device + folder browser) | New-space sheet: device tabs + remote folder browser (ListFolders over the device-room relay, git repos badged) |
| ControlRpc over device-room relay | `DeviceRelayClient` — binary `uleb128(len)+header+payload` frames, `{"s","k","to","from"}` header, ndjson ControlRpc; used for ListFolders + direct-to-host `Mutate {createSpace}` (local doc-write fallback when the host is offline) |
| Hover timestamps / copy | Always-visible timestamp and whole-message copy footer; prompt context menus remain available |
| Long user messages: Show more / Show less | Five-line preview, 44pt disclosure target, expansion retained per session |
| gpui `list()` sum-tree virtualization | Native table row reuse with SwiftUI content, stable row ids and version fingerprints |
| Stick-to-bottom spring, wheel-up breaks pin | Gesture-owned follow, composer-sized viewport with glass underlap, retained local prompt runway |

Status colors, font families, veil timing, command-ledger shapes, and wire
protocol follow desktop. Text sizes and touch targets are adapted for phones;
see [mobile polish and simulator coverage](../../docs/mobile-polish.md).

### Writer discipline (what the phone writes)

- Workspace registry: chat creates (host = the project's owning device or
  the explicitly selected projectless host), `archived`/`title`/`lastSeenAt`
  LWW sets, presence heartbeats. The phone owns no engine device row.
- Session docs: append commands (`run`/`steer`/`interrupt`/`respondInput`)
  with client-minted message ids for optimistic echo; add and reorder shared
  queue rows. Queue edits and removals require host acknowledgement. The host
  writes all transcript entries and command outcomes.
- After queuing a command it POSTs `/device/{host}/nudge` so a cold host
  opens the doc and drains — delivery stays durable in the doc regardless.

### Shared message queue

Messages submitted during an active turn use the host's shared queue when it
advertises support. They wait until the current turn ends, including messages
with attachments. The phone does not expose a Queue/Steer preference.

Rows offer **Send now**, which interrupts the current turn before dispatching
the selected message. Edits require a host lease; removal waits
for the host's acknowledgement and keeps the row inert while pending. Failed
or unconfirmed actions show an error above the composer and trigger sync repair.
Deleting an actively edited row discards it without first releasing its lease.

With an external keyboard, **Command+Return** submits the draft (including
attachment-only drafts), saves an active queue edit, or activates the first
queued row when the composer is empty. It never skips a blocked head or stops
the agent merely because the draft is empty.

Queue editing on iOS changes text only and preserves queued attachments, including when the text is cleared. Draft photos are hidden and the attachment picker is unavailable during editing. If the row disappears or its lease is superseded, **Copy edit and stop editing** saves the edited text to the clipboard and restores the original draft and photos.
