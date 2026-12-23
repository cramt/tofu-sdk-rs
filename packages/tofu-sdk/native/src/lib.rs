//! Node native addon: a thin napi-rs bridge over the dynamic provider seam in
//! `terraform-runtime`.
//!
//! JavaScript supplies, per resource/data source, a schema description (cty-typed
//! attributes as JSON) and async lifecycle handlers. This crate:
//!
//! - parses the schema JSON into a `terraform-ir` [`Block`];
//! - implements the erased [`DynResource`]/[`DynDataSource`]/[`DynEphemeral`]
//!   traits by calling the JS handlers (marshalling the dynamic `Value` to/from
//!   JSON across the boundary, typed by the schema); and
//! - runs the real tfplugin6 server in-process via `terraform_runtime::serve`.
//!
//! All Terraform/protocol concerns stay in Rust; JS only sees decoded values.

#![allow(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};

use napi::bindgen_prelude::*;
use napi::threadsafe_function::ThreadsafeFunction;
use napi_derive::napi;

use std::time::{Duration, SystemTime};

use terraform_codec::{decode_json, encode_json};
use terraform_ir::{
    AttributeSchema, Block, Disposition, FunctionSignature, IdentityAttribute, IdentitySchema,
    NestedBlock, NestedType, NestingMode, Parameter,
};
use terraform_runtime::{
    async_trait, current_ctx, serve as serve_provider, Ctx, Diag, Diagnostics, DynAction,
    DynConfigure, DynDataSource, DynEphemeral, DynFunction, DynListItem, DynListResource,
    DynResource, DynStateBackend, DynStateStore, DynValidateConfig, FunctionError, Path,
    PlanModifications, Provider as RtProvider, Severity,
};
use terraform_value::{Type, Value};

/// An async JS handler: takes a JSON string, returns a `Promise<string>`.
///
/// Weak (the last parameter): a registered handler must not keep the process alive once
/// `serve` is done, or the host has to kill it.
///
/// Note: napi's type-def generator can't see through this alias, so the
/// `#[napi]` method signatures below spell the type out in full (which makes the
/// generated `index.d.ts` correct); this alias is only for the Rust internals.
type Handler = ThreadsafeFunction<String, Promise<String>, String, Status, true, true>;

// --- marshalling ------------------------------------------------------------
//
// Both directions go through facet (no hand-rolled JSON): `encode_json` lowers a
// `Value` to a dynamic `facet_value::Value` which `facet_json` serializes, and
// the reverse parses with `facet_json` then types it with `decode_json` under
// the attribute's cty `Type`.

/// Serialize a dynamic [`Value`] to a JSON string for the JS boundary.
fn value_to_json(value: &Value) -> std::result::Result<String, String> {
    facet_json::to_string(&encode_json(value)).map_err(|e| e.to_string())
}

/// The JSON a [`Value::Unknown`] crosses the boundary as, where the handler can be
/// asked about one (`ts/index.ts` revives it to its `UNKNOWN` symbol).
const UNKNOWN_KEY: &str = "$tofu:unknown";

/// [`value_to_json`] for a draft: unknowns stay distinguishable from null.
fn draft_to_json(value: &Value) -> std::result::Result<String, String> {
    fn mark(value: &Value) -> Value {
        let all = |items: &[Value]| items.iter().map(mark).collect();
        match value {
            Value::Unknown => Value::Object(
                [(UNKNOWN_KEY.to_string(), Value::Bool(true))]
                    .into_iter()
                    .collect(),
            ),
            Value::List(items) => Value::List(all(items)),
            Value::Set(items) => Value::Set(all(items)),
            Value::Tuple(items) => Value::Tuple(all(items)),
            Value::Map(m) => Value::Map(m.iter().map(|(k, v)| (k.clone(), mark(v))).collect()),
            Value::Object(m) => {
                Value::Object(m.iter().map(|(k, v)| (k.clone(), mark(v))).collect())
            }
            other => other.clone(),
        }
    }
    value_to_json(&mark(value))
}

/// Parse a handler's JSON result back into a typed [`Value`] under `ty`.
fn json_to_value(json: &str, ty: &Type) -> std::result::Result<Value, String> {
    let parsed: facet_value::Value =
        facet_json::from_slice(json.as_bytes()).map_err(|e| e.to_string())?;
    decode_json(&parsed, ty).map_err(|e| e.to_string())
}

/// Build a [`Block`] from the JS schema description:
/// `{ "attributes": [ { "name", "type": <cty-json>, "required"?, "optional"?,
/// "computed"?, "forceNew"?, "sensitive"?, "writeOnly"?, "deprecated"?,
/// "description"? }, ... ],
///   "blocks"?: [ { "name", "nesting"?, "minItems"?, "maxItems"?, "block": <schema> }, ... ] }`.
fn block_from_schema_json(json: &str) -> std::result::Result<Block, String> {
    let parsed: facet_value::Value =
        facet_json::from_slice(json.as_bytes()).map_err(|e| e.to_string())?;
    block_from_schema_value(&parsed)
}

/// Build a [`Block`] from an already-parsed schema object. Factored out of
/// [`block_from_schema_json`] so nested blocks (whose `block` field is itself a
/// schema object) can recurse.
fn block_from_schema_value(parsed: &facet_value::Value) -> std::result::Result<Block, String> {
    let obj = parsed.as_object().ok_or("schema must be a JSON object")?;
    let attrs = obj
        .get("attributes")
        .and_then(|v| v.as_array())
        .ok_or("schema must have an `attributes` array")?;

    let mut attributes = Vec::with_capacity(attrs.len());
    for attr in attrs.iter() {
        attributes.push(attribute_from_value(attr)?);
    }

    // Nested blocks are optional; absent `blocks` means a leaf block.
    let mut nested_blocks = Vec::new();
    if let Some(blocks) = obj.get("blocks").and_then(|v| v.as_array()) {
        for b in blocks.iter() {
            nested_blocks.push(nested_block_from_value(b)?);
        }
    }

    Ok(Block {
        attributes,
        nested_blocks,
    })
}

