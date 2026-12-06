//! The Settings page, as the GPUI app's: its sidebar (shell.rs
//! `render_settings_nav`: search, the sections under their groups, Back)
//! in place of the sessions list, and each section's page built from the
//! same kit (settings/widgets.rs). ⌘, opens it, at the section last shown.
const std = @import("std");
const nanoui = @import("nanoui");
const ui = nanoui.ui;
const theme = @import("theme.zig");
const icons = @import("icons.zig");
const kit = @import("view_kit.zig");
const settings = @import("settings.zig");
const sidebar = @import("view_sidebar.zig");
const App = @import("app.zig").App;
const Section = settings.Section;
const catalog = @import("settings_catalog.zig");

/// GPUI's line height, as a multiple of the text's size.
const phi: f32 = 1.618;

/// Text at `size` on GPUI's line height, exactly: rounded to the point,
/// 21.03 became 22 and a card's rows slipped 1.5 points a row.
pub fn st(c: *ui.Context, size: f32, base: ui.TextStyle) ui.TextStyle {
    _ = c;
    var s = base;
    s.size = size;
    // On the device pixel, as GPUI lays lines out (half a point at 2x).
    s.line_height = @round(size * phi * 2) / 2;
    return s;
}

pub fn open(a: *App) void {
    if (!a.view.settings_open) a.view.settings_search_focus = true;
    a.view.settings_open = true;
    a.view.account_menu = false;
    a.redraw();
}

pub fn close(a: *App) void {
    a.view.settings_open = false;
    a.view.settings_search_focus = false;
    a.view.settings_search.clear();
    a.view.focus_composer = true;
    a.redraw();
}

fn show(a: *App, s: Section) void {
    a.settings.setSection(s);
    a.view.settings_search.clear();
    a.redraw();
}

/// Match task words, not just the name of the section that owns them.
pub fn matches(query: []const u8, buf: []Section) []Section {
    var n: usize = 0;
    for (Section.all) |s| {
        if (catalog.matches(s, query)) {
            buf[n] = s;
            n += 1;
        }
    }
    return buf[0..n];
}

/// Space above the next box (the GPUI kit's `mt`).
pub fn space(c: *ui.Context, h: f32) void {
    _ = c.leaf(.{ .width = .{ .px = 1 }, .height = .{ .px = h } }, .none, null);
}

/// In the sidebar's place: "Settings", the search, the sections under their
/// groups, and Back at the foot.
pub fn nav(c: *ui.Context, a: *App, k: theme.Colors) void {
    const zen = a.settings.uiMode() == .zen;
    if (zen) {
        const chrome = @import("panel_chrome.zig");
        const panel_chrome = @import("view_panel_chrome.zig");
        const side = ui.div(c).column().w(sidebar.widthOf(a)).hFull()
            .pt(chrome.header_height).pl(chrome.zen_gutter).pr(chrome.zen_gutter / 2.0).pb(chrome.zen_gutter);
        defer side.end();
        ui.key(c, "zen-settings-nav-card");
        const nav_card = panel_chrome.zenSidebar(c, k).wFull().grow().h(0).pt(4).clip();
        defer nav_card.end();
        navBody(c, a, k, true);
        return;
    }
    const side = ui.div(c).column().w(sidebar.widthOf(a)).hFull().bg(k.sidebar).pt(sidebar.titlebar_h);
    defer side.end();
    navBody(c, a, k, false);
}

