//! Host modal helper dialogs for `Dialog:{Confirm,Alert,Prompt,Select}Async` (contract 1.14),
//! matching official Desktop's `ctx.dialogs.{confirm,alert,prompt,select}`.
//!
//! State lives in an explicit state machine (`PromptDialogState`) stored inside an
//! `opencode_kernel::Slot` so `struct App` gains zero fields, and renders through
//! `opencode_ui::widgets::sized_modal` with `DialogSize::Normal`.

use std::collections::VecDeque;
use std::rc::Rc;

use opencode_ui::dialog::DialogSize;
use opencode_ui::palette::{Elevate as _, Pal, kit};
use opencode_ui::widgets::{BODY, Fit, button, dialog_window, sized_modal};
use rune::{Cx, El, Key, KeyEvent, TextEdit, TextStyle, Tx, col, el, row, spacer, text};
use rune_kit::{ButtonVariant, TextInput};
use rune_luau::{Completer, Data};

use crate::App;

pub const OVERLAY_ID: &str = "plugin.prompt_dialog";

const DIALOG_TITLE: TextStyle = TextStyle::new(15.0, 530.0).lh(20.0).tracking(-0.13);
const OPTION_LABEL: TextStyle = TextStyle::new(13.0, 500.0).lh(18.0);
const OPTION_DESC: TextStyle = TextStyle::new(12.0, 440.0).lh(16.0);

pub(crate) static PROMPT_DIALOG: opencode_kernel::Slot<PromptDialogSlot> = opencode_kernel::Slot::new();

/// One option in `Dialog:SelectAsync`.
#[derive(Clone, Debug)]
pub struct SelectOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// Request queued by `Dialog:{Confirm,Alert,Prompt,Select}Async`.
pub enum PromptDialogRequest {
    Confirm {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        confirm_label: String,
        cancel_label: String,
        destructive: bool,
        done: Completer,
    },
    Alert {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        ok_label: String,
        done: Completer,
    },
    Prompt {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        initial: String,
        placeholder: String,
        confirm_label: String,
        cancel_label: String,
        done: Completer,
    },
    Select {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        options: Vec<SelectOption>,
        initial_value: Option<String>,
        done: Completer,
    },
}

impl PromptDialogRequest {
    fn plugin(&self) -> &Rc<str> {
        match self {
            Self::Confirm { plugin, .. }
            | Self::Alert { plugin, .. }
            | Self::Prompt { plugin, .. }
            | Self::Select { plugin, .. } => plugin,
        }
    }

    fn cancel_resolution(self) -> (Completer, Data) {
        match self {
            Self::Confirm { done, .. } => (done, Data::Bool(false)),
            Self::Alert { done, .. } | Self::Prompt { done, .. } | Self::Select { done, .. } => (done, Data::Nil),
        }
    }

    fn into_state(self) -> PromptDialogState {
        match self {
            Self::Confirm { plugin, title, body, confirm_label, cancel_label, destructive, done } => {
                PromptDialogState::Confirm { plugin, title, body, confirm_label, cancel_label, destructive, done }
            }
            Self::Alert { plugin, title, body, ok_label, done } => {
                PromptDialogState::Alert { plugin, title, body, ok_label, done }
            }
            Self::Prompt { plugin, title, body, initial, placeholder, confirm_label, cancel_label, done } => {
                let mut input = TextEdit::new(&initial);
                input.focused = true;
                PromptDialogState::Prompt { plugin, title, body, placeholder, confirm_label, cancel_label, input, done }
            }
            Self::Select { plugin, title, body, options, initial_value, done } => {
                let selected = initial_value
                    .as_deref()
                    .and_then(|v| options.iter().position(|o| o.value == v))
                    .unwrap_or(0);
                PromptDialogState::Select { plugin, title, body, options, selected, done }
            }
        }
    }
}

