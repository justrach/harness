// Entity model — Swift mirrors of the workspace/session doc rows
// (crates/doc/src/workspace.rs, schema.rs) and the derived display state
// (crates/ui/src/state.rs, entities.rs). Field names match the doc schema
// exactly; derivations (indicator, staleness, attention rank) are ports.

import Foundation

// MARK: - Workspace doc rows

struct DeviceRow: Identifiable, Hashable {
    var id: String
    var name: String
    var platform: String
    var lastSeenAt: Int64?
    var createdAt: Int64?
    /// Engine version stamped by the device ("0.2.12"); gates the queued-
    /// attachment flow and other capability checks. nil reads as "too old".
    var version: String?
    /// Explicit feature declarations; unlike semver, these distinguish a
    /// personal integration build from upstream built at the same version.
    var capabilities: [String] = []

    func supports(_ capability: String) -> Bool {
        capabilities.contains(capability)
    }
}

enum EngineCapability {
    static let messageQueueV1 = "message-queue-v1"
    static let messageQueueActionsV1 = "message-queue-actions-v1"
    static let messageQueueAttachmentsV1 = "message-queue-attachments-v1"
    static let messageQueueCleanAttachmentTextV1 = "message-queue-clean-attachment-text-v1"
    static let messageQueueEditLeaseV1 = "message-queue-edit-lease-v1"
}

/// proto/src/lib.rs version_triple: parse a leading major.minor.patch,
/// tolerating a -suffix or +build on the patch. Anything else is nil —
/// version gates treat that as "too old".
func versionTriple(_ raw: String) -> (Int, Int, Int)? {
    let parts = raw.split(separator: ".", maxSplits: 2, omittingEmptySubsequences: false)
    guard parts.count == 3, let major = Int(parts[0]), let minor = Int(parts[1]) else { return nil }
    let digits = parts[2].prefix { $0.isNumber }
    guard !digits.isEmpty, let patch = Int(digits) else { return nil }
    let rest = parts[2].dropFirst(digits.count)
    guard rest.isEmpty || rest.first == "-" || rest.first == "+" else { return nil }
    return (major, minor, patch)
}

struct Space: Identifiable, Hashable {
    var id: String
    var deviceId: String
    var path: String
    var name: String?
    var gitDetected: Bool
    var gitCheckedAt: Int64?
    var checkoutId: String?
    var createdAt: Int64

    /// Display name: explicit name, else the folder's basename.
    var displayName: String {
        if let name, !name.isEmpty { return name }
        return (path as NSString).lastPathComponent
    }
}

struct ChatConfig: Hashable, Codable {
    var harness: String
    var model: String?
    var reasoning: String?
    /// Harness-specific option picks (option id → choice id, proto
    /// `ChatConfig.model_options`). Round-tripped so a mobile config edit
    /// never clobbers options the desktop pickers set — `setChatConfig`
    /// rewrites the whole `config` field under per-field LWW.
    var modelOptions: [String: JSONValue] = [:]
    var sandbox: String?
    /// A plain chat (proto `ChatConfig.chat_mode`): no project, graff on the
    /// auto tiers only. Absent on coding sessions.
    var chatMode: Bool? = nil

    var isChatMode: Bool { chatMode == true }
}

struct Chat: Identifiable, Hashable {
    var id: String
    var deviceId: String
    var title: String?
    var archived: Bool
    var cwd: String?
    var branch: String?
    var checkoutId: String?
    var config: ChatConfig?
    var lastMessagePreview: String?
    var lastMessageAt: Int64?
    var createdAt: Int64
    var spaceId: String?
    var lastSeenAt: Int64?
    /// Sync room generation (docs/chat2-sync.md M2): absent/1 = legacy s2
    /// (never dialed from mobile), 2 = chat2. The host flips it when seeding.
    var roomGen: Int? = nil
    /// When a person last prompted this chat (a send or steer). Agent replies
    /// move `lastMessageAt`, never this. Nil from hosts that predate it.
    var lastPromptAt: Int64? = nil
    /// Agent-created child chats stay in the registry for orchestration, not
    /// as independent sessions the person can open (desktop `parent_chat_id`).
    var parentChatId: String? = nil

    var isTopLevel: Bool { parentChatId == nil }

    /// Where the chat sits in lists: when you last called it; older hosts
    /// without the stamp fall back to the last message, then creation.
    var calledAt: Int64 { lastPromptAt ?? lastMessageAt ?? createdAt }

    var displayTitle: String {
        if let title, !title.isEmpty { return title }
        return "New session"
    }

    /// entities.rs:123 — unseen when a message arrived after the last seen mark.
    var unseen: Bool {
        guard let lastMessageAt else { return false }
        guard let lastSeenAt else { return true }
        return lastMessageAt > lastSeenAt
    }
}

