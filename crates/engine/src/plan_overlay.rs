//! Overlay drawings: a page of one plan laid over a page of another in a new PDF, each in a colour
//! of its own and on a layer of its own, whatever the scales they are drawn at.
//!
//! The lines stay lines. Where the plans agree, the colours multiply to a dark one (red and teal to
//! black), so what stands out is what only one of them has.
//!
//! Points here are *sheet points*: a page as it shows, upright, from its bottom-left corner, y up, in
//! its own units (before `/UserUnit`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pdfcraft_cos::{Dict, Document as Cos, ObjRef, Object, PdfString, Stream};
use pdfcraft_edit::{ColourTarget, ConvertColours};

use crate::{DocId, EditError, Session};

/// A point on a sheet.
pub type SheetPoint = [f64; 2];

/// Moves, turns and scales a sheet, the same in both directions: `[a, b, c, d, e, f]` takes
/// (x, y) to (ax + cy + e, bx + dy + f), as a PDF matrix.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Alignment(pub [f64; 6]);

impl Default for Alignment {
    /// Corner on corner, at the same size.
    fn default() -> Self {
        Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0])
    }
}

impl Alignment {
    /// What takes `from[0]` to `to[0]` and `from[1]` to `to[1]`. `None` when either pair is one
    /// point, as that says nothing of the scale.
    pub fn from_points(from: [SheetPoint; 2], to: [SheetPoint; 2]) -> Option<Self> {
        let along = |p: [SheetPoint; 2]| [p[1][0] - p[0][0], p[1][1] - p[0][1]];
        let (u, v) = (along(from), along(to));
        let length = u[0] * u[0] + u[1] * u[1];
        if length < 1e-6 || v[0] * v[0] + v[1] * v[1] < 1e-6 {
            return None;
        }
        // v / u, as complex numbers.
        let (a, b) = ((u[0] * v[0] + u[1] * v[1]) / length, (u[0] * v[1] - u[1] * v[0]) / length);
        let ([x, y], [tx, ty]) = (from[0], to[0]);
        let found = Self([a, b, -b, a, tx - (a * x - b * y), ty - (b * x + a * y)]);
        found.0.iter().all(|v| v.is_finite()).then_some(found)
    }

    /// Scaled by `scale` with the top-left corners of the sheets, `from` and `to` points high, together.
    fn corner(scale: f64, from: f64, to: f64) -> Self {
        Self([scale, 0.0, 0.0, scale, 0.0, to - from * scale])
    }

    pub fn apply(&self, [x, y]: SheetPoint) -> SheetPoint {
        let [a, b, c, d, e, f] = self.0;
        [a * x + c * y + e, b * x + d * y + f]
    }

    /// How many times larger the sheet is drawn.
    pub fn scale(&self) -> f64 {
        self.0[0].hypot(self.0[1])
    }

    /// Degrees counterclockwise, from -180 to 180.
    pub fn turn(&self) -> f64 {
        self.0[1].atan2(self.0[0]).to_degrees()
    }

    /// Straightened when it is `within` degrees of a quarter turn, about `about`.
    fn straightened(self, about: SheetPoint, within: f64) -> Self {
        let quarter = (self.turn() / 90.0).round();
        if quarter == self.turn() / 90.0 || (self.turn() - quarter * 90.0).abs() > within {
            return self;
        }
        let k = self.scale();
        let (b, a) = [(0.0, k), (k, 0.0), (0.0, -k), (-k, 0.0)][(quarter as i64).rem_euclid(4) as usize];
        let [tx, ty] = self.apply(about);
        Self([a, b, -b, a, tx - (a * about[0] - b * about[1]), ty - (b * about[0] + a * about[1])])
    }
}

/// A turn this small, in degrees, comes from picking points and not from the plans, and would slant
/// every line.
const PICKED_TURN: f64 = 0.05;

/// How the second plan is laid on the first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Align {
    /// Top-left corners together, at the size each sheet prints at.
    Corners,
    /// Two points of the plan over the two of the base they stand for, such as where grid lines
    /// cross. In each page's user space, as clicks and measurements give them.
    Points { base: [SheetPoint; 2], over: [SheetPoint; 2] },
    /// By what both plans write: the letters and numbers of their grids, at any scale and turn, or
    /// for plans without a grid the words they share.
    Labels,
}

/// Where a plan comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanFile {
    /// An open document, as it is now, edits included.
    Open(DocId),
    /// A file that is not open. It is read by the job.
    #[cfg(not(target_arch = "wasm32"))]
    Path(std::path::PathBuf),
    /// A file's name and content, where there are no paths.
    Bytes(String, Arc<Vec<u8>>),
}

/// One of the plans.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub file: PlanFile,
    /// 0-based.
    pub page: usize,
    /// The colour the whole plan is drawn in (sRGB, 0 to 1), or its own colours.
    pub colour: Option<[f64; 3]>,
}

/// What to overlay on what.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanOverlayRequest {
    /// The plan that stays as it is: the overlay is as large as its sheet.
    pub base: Plan,
    /// The plans laid on it, and how: one, or all the parts it was divided into.
    pub over: Vec<(Plan, Align)>,
    /// Leave out what is around the plans laid on it, where their grids tell: title blocks, notes
    /// and grid bubbles, which would cover the plans beside them.
    pub crop: bool,
}

