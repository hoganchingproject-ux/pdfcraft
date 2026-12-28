//! A page drawn from its recording is the page drawn from its content, at any scale and tile, and
//! the pool's workers read a heavy page once however the view moves meanwhile.

use super::threads::many_paths;
use super::*;

const WHOLE: shared_raster::Recorded<'static> = shared_raster::Recorded { part: shared_raster::RecordedPart::Whole, stop: &|| false };

/// A page painting `content`, with a form `/F` in a blended group, images `/I` (with a soft
/// mask) and `/S` (a stencil), patterns `/P` (coloured), `/L` (uncoloured) and `/G` (a gradient), a font `/T`, a Type 3 font `/U`
/// and graphics states `/Mul` (Multiply) and `/Half` (50 %).
fn page_of(content: &str, page_extra: &str) -> Vec<u8> {
    let form = "0.2 0.4 1 rg 0 0 60 60 re f 1 0 0 RG 3 w 10 10 m 50 45 l S";
    let glyph = "1000 0 0 0 800 800 d1 0 0 800 800 re f";
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] {page_extra} /Contents 4 0 R /Resources << /XObject << /F 5 0 R /I 9 0 R /S 11 0 R /J 16 0 R /K 17 0 R >> \
             /Pattern << /P 12 0 R /L 13 0 R /G 14 0 R >> /Shading << /R 15 0 R >> /ColorSpace << /U [/Pattern /DeviceRGB] >> \
             /ExtGState << /Mul << /BM /Multiply >> /Half << /ca 0.5 /CA 0.5 >> >> /Font << /T 6 0 R /U 7 0 R >> >> >>"
        ),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 55 60] /Matrix [1 0.2 0 1 20 30] /Group << /S /Transparency /I true >> /Length {} >>\nstream\n{form}\nendstream",
            form.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] /FontMatrix [0.001 0 0 0.001 0 0] /FirstChar 97 /LastChar 97 /Widths [1000] \
         /Encoding << /Type /Encoding /Differences [97 /a] >> /CharProcs << /a 8 0 R >> >>"
            .into(),
        format!("<< /Length {} >>\nstream\n{glyph}\nendstream", glyph.len()),
        image("/ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 10 0 R", 6, 4, (0..72).map(|i| (i * 37 % 256) as u8)),
        image("/ColorSpace /DeviceGray /BitsPerComponent 8", 3, 2, [255, 200, 90, 0, 255, 128].into_iter()),
        image("/ImageMask true /BitsPerComponent 1", 8, 8, [0x81, 0x42, 0x24, 0x18, 0x18, 0x24, 0x42, 0x81].into_iter()),
        cell("/PaintType 1", "1 0 0 RG 1 w 0 0 m 8 8 l S 0 0 1 rg 5 1 2 2 re f"),
        cell("/PaintType 2 /Matrix [0.7 0.7 -0.7 0.7 0 0]", "0.8 w 0 4 m 8 4 l S"),
        "<< /Type /Pattern /PatternType 2 /Shading 15 0 R /Matrix [1 0 0 1 40 0] >>".into(),
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 150 90] /Extend [true false] \
         /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0.2 0] /C1 [0 0.3 1] /N 1 >> >>"
            .into(),
        image("/ColorSpace /DeviceGray /BitsPerComponent 8", 2, 2, [0, 90, 90, 0].into_iter()),
        image("/ColorSpace /DeviceGray /BitsPerComponent 8", 2, 2, [200, 10, 10, 200].into_iter()),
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

/// An image XObject of `samples`, in hexadecimal so that the page can be a string.
fn image(entries: &str, width: u32, height: u32, samples: impl Iterator<Item = u8>) -> String {
    let hex: String = samples.map(|b| format!("{b:02x}")).collect();
    format!(
        "<< /Type /XObject /Subtype /Image /Width {width} /Height {height} {entries} /Filter /ASCIIHexDecode /Length {} >>\nstream\n{hex}>\nendstream",
        hex.len() + 1
    )
}

