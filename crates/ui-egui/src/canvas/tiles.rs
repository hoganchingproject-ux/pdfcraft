//! The sharp part of a page larger than a texture, in tiles that stay where they are on the page.
//!
//! The page view draws one sharp picture of exactly the part in view, once the view rests: every move shows the
//! coarse picture of the whole page until then. Tiles that were on screen stay sharp wherever they move to, those
//! that come into view are drawn while the view still moves, and those around the view are drawn before they are
//! needed. The tiles of the zoom before stand in for those of a new one.

use std::collections::HashSet;

use craft::ui::primitives::textures::{Priority, TextureState, TextureStoreOptions, ThumbRequest, ThumbnailOptions, Thumbnails};
use craft::ui::runtime::frame::request_repaint_after;
use egui::{Color32, Context, Pos2, Rect, Vec2, pos2};

use super::PlacedPage;
use super::ahead::beside;
use super::cache::TILE_THRESHOLD;
use super::pictures::DocPages;

/// A tile's side in pixels: small enough that several are drawn at once, each in a few hundredths of a second.
const SIDE: u32 = 512;

/// The most memory tiles may ever take. What a view keeps goes by its size: [`KEPT`].
const MAX_BYTES: usize = 224 << 20;

/// How far around the view tiles are made ready, as a part of its size, and as much again where it is heading.
const AROUND: f32 = 0.4;

/// How far around the view tiles that were drawn are kept, as a part of its size: moving back needs no drawing.
const KEPT: f32 = 0.9;

/// Seconds a zoom must stay before its tiles are drawn: a wheel zoom passes through many.
const SETTLED: f64 = 0.06;

/// A tile: the view and the page, the scale (its bits) and the place among the tiles of the page at that scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Tile {
    pub(super) view: u64,
    pub(super) page: usize,
    scale: u32,
    at: [u32; 2],
}

/// A tile's place in pixels on the page as it is shown, turned, and the page's size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Place {
    pub(super) from: [u32; 2],
    pub(super) to: [u32; 2],
    pub(super) of: [u32; 2],
}

impl Tile {
    pub(super) fn scale(&self) -> f32 {
        f32::from_bits(self.scale)
    }

    /// Where it is on a page of `of` pixels.
    pub(super) fn place(&self, of: [u32; 2]) -> Place {
        let from = self.at.map(|n| n.saturating_mul(SIDE));
        let to = [0, 1].map(|axis| from[axis].saturating_add(SIDE).min(of[axis]));
        Place { from, to, of }
    }
}

/// What a view knows of its tiles.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Tiles {
    /// The scale its tiles are drawn at, and since when.
    scale: f32,
    since: f64,
    /// The scale of the tiles that stand in for them.
    before: Option<f32>,
    /// Where the page was on screen last pass, to tell where the view is heading.
    corner: Option<(usize, Pos2)>,
}

fn store(ctx: &Context) -> Thumbnails<Tile> {
    let mut options = TextureStoreOptions::pages();
    (options.budget.max_bytes, options.budget.max_entries) = (MAX_BYTES, 1024);
    (options.budget.uploads_per_pass, options.budget.upload_bytes_per_pass) = (64, 32 << 20);
    Thumbnails::in_context(ctx, "pdfcraft-tiles", ThumbnailOptions::new().max_side(SIDE).store(options))
}

/// Give the tiles back: no document shows.
pub(crate) fn forget(ctx: &Context) {
    store(ctx).cache().clear(ctx);
}

/// Whether a page shown at `scale` is drawn in tiles.
pub(super) fn used(source: &DocPages<'_>, page: usize, scale: f32) -> bool {
    let [w, h] = source.pixels(page, scale);
    w.max(h) as f32 > TILE_THRESHOLD && source.draws_parts_quickly(page)
}

/// The part of `page` in view within `within`, in points on screen.
fn seen(page: &PlacedPage, within: Rect) -> Rect {
    let (top, bottom) = page.band;
    let y = page.rect.min.y;
    Rect::from_min_max(pos2(page.rect.min.x, y + top), pos2(page.rect.max.x, y + bottom)).intersect(within)
}

