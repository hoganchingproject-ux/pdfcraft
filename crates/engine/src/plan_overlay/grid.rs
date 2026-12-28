//! Lining two plans up by their grids: the letters and numbers in the bubbles at the ends of the grid
//! lines. They stand in rows, in order, and the uneven spaces between them are the building's own,
//! so a row of a part plan fits one stretch of the overall plan's and nothing else.
//!
//! A row may lie at any angle, as a plan is often drawn turned on its sheet. Other things in order
//! are told from a grid by fitting badly or being small: the zones along a sheet's frame are evenly
//! spaced, a key plan takes a corner.

use std::collections::{HashMap, HashSet};

use super::{Alignment, SheetPoint};

/// A name written more often than this is a mark, not a grid line's.
const MOST_ALIKE: usize = 12;
/// The most rows of a sheet looked at.
const MOST_ROWS: usize = 600;
/// How far, in points, the middle of a label may be from its line, on either sheet.
const OUT: f64 = 0.5;
/// How far two rows of one plan may disagree on the scale, as a part of it.
const SCALES_APART: f64 = 0.004;
/// And on the turn, in degrees.
const TURNS_APART: f64 = 0.4;

/// A word, the middle of it and how high it is.
#[derive(Clone, Debug)]
pub(super) struct Label {
    pub text: String,
    pub at: SheetPoint,
    pub height: f64,
}

/// Labels of one kind in line and in order.
#[derive(Clone, Debug)]
pub(super) struct Row {
    /// What kind of names they are ([`place`]).
    kind: String,
    /// From the lowest label to the highest.
    along: SheetPoint,
    /// Each label's name and where it is.
    labels: Vec<(String, SheetPoint)>,
    height: f64,
    /// It looks like the zones along the sheet's frame: many, from A or 1, evenly spaced from one edge
    /// to the other. They say where on the paper things are, not in the building.
    zones: bool,
}

impl Row {
    fn degrees(&self) -> f64 {
        self.along[1].atan2(self.along[0]).to_degrees()
    }
}

fn dot(a: SheetPoint, b: SheetPoint) -> f64 {
    a[0] * b[0] + a[1] * b[1]
}

fn cross(a: SheetPoint, b: SheetPoint) -> f64 {
    a[0] * b[1] - a[1] * b[0]
}

fn sub(a: SheetPoint, b: SheetPoint) -> SheetPoint {
    [a[0] - b[0], a[1] - b[1]]
}

/// The turn from `b` to `a`, from -180 to 180 degrees.
fn apart(a: f64, b: f64) -> f64 {
    (a - b + 180.0).rem_euclid(360.0) - 180.0
}

/// What kind of grid name `text` is, and its place in order: letters (A to Z, AA), numbers (7, 7A) and
/// both (H20, S-3). `None` for other words.
fn place(text: &str) -> Option<(String, f64)> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > 7 {
        return None;
    }
    if bytes.len() <= 2 && bytes.iter().all(u8::is_ascii_uppercase) {
        let value = bytes.iter().fold(0.0, |v, b| v * 27.0 + f64::from(b - b'A' + 1));
        return Some((format!("{}", bytes.len()), value));
    }
    let digits = bytes.iter().position(u8::is_ascii_digit)?;
    let (prefix, rest) = text.split_at(digits);
    let letters = prefix.trim_end_matches(['-', '.']);
    if letters.len() + 1 < prefix.len() || letters.len() > 3 || !letters.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let end = rest.bytes().position(|b| !b.is_ascii_digit()).unwrap_or(rest.len());
    let (number, suffix) = rest.split_at(end);
    // A plain number of three digits is a level or a size.
    if number.len() > if prefix.is_empty() { 2 } else { 3 } {
        return None;
    }
    let after = match suffix.as_bytes() {
        [] => 0.0,
        [b] if b.is_ascii_uppercase() => f64::from(b - b'A' + 1) / 30.0,
        _ => return None,
    };
    Some((format!("{prefix}#"), number.parse::<f64>().ok()? + after))
}

