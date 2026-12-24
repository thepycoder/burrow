//! Where everything sits on the map (docs/CANVAS.md, "Layout").
//!
//! Each group (a topic, or the loose sessions) gets a direction from the
//! middle when the map first sees it, and keeps it: the golden angle times
//! its place in the order groups appeared. The newest group is placed first,
//! nearest the middle; every older one goes as near the middle as it can
//! along its own direction without covering a newer one. So a new topic
//! pushes the others outward a little, but never round: a topic is always
//! found in the same direction, at most a bit further out.
//!
//! The trees of a group follow the same rule around the group's centre, and
//! a tree's branches hang below its root, indented by depth.
//!
//! Only the order things appeared in is kept ([`Places`], in a file of the
//! map's own); positions follow from it and from the sizes of the trees.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use burrow_protocol::ThreadId;
use serde::{Deserialize, Serialize};

use crate::feed::{Feed, Node};

pub const CARD_W: f32 = 280.0;
pub const CARD_H: f32 = 66.0;
/// Between a card and the next one down.
const ROW_GAP: f32 = 10.0;
/// Each level of branches, to the right.
pub const INDENT: f32 = 26.0;
/// Kept free around a tree, and around a group's cloud.
const TREE_PAD: f32 = 22.0;
const CLOUD_PAD: f32 = 90.0;
/// How far a tree or a group is pushed outward at a time while it covers
/// another.
const STEP: f32 = 12.0;
/// Groups may overlap this much of their radii: clouds, not boxes.
const OVERLAP: f32 = 0.88;
const GOLDEN: f32 = 2.399_963;

/// The order groups and trees appeared in, and the last view: what the map
/// keeps between runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Places {
    next: u64,
    /// Each group's place in the order.
    groups: HashMap<String, u64>,
    /// Each tree's group and place in the order.
    trees: HashMap<ThreadId, (String, u64)>,
    #[serde(default)]
    pub camera: Option<Camera>,
    /// The old layout (a cloud per topic) instead of zones.
    #[serde(default)]
    pub clouds: bool,
    /// Where it is kept: only what [`Places::load`] read is saved.
    #[serde(skip)]
    file: Option<PathBuf>,
}

/// What the map looked at: the point in the middle of the pane (in map
/// points from the middle of everything) and the zoom.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Camera {
    pub scale: f32,
    pub center: [f32; 2],
}

