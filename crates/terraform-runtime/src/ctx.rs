//! The per-call handler context.
//!
//! Every resource and data-source handler receives `&mut Ctx`. It is the single
//! place a handler reaches the things that are *not* part of its typed model:
//!
//! - **success-path warnings** ([`Ctx::warn`]) — a diagnostic that rides
//!   alongside a *successful* result (deprecation notices, drift hints), unlike
//!   [`ResourceError::with_warning`](crate::ResourceError::with_warning) which
//!   needs an accompanying error;
//! - **private state** ([`Ctx::private`] / [`Ctx::set_private`]) — opaque bytes
//!   the provider persists across a resource's operations (Terraform stores them
//!   but never inspects them);
//! - **cancellation** ([`Ctx::is_cancelled`] / [`Ctx::cancelled`]) — tripped by
//!   `StopProvider`, to abort long work promptly.
//!
//! The service injects a `Ctx` ambiently around each dispatch (a task-local,
//! mirroring the existing cancellation scope) and reads the accumulated outputs
//! back afterwards. The erased [`DynResource`](crate::DynResource) /
//! [`DynDataSource`](crate::DynDataSource) seam is *unchanged*: the adapter pulls
//! the ambient context with [`current_ctx`] and passes it to the typed handler,
//! so non-Rust frontends (the Node binding) need no change.

use std::future::Future;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use facet::Facet;
use terraform_value::Value;
use tokio_util::sync::CancellationToken;

use crate::resource::Diag;

tokio::task_local! {
    /// The ambient handler context for the in-flight dispatch, installed by
    /// [`with_ctx`] and read by the adapter via [`current_ctx`].
    static CTX: Ctx;
}

/// The side effects a handler accumulates, read back by the service once the
/// handler returns.
#[derive(Default)]
struct CtxSink {
    warnings: Vec<Diag>,
    private_out: Option<Vec<u8>>,
    renew_at: Option<SystemTime>,
    progress: Vec<String>,
    checkpoint: Option<Value>,
}

/// The context handed to every handler call as `&mut Ctx`.
///
/// Cloning is cheap (shared handles) and clones observe the same accumulated
/// state — the service relies on that to read a handler's warnings and new
/// private state after the call.
#[derive(Clone)]
pub struct Ctx {
    cancel: CancellationToken,
    private_in: Arc<[u8]>,
    sink: Arc<Mutex<CtxSink>>,
}

impl Ctx {
    /// Build a context for a dispatch carrying `private_in` (the resource's
    /// stored private state) and `cancel` (tripped by `StopProvider`).
    pub(crate) fn new(private_in: impl Into<Arc<[u8]>>, cancel: CancellationToken) -> Self {
        Ctx {
            cancel,
            private_in: private_in.into(),
            sink: Arc::new(Mutex::new(CtxSink::default())),
        }
    }

    /// A detached context for a handler invoked outside a dispatch (e.g. a unit
    /// test calling an adapter directly): warnings/private go nowhere, nothing is
    /// cancelled, and there is no prior private state.
    pub(crate) fn detached() -> Self {
        Ctx::new(Vec::new(), CancellationToken::new())
    }

    /// Emit a warning diagnostic alongside a successful result.
    pub fn warn(&mut self, summary: impl Into<String>, detail: impl Into<String>) {
        self.warning(Diag::warning(summary, detail));
    }

    /// Emit a prebuilt warning [`Diag`] (e.g. one pointed at an attribute with
    /// [`Diag::at`]).
    pub fn warning(&mut self, warning: Diag) {
        self.lock().warnings.push(warning);
    }

    /// The resource's stored private state (empty when there is none).
    pub fn private(&self) -> &[u8] {
        &self.private_in
    }

    /// Replace the resource's private state to persist for its next operation.
    pub fn set_private(&mut self, bytes: impl Into<Vec<u8>>) {
        self.lock().private_out = Some(bytes.into());
    }

    /// Request that Terraform renew this ephemeral resource at `when` (an
    /// absolute time), calling [`Ephemeral::renew`](crate::Ephemeral::renew)
    /// before then. Only meaningful from an ephemeral `open`/`renew` handler;
    /// ignored for managed-resource and data-source operations. Leaving it unset
    /// means "no renewal needed".
    pub fn set_renew_at(&mut self, when: SystemTime) {
        self.lock().renew_at = Some(when);
    }

    /// Convenience over [`set_renew_at`](Ctx::set_renew_at): request renewal
    /// `after` from now (e.g. half a lease's TTL).
    pub fn renew_after(&mut self, after: Duration) {
        self.set_renew_at(SystemTime::now() + after);
    }

    /// Emit a progress message from a provider-defined action's `invoke`. Each is
    /// surfaced to the host as an `InvokeAction` progress event. Outside an action
    /// invocation the message is collected but never read (a harmless no-op).
    pub fn progress(&mut self, message: impl Into<String>) {
        self.lock().progress.push(message.into());
    }

