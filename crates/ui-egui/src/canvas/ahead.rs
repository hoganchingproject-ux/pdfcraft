//! A large picture of a page that takes long to draw, made once the view rests.
//!
//! Such a page shows its old picture, stretched, until the one for a new zoom is drawn. With a large picture
//! already there it shows sharp lines at once, whatever the zoom: through the whole of a wheel zoom, and until the
//! exact picture replaces it. Nothing is made while the reader zooms or moves, and a picture under way is dropped.

use std::collections::{HashMap, HashSet};

use craft::ui::primitives::textures::{Priority, TextureState, TextureStoreOptions, ThumbRequest, ThumbnailOptions, Thumbnails, texture_side};
use craft::ui::runtime::frame::request_repaint_after;
use egui::{Color32, Context, Rect, pos2};

use super::cache::TILE_THRESHOLD;
use super::pictures::DocPages;
use super::{PageViewState, PlacedPage};

/// The picture's longest side: three quarters of the largest a page's own picture gets, in little more than half its
/// memory (27 MB). It shows for a second or two.
pub(super) const AHEAD_SIDE: u32 = TILE_THRESHOLD as u32 / 4 * 3;

/// Seconds the view rests before the picture is made.
const REST: f64 = 0.35;

/// How many times larger than its place the picture may be: shrunk further, thin lines break up, and the page's old
/// picture looks better.
const SHRINK: f32 = 2.5;

/// What a picture is of: the view, the page and its version, and the view's rotation.
type Of = (u64, usize, (u64, u64), u16);

/// What a view knows of the picture made ahead of its page.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Ahead {
    /// Where the view was last pass, and since when.
    place: Option<(f64, (f64, f64), usize)>,
    since: f64,
    /// The picture that is made: drawing it again takes no time, as what it was drawn from is kept.
    made: Option<Of>,
}

/// One store for every view: only the picture of the page on screen is worth its memory.
fn store(ctx: &Context) -> Thumbnails<(u64, usize)> {
    Thumbnails::in_context(ctx, "pdfcraft-ahead", ThumbnailOptions::new().max_side(texture_side(ctx)).store(TextureStoreOptions::pages()))
}

/// The other views on screen now, as `view` is: two drawings side by side keep their pictures both.
pub(super) fn beside(ctx: &Context, view: u64) -> HashSet<u64> {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|data| {
        let shown = data.get_temp_mut_or_default::<HashMap<u64, u64>>(egui::Id::unique("pdfcraft-views-shown"));
        shown.insert(view, pass);
        shown.retain(|_, last| pass.saturating_sub(*last) <= 3);
        shown.keys().copied().filter(|other| *other != view).collect()
    })
}

/// Give the picture back: no document shows.
pub(crate) fn forget(ctx: &Context) {
    store(ctx).cache().clear(ctx);
}

/// Whether a page `longest` pixels long is drawn in parts, over a coarse picture of the whole.
fn in_parts(longest: f32) -> bool {
    longest.round() > TILE_THRESHOLD
}

impl Ahead {
    /// The page whose picture in this version is made: the coarse picture under its sharp part can then be that
    /// one too.
    pub(super) fn made(&self, source: &DocPages<'_>, view: u64) -> Option<usize> {
        self.made
            .filter(|(v, page, version, turned)| (*v, *version, *turned) == (view, source.version(*page), source.turned()))
            .map(|(_, page, ..)| page)
    }

