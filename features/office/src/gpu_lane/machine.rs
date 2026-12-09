//! Pure explicit state machine for the optional Office shared-fence GPU frame lane.
//!
//! Zero I/O, zero locks, zero globals, zero `unsafe` code.

use std::collections::HashMap;

use office_protocol::gpu::{
    fence_handle_name, frame_byte_size, is_valid_handle_name, is_valid_session_nonce,
    texture_handle_name,
};
use office_protocol::{
    AdapterLuid, GPU_LANE_VERSION, GpuAlphaMode, GpuColorSpace, GpuLaneCapabilities,
    GpuLaneOffer, GpuLaneStatus, GpuPixelFormat, GpuPoolSlot, GpuTransportKind,
    MAX_GPU_POOL_BYTES, MAX_GPU_POOL_SLOTS,
};

/// In-flight host offer awaiting `Response::GpuLane`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingOffer {
    pub epoch: u64,
    pub luid: AdapterLuid,
    pub nonce: String,
    pub max_slots: u32,
    pub max_pool_bytes: u64,
}

/// Active validated shared texture pool slot registered by the engine for the current epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredSlot {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub byte_size: u64,
    pub texture_name: String,
    pub release_fence_name: String,
}

/// Per-slot monotonic watermarks preserved across retire/re-register within an epoch so a peer
/// cannot roll back generation or per-slot release-fence ordering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotWatermark {
    pub last_generation: u64,
    pub last_release_fence_value: u64,
}

/// Explicit state machine for the optional Office GPU frame lane.
///
/// `FallbackBytes` <-> `Negotiating` -> `Active { epoch, luid, slots, .. }` -> `FallbackBytes`.
#[derive(Clone, Debug)]
pub enum GpuLaneState {
    /// Engine advertised compatible GPU capabilities; awaiting host adapter LUID or engine reply.
    Negotiating {
        caps: GpuLaneCapabilities,
        pending: Option<PendingOffer>,
    },
    /// Same-adapter shared-fence GPU frame lane is active for `epoch`.
    Active {
        caps: GpuLaneCapabilities,
        epoch: u64,
        luid: AdapterLuid,
        nonce: String,
        max_slots: u32,
        max_pool_bytes: u64,
        slots: HashMap<u32, RegisteredSlot>,
        watermarks: HashMap<u32, SlotWatermark>,
    },
    /// Standard RGBA8 stdio byte pipe (before `Hello`, old engine, non-Windows, missing or
    /// mismatched LUID, device loss, validation/import error, or stopped sidecar).
    FallbackBytes {
        reason: String,
        /// Retained when fallback was adapter-scoped so switching to a distinct adapter LUID can
        /// renegotiate cleanly on a higher epoch without restarting the sidecar.
        caps: Option<GpuLaneCapabilities>,
        /// Adapter LUID that already declined or failed, preventing infinite retry loops.
        failed_luid: Option<AdapterLuid>,
    },
}

impl Default for GpuLaneState {
    fn default() -> Self {
        Self::FallbackBytes {
            reason: "office engine not started".to_owned(),
            caps: None,
            failed_luid: None,
        }
    }
}

/// Pure input events driving [`step`].
pub(crate) enum GpuLaneEvent {
    EngineHello {
        caps: Option<GpuLaneCapabilities>,
        host_luid: Option<AdapterLuid>,
        epoch: u64,
        nonce: String,
        enabled: bool,
    },
    #[cfg(target_os = "windows")]
    HostAdapterChanged {
        luid: Option<AdapterLuid>,
        epoch: u64,
        nonce: String,
        enabled: bool,
    },
    EngineStatus(GpuLaneStatus),
    RegisterSlot(GpuPoolSlot),
    RetireSlot {
        epoch: u64,
        slot_id: u32,
        generation: u64,
    },
    #[cfg(target_os = "windows")]
    ImportFailed {
        epoch: u64,
        reason: String,
    },
    EngineStopped,
}

/// Pure side-effects returned by [`step`] for the caller to execute outside the state lock.
pub(crate) enum GpuLaneEffect {
    SendConfigure(GpuLaneOffer),
    SendDisable { epoch: u64, reason: String },
    InvalidatePending,
}