    /// Untyped [`ResourceCtx::checkpoint`], for dynamic-seam frontends. Unknown
    /// values are stored as null.
    pub fn checkpoint_value(&mut self, state: Value) {
        self.lock().checkpoint = Some(state.unknowns_to_null());
    }

    /// Take back the last checkpoint, for a caller that cleans up after it itself.
    pub(crate) fn take_checkpoint(&mut self) -> Option<Value> {
        self.lock().checkpoint.take()
    }

    /// Take back what [`set_private`](Ctx::set_private) stored, likewise.
    pub(crate) fn take_private(&mut self) -> Vec<u8> {
        self.lock().private_out.take().unwrap_or_default()
    }

    /// This context for a handler whose private state is `private`.
    pub(crate) fn with_private(&self, private: Vec<u8>) -> Ctx {
        Ctx {
            private_in: private.into(),
            ..self.clone()
        }
    }

    /// Whether `StopProvider` has been received — poll this in long loops.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Resolves when the in-flight operation is cancelled; `select!` on it to
    /// abort a long await promptly.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await
    }

    /// The raw cancellation token, for handlers that need to hand it onward.
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CtxSink> {
        self.sink.lock().expect("handler ctx sink poisoned")
    }

    /// Drain the accumulated side effects.
    fn into_outputs(self) -> CtxOutputs {
        let mut sink = self.lock();
        CtxOutputs {
            warnings: std::mem::take(&mut sink.warnings),
            private_out: sink.private_out.take(),
            renew_at: sink.renew_at.take(),
            progress: std::mem::take(&mut sink.progress),
            checkpoint: sink.checkpoint.take(),
        }
    }
}

/// The [`Ctx`] of a `create`/`update`, which can also record partial progress.
/// Everything on [`Ctx`] is available through deref.
pub struct ResourceCtx<M> {
    ctx: Ctx,
    model: PhantomData<fn(&M)>,
}

impl<M: Facet<'static>> ResourceCtx<M> {
    pub(crate) fn new(ctx: Ctx) -> Self {
        ResourceCtx {
            ctx,
            model: PhantomData,
        }
    }

    /// Record the resource's real state so far. If the handler then fails, panics
    /// or runs into its timeout, this is what lands in Terraform state; after a
    /// success only the returned model counts. Computed fields may still be
    /// unknown.
    ///
    /// ```ignore
    /// planned.id = api.create(&planned).await?.id.into();
    /// ctx.checkpoint(&planned);          // the object exists from here on
    /// api.tag(&planned).await?;          // may fail without orphaning it
    /// ```
    pub fn checkpoint(&mut self, state: &M) {
        match terraform_codec::to_value(state) {
            Ok(value) => self.ctx.checkpoint_value(value),
            Err(e) => self
                .ctx
                .warn("could not record partial state", e.to_string()),
        }
    }
}

impl<M> std::ops::Deref for ResourceCtx<M> {
    type Target = Ctx;
    fn deref(&self) -> &Ctx {
        &self.ctx
    }
}

impl<M> std::ops::DerefMut for ResourceCtx<M> {
    fn deref_mut(&mut self) -> &mut Ctx {
        &mut self.ctx
    }
}

/// What a handler produced beyond its return value, merged into the response.
#[derive(Default)]
pub(crate) struct CtxOutputs {
    pub warnings: Vec<Diag>,
    pub private_out: Option<Vec<u8>>,
    /// When set by an ephemeral `open`/`renew`, the absolute time Terraform
    /// should next renew the ephemeral resource.
    pub renew_at: Option<SystemTime>,
    /// Progress messages emitted by an action's `invoke`, surfaced as
    /// `InvokeAction` progress events.
    pub progress: Vec<String>,
    /// The last state a `create`/`update` recorded, used if it then fails.
    pub checkpoint: Option<Value>,
}

/// Run `fut` with `ctx` installed as the ambient handler context, returning the
/// future's output together with the context's accumulated outputs.
pub(crate) async fn with_ctx<T>(ctx: Ctx, fut: impl Future<Output = T>) -> (T, CtxOutputs) {
    let probe = ctx.clone();
    let out = CTX.scope(ctx, fut).await;
    (out, probe.into_outputs())
}

/// The ambient context for the currently-executing handler, or a detached one
/// when called outside a dispatch.
///
/// Public for dynamic-seam frontends (e.g. the Node binding) that implement the
/// erased handler traits directly and need to reach private state / the renewal
/// deadline — the typed adapters use it internally. Clones share the same sink,
/// so writes (`set_private`, `set_renew_at`) made through the returned handle are
/// read back by the service after the dispatch.
pub fn current_ctx() -> Ctx {
    CTX.try_with(Ctx::clone).unwrap_or_else(|_| Ctx::detached())
}