    /// After the pages were shown: have the picture made, or keep it, once the view rests and all else is drawn.
    pub(super) fn follow(&mut self, ctx: &Context, source: &DocPages<'_>, view: u64, state: &PageViewState, pages: &[PlacedPage]) {
        // The canvas also runs once before it has placed the pages.
        if pages.is_empty() {
            return;
        }
        let now = ctx.input(|i| i.time);
        let ppp = ctx.pixels_per_point();
        let thumbs = store(ctx);
        let shown = pages.iter().max_by(|a, b| area(a).total_cmp(&area(b))).filter(|p| source.is_heavy(p.page));
        let beside = beside(ctx, view);
        let Some(shown) = shown else {
            thumbs.cache().retain(ctx, |(of, _)| beside.contains(of));
            return;
        };
        let key = (view, shown.page);
        thumbs.cache().retain(ctx, |k| *k == key || beside.contains(&k.0));
        let place = (state.zoom, state.offset, shown.page);
        if self.place != Some(place) {
            (self.place, self.since) = (Some(place), now);
        }
        if !pages.iter().all(|p| matches!(p.picture, TextureState::Ready(_))) {
            return;
        }
        let made = self.made(source, view) == Some(shown.page);
        let longest = shown.rect.size().max_elem() * ppp;
        if in_parts(longest) && made {
            // The page's own picture is this one now.
            thumbs.cache().forget(ctx, &key);
            return;
        }
        let rested = now - self.since;
        if rested < REST {
            request_repaint_after(ctx, REST - rested);
            return;
        }
        let request = ThumbRequest::exact(AHEAD_SIDE as f32 / ppp, ppp);
        if let TextureState::Ready(_) = thumbs.state(ctx, &source.keyed(view), &key, &request, Priority::NEAR) {
            self.made = Some((view, shown.page, source.version(shown.page), source.turned()));
        }
    }
}

fn area(page: &PlacedPage) -> f32 {
    page.rect.width() * (page.band.1 - page.band.0)
}

