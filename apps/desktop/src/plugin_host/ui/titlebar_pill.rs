//! A titlebar item's pill (Desktop's `TitlebarItemButton`, `titlebar-items.tsx`,
//! `titlebar-items.css`): a round blue-tinted pill over `bg-deep` holding its icon, which grows on
//! hover or focus to show its label (11/16 at 530). In the titlebar it is 20 across with the
//! label before the icon; in the sidebar's footer (`vertical`) 28 across with the label after it.
//!
//! It springs open and shut (Desktop snaps), its label sliding out from beside the icon as the
//! pill widens and fading before the closing edge reaches it. The Updater's pill is a little
//! jewel (`ignition`): it pops in on a soft aura and rests still behind a fine specular edge. On
//! hover the arrow dips into a pool of light that comes up inside the pill; held, the pill
//! squeezes and the pool swells; let go, it flares, and a comet loads in the icon's box while
//! the update installs. Reduce Motion lands all of it at once and draws none of the light.

use opencode_ui::focus::FocusExt;
use rune::{Curve, Easing, El, ElementShader, MotionIntent, Phase, Spring, SpringPair, Transition, Tx, el, row, text};
use rune_knobs::{Group, Knob};

use crate::App;
use crate::palette::Pal;

mod ignition;

pub use ignition::Ignition;

