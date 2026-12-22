//! The author-facing data source traits and their internal type erasure.
//!
//! Data sources are read-only, and their inputs are a type of their own: `Query`.
//! There are two shapes:
//!
//! - [`DataSource`] — *singular*: `read` resolves a `Query` to one `Model`. Every
//!   `Query` field must also be a `Model` field, since Terraform state echoes the
//!   inputs; the rest of the model is computed output.
//! - [`DataSourceList`] — *plural*: `list` resolves a `Query` to any number of
//!   `Model`s, published as the computed `results` list. The query is free to hold
//!   filters the model knows nothing about.
//!
//! `Model` can be the same type a managed resource uses. The runtime wraps each
//! handler in an adapter that bridges the dynamic [`Value`]; the erased
//! [`DynDataSource`] is what the gRPC service dispatches `ReadDataSource` to.

use std::sync::Arc;

use async_trait::async_trait;
use facet::Facet;
use terraform_codec::to_value;
use terraform_value::Value;

use crate::builder::BoxFuture;
use crate::ctx::{current_ctx, Ctx};
use crate::draft::Draft;
use crate::resource::{codec_diag, decode, encode_result, Diag, Diagnostics, Severity};

/// An error returned by a data source read, surfaced to Terraform as an error
/// diagnostic.
#[derive(Debug, Clone)]
pub struct DataSourceError {
    /// Short, one-line summary.
    pub summary: String,
    /// Optional longer explanation.
    pub detail: String,
}

impl DataSourceError {
    /// Create an error with a summary.
    pub fn new(summary: impl Into<String>) -> Self {
        DataSourceError {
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

impl From<&str> for DataSourceError {
    fn from(s: &str) -> Self {
        DataSourceError::new(s)
    }
}

impl From<String> for DataSourceError {
    fn from(s: String) -> Self {
        DataSourceError::new(s)
    }
}

impl From<DataSourceError> for Diag {
    fn from(e: DataSourceError) -> Self {
        Diag {
            severity: Severity::Error,
            summary: e.summary,
            detail: e.detail,
            attribute: Vec::new(),
        }
    }
}

/// A read-only data source resolving to one object.
#[async_trait]
pub trait DataSource: Send + Sync + 'static {
    /// The inputs, as `Option`-ness and defaults on its fields say.
    type Query: Facet<'static> + Send + Sync;
    /// The resulting object. Must contain every `Query` field.
    type Model: Facet<'static> + Send + Sync;

    /// Look the object up. Use `ctx` to emit success warnings or observe
    /// cancellation.
    async fn read(&self, ctx: &mut Ctx, query: Self::Query)
        -> Result<Self::Model, DataSourceError>;

    /// Validate the query, returning any diagnostics.
    ///
    /// Runs before the provider is configured, so there is no `self`, and values may
    /// still be unknown (see [`Draft`]). Defaults to no diagnostics.
    async fn validate(_ctx: &mut Ctx, _query: Draft<Self::Query>) -> Vec<Diag> {
        Vec::new()
    }
}

/// Object-safe, value-oriented form of [`DataSource`] that the service
/// dispatches to. Operates on the dynamic [`Value`]; the [`DataSourceAdapter`]
/// bridges to the typed `Model`.
#[async_trait]
pub trait DynDataSource: Send + Sync {
    async fn read(&self, config: Value) -> Result<Value, Diagnostics>;
    async fn validate(&self, config: Value) -> Diagnostics;
}

/// Wraps a typed [`DataSource`] as an erased [`DynDataSource`].
pub struct DataSourceAdapter<D: DataSource> {
    inner: D,
}

impl<D: DataSource> DataSourceAdapter<D> {
    /// Erase `data_source` behind an `Arc<dyn DynDataSource>`.
    pub fn erased(data_source: D) -> Arc<dyn DynDataSource> {
        Arc::new(DataSourceAdapter { inner: data_source })
    }
}

/// `D`'s validation, callable before any `D` exists.
pub(crate) fn validate_data_source<D: DataSource>(config: Value) -> BoxFuture<Diagnostics> {
    Box::pin(async move {
        match Draft::new("decode config for validation", config) {
            Ok(draft) => D::validate(&mut current_ctx(), draft).await,
            Err(diags) => diags,
        }
    })
}

#[async_trait]
impl<D: DataSource> DynDataSource for DataSourceAdapter<D> {
    async fn read(&self, config: Value) -> Result<Value, Diagnostics> {
        let mut ctx = current_ctx();
        let query: D::Query = decode("decode data source config", &config)?;
        let result = self
            .inner
            .read(&mut ctx, query)
            .await
            .map_err(Diag::from)
            .map_err(|d| vec![d])?;
        encode_result("encode data source state", &config, &result)
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        validate_data_source::<D>(config).await
    }
}

/// A read-only data source resolving to any number of objects, published as a
/// computed `results` list.
#[async_trait]
pub trait DataSourceList: Send + Sync + 'static {
    /// The filters, as `Option`-ness and defaults on its fields say.
    type Query: Facet<'static> + Send + Sync;
    /// One resulting object.
    type Model: Facet<'static> + Send + Sync;

    /// Return every object matching `query`. Use `ctx` to emit success warnings or
    /// observe cancellation.
    async fn list(
        &self,
        ctx: &mut Ctx,
        query: Self::Query,
    ) -> Result<Vec<Self::Model>, DataSourceError>;

    /// Validate the query, returning any diagnostics.
    ///
    /// Runs before the provider is configured, so there is no `self`, and values may
    /// still be unknown (see [`Draft`]). Defaults to no diagnostics.
    async fn validate(_ctx: &mut Ctx, _query: Draft<Self::Query>) -> Vec<Diag> {
        Vec::new()
    }
}

/// Wraps a typed [`DataSourceList`] as an erased [`DynDataSource`].
pub struct DataSourceListAdapter<D: DataSourceList> {
    inner: D,
}

impl<D: DataSourceList> DataSourceListAdapter<D> {
    /// Erase `data_source` behind an `Arc<dyn DynDataSource>`.
    pub fn erased(data_source: D) -> Arc<dyn DynDataSource> {
        Arc::new(DataSourceListAdapter { inner: data_source })
    }
}

/// `D`'s validation, callable before any `D` exists.
pub(crate) fn validate_data_source_list<D: DataSourceList>(
    config: Value,
) -> BoxFuture<Diagnostics> {
    Box::pin(async move {
        match Draft::new("decode config for validation", config) {
            Ok(draft) => D::validate(&mut current_ctx(), draft).await,
            Err(diags) => diags,
        }
    })
}

#[async_trait]
impl<D: DataSourceList> DynDataSource for DataSourceListAdapter<D> {
    async fn read(&self, config: Value) -> Result<Value, Diagnostics> {
        let mut ctx = current_ctx();
        let query: D::Query = decode("decode data source query", &config)?;
        let items = self
            .inner
            .list(&mut ctx, query)
            .await
            .map_err(Diag::from)
            .map_err(|d| vec![d])?;
        let results = items
            .iter()
            .map(|item| to_value(item).map_err(|e| codec_diag("encode data source result", e)))
            .collect::<Result<_, _>>()?;

        // The state is the query echoed back, plus the results.
        let mut state = match config {
            Value::Object(fields) => fields,
            _ => Default::default(),
        };
        state.insert("results".to_string(), Value::List(results));
        Ok(Value::Object(state))
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        validate_data_source_list::<D>(config).await
    }
}
