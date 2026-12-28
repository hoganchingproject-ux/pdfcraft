//! Lining two plans up by what both write: first by their grids ([`super::grid`]), and for plans that
//! have none by the words they share, as room names and levels stand at the same places of the
//! building on both. The long straight lines (grid lines, walls) then settle it to a hair: a label is
//! only near its line.

use std::collections::HashMap;

use super::grid::{self, Label};
use super::{Alignment, SheetPoint, Source};

/// A word written more often than this says nothing of where it stands.
const MOST_ALIKE: usize = 4;
/// Pairs of equal words looked at, the rarest first.
const MAX_PAIRS: usize = 600;
/// Different words that must agree, and of ten that both sheets have.
const LEAST: usize = 5;
const LEAST_OF_TEN: usize = 3;

/// How far from a quarter turn a sheet may be, in degrees, to line up by words.
const MOST_TURN: f64 = 1.0;

/// What a sheet has to line it up by. Kept for the next overlay with the same drawing, as a heavy one
/// takes seconds to read.
pub(crate) struct Read {
    size: [f64; 2],
    labels: Vec<Label>,
    rows: Vec<grid::Row>,
    lines: std::sync::OnceLock<Option<Lines>>,
    /// It comes from an earlier session.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    kept: bool,
}

/// Where a plan lies on another.
pub(super) struct Found {
    pub alignment: Alignment,
    /// How many labels of the two are together.
    pub matched: usize,
    /// The part of the sheet that is the plan, without its title block and grid bubbles, when its
    /// grid says so: two corners.
    pub plan: Option<[SheetPoint; 2]>,
}

impl Read {
    pub(super) fn new(source: &Source) -> Self {
        let labels = words(source);
        Self { size: source.size, rows: grid::rows(&labels, source.size), labels, lines: std::sync::OnceLock::new(), kept: false }
    }

