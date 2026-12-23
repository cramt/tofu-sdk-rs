/**
 * Schema derivation: Zod model → `cty` type constraint + dispositions (the shape
 * the native addon consumes). This is a **pure** module — it imports no native
 * binding — so it can be unit-tested on its own.
 *
 * ## Everything in the Zod type, as much as possible
 *
 * The cty type is read **directly from the Zod type** (via Zod 4's `_zod.def`),
 * not through `z.toJSONSchema` (which throws on `.transform` and loses structure).
 * The Terraform-specific dispositions Zod has no built-in for — `computed`,
 * `forceNew`, `sensitive`, `writeOnly`, `deprecated`, `block`, `set` — are read
 * from **per-field `.meta({...})`** (typed via the {@link TfMeta} augmentation of
 * Zod's `GlobalMeta`), so a field carries its own meaning:
 *
 * ```ts
 * z.object({
 *   name: z.string().meta({ forceNew: true }),
 *   arn:  z.string().meta({ computed: true }),
 *   tags: z.set(z.string()),            // unordered, type-native
 * })
 * ```
 *
 * The older out-of-band disposition **arrays** (`{ computed: ["arn"], … }`) still
 * work and are merged in, so existing providers keep compiling; new code should
 * prefer the field metadata.
 *
 * ## The algebraic design law over the JSON seam
 *
 * "Order must not matter" is modeled as a **set**, so Terraform's structural diff
 * is order-insensitive for free (no dedup code) — the Zod analog of `HashSet<T>`
 * over `Vec<T>`. A scalar `z.set(T)` derives to a cty `set` directly (the boundary
 * marshals JS `Set` ⇄ JSON array; see {@link reviveSets}). A `z.set` of objects is
 * rejected — a JS `Set` can't dedup objects by value — so for object/array sets
 * you tag a `z.array(...)` field `.meta({ set: true })` and the value stays a
 * plain array while the declared type becomes a cty `set`.
 */

import { z } from "zod";

/** Terraform dispositions attachable to a Zod field via `.meta({ … })`. */
export interface TfMeta {
  /** Provider-computed (read-only): filled by handlers, "known after apply". */
  computed?: boolean;
  /** A change forces the resource to be replaced. */
  forceNew?: boolean;
  /** The value should be redacted in UI/logs. */
  sensitive?: boolean;
  /** Supplied at apply time but never persisted to state (e.g. a secret). */
  writeOnly?: boolean;
  /** Marked deprecated (a boolean notice). */
  deprecated?: boolean;
  /**
   * Part of the resource's **identity** — the stable key Terraform tracks the
   * resource by (import-by-identity, cross-config tracking). Mirrors Rust's
   * `#[facet(terraform::identity)]`; usually a computed `id`/`arn` or a
   * `forceNew` natural key.
   */
  identity?: boolean;
  /** Render as a nested HCL block (`name { … }`) instead of an attribute. */
  block?: boolean;
  /**
   * Force (`true`) or forbid (`false`) **nested-attribute** treatment of a
   * structured field (`z.object` / `z.array(z.object)` / `z.record(z.object)`) —
   * assignment syntax `foo = { … }` / `foo = [{ … }]` whose inner fields carry
   * their own dispositions (`computed`/`sensitive`/…). Normally you don't set
   * this: a structured field is promoted to a nested attribute **automatically**
   * whenever an inner field needs a disposition a flat cty object can't express
   * (`computed`/`sensitive`/`writeOnly`), and stays a flat cty `object` otherwise.
   * `nested: true` forces it; `nested: false` keeps the flat object (dropping
   * inner dispositions). Distinct from `block` (which uses HCL block syntax).
   */
  nested?: boolean;
  /**
   * Treat an **array** field as an unordered cty `set` (no spurious diff on
   * reorder). Redundant on a `z.set(scalar)` field, which is already a set.
   */
  set?: boolean;
  /**
   * Marks a field of a **plural data source** as a query input (the rest of the
   * model is the computed result element). The Zod-field equivalent of the
   * `searchKeys` array.
   */
  searchKey?: boolean;
}

