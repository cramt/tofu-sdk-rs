//! The gRPC [`tfplugin6::provider_server::Provider`] implementation.
//!
//! Answers schema discovery (`GetMetadata`, `GetProviderSchema`), the resource
//! lifecycle (`ConfigureProvider`, validation, `UpgradeResourceState`,
//! `PlanResourceChange`, `ReadResource`, `ApplyResourceChange`), and data source
//! reads (`ReadDataSource`), the ephemeral resource lifecycle
//! (`Open`/`Renew`/`Close`/`ValidateEphemeralResourceConfig`), import
//! (`ImportResourceState`), provider-defined functions
//! (`GetFunctions`/`CallFunction`), list resources (`ListResource`,
//! server-streaming), and provider-defined state stores
//! (`ValidateStateStoreConfig`/`ConfigureStateStore`, `ReadStateBytes`/
//! `WriteStateBytes`, `LockState`/`UnlockState`, `GetStates`/`DeleteState`) by
//! dispatching to the registered handlers through the value codec. RPCs for
//! features the SDK does not yet support still return `Unimplemented`.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use terraform_codec::{decode_json, decode_json_value, decode_msgpack, encode_msgpack, CodecError};
use terraform_ir::Block;
use terraform_tfplugin6::{
    emit_functions, emit_identity_schemas, emit_metadata, emit_provider_schema, tfplugin6,
};
use terraform_value::{Type, Value};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tonic::codegen::tokio_stream::Stream;
use tonic::{Request, Response, Status};

use crate::builder::{BoxFuture, Kind, Provider};
use crate::ctx::{with_ctx, Ctx, CtxOutputs};
use crate::plan::{
    apply_modifications, duplicate_set_element, keep_prior, mark_computed_unknown, plan,
    with_defaults,
};
use crate::resource::{Diag, Diagnostics, Severity};
use crate::state_store::DynStateBackend;

/// A boxed server-streaming response of `T`. Used only to satisfy the trait's
/// associated stream types for the not-yet-implemented streaming RPCs.
type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

tokio::task_local! {
    /// The cancellation token for the in-flight RPC's handler, scoped around each
    /// dispatch so handlers can observe `StopProvider` via [`current_cancellation`].
    static CANCEL: CancellationToken;
}

/// The cancellation token for the currently-executing handler, if called from
/// within the runtime's dispatch. A handler can `select!` on
/// [`CancellationToken::cancelled`] to abort promptly when Terraform sends
/// `StopProvider`. Returns `None` when called outside a dispatch (e.g. a unit
/// test invoking a handler directly).
pub fn current_cancellation() -> Option<CancellationToken> {
    CANCEL.try_with(|token| token.clone()).ok()
}

/// The default state-byte chunk size (4 MiB) when the host suggests none.
const DEFAULT_STATE_CHUNK_SIZE: i64 = 4 * 1024 * 1024;

/// A state store's configured backend plus the negotiated transfer chunk size.
struct ConfiguredBackend {
    backend: Arc<dyn DynStateBackend>,
    chunk_size: usize,
}

/// Adapts a [`Provider`] to the generated gRPC service trait.
#[derive(Clone)]
pub struct ProviderService {
    provider: Provider,
    /// Tripped by `StopProvider`; cloned into each handler dispatch's task-local.
    cancel: CancellationToken,
    /// State store backends connected by `ConfigureStateStore`, keyed by type
    /// name. Populated at runtime (not build time) because a state store is
    /// configured by its own RPC, separately from `ConfigureProvider`.
    state_backends: Arc<RwLock<HashMap<String, ConfiguredBackend>>>,
}

impl ProviderService {
    /// What `StopProvider` trips.
    pub(crate) fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Wrap a built provider.
    pub fn new(provider: Provider) -> Self {
        Self {
            provider,
            cancel: CancellationToken::new(),
            state_backends: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// The connected backend (and its negotiated chunk size) for state store
    /// `type_name`, if it has been configured via `ConfigureStateStore`.
    async fn state_backend(&self, type_name: &str) -> Option<(Arc<dyn DynStateBackend>, usize)> {
        let guard = self.state_backends.read().await;
        guard
            .get(type_name)
            .map(|c| (Arc::clone(&c.backend), c.chunk_size))
    }

    /// Diagnostic for a state store that is either unknown or not yet configured.
    fn state_store_unavailable(&self, name: &str) -> Vec<tfplugin6::Diagnostic> {
        if self.provider.state_store_handler(name).is_some() {
            error_diag(
                "state store not configured",
                format!("`{name}` must be configured via ConfigureStateStore before use"),
            )
        } else {
            error_diag(
                "unknown state store type",
                format!("the provider has no state store named `{name}`"),
            )
        }
    }

    /// The reassemble-and-write core of `WriteStateBytes`: drain the chunk stream
    /// (the first chunk carries the `meta` with `type_name`/`state_id`),
    /// concatenate the bytes, and hand the whole state to the configured backend.
    /// Kept separate from the trait method so tests can drive it with an ordinary
    /// stream (a `tonic::Streaming` has no public constructor).
    pub async fn write_state_stream<S>(
        &self,
        mut stream: S,
    ) -> tfplugin6::write_state_bytes::Response
    where
        S: Stream<Item = Result<tfplugin6::write_state_bytes::RequestChunk, Status>> + Unpin,
    {
        use tfplugin6::write_state_bytes::Response as Resp;
        use tonic::codegen::tokio_stream::StreamExt as _;

        let mut type_name: Option<String> = None;
        let mut state_id: Option<String> = None;
        let mut data: Vec<u8> = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(status) => {
                    return Resp {
                        diagnostics: error_diag(
                            "failed to receive state bytes",
                            status.message().to_string(),
                        ),
                    }
                }
            };
            if let Some(meta) = chunk.meta {
                type_name = Some(meta.type_name);
                state_id = Some(meta.state_id);
            }
            data.extend_from_slice(&chunk.bytes);
        }

        let (Some(type_name), Some(state_id)) = (type_name, state_id) else {
            return Resp {
                diagnostics: error_diag(
                    "missing write metadata",
                    "the first WriteStateBytes chunk carried no type_name/state_id",
                ),
            };
        };
        tracing::debug!(%type_name, %state_id, bytes = data.len(), "WriteStateBytes");

        let Some((backend, _)) = self.state_backend(&type_name).await else {
            return Resp {
                diagnostics: self.state_store_unavailable(&type_name),
            };
        };
        let (res, outs) = self
            .run(
                "write state",
                Vec::new(),
                backend.write_state(state_id, data),
            )
            .await;
        Resp {
            diagnostics: match res {
                Ok(()) => pb_diagnostics(outs.warnings),
                Err(diags) => diags_with_warnings(diags, outs),
            },
        }
    }

    /// Run an erased handler future under the handler [`Ctx`] (carrying
    /// `private_in`) and the cancellation scope, converting a panic into an error
    /// diagnostic so a buggy handler yields a clean failure instead of unwinding
    /// out of the async task and tearing down the plugin process (requires the
    /// default `panic = "unwind"`). Returns the handler result together with the
    /// context's accumulated outputs (success-path warnings, new private state).
    async fn run<T>(
        &self,
        op: &str,
        private_in: Vec<u8>,
        fut: impl std::future::Future<Output = Result<T, Diagnostics>>,
    ) -> (Result<T, Diagnostics>, CtxOutputs) {
        let ctx = Ctx::new(private_in, self.cancel.clone());
        with_ctx(ctx, self.catch(op, fut)).await
    }

    /// Like [`run`](Self::run), for a handler returning bare [`Diagnostics`]
    /// (validation); there is no private state.
    async fn run_diags(
        &self,
        op: &str,
        fut: impl std::future::Future<Output = Diagnostics>,
    ) -> (Diagnostics, CtxOutputs) {
        let ctx = Ctx::new(Vec::new(), self.cancel.clone());
        with_ctx(ctx, self.catch_diags(op, fut)).await
    }

    /// Validate a decoded config. A typed handler's validation is known from
    /// registration on; a dynamic one validates through `handler`, which may not
    /// exist before `ConfigureProvider`.
    async fn validate(
        &self,
        kind: Kind,
        name: &str,
        config: Value,
        handler: impl FnOnce(Value) -> Option<BoxFuture<Diagnostics>>,
    ) -> Vec<tfplugin6::Diagnostic> {
        let validation = match self.provider.validator(kind, name) {
            Some(validate) => Some(validate(config)),
            None => handler(config),
        };
        let Some(validation) = validation else {
            return Vec::new();
        };
        let (diags, outs) = self.run_diags("validate", validation).await;
        diags_with_warnings(diags, outs)
    }