/// The tiles of `page` at `scale` that `part` of the screen shows, each with its place on the page.
fn tiles_in(source: &DocPages<'_>, view: u64, page: &PlacedPage, scale: f32, part: Rect) -> Vec<(Tile, Place)> {
    let of = source.pixels(page.page, scale);
    let part = part.intersect(page.rect);
    if !(part.is_positive() && page.rect.is_positive()) {
        return Vec::new();
    }
    // The tiles from `lo` to `hi` along one axis, which the page fills from `start` for `length`.
    let along = |lo: f32, hi: f32, start: f32, length: f32, pixels: u32| {
        let tile = |v: f32| ((v - start) / length * pixels as f32 / SIDE as f32).max(0.0);
        let last = pixels.saturating_sub(1) / SIDE;
        (tile(lo) as u32).min(last)..=(tile(hi).ceil() as u32).saturating_sub(1).min(last)
    };
    let across = along(part.min.x, part.max.x, page.rect.min.x, page.rect.width(), of[0]);
    let down = along(part.min.y, part.max.y, page.rect.min.y, page.rect.height(), of[1]);
    let tile = |x, y| Tile { view, page: page.page, scale: scale.to_bits(), at: [x, y] };
    down.flat_map(|y| across.clone().map(move |x| (x, y))).map(|(x, y)| (tile(x, y), tile(x, y).place(of))).collect()
}

/// Where a tile at `place` goes on screen. At the page's own scale its pixels are the screen's.
fn on_screen(page: &PlacedPage, place: &Place, ppp: f32) -> Rect {
    let size = page.rect.size() * ppp;
    let exact = [size.x, size.y].iter().zip(place.of).all(|(shown, of)| (shown - of as f32).abs() < 1.5);
    let (origin, by) = if exact {
        ((page.rect.min.to_vec2() * ppp).round() / ppp, Vec2::splat(1.0 / ppp))
    } else {
        (page.rect.min.to_vec2(), Vec2::new(page.rect.width() / place.of[0] as f32, page.rect.height() / place.of[1] as f32))
    };
    let at = |[x, y]: [u32; 2]| (origin + Vec2::new(x as f32, y as f32) * by).to_pos2();
    Rect::from_min_max(at(place.from), at(place.to))
}

fn request(ppp: f32) -> ThumbRequest {
    ThumbRequest::exact(SIDE as f32 / ppp, ppp)
}

/// `priority`, higher the nearer `tile` is to the middle of the view: of equal ones the newest would be drawn first,
/// which leaves the tiles that were asked for before they came into view for last.
fn from_the_middle(priority: Priority, tile: Rect, within: Rect) -> Priority {
    /// Below what sets one kind of priority apart from the next.
    const STEPS: f32 = 90.0;
    let away = (tile.center() - within.center()).length() / within.size().length().max(1.0);
    Priority(priority.0 + (STEPS * (1.0 - away.clamp(0.0, 1.0))) as u32)
}

impl Tiles {
    /// Paint the tiles there are over the pictures of `pages`: those of the zoom before, then those of this one.
    pub(super) fn paint(&self, ui: &egui::Ui, source: &DocPages<'_>, view: u64, pages: &[PlacedPage], within: Rect) {
        let ctx = ui.ctx();
        let ppp = ctx.pixels_per_point();
        let thumbs = store(ctx);
        // Held, the store answers with what it has and starts nothing.
        thumbs.hold(true);
        for page in pages {
            let part = seen(page, within);
            if !part.is_positive() || !source.draws_parts_quickly(page.page) || page.rect.size().max_elem() * ppp <= TILE_THRESHOLD {
                continue;
            }
            let painter = ui.painter().with_clip_rect(part.intersect(ui.clip_rect()));
            for scale in self.before.into_iter().chain([self.scale]).filter(|s| *s > 0.0) {
                for (tile, place) in tiles_in(source, view, page, scale, part) {
                    let state = thumbs.state(ctx, &source.tiles(), &tile, &request(ppp), Priority::VISIBLE);
                    // While it is drawn again after an edit, the tile as it was.
                    if let Some(picture) = state.shown() {
                        painter.image(picture.id, on_screen(page, &place, ppp), picture.uv(), Color32::WHITE);
                    }
                }
            }
        }
        thumbs.hold(false);
    }

