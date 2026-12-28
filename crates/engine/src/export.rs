//! Export a PDF ▸ Image and Text (execution plan M10.3, the first formats).
//!
//! [`Exporter`] renders pages to PNG, JPEG or TIFF at a resolution and extracts reading-order
//! text, from the copy a document displays ([`Document::export_source`]): its working file, so
//! unsaved edits and hidden layers are respected, with what is drawn for display only.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError, mpsc};

use pdfcraft_render::{PageRenderer, RenderConfig, RenderRequest, RequestKind, SharedPages, Tile};

use crate::Document;

/// At most this many pages are drawn at once by [`Exporter::images`].
const MAX_IMAGE_WORKERS: usize = 8;
/// Bytes of rasters [`Exporter::images`] may hold at once: 1 GiB, about 16 Letter pages at 300 dpi.
/// Each worker holds one page (the raster, its RGB copy and the encoded file), so large pages run
/// on fewer workers; a page over the cap still exports, on one worker, as it did before.
const IMAGE_MEMORY: f64 = 1024.0 * 1024.0 * 1024.0;

/// The most pixels of an exported page, and the longest side: an A0 sheet at 300 dpi is 14,043 by
/// 9,933 pixels. In the browser memory is short, and the renderer's own limits hold.
const MAX_EXPORT_PIXELS: f64 = 150.0e6;
const MAX_EXPORT_SIDE: f64 = 32_768.0;
/// The tiles a page past the renderer's limits is drawn in.
const EXPORT_TILE: (u32, u32) = (4096, 2048);

/// The scale nearest `scale` that a page of `size` points is exported at.
fn export_scale((w, h): (f32, f32), scale: f32) -> f32 {
    let whole = pdfcraft_render::effective_scale(w, h, scale);
    if whole >= scale || cfg!(target_arch = "wasm32") {
        return whole;
    }
    let (w, h) = (f64::from(w.max(1.0)), f64::from(h.max(1.0)));
    let most = (MAX_EXPORT_SIDE / w.max(h)).min((MAX_EXPORT_PIXELS / (w * h)).sqrt());
    if most.is_finite() { scale.min(most as f32).max(whole) } else { whole }
}

/// A page's pixels, as the renderer drew them or, for one drawn in tiles, over white.
enum Drawn {
    Whole(pdfcraft_render::RenderedPage),
    Tiled { width: u32, height: u32, rgb: Vec<u8> },
}

/// Page `page` drawn at `dpi`, in tiles from `shared` when it is too large to draw at once.
fn draw(
    renderer: &mut PageRenderer,
    shared: &SharedPages,
    page: usize,
    size: Option<(f32, f32)>,
    dpi: f64,
    config: &RenderConfig,
) -> Result<Drawn, String> {
    let asked = (dpi.clamp(18.0, 1200.0) / 72.0) as f32;
    let failed = |e: String| format!("page {}: {e}", page + 1);
    let scale = size.map_or(asked, |size| export_scale(size, asked));
    let tiled = size.filter(|&(w, h)| pdfcraft_render::effective_scale(w, h, scale) < scale);
    // Tiles are put together without their transparency. A page that must not be drawn smaller
    // than asked is left to the renderer, which says so.
    let Some((w, h)) = tiled.filter(|_| !config.transparent && !(config.reject_oversize && scale < asked)) else {
        let r = renderer.render(RenderRequest { page, scale: asked, ..Default::default() });
        return match r.error {
            Some(e) => Err(failed(e)),
            None => Ok(Drawn::Whole(r)),
        };
    };
    let (width, height) = (pdfcraft_render::device_pixels(w, scale), pdfcraft_render::device_pixels(h, scale));
    let too_large = || failed(format!("a {width}×{height} picture is too large to export"));
    let row = usize::try_from(width).ok().and_then(|w| w.checked_mul(3)).ok_or_else(too_large)?;
    let bytes = usize::try_from(height).ok().and_then(|h| h.checked_mul(row)).ok_or_else(too_large)?;
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(bytes).map_err(|_| too_large())?;
    rgb.resize(bytes, 255);
    let (tile_w, tile_h) = EXPORT_TILE;
    for (y, band) in (0..height).step_by(tile_h as usize).zip(rgb.chunks_mut(row * tile_h as usize)) {
        for x in (0..width).step_by(tile_w as usize) {
            let tile = Tile { x, y, w: tile_w.min(width - x), h: tile_h.min(height - y) };
            let r = renderer.render_shared(RenderRequest { page, scale, tile: Some(tile), ..Default::default() }, shared, &|| false);
            if let Some(e) = r.error {
                return Err(failed(e));
            }
            let drawn = over_white(&r.rgba);
            for (line, out) in drawn.chunks_exact(tile.w as usize * 3).zip(band.chunks_exact_mut(row)) {
                if let Some(out) = out.get_mut(x as usize * 3..).and_then(|out| out.get_mut(..line.len())) {
                    out.copy_from_slice(line);
                }
            }
        }
    }
    Ok(Drawn::Tiled { width, height, rgb })
}