/// How a plan was laid on the base.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Laid {
    pub alignment: Alignment,
    /// How many labels that both plans have ended up together ([`Align::Labels`]).
    pub matched: usize,
}

/// An overlay, not yet written ([`Session::write_plan_overlay`]).
pub struct PlanOverlay {
    pub cos: Cos,
    /// For each plan laid on the base, how, or why it was left out.
    pub laid: Vec<Result<Laid, String>>,
    /// Pictures that keep their own colours, as they could not be recoloured.
    pub pictures_left: usize,
}

/// What was read of a plan, by [`Source::key`].
type KeptRead = (String, Arc<labels::Read>);

/// What plans were lined up by, kept so that the next overlay with the same drawings need not read
/// them again. Cloning shares it.
#[derive(Clone, Default)]
pub struct PlanReads {
    kept: Arc<Mutex<VecDeque<KeptRead>>>,
    /// How many plans the job at work has got through.
    done: Arc<AtomicUsize>,
}

/// Overall plans and the parts of a few floors.
const MAX_KEPT: usize = 96;

impl PlanReads {
    pub fn done(&self) -> usize {
        self.done.load(Ordering::Relaxed)
    }

    fn read(&self, source: &Source) -> Arc<labels::Read> {
        let kept = || self.kept.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, read)) = kept().iter().find(|(key, _)| *key == source.key) {
            return read.clone();
        }
        let read = Arc::new(source.kept_read().unwrap_or_else(|| labels::Read::new(source)));
        let mut kept = kept();
        kept.push_back((source.key.clone(), read.clone()));
        while kept.len() > MAX_KEPT {
            kept.pop_front();
        }
        read
    }
}

/// A plan with what drawing it takes, for a job away from the window.
struct Source {
    cos: Cos,
    bytes: Arc<Vec<u8>>,
    password: Option<String>,
    info: Option<pdfcraft_render::PageInfo>,
    name: String,
    page: usize,
    colour: Option<[f64; 3]>,
    /// The page's user space to sheet points, and the size of the sheet.
    upright: Alignment,
    size: [f64; 2],
    /// The page's `/UserUnit`.
    unit: f64,
    /// The same for the same page of the same content.
    key: String,
    /// The document is as its bytes are, and open to all: what is read of it can be kept on disk.
    keep: bool,
}

