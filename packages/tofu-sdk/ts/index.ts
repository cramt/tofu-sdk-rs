/**
 * `@tofu-sdk/core` — write Terraform/OpenTofu providers in TypeScript.
 *
 * Schemas are [Zod](https://zod.dev) objects, and **the type defines everything**:
 * structure, runtime validation, inferred handler types, *and* the Terraform
 * dispositions. Each disposition (`computed`, `forceNew`, `sensitive`,
 * `writeOnly`, `deprecated`, `block`, `set`) rides on its field via `.meta({ … })`
 * (typed, so a bad key is a compile error). "Order must not matter" is just a
 * `z.set` (an unordered cty `set`). The legacy out-of-band disposition *arrays*
 * still work and are merged in.
 *
 * ```ts
 * import { z } from "zod";
 * import { Provider } from "@tofu-sdk/core";
 *
 * const Bucket = z.object({
 *   name: z.string().meta({ forceNew: true }),
 *   arn: z.string().meta({ computed: true }),
 *   aliases: z.set(z.string()),            // unordered → cty set
 * });
 *
 * await new Provider()
 *   .resource("aws_s3_bucket", {
 *     schema: Bucket,
 *     async create(planned) { // planned.aliases is a Set<string>
 *       return { ...planned, arn: `arn:aws:s3:::${planned.name}` };
 *     },
 *   })
 *   .serve();
 * ```
 */

import { z } from "zod";

import {
  type AttributeJson,
  type CtyType,
  ctyFromZod,
  type Dispositions,
  type Draft,
  fieldCty,
  type FieldName,
  functionSignatureJson,
  keepSpelling,
  metaAt,
  paramNames,
  parseDraft,
  type Path,
  type PlanModificationResult,
  reviveDraft,
  reviveSets,
  sameQuotient,
  schemaJson,
  searchKeysOf,
  setReplacer,
  type TfMeta,
  toWireJson,
  transformFields,
} from "./schema";

export { isKnown, UNKNOWN } from "./schema";
export type {
  CtyType,
  Dispositions,
  Draft,
  DraftValue,
  FieldName,
  Path,
  PlanModificationResult,
  TfMeta,
  Unknown,
} from "./schema";

// The native addon's generated loader, loaded at runtime and hand-typed (its
// auto-generated `.d.ts` is intentionally not imported).
type RawHandler = (err: Error | null, input: string) => Promise<string>;

interface RawProvider {
  config(schemaJson: string, configure: RawHandler, validate: RawHandler): void;
  resource(
    typeName: string,
    version: number,
    schemaJson: string,
    create: RawHandler,
    read: RawHandler,
    update: RawHandler,
    del: RawHandler,
    imp: RawHandler,
    upgrade: RawHandler,
    validate: RawHandler,
    modifyPlan: RawHandler,
    moveState: RawHandler,
  ): void;
  dataSource(typeName: string, schemaJson: string, read: RawHandler, validate: RawHandler): void;
  ephemeral(
    typeName: string,
    schemaJson: string,
    open: RawHandler,
    renew: RawHandler,
    close: RawHandler,
    validate: RawHandler,
  ): void;
  function(name: string, signatureJson: string, call: RawHandler): void;
  listResource(
    typeName: string,
    configJson: string,
    objectJson: string,
    list: RawHandler,
    validate: RawHandler,
  ): void;
  stateStore(
    typeName: string,
    schemaJson: string,
    configure: RawHandler,
    validate: RawHandler,
    read: RawHandler,
    write: RawHandler,
    lock: RawHandler,
    unlock: RawHandler,
    states: RawHandler,
    del: RawHandler,
  ): void;
  action(
    typeName: string,
    schemaJson: string,
    validate: RawHandler,
    plan: RawHandler,
    invoke: RawHandler,
  ): void;
  serve(): Promise<void>;
}

interface RawBinding {
  Provider: new () => RawProvider;
  checkpoint(call: number, stateJson: string): void;
  setPrivate(call: number, value: string): void;
  onCancel(callback: RawHandler): void;
}

// The native addon's generated loader (CommonJS). A *static* `require` keeps the
// binding analyzable by bundlers: rolldown/esbuild inline `binding/index.js` and
// only the platform `*.node` stays external (mark `/\.node$/` external and copy
// it next to the bundle). Un-bundled, this resolves to `<pkg>/binding/index.js`
// relative to this compiled file, exactly as before.
const native = require("../binding/index.js") as RawBinding;

// Schema derivation (Zod model → cty type) lives in `./schema` — a pure module
// with no native dependency, so it can be unit-tested directly. It reads the Zod
// type via Zod 4 introspection (not `z.toJSONSchema`, which throws on the very
// constructs the design law uses: `z.set` and `.transform`).

/** A validation diagnostic returned from a `validate` hook. */
export interface Diagnostic {
  /** Severity; defaults to `"error"`. */
  severity?: "error" | "warning";
  /** Short, one-line summary. */
  summary: string;
  /** Optional longer explanation. */
  detail?: string;
  /** Optional attribute path (a sequence of names) to point the diagnostic at. */
  attribute?: string[];
}

/**
 * The per-call handler context, the TypeScript analog of Rust's `&mut Ctx`. It
 * reaches the things that are *not* part of the typed model: success-path
 * warnings, per-resource private state, and cancellation. Handed to every
 * resource / data-source handler as the final argument; ignore it if unused.
 */