    /// After the pages were shown at `scale`: have the tiles in view drawn, and those the view may come to next.
    pub(super) fn follow(&mut self, ctx: &Context, source: &DocPages<'_>, view: u64, scale: f32, pages: &[PlacedPage], within: Rect) {
        // The canvas also runs once before it has placed the pages.
        if pages.is_empty() {
            return;
        }
        let now = ctx.input(|i| i.time);
        let ppp = ctx.pixels_per_point();
        let thumbs = store(ctx);
        if self.scale != scale {
            // The tiles of a zoom that only passed by were never drawn.
            let drawn = now - self.since >= SETTLED && self.scale > 0.0;
            *self = Self { scale, since: now, before: if drawn { Some(self.scale) } else { self.before }, corner: None };
        }
        let beside = beside(ctx, view);
        let in_tiles: Vec<&PlacedPage> = pages.iter().filter(|p| used(source, p.page, scale) && seen(p, within).is_positive()).collect();
        let Some(largest) = in_tiles.iter().max_by(|a, b| seen(a, within).area().total_cmp(&seen(b, within).area())) else {
            self.before = None;
            thumbs.cache().retain(ctx, |tile| beside.contains(&tile.view));
            return;
        };
        let corner = largest.rect.min;
        let heading = self.corner.filter(|(page, _)| *page == largest.page).map_or(Vec2::ZERO, |(_, from)| from - corner);
        self.corner = Some((largest.page, corner));
        let settled = now - self.since;
        if settled < SETTLED {
            request_repaint_after(ctx, SETTLED - settled);
            return;
        }
        let mut ready = true;
        let mut in_view = HashSet::new();
        for page in &in_tiles {
            for (tile, place) in tiles_in(source, view, page, scale, seen(page, within)) {
                let priority = from_the_middle(Priority::VISIBLE, on_screen(page, &place, ppp), within);
                let state = thumbs.state(ctx, &source.tiles(), &tile, &request(ppp), priority);
                ready &= !matches!(state, TextureState::Loading { .. });
                in_view.insert(tile);
            }
        }
        let ahead = |v: f32| if v.abs() < 0.5 { 0.0 } else { v.signum() };
        let around = (within.size() * AROUND).max(Vec2::splat(SIDE as f32 / ppp / 2.0));
        let near = within.expand2(around).union(within.translate(Vec2::new(ahead(heading.x), ahead(heading.y)) * around * 2.0));
        for page in &in_tiles {
            for (tile, place) in tiles_in(source, view, page, scale, near).into_iter().filter(|(tile, _)| !in_view.contains(tile)) {
                let priority = from_the_middle(Priority::NEAR, on_screen(page, &place, ppp), within);
                let _state = thumbs.state(ctx, &source.tiles(), &tile, &request(ppp), priority);
            }
        }
        if ready {
            self.before = None;
        }
        let kept = near.union(within.expand2(within.size() * KEPT));
        let scales = self.before.into_iter().chain([scale]);
        let keep: HashSet<Tile> = in_tiles
            .iter()
            .flat_map(|page| scales.clone().flat_map(|scale| tiles_in(source, view, page, scale, kept)))
            .map(|(tile, _)| tile)
            .collect();
        thumbs.cache().retain(ctx, |tile| keep.contains(tile) || beside.contains(&tile.view));
    }
}

#[cfg(test)]
mod tests {
    use super::super::ahead::tests::{rest, window};
    use super::super::pictures::{turned, unturned_tile};
    use super::*;

