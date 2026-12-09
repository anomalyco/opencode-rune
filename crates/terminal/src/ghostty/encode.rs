//! Owning wrappers for `libghostty-vt` key, mouse, and paste encoders.

use std::ffi::{c_char, c_int};

use super::{OwnedRaw, OwnedTerminal};
use crate::ffi::{self, *};

/// Inputs to [`KeyEncoder::encode`].
pub(crate) struct KeyEncodeParams<'a> {
    pub(crate) action: c_int,
    pub(crate) key: GhosttyKey,
    pub(crate) mods: GhosttyMods,
    pub(crate) consumed_mods: GhosttyMods,
    pub(crate) utf8: &'a [u8],
    pub(crate) unshifted_codepoint: u32,
}

/// Reusable `GhosttyKeyEncoder` + `GhosttyKeyEvent` pair.
pub(crate) struct KeyEncoder {
    // Declared event-before-encoder for child-before-parent teardown order:
    event: OwnedRaw,
    encoder: OwnedRaw,
}

impl KeyEncoder {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: Each `(new, free)` pair matches its `libghostty-vt` C ABI constructor and
        // destructor using the default (`NULL`) allocator; `opt_alt` matches `GhosttyOptionAsAlt`.
        #[allow(unsafe_code)]
        let (encoder, event) = unsafe {
            let encoder = OwnedRaw::alloc(
                ffi::ghostty_key_encoder_new,
                ffi::ghostty_key_encoder_free,
                "key_encoder_new",
            )?;
            let event = OwnedRaw::alloc(
                ffi::ghostty_key_event_new,
                ffi::ghostty_key_event_free,
                "key_event_new",
            )?;
            let opt_alt = GHOSTTY_OPTION_AS_ALT_TRUE;
            ffi::ghostty_key_encoder_setopt(
                encoder.as_ptr(),
                GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&opt_alt as *const c_int).cast(),
            );
            (encoder, event)
        };
        Ok(Self { event, encoder })
    }

    pub(crate) fn encode(&mut self, term: &OwnedTerminal, params: KeyEncodeParams<'_>) -> Vec<u8> {
        let mut buf = [0u8; 128];
        let mut written = 0usize;
        let enc = self.encoder.as_ptr();
        let ev = self.event.as_ptr();
        // SAFETY: `enc`, `ev`, and `term` are live handles (`&mut self` serializes access to the
        // encoder/event); `opt_alt` matches `GhosttyOptionAsAlt`; `params.utf8` lives across
        // `ghostty_key_encoder_encode` and the pointer in `ev` is cleared immediately afterward;
        // `buf` and `&mut written` are valid writable stack storage.
        #[allow(unsafe_code)]
        let rc = unsafe {
            ffi::ghostty_key_encoder_setopt_from_terminal(enc, term.as_ptr());
            // Taking the terminal's options resets Option-as-Alt to Ghostty's default (off), and on
            // macOS that drops the Esc an Alt chord (Option as Meta) sends: Option+B wrote "b".
            let opt_alt = GHOSTTY_OPTION_AS_ALT_TRUE;
            ffi::ghostty_key_encoder_setopt(
                enc,
                GHOSTTY_KEY_ENCODER_OPT_MACOS_OPTION_AS_ALT,
                (&opt_alt as *const c_int).cast(),
            );
            ffi::ghostty_key_event_set_action(ev, params.action);
            ffi::ghostty_key_event_set_key(ev, params.key);
            ffi::ghostty_key_event_set_mods(ev, params.mods);
            ffi::ghostty_key_event_set_consumed_mods(ev, params.consumed_mods);
            ffi::ghostty_key_event_set_composing(ev, false);
            if params.utf8.is_empty() {
                ffi::ghostty_key_event_set_utf8(ev, std::ptr::null(), 0);
            } else {
                ffi::ghostty_key_event_set_utf8(
                    ev,
                    params.utf8.as_ptr().cast::<c_char>(),
                    params.utf8.len(),
                );
            }
            ffi::ghostty_key_event_set_unshifted_codepoint(ev, params.unshifted_codepoint);
            let rc = ffi::ghostty_key_encoder_encode(
                enc,
                ev,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut written,
            );
            // Clear the borrowed UTF-8 pointer before returning so `ev` never retains a dangling ptr.
            ffi::ghostty_key_event_set_utf8(ev, std::ptr::null(), 0);
            rc
        };
        if rc == GHOSTTY_SUCCESS && written > 0 && written <= buf.len() {
            buf[..written].to_vec()
        } else {
            Vec::new()
        }
    }
}

/// Inputs to [`MouseEncoder::encode`].
pub(crate) struct MouseEncodeParams {
    pub(crate) size: GhosttyMouseEncoderSize,
    pub(crate) action: c_int,
    pub(crate) button: Option<c_int>,
    pub(crate) mods: GhosttyMods,
    pub(crate) position: GhosttyMousePosition,
}

