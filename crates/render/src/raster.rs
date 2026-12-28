//! Background page rasterization.
//!
//! A `RenderPool` parses lazily once and shares that immutable parser between workers. Render
//! caches stay worker-local. Requests carry a caller tag that is echoed back.
//!
//! **Robustness:** every page render runs under `catch_unwind`. A panic inside the renderer on a
//! malformed page yields an error and permanently retires the pool's shared parser generation.
//! Workers discard its caches/results and fall back to private parsers. There is no shared
//! rebuild loop, and a timed-out shared initialization is never started again in that pool.

use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, sync_channel};

#[cfg(test)]
mod radial_softmask_tests;
mod work_queue;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use work_queue::{ResultReceiver, WorkQueue};

use craft_pdf::interpret::font::{FontData, FontQuery};
use craft_pdf::interpret::hayro_cmap::CidFamily;
use craft_pdf::interpret::{ExtendedWarning, InterpreterSettings, InterpreterWarning};
use craft_pdf::raster::{self as shared_raster, Options as RasterOptions, RenderCache};
use craft_pdf::syntax::Pdf;
#[cfg(test)]
use hayro::vello_cpu::color::palette::css::WHITE;
#[cfg(test)]
use hayro::{RenderSettings, render_into};

use crate::{Pixels, ReadingColors};

#[cfg(not(target_arch = "wasm32"))]
mod kept;
mod pool;
#[cfg(not(target_arch = "wasm32"))]
mod recordings;
#[cfg(not(target_arch = "wasm32"))]
pub use kept::{clear_kept_drawings, keep_drawings_in, keep_notes, kept_drawings_size, kept_notes};

use pool::lock;
#[cfg(test)]
use pool::{BusyPublishGate, ParseGate, ParserState, PoolParser, RenderGate, Shared, same_request, worker, worker_settings};
pub use pool::{RenderPool, Retiring};

/// Monotonic-ish timer that is safe on wasm32 (where `std::time::Instant` panics).
#[derive(Clone, Copy)]
struct Stopwatch(#[cfg(not(target_arch = "wasm32"))] std::time::Instant);

impl Stopwatch {
    fn start() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        return Self(std::time::Instant::now());
        #[cfg(target_arch = "wasm32")]
        return Self();
    }
    fn millis(self) -> u32 {
        #[cfg(not(target_arch = "wasm32"))]
        return self.0.elapsed().as_millis() as u32;
        #[cfg(target_arch = "wasm32")]
        return 0;
    }
}

/// Per-document rendering configuration.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderConfig {
    /// User or owner password for encrypted documents.
    pub password: Option<Arc<str>>,
    /// Layer (optional content group) visibility overrides: (object number, generation, visible).
    pub layers: Arc<Vec<(i32, i32, bool)>>,
    /// View ▸ Hide all comments: markup annotations aren't drawn (fields and links still are).
    pub hide_comments: bool,
    /// Annotations shown or hidden for viewing in place of their Hidden and NoView flags (object
    /// number, generation, shown): fields a document's page actions and timers showed or hid
    /// (an animation's frames). Display only; the document never changes.
    pub annotations: Arc<Vec<(i32, i32, bool)>>,
    /// Annotations drawn with a form XObject as their normal appearance (object number and
    /// generation of the annotation, then of the form): push buttons a document's page actions
    /// and timers gave another icon (`buttonSetIcon`, an animation's frames). Display only; the
    /// document never changes.
    pub appearances: Arc<Vec<(i32, i32, i32, i32)>>,
    /// Refuse a whole-page raster that would be reduced by the renderer's hard size caps.
    /// Tiled requests remain available for pages that exceed those caps. Both modes refuse
    /// a raster whose rounded integer dimensions exceed the final pixel-allocation budget.
    pub reject_oversize: bool,
    /// View ▸ Reading colours: solid text and line-art paints are remapped for readability and
    /// the page clears to the setting's background. Display only; the document never changes.
    pub reading_colors: ReadingColors,
    /// The page clears to transparent instead of white (or the reading background): for a page
    /// holding only what is laid over another raster, such as a comment while it is dragged.
    pub transparent: bool,
    /// Draw a CID font of an Adobe CJK collection that the PDF does not embed with one face already
    /// installed on this machine (see `system_font`). Off by default and on only for on-screen
    /// viewer and preview rasters: exports, printing and OCR render without it, so nothing drawn with an
    /// installed font is saved or printed (licences.md; docs/development.md "Fonts and attribution").
    pub system_fonts: bool,
    /// The render is output for printing (print as image): the configuration's auto state for
    /// the View event (ISO 32000-2 §8.11.4.4) is not applied, since printing is not viewing.
    pub for_print: bool,
    /// Steps of JBIG2 decoding a render may take across the page's images, instead of the usual
    /// `hayro_syntax::MAX_PAGE_JBIG2_WORK`. Those past it aren't drawn, like an image that can't
    /// be decoded.
    pub jbig2_work: Option<u64>,
    /// Layer visibility overrides for print-preview rasters ([`PRINT_TAG`]), when the document
    /// prints its layers differently from how they are shown (the Print event's auto state, ISO
    /// 32000-2 §8.11.4.4): the preview shows the page as it prints. `None`: previews use `layers`.
    pub print_layers: Option<Arc<Vec<(i32, i32, bool)>>>,
}

