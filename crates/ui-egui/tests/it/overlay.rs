//! Overlay drawings in the real shell (egui_kittest): the panel, parts straight from disk, picking the
//! same two points on each drawing, and the overlay that opens.

use crate::support::AppHarness as _;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use pdfcraft_engine::Session;
use pdfcraft_ui_egui::overlay_ui::{Method, Which, files, take_files};
use pdfcraft_ui_egui::{PdfCraftApp, QuickTool};

fn harness(open: Vec<(&'static str, Vec<u8>)>) -> Harness<'static, PdfCraftApp> {
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 1000.0)).build_eframe(move |cc| {
        crate::support::install_runtime(&cc.egui_ctx);
        let mut app = crate::control::new_app();
        app.set_option(&egui::Context::default(), "language", "en").unwrap();
        for (name, bytes) in &open {
            app.open_bytes(&egui::Context::default(), name, None, bytes.clone()).unwrap();
        }
        app.active = Some(0);
        app
    });
    h.run_steps(4);
    h
}

fn open_two() -> Harness<'static, PdfCraftApp> {
    let s = Session::new();
    let [a, b] = [[400.0, 300.0], [800.0, 600.0]].map(|[w, h]| s.create_blank(w, h, 1).unwrap().to_vec());
    harness(vec![("a.pdf", a), ("b.pdf", b)])
}

/// A plan with the grid lines `numbers` and `letters` of one building, `scale` points to its unit.
fn grid_plan(numbers: std::ops::Range<usize>, letters: std::ops::Range<usize>, scale: f64) -> Vec<u8> {
    const X: [f64; 7] = [0.0, 60.0, 144.0, 228.0, 348.0, 432.0, 490.0];
    const Y: [f64; 6] = [0.0, 84.0, 168.0, 228.0, 312.0, 380.0];
    let at = |v: f64, from: f64| 60.0 + (v - from) * scale;
    let (left, below) = (X[numbers.start], Y[letters.start]);
    let mut content = String::from("BT /F 10 Tf ");
    for i in numbers {
        content += &format!("1 0 0 1 {} 30 Tm ({}) Tj ", at(X[i], left) - 3.0, i + 1);
    }
    for i in letters {
        content += &format!("1 0 0 1 20 {} Tm ({}) Tj ", at(Y[i], below) - 3.5, ["A", "B", "C", "D", "E", "F"][i]);
    }
    content += "ET";
    let objects = [
        "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
        "<</Type/Pages/Kids[3 0 R]/Count 1>>".to_owned(),
        "<</Type/Page/Parent 2 0 R/MediaBox[0 0 700 600]/Contents 4 0 R/Resources<</Font<</F 5 0 R>>>>>>".to_owned(),
        format!("<</Length {}>>stream\n{content}\nendstream", content.len()),
        "<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_owned(),
    ];
    let mut out = String::from("%PDF-1.4\n");
    let mut places = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        places.push(out.len());
        out += &format!("{} 0 obj{object}endobj\n", i + 1);
    }
    let start = out.len();
    out += "xref\n0 6\n0000000000 65535 f \n";
    for place in places {
        out += &format!("{place:010} 00000 n \n");
    }
    out += &format!("trailer<</Size 6/Root 1 0 R>>\nstartxref\n{start}\n%%EOF");
    out.into_bytes()
}

/// Click the page on screen at these parts of its width and height.
fn click_page(h: &mut Harness<'static, PdfCraftApp>, x: f32, y: f32) {
    let active = h.state().active.expect("a drawing is on screen");
    let page = h.state().views[active].page_screen_rect(0).expect("on screen");
    let at = page.lerp_inside(egui::vec2(x, y));
    h.hover_at(at);
    h.run_steps(1);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton { pos: at, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE });
        h.run_steps(1);
    }
    h.run_steps(2);
}

fn click(h: &mut Harness<'static, PdfCraftApp>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(3);
}

