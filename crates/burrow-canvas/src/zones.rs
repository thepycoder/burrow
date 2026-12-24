//! Zones (docs/CANVAS.md, "Layout"): every tree on one plane, the active
//! ones in the middle and the rest outward by when they were made, newest
//! nearest. Each topic owns a wedge of directions, as wide as its share of
//! the threads, so its trees string out along it: a thin tip near the
//! middle where its recent work is, widening outward into its older bulk.
//! A hand-drawn-looking line round each topic's cards shows its zone.
//!
//! Nothing is kept between runs: positions follow from the trees' states
//! and ages, so new trees push older ones outward.

use std::collections::HashMap;
use std::f32::consts::TAU;

use crate::feed::{Feed, Node};
use crate::layout::{CARD_H, CARD_W, Card, GroupPlace, Layout, Places, group_order, overlap, stack};

/// Kept free between trees.
const PAD: f32 = 26.0;
/// How full the disc of trees placed so far is taken to be: lower spreads
/// the map out.
const FILL: f32 = 0.55;
/// Search rings round a tree's wished-for spot.
const STEP: f32 = 18.0;
/// The outline's distance from the cards, and the grid it is traced on.
const HALO: f32 = 34.0;
const GRID: f32 = 24.0;

pub fn layout(feed: &Feed, places: &Places) -> Layout {
    // Each group's wedge: in the order groups appeared, as wide as its
    // share of the threads (at least a little).
    let mut groups: Vec<_> = feed.groups.iter().collect();
    groups.sort_by_key(|g| group_order(places, &g.key));
    let weight = |g: &crate::feed::Group| {
        let n: usize = g.trees.iter().map(Node::count).sum();
        (n as f32).max(3.0)
    };
    let total: f32 = groups.iter().map(|g| weight(g)).sum::<f32>().max(1.0);
    let mut dir: HashMap<&str, f32> = HashMap::new();
    let mut at = 0.0;
    for g in &groups {
        let w = weight(g) / total * TAU;
        dir.insert(g.key.as_str(), at + w / 2.0);
        at += w;
    }

    // Every tree, active first, then newest made first.
    let mut trees: Vec<(&str, &Node)> = feed
        .groups
        .iter()
        .flat_map(|g| g.trees.iter().map(move |t| (g.key.as_str(), t)))
        .collect();
    trees.sort_by_key(|(_, t)| (!t.active(), std::cmp::Reverse(t.created)));

    let mut grid = Grid::default();
    let mut area = 0.0;
    let mut out = Layout::default();
    // Per group: its trees' rectangles and middles.
    let mut rects: HashMap<&str, Vec<[f32; 4]>> = HashMap::new();
    let mut mids: HashMap<&str, Vec<([f32; 2], burrow_protocol::ThreadId, usize)>> =
        HashMap::new();
    for (key, t) in trees {
        let (cards, [w, h]) = stack(t);
        area += (w + PAD) * (h + PAD);
        let r = (area / (std::f32::consts::PI * FILL)).sqrt();
        let a = dir.get(key).copied().unwrap_or(0.0);
        // The first tree sits right in the middle.
        let wish = if grid.rects.is_empty() {
            [0.0, 0.0]
        } else {
            [a.cos() * r, a.sin() * r]
        };
        let rect = grid.place(wish, w, h);
        rects.entry(key).or_default().push(rect);
        mids.entry(key).or_default().push((
            [rect[0] + w / 2.0, rect[1] + h / 2.0],
            t.id.clone(),
            t.count(),
        ));
        for mut c in cards {
            c.at = [c.at[0] + rect[0], c.at[1] + rect[1]];
            out.cards.push(Card { ..c });
        }
    }

    for g in &groups {
        let Some(rs) = rects.get(g.key.as_str()) else {
            continue;
        };
        let a = dir.get(g.key.as_str()).copied().unwrap_or(0.0);
        let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
        let mut reach: f32 = 0.0;
        for r in rs {
            lo = [lo[0].min(r[0]), lo[1].min(r[1])];
            hi = [hi[0].max(r[0] + r[2]), hi[1].max(r[1] + r[3])];
            let m = [r[0] + r[2] / 2.0, r[1] + r[3] / 2.0];
            reach = reach.max(m[0] * a.cos() + m[1] * a.sin());
        }
        let center = [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0];
        let radius = (hi[0] - lo[0]).max(hi[1] - lo[1]) / 2.0;
        let far = reach + 140.0;
        out.groups.push(GroupPlace {
            key: g.key.clone(),
            center,
            radius,
            trees: mids.remove(g.key.as_str()).unwrap_or_default(),
            label: Some([a.cos() * far, a.sin() * far - 12.0]),
        });
        out.outlines.push((g.key.clone(), outline(rs, &out.groups.last().unwrap().trees)));
    }

    for c in &out.cards {
        out.extent = out
            .extent
            .max(c.at[0].abs().max((c.at[0] + CARD_W).abs()))
            .max(c.at[1].abs().max((c.at[1] + CARD_H).abs()));
    }
    for g in &out.groups {
        if let Some(l) = g.label {
            out.extent = out.extent.max(l[0].abs() + 260.0).max(l[1].abs() + 120.0);
        }
    }
    out.extent = (out.extent + 300.0).max(1000.0);
    out
}