    /// Scope the cancellation token around `fut` and turn a handler panic into an
    /// error diagnostic.
    async fn catch<T>(
        &self,
        op: &str,
        fut: impl std::future::Future<Output = Result<T, Diagnostics>>,
    ) -> Result<T, Diagnostics> {
        use futures_util::future::FutureExt;
        let scoped = CANCEL.scope(self.cancel.clone(), fut);
        match std::panic::AssertUnwindSafe(scoped).catch_unwind().await {
            Ok(res) => res,
            Err(payload) => Err(vec![Diag::error(
                format!("the {op} handler panicked"),
                panic_message(payload),
            )]),
        }
    }

    /// [`catch`](Self::catch) for a handler returning bare [`Diagnostics`].
    async fn catch_diags(
        &self,
        op: &str,
        fut: impl std::future::Future<Output = Diagnostics>,
    ) -> Diagnostics {
        use futures_util::future::FutureExt;
        let scoped = CANCEL.scope(self.cancel.clone(), fut);
        match std::panic::AssertUnwindSafe(scoped).catch_unwind().await {
            Ok(diags) => diags,
            Err(payload) => vec![Diag::error(
                format!("the {op} handler panicked"),
                panic_message(payload),
            )],
        }
    }
}

/// Generate `Unimplemented` stubs for the unary RPCs not yet supported.
///
/// The bodies are emitted in the already-desugared `#[async_trait]` form
/// (returning a boxed future) rather than as `async fn`. This is deliberate: the
/// `#[async_trait]` attribute on the impl runs *before* this function-like macro
/// expands, so it would never rewrite `async fn`s produced here. Emitting the
/// final signature ourselves sidesteps that macro-ordering issue, and it must
/// match the trait's desugared signature exactly.
macro_rules! unimplemented_unary {
    ($($method:ident => $module:ident),* $(,)?) => {
        $(
            fn $method<'life0, 'async_trait>(
                &'life0 self,
                _request: Request<tfplugin6::$module::Request>,
            ) -> ::core::pin::Pin<
                Box<
                    dyn ::core::future::Future<
                            Output = Result<Response<tfplugin6::$module::Response>, Status>,
                        > + ::core::marker::Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    Err(Status::unimplemented(concat!(
                        stringify!($method),
                        " is not implemented yet"
                    )))
                })
            }
        )*
    };
}

#[tonic::async_trait]
impl tfplugin6::provider_server::Provider for ProviderService {
    async fn get_metadata(
        &self,
        _request: Request<tfplugin6::get_metadata::Request>,
    ) -> Result<Response<tfplugin6::get_metadata::Response>, Status> {
        Ok(Response::new(emit_metadata(self.provider.schema())))
    }

    async fn get_provider_schema(
        &self,
        _request: Request<tfplugin6::get_provider_schema::Request>,
    ) -> Result<Response<tfplugin6::get_provider_schema::Response>, Status> {
        Ok(Response::new(emit_provider_schema(self.provider.schema())))
    }

    // --- Provider configuration & validation -------------------------------

