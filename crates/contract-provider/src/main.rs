//! Fixture provider for `tests/engine.rs`: one small resource per contract between
//! the runtime and Terraform core that a unit test can only assume. Each once
//! failed against a real engine.

use std::sync::Arc;
use std::time::Duration;

use facet::Facet;
use terraform_provider::terraform;
use terraform_runtime::{
    async_trait, serve, Computed, Ctx, Diag, Draft, Provider, Resource, ResourceCtx, ResourceError,
    Timeouts,
};

/// A resource whose create and update run the same closure-like body.
macro_rules! resource {
    ($handler:ident, $model:ident, |$m:ident| $body:block) => {
        struct $handler;
        #[async_trait]
        impl Resource for $handler {
            type Model = $model;
            async fn create(
                &self,
                _ctx: &mut ResourceCtx<$model>,
                mut $m: $model,
            ) -> Result<$model, ResourceError> {
                $body;
                Ok($m)
            }
            async fn update(
                &self,
                _ctx: &mut ResourceCtx<$model>,
                mut $m: $model,
                _prior: $model,
            ) -> Result<$model, ResourceError> {
                $body;
                Ok($m)
            }
        }
    };
}

/// A computed attribute that is legitimately null.
#[derive(Facet)]
#[facet(terraform::resource("contract_nullable"))]
struct Nullable {
    name: String,
    expires: Computed<Option<String>>,
}
resource!(NullableResource, Nullable, |m| {
    m.expires = Computed::Known(None);
});

/// Defaults, optional + computed, and `force_new` in a nested block.
#[derive(Facet)]
#[facet(terraform::resource("contract_machine"))]
struct Machine {
    #[facet(terraform::force_new)]
    name: String,
    #[facet(terraform::default("eu"))]
    region: String,
    #[facet(terraform::optional)]
    size: Computed<String>,
    port: Option<u16>,
    #[facet(terraform::block)]
    disk: Vec<Disk>,
    generation: Computed<String>,
}

#[derive(Facet)]
struct Disk {
    #[facet(terraform::force_new)]
    kind: String,
    label: Option<String>,
}

struct MachineResource;

#[async_trait]
impl Resource for MachineResource {
    type Model = Machine;

    async fn create(
        &self,
        _ctx: &mut ResourceCtx<Machine>,
        mut m: Machine,
    ) -> Result<Machine, ResourceError> {
        if m.size.is_unknown() {
            m.size = "auto".to_string().into();
        }
        m.generation = format!("created as {}", m.name).into();
        Ok(m)
    }

    async fn update(
        &self,
        _ctx: &mut ResourceCtx<Machine>,
        planned: Machine,
        _prior: Machine,
    ) -> Result<Machine, ResourceError> {
        Ok(planned)
    }
}

/// A handler that forgets to fill in its computed attribute.
#[derive(Facet)]
#[facet(terraform::resource("contract_forgetful"))]
struct Forgetful {
    name: String,
    arn: Computed<String>,
}
resource!(ForgetfulResource, Forgetful, |m| {
    m.name = m.name.trim().to_string();
});

/// A case-insensitive name.
#[derive(Facet)]
#[facet(opaque, proxy = String)]
struct Host(String);

#[allow(clippy::infallible_try_from)]
impl TryFrom<String> for Host {
    type Error = std::convert::Infallible;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Ok(Host(s.to_lowercase()))
    }
}

#[allow(clippy::infallible_try_from)]
impl TryFrom<&Host> for String {
    type Error = std::convert::Infallible;
    fn try_from(h: &Host) -> Result<Self, Self::Error> {
        Ok(h.0.clone())
    }
}

#[derive(Facet)]
#[facet(terraform::resource("contract_quotient"))]
struct Quotient {
    name: String,
    #[facet(terraform::optional)]
    alias: Computed<Option<Host>>,
}
resource!(QuotientResource, Quotient, |m| {
    if m.alias.is_unknown() {
        m.alias = Computed::Known(None);
    }
});

/// Meta-backed (so it does not exist during `tofu validate`) with a validator.
#[derive(Facet)]
#[facet(terraform::resource("contract_validated"))]
struct Validated {
    name: String,
}

struct ValidatedResource(#[allow(dead_code)] Arc<()>);

#[async_trait]
impl Resource for ValidatedResource {
    type Model = Validated;

    async fn create(
        &self,
        _ctx: &mut ResourceCtx<Validated>,
        planned: Validated,
    ) -> Result<Validated, ResourceError> {
        Ok(planned)
    }

    async fn validate(_ctx: &mut Ctx, config: Draft<Validated>) -> Vec<Diag> {
        match config.complete() {
            Some(c) if c.name.is_empty() => vec![Diag::error("name must not be empty", "")],
            _ => Vec::new(),
        }
    }
}

/// Fails in the way `mode` says, after the remote object exists.
#[derive(Facet)]
#[facet(terraform::resource("contract_flaky"))]
struct Flaky {
    mode: String,
    id: Computed<String>,
    tag: Computed<String>,
    #[facet(terraform::block)]
    timeouts: Option<Timeouts>,
}

struct FlakyResource;

#[async_trait]
impl Resource for FlakyResource {
    type Model = Flaky;

    async fn create(
        &self,
        ctx: &mut ResourceCtx<Flaky>,
        mut m: Flaky,
    ) -> Result<Flaky, ResourceError> {
        m.id = "i-123".to_string().into();
        ctx.set_private(b"etag-1".to_vec());
        ctx.checkpoint(&m);
        match m.mode.as_str() {
            "error" => return Err("tagging failed".into()),
            "panic" => panic!("tagging panicked"),
            "hang" => tokio::time::sleep(Duration::from_secs(60)).await,
            _ => {}
        }
        m.tag = "tagged".to_string().into();
        Ok(m)
    }

    async fn update(
        &self,
        ctx: &mut ResourceCtx<Flaky>,
        planned: Flaky,
        _prior: Flaky,
    ) -> Result<Flaky, ResourceError> {
        if ctx.private() != b"etag-1" {
            return Err("private state was lost".into());
        }
        match planned.mode.as_str() {
            "error" => Err("update failed".into()),
            _ => Ok(planned),
        }
    }
}

#[tokio::main]
async fn main() {
    let provider = Provider::builder()
        .configure(|_: NoConfig| async { Arc::new(()) })
        .resource(NullableResource)
        .resource(MachineResource)
        .resource(ForgetfulResource)
        .resource(QuotientResource)
        .resource_with(ValidatedResource)
        .resource(FlakyResource)
        .build()
        .expect("provider definition is valid");
    serve(provider).await.expect("serve");
}

#[derive(Facet)]
struct NoConfig {}
