//! Stack inference over generated fork-base records (AGENTS.md: "Stack
//! membership is inferred from per-worktree fork-base records ...
//! baseBranch == trunk means no parent"). The records come from users and
//! from older builds, so they may name missing branches, themselves, trunk,
//! or form cycles; the inferred stacks must still be a forest that a small
//! model of the rule predicts, whatever order the records are listed in.
use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use wt_core::{ChainMember, StackIndex, build_display_stack_index, build_stack_index};

const TRUNK: &str = "main";
const BRANCHES: usize = 8;

fn branch(index: usize) -> String {
    format!("b{index}")
}

/// A base as records hold it: a branch of the pool (which may be the
/// member's own or one no member is on), trunk, empty, or none.
fn base() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        6 => (0..BRANCHES + 2).prop_map(|index| Some(branch(index))),
        2 => Just(Some(TRUNK.to_owned())),
        1 => Just(Some(String::new())),
        2 => Just(None),
    ]
}

/// Members on distinct branches, with arbitrary bases, plus a few twins on
/// a branch another member is on, in arbitrary order.
fn members() -> impl Strategy<Value = Vec<ChainMember>> {
    proptest::collection::btree_set(0..BRANCHES, 0..=BRANCHES)
        .prop_flat_map(|branches| {
            let count = branches.len();
            (
                Just(branches.into_iter().collect::<Vec<_>>()),
                proptest::collection::vec(base(), count),
                proptest::collection::vec((any::<proptest::sample::Index>(), base()), 0..3),
            )
        })
        .prop_map(|(branches, bases, twins)| {
            let mut members = branches
                .iter()
                .zip(bases)
                .map(|(index, base)| ChainMember::new(format!("w{index}"), branch(*index), base))
                .collect::<Vec<_>>();
            if !branches.is_empty() {
                for (at, (pick, base)) in twins.into_iter().enumerate() {
                    let index = *pick.get(&branches);
                    members.push(ChainMember::new(format!("t{at}"), branch(index), base));
                }
            }
            members
        })
        .prop_shuffle()
}

/// The member that stands for a branch several are listed on: one with a
/// fork-base record over one without, then the lowest slug.
fn stands_for_branch(a: &ChainMember, b: &ChainMember) -> std::cmp::Ordering {
    let unrecorded = |member: &ChainMember| member.base_branch.as_deref().is_none_or(str::is_empty);
    (unrecorded(a), &a.slug, &a.base_branch).cmp(&(unrecorded(b), &b.slug, &b.base_branch))
}

/// Where the model puts a member: its stack (the root's branch), its depth,
/// the parent branch the node reports, and the slug drawn for the branch.
type Placement = BTreeMap<String, (String, usize, Option<String>, String)>;

/// The rule, written plainly: of members listed on one branch, the one
/// [`stands_for_branch`] picks is the branch's and the rest are not drawn.
/// A member's parent is the member on its base branch, unless the base is
/// missing, empty, trunk or its own branch, or either of them is detached. A member is in a stack when its parents lead,
/// without repeating, to a root that has at least one child.
fn model(members: &[ChainMember], detached: &dyn Fn(&ChainMember) -> bool) -> Placement {
    let mut on = BTreeMap::<&str, &ChainMember>::new();
    for member in members {
        let kept = on.entry(member.branch.as_str()).or_insert(member);
        if stands_for_branch(member, kept).is_lt() {
            *kept = member;
        }
    }
    let members: Vec<&ChainMember> = on.values().copied().collect();
    let parent = |member: &ChainMember| -> Option<&ChainMember> {
        let base = member.base_branch.as_deref()?;
        if base.is_empty() || base == TRUNK || base == member.branch || detached(member) {
            return None;
        }
        on.get(base).copied().filter(|parent| !detached(parent))
    };
    let has_child = |root: &ChainMember| {
        members
            .iter()
            .any(|member| parent(member).is_some_and(|parent| parent.branch == root.branch))
    };
    let mut placed = Placement::new();
    for member in members.iter().copied() {
        let mut seen = BTreeSet::new();
        let mut at = member;
        let mut depth = 0;
        let root = loop {
            if !seen.insert(at.branch.as_str()) {
                break None;
            }
            match parent(at) {
                Some(above) => {
                    at = above;
                    depth += 1;
                }
                None => break Some(at),
            }
        };
        let Some(root) = root.filter(|root| has_child(root)) else {
            continue;
        };
        let reported = if depth == 0 {
            member
                .base_branch
                .clone()
                .filter(|base| !base.is_empty() && base != TRUNK && *base != member.branch)
        } else {
            member.base_branch.clone()
        };
        placed.insert(
            member.branch.clone(),
            (root.branch.clone(), depth, reported, member.slug.clone()),
        );
    }
    placed
}

fn placement(index: &StackIndex) -> Placement {
    index
        .by_branch
        .iter()
        .map(|(branch, entry)| {
            let node = &entry.node;
            (
                branch.clone(),
                (
                    node.stack_id.clone(),
                    node.depth,
                    node.parent_branch.clone(),
                    node.slug.clone(),
                ),
            )
        })
        .collect()
}