    async fn configure_provider(
        &self,
        request: Request<tfplugin6::configure_provider::Request>,
    ) -> Result<Response<tfplugin6::configure_provider::Response>, Status> {
        use tfplugin6::configure_provider::Response as Resp;
        let req = request.into_inner();
        tracing::debug!("ConfigureProvider");

        let config = match decode_config(&req.config, self.provider.provider_block()) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode provider config", e.to_string()),
                }))
            }
        };

        match self.provider.configure(config).await {
            Ok(()) => Ok(Response::new(Default::default())),
            Err(diags) => Ok(Response::new(Resp {
                diagnostics: pb_diagnostics(diags),
            })),
        }
    }

    async fn validate_provider_config(
        &self,
        request: Request<tfplugin6::validate_provider_config::Request>,
    ) -> Result<Response<tfplugin6::validate_provider_config::Response>, Status> {
        use tfplugin6::validate_provider_config::Response as Resp;
        let req = request.into_inner();

        let config = match decode_config(&req.config, self.provider.provider_block()) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode provider config", e.to_string()),
                }))
            }
        };
        Ok(Response::new(Resp {
            diagnostics: pb_diagnostics(self.provider.validate_config(config).await),
        }))
    }

    async fn validate_resource_config(
        &self,
        request: Request<tfplugin6::validate_resource_config::Request>,
    ) -> Result<Response<tfplugin6::validate_resource_config::Response>, Status> {
        use tfplugin6::validate_resource_config::Response as Resp;
        let req = request.into_inner();
        let name = req.type_name;

        let Some(block) = self.provider.resource_block(&name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&name),
            }));
        };
        let diagnostics = match decode_config(&req.config, block) {
            Ok(config) => {
                self.validate(Kind::Resource, &name, config, |config| {
                    let handler = self.provider.resource_handler(&name)?;
                    Some(Box::pin(async move { handler.validate(config).await }))
                })
                .await
            }
            Err(e) => error_diag("failed to decode config", e.to_string()),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    async fn validate_data_resource_config(
        &self,
        request: Request<tfplugin6::validate_data_resource_config::Request>,
    ) -> Result<Response<tfplugin6::validate_data_resource_config::Response>, Status> {
        use tfplugin6::validate_data_resource_config::Response as Resp;
        let req = request.into_inner();
        let name = req.type_name;

        let Some(block) = self.provider.data_source_block(&name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_data_source(&name),
            }));
        };
        let diagnostics = match decode_config(&req.config, block) {
            Ok(config) => {
                self.validate(Kind::DataSource, &name, config, |config| {
                    let handler = self.provider.data_source_handler(&name)?;
                    Some(Box::pin(async move { handler.validate(config).await }))
                })
                .await
            }
            Err(e) => error_diag("failed to decode config", e.to_string()),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    // --- Resource lifecycle ------------------------------------------------

    async fn upgrade_resource_state(
        &self,
        request: Request<tfplugin6::upgrade_resource_state::Request>,
    ) -> Result<Response<tfplugin6::upgrade_resource_state::Response>, Status> {
        use tfplugin6::upgrade_resource_state::Response as Resp;
        let req = request.into_inner();

        let (Some(block), Some(current_version)) = (
            self.provider.resource_block(&req.type_name),
            self.provider.resource_version(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.type_name),
                ..Default::default()
            }));
        };
        let ty = block.cty_type();

        // Stored state arrives as cty JSON in `raw_state.json`.
        let raw = match req.raw_state.as_ref() {
            Some(raw) if !raw.json.is_empty() => raw.json.as_slice(),
            // Empty state (a fresh resource) needs no upgrade.
            _ => {
                return Ok(Response::new(Resp {
                    upgraded_state: encode_dynamic(&Value::Null, &ty).ok(),
                    ..Default::default()
                }))
            }
        };
        let json: facet_value::Value = match facet_json::from_slice(raw) {
            Ok(j) => j,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to parse prior state", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        // Up to date already: the stored state matches the current schema, so it
        // decodes directly. Otherwise hand the untyped prior state to the
        // resource's upgrade migration.
        let mut warnings: Diagnostics = Vec::new();
        let upgraded = if req.version >= current_version {
            decode_json(&json, &ty).map_err(|e| e.to_string())
        } else {
            let Some(handler) = self.provider.resource_handler(&req.type_name) else {
                return Ok(Response::new(Resp {
                    diagnostics: unknown_resource(&req.type_name),
                    ..Default::default()
                }));
            };
            let prior = match decode_json_value(&json) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(Response::new(Resp {
                        diagnostics: error_diag("failed to read prior state", e.to_string()),
                        ..Default::default()
                    }))
                }
            };
            let (outcome, outs) = self
                .run(
                    "upgrade resource state",
                    Vec::new(),
                    handler.upgrade(req.version, prior),
                )
                .await;
            match outcome {
                Ok(v) => {
                    warnings = outs.warnings;
                    Ok(v)
                }
                Err(diags) => {
                    return Ok(Response::new(Resp {
                        diagnostics: diags_with_warnings(diags, outs),
                        ..Default::default()
                    }))
                }
            }
        };

        match upgraded
            .and_then(|v| encode_dynamic(&persistable(v, block), &ty).map_err(|e| e.to_string()))
        {
            Ok(dv) => Ok(Response::new(Resp {
                upgraded_state: Some(dv),
                diagnostics: pb_diagnostics(warnings),
            })),
            Err(e) => {
                let mut diagnostics = pb_diagnostics(warnings);
                diagnostics.extend(error_diag("failed to upgrade state", e));
                Ok(Response::new(Resp {
                    diagnostics,
                    ..Default::default()
                }))
            }
        }
    }

    async fn plan_resource_change(
        &self,
        request: Request<tfplugin6::plan_resource_change::Request>,
    ) -> Result<Response<tfplugin6::plan_resource_change::Response>, Status> {
        use tfplugin6::plan_resource_change::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "PlanResourceChange");

        let (Some(ty), Some(block)) = (
            self.provider
                .resource_block(&req.type_name)
                .map(Block::cty_type),
            self.provider.resource_block(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.type_name),
                ..Default::default()
            }));
        };

        let prior = match decode_dynamic(&req.prior_state, &ty) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode prior state", e.to_string()),
                    ..Default::default()
                }))
            }
        };
        let mut proposed = match decode_dynamic(&req.proposed_new_state, &ty) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode proposed state", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        let mut config = match decode_dynamic(&req.config, &ty) {
            Ok(Value::Null) if !proposed.is_null() => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("plan request carries no config", ""),
                    ..Default::default()
                }))
            }
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode config", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        // A meta-backed handler exists only after ConfigureProvider, which precedes
        // planning in every real workflow.
        let handler = self.provider.resource_handler(&req.type_name);

        // Semantic-equality diff suppression: put a proposed value that is
        // semantically equal to prior back to the prior spelling, so the planner
        // sees no change. A no-op unless the model has quotient fields.
        if let Some(handler) = &handler {
            crate::normalize::keep_prior(&prior, &mut proposed, &handler.semantic_equality());
        }

        let mut plan = plan(&prior, proposed.clone(), &config, block.fields());

        // Author plan modification. A destroy has no planned object to adjust.
        let mut warnings: Diagnostics = Vec::new();
        let mut planned_private = req.prior_private;
        if let Some(handler) = handler.filter(|_| !plan.planned.is_null()) {
            let (outcome, outs) = self
                .run(
                    "modify_plan",
                    planned_private.clone(),
                    handler
                        .modify_plan(with_defaults(&prior, block.fields()), plan.planned.clone()),
                )
                .await;
            match outcome {
                Ok(mods) => {
                    if !mods.keep_prior.is_empty() {
                        keep_prior(&mods.keep_prior, &prior, &mut proposed, &mut config);
                        plan = crate::plan::plan(&prior, proposed, &config, block.fields());
                    }
                    apply_modifications(&mut plan, &mods);
                    warnings = outs.warnings;
                    if let Some(p) = outs.private_out {
                        planned_private = p;
                    }
                }
                Err(diags) => {
                    return Ok(Response::new(Resp {
                        diagnostics: diags_with_warnings(diags, outs),
                        ..Default::default()
                    }))
                }
            }
        }

        if let Some(path) = duplicate_set_element(&config, block.fields()) {
            let diag = Diag::error(
                format!("`{}` contains the same element twice", path.join(".")),
                "Two elements are equal once their defaults are filled in. Remove one.",
            );
            return Ok(Response::new(Resp {
                diagnostics: pb_diagnostics(vec![diag.at(path)]),
                ..Default::default()
            }));
        }

        let planned_identity = self
            .provider
            .resource_identity(&req.type_name)
            .and_then(|identity| known_identity_data(&plan.planned, identity));

        match encode_dynamic(&plan.planned, &ty) {
            Ok(dv) => Ok(Response::new(Resp {
                planned_state: Some(dv),
                requires_replace: plan.requires_replace,
                planned_private,
                diagnostics: pb_diagnostics(warnings),
                planned_identity,
                ..Default::default()
            })),
            Err(e) => {
                let mut diagnostics = pb_diagnostics(warnings);
                diagnostics.extend(error_diag("failed to encode planned state", e.to_string()));
                Ok(Response::new(Resp {
                    diagnostics,
                    ..Default::default()
                }))
            }
        }
    }

    async fn read_resource(
        &self,
        request: Request<tfplugin6::read_resource::Request>,
    ) -> Result<Response<tfplugin6::read_resource::Response>, Status> {
        use tfplugin6::read_resource::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "ReadResource");

        let (Some(ty), Some(block), Some(handler)) = (
            self.provider
                .resource_block(&req.type_name)
                .map(Block::cty_type),
            self.provider.resource_block(&req.type_name),
            self.provider.resource_handler(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.type_name),
                ..Default::default()
            }));
        };

        let current = match decode_dynamic(&req.current_state, &ty) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode current state", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        let limit = crate::timeouts::for_operation(&current, "read");
        let (outcome, outs) = self
            .run(
                "read resource",
                req.private.clone(),
                crate::timeouts::bounded(
                    "read",
                    limit,
                    handler.read(with_defaults(&current, block.fields())),
                ),
            )
            .await;
        let mut new_value = match outcome {
            Ok(Some(v)) => {
                // Null is how state spells a computed value that does not exist (yet),
                // but a refresh must not make Terraform forget one that does.
                let unknown = v.first_unknown();
                let kept = v.clone().unknowns_from(&current);
                let nulled = v.unknowns_to_null();
                if let Some(path) = unknown.filter(|_| kept != nulled) {
                    return Ok(Response::new(Resp {
                        diagnostics: pb_diagnostics(vec![left_unknown(path)]),
                        ..Default::default()
                    }));
                }
                nulled
            }
            Ok(None) => Value::Null, // resource is gone
            Err(diags) => {
                return Ok(Response::new(Resp {
                    diagnostics: diags_with_warnings(diags, outs),
                    ..Default::default()
                }))
            }
        };
        // Write-only inputs are never persisted: keep them null in refreshed
        // state even if a handler re-populated them.
        crate::write_only::strip(&mut new_value, block.fields());
        let new_identity = self
            .provider
            .resource_identity(&req.type_name)
            .and_then(|identity| known_identity_data(&new_value, identity));

        respond_state(
            &new_value,
            &ty,
            req.private,
            outs,
            |new_state, private, diagnostics| Resp {
                new_state,
                private,
                diagnostics,
                new_identity,
                ..Default::default()
            },
        )
    }

    async fn apply_resource_change(
        &self,
        request: Request<tfplugin6::apply_resource_change::Request>,
    ) -> Result<Response<tfplugin6::apply_resource_change::Response>, Status> {
        use tfplugin6::apply_resource_change::Response as Resp;
        let req = request.into_inner();

        let (Some(ty), Some(block), Some(handler)) = (
            self.provider
                .resource_block(&req.type_name)
                .map(Block::cty_type),
            self.provider.resource_block(&req.type_name),
            self.provider.resource_handler(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.type_name),
                ..Default::default()
            }));
        };

        let prior = match decode_dynamic(&req.prior_state, &ty) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode prior state", e.to_string()),
                    ..Default::default()
                }))
            }
        };
        let mut planned = match decode_dynamic(&req.planned_state, &ty) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode planned state", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        // Write-only inputs are null in the planned state; their real value
        // arrives in the apply-time config. Merge it into the planned value so a
        // create/update handler sees it (it is stripped back out of the result
        // before the new state is persisted).
        if crate::write_only::declared(block.fields()) && !planned.is_null() {
            let config = match decode_dynamic(&req.config, &ty) {
                Ok(v) => v,
                Err(e) => {
                    return Ok(Response::new(Resp {
                        diagnostics: error_diag("failed to decode config", e.to_string()),
                        ..Default::default()
                    }))
                }
            };
            crate::write_only::merge_from_config(&mut planned, &config, block.fields());
        }

        // State from before an attribute had its default still has to reach handlers.
        let prior_model = with_defaults(&prior, block.fields());
        // null planned => destroy; null prior => create; otherwise update.
        let action = if planned.is_null() {
            "delete"
        } else if prior.is_null() {
            "create"
        } else {
            "update"
        };
        tracing::debug!(type_name = %req.type_name, action, "ApplyResourceChange");
        let private_in = req.planned_private.clone();
        // A `timeouts {}` block bounds the operation: create/update read the deadline
        // from the planned state, delete from the prior state. `bounded` is a no-op
        // when no deadline is set.
        let limit_source = if planned.is_null() { &prior } else { &planned };
        let limit = crate::timeouts::for_operation(limit_source, action);
        let (outcome, outs): (Result<Value, Diagnostics>, CtxOutputs) = if planned.is_null() {
            self.run(
                "delete",
                private_in,
                crate::timeouts::bounded("delete", limit, async {
                    handler.delete(prior_model).await.map(|()| Value::Null)
                }),
            )
            .await
        } else if prior.is_null() {
            self.run(
                "create",
                private_in,
                crate::timeouts::bounded("create", limit, handler.create(planned)),
            )
            .await
        } else {
            self.run(
                "update",
                private_in,
                crate::timeouts::bounded("update", limit, handler.update(planned, prior_model)),
            )
            .await
        };

        // The state to record, plus what went wrong. A failure still records state:
        // whatever the handler checkpointed, else the prior one. Dropping it would
        // make Terraform forget an object that exists.
        let (mut new_state, mut diags) = match outcome {
            Ok(value) => match value.first_unknown() {
                None => (value, Vec::new()),
                Some(path) => {
                    let known = outs.checkpoint.unwrap_or(prior);
                    (value.unknowns_from(&known), vec![left_unknown(path)])
                }
            },
            Err(diags) => (outs.checkpoint.unwrap_or(prior), diags),
        };
        diags.extend(outs.warnings);
        crate::write_only::strip(&mut new_state, block.fields());
        let new_identity = self
            .provider
            .resource_identity(&req.type_name)
            .and_then(|identity| known_identity_data(&new_state, identity));
        let mut diagnostics = pb_diagnostics(diags);
        let new_state = encode_dynamic(&new_state, &ty)
            .map_err(|e| {
                diagnostics.extend(error_diag("failed to encode new state", e.to_string()))
            })
            .ok();
        Ok(Response::new(Resp {
            new_state,
            private: outs.private_out.unwrap_or(req.planned_private),
            diagnostics,
            new_identity,
            ..Default::default()
        }))
    }

    async fn read_data_source(
        &self,
        request: Request<tfplugin6::read_data_source::Request>,
    ) -> Result<Response<tfplugin6::read_data_source::Response>, Status> {
        use tfplugin6::read_data_source::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "ReadDataSource");

        let (Some(block), Some(handler)) = (
            self.provider.data_source_block(&req.type_name),
            self.provider.data_source_handler(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_data_source(&req.type_name),
                ..Default::default()
            }));
        };

        let ty = block.cty_type();
        let config = match decode_config(&req.config, block) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode data source config", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        let (outcome, outs) = self
            .run("read data source", Vec::new(), handler.read(config))
            .await;
        match outcome {
            Ok(state) => match encode_complete(&state, &ty) {
                Ok(dv) => Ok(Response::new(Resp {
                    state: Some(dv),
                    diagnostics: pb_diagnostics(outs.warnings),
                    ..Default::default()
                })),
                Err(e) => {
                    let mut diagnostics = pb_diagnostics(outs.warnings);
                    diagnostics.extend(e);
                    Ok(Response::new(Resp {
                        diagnostics,
                        ..Default::default()
                    }))
                }
            },
            Err(diags) => Ok(Response::new(Resp {
                diagnostics: diags_with_warnings(diags, outs),
                ..Default::default()
            })),
        }
    }

    // --- Ephemeral resources -----------------------------------------------

    async fn validate_ephemeral_resource_config(
        &self,
        request: Request<tfplugin6::validate_ephemeral_resource_config::Request>,
    ) -> Result<Response<tfplugin6::validate_ephemeral_resource_config::Response>, Status> {
        use tfplugin6::validate_ephemeral_resource_config::Response as Resp;
        let req = request.into_inner();
        let name = req.type_name;

        let Some(block) = self.provider.ephemeral_block(&name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_ephemeral(&name),
            }));
        };
        let diagnostics = match decode_config(&req.config, block) {
            Ok(config) => {
                self.validate(Kind::Ephemeral, &name, config, |config| {
                    let handler = self.provider.ephemeral_handler(&name)?;
                    Some(Box::pin(async move { handler.validate(config).await }))
                })
                .await
            }
            Err(e) => error_diag("failed to decode config", e.to_string()),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    async fn open_ephemeral_resource(
        &self,
        request: Request<tfplugin6::open_ephemeral_resource::Request>,
    ) -> Result<Response<tfplugin6::open_ephemeral_resource::Response>, Status> {
        use tfplugin6::open_ephemeral_resource::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "OpenEphemeralResource");

        let (Some(block), Some(handler)) = (
            self.provider.ephemeral_block(&req.type_name),
            self.provider.ephemeral_handler(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_ephemeral(&req.type_name),
                ..Default::default()
            }));
        };

        let ty = block.cty_type();
        let mut config = match decode_config(&req.config, block) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode ephemeral config", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        // What `open` must produce, spelled as in a planned resource.
        mark_computed_unknown(&mut config, block.fields());

        // Open starts fresh — there is no prior private state.
        let (outcome, outs) = self
            .run("open ephemeral resource", Vec::new(), handler.open(config))
            .await;
        let renew_at = outs.renew_at.map(to_timestamp);
        let failure = match outcome.map(|result| encode_complete(&result, &ty)) {
            Ok(Ok(result)) => {
                return Ok(Response::new(Resp {
                    result: Some(result),
                    private: outs.private_out,
                    renew_at,
                    diagnostics: pb_diagnostics(outs.warnings),
                    ..Default::default()
                }))
            }
            Ok(Err(rejected)) => rejected,
            Err(diags) => pb_diagnostics(diags),
        };
        let mut diagnostics = failure;
        diagnostics.extend(pb_diagnostics(outs.warnings));
        // Terraform only closes what it saw open. A handle means there is something to
        // release, so do that here.
        if let Some(private) = outs.private_out {
            let (closed, outs) = self
                .run("close ephemeral resource", private, handler.close())
                .await;
            diagnostics.extend(diags_with_warnings(closed.err().unwrap_or_default(), outs));
        }
        Ok(Response::new(Resp {
            diagnostics,
            ..Default::default()
        }))
    }

    async fn renew_ephemeral_resource(
        &self,
        request: Request<tfplugin6::renew_ephemeral_resource::Request>,
    ) -> Result<Response<tfplugin6::renew_ephemeral_resource::Response>, Status> {
        use tfplugin6::renew_ephemeral_resource::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "RenewEphemeralResource");

        let Some(handler) = self.provider.ephemeral_handler(&req.type_name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_ephemeral(&req.type_name),
                ..Default::default()
            }));
        };

        // Renew receives only the private bytes (no config, no result).
        let incoming = req.private.clone().unwrap_or_default();
        let (outcome, outs) = self
            .run("renew ephemeral resource", incoming, handler.renew())
            .await;
        let renew_at = outs.renew_at.map(to_timestamp);
        match outcome {
            // A handler that didn't rewrite private state keeps the incoming bytes,
            // so the next renew/close still has the handle.
            Ok(()) => Ok(Response::new(Resp {
                private: outs.private_out.or(req.private),
                renew_at,
                diagnostics: pb_diagnostics(outs.warnings),
            })),
            Err(diags) => Ok(Response::new(Resp {
                diagnostics: diags_with_warnings(diags, outs),
                ..Default::default()
            })),
        }
    }

    async fn close_ephemeral_resource(
        &self,
        request: Request<tfplugin6::close_ephemeral_resource::Request>,
    ) -> Result<Response<tfplugin6::close_ephemeral_resource::Response>, Status> {
        use tfplugin6::close_ephemeral_resource::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "CloseEphemeralResource");

        let Some(handler) = self.provider.ephemeral_handler(&req.type_name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_ephemeral(&req.type_name),
            }));
        };

        let incoming = req.private.unwrap_or_default();
        let (outcome, outs) = self
            .run("close ephemeral resource", incoming, handler.close())
            .await;
        let diagnostics = match outcome {
            Ok(()) => pb_diagnostics(outs.warnings),
            Err(diags) => diags_with_warnings(diags, outs),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    async fn import_resource_state(
        &self,
        request: Request<tfplugin6::import_resource_state::Request>,
    ) -> Result<Response<tfplugin6::import_resource_state::Response>, Status> {
        use tfplugin6::import_resource_state::{ImportedResource, Response as Resp};
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, id = %req.id, "ImportResourceState");

        let (Some(block), Some(handler)) = (
            self.provider.resource_block(&req.type_name),
            self.provider.resource_handler(&req.type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.type_name),
                ..Default::default()
            }));
        };
        let ty = block.cty_type();

        // The provider produces the imported state from the ID; Terraform then
        // refreshes it with ReadResource.
        let (outcome, outs) = self
            .run("import resource state", Vec::new(), handler.import(req.id))
            .await;
        match outcome {
            // Computed fields the handler left unknown are filled by the refresh.
            Ok(state) => match encode_dynamic(&persistable(state.clone(), block), &ty) {
                Ok(dv) => {
                    let identity = self
                        .provider
                        .resource_identity(&req.type_name)
                        .and_then(|identity| known_identity_data(&state, identity));
                    Ok(Response::new(Resp {
                        imported_resources: vec![ImportedResource {
                            type_name: req.type_name,
                            state: Some(dv),
                            identity,
                            private: outs.private_out.unwrap_or_default(),
                        }],
                        diagnostics: pb_diagnostics(outs.warnings),
                        ..Default::default()
                    }))
                }
                Err(e) => {
                    let mut diagnostics = pb_diagnostics(outs.warnings);
                    diagnostics
                        .extend(error_diag("failed to encode imported state", e.to_string()));
                    Ok(Response::new(Resp {
                        diagnostics,
                        ..Default::default()
                    }))
                }
            },
            Err(diags) => Ok(Response::new(Resp {
                diagnostics: diags_with_warnings(diags, outs),
                ..Default::default()
            })),
        }
    }

    async fn move_resource_state(
        &self,
        request: Request<tfplugin6::move_resource_state::Request>,
    ) -> Result<Response<tfplugin6::move_resource_state::Response>, Status> {
        use tfplugin6::move_resource_state::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(
            source = %req.source_type_name,
            target = %req.target_type_name,
            "MoveResourceState"
        );

        let (Some(block), Some(handler)) = (
            self.provider.resource_block(&req.target_type_name),
            self.provider.resource_handler(&req.target_type_name),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.target_type_name),
                ..Default::default()
            }));
        };
        let ty = block.cty_type();

        // The source state is the *source* resource's raw stored state as cty
        // JSON; its schema may be foreign, so decode it untyped (as upgrade does).
        let raw = match req.source_state.as_ref() {
            Some(raw) if !raw.json.is_empty() => raw.json.as_slice(),
            _ => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag(
                        "missing source state",
                        "MoveResourceState requires JSON source state",
                    ),
                    ..Default::default()
                }))
            }
        };
        let json: facet_value::Value = match facet_json::from_slice(raw) {
            Ok(j) => j,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to parse source state", e.to_string()),
                    ..Default::default()
                }))
            }
        };
        let source_state = match decode_json_value(&json) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to read source state", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        let (outcome, outs) = self
            .run(
                "move resource state",
                req.source_private.clone(),
                handler.move_state(req.source_type_name.clone(), source_state),
            )
            .await;
        match outcome {
            Ok(target) => match encode_dynamic(&persistable(target, block), &ty) {
                Ok(dv) => Ok(Response::new(Resp {
                    target_state: Some(dv),
                    target_private: outs.private_out.unwrap_or(req.source_private),
                    diagnostics: pb_diagnostics(outs.warnings),
                    ..Default::default()
                })),
                Err(e) => Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to encode moved state", e.to_string()),
                    ..Default::default()
                })),
            },
            Err(diags) => Ok(Response::new(Resp {
                diagnostics: diags_with_warnings(diags, outs),
                ..Default::default()
            })),
        }
    }

    async fn get_resource_identity_schemas(
        &self,
        _request: Request<tfplugin6::get_resource_identity_schemas::Request>,
    ) -> Result<Response<tfplugin6::get_resource_identity_schemas::Response>, Status> {
        tracing::debug!("GetResourceIdentitySchemas");
        Ok(Response::new(emit_identity_schemas(self.provider.schema())))
    }

    async fn upgrade_resource_identity(
        &self,
        request: Request<tfplugin6::upgrade_resource_identity::Request>,
    ) -> Result<Response<tfplugin6::upgrade_resource_identity::Response>, Status> {
        use tfplugin6::upgrade_resource_identity::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "UpgradeResourceIdentity");

        let Some(identity) = self.provider.resource_identity(&req.type_name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_resource(&req.type_name),
                ..Default::default()
            }));
        };

        // Stored identity arrives as raw JSON. There is no author migration hook
        // (identity stays at version 0), so this is a passthrough: decode the
        // stored identity untyped and re-encode it under the current identity
        // type.
        let raw = match req.raw_identity.as_ref() {
            Some(raw) if !raw.json.is_empty() => raw.json.as_slice(),
            _ => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag(
                        "missing identity",
                        "UpgradeResourceIdentity requires JSON identity",
                    ),
                    ..Default::default()
                }))
            }
        };
        let json: facet_value::Value = match facet_json::from_slice(raw) {
            Ok(j) => j,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to parse stored identity", e.to_string()),
                    ..Default::default()
                }))
            }
        };
        let value = match decode_json_value(&json) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to read stored identity", e.to_string()),
                    ..Default::default()
                }))
            }
        };

        match known_identity_data(&value, identity) {
            Some(data) => Ok(Response::new(Resp {
                upgraded_identity: Some(data),
                diagnostics: Vec::new(),
            })),
            None => Ok(Response::new(Resp {
                diagnostics: error_diag(
                    "invalid stored identity",
                    "the stored identity is missing one or more attributes",
                ),
                ..Default::default()
            })),
        }
    }

    unimplemented_unary! {
        generate_resource_config => generate_resource_config,
    }

    async fn validate_action_config(
        &self,
        request: Request<tfplugin6::validate_action_config::Request>,
    ) -> Result<Response<tfplugin6::validate_action_config::Response>, Status> {
        use tfplugin6::validate_action_config::Response as Resp;
        let req = request.into_inner();
        let name = req.type_name;

        let Some(block) = self.provider.action_block(&name) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_action(&name),
            }));
        };
        let diagnostics = match decode_config(&req.config, block) {
            Ok(config) => {
                self.validate(Kind::Action, &name, config, |config| {
                    let handler = self.provider.action_handler(&name)?;
                    Some(Box::pin(async move { handler.validate(config).await }))
                })
                .await
            }
            Err(e) => error_diag("failed to decode config", e.to_string()),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    async fn plan_action(
        &self,
        request: Request<tfplugin6::plan_action::Request>,
    ) -> Result<Response<tfplugin6::plan_action::Response>, Status> {
        use tfplugin6::plan_action::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(action_type = %req.action_type, "PlanAction");

        let (Some(block), Some(handler)) = (
            self.provider.action_block(&req.action_type),
            self.provider.action_handler(&req.action_type),
        ) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_action(&req.action_type),
                ..Default::default()
            }));
        };
        let config = match decode_config(&req.config, block) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode action config", e.to_string()),
                    ..Default::default()
                }))
            }
        };
        let (outcome, outs) = self
            .run("plan action", Vec::new(), handler.plan(config))
            .await;
        let diagnostics = match outcome {
            Ok(()) => diags_with_warnings(Vec::new(), outs),
            Err(diags) => diags_with_warnings(diags, outs),
        };
        Ok(Response::new(Resp {
            diagnostics,
            ..Default::default()
        }))
    }

    async fn validate_list_resource_config(
        &self,
        request: Request<tfplugin6::validate_list_resource_config::Request>,
    ) -> Result<Response<tfplugin6::validate_list_resource_config::Response>, Status> {
        use tfplugin6::validate_list_resource_config::Response as Resp;
        let req = request.into_inner();
        let name = req.type_name;

        let Some(block) = self.provider.list_resource_schema(&name).map(|l| &l.config) else {
            return Ok(Response::new(Resp {
                diagnostics: unknown_list_resource(&name),
            }));
        };
        let diagnostics = match decode_config(&req.config, block) {
            Ok(config) => {
                self.validate(Kind::ListResource, &name, config, |config| {
                    let handler = self.provider.list_resource_handler(&name)?;
                    Some(Box::pin(async move { handler.validate(config).await }))
                })
                .await
            }
            Err(e) => error_diag("failed to decode config", e.to_string()),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    // --- Provider-defined functions ----------------------------------------

    async fn get_functions(
        &self,
        _request: Request<tfplugin6::get_functions::Request>,
    ) -> Result<Response<tfplugin6::get_functions::Response>, Status> {
        tracing::debug!("GetFunctions");
        Ok(Response::new(tfplugin6::get_functions::Response {
            functions: emit_functions(self.provider.schema()),
            diagnostics: Vec::new(),
        }))
    }

    async fn call_function(
        &self,
        request: Request<tfplugin6::call_function::Request>,
    ) -> Result<Response<tfplugin6::call_function::Response>, Status> {
        use futures_util::future::FutureExt;
        use tfplugin6::call_function::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(name = %req.name, "CallFunction");

        // Build a `CallFunction` error response (optionally pointed at an argument).
        let err = |text: String, argument: Option<i64>| {
            Ok(Response::new(Resp {
                result: None,
                error: Some(tfplugin6::FunctionError {
                    text,
                    function_argument: argument,
                }),
            }))
        };

        let Some(signature) = self
            .provider
            .schema()
            .functions
            .iter()
            .find(|f| f.name == req.name)
            .cloned()
        else {
            return err(
                format!("function {:?} is not defined by this provider", req.name),
                None,
            );
        };
        let Some(handler) = self.provider.function_handler(&req.name) else {
            return err(format!("function {:?} has no handler", req.name), None);
        };

        // Decode each positional argument with its parameter's `cty` type. Any
        // arguments past the fixed parameters are variadic and share the variadic
        // parameter's type; without a variadic parameter, extra arguments error.
        let mut args = Vec::with_capacity(req.arguments.len());
        for (i, dv) in req.arguments.iter().enumerate() {
            let Some(param) = signature.parameters.get(i).or(signature.variadic.as_ref()) else {
                return err(
                    format!(
                        "function {:?} received more arguments than parameters",
                        req.name
                    ),
                    Some(i as i64),
                );
            };
            match decode_argument(dv, &param.ty) {
                Ok(v) => args.push(v),
                Err(e) => {
                    return err(
                        format!("failed to decode argument {i}: {e}"),
                        Some(i as i64),
                    )
                }
            }
        }

        // Functions are pure, but still contain a panic as an error rather than
        // tearing down the plugin process.
        match std::panic::AssertUnwindSafe(handler.call(args))
            .catch_unwind()
            .await
        {
            Ok(Ok(result)) => match encode_dynamic(&result, &signature.return_type) {
                Ok(dv) => Ok(Response::new(Resp {
                    result: Some(dv),
                    error: None,
                })),
                Err(e) => err(format!("failed to encode result: {e}"), None),
            },
            Ok(Err(fe)) => err(fe.text, fe.argument),
            Err(payload) => err(
                format!(
                    "the {:?} function panicked: {}",
                    req.name,
                    panic_message(payload)
                ),
                None,
            ),
        }
    }

    async fn stop_provider(
        &self,
        _request: Request<tfplugin6::stop_provider::Request>,
    ) -> Result<Response<tfplugin6::stop_provider::Response>, Status> {
        tracing::debug!("StopProvider");
        // Trip the shared token; in-flight handlers scoped under it (via `guard`)
        // can observe cancellation through `current_cancellation`. Acknowledge
        // with an empty error (success).
        self.cancel.cancel();
        Ok(Response::new(Default::default()))
    }

    // --- State stores ------------------------------------------------------

    async fn validate_state_store_config(
        &self,
        request: Request<tfplugin6::validate_state_store::Request>,
    ) -> Result<Response<tfplugin6::validate_state_store::Response>, Status> {
        use tfplugin6::validate_state_store::Response as Resp;
        let req = request.into_inner();
        let name = req.type_name;

        let Some(block) = self.provider.state_store_block(&name) else {
            return Ok(Response::new(Resp {
                diagnostics: self.state_store_unavailable(&name),
            }));
        };
        let diagnostics = match decode_config(&req.config, block) {
            Ok(config) => {
                self.validate(Kind::StateStore, &name, config, |config| {
                    let handler = self.provider.state_store_handler(&name)?;
                    Some(Box::pin(async move { handler.validate(config).await }))
                })
                .await
            }
            Err(e) => error_diag("failed to decode config", e.to_string()),
        };
        Ok(Response::new(Resp { diagnostics }))
    }

    async fn configure_state_store(
        &self,
        request: Request<tfplugin6::configure_state_store::Request>,
    ) -> Result<Response<tfplugin6::configure_state_store::Response>, Status> {
        use tfplugin6::configure_state_store::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "ConfigureStateStore");

        let Some(block) = self.provider.state_store_block(&req.type_name) else {
            return Ok(Response::new(Resp {
                diagnostics: self.state_store_unavailable(&req.type_name),
                capabilities: None,
            }));
        };
        let Some(handler) = self.provider.state_store_handler(&req.type_name) else {
            return Ok(Response::new(Resp {
                diagnostics: self.state_store_unavailable(&req.type_name),
                capabilities: None,
            }));
        };
        let config = match decode_config(&req.config, block) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(Resp {
                    diagnostics: error_diag("failed to decode state store config", e.to_string()),
                    capabilities: None,
                }))
            }
        };

        let (res, outs) = self
            .run(
                "configure state store",
                Vec::new(),
                handler.configure(config),
            )
            .await;
        match res {
            Ok(backend) => {
                // Negotiate the transfer chunk size: honor the host's suggestion
                // when positive, else fall back to our default.
                let suggested = req
                    .capabilities
                    .map(|c| c.chunk_size)
                    .filter(|&c| c > 0)
                    .unwrap_or(DEFAULT_STATE_CHUNK_SIZE);
                self.state_backends.write().await.insert(
                    req.type_name.clone(),
                    ConfiguredBackend {
                        backend,
                        chunk_size: suggested as usize,
                    },
                );
                Ok(Response::new(Resp {
                    diagnostics: pb_diagnostics(outs.warnings),
                    capabilities: Some(tfplugin6::StateStoreServerCapabilities {
                        chunk_size: suggested,
                    }),
                }))
            }
            Err(diags) => Ok(Response::new(Resp {
                diagnostics: diags_with_warnings(diags, outs),
                capabilities: None,
            })),
        }
    }

    async fn lock_state(
        &self,
        request: Request<tfplugin6::lock_state::Request>,
    ) -> Result<Response<tfplugin6::lock_state::Response>, Status> {
        use tfplugin6::lock_state::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, state_id = %req.state_id, "LockState");

        let Some((backend, _)) = self.state_backend(&req.type_name).await else {
            return Ok(Response::new(Resp {
                lock_id: String::new(),
                diagnostics: self.state_store_unavailable(&req.type_name),
            }));
        };
        let (res, outs) = self
            .run(
                "lock state",
                Vec::new(),
                backend.lock(req.state_id, req.operation),
            )
            .await;
        match res {
            Ok(lock_id) => Ok(Response::new(Resp {
                lock_id,
                diagnostics: pb_diagnostics(outs.warnings),
            })),
            Err(diags) => Ok(Response::new(Resp {
                lock_id: String::new(),
                diagnostics: diags_with_warnings(diags, outs),
            })),
        }
    }

    async fn unlock_state(
        &self,
        request: Request<tfplugin6::unlock_state::Request>,
    ) -> Result<Response<tfplugin6::unlock_state::Response>, Status> {
        use tfplugin6::unlock_state::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, state_id = %req.state_id, "UnlockState");

        let Some((backend, _)) = self.state_backend(&req.type_name).await else {
            return Ok(Response::new(Resp {
                diagnostics: self.state_store_unavailable(&req.type_name),
            }));
        };
        let (res, outs) = self
            .run(
                "unlock state",
                Vec::new(),
                backend.unlock(req.state_id, req.lock_id),
            )
            .await;
        Ok(Response::new(Resp {
            diagnostics: match res {
                Ok(()) => pb_diagnostics(outs.warnings),
                Err(diags) => diags_with_warnings(diags, outs),
            },
        }))
    }

    async fn get_states(
        &self,
        request: Request<tfplugin6::get_states::Request>,
    ) -> Result<Response<tfplugin6::get_states::Response>, Status> {
        use tfplugin6::get_states::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "GetStates");

        let Some((backend, _)) = self.state_backend(&req.type_name).await else {
            return Ok(Response::new(Resp {
                state_id: Vec::new(),
                diagnostics: self.state_store_unavailable(&req.type_name),
            }));
        };
        let (res, outs) = self.run("get states", Vec::new(), backend.states()).await;
        match res {
            Ok(state_id) => Ok(Response::new(Resp {
                state_id,
                diagnostics: pb_diagnostics(outs.warnings),
            })),
            Err(diags) => Ok(Response::new(Resp {
                state_id: Vec::new(),
                diagnostics: diags_with_warnings(diags, outs),
            })),
        }
    }

    async fn delete_state(
        &self,
        request: Request<tfplugin6::delete_state::Request>,
    ) -> Result<Response<tfplugin6::delete_state::Response>, Status> {
        use tfplugin6::delete_state::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, state_id = %req.state_id, "DeleteState");

        let Some((backend, _)) = self.state_backend(&req.type_name).await else {
            return Ok(Response::new(Resp {
                diagnostics: self.state_store_unavailable(&req.type_name),
            }));
        };
        let (res, outs) = self
            .run(
                "delete state",
                Vec::new(),
                backend.delete_state(req.state_id),
            )
            .await;
        Ok(Response::new(Resp {
            diagnostics: match res {
                Ok(()) => pb_diagnostics(outs.warnings),
                Err(diags) => diags_with_warnings(diags, outs),
            },
        }))
    }

    // Client-streaming request, unary response — does not fit the macro shape.
    // The body lives in [`write_state_stream`](Self::write_state_stream) so it can
    // be driven by a plain stream in tests (a `tonic::Streaming` cannot be hand
    // constructed).
    async fn write_state_bytes(
        &self,
        request: Request<tonic::Streaming<tfplugin6::write_state_bytes::RequestChunk>>,
    ) -> Result<Response<tfplugin6::write_state_bytes::Response>, Status> {
        let resp = self.write_state_stream(request.into_inner()).await;
        Ok(Response::new(resp))
    }

    type ListResourceStream = BoxStream<tfplugin6::list_resource::Event>;
    async fn list_resource(
        &self,
        request: Request<tfplugin6::list_resource::Request>,
    ) -> Result<Response<Self::ListResourceStream>, Status> {
        use tfplugin6::list_resource::Event;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, "ListResource");

        let (Some(schema), Some(handler)) = (
            self.provider.list_resource_schema(&req.type_name),
            self.provider.list_resource_handler(&req.type_name),
        ) else {
            return Ok(Response::new(event_stream(vec![Event {
                diagnostic: unknown_list_resource(&req.type_name),
                ..Default::default()
            }])));
        };

        // Extract everything owned before re-borrowing `self` for dispatch.
        let config_block = &schema.config;
        let identity = schema.identity.clone();
        let object_type = schema.object_type.clone();
        let include_object = req.include_resource_object;
        let limit = req.limit;

        let config = match decode_config(&req.config, config_block) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(event_stream(vec![Event {
                    diagnostic: error_diag("failed to decode list config", e.to_string()),
                    ..Default::default()
                }])))
            }
        };

        let (outcome, outs) = self
            .run("list resource", Vec::new(), handler.list(config))
            .await;

        let mut events: Vec<Event> = Vec::new();
        match outcome {
            Ok(mut items) => {
                for item in &mut items {
                    let object = std::mem::replace(&mut item.object, Value::Null);
                    item.object = object.unknowns_to_null();
                    if let Some(block) = self.provider.resource_block(&req.type_name) {
                        crate::write_only::strip(&mut item.object, block.fields());
                    }
                }
                // Honor the host's result cap (`limit <= 0` means unbounded).
                if limit > 0 && items.len() as i64 > limit {
                    items.truncate(limit as usize);
                }
                for item in items {
                    let identity_data = known_identity_data(&item.object, &identity);
                    let mut diagnostic = if identity_data.is_none() {
                        error_diag(
                            "list result is missing identity data",
                            format!(
                                "the listed instance \"{}\" did not yield all identity attributes",
                                item.display_name
                            ),
                        )
                    } else {
                        Vec::new()
                    };
                    let resource_object = if include_object {
                        match encode_dynamic(&item.object, &object_type) {
                            Ok(dv) => Some(dv),
                            Err(e) => {
                                diagnostic.extend(error_diag(
                                    "failed to encode list resource object",
                                    e.to_string(),
                                ));
                                None
                            }
                        }
                    } else {
                        None
                    };
                    events.push(Event {
                        identity: identity_data,
                        display_name: item.display_name,
                        resource_object,
                        diagnostic,
                    });
                }
                // Surface success-path warnings as a trailing diagnostic-only event.
                if !outs.warnings.is_empty() {
                    events.push(Event {
                        diagnostic: pb_diagnostics(outs.warnings),
                        ..Default::default()
                    });
                }
            }
            Err(diags) => events.push(Event {
                diagnostic: diags_with_warnings(diags, outs),
                ..Default::default()
            }),
        }

        Ok(Response::new(event_stream(events)))
    }

    type ReadStateBytesStream = BoxStream<tfplugin6::read_state_bytes::Response>;
    async fn read_state_bytes(
        &self,
        request: Request<tfplugin6::read_state_bytes::Request>,
    ) -> Result<Response<Self::ReadStateBytesStream>, Status> {
        use tfplugin6::read_state_bytes::Response as Resp;
        let req = request.into_inner();
        tracing::debug!(type_name = %req.type_name, state_id = %req.state_id, "ReadStateBytes");

        let Some((backend, chunk_size)) = self.state_backend(&req.type_name).await else {
            return Ok(Response::new(read_state_stream(vec![Resp {
                diagnostics: self.state_store_unavailable(&req.type_name),
                ..Default::default()
            }])));
        };
        let (res, outs) = self
            .run("read state", Vec::new(), backend.read_state(req.state_id))
            .await;
        let responses = match res {
            Ok(bytes) => {
                let mut responses = chunk_state(&bytes, chunk_size);
                // Surface success-path warnings as a trailing diagnostic-only chunk.
                if !outs.warnings.is_empty() {
                    responses.push(Resp {
                        diagnostics: pb_diagnostics(outs.warnings),
                        ..Default::default()
                    });
                }
                responses
            }
            Err(diags) => vec![Resp {
                diagnostics: diags_with_warnings(diags, outs),
                ..Default::default()
            }],
        };
        Ok(Response::new(read_state_stream(responses)))
    }

    type InvokeActionStream = BoxStream<tfplugin6::invoke_action::Event>;
    async fn invoke_action(
        &self,
        request: Request<tfplugin6::invoke_action::Request>,
    ) -> Result<Response<Self::InvokeActionStream>, Status> {
        use tfplugin6::invoke_action::event::{Completed, Progress, Type};
        use tfplugin6::invoke_action::Event;
        let req = request.into_inner();
        tracing::debug!(action_type = %req.action_type, "InvokeAction");

        let completed = |diagnostics| Event {
            r#type: Some(Type::Completed(Completed { diagnostics })),
        };

        let (Some(block), Some(handler)) = (
            self.provider.action_block(&req.action_type),
            self.provider.action_handler(&req.action_type),
        ) else {
            return Ok(Response::new(invoke_event_stream(vec![completed(
                unknown_action(&req.action_type),
            )])));
        };
        let config = match decode_config(&req.config, block) {
            Ok(v) => v,
            Err(e) => {
                return Ok(Response::new(invoke_event_stream(vec![completed(
                    error_diag("failed to decode action config", e.to_string()),
                )])))
            }
        };

        let (outcome, outs) = self
            .run("invoke action", Vec::new(), handler.invoke(config))
            .await;

        // Progress messages emitted via `ctx.progress(...)` stream first, then a
        // terminal Completed event carrying any error/warning diagnostics. (The
        // handler runs to completion before events are sent — the same
        // materialize-then-stream trade-off list resources make.)
        let mut events: Vec<Event> = outs
            .progress
            .iter()
            .map(|message| Event {
                r#type: Some(Type::Progress(Progress {
                    message: message.clone(),
                })),
            })
            .collect();
        let diagnostics = match outcome {
            Ok(()) => pb_diagnostics(outs.warnings),
            Err(diags) => diags_with_warnings(diags, outs),
        };
        events.push(completed(diagnostics));

        Ok(Response::new(invoke_event_stream(events)))
    }
}