impl Source {
    fn open(session: &Session, id: DocId, plan: &Plan, key: Option<String>) -> Result<Self, EditError> {
        let doc = session.get(id).ok_or(EditError::NoDocument)?;
        let cos = doc.editor.as_ref().map(|e| e.cos.clone()).ok_or_else(|| EditError::Invalid(format!("{} can't be read", doc.name)))?;
        if !crate::sources::copies_pages(&cos) {
            return Err(EditError::Source(format!("{}: {}", doc.name, crate::SourceProblem::NotPermitted)));
        }
        let (matrix, (w, h)) = pdfcraft_organize::page_upright(&cos, plan.page)?;
        Ok(Self {
            bytes: doc.bytes.clone(),
            password: doc.password.clone(),
            info: doc.info.pages.get(plan.page).cloned(),
            name: doc.name.clone(),
            page: plan.page,
            colour: plan.colour,
            upright: Alignment(matrix),
            size: [w, h],
            unit: pdfcraft_model::page_at(&cos, plan.page).map_or(1.0, |p| p.user_unit(&cos)),
            keep: doc.generation == 0 && doc.password.is_none(),
            key: format!("{} page {}", key.unwrap_or_else(|| format!("open {} {}", id.0, doc.generation)), plan.page),
            cos,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn notes_about(&self) -> String {
        format!("{} page {}", labels::Read::NOTES, self.page)
    }

    /// What was read of the plan in an earlier session.
    fn kept_read(&self) -> Option<labels::Read> {
        #[cfg(not(target_arch = "wasm32"))]
        if self.keep {
            return labels::Read::from_notes(&pdfcraft_render::kept_notes(&self.bytes, &self.notes_about())?);
        }
        None
    }

    /// Keep what was `read` of the plan for later sessions.
    fn keep_read(&self, read: &labels::Read) {
        #[cfg(not(target_arch = "wasm32"))]
        if self.keep && !read.was_kept() {
            pdfcraft_render::keep_notes(&self.bytes, &self.notes_about(), read.to_notes());
        }
        #[cfg(target_arch = "wasm32")]
        let _nowhere_to_keep_it = read;
    }

    /// The plan of a file that is not open.
    fn load(plan: &Plan) -> Result<Self, EditError> {
        let (name, bytes, key) = match &plan.file {
            PlanFile::Open(_) => return Err(EditError::NoDocument),
            #[cfg(not(target_arch = "wasm32"))]
            PlanFile::Path(path) => {
                let name = path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
                let bytes = std::fs::read(path).map_err(|e| EditError::Source(format!("{name}: {e}")))?;
                let changed = std::fs::metadata(path).and_then(|m| m.modified()).ok();
                (name, Arc::new(bytes), format!("{} {changed:?}", path.display()))
            }
            PlanFile::Bytes(name, bytes) => (name.clone(), bytes.clone(), format!("{name} {:?}", Arc::as_ptr(bytes))),
        };
        let key = format!("{key} {}", bytes.len());
        let mut session = Session::new();
        let id = session.open(name.clone(), None, bytes, None).map_err(|e| EditError::Source(format!("{name}: {e}")))?;
        Self::open(&session, id, plan, Some(key))
    }
}

impl Session {
    /// Work that makes an overlay, to run away from the window: a heavy plan takes seconds. The plans
    /// are drawn without their comments. `reads` is kept from one overlay to the next.
    pub fn plan_overlay_job(
        &self,
        request: PlanOverlayRequest,
        reads: PlanReads,
    ) -> Result<impl FnOnce() -> Result<PlanOverlay, EditError> + Send + 'static, EditError> {
        if request.over.is_empty() {
            return Err(EditError::Invalid("there is no drawing to lay on the first".into()));
        }
        reads.done.store(0, Ordering::Relaxed);
        // Open documents are the window's: what is needed of them is taken now.
        let open = |plan: &Plan| match plan.file {
            PlanFile::Open(id) => Some(Source::open(self, id, plan, None)),
            _ => None,
        };
        let mut plans = vec![(request.base.clone(), None, open(&request.base))];
        plans.extend(request.over.iter().map(|(plan, align)| (plan.clone(), Some(*align), open(plan))));
        Ok(move || overlay(plans, request.crop, &reads))
    }

    /// The overlay as a PDF.
    pub fn write_plan_overlay(&self, overlay: &PlanOverlay) -> Result<Arc<Vec<u8>>, EditError> {
        self.write_new(&overlay.cos)
    }
}

/// A plan ready to be placed.
struct Ready {
    source: Source,
    read: Option<Arc<labels::Read>>,
    /// Its page in the plan's colour, as a form in a document of its own.
    form: (Cos, ObjRef),
    /// How many pictures aren't in that colour.
    pictures_left: usize,
}

/// A plan, how it is laid on the base (which isn't), and what is known of it if it is open.
type Given = (Plan, Option<Align>, Option<Result<Source, EditError>>);

/// Runs `work` on each of `items`, some side by side where there are threads. In the same order.
fn side_by_side<T: Send, R: Send>(items: Vec<T>, work: impl Fn(T) -> R + Sync) -> Vec<R> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        // A heavy plan takes hundreds of megabytes while it is worked on.
        const MOST: usize = 4;
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get).min(MOST).min(items.len());
        if threads > 1 {
            let next = Mutex::new(items.into_iter().enumerate());
            let done = Mutex::new(Vec::new());
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| {
                        loop {
                            let taken = next.lock().unwrap_or_else(std::sync::PoisonError::into_inner).next();
                            let Some((n, item)) = taken else { break };
                            let result = work(item);
                            done.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((n, result));
                        }
                    });
                }
            });
            let mut done = done.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
            done.sort_by_key(|(n, _)| *n);
            return done.into_iter().map(|(_, r)| r).collect();
        }
    }
    items.into_iter().map(work).collect()
}