fn navBody(c: *ui.Context, a: *App, k: theme.Colors, zen: bool) void {
    const panel_chrome = @import("view_panel_chrome.zig");
    const nav_w = if (zen) sidebar.widthOf(a) - @import("panel_chrome.zig").zen_gutter * 1.5 else sidebar.widthOf(a);
    {
        const list = ui.div(c).column().wFull().grow().h(0).px(8).clip();
        defer list.end();
        {
            const h = ui.div(c).row().wFull().px(if (zen) @as(f32, 0) else 4).pt(if (zen) @as(f32, 4) else 10).pb(8).itemsCenter();
            defer h.end();
            ui.key(c, "settings-top-back");
            if (zen) {
                const top_back = kit.pressFeedback(ui.div(c).row().wFull().h(30).px(8).gap(7).itemsCenter().rounded(7).hover(k.hover).control());
                const top_hot = top_back.hovered();
                icons.icon(c, .@"arrow-left", 14, if (top_hot) k.text else k.muted, 0);
                ui.text(c, "Back to chats", st(c, 13, .{ .weight = .medium, .color = if (top_hot) k.text else k.muted }));
                ui.spacer(c);
                kit.kbdHint(c, k, "esc");
                if (top_back.clicked()) close(a);
                top_back.end();
            } else {
                const top_back = kit.pressFeedback(ui.div(c).row().h(28).px(8).gap(6).itemsCenter().rounded(7).bg(k.ink(if (k.dark) 0.05 else 0.035)).border(k.border).borderW(1).hover(k.hover).control());
                const top_hot = top_back.hovered();
                icons.icon(c, .@"arrow-left", 13, if (top_hot) k.text else k.text.alpha(0.9), 0);
                ui.text(c, "Back", st(c, 12.5, .{ .weight = .medium, .color = if (top_hot) k.text else k.text.alpha(0.9) }));
                if (top_back.clicked()) close(a);
                top_back.end();
                ui.spacer(c);
                ui.text(c, "Settings", st(c, 11, .{ .weight = .medium, .color = k.muted.alpha(0.75) }));
            }
        }
        {
            // 33 tall: GPUI's search is a composer input, 5 above and below.
            var s = ui.div(c).row().wFull().h(33).px(8).gap(6).itemsCenter().rounded(8);
            s = if (zen)
                s.bg(if (k.dark) k.ink(0.04) else ui.Color.white.alpha(0.75)).border(panel_chrome.zenEdge(k)).borderW(1)
            else
                s.bg(k.ink(0.04));
            defer s.end();
            icons.icon(c, .magnifer, 14, k.muted, 0);
            const f = ui.div(c).row().grow().w(0);
            defer f.end();
            ui.key(c, "settings-search-field");
            const field_id = c.peekId(null);
            if (a.view.settings_search_focus) {
                c.focus = field_id;
                c.changed = true;
                a.view.settings_search_focus = false;
            }
            var anim_h = std.hash.Wyhash.init(field_id);
            const salt: u32 = 0;
            anim_h.update(std.mem.asBytes(&salt));
            _ = c.anims.remove(anim_h.final());
            _ = ui.textField(c, &a.view.settings_search, .{ .placeholder = "Search settings", .placeholder_color = k.faint, .width = .fill, .bare = true, .size = 14, .line_height = 22.75 });
            if (zen and a.view.settings_search.text().len == 0) kit.kbdHint(c, k, "⌘F");
        }
        space(c, 8);
        const rows = ui.div(c).column().wFull().grow().h(0).gap(2).scrollY();
        defer rows.end();
        const query = std.mem.trim(u8, a.view.settings_search.text(), " \t\r\n");
        if (query.len > 0) {
            var buf: [Section.all.len]Section = undefined;
            const found = matches(query, &buf);
            if (found.len == 0) {
                const e = ui.div(c).column().wFull().px(8).py(6).gap(4);
                defer e.end();
                ui.text(c, "No matching settings", st(c, 12, .{ .color = k.muted }));
                ui.text(c, "Try links, updates, privacy or text size.", st(c, 11, .{ .color = k.muted, .wrap = true }));
            }
            {
                const info = ui.div(c).row().wFull().px(8).py(4).itemsCenter();
                defer info.end();
                ui.text(c, c.print("{d} {s}", .{ found.len, if (found.len == 1) "section" else "sections" }), st(c, 11, .{ .color = k.muted }));
                ui.spacer(c);
                if (ghost(c, k, "Clear")) {
                    a.view.settings_search.clear();
                    a.view.settings_search_focus = true;
                    a.redraw();
                }
            }
            for (found) |s| if (navRow(c, k, s, s == a.settings.section, true, nav_w)) show(a, s);
        } else {
            var group: []const u8 = "";
            for (Section.all) |s| {
                if (!std.mem.eql(u8, group, s.group())) {
                    group = s.group();
                    const h = ui.div(c).row().px(8).pt(12).pb(4);
                    defer h.end();
                    ui.text(c, group, st(c, 11, .{ .weight = .medium, .color = k.muted.alpha(0.6) }));
                }
                if (navRow(c, k, s, s == a.settings.section, false, nav_w)) show(a, s);
            }
        }
    }
    // A running cloud sandbox stays in view on every settings page too.
    if (!a.offscreen) @import("view_sandbox_strip.zig").strip(c, a, k, 4);
    if (!zen) {
        const foot = ui.div(c).column().wFull().px(8).pb(12);
        defer foot.end();
        ui.key(c, "settings-back");
        const back_bg = k.ink(if (k.dark) 0.05 else 0.035);
        const back = kit.pressFeedback(ui.div(c).row().wFull().h(34).px(10).gap(7).itemsCenter().rounded(8).bg(back_bg).border(k.border).borderW(1).hover(k.hover).control());
        defer back.end();
        const hot = back.hovered();
        icons.icon(c, .@"arrow-left", 14, if (hot) k.text else k.text.alpha(0.9), 0);
        ui.text(c, "Back", st(c, 13, .{ .weight = .medium, .color = if (hot) k.text else k.text.alpha(0.9) }));
        ui.spacer(c);
        kit.kbdHint(c, k, "esc");
        if (back.clicked()) close(a);
    }
}

