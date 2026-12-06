// iPhone Duo lying flat: the chat on the left of the fold, Inspect on the right (Diff, Terminal, Files).
//
// What this build has live: every tool call's kind and status, the command an exec ran, the path an edit or
// read touched, and the +/- counts when a host reports them. What it does not have yet: line diffs, command
// output and the project's file tree. The host keeps those in its sidecar payloads (`SidecarPayload` in the
// Rust doc crate), which the doc sync does not carry to iOS. They sit behind `InspectDetailSource`: the live
// source returns nil and the pane says so; the demo source fills them so the layout can be seen.

import SwiftUI

enum InspectSegment: String, CaseIterable, Identifiable {
    case diff = "Diff", terminal = "Terminal", files = "Files"
    var id: String { rawValue }
}

// MARK: - Model

struct DiffLine: Equatable, Identifiable {
    enum Kind: Equatable { case context, added, removed }
    var id: Int
    var kind: Kind
    var text: String
    var oldNumber: Int?
    var newNumber: Int?

    init(id: Int, kind: Kind, text: String, oldNumber: Int? = nil, newNumber: Int? = nil) {
        self.id = id
        self.kind = kind
        self.text = text
        self.oldNumber = oldNumber
        self.newNumber = newNumber
    }
}

struct DiffHunk: Equatable, Identifiable {
    var id: String { header }
    var header: String
    var lines: [DiffLine]
}

struct InspectFile: Equatable, Identifiable {
    var id: String { path }
    var path: String
    var additions: Int?
    var deletions: Int?
    /// nil: the line diff stays on the host (not synced to iOS yet).
    var hunks: [DiffHunk]?
}

struct TerminalCommand: Equatable, Identifiable {
    var id: String
    var command: String
    var failed: Bool
    var running: Bool
    /// nil: the output stays on the host (not synced to iOS yet).
    var output: String?
}

struct FileTreeRow: Equatable, Identifiable {
    enum Mark: Equatable { case edited, read, untouched }
    var id: String { path }
    var path: String
    var name: String
    var depth: Int
    var isDirectory: Bool
    var mark: Mark
}

/// Details the doc sync does not carry yet. Live returns nil for each; demo fills them.
protocol InspectDetailSource {
    func hunks(path: String) -> [DiffHunk]?
    func output(command: String, failed: Bool) -> String?
    /// The project's files beyond the ones the session touched.
    func projectFiles() -> [String]?
}

struct LiveInspectSource: InspectDetailSource {
    func hunks(path: String) -> [DiffHunk]? { nil }
    func output(command: String, failed: Bool) -> String? { nil }
    func projectFiles() -> [String]? { nil }
}

struct InspectModel: Equatable {
    var files: [InspectFile] = []
    var commands: [TerminalCommand] = []
    var tree: [FileTreeRow] = []
    /// True when the line diffs, output and tree came from the host (false on live today).
    var detailed = false

    static let readTags: Set<String> = ["readFile"]

    static func build(_ entries: [MessageEntry], source: InspectDetailSource) -> InspectModel {
        var model = InspectModel()
        var touched: [(String, FileTreeRow.Mark)] = []
        for entry in entries {
            for part in entry.parts {
                guard case .tool(let id, let call, let isError, let resolved) = part else { continue }
                if DiffSummary.editTags.contains(call.tag), let path = call.string("path"), !path.isEmpty {
                    let adds = int(call.fields["additions"]), dels = int(call.fields["deletions"])
                    if let index = model.files.firstIndex(where: { $0.path == path }) {
                        if let adds { model.files[index].additions = (model.files[index].additions ?? 0) + adds }
                        if let dels { model.files[index].deletions = (model.files[index].deletions ?? 0) + dels }
                    } else {
                        model.files.append(InspectFile(path: path, additions: adds, deletions: dels,
                                                       hunks: source.hunks(path: path)))
                    }
                    touched.append((path, .edited))
                } else if readTags.contains(call.tag), let path = call.string("path"), !path.isEmpty {
                    touched.append((path, .read))
                } else if call.tag == "exec", let command = call.string("command") {
                    model.commands.append(TerminalCommand(
                        id: id, command: command, failed: isError, running: !resolved,
                        output: resolved ? source.output(command: command, failed: isError) : nil))
                }
            }
        }
        var marks: [String: FileTreeRow.Mark] = [:]
        for (path, mark) in touched where marks[path] != .edited { marks[path] = mark }
        let project = source.projectFiles()
        for path in project ?? [] where marks[path] == nil { marks[path] = .untouched }
        model.tree = FileTree.rows(marks)
        model.detailed = project != nil
        return model
    }