fn overlay(plans: Vec<Given>, crop: bool, reads: &PlanReads) -> Result<PlanOverlay, EditError> {
    let by_labels = plans.iter().any(|(_, align, _)| *align == Some(Align::Labels));
    let aligns: Vec<Align> = plans.iter().filter_map(|(_, align, _)| *align).collect();
    let mut ready = side_by_side(plans, |(plan, align, open): Given| -> Result<Ready, EditError> {
        let source = open.unwrap_or_else(|| Source::load(&plan))?;
        let needed = align.map_or(by_labels, |a| a == Align::Labels);
        let (read, made) = both(|| needed.then(|| reads.read(&source)), || as_form(&source));
        reads.done.fetch_add(1, Ordering::Relaxed);
        let (form, pictures_left) = made?;
        Ok(Ready { read, form, pictures_left, source })
    })
    .into_iter();
    let base = ready.next().ok_or(EditError::NoDocument)??;
    let over: Vec<(Align, Result<Ready, EditError>)> = aligns.into_iter().zip(ready).collect();
    let laid = side_by_side(over, |(align, over)| {
        let over = over?;
        let (laid, plan) = lay(&base, &over, align)?;
        Ok::<_, EditError>((over, laid, plan.filter(|_| crop)))
    });
    let mut cos = pdfcraft_create::blank(72.0, 72.0, 1)?;
    for ready in std::iter::once(&base).chain(laid.iter().flatten().map(|(over, ..)| over)) {
        if let Some(read) = &ready.read {
            ready.source.keep_read(read);
        }
    }
    let mut pictures_left = base.pictures_left;
    let below = pdfcraft_organize::import_form(&mut cos, &base.form.0, base.form.1)?;
    let first = layer(&mut cos, &base.source.name)?;
    let (mut forms, mut layers) = (Dict::new(), dict(&[("Base", Object::Ref(first))]));
    let mut draws: Vec<u8> = Vec::new();
    let several = laid.iter().filter(|l| l.is_ok()).count() > 1;
    let mut results = Vec::new();
    let mut problem = None;
    for (n, laid) in laid.into_iter().enumerate() {
        let (over, laid, plan) = match laid {
            Ok(laid) => laid,
            Err(e) => {
                results.push(Err(e.to_string()));
                problem.get_or_insert(e);
                continue;
            }
        };
        pictures_left += over.pictures_left;
        let form = pdfcraft_organize::import_form(&mut cos, &over.form.0, over.form.1)?;
        forms.set(format!("Plan{n}").into_bytes(), Object::Ref(form));
        layers.set(format!("Plan{n}").into_bytes(), Object::Ref(layer(&mut cos, &over.source.name)?));
        draws.extend_from_slice(format!("/OC /Plan{n} BDC q /Over gs\n").as_bytes());
        let mut op = |name: &str, numbers: &[f64]| {
            pdfcraft_content::write_op(&pdfcraft_content::Op::new(name, numbers.iter().map(|v| Object::Real(*v)).collect()), &mut draws);
        };
        op("cm", &laid.alignment.0);
        if let Some([from, to]) = plan {
            op("re", &[from[0], from[1], to[0] - from[0], to[1] - from[1]]);
            op("W", &[]);
            op("n", &[]);
        }
        draws.extend_from_slice(format!("/Plan{n} Do Q EMC\n").as_bytes());
        results.push(Ok(laid));
    }
    if let Some(e) = problem.filter(|_| results.iter().all(Result::is_err)) {
        return Err(e);
    }
    let [w, h] = base.source.size;
    let whole = Object::Array([0.0, 0.0, w, h].map(Object::Real).to_vec());
    let blend = |mode: &str| dict(&[("Over", Object::Dict(dict(&[("Type", Object::name("ExtGState")), ("BM", Object::name(mode))])))]);
    if several {
        // The parts overlap at their edges. Together they are one drawing, in which what two of them
        // have is no darker than what one has, and that is laid on the base.
        let resources =
            dict(&[("XObject", Object::Dict(forms)), ("Properties", Object::Dict(layers.clone())), ("ExtGState", Object::Dict(blend("Darken")))]);
        let form = dict(&[
            ("Type", Object::name("XObject")),
            ("Subtype", Object::name("Form")),
            ("BBox", whole.clone()),
            ("Group", group()),
            ("Resources", Object::Dict(resources)),
        ]);
        let all = cos.add(Object::Stream(Stream::flate(form, &draws)));
        forms = dict(&[("Parts", Object::Ref(all))]);
        draws = b"q /Over gs /Parts Do Q\n".to_vec();
    }
    forms.set(b"Base".to_vec(), Object::Ref(below));
    let content = [&b"/OC /Base BDC q /Base Do Q EMC\n"[..], &draws].concat();
    let contents = cos.add(Object::Stream(Stream::flate(Dict::new(), &content)));
    let resources = dict(&[("XObject", Object::Dict(forms)), ("Properties", Object::Dict(layers)), ("ExtGState", Object::Dict(blend("Multiply")))]);
    let page = pdfcraft_model::pages(&cos).first().map(|p| p.obj).ok_or_else(|| EditError::Invalid("the overlay has no page".into()))?;
    cos.update_dict(page, |d| {
        d.set(b"MediaBox".to_vec(), whole);
        d.set(b"Contents".to_vec(), Object::Ref(contents));
        d.set(b"Resources".to_vec(), Object::Dict(resources));
        d.set(b"Group".to_vec(), group());
        if base.source.unit != 1.0 {
            d.set(b"UserUnit".to_vec(), Object::Real(base.source.unit));
        }
    })
    .map_err(|e| EditError::Invalid(e.to_string()))?;
    Ok(PlanOverlay { cos, laid: results, pictures_left })
}

/// Where `over` lies on `base`, and the part of its sheet that is the plan when that is known.
fn lay(base: &Ready, over: &Ready, align: Align) -> Result<(Laid, Option<[SheetPoint; 2]>), EditError> {
    let (below, above) = (&base.source, &over.source);
    let (mut matched, mut plan) = (0, None);
    let alignment = match align {
        Align::Corners => Alignment::corner(above.unit / below.unit, above.size[1], below.size[1]),
        Align::Points { base, over } => {
            let from = over.map(|p| above.upright.apply(p));
            Alignment::from_points(from, base.map(|p| below.upright.apply(p)))
                .ok_or_else(|| EditError::Invalid("the two points of a drawing must be apart".into()))?
                .straightened(from[0], PICKED_TURN)
        }
        Align::Labels => {
            let found = base.read.as_deref().zip(over.read.as_deref()).and_then(|(b, o)| labels::align((below, b), (above, o))).ok_or_else(|| {
                EditError::Invalid("too few grid labels or words are on both drawings to line them up; pick two points on each".into())
            })?;
            (matched, plan) = (found.matched, found.plan);
            found.alignment
        }
    };
    if !(1e-4..=1e4).contains(&alignment.scale()) {
        return Err(EditError::Invalid(format!("the points would draw one plan at {} times its size", alignment.scale())));
    }
    Ok((Laid { alignment, matched }, plan))
}