impl Drawn {
    /// The picture encoded as `format`, saying it was drawn at `dpi`.
    fn encode(self, format: ImageFormat, dpi: f64) -> Result<Vec<u8>, String> {
        match self {
            Self::Whole(r) => encode_image(r.width, r.height, &r.rgba, format, dpi),
            Self::Tiled { width, height, rgb } => match format {
                ImageFormat::Png => png_of(width, height, craft_image_codecs::ChannelLayout::Rgb, rgb),
                ImageFormat::Jpeg { quality } => jpeg_of(width, height, rgb, quality, dpi),
                ImageFormat::Tiff => tiff_of(width, height, rgb, dpi),
            },
        }
    }
}

/// Tells the workers of [`Exporter::images`] to stop when dropped.
struct StopWorkers<'a> {
    stop: &'a AtomicBool,
    handed_over: &'a (Mutex<usize>, Condvar),
}

impl Drop for StopWorkers<'_> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Taken under the lock, so a worker between its check and its wait still sees it.
        drop(self.handed_over.0.lock().unwrap_or_else(PoisonError::into_inner));
        self.handed_over.1.notify_all();
    }
}

/// Renders and extracts pages of one document state.
pub struct Exporter {
    renderer: PageRenderer,
    /// What drawing one tile of a heavy page read of it, for the next.
    shared: SharedPages,
    /// What the renderer draws, for the extra renderers [`Exporter::images`] starts.
    bytes: std::sync::Arc<Vec<u8>>,
    config: pdfcraft_render::RenderConfig,
    pages: usize,
    /// Each page's displayed size in points, for [`Exporter::dpi_used`].
    sizes: Vec<(f32, f32)>,
}

/// What an export needs from a document, as plain values that can move to a worker thread.
#[derive(Clone)]
pub struct ExportSource {
    pub bytes: std::sync::Arc<Vec<u8>>,
    pub config: pdfcraft_render::RenderConfig,
    pub pages: usize,
    /// Each page's displayed size in points (after `/Rotate` and `/UserUnit`).
    pub sizes: Vec<(f32, f32)>,
}

impl Document {
    /// What an export reads, for exporting on another thread. These are the displayed
    /// bytes, so they may carry appearances PdfCraft drew that the file itself does not hold:
    /// missing comment appearances, and the signature states of named-layer signature
    /// appearances. Exports and Print as Image follow the page as shown; the viewer's badges
    /// are not document content and never enter them. Saving uses the working file.
    pub fn export_source(&self) -> ExportSource {
        ExportSource {
            bytes: self.display.clone(),
            config: self.config.clone(),
            pages: self.info.pages.len(),
            sizes: self.info.pages.iter().map(|p| (p.width, p.height)).collect(),
        }
    }
}

/// Export all images: the images `pages` (0-based) use, each once, skipping those under
/// `min_side` pixels on their shorter side. JPEGs come out unchanged, other images as PNG.
pub fn extract_images(src: &ExportSource, pages: &[usize], min_side: u32) -> Result<pdfcraft_create::ImageExport, String> {
    let doc = pdfcraft_cos::Document::open_with_password(src.bytes.clone(), src.config.password.as_deref()).map_err(|e| e.to_string())?;
    Ok(pdfcraft_create::extract_images(&doc, pages, min_side))
}

/// The backdrop each of `pages` (0-based) paints, in the same order, read from the document state `src` carries, so a
/// dialog can check pages on a worker thread.
pub fn page_backdrops(src: &ExportSource, pages: &[usize]) -> Result<Vec<Option<pdfcraft_edit::Backdrop>>, String> {
    let doc = pdfcraft_cos::Document::open_with_password(src.bytes.clone(), src.config.password.as_deref()).map_err(|e| e.to_string())?;
    Ok(pdfcraft_edit::page_backdrops(&doc, pages))
}