fn cell(entries: &str, content: &str) -> String {
    format!(
        "<< /Type /Pattern /PatternType 1 {entries} /TilingType 1 /BBox [0 0 8 8] /XStep 8 /YStep 8 /Resources << >> /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
}

fn views() -> Vec<RasterOptions> {
    let mut views = Vec::new();
    for scale in [0.37_f32, 1.0, 2.666_667, 21.3] {
        for offset in [[0.0, 0.0], [131.0, 77.0], [40.0 * scale, 60.0 * scale]] {
            views.push(RasterOptions { scale: [scale; 2], size: Some([256, 192]), offset, background: [255; 4], ..Default::default() });
        }
    }
    views.push(RasterOptions { background: [255; 4], ..Default::default() });
    let reading = shared_raster::ColorReplacement { text: [230, 230, 200], background: [20, 20, 30], only_black: false, line_art: true };
    views.push(RasterOptions { background: [20, 20, 30, 255], color_replacement: Some(reading), ..Default::default() });
    views
}

#[test]
fn a_recording_draws_what_the_content_does() {
    let pages = [
        (
            "strokes, dashes, hairlines and curves",
            "0 w 5 5 m 290 190 l S 4 w [9 3] 2 d 1 J 1 j 20 180 m 90 20 150 190 280 40 c S [] 0 d 0.2 w 30 30 90 50 re S",
            "",
        ),
        ("fills with no area", "1 0 0 rg 20 50.3 200 0 re f 70.7 10 0 150 re f 0 0 1 rg 100 100 m 180 140 l h f", ""),
        (
            "nested clips, some around nothing",
            "q 50 50 120 90 re W n 0 1 0 rg 0 0 300 200 re f q 150 0 m 300 100 l 0 100 l h W* n 1 0 1 rg 0 0 300 200 re f Q q 0 0 5 5 re W n Q Q",
            "",
        ),
        (
            "fill and stroke in one, blended",
            "1 1 0 rg 0 0 300 100 re f /Mul gs 1 0 0 RG 0.6 0.9 1 rg 8 w 40 60 120 80 re B /Half gs 180 60 90 90 re B 0 1 0 rg 10 10 280 40 re f",
            "",
        ),
        ("a group, and paint after it", "/Half gs /F Do /Mul gs 0.5 g 30 40 80 60 re f /F Do 1 0 0 rg 150 20 40 40 re f", ""),
        ("text, Type 3 text and stroked text", "BT /T 40 Tf 20 120 Td (Plan) Tj 1 Tr 100 0 Td (A1) Tj 0 Tr /U 30 Tf -80 -60 Td (aa) Tj ET", ""),
        (
            "pictures, upright, turned and half clear",
            "q 90 0 0 60 20 20 cm /I Do Q q 40 30 -30 40 200 60 cm /I Do Q /Half gs q 50 0 0 50 120 120 cm /I Do Q",
            "",
        ),
        ("two pictures described alike, one twice", "q 60 0 0 60 20 20 cm /J Do Q q 60 0 0 60 100 20 cm /K Do Q q 60 0 0 60 180 20 cm /J Do Q", ""),
        ("stencils in a colour and in a pattern", "0 0.5 0 rg q 60 0 0 60 20 20 cm /S Do Q /Pattern cs /P scn q 90 0 0 90 120 60 cm /S Do Q", ""),
        (
            "hatches, as fills and strokes",
            "/Pattern cs /P scn 10 10 120 80 re f /U cs 0 0.6 0 /L scn 140 10 100 90 re f 0.8 0 0.8 /L scn 140 110 100 80 re f /Pattern CS /P SCN 12 w 20 120 m 120 180 l S",
            "",
        ),
        (
            "gradients in a path, a stroke and the clip",
            "/Pattern cs /G scn 10 10 120 80 re f /Half gs /Pattern CS /G SCN 9 w 20 110 m 280 190 l S q 180 20 90 70 re W n /R sh Q",
            "",
        ),
        ("a turned page with a crop box", "0 0 1 RG 6 w 0 0 m 300 200 l S 1 0 0 rg 90 90 80 40 re f", "/Rotate 90 /CropBox [40 30 260 170]"),
    ];
    for (name, content, extra) in pages {
        let pdf = Pdf::new(Arc::new(page_of(content, extra))).unwrap();
        let (page, cache, settings) = (&pdf.pages()[0], RenderCache::new(), InterpreterSettings::default());
        let recording = shared_raster::record(page, &cache, &settings, 1 << 20).unwrap().unwrap_or_else(|e| panic!("{name}: {e:?}"));
        for options in views() {
            let [w, h] = shared_raster::dimensions(page, &options).unwrap();
            let (mut read, mut played) = (vec![0u8; (w * h * 4) as usize], vec![0u8; (w * h * 4) as usize]);
            shared_raster::render_into(page, &cache, &settings, &options, &mut read).unwrap();
            shared_raster::render_recording_into(page, &recording, &WHOLE, &cache, &settings, &options, &mut played).unwrap();
            assert!(read == played, "{name}: differs at {options:?}");
        }
        // Put in a file and read again, it draws the same.
        let Some(bytes) = recording.content().to_bytes() else {
            assert!(name.starts_with("gradients"), "{name}: only a gradient can't be kept");
            continue;
        };
        let again = shared_raster::Layer::from_bytes(&bytes).unwrap_or_else(|| panic!("{name}: doesn't read back"));
        assert!(again.to_bytes().as_ref() == Some(&bytes), "{name}");
        let again = shared_raster::PageRecording::new(Arc::new(again), Arc::default());
        for options in views() {
            let [w, h] = shared_raster::dimensions(page, &options).unwrap();
            let draw = |recording| {
                let mut out = vec![0u8; (w * h * 4) as usize];
                shared_raster::render_recording_into(page, recording, &WHOLE, &cache, &settings, &options, &mut out).unwrap();
                out
            };
            assert!(draw(&recording) == draw(&again), "{name}: read back, it differs at {options:?}");
        }
        for cut in 0..bytes.len() {
            assert!(shared_raster::Layer::from_bytes(&bytes[..cut]).is_none(), "{name}: cut at {cut}");
        }
    }
}

/// Strips are drawn with an origin of their own, as tiles are, so a coordinate can round otherwise.
#[test]
fn strips_drawn_on_threads_join_without_a_seam() {
    let pdf = Pdf::new(Arc::new(many_paths(3_000))).unwrap();
    let (page, cache, settings) = (&pdf.pages()[0], RenderCache::new(), InterpreterSettings::default());
    let recording = shared_raster::record(page, &cache, &settings, 1 << 24).unwrap().unwrap();
    let draw = |threads| {
        let options = RasterOptions { scale: [3.0; 2], background: [255; 4], threads, ..Default::default() };
        let mut out = vec![0u8; 600 * 600 * 4];
        shared_raster::render_recording_into(page, &recording, &WHOLE, &cache, &settings, &options, &mut out).unwrap();
        out
    };
    let (alone, strips) = (draw(0), draw(3));
    let far = alone.iter().zip(&strips).filter(|(a, b)| a.abs_diff(**b) > 4).count();
    assert!(far * 10_000 < alone.len(), "{far} of {} values differ", alone.len());
}

#[test]
fn a_recording_past_its_size_is_given_up() {
    let pdf = Pdf::new(Arc::new(many_paths(3_000))).unwrap();
    let kept = |max| shared_raster::record(&pdf.pages()[0], &RenderCache::new(), &InterpreterSettings::default(), max).unwrap().map(|r| r.bytes());
    assert_eq!(kept(50_000), Err(shared_raster::NotRecorded::Size));
    assert!(kept(1 << 24).is_ok_and(|bytes| bytes > 50_000));
}

fn tile(scale: f32, x: u32) -> RenderRequest {
    RenderRequest { scale, tile: Some(Tile { x, y: 0, w: 256, h: 256 }), tag: u64::from(scale.to_bits()), ..Default::default() }
}

fn next_result(pool: &RenderPool) -> RenderedPage {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Some(page) = pool.try_recv() {
            return page;
        }
        assert!(std::time::Instant::now() < deadline, "no answer");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A zoom replaces every request while the page is still being read. If that stopped the read, a
/// view that keeps moving would start it over each time and never get a recording.
#[test]
fn zooming_does_not_stop_a_page_being_read() {
    let bytes = Arc::new(many_paths(40_000));
    let pool = RenderPool::new(bytes.clone(), 3, RenderConfig::default());
    for step in 1..=20_u8 {
        pool.set_queue(vec![tile(f32::from(step), 0), tile(f32::from(step), 256)]);
        std::thread::sleep(std::time::Duration::from_millis(3));
    }
    let last = tile(4.0, 256);
    pool.set_queue(vec![last]);
    let drawn = next_result(&pool);
    assert_eq!((drawn.request, &drawn.error), (last, &None));
    assert!(pool.shared.recordings.reads() == 1, "the page was read {} times", pool.shared.recordings.reads());
    let direct = PageRenderer::new(bytes, RenderConfig::default()).render(last);
    assert!(drawn.rgba[..] == direct.rgba[..], "the tile is the page's");
}

#[test]
fn leaving_a_page_stops_reading_it_and_coming_back_draws_it() {
    let pool = RenderPool::new(Arc::new(many_paths(200_000)), 1, RenderConfig::default());
    pool.set_queue(vec![tile(1.0, 0)]);
    while pool.shared.recordings.reads() == 0 {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    pool.set_queue(Vec::new());
    pool.set_queue(vec![tile(2.0, 0)]);
    let drawn = next_result(&pool);
    assert_eq!((drawn.request, drawn.error), (tile(2.0, 0), None));
    assert_eq!(pool.shared.recordings.reads(), 2, "the first read was given up");
}

/// A heavy page with a square comment at `x`, its content `paths` long.
fn commented(paths: usize, x: u32) -> Vec<u8> {
    let mut content = String::from("0.3 w ");
    for i in 0..paths {
        content.push_str(&format!("{} {} m {} {} l S\n", i * 7 % 300, i * 3 % 200, i * 11 % 300, i * 5 % 200));
    }
    let look = "1 0 0 rg 0 0 40 40 re f";
    let mut pdf = String::from_utf8(page_of(&content, "/Annots [18 0 R]")).unwrap();
    pdf.truncate(pdf.find("xref\n").unwrap());
    pdf.push_str(&format!("18 0 obj\n<< /Type /Annot /Subtype /Square /F 4 /Rect [{x} 50 {} 90] /AP << /N 19 0 R >> >>\nendobj\n", x + 40));
    pdf.push_str(&format!(
        "19 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 40 40] /Length {} >>\nstream\n{look}\nendstream\nendobj\n",
        look.len()
    ));
    pdf.push_str("trailer\n<< /Size 20 /Root 1 0 R >>\n%%EOF\n");
    pdf.into_bytes()
}

/// Moving a comment makes a new version of the document. Its page showed late when all of a heavy
/// drawing was read again for it.
#[test]
fn a_moved_comment_leaves_the_page_read() {
    let view = tile(1.5, 0);
    let draw = |pool: &RenderPool| {
        pool.set_queue(vec![view]);
        next_result(pool)
    };
    let pool = RenderPool::new(Arc::new(commented(40_000, 20)), 2, RenderConfig::default());
    let before = draw(&pool);
    assert_eq!((before.error.as_ref(), pool.shared.recordings.reads()), (None, 1));

    // The engine lets go of the old file first, with a pool that draws nothing.
    let moved = Arc::new(commented(40_000, 90));
    let between = pool.renewed_inline(Arc::new(Vec::new()), RenderConfig::default());
    drop(pool);
    let pool = between.renewed(moved.clone(), 2, RenderConfig::default());
    let after = draw(&pool);
    let direct = PageRenderer::new(moved, RenderConfig::default()).render(view);
    assert!(after.rgba[..] == direct.rgba[..], "the comment is where it was moved to");
    assert!(after.rgba[..] != before.rgba[..]);
    assert_eq!(pool.shared.recordings.reads(), 0, "the content was read already");

    let other = Arc::new(commented(39_999, 90));
    let pool = pool.renewed(other.clone(), 2, RenderConfig::default());
    let direct = PageRenderer::new(other, RenderConfig::default()).render(view);
    assert!(draw(&pool).rgba[..] == direct.rgba[..], "changed content is drawn");
    assert_eq!(pool.shared.recordings.reads(), 1, "changed content is read");
}

/// The window makes a renderer for each picture, on whatever thread is free, so they share what is
/// read of the page. Each read the whole page again before.
#[test]
fn renderers_of_a_document_share_what_one_read() {
    let bytes = Arc::new(commented(40_000, 20));
    let pool = RenderPool::new_inline(bytes.clone(), RenderConfig::default());
    let pages = pool.shared_pages();
    let views = [tile(0.5, 0), tile(1.0, 0), tile(2.0, 256), RenderRequest { scale: 0.2, ..Default::default() }];
    let draw = |view, pages: &crate::SharedPages| PageRenderer::new(bytes.clone(), RenderConfig::default()).render_shared(view, pages, &|| false);
    std::thread::scope(|threads| {
        let drawn = views.map(|view| {
            (
                view,
                threads.spawn({
                    let (draw, pages) = (&draw, &pages);
                    move || draw(view, pages)
                }),
            )
        });
        for (view, page) in drawn {
            let page = page.join().unwrap();
            let direct = PageRenderer::new(bytes.clone(), RenderConfig::default()).render(view);
            assert_eq!(page.error, None);
            assert!(page.rgba[..] == direct.rgba[..], "{view:?}");
        }
    });
    assert_eq!(pool.shared.recordings.reads(), 1);

    // Other settings read otherwise, and other bytes are another document.
    let hidden = RenderConfig { hide_comments: true, ..Default::default() };
    let direct = PageRenderer::new(bytes.clone(), hidden.clone()).render(tile(1.0, 0));
    let shared = PageRenderer::new(bytes.clone(), hidden).render_shared(tile(1.0, 0), &pool.shared_pages(), &|| false);
    assert!(shared.rgba[..] == direct.rgba[..]);
    let other = Arc::new(commented(40_000, 90));
    let direct = PageRenderer::new(other.clone(), RenderConfig::default()).render(tile(1.0, 0));
    let shared = PageRenderer::new(other, RenderConfig::default()).render_shared(tile(1.0, 0), &pool.shared_pages(), &|| false);
    assert!(shared.rgba[..] == direct.rgba[..]);
}

/// #9534: a moved comment is drawn over the picture of the page's content that is there already. It
/// has to look as it does on a page drawn from the start, also where it blends with the content.
#[test]
fn a_moved_comment_is_drawn_over_the_content_already_drawn() {
    let looks = ["1 0 0 rg 0 0 40 40 re f", "/G0 gs 1 1 0 rg 0 0 40 40 re f", "/G1 gs 0 0.4 1 RG 5.3 w 3.1 3.7 30 31 re B"];
    let commented = |look: &str, x: u32| {
        let pdf = String::from_utf8(commented(40_000, x)).unwrap();
        let form = pdf.find("19 0 obj").unwrap();
        let states = "/Resources << /ExtGState << /G0 << /BM /Multiply >> /G1 << /BM /Screen /ca 0.4 /CA 0.7 >> >> >>";
        let form = format!(
            "{}19 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 40 40] {states} /Length {} >>\nstream\n{look}\nendstream\nendobj\ntrailer\n<< /Size 20 /Root 1 0 R >>\n%%EOF\n",
            &pdf[..form],
            look.len()
        );
        Arc::new(form.into_bytes())
    };
    let dark =
        ReadingColors { params: Some(crate::ReadingParams { text: [230, 230, 230], background: [20, 24, 32], only_black: false, line_art: true }) };
    for (reading, look) in [(ReadingColors::default(), 0), (ReadingColors::default(), 1), (ReadingColors::default(), 2), (dark, 1)] {
        let config = RenderConfig { reading_colors: reading, ..Default::default() };
        let views = [tile(1.7, 0), tile(3.0, 256), RenderRequest { scale: 0.61, ..Default::default() }];
        let draw = |bytes: &Arc<Vec<u8>>, view, pages: &crate::SharedPages| {
            PageRenderer::new(bytes.clone(), config.clone()).render_shared(view, pages, &|| false)
        };
        let bytes = commented(looks[look], 20);
        let pool = RenderPool::new_inline(bytes.clone(), config.clone());
        for view in views {
            draw(&bytes, view, &pool.shared_pages());
        }
        let drawn = pool.shared.recordings.pictures.as_ref().unwrap().len();
        assert_eq!(drawn, views.len());
        for x in [90, 130] {
            let moved = commented(looks[look], x);
            let pool = pool.renewed_inline(moved.clone(), config.clone());
            for view in views {
                let direct = PageRenderer::new(moved.clone(), config.clone()).render(view);
                let shared = draw(&moved, view, &pool.shared_pages());
                assert_eq!((shared.error, shared.width), (None, direct.width));
                let differ = shared.rgba.iter().zip(&direct.rgba[..]).filter(|(a, b)| a != b).count();
                assert_eq!(differ, 0, "look {look} moved to {x} in {view:?}");
            }
            assert_eq!(pool.shared.recordings.pictures.as_ref().unwrap().len(), drawn, "the content was drawn already");
            assert_eq!(pool.shared.recordings.reads(), 0);
        }
    }
}

/// The text of a heavy page takes seconds to read, and moving a comment without any doesn't change it.
#[test]
fn a_moved_comment_leaves_the_text_read() {
    let commented = |look: &str, x: u32| {
        let pdf = String::from_utf8(commented(40_000, x)).unwrap();
        let form = pdf.find("19 0 obj").unwrap();
        let form = format!(
            "{}19 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 40 40] /Resources << /Font << /H 20 0 R >> >> /Length {} >>\nstream\n{look}\nendstream\nendobj\n20 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\ntrailer\n<< /Size 21 /Root 1 0 R >>\n%%EOF\n",
            &pdf[..form],
            look.len()
        );
        Arc::new(form.into_bytes())
    };
    let text = |bytes: &Arc<Vec<u8>>, pages: &crate::SharedPages| {
        let request = RenderRequest { kind: RequestKind::Text, scale: 1.0, ..Default::default() };
        PageRenderer::new(bytes.clone(), RenderConfig::default()).render_shared(request, pages, &|| false).text.unwrap()
    };
    let (plain, worded) = ("1 0 0 rg 0 0 40 40 re f", "BT /H 12 Tf 3 Tr 5 5 Td (note) Tj ET");
    let bytes = commented(plain, 20);
    let pool = RenderPool::new_inline(bytes.clone(), RenderConfig::default());
    let before = text(&bytes, &pool.shared_pages());
    let moved = commented(plain, 90);
    let pool = pool.renewed_inline(moved.clone(), RenderConfig::default());
    assert!(Arc::ptr_eq(&before, &text(&moved, &pool.shared_pages())));
    // A comment with words, also hidden ones, is part of the page's text.
    for x in [90, 130] {
        let noted = commented(worded, x);
        let pool = pool.renewed_inline(noted.clone(), RenderConfig::default());
        let read = text(&noted, &pool.shared_pages());
        assert!(!Arc::ptr_eq(&before, &read) && read.plain_text().contains("note"), "{}", read.plain_text());
    }
}

/// #623: a picture for a zoom level that the user has left must not keep a worker from the next one.
#[test]
fn a_picture_no_longer_wanted_ends_early() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let bytes = Arc::new(commented(40_000, 20));
    let pool = RenderPool::new_inline(bytes.clone(), RenderConfig::default());
    let view = RenderRequest { scale: 1.0, ..Default::default() };
    let whole = PageRenderer::new(bytes.clone(), RenderConfig::default()).render_shared(view, &pool.shared_pages(), &|| false);
    assert_eq!(whole.error, None);
    let asked = AtomicUsize::new(0);
    let stop = || asked.fetch_add(1, Ordering::SeqCst) >= 2;
    let other = RenderRequest { scale: 1.3, ..Default::default() };
    let left = PageRenderer::new(bytes, RenderConfig::default()).render_shared(other, &pool.shared_pages(), &stop);
    assert!(left.error.is_some());
    assert_eq!(pool.shared.recordings.pictures.as_ref().unwrap().len(), 1, "half a picture isn't kept");
}

/// A page of `forms` large forms, each drawn within a clip, one of them twice and one within another, with
/// paint, blending and text between them.
fn many_forms(forms: usize) -> Vec<u8> {
    use std::fmt::Write as _;
    let first = 6;
    let mut content = String::from("1 0 0 RG 3 w 0 0 m 200 200 l S\n");
    let mut names = String::new();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        String::new(),
        String::new(),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".into(),
    ];
    for form in 0..forms {
        let mut lines = String::from("0.4 w\n");
        for i in 0..9_000 {
            let (x, y) = ((i * (37 + form) % 1900) as f32 / 10.0, (i * 53 % 1870) as f32 / 10.0);
            let _ = writeln!(lines, "0.{} 0.{form} 0.5 RG {x} {y} m {} {} l S", i % 10, x + 7.0, y + 4.0);
        }
        if form == 0 {
            lines.push_str("/Mul gs 0 1 0 rg 40 40 60 60 re f\n");
        }
        let group = if form % 2 == 0 { "/Group << /S /Transparency /I true >>" } else { "" };
        // The last draws the first inside itself.
        let inner = if form + 1 == forms {
            lines.push_str("q 0.5 0 0 0.5 10 10 cm /F0 Do Q\n");
            format!("/XObject << /F0 {first} 0 R >>")
        } else {
            String::new()
        };
        objects.push(format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 190 190] {group} /Resources << /ExtGState << /Mul << /BM /Multiply >> >> {inner} >> /Length {} >>\nstream\n{lines}\nendstream",
            lines.len()
        ));
        let _ = write!(names, "/F{form} {} 0 R ", first + form);
        let _ = writeln!(
            content,
            "q {form} 0 180 {} re W n /Mul gs /F{form} Do Q 0 0 1 rg BT /T 20 Tf 10 {} Td (Plan {form}) Tj ET",
            150 + form,
            20 * form
        );
    }
    content.push_str("/Mul gs /F1 Do 1 1 0 rg 120 120 50 50 re f\n");
    objects[2] = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /XObject << {names} >> /Font << /T 5 0 R >> /ExtGState << /Mul << /BM /Multiply >> >> >> >>"
    );
    objects[3] = format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len());
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
    for o in offsets {
        out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
    out
}

