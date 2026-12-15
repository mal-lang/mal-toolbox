//! `checked_regen`: `partially_regenerate_graph` for the regeneration
//! tests, which also checks `partially_regenerate_graph_with_changes`'s
//! `GraphChanges` report against a before/after diff of the whole graph,
//! and that `parents`/`children` stay mirror images of each other. Every
//! regeneration test thereby also tests the report.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use maltoolbox_attackgraph::graph::GraphChanges;
use maltoolbox_attackgraph::{AttackGraph, AttackGraphNodeId};
use maltoolbox_language::graph::attack_step::AttackStepType;
use maltoolbox_model::{AssetSnapshot, Model};
use rustc_hash::FxHashSet;

/// Calls checked, and how many of them relinked or removed existing
/// nodes: printed after every call when `MALTOOLBOX_REGEN_COVERAGE` is
/// set (run with `--test-threads=1 --nocapture` and read the last line),
/// to show the report was checked on the cases where it can be wrong.
pub static CALLS: AtomicUsize = AtomicUsize::new(0);
pub static CALLS_RELINKING: AtomicUsize = AtomicUsize::new(0);
pub static CALLS_UNLINKING: AtomicUsize = AtomicUsize::new(0);
pub static CALLS_REMOVING: AtomicUsize = AtomicUsize::new(0);

fn print_coverage(label: &str) {
    let get = |c: &AtomicUsize| c.load(Ordering::Relaxed);
    eprintln!(
        "{label}: {} regenerations checked, {} relinking existing nodes, \
         {} of them unlinking a parent, {} removing nodes",
        get(&CALLS),
        get(&CALLS_RELINKING),
        get(&CALLS_UNLINKING),
        get(&CALLS_REMOVING),
    );
}

/// Asserts `parents` and `children` are mirror images among live nodes.
pub fn assert_links_mirrored(ag: &AttackGraph) {
    for (key, node) in &ag.nodes {
        for &child in &node.children {
            assert!(
                ag.nodes.contains_key(child),
                "{key:?} has a removed child {child:?}"
            );
            assert!(
                ag.nodes[child].parents.contains(&key),
                "{key:?} -> {child:?} not mirrored"
            );
        }
        for &parent in &node.parents {
            assert!(
                ag.nodes.contains_key(parent),
                "{key:?} has a removed parent {parent:?}"
            );
            assert!(
                ag.nodes[parent].children.contains(&key),
                "{parent:?} -> {key:?} not mirrored"
            );
        }
    }
}

pub fn checked_regen(
    ag: &mut AttackGraph,
    model: &Model,
    new_assets: &HashSet<i64>,
    new_associations: &HashSet<(i64, String, i64)>,
    removed_assets: &HashMap<i64, AssetSnapshot>,
    removed_associations: &HashSet<(i64, String, i64)>,
) -> Result<HashSet<AttackGraphNodeId>, maltoolbox_attackgraph::GraphError> {
    let parents_before: HashMap<AttackGraphNodeId, FxHashSet<AttackGraphNodeId>> = ag
        .nodes
        .iter()
        .map(|(key, node)| (key, node.parents.clone()))
        .collect();

    let GraphChanges {
        new_nodes,
        removed_nodes,
        relinked_nodes,
    } = ag.partially_regenerate_graph_with_changes(
        model,
        new_assets,
        new_associations,
        removed_assets,
        removed_associations,
    )?;

    assert_links_mirrored(ag);

    // Removed: every node that is gone, plus at most nodes created and
    // removed again within the call.
    for key in parents_before.keys() {
        assert_eq!(
            removed_nodes.contains(key),
            !ag.nodes.contains_key(*key),
            "{key:?}: removed_nodes disagrees with the graph"
        );
    }
    for key in &removed_nodes {
        assert!(
            !ag.nodes.contains_key(*key),
            "{key:?} reported removed but live"
        );
    }

    // Created: every live attack or defense step node that is new.
    for (key, node) in &ag.nodes {
        if parents_before.contains_key(&key) {
            assert!(
                !new_nodes.contains(&key),
                "{key:?} reported new but existed before"
            );
        } else if matches!(
            node.step_type,
            AttackStepType::Or | AttackStepType::And | AttackStepType::Defense
        ) {
            assert!(new_nodes.contains(&key), "new node {key:?} not reported");
        }
    }

    // Relinked: every surviving old node whose parents differ, and only
    // surviving old nodes.
    let mut unlinked = false;
    for (key, before) in &parents_before {
        let Some(node) = ag.nodes.get(*key) else {
            assert!(
                !relinked_nodes.contains(key),
                "removed {key:?} reported relinked"
            );
            continue;
        };
        if node.parents != *before {
            assert!(
                relinked_nodes.contains(key),
                "{key:?}'s parents changed but it was not reported relinked"
            );
            unlinked |= before.iter().any(|p| !node.parents.contains(p));
        }
    }
    for key in &relinked_nodes {
        assert!(
            parents_before.contains_key(key),
            "new {key:?} reported relinked"
        );
    }

    CALLS.fetch_add(1, Ordering::Relaxed);
    if !relinked_nodes.is_empty() {
        CALLS_RELINKING.fetch_add(1, Ordering::Relaxed);
    }
    if unlinked {
        CALLS_UNLINKING.fetch_add(1, Ordering::Relaxed);
    }
    if !removed_nodes.is_empty() {
        CALLS_REMOVING.fetch_add(1, Ordering::Relaxed);
    }
    if std::env::var_os("MALTOOLBOX_REGEN_COVERAGE").is_some() {
        print_coverage("checked_regen");
    }
    Ok(new_nodes)
}