/// The file name for the `index`-th (1-based) of `image_count` exported images:
/// `<stem>_Page_<n>_Image_<index>.<ext>`. Each number has leading zeros for as many digits as its
/// count has, the page's the document's `page_count` and the image's `image_count`, so the files
/// sort in order (#2208): page 7 of 120 is `Page_007`, image 7 of 500 `Image_007`.
pub fn image_file_name(stem: &str, image: &pdfcraft_create::ExtractedImage, index: usize, page_count: usize, image_count: usize) -> String {
    let pages = page_count.max(1).to_string().len();
    let images = image_count.max(1).to_string().len();
    format!("{stem}_Page_{:0pages$}_Image_{index:0images$}.{}", image.page + 1, image.extension)
}

impl Exporter {
    pub fn new(doc: &Document) -> Self {
        Self::from_source(doc.export_source())
    }

    /// An exporter that draws a page too large for the export's size limits at the largest
    /// resolution they allow, as the interactive Export does; [`Exporter::dpi_used`] says at what.
    /// A source whose `config.reject_oversize` is set refuses such pages instead.
    pub fn from_source(src: ExportSource) -> Self {
        Self {
            renderer: PageRenderer::new(src.bytes.clone(), src.config.clone()),
            shared: SharedPages::for_export(src.bytes.clone()),
            bytes: src.bytes,
            config: src.config,
            pages: src.pages,
            sizes: src.sizes,
        }
    }

    /// The resolution page `page` is actually exported at when asked for `dpi`: lower than asked
    /// when the page is too large for the export's size limits at that resolution.
    pub fn dpi_used(&self, page: usize, dpi: f64) -> f64 {
        let dpi = dpi.clamp(18.0, 1200.0);
        match self.sizes.get(page) {
            Some(&size) if self.config.transparent => f64::from(pdfcraft_render::effective_scale(size.0, size.1, (dpi / 72.0) as f32)) * 72.0,
            Some(&size) => f64::from(export_scale(size, (dpi / 72.0) as f32)) * 72.0,
            None => dpi,
        }
    }

    fn check(&self, page: usize) -> Result<(), String> {
        if page < self.pages { Ok(()) } else { Err(format!("page {} does not exist", page + 1)) }
    }

    /// Page `page` (0-based) as a PNG at `dpi`, at most the export's size limits allow (see
    /// [`Exporter::dpi_used`]); refused instead when the source asked for `reject_oversize`.
    pub fn png(&mut self, page: usize, dpi: f64) -> Result<Vec<u8>, String> {
        self.image(page, dpi, ImageFormat::Png)
    }

    /// Page `page` as an image file of `format`, which says the resolution it was drawn at.
    pub fn image(&mut self, page: usize, dpi: f64, format: ImageFormat) -> Result<Vec<u8>, String> {
        self.check(page)?;
        let used = self.dpi_used(page, dpi);
        draw(&mut self.renderer, &self.shared, page, self.sizes.get(page).copied(), dpi, &self.config)?.encode(format, used)
    }

    /// Pages `pages` as image files of `format`, handed to `sink` in order with their page
    /// number: the same files as [`Exporter::image`] for each page in turn. Encoding a page costs
    /// several times what drawing it does, so several pages are drawn and encoded at once on
    /// worker threads, each with its own renderer, while `sink` runs on the calling thread.
    /// Workers draw at most one page each ahead of `sink`, and fewer run when the pages are
    /// large, so memory stays bounded. Stops at the first page that fails or the first error `sink`
    /// returns, and returns it; every page before it has been handed to `sink`.
    pub fn images(
        &mut self,
        pages: &[usize],
        dpi: f64,
        format: ImageFormat,
        sink: impl FnMut(usize, Vec<u8>) -> Result<(), String>,
    ) -> Result<(), String> {
        let workers = self.image_workers(pages, dpi);
        self.images_on(workers, pages, dpi, format, sink)
    }