export interface HandlerCtx {
  /** The resource's stored private state from its previous operation, if any. */
  readonly private: string | undefined;
  /** Persist new private state for the resource's next operation. */
  setPrivate(value: string): void;
  /** Emit a warning that rides alongside a *successful* result. */
  warn(summary: string, detail?: string): void;
  /** Emit a prebuilt warning diagnostic (e.g. pointed at an attribute). */
  warning(diag: Diagnostic): void;
  /**
   * Emit a progress message from an action's `invoke` — the host prints each as
   * the action runs. Collected and surfaced as `InvokeAction` progress events; a
   * no-op outside an action invocation.
   */
  progress(message: string): void;
  /** Whether the user has asked for the operation to stop (Ctrl-C). */
  readonly cancelled: boolean;
  /**
   * Aborts when the operation is cancelled: pass it to `fetch`/etc. to stop promptly.
   * Terraform waits for the handler either way, so what it returns, throws or
   * checkpoints still counts.
   */
  readonly signal: AbortSignal;
}

/** The context of a resource's `create`/`update`, which can record progress. */
export interface ResourceCtx<M> extends HandlerCtx {
  /**
   * Record the resource's real state so far. If the handler then throws or runs
   * into its timeout, this is what Terraform remembers, instead of forgetting an object
   * that exists:
   *
   * ```ts
   * const { id } = await api.create(planned);
   * ctx.checkpoint({ ...planned, id });
   * await api.tag(id); // may throw without orphaning the object
   * ```
   */
  checkpoint(state: Partial<M>): void;
}

/**
 * A `validate` hook: inspect a config and return diagnostics (or nothing).
 * Runs before planning, when a value can still be unset (`null`) or `UNKNOWN` (a
 * reference to a resource that is not applied yet); see `isKnown`.
 */
type Validate<C> = (config: Draft<C>) => Diagnostic[] | void | Promise<Diagnostic[] | void>;

/** Copy into `raw` what parsing added (a `.default(…)` the handler left out). */
function fillAbsent(raw: unknown, parsed: unknown): unknown {
  if (Array.isArray(raw) && Array.isArray(parsed)) {
    return raw.map((v, i) => fillAbsent(v, parsed[i]));
  }
  const plain = (v: unknown): v is Record<string, unknown> =>
    typeof v === "object" && v !== null && Object.getPrototypeOf(v) === Object.prototype;
  if (!plain(raw) || !plain(parsed)) return raw;
  const out = { ...raw };
  for (const [key, value] of Object.entries(parsed)) {
    out[key] = out[key] === undefined ? value : fillAbsent(out[key], value);
  }
  return out;
}

/** The value at an issue's path. */
function valueAt(value: unknown, path: PropertyKey[]): unknown {
  return path.reduce<unknown>((v, step) => (v as Record<PropertyKey, unknown>)?.[step], value);
}

/**
 * Validate a handler's return value against its schema, surfacing failures.
 *
 * Returns what the handler returned, not what Zod made of it: a transform's output
 * is the canonical form, while Terraform wants the value as the user spelled it.
 *
 * Null passes where state holds null by design whatever the type says: write-only
 * attributes, and with `stored` also a computed attribute that has no value (a
 * checkpointed or imported object). It has to be an explicit null, and on a refresh
 * already null in state: a `read` that forgets a field must not erase it.
 */
function validateOut<S extends z.ZodType>(
  schema: S,
  value: unknown,
  ctx: string,
  { stored = false, current, computed = [], writeOnly = [] }: OutputRules = {},
): z.infer<S> {
  const result = schema.safeParse(value);
  if (result.success) return fillAbsent(value, result.data) as z.infer<S>;
  const issues = result.error.issues.filter(({ path }) => {
    const at = valueAt(value, path);
    if (at !== null && at !== undefined) return true;
    const metas = metaAt(schema, path);
    const named = (names: string[]) => names.includes(String(path[0]));
    return !(
      metas.some((m) => m.writeOnly) ||
      named(writeOnly) ||
      (stored &&
        at === null &&
        (valueAt(current, path) ?? null) === null &&
        (metas.some((m) => m.computed) || named(computed)))
    );
  });
  if (issues.length === 0 && result.error.issues.length > 0) return value as z.infer<S>;
  throw new Error(`${ctx} produced an invalid value: ${JSON.stringify(issues, null, 2)}`);
}

/** Which nulls {@link validateOut} accepts. The arrays are the legacy dispositions. */
interface OutputRules {
  stored?: boolean;
  /** The state a refresh started from. */
  current?: unknown;
  computed?: string[];
  writeOnly?: string[];
}

// --- author-facing definitions ---------------------------------------------