    fn lines(&self, source: &Source) -> Option<&Lines> {
        self.lines.get_or_init(|| lines(source)).as_ref()
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn was_kept(&self) -> bool {
        self.kept
    }

    /// What [`Self::to_notes`] writes: another name when it writes or reads something else.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) const NOTES: &str = "what a plan is lined up by, 1";

    /// All of it but the rows, which follow from the labels. Lines not looked at yet stay so.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn to_notes(&self) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut numbers = |all: &[f64]| {
            out.extend((all.len() as u64).to_le_bytes());
            all.iter().for_each(|v| out.extend(v.to_le_bytes()));
        };
        numbers(&self.size);
        numbers(&self.labels.iter().flat_map(|l| [l.at[0], l.at[1], l.height]).collect::<Vec<_>>());
        match self.lines.get() {
            None => numbers(&[0.0]),
            Some(None) => numbers(&[1.0]),
            Some(Some(lines)) => {
                numbers(&[2.0]);
                lines.at.iter().chain(&lines.edges).for_each(|all| numbers(all));
            }
        }
        // A word has no line break in it.
        out.extend(self.labels.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n").bytes());
        out
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(super) fn from_notes(mut notes: &[u8]) -> Option<Self> {
        let mut numbers = || -> Option<Vec<f64>> {
            let (len, rest) = notes.split_first_chunk::<8>()?;
            let bytes = usize::try_from(u64::from_le_bytes(*len)).ok()?.checked_mul(8)?;
            let (all, rest) = rest.split_at_checked(bytes)?;
            notes = rest;
            Some(all.chunks_exact(8).filter_map(|v| v.try_into().ok().map(f64::from_le_bytes)).collect())
        };
        let size = <[f64; 2]>::try_from(numbers()?).ok()?;
        let places = numbers()?;
        let lines = match numbers()?.first() {
            Some(0.0) => std::sync::OnceLock::new(),
            Some(1.0) => std::sync::OnceLock::from(None),
            Some(2.0) => std::sync::OnceLock::from(Some(Lines { at: [numbers()?, numbers()?], edges: [numbers()?, numbers()?] })),
            _ => return None,
        };
        let texts: Vec<&str> = if places.is_empty() { Vec::new() } else { std::str::from_utf8(notes).ok()?.split('\n').collect() };
        let places = places.chunks_exact(3);
        if places.len() != texts.len() {
            return None;
        }
        let labels: Vec<Label> = texts
            .into_iter()
            .zip(places)
            .filter_map(|(text, place)| if let [x, y, height] = *place { Some(Label { text: text.to_owned(), at: [x, y], height }) } else { None })
            .collect();
        Some(Self { size, rows: grid::rows(&labels, size), labels, lines, kept: true })
    }
}

/// Where `over` lies on `base`. `None` when too little on them agrees.
pub(super) fn align(base: (&Source, &Read), over: (&Source, &Read)) -> Option<Found> {
    let near = base.1.size[0].hypot(base.1.size[1]) / 400.0;
    if let Some((fit, words)) = by_grid(over.1, base.1, near) {
        let (to, from) = super::both(|| base.1.lines(base.0), || over.1.lines(over.0));
        let fine = to.zip(from).and_then(|(base, over)| by_lines(fit.alignment, over, base, near / 4.0));
        let whole = from.map_or([[0.0; 2], over.1.size], |lines| lines.frame(fit.reach, over.1.size));
        let plan = grid::inside(&over.1.rows, fit.reach, whole);
        return Some(Found { alignment: fine.unwrap_or(fit.alignment), matched: fit.labels + words, plan: Some(plan) });
    }
    let (rough, pairs) = by_labels(&over.1.labels, &base.1.labels, near)?;
    let matched = different(&pairs);
    // Unless the labels in rows agree that it is straight, it may be a scan that isn't.
    let Some(straight) = by_rows(straight(rough, &pairs), &pairs, near) else { return Some(Found { alignment: rough, matched, plan: None }) };
    let (to, from) = super::both(|| base.1.lines(base.0), || over.1.lines(over.0));
    let fine = to.zip(from).and_then(|(base, over)| by_lines(straight, over, base, near / 4.0));
    Some(Found { alignment: fine.unwrap_or(straight), matched, plan: None })
}

/// The way the grids fit that the other words speak for most, and how many do.
fn by_grid(over: &Read, base: &Read, near: f64) -> Option<(grid::GridFit, usize)> {
    let mut fits = grid::align(&over.rows, &base.rows, [over.size, base.size]);
    let most = fits.first()?.score;
    fits.retain(|f| f.score * 4.0 >= most);
    fits.truncate(12);
    let pairs = shared(&over.labels, &base.labels, |_| true);
    let agree = |f: &grid::GridFit| {
        let found: Vec<Pair> = pairs.iter().filter(|(_, a, b)| pdfcraft_measure::distance(f.alignment.apply(*a), *b) <= near).copied().collect();
        different(&found)
    };
    let scored: Vec<(f64, grid::GridFit, usize)> = fits
        .into_iter()
        .map(|f| {
            let words = agree(&f);
            (f.score * (1.0 + words as f64), f, words)
        })
        .collect();
    // The first of equals: the order they came in is by score.
    let (_, fit, words) = scored.into_iter().reduce(|best, next| if next.0 > best.0 { next } else { best })?;
    // The names of the grid lines are words too.
    let words = words.saturating_sub(fit.labels);
    Some((fit, words))
}

fn words(source: &Source) -> Vec<Label> {
    let Some(info) = &source.info else { return Vec::new() };
    let config = pdfcraft_render::RenderConfig { password: source.password.as_deref().map(std::sync::Arc::from), ..Default::default() };
    let mut renderer = pdfcraft_render::PageRenderer::new(source.bytes.clone(), config);
    let kind = pdfcraft_render::RequestKind::Text;
    let read = renderer.render(pdfcraft_render::RenderRequest { page: source.page, kind, scale: 1.0, ..Default::default() });
    let Some(text) = read.text else { return Vec::new() };
    crate::js::page_words(&text, info)
        .into_iter()
        .map(|(text, r)| {
            let [a, b] = [[r[0], r[1]], [r[2], r[3]]].map(|p| source.upright.apply(p));
            Label { text, at: [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0], height: (a[1] - b[1]).abs() }
        })
        .collect()
}

/// The same word on both sheets: which word, and where it is on each.
type Pair = (usize, SheetPoint, SheetPoint);

/// How many different words `found` has, whose pairs stand word by word.
fn different(found: &[Pair]) -> usize {
    found.iter().zip(found.iter().skip(1)).filter(|(a, b)| a.0 != b.0).count() + usize::from(!found.is_empty())
}

/// The pairs of the words both sheets have, the rarest words first, whose places `take` them.
fn shared(from: &[Label], to: &[Label], take: impl Fn((SheetPoint, SheetPoint)) -> bool) -> Vec<Pair> {
    let places = |labels: &[Label]| {
        let mut places: HashMap<String, Vec<SheetPoint>> = HashMap::new();
        for label in labels {
            places.entry(label.text.clone()).or_default().push(label.at);
        }
        places
    };
    let (from, to) = (places(from), places(to));
    let mut shared: Vec<(&String, &Vec<SheetPoint>, &Vec<SheetPoint>)> = from
        .iter()
        .filter_map(|(word, a)| Some((word, a, to.get(word)?)))
        .filter(|(_, a, b)| a.len() <= MOST_ALIKE && b.len() <= MOST_ALIKE)
        .collect();
    // Rarest first, and then by name, so that the same plans always give the same answer.
    shared.sort_by_key(|(word, a, b)| (a.len() * b.len(), (*word).clone()));
    let mut pairs: Vec<Pair> = Vec::new();
    for (n, (_, a, b)) in shared.iter().enumerate() {
        if pairs.len() + a.len() * b.len() > MAX_PAIRS {
            break;
        }
        pairs.extend(a.iter().flat_map(|a| b.iter().map(move |b| (n, *a, *b))).filter(|(_, a, b)| take((*a, *b))));
    }
    pairs
}

/// The placement of `from` on `to` that most of the words they share agree on, to within `near`,
/// and those words. Words at the same place of both sheets, such as a title block's, are left out
/// unless nothing else is to be found.
fn by_labels(from: &[Label], to: &[Label], near: f64) -> Option<(Alignment, Vec<Pair>)> {
    let moved = shared(from, to, |(a, b)| pdfcraft_measure::distance(a, b) > near / 4.0);
    by_pairs(&moved, near).or_else(|| by_pairs(&shared(from, to, |_| true), near))
}

fn by_pairs(pairs: &[Pair], near: f64) -> Option<(Alignment, Vec<Pair>)> {
    let agreeing = |alignment: &Alignment| {
        pairs.iter().filter(|(_, a, b)| pdfcraft_measure::distance(alignment.apply(*a), *b) <= near).copied().collect::<Vec<_>>()
    };
    let mut best: Option<(usize, Alignment)> = None;
    'search: for (i, (m, a, b)) in pairs.iter().enumerate() {
        for (n, c, d) in &pairs[i + 1..] {
            // Two words close together say little of the scale.
            if m == n || pdfcraft_measure::distance(*b, *d) < near * 40.0 {
                continue;
            }
            let Some(alignment) = Alignment::from_points([*a, *c], [*b, *d]) else { continue };
            // Plans are drawn at usual scales and hung on a wall straight or on a side.
            let off = (alignment.turn() / 90.0 - (alignment.turn() / 90.0).round()).abs() * 90.0;
            if off > MOST_TURN || !(0.02..=50.0).contains(&alignment.scale()) {
                continue;
            }
            let count = different(&agreeing(&alignment));
            if count >= LEAST && best.is_none_or(|(most, _)| count > most) {
                best = Some((count, alignment));
                // Nearly all of them: nothing better is to be found.
                if count * 10 >= different(pairs) * 9 {
                    break 'search;
                }
            }
        }
    }
    let (_, mut alignment) = best.filter(|(count, _)| count * 10 >= different(pairs) * LEAST_OF_TEN)?;
    let mut found = agreeing(&alignment);
    for _ in 0..3 {
        let Some(better) = least_squares(found.iter().map(|(_, a, b)| (*a, *b))) else { break };
        let agree = agreeing(&better);
        if different(&agree) < different(&found) {
            break;
        }
        (alignment, found) = (better, agree);
    }
    // Words in one spot, such as a title block both plans have, would place the rest by chance.
    let spread = |axis: usize| {
        let at = found.iter().map(|(_, _, b)| b[axis]);
        at.clone().fold(f64::MIN, f64::max) - at.fold(f64::MAX, f64::min)
    };
    (spread(0).hypot(spread(1)) > near * 80.0).then_some((alignment, found))
}

