//! Overlay drawings: the main drawing, the drawings laid on it (one, or all the parts a floor was
//! divided into, straight from disk) and their colours. Their grids line them up; where they can't,
//! the same two grid crossings are picked on each. The overlay opens as a new PDF. The engine's
//! `plan_overlay` does the work, away from the window.
//!
//! It is used again and again, so what was chosen stays, and what was read of a drawing is kept.

use std::collections::HashMap;

use craft::behavior::IconId;
use craft::host::{
    PickRequest, Picked, Wake,
    queue::{JobQueue, Priority, QueueOptions},
};
use craft::theme::Srgba;
use craft::theme::variant::Tone;
use craft::ui::buttons::{Button, IconButton};
use craft::ui::choice::{Checkbox, Segmented, Swatch};
use craft::ui::contract::{Bind, Entry, Props as _, Show as _, ShowContainer as _};
use craft::ui::display::Text;
use craft::ui::form::Field;
use craft::ui::layout_components::Row;
use craft::ui::notices::Notice;
use craft::ui::pickers::Select;
use craft::ui::sections::Section;
use craft::ui::text::NumberField;
use pdfcraft_engine::measure::Point;
use pdfcraft_engine::plan_overlay::{Align, Plan, PlanFile, PlanOverlay, PlanOverlayRequest, PlanReads};
use pdfcraft_engine::{ColourTarget, ConvertColours, DocId, Edit, Rgb};
use serde::{Deserialize, Serialize};

use crate::comments::{self, colours};
use crate::{LeftPanel, PdfCraftApp, QuickTool, measure_ui};

/// The tool's id in the catalog.
pub(crate) const TOOL: &str = "overlay";
/// More drawings than this in one overlay come from a wrong pick.
const MAX_PARTS: usize = 200;
/// How much of a file's name fits a row.
const NAME: usize = 25;

/// A drawing: a page of an open document or of a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Drawing {
    pub file: PlanFile,
    pub name: String,
    /// 0-based.
    pub page: usize,
}

impl Drawing {
    fn doc(&self) -> Option<DocId> {
        match self.file {
            PlanFile::Open(id) => Some(id),
            _ => None,
        }
    }

    /// The same for the same page of the same file.
    fn key(&self) -> String {
        match &self.file {
            PlanFile::Open(id) => format!("open {} {}", id.0, self.page),
            #[cfg(not(target_arch = "wasm32"))]
            PlanFile::Path(path) => format!("{} {}", path.display(), self.page),
            PlanFile::Bytes(name, bytes) => format!("{name} {} {}", bytes.len(), self.page),
        }
    }
}

/// How a drawing came out in the last overlay: how many labels matched, or why it was left out.
type Outcome = Result<usize, String>;

#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub drawing: Drawing,
    pub outcome: Option<Outcome>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Method {
    Labels,
    Points,
    Corners,
}

/// What is remembered from one start to the next.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    /// Of the main drawing, and of those laid on it.
    pub colours: [Rgb; 2],
    pub method: Method,
    /// Leave out the title blocks and grid bubbles of the drawings laid on.
    pub crop: bool,
}

impl Default for Choices {
    fn default() -> Self {
        // Red and teal: where both draw, they multiply to black.
        Self { colours: [[1.0, 0.0, 0.0], [0.0, 0.5, 0.5]], method: Method::Labels, crop: true }
    }
}

/// Which drawing points are picked on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    Main,
    Part(usize),
}

type Built = Result<PlanOverlay, String>;

#[derive(Default)]
pub struct OverlayState {
    /// The drawing that stays as it is.
    pub main: Option<Drawing>,
    /// Those laid on it.
    pub parts: Vec<Part>,
    pub choices: Choices,
    /// The two points picked on a drawing, in its page's user space, by [`Drawing::key`].
    pub points: HashMap<String, [Point; 2]>,
    /// The drawing whose points are being picked.
    pub picking: Option<Which>,
    /// The overlay is being made.
    pub busy: bool,
    pub error: Option<String>,
    /// The drawings of the overlay being made, by key: the list may change meanwhile.
    making: Vec<String>,
    reads: PlanReads,
    jobs: Option<JobQueue<(), Built>>,
}