    /// [`Exporter::images`] with `workers` pages drawn at once (one: in turn, on this thread).
    pub(crate) fn images_on(
        &mut self,
        workers: usize,
        pages: &[usize],
        dpi: f64,
        format: ImageFormat,
        mut sink: impl FnMut(usize, Vec<u8>) -> Result<(), String>,
    ) -> Result<(), String> {
        if workers <= 1 {
            for &p in pages {
                let img = self.image(p, dpi, format)?;
                sink(p, img)?;
            }
            return Ok(());
        }
        let used: Vec<f64> = pages.iter().map(|p| self.dpi_used(*p, dpi)).collect();
        let count = self.pages;
        let (bytes, config, shared, sizes) = (&self.bytes, &self.config, &self.shared, &self.sizes);
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        // How many pages `sink` has taken; a worker waits while its page is `workers` past it.
        let handed_over = (Mutex::new(0usize), Condvar::new());
        let (tx, rx) = mpsc::channel::<(usize, Result<Vec<u8>, String>)>();
        let mut first = Some(&mut self.renderer);
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    let tx = tx.clone();
                    let (first, used, next, stop, handed_over) = (first.take(), &used, &next, &stop, &handed_over);
                    s.spawn(move || {
                        let mut own = None;
                        let renderer = match first {
                            Some(r) => r,
                            None => own.insert(PageRenderer::new(bytes.clone(), config.clone())),
                        };
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            let (Some(&page), Some(&used)) = (pages.get(i), used.get(i)) else { break };
                            let mut taken = handed_over.0.lock().unwrap_or_else(PoisonError::into_inner);
                            while i >= taken.saturating_add(workers) && !stop.load(Ordering::Relaxed) {
                                taken = handed_over.1.wait(taken).unwrap_or_else(PoisonError::into_inner);
                            }
                            drop(taken);
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            let img = if page < count {
                                catch_unwind(AssertUnwindSafe(|| {
                                    draw(renderer, shared, page, sizes.get(page).copied(), dpi, config)?.encode(format, used)
                                }))
                                .unwrap_or_else(|_| Err(format!("page {}: the export crashed", page + 1)))
                            } else {
                                Err(format!("page {} does not exist", page + 1))
                            };
                            if tx.send((i, img)).is_err() {
                                break;
                            }
                        }
                    })
                })
                .collect();
            drop(tx);
            // Stops the workers however this ends, a panicking `sink` included: waiting ones
            // would otherwise keep the scope from returning.
            let stopper = StopWorkers { stop: &stop, handed_over: &handed_over };
            let mut ready = BTreeMap::new();
            let mut result = Ok(());
            let mut taken = 0;
            while let Some(&page) = pages.get(taken) {
                let Some(img) = ready.remove(&taken) else {
                    match rx.recv() {
                        Ok((i, img)) => {
                            ready.insert(i, img);
                        }
                        Err(_) => {
                            result = Err(format!("page {}: the export stopped unexpectedly", page + 1));
                            break;
                        }
                    }
                    continue;
                };
                if let Err(e) = img.and_then(|img| sink(page, img)) {
                    result = Err(e);
                    break;
                }
                taken += 1;
                *handed_over.0.lock().unwrap_or_else(PoisonError::into_inner) = taken;
                handed_over.1.notify_all();
            }
            drop(stopper);
            // Joined here, so a worker that panicked outside a page is not re-raised by the scope.
            for h in handles {
                let _ = h.join();
            }
            result
        })
    }

    /// How many pages [`Exporter::images`] draws at once: one per core but one, up to
    /// [`MAX_IMAGE_WORKERS`], as many as [`IMAGE_MEMORY`] holds of the largest page, and one
    /// when there is nothing to share or no threads (wasm).
    fn image_workers(&self, pages: &[usize], dpi: f64) -> usize {
        if cfg!(target_arch = "wasm32") || pages.len() < 2 {
            return 1;
        }
        // One core is left for the interface, which keeps drawing while an export runs.
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get).saturating_sub(1).min(MAX_IMAGE_WORKERS);
        // The raster (RGBA), the RGB copy the encoders take, and room for the encoded file.
        let largest = pages
            .iter()
            .filter_map(|p| {
                let (w, h) = *self.sizes.get(*p)?;
                let k = self.dpi_used(*p, dpi) / 72.0;
                Some((f64::from(w) * k).ceil() * (f64::from(h) * k).ceil() * 8.0)
            })
            .fold(0.0, f64::max);
        // A float-to-integer cast saturates (and NaN is 0).
        let by_memory = if largest > 0.0 { (IMAGE_MEMORY / largest) as usize } else { cores };
        cores.min(by_memory).min(pages.len()).max(1)
    }

    /// The reading-order text of a page.
    pub fn text(&mut self, page: usize) -> Result<String, String> {
        self.check(page)?;
        let r = self.renderer.render(RenderRequest { page, kind: RequestKind::Text, scale: 1.0, ..Default::default() });
        match r.text {
            Some(t) => Ok(t.plain_text()),
            None => Err(format!("page {}: {}", page + 1, r.error.unwrap_or_else(|| "no text layer".into()))),
        }
    }

    /// The text of several pages, separated by form feeds (as `pdftotext` does).
    pub fn text_of(&mut self, pages: &[usize]) -> Result<String, String> {
        let mut out = String::new();
        for (k, p) in pages.iter().enumerate() {
            if k > 0 {
                out.push('\u{c}');
            }
            out.push_str(self.text(*p)?.trim_end());
            out.push('\n');
        }
        Ok(out)
    }
}

