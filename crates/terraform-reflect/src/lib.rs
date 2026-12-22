//! Reflection: Rust types -> provider semantic IR.
//!
//! This crate is the bridge from facet's reflection graph to [`terraform_ir`].
//! It walks a [`facet::Shape`] and reads the `#[facet(terraform::...)]`
//! extension attributes (declared in `terraform-attrs`) to produce a
//! [`terraform_ir::Block`].
//!
//! Most of an attribute's meaning comes from its Rust *type* (`Option`,
//! `Computed`, `TfValue`, sets vs lists); the markers cover only what a type can't
//! say.

mod reader;

pub use reader::{
    data_source_list_name, data_source_name, ephemeral_name, reflect_action, reflect_block,
    reflect_config_block, reflect_data_source, reflect_data_source_list, reflect_ephemeral,
    reflect_function, reflect_list_resource, reflect_resource, reflect_state_store,
    reflect_variadic_function, resource_name, ReflectError,
};

#[cfg(test)]
mod spike_tests {
    //! Minimal proof that facet's extension-attribute system carries our
    //! `terraform::*` metadata and that we can read it back at runtime. If this
    //! fails, the whole reflection strategy is invalid and everything downstream
    //! needs rethinking — so it is the first test.

    use facet::Facet;
    use terraform_attrs as terraform;

    #[derive(Facet)]
    #[facet(terraform::resource)]
    #[allow(dead_code)]
    struct Bucket {
        #[facet(terraform::force_new)]
        name: String,

        #[facet(terraform::sensitive)]
        arn: String,
    }

    fn fields() -> &'static [facet::Field] {
        match &Bucket::SHAPE.ty {
            facet::Type::User(facet::UserType::Struct(s)) => s.fields,
            _ => panic!("Bucket should reflect as a struct"),
        }
    }

    #[test]
    fn container_attr_round_trips() {
        let present = Bucket::SHAPE
            .attributes
            .iter()
            .any(|a| a.ns == Some("terraform") && a.key == "resource");
        assert!(
            present,
            "Bucket should carry the terraform::resource marker"
        );
    }

    #[test]
    fn field_attrs_round_trip() {
        let fields = fields();

        let name = fields.iter().find(|f| f.name == "name").unwrap();
        assert!(
            name.has_attr(Some("terraform"), "force_new"),
            "name should be terraform::force_new"
        );
        assert!(
            !name.has_attr(Some("terraform"), "sensitive"),
            "name should not be sensitive"
        );

        let arn = fields.iter().find(|f| f.name == "arn").unwrap();
        assert!(
            arn.has_attr(Some("terraform"), "sensitive"),
            "arn should be terraform::sensitive"
        );
        assert!(
            !arn.has_attr(Some("terraform"), "required"),
            "arn should not be required"
        );
    }
}