fn dict(entries: &[(&str, Object)]) -> Dict {
    let mut d = Dict::new();
    for (k, v) in entries {
        d.set(k.as_bytes().to_vec(), v.clone());
    }
    d
}

/// A transparency group blended in RGB.
fn group() -> Object {
    Object::Dict(dict(&[("Type", Object::name("Group")), ("S", Object::name("Transparency")), ("CS", Object::name("DeviceRGB"))]))
}

/// Runs both, side by side where there are threads.
fn both<A: Send, B>(a: impl FnOnce() -> A + Send, b: impl FnOnce() -> B) -> (A, B) {
    #[cfg(not(target_arch = "wasm32"))]
    return std::thread::scope(|scope| {
        let a = scope.spawn(a);
        let b = b();
        (a.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)), b)
    });
    #[cfg(target_arch = "wasm32")]
    (a(), b())
}

/// The document of `source` with its page in the plan's colour, and how many pictures aren't.
fn coloured(source: &Source) -> Result<(Cos, usize), EditError> {
    let mut cos = source.cos.clone();
    let Some(tint) = source.colour else { return Ok((cos, 0)) };
    let settings = ConvertColours { target: ColourTarget::Rgb, tint: Some(tint), ..ConvertColours::default() };
    let done = pdfcraft_edit::convert_colours(&mut cos, &[source.page], &settings, &mut |doc, s, t| recolour(doc, s, t, Some(tint)))?;
    Ok((cos, done.images_left))
}

/// The page of the plan in its colour as a form XObject, in a document of its own so that several are
/// made side by side, and how many pictures aren't in that colour.
fn as_form(source: &Source) -> Result<((Cos, ObjRef), usize), EditError> {
    let (coloured, pictures_left) = coloured(source)?;
    let mut cos = pdfcraft_create::blank(72.0, 72.0, 1)?;
    let (form, _) = pdfcraft_organize::page_as_form(&mut cos, &coloured, source.page)?;
    if let Object::Stream(s) = &*cos.get(form) {
        let mut blended = s.clone();
        // Blended as one picture, not line by line.
        blended.dict.set(b"Group".to_vec(), group());
        cos.set(form, Object::Stream(blended));
    }
    Ok(((cos, form), pictures_left))
}

/// A new layer called `name`, on, listed after those there are.
fn layer(cos: &mut Cos, name: &str) -> Result<ObjRef, EditError> {
    let mut d = Dict::new();
    d.set(b"Type".to_vec(), Object::name("OCG"));
    d.set(b"Name".to_vec(), Object::String(PdfString::text(name)));
    let ocg = cos.add(Object::Dict(d));
    let root = cos.trailer().get(b"Root").and_then(Object::as_ref).ok_or_else(|| EditError::Invalid("the overlay has no catalog".into()))?;
    let sub = |cos: &Cos, d: &Dict, key: &[u8]| d.get(key).map(|v| cos.resolve(v)).and_then(|v| v.as_dict().cloned()).unwrap_or_default();
    let list = |cos: &Cos, d: &Dict, key: &[u8]| {
        let mut all = d.get(key).map(|v| cos.resolve(v)).and_then(|v| v.as_array().cloned()).unwrap_or_default();
        all.push(Object::Ref(ocg));
        Object::Array(all)
    };
    let catalog = cos.get(root).as_dict().cloned().unwrap_or_default();
    let mut props = sub(cos, &catalog, b"OCProperties");
    let mut config = sub(cos, &props, b"D");
    for key in [&b"ON"[..], b"Order"] {
        let all = list(cos, &config, key);
        config.set(key.to_vec(), all);
    }
    let all = list(cos, &props, b"OCGs");
    props.set(b"OCGs".to_vec(), all);
    props.set(b"D".to_vec(), Object::Dict(config));
    cos.update_dict(root, |d| d.set(b"OCProperties".to_vec(), Object::Dict(props))).map_err(|e| EditError::Invalid(e.to_string()))?;
    Ok(ocg)
}

/// The picture `s` for Convert colours: in `target`, or in shades of `tint` when there is one.
pub(crate) fn recolour(doc: &Cos, s: &Stream, target: ColourTarget, tint: Option<[f64; 3]>) -> Option<Stream> {
    if let Some(tint) = tint {
        return tint_picture(doc, s, tint);
    }
    let target = match target {
        ColourTarget::Gray => pdfcraft_optimize::ImageTarget::Gray,
        ColourTarget::Rgb => pdfcraft_optimize::ImageTarget::Rgb,
        ColourTarget::Cmyk => pdfcraft_optimize::ImageTarget::Cmyk,
    };
    pdfcraft_optimize::recolour_image(doc, s, target)
}