/// The placed trees, bucketed so a free spot is quick to test.
#[derive(Default)]
struct Grid {
    rects: Vec<[f32; 4]>,
    cells: HashMap<(i32, i32), Vec<usize>>,
}

const CELL: f32 = 300.0;

impl Grid {
    fn span(r: [f32; 4]) -> impl Iterator<Item = (i32, i32)> {
        let (x0, y0) = (((r[0] - PAD) / CELL).floor() as i32, ((r[1] - PAD) / CELL).floor() as i32);
        let (x1, y1) = (
            ((r[0] + r[2] + PAD) / CELL).floor() as i32,
            ((r[1] + r[3] + PAD) / CELL).floor() as i32,
        );
        (x0..=x1).flat_map(move |x| (y0..=y1).map(move |y| (x, y)))
    }

    fn free(&self, r: [f32; 4]) -> bool {
        Self::span(r).all(|c| {
            self.cells
                .get(&c)
                .is_none_or(|ids| ids.iter().all(|&i| !overlap(self.rects[i], r, PAD)))
        })
    }

    /// The free spot for a `w`×`h` tree nearest `wish` (its middle),
    /// leaning toward the middle of the map; taken.
    fn place(&mut self, wish: [f32; 2], w: f32, h: f32) -> [f32; 4] {
        let rect = |m: [f32; 2]| [m[0] - w / 2.0, m[1] - h / 2.0, w, h];
        let mut d = 0.0;
        let found = loop {
            let n = if d == 0.0 { 1 } else { ((TAU * d / 30.0) as usize).max(8) };
            let mut best: Option<([f32; 4], f32)> = None;
            for i in 0..n {
                let a = i as f32 / n as f32 * TAU;
                let m = [wish[0] + a.cos() * d, wish[1] + a.sin() * d];
                let r = rect(m);
                let inward = m[0].hypot(m[1]);
                if best.is_none_or(|(_, b)| inward < b) && self.free(r) {
                    best = Some((r, inward));
                }
            }
            if let Some((r, _)) = best {
                break r;
            }
            d += STEP;
        };
        let i = self.rects.len();
        self.rects.push(found);
        for c in Self::span(found) {
            self.cells.entry(c).or_default().push(i);
        }
        found
    }
}