/// Explicit state machine for host prompt/confirm/alert/select modals.
#[derive(Default)]
pub enum PromptDialogState {
    #[default]
    Closed,
    Confirm {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        confirm_label: String,
        cancel_label: String,
        destructive: bool,
        done: Completer,
    },
    Alert {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        ok_label: String,
        done: Completer,
    },
    Prompt {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        placeholder: String,
        confirm_label: String,
        cancel_label: String,
        input: TextEdit,
        done: Completer,
    },
    Select {
        plugin: Rc<str>,
        title: String,
        body: Option<String>,
        options: Vec<SelectOption>,
        selected: usize,
        done: Completer,
    },
}

impl PromptDialogState {
    fn is_open(&self) -> bool {
        !matches!(self, Self::Closed)
    }

    fn plugin(&self) -> Option<&Rc<str>> {
        match self {
            Self::Closed => None,
            Self::Confirm { plugin, .. }
            | Self::Alert { plugin, .. }
            | Self::Prompt { plugin, .. }
            | Self::Select { plugin, .. } => Some(plugin),
        }
    }
}

#[derive(Default)]
pub struct PromptDialogSlot {
    pub state: PromptDialogState,
    queue: VecDeque<PromptDialogRequest>,
    spare: TextEdit,
}

pub enum PromptDialogEvent {
    Open(PromptDialogRequest),
    Accept,
    Cancel,
    MoveSelection(i32),
    ChooseIndex(usize),
    PluginStopped(Rc<str>),
}

pub enum PromptDialogEffect {
    Resolve { done: Completer, value: Data },
    OverlayOpened,
    OverlayClosed,
}

/// Pure transition function for `PromptDialogState`.
pub fn step(
    state: &mut PromptDialogState,
    queue: &mut VecDeque<PromptDialogRequest>,
    event: PromptDialogEvent,
) -> Vec<PromptDialogEffect> {
    let mut effects = Vec::new();
    match event {
        PromptDialogEvent::Open(req) => {
            if state.is_open() {
                queue.push_back(req);
            } else {
                *state = req.into_state();
                effects.push(PromptDialogEffect::OverlayOpened);
            }
        }
        PromptDialogEvent::Accept => {
            let cur = std::mem::take(state);
            match cur {
                PromptDialogState::Closed => {}
                PromptDialogState::Confirm { done, .. } => {
                    effects.push(PromptDialogEffect::Resolve { done, value: Data::Bool(true) });
                    advance_or_close(state, queue, &mut effects);
                }
                PromptDialogState::Alert { done, .. } => {
                    effects.push(PromptDialogEffect::Resolve { done, value: Data::Nil });
                    advance_or_close(state, queue, &mut effects);
                }
                PromptDialogState::Prompt { input, done, .. } => {
                    effects.push(PromptDialogEffect::Resolve { done, value: Data::String(input.text.clone()) });
                    advance_or_close(state, queue, &mut effects);
                }
                PromptDialogState::Select { options, selected, done, .. } => {
                    let value = options.get(selected).map_or(Data::Nil, |o| Data::String(o.value.clone()));
                    effects.push(PromptDialogEffect::Resolve { done, value });
                    advance_or_close(state, queue, &mut effects);
                }
            }
        }
        PromptDialogEvent::Cancel => {
            let cur = std::mem::take(state);
            match cur {
                PromptDialogState::Closed => {}
                PromptDialogState::Confirm { done, .. } => {
                    effects.push(PromptDialogEffect::Resolve { done, value: Data::Bool(false) });
                    advance_or_close(state, queue, &mut effects);
                }
                PromptDialogState::Alert { done, .. }
                | PromptDialogState::Prompt { done, .. }
                | PromptDialogState::Select { done, .. } => {
                    effects.push(PromptDialogEffect::Resolve { done, value: Data::Nil });
                    advance_or_close(state, queue, &mut effects);
                }
            }
        }
        PromptDialogEvent::MoveSelection(delta) => {
            if let PromptDialogState::Select { options, selected, .. } = state
                && !options.is_empty()
            {
                let len = options.len() as i32;
                *selected = ((*selected as i32 + delta).rem_euclid(len)) as usize;
            }
        }
        PromptDialogEvent::ChooseIndex(idx) => {
            if matches!(state, PromptDialogState::Select { .. }) {
                let PromptDialogState::Select { options, done, .. } = std::mem::take(state) else {
                    return effects;
                };
                let value = options.get(idx).map_or(Data::Nil, |o| Data::String(o.value.clone()));
                effects.push(PromptDialogEffect::Resolve { done, value });
                advance_or_close(state, queue, &mut effects);
            }
        }
        PromptDialogEvent::PluginStopped(plugin) => {
            let mut kept = VecDeque::with_capacity(queue.len());
            while let Some(req) = queue.pop_front() {
                if *req.plugin() == plugin {
                    let (done, value) = req.cancel_resolution();
                    effects.push(PromptDialogEffect::Resolve { done, value });
                } else {
                    kept.push_back(req);
                }
            }
            *queue = kept;
            if state.plugin().is_some_and(|p| *p == plugin) {
                effects.extend(step(state, queue, PromptDialogEvent::Cancel));
            }
        }
    }
    effects
}