impl RenderConfig {
    /// This configuration for a raster that is only shown on screen (the viewer, Combine
    /// thumbnails, figure previews): installed CJK faces may draw fonts the PDF doesn't embed.
    /// Never use it for anything that can be saved, printed, recognised or returned to an agent
    /// (licences.md; docs/development.md "Fonts and attribution").
    #[must_use]
    pub fn on_screen(self) -> Self {
        Self { system_fonts: true, ..self }
    }

    /// Build interpreter settings with layer and comment preferences and a font resolver that
    /// tries bundled Japanese faces, then opt-in installed CJK faces, then standard substitutes.
    /// Passwords belong to parser construction; request-specific preview overrides are applied
    /// by `render_page`, which also preserves the caller's warning and cancellation hooks.
    fn settings(&self) -> InterpreterSettings {
        let defaults = InterpreterSettings::default();
        let standard = defaults.font_resolver.clone();
        let system_fonts = self.system_fonts;
        InterpreterSettings {
            ocg_overrides: self.layers.clone(),
            view_auto_state: !self.for_print,
            hide_comments: self.hide_comments,
            annotation_overrides: self.annotations.clone(),
            appearance_overrides: self.appearances.clone(),
            font_resolver: Arc::new(move |query| {
                japanese_fallback(query).or_else(|| system_fonts.then(|| system_fallback(query)).flatten()).or_else(|| standard(query))
            }),
            jbig2_work: self.jbig2_work.unwrap_or(defaults.jbig2_work),
            ..defaults
        }
    }
}

/// A Japanese face from craft-fonts for a CID font of the Adobe-Japan1 collection that the PDF
/// doesn't embed (`HeiseiMin-W3`, `KozGoPro-Medium`, …). hayro's own substitutes for fonts that
/// aren't embedded are the Latin standard 14, so such text drew nothing. `None` for every other
/// font, and when PdfCraft was built without craft-fonts. Only Japanese: no other CJK face is
/// embedded whole.
fn japanese_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    if f.character_collection.as_ref()?.family != CidFamily::AdobeJapan1 {
        return None;
    }
    let face = match japanese_face(f.post_script_name.as_deref().unwrap_or_default(), f.is_serif, f.is_bold || f.font_weight >= 600) {
        // BIZ UDMincho before the document face (Shippori Mincho): it covers half-width katakana
        // (U+FF61–U+FF9F), which Shippori Mincho lacks, and a character the substitute lacks is
        // drawn as .notdef.
        JapaneseFace::Mincho => pdfcraft_fonts::ui_japanese_fonts()
            .into_iter()
            .find(|c| c.family == "BIZ UDMincho" && c.style == "Regular")
            .or_else(pdfcraft_fonts::document_japanese_font),
        JapaneseFace::Gothic { bold } => {
            let faces = pdfcraft_fonts::ui_japanese_fonts();
            let style = if bold { "Bold" } else { "Regular" };
            faces.iter().find(|c| c.family == "BIZ UDPGothic" && c.style == style).or(faces.first()).copied()
        }
    }?;
    Some((Arc::new(face.bytes), 0))
}

/// An installed face for a CID font of an Adobe CJK collection that the PDF doesn't embed and
/// craft-fonts has no face for (Traditional and Simplified Chinese, Korean, and Japanese in a
/// build without craft-fonts). `None` for every other font.
fn system_fallback(query: &FontQuery) -> Option<(FontData, u32)> {
    let FontQuery::Fallback(f) = query else { return None };
    crate::system_font::fallback(f)
}

#[derive(Debug, PartialEq)]
enum JapaneseFace {
    Mincho,
    Gothic { bold: bool },
}

/// Which kind of Japanese face stands in for the font named `name`: Mincho names (`HeiseiMin`,
/// `KozMin`, `Ryumin`, `MS-Mincho`) a serif Mincho; Gothic names (`…Gothic…`, `HeiseiKakuGo`,
/// `KozGo`, `…Maru…`) a sans Gothic; any other name by the font descriptor's serif flag.
fn japanese_face(name: &str, serif: bool, bold: bool) -> JapaneseFace {
    let name = name.to_ascii_lowercase();
    if name.contains("min") {
        JapaneseFace::Mincho
    } else if ["goth", "kakugo", "kozgo", "kaku", "maru"].iter().any(|k| name.contains(k)) || !serif {
        JapaneseFace::Gothic { bold }
    } else {
        JapaneseFace::Mincho
    }
}

/// Hard cap on a rendered side, to bound memory at extreme zoom levels (tiling arrives in M3.3).
pub const MAX_SIDE: f32 = 8192.0;
/// Hard cap on rendered pixels per page (~64 MP ≈ 256 MB RGBA).
pub const MAX_PIXELS: f32 = 64.0e6;

