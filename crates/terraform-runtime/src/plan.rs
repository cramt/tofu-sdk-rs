//! The planning engine.
//!
//! Terraform calls `PlanResourceChange` with the prior state, the config, and a
//! *proposed new state* (config merged over prior). The config is what tells "the
//! user set this" apart from "this was carried over from prior state", so every
//! decision about filling a value in is made against it:
//!
//! - an attribute the config leaves unset takes its declared default, whatever
//!   prior state says (removing a line from config goes back to the default);
//! - a changed `force_new` attribute, at any depth, forces replacement (only on
//!   update: a create never replaces);
//! - a replacement plans a fresh object from config, so nothing the user wrote is
//!   lost and nothing the provider computed for the old object survives;
//! - computed attributes without a value become unknown only if the resource is
//!   changing at all. A computed attribute can legitimately be null, and marking it
//!   unknown on a no-op would make every plan show a diff.

use terraform_ir::{Fields, NestingMode};
use terraform_tfplugin6::tfplugin6::{
    attribute_path::{step::Selector, Step},
    AttributePath,
};
use terraform_value::Value;

use crate::resource::{Path, PathStep, PlanModifications};
use crate::write_only::{aligned_mut, elements_mut};

/// The outcome of planning a single resource change.
pub struct Plan {
    /// The planned new state.
    pub planned: Value,
    /// Attribute paths whose change forces replacement.
    pub requires_replace: Vec<AttributePath>,
}

/// Plan a resource change from `prior` to `proposed`, given the raw `config`.
pub fn plan(prior: &Value, mut proposed: Value, config: &Value, fields: Fields<'_>) -> Plan {
    // A null proposal is a destroy: nothing to plan, nothing to replace.
    if proposed.is_null() {
        return Plan {
            planned: Value::Null,
            requires_replace: Vec::new(),
        };
    }

    apply_defaults(&mut proposed, config, fields);
    crate::write_only::strip(&mut proposed, fields);

    let mut replace = Vec::new();
    if !prior.is_null() {
        replaced_paths(prior, &proposed, fields, &Path::root(), &mut replace);
    }

    let mut planned = proposed;
    if !replace.is_empty() {
        planned = config.clone();
        apply_defaults(&mut planned, config, fields);
        crate::write_only::strip(&mut planned, fields);
    }
    if !replace.is_empty() || planned != *prior {
        mark_computed_unknown(&mut planned, fields);
    }

    Plan {
        planned,
        requires_replace: replace.iter().map(to_attribute_path).collect(),
    }
}

/// Fill in the declared default of every attribute `config` leaves unset.
pub fn apply_defaults(value: &mut Value, config: &Value, fields: Fields<'_>) {
    let Value::Object(object) = value else {
        return;
    };
    let configured = |name: &str| match config {
        Value::Object(c) => c.get(name).unwrap_or(&Value::Null),
        other => other,
    };
    for attr in fields.attributes {
        if let Some(default) = attr.disposition.default_value() {
            if configured(&attr.name).is_null() {
                object.insert(attr.name.clone(), default.clone());
            }
        }
    }
    for (name, nesting, child) in fields.children() {
        let Some(nested) = object.get_mut(name) else {
            continue;
        };
        // A container that is itself a default has only its own contents to go by.
        let own = nested.clone();
        let config = match configured(name) {
            Value::Null => &own,
            config => config,
        };
        let pairs = match (nesting, nested, config) {
            (NestingMode::Set, Value::Set(items), Value::Set(config)) => {
                paired_with_config(items, config, child)
            }
            (nesting, nested, config) => aligned_mut(nested, config, nesting),
        };
        for (element, config) in pairs {
            apply_defaults(element, config, child);
        }
    }
}

/// [`apply_defaults`] to a value that is its own config: a config block, or stored
/// state from before an attribute had its default.
pub fn with_defaults(value: &Value, fields: Fields<'_>) -> Value {
    let mut filled = value.clone();
    apply_defaults(&mut filled, value, fields);
    filled
}