    private static func int(_ value: AnyHashable?) -> Int? {
        if let value = value as? Int64 { return Int(value) }
        return value as? Int
    }

    var diffSummary: String {
        guard !files.isEmpty else { return "No edits yet" }
        let adds = files.compactMap(\.additions), dels = files.compactMap(\.deletions)
        let base = files.count == 1 ? "1 file" : "\(files.count) files"
        guard !adds.isEmpty || !dels.isEmpty else { return base }
        return "\(base)  +\(adds.reduce(0, +)) -\(dels.reduce(0, +))"
    }
}

enum FileTree {
    typealias Mark = FileTreeRow.Mark

    /// Paths as a tree: directories first at each level, then files, both by name.
    static func rows(_ marks: [String: Mark]) -> [FileTreeRow] {
        final class Node {
            var children: [String: Node] = [:]
            var mark: Mark?
        }
        let root = Node()
        for (path, mark) in marks {
            var node = root
            for part in path.split(separator: "/").map(String.init) {
                let next = node.children[part] ?? Node()
                node.children[part] = next
                node = next
            }
            node.mark = mark
        }
        var rows: [FileTreeRow] = []
        func walk(_ node: Node, prefix: String, depth: Int) {
            let sorted = node.children.sorted { a, b in
                let ad = !a.value.children.isEmpty, bd = !b.value.children.isEmpty
                return ad != bd ? ad : a.key < b.key
            }
            for (name, child) in sorted {
                let path = prefix.isEmpty ? name : prefix + "/" + name
                let dir = !child.children.isEmpty
                rows.append(FileTreeRow(path: path, name: name, depth: depth, isDirectory: dir,
                                        mark: child.mark ?? .untouched))
                if dir { walk(child, prefix: path, depth: depth + 1) }
            }
        }
        walk(root, prefix: "", depth: 0)
        return rows
    }
}

/// Inspect's selection, kept per session outside the view so it survives the fold changing the layout.
@MainActor @Observable
final class InspectState {
    let chatId: String?
    var segment: InspectSegment = .diff
    var selectedFile: String?
    /// The terminal's scrollback position (the command block at the top of the view).
    var terminalAnchor: String?
    /// Wide Duo: Inspect has taken the session list's place (a diff card or a tool row was opened).
    var open = false
    /// Live checkout diff scope and cached host payloads for this session.
    var diffMode: CheckoutDiffMode = .workingTree
    var checkoutSnapshot: CheckoutDiffSnapshot?
    var checkoutDiffLoading = false
    var checkoutDiffError: String?
    var workspaceFiles: [String]?
    var workspaceFilesLoading = false
    var workspaceFilesError: String?

    init(chatId: String? = nil) {
        self.chatId = chatId
    }

    private static var bySession: [String: InspectState] = [:]

    static func of(_ chatId: String) -> InspectState {
        if let state = bySession[chatId] { return state }
        let state = InspectState(chatId: chatId)
        bySession[chatId] = state
        return state
    }

    func show(_ tool: ToolItem) {
        open = true
        switch tool.call.tag {
        case "exec": segment = .terminal
        case let tag where DiffSummary.editTags.contains(tag):
            segment = .diff
            selectedFile = tool.call.string("path")
        case let tag where InspectModel.readTags.contains(tag):
            segment = .files
            selectedFile = tool.call.string("path")
        default: break
        }
    }
}

extension EnvironmentValues {
    /// The session lies flat on an iPhone Duo: chat left of the fold, Inspect right.
    @Entry var duoFlat: Bool = false
    /// Tapping a tool row fills Inspect (flat Duo only).
    @Entry var inspectTool: ((ToolItem) -> Void)? = nil
}

// MARK: - Views

/// Diff, Terminal, Files. With the pill, the one glass control in the flat chat.
struct InspectSwitcher: View {
    @Binding var selection: InspectSegment