/// What a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum RequestKind {
    /// A raster of the page.
    #[default]
    Pixels,
    /// The page's text layer (glyphs with Unicode and boxes); `scale` is ignored.
    Text,
}

/// A region of a scaled page, in device pixels (for tiled rendering of large pages).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Tile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct RenderRequest {
    pub page: usize,
    pub kind: RequestKind,
    /// Render only this region (device pixels at `scale`). `None` renders the whole page.
    pub tile: Option<Tile>,
    /// Device pixels per PDF point.
    pub scale: f32,
    /// Caller-defined tag, echoed back (used for zoom generations / thumbnail vs page).
    pub tag: u64,
    /// Low-detail render for previews (page backdrops, thumbnails): images covering only a
    /// few device pixels are skipped. Never set it for a final render (tiles, whole pages,
    /// print, export): previews may differ by those pixels.
    pub preview: bool,
}

/// The tag bit of a print-preview raster. Such requests always render the document's true
/// colours, ignoring `RenderConfig::reading_colors`: a preview's job is fidelity to the
/// printout, and the print itself — imposed from the document — is never recoloured.
/// Installed-font fallback is also disabled, matching the output's font policy.
pub const PRINT_TAG: u64 = 1 << 60;

/// The reading colours a request renders with: print previews ([`PRINT_TAG`]) ignore the
/// document's setting and render with reading colours off.
fn request_reading(config: &RenderConfig, req: &RenderRequest) -> ReadingColors {
    if req.tag & PRINT_TAG != 0 { ReadingColors::default() } else { config.reading_colors }
}

/// What a render that panicked or overran the watchdog is remembered by: its page and kind. Not
/// its scale, tile or tag: the canvas tags every zoom level and tile anew, so a wider key would
/// let one pathological page tie up a worker for the full watchdog limit per zoom and per tile
/// (exhausting worker replacements) and re-parse the document for every new request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct RequestFailureKey {
    page: usize,
    kind: RequestKind,
}

impl From<RenderRequest> for RequestFailureKey {
    fn from(req: RenderRequest) -> Self {
        Self { page: req.page, kind: req.kind }
    }
}

#[derive(Debug)]
pub struct RenderedPage {
    pub request: RenderRequest,
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA8, row-major. Empty when `error` is set.
    pub rgba: Pixels,
    /// Why the page could not be rendered (renderer panic, empty page box, …).
    pub error: Option<String>,
    /// For `RequestKind::Text`.
    pub text: Option<Arc<crate::text::PageText>>,
    /// Non-fatal conditions that made the result partial or otherwise noteworthy.
    pub warnings: Vec<RenderWarning>,
    pub millis: u32,
}

/// A non-fatal condition reported while interpreting a page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderWarning {
    /// Content was left out at one of the renderer's limits: content past the page's
    /// decoded-content budget or its JBIG2 allowance, or a picture whose JBIG2 mask is past a
    /// decoder limit.
    ContentTruncated,
    /// A colour could not be computed (a colour space that cannot be read, or a Separation or
    /// DeviceN tint transform that cannot be evaluated) and was painted in a fallback colour.
    ColourFallback,
    /// An image's `/Indexed` colour space is malformed (ISO 32000-2 §8.6.6.3), so the image may be
    /// drawn wrongly or not at all. It is drawn recovered when it can be: indices past a lookup
    /// table shorter than m × (hival + 1) bytes in black, a `hival` past 255 taken as 255, a real
    /// one truncated, or (a `hival` below zero or not a number) the image in DeviceGray. With no
    /// lookup table at all (missing, not a string or a stream, or a stream that does not decode)
    /// it is not drawn. Reported once per page however many images it affects.
    MalformedIndexedImage,
    /// A Type 3 font without the `/Widths` it requires (ISO 32000-2 Table 110) was used; its
    /// glyphs were spaced by the widths their glyph procedures give.
    Type3WidthsMissing,
}

/// Counters for work performed by a renderer or render pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderStats {
    /// Number of parser construction attempts.
    pub parser_builds: u64,
    /// Number of pixel page interpretations, including tiled requests.
    pub page_interpretations: u64,
    /// Number of render requests accepted for processing.
    pub render_requests: u64,
    /// Number of requests that render only a tile.
    pub tile_requests: u64,
    /// Number of text-layer interpretations.
    pub text_interpretations: u64,
    /// Number of pixel rasterizations.
    pub rasterizations: u64,
}

#[derive(Default)]
struct AtomicRenderStats {
    parser_builds: AtomicU64,
    page_interpretations: AtomicU64,
    render_requests: AtomicU64,
    tile_requests: AtomicU64,
    text_interpretations: AtomicU64,
    rasterizations: AtomicU64,
}