fn navRow(c: *ui.Context, k: theme.Colors, s: Section, selected: bool, searching: bool, width: f32) bool {
    ui.key(c, s.key());
    var r = ui.div(c).row().wFull().px(8).py(7).gap(8).itemsCenter().rounded(8).control();
    if (selected) {
        r = r.bg(k.selected);
    } else {
        r = r.hover(k.hover);
    }
    defer r.end();
    _ = kit.focusRing(c, r, k.accent, 2);
    const hot = r.hovered();
    icons.icon(c, s.icon(), 16, if (selected) k.text else k.muted, 0);
    // Give wrapped descriptions their actual width before intrinsic height
    // measurement; a zero-width grow column overestimates the scroll row.
    const text = ui.div(c).column().w(@max(80, width - 56)).gap(2);
    defer text.end();
    ui.text(c, s.label(), st(c, 13, .{ .weight = if (selected) .medium else .regular, .color = if (selected or hot) k.text else k.muted }));
    if (searching) ui.text(c, catalog.description(s), st(c, 11, .{ .color = k.muted, .wrap = true }));
    return r.clicked();
}

/// The open section's page.
pub fn page(c: *ui.Context, a: *App, k: theme.Colors) void {
    // Prevent retain.store from caching a viewport-culled partial scene for
    // Settings pages, so every 120Hz scroll event paints newly revealed cards
    // immediately without torn borders or pop-in.
    if (comptime @hasField(ui.Context, "retain")) {
        c.retain.virtual_list = true;
    } else if (comptime @hasField(ui.Context, "virtual_list")) {
        c.virtual_list = true;
    }
    {
        // GPUI's settings rail: shown while the page scrolls (`popover::rail`).
        const page_style: ui.Style = .{ .grow = 1, .width = .fill, .align_items = .center, .scrollbar = .{ .overlay = k.faint.alpha(0.5) } };
        ui.scroll(c, page_style);
        defer ui.end(c);
        // `page_column`: 768 wide at most, centred, 24 either side, 32 above.
        ui.key(c, c.print("settings-page-{s}", .{@tagName(a.settings.section)}));
        const enter = ui.motion.frame(c, .{
            .initial = .{ .opacity = 0 },
            .target = .{ .opacity = 1 },
            .transition = .{ .tween = .{ .duration = 0.14, .ease = .linear } },
        });
        const col = ui.div(c).column().wFull().maxW(768).px(24).pt(32).pb(64).motion(enter);
        defer col.end();
        // The column's inside: wrapped text needs its width up front.
        const main_w = c.size.w - sidebar.widthOf(a);
        inner_w = @min(main_w, 768) - 2 * 24;
        {
            const context = ui.div(c).row().wFull().pb(16).gap(6).itemsCenter();
            defer context.end();
            ui.text(c, c.print("Settings / {s}", .{a.settings.section.group()}), st(c, 11, .{ .color = k.muted }));
            ui.spacer(c);
            if (ghost(c, k, "Find a setting")) {
                a.view.settings_search_focus = true;
                a.redraw();
            }
            ui.key(c, "settings-page-esc");
            const esc_btn = kit.pressFeedback(ui.div(c).row().px(10).py(6).gap(6).itemsCenter().rounded(8).hover(k.ink(0.06)).control());
            const esc_hot = esc_btn.hovered();
            ui.text(c, "Close", st(c, 13, .{ .color = if (esc_hot) k.text else k.muted }));
            kit.kbdHint(c, k, "esc");
            if (esc_btn.clicked()) close(a);
            esc_btn.end();
        }
        // Appearance's theme menu doesn't outlive its page.
        if (a.settings.section != .appearance) a.view.theme_menu = null;
        switch (a.settings.section) {
            .account => @import("view_settings_profile.zig").page(c, a, k),
            .notifications => notifications(c, a, k),
            .files => files(c, a, k),
            .browsing => browsing(c, a, k),
            .archived => @import("view_settings_archived.zig").page(c, a, k),
            .devices => @import("view_settings_devices.zig").page(c, a, k),
            .shortcuts => @import("view_settings_shortcuts.zig").page(c, a, k),
            .appearance => @import("view_settings_appearance.zig").page(c, a, k),
            .mcp => @import("view_settings_mcp.zig").page(c, a, k),
            .extensions => @import("view_settings_extensions.zig").page(c, a, k),
            .appshots => @import("view_settings_appshots.zig").page(c, a, k),
            .github_ci => @import("view_settings_github_ci.zig").page(c, a, k),
            .harnesses => @import("view_settings_agents.zig").page(c, a, k),
            .agents => @import("view_settings_accounts.zig").page(c, a, k),
        }
    }
    switch (a.settings.section) {
        .archived => @import("view_settings_archived.zig").dialog(c, a, k),
        .devices => @import("view_settings_devices.zig").dialog(c, a, k),
        .appearance => {
            @import("view_settings_appearance.zig").themeMenu(c, a, k);
            const library = @import("view_settings_theme_import.zig");
            library.dialog(c, a, k);
            library.reviewDialog(c, a, k);
        },
        .github_ci => @import("view_settings_github_ci.zig").overlays(c, a, k),
        .harnesses => @import("view_settings_agents.zig").overlays(c, a, k),
        .agents => @import("view_settings_accounts.zig").overlays(c, a, k),
        else => {},
    }
}