    var body: some View {
        HStack(spacing: 2) {
            ForEach(InspectSegment.allCases) { segment in
                Button { selection = segment } label: {
                    Text(segment.rawValue)
                        .font(DuoType.sans(small: true, medium: true))
                        .foregroundStyle(selection == segment ? Theme.text : Theme.textMuted)
                        .padding(.horizontal, 14)
                        .frame(height: 32)
                        .background(selection == segment ? Theme.text.opacity(0.08) : .clear, in: Capsule())
                        .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("inspect-\(segment.rawValue.lowercased())")
                .accessibilityAddTraits(selection == segment ? .isSelected : [])
            }
        }
        .padding(3)
        .glassEffect(.regular.interactive(), in: Capsule())
    }
}

/// A note where a stubbed detail would go.
private struct HostOnlyNote: View {
    let text: String
    var body: some View {
        Text(text)
            .font(DuoType.sans(small: true))
            .foregroundStyle(Theme.textFaint)
            .fixedSize(horizontal: false, vertical: true)
            .padding(16)
    }
}

struct InspectDiffView: View {
    let files: [InspectFile]
    @Bindable var state: InspectState
    @Environment(\.inspectMono) private var mono
    @Environment(AppModel.self) private var appModel: AppModel?

    @State private var selection: DiffLineSelection?
    @State private var rangeMode = false
    @State private var composing = false
    @State private var draftNote = ""
    @State private var editingComment: DiffReviewComment?
    @StateObject private var reviewStore: DiffReviewDraftStore

    init(files: [InspectFile], state: InspectState) {
        self.files = files
        self.state = state
        _reviewStore = StateObject(wrappedValue: DiffReviewDraftStore.of(state.chatId ?? ""))
    }

    private var chat: Chat? {
        guard let chatId = state.chatId else { return nil }
        return appModel?.chat(id: chatId)
    }

    private var reviewChatId: String { state.chatId ?? "" }

    private var displayedFiles: [InspectFile] {
        if let snapshot = state.checkoutSnapshot {
            let parsed = snapshot.parsedFiles
            if !parsed.isEmpty { return parsed }
            if files.isEmpty { return [] }
        }
        return files
    }

    private var selected: InspectFile? {
        displayedFiles.first { $0.path == state.selectedFile } ?? displayedFiles.first
    }

    private var comments: [DiffReviewComment] {
        reviewStore.comments(for: reviewChatId)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            if chat != nil {
                modeStrip
                Rectangle().fill(Theme.border).frame(height: 1)
            }
            if let file = selected {
                fileHeader(file)
                Rectangle().fill(Theme.border).frame(height: 1)
                if let hunks = file.hunks, !hunks.isEmpty {
                    // Lines keep their shape: the diff scrolls sideways instead of wrapping.
                    ScrollView([.vertical, .horizontal]) {
                        VStack(alignment: .leading, spacing: 0) {
                            ForEach(hunks) { hunk in
                                Text(hunk.header)
                                    .font(mono)
                                    .foregroundStyle(Theme.textFaint)
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 6)
                                let numbers = DiffNumbers.numbers(hunk)
                                ForEach(hunk.lines) { line in
                                    let fallback = numbers.indices.contains(line.id) ? numbers[line.id] : nil
                                    diffLine(file: file, hunk: hunk, line: line, fallbackNumber: fallback)
                                }
                            }
                        }
                        .padding(.vertical, 8)
                    }
                    .accessibilityIdentifier("inspect-diff-lines")
                } else if state.checkoutDiffLoading {
                    ProgressView("Loading diff…")
                        .font(DuoType.sans(small: true))
                        .foregroundStyle(Theme.textMuted)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if let error = state.checkoutDiffError, chat != nil {
                    HostOnlyNote(text: "Couldn't load live diff: \(error)")
                } else if file.hunks != nil {
                    HostOnlyNote(text: "No line diff for this file (binary or truncated on the host).")
                } else {
                    HostOnlyNote(text: "Line diffs stay on the host for now. iOS shows which files changed\(file.additions == nil ? "" : " and by how much").")
                }
            } else if state.checkoutDiffLoading {
                ProgressView("Loading diff…")
                    .font(DuoType.sans(small: true))
                    .foregroundStyle(Theme.textMuted)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if let error = state.checkoutDiffError, chat != nil {
                VStack(alignment: .leading, spacing: 8) {
                    HostOnlyNote(text: "Couldn't load live diff: \(error)")
                    Button("Try again") { Task { await loadCheckoutDiff() } }
                        .font(DuoType.sans(small: true, medium: true))
                        .buttonStyle(.bordered)
                        .padding(.horizontal, 16)
                }
            } else if state.checkoutSnapshot != nil {
                HostOnlyNote(text: "The checkout is clean for \(state.diffMode.label.lowercased()).")
            } else {
                HostOnlyNote(text: "No edits in this session yet.")
            }

            if (rangeMode && selection != nil) || !comments.isEmpty {
                Rectangle().fill(Theme.border).frame(height: 1)
                reviewTray
            }
        }
        .sheet(isPresented: $composing) { composerSheet }
        .task(id: "\(state.chatId ?? "")-\(state.diffMode.rawValue)") {
            await loadCheckoutDiff()
        }
    }

