//! The provider definition and its builder.
//!
//! Authors describe their provider declaratively — registering a config type,
//! resources (each with a handler), and data sources — and the builder reflects
//! the schema up front while keeping the resource handlers for dispatch.
//!
//! ## Provider configuration
//!
//! A provider can carry configuration (credentials, region, …). The author
//! registers the config type with [`ProviderBuilder::provider_config`] and a
//! [`ProviderBuilder::configure`] closure that turns the decoded config into
//! shared state — typically an API client. That shared state (the *meta*) is an
//! `Arc<M>` handed to every resource registered with
//! [`ProviderBuilder::resource_with`], so handlers keep their plain typed CRUD
//! signatures and reach the configured client through `self`.
//!
//! The meta is built lazily, once, when Terraform calls `ConfigureProvider`.
//! Resources that need no configuration are still registered eagerly with
//! [`ProviderBuilder::resource`].

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use facet::Facet;
use terraform_ir::{
    ActionSchema, Block, DataSourceSchema, EphemeralSchema, FunctionSignature, ListResourceSchema,
    ProviderSchema, ResourceSchema, StateStoreSchema,
};
use terraform_reflect::{
    data_source_list_name, data_source_name, ephemeral_name, reflect_action, reflect_config_block,
    reflect_data_source, reflect_data_source_list, reflect_ephemeral, reflect_function,
    reflect_list_resource, reflect_resource, reflect_state_store, reflect_variadic_function,
    resource_name, ReflectError,
};
use terraform_value::{Type, Value};
use tokio::sync::OnceCell;

use async_trait::async_trait;

use crate::action::{validate_action, Action, ActionAdapter, DynAction};
use crate::data_source::{
    validate_data_source, validate_data_source_list, DataSource, DataSourceAdapter, DataSourceList,
    DataSourceListAdapter, DynDataSource,
};
use crate::draft::Draft;
use crate::ephemeral::{validate_ephemeral, DynEphemeral, Ephemeral, EphemeralAdapter};
use crate::function::{
    DynFunction, Function, FunctionAdapter, VariadicFunction, VariadicFunctionAdapter,
};
use crate::list::{validate_list_resource, DynListResource, ListResource, ListResourceAdapter};
use crate::resource::{
    decode, validate_resource, Diag, Diagnostics, DynResource, Resource, ResourceAdapter,
};
use crate::state_store::{validate_state_store, DynStateStore, StateStore, StateStoreAdapter};

/// An erased provider-configure callback, the dynamic-seam counterpart to
/// [`ProviderBuilder::configure`]. It runs side effects from the decoded provider
/// config (e.g. a non-Rust frontend setting up its own client/state); unlike the
/// typed `configure`, it produces no Rust meta. Paired with
/// [`ProviderBuilder::dyn_provider_config`].
#[async_trait]
pub trait DynConfigure: Send + Sync {
    async fn configure(&self, config: Value) -> Result<(), Diagnostics>;
}

/// An erased provider-config validation callback, the dynamic-seam counterpart to
/// [`ProviderBuilder::validate_config`]. It runs in `ValidateProviderConfig`
/// (before `ConfigureProvider`) and returns diagnostics for a bad provider block.
/// Paired with [`ProviderBuilder::dyn_validate_config`].
#[async_trait]
pub trait DynValidateConfig: Send + Sync {
    async fn validate(&self, config: Value) -> Diagnostics;
}

/// Bridges a typed `Fn(Draft<C>) -> Future<Output = Diagnostics>` closure to the erased
/// [`DynValidateConfig`], wrapping the dynamic [`Value`] first.
struct TypedValidateConfig<C, F> {
    f: F,
    _marker: PhantomData<fn(C)>,
}

#[async_trait]
impl<C, F, Fut> DynValidateConfig for TypedValidateConfig<C, F>
where
    C: Facet<'static> + Send,
    F: Fn(Draft<C>) -> Fut + Send + Sync,
    Fut: Future<Output = Diagnostics> + Send,
{
    async fn validate(&self, config: Value) -> Diagnostics {
        match Draft::new("decode provider config for validation", config) {
            Ok(cfg) => (self.f)(cfg).await,
            Err(diags) => diags,
        }
    }
}

/// An error returned by a provider [`ProviderBuilder::configure`] closure,
/// surfaced to Terraform as a configuration diagnostic (e.g. bad credentials or
/// an unreachable endpoint).
#[derive(Debug, Clone)]
pub struct ConfigureError {
    /// Short, one-line summary.
    pub summary: String,
    /// Optional longer explanation.
    pub detail: String,
}

impl ConfigureError {
    /// Create an error with a summary.
    pub fn new(summary: impl Into<String>) -> Self {
        ConfigureError {
            summary: summary.into(),
            detail: String::new(),
        }
    }

    /// Attach a longer detail message.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
}

impl From<&str> for ConfigureError {
    fn from(s: &str) -> Self {
        ConfigureError::new(s)
    }
}

impl From<String> for ConfigureError {
    fn from(s: String) -> Self {
        ConfigureError::new(s)
    }
}

impl From<ConfigureError> for Diag {
    fn from(e: ConfigureError) -> Self {
        Diag::error(e.summary, e.detail)
    }
}

/// Conversion from a [`ProviderBuilder::configure`] closure's output into the
/// shared meta (or a diagnostic). Implemented for both the infallible `Arc<M>`
/// (always succeeds) and the fallible `Result<Arc<M>, E>` for any `E: Into<Diag>`
/// (e.g. [`ConfigureError`]), so an author can write either
/// `async { Arc::new(client) }` or `async { Ok(Arc::new(connect().await?)) }`.
pub trait IntoConfigured<M> {
    /// Resolve to the shared meta, mapping any error into diagnostics.
    fn into_configured(self) -> Result<Arc<M>, Diagnostics>;
}

impl<M> IntoConfigured<M> for Arc<M> {
    fn into_configured(self) -> Result<Arc<M>, Diagnostics> {
        Ok(self)
    }
}

impl<M, E: Into<Diag>> IntoConfigured<M> for Result<Arc<M>, E> {
    fn into_configured(self) -> Result<Arc<M>, Diagnostics> {
        self.map_err(|e| vec![e.into()])
    }
}

