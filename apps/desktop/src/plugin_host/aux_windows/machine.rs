//! Explicit state machine for plugin-contributed floating / auxiliary Rune windows
//! (`ctx:AddWindow` + `Windows` service).

use std::hash::{Hash, Hasher};

/// Explicit lifecycle phase for one plugin-contributed auxiliary window.
#[derive(Clone, Debug, PartialEq)]
pub enum AuxWindowPhase {
    /// Window is not open.
    Closed,
    /// OS window creation has been requested and is waiting for `on_created`.
    Opening {
        title: String,
        always_on_top: bool,
        x: Option<f64>,
        y: Option<f64>,
        width: f32,
        height: f32,
    },
    /// Auxiliary window is live.
    Open {
        title: String,
        always_on_top: bool,
        focused: bool,
        width: f32,
        height: f32,
    },
    /// Close requested; waiting for OS `on_close` teardown.
    Closing,
}

impl Default for AuxWindowPhase {
    fn default() -> Self {
        Self::Closed
    }
}

impl AuxWindowPhase {
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Opening { .. } | Self::Open { .. })
    }

    pub fn is_focused(&self) -> bool {
        matches!(self, Self::Open { focused: true, .. })
    }

    pub fn title(&self) -> Option<&str> {
        match self {
            Self::Opening { title, .. } | Self::Open { title, .. } => Some(title.as_str()),
            Self::Closed | Self::Closing => None,
        }
    }

    pub fn size(&self) -> Option<(f32, f32)> {
        match self {
            Self::Opening { width, height, .. } | Self::Open { width, height, .. } => Some((*width, *height)),
            Self::Closed | Self::Closing => None,
        }
    }

    pub fn version_hash(&self) -> u64 {
        let mut h = std::hash::DefaultHasher::new();
        match self {
            Self::Closed => 0u8.hash(&mut h),
            Self::Opening { title, always_on_top, width, height, .. } => {
                (1u8, title, *always_on_top, width.to_bits(), height.to_bits()).hash(&mut h);
            }
            Self::Open { title, always_on_top, focused, width, height } => {
                (2u8, title, *always_on_top, *focused, width.to_bits(), height.to_bits()).hash(&mut h);
            }
            Self::Closing => 3u8.hash(&mut h),
        }
        h.finish()
    }
}

/// Events driving [`step`].
#[derive(Clone, Debug)]
pub enum AuxWindowEvent {
    Open {
        title: String,
        always_on_top: bool,
        x: Option<f64>,
        y: Option<f64>,
        width: f32,
        height: f32,
    },
    Created,
    FocusChanged(bool),
    Resized { width: f32, height: f32 },
    SetTitle(String),
    SetAlwaysOnTop(bool),
    RequestFocus,
    RequestClose,
    Closed,
}

/// Side effects returned by [`step`] for the host to execute.
#[derive(Clone, Debug, PartialEq)]
pub enum AuxWindowEffect {
    SpawnWindow {
        title: String,
        always_on_top: bool,
        x: Option<f64>,
        y: Option<f64>,
        width: f32,
        height: f32,
    },
    ApplyTitle(String),
    ApplyAlwaysOnTop(bool),
    ApplyPosition(f64, f64),
    ApplySize(f32, f32),
    ApplyFocus,
    CloseOsWindow,
    FireOnClose,
    EmitChanged,
}