/// Pure transition function for [`GpuLaneState`]; performs zero I/O or locking.
pub(crate) fn step(state: &mut GpuLaneState, event: GpuLaneEvent) -> Vec<GpuLaneEffect> {
    match event {
        GpuLaneEvent::EngineHello { caps: None, .. } => {
            *state = GpuLaneState::FallbackBytes {
                reason: "engine does not advertise GPU frame lane capability".to_owned(),
                caps: None,
                failed_luid: None,
            };
            vec![GpuLaneEffect::InvalidatePending]
        }
        GpuLaneEvent::EngineHello { enabled: false, .. } => {
            *state = GpuLaneState::FallbackBytes {
                reason: "GPU frame lane unavailable or disabled on this host".to_owned(),
                caps: None,
                failed_luid: None,
            };
            vec![GpuLaneEffect::InvalidatePending]
        }
        GpuLaneEvent::EngineHello { caps: Some(caps), host_luid, epoch, nonce, enabled: true } => {
            if !caps.supports_windows_d3d12() {
                *state = GpuLaneState::FallbackBytes {
                    reason: "incompatible engine GPU frame lane capabilities".to_owned(),
                    caps: None,
                    failed_luid: None,
                };
                return vec![GpuLaneEffect::InvalidatePending];
            }
            match host_luid {
                Some(luid) if is_valid_session_nonce(&nonce) && epoch > 0 => {
                    let (pending, offer) = build_offer(&caps, epoch, luid, nonce);
                    *state = GpuLaneState::Negotiating { caps, pending: Some(pending) };
                    vec![GpuLaneEffect::InvalidatePending, GpuLaneEffect::SendConfigure(offer)]
                }
                _ => {
                    *state = GpuLaneState::Negotiating { caps, pending: None };
                    vec![GpuLaneEffect::InvalidatePending]
                }
            }
        }
        #[cfg(target_os = "windows")]
        GpuLaneEvent::HostAdapterChanged { luid, epoch, nonce, enabled } => {
            if !enabled {
                return disable_active_or_pending(
                    state,
                    "GPU frame lane disabled on host".to_owned(),
                    None,
                    None,
                );
            }
            match (&*state, luid) {
                (GpuLaneState::Active { luid: cur, .. }, Some(next)) if *cur == next => Vec::new(),
                (GpuLaneState::Negotiating { pending: Some(p), .. }, Some(next)) if p.luid == next => Vec::new(),
                (GpuLaneState::FallbackBytes { failed_luid: Some(failed), .. }, Some(next))
                    if *failed == next =>
                {
                    Vec::new()
                }
                (GpuLaneState::FallbackBytes { caps: None, .. }, _) => Vec::new(),
                (_, None) => {
                    let prev_caps = take_caps(state);
                    disable_active_or_pending(
                        state,
                        "host D3D12 adapter LUID unavailable".to_owned(),
                        prev_caps,
                        None,
                    )
                }
                (_, Some(next)) => {
                    let Some(caps) = take_caps(state) else {
                        return Vec::new();
                    };
                    if !caps.supports_windows_d3d12() || !is_valid_session_nonce(&nonce) || epoch == 0 {
                        return Vec::new();
                    }
                    let (pending, offer) = build_offer(&caps, epoch, next, nonce);
                    *state = GpuLaneState::Negotiating { caps, pending: Some(pending) };
                    vec![GpuLaneEffect::InvalidatePending, GpuLaneEffect::SendConfigure(offer)]
                }
            }
        }
        GpuLaneEvent::EngineStatus(GpuLaneStatus::Active {
            epoch,
            transport,
            adapter_luid,
            format,
            color_space,
            alpha,
            max_slots,
            max_pool_bytes,
        }) => {
            let matches_pending = matches!(
                &*state,
                GpuLaneState::Negotiating { pending: Some(p), .. } if p.epoch == epoch
            );
            if !matches_pending {
                return Vec::new();
            }
            let prev = std::mem::take(state);
            let GpuLaneState::Negotiating { caps, pending: Some(p) } = prev else {
                return Vec::new();
            };
            let valid = transport == GpuTransportKind::WindowsD3d12SharedFence
                && adapter_luid == p.luid
                && format == GpuPixelFormat::Bgra8Unorm
                && color_space == GpuColorSpace::Srgb
                && alpha == GpuAlphaMode::Straight
                && max_slots >= 1
                && max_slots <= p.max_slots
                && max_pool_bytes >= 4
                && max_pool_bytes <= p.max_pool_bytes;
            if valid {
                *state = GpuLaneState::Active {
                    caps,
                    epoch,
                    luid: p.luid,
                    nonce: p.nonce,
                    max_slots,
                    max_pool_bytes,
                    slots: HashMap::new(),
                    watermarks: HashMap::new(),
                };
                Vec::new()
            } else {
                let reason = "engine accepted mismatched GPU lane parameters".to_owned();
                *state = GpuLaneState::FallbackBytes {
                    reason: reason.clone(),
                    caps: Some(caps),
                    failed_luid: Some(p.luid),
                };
                vec![
                    GpuLaneEffect::SendDisable { epoch, reason },
                    GpuLaneEffect::InvalidatePending,
                ]
            }
        }
        GpuLaneEvent::EngineStatus(GpuLaneStatus::FallbackBytes { epoch, reason }) => match &*state {
            GpuLaneState::Negotiating { pending: Some(p), .. } if p.epoch == epoch => {
                let failed = p.luid;
                let caps = take_caps(state);
                *state = GpuLaneState::FallbackBytes { reason, caps, failed_luid: Some(failed) };
                vec![GpuLaneEffect::InvalidatePending]
            }
            GpuLaneState::Active { epoch: cur, luid, .. } if *cur == epoch => {
                let failed = *luid;
                let caps = take_caps(state);
                *state = GpuLaneState::FallbackBytes { reason, caps, failed_luid: Some(failed) };
                vec![GpuLaneEffect::InvalidatePending]
            }
            _ => Vec::new(),
        },
        GpuLaneEvent::RegisterSlot(slot) => {
            let GpuLaneState::Active {
                epoch,
                nonce,
                max_slots,
                max_pool_bytes,
                slots,
                watermarks,
                ..
            } = state
            else {
                return Vec::new();
            };
            if slot.epoch != *epoch {
                return Vec::new();
            }
            match validate_slot_registration(&slot, *epoch, nonce, *max_slots, *max_pool_bytes, slots, watermarks) {
                Ok(entry) => {
                    let wm = watermarks.entry(slot.slot_id).or_default();
                    wm.last_generation = slot.generation;
                    slots.insert(slot.slot_id, entry);
                    Vec::new()
                }
                Err(reason) => {
                    let bad_epoch = *epoch;
                    eprintln!("office: rejected GPU slot registration ({reason}); falling back to RGBA8 bytes");
                    *state = GpuLaneState::FallbackBytes {
                        reason: reason.clone(),
                        caps: None,
                        failed_luid: None,
                    };
                    vec![
                        GpuLaneEffect::SendDisable { epoch: bad_epoch, reason },
                        GpuLaneEffect::InvalidatePending,
                    ]
                }
            }
        }
        GpuLaneEvent::RetireSlot { epoch, slot_id, generation } => {
            if let GpuLaneState::Active { epoch: cur, slots, .. } = state
                && *cur == epoch
                && slots.get(&slot_id).is_some_and(|s| s.generation == generation)
            {
                slots.remove(&slot_id);
            }
            Vec::new()
        }
        #[cfg(target_os = "windows")]
        GpuLaneEvent::ImportFailed { epoch, reason } => match &*state {
            GpuLaneState::Active { epoch: cur, luid, .. } if *cur == epoch => {
                let failed = *luid;
                let caps = take_caps(state);
                eprintln!("office: GPU frame import failed ({reason}); falling back to RGBA8 bytes");
                *state = GpuLaneState::FallbackBytes {
                    reason: reason.clone(),
                    caps,
                    failed_luid: Some(failed),
                };
                vec![
                    GpuLaneEffect::SendDisable { epoch, reason },
                    GpuLaneEffect::InvalidatePending,
                ]
            }
            _ => Vec::new(),
        },
        GpuLaneEvent::EngineStopped => {
            *state = GpuLaneState::FallbackBytes {
                reason: "office engine stopped".to_owned(),
                caps: None,
                failed_luid: None,
            };
            vec![GpuLaneEffect::InvalidatePending]
        }
    }
}