/// A line round a group's trees at [`HALO`], with its trees joined by the
/// shortest links between them so it comes out as one shape. Traced with
/// marching squares on a [`GRID`] and chained into polylines.
fn outline(rects: &[[f32; 4]], mids: &[([f32; 2], burrow_protocol::ThreadId, usize)]) -> Vec<Vec<[f32; 2]>> {
    // The links: a minimum spanning tree over the trees' middles.
    let pts: Vec<[f32; 2]> = mids.iter().map(|m| m.0).collect();
    let mut links: Vec<([f32; 2], [f32; 2])> = Vec::new();
    if pts.len() > 1 {
        let mut inside = vec![false; pts.len()];
        let mut best = vec![(f32::MAX, 0usize); pts.len()];
        inside[0] = true;
        for j in 1..pts.len() {
            best[j] = (dist(pts[0], pts[j]), 0);
        }
        for _ in 1..pts.len() {
            let Some(j) = (0..pts.len())
                .filter(|&j| !inside[j])
                .min_by(|&a, &b| best[a].0.total_cmp(&best[b].0))
            else {
                break;
            };
            inside[j] = true;
            links.push((pts[best[j].1], pts[j]));
            for k in 0..pts.len() {
                if !inside[k] {
                    let d = dist(pts[j], pts[k]);
                    if d < best[k].0 {
                        best[k] = (d, j);
                    }
                }
            }
        }
    }
    let field = |p: [f32; 2]| {
        let mut d = f32::MAX;
        for r in rects {
            let dx = (r[0] - p[0]).max(p[0] - r[0] - r[2]).max(0.0);
            let dy = (r[1] - p[1]).max(p[1] - r[1] - r[3]).max(0.0);
            d = d.min(dx.hypot(dy));
        }
        for (a, b) in &links {
            // Links are thinner than the halo round the cards.
            d = d.min(seg_dist(p, *a, *b) + HALO * 0.4);
        }
        d - HALO
    };
    let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
    for r in rects {
        lo = [lo[0].min(r[0]), lo[1].min(r[1])];
        hi = [hi[0].max(r[0] + r[2]), hi[1].max(r[1] + r[3])];
    }
    let m = HALO + 2.0 * GRID;
    let (x0, y0) = (lo[0] - m, lo[1] - m);
    let nx = ((hi[0] - lo[0] + 2.0 * m) / GRID).ceil() as usize + 1;
    let ny = ((hi[1] - lo[1] + 2.0 * m) / GRID).ceil() as usize + 1;
    let mut v = vec![0.0f32; nx * ny];
    for j in 0..ny {
        for i in 0..nx {
            v[j * nx + i] = field([x0 + i as f32 * GRID, y0 + j as f32 * GRID]);
        }
    }
    // Marching squares: segments between points on the grid's edges, each
    // edge named by (i, j, horizontal) so ends can be matched exactly.
    type Edge = (usize, usize, bool);
    let at = |e: Edge| -> [f32; 2] {
        let (i, j, h) = e;
        let (a, b, p, q) = if h {
            (v[j * nx + i], v[j * nx + i + 1], [i, j], [i + 1, j])
        } else {
            (v[j * nx + i], v[(j + 1) * nx + i], [i, j], [i, j + 1])
        };
        let t = if (a - b).abs() < 1e-6 { 0.5 } else { a / (a - b) };
        let p = [x0 + p[0] as f32 * GRID, y0 + p[1] as f32 * GRID];
        let q = [x0 + q[0] as f32 * GRID, y0 + q[1] as f32 * GRID];
        [p[0] + (q[0] - p[0]) * t, p[1] + (q[1] - p[1]) * t]
    };
    let mut segs: Vec<(Edge, Edge)> = Vec::new();
    for j in 0..ny - 1 {
        for i in 0..nx - 1 {
            let inn = |i: usize, j: usize| v[j * nx + i] < 0.0;
            let c = (inn(i, j) as u8)
                | (inn(i + 1, j) as u8) << 1
                | (inn(i + 1, j + 1) as u8) << 2
                | (inn(i, j + 1) as u8) << 3;
            let (top, right, bottom, left) =
                ((i, j, true), (i + 1, j, false), (i, j + 1, true), (i, j, false));
            let pairs: &[(Edge, Edge)] = match c {
                1 | 14 => &[(left, top)],
                2 | 13 => &[(top, right)],
                3 | 12 => &[(left, right)],
                4 | 11 => &[(right, bottom)],
                6 | 9 => &[(top, bottom)],
                7 | 8 => &[(left, bottom)],
                5 => &[(left, top), (right, bottom)],
                10 => &[(top, right), (left, bottom)],
                _ => &[],
            };
            segs.extend_from_slice(pairs);
        }
    }
    // Chain the segments into polylines.
    let mut by_end: HashMap<Edge, Vec<usize>> = HashMap::new();
    for (k, (a, b)) in segs.iter().enumerate() {
        by_end.entry(*a).or_default().push(k);
        by_end.entry(*b).or_default().push(k);
    }
    let mut used = vec![false; segs.len()];
    let mut lines = Vec::new();
    for start in 0..segs.len() {
        if used[start] {
            continue;
        }
        used[start] = true;
        let mut chain = vec![segs[start].0, segs[start].1];
        // Grow from the tail, then from the head.
        for _ in 0..2 {
            loop {
                let end = *chain.last().unwrap();
                let next = by_end
                    .get(&end)
                    .and_then(|ks| ks.iter().copied().find(|&k| !used[k]));
                let Some(k) = next else { break };
                used[k] = true;
                let (a, b) = segs[k];
                chain.push(if a == end { b } else { a });
            }
            chain.reverse();
        }
        let closed = chain.first() == chain.last();
        let mut pts: Vec<[f32; 2]> = chain.into_iter().map(at).collect();
        // Two rounds of corner cutting, for a softer, drawn line.
        for _ in 0..2 {
            pts = chaikin(&pts, closed);
        }
        lines.push(pts);
    }
    lines
}

