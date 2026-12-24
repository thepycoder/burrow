//! The navigator's graph as the window reads it: children in order, which
//! node a thread belongs to, the path from its goal down to it, and what is
//! live today and what is dormant.

use std::collections::{HashMap, HashSet};

use burrow_protocol::ThreadId;
use burrow_protocol::navigator::{NavNode, NodeState};

/// A thread as the window knows it: its name and its parent thread.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ThreadInfo {
    pub title: String,
    pub parent: Option<ThreadId>,
}

/// The nodes, indexed.
pub struct Graph<'a> {
    pub nodes: HashMap<&'a str, &'a NavNode>,
    children: HashMap<&'a str, Vec<&'a NavNode>>,
    pub roots: Vec<&'a NavNode>,
}

fn sort(v: &mut [&NavNode]) {
    v.sort_by(|a, b| (a.order, a.created_at, &a.id).cmp(&(b.order, b.created_at, &b.id)));
}

impl<'a> Graph<'a> {
    pub fn new(nodes: &'a [NavNode]) -> Self {
        let by_id: HashMap<&str, &NavNode> = nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let mut children: HashMap<&str, Vec<&NavNode>> = HashMap::new();
        let mut roots = Vec::new();
        for n in nodes {
            // A parent that isn't there, or a loop back to itself: a root.
            match n
                .parent
                .as_deref()
                .filter(|p| *p != n.id && by_id.contains_key(p))
            {
                Some(p) => children.entry(p).or_default().push(n),
                None => roots.push(n),
            }
        }
        for v in children.values_mut() {
            sort(v);
        }
        sort(&mut roots);
        Graph {
            nodes: by_id,
            children,
            roots,
        }
    }

    pub fn children(&self, id: &str) -> &[&'a NavNode] {
        self.children.get(id).map(Vec::as_slice).unwrap_or(&[])
    }

    /// From its root down to `id` (both included). Stops at a loop.
    pub fn path(&self, id: &str) -> Vec<&'a NavNode> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut cur = self.nodes.get(id).copied();
        while let Some(n) = cur {
            if !seen.insert(n.id.as_str()) {
                break;
            }
            out.push(n);
            cur = n.parent.as_deref().and_then(|p| self.nodes.get(p).copied());
        }
        out.reverse();
        out
    }

    fn depth(&self, id: &str) -> usize {
        self.path(id).len()
    }

    /// The node thread `id` belongs to: the deepest that names it, else
    /// the deepest naming the nearest thread above it (its parent, then
    /// that one's parent...).
    pub fn node_of(
        &self,
        id: &str,
        threads: &HashMap<ThreadId, ThreadInfo>,
    ) -> Option<&'a NavNode> {
        let mut cur = Some(id.to_string());
        let mut seen = HashSet::new();
        while let Some(t) = cur {
            if !seen.insert(t.clone()) {
                break;
            }
            let best = self
                .nodes
                .values()
                .filter(|n| n.threads.contains(&t))
                .max_by_key(|n| (self.depth(&n.id), n.updated_at, n.id.clone()))
                .copied();
            if best.is_some() {
                return best;
            }
            cur = threads.get(&t).and_then(|i| i.parent.clone());
        }
        None
    }

    /// The node and everything below it.
    pub fn subtree(&self, id: &str) -> Vec<&'a NavNode> {
        let mut out = Vec::new();
        let mut stack: Vec<&NavNode> = self.nodes.get(id).copied().into_iter().collect();
        let mut seen = HashSet::new();
        while let Some(n) = stack.pop() {
            if !seen.insert(n.id.as_str()) {
                continue;
            }
            out.push(n);
            stack.extend(self.children(&n.id).iter().rev());
        }
        out
    }

    /// Something in it or below is being worked on, blocked or waits on
    /// the user.
    pub fn live(&self, id: &str) -> bool {
        self.subtree(id).iter().any(|n| is_live(n.state))
    }

    /// A root that wasn't touched today and has nothing live goes in the
    /// folded "Dormant" part.
    pub fn dormant(&self, root: &str, day_start: i64) -> bool {
        !self
            .subtree(root)
            .iter()
            .any(|n| is_live(n.state) || n.updated_at >= day_start)
    }
}