/** A managed resource. `S` is the Zod model; `create` is required. */
export interface Resource<S extends z.ZodObject<z.ZodRawShape>> extends Dispositions<S> {
  schema: S;
  /**
   * The current state-schema version (default 0). Raise it when a schema change
   * needs migrating stored state, and implement `upgrade`.
   */
  version?: number;
  /** Create the resource and return its new state (computed fields filled). */
  create(planned: z.infer<S>, ctx: ResourceCtx<z.infer<S>>): Promise<z.infer<S>>;
  /** Refresh state; return `null` if the resource no longer exists. */
  read?(current: z.infer<S>, ctx: HandlerCtx): Promise<z.infer<S> | null>;
  /** Update in place and return the new state. */
  update?(
    planned: z.infer<S>,
    prior: z.infer<S>,
    ctx: ResourceCtx<z.infer<S>>,
  ): Promise<z.infer<S>>;
  /** Delete the resource. */
  delete?(prior: z.infer<S>, ctx: HandlerCtx): Promise<void>;
  /** Import an existing resource by ID, returning its state (then refreshed via `read`). */
  import?(id: string, ctx: HandlerCtx): Promise<z.infer<S>>;
  /**
   * Migrate stored state written at `fromVersion` to the current schema.
   * `prior` is the raw stored state (untyped — it predates the current schema).
   */
  upgrade?(fromVersion: number, prior: unknown, ctx: HandlerCtx): Promise<z.infer<S>>;
  /** Validate the configuration, returning diagnostics (or nothing). */
  validate?: Validate<z.infer<S>>;
  /**
   * Adjust the mechanically-produced plan: return attribute paths to
   * force-replace, mark unknown, or reset to the prior value (`keepPrior`, diff
   * suppression). The Rust analog of `Resource::modify_plan`. Beyond whatever this
   * returns, **quotient fields auto-suppress**: a field modeled as a `z.transform`
   * (parse-don't-validate) keeps its prior value when the new value canonicalizes
   * equal — no code needed. `prior` is `null` on create; `proposed` can hold `UNKNOWN`s.
   * Not called when destroying.
   */
  modifyPlan?(
    prior: z.infer<S> | null,
    proposed: Draft<z.infer<S>>,
  ): Promise<PlanModificationResult | void>;
  /**
   * Migrate state from a *different* resource type into this one — the provider
   * side of a `moved {}` block that crosses resource types (the Rust analog of
   * `Resource::move_state`). `sourceTypeName` names the source resource and
   * `sourceState` is its raw stored state (untyped — its schema is foreign, so it
   * is not parsed against this resource's schema). Typically `switch` on
   * `sourceTypeName` and map the dynamic value onto this resource's model. Omit
   * it to reject cross-type moves with a diagnostic.
   */
  moveState?(
    sourceTypeName: string,
    sourceState: unknown,
    ctx: HandlerCtx,
  ): Promise<z.infer<S>>;
}

/** A singular read-only data source: given a config, produce a state. */
export interface DataSource<S extends z.ZodObject<z.ZodRawShape>> extends Dispositions<S> {
  schema: S;
  read(config: z.infer<S>, ctx: HandlerCtx): Promise<z.infer<S>>;
  /** Validate the configuration, returning diagnostics (or nothing). */
  validate?: Validate<z.infer<S>>;
}

/**
 * A plural read-only data source: a lookup by search keys resolving to a
 * `results` list. `schema` describes one element; the query-input fields are the
 * ones tagged `.meta({ searchKey: true })` on the schema (preferred), or named in
 * the optional `searchKeys` array (merged in for back-compat). At least one is
 * required.
 */
export interface DataSourceList<S extends z.ZodObject<z.ZodRawShape>> {
  schema: S;
  /** Query-input field names. Optional — prefer `.meta({ searchKey: true })`. */
  searchKeys?: FieldName<S>[];
  list(query: z.infer<S>, ctx: HandlerCtx): Promise<z.infer<S>[]>;
}

/** What an ephemeral `open` produces: the result plus an optional handle/deadline. */
export interface EphemeralOpen<S extends z.ZodObject<z.ZodRawShape>> {
  /** The result value (computed fields filled), validated against the schema. */
  result: z.infer<S>;
  /**
   * An opaque handle to hand to `renew`/`close` — they receive *only* this
   * string (not the config or result). Stash a lease ID, a created object's ID,
   * etc. Omit it for a pure reader that holds nothing.
   */
  private?: string;
  /**
   * When to renew, in milliseconds since the Unix epoch (e.g. `Date.now() +
   * 300_000`). Terraform calls `renew` before then. Omit for "never expires".
   */
  renewAt?: number;
}

/** What an ephemeral `renew` may refresh: a new handle and/or a new deadline. */
export interface EphemeralRenew {
  /** Replace the stored handle (omit to keep the existing one). */
  private?: string;
  /** Push the renewal deadline forward (ms since epoch). */
  renewAt?: number;
}

/**
 * An **ephemeral resource**: a value produced for the duration of a single
 * operation and never written to state. `open` runs during *both* plan and
 * apply, so keep it plan-safe. Because `renew`/`close` receive only the private
 * handle, stash whatever they need in `open`'s returned `private`.
 */
export interface Ephemeral<S extends z.ZodObject<z.ZodRawShape>> extends Dispositions<S> {
  schema: S;
  /** Open the resource: produce the result (and optionally a handle + renewal). */
  open(config: z.infer<S>): Promise<EphemeralOpen<S>>;
  /** Renew a lease before its `renewAt`. Receives the stashed handle. */
  renew?(handle: string): Promise<EphemeralRenew | void>;
  /** Tear the resource down. Receives the stashed handle. Not called if the user
   * interrupts the run while the resource is open, so give leases an expiry. */
  close?(handle: string): Promise<void>;
  /** Validate the configuration, returning diagnostics (or nothing). */
  validate?: Validate<z.infer<S>>;
}

/** One result of a list query: the managed-resource model plus a display label. */
export interface ListItem<M> {
  /** A human-readable label for the instance (shown in plan/query output). */
  displayName: string;
  /** The listed instance as the managed resource's model; the runtime projects
   * its identity (and, on request, the full object). Must carry known identity
   * fields. */
  resource: M;
}