/// A `Send` boxed future, the erased form of a handler/closure's async result.
pub(crate) type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The set of resource handlers keyed by type name.
type ResourceMap = HashMap<String, Arc<dyn DynResource>>;

/// The set of data source handlers keyed by type name.
type DataSourceMap = HashMap<String, Arc<dyn DynDataSource>>;

/// The set of ephemeral resource handlers keyed by type name.
type EphemeralMap = HashMap<String, Arc<dyn DynEphemeral>>;

/// The set of list resource handlers keyed by type name.
type ListResourceMap = HashMap<String, Arc<dyn DynListResource>>;

/// The set of state store handlers keyed by type name.
type StateStoreMap = HashMap<String, Arc<dyn DynStateStore>>;

/// The set of action handlers keyed by type name.
type ActionMap = HashMap<String, Arc<dyn DynAction>>;

/// The set of function handlers keyed by name. Functions are pure (no provider
/// meta), so they are always eager.
type FunctionMap = HashMap<String, Arc<dyn DynFunction>>;

/// What a [`ValidateFn`] validates. Resources and data sources are separate
/// namespaces, so a type name alone is ambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Resource,
    DataSource,
    Ephemeral,
    ListResource,
    StateStore,
    Action,
}

/// A typed handler's validation, known from registration on, unlike a meta-backed
/// handler itself, which only exists after `ConfigureProvider`.
pub(crate) type ValidateFn = fn(Value) -> BoxFuture<Diagnostics>;

type Validators = HashMap<(Kind, String), ValidateFn>;

/// The meta-backed handlers built once `ConfigureProvider` runs.
#[derive(Default)]
struct Configured {
    resources: ResourceMap,
    data_sources: DataSourceMap,
    ephemerals: EphemeralMap,
    list_resources: ListResourceMap,
    state_stores: StateStoreMap,
    actions: ActionMap,
}

/// Builds the shared meta `Arc<M>` from the decoded provider config value.
type MetaFn<M> = Arc<dyn Fn(Value) -> BoxFuture<Result<Arc<M>, Diagnostics>> + Send + Sync>;

/// Builds one resource handler from the shared meta. Stored per registered
/// `resource_with` until the meta exists at configure time.
type ResourceFactory<M> = Box<dyn Fn(Arc<M>) -> Arc<dyn DynResource> + Send + Sync>;

/// Builds one data source handler from the shared meta. Stored per registered
/// `data_source_with` until the meta exists at configure time.
type DataSourceFactory<M> = Box<dyn Fn(Arc<M>) -> Arc<dyn DynDataSource> + Send + Sync>;

/// Builds one ephemeral resource handler from the shared meta. Stored per
/// registered `ephemeral_with` until the meta exists at configure time.
type EphemeralFactory<M> = Box<dyn Fn(Arc<M>) -> Arc<dyn DynEphemeral> + Send + Sync>;

/// Builds one list resource handler from the shared meta. Stored per registered
/// `list_resource_with` until the meta exists at configure time.
type ListResourceFactory<M> = Box<dyn Fn(Arc<M>) -> Arc<dyn DynListResource> + Send + Sync>;

/// Builds one state store handler from the shared meta. Stored per registered
/// `state_store_with` until the meta exists at configure time.
type StateStoreFactory<M> = Box<dyn Fn(Arc<M>) -> Arc<dyn DynStateStore> + Send + Sync>;

/// Builds one action handler from the shared meta. Stored per registered
/// `action_with` until the meta exists at configure time.
type ActionFactory<M> = Box<dyn Fn(Arc<M>) -> Arc<dyn DynAction> + Send + Sync>;

/// The fully-erased configure step: decode-and-build the meta, then construct
/// every meta-backed handler. `M` has been erased away by this point.
type ConfigureFn = dyn Fn(Value) -> BoxFuture<Result<Configured, Diagnostics>> + Send + Sync;

/// Error returned when a provider definition fails to build.
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    /// A registered type could not be reflected into the IR.
    #[error("failed to reflect `{name}`: {source}")]
    Reflect {
        /// The Terraform type name (or `"provider"` for the config block).
        name: String,
        /// The underlying reflection error.
        #[source]
        source: ReflectError,
    },

    /// A resource was registered with [`ProviderBuilder::resource_with`] but the
    /// builder has no [`ProviderBuilder::configure`] step to produce the meta it
    /// depends on.
    #[error("a resource needs provider meta but no `configure` step was registered")]
    MissingConfigure,
}

/// A fully-described provider, ready to be served.
#[derive(Clone)]
pub struct Provider {
    schema: Arc<ProviderSchema>,
    /// Resource handlers that need no provider meta; available immediately.
    eager: Arc<ResourceMap>,
    /// Data source handlers that need no provider meta; available immediately.
    eager_data: Arc<DataSourceMap>,
    /// Ephemeral resource handlers that need no provider meta; available now.
    eager_ephemeral: Arc<EphemeralMap>,
    /// List resource handlers that need no provider meta; available now.
    eager_list: Arc<ListResourceMap>,
    /// State store handlers that need no provider meta; available now.
    eager_state_store: Arc<StateStoreMap>,
    /// Action handlers that need no provider meta; available now.
    eager_action: Arc<ActionMap>,
    /// Function handlers (pure; always available, even before configure).
    functions: Arc<FunctionMap>,
    /// Validation of every typed handler, by kind and type name.
    validators: Arc<Validators>,
    /// Builds the meta and the meta-backed handlers from decoded config. `None`
    /// when the provider has no `configure` step.
    configure: Option<Arc<ConfigureFn>>,
    /// The meta-backed handlers, populated once `ConfigureProvider` runs.
    configured: Arc<OnceCell<Configured>>,
    /// A dynamic-seam configure callback (e.g. the Node binding), run on
    /// `ConfigureProvider`. Independent of the typed `configure` above.
    dyn_configure: Option<Arc<dyn DynConfigure>>,
    /// A provider-config validation callback, run on `ValidateProviderConfig`
    /// (before configure). `None` validates clean.
    validate_config: Option<Arc<dyn DynValidateConfig>>,
}

impl Provider {
    /// Start building a provider.
    pub fn builder() -> ProviderBuilder {
        ProviderBuilder::default()
    }