    /// A tile of a turned page is the same pixels as that part of the page turned whole.
    #[test]
    fn tiles_are_the_page_cut_up_however_it_is_turned() {
        let (w, h) = (1100u32, 700u32);
        let page: Vec<Color32> = (0..w * h).map(|i| Color32::from_rgb((i >> 16) as u8, (i >> 8) as u8, i as u8)).collect();
        let whole = egui::ColorImage::new([w as usize, h as usize], page.clone());
        for rotation in [0, 90, 180, 270] {
            let all = turned(whole.clone(), rotation);
            let of = all.size.map(|n| n as u32);
            for (x, y) in (0..of[1].div_ceil(SIDE)).flat_map(|y| (0..of[0].div_ceil(SIDE)).map(move |x| (x, y))) {
                let place = Tile { view: 0, page: 0, scale: 0, at: [x, y] }.place(of);
                let part = unturned_tile(place, rotation).expect("on the page");
                let cut: Vec<Color32> = (part.y..part.y + part.h)
                    .flat_map(|row| page[(row * w + part.x) as usize..][..part.w as usize].iter().copied())
                    .collect();
                let tile = turned(egui::ColorImage::new([part.w as usize, part.h as usize], cut), rotation);
                assert_eq!(tile.size, [0, 1].map(|axis| (place.to[axis] - place.from[axis]) as usize));
                let same = (0..tile.size[1]).all(|v| {
                    let from = (place.from[1] as usize + v) * all.size[0] + place.from[0] as usize;
                    all.pixels[from..][..tile.size[0]] == tile.pixels[v * tile.size[0]..][..tile.size[0]]
                });
                assert!(same, "turned {rotation}, tile {x} {y}");
            }
        }
    }

    /// The sharp tiles painted in the last frame: where they show, and their textures.
    fn painted(h: &egui_kittest::Harness<'static, crate::PdfCraftApp>) -> Vec<(Rect, egui::TextureId)> {
        let app = h.state();
        let view = &app.views[0];
        let source = DocPages::new(&app.session, view.id).rotated(view.view.rotation).revisions(&view.revisions);
        let thumbs = store(&h.ctx);
        thumbs.hold(true);
        let page = &view.session.placed[0];
        let ppp = h.ctx.pixels_per_point();
        let ids: Vec<_> = tiles_in(&source, view.view_key(), page, view.session.tiles.scale, page.rect)
            .iter()
            .filter_map(|(tile, _)| thumbs.state(&h.ctx, &source.tiles(), tile, &request(ppp), Priority::NEAR).shown().map(|t| t.id))
            .collect();
        thumbs.hold(false);
        let shapes = h.output().shapes.iter();
        shapes
            .filter(|s| ids.contains(&s.shape.texture_id()))
            .map(|s| (s.shape.visual_bounding_rect().intersect(s.clip_rect), s.shape.texture_id()))
            .collect()
    }