/**
 * A **list resource**: a queryable enumeration of existing instances of the
 * managed resource of the same `typeName`. `schema` is the managed resource's
 * model (and **must** declare an identity — `.meta({ identity: true })` or the
 * `identity: [...]` array — since each result is projected to an identity);
 * `config` is the `list {}` query block. The Rust analog of the `ListResource`
 * trait. Driven by `terraform query`.
 */
export interface ListResource<
  S extends z.ZodObject<z.ZodRawShape>,
  C extends z.ZodObject<z.ZodRawShape>,
> extends Dispositions<S> {
  /** The managed resource's model (shared with the registered resource). */
  schema: S;
  /** The query/filter inputs for the `list {}` block. */
  config: C;
  /** Enumerate the instances matching `query`. */
  list(query: z.infer<C>, ctx: HandlerCtx): Promise<ListItem<z.infer<S>>[]>;
  /** Validate the query config, returning diagnostics (or nothing). */
  validate?: Validate<z.infer<C>>;
}

/**
 * The connected backend of a {@link StateStore}: the byte- and lock-level
 * operations over named states ("workspaces"), each keyed by a `stateId`. The
 * protocol passes only the `stateId` (and, for writes, the data) — never the
 * config again — so a real backend captures its connection from `configure`.
 */
export interface StateBackend {
  /** Read the full state for `stateId`; `null`/`""` denotes an absent state. */
  readState(stateId: string): Promise<string | null>;
  /** Write the full state for `stateId`, replacing any prior state. */
  writeState(stateId: string, data: string): Promise<void>;
  /** Acquire a lock for `operation` (e.g. `"plan"`), returning a lock id. */
  lock(stateId: string, operation: string): Promise<string>;
  /** Release the lock `lockId` for `stateId`. */
  unlock(stateId: string, lockId: string): Promise<void>;
  /** Enumerate the identifiers of every held state ("workspace"). */
  states(): Promise<string[]>;
  /** Delete the state `stateId` entirely. */
  deleteState(stateId: string): Promise<void>;
}

/**
 * A **state store**: a provider-defined Terraform backend. `configure` turns the
 * decoded config block into a connected {@link StateBackend}; the backend's
 * methods then perform the per-`stateId` byte/lock operations. The Rust analog of
 * the `StateStore` + `StateBackend` trait split.
 */
export interface StateStore<S extends z.ZodObject<z.ZodRawShape>> {
  /** The backend's configuration block. */
  schema: S;
  /** Connect the backend from its decoded config (runs on ConfigureStateStore). */
  configure(config: z.infer<S>): Promise<StateBackend>;
  /** Validate the config, returning diagnostics (or nothing). Runs before configure. */
  validate?: Validate<z.infer<S>>;
}

/**
 * A **provider-defined action**: an imperative, stateless operation triggered
 * from configuration (an `action "<type>" "<label>" {}` block run during apply
 * via a resource's `lifecycle { action_trigger { … } }`). `schema` is the config
 * block (the action's inputs). The Rust analog of the `Action` trait.
 */
export interface Action<S extends z.ZodObject<z.ZodRawShape>> {
  /** The action's configuration block. */
  schema: S;
  /** Validate the config, returning diagnostics (or nothing). */
  validate?: Validate<z.infer<S>>;
  /** A dry run during planning — throw to fail the plan. Defaults to a no-op. */
  plan?(config: Draft<z.infer<S>>): Promise<void>;
  /** Perform the side effect. Stream progress with `ctx.progress(...)`. */
  invoke(config: z.infer<S>, ctx: HandlerCtx): Promise<void>;
}

/** Provider-level configuration; `configure` runs once at `ConfigureProvider`. */
export interface ProviderConfig<S extends z.ZodObject<z.ZodRawShape>> {
  schema: S;
  /**
   * Set the provider up. During a plan the block may refer to resources that do not
   * exist yet, so values can be `UNKNOWN`: a provider that treats that as "unset"
   * would plan against the wrong target.
   */
  configure(config: Draft<z.infer<S>>): Promise<void>;
  /** Validate the provider block, returning diagnostics. Runs before `configure`. */
  validate?: Validate<z.infer<S>>;
}

/**
 * A provider-defined function: pure, positional, called from HCL as
 * `provider::<provider>::<name>(…)`. `params` is an **object** schema whose key
 * order is the positional parameter order; `returns` is the result schema.
 */
export interface ProviderFunction<
  P extends z.ZodObject<z.ZodRawShape>,
  R extends z.ZodType,
> {
  params: P;
  returns: R;
  /** One-line summary, surfaced in docs. */
  summary?: string;
  /** Longer description. */
  description?: string;
  /** Compute the result from the named arguments. */
  call(args: z.infer<P>): Promise<z.infer<R>>;
}

/**
 * A **variadic** provider-defined function: fixed leading parameters plus zero or
 * more trailing arguments of a single uniform type. The 1-to-1 of Rust's
 * `VariadicFunction` (leading `Params` + a `VarArg` element type + `call(params,
 * rest)`); the type system enforces "exactly one uniform trailing variadic"
 * because `variadic` is a single schema and `rest` is its array.
 */
export interface VariadicFunction<
  P extends z.ZodObject<z.ZodRawShape>,
  V extends z.ZodType,
  R extends z.ZodType,
