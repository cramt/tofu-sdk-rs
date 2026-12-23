//! The author-facing [`Ephemeral`] trait and its internal type erasure.
//!
//! An ephemeral resource produces a value for the duration of a single
//! Terraform operation and is **never written to state**. Its lifecycle is
//! `Open` → (optional `Renew`) → `Close`, not the managed-resource CRUD:
//!
//! - [`Ephemeral::open`] runs during *both* plan and apply (the result may be
//!   needed to configure a provider at plan time). It returns the result value
//!   and may stash a handle into [`Ctx::set_private`] and request renewal via
//!   [`Ctx::set_renew_at`] / [`Ctx::renew_after`].
//! - [`Ephemeral::renew`] keeps a lease alive; defaulted to a no-op (most
//!   ephemeral resources never expire).
//! - [`Ephemeral::close`] tears the resource down; defaulted to a no-op (a pure
//!   reader has nothing to release).
//!
//! **`Renew`/`Close` receive only the private bytes, never the config or the
//! result** — the protocol hands them `type_name` + `private` and nothing else.
//! So whatever those handlers need (a lease ID, a created object's ID) must be
//! serialized into [`Ctx::set_private`] during `open`.
//!
//! Authors implement this over a plain Rust `Model`; the runtime wraps each
//! handler in an [`EphemeralAdapter`] that bridges the dynamic [`Value`] and the
//! typed `Model`. The erased [`DynEphemeral`] is what the gRPC service dispatches
//! to for `Open`/`Renew`/`Close`/`ValidateEphemeralResourceConfig`.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use async_trait::async_trait;
use facet::Facet;
use futures_util::FutureExt as _;
use terraform_codec::{from_value, to_value};
use terraform_value::Value;

use crate::builder::BoxFuture;
use crate::ctx::{current_ctx, Ctx, ResourceCtx};
use crate::draft::Draft;
use crate::resource::{
    decode, encode_result, Diag, Diagnostics, Resource, ResourceError, Severity,
};

/// An error returned by an ephemeral resource operation, surfaced to Terraform
/// as an error diagnostic.
#[derive(Debug, Clone)]
pub struct EphemeralError {
    /// Short, one-line summary.
    pub summary: String,
    /// Optional longer explanation.
    pub detail: String,
}