/// Reusable `GhosttyMouseEncoder` + `GhosttyMouseEvent` pair.
pub(crate) struct MouseEncoder {
    // Declared event-before-encoder for child-before-parent teardown order:
    event: OwnedRaw,
    encoder: OwnedRaw,
}

impl MouseEncoder {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: Each `(new, free)` pair matches its `libghostty-vt` C ABI constructor and
        // destructor using the default (`NULL`) allocator.
        #[allow(unsafe_code)]
        let (encoder, event) = unsafe {
            let encoder = OwnedRaw::alloc(
                ffi::ghostty_mouse_encoder_new,
                ffi::ghostty_mouse_encoder_free,
                "mouse_encoder_new",
            )?;
            let event = OwnedRaw::alloc(
                ffi::ghostty_mouse_event_new,
                ffi::ghostty_mouse_event_free,
                "mouse_event_new",
            )?;
            (encoder, event)
        };
        Ok(Self { event, encoder })
    }

    pub(crate) fn encode(&mut self, term: &OwnedTerminal, params: MouseEncodeParams) -> Vec<u8> {
        let mut buf = [0u8; 64];
        let mut written = 0usize;
        let enc = self.encoder.as_ptr();
        let ev = self.event.as_ptr();
        // SAFETY: `enc`, `ev`, and `term` are live handles (`&mut self` serializes access);
        // `params.size` has its `size` field initialized for `GHOSTTY_MOUSE_ENCODER_OPT_SIZE`;
        // `buf` and `&mut written` are valid writable stack storage.
        #[allow(unsafe_code)]
        let rc = unsafe {
            ffi::ghostty_mouse_encoder_setopt_from_terminal(enc, term.as_ptr());
            ffi::ghostty_mouse_encoder_setopt(
                enc,
                GHOSTTY_MOUSE_ENCODER_OPT_SIZE,
                (&params.size as *const GhosttyMouseEncoderSize).cast(),
            );
            ffi::ghostty_mouse_event_set_action(ev, params.action);
            match params.button {
                Some(b) => ffi::ghostty_mouse_event_set_button(ev, b),
                None => ffi::ghostty_mouse_event_clear_button(ev),
            }
            ffi::ghostty_mouse_event_set_mods(ev, params.mods);
            ffi::ghostty_mouse_event_set_position(ev, params.position);
            ffi::ghostty_mouse_encoder_encode(
                enc,
                ev,
                buf.as_mut_ptr().cast::<c_char>(),
                buf.len(),
                &mut written,
            )
        };
        if rc == GHOSTTY_SUCCESS && written > 0 && written <= buf.len() {
            buf[..written].to_vec()
        } else {
            Vec::new()
        }
    }
}

/// Encodes paste payload `text` via `ghostty_paste_encode`, retrying once with a resized output
/// buffer if `GHOSTTY_OUT_OF_SPACE` is returned.
pub(crate) fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let mut mutable_in = text.as_bytes().to_vec();
    let mut out = vec![0u8; mutable_in.len().saturating_add(32)];
    let (rc, written) = try_encode_paste(&mut mutable_in, &mut out, bracketed);
    if rc == GHOSTTY_OUT_OF_SPACE && written > out.len() {
        let mut retry_in = text.as_bytes().to_vec();
        out.resize(written.saturating_add(16), 0);
        let (rc2, written2) = try_encode_paste(&mut retry_in, &mut out, bracketed);
        if rc2 == GHOSTTY_SUCCESS {
            out.truncate(written2);
            return out;
        }
    }
    if rc == GHOSTTY_SUCCESS {
        out.truncate(written);
        out
    } else {
        text.as_bytes().to_vec()
    }
}

fn try_encode_paste(input: &mut [u8], out: &mut [u8], bracketed: bool) -> (GhosttyResult, usize) {
    let mut written = 0usize;
    // SAFETY: `input` and `out` are disjoint writable Rust slices (`&mut [u8]`) valid for their
    // lengths (`ghostty_paste_encode` mutates `input` in place), and `&mut written` is valid.
    #[allow(unsafe_code)]
    let rc = unsafe {
        ffi::ghostty_paste_encode(
            input.as_mut_ptr().cast::<c_char>(),
            input.len(),
            bracketed,
            out.as_mut_ptr().cast::<c_char>(),
            out.len(),
            &mut written,
        )
    };
    (rc, written)
}

/// Reports whether `text` is free of unsafe control sequences per `ghostty_paste_is_safe`.
pub(crate) fn is_paste_safe(text: &str) -> bool {
    // SAFETY: `str::as_ptr` is always non-null and valid for `text.len()` readable bytes.
    #[allow(unsafe_code)]
    unsafe {
        ffi::ghostty_paste_is_safe(text.as_ptr().cast::<c_char>(), text.len())
    }
}