/// Box a materialized vector of `InvokeAction` events into the server-streaming
/// response (progress events followed by a terminal Completed event).
fn invoke_event_stream(
    events: Vec<tfplugin6::invoke_action::Event>,
) -> BoxStream<tfplugin6::invoke_action::Event> {
    use futures_util::stream::StreamExt;
    futures_util::stream::iter(events.into_iter().map(Ok)).boxed()
}

/// The diagnostics for an `InvokeAction`/`PlanAction` against an unregistered
/// action type.
fn unknown_action(type_name: &str) -> Vec<tfplugin6::Diagnostic> {
    error_diag(
        "unknown action type",
        format!("the provider has no action named \"{type_name}\""),
    )
}

/// Best-effort extraction of a panic message from its boxed payload. Takes the
/// `Box` by value: passing `&box` would erase the `Box` itself as the `Any`
/// value (downcast always failing) rather than its `&str`/`String` contents.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

/// Decode a `DynamicValue` (msgpack, or JSON fallback) under `ty`; absent/empty
/// decodes to [`Value::Null`].
fn decode_dynamic(dv: &Option<tfplugin6::DynamicValue>, ty: &Type) -> Result<Value, CodecError> {
    match dv {
        Some(d) => decode_argument(d, ty),
        None => Ok(Value::Null),
    }
}