    private var modeStrip: some View {
        HStack(spacing: 8) {
            Picker("Scope", selection: $state.diffMode) {
                ForEach(CheckoutDiffMode.allCases) { mode in
                    Text(mode.label).tag(mode)
                }
            }
            .pickerStyle(.segmented)
            if state.checkoutDiffLoading {
                ProgressView()
                    .controlSize(.small)
            }
            Button {
                if rangeMode {
                    rangeMode = false
                    if let selection {
                        self.selection = .line(selection.bounds.lowerBound, in: selection.path)
                    }
                } else {
                    rangeMode = true
                }
            } label: {
                Image(systemName: "arrow.up.and.down.text.horizontal")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(rangeMode ? Theme.accent : Theme.textMuted)
                    .frame(width: 28, height: 28)
                    .background(rangeMode ? Theme.accent.opacity(0.14) : Theme.text.opacity(0.06),
                                in: RoundedRectangle(cornerRadius: 7))
            }
            .buttonStyle(.plain)
            .accessibilityLabel(rangeMode ? "Exit range selection" : "Range selection")
            .accessibilityIdentifier("inspect-range-mode")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }

    /// The file's path and counts, and a pager through the edited files.
    private func fileHeader(_ file: InspectFile) -> some View {
        let currentFiles = displayedFiles
        let index = currentFiles.firstIndex { $0.path == file.path } ?? 0
        return HStack(spacing: 10) {
            Text(file.path)
                .font(DuoType.mono)
                .foregroundStyle(Theme.text)
                .lineLimit(1)
                .truncationMode(.head)
            Spacer(minLength: 8)
            if let adds = file.additions { Text("+\(adds)").font(DuoType.mono).foregroundStyle(Theme.statusCompleted) }
            if let dels = file.deletions { Text("-\(dels)").font(DuoType.mono).foregroundStyle(Theme.danger) }
            if currentFiles.count > 1 {
                pageButton("chevron.left", enabled: index > 0) { state.selectedFile = currentFiles[index - 1].path }
                Text("\(index + 1) / \(currentFiles.count)").font(DuoType.mono).foregroundStyle(Theme.textMuted)
                    .monospacedDigit()
                pageButton("chevron.right", enabled: index < currentFiles.count - 1) { state.selectedFile = currentFiles[index + 1].path }
            }
        }
        .padding(.leading, 14)
        .padding(.trailing, 6)
        .frame(height: 44)
        .accessibilityElement(children: .contain)
        .accessibilityIdentifier("inspect-file-header")
    }

    private func pageButton(_ symbol: String, enabled: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(Theme.textMuted)
                .frame(width: 28, height: 44)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!enabled)
        .opacity(enabled ? 1 : 0.3)
        .accessibilityLabel(symbol == "chevron.left" ? "Previous file" : "Next file")
    }