    /// The reflected provider IR.
    pub fn schema(&self) -> &ProviderSchema {
        &self.schema
    }

    /// The validation of a typed handler. `None` for a dynamic-seam one, which
    /// validates through its handler.
    pub(crate) fn validator(&self, kind: Kind, name: &str) -> Option<ValidateFn> {
        self.validators.get(&(kind, name.to_string())).copied()
    }

    /// The handler for resource type `name`, if registered. Configured
    /// (meta-backed) handlers take precedence over eager ones.
    pub(crate) fn resource_handler(&self, name: &str) -> Option<Arc<dyn DynResource>> {
        if let Some(configured) = self.configured.get() {
            if let Some(handler) = configured.resources.get(name) {
                return Some(Arc::clone(handler));
            }
        }
        self.eager.get(name).map(Arc::clone)
    }

    /// The handler for data source type `name`, if registered. Configured
    /// (meta-backed) handlers take precedence over eager ones.
    pub(crate) fn data_source_handler(&self, name: &str) -> Option<Arc<dyn DynDataSource>> {
        if let Some(configured) = self.configured.get() {
            if let Some(handler) = configured.data_sources.get(name) {
                return Some(Arc::clone(handler));
            }
        }
        self.eager_data.get(name).map(Arc::clone)
    }

    /// The handler for ephemeral resource type `name`, if registered. Configured
    /// (meta-backed) handlers take precedence over eager ones.
    pub(crate) fn ephemeral_handler(&self, name: &str) -> Option<Arc<dyn DynEphemeral>> {
        if let Some(configured) = self.configured.get() {
            if let Some(handler) = configured.ephemerals.get(name) {
                return Some(Arc::clone(handler));
            }
        }
        self.eager_ephemeral.get(name).map(Arc::clone)
    }

    /// The handler for list resource type `name`, if registered. Configured
    /// (meta-backed) handlers take precedence over eager ones.
    pub(crate) fn list_resource_handler(&self, name: &str) -> Option<Arc<dyn DynListResource>> {
        if let Some(configured) = self.configured.get() {
            if let Some(handler) = configured.list_resources.get(name) {
                return Some(Arc::clone(handler));
            }
        }
        self.eager_list.get(name).map(Arc::clone)
    }

    /// The reflected schema of list resource type `name` (its config block,
    /// identity, and object type), if registered.
    pub(crate) fn list_resource_schema(&self, name: &str) -> Option<&ListResourceSchema> {
        self.schema.list_resources.iter().find(|l| l.name == name)
    }

    /// The handler for state store type `name`, if registered. Configured
    /// (meta-backed) handlers take precedence over eager ones.
    pub(crate) fn state_store_handler(&self, name: &str) -> Option<Arc<dyn DynStateStore>> {
        if let Some(configured) = self.configured.get() {
            if let Some(handler) = configured.state_stores.get(name) {
                return Some(Arc::clone(handler));
            }
        }
        self.eager_state_store.get(name).map(Arc::clone)
    }

    /// The schema block of state store `name`.
    pub(crate) fn state_store_block(&self, name: &str) -> Option<&Block> {
        self.schema
            .state_stores
            .iter()
            .find(|x| x.name == name)
            .map(|x| &x.block)
    }

    /// The handler for action type `name`, if registered. Configured (meta-backed)
    /// handlers take precedence over eager ones.
    pub(crate) fn action_handler(&self, name: &str) -> Option<Arc<dyn DynAction>> {
        if let Some(configured) = self.configured.get() {
            if let Some(handler) = configured.actions.get(name) {
                return Some(Arc::clone(handler));
            }
        }
        self.eager_action.get(name).map(Arc::clone)
    }

    /// The schema block of action `name`.
    pub(crate) fn action_block(&self, name: &str) -> Option<&Block> {
        self.schema
            .actions
            .iter()
            .find(|x| x.name == name)
            .map(|x| &x.block)
    }

    /// The handler for function `name`, if registered.
    pub(crate) fn function_handler(&self, name: &str) -> Option<Arc<dyn DynFunction>> {
        self.functions.get(name).map(Arc::clone)
    }

    /// The schema block of resource `name`.
    pub(crate) fn resource_block(&self, name: &str) -> Option<&Block> {
        self.schema
            .resources
            .iter()
            .find(|r| r.name == name)
            .map(|r| &r.block)
    }

    /// The current state-schema version of resource `name`.
    pub(crate) fn resource_version(&self, name: &str) -> Option<i64> {
        self.schema
            .resources
            .iter()
            .find(|r| r.name == name)
            .map(|r| r.version)
    }

    /// The identity schema of resource `name`, if it declares one.
    pub(crate) fn resource_identity(&self, name: &str) -> Option<&terraform_ir::IdentitySchema> {
        self.schema
            .resources
            .iter()
            .find(|r| r.name == name)
            .and_then(|r| r.identity.as_ref())
    }

    /// The schema block of data source `name`.
    pub(crate) fn data_source_block(&self, name: &str) -> Option<&Block> {
        self.schema
            .data_sources
            .iter()
            .find(|x| x.name == name)
            .map(|x| &x.block)
    }

    /// The schema block of ephemeral resource `name`.
    pub(crate) fn ephemeral_block(&self, name: &str) -> Option<&Block> {
        self.schema
            .ephemeral_resources
            .iter()
            .find(|x| x.name == name)
            .map(|x| &x.block)
    }

    /// The provider config block; empty when the provider declares none.
    pub(crate) fn provider_block(&self) -> &Block {
        const EMPTY: &Block = &Block {
            attributes: Vec::new(),
            nested_blocks: Vec::new(),
        };
        self.schema.provider.as_ref().unwrap_or(EMPTY)
    }

    /// Validate the decoded provider `config`, returning any diagnostics. Runs in
    /// `ValidateProviderConfig`, before configure. No-op (clean) when the provider
    /// registered no validation callback.
    pub(crate) async fn validate_config(&self, config: Value) -> Diagnostics {
        match &self.validate_config {
            Some(handler) => handler.validate(config).await,
            None => Vec::new(),
        }
    }