impl OverlayState {
    fn drawing(&self, which: Which) -> Option<&Drawing> {
        match which {
            Which::Main => self.main.as_ref(),
            Which::Part(i) => self.parts.get(i).map(|p| &p.drawing),
        }
    }

    fn points_of(&self, which: Which) -> Option<[Point; 2]> {
        self.drawing(which).and_then(|d| self.points.get(&d.key())).copied()
    }

    /// How part `i` is laid. Points picked on it go before its grid. `None` when they are needed and
    /// missing.
    fn align(&self, i: usize) -> Option<Align> {
        let points = self.points_of(Which::Main).zip(self.points_of(Which::Part(i))).map(|(base, over)| Align::Points { base, over });
        match self.choices.method {
            Method::Points => points,
            Method::Labels => Some(points.unwrap_or(Align::Labels)),
            Method::Corners => Some(Align::Corners),
        }
    }

    fn ready(&self) -> bool {
        !self.busy && self.main.is_some() && !self.parts.is_empty() && (0..self.parts.len()).all(|i| self.align(i).is_some())
    }

    /// Adds drawings that are not in the list yet, nor the main one.
    fn add(&mut self, drawings: impl IntoIterator<Item = Drawing>) {
        for drawing in drawings {
            let known = self.main.as_ref() == Some(&drawing) || self.parts.iter().any(|p| p.drawing == drawing);
            if !known && self.parts.len() < MAX_PARTS {
                self.parts.push(Part { drawing, outcome: None });
            }
        }
        self.error = None;
    }

    pub(crate) fn to_pref(&self) -> Option<serde_json::Value> {
        (self.choices != Choices::default()).then(|| serde_json::to_value(self.choices).ok()).flatten()
    }

    pub(crate) fn apply_pref(&mut self, value: serde_json::Value) {
        self.choices = serde_json::from_value(value).unwrap_or_default();
    }
}

/// The pages of the open documents, the one on screen first.
fn open_drawings(app: &PdfCraftApp) -> Vec<Drawing> {
    let active = app.active_ids().map(|(_, id)| id);
    let mut views: Vec<(DocId, usize)> = app.views.iter().map(|v| (v.id, v.current())).collect();
    views.sort_by_key(|(id, _)| Some(*id) != active);
    let mut all = Vec::new();
    for (id, current) in views {
        let Some(doc) = app.session.get(id) else { continue };
        let count = doc.info.pages.len();
        // The page on screen first: of a document that is the drawing on screen, it is the main one.
        let pages = std::iter::once(current).chain((0..count).filter(|p| *p != current));
        all.extend(pages.take(MAX_PARTS).map(|page| Drawing { file: PlanFile::Open(id), name: doc.name.clone(), page }));
    }
    all
}

/// Opens the tool: with the drawing on screen as the main one, and another open one on it, unless
/// drawings were chosen before.
pub(crate) fn command(app: &mut PdfCraftApp) {
    app.left = LeftPanel::Tool(TOOL);
    app.set_left_open(true);
    forget_closed(app);
    let open = open_drawings(app);
    if app.overlay.main.is_none() {
        app.overlay.main = open.iter().find(|d| !app.overlay.parts.iter().any(|p| p.drawing == **d)).cloned();
    }
    if app.overlay.parts.is_empty() {
        let main = app.overlay.main.as_ref().and_then(Drawing::doc);
        let mut others: Vec<Drawing> = Vec::new();
        for drawing in open {
            // One page of each, as shown.
            if drawing.doc() != main && !others.iter().any(|o| o.doc() == drawing.doc()) {
                others.push(drawing);
            }
        }
        app.overlay.add(others);
    }
}

/// Forgets open drawings that were closed. Those with a file stay, as that file.
fn forget_closed(app: &mut PdfCraftApp) {
    let open: Vec<DocId> = app.views.iter().map(|v| v.id).collect();
    let gone = |d: &Drawing| d.doc().is_some_and(|id| !open.contains(&id));
    if app.overlay.main.as_ref().is_some_and(gone) {
        app.overlay.main = None;
    }
    app.overlay.parts.retain(|p| !gone(&p.drawing));
}

