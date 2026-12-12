//! Per-row memoized vertical sidebar pinned rows, group headers, and native sidebar header.
//!
//! Keeps `sidebar-list` tab switches from rebuilding unchanged pinned sessions, pinned group
//! headers, and the native sidebar header chrome by keying each row on its actual display inputs
//! `(server, session_id, is_active, multi_selected, marked, status, muted, title, project,
//! shortcut, palette/scale/locale)` so switching tabs rebuilds only the toggled row(s).

use std::hash::{DefaultHasher, Hash, Hasher};

use opencode_i18n::t;
use rune_kit::shell::{TabItemStatus, TabOrientation};
use session_view::style::{DOT, DOT_BADGE, Dot, status_dot};

use super::*;
use crate::popup::{self, Item, Menu, MenuButton as _};
use crate::session_menu::{Spot, Target, preferences};
use crate::tabs::pins::{self, HiddenMark, PinColor, PinGroup, PinItem, PinRef};

#[derive(Clone, Copy)]
struct PinCtx<'a> {
    pal_key: (usize, u64, bool, bool, bool, u16),
    icons_ver: (u64, u64),
    scale_bits: u32,
    locale_id: &'static str,
    hover_none: bool,
    show_hints: bool,
    menu_on: Option<&'a Target>,
}

/// Native sidebar header row (macOS / Linux side tabs), isolated in its own `"sidebar-header"`
/// region when no dynamic plugin header slots are mounted so tab switches reuse it whole.
pub(super) fn native_header(s: &App, p: &Pal, lights_end: f32, header_slots: Vec<El>) -> El {
    let build_row = |slots: Option<Vec<El>>| {
        row()
            .w_full()
            .h(48.0)
            .mb(2.0)
            .gap(8.0)
            .center_y()
            .window_drag()
            // The lights' end, less the sidebar's start padding.
            .child(el().key("lights").w((lights_end - INSET_START).max(0.0)).h(28.0))
            // Linux has no titlebar row with side tabs, so its app menu leads this header
            // (official `titlebar.tsx`'s `linux()` branch, opencode#65912): its glyph sits 2
            // further into its slot than the sidebar's icons sit into their rows (`-ms-0.5`).
            .children(cfg!(target_os = "linux").then(|| crate::app_menu::button(s, p).ml(-2.0)))
            .child(spacer())
            .children(slots.map(|items| {
                row()
                    .key("plugin-sidebar-header")
                    .gap(4.0)
                    .center_y()
                    .no_window_drag()
                    .children(items)
            }))
            // The toggle floats above (see `sidebar_toggle`); its slot keeps the row's shape.
            .child(el().key("toggle-slot").size(28.0, 28.0))
    };
    if !header_slots.is_empty() {
        return build_row(Some(header_slots)).key("sidebar-header");
    }
    let header_inputs = (
        (p.theme, p.generation, p.dark, p.forced, p.readable, opencode_ui::readability::stamp()),
        opencode_i18n::locale().id(),
        lights_end.to_bits(),
        session_view::scroller::device_scale().to_bits(),
    );
    rune::region_with("sidebar-header", header_inputs, || build_row(None))
}

