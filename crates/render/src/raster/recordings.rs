//! Pages read once and drawn from a recording at every zoom and for every tile.
//!
//! Reading a heavy drawing's content takes most of the time of drawing it, and is the same work for
//! each tile and zoom level. Everything that draws a document shares what the first of its workers reads
//! ([`craft_pdf::raster::record_layer`]), and an edit's new pool takes over the content of pages the edit
//! left as they were ([`RenderPool::renewed`](super::RenderPool::renewed)); a page that can't be recorded is drawn from its content, as
//! before.

use super::{Arc, AtomicBool, InterpreterSettings, Mutex, PageThreads, RenderCache, RenderConfig, lock, shared_raster};
use crate::text::PageText;
use craft_pdf::interpret::{ExtendedWarning, InterpreterWarning, page_content_key};
use craft_pdf::syntax::object::dict::keys::{CONTENTS, FILTER, HEIGHT, LENGTH, RESOURCES, SUBTYPE, WIDTH, XOBJECT};
use craft_pdf::syntax::object::{Array, Dict, Name, Stream};
use craft_pdf::syntax::page::Page;
use std::sync::Condvar;

/// Stored content below this is read quickly enough each time (about 10 ms), and stays unrecorded.
const HEAVY: usize = 256 << 10;
/// The most memory one recording may take, and those of a pool together.
const MAX_RECORDING: usize = 256 << 20;
const MAX_RECORDINGS: usize = 512 << 20;

/// What is read or drawn in less is not kept on disk.
pub(super) const WORTH_KEEPING: std::time::Duration = std::time::Duration::from_millis(200);

/// A page's recording, with what reading it warned about: each render from it warns again.
pub(super) struct Recorded {
    pub(super) recording: shared_raster::PageRecording,
    /// What the page's content is known by in the document's next version, and its warnings alone.
    content: Option<(ContentKey, Warnings)>,
    warnings: Warnings,
}

/// Each kind of warning once: a page can give one for every object.
#[derive(Clone, Default)]
pub(super) struct Warnings {
    plain: Vec<InterpreterWarning>,
    extended: Vec<ExtendedWarning>,
}

/// A page's own content, and the settings that decide how it reads.
#[derive(Clone, PartialEq)]
pub(super) struct ContentKey {
    page: u128,
    layers: Arc<Vec<(i32, i32, bool)>>,
    system_fonts: bool,
    for_print: bool,
    jbig2_work: Option<u64>,
}

impl ContentKey {
    fn of(page: &Page<'_>, config: &RenderConfig) -> Option<Self> {
        Some(Self {
            page: page_content_key(page)?,
            layers: config.layers.clone(),
            system_fonts: config.system_fonts,
            for_print: config.for_print,
            jbig2_work: config.jbig2_work,
        })
    }

    pub(super) fn page(&self) -> u128 {
        self.page
    }

    /// Give `write` what tells this from other readings of the same page.
    pub(super) fn settings(&self, write: &mut dyn FnMut(&[u8])) {
        let Self { page: _, layers, system_fonts, for_print, jbig2_work } = self;
        for (number, generation, on) in layers.iter() {
            write(&number.to_le_bytes());
            write(&generation.to_le_bytes());
            write(&[u8::from(*on)]);
        }
        write(&[u8::from(*system_fonts), u8::from(*for_print), u8::from(jbig2_work.is_some())]);
        write(&jbig2_work.unwrap_or(0).to_le_bytes());
    }
}

/// The content of a page of the document as it was before an edit.
#[derive(Clone)]
pub(super) struct EarlierContent {
    key: ContentKey,
    content: Arc<shared_raster::Layer>,
    warnings: Warnings,
}

enum Entry {
    /// A worker is reading the page. The others wait: reading it too would take as long.
    Reading,
    Ready(Arc<Recorded>),
    /// The page paints something a recording can't keep.
    Unrecorded,
    /// The page takes no time to read.
    Light,
}