/// Once per frame: takes the points picked and the overlay made.
pub(crate) fn pass(app: &mut PdfCraftApp, ctx: &egui::Context) {
    if let Some(which) = app.overlay.picking {
        let doc = app.overlay.drawing(which).and_then(Drawing::doc);
        let picked = app.views.iter_mut().find(|v| Some(v.id) == doc).and_then(|v| v.session.measure.aligned.take());
        if let Some((page, points)) = picked {
            if let Some(drawing) = app.overlay.drawing(which).map(|d| Drawing { page, ..d.clone() }) {
                app.overlay.points.insert(drawing.key(), points);
                match which {
                    Which::Main => app.overlay.main = Some(drawing),
                    Which::Part(i) => app.overlay.parts[i].drawing = drawing,
                }
            }
            app.overlay.picking = None;
            app.quick_tool = QuickTool::Select;
            // Then the next that needs them.
            let next = match which {
                _ if app.overlay.points_of(Which::Main).is_none() => Some(Which::Main),
                Which::Main => (0..app.overlay.parts.len()).map(Which::Part).find(|w| needs_points(&app.overlay, *w)),
                Which::Part(i) => (i + 1..app.overlay.parts.len()).map(Which::Part).find(|w| needs_points(&app.overlay, *w)),
            };
            if let Some(next) = next {
                pick(app, ctx, next);
            }
            ctx.request_repaint();
        } else if app.quick_tool != QuickTool::Measure(measure_ui::Tool::Align) {
            // Another tool, or Escape.
            app.overlay.picking = None;
        }
    }
    if app.overlay.busy {
        // How far it is.
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }
    let Some(built) = app.overlay.jobs.as_ref().and_then(|jobs| jobs.try_recv()) else { return };
    app.overlay.busy = false;
    match built.result.and_then(|overlay| finish(app, ctx, &overlay)) {
        Ok(said) => app.notify(said),
        Err(e) => {
            // None could be placed: each may need its points.
            let making = std::mem::take(&mut app.overlay.making);
            for part in app.overlay.parts.iter_mut().filter(|p| making.contains(&p.drawing.key())) {
                part.outcome = Some(Err(e.clone()));
            }
            app.overlay.error = Some(e);
        }
    }
}

/// Whether drawing `which` waits for points: always when they line all up, else when its grid could not.
fn needs_points(state: &OverlayState, which: Which) -> bool {
    let failed = matches!(which, Which::Part(i) if state.parts.get(i).is_some_and(|p| matches!(p.outcome, Some(Err(_)))));
    state.points_of(which).is_none() && (state.choices.method == Method::Points || failed)
}

/// Opens the overlay that was made, and says how it went.
fn finish(app: &mut PdfCraftApp, ctx: &egui::Context, overlay: &PlanOverlay) -> Result<String, String> {
    let bytes = app.session.write_plan_overlay(overlay).map_err(|e| e.to_string())?;
    let bytes = std::sync::Arc::try_unwrap(bytes).unwrap_or_else(|shared| shared.to_vec());
    let making = std::mem::take(&mut app.overlay.making);
    for (key, laid) in making.iter().zip(&overlay.laid) {
        for part in app.overlay.parts.iter_mut().filter(|p| p.drawing.key() == *key) {
            part.outcome = Some(laid.as_ref().map(|l| l.matched).map_err(Clone::clone));
        }
    }
    let main = app.overlay.main.as_ref().map(|m| m.name.trim_end_matches(".pdf").to_owned()).unwrap_or_default();
    app.open_bytes(ctx, &format!("Overlay - {main}.pdf"), None, bytes)?;
    app.left = LeftPanel::Tool(TOOL);
    let laid: Vec<_> = overlay.laid.iter().filter_map(|l| l.as_ref().ok()).collect();
    let (n, all) = (laid.len().to_string(), overlay.laid.len().to_string());
    let mut said = match laid.as_slice() {
        [one] if overlay.laid.len() == 1 => crate::i18n::fmt(
            tl!("Overlay made: the drawing on top is at {scale} times its size"),
            &[("scale", &format!("{:.3}", one.alignment.scale()))],
        ),
        _ => crate::i18n::fmt(tl!("Overlay made: {n} of {all} drawings placed"), &[("n", &n), ("all", &all)]),
    };
    if overlay.pictures_left > 0 {
        said.push_str(". ");
        said.push_str(&crate::i18n::fmt(tl!("{n} pictures keep their own colours"), &[("n", &overlay.pictures_left.to_string())]));
    }
    Ok(said)
}