impl EphemeralError {
    /// Create an error with a summary.
    pub fn new(summary: impl Into<String>) -> Self {
        EphemeralError {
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

impl From<&str> for EphemeralError {
    fn from(s: &str) -> Self {
        EphemeralError::new(s)
    }
}

impl From<String> for EphemeralError {
    fn from(s: String) -> Self {
        EphemeralError::new(s)
    }
}

impl From<ResourceError> for EphemeralError {
    /// Used by [`EphemeralFromResource`]: a wrapped resource's create/delete
    /// error becomes an ephemeral error (attribute paths and attached warnings
    /// are dropped — ephemeral operations carry no per-attribute plan).
    fn from(e: ResourceError) -> Self {
        EphemeralError {
            summary: e.summary,
            detail: e.detail,
        }
    }
}

impl From<EphemeralError> for Diag {
    fn from(e: EphemeralError) -> Self {
        Diag {
            severity: Severity::Error,
            summary: e.summary,
            detail: e.detail,
            attribute: Vec::new(),
        }
    }
}

/// An ephemeral resource type.
///
/// Implement this over a `Model` struct that reflects (via `#[derive(Facet)]`)
/// the resource's schema: plain fields are config inputs, `Computed<_>`
/// fields are the result `open` fills. Only `open` is required.
#[async_trait]
pub trait Ephemeral: Send + Sync + 'static {
    /// The Rust type modeling this ephemeral resource's schema (config inputs +
    /// computed result).
    type Model: Facet<'static> + Send + Sync;

    /// Open the ephemeral resource from its configuration and return the result
    /// with computed attributes filled in. Runs during *both* plan and apply, so
    /// it must be safe to call at plan time (and safe to abandon if the operation
    /// is interrupted). Use `ctx` to stash a handle for `renew`/`close`
    /// ([`Ctx::set_private`]), request renewal ([`Ctx::renew_after`]), or emit
    /// success warnings.
    ///
    /// If `open` fails after setting a handle, or its result is rejected, the runtime
    /// calls `close` with that handle, since Terraform won't. So set it as soon as
    /// there is something to release.
    async fn open(&self, ctx: &mut Ctx, config: Self::Model)
        -> Result<Self::Model, EphemeralError>;

    /// Renew a lease before its [`Ctx::set_renew_at`] deadline. Read the handle
    /// from [`Ctx::private`]; optionally push the deadline forward again. Defaults
    /// to a no-op (the resource does not expire).
    async fn renew(&self, _ctx: &mut Ctx) -> Result<(), EphemeralError> {
        Ok(())
    }

    /// Tear the ephemeral resource down at the end of the operation. Read the
    /// handle from [`Ctx::private`]. Defaults to a no-op (a pure reader holds
    /// nothing to release).
    async fn close(&self, _ctx: &mut Ctx) -> Result<(), EphemeralError> {
        Ok(())
    }

    /// Validate the configuration, returning any diagnostics.
    ///
    /// Runs before the provider is configured, so there is no `self`, and values may
    /// still be unknown (see [`Draft`]). Defaults to no diagnostics.
    async fn validate(_ctx: &mut Ctx, _config: Draft<Self::Model>) -> Vec<Diag> {
        Vec::new()
    }
}

/// Object-safe, value-oriented form of [`Ephemeral`] that the service dispatches
/// to. Operates on the dynamic [`Value`]; the [`EphemeralAdapter`] bridges to the
/// typed `Model`. `renew`/`close` take no value — they reach the stashed handle
/// through the ambient [`Ctx`]'s private state.
#[async_trait]
pub trait DynEphemeral: Send + Sync {
    async fn open(&self, config: Value) -> Result<Value, Diagnostics>;
    async fn renew(&self) -> Result<(), Diagnostics>;
    async fn close(&self) -> Result<(), Diagnostics>;
    async fn validate(&self, config: Value) -> Diagnostics;
}

/// Wraps a typed [`Ephemeral`] as an erased [`DynEphemeral`].
pub struct EphemeralAdapter<E: Ephemeral> {
    inner: E,
}

impl<E: Ephemeral> EphemeralAdapter<E> {
    /// Erase `ephemeral` behind an `Arc<dyn DynEphemeral>`.
    pub fn erased(ephemeral: E) -> Arc<dyn DynEphemeral> {
        Arc::new(EphemeralAdapter { inner: ephemeral })
    }
}

/// `E`'s validation, callable before any `E` exists.
pub(crate) fn validate_ephemeral<E: Ephemeral>(config: Value) -> BoxFuture<Diagnostics> {
    Box::pin(async move {
        match Draft::new("decode config for validation", config) {
            Ok(draft) => E::validate(&mut current_ctx(), draft).await,
            Err(diags) => diags,
        }
    })
}

#[async_trait]
impl<E: Ephemeral> DynEphemeral for EphemeralAdapter<E> {
    async fn open(&self, config: Value) -> Result<Value, Diagnostics> {
        let mut ctx = current_ctx();
        let model: E::Model = decode("decode ephemeral config", &config)?;
        let result = self
            .inner
            .open(&mut ctx, model)
            .await
            .map_err(Diag::from)
            .map_err(|d| vec![d])?;
        encode_result("encode ephemeral result", &config, &result)
    }

    async fn renew(&self) -> Result<(), Diagnostics> {
        let mut ctx = current_ctx();
        self.inner
            .renew(&mut ctx)
            .await
            .map_err(Diag::from)
            .map_err(|d| vec![d])
    }

    async fn close(&self) -> Result<(), Diagnostics> {
        let mut ctx = current_ctx();
        self.inner
            .close(&mut ctx)
            .await
            .map_err(Diag::from)
            .map_err(|d| vec![d])
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        validate_ephemeral::<E>(config).await
    }
}

/// Expose an existing managed [`Resource`] as an ephemeral resource by mapping
/// `Open` → `create` and `Close` → `delete`.
///
/// This is the opt-in auto-derive: for a **cheap, reversible** resource (a
/// firewall rule, a temporary grant) you can reuse the CRUD you already wrote
/// instead of writing a separate [`Ephemeral`] impl. Register it like any other
/// ephemeral handler:
///
/// ```ignore
/// builder.ephemeral(EphemeralFromResource(MyFirewallRule));
/// // or, meta-backed:
/// builder.ephemeral_with(|client| EphemeralFromResource(MyFirewallRule { client }));
/// ```
///
/// **Caveats — use only where create-then-delete-each-run is safe:**
/// - There is **no `Renew`** (managed resources have no such concept), so it is
///   unsuitable for leases that expire mid-operation.
/// - If the operation is interrupted between `open` and `close`, the created
///   object **leaks** — there is no state row to clean it up later. Self-expiring
///   resources (those with a TTL) avoid this; arbitrary infra does not.
///
/// `open` stashes the created model and its private state into the ephemeral's own
/// private state (as JSON) so `close` can reconstruct them and call `delete` — the
/// protocol gives `close` nothing else.
pub struct EphemeralFromResource<R>(pub R);

/// What `close` needs to delete the object.
#[derive(Facet)]
struct Handle {
    /// The created model, as JSON.
    model: String,
    /// The private state `create` left for `delete`.
    private: Vec<u8>,
}

impl<R: Resource> EphemeralFromResource<R> {
    /// Delete an object whose `open` is about to fail, going by what `create`
    /// returned and checkpointed. Without either there is nothing to go by.
    async fn clean_up(&self, ctx: &mut Ctx, returned: Option<Value>) {
        let checkpoint = ctx.take_checkpoint();
        // Left in place, it would pass for a handle that still needs closing.
        let private = ctx.take_private();
        let state = match (returned, checkpoint) {
            (Some(r), c) => r.unknowns_from(&c.unwrap_or(Value::Null)),
            (None, Some(c)) => c,
            (None, None) => return,
        };
        let failed = match from_value(&state) {
            Ok(model) => {
                let mut ctx = ctx.with_private(private);
                self.0
                    .delete(&mut ctx, model)
                    .await
                    .err()
                    .map(|e| e.summary)
            }
            Err(e) => Some(e.to_string()),
        };
        ctx.take_private();
        if let Some(reason) = failed {
            ctx.warn("could not clean up a half-created object", reason);
        }
    }
}

#[async_trait]
impl<R: Resource> Ephemeral for EphemeralFromResource<R> {
    type Model = R::Model;

    async fn open(
        &self,
        ctx: &mut Ctx,
        config: Self::Model,
    ) -> Result<Self::Model, EphemeralError> {
        // Nothing but `close` ever deletes the object, and Terraform only calls that
        // after a successful open. So every other way out of here has to delete
        // whatever exists already.
        let mut resource_ctx = ResourceCtx::new(ctx.clone());
        let create = self.0.create(&mut resource_ctx, config);
        let created = match AssertUnwindSafe(create).catch_unwind().await {
            Ok(Ok(created)) => created,
            Ok(Err(e)) => {
                self.clean_up(ctx, None).await;
                return Err(e.into());
            }
            Err(panic) => {
                self.clean_up(ctx, None).await;
                std::panic::resume_unwind(panic)
            }
        };
        let state = to_value(&created).ok();
        if let Some(path) = state.as_ref().and_then(Value::first_unknown) {
            self.clean_up(ctx, state).await;
            return Err(EphemeralError::new(format!(
                "the provider did not set `{}`",
                path.join(".")
            )));
        }
        let private = ctx.take_private();
        let handle = facet_json::to_string(&created).and_then(|model| {
            facet_json::to_string(&Handle {
                model,
                private: private.clone(),
            })
        });
        match handle {
            Ok(json) => ctx.set_private(json.into_bytes()),
            Err(e) => {
                ctx.set_private(private);
                self.clean_up(ctx, state).await;
                return Err(EphemeralError::new("failed to record ephemeral handle")
                    .with_detail(e.to_string()));
            }
        }
        Ok(created)
    }

    async fn close(&self, ctx: &mut Ctx) -> Result<(), EphemeralError> {
        let private = ctx.private().to_vec();
        if private.is_empty() {
            // Nothing was opened (or already closed); nothing to delete.
            return Ok(());
        }
        let unreadable = |e: String| {
            EphemeralError::new("failed to read ephemeral handle for close").with_detail(e)
        };
        let handle: Handle =
            facet_json::from_slice(&private).map_err(|e| unreadable(e.to_string()))?;
        let model: R::Model =
            facet_json::from_str(&handle.model).map_err(|e| unreadable(e.to_string()))?;
        self.0
            .delete(&mut ctx.with_private(handle.private), model)
            .await?;
        Ok(())
    }

    async fn validate(ctx: &mut Ctx, config: Draft<Self::Model>) -> Vec<Diag> {
        // Reuse the wrapped resource's validation.
        R::validate(ctx, config).await
    }
}