/// `rough` at the nearest quarter turn, about the middle of the labels.
fn straight(rough: Alignment, pairs: &[Pair]) -> Alignment {
    let n = pairs.len().max(1) as f64;
    rough.straightened(pairs.iter().fold([0.0; 2], |m, (_, a, _)| [m[0] + a[0] / n, m[1] + a[1] / n]), MOST_TURN)
}

/// The quarter turn that is all `rough` turns, as the axis of `to` each axis of `from` lies along
/// and which way.
fn quarter(rough: Alignment) -> Option<[(usize, f64); 2]> {
    let [a, b, ..] = rough.0.map(|v| v / rough.scale());
    if (a.abs() - b.abs()).abs() < 1.0 - 1e-9 {
        return None;
    }
    Some(if a.abs() > 0.5 { [(0, a.signum()), (1, a.signum())] } else { [(1, b.signum()), (0, -b.signum())] })
}

/// The alignment that turns as `quarter` says and scales, with `offset` along each axis.
fn placed_by(quarter: [(usize, f64); 2], scale: f64, offset: [f64; 2]) -> Alignment {
    let [(axis, sign), _] = quarter;
    let (a, b) = if axis == 0 { (sign * scale, 0.0) } else { (0.0, sign * scale) };
    Alignment([a, b, -b, a, offset[0], offset[1]])
}

