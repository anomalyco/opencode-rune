//! Per-window `PopupHost` bridge, effect executor, and lifecycle hooks for the session-tab hover
//! preview card.

#![forbid(unsafe_code)]

#[cfg(target_arch = "wasm32")]
mod imp {
    use std::sync::Arc;

    use opencode_kernel::Slot;
    use opencode_ui::palette::Pal;
    use rune::{Cx, Tx};

    use super::super::card::CardContent;
    use crate::App;

    #[derive(Default)]
    pub(in super::super) struct TabPreviewPopup;

    pub(in super::super) static TAB_PREVIEW_POPUP: Slot<TabPreviewPopup> = Slot::new();

    #[derive(Clone, Default)]
    pub(crate) struct PopupBridge;

    impl PopupBridge {
        pub(crate) fn new() -> Self {
            Self
        }
    }

    pub(crate) fn install(_: &mut App, _: PopupBridge) {}
    pub(in super::super) fn setup_waker(_: &mut App, _: rune::Waker) {}

    #[inline]
    pub(crate) fn wake_epoch(_: &App) -> u64 {
        0
    }

    #[inline]
    pub(crate) fn estimated_bytes(_: &App) -> usize {
        0
    }

    pub(crate) fn trim_idle(_: &App) {}
    pub(crate) fn on_window_focus(_: &mut App, _: bool, _: &mut Tx) {}

    pub(crate) fn on_visibility(s: &mut App, shown: bool, tx: &mut Tx) {
        if !shown {
            s.clear_preview(tx);
        }
    }

    pub(in super::super) fn on_close(_: &mut App) {}

    #[inline]
    pub(in super::super) fn bridge_of(_: &App) -> PopupBridge {
        PopupBridge
    }

    pub(in super::super) fn dismiss_from_scroll(_: &PopupBridge) {}
    pub(in super::super) fn sync_previewed(_: &App, _: Option<(&str, &str)>, _: &mut Tx) {}

    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn try_stage_native(
        _: &App,
        _: &str,
        _: &str,
        _: bool,
        _: &CardContent,
        _: &Arc<Pal>,
        _: &mut Cx<App>,
    ) -> bool {
        false
    }

    pub(in super::super) fn stage_none(_: &App) {}
    pub(crate) fn on_frame_drawn(_: &App) {}