/// Premultiplied RGBA → an image file of `format`. A JPEG or TIFF says it is `dpi` dots per inch,
/// so other programs show and print it at the page's size. A PNG says nothing: its `pHYs` counts
/// pixels per metre, so 72 dpi would read back as 72.009 and a page made from it would shrink.
pub fn encode_image(width: u32, height: u32, premultiplied: &[u8], format: ImageFormat, dpi: f64) -> Result<Vec<u8>, String> {
    match format {
        ImageFormat::Png => encode_png(width, height, premultiplied),
        ImageFormat::Jpeg { quality } => encode_jpeg(width, height, premultiplied, quality, dpi),
        ImageFormat::Tiff => encode_tiff(width, height, premultiplied, dpi),
    }
}

/// Premultiplied RGBA → PNG (straight alpha). A raster with no translucent pixel (a rendered
/// page always is one: it is drawn on white) is written as RGB.
///
/// Deflate level 3 with adaptive filtering: on rendered pages it writes files the size of the
/// `png` crate's default (level 6) in a third to a fifth of the time. Measured with RGB at
/// level 3 against RGBA at the default: a 300-dpi scan drawn at 220 dpi took 805 → 167 ms
/// (4.46 → 4.47 MB), a text page at 220 dpi 70 → 40 ms (0.85 → 0.89 MB), and an annual
/// report page at 150 dpi 179 → 64 ms (1.41 → 1.38 MB).
pub fn encode_png(width: u32, height: u32, premultiplied: &[u8]) -> Result<Vec<u8>, String> {
    check_raster(width, height, premultiplied)?;
    let pixels = premultiplied.as_chunks::<4>().0;
    let opaque = pixels.iter().all(|px| px[3] == 255);
    let (layout, data) = if opaque {
        (craft_image_codecs::ChannelLayout::Rgb, pixels.iter().flat_map(|px| [px[0], px[1], px[2]]).collect::<Vec<u8>>())
    } else {
        let mut rgba = premultiplied.to_vec();
        for px in rgba.as_chunks_mut::<4>().0 {
            let a = u32::from(px[3]);
            if a != 0 && a != 255 {
                for c in &mut px[..3] {
                    *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        (craft_image_codecs::ChannelLayout::Rgba, rgba)
    };
    png_of(width, height, layout, data)
}

fn png_of(width: u32, height: u32, layout: craft_image_codecs::ChannelLayout, data: Vec<u8>) -> Result<Vec<u8>, String> {
    let img = craft_image_codecs::Image::from_u8(width, height, layout, data).map_err(|e| e.to_string())?;
    let opts = craft_image_codecs::EncodeOptions { png_compression: craft_image_codecs::PngCompression::Fast, ..Default::default() };
    craft_image_codecs::encode(&img, craft_image_codecs::Format::Png, &opts).map_err(|e| e.to_string())
}

/// Image file formats for Export ▸ Image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    /// Quality 1–100.
    Jpeg {
        quality: u8,
    },
    Tiff,
}

impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Png => "png",
            ImageFormat::Jpeg { .. } => "jpg",
            ImageFormat::Tiff => "tif",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ImageFormat::Png => "PNG",
            ImageFormat::Jpeg { .. } => "JPEG",
            ImageFormat::Tiff => "TIFF",
        }
    }
}