/// Read by several at once, a page of large forms draws as when it is read by one.
#[test]
fn forms_read_side_by_side_draw_the_same() {
    let pdf = Pdf::new(Arc::new(many_forms(5))).unwrap();
    let (page, cache, settings) = (&pdf.pages()[0], RenderCache::new(), InterpreterSettings::default());
    let alone = Arc::new(shared_raster::record_layer(page, &cache, &settings, true, 1 << 26).unwrap().unwrap());
    let recording = |layer| shared_raster::PageRecording::new(layer, Arc::default());
    let draw = |layer: &Arc<shared_raster::Layer>, options: &RasterOptions| {
        let [w, h] = shared_raster::dimensions(page, options).unwrap();
        let mut out = vec![0u8; (w * h * 4) as usize];
        shared_raster::render_recording_into(page, &recording(layer.clone()), &WHOLE, &cache, &settings, options, &mut out).unwrap();
        out
    };
    for threads in [2, 4] {
        let together = Arc::new(shared_raster::record_layer_on(page, &settings, 1 << 26, threads).unwrap().unwrap());
        let kept = Arc::new(shared_raster::Layer::from_bytes(&together.to_bytes().unwrap()).unwrap());
        for options in views() {
            let expected = draw(&alone, &options);
            assert!(expected == draw(&together, &options), "{threads} threads differ at {options:?}");
            assert!(expected == draw(&kept, &options), "read back, {threads} threads differ at {options:?}");
        }
    }
    assert_eq!(shared_raster::record_layer_on(page, &settings, 1 << 16, 3).unwrap().err(), Some(shared_raster::NotRecorded::Size));
    let cancelled = InterpreterSettings { cancelled: Some(Arc::new(AtomicBool::new(true))), ..settings.clone() };
    assert_eq!(shared_raster::record_layer_on(page, &cancelled, 1 << 26, 3).unwrap().err(), Some(shared_raster::NotRecorded::Cancelled));
}
