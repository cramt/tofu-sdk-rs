//! Provider semantic intermediate representation (IR).
//!
//! This is the SDK's internal contract: frontends (facet reflection, the Node
//! binding) produce it, and the runtime and the `tfplugin6` emitter consume it. It
//! speaks *Terraform's* concepts (resources, state stores, `force_new`, `cty`
//! types) on purpose. What it leaves out is the wire: protobuf, msgpack and gRPC.
//!
//! ```text
//! Rust types ─ facet reflection ─┐
//!                                ├─► [this IR] ─► planner, codec, tfplugin6
//! Zod types ─── Node binding ────┘
//! ```

use terraform_value::{ObjectAttr, Type, Value};

/// The complete schema for a provider: its own configuration plus every resource
/// and data source it exposes.
///
/// These IR types are `PartialEq` but not `Eq`: an [`AttributeSchema`] can carry
/// a default [`Value`], whose `Number` may be a float (no total equality).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProviderSchema {
    /// Provider-level configuration block (e.g. credentials, region).
    pub provider: Option<Block>,
    /// Managed resources keyed by type name (e.g. `aws_s3_bucket`).
    pub resources: Vec<ResourceSchema>,
    /// Read-only data sources keyed by type name.
    pub data_sources: Vec<DataSourceSchema>,
    /// Ephemeral resources keyed by type name (e.g. `aws_session_token`): values
    /// produced for the duration of a single operation and never persisted.
    pub ephemeral_resources: Vec<EphemeralSchema>,
    /// List resources keyed by type name: a queryable enumeration of existing
    /// instances of the managed resource of the same name.
    pub list_resources: Vec<ListResourceSchema>,
    /// State stores keyed by type name (e.g. `s3`): provider-defined Terraform
    /// state backends that read/write raw state bytes and manage locks.
    pub state_stores: Vec<StateStoreSchema>,
    /// Actions keyed by type name: provider-defined imperative operations
    /// (`validate`/`plan`/`invoke`) triggered from configuration.
    pub actions: Vec<ActionSchema>,
    /// Provider-defined functions, callable from HCL as `provider::<p>::<name>`.
    pub functions: Vec<FunctionSignature>,
}

/// A provider-defined function's signature: its positional parameters, an
/// optional trailing variadic parameter, and its return type. Functions are
/// pure (no provider configuration or state) and run without `ConfigureProvider`.
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionSignature {
    /// The function name, called in HCL as `provider::<provider>::<name>(…)`.
    pub name: String,
    /// The ordered positional parameters.
    pub parameters: Vec<Parameter>,
    /// An optional final parameter accepting zero or more trailing arguments
    /// (Terraform passes them as a list of the parameter type). `None` for a
    /// fixed-arity function.
    pub variadic: Option<Parameter>,
    /// The function's return type.
    pub return_type: Type,
    /// One-line human-readable summary.
    pub summary: String,
    /// Longer human-readable documentation.
    pub description: String,
}

/// A single function parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct Parameter {
    /// Display name for the parameter.
    pub name: String,
    /// The parameter's type constraint.
    pub ty: Type,
    /// Whether a null argument is accepted (true for an `Option<T>` parameter);
    /// when false, Terraform rejects a null argument before calling.
    pub allow_null: bool,
    /// Whether the function tolerates an unknown argument; when false (the
    /// default), Terraform skips the call and assumes an unknown result.
    pub allow_unknown: bool,
    /// Human-readable documentation for the parameter.
    pub description: String,
}

/// A managed resource type.
#[derive(Debug, Clone, PartialEq)]
pub struct ResourceSchema {
    /// Fully-qualified type name, e.g. `aws_s3_bucket`.
    pub name: String,
    /// The current state-schema version. Terraform stores this with each
    /// resource's state and calls `UpgradeResourceState` to migrate older state
    /// forward when this number is higher than the stored one.
    pub version: i64,
    /// The resource's attribute/block structure.
    pub block: Block,
    /// The resource's identity schema, if it declares one — a small, stable set
    /// of attributes that uniquely identify the resource independent of its
    /// config. `None` means the resource has no identity.
    pub identity: Option<IdentitySchema>,
}