fn advance_or_close(
    state: &mut PromptDialogState,
    queue: &mut VecDeque<PromptDialogRequest>,
    effects: &mut Vec<PromptDialogEffect>,
) {
    if let Some(next) = queue.pop_front() {
        *state = next.into_state();
    } else {
        effects.push(PromptDialogEffect::OverlayClosed);
    }
}

/// Opens (or queues) a host prompt/confirm/alert/select dialog.
pub fn open(app: &mut App, req: PromptDialogRequest, tx: &mut Tx) {
    crate::plugin_host::requests::close_popover(app, tx);
    let effects = {
        let slot = app.kernel.slots.get_mut(&PROMPT_DIALOG);
        step(&mut slot.state, &mut slot.queue, PromptDialogEvent::Open(req))
    };
    run_effects_tx(app, effects, tx);
}

/// Dismisses the active host prompt dialog (Escape / backdrop / cancel).
pub fn dismiss(app: &mut App, tx: &mut Tx) {
    let effects = {
        let slot = app.kernel.slots.get_mut(&PROMPT_DIALOG);
        step(&mut slot.state, &mut slot.queue, PromptDialogEvent::Cancel)
    };
    run_effects_tx(app, effects, tx);
}

/// Cancels any open or queued prompt dialogs owned by `plugin` (plugin stop/disable).
pub fn cancel_plugin(app: &mut App, plugin: &Rc<str>) {
    let effects = {
        let slot = app.kernel.slots.get_mut(&PROMPT_DIALOG);
        step(&mut slot.state, &mut slot.queue, PromptDialogEvent::PluginStopped(plugin.clone()))
    };
    let mut changed = false;
    for effect in effects {
        match effect {
            PromptDialogEffect::Resolve { done, value } => {
                done.complete(value);
                changed = true;
            }
            PromptDialogEffect::OverlayOpened => {
                opencode_kernel::AppOverlays::on_overlay_opened(app, OVERLAY_ID, None);
                changed = true;
            }
            PromptDialogEffect::OverlayClosed => {
                opencode_kernel::AppOverlays::on_overlay_closed(app, OVERLAY_ID);
                changed = true;
            }
        }
    }
    if changed {
        crate::plugin_host::bump();
    }
}

fn run_effects_tx(app: &mut App, effects: Vec<PromptDialogEffect>, tx: &mut Tx) {
    let return_focus = tx.focused().map(str::to_owned);
    let mut changed = false;
    for effect in effects {
        match effect {
            PromptDialogEffect::Resolve { done, value } => {
                done.complete(value);
                changed = true;
            }
            PromptDialogEffect::OverlayOpened => {
                app.composer.focused = false;
                crate::plugin_host::blur_fields(app);
                opencode_kernel::AppOverlays::on_overlay_opened(app, OVERLAY_ID, return_focus.clone());
                changed = true;
            }
            PromptDialogEffect::OverlayClosed => {
                let overlay_effects = app.kernel.step_overlay(opencode_kernel::OverlayEvent::Close(OVERLAY_ID));
                for fx in overlay_effects {
                    if let opencode_kernel::OverlayEffect::Dismissed { restore_focus: Some(focus), .. } = fx {
                        tx.return_focus(focus, tx.focus_visible());
                    }
                }
                changed = true;
            }
        }
    }
    if changed {
        crate::plugin_host::bump();
        tx.instant();
    }
}

