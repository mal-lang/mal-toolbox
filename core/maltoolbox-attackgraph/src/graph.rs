//! Port of `maltoolbox/attackgraph/attackgraph.py`'s `AttackGraph` class,
//! including `attack_graph_from_dict`/`attack_graph_from_file`
//! (`AttackGraph::from_dict`/`AttackGraph::load_from_file` here).
//!
//! Holds `lang_graph` persistently (compiled once, never mutated, so an
//! `Rc` is safe to share) but *not* `model` - methods that need the model
//! take `&Model` explicitly instead, unlike the Python original which
//! stashes `model` on the returned `AttackGraph`.
//!
//! Two behaviors are intentionally not reconstructed on load, matching what
//! the Python original effectively discards too: `Detector`s (a loaded
//! graph's `detectors` are always empty), and `ModelAsset.attack_step_nodes`
//! (a Python-only back-reference list this port's `ModelAsset` never had).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use maltoolbox_language::graph::LanguageGraph;
use maltoolbox_model::Model;
use rustc_hash::FxHashSet;
use serde_json::{json, Map, Value};
use slotmap::SlotMap;

use crate::generate::{self, GeneratedGraph};
use crate::ids::AttackGraphNodeId;
use crate::node::AttackGraphNode;
use crate::node_getters::get_node_by_full_name;
use crate::partially_generate::{self, AssocAffectedDict};
use crate::{FxIndexMap, GraphError};

/// `Clone` deep-copies node storage (the `SlotMap`/`IndexMap`s, each holding
/// `Clone`-able `AttackGraphNode`s) while cheaply sharing `lang_graph` (an
/// `Rc`, never mutated after construction). The cloned graph's
/// `AttackGraphNodeId` keys, and hence every node's `children`/`parents`
/// cross-references, stay valid and mutually consistent with no manual
/// re-linking required.
/// What one [`AttackGraph::partially_regenerate_graph_with_changes`] call
/// changed in the graph's shape, for callers that keep state derived from
/// it (e.g. a simulator's attack surfaces) and want to update only what
/// the call touched.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphChanges {
    /// The attack and defense step nodes it created: the same set
    /// [`AttackGraph::partially_regenerate_graph`] returns. Nodes of an
    /// asset added and removed within the call are included even though
    /// they are gone again.
    pub new_nodes: HashSet<AttackGraphNodeId>,
    /// Every node it removed.
    pub removed_nodes: HashSet<AttackGraphNodeId>,
    /// Every node that existed before the call, still exists after it and
    /// gained or lost a parent during it. A node that gained and then lost
    /// the same parent is included although its `parents` end up equal.
    /// Only these nodes, created ones and removed ones had their `parents`
    /// changed; a node's `children` change only together with the
    /// `parents` of the child, which is then in this set, a new node or a
    /// removed one.
    pub relinked_nodes: HashSet<AttackGraphNodeId>,
}

#[derive(Clone)]
pub struct AttackGraph {
    pub lang_graph: Rc<LanguageGraph>,
    pub nodes: SlotMap<AttackGraphNodeId, AttackGraphNode>,
    /// `IndexMap`, not `HashMap`: iteration order over these two maps feeds
    /// node-by-id/by-name lookups whose failure paths and downstream
    /// consumers rely on deterministic, insertion-matching order. A plain
    /// `HashMap`'s randomized per-process order would make attack-graph
    /// generation output nondeterministic.
    pub id_to_node: FxIndexMap<i64, AttackGraphNodeId>,
    pub full_name_to_node: FxIndexMap<String, AttackGraphNodeId>,
    pub attack_steps: Vec<AttackGraphNodeId>,
    pub defense_steps: Vec<AttackGraphNodeId>,
    pub next_node_id: i64,
}

impl AttackGraph {
    /// An empty graph with no nodes, mirroring `AttackGraph(lang_graph)`
    /// (no `model`).
    pub fn empty(lang_graph: Rc<LanguageGraph>) -> Self {
        AttackGraph {
            lang_graph,
            nodes: SlotMap::with_key(),
            id_to_node: FxIndexMap::default(),
            full_name_to_node: FxIndexMap::default(),
            attack_steps: Vec::new(),
            defense_steps: Vec::new(),
            next_node_id: 0,
        }
    }

