use std::fmt;

/// A value the **provider** produces, as a model field.
///
/// Using this type is what makes an attribute computed; there is no separate
/// marker to forget. While planning (and in the `planned` model handed to
/// `create`/`update`) it is [`Computed::Unknown`]; a handler must replace it with
/// [`Computed::Known`] before returning, and the runtime reports any it left
/// unknown by name. `Computed<Option<T>>` is a computed attribute that may
/// legitimately end up null.
#[cfg_attr(feature = "facet", derive(facet::Facet))]
#[cfg_attr(feature = "facet", repr(u8))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Computed<T> {
    /// The provider has produced the value.
    Known(T),
    /// Not produced yet.
    #[default]
    Unknown,
}

/// A [`Computed`] value was read before the provider produced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotYetKnown;

impl fmt::Display for NotYetKnown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a computed value was read before the provider produced it")
    }
}

impl std::error::Error for NotYetKnown {}

impl<T> Computed<T> {
    /// The value, if produced.
    pub const fn known(&self) -> Option<&T> {
        match self {
            Computed::Known(v) => Some(v),
            Computed::Unknown => None,
        }
    }

    /// The value, or an error that converts into a handler error, so
    /// `prior.id.get()?` works in `read`/`update`/`delete`.
    pub const fn get(&self) -> Result<&T, NotYetKnown> {
        match self {
            Computed::Known(v) => Ok(v),
            Computed::Unknown => Err(NotYetKnown),
        }
    }

    /// Whether the value is still unknown.
    pub const fn is_unknown(&self) -> bool {
        matches!(self, Computed::Unknown)
    }
}

impl<T> From<T> for Computed<T> {
    fn from(value: T) -> Self {
        Computed::Known(value)
    }
}

/// The wrapper types the reflection layers treat specially.
#[cfg(feature = "facet")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrapper {
    /// [`crate::TfValue`]: known / unknown / null.
    TfValue,
    /// [`Computed`]: provider-produced.
    Computed,
}

/// Recognize a [`Wrapper`] and its inner type. Matches on the defining crate as
/// well as the name, so an author's own `Computed` type is left alone.
#[cfg(feature = "facet")]
pub fn wrapper_of(shape: &'static facet::Shape) -> Option<(Wrapper, &'static facet::Shape)> {
    let kind = match shape.type_identifier {
        "TfValue" => Wrapper::TfValue,
        "Computed" => Wrapper::Computed,
        _ => return None,
    };
    if shape.module_path.and_then(|m| m.split("::").next()) != Some("terraform_value") {
        return None;
    }
    let facet::Type::User(facet::UserType::Enum(en)) = &shape.ty else {
        return None;
    };
    let known = en.variants.iter().find(|v| v.name == "Known")?;
    Some((kind, known.data.fields.first()?.shape()))
}