    pub(in super::super) fn poll(_: &mut App, _: f64, _: &mut Tx) -> (bool, Option<String>) {
        (false, None)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;
    use std::sync::Arc;

    use opencode_kernel::Slot;
    use opencode_ui::palette::Pal;
    use rune::machine::{Effects, Seq};
    use rune::popup::{
        PopupDismissReason, PopupFallbackReason, PopupHost, PopupNotification, PopupOutcome,
        sanitize_scale_factor,
    };
    use rune::{Cx, Tx, WakeKey, Waker, WindowHandle};

    use super::super::card::CardContent;
    use super::super::machine::{
        DeferredParentReaction, DesiredNativePopup, FloatingEffect, FloatingEvent, FloatingState,
        PopupCardState, RetryWake, RetryWakeEffect, StagedState, build_placement, build_spec,
        measure_card_view_size, popup_card_view, step_floating, step_retry_wake,
    };
    use super::super::wants_native_popup;
    use crate::App;

    const POPUP_RETRY_WAKE_KEY: WakeKey = WakeKey::new(0x7461_6270_706f_7072);
    const LIVE_POPUP_RUNTIME_ESTIMATE_BYTES: usize = 16 * 1024;
    const IDLE_POPUP_HOST_ESTIMATE_BYTES: usize = 512;

    #[derive(Default)]
    struct PopupInner {
        parent: Option<WindowHandle>,
        waker: Option<Waker>,
        wake_epoch: Rc<Cell<u64>>,
        host: Option<PopupHost>,
        seq: Seq,
        state: FloatingState,
        staged: StagedState,
        deferred_parent: DeferredParentReaction,
        retry_wake: RetryWake,
    }

    struct ExecOutcome {
        redraw_parent: bool,
        rest_tab: Option<String>,
    }

    impl PopupInner {
        fn nudge_wake(&self) {
            self.wake_epoch.set(self.wake_epoch.get().wrapping_add(1));
            if let Some(w) = &self.waker {
                w();
            }
        }

        fn ensure_parent(&mut self, window_id: &str) -> Option<WindowHandle> {
            if let Some(p) = &self.parent {
                return Some(p.clone());
            }
            if !window_id.is_empty()
                && let Some(handle) = crate::windows::handle(window_id)
            {
                self.parent = Some(handle.clone());
                return Some(handle);
            }
            None
        }

        fn bind_host_waker(host: &mut PopupHost, waker: Option<&Waker>, epoch: &Rc<Cell<u64>>) {
            if let Some(w) = waker.cloned() {
                let ep = Rc::clone(epoch);
                host.set_waker(move || {
                    ep.set(ep.get().wrapping_add(1));
                    w();
                });
            } else {
                host.clear_waker();
            }
        }

        fn ensure_host(&mut self, window_id: &str) -> Option<&mut PopupHost> {
            let parent = self.ensure_parent(window_id)?;
            if self.host.is_none() {
                let mut host = PopupHost::for_window(parent);
                Self::bind_host_waker(&mut host, self.waker.as_ref(), &self.wake_epoch);
                self.host = Some(host);
            }
            self.host.as_mut()
        }

        fn run_effects(
            &mut self,
            window_id: &str,
            effects: Effects<FloatingEffect>,
        ) -> ExecOutcome {
            let mut out = ExecOutcome {
                redraw_parent: false,
                rest_tab: None,
            };
            let mut queue: Vec<FloatingEffect> = effects.into_iter().collect();
            let mut idx = 0;
            while idx < queue.len() {
                let effect =
                    std::mem::replace(&mut queue[idx], FloatingEffect::RequestParentRedraw);
                idx += 1;
                match effect {
                    FloatingEffect::OpenPopup {
                        attempt,
                        placement,
                        card,
                    } => {
                        let spec = build_spec(placement);
                        let outcome = match self.ensure_host(window_id) {
                            Some(host) => {
                                host.set_system_dark(card.pal.dark);
                                host.set_srgb_blend(card.srgb_blend);
                                host.open_stateful(&spec, move |_| card, popup_card_view)
                            }
                            None => PopupOutcome::FallbackInWindow(
                                PopupFallbackReason::ParentNotAvailable,
                            ),
                        };
                        let follow = match outcome {
                            PopupOutcome::Native(handle) => step_floating(
                                &mut self.seq,
                                &mut self.state,
                                FloatingEvent::OpenAccepted {
                                    attempt,
                                    popup_id: handle.id(),
                                },
                            ),
                            PopupOutcome::FallbackInWindow(reason) => step_floating(
                                &mut self.seq,
                                &mut self.state,
                                FloatingEvent::OpenDeclined { attempt, reason },
                            ),
                        };
                        queue.extend(follow);
                    }
                    FloatingEffect::UpdateCard { popup_id, card } => {
                        if let Some(host) = self.host.as_mut() {
                            host.set_system_dark(card.pal.dark);
                            host.set_srgb_blend(card.srgb_blend);
                            let _ =
                                host.update_popup_state::<PopupCardState>(popup_id, move |st| {
                                    *st = card;
                                });
                        }
                    }
                    FloatingEffect::Reposition {
                        attempt,
                        popup_id,
                        placement,
                    } => {
                        let res = self
                            .host
                            .as_mut()
                            .map(|h| h.reposition(popup_id, placement));
                        match res {
                            Some(Ok(_)) | None => {}
                            Some(Err(PopupFallbackReason::ParentPopupNotMapped)) => {
                                queue.extend(step_floating(
                                    &mut self.seq,
                                    &mut self.state,
                                    FloatingEvent::RepositionNotMapped { attempt, popup_id },
                                ));
                            }
                            Some(Err(_)) => {
                                queue.extend(step_floating(
                                    &mut self.seq,
                                    &mut self.state,
                                    FloatingEvent::RepositionRejected { attempt, popup_id },
                                ));
                            }
                        }
                    }
                    FloatingEffect::DismissPopup(popup_id) => {
                        if let Some(host) = self.host.as_mut() {
                            host.dismiss(popup_id, PopupDismissReason::Programmatic);
                        }
                    }
                    FloatingEffect::RequestParentRedraw => out.redraw_parent = true,
                    FloatingEffect::RestHoveredTab(tab) => out.rest_tab = Some(tab),
                }
            }
            out
        }

        fn drain_notifications(&mut self, window_id: &str) -> ExecOutcome {
            let mut out = ExecOutcome {
                redraw_parent: false,
                rest_tab: None,
            };
            let Some(host) = self.host.as_mut() else {
                return out;
            };
            let notes = host.poll_events();
            let _ = host.drain_actions();
            let _ = host.take_parent_focus_restore();
            for note in notes {
                let effects = match note {
                    PopupNotification::Placed { id, .. } => step_floating(
                        &mut self.seq,
                        &mut self.state,
                        FloatingEvent::Placed { popup_id: id },
                    ),
                    PopupNotification::RepositionUnsupported { id } => match &self.state {
                        FloatingState::Native {
                            attempt, popup_id, ..
                        } if *popup_id == id => {
                            let attempt = *attempt;
                            step_floating(
                                &mut self.seq,
                                &mut self.state,
                                FloatingEvent::RepositionRejected {
                                    attempt,
                                    popup_id: id,
                                },
                            )
                        }
                        _ => Effects::none(),
                    },
                    PopupNotification::FallbackRequired { id, reason } => step_floating(
                        &mut self.seq,
                        &mut self.state,
                        FloatingEvent::SurfaceFallback {
                            popup_id: id,
                            reason,
                        },
                    ),
                    PopupNotification::Dismissed { id, reason } => step_floating(
                        &mut self.seq,
                        &mut self.state,
                        FloatingEvent::HostDismissed {
                            popup_id: id,
                            reason,
                        },
                    ),
                    _ => Effects::none(),
                };
                if !effects.is_empty() {
                    let step_out = self.run_effects(window_id, effects);
                    out.redraw_parent |= step_out.redraw_parent;
                    if step_out.rest_tab.is_some() {
                        out.rest_tab = step_out.rest_tab;
                    }
                }
            }
            out
        }

        fn flush_staged(&mut self, window_id: &str) -> ExecOutcome {
            let mut out = ExecOutcome {
                redraw_parent: false,
                rest_tab: None,
            };
            match std::mem::take(&mut self.staged) {
                StagedState::Idle => return out,
                StagedState::DirtyDismiss => {
                    let effects =
                        step_floating(&mut self.seq, &mut self.state, FloatingEvent::Dismiss);
                    let step_out = self.run_effects(window_id, effects);
                    out.redraw_parent |= step_out.redraw_parent;
                    out.rest_tab = step_out.rest_tab;
                }
                StagedState::Dirty(desired) => {
                    if let Some(host) = self.ensure_host(window_id) {
                        host.set_scale_factor(desired.window_scale);
                        host.set_system_dark(desired.card.pal.dark);
                        host.set_srgb_blend(desired.card.srgb_blend);
                    }
                    let effects = step_floating(
                        &mut self.seq,
                        &mut self.state,
                        FloatingEvent::SyncTarget(Some(&desired)),
                    );
                    let step_out = self.run_effects(window_id, effects);
                    out.redraw_parent |= step_out.redraw_parent;
                    out.rest_tab = step_out.rest_tab;
                }
            }
            let drained = self.drain_notifications(window_id);
            out.redraw_parent |= drained.redraw_parent;
            if drained.rest_tab.is_some() {
                out.rest_tab = drained.rest_tab;
            }
            out
        }

        fn close_parent(&mut self) {
            self.staged = StagedState::Idle;
            self.deferred_parent = DeferredParentReaction::None;
            let _ = step_floating(&mut self.seq, &mut self.state, FloatingEvent::Dismiss);
            if let Some(host) = self.host.as_mut() {
                host.handle_parent_closed();
                let _ = host.take_notifications();
                let _ = host.drain_actions();
            }
            self.parent = None;
        }

        fn estimated_bytes(&self) -> usize {
            let host_bytes = match &self.host {
                None => 0,
                Some(host) if host.has_live_popups() => LIVE_POPUP_RUNTIME_ESTIMATE_BYTES,
                Some(_) => IDLE_POPUP_HOST_ESTIMATE_BYTES,
            };
            host_bytes
                .saturating_add(self.state.heap_bytes())
                .saturating_add(self.staged.heap_bytes())
        }
    }

    #[derive(Clone)]
    pub(crate) struct PopupBridge {
        inner: Rc<RefCell<PopupInner>>,
        wake_epoch: Rc<Cell<u64>>,
    }

    impl Default for PopupBridge {
        fn default() -> Self {
            Self::new()
        }
    }

    impl PopupBridge {
        pub(crate) fn new() -> Self {
            let wake_epoch = Rc::new(Cell::new(0));
            let inner = PopupInner {
                wake_epoch: Rc::clone(&wake_epoch),
                ..PopupInner::default()
            };
            Self {
                inner: Rc::new(RefCell::new(inner)),
                wake_epoch,
            }
        }

        pub(crate) fn on_window(&self, handle: &WindowHandle) {
            if let Ok(mut inner) = self.inner.try_borrow_mut() {
                inner.parent = Some(handle.clone());
                let waker = inner.waker.clone();
                let epoch = Rc::clone(&inner.wake_epoch);
                if let Some(host) = inner.host.as_mut() {
                    host.bind_window(handle.clone());
                    PopupInner::bind_host_waker(host, waker.as_ref(), &epoch);
                }
            }
        }

        pub(crate) fn on_window_released(&self) {
            if let Ok(mut inner) = self.inner.try_borrow_mut() {
                inner.close_parent();
            }
        }
    }

    #[derive(Default)]
    pub(in super::super) struct TabPreviewPopup {
        bridge: PopupBridge,
    }

    pub(in super::super) static TAB_PREVIEW_POPUP: Slot<TabPreviewPopup> = Slot::new();

    pub(crate) fn install(app: &mut App, bridge: PopupBridge) {
        app.kernel.slots.get_or_default(&TAB_PREVIEW_POPUP).bridge = bridge;
    }

    pub(in super::super) fn setup_waker(app: &mut App, waker: Waker) {
        let bridge = bridge_of(app);
        let mut inner = bridge.inner.borrow_mut();
        inner.waker = Some(waker.clone());
        let epoch = Rc::clone(&inner.wake_epoch);
        if let Some(host) = inner.host.as_mut() {
            PopupInner::bind_host_waker(host, Some(&waker), &epoch);
        }
    }

    #[inline]
    pub(crate) fn wake_epoch(app: &App) -> u64 {
        app.kernel
            .slots
            .try_untracked(&TAB_PREVIEW_POPUP)
            .map_or(0, |slot| slot.bridge.wake_epoch.get())
    }

    #[inline]
    pub(crate) fn estimated_bytes(app: &App) -> usize {
        app.kernel
            .slots
            .try_untracked(&TAB_PREVIEW_POPUP)
            .and_then(|slot| {
                slot.bridge
                    .inner
                    .try_borrow()
                    .ok()
                    .map(|i| i.estimated_bytes())
            })
            .unwrap_or(0)
    }

    pub(crate) fn trim_idle(app: &App) {
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return;
        };
        let Ok(mut inner) = slot.bridge.inner.try_borrow_mut() else {
            return;
        };
        if inner.state.is_closed()
            && matches!(inner.staged, StagedState::Idle)
            && !inner.deferred_parent.is_pending()
            && inner.host.as_ref().is_some_and(|h| !h.has_live_popups())
        {
            inner.host = None;
        }
    }