/// Build a resource [`IdentitySchema`] from a schema description's top-level
/// attributes flagged `"identity": true` — the dynamic-seam analog of the
/// reflection path's `#[facet(terraform::identity)]`. Each becomes a
/// `required_for_import` identity attribute carrying the attribute's own cty type
/// (version 0, matching the reflection projection). Returns `None` when no
/// attribute is flagged, so a resource without identity stays unaffected.
fn identity_from_schema_json(json: &str) -> std::result::Result<Option<IdentitySchema>, String> {
    let parsed: facet_value::Value =
        facet_json::from_slice(json.as_bytes()).map_err(|e| e.to_string())?;
    let obj = parsed.as_object().ok_or("schema must be a JSON object")?;
    let Some(attrs) = obj.get("attributes").and_then(|v| v.as_array()) else {
        return Ok(None);
    };

    let mut attributes = Vec::new();
    for attr in attrs.iter() {
        let ao = attr.as_object().ok_or("each attribute must be an object")?;
        if !ao
            .get("identity")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            continue;
        }
        let name = ao
            .get("name")
            .and_then(|v| v.as_string())
            .ok_or("identity attribute is missing a string `name`")?
            .as_str()
            .to_string();
        let ty = cty_type_from(
            ao.get("type")
                .ok_or_else(|| format!("identity attribute `{name}` is missing a `type`"))?,
        )?;
        attributes.push(IdentityAttribute {
            name,
            ty,
            description: ao
                .get("description")
                .and_then(|v| v.as_string())
                .map(|s| s.as_str().to_string()),
            required_for_import: true,
            optional_for_import: false,
        });
    }
    Ok((!attributes.is_empty()).then_some(IdentitySchema {
        version: 0,
        attributes,
    }))
}

/// Parse one attribute descriptor:
/// `{ "name", "type": <cty-json>, "required"?, "optional"?, "computed"?,
///    "forceNew"?, "sensitive"?, "writeOnly"?, "deprecated"?, "description"?,
///    "nestedType"?: { "nesting", "attributes": [ … ] } }`.
///
/// A `nestedType` makes this a Terraform **nested attribute** — its inner
/// attributes each carry their own dispositions (and may themselves nest). The
/// `type` field still holds the equivalent `cty` type so the codec en/decodes
/// the value; `nestedType` drives schema emission and plan-time unknown marking.
fn attribute_from_value(attr: &facet_value::Value) -> std::result::Result<AttributeSchema, String> {
    let ao = attr.as_object().ok_or("each attribute must be an object")?;
    let name = ao
        .get("name")
        .and_then(|v| v.as_string())
        .ok_or("attribute is missing a string `name`")?
        .as_str()
        .to_string();
    let type_val = ao
        .get("type")
        .ok_or_else(|| format!("attribute `{name}` is missing a `type`"))?;
    let ty = cty_type_from(type_val)?;
    let flag = |key: &str| ao.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    let nested_type = match ao.get("nestedType") {
        Some(nt) => Some(nested_type_from_value(nt, &name)?),
        None => None,
    };
    let write_only = flag("writeOnly");
    let default = ao
        .get("default")
        .map(|v| decode_json(v, &ty))
        .transpose()
        .map_err(|e| format!("attribute `{name}` has an invalid default: {e}"))?;
    let disposition = match (flag("required"), flag("optional"), flag("computed")) {
        (false, true, _) if !write_only && default.is_some() => {
            default.map_or(Disposition::OPTIONAL, Disposition::Default)
        }
        (true, false, false) => Disposition::Required { write_only },
        (false, true, false) => Disposition::Optional { write_only },
        (false, false, true) if !write_only => Disposition::Computed,
        (false, true, true) if !write_only => Disposition::OptionalComputed,
        (_, _, true) if write_only => {
            return Err(format!(
                "attribute `{name}` is both writeOnly and computed: a write-only value \
                 comes from the caller"
            ))
        }
        _ => {
            return Err(format!(
                "attribute `{name}` must be required, optional and/or computed"
            ))
        }
    };
    Ok(AttributeSchema {
        name,
        ty,
        disposition,
        description: ao
            .get("description")
            .and_then(|v| v.as_string())
            .map(|s| s.as_str().to_string()),
        sensitive: flag("sensitive"),
        force_new: flag("forceNew"),
        deprecated: flag("deprecated").then(String::new),
        nested_type,
    })
}

/// Parse a nested-attribute type: `{ "nesting", "attributes": [ … ] }`. The
/// nesting mode defaults to `single`; inner attributes recurse through
/// [`attribute_from_value`].
fn nested_type_from_value(
    value: &facet_value::Value,
    attr_name: &str,
) -> std::result::Result<NestedType, String> {
    let no = value
        .as_object()
        .ok_or_else(|| format!("attribute `{attr_name}` nestedType must be an object"))?;
    let nesting = match no
        .get("nesting")
        .and_then(|v| v.as_string())
        .map(|s| s.as_str())
    {
        Some("list") => NestingMode::List,
        Some("set") => NestingMode::Set,
        Some("map") => NestingMode::Map,
        // A single nested object is the default.
        Some("single") | None => NestingMode::Single,
        Some(other) => {
            return Err(format!(
                "attribute `{attr_name}` nestedType has unknown nesting `{other}`"
            ))
        }
    };
    let attrs = no
        .get("attributes")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("attribute `{attr_name}` nestedType needs an `attributes` array"))?;
    let mut attributes = Vec::with_capacity(attrs.len());
    for a in attrs.iter() {
        attributes.push(attribute_from_value(a)?);
    }
    Ok(NestedType {
        nesting,
        attributes,
    })
}

/// Parse one nested-block descriptor:
/// `{ "name", "nesting"?, "minItems"?, "maxItems"?, "block": <schema> }`.
fn nested_block_from_value(value: &facet_value::Value) -> std::result::Result<NestedBlock, String> {
    let bo = value.as_object().ok_or("each block must be an object")?;
    let name = bo
        .get("name")
        .and_then(|v| v.as_string())
        .ok_or("block is missing a string `name`")?
        .as_str()
        .to_string();
    let nesting = match bo
        .get("nesting")
        .and_then(|v| v.as_string())
        .map(|s| s.as_str())
    {
        Some("single") => NestingMode::Single,
        Some("set") => NestingMode::Set,
        Some("map") => NestingMode::Map,
        // The common case (a repeatable `name { … }`) and the default.
        Some("list") | None => NestingMode::List,
        Some(other) => return Err(format!("block `{name}` has unknown nesting `{other}`")),
    };
    let int = |key: &str| {
        bo.get(key)
            .and_then(|v| v.as_number())
            .and_then(|n| n.to_i64())
    };
    let inner = bo
        .get("block")
        .ok_or_else(|| format!("block `{name}` is missing a `block` schema"))?;
    let block = block_from_schema_value(inner)?;
    Ok(NestedBlock {
        name,
        nesting,
        block,
        min_items: int("minItems").unwrap_or(0),
        max_items: int("maxItems").unwrap_or(0),
    })
}

/// Decode a `cty` type constraint (itself JSON) by re-serializing it and reusing
/// the canonical cty decoder — the same trick `block_from_schema_value` uses.
fn cty_type_from(value: &facet_value::Value) -> std::result::Result<Type, String> {
    let bytes = facet_json::to_string(value).map_err(|e| e.to_string())?;
    Type::from_cty_json_bytes(bytes.as_bytes())
}