/// Undo what [`with_defaults`] filled into `stored` wherever a refresh returned it
/// as is. A handler echoing its input says nothing about the remote object, so the
/// next plan must still show the default being introduced.
pub fn unfill_defaults(refreshed: &mut Value, stored: &Value, fields: Fields<'_>) {
    let (Value::Object(object), Value::Object(stored)) = (refreshed, stored) else {
        return;
    };
    let was = |name: &str| stored.get(name).unwrap_or(&Value::Null);
    for attr in fields.attributes {
        if attr.disposition.default_value().is_some()
            && was(&attr.name).is_null()
            && object.get(&attr.name) == attr.disposition.default_value()
        {
            object.insert(attr.name.clone(), Value::Null);
        }
    }
    for (name, nesting, child) in fields.children() {
        if let Some(nested) = object.get_mut(name) {
            for (element, stored) in aligned_mut(nested, was(name), nesting) {
                unfill_defaults(element, stored, child);
            }
        }
    }
}

/// Pair each proposed set element with the config element Terraform built it from:
/// the one whose every *set* attribute it carries. (Core pairs prior and config
/// elements by the same rule, to carry computed values over.)
fn paired_with_config<'a>(
    proposed: &'a mut [Value],
    config: &'a [Value],
    fields: Fields<'_>,
) -> Vec<(&'a mut Value, &'a Value)> {
    let mut rest: Vec<&Value> = config.iter().collect();
    proposed
        .iter_mut()
        .filter_map(|p| {
            let i = rest.iter().position(|c| carries(p, c, fields))?;
            Some((p, rest.remove(i)))
        })
        .collect()
}

/// Whether `proposed` has every value `config` sets.
fn carries(proposed: &Value, config: &Value, fields: Fields<'_>) -> bool {
    let (Value::Object(p), Value::Object(c)) = (proposed, config) else {
        return proposed == config;
    };
    let null = Value::Null;
    let of = |o: &'_ std::collections::BTreeMap<String, Value>, name: &str| {
        o.get(name).cloned().unwrap_or(Value::Null)
    };
    let leaves = fields
        .attributes
        .iter()
        .filter(|a| a.nested_type.is_none())
        .all(|a| {
            let set = c.get(&a.name).unwrap_or(&null);
            set.is_null() || p.get(&a.name) == Some(set)
        });
    leaves
        && fields
            .children()
            .all(|(name, _, child)| match (of(p, name), of(c, name)) {
                (_, Value::Null) => true,
                (Value::List(p), Value::List(c)) => {
                    p.len() == c.len() && p.iter().zip(&c).all(|(p, c)| carries(p, c, child))
                }
                (Value::Map(p), Value::Map(c)) => {
                    p.len() == c.len()
                        && c.iter()
                            .all(|(k, c)| p.get(k).is_some_and(|p| carries(p, c, child)))
                }
                (Value::Set(mut p), Value::Set(c)) => {
                    p.len() == c.len() && paired_with_config(&mut p, &c, child).len() == c.len()
                }
                (p, c) => carries(&p, &c, child),
            })
}

/// Collect the paths of changed `force_new` attributes. A change inside a
/// collection is reported at the collection: its elements may have moved, so an
/// element path need not mean the same thing before and after.
fn replaced_paths(
    prior: &Value,
    planned: &Value,
    fields: Fields<'_>,
    at: &Path,
    out: &mut Vec<Path>,
) {
    let (Value::Object(before), Value::Object(after)) = (prior, planned) else {
        return;
    };
    let null = Value::Null;
    for attr in fields.attributes.iter().filter(|a| a.force_new) {
        if before.get(&attr.name).unwrap_or(&null) != after.get(&attr.name).unwrap_or(&null) {
            out.push(at.clone().attribute(&attr.name));
        }
    }
    for (name, nesting, child) in fields.children() {
        let path = at.clone().attribute(name);
        // Already replacing because of the container itself.
        if out.contains(&path) || child.find(&|a| a.force_new).is_none() {
            continue;
        }
        let (before, after) = (
            before.get(name).unwrap_or(&null),
            after.get(name).unwrap_or(&null),
        );
        match (nesting, before, after) {
            (NestingMode::Single, Value::Object(_), Value::Object(_)) => {
                replaced_paths(before, after, child, &path, out);
            }
            _ if force_new_part(before, child) != force_new_part(after, child) => out.push(path),
            _ => {}
        }
    }
}

