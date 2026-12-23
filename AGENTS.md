# Agent / contributor guide

Working notes for anyone (human or agent) hacking on `tofu-sdk-rs`. For the
user-facing pitch and example, see [README.md](README.md).

## What this is

A clean-room Rust SDK for Terraform/OpenTofu providers. The guiding rule:

```text
Rust types → facet reflection → provider IR → Terraform tfplugin6 backend
```

The **provider IR** (`terraform-ir`) speaks Terraform's concepts on purpose
(`force_new`, state stores, `cty` types); what stays out of it, and out of the public
API, is the wire: protobuf, msgpack, gRPC.

## Environment

This repo uses a Nix flake dev shell that pins the whole toolchain. **Run every
command inside it:**

```bash
nix develop --command bash -c 'cargo test --workspace'
# or, interactively:
nix develop
```

It provides Rust 1.96, `protoc` (with `PROTOC` set, for the gRPC codegen),
OpenTofu 1.12 (`tofu`), **HashiCorp Terraform 1.15 (`terraform`)** — a second
interop engine for the newer protocol surfaces (list resources / state stores /
resource identity) that OpenTofu 1.12 drops from `providers schema -json`; it is
BSL-licensed, so the flake sets `allowUnfree` — and cargo extras (`nextest`,
`expand`, `llvm-cov`). `.envrc` (`use flake`) auto-loads it with direnv.

Before committing, keep it green:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets   # must be warning-free
cargo test --workspace
```

## Crate layout & dependency direction

```
terraform-value     cty Type, dynamic Value tree, the Computed/TfValue field types
                    (`facet` feature: derives + `wrapper_of`; off by default)
terraform-ir        provider IR  (depends on value only)
terraform-attrs     the `terraform` facet attribute namespace (its own crate, see below)
terraform-reflect   facet::Shape -> IR
terraform-codec     cty DynamicValue codec (msgpack/JSON) + typed encode/decode (facet Peek/Partial)
terraform-tfplugin6 vendored proto + generated gRPC + IR -> Terraform schema emitter
terraform-runtime   Resource trait, gRPC service impl, planning, handshake/serve
terraform-provider  public author-facing facade (re-exports)
terraform-macros    reserved (empty)
contract-provider   test fixture: one resource per runtime <-> core contract, with
                    tests/engine.rs driving it through a real engine
example-aws         example provider binary + the real-tofu contract tests
example-fs          side-effecting example provider (writes resource JSON files);
                    subject of the TS iteration-sequence harness
example-postgres    production-shaped template provider over a real PostgreSQL
                    (deadpool-postgres pool): roles/databases/schemas/extensions/
                    tables + 2 data sources. Contract suite spins Postgres up in
                    Docker and drives `tofu test` (needs docker + tofu on PATH)

packages/tofu-sdk   @tofu-sdk/core — write providers in TypeScript
  native/           napi-rs Node addon (cdylib) over the dynamic seam
  ts/               typed wrapper compiled to dist/

harness/            TS (Vitest) iteration-sequence harness over example-fs:
                    applies ordered config folders into one shared-state
                    workspace and asserts the JSON files the provider writes