impl AtomicRenderStats {
    fn record_request(&self, req: RenderRequest) {
        self.render_requests.fetch_add(1, Ordering::Relaxed);
        if req.tile.is_some() {
            self.tile_requests.fetch_add(1, Ordering::Relaxed);
        }
        match req.kind {
            RequestKind::Pixels => {
                self.page_interpretations.fetch_add(1, Ordering::Relaxed);
                self.rasterizations.fetch_add(1, Ordering::Relaxed);
            }
            RequestKind::Text => {
                self.text_interpretations.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&self) -> RenderStats {
        RenderStats {
            parser_builds: self.parser_builds.load(Ordering::Relaxed),
            page_interpretations: self.page_interpretations.load(Ordering::Relaxed),
            render_requests: self.render_requests.load(Ordering::Relaxed),
            tile_requests: self.tile_requests.load(Ordering::Relaxed),
            text_interpretations: self.text_interpretations.load(Ordering::Relaxed),
            rasterizations: self.rasterizations.load(Ordering::Relaxed),
        }
    }
}

/// Clamp a requested scale so the output respects `MAX_SIDE` and `MAX_PIXELS`.
pub fn effective_scale(width_pt: f32, height_pt: f32, scale: f32) -> f32 {
    let (w, h) = (width_pt.max(1.0), height_pt.max(1.0));
    let by_side = MAX_SIDE / w.max(h);
    let by_area = (MAX_PIXELS / (w * h)).sqrt();
    // The caps always win: a floor here once let a 934-million-point-wide page (a fuzzed file)
    // render 9 million pixels wide. Only guard against a zero or non-finite scale.
    let capped = scale.min(by_side).min(by_area);
    if capped.is_finite() && capped > 0.0 { capped } else { by_side.min(by_area).max(f32::MIN_POSITIVE) }
}

/// The dpi that `scale` is, rounded down, for an error message: whole dpi from 1 up. Below 1 (a
/// page so large that not even 1 dpi fits) it keeps two significant digits, so the CLI's
/// `--dpi`, which takes fractions, is not told "0".
fn dpi_hint(scale: f32) -> String {
    let dpi = f64::from(scale) * 72.0;
    if !(dpi.is_finite() && dpi > 0.0) || dpi >= 1.0 {
        return format!("{}", dpi.floor());
    }
    let decimals = (1.0 - dpi.log10().floor()).max(2.0) as i32;
    let unit = 10f64.powi(decimals);
    format!("{:.1$}", (dpi * unit).floor() / unit, decimals as usize)
}

/// Device pixels that cover `pt` points at `scale`: rounded up, as poppler's `pdftoppm` does, so
/// the last partial row or column of a page is drawn (anti-aliased against the background) rather
/// than cut off. Float noise up to 1/100 px is not rounded up, so 612 pt at 150 dpi stays 1275 px.
/// At least 1; saturates instead of overflowing.
pub fn device_pixels(pt: f32, scale: f32) -> u32 {
    let px = pt * scale - 0.01;
    if px.is_finite() { px.ceil().max(1.0) as u32 } else { 1 }
}

/// Extra threads for one whole-page render. One render holds them at a time: the pool already draws
/// several pages at once, and threads for each of them would only compete for the same cores. The
/// others render as they would without, and the pixels are the same either way.
struct PageThreads(u16);

impl PageThreads {
    /// More than two gain nothing here: the calling thread still reads the whole page itself.
    const FROM_CONTENT: u16 = 2;
    /// A recording is drawn in strips that need nothing of each other.
    const FROM_RECORDING: u16 = 3;

    fn take(count: u16) -> Self {
        // Fewer cores are busy with the pool's own workers and the window.
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let free = !cfg!(target_arch = "wasm32") && cores >= 4 && !PAGE_THREADS_TAKEN.swap(true, Ordering::AcqRel);
        Self(if free { count } else { 0 })
    }
}

impl Drop for PageThreads {
    fn drop(&mut self) {
        if self.0 > 0 {
            PAGE_THREADS_TAKEN.store(false, Ordering::Release);
        }
    }
}

static PAGE_THREADS_TAKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A picture's size and pixels, or a text layer.
type Output = (u32, u32, Pixels, Option<Arc<crate::text::PageText>>);

/// The recordings a render may use or add to.
#[cfg(not(target_arch = "wasm32"))]
struct SharedRecordings<'r> {
    recordings: &'r recordings::Recordings,
    /// Set once the page is no longer wanted at all, which ends reading it.
    abandoned: &'r Arc<AtomicBool>,
    /// Whether this render no longer is, which ends it, and waiting for another worker's read.
    stop: &'r (dyn Fn() -> bool + Sync),
    /// Draw nothing but a picture kept from an earlier time.
    kept_only: bool,
}
#[cfg(target_arch = "wasm32")]
type SharedRecordings<'r> = std::convert::Infallible;

/// What has been read of a document's heavy pages: every [`PageRenderer`] given it draws them from
/// that, so a zoom or a scroll doesn't read the page again ([`PageRenderer::render_shared`]). From
/// [`RenderPool::shared_pages`], which keeps it for the document's next version too.
#[derive(Clone)]
pub struct SharedPages {
    bytes: Arc<Vec<u8>>,
    #[cfg(not(target_arch = "wasm32"))]
    recordings: Arc<recordings::Recordings>,
}

impl SharedPages {
    /// Whether a small part of the page is drawn quickly, as far as has been seen: not when each part has to read a
    /// heavy page from its start.
    pub fn draws_parts_quickly(&self, page: usize) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.recordings.quick_in_parts(page);
        #[cfg(target_arch = "wasm32")]
        {
            let _never_recorded = page;
            false
        }
    }

