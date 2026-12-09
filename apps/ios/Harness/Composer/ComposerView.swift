// Composer — the floating glass shell in the t3 mobile composer's shape: a
// collapsed capsule (editor + send circle) that morphs into an expanded card
// with a toolbar ROW below it (attach circle · scrolling chips · pinned send)
// when the editor takes focus. A live run plus text queues the message;
// a live run with an empty composer offers Stop.
//
// Expansion is focus-driven like t3's, with the old deterministic content
// triggers kept as a floor (attachments, newline, >26 chars) — content-size
// measurement oscillates at the boundary, so it is never measured.

import SwiftUI

struct ComposerErrorNotice: View {
    let message: String

    var body: some View {
        Text(message)
            .font(Theme.sans(12))
            .foregroundStyle(Theme.danger)
            .lineLimit(2)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// Shared glass shell + input + action row. `chips` render in the expanded
/// toolbar row between the attach and send circles.
struct ComposerShell<Chips: View>: View {
    @Binding var draft: String
    var placeholder = "Message"
    var sendEnabled: Bool
    var sendLabel = "Send message"
    /// Treat an empty box as sendable. Only the queue-edit path wants this:
    /// emptying a queued message is how you throw it away, so the button has
    /// to stay live with nothing typed.
    var allowEmptySend = false
    var showStop: Bool
    var busy = false
    /// New-session composers stay expanded — the picker chips ARE the page.
    var alwaysExpanded = false
    /// Hold the expanded layout while a picker sheet is up: presenting the
    /// sheet blurs the editor, and collapsing on that blur flaps the
    /// transcript's bottom inset mid-presentation (t3 derives expansion from
    /// focus OR sheet-active for exactly this reason).
    var keepExpanded = false
    var onSend: () -> Void
    var onStop: () -> Void = {}
    var onAdvanceQueue: () -> Void = {}
    /// When a question panel last gave way to this composer: a Stop tap
    /// within `StopGuard.graceMs` of it is ignored.
    var questionClosedAtMs: Int64?
    /// Staged image attachments (attachment-ui.tsx AttachmentStrip inside the
    /// pill). Non-empty forces the expanded layout, like focus.
    var attachments: [StagedAttachment] = []
    /// Staged non-image file attachments rendered as chips inside the pill.
    var fileAttachments: [StagedFileAttachment] = []
    /// Present the photo picker; nil hides the attach button.
    var onAttach: (() -> Void)? = nil
    /// Optional rich attach menu replacing the plain `+` photo button.
    var attachMenuView: AnyView? = nil
    /// Optional external editor controller so callers can inspect/update cursor
    /// position (e.g. `@file` mention replacement).
    var externalEditor: ComposerEditorController? = nil
    /// Images pasted into the box; nil pastes text only.
    var onPasteImages: (([Data]) -> Void)? = nil
    var onRemoveAttachment: (String) -> Void = { _ in }
    var onRemoveFileAttachment: (String) -> Void = { _ in }
    var attachmentDraft: AttachmentDraft? = nil
    /// Screenshot rig (-focuscomposer): take keyboard focus shortly after
    /// appearing, so the keyboard-up transcript states can be driven headless.
    var autoFocus = false
    /// iPhone Duo: focused, the composer stays one line (attach, text, one token for the chips, send).
    var singleLine = false
    /// The chips folded into one tappable token, shown on the one line (singleLine).
    var token: AnyView? = nil
    /// Bumped to put the cursor here from outside (Inspect's Ask for changes).
    var focusTick = 0
    /// Open the draft on the full-height Write page; nil hides the button.
    var onExpand: (() -> Void)? = nil
    /// Open hands-free Voice Mode when nothing is typed; nil hides the button.
    var onVoice: (() -> Void)? = nil
    @ViewBuilder var chips: Chips

    @Environment(\.verticalSizeClass) private var verticalSizeClass
    private var compact: Bool { verticalSizeClass == .compact }
    @State private var focused = false
    @State private var fallbackEditor = ComposerEditorController()
    private var editor: ComposerEditorController { externalEditor ?? fallbackEditor }
    /// Above the fold in laptop pose: where this composer reports its keyboard focus (HomeView).
    @Environment(\.foldComposerFocus) private var foldComposerFocus

    private var expanded: Bool {
        alwaysExpanded || keepExpanded || focused || !attachments.isEmpty || !fileAttachments.isEmpty
            || draft.contains("\n") || draft.count > 26
    }

    /// The Write button rides the expanded card's top-right corner; the
    /// one-line and landscape layouts have no corner to spare.
    private var showsExpand: Bool {
        onExpand != nil && expanded && !compact && !singleLine
    }

    /// One animatable shape for background/glass/hairline: capsule-radius
    /// collapsed (46pt tall pill), 22pt card expanded (concentric with 44pt
    /// inner circles; `FrameSchedule.lean`: `composer_expanded_radius_22_is_concentric`).
    private var surfaceShape: RoundedRectangle {
        RoundedRectangle(cornerRadius: expanded && !singleLine ? 22 : 24, style: .continuous)
    }

    // Switching between VStack/HStack via AnyLayout (rather than an if/else
    // that swaps container types) keeps `input`'s view identity stable across
    // the compact↔expanded flip — an if/else here would tear down and rebuild
    // the TextField, dropping keyboard focus mid-type.
    private var shellLayout: AnyLayout {
        if singleLine {
            let editorIndex = expanded && onAttach != nil ? 1 : 0
            return AnyLayout(ComposerInlineLayout(editorIndex: editorIndex,
                                                  tokenIndex: expanded && token != nil ? editorIndex + 1 : nil))
        }
        return expanded && !compact
            ? AnyLayout(VStackLayout(alignment: .leading, spacing: 0))
            : AnyLayout(HStackLayout(alignment: .center, spacing: 12))
    }

    var body: some View {
        surface
            // Focus-widen: margins pull in slightly while typing (chat-session.tsx).
            .padding(.horizontal, focused ? 10 : 16)
            .motionAnimation(Motion.resize, value: focused)
            .motionAnimation(Motion.resize, value: expanded)
            .onAppear {
                guard autoFocus else { return }
                Task { @MainActor in
                    try? await Task.sleep(nanoseconds: 1_500_000_000)
                    focused = true
                }
            }
            .onChange(of: focusTick) { _, _ in focused = true }
            .onChange(of: focused) { _, focused in
                foldComposerFocus?(focused)
            }
            // Leaving the session while typing (switching sessions, closing it) gives laptop pose its list back.
            .onDisappear {
                if focused { foldComposerFocus?(false) }
            }
    }

    /// The glass surface: collapsed = editor + send in one capsule row;
    /// expanded = attachment strip over a tall editor, with the control row
    /// (attach circle · scrolling chips · pinned send) along the card's
    /// bottom edge — everything stays inside the glass.
    private var surface: some View {
        VStack(alignment: .leading, spacing: 6) {
            // The one-line composer (iPhone Duo) has no room beside the text, so
            // staged attachments sit above the line, still inside the glass.
            if singleLine, !attachments.isEmpty || !fileAttachments.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    if !attachments.isEmpty {
                        AttachmentStripView(attachments: attachments, remove: onRemoveAttachment)
                    }
                    if !fileAttachments.isEmpty {
                        FileAttachmentStripView(files: fileAttachments, remove: onRemoveFileAttachment)
                    }
                }
                .padding([.horizontal, .top], 7)
            }
            shellLayout {
                if expanded, !singleLine, !attachments.isEmpty || !fileAttachments.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        if !attachments.isEmpty {
                            AttachmentStripView(attachments: attachments, remove: onRemoveAttachment)
                        }
                        if !fileAttachments.isEmpty {
                            FileAttachmentStripView(files: fileAttachments, remove: onRemoveFileAttachment)
                        }
                    }
                    .padding(.bottom, 10)
                }
                if singleLine, expanded {
                    if let attachMenuView {
                        attachMenuView
                    } else if onAttach != nil {
                        attachButton
                    }
                }
                input
                    .padding(.leading, expanded && !singleLine ? 4 : (singleLine && expanded ? 0 : 13))
                    .padding(.trailing, expanded && !singleLine ? 4 : 0)
                    .padding(.vertical, expanded && !singleLine ? 4 : 5)
                    .frame(minWidth: singleLine ? 0 : (compact ? 140 : nil),
                           maxWidth: singleLine ? .infinity : nil,
                           minHeight: expanded && !compact && !singleLine ? 64 : nil, alignment: .topLeading)
                    .fixedSize(horizontal: false, vertical: true)
                    .overlay(alignment: .topTrailing) {
                        if showsExpand { expandButton }
                    }
                if singleLine {
                    if expanded, let token {
                        token
                    }
                    if showsVoiceButton { voiceButton }
                    actionButton
                } else if expanded {
                    HStack(spacing: 8) {
                        if let attachMenuView {
                            attachMenuView
                        } else if onAttach != nil {
                            attachButton
                        }
                        // Chips scroll; the send button stays pinned.
                        ScrollView(.horizontal, showsIndicators: false) {
                            HStack(spacing: 8) {
                                chips
                            }
                        }
                        .scrollClipDisabled(false)
                        .mask {
                            HStack(spacing: 0) {
                                Rectangle()
                                LinearGradient(colors: [.black, .clear],
                                               startPoint: .leading, endPoint: .trailing)
                                    .frame(width: 24)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        if showsVoiceButton { voiceButton }
                        actionButton
                    }
                    .padding(.top, compact ? 0 : 8)
                } else {
                    HStack(spacing: 6) {
                        if showsVoiceButton { voiceButton }
                        actionButton
                    }
                }
            }
        }
        .padding(.horizontal, expanded && !singleLine ? 12 : 5)
        .padding(.vertical, expanded && !singleLine ? 12 : 5)
        // Pure native Liquid Glass (`FrameSchedule.lean`:
        // `native_glass_preserves_specular_refraction`): no interior opaque fill
        // and no stroke over the glass rim.
        .glassEffect(.regular.interactive(), in: surfaceShape)
        .shadow(color: .black.opacity(0.08), radius: 10, y: 3)
        // The whole glass surface focuses the editor, not just the TextField's
        // own text box: the collapsed pill is mostly padding, and a tap that
        // misses the text box falls through to the transcript underneath —
        // whose tap-to-blur then RESIGNS the keyboard. That's the "have to
        // press a few times" miss. Buttons and chips still win their taps.
        // Masked to .subviews while focused so cursor-placement taps inside
        // the editor stay fully native.
        .contentShape(surfaceShape)
        .gesture(TapGesture().onEnded { focused = true },
                 including: focused ? .subviews : .all)
    }

