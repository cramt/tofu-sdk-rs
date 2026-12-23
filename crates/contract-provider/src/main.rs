//! Fixture provider for `tests/engine.rs`: one small resource per contract between
//! the runtime and Terraform core that a unit test can only assume. Each once
//! failed against a real engine.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use facet::Facet;
use terraform_provider::terraform;
use terraform_runtime::{
    async_trait, serve, Computed, Ctx, DataSource, DataSourceError, Diag, Draft, Ephemeral,
    EphemeralError, EphemeralFromResource, Provider, Resource, ResourceCtx, ResourceError,
    StateBackend, StateStore, StateStoreError, TfValue, Timeouts,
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
#[derive(Facet, PartialEq, Eq, Hash)]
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

/// A field that gained a default after state was written, and defaults in a set.
#[derive(Facet)]
#[facet(terraform::resource("contract_evolved"))]
struct Evolved {
    name: String,
    #[facet(terraform::default("eu"))]
    #[facet(terraform::force_new)]
    region: String,
    #[facet(terraform::block)]
    rule: HashSet<Rule>,
}

#[derive(Facet, PartialEq, Eq, Hash)]
struct Rule {
    port: String,
    #[facet(terraform::default("tcp"))]
    proto: String,
}
resource!(EvolvedResource, Evolved, |m| {
    m.name = m.name.trim().to_string();
});

/// Secrets: a sensitive number and a write-only input that import tries to return.
#[derive(Facet)]
#[facet(terraform::resource("contract_secret"))]
struct Secret {
    name: String,
    tags: Option<Vec<String>>,
    #[facet(terraform::sensitive)]
    pin: Option<u16>,
    #[facet(terraform::write_only)]
    password: Option<String>,
}

struct SecretResource;

#[async_trait]
impl Resource for SecretResource {
    type Model = Secret;

    async fn create(
        &self,
        _ctx: &mut ResourceCtx<Secret>,
        planned: Secret,
    ) -> Result<Secret, ResourceError> {
        Ok(planned)
    }

    async fn import(&self, _ctx: &mut Ctx, id: String) -> Result<Secret, ResourceError> {
        Ok(Secret {
            name: id,
            tags: None,
            pin: None,
            password: Some("hunter2".to_string()),
        })
    }

    async fn validate(_ctx: &mut Ctx, config: Draft<Secret>) -> Vec<Diag> {
        match config.get::<Vec<String>>("tags") {
            TfValue::Known(tags) if tags.is_empty() => vec![Diag::error("tags are empty", "")],
            _ => Vec::new(),
        }
    }
}

/// Opened as an ephemeral, so nothing but its own cleanup can delete it. Appends
/// what happens to the file named by `log`.
#[derive(Facet)]
#[facet(terraform::ephemeral("contract_temp"))]
struct Temp {
    mode: String,
    log: String,
    id: Computed<String>,
    extra: Computed<Option<String>>,
}

struct TempResource;

impl TempResource {
    fn log(m: &Temp, what: &str) {
        append(&m.log, what);
    }
}

#[async_trait]
impl Resource for TempResource {
    type Model = Temp;

    async fn create(
        &self,
        ctx: &mut ResourceCtx<Temp>,
        mut m: Temp,
    ) -> Result<Temp, ResourceError> {
        Self::log(&m, "create");
        m.id = "t-1".to_string().into();
        ctx.set_private(b"etag-1".to_vec());
        ctx.checkpoint(&m);
        match m.mode.as_str() {
            "error" => return Err("create failed".into()),
            "panic" => panic!("create panicked"),
            "forget" => {
                m.id = Computed::Unknown;
                m.extra = Computed::Known(None);
                return Ok(m);
            }
            "forget optional" => return Ok(m),
            _ => m.extra = Computed::Known(None),
        }
        Ok(m)
    }

    async fn delete(&self, ctx: &mut Ctx, m: Temp) -> Result<(), ResourceError> {
        if ctx.private() != b"etag-1" {
            return Err("private state was lost".into());
        }
        ctx.set_private(b"not a handle".to_vec());
        Self::log(&m, &format!("delete {}", m.id.get()?));
        Ok(())
    }
}

/// Optional + computed settings in set elements, so elements are ambiguous.
#[derive(Facet)]
#[facet(terraform::resource("contract_ambiguous"))]
struct Ambiguous {
    /// `"forgets"` makes `read` drop the ids.
    name: String,
    #[facet(terraform::block)]
    rule: HashSet<OpenRule>,
}

#[derive(Facet, PartialEq, Eq, Hash)]
struct OpenRule {
    #[facet(terraform::optional)]
    cidr: Computed<String>,
    #[facet(terraform::optional)]
    proto: Computed<String>,
    #[facet(terraform::default("rw"))]
    mode: String,
    id: Computed<String>,
}

struct AmbiguousResource;

#[async_trait]
impl Resource for AmbiguousResource {
    type Model = Ambiguous;

    async fn create(
        &self,
        _ctx: &mut ResourceCtx<Ambiguous>,
        mut m: Ambiguous,
    ) -> Result<Ambiguous, ResourceError> {
        let or = |v: Computed<String>, other: &str| match v {
            Computed::Unknown => other.to_string().into(),
            known => known,
        };
        m.rule = std::mem::take(&mut m.rule)
            .into_iter()
            .map(|r| {
                let (cidr, proto) = (or(r.cidr, "any"), or(r.proto, "tcp"));
                // Sorts the ambiguous element's wrong partner first.
                let id = if proto == Computed::Known("icmp".to_string()) {
                    "0"
                } else {
                    "1"
                };
                OpenRule {
                    cidr,
                    proto,
                    mode: r.mode,
                    id: id.to_string().into(),
                }
            })
            .collect();
        Ok(m)
    }

    async fn read(
        &self,
        _ctx: &mut Ctx,
        mut m: Ambiguous,
    ) -> Result<Option<Ambiguous>, ResourceError> {
        if m.name == "forgets" {
            m.rule = std::mem::take(&mut m.rule)
                .into_iter()
                .map(|r| OpenRule {
                    id: Computed::Unknown,
                    ..r
                })
                .collect();
        }
        Ok(Some(m))
    }
}

/// Quotients and computed values inside set elements, and an update that forgets.
#[derive(Facet)]
#[facet(terraform::resource("contract_rules"))]
struct Rules {
    name: String,
    id: Computed<String>,
    #[facet(terraform::block)]
    rule: HashSet<HostRule>,
}

#[derive(Facet, PartialEq, Eq, Hash)]
struct HostRule {
    #[facet(terraform::force_new)]
    host: Option<Host>,
    #[facet(terraform::default("any"))]
    cidr: String,
    #[facet(terraform::default("tcp"))]
    proto: String,
    id: Computed<String>,
}

impl Rules {
    fn map_rules(&mut self, f: impl Fn(HostRule) -> HostRule) {
        self.rule = std::mem::take(&mut self.rule).into_iter().map(f).collect();
    }
}

struct RulesResource;

#[async_trait]
impl Resource for RulesResource {
    type Model = Rules;

    async fn create(
        &self,
        _ctx: &mut ResourceCtx<Rules>,
        mut m: Rules,
    ) -> Result<Rules, ResourceError> {
        m.id = "rules-1".to_string().into();
        m.map_rules(|r| HostRule {
            id: format!("id-{}-{}", r.cidr, r.proto).into(),
            ..r
        });
        Ok(m)
    }

    async fn read(&self, _ctx: &mut Ctx, mut m: Rules) -> Result<Option<Rules>, ResourceError> {
        if m.name == "forgets" {
            m.map_rules(|r| HostRule {
                id: Computed::Unknown,
                ..r
            });
        }
        if m.name == "drifts" {
            m.map_rules(|r| HostRule {
                // Only `ABC` changes, which leaves it closer to the other one.
                id: match &r.host {
                    Some(Host(host)) if host == "abc" => "id-any-udp".to_string().into(),
                    _ => r.id,
                },
                ..r
            });
        }
        Ok(Some(m))
    }

    async fn update(
        &self,
        _ctx: &mut ResourceCtx<Rules>,
        mut m: Rules,
        _prior: Rules,
    ) -> Result<Rules, ResourceError> {
        m.id = Computed::Unknown;
        Ok(m)
    }

    async fn delete(&self, _ctx: &mut Ctx, m: Rules) -> Result<(), ResourceError> {
        m.id.get()?;
        Ok(())
    }
}

/// A set block inside a set block, whose elements a default can make equal.
#[derive(Facet)]
#[facet(terraform::resource("contract_nested"))]
struct Nested {
    name: String,
    #[facet(terraform::block)]
    outer: HashSet<Outer>,
}

#[derive(Facet, PartialEq, Eq, Hash)]
struct Outer {
    id: Computed<String>,
    #[facet(terraform::block)]
    inner: BTreeSet<Inner>,
}

#[derive(Facet, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Inner {
    port: String,
    #[facet(terraform::default("tcp"))]
    proto: String,
}
resource!(NestedResource, Nested, |m| {
    m.outer = std::mem::take(&mut m.outer)
        .into_iter()
        .map(|o| Outer {
            id: "o".to_string().into(),
            ..o
        })
        .collect();
});

