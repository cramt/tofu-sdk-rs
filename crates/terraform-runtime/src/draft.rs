//! [`Draft`]: a model whose values may not all be known yet.

use std::marker::PhantomData;

use facet::Facet;
use terraform_codec::{from_value, TypedErrorKind};
use terraform_value::{TfValue, Value};

use crate::resource::{decode_diag, Diagnostics, Path};

/// An `M` that may still contain unknown values, as `validate` and `modify_plan`
/// see it: a config can reference another resource's output, which has no value
/// until that resource is applied.
///
/// There is deliberately no way to read a field without saying what happens when
/// it is unknown:
///
/// ```ignore
/// // All-or-nothing: judge the config once every value is known. Terraform
/// // validates and plans again by then, so nothing slips through.
/// let Some(cfg) = config.complete() else { return Vec::new() };
///
/// // Field by field, when some checks can run early.
/// if let TfValue::Known(port) = config.get::<i64>("port") { … }
/// ```
///
/// A [`Computed`](terraform_value::Computed) or [`TfValue`] field can hold an
/// unknown itself, so it does not make a draft incomplete.
pub struct Draft<M> {
    value: Value,
    model: PhantomData<fn() -> M>,
}

impl<M: Facet<'static>> Draft<M> {
    /// Wrap a decoded value, rejecting one that no later value could fix (an
    /// integer out of range, a quotient type's failed parse).
    pub(crate) fn new(context: &str, value: Value) -> Result<Self, Diagnostics> {
        match from_value::<M>(&value) {
            Err(e) if !matches!(e.kind, TypedErrorKind::Unknown(_)) => Err(decode_diag(context, e)),
            _ => Ok(Draft {
                value,
                model: PhantomData,
            }),
        }
    }

    /// The model, or `None` while a plain field is still unknown.
    pub fn complete(&self) -> Option<M> {
        from_value(&self.value).ok()
    }

    /// One attribute, with its known/unknown/null state. A collection or object with
    /// an unknown anywhere inside is unknown, unless `T` can hold it
    /// (`Vec<TfValue<_>>`).
    ///
    /// # Panics
    ///
    /// If the model has no attribute at `path`, or it does not decode as `T`: both
    /// are bugs in the provider. The runtime reports a handler panic as a
    /// diagnostic.
    pub fn get<T: Facet<'static>>(&self, path: impl Into<Path>) -> TfValue<T> {
        let path = path.into();
        let mut value = &self.value;
        for step in &path.0 {
            match value {
                Value::Unknown => return TfValue::Unknown,
                Value::Null => return TfValue::Null,
                _ => {}
            }
            value = step
                .descend(value)
                .unwrap_or_else(|| panic!("the model has no attribute at {path:?}"));
        }
        match value {
            Value::Unknown => TfValue::Unknown,
            Value::Null => TfValue::Null,
            known => match from_value(known) {
                Ok(v) => TfValue::Known(v),
                Err(e) if matches!(e.kind, TypedErrorKind::Unknown(_)) => TfValue::Unknown,
                Err(e) => panic!("reading {path:?} from the draft: {e}"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Facet)]
    struct M {
        name: String,
        port: u16,
        id: terraform_value::Computed<String>,
    }

    fn draft(name: Value, port: Value) -> Result<Draft<M>, Diagnostics> {
        Draft::new(
            "decode",
            Value::Object(BTreeMap::from([
                ("name".to_string(), name),
                ("port".to_string(), port),
                ("id".to_string(), Value::Unknown),
            ])),
        )
    }

    #[test]
    fn unknown_fields_make_it_incomplete_but_readable() {
        let d = draft(Value::Unknown, Value::from(80i64)).unwrap();
        assert!(d.complete().is_none());
        assert_eq!(d.get::<String>("name"), TfValue::Unknown);
        assert_eq!(d.get::<u16>("port"), TfValue::Known(80));
    }

    #[test]
    fn an_unknown_element_makes_the_collection_unknown() {
        #[derive(Facet)]
        struct Tags {
            #[allow(dead_code)]
            tags: Vec<String>,
        }
        let tags = Value::List(vec![Value::String("a".into()), Value::Unknown]);
        let d: Draft<Tags> = Draft::new(
            "decode",
            Value::Object(BTreeMap::from([("tags".to_string(), tags)])),
        )
        .unwrap();
        assert_eq!(d.get::<Vec<String>>("tags"), TfValue::Unknown);
        assert_eq!(
            d.get::<Vec<TfValue<String>>>("tags"),
            TfValue::Known(vec![TfValue::Known("a".into()), TfValue::Unknown])
        );
    }

    #[test]
    fn an_unknown_computed_field_does_not() {
        let m = draft(Value::String("a".into()), Value::from(80i64))
            .unwrap()
            .complete()
            .expect("complete");
        assert_eq!((m.name.as_str(), m.port), ("a", 80));
        assert!(m.id.is_unknown());
    }

    #[test]
    fn a_value_that_can_never_fit_is_reported_at_its_attribute() {
        let Err(diags) = draft(Value::String("a".into()), Value::from(70_000i64)) else {
            panic!("70000 is not a u16");
        };
        assert_eq!(diags[0].attribute, ["port"]);
    }
}