/// Pure transition function for [`AuxWindowPhase`].
pub fn step(phase: &mut AuxWindowPhase, event: AuxWindowEvent) -> Vec<AuxWindowEffect> {
    let mut effects = Vec::new();
    match event {
        AuxWindowEvent::Open { title, always_on_top, x, y, width, height } => match phase {
            AuxWindowPhase::Closed | AuxWindowPhase::Closing => {
                *phase = AuxWindowPhase::Opening {
                    title: title.clone(),
                    always_on_top,
                    x,
                    y,
                    width,
                    height,
                };
                effects.push(AuxWindowEffect::SpawnWindow {
                    title,
                    always_on_top,
                    x,
                    y,
                    width,
                    height,
                });
                effects.push(AuxWindowEffect::EmitChanged);
            }
            AuxWindowPhase::Opening { title: cur_t, always_on_top: cur_top, x: cur_x, y: cur_y, width: cur_w, height: cur_h } => {
                let mut moved = false;
                if *cur_t != title {
                    *cur_t = title.clone();
                    effects.push(AuxWindowEffect::ApplyTitle(title));
                    moved = true;
                }
                if *cur_top != always_on_top {
                    *cur_top = always_on_top;
                    effects.push(AuxWindowEffect::ApplyAlwaysOnTop(always_on_top));
                    moved = true;
                }
                if let (Some(nx), Some(ny)) = (x, y) {
                    *cur_x = Some(nx);
                    *cur_y = Some(ny);
                    effects.push(AuxWindowEffect::ApplyPosition(nx, ny));
                }
                if (*cur_w - width).abs() > 0.5 || (*cur_h - height).abs() > 0.5 {
                    *cur_w = width;
                    *cur_h = height;
                    effects.push(AuxWindowEffect::ApplySize(width, height));
                    moved = true;
                }
                effects.push(AuxWindowEffect::ApplyFocus);
                if moved {
                    effects.push(AuxWindowEffect::EmitChanged);
                }
            }
            AuxWindowPhase::Open { title: cur_t, always_on_top: cur_top, width: cur_w, height: cur_h, .. } => {
                let mut moved = false;
                if *cur_t != title {
                    *cur_t = title.clone();
                    effects.push(AuxWindowEffect::ApplyTitle(title));
                    moved = true;
                }
                if *cur_top != always_on_top {
                    *cur_top = always_on_top;
                    effects.push(AuxWindowEffect::ApplyAlwaysOnTop(always_on_top));
                    moved = true;
                }
                if let (Some(nx), Some(ny)) = (x, y) {
                    effects.push(AuxWindowEffect::ApplyPosition(nx, ny));
                }
                if (*cur_w - width).abs() > 0.5 || (*cur_h - height).abs() > 0.5 {
                    *cur_w = width;
                    *cur_h = height;
                    effects.push(AuxWindowEffect::ApplySize(width, height));
                    moved = true;
                }
                effects.push(AuxWindowEffect::ApplyFocus);
                if moved {
                    effects.push(AuxWindowEffect::EmitChanged);
                }
            }
        },
        AuxWindowEvent::Created => {
            if let AuxWindowPhase::Opening { title, always_on_top, width, height, .. } = phase {
                *phase = AuxWindowPhase::Open {
                    title: title.clone(),
                    always_on_top: *always_on_top,
                    focused: false,
                    width: *width,
                    height: *height,
                };
                effects.push(AuxWindowEffect::EmitChanged);
            }
        }
        AuxWindowEvent::FocusChanged(focused) => match phase {
            AuxWindowPhase::Opening { title, always_on_top, width, height, .. } => {
                *phase = AuxWindowPhase::Open {
                    title: title.clone(),
                    always_on_top: *always_on_top,
                    focused,
                    width: *width,
                    height: *height,
                };
                effects.push(AuxWindowEffect::EmitChanged);
            }
            AuxWindowPhase::Open { focused: cur, .. } if *cur != focused => {
                *cur = focused;
                effects.push(AuxWindowEffect::EmitChanged);
            }
            _ => {}
        },
        AuxWindowEvent::Resized { width, height } => match phase {
            AuxWindowPhase::Opening { width: w, height: h, .. }
            | AuxWindowPhase::Open { width: w, height: h, .. } => {
                if (*w - width).abs() > 0.5 || (*h - height).abs() > 0.5 {
                    *w = width;
                    *h = height;
                    effects.push(AuxWindowEffect::EmitChanged);
                }
            }
            AuxWindowPhase::Closed | AuxWindowPhase::Closing => {}
        },
        AuxWindowEvent::SetTitle(title) => match phase {
            AuxWindowPhase::Opening { title: cur, .. } | AuxWindowPhase::Open { title: cur, .. } => {
                if *cur != title {
                    *cur = title.clone();
                    effects.push(AuxWindowEffect::ApplyTitle(title));
                    effects.push(AuxWindowEffect::EmitChanged);
                }
            }
            AuxWindowPhase::Closed | AuxWindowPhase::Closing => {}
        },
        AuxWindowEvent::SetAlwaysOnTop(always_on_top) => match phase {
            AuxWindowPhase::Opening { always_on_top: cur, .. }
            | AuxWindowPhase::Open { always_on_top: cur, .. } => {
                if *cur != always_on_top {
                    *cur = always_on_top;
                    effects.push(AuxWindowEffect::ApplyAlwaysOnTop(always_on_top));
                    effects.push(AuxWindowEffect::EmitChanged);
                }
            }
            AuxWindowPhase::Closed | AuxWindowPhase::Closing => {}
        },
        AuxWindowEvent::RequestFocus => {
            if phase.is_open() {
                effects.push(AuxWindowEffect::ApplyFocus);
            }
        }
        AuxWindowEvent::RequestClose => {
            if phase.is_open() {
                *phase = AuxWindowPhase::Closing;
                effects.push(AuxWindowEffect::CloseOsWindow);
                effects.push(AuxWindowEffect::EmitChanged);
            }
        }
        AuxWindowEvent::Closed => {
            if !matches!(phase, AuxWindowPhase::Closed) {
                *phase = AuxWindowPhase::Closed;
                effects.push(AuxWindowEffect::FireOnClose);
                effects.push(AuxWindowEffect::EmitChanged);
            }
        }
    }
    effects
}