/// Build a [`FunctionSignature`] from the JS description:
/// `{ "params": [ { "name", "type": <cty>, "allowNull"?, "description"? } ],
///    "variadic"?: { … same … }, "return": <cty>, "summary"?, "description"? }`.
fn function_signature_from_json(
    name: String,
    json: &str,
) -> std::result::Result<FunctionSignature, String> {
    let parsed: facet_value::Value =
        facet_json::from_slice(json.as_bytes()).map_err(|e| e.to_string())?;
    let obj = parsed
        .as_object()
        .ok_or("function signature must be an object")?;

    let parse_param = |p: &facet_value::Value| -> std::result::Result<Parameter, String> {
        let po = p.as_object().ok_or("each parameter must be an object")?;
        let pname = po
            .get("name")
            .and_then(|v| v.as_string())
            .map(|s| s.as_str().to_string())
            .unwrap_or_default();
        let ty = cty_type_from(
            po.get("type")
                .ok_or_else(|| format!("parameter `{pname}` is missing a `type`"))?,
        )?;
        Ok(Parameter {
            name: pname,
            ty,
            allow_null: po
                .get("allowNull")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            // Functions over an unknown argument default to an unknown result.
            allow_unknown: false,
            description: po
                .get("description")
                .and_then(|v| v.as_string())
                .map(|s| s.as_str().to_string())
                .unwrap_or_default(),
        })
    };

    let parameters = match obj.get("params").and_then(|v| v.as_array()) {
        Some(ps) => ps
            .iter()
            .map(&parse_param)
            .collect::<std::result::Result<Vec<_>, String>>()?,
        None => Vec::new(),
    };
    let variadic = obj.get("variadic").map(&parse_param).transpose()?;
    let return_type = cty_type_from(
        obj.get("return")
            .ok_or("function signature is missing a `return` type")?,
    )?;
    let string_field = |key: &str| {
        obj.get(key)
            .and_then(|v| v.as_string())
            .map(|s| s.as_str().to_string())
            .unwrap_or_default()
    };
    Ok(FunctionSignature {
        name,
        parameters,
        variadic,
        return_type,
        summary: string_field("summary"),
        description: string_field("description"),
    })
}

fn handler_err(ctx: &str, e: impl std::fmt::Display) -> Diagnostics {
    vec![Diag::error(format!("{ctx} handler failed"), e.to_string())]
}

/// Parse an attribute path — a JSON array of steps, each a string (attribute
/// name) or a number (list/set index) — into a [`Path`].
fn parse_path(value: &facet_value::Value) -> Path {
    let mut path = Path::root();
    if let Some(steps) = value.as_array() {
        for step in steps {
            if let Some(name) = step.as_string() {
                path = path.attribute(name.as_str());
            } else if let Some(index) = step.as_number().and_then(|n| n.to_i64()) {
                path = path.index(index);
            }
        }
    }
    path
}

/// Parse a `modify_plan` handler's JSON result —
/// `{ "replace"?: [[…paths]], "unknown"?: [[…]], "keepPrior"?: [[…]] }` — into
/// [`PlanModifications`].
fn parse_plan_modifications(json: &str) -> std::result::Result<PlanModifications, String> {
    let parsed: facet_value::Value =
        facet_json::from_slice(json.as_bytes()).map_err(|e| e.to_string())?;
    let obj = parsed
        .as_object()
        .ok_or("modify_plan output must be an object")?;
    let paths = |key: &str| -> Vec<Path> {
        obj.get(key)
            .and_then(|v| v.as_array())
            .map(|a| a.iter().map(parse_path).collect())
            .unwrap_or_default()
    };
    Ok(PlanModifications {
        require_replace: paths("replace"),
        unknown: paths("unknown"),
        keep_prior: paths("keepPrior"),
    })
}

/// Parse a validate handler's JSON result — an array of
/// `{ severity, summary, detail?, attribute? }` — into [`Diagnostics`].
fn parse_diagnostics(json: &str) -> Diagnostics {
    let parsed: facet_value::Value = match facet_json::from_slice(json.as_bytes()) {
        Ok(v) => v,
        Err(e) => return handler_err("validate", e),
    };
    let Some(items) = parsed.as_array() else {
        return Vec::new();
    };
    let text = |obj: &facet_value::Value, key: &str| {
        obj.as_object()
            .and_then(|o| o.get(key))
            .and_then(|v| v.as_string())
            .map(|s| s.as_str().to_string())
            .unwrap_or_default()
    };
    items
        .iter()
        .map(|item| {
            let attribute = item
                .as_object()
                .and_then(|o| o.get("attribute"))
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_string().map(|s| s.as_str().to_string()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let (summary, detail) = (text(item, "summary"), text(item, "detail"));
            let diag = if text(item, "severity") == "warning" {
                Diag::warning(summary, detail)
            } else {
                Diag::error(summary, detail)
            };
            diag.at(attribute)
        })
        .collect()
}

/// Invoke an async JS handler with `input` and await its JSON result.
async fn call_handler(
    handler: &Handler,
    input: &Value,
    ctx: &str,
) -> std::result::Result<String, Diagnostics> {
    let json = value_to_json(input).map_err(|e| handler_err(ctx, e))?;
    let promise = handler
        .call_async(Ok(json))
        .await
        .map_err(|e| handler_err(ctx, e))?;
    promise.await.map_err(|e| handler_err(ctx, e))
}

/// [`call_handler`] for hooks that run before every value is known.
async fn call_with_draft(
    handler: &Handler,
    input: &Value,
    op: &str,
) -> std::result::Result<String, Diagnostics> {
    let json = draft_to_json(input).map_err(|e| handler_err(op, e))?;
    call_json(handler, json, op).await
}

/// The calls whose JS handler is still running, by the id it knows them by, with the
/// type of the state it may checkpoint. What a handler records goes straight to the
/// call's [`Ctx`] rather than along with its result, so that it counts even if the
/// result never comes (a timeout).
static CALLS: LazyLock<Mutex<Calls>> = LazyLock::new(Mutex::default);
type Calls = HashMap<u32, (Ctx, Option<Type>)>;

/// Tells JS that the call with this id was cancelled.
static ON_CANCEL: OnceLock<Handler> = OnceLock::new();

/// An entry in [`CALLS`], removed when the call is over.
struct Call(u32);

impl Call {
    fn begin(ctx: Ctx, state_ty: Option<&Type>) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        calls().insert(id, (ctx, state_ty.cloned()));
        Call(id)
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        calls().remove(&self.0);
    }
}

fn calls() -> MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `ctx.checkpoint` of the call `id`. Ignored once the call is over.
#[napi]
pub fn checkpoint(id: u32, state_json: String) {
    if let Some((ctx, Some(ty))) = calls().get_mut(&id) {
        match json_to_value(&state_json, ty) {
            Ok(state) => ctx.checkpoint_value(state),
            Err(e) => ctx.warn("could not record partial state", e),
        }
    }
}

