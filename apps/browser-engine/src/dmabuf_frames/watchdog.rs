//! First-displayable-frame liveness watchdog for Linux accelerated (`shared_texture_enabled = 1`) tabs.
//!
//! If Chromium's GPU process silently fails to deliver an accepted/displayable accelerated frame
//! for a visible tab (for example, on hybrid GPU mismatches or Wayland/XWayland DRI3 capture
//! failures where DOM/CDP screenshots still work), the pane would otherwise stay black forever.
//! This state machine nudges once with `invalidate` after `ACCEL_NUDGE_DELAY` and then triggers
//! one-way failover to direct CEF BGRA (`Transport::Bgra`) after `ACCEL_FAIL_DELAY`. It resets
//! cleanly on visibility loss or host/transport generation change, disarms permanently once any
//! accepted frame is delivered, and never loops.

use std::time::{Duration, Instant};

const ACCEL_NUDGE_DELAY: Duration = Duration::from_millis(1500);
const ACCEL_FAIL_DELAY: Duration = Duration::from_millis(3000);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccelWatchdog {
    #[default]
    Idle,
    Waiting {
        generation: u64,
        nudge_at: Instant,
        fail_at: Instant,
        nudged: bool,
    },
    Delivered,
    Tripped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogEffect {
    None,
    NudgeInvalidate,
    FailToBgra,
}

impl AccelWatchdog {
    pub fn new() -> Self {
        Self::Idle
    }

    pub fn wake_at(&self) -> Option<Instant> {
        match *self {
            Self::Waiting { nudge_at, nudged: false, .. } => Some(nudge_at),
            Self::Waiting { fail_at, nudged: true, .. } => Some(fail_at),
            Self::Idle | Self::Delivered | Self::Tripped => None,
        }
    }

    pub fn poll(
        &mut self,
        now: Instant,
        has_visible_accel_tab: bool,
        generation: u64,
        accel_seen: bool,
    ) -> WatchdogEffect {
        if accel_seen {
            *self = Self::Delivered;
            return WatchdogEffect::None;
        }
        match *self {
            Self::Delivered | Self::Tripped => WatchdogEffect::None,
            Self::Idle if has_visible_accel_tab => {
                *self = Self::Waiting {
                    generation,
                    nudge_at: now + ACCEL_NUDGE_DELAY,
                    fail_at: now + ACCEL_FAIL_DELAY,
                    nudged: false,
                };
                WatchdogEffect::None
            }
            Self::Idle => WatchdogEffect::None,
            Self::Waiting { .. } if !has_visible_accel_tab => {
                *self = Self::Idle;
                WatchdogEffect::None
            }
            Self::Waiting { generation: prev, .. } if prev != generation => {
                *self = Self::Waiting {
                    generation,
                    nudge_at: now + ACCEL_NUDGE_DELAY,
                    fail_at: now + ACCEL_FAIL_DELAY,
                    nudged: false,
                };
                WatchdogEffect::None
            }
            Self::Waiting { fail_at, .. } if now >= fail_at => {
                *self = Self::Tripped;
                WatchdogEffect::FailToBgra
            }
            Self::Waiting { generation, nudge_at, fail_at, nudged: false } if now >= nudge_at => {
                *self = Self::Waiting { generation, nudge_at, fail_at, nudged: true };
                WatchdogEffect::NudgeInvalidate
            }
            Self::Waiting { .. } => WatchdogEffect::None,
        }
    }
}