/// A resource's identity: a stable set of attributes that uniquely identify the
/// resource, used for import-by-identity and tracking across config changes.
#[derive(Debug, Clone, PartialEq)]
pub struct IdentitySchema {
    /// Bumped whenever the identity structure changes; Terraform calls
    /// `UpgradeResourceIdentity` to migrate stored identity forward.
    pub version: i64,
    /// The attributes forming the identity.
    pub attributes: Vec<IdentityAttribute>,
}

/// A single attribute within an [`IdentitySchema`].
#[derive(Debug, Clone, PartialEq)]
pub struct IdentityAttribute {
    /// Attribute name, matching the resource attribute it mirrors.
    pub name: String,
    /// The attribute's `cty` type.
    pub ty: Type,
    /// Human-readable description.
    pub description: Option<String>,
    /// The caller must supply this attribute to import by identity.
    pub required_for_import: bool,
    /// The caller may supply this attribute to import by identity.
    pub optional_for_import: bool,
}

/// A data source type.
#[derive(Debug, Clone, PartialEq)]
pub struct DataSourceSchema {
    /// Fully-qualified type name, e.g. `aws_s3_bucket`.
    pub name: String,
    /// The data source's attribute/block structure.
    pub block: Block,
}

/// An ephemeral resource type.
///
/// Structurally identical to a [`DataSourceSchema`] — a name plus a [`Block`]
/// (settable config inputs plus computed result attributes) — but driven by the
/// `Open`/`Renew`/`Close` lifecycle rather than a read. Its result is never
/// written to state, so there is no version and no drift.
#[derive(Debug, Clone, PartialEq)]
pub struct EphemeralSchema {
    /// Fully-qualified type name, e.g. `aws_session_token`.
    pub name: String,
    /// The ephemeral resource's attribute/block structure.
    pub block: Block,
}

/// A list resource type: a queryable enumeration of existing instances of the
/// managed resource of the **same type name**.
///
/// Unlike a data source, a list resource produces resource *identities* (and
/// optionally the full resource object) rather than an arbitrary read result. It
/// reuses the managed resource's [`IdentitySchema`] and object type by
/// construction — the runtime projects each listed instance into an identity and,
/// when the host requests it, the full resource object. Only the `config` block
/// (the query/filter inputs) is published as the list resource's own schema; the
/// identity schema is the managed resource's, already known to the host.
#[derive(Debug, Clone, PartialEq)]
pub struct ListResourceSchema {
    /// Fully-qualified type name, matching the managed resource it lists.
    pub name: String,
    /// The query/filter configuration block (the `list {}` schema).
    pub config: Block,
    /// The identity each listed instance is projected into — the managed
    /// resource's identity schema (a list resource always produces identities).
    pub identity: IdentitySchema,
    /// The `cty` object type of the full resource, used to encode the optional
    /// `resource_object` of each result (the managed resource's object type).
    pub object_type: Type,
}

/// A provider-defined state store: a Terraform state backend implemented by the
/// provider.
///
/// Structurally just a name plus a config [`Block`] (the settable backend
/// configuration — bucket, region, credentials, …), like a [`DataSourceSchema`].
/// The byte-level read/write/lock operations are runtime behavior, not schema, so
/// they do not appear here — only the configuration the host validates and passes
/// to `ConfigureStateStore`.
#[derive(Debug, Clone, PartialEq)]
pub struct StateStoreSchema {
    /// Fully-qualified type name, e.g. `s3`.
    pub name: String,
    /// The state store's configuration block.
    pub block: Block,
}

/// A provider-defined action: an imperative operation triggered from
/// configuration (an `action "<name>" "<label>" {}` block), invoked during apply.
///
/// Structurally just a name plus a config [`Block`] (the action's inputs), like a
/// [`StateStoreSchema`]. The `validate`/`plan`/`invoke` lifecycle is runtime
/// behavior, not schema, so it does not appear here.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionSchema {
    /// Fully-qualified type name, e.g. `aws_lambda_invoke`.
    pub name: String,
    /// The action's configuration block.
    pub block: Block,
}

/// A configuration block: a flat set of attributes plus any nested blocks.
///
/// Mirrors the Terraform notion of a schema block.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Block {
    /// Scalar / collection attributes declared directly on this block.
    pub attributes: Vec<AttributeSchema>,
    /// Nested blocks (repeatable or singleton sub-structures).
    pub nested_blocks: Vec<NestedBlock>,
}