/// Shows drawing `which` with the tool that picks its two points, opening it first if need be.
fn pick(app: &mut PdfCraftApp, ctx: &egui::Context, which: Which) {
    let Some(mut drawing) = app.overlay.drawing(which).cloned() else { return };
    if drawing.doc().is_none() {
        match &drawing.file {
            #[cfg(not(target_arch = "wasm32"))]
            PlanFile::Path(path) => {
                // It may be open already.
                let path = path.display().to_string();
                if let Some(at) = app.views.iter().position(|v| app.session.get(v.id).is_some_and(|d| d.path.as_ref() == Some(&path))) {
                    app.active = Some(at);
                } else {
                    let bytes = match std::fs::read(&path) {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            app.overlay.error = Some(format!("{}: {e}", drawing.name));
                            return;
                        }
                    };
                    if let Err(e) = app.open_bytes(ctx, &drawing.name, Some(path), bytes) {
                        app.overlay.error = Some(e);
                        return;
                    }
                }
            }
            PlanFile::Bytes(name, bytes) => {
                if let Err(e) = app.open_bytes(ctx, name, None, bytes.to_vec()) {
                    app.overlay.error = Some(e);
                    return;
                }
            }
            PlanFile::Open(_) => {}
        }
        app.left = LeftPanel::Tool(TOOL);
        let Some((_, id)) = app.active_ids() else { return };
        drawing.file = PlanFile::Open(id);
        match which {
            Which::Main => app.overlay.main = Some(drawing.clone()),
            Which::Part(i) => app.overlay.parts[i].drawing = drawing.clone(),
        }
    }
    let Some(index) = app.views.iter().position(|v| Some(v.id) == drawing.doc()) else { return };
    app.active = Some(index);
    if app.views[index].current() != drawing.page {
        app.views[index].go_to_page(drawing.page);
    }
    app.views[index].session.measure.cancel();
    app.views[index].session.measure.aligned = None;
    app.overlay.picking = Some(which);
    app.overlay.error = None;
    app.quick_tool = QuickTool::Measure(measure_ui::Tool::Align);
}

/// Makes the overlay, away from the window.
fn make(app: &mut PdfCraftApp, ctx: &egui::Context) {
    if !app.overlay.ready() {
        return;
    }
    let state = &app.overlay;
    let [main, on_top] = state.choices.colours;
    let plan = |d: &Drawing, colour| Plan { file: d.file.clone(), page: d.page, colour: Some(colour) };
    let Some(base) = state.main.as_ref().map(|d| plan(d, main)) else { return };
    let over: Vec<(Plan, Align)> = state.parts.iter().enumerate().filter_map(|(i, p)| Some((plan(&p.drawing, on_top), state.align(i)?))).collect();
    let making = state.parts.iter().map(|p| p.drawing.key()).collect();
    let request = PlanOverlayRequest { base, over, crop: state.choices.crop };
    let job = match app.session.plan_overlay_job(request, state.reads.clone()) {
        Ok(job) => job,
        Err(e) => {
            app.overlay.error = Some(e.to_string());
            return;
        }
    };
    let host = app.host.jobs_shared().clone();
    let jobs = app.overlay.jobs.get_or_insert_with(|| {
        let ctx = ctx.clone();
        JobQueue::new(host, Wake::new(move || ctx.request_repaint()), QueueOptions { name: "plan-overlay", ..QueueOptions::default() })
    });
    jobs.submit((), Priority::VISIBLE, move |_cancel| {
        // The queue delivers nothing for a panicked job, so the guard reports the stop.
        pdfcraft_engine::guard(job).map_err(|_| "the overlay stopped unexpectedly".to_owned()).and_then(|r| r.map_err(|e| e.to_string()))
    });
    // Without lanes (the web) the owner runs the job.
    #[cfg(target_arch = "wasm32")]
    jobs.run_inline(1);
    app.overlay.making = making;
    app.overlay.busy = true;
    app.overlay.error = None;
}