/// `value` reduced to its `force_new` attributes, so "did anything that forces
/// replacement change?" is plain equality.
fn force_new_part(value: &Value, fields: Fields<'_>) -> Value {
    let each = |items: &[Value]| items.iter().map(|v| force_new_part(v, fields)).collect();
    match value {
        Value::Object(object) => {
            let field = |name: &str| object.get(name).unwrap_or(&Value::Null);
            let attributes = fields
                .attributes
                .iter()
                .filter(|a| a.force_new)
                .map(|a| (a.name.clone(), field(&a.name).clone()));
            let children = fields
                .children()
                .map(|(name, _, child)| (name.to_string(), force_new_part(field(name), child)));
            Value::Object(children.chain(attributes).collect())
        }
        Value::List(items) => Value::List(each(items)),
        Value::Set(items) => Value::Set(each(items)),
        Value::Map(entries) => Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), force_new_part(v, fields)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Mark every provider-filled attribute that has no value yet as unknown.
pub fn mark_computed_unknown(value: &mut Value, fields: Fields<'_>) {
    let Value::Object(object) = value else {
        return;
    };
    for (name, _, child) in fields.children() {
        if let Some(nested) = object.get_mut(name) {
            for element in elements_mut(nested) {
                mark_computed_unknown(element, child);
            }
        }
    }
    for attr in fields.attributes {
        if attr.disposition.is_provider_filled() {
            let slot = object.entry(attr.name.clone()).or_insert(Value::Null);
            if slot.is_null() {
                *slot = Value::Unknown;
            }
        }
    }
}

/// Reset each path in `proposed` and `config` to its prior value: diff suppression
/// requested by `modify_plan`. Done on the planner's *inputs*, so planning again
/// also drops a replacement or a recompute that only the suppressed change caused.
pub fn keep_prior(paths: &[Path], prior: &Value, proposed: &mut Value, config: &mut Value) {
    for path in paths {
        if let Some(kept) = get_at_path(prior, &path.0) {
            set_at_path(proposed, &path.0, kept.clone());
            set_at_path(config, &path.0, kept.clone());
        }
    }
}

/// Apply the unknown/replace parts of a resource's [`PlanModifications`]
/// ([`keep_prior`] covers the rest).
pub fn apply_modifications(plan: &mut Plan, mods: &PlanModifications) {
    for path in &mods.unknown {
        set_at_path(&mut plan.planned, &path.0, Value::Unknown);
    }
    for path in &mods.require_replace {
        let attribute_path = to_attribute_path(path);
        if !plan.requires_replace.contains(&attribute_path) {
            plan.requires_replace.push(attribute_path);
        }
    }
}

/// The value at `steps`, or `None` if a step doesn't resolve.
fn get_at_path<'a>(value: &'a Value, steps: &[PathStep]) -> Option<&'a Value> {
    steps.iter().try_fold(value, |v, step| step.descend(v))
}

/// Walk `value` along `steps` and overwrite the addressed leaf with `leaf`. A
/// step that doesn't resolve against the value's shape (missing key, wrong
/// container, out-of-bounds index) is a silent no-op — the planned value is left
/// untouched, matching the mechanical pass's tolerance of absent attributes.
fn set_at_path(value: &mut Value, steps: &[PathStep], leaf: Value) {
    let Some((step, rest)) = steps.split_first() else {
        *value = leaf;
        return;
    };
    match (step, value) {
        (PathStep::Attribute(name), Value::Object(fields)) => {
            if let Some(child) = fields.get_mut(name) {
                set_at_path(child, rest, leaf);
            }
        }
        (PathStep::Index(index), Value::List(items) | Value::Set(items)) => {
            if let Ok(index) = usize::try_from(*index) {
                if let Some(child) = items.get_mut(index) {
                    set_at_path(child, rest, leaf);
                }
            }
        }
        (PathStep::Key(key), Value::Map(entries)) => {
            if let Some(child) = entries.get_mut(key) {
                set_at_path(child, rest, leaf);
            }
        }
        _ => {}
    }
}