    private var input: some View {
        ComposerEditor(text: $draft, focused: $focused, placeholder: placeholder,
                       maxLines: compact ? 2 : (singleLine ? 4 : 7), controller: editor,
                       attachmentDraft: attachmentDraft,
                       onModifiedSubmit: {
                           guard !busy else { return }
                           editor.commit()
                           if hasContent {
                               if sendEnabled { onSend() }
                           } else {
                               onAdvanceQueue()
                           }
                           editor.apply(text: draft)
                       },
                       onPasteImages: onPasteImages)
            // Room for the Write button, so text never runs under it.
            .padding(.trailing, showsExpand ? 34 : 0)
            .overlay(alignment: .topLeading) {
                if draft.isEmpty {
                    Text(placeholder)
                        .font(Theme.sans(17))
                        .foregroundStyle(Theme.text.opacity(0.3))
                        .allowsHitTesting(false)
                        .accessibilityHidden(true)
                }
            }
    }

    private var expandButton: some View {
        Button {
            editor.commit()
            onExpand?()
        } label: {
            Image(systemName: "arrow.up.left.and.arrow.down.right")
                .font(.system(size: 11, weight: .semibold))
                .foregroundStyle(Theme.textMuted)
                .frame(width: 28, height: 28)
                .glassEffect(.regular.interactive(), in: Circle())
                .frame(width: 40, height: 40)
                .contentShape(Rectangle())
        }
        .buttonStyle(PressScaleButtonStyle(scale: 0.94))
        .offset(x: 8, y: -8)
        .transition(.opacity)
        .accessibilityLabel("Write in full screen")
        .accessibilityIdentifier("composer-expand")
    }

    private var attachButton: some View {
        Button {
            onAttach?()
        } label: {
            Image(systemName: "plus")
                .font(.system(size: 16, weight: .medium))
                .foregroundStyle(Theme.textMuted)
                .frame(width: singleLine ? 40 : 44, height: singleLine ? 40 : 44)
                .glassEffect(.regular.interactive(), in: Circle())
                .contentShape(Circle())
        }
        .buttonStyle(PressScaleButtonStyle(scale: 0.94))
        .disabled(busy)
        .accessibilityLabel("Attach photos")
    }

    /// Attachments count as content: an image- or file-only send is a send, never a stop.
    private var hasContent: Bool {
        allowEmptySend || !draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            || !attachments.isEmpty || !fileAttachments.isEmpty
    }

    private var actionButton: some View {
        Button {
            if showStop, !hasContent {
                guard StopGuard.allows(nowMs: nowMs(), questionClosedAtMs: questionClosedAtMs) else { return }
                UIImpactFeedbackGenerator(style: .medium).impactOccurred()
                onStop()
            } else {
                UIImpactFeedbackGenerator(style: .light).impactOccurred()
                editor.commit()
                onSend()
                editor.apply(text: draft)
            }
        } label: {
            Group {
                if busy {
                    ProgressView()
                        .controlSize(.small)
                        .tint(Theme.onAccent)
                } else if showStop, !hasContent {
                    RoundedRectangle(cornerRadius: 3.5)
                        .fill(Theme.onAccent)
                        .frame(width: 12, height: 12)
                } else {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(buttonActive ? Theme.onAccent : Theme.textFaint)
                }
            }
            .frame(width: singleLine ? 40 : 44, height: singleLine ? 40 : 44)
            // One accent action anchors the row; its glyph is contrast-checked.
            .background(buttonActive ? AnyShapeStyle(Theme.accent) : AnyShapeStyle(ink(0.10)),
                        in: Circle())
            .contentShape(Circle())
        }
        .buttonStyle(PressScaleButtonStyle(scale: 0.92))
        .accessibilityLabel(showStop && !hasContent ? "Stop response" : sendLabel)
        .accessibilityIdentifier("composer-send")
        .disabled(!buttonActive)
        .motionAnimation(Motion.fadeQuick, value: showStop)
    }

    private var showsVoiceButton: Bool {
        onVoice != nil && !hasContent && !showStop && !busy
    }

    private var voiceButton: some View {
        Button {
            UIImpactFeedbackGenerator(style: .light).impactOccurred()
            onVoice?()
        } label: {
            Image(systemName: "waveform")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(Theme.text)
                .frame(width: singleLine ? 40 : 44, height: singleLine ? 40 : 44)
                .glassEffect(.regular.interactive(), in: Circle())
                .contentShape(Circle())
        }
        .buttonStyle(PressScaleButtonStyle(scale: 0.94))
        .accessibilityLabel("Start Voice Mode")
        .accessibilityIdentifier("composer-voice")
    }

    private var buttonActive: Bool {
        if showStop, !hasContent { return true }
        return sendEnabled && hasContent && !busy
    }
}

/// The live-chat composer: input, the photo attach button, the model + trait
/// picker chips (harness stays locked mid-chat; picks merge into the chat's
/// config row for the next dispatch), and the morphing action button.
struct ComposerView: View {
    @Environment(AppModel.self) private var model
    let store: SessionStore
    let chat: Chat
    let runLive: Bool
    /// iPhone Duo: Stop lives in the status pill (DuoChat), so Send never turns into Stop.
    @AppStorage(DuoChat.foldableKey) private var duoChat = false
    @AppStorage(HomeUiMode.storageKey) private var uiModeRaw = HomeUiMode.zen.rawValue
    @AppStorage(HomeMovingPart.overridesStorageKey) private var uiPartOverridesRaw = ""
    let questionClosedAtMs: Int64?

    private var showsGitChrome: Bool {
        HomeHierarchyProfile.resolved(baseModeRaw: uiModeRaw, overridesRaw: uiPartOverridesRaw).showsGitCheckoutChrome
    }