// The kit (settings/widgets.rs).

/// The page column's inside width, this frame.
pub var inner_w: f32 = 720;

/// A card row's words: the row less its insets, tile, gaps and switch.
fn wordsWidth(trailing: f32) f32 {
    return @max(inner_w - 2 - 2 * 20 - 36 - 14 - 14 - trailing, 80);
}

pub fn header(c: *ui.Context, k: theme.Colors, title: []const u8, count: ?usize) void {
    const h = ui.div(c).row().gap(10).itemsEnd();
    defer h.end();
    ui.text(c, title, st(c, 16, .{ .weight = .semibold, .color = k.text }));
    if (count) |n| ui.text(c, c.print("{d}", .{n}), st(c, 13, .{ .color = k.muted.alpha(0.7) }));
}

/// `page_subtitle`. Pages that cap it (`max_w(512).line_height(20)`) pass
/// `capped`; the others run it the column's width on GPUI's line height.
pub fn subtitle(c: *ui.Context, k: theme.Colors, copy: []const u8, capped: bool) void {
    space(c, 4);
    const s = ui.div(c).column().w(if (capped) @min(inner_w, 512) else inner_w);
    defer s.end();
    ui.text(c, copy, .{ .size = 13, .line_height = if (capped) 20 else 13 * phi, .wrap = true, .color = k.muted });
}