/// Convert a public [`Path`] into the protocol [`AttributePath`] Terraform reads
/// for `requires_replace`.
fn to_attribute_path(path: &Path) -> AttributePath {
    let steps = path
        .0
        .iter()
        .map(|step| Step {
            selector: Some(match step {
                PathStep::Attribute(name) => Selector::AttributeName(name.clone()),
                PathStep::Index(index) => Selector::ElementKeyInt(*index),
                PathStep::Key(key) => Selector::ElementKeyString(key.clone()),
            }),
        })
        .collect();
    AttributePath { steps }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use terraform_ir::{AttributeSchema, Block, Disposition, NestedBlock, NestedType};
    use terraform_value::{Type, Value};

    use super::*;

    /// Plan where the config is the proposal with the provider's own values
    /// (`arn`, …) left out, as Terraform builds it.
    fn plan(prior: &Value, proposed: Value, block: &Block) -> Plan {
        fn config(v: &Value, fields: Fields<'_>) -> Value {
            let Value::Object(o) = v else {
                return v.clone();
            };
            let mut o = o.clone();
            for a in fields.attributes {
                if a.disposition == Disposition::Computed {
                    o.insert(a.name.clone(), Value::Null);
                }
            }
            for (name, _, child) in fields.children() {
                if let Some(Value::List(items)) = o.get_mut(name) {
                    items.iter_mut().for_each(|i| *i = config(i, child));
                }
            }
            Value::Object(o)
        }
        let config = config(&proposed, block.fields());
        super::plan(prior, proposed, &config, block.fields())
    }

    fn block() -> Block {
        Block {
            attributes: vec![
                AttributeSchema {
                    force_new: true,
                    ..AttributeSchema::new("name", Type::String, Disposition::REQUIRED)
                },
                AttributeSchema::new("arn", Type::String, Disposition::Computed),
                AttributeSchema::new("note", Type::String, Disposition::OPTIONAL),
            ],
            nested_blocks: Vec::new(),
        }
    }

    fn obj(pairs: &[(&str, Value)]) -> Value {
        let mut m = BTreeMap::new();
        for (k, v) in pairs {
            m.insert(k.to_string(), v.clone());
        }
        Value::Object(m)
    }

    fn fields(v: &Value) -> &BTreeMap<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => panic!("expected object"),
        }
    }

    #[test]
    fn create_marks_computed_unknown_no_replace() {
        let proposed = obj(&[
            ("name", Value::String("a".into())),
            ("arn", Value::Null),
            ("note", Value::Null),
        ]);
        let p = plan(&Value::Null, proposed, &block());
        assert!(p.requires_replace.is_empty(), "create never replaces");
        assert!(fields(&p.planned)["arn"].is_unknown());
        assert!(fields(&p.planned)["note"].is_null(), "optional stays null");
    }

    #[test]
    fn destroy_plans_null() {
        let p = plan(
            &obj(&[("name", Value::String("a".into()))]),
            Value::Null,
            &block(),
        );
        assert!(p.planned.is_null());
        assert!(p.requires_replace.is_empty());
    }

    #[test]
    fn force_new_change_requires_replace_and_recomputes() {
        let prior = obj(&[
            ("name", Value::String("a".into())),
            ("arn", Value::String("arn:a".into())),
            ("note", Value::Null),
        ]);
        // name changed; proposed carries prior computed arn forward.
        let proposed = obj(&[
            ("name", Value::String("b".into())),
            ("arn", Value::String("arn:a".into())),
            ("note", Value::Null),
        ]);
        let p = plan(&prior, proposed, &block());
        assert_eq!(p.requires_replace.len(), 1, "name forces replacement");
        // Replacement => computed becomes unknown even though proposal had a value.
        assert!(fields(&p.planned)["arn"].is_unknown());
    }

    /// A block (`settings`, single) with a computed `id` inside it.
    fn block_with_nested() -> Block {
        Block {
            attributes: vec![AttributeSchema {
                force_new: true,
                ..AttributeSchema::new("name", Type::String, Disposition::REQUIRED)
            }],
            nested_blocks: vec![NestedBlock {
                name: "settings".into(),
                nesting: NestingMode::List,
                block: Block {
                    attributes: vec![
                        AttributeSchema::new("key", Type::String, Disposition::REQUIRED),
                        AttributeSchema::new("id", Type::String, Disposition::Computed),
                    ],
                    nested_blocks: Vec::new(),
                },
                min_items: 0,
                max_items: 0,
            }],
        }
    }

    #[test]
    fn default_applies_to_unset_optional_attribute() {
        let block = Block {
            attributes: vec![
                AttributeSchema::new("name", Type::String, Disposition::REQUIRED),
                AttributeSchema::new(
                    "region",
                    Type::String,
                    Disposition::Default(Value::String("us-east-1".into())),
                ),
            ],
            nested_blocks: Vec::new(),
        };

        // Unset (null) -> default applies.
        let p = plan(
            &Value::Null,
            obj(&[("name", Value::String("a".into())), ("region", Value::Null)]),
            &block,
        );
        assert_eq!(
            fields(&p.planned)["region"],
            Value::String("us-east-1".into())
        );

        // Set by the user -> the user's value wins over the default.
        let p = plan(
            &Value::Null,
            obj(&[
                ("name", Value::String("a".into())),
                ("region", Value::String("eu-west-1".into())),
            ]),
            &block,
        );
        assert_eq!(
            fields(&p.planned)["region"],
            Value::String("eu-west-1".into())
        );
    }

    #[test]
    fn default_wins_over_computed_unknown() {
        // An optional+computed attribute with a default takes the default (a known
        // value) rather than going unknown.
        let block = Block {
            attributes: vec![AttributeSchema::new(
                "size",
                Type::Number,
                Disposition::Default(Value::from(5.0)),
            )],
            nested_blocks: Vec::new(),
        };
        let p = plan(&Value::Null, obj(&[("size", Value::Null)]), &block);
        assert_eq!(fields(&p.planned)["size"], Value::from(5.0));
    }

    #[test]
    fn computed_attr_inside_block_marked_unknown_on_create() {
        let settings = Value::List(vec![obj(&[
            ("key", Value::String("k".into())),
            ("id", Value::Null),
        ])]);
        let proposed = obj(&[("name", Value::String("a".into())), ("settings", settings)]);

        let p = plan(&Value::Null, proposed, &block_with_nested());
        let Value::List(items) = &fields(&p.planned)["settings"] else {
            panic!("settings should be a list");
        };
        assert!(
            fields(&items[0])["id"].is_unknown(),
            "computed `id` inside the block should be planned unknown"
        );
        assert_eq!(fields(&items[0])["key"], Value::String("k".into()));
    }

    /// A `service` block-free resource whose `endpoints` is a **nested attribute**
    /// (list-nested) with a required `url` and a computed `health` inside it.
    fn block_with_nested_attribute() -> Block {
        Block {
            attributes: vec![
                AttributeSchema::new("name", Type::String, Disposition::REQUIRED),
                AttributeSchema {
                    nested_type: Some(NestedType {
                        nesting: NestingMode::List,
                        attributes: vec![
                            AttributeSchema::new("url", Type::String, Disposition::REQUIRED),
                            AttributeSchema::new("health", Type::String, Disposition::Computed),
                        ],
                    }),
                    // The cty `ty` is irrelevant to computed-unknown marking (which
                    // reads only `nested_type`); a list placeholder keeps the test lean.
                    ..AttributeSchema::new(
                        "endpoints",
                        Type::list(Type::String),
                        Disposition::REQUIRED,
                    )
                },
            ],
            nested_blocks: Vec::new(),
        }
    }

    #[test]
    fn computed_attr_inside_nested_attribute_marked_unknown_on_create() {
        let endpoints = Value::List(vec![obj(&[
            ("url", Value::String("https://a".into())),
            ("health", Value::Null),
        ])]);
        let proposed = obj(&[
            ("name", Value::String("web".into())),
            ("endpoints", endpoints),
        ]);

        let p = plan(&Value::Null, proposed, &block_with_nested_attribute());
        let Value::List(items) = &fields(&p.planned)["endpoints"] else {
            panic!("endpoints should be a list");
        };
        assert!(
            fields(&items[0])["health"].is_unknown(),
            "computed `health` inside the nested attribute should be planned unknown"
        );
        assert_eq!(fields(&items[0])["url"], Value::String("https://a".into()));
    }

    #[test]
    fn computed_attr_inside_block_unknown_on_replace() {
        // name (force_new) changes -> replacing -> even a *known* computed-in-block
        // value goes unknown.
        let inside = |id: &str| {
            Value::List(vec![obj(&[
                ("key", Value::String("k".into())),
                ("id", Value::String(id.into())),
            ])])
        };
        let prior = obj(&[
            ("name", Value::String("a".into())),
            ("settings", inside("old")),
        ]);
        let proposed = obj(&[
            ("name", Value::String("b".into())),
            ("settings", inside("old")),
        ]);

        let p = plan(&prior, proposed, &block_with_nested());
        assert_eq!(p.requires_replace.len(), 1, "name forces replacement");
        let Value::List(items) = &fields(&p.planned)["settings"] else {
            panic!("settings should be a list");
        };
        assert!(
            fields(&items[0])["id"].is_unknown(),
            "on replace, computed-in-block goes unknown even with a prior value"
        );
    }

    #[test]
    fn modification_marks_top_level_attribute_unknown() {
        // A bare name (via From<&str>) still targets a top-level attribute.
        let mut plan = plan(
            &Value::Null,
            obj(&[
                ("name", Value::String("a".into())),
                ("arn", Value::String("known".into())),
            ]),
            &block(),
        );
        apply_modifications(&mut plan, &PlanModifications::new().unknown("arn"));
        assert!(fields(&plan.planned)["arn"].is_unknown());
    }

    #[test]
    fn modification_marks_nested_block_attribute_unknown() {
        // settings[0].id is a *known* value the rule decides must be recomputed.
        let settings = Value::List(vec![obj(&[
            ("key", Value::String("k".into())),
            ("id", Value::String("known".into())),
        ])]);
        let mut plan = plan(
            &Value::Null,
            obj(&[("name", Value::String("a".into())), ("settings", settings)]),
            &block_with_nested(),
        );

        apply_modifications(
            &mut plan,
            &PlanModifications::new()
                .unknown(Path::root().attribute("settings").index(0).attribute("id")),
        );

        let Value::List(items) = &fields(&plan.planned)["settings"] else {
            panic!("settings should be a list");
        };
        assert!(
            fields(&items[0])["id"].is_unknown(),
            "the nested id should be marked unknown by path"
        );
        assert_eq!(
            fields(&items[0])["key"],
            Value::String("k".into()),
            "siblings untouched"
        );
    }

    #[test]
    fn modification_with_unresolvable_path_is_a_noop() {
        let mut plan = plan(
            &Value::Null,
            obj(&[("name", Value::String("a".into()))]),
            &block(),
        );
        let before = plan.planned.clone();
        // Index into a non-list, and a missing attribute: both silently skipped.
        apply_modifications(
            &mut plan,
            &PlanModifications::new()
                .unknown(Path::root().attribute("name").index(3))
                .unknown("does_not_exist"),
        );
        assert_eq!(
            plan.planned, before,
            "unresolvable paths leave the plan as-is"
        );
    }

    #[test]
    fn modification_require_replace_targets_nested_path() {
        let mut plan = plan(
            &Value::Null,
            obj(&[("name", Value::String("a".into()))]),
            &block(),
        );
        apply_modifications(
            &mut plan,
            &PlanModifications::new()
                .require_replace(Path::root().attribute("settings").index(0).attribute("id")),
        );
        assert_eq!(plan.requires_replace.len(), 1);
        let steps = &plan.requires_replace[0].steps;
        assert_eq!(steps.len(), 3);
        assert!(matches!(
            steps[0].selector,
            Some(Selector::AttributeName(ref n)) if n == "settings"
        ));
        assert!(matches!(
            steps[1].selector,
            Some(Selector::ElementKeyInt(0))
        ));
        assert!(matches!(
            steps[2].selector,
            Some(Selector::AttributeName(ref n)) if n == "id"
        ));
    }

    #[test]
    fn require_replace_dedupes_against_mechanical_paths() {
        let prior = obj(&[
            ("name", Value::String("a".into())),
            ("arn", Value::Null),
            ("note", Value::Null),
        ]);
        // name (force_new) changes -> mechanical requires_replace on `name`.
        let proposed = obj(&[
            ("name", Value::String("b".into())),
            ("arn", Value::Null),
            ("note", Value::Null),
        ]);
        let mut plan = plan(&prior, proposed, &block());
        assert_eq!(plan.requires_replace.len(), 1);
        // The author also asks to replace on `name`: deduped, not doubled.
        apply_modifications(&mut plan, &PlanModifications::new().require_replace("name"));
        assert_eq!(
            plan.requires_replace.len(),
            1,
            "duplicate path not added twice"
        );
    }

    #[test]
    fn keep_prior_also_undoes_a_replacement_it_caused() {
        let prior = obj(&[
            ("name", Value::String("vault".into())),
            ("arn", Value::String("arn:vault".into())),
            ("note", Value::Null),
        ]);
        let mut proposed = obj(&[
            ("name", Value::String("VAULT".into())),
            ("arn", Value::String("arn:vault".into())),
            ("note", Value::Null),
        ]);
        let mut config = proposed.clone();
        keep_prior(&[Path::from("name")], &prior, &mut proposed, &mut config);
        let p = super::plan(&prior, proposed, &config, block().fields());
        assert_eq!(p.planned, prior, "a no-op");
        assert!(p.requires_replace.is_empty());
    }

    /// `disk` blocks whose `kind` forces replacement, plus an optional+computed
    /// `size` and a defaulted `region` at the top.
    fn machine(nesting: NestingMode) -> Block {
        Block {
            attributes: vec![
                AttributeSchema {
                    force_new: true,
                    ..AttributeSchema::new("name", Type::String, Disposition::REQUIRED)
                },
                AttributeSchema::new("size", Type::String, Disposition::OptionalComputed),
                AttributeSchema {
                    force_new: true,
                    ..AttributeSchema::new(
                        "region",
                        Type::String,
                        Disposition::Default(Value::String("eu".into())),
                    )
                },
            ],
            nested_blocks: vec![NestedBlock {
                name: "disk".into(),
                nesting,
                block: Block {
                    attributes: vec![
                        AttributeSchema {
                            force_new: true,
                            ..AttributeSchema::new("kind", Type::String, Disposition::REQUIRED)
                        },
                        AttributeSchema::new("label", Type::String, Disposition::OPTIONAL),
                    ],
                    nested_blocks: Vec::new(),
                },
                min_items: 0,
                max_items: 0,
            }],
        }
    }

    fn s(v: &str) -> Value {
        Value::String(v.into())
    }

    #[test]
    fn replacement_keeps_what_the_user_configured() {
        let block = machine(NestingMode::List);
        let state = |name: &str, size: Value, region: Value| {
            obj(&[
                ("name", s(name)),
                ("size", size),
                ("region", region),
                ("disk", Value::List(vec![])),
            ])
        };
        let prior = state("a", s("big"), s("eu"));
        // Set in config: survives.
        let p = super::plan(
            &prior,
            state("b", s("big"), s("eu")),
            &state("b", s("big"), Value::Null),
            block.fields(),
        );
        assert_eq!(p.requires_replace.len(), 1);
        assert_eq!(fields(&p.planned)["size"], s("big"));
        assert_eq!(fields(&p.planned)["region"], s("eu"), "still the default");
        // Only carried over from prior: the new object gets its own.
        let p = super::plan(
            &prior,
            state("b", s("big"), s("eu")),
            &state("b", Value::Null, Value::Null),
            block.fields(),
        );
        assert!(fields(&p.planned)["size"].is_unknown());
    }

    #[test]
    fn unsetting_an_attribute_returns_to_its_default() {
        let block = machine(NestingMode::List);
        let state = |region: Value| {
            obj(&[
                ("name", s("a")),
                ("size", s("auto")),
                ("region", region),
                ("disk", Value::List(vec![])),
            ])
        };
        // Terraform proposes the prior value for an unset computed attribute.
        let p = super::plan(
            &state(s("us")),
            state(s("us")),
            &state(Value::Null),
            block.fields(),
        );
        assert_eq!(fields(&p.planned)["region"], s("eu"));
        assert_eq!(p.requires_replace.len(), 1, "region is force_new");
        // Already at the default: nothing to do.
        let p = super::plan(
            &state(s("eu")),
            state(s("eu")),
            &state(Value::Null),
            block.fields(),
        );
        assert_eq!(p.planned, state(s("eu")));
        assert!(p.requires_replace.is_empty());
    }

    #[test]
    fn a_default_inside_a_set_element_comes_back() {
        let rule = Block {
            attributes: vec![
                AttributeSchema::new("port", Type::String, Disposition::REQUIRED),
                AttributeSchema::new(
                    "proto",
                    Type::String,
                    Disposition::Default(Value::String("tcp".into())),
                ),
                AttributeSchema::new("id", Type::String, Disposition::Computed),
            ],
            nested_blocks: Vec::new(),
        };
        let block = Block {
            attributes: Vec::new(),
            nested_blocks: vec![NestedBlock {
                name: "rule".into(),
                nesting: NestingMode::Set,
                block: rule,
                min_items: 0,
                max_items: 0,
            }],
        };
        let r = |port: &str, proto: Value, id: Value| {
            obj(&[("port", s(port)), ("proto", proto), ("id", id)])
        };
        let rules = |items: Vec<Value>| obj(&[("rule", Value::Set(items))]);
        let prior = rules(vec![r("80", s("udp"), s("r1")), r("81", s("udp"), s("r2"))]);
        let config = rules(vec![
            r("80", Value::Null, Value::Null),
            r("81", s("udp"), Value::Null),
        ]);
        // Core carries `udp` over for both: it cannot know one line was removed.
        let p = super::plan(&prior, prior.clone(), &config, block.fields());
        assert_eq!(
            p.planned,
            rules(vec![r("80", s("tcp"), s("r1")), r("81", s("udp"), s("r2"))]),
        );
    }

    #[test]
    fn a_refresh_that_echoes_a_filled_in_default_keeps_it_unset() {
        let block = machine(NestingMode::List);
        let state = |region: Value| {
            obj(&[
                ("name", s("a")),
                ("size", s("big")),
                ("region", region),
                ("disk", Value::Null),
            ])
        };
        let stored = state(Value::Null);
        let filled = with_defaults(&stored, block.fields());
        assert_eq!(filled, state(s("eu")), "handlers see a complete model");
        let mut echoed = filled;
        unfill_defaults(&mut echoed, &stored, block.fields());
        assert_eq!(echoed, stored);
        // A refresh that learned something else is believed.
        let mut found = state(s("us"));
        unfill_defaults(&mut found, &stored, block.fields());
        assert_eq!(found, state(s("us")));
    }

    #[test]
    fn a_legitimately_null_computed_value_converges() {
        let prior = obj(&[
            ("name", s("a")),
            ("arn", Value::Null),
            ("note", Value::Null),
        ]);
        let p = plan(&prior, prior.clone(), &block());
        assert_eq!(p.planned, prior, "no change, no diff");
        // Once something does change, it may get a value.
        let mut changed = fields(&prior).clone();
        changed.insert("note".into(), s("new"));
        let p = plan(&prior, Value::Object(changed), &block());
        assert!(fields(&p.planned)["arn"].is_unknown());
    }

    #[test]
    fn force_new_inside_blocks_forces_replacement() {
        let disk = |kind: &str, label: &str| obj(&[("kind", s(kind)), ("label", s(label))]);
        let cases = [
            (NestingMode::Single, disk("ssd", "x"), disk("hdd", "x"), 2),
            (
                NestingMode::List,
                Value::List(vec![disk("ssd", "x")]),
                Value::List(vec![disk("hdd", "x")]),
                1,
            ),
            (
                NestingMode::Set,
                Value::Set(vec![disk("ssd", "x")]),
                Value::Set(vec![disk("ssd", "x"), disk("hdd", "y")]),
                1,
            ),
        ];
        for (nesting, before, after, path_len) in cases {
            let block = machine(nesting);
            let state = |d: &Value| {
                obj(&[
                    ("name", s("a")),
                    ("size", s("big")),
                    ("region", s("eu")),
                    ("disk", d.clone()),
                ])
            };
            let p = super::plan(
                &state(&before),
                state(&after),
                &state(&after),
                block.fields(),
            );
            assert_eq!(p.requires_replace.len(), 1, "{nesting:?}");
            assert_eq!(p.requires_replace[0].steps.len(), path_len, "{nesting:?}");
        }

        // Other changes in the block, and reordering a set, are in-place or no-ops.
        let block = machine(NestingMode::Set);
        let state = |d: Vec<Value>| {
            obj(&[
                ("name", s("a")),
                ("size", s("big")),
                ("region", s("eu")),
                ("disk", Value::Set(d)),
            ])
        };
        let prior = state(vec![disk("ssd", "x"), disk("hdd", "y")]);
        for after in [
            state(vec![disk("hdd", "y"), disk("ssd", "x")]),
            state(vec![disk("ssd", "relabelled"), disk("hdd", "y")]),
        ] {
            let p = super::plan(&prior, after.clone(), &after, block.fields());
            assert!(p.requires_replace.is_empty());
        }
    }

    #[test]
    fn in_place_update_keeps_computed() {
        let prior = obj(&[
            ("name", Value::String("a".into())),
            ("arn", Value::String("arn:a".into())),
            ("note", Value::String("old".into())),
        ]);
        // Only the non-force-new `note` changed.
        let proposed = obj(&[
            ("name", Value::String("a".into())),
            ("arn", Value::String("arn:a".into())),
            ("note", Value::String("new".into())),
        ]);
        let p = plan(&prior, proposed, &block());
        assert!(p.requires_replace.is_empty(), "no force_new change");
        assert_eq!(
            fields(&p.planned)["arn"],
            Value::String("arn:a".into()),
            "computed value preserved on in-place update"
        );
    }
}