    private func diffLine(file: InspectFile, hunk: DiffHunk, line: DiffLine, fallbackNumber: Int?) -> some View {
        let number = line.newNumber ?? line.oldNumber ?? fallbackNumber
        let selected = selection.map { $0.path == file.path && $0.bounds.contains(number ?? -1) } ?? false
        let commented = comments.contains {
            $0.selection.path == file.path && $0.selection.bounds.contains(number ?? -1)
        }
        let tint: Color
        switch line.kind {
        case .added: tint = Theme.statusCompleted
        case .removed: tint = Theme.danger
        case .context: tint = .clear
        }
        let hasSplitNumbers = line.oldNumber != nil || line.newNumber != nil
        let marker = line.kind == .context ? " " : (line.kind == .added ? "+" : "-")
        let markerColor = line.kind == .added ? Theme.statusCompleted
            : line.kind == .removed ? Theme.danger : Theme.textFaint
        return Button {
            tap(file: file, line: line, number: number)
        } label: {
            HStack(spacing: 6) {
                if hasSplitNumbers {
                    HStack(spacing: 2) {
                        Text(line.oldNumber.map(String.init) ?? "")
                            .frame(width: 24, alignment: .trailing)
                        Text(line.newNumber.map(String.init) ?? "")
                            .frame(width: 24, alignment: .trailing)
                    }
                    .font(Theme.mono(10))
                    .foregroundStyle(Theme.textFaint)
                    .monospacedDigit()
                } else {
                    Text(number.map(String.init) ?? "")
                        .font(mono)
                        .foregroundStyle(Theme.textFaint)
                        .frame(width: 30, alignment: .trailing)
                        .monospacedDigit()
                }
                HStack(alignment: .firstTextBaseline, spacing: 0) {
                    Text(marker).foregroundStyle(markerColor)
                    HighlightedCodeLine(text: line.text, language: language(for: file.path))
                }
                .font(mono)
                .fixedSize()
                Spacer(minLength: 0)
                if commented {
                    Image(systemName: "text.bubble.fill")
                        .font(.system(size: 10))
                        .foregroundStyle(Theme.accent)
                        .padding(.trailing, 8)
                }
            }
            .padding(.horizontal, 8)
            .frame(minWidth: 600, alignment: .leading)
            .padding(.vertical, 1)
            .background(selected ? Theme.accent.opacity(0.18) : tint.opacity(0.12))
            .overlay(alignment: .leading) {
                if line.kind != .context { Rectangle().fill(tint).frame(width: 2) }
            }
            .overlay(alignment: .trailing) {
                if selected { Rectangle().fill(Theme.accent).frame(width: 2) }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(number == nil)
        .accessibilityLabel((line.kind == .added ? "Added: " : line.kind == .removed ? "Removed: " : "") + line.text)
        .accessibilityHint("Tap to select for a review comment")
        .accessibilityIdentifier("inspect-diff-line")
    }

    private func language(for path: String) -> HighlightLanguage {
        HighlightLanguage.forTag((path as NSString).pathExtension)
            ?? HighlightLanguage.forTag("txt") ?? .swift
    }

    private func tap(file: InspectFile, line: DiffLine, number: Int?) {
        guard let number else { return }
        UISelectionFeedbackGenerator().selectionChanged()
        guard rangeMode else {
            if selection == .line(number, in: file.path) {
                selection = nil
            } else {
                selection = .line(number, in: file.path)
                draftNote = ""
                editingComment = nil
                composing = true
            }
            return
        }
        if let current = selection, current.path == file.path,
           current.bounds.contains(number),
           number == current.bounds.lowerBound || number == current.bounds.upperBound {
            selection = current.excluding(number, in: file.path)
        } else if let current = selection, current.path == file.path {
            selection = current.including(number, in: file.path)
        } else {
            selection = .line(number, in: file.path)
        }
    }

    private func quotedLines(for selection: DiffLineSelection) -> [String] {
        guard let file = displayedFiles.first(where: { $0.path == selection.path }),
              let hunks = file.hunks else { return [] }
        var rows: [String] = []
        for hunk in hunks {
            let numbers = DiffNumbers.numbers(hunk)
            for line in hunk.lines {
                let fallback = numbers.indices.contains(line.id) ? numbers[line.id] : nil
                let number = line.newNumber ?? line.oldNumber ?? fallback
                guard let number, selection.bounds.contains(number) else { continue }
                let marker = line.kind == .added ? "+" : line.kind == .removed ? "-" : " "
                rows.append(marker + line.text)
            }
        }
        return rows
    }

    private var reviewTray: some View {
        VStack(spacing: 6) {
            if let selection, rangeMode {
                Button {
                    draftNote = ""
                    editingComment = nil
                    composing = true
                } label: {
                    Label("Comment on \(selection.label)", systemImage: "text.bubble")
                        .font(DuoType.sans(small: true, medium: true))
                        .frame(maxWidth: .infinity)
                        .frame(height: 36)
                }
                .buttonStyle(.bordered)
                .tint(Theme.accent)
                .accessibilityIdentifier("inspect-comment-range")
            }
            if !comments.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    ForEach(comments) { comment in
                        HStack(alignment: .top, spacing: 8) {
                            VStack(alignment: .leading, spacing: 1) {
                                Text(comment.selection.label)
                                    .font(Theme.mono(10.5))
                                    .foregroundStyle(Theme.textMuted)
                                    .lineLimit(1)
                                    .truncationMode(.middle)
                                Text(comment.note)
                                    .font(DuoType.sans(small: true))
                                    .foregroundStyle(Theme.text)
                                    .lineLimit(2)
                            }
                            Spacer(minLength: 6)
                            Button {
                                editingComment = comment
                                draftNote = comment.note
                                composing = true
                            } label: {
                                Image(systemName: "pencil")
                                    .font(.system(size: 12))
                                    .foregroundStyle(Theme.textMuted)
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Edit comment")
                            Button {
                                reviewStore.remove(id: comment.id, chatId: reviewChatId)
                            } label: {
                                Image(systemName: "xmark")
                                    .font(.system(size: 12))
                                    .foregroundStyle(Theme.textMuted)
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("Remove comment")
                        }
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(Theme.surface, in: RoundedRectangle(cornerRadius: 8))
                    }
                }
                HStack(spacing: 8) {
                    Button(role: .destructive) {
                        reviewStore.clear(chatId: reviewChatId)
                    } label: {
                        Text("Discard")
                            .font(DuoType.sans(small: true))
                    }
                    .buttonStyle(.bordered)
                    Spacer()
                    if chat != nil {
                        Button {
                            sendComments()
                        } label: {
                            Text("Send \(comments.count) comment\(comments.count == 1 ? "" : "s")")
                                .font(DuoType.sans(small: true, medium: true))
                                .foregroundStyle(Theme.bg)
                                .padding(.horizontal, 14)
                                .frame(height: 32)
                                .background(Theme.text, in: Capsule())
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("inspect-send-comments")
                    }
                }
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(Theme.surface)
    }

    private var composerSheet: some View {
        NavigationStack {
            VStack(alignment: .leading, spacing: 12) {
                if let target = editingComment?.selection ?? selection {
                    Text(target.label)
                        .font(Theme.mono(12))
                        .foregroundStyle(Theme.textMuted)
                    ScrollView([.horizontal]) {
                        VStack(alignment: .leading, spacing: 0) {
                            ForEach(quotedLines(for: target), id: \.self) { row in
                                Text(row)
                                    .font(Theme.mono(12))
                                    .foregroundStyle(row.hasPrefix("+") ? Theme.statusCompleted
                                        : row.hasPrefix("-") ? Theme.danger : Theme.textMuted)
                                    .fixedSize()
                            }
                        }
                        .padding(10)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(ink(0.035), in: RoundedRectangle(cornerRadius: 8))
                    }
                    .frame(maxHeight: 140)
                }
                TextEditor(text: $draftNote)
                    .font(Theme.sans(15))
                    .frame(maxHeight: .infinity)
                    .padding(4)
                    .background(ink(0.02), in: RoundedRectangle(cornerRadius: 8))
                    .accessibilityIdentifier("inspect-comment-editor")
                Spacer(minLength: 0)
            }
            .padding(16)
            .navigationTitle(editingComment == nil ? "Review comment" : "Edit comment")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { composing = false }
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(editingComment == nil ? "Add" : "Save") {
                        saveComment()
                    }
                    .disabled(draftNote.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .accessibilityIdentifier("inspect-comment-save")
                }
            }
        }
        .presentationDetents([.medium, .large])
        .harnessAppearance()
    }

    private func saveComment() {
        let note = draftNote.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !note.isEmpty else { return }
        if let editing = editingComment {
            reviewStore.update(note: note, for: editing.id, chatId: reviewChatId)
        } else if let selection {
            reviewStore.add(DiffReviewComment(selection: selection, note: note,
                                              quotedLines: quotedLines(for: selection)),
                            for: reviewChatId)
        }
        editingComment = nil
        composing = false
        selection = nil
        rangeMode = false
    }

    private func sendComments() {
        guard let appModel, let chat else { return }
        let prompt = DiffReviewPrompt.prompt(comments: comments, mode: state.diffMode)
        appModel.sendReviewPrompt(prompt, for: chat)
        reviewStore.clear(chatId: reviewChatId)
        selection = nil
        rangeMode = false
    }

    private func loadCheckoutDiff() async {
        guard let appModel, let chat else { return }
        state.checkoutDiffLoading = true
        state.checkoutDiffError = nil
        do {
            let next = try await appModel.fetchCheckoutDiff(for: chat, mode: state.diffMode)
            if !Task.isCancelled {
                state.checkoutSnapshot = next
            }
        } catch {
            if !Task.isCancelled {
                state.checkoutDiffError = error.localizedDescription
            }
        }
        if !Task.isCancelled {
            state.checkoutDiffLoading = false
        }
    }
}

struct InspectTerminalView: View {
    let commands: [TerminalCommand]
    @Bindable var state: InspectState
    @Environment(\.inspectMono) private var mono

    var body: some View {
        if commands.isEmpty {
            HostOnlyNote(text: "No commands in this session yet.")
        } else {
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 14) {
                    ForEach(commands) { command in block(command).id(command.id) }
                }
                .scrollTargetLayout()
                .padding(12)
            }
            .defaultScrollAnchor(.bottom)
            // The scrollback position lives in InspectState, so a fold that rebuilds the pane keeps it.
            .scrollPosition(id: $state.terminalAnchor, anchor: .top)
            .background(Theme.bg.opacity(0.6))
            .accessibilityIdentifier("inspect-terminal")
        }
    }

    private func block(_ command: TerminalCommand) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text("$").foregroundStyle(Theme.textFaint)
                Text(command.command).foregroundStyle(Theme.text)
                if command.failed {
                    Text("failed").font(DuoType.sans(small: true)).foregroundStyle(Theme.danger)
                } else if command.running {
                    Text("running").font(DuoType.sans(small: true)).foregroundStyle(Theme.textFaint)
                }
            }
            if let output = command.output {
                Text(output).foregroundStyle(Theme.textMuted)
            } else if !command.running {
                Text("Output stays on the host for now.")
                    .font(DuoType.sans(small: true))
                    .foregroundStyle(Theme.textFaint)
            }
        }
        .font(mono)
        .textSelection(.enabled)
    }
}