/// Decode a present `DynamicValue` (msgpack, else cty JSON, else null) under `ty`.
fn decode_argument(dv: &tfplugin6::DynamicValue, ty: &Type) -> Result<Value, CodecError> {
    if !dv.msgpack.is_empty() {
        decode_msgpack(&dv.msgpack, ty)
    } else if !dv.json.is_empty() {
        let json: facet_value::Value =
            facet_json::from_slice(&dv.json).map_err(|e| CodecError::Decode(e.to_string()))?;
        decode_json(&json, ty)
    } else {
        Ok(Value::Null)
    }
}

/// Decode a configuration block and fill in its declared defaults.
fn decode_config(dv: &Option<tfplugin6::DynamicValue>, block: &Block) -> Result<Value, CodecError> {
    let config = match decode_dynamic(dv, &block.cty_type())? {
        // A block without any settings is an empty block, not a null.
        Value::Null => Value::Object(Default::default()),
        config => config,
    };
    Ok(with_defaults(&config, block.fields()))
}

/// A handler's state in the form Terraform stores: null for what has no value (yet)
/// and for write-only inputs.
fn persistable(state: Value, block: &Block) -> Value {
    let mut state = state.unknowns_to_null();
    crate::write_only::strip(&mut state, block.fields());
    state
}