    pub fn from_model(model: &Model) -> Result<Self, GraphError> {
        let generated = generate::generate_graph(model)?;
        Ok(Self::from_generated(model.lang_graph.clone(), generated))
    }

    fn from_generated(lang_graph: Rc<LanguageGraph>, generated: GeneratedGraph) -> Self {
        let next_node_id = generated
            .id_to_node
            .keys()
            .max()
            .map(|&m| m + 1)
            .unwrap_or(0);
        AttackGraph {
            lang_graph,
            nodes: generated.nodes,
            id_to_node: generated.id_to_node,
            full_name_to_node: generated.full_name_to_node,
            attack_steps: generated.attack_steps,
            defense_steps: generated.defense_steps,
            next_node_id,
        }
    }

    /// Rebuild the whole graph from `model`, discarding the current
    /// contents. See `crate::generate::GeneratedGraph` for the full
    /// rebuild.
    pub fn regenerate_graph(&mut self, model: &Model) -> Result<(), GraphError> {
        let generated = generate::generate_graph(model)?;
        let rebuilt = Self::from_generated(model.lang_graph.clone(), generated);
        *self = rebuilt;
        Ok(())
    }

    /// Port of `AttackGraph.partially_regenerate_graph`. Updates the graph
    /// incrementally for the given model changes instead of a full
    /// `regenerate_graph` rebuild. `new_associations`/`removed_associations`
    /// are `(left_asset_id, fieldname, right_asset_id)` triples, mirroring
    /// the Python original's `(ModelAsset, str, ModelAsset)` tuples.
    /// Returns the newly created attack/defense step nodes.
    ///
    /// Unlike the Python original, `removed_assets` carries a
    /// [`maltoolbox_model::AssetSnapshot`] per id (returned by
    /// `Model::remove_asset`) rather than a bare id, since nodes only store
    /// `model_asset: i64` and can't recover a removed asset's type/name from
    /// `model` once it's gone. This also means `model.remove_asset` and this
    /// method can be called in either order.
    pub fn partially_regenerate_graph(
        &mut self,
        model: &Model,
        new_assets: &HashSet<i64>,
        new_associations: &HashSet<(i64, String, i64)>,
        removed_assets: &HashMap<i64, maltoolbox_model::AssetSnapshot>,
        removed_associations: &HashSet<(i64, String, i64)>,
    ) -> Result<HashSet<AttackGraphNodeId>, GraphError> {
        Ok(self
            .partially_regenerate_graph_with_changes(
                model,
                new_assets,
                new_associations,
                removed_assets,
                removed_associations,
            )?
            .new_nodes)
    }