fn chaikin(p: &[[f32; 2]], closed: bool) -> Vec<[f32; 2]> {
    if p.len() < 3 {
        return p.to_vec();
    }
    let mut out = Vec::with_capacity(p.len() * 2);
    if !closed {
        out.push(p[0]);
    }
    for w in p.windows(2) {
        let (a, b) = (w[0], w[1]);
        out.push([a[0] * 0.75 + b[0] * 0.25, a[1] * 0.75 + b[1] * 0.25]);
        out.push([a[0] * 0.25 + b[0] * 0.75, a[1] * 0.25 + b[1] * 0.75]);
    }
    if closed {
        out.push(out[0]);
    } else {
        out.push(*p.last().unwrap());
    }
    out
}

fn dist(a: [f32; 2], b: [f32; 2]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

fn seg_dist(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let ab = [b[0] - a[0], b[1] - a[1]];
    let len = ab[0] * ab[0] + ab[1] * ab[1];
    let t = if len == 0.0 {
        0.0
    } else {
        (((p[0] - a[0]) * ab[0] + (p[1] - a[1]) * ab[1]) / len).clamp(0.0, 1.0)
    };
    dist(p, [a[0] + ab[0] * t, a[1] + ab[1] * t])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::{Group, Shade};
    use burrow_protocol::ThreadState;

    fn node(id: &str, created: i64, state: ThreadState) -> Node {
        Node {
            id: id.into(),
            title: id.into(),
            quote: None,
            gist: None,
            state,
            unread: false,
            pinned: false,
            color: None,
            permission: None,
            latest: created,
            created,
            children: vec![],
        }
    }

    fn group(key: &str, trees: Vec<Node>) -> Group {
        Group {
            key: key.into(),
            name: key.into(),
            shade: Shade::Hot,
            latest: 0,
            running: false,
            needs_input: false,
            unread: 0,
            brief: vec![],
            trees,
        }
    }

    fn from_middle(l: &Layout, id: &str) -> f32 {
        let c = l.card(id).unwrap();
        (c.at[0] + CARD_W / 2.0).hypot(c.at[1] + CARD_H / 2.0)
    }

    #[test]
    fn active_in_the_middle_then_newest_outward_no_overlaps() {
        let mut a: Vec<Node> = (0..30).map(|i| node(&format!("a{i}"), i, ThreadState::Idle)).collect();
        a.push(node("run", -5, ThreadState::Running));
        let b: Vec<Node> = (0..20).map(|i| node(&format!("b{i}"), i * 2, ThreadState::Idle)).collect();
        let f = Feed { groups: vec![group("a", a), group("b", b)], focus: None, dark: Some(true) };
        let l = layout(&f, &Places::default());
        assert!(from_middle(&l, "run") < 1.0, "the active one is in the middle");
        assert!(from_middle(&l, "a29") < from_middle(&l, "a0"));
        assert!(from_middle(&l, "b19") < from_middle(&l, "b0"));
        for (i, x) in l.cards.iter().enumerate() {
            for y in &l.cards[i + 1..] {
                let (rx, ry) = ([x.at[0], x.at[1], CARD_W, CARD_H], [y.at[0], y.at[1], CARD_W, CARD_H]);
                assert!(!overlap(rx, ry, 0.0), "{} {}", x.id, y.id);
            }
        }
        assert_eq!(l.outlines.len(), 2);
        assert!(l.outlines.iter().all(|(_, lines)| !lines.is_empty()));
    }
}