/// A page by its index, and the settings it is drawn with: views of a document can differ in them.
type PageOf = (usize, RenderConfig);

/// `config` without what a recording is drawn with rather than read with.
fn read_with(config: &RenderConfig) -> RenderConfig {
    RenderConfig { reading_colors: Default::default(), transparent: false, reject_oversize: false, print_layers: None, ..config.clone() }
}

/// A picture of a page's own content: of what, and how it was drawn.
#[derive(Clone, PartialEq)]
pub(super) struct PictureOf {
    content: ContentKey,
    /// Scale, offset and size.
    place: [u32; 6],
    background: [u8; 4],
    colors: Option<shared_raster::ColorReplacement>,
    preview: bool,
}

impl PictureOf {
    pub(super) fn page(&self) -> u128 {
        self.content.page
    }

    /// Give `write` what tells this from other pictures of the same page.
    pub(super) fn settings(&self, write: &mut dyn FnMut(&[u8])) {
        let Self { content, place, background, colors, preview } = self;
        content.settings(write);
        place.iter().for_each(|n| write(&n.to_le_bytes()));
        write(background);
        write(&[u8::from(*preview)]);
        write(format!("{colors:?}").as_bytes());
    }
}

/// The most memory the pictures of content may take. They are small for their size, as most of a
/// drawing is empty: this holds several screens.
const MAX_PICTURES: usize = 24 << 20;

/// What was drawn of heavy pages without their annotations, most recently used last. When a comment
/// is moved, the page is drawn from these and only its annotations are drawn again (#9534).
#[derive(Default)]
pub(super) struct Pictures(Mutex<Vec<(PictureOf, Arc<shared_raster::ContentPicture>)>>);

impl Pictures {
    /// The picture `of`; one of a whole page can also be `on_disk`.
    pub(super) fn get(&self, of: &PictureOf, on_disk: bool) -> Option<Arc<shared_raster::ContentPicture>> {
        self.in_memory(of).or_else(|| {
            let picture = Arc::new(on_disk.then(|| super::kept::picture(of)).flatten()?);
            self.add(of.clone(), picture.clone());
            Some(picture)
        })
    }

    fn in_memory(&self, of: &PictureOf) -> Option<Arc<shared_raster::ContentPicture>> {
        let mut kept = lock(&self.0);
        let at = kept.iter().position(|(p, _)| p == of)?;
        let entry = kept.remove(at);
        let picture = entry.1.clone();
        kept.push(entry);
        Some(picture)
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        lock(&self.0).len()
    }

    /// Keep the picture `pixels`, and return it. `None` when it can't be a picture of that size.
    pub(super) fn keep(&self, of: PictureOf, size: [u32; 2], pixels: &[u8]) -> Option<Arc<shared_raster::ContentPicture>> {
        let picture = Arc::new(shared_raster::ContentPicture::new(size, pixels)?);
        self.add(of, picture.clone());
        Some(picture)
    }

    fn add(&self, of: PictureOf, picture: Arc<shared_raster::ContentPicture>) {
        let mut kept = lock(&self.0);
        kept.retain(|(p, _)| *p != of);
        kept.push((of, picture));
        let mut total: usize = kept.iter().map(|(_, p)| p.bytes()).sum();
        while total > MAX_PICTURES && !kept.is_empty() {
            total = total.saturating_sub(kept.remove(0).1.bytes());
        }
    }
}

/// The recordings of a document's pages, most recently used last.
pub(super) struct Recordings {
    pages: Mutex<Vec<(PageOf, Entry)>>,
    changed: Condvar,
    /// What the pool before this one had read, for the pages an edit left as they were.
    earlier: Mutex<Vec<EarlierContent>>,
    pub(super) pictures: Option<Pictures>,
    /// The text of heavy pages' own content.
    texts: Mutex<Vec<(ContentKey, Arc<PageText>)>>,
    /// Whether what is read is kept on disk too: only of a document as it was opened, or every edit
    /// would leave its own version there.
    pub(super) as_opened: bool,
    /// Pages first shown by a picture from an earlier time.
    seen_before: Mutex<std::collections::HashSet<usize>>,
    /// Test hook: pages read, also in part.
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
}

