// A session's Live Activity (lock screen + Dynamic Island). Compiled into
// both the app, which starts and updates it, and the widget extension, which
// draws it.

import ActivityKit
import Foundation

struct SessionActivityAttributes: ActivityAttributes, Hashable {
    struct ContentState: Codable, Hashable {
        enum Phase: String, Codable, Hashable {
            case working, waiting, done, failed
        }

        enum VoiceState: String, Codable, Hashable, Sendable {
            case listening, processing, speaking, muted
        }

        var phase: Phase
        /// When the current run started; the working timer counts from here
        /// on its own, so it stays live while the app is suspended.
        var startedAt: Date
        /// The session's latest line (what the agent is doing or said).
        var detail: String?
        /// From the agent's task list, when it keeps one: the task it's on
        /// (nil once all are done) and the progress through the list.
        var task: String?
        var tasksDone: Int?
        var tasksTotal: Int?
        /// Non-nil while hands-free Voice Mode is active for this session.
        var voiceState: VoiceState? = nil
        /// Captured while active so an adopted activity can still tell a new
        /// completion from one that preceded it. Nil on older activities.
        var completionBaseline: CompletionBaseline? = nil

        struct CompletionBaseline: Codable, Hashable {
            var turn: String?
        }

        var hasTasks: Bool { (tasksTotal ?? 0) > 0 }
    }

    var chatId: String
    var title: String
    /// Project name; nil for projectless sessions.
    var project: String?
    var device: String
    /// Index into the project tint palette (`Theme.projectTint`).
    var projectTint: Int?
    /// Harness id ("claude-code", "codex", …) for the brand mark.
    var harness: String

    /// Tapping the activity opens the session.
    var url: URL? {
        var components = URLComponents()
        components.scheme = "harness"
        components.host = "chat"
        components.path = "/" + chatId
        return components.url
    }
}