/// Consolidated side tabs with per-row memoized pinned sessions/groups above the unpinned tab
/// strip; delegates to `pinned_area::side_tabs` when `auto_groups` partitions are active.
pub(super) fn consolidated_side_tabs(s: &App, p: &Pal) -> El {
    if crate::tabs::auto_groups::groups(s).is_some() {
        return super::pinned_area::side_tabs(s, p);
    }
    let area = pinned_vertical(s, p, true);
    if area.is_none() {
        return crate::view::tab_strip::tab_strip(s, p, "tabs", TabOrientation::Vertical, None, None);
    }
    let rest: Vec<usize> = s
        .tabs
        .iter()
        .enumerate()
        .filter(|(_, t)| s.tab_in_strip(t) && !pins::holds(s, t))
        .map(|(i, _)| i)
        .collect();
    let mut content = col().key("consolidated-content").w_full().children(area);
    if !rest.is_empty() {
        let tabs_h = rune::memo::layout_with("tabs-list", |r| r[3]).unwrap_or(rest.len() as f32 * 30.0);
        let strip = col()
            .key("consolidated-tabs")
            .w_full()
            .h(tabs_h)
            .on_layout_tx(|s: &mut App, r: [f32; 4], tx: &mut Tx| {
                tx.live_only();
                s.strip_laid_out(r);
            })
            .child(crate::view::tab_strip::section_strip(s, p, "tabs", &rest, false));
        content = content.child(strip);
    }
    let viewport = col()
        .grow(1.0)
        .shrink()
        .min_h(0.0)
        .on_wheel(|s: &mut App, _, tx: &mut Tx| {
            s.preview_scroll_wheel(tx);
            false
        })
        .on_scroll_offset(crate::view::tab_preview::watch_scroll(
            s,
            crate::view::tab_preview::ScrollSurface::Consolidated,
        ));
    let scroll = session_view::scroller::scroller("consolidated-scroll").build::<App>(p, viewport, content);
    col().key("consolidated").w_full().grow(1.0).shrink().min_h(0.0).child(scroll)
}

/// Vertical `PinnedArea` whose individual session rows and group headers are memoized via
/// `rune::memo` so tab switches only rebuild the row(s) whose active/status state changed.
pub(super) fn pinned_vertical(s: &App, p: &Pal, divider: bool) -> Option<El> {
    let items = pins::visible_items(s);
    if items.is_empty() {
        return None;
    }
    // Keep enclosing `sidebar-list` subscribed to async project-icon loads even on per-row hits.
    let _ = &*s.appearance_state.icons;
    let nav_order = s.nav_order();
    let menus = s.kernel.slots.get(&crate::session_menu::MENUS);
    let ctx = PinCtx {
        pal_key: (p.theme, p.generation, p.dark, p.forced, p.readable, opencode_ui::readability::stamp()),
        icons_ver: (
            rune::Tracked::id(&s.appearance_state.icons),
            rune::Tracked::version(&s.appearance_state.icons),
        ),
        scale_bits: session_view::scroller::device_scale().to_bits(),
        locale_id: opencode_i18n::locale().id(),
        hover_none: session_view::style::hover_none(),
        show_hints: crate::tab_hints::shown(s),
        menu_on: menus.on.as_ref(),
    };
    let mut area = col()
        .key("pinned-area")
        .role("group")
        .label_static(t!("sidebar.recent.pinned"))
        .w_full()
        .gap(3.0)
        .child(super::rows::section_title(p, "pinned-area-title", t!("sidebar.recent.pinned")));
    if !divider {
        area = area.pb(16.0);
    }
    for item in &items {
        area = match item {
            PinItem::Session(r) => area.child(vertical_session(s, p, r, &nav_order, ctx)),
            PinItem::Group(g) => area.child(vertical_group(s, p, g, &nav_order, ctx)),
        };
    }
    let has_unpinned = s.tabs.iter().any(|t| s.tab_in_strip(t) && !pins::holds(s, t));
    if divider && has_unpinned {
        area = area.child(el().key("pinned-divider").mx(8.0).my(12.0).h(1.0).fill(p.border_muted).a11y_hidden());
    }
    Some(area)
}

fn group_colors(c: PinColor, dark: bool) -> (Color, Color, Color) {
    use rune::{oklch, oklcha};
    let (h, bd, bl) = match c {
        PinColor::Blue => (254.0, 0.12, 0.11),
        PinColor::Cyan => (206.0, 0.10, 0.095),
        PinColor::Green => (158.0, 0.10, 0.095),
        PinColor::Orange => (56.0, 0.11, 0.10),
        PinColor::Purple => (292.0, 0.12, 0.11),
        PinColor::Pink => (350.0, 0.11, 0.10),
        PinColor::Gray => (260.0, 0.012, 0.01),
    };
    if dark {
        (oklch(0.62, bd, h), oklcha(0.75, bd, h, 0.55), oklcha(0.42, bd * 0.85, h, 0.55))
    } else {
        (oklch(0.64, bl, h), oklcha(0.45, bl, h, 0.45), oklcha(0.78, bl * 0.9, h, 0.72))
    }
}

