//! Write-only attribute handling.
//!
//! A write-only attribute is an apply-time input (typically a secret) that is
//! **never persisted to state**. Terraform sends its real value in the *config*
//! of a plan/apply, but the prior/planned/new state always carry it as null. The
//! provider must honour that: every state it returns, and the planned state, has
//! write-only attributes nulled, while a handler still needs the real value at
//! apply time.
//!
//! - [`strip`] nulls every write-only attribute in a value (the state we hand
//!   back to Terraform).
//! - [`merge_from_config`] copies the real values out of the apply-time config
//!   into the planned value, so a `create`/`update` handler receives them before
//!   [`strip`] removes them from the result.

use terraform_ir::{Fields, NestingMode};
use terraform_value::Value;

/// Does the schema declare any write-only attribute, at any depth?
pub fn declared(fields: Fields<'_>) -> bool {
    fields.find(&|a| a.disposition.is_write_only()).is_some()
}

/// Null every write-only attribute in `value`, at any depth.
pub fn strip(value: &mut Value, fields: Fields<'_>) {
    let Value::Object(object) = value else {
        return;
    };
    for attr in fields.attributes {
        if attr.disposition.is_write_only() {
            object.insert(attr.name.clone(), Value::Null);
        }
    }
    for (name, _, child) in fields.children() {
        if let Some(value) = object.get_mut(name) {
            for element in elements_mut(value) {
                strip(element, child);
            }
        }
    }
}

/// Copy write-only values from `config` into `state`, aligning list elements by
/// index and map entries by key. **Set elements are skipped**: they have no stable
/// identity to align by, and Terraform does not allow write-only attributes inside
/// them.
pub fn merge_from_config(state: &mut Value, config: &Value, fields: Fields<'_>) {
    let (Value::Object(state), Value::Object(config)) = (state, config) else {
        return;
    };
    for attr in fields.attributes {
        if attr.disposition.is_write_only() {
            if let Some(value) = config.get(&attr.name) {
                state.insert(attr.name.clone(), value.clone());
            }
        }
    }
    for (name, nesting, child) in fields.children() {
        if let (Some(s), Some(c)) = (state.get_mut(name), config.get(name)) {
            for (s, c) in aligned_mut(s, c, nesting) {
                merge_from_config(s, c, child);
            }
        }
    }
}

/// The objects of a nested value: itself, or each element of a collection. Empty
/// for null/unknown.
pub(crate) fn elements_mut(value: &mut Value) -> Vec<&mut Value> {
    match value {
        Value::Object(_) => vec![value],
        Value::List(items) | Value::Set(items) => items.iter_mut().collect(),
        Value::Map(entries) => entries.values_mut().collect(),
        _ => Vec::new(),
    }
}

/// Pair each object of a nested value with its counterpart in `config`.
pub(crate) fn aligned_mut<'a>(
    value: &'a mut Value,
    config: &'a Value,
    nesting: NestingMode,
) -> Vec<(&'a mut Value, &'a Value)> {
    match (nesting, value, config) {
        (NestingMode::Single, value, config) => vec![(value, config)],
        (NestingMode::List, Value::List(a), Value::List(b)) => a.iter_mut().zip(b).collect(),
        (NestingMode::Map, Value::Map(a), Value::Map(b)) => a
            .iter_mut()
            .filter_map(|(k, v)| Some((v, b.get(k)?)))
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use terraform_ir::{AttributeSchema, Block, Disposition, NestedBlock, NestedType};
    use terraform_value::Type;

    use super::*;

    #[test]
    fn covers_nested_attributes_not_just_blocks() {
        let secret = AttributeSchema::new(
            "secret",
            Type::String,
            Disposition::Optional { write_only: true },
        );
        let schema = Block {
            attributes: vec![AttributeSchema {
                nested_type: Some(NestedType {
                    nesting: NestingMode::List,
                    attributes: vec![secret],
                }),
                ..AttributeSchema::new("users", Type::Dynamic, Disposition::REQUIRED)
            }],
            nested_blocks: Vec::new(),
        };
        let users = |v: Value| {
            let user = Value::Object(BTreeMap::from([("secret".to_string(), v)]));
            Value::Object(BTreeMap::from([(
                "users".to_string(),
                Value::List(vec![user]),
            )]))
        };
        let config = users(Value::String("hunter2".into()));
        let null = users(Value::Null);

        assert!(declared(schema.fields()));
        let mut value = null.clone();
        merge_from_config(&mut value, &config, schema.fields());
        assert_eq!(value, config, "the handler sees the secret");
        strip(&mut value, schema.fields());
        assert_eq!(value, null, "state does not");
    }

    fn obj(pairs: &[(&str, Value)]) -> Value {
        Value::Object(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    }

    fn fields(v: &Value) -> &BTreeMap<String, Value> {
        match v {
            Value::Object(m) => m,
            _ => panic!("expected object"),
        }
    }

    fn block_with_secret() -> Block {
        Block {
            attributes: vec![
                AttributeSchema::new("name", Type::String, Disposition::REQUIRED),
                AttributeSchema::new(
                    "password",
                    Type::String,
                    Disposition::Optional { write_only: true },
                ),
            ],
            nested_blocks: Vec::new(),
        }
    }

    #[test]
    fn declared_detects_write_only() {
        assert!(declared(block_with_secret().fields()));
        assert!(!declared(
            Block {
                attributes: vec![AttributeSchema::new(
                    "name",
                    Type::String,
                    Disposition::REQUIRED
                )],
                nested_blocks: Vec::new(),
            }
            .fields()
        ));
    }

    #[test]
    fn strip_nulls_top_level_write_only() {
        let mut v = obj(&[
            ("name", Value::String("db".into())),
            ("password", Value::String("hunter2".into())),
        ]);
        strip(&mut v, block_with_secret().fields());
        assert_eq!(fields(&v)["name"], Value::String("db".into()));
        assert!(fields(&v)["password"].is_null());
    }

    #[test]
    fn merge_pulls_write_only_from_config() {
        // Planned state nulls the secret; config carries the real value.
        let mut planned = obj(&[
            ("name", Value::String("db".into())),
            ("password", Value::Null),
        ]);
        let config = obj(&[
            ("name", Value::String("db".into())),
            ("password", Value::String("hunter2".into())),
        ]);
        merge_from_config(&mut planned, &config, block_with_secret().fields());
        assert_eq!(
            fields(&planned)["password"],
            Value::String("hunter2".into()),
            "handler should receive the real write-only value"
        );
    }

    #[test]
    fn strip_recurses_into_nested_block() {
        let block = Block {
            attributes: vec![AttributeSchema::new(
                "name",
                Type::String,
                Disposition::REQUIRED,
            )],
            nested_blocks: vec![NestedBlock {
                name: "auth".into(),
                nesting: NestingMode::List,
                block: block_with_secret(),
                min_items: 0,
                max_items: 0,
            }],
        };
        let mut v = obj(&[
            ("name", Value::String("a".into())),
            (
                "auth",
                Value::List(vec![obj(&[
                    ("name", Value::String("primary".into())),
                    ("password", Value::String("s3cr3t".into())),
                ])]),
            ),
        ]);
        strip(&mut v, block.fields());
        let Value::List(items) = &fields(&v)["auth"] else {
            panic!("auth should be a list");
        };
        assert!(
            fields(&items[0])["password"].is_null(),
            "write-only inside a block is nulled too"
        );
    }
}