/// Draws the page on screen in `colour`, in its own document. Undo gives the colours back.
fn recolour(app: &mut PdfCraftApp, ctx: &egui::Context, colour: Rgb) {
    let Some((index, _)) = app.active_ids() else { return };
    let page = app.views[index].current();
    let settings = ConvertColours { target: ColourTarget::Rgb, tint: Some(colour), ..ConvertColours::default() };
    if app.apply_edit(ctx, Edit::ConvertColours { pages: vec![page], settings }) {
        app.notify(tl!("The page is drawn in one colour. Undo gives its colours back.").to_string());
    }
}

/// Asks for files: the main drawing, or those laid on it.
fn choose_files(app: &mut PdfCraftApp, main: bool) {
    let request = if main { PickRequest::open("overlay.main") } else { PickRequest::open_many("overlay.parts") };
    app.pick_file(request.filter("PDF", &["pdf"]), None, move |app, _, picked| {
        let drawings: Vec<Drawing> = match picked {
            #[cfg(not(target_arch = "wasm32"))]
            Picked::Paths(paths) => files(paths),
            Picked::Contents(files) => files
                .into_iter()
                .map(|(name, bytes)| Drawing { file: PlanFile::Bytes(name.clone(), std::sync::Arc::new(bytes)), name, page: 0 })
                .collect(),
            _ => return,
        };
        take_files(app, main, drawings);
    });
}

/// The drawings in `paths`, by name.
#[cfg(not(target_arch = "wasm32"))]
pub fn files(mut paths: Vec<std::path::PathBuf>) -> Vec<Drawing> {
    paths.sort();
    let name = |p: &std::path::Path| p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned());
    paths.into_iter().map(|p| Drawing { name: name(&p), file: PlanFile::Path(p), page: 0 }).collect()
}

/// Uses the files that were chosen.
pub fn take_files(app: &mut PdfCraftApp, main: bool, drawings: Vec<Drawing>) {
    if !main {
        app.overlay.add(drawings);
    } else if let Some(drawing) = drawings.into_iter().next() {
        set_main(app, drawing);
    }
}

fn set_main(app: &mut PdfCraftApp, drawing: Drawing) {
    app.overlay.parts.retain(|p| p.drawing != drawing);
    for part in &mut app.overlay.parts {
        part.outcome = None;
    }
    app.overlay.main = Some(drawing);
}

/// What the panel asks for.
enum Ask {
    Pick(Which),
    Recolour(usize),
    Colour(usize, Rgb),
    Picker(usize, craft::ui::runtime::requests::ColorRequest),
    Files(bool),
    Main(Drawing),
    AddOpen,
    Remove(usize),
    Clear,
    Make,
}

/// The tool's panel.
pub(crate) fn panel(app: &mut PdfCraftApp, ui: &mut egui::Ui) {
    forget_closed(app);
    let mut ask = None;
    Section::fixed(tl!("Main drawing").to_string()).show(ui, |ui, _| main_rows(app, ui, &mut ask));
    let on_top = match app.overlay.parts.len() {
        0 => tl!("Drawings on top").to_string(),
        n => crate::i18n::fmt(tl!("Drawings on top: {n}"), &[("n", &n.to_string())]),
    };
    Section::fixed(on_top).show(ui, |ui, _| add_rows(app, ui, &mut ask));
    Section::fixed(tl!("Line up by").to_string()).show(ui, |ui, _| method_rows(app, ui, &mut ask));
    // Last, as it can be long.
    if !app.overlay.parts.is_empty() {
        Section::fixed(tl!("List").to_string()).show(ui, |ui, _| part_rows(app, ui, &mut ask));
    }
    let ctx = ui.ctx().clone();
    match ask {
        Some(Ask::Pick(which)) => pick(app, &ctx, which),
        Some(Ask::Recolour(i)) => recolour(app, &ctx, app.overlay.choices.colours[i]),
        Some(Ask::Colour(i, colour)) => app.overlay.choices.colours[i] = colour,
        Some(Ask::Picker(i, request)) => {
            app.open_colour_picker(crate::colour_picker::PickerHost::App, request, move |app: &mut PdfCraftApp, _: &egui::Context, picked: Srgba| {
                app.overlay.choices.colours[i] = colours::to_rgb(picked);
            });
        }
        Some(Ask::Files(main)) => choose_files(app, main),
        Some(Ask::Main(drawing)) => set_main(app, drawing),
        Some(Ask::AddOpen) => {
            let open = open_drawings(app);
            app.overlay.add(open);
        }
        Some(Ask::Remove(i)) => {
            app.overlay.parts.remove(i);
        }
        Some(Ask::Clear) => app.overlay.parts.clear(),
        Some(Ask::Make) => make(app, &ctx),
        None => {}
    }
}

