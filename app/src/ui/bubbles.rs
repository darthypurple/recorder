//! Movable, resizable boxes ("bubbles") on the Record page.
//!
//! Each box's rectangle is stored as fractions of the page, so the layout
//! follows the window when it is resized. "Edit layout" turns on drag-to-move
//! and a corner grip to resize; the result is remembered between runs.

use std::collections::BTreeMap;

use egui::{pos2, vec2, Color32, CursorIcon, Id, Rect, Sense, Stroke, Vec2};
use serde::{Deserialize, Serialize};

use super::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Bubble {
    Logo,
    Preview,
    Devices,
    Record,
    Volume,
    Replay,
    Sources,
}

impl Bubble {
    /// Drawing order: later ones are on top.
    pub const ALL: [Bubble; 7] = [
        Bubble::Preview,
        Bubble::Devices,
        Bubble::Record,
        Bubble::Volume,
        Bubble::Replay,
        Bubble::Sources,
        Bubble::Logo,
    ];

    /// Whether the box gets a glass background (the record button floats).
    pub fn framed(self) -> bool {
        self != Bubble::Record
    }

    /// Default spot: the classic layout (centre column with the preview,
    /// a 360 px column on the right), worked out for this page size.
    fn default_rect(self, page: Rect) -> Rect {
        const SIDE_W: f32 = 360.0;
        let side = page.width() >= 1000.0;
        let main = if side {
            Rect::from_min_max(page.min, pos2(page.right() - SIDE_W, page.bottom()))
        } else {
            page
        };
        let cx = main.center().x;
        let col_x = if side { page.right() - SIDE_W + 12.0 } else { page.right() - SIDE_W - 12.0 };
        let col = |top: f32, h: f32| Rect::from_min_size(pos2(col_x, top), vec2(SIDE_W - 24.0, h));
        let top = page.top() + 72.0;
        let volume = col(top, 300.0);
        let replay = col(volume.bottom() + 12.0, 180.0);
        let sources_h = (page.bottom() - 8.0 - (replay.bottom() + 12.0)).clamp(200.0, 320.0);

        // Centre column: preview as big as fits above devices + record.
        const DEVICES_H: f32 = 180.0;
        const RECORD_H: f32 = 112.0;
        let room = page.bottom() - top - 12.0 - DEVICES_H - 10.0 - RECORD_H - 8.0;
        let w = (main.width() - 80.0).clamp(320.0, 860.0).min(((room - 16.0) * 16.0 / 9.0).max(320.0)) + 16.0;
        let preview = Rect::from_min_size(pos2(cx - w / 2.0, top), vec2(w, (w - 16.0) * 9.0 / 16.0 + 16.0));
        let centred = |y: f32, w: f32, h: f32| Rect::from_min_size(pos2(cx - w / 2.0, y), vec2(w, h));
        let devices = centred(preview.bottom() + 12.0, (main.width() - 40.0).min(420.0), DEVICES_H);
        match self {
            Bubble::Logo => centred(page.top() + 6.0, 190.0, 56.0),
            Bubble::Preview => preview,
            Bubble::Devices => devices,
            Bubble::Record => centred(devices.bottom() + 6.0, 280.0, RECORD_H),
            Bubble::Volume => volume,
            Bubble::Replay => replay,
            Bubble::Sources => col(replay.bottom() + 12.0, sources_h),
        }
    }

