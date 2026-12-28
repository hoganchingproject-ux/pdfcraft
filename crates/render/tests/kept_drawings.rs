//! What is kept of heavy drawings for the next time they are opened. A test binary of its own: the folder is one
//! for the whole process.

use pdfcraft_render::{
    PageRenderer, RenderConfig, RenderPool, RenderRequest, RenderedPage, clear_kept_drawings, keep_drawings_in, kept_drawings_size,
};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A page of `count` short lines, with one longer line to tell drawings apart, and an annotation at `note`.
fn drawing(count: u32, mark: u32, note: u32) -> Arc<Vec<u8>> {
    use std::fmt::Write as _;
    let mut state = 7u32;
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        f64::from(state >> 8) / f64::from(1u32 << 24)
    };
    let mut content = format!("2 w 0 0 m {mark} 1000 l S 0.3 w\n");
    for _ in 0..count {
        let (x, y) = (next() * 1500.0, next() * 1000.0);
        let _ = writeln!(content, "{x:.3} {y:.3} m {:.3} {:.3} l S", x + next() * 20.0, y + next() * 20.0);
    }
    let shape = "1 0 0 rg 0 0 100 100 re f";
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 1520 1020] /Contents 4 0 R /Annots [5 0 R] >>".to_owned(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Type /Annot /Subtype /Stamp /Rect [{note} 100 {} 200] /AP << /N 6 0 R >> >>", note + 100),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Length {} >>\nstream\n{shape}\nendstream", shape.len()),
    ];
    let mut pdf = b"%PDF-1.7\n".to_vec();
    let mut at = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        at.push(pdf.len());
        pdf.extend(format!("{} 0 obj\n{object}\nendobj\n", i + 1).bytes());
    }
    let table = pdf.len();
    pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    at.iter().for_each(|at| pdf.extend(format!("{at:010} 00000 n \n").bytes()));
    pdf.extend(format!("trailer << /Size {} /Root 1 0 R >>\nstartxref\n{table}\n%%EOF", objects.len() + 1).bytes());
    Arc::new(pdf)
}

/// The page as a document just opened shows it.
fn open(bytes: &Arc<Vec<u8>>) -> RenderedPage {
    let pool = RenderPool::new(bytes.clone(), 1, RenderConfig::default());
    let page = PageRenderer::new(bytes.clone(), RenderConfig::default()).render_shared(request(), &pool.shared_pages(), &|| false);
    assert_eq!(page.error, None);
    page
}

/// A picture of the page there at once, if one is kept.
fn kept(bytes: &Arc<Vec<u8>>) -> Option<RenderedPage> {
    let pool = RenderPool::new(bytes.clone(), 1, RenderConfig::default());
    PageRenderer::new(bytes.clone(), RenderConfig::default()).render_kept(request(), &pool.shared_pages(), &|| false)
}

fn request() -> RenderRequest {
    RenderRequest { scale: 0.8, ..RenderRequest::default() }
}

/// Files are written after the page has been shown.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

fn kept_whole(folder: &Path) -> bool {
    let names = names(folder);
    let has = |kind: &str| names.iter().any(|n| n.ends_with(kind));
    has(".drawing") && has(".picture") && !has(".part")
}

#[test]
fn a_heavy_drawing_is_there_at_once_the_next_time() {
    let folder = std::env::temp_dir().join(format!("pdfcraft-kept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    // Enough to take longer than what isn't worth keeping, on a fast machine too.
    let first = drawing(700_000, 1500, 200);

    // Nothing is kept unless a folder is named.
    let plain = open(&first);
    assert!(kept(&first).is_none() && !folder.exists());

    keep_drawings_in(Some(folder.clone()), 1 << 30);
    assert!(kept(&first).is_none());
    assert!(open(&first).rgba == plain.rgba);
    wait_for("the drawing is kept", || kept_whole(&folder));
    let size = kept_drawings_size(&folder);
    assert!(size > 0);

    // The next time it is there at once and the same, and drawn from what was read then.
    let again = kept(&first).expect("a picture");
    assert!(again.rgba == plain.rgba);
    assert!(open(&first).rgba == plain.rgba);

    // A comment moved elsewhere leaves the drawing as it was, and shows where it is now.
    let moved = kept(&drawing(700_000, 1500, 900)).expect("the same drawing");
    assert!(moved.rgba != plain.rgba);
    // Another drawing isn't taken for it.
    assert!(kept(&drawing(700_000, 1400, 200)).is_none());

    // A damaged file is no drawing: it goes, and the page is read again.
    for name in names(&folder) {
        let path = folder.join(name);
        let mut bytes = std::fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x40;
        std::fs::write(&path, bytes).unwrap();
    }
    assert!(kept(&first).is_none());
    assert!(open(&first).rgba == plain.rgba);
    wait_for("it is kept again", || kept_whole(&folder) && kept_drawings_size(&folder) == size);

    // Only our files are cleared.
    std::fs::write(folder.join("notes.txt"), "mine").unwrap();
    clear_kept_drawings(&folder).unwrap();
    assert_eq!(names(&folder), ["notes.txt"]);
    assert!(kept(&first).is_none());

    // No more is kept than allowed: a drawing larger than its share isn't at all.
    keep_drawings_in(Some(folder.clone()), 1 << 20);
    assert!(open(&first).error.is_none());
    std::thread::sleep(Duration::from_millis(500));
    wait_for("nothing is being written", || !names(&folder).iter().any(|n| n.ends_with(".part")));
    assert!(kept_drawings_size(&folder) <= 1 << 20);

    keep_drawings_in(None, 0);
    std::fs::remove_dir_all(&folder).unwrap();
}
