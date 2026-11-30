//! `ui.embed` host node rendering: live isolated browser surface (main window or auxiliary
//! window forwarding) with clean fallback status frame on unsupported / `wasm32` / error states.

#[cfg(not(target_arch = "wasm32"))]
use rune::el;
use rune::{Align, El, col, icon, text};
use rune_luau::NodeArgs;
use rune_theme_opencode::icons as ic;

use super::{EMBEDS, EmbedPhase, UNAVAILABLE_MSG};
use crate::App;
use crate::palette::Pal;
use crate::plugin_host::cx::{self, Dep};
use crate::plugin_host::native::p;
use crate::view::{UI_MED, UI_SMALL};

/// `ui.embed` host node: renders a plugin-owned isolated web surface inside any panel, dialog,
/// slot, or floating auxiliary window.
pub fn view(a: &mut NodeArgs) -> Result<El, String> {
    let embed_id = a
        .string("embed")
        .filter(|s| !s.is_empty())
        .ok_or("ui.embed needs an `embed` id from Embeds:CreateAsync")?
        .to_owned();
    let radius = a.number("radius").map(|n| n.max(0.0) as f32).unwrap_or(0.0);
    let label = a.string("label").map(str::to_owned);
    let plugin = cx::rendering().ok_or("ui.embed draws only in a plugin render")?;
    let pal = p(a);
    cx::read(Dep::Embed(plugin.clone(), embed_id.clone()));
    cx::read(Dep::Browser);
    cx::with_app(|app| {
        let embeds = app.kernel.slots.get(&EMBEDS);
        let Some(entry) = embeds.get_owned(&plugin, &embed_id) else {
            return Ok(fallback_frame(
                &pal,
                &embed_id,
                label.as_deref().unwrap_or("Web Embed"),
                "Embed closed or unavailable.",
                radius,
            ));
        };
        let heading = label
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| (!entry.phase.title().is_empty()).then_some(entry.phase.title()))
            .or_else(|| (!entry.phase.url().is_empty()).then_some(entry.phase.url()))
            .unwrap_or("Web Embed");
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(tab_id) = entry.phase.tab_id()
                && !matches!(entry.phase, EmbedPhase::Error { .. })
                && !app.browser_unsupported()
                && app.workspace_panes.browser.host.tab(tab_id).is_some()
            {
                let scale = app.plugins.panel_scale.get().max(1.0);
                let surface = if let Some(parent_handle) = crate::plugin_host::aux_windows::aux_render_parent() {
                    aux_embed_surface(app, &embed_id, tab_id, scale, parent_handle)
                } else {
                    app.workspace_panes.browser.host.surface_el(
                        format!("plugin-embed-{embed_id}"),
                        tab_id,
                        scale / *app.zoom,
                        *app.zoom,
                        |s: &mut App| &mut s.workspace_panes.browser.host,
                        |s: &mut App, tid: u64| s.workspace_panes.browser.host.focus_tab(tid),
                    )
                };
                let mut frame = col()
                    .key(format!("plugin-embed-wrap-{embed_id}"))
                    .grow(1.0)
                    .min_h(0.0)
                    .w_full()
                    .fill(pal.bg_base);
                if let Some(lbl) = label {
                    frame = frame.label(lbl);
                }
                if radius > 0.0 {
                    frame = frame.radius(radius).clip_rounded(radius);
                }
                return Ok(frame.child(surface));
            }
        }
        let detail = entry.phase.error().unwrap_or(match entry.phase {
            EmbedPhase::Unavailable { .. } => UNAVAILABLE_MSG,
            EmbedPhase::Closed => "Embed closed.",
            EmbedPhase::Loading { .. } => "Loading embedded surface…",
            _ => "Embedded web surface unavailable.",
        });
        Ok(fallback_frame(&pal, &embed_id, heading, detail, radius))
    })
    .ok_or_else(|| "ui.embed draws only in a render".to_owned())?
}