#[test]
fn part_plans_from_disk_fall_in_their_places_and_the_choices_stay() {
    let dir = tempfile::tempdir().unwrap();
    let parts = [
        ("part 1.pdf", grid_plan(0..4, 0..4, 1.4)),
        ("part 2.pdf", grid_plan(3..7, 2..6, 1.4)),
        ("notes.pdf", { Session::new().create_blank(300.0, 300.0, 1).unwrap().to_vec() }),
    ];
    let paths: Vec<_> = parts
        .iter()
        .map(|(name, bytes)| {
            let path = dir.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        })
        .collect();
    let mut h = harness(vec![("overall.pdf", grid_plan(0..7, 0..6, 1.0))]);
    assert!(h.execute("overlay.drawings"));
    h.run_steps(3);
    let main = h.state().overlay.main.clone().expect("the drawing on screen");
    assert_eq!((main.name.as_str(), h.state().overlay.parts.len()), ("overall.pdf", 0));
    take_files(h.state_mut(), false, files(paths.clone()));
    // The same files again change nothing.
    take_files(h.state_mut(), false, files(paths));
    assert_eq!(h.state().overlay.parts.len(), 3);
    h.run_steps(3);
    for views in [2, 3] {
        click(&mut h, "Make overlay");
        crate::support::wait_until(&mut h, "the overlay", |app| app.views.len() == views);
        let said = crate::support::shown_notice(&h).expect("it says how it went");
        assert!(said.contains("2 of 3"), "{said}");
        let app = h.state();
        let went: Vec<bool> = app.overlay.parts.iter().map(|p| p.outcome.as_ref().is_some_and(Result::is_ok)).collect();
        assert_eq!(went, [false, true, true], "the notes have no grid");
        assert_eq!(app.overlay.main, Some(main.clone()), "ready for the next");
        let (_, id) = app.active_ids().expect("the overlay is on screen");
        let info = &app.session.get(id).unwrap().info;
        assert_eq!(info.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), ["overall.pdf", "part 1.pdf", "part 2.pdf"]);
    }
}

#[test]
fn two_points_on_each_drawing_make_an_overlay() {
    let mut h = open_two();
    assert!(h.execute("overlay.drawings"));
    h.run_steps(3);
    let ids = [0, 1].map(|i| h.state().views[i].id);
    let state = &h.state().overlay;
    assert_eq!(state.main.as_ref().map(|m| m.file.clone()), Some(pdfcraft_engine::plan_overlay::PlanFile::Open(ids[0])));
    assert_eq!(state.parts.len(), 1, "the other open drawing");
    click(&mut h, "2 grid points");
    click(&mut h, "Pick 2 grid points");
    assert_eq!(h.state().overlay.picking, Some(Which::Main));
    click_page(&mut h, 0.25, 0.25);
    click_page(&mut h, 0.75, 0.75);
    // On to the second drawing by itself.
    assert_eq!((h.state().overlay.picking, h.state().active), (Some(Which::Part(0)), Some(1)));
    click_page(&mut h, 0.25, 0.25);
    click_page(&mut h, 0.75, 0.75);
    assert_eq!((h.state().overlay.picking, h.state().quick_tool), (None, QuickTool::Select));
    assert_eq!(h.state().overlay.points.len(), 2);
    click(&mut h, "Make overlay");
    crate::support::wait_until(&mut h, "the overlay", |app| app.views.len() == 3);
    let app = h.state();
    let (index, id) = app.active_ids().expect("the overlay is on screen");
    assert_eq!(index, 2);
    let doc = app.session.get(id).unwrap();
    assert_eq!(doc.name, "Overlay - a.pdf");
    assert_eq!((doc.info.pages[0].width, doc.info.pages[0].height), (400.0, 300.0), "as large as the main drawing");
    let said = crate::support::shown_notice(&h).expect("it says how");
    assert!(["0.499", "0.500", "0.501"].iter().any(|scale| said.contains(scale)), "{said}");
}

#[test]
fn a_drawing_whose_grid_is_not_found_can_be_picked_and_escape_stops() {
    let mut h = open_two();
    assert!(h.execute("overlay.drawings"));
    h.run_steps(3);
    assert_eq!(h.state().overlay.choices.method, Method::Labels);
    click(&mut h, "Make overlay");
    crate::support::wait_until(&mut h, "why not", |app| app.overlay.error.is_some());
    assert_eq!(h.state().views.len(), 2);
    h.run_steps(3);
    click(&mut h, "Pick");
    assert_eq!(h.state().overlay.picking, Some(Which::Main));
    for _ in 0..2 {
        h.key_press(egui::Key::Escape);
        h.run_steps(2);
    }
    assert_eq!((h.state().overlay.picking, h.state().quick_tool), (None, QuickTool::Select));
}
