//! The "Add Url" / "Add Playlist" prompt — a port of Lacrima's
//! `AddUrlPopupContent`/`AddPlaylistPopupContent` overlays: dimmed
//! scrim, centered title + rounded textbox, 0.45s CubicEaseOut fade.
//! Enter and Esc both dismiss (Lacrima's Submit commands close the
//! popup either way); the caller reads the text on close and adds the
//! item(s) when it's non-empty.

use eframe::egui::{self, Align2, Color32, FontId, Key, Pos2, Rect, Stroke, Vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Url,
    Playlist,
}

pub struct UrlPrompt {
    kind: Kind,
    text: String,
    /// True while the overlay exists on screen (in or out fade).
    open: bool,
    /// Visibility target — false during the dismiss fade.
    shown: bool,
    /// One-shot focus request for the freshly opened textbox.
    want_focus: bool,
    /// Set while a playlist expansion is in flight (Lacrima's
    /// IsAddingPlaylist) — blocks re-entry.
    pub playlist_busy: bool,
    /// Pass the prompt last drew in. A second `ui` call in the same
    /// pass is ignored: two copies of the textbox each re-take focus
    /// from the other every frame, so typed text reached neither.
    drawn_pass: Option<u64>,
}

impl UrlPrompt {
    pub fn new() -> Self {
        Self {
            kind: Kind::Url,
            text: String::new(),
            open: false,
            shown: false,
            want_focus: false,
            playlist_busy: false,
            drawn_pass: None,
        }
    }

    pub fn open(&mut self, kind: Kind, ctx: &egui::Context) {
        if self.playlist_busy && kind == Kind::Playlist {
            return;
        }
        self.kind = kind;
        self.text.clear();
        self.open = true;
        self.shown = true;
        self.want_focus = true;
        // animate_bool jumps to its target on first call — seed the id
        // at 0 so the first painted frame actually fades in.
        ctx.animate_bool(egui::Id::unique("url-prompt-fade"), false);
    }

    /// Hit-test gating: nothing behind the scrim may receive input
    /// while the prompt is up (same rule as the tag editor).
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Start the dismiss fade (back button) — the pending text is
    /// still submitted on close, like Enter/Esc.
    pub fn dismiss(&mut self) {
        self.shown = false;
    }