/// Paint the picture made ahead over each page of `pages` whose own picture for this zoom is on its way.
pub(super) fn paint(ui: &egui::Ui, source: &DocPages<'_>, view: u64, pages: &[PlacedPage], within: Rect) {
    let ppp = ui.ctx().pixels_per_point();
    let side = AHEAD_SIDE.min(texture_side(ui.ctx()));
    for page in pages {
        let TextureState::Loading { stand_in, .. } = &page.picture else { continue };
        let longest = page.rect.size().max_elem() * ppp;
        let finer = stand_in.is_none_or(|old| old.size.width.max(old.size.height) < side);
        if !finer || longest * SHRINK < side as f32 || !source.is_heavy(page.page) {
            continue;
        }
        let thumbs = store(ui.ctx());
        // Held, the store answers with what it has and starts nothing.
        thumbs.hold(true);
        let request = ThumbRequest::exact(AHEAD_SIDE as f32 / ppp, ppp);
        let state = thumbs.state(ui.ctx(), &source.keyed(view), &(view, page.page), &request, Priority::NEAR);
        thumbs.hold(false);
        if let TextureState::Ready(picture) = state {
            let (top, bottom) = page.band;
            let band = Rect::from_min_max(pos2(page.rect.min.x, page.rect.min.y + top), pos2(page.rect.max.x, page.rect.min.y + bottom));
            ui.painter().with_clip_rect(band.intersect(within).intersect(ui.clip_rect())).image(picture.id, page.rect, picture.uv(), Color32::WHITE);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::PdfCraftApp;
    use craft::host::{AppInfo, Host, ManualJobs, Wake};
    use egui_kittest::Harness;
    use std::sync::Arc;

    /// One page of many short lines, enough that it is read only once.
    pub(crate) fn drawing() -> Vec<u8> {
        let mut state = 7u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            f64::from(state >> 8) / f64::from(1u32 << 24)
        };
        let mut content = String::from("0.3 w\n");
        for _ in 0..12_000 {
            let (x, y) = (next() * 1500.0, next() * 1000.0);
            content += &format!("{x:.3} {y:.3} m {:.3} {:.3} l S\n", x + next() * 20.0, y + next() * 20.0);
        }
        let mut pdf = b"%PDF-1.7\n".to_vec();
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 1520 1020] /Contents 4 0 R >>".to_owned(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        let mut at = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            at.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n{object}\nendobj\n", i + 1).bytes());
        }
        let table = pdf.len();
        pdf.extend(b"xref\n0 5\n0000000000 65535 f \n");
        at.iter().for_each(|at| pdf.extend(format!("{at:010} 00000 n \n").bytes()));
        pdf.extend(format!("trailer << /Size 5 /Root 1 0 R >>\nstartxref\n{table}\n%%EOF").bytes());
        pdf
    }

    /// Runs frames with their jobs for a while; how many jobs there were.
    pub(crate) fn rest(h: &mut Harness<'static, PdfCraftApp>, jobs: &ManualJobs) -> usize {
        (0..60)
            .map(|_| {
                h.run_steps(1);
                jobs.run_all()
            })
            .sum()
    }

    fn picture(h: &Harness<'static, PdfCraftApp>) -> Option<craft::ui::primitives::textures::CachedTexture> {
        let view = &h.state().views[0];
        let app = h.state();
        let source = DocPages::new(&app.session, view.id).rotated(view.view.rotation).revisions(&view.revisions);
        let ppp = h.ctx.pixels_per_point();
        let thumbs = store(&h.ctx);
        thumbs.hold(true);
        let key = (view.view_key(), 0);
        let state = thumbs.state(&h.ctx, &source.keyed(key.0), &key, &ThumbRequest::exact(AHEAD_SIDE as f32 / ppp, ppp), Priority::NEAR);
        thumbs.hold(false);
        if let TextureState::Ready(picture) = state { Some(picture) } else { None }
    }

    /// A window that shows [`drawing`], and the jobs it asks for.
    pub(crate) fn window() -> (Harness<'static, PdfCraftApp>, Arc<ManualJobs>) {
        let jobs = Arc::new(ManualJobs::new());
        let queue = jobs.clone();
        let h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |cc| {
            crate::PdfCraftApp::install_runtime(&cc.egui_ctx);
            let host = Host::builder(AppInfo { id: "pdfcraft", name: "PdfCraft", version: "0" }).jobs(queue.clone()).build();
            let services = crate::AppServices::new(
                Wake::none(),
                craft::platform::clipboard::Clipboard::new(craft::platform::clipboard::SystemClipboard::new()),
                None,
                None,
                craft::platform::open::FileIntake::new(Wake::none()).0,
                craft::platform::watch::FileWatch::new(Wake::none()).inline(),
            );
            let mut app = PdfCraftApp::with_host(Arc::new(host), services);
            app.open_bytes(&egui::Context::default(), "drawing.pdf", None, drawing()).expect("opens");
            app
        });
        (h, jobs)
    }

    /// The picture is made once when the view rests, kept while it does, drawn over the old picture of a new zoom,
    /// and gone with the document.
    #[test]
    fn a_heavy_page_has_a_large_picture_ready_for_the_next_zoom() {
        let (mut h, jobs) = window();
        rest(&mut h, &jobs);
        let made = picture(&h).expect("made while the view rests");
        // The test's textures are smaller than a window's.
        let side = AHEAD_SIDE.min(texture_side(&h.ctx));
        assert_eq!(made.size.width, side);
        assert_eq!(rest(&mut h, &jobs), 0, "made once");
        assert_eq!(picture(&h), Some(made), "kept while the view rests");

        // Another zoom: until its picture is drawn, this one shows.
        h.state_mut().views[0].view.zoom_step(true, &craft::behavior::ZoomScheme::PHOTOSHOP);
        h.run_steps(2);
        let shows = |h: &Harness<'static, PdfCraftApp>, id| h.output().shapes.iter().any(|s| s.shape.texture_id() == id);
        assert!(matches!(h.state().views[0].session.placed[0].picture, TextureState::Loading { .. }));
        assert!(shows(&h, made.id), "the large picture stands in");
        rest(&mut h, &jobs);
        assert!(!shows(&h, made.id), "the exact picture took over");

        // Drawn in parts, the page has this picture as its own.
        h.state_mut().views[0].view.zoom = 4.0;
        rest(&mut h, &jobs);
        assert_eq!(picture(&h), None);
        let whole = h.state().views[0].session.placed[0].picture.shown().expect("a picture of the whole page");
        assert_eq!(whole.size.width, side);
        assert_eq!(rest(&mut h, &jobs), 0);
    }
}
