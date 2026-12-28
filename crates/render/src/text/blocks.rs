//! Lines of text put together as blocks, and the order the blocks are read in.
//!
//! What goes with what is decided by looking at a line or a block and those near it. A drawing has
//! thousands of blocks, one for each label, so those near are found by where they are ([`Shelves`]) rather
//! than by looking at all of them; the tests keep the plain way and compare.

use super::layout::union;
use std::collections::BTreeSet;

/// A line of text, as far as blocks are concerned.
#[derive(Clone, Copy)]
pub(super) struct Line {
    pub(super) bbox: [f32; 4],
    /// The height of its text.
    pub(super) h: f32,
    pub(super) barcode: bool,
}

/// Lines by their place among those given, from top to bottom, and the box around them.
pub(super) type Block = (Vec<usize>, [f32; 4]);

/// Whether the line `s` goes on the block `bb` that ends with `last`.
fn goes_on(s: &Line, last: &Line, bb: &[f32; 4]) -> bool {
    let vgap = s.bbox[1] - last.bbox[3];
    let overlap = s.bbox[2].min(bb[2]) - s.bbox[0].max(bb[0]);
    let minw = (s.bbox[2] - s.bbox[0]).min(bb[2] - bb[0]).max(1.0);
    vgap > -last.h * 0.5 && vgap < last.h.max(s.h) * 1.1 && overlap > minw * 0.3 && (last.h / s.h - 1.0).abs() < 0.6 && last.barcode == s.barcode
}

/// `v` as an integer that sorts as [`f64::total_cmp`] sorts `v`.
fn key(v: f64) -> i64 {
    let bits = v.to_bits() as i64;
    bits ^ (((bits >> 63) as u64) >> 1) as i64
}

/// Each line, from the top down, goes on the first block it can, or starts one.
pub(super) fn blocks(lines: &[Line]) -> Vec<Block> {
    let mut by_top: Vec<(usize, &Line)> = lines.iter().enumerate().collect();
    by_top.sort_by(|a, b| a.1.bbox[1].total_cmp(&b.1.bbox[1]));
    let mut blocks: Vec<Block> = Vec::new();
    // The blocks by the bottom of their last line, and that line.
    let mut ends: BTreeSet<(i64, usize)> = BTreeSet::new();
    let mut last: Vec<&Line> = Vec::new();
    for (n, s) in by_top {
        let on = |b: &usize| last.get(*b).zip(blocks.get(*b)).is_some_and(|(last, (_, bb))| goes_on(s, last, bb));
        let (top, h) = (f64::from(s.bbox[1]), f64::from(s.h));
        let target = if top.is_finite() && h.is_finite() && h > 0.0 {
            // A last line is 0.4 to 1.6 times as high as this one, so its bottom is no further than this; a little
            // more, as the test rounds.
            let slack = h * 0.02 + top.abs() * 1e-6;
            let (from, to) = (key(top - h * 1.76 - slack), key(top + h * 0.8 + slack));
            ends.range((from, 0)..=(to, usize::MAX)).map(|(_, b)| *b).filter(on).min()
        } else {
            (0..blocks.len()).find(on)
        };
        let end = |line: &Line, b: usize| (key(f64::from(line.bbox[3])), b);
        let at = target.unwrap_or(blocks.len());
        match (target.and_then(|b| blocks.get_mut(b)), last.get_mut(at)) {
            (Some((members, bb)), Some(last)) => {
                members.push(n);
                union(bb, &s.bbox);
                ends.remove(&end(last, at));
                *last = s;
            }
            _ => {
                blocks.push((vec![n], s.bbox));
                last.push(s);
            }
        }
        ends.insert(end(s, at));
    }
    blocks
}

/// Whether `a` is as large as `b`; no when either is no number.
fn at_least(a: f32, b: f32) -> bool {
    a >= b
}

/// Whether a block at `lb` is to the left of one at `cb` and shares at least half the height of the shorter one: it
/// reads first.
fn beside_left(cb: &[f32; 4], lb: &[f32; 4]) -> bool {
    let v = lb[3].min(cb[3]) - lb[1].max(cb[1]);
    lb[2] <= cb[0] + 1.0 && v > 0.5 * (lb[3] - lb[1]).min(cb[3] - cb[1])
}

