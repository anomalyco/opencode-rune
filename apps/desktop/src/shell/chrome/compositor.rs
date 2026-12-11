//! The window's frame: Rune's own, with what the app paints into effect slots at their places in
//! it. Office pages (`office::compositor`) and the new-session Easter egg (`egg::gpu`) each own
//! their marks. A frame with neither on screen is exactly Rune's default frame.

#[cfg(any(feature = "office", not(target_arch = "wasm32")))]
use rune::compose::DeviceKey;
use rune::compose::Frame;

use crate::App;

#[cfg(feature = "office")]
type OfficeMarkStamp = (u32, Option<(u64, [u32; 2])>);

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, PartialEq)]
struct EggQuietStamp {
    state: crate::egg::wordmark::State,
    shimmer: crate::egg::Shimmer,
    page: crate::egg::Page,
    geo: crate::egg::Geo,
}

#[derive(Default)]
pub struct AppCompositor {
    #[cfg(feature = "office")]
    office: crate::office::OfficeCompositor,
    #[cfg(feature = "office")]
    office_marks: Vec<OfficeMarkStamp>,
    #[cfg(not(target_arch = "wasm32"))]
    egg: crate::egg::gpu::EggGpu,
    #[cfg(not(target_arch = "wasm32"))]
    egg_quiet: Option<EggQuietStamp>,
    #[cfg(any(feature = "office", not(target_arch = "wasm32")))]
    last_device: Option<DeviceKey>,
}

impl AppCompositor {
    #[cfg(feature = "office")]
    fn sync_office_marks(&mut self, f: &Frame<'_, App>, active: bool, same_device: bool) -> bool {
        if !active {
            self.office_marks.clear();
            if self.office_marks.capacity() > 16 {
                self.office_marks.shrink_to(16);
            }
            return true;
        }
        let mut clean = same_device;
        let mut next = Vec::with_capacity(self.office_marks.len().max(4));
        for slot in f.effect_slots() {
            if !crate::office::registry::is_mark(slot.mark) {
                continue;
            }
            let snap = crate::office::registry::bitmap(slot.mark).map(|d| {
                let bmp = d.bitmap();
                (d.version(), [bmp.pixel_width, bmp.pixel_height])
            });
            if clean
                && let Some(&(_, prev)) = self.office_marks.iter().find(|&&(m, _)| m == slot.mark)
                && prev != snap
            {
                clean = false;
            }
            next.push((slot.mark, snap));
        }
        self.office_marks = next;
        clean
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sync_egg_quiet(&mut self, f: &Frame<'_, App>, active: bool, same_device: bool) -> bool {
        if !active {
            self.egg_quiet = None;
            return true;
        }
        let Some(live) = f.rt.state.egg.live.as_deref() else {
            self.egg_quiet = None;
            return true;
        };
        if self.egg.animating()
            || live.game.is_some()
            || matches!(live.state, crate::egg::wordmark::State::Drag)
        {
            self.egg_quiet = None;
            return false;
        }
        let stamp = EggQuietStamp {
            state: live.state,
            shimmer: live.shimmer,
            page: live.page,
            geo: live.geo.get(),
        };
        let clean = same_device && self.egg_quiet == Some(stamp);
        self.egg_quiet = Some(stamp);
        clean
    }
}

impl rune::Compositor<App> for AppCompositor {
    fn draws_own(&self) -> bool {
        #[cfg(feature = "office")]
        if self.office.draws_own() {
            return true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.egg.draws_own() {
            return true;
        }
        false
    }

    fn partial_frames(&self) -> bool {
        true
    }

    fn release_gpu(&mut self) {
        *self = Self::default();
    }

    fn render(&mut self, f: &mut Frame<'_, App>) {
        #[cfg(any(feature = "office", not(target_arch = "wasm32")))]
        {
            let key = f.device_key();
            let same_device = self.last_device == Some(key);
            self.last_device = Some(key);

            #[cfg(feature = "office")]
            let office = self.office.prepare(f);
            #[cfg(not(feature = "office"))]
            let office = false;
            #[cfg(feature = "office")]
            let office_clean = self.sync_office_marks(f, office, same_device);
            #[cfg(not(feature = "office"))]
            let office_clean = true;

            #[cfg(not(target_arch = "wasm32"))]
            let egg = self.egg.prepare(f);
            #[cfg(target_arch = "wasm32")]
            let egg = false;
            #[cfg(not(target_arch = "wasm32"))]
            let egg_clean = self.sync_egg_quiet(f, egg, same_device);
            #[cfg(target_arch = "wasm32")]
            let egg_clean = true;

            if office_clean && egg_clean {
                f.effects_unchanged();
            }
            if !office && !egg {
                return f.draw_ui();
            }
            let clear = f.rt.clear_color();
            f.ui.set_fade_stops(f.rt.fade_stops());
            f.ui.set_element_shaders(f.rt.element_shaders());
            f.ui.prepare(f.device, f.queue, &mut f.rt.text.atlas, &f.rt.instances, f.size);
            let (queue, device) = (f.queue, f.device);
            #[cfg(feature = "office")]
            let pages = &mut self.office;
            #[cfg(not(target_arch = "wasm32"))]
            let egg = &mut self.egg;
            f.ui.draw_with(f.encoder, f.target, clear, &mut |pass, site| {
                #[cfg(not(target_arch = "wasm32"))]
                if crate::egg::gpu::is_mark(site.mark) {
                    egg.draw(pass, site, queue, device);
                    #[cfg(feature = "office")]
                    return;
                }
                #[cfg(feature = "office")]
                pages.draw(pass, site, queue, device);
            });
        }
        #[cfg(all(not(feature = "office"), target_arch = "wasm32"))]
        {
            f.effects_unchanged();
            f.draw_ui();
        }
    }

    fn animating(&self) -> bool {
        #[cfg(feature = "office")]
        if self.office.animating() {
            return true;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.egg.animating() {
            return true;
        }
        false
    }
}