fn step_tx(app: &mut App, event: PromptDialogEvent, tx: &mut Tx) {
    let effects = {
        let slot = app.kernel.slots.get_mut(&PROMPT_DIALOG);
        step(&mut slot.state, &mut slot.queue, event)
    };
    run_effects_tx(app, effects, tx);
}

/// Key handler registered with `OverlayDispatcher`.
pub fn key(app: &mut App, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let slot = app.kernel.slots.get(&PROMPT_DIALOG);
    if !slot.state.is_open() {
        return false;
    }
    if app.kernel.overlays.top().is_some_and(|top| top.id != OVERLAY_ID) {
        return false;
    }
    if ev.key == Key::Escape {
        dismiss(app, tx);
        return true;
    }
    let unmodified = !ev.mods.cmd && !ev.mods.ctrl && !ev.mods.alt;
    let on_cancel = tx.focused() == Some("plugin-prompt-cancel");
    match &slot.state {
        PromptDialogState::Confirm { .. } | PromptDialogState::Alert { .. } | PromptDialogState::Prompt { .. } => {
            if unmodified && ev.key == Key::Enter && !on_cancel {
                step_tx(app, PromptDialogEvent::Accept, tx);
                return true;
            }
            false
        }
        PromptDialogState::Select { .. } => {
            if unmodified {
                match ev.key {
                    Key::Up => {
                        step_tx(app, PromptDialogEvent::MoveSelection(-1), tx);
                        return true;
                    }
                    Key::Down => {
                        step_tx(app, PromptDialogEvent::MoveSelection(1), tx);
                        return true;
                    }
                    Key::Enter if !on_cancel => {
                        step_tx(app, PromptDialogEvent::Accept, tx);
                        return true;
                    }
                    _ => {}
                }
            }
            false
        }
        PromptDialogState::Closed => false,
    }
}