fn build_offer(
    caps: &GpuLaneCapabilities,
    epoch: u64,
    luid: AdapterLuid,
    nonce: String,
) -> (PendingOffer, GpuLaneOffer) {
    let max_slots = caps.max_slots.min(MAX_GPU_POOL_SLOTS);
    let max_pool_bytes = caps.max_pool_bytes.min(MAX_GPU_POOL_BYTES);
    let pending = PendingOffer { epoch, luid, nonce: nonce.clone(), max_slots, max_pool_bytes };
    let offer = GpuLaneOffer {
        epoch,
        version: GPU_LANE_VERSION,
        transport: GpuTransportKind::WindowsD3d12SharedFence,
        adapter_luid: luid,
        format: GpuPixelFormat::Bgra8Unorm,
        color_space: GpuColorSpace::Srgb,
        alpha: GpuAlphaMode::Straight,
        session_nonce: nonce,
        max_slots,
        max_pool_bytes,
    };
    (pending, offer)
}

fn take_caps(state: &mut GpuLaneState) -> Option<GpuLaneCapabilities> {
    match state {
        GpuLaneState::Negotiating { caps, .. } | GpuLaneState::Active { caps, .. } => Some(caps.clone()),
        GpuLaneState::FallbackBytes { caps, .. } => caps.clone(),
    }
}