/// The picture `s` in shades of `tint`: gray, each level a shade of the colour, by a table. `None`
/// for a stencil, which is painted in the page's colours, and for one that can't be read as gray.
fn tint_picture(doc: &Cos, s: &Stream, tint: [f64; 3]) -> Option<Stream> {
    if s.dict.get(b"ImageMask").is_some_and(|m| matches!(&*doc.resolve(m), Object::Bool(true))) {
        return None;
    }
    let is_gray = |s: &Stream| {
        let space = s.dict.get(b"ColorSpace").map(|c| doc.resolve(c))?;
        Some(match &*space {
            Object::Name(n) => matches!(n.as_slice(), b"DeviceGray" | b"G" | b"CalGray"),
            Object::Array(a) => match a.first().map(|f| doc.resolve(f)).as_deref().and_then(Object::as_name) {
                Some(b"CalGray") => true,
                Some(b"ICCBased") => a.get(1).is_some_and(|p| matches!(&*doc.resolve(p), Object::Stream(p) if p.dict.int(b"N") == Some(1))),
                _ => false,
            },
            _ => false,
        })
    };
    let mut out = if is_gray(s)? { s.clone() } else { pdfcraft_optimize::recolour_image(doc, s, pdfcraft_optimize::ImageTarget::Gray)? };
    let bits = out.dict.int(b"BitsPerComponent").unwrap_or(8);
    if !matches!(bits, 1 | 2 | 4 | 8) || out.dict.get(b"Mask").is_some() && bits != 1 {
        return None;
    }
    let most = (1i64 << bits) - 1;
    let decode: Vec<f64> = out
        .dict
        .get(b"Decode")
        .map(|d| doc.resolve(d))
        .and_then(|d| d.as_array().map(|a| a.iter().filter_map(Object::as_f64).collect()))
        .unwrap_or_default();
    let inverted = decode.first().zip(decode.get(1)).is_some_and(|(a, b)| a > b);
    let table: Vec<u8> = (0..=most)
        .flat_map(|level| {
            let light = level as f64 / most as f64;
            let light = if inverted { 1.0 - light } else { light };
            tint.map(|t| ((t + (1.0 - t) * light) * 255.0).round() as u8)
        })
        .collect();
    out.dict.remove(b"Decode");
    out.dict.set(
        b"ColorSpace".to_vec(),
        Object::Array(vec![
            Object::name("Indexed"),
            Object::name("DeviceRGB"),
            Object::Int(most),
            Object::String(PdfString { bytes: table, hex: true }),
        ]),
    );
    Some(out)
}

mod grid;
mod labels;

#[cfg(test)]
mod tests {
    use super::*;

    /// A document of one page, `size` points, that draws `content` with `resources`.
    fn plan(s: &mut Session, name: &str, size: [f64; 2], rotate: i64, content: &str, resources: Dict) -> DocId {
        let mut cos = pdfcraft_create::blank(size[0], size[1], 1).unwrap();
        let page = pdfcraft_model::pages(&cos)[0].obj;
        let contents = cos.add(Object::Stream(Stream::flate(Dict::new(), content.as_bytes())));
        cos.update_dict(page, |d| {
            d.set(b"Contents".to_vec(), Object::Ref(contents));
            d.set(b"Resources".to_vec(), Object::Dict(resources));
            d.set(b"Rotate".to_vec(), Object::Int(rotate));
        })
        .unwrap();
        let bytes = s.write_new(&cos).unwrap();
        s.open_new(name, bytes).unwrap()
    }

    /// The colour at sheet point `at` of the first page of `bytes`, which is `height` high.
    fn colour_at(bytes: &Arc<Vec<u8>>, height: f64, at: SheetPoint) -> [u8; 3] {
        let mut r = pdfcraft_render::PageRenderer::new(bytes.clone(), pdfcraft_render::RenderConfig::default());
        let kind = pdfcraft_render::RequestKind::Pixels;
        let drawn = r.render(pdfcraft_render::RenderRequest { page: 0, kind, scale: 2.0, ..Default::default() });
        let (x, y) = ((at[0] * 2.0) as usize, ((height - at[1]) * 2.0) as usize);
        let i = (y * drawn.width as usize + x) * 4;
        [drawn.rgba[i], drawn.rgba[i + 1], drawn.rgba[i + 2]]
    }

    const RED: [f64; 3] = [1.0, 0.0, 0.0];
    const TEAL: [f64; 3] = [0.0, 0.5, 0.5];

    fn made(s: &Session, base: DocId, over: DocId, align: Align) -> (Arc<Vec<u8>>, PlanOverlay) {
        let plan = |doc, colour| Plan { file: PlanFile::Open(doc), page: 0, colour: Some(colour) };
        let request = PlanOverlayRequest { base: plan(base, RED), over: vec![(plan(over, TEAL), align)], crop: true };
        let overlay = s.plan_overlay_job(request, PlanReads::default()).unwrap()().unwrap();
        (s.write_plan_overlay(&overlay).unwrap(), overlay)
    }

