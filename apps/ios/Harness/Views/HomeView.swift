// Home — the mobile shell. The desktop sidebar collapses into one screen: a
// project pill (default "All projects") and a grouping pill sit together above
// the attention-sorted session list and scope and arrange it. Tabs-as-sessions
// don't fit a phone; close=archive becomes swipe-to-archive.

import SwiftUI

enum Route: Hashable {
    case space(String)
    case chat(String)
    case newSession(NewSessionDestination)

    // Keep existing project navigation and launch/deep-link call sites valid.
    static func newSession(spaceId: String) -> Route {
        .newSession(.project(spaceId: spaceId))
    }
}

struct HomeView: View {
    @Environment(AppModel.self) private var model
    @State private var path: [Route] = []
    @State private var showNewSpace = false
    @State private var showProjectlessDevices = false
    /// The host picker opened for a plain chat rather than a projectless session.
    @State private var hostPickerForChat = false
    @State private var showNewSessionPicker = false
    /// What the "+" picker chose; acted on once it has closed.
    @State private var pendingNewSession: NewSessionTarget?
    @State private var showSettings = false
    /// Screenshot rig (`-sheet crashreports`): Settings opens on Crash reports.
    @State private var settingsOnCrashReports = false
    @State private var showProfile = false
    /// A session whose Delete is waiting on its confirmation.
    @State private var pendingDelete: Chat?
    /// A session whose Sleep sheet is open.
    @State private var pendingSleep: Chat?
    @AppStorage(ActivitySleepRules.archiveAfterKey) private var archiveAfterDays: Int = 0
    @Environment(\.scenePhase) private var scenePhase
    private var sleepStore: SessionSleepStore { .shared }
    // "" = All. Sticky across launches; falls back to All if the space is gone.
    @AppStorage("homeSpaceFilter") private var spaceFilter: String = ""
    // Start with Time each launch; a saved grouping can hide recent sessions
    // inside collapsed projects. Project/device views are opt-in for this visit.
    /// Status by default; `-homeGroupBy none|project|device` picks another at launch.
    @State private var groupByRaw = UserDefaults.standard.string(forKey: "homeGroupBy")
        .flatMap(HomeGroupBy.init(rawValue:))?.rawValue ?? HomeGroupBy.status.rawValue
    @State private var activityWindow: HomeActivityWindow = .all
    @AppStorage(HomeUiMode.storageKey) private var uiModeRaw = HomeUiMode.zen.rawValue
    @AppStorage(HomeMovingPart.overridesStorageKey) private var uiPartOverridesRaw = ""
    @AppStorage("homeCollapsedGroups") private var collapsedGroupsRaw = ""

    private var hierarchyProfile: HomeHierarchyProfile {
        HomeHierarchyProfile.resolved(baseModeRaw: uiModeRaw, overridesRaw: uiPartOverridesRaw)
    }

    private var uiMode: HomeUiMode {
        hierarchyProfile.effectiveMode
    }

    private func sendUiEvent(_ event: HomeUiEvent) {
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        withAnimation(Motion.resort) {
            let target = HomeListControls.stepUiState(HomeUiState(mode: uiMode), event).mode
            let preset = HomeListControls.applyPreset(target)
            uiModeRaw = preset.modeRaw
            uiPartOverridesRaw = preset.overridesRaw
        }
    }
    // Not persisted: a filter left on across launches reads as lost sessions.
    @State private var searchText = ""
    @Environment(\.horizontalSizeClass) private var horizontalSizeClass
    @Environment(\.verticalSizeClass) private var verticalSizeClass

    private var selectedSpace: Space? {
        model.spaces.first { $0.id == spaceFilter }
    }

    /// The list shows only sessions outside any project.
    private var projectlessSelected: Bool { spaceFilter == HomeListControls.projectlessFilter }

    /// The scope the archived shelf follows: a project, No project, or nil for All.
    private var shelfScope: String? {
        selectedSpace?.id ?? (projectlessSelected ? HomeListControls.projectlessFilter : nil)
    }

    /// Opt-in split on iPhone (Settings > Layout): the list and the open session together when the window has
    /// room for the chosen shape; the single stack otherwise. Off by default.
    @AppStorage(PhoneSplit.storageKey) private var phoneSplitRaw = PhoneSplit.off.rawValue
    @State private var containerSize: CGSize = .zero
    /// How iPhone Duo's fold divides the window, while it is partly folded (see FoldLayout).
    @State private var fold: FoldSplit = .none
    @State private var splitSuggestion = SplitSuggestion.load()
    @State private var showSplitOffer = false
    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    /// Offer the split once there is room for it and the person is juggling sessions (see SplitSuggestion).
    private func refreshSplitOffer() {
        let context = SplitSuggestion.Context(
            mode: PhoneSplit.stored(phoneSplitRaw),
            compactWidth: horizontalSizeClass == .compact,
            size: containerSize,
            largeText: dynamicTypeSize.isAccessibilitySize)
        showSplitOffer = splitSuggestion.shouldOffer(context, now: Date().timeIntervalSince1970)
    }

    private func answerSplitOffer(tryIt: Bool) {
        if tryIt { phoneSplitRaw = PhoneSplit.auto.rawValue }
        splitSuggestion.markShown(at: Date().timeIntervalSince1970)
        splitSuggestion.save()
        showSplitOffer = false
    }

    private var phoneArrangement: PhoneSplit.Arrangement? {
        guard horizontalSizeClass == .compact else { return nil }
        return PhoneSplit.arrangement(mode: PhoneSplit.stored(phoneSplitRaw), in: containerSize)
    }

    /// iPad and other wide windows: the session list becomes a sidebar next to
    /// the open session, like the desktop. iPhone Duo's inner display does
    /// this only while folded like a book, with the columns on either side of
    /// the fold; lying flat it is the ordinary one-column app (see
    /// HomeColumns). Compact width (a phone, a foldable's cover display) keeps
    /// the single stack, unless the person turned on the phone split and the
    /// window has room for it.
    private var listBesideSession: Bool {
        // The flat Duo rig lays home out as the inner display lying flat instead (DuoChat.demoFlat).
        guard !DuoChat.demoFlat else { return false }
        return HomeColumns.listBesideSession(
            regularWidth: horizontalSizeClass == .regular,
            regularHeight: verticalSizeClass == .regular,
            phone: UIDevice.current.userInterfaceIdiom == .phone,
            fold: fold)
    }

    private var flatDuo: Bool {
        DuoChat.isFlat(phone: UIDevice.current.userInterfaceIdiom == .phone || DuoChat.demoFlat,
                       regularWidth: horizontalSizeClass == .regular,
                       regularHeight: verticalSizeClass == .regular, fold: fold)
    }

    /// Flat Duo: the session list beside an open session, off until the session's sidebar button asks for it.
    /// The inner display is about 669pt wide, so a 296pt list left the chat a cramped column; alone, the
    /// session has the whole display and its back button returns to the list.
    @AppStorage(DuoChat.flatListKey) private var flatListShown = false

    private var splitLayout: Bool { listBesideSession || phoneArrangement != nil }

    /// Wide Duo with a session open, Inspect closed and the list asked for: the session list stands beside it.
    private var flatSidebar: Bool {
        guard case .chat(let id) = path.last else { return false }
        return DuoChat.listBesideSession(flat: flatDuo, listShown: flatListShown, sessionOpen: true,
                                         inspectOpen: InspectState.of(id).open)
    }