/// `ctx.setPrivate` of the call `id`. Ignored once the call is over.
#[napi]
pub fn set_private(id: u32, private: String) {
    if let Some((ctx, _)) = calls().get_mut(&id) {
        ctx.set_private(private.into_bytes());
    }
}

/// Register the callback that aborts a call's `ctx.signal`.
#[napi]
pub fn on_cancel(
    callback: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
) {
    let _ = ON_CANCEL.set(callback);
}

/// Invoke a JS handler with the ambient handler [`Ctx`] threaded across the
/// boundary. The handler receives
/// `{ "ctx": { "call": <id>, "private": <string|null>, "cancelled": <bool> },
/// "value": <value> }` and returns `{ "value": <result>, "ctx"?: { "warnings"?: [ … ],
/// "progress"?: [ … ] } }`, or the same with `"error"` in place of `"value"` when it
/// threw. `state_ty` types the checkpoint of a resource's create/update. `value_json` is
/// the handler's payload, already serialized; the returned string is the extracted
/// `value`.
async fn call_with_ctx(
    handler: &Handler,
    value_json: String,
    op: &str,
    state_ty: Option<&Type>,
) -> std::result::Result<String, Diagnostics> {
    let ctx = current_ctx();
    let private = ctx.private();
    let private_json = if private.is_empty() {
        "null".to_string()
    } else {
        facet_json::to_string(&String::from_utf8_lossy(private).into_owned())
            .map_err(|e| handler_err(op, e))?
    };
    let cancelled = ctx.is_cancelled();
    let call = Call::begin(ctx.clone(), state_ty);
    let input = format!(
        r#"{{"ctx":{{"call":{},"private":{private_json},"cancelled":{cancelled}}},"value":{value_json}}}"#,
        call.0
    );

    let cancel = ctx.cancellation();
    let mut running = std::pin::pin!(async {
        let promise = handler
            .call_async(Ok(input))
            .await
            .map_err(|e| handler_err(op, e))?;
        promise.await.map_err(|e| handler_err(op, e))
    });
    // Cancellation is a request, as in Rust. The handler can't be stopped from here, and
    // not waiting for it would lose track of whatever it still creates.
    let out = match cancel.run_until_cancelled(&mut running).await {
        Some(res) => res?,
        None => {
            if let Some(on_cancel) = ON_CANCEL.get() {
                let _ = on_cancel.call_async(Ok(call.0.to_string())).await;
            }
            running.await?
        }
    };

    // Drain the handler's ctx side effects into the ambient context, then return
    // its `value`. Clones of `current_ctx()` share the same sink, so these writes
    // are read back by the service.
    let parsed: facet_value::Value =
        facet_json::from_slice(out.as_bytes()).map_err(|e| handler_err(op, e))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| handler_err(op, "handler output must be a `{ value, ctx }` object"))?;
    let mut sink = current_ctx();
    if let Some(ctx_obj) = obj.get("ctx").and_then(|v| v.as_object()) {
        if let Some(ws) = ctx_obj.get("warnings").filter(|v| v.as_array().is_some()) {
            let ws_json = facet_json::to_string(ws).map_err(|e| handler_err(op, e))?;
            for diag in parse_diagnostics(&ws_json) {
                sink.warning(diag);
            }
        }
        // Action `invoke` progress messages stream back as `InvokeAction` events.
        if let Some(ps) = ctx_obj.get("progress").and_then(|v| v.as_array()) {
            for msg in ps.iter().filter_map(|v| v.as_string()) {
                sink.progress(msg.as_str().to_string());
            }
        }
    }
    if let Some(error) = obj.get("error").and_then(|v| v.as_string()) {
        return Err(handler_err(op, error.as_str()));
    }
    let value = obj
        .get("value")
        .ok_or_else(|| handler_err(op, "handler output is missing `value`"))?;
    facet_json::to_string(value).map_err(|e| handler_err(op, e))
}

// --- erased handlers backed by JS ------------------------------------------

/// A resource whose lifecycle is a set of async JS callbacks.
struct JsResource {
    /// The resource's cty object type, used to type handler results.
    ty: Type,
    create: Handler,
    read: Handler,
    update: Handler,
    delete: Handler,
    import: Handler,
    upgrade: Handler,
    validate: Handler,
    modify_plan: Handler,
    move_state: Handler,
}

/// Serialize a [`Value`] for a ctx-threaded handler call, mapping the codec error
/// into diagnostics.
fn value_json(value: &Value, op: &str) -> std::result::Result<String, Diagnostics> {
    value_to_json(value).map_err(|e| handler_err(op, e))
}

#[async_trait]
impl DynResource for JsResource {
    async fn create(&self, planned: Value) -> std::result::Result<Value, Diagnostics> {
        let out = call_with_ctx(
            &self.create,
            value_json(&planned, "create")?,
            "create",
            Some(&self.ty),
        )
        .await?;
        json_to_value(&out, &self.ty).map_err(|e| handler_err("create", e))
    }

    async fn read(&self, current: Value) -> std::result::Result<Option<Value>, Diagnostics> {
        let out = call_with_ctx(&self.read, value_json(&current, "read")?, "read", None).await?;
        // A JSON `null` result means the resource no longer exists.
        if out.trim() == "null" {
            return Ok(None);
        }
        json_to_value(&out, &self.ty)
            .map(Some)
            .map_err(|e| handler_err("read", e))
    }

    async fn update(
        &self,
        planned: Value,
        prior: Value,
    ) -> std::result::Result<Value, Diagnostics> {
        // The update handler sees both states as `{ planned, prior }`.
        let input = Value::Object(
            [
                ("planned".to_string(), planned),
                ("prior".to_string(), prior),
            ]
            .into_iter()
            .collect(),
        );
        let out = call_with_ctx(
            &self.update,
            value_json(&input, "update")?,
            "update",
            Some(&self.ty),
        )
        .await?;
        json_to_value(&out, &self.ty).map_err(|e| handler_err("update", e))
    }

    async fn delete(&self, prior: Value) -> std::result::Result<(), Diagnostics> {
        call_with_ctx(&self.delete, value_json(&prior, "delete")?, "delete", None).await?;
        Ok(())
    }

    async fn import(&self, id: String) -> std::result::Result<Value, Diagnostics> {
        // The import handler's payload is the raw ID string; wrap it as the ctx
        // envelope's `value` (a JSON string).
        let id_json = facet_json::to_string(&id).map_err(|e| handler_err("import", e))?;
        let out = call_with_ctx(&self.import, id_json, "import", None).await?;
        json_to_value(&out, &self.ty).map_err(|e| handler_err("import", e))
    }

