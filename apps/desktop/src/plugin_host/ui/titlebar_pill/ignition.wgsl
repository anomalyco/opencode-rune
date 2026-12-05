// Ignition: the Update pill's light, drawn on the GPU (`ignition.rs` packs the params).
//
// `fs_pill` runs over the pill itself and keeps every glow inside its capsule: a fine ice-cyan
// specular line along the top edge (static at rest), a highlight that travels once along the
// border as it opens, the pool of light under the arrow (cobalt edge, ice-cyan core) that swells
// as it's held, the flare when it's let go, and the comet that the flaring pool spins up into
// in the icon's own 12 pt box while the update installs, reeling back in when it's done.
// `fs_fx` runs on a pointer-transparent layer around the icon for the only light that leaves
// the pill: a soft aura as it arrives and when it's let go. Nothing is a hard outline or white.
//
// Params (`rune_param`): 0 icon at the left end, 1 dark, 2 hover at, 3 leave at, 4 press at,
// 5 charge at release, 6 released at, 7 arrival at, 8 spare, 9 hovered, 10 glow strength,
// 11 flicker, 12 pill height, 13 clock on, 14 charge seconds, 15 now, 16-18 cobalt glow,
// 20-22 ice highlight (sRGB), 24-25 the icon's centre on the fx layer, 26 installing since,
// 27 done installing at. Times are `Tx::clock` seconds from the pill's origin, "now" included
// (a `Live` the poll publishes); -1e6 means never. `u_rune.time` pauses while the window
// idles, so it only paces the flicker.

const TAU: f32 = 6.28318531;
const PI: f32 = 3.14159265;

fn sat(x: f32) -> f32 { return clamp(x, 0.0, 1.0); }
fn hash(n: f32) -> f32 { return fract(sin(n * 127.1 + 311.7) * 43758.5453); }
fn noise(x: f32) -> f32 {
    let i = floor(x);
    let f = fract(x);
    let u = f * f * (3.0 - 2.0 * f);
    return mix(hash(i), hash(i + 1.0), u);
}
fn ease_in_out(x: f32) -> f32 { let t = sat(x); return t * t * (3.0 - 2.0 * t); }
fn ease_out(x: f32) -> f32 { let t = 1.0 - sat(x); return 1.0 - t * t * t; }

fn blend_space(rgb: vec3<f32>) -> vec3<f32> {
    if (u_rune.srgb_blend != 0u) { return rgb; }
    return rune_srgb_to_linear(rgb);
}

var<private> on_dark: bool;

// Light `k` of colour `rgb` over `acc`, premultiplied. On dark it adds light (`cover` keeps
// some coverage so it reads as glow); on a light pill it paints, never brighter than its
// coverage, so no channel clips.
fn lit(acc: vec4<f32>, rgb: vec3<f32>, k: f32, cover: f32) -> vec4<f32> {
    let kk = max(k, 0.0);
    let a = sat(kk * cover);
    let src = vec4<f32>(blend_space(rgb) * select(a, kk, on_dark), a);
    return src + acc * (1.0 - src.a);
}

struct Ig {
    t: f32,
    live: bool,
    glyph_left: bool,
    dark: bool,
    hovered: bool,
    hover_t: f32,
    ignite: f32,
    charge: f32,
    flare_t: f32,
    flare_power: f32,
    arrive: f32,
    // Seconds installing (still counting while it reels in), whether it is, and seconds since
    // it finished (-1 unless reeling in).
    busy_t: f32,
    installing: bool,
    reel: f32,
    // How much the install owns the light: it takes it from the pool, and gives it back.
    busy_vis: f32,
    power: f32,
    side: f32,
    flicker: f32,
    glow: vec3<f32>,
    ice: vec3<f32>,
};

fn since(at: f32, t: f32) -> f32 {
    if (at < -100000.0) { return -1.0; }
    return t - at;
}