struct InspectFilesView: View {
    let rows: [FileTreeRow]
    let detailed: Bool
    @Bindable var state: InspectState
    @Environment(AppModel.self) private var appModel: AppModel?

    private var chat: Chat? {
        guard let chatId = state.chatId else { return nil }
        return appModel?.chat(id: chatId)
    }

    private var mergedRows: [FileTreeRow] {
        guard let workspaceFiles = state.workspaceFiles else { return rows }
        var marks: [String: FileTreeRow.Mark] = [:]
        for row in rows where !row.isDirectory {
            marks[row.path] = row.mark
        }
        for path in workspaceFiles where marks[path] == nil {
            marks[path] = .untouched
        }
        return FileTree.rows(marks)
    }

    private var hasDetails: Bool {
        detailed || state.workspaceFiles != nil
    }

    var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 0) {
                if state.workspaceFilesLoading && !hasDetails {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Loading project files…")
                            .font(DuoType.sans(small: true))
                            .foregroundStyle(Theme.textMuted)
                    }
                    .padding(16)
                } else if !hasDetails {
                    HostOnlyNote(text: state.workspaceFilesError.map { "Couldn't load project files: \($0)" }
                                 ?? "The files this session touched. The full project tree stays on the host for now.")
                }
                ForEach(mergedRows) { row in
                    Button {
                        guard !row.isDirectory else { return }
                        state.selectedFile = row.path
                        if row.mark == .edited { state.segment = .diff }
                    } label: { line(row) }
                    .buttonStyle(.plain)
                }
            }
            .padding(.vertical, 6)
        }
        .accessibilityIdentifier("inspect-files")
        .task(id: state.chatId ?? "") {
            await loadWorkspaceFiles()
        }
    }

    private func loadWorkspaceFiles() async {
        guard let appModel, let chat else { return }
        state.workspaceFilesLoading = true
        state.workspaceFilesError = nil
        do {
            let paths = try await appModel.fetchWorkspaceFiles(for: chat)
            if !Task.isCancelled {
                state.workspaceFiles = paths
            }
        } catch {
            if !Task.isCancelled {
                state.workspaceFilesError = error.localizedDescription
            }
        }
        if !Task.isCancelled {
            state.workspaceFilesLoading = false
        }
    }

    private func line(_ row: FileTreeRow) -> some View {
        let on = row.path == state.selectedFile
        return HStack(spacing: 8) {
            Image(systemName: row.isDirectory ? "folder" : "doc.text")
                .font(.system(size: 12))
                .foregroundStyle(Theme.textFaint)
            Text(row.name)
                .font(row.isDirectory ? DuoType.sans(small: true) : DuoType.mono)
                .foregroundStyle(row.mark == .untouched && !row.isDirectory ? Theme.textMuted : Theme.text)
            Spacer(minLength: 8)
            switch row.mark {
            case .edited: Text("edited").font(DuoType.sans(small: true)).foregroundStyle(Theme.statusWorking)
            case .read: Text("read").font(DuoType.sans(small: true)).foregroundStyle(Theme.textFaint)
            case .untouched: EmptyView()
            }
        }
        .padding(.leading, 12 + CGFloat(row.depth) * 14)
        .padding(.trailing, 12)
        .frame(height: 30)
        .background(on ? Theme.text.opacity(0.06) : .clear)
        .contentShape(Rectangle())
    }
}