fn hidden_dot(p: &Pal, mark: HiddenMark) -> El {
    let dot = match mark {
        HiddenMark::Attention => Dot::Attention,
        HiddenMark::Failed => Dot::Failed,
        HiddenMark::Unread => Dot::Unread,
    };
    el().key("group-mark").pin(None, Some(-3.0), Some(0.0), None).child(status_dot(p, dot, DOT_BADGE))
}

fn vertical_session(s: &App, p: &Pal, r: &PinRef, nav_order: &[String], ctx: PinCtx<'_>) -> El {
    let tab = s.tabs.iter().find(|t| !t.is_draft() && t.is(&r.server, &r.session_id));
    let info = (r.server == *crate::servers::runtime::active(s))
        .then(|| s.session_untracked(&r.session_id))
        .flatten();
    let closed = s.gestures.closed.entries().find(|c| c.tab.is(&r.server, &r.session_id));
    let raw_title = info
        .map(|i| &*i.title)
        .or_else(|| tab.map(|t| t.title.as_str()))
        .or_else(|| closed.map(|c| c.tab.title.as_str()))
        .unwrap_or("");
    let title = crate::tabs::tab_title(raw_title);
    let project = info
        .and_then(|i| s.project_for_session(i))
        .or_else(|| tab.and_then(|t| crate::view::tab_strip::face(s, t).project))
        .or_else(|| s.checkout.project(&r.server, &r.session_id));
    let status = pins::status_of(s, r).map(|st| match st {
        crate::TabStatus::Busy => TabItemStatus::Busy,
        crate::TabStatus::Attention => TabItemStatus::Attention,
        crate::TabStatus::Unread => TabItemStatus::Unread,
        crate::TabStatus::Failed => TabItemStatus::Failed,
    });
    let muted = preferences::muted(&r.server, &r.session_id);
    let active = pins::is_current(s, r);
    let shortcut = nav_order
        .iter()
        .take(9)
        .position(|u| crate::tabs::session_uid_eq(&r.server, &r.session_id, u))
        .map(|i| i + 1);
    let target = Target::on(&r.server, &r.session_id, Spot::Row);
    let marked = ctx.menu_on == Some(&target);
    let rkey = r.key();
    let sel_key = format!("pinned:{rkey}");
    let multi_selected = super::selection::is_selected(s, &sel_key);
    let editing_field = crate::session_menu_view::field(s, p, &target, UI_MED);
    let row_key = format!("pin-{rkey}");
    let build_row = |editing: Option<El>| {
        let avatar = crate::icons::tab_badge(s, p, project, &title, shortcut, ctx.show_hints);
        let mark = match status {
            Some(TabItemStatus::Busy) => Some(session_view::style::tab_busy_glyph(&crate::palette::kit(p), 14.0)),
            _ if muted => Some(super::pins::muted_mark(p)),
            Some(TabItemStatus::Attention) => Some(status_dot(p, Dot::Attention, DOT)),
            Some(TabItemStatus::Unread) if !active => Some(status_dot(p, Dot::Unread, DOT)),
            Some(TabItemStatus::Failed) if !active => Some(status_dot(p, Dot::Failed, DOT)),
            _ => None,
        };
        let highlighted = active || multi_selected;
        let ink = if highlighted || status.is_some() { p.text } else { p.muted };
        let title_el = match editing {
            Some(field) => field,
            None => text(title.clone()).font(UI).color(ink).grow(1.0).shrink().min_w(0.0).truncate_fade().dir(rune::Direction::Auto),
        };
        let (pin_click, pin_ctx, pin_close) = (r.clone(), r.clone(), r.clone());
        let (sel_press, sel_ctx) = (sel_key.clone(), sel_key.clone());
        let mut item = row()
            .role("tab")
            .label(title.clone())
            .focus_selected(active)
            .w_full()
            .h(28.0)
            .pl(8.0)
            .pr(4.0)
            .gap(8.0)
            .center_y()
            .radius(6.0)
            .focus_inset(p)
            .fill(if highlighted { p.pressed } else if marked { p.hover } else { Color::TRANSPARENT })
            .hover(if highlighted || marked { Color::TRANSPARENT } else { p.hover })
            .hover_motion(INSTANT, INSTANT)
            .on_press(move |s: &mut App, tx: &mut Tx| {
                if super::selection::handle_press(s, &sel_press, tx) {
                    return;
                }
                pins::open_pin(s, &pin_click, tx);
            })
            .closable_tab(move |s: &mut App, tx: &mut Tx| pins::close(s, &pin_close, tx))
            .on_secondary_press(move |s: &mut App, press: rune::PointerPress, tx: &mut Tx| {
                if super::selection::handle_context_menu(s, &sel_ctx, press, tx) {
                    return;
                }
                open_pin_menu(s, &pin_ctx, press, tx);
            })
            .child(el().size(16.0, 16.0).center().child(avatar))
            .child(title_el);
        if muted {
            item = item.description(super::pins::muted_description(status));
        }
        if let Some(m) = mark {
            item = item.child(el().key("status").size(20.0, 20.0).center().child(m));
        }
        item
    };
    if let Some(field) = editing_field {
        return build_row(Some(field)).key(row_key);
    }
    let project_key = project.map(|pr| {
        (pr.id.as_str(), pr.name.as_str(), pr.directory.as_str(), pr.icon.source(&pr.id), pr.icon.color.as_str())
    });
    let mut h = DefaultHasher::new();
    (
        (ctx.pal_key, ctx.icons_ver, ctx.scale_bits, ctx.locale_id),
        (r.server.as_str(), r.session_id.as_str(), active, multi_selected, marked, status, muted, shortcut, ctx.show_hints),
        (title.as_str(), project_key),
    )
        .hash(&mut h);
    let row_ver = h.finish();
    rune::memo(row_key.as_str(), row_ver, || build_row(None))
}