// Make `.meta({ computed: true })` type-checked: Terraform keys join Zod's
// built-in `GlobalMeta` (which carries `title`/`description`/…).
declare module "zod" {
  interface GlobalMeta extends TfMeta {}
}

/** A `cty` type constraint in its JSON form, the shape the native addon takes. */
export type CtyType =
  | "string"
  | "number"
  | "bool"
  | "dynamic"
  | ["list", CtyType]
  | ["set", CtyType]
  | ["map", CtyType]
  | ["object", Record<string, CtyType>]
  | ["object", Record<string, CtyType>, string[]];

/** Field names of a Zod object schema, as a string-key union. */
export type FieldName<S extends z.ZodObject<z.ZodRawShape>> = keyof z.infer<S> & string;

/**
 * The legacy out-of-band dispositions, keyed to real schema fields. Prefer
 * per-field `.meta({ … })`; these arrays are merged in for back-compat.
 */
export interface Dispositions<S extends z.ZodObject<z.ZodRawShape>> {
  /** Provider-computed (read-only) attributes. */
  computed?: FieldName<S>[];
  /** Attributes whose change forces the resource to be replaced. */
  forceNew?: FieldName<S>[];
  /** Attributes whose values should be redacted. */
  sensitive?: FieldName<S>[];
  /** Write-only attributes: supplied at apply time, never persisted. */
  writeOnly?: FieldName<S>[];
  /** Attributes marked deprecated. */
  deprecated?: FieldName<S>[];
  /** Attributes forming the resource's identity (import-by-identity, tracking). */
  identity?: FieldName<S>[];
  /** Array fields to derive as unordered cty `set`s rather than lists. */
  set?: FieldName<S>[];
  /** Fields to render as nested blocks (`name { … }`). */
  blocks?: FieldName<S>[];
}

/** One cty attribute in the schema JSON the native addon consumes. */
export interface AttributeJson {
  name: string;
  type: CtyType;
  required: boolean;
  optional: boolean;
  computed: boolean;
  forceNew: boolean;
  sensitive: boolean;
  writeOnly: boolean;
  deprecated: boolean;
  identity: boolean;
  /** The value the planner fills in when config leaves the attribute unset. */
  default?: unknown;
  /**
   * Present when this is a **nested attribute** (structured data whose inner
   * fields carry their own dispositions). `type` still holds the equivalent cty
   * type; `nestedType` declares the inner schema so inner `computed`/`sensitive`
   * survive. Absent for an ordinary attribute.
   */
  nestedType?: NestedTypeJson;
}

/** A nested-attribute descriptor: inner attributes repeated per a nesting mode. */
export interface NestedTypeJson {
  nesting: "single" | "list" | "set" | "map";
  attributes: AttributeJson[];
}

/** One nested-block descriptor in the schema JSON. */
export interface BlockJson {
  name: string;
  nesting: "single" | "list" | "set" | "map";
  minItems: number;
  maxItems: number;
  block: { attributes: AttributeJson[]; blocks: BlockJson[] };
}

// --- drafts --------------------------------------------------------------------

/**
 * A value Terraform cannot tell yet, because it comes from a resource that has not
 * been applied. A symbol, so it is equal only to itself and never passes for data.
 */
export const UNKNOWN: unique symbol = Symbol("unknown");
export type Unknown = typeof UNKNOWN;

/** Any value of a {@link Draft}: known, unset (`null`) or {@link UNKNOWN}. */
export type DraftValue<T> = Draft<NonNullable<T>> | null | Unknown;

/**
 * A model before all its values are known, as `validate`, `modifyPlan` and an
 * action's `plan` see it. Narrow a field with {@link isKnown} before using it.
 */
export type Draft<T> = T extends Set<infer U>
  ? Set<U | Unknown>
  : T extends (infer U)[]
    ? DraftValue<U>[]
    : T extends object
      ? { [K in keyof T]-?: DraftValue<T[K]> }
      : T;