/// Replaces the page's `Reading` entry when the read ends, also when it panics: the workers
/// waiting for it must go on.
struct Reading<'r> {
    recordings: &'r Recordings,
    page: PageOf,
    outcome: Option<Entry>,
}

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        let mut pages = lock(&self.recordings.pages);
        pages.retain(|(page, _)| *page != self.page);
        // Without an outcome (cancelled, or a panic) the next render of the page reads it again.
        pages.extend(self.outcome.take().map(|entry| (self.page.clone(), entry)));
        drop_oldest(&mut pages, &mut lock(&self.recordings.earlier), MAX_RECORDINGS);
        self.recordings.changed.notify_all();
    }
}

/// Drop what earlier pools read, then the least recently used recordings, until the rest take `max`
/// bytes; the last one stays.
fn drop_oldest(pages: &mut Vec<(PageOf, Entry)>, earlier: &mut Vec<EarlierContent>, max: usize) {
    let bytes = |entry: &Entry| if let Entry::Ready(r) = entry { r.recording.bytes() } else { 0 };
    let mut total: usize = pages.iter().map(|(_, entry)| bytes(entry)).chain(earlier.iter().map(|e| e.content.bytes())).sum();
    while total > max && !earlier.is_empty() {
        total = total.saturating_sub(earlier.remove(0).content.bytes());
    }
    while total > max {
        let mut ready = pages.iter().enumerate().filter(|(_, (_, entry))| matches!(entry, Entry::Ready(_)));
        let (Some((oldest, (_, entry))), Some(_)) = (ready.next(), ready.next()) else { break };
        total = total.saturating_sub(bytes(entry));
        pages.remove(oldest);
    }
}

impl Default for Recordings {
    fn default() -> Self {
        Self { pictures: Some(Pictures::default()), as_opened: true, ..Self::without_pictures() }
    }
}