/// Checks that `premultiplied` is exactly `width × height` RGBA pixels, and at least one,
/// before any encoder sees it: `as_chunks` drops a partial trailing pixel, so the rest would be
/// written as a valid image, and the JPEG and TIFF encoders panic on a buffer that doesn't fit
/// the size.
fn check_raster(width: u32, height: u32, premultiplied: &[u8]) -> Result<(), String> {
    if width == 0 || height == 0 {
        return Err(format!("a {width}×{height} raster has no pixels"));
    }
    let expected = usize::try_from(width).ok().zip(usize::try_from(height).ok()).and_then(|(w, h)| w.checked_mul(h)?.checked_mul(4));
    match expected {
        Some(n) if n == premultiplied.len() => Ok(()),
        Some(n) => Err(format!("a {width}×{height} raster is {n} bytes of RGBA, got {}", premultiplied.len())),
        None => Err(format!("a {width}×{height} raster is too large")),
    }
}

/// Premultiplied RGBA composited over white → RGB.
fn over_white(premultiplied: &[u8]) -> Vec<u8> {
    premultiplied
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let k = 255 - p[3];
            [p[0].saturating_add(k), p[1].saturating_add(k), p[2].saturating_add(k)]
        })
        .collect()
}

/// Premultiplied RGBA → baseline JPEG at `dpi` (pages are opaque: transparency becomes white paper).
pub fn encode_jpeg(width: u32, height: u32, premultiplied: &[u8], quality: u8, dpi: f64) -> Result<Vec<u8>, String> {
    check_raster(width, height, premultiplied)?;
    jpeg_of(width, height, over_white(premultiplied), quality, dpi)
}

fn jpeg_of(width: u32, height: u32, rgb: Vec<u8>, quality: u8, dpi: f64) -> Result<Vec<u8>, String> {
    let mut img = craft_image_codecs::Image::from_u8(width, height, craft_image_codecs::ChannelLayout::Rgb, rgb).map_err(|e| e.to_string())?;
    let d = dpi.round() as f32;
    img.meta.dpi = Some((d, d));
    let opts = craft_image_codecs::EncodeOptions { jpeg_quality: quality.clamp(1, 100), embed_metadata: true, ..Default::default() };
    craft_image_codecs::encode(&img, craft_image_codecs::Format::Jpeg, &opts).map_err(|e| e.to_string())
}

/// Premultiplied RGBA → TIFF (RGB, LZW-compressed) at `dpi`.
pub fn encode_tiff(width: u32, height: u32, premultiplied: &[u8], dpi: f64) -> Result<Vec<u8>, String> {
    check_raster(width, height, premultiplied)?;
    tiff_of(width, height, over_white(premultiplied), dpi)
}

fn tiff_of(width: u32, height: u32, rgb: Vec<u8>, dpi: f64) -> Result<Vec<u8>, String> {
    let mut img = craft_image_codecs::Image::from_u8(width, height, craft_image_codecs::ChannelLayout::Rgb, rgb).map_err(|e| e.to_string())?;
    let d = dpi as f32;
    img.meta.dpi = Some((d, d));
    let opts =
        craft_image_codecs::EncodeOptions { tiff_compression: craft_image_codecs::TiffCompression::Lzw, embed_metadata: true, ..Default::default() };
    craft_image_codecs::encode(&img, craft_image_codecs::Format::Tiff, &opts).map_err(|e| e.to_string())
}

#[cfg(test)]
mod image_name_tests {
    use super::image_file_name;

    fn image(page: usize) -> pdfcraft_create::ExtractedImage {
        pdfcraft_create::ExtractedImage {
            page,
            object: pdfcraft_cos::ObjRef { num: 1, generation: 0 },
            width: 1,
            height: 1,
            extension: "png",
            data: Vec::new(),
        }
    }

    #[test]
    fn page_number_is_padded_to_the_page_count() {
        assert_eq!(image_file_name("doc", &image(0), 1, 1, 1), "doc_Page_1_Image_1.png");
        assert_eq!(image_file_name("doc", &image(0), 1, 9, 1), "doc_Page_1_Image_1.png");
        assert_eq!(image_file_name("doc", &image(6), 2, 20, 9), "doc_Page_07_Image_2.png");
        assert_eq!(image_file_name("doc", &image(6), 3, 120, 9), "doc_Page_007_Image_3.png");
        assert_eq!(image_file_name("doc", &image(119), 4, 120, 9), "doc_Page_120_Image_4.png");
        assert_eq!(image_file_name("doc", &image(0), 1, 0, 1), "doc_Page_1_Image_1.png");
    }