/** Whether a draft value is there: neither unset nor {@link UNKNOWN}. */
export function isKnown<T>(value: T): value is Exclude<T, null | undefined | Unknown> {
  return value !== null && value !== undefined && (value as unknown) !== UNKNOWN;
}

/** Parse a draft sent by the addon, which spells unknown as a marker object. */
export function parseDraft(json: string): unknown {
  return JSON.parse(json, (_key, value) =>
    value !== null && typeof value === "object" && value["$tofu:unknown"] === true
      ? UNKNOWN
      : value,
  );
}

// --- Zod introspection -------------------------------------------------------

/** The slice of Zod 4's internal type def we read. */
interface ZodDef {
  type: string;
  innerType?: z.ZodType;
  defaultValue?: unknown;
  element?: z.ZodType;
  valueType?: z.ZodType;
  shape?: Record<string, z.ZodType>;
  values?: unknown[];
  in?: z.ZodType;
}

/** Read a Zod type's internal def (Zod 4 exposes it at `_zod.def`). */
function zdef(t: z.ZodType): ZodDef {
  const anyT = t as unknown as { _zod?: { def: ZodDef }; def?: ZodDef; _def?: ZodDef };
  const d = anyT._zod?.def ?? anyT.def ?? anyT._def;
  if (!d) throw new Error("could not read Zod type definition (unexpected Zod version)");
  return d;
}

/** Read a field's `.meta()` (Zod 4), or `undefined`. */
function readMeta(t: z.ZodType): TfMeta | undefined {
  return (t as unknown as { meta?: () => TfMeta | undefined }).meta?.();
}

/**
 * The optionality wrappers Zod stacks around a field. `optional`/`default` make
 * a field optional in cty terms; `nullable` does not (cty carries null at the
 * value level); the rest are transparent.
 */
const WRAPPERS = new Set([
  "optional",
  "default",
  "prefault",
  "nullable",
  "readonly",
  "catch",
  "nonoptional",
]);

interface Peeled {
  core: z.ZodType;
  /** The caller may leave the field out. */
  optional: boolean;
  /** `null` is one of the type's own values. */
  nullable: boolean;
  /** The `.default(…)` value, if any. */
  defaultValue: unknown;
  meta: TfMeta;
}

/**
 * Strip the optionality wrappers off a Zod type, returning the core type, whether
 * the field is **optional**, and the merged `.meta()` gathered across the chain
 * (a `.meta()` on the field survives wrappers like `.optional()`, which hide it
 * on an inner type).
 */
function peel(t: z.ZodType): Peeled {
  let optional = false;
  let nullable = false;
  let defaultValue: unknown;
  let cur = t;
  let meta: TfMeta = {};
  const seen = new Set<z.ZodType>();
  for (;;) {
    if (seen.has(cur)) break;
    seen.add(cur);
    const m = readMeta(cur);
    if (m) meta = { ...m, ...meta }; // outer (more specific) wins
    const d = zdef(cur);
    if (!WRAPPERS.has(d.type) || !d.innerType) return { core: cur, optional, nullable, defaultValue, meta };
    if (d.type === "optional" || d.type === "default" || d.type === "prefault") optional = true;
    if (d.type === "nonoptional") optional = false;
    if (d.type === "nullable") nullable = true;
    if (d.type === "default" || d.type === "prefault") defaultValue ??= d.defaultValue;
    cur = d.innerType;
  }
  return { core: cur, optional, nullable, defaultValue, meta };
}

/** Whether a Zod type is a cty scalar (string/number/bool family). */
function isScalar(t: z.ZodType): boolean {
  const d = zdef(peel(t).core);
  return ["string", "number", "int", "bigint", "boolean", "enum", "literal", "date"].includes(
    d.type,
  );
}