enum SessionStatus: String {
    case idle, working, awaitingInput, errored
}

struct SessionRow: Hashable {
    var chatId: String
    var deviceId: String
    var status: SessionStatus
    var startedAt: Int64?
    var updatedAt: Int64
    var lastCompletedTurn: String? = nil
}

// MARK: - Checkout change requests

/// Provider-neutral lifecycle state from `harness-proto`.
enum ChangeRequestState: String, Codable, Hashable {
    case open
    case closed
    case merged

    var label: String {
        switch self {
        case .open: return "Open"
        case .closed: return "Closed"
        case .merged: return "Merged"
        }
    }
}

struct ChangeRequestSummary: Codable, Hashable {
    var provider: String
    var number: UInt64
    var title: String
    var url: String
    var state: ChangeRequestState
    var baseRef: String
    var headRef: String
}

/// Latest successful host-side resolution. A nil `changeRequest` is an
/// authoritative successful lookup with no matching pull request.
struct CheckoutChangeRequestStatus: Codable, Hashable {
    var checkoutId: String
    var deviceId: String
    var cwd: String
    var branch: String
    var changeRequest: ChangeRequestSummary?
    var updatedAt: String
}

// MARK: - Derived display status (entities.rs / state.rs ports)

enum ChatIndicator: Int {
    case awaitingInput = 0
    case errored = 1
    case working = 2
    case completed = 3
    case idle = 4
}

/// state.rs:277 — a Working/AwaitingInput row older than this reads as stale
/// (a crashed backend never shows eternal "Working").
let sessionStaleMs: Int64 = 45_000
/// workspace_host.rs:45 — presence freshness window for device online dots.
let presenceFreshMs: Int64 = 45_000

func effectiveStatus(_ row: SessionRow?, now: Int64) -> SessionStatus? {
    guard let row else { return nil }
    switch row.status {
    case .working, .awaitingInput:
        let age = now - row.updatedAt
        // Negative ages (clock skew) are fresh.
        return age > sessionStaleMs ? nil : row.status
    case .errored, .idle:
        return row.status
    }
}

/// entities.rs:147 — live Working/AwaitingInput win; Errored only if unseen;
/// else unseen ⇒ Completed; else Idle.
func chatIndicator(chat: Chat, live: SessionStatus?) -> ChatIndicator {
    switch live {
    case .working: return .working
    case .awaitingInput: return .awaitingInput
    case .errored: return chat.unseen ? .errored : .idle
    default: return chat.unseen ? .completed : .idle
    }
}

/// The Sessions list order: when you last CALLED each session (your last
/// send or steer, `Chat.calledAt`), newest first, id tiebreak. Status drives
/// the dot, never the position.
///
/// This used to bucket by attention first, which is what the desktop did
/// before 55e1845: opening a completed session marks it seen (completed →
/// idle), and the row then dropped a bucket out from under the pointer. It
/// then sorted by the last message of any kind, so a working agent's replies
/// kept pulling its row above sessions called more recently. Keyed on your
/// prompts, the order moves only when you call something.
func sortActive(_ chats: [Chat]) -> [Chat] {
    chats.sorted { a, b in
        let ta = a.calledAt, tb = b.calledAt
        if ta != tb { return ta > tb }
        return a.id < b.id
    }
}

/// Place known pins in their shared manual order, then preserve the automatic
/// recency order for every unpinned session. Archived/deleted ids are harmless
/// because callers pass only the rows visible in the current active scope.
func sortPinnedFirst(_ chats: [Chat], pinnedSessionIds: [String]) -> [Chat] {
    let recent = sortActive(chats)
    let byId = Dictionary(uniqueKeysWithValues: recent.map { ($0.id, $0) })
    var seen = Set<String>()
    let pinned = pinnedSessionIds.compactMap { id -> Chat? in
        guard seen.insert(id).inserted else { return nil }
        return byId[id]
    }
    return pinned + recent.filter { seen.insert($0.id).inserted }
}

// MARK: - Session doc entries

enum MessageRole: String {
    case user, assistant, system
}

enum MessageStatus: String {
    case streaming, complete, aborted
}

struct UserInputQuestion: Hashable, Codable {
    var id: String
    var header: String
    var question: String
    /// Plain labels — `proto::agent::UserInputQuestion.options` is a
    /// `Vec<String>`. This was modelled as `{label, description}` objects,
    /// which NEVER decoded: every question arrived empty, so the panel had no
    /// options to show and an unresolved request crashed the app.
    var options: [String]
    var multiSelect: Bool?
}

struct UserInputAnswer: Hashable, Codable {
    var questionId: String
    var labels: [String]
}

/// Render-only sanitized tool call (packages render-parts policy).
struct RenderToolCall: Hashable {
    var tag: String
    /// Loose payload — only render-relevant fields survive in the doc.
    var fields: [String: AnyHashable]

