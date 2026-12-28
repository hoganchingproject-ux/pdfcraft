//! Pages drawn with extra threads: the same pixels as without, also past the rasterizer's coverage,
//! and nothing a page does on them ends the process.

use super::*;

/// A page of `count` short strokes, curves and fills under a clip that cuts some of them, with a
/// blended form over every hundredth.
pub(super) fn many_paths(count: usize) -> Vec<u8> {
    use std::fmt::Write as _;
    let mut content = String::from("q 100 20 m 180 100 l 100 180 l 20 100 l h W n\n");
    for i in 0..count {
        let (x, y) = ((i * 37 % 1900) as f32 / 10.0, (i * 53 % 1870) as f32 / 10.0);
        let (r, g) = ((i % 7) as f32 / 7.0, (i % 11) as f32 / 11.0);
        let _ = match i % 3 {
            0 => writeln!(content, "{r:.2} {g:.2} 0.4 RG 0.7 w {x} {y} m {} {} l S", x + 9.0, y + 5.0),
            1 => writeln!(content, "{g:.2} {r:.2} 0.8 RG 1.3 w {x} {y} m {x} {} {} {y} {} {} c S", y + 9.0, x + 9.0, x + 8.0, y + 8.0),
            _ => writeln!(content, "{r:.2} 0.5 {g:.2} rg {x} {y} m {} {y} l {x} {} l h f", x + 6.0, y + 6.0),
        };
        if i % 100 == 0 {
            let _ = writeln!(content, "q /G gs /F Do Q");
        }
    }
    content.push_str("Q\n");
    let form = "0 0.6 0.2 rg 60 60 80 80 re f";
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /XObject << /F 5 0 R >> /ExtGState << /G << /ca 0.05 /BM /Multiply >> >> >> >>".into(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!("<< /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Group << /S /Transparency >> /Length {} >>\nstream\n{form}\nendstream", form.len()),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
    out
}

/// Page 1 with `threads` extra threads, and how often it said content was left out.
fn render_with(pdf: &Pdf, threads: u16, max_coverage: Option<usize>) -> (Vec<u8>, u64) {
    let truncated = Arc::new(AtomicU64::new(0));
    let seen = truncated.clone();
    let settings = InterpreterSettings {
        warning_sink: Arc::new(move |w| {
            if matches!(w, InterpreterWarning::ContentTruncated) {
                seen.fetch_add(1, Ordering::Relaxed);
            }
        }),
        ..Default::default()
    };
    let options = RasterOptions { scale: [2.0, 2.0], background: [255; 4], max_coverage, threads, ..Default::default() };
    let raster = shared_raster::render(&pdf.pages()[0], &RenderCache::new(), &settings, &options).unwrap();
    (raster.bytes().to_vec(), truncated.load(Ordering::Relaxed))
}

#[test]
fn extra_threads_draw_the_same_pixels() {
    // Few paths stay on the calling thread; many start the threads.
    for count in [50, 30_000] {
        let pdf = Pdf::new(Arc::new(many_paths(count))).unwrap();
        let (alone, _) = render_with(&pdf, 0, None);
        assert!(alone.as_chunks::<4>().0.iter().any(|p| *p != [255; 4]), "the page draws something");
        for threads in [1, 2, 3] {
            assert!(render_with(&pdf, threads, None) == (alone.clone(), 0), "{count} paths differ with {threads} threads");
        }
    }
}

#[test]
fn a_page_past_its_coverage_is_the_same_with_extra_threads() {
    let pdf = Pdf::new(Arc::new(many_paths(30_000))).unwrap();
    let limit = Some(1_500_000);
    let (alone, warned) = render_with(&pdf, 0, limit);
    assert_eq!(warned, 1, "the page is past its coverage");
    assert!(alone != render_with(&pdf, 0, None).0, "and content is left out");
    assert!(render_with(&pdf, 2, limit) == (alone, 1), "with threads the page keeps the same content and says so once");
}

/// A render that unwinds drops its scene with paths still queued. The threads drawing them must not
/// panic: outside the pool's guards that aborts the process, and this test with it.
#[test]
fn a_scene_dropped_with_paths_queued_ends_quietly() {
    use hayro::vello_cpu::kurbo::{Circle, Shape};
    use hayro::vello_cpu::{RenderContext, RenderSettings};

    let circle = Circle::new((200.0, 200.0), 150.0).to_path(0.01);
    for _ in 0..20 {
        let mut ctx = RenderContext::new_with(400, 400, RenderSettings { num_threads: 2, ..Default::default() });
        for _ in 0..5_000 {
            ctx.fill_path(&circle);
        }
        drop(ctx);
    }
}