/** Map a Zod type to its `cty` type constraint. */
export function ctyFromZod(t: z.ZodType): CtyType {
  const { core } = peel(t);
  const d = zdef(core);
  switch (d.type) {
    case "string":
    case "enum":
    case "date": // cty has no date type; carry as a string
      return "string";
    case "literal":
      return literalCty(d.values ?? []);
    case "number":
    case "int":
    case "bigint":
      return "number";
    case "boolean":
      return "bool";
    case "any":
    case "unknown":
      return "dynamic";
    case "array":
      return ["list", ctyFromZod(d.element!)];
    case "set": {
      // A scalar JS `Set` round-trips as a JSON array (the boundary marshals it).
      // An object `Set` can't dedup by value — reject; use an array `.meta({set})`.
      const element = d.valueType!;
      if (!isScalar(element)) {
        throw new Error(
          "z.set(...) of objects/collections is not supported (a JS Set can't dedup " +
            "them by value); use z.array(...).meta({ set: true }) to derive a cty set",
        );
      }
      return ["set", ctyFromZod(element)];
    }
    case "record":
      return ["map", ctyFromZod(d.valueType!)];
    case "object": {
      const shape = d.shape ?? {};
      const fields: Record<string, CtyType> = {};
      const optional: string[] = [];
      for (const [name, ft] of Object.entries(shape)) {
        fields[name] = ctyFromZod(ft);
        if (peel(ft).optional) optional.push(name);
      }
      return optional.length > 0 ? ["object", fields, optional] : ["object", fields];
    }
    case "pipe":
      // A transform / codec is a **quotient type** (parse-don't-validate): its
      // structural cty is its *input* type, and the canonicalization it performs
      // drives diff suppression in the plan hook (`keepPrior`), not the schema.
      return ctyFromZod(d.in ?? z.unknown());
    case "transform":
    case "codec":
      throw new Error(
        `a bare ${d.type} has no input type to derive a cty from; ` +
          "use it as the tail of a pipe (e.g. z.string().transform(...))",
      );
    default:
      throw new Error(`unsupported Zod type for cty: ${d.type}`);
  }
}

/** Derive a cty scalar from a `z.literal(...)`'s value(s). */
function literalCty(values: unknown[]): CtyType {
  const v = values[0];
  switch (typeof v) {
    case "number":
      return "number";
    case "boolean":
      return "bool";
    default:
      return "string";
  }
}

/** Rewrite a `list` cty type to a `set` (for a set-marked array field). */
function asSet(type: CtyType): CtyType {
  return Array.isArray(type) && type[0] === "list" ? ["set", type[1]] : type;
}

/** The cty type of object field `key` (used by the plural data source wrapper). */
export function fieldCty(schema: z.ZodObject<z.ZodRawShape>, key: string): CtyType {
  const shape = zdef(schema).shape ?? {};
  return shape[key] ? ctyFromZod(shape[key]) : "string";
}

/** Field names tagged `.meta({ searchKey: true })` (plural data-source inputs). */
export function searchKeysOf(schema: z.ZodObject<z.ZodRawShape>): string[] {
  const shape = zdef(schema).shape ?? {};
  return Object.entries(shape)
    .filter(([, ft]) => peel(ft).meta.searchKey === true)
    .map(([name]) => name);
}

/** Ordered field names of a params object (positional parameter order). */
export function paramNames(params: z.ZodObject<z.ZodRawShape>): string[] {
  return Object.keys(zdef(params).shape ?? {});
}

/**
 * Top-level fields that are **quotient types** — a transform / codec (a `pipe`)
 * whose constructor canonicalizes (parse-don't-validate). Returns each field's
 * name and full schema; `schema.parse(rawValue)` yields the canonical form, used
 * to suppress spurious diffs ("keep prior" when canonical forms match).
 */
export function transformFields(
  schema: z.ZodObject<z.ZodRawShape>,
): { name: string; schema: z.ZodType }[] {
  const shape = zdef(schema).shape ?? {};
  return Object.entries(shape)
    .filter(([, ft]) => ["pipe", "transform", "codec"].includes(zdef(peel(ft).core).type))
    .map(([name, ft]) => ({ name, schema: ft }));
}

/** Whether two raw values of a quotient field are the same member of it. */
export function sameQuotient(schema: z.ZodType, a: unknown, b: unknown): boolean {
  if (!isKnown(a) || !isKnown(b)) return false;
  const [x, y] = [schema.safeParse(a), schema.safeParse(b)];
  return x.success && y.success && JSON.stringify(x.data) === JSON.stringify(y.data);
}