    var string: (String) -> String? { { key in self.fields[key] as? String } }

    /// A todo call's list (proto `TodoItem`); nil for other calls.
    var tasks: [TaskItem]? { tag == "todo" ? fields["items"] as? [TaskItem] : nil }

    /// Model thinking rides a tool group as a "Thought process" chip, like
    /// desktop's `thought_item`. The tag is UI-only: no engine call uses it.
    static let thoughtTag = "thought"
    static func thought(_ text: String) -> RenderToolCall {
        RenderToolCall(tag: thoughtTag, fields: ["text": text])
    }
    var isThought: Bool { tag == Self.thoughtTag }
}

/// One entry of an agent's task list (proto `TodoItem`).
struct TaskItem: Hashable {
    var text: String
    var done: Bool
}

/// Durable metadata only; bytes remain on the message owner's device.
struct GeneratedImageReference: Hashable {
    var path: String
    var name: String
    var mimeType: String

    static let supportedMimeTypes: Set<String> = ["image/png", "image/jpeg", "image/webp", "image/gif"]

    var isValid: Bool {
        path.hasPrefix("/") && !path.contains("\0") && !name.isEmpty
            && Self.supportedMimeTypes.contains(mimeType)
    }
}

/// Only host-classified auth failures can offer agent sign-in. Never infer a
/// route from an error's prose or execute commands supplied by the transcript.
enum AgentReauthProvider: String, Hashable, Sendable {
    case chatGPTNew = "chatgpt-new"
    case codex
    case claudeCode = "claude-code"
    case cursor

    /// Synced transcript error metadata only permits the two host-typed routes.
    nonisolated static func syncedWireValue(_ raw: String?) -> AgentReauthProvider? {
        switch raw {
        case Self.chatGPTNew.rawValue: return .chatGPTNew
        case Self.codex.rawValue: return .codex
        default: return nil
        }
    }

    /// Resolve a re-authentication route strictly from the chat's own stored config
    /// (never from untrusted error message text) when a run fails signed out.
    nonisolated static func forSignedOutSession(harness rawHarness: String?, model rawModel: String? = nil) -> AgentReauthProvider? {
        guard let harness = rawHarness?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              !harness.isEmpty else { return nil }
        switch harness {
        case "claude-code":
            return .claudeCode
        case "codex":
            return .codex
        case "cursor":
            return .cursor
        case "graff":
            let model = (rawModel ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
            if model.hasPrefix("gpt-") || model.hasPrefix("chatgpt") || model.hasPrefix("codex")
                || model.hasPrefix("o1") || model.hasPrefix("o3") || model.hasPrefix("o4") {
                return .chatGPTNew
            }
            return nil
        default:
            return nil
        }
    }

    var providerDisplayName: String {
        switch self {
        case .chatGPTNew, .codex: return "ChatGPT"
        case .claudeCode: return "Claude Code"
        case .cursor: return "Cursor"
        }
    }

    var startParameters: [String: Any] {
        switch self {
        // A host that predates `relayBrowser` ignores it and answers host-browser.
        case .chatGPTNew: return ["harness": "graff", "provider": "chatgpt-new", "reauthenticate": true,
                                  "relayBrowser": true]
        case .codex: return ["harness": "codex", "reauthenticate": true, "deviceAuth": true]
        case .claudeCode: return ["harness": "claude-code"]
        case .cursor: return ["harness": "cursor"]
        }
    }
}

enum MessagePart: Hashable, Identifiable {
    case image(id: String, reference: GeneratedImageReference)
    case visual(id: String, title: String, script: String)
    case text(id: String, text: String)
    /// Model thinking (doc kind "reasoning", body in its `reasoning` field).
    case reasoning(id: String, text: String)
    case tool(id: String, call: RenderToolCall, isError: Bool, resolved: Bool)
    case input(id: String, requestId: String, questions: [UserInputQuestion], resolved: Bool)
    case error(id: String, message: String, reauth: AgentReauthProvider? = nil)

    var id: String {
        switch self {
        case .text(let id, _), .reasoning(let id, _), .image(let id, _), .visual(let id, _, _), .tool(let id, _, _, _), .input(let id, _, _, _), .error(let id, _, _):
            return id
        }
    }
}

struct MessageEntry: Identifiable, Hashable {
    var id: String
    var role: MessageRole
    var parts: [MessagePart]
    var createdAt: Int64
    var deviceId: String
    var status: MessageStatus?
    var continuationOf: String?
    /// Decode-generation marker, NOT content: a fresh value every time the
    /// entry is (re)built lets the transcript row cache rebuild only the
    /// entries a doc update actually touched. Excluded from ==/hash so a
    /// cached projection still compares equal to a whole-doc decode.
    var stamp: UInt64

