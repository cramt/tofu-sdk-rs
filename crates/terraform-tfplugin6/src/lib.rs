//! Terraform plugin protocol v6 (`tfplugin6`) backend.
//!
//! This is the Terraform-specific backend: it owns the generated protocol types
//! ([`tfplugin6`]) and the [`emit`]ter that lowers [`terraform_ir`] into a
//! [`tfplugin6::Schema`]. The wire format stays in here, out of the IR.

/// Generated Terraform plugin protocol v6 message types.
///
/// These prost-generated types are an implementation detail of the Terraform
/// backend and must never appear in the public provider API.
#[allow(clippy::all, clippy::pedantic, rustdoc::all, missing_docs)]
pub mod tfplugin6 {
    include!(concat!(env!("OUT_DIR"), "/tfplugin6.rs"));
}

/// Generated types of go-plugin's own controller service.
#[allow(clippy::all, clippy::pedantic, rustdoc::all, missing_docs)]
pub mod go_plugin {
    include!(concat!(env!("OUT_DIR"), "/plugin.rs"));
}

mod emit;

pub use emit::{
    emit_block, emit_functions, emit_identity_schemas, emit_metadata, emit_provider_schema,
    emit_schema, server_capabilities, SchemaRole,
};