    /// Run the provider's configure step with the decoded `config`, building the
    /// shared meta and meta-backed handlers exactly once. A no-op (and `Ok`) for
    /// providers without a `configure` step.
    pub(crate) async fn configure(&self, config: Value) -> Result<(), Diagnostics> {
        // Dynamic-seam callback first (it sets up the frontend's own state that
        // the eager handlers read), then the typed meta build, if any.
        if let Some(dyn_configure) = &self.dyn_configure {
            dyn_configure.configure(config.clone()).await?;
        }
        if let Some(configure) = self.configure.clone() {
            self.configured
                .get_or_try_init(|| configure(config))
                .await?;
        }
        Ok(())
    }
}

/// Incremental builder for a [`Provider`], parameterized by the provider's
/// shared meta type `M` (`()` until [`ProviderBuilder::configure`] is called).
pub struct ProviderBuilder<M = ()> {
    provider: Option<Block>,
    schema: ProviderSchema,
    resources: ResourceMap,
    data_sources: DataSourceMap,
    ephemerals: EphemeralMap,
    list_resources: ListResourceMap,
    state_stores: StateStoreMap,
    actions: ActionMap,
    functions: FunctionMap,
    validators: Validators,
    factories: Vec<(String, ResourceFactory<M>)>,
    data_factories: Vec<(String, DataSourceFactory<M>)>,
    ephemeral_factories: Vec<(String, EphemeralFactory<M>)>,
    list_factories: Vec<(String, ListResourceFactory<M>)>,
    state_store_factories: Vec<(String, StateStoreFactory<M>)>,
    action_factories: Vec<(String, ActionFactory<M>)>,
    configure: Option<MetaFn<M>>,
    dyn_configure: Option<Arc<dyn DynConfigure>>,
    validate_config: Option<Arc<dyn DynValidateConfig>>,
    error: Option<BuildError>,
}

impl<M> Default for ProviderBuilder<M> {
    fn default() -> Self {
        ProviderBuilder {
            provider: None,
            schema: ProviderSchema::default(),
            resources: HashMap::new(),
            data_sources: HashMap::new(),
            ephemerals: HashMap::new(),
            list_resources: HashMap::new(),
            state_stores: HashMap::new(),
            actions: HashMap::new(),
            functions: HashMap::new(),
            validators: HashMap::new(),
            factories: Vec::new(),
            data_factories: Vec::new(),
            ephemeral_factories: Vec::new(),
            list_factories: Vec::new(),
            state_store_factories: Vec::new(),
            action_factories: Vec::new(),
            configure: None,
            dyn_configure: None,
            validate_config: None,
            error: None,
        }
    }
}

