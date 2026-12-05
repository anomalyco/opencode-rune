//! Ignition: the Update pill's light. Hovering lights a pool under the arrow, inside the pill,
//! holding swells it, letting go flares it, and a comet loads in the icon's box while the update
//! installs. `ignition.wgsl` draws it on the GPU: everything inside the capsule over the pill
//! itself, and only the soft auras as it arrives and when it's let go on a pointer-transparent
//! layer around the icon.
//!
//! Each moment is a time stamped on the window clock (`Tx::clock`), measured from an origin
//! the pill takes as it wakes from rest. The poll publishes "now" on the same clock to a `Live`
//! uniform every frame while something moves, and the shaders work out the rest from it; Rune's
//! own shader time (`u_rune.time`) pauses while the window idles, so it only paces the flicker
//! and the comet's spin. The shader clock runs only while something moves
//! (`Ignition::running`): a pill at rest draws nothing, and Reduce Motion never starts it.

use std::hash::{Hash, Hasher};
use std::sync::LazyLock;

use rune::{Live, ShaderSpec, ShaderUniforms, Tx};

const SOURCE: &str = include_str!("ignition.wgsl");
static PILL: LazyLock<ShaderSpec> = LazyLock::new(|| ShaderSpec::with_entry_point(SOURCE, "fs_pill"));
static FX: LazyLock<ShaderSpec> = LazyLock::new(|| ShaderSpec::with_entry_point(SOURCE, "fs_fx"));

/// The fx layer's size, and where the icon's centre sits on it: room all round for the auras.
pub const FX_SIZE: [f32; 2] = [72.0, 72.0];
pub const FX_GLYPH: [f32; 2] = [36.0, 36.0];

/// How long each moment keeps the clock running after it starts.
const ARRIVE_LIFE: f64 = 1.3;
const LEAVE_LIFE: f64 = 0.45;
const FLARE_LIFE: f64 = 1.0;
/// The comet reeling in and the arrow springing back once an install ends.
const EXIT_LIFE: f64 = 0.5;

pub fn pill_shader() -> &'static ShaderSpec {
    &PILL
}

pub fn fx_shader() -> &'static ShaderSpec {
    &FX
}

/// One pill's light: when each moment happened on the window clock.
#[derive(Clone, Debug)]
pub struct Ignition {
    /// The window clock when the pill last woke from rest; every stamp the shaders see counts
    /// from it, so their numbers stay small.
    origin: f64,
    /// Seconds since `origin` on the window clock, published by the poll while it moves.
    elapsed: Live<f32>,
    /// The pointer is over the pill.
    inside: bool,
    /// Installing, as the pill last showed it, and when that started and ended.
    busy: bool,
    busy_at: Option<f64>,
    idle_at: Option<f64>,
    hover_at: Option<f64>,
    leave_at: Option<f64>,
    press_at: Option<f64>,
    flare_at: Option<f64>,
    flare_power: f32,
    arrive_at: Option<f64>,
    seen: bool,
    /// Bumped to mount the pill afresh, so it arrives again (the story's A).
    pub generation: u32,
    /// The clock keeps running until this time for a moment that's still playing out.
    until: f64,
}

impl Default for Ignition {
    fn default() -> Self {
        Ignition {
            origin: 0.0,
            elapsed: Live::new(0.0),
            inside: false,
            busy: false,
            busy_at: None,
            idle_at: None,
            hover_at: None,
            leave_at: None,
            press_at: None,
            flare_at: None,
            flare_power: 0.0,
            arrive_at: None,
            seen: false,
            generation: 0,
            until: 0.0,
        }
    }
}

impl Hash for Ignition {
    fn hash<H: Hasher>(&self, h: &mut H) {
        (self.origin.to_bits(), self.inside, self.busy).hash(h);
        for t in [self.busy_at, self.idle_at, self.hover_at, self.leave_at, self.press_at, self.flare_at, self.arrive_at] {
            t.map(f64::to_bits).hash(h);
        }
        self.flare_power.to_bits().hash(h);
        (self.seen, self.generation, self.until.to_bits()).hash(h);
    }
}

impl Ignition {
    /// Whether the pointer is holding the pill down.
    pub fn charging(&self) -> bool {
        self.press_at.is_some()
    }

    /// Whether the shaders need the clock: primed, charging, installing or still settling.
    pub fn running(&self, busy: bool) -> bool {
        busy || self.moving()
    }

    /// Whether a moment is playing, so the shaders need "now".
    fn moving(&self) -> bool {
        self.inside || self.busy || self.charging() || self.until > 0.0
    }

    /// Whether the pill last showed as installing.
    pub fn busy(&self) -> bool {
        self.busy
    }

    /// The install started or ended: the comet spins up out of the pool from now, or reels in
    /// while the arrow springs back, keeping the clock on until it has. Under Reduce Motion it
    /// lands at once, settled.
    pub fn turn(&mut self, busy: bool, reduced: bool, tx: &mut Tx) {
        let now = tx.clock();
        if reduced {
            self.origin = now;
            self.elapsed.set(0.0);
            self.busy = busy;
            self.busy_at = busy.then_some(now - 1.0);
            self.idle_at = None;
            self.until = 0.0;
            return;
        }
        self.wake(now);
        self.busy = busy;
        if busy {
            self.busy_at = Some(now);
        } else {
            self.idle_at = Some(now);
            self.keep(now + EXIT_LIFE, tx);
        }
    }