fn vertical_group(s: &App, p: &Pal, g: &PinGroup, nav_order: &[String], ctx: PinCtx<'_>) -> El {
    let open = !pins::state(s).doc.collapsed.get(&g.id).copied().unwrap_or(false);
    let hidden = pins::hidden_mark(s, g);
    let menu_key = format!("pin-group-menu-{}", g.id);
    let menu_open = s.popup.open_at(&menu_key);
    let hdr_key = format!("pin-group-row-{}", g.id);
    let hidden_tag = hidden.map(|m| match m {
        HiddenMark::Attention => 1u8,
        HiddenMark::Failed => 2,
        HiddenMark::Unread => 3,
    });
    let mut h = DefaultHasher::new();
    (
        (ctx.pal_key, ctx.scale_bits, ctx.locale_id, ctx.hover_none),
        (g.id.as_str(), g.name.as_str(), g.color, open, hidden_tag, menu_open),
    )
        .hash(&mut h);
    let hdr_ver = h.finish();
    let header_row = rune::memo(hdr_key.as_str(), hdr_ver, || {
        let marker = el()
            .key("marker")
            .size(10.0, 10.0)
            .mx(3.0)
            .center()
            .child(super::pinned_area::group_square(g.color, p.dark))
            .children(hidden.map(|m| hidden_dot(p, m)));
        let label_el = text(g.name.clone()).font(UI_MED).color(p.text).shrink().min_w(0.0).truncate().dir(rune::Direction::Auto);
        let (toggle_id, ctx_id, trigger_id) = (g.id.clone(), g.id.clone(), g.id.clone());
        let (trigger_key, ctx_key) = (menu_key.clone(), menu_key.clone());
        let toggle_key = format!("pin-group-trigger-{}", g.id);
        let trigger = row()
            .key(toggle_key.clone())
            .role("button")
            .label(g.name.clone())
            .expanded(open)
            .grow(1.0)
            .shrink()
            .min_w(0.0)
            .h(28.0)
            .pl(8.0)
            .pr(32.0)
            .gap(8.0)
            .center_y()
            .radius(6.0)
            .focus_inset(p)
            .on_press(move |s: &mut App, _tx: &mut Tx| {
                pins::update(s, |d| d.toggle_group(&toggle_id));
            })
            .on_secondary_press(move |s: &mut App, _: rune::PointerPress, tx: &mut Tx| {
                open_group_menu(s, &ctx_id, ctx_key.clone().into(), rune::Align::End, tx);
            })
            .child(el().key("hover").pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0)).radius(6.0).fill(p.hover).group_opacity(0.0, 1.0).a11y_hidden())
            .child(marker)
            .child(label_el)
            .child(super::pinned_area::group_chevron(p, open, &toggle_key));
        let dots = super::super::home::projects::icon_button(p, &menu_key, t!("navigation.group.options"), &ic::OUTLINE_DOTS, menu_open)
            .menu_button(menu_key.clone(), move |s: &mut App, tx: &mut Tx| {
                open_group_menu(s, &trigger_id, trigger_key.clone().into(), rune::Align::End, tx);
            });
        let dots = el().pin(None, Some(4.0), Some(4.0), None).child(if menu_open { dots } else { session_view::style::hover_reveal(dots) });
        row().w_full().hover_group_pointer().child(trigger).child(dots)
    });
    let mut group_col = col().key(format!("pin-group-{}", g.id)).w_full().gap(3.0).child(header_row);
    let visible = pins::visible_in_group(s, g);
    if !visible.is_empty() {
        let mut sessions = col().key("sessions").w_full().pl(24.0).gap(3.0).child(
            el().key("rail").pin(Some(15.5), Some(2.0), None, Some(2.0)).w(1.0).radius(1.0).fill(p.border_muted).a11y_hidden(),
        );
        for r in visible {
            sessions = sessions.child(vertical_session(s, p, r, nav_order, ctx));
        }
        group_col = group_col.child(sessions);
    }
    group_col
}