/// Blocks on shelves across one axis: a block is on each shelf it reaches, so two that share any of the axis share a
/// shelf. One whose box is no proper box is on every shelf.
struct Shelves {
    axis: usize,
    from: f32,
    each: f32,
    shelves: Vec<Vec<usize>>,
}

impl Shelves {
    fn new(axis: usize, boxes: &[(usize, [f32; 4])]) -> Self {
        let ends = |side: usize| boxes.iter().filter_map(move |(_, b)| b.get(side).copied()).filter(|v| v.is_finite());
        let from = ends(axis).fold(f32::INFINITY, f32::min);
        let to = ends(axis + 2).fold(f32::NEG_INFINITY, f32::max);
        let count = boxes.len().clamp(1, 1024);
        let each = ((to - from) / count as f32).max(f32::MIN_POSITIVE);
        let mut this = Self { axis, from, each, shelves: vec![Vec::new(); count] };
        for (n, b) in boxes {
            let on = this.reach(b);
            this.shelves.get_mut(on).into_iter().flatten().for_each(|shelf| shelf.push(*n));
        }
        this
    }

    fn reach(&self, b: &[f32; 4]) -> std::ops::Range<usize> {
        let all = 0..self.shelves.len();
        let (Some(&lo), Some(&hi)) = (b.get(self.axis), b.get(self.axis + 2)) else { return all };
        if !(lo.is_finite() && hi.is_finite() && self.each.is_finite() && lo <= hi) {
            return all;
        }
        let shelf = |v: f32| (((v - self.from) / self.each) as usize).min(self.shelves.len().saturating_sub(1));
        shelf(lo)..shelf(hi) + 1
    }
}