/// The main drawing: which file and page, and its colour.
fn main_rows(app: &PdfCraftApp, ui: &mut egui::Ui, ask: &mut Option<Ask>) {
    let main = app.overlay.main.as_ref();
    // The open documents, and the file it is when that isn't open.
    let mut files: Vec<Entry<String>> =
        app.views.iter().filter_map(|v| app.session.get(v.id).map(|d| Entry::new(v.id.0.to_string(), d.name.clone()))).collect();
    if let Some(main) = main.filter(|m| m.doc().is_none()) {
        files.push(Entry::new("file".to_owned(), main.name.clone()));
    }
    let was = main.map(|m| m.doc().map_or_else(|| "file".to_owned(), |id| id.0.to_string())).unwrap_or_default();
    let mut chosen = was.clone();
    if !files.is_empty() {
        Field::new(tl!("File")).id_salt("overlay-main").show(ui, |ui, _| {
            Select::new(tl!("File"), Bind::bound(&mut chosen), &files).show(ui);
        });
    }
    if chosen != was
        && let Some(view) = app.views.iter().find(|v| v.id.0.to_string() == chosen)
        && let Some(doc) = app.session.get(view.id)
    {
        *ask = Some(Ask::Main(Drawing { file: PlanFile::Open(view.id), name: doc.name.clone(), page: view.current() }));
    }
    if let Some((main, count)) = main.and_then(|m| Some((m, app.session.get(m.doc()?)?.info.pages.len()))).filter(|(_, count)| *count > 1) {
        let mut number = Some((main.page + 1) as f64);
        Field::new(tl!("Page")).id_salt("overlay-main-page").show(ui, |ui, _| {
            NumberField::new(tl!("Page"), Bind::bound(&mut number)).range(1.0..=count as f64).step(1.0).show(ui);
        });
        let page = number.map_or(main.page, |n| (n.round().max(1.0) as usize - 1).min(count - 1));
        if page != main.page {
            *ask = Some(Ask::Main(Drawing { page, ..main.clone() }));
        }
    }
    Row::new().show(ui, |ui, _| {
        colour(app, ui, 0, ask);
        if Button::new(tl!("Choose file…")).id_salt("overlay-main-file").show(ui).clicked() {
            *ask = Some(Ask::Files(true));
        }
    });
    recolour_row(app, ui, 0, ask);
}

/// The colour of the main drawing (0) or of those on it (1).
fn colour(app: &PdfCraftApp, ui: &mut egui::Ui, i: usize, ask: &mut Option<Ask>) {
    let now = app.overlay.choices.colours[i];
    comments::popover_from(
        ui,
        tl!("Colour"),
        |ui| Swatch::new(tl!("Colour").to_string(), colours::to_srgba(now)).show(ui).response,
        |ui| {
            let out = comments::palette(ui, tl!("Colour"), Some(now), ["overlay.colour-1", "overlay.colour-2"][i], &app.recent_colours);
            let done = out.picked.is_some();
            if let Some(picked) = out.picked {
                *ask = Some(Ask::Colour(i, picked));
            } else if let Some(request) = out.request {
                *ask = Some(Ask::Picker(i, request));
            }
            done
        },
    );
}

/// Drawing the page on screen in one of the colours, when it is the drawing the colour is for.
fn recolour_row(app: &PdfCraftApp, ui: &mut egui::Ui, i: usize, ask: &mut Option<Ask>) {
    let Some((index, id)) = app.active_ids() else { return };
    let page = app.views[index].current();
    let shown = |d: &Drawing| d.doc() == Some(id) && d.page == page;
    let is_it = if i == 0 { app.overlay.main.as_ref().is_some_and(shown) } else { app.overlay.parts.iter().any(|p| shown(&p.drawing)) };
    let can = is_it && app.session.get(id).is_some_and(|d| d.allows_modification());
    if can && Button::new(tl!("Colour only this drawing")).id_salt(("overlay-recolour", i)).show(ui).clicked() {
        *ask = Some(Ask::Recolour(i));
    }
}

