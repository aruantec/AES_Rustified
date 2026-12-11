//! Pointer input for views that read the raw pointer (scroll deltas,
//! held buttons) instead of going through egui widget hit-testing.
//!
//! egui only routes widget clicks to the topmost layer; a view that
//! reads `smooth_scroll_delta` or `primary_down()` for a rect sees the
//! pointer even when a combo box list, a context menu or another area
//! is drawn over it. Every such view asks `pointer_free` first.

use eframe::egui::{Context, LayerId, Popup, Pos2};

/// Whether pointer input at `pos` belongs to a view drawn on `own`: no
/// popup (combo box list, context menu) is open, and no area above
/// `own` covers `pos`.
pub fn pointer_free(ctx: &Context, own: LayerId, pos: Pos2) -> bool {
    !Popup::is_any_open(ctx) && ctx.layer_id_at(pos).is_none_or(|l| l == own)
}

/// A held-button gesture (the 3DS stylus) that may only start from a
/// press made while the pointer was free: `pressed` = the button went
/// down this frame, `down` = it is held, `free` = `pointer_free` now.
/// A press that closed a combo box list keeps the button down for a few
/// frames after the list is gone; that press must not turn into a touch.
pub fn held_gesture(armed: &mut bool, pressed: bool, down: bool, free: bool) -> bool {
    if pressed {
        *armed = free;
    }
    if !down {
        *armed = false;
    }
    *armed && down
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui;

    fn frame(ctx: &Context, mut ui: impl FnMut(&mut egui::Ui)) {
        let mut out = ctx.run_ui(egui::RawInput::default(), |u| ui(u));
        out.textures_delta.clear();
    }

    /// An open popup (the Rendering panel's shader list) blocks the
    /// views underneath: the album strip scrolled with it open.
    #[test]
    fn an_open_popup_blocks_the_views_underneath() {
        let ctx = Context::default();
        frame(&ctx, |_| {});
        let base = LayerId::background();
        let p = Pos2::new(50.0, 50.0);
        assert!(pointer_free(&ctx, base, p));
        Popup::open_id(&ctx, egui::Id::unique("shader-list"));
        assert!(!pointer_free(&ctx, base, p), "popup open");
        Popup::close_all(&ctx);
        assert!(pointer_free(&ctx, base, p));
    }

    /// An area drawn over a view owns the pointer where it covers it.
    #[test]
    fn an_area_above_owns_the_pointer() {
        let ctx = Context::default();
        let draw = |ui: &mut egui::Ui| {
            egui::Area::new(egui::Id::unique("over"))
                .fixed_pos(Pos2::new(100.0, 100.0))
                .show(ui.ctx(), |ui| {
                    ui.allocate_exact_size(egui::vec2(80.0, 80.0), egui::Sense::click());
                });
        };
        frame(&ctx, draw);
        frame(&ctx, draw);
        let base = LayerId::background();
        assert!(!pointer_free(&ctx, base, Pos2::new(140.0, 140.0)), "under the area");
        assert!(pointer_free(&ctx, base, Pos2::new(20.0, 20.0)), "beside it");
    }

    /// A press made while a popup was open (clicking a combo box item
    /// over the 3DS touch screen) never becomes a touch, even after
    /// the popup closes while the button is still held.
    #[test]
    fn a_blocked_press_never_turns_into_a_touch() {
        let mut armed = false;
        assert!(!held_gesture(&mut armed, true, true, false), "press over the list");
        assert!(!held_gesture(&mut armed, false, true, true), "list closed, still held");
        assert!(!held_gesture(&mut armed, false, false, true), "released");
        assert!(held_gesture(&mut armed, true, true, true), "a free press touches");
        assert!(held_gesture(&mut armed, false, true, true), "and keeps touching while held");
        assert!(!held_gesture(&mut armed, false, false, true), "until released");
    }
}