    async fn upgrade(
        &self,
        from_version: i64,
        prior: Value,
    ) -> std::result::Result<Value, Diagnostics> {
        // The upgrade handler sees `{ fromVersion, priorState }`; the prior state
        // is the untyped stored state.
        let input = Value::Object(
            [
                ("fromVersion".to_string(), Value::from(from_version)),
                ("priorState".to_string(), prior),
            ]
            .into_iter()
            .collect(),
        );
        let out = call_with_ctx(
            &self.upgrade,
            value_json(&input, "upgrade")?,
            "upgrade",
            None,
        )
        .await?;
        json_to_value(&out, &self.ty).map_err(|e| handler_err("upgrade", e))
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }

    async fn modify_plan(
        &self,
        prior: Value,
        proposed: Value,
    ) -> std::result::Result<PlanModifications, Diagnostics> {
        // The handler sees `{ prior, proposed }` and returns
        // `{ replace?, unknown?, keepPrior? }` paths.
        let input = Value::Object(
            [
                ("prior".to_string(), prior),
                ("proposed".to_string(), proposed),
            ]
            .into_iter()
            .collect(),
        );
        let out = call_with_draft(&self.modify_plan, &input, "modify_plan").await?;
        parse_plan_modifications(&out).map_err(|e| handler_err("modify_plan", e))
    }

    async fn move_state(
        &self,
        source_type_name: String,
        source_state: Value,
    ) -> std::result::Result<Value, Diagnostics> {
        // The handler sees `{ sourceTypeName, sourceState }`; the source state is
        // the *source* resource's raw stored state, decoded untyped (its schema may
        // be foreign), so it is forwarded as-is. The handler maps it onto this
        // resource's model, decoded back under `self.ty`. Threaded through the ctx
        // envelope (the service dispatches via its ctx-installing `run` helper).
        let input = Value::Object(
            [
                (
                    "sourceTypeName".to_string(),
                    Value::String(source_type_name),
                ),
                ("sourceState".to_string(), source_state),
            ]
            .into_iter()
            .collect(),
        );
        let out = call_with_ctx(
            &self.move_state,
            value_json(&input, "move_state")?,
            "move_state",
            None,
        )
        .await?;
        json_to_value(&out, &self.ty).map_err(|e| handler_err("move_state", e))
    }
}

/// A data source whose read is one async JS callback. Singular vs plural is
/// decided entirely by the JS-supplied schema and what the handler returns; the
/// Rust side treats both uniformly.
struct JsDataSource {
    ty: Type,
    read: Handler,
    validate: Handler,
}

#[async_trait]
impl DynDataSource for JsDataSource {
    async fn read(&self, config: Value) -> std::result::Result<Value, Diagnostics> {
        let out = call_with_ctx(
            &self.read,
            value_json(&config, "data source read")?,
            "data source read",
            None,
        )
        .await?;
        json_to_value(&out, &self.ty).map_err(|e| handler_err("data source read", e))
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "data source validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }
}

/// An ephemeral resource whose `Open`/`Renew`/`Close`/`validate` lifecycle is a
/// set of async JS callbacks.
///
/// `Renew`/`Close` receive only the private handle (the protocol gives them
/// nothing else), so `open` returns `{ result, private?, renewAt? }`: the private
/// string and renewal deadline are written to the ambient [`Ctx`] (via
/// `current_ctx`), which the service reads back. The handle reaches `renew`/`close`
/// as the (UTF-8) private string the JS author stashed.
struct JsEphemeral {
    /// The ephemeral resource's cty object type, used to type the `open` result.
    ty: Type,
    open: Handler,
    renew: Handler,
    close: Handler,
    validate: Handler,
}

/// Apply a handler's `{ private?, renewAt? }` JSON to the ambient context: the
/// private handle (an opaque string, stored as UTF-8 bytes) and the renewal
/// deadline (`renewAt`, milliseconds since the Unix epoch).
fn apply_open_outputs(obj: &facet_value::Value) {
    let mut ctx = current_ctx();
    if let Some(p) = obj
        .as_object()
        .and_then(|o| o.get("private"))
        .and_then(|v| v.as_string())
    {
        ctx.set_private(p.as_str().as_bytes().to_vec());
    }
    if let Some(ms) = obj
        .as_object()
        .and_then(|o| o.get("renewAt"))
        .and_then(|v| v.as_number())
        .and_then(|n| n.to_i64())
        .filter(|ms| *ms >= 0)
    {
        ctx.set_renew_at(SystemTime::UNIX_EPOCH + Duration::from_millis(ms as u64));
    }
}

/// Call a JS handler whose input is the raw private handle string (not a
/// marshalled `Value`), awaiting its JSON result.
async fn call_with_handle(
    handler: &Handler,
    ctx: &str,
) -> std::result::Result<String, Diagnostics> {
    let handle = String::from_utf8_lossy(current_ctx().private()).into_owned();
    let promise = handler
        .call_async(Ok(handle))
        .await
        .map_err(|e| handler_err(ctx, e))?;
    promise.await.map_err(|e| handler_err(ctx, e))
}

#[async_trait]
impl DynEphemeral for JsEphemeral {
    async fn open(&self, config: Value) -> std::result::Result<Value, Diagnostics> {
        let out = call_handler(&self.open, &config, "open").await?;
        let parsed: facet_value::Value =
            facet_json::from_slice(out.as_bytes()).map_err(|e| handler_err("open", e))?;
        let result = parsed
            .as_object()
            .and_then(|o| o.get("result"))
            .ok_or_else(|| {
                handler_err("open", "open must return `{ result, private?, renewAt? }`")
            })?;
        // Stash the private handle / renewal deadline on the ambient ctx.
        apply_open_outputs(&parsed);
        // The result is itself a Value (typed by the schema); re-serialize and
        // decode it under the ephemeral type.
        let result_json = facet_json::to_string(result).map_err(|e| handler_err("open", e))?;
        json_to_value(&result_json, &self.ty).map_err(|e| handler_err("open", e))
    }

    async fn renew(&self) -> std::result::Result<(), Diagnostics> {
        let out = call_with_handle(&self.renew, "renew").await?;
        // A `null` (or non-object) result means "no change"; otherwise apply any
        // refreshed private/renewAt.
        if let Ok(parsed) = facet_json::from_slice::<facet_value::Value>(out.as_bytes()) {
            if parsed.as_object().is_some() {
                apply_open_outputs(&parsed);
            }
        }
        Ok(())
    }