    /// Paint + input. Returns `Some((kind, url))` when the prompt
    /// dismisses with non-empty text — the submitted link to add.
    pub fn ui(
        &mut self,
        ui: &mut egui::Ui,
        content: Rect,
        s: f32,
    ) -> Option<(Kind, String)> {
        if !self.open {
            return None;
        }
        let ctx = ui.ctx().clone();
        let pass = ctx.cumulative_pass_nr();
        if self.drawn_pass == Some(pass) {
            return None;
        }
        self.drawn_pass = Some(pass);
        // Same 0.45s CubicEaseOut as Lacrima's popup opacity
        // transition.
        let id = egui::Id::unique("url-prompt-fade");
        let fade = ctx.animate_bool_with_time_and_easing(
            id,
            self.shown,
            0.45,
            egui::emath::easing::cubic_out,
        );
        if fade <= 0.001 && !self.shown {
            self.open = false;
            let text = self.text.trim().to_string();
            return (!text.is_empty()).then(|| (self.kind, text));
        }
        ctx.request_repaint();

        // Scrim — swallows pointer input over the whole content area
        // (Lacrima's popup grid blocks hit-testing the same way; it
        // does not close on click, only Enter/Esc).
        let painter = ui.painter().clone();
        painter.rect_filled(
            content,
            egui::CornerRadius::ZERO,
            Color32::from_black_alpha(230).gamma_multiply(fade),
        );
        let _ = ui.interact(content, ui.scope_id().with("url-prompt-scrim"), egui::Sense::click());

        // Centered column: "Enter Url" + the rounded textbox.
        let (title, hint, icon_list) = match self.kind {
            Kind::Url => ("Enter Url", "Enter Url here", false),
            Kind::Playlist => ("Enter Url", "Enter Playlist Url here", true),
        };
        // Capped to the content width — the mini shell is narrower
        // than the 450px pill and clipped both ends of it.
        let box_w = (450.0 * s).min(content.width() - 32.0 * s).max(120.0 * s);
        let box_h = 45.0 * s;
        let title_h = 34.0 * s;
        let gap = 16.0 * s;
        let total_h = title_h + gap + box_h;
        let cy = content.center().y - total_h * 0.5;

        painter.text(
            Pos2::new(content.center().x, cy + title_h * 0.5),
            Align2::CENTER_CENTER,
            title,
            FontId::proportional(26.0 * s),
            Color32::WHITE.gamma_multiply(0.92 * fade),
        );

        let box_rect = Rect::from_center_size(
            Pos2::new(content.center().x, cy + title_h + gap + box_h * 0.5),
            Vec2::new(box_w, box_h),
        );
        let bg = Color32::from_black_alpha(204).gamma_multiply(fade);
        let border = Color32::from_white_alpha(68).gamma_multiply(fade);
        painter.rect_filled(box_rect, box_h * 0.5, bg);
        painter.rect_stroke(
            box_rect,
            box_h * 0.5,
            Stroke::new(1.5 * s, border),
            egui::StrokeKind::Inside,
        );

        // Left icon — monitor+triangle for urls, list+triangle for
        // playlists (Lacrima's InnerLeftContent glyphs).
        let ic = Pos2::new(box_rect.min.x + 22.0 * s, box_rect.center().y);
        let icol = Color32::from_white_alpha(150).gamma_multiply(fade);
        let iw = 15.0 * s;
        if icon_list {
            for i in 0..3 {
                let y = ic.y + (i as f32 - 1.0) * 5.0 * s;
                painter.line_segment(
                    [
                        Pos2::new(ic.x - iw * 0.5, y),
                        Pos2::new(ic.x - iw * 0.5 + 3.0 * s, y),
                    ],
                    Stroke::new(1.4 * s, icol),
                );
                painter.line_segment(
                    [
                        Pos2::new(ic.x - iw * 0.5 + 5.0 * s, y),
                        Pos2::new(ic.x + iw * 0.5, y),
                    ],
                    Stroke::new(1.4 * s, icol),
                );
            }
        } else {
            painter.rect_stroke(
                Rect::from_center_size(
                    Pos2::new(ic.x, ic.y - 1.0 * s),
                    Vec2::new(iw, iw * 0.72),
                ),
                1.5 * s,
                Stroke::new(1.4 * s, icol),
                egui::StrokeKind::Inside,
            );
            painter.line_segment(
                [
                    Pos2::new(ic.x - 4.0 * s, ic.y + 4.5 * s),
                    Pos2::new(ic.x + 4.0 * s, ic.y + 4.5 * s),
                ],
                Stroke::new(1.4 * s, icol),
            );
        }
        // Play triangle inside the icon.
        let t = 4.0 * s;
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(ic.x - t * 0.45, ic.y - 1.0 * s - t * 0.7),
                Pos2::new(ic.x - t * 0.45, ic.y - 1.0 * s + t * 0.7),
                Pos2::new(ic.x + t * 0.75, ic.y - 1.0 * s),
            ],
            icol,
            Stroke::NONE,
        ));

        // Textbox — frameless; the pill above is the visual. Left
        // padding clears the icon. The child ui's max_rect is itself
        // text-height centered on the box (the search_pill pattern —
        // a full-height rect leaves the single-line galley top-biased
        // no matter the row alignment).
        let line_h = 16.0 * s * 1.4;
        let text_rect = Rect::from_min_max(
            Pos2::new(
                box_rect.min.x + 42.0 * s,
                box_rect.center().y - line_h * 0.5,
            ),
            Pos2::new(
                box_rect.max.x - 16.0 * s,
                box_rect.center().y + line_h * 0.5,
            ),
        );
        let mut tui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(text_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        tui.visuals_mut().override_text_color =
            Some(Color32::WHITE.gamma_multiply(0.92 * fade));
        tui.visuals_mut().widgets.inactive.bg_stroke = Stroke::NONE;
        tui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        tui.visuals_mut().widgets.hovered.weak_bg_fill = Color32::TRANSPARENT;
        tui.visuals_mut().widgets.active.weak_bg_fill = Color32::TRANSPARENT;
        // hint_text resolves TextStyle::Body, not TextEdit::font —
        // pin it so the hint renders at the same size.
        tui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(16.0 * s));
        let resp = tui.add(
            egui::TextEdit::singleline(&mut self.text)
                .hint_text(hint)
                .font(FontId::proportional(16.0 * s))
                .text_color(Color32::WHITE.gamma_multiply(0.92 * fade))
                .desired_width(text_rect.width() - 4.0 * s)
                .frame(egui::Frame::NONE),
        );
        // The box keeps focus while the modal is up — a click anywhere
        // (the 45px pill around the 22px text row, or the scrim) used
        // to take focus away, and treating that focus loss as "submit"
        // closed the prompt on the first click. Focusing also places
        // the caret: a programmatic request_focus leaves the edit state
        // without a cursor range, so typing worked but no caret was
        // ever painted.
        if self.shown && (self.want_focus || !resp.has_focus()) {
            focus_with_caret(&ctx, &resp, &self.text);
            self.want_focus = false;
        }
        // Only Enter (submit) and Esc (dismiss) close it — Lacrima's
        // popup processes the text on close either way.
        if ctx.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Escape)) {
            self.shown = false;
        }
        None
    }
}