> {
  /** The fixed leading parameters (object key order = positional order). */
  params: P;
  /** The uniform element type of the trailing arguments. */
  variadic: V;
  returns: R;
  summary?: string;
  description?: string;
  /** Compute the result from the leading args and the variadic `rest`. */
  call(args: z.infer<P>, rest: z.infer<V>[]): Promise<z.infer<R>>;
}

/**
 * Adapt an async `A -> R` handler to the raw `(err, json) -> Promise<json>` form.
 * When a `schema` is given the parsed input is revived (JSON arrays backing
 * `z.set` fields become JS `Set`s, matching `z.infer`), and the result is encoded
 * with {@link toWireJson} (any `Set` → its array wire form).
 */
function adapt<A, R>(fn: (arg: A) => Promise<R>, schema?: z.ZodType): RawHandler {
  return async (err, input) => {
    if (err) throw err;
    const parsed = JSON.parse(input);
    const arg = (schema ? reviveSets<A>(schema, parsed) : (parsed as A)) as A;
    const result = await fn(arg);
    return toWireJson(result);
  };
}

/** The ctx data the addon threads in. */
interface CtxIn {
  /** Identifies this call to the addon while it is running. */
  call: number;
  private?: string | null;
  cancelled?: boolean;
}

/** A live [`HandlerCtx`] plus a private accessor to drain its side effects. */
interface DrainableCtx extends ResourceCtx<unknown> {
  drain(): { warnings: Diagnostic[]; progress: string[] };
}

/** Aborts the `ctx.signal` of every call, also of those that start after `StopProvider`. */
const stopping = new AbortController();

/** Build a [`HandlerCtx`] from the addon's incoming ctx data, collecting the
 * handler's warnings and progress to thread back out. */
function makeCtx(input: CtxIn, { signal }: AbortController): DrainableCtx {
  const warnings: Diagnostic[] = [];
  const progress: string[] = [];
  return {
    private: input.private ?? undefined,
    get cancelled() {
      return signal.aborted;
    },
    signal,
    setPrivate(value) {
      native.setPrivate(input.call, value);
    },
    warn(summary, detail) {
      warnings.push({ severity: "warning", summary, detail });
    },
    warning(diag) {
      warnings.push({ ...diag, severity: diag.severity ?? "warning" });
    },
    progress(message) {
      progress.push(message);
    },
    checkpoint(value) {
      native.checkpoint(input.call, toWireJson(value ?? null));
    },
    drain() {
      return { warnings, progress };
    },
  };
}

const messageOf = (e: unknown) => (e instanceof Error ? e.message : String(e));

/**
 * Adapt a ctx-threaded handler to the raw form: parse the `{ value, ctx }`
 * envelope the addon sends, build a {@link HandlerCtx}, run the handler, and
 * return `{ value, ctx }`, or `{ error, ctx }` if it threw, so that what it recorded
 * on the ctx before failing still reaches Terraform. `reviveSchema` (when given)
 * revives `z.set` arrays in the value before the handler sees it.
 */
function ctxAdapt<V, R>(
  reviveSchema: z.ZodType | undefined,
  fn: (value: V, ctx: ResourceCtx<unknown>) => Promise<R>,
): RawHandler {
  return async (err, input) => {
    if (err) throw err;
    const env = JSON.parse(input) as { value: unknown; ctx: CtxIn };
    const value = (reviveSchema ? reviveSets<V>(reviveSchema, env.value) : (env.value as V)) as V;
    if (env.ctx.cancelled) stopping.abort();
    // A signal of its own: once the call is over, a later interrupt is not its business.
    const controller = new AbortController();
    const abort = () => controller.abort();
    if (stopping.signal.aborted) abort();
    stopping.signal.addEventListener("abort", abort);
    const ctx = makeCtx(env.ctx, controller);
    let outcome: { value: unknown } | { error: string };
    try {
      outcome = { value: (await fn(value, ctx)) ?? null };
    } catch (e) {
      outcome = { error: messageOf(e) };
    } finally {
      stopping.signal.removeEventListener("abort", abort);
    }
    return JSON.stringify({ ...outcome, ctx: ctx.drain() }, setReplacer);
  };
}

/** Adapt a `validate` hook to the raw form, returning a JSON diagnostics array. */
function validateAdapter<C>(validate: Validate<C> | undefined, schema?: z.ZodType): RawHandler {
  return async (err, input) => {
    if (err) throw err;
    if (!validate) return "[]";
    const parsed = parseDraft(input);
    const config = (schema ? reviveDraft<C>(schema, parsed) : parsed) as Draft<C>;
    const diagnostics = (await validate(config)) ?? [];
    return JSON.stringify(diagnostics);
  };
}

/** A Terraform/OpenTofu provider authored in TypeScript. */
export class Provider {
  private readonly raw: RawProvider = new native.Provider();

  /** Declare the provider's configuration block, its `configure` handler, and an
   * optional `validate` hook (run before configure). */
  config<S extends z.ZodObject<z.ZodRawShape>>(def: ProviderConfig<S>): this {
    this.raw.config(
      schemaJson(def.schema),
      async (err, input) => {
        if (err) throw err;
        await def.configure(reviveDraft<z.infer<S>>(def.schema, parseDraft(input)));
        return "null";
      },
      validateAdapter(def.validate, def.schema),
    );
    return this;
  }