/// Renders the active host prompt dialog using `DialogSize::Normal`.
pub fn view(s: &App, p: &Pal, cx: &Cx<App>) -> Vec<El> {
    let slot = s.kernel.slots.get(&PROMPT_DIALOG);
    let k = kit(p);
    let card = match &slot.state {
        PromptDialogState::Closed => return Vec::new(),
        PromptDialogState::Confirm { title, body, confirm_label, cancel_label, destructive, .. } => {
            let cancel = button(cancel_label.clone(), ButtonVariant::Ghost)
                .on_press_tx(|s: &mut App, tx: &mut Tx| dismiss(s, tx))
                .build(k)
                .key("plugin-prompt-cancel");
            let variant = if *destructive { ButtonVariant::Danger } else { ButtonVariant::Contrast };
            let confirm = button(confirm_label.clone(), variant)
                .on_press_tx(|s: &mut App, tx: &mut Tx| step_tx(s, PromptDialogEvent::Accept, tx))
                .build(k)
                .key("plugin-prompt-confirm")
                .autofocus();
            shell_card(p, title, body.as_deref())
                .child(row().key("plugin-prompt-footer").w_full().padding(16.0).gap(8.0).child(spacer()).child(cancel).child(confirm))
        }
        PromptDialogState::Alert { title, body, ok_label, .. } => {
            let ok = button(ok_label.clone(), ButtonVariant::Contrast)
                .on_press_tx(|s: &mut App, tx: &mut Tx| step_tx(s, PromptDialogEvent::Accept, tx))
                .build(k)
                .key("plugin-prompt-ok")
                .autofocus();
            shell_card(p, title, body.as_deref())
                .child(row().key("plugin-prompt-footer").w_full().padding(16.0).gap(8.0).child(spacer()).child(ok))
        }
        PromptDialogState::Prompt { title, body, placeholder, confirm_label, cancel_label, input, .. } => {
            let field = TextInput::new(input)
                .large()
                .width(None)
                .placeholder(placeholder.clone())
                .label(title.clone())
                .on_edit(|s: &mut App| {
                    let slot = s.kernel.slots.get_mut(&PROMPT_DIALOG);
                    match &mut slot.state {
                        PromptDialogState::Prompt { input, .. } => input,
                        _ => &mut slot.spare,
                    }
                })
                .on_submit(|s: &mut App, tx: &mut Tx| step_tx(s, PromptDialogEvent::Accept, tx))
                .build(k)
                .key("plugin-prompt-input");
            let cancel = button(cancel_label.clone(), ButtonVariant::Ghost)
                .on_press_tx(|s: &mut App, tx: &mut Tx| dismiss(s, tx))
                .build(k)
                .key("plugin-prompt-cancel");
            let confirm = button(confirm_label.clone(), ButtonVariant::Contrast)
                .on_press_tx(|s: &mut App, tx: &mut Tx| step_tx(s, PromptDialogEvent::Accept, tx))
                .build(k)
                .key("plugin-prompt-confirm");
            shell_card(p, title, body.as_deref())
                .child(col().key("plugin-prompt-field-wrap").w_full().px(16.0).pt(4.0).pb(4.0).child(field))
                .child(row().key("plugin-prompt-footer").w_full().padding(16.0).gap(8.0).child(spacer()).child(cancel).child(confirm))
        }
        PromptDialogState::Select { title, body, options, selected, .. } => {
            let mut list = col().key("plugin-prompt-options").w_full().gap(2.0);
            for (idx, opt) in options.iter().enumerate() {
                let active = idx == *selected;
                let mut item = col()
                    .key(format!("plugin-prompt-opt-{idx}"))
                    .role("option")
                    .label(opt.label.clone())
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .gap(2.0)
                    .radius(6.0)
                    .hover(p.hover)
                    .press(p.pressed)
                    .on_press_tx(move |s: &mut App, tx: &mut Tx| step_tx(s, PromptDialogEvent::ChooseIndex(idx), tx))
                    .child(text(opt.label.clone()).font(OPTION_LABEL).color(p.text).w_full());
                if active {
                    item = item.fill(p.row_active);
                }
                if let Some(desc) = opt.description.as_ref().filter(|d| !d.is_empty()) {
                    item = item.child(text(desc.clone()).font(OPTION_DESC).color(p.muted).wrap().w_full());
                }
                list = list.child(item);
            }
            let scroll = session_view::scroller::scroller("plugin-prompt-select-scroll")
                .build::<App>(p, col().w_full().max_h(220.0).px(12.0), list);
            let cancel = button(opencode_i18n::t!("common.cancel").to_owned(), ButtonVariant::Ghost)
                .on_press_tx(|s: &mut App, tx: &mut Tx| dismiss(s, tx))
                .build(k)
                .key("plugin-prompt-cancel");
            let confirm = button(opencode_i18n::t!("common.ok").to_owned(), ButtonVariant::Contrast)
                .disabled(options.is_empty())
                .on_press_tx(|s: &mut App, tx: &mut Tx| step_tx(s, PromptDialogEvent::Accept, tx))
                .build(k)
                .key("plugin-prompt-confirm");
            shell_card(p, title, body.as_deref())
                .child(el().key("plugin-prompt-select-wrap").w_full().child(scroll))
                .child(row().key("plugin-prompt-footer").w_full().padding(16.0).gap(8.0).child(spacer()).child(cancel).child(confirm))
        }
    };
    sized_modal("plugin-prompt-dialog", p, DialogSize::Normal, Fit::Content, dialog_window(cx, *s.zoom), card)
}

fn shell_card(p: &Pal, title: &str, body: Option<&str>) -> El {
    let mut header = col()
        .key("plugin-prompt-header")
        .w_full()
        .padding(16.0)
        .gap(4.0)
        .child(text(title.to_owned()).font(DIALOG_TITLE).color(p.text).wrap().w_full());
    if let Some(body) = body.filter(|b| !b.is_empty()) {
        header = header.child(text(body.to_owned()).font(BODY).color(p.muted).wrap().w_full());
    }
    col()
        .key("plugin-prompt-card")
        .role("dialog")
        .label(title.to_owned())
        .radius(6.0)
        .fill(p.layer1)
        .elevate(p.overlay)
        .clip_soft(0.0)
        .modal_tx(true, |s: &mut App, tx: &mut Tx| dismiss(s, tx))
        .child(header)
}