/// Focus the textbox with a caret at the end of `text`.
fn focus_with_caret(ctx: &egui::Context, resp: &egui::Response, text: &str) {
    resp.request_focus();
    let mut state = egui::TextEdit::load_state(ctx, resp.id).unwrap_or_default();
    if state.cursor.char_range().is_none() {
        let end = egui::text::CCursor::new(text.chars().count());
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(end)));
        state.store(ctx, resp.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run one frame of the prompt; returns the closed-with value.
    fn frame(
        ctx: &egui::Context,
        p: &mut UrlPrompt,
        events: Vec<egui::Event>,
    ) -> Option<(Kind, String)> {
        let mut out = None;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))),
            focused: true,
            events,
            ..Default::default()
        };
        let o = ctx.run_ui(input, |ui| {
            let r = ui.max_rect();
            out = p.ui(ui, r, 1.0);
        });
        drop(o);
        out
    }

    fn click(pos: Pos2) -> Vec<egui::Event> {
        let b = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        vec![egui::Event::PointerMoved(pos), b(true), b(false)]
    }

    /// Clicking the textbox (anywhere on the pill) must not close the
    /// prompt; the box keeps focus with a caret so typing goes in, and
    /// only Enter submits.
    #[test]
    fn clicking_the_box_keeps_prompt_open_and_focused() {
        let ctx = egui::Context::default();
        let mut p = UrlPrompt::new();
        p.open(Kind::Url, &ctx);
        frame(&ctx, &mut p, vec![]);
        // The pill centre sits below the screen centre; click its
        // upper part — outside the 22px text row, on the pill.
        for pos in [Pos2::new(500.0, 370.0), Pos2::new(500.0, 383.0), Pos2::new(120.0, 120.0)] {
            frame(&ctx, &mut p, click(pos));
            frame(&ctx, &mut p, vec![]);
            assert!(p.is_open() && p.shown, "click at {pos:?} closed the prompt");
        }
        frame(&ctx, &mut p, vec![egui::Event::Text("https://x.y/z".into())]);
        assert_eq!(p.text, "https://x.y/z", "typing lands in the box");
        // Caret exists (a cursor range) so it is painted.
        let id = ctx.memory(|m| m.focused()).expect("box focused");
        let st = egui::TextEdit::load_state(&ctx, id).expect("edit state");
        assert!(st.cursor.char_range().is_some(), "caret placed");
        // Enter submits after the fade.
        frame(&ctx, &mut p, vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(!p.shown);
        let mut got = None;
        for _ in 0..200 {
            if let Some(r) = frame(&ctx, &mut p, vec![]) {
                got = Some(r);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(got, Some((Kind::Url, "https://x.y/z".into())));
    }

    /// Mini mode drew the prompt twice per pass (the mini shell's copy
    /// plus the main overlay tail's, under different ids). The copies
    /// stole focus from each other every frame and nothing typed ever
    /// landed. The second call in a pass must be a no-op.
    #[test]
    fn drawing_twice_in_one_pass_still_takes_typing() {
        let ctx = egui::Context::default();
        let mut p = UrlPrompt::new();
        p.open(Kind::Url, &ctx);
        let run = |p: &mut UrlPrompt, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 700.0))),
                focused: true,
                events,
                ..Default::default()
            };
            let o = ctx.run_ui(input, |ui| {
                let r = ui.max_rect();
                // Two different parents → two different auto ids, like
                // the mini scope and the main overlay tail.
                ui.scope(|ui| {
                    p.ui(ui, r, 1.0);
                });
                ui.scope(|ui| {
                    ui.scope(|ui| {
                        p.ui(ui, r, 1.0);
                    });
                });
            });
            drop(o);
        };
        for _ in 0..3 {
            run(&mut p, vec![]);
        }
        run(&mut p, vec![egui::Event::Text("abc".into())]);
        assert_eq!(p.text, "abc", "typing lands with a doubled draw");
    }
}