    /// Whether the page is one that takes long to draw, as far as has been seen.
    pub fn is_heavy(&self, page: usize) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.recordings.has(page);
        #[cfg(target_arch = "wasm32")]
        {
            let _never_recorded = page;
            false
        }
    }

    /// For drawing each part of the document's pages once, such as an export in tiles: what was
    /// drawn isn't kept for a next time.
    pub fn for_export(bytes: Arc<Vec<u8>>) -> Self {
        Self {
            bytes,
            #[cfg(not(target_arch = "wasm32"))]
            recordings: Arc::new(recordings::Recordings::without_pictures()),
        }
    }
}

/// Render one page with a caller-owned parser and cache. Panics inside the renderer are caught
/// and reported as `Err((message, panicked))`. A heavy page is drawn from the recording
/// that is `shared`, or made for it.
fn render_page<'a>(
    pdf: &'a Pdf,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    config: &RenderConfig,
    req: RenderRequest,
    shared: Option<SharedRecordings<'_>>,
) -> Result<Output, (String, bool)> {
    // Print previews share the viewer pool, but must use the output font policy and the layers
    // as they print (`print_layers`). Keep the caller's cancellation/warning hooks and annotation
    // settings, except what a document's scripts show while it is read (`annotations`,
    // `appearances`), which never prints. A fresh cache is essential: hayro keys cached fonts by PDF dictionary, not by the
    // font resolver, so the viewer cache could supply an installed face even after changing the
    // resolver (and a cached missing font from print preview could blank the viewer on switching
    // back); nothing drawn with the viewer's layers is reused either.
    let print_settings;
    let print_cache;
    let print = req.tag & PRINT_TAG != 0;
    let print_layers = config.print_layers.as_ref().filter(|_| print);
    let live = !settings.annotation_overrides.is_empty() || !settings.appearance_overrides.is_empty();
    let (settings, cache) = if print && (config.system_fonts || print_layers.is_some() || live) {
        print_settings = InterpreterSettings {
            font_resolver: RenderConfig { system_fonts: false, ..config.clone() }.settings().font_resolver,
            ocg_overrides: print_layers.cloned().unwrap_or_else(|| settings.ocg_overrides.clone()),
            annotation_overrides: Arc::default(),
            appearance_overrides: Arc::default(),
            ..settings.clone()
        };
        print_cache = RenderCache::new();
        (&print_settings, &print_cache)
    } else {
        (settings, cache)
    };
    let reading = request_reading(config, &req);
    if req.kind == RequestKind::Text {
        let read = || {
            #[cfg(not(target_arch = "wasm32"))]
            if let (Some(shared), Some(page)) = (shared.as_ref().filter(|_| !print), pdf.pages().get(req.page)) {
                if let Some(text) = shared.text(req.page, page, cache, config, settings) {
                    return Some(text);
                }
                let (text, content_only) = crate::text::extract_page_noting_annotations(pdf, req.page, settings);
                let text = Arc::new(text?);
                if content_only {
                    shared.keep_text(page, config, &text);
                }
                return Some(text);
            }
            crate::text::extract_page(pdf, req.page, settings).map(Arc::new)
        };
        return match catch_unwind(AssertUnwindSafe(read)) {
            Ok(Some(t)) => Ok((0, 0, Pixels::default(), Some(t))),
            Ok(None) => Err((format!("page {} does not exist", req.page.saturating_add(1)), false)),
            Err(panic) => Err((format!("text extraction crashed on page {}: {}", req.page.saturating_add(1), panic_message(&panic)), true)),
        };
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let pages = pdf.pages();
        let page = pages.get(req.page).ok_or_else(|| (format!("page {} does not exist", req.page.saturating_add(1)), false))?;
        let (w, h) = page.render_dimensions();
        if !(w.is_finite() && h.is_finite()) || w < 0.5 || h < 0.5 {
            return Err((format!("page {} has an empty or invalid page box ({w}×{h} pt)", req.page.saturating_add(1)), false));
        }
        // Reading colours: the page clears to the setting's background, and solid text and
        // line-art paints are remapped (images and patterns never are). Off renders as before.
        let (background, color_replacement) = match reading.params {
            Some(p) => ([p.background[0], p.background[1], p.background[2], 255], Some(shared_raster::ColorReplacement::from(p))),
            None => ([255; 4], None),
        };
        let background = if config.transparent { [0; 4] } else { background };
        let mut options = match req.tile {
            // Tiles are bounded by construction, so the page itself may be arbitrarily large.
            Some(t) => {
                let scale = req.scale.clamp(0.01, 400.0);
                let (tw, th) = (t.w.clamp(1, 4096), t.h.clamp(1, 4096));
                RasterOptions {
                    scale: [scale, scale],
                    size: Some([tw, th]),
                    offset: [t.x as f32, t.y as f32],
                    background,
                    color_replacement,
                    ..Default::default()
                }
            }
            None => {
                let scale = effective_scale(w, h, req.scale);
                if config.reject_oversize && (!(req.scale.is_finite() && req.scale > 0.0) || req.scale > scale) {
                    return Err((
                        format!(
                            "requested page {} raster scale {req_scale} exceeds renderer limits (maximum scale {scale}, about {max_dpi} dpi for this page)",
                            req.page.saturating_add(1),
                            req_scale = req.scale,
                            max_dpi = dpi_hint(scale)
                        ),
                        false,
                    ));
                }
                // hayro floors the size when none is given, losing the partial edge pixels. The
                // scale keeps each side within MAX_SIDE (give or take float noise), so it fits u32.
                let side = |pt: f32| device_pixels(pt, scale).min(MAX_SIDE as u32);
                RasterOptions {
                    scale: [scale, scale],
                    size: Some([side(w), side(h)]),
                    offset: [0.0, 0.0],
                    background,
                    color_replacement,
                    ..Default::default()
                }
            }
        };
        // Rendered straight into a buffer of whole pixels, which the GUI takes over as is.
        let [w, h] = shared_raster::dimensions(page, &options).map_err(|error| match error {
            shared_raster::Error::OutputLimit => {
                let [rw, rh] = options.size.unwrap_or([0, 0]);
                (format!("page {} raster size {rw}x{rh} exceeds renderer pixel limit", req.page.saturating_add(1)), false)
            }
            other => (other.to_string(), false),
        })?;
        let (pw, ph) = (
            usize::try_from(w).map_err(|_| (format!("page {} is too large to render", req.page.saturating_add(1)), false))?,
            usize::try_from(h).map_err(|_| (format!("page {} is too large to render", req.page.saturating_add(1)), false))?,
        );
        let mut pixels = Pixels::zeroed(pw, ph).ok_or_else(|| (format!("page {} is too large to render", req.page.saturating_add(1)), false))?;
        // Previews render at low detail (tiny images are skipped); finals always draw all.
        let mut preview_settings = settings.clone();
        preview_settings.preview = req.preview;
        // A print preview shows what prints, and printing is not the View event.
        preview_settings.view_auto_state &= req.tag & PRINT_TAG == 0;
        let failed = |error| match error {
            shared_raster::Error::BackendPanic => (format!("renderer crashed on page {}", req.page.saturating_add(1)), true),
            other => (other.to_string(), false),
        };
        // A print preview has settings of its own, so its content reads differently.
        #[cfg(not(target_arch = "wasm32"))]
        let shared = shared.as_ref().filter(|_| !print);
        #[cfg(not(target_arch = "wasm32"))]
        if req.tile.is_none()
            && !req.preview
            && let Some(s) = shared
            && let Some((over, picture)) = s.recordings.kept_before(req.page, page, cache, (config, &preview_settings), &options, s.abandoned)
        {
            let from = shared_raster::Recorded { part: shared_raster::RecordedPart::Over(&picture), stop: s.stop };
            shared_raster::render_recording_into(page, &over.recording, &from, cache, &preview_settings, &options, pixels.bytes_mut())
                .map_err(failed)?;
            over.warn(&preview_settings);
            return Ok((w, h, pixels, None));
        }
        #[cfg(not(target_arch = "wasm32"))]
        if shared.is_some_and(|s| s.kept_only) {
            return Err(("no picture is kept".into(), false));
        }
        #[cfg(not(target_arch = "wasm32"))]
        let recorded = match shared {
            Some(s) => s.recordings.get(req.page, page, cache, (config, &preview_settings), s.abandoned, s.stop).map_err(failed)?,
            None => None,
        };
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(recorded) = recorded {
            let threads = req.tile.is_none().then(|| PageThreads::take(PageThreads::FROM_RECORDING));
            options.threads = threads.as_ref().map_or(0, |t| t.0);
            let stop = shared.map_or(&(|| false) as &(dyn Fn() -> bool + Sync), |s| s.stop);
            let draw = |part, pixels: &mut Pixels| {
                let from = shared_raster::Recorded { part, stop };
                shared_raster::render_recording_into(page, &recorded.recording, &from, cache, &preview_settings, &options, pixels.bytes_mut())
            };
            let place = shared.and_then(|s| Some((s.recordings.pictures.as_ref()?, recorded.picture_of(&options, req.preview)?)));
            let content = match place {
                Some((pictures, of)) => {
                    // A part of a page is drawn quickly, and hardly ever the same part again.
                    let on_disk = req.tile.is_none() && !req.preview && shared.is_some_and(|s| s.recordings.as_opened) && !pdf.is_encrypted();
                    match pictures.get(&of, on_disk) {
                        Some(content) => Some(content),
                        None => {
                            let started = std::time::Instant::now();
                            draw(shared_raster::RecordedPart::Content, &mut pixels).map_err(failed)?;
                            let slow = started.elapsed() >= recordings::WORTH_KEEPING;
                            let picture = pictures.keep(of.clone(), [w, h], pixels.bytes_mut());
                            if let Some(picture) = picture.as_ref().filter(|_| on_disk && slow) {
                                kept::keep_picture(&of, picture);
                            }
                            picture
                        }
                    }
                }
                None => None,
            };
            let part = content.as_deref().map_or(shared_raster::RecordedPart::Whole, shared_raster::RecordedPart::Over);
            draw(part, &mut pixels).map_err(failed)?;
            recorded.warn(&preview_settings);
            return Ok((w, h, pixels, None));
        }
        // A tile shows little of a heavy page, so nearly all its time goes to reading the page.
        let threads = req.tile.is_none().then(|| PageThreads::take(PageThreads::FROM_CONTENT));
        options.threads = threads.as_ref().map_or(0, |t| t.0);
        shared_raster::render_into(page, cache, &preview_settings, &options, pixels.bytes_mut()).map_err(failed)?;
        Ok((w, h, pixels, None))
    }));
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(e),
        Err(panic) => Err((format!("renderer crashed on page {}: {}", req.page.saturating_add(1), panic_message(&panic)), true)),
    }
}