fn ig() -> Ig {
    var s: Ig;
    let t = rune_param(15u);
    s.t = u_rune.time;
    s.live = rune_param(13u) > 0.5;
    s.glyph_left = rune_param(0u) > 0.5;
    s.dark = rune_param(1u) > 0.5;
    on_dark = s.dark;
    s.hovered = rune_param(9u) > 0.5;
    s.power = rune_param(10u);
    s.flicker = rune_param(11u);
    s.side = rune_param(12u);
    s.glow = vec3<f32>(rune_param(16u), rune_param(17u), rune_param(18u));
    s.ice = vec3<f32>(rune_param(20u), rune_param(21u), rune_param(22u));
    let hover_t = since(rune_param(2u), t);
    let leave_t = since(rune_param(3u), t);
    let press_t = since(rune_param(4u), t);
    s.flare_t = since(rune_param(6u), t);
    s.flare_power = rune_param(5u);
    s.arrive = since(rune_param(7u), t);
    s.hover_t = select(-1.0, hover_t, s.hovered);
    var ignite = 0.0;
    if (s.hovered) {
        // The pool lights as the arrow dips into it.
        ignite = ease_in_out((hover_t - 0.04) / 0.3);
    } else if (leave_t >= 0.0) {
        ignite = 1.0 - ease_in_out(leave_t / 0.3);
    }
    if (press_t >= 0.0) { ignite = max(ignite, sat(press_t / 0.12)); }
    // Installing, the pool hands its light to the comet, and takes it back only if the pointer
    // is still there when it's done.
    let busy_t = since(rune_param(26u), t);
    let idle_t = since(rune_param(27u), t);
    s.busy_t = busy_t;
    s.installing = busy_t >= 0.0 && (idle_t < 0.0 || idle_t > busy_t);
    s.reel = -1.0;
    if (!s.installing && idle_t >= 0.0 && busy_t >= idle_t) { s.reel = idle_t; }
    var vis = 0.0;
    if (s.installing) {
        vis = ease_out(busy_t / 0.18);
    } else if (s.reel >= 0.0) {
        vis = 1.0 - ease_in_out(s.reel / 0.32);
    }
    s.busy_vis = vis;
    s.ignite = ignite * (1.0 - vis);
    var charge = 0.0;
    if (press_t >= 0.0) { charge = ease_in_out(press_t / max(rune_param(14u), 0.05)); }
    s.charge = charge;
    return s;
}

@fragment
fn fs_pill(in: RuneShaderIn) -> @location(0) vec4<f32> {
    let s = ig();
    let size = u_rune.size;
    let pt = in.uv * size;
    let r = max(size.y * 0.5, 1.0);
    let cx = clamp(pt.x, r, max(r, size.x - r));
    let rel = pt - vec2<f32>(cx, r);
    let d = length(rel) - r;
    let n = rel / max(length(rel), 0.001);
    let g = vec2<f32>(select(size.x - r, r, s.glyph_left), r);
    let base = rune_sample(in.uv);
    let inside = sat(0.5 - d);
    let dk = s.dark;
    let cover = select(0.85, 0.28, dk);
    var acc = vec4<f32>(0.0);

    // A fine specular line just inside the top edge.
    let bz = (d + 0.85) / 0.5;
    let band = exp(-bz * bz) * inside;
    let top = sat(0.5 - 0.5 * n.y);
    acc = lit(acc, select(vec3<f32>(1.0), s.ice, dk), band * top * top * select(0.3, 0.2, dk), select(0.9, 0.45, dk));
    if (!s.live) { return acc + base * (1.0 - acc.a); }

    // As it opens, a highlight travels once along the border (never across the label).
    if (s.hover_t >= 0.0 && s.hover_t < 1.2) {
        let along = select(size.x - pt.x, pt.x, s.glyph_left);
        let head = mix(r * 0.3, size.x + r * 0.5, ease_in_out(s.hover_t / 0.9));
        let hz = (along - head) / 6.0;
        let k = exp(-hz * hz) * (1.0 - sat((s.hover_t - 0.8) / 0.35));
        acc = lit(acc, mix(s.glow, s.ice, 0.55), band * k * select(0.7, 0.75, dk), cover);
    }

    // The flare as it's let go, the glow as it arrives.
    var flare = 0.0;
    if (s.flare_t >= 0.0 && s.flare_t < 1.0) { flare = sat(s.flare_t / 0.04) * exp(-s.flare_t * 6.0) * (0.6 + 0.5 * s.flare_power); }
    var warm = 0.0;
    if (s.arrive >= 0.0 && s.arrive < 1.5) { warm = sat(s.arrive / 0.08) * exp(-s.arrive * 3.0); }

    // The pool of light under the arrow's tip: it backlights the icon's end of the pill from
    // within, cobalt at the edge and ice-cyan at the core, sinking and swelling as it's held.
    let pool_c = g + vec2<f32>(0.0, r * 0.56 + 0.5 * s.charge);
    let q = (pt - pool_c) / vec2<f32>(r * (0.62 + 0.2 * s.charge + 0.2 * flare), r * (0.34 + 0.1 * s.charge + 0.12 * flare));
    let pd = dot(q, q);
    let flick = 1.0 - 0.09 * s.flicker * noise(s.t * 6.5);
    let pool = (0.6 * s.ignite + 0.55 * s.charge + flare) * s.power * flick;
    acc = lit(acc, s.glow, exp(-pd * 0.8) * pool * select(0.45, 0.95, dk) * inside, cover);
    acc = lit(acc, s.ice, exp(-pd * 3.2) * pool * select(0.26, 0.55, dk) * inside, cover);
    let bd = length(pt - g) / r;
    let back = (0.18 * s.ignite + 0.25 * s.charge + 0.5 * flare + 0.45 * warm) * s.power;
    acc = lit(acc, s.glow, exp(-bd * bd * 1.3) * back * select(0.5, 0.9, dk) * inside, cover);
    // A charged rim warms from cobalt to ice.
    acc = lit(acc, s.glow, band * (0.3 * s.charge + 0.3 * warm) * s.power, cover);

    // Installing: the flaring pool spins up into a comet in the icon's own 12 pt box. It starts
    // at the bottom, where the arrow's tip and the pool were, easing up to speed as its tail
    // sweeps open and its ring blooms out, over a soft backlight of the same light. When the
    // install ends the tail reels into the head, still turning, as it fades.
    if (s.installing || s.reel >= 0.0) {
        let st = max(s.busy_t, 0.0);
        let open = ease_out(st / 0.3);
        var span = 0.58 * open;
        var fade = sat(st / 0.06);
        if (s.reel >= 0.0) {
            span = 0.58 * ease_out((s.busy_t - s.reel) / 0.3) * (1.0 - ease_in_out(s.reel / 0.2));
            fade = 1.0 - ease_in_out(s.reel / 0.18);
        }
        let spun = st - 0.12 * (1.0 - exp(-st / 0.12));
        let head_a = PI * 0.5 + TAU * spun / 0.95;
        let hdir = vec2<f32>(cos(head_a), sin(head_a));
        let sc = s.side / 28.0;
        let rad = (2.6 + s.side * 0.107) * (0.78 + 0.22 * open);
        let px = 1.0 / max(u_rune.scale, 0.5);

        // The backlight leans toward the head as it goes round.
        let bq = length(pt - (g + hdir * rad * 0.35)) / (r * 0.75);
        acc = lit(acc, s.glow, exp(-bq * bq * 1.6) * 0.3 * s.busy_vis * s.power * select(0.5, 0.9, dk) * inside, cover);

        let stroke_cover = select(1.0, 0.6, dk);
        let v = pt - g;
        let dr = length(v) - rad;
        let ang = atan2(v.y, select(v.x, 1e-5, abs(v.x) < 1e-5 && abs(v.y) < 1e-5));
        let behind = fract((head_a - ang) / TAU);
        if (span > 0.001 && behind < span) {
            // 1 at the head, 0 at the tail's end: it thins and dims, cobalt into ice.
            let k = 1.0 - behind / span;
            let hw = (0.3 + 0.42 * k) * sc;
            let edge = 1.0 - smoothstep(hw - 0.5 * px, hw + 0.5 * px, abs(dr));
            let inten = k * (2.0 - k);
            acc = lit(acc, mix(s.glow, s.ice, k * k * k), edge * inten * fade * select(0.95, 1.1, dk), stroke_cover);
        }
        let hd = length(pt - (g + hdir * rad));
        let hr = 0.78 * sc * (0.35 + 0.65 * fade);
        let head = 1.0 - smoothstep(hr - 0.5 * px, hr + 0.5 * px, hd);
        let halo = exp(-hd * hd / (1.6 * sc * sc)) * 0.35;
        acc = lit(acc, s.ice, halo * fade * s.power, cover);
        acc = lit(acc, s.ice, head * fade * select(1.0, 1.15, dk), stroke_cover);
    }
    return acc + base * (1.0 - acc.a);
}