    fn min_size(self) -> Vec2 {
        match self {
            Bubble::Logo => vec2(110.0, 44.0),
            Bubble::Preview => vec2(240.0, 150.0),
            Bubble::Devices => vec2(220.0, 120.0),
            Bubble::Record => vec2(220.0, 112.0),
            Bubble::Volume => vec2(200.0, 140.0),
            Bubble::Replay => vec2(240.0, 120.0),
            Bubble::Sources => vec2(240.0, 120.0),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Layout {
    rects: BTreeMap<Bubble, [f32; 4]>,
}

const KEY: &str = "record_page_layout_v1";

pub fn load(ctx: &egui::Context) -> Layout {
    ctx.data_mut(|d| d.get_persisted::<Layout>(Id::unique(KEY))).unwrap_or_default()
}

pub fn save(ctx: &egui::Context, layout: &Layout) {
    ctx.data_mut(|d| d.insert_persisted(Id::unique(KEY), layout.clone()));
}

impl Layout {
    /// The box's rectangle on a page occupying `page`, kept at least its
    /// minimum size and inside the page.
    pub fn rect(&self, b: Bubble, page: Rect) -> Rect {
        let r = match self.rects.get(&b) {
            Some(f) => Rect::from_min_size(
                pos2(page.left() + f[0] * page.width(), page.top() + f[1] * page.height()),
                vec2(f[2] * page.width(), f[3] * page.height()),
            ),
            None => b.default_rect(page),
        };
        let r = fit(r, b.min_size(), page);
        if b == Bubble::Preview {
            // Keep the preview box 16:9 (plus its 8 px border), anchored at
            // the top-left corner so resizing from the grip feels natural.
            let inner = r.size() - vec2(16.0, 16.0);
            let w = inner.x.min(inner.y * 16.0 / 9.0);
            return Rect::from_min_size(r.min, vec2(w, w * 9.0 / 16.0) + vec2(16.0, 16.0));
        }
        r
    }

    fn set(&mut self, b: Bubble, r: Rect, page: Rect) {
        let (w, h) = (page.width().max(1.0), page.height().max(1.0));
        self.rects.insert(
            b,
            [(r.left() - page.left()) / w, (r.top() - page.top()) / h, r.width() / w, r.height() / h],
        );
    }

    pub fn is_default(&self) -> bool {
        self.rects.is_empty()
    }
}

/// Grow `r` to `min` (never past the page) and slide it back inside `page`.
fn fit(r: Rect, min: Vec2, page: Rect) -> Rect {
    let size = vec2(
        r.width().max(min.x).min(page.width()),
        r.height().max(min.y).min(page.height()),
    );
    let x = r.left().clamp(page.left(), page.right() - size.x);
    let y = r.top().clamp(page.top(), page.bottom() - size.y);
    Rect::from_min_size(pos2(x, y), size)
}

fn edit_id(b: Bubble) -> Id {
    Id::unique("bubble_edit").with(b)
}

/// Height of the grab bar along the top of a box, which moves it. It lies
/// over the box's title row (nothing clickable there); the Record box,
/// which has no title, starts its contents below it.
pub const GRAB_BAR: f32 = 20.0;

/// The strip that moves the box: the top bar between the corner handles,
/// or the whole box for the logo, which has nothing to click.
fn move_rect(rect: Rect, b: Bubble) -> Rect {
    if b == Bubble::Logo {
        return rect.shrink(8.0);
    }
    Rect::from_min_max(pos2(rect.left() + 16.0, rect.top() + 5.0), pos2(rect.right() - 16.0, rect.top() + 5.0 + GRAB_BAR))
}

/// Which sides of a box a resize handle moves.
#[derive(Clone, Copy, PartialEq)]
struct Sides {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

impl Sides {
    const fn new(left: bool, right: bool, top: bool, bottom: bool) -> Self {
        Self { left, right, top, bottom }
    }

    fn cursor(self) -> CursorIcon {
        match (self.left || self.right, self.top || self.bottom) {
            (true, false) => CursorIcon::ResizeHorizontal,
            (false, true) => CursorIcon::ResizeVertical,
            _ if (self.left && self.top) || (self.right && self.bottom) => CursorIcon::ResizeNwSe,
            _ => CursorIcon::ResizeNeSw,
        }
    }
}

/// Resize handles: the four corners first (so they win where they overlap
/// the edges), then the four edges.
const HANDLES: [Sides; 8] = [
    Sides::new(true, false, true, false),
    Sides::new(false, true, true, false),
    Sides::new(true, false, false, true),
    Sides::new(false, true, false, true),
    Sides::new(true, false, false, false),
    Sides::new(false, true, false, false),
    Sides::new(false, false, true, false),
    Sides::new(false, false, false, true),
];

/// The strip of `rect` a handle grabs: corners are squares, edges thin bands
/// between them.
fn handle_rect(rect: Rect, s: Sides) -> Rect {
    const CORNER: f32 = 16.0;
    const EDGE: f32 = 7.0;
    let corner = (s.left || s.right) && (s.top || s.bottom);
    let band = if corner { CORNER } else { EDGE };
    let (x0, x1) = if s.left {
        (rect.left(), rect.left() + band)
    } else if s.right {
        (rect.right() - band, rect.right())
    } else {
        (rect.left() + CORNER, rect.right() - CORNER)
    };
    let (y0, y1) = if s.top {
        (rect.top(), rect.top() + band)
    } else if s.bottom {
        (rect.bottom() - band, rect.bottom())
    } else {
        (rect.top() + CORNER, rect.bottom() - CORNER)
    };
    Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
}

/// Moves the dragged sides of `r` by `delta`, never shrinking it below
/// `min` (the side stops instead of pushing the opposite one). The preview
/// keeps 16:9, anchored on the sides that aren't being dragged.
fn resize(r: Rect, s: Sides, delta: Vec2, min: Vec2, b: Bubble) -> Rect {
    let mut n = r;
    if s.left {
        n.min.x = (n.min.x + delta.x).min(n.max.x - min.x);
    }
    if s.right {
        n.max.x = (n.max.x + delta.x).max(n.min.x + min.x);
    }
    if s.top {
        n.min.y = (n.min.y + delta.y).min(n.max.y - min.y);
    }
    if s.bottom {
        n.max.y = (n.max.y + delta.y).max(n.min.y + min.y);
    }
    if b == Bubble::Preview {
        // Width leads unless only a top/bottom edge is dragged.
        let horizontal = s.left || s.right;
        let (w, h) = if horizontal {
            let w = n.width();
            (w, (w - 16.0) * 9.0 / 16.0 + 16.0)
        } else {
            let h = n.height();
            ((h - 16.0) * 16.0 / 9.0 + 16.0, h)
        };
        let x = if s.left { n.max.x - w } else { n.min.x };
        let y = if s.top { n.max.y - h } else { n.min.y };
        n = Rect::from_min_size(pos2(x, y), vec2(w, h));
    }
    n
}

/// After the contents: resize handles on every corner and edge, the hover
/// outline, and applying any move or resize. Returns true when the layout
/// changed.
pub fn finish(ui: &mut egui::Ui, page: Rect, layout: &mut Layout, b: Bubble) -> bool {
    let rect = layout.rect(b, page);
    let mut new = rect;
    let body = ui.interact(move_rect(rect, b), edit_id(b).with("move"), Sense::drag());
    if body.dragged() {
        new = new.translate(body.drag_delta());
    }
    let mut resizing = false;
    let mut on_handle = None;
    for (i, s) in HANDLES.iter().enumerate() {
        let h = ui.interact(handle_rect(rect, *s), edit_id(b).with(("resize", i)), Sense::drag());
        if h.dragged() {
            new = resize(rect, *s, h.drag_delta(), b.min_size(), b);
            resizing = true;
        }
        if h.hovered() || h.dragged() {
            on_handle = Some(*s);
        }
    }
    if let Some(s) = on_handle {
        ui.ctx().set_cursor_icon(s.cursor());
    } else if body.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if body.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }

    // Outline and corner marks only while the pointer is on the box.
    let busy = body.dragged() || resizing;
    if ui.rect_contains_pointer(rect.expand(2.0)) || busy {
        let p = ui.painter();
        let accent = theme::accent().gamma_multiply(1.5);
        let strong = busy || on_handle.is_some();
        let color = if strong { accent } else { Color32::from_white_alpha(150) };
        p.rect_stroke(rect, 12, Stroke::new(if strong { 2.5 } else { 1.5 }, color), egui::StrokeKind::Inside);
        // Grab bar: a short pill centred on the top edge.
        if b != Bubble::Logo {
            let grab = body.hovered() || body.dragged();
            let pill = Rect::from_center_size(pos2(rect.center().x, rect.top() + 5.0 + GRAB_BAR / 2.0), vec2(44.0, 5.0));
            p.rect_filled(pill, 3, if grab { accent } else { Color32::from_white_alpha(200) });
        }
        // Little L-shaped marks in each corner show where to grab.
        let mark = Stroke::new(3.0, if strong { accent } else { Color32::from_white_alpha(220) });
        let (l, r, t, bt) = (rect.left() + 3.0, rect.right() - 3.0, rect.top() + 3.0, rect.bottom() - 3.0);
        const M: f32 = 12.0;
        for (c, dx, dy) in [(pos2(l, t), M, M), (pos2(r, t), -M, M), (pos2(l, bt), M, -M), (pos2(r, bt), -M, -M)] {
            p.line_segment([c, c + vec2(dx, 0.0)], mark);
            p.line_segment([c, c + vec2(0.0, dy)], mark);
        }
    }

    if new != rect {
        let new = fit(new, b.min_size(), page);
        layout.set(b, new, page);
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> Rect {
        Rect::from_min_size(pos2(100.0, 50.0), vec2(1600.0, 900.0))
    }

    #[test]
    fn resizes_from_any_side_without_pushing_the_other() {
        let r = Rect::from_min_size(pos2(100.0, 100.0), vec2(300.0, 200.0));
        let min = vec2(200.0, 120.0);
        // Top-left corner dragged up and left: bottom-right stays put.
        let n = resize(r, Sides::new(true, false, true, false), vec2(-50.0, -30.0), min, Bubble::Replay);
        assert_eq!(n.max, r.max);
        assert_eq!(n.min, pos2(50.0, 70.0));
        // Left edge dragged far right: stops at the minimum width.
        let n = resize(r, Sides::new(true, false, false, false), vec2(500.0, 0.0), min, Bubble::Replay);
        assert_eq!(n.right(), r.right());
        assert_eq!(n.width(), 200.0);
        // Preview from the top edge: keeps 16:9 and its bottom edge.
        let p = Rect::from_min_size(pos2(0.0, 0.0), vec2(16.0 * 40.0 + 16.0, 9.0 * 40.0 + 16.0));
        let n = resize(p, Sides::new(false, false, true, false), vec2(0.0, -90.0), min, Bubble::Preview);
        assert_eq!(n.bottom(), p.bottom());
        assert!(((n.width() - 16.0) / (n.height() - 16.0) - 16.0 / 9.0).abs() < 1e-3);
    }

    #[test]
    fn defaults_fit_inside_the_page() {
        let l = Layout::default();
        for b in Bubble::ALL {
            let r = l.rect(b, page());
            assert!(page().contains_rect(r), "{b:?} {r:?}");
        }
    }

    #[test]
    fn moved_boxes_stay_on_the_page_and_scale_with_it() {
        let mut l = Layout::default();
        let p = page();
        // Dragged far off the right edge: slides back inside.
        l.set(Bubble::Replay, Rect::from_min_size(pos2(5000.0, 100.0), vec2(300.0, 200.0)), p);
        let r = l.rect(Bubble::Replay, p);
        assert_eq!(r.right(), p.right());
        // A bigger window keeps the box in the same relative spot.
        l.set(Bubble::Replay, Rect::from_min_size(pos2(900.0, 500.0), vec2(320.0, 200.0)), p);
        let big = Rect::from_min_size(p.min, p.size() * 1.5);
        let r2 = l.rect(Bubble::Replay, big);
        assert!((r2.left() - (100.0 + 800.0 * 1.5)).abs() < 0.5);
        assert!((r2.width() - 480.0).abs() < 0.5);
        // Never smaller than the minimum.
        l.set(Bubble::Replay, Rect::from_min_size(pos2(900.0, 500.0), vec2(10.0, 10.0)), p);
        assert!(l.rect(Bubble::Replay, p).width() >= Bubble::Replay.min_size().x);
    }
}