/// Renders an embedded `NativeSurface` inside a plugin auxiliary window, forwarding layout and
/// input events back to the owning parent window's `BrowserHost`.
#[cfg(not(target_arch = "wasm32"))]
fn aux_embed_surface(
    app: &App,
    embed_id: &str,
    tab_id: u64,
    scale: f32,
    parent: rune::AppHandle<App>,
) -> El {
    let Some(tab) = app.workspace_panes.browser.host.tab(tab_id) else {
        return el().key(format!("plugin-embed-aux-{embed_id}"));
    };
    let p_layout = parent.clone();
    let p_move = parent.clone();
    let p_hover = parent.clone();
    let p_drag = parent.clone();
    let p_wheel = parent.clone();
    let p_key_down = parent.clone();
    let p_key_up = parent;
    el().key(format!("plugin-embed-aux-{embed_id}"))
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .w_full()
        .focusable(true)
        .native_surface(&tab.surface, rune::SurfaceFit::Fill)
        .surface_anchor(Align::Start, Align::Start)
        .surface_unscaled(true)
        .on_layout_tx(move |_: &mut App, [_, _, w, h], tx| {
            p_layout.update_if(move |parent_app, _| {
                parent_app.workspace_panes.browser.host.embed_resize(tab_id, w, h, scale);
                false
            });
            tx.live_only();
        })
        .on_pointer_move_local(move |_: &mut App, pt: rune::PointerEvent, tx| {
            let mods = tx.mods();
            p_move.update_if(move |parent_app, _| {
                parent_app.workspace_panes.browser.host.embed_mouse_move(tab_id, pt.x, pt.y, mods, false);
                false
            });
            tx.live_only();
        })
        .on_hover_change(move |_: &mut App, inside: bool, tx| {
            if !inside {
                let mods = tx.mods();
                p_hover.update_if(move |parent_app, _| {
                    parent_app.workspace_panes.browser.host.embed_mouse_move(tab_id, -1.0, -1.0, mods, true);
                    false
                });
            }
            tx.live_only();
        })
        .on_drag(move |_: &mut App, d: &mut rune::Drag, tx| {
            let mods = tx.mods();
            let btn = tx.button();
            let (phase, x, y, clicks) = (d.phase, d.x, d.y, d.clicks);
            p_drag.update_if(move |parent_app, _| {
                let host = &mut parent_app.workspace_panes.browser.host;
                match phase {
                    rune::Phase::Down => {
                        host.focus_tab(tab_id);
                        host.embed_mouse_button(tab_id, x, y, btn, false, clicks, mods);
                    }
                    rune::Phase::Move => host.embed_mouse_move(tab_id, x, y, mods, false),
                    rune::Phase::Up => host.embed_mouse_button(tab_id, x, y, btn, true, clicks, mods),
                }
                false
            });
            tx.live_only();
        })
        .on_wheel(move |_: &mut App, w: rune::WheelEvent, tx| {
            p_wheel.update_if(move |parent_app, _| {
                parent_app.workspace_panes.browser.host.embed_wheel(tab_id, w.x, w.y, w.dx, w.dy, w.mods);
                false
            });
            tx.live_only();
            true
        })
        .on_key(move |_: &mut App, ev: &rune::KeyEvent, tx| {
            let ev = ev.clone();
            p_key_down.update_if(move |parent_app, _| {
                parent_app.workspace_panes.browser.host.embed_key(tab_id, &ev, true);
                false
            });
            tx.live_only();
            true
        })
        .on_key_up(move |_: &mut App, ev: &rune::KeyEvent, tx| {
            let ev = ev.clone();
            p_key_up.update_if(move |parent_app, _| {
                parent_app.workspace_panes.browser.host.embed_key(tab_id, &ev, false);
                false
            });
            tx.live_only();
            true
        })
}

/// Clean fallback status frame when the web embed engine is unavailable, closed, or refused.
fn fallback_frame(pal: &Pal, embed_id: &str, heading: &str, detail: &str, radius: f32) -> El {
    let mut box_el = col()
        .key(format!("plugin-embed-fallback-{embed_id}"))
        .grow(1.0)
        .min_h(0.0)
        .w_full()
        .center()
        .padding(20.0)
        .gap(8.0)
        .fill(pal.bg_base)
        .border(1.0, pal.border)
        .child(icon(&ic::GLOBE, 20.0).color(pal.icon_muted))
        .child(text(heading.to_owned()).font(UI_MED).color(pal.text).truncate())
        .child(
            text(detail.to_owned())
                .font(UI_SMALL)
                .color(pal.muted)
                .wrap()
                .align(Align::Center)
                .max_w(340.0),
        );
    if radius > 0.0 {
        box_el = box_el.radius(radius).clip_rounded(radius);
    }
    box_el
}