/// The contents of a [`Block`] or a [`NestedType`], so a walk over a schema
/// handles both the same way instead of forgetting one of them.
#[derive(Debug, Clone, Copy)]
pub struct Fields<'a> {
    /// Attributes declared at this level.
    pub attributes: &'a [AttributeSchema],
    /// Nested blocks at this level (always empty inside a nested attribute).
    pub nested_blocks: &'a [NestedBlock],
}

impl<'a> Fields<'a> {
    /// Every structured child: nested blocks and nested attributes.
    pub fn children(self) -> impl Iterator<Item = (&'a str, NestingMode, Fields<'a>)> {
        let attributes = self.attributes.iter().filter_map(|a| {
            let nested = a.nested_type.as_ref()?;
            Some((a.name.as_str(), nested.nesting, nested.fields()))
        });
        let blocks = self
            .nested_blocks
            .iter()
            .map(|b| (b.name.as_str(), b.nesting, b.block.fields()));
        attributes.chain(blocks)
    }

    /// The first attribute at any depth matching `pred`.
    pub fn find(self, pred: &dyn Fn(&AttributeSchema) -> bool) -> Option<&'a AttributeSchema> {
        self.attributes
            .iter()
            .find(|a| pred(a))
            .or_else(|| self.children().find_map(|(_, _, child)| child.find(pred)))
    }
}

impl Block {
    /// This block's contents, for schema walks.
    pub fn fields(&self) -> Fields<'_> {
        Fields {
            attributes: &self.attributes,
            nested_blocks: &self.nested_blocks,
        }
    }

    /// The `cty` object type a value of this block takes on the wire.
    ///
    /// Used to drive the value codec for this block's `DynamicValue`s. An
    /// attribute is optional in the object type unless it is required; each
    /// nested block contributes an attribute typed by its nesting mode.
    pub fn cty_type(&self) -> Type {
        let mut attrs: Vec<ObjectAttr> = self
            .attributes
            .iter()
            .map(|a| ObjectAttr {
                name: a.name.clone(),
                ty: a.ty.clone(),
                optional: !a.disposition.is_required(),
            })
            .collect();

        for nested in &self.nested_blocks {
            let inner = nested.block.cty_type();
            let ty = match nested.nesting {
                NestingMode::Single => inner,
                NestingMode::List => Type::list(inner),
                NestingMode::Set => Type::set(inner),
                NestingMode::Map => Type::map(inner),
            };
            attrs.push(ObjectAttr {
                name: nested.name.clone(),
                ty,
                optional: true,
            });
        }

        Type::Object(attrs)
    }
}

/// A single attribute within a [`Block`].
#[derive(Debug, Clone, PartialEq)]
pub struct AttributeSchema {
    /// Attribute name as written in configuration.
    pub name: String,
    /// The attribute's `cty` type.
    pub ty: Type,
    /// Human-readable description (typically from doc comments).
    pub description: Option<String>,
    /// Who sets the attribute, and what happens when the caller does not.
    pub disposition: Disposition,
    /// The value is sensitive and should be redacted in UI/logs.
    pub sensitive: bool,
    /// Changing this attribute forces resource replacement.
    pub force_new: bool,
    /// If set, the attribute is deprecated; the string is the message shown to
    /// users (may be empty). `None` means not deprecated.
    pub deprecated: Option<String>,
    /// A structured object/collection whose *inner* attributes each carry their
    /// own dispositions (`computed`/`optional`/`sensitive`/…) — a Terraform
    /// **nested attribute** (`foo = { … }` / `foo = [{ … }]`), distinct from a
    /// flat `cty` object whose inner fields are one uniform type. When set, `ty`
    /// still holds the equivalent `cty` type (so the codec en/decodes the value
    /// unchanged); `nested_type` drives the schema emission (so inner `computed`
    /// is declared) and plan-time computed-unknown marking. `None` for an
    /// ordinary attribute.
    pub nested_type: Option<NestedType>,
}