    /// The same two walls at 1:100 on one sheet and at 1:50, on its side, on the other; each has one
    /// that the other hasn't.
    #[test]
    fn plans_of_different_scales_and_turns_fall_on_each_other() {
        let mut s = Session::new();
        let base = plan(&mut s, "s.pdf", [400.0, 300.0], 0, "10 w 100 100 m 300 100 l S 1 1 0 RG 200 150 m 200 250 l S", Dict::new());
        // x' = 2x + 20, y' = 2y + 40 as it shows; the page is turned, so its own x runs up the sheet.
        let over = plan(&mut s, "a.pdf", [700.0, 900.0], 90, "20 w 460 220 m 460 620 l S 0 0 1 RG 260 220 m 260 420 l S", Dict::new());
        let points = Align::Points { base: [[100.0, 100.0], [300.0, 100.0]], over: [[460.0, 220.0], [460.0, 620.0]] };
        let (bytes, overlay) = made(&s, base, over, points);
        assert!((overlay.laid[0].as_ref().unwrap().alignment.scale() - 0.5).abs() < 1e-9);
        assert!(overlay.laid[0].as_ref().unwrap().alignment.turn().abs() < 1e-9, "shown upright, neither is turned");
        let [r, g, b] = colour_at(&bytes, 300.0, [150.0, 100.0]);
        assert!(r < 10 && g < 10 && b < 10, "what both draw is black, not {:?}", [r, g, b]);
        assert_eq!(colour_at(&bytes, 300.0, [200.0, 200.0]), [255, 0, 0], "a yellow line only the first has");
        assert_eq!(colour_at(&bytes, 300.0, [150.0, 200.0]), [0, 128, 128], "a blue one only the second has");
        assert_eq!(colour_at(&bytes, 300.0, [350.0, 50.0]), [255, 255, 255]);
        let id = s.open_new("o.pdf", bytes).unwrap();
        let layers: Vec<&str> = s.get(id).unwrap().info.layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(layers, ["s.pdf", "a.pdf"]);
    }

    #[test]
    fn corners_meet_at_the_size_the_sheets_print_at() {
        let mut s = Session::new();
        let base = plan(&mut s, "a.pdf", [400.0, 300.0], 0, "0 290 10 10 re f", Dict::new());
        let over = plan(&mut s, "b.pdf", [200.0, 500.0], 0, "0 490 10 10 re f", Dict::new());
        let (bytes, overlay) = made(&s, base, over, Align::Corners);
        assert_eq!(overlay.laid[0].as_ref().unwrap().alignment, Alignment([1.0, 0.0, 0.0, 1.0, 0.0, -200.0]));
        let [r, g, b] = colour_at(&bytes, 300.0, [5.0, 295.0]);
        assert!(r < 10 && g < 10 && b < 10);
    }

    #[test]
    fn points_or_labels_that_say_nothing_are_refused() {
        let mut s = Session::new();
        let base = plan(&mut s, "a.pdf", [400.0, 300.0], 0, "0 0 10 10 re f", Dict::new());
        let one = [[10.0, 10.0]; 2];
        let plan = |page| Plan { file: PlanFile::Open(base), page, colour: None };
        let make = |over: Vec<(Plan, Align)>| {
            s.plan_overlay_job(PlanOverlayRequest { base: plan(0), over, crop: false }, PlanReads::default()).and_then(|job| job())
        };
        assert!(make(vec![(plan(0), Align::Points { base: one, over: one })]).is_err());
        assert!(make(vec![(plan(0), Align::Labels)]).is_err());
        assert!(make(vec![(plan(3), Align::Corners)]).is_err());
        assert!(make(Vec::new()).is_err());
        // One that can't be laid doesn't stop the others.
        let made = make(vec![(plan(0), Align::Labels), (plan(0), Align::Corners)]).unwrap();
        assert!(made.laid[0].is_err() && made.laid[1].is_ok());
    }