impl Places {
    /// `<data dir>/canvas.json`, next to Burrow's own data.
    pub fn path() -> Option<PathBuf> {
        let dir = std::env::var_os("BURROW_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::data_dir().map(|d| d.join("burrow")))?;
        Some(dir.join("canvas.json"))
    }

    pub fn load() -> Places {
        let Some(path) = Self::path() else {
            return Places::default();
        };
        let mut p: Places = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        p.file = Some(path);
        p
    }

    pub fn save(&self) {
        let Some(path) = &self.file else { return };
        let Ok(json) = serde_json::to_vec(self) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    fn take(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Gives groups and trees the map hasn't seen their place in the order,
    /// the least recently active first (so the latest ends up nearest the
    /// middle). A tree that moved to another group starts there as its
    /// newest. True when anything changed.
    pub fn assign(&mut self, feed: &Feed) -> bool {
        let mut changed = false;
        let mut new: Vec<_> = feed
            .groups
            .iter()
            .filter(|g| !self.groups.contains_key(&g.key))
            .collect();
        new.sort_by_key(|g| g.latest);
        for g in new {
            let n = self.take();
            self.groups.insert(g.key.clone(), n);
            changed = true;
        }
        let mut new: Vec<(&str, &Node)> = feed
            .groups
            .iter()
            .flat_map(|g| g.trees.iter().map(move |t| (g.key.as_str(), t)))
            .filter(|(g, t)| self.trees.get(&t.id).is_none_or(|(at, _)| at != g))
            .collect();
        new.sort_by_key(|(_, t)| t.latest);
        for (g, t) in new {
            let n = self.take();
            self.trees.insert(t.id.clone(), (g.to_string(), n));
            changed = true;
        }
        changed
    }

    fn group_order(&self, key: &str) -> u64 {
        self.groups.get(key).copied().unwrap_or(u64::MAX)
    }

    fn tree_order(&self, id: &str) -> u64 {
        self.trees.get(id).map_or(u64::MAX, |(_, n)| *n)
    }
}

/// One card: its thread's top-left corner on the map, and how deep a
/// branch it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub id: ThreadId,
    pub at: [f32; 2],
    pub depth: usize,
    pub parent: Option<ThreadId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GroupPlace {
    pub key: String,
    pub center: [f32; 2],
    /// Reaches past every card in it.
    pub radius: f32,
    /// Each tree's middle, with its root's id and thread count.
    pub trees: Vec<([f32; 2], ThreadId, usize)>,
    /// Where its name goes, when not above its cards (zones: past its
    /// outer end).
    pub label: Option<[f32; 2]>,
}

/// Where everything is, in map points from the middle of everything.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layout {
    pub groups: Vec<GroupPlace>,
    pub cards: Vec<Card>,
    /// Every card is within this distance of the middle on both axes.
    pub extent: f32,
    /// Zones: each group's outline, as closed-ish polylines.
    pub outlines: Vec<(String, Vec<Vec<[f32; 2]>>)>,
}

impl Layout {
    pub fn card(&self, id: &str) -> Option<&Card> {
        self.cards.iter().find(|c| c.id == id)
    }

    pub fn group(&self, key: &str) -> Option<&GroupPlace> {
        self.groups.iter().find(|g| g.key == key)
    }
}

/// A tree's cards relative to its top-left, depth first, and its size.
pub(crate) fn stack(root: &Node) -> (Vec<Card>, [f32; 2]) {
    fn walk(n: &Node, depth: usize, parent: Option<&str>, out: &mut Vec<Card>) {
        let y = out.len() as f32 * (CARD_H + ROW_GAP);
        out.push(Card {
            id: n.id.clone(),
            at: [depth as f32 * INDENT, y],
            depth,
            parent: parent.map(str::to_string),
        });
        for c in &n.children {
            walk(c, depth + 1, Some(&n.id), out);
        }
    }
    let mut cards = Vec::new();
    walk(root, 0, None, &mut cards);
    let w = cards.iter().map(|c| c.at[0]).fold(0.0, f32::max) + CARD_W;
    let h = cards.len() as f32 * (CARD_H + ROW_GAP) - ROW_GAP;
    (cards, [w, h])
}

fn dir(order: u64) -> [f32; 2] {
    let a = (order % 100_000) as f32 * GOLDEN;
    [a.cos(), a.sin()]
}

/// Rectangles `[x, y, w, h]` overlap (with `pad` kept between them).
pub(crate) fn overlap(a: [f32; 4], b: [f32; 4], pad: f32) -> bool {
    a[0] < b[0] + b[2] + pad
        && b[0] < a[0] + a[2] + pad
        && a[1] < b[1] + b[3] + pad
        && b[1] < a[1] + a[3] + pad
}

/// Lays out `feed`: zones, or (with [`Places::clouds`]) a cloud per group
/// by the order in `places` (which should have [`Places::assign`]ed it).
pub fn layout(feed: &Feed, places: &Places) -> Layout {
    if places.clouds {
        clouds(feed, places)
    } else {
        crate::zones::layout(feed, places)
    }
}

pub(crate) fn group_order(places: &Places, key: &str) -> u64 {
    places.group_order(key)
}

fn clouds(feed: &Feed, places: &Places) -> Layout {
    // Each group's trees around its own middle, newest first.
    // (group, order, cards, trees as (middle, root, cards), radius)
    type Cloud = (
        String,
        u64,
        Vec<Card>,
        Vec<([f32; 2], ThreadId, usize)>,
        f32,
    );
    let mut clouds: Vec<Cloud> = Vec::new();
    for g in &feed.groups {
        let mut trees: Vec<&Node> = g.trees.iter().collect();
        trees.sort_by_key(|t| std::cmp::Reverse(places.tree_order(&t.id)));
        let mut placed: Vec<[f32; 4]> = Vec::new();
        let mut cards = Vec::new();
        let mut mids = Vec::new();
        let mut radius: f32 = 0.0;
        for t in trees {
            let (tree, [w, h]) = stack(t);
            let d = dir(places.tree_order(&t.id));
            let mut r = 0.0;
            let rect = loop {
                let rect = [d[0] * r - w / 2.0, d[1] * r * 0.6 - h / 2.0, w, h];
                if !placed.iter().any(|p| overlap(*p, rect, TREE_PAD)) {
                    break rect;
                }
                r += STEP;
            };
            placed.push(rect);
            for corner in [[rect[0], rect[1]], [rect[0] + w, rect[1] + h]] {
                radius = radius.max(corner[0].hypot(corner[1]));
            }
            mids.push((
                [rect[0] + w / 2.0, rect[1] + h / 2.0],
                t.id.clone(),
                t.count(),
            ));
            cards.extend(tree.into_iter().map(|mut c| {
                c.at = [c.at[0] + rect[0], c.at[1] + rect[1]];
                c
            }));
        }
        clouds.push((
            g.key.clone(),
            places.group_order(&g.key),
            cards,
            mids,
            radius + CLOUD_PAD,
        ));
    }
    // The groups around the middle of everything, newest first.
    clouds.sort_by_key(|c| std::cmp::Reverse(c.1));
    let mut out = Layout::default();
    let mut placed: Vec<([f32; 2], f32)> = Vec::new();
    for (key, order, cards, mids, radius) in clouds {
        let d = dir(order);
        let mut r = 0.0;
        let center = loop {
            let c = [d[0] * r, d[1] * r];
            let free = placed
                .iter()
                .all(|(p, pr)| (p[0] - c[0]).hypot(p[1] - c[1]) >= (pr + radius) * OVERLAP);
            if free {
                break c;
            }
            r += STEP * 4.0;
        };
        placed.push((center, radius));
        let shift = |p: [f32; 2]| [p[0] + center[0], p[1] + center[1]];
        for mut c in cards {
            c.at = shift(c.at);
            out.extent = out
                .extent
                .max(c.at[0].abs().max((c.at[0] + CARD_W).abs()))
                .max(c.at[1].abs().max((c.at[1] + CARD_H).abs()));
            out.cards.push(c);
        }
        out.extent = out
            .extent
            .max(center[0].abs() + radius)
            .max(center[1].abs() + radius);
        out.groups.push(GroupPlace {
            key,
            center,
            radius,
            trees: mids
                .into_iter()
                .map(|(m, id, n)| (shift(m), id, n))
                .collect(),
            label: None,
        });
    }
    // A margin to pan into. The middle stays the middle of the map, so a
    // change of size moves nothing on screen.
    out.extent = (out.extent + 300.0).max(1000.0);
    out
}

/// The ids of every thread on the map.
pub fn ids(layout: &Layout) -> HashSet<&str> {
    layout.cards.iter().map(|c| c.id.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::{Group, LOOSE, Shade};
    use burrow_protocol::ThreadState;

    fn node(id: &str, latest: i64, children: Vec<Node>) -> Node {
        Node {
            id: id.into(),
            title: id.into(),
            quote: None,
            gist: None,
            state: ThreadState::Idle,
            unread: false,
            pinned: false,
            color: None,
            permission: None,
            latest,
            created: latest,
            children,
        }
    }

    fn group(key: &str, latest: i64, trees: Vec<Node>) -> Group {
        Group {
            key: key.into(),
            name: key.into(),
            shade: Shade::Hot,
            latest,
            running: false,
            needs_input: false,
            unread: 0,
            brief: vec![],
            trees,
        }
    }

    fn feed(groups: Vec<Group>) -> Feed {
        Feed {
            groups,
            focus: None,
            dark: Some(true),
        }
    }

    fn angle(p: [f32; 2]) -> f32 {
        p[1].atan2(p[0])
    }

    fn many(prefix: &str, n: usize, at: i64) -> Vec<Node> {
        (0..n)
            .map(|i| node(&format!("{prefix}{i}"), at + i as i64, vec![]))
            .collect()
    }

    #[test]
    fn the_latest_group_is_in_the_middle_and_none_overlap_much() {
        let f = feed(vec![
            group("new", 30, many("n", 5, 30)),
            group("mid", 20, many("m", 8, 20)),
            group("old", 10, many("o", 3, 10)),
            group(LOOSE, 5, many("l", 6, 5)),
        ]);
        let mut p = Places::default();
        assert!(p.assign(&f));
        assert!(!p.assign(&f), "nothing new the second time");
        let l = clouds(&f, &p);
        let new = l.group("new").unwrap();
        assert_eq!(new.center, [0.0, 0.0]);
        for a in &l.groups {
            for b in &l.groups {
                if a.key != b.key {
                    let d = (a.center[0] - b.center[0]).hypot(a.center[1] - b.center[1]);
                    assert!(
                        d >= (a.radius + b.radius) * OVERLAP - 1.0,
                        "{} {}",
                        a.key,
                        b.key
                    );
                }
            }
        }
        // No two cards cover each other.
        for (i, a) in l.cards.iter().enumerate() {
            for b in &l.cards[i + 1..] {
                let ra = [a.at[0], a.at[1], CARD_W, CARD_H];
                let rb = [b.at[0], b.at[1], CARD_W, CARD_H];
                assert!(!overlap(ra, rb, 0.0), "{} {}", a.id, b.id);
            }
        }
    }

    #[test]
    fn a_new_topic_pushes_the_others_out_without_turning_them() {
        let before = feed(vec![
            group("a", 20, many("a", 4, 20)),
            group("b", 10, many("b", 4, 10)),
            group("c", 5, many("c", 4, 5)),
        ]);
        let mut p = Places::default();
        p.assign(&before);
        let l1 = clouds(&before, &p);
        let mut after = before.clone();
        after.groups.insert(0, group("d", 40, many("d", 6, 40)));
        p.assign(&after);
        let l2 = clouds(&after, &p);
        assert_eq!(l2.group("d").unwrap().center, [0.0, 0.0]);
        for k in ["b", "c"] {
            let (g1, g2) = (l1.group(k).unwrap(), l2.group(k).unwrap());
            let (r1, r2) = (
                g1.center[0].hypot(g1.center[1]),
                g2.center[0].hypot(g2.center[1]),
            );
            assert!(r2 >= r1, "{k} moved in");
            assert!(
                (angle(g1.center) - angle(g2.center)).abs() < 1e-3,
                "{k} turned"
            );
        }
    }

    #[test]
    fn a_tree_filed_elsewhere_moves_there_once_as_its_newest() {
        let mut f = feed(vec![
            group("a", 20, many("a", 3, 20)),
            group(LOOSE, 10, vec![node("x", 1, vec![])]),
        ]);
        let mut p = Places::default();
        p.assign(&f);
        let x = f.groups[1].trees.pop().unwrap();
        f.groups[0].trees.push(x);
        assert!(p.assign(&f));
        let l = clouds(&f, &p);
        let a = l.group("a").unwrap();
        // The newest tree of its group goes first, at the middle.
        let x = l.card("x").unwrap();
        let mid = [x.at[0] + CARD_W / 2.0, x.at[1] + CARD_H / 2.0];
        assert!((mid[0] - a.center[0]).abs() < 1.0 && (mid[1] - a.center[1]).abs() < 1.0);
        assert!(!p.assign(&f));
    }

    #[test]
    fn branches_hang_below_their_root_indented() {
        let f = feed(vec![group(
            "a",
            1,
            vec![node(
                "r",
                1,
                vec![
                    node("b1", 1, vec![node("b2", 1, vec![])]),
                    node("b3", 1, vec![]),
                ],
            )],
        )]);
        let mut p = Places::default();
        p.assign(&f);
        let l = clouds(&f, &p);
        let r = l.card("r").unwrap().at;
        let b2 = l.card("b2").unwrap();
        assert_eq!(b2.depth, 2);
        assert_eq!(b2.parent.as_deref(), Some("b1"));
        assert_eq!(b2.at[0] - r[0], 2.0 * INDENT);
        assert!(l.card("b3").unwrap().at[1] > b2.at[1]);
        assert!(l.extent >= 1000.0);
    }
}