    init(id: String, role: MessageRole, parts: [MessagePart], createdAt: Int64,
         deviceId: String, status: MessageStatus? = nil, continuationOf: String? = nil) {
        self.id = id
        self.role = role
        self.parts = parts
        self.createdAt = createdAt
        self.deviceId = deviceId
        self.status = status
        self.continuationOf = continuationOf
        self.stamp = Self.nextStamp()
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.id == rhs.id && lhs.role == rhs.role && lhs.parts == rhs.parts
            && lhs.createdAt == rhs.createdAt && lhs.deviceId == rhs.deviceId
            && lhs.status == rhs.status && lhs.continuationOf == rhs.continuationOf
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(id)
        hasher.combine(role)
        hasher.combine(parts)
        hasher.combine(createdAt)
        hasher.combine(deviceId)
        hasher.combine(status)
        hasher.combine(continuationOf)
    }

    private static let stampLock = NSLock()
    nonisolated(unsafe) private static var stampCounter: UInt64 = 0
    static func nextStamp() -> UInt64 {
        stampLock.lock()
        defer { stampLock.unlock() }
        stampCounter &+= 1
        return stampCounter
    }
}

// MARK: - Folder browsing (add-space palette data)

/// harness-proto FolderListing (entities.rs:225): the device's answer to
/// ListFolders. Dotfiles are pre-filtered and entries are capped at 500 by
/// the engine; the parent path is computed client-side.
struct FolderEntry: Codable, Hashable {
    var name: String
    var isDir: Bool
    var isRepo: Bool
}

struct FolderListing: Codable, Equatable {
    var path: String
    var entries: [FolderEntry]
    var truncated: Bool

    var parent: String? {
        guard path.contains("/"), path != "/" else { return nil }
        let trimmed = String(path[..<(path.lastIndex(of: "/") ?? path.startIndex)])
        return trimmed.isEmpty ? "/" : trimmed
    }
}

/// pickers.rs CheckoutKind — where a new session runs. "Current worktree" is
/// NOT a third mode: it's `local` when the picked ref is already materialized
/// as a worktree (the session reuses that checkout's path).
enum CheckoutKind {
    case local
    case newWorktree
}

/// harness-proto RepoRef (entities.rs:193): one selectable ref from ListRefs.
struct RepoRef: Codable, Hashable, Identifiable {
    var name: String
    var current: Bool = false
    var worktreePath: String?

    var id: String { name }
}

// MARK: - Command ledger (commands.rs port)

let commandDefaultTtlMs: Int64 = 86_400_000

/// harness-proto WorktreeSpec (agent.rs, PR #159): a worktree the HOST
/// materializes at command-drain time — the client never blocks on a
/// CreateWorktree relay RPC before a send. Old hosts ignore the field and run
/// in `cwd` (the repo's main checkout): degraded, never hung.
struct WorktreeSpec: Codable, Hashable {
    var repoPath: String
    var base: String
}

/// harness-proto RunRequest (agent.rs:81). `reasoning` is lowercase
/// ("high"/"xhigh"/…), `sandbox` kebab-case ("workspace-write"), harness ids
/// kebab-case ("claude-code").
struct RunRequest: Codable {
    var prompt: String
    /// Harness id ("claude-code") picked at send time; rides the command so
    /// the host's claim-on-first-command records it even when the chat row is
    /// still syncing.
    var harness: String?
    var model: String?
    var reasoning: String?
    var modelOptions: [String: JSONValue] = [:]
    var cwd: String
    var sandbox: String = "workspace-write"
    var autoApprove: Bool = true
    var resume: String?
    /// Absolute paths of image attachments already staged on the run device
    /// (UploadChunk/UploadCommit) — or `pending://{uploadId}/{name}` refs on
    /// the queued flow (host ≥ 0.2.12), which the host resolves to absolute
    /// paths once the bytes land. The same refs ride the prompt text as
    /// `Attached images (local files …)` lines — this field additionally lets
    /// a harness inline the bytes as image content blocks.
    var attachments: [String] = []
    /// Worktree for the host to materialize at drain time (PR #159). Omitted
    /// from the JSON when nil, so old hosts see the legacy shape.
    var worktree: WorktreeSpec?
}

enum SessionCommandPayload {
    case run(request: RunRequest, messageId: String)
    case steer(prompt: String, messageId: String?)
    case interrupt
    case respondInput(requestId: String, answers: [UserInputAnswer])

    var kind: String {
        switch self {
        case .run: return "run"
        case .steer: return "steer"
        case .interrupt: return "interrupt"
        case .respondInput: return "respondInput"
        }
    }
}

func nowMs() -> Int64 {
    Int64(Date().timeIntervalSince1970 * 1000)
}