    /// [`AttackGraph::partially_regenerate_graph`], also reporting which
    /// nodes it created, removed and relinked ([`GraphChanges`]). Not part
    /// of the Python original.
    pub fn partially_regenerate_graph_with_changes(
        &mut self,
        model: &Model,
        new_assets: &HashSet<i64>,
        new_associations: &HashSet<(i64, String, i64)>,
        removed_assets: &HashMap<i64, maltoolbox_model::AssetSnapshot>,
        removed_associations: &HashSet<(i64, String, i64)>,
    ) -> Result<GraphChanges, GraphError> {
        // Every node that gained or lost a parent; narrowed down to
        // `GraphChanges::relinked_nodes` at the end.
        let mut relinked: FxHashSet<AttackGraphNodeId> = FxHashSet::default();
        let created = generate::create_nodes_from_assets(
            &mut self.nodes,
            new_assets,
            self.next_node_id,
            model,
            removed_assets,
        )?;

        self.next_node_id += created.id_to_node.len() as i64;
        self.id_to_node.extend(created.id_to_node);
        self.attack_steps
            .extend(created.attack_steps.iter().copied());
        self.defense_steps
            .extend(created.defense_steps.iter().copied());
        self.full_name_to_node
            .extend(created.full_name_to_node.clone());

        for &key in created.full_name_to_node.values() {
            generate::link_node_children(model, &mut self.nodes, key, &self.full_name_to_node)?;
            // A created node starts without children, so all of them are
            // new links.
            relinked.extend(self.nodes[key].children.iter().copied());
        }

        let mut removed_assoc_dict: AssocAffectedDict = AssocAffectedDict::default();
        for (left_id, fieldname, right_id) in removed_associations {
            removed_assoc_dict
                .entry(*left_id)
                .or_default()
                .entry(fieldname.clone())
                .or_default()
                .insert(*right_id);
            // `left_id` may already be gone from `model`, hence the
            // snapshot-aware lookup rather than a plain `switch_fieldname`.
            let opposite = partially_generate::switch_fieldname_possibly_removed(
                model,
                *left_id,
                fieldname,
                removed_assets,
            )?;
            removed_assoc_dict
                .entry(*right_id)
                .or_default()
                .entry(opposite)
                .or_default()
                .insert(*left_id);
        }

        let mut new_assoc_dict: AssocAffectedDict = AssocAffectedDict::default();
        for (left_id, fieldname, right_id) in new_associations {
            new_assoc_dict
                .entry(*left_id)
                .or_default()
                .entry(fieldname.clone())
                .or_default()
                .insert(*right_id);
            // `left_id` may already be gone from `model`, hence the
            // snapshot-aware lookup rather than a plain `switch_fieldname`.
            let opposite = partially_generate::switch_fieldname_possibly_removed(
                model,
                *left_id,
                fieldname,
                removed_assets,
            )?;
            new_assoc_dict
                .entry(*right_id)
                .or_default()
                .entry(opposite)
                .or_default()
                .insert(*left_id);
        }

        let mut affected_assoc_dict: AssocAffectedDict = AssocAffectedDict::default();
        for assoc_dict in [&new_assoc_dict, &removed_assoc_dict] {
            for (asset_id, fields) in assoc_dict {
                let dest_fields = affected_assoc_dict.entry(*asset_id).or_default();
                for (fieldname, assets) in fields {
                    dest_fields
                        .entry(fieldname.clone())
                        .or_default()
                        .extend(assets);
                }
            }
        }

        let nodes_of_modified_assoc = partially_generate::assoc_affected_nodes(
            model,
            &affected_assoc_dict,
            &self.full_name_to_node,
        )?;
        for key in nodes_of_modified_assoc {
            relinked.extend(partially_generate::correct_node_children_on_modified_assoc(
                model,
                &mut self.nodes,
                key,
                &self.full_name_to_node,
            )?);
        }

        generate::create_detectors(&mut self.nodes, &created.full_name_to_node, model)?;

        let removal_candidates = partially_generate::nodes_to_be_removed(
            removed_assets,
            model,
            &self.full_name_to_node,
        )?;
        let mut removed_nodes = HashSet::with_capacity(removal_candidates.len());
        for candidate in removal_candidates {
            relinked.extend(self.nodes[candidate].children.iter().copied());
            self.remove_node(candidate)?;
            removed_nodes.insert(candidate);
        }

        let created_keys: FxHashSet<AttackGraphNodeId> =
            created.full_name_to_node.values().copied().collect();
        let relinked_nodes = relinked
            .into_iter()
            .filter(|key| self.nodes.contains_key(*key) && !created_keys.contains(key))
            .collect();
        let mut new_nodes: HashSet<AttackGraphNodeId> = created.attack_steps.into_iter().collect();
        new_nodes.extend(created.defense_steps);
        Ok(GraphChanges {
            new_nodes,
            removed_nodes,
            relinked_nodes,
        })
    }

    pub fn get_node_by_full_name(&self, full_name: &str) -> Result<AttackGraphNodeId, GraphError> {
        get_node_by_full_name(&self.full_name_to_node, full_name)
    }