impl Recordings {
    /// Recordings for drawing each part of a page only once.
    pub(super) fn without_pictures() -> Self {
        Self {
            pages: Mutex::default(),
            changed: Condvar::new(),
            earlier: Mutex::default(),
            pictures: None,
            texts: Mutex::default(),
            as_opened: false,
            seen_before: Mutex::default(),
            #[cfg(test)]
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// The recordings of a pool that draws the document's next version.
    pub(super) fn after(earlier: &Self) -> Self {
        let mut contents = lock(&earlier.earlier).clone();
        for (_, entry) in &*lock(&earlier.pages) {
            if let Entry::Ready(recorded) = entry
                && let Some((key, warnings)) = &recorded.content
                && !contents.iter().any(|c| c.key == *key)
            {
                contents.push(EarlierContent { key: key.clone(), content: recorded.recording.content().clone(), warnings: warnings.clone() });
            }
        }
        let pictures = earlier.pictures.as_ref().map(|p| Pictures(Mutex::new(lock(&p.0).clone())));
        let texts = Mutex::new(lock(&earlier.texts).clone());
        Self { earlier: Mutex::new(contents), pictures, texts, ..Self::without_pictures() }
    }

    /// Whether the page `index` was heavy enough to be recorded, or was seen before.
    pub(super) fn has(&self, index: usize) -> bool {
        lock(&self.seen_before).contains(&index)
            || lock(&self.pages).iter().any(|((page, _), entry)| *page == index && matches!(entry, Entry::Ready(_)))
    }

    /// Whether a part of the page `index` is drawn in little more time than its share of the page.
    pub(super) fn quick_in_parts(&self, index: usize) -> bool {
        lock(&self.pages).iter().any(|((page, _), entry)| *page == index && matches!(entry, Entry::Ready(_) | Entry::Light))
    }

    /// A picture of `page` kept from an earlier time the document was open, with only its annotations to
    /// draw over it, for when the page is still to be read. `None` when it is read or there is none.
    pub(super) fn kept_before<'a>(
        &self,
        index: usize,
        page: &'a Page<'a>,
        cache: &RenderCache<'a>,
        (config, settings): (&RenderConfig, &InterpreterSettings),
        options: &shared_raster::Options,
        abandoned: &Arc<AtomicBool>,
    ) -> Option<(Recorded, Arc<shared_raster::ContentPicture>)> {
        let this = (index, read_with(config));
        let read = lock(&self.pages).iter().any(|(p, entry)| *p == this && !matches!(entry, Entry::Reading));
        if read || !self.as_opened || !super::kept::any() || page.xref().is_encrypted() || !worth_recording(page) {
            return None;
        }
        // The warnings of its content come with the page's reading, which follows.
        let content = Some((ContentKey::of(page, config)?, Warnings::default()));
        let nothing = || Recorded {
            recording: shared_raster::PageRecording::new(Arc::default(), Arc::default()),
            content: content.clone(),
            warnings: Warnings::default(),
        };
        let picture = self.pictures.as_ref()?.get(&nothing().picture_of(options, false)?, true)?;
        let (annotations, warnings) = read_layer(page, cache, settings, abandoned, false, MAX_RECORDING).ok()?.ok()?;
        lock(&self.seen_before).insert(index);
        Some((Recorded { recording: shared_raster::PageRecording::new(Arc::default(), annotations), warnings, ..nothing() }, picture))
    }

    /// Whether the page `index` has been read, or is being, with the settings of `config`.
    pub(super) fn known(&self, index: usize, config: &RenderConfig) -> bool {
        let this = (index, read_with(config));
        lock(&self.pages).iter().any(|(p, _)| *p == this)
    }

    #[cfg(test)]
    pub(super) fn reads(&self) -> usize {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The recording of `page` (its index `index`), read now if no render has yet. `None` when the
    /// page is to be drawn from its content. A read goes on after the request that started it is
    /// cancelled (a zoom replaces every request) and stops at `abandoned`; waiting for another
    /// worker's read ends once `stop` says so.
    pub(super) fn get<'a>(
        &self,
        index: usize,
        page: &'a Page<'a>,
        cache: &RenderCache<'a>,
        (config, settings): (&RenderConfig, &InterpreterSettings),
        abandoned: &Arc<AtomicBool>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Arc<Recorded>>, shared_raster::Error> {
        let this = (index, read_with(config));
        let mut pages = lock(&self.pages);
        loop {
            match pages.iter().position(|(p, _)| *p == this) {
                None => break,
                Some(at) => match &pages[at].1 {
                    Entry::Unrecorded | Entry::Light => return Ok(None),
                    Entry::Ready(recorded) => {
                        let recorded = recorded.clone();
                        let entry = pages.remove(at);
                        pages.push(entry);
                        return Ok(Some(recorded));
                    }
                    Entry::Reading => {
                        if stop() {
                            return Err(shared_raster::Error::Cancelled);
                        }
                        // The worker that reads can't signal a request cancelled meanwhile.
                        let wait = std::time::Duration::from_millis(20);
                        pages = self.changed.wait_timeout(pages, wait).unwrap_or_else(std::sync::PoisonError::into_inner).0;
                    }
                },
            }
        }
        pages.push((this.clone(), Entry::Reading));
        drop(pages);
        let mut reading = Reading { recordings: self, page: this, outcome: None };
        if !worth_recording(page) {
            reading.outcome = Some(if weigh(page).is_some() { Entry::Light } else { Entry::Unrecorded });
            return Ok(None);
        }
        // The content is read again for a page with too much to follow, whatever an edit changed.
        let key = ContentKey::of(page, config);
        let earlier = key.as_ref().and_then(|key| lock(&self.earlier).iter().find(|e| e.key == *key).cloned());
        let read = |content, max| read_layer(page, cache, settings, abandoned, content, max);
        let content = match earlier {
            Some(earlier) => Ok((earlier.content, earlier.warnings)),
            None => {
                // A password is there to keep the document from whoever finds a file.
                let key = key.as_ref().filter(|_| self.as_opened && !page.xref().is_encrypted());
                let kept = key.and_then(super::kept::drawing).filter(|(layer, _)| layer.bytes() <= MAX_RECORDING);
                if let Some((layer, warnings)) = kept {
                    Ok((Arc::new(layer), warnings))
                } else {
                    #[cfg(test)]
                    self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let started = std::time::Instant::now();
                    let content = read(true, MAX_RECORDING)?;
                    if let (Some(key), Ok((layer, warnings))) = (key, &content)
                        && started.elapsed() >= WORTH_KEEPING
                    {
                        super::kept::keep_drawing(key, layer, warnings);
                    }
                    content
                }
            }
        };
        let read = match content {
            Ok((content, of_content)) => read(false, MAX_RECORDING.saturating_sub(content.bytes()))?.map(|(annotations, warnings)| Recorded {
                recording: shared_raster::PageRecording::new(content, annotations),
                warnings: of_content.and(warnings),
                content: key.map(|key| (key, of_content)),
            }),
            Err(reason) => Err(reason),
        };
        match read {
            Ok(recorded) => {
                if let Some((key, _)) = &recorded.content {
                    lock(&self.earlier).retain(|e| e.key != *key);
                }
                let recorded = Arc::new(recorded);
                reading.outcome = Some(Entry::Ready(recorded.clone()));
                Ok(Some(recorded))
            }
            Err(shared_raster::NotRecorded::Cancelled) => Err(shared_raster::Error::Cancelled),
            Err(reason) => {
                log::debug!("page {} is drawn from its content: {reason:?}", index.saturating_add(1));
                reading.outcome = Some(Entry::Unrecorded);
                Ok(None)
            }
        }
    }
}

/// Texts kept of pages before an edit: those a window shows at once.
const MAX_TEXTS: usize = 8;

impl super::SharedRecordings<'_> {
    /// The text of the page `index`, if it was read before an edit that left the page's own content
    /// as it was, and the annotations have none.
    pub(super) fn text<'a>(
        &self,
        index: usize,
        page: &'a Page<'a>,
        cache: &RenderCache<'a>,
        config: &RenderConfig,
        settings: &InterpreterSettings,
    ) -> Option<Arc<PageText>> {
        // Most pages are light or new; reading one for its recording first would only take longer.
        if lock(&self.recordings.texts).is_empty() {
            return None;
        }
        let recorded = self.recordings.get(index, page, cache, (config, settings), self.abandoned, self.stop).ok()??;
        let (key, _) = recorded.content.as_ref().filter(|_| !recorded.recording.annotations_have_text())?;
        let text = lock(&self.recordings.texts).iter().find(|(k, _)| k == key).map(|(_, text)| text.clone())?;
        recorded.warn(settings);
        Some(text)
    }