/// Encode a handler's result, which must not contain unknowns any more.
fn encode_complete(
    value: &Value,
    ty: &Type,
) -> Result<tfplugin6::DynamicValue, Vec<tfplugin6::Diagnostic>> {
    match value.first_unknown() {
        Some(path) => Err(pb_diagnostics(vec![left_unknown(path)])),
        None => encode_dynamic(value, ty)
            .map_err(|e| error_diag("failed to encode handler result", e.to_string())),
    }
}

/// The handler returned without producing a computed value.
fn left_unknown(path: Vec<String>) -> Diag {
    Diag::error(
        format!("the provider did not set `{}`", path.join(".")),
        "The handler returned while this computed attribute was still unknown. This is a \
         bug in the provider.",
    )
    .at(path)
}

/// Encode a [`Value`] into a msgpack `DynamicValue` under `ty`.
fn encode_dynamic(value: &Value, ty: &Type) -> Result<tfplugin6::DynamicValue, CodecError> {
    Ok(tfplugin6::DynamicValue {
        msgpack: encode_msgpack(value, ty)?,
        json: Vec::new(),
    })
}

/// Encode `value` and build a state response via `build`, folding in the
/// handler's context outputs: success-path warnings ride along as diagnostics,
/// and any new private state overrides the incoming `private`. Encode errors
/// surface as diagnostics.
fn respond_state<R>(
    value: &Value,
    ty: &Type,
    private: Vec<u8>,
    outs: CtxOutputs,
    build: impl FnOnce(Option<tfplugin6::DynamicValue>, Vec<u8>, Vec<tfplugin6::Diagnostic>) -> R,
) -> Result<Response<R>, Status> {
    let CtxOutputs {
        warnings,
        private_out,
        ..
    } = outs;
    let private = private_out.unwrap_or(private);
    let mut diagnostics = pb_diagnostics(warnings);
    match encode_dynamic(value, ty) {
        Ok(dv) => Ok(Response::new(build(Some(dv), private, diagnostics))),
        Err(e) => {
            diagnostics.extend(error_diag("failed to encode state", e.to_string()));
            Ok(Response::new(build(None, private, diagnostics)))
        }
    }
}