/// Whether `row` could be the zones along the frame of a sheet of `size`.
fn is_zones(row: &[(f64, SheetPoint)], along: SheetPoint, size: [f64; 2]) -> bool {
    let (Some((lowest, first)), Some((_, last))) = (row.first(), row.last()) else { return false };
    if row.len() < 8 || *lowest != 1.0 {
        return false;
    }
    let step = dot(along, sub(*last, *first)) / (row.len() - 1) as f64;
    let even = row.iter().enumerate().all(|(n, (_, at))| (dot(along, sub(*at, *first)) - step * n as f64).abs() < step * 0.03);
    even && (0..2).any(|axis| along[axis].abs() > 0.99 && (last[axis] - first[axis]).abs() > size[axis] * 0.8)
}

/// The rows of labels on a sheet of `size`, the longest first.
pub(super) fn rows(labels: &[Label], size: [f64; 2]) -> Vec<Row> {
    let mut count: HashMap<&str, usize> = HashMap::new();
    for label in labels {
        *count.entry(&label.text).or_default() += 1;
    }
    let mut kinds: HashMap<String, Vec<(f64, &Label)>> = HashMap::new();
    for label in labels.iter().filter(|l| count.get(l.text.as_str()).is_some_and(|n| *n <= MOST_ALIKE)) {
        if let Some((kind, value)) = place(&label.text) {
            kinds.entry(kind).or_default().push((value, label));
        }
    }
    let mut found: Vec<Row> = Vec::new();
    for (kind, members) in &mut kinds {
        members.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.at[0].total_cmp(&b.1.at[0])).then(a.1.at[1].total_cmp(&b.1.at[1])));
        let mut values: Vec<f64> = members.iter().map(|m| m.0).collect();
        values.dedup();
        let mut used: HashSet<(usize, usize)> = HashSet::new();
        for i in 0..members.len() {
            // Neighbours in a row are close in order too, though a letter or two may be left out.
            let last = values.get(values.partition_point(|v| *v <= members[i].0) + 2).or(values.last()).copied().unwrap_or_default();
            for j in i + 1..members.len() {
                if members[j].0 > last {
                    break;
                }
                if members[j].0 == members[i].0 || used.contains(&(i, j)) {
                    continue;
                }
                let Some(row) = in_line(members, i, j) else { continue };
                for (n, a) in row.iter().enumerate() {
                    used.extend(row[n + 1..].iter().map(|b| (*a, *b)));
                }
                let Some(&first) = row.first() else { continue };
                let places: Vec<(f64, SheetPoint)> = row.iter().map(|m| (members[*m].0, members[*m].1.at)).collect();
                let along = direction(&places, members[first].1.height);
                found.push(Row {
                    kind: kind.clone(),
                    along,
                    zones: is_zones(&places, along, size),
                    labels: row.iter().map(|m| (members[*m].1.text.clone(), members[*m].1.at)).collect(),
                    height: members[first].1.height,
                });
            }
        }
    }
    let reach = |r: &Row| r.labels.first().zip(r.labels.last()).map_or(0.0, |(a, b)| pdfcraft_measure::distance(a.1, b.1));
    // The same sheet always gives the same order.
    found.sort_by(|a, b| {
        let score = |r: &Row| reach(r) * (r.labels.len() - 1) as f64;
        score(b).total_cmp(&score(a)).then_with(|| a.labels[0].0.cmp(&b.labels[0].0)).then(a.labels[0].1[0].total_cmp(&b.labels[0].1[0]))
    });
    // Tables of marks make rows too, by the hundred: a grid of three lines comes after them.
    found.truncate(MOST_ROWS);
    found
}

/// The way a row runs: along the line most of its labels are exactly on, as a bubble that would touch
/// the next is drawn a little aside. Of equals, the one nearest to a round angle.
fn direction(row: &[(f64, SheetPoint)], height: f64) -> SheetPoint {
    let mut best = ((0, f64::MIN), [1.0, 0.0]);
    for (i, (_, a)) in row.iter().enumerate() {
        for (_, b) in &row[i + 1..] {
            let span = sub(*b, *a);
            let length = span[0].hypot(span[1]);
            let along = [span[0] / length, span[1] / length];
            let on = row.iter().filter(|(_, p)| cross(along, sub(*p, *a)).abs() < height * 0.05).count();
            let degrees = along[1].atan2(along[0]).to_degrees();
            // How far from round, but the longer the line the surer its angle.
            let round = -((degrees / 15.0 - (degrees / 15.0).round()).abs() * 15.0).max(0.02) - 1.0 / length;
            if (on, round) > best.0 {
                best = ((on, round), along);
            }
        }
    }
    best.1
}