/// `rough` made exact by the labels that stand in rows. The bubble of a grid line has the same size
/// on paper at every scale, so its label is further out along the line than the scale says, but
/// straight in line with it. So each axis is settled alone, by the most places in a row that agree
/// closely: those are the lines' own, and the bubbles' ends, which make up two places, are not.
fn by_rows(rough: Alignment, pairs: &[Pair], near: f64) -> Option<Alignment> {
    let quarter = quarter(rough)?;
    let tight = near / 16.0;
    // Each axis' places: where `from` has it, turned as it lies on `to`, and where `to` has it.
    let mut rows: [Vec<(f64, f64)>; 2] = Default::default();
    for (_, a, b) in pairs {
        for (from, (on, sign)) in quarter.into_iter().enumerate() {
            rows[on].push((a[from] * sign, b[on]));
        }
    }
    for row in &mut rows {
        row.sort_by(|a, b| a.0.total_cmp(&b.0));
        // Labels of one place, at both ends of a line, count once.
        row.dedup_by(|a, b| (a.0 - b.0).abs() < tight && (a.1 - b.1).abs() < tight);
        let mut best: Vec<(f64, f64)> = Vec::new();
        for (i, a) in row.iter().enumerate() {
            for b in &row[i + 1..] {
                let scale = (b.1 - a.1) / (b.0 - a.0);
                let off = (scale / rough.scale() - 1.0).abs();
                if off.is_nan() || off >= 0.05 {
                    continue;
                }
                let agree: Vec<(f64, f64)> = row.iter().filter(|p| (a.1 + (p.0 - a.0) * scale - p.1).abs() <= tight).copied().collect();
                if agree.len() > best.len() {
                    best = agree;
                }
            }
        }
        if best.len() < 3 {
            return None;
        }
        *row = best;
    }
    let (scale, offset) = common_scale(&rows)?;
    let better = placed_by(quarter, scale, offset);
    // Both axes must be of one scale.
    let together = rows.iter().zip(offset).all(|(row, offset)| row.iter().all(|p| (p.0 * scale + offset - p.1).abs() <= tight * 3.0));
    together.then_some(better)
}

/// The one scale, and an offset for each axis, that take the first of each pair nearest the second.
pub(super) fn common_scale(rows: &[Vec<(f64, f64)>; 2]) -> Option<(f64, [f64; 2])> {
    let mean = [0, 1].map(|axis: usize| {
        let n = rows[axis].len() as f64;
        rows[axis].iter().fold([0.0; 2], |m, p| [m[0] + p.0 / n, m[1] + p.1 / n])
    });
    let (mut dot, mut length) = (0.0, 0.0);
    for (row, mean) in rows.iter().zip(&mean) {
        for (a, b) in row {
            dot += (a - mean[0]) * (b - mean[1]);
            length += (a - mean[0]).powi(2);
        }
    }
    let scale = dot / length;
    (length > 1e-6 && scale > 0.0).then(|| (scale, mean.map(|m| m[1] - scale * m[0])))
}