    /// Keep the text of a heavy page whose annotations have none.
    pub(super) fn keep_text(&self, page: &Page<'_>, config: &RenderConfig, text: &Arc<PageText>) {
        if !worth_recording(page) {
            return;
        }
        if let Some(key) = ContentKey::of(page, config) {
            let mut texts = lock(&self.recordings.texts);
            texts.retain(|(k, _)| *k != key);
            texts.push((key, text.clone()));
            if texts.len() > MAX_TEXTS {
                texts.remove(0);
            }
        }
    }
}

type ReadLayer = Result<(Arc<shared_raster::Layer>, Warnings), shared_raster::NotRecorded>;

/// Read the page's own content, or its annotations.
fn read_layer<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    abandoned: &Arc<AtomicBool>,
    content: bool,
    max_bytes: usize,
) -> Result<ReadLayer, shared_raster::Error> {
    let warnings = Arc::new(Mutex::new(Warnings::default()));
    let (plain, extended) = (warnings.clone(), warnings.clone());
    let settings = InterpreterSettings {
        cancelled: Some(abandoned.clone()),
        // Kept for the finished page too, whichever render reads it.
        preview: false,
        warning_sink: Arc::new(move |warning| lock(&plain).add(warning)),
        extended_warning_sink: Arc::new(move |warning| lock(&extended).add_extended(warning)),
        ..settings.clone()
    };
    // Large forms are read side by side.
    let parts = if content { weigh(page).map_or(0, |weight| weight.parts()) } else { 0 };
    let threads = (parts > 1).then(|| PageThreads::take(PageThreads::FROM_RECORDING)).filter(|t| t.0 > 0);
    let layer = match &threads {
        Some(threads) => shared_raster::record_layer_on(page, &settings, max_bytes, parts.min(usize::from(threads.0) + 1))?,
        None => shared_raster::record_layer(page, cache, &settings, content, max_bytes)?,
    };
    Ok(layer.map(|layer| (Arc::new(layer), std::mem::take(&mut *lock(&warnings)))))
}