/// The members in line with `i` and `j` that are in order along it, as many as there are.
fn in_line(members: &[(f64, &Label)], i: usize, j: usize) -> Option<Vec<usize>> {
    let height = members[i].1.height;
    let alike = |m: &(f64, &Label)| (m.1.height / height - 1.0).abs() < 0.25;
    if !alike(&members[j]) {
        return None;
    }
    let mut row = vec![i, j];
    // Two neighbours give the direction roughly: the ends of what is in line with them give it better.
    for _ in 0..4 {
        let (from, to) = (members[*row.first()?].1.at, members[*row.last()?].1.at);
        let span = sub(to, from);
        let length = span[0].hypot(span[1]);
        if length < height * 2.0 {
            return None;
        }
        let along = [span[0] / length, span[1] / length];
        let mut near: Vec<(f64, usize)> = members
            .iter()
            .enumerate()
            .filter(|(_, m)| alike(m) && cross(along, sub(m.1.at, from)).abs() <= height * 0.6)
            .map(|(n, m)| (dot(along, sub(m.1.at, from)), n))
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        let better = in_order(&near, members);
        if better.len() < 2 || better == row {
            break;
        }
        row = better;
    }
    (row.contains(&i) && row.contains(&j) && row.len() >= 2).then_some(row)
}

/// The longest run of `near`, which is sorted along a line, whose values rise.
fn in_order(near: &[(f64, usize)], members: &[(f64, &Label)]) -> Vec<usize> {
    // For each: how long the longest that ends with it is, and the one before.
    let mut best: Vec<(usize, Option<usize>)> = Vec::with_capacity(near.len());
    for (n, (_, m)) in near.iter().enumerate() {
        let before = (0..n).filter(|b| members[near[*b].1].0 < members[*m].0).max_by_key(|b| (best[*b].0, *b));
        best.push((before.map_or(1, |b| best[b].0 + 1), before));
    }
    let mut at = (0..best.len()).max_by_key(|n| best[*n].0);
    let mut run = Vec::new();
    while let Some(n) = at {
        run.push(near[n].1);
        at = best[n].1;
    }
    run.reverse();
    run
}

/// A row of one sheet laid on a row of the other.
struct Fit<'a> {
    from: &'a Row,
    to: &'a Row,
    scale: f64,
    /// The labels that fall in place, where each is on both.
    labels: Vec<(SheetPoint, SheetPoint)>,
    /// How long they are on each sheet, from the first to the last.
    reach: [f64; 2],
}

/// The ways `from` fits `to`: each with two labels at least.
fn fits<'a>(from: &'a Row, to: &'a Row) -> Vec<Fit<'a>> {
    let shared: Vec<(SheetPoint, SheetPoint)> =
        from.labels.iter().filter_map(|(name, a)| to.labels.iter().find(|(n, _)| n == name).map(|(_, b)| (*a, *b))).collect();
    let on = |(a, b): &(SheetPoint, SheetPoint)| (dot(*a, from.along), dot(*b, to.along));
    let mut found: Vec<Fit> = Vec::new();
    let mut seen: HashSet<Vec<usize>> = HashSet::new();
    for i in 0..shared.len() {
        for j in i + 1..shared.len() {
            let ((a, b), (c, d)) = (on(&shared[i]), on(&shared[j]));
            let scale = (d - b) / (c - a);
            if !(0.01..=100.0).contains(&scale) {
                continue;
            }
            let agree: Vec<usize> = (0..shared.len())
                .filter(|n| {
                    let (p, q) = on(&shared[*n]);
                    (b + (p - a) * scale - q).abs() <= OUT * (1.0 + scale)
                })
                .collect();
            let (Some(&first), Some(&last)) = (agree.first(), agree.last()) else { continue };
            let (first, last) = (on(&shared[first]), on(&shared[last]));
            let labels = agree.iter().map(|n| shared[*n]).collect();
            if seen.insert(agree) {
                found.push(Fit { from, to, scale: (last.1 - first.1) / (last.0 - first.0), labels, reach: [last.0 - first.0, last.1 - first.1] });
            }
        }
    }
    found
}

/// How a plan's grid lies on another's.
#[derive(Clone, Debug)]
pub(super) struct GridFit {
    pub alignment: Alignment,
    /// How many grid lines of the two are together.
    pub labels: usize,
    /// The corners, on the sheet that is laid, between which its labels were found.
    pub reach: [SheetPoint; 2],
    pub score: f64,
}