/// Desktop's default titlebar item icon: a download arrow (`titlebar-items.tsx`).
pub static DOWNLOAD: rune::Icon = rune::Icon { name: "titlebar-download", view: 14.0, body: r#"<path d="M7 11V3M3.5 7.63128L7 11L10.5 7.63128" stroke="currentColor" fill="none"/>"# };

pub const OPEN: Knob = Knob::new("Pill open", 0.12, 0.8, 0.42).step(0.01).about("Spring seconds to grow out");
pub const BOUNCE: Knob = Knob::new("Pill bounce", 0.0, 0.6, 0.3).step(0.01).about("Overshoot as it grows out");
pub const CLOSE: Knob = Knob::new("Pill close", 0.1, 0.5, 0.22).step(0.01).about("Spring seconds to shrink back");
pub const DIP: Knob = Knob::new("Arrow dip", 0.0, 0.8, 0.55).step(0.01).about("Bounce as the arrow dips on hover");
pub const GLOW: Knob = Knob::new("Glow", 0.0, 2.0, 1.0).step(0.05).about("Brightness of the pool and flare");
pub const FLICKER: Knob = Knob::new("Flicker", 0.0, 2.0, 1.0).step(0.05).about("Slow shimmer in the lit pool");
pub const CHARGE: Knob = Knob::new("Charge", 0.3, 2.0, 0.9).step(0.05).about("Seconds held to reach full charge");

pub const GROUP: Group = Group::new("Update pill", "window", &[OPEN, BOUNCE, CLOSE, DIP, GLOW, FLICKER, CHARGE]);
rune_register::register!(crate::knobs::GROUP_LIST: Group = [GROUP]);

/// What a pill shows: its plugin's `show()` answer.
pub struct Pill {
    pub key: &'static str,
    pub label: String,
    pub title: Option<String>,
    pub icon: &'static rune::Icon,
    pub busy: bool,
}

/// `color-mix(in srgb, a n%, b)` for opaque `a` and `b`.
fn mix_srgb(a: rune::Color, b: rune::Color, n: f32) -> rune::Color {
    use rune::color::{srgb_decode, srgb_encode};
    let m = |x: f32, y: f32| srgb_decode(srgb_encode(x) * n + srgb_encode(y) * (1.0 - n));
    rune::Color { r: m(a.r, b.r), g: m(a.g, b.g), b: m(a.b, b.b), a: a.a * n + b.a * (1.0 - n) }
}

fn reduced(s: &App) -> bool {
    *s.appearance_state.reduced_motion
}

/// The pointer entered (`inside`) or left pill `key`.
pub fn hover(s: &mut App, key: &'static str, inside: bool, busy: bool, tx: &mut Tx) {
    let now = inside.then_some(key);
    if s.plugins.titlebar_hover == now || !(inside || s.plugins.titlebar_hover == Some(key)) {
        return tx.live_only();
    }
    s.plugins.titlebar_hover = now;
    s.plugins.titlebar_ignition.entry(key).or_default().hovered(inside, busy, tx);
    tx.animated();
}

/// The pointer went down on pill `key`: it starts charging.
pub fn press(s: &mut App, key: &'static str, tx: &mut Tx) {
    if reduced(s) {
        return;
    }
    s.plugins.titlebar_ignition.entry(key).or_default().press(tx);
    tx.animated();
}

/// The press on pill `key` let go, over it (`over`) or not.
pub fn release(s: &mut App, key: &'static str, over: bool, tx: &mut Tx) {
    let charge = s.diag.knobs.get(&CHARGE);
    let Some(ig) = s.plugins.titlebar_ignition.get_mut(key) else { return };
    if ig.charging() {
        ig.release(over, charge, tx);
        tx.animated();
    }
}

/// Pill `key` ran its command (a click or a key): it flares, if a release hadn't already.
fn flare(s: &mut App, key: &'static str, tx: &mut Tx) {
    if !reduced(s) {
        s.plugins.titlebar_ignition.entry(key).or_default().flare(0.5, tx);
    }
}

/// Pill `key` mounted, installing or not: it starts afresh and arrives.
fn arrive(s: &mut App, key: &'static str, busy: bool, tx: &mut Tx) {
    let reduced = reduced(s);
    s.plugins.titlebar_ignition.entry(key).or_default().mount(busy, reduced, tx);
}

/// Pill `key` started or stopped installing: a marker keyed by `busy` mounts afresh on each
/// change and reports here once. Read first, so the first report of a pill writes nothing.
fn turn(s: &mut App, key: &'static str, busy: bool, tx: &mut Tx) {
    if rune::Tracked::untracked(&s.plugins).titlebar_ignition.get(key).map_or(!busy, |ig| ig.busy() == busy) {
        return tx.live_only();
    }
    let reduced = reduced(s);
    s.plugins.titlebar_ignition.entry(key).or_default().turn(busy, reduced, tx);
    if !reduced {
        tx.animated();
    }
}

/// Publishes "now" to each moving pill's shaders, and stops a pill's shader clock once its last
/// moment has played out. Runs every frame, so it writes the plugins state only then.
pub fn poll(s: &mut App, now: f64, tx: &mut Tx) -> bool {
    let mut done = false;
    for ig in rune::Tracked::untracked(&s.plugins).titlebar_ignition.values() {
        done |= ig.tick(now, tx);
    }
    if done {
        s.plugins.titlebar_ignition.values_mut().for_each(|ig| ig.settle(now));
    }
    done
}

/// `pill` as a titlebar (`vertical` false) or sidebar footer item; a press runs `press`.
pub fn view(app: &App, p: &Pal, vertical: bool, pill: Pill, press: Option<impl Fn(&mut App, &mut Tx) + 'static>) -> El {
    let k = &app.diag.knobs;
    let light_blue = (!p.dark).then(|| session_view::palette::token(false, "blue-700").unwrap_or(p.accent));
    let icon_color = light_blue.unwrap_or(p.v2.icon_accent);
    let label_color = light_blue.unwrap_or_else(|| session_view::palette::token(true, "text-text-accent").unwrap_or(p.accent));
    let tint = if p.dark { p.v2.icon_accent } else { p.bg_accent };
    let rest_fill = mix_srgb(tint, p.bg_deep, if p.dark { 0.20 } else { 0.10 });
    let hover_fill = mix_srgb(tint, p.bg_deep, if p.dark { 0.25 } else { 0.14 });
    let rtl = opencode_i18n::direction() == opencode_i18n::Direction::Rtl;
    let glyph_left = vertical != rtl;
    let closed_x = if glyph_left { -8.0 } else { 8.0 };
    let key = pill.key;
    let hovered = app.plugins.titlebar_hover == Some(key);
    let open = hovered || app.plugins.titlebar_focus.as_deref() == Some(key);
    let side = if vertical { 28.0 } else { 20.0 };
    let busy = pill.busy;
    let reduce = reduced(app);
    let ig = app.plugins.titlebar_ignition.get(key).cloned().unwrap_or_default();
    // The glyph swaps when the pill's light turns (`turn`), not a frame before it, so the arrow
    // and comet hand over together; until the pill has mounted, the plugin says.
    let installing = if reduce || !ig.seen() { busy } else { ig.busy() };
    let charging = ig.charging() && !installing;
    let primed = (hovered || charging) && !installing;
    let live = !reduce && ig.running(busy);
    let look = ignition::Look {
        glyph_left,
        dark: p.dark,
        side,
        hovered,
        live,
        glow: k.get(&GLOW),
        flicker: k.get(&FLICKER),
        charge_secs: k.get(&CHARGE),
    };
    // Opening overshoots past the label's 16 pt of room with an elastic follow-through; closing
    // never dips under the circle. The fill and label ride the same spring.
    let spring = if open { Spring::new(k.get(&OPEN), k.get(&BOUNCE)) } else { Spring::new(k.get(&CLOSE), 0.0) };
    let glyph = if installing {
        // While it installs the comet on the fx layer is the loader; Reduce Motion keeps the plain one.
        reduce.then(|| rune_kit::Loader::new().size(12.0).color(p.v2.icon_accent).build(crate::palette::kit(p)))
    } else {
        // Primed, the arrow dips into the pool and bobs back on a bouncy spring; held, it sinks
        // and squashes into it under a slow, heavy one. As the install starts it tucks down into
        // the flaring pool, which spins up into the comet; when it ends, it springs back out of
        // the comet as that reels in, never leaving an empty circle.
        let (dip, squash) = if charging { (1.6, 0.86) } else if primed { (1.2, 1.0) } else { (0.0, 1.0) };
        let swap = Transition::asymmetric(
            Transition::scale(0.65).combined(Transition::opacity()),
            Transition::offset(0.0, 3.0).combined(Transition::scale(0.4)).combined(Transition::opacity()),
        )
        .springs(SpringPair::new(Spring::new(0.32, 0.35), Spring::new(0.16, 0.0)));
        let bob = Spring::new(0.38, k.get(&DIP));
        Some(
            rune::icon(pill.icon, 14.0)
                .color(icon_color)
                .key(format!("plugin-titlebar-arrow-{key}"))
                .offset(0.0, dip)
                .offset_motion(if charging { Spring::new(0.55, 0.0) } else { bob })
                .scale(squash)
                .scale_motion(if charging { Spring::new(0.6, 0.0) } else { Spring::new(0.3, 0.5) })
                .transition(swap)
                .motion_intent(MotionIntent::OVERSHOOT),
        )
    };
    let glyph = row().size(side, side).center().children(glyph);
    let label = text(pill.label.clone())
        .font(rune::TextStyle::new(11.0, 530.0).lh(16.0))
        .color(label_color)
        .opacity(if open { 1.0 } else { 0.0 })
        .opacity_motion(if open { Curve::tween(0.2, Easing::cubic(0.0, 0.0, 0.58, 1.0)) } else { Curve::tween(0.08, Easing::cubic(0.42, 0.0, 1.0, 1.0)) })
        .offset(if open { 0.0 } else { closed_x }, 0.0)
        .offset_motion(Spring::new(k.get(if open { &OPEN } else { &CLOSE }), 0.0));
    let label = if vertical { label.ml(1.0).mr(16.0) } else { label.ml(8.0).mr(1.0) };
    let button_key = format!("plugin-titlebar-{key}");
    let inner = if vertical { row().child(glyph).child(label) } else { row().justify_end().child(label).child(glyph) };
    let mut button = inner
        .key(button_key.clone())
        .role("button")
        .label(pill.title.unwrap_or(pill.label))
        .h(side)
        .min_w(side)
        .center_y()
        .radius(side / 2.0)
        .focus_inset(p)
        .fill(if hovered { hover_fill } else { rest_fill })
        .clip_rounded(side / 2.0)
        .no_window_drag();
    if !open {
        button = button.w(side);
    }
    if busy {
        button = button.layer_opacity(if reduce { 0.6 } else { 1.0 }).disabled(true);
    } else if let Some(press) = press {
        // Held, the whole pill and its light squeeze in as the charge builds (below); let go,
        // it springs back. A pointer runs the command on letting go over the pill, however far
        // it wandered while held (a drag would swallow the press), and not once it left the
        // button or the window; a touch tap, the keyboard and assistive tech press it as usual.
        let press = std::rc::Rc::new(press);
        let on_up = press.clone();
        button = button
            .on_drag(move |s: &mut App, d: &mut rune::Drag, tx: &mut Tx| match d.phase {
                Phase::Down => crate::plugin_host::ui::titlebar_pill::press(s, key, tx),
                Phase::Up => {
                    let over = !d.cancelled() && tx.is_hovered(&button_key);
                    release(s, key, over, tx);
                    if over {
                        on_up(s, tx);
                    }
                }
                Phase::Move => tx.live_only(),
            })
            .on_press_tx(move |s: &mut App, tx: &mut Tx| {
                if tx.press_point().is_none() || tx.touch_tap() {
                    flare(s, key, tx);
                    press(s, tx);
                }
            });
    }
    let group = el()
        .key(format!("plugin-titlebar-wrap-{key}"))
        .h(side)
        .min_w(side)
        .radius(side / 2.0)
        .fill(p.bg_deep)
        .clip_rounded(side / 2.0)
        .no_window_drag()
        .motion(spring)
        .motion_intent(MotionIntent::OVERSHOOT)
        .shader(ElementShader::new(ignition::pill_shader()).clock(live).uniforms(ignition::uniforms(&ig, &look)))
        .on_hover_change(move |s: &mut App, inside: bool, tx: &mut Tx| hover(s, key, inside, busy, tx))
        .child(button);
    let group = if open { group } else { group.w(side) };
    // The light that spills past the pill: a layer centred on the icon, there only while it moves.
    let [fw, fh] = ignition::FX_SIZE;
    let [gx, gy] = ignition::FX_GLYPH;
    let (top, near) = (side / 2.0 - gy, side / 2.0 - gx);
    let fx = live.then(|| {
        let at = if glyph_left { el().pin(Some(near), Some(top), None, None) } else { el().pin(None, Some(top), Some(near), None) };
        at.key(format!("plugin-titlebar-fx-{key}")).size(fw, fh).shader(ElementShader::new(ignition::fx_shader()).clock(true).uniforms(ignition::uniforms(&ig, &look)))
    });
    // Arrival: a springy pop from a dot on a soft aura (the fx layer).
    let pop = Transition::scale(0.3).springs(SpringPair::new(Spring::new(0.5, 0.5), Spring::new(0.18, 0.0)));
    let squeeze = row()
        .h(side)
        .child(group)
        .children(fx)
        .scale(if charging { 0.93 } else { 1.0 })
        .scale_motion(if charging { Spring::new(0.75, 0.0) } else { Spring::new(0.42, 0.55) });
    let turned = el().key(format!("plugin-titlebar-busy-{key}-{busy}")).size(0.0, 0.0).pin(Some(0.0), Some(0.0), None, None).on_layout_tx(move |s: &mut App, _: [f32; 4], tx: &mut Tx| turn(s, key, busy, tx));
    row()
        .key(format!("plugin-titlebar-pill-{key}-{}", ig.generation))
        .h(side)
        .child(squeeze)
        .child(turned)
        .transition(pop)
        .on_mount(move |s: &mut App, tx: &mut Tx| arrive(s, key, busy, tx))
}