/// Each layout is one tree drawn parent before child: it starts at its
/// root, every other node's parent is an earlier node of the same layout
/// one level up, and no branch is in two layouts.
fn assert_forest(index: &StackIndex) -> Result<(), TestCaseError> {
    let mut everywhere = BTreeSet::new();
    for (at, layout) in index.layouts.iter().enumerate() {
        prop_assert!(layout.nodes.len() >= 2, "a stack of one: {:?}", layout);
        prop_assert_eq!(layout.nodes[0].depth, 0);
        prop_assert_eq!(&layout.nodes[0].branch, &layout.stack_id);
        for (position, node) in layout.nodes.iter().enumerate() {
            prop_assert!(
                everywhere.insert(node.branch.clone()),
                "{} in two places",
                node.branch
            );
            prop_assert_eq!(node.index, position);
            prop_assert_eq!(&node.stack_id, &layout.stack_id);
            prop_assert_eq!(index.by_branch[&node.branch].layout_index, at);
            if position > 0 {
                prop_assert!(node.depth > 0, "a second root in {:?}", layout.stack_id);
                let parent = node.parent_branch.as_deref().unwrap_or_default();
                let above = layout.nodes[..position]
                    .iter()
                    .find(|other| other.branch == parent);
                prop_assert!(
                    above.is_some_and(|above| above.depth + 1 == node.depth),
                    "{} hangs from {}",
                    node.branch,
                    parent
                );
            }
        }
    }
    prop_assert_eq!(everywhere.len(), index.by_branch.len());
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2048,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn inferred_stacks_are_the_forest_the_fork_base_rule_gives_in_any_record_order(
        members in members(),
        seed in any::<u64>(),
    ) {
        let index = build_stack_index(&members, TRUNK);
        assert_forest(&index)?;
        prop_assert_eq!(placement(&index), model(&members, &|_| false));
        for member in &members {
            let base = member.base_branch.as_deref();
            if base.is_none_or(|base| base.is_empty() || base == TRUNK) {
                prop_assert!(index.by_branch.get(&member.branch).is_none_or(|entry| entry.node.slug != member.slug || entry.node.depth == 0));
            }
        }
        let mut reordered = members.clone();
        let len = reordered.len().max(1) as u64;
        reordered.rotate_left((seed % len) as usize);
        reordered.reverse();
        prop_assert_eq!(build_stack_index(&reordered, TRUNK), index);
    }

    #[test]
    fn a_landed_member_parents_nothing_on_the_board(
        members in members(),
        landed in proptest::collection::btree_set(0..BRANCHES, 0..3),
    ) {
        let is_landed = |member: &ChainMember| {
            landed.iter().any(|index| member.branch == branch(*index))
        };
        let index = build_display_stack_index(&members, TRUNK, is_landed);
        assert_forest(&index)?;
        prop_assert_eq!(placement(&index), model(&members, &is_landed));
        for member in members.iter().filter(|member| is_landed(member)) {
            prop_assert!(!index.by_branch.contains_key(&member.branch), "{} drawn in a stack", member.branch);
        }
    }
}

/// Found by the order property once two members may share a branch: when
/// the member listed last won, the same records formed a stack in one order
/// and a cycle (no stack) in the other. Git keeps one live worktree per
/// branch, but a caller can list two rows on one (a row still drawn while
/// being removed beside a new worktree on its branch, a record that outlived
/// its worktree). The member with a fork-base record stands for the branch,
/// then the lowest slug, in any order.
#[test]
fn two_records_on_one_branch_give_the_same_stacks_in_either_order() {
    let members = vec![
        ChainMember::new("w0", "b0", Some("b4".into())),
        ChainMember::new("twin1", "b4", Some("b1".into())),
        ChainMember::new("twin0", "b4", Some("b0".into())),
        ChainMember::new("w1", "b1", None),
    ];
    let mut reversed = members.clone();
    reversed.reverse();
    let index = build_stack_index(&members, TRUNK);
    assert_eq!(index, build_stack_index(&reversed, TRUNK));
    // twin0 stands for b4, so b0 and b4 name each other: a cycle, no stack.
    assert!(index.layouts.is_empty(), "{index:?}");

    // A twin with no record yields to one with a record, whatever its slug.
    let members = vec![
        ChainMember::new("w0", "b0", Some("b4".into())),
        ChainMember::new("a-unrecorded", "b4", None),
        ChainMember::new("twin1", "b4", Some("b1".into())),
        ChainMember::new("w1", "b1", None),
    ];
    let mut reversed = members.clone();
    reversed.reverse();
    let index = build_stack_index(&members, TRUNK);
    assert_eq!(index, build_stack_index(&reversed, TRUNK));
    let drawn: Vec<_> = index.layouts[0]
        .nodes
        .iter()
        .map(|node| (node.slug.as_str(), node.depth))
        .collect();
    assert_eq!(drawn, [("w1", 0), ("twin1", 1), ("w0", 2)]);
}