/// Creates an object, then waits until it is told to stop.
#[derive(Facet)]
#[facet(terraform::resource("contract_slow"))]
struct Slow {
    log: String,
    id: Computed<String>,
}

struct SlowResource;

#[async_trait]
impl Resource for SlowResource {
    type Model = Slow;

    async fn create(
        &self,
        ctx: &mut ResourceCtx<Slow>,
        mut m: Slow,
    ) -> Result<Slow, ResourceError> {
        m.id = "slow-1".to_string().into();
        ctx.checkpoint(&m);
        append(&m.log, "create");
        ctx.cancelled().await;
        append(&m.log, "cancelled");
        Err("create interrupted".into())
    }
}

/// A hand-written lease with a quotient input; `mode` says how it goes wrong.
#[derive(Facet)]
#[facet(terraform::ephemeral("contract_lease"))]
struct Lease {
    mode: String,
    log: String,
    host: Host,
    token: Computed<String>,
}

struct LeaseEphemeral;

fn append(path: &str, line: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

#[async_trait]
impl Ephemeral for LeaseEphemeral {
    type Model = Lease;

    async fn open(&self, ctx: &mut Ctx, mut config: Lease) -> Result<Lease, EphemeralError> {
        append(&config.log, "open");
        ctx.set_private(config.log.clone().into_bytes());
        match config.mode.as_str() {
            "forget" => {}
            "error" => return Err("open failed".into()),
            "error twice" => {
                ctx.warn("the lease is flaky", "");
                ctx.set_private(format!("{}|bad", config.log).into_bytes());
                return Err("open failed".into());
            }
            "hang" => {
                ctx.cancelled().await;
                return Err("open interrupted".into());
            }
            "renew" => {
                ctx.renew_after(Duration::from_secs(1));
                config.token = "t".to_string().into();
            }
            _ => config.token = "t".to_string().into(),
        }
        Ok(config)
    }

    async fn renew(&self, ctx: &mut Ctx) -> Result<(), EphemeralError> {
        append(&String::from_utf8_lossy(ctx.private()), "renew");
        ctx.renew_after(Duration::from_secs(1));
        Ok(())
    }

    async fn close(&self, ctx: &mut Ctx) -> Result<(), EphemeralError> {
        let handle = String::from_utf8_lossy(ctx.private()).into_owned();
        append(handle.trim_end_matches("|bad"), "close");
        match handle.ends_with("|bad") {
            true => Err("close failed".into()),
            false => Ok(()),
        }
    }
}

/// Looks a host up, answering with the canonical spelling.
#[derive(Facet)]
#[facet(terraform::data_source("contract_host"))]
struct HostInfo {
    host: Host,
    ip: Computed<String>,
}

#[derive(Facet)]
struct HostQuery {
    host: Host,
}

struct HostDataSource;

#[async_trait]
impl DataSource for HostDataSource {
    type Query = HostQuery;
    type Model = HostInfo;

    async fn read(&self, _ctx: &mut Ctx, query: HostQuery) -> Result<HostInfo, DataSourceError> {
        Ok(HostInfo {
            host: query.host,
            ip: "10.0.0.1".to_string().into(),
        })
    }
}

/// State kept as files in `dir`, one per workspace, locked by a file next to it.
struct FileStore;

#[derive(Facet)]
struct FileStoreConfig {
    dir: String,
}

struct FileBackend(PathBuf);

fn failed(e: std::io::Error) -> StateStoreError {
    StateStoreError::new(e.to_string())
}

#[async_trait]
impl StateStore for FileStore {
    type Config = FileStoreConfig;
    type Backend = FileBackend;

    async fn configure(&self, config: FileStoreConfig) -> Result<FileBackend, StateStoreError> {
        fs::create_dir_all(&config.dir).map_err(failed)?;
        Ok(FileBackend(config.dir.into()))
    }
}

impl FileBackend {
    fn state(&self, id: &str) -> PathBuf {
        self.0.join(format!("{id}.tfstate"))
    }

    fn lock_file(&self, id: &str) -> PathBuf {
        self.0.join(format!("{id}.lock"))
    }
}

#[async_trait]
impl StateBackend for FileBackend {
    async fn read_state(&self, id: String) -> Result<Vec<u8>, StateStoreError> {
        match fs::read(self.state(&id)) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            read => read.map_err(failed),
        }
    }

    async fn write_state(&self, id: String, data: Vec<u8>) -> Result<(), StateStoreError> {
        fs::write(self.state(&id), data).map_err(failed)
    }

    async fn lock(&self, id: String, operation: String) -> Result<String, StateStoreError> {
        let path = self.lock_file(&id);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|_| StateStoreError::new("state is already locked"))?;
        let lock_id = format!("lock-{}", std::process::id());
        write!(file, "{lock_id}").map_err(failed)?;
        append(
            &self.0.join("log").to_string_lossy(),
            &format!("lock {operation}"),
        );
        Ok(lock_id)
    }

    async fn unlock(&self, id: String, lock_id: String) -> Result<(), StateStoreError> {
        if fs::read_to_string(self.lock_file(&id)).map_err(failed)? != lock_id {
            return Err("someone else holds the lock".into());
        }
        append(&self.0.join("log").to_string_lossy(), "unlock");
        fs::remove_file(self.lock_file(&id)).map_err(failed)
    }

    async fn states(&self) -> Result<Vec<String>, StateStoreError> {
        let files = fs::read_dir(&self.0).map_err(failed)?;
        Ok(files
            .filter_map(|f| f.ok()?.file_name().into_string().ok())
            .filter_map(|f| Some(f.strip_suffix(".tfstate")?.to_string()))
            .collect())
    }

    async fn delete_state(&self, id: String) -> Result<(), StateStoreError> {
        fs::remove_file(self.state(&id)).map_err(failed)
    }
}

#[tokio::main]
async fn main() {
    let provider = Provider::builder()
        .provider_config::<Config>()
        .configure(|_: Config| async { Arc::new(()) })
        .resource(NullableResource)
        .resource(MachineResource)
        .resource(ForgetfulResource)
        .resource(QuotientResource)
        .resource_with(ValidatedResource)
        .resource(FlakyResource)
        .resource(EvolvedResource)
        .resource(RulesResource)
        .resource(AmbiguousResource)
        .resource(NestedResource)
        .resource(SlowResource)
        .resource(SecretResource)
        .ephemeral(EphemeralFromResource(TempResource))
        .ephemeral(LeaseEphemeral)
        .data_source(HostDataSource)
        .state_store("contract_file", FileStore)
        .build()
        .expect("provider definition is valid");
    serve(provider).await.expect("serve");
}

#[derive(Facet)]
struct Config {
    #[allow(dead_code)]
    region: Option<String>,
}