    /// #2208: the image number has leading zeros for as many digits as the number of images
    /// exported, so the files sort in order whatever their count.
    #[test]
    fn image_number_is_padded_to_the_image_count() {
        assert_eq!(image_file_name("doc", &image(0), 7, 1, 20), "doc_Page_1_Image_07.png");
        assert_eq!(image_file_name("doc", &image(0), 7, 1, 500), "doc_Page_1_Image_007.png");
        assert_eq!(image_file_name("doc", &image(0), 500, 1, 500), "doc_Page_1_Image_500.png");
        assert_eq!(image_file_name("doc", &image(0), 7, 1, 12_000), "doc_Page_1_Image_00007.png", "past 9999 too");
        // Widths are at least, so a count that is off never cuts a number short.
        assert_eq!(image_file_name("doc", &image(0), 12, 1, 0), "doc_Page_1_Image_12.png");
    }
}

#[cfg(test)]
mod raster_tests {
    use super::{ImageFormat, encode_image, encode_png};

    const FORMATS: [ImageFormat; 3] = [ImageFormat::Png, ImageFormat::Jpeg { quality: 90 }, ImageFormat::Tiff];

    /// The colour type and pixels of a PNG.
    fn decode(png: &[u8]) -> (craft_image_codecs::ChannelLayout, Vec<u8>) {
        let img = craft_image_codecs::decode_as_with(craft_image_codecs::Format::Png, png, &craft_image_codecs::DecodeOptions::default()).unwrap();
        (img.layout(), img.as_u8().unwrap().to_vec())
    }

    /// A rendered page has no translucent pixel: it is written as RGB, each pixel exactly as
    /// rendered (the alpha channel would only make the file bigger and slower to write).
    #[test]
    fn opaque_rasters_are_written_as_rgb_with_their_exact_pixels() {
        let rgba = [[255, 255, 255, 255], [0, 0, 0, 255], [200, 30, 90, 255], [1, 2, 3, 255], [17, 250, 128, 255], [90, 90, 90, 255]];
        let (color, pixels) = decode(&encode_png(3, 2, rgba.as_flattened()).unwrap());
        assert_eq!(color, craft_image_codecs::ChannelLayout::Rgb);
        assert_eq!(pixels, rgba.iter().flat_map(|p| [p[0], p[1], p[2]]).collect::<Vec<_>>());
    }

    /// A raster with translucent pixels keeps its alpha, with the colours un-premultiplied.
    #[test]
    fn translucent_rasters_keep_straight_alpha() {
        let rgba = [[64, 0, 32, 128], [0, 0, 0, 0], [10, 20, 30, 255]];
        let (color, pixels) = decode(&encode_png(3, 1, rgba.as_flattened()).unwrap());
        assert_eq!(color, craft_image_codecs::ChannelLayout::Rgba);
        assert_eq!(pixels, [128, 0, 64, 128, 0, 0, 0, 0, 10, 20, 30, 255]);
    }

    /// A buffer that is not exactly `width × height` RGBA pixels is an error in every format,
    /// opaque or not. A partial trailing pixel used to be dropped and the rest written as a
    /// valid image, and a buffer too short for its size panicked in the JPEG and TIFF encoders.
    #[test]
    fn rasters_of_the_wrong_length_are_rejected() {
        let cases: [(&str, u32, u32, &[u8]); 7] = [
            ("opaque, a partial pixel after", 1, 1, &[10, 20, 30, 255, 0]),
            ("opaque, three bytes after", 1, 1, &[10, 20, 30, 255, 0, 0, 0]),
            ("translucent, a partial pixel after", 1, 1, &[10, 20, 30, 128, 0]),
            ("opaque, a pixel short", 2, 1, &[10, 20, 30, 255]),
            ("translucent, a pixel too many", 1, 1, &[10, 20, 30, 128, 1, 2, 3, 4]),
            ("empty", 1, 1, &[]),
            ("a size whose byte count overflows", u32::MAX, u32::MAX, &[10, 20, 30, 255]),
        ];
        for format in FORMATS {
            for (what, width, height, data) in cases {
                assert!(encode_image(width, height, data, format, 72.0).is_err(), "{}, {what}", format.label());
            }
        }
    }

    /// A raster of no pixels is the right length (no bytes), and refused before any encoder sees
    /// it, in every format.
    #[test]
    fn rasters_of_no_pixels_are_an_error() {
        for format in FORMATS {
            for (width, height) in [(0, 0), (0, 3), (3, 0)] {
                let refused = encode_image(width, height, &[], format, 72.0).err();
                assert_eq!(refused, Some(format!("a {width}×{height} raster has no pixels")), "{}", format.label());
            }
        }
    }
}