    /// Parts that overlap on an overall plan: each a layer, no darker where two of them draw the same,
    /// and without what is around them.
    #[test]
    fn parts_are_laid_together_and_cut_to_the_plan() {
        let mut s = Session::new();
        let font = || {
            let helvetica = dict(&[("Type", Object::name("Font")), ("Subtype", Object::name("Type1")), ("BaseFont", Object::name("Helvetica"))]);
            dict(&[("Font", Object::Dict(dict(&[("F", Object::Dict(helvetica))])))])
        };
        const X: [f64; 6] = [0.0, 60.0, 144.0, 228.0, 348.0, 432.0];
        // The grid lines `lines` each way, `scale` points to the unit and from (100, 100), a wall along
        // the third, and a title block.
        let mut sheet = |name: &str, lines: std::ops::Range<usize>, scale: f64| {
            let at = |i: usize| 100.0 + (X[i] - X[lines.start]) * scale;
            let mut content = String::from("BT /F 10 Tf ");
            for i in lines.clone() {
                content += &format!("1 0 0 1 {0} 40 Tm ({1}) Tj 1 0 0 1 40 {0} Tm ({2}) Tj ", at(i) - 3.0, i + 1, ["A", "B", "C", "D", "E", "F"][i]);
            }
            content += &format!("ET 6 w {0} 70 m {0} 680 l S 0 g 720 0 80 800 re f 4 w 700 1 m 700 799 l S", at(2));
            plan(&mut s, name, [800.0, 800.0], 0, &content, font())
        };
        let (base, one, two) = (sheet("all.pdf", 0..6, 1.0), sheet("1.pdf", 0..4, 2.0), sheet("2.pdf", 1..6, 1.5));
        let of = |doc, colour| Plan { file: PlanFile::Open(doc), page: 0, colour: Some(colour) };
        let over = vec![(of(one, TEAL), Align::Labels), (of(two, TEAL), Align::Labels)];
        let reads = PlanReads::default();
        let request = PlanOverlayRequest { base: of(base, [1.0; 3]), over, crop: true };
        let overlay = s.plan_overlay_job(request.clone(), reads.clone()).unwrap()().unwrap();
        assert_eq!(reads.done(), 3);
        let scales: Vec<f64> = overlay.laid.iter().map(|l| l.as_ref().unwrap().alignment.scale()).collect();
        assert!((scales[0] - 0.5).abs() < 1e-3 && (scales[1] - 1.0 / 1.5).abs() < 1e-3, "{scales:?}");
        let bytes = s.write_plan_overlay(&overlay).unwrap();
        let wall = colour_at(&bytes, 800.0, [100.0 + X[2], 250.0]);
        assert!(wall.iter().zip([0, 128, 128]).all(|(a, b)| a.abs_diff(b) <= 1), "both parts have the wall: {wall:?}");
        // Where the title block of the second falls: x 100 + 60 + (760 - 100) / 1.5.
        assert_eq!(colour_at(&bytes, 800.0, [600.0, 300.0]), [255, 255, 255], "no title block");
        // The next one takes what was read, and may leave them whole.
        let whole = s.plan_overlay_job(PlanOverlayRequest { crop: false, ..request }, reads.clone()).unwrap()().unwrap();
        assert_eq!(reads.kept.lock().unwrap().len(), 3);
        let bytes = s.write_plan_overlay(&whole).unwrap();
        assert_ne!(colour_at(&bytes, 800.0, [600.0, 300.0]), [255, 255, 255]);
        let id = s.open_new("o.pdf", bytes).unwrap();
        assert_eq!(s.get(id).unwrap().info.layers.len(), 3);
    }

    /// A hatch has colours of its own, and a scanned picture a table of its shades.
    #[test]
    fn hatches_and_pictures_take_the_colour_too() {
        let mut s = Session::new();
        let mut cos = pdfcraft_create::blank(200.0, 100.0, 1).unwrap();
        let entries = |list: &[(&str, Object)]| {
            let mut d = Dict::new();
            for (k, v) in list {
                d.set(k.as_bytes().to_vec(), v.clone());
            }
            d
        };
        let numbers = |list: &[f64]| Object::Array(list.iter().map(|v| Object::Real(*v)).collect());
        let hatch = entries(&[
            ("PatternType", Object::Int(1)),
            ("PaintType", Object::Int(1)),
            ("TilingType", Object::Int(1)),
            ("BBox", numbers(&[0.0, 0.0, 10.0, 10.0])),
            ("XStep", Object::Int(10)),
            ("YStep", Object::Int(10)),
            ("Resources", Object::Dict(Dict::new())),
        ]);
        let picture = entries(&[
            ("Type", Object::name("XObject")),
            ("Subtype", Object::name("Image")),
            ("Width", Object::Int(2)),
            ("Height", Object::Int(1)),
            ("BitsPerComponent", Object::Int(8)),
            ("ColorSpace", Object::name("DeviceGray")),
        ]);
        let hatch = cos.add(Object::Stream(Stream::flate(hatch, b"0 0 10 10 re f")));
        let picture = cos.add(Object::Stream(Stream::flate(picture, &[0, 255])));
        let contents = cos.add(Object::Stream(Stream::flate(Dict::new(), b"/Pattern cs /H scn 0 0 50 50 re f q 80 0 0 80 100 10 cm /P Do Q")));
        let resources = entries(&[
            ("Pattern", Object::Dict(entries(&[("H", Object::Ref(hatch))]))),
            ("XObject", Object::Dict(entries(&[("P", Object::Ref(picture))]))),
        ]);
        let page = pdfcraft_model::pages(&cos)[0].obj;
        cos.update_dict(page, |d| {
            d.set(b"Contents".to_vec(), Object::Ref(contents));
            d.set(b"Resources".to_vec(), Object::Dict(resources));
        })
        .unwrap();
        let bytes = s.write_new(&cos).unwrap();
        let id = s.open_new("p.pdf", bytes).unwrap();
        let settings = ConvertColours { target: ColourTarget::Rgb, tint: Some(TEAL), ..ConvertColours::default() };
        s.apply(id, crate::Edit::ConvertColours { pages: vec![0], settings }).unwrap();
        let bytes = s.get(id).unwrap().bytes.clone();
        assert_eq!(colour_at(&bytes, 100.0, [25.0, 25.0]), [0, 128, 128], "the hatch");
        assert_eq!(colour_at(&bytes, 100.0, [110.0, 50.0]), [0, 128, 128], "the dark half of the picture");
        assert_eq!(colour_at(&bytes, 100.0, [170.0, 50.0]), [255, 255, 255], "and the light one");
    }
}