/// Demo mode only: the details live data does not have yet, so the pane's layout can be seen and tested.
struct DemoInspectSource: InspectDetailSource {
    func hunks(path: String) -> [DiffHunk]? {
        let name = ((path as NSString).lastPathComponent as NSString).deletingPathExtension
        let swift = path.hasSuffix(".swift")
        let raw: [(DiffLine.Kind, String)] = swift ? [
            (.context, "struct \(name.capitalized)Row: View {"),
            (.removed, "    let opacity = progress"),
            (.added, "    // Fast attack, slow release: the veil lifts as soon as text lands and settles on the cadence."),
            (.added, "    let opacity = 1 - pow(1 - progress, 1.6)"),
            (.context, "    var body: some View {"),
        ] : [
            (.context, "fn \(name)_header_color(group: &ToolGroup, theme: &Theme) -> Color {"),
            (.removed, "    if group.any_failed() { return theme.danger; }"),
            (.added, "    // The header stays text_muted on failure; only the chip label and the summary segment turn danger."),
            (.added, "    theme.text_muted"),
            (.context, "}"),
        ]
        let lines = raw.enumerated().map { DiffLine(id: $0.offset, kind: $0.element.0, text: $0.element.1) }
        return [DiffHunk(header: "@@ -41,6 +41,7 @@", lines: lines)]
    }

    func output(command: String, failed: Bool) -> String? {
        if command.hasPrefix("cargo test") {
            return failed
                ? "running 3 tests\ntest shell::tool_group::header_keeps_muted_on_failure ... FAILED\n\nfailures:\n    header color was danger, expected text_muted\ntest result: FAILED. 2 passed; 1 failed"
                : "running 3 tests\ntest shell::tool_group::header_keeps_muted_on_failure ... ok\ntest result: ok. 3 passed; 0 failed"
        }
        return failed ? "error: build failed" : "** BUILD SUCCEEDED **"
    }

    func projectFiles() -> [String]? {
        ["crates/ui/src/shell/mod.rs", "crates/ui/src/shell/composer.rs", "crates/ui/src/markdown/mod.rs",
         "CodeGraff/Transcript/TranscriptView.swift", "Cargo.toml"]
    }
}