    async fn close(&self) -> std::result::Result<(), Diagnostics> {
        call_with_handle(&self.close, "close").await?;
        Ok(())
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "ephemeral validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }
}

/// The provider-configure callback: a single async JS handler that receives the
/// decoded provider config (and sets up JS-side state the handlers read).
struct JsConfigure {
    configure: Handler,
}

#[async_trait]
impl DynConfigure for JsConfigure {
    async fn configure(&self, config: Value) -> std::result::Result<(), Diagnostics> {
        call_with_draft(&self.configure, &config, "configure").await?;
        Ok(())
    }
}

/// A provider-config `validate` callback: one async JS handler returning a
/// diagnostics array. Runs in `ValidateProviderConfig`, before `configure`.
struct JsValidateConfig {
    validate: Handler,
}

#[async_trait]
impl DynValidateConfig for JsValidateConfig {
    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "provider validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }
}

/// A provider-defined function: one async JS handler over positional arguments.
/// The service has already decoded each argument under its parameter's cty type;
/// they arrive as a `Vec<Value>` and are marshalled to JS as a JSON array.
struct JsFunction {
    /// The function's cty return type, used to type the handler's result.
    return_ty: Type,
    call: Handler,
}

#[async_trait]
impl DynFunction for JsFunction {
    async fn call(&self, args: Vec<Value>) -> std::result::Result<Value, FunctionError> {
        let jsons = args
            .iter()
            .map(value_to_json)
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(FunctionError::new)?;
        let input = format!("[{}]", jsons.join(","));
        let promise = self
            .call
            .call_async(Ok(input))
            .await
            .map_err(|e| FunctionError::new(e.to_string()))?;
        let out = promise
            .await
            .map_err(|e| FunctionError::new(e.to_string()))?;
        json_to_value(&out, &self.return_ty).map_err(FunctionError::new)
    }
}

/// A list resource backed by JS handlers. It enumerates existing instances of the
/// managed resource of the same type name; each result carries the resource model
/// (typed by `object_ty`) from which the runtime projects identity and (on
/// request) the full object.
struct JsListResource {
    /// The managed resource's object type, used to type each listed instance.
    object_ty: Type,
    list: Handler,
    validate: Handler,
}

#[async_trait]
impl DynListResource for JsListResource {
    async fn list(&self, config: Value) -> std::result::Result<Vec<DynListItem>, Diagnostics> {
        // The service installs the ctx, so `list` rides the ctx envelope (warnings /
        // cancellation). The handler returns its items as the envelope `value`:
        // `[ { displayName, resource }, … ]`.
        let out = call_with_ctx(&self.list, value_json(&config, "list")?, "list", None).await?;
        let parsed: facet_value::Value =
            facet_json::from_slice(out.as_bytes()).map_err(|e| handler_err("list", e))?;
        let items = parsed
            .as_array()
            .ok_or_else(|| handler_err("list", "list must return an array of items"))?;
        let mut results = Vec::with_capacity(items.len());
        for item in items {
            let io = item
                .as_object()
                .ok_or_else(|| handler_err("list", "each list item must be an object"))?;
            let display_name = io
                .get("displayName")
                .and_then(|v| v.as_string())
                .map(|s| s.as_str().to_string())
                .unwrap_or_default();
            let resource = io
                .get("resource")
                .ok_or_else(|| handler_err("list", "list item is missing `resource`"))?;
            let resource_json =
                facet_json::to_string(resource).map_err(|e| handler_err("list", e))?;
            let object = json_to_value(&resource_json, &self.object_ty)
                .map_err(|e| handler_err("list", e))?;
            results.push(DynListItem {
                display_name,
                object,
            });
        }
        Ok(results)
    }

    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "list validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }
}

/// Call a JS handler whose input and output are plain JSON strings (no cty
/// marshalling) — used for the state-store byte/lock operations.
async fn call_json(
    handler: &Handler,
    input: String,
    op: &str,
) -> std::result::Result<String, Diagnostics> {
    let promise = handler
        .call_async(Ok(input))
        .await
        .map_err(|e| handler_err(op, e))?;
    promise.await.map_err(|e| handler_err(op, e))
}

/// The six byte/lock backend handlers, shared into a [`JsStateBackend`] (via an
/// `Arc`) when the store is configured.
struct JsBackendHandlers {
    read: Handler,
    write: Handler,
    lock: Handler,
    unlock: Handler,
    states: Handler,
    delete: Handler,
}

/// A provider-defined state store (Terraform backend) backed by JS handlers. The
/// `configure` handler sets up the JS-side connection; the byte/lock operations
/// then route to it through the [`JsStateBackend`].
struct JsStateStore {
    configure: Handler,
    validate: Handler,
    backend: Arc<JsBackendHandlers>,
}

#[async_trait]
impl DynStateStore for JsStateStore {
    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "state store validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }

    async fn configure(
        &self,
        config: Value,
    ) -> std::result::Result<Arc<dyn DynStateBackend>, Diagnostics> {
        // Running configure JS-side stashes the connection the op handlers close
        // over; the returned backend simply routes to those handlers.
        call_handler(&self.configure, &config, "state store configure").await?;
        Ok(Arc::new(JsStateBackend {
            h: Arc::clone(&self.backend),
        }))
    }
}

/// The connected backend: each method routes to its JS handler over plain JSON.
/// State bytes cross the boundary as UTF-8 strings (Terraform state is JSON text).
struct JsStateBackend {
    h: Arc<JsBackendHandlers>,
}

/// JSON-encode a string for embedding in a request object (quotes + escaping).
fn json_str(s: &str, op: &str) -> std::result::Result<String, Diagnostics> {
    facet_json::to_string(&s.to_string()).map_err(|e| handler_err(op, e))
}

#[async_trait]
impl DynStateBackend for JsStateBackend {
    async fn read_state(&self, state_id: String) -> std::result::Result<Vec<u8>, Diagnostics> {
        let out = call_json(
            &self.h.read,
            json_str(&state_id, "read_state")?,
            "read_state",
        )
        .await?;
        let parsed: facet_value::Value =
            facet_json::from_slice(out.as_bytes()).map_err(|e| handler_err("read_state", e))?;
        // A JSON string is the state content; null/absent is an empty state.
        Ok(parsed
            .as_string()
            .map(|s| s.as_str().as_bytes().to_vec())
            .unwrap_or_default())
    }

    async fn write_state(
        &self,
        state_id: String,
        data: Vec<u8>,
    ) -> std::result::Result<(), Diagnostics> {
        let content = String::from_utf8_lossy(&data).into_owned();
        let input = format!(
            r#"{{"stateId":{},"data":{}}}"#,
            json_str(&state_id, "write_state")?,
            json_str(&content, "write_state")?
        );
        call_json(&self.h.write, input, "write_state").await?;
        Ok(())
    }

    async fn lock(
        &self,
        state_id: String,
        operation: String,
    ) -> std::result::Result<String, Diagnostics> {
        let input = format!(
            r#"{{"stateId":{},"operation":{}}}"#,
            json_str(&state_id, "lock")?,
            json_str(&operation, "lock")?
        );
        let out = call_json(&self.h.lock, input, "lock").await?;
        let parsed: facet_value::Value =
            facet_json::from_slice(out.as_bytes()).map_err(|e| handler_err("lock", e))?;
        Ok(parsed
            .as_string()
            .map(|s| s.as_str().to_string())
            .unwrap_or_default())
    }