/// Project a resource's identity out of its state, encoded as
/// [`ResourceIdentityData`](tfplugin6::ResourceIdentityData). Returns `None`
/// unless **every** identity attribute is present and fully known — an unknown or
/// null identity value (e.g. a computed key during plan-on-create) is left
/// unset, mirroring how computed attributes are omitted until apply.
fn known_identity_data(
    state: &Value,
    identity: &terraform_ir::IdentitySchema,
) -> Option<tfplugin6::ResourceIdentityData> {
    let Value::Object(fields) = state else {
        return None;
    };
    let mut data = std::collections::BTreeMap::new();
    let mut attrs = Vec::new();
    for attr in &identity.attributes {
        let value = fields.get(&attr.name)?;
        if value.is_unknown() || value.is_null() {
            return None;
        }
        data.insert(attr.name.clone(), value.clone());
        attrs.push(terraform_value::ObjectAttr {
            name: attr.name.clone(),
            ty: attr.ty.clone(),
            optional: false,
        });
    }
    let dv = encode_dynamic(&Value::Object(data), &Type::Object(attrs)).ok()?;
    Some(tfplugin6::ResourceIdentityData {
        identity_data: Some(dv),
    })
}

/// Merge handler error diagnostics with the context's success-path warnings into
/// protocol diagnostics (used on the failure path, where there is no state).
fn diags_with_warnings(diags: Diagnostics, outs: CtxOutputs) -> Vec<tfplugin6::Diagnostic> {
    let mut all = diags;
    all.extend(outs.warnings);
    pb_diagnostics(all)
}