pub fn fieldLabel(c: *ui.Context, k: theme.Colors, label: []const u8) void {
    ui.text(c, label, st(c, 13, .{ .weight = .medium, .color = k.text }));
}

/// `section_card`: 24 points down, rounded 12, a hairline edge. In GPUI a
/// border insets what's inside it; here it's drawn over the box, so the
/// box pads by its width.
pub fn card(c: *ui.Context, k: theme.Colors) ui.Div {
    space(c, 24);
    const fill = k.ink(if (k.dark) 0.038 else 0.025);
    const edge_col = if (k.dark) k.border else @import("view_panel_chrome.zig").zenEdge(k);
    return ui.div(c).column().wFull().p(1).rounded(12).border(edge_col).borderW(1).bg(fill);
}

/// `card_row`: 20 by 14 inside, a line above all but the first.
pub fn row(c: *ui.Context, k: theme.Colors, first: bool, dim: bool) ui.Div {
    if (!first) _ = c.leaf(.{ .width = .fill, .height = .{ .px = 1 }, .background = k.border }, .none, null);
    var r = ui.div(c).row().wFull().px(20).py(14).gap(14).itemsCenter().hover(k.hover);
    if (dim) r = r.opacity(0.55);
    return r;
}

/// `row_tile`: a 36-point tile around a 16-point icon.
pub fn tile(c: *ui.Context, k: theme.Colors, icon: icons.Name) void {
    const t = ui.div(c).row().size(36, 36).center().rounded(10).border(k.border).borderW(1).bg(k.ink(0.03));
    defer t.end();
    icons.icon(c, icon, 16, k.muted, 0);
}

/// The title and the quiet line under it.
pub fn words(c: *ui.Context, k: theme.Colors, title: []const u8, meta: []const u8, trailing: f32) void {
    const w = ui.div(c).column().w(wordsWidth(trailing)).gap(1);
    defer w.end();
    ui.text(c, title, st(c, 13, .{ .weight = .medium, .color = k.text }));
    ui.text(c, meta, st(c, 12, .{ .wrap = true, .color = k.muted.alpha(0.65) }));
}

/// `toggle_switch` in its 40-point target: true when clicked.
pub fn toggle(c: *ui.Context, k: theme.Colors, on: bool, enabled: bool) bool {
    const target = ui.div(c).row().size(40, 40).center();
    defer target.end();
    _ = kit.toggleSwitch(c, k, on);
    return enabled and target.clicked();
}

/// A row: tile, title and line, and its switch.
fn switchRow(c: *ui.Context, a: *App, k: theme.Colors, comptime flag: settings.Flag, icon: icons.Name, title: []const u8, meta: []const u8, first: bool, enabled: bool) void {
    ui.key(c, @tagName(flag));
    const r = row(c, k, first, !enabled);
    if (enabled) {
        _ = r.control();
        _ = kit.focusRing(c, r, k.accent, 2);
    }
    defer r.end();
    tile(c, k, icon);
    words(c, k, title, meta, 40);
    if (toggle(c, k, a.settings.get(flag), enabled) or (enabled and r.clicked())) {
        a.settings.toggle(flag);
        if (comptime flag == .share_desktop_responsiveness) a.performance.consent(a.performance.available and a.settings.get(flag), a.nowMs());
        a.redraw();
    }
}