/// What takes each first point nearest its second, all in all.
fn least_squares(pairs: impl Iterator<Item = (SheetPoint, SheetPoint)> + Clone) -> Option<Alignment> {
    let n = pairs.clone().count() as f64;
    let mean = |of: fn((SheetPoint, SheetPoint)) -> SheetPoint| pairs.clone().map(of).fold([0.0; 2], |sum, p| [sum[0] + p[0] / n, sum[1] + p[1] / n]);
    let (p, q) = (mean(|(a, _)| a), mean(|(_, b)| b));
    let (mut dot, mut cross, mut length) = (0.0, 0.0, 0.0);
    for (a, b) in pairs {
        let (u, v) = ([a[0] - p[0], a[1] - p[1]], [b[0] - q[0], b[1] - q[1]]);
        dot += u[0] * v[0] + u[1] * v[1];
        cross += u[0] * v[1] - u[1] * v[0];
        length += u[0] * u[0] + u[1] * u[1];
    }
    if length < 1e-6 {
        return None;
    }
    let (a, b) = (dot / length, cross / length);
    Some(Alignment([a, b, -b, a, q[0] - (a * p[0] - b * p[1]), q[1] - (b * p[0] + a * p[1])]))
}

/// The long lines of a sheet.
#[derive(Clone)]
pub(super) struct Lines {
    /// Where those that stand are (their x), and those that lie (their y), in order. A grid line is
    /// often a row of dashes, so what counts is how long all on one line is.
    at: [Vec<f64>; 2],
    /// Those that run nearly from one edge of the sheet to the other: the frame's.
    edges: [Vec<f64>; 2],
}

/// What is left out beside the middle of a frame's line, in points, so that none of the line shows.
const EDGE: f64 = 3.0;

impl Lines {
    /// The space between the frame's lines around `reach`: the sheet without its title block.
    fn frame(&self, reach: [SheetPoint; 2], size: [f64; 2]) -> [SheetPoint; 2] {
        let mut frame = [[0.0; 2], size];
        for axis in 0..2 {
            for at in &self.edges[axis] {
                if *at < reach[0][axis] - 1.0 {
                    frame[0][axis] = frame[0][axis].max(*at + EDGE);
                } else if *at > reach[1][axis] + 1.0 {
                    frame[1][axis] = frame[1][axis].min(*at - EDGE);
                }
            }
        }
        frame
    }
}

fn lines(source: &Source) -> Option<Lines> {
    let geometry = pdfcraft_measure::snap::geometry(&source.cos, source.page).ok()?;
    // By place: the sum of the places by length, the length, and from where to where.
    let mut found: [HashMap<i64, [f64; 4]>; 2] = Default::default();
    for segment in geometry.segments() {
        let [a, b] = segment.map(|p| source.upright.apply(p));
        for axis in 0..2 {
            let (from, to) = (a[1 - axis].min(b[1 - axis]), a[1 - axis].max(b[1 - axis]));
            if (a[axis] - b[axis]).abs() < 0.02 && to - from > 2.0 {
                let at = (a[axis] + b[axis]) / 2.0;
                let line = found[axis].entry((at * 10.0).round() as i64).or_insert([0.0, 0.0, f64::MAX, f64::MIN]);
                *line = [line[0] + at * (to - from), line[1] + to - from, line[2].min(from), line[3].max(to)];
            }
        }
    }
    let mut lines = Lines { at: Default::default(), edges: Default::default() };
    for (axis, found) in found.iter().enumerate() {
        let across = source.size[1 - axis];
        let pick = |take: &dyn Fn(&[f64; 4]) -> bool| {
            let mut all: Vec<f64> = found.values().filter(|l| take(l)).map(|l| l[0] / l[1]).collect();
            all.sort_by(f64::total_cmp);
            all
        };
        lines.at[axis] = pick(&|l| l[1] > across * 0.2);
        lines.edges[axis] = pick(&|l| l[3] - l[2] > across * 0.85 && l[1] > across * 0.8);
    }
    Some(lines)
}