pub fn is_live(s: NodeState) -> bool {
    matches!(
        s,
        NodeState::Active | NodeState::Blocked | NodeState::Waiting
    )
}

/// Finished with: done, parked or dropped.
pub fn is_settled(s: NodeState) -> bool {
    matches!(s, NodeState::Done | NodeState::Parked | NodeState::Dropped)
}

/// When today started, in Unix ms: 04:00 local, so a late night still
/// counts as the day before.
pub fn day_start(now_ms: i64) -> i64 {
    use chrono::{Duration, Local, TimeZone};
    let Some(now) = Local.timestamp_millis_opt(now_ms).single() else {
        return now_ms - 24 * 3_600_000;
    };
    let shifted = now - Duration::hours(4);
    let midnight = shifted
        .date_naive()
        .and_hms_opt(4, 0, 0)
        .expect("04:00 exists");
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map(|d| d.timestamp_millis())
        .unwrap_or(now_ms - 24 * 3_600_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use burrow_protocol::navigator::NodeKind;

    fn node(
        id: &str,
        parent: Option<&str>,
        state: NodeState,
        threads: &[&str],
        at: i64,
    ) -> NavNode {
        NavNode {
            id: id.into(),
            parent: parent.map(str::to_string),
            title: id.into(),
            kind: NodeKind::Step,
            state,
            note: None,
            threads: threads.iter().map(|t| t.to_string()).collect(),
            suggest: None,
            order: 0,
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn a_branch_without_a_node_belongs_to_its_parents() {
        let nodes = vec![
            node("g", None, NodeState::Active, &["root"], 1),
            node("s", Some("g"), NodeState::Active, &["root"], 2),
        ];
        let g = Graph::new(&nodes);
        let mut threads = HashMap::new();
        threads.insert(
            "branch".to_string(),
            ThreadInfo {
                title: "b".into(),
                parent: Some("root".into()),
            },
        );
        // The deepest node naming the parent thread.
        assert_eq!(g.node_of("branch", &threads).unwrap().id, "s");
        assert_eq!(
            g.path("s")
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            ["g", "s"]
        );
        assert!(g.node_of("elsewhere", &threads).is_none());
    }

    #[test]
    fn untouched_settled_goals_are_dormant() {
        let nodes = vec![
            node("old", None, NodeState::Done, &[], 10),
            node("busy", None, NodeState::Open, &[], 10),
            node("b1", Some("busy"), NodeState::Blocked, &[], 10),
            node("new", None, NodeState::Open, &[], 500),
        ];
        let g = Graph::new(&nodes);
        assert!(g.dormant("old", 100));
        assert!(!g.dormant("busy", 100));
        assert!(!g.dormant("new", 100));
    }

    #[test]
    fn loops_end() {
        let mut a = node("a", Some("b"), NodeState::Open, &[], 1);
        let b = node("b", Some("a"), NodeState::Open, &[], 1);
        a.parent = Some("b".into());
        let nodes = vec![a, b];
        let g = Graph::new(&nodes);
        assert!(g.path("a").len() <= 2);
    }

    #[test]
    fn the_day_starts_at_four() {
        use chrono::{Local, TimeZone};
        let at = |h: u32| {
            Local
                .with_ymd_and_hms(2026, 12, 24, h, 30, 0)
                .unwrap()
                .timestamp_millis()
        };
        let four = Local
            .with_ymd_and_hms(2026, 12, 24, 4, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(day_start(at(10)), four);
        assert_eq!(day_start(at(2)), four - 24 * 3_600_000);
    }
}