    /// What was in view stays sharp as the view moves, and so is what comes into view, at once: it was drawn before.
    #[test]
    fn a_page_in_tiles_stays_sharp_while_the_view_moves() {
        let (mut h, jobs) = window();
        rest(&mut h, &jobs);
        // Once to leave the fit to the window, then far in.
        h.state_mut().views[0].view.zoom_step(true, &craft::behavior::ZoomScheme::PHOTOSHOP);
        h.run_steps(2);
        h.state_mut().views[0].view.zoom = 5.0;
        rest(&mut h, &jobs);
        let covered = |tiles: &[(Rect, egui::TextureId)]| tiles.iter().map(|(r, _)| r.area()).sum::<f32>();
        let before = painted(&h);
        let shown = h.state().views[0].session.placed[0].rect;
        let whole = covered(&before);
        assert!(whole > 400.0 * 400.0, "tiles cover the view: {whole}");
        assert_eq!(rest(&mut h, &jobs), 0, "drawn once");

        // No job runs from here on: what shows was there already.
        h.hover_at(egui::pos2(600.0, 450.0));
        for _ in 0..4 {
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -45.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
                source: egui::MouseWheelSource::Unknown,
            });
            h.run_steps(1);
            let now = covered(&painted(&h));
            assert!((now - whole).abs() < whole * 0.01, "sharp all over while it moves: {now} of {whole}");
        }
        h.run_steps(20);
        assert!(h.state().views[0].session.placed[0].rect.min.distance(shown.min) > 100.0, "it moved");
        assert!((covered(&painted(&h)) - whole).abs() < whole * 0.01);

        // Closed, the tiles are given back.
        h.state_mut().views[0].view.zoom = 0.5;
        rest(&mut h, &jobs);
        assert!(store(&h.ctx).cache().statistics(&h.ctx).entries == 0, "a page that fits a picture needs none");
    }

    /// Two views side by side keep what is drawn for each: neither takes the other's away to be drawn again.
    #[test]
    fn views_side_by_side_keep_their_pictures_both() {
        let (mut h, jobs) = window();
        rest(&mut h, &jobs);
        let ctx = h.ctx.clone();
        h.state_mut().split_tab(&ctx, 0, false);
        rest(&mut h, &jobs);
        assert_eq!(rest(&mut h, &jobs), 0, "fit to the window, each drawn once");
        for view in &mut h.state_mut().views {
            view.view.zoom_step(true, &craft::behavior::ZoomScheme::PHOTOSHOP);
        }
        h.run_steps(2);
        for view in &mut h.state_mut().views {
            view.view.zoom = 5.0;
        }
        rest(&mut h, &jobs);
        assert_eq!(rest(&mut h, &jobs), 0, "in tiles, each drawn once");
        assert!(h.state().views.len() == 2 && h.state().views.iter().all(|v| v.session.tiles.corner.is_some()));
    }

    #[test]
    fn the_middle_of_the_view_is_drawn_first_and_what_shows_before_what_may() {
        let within = Rect::from_min_size(pos2(100.0, 50.0), Vec2::new(1200.0, 800.0));
        let at = |priority, x, y| from_the_middle(priority, Rect::from_center_size(pos2(x, y), Vec2::splat(512.0)), within);
        assert!(at(Priority::VISIBLE, 700.0, 450.0) > at(Priority::VISIBLE, 700.0, 800.0));
        assert!(at(Priority::VISIBLE, 9000.0, 9000.0) > at(Priority::NEAR, 700.0, 450.0));
        assert!(at(Priority::NEAR, 700.0, 1000.0) > at(Priority::NEAR, 700.0, 1500.0));
        assert!(at(Priority::NEAR, 9000.0, 9000.0) >= Priority::NEAR && at(Priority::VISIBLE, 9000.0, 0.0) >= Priority::VISIBLE);
    }

    /// Moving the view with the pointer over the page builds the window once for each frame.
    #[test]
    fn a_frame_of_a_move_is_one_pass() {
        let (mut h, jobs) = window();
        rest(&mut h, &jobs);
        h.state_mut().views[0].view.zoom_step(true, &craft::behavior::ZoomScheme::PHOTOSHOP);
        h.run_steps(2);
        h.state_mut().views[0].view.zoom = 5.0;
        h.hover_at(egui::pos2(600.0, 450.0));
        rest(&mut h, &jobs);
        let before = (h.ctx.cumulative_frame_nr(), h.ctx.cumulative_pass_nr());
        for _ in 0..12 {
            h.event(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::vec2(0.0, -20.0),
                phase: egui::TouchPhase::Move,
                modifiers: egui::Modifiers::NONE,
                source: egui::MouseWheelSource::Unknown,
            });
            h.run_steps(1);
        }
        let (frames, passes) = (h.ctx.cumulative_frame_nr() - before.0, h.ctx.cumulative_pass_nr() - before.1);
        assert!(passes <= frames + 1, "{passes} passes for {frames} frames");
    }
}