@fragment
fn fs_fx(in: RuneShaderIn) -> @location(0) vec4<f32> {
    let s = ig();
    if (!s.live) { return vec4<f32>(0.0); }
    let pt = in.uv * u_rune.size;
    let g = vec2<f32>(rune_param(24u), rune_param(25u));
    let r = max(s.side * 0.5, 1.0);
    let cover = select(0.75, 0.3, s.dark);
    var acc = vec4<f32>(0.0);

    // Arrival: the pill pops in closed, a circle, and a soft aura swells off its edge and settles.
    if (s.arrive >= 0.0 && s.arrive < 1.3) {
        let len = length(pt - g);
        let dist = max(len - r, 0.0);
        let ta = s.arrive;
        let env = sat(ta / 0.1) * exp(-ta * 3.4);
        let sig = 2.2 + 3.5 * ease_in_out(ta / 0.6);
        let indigo = mix(s.glow, vec3<f32>(0.42, 0.36, 1.0), 0.35);
        acc = lit(acc, indigo, exp(-dist * dist / (2.0 * sig * sig)) * env * 0.6 * smoothstep(r - 0.4, r + 0.6, len) * s.power, cover);
    }

    // Let go, the pill is open, a capsule: an aura pulses off the icon's end and fades along the
    // long edges, never over the pill.
    if (s.flare_t >= 0.0 && s.flare_t < 1.0) {
        let toward = (pt.x - g.x) * select(-1.0, 1.0, s.glyph_left);
        let len = select(length(pt - g), abs(pt.y - g.y), toward > 0.0);
        let dist = max(len - r, 0.0);
        let az = max(toward, 0.0) / 14.0;
        let along = exp(-az * az);
        let env = sat(s.flare_t / 0.04) * exp(-s.flare_t * 6.5) * (0.6 + 0.5 * s.flare_power);
        acc = lit(acc, s.glow, exp(-dist * dist / 18.0) * env * 0.5 * smoothstep(r - 0.4, r + 0.6, len) * along * s.power, cover);
    }
    return acc;
}