fn open_pin_menu(s: &mut App, r: &PinRef, press: rune::PointerPress, tx: &mut Tx) {
    crate::session_menu::hydrate(s);
    let target = Target::on(&r.server, &r.session_id, Spot::Row);
    let (server, id) = (r.server.clone(), r.session_id.clone());
    let pin = r.clone();
    let read = crate::servers::runtime::with_server(s, &server, |s| {
        crate::session_menu::lines(s, &target).into_iter().find(|line| {
            matches!(line, crate::session_menu::Line::Item(i) if matches!(i.id, "read" | "unread"))
        })
    })
    .flatten();
    let copy_sub = crate::servers::runtime::with_server(s, &server, |s| crate::session_menu::copy::submenu(s, &server, &id)).flatten();
    let known = copy_sub.is_some();
    let regenerating = s.kernel.slots.get(&crate::session_menu::MENUS).generating(&server, &id);
    let subagent = crate::servers::runtime::with_server(s, &server, |s| s.session(&id).is_some_and(|i| i.parent.is_some())).unwrap_or(false);
    let mut lines = vec![
        crate::session_menu::Line::Extra(Item::new("rename", t!("common.rename")).enabled(!regenerating)),
        crate::session_menu::Line::Extra(Item::new("regenerate-title", t!("common.regenerateTitle")).enabled(known && !subagent && !regenerating)),
    ];
    lines.extend(pins::menu_lines(s, &server, &id));
    if let Some(read_line) = read {
        lines.push(read_line);
    }
    let muted = preferences::muted(&server, &id);
    if !id.is_empty() {
        lines.push(crate::session_menu::Line::Extra(Item::new(
            "mute",
            if muted { t!("sidebar.recent.unmute") } else { t!("sidebar.recent.mute") },
        )));
    }
    lines.push(crate::session_menu::Line::Sep);
    if let Some(sub) = copy_sub {
        lines.push(sub);
    }
    lines.push(crate::session_menu::Line::Extra(
        Item::new("export", format!("{}\u{2026}", t!("common.export"))).enabled(known && !s.exporting(&server, &id)),
    ));
    lines.push(crate::session_menu::Line::Sep);
    lines.push(crate::session_menu::Line::Extra(Item::new("close", t!("common.closeTab"))));
    let menu = crate::session_menu::menu(&lines);
    s.kernel.slots.get_mut(&crate::session_menu::MENUS).on = Some(target.clone());
    tx.instant();
    popup::open(s, menu, press, tx, move |s: &mut App, picked, tx| {
        s.kernel.slots.get_mut(&crate::session_menu::MENUS).on = None;
        tx.instant();
        match picked {
            Some("rename") => crate::session_menu::rename_dialog::open(s, &target),
            Some("mute") => preferences::update(s, preferences::Kind::Muted, &server, &id, !muted),
            Some("close") => pins::close(s, &pin, tx),
            Some(action @ ("regenerate-title" | "export" | "read" | "unread")) => crate::session_menu::run(s, &target, action, tx),
            Some(action) if action.starts_with("copy:") => crate::session_menu::run(s, &target, action, tx),
            Some(menu_id) => {
                pins::run_menu(s, &server, &id, menu_id, tx);
            }
            None => {}
        }
    });
}

