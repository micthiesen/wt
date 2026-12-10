use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainMember {
    pub slug: String,
    pub branch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
}

impl ChainMember {
    pub fn new(
        slug: impl Into<String>,
        branch: impl Into<String>,
        base_branch: Option<String>,
    ) -> Self {
        Self {
            slug: slug.into(),
            branch: branch.into(),
            base_branch,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackNode {
    pub stack_id: String,
    pub slug: String,
    pub branch: String,
    pub depth: usize,
    pub lane: usize,
    pub parent_branch: Option<String>,
    pub index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackLayout {
    pub stack_id: String,
    pub nodes: Vec<StackNode>,
    pub by_branch: BTreeMap<String, StackNode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackIndexEntry {
    pub layout_index: usize,
    pub node: StackNode,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StackIndex {
    pub by_branch: BTreeMap<String, StackIndexEntry>,
    pub layouts: Vec<StackLayout>,
}

/// Infer stacks by following each live member's recorded fork base. `trunk`
/// is explicit so this core transform does not depend on global configuration.
pub fn build_stack_index(members: &[ChainMember], trunk: &str) -> StackIndex {
    stack_index(members, trunk, &|_| false)
}

/// [`build_stack_index`] for display and for moving rows between sections,
/// where a member whose own work has landed is no longer a parent: it is a
/// single, and the members based on it become roots (they still name it as
/// their parent branch, so they read as needing a restack onto trunk).
/// Moving or grouping a landed head therefore moves only that row.
///
/// Display only. Stack ids, the stack pause, automations and restacks keep
/// [`build_stack_index`]: fork-base records are not rewritten when a parent
/// lands.
pub fn build_display_stack_index(
    members: &[ChainMember],
    trunk: &str,
    landed: impl Fn(&ChainMember) -> bool,
) -> StackIndex {
    stack_index(members, trunk, &landed)
}

fn stack_index(
    members: &[ChainMember],
    trunk: &str,
    detached: &dyn Fn(&ChainMember) -> bool,
) -> StackIndex {
    let mut by_branch_member = BTreeMap::<String, ChainMember>::new();
    for member in members {
        if member.branch.is_empty() {
            continue;
        }
        match by_branch_member.get_mut(&member.branch) {
            Some(kept) if !prefer_on_branch(member, kept) => {}
            Some(kept) => *kept = member.clone(),
            None => {
                by_branch_member.insert(member.branch.clone(), member.clone());
            }
        }
    }
    let parent_of = |member: &ChainMember| -> Option<&ChainMember> {
        let base = member.base_branch.as_deref()?;
        if base.is_empty() || base == trunk || base == member.branch || detached(member) {
            return None;
        }
        by_branch_member
            .get(base)
            .filter(|parent| !detached(parent))
    };
    let mut children = BTreeMap::<String, Vec<ChainMember>>::new();
    let mut roots = Vec::new();
    for member in by_branch_member.values() {
        if let Some(parent) = parent_of(member) {
            children
                .entry(parent.branch.clone())
                .or_default()
                .push(member.clone());
        } else {
            roots.push(member.clone());
        }
    }
    // Use deterministic Unicode scalar-value ordering. The former JS
    // localeCompare ordering varies with host locale/ICU and is intentionally
    // not reproduced in this cross-host domain transform.
    roots.sort_by(|a, b| a.branch.cmp(&b.branch));
    for list in children.values_mut() {
        list.sort_by(|a, b| a.branch.cmp(&b.branch));
    }

    let mut result = StackIndex::default();
    for root in roots {
        if children.get(&root.branch).is_none_or(Vec::is_empty) {
            continue;
        }
        let stack_id = root.branch.clone();
        let mut builder = StackBuilder {
            stack_id: &stack_id,
            trunk,
            children: &children,
            seen: BTreeSet::new(),
            nodes: Vec::new(),
            next_lane: 0,
        };
        builder.walk(&root, 0, 0);
        let nodes = builder.nodes;
        let by_branch = nodes
            .iter()
            .map(|node| (node.branch.clone(), node.clone()))
            .collect();
        let layout_index = result.layouts.len();
        let layout = StackLayout {
            stack_id,
            nodes,
            by_branch,
        };
        for node in &layout.nodes {
            result.by_branch.insert(
                node.branch.clone(),
                StackIndexEntry {
                    layout_index,
                    node: node.clone(),
                },
            );
        }
        result.layouts.push(layout);
    }
    result
}

/// Which of two members listed on one branch stands for it. Git keeps one
/// checkout per branch, but a caller can still list two: a row drawn while
/// it is removed beside a new worktree on its branch, or a record that
/// outlived its worktree. Order of listing must not decide, so the member
/// with a fork-base record wins (it is the one wt placed in a stack), then
/// the lowest slug. Callers that know which row is live list only that one.
fn prefer_on_branch(member: &ChainMember, kept: &ChainMember) -> bool {
    let recorded = |member: &ChainMember| {
        member
            .base_branch
            .as_deref()
            .is_some_and(|base| !base.is_empty())
    };
    (!recorded(member), &member.slug, &member.base_branch)
        < (!recorded(kept), &kept.slug, &kept.base_branch)
}

struct StackBuilder<'a> {
    stack_id: &'a str,
    trunk: &'a str,
    children: &'a BTreeMap<String, Vec<ChainMember>>,
    seen: BTreeSet<String>,
    nodes: Vec<StackNode>,
    next_lane: usize,
}

impl StackBuilder<'_> {
    fn walk(&mut self, member: &ChainMember, depth: usize, lane: usize) {
        if !self.seen.insert(member.branch.clone()) {
            return;
        }
        let parent_branch = if depth == 0 {
            member
                .base_branch
                .as_deref()
                .filter(|base| !base.is_empty() && *base != self.trunk && *base != member.branch)
                .map(str::to_owned)
        } else {
            member.base_branch.clone()
        };
        self.nodes.push(StackNode {
            stack_id: self.stack_id.to_owned(),
            slug: member.slug.clone(),
            branch: member.branch.clone(),
            depth,
            lane,
            parent_branch,
            index: self.nodes.len(),
        });
        if let Some(kids) = self.children.get(&member.branch).cloned() {
            for (child_index, child) in kids.iter().enumerate() {
                let child_lane = if child_index == 0 {
                    lane
                } else {
                    self.next_lane += 1;
                    self.next_lane
                };
                self.walk(child, depth + 1, child_lane);
            }
        }
    }
}

pub const STACK_CONNECTOR_ROOT: char = '┌';
pub const STACK_CONNECTOR_MORE: char = '├';
pub const STACK_CONNECTOR_LAST: char = '└';
pub const STACK_CONNECTOR_TRAIL: char = '│';

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpineMember {
    pub key: String,
    pub branch: String,
    pub parent_branch: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpineCell {
    pub col: usize,
    pub glyph: char,
    pub trail: Vec<bool>,
}

/// Draw connector positions for one contiguous, currently visible row group.
pub fn spine_layout(group: &[SpineMember]) -> BTreeMap<String, SpineCell> {
    let mut index_by_branch = BTreeMap::new();
    for (i, member) in group.iter().enumerate() {
        if !member.branch.is_empty() {
            index_by_branch.entry(member.branch.as_str()).or_insert(i);
        }
    }
    let parent_of: Vec<Option<usize>> = group
        .iter()
        .enumerate()
        .map(|(i, member)| {
            let parent = member
                .parent_branch
                .as_deref()
                .and_then(|p| index_by_branch.get(p).copied());
            parent.filter(|parent| *parent != i)
        })
        .collect();
    let mut depth_of = vec![0usize; group.len()];
    let mut last_child_of = BTreeMap::<usize, usize>::new();
    for (i, parent) in parent_of.iter().enumerate() {
        let mut depth = 0;
        let mut p = *parent;
        let mut hops = 0;
        while let Some(parent) = p {
            if hops >= group.len() {
                break;
            }
            depth += 1;
            p = parent_of[parent];
            hops += 1;
        }
        depth_of[i] = depth;
        if let Some(parent) = parent {
            last_child_of
                .entry(*parent)
                .and_modify(|last| *last = (*last).max(i))
                .or_insert(i);
        }
    }
    let more_below = |i: usize| {
        parent_of[i].is_some_and(|parent| last_child_of.get(&parent).is_some_and(|last| *last > i))
    };
    let mut output = BTreeMap::new();
    for (i, member) in group.iter().enumerate() {
        let depth = depth_of[i];
        if depth == 0 && !last_child_of.contains_key(&i) {
            continue;
        }
        if depth == 0 {
            output.insert(
                member.key.clone(),
                SpineCell {
                    col: 0,
                    glyph: STACK_CONNECTOR_ROOT,
                    trail: Vec::new(),
                },
            );
            continue;
        }
        let mut trail = Vec::new();
        let mut ancestor = parent_of[i];
        let mut hops = 0;
        while let Some(index) = ancestor.filter(|_| hops < group.len()) {
            if depth_of[index] == 0 {
                break;
            }
            trail.insert(0, more_below(index));
            ancestor = parent_of[index];
            hops += 1;
        }
        output.insert(
            member.key.clone(),
            SpineCell {
                col: depth - 1,
                glyph: if more_below(i) {
                    STACK_CONNECTOR_MORE
                } else {
                    STACK_CONNECTOR_LAST
                },
                trail,
            },
        );
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    fn m(slug: &str, branch: &str, base: Option<&str>) -> ChainMember {
        ChainMember::new(slug, branch, base.map(str::to_owned))
    }
    fn sp(rows: &[(&str, &str, Option<&str>)]) -> Vec<String> {
        let group: Vec<_> = rows
            .iter()
            .map(|(key, branch, parent)| SpineMember {
                key: (*key).into(),
                branch: (*branch).into(),
                parent_branch: parent.map(str::to_owned),
            })
            .collect();
        let cells = spine_layout(&group);
        group
            .iter()
            .map(|member| {
                cells
                    .get(&member.key)
                    .map(|cell| {
                        let mut out = String::new();
                        for i in 0..cell.col {
                            out.push(if cell.trail[i] {
                                STACK_CONNECTOR_TRAIL
                            } else {
                                ' '
                            });
                        }
                        out.push(cell.glyph);
                        out
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    #[test]
    fn chains_forks_external_roots_and_trunk_anchors() {
        let index = build_stack_index(
            &[
                m("c", "C", Some("B")),
                m("a", "A", None),
                m("b", "B", Some("A")),
            ],
            "main",
        );
        assert_eq!(
            index.layouts[0]
                .nodes
                .iter()
                .map(|n| n.branch.as_str())
                .collect::<Vec<_>>(),
            ["A", "B", "C"]
        );
        assert_eq!(
            index.layouts[0]
                .nodes
                .iter()
                .map(|n| n.depth)
                .collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(index.by_branch["C"].layout_index, 0);
        let fork = build_stack_index(
            &[
                m("a", "A", None),
                m("b1", "B1", Some("A")),
                m("b2", "B2", Some("A")),
            ],
            "main",
        );
        assert_eq!(
            fork.layouts[0]
                .nodes
                .iter()
                .map(|n| n.lane)
                .collect::<Vec<_>>(),
            [0, 0, 1]
        );
        let external = build_stack_index(
            &[
                m("a", "A", Some("external")),
                m("b", "B", Some("A")),
                m("trunk", "T", Some("main")),
            ],
            "main",
        );
        assert_eq!(
            external.layouts[0].nodes[0].parent_branch.as_deref(),
            Some("external")
        );
    }

    #[test]
    fn cycles_dangling_records_and_self_base_do_not_form_false_stacks() {
        assert!(
            build_stack_index(
                &[
                    m("a", "A", Some("B")),
                    m("b", "B", Some("A")),
                    m("c", "C", Some("A"))
                ],
                "main"
            )
            .layouts
            .is_empty()
        );
        assert!(
            build_stack_index(&[m("a", "A", None), m("b", "B", Some("missing"))], "main")
                .layouts
                .is_empty()
        );
        let self_base =
            build_stack_index(&[m("a", "A", Some("A")), m("b", "B", Some("A"))], "main");
        assert_eq!(self_base.layouts[0].nodes[0].parent_branch, None);
    }

    #[test]
    fn sibling_order_is_deterministic_for_case_and_non_ascii_names() {
        let index = build_stack_index(
            &[
                m("root", "root", None),
                m("z", "z", Some("root")),
                m("accent", "é", Some("root")),
                m("lower", "a", Some("root")),
                m("upper", "A", Some("root")),
            ],
            "main",
        );
        assert_eq!(
            index.layouts[0]
                .nodes
                .iter()
                .map(|node| node.branch.as_str())
                .collect::<Vec<_>>(),
            ["root", "A", "a", "z", "é"]
        );
    }

    #[test]
    fn rendered_spines_match_order_and_split_groups() {
        assert_eq!(
            sp(&[
                ("a", "A", None),
                ("b", "B", Some("A")),
                ("d", "D", Some("B")),
                ("c", "C", Some("A"))
            ]),
            ["┌", "├", "│└", "└"]
        );
        assert_eq!(
            sp(&[("b", "B", Some("A")), ("c", "C", Some("B"))]),
            ["┌", "└"]
        );
        assert_eq!(sp(&[("a", "A", None), ("z", "Z", None)]), ["", ""]);
    }

    fn shape(index: &StackIndex) -> Vec<Vec<(String, usize, Option<String>)>> {
        index
            .layouts
            .iter()
            .map(|layout| {
                layout
                    .nodes
                    .iter()
                    .map(|node| (node.slug.clone(), node.depth, node.parent_branch.clone()))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_landed_root_is_a_single_for_display_and_its_children_become_roots() {
        let members = [
            m("a", "A", None),
            m("b", "B", Some("A")),
            m("c", "C", Some("B")),
            m("d", "D", Some("A")),
            m("e", "E", Some("D")),
        ];
        let stored = build_stack_index(&members, "main");
        let landed = |member: &ChainMember| member.slug == "a";
        let shown = build_display_stack_index(&members, "main", landed);
        // The landed head is in no stack; each child heads its own, and
        // still names the branch it was forked from.
        assert!(!shown.by_branch.contains_key("A"));
        assert_eq!(
            shape(&shown),
            [
                vec![
                    ("b".to_owned(), 0, Some("A".to_owned())),
                    ("c".to_owned(), 1, Some("B".to_owned()))
                ],
                vec![
                    ("d".to_owned(), 0, Some("A".to_owned())),
                    ("e".to_owned(), 1, Some("D".to_owned()))
                ],
            ]
        );
        assert_eq!(shown.layouts[0].stack_id, "B");
        // The stored index is what it always was: one stack headed by A.
        assert_eq!(stored, build_stack_index(&members, "main"));
        assert_eq!(stored.layouts.len(), 1);
        assert_eq!(stored.layouts[0].stack_id, "A");
        assert_eq!(stored.layouts[0].nodes.len(), 5);
        // Nothing landed: both read the same.
        assert_eq!(
            build_display_stack_index(&members, "main", |_| false),
            stored
        );
    }

    #[test]
    fn a_landed_member_with_one_child_leaves_two_singles() {
        let members = [m("a", "A", None), m("b", "B", Some("A"))];
        let shown = build_display_stack_index(&members, "main", |member| member.slug == "a");
        assert!(shown.layouts.is_empty());
        // A member landed in the middle leaves what is above it a stack.
        let members = [
            m("a", "A", None),
            m("b", "B", Some("A")),
            m("c", "C", Some("B")),
            m("d", "D", Some("C")),
        ];
        let shown = build_display_stack_index(&members, "main", |member| member.slug == "b");
        assert_eq!(
            shape(&shown),
            [vec![
                ("c".to_owned(), 0, Some("B".to_owned())),
                ("d".to_owned(), 1, Some("C".to_owned()))
            ]]
        );
    }
}