    // What was typed and not sent comes back with the chat (DraftStore).
    @State private var text: String
    @Bindable var attachmentDraft: AttachmentDraft
    private var attachments: [StagedAttachment] {
        get { attachmentDraft.items }
        nonmutating set { attachmentDraft.items = newValue }
    }
    @State private var pickerItems: [PickedPhoto] = []
    @State private var showPicker = false
    @State private var showCamera = false
    @State private var showDocumentPicker = false
    @State private var fileAttachments: [StagedFileAttachment] = []
    @State private var editor = ComposerEditorController()
    @State private var mentionIndex = MentionIndex()
    @State private var uploading = false
    @State private var uploadProgress: Double?
    @State private var uploadError: String?
    @State private var showModelPicker = false
    @State private var showTraitPicker = false
    @State private var showOptionPicker: ModelOptionInfo?
    @State private var steerOverride: Bool? = nil
    /// The draft open on the full-height Write page.
    @State private var showWrite = false
    /// Hands-free Voice Mode sheet (`-demo-voice` opens it directly for headless verification).
    @State private var showVoiceMode = ProcessInfo.processInfo.arguments.contains("-demo")
        && ProcessInfo.processInfo.arguments.contains("-demo-voice")
    /// The model picker opened from the Write page's dock (a sheet over it).
    @State private var showWriteModelPicker = false
    /// Live catalog for the chat's harness from its space's device.
    @State private var catalogs: [String: [ModelInfo]] = [:]
    @State private var catalogsLoading = true
    @State private var catalogRetry = 0
    @State private var catalogSource: String?
    /// A successful reply listed this chat's catalog (not just the cache).
    @State private var catalogConfirmed = false
    /// Key of the live host catalog that confirmed mid-turn steering.
    @State private var queueSteeringConfirmedFor: String?
    @State private var queueEdit: QueueComposerEdit?
    private var editingQueuedId: String? { queueEdit?.lease.rowId }
    private var queueEditLease: QueueEditLease? { queueEdit?.lease }
    @State private var queueEditBusy = false
    @State private var queueEditInstanceId = UUID().uuidString.lowercased()
    /// Distinguishes a live composer from an async acquire that completed
    /// after navigation removed this view.
    @State private var queueEditorVisible = false
    /// The queued row whose images are open in the Attachments editor.
    @State private var attachmentEdit: QueuedAttachmentEdit?
    /// The lease that editor holds until it saves; released if it closes
    /// any other way.
    @State private var attachmentLease: QueueEditLease?

    init(store: SessionStore, chat: Chat, runLive: Bool, attachmentDraft: AttachmentDraft,
         questionClosedAtMs: Int64? = nil) {
        self.store = store
        self.chat = chat
        self.runLive = runLive
        self.questionClosedAtMs = questionClosedAtMs
        self.attachmentDraft = attachmentDraft
        _text = State(initialValue: DraftStore.load(DraftStore.chatKey(chat.id)))
    }

    private var harness: String { chat.config?.harness ?? "claude-code" }

    /// iPhone Duo: the chips as one token on the composer's line. A tap opens the model picker, which also
    /// sets the reasoning; a model's other options are a press and hold away.
    private var chipToken: some View {
        let label = ComposerToken.label(
            pullRequest: model.changeRequest(for: chat)?.number,
            model: currentModel.label,
            reasoning: currentReasoning.map(HarnessCatalog.reasoningLabel))
        return Button { showModelPicker = true } label: {
            HStack(spacing: 4) {
                Text(label).lineLimit(1).truncationMode(.middle)
                Image(systemName: "chevron.down").font(.system(size: 9, weight: .semibold))
            }
            .font(DuoType.sans(small: true))
            .foregroundStyle(Theme.textMuted)
            .padding(.horizontal, 10)
            .frame(height: 30)
            .glassEffect(.regular.interactive(), in: Capsule())
            .contentShape(Capsule())
            .frame(maxWidth: 220)
            .fixedSize(horizontal: false, vertical: true)
        }
        .buttonStyle(.plain)
        .contextMenu {
            ForEach(currentModel.options) { option in
                Button("\(option.label): \(currentChoice(for: option).label)") { showOptionPicker = option }
            }
        }
        .accessibilityLabel("Model and settings: \(label)")
        .accessibilityIdentifier("composer-token")
    }

    private var catalogKey: String { "\(chat.id)/\(chat.deviceId)/\(harness)" }

    private var scopedCatalogs: [String: [ModelInfo]] {
        catalogSource == catalogKey ? catalogs : [:]
    }

    private var isChat: Bool { chat.config?.isChatMode == true }

    /// Whether this chat's device lists any of the auto tiers (chat mode).
    private var chatAvailability: ChatMode.Availability {
        guard catalogSource == catalogKey else { return .pending }
        let catalog = scopedCatalogs[harness] ?? []
        return ChatMode.availability(catalog: catalog, liveHarnesses: nil,
                                     liveModels: catalogConfirmed ? catalog : nil)
    }

    private var models: [ModelInfo] {
        // A chat offers the three auto tiers and nothing else.
        if isChat { return ChatMode.models(from: scopedCatalogs[harness] ?? []) }
        return scopedCatalogs[harness] ?? []
    }

    private var currentModel: ModelInfo {
        if (chat.config?.model ?? "").isEmpty, models.isEmpty {
            return ModelInfo(id: "", label: catalogsLoading ? "Loading models…" : "Select model",
                             description: nil, reasoningLevels: [])
        }
        return HarnessCatalog.resolve(modelId: chat.config?.model, in: models, harness: harness)
    }

    private var currentReasoning: String? {
        guard !currentModel.id.isEmpty else { return nil }
        if HarnessCatalog.resolveExisting(modelId: currentModel.id, in: models) == nil {
            return chat.config?.reasoning
        }
        guard !currentModel.reasoningLevels.isEmpty else { return nil }
        if let r = chat.config?.reasoning, currentModel.reasoningLevels.contains(r) { return r }
        return HarnessCatalog.defaultReasoning(for: currentModel)
    }

    private func currentChoice(for option: ModelOptionInfo) -> ModelOptionChoiceInfo {
        HarnessCatalog.selectedChoice(
            for: option,
            selectedId: chat.config?.modelOptions[option.id]?.stringValue
        )
    }