    /// A moment starts at `now`: from rest, the stamps count from here.
    fn wake(&mut self, now: f64) {
        if !self.moving() {
            self.origin = now;
        }
        self.elapsed.set((now - self.origin) as f32);
    }

    fn keep(&mut self, until: f64, tx: &mut Tx) {
        self.until = self.until.max(until);
        tx.wake_at(self.until);
    }

    /// The pointer came in or left. Leaving an installing pill has nothing to fade: its pool is
    /// already out.
    pub fn hovered(&mut self, inside: bool, busy: bool, tx: &mut Tx) {
        let now = tx.clock();
        self.wake(now);
        self.inside = inside;
        if inside {
            self.hover_at = Some(now);
        } else {
            self.leave_at = Some(now);
            self.press_at = None;
            if !busy {
                self.keep(now + LEAVE_LIFE, tx);
            }
        }
    }

    pub fn press(&mut self, tx: &mut Tx) {
        let now = tx.clock();
        self.wake(now);
        self.press_at = Some(now);
    }

    /// The press let go: over the pill it flares with the charge it built in `charge_secs`.
    pub fn release(&mut self, over: bool, charge_secs: f32, tx: &mut Tx) {
        let now = tx.clock();
        let held = self.press_at.take().map_or(0.0, |at| now - at);
        if over {
            self.flare((held as f32 / charge_secs.max(0.05)).clamp(0.0, 1.0), tx);
        } else {
            self.keep(now + LEAVE_LIFE, tx);
        }
    }

    /// The flare as it's let go; a second call in the same event (the press after the drag's
    /// release) keeps the first's charge.
    pub fn flare(&mut self, power: f32, tx: &mut Tx) {
        let now = tx.clock();
        if self.flare_at == Some(now) {
            return;
        }
        self.wake(now);
        self.flare_at = Some(now);
        self.flare_power = power;
        self.keep(now + FLARE_LIFE, tx);
    }

    /// The pill mounted: it starts afresh, dropping whatever it was doing when it last left the
    /// tree (an install it vanished in), and arrives. Already installing, its comet shows at
    /// once, settled; Reduce Motion skips the arrival.
    pub fn mount(&mut self, busy: bool, reduced: bool, tx: &mut Tx) {
        let now = tx.clock();
        *self = Ignition { generation: self.generation, elapsed: self.elapsed.clone(), origin: now, seen: true, busy, ..Ignition::default() };
        self.elapsed.set(0.0);
        if busy {
            self.busy_at = Some(now - 1.0);
        }
        if !reduced {
            self.arrive_at = Some(now);
            self.keep(now + ARRIVE_LIFE, tx);
        }
    }

    /// Whether the pill has mounted.
    pub fn seen(&self) -> bool {
        self.seen
    }

    /// Mount the pill afresh so it arrives again.
    pub fn rearrive(&mut self) {
        *self = Ignition { generation: self.generation + 1, elapsed: self.elapsed.clone(), ..Ignition::default() };
    }

    /// The poll, through a shared borrow: publishes "now" while a moment plays and re-arms the
    /// wake for the one still settling. Returns whether a moment has played out (`settle`).
    pub fn tick(&self, now: f64, tx: &mut Tx) -> bool {
        if self.moving() {
            self.elapsed.set((now - self.origin) as f32);
        }
        if self.until <= 0.0 {
            return false;
        }
        if now + 1e-6 < self.until {
            tx.wake_at(self.until);
            return false;
        }
        true
    }

    /// The last moment has played out: the clock stops.
    pub fn settle(&mut self, now: f64) {
        if self.until > 0.0 && now + 1e-6 >= self.until {
            self.until = 0.0;
        }
    }
}

/// What the shaders need beyond the moments.
pub struct Look {
    pub glyph_left: bool,
    pub dark: bool,
    pub side: f32,
    pub hovered: bool,
    pub live: bool,
    pub glow: f32,
    pub flicker: f32,
    pub charge_secs: f32,
}

/// The params `ignition.wgsl` reads, in its order.
pub fn uniforms(ig: &Ignition, look: &Look) -> ShaderUniforms {
    let at = |t: Option<f64>| t.map_or(-1.0e6, |t| (t - ig.origin) as f32);
    let flag = |b: bool| if b { 1.0 } else { 0.0 };
    // Saturated cobalt glow and an ice-cyan highlight on dark; on light, cobalt and azure that
    // paint cleanly over the pale pill.
    let (glow, ice) = if look.dark { ([0.25, 0.43, 1.0, 1.0], [0.66, 0.9, 1.0, 1.0]) } else { ([0.14, 0.34, 1.0, 1.0], [0.04, 0.55, 1.0, 1.0]) };
    ShaderUniforms::new()
        .f32(flag(look.glyph_left))
        .f32(flag(look.dark))
        .f32(at(ig.hover_at))
        .f32(at(ig.leave_at))
        .f32(at(ig.press_at))
        .f32(ig.flare_power)
        .f32(at(ig.flare_at))
        .f32(at(ig.arrive_at))
        .f32(0.0)
        .f32(flag(look.hovered))
        .f32(look.glow)
        .f32(look.flicker)
        .f32(look.side)
        .f32(flag(look.live))
        .f32(look.charge_secs)
        .live_f32(&ig.elapsed)
        .vec4(glow)
        .vec4(ice)
        .vec2(FX_GLYPH)
        .f32(at(ig.busy_at))
        .f32(at(ig.idle_at))
}