  /** Register a provider-defined function under `name`. */
  function<P extends z.ZodObject<z.ZodRawShape>, R extends z.ZodType>(
    name: string,
    def: ProviderFunction<P, R>,
  ): this {
    const names = paramNames(def.params);
    const call: RawHandler = async (err, input) => {
      if (err) throw err;
      // The addon delivers the (already cty-decoded) arguments positionally.
      const argv = JSON.parse(input) as unknown[];
      const obj: Record<string, unknown> = {};
      names.forEach((n, i) => (obj[n] = argv[i]));
      const args = reviveSets<z.infer<P>>(def.params, obj);
      const result = await def.call(args);
      return toWireJson(validateOut(def.returns, result, `function ${name}`));
    };
    this.raw.function(
      name,
      functionSignatureJson(def.params, def.returns, {
        summary: def.summary,
        description: def.description,
      }),
      call,
    );
    return this;
  }

  /** Register a **variadic** provider-defined function under `name`: fixed leading
   * params (`params`) plus zero or more trailing args of `variadic`'s type. */
  functionVariadic<
    P extends z.ZodObject<z.ZodRawShape>,
    V extends z.ZodType,
    R extends z.ZodType,
  >(name: string, def: VariadicFunction<P, V, R>): this {
    const names = paramNames(def.params);
    const call: RawHandler = async (err, input) => {
      if (err) throw err;
      // Positional args: the first `names.length` are the fixed params; the rest
      // are the variadic tail (all of `variadic`'s type).
      const argv = JSON.parse(input) as unknown[];
      const obj: Record<string, unknown> = {};
      names.forEach((n, i) => (obj[n] = argv[i]));
      const args = reviveSets<z.infer<P>>(def.params, obj);
      const rest = argv.slice(names.length).map((v) => reviveSets<z.infer<V>>(def.variadic, v));
      const result = await def.call(args, rest);
      return toWireJson(validateOut(def.returns, result, `function ${name}`));
    };
    this.raw.function(
      name,
      functionSignatureJson(def.params, def.returns, {
        summary: def.summary,
        description: def.description,
        variadic: def.variadic,
      }),
      call,
    );
    return this;
  }

  /** Register a managed resource under `typeName`. */
  resource<S extends z.ZodObject<z.ZodRawShape>>(typeName: string, def: Resource<S>): this {
    type M = z.infer<S>;
    const rules: OutputRules = { computed: def.computed, writeOnly: def.writeOnly };
    const stored: OutputRules = { ...rules, stored: true };
    const quotients = transformFields(def.schema);
    // The object exists once the handler returns, even if its result is unusable.
    const created = (given: M, result: M, op: string, ctx: ResourceCtx<unknown>): M => {
      if (result) ctx.checkpoint(result);
      return keepSpelling(
        def.schema,
        given,
        validateOut(def.schema, result, `resource ${typeName} ${op}`, rules),
      );
    };
    const create = ctxAdapt<M, M>(def.schema, async (planned, ctx) =>
      created(planned, await def.create(planned, ctx), "create", ctx),
    );
    const read = ctxAdapt<M, M | null>(def.schema, async (current, ctx) => {
      if (!def.read) return current;
      const refreshed = await def.read(current, ctx);
      if (refreshed === null) return null;
      return keepSpelling(
        def.schema,
        current,
        validateOut(def.schema, refreshed, `resource ${typeName} read`, { ...stored, current }),
      );
    });
    const update = ctxAdapt<{ planned: unknown; prior: unknown }, M>(undefined, async (raw, ctx) => {
      if (!def.update) {
        throw new Error(`resource "${typeName}" does not support in-place update`);
      }
      const planned = reviveSets<M>(def.schema, raw.planned);
      const prior = reviveSets<M>(def.schema, raw.prior);
      return created(planned, await def.update(planned, prior, ctx), "update", ctx);
    });
    const del = ctxAdapt<M, null>(def.schema, async (prior, ctx) => {
      if (def.delete) await def.delete(prior, ctx);
      return null;
    });
    const imp = ctxAdapt<string, M>(undefined, async (id, ctx) => {
      if (!def.import) {
        throw new Error(`resource "${typeName}" does not support import`);
      }
      return validateOut(
        def.schema,
        await def.import(id, ctx),
        `resource ${typeName} import`,
        stored,
      );
    });
    const upgrade = ctxAdapt<{ fromVersion: number; priorState: unknown }, M>(
      undefined,
      async (raw, ctx) => {
        if (!def.upgrade) {
          throw new Error(
            `resource "${typeName}" has no state upgrade (stored version ${raw.fromVersion})`,
          );
        }
        return validateOut(
          def.schema,
          await def.upgrade(raw.fromVersion, raw.priorState, ctx),
          `resource ${typeName} upgrade`,
          stored,
        );
      },
    );
    // The plan hook: the author's `modifyPlan` plus **automatic** diff suppression
    // for quotient (`z.transform`) fields — keep the prior value when the new one
    // canonicalizes equal (the TS mirror of Rust's `Canon::harvest`).
    const modifyPlan: RawHandler = async (err, input) => {
      if (err) throw err;
      const { prior, proposed } = parseDraft(input) as {
        prior: Record<string, unknown> | null;
        proposed: Record<string, unknown> | null;
      };
      const replace: Path[] = [];
      const unknown: Path[] = [];
      const keepPrior: Path[] = [];
      if (def.modifyPlan) {
        const mods =
          (await def.modifyPlan(
            prior && reviveSets<M>(def.schema, prior),
            reviveDraft<M>(def.schema, proposed),
          )) ?? {};
        replace.push(...(mods.replace ?? []));
        unknown.push(...(mods.unknown ?? []));
        keepPrior.push(...(mods.keepPrior ?? []));
      }
      // Auto-harvest: a field is "unchanged" when its quotient canonicalization
      // matches, even if the raw text differs (e.g. case, whitespace).
      if (prior && proposed) {
        for (const { name, schema } of quotients) {
          if (sameQuotient(schema, prior[name], proposed[name])) keepPrior.push([name]);
        }
      }
      return JSON.stringify({ replace, unknown, keepPrior });
    };
    // Cross-type state move. The source state is foreign (untyped), so it is *not*
    // revived against this resource's schema; the handler maps it onto the model.
    const moveState = ctxAdapt<{ sourceTypeName: string; sourceState: unknown }, M>(
      undefined,
      async ({ sourceTypeName, sourceState }, ctx) => {
        if (!def.moveState) {
          throw new Error(
            `resource "${typeName}" does not support moving state from "${sourceTypeName}"`,
          );
        }
        return validateOut(
          def.schema,
          await def.moveState(sourceTypeName, sourceState, ctx),
          `resource ${typeName} moveState`,
          stored,
        );
      },
    );
    this.raw.resource(
      typeName,
      def.version ?? 0,
      schemaJson(def.schema, def),
      create,
      read,
      update,
      del,
      imp,
      upgrade,
      validateAdapter(def.validate, def.schema),
      modifyPlan,
      moveState,
    );
    return this;
  }