/// Convert SDK diagnostics into protocol diagnostics.
fn pb_diagnostics(diags: Diagnostics) -> Vec<tfplugin6::Diagnostic> {
    use tfplugin6::attribute_path::{step::Selector, Step};
    use tfplugin6::diagnostic::Severity as Pb;
    use tfplugin6::AttributePath;
    diags
        .into_iter()
        .map(|d| tfplugin6::Diagnostic {
            severity: match d.severity {
                Severity::Error => Pb::Error,
                Severity::Warning => Pb::Warning,
            } as i32,
            summary: d.summary,
            detail: d.detail,
            attribute: (!d.attribute.is_empty()).then(|| AttributePath {
                steps: d
                    .attribute
                    .into_iter()
                    .map(|name| Step {
                        selector: Some(Selector::AttributeName(name)),
                    })
                    .collect(),
            }),
        })
        .collect()
}

/// A single error diagnostic.
fn error_diag(summary: impl Into<String>, detail: impl Into<String>) -> Vec<tfplugin6::Diagnostic> {
    pb_diagnostics(vec![Diag::error(summary, detail)])
}

/// Diagnostic for an unregistered resource type.
fn unknown_resource(name: &str) -> Vec<tfplugin6::Diagnostic> {
    error_diag(
        "unknown resource type",
        format!("the provider has no resource named `{name}`"),
    )
}

fn unknown_data_source(name: &str) -> Vec<tfplugin6::Diagnostic> {
    error_diag(
        "unknown data source type",
        format!("the provider has no data source named `{name}`"),
    )
}

fn unknown_ephemeral(name: &str) -> Vec<tfplugin6::Diagnostic> {
    error_diag(
        "unknown ephemeral resource type",
        format!("the provider has no ephemeral resource named `{name}`"),
    )
}

fn unknown_list_resource(name: &str) -> Vec<tfplugin6::Diagnostic> {
    error_diag(
        "unknown list resource type",
        format!("the provider has no list resource named `{name}`"),
    )
}

/// Box a materialized vector of `ListResource` events into the server-streaming
/// response. The handler returns a `Vec` (bounded by the host's `limit`), so the
/// result is streamed from memory rather than produced incrementally.
fn event_stream(
    events: Vec<tfplugin6::list_resource::Event>,
) -> BoxStream<tfplugin6::list_resource::Event> {
    use futures_util::stream::StreamExt;
    futures_util::stream::iter(events.into_iter().map(Ok)).boxed()
}

/// Box a materialized vector of `ReadStateBytes` chunks into the server-streaming
/// response (the whole state is read into memory, then chunked).
fn read_state_stream(
    chunks: Vec<tfplugin6::read_state_bytes::Response>,
) -> BoxStream<tfplugin6::read_state_bytes::Response> {
    use futures_util::stream::StreamExt;
    futures_util::stream::iter(chunks.into_iter().map(Ok)).boxed()
}

/// Split the full state `bytes` into `ReadStateBytes` chunks of at most
/// `chunk_size`, each carrying the running [`StateRange`](tfplugin6::StateRange)
/// and the overall `total_length`. An empty state yields a single zero-length
/// chunk so the host always receives a well-formed response.
fn chunk_state(bytes: &[u8], chunk_size: usize) -> Vec<tfplugin6::read_state_bytes::Response> {
    use tfplugin6::read_state_bytes::Response as Resp;
    let total = bytes.len() as i64;
    if bytes.is_empty() {
        return vec![Resp {
            bytes: Vec::new(),
            total_length: 0,
            range: Some(tfplugin6::StateRange { start: 0, end: 0 }),
            diagnostics: Vec::new(),
        }];
    }
    let cs = chunk_size.max(1);
    let mut start = 0i64;
    bytes
        .chunks(cs)
        .map(|chunk| {
            let s = start;
            let e = s + chunk.len() as i64;
            start = e;
            Resp {
                bytes: chunk.to_vec(),
                total_length: total,
                range: Some(tfplugin6::StateRange { start: s, end: e }),
                diagnostics: Vec::new(),
            }
        })
        .collect()
}

/// Convert a [`SystemTime`](std::time::SystemTime) into the protocol's
/// `google.protobuf.Timestamp`, for an ephemeral resource's `renew_at`. A
/// renewal time is always in the future, so the pre-epoch branch is defensive.
fn to_timestamp(t: std::time::SystemTime) -> prost_types::Timestamp {
    match t.duration_since(std::time::SystemTime::UNIX_EPOCH) {
        Ok(d) => prost_types::Timestamp {
            seconds: d.as_secs() as i64,
            nanos: d.subsec_nanos() as i32,
        },
        Err(e) => {
            let d = e.duration();
            prost_types::Timestamp {
                seconds: -(d.as_secs() as i64),
                nanos: -(d.subsec_nanos() as i32),
            }
        }
    }
}