    /// Remembered once this device shows a fold or its inner display: the session uses the Duo chat.
    @AppStorage(DuoChat.foldableKey) private var foldableDevice = false
    @State private var coverSessionsShown = false
    @State private var coverSessionSelection: String?
    @State private var coverPageSnapshot = CoverPageSnapshot()

    private var coverSessionsAvailable: Bool {
        CoverSessionDrawer.isAvailable(duo: foldableDevice,
                                        compactWidth: horizontalSizeClass == .compact, fold: fold)
    }

    private func closeCoverSessions() {
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
        withAnimation(Motion.collapse, completionCriteria: .logicallyComplete) {
            coverSessionsShown = false
        } completion: {
            if !coverSessionsShown { coverPageSnapshot.clear() }
        }
    }

    private func toggleCoverSessions() {
        if coverSessionsShown { closeCoverSessions(); return }
        UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder), to: nil, from: nil, for: nil)
        guard coverPageSnapshot.capture() else { return }
        withAnimation(Motion.collapse) { coverSessionsShown = true }
    }

    private var coverSessionsDrawer: some View {
        NavigationStack {
            CoverSessionsList(current: coverSessionSelection ?? "", close: closeCoverSessions) { id in
                withAnimation(Motion.collapse) { coverSessionSelection = id }
                closeCoverSessions()
            }
            .navigationTitle("Sessions")
            .navigationBarTitleDisplayMode(.inline)
            .toolbarBackground(.hidden, for: .navigationBar)
            .toolbar {
                ToolbarItem(placement: .topBarLeading) {
                    Button(action: closeCoverSessions) {
                        Label("Close sessions", systemImage: "xmark")
                    }
                    .accessibilityIdentifier("duo-cover-close-sessions")
                }
            }
        }
    }

    private func noteFoldable() {
        guard !foldableDevice else { return }
        if DuoChat.isFoldableWindow(phone: UIDevice.current.userInterfaceIdiom == .phone,
                                    regularWidth: horizontalSizeClass == .regular,
                                    regularHeight: verticalSizeClass == .regular, fold: fold) {
            foldableDevice = true
        }
    }

    // MARK: Laptop pose (iPhone Duo folded with the fold across)

    /// The session's composer has the keyboard, which covers the list on the lower half.
    @State private var laptopTyping = false
    /// The list brought over the upper half while the keyboard covers it.
    @State private var laptopListShown = false

    private var laptopPose: Bool {
        guard horizontalSizeClass == .regular, case .stacked = fold else { return false }
        return true
    }

    /// The header the session above the fold draws (FoldPaneHeader); nil outside laptop pose.
    private var foldPaneHeader: FoldPaneHeader? {
        guard laptopPose else { return nil }
        return FoldPaneHeader(showList: laptopTyping || laptopListShown || laptopLayout != nil ? {
            withAnimation(Motion.collapse) { laptopListShown.toggle() }
        } : nil)
    }

    /// The list over the upper half, above the keyboard. Picking a row closes it.
    private var laptopListOverlay: some View {
        NavigationStack { sidebar }
            .background(Theme.surface)
            .clipShape(RoundedRectangle(cornerRadius: 16))
            .shadow(color: .black.opacity(0.12), radius: 12, y: 4)
            .padding(8)
            .transition(.move(edge: .top).combined(with: .opacity))
            .accessibilityIdentifier("fold-list-overlay")
    }

    /// Laptop pose with a session open: the session takes both halves (watch above the fold, act below it).
    private var laptopLayout: DuoLaptopLayout? {
        guard laptopPose, case .stacked(let top, let gap) = fold, case .chat = path.last else { return nil }
        // In window coordinates: the session above it reaches up into the status bar's row.
        return DuoLaptopLayout(top: homeMinY + top, gap: gap)
    }

    /// Home's top in the window; the fold is measured from it.
    @State private var homeMinY: CGFloat = 0

    private var searchInBar: Bool {
        SessionSearchPlacement.inBar(phoneSplit: phoneArrangement != nil, fold: fold)
    }

    /// Book pose: the list column's glass toolbar sits over the top of the list, so its title starts below it.
    private var listTopMargin: CGFloat {
        if case .sideBySide = fold { return 52 }
        return 2
    }

    // MARK: Split screen (a Max-class iPhone only; see SplitScreen)

    /// The second session shown beside the first. The first is the navigation stack's own.
    @State private var secondChatId: String?
    /// Both columns from the start: on a portrait-shaped regular window (iPhone Duo's inner display, an iPad
    /// in portrait) `.automatic` hid the list behind the open session; the point of the wide window is the two
    /// side by side. The sidebar button still hides it.
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    /// Where the list's column ends, in global space: the session's rounded seam (ContentPlane).
    @State private var listColumnEdge: CGFloat = 0

    /// The session header on a Max is drawn in the pane, so the system's sidebar button is gone; this brings
    /// the list in and out.
    private func toggleList() {
        columnVisibility = columnVisibility == .all ? .detailOnly : .all
    }

    private var splitScreenAvailable: Bool {
        SplitScreen.isAvailable(horizontal: horizontalSizeClass, vertical: verticalSizeClass)
    }

    private var panes: SplitPanes {
        var primary: String?
        if case .chat(let id) = path.first { primary = id }
        return SplitPanes(primary: primary, secondary: secondChatId)
    }

    private func apply(_ next: SplitPanes) {
        path = next.primary.map { [.chat($0)] } ?? []
        secondChatId = next.secondary
    }

    /// Opens the most recently used session that is not already on screen — no picker.
    private func openBeside() {
        var next = panes
        next.add(SplitScreen.mostRecent(excluding: next.open, in: model.overviewChats))
        apply(next)
    }

    private func closePane(_ pane: SplitPanes.Pane) {
        var next = panes
        next.close(pane)
        apply(next)
    }

    private func controls(for pane: SplitPanes.Pane) -> SplitScreenControls? {
        guard splitScreenAvailable else { return nil }
        let two = secondChatId != nil
        return SplitScreenControls(openBeside: two ? nil : { openBeside() },
                                   close: two ? { closePane(pane) } : nil,
                                   toggleList: two ? nil : { toggleList() })
    }

    private var primaryStack: some View { primaryStack(lifted: false) }

    /// `lifted`: the session sits beside the list, on the lifted page (ContentPlane).
    private func primaryStack(lifted: Bool) -> some View {
        NavigationStack(path: $path) {
            SplitDetailPlaceholder()
                .environment(\.liftedPlane, lifted)
                // On each destination, not on the stack: a value set outside the stack did not reach the
                // pushed session, so its header never saw the split controls.
                .navigationDestination(for: Route.self) { route in
                    destination(route)
                        .environment(\.liftedPlane, lifted)
                        .environment(\.splitScreen, controls(for: .primary))
                        .environment(\.foldPaneHeader, foldPaneHeader)
                        .environment(\.duoLaptop, laptopLayout)
                }
        }
    }

    /// Two sessions side by side. Each is its own navigation stack at the top level — nested inside the split
    /// view's detail column they would share one navigation bar and the second pane would never appear. The
    /// list is out of the way here; closing a pane brings the split view (and its list) back.
    private func twoPanes(second: String) -> some View {
        HStack(spacing: 0) {
            primaryStack
            Rectangle().fill(Theme.textFaint.opacity(0.25)).frame(width: 0.5)
            NavigationStack {
                SessionView(chatId: second).environment(\.splitScreen, controls(for: .secondary))
            }
        }
    }

    var body: some View {
        Group {
            // Regular width (iPad, a Max in landscape) and the compact phone split never overlap: the Max's
            // two panes need regular width, the phone split compact.
            if splitScreenAvailable, let second = secondChatId {
                twoPanes(second: second)
            } else if horizontalSizeClass == .regular, case .stacked(let top, let gap) = fold {
                // iPhone Duo folded like a laptop: nothing may cross the fold, so the open session takes the
                // upper half (its composer, and the keyboard, land on the lower half) and the list the lower.
                // The keyboard covers the lower half while the session types; the list keeps its layout under
                // it (no squeeze to nothing) and can be brought over the upper half from the session header.
                VStack(spacing: 0) {
                    primaryStack
                        // The keyboard sits below the fold; it must not squeeze the session above it.
                        .ignoresSafeArea(.keyboard)
                        // An open session takes both halves (DuoLaptop); the list comes in from its header.
                        .frame(height: laptopLayout == nil ? top : nil)
                        .frame(maxHeight: laptopLayout == nil ? nil : .infinity)
                        .overlay(alignment: .top) {
                            if laptopListShown { laptopListOverlay.frame(maxHeight: top) }
                        }
                        .environment(\.foldComposerFocus) { focused in
                            laptopTyping = focused
                        }
                    if laptopLayout == nil {
                        Color.clear.frame(height: gap)
                        NavigationStack { sidebar }
                            .frame(minHeight: 0)
                    }
                }
                // Anchored to the top: the keyboard must not push the upper half down off the fold.
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .top)
                .ignoresSafeArea(.keyboard, edges: .bottom)
            } else if listBesideSession {
                // iPad, iPhone Duo folded like a book and other wide windows: the list beside the session.
                // On the fold, the list's column ends on the fold line and each side keeps its 20pt margin.
                // The session's page is lifted, its corners rounding where it meets the list (on the fold
                // line in book pose; the margin stays inside the page); with the list hidden, the edge is
                // the screen's and stays square.
                NavigationSplitView(columnVisibility: $columnVisibility) {
                    sidebar
                        .modifier(FoldColumn(fold: fold, side: .leading))
                        .onGeometryChange(for: CGFloat.self) { $0.frame(in: .global).maxX } action: {
                            listColumnEdge = $0
                        }
                } detail: {
                    primaryStack(lifted: true)
                        .modifier(FoldColumn(fold: fold, side: .trailing))
                }
                .navigationSplitViewStyle(.balanced)
                // The split view drops an overlay on its detail column, so the seam is drawn over the whole
                // split, across the part right of the list's edge.
                .overlay {
                    GeometryReader { proxy in
                        let x = listColumnEdge - proxy.frame(in: .global).minX
                        Color.clear
                            .frame(width: max(0, proxy.size.width - x))
                            .seam(.leading, chrome: Theme.surface,
                                  when: columnVisibility != .detailOnly && x > 0 && x < proxy.size.width)
                            .frame(maxWidth: .infinity, alignment: .trailing)
                    }
                }
            } else if let arrangement = phoneArrangement {
                PhoneSplitContainer(arrangement: arrangement) {
                    NavigationStack { sidebar }
                } detail: {
                    // The session is the lifted page beside the list (PhoneSplitContainer rounds the seam).
                    primaryStack(lifted: true)
                }
            } else {
                // One stack in every pose, so folding keeps the session (draft, scroll) in place. Wide (an iPhone
                // Duo lying flat), the list stands beside an open session until Inspect takes its place.
                CoverSessionDrawerContainer(available: coverSessionsAvailable,
                                            shown: coverSessionsShown, close: closeCoverSessions,
                                            snapshot: coverPageSnapshot) {
                    HStack(spacing: 0) {
                        if flatSidebar {
                            NavigationStack {
                                // A switcher beside the chat: new, settings and profile stay on the full list, and in
                                // a column this narrow the bar's buttons stood in a rail over the rows.
                                sidebar.toolbar(.hidden, for: .navigationBar)
                            }
                                // The narrow column lays the list out as a phone's.
                                .environment(\.horizontalSizeClass, .compact)
                                .frame(width: DuoV3.sidebarWidth)
                                .transition(.move(edge: .leading).combined(with: .opacity))
                                .accessibilityIdentifier("wide-sidebar")
                            Rectangle().fill(Theme.border).frame(width: 1).ignoresSafeArea()
                        }
                        NavigationStack(path: $path) {
                            sidebar
                                .navigationDestination(for: Route.self) {
                                    // iPhone Duo lying flat: the session beside the list, or chat and Inspect.
                                    destination($0)
                                    .environment(\.duoFlat, flatDuo)
                                    .environment(\.toggleFlatList, flatDuo ? {
                                        withAnimation(Motion.collapse) { flatListShown.toggle() }
                                    } : nil)
                                }
                        }
                    }
                    .environment(\.coverSessionSelection, coverSessionsAvailable ? $coverSessionSelection : nil)
                    .environment(\.coverSessionsShown, coverSessionsShown)
                    .environment(\.toggleCoverSessions, coverSessionsAvailable ? toggleCoverSessions : nil)
                    .animation(Motion.collapse, value: flatSidebar)
                } drawer: {
                    coverSessionsDrawer
                }
            }
        }
        // Laptop pose: the keyboard lands on the lower half, below the fold. The whole layout ignores it (the
        // fold is measured on the full window and the session above the fold keeps its height); otherwise the
        // window's keyboard avoidance squeezes the session into a strip under its header.
        .ignoresSafeArea(.keyboard, edges: laptopPose ? .all : [])
        .onFoldChange { next in
            // Both columns stay up in book pose: each half of the fold holds one.
            if case .sideBySide = next { columnVisibility = .all }
            withAnimation(Motion.resort) { fold = next }
            noteFoldable()
        }
        .avoidingOcclusions()
        // The keyboard must not reshape the split under the person typing (see PhoneSplit.layoutSize).
        .onGeometryChange(for: CGSize.self) { $0.size } action: {
            containerSize = PhoneSplit.layoutSize(previous: containerSize, measured: $0)
        }
        .onGeometryChange(for: CGFloat.self) { $0.frame(in: .global).minY } action: { homeMinY = $0 }
        .onChange(of: containerSize) { refreshSplitOffer() }
        .onChange(of: phoneSplitRaw) { refreshSplitOffer() }
        .onAppear {
            refreshSplitOffer()
            noteFoldable()
        }
        .onChange(of: horizontalSizeClass) { noteFoldable() }
        .environment(\.switchToSession, switchTo)
        .environment(\.openNewSession, { startNewSession(prompt: nil) })
        .onChange(of: path) { _, _ in
            // A row picked from the list over the upper half opens there; the list gets out of the way.
            if laptopListShown { withAnimation(Motion.collapse) { laptopListShown = false } }
            if coverSessionsShown { closeCoverSessions() }
        }
        .onChange(of: coverSessionsAvailable) { _, available in
            if !available { coverSessionsShown = false; coverPageSnapshot.clear() }
        }
        .onChange(of: laptopPose) { _, isLaptop in
            if !isLaptop { laptopListShown = false; laptopTyping = false }
        }
        .onChange(of: splitLayout) { _, isSplit in
            // Opening or closing a foldable swaps the stack and the split. The
            // split's detail column shows one route, a phone stack can hold
            // several. Keep the screen the user was looking at.
            if isSplit, path.count > 1, let last = path.last { path = [last] }
        }
    }

    /// The session switcher's jump: from inside a session, swap that session
    /// out instead of stacking another one behind it.
    private func switchTo(_ chatId: String) {
        if !splitLayout, !path.isEmpty, case .chat = path.last {
            path[path.count - 1] = .chat(chatId)
        } else {
            open(.chat(chatId))
        }
    }

    @ViewBuilder
    private func destination(_ route: Route) -> some View {
        Group {
            switch route {
            case .space(let id): SpaceView(spaceId: id, path: $path)
            // Compact: a pager host, so the open session swipes to its
            // neighbours. The split layout keeps its own sidebar selection.
            case .chat(let id):
                if splitLayout { SessionView(chatId: id) } else {
                    SessionPagerHost(chatId: id)
                }
            case .newSession(let destination): NewSessionView(destination: destination, path: $path)
            }
        }
        // Tap to the page it opened.
        .onAppear { Perf.shared.finishInteraction(PerfSpan.navigationOpen) }
    }

    /// Open a route from the list. In the split layout the sidebar replaces
    /// what the detail shows instead of stacking behind it.
    private func open(_ route: Route) {
        // Only opening a chat is timed, the same journey the desktop reports as conversation_load_ms.
        if case .chat = route {
            Perf.shared.startInteraction(PerfSpan.navigationOpen)
            splitSuggestion.recordOpen(at: Date().timeIntervalSince1970)
            splitSuggestion.save()
            refreshSplitOffer()
        }
        if splitScreenAvailable, case .chat(let id) = route {
            // From the list: replaces the first pane; if it is already the second the two swap.
            var next = panes
            next.openFromList(id)
            apply(next)
        } else if splitLayout || flatSidebar {
            path = [route]
        } else {
            path.append(route)
        }
    }

    /// `path` for sidebar children that push by appending (the archived shelf).
    private var sidebarPath: Binding<[Route]> {
        Binding(get: { path }, set: { newPath in
            if splitLayout, newPath.count > path.count, let route = newPath.last {
                path = [route]
            } else {
                path = newPath
            }
        })
    }

    /// The session the detail column shows, for the sidebar's selection wash.
    private var selectedChatId: String? {
        guard splitLayout || flatSidebar, case .chat(let id) = path.last else { return nil }
        return id
    }

    private var sidebar: some View {
        let scope = filteredScopeChats
        return ScrollViewReader { proxy in
            List {
                sessionsSection(chats: scope.active, asleepCount: scope.asleep.count, totalScoped: scope.totalScoped)
                AsleepShelf(
                    chats: scope.asleep,
                    sleepStore: sleepStore,
                    onSelect: { open(.chat($0.id)) },
                    onSleep: { pendingSleep = $0 }
                )
                // The desktop's archived shelf sits under the active list,
                // scoped by the same space filter and search.
                ArchivedSection(spaceId: shelfScope, query: searchText, path: sidebarPath)
            }
            // In a split the list shrinks as the session opens below it, and the opened row was left cut in
            // half at the divider. Once the panes settle, bring the whole row into view.
            .task(id: selectedChatId) {
                guard let id = selectedChatId else { return }
                try? await Task.sleep(for: .milliseconds(400))
                withAnimation(Motion.collapse) { proxy.scrollTo(id) }
            }
        }
        // In the phone split and in laptop pose the field sits in the pane's own bar: the floating one overlaps
        // the rows of a short pane.
        .searchable(text: $searchText,
                    placement: searchInBar ? .navigationBarDrawer(displayMode: .always) : .automatic,
                    prompt: "Search sessions")
        .sessionDeleteConfirmation(pending: $pendingDelete, onDelete: delete)
        .listStyle(.plain)
        .environment(\.defaultMinListRowHeight, 10)
        .contentMargins(.top, listTopMargin, for: .scrollContent)
        // The floating search field: the last row scrolls clear of it instead of ending underneath.
        .contentMargins(.bottom, searchInBar ? 0 : 64, for: .scrollContent)
        .scrollContentBackground(.hidden)
        .scrollEdgeEffectStyle(.soft, for: .top)
        .background(Theme.surface.ignoresSafeArea())
        .navigationTitle("CodeGraff")  // feeds the back menu; not displayed
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(removing: .title)
        .toolbar {
            // The project choice moved down beside the grouping (#419): the
            // leading side holds only the connection state, and only while
            // there is one to show, or an empty item draws an empty bubble.
            if showsConnectionStatus {
                ToolbarItem(placement: .topBarLeading) {
                    // In the bar, not the list: as a list row it appeared
                    // and vanished with the connection and shoved the
                    // content down. Degraded states are GRACED (4s of
                    // continuous raw degradation before anything shows;
                    // recovery hides instantly) and quiet — a bare
                    // grayscale spinner or dot with a faint caption, no
                    // surface, no border (shell.rs render_connection_pill).
                    if model.sessionExpired {
                        // The edge rejected the stored sign-in: say so, with the way out, instead of a
                        // quiet "connecting" that never ends.
                        Button {
                            model.signInAgain()
                        } label: {
                            HStack(spacing: 5) {
                                Circle()
                                    .fill(Theme.warning)
                                    .frame(width: 5, height: 5)
                                Text(model.signInBusy ? "Signing in…" : "Signed out — tap to sign in")
                                    .font(Theme.sans(13))
                                    .foregroundStyle(Theme.textMuted)
                            }
                        }
                        .buttonStyle(.plain)
                        .disabled(model.signInBusy)
                        .accessibilityIdentifier("session-expired")
                    } else {
                        switch model.connectivity.state {
                        case .offline:
                            HStack(spacing: 5) {
                                Circle()
                                    .fill(Theme.warning)
                                    .frame(width: 5, height: 5)
                                Text("Offline — sends are saved")
                                    .font(Theme.sans(13))
                                    .foregroundStyle(Theme.textFaint)
                            }
                            .transition(.opacity)
                        case .reconnecting:
                            HStack(spacing: 5) {
                                ProgressView()
                                    .controlSize(.mini)
                                    .tint(Theme.textMuted)
                                Text("Reconnecting…")
                                    .font(Theme.sans(13))
                                    .foregroundStyle(Theme.textFaint)
                            }
                            .transition(.opacity)
                        case .connected:
                            // Initial catch-up (within the grace): the old
                            // quiet "connecting" spinner, gone on first sync.
                            if !model.connected {
                                ProgressView()
                                    .controlSize(.mini)
                                    .tint(Theme.textMuted)
                                    .accessibilityLabel("Connecting")
                            }
                        }
                    }
                }
                .sharedBackgroundVisibility(.hidden)
            }
            ToolbarItem(placement: .topBarTrailing) {
                newButton
            }
            // Settings and the account are separate destinations: the person
            // button read as "profile", so it opens Profile, and the gear
            // opens Settings.
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    showSettings = true
                } label: {
                    Label("Settings", systemImage: "gearshape")
                }
                .fontWeight(.semibold)
                .accessibilityLabel("Settings")
                .accessibilityIdentifier("home-settings")
            }
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    showProfile = true
                } label: {
                    Label("Profile", systemImage: "person.circle")
                }
                .fontWeight(.semibold)
                .accessibilityLabel("Profile")
                .accessibilityIdentifier("home-profile")
            }
        }
        .sheet(isPresented: $showSettings) {
            SettingsView(openCrashReports: settingsOnCrashReports)
        }
        .sheet(isPresented: $showProfile) {
            ProfileView()
        }
        .sheet(isPresented: $showNewSessionPicker, onDismiss: {
            guard let target = pendingNewSession else { return }
            pendingNewSession = nil
            switch target {
            case .space(let id): open(.newSession(spaceId: id))
            case .projectless:
                hostPickerForChat = false
                showProjectlessDevices = true
            case .chat:
                hostPickerForChat = true
                showProjectlessDevices = true
            case .newSpace: showNewSpace = true
            }
        }) {
            NewSessionPickerSheet(selectedSpaceId: selectedSpace?.id) { target in
                pendingNewSession = target
            }
        }
        .sheet(isPresented: $showNewSpace) {
            NewSpaceSheet { spaceId in
                open(.space(spaceId))
            }
        }
        .sheet(isPresented: $showProjectlessDevices) {
            SessionHostPickerSheet { deviceId in
                spaceFilter = ""
                open(.newSession(hostPickerForChat ? .chat(deviceId: deviceId) : .projectless(deviceId: deviceId)))
            }
        }
        .sheet(item: $pendingSleep) { chat in
            SessionSleepSheet(chat: chat, sleepStore: sleepStore)
        }
        .task(id: model.overviewChats.map(\.id).joined()) {
            model.preloadSessions()
        }
        .task(id: sleepSweepTrigger) {
            sweepSleepAndAutoArchive()
        }
        .task {
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(30))
                guard !Task.isCancelled else { break }
                sweepSleepAndAutoArchive()
            }
        }
        .onChange(of: scenePhase) { _, phase in
            if phase == .active {
                sweepSleepAndAutoArchive()
            }
        }
        .onChange(of: model.launchRoute) { _, route in
            // A deep link while Home is already up (Live Activity tap).
            guard let route else { return }
            model.launchRoute = nil
            path = [route]
        }
        .onAppear {
            sweepSleepAndAutoArchive()
            if let route = model.launchRoute {
                model.launchRoute = nil
                // Push the whole stack atomically — appending from a child's
                // onAppear mid-transition gets dropped by NavigationStack.
                if case .space(let id) = route, model.launchSheet == "newsession" {
                    model.launchSheet = nil
                    path = [route, .newSession(spaceId: id)]
                } else {
                    path = [route]
                }
            }
            if model.launchSheet == "newspace" {
                model.launchSheet = nil
                showNewSpace = true
            } else if model.launchSheet == "settings" || model.launchSheet == "crashreports" {
                settingsOnCrashReports = model.launchSheet == "crashreports"
                model.launchSheet = nil
                showSettings = true
            } else if model.launchSheet == "profile" {
                model.launchSheet = nil
                showProfile = true
            }
        }
    }

    /// Something to say about the connection: signed out, offline,
    /// reconnecting, or the first catch-up.
    private var showsConnectionStatus: Bool {
        model.sessionExpired || model.connectivity.state != .connected || !model.connected
    }

    // MARK: List controls

    /// Which project's sessions the list shows and how it groups them, side by
    /// side above the list as a matched pair of pills (#419). The project
    /// choice used to sit alone in the nav bar as "All", the grouping alone on
    /// this row as "Time". At large text sizes the pair stacks.
    @ViewBuilder private func listControls(showsGrouping: Bool) -> some View {
        let showFilters = hierarchyProfile.showsMultiAxisFilters
        let hasProjectScope = selectedSpace != nil || projectlessSelected
        ScrollView(.horizontal, showsIndicators: false) {
            GlassEffectContainer(spacing: 5) {
                HStack(spacing: 5) {
                    if showFilters || hasProjectScope { projectMenu.fixedSize() }
                    if showFilters && showsGrouping { groupPill }
                    uiModePill
                    customizePartsMenu
                }
            }
        }
        .scrollClipDisabled()
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    /// 1-tap Experience mode switcher (`FrameSchedule.lean`: `UiMode.zen` default for
    /// a calm flat list, `UiMode.developer` for multi-level filters & git chrome).
    /// Tap once to flip instantly; hold (or tap the sliders pill beside it) to toggle individual parts.
    private var uiModePill: some View {
        Button {
            sendUiEvent(.toggleMode)
        } label: {
            HomeModeTogglePill(mode: uiMode)
        }
        .buttonStyle(.plain)
        .fixedSize()
        .contextMenu {
            HomeExperienceMenuContent(uiModeRaw: $uiModeRaw, uiPartOverridesRaw: $uiPartOverridesRaw)
        }
        .accessibilityLabel("Experience mode")
        .accessibilityValue(uiMode.label)
        .accessibilityHint("Tap to switch between Zen and Developer mode, or hold to customize individual controls")
        .accessibilityIdentifier("home-ui-mode")
    }

    /// 1-tap menu for turning individual hierarchy parts on and off independently.
    private var customizePartsMenu: some View {
        let customized = !uiPartOverridesRaw.isEmpty
        return Menu {
            HomeExperienceMenuContent(uiModeRaw: $uiModeRaw, uiPartOverridesRaw: $uiPartOverridesRaw)
        } label: {
            Image(systemName: "slider.horizontal.3")
                .font(.system(size: 13, weight: customized ? .semibold : .medium))
                .foregroundStyle(customized ? Theme.text : Theme.textMuted)
                .frame(width: Theme.chipHeight, height: Theme.chipHeight)
                .glassEffect(.regular.interactive(), in: Circle())
                .frame(minHeight: Theme.hitTarget)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .fixedSize()
        .accessibilityLabel("Customize view controls")
        .accessibilityIdentifier("home-customize-parts")
    }

    /// Scopes the session list to one project. Rows are Buttons, not a Picker:
    /// Picker menu rows drop two-Text subtitles, while Button rows map to
    /// UIAction subtitles, so each project shows its owning device ("@ mac")
    /// on the small second line without the three-line title wraps. Selection
    /// carries a checkmark in the icon slot.
    private var projectMenu: some View {
        let title = HomeListControls.scopeTitle(projectName: selectedSpace?.displayName,
                                                projectless: projectlessSelected)
        return Menu {
            Section("Show sessions from") {
                spaceMenuButton(id: "", title: HomeListControls.allProjectsTitle, subtitle: nil)
                if projectlessSelected || !HomeListControls.projectless(model.overviewChats).isEmpty {
                    spaceMenuButton(id: HomeListControls.projectlessFilter,
                                    title: HomeListControls.projectlessTitle, subtitle: nil)
                }
                ForEach(model.spaces) { space in
                    spaceMenuButton(id: space.id, title: space.displayName,
                                    subtitle: deviceTag(space))
                }
            }
            Divider()
            Button {
                showNewSpace = true
            } label: {
                Label("New space…", systemImage: "folder.badge.plus")
            }
        } label: {
            // The owning device lives on the menu rows ("@ mac"), not here.
            HomeControlPill(symbol: "folder", title: title, active: selectedSpace != nil || projectlessSelected)
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Filter by space")
        .accessibilityValue(title)
        .accessibilityHint("Chooses which project's sessions the list shows")
        .accessibilityIdentifier("space-filter")
    }

    /// Grouping as a labeled pill: one tap opens the choices, one tap picks.
    /// (It used to be a submenu at the foot of the space dropdown, under every
    /// space.)
    private var groupPill: some View {
        let grouping = HomeGroupBy(rawValue: groupByRaw) ?? .none
        let pillTitle = activityWindow == .all
            ? grouping.pillTitle
            : "\(grouping.pillTitle) · \(activityWindow.label)"
        return Menu {
            Picker(selection: $groupByRaw) {
                ForEach(HomeGroupBy.allCases) { option in
                    Label(option.label, systemImage: option.symbol).tag(option.rawValue)
                }
            } label: {
                Text("Group by")
            }
            .pickerStyle(.inline)
            Menu {
                Picker(selection: $activityWindow) {
                    ForEach(HomeActivityWindow.allCases) { option in
                        Text(option.label).tag(option)
                    }
                } label: {
                    Text("Last activity")
                }
                .pickerStyle(.inline)
            } label: {
                Label(activityWindow == .all ? "Last activity" : "Last activity: \(activityWindow.label)",
                      systemImage: "clock.arrow.circlepath")
            }
        } label: {
            HomeControlPill(symbol: grouping.symbol, title: pillTitle,
                            active: grouping != .status || activityWindow != .all)
        }
        .buttonStyle(.plain)
        .fixedSize()
        .accessibilityLabel("Group by")
        .accessibilityValue(grouping.label)
        .accessibilityHint("Chooses how the list is grouped")
        .accessibilityIdentifier("home-group-by")
    }

    private func deviceTag(_ space: Space) -> String {
        let name = model.deviceName(space.deviceId)
        // "offline" only on positive evidence; a host that is merely unconfirmed is not called gone.
        return model.hostStatus(space.deviceId) == .offline ? "@ \(name) · offline" : "@ \(name)"
    }

    private func spaceMenuButton(id: String, title: String, subtitle: String?) -> some View {
        let selected = id.isEmpty ? selectedSpace == nil && !projectlessSelected : spaceFilter == id
        return Button {
            spaceFilter = id
        } label: {
            if selected {
                Label {
                    Text(title)
                    if let subtitle { Text(subtitle) }
                } icon: {
                    Image(systemName: "checkmark")
                }
            } else {
                Text(title)
                if let subtitle { Text(subtitle) }
            }
        }
    }

    /// "+" opens a searchable picker of projects, plus a projectless session
    /// and a new space; a menu listed every project with no way to search.
    private var newButton: some View {
        Button {
            showNewSessionPicker = true
        } label: {
            // A title as well as the symbol: the bar shows the symbol, and the
            // overflow menu on a foldable's side bar needs the title.
            Label("New session", systemImage: "plus")
        }
        // A slightly heavier symbol than the bar's default; the bar gives it glass.
        .fontWeight(.semibold)
        .accessibilityLabel("New session")
        .accessibilityIdentifier("new-session")
    }

    // MARK: Sessions

    private var filteredScopeChats: (active: [Chat], asleep: [Chat], totalScoped: Int) {
        let scoped = selectedSpace.map { model.chats(in: $0.id) }
            ?? (projectlessSelected ? HomeListControls.projectless(model.overviewChats) : model.overviewChats)
        let activityFiltered = HomeActivityWindow.apply(scoped, window: activityWindow,
                                                        indicator: { model.indicator(for: $0) },
                                                        nowMs: nowMs())
        let matched = HomeFilter.apply(activityFiltered, query: searchText, names: model.homeFilterNames)
        let active = matched.filter { !sleepStore.isSleeping($0.id) }
        let asleep = matched.filter { sleepStore.isSleeping($0.id) }
        return (active, asleep, scoped.count)
    }

    private var sleepSweepTrigger: String {
        let chatStates = model.overviewChats.map {
            "\($0.id):\($0.archived):\($0.lastMessageAt ?? 0):\(model.indicator(for: $0).rawValue)"
        }.joined(separator: "|")
        return "\(archiveAfterDays)|\(sleepStore.sleepingUntil.count)|\(chatStates)"
    }

    private func isChatOpen(_ chatId: String) -> Bool {
        selectedChatId == chatId || secondChatId == chatId || path.contains(.chat(chatId))
    }

    @MainActor
    private func sweepSleepAndAutoArchive() {
        let now = Date()
        sleepStore.autoWakeIfNeeded(
            chats: model.overviewChats,
            indicator: { model.indicator(for: $0) },
            now: now
        )
        guard archiveAfterDays > 0 else { return }
        for chat in model.overviewChats {
            if ActivitySleepRules.archivesWhenIdle(
                chat: chat,
                indicator: model.indicator(for: chat),
                isPinned: model.isPinned(chatId: chat.id),
                isOpen: isChatOpen(chat.id),
                isSleeping: sleepStore.isSleeping(chat.id),
                wokeRecently: sleepStore.wokeRecently(chat.id),
                archiveAfterDays: archiveAfterDays,
                now: now
            ) {
                model.archive(chatId: chat.id)
            }
        }
    }

    @ViewBuilder private func sessionsSection(chats: [Chat], asleepCount: Int, totalScoped: Int) -> some View {
        let grouping: HomeGroupBy = hierarchyProfile.flatSessionList
            ? .none
            : (HomeGroupBy(rawValue: groupByRaw) ?? .none)
        if HomeListControls.showsRow(hasSessions: !model.overviewChats.isEmpty,
                                     hasProjects: !model.spaces.isEmpty,
                                     projectSelected: selectedSpace != nil || projectlessSelected) {
            Section {
                listControls(showsGrouping: HomeListControls.showsGrouping(sessionsInScope: totalScoped))
                    .listRowBackground(Color.clear)
                    .listRowSeparator(.hidden)
                    .listRowInsets(EdgeInsets(top: 0, leading: Theme.gutter, bottom: 4, trailing: Theme.gutter))
            }
            .listSectionSeparator(.hidden)
        }
        if chats.isEmpty {
            // A search can still hit the asleep or archived shelf below.
            let archivedHit = !searchText.isEmpty
                && !model.archivedMatches(in: shelfScope, query: searchText).isEmpty
            if !archivedHit && asleepCount == 0 {
                Section {
                    if totalScoped == 0 {
                        // Nothing started yet: until an agent is ready on a computer, say how to bring one in.
                        BringYourAgentView()
                            .listRowBackground(Color.clear)
                            .listRowSeparator(.hidden)
                    } else {
                        Text("No matching sessions")
                            .font(Theme.sans(12))
                            .foregroundStyle(Theme.textFaint)
                            .listRowBackground(Color.clear)
                            .listRowSeparator(.hidden)
                            .accessibilityIdentifier("home-empty")
                    }
                }
            }
        } else {
            let pinned = Set(chats.map(\.id).filter(model.isPinned(chatId:)))
            ForEach(Perf.measure(PerfSpan.homeGroup) { HomeGrouping.groups(chats, by: grouping, pinned: pinned,
                                                                               indicator: { model.indicator(for: $0) }) }) { group in
                let collapsed = grouping != .none && collapsedGroups.contains(group.id)
                Section {
                    if !collapsed {
                        ForEach(group.chats) { chat in
                            sessionRow(chat)
                        }
                    }
                } header: {
                    if grouping != .none {
                        HomeGroupHeader(group: group, collapsed: collapsed) {
                            withAnimation(Motion.resort) { toggleGroup(group.id) }
                        }
                        .listRowInsets(EdgeInsets(top: 8, leading: Theme.gutter - 8, bottom: 2, trailing: Theme.gutter - 8))
                    }
                }
                .listSectionSeparator(.hidden)
            }
            .motionAnimation(Motion.resort, value: chats.map(\.id))
        }
    }

    /// Where a session started from Home's composer or a starter lands: the
    /// chosen project, else the newest session's project, else the first.
    private var startSpaceId: String? {
        selectedSpace?.id
            ?? model.overviewChats.lazy.compactMap(\.spaceId).first
            ?? model.spaces.first?.id
    }

    /// Opens a new session, prefilled with a starter's prompt when given.
    /// With no project yet, the picker asks where it should run.
    private func startNewSession(prompt: String?) {
        guard let spaceId = startSpaceId else {
            showNewSessionPicker = true
            return
        }
        if let prompt {
            DraftStore.save(prompt, for: DraftStore.newSessionKey(.project(spaceId: spaceId)))
        }
        open(.newSession(spaceId: spaceId))
    }

    /// Collapsed section ids, persisted (comma-separated).
    private var collapsedGroups: Set<String> {
        Set(collapsedGroupsRaw.split(separator: ",").map(String.init))
    }

    private func toggleGroup(_ id: String) {
        var groups = collapsedGroups
        if groups.remove(id) == nil { groups.insert(id) }
        collapsedGroupsRaw = groups.sorted().joined(separator: ",")
    }

    private func sessionRow(_ chat: Chat) -> some View {
        let canArchive = ActivitySleepRules.canManualArchive(indicator: model.indicator(for: chat))
        let pinned = model.isPinned(chatId: chat.id)
        let sleeping = sleepStore.isSleeping(chat.id)
        // Location shows even when scoped — without it the row's
        // first line is just a floating dot and a timestamp.
        return ChatRow(chat: chat, showLocation: true, showsCodeDetails: hierarchyProfile.showsRowTechBadges) {
            open(.chat(chat.id))
        }
        .listRowBackground(
            RoundedRectangle(cornerRadius: ChatRow.washRadius, style: .continuous)
                .fill(selectedChatId == chat.id ? Theme.elementActive : Color.clear)
                .padding(.horizontal, Theme.gutter - ChatRow.insetH)
        )
        .listRowSeparator(.hidden)
        // The row pads its content by insetH, so the avatar and text sit on the 24pt gutter.
        .listRowInsets(EdgeInsets(top: 1, leading: Theme.gutter - ChatRow.insetH,
                                  bottom: 1, trailing: Theme.gutter - ChatRow.insetH))
        .sessionPinAction(chat: chat, model: model)
        .swipeActions(edge: .trailing, allowsFullSwipe: canArchive) {
            Button {
                guard ActivitySleepRules.canManualArchive(indicator: model.indicator(for: chat)) else { return }
                // withAnimation, not a value-keyed .animation: the row
                // leaves THIS section and lands in the archived shelf
                // — one coordinated List diff, or the hand-off jumps.
                withAnimation(Motion.resort) {
                    model.archive(chatId: chat.id)
                }
            } label: {
                Label("Archive", systemImage: "archivebox")
            }
            .tint(Theme.surfaceRaised)
            .disabled(!canArchive)
            Button {
                pendingSleep = chat
            } label: {
                Label(sleeping ? "Wake up" : "Sleep", systemImage: sleeping ? "sun.max" : "moon.zzz")
            }
            .tint(Theme.accent)
            // No destructive role: SwiftUI would slide the row out before the
            // confirmation is answered.
            Button {
                pendingDelete = chat
            } label: {
                Label("Delete", systemImage: "trash")
            }
            .tint(Theme.danger)
            .accessibilityIdentifier("session-delete")
        }
        .contextMenu {
            Button {
                withAnimation(Motion.resort) {
                    model.setPinned(chatId: chat.id, pinned: !pinned)
                }
            } label: {
                Label(pinned ? "Unpin" : "Pin", systemImage: pinned ? "pin.slash" : "pin")
            }
            .disabled(!model.pinsReady)

            if sleeping {
                Button("Wake up", systemImage: "sun.max") {
                    withAnimation(Motion.resort) {
                        sleepStore.wake(chatId: chat.id)
                    }
                }
            } else {
                Button("Sleep…", systemImage: "moon.zzz") {
                    pendingSleep = chat
                }
            }

            Button("Archive", systemImage: "archivebox") {
                guard ActivitySleepRules.canManualArchive(indicator: model.indicator(for: chat)) else { return }
                withAnimation(Motion.resort) {
                    model.archive(chatId: chat.id)
                }
            }
            .disabled(!canArchive)

            Button(role: .destructive) {
                pendingDelete = chat
            } label: {
                Label("Delete", systemImage: "trash")
            }
        }
    }

    /// The confirmed Delete: gone from the list, and from the detail if it
    /// was showing there.
    private func delete(_ chat: Chat) {
        withAnimation(Motion.resort) {
            model.delete(chatId: chat.id)
        }
        path.removeAll { $0 == .chat(chat.id) }
    }
}

// MARK: - Rows

/// A session row, laid out like a messages list: the agent's avatar, then the
/// session name with its time or status word in the corner, the project and
/// device under it, and the branch below that. The Working spinner rides the
/// bottom-right. A finished run with an unread reply shows its time and a dot in
/// the accent color, never red.
///
/// The one addition the phone needs: the desktop row names only the space
/// because its sidebar sits on the machine running the work. Here the Sessions
/// list interleaves every device, and a session whose host has gone offline
/// can't be driven at all, so the line under the name reads "space @ device".
struct ChatRow: View {
    @Environment(AppModel.self) private var model
    let chat: Chat
    var showLocation: Bool
    var showsCodeDetails: Bool = false
    let onSelect: () -> Void

    private var subline: Color { Theme.textMuted.opacity(0.7) }

    var body: some View {
        // The 1Hz pulse (live only while something is degraded or pending)
        // re-derives the send badge as its grace clocks advance.
        let _ = model.connectivity.pulse
        let indicator = model.indicator(for: chat)
        let sendState = model.sendState(for: chat)
        // Zen mode hides per-row git/PR badges; Developer mode exposes them.
        let pullRequest = showsCodeDetails ? model.changeRequest(for: chat) : nil
        ZStack(alignment: .bottomTrailing) {
            Button(action: onSelect) {
                content(indicator: indicator, sendState: sendState,
                        reservesPullRequest: pullRequest != nil)
            }
            .buttonStyle(PressWashButtonStyle(cornerRadius: ChatRow.washRadius, scale: 0.985))
            if let pullRequest {
                PullRequestBadge(summary: pullRequest)
                    .padding(.trailing, 8)
                    .padding(.bottom, 10)
                    .zIndex(1)
            }
        }
    }

    /// The pressed and selected wash. Concentric with the avatar: its 22pt
    /// radius plus the row's 12pt inset, rounded to the list's rhythm.
    static let washRadius: CGFloat = 18
    /// Branch and pull request on every row. Off: the list reads as names
    /// and status; the session itself shows both.
    static let showsCodeDetails = false
    /// Inside the wash: horizontal and vertical padding around the content.
    static let insetH: CGFloat = 8
    static let insetV: CGFloat = 12

    /// Undelivered-send override for the corner slot (shell.rs precedence:
    /// Failed > Queued > the normal indicator). Suppresses the Working
    /// spinner too, so there is no fake progress on a send that hasn't left.
    private func sendBadge(_ state: SendState) -> (label: String, color: Color)? {
        switch state {
        case .failed: return ("Not delivered", Theme.danger)
        case .waiting: return ("Waiting", Theme.warning)
        case .queued: return ("Queued", Theme.warning)
        case .sending: return nil
        }
    }

    private func content(indicator: ChatIndicator, sendState: SendState?,
                         reservesPullRequest: Bool) -> some View {
        let badge = sendState.flatMap(sendBadge)
        let unread = indicator == .completed && badge == nil
        return HStack(alignment: .top, spacing: 12) {
            AgentAvatar(harness: chat.config?.harness, spaceId: chat.spaceId, size: Theme.rowAvatar)
            VStack(alignment: .leading, spacing: 3) {
                // Line 1: the session name, and its time or status in the corner.
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    if model.isPinned(chatId: chat.id) {
                        Image(systemName: "pin.fill")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(Theme.textMuted)
                            .accessibilityLabel("Pinned")
                    }
                    Text(chat.displayTitle)
                        .font(Theme.sans(Theme.nameSize, weight: .semibold))
                        .foregroundStyle(Theme.text)
                        .lineLimit(1)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    corner(indicator: indicator, badge: badge, unread: unread)
                }

                // Line 2: space @ device, and the unread dot.
                HStack(spacing: 8) {
                    if showLocation {
                        location
                            .font(Theme.sans(Theme.previewSize))
                            .foregroundStyle(subline)
                            .lineLimit(1)
                            .truncationMode(.tail)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    } else {
                        Spacer(minLength: 4)
                    }
                    if unread {
                        Circle()
                            .fill(Theme.accent)
                            .frame(width: 10, height: 10)
                            .accessibilityHidden(true)
                    }
                }

                // Line 3: the branch when the engine stamped one; the Working
                // spinner rides bottom-right. Always laid out, so every row is
                // the same height. Left out while rows show less: the corner
                // already says Working.
                if showsCodeDetails {
                HStack(spacing: 4) {
                    if showsCodeDetails,
                       let branch = chat.branch?.trimmingCharacters(in: .whitespaces), !branch.isEmpty {
                        LineIconView(.gitBranch, size: 11, color: subline)
                        Text(branch)
                            .font(Theme.sans(Theme.metaSize))
                            .foregroundStyle(subline)
                            .lineLimit(1)
                            .truncationMode(.tail)
                    } else {
                        Text(" ").font(Theme.sans(Theme.metaSize)).accessibilityHidden(true)
                    }
                    Spacer(minLength: 0)
                    if indicator == .working, badge == nil {
                        MiniSpinner()
                    }
                }
                .padding(.trailing, reservesPullRequest ? 46 : 0)
                }
            }
        }
        .padding(.horizontal, ChatRow.insetH)
        .padding(.vertical, ChatRow.insetV)
        .contentShape(RoundedRectangle(cornerRadius: ChatRow.washRadius, style: .continuous))
        .accessibilityValue(unread ? "Finished, unread reply" : "")
    }

    @ViewBuilder
    private func corner(indicator: ChatIndicator, badge: (label: String, color: Color)?, unread: Bool) -> some View {
        if let badge {
            StatusChip(label: badge.label, hue: badge.color)
        } else if indicator == .idle || unread {
            // Unread: the time in the accent, like a messages list; idle: muted.
            Text(relativeTime(chat.lastMessageAt ?? chat.createdAt))
                .font(Theme.sans(Theme.metaSize, weight: unread ? .semibold : .regular))
                .foregroundStyle(unread ? Theme.accent : subline)
                .monospacedDigit()
                .fixedSize()
        } else {
            StatusCorner(indicator: indicator)
                .fixedSize()
        }
    }

    /// "space @ device" (the session header's format). The space name (not
    /// the cwd basename) is what the desktop row shows; they differ once a
    /// space has been renamed, or when the session runs in a worktree off to
    /// the side. No offline marker: the dropdown carries device liveness.
    private var location: Text {
        projectLocation(chat: chat, model: model)
    }
}

/// A session's agent as an avatar: its brand mark on a quiet round plate. The
/// agent is who you are talking to, so it stands where a person's photo would.
/// Sessions with no agent recorded yet get a neutral mark.
struct AgentAvatar: View {
    let harness: String?
    var spaceId: String? = nil
    var size: CGFloat = Theme.rowAvatar

    var body: some View {
        ZStack {
            Circle().fill(ink(0.06))
            Circle().strokeBorder(
                spaceId.map { Theme.projectTint($0).opacity(0.32) } ?? hairline(0.06),
                lineWidth: spaceId != nil ? 1.5 : 0.5
            )
            if let harness {
                HarnessBadge(harness: harness, size: size * 0.46, neutral: Theme.text)
            } else {
                Image(systemName: "sparkle")
                    .font(.system(size: size * 0.38, weight: .semibold))
                    .foregroundStyle(Theme.textMuted)
            }
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

/// The desktop's "Delete session?" dialog, word for word.
enum SessionDeletion {
    static let title = "Delete session?"

    static func message(title: String) -> String {
        "\u{201C}\(title)\u{201D} will be permanently deleted. This can\u{2019}t be undone."
    }
}

extension View {
    /// Ask before a row's Delete goes through; `pending` is the session asked about.
    func sessionDeleteConfirmation(pending: Binding<Chat?>, onDelete: @escaping (Chat) -> Void) -> some View {
        alert(SessionDeletion.title,
              isPresented: Binding(get: { pending.wrappedValue != nil },
                                   set: { if !$0 { pending.wrappedValue = nil } }),
              presenting: pending.wrappedValue) { chat in
            Button("Cancel", role: .cancel) {}
            Button("Delete", role: .destructive) { onDelete(chat) }
                .accessibilityIdentifier("session-delete-confirm")
        } message: { chat in
            Text(SessionDeletion.message(title: chat.displayTitle))
        }
    }

    func sessionPinAction(chat: Chat, model: AppModel) -> some View {
        swipeActions(edge: .leading, allowsFullSwipe: true) {
            let pinned = model.isPinned(chatId: chat.id)
            Button {
                withAnimation(Motion.resort) {
                    model.setPinned(chatId: chat.id, pinned: !pinned)
                }
            } label: {
                Label(pinned ? "Unpin" : "Pin", systemImage: pinned ? "pin.slash" : "pin")
            }
            .tint(Theme.accent)
            .disabled(!model.pinsReady)
        }
    }
}

func relativeTime(_ ms: Int64) -> String {
    let delta = max(0, nowMs() - ms) / 1000
    if delta < 60 { return "now" }
    if delta < 3600 { return "\(delta / 60)m" }
    if delta < 86_400 { return "\(delta / 3600)h" }
    return "\(delta / 86_400)d"
}

/// "project @ device", the project name in its own tint (projectless sessions
/// stay muted).
@MainActor
func projectLocation(chat: Chat, model: AppModel) -> Text {
    let device = model.deviceName(chat.deviceId)
    // A plain chat names itself; other sessions without a project say so.
    guard let spaceId = chat.spaceId else {
        return Text(chat.config?.isChatMode == true ? "Chat @ \(device)" : "No project @ \(device)")
    }
    let project = model.space(for: chat)?.displayName
        ?? chat.cwd.map { ($0 as NSString).lastPathComponent }
        ?? "?"
    return Text("\(Text(project).foregroundStyle(Theme.projectTint(spaceId))) @ \(device)")
}

/// The split layout's detail column before a session is picked.
private struct SplitDetailPlaceholder: View {
    @Environment(\.liftedPlane) private var liftedPlane

    var body: some View {
        VStack(spacing: 8) {
            Image(systemName: "bubble.left.and.text.bubble.right")
                .font(.system(size: 28, weight: .light))
                .foregroundStyle(Theme.textFaint)
            Text("Pick a session, or start one with +")
                .font(Theme.sans(15))
                .foregroundStyle(Theme.textMuted)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Theme.sessionPage(lifted: liftedPlane).ignoresSafeArea())
    }
}

/// A split view column in iPhone Duo's book pose: the list's column is pinned to end on the fold line, and each
/// side keeps the division's margin clear. Does nothing without an active vertical fold.
private struct FoldColumn: ViewModifier {
    enum Side { case leading, trailing }
    let fold: FoldSplit
    let side: Side

    func body(content: Content) -> some View {
        if case .sideBySide(let leading, let gap) = fold {
            switch side {
            case .leading:
                let width = leading + gap / 2
                content
                    .safeAreaPadding(.trailing, gap / 2)
                    .navigationSplitViewColumnWidth(min: width, ideal: width, max: width)
            case .trailing:
                content.safeAreaPadding(.leading, gap / 2)
            }
        } else {
            content
        }
    }
}