    async fn unlock(
        &self,
        state_id: String,
        lock_id: String,
    ) -> std::result::Result<(), Diagnostics> {
        let input = format!(
            r#"{{"stateId":{},"lockId":{}}}"#,
            json_str(&state_id, "unlock")?,
            json_str(&lock_id, "unlock")?
        );
        call_json(&self.h.unlock, input, "unlock").await?;
        Ok(())
    }

    async fn states(&self) -> std::result::Result<Vec<String>, Diagnostics> {
        let out = call_json(&self.h.states, "null".to_string(), "states").await?;
        let parsed: facet_value::Value =
            facet_json::from_slice(out.as_bytes()).map_err(|e| handler_err("states", e))?;
        Ok(parsed
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_string().map(|s| s.as_str().to_string()))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn delete_state(&self, state_id: String) -> std::result::Result<(), Diagnostics> {
        call_json(
            &self.h.delete,
            json_str(&state_id, "delete_state")?,
            "delete_state",
        )
        .await?;
        Ok(())
    }
}

/// A provider-defined action backed by JS handlers. The service decodes the
/// config under the action's block, so the handlers receive an already-typed
/// value; `invoke` streams progress via the ctx envelope (`ctx.progress`).
struct JsAction {
    validate: Handler,
    plan: Handler,
    invoke: Handler,
}

#[async_trait]
impl DynAction for JsAction {
    async fn validate(&self, config: Value) -> Diagnostics {
        match call_with_draft(&self.validate, &config, "action validate").await {
            Ok(out) => parse_diagnostics(&out),
            Err(diags) => diags,
        }
    }

    async fn plan(&self, config: Value) -> std::result::Result<(), Diagnostics> {
        // The plan handler returns a diagnostics array; any error fails the plan.
        let out = call_with_draft(&self.plan, &config, "action plan").await?;
        let diags = parse_diagnostics(&out);
        if diags.iter().any(|d| d.severity == Severity::Error) {
            Err(diags)
        } else {
            Ok(())
        }
    }

    async fn invoke(&self, config: Value) -> std::result::Result<(), Diagnostics> {
        // Ride the ctx envelope so `ctx.progress(...)` messages drain into the
        // ambient context (the service emits them as InvokeAction events). The
        // returned `value` is unused — an action has no result.
        call_with_ctx(
            &self.invoke,
            value_json(&config, "action invoke")?,
            "action invoke",
            None,
        )
        .await?;
        Ok(())
    }
}

// --- the JS-facing provider -------------------------------------------------

/// A registered resource, ready to hand to the builder at serve time.
struct ResourceReg {
    name: String,
    version: i64,
    block: Block,
    /// The resource's identity schema (from `identity`-flagged attributes), or
    /// `None` when the resource declares no identity.
    identity: Option<IdentitySchema>,
    handler: Arc<dyn DynResource>,
}

/// A registered data source.
struct DataSourceReg {
    name: String,
    block: Block,
    handler: Arc<dyn DynDataSource>,
}

/// A registered ephemeral resource.
struct EphemeralReg {
    name: String,
    block: Block,
    handler: Arc<dyn DynEphemeral>,
}

/// A registered provider-defined function.
struct FunctionReg {
    signature: FunctionSignature,
    handler: Arc<dyn DynFunction>,
}

/// A registered list resource: the query `config` block, plus the identity and
/// object type harvested from the managed resource's schema.
struct ListResourceReg {
    name: String,
    config: Block,
    identity: IdentitySchema,
    object_type: Type,
    handler: Arc<dyn DynListResource>,
}

/// A registered state store: its config `block` and erased handler.
struct StateStoreReg {
    name: String,
    block: Block,
    handler: Arc<dyn DynStateStore>,
}

/// A registered action: its config `block` and erased handler.
struct ActionReg {
    name: String,
    block: Block,
    handler: Arc<dyn DynAction>,
}

/// The provider-level config block, its configure handler, and an optional
/// validate handler (run before configure).
struct ProviderConfigReg {
    block: Block,
    handler: Arc<dyn DynConfigure>,
    validate: Arc<dyn DynValidateConfig>,
}

/// The provider definition assembled from JS, then served over tfplugin6.
#[napi]
pub struct Provider {
    resources: Vec<ResourceReg>,
    data_sources: Vec<DataSourceReg>,
    ephemerals: Vec<EphemeralReg>,
    functions: Vec<FunctionReg>,
    list_resources: Vec<ListResourceReg>,
    state_stores: Vec<StateStoreReg>,
    actions: Vec<ActionReg>,
    config: Option<ProviderConfigReg>,
}

fn napi_err(e: impl std::fmt::Display) -> Error {
    Error::from_reason(e.to_string())
}

#[napi]
impl Provider {
    /// Create an empty provider. (Constructed from JS as `new Provider()`; a
    /// Rust `Default` impl would be meaningless here.)
    #[napi(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Provider {
            resources: Vec::new(),
            data_sources: Vec::new(),
            ephemerals: Vec::new(),
            functions: Vec::new(),
            list_resources: Vec::new(),
            state_stores: Vec::new(),
            actions: Vec::new(),
            config: None,
        }
    }

    /// Declare the provider's configuration block, the async `configure` handler
    /// (run on `ConfigureProvider`), and a `validate` handler (run before it, in
    /// `ValidateProviderConfig`). The configure handler typically stores state the
    /// resource/data-source handlers close over; validate returns a diagnostics
    /// array for a bad provider block.
    #[napi]
    pub fn config(
        &mut self,
        schema_json: String,
        configure: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let block = block_from_schema_json(&schema_json).map_err(napi_err)?;
        self.config = Some(ProviderConfigReg {
            block,
            handler: Arc::new(JsConfigure { configure }),
            validate: Arc::new(JsValidateConfig { validate }),
        });
        Ok(())
    }

    /// Register a provider-defined function: its `name`, a signature description
    /// (`signature_json`: ordered `params`, an optional `variadic` parameter, and
    /// the `return` type, all cty-typed), and a single async `call` handler that
    /// receives the positional arguments as a JSON array and returns the result.
    #[napi]
    pub fn function(
        &mut self,
        name: String,
        signature_json: String,
        call: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let signature = function_signature_from_json(name, &signature_json).map_err(napi_err)?;
        let return_ty = signature.return_type.clone();
        self.functions.push(FunctionReg {
            signature,
            handler: Arc::new(JsFunction { return_ty, call }),
        });
        Ok(())
    }