impl<M: Send + Sync + 'static> ProviderBuilder<M> {
    /// Set the provider-level configuration block type.
    pub fn provider_config<T: Facet<'static>>(mut self) -> Self {
        match reflect_config_block::<T>() {
            Ok(block) => self.provider = Some(block),
            Err(source) => self.record("provider", source),
        }
        self
    }

    /// Register a managed resource type under `name` with its `handler`. Use this
    /// for resources that need no provider configuration; for resources that need
    /// the configured meta, use [`ProviderBuilder::resource_with`].
    ///
    /// The type name comes from the model: an explicit
    /// `#[facet(terraform::resource("name"))]`, or `snake_case` of the struct
    /// identifier when none is given.
    pub fn resource<R: Resource>(mut self, handler: R) -> Self {
        let name = resource_name::<R::Model>();
        match reflect_resource::<R::Model>(name.clone()) {
            Ok(mut resource) => {
                resource.version = R::SCHEMA_VERSION;
                self.schema.resources.push(resource);
                self.validator(Kind::Resource, &name, validate_resource::<R>);
                self.resources
                    .insert(name, ResourceAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a managed resource whose handler is built from the configured
    /// provider meta. `factory` receives the shared `Arc<M>` produced by
    /// [`ProviderBuilder::configure`] and returns the resource handler.
    ///
    /// The type name comes from the model (see [`ProviderBuilder::resource`]).
    /// Requires a [`ProviderBuilder::configure`] step (which fixes `M`); building
    /// without one is a [`BuildError::MissingConfigure`].
    pub fn resource_with<R, F>(mut self, factory: F) -> Self
    where
        R: Resource,
        F: Fn(Arc<M>) -> R + Send + Sync + 'static,
    {
        let name = resource_name::<R::Model>();
        match reflect_resource::<R::Model>(name.clone()) {
            Ok(mut resource) => {
                resource.version = R::SCHEMA_VERSION;
                self.schema.resources.push(resource);
                self.validator(Kind::Resource, &name, validate_resource::<R>);
                let make: ResourceFactory<M> =
                    Box::new(move |meta: Arc<M>| ResourceAdapter::erased(factory(meta)));
                self.factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a read-only (singular) data source with its `handler`.
    /// Use this for data sources that need no provider configuration; for ones
    /// that need the configured meta, use [`ProviderBuilder::data_source_with`].
    ///
    /// The type name comes from the model: an explicit
    /// `#[facet(terraform::data_source("name"))]`, or `snake_case` of the struct
    /// identifier when none is given.
    pub fn data_source<D: DataSource>(mut self, handler: D) -> Self {
        let name = data_source_name::<D::Model>();
        match reflect_data_source::<D::Query, D::Model>(name.clone()) {
            Ok(data_source) => {
                self.schema.data_sources.push(data_source);
                self.validator(Kind::DataSource, &name, validate_data_source::<D>);
                self.data_sources
                    .insert(name, DataSourceAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a data source whose handler is built from the configured
    /// provider meta. `factory` receives the shared `Arc<M>` produced by
    /// [`ProviderBuilder::configure`] and returns the data source handler.
    ///
    /// The type name comes from the model (see [`ProviderBuilder::data_source`]).
    /// Requires a [`ProviderBuilder::configure`] step (which fixes `M`); building
    /// without one is a [`BuildError::MissingConfigure`].
    pub fn data_source_with<D, F>(mut self, factory: F) -> Self
    where
        D: DataSource,
        F: Fn(Arc<M>) -> D + Send + Sync + 'static,
    {
        let name = data_source_name::<D::Model>();
        match reflect_data_source::<D::Query, D::Model>(name.clone()) {
            Ok(data_source) => {
                self.schema.data_sources.push(data_source);
                self.validator(Kind::DataSource, &name, validate_data_source::<D>);
                let make: DataSourceFactory<M> =
                    Box::new(move |meta: Arc<M>| DataSourceAdapter::erased(factory(meta)));
                self.data_factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a **plural** data source with its `handler`: a lookup by
    /// its `Query` that resolves to a `results` list. Use this for
    /// data sources that need no provider configuration; for ones that need the
    /// configured meta, use [`ProviderBuilder::data_source_list_with`].
    ///
    /// The type name is the singular data-source name with an `s` appended
    /// (`aws_s3_bucket` → `aws_s3_buckets`), so one model can back both a singular
    /// and a plural data source.
    pub fn data_source_list<D: DataSourceList>(mut self, handler: D) -> Self {
        let name = data_source_list_name::<D::Model>();
        match reflect_data_source_list::<D::Query, D::Model>(name.clone()) {
            Ok(schema) => {
                self.schema.data_sources.push(schema);
                self.validator(Kind::DataSource, &name, validate_data_source_list::<D>);
                self.data_sources
                    .insert(name, DataSourceListAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a **plural** data source whose handler is built from the
    /// configured provider meta. `factory` receives the shared `Arc<M>` produced
    /// by [`ProviderBuilder::configure`] and returns the data source handler.
    ///
    /// The type name is the singular name plus `s` (see
    /// [`ProviderBuilder::data_source_list`]). Requires a
    /// [`ProviderBuilder::configure`] step (which fixes `M`); building without one
    /// is a [`BuildError::MissingConfigure`].
    pub fn data_source_list_with<D, F>(mut self, factory: F) -> Self
    where
        D: DataSourceList,
        F: Fn(Arc<M>) -> D + Send + Sync + 'static,
    {
        let name = data_source_list_name::<D::Model>();
        match reflect_data_source_list::<D::Query, D::Model>(name.clone()) {
            Ok(schema) => {
                self.schema.data_sources.push(schema);
                self.validator(Kind::DataSource, &name, validate_data_source_list::<D>);
                let make: DataSourceFactory<M> =
                    Box::new(move |meta: Arc<M>| DataSourceListAdapter::erased(factory(meta)));
                self.data_factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register an ephemeral resource type with its `handler`. Use this for
    /// ephemeral resources that need no provider configuration; for ones that need
    /// the configured meta, use [`ProviderBuilder::ephemeral_with`].
    ///
    /// The type name comes from the model: an explicit
    /// `#[facet(terraform::ephemeral("name"))]`, or `snake_case` of the struct
    /// identifier when none is given. To expose an existing managed [`Resource`]
    /// as an ephemeral resource, wrap it in
    /// [`EphemeralFromResource`](crate::EphemeralFromResource) (which is itself an
    /// [`Ephemeral`]) and pass it here.
    pub fn ephemeral<E: Ephemeral>(mut self, handler: E) -> Self {
        let name = ephemeral_name::<E::Model>();
        match reflect_ephemeral::<E::Model>(name.clone()) {
            Ok(ephemeral) => {
                self.schema.ephemeral_resources.push(ephemeral);
                self.validator(Kind::Ephemeral, &name, validate_ephemeral::<E>);
                self.ephemerals
                    .insert(name, EphemeralAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register an ephemeral resource whose handler is built from the configured
    /// provider meta. `factory` receives the shared `Arc<M>` produced by
    /// [`ProviderBuilder::configure`] and returns the ephemeral handler.
    ///
    /// The type name comes from the model (see [`ProviderBuilder::ephemeral`]).
    /// Requires a [`ProviderBuilder::configure`] step (which fixes `M`); building
    /// without one is a [`BuildError::MissingConfigure`].
    pub fn ephemeral_with<E, F>(mut self, factory: F) -> Self
    where
        E: Ephemeral,
        F: Fn(Arc<M>) -> E + Send + Sync + 'static,
    {
        let name = ephemeral_name::<E::Model>();
        match reflect_ephemeral::<E::Model>(name.clone()) {
            Ok(ephemeral) => {
                self.schema.ephemeral_resources.push(ephemeral);
                self.validator(Kind::Ephemeral, &name, validate_ephemeral::<E>);
                let make: EphemeralFactory<M> =
                    Box::new(move |meta: Arc<M>| EphemeralAdapter::erased(factory(meta)));
                self.ephemeral_factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a list resource type with its `handler`. Use this for list
    /// resources that need no provider configuration; for ones that need the
    /// configured meta, use [`ProviderBuilder::list_resource_with`].
    ///
    /// The type name comes from the handler's `Model` (the managed resource's
    /// model — an explicit `#[facet(terraform::resource("name"))]`, or `snake_case`
    /// of the struct identifier), so the list resource and the managed resource it
    /// enumerates share a name by construction. The `Model` must declare an
    /// identity (`#[facet(terraform::identity)]`); building without one is a
    /// [`BuildError::Reflect`].
    pub fn list_resource<L: ListResource>(mut self, handler: L) -> Self {
        let name = resource_name::<L::Model>();
        match reflect_list_resource::<L::Model, L::Config>(name.clone()) {
            Ok(list) => {
                self.schema.list_resources.push(list);
                self.validator(Kind::ListResource, &name, validate_list_resource::<L>);
                self.list_resources
                    .insert(name, ListResourceAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a list resource whose handler is built from the configured provider
    /// meta. `factory` receives the shared `Arc<M>` produced by
    /// [`ProviderBuilder::configure`] and returns the list handler.
    ///
    /// The type name comes from the `Model` (see [`ProviderBuilder::list_resource`]).
    /// Requires a [`ProviderBuilder::configure`] step (which fixes `M`); building
    /// without one is a [`BuildError::MissingConfigure`].
    pub fn list_resource_with<L, F>(mut self, factory: F) -> Self
    where
        L: ListResource,
        F: Fn(Arc<M>) -> L + Send + Sync + 'static,
    {
        let name = resource_name::<L::Model>();
        match reflect_list_resource::<L::Model, L::Config>(name.clone()) {
            Ok(list) => {
                self.schema.list_resources.push(list);
                self.validator(Kind::ListResource, &name, validate_list_resource::<L>);
                let make: ListResourceFactory<M> =
                    Box::new(move |meta: Arc<M>| ListResourceAdapter::erased(factory(meta)));
                self.list_factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a state store (a provider-defined Terraform backend) under `name`
    /// with its `handler`. Use this for state stores that need no provider
    /// configuration; for ones that need the configured meta, use
    /// [`ProviderBuilder::state_store_with`].
    ///
    /// The type name is supplied explicitly (like a function), since a state
    /// store's name is the backend name, not tied to a model identity. The config
    /// schema is reflected from the handler's `Config` type.
    pub fn state_store<S: StateStore>(mut self, name: impl Into<String>, handler: S) -> Self {
        let name = name.into();
        match reflect_state_store::<S::Config>(name.clone()) {
            Ok(store) => {
                self.schema.state_stores.push(store);
                self.validator(Kind::StateStore, &name, validate_state_store::<S>);
                self.state_stores
                    .insert(name, StateStoreAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a state store whose handler is built from the configured provider
    /// meta. `factory` receives the shared `Arc<M>` produced by
    /// [`ProviderBuilder::configure`] and returns the state store handler.
    ///
    /// Requires a [`ProviderBuilder::configure`] step (which fixes `M`); building
    /// without one is a [`BuildError::MissingConfigure`].
    pub fn state_store_with<S, F>(mut self, name: impl Into<String>, factory: F) -> Self
    where
        S: StateStore,
        F: Fn(Arc<M>) -> S + Send + Sync + 'static,
    {
        let name = name.into();
        match reflect_state_store::<S::Config>(name.clone()) {
            Ok(store) => {
                self.schema.state_stores.push(store);
                self.validator(Kind::StateStore, &name, validate_state_store::<S>);
                let make: StateStoreFactory<M> =
                    Box::new(move |meta: Arc<M>| StateStoreAdapter::erased(factory(meta)));
                self.state_store_factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a provider-defined action under `name` with its `handler`. Use
    /// this for actions that need no provider configuration; for ones that need
    /// the configured meta, use [`ProviderBuilder::action_with`].
    ///
    /// The type name is supplied explicitly (like a function / state store), since
    /// an action's name is not tied to a model identity. The config schema is
    /// reflected from the handler's `Config` type.
    pub fn action<A: Action>(mut self, name: impl Into<String>, handler: A) -> Self {
        let name = name.into();
        match reflect_action::<A::Config>(name.clone()) {
            Ok(action) => {
                self.schema.actions.push(action);
                self.validator(Kind::Action, &name, validate_action::<A>);
                self.actions.insert(name, ActionAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register an action whose handler is built from the configured provider
    /// meta. `factory` receives the shared `Arc<M>` produced by
    /// [`ProviderBuilder::configure`] and returns the action handler.
    ///
    /// Requires a [`ProviderBuilder::configure`] step (which fixes `M`); building
    /// without one is a [`BuildError::MissingConfigure`].
    pub fn action_with<A, F>(mut self, name: impl Into<String>, factory: F) -> Self
    where
        A: Action,
        F: Fn(Arc<M>) -> A + Send + Sync + 'static,
    {
        let name = name.into();
        match reflect_action::<A::Config>(name.clone()) {
            Ok(action) => {
                self.schema.actions.push(action);
                self.validator(Kind::Action, &name, validate_action::<A>);
                let make: ActionFactory<M> =
                    Box::new(move |meta: Arc<M>| ActionAdapter::erased(factory(meta)));
                self.action_factories.push((name, make));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    // --- Dynamic seam ------------------------------------------------------
    //
    // The methods above are the facet *frontend*: a Rust `Model` is reflected
    // into the IR and bridged to the dynamic `Value` by an adapter. The two
    // below skip reflection entirely — the caller supplies a hand-built schema
    // [`Block`] and an already-erased handler that operates on `Value`. This is
    // the seam non-Rust frontends use (e.g. the Node binding builds the IR from
    // a JS schema description and implements [`DynResource`] by calling into JS).

    /// Set the provider-level configuration block from a hand-built schema,
    /// bypassing facet reflection. Pair with [`ProviderBuilder::dyn_configure`]
    /// to receive the decoded config on `ConfigureProvider`.
    pub fn dyn_provider_config(mut self, block: Block) -> Self {
        self.provider = Some(block);
        self
    }

    /// Register a dynamic-seam configure callback, run with the decoded provider
    /// config on `ConfigureProvider`. The dynamic counterpart to
    /// [`ProviderBuilder::configure`] — it produces no Rust meta (a non-Rust
    /// frontend manages its own state).
    pub fn dyn_configure(mut self, handler: Arc<dyn DynConfigure>) -> Self {
        self.dyn_configure = Some(handler);
        self
    }

    /// Register a provider-config validation callback: a closure over a
    /// [`Draft`] of the provider block returning diagnostics (errors and/or warnings,
    /// optionally pointed at an attribute via [`Diag::at`]). Runs in
    /// `ValidateProviderConfig`, before configure — so it sees the raw config and
    /// must not assume any configured state. Mirrors [`Resource::validate`] for
    /// the provider block. Pair with [`ProviderBuilder::provider_config`] to
    /// publish `C`'s schema.
    ///
    /// [`Resource::validate`]: crate::Resource::validate
    pub fn validate_config<C, F, Fut>(mut self, f: F) -> Self
    where
        C: Facet<'static> + Send,
        F: Fn(Draft<C>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Diagnostics> + Send + 'static,
    {
        self.validate_config = Some(Arc::new(TypedValidateConfig {
            f,
            _marker: PhantomData,
        }));
        self
    }

    /// Register a dynamic-seam provider-config validation callback, run with the
    /// decoded config in `ValidateProviderConfig`. The dynamic counterpart to
    /// [`ProviderBuilder::validate_config`] (e.g. the Node binding validating its
    /// own schema).
    pub fn dyn_validate_config(mut self, handler: Arc<dyn DynValidateConfig>) -> Self {
        self.validate_config = Some(handler);
        self
    }

    /// Register a managed resource from a hand-built schema `block` and an
    /// erased [`DynResource`] handler, bypassing facet reflection. The resource
    /// carries no identity; use [`ProviderBuilder::dyn_resource_with_identity`] to
    /// declare one.
    pub fn dyn_resource(
        self,
        name: impl Into<String>,
        version: i64,
        block: Block,
        handler: Arc<dyn DynResource>,
    ) -> Self {
        self.dyn_resource_with_identity(name, version, block, None, handler)
    }

    /// Register a managed resource from a hand-built schema `block`, an optional
    /// [`IdentitySchema`](terraform_ir::IdentitySchema), and an erased
    /// [`DynResource`] handler — the dynamic-seam counterpart of the reflection
    /// path's `#[facet(terraform::identity)]` projection (used by non-Rust
    /// frontends such as the Node binding to declare a resource identity). The
    /// runtime projects identity data straight off the returned `Value` via the
    /// identity attribute names, so no extra handler method is needed.
    pub fn dyn_resource_with_identity(
        mut self,
        name: impl Into<String>,
        version: i64,
        block: Block,
        identity: Option<terraform_ir::IdentitySchema>,
        handler: Arc<dyn DynResource>,
    ) -> Self {
        let name = name.into();
        self.schema.resources.push(ResourceSchema {
            name: name.clone(),
            version,
            block,
            identity,
        });
        self.resources.insert(name, handler);
        self
    }

    /// Register a data source from a hand-built schema `block` and an erased
    /// [`DynDataSource`] handler, bypassing facet reflection. The `block` and
    /// handler together decide the shape (a singular object, or a plural
    /// `results` list); the runtime does not distinguish them here.
    pub fn dyn_data_source(
        mut self,
        name: impl Into<String>,
        block: Block,
        handler: Arc<dyn DynDataSource>,
    ) -> Self {
        let name = name.into();
        self.schema.data_sources.push(DataSourceSchema {
            name: name.clone(),
            block,
        });
        self.data_sources.insert(name, handler);
        self
    }

    /// Register an ephemeral resource from a hand-built schema `block` and an
    /// erased [`DynEphemeral`] handler, bypassing facet reflection (the dynamic
    /// seam used by non-Rust frontends such as the Node binding).
    pub fn dyn_ephemeral(
        mut self,
        name: impl Into<String>,
        block: Block,
        handler: Arc<dyn DynEphemeral>,
    ) -> Self {
        let name = name.into();
        self.schema.ephemeral_resources.push(EphemeralSchema {
            name: name.clone(),
            block,
        });
        self.ephemerals.insert(name, handler);
        self
    }

    /// Register a list resource from a hand-built schema, bypassing facet
    /// reflection (the dynamic seam for non-Rust frontends). The `config` block is
    /// the published list schema; `identity` and `object_type` describe how each
    /// result is projected (they must match the managed resource of the same name).
    pub fn dyn_list_resource(
        mut self,
        name: impl Into<String>,
        config: Block,
        identity: terraform_ir::IdentitySchema,
        object_type: Type,
        handler: Arc<dyn DynListResource>,
    ) -> Self {
        let name = name.into();
        self.schema.list_resources.push(ListResourceSchema {
            name: name.clone(),
            config,
            identity,
            object_type,
        });
        self.list_resources.insert(name, handler);
        self
    }

    /// Register a state store from a hand-built config `block` and an erased
    /// [`DynStateStore`] handler, bypassing facet reflection (the dynamic seam for
    /// non-Rust frontends).
    pub fn dyn_state_store(
        mut self,
        name: impl Into<String>,
        block: Block,
        handler: Arc<dyn DynStateStore>,
    ) -> Self {
        let name = name.into();
        self.schema.state_stores.push(StateStoreSchema {
            name: name.clone(),
            block,
        });
        self.state_stores.insert(name, handler);
        self
    }

    /// Register an action from a hand-built config `block` and an erased
    /// [`DynAction`] handler, bypassing facet reflection (the dynamic seam for
    /// non-Rust frontends).
    pub fn dyn_action(
        mut self,
        name: impl Into<String>,
        block: Block,
        handler: Arc<dyn DynAction>,
    ) -> Self {
        let name = name.into();
        self.schema.actions.push(ActionSchema {
            name: name.clone(),
            block,
        });
        self.actions.insert(name, handler);
        self
    }

    /// Register a provider-defined function under `name` with its `handler`.
    /// Functions are pure (no provider configuration or state), so this needs no
    /// `configure` step. The signature is reflected from the handler's `Params`
    /// and `Output` types. Called from HCL as `provider::<provider>::<name>(…)`.
    pub fn function<F: Function>(mut self, name: impl Into<String>, handler: F) -> Self {
        let name = name.into();
        match reflect_function::<F::Params, F::Output>(name.clone()) {
            Ok(signature) => {
                self.schema.functions.push(signature);
                self.functions
                    .insert(name, FunctionAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a **variadic** provider-defined function under `name`: fixed
    /// leading parameters (the handler's `Params`) plus zero or more trailing
    /// arguments of the handler's `VarArg` type. Pure, like
    /// [`function`](Self::function).
    pub fn function_variadic<F: VariadicFunction>(
        mut self,
        name: impl Into<String>,
        handler: F,
    ) -> Self {
        let name = name.into();
        match reflect_variadic_function::<F::Params, F::VarArg, F::Output>(name.clone()) {
            Ok(signature) => {
                self.schema.functions.push(signature);
                self.functions
                    .insert(name, VariadicFunctionAdapter::erased(handler));
            }
            Err(source) => self.record(name, source),
        }
        self
    }

    /// Register a function from a hand-built [`FunctionSignature`] and an erased
    /// [`DynFunction`] handler, bypassing facet reflection (the dynamic seam).
    pub fn dyn_function(
        mut self,
        signature: FunctionSignature,
        handler: Arc<dyn DynFunction>,
    ) -> Self {
        self.functions.insert(signature.name.clone(), handler);
        self.schema.functions.push(signature);
        self
    }

    /// Finish building, returning the first reflection error if any occurred.
    pub fn build(mut self) -> Result<Provider, BuildError> {
        if let Some(err) = self.error.take() {
            return Err(err);
        }
        self.schema.provider = self.provider.take();

        let configure: Option<Arc<ConfigureFn>> = match self.configure.take() {
            Some(meta_fn) => {
                let factories = Arc::new(self.factories);
                let data_factories = Arc::new(self.data_factories);
                let ephemeral_factories = Arc::new(self.ephemeral_factories);
                let list_factories = Arc::new(self.list_factories);
                let state_store_factories = Arc::new(self.state_store_factories);
                let action_factories = Arc::new(self.action_factories);
                let configure: Arc<ConfigureFn> = Arc::new(move |config: Value| {
                    let meta_fn = Arc::clone(&meta_fn);
                    let factories = Arc::clone(&factories);
                    let data_factories = Arc::clone(&data_factories);
                    let ephemeral_factories = Arc::clone(&ephemeral_factories);
                    let list_factories = Arc::clone(&list_factories);
                    let state_store_factories = Arc::clone(&state_store_factories);
                    let action_factories = Arc::clone(&action_factories);
                    Box::pin(async move {
                        let meta = meta_fn(config).await?;
                        let mut resources = ResourceMap::with_capacity(factories.len());
                        for (name, make) in factories.iter() {
                            resources.insert(name.clone(), make(Arc::clone(&meta)));
                        }
                        let mut data_sources = DataSourceMap::with_capacity(data_factories.len());
                        for (name, make) in data_factories.iter() {
                            data_sources.insert(name.clone(), make(Arc::clone(&meta)));
                        }
                        let mut ephemerals = EphemeralMap::with_capacity(ephemeral_factories.len());
                        for (name, make) in ephemeral_factories.iter() {
                            ephemerals.insert(name.clone(), make(Arc::clone(&meta)));
                        }
                        let mut list_resources =
                            ListResourceMap::with_capacity(list_factories.len());
                        for (name, make) in list_factories.iter() {
                            list_resources.insert(name.clone(), make(Arc::clone(&meta)));
                        }
                        let mut state_stores =
                            StateStoreMap::with_capacity(state_store_factories.len());
                        for (name, make) in state_store_factories.iter() {
                            state_stores.insert(name.clone(), make(Arc::clone(&meta)));
                        }
                        let mut actions = ActionMap::with_capacity(action_factories.len());
                        for (name, make) in action_factories.iter() {
                            actions.insert(name.clone(), make(Arc::clone(&meta)));
                        }
                        Ok(Configured {
                            resources,
                            data_sources,
                            ephemerals,
                            list_resources,
                            state_stores,
                            actions,
                        })
                    }) as BoxFuture<Result<Configured, Diagnostics>>
                });
                Some(configure)
            }
            // Meta-backed handlers were registered but there is nothing to build
            // their meta — a programming error worth surfacing at build time.
            None if !self.factories.is_empty()
                || !self.data_factories.is_empty()
                || !self.ephemeral_factories.is_empty()
                || !self.list_factories.is_empty()
                || !self.state_store_factories.is_empty()
                || !self.action_factories.is_empty() =>
            {
                return Err(BuildError::MissingConfigure)
            }
            None => None,
        };

        Ok(Provider {
            schema: Arc::new(self.schema),
            eager: Arc::new(self.resources),
            eager_data: Arc::new(self.data_sources),
            eager_ephemeral: Arc::new(self.ephemerals),
            eager_list: Arc::new(self.list_resources),
            eager_state_store: Arc::new(self.state_stores),
            eager_action: Arc::new(self.actions),
            functions: Arc::new(self.functions),
            validators: Arc::new(self.validators),
            configure,
            configured: Arc::new(OnceCell::new()),
            dyn_configure: self.dyn_configure,
            validate_config: self.validate_config,
        })
    }

    fn validator(&mut self, kind: Kind, name: &str, validate: ValidateFn) {
        self.validators.insert((kind, name.to_string()), validate);
    }

    /// Record the first error encountered (later errors are suppressed so the
    /// caller sees the root cause first).
    fn record(&mut self, name: impl Into<String>, source: ReflectError) {
        if self.error.is_none() {
            self.error = Some(BuildError::Reflect {
                name: name.into(),
                source,
            });
        }
    }
}

impl ProviderBuilder<()> {
    /// Register the provider's configure step: a closure that turns the decoded
    /// provider config `C` into shared meta `Arc<M>` (typically an API client).
    /// This fixes the meta type for subsequent [`ProviderBuilder::resource_with`]
    /// calls and runs once, when Terraform calls `ConfigureProvider`.
    ///
    /// Call [`ProviderBuilder::provider_config`] as well to publish `C`'s schema;
    /// `configure` only wires the runtime behavior.
    ///
    /// During a plan the provider block may refer to resources that do not exist yet.
    /// A plain or `Option` field then fails the plan at that attribute, rather than
    /// configuring the provider as if it were unset. Make the field a
    /// [`TfValue`](terraform_value::TfValue) to handle it.
    ///
    /// The closure may be infallible (returning `Arc<M>`) or fallible (returning
    /// `Result<Arc<M>, E>` for any `E: Into<Diag>`, e.g. [`ConfigureError`]); a
    /// returned error becomes a configuration diagnostic and aborts configure.
    pub fn configure<C, M, F, Fut, O>(self, f: F) -> ProviderBuilder<M>
    where
        C: Facet<'static>,
        M: Send + Sync + 'static,
        F: Fn(C) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = O> + Send + 'static,
        O: IntoConfigured<M> + Send + 'static,
    {
        let f = Arc::new(f);
        let meta_fn: MetaFn<M> = Arc::new(move |config: Value| {
            let f = Arc::clone(&f);
            Box::pin(async move {
                let cfg: C = decode("decode provider config", &config)?;
                f(cfg).await.into_configured()
            }) as BoxFuture<Result<Arc<M>, Diagnostics>>
        });

        // Carry the schema and eager handlers over to the meta-typed builder.
        // No `*_with` factories can exist yet (this is the only call that fixes
        // `M`), so there is nothing of the old `()` factory type to migrate.
        ProviderBuilder {
            provider: self.provider,
            schema: self.schema,
            resources: self.resources,
            data_sources: self.data_sources,
            ephemerals: self.ephemerals,
            list_resources: self.list_resources,
            state_stores: self.state_stores,
            actions: self.actions,
            functions: self.functions,
            validators: self.validators,
            factories: Vec::new(),
            data_factories: Vec::new(),
            ephemeral_factories: Vec::new(),
            list_factories: Vec::new(),
            state_store_factories: Vec::new(),
            action_factories: Vec::new(),
            configure: Some(meta_fn),
            dyn_configure: self.dyn_configure,
            validate_config: self.validate_config,
            error: self.error,
        }
    }
}