/**
 * Give `result` back the spelling of `given` wherever a quotient is only respelled:
 * Terraform compares a result with what it sent byte for byte.
 */
export function keepSpelling<T>(schema: z.ZodType, given: unknown, result: T): T {
  return respell(schema, given, result) as T;
}

const QUOTIENTS = ["pipe", "transform", "codec"];

function respell(t: z.ZodType, given: unknown, result: unknown): unknown {
  if (!isKnown(given) || !isKnown(result)) return result;
  const { core } = peel(t);
  const d = zdef(core);
  if (QUOTIENTS.includes(d.type)) return sameQuotient(t, given, result) ? given : result;
  // Respelling never changes what a value means, so there is no need to know which element
  // is which: take what fits from all of them, the most similar one last so that it
  // decides, or among equals the one at the same index.
  const element = (inner: z.ZodType, from: unknown[]) => (r: unknown, i: number) =>
    (i in from ? [from[i], ...from] : from)
      .map((g) => ({ g, distance: distance(inner, g, respell(inner, g, r)) }))
      .sort((a, b) => a.distance[0] - b.distance[0] || a.distance[1] - b.distance[1])
      .reduceRight((value, { g }) => respell(inner, g, value), r);
  switch (d.type) {
    case "object": {
      if (typeof given !== "object" || typeof result !== "object") return result;
      const out = { ...(result as Record<string, unknown>) };
      for (const [k, ft] of Object.entries(d.shape ?? {})) {
        if (k in out) out[k] = respell(ft, (given as Record<string, unknown>)[k], out[k]);
      }
      return out;
    }
    case "record":
      return Object.fromEntries(
        Object.entries(result as Record<string, unknown>).map(([k, v]) => [
          k,
          respell(d.valueType!, (given as Record<string, unknown>)[k], v),
        ]),
      );
    case "array":
      return Array.isArray(given) && Array.isArray(result)
        ? result.map(element(d.element!, given))
        : result;
    case "set":
      return given instanceof Set && result instanceof Set
        ? new Set([...result].map(element(d.valueType!, [...given])))
        : result;
    default:
      return result;
  }
}

/**
 * The number of settings in which `value` differs from `given`, then of computed values:
 * those say little about which element is which, and nothing where the plan left them open.
 */
function distance(t: z.ZodType, given: unknown, value: unknown): [number, number] {
  const { shape } = zdef(peel(t).core);
  if (!shape || !isKnown(given) || !isKnown(value)) return [differences(given, value), 0];
  const distance: [number, number] = [0, 0];
  for (const [k, ft] of Object.entries(shape)) {
    const [g, v] = [given, value].map((o) => (o as Record<string, unknown>)[k]);
    const computed = peel(ft).meta.computed === true;
    if (!computed || isKnown(g)) distance[computed ? 1 : 0] += differences(g, v);
  }
  return distance;
}

/** How many values differ between `a` and `b`. */
function differences(a: unknown, b: unknown): number {
  const isObject = (v: unknown): v is Record<string, unknown> =>
    typeof v === "object" && v !== null && !Array.isArray(v) && !(v instanceof Set);
  if (isObject(a) && isObject(b)) {
    const keys = new Set([...Object.keys(a), ...Object.keys(b)]);
    return [...keys].reduce((sum, k) => sum + differences(a[k], b[k]), 0);
  }
  return toWireJson(a ?? null) === toWireJson(b ?? null) ? 0 : 1;
}

/** The dispositions along an issue's path, for judging a null in a result. */
export function metaAt(schema: z.ZodType, path: PropertyKey[]): TfMeta[] {
  const metas: TfMeta[] = [];
  let cur: z.ZodType | undefined = schema;
  for (const step of path) {
    const d = zdef(peel(cur).core);
    cur = d.type === "object" ? d.shape?.[String(step)] : (d.element ?? d.valueType);
    if (!cur) break;
    metas.push(peel(cur).meta);
  }
  return metas;
}