    /// `AttackGraphNode::full_name`: explicit override, else
    /// `"{model asset name}:{step name}"` when `model` resolves the
    /// node's asset, else the `"{id}:{name}"` fallback.
    pub fn full_name_of(&self, key: AttackGraphNodeId, model: Option<&Model>) -> String {
        let node = &self.nodes[key];
        if let Some(explicit) = &node.full_name_override {
            return explicit.clone();
        }
        if let (Some(model), Some(asset_id)) = (model, node.model_asset) {
            if let Some(asset) = model.get_asset_by_id(asset_id) {
                return format!("{}:{}", asset.name, node.name);
            }
        }
        node.fallback_full_name()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_node(
        &mut self,
        lg_attack_step: maltoolbox_language::graph::AttackStepId,
        model: Option<&Model>,
        node_id: Option<i64>,
        model_asset: Option<i64>,
        ttc_dist: Option<Value>,
        existence_status: Option<bool>,
        full_name: Option<String>,
    ) -> Result<AttackGraphNodeId, GraphError> {
        let node_id = node_id.unwrap_or(self.next_node_id);
        if self.id_to_node.contains_key(&node_id) {
            return Err(GraphError::DuplicateNodeId(node_id));
        }
        self.next_node_id = node_id + 1;

        let lg_step = self.lang_graph.step(lg_attack_step);
        let node = AttackGraphNode {
            id: node_id,
            lg_attack_step,
            name: lg_step.name.clone(),
            step_type: lg_step.step_type,
            causal_mode: lg_step.causal_mode,
            ttc: ttc_dist.or_else(|| lg_step.ttc.clone()),
            tags: lg_step.tags.clone(),
            additive_model_effects: lg_step.shared_model_effects(&self.lang_graph).0.clone(),
            subtractive_model_effects: lg_step.shared_model_effects(&self.lang_graph).1.clone(),
            model_asset,
            existence_status,
            children: Default::default(),
            parents: Default::default(),
            extras: Map::new(),
            detectors: HashMap::new(),
            full_name_override: full_name,
        };

        let step_type = node.step_type;
        let computed_full_name = {
            if let Some(explicit) = &node.full_name_override {
                explicit.clone()
            } else if let (Some(model), Some(asset_id)) = (model, model_asset) {
                match model.get_asset_by_id(asset_id) {
                    Some(asset) => format!("{}:{}", asset.name, node.name),
                    None => node.fallback_full_name(),
                }
            } else {
                node.fallback_full_name()
            }
        };

        let key = self.nodes.insert(node);
        self.id_to_node.insert(node_id, key);
        self.full_name_to_node.insert(computed_full_name, key);
        match step_type {
            maltoolbox_language::graph::attack_step::AttackStepType::Or
            | maltoolbox_language::graph::attack_step::AttackStepType::And => {
                self.attack_steps.push(key)
            }
            maltoolbox_language::graph::attack_step::AttackStepType::Defense => {
                self.defense_steps.push(key)
            }
            _ => {}
        }

        Ok(key)
    }

    /// Removes a node, returning its final state - captured after the
    /// parent/child unlinking loops below (so `children`/`parents` on the
    /// returned value are empty) but before the node is dropped from
    /// `self.nodes`. Mirrors `Model::remove_asset`'s `AssetSnapshot`
    /// capture-point placement, for the same reason: it's the only way to
    /// keep a removed node's handle readable afterward.
    pub fn remove_node(&mut self, key: AttackGraphNodeId) -> Result<AttackGraphNode, GraphError> {
        let (id, children, parents) = {
            let node = &self.nodes[key];
            (node.id, node.children.clone(), node.parents.clone())
        };
        for child in children {
            self.nodes[child].parents.remove(&key);
        }
        for parent in parents {
            self.nodes[parent].children.remove(&key);
        }

        let full_name = self
            .full_name_to_node
            .iter()
            .find_map(|(name, &k)| (k == key).then(|| name.clone()));

        let final_state = self.nodes[key].clone();
        self.nodes.remove(key);
        // `shift_remove` (not `swap_remove`): preserves relative order of
        // the remaining entries, matching Python's `del dict[k]` semantics.
        self.id_to_node.shift_remove(&id);
        if let Some(name) = full_name {
            self.full_name_to_node.shift_remove(&name);
        }
        self.attack_steps.retain(|&k| k != key);
        self.defense_steps.retain(|&k| k != key);
        Ok(final_state)
    }

    pub fn to_dict(&self, model: Option<&Model>) -> Value {
        let mut steps = Map::new();
        for key in self.nodes.keys() {
            let full_name = self.full_name_of(key, model);
            steps.insert(full_name, self.node_to_dict(key, model));
        }
        json!({ "attack_steps": steps })
    }

    pub fn save_to_file(
        &self,
        model: Option<&Model>,
        path: impl AsRef<std::path::Path>,
    ) -> Result<(), maltoolbox_io::FileUtilError> {
        maltoolbox_io::save_dict_to_file(path, &self.to_dict(model))
    }

    /// Port of `attack_graph_from_dict`: rebuild an [`AttackGraph`] from
    /// the shape produced by [`AttackGraph::to_dict`]. `model` is
    /// optional, same as the Python original - when absent, nodes keep
    /// the full name recorded in `serialized` verbatim
    /// (`full_name_override`) rather than recomputing one from a model
    /// asset that isn't available.
    pub fn from_dict(
        serialized: &Value,
        lang_graph: Rc<LanguageGraph>,
        model: Option<&Model>,
    ) -> Result<Self, GraphError> {
        let mut attack_graph = AttackGraph::empty(lang_graph.clone());
        let serialized_steps = serialized["attack_steps"].as_object().ok_or_else(|| {
            GraphError::Malformed("attack graph dict missing \"attack_steps\"".to_string())
        })?;

        for (node_full_name, node_dict) in serialized_steps {
            let node_asset_id = match (model, node_dict.get("asset").and_then(Value::as_str)) {
                (Some(model), Some(asset_name)) => {
                    let asset = model.get_asset_by_name(asset_name).ok_or_else(|| {
                        GraphError::Malformed(format!(
                            "Failed to find asset with name \"{asset_name}\" when loading from attack graph dict"
                        ))
                    })?;
                    Some(asset.id)
                }
                _ => None,
            };

            let lg_full_name = node_dict["lang_graph_attack_step"]
                .as_str()
                .ok_or_else(|| {
                    GraphError::Malformed(format!(
                        "attack graph node \"{node_full_name}\" missing \"lang_graph_attack_step\""
                    ))
                })?;
            let (lg_asset_name, lg_step_name) = lg_full_name.split_once(':').ok_or_else(|| {
                GraphError::Malformed(format!(
                    "malformed lang_graph_attack_step \"{lg_full_name}\""
                ))
            })?;
            let lg_asset_id = lang_graph.asset_id(lg_asset_name).ok_or_else(|| {
                GraphError::Malformed(format!(
                    "Failed to find asset type \"{lg_asset_name}\" in language graph"
                ))
            })?;
            let lg_step_id = *lang_graph
                .asset(lg_asset_id)
                .attack_steps
                .get(lg_step_name)
                .ok_or_else(|| {
                    GraphError::Malformed(format!(
                        "Failed to find attack step \"{lg_step_name}\" on asset type \"{lg_asset_name}\""
                    ))
                })?;

            let node_id = node_dict["id"].as_i64().ok_or_else(|| {
                GraphError::Malformed(format!(
                    "attack graph node \"{node_full_name}\" missing \"id\""
                ))
            })?;
            let ttc_dist = match node_dict.get("ttc") {
                Some(Value::Null) | None => None,
                Some(v) => Some(v.clone()),
            };
            let existence_status = node_dict.get("existence_status").and_then(Value::as_bool);

            let key = attack_graph.add_node(
                lg_step_id,
                model,
                Some(node_id),
                node_asset_id,
                ttc_dist,
                existence_status,
                if model.is_none() {
                    Some(node_full_name.clone())
                } else {
                    None
                },
            )?;

            let loaded_tags: Vec<String> = node_dict
                .get("tags")
                .and_then(Value::as_array)
                .map(|tags| {
                    tags.iter()
                        .filter_map(|t| t.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            // Keep sharing the language step's tags unless the file differs.
            if *attack_graph.nodes[key].tags != *loaded_tags {
                attack_graph.nodes[key].tags = Rc::from(loaded_tags);
            }
            attack_graph.nodes[key].extras = node_dict
                .get("extras")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
        }

        // Re-establish links between nodes, now that every node exists.
        let resolve_relation = |id_to_node: &FxIndexMap<i64, AttackGraphNodeId>,
                                node_dict: &Value,
                                relation: &'static str|
         -> Result<FxHashSet<AttackGraphNodeId>, GraphError> {
            let mut resolved = FxHashSet::default();
            if let Some(entries) = node_dict.get(relation).and_then(Value::as_object) {
                for id_str in entries.keys() {
                    let id: i64 = id_str.parse().map_err(|_| {
                        GraphError::Malformed(format!("malformed {relation} id \"{id_str}\""))
                    })?;
                    let related_key = *id_to_node.get(&id).ok_or_else(|| {
                        GraphError::Malformed(format!(
                            "Failed to find {relation} node with id {id} when loading from attack graph from dict"
                        ))
                    })?;
                    resolved.insert(related_key);
                }
            }
            Ok(resolved)
        };

        for node_dict in serialized_steps.values() {
            let node_id = node_dict["id"].as_i64().expect("validated above");
            let key = *attack_graph.id_to_node.get(&node_id).ok_or_else(|| {
                GraphError::Malformed(format!(
                    "Failed to find node with id {node_id} when loading attack graph from dict"
                ))
            })?;

            let children = resolve_relation(&attack_graph.id_to_node, node_dict, "children")?;
            let parents = resolve_relation(&attack_graph.id_to_node, node_dict, "parents")?;
            attack_graph.nodes[key].children = children;
            attack_graph.nodes[key].parents = parents;
        }

        Ok(attack_graph)
    }

    /// Port of `AttackGraph.load_from_file`: `from_dict` over a
    /// JSON/YAML file, dispatching on the file extension.
    pub fn load_from_file(
        path: impl AsRef<std::path::Path>,
        lang_graph: Rc<LanguageGraph>,
        model: Option<&Model>,
    ) -> Result<Self, GraphError> {
        let serialized = maltoolbox_io::load_dict_from_file(path)?;
        Self::from_dict(&serialized, lang_graph, model)
    }

    /// Serializes a single node the same way `to_dict` does, mirroring the
    /// Python original's `AttackGraphNode.to_dict`.
    pub fn node_to_dict(&self, key: AttackGraphNodeId, model: Option<&Model>) -> Value {
        let node = &self.nodes[key];

        let mut children = Map::new();
        for &child_key in &node.children {
            children.insert(
                self.nodes[child_key].id.to_string(),
                Value::String(self.full_name_of(child_key, model)),
            );
        }
        let mut parents = Map::new();
        for &parent_key in &node.parents {
            parents.insert(
                self.nodes[parent_key].id.to_string(),
                Value::String(self.full_name_of(parent_key, model)),
            );
        }

        let mut dict = json!({
            "id": node.id,
            "type": node.step_type.as_str(),
            "lang_graph_attack_step": self.lang_graph.step(node.lg_attack_step).full_name(&self.lang_graph),
            "name": &*node.name,
            "ttc": node.ttc,
            "children": children,
            "parents": parents,
        });

        // Python's `Detector.to_dict()` embeds live object references that
        // aren't actually JSON-serializable; this port serializes just
        // `name` and `tprate`.
        if !node.detectors.is_empty() {
            let mut detectors = Map::new();
            for detector in node.detectors.values() {
                let key_name = detector.name.clone().unwrap_or_default();
                detectors.insert(
                    key_name,
                    json!({
                        "name": detector.name,
                        "tprate": detector.tprate,
                    }),
                );
            }
            dict["detectors"] = Value::Object(detectors);
        }
        if let Some(asset_id) = node.model_asset {
            if let Some(model) = model {
                if let Some(asset) = model.get_asset_by_id(asset_id) {
                    dict["asset"] = Value::String(asset.name.clone());
                }
            }
        }
        if let Some(status) = node.existence_status {
            dict["existence_status"] = Value::Bool(status);
        }
        if !node.tags.is_empty() {
            dict["tags"] = Value::Array(node.tags.iter().cloned().map(Value::String).collect());
        }
        if !node.extras.is_empty() {
            dict["extras"] = Value::Object(node.extras.clone());
        }

        dict
    }
}