/// A row whose switch is the bare `toggle_switch` at its edge, with no
/// 40-point target around it (Settings › Files').
fn bareSwitchRow(c: *ui.Context, a: *App, k: theme.Colors, comptime flag: settings.Flag, icon: icons.Name, title: []const u8, meta: []const u8, first: bool) void {
    ui.key(c, @tagName(flag));
    const r = row(c, k, first, false);
    defer r.end();
    tile(c, k, icon);
    words(c, k, title, meta, 32);
    const on = a.settings.get(flag);
    const track = ui.div(c).row().w(32).h(18).roundedFull().bg(if (on) k.text else k.ink(0.15)).pl(if (on) 16 else 2).itemsCenter();
    defer track.end();
    _ = c.leaf(.{ .width = .{ .px = 14 }, .height = .{ .px = 14 }, .radius = 7, .background = if (on) k.on_solid else k.ink(0.7) }, .none, null);
    if (track.clicked()) {
        a.settings.toggle(flag);
        a.redraw();
    }
}

/// `btn_ghost`: muted text, a wash under the pointer.
pub fn ghost(c: *ui.Context, k: theme.Colors, label: []const u8) bool {
    const b = ui.div(c).row().px(12).py(6).rounded(8).hover(k.ink(0.06));
    defer b.end();
    ui.text(c, label, st(c, 13, .{ .color = if (b.hovered()) k.text else k.muted }));
    return b.clicked();
}

// The pages.

fn notifications(c: *ui.Context, a: *App, k: theme.Colors) void {
    header(c, k, "Notifications", null);
    subtitle(c, k, "Choose which session events can play a sound, and when desktop notifications appear.", true);
    const sound = a.settings.get(.sound_enabled);
    const desktop = a.settings.get(.notifications_enabled);
    {
        const cd = card(c, k);
        defer cd.end();
        switchRow(c, a, k, .sound_enabled, .@"volume-loud", "Session sounds", "Allow sounds for the selected session events below. With desktop notifications on, sounds in the background follow Focus.", true, true);
        switchRow(c, a, k, .sound_completion_enabled, .check, "Task completed", "Play a sound when an agent finishes a run.", false, sound);
        switchRow(c, a, k, .sound_input_enabled, .@"chat-round-line", "Input required", "Play a sound when an agent needs your response.", false, sound);
        switchRow(c, a, k, .sound_attention_enabled, .@"danger-triangle", "Errors and disconnections", "Play a sound when a run fails or the connection remains unavailable.", false, sound);
        // Its own switch, not under Session sounds (`attach_sound_enabled`).
        switchRow(c, a, k, .attach_sound_enabled, .paperclip, "Attaching files", "Play a soft sound when you paste, drop or pick a file or image.", false, true);
        switchRow(c, a, k, .notifications_enabled, .bell, "Desktop notifications", "Show a system banner on the same events, so pings reach you while CodeGraff is in the background.", false, true);
        switchRow(c, a, k, .notifications_background_only, .monitor, "Only when in the background", "Skip the banner while a CodeGraff window is focused.", false, desktop);
    }
    fieldLabel(c, k, "Privacy");
    const cd = card(c, k);
    defer cd.end();
    switchRow(c, a, k, .share_desktop_responsiveness, .@"fast-tier", "Share anonymous responsiveness stats", "Opt in to aggregated CPU frame costs and active scroll/animation intervals, grouped by OS, architecture, app version, renderer and pane-count range. No account, content, paths or installation ID. Off by default; release app only.", true, true);
}