    #[inline]
    pub(in super::super) fn bridge_of(app: &App) -> PopupBridge {
        app.kernel
            .slots
            .untracked(&TAB_PREVIEW_POPUP)
            .bridge
            .clone()
    }

    pub(in super::super) fn dismiss_from_scroll(bridge: &PopupBridge) {
        let Ok(mut inner) = bridge.inner.try_borrow_mut() else {
            return;
        };
        let had_open = !inner.state.is_closed()
            || matches!(inner.staged, StagedState::Dirty(_))
            || inner.host.as_ref().is_some_and(PopupHost::has_live_popups);
        if !had_open {
            return;
        }
        inner.staged = StagedState::Idle;
        let effects = step_floating(&mut inner.seq, &mut inner.state, FloatingEvent::Dismiss);
        let _ = inner.run_effects("", effects);
        let _ = inner.drain_notifications("");
        inner.nudge_wake();
    }

    pub(in super::super) fn sync_previewed(app: &App, active: Option<(&str, &str)>, tx: &mut Tx) {
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return;
        };
        let mut inner = slot.bridge.inner.borrow_mut();
        if active.is_none() {
            inner.staged = StagedState::Idle;
            inner.deferred_parent = DeferredParentReaction::None;
        } else if let StagedState::Dirty(d) = &inner.staged
            && Some((d.tab.as_str(), d.anchor.as_str())) != active
        {
            inner.staged = StagedState::Idle;
        }
        let effects = step_floating(
            &mut inner.seq,
            &mut inner.state,
            FloatingEvent::SyncPreviewed(active),
        );
        if !effects.is_empty() {
            let win_id = &rune::Tracked::untracked(&app.window).id;
            let _ = inner.run_effects(win_id, effects);
            let _ = inner.drain_notifications(win_id);
        }
        if inner.state.is_closed()
            && inner.host.as_ref().is_none_or(|h| !h.has_live_popups())
            && step_retry_wake(&mut inner.retry_wake, None) == RetryWakeEffect::Cancel
        {
            tx.cancel_wake(POPUP_RETRY_WAKE_KEY);
        }
    }

    pub(crate) fn on_window_focus(app: &mut App, focused: bool, tx: &mut Tx) {
        if !focused {
            app.clear_preview(tx);
        }
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return;
        };
        let mut inner = slot.bridge.inner.borrow_mut();
        if !focused {
            inner.staged = StagedState::Idle;
            inner.deferred_parent = DeferredParentReaction::None;
            let effects = step_floating(&mut inner.seq, &mut inner.state, FloatingEvent::Dismiss);
            let win_id = &rune::Tracked::untracked(&app.window).id;
            let _ = inner.run_effects(win_id, effects);
        }
        if let Some(host) = inner.host.as_mut() {
            host.handle_parent_focus_changed(focused);
            let _ = host.take_notifications();
        }
        if !focused && step_retry_wake(&mut inner.retry_wake, None) == RetryWakeEffect::Cancel {
            tx.cancel_wake(POPUP_RETRY_WAKE_KEY);
        }
    }

    pub(crate) fn on_visibility(app: &mut App, shown: bool, tx: &mut Tx) {
        if !shown {
            app.clear_preview(tx);
            sync_previewed(app, None, tx);
        }
    }

    pub(in super::super) fn on_close(app: &mut App) {
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return;
        };
        if let Ok(mut inner) = slot.bridge.inner.try_borrow_mut() {
            inner.close_parent();
        }
    }

    pub(in super::super) fn stage_none(app: &App) {
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return;
        };
        let mut inner = slot.bridge.inner.borrow_mut();
        let has_live =
            !inner.state.is_closed() || inner.host.as_ref().is_some_and(PopupHost::has_live_popups);
        if has_live {
            inner.staged = StagedState::DirtyDismiss;
            inner.nudge_wake();
        } else {
            inner.staged = StagedState::Idle;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in super::super) fn try_stage_native(
        app: &App,
        tab: &str,
        anchor: &str,
        vertical: bool,
        content: &CardContent,
        pal: &Arc<Pal>,
        cx: &mut Cx<App>,
    ) -> bool {
        if !wants_native_popup(app) {
            stage_none(app);
            return false;
        }
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return false;
        };
        let zoom = (*app.zoom).clamp(0.25, 4.0);
        let window_scale = sanitize_scale_factor(cx.env().scale / zoom);
        let win_id = &rune::Tracked::untracked(&app.window).id;
        {
            let mut inner = slot.bridge.inner.borrow_mut();
            if inner.state.is_fallback_for(tab, anchor) {
                inner.staged = StagedState::Idle;
                return false;
            }
            let Some(host) = inner.ensure_host(win_id) else {
                inner.staged = StagedState::Idle;
                return false;
            };
            if !host.has_live_popups() {
                host.set_scale_factor(window_scale);
            }
            if !host.is_native_supported() {
                inner.staged = StagedState::Idle;
                return false;
            }
        }
        let Some(anchor_view) = cx.window_layout(anchor) else {
            stage_none(app);
            return true;
        };
        let dir = crate::view::ui_direction();
        let card_view_size = measure_card_view_size(content);
        let win_view_size = cx.window_size();
        let Some(placement) = build_placement(
            anchor_view,
            card_view_size,
            win_view_size,
            zoom,
            vertical,
            dir,
        ) else {
            stage_none(app);
            return true;
        };
        let desired = DesiredNativePopup {
            tab: tab.to_owned(),
            anchor: anchor.to_owned(),
            placement,
            window_scale,
            card: PopupCardState {
                content: content.clone(),
                pal: Arc::clone(pal),
                srgb_blend: rune::theme::blends_srgb(),
                zoom,
                dir,
            },
        };
        let mut inner = slot.bridge.inner.borrow_mut();
        if inner.state.matches_desired(&desired) {
            inner.staged = StagedState::Idle;
            return true;
        }
        inner.staged = StagedState::Dirty(desired);
        inner.nudge_wake();
        true
    }

    pub(crate) fn on_frame_drawn(app: &App) {
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return;
        };
        let Ok(mut inner) = slot.bridge.inner.try_borrow_mut() else {
            return;
        };
        if matches!(inner.staged, StagedState::Idle) {
            return;
        }
        let win_id = &rune::Tracked::untracked(&app.window).id;
        let out = inner.flush_staged(win_id);
        inner
            .deferred_parent
            .record(out.redraw_parent, out.rest_tab);
        let needs_retry = inner
            .host
            .as_ref()
            .is_some_and(PopupHost::has_retryable_frames);
        if inner.deferred_parent.is_pending() || needs_retry {
            inner.nudge_wake();
        }
    }

    pub(in super::super) fn poll(app: &mut App, now: f64, tx: &mut Tx) -> (bool, Option<String>) {
        if !wants_native_popup(app) {
            sync_previewed(app, None, tx);
            return (false, None);
        }
        let Some(slot) = app.kernel.slots.try_untracked(&TAB_PREVIEW_POPUP) else {
            return (false, None);
        };
        let bridge = slot.bridge.clone();
        let mut inner = bridge.inner.borrow_mut();
        let has_work = !matches!(inner.staged, StagedState::Idle)
            || inner.deferred_parent.is_pending()
            || !inner.state.is_closed()
            || inner.retry_wake == RetryWake::Armed
            || inner.host.as_ref().is_some_and(PopupHost::has_live_popups);
        if !has_work {
            return (false, None);
        }
        let (mut redraw, mut rest_tab) = match std::mem::take(&mut inner.deferred_parent) {
            DeferredParentReaction::None => (false, None),
            DeferredParentReaction::Redraw => (true, None),
            DeferredParentReaction::RestTab { tab, redraw } => (redraw, Some(tab)),
        };
        let win_id = rune::Tracked::untracked(&app.window).id.clone();
        let staged_out = inner.flush_staged(&win_id);
        let drained_out = inner.drain_notifications(&win_id);
        redraw |= staged_out.redraw_parent || drained_out.redraw_parent;
        if let Some(tab) = drained_out.rest_tab.or(staged_out.rest_tab) {
            rest_tab = Some(tab);
        }
        let deadline = inner
            .host
            .as_mut()
            .and_then(|host| host.next_retry_deadline(now));
        match step_retry_wake(&mut inner.retry_wake, deadline) {
            RetryWakeEffect::None => {}
            RetryWakeEffect::WakeAt(due) => tx.wake_at_key(POPUP_RETRY_WAKE_KEY, due),
            RetryWakeEffect::Cancel => tx.cancel_wake(POPUP_RETRY_WAKE_KEY),
        }
        (redraw, rest_tab)
    }
}

pub(crate) use imp::{
    PopupBridge, estimated_bytes, install, on_frame_drawn, on_visibility, on_window_focus,
    trim_idle, wake_epoch,
};
pub(super) use imp::{
    TAB_PREVIEW_POPUP, bridge_of, dismiss_from_scroll, on_close, poll, setup_waker, stage_none,
    sync_previewed, try_stage_native,
};
