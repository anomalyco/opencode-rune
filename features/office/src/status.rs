//! Native status view shown in `ui.officePages` / `ui.officeSheet` while the standalone
//! `opencode-office-engine` downloads, verifies, starts, or reports a retryable fault.

use opencode_ui::palette::Pal;
use rune::{El, TextStyle, Tx, col, el, row, text};

use super::engine::EngineStatus;

const TITLE: TextStyle = TextStyle::new(13.0, 500.0).lh(20.0);
const SUBTITLE: TextStyle = TextStyle::new(12.0, 400.0).lh(18.0);
const BUTTON: TextStyle = TextStyle::new(12.0, 500.0).lh(18.0);

/// Renders the lazy office engine status (download progress bar, verifying, starting, or fault + Retry).
pub fn view<H: 'static>(p: &Pal, status: &EngineStatus) -> El {
    let mut body = col().key("office-engine-status").role("status").w_full().grow(1.0).min_h(0.0).padding(24.0).gap(12.0).center().fill(p.layer1);

    match status {
        EngineStatus::Idle | EngineStatus::Starting => {
            body = body.child(text("Starting Office viewer...").font(TITLE).color(p.text));
        }
        EngineStatus::Downloading { downloaded_bytes, total_bytes } => {
            let label = match total_bytes {
                Some(total) if *total > 0 => {
                    let dl = *downloaded_bytes as f64 / 1_000_000.0;
                    let tot = *total as f64 / 1_000_000.0;
                    format!("Downloading Office viewer ({dl:.1} / {tot:.1} MB)...")
                }
                _ => "Downloading Office viewer...".to_owned(),
            };
            let frac = match total_bytes {
                Some(total) if *total > 0 => (*downloaded_bytes as f32 / *total as f32).clamp(0.0, 1.0),
                _ => 0.0,
            };
            let bar_w = 240.0f32;
            let bar = el()
                .key("office-download-track")
                .w(bar_w)
                .h(4.0)
                .radius(2.0)
                .fill(p.border)
                .child(el().key("office-download-fill").w((bar_w * frac).max(4.0)).h(4.0).radius(2.0).fill(p.v2.border_focus));
            body = body
                .child(text(label).font(TITLE).color(p.text))
                .child(bar)
                .child(text("Downloaded once and kept across updates.").font(SUBTITLE).color(p.muted));
        }
        EngineStatus::Verifying => {
            body = body
                .child(text("Verifying Office viewer...").font(TITLE).color(p.text))
                .child(text("Checking package integrity and signature.").font(SUBTITLE).color(p.muted));
        }
        EngineStatus::Failed(fault) => {
            body = body
                .child(text("Office viewer unavailable").font(TITLE).color(p.text))
                .child(text(fault.to_string()).font(SUBTITLE).color(p.muted).wrap().wrap_anywhere().max_w(460.0));
            if fault.retryable() {
                let retry = row()
                    .key("office-engine-retry")
                    .role("button")
                    .label("Retry")
                    .px(12.0)
                    .py(6.0)
                    .radius(6.0)
                    .fill(p.bg_base)
                    .border(1.0, p.border)
                    .hover(p.hover)
                    .press(p.pressed)
                    .on_press_tx(|_: &mut H, tx: &mut Tx| {
                        tx.instant();
                        super::registry::retry_engine();
                    })
                    .child(text("Retry").font(BUTTON).color(p.text));
                body = body.child(retry);
            }
        }
        EngineStatus::Ready => {
            body = body.child(text("Opening document...").font(TITLE).color(p.muted));
        }
    }

    body
}