const PLAIN: [InterpreterWarning; 3] =
    [InterpreterWarning::UnsupportedFont, InterpreterWarning::ImageDecodeFailure, InterpreterWarning::ContentTruncated];
const EXTENDED: [ExtendedWarning; 3] = [ExtendedWarning::ColorFallback, ExtendedWarning::MalformedIndexedImage, ExtendedWarning::Type3WidthsMissing];

impl Warnings {
    pub(super) const BYTES: usize = 2;

    /// A bit for each kind.
    pub(super) fn to_bytes(&self) -> [u8; Self::BYTES] {
        let bits = |on: &mut dyn Iterator<Item = bool>| on.enumerate().fold(0, |bits, (i, on)| bits | u8::from(on) << i);
        let has = |warning: &InterpreterWarning| self.plain.iter().any(|w| std::mem::discriminant(w) == std::mem::discriminant(warning));
        [bits(&mut PLAIN.iter().map(has)), bits(&mut EXTENDED.iter().map(|w| self.extended.contains(w)))]
    }

    pub(super) fn from_bytes([plain, extended]: [u8; Self::BYTES]) -> Self {
        Self {
            plain: PLAIN.iter().enumerate().filter(|(i, _)| plain >> i & 1 != 0).map(|(_, w)| *w).collect(),
            extended: EXTENDED.iter().enumerate().filter(|(i, _)| extended >> i & 1 != 0).map(|(_, w)| *w).collect(),
        }
    }

    fn add(&mut self, warning: InterpreterWarning) {
        if !self.plain.iter().any(|w| std::mem::discriminant(w) == std::mem::discriminant(&warning)) {
            self.plain.push(warning);
        }
    }

    fn add_extended(&mut self, warning: ExtendedWarning) {
        if !self.extended.contains(&warning) {
            self.extended.push(warning);
        }
    }

    fn and(&self, other: Self) -> Self {
        let mut all = self.clone();
        other.plain.into_iter().for_each(|w| all.add(w));
        other.extended.into_iter().for_each(|w| all.add_extended(w));
        all
    }
}

impl Recorded {
    /// What a picture of the page's content drawn with `options` is kept as. `None` for content that
    /// can't be told apart in the document's next version.
    pub(super) fn picture_of(&self, options: &shared_raster::Options, preview: bool) -> Option<PictureOf> {
        let (content, _) = self.content.as_ref()?;
        let ([sx, sy], [x, y], [w, h]) = (options.scale, options.offset, options.size?);
        let place = [sx.to_bits(), sy.to_bits(), x.to_bits(), y.to_bits(), w, h];
        Some(PictureOf { content: content.clone(), place, background: options.background, colors: options.color_replacement, preview })
    }