    /// Register a managed resource: its `type_name`, a schema description
    /// (`schema_json`), and the four async lifecycle handlers.
    #[napi]
    #[allow(clippy::too_many_arguments)]
    pub fn resource(
        &mut self,
        type_name: String,
        version: i32,
        schema_json: String,
        create: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        read: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        update: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        delete: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        import: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        upgrade: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        modify_plan: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        move_state: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let block = block_from_schema_json(&schema_json).map_err(napi_err)?;
        let identity = identity_from_schema_json(&schema_json).map_err(napi_err)?;
        let ty = block.cty_type();
        self.resources.push(ResourceReg {
            name: type_name,
            version: version as i64,
            block,
            identity,
            handler: Arc::new(JsResource {
                ty,
                create,
                read,
                update,
                delete,
                import,
                upgrade,
                validate,
                modify_plan,
                move_state,
            }),
        });
        Ok(())
    }

    /// Register a data source: its `type_name`, a schema description, and a
    /// single async `read` handler. The schema and handler together decide the
    /// shape (a singular object, or a plural `results` list).
    #[napi]
    pub fn data_source(
        &mut self,
        type_name: String,
        schema_json: String,
        read: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let block = block_from_schema_json(&schema_json).map_err(napi_err)?;
        let ty = block.cty_type();
        self.data_sources.push(DataSourceReg {
            name: type_name,
            block,
            handler: Arc::new(JsDataSource { ty, read, validate }),
        });
        Ok(())
    }

    /// Register an ephemeral resource: its `type_name`, a schema description, and
    /// the async lifecycle handlers. `open` receives the marshalled config and
    /// returns `{ result, private?, renewAt? }` JSON; `renew`/`close` receive the
    /// raw private handle string; `validate` receives the config and returns a
    /// diagnostics array.
    #[napi]
    pub fn ephemeral(
        &mut self,
        type_name: String,
        schema_json: String,
        open: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        renew: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        close: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let block = block_from_schema_json(&schema_json).map_err(napi_err)?;
        let ty = block.cty_type();
        self.ephemerals.push(EphemeralReg {
            name: type_name,
            block,
            handler: Arc::new(JsEphemeral {
                ty,
                open,
                renew,
                close,
                validate,
            }),
        });
        Ok(())
    }

    /// Register a list resource under `type_name`: a queryable enumeration of
    /// existing instances of the managed resource of the same name. `config_json`
    /// describes the `list {}` query block; `object_json` is the managed resource's
    /// own schema, from which the object type and the identity schema (its
    /// `identity`-flagged attributes) are harvested. The `list` handler returns the
    /// matching instances; `validate` checks the query config.
    #[napi]
    pub fn list_resource(
        &mut self,
        type_name: String,
        config_json: String,
        object_json: String,
        list: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let config = block_from_schema_json(&config_json).map_err(napi_err)?;
        let object_block = block_from_schema_json(&object_json).map_err(napi_err)?;
        let object_type = object_block.cty_type();
        let identity = identity_from_schema_json(&object_json)
            .map_err(napi_err)?
            .ok_or_else(|| {
                napi_err(format!(
                    "list resource \"{type_name}\" needs an identity: mark at least one model \
                     attribute `identity` (the listed instances are projected to identities)"
                ))
            })?;
        self.list_resources.push(ListResourceReg {
            name: type_name,
            config,
            identity,
            object_type: object_type.clone(),
            handler: Arc::new(JsListResource {
                object_ty: object_type,
                list,
                validate,
            }),
        });
        Ok(())
    }

    /// Register a state store (Terraform backend) under `type_name`: `schema_json`
    /// is its config block; `configure` connects the backend; `validate` checks the
    /// config; and the six byte/lock handlers (`read`/`write`/`lock`/`unlock`/
    /// `states`/`delete`) perform the per-`state_id` operations.
    #[napi]
    #[allow(clippy::too_many_arguments)]
    pub fn state_store(
        &mut self,
        type_name: String,
        schema_json: String,
        configure: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        read: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        write: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        lock: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        unlock: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        states: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        delete: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let block = block_from_schema_json(&schema_json).map_err(napi_err)?;
        self.state_stores.push(StateStoreReg {
            name: type_name,
            block,
            handler: Arc::new(JsStateStore {
                configure,
                validate,
                backend: Arc::new(JsBackendHandlers {
                    read,
                    write,
                    lock,
                    unlock,
                    states,
                    delete,
                }),
            }),
        });
        Ok(())
    }

    /// Register a provider-defined action under `type_name`: `schema_json`
    /// describes its config block; `validate` checks the config; `plan` is a dry
    /// run (returns a diagnostics array — any error fails the plan); and `invoke`
    /// performs the side effect, streaming progress via the ctx envelope's
    /// `progress` array.
    #[napi]
    pub fn action(
        &mut self,
        type_name: String,
        schema_json: String,
        validate: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        plan: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
        invoke: ThreadsafeFunction<String, Promise<String>, String, Status, true, true>,
    ) -> Result<()> {
        let block = block_from_schema_json(&schema_json).map_err(napi_err)?;
        self.actions.push(ActionReg {
            name: type_name,
            block,
            handler: Arc::new(JsAction {
                validate,
                plan,
                invoke,
            }),
        });
        Ok(())
    }

    /// Serve the provider over the Terraform plugin protocol. Performs the
    /// go-plugin handshake on stdout and runs until SIGTERM, so the returned
    /// promise stays pending for the provider's lifetime.
    #[napi]
    pub async fn serve(&self) -> Result<()> {
        let mut builder = RtProvider::builder();
        if let Some(cfg) = &self.config {
            builder = builder
                .dyn_provider_config(cfg.block.clone())
                .dyn_configure(Arc::clone(&cfg.handler))
                .dyn_validate_config(Arc::clone(&cfg.validate));
        }
        for r in &self.resources {
            builder = builder.dyn_resource_with_identity(
                r.name.clone(),
                r.version,
                r.block.clone(),
                r.identity.clone(),
                Arc::clone(&r.handler),
            );
        }
        for d in &self.data_sources {
            builder =
                builder.dyn_data_source(d.name.clone(), d.block.clone(), Arc::clone(&d.handler));
        }
        for e in &self.ephemerals {
            builder =
                builder.dyn_ephemeral(e.name.clone(), e.block.clone(), Arc::clone(&e.handler));
        }
        for f in &self.functions {
            builder = builder.dyn_function(f.signature.clone(), Arc::clone(&f.handler));
        }
        for l in &self.list_resources {
            builder = builder.dyn_list_resource(
                l.name.clone(),
                l.config.clone(),
                l.identity.clone(),
                l.object_type.clone(),
                Arc::clone(&l.handler),
            );
        }
        for s in &self.state_stores {
            builder =
                builder.dyn_state_store(s.name.clone(), s.block.clone(), Arc::clone(&s.handler));
        }
        for a in &self.actions {
            builder = builder.dyn_action(a.name.clone(), a.block.clone(), Arc::clone(&a.handler));
        }
        let provider = builder.build().map_err(napi_err)?;
        serve_provider(provider).await.map_err(napi_err)
    }
}
