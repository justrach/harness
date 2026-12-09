// The pending-message queue on a session doc (crates/doc/src/queue.rs).
//
// Anything typed mid-turn waits here — on the doc, so the Mac shows the same
// queue this phone does and either can reorder it. The host is the only one
// that takes from it; every device may add, retype, move and drop rows.

import Foundation

/// One unsent message waiting its turn.
struct QueuedMessage: Identifiable, Equatable, Sendable {
    let id: String
    /// What the user typed. Never empty — emptying it deletes the row.
    var text: String
    /// Committed upload paths, staged when the row was queued.
    var attachments: [String] = []
    /// Device that queued it.
    var issuedBy: String = ""
    /// Epoch millis.
    var issuedAt: Int64 = 0
    /// Epoch millis of the last text edit, when there has been one.
    var editedAt: Int64?
    /// When true, the host must wait for the current turn to end instead of
    /// opportunistically steering this row into it.
    var holdForTurnEnd: Bool = false
    /// Host-authoritative barrier while this row is being edited or needs
    /// review after an interrupted edit.
    var deliveryGate: QueueDeliveryGate? = nil
}

enum QueueDeliveryGate: Equatable, Sendable {
    case editing(ownerDeviceId: String, expiresAtMs: Int64)
    case reviewRequired(ownerDeviceId: String)
}

struct QueueEditLease: Equatable, Sendable {
    let rowId: String
    let leaseId: String
    let text: String
    let baseTextHash: String
    let expiresAtMs: Int64
    /// The row's attachment paths as the host leased them; nil from a host
    /// that doesn't report them.
    var attachments: [String]? = nil
}

enum QueueEditStartResult: Sendable {
    case acquired(QueueEditLease)
    case locked
    case missing
    case unavailable
}

enum QueueEditFinishResult: Sendable {
    case finished
    case conflict
    case missing
    case lost
    case unavailable
}

struct QueueComposerEdit {
    let lease: QueueEditLease
    let originalDraft: String
    let hasAttachments: Bool
    /// The row's images when the edit began.
    var rowAttachments: [String] = []
    /// The draft's own images, set aside like its text while the row is
    /// retyped, so images attached now belong to the queued message.
    var originalImages: [StagedAttachment] = []
    private(set) var terminal = false

    mutating func receive(_ result: QueueEditFinishResult) {
        switch result {
        case .missing, .lost: terminal = true
        case .finished, .conflict, .unavailable: break
        }
    }

    func textToCommit(_ text: String, addingImages: Bool = false) -> String? {
        guard let edited = MessageQueue.editedText(text, hasAttachments: hasAttachments || addingImages)
        else { return nil }
        return edited + (AppshotContext.suffix(lease.text) ?? "")
    }

    /// The row's attachment list to commit: nil leaves the row's images as
    /// they are; images attached in the composer go after them.
    func attachmentsToCommit(uploaded: [String]) -> [String]? {
        uploaded.isEmpty ? nil : rowAttachments + uploaded
    }
}

enum MessageQueue {
    static func editedText(_ text: String, hasAttachments: Bool) -> String? {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmed.isEmpty { return trimmed }
        return hasAttachments ? attachmentOnlyText : nil
    }

    /// Queue text is user-editable and must not expose the attachment transport
    /// trailer. Strip it only for legacy rows whose parsed paths exactly match
    /// the separate attachments field.
    static func visibleText(_ text: String, attachments: [String]) -> String {
        let visible = AppshotContext.visibleText(text)
        guard !attachments.isEmpty else { return visible }
        let parsed = parseUserMessageImages(text)
        guard parsed.attachments.map(\.path) == attachments else { return visible.isEmpty ? attachmentOnlyText : visible }
        return parsed.text.isEmpty ? attachmentOnlyText : parsed.text
    }

    /// The panel header's aside. Nil when nothing waits.
    static func label(_ count: Int) -> String? {
        switch count {
        case ..<1: return nil
        case 1: return "1 queued"
        default: return "\(count) queued"
        }
    }

    /// One line of a queued message: the newlines that make it a paragraph in
    /// the composer make it three rows here, and a row is one line tall.
    static func oneLine(_ text: String) -> String {
        text.split(whereSeparator: \.isWhitespace).joined(separator: " ")
    }

    /// Where the row at `from` lands when moved one slot in `direction`
    /// (-1 up, +1 down), or nil when it is already at that end.
    static func neighbour(of from: Int, direction: Int, count: Int) -> Int? {
        let to = from + direction
        guard from >= 0, from < count, to >= 0, to < count else { return nil }
        return to
    }

    /// Follow-ups steer into the active turn by default on Codex and GPT-6.0+
    /// models (`app_queue.zig` `defaultSteersNow`, #787).
    static func defaultSteersNow(harness: String?, model: String?) -> Bool {
        let h = (harness ?? "").lowercased()
        if h == "codex" { return true }
        let m = (model ?? "").lowercased()
        for prefix in ["gpt-6", "gpt-7", "gpt-8", "gpt-9"] {
            if m.contains(prefix) { return true }
        }
        return false
    }
}

enum QueueAction: Equatable {
    case steer, sendNow, remove
    var method: String {
        switch self {
        case .steer: return "SteerQueuedMessageNow"
        case .sendNow: return "SendQueuedMessageNow"
        case .remove: return "RemoveQueuedMessage"
        }
    }
    var label: String {
        switch self {
        case .steer: return "Steer into the active turn"
        case .sendNow: return "Send now"
        case .remove: return "Remove"
        }
    }

    func canApply(to item: QueuedMessage) -> Bool {
        if self == .remove { return true }
        guard item.deliveryGate == nil else { return false }
        return self != .steer || item.attachments.isEmpty
    }
}

struct QueueActionReply: Decodable {
    var sent: Bool?
    var removed: Bool?
    func acknowledged(_ action: QueueAction) -> Bool {
        (action == .remove ? removed : sent) == true
    }
}

extension MessageQueue {
    static func canSteer(_ item: QueuedMessage, supportsActions: Bool,
                         supportsSteering: Bool, pending: Bool) -> Bool {
        supportsActions && supportsSteering && !pending && QueueAction.steer.canApply(to: item)
    }

    static func primaryAction(for item: QueuedMessage,
                              supportsActions: Bool, pending: Bool) -> QueueAction? {
        guard supportsActions, !pending, QueueAction.sendNow.canApply(to: item) else { return nil }
        return .sendNow
    }
}