fn browsing(c: *ui.Context, a: *App, k: theme.Colors) void {
    header(c, k, "Links & browsing", null);
    subtitle(c, k, "Choose where GitHub links in your conversations open.", true);
    {
        const cd = card(c, k);
        defer cd.end();
        switchRow(c, a, k, .open_github_links_in_harness, .@"pull-request", "Open GitHub links in CodeGraff", "Show pull requests and issues in the native GitHub panel beside your chat. Turn off to use your default browser.", true, true);
    }
    space(c, 20);
    fieldLabel(c, k, "You stay in control");
    subtitle(c, k, "Right-click a link for Open in CodeGraff or Open in browser, regardless of this preference. Open on GitHub always uses your browser. Other websites keep their existing behavior.", true);
    space(c, 16);
    fieldLabel(c, k, "Repository access");
    subtitle(c, k, "Native GitHub browsing uses the session host's signed-in gh installation and repository permissions. Opening a PR does not switch your branch or change working files.", true);
}

fn files(c: *ui.Context, a: *App, k: theme.Colors) void {
    header(c, k, "Files", null);
    subtitle(c, k, "Control how workspace files are displayed and saved while you edit.", true);
    const cd = card(c, k);
    defer cd.end();
    bareSwitchRow(c, a, k, .files_autosave_enabled, .folder, "Autosave", "Save edited workspace files to disk automatically.", true);
    bareSwitchRow(c, a, k, .files_word_wrap, .list, "Word wrap", "Wrap long lines in every workspace file.", true);
    bareSwitchRow(c, a, k, .files_show_all, .eye, "Show all files", "Include hidden and ignored files in every file tree.", false);
    const r = row(c, k, false, false);
    defer r.end();
    tile(c, k, .folder);
    // Edit's own width: 12 a side and its words.
    const device = a.device_id orelse a.draftDevice();
    const override = if (device) |id| a.settings.projectFolderOverride(id) else null;
    const inferred = if (device) |id| @import("project_paths.zig").starting(c.alloc(), a.settings.doc.get("projectFoldersByDevice"), id, a.spaces.items) catch null else null;
    words(c, k, "New project starting folder", c.print("{s} · {s}", .{ if (override != null) "Custom" else "Automatic", override orelse inferred orelse "Home" }), 24 + @ceil(c.text.width("Edit", .{ .size = 13 })));
    if (ghost(c, k, "Edit")) @import("app_project_setup.zig").openStartingFolder(a);
}

/// The folder new projects start in, with none chosen: the folder most of
/// this device's projects sit in (`ProjectFolderPreference::starting_folder`;
/// ties go to the path first in order).
pub fn startingFolder(a: *const App) ?[]const u8 {
    var best: ?[]const u8 = null;
    var best_n: usize = 0;
    for (a.spaces.items) |s| {
        if (a.device_id) |d| if (s.device_id) |sd| if (!std.mem.eql(u8, d, sd)) continue;
        const parent = projectParent(s.path) orelse continue;
        var n: usize = 0;
        for (a.spaces.items) |o| if (projectParent(o.path)) |p| if (std.mem.eql(u8, p, parent)) {
            n += 1;
        };
        if (n > best_n or (n == best_n and best != null and std.mem.order(u8, parent, best.?) == .lt)) {
            best = parent;
            best_n = n;
        }
    }
    return best;
}

/// The folder a project's folder is in (`project_parent`).
pub fn projectParent(path: []const u8) ?[]const u8 {
    const t = std.mem.trimEnd(u8, path, "/");
    if (t.len == 0) return null;
    const at = std.mem.lastIndexOfScalar(u8, t, '/') orelse return null;
    return if (at == 0) "/" else t[0..at];
}

const testing = std.testing;

test "a search finds sections by name; the starting folder's parent rule" {
    var buf: [Section.all.len]Section = undefined;
    const found = matches("not", &buf);
    try testing.expectEqual(@as(usize, 1), found.len);
    try testing.expectEqual(Section.notifications, found[0]);
    try testing.expectEqual(@as(usize, 0), matches("zzz", &buf).len);
    try testing.expectEqualStrings("/work", projectParent("/work/fieldnotes/").?);
    try testing.expectEqualStrings("/", projectParent("/tmp").?);
    try testing.expect(projectParent("relative") == null);
}