#[cfg(target_os = "windows")]
fn disable_active_or_pending(
    state: &mut GpuLaneState,
    reason: String,
    caps: Option<GpuLaneCapabilities>,
    failed_luid: Option<AdapterLuid>,
) -> Vec<GpuLaneEffect> {
    let old_epoch = match &*state {
        GpuLaneState::Active { epoch, .. } => Some(*epoch),
        GpuLaneState::Negotiating { pending: Some(p), .. } => Some(p.epoch),
        _ => None,
    };
    *state = GpuLaneState::FallbackBytes { reason: reason.clone(), caps, failed_luid };
    let mut effects = Vec::new();
    if let Some(epoch) = old_epoch {
        effects.push(GpuLaneEffect::SendDisable { epoch, reason });
    }
    effects.push(GpuLaneEffect::InvalidatePending);
    effects
}

fn validate_slot_registration(
    slot: &GpuPoolSlot,
    epoch: u64,
    nonce: &str,
    max_slots: u32,
    max_pool_bytes: u64,
    slots: &HashMap<u32, RegisteredSlot>,
    watermarks: &HashMap<u32, SlotWatermark>,
) -> Result<RegisteredSlot, String> {
    if slot.slot_id >= max_slots {
        return Err(format!("slot_id {} exceeds max_slots {max_slots}", slot.slot_id));
    }
    if slot.generation == 0 {
        return Err("slot generation must be non-zero".to_owned());
    }
    if let Some(wm) = watermarks.get(&slot.slot_id)
        && slot.generation <= wm.last_generation
    {
        return Err(format!(
            "slot {} generation {} is not strictly newer than {}",
            slot.slot_id, slot.generation, wm.last_generation
        ));
    }
    if slot.format != GpuPixelFormat::Bgra8Unorm {
        return Err("slot pixel format must be bgra8_unorm".to_owned());
    }
    if slot.color_space != GpuColorSpace::Srgb {
        return Err("slot color space must be srgb".to_owned());
    }
    if slot.alpha != GpuAlphaMode::Straight {
        return Err("slot alpha mode must be straight".to_owned());
    }
    let byte_size = frame_byte_size(slot.width, slot.height)
        .ok_or_else(|| format!("invalid slot dimensions {}x{}", slot.width, slot.height))?;
    let expected_tex = texture_handle_name(nonce, epoch, slot.slot_id, slot.generation);
    if slot.texture_name != expected_tex || !is_valid_handle_name(&slot.texture_name, nonce) {
        return Err("slot texture handle name failed session-prefix validation".to_owned());
    }
    let expected_fence = fence_handle_name(nonce, epoch, slot.slot_id);
    if slot.release_fence_name != expected_fence || !is_valid_handle_name(&slot.release_fence_name, nonce) {
        return Err("slot release fence handle name failed session-prefix validation".to_owned());
    }
    let other_bytes: u64 = slots
        .iter()
        .filter(|&(&id, _)| id != slot.slot_id)
        .map(|(_, s)| s.byte_size)
        .fold(0u64, u64::saturating_add);
    if other_bytes.saturating_add(byte_size) > max_pool_bytes {
        return Err(format!(
            "slot pool bytes {} exceed cap {max_pool_bytes}",
            other_bytes.saturating_add(byte_size)
        ));
    }
    Ok(RegisteredSlot {
        generation: slot.generation,
        width: slot.width,
        height: slot.height,
        byte_size,
        texture_name: slot.texture_name.clone(),
        release_fence_name: slot.release_fence_name.clone(),
    })
}