fn open_group_menu(s: &mut App, group_id: &str, at: rune::PopupAnchor, align: rune::Align, tx: &mut Tx) {
    let Some(g) = pins::state(s).doc.groups().find(|g| g.id == group_id).cloned() else { return };
    let (lead_id, edit_id, rows_id, color_id, id) = (g.id.clone(), g.id.clone(), g.id.clone(), g.id.clone(), g.id.clone());
    let lead = move |s: &App, p: &Pal| {
        let color = pins::state(s).doc.groups().find(|g| g.id == lead_id).map(|g| g.color);
        color.map_or_else(el, |c| super::pinned_area::group_square(c, p.dark))
    };
    let rename = move |s: &mut App, name: &str, _: &mut Tx| pins::update(s, |d| d.rename_group(&edit_id, name.to_owned()));
    let recolor = move |s: &mut App, choice: &str, _: &mut Tx| {
        if let Some(c) = choice.strip_prefix("color:").and_then(|c| PinColor::parse(Some(c))) {
            pins::update(s, |d| d.recolor_group(&color_id, c));
        }
    };
    let rows = move |s: &App| {
        let current = pins::state(s).doc.groups().find(|g| g.id == rows_id).map(|g| g.color);
        let menu = Menu::new(t!("tabs.groups.color")).width(192.0).align(align).separator();
        pins::AUTO_COLORS
            .into_iter()
            .fold(menu, |m, c| {
                let ((lf, le, _), (df, de, _)) = (group_colors(c, false), group_colors(c, true));
                m.item(Item::new(format!("color:{}", c.name()), c.label()).swatch([lf, le], [df, de]).radio(Some(c) == current))
            })
            .separator()
            .item(Item::new("ungroup", t!("tabs.groups.ungroup")))
            .item(Item::new("unpin-group", t!("navigation.group.unpin")))
    };
    tx.instant();
    popup::open_with_field(s, t!("tabs.groups.name.placeholder"), &g.name, lead, rename, recolor, rows, at, tx, move |s: &mut App, picked, tx| {
        tx.instant();
        match picked {
            Some("ungroup") => pins::update(s, |d| d.ungroup(&id)),
            Some("unpin-group") => pins::update(s, |d| d.unpin_group(&id)),
            _ => {}
        }
    });
}