/// The order `blocks` of `lines` are read in.
pub(super) fn reading_order(lines: &[Line], blocks: &[Block]) -> Vec<usize> {
    let line = |n: Option<&usize>| n.and_then(|&n| lines.get(n));
    // A barcode drawn with a font is a picture, not text to read: it comes after the page's text and does not hold up
    // the column beside it.
    let (text, barcodes): (Vec<usize>, Vec<usize>) =
        (0..blocks.len()).partition(|&b| blocks.get(b).and_then(|b| line(b.0.first())).is_none_or(|s| !s.barcode));
    let boxes: Vec<[f32; 4]> = blocks.iter().map(|b| b.1).collect();
    let at = |b: usize| boxes.get(b).copied().unwrap_or_default();
    // The boxes of a block's first and last lines. Every block has a line, so the block's own box is a fallback that is
    // never used.
    let first_line = |b: usize| blocks.get(b).and_then(|b| line(b.0.first())).map_or(at(b), |s| s.bbox);
    let last_line = |b: usize| blocks.get(b).and_then(|b| line(b.0.last())).map_or(at(b), |s| s.bbox);
    let mut by_top = text.clone();
    by_top.sort_by(|&a, &b| at(a)[1].total_cmp(&at(b)[1]).then(a.cmp(&b)));
    let placed: Vec<(usize, [f32; 4])> = by_top.iter().map(|&b| (b, at(b))).collect();
    // Across the page's height, and across its width; the blocks of a shelf are in order from the top.
    let proper = |b: [f32; 4]| b[1] <= b[3] && b.iter().all(|v| v.is_finite());
    let rows: Vec<(usize, [f32; 4])> = placed.iter().map(|&(b, r)| (b, if proper(first_line(b)) { r } else { [f32::NAN; 4] })).collect();
    let (mut beside, mut above) = (Shelves::new(1, &rows), Shelves::new(0, &placed));
    let mut read = vec![false; blocks.len()];
    let mut order: Vec<usize> = Vec::with_capacity(blocks.len());
    let mut next_top = 0;
    loop {
        while by_top.get(next_top).is_some_and(|&b| read[b]) {
            next_top += 1;
        }
        let Some(&top) = by_top.get(next_top) else { break };
        // A column goes on past a paragraph gap (#3658): the nearest block below the one just read that overlaps it
        // horizontally comes next, if the gap above it is at most two and a half heights of the last line read (a
        // footer, a footnote or a caption under a figure is further) and no other unread block
        // - sits above it in its own horizontal span (the rest of a column above a full-width heading or footnote),
        // - is beside it on its left, or
        // - shares its first line: their first lines overlap by at least 30% of the taller one (a table or form row,
        //   which reads across, even with labels and values in different sizes or on shifted baselines; a line that
        //   only touches it, or a small superscript or footnote marker, is not a row).
        let next_in_column = order.last().and_then(|&prev| {
            let pb = at(prev);
            // The gap is measured in the height of the block's last line, which borders it.
            let pl = last_line(prev);
            let tol = (pl[3] - pl[1]).max(0.1) * 0.5;
            let lowest = pb[3] - tol;
            let start = by_top.partition_point(|&b| at(b)[1].total_cmp(&lowest).is_lt()).min(by_top.len());
            // Where the tops are no numbers, the order says nothing.
            let start = if lowest.is_nan() { 0 } else { start };
            let c = by_top
                .iter()
                .skip(start)
                .copied()
                // Past this, whatever comes is too far below.
                .take_while(|&c| !at_least(at(c)[1] - pb[3], tol * 5.0))
                .find(|&c| {
                    let cb = at(c);
                    let overlap = cb[2].min(pb[2]) - cb[0].max(pb[0]);
                    let minw = (cb[2] - cb[0]).min(pb[2] - pb[0]).max(1.0);
                    !read[c] && cb[1] >= pb[3] - tol && overlap > minw * 0.3
                })?;
            let (cb, cl) = (at(c), first_line(c));
            let on = above.reach(&cb);
            let covered = above.shelves.get_mut(on).into_iter().flatten().any(|shelf| {
                // What is read goes once it gathers at the top, where every look begins.
                let gone = shelf.iter().take_while(|&&b| read[b]).count();
                if gone > 16 {
                    shelf.drain(..gone);
                }
                shelf.iter().take_while(|&&r| !at_least(at(r)[1], cb[1])).any(|&r| {
                    let rb = at(r);
                    r != c && !read[r] && rb[1] < cb[1] && rb[2].min(cb[2]) > rb[0].max(cb[0])
                })
            });
            let on = beside.reach(&if proper(cl) { cb } else { [f32::NAN; 4] });
            let blocked = covered
                || beside.shelves.get_mut(on).into_iter().flatten().any(|shelf| {
                    shelf.retain(|&b| !read[b]);
                    shelf.iter().any(|&r| {
                        let rl = first_line(r);
                        let shared = rl[3].min(cl[3]) - rl[1].max(cl[1]);
                        let row = shared > 0.3 * (rl[3] - rl[1]).max(cl[3] - cl[1]);
                        r != c && (beside_left(&cb, &at(r)) || row)
                    })
                });
            (!blocked).then_some(c)
        });
        let pick = next_in_column.unwrap_or_else(|| {
            let tb = at(top);
            let on = beside.reach(&tb);
            let left = beside.shelves.get(on).into_iter().flatten().flatten().copied().filter(|&c| !read[c] && beside_left(&tb, &at(c)));
            left.min_by(|&a, &b| at(a)[0].total_cmp(&at(b)[0]).then(a.cmp(&b))).unwrap_or(top)
        });
        read[pick] = true;
        order.push(pick);
    }
    order.extend(barcodes);
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`blocks`], looking at every block for each line.
    fn blocks_plainly(lines: &[Line]) -> Vec<Block> {
        let mut by_top: Vec<usize> = (0..lines.len()).collect();
        by_top.sort_by(|a, b| lines[*a].bbox[1].total_cmp(&lines[*b].bbox[1]));
        let mut blocks: Vec<Block> = Vec::new();
        for n in by_top {
            let s = &lines[n];
            match blocks.iter().position(|(members, bb)| goes_on(s, &lines[*members.last().unwrap()], bb)) {
                Some(b) => {
                    blocks[b].0.push(n);
                    union(&mut blocks[b].1, &s.bbox);
                }
                None => blocks.push((vec![n], s.bbox)),
            }
        }
        blocks
    }

    /// [`reading_order`], looking at every unread block at each step.
    fn order_plainly(lines: &[Line], blocks: &[Block]) -> Vec<usize> {
        let (mut remaining, barcodes): (Vec<usize>, Vec<usize>) = (0..blocks.len()).partition(|&b| !lines[blocks[b].0[0]].barcode);
        let mut order: Vec<usize> = Vec::new();
        let first_line = |b: usize| lines[blocks[b].0[0]].bbox;
        while let Some(&top) = remaining.iter().min_by(|a, b| blocks[**a].1[1].total_cmp(&blocks[**b].1[1])) {
            let next_in_column = order.last().and_then(|&prev| {
                let pb: [f32; 4] = blocks[prev].1;
                let pl = lines[*blocks[prev].0.last().unwrap()].bbox;
                let tol = (pl[3] - pl[1]).max(0.1) * 0.5;
                let c = remaining
                    .iter()
                    .copied()
                    .filter(|&c: &usize| {
                        let cb = blocks[c].1;
                        let overlap = cb[2].min(pb[2]) - cb[0].max(pb[0]);
                        let minw = (cb[2] - cb[0]).min(pb[2] - pb[0]).max(1.0);
                        cb[1] >= pb[3] - tol && overlap > minw * 0.3
                    })
                    .min_by(|a, b| blocks[*a].1[1].total_cmp(&blocks[*b].1[1]))?;
                let cb = blocks[c].1;
                if cb[1] - pb[3] >= tol * 5.0 {
                    return None;
                }
                let cl = first_line(c);
                let blocked = remaining.iter().any(|&r| {
                    if r == c {
                        return false;
                    }
                    let rb = blocks[r].1;
                    let rl = first_line(r);
                    let shared = rl[3].min(cl[3]) - rl[1].max(cl[1]);
                    let row = shared > 0.3 * (rl[3] - rl[1]).max(cl[3] - cl[1]);
                    (rb[1] < cb[1] && rb[2].min(cb[2]) > rb[0].max(cb[0])) || beside_left(&cb, &rb) || row
                });
                (!blocked).then_some(c)
            });
            let pick = next_in_column.unwrap_or_else(|| {
                let tb = blocks[top].1;
                let left = remaining.iter().copied().filter(|c| beside_left(&tb, &blocks[*c].1));
                left.min_by(|a, b| blocks[*a].1[0].total_cmp(&blocks[*b].1[0])).unwrap_or(top)
            });
            remaining.retain(|r| *r != pick);
            order.push(pick);
        }
        order.extend(barcodes);
        order
    }

    /// Columns, tables, scattered labels, overlaps and boxes that are none: near blocks alone give the answer that all do.
    #[test]
    fn near_blocks_decide_as_all_would() {
        let mut state = 11u32;
        let mut next = move |n: u32| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) % n.max(1)
        };
        for page in 0..3_000 {
            let count = 1 + next(if page % 50 == 0 { 400 } else { 40 });
            // From a crowded page to a sparse one, on a grid or not.
            let spread = [60, 300, 2_000][next(3) as usize];
            let grid = [1, 5, 12][next(3) as usize];
            let odd = page % 10 == 0;
            let lines: Vec<Line> = (0..count)
                .map(|_| {
                    let (x, y) = ((next(spread) / grid * grid) as f32, (next(spread) / grid * grid) as f32);
                    let h = [6.0, 10.0, 10.0, 12.0, 30.0][next(5) as usize];
                    let mut bbox = [x, y, x + next(120) as f32 / 2.0, y + h + next(3) as f32 / 4.0];
                    if odd && next(6) == 0 {
                        bbox[next(4) as usize] = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.0, 1e30, -5.0][next(6) as usize];
                    }
                    let h = if odd && next(12) == 0 { [0.0, f32::NAN, f32::INFINITY][next(3) as usize] } else { h };
                    Line { bbox, h, barcode: next(25) == 0 }
                })
                .collect();
            let near = blocks(&lines);
            assert!(near.iter().map(|b| &b.0).eq(blocks_plainly(&lines).iter().map(|b| &b.0)), "page {page}: the blocks differ");
            assert_eq!(reading_order(&lines, &near), order_plainly(&lines, &near), "page {page}: the order differs");
        }
    }

    /// Twice the labels take about twice the time, not four times.
    #[test]
    fn thousands_of_labels_are_put_in_order_quickly() {
        let labels = |across: usize| -> Vec<Line> {
            let place = |n: usize| ((n % across) as f32 * 37.0, (n / across) as f32 * 23.0 + (n * 7 % 11) as f32);
            (0..across * across).map(place).map(|(x, y)| Line { bbox: [x, y, x + 20.0, y + 8.0], h: 8.0, barcode: false }).collect()
        };
        let time = |across| {
            let lines = labels(across);
            let start = std::time::Instant::now();
            let blocks = blocks(&lines);
            assert_eq!(reading_order(&lines, &blocks).len(), blocks.len());
            start.elapsed()
        };
        let _warm = time(40);
        let (few, many) = (time(60), time(180));
        assert!(many < few * 60, "nine times the labels: {few:?}, then {many:?}");
    }
}