/// The ways the rows of a sheet fit those of another, the best first. `sizes` are the sheets' own.
pub(super) fn align(from: &[Row], to: &[Row], sizes: [[f64; 2]; 2]) -> Vec<GridFit> {
    let [large, base] = sizes.map(|[w, h]| w.hypot(h));
    let all: Vec<Fit> = from
        .iter()
        .flat_map(|a| to.iter().filter(|b| a.kind == b.kind).flat_map(move |b| fits(a, b)))
        // A key plan is small on its sheet.
        .filter(|f| f.reach[0] >= large * 0.05 && f.reach[1] >= base * 0.02)
        .collect();
    let mut found: Vec<GridFit> = Vec::new();
    for (i, a) in all.iter().enumerate() {
        for b in &all[i + 1..] {
            // Numbers one way and letters the other, both turned the same, not mirrored, and of one scale.
            let turns = [a, b].map(|f| apart(f.to.degrees(), f.from.degrees()));
            let good = a.labels.len().max(b.labels.len()) >= 3
                && dot(a.from.along, b.from.along).abs() < 0.02
                && dot(a.to.along, b.to.along).abs() < 0.02
                && apart(turns[0], turns[1]).abs() < TURNS_APART
                && (a.scale / b.scale - 1.0).abs() < SCALES_APART;
            if !good {
                continue;
            }
            let turn = turns[0] + apart(turns[1], turns[0]) * b.reach[0] / (a.reach[0] + b.reach[0]);
            let Some(alignment) = settle(a, b, turn) else { continue };
            let score = (a.labels.len() - 1) as f64
                * (b.labels.len() - 1) as f64
                * (a.reach[0] / large * b.reach[0] / large * a.reach[1] / base * b.reach[1] / base).sqrt();
            // Frames alike lie on each other whatever the plans in them do: only when nothing else fits.
            let score = if [a, b].iter().any(|f| f.from.zones || f.to.zones) { score * 1e-4 } else { score };
            let mut reach = [[f64::MAX; 2], [f64::MIN; 2]];
            for (row, other) in [(a, b), (b, a)] {
                // Along its own row only: across it, a label is out at the end of its line.
                let across = other.labels.first().map_or([0.0; 2], |l| l.0);
                for (p, _) in &row.labels {
                    let along = dot(sub(*p, across), row.from.along);
                    let at = [across[0] + along * row.from.along[0], across[1] + along * row.from.along[1]];
                    for axis in 0..2 {
                        if row.from.along[axis].abs() > 0.5 {
                            reach[0][axis] = reach[0][axis].min(at[axis]);
                            reach[1][axis] = reach[1][axis].max(at[axis]);
                        }
                    }
                }
            }
            found.push(GridFit { alignment, labels: a.labels.len() + b.labels.len(), reach, score });
        }
    }
    found.sort_by(|a, b| b.score.total_cmp(&a.score));
    found
}

/// The placement that turns by `turn` degrees and brings the labels of both fits nearest, each along
/// its own row: a bubble is as large on paper at every scale, so across the row it is out.
fn settle(a: &Fit, b: &Fit, turn: f64) -> Option<Alignment> {
    // Plans are drawn straight, or turned by a round angle: a hair more comes from the labels.
    let round = (turn / 15.0).round() * 15.0;
    let turn = if (turn - round).abs() < 0.12 { round } else { turn };
    let (sin, cos) = match (round == turn, turn.rem_euclid(360.0) as i64) {
        (true, 0) => (0.0, 1.0),
        (true, 90) => (1.0, 0.0),
        (true, 180) => (0.0, -1.0),
        (true, 270) => (-1.0, 0.0),
        _ => turn.to_radians().sin_cos(),
    };
    let turned = |p: SheetPoint| [p[0] * cos - p[1] * sin, p[0] * sin + p[1] * cos];
    let first = turned(a.from.along);
    // Straight across the first row, the way the second runs.
    let mut second = [-first[1], first[0]];
    if dot(second, turned(b.from.along)) < 0.0 {
        second = [-second[0], -second[1]];
    }
    let rows =
        [(a, first), (b, second)].map(|(fit, axis)| fit.labels.iter().map(|(p, q)| (dot(turned(*p), axis), dot(*q, axis))).collect::<Vec<_>>());
    let (scale, offset) = super::labels::common_scale(&rows)?;
    let off = |row: &[(f64, f64)], offset: f64| row.iter().all(|(p, q)| (p * scale + offset - q).abs() <= OUT * (1.0 + scale) * 2.0);
    if !off(&rows[0], offset[0]) || !off(&rows[1], offset[1]) {
        return None;
    }
    let (a, b) = (scale * cos, scale * sin);
    Some(Alignment([a, b, -b, a, offset[0] * first[0] + offset[1] * second[0], offset[0] * first[1] + offset[1] * second[1]]))
}