    var body: some View {
        // Subscribe to the connectivity pulse so the degraded caption follows
        // the graced stream (1Hz only while something is degraded/pending).
        let _ = model.connectivity.pulse
        return VStack(spacing: 6) {
            if let error = attachmentDraft.error ?? uploadError ?? store.queueActionError {
                ComposerErrorNotice(message: error)
                    .padding(.horizontal, 24)
            }
            if attachmentDraft.loading {
                Text("Importing images…")
                    .font(Theme.sans(11))
                    .foregroundStyle(Theme.textMuted)
                    .padding(.horizontal, 24)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            if uploading, let uploadProgress {
                Text("Uploading… \(Int(uploadProgress * 100))%")
                    .font(Theme.sans(11))
                    .foregroundStyle(Theme.textMuted)
                    .monospacedDigit()
                    .padding(.horizontal, 24)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            // Chat mode: the API-cost note for Auto (smart), on its own line
            // so the chip row never squeezes it.
            if isChat, let note = chatAvailability == .unavailable
                ? ChatMode.unavailableNote : ChatMode.note(for: currentModel.id) {
                Text(note)
                    .font(Theme.sans(11))
                    .foregroundStyle(Theme.textMuted)
                    .padding(.horizontal, 24)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityIdentifier("chat-mode-note")
            }
            // Pre-send honesty (composer.rs degraded notice, post-#170 copy):
            // one quiet caption line, never a warning box — the send still
            // works, it just queues.
            if model.chatDeliveryDegraded(chat) {
                Text(model.connectivity.state == .offline
                    ? "Offline — messages will send when you're back online."
                    : "Messages will send once the connection recovers.")
                    .font(Theme.sans(11))
                    .foregroundStyle(Theme.textFaint)
                    .padding(.horizontal, 24)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .transition(.opacity)
            }
            // What is waiting to be sent, stacked directly above the box it
            // was typed in.
            if !store.queue.isEmpty {
                QueuePanel(store: store,
                           editingId: editingQueuedId,
                           onEdit: { item in Task { await beginQueueEdit(item) } },
                           onCancelEdit: { Task { await cancelQueueEdit() } },
                           supportsActions: supportsQueueActions,
                           supportsSteering: supportsQueuedSteering && !queueEditBusy && attachmentEdit == nil,
                           onAction: performQueueAction,
                           onAttachments: { item in Task { await beginAttachmentEdit(item) } })
            }
            if editingQueuedId != nil {
                Button(queueEdit?.terminal == true ? "Copy edit and stop editing" : "Stop editing") {
                    if queueEdit?.terminal == true {
                        UIPasteboard.general.string = text
                        finishLocalQueueEdit(.finished, failure: "")
                    } else {
                        Task { await cancelQueueEdit() }
                    }
                }
                .buttonStyle(.plain)
                .font(Theme.sans(12))
                .foregroundStyle(Theme.textMuted)
                .disabled(queueEditBusy)
                .accessibilityHint(queueEdit?.terminal == true ? "Copies the edit and restores your previous draft" : "")
            }
            if let active = activeMention {
                MentionSuggestionsBar(
                    query: active.query,
                    deviceId: chat.deviceId,
                    chatId: chat.id,
                    spaceId: chat.spaceId,
                    onCandidatesLoaded: { mentionIndex.observe($0) },
                    onSelect: { applyMention($0, replacing: active.range) }
                )
            }
            ComposerShell(
                draft: $text,
                placeholder: editingQueuedId == nil ? "Message" : "Edit queued message",
                sendEnabled: true,
                sendLabel: editingQueuedId != nil ? "Save queued message"
                    : (runLive ? "Queue message" : "Send message"),
                allowEmptySend: editingQueuedId != nil,
                // A Duo stops from the status pill above the composer, never next to Send.
                showStop: runLive && !duoChat,
                busy: uploading || queueEditBusy || attachmentDraft.loading,
                keepExpanded: showModelPicker || showTraitPicker || showOptionPicker != nil
                    || showWrite || showCamera || showDocumentPicker || showVoiceMode,
                onSend: send,
                onStop: { store.sendInterrupt() },
                onAdvanceQueue: advanceQueue,
                questionClosedAtMs: questionClosedAtMs,
                // While a queued row is retyped, these are images to add to it.
                attachments: attachments,
                fileAttachments: editingQueuedId == nil ? fileAttachments : [],
                onAttach: { showPicker = true },
                attachMenuView: editingQueuedId == nil ? AnyView(
                    ComposerAttachMenu(
                        singleLine: duoChat,
                        enabled: !(uploading || queueEditBusy || attachmentDraft.loading)
                    ) { handleAttachSource($0) }
                ) : nil,
                externalEditor: editor,
                onPasteImages: { stagePasted($0) },
                onRemoveAttachment: { id in attachments.removeAll { $0.id == id } },
                onRemoveFileAttachment: { id in fileAttachments.removeAll { $0.id == id } },
                attachmentDraft: attachmentDraft,
                autoFocus: model.launchFocusComposer,
                singleLine: duoChat,
                token: duoChat ? AnyView(chipToken) : nil,
                focusTick: DuoComposerFocus.shared.tick(chat.id),
                onExpand: { showWrite = true },
                onVoice: editingQueuedId == nil ? { showVoiceMode = true } : nil
            ) {
                if showsGitChrome, let pullRequest = model.changeRequest(for: chat) {
                    PullRequestBadge(summary: pullRequest, surface: .composer)
                }
                if showsGitChrome, let branch = chat.branch?.trimmingCharacters(in: .whitespacesAndNewlines),
                   !branch.isEmpty {
                    BranchContextChip(branch: branch)
                }
                ZeronModelTierPill(
                    modelLabel: currentModel.label,
                    badgeHarness: harness,
                    reasoningLabel: currentReasoning.map { ReasoningSlider.label($0, levels: currentModel.reasoningLevels) },
                    onTapModel: { showModelPicker = true },
                    onTapReasoning: { showTraitPicker = true }
                )
                ComposerSteerChip(steersNow: effectiveSteersNow) {
                    steerOverride = !effectiveSteersNow
                }
                ForEach(currentModel.options) { option in
                    ComposerChip(label: currentChoice(for: option).label) {
                        showOptionPicker = option
                    }
                }
            }
        }
        .themedPhotosPicker(isPresented: $showPicker, selection: $pickerItems)
        .onChange(of: pickerItems) { _, items in
            guard !items.isEmpty else { return }
            stage(items)
        }
        .sheet(isPresented: $showCamera) {
            CameraCapture { data in
                if let data { stagePasted([data]) }
            }
            .ignoresSafeArea()
        }
        .sheet(isPresented: $showDocumentPicker) {
            DocumentFilePicker { urls in
                stagePickedURLs(urls)
            }
        }
        .sheet(item: $attachmentEdit, onDismiss: releaseAttachmentLease) { edit in
            QueuedImageEditor(draft: edit.draft, deviceId: queueImageDeviceId) { draft in
                await commitAttachments(draft, lease: edit.lease)
            }
        }
        .task(id: attachmentLease?.leaseId) {
            guard let lease = attachmentLease else { return }
            while !Task.isCancelled, attachmentLease?.leaseId == lease.leaseId {
                try? await Task.sleep(for: .seconds(20))
                guard !Task.isCancelled, attachmentLease?.leaseId == lease.leaseId else { return }
                _ = await store.renewQueuedEdit(lease)
            }
        }
        .sheet(isPresented: $showModelPicker) { modelPicker }
        .sheet(isPresented: $showVoiceMode) {
            VoiceSessionSheet(store: store, chat: chat, runLive: runLive)
        }
        .sheet(isPresented: $showWrite) {
            WriteSheet(
                text: $text,
                attachmentDraft: attachmentDraft,
                sendLabel: editingQueuedId != nil ? "Save queued message"
                    : (runLive ? "Queue message" : "Send message"),
                busy: uploading || queueEditBusy || attachmentDraft.loading,
                onSend: send,
                onPasteImages: { stagePasted($0) },
                pickerItems: $pickerItems
            ) {
                ComposerChip(label: currentModel.label, badgeHarness: harness) {
                    showWriteModelPicker = true
                }
            }
            .sheet(isPresented: $showWriteModelPicker) { modelPicker }
        }
        .sheet(isPresented: $showTraitPicker) {
            TraitPickerSheet(
                reasoning: Binding(
                    get: { currentReasoning },
                    set: { writeConfig(model: chat.config?.model, reasoning: $0) }
                ),
                levels: currentModel.reasoningLevels,
                modelLabel: currentModel.label,
                onOpenModelPicker: {
                    showTraitPicker = false
                    Task { @MainActor in
                        try? await Task.sleep(nanoseconds: 180_000_000)
                        showModelPicker = true
                    }
                }
            )
        }
        .sheet(item: $showOptionPicker) { option in
            ModelOptionPickerSheet(option: option, choiceId: Binding(
                get: { currentChoice(for: option).id },
                set: { writeOption(option: option, choiceId: $0) }
            ))
        }
        .task(id: "\(catalogKey)|\(model.deviceOnline(chat.deviceId))|\(catalogRetry)") {
            let source = catalogKey
            let ownerHarness = harness
            if catalogSource != source {
                catalogs = [:]
                catalogConfirmed = false
                catalogSource = source
                if let cached = DocDisk.loadModels(deviceId: chat.deviceId, harness: ownerHarness), !cached.isEmpty {
                    catalogs[ownerHarness] = cached
                }
            }
            // Same-host refresh/reconnect keeps real rows visible. Failure
            // must not blank good in-memory metadata if the disk cache failed.
            catalogsLoading = true
            let catalog = await model.listModels(deviceId: chat.deviceId, harness: ownerHarness)
            guard !Task.isCancelled, catalogSource == source, catalogKey == source else { return }
            if catalog.isLive || catalogs[ownerHarness]?.isEmpty != false {
                catalogs[ownerHarness] = catalog.items
            }
            if catalog.isLive { catalogConfirmed = true }
            catalogsLoading = false
        }
        .task(id: queueSteeringTarget) {
            queueSteeringConfirmedFor = nil
            guard let target = queueSteeringTarget, !isQueueSteeringDemo else { return }
            let catalog = await model.listHarnesses(deviceId: chat.deviceId)
            guard !Task.isCancelled, queueSteeringTarget == target, catalog.isLive,
                  catalog.items.first(where: { $0.id == harness })?.midTurnSteering == true else { return }
            queueSteeringConfirmedFor = target
        }
        .task(id: queueEdit?.terminal == true ? nil : queueEditLease?.leaseId) {
            guard let lease = queueEditLease, queueEdit?.terminal != true, model.demo == nil else { return }
            while !Task.isCancelled, queueEditLease?.leaseId == lease.leaseId {
                try? await Task.sleep(for: .seconds(20))
                guard !Task.isCancelled else { return }
                if !(await store.renewQueuedEdit(lease)) {
                    uploadError = "Edit protection may have expired — review before sending."
                }
            }
        }
        // A queued row being retyped is not the draft: the draft stays as it was until the edit ends.
        // DraftStore also carries the text across a foldable opening or closing, which rebuilds the session.
        .onChange(of: text) { _, new in
            if editingQueuedId == nil { DraftStore.save(new, for: DraftStore.chatKey(chat.id)) }
        }
        .onChange(of: uploading || queueEditBusy, initial: true) { _, blocked in
            attachmentDraft.enabled = !blocked
        }
        .onChange(of: ObjectIdentifier(attachmentDraft)) { _, _ in
            attachmentDraft.enabled = !uploading && !queueEditBusy
        }
        .onAppear {
            attachmentDraft.enabled = !uploading && !queueEditBusy
            queueEditorVisible = true
            if model.launchSheet == "config" {
                model.launchSheet = nil
                showModelPicker = true
            } else if model.launchSheet == "reasoning" {
                model.launchSheet = nil
                showTraitPicker = true
            } else if model.launchSheet == "write" {
                model.launchSheet = nil
                showWrite = true
            }
        }
        .onDisappear {
            attachmentDraft.enabled = false
            attachmentDraft.targeted = false
            queueEditorVisible = false
            releaseAttachmentLease()
            guard let lease = queueEditLease else { return }
            text = queueEdit?.originalDraft ?? ""
            attachments = queueEdit?.originalImages ?? []
            queueEdit = nil
            queueEditBusy = false
            guard model.demo == nil else { return }
            Task { _ = await store.finishQueuedEdit(lease, action: "cancel") }
        }
    }

    /// The model picker, from the composer's chip or the Write page's.
    private var modelPicker: some View {
        ModelPickerSheet(
            harness: .constant(harness),
            modelId: Binding(
                get: { currentModel.id },
                set: { writeConfig(model: $0, reasoning: chat.config?.reasoning) }
            ),
            reasoning: Binding(
                get: { chat.config?.reasoning },
                set: { writeConfig(model: chat.config?.model, reasoning: $0) }
            ),
            lockedHarness: true,
            catalogs: isChat ? [harness: models] : scopedCatalogs,
            catalogsLoading: catalogsLoading || catalogSource != catalogKey,
            onRetry: { catalogRetry += 1 }
        )
    }

    /// Merge a model/effort change into the chat's config row (LWW; the host
    /// picks it up on the next run dispatch). Compatible model options survive
    /// edits; changing model prunes traits the destination does not advertise.
    private func writeConfig(model newModel: String?, reasoning newReasoning: String?) {
        var config = chat.config ?? ChatConfig(harness: harness, model: nil,
                                               reasoning: nil, sandbox: "workspace-write")
        let changedModel = newModel != nil && newModel != config.model
        config.model = newModel
        config.reasoning = newReasoning
        if changedModel, let newModel,
           let target = models.first(where: { $0.id == newModel }) {
            var compatible: [String: JSONValue] = [:]
            for option in target.options {
                guard let selected = config.modelOptions[option.id]?.stringValue,
                      selected != option.defaultChoice,
                      option.choices.contains(where: { $0.id == selected }) else { continue }
                compatible[option.id] = .string(selected)
            }
            config.modelOptions = compatible
        }
        model.setChatConfig(chatId: chat.id, config: config)
    }

    private func writeOption(option: ModelOptionInfo, choiceId: String) {
        var config = chat.config ?? ChatConfig(harness: harness, model: currentModel.id,
                                               reasoning: currentReasoning,
                                               sandbox: "workspace-write")
        if choiceId == option.defaultChoice {
            config.modelOptions.removeValue(forKey: option.id)
        } else {
            config.modelOptions[option.id] = .string(choiceId)
        }
        model.setChatConfig(chatId: chat.id, config: config)
    }

    /// Load picked photos into staged attachments (HEIC transcodes to JPEG;
    /// unsupported/oversized picks surface as an error line).
    private func stage(_ items: [PickedPhoto]) {
        Task { @MainActor in
            uploadError = nil
            await attachmentDraft.stagePhotos(items)
            pickerItems = []
        }
    }

    private func stagePasted(_ images: [Data]) {
        guard attachmentDraft.canImport else { return }
        attachmentDraft.error = nil
        let (staged, failed) = StagedAttachment.stage(images: images)
        attachments.append(contentsOf: staged)
        AttachSound.play(added: staged.count)
        uploadError = StagedAttachment.failureMessage(failed)
    }

    private var activeMention: (range: NSRange, query: String)? {
        guard editingQueuedId == nil else { return nil }
        let cursor = editor.view?.selectedRange.location ?? text.utf16.count
        return MentionIndex.activeQuery(in: text, cursor: cursor)
    }

    private func applyMention(_ file: WorkspaceFileCandidate, replacing range: NSRange) {
        let token = mentionIndex.token(for: file)
        let ns = text as NSString
        guard range.location + range.length <= ns.length else { return }
        let replacement = "\(token) "
        let updated = ns.replacingCharacters(in: range, with: replacement)
        let newCursor = range.location + (replacement as NSString).length
        text = updated
        editor.apply(text: updated)
        editor.view?.selectedRange = NSRange(location: newCursor, length: 0)
    }

    private func handleAttachSource(_ source: ComposerAttachSource) {
        switch source {
        case .photoLibrary:
            showPicker = true
        case .camera:
            if CameraCapture.isAvailable { showCamera = true }
        case .file:
            showDocumentPicker = true
        case .pasteImage:
            let images = ComposerTextView.imageData(from: UIPasteboard.general)
            if !images.isEmpty {
                stagePasted(images)
            }
        }
    }

    private func stagePickedURLs(_ urls: [URL]) {
        guard !urls.isEmpty else { return }
        uploadError = nil
        let classified = PickedAttachmentClassifier.classify(urls: urls)
        var addedCount = 0
        if !classified.images.isEmpty, attachmentDraft.canImport {
            attachments.append(contentsOf: classified.images)
            addedCount += classified.images.count
        }
        if !classified.files.isEmpty {
            fileAttachments.append(contentsOf: classified.files)
            addedCount += classified.files.count
        }
        if addedCount > 0 {
            AttachSound.play(added: addedCount)
        }
        if classified.failedCount > 0 {
            uploadError = StagedAttachment.failureMessage(classified.failedCount)
        }
    }

    /// Retype a queued message in the composer. Whatever was already in the box
    /// steps aside rather than being lost.
    @MainActor
    private func beginQueueEdit(_ item: QueuedMessage) async {
        guard editingQueuedId == nil, !queueEditBusy, !attachmentDraft.loading else { return }
        let result: QueueEditStartResult
        if model.demo != nil {
            // No host in demo mode; the edit writes the local row.
            result = .acquired(QueueEditLease(rowId: item.id, leaseId: "demo", text: item.text,
                                              baseTextHash: "", expiresAtMs: .max,
                                              attachments: item.attachments))
        } else {
            guard model.hostSupportsQueueEditLease(chat) else {
                uploadError = "Update the chat host to edit queued messages safely."
                return
            }
            queueEditBusy = true
            result = await store.beginQueuedEdit(id: item.id, instanceId: queueEditInstanceId)
            queueEditBusy = false
        }
        switch result {
        case .acquired(let lease):
            guard queueEditorVisible else {
                // Navigation won the race with the host ACK. Release the
                // newly acquired lease instead of leaving a ghost editor.
                if model.demo == nil { _ = await store.finishQueuedEdit(lease, action: "cancel") }
                return
            }
            let rowAttachments = lease.attachments ?? item.attachments
            queueEdit = QueueComposerEdit(lease: lease, originalDraft: text,
                                          hasAttachments: !rowAttachments.isEmpty,
                                          rowAttachments: rowAttachments,
                                          originalImages: attachments)
            attachments = []
            text = MessageQueue.visibleText(lease.text, attachments: item.attachments)
            uploadError = nil
        case .locked:
            uploadError = "That queued message is being edited on another device."
        case .missing:
            uploadError = "That queued message is no longer available."
        case .unavailable:
            uploadError = "Connect to the chat host to edit this message."
        }
    }

    /// Where the queue's committed images live: the chat's host.
    private var queueImageDeviceId: String { store.hostDeviceId ?? store.deviceId }

    /// Open the Attachments editor on a queued row. The host holds the row
    /// back from delivery under the same protected-edit lease a text edit
    /// takes, so adding an image never sends it early.
    @MainActor
    private func beginAttachmentEdit(_ item: QueuedMessage) async {
        guard editingQueuedId == nil, attachmentEdit == nil, !queueEditBusy else { return }
        if model.demo != nil {
            // No host in demo mode; the editor writes the local row.
            attachmentEdit = QueuedAttachmentEdit(lease: nil, draft: QueuedAttachmentDraft(row: item))
            return
        }
        guard model.hostSupportsQueueEditLease(chat) else {
            uploadError = "Update the chat host to edit queued messages safely."
            return
        }
        queueEditBusy = true
        let result = await store.beginQueuedEdit(id: item.id, instanceId: queueEditInstanceId)
        queueEditBusy = false
        switch result {
        case .acquired(let lease):
            guard queueEditorVisible else {
                _ = await store.finishQueuedEdit(lease, action: "cancel")
                return
            }
            var row = item
            row.attachments = lease.attachments ?? item.attachments
            attachmentLease = lease
            attachmentEdit = QueuedAttachmentEdit(
                lease: lease, draft: QueuedAttachmentDraft(row: row, leasedText: lease.text))
            uploadError = nil
        case .locked:
            uploadError = "That queued message is being edited on another device."
        case .missing:
            uploadError = "That queued message is no longer available."
        case .unavailable:
            uploadError = "Connect to the chat host to edit this message."
        }
    }

    /// Upload the new images to the host, then commit the row's attachment
    /// list through `FinishQueuedMessageEdit`, as the desktop does. Returns
    /// the error to show in the editor, or nil once saved.
    @MainActor
    private func commitAttachments(_ draft: QueuedAttachmentDraft,
                                   lease: QueueEditLease?) async -> String? {
        guard let text = draft.commitText else { return "A queued message needs text or an image." }
        let deviceId = queueImageDeviceId
        var uploaded: [String: String] = [:]
        guard let lease else {
            // Demo: stand-in paths, seeded so the row previews them.
            for staged in draft.pendingUploads {
                let path = "/demo/queued/\(staged.name)"
                AttachmentImageCache.shared.seed(deviceId: deviceId, path: path,
                                                 name: staged.name, data: staged.data)
                uploaded[staged.id] = path
            }
            guard let paths = draft.committedPaths(uploaded: uploaded),
                  store.applyQueuedAttachmentsLocally(id: draft.rowId, text: text, attachments: paths)
            else { return "That queued message is no longer available." }
            attachmentEdit = nil
            return nil
        }
        do {
            for staged in draft.pendingUploads {
                let path = try await store.uploadAttachment(name: staged.name, data: staged.data)
                AttachmentImageCache.shared.seed(deviceId: deviceId, path: path,
                                                 name: staged.name, data: staged.data)
                uploaded[staged.id] = path
            }
        } catch {
            return "Attachment upload failed — \(error.localizedDescription)"
        }
        guard let params = draft.finishParams(chatId: store.chatId, lease: lease, uploaded: uploaded) else {
            return "Couldn't save the attachments."
        }
        switch await store.finishQueuedEdit(lease, params: params) {
        case .finished:
            attachmentLease = nil
            attachmentEdit = nil
            return nil
        case .conflict:
            return "This message changed on another device. Close and try again."
        case .missing:
            attachmentLease = nil
            return "That queued message is no longer available."
        case .lost:
            attachmentLease = nil
            return "Edit protection changed. Close and try again."
        case .unavailable:
            return "Couldn't save the attachments. Check the connection to the chat host."
        }
    }

    /// The editor closed without saving: let the row go as it was.
    private func releaseAttachmentLease() {
        attachmentEdit = nil
        guard let lease = attachmentLease else { return }
        attachmentLease = nil
        Task { _ = await store.finishQueuedEdit(lease, action: "cancel") }
    }

    @MainActor
    private func cancelQueueEdit() async {
        guard let lease = queueEditLease, !queueEditBusy else { return }
        guard model.demo == nil else { return finishLocalQueueEdit(.finished, failure: "") }
        queueEditBusy = true
        let result = await store.finishQueuedEdit(lease, action: "cancel")
        queueEditBusy = false
        finishLocalQueueEdit(result, failure: "Couldn't cancel the protected edit.")
    }

    @MainActor
    private func commitQueueEdit() async {
        guard let lease = queueEditLease, let edit = queueEdit, !queueEditBusy else { return }
        let added = attachments
        let edited = edit.textToCommit(text, addingImages: !added.isEmpty)
        queueEditBusy = true
        defer { queueEditBusy = false }
        // Images attached while retyping upload to the host first, then ride
        // on the commit after the row's own.
        let deviceId = queueImageDeviceId
        var uploaded: [String] = []
        for staged in added {
            let path: String
            if model.demo != nil {
                path = "/demo/queued/\(staged.name)"
            } else {
                do {
                    path = try await store.uploadAttachment(name: staged.name, data: staged.data)
                } catch {
                    uploadError = "Attachment upload failed — \(error.localizedDescription)"
                    return
                }
            }
            AttachmentImageCache.shared.seed(deviceId: deviceId, path: path,
                                             name: staged.name, data: staged.data)
            uploaded.append(path)
        }
        let paths = edit.attachmentsToCommit(uploaded: uploaded)
        let result: QueueEditFinishResult
        if model.demo != nil {
            let saved = store.applyQueuedAttachmentsLocally(
                id: lease.rowId, text: edited ?? lease.text,
                attachments: paths ?? edit.rowAttachments)
            result = saved ? .finished : .missing
        } else if let edited {
            result = await store.finishQueuedEdit(lease, params: SessionStore.finishQueuedEditParams(
                chatId: store.chatId, lease: lease, action: "commit", text: edited, attachments: paths))
        } else {
            result = await store.finishQueuedEdit(lease, action: "discard")
        }
        finishLocalQueueEdit(result, failure: "Couldn't save the protected edit.")
    }

    @MainActor
    private func finishLocalQueueEdit(_ result: QueueEditFinishResult, failure: String) {
        queueEdit?.receive(result)
        switch result {
        case .finished:
            text = queueEdit?.originalDraft ?? ""
            attachments = queueEdit?.originalImages ?? []
            queueEdit = nil
            uploadError = nil
        case .conflict:
            uploadError = "This message changed on another device; your edit is still here."
        case .missing:
            uploadError = "Message removed. Stop editing to copy your text and restore your draft."
        case .lost:
            uploadError = "Edit protection changed. Stop editing to copy your text and restore your draft."
        case .unavailable:
            uploadError = failure
        }
    }

    private func send() {
        guard !attachmentDraft.loading else { return }
        // Editing a queued row: the button saves that row rather than sending
        // anything new.
        if editingQueuedId != nil {
            Task { await commitQueueEdit() }
            return
        }
        let submittedText = text
        let rawPrompt = submittedText.trimmingCharacters(in: .whitespacesAndNewlines)
        let prompt = mentionIndex.encode(rawPrompt)
        let staged = attachments
        let stagedFiles = fileAttachments
        guard !runLive || model.hostSupportsMessageQueue(chat, attachments: !staged.isEmpty) else {
            uploadError = "Update the chat's engine to queue messages during a response."
            return
        }
        guard !prompt.isEmpty || !staged.isEmpty || !stagedFiles.isEmpty else { return }

        if staged.isEmpty && stagedFiles.isEmpty {
            Perf.measure(PerfSpan.sendApply) { deliver(content: prompt, paths: []) }
            mentionIndex.clear()
            clearDraft(matching: submittedText)
            return
        }
        if stagedFiles.isEmpty
            && model.hostSupportsQueuedAttachments(chat)
            && !(runLive && model.hostSupportsMessageQueue(chat, attachments: true)) {
            // Queued flow (host ≥ 0.2.12): the send is a durable local write
            // NOW — pending:// refs in the doc, bytes escorted afterwards
            // with retry-forever — so an image send survives a dead link
            // exactly like a text send does.
            let transfers = staged.map {
                AttachmentTransfer(uploadId: UUID().uuidString.lowercased(),
                                   name: $0.name, data: $0.data)
            }
            for (transfer, att) in zip(transfers, staged) {
                // Seed under the pending ref — the echo's thumbnail renders
                // from local bytes while the upload crosses the relay.
                AttachmentImageCache.shared.seed(
                    deviceId: chat.deviceId,
                    path: UploadStash.pendingRef(uploadId: transfer.uploadId, name: transfer.name),
                    name: att.name, data: att.data)
            }
            store.sendWithTransfers(prompt: prompt, chat: chat, live: runLive,
                                    transfers: transfers)
            attachments = []
            mentionIndex.clear()
            clearDraft(matching: submittedText)
            return
        }
        // Upload non-image files (and/or legacy images) to the host via chunked
        // upload first, then compose the file + image trailers.
        uploading = true
        uploadError = nil
        uploadProgress = 0
        let progressBinding = $uploadProgress
        Task { @MainActor in
            defer {
                uploading = false
                uploadProgress = nil
            }
            do {
                let total = stagedFiles.count + staged.count
                var completed = 0
                var filePaths: [String] = []
                for file in stagedFiles {
                    let path: String
                    if model.demo != nil {
                        path = "/demo/files/\(file.name)"
                    } else {
                        let baseIndex = completed
                        path = try await store.uploadAttachment(name: file.name, data: file.data) { fraction in
                            progressBinding.wrappedValue = (Double(baseIndex) + fraction) / Double(max(total, 1))
                        }
                    }
                    filePaths.append(path)
                    completed += 1
                    progressBinding.wrappedValue = Double(completed) / Double(max(total, 1))
                }

                var imagePaths: [String] = []
                for att in staged {
                    let path: String
                    if model.demo != nil {
                        path = "/demo/images/\(att.name)"
                    } else {
                        let baseIndex = completed
                        path = try await store.uploadAttachment(name: att.name, data: att.data) { fraction in
                            progressBinding.wrappedValue = (Double(baseIndex) + fraction) / Double(max(total, 1))
                        }
                    }
                    // Seed the cache so our own bubble renders from local
                    // bytes instead of a round-trip.
                    AttachmentImageCache.shared.seed(deviceId: chat.deviceId, path: path,
                                                     name: att.name, data: att.data)
                    imagePaths.append(path)
                    completed += 1
                    progressBinding.wrappedValue = Double(completed) / Double(max(total, 1))
                }

                var content = prompt
                if !filePaths.isEmpty {
                    content = withFileAttachments(text: content, paths: filePaths)
                }
                if !imagePaths.isEmpty {
                    content = withAttachments(text: content, paths: imagePaths)
                }
                deliver(content: content, paths: imagePaths)
                attachments = []
                fileAttachments = []
                mentionIndex.clear()
                clearDraft(matching: submittedText)
            } catch {
                uploadError = "Attachment upload failed — \(error.localizedDescription)"
            }
        }
    }

    private var effectiveSteersNow: Bool {
        steerOverride ?? MessageQueue.defaultSteersNow(harness: harness, model: currentModel.id)
    }

    private func deliver(content: String, paths: [String]) {
        // Active-turn messages steer into the live turn on Codex / GPT-6.0+ or
        // when toggled to Steer, and wait in the queue otherwise (#787).
        if runLive {
            let queueText = model.hostSupportsCleanQueueAttachmentText(chat)
                ? MessageQueue.visibleText(content, attachments: paths)
                : content
            store.enqueueMessage(text: queueText, attachments: paths, holdForTurnEnd: !effectiveSteersNow)
        } else {
            store.sendRun(prompt: content, chat: chat, attachments: paths)
        }
    }

    private var isQueueSteeringDemo: Bool {
        model.demo != nil && ProcessInfo.processInfo.arguments.contains("-demo-queue-steering")
    }

    private var supportsQueueActions: Bool {
        isQueueSteeringDemo || model.workspace?.deviceSupports(chat.deviceId, EngineCapability.messageQueueActionsV1) == true
    }

    private var queueSteeringTarget: String? {
        guard runLive, !store.queue.isEmpty, supportsQueueActions,
              model.deviceOnline(chat.deviceId) else { return nil }
        return catalogKey
    }

    private var supportsQueuedSteering: Bool {
        guard let target = queueSteeringTarget else { return false }
        return isQueueSteeringDemo || queueSteeringConfirmedFor == target
    }

    private func advanceQueue() {
        guard editingQueuedId == nil, !queueEditBusy, !uploading,
              let head = store.queue.first,
              let action = MessageQueue.primaryAction(
                for: head,
                supportsActions: supportsQueueActions,
                pending: store.queueActionsPending.contains(head.id)) else { return }
        performQueueAction(head, action)
    }

    private func performQueueAction(_ item: QueuedMessage, _ action: QueueAction) {
        guard supportsQueueActions, !queueEditBusy, !isQueueSteeringDemo else { return }
        if action == .steer {
            guard supportsQueuedSteering, editingQueuedId == nil, attachmentEdit == nil else { return }
        }
        uploadError = nil
        // Discard while the lease still blocks delivery; cancelling it first
        // would open a window in which the host could send the old text.
        if action == .remove, editingQueuedId == item.id, let lease = queueEditLease {
            queueEditBusy = true
            Task { @MainActor in
                let result = await store.finishQueuedEdit(lease, action: "discard")
                queueEditBusy = false
                finishLocalQueueEdit(result, failure: "Couldn't remove the protected message.")
            }
            return
        }
        Task { await store.performQueueAction(id: item.id, action: action) }
    }

    private func clearDraft(matching submittedText: String) {
        // A legacy attachment upload can finish after the user edits the draft.
        guard text == submittedText else { return }
        text = ""
    }
}

// MARK: - Question panel (composer.rs Wizard)

struct QuestionPanel: View {
    @AppStorage(DuoChat.foldableKey) private var duoChat = false
    @Environment(AppModel.self) private var model: AppModel?
    let requestId: String
    let questions: [UserInputQuestion]
    let respond: (String, [UserInputAnswer]) -> Void
    var onDismiss: (() -> Void)? = nil

    @State private var page = 0
    @State private var picked: [String: Set<String>] = [:]  // questionId → labels
    @State private var typed: [String: String] = [:]
    @State private var autoAdvanceTask: Task<Void, Never>?
    @State private var promptHeight: CGFloat = 0
    @State private var dismissed = false
    @State private var submittedSummary: [(header: String, labels: [String])]?
    @FocusState private var typing: Bool
    @Environment(\.verticalSizeClass) private var verticalSizeClass

    /// The question and its options scroll inside this height, so a long
    /// question leaves the transcript above it readable and keeps the answer
    /// field and Submit on screen.
    private var promptCap: CGFloat { verticalSizeClass == .compact ? 120 : 300 }

    var body: some View {
        // `questions[min(page, count - 1)]` traps on an empty list (count - 1
        // is -1). A request whose questions fail to decode reaches here empty,
        // so this crashed the app on any session holding one.
        if questions.isEmpty {
            EmptyView()
        } else if let submittedSummary {
            answeredSummaryCard(submittedSummary)
        } else if dismissed {
            dismissedCard
        } else {
            panel(for: questions[min(max(page, 0), questions.count - 1)])
        }
    }

    private func answeredSummaryCard(_ summary: [(header: String, labels: [String])]) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: "checkmark.circle.fill")
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(Theme.accent)
                Text("Answered")
                    .font(Theme.sans(13, weight: .semibold))
                    .foregroundStyle(Theme.text)
                Spacer()
            }
            ForEach(Array(summary.enumerated()), id: \.offset) { _, item in
                HStack(alignment: .top, spacing: 6) {
                    Text(item.header)
                        .font(Theme.sans(11.5, weight: .medium))
                        .foregroundStyle(Theme.textMuted)
                    Text(item.labels.joined(separator: ", "))
                        .font(Theme.sans(12))
                        .foregroundStyle(Theme.text)
                        .lineLimit(2)
                }
            }
        }
        .padding(14)
        .modifier(SolidOrGlass(solid: duoChat, shape: RoundedRectangle(cornerRadius: 22)))
        .overlay(RoundedRectangle(cornerRadius: 22).strokeBorder(hairline(0.05), lineWidth: 1))
        .padding(.horizontal, 12)
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier("question-answered-summary")
        .transition(.opacity)
    }

    private var dismissedCard: some View {
        HStack(spacing: 8) {
            Image(systemName: "xmark.circle")
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(Theme.textMuted)
            Text("Question dismissed")
                .font(Theme.sans(12.5, weight: .medium))
                .foregroundStyle(Theme.textMuted)
            Spacer()
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .modifier(SolidOrGlass(solid: duoChat, shape: RoundedRectangle(cornerRadius: 22)))
        .overlay(RoundedRectangle(cornerRadius: 22).strokeBorder(hairline(0.05), lineWidth: 1))
        .padding(.horizontal, 12)
        .accessibilityIdentifier("question-dismissed-summary")
        .transition(.opacity)
    }

    private func panel(for question: UserInputQuestion) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Text(question.header.uppercased())
                    .font(Theme.sans(10.5, weight: .medium))
                    .kerning(1)
                    .foregroundStyle(Theme.textMuted.opacity(0.6))
                Spacer()
                if questions.count > 1 {
                    Text("\(page + 1)/\(questions.count)")
                        .font(Theme.sans(10))
                        .foregroundStyle(Theme.textMuted)
                        .padding(.horizontal, 6)
                        .frame(height: 20)
                        .background(ink(0.06), in: RoundedRectangle(cornerRadius: 6))
                }
                Button {
                    dismissQuestion()
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(Theme.textMuted)
                        .frame(width: 26, height: 26)
                        .background(ink(0.06), in: Circle())
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Dismiss question")
                .accessibilityIdentifier("question-dismiss")
            }

            ScrollView {
                prompt(for: question)
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { promptHeight = $0 }
            }
            .id(page)
            .scrollBounceBehavior(.basedOnSize)
            .frame(height: min(max(promptHeight, 1), promptCap))

            VStack(alignment: .leading, spacing: 6) {
                Rectangle().fill(hairline(0.06)).frame(height: 1)
                TextField("Or type your own answer", text: Binding(
                    get: { typed[question.id] ?? "" },
                    set: { typed[question.id] = $0 }
                ))
                .focused($typing)
                .onSubmit { advance() }
                .font(Theme.sans(13))
                .foregroundStyle(Theme.text)
                .padding(.top, 6)
            }

            HStack {
                if page > 0 {
                    Button("Back") {
                        page -= 1
                    }
                    .font(Theme.sans(13, weight: .medium))
                    .foregroundStyle(Theme.textMuted)
                }
                Spacer()
                Button(page < questions.count - 1 ? "Next" : "Submit") {
                    advance()
                }
                .font(Theme.sans(13, weight: .medium))
                .foregroundStyle(Theme.bg)
                .padding(.horizontal, 16)
                .frame(height: 34)
                .background(Theme.text, in: Capsule())
                .opacity(canAdvance(question) ? 1 : 0.4)
                .disabled(!canAdvance(question))
            }
        }
        .padding(16)
        // On a Duo the answer bar is solid: glass is kept for the status pill and the switchers.
        .modifier(SolidOrGlass(solid: duoChat, shape: RoundedRectangle(cornerRadius: 26)))
        .overlay(RoundedRectangle(cornerRadius: 26).strokeBorder(hairline(0.05), lineWidth: 1))
        .padding(.horizontal, 12)
        .transition(.opacity)
    }

    /// Question text and options: the part that scrolls.
    private func prompt(for question: UserInputQuestion) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(question.question)
                .font(Theme.sans(15, weight: .medium))
                .foregroundStyle(Theme.text)
                .fixedSize(horizontal: false, vertical: true)

            if question.multiSelect == true {
                Text("Select one or more options.")
                    .font(Theme.sans(12))
                    .foregroundStyle(Theme.textMuted)
            }

            VStack(spacing: 4) {
                ForEach(Array(question.options.enumerated()), id: \.offset) { ix, option in
                    optionRow(question: question, ix: ix, option: option)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func optionRow(question: UserInputQuestion, ix: Int, option: String) -> some View {
        let isPicked = (typed[question.id] ?? "").isEmpty
            && picked[question.id, default: []].contains(option)
        return Button {
            pick(question: question, option: option)
        } label: {
            HStack(spacing: 10) {
                VStack(alignment: .leading, spacing: 2) {
                    Text(option)
                        .font(Theme.sans(13.5, weight: .medium))
                        .foregroundStyle(Theme.text)
                        .multilineTextAlignment(.leading)
                }
                Spacer(minLength: 0)
                if ix < 9 {
                    Text("\(ix + 1)")
                        .font(Theme.sans(11))
                        .foregroundStyle(Theme.textMuted)
                        .frame(width: 22, height: 22)
                        .background(ink(0.06), in: RoundedRectangle(cornerRadius: 6))
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .background(isPicked ? ink(0.09) : ink(0.025),
                        in: RoundedRectangle(cornerRadius: 12))
            .overlay(RoundedRectangle(cornerRadius: 12)
                .strokeBorder(isPicked ? ink(0.16) : .clear, lineWidth: 1))
        }
        .buttonStyle(.plain)
    }

    private func pick(question: UserInputQuestion, option: String) {
        typed[question.id] = nil
        if question.multiSelect == true {
            var set = picked[question.id, default: []]
            if set.contains(option) { set.remove(option) } else { set.insert(option) }
            picked[question.id] = set
        } else {
            picked[question.id] = [option]
            // Single-select auto-advances after 220ms (AUTO_ADVANCE_MS).
            autoAdvanceTask?.cancel()
            autoAdvanceTask = Task {
                try? await Task.sleep(nanoseconds: 220_000_000)
                guard !Task.isCancelled else { return }
                advance()
            }
        }
    }

    private func canAdvance(_ question: UserInputQuestion) -> Bool {
        !(typed[question.id] ?? "").isEmpty || !picked[question.id, default: []].isEmpty
    }

    private func dismissQuestion() {
        autoAdvanceTask?.cancel()
        typing = false
        dismissed = true
        if let onDismiss {
            onDismiss()
        } else {
            model?.dismissInput(requestId: requestId)
        }
    }

    private func advance() {
        let question = questions[min(page, questions.count - 1)]
        guard canAdvance(question) else { return }
        if page < questions.count - 1 {
            page += 1
            return
        }
        let answers = questions.map { q -> UserInputAnswer in
            let typedAnswer = (typed[q.id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            if !typedAnswer.isEmpty {
                return UserInputAnswer(questionId: q.id, labels: [typedAnswer])
            }
            return UserInputAnswer(questionId: q.id, labels: Array(picked[q.id, default: []]))
        }
        submittedSummary = zip(questions, answers).map { q, ans in
            (header: q.header.isEmpty ? q.question : q.header, labels: ans.labels)
        }
        typing = false
        respond(requestId, answers)
    }
}

/// One open Attachments editor: the row's draft and, outside demo mode, the
/// lease that holds the row back from delivery while it is open.
struct QueuedAttachmentEdit: Identifiable {
    var id: String { draft.rowId }
    let lease: QueueEditLease?
    let draft: QueuedAttachmentDraft
}

/// A solid raised surface, or the regular glass.
struct SolidOrGlass<S: Shape>: ViewModifier {
    let solid: Bool
    let shape: S

    func body(content: Content) -> some View {
        if solid {
            content.background(Theme.surfaceRaised, in: shape)
        } else {
            content.glassEffect(.regular, in: shape)
        }
    }
}