/** An attribute path: a sequence of attribute names and list/set indices. */
export type Path = (string | number)[];

/** What a `modifyPlan` hook returns: attribute paths to force-replace, mark
 * unknown, or reset to the prior value (diff suppression). */
export interface PlanModificationResult {
  /** Paths whose change should force the resource to be replaced. */
  replace?: Path[];
  /** Paths to mark unknown (computed-by-rule, known after apply). */
  unknown?: Path[];
  /** Paths to reset to the prior value (suppress a spurious diff). */
  keepPrior?: Path[];
}

/** Whether a Zod type admits null (`.optional()` / `.nullable()` / `.default()`). */
function allowsNull(t: z.ZodType): boolean {
  let cur = t;
  const seen = new Set<z.ZodType>();
  for (;;) {
    if (seen.has(cur)) return false;
    seen.add(cur);
    const d = zdef(cur);
    if (["nullable", "optional", "default", "prefault"].includes(d.type)) return true;
    if (WRAPPERS.has(d.type) && d.innerType) cur = d.innerType;
    else return false;
  }
}

/**
 * Build the function-signature JSON the addon consumes, from a params **object**
 * (its key order is the positional parameter order), a return schema, and an
 * optional trailing **variadic** element type (a single uniform schema, mirroring
 * Rust's `VariadicFunction::VarArg`).
 */
export function functionSignatureJson(
  params: z.ZodObject<z.ZodRawShape>,
  returns: z.ZodType,
  opts: { summary?: string; description?: string; variadic?: z.ZodType } = {},
): string {
  const shape = zdef(params).shape ?? {};
  const paramList = Object.entries(shape).map(([name, ft]) => ({
    name,
    type: ctyFromZod(ft),
    allowNull: allowsNull(ft),
  }));
  return JSON.stringify({
    params: paramList,
    variadic: opts.variadic
      ? { name: "varargs", type: ctyFromZod(opts.variadic), allowNull: allowsNull(opts.variadic) }
      : undefined,
    return: ctyFromZod(returns),
    summary: opts.summary ?? "",
    description: opts.description ?? "",
  });
}

// --- schema JSON -------------------------------------------------------------

/**
 * If `core` is a structured type carrying inner objects — `object` (single),
 * `array(object)` (list/set), or `record(object)` (map) — return the inner
 * object Zod type and the nesting mode; otherwise `undefined`. `markedSet` picks
 * `set` over `list` for an array.
 */
function objectCore(
  core: z.ZodType,
  markedSet: boolean,
): { obj: z.ZodType; nesting: NestedTypeJson["nesting"] } | undefined {
  const d = zdef(core);
  if (d.type === "object") return { obj: core, nesting: "single" };
  if (d.type === "array" && zdef(peel(d.element!).core).type === "object") {
    return { obj: peel(d.element!).core, nesting: markedSet ? "set" : "list" };
  }
  if (d.type === "record" && zdef(peel(d.valueType!).core).type === "object") {
    return { obj: peel(d.valueType!).core, nesting: "map" };
  }
  return undefined;
}

/**
 * Whether an object type (recursively) contains a field that needs
 * nested-attribute treatment: a disposition a flat cty object can't carry
 * (`computed`/`sensitive`/`writeOnly`, a `.default(…)`), or an explicit
 * `.meta({ nested: true })`.
 * `.meta({ nested: false })` opts a subtree out.
 */
function needsNestedType(obj: z.ZodType): boolean {
  const shape = zdef(peel(obj).core).shape ?? {};
  return Object.values(shape).some((ft) => {
    const { core, defaultValue, meta } = peel(ft);
    if (defaultValue !== undefined) return true;
    if (meta.computed === true || meta.sensitive === true || meta.writeOnly === true) return true;
    if (meta.nested === false) return false;
    const oc = objectCore(core, meta.set === true);
    if (!oc) return false;
    return meta.nested === true || needsNestedType(oc.obj);
  });
}