/// `rough` moved and scaled a little so that long lines of `from` fall on those of `to`. `None` when
/// too few do, or it would take more than labels can be out.
fn by_lines(rough: Alignment, from: &Lines, to: &Lines, near: f64) -> Option<Alignment> {
    let (from, to) = (&from.at, &to.at);
    let quarter = quarter(rough)?;
    // Each line of `from` turned as it lies on `to`.
    let mut turned: [Vec<f64>; 2] = Default::default();
    for (axis, (on, sign)) in quarter.into_iter().enumerate() {
        turned[on] = from[axis].iter().map(|at| at * sign).collect();
    }
    let (mut scale, mut offset) = (rough.scale(), [rough.0[4], rough.0[5]]);
    let mut matched = 0;
    for (step, reach) in [near, near / 4.0, near / 8.0].into_iter().enumerate() {
        // For each line, the one it is nearest to.
        let pairs = [0, 1].map(|axis: usize| {
            let nearest = |now: f64| {
                let i = to[axis].partition_point(|v| *v < now);
                to[axis]
                    .get(i.saturating_sub(1)..(i + 1).min(to[axis].len()))?
                    .iter()
                    .copied()
                    .min_by(|a, b| (a - now).abs().total_cmp(&(b - now).abs()))
            };
            let found = turned[axis].iter().filter_map(|at| Some((*at, nearest(scale * at + offset[axis])?)));
            found.filter(|(at, line)| (scale * at + offset[axis] - line).abs() <= reach).collect::<Vec<_>>()
        });
        if pairs.iter().any(|p| p.len() < 3) {
            return None;
        }
        matched = pairs.iter().map(Vec::len).sum();
        if step == 2 {
            (scale, offset) = common_scale(&pairs)?;
            break;
        }
        // Lines that only happen to be near pull to all sides: the middle one of all is right.
        for (offset, pairs) in offset.iter_mut().zip(&pairs) {
            let mut out: Vec<f64> = pairs.iter().map(|(at, line)| line - scale * at).collect();
            out.sort_by(f64::total_cmp);
            *offset = out.get(out.len() / 2).copied()?;
        }
    }
    // Chance alone puts some lines near others: a good part must fall in place.
    let fewer = from.iter().map(Vec::len).sum::<usize>().min(to.iter().map(Vec::len).sum());
    if matched < fewer / 4 {
        return None;
    }
    let fine = placed_by(quarter, scale, offset);
    let corners = [[0.0, 0.0], [1000.0, 1000.0]];
    corners.iter().all(|c| pdfcraft_measure::distance(fine.apply(*c), rough.apply(*c)) < near * 2.0).then_some(fine)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: Alignment, b: Alignment, within: f64) -> bool {
        [[0.0, 0.0], [1000.0, 700.0]].iter().all(|p| pdfcraft_measure::distance(a.apply(*p), b.apply(*p)) < within)
    }

    fn labels(of: Vec<(String, SheetPoint)>) -> Vec<Label> {
        of.into_iter().map(|(text, at)| Label { text, at, height: 10.0 }).collect()
    }

    #[test]
    fn what_was_read_is_the_same_from_notes() {
        let words = [("A", [10.5, 20.25]), ("Lift lobby ② 1/2", [0.1, 1e-9]), ("", [-3.0, 7.0]), ("12", [99.0, 1.0 / 3.0])];
        let labels = labels(words.iter().map(|(text, at)| ((*text).to_owned(), *at)).collect());
        for lines in [None, Some(None), Some(Some(Lines { at: [vec![1.5, 2.0], vec![]], edges: [vec![], vec![0.1 + 0.2]] }))] {
            let lines = lines.map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from);
            for labels in [labels.clone(), Vec::new()] {
                let read = Read { size: [1190.55, 841.89], rows: Vec::new(), labels, lines: lines.clone(), kept: false };
                let notes = read.to_notes();
                let again = Read::from_notes(&notes).unwrap();
                assert!(again.was_kept());
                assert_eq!(again.to_notes(), notes);
                assert_eq!(
                    again.labels.iter().map(|l| (&l.text, l.at)).collect::<Vec<_>>(),
                    read.labels.iter().map(|l| (&l.text, l.at)).collect::<Vec<_>>()
                );
                assert!((0..notes.len().min(40)).all(|cut| Read::from_notes(&notes[..cut]).is_none()));
            }
        }
    }

    #[test]
    fn labels_agree_on_a_placement_despite_words_that_moved() {
        let truth = Alignment([2.0, 0.0, 0.0, 2.0, -300.0, 120.0]);
        let mut from = Vec::new();
        for i in 0..8 {
            let x = 200.0 + 60.0 * f64::from(i);
            // Each letter at both ends of its line.
            from.extend([(format!("{i}"), [x, 100.0]), (format!("{i}"), [x, 500.0])]);
        }
        let mut to: Vec<(String, SheetPoint)> = from.iter().map(|(w, p)| (w.clone(), truth.apply(*p))).collect();
        // A title block at the same corner of both sheets, and words that are elsewhere.
        for (i, word) in ["Drawn", "Checked", "Rev"].iter().enumerate() {
            let at = [900.0, 40.0 + 10.0 * i as f64];
            from.push(((*word).into(), at));
            to.push(((*word).into(), at));
        }
        let (from, to) = (labels(from), labels(to));
        let (found, pairs) = by_labels(&from, &to, 4.0).expect("a placement");
        assert_eq!(different(&pairs), 8);
        assert!(close(found, truth, 0.01), "{found:?}");
        assert!(by_labels(&from[16..], &to[16..], 4.0).is_none(), "the title block alone says nothing");
    }

    /// The bubbles are as large on both sheets, so their labels alone would draw the plan too large.
    #[test]
    fn labels_in_bubbles_of_one_size_give_the_scale_of_the_lines() {
        let truth = Alignment([0.0, 0.5, -0.5, 0.0, 900.0, 40.0]);
        let sheet = |bubble: f64, place: &dyn Fn(SheetPoint) -> SheetPoint| {
            let mut all: Vec<(String, SheetPoint)> = Vec::new();
            for i in 0..5 {
                let (x, y) = (100.0 + 210.0 * f64::from(i), 80.0 + 130.0 * f64::from(i));
                for (end, out) in [(20.0, -bubble), (780.0, bubble)] {
                    all.push((format!("{i}"), place([x, end + out])));
                    all.push((format!("{}", ['A', 'B', 'C', 'D', 'E'][i as usize]), place([end * 1.4 + out, y])));
                }
            }
            labels(all)
        };
        let (from, to) = (sheet(14.0, &|p| p), sheet(28.0, &|p| truth.apply(p)));
        let (rough, pairs) = by_labels(&from, &to, 8.0).expect("a placement");
        let rough = straight(rough, &pairs);
        assert!(!close(rough, truth, 1.0));
        let found = by_rows(rough, &pairs, 8.0).expect("settled");
        assert!(close(found, truth, 0.01), "{found:?}");
    }

    #[test]
    fn long_lines_settle_a_placement_that_labels_left_a_little_out() {
        // Two lines in each direction are only near others.
        let truth = Alignment([0.0, 0.5, -0.5, 0.0, 800.0, 30.0]);
        let from: [Vec<f64>; 2] = [vec![100.0, 160.0, 260.0, 420.0], vec![50.0, 130.0, 290.0, 500.0]];
        // Turned a quarter: upright lines lie level, and the others stand, right to left.
        let to: [Vec<f64>; 2] = [from[1].iter().rev().map(|y| 800.0 - 0.5 * y).collect(), from[0].iter().map(|x| 30.0 + 0.5 * x).collect()];
        let to = to.map(|lines| {
            let near = [lines[0] + 2.6, lines[1] - 2.3];
            let mut all: Vec<f64> = lines.into_iter().chain(near).collect();
            all.sort_by(f64::total_cmp);
            all
        });
        let rough = Alignment([0.0, 0.5001, -0.5001, 0.0, 800.4, 29.7]);
        let lines = |at| Lines { at, edges: Default::default() };
        let found = by_lines(rough, &lines(from), &lines(to), 2.0).expect("settled");
        assert!(close(found, truth, 0.01), "{found:?}");
    }
}