/// `names` as they fit a row: what they all begin with left out, and the end kept, where the parts of
/// a set differ.
fn short_names(names: &[String]) -> Vec<String> {
    let stems: Vec<&str> = names.iter().map(|n| n.strip_suffix(".pdf").or(n.strip_suffix(".PDF")).unwrap_or(n)).collect();
    let shared = match stems.split_first() {
        Some((first, rest)) if !rest.is_empty() => {
            rest.iter().fold(first.chars().count(), |most, name| first.chars().zip(name.chars()).take_while(|(a, b)| a == b).count().min(most))
        }
        _ => 0,
    };
    stems
        .iter()
        .map(|stem| {
            let all: Vec<char> = stem.chars().collect();
            let from = if all.len() > NAME { shared.min(all.len().saturating_sub(4)) } else { 0 };
            let rest = &all[from..];
            if rest.len() <= NAME {
                let dots = if from > 0 { "…" } else { "" };
                return format!("{dots}{}", rest.iter().collect::<String>());
            }
            // Both ends of what is left.
            let half = (NAME - 1) / 2;
            let (start, end) = (&rest[..half], &rest[rest.len() - half..]);
            format!("{}…{}", start.iter().collect::<String>(), end.iter().collect::<String>())
        })
        .collect()
}

/// The drawings laid on the main one, each with how it went.
fn part_rows(app: &PdfCraftApp, ui: &mut egui::Ui, ask: &mut Option<Ask>) {
    let state = &app.overlay;
    let names: Vec<String> = state
        .parts
        .iter()
        .map(|p| {
            let pages = p.drawing.doc().and_then(|id| app.session.get(id)).map_or(1, |d| d.info.pages.len());
            let stem = p.drawing.name.trim_end_matches(".pdf");
            if pages > 1 { format!("{stem} p{}", p.drawing.page + 1) } else { p.drawing.name.clone() }
        })
        .collect();
    for (i, (part, name)) in state.parts.iter().zip(short_names(&names)).enumerate() {
        Row::new().id_salt(("overlay-part", i)).show(ui, |ui, _| {
            if IconButton::new(IconId::new("close")).id_salt(("overlay-remove", i)).label(tl!("Remove")).show(ui).clicked() {
                *ask = Some(Ask::Remove(i));
            }
            let mark = match &part.outcome {
                Some(Ok(_)) => "✓ ",
                Some(Err(_)) => "✗ ",
                None => "",
            };
            let picked = if state.points_of(Which::Part(i)).is_some() { " (2 points)" } else { "" };
            Text::new(format!("{mark}{name}{picked}")).show(ui);
            if needs_points(state, Which::Part(i)) && Button::new(tl!("Pick")).id_salt(("overlay-pick", i)).show(ui).clicked() {
                *ask = Some(Ask::Pick(if state.points_of(Which::Main).is_none() { Which::Main } else { Which::Part(i) }));
            }
        });
    }
}

/// The colour of the drawings on top, and what adds more.
fn add_rows(app: &PdfCraftApp, ui: &mut egui::Ui, ask: &mut Option<Ask>) {
    Row::new().show(ui, |ui, _| {
        colour(app, ui, 1, ask);
        if Button::new(tl!("Add files…")).show(ui).clicked() {
            *ask = Some(Ask::Files(false));
        }
    });
    Row::new().show(ui, |ui, _| {
        if !app.views.is_empty() && Button::new(tl!("Add open files")).show(ui).clicked() {
            *ask = Some(Ask::AddOpen);
        }
        if !app.overlay.parts.is_empty() && Button::new(tl!("Clear")).id_salt("overlay-clear").show(ui).clicked() {
            *ask = Some(Ask::Clear);
        }
    });
    recolour_row(app, ui, 1, ask);
}