```

Keep `terraform-ir` free of wire concerns. All Terraform-specific
mapping lives in `terraform-tfplugin6` (the "backend").

## Frontends & the dynamic seam

The facet path (`terraform-reflect` + the typed `Resource`/`DataSource` traits)
is **one frontend** over a dynamic seam: the IR (`terraform-ir`), the
dynamic `Value` (`terraform-value`), the JSON/msgpack codec (`terraform-codec`,
incl. `encode_json`/`decode_json`), and the erased handler traits
(`DynResource`/`DynDataSource`/`DynConfigure`). Nothing below the erasure ever
sees a facet-derived user type — `plan.rs` and `service.rs` operate purely on IR
+ `Value`.

`ProviderBuilder` exposes that seam directly: `dyn_resource` / `dyn_data_source`
/ `dyn_ephemeral` (hand-built `Block` + erased handler) and `dyn_provider_config`
/ `dyn_configure`. The **Node binding** (`packages/tofu-sdk/native`) is built
entirely on it — it builds the IR from a JS schema description and implements the
erased traits (`DynResource`/`DynDataSource`/`DynEphemeral`/`DynConfigure`, plus
`DynValidateConfig` for a provider-config `validate` hook and `DynFunction` for
provider-defined functions) by calling async JS handlers over
`ThreadsafeFunction<String, Promise<String>>`, marshalling `Value` ⇄ JSON through
facet (never hand-rolled). Functions take a signature JSON (ordered cty `params`,
optional `variadic`, `return`) and receive their already-decoded arguments as a
positional JSON array. The **handler `Ctx`** is threaded to resource/data-source
handlers via a `{ ctx: { call, private, cancelled }, value }` request envelope and a
`{ value, ctx: { warnings?, progress? } }` response (`call_with_ctx` in the addon) —
the TS analog of Rust's `&mut Ctx`. `setPrivate` and `checkpoint` don't wait for the
response: they call into the addon with the `call` id, so they count even if the
handler then times out. On `StopProvider` the addon aborts the call's `ctx.signal`
through `onCancel` and **keeps waiting for the handler**: JS can't be stopped from
outside, so abandoning it would orphan whatever it goes on to create. All schema shaping
(singular/plural data sources, search keys, function signatures) stays in JS; Rust
stays schema-agnostic. Variadic functions register through the same `function`
method with a `variadic` element in the signature JSON (the service decodes args
past the fixed params with the variadic type; the JS wrapper splits the positional
array into fixed params + the `rest` tail). **`modify_plan`** is wired
(`JsResource::modify_plan` → a JS `modifyPlan` returning `{ replace, unknown,
keepPrior }` paths). To support the keep-prior lever for the dynamic seam,
`PlanModifications` gained a `keep_prior: Vec<Path>` (a typed author can use it
too) and `apply_modifications` now takes `&prior` to reset those paths.
**Semantic equality** then rides `modify_plan`: a TS `z.transform` field is a
quotient type whose cty derives from its input (`ctyFromZod` follows the `pipe`'s
`in`), and the TS `resource()` wrapper auto-harvests it — running the transform on
prior vs proposed and adding equal fields to `keepPrior` (the TS mirror of
`Canon::harvest`; the canonicalizer stays in JS, no async hop). **`move_state`**
(cross-type `moved {}`) is wired too: an optional `moveState(sourceTypeName,
sourceState, ctx)` resource hook over the defaulted `DynResource::move_state`
seam — `JsResource::move_state` sends `{ sourceTypeName, sourceState }` through
the ctx envelope (`call_with_ctx`) and decodes the handler's result under the
target model's cty; the source state is forwarded untyped (foreign schema). It is
verified by an engine-level (`tofu`) test — `test/e2e.test.mjs`'s "migrates state
across resource types via a moved block". **Resource identity** is wired too: an
`identity` field disposition (TS `.meta({ identity })` / `identity: [...]` array)
becomes an `IdentitySchema` the addon builds (`identity_from_schema_json`) and
passes through the new `ProviderBuilder::dyn_resource_with_identity` seam (which
replaced `dyn_resource`'s hardcoded `identity: None`). No `DynResource` method is
added — the runtime projects identity straight off the returned `Value` via the
identity attribute names (`known_identity_data`), so the seam stays value-only.
Verified by `test/e2e.test.mjs`'s "projects a resource identity into state" (the
engine drops identity from `providers schema -json` in 1.12.1, so the test asserts
the identity `tofu show -json` records in state). **List resources** and **state
stores** are wired too (`JsListResource`/`dyn_list_resource`,
`JsStateStore`/`JsStateBackend`/`dyn_state_store`): TS `listResource` (model schema
→ object type + identity, a `config` Zod object → the `list {}` query block) and
`stateStore` (`configure` → a `StateBackend` of byte/lock ops). **The binding is
now at full dynamic-seam parity.** These newer surfaces are verified against
**HashiCorp Terraform 1.15** (`test/e2e-tf.test.mjs`) — it surfaces
`list_resource_schemas`/`state_store_schemas`/`resource_identity_schemas` in
`providers schema -json` and drives `terraform query`, all of which OpenTofu 1.12.1
drops; the dev shell ships both engines. Driving `terraform query` also required
the runtime to implement **`ValidateListResourceConfig`** (`service.rs`; was an
`unimplemented_unary!` stub), which the engine calls before listing. The ephemeral seam is the
one place the binding reaches the ambient `Ctx` (via the public `current_ctx()`):
`open` returns `{ result, private?, renewAt? }` and the addon writes private/
renewAt onto the ctx (the service reads them back), while `renew`/`close` receive
the private handle string. Build/test it with `pnpm build` / `pnpm test` inside the dev
shell (it shells out to `cargo`, which needs `PROTOC`); `pnpm test` drives a real
`tofu` through `examples/aws-provider.cjs`.

Schemas in the TS layer are **Zod** objects, derived to cty by a **pure,
native-free module** (`ts/schema.ts` — unit-tested via `dist/schema.js` in
`test/schema.test.mjs`, no addon/engine needed): `z.infer` gives the handler
types and `safeParse` validates handler output. The cty type is read **directly
from the Zod type** via Zod 4 introspection (`_zod.def`), *not* `z.toJSONSchema`
— deliberately, because `z.toJSONSchema` *throws* on the two constructs the
design law uses: `z.set` ("Set cannot be represented in JSON Schema") and
`.transform` ("Transforms cannot be represented…"). Reading the Zod type directly
makes the **algebraic design law carry to the TS frontend**: **`z.set(T)` →
cty `set` (unordered)**, the Zod analog of choosing `HashSet<T>` over `Vec<T>`
(order-must-not-matter expressed by the type, so Terraform's structural diff is
order-insensitive for free — no dedup code). A **scalar** `z.set` rides as a JS
`Set` and is marshaled to/from the JSON array on the wire (`reviveSets` on input,
`toWireJson`/`setReplacer` on output, applied at every handler boundary in
`index.ts`); `z.set` of *objects* is rejected (a JS `Set` can't dedup by value).
`z.array` stays an ordered `list`, `z.record` a `map`. **Dispositions live on the
Zod field, not in out-of-band arrays** — the "algebraic types define everything"
direction. Each field's `.meta({ computed/forceNew/sensitive/writeOnly/deprecated/
block/set })` is read by `peel()` (which gathers `.meta()` across wrappers like
`.optional()`) and typed by augmenting Zod's `GlobalMeta` with `TfMeta`, so a bad
key is a compile error. The legacy `(keyof z.infer<S>)[]` disposition *arrays*
(`computed: [...]`, `blocks: [...]`, …) still work and are merged in. `block`
names object / array-of-object / set-marked-array fields to emit as nested
**blocks** (`single` / `list` / `set` nesting; the addon's
`block_from_schema_json` parses the `blocks` JSON into IR `NestedBlock`s). So the
TS frontend gets HCL `name { … }` blocks without the facet `terraform::block`
marker — see `examples/cloudflare-provider.ts` (every disposition on its field).
- **Quotient types / semantic equality reach TS too** (the other half of the
  design law — a *quotient* type whose constructor canonicalizes, so `==` on the
  representative is the equality — `#[facet(opaque, proxy = String)]` on the Rust
  side). The Zod expression is **a `z.transform` used as the tail of a pipe**
  (`z.string().transform(...)` — parse-don't-validate); its cty derives from the
  pipe's `in` (`ctyFromZod` follows `d.in`), so the quotient is a real schema
  field. A bare standalone `.transform` (no `in`) is still rejected by
  `ctyFromZod` with a clear "use it as the tail of a pipe" error. Diff
  suppression rides **`modify_plan`, entirely in TS** — deliberately *not* the
  Rust `Canon`/`keep_prior` seam, so there is no async hop into JS: the TS
  `resource()` wrapper auto-harvests quotient fields (`transformFields` in
  `ts/schema.ts`) and, in its `modifyPlan` shim (`ts/index.ts`), runs the
  transform on prior vs proposed and pushes equal fields onto `keepPrior` (the TS
  mirror of `Canon::harvest`; `PlanModifications` gained `keep_prior` so the
  dynamic seam can express it). The canonicalizer stays in JS and runs
  synchronously, so the threadsafe-function seam is untouched.

**Packaging is a single self-contained file.** A provider needs to be an
executable named `terraform-provider-<name>`; for Node that's a shebang'd JS file
(no compiled binary), and `.serve()` does the whole go-plugin handshake in Rust.
Authors use the `@tofu-sdk/core/tsdown` preset (`ts/tsdown.ts`,
`defineProviderBundle`): `npx tsdown` bundles the provider + all deps **and** the
native addon into one executable — the `*.node` is base64-inlined and `dlopen`ed
from `$TMPDIR` on first launch (no sidecar), the shebang is generated, and +x is
set. This requires the dist loader to be a **static** `require("../binding/index.js")`
(not the old dynamic `createRequire(join(__dirname, …))`) so a bundler can follow
it; keep it static. The preset is exposed via the package.json `exports` subpath
`./tsdown`. See README "Shipping the provider" and `examples/tsdown.config.mjs`.

## Conventions & gotchas (read before changing these)

- **facet comes from crates.io** (`facet = "0.46"`, resolving to 0.46.5).
  `facet-reflect 0.46.5` is now published, so the `reflect` feature
  (Peek/Partial) resolves without a git source or a `[patch.crates-io]`
  override. (Historically we pinned the git repo because `facet-reflect 0.46.5`
  was unpublished — that's fixed.)
- **No serde — JSON is `facet-json` + `facet-value`.** All JSON (the cty
  type-constraint encoding and cty JSON state) goes through `facet-json`
  (typed (de)serialize) and `facet-value` (its dynamic `Value`). These live in
  the `facet-format` repo (split out of the facet monorepo); we take them from
  crates.io (`= "0.46"`). Their transitive facet-* deps are `^0.46` and unify
  on facet-core 0.46.5 alongside the main `facet` crate. cty<->JSON lives on
  `terraform_value::Type` (`to_cty_json_bytes` / `from_cty_json_bytes`).
- **`terraform-attrs` is a separate crate on purpose.** A facet
  `define_attr_grammar!` emits a `#[macro_export]` dispatcher that cannot be
  used by path within its own crate (rust-lang/rust#52234). Authors alias it as
  `terraform` (re-exported via `terraform-provider`).
- **Resource type names come from the model, not the builder.**
  `ProviderBuilder::resource` / `resource_with` take no name; it is resolved by
  `terraform_reflect::resource_name::<Model>()` — an explicit
  `#[facet(terraform::resource("aws_s3_bucket"))]`, else `snake_case` of the
  struct identifier. Because `resource("…")` now carries a payload, it is a
  *struct-payload* attribute, so any crate that writes the
  named form must depend on `terraform-attrs` directly (bare
  `#[facet(terraform::resource)]` still works through the re-export alone).
  Data sources work the same way: `data_source` / `data_source_with` resolve the
  name via `data_source_name` (explicit `#[facet(terraform::data_source("name"))]`
  or `snake_case`), and the plural `data_source_list` / `_with` append an `s`
  (`data_source_list_name`) — so one model backs both a singular `aws_s3_bucket`
  and a plural `aws_s3_buckets`. Irregular plurals aren't handled (the rule is a
  literal `+ "s"`); name a plural-only model's marker so `+ "s"` lands right
  (e.g. `data_source("server")` → `servers`).
- **`reflect` feature**: `terraform-codec` enables facet's `reflect` feature for
  `Peek`/`Partial`.
- **Decoding a `Def::Map` (`HashMap`) uses `begin_key`/`begin_value`, not
  `begin_object_entry`.** The latter is `Def::DynamicValue`-only and errors
  ("begin_object_entry can only be called on DynamicValue types") on a real map.
  See `fill`'s `Def::Map` arm in `terraform-codec/src/typed.rs` (regression test:
  `decodes_map_fields_via_key_value_frames`).
- **An attribute has one `Disposition`**, an enum in the IR, not
  required/optional/computed/write_only flags. `Default(value)` publishes as
  optional + computed in managed schemas and plain optional in config-only ones
  (`SchemaRole` in `emit.rs`): core lets a planned value differ from config only on a
  computed attribute, and rejects computed attributes in config blocks.
- **Walk schemas through `Fields`** (`Block::fields()`). Its `children()` yields nested
  blocks *and* nested attributes; matching on `nested_blocks` alone is how write-only
  values inside nested attributes once went unstripped.
- **`force_new` is a plan behavior, not a schema property** — it is reflected
  but emitted as `requires_replace` during `PlanResourceChange`, never into the
  schema. It works at any depth; a change inside a collection is reported at the
  collection's path. On a plain (non-block) struct field it is a build error.
- **The planner decides against `config`, not `proposed_new_state`.** Only the config
  tells "the user set this" from "carried over from prior". Defaults apply where
  config is null; a replacement is planned from config, as a create; computed
  attributes without a value go unknown only if something else changed (a computed
  attribute may legitimately stay null). Sets are
  rebuilt from config (`plan_sets`), taking computed values from the prior element with
  the same settings (a maximum matching, since unset optional + computed attributes fit
  anything): core pairs elements without knowing our defaults and gets it wrong. Block
  elements that a default makes equal collapse into one, at any depth; in a set-nested
  attribute that is an error (computed fields or not), because core counts those.
- **Stored state may predate an attribute's default.** Handlers get such state with the
  default filled in (`with_defaults`), so read/update/delete can't fail on it, and a
  missing default never forces replacement. A refresh is believed: a handler that just
  echoes its input thereby adopts the default without a diff, which beats replacing
  objects because an API reported the default as the real value. Any other new
  non-`Option` field needs a `SCHEMA_VERSION` bump and `upgrade`.
- **Results keep the user's spelling.** Decoding canonicalizes quotient fields, but core
  compares results byte for byte, so `normalize::keep_spelling` (TS: `keepSpelling`)
  restores the planned/current spelling where both are the same member. A set
  element takes what fits from every given one, the most similar last (settings count before computed values), rather than from
  "its own": a refresh may have changed anything about it, and a wrong guess would lose
  the spelling, which can force a replacement.
- **Diagnostics are not redacted**, so no error may quote an attribute's value.
- **Private state: plan requests carry it in `prior_private`**; `planned_private` is
  what we return and what apply receives. Errors return it too, or core drops it.
- **`write_only` is a schema flag *and* runtime behavior.**
  `#[facet(terraform::write_only)]` requires an `Option<_>` field (prior state always
  holds null for it). The real value never persists: `write_only.rs` `strip`s it from
  the planned and every returned state (incl. import/move/upgrade), and `merge_from_config` pulls it from the
  apply-time **config** into the planned value so `create`/`update` still see it. All
  below the typed trait, so the Node binding needs nothing special.
- **Nested blocks come only from `#[facet(terraform::block)]`.** A field without
  it that happens to be a struct/`Vec<struct>` stays an *object/list attribute*
  (assigned with `=`); the marker is what makes `terraform-reflect` emit a
  `NestedBlock` (HCL `name { … }`). The IR, the `tfplugin6` emitter, and the
  codec already handle blocks — a block is just an object/list/set/map on the
  wire — so block support lives entirely in `reader.rs::nested_block_from_field`.
  `plan.rs::mark_computed_unknown` now **recurses into nested blocks**, so a
  *computed* attribute inside a block is marked unknown correctly. Required-ness
  of a *single* block is read from the type: a bare struct is a **required**
  single block (`min_items = 1`), an `Option<struct>` is optional
  (`min_items = 0`); collection blocks are always `min_items = 0` (a `NestedBlock`
  now carries `min_items`/`max_items`, emitted by `tfplugin6`). The **singular**
  data-source projection (`reflect_data_source`) keeps a `block` field as a
  read-only nested block (every inner attribute computed, `min_items` 0) instead
  of collapsing it to an object attribute; the **plural** projection still renders
  it as an object attribute inside the computed `results` `list(object(...))`,
  since a repeated HCL block can't be a list element.
- **Decoding is strict.** An unknown, a null on a non-`Option`, or an integer that
  doesn't fit is a `TypedError` with the attribute's path, never a zero value. The
  types that hold an unknown are `Computed<T>` (provider-produced; the type *is* the
  computed disposition, there is no marker) and `TfValue<T>`, recognized by
  `terraform_value::wrapper_of`. Null into `Computed<T>` means "not produced yet";
  into `Computed<Option<T>>` it is a value.
- **Hooks that run before values are known take a `Draft<M>`** (`draft.rs`):
  `validate`, `modify_plan`, an action's `plan`. `complete()` or per-field `get()`.
- **`validate` has no `self`** in any typed trait. It is registered as a function
  pointer (`Provider::validator`) at build time, so meta-backed handlers are
  validated before `ConfigureProvider`.
- **A `Computed` a handler leaves unknown is an error** after create/update, data
  source read and ephemeral open. In read/import/upgrade/move results it becomes
  null, which is how state spells "no value (yet)".
- **Failures keep state.** `ResourceCtx::checkpoint` records progress in the ctx sink,
  so it survives an `Err`, a panic and a timeout alike; without one, state stays at
  prior.
- **Attribute defaults** come from `#[facet(terraform::default("…"))]` (a
  struct-payload attr → its consumer crate needs `terraform-attrs` directly), parsed
  against the attribute's cty type (a bad literal is a build error). The field can be a
  plain `T`. Also applied to data source, ephemeral and config-only blocks when the
  service decodes them (`decode_config`). TS: `z.default(…)`. IR types are `PartialEq`
  but **not `Eq`** (a default holds a `Value`, hence `f64`).
- **`Resource::modify_plan`** runs after the mechanical plan and returns
  `PlanModifications` — attribute **`Path`s** to force-replace / mark unknown
  (`Path::root().attribute(..).index(..).key(..)`; a bare `&str`/`String` is the
  top-level case via `From`). `apply_modifications` (`plan.rs`) walks the planned
  `Value` along each path (`set_at_path`; unresolvable steps are no-ops) and emits
  protocol `AttributePath`s for replacements. The `DynResource::modify_plan`
  signature still passes `Value`s, so it stays a defaulted seam method. It is not
  called for a destroy. `keep_prior` paths are applied to the planner's *inputs* and
  the plan is redone, so a replacement only they caused goes away too.
- **Resource identity** is a type-driven projection: `#[facet(terraform::identity)]`
  on a field (it keeps its normal disposition) adds it to the resource's
  `IdentitySchema` (`reflect_resource` → `emit_identity_schemas`). The runtime
  returns identity data via `known_identity_data` on plan/apply/read/import, but
  **only when every identity key is known** — an unknown computed key (e.g.
  plan-on-create) omits the identity, just like a computed attribute. Opt-in (no
  marker → no identity → unaffected). `UpgradeResourceIdentity` is a passthrough
  (identity stays version 0). The dynamic seam carries identity too:
  `dyn_resource_with_identity` takes an explicit `Option<IdentitySchema>` (plain
  `dyn_resource` delegates with `None`), used by the Node binding to declare a
  resource identity without reflection — the runtime still projects it off the
  returned `Value`, so no seam handler method is involved.
- **`Resource::move_state`** backs `MoveResourceState` (cross-type `moved {}`). The
  `source_state` is the *source* resource's raw stored state decoded **untyped**
  (`decode_json_value`, like `upgrade`) — its schema may be foreign — so the
  handler matches on `source_type_name` and maps the dynamic value onto its model.
  Defaulted to an "unsupported" error; defaulted `DynResource::move_state` keeps
  the Node binding unaffected.
- **`timeouts {}` is a plain nested block + runtime enforcement, not a schema
  concept** (`terraform-runtime/src/timeouts.rs`). Authors embed
  `terraform_runtime::Timeouts` (fields `create`/`read`/`update`/`delete`, all
  `Option<String>`) as `#[facet(terraform::block)] timeouts: Option<Timeouts>`; it
  reflects like any optional single block. The runtime reads the deadline off the
  dynamic `Value` (NOT the typed model) — `timeouts::for_operation(value, op)` —
  before dispatch and wraps the handler in `timeouts::bounded` (a
  `tokio::time::timeout`) *inside* the panic-guard/ctx scope, so an overrun becomes
  an error `Diag` and cancellation/warnings still apply up to the deadline.
  create/update read from the planned state, delete from prior, read from current.
  Durations are Go-style (`time.ParseDuration`); absent/blank/zero/unparseable =
  unbounded. The seam is untouched (the binding never sees a `Timeouts`).
- **Semantic equality is a *quotient type*, not a diff-suppress closure** (roadmap
  3.6, `terraform-runtime/src/normalize.rs`). Terraform *core* owns the structural
  diff, so the provider's only lever is to plan the **prior** value when the new
  value is semantically equal. `keep_prior` does exactly that *before* `plan.rs`
  (store-raw: it writes the prior bytes, never a third value, so no "inconsistent
  result"). The canonicalizer comes from the field's type via `string_quotient::<T>()`
  (a type's `TryFrom<String>`/`TryFrom<&T>` — the same conversions
  `#[facet(opaque, proxy = String)]` uses), assembled into a `Canon` returned from
  the defaulted `Resource::semantic_equality` (forwarded through the `DynResource`
  seam → Node binding unaffected). **Now zero-wiring.** The codec bridge exists:
  `terraform-codec` drives facet's container-level proxy vtable
  (`convert_in`/`convert_out` via `begin_custom_deserialization_from_shape` /
  `custom_serialization_from_shape` in `typed.rs`) and `terraform-reflect`'s
  `map_type` maps an `opaque+proxy` field to its proxy's cty type — so a quotient
  type round-trips through the codec and **is a real model field** (decode runs the
  canonicalizing `TryFrom`, encode renders it back). On top of it,
  `Resource::semantic_equality` **defaults to `Canon::harvest::<Self::Model>()`**:
  `harvest` (`normalize.rs`) walks `M::SHAPE`, finds top-level quotient fields
  (`quotient_inner` peels `Option`) and builds each canonicalizer from the
  type-erased `terraform_codec::canonicalize_through_shape` (a shape-driven codec
  round-trip via `Partial::alloc_shape`). So a quotient model field needs no code;
  override only to add canonicalizers reflection can't see. The `Canon` is built
  once in `ResourceAdapter::erased` and cloned per plan. `keep_prior` + `harvest`
  recurse into **single** nested blocks (`Struct`/`Option<Struct>`). Repeated
  (list/set) blocks are deliberately NOT handled with bespoke matching — see the
  **"Equality is `PartialEq`"** law below. The right answer is never "write code
  to align/dedup elements"; it is that the element is a quotient type and the
  collection is the data structure whose `PartialEq` already means what the author
  intends (a `HashSet` when order must not matter, a `Vec` when it must). If we
  ever close this, do it by canonicalizing through the model `SHAPE` at the
  whole-value level + one `PartialEq`, never by hand-rolled element matching.
- **DESIGN LAW — Equality is `PartialEq`; the author's types are the source of
  truth.** This is an algebraic-data-types codebase, not a Go one. If two values
  should compare equal, that must fall out of `PartialEq` on a well-chosen type —
  never from a bespoke comparison function, element-matching loop, dedup pass, or
  "ignore the order" helper. If you catch yourself writing matching logic, you
  picked the wrong data structure. **And the SDK must never *impose* a semantic
  the author didn't ask for:** the provider declares meaning through its data
  types, and the runtime honors that faithfully. Had we matched repeated blocks
  positionally or set-wise in the runtime, an author who legitimately needs
  *ordered* blocks (firewall rules, pipeline stages, route priority — modeled
  `Vec<Block>` exactly to make order load-bearing) would be silently broken with
  no way to opt out. Whether order matters is the author's call, expressed by
  `Vec` vs `HashSet` — not ours to decide. Worked examples:
  - **Order must not matter → `HashSet<T>`, not `Vec<T>`.** Two repeated blocks
    `someblock { a = "a" }` / `someblock { a = "b" }` whose order is irrelevant
    are modeled `HashSet<SomeBlock>`; `PartialEq` on the set is then order-
    insensitive for free. Reaching for `Vec` and then writing code to ignore
    order is the anti-pattern.
  - **"Semantically equal" strings → a quotient newtype** (`#[facet(opaque,
    proxy = String)]` with a canonicalizing `TryFrom`), so `==` on the
    representative is the equality. **Parse, don't validate**: do the
    canonicalization at the parse boundary and equality is already correct.
  Encode the invariant in the type; reach for the type system before reaching for
  imperative logic.
- **Numbers are `Value::Number(Number)` where `Number` is `I64 | U64 | F64`**
  (`terraform-value`). The full signed+unsigned 64-bit integer range round-trips
  losslessly through msgpack and cty JSON; only truly arbitrary precision (beyond
  64-bit, matching `facet-value`'s own `VNumber` ceiling) is out of reach. The
  codec keeps integers in their exact case; the lossy step is only at the typed
  boundary when an author's declared field type can't hold the value. `Number`
  equality is by mathematical value across cases (`I64(3) == F64(3.0)`), so IR
  types stay `PartialEq` but not `Eq` (a `default` may hold an `F64`).
- **auto-mTLS is server-auth-only.** tonic's `client_ca_root` is
  go-plugin-incompatible (advertises CA-name hints; the Go client then withholds
  its cert). We terminate TLS ourselves (tokio-rustls), present + advertise a
  self-signed CA cert that the host pins, and do not require a client cert. See
  `terraform-runtime/src/tls.rs`.
- **Do not watch stdin for shutdown** — non-interactive launches inherit a
  closed stdin and would exit before the host connects. The host asks for shutdown
  through go-plugin's `GRPCController` (`serve.rs`); a plugin that ignores it costs two
  seconds per launch, several launches per run. SIGTERM works too, and cancels handlers.
- **SIGINT must be ignored, not obeyed.** Ctrl-C reaches the whole process group; the
  host then still sends `StopProvider` and awaits in-flight work. In
  Node, `serve()` also has to replace the default signal handlers (they re-raise, and
  tokio chains to them: an endless loop), and handlers are weak `ThreadsafeFunction`s so
  the process can exit.
- **`GetProviderSchema` must always include a provider block** (empty if the
  provider takes no config) or Terraform errors "missing provider schema".

## How a resource works

Authors implement the async `Resource` trait over a `#[derive(Facet)]` `Model`
(`create` required; `read`/`update`/`delete` have defaults). Every handler takes
a `Ctx` (`ctx.rs`; `create`/`update` get a `ResourceCtx<Model>` that derefs to it) — success-path warnings (`ctx.warn`), per-resource
private state (`ctx.private` / `ctx.set_private`), and cancellation
(`ctx.is_cancelled` / `ctx.cancelled`). The runtime wraps each handler in an
erased `DynResource` (`resource.rs`) that decodes the dynamic `Value` into the
model, calls the typed method, and encodes the result back. The gRPC service
(`service.rs`) dispatches by type name and drives the codec; the planning engine
lives in `plan.rs`.

The `Ctx` is **injected ambiently** via a task-local (mirroring the existing
cancellation scope): the service's `run`/`run_diags` install it around the
dispatch and read its outputs back afterwards (`with_ctx`), and the adapter pulls
it with `current_ctx()` to pass to the typed handler. So the **erased
`DynResource`/`DynDataSource` seam is unchanged** — the Node binding and other
dynamic-seam frontends need no change; they just don't see a `Ctx`. A handler
called outside a dispatch (a direct unit test) gets a detached `Ctx` (outputs go
nowhere, never cancelled, no private state).

Data sources mirror this with two types: `Query` (the inputs, dispositions read off
its fields like any config) and `Model` (what comes back, possibly the resource's).
`reflect_data_source::<Query, Model>` makes every other model field computed and
rejects a query field the model lacks, since state must echo it.
`reflect_data_source_list` publishes `Query` plus a computed
`results = list(object(<model>))`; there the query can hold filters the model has no
field for.

**Provider-defined functions** (`function.rs`) are pure: an author implements
`Function` over a `Params` struct (fields = ordered positional parameters) and an
`Output` type, registered with `ProviderBuilder::function("name", impl)`. They
need no `configure` (no meta), so they are always eager. `reflect_function`
(`terraform-reflect`) builds the `FunctionSignature` IR — each field maps to a
`Parameter` (name + cty type; `allow_null` from `Option`/`TfValue`), `Output` to
the return type. **Variadic** functions use a separate `VariadicFunction` trait
(`Params` struct for the leading params + a `VarArg` element type +
`call(params, rest: Vec<VarArg>)`), registered with `function_variadic`; the
type system enforces "exactly one variadic, always last, uniform type" — no
marker, the same type-driven spirit as deriving required-ness from `Option`.
`reflect_variadic_function` emits the `variadic_parameter`, and `CallFunction`
decodes any args past the fixed params with the variadic type (the adapter splits
them into the `Vec`). The `tfplugin6` emitter
publishes them in both `GetProviderSchema` and `GetFunctions` (`emit_functions`),
and `service.rs` handles `CallFunction`: it decodes each argument with its
parameter's cty type, the erased `DynFunction` adapter assembles them into the
`Params` object (zipping by field name) and calls the typed handler, and the
result is encoded with the return type. Panics are contained as a
`FunctionError`. The whole path is exercised end to end by
`functions.tftest.hcl` (real `tofu` calling the function through an output).

Both shapes erase to `DynDataSource` (`data_source.rs`) and dispatch on
`ReadDataSource` (`service.rs`). Resources and data sources share a type-name
namespace per provider — `resource "aws_s3_bucket"` and `data "aws_s3_bucket"`
coexist (separate maps in the IR `ProviderSchema`); a plural data source
conventionally takes the plural name (`aws_s3_buckets`).

**Ephemeral resources** (`ephemeral.rs`) are a *separate* primitive, not a
managed resource with a flag — they have their own IR (`EphemeralSchema`,
`ProviderSchema.ephemeral_resources`), their own schema slot
(`ephemeral_resource_schemas` + `GetMetadata.ephemeral_resources`), and their own
RPCs (`Open`/`Renew`/`Close`/`ValidateEphemeralResourceConfig`, all wired in
`service.rs`). An author implements the typed `Ephemeral` trait
(`open`/`renew`/`close`/`validate`) over a `#[facet(terraform::ephemeral("name"))]`
model — `reflect_ephemeral` projects it like a resource block (plain fields are
config inputs, `Computed` fields the result `open` fills; there's no version, no
drift, no search keys). Registered with `ProviderBuilder::ephemeral` /
`ephemeral_with` / `dyn_ephemeral` (mirroring resources/data sources, incl. the
meta-backed factory + dynamic seam). Gotchas worth knowing before touching this:
- **`open` runs during plan *and* apply**, so it must be plan-safe; that's
  exactly why it can't be auto-derived from a managed resource's create (which
  never runs at plan time). It's the ephemeral analog of a data-source read.
- **`Renew`/`Close` receive only the private bytes** (`type_name` + `private`) —
  no config, no result. Whatever they need is stashed via `Ctx::set_private` in
  `open`. The existing `Ctx` private plumbing carries it; `renew` echoes the
  incoming private back if it doesn't rewrite it (see `service.rs`).
- **`renew_at`** (a `google.protobuf.Timestamp`) is set by `open`/`renew` via
  `Ctx::set_renew_at`/`renew_after`; it rides on `CtxOutputs.renew_at` and is
  converted in `service.rs::to_timestamp` (needs `prost-types`).
- **`EphemeralFromResource<R>`** is the opt-in auto-derive: it `impl`s `Ephemeral`
  for any `Resource` (Open = create, Close = delete), serializing the created
  model and the private state `create` set into its own (via `facet_json`) so `close`
  can reconstruct both for `delete`. No renew; the created object leaks on interrupt —
  for cheap, reversible resources only.
- **An interrupted run does not close open ephemerals.** Neither engine sends
  `CloseEphemeralResource` after a Ctrl-C (OpenTofu 1.12, Terraform 1.15), so a lease
  needs an expiry of its own. An `open` that is itself interrupted we do clean up.

**List resources** (`list.rs`) are another separate primitive: a queryable
enumeration of existing instances of the managed resource of the **same type
name**. They have their own IR (`ListResourceSchema`,
`ProviderSchema.list_resources`), schema slot (`list_resource_schemas` +
`GetMetadata.list_resources`), and the server-streaming `ListResource` RPC
(`service.rs::list_resource`). An author implements the typed `ListResource` trait
(`list(ctx, config) -> Vec<ListItem<Model>>`); the coupling to the managed
resource is **type-level, not stringly-typed** — `type Model` is the *same* model
the resource is registered with, so `reflect_list_resource` harvests the type name
(`resource_name::<Model>()`), the identity schema, and the full object type from
it, while `type Config` supplies the `list {}` query block (the only thing
published as the list's own schema). Registered with
`ProviderBuilder::list_resource` / `list_resource_with` / `dyn_list_resource`
(mirroring the others). Gotchas:
- **The `Model` must declare a `#[facet(terraform::identity)]`** — a list resource
  produces resource identities; a model without one is a
  `ReflectError::ListResourceWithoutIdentity`. Each result is projected via
  `known_identity_data` (omitted, with a per-event diagnostic, if a key is
  unknown/null — but a real listed instance has concrete identity).
- **`resource_object` is encoded only when the host sets `include_resource_object`**,
  and the stream is truncated to `limit` (0 = unbounded). The handler returns a
  `Vec` (materialized), which `service.rs::event_stream` boxes into the response —
  fine for the bounded result sets list resources return.
- **The dynamic seam (`dyn_list_resource`) takes the identity + object type
  explicitly** (a hand-built frontend has no `Model` to harvest them from). The
  Node binding implements it (`JsListResource`): the TS `listResource` passes the
  model schema (→ object type + identity via `identity_from_schema_json`) and a
  `config` query block.
- **`ValidateListResourceConfig` is implemented** (`service.rs`; was an
  `unimplemented_unary!` stub) — the engine calls it before listing, so it was
  required to drive `terraform query`. It decodes the config under the list
  schema's `config` block and dispatches `DynListResource::validate`.
- **Engine coverage:** OpenTofu 1.12.1's `providers schema -json` drops
  `list_resource_schemas`, but **HashiCorp Terraform 1.15** surfaces it *and*
  drives the `list {}` query via `terraform query` — so the TS binding's list
  resource has a real engine test (`test/e2e-tf.test.mjs`), on top of the Rust
  direct service-call tests and the protocol-level `GetProviderSchema` assertion.

**State stores** (`state_store.rs`) are provider-defined Terraform *backends* — a
separate primitive again, with their own IR (`StateStoreSchema`,
`ProviderSchema.state_stores`), schema slot (`state_store_schemas` +
`GetMetadata.state_stores`), and eight RPCs. They are modeled as a **two-trait
split** that mirrors provider config → meta: an author implements the typed
`StateStore` trait (`type Config` reflects the published config block;
`configure(config) -> Backend`) which, on `ConfigureStateStore`, builds a
connected `StateBackend` holding the byte/lock operations
(`read_state`/`write_state`/`lock`/`unlock`/`states`/`delete_state`), each keyed
by a `state_id`. `reflect_state_store` projects only the config block (like
`reflect_ephemeral`); the **type name is supplied at registration** (like a
function — a state store's name is the backend name, not a model identity), so the
config model is a plain `#[derive(Facet)]` struct with no name marker and the
`terraform-attrs` grammar is untouched. Registered with
`ProviderBuilder::state_store` / `state_store_with` / `dyn_state_store`. Gotchas:
- **The connected backend lives on `ProviderService`, not `Provider`.** A state
  store is configured by its *own* RPC (`ConfigureStateStore`), separate from
  `ConfigureProvider`, so the `Backend` is stored at runtime in
  `ProviderService.state_backends` (an `Arc<RwLock<HashMap<name, backend>>>`),
  populated on configure and read by the byte/lock RPCs. A read/lock before
  configure yields a "not configured" diagnostic (vs "unknown" for an
  unregistered type — see `state_store_unavailable`).
- **`ReadStateBytes`/`WriteStateBytes` stream, but the handler sees whole bytes.**
  Reads materialize the full state then chunk it at the negotiated `chunk_size`
  (`ConfigureStateStore` echoes the host's suggested size, else a 4 MiB default);
  writes reassemble all chunks (the first carries `meta` with `type_name`/
  `state_id`) before one `write_state` call. State files are bounded, so this is
  fine — the same trade-off list resources make.
- **`write_state_bytes`'s body lives in `ProviderService::write_state_stream`**
  (a `pub` method taking an `impl Stream`) because a `tonic::Streaming` has no
  public constructor — tests drive the core with `tokio_stream::iter`.
- **Both traits erase to `DynStateStore`/`DynStateBackend`** (the value seam);
  `dyn_state_store` lets a non-Rust frontend register one. The Node binding
  implements them: TS `stateStore`'s `configure` returns a `StateBackend` whose
  byte/lock methods the addon (`JsStateStore`/`JsStateBackend`) routes to over
  plain JSON (state bytes cross as UTF-8 strings).
- **Engine coverage:** OpenTofu 1.12.1's `providers schema -json` drops
  `state_store_schemas`, but **HashiCorp Terraform 1.15** surfaces it — so the TS
  binding's state store has a schema-contract engine test (`test/e2e-tf.test.mjs`),
  on top of the Rust direct service-call tests (`state_store_*`, which cover the
  full byte/lock lifecycle) and the protocol-level `GetProviderSchema`/`GetMetadata`
  assertion. No released engine *uses* a `state_store` yet, so the lifecycle test
  (`a_state_store_holds_the_state` in `contract-provider`) needs an experimental build
  and is `#[ignore]`d. Run it after touching state stores:
  `TERRAFORM_EXPERIMENTAL=$(nix build .#terraform-experimental --print-out-paths)/bin/terraform cargo test -p contract-provider -- --ignored`.

**Actions** (`action.rs`) are Terraform's imperative-action primitive — an
`action "<type>" "<label>" {}` block triggered by a resource's `lifecycle {
action_trigger { events = [after_create], actions = [action.<type>.<label>] } }`.
**This was the last unimplemented protocol surface; the SDK now covers all of
tfplugin6.** A single typed `Action` trait over a `Config` model (the action's
inputs — no state, no diff): `validate` + a defaulted `plan` (a dry run; raise a
diagnostic to fail planning) + a required `invoke` (the side effect). Like a
function / state store, the **type name is supplied at registration**, so the
config model is a plain `#[derive(Facet)]` struct. New IR `ActionSchema`
(`ProviderSchema.actions`), `reflect_action` (config block only), `emit.rs`
publishes `action_schemas` (GetProviderSchema, wrapped as `ActionSchema { schema }`)
+ `actions` (GetMetadata). `service.rs` implements `ValidateActionConfig` /
`PlanAction` (unary) / the **server-streaming `InvokeAction`**. Registered with
`ProviderBuilder::action` / `action_with` / `dyn_action`; erased behind `DynAction`.
Gotchas:
- **`invoke` streams progress** via the new `Ctx::progress(msg)`. This rides the
  same buffered `CtxSink` as `warn`/`set_private` — the messages are drained from
  `CtxOutputs.progress` *after* the handler returns and emitted as `InvokeAction`
  Progress events ahead of the terminal Completed event. So progress is
  materialize-then-stream, not live (the same trade-off list resources make); a
  genuinely live stream would need an mpsc channel on `Ctx`.
- **Engine-verified on HashiCorp Terraform 1.15** (`example-aws/tests/terraform_engine.rs`):
  a `terraform apply` with an `action_trigger` drives `PlanAction` then the
  streaming `InvokeAction`, and the `ctx.progress` messages appear in the output.
  OpenTofu 1.12 has no actions, so this is Terraform-only (dev shell ships both).
- **The Node binding implements actions** (`JsAction`/`dyn_action`): TS `action`
  passes the config schema + `validate`/`plan`/`invoke` handlers. `invoke` rides
  the ctx envelope, and `ctx.progress(msg)` (added to `HandlerCtx`) threads back as
  a `progress` array that `call_with_ctx` drains into the ambient `Ctx::progress`,
  so the service emits the InvokeAction events. Verified by `test/e2e-tf.test.mjs`'s
  "apply invokes a provider-defined action". **The binding is at full parity** —
  every dynamic-seam primitive is wired.

## Testing approach

Five layers, deliberately:

1. **Logic via direct trait calls** — the generated gRPC service is an ordinary
   async trait, so tests construct `ProviderService` and call methods directly
   (no socket/client). See `terraform-runtime/tests/service.rs`.
2. **Engine contracts** — `contract-provider/tests/engine.rs` (TS:
   `packages/tofu-sdk/test/contract.test.mjs`). When something depends on how core
   reacts to a plan or a failure, add it here: a service test can only encode what we
   *assume* core does.
3. **Native `tofu test` e2e suite** — the lifecycle is driven by the engine's
   own test framework. The `.tftest.hcl` files in `example-aws/tests/tofu/`
   hold the real `run`/`assert` blocks (apply/plan, computed values, provider
   config, `force_new` replacement); `tofu test` performs real apply/destroy
   cycles through the plugin protocol. `example-aws/tests/tofu_test.rs` is a
   thin runner that lays out the `dev_overrides` workspace and shells out to
   `tofu test` so the suite runs under `cargo test --workspace`.
4. **Schema contract test** — `example-aws/tests/tofu_schema.rs` parses
   `providers schema -json` (the native test framework only asserts plan/apply
   state, not schema, so this stays a Rust test).
5. **TS iteration-sequence harness** (`harness/`, Vitest) — drives `example-fs`
   over a sequence of config folders that share one local-backend state file,
   asserting the JSON files the provider writes after each apply. This is the
   place to cover multi-step lifecycles (create → update → replace → delete)
   end-to-end; add a `configs/<name>/<n>/` folder with `*.tf` + `expected/`.
   Run with `cd harness && pnpm install && pnpm test` inside the dev shell. See
   `harness/README.md`.

The engine-backed layers **require `tofu` or `terraform` on `PATH`** (the
dev shell provides it) and are the source of truth for protocol compatibility.
The shared `dev_overrides` workspace plumbing lives in `tests/common/mod.rs`
(Rust) and `harness/src/harness.ts` (TS).

Notes / gotchas for the `tofu test` suite:
- **`force_new` is asserted indirectly via `last_action`.** The framework can
  assert attribute *values* but not the planned *action* (replace vs in-place
  update). The example `Bucket` has a computed `last_action` set to `"created"`
  by `create` and `"updated"` by `update`; a replacement re-runs `create`, so
  asserting `last_action == "created"` after a rename proves replacement.
- **Don't add an in-place run that expects `last_action == "updated"`.** The
  planning engine only marks computed attrs unknown when null or replacing
  (`plan.rs`), so an in-place update that changed `last_action` would trip
  Terraform's "inconsistent result after apply" check.

Do not reintroduce hand-rolled gRPC clients / subprocess+UDS plumbing for tests
— the engine-backed path is both simpler and higher-fidelity.

### Run the example against tofu by hand

```bash
cargo build -p example-aws
DIR=$(mktemp -d); ln -s "$PWD/target/debug/example-aws" "$DIR/terraform-provider-aws"
cat > "$DIR/tofurc" <<EOF
provider_installation {
  dev_overrides { "example/aws" = "$DIR" }
  direct {}
}
EOF
printf 'terraform { required_providers { aws = { source = "example/aws" } } }\n' > "$DIR/main.tf"
(cd "$DIR" && TF_CLI_CONFIG_FILE="$DIR/tofurc" tofu providers schema -json | jq .)
```

## Status

The 5-phase MVP is complete and verified against real OpenTofu. See the README
"Not yet implemented" section for what is intentionally missing.

**What to build next is tracked in [docs/ROADMAP.md](docs/ROADMAP.md)** — a
tiered backlog with per-feature context (current state, file/symbol anchors,
design sketch, gotchas, how to verify) written so a fresh session can pick up any
item cold. Start there before adding a feature.