  /** Register a singular read-only data source under `typeName`. */
  dataSource<S extends z.ZodObject<z.ZodRawShape>>(typeName: string, def: DataSource<S>): this {
    this.raw.dataSource(
      typeName,
      schemaJson(def.schema, def),
      ctxAdapt<z.infer<S>, z.infer<S>>(def.schema, async (config, ctx) =>
        keepSpelling(
          def.schema,
          config,
          validateOut(
            def.schema,
            await def.read(config, ctx),
            `data source ${typeName} read`,
          ),
        ),
      ),
      validateAdapter(def.validate, def.schema),
    );
    return this;
  }

  /**
   * Register a plural read-only data source under `typeName`: the search keys
   * are query inputs and the result is a computed `results` list of objects
   * matching `schema`.
   */
  dataSourceList<S extends z.ZodObject<z.ZodRawShape>>(
    typeName: string,
    def: DataSourceList<S>,
  ): this {
    type M = z.infer<S>;
    const elementType = ctyFromZod(def.schema);
    // Query inputs: `.meta({ searchKey })` fields plus the legacy array, deduped.
    const searchKeys = [...new Set([...searchKeysOf(def.schema), ...(def.searchKeys ?? [])])];
    if (searchKeys.length === 0) {
      throw new Error(
        `data source list "${typeName}" needs at least one search key ` +
          "(tag a field `.meta({ searchKey: true })` or pass `searchKeys`)",
      );
    }
    // The wrapper block: the search keys as optional inputs, plus `results`.
    const attributes: AttributeJson[] = searchKeys.map((key) => ({
      name: key,
      type: fieldCty(def.schema, key),
      required: false,
      optional: true,
      computed: false,
      forceNew: false,
      sensitive: false,
      writeOnly: false,
      deprecated: false,
      identity: false,
    }));
    attributes.push({
      name: "results",
      type: ["list", elementType] as CtyType,
      required: false,
      optional: false,
      computed: true,
      forceNew: false,
      sensitive: false,
      writeOnly: false,
      deprecated: false,
      identity: false,
    });

    const read = ctxAdapt<M, Record<string, unknown>>(def.schema, async (config, ctx) => {
      const items = await def.list(config, ctx);
      const validated = items.map((item, i) =>
        validateOut(def.schema, item, `data source ${typeName} list[${i}]`),
      );
      const inputs: Record<string, unknown> = {};
      for (const key of searchKeys) inputs[key] = (config as Record<string, unknown>)[key];
      return { ...inputs, results: validated };
    });
    this.raw.dataSource(typeName, JSON.stringify({ attributes }), read, validateAdapter(undefined));
    return this;
  }

  /**
   * Register an ephemeral resource under `typeName`: a value produced for the
   * duration of a single operation and never written to state. `open` runs during
   * plan *and* apply; `renew`/`close` receive only the handle `open` returned in
   * `private`.
   */
  ephemeral<S extends z.ZodObject<z.ZodRawShape>>(typeName: string, def: Ephemeral<S>): this {
    type M = z.infer<S>;
    const open = adapt(async (config: M) => {
      const opened = await def.open(config);
      try {
        return {
          result: keepSpelling(
            def.schema,
            config,
            validateOut(def.schema, opened.result, `ephemeral ${typeName} open`, {
              writeOnly: def.writeOnly,
            }),
          ),
          private: opened.private,
          renewAt: opened.renewAt,
        };
      } catch (e) {
        // Terraform only closes what it saw open.
        if (def.close && opened.private !== undefined) {
          try {
            await def.close(opened.private);
          } catch (c) {
            throw new Error(`${messageOf(e)}\nclosing it failed as well: ${messageOf(c)}`);
          }
        }
        throw e;
      }
    }, def.schema);
    // renew/close receive the raw private handle string, not marshalled JSON.
    const renew: RawHandler = async (err, handle) => {
      if (err) throw err;
      const refreshed = (def.renew && (await def.renew(handle))) || {};
      return JSON.stringify({ private: refreshed.private, renewAt: refreshed.renewAt });
    };
    const close: RawHandler = async (err, handle) => {
      if (err) throw err;
      if (def.close) await def.close(handle);
      return "null";
    };
    this.raw.ephemeral(
      typeName,
      schemaJson(def.schema, def),
      open,
      renew,
      close,
      validateAdapter(def.validate, def.schema),
    );
    return this;
  }