/// How they are lined up, and making the overlay.
fn method_rows(app: &mut PdfCraftApp, ui: &mut egui::Ui, ask: &mut Option<Ask>) {
    let state = &mut app.overlay;
    let methods = [
        Entry::new(Method::Labels, tl!("Grid labels").to_string()),
        Entry::new(Method::Points, tl!("2 grid points").to_string()),
        Entry::new(Method::Corners, tl!("Corners").to_string()),
    ];
    Segmented::new(tl!("Line up by").to_string(), Bind::bound(&mut state.choices.method), &methods).show(ui);
    let how = match state.choices.method {
        Method::Labels => tl!("Finds the grid letters and numbers by itself, at any scale and turn. Needs drawings whose text can be selected."),
        Method::Points => {
            tl!("Pick the same two grid crossings on every drawing, in the same order and far apart. Clicks snap to where grid lines cross.")
        }
        Method::Corners => tl!("For drawings of one size and scale: top-left corner on top-left corner."),
    };
    Notice::new(Tone::Neutral, how).show(ui);
    if state.choices.method == Method::Labels {
        Checkbox::new(Bind::bound(&mut state.choices.crop)).label(tl!("Leave out title blocks").to_string()).show(ui);
    }
    if state.choices.method == Method::Points {
        let label = if state.points_of(Which::Main).is_some() { tl!("Main drawing: 2 points ✓ (again)") } else { tl!("Pick 2 grid points") };
        if Button::new(label).id_salt("overlay-pick-main").enabled(state.main.is_some()).show(ui).clicked() {
            *ask = Some(Ask::Pick(Which::Main));
        }
    }
    if let Some(which) = state.picking {
        let name = state.drawing(which).map(|d| short_names(std::slice::from_ref(&d.name)).concat()).unwrap_or_default();
        let what = crate::i18n::fmt(tl!("{name}: click grid point 1, then grid point 2. Escape stops."), &[("name", &name)]);
        Notice::new(Tone::Info, what).show(ui);
    }
    let label = if state.busy {
        let (n, all) = (state.reads.done().to_string(), (state.making.len() + 1).to_string());
        crate::i18n::fmt(tl!("Making the overlay… {n} of {all}"), &[("n", &n), ("all", &all)])
    } else {
        tl!("Make overlay").to_string()
    };
    if Button::new(label).id_salt("overlay-make").enabled(state.ready()).show(ui).clicked() {
        *ask = Some(Ask::Make);
    }
    if let Some(error) = &state.error {
        Notice::new(Tone::Bad, error.clone()).show(ui);
    }
    let failed = state.parts.iter().filter(|p| matches!(p.outcome, Some(Err(_)))).count();
    if failed > 0 && !state.busy {
        let what =
            crate::i18n::fmt(tl!("{n} not placed (✗). Pick 2 grid points on them, then make the overlay again."), &[("n", &failed.to_string())]);
        Notice::new(Tone::Warn, what).show(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_names_of_a_set_show_where_they_differ() {
        let names: Vec<String> =
            [1, 14].iter().map(|n| format!("AB-CD-EFG-X1-{n:04}-SECOND LEVEL (NW)-GENERAL LAYOUT PLAN-PART {n} OF 26.pdf")).collect();
        assert_eq!(short_names(&names), ["…01-SECOND LE…PART 1 OF 26", "…14-SECOND LE…ART 14 OF 26"].map(|s| s.trim_start_matches('…')));
        assert_eq!(short_names(&["Plan A.pdf".into(), "Plan B.pdf".into()]), ["Plan A", "Plan B"]);
        assert_eq!(short_names(&["One.pdf".into()]), ["One"]);
        assert!(short_names(&[]).is_empty());
    }

    #[test]
    fn choices_are_remembered_and_damaged_ones_are_not() {
        let mut state = OverlayState::default();
        assert!(state.to_pref().is_none(), "nothing to write for the usual ones");
        state.choices = Choices { colours: [[0.0; 3], [1.0; 3]], method: Method::Points, crop: false };
        let mut again = OverlayState::default();
        again.apply_pref(state.to_pref().expect("choices"));
        assert_eq!(again.choices, state.choices);
        again.apply_pref(serde_json::json!({"method": "Magic"}));
        assert_eq!(again.choices, Choices::default());
    }
}