/**
 * Decide whether a field should be emitted as a **nested attribute** and, if so,
 * build its descriptor. Auto-promotes a structured field the moment an inner
 * field needs a disposition a flat cty object can't express; `.meta({ nested })`
 * forces (`true`) or forbids (`false`) it explicitly.
 */
function nestedTypeFor(ft: z.ZodType, markedSet: boolean): NestedTypeJson | undefined {
  const { core, meta } = peel(ft);
  if (meta.nested === false) return undefined;
  const oc = objectCore(core, markedSet);
  if (!oc) return undefined;
  if (meta.nested !== true && !needsNestedType(oc.obj)) return undefined;
  return { nesting: oc.nesting, attributes: attributesFromObject(oc.obj) };
}

/** Build one attribute descriptor from a field's Zod type (meta-only
 * dispositions; recurses into nested-attribute types). Shared by block contents
 * and nested-attribute contents. */
function attributeJson(name: string, ft: z.ZodType): AttributeJson {
  const { optional, defaultValue, meta } = peel(ft);
  const computed = meta.computed === true;
  const isSet = meta.set === true;
  const nestedType = nestedTypeFor(ft, isSet);
  // Same three-flag rule as the top level: optional + computed must coexist (an
  // inner field the user may set, else the server fills it).
  const required = !optional && !computed;
  return {
    name,
    type: isSet ? asSet(ctyFromZod(ft)) : ctyFromZod(ft),
    required,
    optional: optional && !required,
    computed,
    forceNew: meta.forceNew === true,
    sensitive: meta.sensitive === true,
    writeOnly: meta.writeOnly === true,
    deprecated: meta.deprecated === true,
    identity: meta.identity === true,
    ...(defaultValue !== undefined ? { default: defaultValue } : {}),
    ...(nestedType ? { nestedType } : {}),
  };
}

/** Derive attributes from an object Zod type (a block's or nested type's contents). */
function attributesFromObject(obj: z.ZodType): AttributeJson[] {
  const shape = zdef(peel(obj).core).shape ?? {};
  return Object.entries(shape).map(([name, ft]) => attributeJson(name, ft));
}

/**
 * Build a nested-block descriptor for `name` from its Zod type. An `array` field
 * is a repeatable block — `set`-nested when `markedSet`, else `list`; a bare
 * object is a `single` block (required when the field itself is required).
 */
function blockFromField(name: string, ft: z.ZodType, markedSet: boolean): BlockJson {
  const { core, optional } = peel(ft);
  const d = zdef(core);
  if (d.type === "array") {
    return {
      name,
      nesting: markedSet ? "set" : "list",
      minItems: 0,
      maxItems: 0,
      block: { attributes: attributesFromObject(d.element!), blocks: [] },
    };
  }
  return {
    name,
    nesting: "single",
    minItems: optional ? 0 : 1,
    // Terraform requires min == max for single nesting; an optional block is one
    // whose value may be null.
    maxItems: optional ? 0 : 1,
    block: { attributes: attributesFromObject(core), blocks: [] },
  };
}

/**
 * Build the `{ attributes, blocks }` schema JSON the native addon consumes,
 * reading dispositions from per-field `.meta()` merged with the legacy arrays.
 */