fn finish(req: RenderRequest, start: Stopwatch, r: Result<Output, (String, bool)>, warnings: Vec<RenderWarning>) -> RenderedPage {
    let millis = start.millis();
    match r {
        Ok((width, height, rgba, text)) => RenderedPage { request: req, width, height, rgba, error: None, text, warnings, millis },
        Err((e, _)) => RenderedPage { request: req, width: 0, height: 0, rgba: Pixels::default(), error: Some(e), text: None, warnings, millis },
    }
}

fn warning_settings(settings: &InterpreterSettings, warnings: Arc<Mutex<Vec<RenderWarning>>>) -> InterpreterSettings {
    let target = warnings.clone();
    let extended_target = warnings;
    InterpreterSettings {
        warning_sink: Arc::new(move |warning| {
            // Nested forms, Type 3 glyphs and patterns are interpreted again and each reports the
            // exhausted budget: each warning is recorded once per page.
            let warning = match warning {
                InterpreterWarning::ContentTruncated => RenderWarning::ContentTruncated,
                InterpreterWarning::UnsupportedFont | InterpreterWarning::ImageDecodeFailure => return,
            };
            let mut warnings = lock(&target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        extended_warning_sink: Arc::new(move |warning| {
            // Colours that fell back, malformed indexed colour spaces, and Type 3 fonts without
            // `/Widths`: each warning is recorded once per page.
            let warning = match warning {
                ExtendedWarning::ColorFallback => RenderWarning::ColourFallback,
                ExtendedWarning::MalformedIndexedImage => RenderWarning::MalformedIndexedImage,
                ExtendedWarning::Type3WidthsMissing => RenderWarning::Type3WidthsMissing,
            };
            let mut warnings = lock(&extended_target);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }),
        ..settings.clone()
    }
}

fn take_warnings(warnings: &Mutex<Vec<RenderWarning>>) -> Vec<RenderWarning> {
    std::mem::take(&mut *lock(warnings))
}

/// A renderer over one parsed document, for one caller at a time (used by the CLI and tests).
pub struct PageRenderer {
    bytes: Arc<Vec<u8>>,
    config: RenderConfig,
    /// The parsed document, or what to tell the user when it could not be opened.
    pdf: Result<Pdf, String>,
    settings: InterpreterSettings,
    stats: RenderStats,
}

impl PageRenderer {
    pub fn new(bytes: Arc<Vec<u8>>, config: RenderConfig) -> Self {
        let pdf = load(&bytes, config.password.as_deref());
        let settings = config.settings();
        Self { bytes, config, pdf, settings, stats: RenderStats { parser_builds: 1, ..RenderStats::default() } }
    }

    pub fn page_count(&self) -> usize {
        self.pdf.as_ref().map(|p| p.pages().len()).unwrap_or(0)
    }

    /// Snapshot the work counters collected by this renderer.
    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Extract one page for statistics, with semantic exclusions. Never rasterizes or panics.
    pub fn filtered_text(&mut self, page: usize, filter: crate::text::TextFilter) -> Result<crate::PageText, String> {
        let pdf = self.pdf.as_ref().map_err(String::clone)?;
        self.stats.text_interpretations = self.stats.text_interpretations.saturating_add(1);
        catch_unwind(AssertUnwindSafe(|| crate::text::extract_page_filtered(pdf, page, &self.settings, filter)))
            .map_err(|e| format!("text extraction failed: {}", panic_message(&e)))?
    }

    /// Render one page. Never panics.
    pub fn render(&mut self, req: RenderRequest) -> RenderedPage {
        self.render_from(req, None)
    }

    /// [`Self::render`] from what is `shared` of the document's pages, reading a heavy page for the
    /// others when nothing has yet. It ends with an error once `stop` says that the picture is no longer
    /// wanted, except reading a page, which the next picture needs too. `shared` of other bytes than this renderer's is left alone.
    pub fn render_shared(&mut self, req: RenderRequest, shared: &SharedPages, stop: &(dyn Fn() -> bool + Sync)) -> RenderedPage {
        if !Arc::ptr_eq(&self.bytes, &shared.bytes) {
            return self.render(req);
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _no_threads_to_share_with = stop;
            self.render(req)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.render_shared_or_kept(req, shared, stop, false)
        }
    }

    /// [`Self::render_shared`] of a whole page when a picture of it at this very size is kept from an earlier
    /// time the document was open and the page isn't read yet; `None` at once when there is none.
    pub fn render_kept(&mut self, req: RenderRequest, shared: &SharedPages, stop: &(dyn Fn() -> bool + Sync)) -> Option<RenderedPage> {
        #[cfg(target_arch = "wasm32")]
        {
            let _nothing_is_kept = (req, shared, stop);
            None
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let here = Arc::ptr_eq(&self.bytes, &shared.bytes);
            here.then(|| self.render_shared_or_kept(req, shared, stop, true)).filter(|out| out.error.is_none())
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn render_shared_or_kept(&mut self, req: RenderRequest, shared: &SharedPages, stop: &(dyn Fn() -> bool + Sync), kept_only: bool) -> RenderedPage {
        // The page is read to its end whatever becomes of this render: the next one needs it.
        let abandoned = Arc::new(AtomicBool::new(false));
        let out = self.render_from(req, Some(SharedRecordings { recordings: &shared.recordings, abandoned: &abandoned, stop, kept_only }));
        // Shown by a picture from an earlier time: read it now, for the zoom that comes next.
        if req.kind == RequestKind::Pixels
            && out.error.is_none()
            && shared.recordings.has(req.page)
            && !shared.recordings.known(req.page, &self.config)
        {
            read_ahead(shared.clone(), self.config.clone(), req.page);
        }
        out
    }

    fn render_from(&mut self, req: RenderRequest, shared: Option<SharedRecordings<'_>>) -> RenderedPage {
        let start = Stopwatch::start();
        if self.pdf.is_ok() {
            self.stats.render_requests += 1;
            if req.tile.is_some() {
                self.stats.tile_requests += 1;
            }
            match req.kind {
                RequestKind::Pixels => {
                    self.stats.page_interpretations += 1;
                    self.stats.rasterizations += 1;
                }
                RequestKind::Text => self.stats.text_interpretations += 1,
            }
        }
        let pdf = match self.pdf.as_ref() {
            Ok(pdf) => pdf,
            Err(e) => return finish(req, start, Err((e.clone(), false)), Vec::new()),
        };
        let cache = RenderCache::new();
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let settings = warning_settings(&self.settings, warnings.clone());
        let r = render_page(pdf, &cache, &settings, &self.config, req, shared);
        let warnings = take_warnings(&warnings);
        if matches!(r, Err((_, true))) {
            self.pdf = load(&self.bytes, self.config.password.as_deref());
            self.stats.parser_builds += 1;
        }
        finish(req, start, r, warnings)
    }
}

/// Read `page` for `shared` on a thread of its own.
#[cfg(not(target_arch = "wasm32"))]
fn read_ahead(shared: SharedPages, config: RenderConfig, page: usize) {
    let read = move || {
        let Some(pdf) = parse(&shared.bytes, config.password.as_deref()) else { return };
        let settings = config.settings();
        let read = catch_unwind(AssertUnwindSafe(|| {
            let cache = RenderCache::new();
            let page_of = pdf.pages().get(page)?;
            shared.recordings.get(page, page_of, &cache, (&config, &settings), &Arc::default(), &|| false).ok()
        }));
        if read.is_err() {
            log::warn!("page {} could not be read ahead", page.saturating_add(1));
        }
    };
    if let Err(e) = std::thread::Builder::new().name("pdfcraft-read".into()).spawn(read) {
        log::debug!("page {} is read when it is drawn: {e}", page.saturating_add(1));
    }
}

fn parse(bytes: &Arc<Vec<u8>>, password: Option<&str>) -> Option<Pdf> {
    load(bytes, password).ok()
}

/// [`parse`], saying why a document did not open: a missing or incorrect password in the words
/// [`inspect`](crate::inspect) uses (ISO 32000-2 §7.6.4.1), anything else as a parse failure.
/// Never panics.
fn load(bytes: &Arc<Vec<u8>>, password: Option<&str>) -> Result<Pdf, String> {
    match crate::backend::open(bytes.clone(), password) {
        Ok(pdf) => Ok(pdf),
        Err(e @ (crate::OpenError::NeedsPassword | crate::OpenError::WrongPassword)) => Err(e.to_string()),
        Err(_) => Err("the document could not be parsed".into()),
    }
}

pub(crate) fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>().map(ToString::to_string).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "unknown panic".into())
}

#[cfg(test)]
mod tests;