    /// Tell the sinks of `settings` what reading the page warned about.
    pub(super) fn warn(&self, settings: &InterpreterSettings) {
        for warning in &self.warnings.plain {
            (settings.warning_sink)(*warning);
        }
        for warning in &self.warnings.extended {
            (settings.extended_warning_sink)(*warning);
        }
    }
}

/// Whether the page's content, with the forms it can draw, is long to read, and names no JPEG 2000
/// image or pictures too large to keep: a recording can't have them, and finding that out by reading
/// the page would double the first render's time.
fn worth_recording(page: &Page<'_>) -> bool {
    weigh(page).is_some_and(|weight| weight.total >= HEAVY)
}

/// The stored bytes of a page's content with the forms it can draw.
struct Weight {
    total: usize,
    /// Of forms large enough to be read each on its own, and how many there are.
    in_parts: usize,
    count: usize,
}

impl Weight {
    /// A form stored in fewer bytes is read with what is around it.
    const PART: usize = 128 << 10;

    /// How many parts of the page can be read side by side: none when much of it is outside them, as every
    /// reading reads that.
    fn parts(&self) -> usize {
        if self.in_parts / 4 >= self.total - self.in_parts { self.count } else { 0 }
    }
}

/// The weight of `page`; `None` for one that names what a recording can't have.
fn weigh(page: &Page<'_>) -> Option<Weight> {
    let dict = page.raw();
    let contents = match dict.get::<Stream<'_>>(CONTENTS) {
        Some(stream) => stored(&stream),
        None => dict.get::<Array<'_>>(CONTENTS).map_or(0, |parts| parts.iter::<Stream<'_>>().map(|s| stored(&s)).fold(0, usize::saturating_add)),
    };
    let mut seen = Vec::new();
    let mut next: Vec<Dict<'_>> = dict.get::<Dict<'_>>(RESOURCES).and_then(|r| r.get::<Dict<'_>>(XOBJECT)).into_iter().collect();
    let mut weight = Weight { total: contents, in_parts: 0, count: 0 };
    // Samples of the images; each takes up to three bytes, and half the recording is for the paths.
    let mut pictures = 0u64;
    // Enough to know a drawing by; a page with more objects than this isn't searched to its end.
    while let Some(objects) = next.pop()
        && seen.len() < 4096
    {
        for name in objects.keys() {
            let id = objects.get_ref(name.as_ref());
            if id.is_some() && seen.contains(&id) {
                continue;
            }
            seen.push(id);
            let Some(object) = objects.get::<Stream<'_>>(name.as_ref()) else { continue };
            if object.dict().get::<Name<'_>>(SUBTYPE).is_some_and(|s| s.as_ref() == b"Image") {
                let side = |key| object.dict().get::<u32>(key).map_or(0, u64::from);
                pictures = pictures.saturating_add(side(WIDTH).saturating_mul(side(HEIGHT)));
                if is_jpeg2000(&object) || pictures > MAX_RECORDING as u64 / 6 {
                    return None;
                }
                // Its samples are decoded once either way.
                continue;
            }
            let bytes = stored(&object);
            weight.total = weight.total.saturating_add(bytes);
            if bytes >= Weight::PART {
                weight.in_parts = weight.in_parts.saturating_add(bytes);
                weight.count += 1;
            }
            next.extend(object.dict().get::<Dict<'_>>(RESOURCES).and_then(|r| r.get::<Dict<'_>>(XOBJECT)));
        }
    }
    Some(weight)
}

fn is_jpeg2000(image: &Stream<'_>) -> bool {
    let dict = image.dict();
    let jpx = |name: Name<'_>| name.as_ref() == b"JPXDecode";
    dict.get::<Name<'_>>(FILTER).is_some_and(jpx) || dict.get::<Array<'_>>(FILTER).is_some_and(|all| all.iter::<Name<'_>>().any(jpx))
}

/// The bytes a stream takes in the file.
fn stored(stream: &Stream<'_>) -> usize {
    stream.dict().get::<i64>(LENGTH).and_then(|n| usize::try_from(n).ok()).unwrap_or(0)
}