export function schemaJson(
  schema: z.ZodObject<z.ZodRawShape>,
  dispositions: Dispositions<z.ZodObject<z.ZodRawShape>> = {},
): string {
  const arr = (names?: string[]) => new Set<string>(names ?? []);
  const aComputed = arr(dispositions.computed);
  const aForceNew = arr(dispositions.forceNew);
  const aSensitive = arr(dispositions.sensitive);
  const aWriteOnly = arr(dispositions.writeOnly);
  const aDeprecated = arr(dispositions.deprecated);
  const aIdentity = arr(dispositions.identity);
  const aSet = arr(dispositions.set);
  const aBlocks = arr(dispositions.blocks);

  const shape = zdef(schema).shape ?? {};
  const attributes: AttributeJson[] = [];
  const blocks: BlockJson[] = [];
  for (const [name, ft] of Object.entries(shape)) {
    const { optional, defaultValue, meta } = peel(ft);
    const isBlock = meta.block === true || aBlocks.has(name);
    const isSet = meta.set === true || aSet.has(name);
    if (isBlock) {
      blocks.push(blockFromField(name, ft, isSet));
      continue;
    }
    const isComputed = meta.computed === true || aComputed.has(name);
    // `required`/`optional`/`computed` are three independent flags in the IR.
    // The optional *wrapper* (`.optional()`/`.default()`) means "the user may set
    // this"; `computed` means "the provider may fill it". Combining them —
    // `z.string().optional().meta({ computed: true })` → **optional + computed**,
    // the single most common attribute shape in real providers (a value the user
    // can set, else the server defaults it and Terraform tracks it). A field is
    // `required` only when it is neither optional-wrapped nor computed.
    const isRequired = !optional && !isComputed;
    const type = isSet ? asSet(ctyFromZod(ft)) : ctyFromZod(ft);
    const nestedType = nestedTypeFor(ft, isSet);
    attributes.push({
      name,
      type,
      required: isRequired,
      optional: optional && !isRequired,
      computed: isComputed,
      forceNew: meta.forceNew === true || aForceNew.has(name),
      sensitive: meta.sensitive === true || aSensitive.has(name),
      writeOnly: meta.writeOnly === true || aWriteOnly.has(name),
      deprecated: meta.deprecated === true || aDeprecated.has(name),
      identity: meta.identity === true || aIdentity.has(name),
      ...(defaultValue !== undefined ? { default: defaultValue } : {}),
      ...(nestedType ? { nestedType } : {}),
    });
  }
  return JSON.stringify({ attributes, blocks }, setReplacer);
}

// --- boundary marshaling (JS Set ⇄ JSON array) -------------------------------

/**
 * Revive a parsed JSON value into the shape `z.infer` promises: the JSON arrays
 * that back `z.set(scalar)` fields become JS `Set`s, and an unset attribute, which
 * Terraform sends as `null`, is left out where the type says `.optional()` rather
 * than `.nullable()`. Without the latter, a handler returning `{ ...planned }` would
 * not match its own schema.
 */
export function reviveSets<T>(schema: z.ZodType, value: unknown): T {
  return revive(schema, value, false) as T;
}

/** {@link reviveSets} for a {@link Draft}, where unset stays `null`. */
export function reviveDraft<T>(schema: z.ZodType, value: unknown): Draft<T> {
  return revive(schema, value, true) as Draft<T>;
}

function revive(t: z.ZodType, value: unknown, draft: boolean): unknown {
  if (value === null || value === undefined) return value;
  const d = zdef(peel(t).core);
  const each = (element: z.ZodType) => (v: unknown) => revive(element, v, draft);
  switch (d.type) {
    case "set":
      return Array.isArray(value) ? new Set(value.map(each(d.valueType!))) : value;
    case "array":
      return Array.isArray(value) ? value.map(each(d.element!)) : value;
    case "object": {
      if (typeof value !== "object") return value;
      const out: Record<string, unknown> = { ...(value as Record<string, unknown>) };
      for (const [k, ft] of Object.entries(d.shape ?? {})) {
        if (!(k in out)) continue;
        const { optional, nullable } = peel(ft);
        if (out[k] === null && optional && !nullable && !draft) delete out[k];
        else out[k] = revive(ft, out[k], draft);
      }
      return out;
    }
    case "record": {
      if (typeof value !== "object") return value;
      return Object.fromEntries(
        Object.entries(value as Record<string, unknown>).map(([k, v]) => [
          k,
          revive(d.valueType!, v, draft),
        ]),
      );
    }
    default:
      return value;
  }
}

/** A `JSON.stringify` replacer that renders any JS `Set` as an array (the wire
 * form of a cty set). Used for every handler result so `z.set` fields serialize. */
export function setReplacer(_key: string, value: unknown): unknown {
  return value instanceof Set ? Array.from(value) : value;
}

/** `JSON.stringify` with set-aware encoding (a `Set` → its array form). */
export function toWireJson(value: unknown): string {
  return JSON.stringify(value ?? null, setReplacer);
}
