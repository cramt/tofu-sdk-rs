# tofu-sdk-rs

A clean-room Rust SDK for building [Terraform](https://www.terraform.io/) /
[OpenTofu](https://opentofu.org/) providers, driven by **reflection over plain
Rust types** rather than hand-written schemas.

```text
Rust types
    │  #[derive(Facet)] + #[facet(terraform::…)]
    ▼
Facet reflection graph
    ▼
Provider IR                 ← what the runtime plans and dispatches on
    ▼
Terraform tfplugin6 schema
```

Your Rust types are the source of truth. What a type says, you don't repeat: `T` is
required, `Option<T>` is optional, `Computed<T>` is what the provider fills in, and a
`HashSet` doesn't care about order.

## Defining a resource

```rust
use facet::Facet;
use terraform_provider::terraform;
use terraform_runtime::{async_trait, serve, Computed, Provider, Resource, ResourceCtx, ResourceError};

/// The resource's schema, reflected from a plain Rust struct. The name comes
/// from the marker; bare `#[facet(terraform::resource)]` would infer it as
/// `snake_case` of the struct (`bucket`).
#[derive(Facet)]
#[facet(terraform::resource("aws_s3_bucket"))]
struct Bucket {
    #[facet(terraform::force_new)]
    name: String,

    /// Used whenever the config leaves it out.
    #[facet(terraform::default("us-east-1"))]
    region: String,

    /// Produced by the provider: unknown until `create` fills it in. Forgetting to
    /// is an error naming the attribute, not an empty string in state.
    arn: Computed<String>,
}

struct BucketResource;

#[async_trait]
impl Resource for BucketResource {
    type Model = Bucket;

    async fn create(
        &self,
        ctx: &mut ResourceCtx<Bucket>,
        mut planned: Bucket,
    ) -> Result<Bucket, ResourceError> {
        planned.arn = format!("arn:aws:s3:::{}", planned.name).into();
        // The object exists from here on. If a later step fails, times out or
        // panics, Terraform still knows about it instead of orphaning it.
        ctx.checkpoint(&planned);
        // `ctx` also carries success-path warnings, private state, and cancellation.
        ctx.warn("note", "this is a demo resource with no real backend");
        Ok(planned)
    }
    // read defaults to a passthrough, delete to a no-op.
}

#[tokio::main]
async fn main() {
    let provider = Provider::builder()
        .resource(BucketResource) // name comes from the `Bucket` model's marker
        .build()
        .expect("provider definition is valid");
    serve(provider).await.expect("serve");
}
```

Point OpenTofu at the built binary with a `dev_overrides` CLI config and
`tofu apply` creates the resource — the schema is reflected from `Bucket`, and
the planned/prior state is decoded into `Bucket` and back automatically. No
schema boilerplate, no stringly-typed field plumbing.

### Values that aren't known yet

A config can reference a resource that doesn't exist yet, so `validate` and
`modify_plan` may run before every value is known. They get a `Draft<Model>`, which
makes you say what happens then:

```rust
async fn validate(_ctx: &mut Ctx, config: Draft<Bucket>) -> Vec<Diag> {
    // `None` while something is unknown; Terraform validates again once it is.
    let Some(bucket) = config.complete() else { return Vec::new() };
    // …or look at one attribute: `config.get::<String>("name")` is a `TfValue`.
    …
}
```

`validate` has no `self`, because it runs before the provider is configured (that is
all `tofu validate` does). Everywhere else a plain field is always known: decoding an
unknown, a null, or an integer that doesn't fit is an error at that attribute, never a
zero value.

## Data sources from the same model

A data source has a `Query` (its inputs) and a `Model` (what comes back, which can be
the resource's). Every model field that isn't in the query is a computed output.

```rust
#[derive(Facet)]
struct BucketArn {
    arn: String,
}

struct BucketByArn;

#[async_trait]
impl DataSource for BucketByArn {
    type Query = BucketArn;
    type Model = Bucket; // carries `#[facet(terraform::data_source("aws_s3_bucket"))]`

    async fn read(&self, _ctx: &mut Ctx, query: BucketArn) -> Result<Bucket, DataSourceError> {
        // … return the whole `Bucket`; the compiler checks nothing is missing.
    }
}
// builder: .data_source(BucketByArn)          // data "aws_s3_bucket": one object
//          .data_source_list(BucketsByName)   // data "aws_s3_buckets": a `results` list
```

## Provider-defined functions

Pure functions callable from HCL as `provider::<name>::<fn>(…)`. Implement
`Function` over a `Params` struct (its fields are the positional parameters) and
an `Output` type — the signature is reflected from them.

```rust
use terraform_runtime::{async_trait, Function, FunctionError, VariadicFunction};

// provider::aws::arn_for("my-bucket")  ->  "arn:aws:s3:::my-bucket"
#[derive(Facet)]
struct ArnForArgs { name: String }

struct ArnFor;
#[async_trait]
impl Function for ArnFor {
    type Params = ArnForArgs;
    type Output = String;
    async fn call(&self, p: ArnForArgs) -> Result<String, FunctionError> {
        Ok(format!("arn:aws:s3:::{}", p.name))
    }
}

// Variadic: provider::aws::join("-", "a", "b", "c")  ->  "a-b-c"
// Leading params and the variadic element are separate types, so the const args
// and the var args can differ — and the type system enforces "exactly one
// variadic, always last".
#[derive(Facet)]
struct JoinArgs { separator: String }

struct Join;
#[async_trait]
impl VariadicFunction for Join {
    type Params = JoinArgs;   // leading params
    type VarArg = String;     // zero or more trailing args
    type Output = String;
    async fn call(&self, p: JoinArgs, parts: Vec<String>) -> Result<String, FunctionError> {
        Ok(parts.join(&p.separator))
    }
}
// builder: .function("arn_for", ArnFor).function_variadic("join", Join)
```

## Status

The SDK implements the **entire tfplugin6 protocol surface** — from the core
resource lifecycle through ephemeral resources, list resources, state stores,
resource identity, provider-defined functions, and actions (the last primitive).
A plain Rust struct plus a `Resource` impl is a working provider, exercised
end-to-end against **real OpenTofu and Terraform 1.15** (`apply` / `plan` /
`destroy` / replacement / `query` / actions). A second frontend writes providers
in **TypeScript** at full parity. It is not yet battle-tested in production.

- **Phase 1 ✅** — reflection → provider IR → `tfplugin6` schema emission
- **Phase 2 ✅** — `tfplugin6` gRPC server, go-plugin handshake, auto-mTLS,
  `GetProviderSchema` (verified end-to-end against real OpenTofu)
- **Phase 3 ✅** — `cty` `DynamicValue` codec (msgpack + JSON, known/unknown/null)
  and typed encode/decode between Rust values and the dynamic value tree
- **Phase 4 ✅** — the `Resource` trait (create/read/update/delete) and the full
  lifecycle (`ConfigureProvider`, validation, `UpgradeResourceState`,
  `PlanResourceChange`, `ReadResource`, `ApplyResourceChange`) — verified by a
  real `tofu apply`/`destroy` test
- **Phase 5 ✅** — planning engine: a changed `force_new` attribute, at any depth,
  forces replacement; defaults apply whenever config leaves an attribute unset;
  computed attributes go unknown only when the resource is actually changing —
  each checked against a real engine by `contract-provider`
- **Provider configuration ✅** — `ConfigureProvider` decodes the provider
  config block and a `configure` closure turns it into shared state (an
  `Arc<Meta>`, e.g. an API client) handed to every resource handler — verified
  by a real `tofu` test that flows a `provider` block region into a resource.
  `configure` may be fallible (`Result<Arc<Meta>, ConfigureError>`), and a
  provider-level `validate_config` hook rejects a bad provider block on
  `ValidateProviderConfig`
- **Data sources ✅** — read-only lookups dispatched on `ReadDataSource`, each with a
  typed `Query` for its inputs: a singular `DataSource` (`read -> Model`) and a
  plural `DataSourceList` (`list -> Vec<Model>`, a `results` list), both able to
  share the resource's `Model` — verified by real `tofu test` `data` reads
- **Import ✅** — `Resource::import(id)` dispatched on `ImportResourceState`
  (then refreshed via `read`) — verified by a real `tofu import`
- **State upgrades ✅** — a resource declares `SCHEMA_VERSION` and an
  `upgrade(from_version, prior)` migration; `UpgradeResourceState` runs it when
  stored state predates the current schema — verified by a real `tofu` refresh
  over pre-seeded v0 state
- **Config validation ✅** — `validate(config: Draft<_>)` hooks return diagnostics
  (errors/warnings, optionally pointed at an attribute path). They need no
  configured provider, so they run under `tofu validate` too
- **Nested blocks ✅** — `#[facet(terraform::block)]` renders a field as an HCL
  nested block (`name { … }`); the Rust type fixes the nesting mode (struct /
  `Option<struct>` → single, `Vec` → list, set → set, `HashMap<String, _>` →
  map) and the element struct is reflected recursively (blocks may contain
  attributes and further blocks) — verified by a real `tofu apply` over single
  and list blocks. Required-ness of a *single* block is read from the type (a
  bare struct is required, `min_items = 1`; an `Option<struct>` is optional), and
  a block field projected into a data source stays a (computed) nested block
- **Provider-defined functions ✅** — pure functions dispatched on
  `GetFunctions`/`CallFunction`, callable from HCL as `provider::<name>::<fn>(…)`:
  implement `Function` (a `Params` struct → positional params, `Output` → return)
  or `VariadicFunction` (leading params + a `VarArg` element type) — both verified
  by a real `tofu` calling them over the plugin protocol
- **Handler context ✅** — every resource/data-source handler takes a `Ctx`:
  success-path warnings (`ctx.warn`, surfaced on a *successful* apply/read),
  per-resource private state (`ctx.private`/`ctx.set_private`), and cancellation
  (`ctx.is_cancelled`/`ctx.cancelled`). `create`/`update` can also
  `ctx.checkpoint(&state)`, which is what lands in state if they then fail
- **Lossless 64-bit numbers ✅** — `Value::Number` is `I64 | U64 | F64`, so the
  full signed+unsigned 64-bit range (64-bit IDs, large byte counts) round-trips
  through msgpack and cty JSON without the silent `f64` truncation above 2^53
- **Production hardening ✅** — a handler `panic!` is caught and returned as an
  error diagnostic instead of crashing the plugin; CRUD errors can point at an
  attribute path and carry warnings (`ResourceError::at`/`with_warning`);
  `tracing` is bridged to Terraform's JSON log stream on stderr under `TF_LOG`;
  and `StopProvider` trips a `CancellationToken` that in-flight handlers can
  observe via `current_cancellation()`

- **Plan modification, defaults & unknowns ✅** — `#[facet(terraform::default("…"))]`
  fills an attribute the config leaves unset; `Resource::modify_plan` adjusts the plan
  (force-replace by rule, mark unknown, keep the prior value); `Computed<T>` and
  `TfValue<T>` are the only types an unknown decodes into

- **Ephemeral resources ✅** — values produced for the duration of a single
  operation and never written to state. Implement the `Ephemeral` trait
  (`open` → optional `renew` → `close`) over a `#[facet(terraform::ephemeral)]`
  model, registered with `ProviderBuilder::ephemeral` / `ephemeral_with` (or the
  `dyn_ephemeral` seam). `open` runs during *both* plan and apply, stashes a
  handle via `Ctx::set_private`, and may request renewal with `Ctx::renew_after`;
  `renew`/`close` receive only that private handle. Wrap an existing managed
  `Resource` in `EphemeralFromResource` to expose it ephemerally (Open = create,
  Close = delete) — for cheap, reversible resources only (no renewal; a created
  object leaks if the run is interrupted).

- **State stores ✅** — provider-defined Terraform *backends*. Implement the
  `StateStore` trait (`configure(config) -> Backend`, reflecting a `Config` block)
  to connect a `StateBackend` whose methods read/write the raw state bytes and
  manage locks per workspace (`read_state`/`write_state`/`lock`/`unlock`/`states`/
  `delete_state`), registered with `ProviderBuilder::state_store` /
  `state_store_with` (or the `dyn_state_store` seam). The runtime drives the full
  eight-RPC protocol — chunked `ReadStateBytes`/`WriteStateBytes`,
  lock/unlock/list/delete — over whole byte vectors. See the `inmem` example.

- **Actions ✅** — provider-defined imperative operations (an `action "<type>"
  "<label>" {}` block triggered by a resource's `lifecycle { action_trigger { … }
  }`). Implement the `Action` trait over a `Config` model: `validate` + a defaulted
  `plan` (dry run) + a required `invoke` (the side effect), which streams progress
  to the host via `ctx.progress(...)`. Registered with `ProviderBuilder::action` /
  `action_with` / `dyn_action`. The runtime drives `ValidateActionConfig`,
  `PlanAction`, and the server-streaming `InvokeAction`. See the `aws_publish`
  example. This completes the tfplugin6 protocol surface.

- **Semantic equality / normalization ✅** — *quotient types*, not a diff-suppress
  closure. Model a value as a newtype whose constructor canonicalizes
  (`#[facet(opaque, proxy = String)]` with a canonicalizing `TryFrom`) and `==` on
  the representative is the equality; the planner keeps the prior value when a
  change stays within the equivalence class. Zero-wiring: `Resource::semantic_equality`
  auto-harvests the canonicalizers from the model's `SHAPE`. Verified by a service
  test driving `PlanResourceChange` (a case-only change to a `force_new` attr plans
  as no-change)

- **Cross-type state move ✅** — `Resource::move_state(source_type_name,
  source_state)` backs `MoveResourceState`, the provider side of a `moved {}` block
  that crosses resource types; the source state arrives untyped (its schema may be
  foreign) and the handler maps it onto the target model — engine-verified on the
  TS side (`moved {}` across types)

- **Resource identity ✅** — `#[facet(terraform::identity)]` marks the attributes
  forming a resource's stable identity (import-by-identity, cross-config tracking);
  the runtime projects identity data onto plan/apply/read/import off the returned
  value. Opt-in — verified by a real `tofu` apply/destroy and by Terraform 1.15's
  identity schema

- **List resources ✅** — a queryable enumeration of existing instances of the
  managed resource of the same type name. Implement `ListResource`
  (`list(config) -> Vec<ListItem<Model>>`) over the resource's `Model` (so identity
  + object type line up by construction) plus a `Config` query block; registered
  with `ProviderBuilder::list_resource` / `list_resource_with` (or `dyn_list_resource`).
  Verified end-to-end by **HashiCorp Terraform 1.15**'s `terraform query`

The SDK now implements the **entire tfplugin6 protocol surface** — the feature
list above is complete through Actions, the last protocol primitive.

### Known limits

- Numbers fit `i64`/`u64`/`f64` (no arbitrary precision beyond 64-bit) — matching
  the JSON value layer's own ceiling.
- `GenerateResourceConfig` (config generation for `plan -generate-config-out`) is
  the one RPC left stubbed; it is optional and not a capability gap.
- Not yet battle-tested in production.

## Workspace layout

| Crate | Role |
|-------|------|
| `terraform-value` | The `cty` type system, the dynamic `Value` tree, `Computed` and `TfValue` |
| `terraform-ir` | The provider IR: Terraform's concepts without the wire format |
| `terraform-attrs` | The `#[facet(terraform::…)]` attribute namespace |
| `terraform-reflect` | `facet::Shape` → IR |
| `terraform-tfplugin6` | Vendored protocol + IR → Terraform schema emitter + gRPC service |
| `terraform-runtime` | Provider/`Resource` API, gRPC service impl, planning, handshake/serve |
| `terraform-provider` | The public, author-facing facade |
| `terraform-codec` | `DynamicValue` codec (cty msgpack/JSON) + typed encode/decode |
| `terraform-macros` | Reserved for convenience derives |
| `contract-provider` | Test fixture: one resource per runtime ↔ Terraform core contract, driven by a real engine |
| `example-aws` | The reference provider — every primitive — plus the OpenTofu `tofu test` and Terraform 1.15 e2e suites |
| `example-fs` | A side-effecting provider (writes resource JSON files); subject of the TS iteration-sequence harness |
| `example-postgres` | A production-shaped template over a real PostgreSQL pool (roles/databases/schemas/tables + data sources); contract suite drives `tofu test` against Dockerized Postgres |

| Package / dir | Role |
|---------------|------|
| `packages/tofu-sdk` (`@tofu-sdk/core`) | Write providers in **TypeScript** — a napi-rs Node addon over the dynamic seam (`native/`) plus a typed Zod-based wrapper (`ts/`) |
| `harness/` | A TS (Vitest) iteration-sequence harness over `example-fs`: applies ordered config folders into one shared-state workspace and asserts the JSON the provider writes |

## Writing a provider in TypeScript

The Rust core is just one frontend on top of the `terraform-ir` + `Value` seam;
`@tofu-sdk/core` is another. You describe resources and data sources with a
**Zod** schema and async handlers — Zod gives you validation, inferred handler
types, *and* the `cty` schema (derived structurally) — and the Rust runtime
handles the whole plugin protocol. A TS provider is just a `node` script named
`terraform-provider-<name>`; no compiled binary.

```ts
import { z } from "zod";
import { Provider } from "@tofu-sdk/core";

const Bucket = z.object({
  name: z.string().meta({ forceNew: true }),   // disposition rides on the field
  arn: z.string().meta({ computed: true }),
  aliases: z.set(z.string()),                  // unordered → a cty set
});

await new Provider()
  .resource("aws_s3_bucket", {
    schema: Bucket,            // Zod → validation + inferred handler types + cty schema
    async create(planned) {    // planned.aliases is a Set<string>
      return { ...planned, arn: `arn:aws:s3:::${planned.name}` };
    },
    // read defaults to passthrough; update/delete/import are optional.
  })
  .serve();
```

**The Zod type defines everything** — structure, validation, handler types, *and*
the Terraform dispositions. Each one rides on its field via typed `.meta({ … })`
(`computed` / `forceNew` / `sensitive` / `writeOnly` / `deprecated` / `block` /
`set`), so a bad key is a compile error and "order must not matter" is just a
`z.set`. Here's a fuller provider: a `configure` step that builds an API client, a
repeatable nested `policy { … }` block, a computed+sensitive secret, a provider-
defined function, and a data source.

```ts
import { z } from "zod";
import { isKnown, Provider, UNKNOWN, type Diagnostic } from "@tofu-sdk/core";

const Policy = z.object({
  effect: z.string(),
  permission_groups: z.set(z.string()),     // unordered → cty set
});

const ApiToken = z.object({
  name: z.string(),
  policy: z.array(Policy).meta({ block: true }),     // HCL `policy { … }` blocks
  id: z.string().meta({ computed: true }),
  value: z.string().meta({ computed: true, sensitive: true }),  // the secret
});

const TokenLookup = z.object({
  id: z.string(),                           // the input…
  name: z.string().meta({ computed: true }), // …the computed output
});

let client: ApiClient;

await new Provider()
  .config({
    schema: z.object({ api_token: z.string().optional() }),
    async configure(cfg) {
      if (cfg.api_token === UNKNOWN) throw new Error("`api_token` is not known yet");
      client = new ApiClient(cfg.api_token ?? process.env.API_TOKEN!);
    },
  })
  .resource("example_api_token", {
    schema: ApiToken,
    async create(planned, ctx) {            // ctx: warnings / private state / cancel
      const created = await client.tokens.create(planned);
      // From here on a throw no longer orphans the token.
      ctx.checkpoint({ ...planned, id: created.id });
      ctx.warn("token minted", `id ${created.id}`);
      return { ...planned, id: created.id, value: created.secret };
    },
    validate(config): Diagnostic[] {
      // Values can still be unset or unknown here; `isKnown` narrows them.
      return isKnown(config.name) && config.name.length === 0
        ? [{ severity: "error", summary: "name must not be empty", attribute: ["name"] }]
        : [];
    },
  })
  // A provider-defined function: `provider::example::token_arn("id")`.
  .function("token_arn", {
    params: z.object({ id: z.string() }),
    returns: z.string(),
    async call({ id }) { return `arn:example:token:${id}`; },
  })
  .dataSource("example_api_token", {
    schema: TokenLookup,
    async read(query) {
      const token = await client.tokens.get(query.id);
      return { ...query, name: token.name };
    },
  })
  .serve();
```

**The TypeScript frontend is at full parity with the Rust core** — every
dynamic-seam primitive is wired: resources (full lifecycle +
`upgrade`/`import`/`validate` + `modifyPlan` + `moveState`), singular and plural
data sources (`dataSource` / `dataSourceList`), provider config (with its own
`validate`), **ephemeral resources**, **provider-defined functions** (`function` /
`functionVariadic`), **list resources** (`listResource`, driven by `terraform
query`), **state stores** (`stateStore`), **resource identity** (the `identity`
disposition), **actions** (`action`, streaming progress via `ctx.progress`),
nested blocks, sets, every disposition via `.meta()`, the handler `ctx` (warnings /
private state / cancellation), and semantic-equality normalization (a
`z.transform` quotient field auto-suppresses diffs). A complete, *real-backend*
example — a Cloudflare provider talking to the live `cloudflare` SDK — is in
[`packages/tofu-sdk/examples/cloudflare-provider.ts`](packages/tofu-sdk/examples/cloudflare-provider.ts).
Build and test with `pnpm build` / `pnpm test` (drives a real `tofu`).

## Developing

A Nix flake provides the full toolchain — Rust, `protoc`, **OpenTofu 1.12**
(`tofu`), **HashiCorp Terraform 1.15** (`terraform`), and the Node toolchain for
the TypeScript frontend:

```bash
nix develop
cargo test --workspace                     # Rust + the engine-backed suites
cd packages/tofu-sdk && pnpm test          # the @tofu-sdk/core binding
```

The e2e suites drive a **real engine** over the plugin protocol, so one must be on
`PATH` (the dev shell provides both):

- `contract-provider/tests/engine.rs` pins what core and the runtime expect of each
  other (convergence, defaults, replacement, failure states).
- `example-aws/tests/tofu/*.tftest.hcl` + the schema contract test run against
  **OpenTofu** (`tofu test`).
- `example-aws/tests/terraform_engine.rs` runs the newer surfaces — list resources
  (`terraform query`), state stores, resource identity, and actions — against
  **Terraform 1.15**, which surfaces schemas OpenTofu 1.12 drops.
- `packages/tofu-sdk/test/*.test.mjs` drives the TS provider through both engines.

## License

MIT OR Apache-2.0