  /**
   * Register a list resource under `typeName`: a queryable enumeration of the
   * existing instances of the managed resource of the same name. Driven by
   * `terraform query`. The model `schema` must declare an identity.
   */
  listResource<S extends z.ZodObject<z.ZodRawShape>, C extends z.ZodObject<z.ZodRawShape>>(
    typeName: string,
    def: ListResource<S, C>,
  ): this {
    const list = ctxAdapt<z.infer<C>, ListItem<z.infer<S>>[]>(def.config, async (query, ctx) => {
      const items = await def.list(query, ctx);
      return items.map((item, i) => ({
        displayName: item.displayName,
        resource: validateOut(def.schema, item.resource, `list resource ${typeName}[${i}]`, {
          stored: true,
          computed: def.computed,
          writeOnly: def.writeOnly,
        }),
      }));
    });
    this.raw.listResource(
      typeName,
      schemaJson(def.config),
      schemaJson(def.schema, def),
      list,
      validateAdapter(def.validate, def.config),
    );
    return this;
  }

  /**
   * Register a state store (Terraform backend) under `typeName`. `configure`
   * connects the {@link StateBackend} the byte/lock operations then route to.
   */
  stateStore<S extends z.ZodObject<z.ZodRawShape>>(typeName: string, def: StateStore<S>): this {
    let backend: StateBackend | undefined;
    const need = (): StateBackend => {
      if (!backend) throw new Error(`state store "${typeName}" is not configured`);
      return backend;
    };
    const configure = adapt(async (cfg: z.infer<S>) => {
      backend = await def.configure(cfg);
      return null;
    }, def.schema);
    const read: RawHandler = async (err, input) => {
      if (err) throw err;
      const result = await need().readState(JSON.parse(input) as string);
      return JSON.stringify(result ?? null);
    };
    const write: RawHandler = async (err, input) => {
      if (err) throw err;
      const { stateId, data } = JSON.parse(input) as { stateId: string; data: string };
      await need().writeState(stateId, data);
      return "null";
    };
    const lock: RawHandler = async (err, input) => {
      if (err) throw err;
      const { stateId, operation } = JSON.parse(input) as { stateId: string; operation: string };
      return JSON.stringify(await need().lock(stateId, operation));
    };
    const unlock: RawHandler = async (err, input) => {
      if (err) throw err;
      const { stateId, lockId } = JSON.parse(input) as { stateId: string; lockId: string };
      await need().unlock(stateId, lockId);
      return "null";
    };
    const states: RawHandler = async (err) => {
      if (err) throw err;
      return JSON.stringify(await need().states());
    };
    const del: RawHandler = async (err, input) => {
      if (err) throw err;
      await need().deleteState(JSON.parse(input) as string);
      return "null";
    };
    this.raw.stateStore(
      typeName,
      schemaJson(def.schema),
      configure,
      validateAdapter(def.validate, def.schema),
      read,
      write,
      lock,
      unlock,
      states,
      del,
    );
    return this;
  }

  /**
   * Register a provider-defined action under `typeName`: an imperative operation
   * triggered from configuration. `invoke` performs the side effect and may stream
   * progress via `ctx.progress(...)`; `plan` (optional) is a dry run that throws to
   * fail planning.
   */
  action<S extends z.ZodObject<z.ZodRawShape>>(typeName: string, def: Action<S>): this {
    type M = z.infer<S>;
    // `plan` reports failure as a diagnostics array (a thrown error becomes one).
    const plan: RawHandler = async (err, input) => {
      if (err) throw err;
      if (!def.plan) return "[]";
      const config = reviveDraft<M>(def.schema, parseDraft(input));
      try {
        await def.plan(config);
        return "[]";
      } catch (e) {
        const message = e instanceof Error ? e.message : String(e);
        return JSON.stringify([{ severity: "error", summary: message }]);
      }
    };
    const invoke = ctxAdapt<M, null>(def.schema, async (config, ctx) => {
      await def.invoke(config, ctx);
      return null;
    });
    this.raw.action(
      typeName,
      schemaJson(def.schema),
      validateAdapter(def.validate, def.schema),
      plan,
      invoke,
    );
    return this;
  }

  /**
   * Serve the provider over the Terraform plugin protocol. Resolves only when
   * the host shuts the provider down, so `await` it to stay running.
   */
  serve(): Promise<void> {
    native.onCancel(async () => {
      stopping.abort();
      return "null";
    });
    // The addon handles both. But it chains to the handlers it finds, and Node's own
    // re-raise the signal, which would go on forever; these replace them.
    for (const signal of ["SIGINT", "SIGTERM"] as const) process.on(signal, () => {});
    // Nothing else keeps the process alive, so that it can exit when this is over.
    const alive = setInterval(() => {}, 1 << 30);
    return this.raw.serve().finally(() => clearInterval(alive));
  }
}
