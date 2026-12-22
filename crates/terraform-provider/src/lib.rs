//! Public, user-facing provider API.
//!
//! Provider authors depend on this crate. It re-exports the derive, the
//! `terraform::*` attribute namespace, the provider IR types, and the reflection
//! entry points. Generated Terraform protocol types never appear in this surface
//! — emitting them is the job of an internal backend crate.
//!
//! ```
//! use terraform_provider::{terraform, Computed, Facet};
//! use terraform_provider::reflect_resource;
//!
//! #[derive(Facet)]
//! #[facet(terraform::resource)]
//! struct Bucket {
//!     // non-`Option` ⇒ inferred required; no `required` marker needed
//!     #[facet(terraform::force_new)]
//!     name: String,
//!     // provider-produced ⇒ the type says so
//!     arn: Computed<String>,
//! }
//!
//! let resource = reflect_resource::<Bucket>("aws_s3_bucket").unwrap();
//! assert_eq!(resource.name, "aws_s3_bucket");
//! assert_eq!(resource.block.attributes.len(), 2);
//! ```

/// Re-export of facet's derive so authors write `use terraform_provider::Facet;`.
pub use facet::Facet;

/// The `#[facet(terraform::...)]` attribute namespace.
///
/// Authors bring this into scope as `terraform` (the facet convention) so they
/// can write `#[facet(terraform::force_new)]`:
///
/// ```ignore
/// use terraform_provider::terraform;
/// ```
pub use terraform_attrs as terraform;

/// The provider IR.
pub use terraform_ir as ir;

/// Terraform value semantics (the `cty` type system and known/unknown/null).
pub use terraform_value as value;

/// The field types that carry value semantics: `Computed<T>` for what the provider
/// produces, `TfValue<T>` for an input that must tell "unknown" from "null". A plain
/// `T` is always known, and decoding anything else into it is an error.
pub use terraform_value::{Computed, TfValue};

/// Reflection entry points: Rust types -> provider IR.
pub use terraform_reflect::{
    data_source_list_name, data_source_name, ephemeral_name, reflect_block, reflect_data_source,
    reflect_data_source_list, reflect_ephemeral, reflect_function, reflect_resource,
    reflect_state_store, reflect_variadic_function, resource_name, ReflectError,
};