/// The part of a sheet inside its bubbles: `whole` cut back at each row of labels that lies beyond
/// `reach`, where the plan's own labels end.
pub(super) fn inside(rows: &[Row], reach: [SheetPoint; 2], whole: [SheetPoint; 2]) -> [SheetPoint; 2] {
    let mut inside = whole;
    for row in rows {
        for axis in 0..2 {
            // A row across this axis, with two labels in the plan's reach at least.
            let other = 1 - axis;
            if row.along[axis].abs() > 0.02 {
                continue;
            }
            let along = |p: &SheetPoint| p[other] >= reach[0][other] - 1.0 && p[other] <= reach[1][other] + 1.0;
            if row.labels.iter().filter(|(_, p)| along(p)).count() < 2 {
                continue;
            }
            let Some((_, at)) = row.labels.first() else { continue };
            let bubble = row.height * 1.5;
            if at[axis] < reach[0][axis] {
                inside[0][axis] = inside[0][axis].max(at[axis] + bubble);
            } else if at[axis] > reach[1][axis] {
                inside[1][axis] = inside[1][axis].min(at[axis] - bubble);
            }
        }
    }
    inside
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the grid lines of a building are: numbers along x, letters along y, bays of all sizes.
    const X: [f64; 9] = [0.0, 60.0, 144.0, 228.0, 312.0, 396.0, 516.0, 600.0, 684.0];
    const Y: [f64; 7] = [0.0, 84.0, 168.0, 228.0, 312.0, 396.0, 450.0];
    const LETTERS: [&str; 7] = ["G", "H", "J", "K", "L", "M", "N"];

    const SIZE: [f64; 2] = [1200.0, 800.0];

    /// The labels of the grid lines `x` and `y`, drawn by `place` with bubbles `bubble` out.
    fn sheet(x: std::ops::Range<usize>, y: std::ops::Range<usize>, bubble: f64, place: Alignment) -> Vec<Label> {
        let label = |text: String, at: SheetPoint| Label { text, at: place.apply(at), height: 10.0 };
        let (left, below) = (X[x.start] - bubble, Y[y.start] - bubble);
        let mut all: Vec<Label> = x.map(|i| label(format!("{}", i + 1), [X[i], below])).collect();
        all.extend(y.map(|i| label(LETTERS[i].into(), [left, Y[i]])));
        all
    }

    fn turned(scale: f64, degrees: f64, at: SheetPoint) -> Alignment {
        let (sin, cos) = degrees.to_radians().sin_cos();
        Alignment([scale * cos, scale * sin, -scale * sin, scale * cos, at[0], at[1]])
    }

    fn best(from: &[Label], to: &[Label]) -> Option<GridFit> {
        align(&rows(from, SIZE), &rows(to, SIZE), [SIZE; 2]).into_iter().next()
    }

    /// What takes the building as `from` draws it to where `to` does.
    fn check(from: Alignment, to: Alignment, found: Alignment) {
        for p in [[0.0, 0.0], [684.0, 450.0], [300.0, 100.0]] {
            let (want, got) = (to.apply(p), found.apply(from.apply(p)));
            assert!(pdfcraft_measure::distance(want, got) < 0.05, "{want:?} {got:?}");
        }
    }

    #[test]
    fn a_part_plan_fits_its_place_on_the_overall_plan() {
        let (overall, part) = (turned(1.0, 0.0, [100.0, 120.0]), turned(4.0, 0.0, [-800.0, -900.0]));
        let found = best(&sheet(3..7, 2..5, 10.0, part), &sheet(0..9, 0..7, 30.0, overall)).expect("a fit");
        check(part, overall, found.alignment);
        assert_eq!(found.labels, 7);
    }

    /// The bubble of one of three lines is drawn aside, to clear another.
    #[test]
    fn a_bubble_out_of_line_does_not_turn_the_plan() {
        let (overall, part) = (turned(1.0, 0.0, [100.0, 120.0]), turned(4.0, 0.0, [-1900.0, -900.0]));
        let mut labels = sheet(6..9, 2..6, 10.0, part);
        labels[2].at[1] -= 4.0;
        let found = best(&labels, &sheet(0..9, 0..7, 30.0, overall)).expect("a fit");
        check(part, overall, found.alignment);
    }

    #[test]
    fn a_plan_turned_on_its_sheet_fits_too() {
        for degrees in [45.0, 90.0, 180.0, -135.0, 30.0] {
            let (overall, part) = (turned(1.0, 0.0, [100.0, 120.0]), turned(0.8, degrees, [500.0, 300.0]));
            let found = best(&sheet(0..9, 0..7, 20.0, part), &sheet(0..9, 0..7, 30.0, overall)).expect("a fit");
            check(part, overall, found.alignment);
        }
    }

    /// The zones along the frame, a key plan in the corner and the words of a title block, on both.
    #[test]
    fn what_every_sheet_has_is_not_the_grid() {
        let (overall, part) = (turned(1.0, 0.0, [100.0, 120.0]), turned(3.0, 0.0, [-500.0, -100.0]));
        let mut sheets = [sheet(2..6, 1..5, 12.0, part), sheet(0..9, 0..7, 30.0, overall)];
        for sheet in &mut sheets {
            let mut add = |text: String, at: SheetPoint| sheet.push(Label { text, at, height: 10.0 });
            for i in 0..14u8 {
                add(format!("{}", i + 1), [80.0 * f64::from(i) + 40.0, 5.0]);
                add(char::from(b'A' + i).to_string(), [5.0, 55.0 * f64::from(i) + 20.0]);
            }
            for (i, x) in X.iter().enumerate() {
                add(format!("{}", i + 1), [1100.0 + x * 0.05, 700.0]);
            }
            for (i, letter) in LETTERS.iter().enumerate() {
                add((*letter).into(), [1090.0, 710.0 + Y[i] * 0.05]);
            }
        }
        let found = best(&sheets[0], &sheets[1]).expect("a fit");
        check(part, overall, found.alignment);
    }

    #[test]
    fn grids_with_nothing_in_common_do_not_fit() {
        let place = turned(1.0, 0.0, [100.0, 120.0]);
        assert!(best(&sheet(0..4, 0..3, 20.0, place), &sheet(5..9, 3..7, 20.0, place)).is_none());
        // Evenly spaced zones are not this building.
        let zones: Vec<Label> = (0..8u8)
            .flat_map(|i| {
                [(format!("{}", i + 1), [70.0 * f64::from(i), 0.0]), (char::from(b'G' + i).to_string(), [0.0, 77.0 * f64::from(i)])]
                    .map(|(text, at)| Label { text, at, height: 10.0 })
            })
            .collect();
        assert!(best(&zones, &sheet(0..9, 0..7, 20.0, place)).is_none());
    }

    #[test]
    fn the_bubbles_are_cut_away() {
        let part = turned(1.0, 0.0, [100.0, 120.0]);
        let labels = sheet(2..6, 1..5, 30.0, part);
        let found = best(&labels, &sheet(0..9, 0..7, 30.0, part)).expect("a fit");
        let cut = inside(&rows(&labels, SIZE), found.reach, [[0.0, 0.0], [1200.0, 800.0]]);
        assert_eq!(cut, [[144.0 + 100.0 - 30.0 + 15.0, 84.0 + 120.0 - 30.0 + 15.0], [1200.0, 800.0]]);
    }

    #[test]
    fn grid_names_have_a_kind_and_an_order() {
        let of = |t| place(t).map(|(kind, value)| (kind, (value * 30.0).round()));
        assert_eq!(of("7"), Some(("#".into(), 210.0)));
        assert_eq!(of("7A"), Some(("#".into(), 211.0)));
        assert_eq!(of("S-H20"), None);
        assert_eq!(of("H-20"), Some(("H-#".into(), 600.0)));
        assert_eq!((of("AB").unwrap().1 > of("AA").unwrap().1, of("A").unwrap().0), (true, "1".into()));
        for word in ["8400", "400", "Wall", "B61UX", "22.700", ""] {
            assert_eq!(of(word), None, "{word}");
        }
    }
}