impl AttributeSchema {
    /// Create an attribute with no extra flags.
    pub fn new(name: impl Into<String>, ty: Type, disposition: Disposition) -> Self {
        AttributeSchema {
            name: name.into(),
            ty,
            description: None,
            disposition,
            sensitive: false,
            force_new: false,
            deprecated: None,
            nested_type: None,
        }
    }
}

/// Who sets an attribute. An enum rather than `required`/`optional`/`computed`/
/// `write_only` flags, because most combinations of those are schemas Terraform
/// rejects.
#[derive(Debug, Clone, PartialEq)]
pub enum Disposition {
    /// The caller must set it.
    Required {
        /// Supplied at apply time, never persisted: the runtime nulls it out of
        /// every planned and returned state, and handlers get it from config.
        write_only: bool,
    },
    /// The caller may set it; unset stays null.
    Optional {
        /// See [`Disposition::Required`].
        write_only: bool,
    },
    /// Only the provider sets it.
    Computed,
    /// The caller may set it, otherwise the provider does.
    OptionalComputed,
    /// The caller may set it, otherwise the SDK fills in this value. Terraform has
    /// no schema-level default, so managed schemas publish this as
    /// optional + computed (a planned value may only differ from config on a
    /// computed attribute).
    Default(Value),
}

impl Disposition {
    /// [`Disposition::Required`], persisted.
    pub const REQUIRED: Self = Disposition::Required { write_only: false };
    /// [`Disposition::Optional`], persisted.
    pub const OPTIONAL: Self = Disposition::Optional { write_only: false };

    /// Whether the caller must set the attribute.
    pub fn is_required(&self) -> bool {
        matches!(self, Disposition::Required { .. })
    }

    /// Whether the provider produces the value when the caller does not.
    pub fn is_provider_filled(&self) -> bool {
        matches!(self, Disposition::Computed | Disposition::OptionalComputed)
    }

    /// Whether the value is never persisted.
    pub fn is_write_only(&self) -> bool {
        matches!(
            self,
            Disposition::Required { write_only: true } | Disposition::Optional { write_only: true }
        )
    }

    /// The SDK-supplied default, if any.
    pub fn default_value(&self) -> Option<&Value> {
        match self {
            Disposition::Default(value) => Some(value),
            _ => None,
        }
    }
}

/// A structured **nested attribute** type: a set of inner attributes (each with
/// its own dispositions) repeated per a [`NestingMode`]. The attribute analog of
/// a [`NestedBlock`] — assignment syntax (`foo = { … }`) rather than block syntax
/// (`foo { … }`) — and the only way to carry a *computed* (or per-field
/// sensitive) attribute inside structured data.
#[derive(Debug, Clone, PartialEq)]
pub struct NestedType {
    /// How the object repeats (`Single` → one object, `List`/`Set`/`Map` →
    /// a collection of objects).
    pub nesting: NestingMode,
    /// The inner attributes, each carrying its own required/optional/computed/…
    /// flags (and possibly their own `nested_type`, recursively).
    pub attributes: Vec<AttributeSchema>,
}

impl NestedType {
    /// This nested attribute's contents, for schema walks.
    pub fn fields(&self) -> Fields<'_> {
        Fields {
            attributes: &self.attributes,
            nested_blocks: &[],
        }
    }
}

/// How a nested block may be repeated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestingMode {
    /// Exactly one (or zero) instance.
    Single,
    /// An ordered list of instances.
    List,
    /// An unordered set of instances.
    Set,
    /// A string-keyed map of instances.
    Map,
}

/// A nested block within a [`Block`].
#[derive(Debug, Clone, PartialEq)]
pub struct NestedBlock {
    /// Block type name, e.g. `lifecycle_rule`.
    pub name: String,
    /// How the block repeats.
    pub nesting: NestingMode,
    /// The nested block's own structure.
    pub block: Block,
    /// Minimum number of instances. For a [`NestingMode::Single`] block, `1`
    /// means the block is *required* and `0` means optional. For `List`/`Set`/
    /// `Map` it is `0` (a required-non-empty collection can't be inferred from a
    /// Rust `Vec`/`HashSet`/`HashMap` type).
    pub min_items: i64,
    /// Maximum number of instances, or `0` for unbounded. A
    /// [`NestingMode::Single`] block is capped at `1`.
    pub max_items: i64,
}
