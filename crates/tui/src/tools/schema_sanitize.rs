//! Schema sanitizer for tool `input_schema` before sending to provider APIs.
//!
//! DeepSeek's `/beta/chat/completions` strict tool mode is harsh. MCP tool
//! schemas frequently arrive with Pydantic-style `anyOf:[{type:"string"},
//! {type:"null"}]` unions, bare `{type:"object"}` with no `properties`, or
//! `required` entries that don't appear in `properties`. These dirty schemas
//! cause silent 400s that users can't diagnose.
//!
//! The default sanitizer runs in-place on every schema returned by
//! `ToolRegistry::tools_for_api()` before the registry hands them off.
//! Provider-specific helpers below add stricter DeepSeek and OpenAI Responses
//! compatibility passes where their request shapes need it, and a narrower
//! Anthropic Messages pass that strips only the root composition keywords
//! that validator is recorded rejecting.
//!
//! # Moonshot / Kimi tool-schema policy (ruling of 2026-11-05)
//!
//! The wire shape sent to Moonshot function-calling endpoints is governed
//! strictly by the published MFJS specification
//! (<https://github.com/MoonshotAI/walle/blob/main/docs/mfjs-spec.zh.md>,
//! fetched 2026-11-05; the English original lives at `docs/mfjs-spec.md` in
//! the same repository). Three rules follow from that ruling:
//!
//! 1. The wire carries only the specification's supported keyword set. Its
//!    closing clause is the authority for everything else: "若官方规范中的
//!    某些概念、关键字或特性在本文档中未被提及，则表示当前 MFJS 尚未提供官方
//!    支持……我们不保证它们能在最终的结构化输出中产生稳定、符合预期的结果".
//! 2. Live probes are observations only and can never widen the wire. A
//!    2026-11-04 probe of `https://api.kimi.com/coding/v1` observed the
//!    endpoint accepting `pattern`, `format`, `$schema`, `prefixItems`,
//!    exclusive bounds, nested `allOf`, and a root `anyOf` union with 200 —
//!    none of that ships, because the specification does not list it. A
//!    probe may motivate tightening (it did: the route-tier whitelists this
//!    module carried for one day were removed on exactly that evidence's
//!    insufficiency), never loosening.
//! 3. When the documents and the server source disagree, the documents
//!    govern. Source-comparison note: the walle implementation
//!    (`model.go`, `SupportedKeywords`) additionally accepts `title`, `$id`,
//!    `minLength`, `maxLength`, `minimum`, `maximum`, `minItems`,
//!    `maxItems`, and `ValidateLevelDefault == "ultra"` validates with that
//!    wider set — the published specification does not list any of them, so
//!    this module takes the narrower face. Pure annotations are stripped;
//!    bounds are real constraints and fail closed instead of being removed
//!    into a wider accepted instance set.
//!
//! One pipeline serves every Moonshot route (platform `api.moonshot.cn`/`ai`
//! and coding `api.kimi.com` / `api.kimi.ai`): all of those routes'
//! documentation points at the same specification, so a per-route whitelist
//! tier would be precision without a mandate.

use std::collections::HashSet;

use serde_json::{Map, Value};

use crate::models::Tool;

/// Sanitize a JSON Schema in-place for DeepSeek strict-tool compatibility.
///
/// Applies a sequence of normalisations chosen to be semantics-preserving:
/// - Collapse `{"anyOf":[X, {"type":"null"}]}` → `X ∪ {"nullable": true}`
/// - Inject `"properties": {}` on bare-object schemas
/// - Prune dangling `required` entries
/// - Collapse single-element `oneOf` / `allOf`
/// - Walk recursively through all subschemas
pub fn sanitize(schema: &mut Value) {
    if !schema_within_structural_depth_limit(schema) {
        return;
    }
    sanitize_in_instance(schema, &[]);
}

/// Provider-neutral recursion protection for the shared registry. This guard
/// deliberately has no MFJS byte budget: other providers may accept documents
/// larger than 120000 bytes. The iterative walk cannot overflow the call stack.
///
/// Instance-data positions (`default`/`enum`/`const`/`examples`) do not count
/// toward the depth: no consumer of this guard walks those values as schemas
/// (every walk dispatches them the way [`sanitize_in_instance`] does), so a
/// large literal payload would otherwise disable normalization for a schema
/// whose structure is shallow — the payload is byte-bounded by the parse
/// limit and by the per-lane budgets instead.
///
/// The skip is POSITION-aware, not name-global (round-16 review): a schema
/// under a property literally named `enum` is a schema the instance walks
/// still visit, so it must count. The four keywords therefore skip only at
/// schema-keyword positions; values of the schema name maps
/// ([`is_schema_name_map_keyword`]) always count.
pub(crate) fn schema_within_structural_depth_limit(schema: &Value) -> bool {
    // The bool records whether this node's keys are NAME-map keys (property
    // / definition names) rather than schema keywords.
    let mut pending = vec![(schema, 0usize, false)];
    while let Some((value, depth, in_name_map)) = pending.pop() {
        if depth > MFJS_MAX_STRUCTURAL_DEPTH {
            return false;
        }
        match value {
            Value::Object(map) => {
                if in_name_map {
                    // Name maps' keys are property names — never instance
                    // data — so every value is a schema position.
                    pending.extend(map.values().map(|child| (child, depth + 1, false)));
                } else {
                    pending.extend(map.iter().filter_map(|(key, child)| {
                        if is_schema_name_map_keyword(key) {
                            Some((child, depth + 1, true))
                        } else if is_instance_data_keyword(key) {
                            None
                        } else {
                            Some((child, depth + 1, false))
                        }
                    }));
                }
            }
            Value::Array(items) => {
                pending.extend(items.iter().map(|child| (child, depth + 1, false)));
            }
            _ => {}
        }
    }
    true
}

/// Keys whose values are literal JSON the tool can receive, never schema:
/// every shared walk dispatches these positions as data (see
/// [`sanitize_in_instance`]). Only meaningful at schema-keyword positions —
/// see [`schema_within_structural_depth_limit`].
fn is_instance_data_keyword(key: &str) -> bool {
    matches!(key, "default" | "enum" | "const" | "examples")
}

/// Keys whose values are name→schema maps: their KEYS are property or
/// definition names, so a map entry named `default` or `enum` is still a
/// schema. Mirrors the dispatch [`contains_dependent_keywords`] and
/// [`sanitize_in_instance`] already use — `dependentSchemas` included, or
/// the depth guard would measure an entry keyed `default` under it as
/// instance data and skip the whole subtree while every walk descends it
/// as schemas (round-17 review).
fn is_schema_name_map_keyword(key: &str) -> bool {
    matches!(
        key,
        "properties"
            | "$def"
            | "$defs"
            | "definitions"
            | "patternProperties"
            | "dependencies"
            | "dependentSchemas"
    )
}

/// Moonshot's raw-input admission check, applied before cloning or recursive
/// normalization. Serialization happens only after depth safety is established.
pub(crate) fn schema_within_mfjs_local_budgets(schema: &Value) -> bool {
    schema_within_structural_depth_limit(schema)
        && serde_json::to_vec(schema).is_ok_and(|encoded| encoded.len() <= MFJS_MAX_SCHEMA_BYTES)
}

struct RelaxedResourceTask<'a> {
    value: &'a Value,
    property_depth: usize,
    structural_depth: usize,
}

fn push_relaxed_resource_tasks<'a>(
    pending: &mut Vec<RelaxedResourceTask<'a>>,
    value: &'a Value,
    property_depth: usize,
    structural_depth: usize,
) {
    if let Value::Array(items) = value {
        pending.extend(items.iter().map(|item| RelaxedResourceTask {
            value: item,
            property_depth,
            structural_depth: structural_depth + 1,
        }));
    } else {
        pending.push(RelaxedResourceTask {
            value,
            property_depth,
            structural_depth: structural_depth + 1,
        });
    }
}

/// Validate only the local resource budgets for the explicit strict:false
/// Moonshot path. This performs no MFJS keyword/type validation and never
/// mutates the schema. References stay unexpanded and literal instance data is
/// never interpreted as a subschema; unsupported composition is still walked
/// so its resource use cannot hide from the budgets.
pub(crate) fn validate_kimi_relaxed_resource_budgets(
    schema: &Value,
) -> Result<(), KimiParameterSchemaError> {
    if !schema_within_mfjs_local_budgets(schema) {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }

    let mut pending = vec![RelaxedResourceTask {
        value: schema,
        property_depth: 0,
        structural_depth: 0,
    }];
    let mut work = 0usize;
    let mut total_properties = 0usize;
    let mut total_enum_values = 0usize;
    while let Some(RelaxedResourceTask {
        value,
        property_depth,
        structural_depth,
    }) = pending.pop()
    {
        work = work
            .checked_add(1)
            .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
        if work > MFJS_MAX_EXPANDED_STATES
            || property_depth > MFJS_MAX_OBJECT_DEPTH
            || structural_depth > MFJS_MAX_STRUCTURAL_DEPTH
        {
            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
        }
        let Value::Object(obj) = value else {
            continue;
        };
        if obj
            .get("anyOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| branches.len() > MFJS_MAX_ANY_OF_ITEMS)
        {
            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
        }

        for (key, child) in obj {
            match key.as_str() {
                "properties" => {
                    if let Some(properties) = child.as_object() {
                        total_properties = total_properties
                            .checked_add(properties.len())
                            .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
                        if total_properties > MFJS_MAX_TOTAL_PROPERTIES {
                            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
                        }
                        for property in properties.values() {
                            pending.push(RelaxedResourceTask {
                                value: property,
                                property_depth: property_depth + 1,
                                structural_depth: structural_depth + 1,
                            });
                        }
                    } else {
                        push_relaxed_resource_tasks(
                            &mut pending,
                            child,
                            property_depth,
                            structural_depth,
                        );
                    }
                }
                "$defs" | "definitions" => {
                    if let Some(definitions) = child.as_object() {
                        for definition in definitions.values() {
                            pending.push(RelaxedResourceTask {
                                value: definition,
                                property_depth: 0,
                                structural_depth: structural_depth + 1,
                            });
                        }
                    } else {
                        push_relaxed_resource_tasks(
                            &mut pending,
                            child,
                            property_depth,
                            structural_depth,
                        );
                    }
                }
                // Name → schema maps: `dependencies` joins its draft-2020-12
                // twin so object-form entries' schemas count toward the
                // relaxed resource budgets instead of escaping the walk
                // (array-form entries are property-NAME lists, not schemas).
                "patternProperties" | "dependentSchemas" | "dependencies" => {
                    if let Some(schemas) = child.as_object() {
                        for subschema in schemas.values() {
                            pending.push(RelaxedResourceTask {
                                value: subschema,
                                property_depth,
                                structural_depth: structural_depth + 1,
                            });
                        }
                    } else {
                        push_relaxed_resource_tasks(
                            &mut pending,
                            child,
                            property_depth,
                            structural_depth,
                        );
                    }
                }
                "default" | "const" | "examples" => {}
                "enum" => {
                    if let Some(values) = child.as_array() {
                        total_enum_values = total_enum_values
                            .checked_add(values.len())
                            .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
                        if total_enum_values > MFJS_MAX_TOTAL_ENUM_VALUES {
                            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
                        }
                        // The per-string length budget arms at any entry
                        // count: gating it on a minimum enum size would let a
                        // small enum carry one oversized string the wire
                        // rejects (round-4 review).
                        let mut encoded_length = 0usize;
                        for value in values {
                            let literal_length = value
                                .as_str()
                                .map(str::len)
                                .unwrap_or_else(|| value.to_string().len());
                            encoded_length = encoded_length
                                .checked_add(literal_length)
                                .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
                        }
                        if encoded_length > MFJS_MAX_ENUM_STRING_LENGTH {
                            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
                        }
                    }
                }
                "$ref" | "required" => {}
                _ => push_relaxed_resource_tasks(
                    &mut pending,
                    child,
                    property_depth,
                    structural_depth,
                ),
            }
        }
    }
    Ok(())
}

/// Sanitize a schema for one JSON instance scope.
///
/// `enclosing_properties` carries the property names declared by the
/// enclosing object schema for the *same* instance: a `required` array
/// inside a composition branch refers to that instance, so a required-only
/// branch such as `oneOf: [{required: ["patch"]}, ...]` (the builtin
/// `apply_patch` shape) keeps its entries — they resolve against the root
/// `properties` — instead of being pruned into `{}`, which under `oneOf`
/// semantics would reject every instance (all-empty branches match
/// everything, so exactly-one-match is unsatisfiable). Every other keyword
/// (`properties.*`, `items`, `additionalProperties`, ...) validates a
/// different instance, so the context resets there and only genuinely
/// dangling names are pruned.
fn sanitize_in_instance(schema: &mut Value, enclosing_properties: &[String]) {
    // Whether THIS schema declared a properties map before the injection
    // pass: capture AFTER the nullable-union collapse (a merged arm's map —
    // even an explicitly empty one — is the schema's own declaration,
    // review thread on 5897819279) but BEFORE
    // `inject_properties_on_bare_objects`, whose synthetic map is not a
    // declaration (review threads on 5896057559 and 5897491074: treating
    // it as one discarded the inherited context for composition
    // intermediates).
    collapse_nullable_unions(schema);
    let declared_properties = schema
        .as_object()
        .is_some_and(|obj| obj.contains_key("properties"));
    inject_properties_on_bare_objects(schema);
    prune_dangling_required(schema, enclosing_properties, declared_properties);
    collapse_single_element_unions(schema);
    // Recurse into all sub-schemas
    if let Some(obj) = schema.as_object_mut() {
        // The context this scope hands its same-instance applicators: a
        // DECLARED `properties` map replaces the inherited names, while an
        // object with no declaration of its own introduces no property
        // scope and passes the inherited names through — a nested
        // composition inside an untyped or bare-typed `{oneOf: [...]}`
        // branch still resolves against the ancestor that declared the
        // properties (review threads on 5896057559 and 5897491074: the
        // injected compatibility map must not read as a declaration, or
        // the inner required-only branches prune into `{}` and no valid
        // argument survives).
        let local_properties: Vec<String> = match obj.get("properties") {
            Some(props) if declared_properties => props
                .as_object()
                .map(|props| props.keys().cloned().collect())
                .unwrap_or_default(),
            Some(props) if props.as_object().is_some_and(|m| !m.is_empty()) => {
                // A collapse merged a union arm's real property map into
                // this scope: that map is the schema's own declaration.
                props
                    .as_object()
                    .map(|props| props.keys().cloned().collect())
                    .unwrap_or_default()
            }
            _ => enclosing_properties.to_vec(),
        };
        for (key, v) in obj.iter_mut() {
            if matches!(
                key.as_str(),
                "oneOf" | "anyOf" | "allOf" | "not" | "if" | "then" | "else"
            ) {
                sanitize_in_instance(v, &local_properties);
            } else if key == "dependentSchemas" {
                // Draft 2020-12: each dependentSchemas value applies to the
                // SAME instance as the object schema holding it, so a
                // dependency naming only fields declared at this scope
                // (`{required: ["confirm"]}` against the enclosing
                // properties) must resolve here instead of pruning into an
                // all-accepting `{}` — the compatible-Messages lane would
                // otherwise forward a contract that admits a `mode`-only
                // argument with no `confirm` at all (review 5910284697).
                // The name keys route instances; they are not schema
                // scopes, so the reset applies inside the map's values only.
                if let Some(dep_map) = v.as_object_mut() {
                    for (_name, dep) in dep_map.iter_mut() {
                        sanitize_in_instance(dep, &local_properties);
                    }
                }
            } else if key == "dependencies" {
                // Draft-07 twin of `dependentSchemas`, still emitted by
                // legacy MCP servers: object-form values apply to the SAME
                // instance as the object schema holding them, so they must
                // keep this scope's property context or a required-only
                // dependency prunes into an all-accepting `{}` and the
                // constraint is silently dropped. Array-form values are
                // property-NAME lists (instance data), never schemas.
                if let Some(dep_map) = v.as_object_mut() {
                    for (_name, dep) in dep_map.iter_mut() {
                        sanitize_in_instance(dep, &local_properties);
                    }
                }
            } else if matches!(key.as_str(), "default" | "enum" | "const" | "examples") {
                // Instance data, not schema: each enum entry and every const,
                // default, or examples value is a literal JSON value the tool
                // can receive, so a schema-shaped entry (`enum: [{"required":
                // ["x"]}]` for a property named `required`) must reach the
                // wire byte-for-byte. The generic recursion used to normalize
                // those literal objects — pruning their `required` into an
                // all-accepting `{}` — excluding an argument the original
                // contract admitted and advertising a different one (review
                // 5911391551). `examples` is the same annotation category
                // (`strip_annotation_keywords` already classifies it as one)
                // and was still walked as schemas here: an example carrying a
                // literal `required` key had that key deleted from the
                // example payload (round-13 review).
            } else if matches!(
                key.as_str(),
                "properties" | "patternProperties" | "$defs" | "definitions"
            ) {
                // A name→schema map: the keys route names and are never
                // keywords. The generic walk dispatched a property
                // literally named `dependentSchemas` as the keyword, treated
                // its schema as a dependency map, walked the enum literal
                // inside as schemas, and pruned the literal object's
                // `required` into an all-accepting `{}` — reversing what
                // the contract accepts (review 5986025535). Walk each VALUE
                // as a schema node in its own right; the empty context
                // matches the previous treatment of property subtrees.
                if let Some(name_map) = v.as_object_mut() {
                    for (_name, prop_schema) in name_map.iter_mut() {
                        sanitize_in_instance(prop_schema, &[]);
                    }
                } else {
                    sanitize_in_instance(v, &[]);
                }
            } else {
                sanitize_in_instance(v, &[]);
            }
        }
    } else if let Some(arr) = schema.as_array_mut() {
        // Composition branch lists arrive as the array value of a
        // composition keyword, whose context the parent already chose —
        // thread it so each branch prunes against the enclosing
        // properties. Non-composition arrays enter with an empty context
        // and keep it.
        for v in arr.iter_mut() {
            sanitize_in_instance(v, enclosing_properties);
        }
    }
}

/// Model-visible tools whose runtime contract, continuation protocol,
/// action-required parameters, or state machine consumes schema-optional
/// parameters that strict optional-removal would strip. Matched by tool name
/// (never by parameter leaf names such as `limit`/`offset`), so a parameter
/// named `limit` on an unrelated tool is never mistaken for one of these
/// tools. Author `strict: Some(false)` tools are already exempted above the
/// wall check in [`prepare_tools_for_strict_mode`]; request-level
/// all-or-nothing commit lives in `active_tools_for_request`, so a wall hit
/// never ships beside `strict: true` tools on `/beta`.
const STRICT_UNUSABLE_TOOLS: &[&str] = &[
    "Git",
    "Run",
    "bash",
    "notify",
    "read",
    "read_media",
    "start_registry_mcp_server",
    "todo_write",
    "update_goal",
];

/// True when at least one tool is guaranteed to make strict preparation fail
/// (`strict: Some(false)` or wall membership), letting callers skip the
/// clone-and-build pass without changing fallback results.
pub(crate) fn has_strict_opt_out_or_wall(tools: &[Tool]) -> bool {
    tools.iter().any(|tool| {
        tool.strict == Some(false) || STRICT_UNUSABLE_TOOLS.contains(&tool.name.as_str())
    })
}

/// The five `format` values DeepSeek's strict document enumerates for strings.
const STRICT_STRING_FORMATS: &[&str] = &["email", "hostname", "ipv4", "ipv6", "uuid"];

/// Whole-value container depth bound (checked iteratively before building).
/// Schema positions are separately bounded by `MFJS_MAX_STRUCTURAL_DEPTH` (64);
/// this bound covers literal `default`/`examples` payloads on the input
/// document so deep programmatic values cannot overflow the call stack on
/// validation, clone, or drop.
const STRICT_MAX_VALUE_DEPTH: usize = 256;

/// Per-property-name and total list bounds for model-facing removal notes.
const STRICT_NOTE_MAX_NAMES: usize = 20;
const STRICT_NOTE_MAX_NAME_CHARS: usize = 120;

/// Apply per-tool DeepSeek strict shaping and report whether all tools are strict.
///
/// For tools without an author-declared `strict: Some(false)` opt-out and not
/// in [`STRICT_UNUSABLE_TOOLS`], builds a strict-subset schema directly from
/// the `input_schema` passed to the builder (never running generic [`sanitize`]
/// or manufacturing `nullable`; native `ToolRegistry` catalogs may already
/// have undergone registry sanitization upstream) and marks it
/// `strict: Some(true)`. Optional properties are removed with a removal note
/// appended to the tool description; every shipped object lists all remaining
/// properties as `required` and sets `additionalProperties: false`.
///
/// Refusals are atomic per tool: an unrepresentable or over-depth schema is
/// left byte-for-byte unchanged with its original description and
/// `strict: None`. An author `strict: Some(false)` opt-out is also left
/// untouched. The return value is `all_strict` (`true` iff every tool in the
/// slice ended with `strict: Some(true)`). `active_tools_for_request` owns
/// request-wide all-or-nothing commit: it ships the shaped set only when
/// `all_strict` is true, so DeepSeek `/beta` never receives a mixed
/// `strict: true` + non-strict tool array.
pub fn prepare_tools_for_strict_mode(tools: &mut [Tool]) -> bool {
    let mut all_strict = true;
    for tool in tools {
        if tool.strict == Some(false) {
            all_strict = false;
            continue;
        }
        if STRICT_UNUSABLE_TOOLS.contains(&tool.name.as_str()) {
            tool.strict = None;
            all_strict = false;
            continue;
        }
        match build_strict_tool_schema(&tool.input_schema) {
            Some((shaped, note)) => {
                tool.input_schema = shaped;
                if let Some(note) = note {
                    if tool.description.is_empty() {
                        tool.description = note;
                    } else {
                        tool.description.push_str("\n\n");
                        tool.description.push_str(&note);
                    }
                }
                tool.strict = Some(true);
            }
            None => {
                tool.strict = None;
                all_strict = false;
            }
        }
    }
    all_strict
}

/// Project a standalone schema into the DeepSeek strict subset in place.
///
/// Leaves `schema` unchanged when the document cannot be represented in the
/// documented strict subset. Standalone projection only: applies no tool-name
/// wall, honors no `strict` opt-out flag, and appends no removal note to a tool
/// description (removal labels are computed and discarded).
/// `active_tools_for_request` owns request-wide all-or-nothing strict gating;
/// tool callers that need per-tool `strict` flags, the tool-name wall, or
/// removal notes should use [`prepare_tools_for_strict_mode`].
#[cfg(test)]
pub fn sanitize_for_strict(schema: &mut Value) {
    if let Some((built, _)) = build_strict_tool_schema(schema) {
        *schema = built;
    }
}

#[cfg(test)]
fn strict_schema_supported(schema: &Value) -> bool {
    build_strict_tool_schema(schema).is_some()
}

fn strict_value_depth_within(value: &Value, max_depth: usize) -> bool {
    let mut stack = vec![(value, 1usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth > max_depth {
            return false;
        }
        match node {
            Value::Array(items) => {
                for item in items {
                    stack.push((item, depth + 1));
                }
            }
            Value::Object(map) => {
                for child in map.values() {
                    stack.push((child, depth + 1));
                }
            }
            _ => {}
        }
    }
    true
}

struct StrictSchemaBuilder<'a> {
    definitions: Option<&'a Map<String, Value>>,
    definition_names: HashSet<String>,
    pending_defs: std::collections::VecDeque<String>,
    queued_defs: HashSet<String>,
    removed: Vec<String>,
    path: Vec<String>,
}

/// Build the strict-subset schema and optional removal note from `schema` alone.
///
/// Builds directly from the `input_schema` value passed in, never calling
/// generic [`sanitize`] or manufacturing `nullable` (native `ToolRegistry`
/// catalogs may already have undergone registry sanitization upstream).
/// Returns `None` without mutating `schema` on any unsupported keyword, type,
/// literal default, reference, or depth violation.
fn build_strict_tool_schema(schema: &Value) -> Option<(Value, Option<String>)> {
    if !schema_within_structural_depth_limit(schema)
        || !strict_value_depth_within(schema, STRICT_MAX_VALUE_DEPTH)
    {
        return None;
    }
    let obj = schema.as_object()?;
    let is_object_root = match obj.get("type") {
        Some(Value::String(kind)) => kind == "object",
        None => obj.get("properties").is_some_and(Value::is_object),
        _ => false,
    };
    if !is_object_root {
        return None;
    }

    // At most one definition table spelling may appear at root; merging two
    // alias tables is deliberately declined rather than risking silent drift.
    let def_keys = ["$def", "$defs", "definitions"]
        .iter()
        .filter(|key| obj.contains_key(**key))
        .count();
    if def_keys > 1 {
        return None;
    }
    let definitions = obj
        .get("$def")
        .or_else(|| obj.get("$defs"))
        .or_else(|| obj.get("definitions"))
        .map(|value| value.as_object());
    let definitions = match definitions {
        Some(Some(map)) => Some(map),
        Some(None) => return None,
        None => None,
    };

    let mut builder = StrictSchemaBuilder {
        definitions,
        definition_names: definitions
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default(),
        pending_defs: std::collections::VecDeque::new(),
        queued_defs: HashSet::new(),
        removed: Vec::new(),
        path: Vec::new(),
    };
    let mut root = builder.build_node(schema, true)?;
    let root_map = root.as_object_mut()?;

    let mut built_defs = Map::new();
    let defs_map = builder.definitions;
    while let Some(name) = builder.pending_defs.pop_front() {
        let def_value = defs_map?.get(&name)?;
        // Bare-`$ref` definitions only alias another reference. Refusing them
        // keeps every `$ref` one hop from a concrete schema and rules out pure
        // reference cycles or long alias chains downstream validators recurse on.
        if !def_value.is_object() || def_value.get("$ref").is_some() {
            return None;
        }
        builder.path.push(name.clone());
        let built = builder.build_node(def_value, false)?;
        builder.path.pop();
        built_defs.insert(name, built);
    }
    // Only definitions reachable from surviving nodes are emitted. Keep their
    // names sorted for deterministic wire/prefix-cache bytes.
    if !built_defs.is_empty() {
        let sorted: Map<String, Value> = built_defs
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
            .into_iter()
            .collect();
        root_map.insert("$def".into(), Value::Object(sorted));
    }

    let note = strict_removal_note(&builder.removed);
    Some((root, note))
}

fn is_strict_annotation_key(key: &str) -> bool {
    matches!(
        key,
        "title" | "description" | "$comment" | "default" | "examples"
    )
}

fn ensure_strict_keys(
    obj: &Map<String, Value>,
    allowed: &[&str],
    annotations_allowed: bool,
) -> bool {
    obj.keys().all(|key| {
        allowed.contains(&key.as_str()) || (annotations_allowed && is_strict_annotation_key(key))
    })
}

fn strict_decode_pointer_token(raw: &str) -> Option<String> {
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return None;
        }
    }
    Some(raw.replace("~1", "/").replace("~0", "~"))
}

fn strict_encode_pointer_token(name: &str) -> String {
    name.replace('~', "~0").replace('/', "~1")
}

fn strict_ref_definition_name(reference: &str) -> Option<String> {
    for prefix in ["#/$def/", "#/$defs/", "#/definitions/"] {
        if let Some(rest) = reference.strip_prefix(prefix) {
            if rest.is_empty() || rest.contains('/') || rest.contains('%') || rest.contains('#') {
                return None;
            }
            // RFC 3986 fragment characters without pct-encoding or `/`: raw
            // spaces, control/non-ASCII bytes, and URI delimiters are rejected
            // before `#/$def/<token>` is emitted.
            if !rest.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(
                        byte,
                        b'-' | b'.'
                            | b'_'
                            | b'~'
                            | b'!'
                            | b'$'
                            | b'&'
                            | b'\''
                            | b'('
                            | b')'
                            | b'*'
                            | b'+'
                            | b','
                            | b';'
                            | b'='
                            | b':'
                            | b'@'
                            | b'?'
                    )
            }) {
                return None;
            }
            return strict_decode_pointer_token(rest);
        }
    }
    None
}

impl<'a> StrictSchemaBuilder<'a> {
    fn build_node(&mut self, schema: &'a Value, is_root: bool) -> Option<Value> {
        let obj = schema.as_object()?;

        if obj.contains_key("anyOf") {
            if is_root || !ensure_strict_keys(obj, &["anyOf"], true) {
                return None;
            }
            let branches = obj.get("anyOf")?.as_array()?;
            if branches.is_empty() {
                return None;
            }
            let mut built_branches = Vec::with_capacity(branches.len());
            for (index, branch) in branches.iter().enumerate() {
                self.path.push(format!("anyOf[{index}]"));
                let built = self.build_node(branch, false)?;
                self.path.pop();
                // DeepSeek's typed strict `anyOf` carries type-tagged branches;
                // bare `$ref` or bare nested `anyOf` alternatives fail closed.
                built.get("type")?;
                built_branches.push(built);
            }
            let mut out = Map::new();
            out.insert("anyOf".into(), Value::Array(built_branches));
            self.copy_annotations(obj, &mut out)?;
            return Some(Value::Object(out));
        }

        if obj.contains_key("$ref") {
            // Annotation siblings are ignored by server `$ref` normalization;
            // emit a bare canonical `$ref` rather than refusing the whole set.
            // Constraint siblings (e.g. `type`, `enum`, `pattern`) still refuse.
            if !ensure_strict_keys(obj, &["$ref"], true) {
                return None;
            }
            let reference = obj.get("$ref")?.as_str()?;
            let name = strict_ref_definition_name(reference)?;
            if !self.definition_names.contains(&name) {
                return None;
            }
            if self.queued_defs.insert(name.clone()) {
                self.pending_defs.push_back(name.clone());
            }
            let mut out = Map::new();
            out.insert(
                "$ref".into(),
                Value::String(format!("#/$def/{}", strict_encode_pointer_token(&name))),
            );
            return Some(Value::Object(out));
        }

        let kind = match obj.get("type") {
            Some(Value::String(kind)) => kind.as_str(),
            None if obj.get("properties").is_some_and(Value::is_object) => "object",
            _ => return None,
        };

        match kind {
            "object" => {
                let extra = if is_root {
                    &[
                        "type",
                        "properties",
                        "required",
                        "additionalProperties",
                        "$def",
                        "$defs",
                        "definitions",
                    ][..]
                } else {
                    &["type", "properties", "required", "additionalProperties"][..]
                };
                if !ensure_strict_keys(obj, extra, true) {
                    return None;
                }
                // `additionalProperties` may only be absent or false; rewriting
                // an explicit true/schema would narrow extra-key admission.
                if obj
                    .get("additionalProperties")
                    .is_some_and(|value| value != &Value::Bool(false))
                {
                    return None;
                }
                let authored_properties: Option<&'a Map<String, Value>> =
                    match obj.get("properties") {
                        Some(Value::Object(map)) => Some(map),
                        Some(_) => return None,
                        None => None,
                    };
                let required_set = self.strict_required_names(obj, authored_properties)?;

                let mut names: Vec<&'a String> = authored_properties
                    .map(|map| map.keys().collect())
                    .unwrap_or_default();
                names.sort();
                let mut properties = Map::new();
                let mut required_out = Vec::new();
                for name in names {
                    if !required_set.contains(name.as_str()) {
                        self.path.push(name.clone());
                        self.removed.push(self.current_path_label());
                        self.path.pop();
                        continue;
                    }
                    let props_map = authored_properties?;
                    self.path.push(name.clone());
                    let built = self.build_node(props_map.get(name.as_str())?, false)?;
                    self.path.pop();
                    properties.insert(name.clone(), built);
                    required_out.push(Value::String(name.clone()));
                }
                // `deepseek-recipe` rejects nested empty objects; also refuse
                // turning an all-optional root tool into a zero-argument `{}`.
                if properties.is_empty()
                    && (!is_root || !authored_properties.is_none_or(Map::is_empty))
                {
                    return None;
                }

                let mut out = Map::new();
                out.insert("type".into(), Value::String("object".into()));
                self.copy_annotations(obj, &mut out)?;
                out.insert("properties".into(), Value::Object(properties));
                out.insert("required".into(), Value::Array(required_out));
                out.insert("additionalProperties".into(), Value::Bool(false));
                Some(Value::Object(out))
            }
            "string" => {
                if !ensure_strict_keys(obj, &["type", "enum", "const", "pattern", "format"], true) {
                    return None;
                }
                if let Some(format) = obj.get("format") {
                    let format = format.as_str()?;
                    if !STRICT_STRING_FORMATS.contains(&format) {
                        return None;
                    }
                }
                let pattern_ok = obj.get("pattern").is_none_or(Value::is_string);
                if !pattern_ok {
                    return None;
                }
                let mut out = Map::new();
                out.insert("type".into(), Value::String("string".into()));
                self.copy_annotations(obj, &mut out)?;
                if let Some(const_value) = obj.get("const") {
                    if !const_value.is_string() || obj.contains_key("enum") {
                        return None;
                    }
                    out.insert("enum".into(), Value::Array(vec![const_value.clone()]));
                } else if let Some(values) = obj.get("enum") {
                    let array = values.as_array()?;
                    if array.is_empty() || !array.iter().all(Value::is_string) {
                        return None;
                    }
                    out.insert("enum".into(), values.clone());
                }
                if let Some(pattern) = obj.get("pattern") {
                    out.insert("pattern".into(), pattern.clone());
                }
                if let Some(format) = obj.get("format") {
                    out.insert("format".into(), format.clone());
                }
                Some(Value::Object(out))
            }
            "number" | "integer" => self.build_numeric(obj, kind == "integer"),
            "boolean" => {
                if !ensure_strict_keys(obj, &["type"], true) {
                    return None;
                }
                let mut out = Map::new();
                out.insert("type".into(), Value::String("boolean".into()));
                self.copy_annotations(obj, &mut out)?;
                Some(Value::Object(out))
            }
            "array" => {
                if !ensure_strict_keys(obj, &["type", "items"], true) {
                    return None;
                }
                let items_value = obj.get("items")?;
                if !items_value.is_object() {
                    return None;
                }
                self.path.push("items".to_string());
                let built_items = self.build_node(items_value, false);
                self.path.pop();
                let mut out = Map::new();
                out.insert("type".into(), Value::String("array".into()));
                self.copy_annotations(obj, &mut out)?;
                out.insert("items".into(), built_items?);
                Some(Value::Object(out))
            }
            _ => None,
        }
    }

    fn build_numeric(&mut self, obj: &Map<String, Value>, integer_only: bool) -> Option<Value> {
        if !ensure_strict_keys(
            obj,
            &[
                "type",
                "minimum",
                "maximum",
                "exclusiveMinimum",
                "exclusiveMaximum",
                "multipleOf",
                "const",
            ],
            true,
        ) {
            return None;
        }
        let valid_number = |value: &Value| {
            if !value.is_number() {
                return false;
            }
            !integer_only || value.as_i64().is_some()
        };

        let mut out = Map::new();
        out.insert(
            "type".into(),
            Value::String(if integer_only { "integer" } else { "number" }.into()),
        );
        self.copy_annotations(obj, &mut out)?;

        for (inclusive_key, exclusive_key) in [
            ("minimum", "exclusiveMinimum"),
            ("maximum", "exclusiveMaximum"),
        ] {
            let inclusive = obj.get(inclusive_key);
            let exclusive = obj.get(exclusive_key);
            let mut emit_inclusive = None;
            let mut emit_exclusive = None;
            match exclusive {
                None => emit_inclusive = inclusive,
                Some(Value::Bool(true)) => {
                    if inclusive.is_none_or(|v| !valid_number(v)) {
                        return None;
                    }
                    emit_exclusive = inclusive;
                }
                Some(Value::Bool(false)) => emit_inclusive = inclusive,
                Some(Value::Number(_)) => {
                    emit_inclusive = inclusive;
                    emit_exclusive = exclusive;
                }
                Some(_) => return None,
            }
            if emit_inclusive.is_some_and(|v| !valid_number(v))
                || emit_exclusive.is_some_and(|v| !valid_number(v))
            {
                return None;
            }
            if let Some(value) = emit_inclusive {
                out.insert(inclusive_key.into(), value.clone());
            }
            if let Some(value) = emit_exclusive {
                out.insert(exclusive_key.into(), value.clone());
            }
        }

        if let Some(multiple) = obj.get("multipleOf") {
            if !valid_number(multiple) || multiple.as_f64().is_none_or(|m| m <= 0.0) {
                return None;
            }
            out.insert("multipleOf".into(), multiple.clone());
        }
        if let Some(const_value) = obj.get("const") {
            if !valid_number(const_value) {
                return None;
            }
            out.insert("const".into(), const_value.clone());
        }
        if let Some(default_value) = obj.get("default")
            && !default_value.is_null()
        {
            if !valid_number(default_value) {
                return None;
            }
            out.insert("default".into(), default_value.clone());
        }
        Some(Value::Object(out))
    }

    fn strict_required_names(
        &self,
        obj: &Map<String, Value>,
        properties: Option<&Map<String, Value>>,
    ) -> Option<HashSet<String>> {
        let mut set = HashSet::new();
        if let Some(required) = obj.get("required") {
            let list = required.as_array()?;
            for item in list {
                let name = item.as_str()?;
                if !properties.is_some_and(|map| map.contains_key(name)) {
                    return None;
                }
                set.insert(name.to_string());
            }
        }
        Some(set)
    }

    fn copy_annotations(
        &self,
        obj: &Map<String, Value>,
        out: &mut Map<String, Value>,
    ) -> Option<()> {
        if let Some(description) = obj.get("description") {
            if !description.is_string() {
                return None;
            }
            out.insert("description".to_string(), description.clone());
        }
        Some(())
    }

    fn current_path_label(&self) -> String {
        self.path.join(".")
    }
}

fn note_safe_fragment(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars().take(STRICT_NOTE_MAX_NAME_CHARS) {
        let replace = ch.is_control()
            || ch.is_whitespace()
            || matches!(
                ch,
                '\u{00ad}'
                    | '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}'
                    | '\u{feff}'
            );
        let mapped = if ch == '`' { '\'' } else { ch };
        out.push(if replace { ' ' } else { mapped });
    }
    if raw.chars().count() > STRICT_NOTE_MAX_NAME_CHARS {
        out.push('…');
    }
    out
}

fn strict_removal_note(removed: &[String]) -> Option<String> {
    if removed.is_empty() {
        return None;
    }
    let mut names: Vec<String> = removed
        .iter()
        .map(|name| note_safe_fragment(name))
        .collect();
    names.sort();
    names.dedup();
    let omitted = names.len().saturating_sub(STRICT_NOTE_MAX_NAMES);
    names.truncate(STRICT_NOTE_MAX_NAMES);
    let listed = names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    if omitted == 0 {
        Some(format!(
            "Strict mode: these optional parameters were removed from the schema and must not be sent: {listed}."
        ))
    } else {
        Some(format!(
            "Strict mode: these optional parameters were removed from the schema and must not be sent: {listed} (and {omitted} more)."
        ))
    }
}

/// Sanitize a tool `parameters` schema for xAI chat completions.
///
/// xAI rejects a parameters root that is neither an object schema nor a
/// root-level `anyOf`/`oneOf` union whose every branch is itself an object
/// schema ("tool parameter root must be an object type"), naming the tool in
/// the 400. The live incident recorded in upstream fix `ab6c68a4d`
/// (2026-07-19, grok-4.5's first tool-bearing request) died on `apply_patch`'s
/// `oneOf` required-groups (`patch` | `replace` | `changes`). xAI's 2026-10-10
/// function-calling documentation
/// (https://docs.x.ai/developers/tools/function-calling) has since relaxed
/// the rule — "A root `anyOf` or `oneOf` also works when every branch is
/// itself an object" — so that documented-good shape now passes through with
/// only the shared normalization pass (its dangling-`required` prune
/// included) and the dependent-keyword drop — but only when that shared pass
/// would keep every branch's `required` group. An object branch that
/// declares its group as a bare `required` (the names living in the root's
/// shared `properties`, as raw MCP servers commonly ship) would be pruned
/// into a constraint-free `{type:"object",properties:{}}`; two identically
/// gutted branches make an exactly-one `oneOf` unsatisfiable for every
/// instance, a worse fate than the flattening pass's disclosed
/// note-only degradation. Such unions, and everything else that never
/// qualified (non-object roots, unions with a non-object branch,
/// composite roots mixing a union with `allOf`/`enum`/`not`, both union
/// keywords at once, malformed union values), still go through the
/// Responses-API flattening pass.
///
/// Pass-through is granted on semantic usability, not structural
/// distinctness: pairwise-distinct projected branches can still serve no
/// instance (review 5802378120: the registry pre-prune of cross-branch
/// `required` groups leaves two required-free object branches that both
/// match `{}`; review 5802577370: a nested `oneOf` the recursive cleanup
/// collapses into identical branches kills its whole parent branch). The
/// rehearsal clone is therefore judged by [`oneof_semantic_defect`], and
/// only a union it cannot kill passes through; a killed union takes the
/// flattening fallback, which keeps the shared root properties usable.
/// The kill reason is emitted at debug level; the user-facing note stays
/// the flattening pass's own.
pub fn sanitize_for_xai_parameters(parameters: &mut Value) -> Option<String> {
    if !schema_within_structural_depth_limit(parameters) {
        let note = parameters
            .as_object()
            .and_then(root_composition_constraint_note);
        // xAI accepts an object root or a root union whose branches are all
        // object schemas; any other root composition 400s. Strip the shallow
        // root composition on the shapes it rejects, exactly as the in-limit
        // path reaches `sanitize_for_responses` for them.
        if !root_union_is_all_object_branches(parameters) {
            strip_root_composition_shallow(parameters);
        }
        return note;
    }
    if root_union_is_all_object_branches(parameters) && union_branches_keep_required(parameters) {
        // Decide on the EFFECTIVE post-normalization shape: the recursive
        // cleanup below can manufacture branch equality that the raw input
        // does not show (review 5800015446: branch `required` groups naming
        // their own declared nested object get that nested object's groups
        // pruned and empty properties injected, collapsing initially
        // distinct alternatives into identical bare objects). Rehearse the
        // exact transformation on a clone and only commit to pass-through
        // when the normalized union stays semantically usable; otherwise the
        // original (still unmutated) parameters take the flattening
        // fallback, which keeps the shared root properties usable.
        let mut normalized = parameters.clone();
        drop_dependent_keywords(&mut normalized);
        sanitize(&mut normalized);
        // Annotation-only divergence (title/description/examples/…) keeps raw
        // values unequal without making the validation constraints different
        // (review 5800814557: gutted registry branches differing only in
        // annotations passed the raw-equality check and still reached xAI as
        // two validation-equivalent exactly-one alternatives). Compare
        // validation-relevant shapes only; the real parameters keep their
        // annotations either way.
        strip_annotation_keywords(&mut normalized);
        if let Some(reason) = oneof_semantic_defect(&normalized) {
            tracing::debug!("xAI union takes the flattening pass: {reason}");
        } else {
            let dependent_note = drop_dependent_keywords(parameters);
            sanitize(parameters);
            return dependent_note;
        }
    }
    sanitize_for_responses(parameters)
}

/// Recursively remove the JSON-Schema annotation keywords (spec §7: they
/// carry no validation semantics) so branch comparison sees
/// validation-relevant shape only.
///
/// The walk distinguishes schema positions from data positions (review
/// 5802577370, inline P3): the values of `properties` / `$defs` /
/// `patternProperties` / `dependentSchemas` are schemas keyed by *field
/// names*, so the map itself is never stripped — a real property named
/// `title` is validation surface, not an annotation — and only each
/// value is visited as a schema. The values of `const` / `enum` are
/// *instance data*, so they are skipped wholesale instead of having
/// their `title`-shaped keys rewritten. Annotation keywords themselves
/// are still removed only at schema nodes.
fn strip_annotation_keywords(value: &mut Value) {
    match value {
        Value::Object(obj) => {
            for key in [
                "title",
                "description",
                "default",
                "examples",
                "$comment",
                "deprecated",
                "readOnly",
                "writeOnly",
            ] {
                obj.remove(key);
            }
            for (key, child) in obj.iter_mut() {
                match key.as_str() {
                    // Name → schema maps: the keys are field names, never
                    // schema keywords; only the values are schemas.
                    // `dependencies` joins the arm: its draft-07 entries are
                    // keyed by property names too, and the object-form values
                    // are schemas whose annotations must strip the same way
                    // (`sanitize_in_instance`'s twin arm walks them as
                    // schemas). Array-form values are property-NAME lists and
                    // fall through the malformed arm to the historical walk.
                    "properties" | "$defs" | "definitions" | "patternProperties"
                    | "dependentSchemas" | "dependencies" => {
                        if let Some(map) = child.as_object_mut() {
                            for subschema in map.values_mut() {
                                strip_annotation_keywords(subschema);
                            }
                        } else {
                            // Malformed keyword value: keep the historical
                            // walk instead of guessing its shape.
                            strip_annotation_keywords(child);
                        }
                    }
                    // Instance data: stripping inside it would corrupt the
                    // very constraint the value expresses.
                    "const" | "enum" => {}
                    _ => strip_annotation_keywords(child),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_annotation_keywords(item);
            }
        }
        _ => {}
    }
}

/// Semantic usability judgment for an exactly-one union, run on the
/// already-normalized, annotation-stripped rehearsal clone (see
/// [`sanitize_for_xai_parameters`]).
///
/// Structural pairwise-distinctness (reviews 5799828607, 5800814557,
/// 5802378120) reached its boundary: two more Registry→xAI forms pass it
/// while the union still serves no instance. Review 5802378120 (form A):
/// the registry pre-prune of branch `required` groups naming *cross-branch*
/// shared fields leaves two required-free object branches — pairwise
/// distinct, yet both match `{}`, so the exactly-one contract already
/// fails there. Review 5802577370 (form B): a nested `oneOf` the
/// recursive cleanup collapses into identical branches is unsatisfiable,
/// which kills its whole parent branch and with it the union's payload.
/// The judgment therefore walks every `oneOf` node (root or nested) and
/// fires — without becoming a general JSON-Schema solver — when:
///
/// - R1: two projected branches are deep-equal (every matching instance
///   matches both, every other matches neither — the union accepts
///   nothing),
/// - R2: at least two branches are required-free object branches — the
///   `required` group was the branch's only cross-branch discriminator,
///   and neither an optional property map nor any `minProperties` floor
///   restores the distinction (floors 0, 1 and 2 all leave every
///   shared-root-valid instance clearing them matching both alternatives;
///   reviews 5802378120, 5808313704, 5811366579),
/// - R2 (shared surviving group, review 5811598796): object branches with
///   equal surviving `required` groups and identically-normalized
///   shared-field entries (see the arm below),
/// - R2 (pairwise admission, reviews 5812488975, 5814012140): an
///   all-object union where some ordered branch pair stays
///   indistinguishable over the root-valid domain (see the arm below),
/// - R3: a branch's subtree contains a dead inner `oneOf` (the branch
///   cannot match, so the union loses that alternative's payload).
///
/// The walk distinguishes schema positions from instance data exactly
/// like [`strip_annotation_keywords`] (a property named `oneOf`, or
/// object data under `const`/`enum`, must never be read as a union), and
/// needs no artificial depth bound: the document is finite and `$ref`
/// values are strings that are never followed.
///
/// Returns `Some(reason)` naming the rule and structural path that
/// killed the union (paths carry keyword names and indices only, never
/// field names or instance values, so the string is safe to log), or
/// `None` when pass-through stays safe.
fn oneof_semantic_defect(schema: &Value) -> Option<String> {
    let mut walk = DefectWalk::default();
    walk.subtree_defect(schema, "root")
}

/// Counts actual computations, so tests can pin the single-traversal
/// bound (`xai_union_defect_walk_computes_each_subtree_once`).
#[cfg(test)]
fn oneof_semantic_defect_with_computations(schema: &Value) -> (Option<String>, usize) {
    let mut walk = DefectWalk::default();
    let reason = walk.subtree_defect(schema, "root");
    (reason, walk.computed)
}

/// Single-computation carrier for the defect walk. The R3 recursion and
/// the outer keyword walk used to visit the same branch subtrees
/// independently, so every healthy nesting level doubled the work —
/// exponential on a linear-size document (reviews 5814012140,
/// 5814046611). Memoizing per node keeps each subtree at one computation.
///
/// The tree is never mutated during the walk, so a node's address is a
/// stable key, and a `serde_json` tree has single-parent nodes: every
/// visit to the same node arrives with the same path (the R3 call site
/// formats `{path}.oneOf[{index}]`, exactly the path the outer walk
/// reaches that branch by), so cached reasons are path-exact.
#[derive(Default)]
struct DefectWalk {
    memo: std::collections::HashMap<usize, Option<String>>,
    computed: usize,
}

impl DefectWalk {
    fn subtree_defect(&mut self, schema: &Value, path: &str) -> Option<String> {
        let key = (schema as *const Value) as usize;
        if let Some(cached) = self.memo.get(&key) {
            return cached.clone();
        }
        self.computed += 1;
        let reason = self.compute_defect(schema, path);
        self.memo.insert(key, reason.clone());
        reason
    }

    fn compute_defect(&mut self, schema: &Value, path: &str) -> Option<String> {
        match schema {
            Value::Object(obj) => {
                if let Some(branches) = obj.get("oneOf").and_then(Value::as_array)
                    && let Some(reason) = oneof_node_defect(branches, obj, path, self)
                {
                    return Some(reason);
                }
                for (key, child) in obj {
                    match key.as_str() {
                        // Name → schema maps: field names are not schemas, so
                        // the map is never read as a union-bearing node.
                        // `dependencies` joins the arm: an object-form entry's
                        // value is a schema whose nested `oneOf` must reach
                        // this judgment (the generic arm used to skip an
                        // entry keyed `default`/`enum`/`const`/`examples` as
                        // instance data, so a dead union inside it escaped
                        // the pass-through check). Array-form values are
                        // property-NAME lists, never unions.
                        "properties" | "$defs" | "definitions" | "patternProperties"
                        | "dependentSchemas" | "dependencies" => {
                            if let Some(map) = child.as_object() {
                                for subschema in map.values() {
                                    if let Some(reason) =
                                        self.subtree_defect(subschema, &format!("{path}.{key}.*"))
                                    {
                                        return Some(reason);
                                    }
                                }
                            }
                        }
                        // Instance data is never a union.
                        "default" | "const" | "enum" | "examples" => {}
                        _ => {
                            if let Some(reason) =
                                self.subtree_defect(child, &format!("{path}.{key}"))
                            {
                                return Some(reason);
                            }
                        }
                    }
                }
                None
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    if let Some(reason) = self.subtree_defect(item, &format!("{path}[{index}]")) {
                        return Some(reason);
                    }
                }
                None
            }
            _ => None,
        }
    }
}

/// The enclosing-schema context the pairwise admission arm normalizes
/// against: the object holding the `oneOf` keyword contributes its own
/// `required` names (instances the root validates carry them for free)
/// and its `properties` entries (the per-field constraints a witness
/// value must stay admissible under).
#[derive(Default)]
struct PairAdmission<'a> {
    enclosing: SchemaView<'a>,
    /// Whether the enclosing schema constrains instances through nothing
    /// beyond `type`/`properties`/`required` (own-level composition aside):
    /// every omission-witness arm (1–4) runs behind this gate, because a
    /// `minProperties` floor with `additionalProperties: false` can make
    /// every omission impossible while the keys stay otherwise ordinary
    /// (review 4580299113), and a sibling composition on the container is
    /// a same-instance assertion the bounded witness never reads (review
    /// 5940770432).
    enclosing_omission_clean: bool,
    /// Every branch of the union under judgment. The pin arm's witness
    /// must fail not only the pair's right branch but every OTHER branch
    /// together (review 4511007764): pairwise-distinct witnesses — one
    /// value outside the right branch here, a different value outside the
    /// right branch there — can coexist while no single instance works
    /// against all branches at once (`kind` enums `{a,b}`, `{b,c}`,
    /// `{a,c}` pass every ordered pair yet admit no value).
    branches: &'a [Value],
}

/// The bounded slice of a schema node the admission arms read: its
/// `required` names, its `properties` map, and whether the node carries
/// only structural keys — `type`, `properties`, `required`, plus the
/// union keywords themselves (the structure under judgment, not a
/// witness constraint). A sibling `allOf`/`not`/`minProperties` at the
/// node could reject the arms' constructed witnesses, so such nodes keep
/// their pairs unproven and the union takes the flattening fallback.
struct SchemaView<'a> {
    required: std::collections::BTreeSet<&'a str>,
    props: Option<&'a serde_json::Map<String, Value>>,
    structural: bool,
}

impl<'a> Default for SchemaView<'a> {
    fn default() -> Self {
        Self {
            required: std::collections::BTreeSet::new(),
            props: None,
            structural: true,
        }
    }
}

impl<'a> SchemaView<'a> {
    fn of(schema: Option<&'a Value>) -> Self {
        match schema.and_then(Value::as_object) {
            Some(obj) => Self::of_object(obj),
            // An absent entry constrains nothing, so a witness never
            // collides with it.
            None => Self::default(),
        }
    }

    fn of_object(obj: &'a serde_json::Map<String, Value>) -> Self {
        Self {
            required: obj
                .get("required")
                .and_then(Value::as_array)
                .map(|required| required.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default(),
            props: obj.get("properties").and_then(Value::as_object),
            structural: obj.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "type" | "properties" | "required" | "oneOf" | "anyOf"
                )
            }),
        }
    }
}

/// Whether a declared `type` string admits a concrete default a witness
/// could carry. Unknown or non-scalar spellings (type arrays, exotic
/// names) keep the conservative answer: no provable default.
fn type_has_default_value(expected: &str) -> bool {
    matches!(
        expected,
        "string" | "boolean" | "object" | "array" | "null" | "number" | "integer"
    )
}

/// Whether an entry constrains its field no further than a witness value
/// can satisfy: only `type`, `const`, and `enum` keys, each of which
/// admits a concrete value (a type default, the pinned value, an enum
/// member). A `minLength`, `pattern`, or any other validation keyword
/// could reject the witness, so the entry keeps its pair unproven.
/// Contradictory spellings are fail-closed too (reviews 4509283666 and
/// 4541468073): a `{"type":"string","const":42}` pin, a `const` outside a
/// co-present `enum`, an empty enum, or an enum whose members all violate
/// the declared type admits NO instance, so it is exactly the shape a
/// witness must not be proven against.
fn entry_is_value_permissive(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    if !obj
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "const" | "enum"))
    {
        return false;
    }
    let declared = obj.get("type").and_then(Value::as_str);
    if obj.contains_key("type") && declared.is_none_or(|expected| !type_has_default_value(expected))
    {
        return false;
    }
    if obj.contains_key("const") || obj.contains_key("enum") {
        return pinned_value_set(entry).is_some();
    }
    true
}

/// A concrete default the witness can carry for a declared type — the same
/// bounded grammar [`type_has_default_value`] admits, so callers only see
/// these spellings (`number` and `integer` share the integral default).
fn type_default_value(expected: &str) -> Value {
    match expected {
        "boolean" => Value::Bool(true),
        "object" => Value::Object(Map::new()),
        "array" => Value::Array(Vec::new()),
        "null" => Value::Null,
        "number" | "integer" => Value::Number(serde_json::Number::from(1)),
        _ => Value::String(String::new()),
    }
}

/// Whether two co-present entries for the SAME field admit one concrete
/// common value.
///
/// The omission witness carries the field once, so its value must satisfy
/// both entries; two entries that are value-permissive in isolation can
/// still have disjoint value sets — an enclosing `{"type":"string"}`
/// beside a branch `{"type":"number"}` — and proving each side
/// independently would then witness an instance no root-valid object can
/// realize, leaving the preserved root union unsatisfiable (review
/// 5886022727). Within the bounded grammar: pin sets (`const` / `enum`,
/// already jointly constrained by their own declared type) must
/// intersect; a pin set against a bare type entry needs one pinned value
/// of that type; two type entries need one shared default (`number` and
/// `integer` share `1`; disjoint spellings like `string` and `number`
/// share none). Entries outside that grammar fail closed first — a shared
/// verbatim `minLength` could still reject every default the grammar
/// could construct.
fn entries_admit_common_value(left: &Value, right: &Value) -> bool {
    // Anything outside the bounded grammar keeps the pair unproven, even
    // when both sides agree verbatim: a shared `minLength` could still
    // reject the grammar's type default.
    if !entry_is_value_permissive(left) || !entry_is_value_permissive(right) {
        return false;
    }
    let left_set = pinned_value_set(left);
    let right_set = pinned_value_set(right);
    let left_type = left.get("type").and_then(Value::as_str);
    let right_type = right.get("type").and_then(Value::as_str);
    match (left_set, right_set) {
        (Some(left), Some(right)) => left.iter().any(|candidate| {
            right
                .iter()
                .any(|allowed| schema_value_equal(allowed, candidate))
        }),
        (Some(values), None) => values.iter().any(|candidate| {
            right_type.is_none_or(|expected| json_value_is_type(candidate, expected))
        }),
        (None, Some(values)) => values.iter().any(|candidate| {
            left_type.is_none_or(|expected| json_value_is_type(candidate, expected))
        }),
        (None, None) => match (left_type, right_type) {
            (None, _) | (_, None) => true,
            (Some(expected), Some(other)) => {
                json_value_is_type(&type_default_value(expected), other)
            }
        },
    }
}

/// Whether a schema node's own keys are structural only (see
/// [`SchemaView`]) — the left side of an admission arm must be, or its
/// witness could be rejected by a keyword the arms never read.
fn shape_is_structural(schema: &Value) -> bool {
    schema.as_object().is_some_and(|obj| {
        obj.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "properties" | "required" | "oneOf" | "anyOf"
            )
        })
    })
}

/// Whether the schema carries a composition keyword at its OWN level. The
/// witness arms evaluate only the outer `required`/`properties` and the
/// carried field entries' value pins, so an `anyOf` beside the admitted
/// keywords — the CR's shape (review 4574653781) — constrains the same
/// instance through constraints the arms never read, and the witness
/// stays unproven (fail closed to the flattening fallback). Own-level
/// composition is also the complete same-instance chain: `properties.*` /
/// `items` / `additionalProperties` subtrees are DIFFERENT instances
/// (their constraints are judged by the permissiveness checks), so
/// nothing deeper can constrain the witnessed object.
fn schema_carries_unproven_composition(schema: &Value) -> bool {
    schema.as_object().is_some_and(|obj| {
        obj.contains_key("oneOf") || obj.contains_key("anyOf") || obj.contains_key("allOf")
    })
}

/// The pin arm's value sets: `const` contributes the single value, `enum`
/// the whole list; an entry carrying further validation keywords beside
/// the pin could reject its own pinned value, so it stops being a
/// witness-able pin. Anything else is not an instance-data pin. A pin
/// that contradicts its own constraints keeps no witness-able value:
/// no instance satisfies it, so treating it as a pin would ship an
/// unsatisfiable union. That covers a `const` outside a co-present
/// `enum` (`{"const":"a","enum":["b"]}`, review 4541468073 — both
/// keywords apply, so the admitted set is their intersection), a
/// `const` contradicting its declared `type` (`{"type":"string","const":42}`,
/// review 4509283666), an empty enum, and an enum whose members all
/// violate the declared type. A non-string `type` spelling (type arrays)
/// is outside the bounded grammar and stays fail-closed.
fn pinned_value_set(entry: &Value) -> Option<Vec<Value>> {
    let obj = entry.as_object()?;
    if !obj
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "const" | "enum"))
    {
        return None;
    }
    let declared = obj.get("type").and_then(Value::as_str);
    if obj.contains_key("type") && declared.is_none() {
        return None;
    }
    let mut values = if let Some(pinned) = obj.get("const") {
        vec![pinned.clone()]
    } else {
        let values = obj.get("enum").and_then(Value::as_array)?;
        if values.is_empty() {
            return None;
        }
        values.clone()
    };
    // `const` and `enum` constrain jointly: a co-present `enum` admits the
    // pinned const only when the const is one of its members.
    if let Some(allowed) = obj.get("enum").and_then(Value::as_array) {
        values.retain(|candidate| {
            allowed
                .iter()
                .any(|allowed| schema_value_equal(allowed, candidate))
        });
    }
    values.retain(|candidate| {
        declared.is_none_or(|expected| json_value_is_type(candidate, expected))
    });
    if values.is_empty() {
        return None;
    }
    Some(values)
}

/// Exact JSON Schema numeric equality. Integer/integer pairs compare
/// through their stored i64/u64 values — distinct pins such as
/// `9007199254740992` and `9007199254740993` both collapse to the same
/// f64, and a rounding comparison would declare a real discriminator
/// equal, flatten the union, and drop one branch's previously valid
/// input (review 4579521065). When a float participates, JSON Schema
/// still equates `1` with `1.0`, but an integer converts through f64
/// losslessly only within ±2^53; outside that window equality is UNKNOWN
/// (`None`), never evidence of inequality. Merge callers must abandon the
/// transformation when they encounter this result.
fn schema_number_equal(a: &serde_json::Number, b: &serde_json::Number) -> Option<bool> {
    let a_int = a
        .as_i64()
        .map(i128::from)
        .or_else(|| a.as_u64().map(i128::from));
    let b_int = b
        .as_i64()
        .map(i128::from)
        .or_else(|| b.as_u64().map(i128::from));
    if let (Some(x), Some(y)) = (a_int, b_int) {
        return Some(x == y);
    }
    let (fa, fb) = (a.as_f64(), b.as_f64());
    if fa != fb {
        return Some(false);
    }
    let converts_exactly = |int_side: Option<i128>| match int_side {
        Some(value) => value.abs() <= 9_007_199_254_740_992,
        None => true,
    };
    (converts_exactly(a_int) && converts_exactly(b_int)).then_some(true)
}

/// Whether two pin values are PROVABLY disjoint. Pairwise exclusion is an
/// affirmative proof, so unknown must not masquerade as disjoint: an
/// integer outside ±2^53 beside a float of the same rounded value is
/// mathematically equal or different beyond what f64 can decide, and
/// treating the comparison as unequal would "prove" a discriminator
/// between semantically equivalent branches and keep an unsatisfiable
/// union (review thread PRRT_kwDOTh_H9863shgR). Numbers with float
/// participation outside the exact window are therefore NOT provably
/// disjoint; compound values prove disjointness positively through
/// [`compound_values_provably_disjoint`] (review 5916351834).
fn pin_values_provably_disjoint(a: &Value, b: &Value) -> bool {
    match (a.as_number(), b.as_number()) {
        (Some(x), Some(y)) => numbers_provably_disjoint(x, y),
        _ => compound_values_provably_disjoint(a, b),
    }
}

/// The bounded numeric disjointness proof for a scalar pair: distinct
/// integers are provably distinct through their stored values, differing
/// f64 projections are provably distinct, and an f64-equal mixed/in-window
/// pair stays unproven (mathematically equal as far as the representation
/// decides).
fn numbers_provably_disjoint(x: &serde_json::Number, y: &serde_json::Number) -> bool {
    let xi = x
        .as_i64()
        .map(i128::from)
        .or_else(|| x.as_u64().map(i128::from));
    let yi = y
        .as_i64()
        .map(i128::from)
        .or_else(|| y.as_u64().map(i128::from));
    if let (Some(p), Some(q)) = (xi, yi) {
        return p != q;
    }
    let (fx, fy) = (x.as_f64(), y.as_f64());
    if fx != fy {
        return true;
    }
    // f64-equal with a float (or an in-window integer) side:
    // mathematically equal as far as the representation decides.
    false
}

/// Disjointness for compound (and leaf) pairs, proved POSITIVELY: two
/// containers are provably unequal when their shape differs or any child
/// pair is provably disjoint. Negating recursive equality would promote an
/// UNKNOWN child comparison — e.g. `9007199254740994` beside
/// `9007199254740994.0` wrapped in otherwise-equal arrays — into a fake
/// proof of disjointness, keeping equivalent branches and shipping an
/// unsatisfiable exactly-one (review 5916351834). Leaves route numeric
/// pairs through the bounded numeric proof; every other leaf kind has an
/// exact equality, so representation inequality is affirmative proof.
fn compound_values_provably_disjoint(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            x.len() != y.len()
                || x.iter()
                    .zip(y.iter())
                    .any(|(p, q)| compound_values_provably_disjoint(p, q))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() != y.len()
                || x.keys().any(|key| !y.contains_key(key))
                || x.iter().any(|(key, value)| {
                    y.get(key)
                        .is_some_and(|other| compound_values_provably_disjoint(value, other))
                })
        }
        _ => match (a.as_number(), b.as_number()) {
            (Some(x), Some(y)) => numbers_provably_disjoint(x, y),
            _ => a != b,
        },
    }
}

/// JSON Schema semantic equality for pin values. JSON Schema `const`/`enum`
/// membership treats `1` and `1.0` as the same number, while serde_json's
/// derived equality compares across integer/float variants as unequal —
/// representation equality would falsely prove two semantically equivalent
/// branches disjoint and keep an unsatisfiable union (review 4578150947).
/// Boolean consumers retain their conservative unknown-as-not-equal behavior.
/// Schema intersection must instead use [`schema_value_comparison`] directly
/// so an unknown comparison aborts the merge rather than deleting literals.
fn schema_value_equal(left: &Value, right: &Value) -> bool {
    schema_value_comparison(left, right).unwrap_or(false)
}

/// Three-state JSON Schema equality: `Some(true)` is proven equal,
/// `Some(false)` is proven different, and `None` is undecidable with the
/// available numeric representation.
fn schema_value_comparison(left: &Value, right: &Value) -> Option<bool> {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => schema_number_equal(a, b),
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                return Some(false);
            }
            for (x, y) in a.iter().zip(b.iter()) {
                if !schema_value_comparison(x, y)? {
                    return Some(false);
                }
            }
            Some(true)
        }
        (Value::Object(a), Value::Object(b)) => {
            if a.len() != b.len() {
                return Some(false);
            }
            for (key, value) in a {
                let Some(other) = b.get(key) else {
                    return Some(false);
                };
                if !schema_value_comparison(value, other)? {
                    return Some(false);
                }
            }
            Some(true)
        }
        _ => Some(left == right),
    }
}

/// Bounded type check for the pin arm's enclosing-admissibility test.
/// `integer` only admits integral numbers, so a float candidate fails it
/// conservatively.
fn json_value_is_type(candidate: &Value, expected: &str) -> bool {
    match expected {
        "string" => candidate.is_string(),
        "boolean" => candidate.is_boolean(),
        "object" => candidate.is_object(),
        "array" => candidate.is_array(),
        "null" => candidate.is_null(),
        "number" => candidate.is_number(),
        "integer" => candidate.is_i64() || candidate.is_u64(),
        _ => false,
    }
}

/// Type check for the instance-data narrowing path. It must agree with the
/// module's own MFJS integer ruling ([`mfjs_integer_value`]: finite, zero
/// fractional part, within the interop window), under which an f64 spelling
/// with a zero fractional part IS an integral value on the wire. Raw serde
/// integrality — [`json_value_is_type`]'s stricter witness-proof test —
/// would silently drop such a member from a narrowed enum and shrink the
/// contract the original schema admitted (round-4 review).
fn instance_data_is_type(candidate: &Value, expected: &str) -> bool {
    match expected {
        "integer" => mfjs_integer_value(candidate).is_some(),
        _ => json_value_is_type(candidate, expected),
    }
}

/// A branch's surviving `required` group: the string names, sorted and
/// deduplicated.
/// The branch's surviving required group when it is non-empty.
fn constrained_group(branch: &Value) -> Option<Vec<&str>> {
    let group = branch_required_names(branch);
    (!group.is_empty()).then_some(group)
}

fn branch_required_names(branch: &Value) -> Vec<&str> {
    let mut names: Vec<&str> = branch
        .get("required")
        .and_then(Value::as_array)
        .map(|required| required.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    names.sort_unstable();
    names.dedup();
    names
}

impl<'a> PairAdmission<'a> {
    /// Conservative admission domain for one ordered branch pair over the
    /// root-valid domain (reviews 5812488975, 5814012140): the pair is
    /// admissible only when a bounded arm proves an instance exists that
    /// matches `left` and fails `right` — otherwise every root-valid
    /// instance may match both and exactly-one holds for no instance.
    /// This is deliberately NOT a general subsumption solver: each arm's
    /// witness is an omission witness (carry the left branch's group plus
    /// everything the enclosing schema requires, omit one discriminating
    /// name — or pin one discriminating value on a shared field), and
    /// only a value-permissive left shape can prove such a witness (see
    /// [`Self::witness_provable`]). Anything unproven takes the
    /// protective flattening fallback, which keeps the shared root
    /// properties usable.
    #[allow(clippy::too_many_arguments)]
    fn pair_discriminated(
        &self,
        left_index: usize,
        left: &Value,
        right: &Value,
        left_group: &[&str],
        right_group: &[&str],
        depth: usize,
    ) -> bool {
        // Arm 1 — group discrimination: the right branch requires a name
        // the left branch does not and the enclosing schema does not
        // either, so a root-valid instance may omit it (failing the right
        // branch) while carrying the left branch's group and everything
        // the enclosing schema requires. This also kills the review
        // 5814012140 form: two different groups the root requires in full.
        //
        // The enclosing bound is the same `enclosing_omission_clean` gate
        // Arms 3/4 already run behind: a sibling composition on the object
        // holding the judged union is a same-instance assertion the
        // bounded witness never reads (review 5940770432). A raw-MCP `not`
        // predicate there declares its `required` with no local
        // `properties`, so the recursive prune guts it into `not:{}` — an
        // alternative that rejects EVERY instance, the constructed
        // omission witness included — while the witness proof only sees
        // the container's `required`/`properties` entries and would call
        // the pair discriminated. The union then takes the flattening
        // fallback, whose merged root keeps the original instance usable.
        if self.enclosing_omission_clean
            && self.witness_provable(left, left_group, &self.enclosing)
            && right_group
                .iter()
                .any(|name| !left_group.contains(name) && !self.enclosing.required.contains(name))
        {
            return true;
        }
        let (Some(left_props), Some(right_props)) = (
            left.get("properties").and_then(Value::as_object),
            right.get("properties").and_then(Value::as_object),
        ) else {
            return false;
        };
        for (name, left_entry) in left_props {
            let Some(right_entry) = right_props.get(name.as_str()) else {
                continue;
            };
            // Arm 2 — pin discrimination: both sides pin the field's
            // value set (`const`/`enum`), and ONE left-admitted value
            // survives the enclosing entry for the field AND every other
            // branch's pin together (review 4511007764). Ordered pairs
            // checked in isolation could each pick a different witness —
            // `kind` enums `{a,b}`, `{b,c}`, `{a,c}` pass every pair that
            // way — while no instance works against all branches at once.
            // The witness value must therefore be absent from every other
            // branch's pin set for this field; a branch that does not pin
            // the field cannot be proven to reject the witness, so the
            // pair stays unproven and the union takes the flattening
            // fallback (fail closed).
            if let (Some(left_set), Some(right_set)) =
                (pinned_value_set(left_entry), pinned_value_set(right_entry))
                // The same enclosing bound as Arm 1 (review 5940770432):
                // a sibling composition on the container could reject the
                // pinned witness just as it rejects the omission witness.
                && self.enclosing_omission_clean
                && self.witness_provable(left, left_group, &self.enclosing)
                && left_set.iter().any(|candidate| {
                    right_set
                        .iter()
                        .all(|value| pin_values_provably_disjoint(value, candidate))
                        && self.enclosing_entry_admits(name.as_str(), candidate)
                        && self.branches.iter().enumerate().all(|(index, other)| {
                            index == left_index
                                || other
                                    .get("properties")
                                    .and_then(|props| props.get(name.as_str()))
                                    .and_then(pinned_value_set)
                                    .is_some_and(|set| {
                                        set.iter().all(|value| {
                                            pin_values_provably_disjoint(value, candidate)
                                        })
                                    })
                        })
                })
            {
                return true;
            }
            // Arm 3 — nested group discrimination (depth-bounded): both
            // entries are object schemas whose own surviving groups differ
            // by a name neither entry requires and the enclosing entry for
            // the field does not require either, so the sub-instance may
            // omit it and fail the right entry while carrying the left
            // entry's group. This keeps genuinely self-contained nested
            // discriminators (the satisfiable control of
            // `xai_sanitize_flattens_oneof_distinct_only_before_recursive_normalization`)
            // shipping, while a root-stronger or root-required nested
            // group stays kill-worthy.
            let enclosing_entry = SchemaView::of(
                self.enclosing
                    .props
                    .and_then(|props| props.get(name.as_str())),
            );
            if depth < 8
                // The witness is a ROOT-valid object: the containing root
                // must stay within the bounded keyword model (a
                // `maxProperties` floor can forbid carrying the nested
                // witness beside the branch's required names, and a closed
                // root can forbid the branch-only field entirely — review
                // 5928255936), and the whole containing object — the
                // branch's own required names plus everything the root
                // requires, with the nested witness as the field's value —
                // must be constructible against the root's own entries the
                // same way the group arms prove their root-level witnesses.
                && self.enclosing_omission_clean
                && self.arm3_root_witness_provable(left, left_group, name.as_str())
                && self.enclosing_entry_admits_object_witness(name.as_str())
                && is_object_branch(left_entry)
                && is_object_branch(right_entry)
                && self.witness_provable(
                    left_entry,
                    &branch_required_names(left_entry),
                    &enclosing_entry,
                )
                && nested_entries_discriminated(left_entry, right_entry, &enclosing_entry)
            {
                return true;
            }
        }
        // Arm 4 — broad-matcher pair (review thread PRRT_kwDOTh_H9863sevQ):
        // one branch constrains nothing beyond objectness (structural keys,
        // no surviving required group, no property entries) while the other
        // carries a non-empty surviving required group. Instances omitting
        // that group match the broad branch and fail the constrained one,
        // so the union's exactly-one accepted set is non-empty and
        // pass-through preserves the original contract verbatim — while
        // the flattening fallback merges the constrained branch's fields
        // into the root and silently widens it ({"x":"v"} flipping from
        // rejected to accepted). The multi-branch pin overlap that demands
        // two-directional proofs is untouched: those branches carry their
        // own required groups, so no branch here is broad.
        let broad = |branch: &Value| -> bool {
            // Own-level composition is excluded along with the rest: a
            // branch carrying an `anyOf` whose entries require the sibling's
            // group accepts exactly the sibling's objects while this
            // predicate would otherwise call it broad, and the pairwise
            // proof preserves an impossible union (review 4579889873) —
            // the same-instance blindness the witness guard exists for.
            !schema_carries_unproven_composition(branch)
                && shape_is_structural(branch)
                && branch
                    .get("required")
                    .and_then(Value::as_array)
                    .is_none_or(|required| required.is_empty())
                && branch
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_none_or(|props| props.is_empty())
        };

        // The omission witness must stay ROOT-VALID: a group name the
        // enclosing schema itself requires cannot be omitted, and when the
        // enclosing schema requires the constrained branch's whole group,
        // every root-valid instance matches both branches and exactly-one
        // accepts nothing over the root-valid domain (review 4580074704 —
        // the valid pre-prune dependentRequired example stays
        // reproducible). The arm fires only when the group carries at
        // least one name free of the enclosing requirement.
        let free_of_enclosing = |group: &[&str]| -> bool {
            group
                .iter()
                .any(|name| !self.enclosing.required.contains(name))
        };
        if !self.enclosing_omission_clean {
            return false;
        }
        if let Some(group) = constrained_group(right)
            && broad(left)
            && free_of_enclosing(&group)
        {
            return true;
        }
        if let Some(group) = constrained_group(left)
            && broad(right)
            && free_of_enclosing(&group)
        {
            return true;
        }
        false
    }

    /// Whether the arms' omission witness exists for `left` under
    /// `enclosing`: an instance carrying `left_group` plus every name in
    /// the enclosing `required` is only guaranteed to match both when
    /// both shapes carry structural keys only and every carried field's
    /// entry is value-permissive (a concrete satisfying value provably
    /// exists: a type default, the pinned value, an enum member). A
    /// restrictive `additionalProperties` floor, a `minLength` on a
    /// carried field, or any other validation keyword could reject the
    /// witness, so the pair stays unproven and the union takes the
    /// flattening fallback.
    fn witness_provable(
        &self,
        left: &Value,
        left_group: &[&str],
        enclosing: &SchemaView<'a>,
    ) -> bool {
        if !shape_is_structural(left) || !enclosing.structural {
            return false;
        }
        // A composition keyword at the left shape's own level constrains
        // the same instance through constraints the witness arms never
        // read (review 4574653781): the group arm builds an omission
        // witness from the outer `required`/`properties` alone, so two
        // branches whose nested `anyOf` entries require the OTHER field
        // are semantically equivalent while both omission witnesses appear
        // provable. An unproven composition keeps the pair unproven — the
        // union takes the protective flattening fallback instead of
        // shipping an unsatisfiable exactly-one.
        if schema_carries_unproven_composition(left) {
            return false;
        }
        let left_props = left.get("properties").and_then(Value::as_object);
        left_group
            .iter()
            .copied()
            .chain(enclosing.required.iter().copied())
            .all(|field| {
                let left_entry = left_props.and_then(|props| props.get(field));
                let enclosing_entry = enclosing.props.and_then(|props| props.get(field));
                match (left_entry, enclosing_entry) {
                    (None, None) => true,
                    (Some(entry), None) | (None, Some(entry)) => entry_is_value_permissive(entry),
                    // The witness carries the field once, so one value
                    // must satisfy BOTH entries; two entries that are
                    // permissive in isolation can still admit no common
                    // value, and each side proved independently would
                    // then witness an instance no root-valid object can
                    // realize.
                    (Some(left_entry), Some(enclosing_entry)) => {
                        entries_admit_common_value(left_entry, enclosing_entry)
                    }
                }
            })
    }

    /// Arm 2 witness check: is `candidate` admissible under the enclosing
    /// schema's own entry for this field? Only trivially-checkable entry
    /// shapes admit a witness (absent, empty, a matching `const`, a
    /// matching `enum` membership, or a matching `type`); anything with
    /// further validation keywords refuses to prove the witness and the
    /// pair falls back to flattening.
    fn enclosing_entry_admits(&self, name: &str, candidate: &Value) -> bool {
        let Some(entry) = self.enclosing.props.and_then(|props| props.get(name)) else {
            return true;
        };
        let Some(obj) = entry.as_object() else {
            return false;
        };
        if obj.is_empty() {
            return true;
        }
        if obj.len() != 1 {
            return false;
        }
        if let Some(pinned) = obj.get("const") {
            return schema_value_equal(pinned, candidate);
        }
        if let Some(values) = obj.get("enum").and_then(Value::as_array) {
            return values
                .iter()
                .any(|value| schema_value_equal(value, candidate));
        }
        if let Some(expected) = obj.get("type").and_then(Value::as_str) {
            return json_value_is_type(candidate, expected);
        }
        false
    }

    /// Arm 3 witness root-validity: the nested witness sub-instance is an
    /// OBJECT (both entries are object branches), so the CONTAINING root
    /// field's own value constraint must admit object sub-instances. A root
    /// declaring `payload: {type: string}` while the branches declare
    /// `payload` as objects makes every root-valid sub-instance a string —
    /// the nested witness matches no root-valid instance and the projected
    /// union keeps no usable argument (review 5916351834). Only entries
    /// within the bounded model (declared `type` absent or `"object"`, plus
    /// the object-schema keywords the [`SchemaView`] checks already
    /// validate the witness against) admit the witness; anything else — a
    /// scalar `type`, a `const`/`enum`, a `minProperties` floor — could
    /// reject the object witness and takes the protective flattening
    /// fallback.
    fn enclosing_entry_admits_object_witness(&self, name: &str) -> bool {
        let Some(entry) = self.enclosing.props.and_then(|props| props.get(name)) else {
            return true;
        };
        let Some(obj) = entry.as_object() else {
            return false;
        };
        let type_admits = match obj.get("type") {
            None => true,
            Some(Value::String(expected)) => expected == "object",
            // Type arrays and other exotic spellings are outside the
            // bounded model.
            Some(_) => false,
        };
        type_admits
            && obj
                .keys()
                .all(|key| matches!(key.as_str(), "type" | "properties" | "required"))
    }

    /// Whether a ROOT-valid containing object exists for the Arm 3 nested
    /// witness: the branch's own required names plus everything the root
    /// requires, carried once, with the containing field's value being the
    /// sub-instance the nested proof already constructs. Fields other than
    /// the containing one go through the scalar common-value grammar; the
    /// containing field itself is covered by
    /// [`Self::enclosing_entry_admits_object_witness`] plus the nested
    /// proof, and the root's keyword boundedness is the
    /// `enclosing_omission_clean` gate (a `maxProperties` floor or a closed
    /// root can otherwise forbid carrying the witness at all — review
    /// 5928255936).
    fn arm3_root_witness_provable(&self, left: &Value, left_group: &[&str], name: &str) -> bool {
        if !shape_is_structural(left) || !self.enclosing.structural {
            return false;
        }
        if schema_carries_unproven_composition(left) {
            return false;
        }
        let left_props = left.get("properties").and_then(Value::as_object);
        left_group
            .iter()
            .copied()
            .chain(self.enclosing.required.iter().copied())
            .filter(|field| *field != name)
            .all(|field| {
                let left_entry = left_props.and_then(|props| props.get(field));
                let enclosing_entry = self.enclosing.props.and_then(|props| props.get(field));
                match (left_entry, enclosing_entry) {
                    (None, None) => true,
                    (Some(entry), None) | (None, Some(entry)) => entry_is_value_permissive(entry),
                    (Some(left_entry), Some(enclosing_entry)) => {
                        entries_admit_common_value(left_entry, enclosing_entry)
                    }
                }
            })
    }
}

/// Arm 3 check: the entries' own `required` groups differ by a name
/// neither entry requires and the enclosing entry for the field does not
/// require either.
fn nested_entries_discriminated(
    left_entry: &Value,
    right_entry: &Value,
    enclosing_entry: &SchemaView<'_>,
) -> bool {
    let left_group = branch_required_names(left_entry);
    let right_group = branch_required_names(right_entry);
    right_group.iter().any(|candidate| {
        !left_group.contains(candidate) && !enclosing_entry.required.contains(candidate)
    })
}

/// R2 (pairwise admission): an all-object union ships only when EVERY
/// ordered branch pair stays discriminable over the root-valid domain by
/// one of the bounded [`PairAdmission`] arms. Reviews 5812488975 and
/// 5814012140 each shipped a form the earlier arms missed: a root
/// strictly stronger than both branch-local shared-field constraints
/// (`minLength: 2` dominating `{}` and `{"type":"string"}` leaves unequal
/// signatures that both admit every root-valid instance), and two
/// different surviving groups the enclosing root already requires in
/// full. The judgment runs on the post-preprocessing projection — the
/// shape that actually reaches the wire — and a union with any
/// non-object branch is outside the domain (its exactly-one analysis is
/// a general schema question; R1 and the required-free arm still cover
/// its pinned degenerate shapes).
fn unions_lack_pairwise_discrimination(
    branches: &[Value],
    enclosing: &serde_json::Map<String, Value>,
    path: &str,
) -> Option<String> {
    if branches.iter().any(|branch| !is_object_branch(branch)) {
        return None;
    }
    let admission = PairAdmission {
        enclosing: SchemaView::of_object(enclosing),
        enclosing_omission_clean: enclosing
            .keys()
            .all(|key| matches!(key.as_str(), "type" | "properties" | "required" | "oneOf")),
        branches,
    };
    let groups: Vec<Vec<&str>> = branches.iter().map(branch_required_names).collect();
    for (left, left_group) in groups.iter().enumerate() {
        for (right, right_group) in groups.iter().enumerate() {
            if left == right {
                continue;
            }
            if !admission.pair_discriminated(
                left,
                &branches[left],
                &branches[right],
                left_group,
                right_group,
                0,
            ) {
                return Some(format!(
                    "R2 branches {left} and {right} are not pairwise discriminated \
                     over the root-valid domain at {path}"
                ));
            }
        }
    }
    None
}

/// Judge one `oneOf` node's branches by R1/R2/R3; `enclosing` is the
/// object holding the `oneOf` keyword, whose `properties` (when present)
/// is the root-level constraint set the shared-group arm normalizes
/// branch-local entries against and whose `required`/`properties` feed
/// the pairwise admission arm.
fn oneof_node_defect(
    branches: &[Value],
    enclosing: &serde_json::Map<String, Value>,
    path: &str,
    walk: &mut DefectWalk,
) -> Option<String> {
    // R1: identical branches.
    for (left, left_branch) in branches.iter().enumerate() {
        for (right, right_branch) in branches.iter().enumerate().skip(left + 1) {
            if left_branch == right_branch {
                return Some(format!(
                    "R1 identical branches {left} and {right} at {path}"
                ));
            }
        }
    }
    // R2: two required-free object branches break the exactly-one contract.
    // A branch without a surviving `required` group constrains instances
    // only through its optional property map and any `minProperties`
    // floor; two such branches admit a common instance set (everything
    // clearing both floors whose fields lie in the union of their maps —
    // which the shared root's own fields already are) and reject the rest
    // together, so exactly-one holds for no instance. Floors cannot
    // restore the distinction (review 5811366579: floors 0, 1 and 2 on
    // the erased cross-required shape all leave every admitted instance
    // matching both alternatives), and whether a group was never declared
    // or erased by the registry/rehearsal pruning is indistinguishable at
    // this layer — the xAI pass sees the schema after the registry's own
    // sanitize has already dropped cross-branch groups (reviews
    // 5802378120, 5808313704). Required-free shapes take the compatible
    // flattening fallback.
    // A required-free branch is exempt from the count when its property
    // pins on some shared field are disjoint from every other
    // required-free branch's pins on that same field (reviews
    // 4509301139 and 4509370633): `oneOf` branches discriminated by
    // `kind: {"const":"email"}` vs `{"const":"sms"}` — no surviving
    // `required`, yet each pin value matches exactly one branch — are a
    // usable documented union, and flattening it would keep only the
    // first branch's `kind` pin and reject the other variant. The pins
    // go through `pinned_value_set`, so a contradictory or empty pin
    // fails the exemption and the branch stays counted (fail closed).
    // The exempted pairs must then still be PROVEN discriminable by the
    // pairwise admission below — where the pin arm now demands a single
    // witness that survives every other branch together — so an
    // overlapping multi-branch pin set still falls back instead of
    // shipping an unsatisfiable union.
    let required_free: Vec<&Value> = branches
        .iter()
        .filter(|branch| empty_matching_object_branch(branch))
        .collect();
    let pin_discriminated = |left: &Value, right: &Value| -> bool {
        let (Some(left_props), Some(right_props)) = (
            left.get("properties").and_then(Value::as_object),
            right.get("properties").and_then(Value::as_object),
        ) else {
            return false;
        };
        left_props.iter().any(|(name, left_entry)| {
            let Some(left_set) = pinned_value_set(left_entry) else {
                return false;
            };
            let Some(right_set) = right_props.get(name.as_str()).and_then(pinned_value_set) else {
                return false;
            };
            // Same representation trap the oneOf rewrite had: serde_json
            // calls `1` and `1.0` different, JSON Schema does not — the
            // exemption must rest on proven disjointness per cross-pair,
            // never on representation equality (round-16 review).
            left_set.iter().all(|candidate| {
                right_set
                    .iter()
                    .all(|pinned| pin_values_provably_disjoint(candidate, pinned))
            })
        })
    };
    let non_discriminating = required_free
        .iter()
        .filter(|branch| {
            !required_free
                .iter()
                .all(|other| std::ptr::eq(**branch, *other) || pin_discriminated(branch, other))
        })
        .count();
    if non_discriminating >= 2 {
        return Some(format!(
            "R2 {non_discriminating} non-discriminating branches at {path}"
        ));
    }
    // R2 (shared surviving group, review 5811598796): object branches whose
    // surviving `required` groups are EQUAL are non-discriminating when
    // they also constrain every field identically. Partially pruned
    // groups keep exactly this shape: the cross-branch discriminators
    // (`b` / `a`) are dropped because the branch's own `properties` does
    // not declare them, while the locally declared common requirement
    // (`c`) survives on both branches — and both branches describe `c`
    // the same way (`{type:"string"}`). Every root-valid instance then
    // matches both alternatives: it always carries the shared group, each
    // branch's property map admits the sibling's fields as additional,
    // and the identical shared-field constraints accept the same values —
    // so no instance matches exactly one. Branch-local shared-field
    // entries that the containing root already implies (vacuous `{}`, or
    // identical to the root's own schema for that field) normalize to
    // absent, so root-implied variants of the same surviving group
    // compare equal (review 5812238335). The signature reads every local
    // property, not just the shared group's fields: branches whose
    // OPTIONAL pins diverge (`kind` const `email` vs `sms`) stay
    // untouched, because each tagged instance matches exactly one branch
    // and the pairwise pin proof below is what judges them (review
    // 5886022727 — collapsing such branches to one signature flattened a
    // usable union and kept only one pin). Branches whose constraints on
    // the shared fields still DIVERGE after that normalization likewise
    // stay untouched: a const/enum pin
    // (`xai_sanitize_passes_const_differentiated_union_through_without_touching_consts`)
    // or a nested subconstraint
    // (`xai_sanitize_flattens_oneof_distinct_only_before_recursive_normalization`)
    // keeps exactly-one meaningful for the instances it differentiates,
    // and comparing subschema equivalence beyond deep-equality would be a
    // general solver. Branches with different groups are likewise
    // untouched: an instance carrying one group but not the other still
    // matches exactly one, and instances carrying both were already
    // ambiguous in the original (the union's own semantics, not a
    // preprocessing loss).
    let root_props = enclosing.get("properties").and_then(Value::as_object);
    let mut group_shapes: std::collections::BTreeMap<(Vec<String>, String), usize> =
        std::collections::BTreeMap::new();
    for branch in branches {
        if branch.get("type").and_then(Value::as_str) != Some("object") {
            continue;
        }
        let Some(required) = branch.get("required").and_then(Value::as_array) else {
            continue;
        };
        if required.is_empty() {
            continue;
        }
        let mut names: Vec<&str> = required.iter().filter_map(Value::as_str).collect();
        names.sort_unstable();
        names.dedup();
        if names.is_empty() {
            continue;
        }
        // Constraint signature over the branch's whole property map: the
        // SHARED required fields carry two normalizations for constraints
        // the containing root already implies for every root-valid
        // instance (review 5812238335): a vacuous `{}` entry constrains
        // nothing, and an entry identical to the root's own schema for
        // that field adds nothing the root has not already required. Both
        // normalize to absent so root-implied variants compare equal; any
        // other divergence keeps its verbatim shape and the branch stays
        // untouched (conservative pass-through on that bounded fail-open
        // remainder, disclosed in review 5811598796's reply — deeper
        // subset relations are a solver). Every OTHER local property
        // ships verbatim (review 5886022727): an optional pin
        // (`kind: {"const":"email"}` vs `{"const":"sms"}`) discriminates
        // the branches — each tagged instance matches exactly one — so
        // branches differing there must not compare equal, or this arm
        // declares them equivalent before the pairwise pin proof can run,
        // the flattening fallback keeps only one pin, and the other valid
        // variant is rejected with no note. Annotation-only divergence is
        // already stripped upstream, so verbatim here is
        // validation-relevant; grouped signatures stay deterministic
        // through the BTreeMap ordering.
        let signature = match branch.get("properties").and_then(Value::as_object) {
            Some(props) => {
                let mut shared = std::collections::BTreeMap::new();
                for (key, value) in props {
                    if names.contains(&key.as_str()) {
                        let vacuous = value.as_object().is_some_and(|entry| entry.is_empty());
                        let root_identical = root_props
                            .and_then(|rp| rp.get(key.as_str()))
                            .is_some_and(|root_entry| root_entry == value);
                        if !vacuous && !root_identical {
                            shared.insert(key.clone(), value.clone());
                        }
                    } else {
                        shared.insert(key.clone(), value.clone());
                    }
                }
                Value::Object(shared.into_iter().collect())
            }
            None => Value::Object(serde_json::Map::new()),
        };
        // The key IS the ordered-name vector: every spelling of an
        // encoded join has collided with some group — a raw separator
        // joins ["a\u{1}b"] and ["a", "b"] (round-16 review), and the
        // length-prefixed join still keyed ["a"] and ["b"] alike
        // (round-18 review: same-length different names read as one
        // shared group and steered a usable exactly-one union into the
        // flattening fallback, widening the language). A Vec<String> key
        // compares the names themselves — no encoding, no collisions,
        // and the R2 note names the real group.
        let group_key = (
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
            signature.to_string(),
        );
        *group_shapes.entry(group_key).or_default() += 1;
    }
    if let Some(((group, _), count)) = group_shapes.iter().find(|(_, count)| **count >= 2) {
        return Some(format!(
            "R2 {count} branches share the required group {group:?} at {path}"
        ));
    }
    // R3: a branch carrying a dead inner union cannot match. Named BEFORE
    // the pairwise admission arm: the witness guard (review 4574653781)
    // leaves every branch carrying nested composition unproven, so a dead
    // inner union would otherwise always be shadowed by the coarser R2
    // naming — the R3 recursion is the more specific diagnosis of the
    // same defect, and both rules flatten (this function only labels;
    // the production caller flattens whenever any rule fires).
    for (index, branch) in branches.iter().enumerate() {
        if let Some(inner) = walk.subtree_defect(branch, &format!("{path}.oneOf[{index}]")) {
            return Some(format!(
                "R3 branch {index} at {path} carries a dead inner union: {inner}"
            ));
        }
    }
    // R2 (pairwise admission, reviews 5812488975 and 5814012140): the
    // shared-group arm above only fires on signatures that normalize
    // equal. Two more registry forms slip past it while the union serves
    // no root-valid instance: a root STRICTLY STRONGER than both
    // branch-local shared-field entries (unequal signatures, both
    // implied), and two different surviving groups the enclosing root
    // already requires in full. Every ordered pair must therefore stay
    // discriminable by a bounded admission arm; the first unproven pair
    // takes the compatible flattening fallback.
    if let Some(reason) = unions_lack_pairwise_discrimination(branches, enclosing, path) {
        return Some(reason);
    }
    None
}

/// R2 trigger: an object branch with no surviving `required` group. The
/// group was the branch's only cross-branch discriminator; whatever
/// remains (an optional property map, any `minProperties` floor) admits a
/// common tail of the shared root's instances with every sibling
/// required-free branch. Floors are deliberately NOT consulted: they
/// cannot restore an erased group, and a floor's only sound role
/// (excluding `{}` for a never-required branch — review 5811366579
/// corrected the earlier reading that floor 1 admits the empty object; it
/// excludes it) still leaves the pair matching each other on every
/// shared-root-valid instance above the floors.
fn empty_matching_object_branch(branch: &Value) -> bool {
    branch.get("type").and_then(Value::as_str) == Some("object")
        && branch
            .get("required")
            .and_then(Value::as_array)
            .is_none_or(|required| required.is_empty())
}

/// Whether the schema's root is exactly a single `oneOf`/`anyOf` union whose
/// every branch declares `type: "object"` — the shape xAI documents as valid
/// for a parameters root ("A root `anyOf` or `oneOf` also works when every
/// branch is itself an object").
///
/// Any root whose composition is not a single documented-good union stays on
/// the protective flattening pass: sibling root `allOf`/`enum`/`not`, both
/// union keywords at once (the doc names one union, not an intersection), a
/// present-but-malformed (non-array) union value, an empty union,
/// a declared root `type` other than `"object"` (a non-object root cannot
/// satisfy an object branch, so the union would ship with no valid
/// instance — review 5886022727), and branches without an explicit object
/// `type` — xAI's own 400 message for
/// `apply_patch`'s bare required-groups called that union "an anyOf/oneOf
/// union with a non-object branch". Other root-level keywords (annotations,
/// `$defs`, `$ref`, `if`/`then`/`else`, …) are not root composition
/// operators: they ride along beside the union exactly as they rode the
/// flattening pass before.
fn root_union_is_all_object_branches(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if obj.contains_key("allOf") || obj.contains_key("enum") || obj.contains_key("not") {
        return false;
    }
    // The root's own declared `type` participates too (review 5886022727):
    // a declared non-object root cannot satisfy an object branch, so
    // pass-through would ship a root whose every instance fails. Absent
    // types stay eligible — the preserved branches force the effective
    // object shape — while an explicitly incompatible or malformed root
    // takes the compatibility fallback, which forces `type: "object"` and
    // merges the branch properties into a usable object.
    if obj
        .get("type")
        .is_some_and(|declared| declared.as_str() != Some("object"))
    {
        return false;
    }
    let mut unions = 0;
    for key in ["oneOf", "anyOf"] {
        let Some(branches) = obj.get(key).and_then(Value::as_array) else {
            if obj.contains_key(key) {
                // Present but not an array: the flattening pass removes the
                // malformed key instead of shipping it to the wire.
                return false;
            }
            continue;
        };
        if branches.is_empty() || branches.iter().any(|branch| !is_object_branch(branch)) {
            return false;
        }
        unions += 1;
    }
    unions == 1
}

fn is_object_branch(branch: &Value) -> bool {
    branch.get("type").and_then(Value::as_str) == Some("object")
}

/// Whether the shared normalization pass keeps every branch `required` of the
/// root union intact.
///
/// `prune_dangling_required` drops `required` entries the branch's own
/// `properties` does not declare, and `inject_properties_on_bare_objects`
/// gives a bare object branch an empty `properties` first — so a branch whose
/// group constraint is a bare `required` over the root's shared `properties`
/// reaches the wire constraint-free. In an exactly-one `oneOf`, identically
/// gutted branches accept the same instances, so the union admits no
/// instance at all; such a union must fall back to the flattening pass,
/// which re-derives the parameter-groups note from the pristine schema
/// before the prune runs.
fn union_branches_keep_required(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return true;
    };
    for key in ["oneOf", "anyOf"] {
        let branches_keep_required = obj
            .get(key)
            .and_then(Value::as_array)
            .map(|branches| {
                branches
                    .iter()
                    .all(|branch| !branch_required_would_be_pruned(branch))
            })
            // A present-but-malformed union value never reaches here (the
            // shape guard already routed it to the flattening pass).
            .unwrap_or(true);
        if !branches_keep_required {
            return false;
        }
    }
    true
}

/// Mirror `prune_dangling_required`: `true` when at least one `required`
/// entry of this schema node would be pruned because it is not a key of the
/// node's own `properties`.
fn branch_required_would_be_pruned(branch: &Value) -> bool {
    let Some(obj) = branch.as_object() else {
        return false;
    };
    let Some(required) = obj.get("required").and_then(Value::as_array) else {
        return false;
    };
    let known_keys: Vec<&String> = obj
        .get("properties")
        .and_then(Value::as_object)
        .map(|props| props.keys().collect())
        .unwrap_or_default();
    let known_keys: std::collections::HashSet<&str> =
        known_keys.into_iter().map(|known| known.as_str()).collect();
    required
        .iter()
        .any(|entry| !entry.as_str().is_some_and(|name| known_keys.contains(name)))
}

/// Sanitize a schema for OpenAI Responses function tools.
///
/// The Responses API requires the top-level `parameters` schema to be an object
/// and rejects top-level `oneOf` / `anyOf` / `allOf` / `enum` / `not`. Keep the
/// schema permissive rather than changing tool semantics: merge any root
/// alternative properties we can see, then remove the root-only composition
/// keywords while preserving nested schemas.
///
/// Returns a short description note when root composition constraints with
/// meaningful `required` groups are dropped.
pub fn sanitize_for_responses(schema: &mut Value) -> Option<String> {
    if !schema_within_structural_depth_limit(schema) {
        let note = schema
            .as_object()
            .and_then(root_composition_constraint_note);
        // The recursive cleanup cannot run here, but the root composition
        // strip this lane requires is shallow — apply it so an over-deep
        // tool does not ship a shape the endpoint rejects outright.
        strip_root_composition_shallow(schema);
        return note;
    }
    let constraint_note = schema
        .as_object()
        .and_then(root_composition_constraint_note);
    let dependent_note = drop_dependent_keywords(schema);

    sanitize(schema);

    if !schema.is_object() {
        *schema = Value::Object(Map::new());
    }

    let Some(obj) = schema.as_object_mut() else {
        return combine_constraint_notes(constraint_note, dependent_note);
    };

    merge_root_composition_properties(obj);
    obj.insert("type".into(), Value::String("object".to_string()));
    obj.remove("oneOf");
    obj.remove("anyOf");
    obj.remove("allOf");
    obj.remove("enum");
    obj.remove("not");
    ensure_properties_object(obj);
    // The map here is derived from the merged composition arms — the
    // schema's own post-collapse declaration — so it keeps local authority.
    prune_dangling_required(schema, &[], true);
    combine_constraint_notes(constraint_note, dependent_note)
}

/// Narrow the root-composition keywords the Anthropic Messages validator is
/// recorded rejecting, and leave every other keyword untouched.
///
/// The genuine Anthropic endpoint has returned HTTP 400 "input_schema does
/// not support oneOf, allOf, or anyOf at the top level" for tool schemas
/// carrying a root-level composition since at least 2025-07: commit
/// `f8e757322` quotes a live failure, CHANGELOG 0.9.0 records the same
/// rationale, and anthropics/claude-code#4886 / #30212 report the identical
/// server-side error. Unlike [`sanitize_for_responses`], this pass strips
/// only those three root keywords: root `enum`/`not`,
/// `dependentRequired`/`dependentSchemas`, and the declared root type ship
/// verbatim because no record rejects them. Root composition branch
/// properties are merged into the object and the dropped exactly-one /
/// at-least-one constraint is surfaced as a description note so the model
/// still knows which parameter groups apply. Every stripped composition is
/// surfaced: its specific required-group note when the branches carry two
/// or more labeled groups, otherwise the generic sentence — merged
/// properties or not (review 4539837534): a union of
/// `additionalProperties:false` branches whose properties merge into the
/// root accepts a mixture no original branch admits, so the model must
/// still be told the branch contract was relaxed. The notes aggregate
/// across all stripped keywords (review 5898539144): a first-match note
/// left a root stacking `oneOf` and `anyOf` advertising only the
/// exactly-one contract while the wire schema dropped both.
///
/// The shared [`sanitize`] normalization still applies first, so a root
/// nullable union can collapse (rewriting the root `type`), a bare object
/// gains `properties`, and dangling `required` entries are pruned — only
/// the composition-keyword scope is narrower than [`sanitize_for_responses`].
/// A root that is not a JSON object at all (malformed server or MCP output)
/// is replaced by an empty object exactly as in [`sanitize_for_responses`]:
/// the API defines `input_schema` as a JSON Schema object, and a declared
/// non-object schema such as a string-enum root still ships verbatim.
///
/// Returns the same style of description note as [`sanitize_for_responses`].
pub fn sanitize_for_anthropic_messages(schema: &mut Value) -> Option<String> {
    // The specific required-group sentences for the keywords that carry
    // two or more labeled groups, captured at entry exactly as the
    // first-match note read them; which keywords actually SURVIVE to be
    // stripped is decided after the shared normalization (a nullable-union
    // collapse can erase a composition entirely, and a composition that
    // never reaches the wire takes no note with it).
    let mut specific_notes: std::collections::HashMap<&'static str, String> =
        std::collections::HashMap::new();
    if let Some(obj) = schema.as_object() {
        for (key, prefix) in [
            ("oneOf", "Exactly one"),
            ("anyOf", "At least one"),
            ("allOf", "All"),
        ] {
            let Some(items) = obj.get(key).and_then(Value::as_array) else {
                continue;
            };
            let mut groups: Vec<String> = items.iter().filter_map(required_group_label).collect();
            groups.sort();
            groups.dedup();
            if groups.len() >= 2 {
                specific_notes.insert(
                    key,
                    format!(
                        "{prefix} of these parameter groups must be provided: {}.",
                        groups.join(" | ")
                    ),
                );
            }
        }
    }

    if !schema_within_structural_depth_limit(schema) {
        let notes: Vec<String> = ["oneOf", "anyOf", "allOf"]
            .iter()
            .filter(|key| schema.get(*key).is_some())
            .map(|key| {
                specific_notes
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| root_composition_generic_note(key).to_string())
            })
            .collect();
        // The endpoint rejects a root composition outright, so strip it on
        // the over-depth path too — the merge is shallow, and the note above
        // already reads the arms before they go.
        if strip_root_composition_shallow(schema)
            && let Some(obj) = schema.as_object_mut()
            && !obj.contains_key("type")
        {
            obj.insert("type".into(), Value::String("object".to_string()));
        }
        return (!notes.is_empty()).then(|| notes.join(" "));
    }

    sanitize(schema);

    if !schema.is_object() {
        *schema = Value::Object(Map::new());
    }

    let Some(obj) = schema.as_object_mut() else {
        return specific_notes.values().next().cloned();
    };

    let stripped_compositions: Vec<&'static str> = ["oneOf", "anyOf", "allOf"]
        .iter()
        .filter(|key| obj.contains_key(**key))
        .copied()
        .collect();
    merge_root_composition_properties(obj);
    obj.remove("oneOf");
    obj.remove("anyOf");
    obj.remove("allOf");
    if !stripped_compositions.is_empty() && !obj.contains_key("type") {
        obj.insert("type".into(), Value::String("object".to_string()));
    }
    // Same provenance as the strict flatten above: the merged map is the
    // schema's own declaration, so it keeps local authority.
    prune_dangling_required(schema, &[], true);
    // One note per STRIPPED root composition keyword, in the recorded
    // keyword order: the specific sentence when that keyword carried two or
    // more labeled groups, otherwise the generic sentence (review 4539837534
    // — merged properties do not compensate for the dropped composition, and
    // a property-less composition erases the argument contract outright).
    // Aggregating across ALL stripped keywords keeps the model informed of
    // every dropped constraint (review 5898539144: the pass strips all
    // three, but a first-match note advertised only the first).
    let notes: Vec<String> = stripped_compositions
        .iter()
        .map(|key| {
            specific_notes
                .get(key)
                .cloned()
                .unwrap_or_else(|| root_composition_generic_note(key).to_string())
        })
        .collect();
    if notes.is_empty() {
        None
    } else {
        Some(notes.join(" "))
    }
}

/// Collapse `{"anyOf":[X, {"type":"null"}]}` → `X ∪ {"nullable": true}`.
///
/// Same treatment for `oneOf`. Only collapses when exactly one non-null
/// member and exactly one null-type member are present.
fn collapse_nullable_unions(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    for key in ["anyOf", "oneOf"] {
        // The 1-null + 1-non-null shape is the only collapsible one, so test
        // it on the borrowed array and clone nothing until the merge needs
        // its own copy: the unconditional whole-array clone used to run on
        // every union node of every pass, and multi-branch unions — the
        // common shape — always paid it for nothing (round-13 review).
        let Some(arr) = obj.get(key).and_then(|v| v.as_array()) else {
            continue;
        };
        if arr.len() != 2 || arr.iter().filter(|branch| is_null_type(branch)).count() != 1 {
            continue;
        }
        let members: Vec<Value> = arr.clone();
        let (nulls, nons): (Vec<_>, Vec<_>) = members.into_iter().partition(is_null_type);
        if nulls.len() == 1 && nons.len() == 1 {
            // Only a bare null branch has an obvious nullable spelling. Extra
            // constraints on that branch would need their own intersection.
            if nulls[0].as_object().is_none_or(|branch| branch.len() != 1) {
                continue;
            }
            // `nullable` is only meaningful when it annotates a concrete
            // schema type. Collapsing `$ref | null` or another untyped branch
            // would manufacture an annotation-only schema and lose the
            // terminating union needed by MFJS reference validation.
            let has_concrete_non_null_type = nons[0]
                .as_object()
                .and_then(|branch| branch.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|schema_type| schema_type != "null");
            if !has_concrete_non_null_type {
                continue;
            }
            let mut outer = obj.clone();
            outer.remove(key);
            // These siblings constrain null or are forbidden union siblings
            // in the strict pipeline. Do not smuggle them into one branch
            // through an OpenAPI-style nullable marker.
            if outer.keys().any(|key| {
                matches!(
                    key.as_str(),
                    "default"
                        | "enum"
                        | "const"
                        | "$ref"
                        | "anyOf"
                        | "oneOf"
                        | "allOf"
                        | "not"
                        | "if"
                        | "then"
                        | "else"
                        | "dependentSchemas"
                )
            }) {
                continue;
            }
            let outer_declines_null = outer.get("nullable") == Some(&Value::Bool(false));
            // Whether the PARENT itself provably excludes null. A declared
            // `type` is NOT that test: the module reads `nullable: true` (and
            // a `null` member of a type array) as an ADDITIVE null marker —
            // `sanitize_for_kimi_parameters` reifies
            // `{"type": T, "nullable": true}` back into
            // `anyOf: [{...}, {"type": "null"}]` — so a parent declaring
            // either admits null and the union null arm is live there.
            // Dropping the arm on such a parent shipped a schema that rejects
            // instances the input accepted (round-19 review).
            let parent_excludes_null = schema_provably_excludes_null(&outer);
            let Some(non_null) = nons[0].as_object() else {
                continue;
            };
            let Some(mut merged) = merge_schema_intersection(outer, non_null) else {
                continue;
            };
            if parent_excludes_null {
                // A parent that provably excludes null makes the null arm
                // redundant: the exact intersection is just the non-null
                // schema. The surviving branch may still admit null on its
                // own (`{type: "string", nullable: true}`); that admission is
                // not provably dead under the parent reading, so decline
                // rather than narrow (round-19 review).
                if !schema_provably_excludes_null(non_null) {
                    continue;
                }
            } else {
                if outer_declines_null {
                    // The parent explicitly forbids null while a null branch
                    // survives the merge: the intersection is unsatisfiable,
                    // so decline instead of widening the parent back to
                    // nullable (review 6061318874).
                    continue;
                }
                // The parent admits null (`nullable: true`, a `null` member
                // of its type array, or no `type` at all), so the union null
                // arm must survive the collapse: the module's own carrier for
                // it is the additive marker.
                merged.insert("nullable".into(), Value::Bool(true));
            }
            *obj = merged;
        }
    }
}

/// Work ceiling for one merge. The enum arm charges each compared pair by
/// the operands' serialized size and the required arm charges per compared
/// name; the `properties` recursion does deep-compares and clones outside
/// that charge but stays bounded by its own node size and the 64-level
/// structural depth (round-10 review corrects the earlier "counted across
/// the whole recursion" wording). Hostile or merely oversized schemas
/// (uncapped on the shared registry lane) could previously spend unbounded
/// time in the enum intersection on every request build. Exceeding the
/// ceiling declines the merge — the original composition is preserved,
/// which is the merge's own fail-closed contract (review 6061318874).
const MFJS_MAX_MERGE_WORK: usize = 100_000;

/// Merge two schemas that constrain the same instance. Disjoint keywords
/// combine directly; collisions need a real intersection or the merge is
/// declined. Returning `None` leaves the original composition untouched.
///
/// Takes `outer` by value: the merge builds its result from the caller's
/// working copy in place, so a declined merge just drops the copy instead of
/// paying a second full deep clone of the node on every attempt (round-6
/// review).
fn merge_schema_intersection(
    outer: Map<String, Value>,
    inner: &Map<String, Value>,
) -> Option<Map<String, Value>> {
    let mut work = 0usize;
    merge_schema_intersection_bounded(outer, inner, &mut work)
}

fn merge_schema_intersection_bounded(
    outer: Map<String, Value>,
    inner: &Map<String, Value>,
    work: &mut usize,
) -> Option<Map<String, Value>> {
    // Declaring a new named property changes the domain of a constraining
    // additionalProperties keyword on either side. Merging different property
    // sets would therefore turn previously rejected keys into accepted ones.
    let outer_properties = schema_property_names(&outer);
    let inner_properties = schema_property_names(inner);
    let property_sets_differ = match (&outer_properties, &inner_properties) {
        (Some(outer), Some(inner)) => outer != inner,
        _ => true,
    };
    if property_sets_differ
        && (additional_properties_constrains(&outer) || additional_properties_constrains(inner))
    {
        return None;
    }

    // A `$ref` cannot be merged beside constraining keywords: the exact
    // intersection needs the reference target's constraints (unknown here),
    // and the plausible spelling — `type` beside `$ref` — is exactly the
    // sibling pair the MFJS ref-sibling whitelist rejects into a misleading
    // `InvalidReference`. Declining keeps the original composition, whose
    // union form is exactly representable (round-4 review). Annotations
    // beside the reference are the whitelist's own allowance.
    if (outer.contains_key("$ref") || inner.contains_key("$ref"))
        && outer
            .keys()
            .chain(inner.keys())
            .any(|key| !matches!(key.as_str(), "$ref" | "description"))
    {
        return None;
    }

    // `outer` is the caller's private working copy, so the merged result is
    // built in place — no second deep clone of the node per attempt, and the
    // colliding keyword's outer value is moved out of `merged` by `remove`
    // instead of cloned out by `get(.cloned())`: the allOf fold hands the
    // accumulator through every step, so a clone per keyword per step was
    // quadratic in fold length (round-15 review).
    // Null admission is a constraint, not an annotation: `nullable: true`
    // surviving from ONE side while the other provably excludes null would
    // admit a value the original conjunction rejected (round-16 review).
    // Snapshot both sides' null facts before `outer` is consumed — the
    // null-branch union collapse (`{X, {type: "null"}}`) is exempt through
    // the admits-by-type conjunct, because its `nullable: true` result is
    // the exact carrier of the union's own null branch.
    let outer_excludes_null = schema_provably_excludes_null(&outer);
    let outer_admits_null_by_type = schema_admits_null_by_type(&outer);
    let inner_excludes_null = schema_provably_excludes_null(inner);
    let inner_admits_null_by_type = schema_admits_null_by_type(inner);
    let mut merged = outer;
    for (key, inner_value) in inner {
        let Some(outer_value) = merged.remove(key) else {
            merged.insert(key.clone(), inner_value.clone());
            continue;
        };
        if schema_value_comparison(&outer_value, inner_value)? {
            merged.insert(key.clone(), outer_value);
            continue;
        }
        match key.as_str() {
            "type" => {
                let outer_type = outer_value.as_str()?;
                let inner_type = inner_value.as_str()?;
                merged.insert(
                    key.clone(),
                    Value::String(intersect_schema_types(outer_type, inner_type)?.to_string()),
                );
            }
            "enum" => {
                let outer_values = outer_value.as_array()?;
                let inner_values = inner_value.as_array()?;
                // The cap bounds element visits, not pair counts: each
                // charged pair comparison recursively walks both operands,
                // so compound members must charge by their serialized size
                // or ~100k pairs of large values cost ~10^10 element visits
                // on the byte-uncapped registry lane (round-6 review).
                // Sizes are computed once per element — O(document)
                // overall — and the pre-arm whole-array equality shortcut
                // above stays a single linear pass per key.
                let operand_size = |value: &Value| {
                    serde_json::to_vec(value)
                        .map(|encoded| encoded.len().max(1))
                        .unwrap_or(usize::MAX)
                };
                let outer_sizes: Vec<usize> = outer_values.iter().map(operand_size).collect();
                let inner_sizes: Vec<usize> = inner_values.iter().map(operand_size).collect();
                let mut intersection = Vec::new();
                for (outer_index, candidate) in outer_values.iter().enumerate() {
                    let mut matched = false;
                    for (inner_index, value) in inner_values.iter().enumerate() {
                        *work = work
                            .saturating_add(outer_sizes[outer_index].max(inner_sizes[inner_index]));
                        if *work > MFJS_MAX_MERGE_WORK {
                            return None;
                        }
                        if schema_value_comparison(value, candidate)? {
                            matched = true;
                            break;
                        }
                    }
                    if matched {
                        intersection.push(candidate.clone());
                    }
                }
                if intersection.is_empty() {
                    return None;
                }
                merged.insert(key.clone(), Value::Array(intersection));
            }
            "required" => {
                let outer_required = outer_value.as_array()?;
                let inner_required = inner_value.as_array()?;
                if !outer_required.iter().all(Value::is_string)
                    || !inner_required.iter().all(Value::is_string)
                {
                    return None;
                }
                // Membership goes through a set: a bare `contains` scan per
                // inner name is O(|outer| × |inner|) string compares with no
                // accounting, and the shared registry lane caps neither the
                // schema nor the names. Every inner name is charged to the
                // same work ceiling as the enum arm; tripping it declines the
                // merge exactly like the enum arm (round-4 review).
                let mut seen: std::collections::HashSet<&str> =
                    outer_required.iter().filter_map(Value::as_str).collect();
                let mut required = outer_required.clone();
                for name in inner_required {
                    *work = work.saturating_add(1);
                    if *work > MFJS_MAX_MERGE_WORK {
                        return None;
                    }
                    if let Some(name) = name.as_str()
                        && seen.insert(name)
                    {
                        required.push(Value::String(name.to_owned()));
                    }
                }
                merged.insert(key.clone(), Value::Array(required));
            }
            "properties" => {
                let inner_properties = inner_value.as_object()?;
                let Value::Object(mut properties) = outer_value else {
                    return None;
                };
                for (name, inner_schema) in inner_properties {
                    // Ownership instead of a clone per step, and each
                    // collision charges the shared work counter like the
                    // enum/required arms do — the fold's breadth
                    // (branches × colliding properties) becomes visible to
                    // the ceiling instead of escaping it (round-15 review).
                    let Some(outer_schema) = properties.remove(name) else {
                        properties.insert(name.clone(), inner_schema.clone());
                        continue;
                    };
                    *work = work.saturating_add(1);
                    if *work > MFJS_MAX_MERGE_WORK {
                        return None;
                    }
                    let intersected = if schema_value_comparison(&outer_schema, inner_schema)? {
                        inner_schema.clone()
                    } else {
                        match (outer_schema, inner_schema) {
                            (Value::Object(outer), Value::Object(inner)) => Value::Object(
                                merge_schema_intersection_bounded(outer, inner, work)?,
                            ),
                            _ => return None,
                        }
                    };
                    properties.insert(name.clone(), intersected);
                }
                merged.insert(key.clone(), Value::Object(properties));
            }
            "$defs" => {
                let outer_definitions = outer_value.as_object()?;
                let inner_definitions = inner_value.as_object()?;
                for (name, definition) in outer_definitions {
                    if let Some(inner) = inner_definitions.get(name)
                        && !schema_value_comparison(definition, inner)?
                    {
                        return None;
                    }
                }
                // The conflict scan borrows; the merge then extends the
                // caller's owned map in place instead of cloning the whole
                // accumulated `$defs` a second time per fold step (round-15
                // review).
                let Value::Object(mut definitions) = outer_value else {
                    return None;
                };
                for (name, definition) in inner_definitions {
                    definitions.insert(name.clone(), definition.clone());
                }
                merged.insert(key.clone(), Value::Object(definitions));
            }
            _ => return None,
        }
    }
    if merged.get("nullable") == Some(&Value::Bool(true))
        && !outer_admits_null_by_type
        && !inner_admits_null_by_type
        && (outer_excludes_null || inner_excludes_null)
    {
        merged.remove("nullable");
    }
    if !narrow_instance_data_to_intersected_type(&mut merged) {
        return None;
    }
    Some(merged)
}

/// Whether a merged side admits null through its `type` keyword: the exact
/// `"null"` spelling or a type array carrying a `"null"` member. Such a side
/// co-admits null regardless of any `nullable` flag.
fn schema_admits_null_by_type(schema: &Map<String, Value>) -> bool {
    match schema.get("type") {
        Some(Value::String(name)) => name == "null",
        Some(Value::Array(names)) => names.iter().any(|name| name.as_str() == Some("null")),
        _ => false,
    }
}

/// Whether a merged side provably excludes null: a concrete type (or type
/// array) with no null member and no `nullable: true` escape. An absent
/// `type` proves nothing either way.
fn schema_provably_excludes_null(schema: &Map<String, Value>) -> bool {
    if schema.get("nullable") == Some(&Value::Bool(true)) {
        return false;
    }
    match schema.get("type") {
        Some(Value::String(name)) => name != "null",
        Some(Value::Array(names)) => {
            !names.is_empty()
                && names
                    .iter()
                    .all(|name| name.as_str().is_some_and(|name| name != "null"))
        }
        _ => false,
    }
}

/// Narrow enum/const instance data to the intersected type. A `type` that
/// the intersection produced (for example `number` ∩ `integer` → `integer`)
/// must also constrain the surviving members: keeping a fractional enum
/// value beside an `integer` type yields a schema MFJS's value-type check
/// rejects even though the exact intersection is representable (review
/// 4689524156). An instance-data member the final type can never admit is
/// removed, under the schema's own integer ruling
/// ([`instance_data_is_type`]) so an integral f64 spelling such as `3.0`
/// survives the narrowing it would fail only under raw serde integrality.
/// Returns `false` when nothing survives — an emptied enum, or a
/// const incompatible with the final type — meaning no instance satisfies
/// the intersection and the merge must be declined.
fn narrow_instance_data_to_intersected_type(merged: &mut Map<String, Value>) -> bool {
    let Some(final_type) = merged
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return true;
    };
    if let Some(values) = merged.get("enum").and_then(Value::as_array).cloned() {
        let narrowed: Vec<Value> = values
            .into_iter()
            .filter(|value| instance_data_is_type(value, &final_type))
            .collect();
        if narrowed.is_empty() {
            return false;
        }
        merged.insert("enum".into(), Value::Array(narrowed));
    }
    if let Some(constant) = merged.get("const") {
        let constant = constant.clone();
        if !instance_data_is_type(&constant, &final_type) {
            return false;
        }
    }
    // A `default` the merged schema can never admit is a stranded hint:
    // the wire schema rejects exactly the value the model is steered
    // toward. Drop it like the incompatible enum members — the admitted
    // set is unchanged (annotations do not constrain), and the shipped
    // form stays self-consistent (round-16 review). The membership check
    // is three-valued: `schema_value_equal`'s unknown-as-different
    // fallback would drop a usable default on a representation mismatch
    // (`1` beside `enum:[1.0]` — JSON-equal, serde-distinct), so only a
    // PROVEN universal exclusion drops the hint and an undecidable
    // comparison keeps it (round-17 review).
    if let Some(default) = merged.get("default").cloned() {
        let type_admits = instance_data_is_type(&default, &final_type);
        let enum_excludes = merged
            .get("enum")
            .and_then(Value::as_array)
            .map(|values| {
                !values.is_empty()
                    && values
                        .iter()
                        .all(|value| schema_value_comparison(value, &default) == Some(false))
            })
            .unwrap_or(false);
        if !type_admits || enum_excludes {
            merged.remove("default");
        }
    }
    true
}

fn schema_property_names(schema: &Map<String, Value>) -> Option<std::collections::BTreeSet<&str>> {
    match schema.get("properties") {
        None => Some(std::collections::BTreeSet::new()),
        Some(Value::Object(properties)) => Some(properties.keys().map(String::as_str).collect()),
        Some(_) => None,
    }
}

fn additional_properties_constrains(schema: &Map<String, Value>) -> bool {
    match schema.get("additionalProperties") {
        None | Some(Value::Bool(true)) => false,
        Some(Value::Object(schema)) if schema.is_empty() => false,
        Some(_) => true,
    }
}

fn intersect_schema_types<'a>(outer: &'a str, inner: &'a str) -> Option<&'a str> {
    if outer == inner || (outer == "integer" && inner == "number") {
        Some(outer)
    } else if outer == "number" && inner == "integer" {
        Some(inner)
    } else {
        None
    }
}

fn is_null_type(v: &Value) -> bool {
    v.as_object()
        .and_then(|o| o.get("type"))
        .and_then(|t| t.as_str())
        == Some("null")
}

/// Bare `{"type": "object"}` (no `properties`, no `additionalProperties`)
/// → inject `"properties": {}` so DeepSeek's strict validator doesn't 400.
fn inject_properties_on_bare_objects(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    if obj.get("type").and_then(|t| t.as_str()) != Some("object") {
        return;
    }
    if obj.contains_key("properties") || obj.contains_key("additionalProperties") {
        return;
    }
    // A required-bearing bare object is always a composition branch on the
    // supported lanes (strict validation rejects compositions outright, so
    // the synthetic map buys nothing there), while persisting the map
    // poisons the pruning twice over: this pass's pruner would read it as a
    // local declaration and strip `required` entries that resolve against
    // the enclosing properties (review 5910284697), and later passes cannot
    // distinguish the synthetic map from a declared one — the branch would
    // re-prune into `{}` on the second sanitize. Skipped here, the branch
    // stays property-less and the pass stays idempotent.
    if obj.contains_key("required") {
        return;
    }
    // A composition-bearing bare object never reaches the strict-mode
    // validator this injection exists for (strict mode rejects root and
    // nested compositions outright), so the synthetic map buys nothing
    // there — while persisting it manufactures provenance the next
    // sanitize pass mistakes for a declared empty scope and re-prunes the
    // nested required-only branches (review thread on 5897819279: the
    // registry sanitize injects, then sanitize_for_responses sanitizes the
    // same schema again). Skipped here, the branch stays property-less,
    // the inherited-context rule keeps forwarding ancestor names, and the
    // pass is idempotent.
    if obj.contains_key("oneOf") || obj.contains_key("anyOf") || obj.contains_key("allOf") {
        return;
    }
    obj.insert("properties".into(), Value::Object(Map::new()));
}

/// Remove entries from `required` that aren't keys in `properties`.
///
/// An object with no local `properties` declaration at all (a required-only
/// composition branch) resolves names against `enclosing_properties` — the
/// same-instance property names declared by the enclosing object schema —
/// before a name is declared dangling. A local `properties` key, even empty,
/// keeps the strictly local resolution (the DeepSeek strict validator reads
/// required against the schema object it validates, so an injected empty
/// properties map must not silently adopt the enclosing names).
///
/// `declared_local` carries the PRE-injection declaration state: a
/// synthetic map that `inject_properties_on_bare_objects` added after that
/// capture is not the schema's own declaration, so a typed required-only
/// branch must still resolve against the enclosing names instead of being
/// pruned into an all-accepting `{type: "object"}` — both branches of a
/// oneOf would become identical and exactly-one semantics would admit
/// nothing (review 5910284697).
fn prune_dangling_required(
    schema: &mut Value,
    enclosing_properties: &[String],
    declared_local: bool,
) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    // Collect known property names first (immutable borrow), then prune.
    let local_keys: Vec<String> = obj
        .get("properties")
        .and_then(|v| v.as_object())
        .map(|props| props.keys().cloned().collect())
        .unwrap_or_default();
    // Set membership keeps the required prune linear in the schema size on
    // the shared (uncapped-by-bytes) registry lane instead of an
    // O(required × properties) scan per node (round-5 review).
    let known_keys: std::collections::HashSet<&str> =
        if obj.contains_key("properties") && declared_local {
            local_keys.iter().map(String::as_str).collect()
        } else {
            enclosing_properties.iter().map(String::as_str).collect()
        };
    let Some(required) = obj.get_mut("required").and_then(|v| v.as_array_mut()) else {
        return;
    };
    required.retain(|entry| entry.as_str().is_some_and(|k| known_keys.contains(k)));
    if required.is_empty() {
        obj.remove("required");
    }
}

/// Collapse a single-branch composition only when the branch and every
/// sibling can be represented by their exact intersection.
fn collapse_single_element_unions(schema: &mut Value) {
    let Some(obj) = schema.as_object_mut() else {
        return;
    };
    for key in ["oneOf", "allOf", "anyOf"] {
        if obj.contains_key("default") {
            continue;
        }
        let single = match obj.get(key).and_then(|v| v.as_array()) {
            Some(arr) if arr.len() == 1 => arr[0].clone(),
            _ => continue,
        };
        let Some(inner) = single.as_object() else {
            continue;
        };
        let mut outer = obj.clone();
        outer.remove(key);
        // An outer with no remaining keywords contributes nothing, so the
        // exact intersection is the branch itself — the property-set guard
        // below has nothing to protect (a root `anyOf:[object]` must
        // collapse onto its branch rather than be dropped as root
        // composition, review 4689524141).
        if outer.is_empty() {
            *obj = inner.clone();
            continue;
        }
        if let Some(merged) = merge_schema_intersection(outer, inner) {
            *obj = merged;
        }
    }
}

fn ensure_properties_object(obj: &mut Map<String, Value>) -> &mut Map<String, Value> {
    let needs_replacement = !matches!(obj.get("properties"), Some(Value::Object(_)));
    if needs_replacement {
        obj.insert("properties".into(), Value::Object(Map::new()));
    }
    obj.get_mut("properties")
        .and_then(Value::as_object_mut)
        .expect("properties was just ensured as object")
}

fn merge_root_composition_properties(obj: &mut Map<String, Value>) {
    let mut merged = Map::new();
    for key in ["oneOf", "anyOf", "allOf"] {
        let Some(items) = obj.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(properties) = item.get("properties").and_then(Value::as_object) else {
                continue;
            };
            for (name, schema) in properties {
                merged.entry(name.clone()).or_insert_with(|| schema.clone());
            }
        }
    }

    if merged.is_empty() {
        return;
    }

    let properties = ensure_properties_object(obj);
    for (name, schema) in merged {
        properties.entry(name).or_insert(schema);
    }
}

/// Apply only the ROOT-level composition strip a provider requires, without
/// recursing. Used on the over-depth path, where the recursive cleanup
/// cannot run: shipping a root composition the endpoint rejects fails the
/// WHOLE request, so an over-deep tool used to be the one shape that turned
/// a per-tool problem into a request-fatal one while the returned note still
/// claimed the keyword "was removed".
///
/// `merge_root_composition_properties` is shallow — it reads the root arms'
/// own `properties` maps and clones those entries — so it is safe at any
/// depth. Returns whether anything was stripped.
fn strip_root_composition_shallow(schema: &mut Value) -> bool {
    let Some(obj) = schema.as_object_mut() else {
        return false;
    };
    if !["oneOf", "anyOf", "allOf"]
        .iter()
        .any(|key| obj.contains_key(*key))
    {
        return false;
    }
    merge_root_composition_properties(obj);
    obj.remove("oneOf");
    obj.remove("anyOf");
    obj.remove("allOf");
    true
}

fn root_composition_constraint_note(obj: &Map<String, Value>) -> Option<String> {
    // Aggregate the required-group note for EVERY root composition keyword,
    // in the recorded keyword order: this pass strips all three keywords
    // but a first-match note left the model ignorant of every dropped
    // constraint after the first (review 5898539144 — a root stacking
    // `oneOf` and `anyOf` advertised only the exactly-one contract on the
    // wire).
    let mut notes: Vec<String> = Vec::new();
    for (key, prefix) in [
        ("oneOf", "Exactly one"),
        ("anyOf", "At least one"),
        ("allOf", "All"),
    ] {
        let Some(items) = obj.get(key).and_then(Value::as_array) else {
            continue;
        };
        // A union alternative that admits the empty instance keeps omission
        // legal on the flattened wire schema, so a "must" hint would walk
        // the model onto a path the schema does not require (review
        // 4604994801: the unconstrained `{type:"object"}` alternative
        // accepts `{}` while the note claimed a group must be provided).
        // allOf keeps the strong wording — every branch constrains the
        // same instance, so each surviving group genuinely is required.
        let optional = key != "allOf" && items.iter().any(alternative_admits_omission);
        let mut groups: Vec<String> = items.iter().filter_map(required_group_label).collect();
        groups.sort();
        groups.dedup();
        // Every dropped group must be disclosed, including a single one:
        // with one distinct label the flatten still relaxed the original
        // constraint (e.g. only one of two branches required it), and
        // suppressing the note there used to hide the loosening entirely.
        if !groups.is_empty() {
            let verb = if optional { "may be" } else { "must be" };
            notes.push(format!(
                "{prefix} of these parameter groups {verb} provided: {}.",
                groups.join(" | ")
            ));
        }
    }
    if notes.is_empty() {
        None
    } else {
        Some(notes.join(" "))
    }
}

/// The generic sentence for one stripped root composition keyword: the
/// model-facing compensation for a composition whose branches carry no
/// labeled required groups (review 4539837534).
fn root_composition_generic_note(key: &str) -> &'static str {
    match key {
        "oneOf" => {
            "Exactly one of the original argument alternatives must be provided (top-level `oneOf` is not supported by this API and was removed)."
        }
        "anyOf" => {
            "At least one of the original argument alternatives must be provided (top-level `anyOf` is not supported by this API and was removed)."
        }
        _ => {
            "All of the original argument alternatives must be satisfied (top-level `allOf` is not supported by this API and was removed)."
        }
    }
}

/// Whether one composition alternative admits an instance carrying no
/// group at all: an object-typed (or type-unconstrained) alternative with
/// no surviving `required` accepts `{}` itself. A scalar-typed
/// alternative or a `false` schema admits no empty instance and keeps the
/// strong wording.
fn alternative_admits_omission(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return item == &Value::Bool(true);
    };
    // Omission-admission is only provable for the plain typed/required-less
    // shapes below. A typeless branch carrying its own composition or pin
    // (`not:{}`, `enum:[…]`, `const:…`, a nested `anyOf`) may admit nothing
    // at all — `{"oneOf":[{"required":["x"]},{"not":{}}]}` must keep the
    // strong "must be provided" wording, not the weaker "may be" (round-16
    // review).
    if obj.keys().any(|key| {
        matches!(
            key.as_str(),
            "not" | "enum" | "const" | "anyOf" | "oneOf" | "allOf" | "if"
        )
    }) {
        return false;
    }
    obj.get("type").is_none_or(|declared| declared == "object")
        && obj
            .get("required")
            .and_then(Value::as_array)
            .is_none_or(|required| required.is_empty())
}

/// Strip `dependentSchemas` / `dependentRequired` for the compatibility
/// providers whose existing contract explicitly permits that relaxation.
/// Moonshot does not call this helper: conditional requirements are real
/// constraints and its strict pipeline rejects them instead.
fn drop_dependent_keywords(schema: &mut Value) -> Option<String> {
    strip_dependent_keywords(schema).then(|| {
        "This provider cannot express conditional requirements from the original schema. \
         Honor any such requirements documented by the tool when calling it."
            .to_string()
    })
}

fn combine_constraint_notes(first: Option<String>, second: Option<String>) -> Option<String> {
    match (first, second) {
        (Some(first), Some(second)) => Some(format!("{first} {second}")),
        (Some(note), None) | (None, Some(note)) => Some(note),
        (None, None) => None,
    }
}

fn strip_dependent_keywords(schema: &mut Value) -> bool {
    match schema {
        Value::Object(obj) => {
            let mut dropped = obj.remove("dependentRequired").is_some();
            dropped |= obj.remove("dependentSchemas").is_some();
            for (key, value) in obj.iter_mut() {
                match key.as_str() {
                    // Instance data, not schema (see `sanitize_in_instance`).
                    // `examples` joins the arm: a dependent keyword inside an
                    // example used to be deleted and emit the provider's
                    // conditional-requirements note for a schema that never
                    // had one (round-13 review).
                    "default" | "enum" | "const" | "examples" => {}
                    // A name→schema map: walk each VALUE as a schema node so
                    // a dependent keyword under a property literally named
                    // `default` is still stripped, and a property named
                    // `dependentRequired`/`dependentSchemas` is treated as a
                    // field name instead of being deleted from the map
                    // (round-10 review). `dependencies` joins the arm: its
                    // draft-07 entries are keyed by property names, and the
                    // generic walk used to treat the MAP itself as a schema
                    // node — deleting an entry literally named
                    // `dependentSchemas` whole (a property name, not the
                    // keyword) while missing the nested strip under entries
                    // keyed `default`/`enum`/`const`/`examples`. Array-form
                    // values are property-NAME lists and strip nothing.
                    "properties" | "patternProperties" | "$defs" | "definitions"
                    | "dependencies" => {
                        if let Some(name_map) = value.as_object_mut() {
                            for (_name, prop_schema) in name_map.iter_mut() {
                                dropped |= strip_dependent_keywords(prop_schema);
                            }
                        } else {
                            dropped |= strip_dependent_keywords(value);
                        }
                    }
                    _ => dropped |= strip_dependent_keywords(value),
                }
            }
            dropped
        }
        Value::Array(items) => {
            let mut dropped = false;
            for item in items {
                dropped |= strip_dependent_keywords(item);
            }
            dropped
        }
        _ => false,
    }
}

fn required_group_label(item: &Value) -> Option<String> {
    let mut names: Vec<String> = item
        .get("required")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(|name| format!("`{name}`"))
        .collect();
    if names.is_empty() {
        None
    } else {
        names.sort();
        names.dedup();
        Some(names.join(" + "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_tool(name: &str, input_schema: Value) -> Tool {
        Tool {
            tool_type: None,
            name: name.to_string(),
            description: name.to_string(),
            input_schema,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }
    }

    #[test]
    fn collapses_nullable_anyof() {
        let mut schema = json!({
            "anyOf": [
                {"type": "string"},
                {"type": "null"}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(schema["type"], "string");
        assert_eq!(schema["nullable"], true);
        assert!(schema.get("anyOf").is_none());
    }

    #[test]
    fn collapses_nullable_oneof() {
        let mut schema = json!({
            "oneOf": [
                {"type": "null"},
                {"type": "integer", "minimum": 0}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["minimum"], 0);
        assert_eq!(schema["nullable"], true);
    }

    #[test]
    fn preserves_non_null_anyof() {
        let original = json!({
            "anyOf": [
                {"type": "string"},
                {"type": "integer"}
            ]
        });
        let mut schema = original.clone();
        sanitize(&mut schema);
        // Multi-typed anyOf should collapse to single element after
        // recursive walk — but here neither is null so the collapse
        // doesn't trigger. The anyOf array itself remains.
        assert_eq!(
            schema["anyOf"], original["anyOf"],
            "the surviving union is carried verbatim, not just present"
        );
    }

    #[test]
    fn injects_properties_on_bare_object() {
        let mut schema = json!({"type": "object"});
        sanitize(&mut schema);
        assert!(schema.get("properties").is_some());
        assert_eq!(schema["properties"], json!({}));
    }

    #[test]
    fn does_not_inject_properties_when_present() {
        let mut schema = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}}
        });
        let expected = schema.clone();
        sanitize(&mut schema);
        assert_eq!(schema, expected);
    }

    #[test]
    fn prunes_dangling_required() {
        let mut schema = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name", "email"]
        });
        sanitize(&mut schema);
        let required = schema["required"].as_array().unwrap();
        assert_eq!(required.len(), 1);
        assert_eq!(required[0], "name");
    }

    #[test]
    fn removes_required_when_all_pruned() {
        let mut schema = json!({
            "type": "object",
            "properties": {},
            "required": ["ghost"]
        });
        sanitize(&mut schema);
        assert!(schema.get("required").is_none());
    }

    #[test]
    fn required_only_composition_branches_resolve_against_the_enclosing_properties() {
        // `required` inside a composition branch refers to the SAME instance
        // the enclosing schema validates, so a required-only branch
        // (`{required: ["patch"]}` with the field declared in the enclosing
        // `properties`) is not dangling: pruning it would leave `oneOf:
        // [{}, {}, {}]`, whose every branch matches every instance — under
        // exactly-one semantics that contract admits no instance at all
        // (review 5885719142: the registry handed exactly that shape for
        // the builtin apply_patch tool, and the verbatim Messages lanes
        // forwarded it).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string"},
                "replace": {"type": "array"}
            },
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["replace"]}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["oneOf"],
            json!([{"required": ["patch"]}, {"required": ["replace"]}]),
            "required-only branches must keep their enclosing-resolvable names"
        );
    }

    #[test]
    fn genuinely_dangling_branch_required_still_prunes_against_the_enclosing_properties() {
        // The fallback resolves names only against what the enclosing
        // schema actually declares: a branch requiring a name that exists
        // nowhere stays dangling and is pruned, keeping the DeepSeek
        // strict-validator workaround intact.
        let mut schema = json!({
            "type": "object",
            "properties": {"patch": {"type": "string"}},
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["ghost"]}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["oneOf"],
            json!([{"required": ["patch"]}, {}]),
            "an enclosing-unresolvable branch name must still prune"
        );
    }

    #[test]
    fn nested_instance_scopes_do_not_inherit_the_enclosing_required_context() {
        // `properties.*` and `items` validate DIFFERENT instances: a
        // required-only branch inside them must not resolve against the
        // outer object's property names, or a genuinely dangling nested
        // name would survive on the strength of an unrelated sibling.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string"},
                "handler": {
                    "type": "object",
                    "properties": {"kind": {"type": "string"}},
                    "oneOf": [
                        {"required": ["ghost"]},
                        {"type": "string"}
                    ]
                }
            }
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["properties"]["handler"]["oneOf"],
            json!([{}, {"type": "string"}]),
            "a nested instance scope resets the property context"
        );
    }

    #[test]
    fn inherited_property_names_flow_through_nested_same_instance_composition() {
        // A composition branch with no local `properties` introduces no
        // property scope of its own: the ancestor's declared names must
        // reach compositions nested inside it, or a bare
        // `{oneOf: [...]}` intermediate branch prunes its inner
        // required-only branches into `{}` — the inner union becomes
        // unsatisfiable and the sibling non-object branch is incompatible
        // with the object root, so no argument stays valid (review
        // 5896057559). `{"a":"x"}` is valid before sanitization and the
        // schema must keep admitting it.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "oneOf": [
                        {"required": ["a"]},
                        {"required": ["b"]}
                    ]
                },
                {"type": "string"}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["oneOf"][0]["oneOf"],
            json!([{"required": ["a"]}, {"required": ["b"]}]),
            "the nested required-only branches must resolve against the root properties: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the sanitized schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "the object form must stay valid after sanitization: {schema}"
        );
    }

    #[test]
    fn injected_compatibility_map_is_not_a_declared_property_scope() {
        // `inject_properties_on_bare_objects` inserts a synthetic empty
        // `properties` map on a bare typed object BEFORE the context is
        // derived, so an intermediate `{type: "object", oneOf: [...]}`
        // branch carries Some(empty) even though the schema declared
        // nothing locally: reading that map as a declaration discarded the
        // inherited names and the inner required-only branches pruned into
        // `{}` — the inner union became unsatisfiable and the sibling
        // non-object branch is incompatible with the object root (review
        // 5897491074). `{"a":"x"}` is valid before sanitization and must
        // stay valid after.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "oneOf": [
                        {"required": ["a"]},
                        {"required": ["b"]}
                    ]
                },
                {"type": "string"}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["oneOf"][0]["oneOf"],
            json!([{"required": ["a"]}, {"required": ["b"]}]),
            "the typed-object intermediate must forward the inherited names: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the sanitized schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "the object form must stay valid after sanitization: {schema}"
        );
    }

    #[test]
    fn sanitize_is_idempotent_for_typed_composition_intermediates() {
        // The registry sanitizes first, and `sanitize_for_responses`
        // sanitizes the same schema again: a synthetic compatibility map
        // injected on pass one must not read as a declaration on pass two,
        // or the typed-composition intermediate re-prunes its nested
        // required-only branches on the second pass (review 5897819279).
        // Composition-bearing bare typed objects now receive no synthetic
        // map at all — the strict validator the injection exists for
        // rejects compositions outright — so the pass is idempotent and
        // the inherited context survives.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "oneOf": [
                        {"required": ["a"]},
                        {"required": ["b"]}
                    ]
                },
                {"type": "string"}
            ]
        });
        sanitize(&mut schema);
        let once = schema.clone();
        sanitize(&mut schema);
        assert_eq!(
            schema, once,
            "a second sanitize pass must be a no-op here: {schema}"
        );
        assert!(
            !schema["oneOf"][0]
                .as_object()
                .expect("object branch")
                .contains_key("properties"),
            "the composition-bearing bare typed branch must not gain a synthetic map: {schema}"
        );
        assert_eq!(
            schema["oneOf"][0]["oneOf"],
            json!([{"required": ["a"]}, {"required": ["b"]}]),
            "the nested required-only branches must survive both passes: {schema}"
        );
    }

    #[test]
    fn typed_required_only_union_branches_keep_their_declared_contract() {
        // A typed required-only branch (`{type: "object", required: ["a"]}`)
        // under a root that declares `a` and `b` admits an a-only object.
        // The bare-object injection used to add a synthetic empty
        // `properties` map BEFORE the pruner ran, the pruner read that map
        // as the branch's own declaration, and both branches pruned into
        // identical all-accepting `{type: "object"}` schemas — under
        // exactly-one semantics the union then admits nothing at all
        // (review 5910284697). The pre-injection declaration distinction
        // must survive the pruning, the branch must not gain a synthetic
        // map, and the pass must stay idempotent.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {"type": "object", "required": ["a"]},
                {"type": "object", "required": ["b"]}
            ]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["oneOf"],
            json!([
                {"type": "object", "required": ["a"]},
                {"type": "object", "required": ["b"]}
            ]),
            "typed required-only branches must keep their required groups: {schema}"
        );
        let once = schema.clone();
        sanitize(&mut schema);
        assert_eq!(
            schema, once,
            "a second sanitize pass must be a no-op: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the sanitized union must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "the a-only form must stay valid after sanitization: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({"a": "x", "b": "y"})),
            "an object satisfying both branches must stay rejected: {schema}"
        );
    }

    #[test]
    fn dependent_schemas_resolve_against_the_same_instance_properties() {
        // Draft 2020-12: each dependentSchemas value applies to the SAME
        // instance as the object schema holding it, so a dependency naming
        // only fields declared at that scope — `{required: ["confirm"]}`
        // against the root `properties` — keeps its entries. The traversal
        // used to reset the context at `dependentSchemas` and again at its
        // name map, pruning the dependency into an all-accepting `{}` and
        // letting a `mode`-only argument ship without the advertised
        // confirmation (review 5910284697).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string"},
                "confirm": {"type": "boolean"}
            },
            "dependentSchemas": {
                "mode": {"required": ["confirm"]}
            }
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["dependentSchemas"]["mode"],
            json!({"required": ["confirm"]}),
            "the dependency must keep its root-declared required entry: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the sanitized schema must compile");
        assert!(
            !validator.is_valid(&json!({"mode": "x"})),
            "a mode-only argument must be rejected by the kept dependency: {schema}"
        );
        assert!(
            validator.is_valid(&json!({"mode": "x", "confirm": true})),
            "the confirmed form must stay valid: {schema}"
        );
        assert!(
            validator.is_valid(&json!({"confirm": true})),
            "the dependency must stay inactive without its trigger key: {schema}"
        );
    }

    #[test]
    fn keyword_named_property_schemas_are_walked_as_schemas_not_keyword_payloads() {
        // Review 5986025535: a property literally named `dependentSchemas`
        // is a NAME in the properties map, not the keyword. The generic walk
        // dispatched the name as the keyword, treated the property's schema
        // as a dependency map, walked the enum literal inside as schemas,
        // and pruned the literal object's `required` into an all-accepting
        // `{}` — the advertised enum changed from `[{"required": ["x"]}]`
        // to `[{}]`, so the original argument stopped validating while `{}`
        // started. The map keys must never be dispatched as keywords; each
        // property schema is a schema node in its own right.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "dependentSchemas": {"enum": [{"required": ["x"]}]}
            }
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["properties"]["dependentSchemas"]["enum"],
            json!([{"required": ["x"]}]),
            "the enum literal under a keyword-shaped property name must stay verbatim: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the sanitized schema must compile");
        assert!(
            validator.is_valid(&json!({"dependentSchemas": {"required": ["x"]}})),
            "the original enum-admitted argument must stay valid: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({"dependentSchemas": {}})),
            "the corrupted-admission value must stay rejected: {schema}"
        );
    }

    #[test]
    fn object_valued_enum_entries_are_instance_data_and_stay_verbatim() {
        // Review 5911391551: each enum entry is a literal argument value,
        // not a subschema — a schema-shaped entry (`enum:
        // [{"required": ["x"]}]` beside a property literally named
        // `required`) must reach the wire byte-for-byte. The generic
        // recursion used to normalize the literal object, pruning its
        // `required` into an all-accepting `{}` and excluding the exact
        // argument the original contract admitted. The same holds for a
        // schema-shaped `const`.
        let mut enum_schema = json!({
            "type": "object",
            "properties": {
                "required": {"type": "array", "items": {"type": "string"}}
            },
            "enum": [{"required": ["x"]}]
        });
        sanitize(&mut enum_schema);
        assert_eq!(
            enum_schema["enum"],
            json!([{"required": ["x"]}]),
            "the enum entry is instance data and must stay verbatim: {enum_schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&enum_schema)
            .expect("the sanitized schema must compile");
        assert!(
            validator.is_valid(&json!({"required": ["x"]})),
            "the original enum-admitted argument must stay valid: {enum_schema}"
        );

        // The const value is instance data under the same rule: a
        // schema-shaped const must not be normalized either.
        let mut const_schema = json!({
            "type": "object",
            "properties": {
                "required": {"type": "array", "items": {"type": "string"}}
            },
            "const": {"required": ["x"], "mode": "fast"}
        });
        sanitize(&mut const_schema);
        assert_eq!(
            const_schema["const"],
            json!({"required": ["x"], "mode": "fast"}),
            "the const value is instance data and must stay verbatim: {const_schema}"
        );
    }

    #[test]
    fn nullable_union_with_same_instance_composition_sibling_does_not_collapse() {
        let mut schema = json!({
            "anyOf": [
                {"type": "object", "properties": {}},
                {"type": "null"}
            ],
            "oneOf": [
                {"required": ["a"]},
                {"type": "string"}
            ]
        });

        sanitize(&mut schema);

        assert!(schema["anyOf"].is_array());
        assert!(schema.get("nullable").is_none());
    }

    #[test]
    fn nullable_parent_type_and_non_null_siblings_keep_and_semantics() {
        let mut schema = json!({
            "type": "string",
            "minLength": 2,
            "anyOf": [
                {"type": "string", "maxLength": 4},
                {"type": "null"}
            ]
        });

        sanitize(&mut schema);

        assert_eq!(schema["type"], "string");
        assert_eq!(schema["minLength"], 2);
        assert_eq!(schema["maxLength"], 4);
        assert!(schema.get("nullable").is_none());
        assert!(schema.get("anyOf").is_none());
    }

    #[test]
    fn single_branch_union_intersects_conflicting_enum_siblings() {
        let mut schema = json!({
            "type": "string",
            "enum": ["a", "b"],
            "anyOf": [{"type": "string", "enum": ["b", "c"], "minLength": 1}]
        });

        sanitize(&mut schema);

        assert_eq!(schema["enum"], json!(["b"]));
        assert_eq!(schema["minLength"], 1);
        assert!(schema.get("anyOf").is_none());
    }

    #[test]
    fn numeric_type_intersection_narrows_enum_members_to_the_result_type() {
        // Review 4689524156: `number` ∩ `integer` is `integer`, so the
        // surviving enum must drop fractional members instead of shipping a
        // schema the MFJS value-type check rejects wholesale.
        let mut schema = json!({
            "type": "number",
            "enum": [0.5, 1, 2],
            "anyOf": [{"type": "integer"}]
        });

        sanitize(&mut schema);

        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["enum"], json!([1, 2]));
        assert!(schema.get("anyOf").is_none());
    }

    #[test]
    fn numeric_type_intersection_declines_when_no_enum_member_survives() {
        let mut schema = json!({
            "type": "number",
            "enum": [0.5],
            "anyOf": [{"type": "integer"}]
        });
        let original = schema.clone();

        sanitize(&mut schema);

        assert_eq!(schema, original, "an unsatisfiable intersection declines");
    }

    #[test]
    fn type_narrowing_preserves_integral_float_enum_members() {
        // Round-4 review: the narrowing test must agree with the module's own
        // MFJS integer ruling (`mfjs_integer_value`), under which an f64
        // spelling with a zero fractional part IS an integral value. Raw
        // serde integrality used to drop `3.0` and silently shrink the
        // admitted contract to `[4]`, while a fractional member still goes.
        let mut schema = json!({
            "type": "number",
            "enum": [3.0, 4, 0.5],
            "anyOf": [{"type": "integer"}]
        });

        sanitize(&mut schema);

        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["enum"], json!([3.0, 4]));
        assert!(schema.get("anyOf").is_none());
    }

    #[test]
    fn type_narrowing_preserves_an_integral_float_const() {
        let mut schema = json!({
            "type": "number",
            "const": 3.0,
            "anyOf": [{"type": "integer"}]
        });

        sanitize(&mut schema);

        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["const"], json!(3.0));
        assert!(schema.get("anyOf").is_none());
    }

    #[test]
    fn type_narrowing_follows_the_safe_integer_window_exactly() {
        // The narrowing ruling must stay aligned with `mfjs_integer_value`:
        // a negative f64 at the -(2^53-1) floor is an admitted integral
        // value, while a u64-spelled value one past the window fails the
        // same ruling the MFJS enum check applies and is dropped instead of
        // shipping a schema validation rejects wholesale.
        let mut schema = json!({
            "type": "number",
            "enum": [-9_007_199_254_740_991.0, 9_007_199_254_740_993u64, 0.5],
            "anyOf": [{"type": "integer"}]
        });

        sanitize(&mut schema);

        assert_eq!(schema["type"], "integer");
        assert_eq!(schema["enum"], json!([-9_007_199_254_740_991.0]));
    }

    #[test]
    fn merge_declines_unknown_large_number_equality_without_deleting_enum_values() {
        let integer = json!(9_007_199_254_740_994_i64);
        let float = json!(9_007_199_254_740_994.0);
        assert_eq!(
            schema_number_equal(integer.as_number().unwrap(), float.as_number().unwrap()),
            None
        );
        assert_eq!(
            schema_value_comparison(&json!([integer.clone()]), &json!([float.clone()])),
            None
        );

        let mut schema = json!({
            "type": "number",
            "enum": [integer, 1],
            "anyOf": [{
                "type": "number",
                "enum": [float, 1.0]
            }]
        });
        let original = schema.clone();

        sanitize(&mut schema);

        assert_eq!(
            schema, original,
            "unknown numeric equality must preserve the union and every enum literal"
        );
    }

    #[test]
    fn required_merge_unions_deduplicated_names_in_order() {
        let merge = |outer: Value, inner: Value| {
            merge_schema_intersection(
                outer.as_object().cloned().unwrap(),
                &inner.as_object().cloned().unwrap(),
            )
        };
        let merged = merge(
            json!({"type": "object", "required": ["b", "a"]}),
            json!({"type": "object", "required": ["a", "c", "a"]}),
        )
        .expect("a required-vs-required merge is an exact intersection");

        assert_eq!(
            merged.get("required"),
            Some(&json!(["b", "a", "c"])),
            "outer order stands, unseen inner names append in order"
        );
    }

    #[test]
    fn required_merge_completes_fifty_thousand_names_under_the_cap() {
        // Round-4 review: the `required` arm's bare `contains` scan was
        // O(|outer| × |inner|) string compares with no work accounting —
        // ≈1.25e9 compares on this shape, uncapped on the shared registry
        // lane. With the set-backed scan and the per-name charge the merge
        // completes into the exact union.
        let inner_names: Vec<Value> = (0..50_000)
            .map(|index| Value::String(format!("private-field-{index}")))
            .collect();
        let merged = merge_schema_intersection(
            json!({"type": "object", "required": ["private-field-anchor"]})
                .as_object()
                .cloned()
                .unwrap(),
            &json!({"type": "object", "required": inner_names})
                .as_object()
                .cloned()
                .unwrap(),
        )
        .expect("50_000 charged name comparisons sit under the cap");

        let required = merged.get("required").and_then(Value::as_array).unwrap();
        assert_eq!(required.len(), 50_001);
        assert_eq!(required[0], json!("private-field-anchor"));
    }

    #[test]
    fn required_merge_declines_when_charged_work_exceeds_the_cap() {
        // The band pin for the required arm's work ceiling, mirroring the
        // enum-merge band pattern: 100_001 charged inner names — one past
        // MFJS_MAX_MERGE_WORK — must decline the merge (returning `None`
        // preserves the original composition, the merge's fail-closed
        // contract), and loosening the cap would complete this merge and
        // flip the assertion.
        let inner_names: Vec<Value> = (0..100_001)
            .map(|index| Value::String(format!("private-field-{index}")))
            .collect();
        let merged = merge_schema_intersection(
            json!({"type": "object", "required": ["private-field-anchor"]})
                .as_object()
                .cloned()
                .unwrap(),
            &json!({"type": "object", "required": inner_names})
                .as_object()
                .cloned()
                .unwrap(),
        );

        assert!(
            merged.is_none(),
            "over-cap required merge work must decline instead of scanning"
        );
    }

    #[test]
    fn merge_declines_rather_than_placing_a_ref_beside_constraining_keywords() {
        // Round-4 review: merging a `$ref` with a constraining keyword would
        // manufacture a schema the MFJS ref-sibling whitelist rejects (a
        // misleading `InvalidReference` for a resolvable reference). The
        // merge declines so the original union form survives; annotations
        // beside the reference stay mergeable.
        let merged = merge_schema_intersection(
            json!({"type": "object"}).as_object().cloned().unwrap(),
            &json!({"$ref": "#/$defs/A"}).as_object().cloned().unwrap(),
        );
        assert!(merged.is_none(), "type beside $ref is not mergeable");

        let annotated = merge_schema_intersection(
            json!({"description": "payload"})
                .as_object()
                .cloned()
                .unwrap(),
            &json!({"$ref": "#/$defs/A"}).as_object().cloned().unwrap(),
        )
        .expect("an annotation beside a $ref is the whitelist's own allowance");
        assert_eq!(annotated.get("$ref"), Some(&json!("#/$defs/A")));
        assert_eq!(annotated.get("description"), Some(&json!("payload")));
    }

    #[test]
    fn property_union_does_not_widen_constraining_additional_properties() {
        for (outer_closed, inner_closed) in [(true, false), (false, true)] {
            let mut schema = json!({
                "type": "object",
                "properties": {
                    "payload": {
                        "type": "object",
                        "properties": {"a": {"type": "string"}},
                        "anyOf": [{
                            "type": "object",
                            "properties": {"b": {"type": "string"}}
                        }]
                    }
                }
            });
            if outer_closed {
                schema["properties"]["payload"]["additionalProperties"] = json!(false);
            }
            if inner_closed {
                schema["properties"]["payload"]["anyOf"][0]["additionalProperties"] = json!(false);
            }

            sanitize(&mut schema);

            let payload = &schema["properties"]["payload"];
            assert!(payload["anyOf"].is_array(), "unsafe merge must be declined");
            assert!(payload["properties"].get("b").is_none());
        }
    }

    #[test]
    fn default_literals_are_instance_data_in_every_shared_walk() {
        let literal = json!({
            "type": "not-a-schema-type",
            "$ref": "#/$defs/DoesNotExist",
            "anyOf": [{"type": "null"}],
            "required": ["x"],
            "oneOf": [{}, {}],
            "dependentRequired": {"x": ["y"]},
            "properties": {"x": {"type": "string"}}
        });
        let mut schema = json!({
            "type": "object",
            "description": "keep root description",
            "properties": {"value": {
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "required": ["x"]
            }},
            "required": ["value"],
            "default": literal.clone()
        });

        sanitize(&mut schema);
        assert_eq!(schema["default"], literal);
        let mut dependent_copy = schema.clone();
        assert_eq!(drop_dependent_keywords(&mut dependent_copy), None);
        assert_eq!(oneof_semantic_defect(&schema), None);
        assert!(strict_schema_supported(&schema));

        sanitize_for_strict(&mut schema);
        assert_eq!(
            schema.get("default"),
            None,
            "strict output drops default on non-numeric nodes instead of emitting it"
        );
        assert_eq!(schema["description"], "keep root description");
        assert_eq!(schema["properties"]["value"]["additionalProperties"], false);
        assert!(strict_schema_supported(&schema));
    }

    #[test]
    fn examples_payloads_are_instance_data_in_every_shared_walk() {
        // Round-13 review: `examples` is the same annotation category as
        // `default` (`strip_annotation_keywords` already classifies it as
        // one), but the four shared walks still funneled its payloads
        // through the schema arm: an example carrying a literal `required`
        // key had that key deleted from the example, a `properties`-shaped
        // example gained the strict subset inside the payload, a
        // `dependentRequired` key inside an example was deleted AND emitted
        // the provider's conditional-requirements note, and a `oneOf`-shaped
        // example marked the tool strict-ineligible. The example carries a
        // DANGLING required name (`ghost` is not among its own properties):
        // walked as a schema, the instance-walk prunes exactly such a
        // dangling entry, so the byte-for-byte assertion below has teeth
        // against the misdispatch (a fully self-consistent example would
        // survive the misdispatch unpruned).
        let example = json!({
            "type": "object",
            "required": ["x", "ghost"],
            "properties": {"x": {"type": "string"}},
            "dependentRequired": {"x": ["y"]},
            "oneOf": [{}, {}]
        });
        let mut schema = json!({
            "type": "object",
            "properties": {"value": {"type": "object"}},
            "examples": [example.clone()]
        });

        sanitize(&mut schema);
        assert_eq!(
            schema["examples"],
            json!([example]),
            "the shared walk \
            must leave the example payload byte-for-byte"
        );

        // The strict-subset walk: the example payload is never walked as
        // schema (no `oneOf` refusal) and is dropped from strict output along
        // with other non-`description` annotations.
        let mut strict_schema = json!({
            "type": "object",
            "properties": {"value": {
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "required": ["x"],
                "examples": [example]
            }},
            "required": ["value"]
        });
        assert!(strict_schema_supported(&strict_schema));
        sanitize_for_strict(&mut strict_schema);
        assert_eq!(
            strict_schema["properties"]["value"].get("examples"),
            None,
            "strict output drops examples while keeping the shaped node"
        );
        assert_eq!(
            strict_schema["properties"]["value"]["required"],
            json!(["x"])
        );
        assert_eq!(
            strict_schema["properties"]["value"]["additionalProperties"],
            json!(false)
        );

        // The dependent-keyword strip: no note may be produced for a
        // keyword that only exists inside an example payload.
        let mut strip_schema = json!({
            "type": "object",
            "examples": [example]
        });
        assert_eq!(
            drop_dependent_keywords(&mut strip_schema),
            None,
            "a dependent keyword inside an example payload is instance data, \
             not a schema-level dependency"
        );

        // The composition gate: the example must not flip eligibility.
        let mut gate_schema = json!({
            "type": "object",
            "properties": {"value": {
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "required": ["x"],
                "examples": [example]
            }},
            "required": ["value"]
        });
        assert!(
            strict_schema_supported(&gate_schema),
            "an example shaped like a composition is instance data, not a \
             schema-level composition"
        );
        sanitize_for_strict(&mut gate_schema);
        assert_eq!(gate_schema["properties"]["value"].get("examples"), None);
    }

    #[test]
    fn deep_instance_data_no_longer_disables_any_lane() {
        // The structural-depth guard counts SCHEMA structure only: instance
        // data (`default` payloads) is never walked as a schema by any lane,
        // so a deep payload must not disable normalization for an otherwise
        // shallow schema (round-14 review). The guard's fail-closed teeth on
        // genuinely deep structure live in
        // `overdepth_guard_bites_on_content_the_walks_actually_visit`.
        let mut literal = json!("leaf");
        for _ in 0..=MFJS_MAX_STRUCTURAL_DEPTH {
            literal = json!({"nested": literal});
        }
        let plain = json!({"type": "object", "default": literal});

        let mut generic = plain.clone();
        sanitize(&mut generic);
        assert_eq!(
            generic,
            json!({"type": "object", "default": literal, "properties": {}}),
            "the registry lane normalizes again: bare-object injection ran",
        );

        let mut strict = plain.clone();
        sanitize_for_strict(&mut strict);
        assert_eq!(
            strict,
            json!({"type": "object", "properties": {},
                "required": [], "additionalProperties": false}),
            "the strict lane applied the strict subset again and dropped default",
        );
        assert!(strict_schema_supported(&plain));
        let mut tools = vec![test_tool("deep", plain.clone())];
        tools[0].strict = Some(true);
        assert!(prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(
            tools[0].strict,
            Some(true),
            "the tool stays strict-eligible"
        );

        let mut responses = plain.clone();
        assert_eq!(sanitize_for_responses(&mut responses), None);
        assert_eq!(
            responses,
            json!({"type": "object", "default": literal, "properties": {}})
        );
        let mut xai = plain.clone();
        assert_eq!(sanitize_for_xai_parameters(&mut xai), None);
        assert_eq!(
            xai,
            json!({"type": "object", "default": literal, "properties": {}})
        );
        let mut anthropic = plain.clone();
        assert_eq!(sanitize_for_anthropic_messages(&mut anthropic), None);
        assert_eq!(
            anthropic,
            json!({"type": "object", "default": literal, "properties": {}})
        );

        // The kimi walk never interprets instance data: the node ships with
        // its payload verbatim, on the direct entry point and the wrapper.
        let mut kimi = plain.clone();
        sanitize_for_kimi(&mut kimi).expect("the kimi walk accepts a schema whose payload is deep");
        assert_eq!(kimi, plain);
        let mut wrapper = plain.clone();
        sanitize_for_kimi_parameters(&mut wrapper)
            .expect("the wrapper budget no longer trips on instance-data depth");
        assert_eq!(
            wrapper,
            json!({"type": "object", "default": literal, "properties": {}}),
        );

        let composed = json!({
            "default": literal,
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["replace"]}
            ]
        });
        let expected =
            "Exactly one of these parameter groups must be provided: `patch` | `replace`."
                .to_string();
        let mut responses = composed.clone();
        assert_eq!(
            sanitize_for_responses(&mut responses).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(responses["default"], literal);
        assert!(responses.get("oneOf").is_none());
        assert_eq!(responses["type"], "object");
        let mut xai = composed.clone();
        assert_eq!(
            sanitize_for_xai_parameters(&mut xai).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(xai["default"], literal);
        assert!(xai.get("oneOf").is_none());
        let mut anthropic = composed.clone();
        sanitize_for_anthropic_messages(&mut anthropic);
        assert_eq!(anthropic["default"], literal);
        assert!(anthropic.get("oneOf").is_none());
        assert_eq!(anthropic["type"], "object");
    }

    #[test]
    fn overdepth_guard_bites_on_content_the_walks_actually_visit() {
        let chain = |levels: usize| {
            let mut node = json!({
                "type": "string",
                "anyOf": [{"type": "string"}, {"type": "integer"}]
            });
            for _ in 0..levels {
                node = json!({"anyOf": [node]});
            }
            node
        };
        let mut control = chain(8);
        sanitize(&mut control);
        assert_ne!(
            control,
            chain(8),
            "generic: legal control must be rewritten"
        );

        let strict_chain = |levels: usize| {
            let mut node = json!({"type": "string", "const": "x"});
            for _ in 0..levels {
                node = json!({
                    "type": "object",
                    "properties": {"next": node},
                    "required": ["next"]
                });
            }
            node
        };
        let mut strict_control = strict_chain(8);
        sanitize_for_strict(&mut strict_control);
        assert_ne!(
            strict_control,
            strict_chain(8),
            "strict: legal control must be rewritten (const -> enum and object rules)"
        );

        for (name, entry, mut over) in [
            (
                "generic",
                sanitize as fn(&mut Value),
                chain(MFJS_MAX_STRUCTURAL_DEPTH + 1),
            ),
            (
                "strict",
                sanitize_for_strict as fn(&mut Value),
                strict_chain(MFJS_MAX_STRUCTURAL_DEPTH + 1),
            ),
        ] {
            assert!(!schema_within_structural_depth_limit(&over));
            let before = over.clone();
            entry(&mut over);
            assert_eq!(over, before, "{name}: overdepth input stays unchanged");
        }
        let mut over_kimi = chain(MFJS_MAX_STRUCTURAL_DEPTH + 1);
        let before_kimi = over_kimi.clone();
        sanitize_for_kimi(&mut over_kimi)
            .expect("overdepth input takes the guard's silent Ok path");
        assert_eq!(
            over_kimi, before_kimi,
            "kimi: overdepth input stays unchanged"
        );
    }

    #[test]
    fn branch_with_local_properties_keeps_strictly_local_required_resolution() {
        // A branch declaring its own `properties` (the self-contained
        // alternative shape) resolves `required` locally exactly as before:
        // the DeepSeek strict validator reads required against the branch's
        // own advertised properties, so an injected or declared empty
        // properties map must not silently adopt the enclosing names.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "patch": {"type": "string"},
                "handler": {
                    "type": "object",
                    "properties": {"kind": {"type": "string"}},
                    "required": ["kind", "patch"],
                    "oneOf": [
                        {"type": "object", "properties": {"kind": {"type": "string"}}, "required": ["kind", "patch"]},
                        {"type": "string"}
                    ]
                }
            }
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["properties"]["handler"]["required"],
            json!(["kind"]),
            "a local-properties branch prunes against its own map only"
        );
        assert_eq!(
            schema["properties"]["handler"]["oneOf"][0]["required"],
            json!(["kind"]),
            "the local-properties branch alternative prunes the same way"
        );
    }

    #[test]
    fn collapses_single_element_oneof() {
        let mut schema = json!({
            "oneOf": [{"type": "string", "minLength": 1}]
        });
        sanitize(&mut schema);
        assert!(schema.get("oneOf").is_none());
        assert_eq!(schema["type"], "string");
        assert_eq!(schema["minLength"], 1);
    }

    #[test]
    fn collapses_single_element_anyof() {
        let mut schema = json!({
            "anyOf": [{"type": "boolean"}]
        });
        sanitize(&mut schema);
        assert!(schema.get("anyOf").is_none());
        assert_eq!(schema["type"], "boolean");
    }

    #[test]
    fn recursive_walk_into_properties() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "opt_name": {
                    "anyOf": [
                        {"type": "string"},
                        {"type": "null"}
                    ]
                }
            }
        });
        sanitize(&mut schema);
        let prop = &schema["properties"]["opt_name"];
        assert_eq!(prop["type"], "string");
        assert_eq!(prop["nullable"], true);
    }

    #[test]
    fn recursive_walk_into_items() {
        let mut schema = json!({
            "type": "array",
            "items": {
                "anyOf": [
                    {"type": "integer"},
                    {"type": "null"}
                ]
            }
        });
        sanitize(&mut schema);
        let items = &schema["items"];
        assert_eq!(items["type"], "integer");
        assert_eq!(items["nullable"], true);
    }

    #[test]
    fn nested_anyof_in_nullable_union_stays_structural() {
        // Pydantic can nest unions: Optional[Union[str, int]].
        let mut schema = json!({
            "anyOf": [
                {
                    "anyOf": [
                        {"type": "string"},
                        {"type": "integer"}
                    ]
                },
                {"type": "null"}
            ]
        });
        sanitize(&mut schema);
        // The non-null branch has no concrete type of its own. Collapsing the
        // outer union would manufacture an annotation-only `nullable` schema,
        // so retain both levels and their explicit null termination.
        assert!(schema.get("nullable").is_none());
        assert_eq!(schema["anyOf"][1], json!({"type": "null"}));
        assert_eq!(
            schema["anyOf"][0]["anyOf"],
            json!([{"type": "string"}, {"type": "integer"}])
        );
    }

    #[test]
    fn idempotent() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "maybe": {
                    "anyOf": [{"type": "integer"}, {"type": "null"}]
                }
            },
            "required": ["name", "missing_field"]
        });
        sanitize(&mut schema);
        let after_first = schema.clone();
        sanitize(&mut schema);
        assert_eq!(schema, after_first, "sanitize must be idempotent");
    }

    #[test]
    fn strict_sanitize_closes_objects_and_removes_only_optional_properties() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "integer"}
            },
            "required": ["name"],
            "additionalProperties": false
        });

        sanitize_for_strict(&mut schema);

        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["name"]));
        assert!(schema["properties"].get("count").is_none());
        assert!(schema["properties"]["name"].get("nullable").is_none());

        let mut open_extra = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "required": ["name"],
            "additionalProperties": true
        });
        let before = open_extra.clone();
        sanitize_for_strict(&mut open_extra);
        assert_eq!(
            open_extra, before,
            "explicit additionalProperties:true is refused verbatim, not narrowed silently"
        );
    }

    #[test]
    fn strict_sanitize_removes_optional_properties_with_notes_and_no_nullable() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "start_line": {"type": "integer"},
                "max_lines": {"type": "integer"},
                "options": {
                    "type": "object",
                    "properties": {
                        "encoding": {"type": "string"},
                        "trim": {"type": "boolean"}
                    },
                    "required": ["encoding"]
                }
            },
            "required": ["path", "options"]
        });
        let mut tools = vec![test_tool("read_window", schema.clone())];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let tool = &tools[0];
        assert_eq!(tool.strict, Some(true));
        assert_eq!(tool.input_schema["required"], json!(["options", "path"]));
        let root_props = tool.input_schema["properties"].as_object().unwrap();
        assert_eq!(root_props.len(), 2);
        assert_eq!(root_props["options"]["required"], json!(["encoding"]));
        let opt_props = root_props["options"]["properties"].as_object().unwrap();
        assert_eq!(opt_props.len(), 1);
        assert!(opt_props.get("trim").is_none());
        assert!(!tool.input_schema.to_string().contains("nullable"));
        assert!(
            tool.description.contains("start_line") && tool.description.contains("options.trim")
        );

        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&tool.input_schema)
            .expect("shipped strict schema compiles in jsonschema");
        assert!(validator.is_valid(&json!({"path": "a.rs", "options": {"encoding": "utf-8"}})));
        assert!(
            !validator.is_valid(&json!({"path": "a.rs"})),
            "path is required"
        );
        assert!(
            !validator.is_valid(
                &json!({"path": "a.rs", "options": {"encoding": "utf-8"}, "start_line": 1})
            ),
            "removed optional forbidden by additionalProperties:false"
        );
        assert!(
            !validator
                .is_valid(&json!({"path": "a.rs", "options": {"encoding": "utf-8"}, "extra": 1})),
            "additional extra key rejected by additionalProperties:false"
        );
        let authored_validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .unwrap();
        assert!(
            authored_validator.is_valid(
                &json!({"path": "a.rs", "options": {"encoding": "utf-8"}, "unexpected": 1})
            ),
            "authored object stayed open to extras"
        );
    }

    #[test]
    fn strict_sanitize_refuses_empty_nested_objects_after_optional_removal() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "outer": {
                    "type": "object",
                    "properties": {"inner": {"type": "string"}},
                    "required": []
                }
            },
            "required": ["outer"]
        });
        let before = schema.clone();
        sanitize_for_strict(&mut schema);
        assert_eq!(
            schema, before,
            "a nested object left with zero properties fails closed unchanged"
        );

        let mut non_empty = schema.clone();
        non_empty["properties"]["outer"]["required"] = json!(["inner"]);
        sanitize_for_strict(&mut non_empty);
        assert_eq!(non_empty["required"], json!(["outer"]));
        assert_eq!(non_empty["additionalProperties"], false);
        assert_eq!(
            non_empty["properties"]["outer"]["required"],
            json!(["inner"])
        );
        assert_eq!(
            non_empty["properties"]["outer"]["additionalProperties"],
            false
        );
    }

    #[test]
    fn strict_mode_fails_closed_on_length_bounds_and_unlisted_keywords() {
        for schema in [
            json!({"type":"object","properties":{"name":{"type":"string","minLength":1}},"required":["name"]}),
            json!({"type":"object","properties":{"items":{"type":"array","maxItems":5,"items":{"type":"string"}}},"required":["items"]}),
            json!({"type":"object","properties":{"s":{"type":["string","null"]}},"required":["s"]}),
            json!({"type":"object","properties":{"s":{"type":"string","nullable":true}},"required":["s"]}),
            json!({"type":"object","properties":{"s":{"type":"string","format":"date-time"}},"required":["s"]}),
            json!({"type":"object","properties":{"s":{"type":"string"}},"required":["s"],"additionalItems":false}),
        ] {
            let mut tools = vec![test_tool("bounded", schema.clone())];
            assert!(!prepare_tools_for_strict_mode(&mut tools));
            assert_eq!(tools[0].strict, None);
            assert_eq!(
                tools[0].input_schema, schema,
                "refused tool keeps authored schema verbatim"
            );
        }

        let mut pattern_control = vec![test_tool(
            "pat",
            json!({
                "type": "object",
                "properties": {"name": {"type": "string", "pattern": "^[a-z]+$"}},
                "required": ["name"]
            }),
        )];
        assert!(prepare_tools_for_strict_mode(&mut pattern_control));
        assert_eq!(pattern_control[0].strict, Some(true));
        assert_eq!(
            pattern_control[0].input_schema["properties"]["name"]["pattern"],
            "^[a-z]+$"
        );
    }

    #[test]
    fn strict_mode_applies_per_tool_in_mixed_catalog() {
        let mut tools = vec![
            test_tool(
                "lookup",
                json!({
                    "type": "object",
                    "properties": {"query": {"type": "string"}},
                    "required": ["query"]
                }),
            ),
            test_tool(
                "either",
                json!({
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"],
                    "anyOf": [{"required": ["a"]}, {"type": "integer"}]
                }),
            ),
            test_tool(
                "nested",
                json!({
                    "type": "object",
                    "properties": {"value": {"oneOf": [{"type": "string"}, {"type": "integer"}]}},
                    "required": ["value"]
                }),
            ),
        ];

        assert!(!prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, Some(true));
        assert_eq!(tools[0].input_schema["required"], json!(["query"]));
        assert_eq!(tools[0].input_schema["additionalProperties"], false);
        assert_eq!(tools[1].strict, None);
        assert!(tools[1].input_schema.get("anyOf").is_some());
        assert_eq!(tools[2].strict, None);
        assert!(
            tools[2].input_schema["properties"]["value"]
                .get("oneOf")
                .is_some()
        );
    }

    #[test]
    fn strict_mode_refuses_nested_one_of_on_a_required_property() {
        let mut tools = vec![test_tool(
            "nested",
            json!({
                "type": "object",
                "properties": {
                    "value": {"oneOf": [{"type": "string"}, {"type": "integer"}]}
                },
                "required": ["value"]
            }),
        )];
        assert!(!prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, None);
    }

    #[test]
    fn strict_mode_removes_optional_unsupported_property_when_a_required_property_survives() {
        let authored = json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "extra_mode": {"oneOf": [{"type": "string"}, {"type": "integer"}]}
            },
            "required": ["query"]
        });
        let mut tools = vec![test_tool("lookup", authored)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, Some(true));
        assert!(
            tools[0].input_schema["properties"]
                .get("extra_mode")
                .is_none()
        );
        assert!(tools[0].description.contains("extra_mode"));
    }

    #[test]
    fn strict_mode_leaves_dependent_schema_tools_non_strict() {
        let schema = json!({
            "type": "object",
            "properties": {
                "action": {"type": "string"},
                "message": {"type": "string"}
            },
            "required": ["action"],
            "dependentSchemas": {
                "action": {"properties": {"message": {}}, "required": ["message"]}
            }
        });
        let mut tools = vec![test_tool("agent_custom_name", schema.clone())];
        assert!(!prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, None);
        assert_eq!(tools[0].input_schema, schema);
        assert_eq!(tools[0].description, "agent_custom_name");
    }

    #[test]
    fn strict_mode_marks_compatible_tools_strict() {
        let mut tools = vec![test_tool(
            "lookup",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
        )];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, Some(true));
        assert_eq!(tools[0].input_schema["required"], json!(["query"]));
        assert_eq!(tools[0].input_schema["additionalProperties"], false);
        assert_eq!(
            tools[0].description, "lookup",
            "no removal note when nothing removed"
        );
    }

    #[test]
    fn responses_sanitize_removes_root_composition_from_apply_patch_shape() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "patch": {"type": "string"},
                "replace": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"}
                        },
                        "required": ["path", "content"]
                    }
                },
                "changes": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": {"type": "string"},
                            "content": {"type": "string"}
                        },
                        "required": ["path", "content"]
                    }
                }
            },
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["replace"]},
                {"required": ["changes"]}
            ],
            "enum": ["a", "b"],
            "not": {"type": "number"}
        });

        let note = sanitize_for_responses(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("oneOf").is_none());
        assert!(schema.get("anyOf").is_none());
        assert!(schema.get("allOf").is_none());
        // The root enum/not removals are load-bearing: the fixture carries
        // both keys, so a deleted `obj.remove("enum")`/`obj.remove("not")`
        // flips these asserts (the fixtures before round 17 carried
        // neither, leaving the removals dead-pinned).
        assert!(schema.get("enum").is_none());
        assert!(schema.get("not").is_none());
        assert!(schema["properties"].get("patch").is_some());
        assert!(schema["properties"].get("replace").is_some());
        assert!(schema["properties"].get("changes").is_some());
        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of these parameter groups must be provided: `changes` | `patch` | `replace`."
            )
        );
    }

    #[test]
    fn responses_sanitize_merges_root_alternative_properties() {
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"}
                    },
                    "required": ["path"]
                },
                {
                    "type": "object",
                    "properties": {
                        "url": {"type": "string"}
                    },
                    "required": ["url"]
                }
            ]
        });

        let note = sanitize_for_responses(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("anyOf").is_none());
        assert!(schema["properties"].get("path").is_some());
        assert!(schema["properties"].get("url").is_some());
        assert!(schema.get("required").is_none());
        assert_eq!(
            note.as_deref(),
            Some("At least one of these parameter groups must be provided: `path` | `url`.")
        );
    }

    #[test]
    fn responses_sanitize_preserves_nested_alternatives() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "value": {
                    "anyOf": [
                        {"type": "string"},
                        {"type": "integer"}
                    ]
                }
            }
        });

        let note = sanitize_for_responses(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("anyOf").is_none());
        assert!(schema["properties"]["value"].get("anyOf").is_some());
        assert_eq!(note, None);
    }

    #[test]
    fn anthropic_messages_sanitize_strips_only_recorded_root_keywords() {
        // The recorded 400 names only top-level oneOf/allOf/anyOf
        // (f8e757322; CHANGELOG 0.9.0; anthropics/claude-code#4886/#30212).
        // Root enum/not, dependent keywords, and the declared root type are
        // not in any record, so the narrowed pass preserves all of them.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string"}
            },
            "not": {"type": "integer"},
            "dependentRequired": {"mode": ["confirm"]},
            "dependentSchemas": {
                "mode": {
                    "properties": {"confirm": {"type": "boolean"}},
                    "required": ["confirm"]
                }
            },
            "oneOf": [
                {"required": ["patch"]},
                {"required": ["changes"]}
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("oneOf").is_none());
        assert!(schema.get("anyOf").is_none());
        assert!(schema.get("allOf").is_none());
        assert_eq!(schema["not"], json!({"type": "integer"}));
        assert_eq!(schema["dependentRequired"], json!({"mode": ["confirm"]}));
        assert_eq!(
            schema["dependentSchemas"],
            json!({
                "mode": {
                    "properties": {"confirm": {"type": "boolean"}},
                    "required": ["confirm"]
                }
            }),
            "a well-formed dependent schema ships byte-identically: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `changes` | `patch`.")
        );
    }

    #[test]
    fn anthropic_messages_sanitize_keeps_root_enum_and_non_object_roots() {
        let mut enum_root = json!({
            "type": "string",
            "enum": ["compact", "full"]
        });

        let note = sanitize_for_anthropic_messages(&mut enum_root);

        assert_eq!(
            enum_root,
            json!({
                "type": "string",
                "enum": ["compact", "full"]
            })
        );
        assert_eq!(note, None);
    }

    #[test]
    fn anthropic_messages_sanitize_merges_branch_properties_and_notes_groups() {
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {
                        "patch": {"type": "string"}
                    },
                    "required": ["patch"]
                },
                {
                    "type": "object",
                    "properties": {
                        "changes": {"type": "array", "items": {"type": "string"}}
                    },
                    "required": ["changes"]
                }
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut schema);

        assert!(schema.get("anyOf").is_none());
        assert!(schema["properties"].get("patch").is_some());
        assert!(schema["properties"].get("changes").is_some());
        assert_eq!(
            schema["type"], "object",
            "the merge leaves a populated object schema whose root declared no type, so the object type is restored: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some("At least one of these parameter groups must be provided: `changes` | `patch`.")
        );
    }

    #[test]
    fn anthropic_messages_sanitize_notes_the_relaxed_union_when_branches_merge_without_required() {
        // Review 4539837534: merged properties do not compensate for the
        // dropped composition. An `anyOf` of two closed object branches whose
        // properties merge into the root — each with
        // `additionalProperties:false` and no `required`, so no required-group
        // note exists — originally admitted an object with exactly one of the
        // two fields; the merged root accepts both. The model must still be
        // told the branch contract was relaxed via the generic note.
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"file": {"type": "string"}},
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {"url": {"type": "string"}},
                    "additionalProperties": false
                }
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut schema);

        assert!(schema.get("anyOf").is_none(), "{schema}");
        assert!(schema["properties"].get("file").is_some(), "{schema}");
        assert!(schema["properties"].get("url").is_some(), "{schema}");
        assert!(
            schema.get("additionalProperties").is_none(),
            "branch closures must not leak onto the merged root: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "At least one of the original argument alternatives must be provided (top-level `anyOf` is not supported by this API and was removed)."
            ),
            "the relaxed at-least-one contract must be surfaced even though properties merged: {note:?}"
        );
    }

    #[test]
    fn anthropic_messages_sanitize_does_not_inject_type_without_a_root_composition() {
        // Type restoration is scoped to stripped compositions: a declared
        // typeless root with nothing to strip ships exactly as declared.
        let mut schema = json!({"properties": {"x": {"type": "string"}}});

        let note = sanitize_for_anthropic_messages(&mut schema);

        assert_eq!(
            schema,
            json!({"properties": {"x": {"type": "string"}}}),
            "a typeless root without a composition must not gain a type: {schema}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn anthropic_messages_sanitize_replaces_non_schema_roots_with_empty_objects() {
        // The API defines input_schema as a JSON Schema object; a root that
        // is an array or scalar (malformed server or MCP output) cannot be
        // one, so the pass replaces it with an empty object exactly as the
        // Responses pass does instead of shipping the raw value to the
        // validator. A DECLARED non-object schema (string-enum root) is an
        // object and keeps shipping verbatim.
        let mut array_root = json!([{"type": "string"}]);

        let note = sanitize_for_anthropic_messages(&mut array_root);

        assert_eq!(
            array_root,
            json!({}),
            "an array root is replaced, not shipped verbatim: {array_root}"
        );
        assert_eq!(note, None);

        let mut scalar_root = json!("browse");

        let note = sanitize_for_anthropic_messages(&mut scalar_root);

        assert_eq!(
            scalar_root,
            json!({}),
            "a scalar root is replaced, not shipped verbatim: {scalar_root}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn anthropic_messages_sanitize_pins_the_post_merge_required_prune() {
        // A single-branch oneOf collapses inside sanitize(), which spreads
        // the branch required groups to the root AFTER sanitize's own
        // dangling-required prune has run; only the explicit post-merge
        // prune removes the ghost entry.
        let mut schema = json!({
            "oneOf": [{
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "required": ["a", "ghost"]
            }]
        });

        let note = sanitize_for_anthropic_messages(&mut schema);

        assert_eq!(
            schema["required"],
            json!(["a"]),
            "the explicit post-merge prune removes required entries spread after sanitize's prune: {schema}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn anthropic_messages_sanitize_strips_root_all_of_and_notes_groups() {
        // The recorded 400 names allOf alongside oneOf/anyOf; this pins the
        // strip, the merge, and the All-prefix note for a root allOf.
        let mut schema = json!({
            "allOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                },
                {
                    "type": "object",
                    "properties": {"url": {"type": "string"}},
                    "required": ["url"]
                }
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut schema);

        assert!(schema.get("allOf").is_none());
        assert_eq!(schema["type"], "object");
        assert!(
            schema["properties"].get("path").is_some() && schema["properties"].get("url").is_some()
        );
        assert_eq!(
            note.as_deref(),
            Some("All of these parameter groups must be provided: `path` | `url`.")
        );
    }

    #[test]
    fn anthropic_messages_sanitize_keeps_the_shared_registry_normalization() {
        // The narrowed pass still runs the shared registry normalization
        // (sanitize): the previous release line collapsed root nullable
        // unions through it, and without that anchor a root
        // `anyOf:[X, null]` would ship the recorded-rejection union shape
        // verbatim. Bare-object properties injection and dangling-required
        // pruning ride the same call.
        let mut nullable = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"q": {"type": "string"}}
                },
                {"type": "null"}
            ]
        });
        let note = sanitize_for_anthropic_messages(&mut nullable);
        assert_eq!(
            nullable,
            json!({
                "type": "object",
                "properties": {"q": {"type": "string"}},
                "nullable": true
            }),
            "a root nullable union must collapse instead of shipping the recorded shape: {nullable}"
        );
        assert_eq!(note, None);

        let mut bare = json!({"type": "object"});
        let note = sanitize_for_anthropic_messages(&mut bare);
        assert_eq!(
            bare,
            json!({"type": "object", "properties": {}}),
            "a bare object root keeps its properties injection: {bare}"
        );
        assert_eq!(note, None);

        let mut dangling = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a", "ghost"]
        });
        let note = sanitize_for_anthropic_messages(&mut dangling);
        assert_eq!(
            dangling["required"],
            json!(["a"]),
            "required naming absent properties is pruned on this lane too: {dangling}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn anthropic_messages_sanitize_restores_the_object_floor_for_property_less_compositions() {
        // A composition whose branches carry no properties — an allOf of
        // $refs (the classic OpenAPI-to-MCP shape), required-only or boolean
        // branches — merges nothing, and without the type floor the wire
        // would carry a constraint-free typeless schema with no note. The
        // previous release line always forced type:"object"; keep that floor
        // for every stripped composition and surface a generic note when the
        // merge contributed nothing.
        let mut refs = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {
                "patch": {"type": "object", "properties": {"patch": {"type": "string"}}}
            },
            "allOf": [
                {"$ref": "#/$defs/patch"},
                {"$ref": "#/$defs/missing"}
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut refs);

        assert_eq!(
            refs["type"], "object",
            "a stripped composition must not ship a typeless root even when no properties merged: {refs}"
        );
        assert!(
            refs.get("allOf").is_none(),
            "the recorded keyword is still stripped: {refs}"
        );
        assert!(
            refs.get("properties").is_none(),
            "no properties are invented when the branches reference $defs: {refs}"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "All of the original argument alternatives must be satisfied (top-level `allOf` is not supported by this API and was removed)."
            ),
            "the erased argument contract is surfaced as a note: {note:?}"
        );

        let mut booleans = json!({"oneOf": [true, false]});

        let note = sanitize_for_anthropic_messages(&mut booleans);

        assert_eq!(
            booleans,
            json!({"type": "object"}),
            "boolean branches merge nothing but keep the object floor: {booleans}"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of the original argument alternatives must be provided (top-level `oneOf` is not supported by this API and was removed)."
            ),
            "the note names the dropped exactly-one constraint: {note:?}"
        );
    }

    #[test]
    fn anthropic_messages_sanitize_preserves_nested_compositions() {
        // The recorded 400 names only top-level composition keywords, so the
        // strip is root-only exactly like the Responses pass; a nested oneOf
        // inside a property must reach the wire untouched. Without this pin
        // a mutation widening the strip tree-wide stays green.
        let mut nested = json!({
            "oneOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}},
                {"type": "object", "properties": {"b": {"type": "integer"}}}
            ],
            "properties": {
                "payload": {
                    "oneOf": [
                        {"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]},
                        {"type": "object", "properties": {"y": {"type": "integer"}}, "required": ["y"]}
                    ]
                }
            }
        });

        let note = sanitize_for_anthropic_messages(&mut nested);

        assert!(
            nested.get("oneOf").is_none(),
            "the root oneOf is stripped: {nested}"
        );
        assert_eq!(
            nested["properties"]["payload"]["oneOf"][0]["required"],
            json!(["x"]),
            "a nested composition is outside the recorded root-only scope: {nested}"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of the original argument alternatives must be provided (top-level `oneOf` is not supported by this API and was removed)."
            ),
            "the root branches carry properties but no required groups, so the dropped exactly-one contract is surfaced as the generic note (review 4539837534): {note:?}"
        );
    }

    #[test]
    fn anthropic_messages_sanitize_keeps_root_properties_over_same_named_branch_properties() {
        // merge_root_composition_properties resolves a same-named property
        // first-wins: a property declared at the root keeps its own
        // definition over a branch's redeclaration. Pin the precedence so a
        // silent flip to last-wins cannot narrow the declared contract.
        let mut precedence = json!({
            "type": "object",
            "properties": {"mode": {"type": "string"}},
            "oneOf": [
                {"type": "object", "properties": {"mode": {"type": "integer"}}},
                {"type": "object", "properties": {"extra": {"type": "string"}}}
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut precedence);

        assert_eq!(
            precedence["properties"]["mode"],
            json!({"type": "string"}),
            "the root-declared property wins over a same-named branch property: {precedence}"
        );
        assert_eq!(
            precedence["properties"]["extra"],
            json!({"type": "string"}),
            "branch properties without a root collision still merge: {precedence}"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of the original argument alternatives must be provided (top-level `oneOf` is not supported by this API and was removed)."
            ),
            "the branches merge properties without required groups, so no group note exists and the generic note still names the dropped union (review 4539837534): {note:?}"
        );
    }

    #[test]
    fn anthropic_messages_sanitize_notes_every_stripped_composition_keyword() {
        // A root carrying two compositions strips both, and the notes
        // aggregate in the recorded keyword order (review 5898539144: the
        // first-match note told the model only about `a` | `b` while the
        // wire schema also dropped the at-least-one `c` | `d` constraint,
        // so the model could emit arguments outside the original
        // contract).
        let mut both = json!({
            "oneOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]}
            ],
            "anyOf": [
                {"type": "object", "properties": {"c": {"type": "string"}}, "required": ["c"]},
                {"type": "object", "properties": {"d": {"type": "string"}}, "required": ["d"]}
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut both);

        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of these parameter groups must be provided: `a` | `b`. At least one of these parameter groups must be provided: `c` | `d`."
            ),
            "both dropped constraints must be surfaced: {note:?}"
        );
        assert!(
            both.get("oneOf").is_none() && both.get("anyOf").is_none(),
            "both compositions are stripped: {both}"
        );

        // A stripped keyword whose branches carry no labeled groups
        // contributes its generic sentence beside the sibling's specific
        // one instead of being silently dropped by the aggregation.
        let mut mixed = json!({
            "oneOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]}
            ],
            "anyOf": [
                {"type": "object", "properties": {"e": {"type": "string"}}},
                {"type": "object", "properties": {"f": {"type": "string"}}}
            ]
        });

        let note = sanitize_for_anthropic_messages(&mut mixed);

        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of these parameter groups must be provided: `a` | `b`. At least one of the original argument alternatives must be provided (top-level `anyOf` is not supported by this API and was removed)."
            ),
            "the generic sentence fills in for the group-less keyword: {note:?}"
        );
    }

    #[test]
    fn anthropic_messages_pass_matches_the_previous_release_line_on_the_recorded_tools() {
        // The PR's headline behavior claim: apply_patch and finance — the
        // two model-visible built-ins whose root compositions produced the
        // recorded Anthropic 400 — ship byte-identically to the previous
        // release line, which ran sanitize_for_responses on every lane. The
        // registry pre-pass (registry.rs) both lines share runs first. The
        // notes intentionally diverge after review 4539837534: the registry
        // pre-pass leaves no required groups, so the previous line surfaced
        // nothing while this pass names the dropped union contract — the
        // model-facing compensation the narrowed pass exists to keep.
        use crate::tools::apply_patch::ApplyPatchTool;
        use crate::tools::finance::FinanceTool;
        use crate::tools::schema_canonicalize::canonicalize_schema;
        use crate::tools::spec::ToolSpec as _;

        fn previous_line_pipeline(mut schema: Value) -> (Value, Option<String>) {
            sanitize(&mut schema);
            canonicalize_schema(&mut schema);
            let note = sanitize_for_responses(&mut schema);
            (schema, note)
        }

        fn current_line_pipeline(mut schema: Value) -> (Value, Option<String>) {
            sanitize(&mut schema);
            canonicalize_schema(&mut schema);
            let note = sanitize_for_anthropic_messages(&mut schema);
            (schema, note)
        }

        for (name, previous_input, current_input) in [
            (
                "apply_patch",
                ApplyPatchTool.input_schema(),
                ApplyPatchTool.input_schema(),
            ),
            (
                "finance",
                FinanceTool::new().input_schema(),
                FinanceTool::new().input_schema(),
            ),
        ] {
            let (previous, previous_note) = previous_line_pipeline(previous_input);
            let (current, current_note) = current_line_pipeline(current_input);

            assert_eq!(
                previous, current,
                "{name}: the narrowed pass must match the previous release line"
            );
            assert_eq!(
                previous.to_string(),
                current.to_string(),
                "{name}: key order must match too (prompt-cache stability)"
            );
            // Bytes stay identical; the note is the deliberate divergence:
            // the previous line dropped the union contract silently, this
            // pass names it whenever no required-group note exists.
            match (previous_note, current_note) {
                (previous_note, Some(current_note))
                    if previous_note.is_none() || previous_note == Some(current_note.clone()) => {}
                (previous_note, current_note) => panic!(
                    "{name}: notes diverged beyond the reviewed generic-note gap: \
                     previous={previous_note:?} current={current_note:?}"
                ),
            }
        }
    }

    #[test]
    fn xai_sanitize_flattens_apply_patch_root_one_of() {
        // The exact shape that produced the live 400:
        // "apply_patch: tool parameter root must be an object type (root
        // schema is an anyOf/oneOf union with a non-object branch)". The
        // branches carry no explicit `type`, so xAI counts them as
        // non-object branches even after its 2026-10-10 relaxation.
        use crate::tools::spec::ToolSpec as _;
        let mut schema = crate::tools::apply_patch::ApplyPatchTool.input_schema();
        assert!(schema.get("oneOf").is_some(), "fixture must match the tool");

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("oneOf").is_none());
        assert!(schema.get("anyOf").is_none());
        assert!(schema["properties"].get("patch").is_some());
        assert!(schema["properties"].get("changes").is_some());
        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of these parameter groups must be provided: `changes` | `patch` | `replace`."
            )
        );
    }

    #[test]
    fn xai_sanitize_passes_root_union_of_object_branches_through() {
        // The documented-good shape from xAI's 2026-10-10 function-calling
        // page: "A root `anyOf` or `oneOf` also works when every branch is
        // itself an object". Folding it into one merged object would erase
        // the variant contract the tool documented.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "email"},
                        "address": {"type": "string"}
                    },
                    "required": ["kind", "address"]
                },
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "sms"},
                        "phone": {"type": "string"}
                    },
                    "required": ["kind", "phone"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        let branches = schema
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("root oneOf must survive");
        assert_eq!(branches.len(), 2, "both object variants must survive");
        assert_eq!(branches[0]["required"], json!(["kind", "address"]));
        assert_eq!(branches[1]["required"], json!(["kind", "phone"]));
        assert!(
            schema.get("type").is_none(),
            "the root must not gain a forced object type: {schema}"
        );
        assert!(
            schema.get("properties").is_none(),
            "branch properties must not be merged into the root: {schema}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_still_flattens_root_union_with_non_object_branch() {
        // A union with any non-object branch still "cannot be compiled into
        // a tool-call grammar" per the 2026-10-10 doc, so the flattening
        // pass must stay for it.
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                },
                {"type": "string"}
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("anyOf").is_none());
        assert!(schema["properties"].get("path").is_some());
        // The shared flattener's note gate now discloses even a single
        // required group (the merged Moonshot/xAI composition), so the
        // mixed object/non-object union surfaces the surviving branch's
        // contract instead of flattening silently.
        assert_eq!(
            note.as_deref(),
            Some("At least one of these parameter groups must be provided: `path`.")
        );
    }

    #[test]
    fn xai_sanitize_passes_root_anyof_of_object_branches_through() {
        // The relaxation names `anyOf` alongside `oneOf`; pin that the anyOf
        // spelling of the documented-good shape takes the same pass-through
        // route instead of being folded.
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                },
                {
                    "type": "object",
                    "properties": {"content": {"type": "string"}},
                    "required": ["content"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        let branches = schema
            .get("anyOf")
            .and_then(Value::as_array)
            .expect("root anyOf must survive");
        assert_eq!(branches.len(), 2, "both object variants must survive");
        assert!(
            schema.get("type").is_none(),
            "no forced root type: {schema}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_flattens_object_union_with_root_all_of_sibling() {
        // The doc blesses "a root anyOf or oneOf", not a union crossed with
        // other root composition keywords. A sibling `allOf` is undocumented,
        // so the protective flattening pass must stay and strip it exactly as
        // before the relaxation.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"mode": {"const": "fast"}},
                    "required": ["mode"]
                },
                {
                    "type": "object",
                    "properties": {"mode": {"const": "slow"}},
                    "required": ["mode"]
                }
            ],
            "allOf": [
                {"properties": {"extra": {"type": "string"}}},
                {"required": ["extra"]}
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none(),
            "union must be flattened: {schema}"
        );
        assert!(
            schema.get("allOf").is_none(),
            "root allOf must be stripped: {schema}"
        );
        assert!(schema["properties"].get("mode").is_some());
        // Merged single-group disclosure (#143): flattening a union whose
        // branches share one surviving distinct required group discloses the
        // relaxation instead of staying silent below the two-group gate.
        // The aggregated note pass (review 5898539144) discloses every
        // dropped composition keyword: the oneOf single surviving group AND
        // the stripped allOf group.
        assert_eq!(
            note.as_deref(),
            Some(
                "Exactly one of these parameter groups must be provided: `mode`. All of these parameter groups must be provided: `extra`."
            )
        );
    }

    #[test]
    fn xai_sanitize_flattens_object_union_with_root_enum_and_not_siblings() {
        // Same composite-root rule for `enum` and `not`: outside the relaxed
        // rule, so the flattening pass removes them as it always did.
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": "a"}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "b"}},
                    "required": ["kind"]
                }
            ],
            "enum": [{"kind": "a"}, {"kind": "b"}],
            "not": {"type": "string"}
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("anyOf").is_none(),
            "union must be flattened: {schema}"
        );
        assert!(
            schema.get("enum").is_none(),
            "root enum must be stripped: {schema}"
        );
        assert!(
            schema.get("not").is_none(),
            "root not must be stripped: {schema}"
        );
        // Merged single-group disclosure (#143): the flattening pass now
        // discloses one surviving distinct required group instead of staying
        // silent below the two-group gate.
        assert_eq!(
            note.as_deref(),
            Some("At least one of these parameter groups must be provided: `kind`.")
        );
    }

    #[test]
    fn xai_sanitize_flattens_when_both_union_keywords_are_present() {
        // {"oneOf": [...], "anyOf": [...]} is an intersection of two unions,
        // not the single documented "root anyOf or oneOf". Keep it on the
        // protective flattening pass instead of shipping an undocumented
        // composite grammar shape.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["b"]
                }
            ],
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"c": {"type": "string"}},
                    "required": ["c"]
                },
                {
                    "type": "object",
                    "properties": {"d": {"type": "string"}},
                    "required": ["d"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none(),
            "oneOf must be flattened: {schema}"
        );
        assert!(
            schema.get("anyOf").is_none(),
            "anyOf must be flattened: {schema}"
        );
        for name in ["a", "b", "c", "d"] {
            assert!(
                schema["properties"].get(name).is_some(),
                "branch property {name} must merge into the root: {schema}"
            );
        }
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("parameter groups")),
            "the merged union's required groups must surface as a note: {note:?}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_malformed_union_values() {
        // A present-but-non-array union value is garbage the flattening pass
        // removes; it must not ride along a qualifying sibling union to the
        // wire. A lone malformed union is equally non-documentable.
        let mut with_sibling = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["b"]
                }
            ],
            "anyOf": null
        });
        let note = sanitize_for_xai_parameters(&mut with_sibling);
        assert_eq!(with_sibling["type"], "object");
        assert!(
            with_sibling.get("anyOf").is_none(),
            "malformed anyOf must not survive: {with_sibling}"
        );
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("parameter groups")),
            "the surviving union's required groups must surface as a note: {note:?}"
        );

        let mut lone = json!({"oneOf": null});
        let note = sanitize_for_xai_parameters(&mut lone);
        assert_eq!(lone["type"], "object");
        assert!(
            lone.get("oneOf").is_none(),
            "malformed oneOf must be removed: {lone}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_flattens_empty_root_union() {
        // An empty union describes nothing; the flattening pass turns the
        // root into a plain object schema as before.
        let mut schema = json!({"oneOf": []});

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none(),
            "empty union must be removed: {schema}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_union_passes_through_with_dependent_keyword_note() {
        // The pass-through route keeps the dependent-keyword drop: the union
        // survives AND the dropped conditional requirements surface as the
        // constraint note appended to the tool description.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": "email"}, "address": {"type": "string"}},
                    "required": ["kind", "address"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "sms"}, "phone": {"type": "string"}},
                    "required": ["kind", "phone"]
                }
            ],
            "dependentRequired": {"kind": ["address"]}
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_some(),
            "the union must still pass through: {schema}"
        );
        assert!(
            schema.get("dependentRequired").is_none(),
            "dependent keywords must be dropped on the pass-through route: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some(
                "This provider cannot express conditional requirements from the original \
                 schema. Honor any such requirements documented by the tool when calling it."
            )
        );
    }

    /// Fork-distinct behavior pin (parent-repo fork register): the xAI
    /// parameters lane keeps xAI's documented-good root union of object
    /// branches intact while every composite or non-conforming root shape
    /// stays on the flattening pass, exactly as before the 2026-10-10
    /// relaxation. If either half drifts, the fork's xAI wire contract has
    /// changed and the parent register entry must be revisited.
    #[test]
    fn forkguard_xai_root_union_contract_passes_documented_and_flattens_composites() {
        // Documented-good: survives with branches intact.
        let mut good = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": "email"}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "sms"}},
                    "required": ["kind"]
                }
            ]
        });
        let good_note = sanitize_for_xai_parameters(&mut good);
        assert!(
            good.get("anyOf").is_some(),
            "documented union must survive: {good}"
        );
        assert_eq!(good_note, None);

        // Incident fixture: bare required-groups still flatten (protective).
        use crate::tools::spec::ToolSpec as _;
        let mut incident = crate::tools::apply_patch::ApplyPatchTool.input_schema();
        assert!(
            incident.get("oneOf").is_some(),
            "fixture must match the tool"
        );
        let incident_note = sanitize_for_xai_parameters(&mut incident);
        assert_eq!(incident["type"], "object");
        assert!(
            incident.get("oneOf").is_none(),
            "incident union must flatten"
        );
        assert!(
            incident_note
                .as_deref()
                .is_some_and(|note| note.contains("parameter groups")),
            "incident fixture must keep its required-group note: {incident_note:?}"
        );

        // Composite: union + sibling allOf still flattens (undocumented).
        let mut composite = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"mode": {"const": "fast"}},
                    "required": ["mode"]
                },
                {
                    "type": "object",
                    "properties": {"mode": {"const": "slow"}},
                    "required": ["mode"]
                }
            ],
            "allOf": [{"required": ["mode"]}]
        });
        sanitize_for_xai_parameters(&mut composite);
        assert_eq!(composite["type"], "object");
        assert!(composite.get("oneOf").is_none());
        assert!(composite.get("allOf").is_none());
    }

    #[test]
    fn xai_sanitize_hoists_single_element_object_union() {
        // A len-1 union of one object branch qualifies for the pass-through
        // guard, and the shared pass collapses it to the equivalent plain
        // object root — the one pass-through input whose output is not a
        // union. Pin that collapse instead of an accidental union leak.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "single-element union must collapse to the plain object: {schema}"
        );
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["path"]));
        assert!(schema["properties"].get("path").is_some());
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_flattens_union_with_bare_required_branches() {
        // Object-typed branches whose only constraint is a bare `required`
        // (the property names live in the root's shared `properties`) used to
        // take the pass-through route, where the shared pass pruned each
        // branch into an identical `{type:"object",properties:{}}` — an
        // exactly-one `oneOf` no instance can satisfy. Such unions now stay
        // on the protective flattening pass: the union is dropped, the
        // constraint survives as the parameter-groups note, and the output
        // stays satisfiable.
        let mut schema = json!({
            "oneOf": [
                {"type": "object", "required": ["patch"]},
                {"type": "object", "required": ["changes"]}
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none(),
            "the gutted union must not reach the wire: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `changes` | `patch`.")
        );
    }

    #[test]
    fn xai_sanitize_flattens_union_whose_bare_required_groups_live_in_root_properties() {
        // Raw-MCP regression (reviews 5788075613 / 5790040245 / 5796658406):
        // `McpPool::to_api_tools` registers the server schema verbatim, and
        // servers commonly declare the union groups against the root's
        // shared `properties`. Pass-through let the shared pass prune both
        // bare-required branches into identical empty objects, making the
        // exactly-one `oneOf` unsatisfiable for every instance — a valid
        // `{"a":"x"}` that originally matched exactly one branch matched both
        // gutted branches and validated against nothing. The flattening pass
        // keeps the root's shared `properties`, re-derives the constraint
        // note, and keeps valid instances valid.
        let mut schema = json!({
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {"type": "object", "required": ["a"]},
                {"type": "object", "required": ["b"]}
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the gutted union must not reach the wire: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "the root's shared properties must survive the flattening: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `a` | `b`.")
        );
        // JSON-Schema semantics: the flattened root must keep accepting an
        // instance the original union accepted through exactly one branch.
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "a valid instance of the original union must stay valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_oneof_whose_bare_branches_arrive_already_identical() {
        // Registry-to-provider regression (review 5799828607): the ToolRegistry
        // registration path runs the general sanitize on every tool schema
        // BEFORE the wire helpers see it, so a shared-root-properties required
        // union reaches this helper with the branch groups already pruned —
        // the keep-required guard sees nothing left to prune, and two
        // identical bare object branches passed through as an unsatisfiable
        // exactly-one. Identical branches are unsatisfiable however they got
        // that way, so the oneOf flattens; a satisfiable anyOf with duplicate
        // branches keeps the pass-through behavior.
        let mut registry_sanitized = json!({
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {"type": "object", "properties": {}},
                {"type": "object", "properties": {}}
            ]
        });
        // Simulate the actual registry preprocessing, exactly as the
        // registration path applies it (tools/registry.rs).
        sanitize(&mut registry_sanitized);

        let mut schema = registry_sanitized;
        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the identical-branch oneOf must not reach the wire: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "the root's shared properties must stay usable after the fallback: {schema}"
        );
        assert_eq!(
            note, None,
            "bare branches carry no required groups, so the note is empty: {note:?}"
        );

        // The satisfiable twin: an anyOf with the same duplicate bare branches
        // (nothing to prune, never exactly-one) still passes through.
        let mut anyof_schema = json!({
            "properties": {"a": {"type": "string"}},
            "anyOf": [
                {"type": "object", "properties": {}},
                {"type": "object", "properties": {}}
            ]
        });
        let anyof_note = sanitize_for_xai_parameters(&mut anyof_schema);
        assert!(
            anyof_schema.get("anyOf").is_some(),
            "a satisfiable duplicate-branch anyOf keeps pass-through: {anyof_schema}"
        );
        assert_eq!(anyof_note, None);
    }

    #[test]
    fn xai_sanitize_flattens_oneof_distinct_only_before_recursive_normalization() {
        // Review 5800015446: the raw input's branch `required` groups name
        // their own declared nested object, so the input-level checks all
        // pass — yet the recursive cleanup prunes each nested object's
        // dangling group and injects empty properties, collapsing the two
        // initially distinct alternatives into identical bare objects and an
        // unsatisfiable exactly-one. The pass-through decision must be based
        // on the effective normalized shape; the flattening fallback keeps
        // the shared root `inner` property usable for a valid instance.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "inner": {
                    "type": "object",
                    "properties": {
                        "a": {"type": "string"},
                        "b": {"type": "string"}
                    }
                }
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"inner": {"type": "object", "required": ["a"]}},
                    "required": ["inner"]
                },
                {
                    "type": "object",
                    "properties": {"inner": {"type": "object", "required": ["b"]}},
                    "required": ["inner"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the normalized-identical union must not reach the wire: {schema}"
        );
        assert!(
            schema["properties"].get("inner").is_some(),
            "the shared root inner property must survive the fallback: {schema}"
        );
        // Merged single-group disclosure (#143): the flattening pass now
        // discloses one surviving distinct required group instead of staying
        // silent below the two-group gate.
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `inner`.")
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"inner": {"a": "x"}})),
            "a valid instance of the original union must stay valid: {schema}"
        );

        // The satisfiable control: branches whose nested groups are
        // self-contained (required names live in the same nested object's own
        // properties) stay distinct after normalization and keep the
        // pass-through behavior.
        let mut self_contained = json!({
            "type": "object",
            "properties": {
                "inner": {
                    "type": "object",
                    "properties": {
                        "a": {"type": "string"},
                        "b": {"type": "string"}
                    }
                }
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"inner": {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]}},
                    "required": ["inner"]
                },
                {
                    "type": "object",
                    "properties": {"inner": {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]}},
                    "required": ["inner"]
                }
            ]
        });
        let control_note = sanitize_for_xai_parameters(&mut self_contained);
        assert!(
            self_contained.get("oneOf").is_some(),
            "a self-contained union that stays distinct after normalization keeps pass-through: {self_contained}"
        );
        assert_eq!(control_note, None);
    }

    #[test]
    fn xai_sanitize_flattens_oneof_gutted_branches_that_differ_only_in_annotations() {
        // Review 5800814557: the registry sanitize/canonicalizer strips the
        // branch requirements but keeps `title`/`description`, so raw-equality
        // sees two distinct branches while validation sees two identical
        // exactly-one alternatives. Annotation-only divergence must not
        // rescue an unsatisfiable union; the flattening fallback keeps the
        // shared root properties usable.
        let mut registry_sanitized = json!({
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {"type": "object", "title": "Group A", "description": "use a"},
                {"type": "object", "title": "Group B", "description": "use b"}
            ]
        });
        // Simulate the registry preprocessing exactly (tools/registry.rs):
        // the gutting happens upstream, the annotations survive.
        sanitize(&mut registry_sanitized);
        assert!(
            registry_sanitized["oneOf"][0].get("title").is_some(),
            "fixture precondition: the registry pass keeps annotations: {registry_sanitized}"
        );

        let mut schema = registry_sanitized;
        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the annotation-only-distinct union must not reach the wire: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "the root's shared properties must stay usable after the fallback: {schema}"
        );
        assert_eq!(note, None);
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "a valid instance of the original union must stay valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_still_coerces_scalar_root_to_object() {
        // The doc's 400 verdict names scalar/array roots, so they must stay on
        // the protective flattening pass and its object coercion — a guard
        // regression that admitted every root would ship the scalar verbatim.
        let mut schema = json!({"type": "string"});

        sanitize_for_xai_parameters(&mut schema);

        assert_eq!(
            schema,
            json!({"type": "object", "properties": {}}),
            "scalar root must take the flattening pass: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_cross_branch_required_union_via_keep_required_belt() {
        // Review 5802378120 form A, raw: each branch's `required` group
        // names a field the OTHER branch declares, under the root's shared
        // `properties`. The keep-required belt sees both groups as prunable
        // and routes the raw shape straight to the flattening pass —
        // nothing below the belt even runs.
        let mut schema = json!({
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["b"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["a"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the raw cross-branch union must flatten via the keep-required belt: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "the root's shared properties must survive the flattening: {schema}"
        );
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `a` | `b`.")
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "an instance the original union accepted through exactly one branch must stay valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_registry_pruned_cross_branch_required_union() {
        // Review 5802378120 form A through the real Registry→xAI
        // preprocessing (tools/registry.rs applies sanitize + canonicalize
        // before the wire helpers): the cross-branch groups are already
        // pruned, so the keep-required belt sees nothing left to prune, and
        // the projected branches stay pairwise-distinct — the exact hole
        // the pairwise check could not close. The semantic judgment kills
        // the union by R2 (two required-free object branches both match the
        // empty object, so the exactly-one contract fails there) and the
        // flattening fallback keeps the originally valid a-only argument
        // valid.
        let mut registry_processed = json!({
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["b"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["a"]
                }
            ]
        });
        // Simulate the actual registry preprocessing sequence
        // (tools/registry.rs): the provider-neutral sanitize, then the
        // byte-level canonicalizer.
        sanitize(&mut registry_processed);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut registry_processed);
        assert!(
            registry_processed["oneOf"][0].get("required").is_none()
                && registry_processed["oneOf"][1].get("required").is_none(),
            "fixture precondition: the registry pre-prune gutted both groups: {registry_processed}"
        );
        assert_ne!(
            registry_processed["oneOf"][0], registry_processed["oneOf"][1],
            "fixture precondition: the gutted branches stay pairwise-distinct"
        );

        let mut schema = registry_processed;
        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the empty-matching branch pair must not reach the wire: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "the root's shared properties must stay usable after the fallback: {schema}"
        );
        assert_eq!(
            note, None,
            "the pruned branches carry no required groups, so the note is empty: {note:?}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "the original a-only argument must stay valid on the flattened schema: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_union_whose_branch_carries_dead_inner_oneof() {
        // Review 5802577370 form B: the patch/noop union's branches are
        // kept apart by `kind.const`, but the patch branch carries an inner
        // required-group oneOf. The recursive cleanup prunes both inner
        // groups into identical bare objects, the inner exactly-one dies
        // (R1), and R3 propagates the death to the whole patch branch and
        // then to the root union — pass-through would lose the valid
        // patch-branch arguments. The flattening fallback keeps them valid.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "patch"},
                        "a": {"type": "string"},
                        "b": {"type": "string"}
                    },
                    "required": ["kind"],
                    "oneOf": [
                        {"type": "object", "required": ["a"]},
                        {"type": "object", "required": ["b"]}
                    ]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "noop"}},
                    "required": ["kind"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "a union with a branch-killing inner oneOf must flatten: {schema}"
        );
        for name in ["kind", "a", "b"] {
            assert!(
                schema["properties"].get(name).is_some(),
                "branch property {name} must merge into the flattened root: {schema}"
            );
        }
        // Merged single-group disclosure (#143): the flattening pass now
        // discloses one surviving distinct required group instead of staying
        // silent below the two-group gate.
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `kind`.")
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"kind": "patch", "a": "x"})),
            "the patch-branch argument must stay valid on the flattened schema: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_passes_union_with_title_named_field_through() {
        // Review 5802577370 inline P3: the annotation strip used to
        // recurse into `properties` maps as if their keys were schema
        // keywords, deleting a real field named `title` from the projected
        // branch. The projection must keep the field (the branches stay
        // validation-distinct) and the union must keep its pass-through
        // contract.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"title": {"type": "string"}},
                    "required": ["title"]
                },
                {
                    "type": "object",
                    "properties": {"name": {"type": "string"}},
                    "required": ["name"]
                }
            ]
        });
        let mut projected = schema.clone();
        strip_annotation_keywords(&mut projected);
        assert!(
            projected["oneOf"][0]["properties"].get("title").is_some(),
            "a field named title is validation surface, not an annotation: {projected}"
        );

        let note = sanitize_for_xai_parameters(&mut schema);

        let branches = schema
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("the title-named-field union must keep pass-through");
        assert_eq!(branches[0]["required"], json!(["title"]));
        assert_eq!(branches[1]["required"], json!(["name"]));
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_passes_const_differentiated_union_through_without_touching_consts() {
        // The sharp P3 pass-through pin: the branches differ only in
        // `const` values whose keys collide with annotation names. The old
        // strip rewrote both consts into empty objects, made the branches
        // compare equal, and wrongly flattened a genuinely differentiated
        // union; with instance data off limits, the union keeps
        // pass-through and its const values verbatim.
        let mut schema = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"config": {"const": {"title": "A"}}},
                    "required": ["config"]
                },
                {
                    "type": "object",
                    "properties": {"config": {"const": {"title": "B"}}},
                    "required": ["config"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        let branches = schema
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("a const-differentiated union must keep pass-through");
        assert_eq!(
            branches[0]["properties"]["config"]["const"],
            json!({"title": "A"}),
            "const values are instance data and must reach the wire verbatim: {schema}"
        );
        assert_eq!(
            branches[1]["properties"]["config"]["const"],
            json!({"title": "B"}),
            "const values are instance data and must reach the wire verbatim: {schema}"
        );
        assert_eq!(note, None);
    }

    #[test]
    fn strip_annotation_keywords_keeps_field_names_and_instance_data() {
        // P3 pins: name→schema maps carry field names (a `$defs` entry
        // named `title` survives), `const`/`enum` values are instance data
        // (zero touch), while genuine schema-level annotations — including
        // on nested property schemas — still go.
        let mut schema = json!({
            "title": "outer",
            "description": "outer description",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "kept field, stripped annotation"
                },
                "config": {"const": {"title": "T", "description": "D"}},
                "mode": {"enum": [{"title": "A"}, {"title": "B"}]}
            },
            "$defs": {
                "title": {"type": "string"}
            }
        });
        strip_annotation_keywords(&mut schema);
        assert!(
            schema.get("title").is_none() && schema.get("description").is_none(),
            "schema-level annotations still go: {schema}"
        );
        let title_field = &schema["properties"]["title"];
        assert_eq!(
            title_field["type"], "string",
            "the field named title must survive the strip: {schema}"
        );
        assert!(
            title_field.get("description").is_none(),
            "the property schema's own annotation is still an annotation: {schema}"
        );
        assert_eq!(
            schema["properties"]["config"]["const"],
            json!({"title": "T", "description": "D"}),
            "const values are instance data: zero touch: {schema}"
        );
        assert_eq!(
            schema["properties"]["mode"]["enum"],
            json!([{"title": "A"}, {"title": "B"}]),
            "enum values are instance data: zero touch: {schema}"
        );
        assert_eq!(
            schema["$defs"]["title"],
            json!({"type": "string"}),
            "a $defs entry named title is a definition, not an annotation: {schema}"
        );
    }

    #[test]
    fn oneof_semantic_defect_names_rule_and_position() {
        // R1: identical projected branches.
        let r1 = json!({
            "oneOf": [
                {"type": "object", "properties": {}},
                {"type": "object", "properties": {}}
            ]
        });
        let reason = oneof_semantic_defect(&r1).expect("R1 must fire");
        assert!(
            reason.starts_with("R1 identical branches 0 and 1 at root"),
            "unexpected R1 reason: {reason}"
        );

        // R2: two required-free object branches both match the empty
        // object.
        let r2 = json!({
            "oneOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}},
                {"type": "object", "properties": {"b": {"type": "string"}}}
            ]
        });
        let reason = oneof_semantic_defect(&r2).expect("R2 must fire");
        assert!(
            reason.starts_with("R2 2 non-discriminating branches at root"),
            "unexpected R2 reason: {reason}"
        );

        // R2 floor semantics (review 5811366579): floors cannot restore an
        // erased or absent cross-branch discriminator. `minProperties: 0`
        // is equivalent to omitting the keyword (JSON Schema §6.5.2); a
        // floor of 1 or more excludes `{}` but still leaves the pair
        // matching each other on every shared-root-valid instance above
        // the floors — required-free shapes flatten regardless of floor.
        let reason = oneof_semantic_defect(&r2).expect("R2 must fire");
        assert!(
            reason.starts_with("R2 2 non-discriminating branches at root"),
            "unexpected R2 reason: {reason}"
        );
        for floor in [0, 1, 2] {
            let r2_floored = json!({
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"a": {"type": "string"}},
                        "minProperties": floor
                    },
                    {
                        "type": "object",
                        "properties": {"b": {"type": "string"}},
                        "minProperties": floor
                    }
                ]
            });
            assert!(
                oneof_semantic_defect(&r2_floored).is_some(),
                "required-free branches are non-discriminating at floor {floor}"
            );
        }

        // R2 shared surviving group (review 5811598796): two object
        // branches whose surviving `required` groups are EQUAL lose
        // exactly-one for every instance — partially pruned groups keep
        // this shape (cross-branch discriminators dropped, the locally
        // shared requirement survives on both). The branches differ only
        // in a keyword the signature never reads (floors — review
        // 5811366579), so their property maps normalize equal and this
        // rule is what judges them. A branch that still declares a
        // differing OPTIONAL PROPERTY is validation surface and routes to
        // the pairwise admission arm instead (review 5886022727 — the
        // shared-group signature reads the whole property map); the
        // companion assertion below pins that such a shape is still a
        // defect, just a pairwise-named one.
        let r2_shared = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"c": {"type": "string"}},
                    "required": ["c"],
                    "minProperties": 1
                },
                {
                    "type": "object",
                    "properties": {"c": {"type": "string"}},
                    "required": ["c"],
                    "minProperties": 2
                }
            ]
        });
        let reason = oneof_semantic_defect(&r2_shared).expect("R2 shared group must fire");
        assert!(
            reason.starts_with("R2 2 branches share the required group"),
            "unexpected shared-group reason: {reason}"
        );
        let r2_shared_with_optional = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["c"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["c"]
                }
            ]
        });
        assert!(
            oneof_semantic_defect(&r2_shared_with_optional).is_some(),
            "a shared group with differing optional fields must still take a defect"
        );
        // Different groups stay untouched: an instance carrying one group
        // but not the other still matches exactly one.
        let r2_distinct = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["b"]
                }
            ]
        });
        assert_eq!(
            oneof_semantic_defect(&r2_distinct),
            None,
            "branches with different required groups must stay discriminating"
        );

        // R2 root-implied shared entries (review 5812238335): a vacuous
        // `{}` entry and an entry identical to the containing root's own
        // schema for the field both constrain nothing beyond the root for
        // root-valid instances — they normalize to absent and the equal
        // groups fire.
        let r2_root_implied = json!({
            "type": "object",
            "properties": {"c": {"type": "string"}},
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "c": {}},
                    "required": ["c"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["c"]
                }
            ]
        });
        assert!(
            oneof_semantic_defect(&r2_root_implied).is_some(),
            "root-implied shared entries must compare equal"
        );

        // R3: a dead inner oneOf kills its branch and propagates to the
        // root. The death is manufactured by the same normalization the
        // rehearsal runs, so the fixture is normalized first.
        let r3 = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "kind": {"const": "patch"},
                        "a": {"type": "string"},
                        "b": {"type": "string"}
                    },
                    "required": ["kind"],
                    "oneOf": [
                        // The inner required names must be genuinely
                        // dangling: the context-aware pruning keeps a
                        // required-only branch whose names resolve against
                        // the enclosing declared properties, so `a`/`b`
                        // (declared above) would survive and the union
                        // would not die. `zz1`/`zz2` resolve nowhere and
                        // prune into all-accepting `{}` on both sides.
                        {"type": "object", "required": ["zz1"]},
                        {"type": "object", "required": ["zz2"]}
                    ]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "noop"}},
                    "required": ["kind"]
                }
            ]
        });
        let mut normalized = r3;
        sanitize(&mut normalized);
        strip_annotation_keywords(&mut normalized);
        let reason = oneof_semantic_defect(&normalized).expect("R3 must fire");
        assert!(
            reason.starts_with("R3 branch 0 at root carries a dead inner union: R1"),
            "unexpected R3 reason: {reason}"
        );

        // A dead inner oneOf under a nested property propagates too, while
        // a property named `oneOf` is never misread as a union.
        let nested = json!({
            "type": "object",
            "properties": {
                "oneOf": {"type": "string"},
                "config": {
                    "oneOf": [
                        {"type": "object", "properties": {}},
                        {"type": "object", "properties": {}}
                    ]
                }
            }
        });
        let reason = oneof_semantic_defect(&nested).expect("the nested dead union must be found");
        assert!(
            reason.starts_with("R1 identical branches 0 and 1 at root.properties.*"),
            "unexpected nested reason: {reason}"
        );

        // Healthy unions and non-exactly-one composition stay usable.
        let healthy = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": "a"}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "b"}},
                    "required": ["kind"]
                }
            ]
        });
        assert_eq!(oneof_semantic_defect(&healthy), None);
        let anyof_duplicates = json!({
            "anyOf": [
                {"type": "object", "properties": {}},
                {"type": "object", "properties": {}}
            ]
        });
        assert_eq!(
            oneof_semantic_defect(&anyof_duplicates),
            None,
            "exactly-one rules do not apply to anyOf"
        );
    }

    // Round 18 (fresh r10 review): both branches declare BOTH fields and
    // only `required` differs — the shared-group signature normalizes
    // equal (each branch pulls the root-undeclared field in), so the
    // group key alone must tell the branches apart. The length-prefixed
    // encoding keyed ["a"] and ["b"] alike ("1\\u{1}"): the exactly-one
    // union read as one shared group and flattened, letting an object
    // carrying BOTH fields — which exactly-one must reject — onto the
    // wire. The key is the ordered-name vector itself now: same-length
    // different names key apart, the pairwise admission arm's group
    // discrimination proves the pair (a root-valid instance can omit
    // the right branch's name), and the genuine exactly-one union ships
    // verbatim.
    #[test]
    fn r2_same_length_different_required_names_key_apart() {
        let same_length = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
                    "required": ["b"]
                }
            ]
        });
        assert_eq!(
            oneof_semantic_defect(&same_length),
            None,
            "same-length different required names key different groups — the exactly-one union must not flatten"
        );
    }

    // The round-16 witness under the vector key: a separator-bearing
    // name and a two-name group are different vectors outright — the
    // collision the length-prefix encoded around is structurally gone,
    // and the pair stays discriminated (each branch names a different
    // required set).
    #[test]
    fn r2_separator_bearing_names_key_apart_from_multi_name_groups() {
        let separators = json!({
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a\u{1}b": {"type": "string"}},
                    "required": ["a\u{1}b"]
                },
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
                    "required": ["a", "b"]
                }
            ]
        });
        assert_eq!(
            oneof_semantic_defect(&separators),
            None,
            "a separator-bearing name and a two-name group are different vectors — the union stays discriminated"
        );
    }

    #[test]
    fn xai_sanitize_registry_path_flattens_minproperties_floored_cross_required_union() {
        // Reviews 5808313704 and 5811366579: the registry's preprocessing
        // (sanitize THEN canonicalize_schema, the exact production order of
        // tools/registry.rs:278-279) prunes both cross-branch required
        // groups; the surviving optional-property maps differ, R1 stays
        // silent, and no `minProperties` floor restores the erased
        // distinction — with floors 1 and 2 alike, every shared-root-valid
        // instance clearing the floors matches both alternatives and the
        // rest match neither, so exactly-one holds for no instance. The
        // full registry path must land on the flattening fallback, keeping
        // each original union's valid witness valid.
        for floor in [1, 2] {
            let mut schema = json!({
                "type": "object",
                "properties": {
                    "a": {"type": "string"},
                    "b": {"type": "string"}
                },
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"a": {"type": "string"}},
                        "required": ["b"],
                        "minProperties": floor
                    },
                    {
                        "type": "object",
                        "properties": {"b": {"type": "string"}},
                        "required": ["a"],
                        "minProperties": floor
                    }
                ]
            });
            sanitize(&mut schema);
            crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);

            let note = sanitize_for_xai_parameters(&mut schema);

            assert_eq!(schema["type"], "object");
            assert!(
                schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
                "the floored (floor {floor}) cross-required union must not reach the wire: {schema}"
            );
            assert!(
                schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
                "the root's shared properties must survive: {schema}"
            );
            assert_eq!(note, None);
            let validator = jsonschema::options()
                .with_draft(jsonschema::Draft::Draft202012)
                .build(&schema)
                .expect("the flattened schema must compile");
            // Floor 1's original witness needs one property; floor 2's needs
            // two — the second mirrors review 5811366579's {"a":"x","extra":"y"}.
            let witness = if floor == 1 {
                json!({"a": "x"})
            } else {
                json!({"a": "x", "extra": "y"})
            };
            assert!(
                validator.is_valid(&witness),
                "a valid instance of the original union must stay valid at floor {floor}: {schema}"
            );
        }
    }

    #[test]
    fn xai_sanitize_registry_path_flattens_shared_required_cross_branch_union() {
        // Review 5811598796: the registry preprocess drops the cross-branch
        // discriminators (b / a — not declared in the branch's own
        // properties) while the locally declared common requirement (c)
        // survives on BOTH branches. R1 is silent (the optional property
        // maps differ), the required-free R2 is silent, R3 is silent, and
        // the keep-required belt sees only the retained c — yet every
        // root-valid instance carries c and matches both alternatives, so
        // exactly-one holds for no instance. The full production order
        // (sanitize THEN canonicalize_schema, registry.rs:278-279) must
        // land on the flattening fallback, keeping {"a":"x","c":"z"} valid.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"},
                "c": {"type": "string"}
            },
            "required": ["c"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["b", "c"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["a", "c"]
                }
            ]
        });
        sanitize(&mut schema);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the shared-required union must not reach the wire: {schema}"
        );
        assert_eq!(
            schema["required"],
            json!(["c"]),
            "the root's own requirement must survive"
        );
        // Merged single-group disclosure (#143): the flattening pass now
        // discloses one surviving distinct required group instead of staying
        // silent below the two-group gate.
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `c`.")
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x", "c": "z"})),
            "a valid instance of the original union must stay valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_registry_path_flattens_root_implied_shared_required_union() {
        // Review 5812238335: the branch-local shared-field signatures
        // diverge (`c:{}` versus `c:{{"type":"string"}}`), but the
        // containing root itself requires `c` and declares it a string —
        // both constraints are implied by the root for every root-valid
        // instance, so the unequal signatures are equivalent and the
        // shared-group arm must fire. The full production order
        // (sanitize THEN canonicalize_schema, registry.rs:278-279) lands
        // on the flattening fallback, keeping {"a":"x","c":"z"} valid.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"},
                "c": {"type": "string"}
            },
            "required": ["c"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "c": {}},
                    "required": ["b", "c"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["a", "c"]
                }
            ]
        });
        sanitize(&mut schema);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the root-implied shared-required union must not reach the wire: {schema}"
        );
        assert_eq!(
            schema["required"],
            json!(["c"]),
            "the root's own requirement must survive"
        );
        // Merged single-group disclosure (#143): the flattening pass now
        // discloses one surviving distinct required group instead of staying
        // silent below the two-group gate.
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `c`.")
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x", "c": "z"})),
            "a valid instance of the original union must stay valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_registry_path_flattens_root_stronger_shared_required_union() {
        // Review 5812488975: the shared-group arm normalizes vacuous and
        // root-identical entries away, but a branch-local entry that is
        // STRICTLY WEAKER than the root's own schema for the field
        // (`{"type":"string"}` under a root `minLength: 2`) is neither, so
        // the signatures stay unequal and the equal surviving groups
        // (`[c]` on both branches after the cross-required prune) shipped.
        // The root is stronger than both branch constraints, so every
        // root-valid instance matches both alternatives and exactly-one
        // holds for no instance. The full production order (sanitize THEN
        // canonicalize_schema, registry.rs:278-279) must land on the
        // flattening fallback, keeping {"a":"x","c":"zz"} valid.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"},
                "c": {"type": "string", "minLength": 2}
            },
            "required": ["c"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "c": {}},
                    "required": ["b", "c"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}, "c": {"type": "string"}},
                    "required": ["a", "c"]
                }
            ]
        });
        sanitize(&mut schema);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "the root-stronger shared-required union must not reach the wire: {schema}"
        );
        assert_eq!(
            schema["required"],
            json!(["c"]),
            "the root's own requirement must survive"
        );
        assert_eq!(
            schema["properties"]["c"]["minLength"], 2,
            "the root's stronger constraint must survive the fallback: {schema}"
        );
        // Merged single-group disclosure (#143): the flattening pass now
        // discloses one surviving distinct required group instead of staying
        // silent below the two-group gate.
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `c`.")
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x", "c": "zz"})),
            "a valid instance of the original union must stay valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_union_whose_groups_the_root_already_requires() {
        // Review 5814012140: two object branches whose surviving required
        // groups differ ([a] versus [b]) pass every existing arm, but the
        // enclosing root REQUIRES both names — every root-valid instance
        // carries both groups and matches both alternatives, so exactly-one
        // holds for no instance while the union still ships unflattened.
        // The raw registered-tool path (no prune needed: both branches
        // declare the fields they require) must take the flattening
        // fallback. The pristine union itself admits nothing here, so the
        // final assertion checks FALLBACK USABILITY — the merged schema
        // keeps the instance valid — not original-input preservation
        // (review 5940770432's P3: only the transformed schema is
        // compiled; the instance was never valid against the pristine
        // union).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "required": ["a", "b"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["b"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "a union whose groups the root already requires must not reach the wire: {schema}"
        );
        assert_eq!(
            schema["required"],
            json!(["a", "b"]),
            "the root's own requirement must survive"
        );
        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `a` | `b`."),
            "the flattening fallback must keep the parameter-groups note the \
             branches' own declared groups support"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x", "b": "y"})),
            "the flattening fallback must keep the instance usable: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_union_beside_a_sibling_anyof_the_prune_guts() {
        // Review 5940770432: the object holding the judged union may also
        // carry a sibling composition. A raw-MCP `not` predicate declares
        // its `required` with no local `properties`, so the recursive prune
        // guts `not:{required:["z"]}` into `not:{}` — an alternative that
        // rejects EVERY instance. Both sibling alternatives then reject
        // every instance the inner oneOf's omission witness would carry,
        // while the bounded witness proof only reads the container's
        // `required`/`properties` entries. The container's own-level
        // `anyOf` is an unproven same-instance assertion, so the inner
        // union stays unproven and the whole root takes the flattening
        // fallback, whose merged root keeps the original instance usable:
        // the pristine root here accepts `{"a":"x"}`, and the gutted
        // pass-through would have shipped a schema admitting nothing.
        let branch = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["b"]
                }
            ],
            "anyOf": [
                {"not": {"required": ["z"]}},
                {"not": {"required": ["w"]}}
            ]
        });
        let mut schema = json!({
            "type": "object",
            "anyOf": [branch.clone(), branch]
        });

        let _ = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "a union beside an unproven sibling composition must not reach \
             the wire: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})),
            "the pristine root accepts this instance, so the flattened \
             fallback must keep it usable: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_union_whose_pins_a_sibling_anyof_voids() {
        // Review 5940770432's pin-arm form: the gutted sibling composition
        // voids the pin arm's witness the same way it voids the omission
        // witness — the pinned value the proof constructs is an instance
        // the `not:{}` alternatives reject, so the pair stays unproven and
        // the root takes the flattening fallback.
        let branch = json!({
            "type": "object",
            "properties": {"kind": {"type": "string"}},
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": "x"}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": "y"}},
                    "required": ["kind"]
                }
            ],
            "anyOf": [
                {"not": {"required": ["z"]}},
                {"not": {"required": ["w"]}}
            ]
        });
        let mut schema = json!({
            "type": "object",
            "anyOf": [branch.clone(), branch]
        });

        let _ = sanitize_for_xai_parameters(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(
            schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
            "a pin pair whose witness an unproven sibling composition \
             rejects must not reach the wire: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"kind": "x"})),
            "the pristine root accepts this pin, so the flattened fallback \
             must keep it usable: {schema}"
        );
    }

    #[test]
    fn xai_union_defect_walk_computes_each_subtree_once() {
        // Reviews 5814012140 and 5814046611: the R3 recursion plus the
        // outer keyword walk used to visit every branch subtree
        // independently, so each healthy nesting level doubled the work —
        // exponential on a linear-size document, run synchronously during
        // xAI request preparation for every tool-bearing request. The
        // walk memoizes per node, so the computation count stays at the
        // document's node count no matter how deep healthy unions nest.
        fn nested_union(depth: usize) -> Value {
            let child = if depth == 0 {
                // A plain leaf object: the deepest branch carries no
                // further union, and the walk must still have visited it
                // once per node, not once per ancestor path.
                json!({
                    "type": "object",
                    "properties": {"kind": {"const": "leaf"}},
                    "required": ["kind"]
                })
            } else {
                json!({
                    "type": "object",
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {
                                "kind": {"const": "A"},
                                "child": nested_union(depth - 1)
                            },
                            "required": ["kind"]
                        },
                        {
                            "type": "object",
                            "properties": {"kind": {"const": "B"}},
                            "required": ["kind"]
                        }
                    ]
                })
            };
            json!({
                "type": "object",
                "properties": {"child": child},
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"kind": {"const": "A"}, "child": {}},
                        "required": ["kind"]
                    },
                    {
                        "type": "object",
                        "properties": {"kind": {"const": "B"}},
                        "required": ["kind"]
                    }
                ]
            })
        }
        fn count_value_nodes(value: &Value) -> usize {
            match value {
                Value::Object(map) => 1 + map.values().map(count_value_nodes).sum::<usize>(),
                Value::Array(items) => 1 + items.iter().map(count_value_nodes).sum::<usize>(),
                _ => 1,
            }
        }
        // Both branches pin `kind` with disjoint consts and the enclosing
        // nodes never constrain the field, so every level is genuinely
        // discriminated — the walk must report healthy, not short-circuit
        // on a defect.
        let deep = nested_union(10);
        let (reason, computed) = oneof_semantic_defect_with_computations(&deep);
        assert_eq!(reason, None, "the deep healthy union must stay usable");
        assert!(
            computed <= count_value_nodes(&deep),
            "each subtree must be computed at most once: {computed} computations for {} nodes",
            count_value_nodes(&deep)
        );
    }

    #[test]
    fn xai_sanitize_flattens_union_whose_witness_fields_carry_further_constraints() {
        // The admission arms' witnesses are omission witnesses: they carry
        // the left branch's group plus everything the enclosing schema
        // requires. A witness is only provable when both shapes stay
        // structural and every carried field's entry is value-permissive —
        // a restrictive `additionalProperties` on the left branch, or a
        // `minLength` on a carried field's entry, could reject the
        // witness, and an unproven pair takes the flattening fallback
        // instead of shipping a possibly unsatisfiable union.
        let cases = [
            // The enclosing schema requires `g`; the left branch does not
            // declare it and closes its own property set, so the witness
            // (forced to carry `g`) cannot match it.
            json!({
                "type": "object",
                "properties": {
                    "a": {"type": "string"},
                    "b": {"type": "string"},
                    "g": {"type": "string"}
                },
                "required": ["g"],
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"a": {"type": "string"}},
                        "required": ["a"],
                        "additionalProperties": false
                    },
                    {
                        "type": "object",
                        "properties": {"b": {"type": "string"}},
                        "required": ["b"]
                    }
                ]
            }),
            // The left branch's carried field carries a `minLength` the
            // witness's type default does not satisfy.
            json!({
                "type": "object",
                "properties": {
                    "a": {"type": "string", "minLength": 5},
                    "b": {"type": "string"},
                    "g": {"type": "string"}
                },
                "required": ["g"],
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {"a": {"type": "string", "minLength": 5}},
                        "required": ["a"]
                    },
                    {
                        "type": "object",
                        "properties": {"b": {"type": "string"}},
                        "required": ["b"]
                    }
                ]
            }),
        ];
        for case in cases {
            let mut schema = case.clone();
            let note = sanitize_for_xai_parameters(&mut schema);
            assert_eq!(
                schema["type"], "object",
                "an unprovable-witness union must take the flattening fallback: {schema}"
            );
            assert!(
                schema.get("oneOf").is_none() && schema.get("anyOf").is_none(),
                "an unprovable-witness union must not reach the wire: {schema}"
            );
            let validator = jsonschema::options()
                .with_draft(jsonschema::Draft::Draft202012)
                .build(&schema)
                .expect("the flattened schema must compile");
            assert!(
                validator.is_valid(&json!({"a": "xxxxx", "b": "y", "g": "z"})),
                "a valid instance of the original union must stay valid: {case}"
            );
            assert_eq!(
                note.as_deref(),
                Some("Exactly one of these parameter groups must be provided: `a` | `b`."),
                "the flattening fallback keeps the parameter-groups note: {case}"
            );
        }
    }

    /// Review 4509283666: a pin that contradicts its own declared `type`
    /// admits NO instance, so it is not a witness-able pin. Both
    /// contradictory spellings — a `const` of the wrong type and an enum
    /// whose every member violates the type — must fail the pin arm and
    /// take the flattening fallback instead of shipping a union whose
    /// branch cannot be satisfied by any instance.
    #[test]
    fn xai_sanitize_takes_the_fallback_for_contradictory_pin_type_branch_pins() {
        let cases = [
            // const of the wrong type
            json!({
                "oneOf": [
                    {"type": "object", "properties": {"a": {"type": "string", "const": 42}}, "required": ["a"]},
                    {"type": "object", "properties": {"b": {"type": "string", "const": "keep"}}, "required": ["b"]}
                ]
            }),
            // enum whose members all violate the declared type
            json!({
                "oneOf": [
                    {"type": "object", "properties": {"a": {"type": "string", "enum": [1, 2]}}, "required": ["a"]},
                    {"type": "object", "properties": {"b": {"type": "string", "const": "keep"}}, "required": ["b"]}
                ]
            }),
            // empty enum: no value admits it at all
            json!({
                "oneOf": [
                    {"type": "object", "properties": {"a": {"enum": []}}, "required": ["a"]},
                    {"type": "object", "properties": {"b": {"type": "string", "const": "keep"}}, "required": ["b"]}
                ]
            }),
        ];
        for case in cases {
            let mut schema = case.clone();
            let note = sanitize_for_xai_parameters(&mut schema);
            assert!(
                schema.get("oneOf").is_none(),
                "a contradictory pin must fail the witness proof and take the flattening fallback: {schema}"
            );
            assert!(
                note.as_deref()
                    .is_some_and(|note| note.contains("parameter groups")),
                "the flattening fallback keeps the parameter-groups note: {case} -> {note:?}"
            );
        }
    }

    /// Review 4541468073 / 4541483630: `const` and a co-present `enum`
    /// constrain jointly, so a `const` outside its `enum`
    /// (`{"const":"a","enum":["b"]}`) admits NO instance and must not
    /// ground an omission witness. Branches whose pins contradict each
    /// other that way must fail the witness proof and take the flattening
    /// fallback instead of shipping a union no instance can satisfy — and
    /// a consistent `const` inside its `enum` must keep passing through.
    #[test]
    fn xai_sanitize_takes_the_fallback_for_const_outside_enum_branch_pins() {
        // Both branches pin a const their own enum excludes: neither admits
        // an instance, yet each const value is absent from the sibling's
        // enum, so a const-only witness proof would wrongly pass the pair.
        let mut both = json!({
            "oneOf": [
                {"type": "object", "properties": {"a": {"type": "string", "const": "first", "enum": ["second"]}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "string", "const": "second", "enum": ["first"]}}, "required": ["b"]}
            ]
        });
        let note = sanitize_for_xai_parameters(&mut both);
        assert!(
            both.get("oneOf").is_none(),
            "a const outside its enum admits no instance and must take the flattening fallback: {both}"
        );
        assert!(
            note.as_deref()
                .is_some_and(|note| note.contains("parameter groups")),
            "the flattening fallback keeps the parameter-groups note: {note:?}"
        );

        // One contradictory branch is enough: its pin proves nothing, so
        // the pair stays unproven and the union falls back.
        let mut one_sided = json!({
            "oneOf": [
                {"type": "object", "properties": {"a": {"type": "string", "const": "first", "enum": ["second"]}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "string", "const": "keep"}}, "required": ["b"]}
            ]
        });
        sanitize_for_xai_parameters(&mut one_sided);
        assert!(
            one_sided.get("oneOf").is_none(),
            "one contradictory pin must still fail the witness proof: {one_sided}"
        );

        // A const inside its enum is a consistent pin: a disjoint pair of
        // such pins keeps the documented pass-through.
        let mut consistent = json!({
            "oneOf": [
                {"type": "object", "properties": {"kind": {"const": "email", "enum": ["email", "web"]}}},
                {"type": "object", "properties": {"kind": {"const": "sms", "enum": ["sms", "web"]}}}
            ]
        });
        sanitize_for_xai_parameters(&mut consistent);
        let branches = consistent.get("oneOf").and_then(Value::as_array);
        assert!(
            branches.is_some_and(|branches| branches.len() == 2),
            "consistent const-in-enum pins must keep pass-through: {consistent}"
        );
    }

    #[test]
    fn xai_sanitize_takes_the_fallback_for_nested_composition_branch_witnesses() {
        // Review 4574653781: a branch may carry its own `anyOf` whose
        // entries require the OTHER field. The witness arms evaluate only
        // the outer `required`/`properties`, so both ordered pairs built an
        // apparent omission witness while the two branches were in fact
        // semantically equivalent — the retained union accepted nothing. An
        // unproven composition at the branch's own level keeps the pair
        // unproven and the union takes the protective flattening fallback,
        // whose merged object admits the instances the original contract
        // served.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {}, "b": {}},
                    "required": ["a"],
                    "anyOf": [
                        {"type": "object", "properties": {"b": {}}, "required": ["b"]},
                        {"type": "object", "properties": {"b": {}}, "required": ["b"]}
                    ]
                },
                {
                    "type": "object",
                    "properties": {"a": {}, "b": {}},
                    "required": ["b"],
                    "anyOf": [
                        {"type": "object", "properties": {"a": {}}, "required": ["a"]},
                        {"type": "object", "properties": {"a": {}}, "required": ["a"]}
                    ]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "the semantically equivalent union must not reach the wire: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "the shared root properties must survive the fallback: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x"})) && validator.is_valid(&json!({"b": "y"})),
            "the flattened fallback must keep both field forms usable: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_takes_the_fallback_for_numeric_pins_equal_under_schema_semantics() {
        // Review 4578150947: JSON Schema treats `1` and `1.0` as the same
        // number, while serde_json's derived equality compares across
        // integer/float variants as unequal. Two branches pinned to
        // `kind: {const: 1}` and `{const: 1.0}` with opposite
        // `dependentRequired` rules have valid original inputs, but the
        // deliberate dependent-keyword drop makes the branches equivalent —
        // and representation equality falsely proved them disjoint, keeping
        // the now-unsatisfiable `oneOf` on the wire. Pin membership must use
        // schema-semantic equality, so the pair stays unproven and the
        // flattening fallback ships a usable contract.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "kind": {"type": "integer"},
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": 1}, "a": {"type": "string"}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": 1.0}, "b": {"type": "string"}},
                    "required": ["kind"]
                }
            ],
            "dependentRequired": {"kind": ["a", "b"]}
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "the semantically equivalent numeric pins must not keep the union: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"kind": 1})),
            "a kind-only argument must stay usable after the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_keeps_distinct_big_integer_pins_discriminated() {
        // Review 4579521065: distinct integer pins such as 9007199254740992
        // and 9007199254740993 collapse to the same f64, so a rounding
        // comparison declared the real discriminator equal and flattened
        // the union — which retains only one pin and rejects the other
        // branch's previously valid input. Integers compare exactly, so
        // the union keeps pass-through with both branches, and a compiled
        // validator accepts either pin value.
        let mut schema = json!({
            "type": "object",
            "properties": {"kind": {"type": "integer"}},
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": 9007199254740992u64}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": 9007199254740993u64}},
                    "required": ["kind"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_some(),
            "exact integer pins are a real discriminator and must keep the union: {schema}"
        );
        assert_eq!(note, None);
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the shipped schema must compile");
        assert!(
            validator.is_valid(&json!({"kind": 9007199254740992u64}))
                && validator.is_valid(&json!({"kind": 9007199254740993u64})),
            "both branch inputs must stay valid: {schema}"
        );

        // An integer whose f64 conversion is lossy beside a float of the
        // same rounded value: equality is declined (fail closed), so the
        // equivalent-after-drop pair still takes the flattening fallback
        // instead of a collided proof.
        let mut collided = json!({
            "type": "object",
            "properties": {"kind": {"type": "integer"}, "a": {"type": "string"}},
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": 9007199254740993u64}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": 9.007199254740993e15}},
                    "required": ["kind"]
                }
            ],
            "dependentRequired": {"kind": ["a"]}
        });
        sanitize_for_xai_parameters(&mut collided);
        assert!(
            collided.get("oneOf").is_none(),
            "equality outside the exact-integer window must be declined, not collided: {collided}"
        );
    }

    #[test]
    fn xai_sanitize_keeps_the_broad_and_narrow_object_union_through() {
        // Review thread PRRT_kwDOTh_H9863sevQ: one branch constrains
        // nothing beyond objectness while the other requires `x` — the
        // union IS satisfiable (`{}` matches only the broad branch;
        // `{"x":"v"}` matches both and exactly-one rejects it). The
        // two-directional witness demand used to flatten this shape,
        // merging `x` into the root and silently widening the contract
        // (`{"x":"v"}` accepted, `{"x":3}` still accepted). The
        // broad-matcher arm keeps the union verbatim, so the original
        // accepted and rejected sets survive untouched.
        let mut schema = json!({
            "type": "object",
            "oneOf": [
                {"type": "object"},
                {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_some(),
            "the satisfiable broad+narrow union must keep pass-through: {schema}"
        );
        assert_eq!(note, None);
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the shipped schema must compile");
        assert!(
            validator.is_valid(&json!({})),
            "an object matching only the broad branch stays valid: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({"x": "v"})),
            "an object matching both branches stays rejected: {schema}"
        );
        assert!(
            validator.is_valid(&json!({"x": 3})),
            "an object failing the narrow branch's type stays valid: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_takes_the_fallback_when_mixed_number_equality_is_unknown() {
        // Review thread PRRT_kwDOTh_H9863shgR: `9007199254740994` and
        // `9.007199254740994e15` are mathematically equal but only their
        // f64 values agree — the integer exceeds the ±2^53 exact window,
        // so disjointness is NOT provable. A root `type: number` union
        // distinguishing these pins via branch-local `dependentSchemas`
        // loses that distinction when the dependent keywords drop; treating
        // the unknown comparison as disjoint "proved" a discriminator
        // between now-equivalent branches and shipped an unsatisfiable
        // union. Unknown equality keeps the pair unproven and the union
        // takes the flattening fallback.
        // The branches arrive at the admission arms with the dependent
        // keywords already stripped (the pass-through drops them with the
        // constraint note), so only the mixed-number pins remain to
        // distinguish them.
        let mut schema = json!({
            "type": "object",
            "properties": {"kind": {"type": "number"}, "a": {"type": "string"}},
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"kind": {"const": 9007199254740994u64}},
                    "required": ["kind"]
                },
                {
                    "type": "object",
                    "properties": {"kind": {"const": 9.007199254740994e15}},
                    "required": ["kind"]
                }
            ],
            "dependentRequired": {"kind": ["a"]}
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "an unknown mixed-number comparison must not prove disjointness: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_declines_the_nested_witness_when_the_root_forbids_the_containing_object() {
        // Review 5928255936 (P2): Arm3 proved the nested a/b omission witness
        // for `payload` without checking that any ROOT-valid object can carry
        // it. With the root requiring `flag` under `maxProperties: 1`, no
        // root-valid instance can hold `payload` beside `flag`, so every
        // root-valid object matches both projected branches (payload omitted)
        // and the preserved oneOf accepts nothing. The flattened fallback
        // keeps the flag-only arguments usable. The branches declare their
        // required names locally, which is what routes the pair into Arm3 at
        // all.
        let mut schema = json!({
            "type": "object",
            "properties": {"flag": {"type": "string"}},
            "required": ["flag"],
            "maxProperties": 1,
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "payload": {
                            "type": "object",
                            "properties": {"a": {"type": "string"}},
                            "required": ["a"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["payload"]}
                },
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "payload": {
                            "type": "object",
                            "properties": {"b": {"type": "string"}},
                            "required": ["b"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["payload"]}
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "a nested witness no root-valid object can carry must not keep the union: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"flag": "on"})),
            "the flag-only argument must stay valid under the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_declines_the_nested_witness_when_a_carried_field_has_disjoint_types() {
        // Review 5928255936 (P2, carried-field form): the root-level witness
        // object carries the branch's required names too. When the branch
        // and the root declare one of those names with disjoint types, no
        // concrete value satisfies both entries, so the containing object
        // cannot be constructed and the nested proof must not fire.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "flag": {"type": "string"},
                "extra": {"type": "string"}
            },
            "required": ["flag", "extra"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "extra": {"type": "number"},
                        "payload": {
                            "type": "object",
                            "properties": {"a": {"type": "string"}},
                            "required": ["a"]
                        }
                    },
                    "required": ["flag", "extra"],
                    "dependentRequired": {"flag": ["payload"]}
                },
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "extra": {"type": "number"},
                        "payload": {
                            "type": "object",
                            "properties": {"b": {"type": "string"}},
                            "required": ["b"]
                        }
                    },
                    "required": ["flag", "extra"],
                    "dependentRequired": {"flag": ["payload"]}
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "disjoint carried-field types must not keep the union: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"flag": "on", "extra": "s"})),
            "the root-valid argument must stay valid under the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_declines_the_nested_witness_when_the_root_anyof_forbids_the_field() {
        // Review 5928255936 (P2, root-composition form): the root's own
        // `anyOf` can forbid the containing field outright, so the bounded
        // keyword gate must treat a root carrying `anyOf` as outside the
        // witness model even though the field-entry checks alone would admit
        // the object. Every root-valid instance here is flag-only, which
        // matches both projected branches.
        let mut schema = json!({
            "type": "object",
            "properties": {"flag": {"type": "string"}},
            "required": ["flag"],
            "anyOf": [
                {"not": {"required": ["payload"]}},
                {"not": {"required": ["payload"], "properties": {"flag": {"type": "string"}}}}
            ],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "payload": {
                            "type": "object",
                            "properties": {"a": {"type": "string"}},
                            "required": ["a"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["payload"]}
                },
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "payload": {
                            "type": "object",
                            "properties": {"b": {"type": "string"}},
                            "required": ["b"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["payload"]}
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "a root anyOf forbidding the containing field must not keep the union: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"flag": "on"})),
            "the flag-only argument must stay valid under the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_declines_the_nested_witness_under_a_closed_root() {
        // Review 5928255936 (P2, closed-root form): with the root forbidding
        // undeclared properties, the branch-only `payload` field cannot exist
        // in any root-valid instance; the hypothetical payload object is not
        // a witness and the projected oneOf keeps no usable argument.
        let mut schema = json!({
            "type": "object",
            "properties": {"flag": {"type": "string"}},
            "required": ["flag"],
            "additionalProperties": false,
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "payload": {
                            "type": "object",
                            "properties": {"a": {"type": "string"}},
                            "required": ["a"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["payload"]}
                },
                {
                    "type": "object",
                    "properties": {
                        "flag": {"type": "string"},
                        "payload": {
                            "type": "object",
                            "properties": {"b": {"type": "string"}},
                            "required": ["b"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["payload"]}
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "a closed root must not keep a union whose witness is branch-only: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"flag": "on"})),
            "the flag-only argument must stay valid under the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_keeps_compound_pin_disjointness_unproven_for_unknown_children() {
        // Review 5916351834 (P2-1): the scalar mixed-number fix declines
        // equality outside the ±2^53 window, but the compound fall-through
        // negated recursive equality into a proof of disjointness. Wrapping
        // the same mathematically-equal pins in arrays
        // (`[9007199254740994i64]` vs `[9007199254740994.0]`) therefore
        // "proved" a discriminator between branches the rehearsal leaves
        // equivalent: the original `{"tag":[9007199254740994i64],"a":"x"}`
        // matches only the first branch, while every root-valid instance
        // matches both (dependencies dropped) or neither (scalar pins
        // differ) — the shipped oneOf accepts nothing. Compound disjointness
        // must be proved positively (shape mismatch or a provably-disjoint
        // child), never by negating an unknown.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "tag": {"type": "array"},
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"tag": {"const": [9007199254740994u64]}},
                    "required": ["tag"],
                    "dependentRequired": {"tag": ["a"]}
                },
                {
                    "type": "object",
                    "properties": {"tag": {"const": [9.007199254740994e15]}},
                    "required": ["tag"],
                    "dependentRequired": {"tag": ["b"]}
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "an unknown comparison inside compound pins must not prove disjointness: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"tag": [9007199254740994u64], "a": "x"})),
            "the original argument must stay valid under the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_declines_the_nested_witness_under_a_scalar_typed_root_field() {
        // Review 5916351834 (P2-2): Arm 3 proved the nested a/b omission
        // witness against the branch entries alone; the CONTAINING root
        // field's own value constraint never entered the proof. With the
        // root declaring `payload: {type: string}` while both branches
        // declare `payload` as objects carrying distinct required groups,
        // every root-valid instance either omits payload (matches both
        // branches) or carries a string payload (matches neither) — the
        // projected exactly-one accepts nothing, while the flattening
        // fallback keeps the root contract usable. The witness must be
        // root-valid: an object-shaped nested witness under a scalar-typed
        // root field takes the protective fallback.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "flag": {"type": "string"},
                "payload": {"type": "string"},
                "x": {"type": "string"},
                "y": {"type": "string"}
            },
            "required": ["flag"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "payload": {
                            "type": "object",
                            "properties": {"a": {"type": "string"}},
                            "required": ["a"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["x"]}
                },
                {
                    "type": "object",
                    "properties": {
                        "payload": {
                            "type": "object",
                            "properties": {"b": {"type": "string"}},
                            "required": ["b"]
                        }
                    },
                    "required": ["flag"],
                    "dependentRequired": {"flag": ["y"]}
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "a nested witness must stay root-valid under the containing field's constraint: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"flag": "on", "x": "x"})),
            "the root-valid instance must stay valid under the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_the_composition_broad_branch_pair() {
        // Review 4579889873: a branch whose only same-instance constraint
        // lives in its own `anyOf` has no top-level `required`/`properties`,
        // so the broad-matcher arm used to call it broad beside a
        // constrained sibling — but after normalization both branches
        // accept exactly the same objects and the preserved outer `oneOf`
        // accepts none. A broad branch must carry no own-level
        // composition; this pair takes the flattening fallback.
        let branch_with_anyof = |group: &str| {
            json!({
                "type": "object",
                "anyOf": [
                    {"type": "object", "properties": {group: {"type": "string"}}, "required": [group]},
                    {"type": "object", "properties": {group: {"type": "string"}}, "required": [group]}
                ]
            })
        };
        let mut schema = json!({
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "oneOf": [
                branch_with_anyof("x"),
                {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "the composition-broad pair must not keep the impossible union: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"x": "v"})),
            "the merged contract must keep the shared form usable: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_the_broad_pair_when_the_enclosing_requires_the_group() {
        // Review 4580074703: when the ENCLOSING schema requires the same
        // fields the constrained branch requires, every root-valid
        // instance matches both branches — the omission witness cannot be
        // root-valid — and the preserved union would accept nothing. The
        // broad-matcher arm must stay silent here and let the flattening
        // fallback ship a usable merged contract.
        let mut schema = json!({
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "required": ["x"],
            "oneOf": [
                {"type": "object"},
                {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "a group fully required by the enclosing schema leaves no exactly-one instance: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"x": "v"})),
            "the merged contract keeps the root-valid form usable: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_the_broad_pair_under_enclosing_floor_constraints() {
        // Review 4580299113: the omission witness can be impossible even
        // without an enclosing `required` — `minProperties: 1` beside
        // `additionalProperties: false` with only root property `x` forces
        // every root-valid instance to carry `x`, so the broad+narrow pair
        // matches both branches everywhere and the preserved union accepts
        // nothing. Enclosing schemas carrying instance-existence keywords
        // beyond the bounded shape keep the arm silent; the flattening
        // fallback ships the merged contract.
        let mut schema = json!({
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "minProperties": 1,
            "additionalProperties": false,
            "oneOf": [
                {"type": "object"},
                {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "an enclosing floor can make every omission impossible: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"x": "v"})),
            "the merged contract keeps the root-valid form usable: {schema}"
        );
    }

    /// Reviews 4509301139 and 4509370637: a required-free object pair whose
    /// `kind` const-pins are disjoint is a usable documented union — each
    /// pin value matches exactly one branch — so it must keep pass-through
    /// instead of being flattened (the fallback merges only the FIRST
    /// branch's `kind` pin into the root and would reject the `sms`
    /// variant). Both variants must survive verbatim.
    #[test]
    fn xai_sanitize_keeps_required_free_kind_discriminated_union_through() {
        let mut schema = json!({
            "oneOf": [
                {"type": "object", "properties": {"kind": {"const": "email"}}},
                {"type": "object", "properties": {"kind": {"const": "sms"}}}
            ]
        });

        let note = sanitize_for_xai_parameters(&mut schema);

        let branches = schema
            .get("oneOf")
            .and_then(Value::as_array)
            .expect("a pin-discriminated required-free union must keep pass-through: {schema}");
        assert_eq!(branches.len(), 2, "both variants must survive: {schema}");
        assert_eq!(
            branches[0]["properties"]["kind"]["const"],
            json!("email"),
            "the email variant must survive verbatim: {schema}"
        );
        assert_eq!(
            branches[1]["properties"]["kind"]["const"],
            json!("sms"),
            "the sms variant must not be flattened away: {schema}"
        );
        assert_eq!(note, None);
    }

    /// The exemption above must not open a wider door: a required-free
    /// branch whose pins are NOT disjoint from every sibling (or a pin
    /// set that only pairwise-discriminates, review 4511007764) still
    /// counts as non-discriminating or fails the pairwise admission, and
    /// the union takes the flattening fallback. `kind` enums `{a,b}`,
    /// `{b,c}`, `{a,c}` pass every ordered pair with per-pair witnesses
    /// yet admit no instance against all branches together.
    #[test]
    fn xai_sanitize_takes_the_fallback_when_no_single_witness_survives_all_branches() {
        let mut schema = json!({
            "oneOf": [
                {"type": "object", "properties": {"kind": {"enum": ["a", "b"]}}, "required": ["kind"]},
                {"type": "object", "properties": {"kind": {"enum": ["b", "c"]}}, "required": ["kind"]},
                {"type": "object", "properties": {"kind": {"enum": ["a", "c"]}}, "required": ["kind"]}
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "overlapping multi-branch pin sets must take the flattening fallback: {schema}"
        );

        // The required-free count layer refuses the same overlap too:
        // three required-free branches whose only pins overlap on `kind`
        // cannot all be exempt, so the count fires before any witness.
        let mut required_free = json!({
            "oneOf": [
                {"type": "object", "properties": {"kind": {"enum": ["a", "b"]}}},
                {"type": "object", "properties": {"kind": {"enum": ["b", "c"]}}},
                {"type": "object", "properties": {"kind": {"enum": ["a", "c"]}}}
            ]
        });
        sanitize_for_xai_parameters(&mut required_free);
        assert!(
            required_free.get("oneOf").is_none(),
            "overlapping required-free pins must take the flattening fallback: {required_free}"
        );
    }

    #[test]
    fn responses_sanitize_plain_object_has_no_constraint_note() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"}
            }
        });

        let note = sanitize_for_responses(&mut schema);

        assert_eq!(schema["type"], "object");
        assert_eq!(note, None);
    }

    #[test]
    fn xai_sanitize_flattens_union_whose_shared_witness_field_admits_no_common_value() {
        // The omission witness carries the left branch's group AND the
        // enclosing required once, so one value must satisfy BOTH entries
        // for the shared field. Two independently value-permissive entries
        // with disjoint types — the root's `c: string` beside each
        // branch's `c: number` — admit no such value, so every proof must
        // fail and the union takes the flattening fallback (review
        // 5886022727) instead of passing an unsatisfiable root union
        // through.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"},
                "c": {"type": "string"}
            },
            "required": ["c"],
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}, "c": {"type": "number"}},
                    "required": ["a", "c"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}, "c": {"type": "number"}},
                    "required": ["b", "c"]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert!(
            schema.get("oneOf").is_none(),
            "a joint-constraint union with disjoint shared types must take \
             the flattening fallback: {schema}"
        );
        assert_eq!(
            schema["properties"]["c"],
            json!({"type": "string"}),
            "the fallback keeps the root's usable c:string entry: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the flattened schema must compile");
        assert!(
            validator.is_valid(&json!({"a": "x", "c": "s"})),
            "the flattened fallback keeps a usable c:string object: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_flattens_object_union_under_a_declared_non_object_root_type() {
        // The eligibility guard reads the root's own declared type too: a
        // `string` root cannot satisfy an object branch, so pass-through
        // would ship a root with no valid instance (review 5886022727).
        // The compatibility fallback forces the object type and merges
        // the branch properties, keeping both fields usable.
        let mut schema = json!({
            "type": "string",
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                },
                {
                    "type": "object",
                    "properties": {"b": {"type": "string"}},
                    "required": ["b"]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        assert_eq!(
            schema["type"], "object",
            "a declared non-object root takes the compatibility fallback: {schema}"
        );
        assert!(
            schema.get("anyOf").is_none(),
            "the ineligible union is flattened: {schema}"
        );
        assert!(
            schema["properties"].get("a").is_some() && schema["properties"].get("b").is_some(),
            "both branch fields stay usable after the fallback: {schema}"
        );
    }

    #[test]
    fn xai_sanitize_keeps_optional_pin_discriminated_shared_group_union_through() {
        // Two branches sharing the required group `c` but pinning their
        // optional `kind` fields to different values ARE discriminated:
        // each tagged instance matches exactly one branch. The
        // shared-group signature must therefore read the branches'
        // optional entries too — declaring them equivalent takes the
        // fallback, the fallback keeps only one pin, and the other valid
        // variant is rejected with no note (review 5886022727).
        let mut schema = json!({
            "type": "object",
            "properties": {"c": {"type": "string"}},
            "oneOf": [
                {
                    "type": "object",
                    "properties": {"c": {"type": "string"}, "kind": {"const": "email"}},
                    "required": ["c"]
                },
                {
                    "type": "object",
                    "properties": {"c": {"type": "string"}, "kind": {"const": "sms"}},
                    "required": ["c"]
                }
            ]
        });

        sanitize_for_xai_parameters(&mut schema);

        let branches = schema
            .get("oneOf")
            .expect("a pin-discriminated shared-group union must ship: {schema}");
        assert_eq!(
            branches[0]["properties"]["kind"],
            json!({"const": "email"}),
            "the email variant must survive production preprocessing: {schema}"
        );
        assert_eq!(
            branches[1]["properties"]["kind"],
            json!({"const": "sms"}),
            "the sms variant must survive production preprocessing: {schema}"
        );
    }

    #[test]
    fn responses_constraint_note_is_sorted_and_deduped() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"},
                "c": {"type": "string"}
            },
            "oneOf": [
                {"required": ["b", "a", "a"]},
                {"required": ["c"]},
                {"required": ["a", "b"]}
            ]
        });

        let note = sanitize_for_responses(&mut schema);

        assert_eq!(
            note.as_deref(),
            Some("Exactly one of these parameter groups must be provided: `a` + `b` | `c`.")
        );
    }

    #[test]
    fn responses_constraint_note_covers_a_single_dropped_group() {
        // One distinct dropped group is still a dropped constraint: when
        // only one of the branches carries a required group, the flatten
        // relaxes that requirement and the note must fire — it used to be
        // suppressed below the two-group gate, hiding the loosening
        // entirely. The unconstrained object alternative accepts `{}`, so
        // the disclosure stays OPTIONAL — the wire schema permits omitting
        // the group, and a "must" hint would walk the model onto an
        // unnecessary path (review 4604994801).
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                },
                {"type": "object"}
            ]
        });

        let note = sanitize_for_responses(&mut schema);

        assert_eq!(schema["type"], "object");
        assert!(schema.get("anyOf").is_none());
        assert_eq!(
            note.as_deref(),
            Some("At least one of these parameter groups may be provided: `path`.")
        );
    }
}

/// Intersect a parent `type` with every nested `anyOf` branch. Branches with
/// a provably disjoint type are removed; an untyped `$ref` branch ships
/// verbatim only when its resolved target carries the parent type exactly —
/// any other `$ref` (unresolvable, strictly broader than the intersection,
/// or without a plain-string target type) aborts the whole node so
/// validation rejects the retained `type` + `anyOf` pair instead of a
/// branch whose parent constraint lost its wire carrier — array-form
/// `type` branches are narrowed to the intersection exactly, and
/// bool-schema branches are projected exactly (a `false` branch
/// is removed, a `true` branch collapses the union onto the parent type) so
/// a representable contract does not fail validation as a whole. A parent
/// type that conflicts with EVERY branch is reported as
/// [`KimiParameterSchemaError::ContradictoryParentUnion`] instead of leaving
/// an emptied union for validation to misreport as a resource failure.
/// `oneOf` is deliberately not rewritten.
pub fn sanitize_for_kimi(schema: &mut serde_json::Value) -> Result<(), KimiParameterSchemaError> {
    // Recursion protection for the walk below: the guard runs once here
    // instead of at every recursion node — re-walking the full subtree per
    // node made the pass O(n·d) with a transient allocation per node, and
    // the entry budgets already bound the root depth (round-6 review).
    // Mutations below can only add depth bounded by the input structure,
    // and `validate_mfjs_parameters` re-checks the final depth.
    if !schema_within_structural_depth_limit(schema) {
        return Ok(());
    }
    // Branch-level `$ref` projection resolves against the root `$defs`.
    // Snapshot them once (the lane's byte budget bounds the copy) so the
    // walk can read the author's declared targets without borrowing against
    // the in-flight mutations.
    let defs = schema
        .get("$defs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    sanitize_kimi_node(schema, &defs)
}

fn sanitize_kimi_node(
    schema: &mut serde_json::Value,
    defs: &serde_json::Map<String, Value>,
) -> Result<(), KimiParameterSchemaError> {
    if let Some(obj) = schema.as_object_mut() {
        for map_key in ["properties", "$defs"] {
            if let Some(children) = obj.get_mut(map_key).and_then(Value::as_object_mut) {
                for child in children.values_mut() {
                    sanitize_kimi_node(child, defs)?;
                }
            }
        }
        if let Some(items) = obj.get_mut("items") {
            sanitize_kimi_node(items, defs)?;
        }
        if let Some(additional) = obj.get_mut("additionalProperties")
            && additional.is_object()
        {
            sanitize_kimi_node(additional, defs)?;
        }

        let parent_type = obj.get("type").and_then(Value::as_str).map(str::to_string);
        if parent_type.is_some() && obj.get("anyOf").is_some_and(Value::is_array) {
            // Bool-schema branches fail MFJS validation verbatim and would
            // take the whole tool with them; the exact projections are
            // trivial. A `true` branch admits every instance, so the whole
            // union is the parent type alone and the union keyword goes —
            // an emptied union would itself fail validation. A `false`
            // branch contributes nothing and is dropped before the typed
            // walk; an all-`false` union is unsatisfiable and reports the
            // same contradiction the walk reports for a fully disjoint
            // union (round-4 review).
            let union_is_vacuous =
                obj.get("anyOf")
                    .and_then(Value::as_array)
                    .is_some_and(|branches| {
                        branches
                            .iter()
                            .any(|branch| matches!(branch, Value::Bool(true)))
                    });
            if union_is_vacuous {
                obj.remove("anyOf");
            } else if let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) {
                branches.retain(|branch| !branch.is_boolean());
                if branches.is_empty() {
                    return Err(KimiParameterSchemaError::ContradictoryParentUnion);
                }
                // All-or-nothing: a branch that cannot be projected exactly
                // (an unresolvable or over-broad `$ref`, an unrepresentable
                // `type` form) aborts the node, which is left as
                // `{type, anyOf}` for the validator's union-sibling whitelist
                // to reject — fail-closed with the whitelist's generic
                // sibling-violation diagnosis, not a bespoke one. The
                // projection is only written back when every branch carries
                // the exact intersection — a branch must never ship after
                // its parent constraint lost its wire carrier (round-5
                // review).
                if project_typed_union_branches(branches, parent_type.as_deref().unwrap(), defs)? {
                    obj.remove("type");
                }
            }
        }
        // The projection above runs BEFORE this descent: a branch killed by
        // its own nested union is dropped there, so the walk below never
        // enters a branch whose subtree is unsatisfiable — walking it first
        // raised `ContradictoryParentUnion` for the whole tool even though
        // the enclosing union keeps live branches (round-6 review).
        if let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) {
            // The typed-parent mapping does not run for a union without a
            // parent `type`, so its descent loop propagated a branch-level
            // contradiction tool-fatally although an exact surviving form
            // exists ({anyOf:[{type:"null"}]} and a bare null branch both
            // ship) — round-10 review. Apply the same mapping here: a branch
            // whose own subtree is provably unsatisfiable drops while any
            // sibling stays live, and the tool-fatal diagnosis stays
            // reserved for a union whose whole branch set dies.
            // A bare `false` branch admits nothing, so dropping it is the
            // exact intersection rather than a narrowing — and it would
            // otherwise fail the validator's bool-schema rejection
            // tool-fatally although the surviving branches ship. A `true`
            // branch admits everything, which no MFJS wire form expresses,
            // so it is left in place for the validator to fail closed
            // (round-13 review). The typed-parent arm above already
            // retained bools out, so this only ever fires on an untyped
            // union.
            branches.retain(|branch| !matches!(branch, Value::Bool(false)));
            if branches.is_empty() {
                return Err(KimiParameterSchemaError::ContradictoryParentUnion);
            }
            let mut dead: Vec<usize> = Vec::new();
            for (index, branch) in branches.iter_mut().enumerate() {
                match sanitize_kimi_node(branch, defs) {
                    Ok(()) => {}
                    Err(KimiParameterSchemaError::ContradictoryParentUnion) => {
                        dead.push(index);
                    }
                    Err(err) => return Err(err),
                }
            }
            if !dead.is_empty() {
                if dead.len() == branches.len() {
                    return Err(KimiParameterSchemaError::ContradictoryParentUnion);
                }
                // Set membership, not iterator consumption: the first
                // revision advanced a `Vec::into_iter` inside the closure, so
                // every comparison consumed the next dead index — a dead
                // branch at any position after 0 kept itself (and a mixed
                // dead list both kept dead branches and dropped live ones).
                // `dead` is ascending by construction (the loop pushes in
                // enumeration order).
                let dead_indices: std::collections::HashSet<usize> = dead.iter().copied().collect();
                let mut index = 0usize;
                branches.retain(|_branch| {
                    let keep = !dead_indices.contains(&index);
                    index += 1;
                    keep
                });
            }
        }
        if parent_type.is_some()
            && obj.get("anyOf").is_some()
            && obj
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
        {
            obj.remove("properties");
        }
    }
    Ok(())
}

/// Outcome of projecting one branch of a typed union onto the parent type.
#[derive(Debug)]
enum BranchProjection {
    /// The branch carries the exact intersection after in-place projection.
    Keep,
    /// The branch is provably disjoint from the parent type.
    Drop,
    /// The branch cannot be projected exactly; the enclosing union must be
    /// left verbatim so its retained `type` beside `anyOf` fails validation
    /// closed instead of a constraint-free branch shipping.
    AbortNode,
}

/// Project every branch of a typed union all-or-nothing. Returns whether the
/// projection applied: `false` means some branch could not be represented
/// exactly and the caller must leave the union's `type` in place (the
/// validator then rejects the `type`-beside-`anyOf` pair, fail-closed). A
/// provably disjoint branch is dropped; a union whose branches
/// all vanish reports
/// [`KimiParameterSchemaError::ContradictoryParentUnion`]. The projected
/// branches are only written back once every branch projected, so an abort
/// never leaves a half-projected union behind.
fn project_typed_union_branches(
    branches: &mut Vec<Value>,
    parent_type: &str,
    defs: &serde_json::Map<String, Value>,
) -> Result<bool, KimiParameterSchemaError> {
    let original = branches.clone();
    let mut kept = Vec::with_capacity(original.len());
    for mut branch in original {
        match intersect_kimi_branch_type(&mut branch, parent_type, defs) {
            Ok(BranchProjection::Keep) => kept.push(branch),
            Ok(BranchProjection::Drop) => {}
            Ok(BranchProjection::AbortNode) => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    if kept.is_empty() {
        return Err(KimiParameterSchemaError::ContradictoryParentUnion);
    }
    *branches = kept;
    Ok(true)
}

/// Project a `$ref` branch of a typed union. The wire allows `$ref` only
/// beside annotations and `type` only beside the union keyword, so the
/// parent constraint has no carrier of its own: it survives only inside the
/// resolved target. An untyped `$ref` therefore ships verbatim when its
/// target provably carries the intersection, drops when it is provably
/// disjoint, and aborts the node whenever exactness cannot be proven
/// (round-5 review: verbatim-keeping used to widen the wire).
fn project_ref_branch(
    obj: &mut serde_json::Map<String, Value>,
    parent_type: &str,
    defs: &serde_json::Map<String, Value>,
) -> Result<BranchProjection, KimiParameterSchemaError> {
    let Some(target) = obj
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|reference| resolve_kimi_ref_target(defs, reference))
    else {
        return Ok(BranchProjection::AbortNode);
    };
    match target.get("type").and_then(Value::as_str) {
        Some(target_type) => match intersect_schema_types(parent_type, target_type) {
            // The target itself carries the intersection exactly: the
            // reference ships verbatim (the shape round-4 pinned).
            Some(effective) if effective == target_type => Ok(BranchProjection::Keep),
            // The intersection is strictly narrower than the target; no
            // verbatim spelling is exact, so the node aborts closed.
            Some(_) => Ok(BranchProjection::AbortNode),
            None => Ok(BranchProjection::Drop),
        },
        // A target without a plain-string `type` cannot prove exactness.
        None => Ok(BranchProjection::AbortNode),
    }
}

/// Resolve a branch-level `#/$defs/<name>` reference against the root
/// `$defs`, admitting one decoded single-name segment exactly like
/// [`resolve_mfjs_reference`] does (round-4 review).
fn resolve_kimi_ref_target<'a>(
    defs: &'a serde_json::Map<String, Value>,
    reference: &str,
) -> Option<&'a Value> {
    let name = reference.strip_prefix("#/$defs/")?;
    let decoded = name.replace("~1", "/").replace("~0", "~");
    if decoded.is_empty() || decoded.contains('/') {
        return None;
    }
    defs.get(&decoded).filter(|target| target.is_object())
}

/// Apply a same-instance parent type to one branch of a typed union. Nested
/// unions receive the constraint recursively instead of gaining an invalid
/// `type + anyOf` pair. An untyped `$ref` branch is projected through its
/// resolved target (see [`project_ref_branch`]); a `$ref` that already
/// carries a `type` keeps the plain typed-branch path, where a disjoint
/// spelling is dropped and a satisfiable one is stamped for the validator's
/// ref-sibling whitelist to judge. Array-form `type` members are narrowed to
/// their exact intersection with the parent instead of shipping un-narrowed.
/// Bool-schema branches are projected exactly: `false` admits no instance
/// and is removed, `true` admits every instance so the union collapses onto
/// its effective type. A branch that cannot be projected exactly reports
/// [`BranchProjection::AbortNode`]; a branch whose own nested union has no
/// live branch left is itself unsatisfiable and drops from the enclosing
/// union, which surfaces the
/// [`KimiParameterSchemaError::ContradictoryParentUnion`] diagnosis only
/// when no live branch remains there.
fn intersect_kimi_branch_type(
    branch: &mut Value,
    parent_type: &str,
    defs: &serde_json::Map<String, Value>,
) -> Result<BranchProjection, KimiParameterSchemaError> {
    let Some(obj) = branch.as_object_mut() else {
        // Non-object branches stay for the validator to reject verbatim.
        return Ok(BranchProjection::Keep);
    };
    if obj.contains_key("$ref") && !obj.contains_key("type") {
        return project_ref_branch(obj, parent_type, defs);
    }
    let type_node = obj.get("type").cloned();
    let effective_type = match type_node.as_ref() {
        Some(Value::String(branch_type)) => {
            match intersect_schema_types(parent_type, branch_type) {
                Some(effective) => effective.to_string(),
                None => return Ok(BranchProjection::Drop),
            }
        }
        Some(Value::Array(members)) => {
            // Exact projection of an array-form `type`: narrow to the single
            // MFJS carrier the surviving members share. Every survivor is
            // either the parent type itself or a strictly narrower subtype,
            // so the broadest survivor — the parent whenever any member
            // survives as it — subsumes the rest, and the branch stamps that
            // plain string. Re-shipping the narrowed array failed MFJS
            // validation outright (`MissingType` standalone, the
            // union-sibling whitelist beside a nested `anyOf`), dropping the
            // whole tool (round-6 review); verbatim-keeping used to ship the
            // branch un-narrowed, dropping the parent constraint (round-5
            // review, same class as the `$ref` carrier hole). Falling
            // through — instead of returning early — lets a nested union
            // take the same projection the plain-string path uses, so
            // `type` never ships beside the union keyword.
            let mut survivor: Option<String> = None;
            for member in members {
                match member.as_str() {
                    Some(member_type) => {
                        if let Some(effective) = intersect_schema_types(parent_type, member_type) {
                            let effective = effective.to_string();
                            if effective == parent_type {
                                survivor = Some(effective);
                                break;
                            }
                            match &survivor {
                                Some(existing) if *existing != effective => {
                                    // Unreachable over the JSON type lattice:
                                    // only the parent subsumes a narrowed
                                    // survivor. Fail closed rather than pick.
                                    return Ok(BranchProjection::AbortNode);
                                }
                                _ => survivor = Some(effective),
                            }
                        }
                    }
                    None => return Ok(BranchProjection::AbortNode),
                }
            }
            match survivor {
                Some(effective_type) => effective_type,
                None => return Ok(BranchProjection::Drop),
            }
        }
        // An unrepresentable `type` form cannot be intersected exactly.
        Some(_) => return Ok(BranchProjection::AbortNode),
        None => parent_type.to_string(),
    };
    if obj.get("anyOf").is_some_and(Value::is_array) {
        // Both bool spellings fail MFJS validation verbatim and would take
        // the whole tool with them, while the exact projections are trivial:
        // a `true` branch makes the union admit everything, so the branch is
        // exactly its effective type and the union keyword goes; a `false`
        // branch contributes nothing and is dropped before the typed walk —
        // an all-`false` union is unsatisfiable and reports the same
        // contradiction the walk reports for a fully disjoint union
        // (round-4 review).
        let union_is_vacuous = obj
            .get("anyOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                branches
                    .iter()
                    .any(|branch| matches!(branch, Value::Bool(true)))
            });
        if union_is_vacuous {
            obj.remove("anyOf");
            obj.insert("type".into(), Value::String(effective_type));
            return Ok(BranchProjection::Keep);
        }
        if let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) {
            branches.retain(|branch| !branch.is_boolean());
            if branches.is_empty() {
                // Every nested branch was a provably disjoint `false`, so
                // this branch admits no instance under the parent: it drops
                // from the enclosing union instead of failing the whole
                // tool. The walk that owns the enclosing union surfaces
                // `ContradictoryParentUnion` only when no live branch
                // remains (round-6 review).
                return Ok(BranchProjection::Drop);
            }
            match project_typed_union_branches(branches, &effective_type, defs) {
                Ok(true) => {}
                Ok(false) => return Ok(BranchProjection::AbortNode),
                Err(KimiParameterSchemaError::ContradictoryParentUnion) => {
                    // The nested walk only reports this when every nested
                    // branch was provably disjoint, so this branch is
                    // unsatisfiable under the parent and drops exactly; the
                    // enclosing union keeps its live branches and reports
                    // the diagnosis itself if none remain.
                    return Ok(BranchProjection::Drop);
                }
                Err(error) => return Err(error),
            }
        }
        obj.remove("type");
    } else {
        obj.insert("type".into(), Value::String(effective_type));
    }
    Ok(BranchProjection::Keep)
}

/// A safe, provider-facing reason that Kimi parameters could not be emitted.
///
/// These diagnostics deliberately never include the schema or `$ref` value:
/// tool schemas can be supplied by MCP servers and may contain private data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KimiParameterSchemaError {
    #[error("Moonshot function parameters root must be a JSON object schema")]
    RootMustBeObject,
    #[error("Moonshot function parameters contain an unsupported root reference")]
    UnsupportedRootReference,
    #[error("Moonshot function parameters contain an unresolved internal root reference")]
    UnresolvedRootReference,
    #[error("Moonshot function parameters contain a cyclic internal root reference")]
    CyclicRootReference,
    #[error("Moonshot function parameters root reference must resolve to an object schema")]
    ReferencedRootMustBeObject,
    #[error("Moonshot function parameters contain unsupported nested allOf composition")]
    UnsupportedNestedAllOf,
    #[error("Moonshot function parameters contain conflicting nested union composition")]
    ConflictingNestedUnion,
    #[error("Moonshot function parameters contain a contradictory union branch")]
    ContradictoryParentUnion,
    #[error("Moonshot function parameters contain an unsupported const literal")]
    UnsupportedConstLiteral,
    #[error("Moonshot function parameters contain conflicting literal constraints")]
    ConflictingLiteralConstraint,
    #[error("Moonshot function parameters contain an invalid nullable marker")]
    InvalidNullable,
    #[error("Moonshot function parameters contain an unsupported MFJS keyword")]
    UnsupportedKeyword,
    #[error("Moonshot function parameters contain an invalid MFJS schema node")]
    InvalidSchemaNode,
    #[error("Moonshot function parameters contain an invalid MFJS keyword value")]
    InvalidKeywordValue,
    #[error("Moonshot function parameters contain an invalid MFJS reference")]
    InvalidReference,
    #[error("Moonshot function parameters contain an MFJS schema without a concrete type")]
    MissingType,
    #[error("Moonshot function parameters exceed an MFJS resource limit")]
    ResourceLimitExceeded,
    #[error("Moonshot function parameters contain a non-terminating MFJS reference")]
    NonTerminatingReference,
}

/// Normalize a complete Kimi / Moonshot `function.parameters` object.
///
/// Function parameters must have a plain object root in the strict pipeline.
/// Every root union is rejected, including a union reached through `$ref`;
/// no Responses-style property merge or first-wins flattening is applied.
/// Internal root `$ref` values are inlined only when neither the root nor a
/// chained reference carries siblings that could be lost or override it.
///
/// One pipeline serves every Moonshot route (api.moonshot.cn / ai platform,
/// api.kimi.com and api.kimi.ai coding endpoints): the documents behind those
/// routes all point at the same MFJS specification, so the wire contract is
/// uniform. Pure annotations outside that specification are stripped. Real
/// constraints and composition without an exact supported representation
/// reject the tool instead of being dropped into a wider schema.
///
/// Unsupported, unresolved, cyclic, and non-object root references fail
/// closed with a non-secret diagnostic instead of being sent to Moonshot.
///
/// MFJS differences from JSON Schema:
/// <https://github.com/MoonshotAI/walle/blob/main/docs/mfjs-walle-vs-draft-2020-12.md>
pub fn sanitize_for_kimi_parameters(
    parameters: &mut Value,
) -> Result<(), KimiParameterSchemaError> {
    if !schema_within_mfjs_local_budgets(parameters) {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    // Work on a clone so a rejected schema remains byte-for-byte unchanged for
    // callers that retain the catalog and retry against another provider.
    let mut candidate = parameters.clone();
    sanitize_kimi_parameters_candidate(&mut candidate)?;
    validate_mfjs_parameters(&candidate)?;
    *parameters = candidate;
    Ok(())
}

fn sanitize_kimi_parameters_candidate(
    parameters: &mut Value,
) -> Result<(), KimiParameterSchemaError> {
    if contains_dependent_keywords(parameters) {
        return Err(KimiParameterSchemaError::UnsupportedKeyword);
    }
    let Some(root) = parameters.as_object() else {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    };
    // OpenAPI 3.1 spells root types as arrays. The exact landings are the
    // singleton object form and the Pydantic-Optional `["object","null"]`
    // spelling — whose null member is the same dead-at-root case the root
    // nullable arm inside the normalize pass drops exactly (function
    // arguments are wire objects; null was never a valid wire instance at
    // the root). Any other member set has no exact root form and keeps
    // failing closed (round-15 review: the property-level array expansion
    // is exact, but this gate ran ahead of it, so the round-14 expansion
    // claim was false at the root).
    let mut root_type_landing: Option<Value> = None;
    if let Some(Value::Array(members)) = root.get("type") {
        let names: Vec<&str> = members.iter().filter_map(Value::as_str).collect();
        if names.len() != members.len() {
            return Err(KimiParameterSchemaError::RootMustBeObject);
        }
        root_type_landing = match names.as_slice() {
            ["object"] => Some(Value::String("object".to_string())),
            ["object", "null"] | ["null", "object"] => Some(serde_json::json!({
                "type": "object",
                "nullable": true
            })),
            _ => return Err(KimiParameterSchemaError::RootMustBeObject),
        };
    }
    if let Some(landing) = root_type_landing {
        let root_mut = parameters
            .as_object_mut()
            .ok_or(KimiParameterSchemaError::RootMustBeObject)?;
        if let Some(nullable) = landing.get("nullable") {
            root_mut.insert("nullable".to_string(), nullable.clone());
        }
        root_mut.insert(
            "type".to_string(),
            landing
                .get("type")
                .cloned()
                .unwrap_or_else(|| Value::String("object".to_string())),
        );
    }
    if parameters
        .get("type")
        .is_some_and(|schema_type| schema_type != "object")
    {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    }

    // Annotations go first. Every structural pass below judges or merges
    // around a node's siblings: the union-node whitelist in
    // `normalize_kimi_compatibility` refused a retained union that carried a
    // `title`, and the nullable/single-branch collapses merge a branch's
    // keys into its parent — so an annotation reaching those passes dropped
    // every Python-SDK/Pydantic tool with an optional or union parameter,
    // whose generated schemas stamp `title` on every node (round-9 review
    // P1-1). Only annotations are removed: bounds and dependent keywords are
    // real constraints, so they remain for validation to reject rather than
    // being stripped into a wider schema.
    strip_mfjs_advisory_keywords(parameters);
    inline_internal_kimi_root_ref(parameters)?;
    inline_resolvable_kimi_nested_refs(parameters);
    // Root composition is not rejected here: `normalize_kimi_compatibility`
    // first collapses exact singleton unions onto their branch (an
    // `anyOf:[object]` root is the equivalent plain object and must not be
    // dropped — the final root checks below still reject every surviving
    // union), so an early rejection would preempt the collapse (review
    // 4689524141).
    normalize_kimi_compatibility(parameters, true, false)?;
    sanitize_for_kimi(parameters)?;
    remove_empty_mfjs_items_schemas(parameters);

    let Some(root) = parameters.as_object_mut() else {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    };
    if root.contains_key("oneOf") || root.contains_key("allOf") || root.contains_key("$ref") {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    }
    if root.contains_key("anyOf") || root.get("type").and_then(Value::as_str) != Some("object") {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    }
    root.entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));

    Ok(())
}

fn contains_dependent_keywords(schema: &Value) -> bool {
    match schema {
        Value::Object(obj) => {
            if obj.contains_key("dependentRequired") || obj.contains_key("dependentSchemas") {
                return true;
            }
            obj.iter().any(|(key, child)| {
                if matches!(key.as_str(), "default" | "enum" | "const" | "examples") {
                    return false;
                }
                // Name → schema maps: `dependencies` joins the arm so its
                // object-form entries' schemas reach the scan — the generic
                // arm skipped an entry keyed `default`/`enum`/`const`/
                // `examples` as instance data and missed the nested
                // dependent keyword that the strip pass (same walk set)
                // removes, leaving the note unsurfaced.
                if matches!(
                    key.as_str(),
                    "properties" | "$defs" | "definitions" | "patternProperties" | "dependencies"
                ) {
                    return child
                        .as_object()
                        .is_some_and(|map| map.values().any(contains_dependent_keywords));
                }
                contains_dependent_keywords(child)
            })
        }
        Value::Array(items) => items.iter().any(contains_dependent_keywords),
        _ => false,
    }
}

/// Remove the advisory keywords the MFJS specification does not support from
/// every schema node of a Kimi parameters document.
///
/// Only lossless annotations (`title`, `$comment`, `$id`) are removed. The
/// specification's supported keyword set is closed, and min/max bounds are
/// validation constraints rather than advisory hints: they stay in the
/// document so `validate_mfjs_parameters` rejects them. Pattern, format,
/// prefixItems, exclusive bounds, and unsupported composition fail the same
/// way. Source-comparison note: walle's `FutureKeywords` are not a shipping
/// basis for widening this whitelist.
///
/// The traversal visits schema positions only, never instance data beneath
/// `default`, `enum`, or `const`.
///
/// The traversal matches `remove_empty_mfjs_items_schemas`: property values,
/// `$defs` entries, `anyOf`/`oneOf`/`allOf` branches, object-form
/// `additionalProperties`, and `items` are the schema-value positions.
/// `oneOf`/`allOf` branches are visited because this runs before
/// `normalize_kimi_compatibility`, whose nullable and single-branch
/// collapses merge such a branch's keys into its parent: an annotation
/// inside the branch would otherwise survive the merge to the validator.
/// Schema values under keywords MFJS rejects outright (`contains`,
/// `prefixItems`, `patternProperties`, `not`, `if`/`then`/`else`,
/// `propertyNames`, `unevaluatedProperties`, `unevaluatedItems`) need no
/// visit: the keyword itself fails closed at validation.
fn strip_mfjs_advisory_keywords(value: &mut Value) {
    const ADVISORY_KEYWORDS: [&str; 3] = ["title", "$comment", "$id"];
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if let Some(properties) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for child in properties.values_mut() {
            strip_mfjs_advisory_keywords(child);
        }
    }
    if let Some(definitions) = obj.get_mut("$defs").and_then(Value::as_object_mut) {
        for child in definitions.values_mut() {
            strip_mfjs_advisory_keywords(child);
        }
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = obj.get_mut(keyword).and_then(Value::as_array_mut) {
            for branch in branches.iter_mut() {
                strip_mfjs_advisory_keywords(branch);
            }
        }
    }
    if let Some(additional) = obj.get_mut("additionalProperties")
        && additional.is_object()
    {
        strip_mfjs_advisory_keywords(additional);
    }
    if let Some(items) = obj.get_mut("items") {
        strip_mfjs_advisory_keywords(items);
    }
    for keyword in ADVISORY_KEYWORDS {
        obj.shift_remove(keyword);
    }
}

/// Drop every empty `items` schema node (`"items": {}`) from a Kimi
/// parameters document.
///
/// Empty-schema nodes sit exactly where schema values live: property values,
/// `items`, object-form `additionalProperties`, `anyOf` branches, and `$defs`
/// entries. `properties` itself is a name map, so its own emptiness is legal
/// and only its values are visited. `oneOf` needs no visit: normalization
/// either merges a single branch exactly or rejects the composition.
/// Schema values under keywords MFJS rejects (`contains`, `prefixItems`,
/// `patternProperties`, `not`, `if`/`then`/`else`, `propertyNames`,
/// `unevaluatedProperties`, `unevaluatedItems`, nested `allOf`, tuple-form
/// `items`) need no visit: the keyword itself fails closed —
/// `UnsupportedKeyword` at validation for the unlisted keywords,
/// `UnsupportedNestedAllOf` for a nested `allOf` and `InvalidSchemaNode`
/// for tuple-form `items` already in `normalize_kimi_compatibility` —
/// before a stranded empty `items` node inside one could matter.
/// `dependentSchemas` is rejected before this traversal runs.
///
/// Children are visited before the node's own `items` check so a nested
/// repair can empty the parent (`"items": {"items": {}}` is vacuously true
/// once the inner keyword is gone, so dropping the outer keyword is still
/// semantics-preserving). Every removal keeps the document equivalent: an
/// absent `items` keyword already means unconstrained items, so a legal
/// document passes through unchanged.
fn remove_empty_mfjs_items_schemas(value: &mut Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if let Some(properties) = obj.get_mut("properties").and_then(Value::as_object_mut) {
        for child in properties.values_mut() {
            remove_empty_mfjs_items_schemas(child);
        }
    }
    if let Some(definitions) = obj.get_mut("$defs").and_then(Value::as_object_mut) {
        for child in definitions.values_mut() {
            remove_empty_mfjs_items_schemas(child);
        }
    }
    if let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) {
        for branch in branches.iter_mut() {
            remove_empty_mfjs_items_schemas(branch);
        }
    }
    if let Some(additional) = obj.get_mut("additionalProperties")
        && additional.is_object()
    {
        remove_empty_mfjs_items_schemas(additional);
    }
    if let Some(items) = obj.get_mut("items") {
        remove_empty_mfjs_items_schemas(items);
    }
    if obj
        .get("items")
        .is_some_and(|items| items.as_object().is_some_and(Map::is_empty))
    {
        obj.shift_remove("items");
    }
}

fn inline_internal_kimi_root_ref(parameters: &mut Value) -> Result<(), KimiParameterSchemaError> {
    let Some(document_root) = parameters.as_object() else {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    };
    // The snapshot deep-clone only pays for itself once a root `$ref`
    // exists; the common ref-free document must not pay it to find out
    // (round-16 review).
    if !document_root.contains_key("$ref") {
        return Ok(());
    }
    let document = parameters.clone();
    let Some(root_ref) = document_root.get("$ref") else {
        return Ok(());
    };
    let annotation = |key: &str| matches!(key, "description" | "title" | "$id" | "$comment");
    let instance_data = |key: &str| matches!(key, "default" | "enum" | "const");
    if document_root
        .keys()
        .any(|key| key != "$ref" && key != "$defs" && !annotation(key) && !instance_data(key))
    {
        return Err(KimiParameterSchemaError::UnsupportedRootReference);
    }
    let Some(mut reference) = root_ref.as_str() else {
        return Err(KimiParameterSchemaError::UnsupportedRootReference);
    };

    let mut visited = HashSet::new();
    let resolved = loop {
        if !reference.starts_with("#/") {
            return Err(KimiParameterSchemaError::UnsupportedRootReference);
        }
        if !visited.insert(reference.to_string()) {
            return Err(KimiParameterSchemaError::CyclicRootReference);
        }
        let target = document
            .pointer(&reference[1..])
            .ok_or(KimiParameterSchemaError::UnresolvedRootReference)?;
        let target = target
            .as_object()
            .ok_or(KimiParameterSchemaError::ReferencedRootMustBeObject)?;
        if let Some(next_ref) = target.get("$ref") {
            // Intermediate descriptions are annotations too, but silently
            // dropping them would lose tool guidance. Keep the strict path
            // simple: chained references must be bare references.
            if target.len() != 1 {
                return Err(KimiParameterSchemaError::UnsupportedRootReference);
            }
            reference = next_ref
                .as_str()
                .ok_or(KimiParameterSchemaError::UnsupportedRootReference)?;
            continue;
        }
        if target.get("type").and_then(Value::as_str) != Some("object") {
            return Err(KimiParameterSchemaError::ReferencedRootMustBeObject);
        }
        if target.contains_key("$defs") {
            return Err(KimiParameterSchemaError::UnsupportedRootReference);
        }
        break target.clone();
    };

    let mut inlined = resolved;
    for (key, value) in document_root {
        if key == "$defs" || annotation(key) {
            inlined.insert(key.clone(), value.clone());
        } else if instance_data(key) {
            // Instance data is a constraint (a node default/enum/const binds
            // the accepted instances), so a target that already carries the
            // same key composes only when the two agree exactly; a conflict
            // keeps the fail-closed rejection (round-14 review: the root
            // `$ref` + `default` spelling is exact once inlined).
            match inlined.get(key.as_str()).cloned() {
                None => {
                    inlined.insert(key.clone(), value.clone());
                }
                Some(existing) if schema_value_comparison(&existing, value) == Some(true) => {}
                Some(_) => return Err(KimiParameterSchemaError::UnsupportedRootReference),
            }
        }
    }
    *parameters = Value::Object(inlined);
    Ok(())
}

/// Sufficient pairwise-exclusion proofs for the oneOf → `anyOf` rewrite.
/// An instance matching two branches at once must contain every field both
/// branch `required` groups name, so a pair is provably disjoint when:
///
/// (a) one branch REQUIRES a field the other forbids — the other closes its
///     property set with `additionalProperties: false` and does not declare
///     that field; or
/// (b) both branches REQUIRE the same field and pin it to disjoint
///     `enum`/`const` sets (`kind: {"const":"cat"}` vs `{"const":"dog"}`).
///
/// Any pair without a proof keeps the whole union fail-closed: the xAI
/// walk's pairwise machinery is deliberately NOT reused here — it models
/// instances over the enclosing object's shared property domain, which for
/// a branch-local union is empty and would vacuously "prove" branches whose
/// overlap comes from branch-internal properties. The two rules above are
/// weaker but sound, and they cover the realistic discriminated shapes.
fn oneof_branches_pairwise_disjoint(branches: &[Value]) -> bool {
    // Disjointness is symmetric, so unordered pairs halve the work; and a
    // union wider than the validator's own branch cap is rejected
    // downstream anyway, so proving it would only burn request-build time
    // on a request that cannot ship (the O(b²) pair loop with per-pair
    // pin extractions is the hottest judgment path on this lane — the
    // cap bounds it like the distribution and validator gates do,
    // round-16 review).
    if branches.len() > MFJS_MAX_ANY_OF_ITEMS {
        return false;
    }
    for (left_index, left) in branches.iter().enumerate() {
        for right in &branches[left_index + 1..] {
            if !oneof_pair_disjoint(left, right) {
                return false;
            }
        }
    }
    true
}

fn oneof_pair_disjoint(left: &Value, right: &Value) -> bool {
    let left_required = branch_required_names(left);
    let right_required = branch_required_names(right);
    // (a) closed-property exclusion.
    if left_required
        .iter()
        .any(|field| branch_closes_without(field, right))
        || right_required
            .iter()
            .any(|field| branch_closes_without(field, left))
    {
        return true;
    }
    // (b) shared-required pinned exclusion. A field only one side requires
    // does not exclude: the other side admits instances that omit it, and
    // the pins never apply.
    for field in &left_required {
        if !right_required.contains(field) {
            continue;
        }
        // Required names are property keys, not pointer syntax: a name
        // containing `/` or `~` must be escaped or the pointer resolves
        // into a different node — an optional nested object could then
        // "prove" a disjointness the real property's identical pins deny
        // (round-16 review).
        let pointer = format!("/properties/{}", encode_pointer_segment(field));
        let (Some(left_pins), Some(right_pins)) = (
            left.pointer(&pointer).and_then(pinned_value_set),
            right.pointer(&pointer).and_then(pinned_value_set),
        ) else {
            continue;
        };
        // Pairwise exclusion is an affirmative proof, and JSON Schema
        // equates `1` with `1.0` where serde_json's derived equality does
        // not — a raw `contains` would call two semantically equivalent
        // branches disjoint and authorize the exactly-one rewrite over a
        // union that rejects every instance. Every cross-pair must prove
        // disjoint; an undecidable comparison leaves the rewrite unproven.
        if left_pins.iter().all(|candidate| {
            right_pins
                .iter()
                .all(|pinned| pin_values_provably_disjoint(candidate, pinned))
        }) {
            return true;
        }
    }
    false
}

/// Whether `branch` forbids `field` outright: a closed property set
/// (`additionalProperties: false`) that does not declare the field.
fn branch_closes_without(field: &str, branch: &Value) -> bool {
    branch.get("additionalProperties").and_then(Value::as_bool) == Some(false)
        && branch
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(|properties| !properties.contains_key(field))
}

/// Fold an `allOf` array onto one exact schema. Every branch must be a plain
/// object carrying only keywords the bounded intersection knows how to merge
/// (the registry collapse's handled set plus annotations/definitions);
/// anything else — a `$ref` branch, a boolean schema, an unsupported keyword
/// beside the composition — declines and the caller keeps its fail-closed
/// rejection. The shared work counter bounds the fold's pairwise merge
/// interactions (enum intersections, required unions, per-property
/// collisions) across every step; each step's own merge stays linear in that
/// branch's size, so total fold cost is bounded work + linear steps instead
/// of the deep-clone-per-keyword quadratic it used to be (round-15 review).
fn merge_all_of_branches(branches: &[Value]) -> Option<Map<String, Value>> {
    const MERGEABLE_BRANCH_KEYS: &[&str] = &[
        "type",
        "properties",
        "required",
        "additionalProperties",
        "enum",
        "const",
        "description",
        "$defs",
    ];
    // A union wider than the validator's own branch cap cannot ship, so
    // proving the fold for it only burns the fold's per-step accumulator
    // work (required-array clones, enum-narrowing copies — real work the
    // charged counter does not meter) on a request that cannot build; the
    // cap mirrors the anyOf distribution's bound (round-17 review).
    if branches.len() > MFJS_MAX_ANY_OF_ITEMS {
        return None;
    }
    // A boolean `true` is the identity of conjunction — `allOf:[X, true]`
    // is exactly `X` — so identity branches skip instead of declining the
    // fold (base shipped the exact plain schema for `allOf:[true, ...]`;
    // `false` admits nothing, has no exact wire form, and keeps the
    // fail-closed decline below). Descriptions are annotations: a branch
    // collision keeps the FIRST branch's wording instead of declining, the
    // same annotation-exactness rule the singleton re-attach already
    // applies through `schema_value_comparison` agreement (round-17
    // review).
    let object_branches: Vec<Value> = branches
        .iter()
        .filter(|branch| branch != &&Value::Bool(true))
        .cloned()
        .collect();
    let kept_description = object_branches
        .iter()
        .find_map(|branch| branch.get("description").cloned());
    let mut stripped: Vec<Value> = Vec::with_capacity(object_branches.len());
    for mut branch in object_branches {
        if let Some(inner) = branch.as_object_mut() {
            inner.remove("description");
        }
        stripped.push(branch);
    }
    for branch in &stripped {
        let inner = branch.as_object()?;
        if inner
            .keys()
            .any(|key| !MERGEABLE_BRANCH_KEYS.contains(&key.as_str()))
        {
            return None;
        }
    }
    let mut acc = stripped.first()?.as_object()?.clone();
    let mut work = 0usize;
    for branch in &stripped[1..] {
        let inner = branch.as_object()?;
        acc = merge_schema_intersection_bounded(acc, inner, &mut work)?;
    }
    if let Some(description) = kept_description {
        acc.insert("description".to_string(), description);
    }
    Some(acc)
}

/// Inline nested `#/$defs/...` references whose spelling blocks an exact
/// normalization, in two shapes:
///
/// (a) a schema node whose only siblings are instance data (`default`/
///     `enum`/`const`) and a `description` — the validator rejects instance
///     data beside `$ref`, although the inlined form is exact. This is the
///     common Pydantic v2 `{"$ref": ..., "default": ...}` property shape;
/// (b) any other `$ref`-carrying schema node on the walk's schema positions —
///     notably a bare `{$ref}` branch inside a retained union, where the
///     distributor's three-valued admission cannot prove a reference arm and
///     a node-level `default`/`enum` would decline although the inlined
///     union admits provably (round-13's Unproven-decline stays in force for
///     references this pass cannot resolve exactly).
///
/// References resolve through the same pointer rules as
/// [`inline_internal_kimi_root_ref`] (single document, chained bare
/// references followed, cycle set, `#/$defs/` only) and the resolved target
/// must be a plain object schema. Total inlined bytes are capped at the
/// document budget, so a wide shared-`$defs` fan-out cannot grow the wire
/// form past what the validator accepts anyway. A candidate whose target
/// already carries a colliding instance-data key is left untouched (the
/// existing fail-closed paths reject the original spelling).
fn inline_resolvable_kimi_nested_refs(parameters: &mut Value) {
    // Two passes: a freshly inlined target may itself carry a bare-ref
    // union branch (a model whose field is another named union), and the
    // second pass inlines that inner reference with the same guards.
    for _ in 0..2 {
        let mut candidates: Vec<String> = Vec::new();
        collect_ref_inline_candidates(parameters, String::new(), false, &mut candidates);
        // The snapshot clone only pays for itself when there is something
        // to inline; a candidate-free pass cannot change the document, so
        // a second pass would find nothing either (round-16 review).
        if candidates.is_empty() {
            break;
        }
        let document = parameters.clone();
        let mut inlined_bytes = 0usize;
        let mut inlined_sizes: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for path in candidates {
            let Some(node) = parameters.pointer_mut(&path) else {
                continue;
            };
            let Value::Object(node_map) = node else {
                continue;
            };
            let Some(reference) = node_map.get("$ref").and_then(Value::as_str) else {
                continue;
            };
            let Some(resolved) = resolve_inline_ref_target(&document, reference) else {
                continue;
            };
            // One serialized size per distinct reference per pass: many
            // candidates commonly point at the same `$defs` entry, and
            // re-serializing it per candidate was the quadratic hot path.
            let added = *inlined_sizes
                .entry(reference.to_string())
                .or_insert_with(|| {
                    serde_json::to_vec(resolved)
                        .map(|encoded| encoded.len())
                        .unwrap_or(usize::MAX)
                });
            if inlined_bytes.saturating_add(added) > MFJS_MAX_SCHEMA_BYTES {
                continue;
            }
            let carried: Vec<(String, Value)> = node_map
                .iter()
                .filter(|(key, _)| {
                    matches!(key.as_str(), "default" | "enum" | "const" | "description")
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            let Some(mut inlined) = resolved.as_object().cloned() else {
                continue;
            };
            let mut exact = true;
            for (key, value) in carried {
                match inlined.get(key.as_str()).cloned() {
                    None => {
                        inlined.insert(key, value);
                    }
                    Some(existing) if schema_value_comparison(&existing, &value) == Some(true) => {}
                    Some(_) => {
                        exact = false;
                        break;
                    }
                }
            }
            if !exact {
                continue;
            }
            inlined_bytes += added;
            *node = Value::Object(inlined);
        }
    }
}

/// Collect the JSON-pointer paths of every `$ref`-carrying schema node whose
/// remaining keys are instance data or a `description` — the shapes
/// [`inline_resolvable_kimi_nested_refs`] can inline exactly. The traversal
/// visits schema positions only (property values, `$defs` entries,
/// `anyOf`/`oneOf`/`allOf` branches, object-form `additionalProperties`,
/// `items`), matching [`strip_mfjs_advisory_keywords`]; instance-data values
/// are never visited. Position-aware like that strip and the depth guard
/// (round-16 review): the four instance-data keys skip only at schema
/// positions, so a property literally named `default` carrying the Pydantic
/// `{$ref, default}` shape is collected like any other. The document root is
/// skipped — [`inline_internal_kimi_root_ref`] owns that position.
fn collect_ref_inline_candidates(
    value: &Value,
    path: String,
    in_name_map: bool,
    candidates: &mut Vec<String>,
) {
    const CARRIED_KEYS: &[&str] = &["default", "enum", "const", "description"];
    let Some(obj) = value.as_object() else {
        return;
    };
    if !path.is_empty()
        && obj.contains_key("$ref")
        && obj
            .keys()
            .all(|key| key == "$ref" || CARRIED_KEYS.contains(&key.as_str()))
    {
        candidates.push(path.clone());
    }
    for (key, child) in obj {
        let child_in_name_map = !in_name_map && is_schema_name_map_keyword(key);
        if !in_name_map
            && !child_in_name_map
            && matches!(key.as_str(), "default" | "enum" | "const" | "examples")
        {
            continue;
        }
        let child_path = format!("{path}/{}", encode_pointer_segment(key));
        match child {
            Value::Object(_) => {
                collect_ref_inline_candidates(child, child_path, child_in_name_map, candidates)
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    collect_ref_inline_candidates(
                        item,
                        format!("{child_path}/{index}"),
                        child_in_name_map,
                        candidates,
                    );
                }
            }
            _ => {}
        }
    }
}

/// JSON-pointer escaping for one segment (`~0`/`~1`).
fn encode_pointer_segment(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}

/// Resolve one nested reference the way [`inline_internal_kimi_root_ref`]
/// does: `#/$defs/` pointers only, bare chained references followed with a
/// cycle set, resolved target must be an object schema carrying no `$ref`
/// beside siblings (the chained loop already rejects those). `None` leaves
/// the candidate for the existing fail-closed paths. The pointer grammar is
/// DELIBERATELY broader than the validator's single-decoded-name rule:
/// multi-segment pointers (`#/$defs/A/properties/x`) inline their exact
/// target instead of earning `InvalidReference` — same admitted set, a
/// friendlier verdict; a slash-bearing `$defs` NAME still fails later at
/// the validator's addressable-keys check (round-17 review records the
/// asymmetry).
/// Resolve a `#/$defs/...` reference (following a chain of single-key
/// `$ref` targets) to a BORROWED node of `document`.
///
/// The inlining pass used to receive an owned clone and then serialize it to
/// measure the byte cost, so every candidate paid a full deep clone plus a
/// full serialization BEFORE the budget check could reject it. With many
/// references pointing at one large `$defs` entry that is O(refs ×
/// target_size) work — quadratic in document size — for a result the budget
/// then discards. Borrowing keeps the measurement free of the clone and lets
/// the caller cache one serialized size per distinct reference.
fn resolve_inline_ref_target<'a>(document: &'a Value, reference: &str) -> Option<&'a Value> {
    let mut visited = HashSet::new();
    let mut reference = reference;
    loop {
        if !reference.starts_with("#/$defs/") {
            return None;
        }
        if !visited.insert(reference.to_string()) {
            return None;
        }
        let target = document.pointer(&reference[1..])?;
        let target_obj = target.as_object()?;
        match target_obj.get("$ref") {
            None => {
                // A target that itself carries instance data beside its own
                // content is fine — the exactness guard at the call site
                // handles collisions.
                return Some(target);
            }
            Some(next) => {
                if target_obj.len() != 1 {
                    return None;
                }
                reference = next.as_str()?;
            }
        }
    }
}

fn normalize_kimi_compatibility(
    schema: &mut Value,
    is_root: bool,
    in_typed_union_branch: bool,
) -> Result<(), KimiParameterSchemaError> {
    if matches!(schema, Value::Bool(_)) {
        // A bool schema carries no keywords to normalize. Its fate is the
        // parent-union walk's exact projection on a typed union and the
        // validator's own bool-schema rejection everywhere else — not the
        // malformed-node error a keyword-less object would earn (round-4
        // review).
        return Ok(());
    }
    if !is_root {
        collapse_nullable_unions(schema);
    }
    collapse_single_element_unions(schema);
    let Some(obj) = schema.as_object_mut() else {
        return Err(KimiParameterSchemaError::InvalidSchemaNode);
    };

    // MFJS takes `type` as one concrete name. The array form is
    // definitionally the union of its members — `type:[T1,T2]` ≡
    // `anyOf:[{type:T1},{type:T2}]` exactly (the OpenAPI 3.1 nullable
    // spelling, dropped by every lane before this expansion) — so expand it
    // and let the union passes below project the node. At the root the
    // parameters contract already forces an object, so the unreachable
    // non-object members (the standard `["object","null"]` spelling) drop
    // exactly instead of surviving as a root union the validator rejects.
    // A non-concrete member keeps the old fail-closed rejection. A node
    // that already carries a union keeps the typed-parent projection's own
    // array-form handling: expanding here would nest a union inside a
    // branch and lose the projection's exact per-branch intersection.
    if let Some(types) = obj.get("type").and_then(Value::as_array)
        && !obj.contains_key("anyOf")
        && !obj.contains_key("const")
        && !in_typed_union_branch
    {
        // JSON Schema `type` arrays are sets: duplicates are invalid and
        // must not multiply branches (each branch deep-clones its projected
        // siblings, so an uncapped duplicate array was a clone-amplification
        // vector bounded only by the document byte budget). Deduplicate
        // preserving first-seen order and reject non-string/non-concrete
        // members fail-closed.
        let mut names: Vec<&str> = Vec::with_capacity(types.len().min(8));
        for schema_type in types {
            let Some(name) = schema_type.as_str() else {
                return Err(KimiParameterSchemaError::InvalidKeywordValue);
            };
            if !is_mfjs_concrete_type(name) {
                return Err(KimiParameterSchemaError::InvalidKeywordValue);
            }
            if !names.contains(&name) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return Err(KimiParameterSchemaError::InvalidKeywordValue);
        }
        // The distinct concrete types number at most seven, so this can only
        // trip if the concrete-type set ever outgrows the validator's cap;
        // keep the explicit guard beside the branch construction it bounds.
        if names.len() > MFJS_MAX_ANY_OF_ITEMS {
            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
        }
        let mut branches: Vec<Value> = names
            .iter()
            .map(|name| serde_json::json!({"type": name}))
            .collect();
        if is_root {
            branches.retain(|branch| branch.get("type").and_then(Value::as_str) == Some("object"));
            if branches.is_empty() {
                return Err(KimiParameterSchemaError::RootMustBeObject);
            }
        }
        // MFJS-supported type-specific siblings (properties/required/
        // additionalProperties on object, items on array) belong on the
        // matching branch: leaving them beside the expanded anyOf made the
        // union-sibling whitelist reject nullable object/array properties
        // whose type-specific siblings triggered it with InvalidKeywordValue
        // (bare nullable unions already shipped). The projection predicate is
        // the validator's own per-type placement rule
        // (`mfjs_keyword_allowed_for_type`), so only keywords the strict lane
        // would accept on that branch move and everything else stays on the
        // node to keep the base fail-closed verdict and error classification.
        let sibling_keys: Vec<String> = obj
            .keys()
            .filter(|key| {
                !matches!(
                    key.as_str(),
                    "type"
                        | "description"
                        | "default"
                        | "enum"
                        | "$defs"
                        | "anyOf"
                        | "oneOf"
                        | "allOf"
                        | "$ref"
                        | "const"
                )
            })
            .cloned()
            .collect();
        for key in sibling_keys {
            let admits = |branch: &Value| {
                branch
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|name| mfjs_keyword_allowed_for_type(&key, name, false))
            };
            // Check applicability before cloning: a keyword no surviving
            // branch supports stays untouched on the node (fail-closed).
            if !branches.iter().any(&admits) {
                continue;
            }
            let Some(value) = obj.remove(&key) else {
                continue;
            };
            for branch in &mut branches {
                if admits(branch) {
                    branch
                        .as_object_mut()
                        .expect("expanded branches are objects")
                        .insert(key.clone(), value.clone());
                }
            }
        }
        obj.shift_remove("type");
        obj.insert("anyOf".to_string(), Value::Array(branches));
    }

    if obj.contains_key("allOf") {
        // MFJS has no `allOf`, but a multi-branch allOf of plain mergeable
        // schemas has an exact spelling: the same bounded intersection the
        // registry collapse already trusts (every collision is intersected
        // exactly; an unknown collision declines, keeping the fail-closed
        // rejection). Flattening loses nothing here — the fold is the
        // conjunction — where the registry lane's flattening fallback only
        // had to approximate (round-14 review: GitHub-style `allOf` merges
        // and Pydantic inheritance shipped exactly at base only when the
        // branches happened to merge cleanly; the bounded fold makes that
        // the rule instead of the accident).
        let folded = obj
            .get("allOf")
            .and_then(Value::as_array)
            .and_then(|branches| merge_all_of_branches(branches));
        let Some(mut merged) = folded else {
            return Err(KimiParameterSchemaError::UnsupportedNestedAllOf);
        };
        // Only annotations and definitions compose exactly beside `allOf`;
        // any other sibling would need its own conjunction step.
        if obj
            .keys()
            .any(|key| !matches!(key.as_str(), "allOf" | "description" | "$defs"))
        {
            return Err(KimiParameterSchemaError::UnsupportedNestedAllOf);
        }
        if let Some(description) = obj.get("description").cloned() {
            match merged.get("description").cloned() {
                None => {
                    merged.insert("description".to_string(), description);
                }
                Some(existing)
                    if schema_value_comparison(&existing, &description) == Some(true) => {}
                Some(_) => return Err(KimiParameterSchemaError::UnsupportedNestedAllOf),
            }
        }
        if let Some(definitions) = obj.get("$defs").and_then(Value::as_object).cloned() {
            let target = merged
                .entry("$defs".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(target_map) = target.as_object_mut() else {
                return Err(KimiParameterSchemaError::UnsupportedNestedAllOf);
            };
            for (name, definition) in definitions {
                match target_map.get(&name).cloned() {
                    None => {
                        target_map.insert(name, definition);
                    }
                    Some(existing)
                        if schema_value_comparison(&existing, &definition) == Some(true) => {}
                    Some(_) => return Err(KimiParameterSchemaError::UnsupportedNestedAllOf),
                }
            }
        }
        *obj = merged;
    }
    if obj.contains_key("oneOf") {
        // MFJS has no `oneOf` either, but when every branch pair is provably
        // mutually exclusive the exactly-one and at-least-one readings
        // coincide and `anyOf` is the exact spelling (GitHub-style oneOf
        // command objects, zod discriminated unions). Unprovable pairs keep
        // the fail-closed rejection. The rewrite is only sound when `oneOf`
        // is the node's SOLE union: an existing `anyOf` (a sibling union, or
        // the array-form `type` expansion that landed above) carries its own
        // constraint set, and the conjunction anyOf ∧ exactly-one(oneOf) has
        // no exact flat spelling — overwriting the sibling would silently
        // delete that conjunct and widen the contract (round-16 review).
        if obj.contains_key("anyOf") {
            return Err(KimiParameterSchemaError::ConflictingNestedUnion);
        }
        let exact_any_of = obj
            .get("oneOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                branches.len() >= 2 && oneof_branches_pairwise_disjoint(branches)
            });
        if !exact_any_of {
            return Err(KimiParameterSchemaError::ConflictingNestedUnion);
        }
        if let Some(branches) = obj.shift_remove("oneOf") {
            obj.insert("anyOf".to_string(), branches);
        } else {
            return Err(KimiParameterSchemaError::ConflictingNestedUnion);
        }
    }

    if let Some(constant) = obj.remove("const") {
        // `{const: null}` binds the instance to the null value. With no
        // declared type the exact supported spelling is `{type: "null"}` —
        // the bare null node ships elsewhere (union branches), so that is
        // a translation, not a widening (round-10 review). No enum
        // landing: a `null` enum member would fail the validator's
        // enum/type rule.
        if constant.is_null() {
            // With a declared type the pair stays satisfiable only through
            // a null member: `type: "null"` is already exact, a type array
            // containing null narrows onto the same exact spelling, and
            // any other declared type makes the pair unsatisfiable —
            // dropping the const there would ship the bare declared type
            // and widen the author's impossible pin (`{type: "object",
            // const: null}` becoming an ordinary object schema admitting
            // `{}`, round-12 review). A type-array entry that is not a
            // concrete type name makes the schema itself invalid, so it
            // fails closed like a contradictory type instead of being
            // quietly rescued by its null member — the sibling array-form
            // projection aborts on the same input (round-13 review).
            // Contradictions fail closed like a bool const.
            let satisfiable_with_null = match obj.get("type") {
                None => true,
                Some(Value::String(schema_type)) => schema_type == "null",
                Some(Value::Array(types)) => {
                    types.iter().all(Value::is_string)
                        && types
                            .iter()
                            .all(|value| value.as_str().is_some_and(is_mfjs_concrete_type))
                        && types.iter().any(|value| value.as_str() == Some("null"))
                }
                Some(_) => false,
            };
            // A co-present `enum` without a null member makes the pair
            // admit nothing (the const binds the instance to null); an
            // enum containing null is subsumed by the exact
            // `{type: "null"}` landing and would otherwise fail the
            // validator's enum/type rule beside it (round-13 review).
            let enum_conflict = match obj.get("enum").and_then(Value::as_array) {
                Some(members) => !members.iter().any(Value::is_null),
                None => false,
            };
            if !satisfiable_with_null || enum_conflict {
                return Err(KimiParameterSchemaError::UnsupportedConstLiteral);
            }
            obj.remove("enum");
            obj.insert("type".to_string(), Value::String("null".to_string()));
        } else {
            // A string/number const translates onto the MFJS-supported enum
            // landing verbatim. A bool const has no supported equivalent: its
            // enum would fail validation, so accepting the translation here
            // could only widen the author's pin (`const: true` becoming "any
            // boolean") if a later pass erased it. Fail closed immediately.
            if !is_mfjs_scalar_const(&constant) {
                return Err(KimiParameterSchemaError::UnsupportedConstLiteral);
            }
            // An OpenAPI 3.1 `type:[T,"null"]` spelling beside a scalar
            // const is the nullable twin of a typed const: the const binds
            // the instance to its own value, so the null member is dead and
            // picking the kind-agreeing member is the exact landing —
            // shipping the array beside the enum failed the validator's
            // type/enum rule although `{type:T, enum:[const]}` exists
            // (round-15 review; the null-const twin above already
            // translates the mirrored shape exactly). A member whose kind
            // disagrees with the const keeps the fail-closed path: the pair
            // is unsatisfiable, and translating it could only fabricate a
            // carrier the author never wrote.
            if let Some(Value::Array(types)) = obj.get("type") {
                let names: Vec<&str> = types.iter().filter_map(Value::as_str).collect();
                let kind_name = mfjs_literal_kind(&constant).map(|kind| match kind {
                    MfjsLiteralKind::Integer => "integer",
                    MfjsLiteralKind::Number => "number",
                    MfjsLiteralKind::String => "string",
                });
                if names.len() == types.len()
                    && let Some(kind_name) = kind_name
                    && let [only] = names
                        .iter()
                        .copied()
                        .filter(|name| *name == kind_name)
                        .collect::<Vec<&str>>()
                        .as_slice()
                    && names.iter().all(|name| is_mfjs_concrete_type(name))
                {
                    obj.insert("type".to_string(), Value::String((*only).to_string()));
                }
            }
            if !obj.contains_key("type") {
                // Type inference stays limited to MFJS-supported enum values;
                // unsupported literals were rejected above.
                if let Some(inferred) = mfjs_literal_kind(&constant) {
                    let schema_type = match inferred {
                        MfjsLiteralKind::Integer => "integer",
                        MfjsLiteralKind::Number => "number",
                        MfjsLiteralKind::String => "string",
                    };
                    obj.insert("type".to_string(), Value::String(schema_type.to_string()));
                }
            }
            if let Some(existing) = obj.get("enum") {
                let agrees = existing.as_array().is_some_and(|values| {
                    values
                        .iter()
                        .any(|value| schema_value_equal(value, &constant))
                });
                if !agrees {
                    return Err(KimiParameterSchemaError::ConflictingLiteralConstraint);
                }
            }
            obj.insert("enum".to_string(), Value::Array(vec![constant]));
        }
    }

    // A type-less `enum` at a plain schema position gains its members'
    // homogeneous MFJS type, exactly the `const` translation above: the
    // untyped spelling would fail the validator with `MissingType` although
    // the typed form is exact (round-10 review). A node carrying composition
    // (`anyOf`/`oneOf`/`allOf`/`$ref`) is a union node whose `enum` is node-
    // level instance data that the distributor moves onto branches — stamping
    // the union node itself would fabricate a carrier, so it is left alone;
    // the distributor stamps the arms it writes instead.
    if !obj.contains_key("type")
        && obj.contains_key("enum")
        && !obj.contains_key("anyOf")
        && !obj.contains_key("oneOf")
        && !obj.contains_key("allOf")
        && !obj.contains_key("$ref")
        && let Some(members) = obj.get("enum").and_then(Value::as_array)
        && let Some(schema_type) = mfjs_enum_member_type(members)
    {
        obj.insert("type".to_string(), Value::String(schema_type.to_string()));
    }

    let nullable = obj.remove("nullable");
    if nullable.is_some()
        && !obj
            .get("type")
            .is_some_and(|schema_type| schema_type.as_str().is_some_and(is_mfjs_concrete_type))
    {
        return Err(KimiParameterSchemaError::InvalidNullable);
    }
    match nullable.as_ref().map(Value::as_bool) {
        None => {}
        Some(Some(false)) => {}
        Some(Some(true)) if is_root => {
            // Function parameters are required to be an object at the root;
            // null was never a valid wire instance there, so the marker
            // admits nothing the wire does not already admit and is dropped
            // exactly. The registry collapse stamps this marker on every
            // `anyOf: [{type: object, ...}, {type: null}]` root (the
            // standard Pydantic-Optional shape), so erroring here dropped
            // those tools from every Moonshot request instead of shipping
            // the exact object schema (round-6 review).
        }
        Some(Some(true)) => {
            let non_null = Value::Object(std::mem::take(obj));
            *schema = serde_json::json!({
                "anyOf": [non_null, {"type": "null"}]
            });
        }
        Some(None) => return Err(KimiParameterSchemaError::InvalidNullable),
    }

    let obj = schema
        .as_object_mut()
        .ok_or(KimiParameterSchemaError::InvalidSchemaNode)?;
    // A typed-object parent whose union carries object constraints — the
    // "root optional model" MCP shape — has an exact fold: the parent
    // type excludes null and other-type branches outright, and the
    // parent's object constraints intersect into each surviving
    // typed-object branch (the same-instance merge the nullable collapse
    // already trusts). A fold that cannot complete exactly leaves the
    // node untouched, and the distribution and union-sibling whitelist
    // below produce exactly their old verdicts and diagnoses. A fold
    // that dissolves the union (zero or one surviving branch) has
    // already produced the exact plain schema — the union block below
    // does not apply to it.
    let union_dissolved = obj.contains_key("anyOf")
        && obj.get("type").and_then(Value::as_str) == Some("object")
        && fold_typed_parent_union(obj).is_some()
        && !obj.contains_key("anyOf");
    if obj.contains_key("anyOf") && !union_dissolved {
        if obj
            .get("anyOf")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        {
            return Err(KimiParameterSchemaError::InvalidKeywordValue);
        }
        if obj
            .get("properties")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        {
            obj.remove("properties");
        }
        // The registry collapse retains union compositions that carry
        // instance data verbatim (the round-6 carve-out), so without this
        // distribution the strict lane dropped every tool with the common
        // `Optional[T] = default` property shape on the union-sibling
        // whitelist, although the exact wire form exists: move
        // `default`/`enum` onto the branches that provably admit them (base
        // shipped exactly this distributed form by flattening first).
        // Instance data nothing admits stays on the node for the sibling
        // whitelist to reject, exactly as before (fail-closed).
        distribute_kimi_union_instance_data(obj)?;
        if obj.keys().any(|key| {
            !matches!(key.as_str(), "anyOf" | "type" | "description")
                && !(is_root && key == "$defs")
        }) {
            return Err(KimiParameterSchemaError::InvalidKeywordValue);
        }
    } else if is_root && !obj.contains_key("type") {
        obj.insert("type".into(), Value::String("object".into()));
    }

    normalize_kimi_child_schemas(schema)?;
    Ok(())
}

/// Fold a typed-object parent's union exactly. The parent `type:"object"`
/// excludes every non-object branch outright; its object constraints
/// (`properties`/`required`/`additionalProperties`) are the same-instance
/// intersection each surviving typed-object branch must carry, and the
/// merge used is the bounded intersection the nullable collapse already
/// trusts. `None` declines the whole fold and the caller keeps the old
/// fail-closed verdict.
fn fold_typed_parent_union(obj: &mut Map<String, Value>) -> Option<()> {
    const FOLDABLE_SIBLINGS: [&str; 3] = ["properties", "required", "additionalProperties"];
    let parent_constraints: Map<String, Value> = obj
        .iter()
        .filter(|(key, _)| FOLDABLE_SIBLINGS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let parent_excludes_null = schema_provably_excludes_null(obj);
    let branches = obj.get("anyOf")?.as_array()?.clone();
    // The fold merges the parent constraints into every surviving branch, so
    // its real cost is branches × merge work. `merge_schema_intersection`
    // starts a fresh work counter per call, which let a 500-branch union
    // spend 500 × `MFJS_MAX_MERGE_WORK` with no ceiling of its own — only the
    // document byte budget bounded it, and each branch also deep-cloned the
    // parent constraints uncharged. Cap the branch count exactly as the enum
    // distribution does, and charge ONE shared counter across all branches so
    // the cap means what it says. Declining keeps the old fail-closed verdict.
    if branches.len() > MFJS_MAX_ANY_OF_ITEMS {
        return None;
    }
    let mut fold_merge_work = 0usize;
    let mut kept: Vec<Value> = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(branch_obj) = branch.as_object() else {
            // A bool branch: `false` admits nothing (dead under the parent
            // too); `true` admits everything, so the parent constraints are
            // the whole intersection.
            if branch == Value::Bool(false) {
                continue;
            }
            if branch == Value::Bool(true) {
                let mut merged = parent_constraints.clone();
                merged.insert("type".to_string(), Value::String("object".to_string()));
                kept.push(Value::Object(merged));
                continue;
            }
            return None;
        };
        match branch_obj.get("type").and_then(Value::as_str) {
            // The parent object type excludes every other concrete type.
            Some(concrete) if concrete != "object" => continue,
            // A `$ref` or composition arm cannot prove the same-instance
            // intersection locally — decline rather than guess.
            _ if branch_obj.contains_key("$ref")
                || branch_obj.contains_key("anyOf")
                || branch_obj.contains_key("oneOf")
                || branch_obj.contains_key("allOf") =>
            {
                return None;
            }
            _ => {}
        }
        let mut merged = merge_schema_intersection_bounded(
            parent_constraints.clone(),
            branch_obj,
            &mut fold_merge_work,
        )?;
        if !merged.contains_key("type") {
            merged.insert("type".to_string(), Value::String("object".to_string()));
        }
        // The parent's declared type is part of the same-instance
        // intersection even though its object constraints are folded
        // separately: a parent type that provably excludes null strips a
        // surviving branch's lone `nullable: true`, or the folded form
        // would admit a null the original composition rejected (round-16
        // review).
        if parent_excludes_null && merged.get("nullable") == Some(&Value::Bool(true)) {
            merged.remove("nullable");
        }
        kept.push(Value::Object(merged));
    }
    // Siblings that are not object constraints stay on the node (instance
    // data for the distributor, annotations, root-only `$defs`).
    let mut remaining = Map::new();
    for (key, value) in obj.iter() {
        if !FOLDABLE_SIBLINGS.contains(&key.as_str()) && key != "anyOf" {
            remaining.insert(key.clone(), value.clone());
        }
    }
    match kept.len() {
        // Every branch was dead: the original union admits NOTHING, so
        // replacing it with the parent constraints alone would widen.
        // Decline and let the fail-closed union paths reject the tool.
        0 => return None,
        1 => {
            // The singleton union IS its branch; the node's remaining
            // siblings (annotations, instance data, root `$defs`) re-attach
            // only where they agree exactly — a conflict declines rather
            // than silently picking one side.
            let mut folded = kept.into_iter().next().expect("one kept branch");
            {
                let folded_obj = folded.as_object_mut().expect("kept branches are objects");
                for (key, value) in remaining {
                    match folded_obj.get(&key).cloned() {
                        None => {
                            folded_obj.insert(key, value);
                        }
                        Some(existing)
                            if schema_value_comparison(&existing, &value) == Some(true) => {}
                        Some(_) => return None,
                    }
                }
            }
            *obj = folded
                .as_object()
                .expect("kept branches are objects")
                .clone();
        }
        _ => {
            remaining.insert("anyOf".to_string(), Value::Array(kept));
            *obj = remaining;
        }
    }
    Some(())
}

/// Move node-level instance data beside a retained `anyOf` onto the
/// branches that provably admit it. `default` annotates instance data, so
/// admitting branches gain it verbatim and the accepted instance set is
/// untouched; `enum` is a constraint, so each admitting branch carries the
/// subset of values its type admits and a branch admitting none is dropped
/// exactly (it admits no instance under the original node-level enum).
/// Admission is three-valued ([`BranchAdmission`]): the enum pass declines
/// the whole distribution on any `Unproven` branch — `$ref`, nested
/// composition, or a bare `true` schema — so the key stays on the node for
/// the union-sibling whitelist to reject, the same fail-closed outcome as
/// before this helper existed (round-7 review; the first revision read
/// "cannot prove admission" as "provably excludes" there and silently
/// narrowed contracts past a green validator, round-13 review). An arm
/// that pins its own instances (`enum`/`const`) admits exactly its
/// members — those its declared type also admits (round-9 review P2-1,
/// round-13 review).
///
/// Fails with `ResourceLimitExceeded` as soon as the distributed form is
/// provably over a validator budget: more branches than the union limit, or
/// more enum members than the document-wide total. `validate_mfjs_parameters`
/// rejects exactly those documents, so the verdict is unchanged and only the
/// work is saved — the enum pass used to materialise `values × arms` before
/// any budget could object, seconds of CPU for a 31 KB schema and quadratic
/// from there (round-9 review P1-2).
fn distribute_kimi_union_instance_data(
    obj: &mut serde_json::Map<String, Value>,
) -> Result<(), KimiParameterSchemaError> {
    let node_default = obj.get("default").cloned();
    let node_enum = obj.get("enum").and_then(Value::as_array).cloned();
    if node_enum
        .as_ref()
        .is_some_and(|values| values.len() > MFJS_MAX_TOTAL_ENUM_VALUES)
    {
        // Every value lands on at least one surviving branch, so the
        // distributed form carries at least this many enum members.
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    // The caller has already established a non-empty `anyOf` array.
    let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    if branches.len() > MFJS_MAX_ANY_OF_ITEMS {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    let default_distributed = node_default
        .is_some_and(|value| distribute_single_instance_value(branches, "default", &value));
    let enum_distributed = match node_enum {
        Some(values) => distribute_enum_across_branches(branches, &values)?,
        None => false,
    };
    if default_distributed {
        obj.remove("default");
    }
    if enum_distributed {
        obj.remove("enum");
    }
    Ok(())
}

/// Whether one branch's admission of an instance value is decidable well
/// enough to distribute node-level instance data onto it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchAdmission {
    /// The branch provably admits the value: a pin arm carrying it, or a
    /// declared type that admits it.
    Admits,
    /// The branch provably excludes the value: a pin arm without it, a
    /// declared type that rejects it, or a bare `false` schema.
    Excludes,
    /// Admission cannot be decided locally: `$ref`, a nested composition,
    /// or a bare `true` schema. Neither verdict is provable — treating
    /// these as "excludes" silently dropped branches and node values the
    /// original schema admitted, shipping a narrowed contract past a green
    /// validator (round-13 review).
    Unproven,
}

/// The admission verdict for the ENUM distribution, which must never guess:
/// an `Unproven` branch declines the whole distribution so the node-level
/// `enum` fails the union-sibling whitelist exactly as the helper's
/// contract promises.
fn branch_admission(branch: &Value, value: &Value) -> BranchAdmission {
    let Some(branch_obj) = branch.as_object() else {
        // A bare `false` schema admits nothing; a bare `true` schema
        // admits everything and can still prove no exclusion, so it is
        // unproven (and it cannot carry a written subset either).
        return if branch == &Value::Bool(false) {
            BranchAdmission::Excludes
        } else {
            BranchAdmission::Unproven
        };
    };
    if branch_obj.contains_key("$ref")
        || branch_obj.contains_key("anyOf")
        || branch_obj.contains_key("oneOf")
        || branch_obj.contains_key("allOf")
    {
        return BranchAdmission::Unproven;
    }
    // A `type` that is neither a string nor an array is a malformed node the
    // validator rejects wholesale. Reading it as "declares nothing that
    // admits this value" would silently prove exclusion for every enum
    // member and drop the branch — converting a fail-closed rejection into
    // a valid, narrower schema (round-16 review). Cannot decide → the whole
    // distribution declines.
    if let Some(declared) = branch_obj.get("type")
        && !declared.is_string()
        && !declared.is_array()
    {
        return BranchAdmission::Unproven;
    }
    // A malformed ARRAY-form member is the same malformed node: the scalar
    // arm above declines `{type: 42}`, so `{type: ["string", 42]}` must not
    // fall through to a member scan that reads the junk entry as proof of
    // exclusion and then stamps a scalar `type` over the array when the
    // kept branch is built (round-17 review; nothing live narrows — the
    // validator rejects the document either way — but the decline/ship
    // boundary should not depend on the malformed spelling).
    if let Some(Value::Array(members)) = branch_obj.get("type")
        && members.iter().any(|member| !member.is_string())
    {
        return BranchAdmission::Unproven;
    }
    // A branch-level `enum` that is NOT an array is the same malformed node:
    // `validate_mfjs_parameters` rejects the document wholesale
    // (`InvalidKeywordValue`). Reading it as "this branch declares no pin"
    // fell through to the declared-type arm below, and the distribution then
    // REPLACED the invalid keyword with the distributed subset — converting a
    // fail-closed rejection into a valid, rewritten schema (round-19 review).
    // Cannot decide → the whole distribution declines, exactly like the
    // malformed-`type` arms above.
    if let Some(declared_enum) = branch_obj.get("enum")
        && !declared_enum.is_array()
    {
        return BranchAdmission::Unproven;
    }
    // `nullable: true` is the module's additive null marker — the merge
    // algebra (`schema_provably_excludes_null`'s early return), the
    // collapses (`mark_nullable`), and the reification all treat the branch
    // as admitting null beside its declared type. Reading a null value as
    // excluded by the declared type alone dropped live null members and
    // their sole admitting branch: `{anyOf:[{type:"string",nullable:true},
    // {type:"integer"}], enum:[null, 1]}` shipped as
    // `{anyOf:[{type:"integer",enum:[1]}]}` — a silently narrowed contract
    // past a green validator (round-17 review). The exact wire form is not
    // writable (an `enum:[null]` beside `type:"string"` fails the
    // validator's own per-type rule), so this cannot decide → the whole
    // distribution declines, the same rule as the malformed-type arm above.
    if value.is_null() && branch_obj.get("nullable") == Some(&Value::Bool(true)) {
        return BranchAdmission::Unproven;
    }
    // Whether the branch's own declared type admits the instance. A pin
    // arm admits only members its declared type also admits:
    // `{type:"string", enum:["a", null]}` genuinely excludes the null
    // member, and treating it as admitted wrote a validator-rejected
    // `enum` although dropping the member here is the exact intersection
    // (round-13 review).
    let declared_type_admits = |instance: &Value| match branch_obj.get("type") {
        None => true,
        Some(Value::String(branch_type)) => instance_data_is_type(instance, branch_type),
        Some(Value::Array(members)) => members.iter().any(|member| {
            member
                .as_str()
                .is_some_and(|t| instance_data_is_type(instance, t))
        }),
        Some(_) => false,
    };
    // An arm that already pins its instances admits exactly its members:
    // `Optional[Literal["a"]] = "a"` and `z.enum([...]).nullable().default(x)`
    // ship as `anyOf:[{type,enum,default},{type:null}]` — the wire form base
    // flattened them into — instead of being dropped with the default
    // stranded on the node (round-9 review P2-1).
    if let Some(members) = branch_obj.get("enum").and_then(Value::as_array) {
        // Membership in the pin set must be PROVEN either way: equality
        // beyond ±2^53 is undecidable (`schema_value_comparison` → `None`),
        // and `schema_value_equal`'s unknown-as-different fallback would
        // read a provably-live value as provably dead — dropping it and its
        // sole admitting branch, a silently narrowed contract past a green
        // validator (round-15 review). The merge callers abandon on `None`
        // (helper doc above); this pass's Unproven decline is the same rule.
        let mut proven_member = false;
        for member in members {
            match schema_value_comparison(member, value) {
                Some(true) => {
                    proven_member = true;
                    break;
                }
                Some(false) => {}
                None => return BranchAdmission::Unproven,
            }
        }
        return if proven_member && declared_type_admits(value) {
            BranchAdmission::Admits
        } else {
            BranchAdmission::Excludes
        };
    }
    if let Some(constant) = branch_obj.get("const") {
        return match schema_value_comparison(constant, value) {
            // Same undecidability rule as the enum arm above.
            None => BranchAdmission::Unproven,
            Some(proven_equal) => {
                if proven_equal && declared_type_admits(value) {
                    BranchAdmission::Admits
                } else {
                    BranchAdmission::Excludes
                }
            }
        };
    }
    match branch_obj.get("type") {
        None => BranchAdmission::Admits,
        Some(Value::String(branch_type)) => {
            if instance_data_is_type(value, branch_type) {
                BranchAdmission::Admits
            } else {
                BranchAdmission::Excludes
            }
        }
        Some(Value::Array(members)) => {
            if members.iter().any(|member| {
                member
                    .as_str()
                    .is_some_and(|t| instance_data_is_type(value, t))
            }) {
                BranchAdmission::Admits
            } else {
                BranchAdmission::Excludes
            }
        }
        Some(_) => BranchAdmission::Excludes,
    }
}

/// Whether one branch provably admits an instance value for the DEFAULT
/// distribution: an annotation, so an `Unproven` branch simply receives
/// nothing rather than declining the pass — the node `default` still
/// removes only when some provable branch carried it, and a `$ref` branch
/// can never carry the annotation anyway (the `$ref`-sibling whitelist
/// rejects it), so skipping it loses no contract, only annotation reach.
fn branch_admits_instance(branch: &Value, value: &Value) -> bool {
    branch_admission(branch, value) == BranchAdmission::Admits
}

/// Annotate every admitting branch with one instance-data value. Returns
/// whether the value was distributed. An arm that declares its own `default`
/// keeps it: both are annotations, and the arm's is the more specific
/// declaration.
///
/// Each admission is charged by the serialized operand *before* anything is
/// cloned: a large node `default` over many type-less branches used to
/// materialise the whole product and only fail afterwards at the validator's
/// document budget — the clone-then-reject shape the enum path's round-9 fix
/// retired. Past the budget the distribution declines (the node keeps its
/// `default`, which then fails the union-sibling whitelist as before).
fn distribute_single_instance_value(branches: &mut [Value], key: &str, value: &Value) -> bool {
    let Ok(value_bytes) = serde_json::to_vec(value) else {
        return false;
    };
    let mut admitting: Vec<usize> = Vec::new();
    let mut projected_addition = 0usize;
    for (index, branch) in branches.iter().enumerate() {
        if branch_admits_instance(branch, value) {
            admitting.push(index);
            projected_addition = projected_addition.saturating_add(value_bytes.len());
            if projected_addition > MFJS_MAX_SCHEMA_BYTES {
                return false;
            }
        }
    }
    let mut distributed = false;
    for index in admitting {
        if let Some(branch_obj) = branches[index].as_object_mut() {
            branch_obj
                .entry(key.to_string())
                .or_insert_with(|| value.clone());
            distributed = true;
        }
    }
    distributed
}

/// Ceiling for the enum-arm membership scans of one enum distribution:
/// `values × arm members` comparisons, judged up front. Past it the node
/// keeps its `enum` and fails the union-sibling whitelist, exactly the
/// outcome such a document had before enum arms were admitted.
const KIMI_MAX_ENUM_ARM_COMPARISONS: usize = 100_000;

/// Distribute a node-level `enum` across the branches: each admitting
/// branch carries the values its type admits, and a branch admitting no
/// value is dropped exactly. A node value admitted by no branch was already
/// unsatisfiable under the original schema and drops from the distributed
/// form exactly. Returns whether at least one node value survives on at
/// least one surviving branch — the all-values-dead case keeps the
/// fail-closed decline, since no MFJS wire form expresses "never valid".
///
/// Admission is recorded as value indices first and cloned only once the
/// whole pass has stayed inside [`MFJS_MAX_TOTAL_ENUM_VALUES`], so the
/// product of values and arms is never materialised for a document the
/// validator rejects anyway.
fn distribute_enum_across_branches(
    branches: &mut Vec<Value>,
    values: &[Value],
) -> Result<bool, KimiParameterSchemaError> {
    // Enum arms are scanned per value; bound that product up front instead
    // of discovering it inside the loop.
    let arm_members: usize = branches
        .iter()
        .filter_map(|branch| branch.get("enum").and_then(Value::as_array))
        .map(Vec::len)
        .sum();
    if values.len().saturating_mul(arm_members) > KIMI_MAX_ENUM_ARM_COMPARISONS {
        return Ok(false);
    }
    // `admitted[index]` lists the indices of `values` that branch `index`
    // admits, so each value is cloned at most once per admitting branch.
    let mut admitted: Vec<Vec<usize>> = vec![Vec::new(); branches.len()];
    let mut admitted_total = 0usize;
    let mut dead_values = 0usize;
    for (value_index, value) in values.iter().enumerate() {
        let mut value_admitted = false;
        for (index, branch) in branches.iter().enumerate() {
            match branch_admission(branch, value) {
                BranchAdmission::Admits => {
                    value_admitted = true;
                    admitted_total += 1;
                    if admitted_total > MFJS_MAX_TOTAL_ENUM_VALUES {
                        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
                    }
                    admitted[index].push(value_index);
                }
                BranchAdmission::Excludes => {}
                // `$ref`, nested composition, and bare-`true` branches have
                // locally undecidable admission: a `false` here is not a
                // proof of emptiness. The documented contract is to decline
                // so the node-level `enum` fails the union-sibling
                // whitelist; reading this arm as "provably dead" instead
                // dropped such branches and any value only they admitted —
                // a silently narrowed contract past a green validator,
                // against this helper's own doc (round-13 review).
                BranchAdmission::Unproven => return Ok(false),
            }
        }
        // A node value no branch admits was already unsatisfiable under the
        // ORIGINAL schema — a union requires a live branch beside the node
        // `enum`, so no instance can be that value. Dropping it from the
        // distributed form is the exact intersection, not a widening; the
        // previous early decline dropped the whole tool although the exact
        // form existed (round-11 review).
        if !value_admitted {
            dead_values += 1;
        }
    }
    if dead_values == values.len() {
        // Every node value is unsatisfiable: the original schema admits no
        // instance at all, and no MFJS wire form expresses "never valid"
        // exactly — keep the fail-closed decline.
        return Ok(false);
    }
    let mut kept = Vec::new();
    for (branch, subset) in branches.iter().zip(admitted) {
        if subset.is_empty() {
            continue;
        }
        let Some(branch_obj) = branch.as_object() else {
            return Ok(false);
        };
        // `enum` is only shippable on string|number|integer nodes
        // (`mfjs_keyword_allowed_for_type`), so the written form must match
        // the branch's carrier (round-10 review): a null branch stays bare —
        // it admits exactly the null member, which is precisely its admitted
        // subset — and a value admitted by a boolean branch has no exact wire
        // form at all, so the whole distribution declines and the node-level
        // `enum` fails the union-sibling whitelist exactly as before. A
        // `{const: null}` branch is the same exact null carrier under a
        // different spelling: it admits the null member and nothing else,
        // its own const arm stamps `{type: "null"}` in the normalize pass,
        // and writing `enum: [null]` beside that would be rejected although
        // the bare branch is the exact distributed form (round-13 review).
        let branch_type = branch_obj.get("type").and_then(Value::as_str);
        if branch_type == Some("boolean") {
            return Ok(false);
        }
        let branch_is_null_const = branch_obj.get("const") == Some(&Value::Null);
        let subset_values: Vec<Value> = subset
            .into_iter()
            .map(|index| values[index].clone())
            .collect();
        // Whether the admitted subset carries null decides which
        // null-admission markers the written branch may keep (see below).
        let subset_admits_null = subset_values.iter().any(Value::is_null);
        // A branch that admits by being type-less gains the members'
        // MFJS type, mirroring the `const` inference: an untyped
        // arm carrying only `enum` would fail `MissingType` although the
        // typed form is exact (Pydantic v2 emits untyped `{"enum":[...]}` for
        // plain Python Enums). A string beside a numeric member has no exact
        // typed landing and fails closed as before.
        let inferred_type = if branch_type.is_none() {
            mfjs_enum_member_type(&subset_values)
        } else {
            None
        };
        let mut branch_obj = branch_obj.clone();
        if branch_type != Some("null") && !branch_is_null_const {
            branch_obj.insert("enum".to_string(), Value::Array(subset_values));
            if let Some(schema_type) = inferred_type {
                branch_obj.insert("type".to_string(), Value::String(schema_type.to_string()));
            }
        }
        // The written `enum` pins this branch to exactly its admitted
        // subset, but a null-admission marker that survives the pin is
        // re-expanded by the child normalize pass into a bare
        // `{type:"null"}` arm that the pin does not constrain:
        // `{anyOf:[{type:"string",nullable:true},{type:"integer"}],
        // enum:["a",1]}` shipped as
        // `{anyOf:[{anyOf:[{type:"string",enum:["a"]},{type:"null"}]},
        // {type:"integer",enum:[1]}]}`, re-admitting the null the node
        // enum forbade — a silent widening past a green validator. The
        // subset is the exact intersection, so a marker the subset does
        // not admit is dropped here: `nullable: true`, and a `null` member
        // of an array-form `type`. A subset that does admit null keeps
        // both; a type array left with no member has no exact writable
        // form, so the whole distribution declines (fail closed).
        if !subset_admits_null {
            if branch_obj.get("nullable") == Some(&Value::Bool(true)) {
                branch_obj.remove("nullable");
            }
            if let Some(Value::Array(members)) = branch_obj.get("type") {
                let retained: Vec<Value> = members
                    .iter()
                    .filter(|member| member.as_str() != Some("null"))
                    .cloned()
                    .collect();
                if retained.is_empty() {
                    return Ok(false);
                }
                if retained.len() != members.len() {
                    branch_obj.insert("type".to_string(), Value::Array(retained));
                }
            }
        }
        kept.push(Value::Object(branch_obj));
    }
    if kept.is_empty() {
        return Ok(false);
    }
    *branches = kept;
    Ok(true)
}

fn normalize_kimi_child_schemas(schema: &mut Value) -> Result<(), KimiParameterSchemaError> {
    let Some(obj) = schema.as_object_mut() else {
        return Err(KimiParameterSchemaError::InvalidSchemaNode);
    };

    // A branch under a TYPED parent union must keep its array-form `type`
    // for the typed-parent projection's exact per-branch intersection; the
    // array-form expansion below would nest a union inside the branch and
    // lose that narrowing.
    let typed_union_parent = obj.contains_key("type") && obj.contains_key("anyOf");
    for map_key in ["properties", "$defs"] {
        if let Some(children) = obj.get_mut(map_key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                normalize_kimi_compatibility(child, false, false)?;
            }
        }
    }

    if let Some(items) = obj.get_mut("items") {
        normalize_kimi_compatibility(items, false, false)?;
    }
    if let Some(additional) = obj.get_mut("additionalProperties")
        && additional.is_object()
    {
        normalize_kimi_compatibility(additional, false, false)?;
    }
    if let Some(branches) = obj.get_mut("anyOf").and_then(Value::as_array_mut) {
        for branch in branches {
            normalize_kimi_compatibility(branch, false, typed_union_parent)?;
        }
    }
    Ok(())
}

/// Whether a `const` value maps onto an MFJS-supported enum literal:
/// strings and numbers do (their const→enum landing is verbatim), while
/// bool/null consts have no supported equivalent and fail closed like
/// object/array consts.
fn is_mfjs_scalar_const(value: &Value) -> bool {
    value.is_string() || value.is_number()
}

/// The MFJS validator's supported keyword set, exactly (see
/// [`validate_mfjs_parameters`]). Exposed for the registry oracle's
/// relaxed-arm keyword-drift gate: a relaxed schema ships verbatim, so a
/// keyword appearing there outside this whitelist — or the reviewed
/// walle-default extras the catalog deliberately carries — must be a
/// conscious, test-visible decision (round-10 review).
pub(crate) const MFJS_SUPPORTED_KEYWORDS: &[&str] = &[
    "$ref",
    "$defs",
    "anyOf",
    "properties",
    "additionalProperties",
    "items",
    "type",
    "enum",
    "required",
    "default",
    "description",
];

/// The reviewed keyword extras the relaxed (`strict:false`) Moonshot lane
/// admits beyond [`MFJS_SUPPORTED_KEYWORDS`]. ONE constant, shared by the
/// production gate (`client::chat::moonshot_relaxed_schema_keywords_are_supported`)
/// and the registry catalog oracle's drift gate
/// (`tools::registry::tests`), so a keyword can never drift between what
/// production admits and what CI measures (round-19 review; the previous
/// duplicated copies were kept in step only by a doc comment).
///
/// This is NOT a widening of the MFJS contract. It is the exact reviewed set
/// the first-party relaxed built-ins deliberately carry: the walle
/// default-level keywords the vendor's own static checker flags, plus the
/// keywords walle's source accepts at its default level that the published
/// MFJS specification's narrower whitelist omits. Dropping them would
/// silently shrink the shipped catalog; the residual they represent is what
/// the merge-gating live smoke settles, and it is disclosed in the PR body.
///
/// Everything outside `MFJS_SUPPORTED_KEYWORDS` ∪ this set — `not`,
/// `if`/`then`/`else`, `unevaluatedProperties`, `contains`,
/// `propertyNames`, `patternProperties`, `uniqueItems`, `multipleOf`,
/// `definitions`, `dependencies`, `examples` and
/// the rest — drops the tool per-tool rather than reaching the wire, because
/// the relaxed lane ships a declared schema VERBATIM and a rejection there is
/// a whole-request 400 against a session-pinned tools array. A new keyword
/// here must be a conscious, test-visible decision.
pub(crate) const MOONSHOT_RELAXED_REVIEWED_KEYWORDS: &[&str] = &[
    // The walle default-level keywords the reviewed relaxed built-ins carry.
    "oneOf",
    "const",
    "dependentSchemas",
    // The conditional-requirement family ships as a pair: the provider guide
    // documents both spellings as reaching the wire, and an existing MCP tool
    // declaring only `dependentRequired` would vanish from the catalog on
    // this route alone while its `dependentSchemas` sibling passed
    // (round-19 review P2).
    "dependentRequired",
    // Keywords walle's source accepts at its default level but the MFJS
    // specification's narrower whitelist does not.
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "minProperties",
    "maxProperties",
    "pattern",
    "format",
    "title",
    "$comment",
    "$id",
    "$schema",
    "prefixItems",
];

/// Whether one keyword is inside the MFJS validator's supported set.
/// Test-only: production reads [`MFJS_SUPPORTED_KEYWORDS`] directly in
/// [`validate_mfjs_parameters`]; the predicate exists for the registry
/// oracle's relaxed-arm keyword-drift gate.
#[cfg(test)]
pub(crate) fn mfjs_keyword_is_supported(keyword: &str) -> bool {
    MFJS_SUPPORTED_KEYWORDS.contains(&keyword)
}

/// Validate one fully normalized MFJS function-parameters schema.
///
/// Every error is a fixed enum variant: schemas can originate in MCP or
/// runtime tools and may contain private names or values, so diagnostics must
/// never echo a keyword, property, reference, or literal from the document.
///
/// The keyword whitelist is the MFJS specification's supported set, exactly:
/// `$ref` (internal, already inlined at the root), root-only `$defs`, `anyOf`,
/// `properties`, `additionalProperties`, `items`, `type`, `enum`, `required`,
/// `default`, and `description`. The specification's own source
/// (walle `SupportedKeywords`) additionally accepts `title`, `$id`, and the
/// min/max bound keywords, but its published specification does not — on the
/// conflicting documents the specification text governs, so the narrower set
/// wins. Annotations are stripped upstream; bounds fail validation.
pub fn validate_mfjs_parameters(parameters: &Value) -> Result<(), KimiParameterSchemaError> {
    // Depth and byte budgets are checked once here (the caller's entry guard
    // re-checks defensively); a second byte serialization after the root
    // checks was dead duplication — nothing mutates in between (round-10
    // review).
    if !schema_within_mfjs_local_budgets(parameters) {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    let root = parameters
        .as_object()
        .ok_or(KimiParameterSchemaError::RootMustBeObject)?;
    if root.contains_key("oneOf")
        || root.contains_key("anyOf")
        || root.contains_key("allOf")
        || root.contains_key("$ref")
        || root.get("type").and_then(Value::as_str) != Some("object")
    {
        return Err(KimiParameterSchemaError::RootMustBeObject);
    }

    let mut state = MfjsValidationState::new(parameters);
    state.validate_schema(parameters, true, false, 0, 0)?;

    let mut visiting_refs = HashSet::new();
    let mut termination_state = MfjsTerminationState::default();
    if !mfjs_schema_can_terminate(
        parameters,
        parameters,
        &mut visiting_refs,
        0,
        &mut termination_state,
    )? {
        return Err(KimiParameterSchemaError::NonTerminatingReference);
    }
    if let Some(definitions) = root.get("$defs").and_then(Value::as_object) {
        for definition in definitions.values() {
            visiting_refs.clear();
            if !mfjs_schema_can_terminate(
                definition,
                parameters,
                &mut visiting_refs,
                0,
                &mut termination_state,
            )? {
                return Err(KimiParameterSchemaError::NonTerminatingReference);
            }
        }
    }

    // One shared walk state across the root and every named definition: the
    // memo is keyed by (node identity, depths), so definitions that share
    // reference subgraphs are not re-walked, and the work budget covers the
    // whole document instead of restarting per definition.
    let mut state = MfjsExpandedWalkState::default();
    validate_mfjs_expanded_depth(parameters, parameters, 0, 0, &mut state)?;
    if let Some(definitions) = root.get("$defs").and_then(Value::as_object) {
        for definition in definitions.values() {
            validate_mfjs_expanded_depth(definition, parameters, 0, 0, &mut state)?;
        }
    }
    Ok(())
}

// Resource budgets mirror the walle validator's own defaults (source
// comparison against `conf.go`, `DefaultValidatorConfig`, fetched from
// <https://github.com/MoonshotAI/walle> on 2026-11-05 — a source-comparison
// note, not a document clause: the MFJS specification sets no numeric
// limits): MaxAnyOfItems=500, MaxTotalPropertiesKeysNum=3000,
// MaxSchemaDepth=30, MaxEnumItems=1000, MaxEnumStringLength=75000.
// MaxSchemaSize=120000 below already matches. Local rules deliberately take
// the stricter intersection and must not be relaxed merely because walle
// accepts a shape: the enum-length budget arms at any entry count rather
// than walle's 250-value floor (a small enum must not carry one oversized
// string), and MFJS_MAX_TOTAL_ENUM_VALUES is document-wide rather than
// per-node. MFJS_MAX_STRUCTURAL_DEPTH is also an engine-local safety guard;
// raw input is checked iteratively before clone or recursive normalization.
const MFJS_MAX_ANY_OF_ITEMS: usize = 500;
const MFJS_MAX_OBJECT_DEPTH: usize = 30;
const MFJS_MAX_TOTAL_PROPERTIES: usize = 3_000;
const MFJS_MAX_TOTAL_ENUM_VALUES: usize = 1_000;
const MFJS_MAX_ENUM_STRING_LENGTH: usize = 75_000;
const MFJS_MAX_SCHEMA_BYTES: usize = 120_000;
const MFJS_MAX_STRUCTURAL_DEPTH: usize = 64;
// Expanded-reference walk budget (review 5886233560): the memoized walk
// below evaluates each (node, property depth, structural depth) state once,
// so a shared acyclic reference DAG costs linear work instead of one walk
// per path. The cap bounds the residual worst case — a byte-budget document
// whose nodes sit at many distinct depth combinations — and fails closed
// into the same per-tool drop any other resource-limit error takes.
const MFJS_MAX_EXPANDED_STATES: usize = 100_000;
// 2^53-1: the IEEE-754 double precision bound JSON numbers interoperate
// through — an interop ceiling, not a document clause.
const MFJS_MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

struct MfjsValidationState<'a> {
    document: &'a Value,
    total_properties: usize,
    total_enum_values: usize,
}

impl<'a> MfjsValidationState<'a> {
    fn new(document: &'a Value) -> Self {
        Self {
            document,
            total_properties: 0,
            total_enum_values: 0,
        }
    }

    fn validate_schema(
        &mut self,
        schema: &Value,
        is_root: bool,
        allow_empty: bool,
        property_depth: usize,
        structural_depth: usize,
    ) -> Result<(), KimiParameterSchemaError> {
        if structural_depth > MFJS_MAX_STRUCTURAL_DEPTH {
            return Err(KimiParameterSchemaError::ResourceLimitExceeded);
        }
        let obj = schema
            .as_object()
            .ok_or(KimiParameterSchemaError::InvalidSchemaNode)?;
        if obj.is_empty() {
            return if allow_empty {
                Ok(())
            } else {
                Err(KimiParameterSchemaError::MissingType)
            };
        }

        // The specification's supported keyword set, exactly. The walle
        // source's `SupportedKeywords` additionally contains `title`, `$id`,
        // and the min/max bound keywords, but the published specification
        // does not list them; the document governs, so they sit outside this
        // set. The Kimi candidate pipeline keeps bounds deliberately (only
        // annotations are stripped upstream), so a bounds-carrying schema
        // reaches and fails THIS rejection — which is exactly why tools
        // carrying such keywords must opt into the explicit strict:false
        // relaxed lane at their ToolSpec boundary (review 6061318874).
        if obj
            .keys()
            .any(|keyword| !MFJS_SUPPORTED_KEYWORDS.contains(&keyword.as_str()))
        {
            return Err(KimiParameterSchemaError::UnsupportedKeyword);
        }

        if obj
            .get("description")
            .is_some_and(|value| !value.is_string())
        {
            return Err(KimiParameterSchemaError::InvalidKeywordValue);
        }

        if let Some(definitions) = obj.get("$defs") {
            if !is_root {
                return Err(KimiParameterSchemaError::InvalidKeywordValue);
            }
            let definitions = definitions
                .as_object()
                .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
            for (name, definition) in definitions {
                if name.is_empty()
                    || name.contains('/')
                    || !mfjs_definition_keys_are_addressable(definition)
                {
                    return Err(KimiParameterSchemaError::InvalidKeywordValue);
                }
                self.validate_schema(definition, false, false, 0, structural_depth + 1)?;
            }
        }

        if let Some(reference) = obj.get("$ref") {
            let reference = reference
                .as_str()
                .ok_or(KimiParameterSchemaError::InvalidReference)?;
            if resolve_mfjs_reference(self.document, reference).is_none() {
                return Err(KimiParameterSchemaError::InvalidReference);
            }
            let allowed_ref_sibling = |key: &str| {
                matches!(key, "$ref" | "description") || (is_root && matches!(key, "$defs"))
            };
            if obj.keys().any(|key| !allowed_ref_sibling(key)) {
                return Err(KimiParameterSchemaError::InvalidReference);
            }
            return Ok(());
        }

        if let Some(any_of) = obj.get("anyOf") {
            let branches = any_of
                .as_array()
                .filter(|branches| !branches.is_empty() && branches.len() <= MFJS_MAX_ANY_OF_ITEMS)
                .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
            let allowed_union_sibling = |key: &str| {
                matches!(key, "anyOf" | "description") || (is_root && matches!(key, "$defs"))
            };
            if obj.keys().any(|key| !allowed_union_sibling(key)) {
                return Err(KimiParameterSchemaError::InvalidKeywordValue);
            }
            for branch in branches {
                self.validate_schema(branch, false, false, property_depth, structural_depth + 1)?;
            }
            return Ok(());
        }

        let schema_type = obj
            .get("type")
            .and_then(Value::as_str)
            .filter(|schema_type| is_mfjs_concrete_type(schema_type))
            .ok_or(KimiParameterSchemaError::MissingType)?;
        if obj
            .keys()
            .any(|keyword| !mfjs_keyword_allowed_for_type(keyword, schema_type, is_root))
        {
            return Err(KimiParameterSchemaError::InvalidKeywordValue);
        }

        if let Some(values) = obj.get("enum") {
            validate_mfjs_enum(values, schema_type, self)?;
        }

        if let Some(properties) = obj.get("properties") {
            let properties = properties
                .as_object()
                .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
            self.total_properties = self
                .total_properties
                .checked_add(properties.len())
                .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
            if self.total_properties > MFJS_MAX_TOTAL_PROPERTIES {
                return Err(KimiParameterSchemaError::ResourceLimitExceeded);
            }
            for (name, property) in properties {
                if name.is_empty()
                    || matches!(
                        name.as_str(),
                        "$defs" | "$ref" | "anyOf" | "required" | "additionalProperties"
                    )
                {
                    return Err(KimiParameterSchemaError::InvalidKeywordValue);
                }
                let child_depth = property_depth
                    .checked_add(1)
                    .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
                if child_depth > MFJS_MAX_OBJECT_DEPTH {
                    return Err(KimiParameterSchemaError::ResourceLimitExceeded);
                }
                self.validate_schema(property, false, false, child_depth, structural_depth + 1)?;
            }
        }

        if let Some(required) = obj.get("required") {
            let required = required
                .as_array()
                .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
            let properties = obj
                .get("properties")
                .and_then(Value::as_object)
                .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
            let mut seen = HashSet::new();
            for name in required {
                let name = name
                    .as_str()
                    .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
                if name.is_empty() || !properties.contains_key(name) || !seen.insert(name) {
                    return Err(KimiParameterSchemaError::InvalidKeywordValue);
                }
            }
        }

        if let Some(additional) = obj.get("additionalProperties") {
            match additional {
                Value::Bool(_) => {}
                Value::Object(_) => self.validate_schema(
                    additional,
                    false,
                    true,
                    property_depth,
                    structural_depth + 1,
                )?,
                _ => return Err(KimiParameterSchemaError::InvalidKeywordValue),
            }
        }

        if let Some(items) = obj.get("items") {
            self.validate_schema(items, false, false, property_depth, structural_depth + 1)?;
        }

        Ok(())
    }
}

fn is_mfjs_concrete_type(schema_type: &str) -> bool {
    matches!(
        schema_type,
        "null" | "boolean" | "object" | "array" | "number" | "integer" | "string"
    )
}

fn mfjs_keyword_allowed_for_type(keyword: &str, schema_type: &str, is_root: bool) -> bool {
    // The specification's per-type keyword placement, exactly. `title`, the
    // min/max bound keywords, and `$id` are not listed in the specification
    // and no longer appear anywhere on the wire (the sanitizer strips the
    // advisory ones); only a direct unsanitized validation call can see them
    // here, and they fail closed like any other unlisted keyword.
    //
    // `default` is the one keyword the specification deliberately keeps
    // type-free: "default 字段为目标输出提供一个默认值……这儿不做类型检查，
    // 需要调用者自行保证其值类型内容和所在位置期望的内容相匹配" (any value,
    // any node; <https://github.com/MoonshotAI/walle/blob/main/docs/
    // mfjs-spec.zh.md>, fetched 2026-11-05). The engine therefore neither
    // restricts its placement by node type nor type-checks its value — the
    // caller owns the value's correctness, exactly as the document says.
    // Placement caveat (review 4604994865): the earlier `$ref`-sibling and
    // union-sibling whitelists below still refuse `default`, so a default
    // beside either form drops the whole tool. That restriction predates
    // the default support and stays disclosed rather than widened here.
    if is_root && keyword == "$defs" {
        return true;
    }
    if matches!(keyword, "type" | "description" | "default") {
        return true;
    }
    match schema_type {
        "object" => matches!(keyword, "properties" | "required" | "additionalProperties"),
        "array" => keyword == "items",
        "string" | "number" | "integer" => keyword == "enum",
        "boolean" | "null" => false,
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MfjsLiteralKind {
    Integer,
    Number,
    String,
}

fn mfjs_literal_kind(value: &Value) -> Option<MfjsLiteralKind> {
    if value.is_string() {
        return Some(MfjsLiteralKind::String);
    }
    let number = value.as_number()?;
    if number.is_i64() || number.is_u64() {
        Some(MfjsLiteralKind::Integer)
    } else {
        Some(MfjsLiteralKind::Number)
    }
}

/// The single MFJS type an `enum` member set maps onto, or `None` when the
/// members have no exact typed landing: a string beside a numeric member,
/// or an unsupported literal. Homogeneous members map onto their own type,
/// and an integral member beside a float member maps onto `number` — MFJS
/// type `number` admits both spellings (the validator's `number` arm takes
/// every JSON number, integers included), the members stay pinned by the
/// `enum`, and the mixed set previously failed `MissingType` although the
/// typed form was exact (round-13 review; round-10 review — Pydantic v2
/// emits untyped `{"enum":[...]}` for plain Python Enums, and
/// `{enum:[...]}` ≡ `{type:"string",enum:[...]}` exactly).
fn mfjs_enum_member_type(values: &[Value]) -> Option<&'static str> {
    let mut saw_string = false;
    let mut saw_integer = false;
    let mut saw_float = false;
    for value in values {
        match mfjs_literal_kind(value)? {
            MfjsLiteralKind::String => saw_string = true,
            MfjsLiteralKind::Integer => saw_integer = true,
            MfjsLiteralKind::Number => saw_float = true,
        }
    }
    if saw_string {
        return if saw_integer || saw_float {
            None
        } else {
            Some("string")
        };
    }
    if saw_integer || saw_float {
        // Integer-only keeps the tighter carrier; any float member widens
        // the exact landing to `number`, which is still exact because the
        // `enum` keeps pinning the members.
        Some(if saw_float { "number" } else { "integer" })
    } else {
        None
    }
}

fn validate_mfjs_enum(
    value: &Value,
    schema_type: &str,
    state: &mut MfjsValidationState<'_>,
) -> Result<(), KimiParameterSchemaError> {
    let values = value
        .as_array()
        .filter(|values| !values.is_empty())
        .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
    state.total_enum_values = state
        .total_enum_values
        .checked_add(values.len())
        .ok_or(KimiParameterSchemaError::ResourceLimitExceeded)?;
    if state.total_enum_values > MFJS_MAX_TOTAL_ENUM_VALUES {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }

    let values_match_type = match schema_type {
        "string" => values.iter().all(Value::is_string),
        "integer" => values
            .iter()
            .all(|value| mfjs_integer_value(value).is_some()),
        "number" => values.iter().all(Value::is_number),
        _ => false,
    };
    if !values_match_type {
        return Err(KimiParameterSchemaError::InvalidKeywordValue);
    }

    // The per-string length budget arms at any entry count: gating it on a
    // minimum enum size would let a small enum carry one oversized string
    // the wire rejects (round-4 review).
    let encoded_length = values.iter().try_fold(0usize, |total, value| {
        let literal_length = value
            .as_str()
            .map(str::len)
            .unwrap_or_else(|| value.to_string().len());
        total.checked_add(literal_length)
    });
    if encoded_length.is_none_or(|length| length > MFJS_MAX_ENUM_STRING_LENGTH) {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    Ok(())
}

fn mfjs_integer_value(value: &Value) -> Option<f64> {
    let value = value.as_number()?.as_f64()?;
    (value.is_finite() && value.fract() == 0.0 && value.abs() <= MFJS_MAX_SAFE_INTEGER)
        .then_some(value)
}

fn resolve_mfjs_reference<'a>(document: &'a Value, reference: &str) -> Option<&'a Value> {
    if reference == "#" {
        return Some(document);
    }
    let name = reference.strip_prefix("#/$defs/")?;
    // Admission and resolution must judge one spelling: the JSON Pointer
    // lookup below decodes `~1`→`/` and `~0`→`~` (serde_json applies the
    // same replace order), so the single-name rule runs on the decoded form.
    // A literal `~1` in a `$defs` key stays reachable through its escaped
    // `~01` spelling, while an escaped slash can no longer pass the raw-name
    // check and then resolve elsewhere — deeper into the document or into a
    // misleading `InvalidReference` (round-4 review).
    let decoded = name.replace("~1", "/").replace("~0", "~");
    if decoded.is_empty() || decoded.contains('/') {
        return None;
    }
    document
        .pointer(&reference[1..])
        .filter(|target| target.is_object())
}

/// walle's `validateNoSlashInKeys`: inside a `$defs` entry, every object
/// key at any nesting — through object values and array elements, literal
/// instance data included — must be slash-free, because a JSON Pointer
/// segment cannot address a key that carries `/`. The entry budget has
/// already bounded the depth, so the recursion is stack-safe. Checking only
/// the entry's own keys let a definition-local property such as
/// `"text/html"` ship on a document the server rejects (round-9 review).
fn mfjs_definition_keys_are_addressable(value: &Value) -> bool {
    match value {
        Value::Object(obj) => obj
            .iter()
            .all(|(key, child)| !key.contains('/') && mfjs_definition_keys_are_addressable(child)),
        Value::Array(items) => items.iter().all(mfjs_definition_keys_are_addressable),
        _ => true,
    }
}

/// Termination is a pure function of the node: the walk only descends into
/// schemas a finite instance is actually forced through (required object
/// properties, arrays with a positive `minItems`), so an untainted verdict
/// memoizes on node identity and structural depth alone. Nodes whose subtree
/// hit the reference-cycle guard keep their path context — a guard early
/// return is only valid for the active reference set — so they are never
/// memoized and instead re-walk per path under the strict total-state
/// budget. This keeps shared acyclic reference DAGs linear without paying
/// one owned active-path key per visited path (review 4689524122).
#[derive(Default)]
struct MfjsTerminationState {
    memo: std::collections::HashMap<(usize, usize), bool>,
    work: usize,
    cycle_guard_hits: usize,
}

fn mfjs_schema_can_terminate(
    schema: &Value,
    document: &Value,
    visiting_refs: &mut HashSet<String>,
    structural_depth: usize,
    state: &mut MfjsTerminationState,
) -> Result<bool, KimiParameterSchemaError> {
    if structural_depth > MFJS_MAX_STRUCTURAL_DEPTH {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    // Every call is charged, reference hops and memo hits included. The
    // memo makes a state's subtree cost once; what it did not bound was the
    // fan-out in front of it — a re-walked node with hundreds of `$ref`
    // children spent one uncharged hop per child per visit, so a ~20 KB
    // document ran millions of calls against a 100,000 budget (round-9
    // review P2-2). Each per-branch `visiting_refs` clone precedes exactly
    // one charged call, so charging calls bounds the clones too.
    state.work += 1;
    if state.work > MFJS_MAX_EXPANDED_STATES {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    let obj = schema
        .as_object()
        .ok_or(KimiParameterSchemaError::InvalidSchemaNode)?;

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        if !visiting_refs.insert(reference.to_string()) {
            state.cycle_guard_hits += 1;
            return Ok(false);
        }
        let target = resolve_mfjs_reference(document, reference)
            .ok_or(KimiParameterSchemaError::InvalidReference)?;
        let terminates =
            mfjs_schema_can_terminate(target, document, visiting_refs, structural_depth + 1, state);
        visiting_refs.remove(reference);
        return terminates;
    }

    let key = (schema as *const Value as usize, structural_depth);
    if let Some(cached) = state.memo.get(&key) {
        return Ok(*cached);
    }

    let guards_before = state.cycle_guard_hits;
    let result = (|| {
        if let Some(branches) = obj.get("anyOf").and_then(Value::as_array) {
            for branch in branches {
                let mut branch_refs = visiting_refs.clone();
                if mfjs_schema_can_terminate(
                    branch,
                    document,
                    &mut branch_refs,
                    structural_depth + 1,
                    state,
                )? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }

        match obj.get("type").and_then(Value::as_str) {
            Some("object") => {
                // walle's termination test is instance-based ("whether a
                // finite instance exists"): optional properties and
                // unconstrained additional keys are omission exits, so only
                // REQUIRED properties can force a recursion that never
                // bottoms out. A required name with no declared property is
                // a malformed node and fails closed.
                if let Some(required) = obj.get("required").and_then(Value::as_array)
                    && !required.is_empty()
                {
                    let properties = obj
                        .get("properties")
                        .and_then(Value::as_object)
                        .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
                    for name in required {
                        let property = name
                            .as_str()
                            .and_then(|name| properties.get(name))
                            .ok_or(KimiParameterSchemaError::InvalidKeywordValue)?;
                        let mut property_refs = visiting_refs.clone();
                        if !mfjs_schema_can_terminate(
                            property,
                            document,
                            &mut property_refs,
                            structural_depth + 1,
                            state,
                        )? {
                            return Ok(false);
                        }
                    }
                }
                Ok(true)
            }
            Some("array") => {
                // An array whose lower bound is zero admits the empty
                // instance, so a cyclic `items` schema still terminates;
                // only a positive `minItems` forces an element (and only
                // MFJS-unsupported bounds ever reach here unsanitized, so
                // an absent keyword reads as zero).
                let min_items = obj.get("minItems").and_then(Value::as_u64).unwrap_or(0);
                if min_items == 0 {
                    return Ok(true);
                }
                // MFJS allows `items` to be absent, and an unconstrained
                // array can always be satisfied, so absent `items` counts
                // as terminating instead of failing with InvalidSchemaNode.
                let Some(items) = obj.get("items") else {
                    return Ok(true);
                };
                mfjs_schema_can_terminate(
                    items,
                    document,
                    visiting_refs,
                    structural_depth + 1,
                    state,
                )
            }
            Some(schema_type) if is_mfjs_concrete_type(schema_type) => Ok(true),
            _ => Err(KimiParameterSchemaError::MissingType),
        }
    })();
    if let Ok(terminates) = result
        && state.cycle_guard_hits == guards_before
    {
        state.memo.insert(key, terminates);
    }
    result
}

/// Shared state for one [`validate_mfjs_expanded_depth`] traversal.
///
/// `completed` memoizes fully-walked (node identity, depths) states. The
/// walk descends into schemas a finite instance is forced through, so a
/// node's traversal is path-independent and needs no active-reference key;
/// a node whose subtree hit the reference-cycle guard keeps its path
/// context, so its entry is removed again and other paths re-walk it under
/// the strict total-state budget (review 4689524122). `visiting_refs` stays
/// the per-path cycle guard. `work` counts computed states against
/// [`MFJS_MAX_EXPANDED_STATES`].
#[derive(Default)]
struct MfjsExpandedWalkState {
    visiting_refs: HashSet<String>,
    completed: HashSet<(usize, usize, usize)>,
    work: usize,
    cycle_guard_hits: usize,
}

fn validate_mfjs_expanded_depth(
    schema: &Value,
    document: &Value,
    property_depth: usize,
    structural_depth: usize,
    state: &mut MfjsExpandedWalkState,
) -> Result<(), KimiParameterSchemaError> {
    if property_depth > MFJS_MAX_OBJECT_DEPTH || structural_depth > MFJS_MAX_STRUCTURAL_DEPTH {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    // Charged on entry, before the reference arm: like the termination walk,
    // an uncharged hop per `$ref` child let a re-walked node spend an
    // unbounded number of calls in front of the budget (round-9 review
    // P2-2).
    state.work += 1;
    if state.work > MFJS_MAX_EXPANDED_STATES {
        return Err(KimiParameterSchemaError::ResourceLimitExceeded);
    }
    let obj = schema
        .as_object()
        .ok_or(KimiParameterSchemaError::InvalidSchemaNode)?;

    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        if !state.visiting_refs.insert(reference.to_string()) {
            state.cycle_guard_hits += 1;
            return Ok(());
        }
        let target = resolve_mfjs_reference(document, reference)
            .ok_or(KimiParameterSchemaError::InvalidReference)?;
        let result = validate_mfjs_expanded_depth(
            target,
            document,
            property_depth,
            structural_depth + 1,
            state,
        );
        state.visiting_refs.remove(reference);
        return result;
    }

    // The document is never mutated during validation, so the node address
    // is a stable identity for the memo. Insert before walking so a
    // descendant re-entry skips instead of re-descending; a cycle-tainted
    // node drops its entry after the walk.
    let state_key = (
        schema as *const Value as usize,
        property_depth,
        structural_depth,
    );
    if !state.completed.insert(state_key) {
        return Ok(());
    }

    let guards_before = state.cycle_guard_hits;
    if let Some(properties) = obj.get("properties").and_then(Value::as_object) {
        for property in properties.values() {
            validate_mfjs_expanded_depth(
                property,
                document,
                property_depth + 1,
                structural_depth + 1,
                state,
            )?;
        }
    }
    if let Some(items) = obj.get("items") {
        validate_mfjs_expanded_depth(items, document, property_depth, structural_depth + 1, state)?;
    }
    if let Some(additional) = obj
        .get("additionalProperties")
        .filter(|additional| additional.is_object())
    {
        validate_mfjs_expanded_depth(
            additional,
            document,
            property_depth,
            structural_depth + 1,
            state,
        )?;
    }
    if let Some(branches) = obj.get("anyOf").and_then(Value::as_array) {
        for branch in branches {
            validate_mfjs_expanded_depth(
                branch,
                document,
                property_depth,
                structural_depth + 1,
                state,
            )?;
        }
    }
    if state.cycle_guard_hits != guards_before {
        state.completed.remove(&state_key);
    }
    Ok(())
}

#[cfg(test)]
mod kimi_tests {
    use super::*;
    use crate::tools::apply_patch::ApplyPatchTool;
    use crate::tools::spec::ToolSpec;
    use serde_json::json;

    #[test]
    fn kimi_sanitize_intersects_parent_type_and_drops_contradictory_branches() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "handle": {
                    "type": "string",
                    "anyOf": [
                        {"type": "string"},
                        {"type": "null"},
                        {"type": "integer"}
                    ]
                }
            }
        });
        sanitize_for_kimi(&mut schema).expect("satisfiable schema must sanitize");
        let handle = &schema["properties"]["handle"];
        assert!(!handle.as_object().unwrap().contains_key("type"));
        let any_of = handle["anyOf"].as_array().unwrap();
        assert_eq!(any_of.len(), 1);
        assert_eq!(any_of[0]["type"], "string");
    }

    #[test]
    fn kimi_sanitize_injects_missing_anyof_item_types() {
        let mut schema = json!({
            "type": "object",
            "anyOf": [
                {"properties": {"path": {"type": "string"}}},
                {"required": ["url"], "properties": {"url": {"type": "string"}}}
            ]
        });

        sanitize_for_kimi(&mut schema).expect("satisfiable schema must sanitize");

        assert!(
            !schema.as_object().unwrap().contains_key("type"),
            "parent type should be removed"
        );
        let any_of = schema["anyOf"].as_array().unwrap();
        assert_eq!(any_of[0]["type"], "object");
        assert_eq!(any_of[1]["type"], "object");
    }

    #[test]
    fn mfjs_expanded_walk_memoizes_shared_reference_subgraphs() {
        // A compact acyclic DAG of shared `$ref`s (review 5886233560): every
        // Di branches to D(i+1) twice, so the expanded-depth walk crosses
        // this document along 2^22 paths. The memo evaluates each (node,
        // depth) state once — linear work on a ~2 KB document — instead of
        // recomputing every shared subgraph per path inside synchronous
        // request preparation. Removing the memo makes this test order of
        // magnitude slower while still passing; the state-count budget
        // bounds the residual worst case.
        let mut definitions = serde_json::Map::new();
        definitions.insert(
            "D22".to_string(),
            json!({"type": "object", "properties": {"end": {"type": "string"}}}),
        );
        for level in (0..22).rev() {
            definitions.insert(
                format!("D{level}"),
                json!({
                    "type": "object",
                    "properties": {
                        "p": {"$ref": format!("#/$defs/D{}", level + 1)},
                        "q": {"$ref": format!("#/$defs/D{}", level + 1)}
                    }
                }),
            );
        }
        let schema = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/D0"}},
            "$defs": Value::Object(definitions)
        });

        validate_mfjs_parameters(&schema).expect("a shared-reference DAG must validate");
    }

    #[test]
    fn mfjs_termination_prepass_memoizes_required_shared_reference_dags() {
        // Required properties are what the instance-based termination rule
        // forces the walk through, so the shared-DAG shape below is the
        // real worst case. The node+depth memo keeps the walk linear
        // instead of exploring 2^depth duplicate paths.
        let mut definitions = serde_json::Map::new();
        definitions.insert(
            "D21".to_string(),
            json!({"type": "object", "properties": {"end": {"type": "string"}}}),
        );
        for level in (0..21).rev() {
            definitions.insert(
                format!("D{level}"),
                json!({
                    "type": "object",
                    "required": ["p", "q"],
                    "properties": {
                        "p": {"$ref": format!("#/$defs/D{}", level + 1)},
                        "q": {"$ref": format!("#/$defs/D{}", level + 1)}
                    }
                }),
            );
        }
        let schema = json!({
            "type": "object",
            "required": ["a"],
            "properties": {"a": {"$ref": "#/$defs/D0"}},
            "$defs": Value::Object(definitions)
        });

        validate_mfjs_parameters(&schema)
            .expect("the context-aware termination memo must keep a shared DAG linear");
    }

    #[test]
    fn mfjs_termination_memo_includes_active_reference_context() {
        // The cycle must run through a REQUIRED property to be real under
        // the instance-based termination rule: an optional property is an
        // omission exit. The first context's false verdict is guard-tainted,
        // so it must not leak into the context without R.
        let document = json!({
            "type": "object",
            "properties": {},
            "$defs": {
                "R": {"type": "string"},
                "Shared": {
                    "type": "object",
                    "required": ["again"],
                    "properties": {"again": {"$ref": "#/$defs/R"}}
                }
            }
        });
        let shared = document.pointer("/$defs/Shared").unwrap();
        let mut visiting = HashSet::from(["#/$defs/R".to_string()]);
        let mut state = MfjsTerminationState::default();

        assert!(
            !mfjs_schema_can_terminate(shared, &document, &mut visiting, 0, &mut state)
                .expect("an active R is a cycle in the first context")
        );
        visiting.clear();
        assert!(
            mfjs_schema_can_terminate(shared, &document, &mut visiting, 0, &mut state)
                .expect("R terminates when it is no longer active"),
            "a false result cached under active R must not leak into a context without R"
        );
    }

    #[test]
    fn mfjs_termination_admits_recursion_through_an_optional_property() {
        // Review 4689524112: walle's termination test is instance-based —
        // omitting an optional property is a finite instance, so recursion
        // through it terminates and must not fail the tool.
        let schema = json!({
            "type": "object",
            "properties": {"next": {"$ref": "#/$defs/node"}},
            "$defs": {
                "node": {
                    "type": "object",
                    "properties": {
                        "value": {"type": "string"},
                        "next": {"$ref": "#/$defs/node"}
                    }
                }
            }
        });

        validate_mfjs_parameters(&schema)
            .expect("optional-property recursion has a finite instance");
    }

    #[test]
    fn mfjs_termination_admits_recursion_through_an_unbounded_array() {
        // The empty array is a finite instance when no positive minItems
        // forces an element, so a recursive `items` schema terminates.
        let schema = json!({
            "type": "object",
            "properties": {"children": {"type": "array", "items": {"$ref": "#/$defs/node"}}},
            "$defs": {
                "node": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "children": {"type": "array", "items": {"$ref": "#/$defs/node"}}
                    }
                }
            }
        });

        validate_mfjs_parameters(&schema).expect("empty-array recursion terminates");
    }

    #[test]
    fn mfjs_termination_still_rejects_recursion_through_required_properties() {
        // A required property forces at least one more nesting level, so the
        // cycle never bottoms out — exactly walle's rejected shape.
        let schema = json!({
            "type": "object",
            "required": ["next"],
            "properties": {"next": {"$ref": "#/$defs/node"}},
            "$defs": {
                "node": {
                    "type": "object",
                    "required": ["next"],
                    "properties": {"next": {"$ref": "#/$defs/node"}}
                }
            }
        });

        assert_eq!(
            validate_mfjs_parameters(&schema).unwrap_err(),
            KimiParameterSchemaError::NonTerminatingReference
        );
    }

    #[test]
    fn mfjs_expanded_walk_keeps_the_property_depth_budget_through_shared_refs() {
        // The memo is keyed by depth too (review 5886233560): the same
        // shared definition must be walked at every distinct property depth
        // it is reached at, so the depth budget still fires through a ref.
        // The deep wrapper chain reaches the shared five-level definition at
        // property depth 28; its innermost leaf lands past
        // MFJS_MAX_OBJECT_DEPTH and must be rejected — a node-only memo
        // would inherit the shallow walk's verdict and wave it through.
        let deep_definition = json!({
            "type": "object",
            "properties": {
                "l1": {"type": "object", "properties": {
                    "l2": {"type": "object", "properties": {
                        "l3": {"type": "object", "properties": {
                            "l4": {"type": "string"}
                        }}
                    }}
                }}
            }
        });
        let mut deep_property = json!({"$ref": "#/$defs/leaf5"});
        for _ in 0..27 {
            deep_property = json!({"type": "object", "properties": {"w": deep_property}});
        }
        let schema = json!({
            "type": "object",
            "properties": {
                "shallow": {"$ref": "#/$defs/leaf5"},
                "deep": deep_property
            },
            "$defs": {"leaf5": deep_definition}
        });

        assert!(
            matches!(
                validate_mfjs_parameters(&schema),
                Err(KimiParameterSchemaError::ResourceLimitExceeded)
            ),
            "the depth budget must fire through a shared ref: {schema}"
        );
    }

    #[test]
    fn mfjs_expanded_walk_memo_includes_active_reference_context() {
        let mut deep = json!({"type": "string"});
        for _ in 0..MFJS_MAX_OBJECT_DEPTH + 1 {
            deep = json!({"type": "object", "properties": {"next": deep}});
        }
        let document = json!({
            "type": "object",
            "properties": {},
            "$defs": {
                "R": {"type": "object", "properties": {"deep": deep}},
                "Shared": {
                    "type": "object",
                    "properties": {"again": {"$ref": "#/$defs/R"}}
                }
            }
        });
        let shared = document.pointer("/$defs/Shared").unwrap();
        let mut state = MfjsExpandedWalkState::default();
        state.visiting_refs.insert("#/$defs/R".to_string());

        validate_mfjs_expanded_depth(shared, &document, 0, 0, &mut state)
            .expect("the active R reference skips its subtree in the first context");
        state.visiting_refs.clear();

        assert_eq!(
            validate_mfjs_expanded_depth(shared, &document, 0, 0, &mut state),
            Err(KimiParameterSchemaError::ResourceLimitExceeded),
            "a cache entry created under an active R must not hide R's deep subtree"
        );
    }

    #[test]
    fn kimi_sanitize_preserves_type_injected_into_nested_anyof_item() {
        let mut schema = json!({
            "type": "object",
            "anyOf": [
                {
                    "anyOf": [
                        {"properties": {"path": {"type": "string"}}}
                    ]
                }
            ]
        });

        sanitize_for_kimi(&mut schema).expect("satisfiable schema must sanitize");

        let outer_item = &schema["anyOf"][0];
        assert!(outer_item.get("type").is_none());
        assert_eq!(outer_item["anyOf"][0]["type"], "object");
        assert!(
            !schema.as_object().unwrap().contains_key("type"),
            "outer parent type should be removed"
        );
    }

    #[test]
    fn kimi_sanitize_keeps_untyped_ref_branches_of_a_typed_parent_union() {
        // Round-4 review: an untyped `$ref` branch is exactly representable
        // as a union member when its resolved target carries the parent
        // type. Stamping the parent type onto it used to manufacture the
        // `type` + `$ref` sibling pair the MFJS ref-sibling whitelist
        // rejects, trading a resolvable reference for a misleading
        // `InvalidReference`.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "payload": {
                    "type": "object",
                    "anyOf": [{"$ref": "#/$defs/A"}, {"type": "string"}]
                }
            },
            "$defs": {
                "A": {"type": "object", "properties": {"x": {"type": "string"}}}
            }
        });

        sanitize_for_kimi(&mut schema).expect("a $ref union branch must sanitize");

        let payload = &schema["properties"]["payload"];
        assert!(
            !payload.as_object().unwrap().contains_key("type"),
            "the verbatim reference target carries the parent type exactly"
        );
        let any_of = payload["anyOf"].as_array().unwrap();
        assert_eq!(any_of.len(), 1, "the disjoint string branch is removed");
        assert_eq!(
            any_of[0],
            json!({"$ref": "#/$defs/A"}),
            "the reference branch ships verbatim"
        );
    }

    #[test]
    fn kimi_sanitize_drops_a_ref_branch_disjoint_from_the_typed_parent() {
        // Round-5 review: verbatim-keeping an untyped `$ref` branch whose
        // target does not carry the parent type shipped a constraint-free
        // branch — the parent type has no wire carrier beside `$ref` or the
        // union keyword. A provably disjoint target is a dead branch and is
        // dropped exactly like a disjoint typed branch.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "payload": {
                    "type": "object",
                    "anyOf": [{"$ref": "#/$defs/S"}, {"type": "object"}]
                }
            },
            "$defs": {"S": {"type": "string"}}
        });

        sanitize_for_kimi(&mut schema).expect("a disjoint ref branch projects as dead");

        let payload = &schema["properties"]["payload"];
        assert!(!payload.as_object().unwrap().contains_key("type"));
        assert_eq!(payload["anyOf"], json!([{"type": "object"}]));
    }

    #[test]
    fn kimi_sanitize_aborts_a_node_when_a_ref_target_is_broader_than_the_parent() {
        // The direct sanitizer never follows references: the node keeps its
        // `type` + `anyOf` pair with the reference verbatim, deferring to
        // the validator.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "anyOf": [{"$ref": "#/$defs/N"}]
                }
            },
            "$defs": {"N": {"type": "number"}}
        });

        sanitize_for_kimi(&mut schema)
            .expect("the sanitizer defers the rejection to the validator");

        let count = &schema["properties"]["count"];
        assert_eq!(
            count["type"], "integer",
            "the parent type must stay on the node when a branch cannot project"
        );
        assert_eq!(count["anyOf"], json!([{"$ref": "#/$defs/N"}]));

        // The parameters pipeline inlines the resolvable reference first
        // (round-14 review), so the typed-parent projection sees the real
        // branch: `number` is strictly broader than `integer`, and the exact
        // intersection is the parent type alone — the over-broad branch is
        // subsumed, not shipped, and the exact form ships instead of the
        // old fail-closed rejection.
        let mut candidate = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer", "anyOf": [{"$ref": "#/$defs/N"}]}
            },
            "$defs": {"N": {"type": "number"}}
        });
        sanitize_for_kimi_parameters(&mut candidate)
            .expect("the subsumed over-broad branch leaves the exact parent type");
        assert_eq!(
            candidate["properties"]["count"],
            json!({"type": "integer"}),
            "the exact intersection is the parent type alone",
        );
    }

    #[test]
    fn kimi_sanitize_aborts_a_node_on_an_unresolvable_ref_branch() {
        // Same carrier rule for an unresolvable reference: exactness cannot
        // be proven, so the node keeps `type` + `anyOf` and validation
        // rejects the tool closed.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "anyOf": [{"$ref": "#/$defs/Missing"}]
                }
            }
        });

        sanitize_for_kimi(&mut schema)
            .expect("the sanitizer defers the rejection to the validator");

        let count = &schema["properties"]["count"];
        assert_eq!(count["type"], "integer");
        assert_eq!(count["anyOf"], json!([{"$ref": "#/$defs/Missing"}]));

        let mut candidate = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer", "anyOf": [{"$ref": "#/$defs/Missing"}]}
            }
        });
        assert!(
            sanitize_for_kimi_parameters(&mut candidate).is_err(),
            "an unresolvable branch reference must fail the tool closed"
        );
    }

    #[test]
    fn kimi_sanitize_narrows_array_typed_branches_to_the_parent_intersection() {
        // Same carrier rule for array-form `type` branches: members are
        // narrowed to their exact intersection with the parent, which is
        // always a single MFJS carrier — the parent whenever any member
        // survives as it, else the narrowed subtype — and the projection
        // falls through to the nested-union walk so `type` never ships
        // beside a union keyword. Re-shipping the narrowed array failed
        // validation outright and dropped the whole tool (round-6 review),
        // so this pin runs the full parameters pipeline, validator
        // included.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {
                    "type": "object",
                    "anyOf": [{"type": ["string", "object"]}, {"type": "string"}]
                },
                "b": {"type": "number", "anyOf": [{"type": ["string", "integer"]}]}
            }
        });

        sanitize_for_kimi_parameters(&mut schema)
            .expect("array-form types project onto a shippable wire form");

        let a = &schema["properties"]["a"];
        assert!(!a.as_object().unwrap().contains_key("type"));
        assert_eq!(
            a["anyOf"],
            json!([{"type": "object"}]),
            "the surviving member is narrowed to the intersection as a string"
        );
        let b = &schema["properties"]["b"];
        assert!(!b.as_object().unwrap().contains_key("type"));
        assert_eq!(b["anyOf"], json!([{"type": "integer"}]));

        // The common Optional[X] spelling: an array-form branch beside a
        // nested union narrows onto the carrier string and the nested union
        // projects exactly (null branch dies, the branch `type` is
        // absorbed), so the property ships instead of the tool dropping.
        let mut optional = json!({
            "type": "object",
            "properties": {
                "c": {
                    "type": "object",
                    "anyOf": [{"type": ["object", "null"]}, {"type": "null"}]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut optional)
            .expect("array-form + nested union projects exactly");
        let c = &optional["properties"]["c"];
        assert!(!c.as_object().unwrap().contains_key("type"));
        assert_eq!(
            c["anyOf"],
            json!([{"type": "object"}]),
            "the null branch dies and the array-form member stamps its carrier"
        );

        let mut all_dead = json!({
            "type": "object",
            "properties": {"a": {"type": "object", "anyOf": [{"type": ["string"]}]}}
        });
        assert_eq!(
            sanitize_for_kimi(&mut all_dead).unwrap_err(),
            KimiParameterSchemaError::ContradictoryParentUnion
        );

        // A member that is not a plain string cannot be intersected; the
        // node aborts closed instead of shipping un-narrowed.
        let mut unrepresentable = json!({
            "type": "object",
            "properties": {
                "a": {"type": "object", "anyOf": [{"type": ["string", 3]}]}
            }
        });
        sanitize_for_kimi(&mut unrepresentable)
            .expect("the sanitizer defers the rejection to the validator");
        let a = &unrepresentable["properties"]["a"];
        assert_eq!(a["type"], "object");
        assert_eq!(a["anyOf"], json!([{"type": ["string", 3]}]));
        // The deferral claim itself: the retained form must actually be what
        // the validator rejects, not a shape that slips through.
        let error = validate_mfjs_parameters(&unrepresentable)
            .expect_err("the validator must reject the retained non-string type member");
        assert_eq!(error, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn kimi_lane_ships_a_dead_nested_union_branch_by_dropping_the_branch() {
        // Round-6 review: a branch killed by its own nested union used to
        // raise the tool-fatal `ContradictoryParentUnion` even though the
        // node is satisfiable — dropping that one branch is the exact
        // projection. The diagnosis is reserved for the node whose whole
        // union dies.
        let mut satisfiable = json!({
            "type": "object",
            "properties": {
                "a": {"type": "object", "anyOf": [
                    {"type": "object"},
                    {"type": "object", "anyOf": [{"type": "null"}]}
                ]}
            }
        });
        sanitize_for_kimi_parameters(&mut satisfiable)
            .expect("the live branch keeps the node satisfiable");
        let a = &satisfiable["properties"]["a"];
        assert!(!a.as_object().unwrap().contains_key("type"));
        assert_eq!(
            a["anyOf"],
            json!([{"type": "object"}]),
            "only the live branch ships"
        );

        // When every branch dies the node is genuinely unsatisfiable and
        // the tool-fatal diagnosis stands.
        let mut all_dead = json!({
            "type": "object",
            "properties": {
                "a": {"type": "object", "anyOf": [
                    {"type": "object", "anyOf": [{"type": "null"}]},
                    {"type": "object", "anyOf": [{"type": "string"}]}
                ]}
            }
        });
        assert_eq!(
            sanitize_for_kimi(&mut all_dead).unwrap_err(),
            KimiParameterSchemaError::ContradictoryParentUnion,
            "a fully dead union still reports the contradiction"
        );
    }

    #[test]
    fn kimi_lane_ships_a_root_nullable_marker_from_the_registry_collapse() {
        // Round-6 review: the shared registry collapse stamps `nullable:
        // true` on every `anyOf: [{type: object, ...}, {type: null}]` root
        // (the standard Pydantic-Optional shape). At an object-only root
        // the marker admits nothing the wire does not already admit, so it
        // is dropped exactly; erroring here dropped those tools from every
        // Moonshot request.
        let mut collapsed = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a"],
            "nullable": true
        });
        sanitize_for_kimi_parameters(&mut collapsed)
            .expect("a root nullable marker ships as the exact object schema");
        assert!(collapsed.get("nullable").is_none(), "the marker is dropped");
        assert_eq!(
            collapsed,
            json!({
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "required": ["a"]
            })
        );

        // End-to-end through the shared registry lane that produces the
        // collapsed form.
        let mut pydantic_root = json!({
            "anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "null"}
            ]
        });
        sanitize(&mut pydantic_root);
        sanitize_for_kimi_parameters(&mut pydantic_root)
            .expect("the registry-collapsed Optional root ships");
        assert_eq!(
            pydantic_root["type"], "object",
            "the collapsed root keeps its object schema"
        );
    }

    #[test]
    fn kimi_sanitize_absorbs_a_true_branch_of_a_typed_parent_union() {
        // Round-4 review: bool-schema branches fail MFJS validation
        // verbatim and used to take the whole tool with them, while the
        // exact projection of `true` is absorption — the union IS the
        // parent type, including the single-branch case.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "anyOf": [true, {"type": "string"}]},
                "b": {"type": "string", "anyOf": [true]}
            }
        });

        sanitize_for_kimi(&mut schema).expect("true branches project exactly");

        assert_eq!(schema["properties"]["a"]["type"], "string");
        assert!(schema["properties"]["a"].get("anyOf").is_none());
        assert_eq!(schema["properties"]["b"]["type"], "string");
        assert!(schema["properties"]["b"].get("anyOf").is_none());
    }

    #[test]
    fn kimi_sanitize_absorbs_a_true_branch_inside_a_nested_union() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "object", "anyOf": [{"anyOf": [false, true]}]}
            }
        });

        sanitize_for_kimi(&mut schema)
            .expect("a nested union with a true branch collapses onto its type");

        let nested = &schema["properties"]["a"]["anyOf"][0];
        assert_eq!(nested["type"], "object");
        assert!(nested.get("anyOf").is_none());
    }

    #[test]
    fn kimi_sanitize_drops_false_branches_and_reports_an_all_false_union() {
        // `false` admits no instance: anyOf X,false ≡ X. The typed walk
        // proceeds on the survivors; a union of only `false` branches is
        // unsatisfiable and reports the same contradiction a fully
        // disjoint union does, instead of leaving an emptied union behind.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "anyOf": [false, {"type": "string"}]}
            }
        });

        sanitize_for_kimi(&mut schema).expect("the surviving branch keeps the union exact");

        let a = &schema["properties"]["a"];
        assert!(!a.as_object().unwrap().contains_key("type"));
        assert_eq!(a["anyOf"], json!([{"type": "string"}]));

        let mut unsatisfiable = json!({
            "type": "object",
            "properties": {"a": {"type": "string", "anyOf": [false]}}
        });
        assert_eq!(
            sanitize_for_kimi(&mut unsatisfiable).unwrap_err(),
            KimiParameterSchemaError::ContradictoryParentUnion
        );

        let mut nested_unsatisfiable = json!({
            "type": "object",
            "properties": {"a": {"type": "object", "anyOf": [{"anyOf": [false]}]}}
        });
        assert_eq!(
            sanitize_for_kimi(&mut nested_unsatisfiable).unwrap_err(),
            KimiParameterSchemaError::ContradictoryParentUnion
        );
    }

    #[test]
    fn kimi_sanitize_leaves_pure_object_untouched() {
        let original = json!({
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "required": ["x"]
        });
        let mut schema = original.clone();
        sanitize_for_kimi(&mut schema).expect("satisfiable schema must sanitize");
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_add_type_to_empty_root() {
        let mut schema = json!({});
        sanitize_for_kimi_parameters(&mut schema).unwrap();
        assert_eq!(schema, json!({"type": "object", "properties": {}}));
    }

    #[test]
    fn kimi_parameters_add_type_to_properties_root_without_corrupting_properties_map() {
        let mut schema = json!({
            "properties": {
                "path": {"type": "string"}
            },
            "required": ["path"]
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert!(schema["properties"].get("type").is_none());
    }

    #[test]
    fn kimi_parameters_rejects_nested_property_union_that_would_widen_additional_properties() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "payload": {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "additionalProperties": false,
                    "anyOf": [{
                        "type": "object",
                        "properties": {"b": {"type": "string"}}
                    }]
                }
            }
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::InvalidKeywordValue
        );
        assert_eq!(schema, original);
    }

    // Strict and default Moonshot handling rejects every root union. Only the
    // chat layer's explicit strict:false escape may choose another pipeline.

    #[test]
    fn kimi_parameters_rejects_all_object_root_anyof_without_flattening() {
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false
                },
                {
                    "type": "object",
                    "properties": {"url": {"type": "string"}},
                    "required": ["url"],
                    "additionalProperties": false
                }
            ]
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::RootMustBeObject
        );
        assert_eq!(schema, original);
        assert_eq!(
            validate_mfjs_parameters(&schema).unwrap_err(),
            KimiParameterSchemaError::RootMustBeObject
        );
    }

    #[test]
    fn kimi_parameters_collapses_equivalent_single_allof_root() {
        let mut schema = json!({
            "allOf": [
                {"type": "object", "properties": {"name": {"type": "string"}}}
            ]
        });
        sanitize_for_kimi_parameters(&mut schema).unwrap();
        assert_eq!(schema["type"], "object");
        assert!(schema.get("allOf").is_none());
        assert_eq!(schema["properties"]["name"]["type"], "string");
    }

    #[test]
    fn kimi_parameters_rejects_root_oneof_without_flattening() {
        let mut schema = json!({
            "oneOf": [
                {"type": "object", "properties": {"id": {"type": "integer"}}},
                {"type": "object", "properties": {"name": {"type": "string"}}}
            ]
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::ConflictingNestedUnion
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_rejects_root_anyof_with_non_object_branch() {
        let mut schema = json!({
            "anyOf": [
                {"type": "object", "properties": {"path": {"type": "string"}}},
                {"type": "null"}
            ]
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::RootMustBeObject
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_rejects_root_anyof_with_constraint_siblings() {
        // With the root union no longer rejected before normalization, the
        // surviving multi-branch union fails in the compatibility pass on its
        // disallowed `properties` sibling: MFJS requires `type` inside each
        // branch, so a root-adjacent sibling constraint has no supported
        // representation.
        let mut schema = json!({
            "anyOf": [
                {"type": "object", "properties": {"path": {"type": "string"}}},
                {"type": "object", "properties": {"url": {"type": "string"}}}
            ],
            "properties": {"legacy": {"type": "string"}}
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::InvalidKeywordValue
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_collapses_singleton_root_anyof_onto_its_branch() {
        // Review 4689524141: an exact singleton root union is the equivalent
        // plain object and must survive instead of being dropped as root
        // composition.
        let mut schema = json!({
            "anyOf": [
                {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"],
                    "additionalProperties": false
                }
            ]
        });

        sanitize_for_kimi_parameters(&mut schema).expect("singleton collapse");

        assert!(schema.get("anyOf").is_none());
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert_eq!(schema["required"], json!(["path"]));
    }

    #[test]
    fn kimi_parameters_rejects_actual_apply_patch_root_instead_of_flattening() {
        let mut schema = ApplyPatchTool.input_schema();
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::ConflictingNestedUnion
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_preserves_nested_anyof_branches() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "selector": {
                    "type": "object",
                    "anyOf": [
                        {"properties": {"path": {"type": "string"}}},
                        {"properties": {"id": {"type": "integer"}}}
                    ]
                }
            }
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        assert_eq!(schema["type"], "object");
        let selector = &schema["properties"]["selector"];
        assert!(selector.get("type").is_none());
        let branches = selector["anyOf"].as_array().unwrap();
        assert_eq!(branches.len(), 2);
        assert!(branches.iter().all(|branch| branch["type"] == "object"));
    }

    #[test]
    fn kimi_parameters_rejects_nested_oneof_instead_of_renaming_it() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "selector": {
                    "type": "object",
                    "oneOf": [
                        {"properties": {"path": {"type": "string"}}},
                        {"properties": {"id": {"type": "integer"}}}
                    ]
                }
            }
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::ConflictingNestedUnion
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_restores_registry_collapsed_nullable_anyof() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "query": {
                    "anyOf": [
                        {"type": "string"},
                        {"type": "null"}
                    ]
                }
            }
        });

        // Exercise the exact two-stage production path: ToolRegistry applies
        // the provider-neutral pass before the Moonshot request adapter sees
        // the schema.
        sanitize(&mut schema);
        assert_eq!(schema["properties"]["query"]["nullable"], true);
        assert!(schema["properties"]["query"].get("anyOf").is_none());

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        let query = &schema["properties"]["query"];
        assert!(query.get("nullable").is_none(), "{query}");
        assert_eq!(
            query["anyOf"],
            json!([{"type": "string"}, {"type": "null"}])
        );
        validate_mfjs_parameters(&schema).unwrap();
    }

    #[test]
    fn kimi_parameters_recursively_translates_safe_const_to_enum() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "envelope": {
                    "type": "object",
                    "properties": {
                        "items": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "kind": {"type": "string", "const": "var_handle"}
                                },
                                "required": ["kind"]
                            }
                        }
                    }
                }
            }
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        let kind = schema
            .pointer("/properties/envelope/properties/items/items/properties/kind")
            .expect("nested kind schema");
        assert!(kind.get("const").is_none(), "{kind}");
        assert_eq!(kind["enum"], json!(["var_handle"]));
    }

    #[test]
    fn kimi_parameters_intersects_scalar_const_with_multi_value_enum() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "const": "b", "enum": ["a", "b", "c"]},
                "level": {"type": "number", "const": 2, "enum": [1, 2, 3]}
            }
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        assert_eq!(schema["properties"]["kind"]["enum"], json!(["b"]));
        assert_eq!(schema["properties"]["level"]["enum"], json!([2]));
        assert!(schema["properties"]["kind"].get("const").is_none());

        let mut disjoint = json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "const": "d", "enum": ["a", "b"]}
            }
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut disjoint).unwrap_err(),
            KimiParameterSchemaError::ConflictingLiteralConstraint
        );
    }

    #[test]
    fn kimi_parameters_rejects_unsafe_const_without_mutating_or_leaking() {
        // Non-scalar consts have no scalar-enum translation, so they keep
        // failing closed exactly as before.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "private-shape-8172": {"type": "object", "const": {"nested": true}}
            }
        });
        let original = schema.clone();

        let error = sanitize_for_kimi_parameters(&mut schema).unwrap_err();

        assert_eq!(error, KimiParameterSchemaError::UnsupportedConstLiteral);
        assert!(!error.to_string().contains("private-shape-8172"));
        assert_eq!(schema, original, "a rejected schema must remain reusable");
    }

    #[test]
    fn kimi_parameters_preserves_integral_float_enum_members_on_the_wire() {
        // Round-4 review: `number` ∩ `integer` narrows with the module's own
        // MFJS integer ruling, so the f64-spelled `3.0` stays an admitted
        // value. Raw serde integrality used to drop it during the singleton
        // collapse and silently shrink the wire contract to `[4]`.
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer", "anyOf": [{"type": "number", "enum": [3.0, 4]}]}
            }
        });

        sanitize_for_kimi_parameters(&mut parameters)
            .expect("an integral float enum member is a representable contract");

        assert_eq!(parameters["properties"]["count"]["enum"], json!([3.0, 4]));
        assert!(parameters["properties"]["count"].get("anyOf").is_none());
    }

    #[test]
    fn kimi_parameters_lands_an_integral_float_const_on_the_integer_enum() {
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "count": {"type": "integer", "anyOf": [{"type": "number", "const": 3.0}]}
            }
        });

        sanitize_for_kimi_parameters(&mut parameters)
            .expect("an integral float const lands on the integer enum verbatim");

        assert_eq!(parameters["properties"]["count"]["enum"], json!([3.0]));
        assert!(parameters["properties"]["count"].get("anyOf").is_none());
    }

    #[test]
    fn kimi_parameters_drops_enum_members_outside_the_integer_window_instead_of_failing() {
        // A u64-spelled value one past 2^53-1 fails `mfjs_integer_value`, so
        // narrowing removes it exactly as the MFJS enum check would rule:
        // the surviving member ships instead of the whole tool failing
        // validation on a member the integer contract never admitted.
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "count": {
                    "type": "integer",
                    "anyOf": [{"type": "number", "enum": [9_007_199_254_740_993u64, 4]}]
                }
            }
        });

        sanitize_for_kimi_parameters(&mut parameters)
            .expect("the in-window member keeps the tool shippable");

        assert_eq!(parameters["properties"]["count"]["enum"], json!([4]));
    }

    #[test]
    fn kimi_parameters_ships_a_typed_parent_union_with_a_ref_branch() {
        // Round-4 review: `{type:"object"}` beside a `$ref` is a sibling
        // pair the MFJS whitelist rejects, so the tool must ship instead of
        // failing with a misleading `InvalidReference`. The nested-reference
        // inline (round-14 review) resolves the branch, and the typed-parent
        // projection then collapses the singleton union onto the exact
        // intersection: the parent type already admits everything the
        // referenced object schema admits.
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "payload": {"type": "object", "anyOf": [{"$ref": "#/$defs/A"}]}
            },
            "$defs": {
                "A": {"type": "object", "properties": {"x": {"type": "string"}}}
            }
        });

        sanitize_for_kimi_parameters(&mut parameters)
            .expect("an object-typed $ref union branch is exactly representable");

        let payload = &parameters["properties"]["payload"];
        assert_eq!(
            payload,
            &json!({"type": "object", "properties": {"x": {"type": "string"}}}),
            "the singleton union collapses onto the inlined reference target exactly",
        );
    }

    #[test]
    fn kimi_parameters_ships_exact_bool_branch_projections_transactionally() {
        // Round-4 review: bool-schema branches used to fail MFJS validation
        // wholesale, dropping the whole tool. The exact projections ship:
        // anyOf X,false ≡ X, and an all-false union is unsatisfiable with
        // the precise contradiction diagnosis — transactionally, leaving a
        // rejected schema byte-for-byte unchanged.
        let mut parameters = json!({
            "type": "object",
            "properties": {
                "doc": {
                    "type": "object",
                    "anyOf": [
                        {"type": "object", "properties": {"x": {"type": "string"}}},
                        false
                    ]
                }
            }
        });

        sanitize_for_kimi_parameters(&mut parameters)
            .expect("the false branch is removed instead of failing validation");

        // The typed-parent fold (round-14 review) drops the dead bool
        // branch and collapses the singleton union onto the exact schema.
        let doc = &parameters["properties"]["doc"];
        assert_eq!(
            doc,
            &json!({"type": "object", "properties": {"x": {"type": "string"}}}),
        );

        let mut unsatisfiable = json!({
            "type": "object",
            "properties": {"doc": {"type": "object", "anyOf": [false]}}
        });
        let original = unsatisfiable.clone();
        assert_eq!(
            sanitize_for_kimi_parameters(&mut unsatisfiable).unwrap_err(),
            KimiParameterSchemaError::ContradictoryParentUnion
        );
        assert_eq!(unsatisfiable, original, "rejection must be transactional");
    }

    #[test]
    fn kimi_parameters_fails_closed_on_bool_and_null_const() {
        // MFJS supports enum literals of string/number only, and a bool/null
        // const has no supported equivalent. Translating it to `enum: [v]`
        // would hand the node to validation for an unsupported literal and
        // must never ship the bare declared type — silently widening the pin
        // (`const: true` becoming "any boolean" the engine never
        // re-validates against, review 4539829125). Fail closed instead:
        // the tool drops with UnsupportedConstLiteral, exactly like a
        // non-scalar const.
        let mut typed = json!({
            "type": "object",
            "properties": {
                "toggle": {"type": "boolean", "const": true},
                "absent": {"type": "null", "const": null}
            }
        });
        let error = sanitize_for_kimi_parameters(&mut typed).unwrap_err();
        assert!(
            matches!(error, KimiParameterSchemaError::UnsupportedConstLiteral),
            "a typed bool/null const must fail closed instead of widening: {error:?}"
        );

        let mut untyped = json!({
            "type": "object",
            "properties": {"flag": {"const": false}}
        });
        let error = sanitize_for_kimi_parameters(&mut untyped).unwrap_err();
        assert!(
            matches!(error, KimiParameterSchemaError::UnsupportedConstLiteral),
            "an untyped bool const must fail closed too: {error:?}"
        );

        // Scalar string/number consts keep their documented enum landing.
        let mut scalars = json!({
            "type": "object",
            "properties": {
                "kind": {"type": "string", "const": "var_handle"},
                "level": {"type": "integer", "const": 2}
            }
        });
        sanitize_for_kimi_parameters(&mut scalars).unwrap();
        assert_eq!(scalars["properties"]["kind"]["enum"], json!(["var_handle"]));
        assert_eq!(scalars["properties"]["level"]["enum"], json!([2]));
    }

    #[test]
    fn kimi_parameters_validator_fails_closed_without_echoing_schema_values() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "private-field-4921": {
                    "type": "string",
                    "pattern": "private-pattern-value-7395"
                }
            }
        });
        let original = schema.clone();

        let error = sanitize_for_kimi_parameters(&mut schema).unwrap_err();
        let diagnostic = error.to_string();

        assert_eq!(error, KimiParameterSchemaError::UnsupportedKeyword);
        assert!(!diagnostic.contains("private-field-4921"));
        assert!(!diagnostic.contains("private-pattern-value-7395"));
        assert_eq!(schema, original, "failed validation must be transactional");
    }

    #[test]
    fn kimi_parameters_rejects_untyped_schema_and_nullable_transactionally() {
        for (mut schema, expected, sentinels) in [
            (
                json!({
                    "type": "object",
                    "properties": {
                        "private-missing-type-1207": {
                            "description": "private-description-1208"
                        }
                    }
                }),
                KimiParameterSchemaError::MissingType,
                ["private-missing-type-1207", "private-description-1208"],
            ),
            (
                json!({
                    "type": "object",
                    "properties": {
                        "private-nullable-1209": {
                            "nullable": true,
                            "description": "private-nullable-description-1210"
                        }
                    }
                }),
                KimiParameterSchemaError::InvalidNullable,
                ["private-nullable-1209", "private-nullable-description-1210"],
            ),
        ] {
            let original = schema.clone();
            let error = sanitize_for_kimi_parameters(&mut schema).unwrap_err();
            assert_eq!(error, expected);
            for sentinel in sentinels {
                assert!(!error.to_string().contains(sentinel));
            }
            assert_eq!(schema, original, "rejection must be transactional");
        }
    }

    #[test]
    fn kimi_parameters_infers_safe_types_for_untyped_const() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "kind": {"const": "var_handle"},
                "count": {"const": 7},
                "ratio": {"const": 1.25}
            }
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        assert_eq!(schema["properties"]["kind"]["type"], "string");
        assert_eq!(schema["properties"]["kind"]["enum"], json!(["var_handle"]));
        assert_eq!(schema["properties"]["count"]["type"], "integer");
        assert_eq!(schema["properties"]["count"]["enum"], json!([7]));
        assert_eq!(schema["properties"]["ratio"]["type"], "number");
        assert_eq!(schema["properties"]["ratio"]["enum"], json!([1.25]));
    }

    #[test]
    fn kimi_parameters_allows_only_the_documented_empty_schema_exception() {
        let mut schema = json!({
            "type": "object",
            "additionalProperties": {}
        });
        sanitize_for_kimi_parameters(&mut schema).unwrap();
        assert_eq!(schema["additionalProperties"], json!({}));

        let mut invalid = json!({
            "type": "object",
            "properties": {"value": {}}
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut invalid).unwrap_err(),
            KimiParameterSchemaError::MissingType
        );
    }

    #[test]
    fn kimi_parameters_repairs_empty_items_as_unconstrained() {
        // The Pinvou browser `evaluate_script` catalog shipped
        // `args: {"type": "array", "items": {}}`. JSON Schema reads the empty
        // items schema as unconstrained, but MFJS fails it with MissingType
        // and the request builder silently dropped the whole tool — the model
        // kept seeing a tool_search reference it could never call. The
        // MFJS-legal equivalent shape drops the keyword instead.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "function": {"type": "string"},
                "args": {"type": "array", "items": {}}
            },
            "required": ["function"],
            "additionalProperties": true
        });
        sanitize_for_kimi_parameters(&mut schema)
            .expect("empty items must repair to the keyword being absent");
        assert_eq!(schema["properties"]["args"], json!({"type": "array"}));

        // Nested occurrences repair too; other untyped schema nodes still
        // fail closed because no semantics-preserving MFJS shape exists.
        let mut nested = json!({
            "type": "object",
            "properties": {
                "outer": {
                    "type": "object",
                    "properties": {
                        "inner": {"type": "array", "items": {}}
                    },
                    "required": ["inner"]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut nested).expect("nested empty items repair");
        assert_eq!(
            nested["properties"]["outer"]["properties"]["inner"],
            json!({"type": "array"})
        );

        let mut described_only = json!({
            "type": "object",
            "properties": {
                "args": {"type": "array", "items": {"description": "anything"}}
            }
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut described_only).unwrap_err(),
            KimiParameterSchemaError::MissingType
        );
    }

    #[test]
    fn kimi_parameters_repairs_nested_and_sibling_empty_items() {
        // items-in-items: the inner keyword repairs to nothing, which empties
        // the outer node; `{"items": X}` is vacuously true for non-arrays and
        // `{"items": {}}` accepts everything, so dropping the outer keyword
        // preserves the accepted set. The emptiness check must run after the
        // recursion or the parent is stranded as `{}` and fails MissingType.
        let mut grid = json!({
            "type": "object",
            "properties": {
                "grid": {"type": "array", "items": {"items": {}}}
            }
        });
        sanitize_for_kimi_parameters(&mut grid).expect("items-in-items repair");
        assert_eq!(grid["properties"]["grid"], json!({"type": "array"}));

        // A root `items` keyword beside `$defs`: the repair must visit every
        // schema-value sibling of the root node, not just the removed key's
        // own subtree, or `$defs` stays unrepaired and fails the whole tool.
        let mut with_defs = json!({
            "type": "object",
            "items": {},
            "$defs": {"rows": {"type": "array", "items": {}}},
            "properties": {"rows": {"$ref": "#/$defs/rows"}}
        });
        sanitize_for_kimi_parameters(&mut with_defs).expect("root items beside $defs repair");
        assert!(with_defs.get("items").is_none());
        assert_eq!(with_defs["$defs"]["rows"], json!({"type": "array"}));

        // Every schema-value position the validator recurses into must be
        // visited: an empty `items` inside an object-form
        // `additionalProperties` or an `anyOf` branch repairs too, and a
        // walker that skips either position would strand the node and fail
        // the whole tool with MissingType.
        let mut nested_positions = json!({
            "type": "object",
            "properties": {
                "map": {
                    "type": "object",
                    "additionalProperties": {"type": "array", "items": {}}
                },
                "choice": {
                    "anyOf": [
                        {"type": "string"},
                        {"type": "array", "items": {}}
                    ]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut nested_positions)
            .expect("additionalProperties and anyOf empty items repair");
        assert_eq!(
            nested_positions["properties"]["map"]["additionalProperties"],
            json!({"type": "array"})
        );
        assert_eq!(
            nested_positions["properties"]["choice"]["anyOf"][1],
            json!({"type": "array"})
        );

        // The root's own object-form `additionalProperties` is a schema-value
        // position too: an empty `items` there repairs to the keyword being
        // absent and the tool ships.
        let mut root_additional = json!({
            "type": "object",
            "properties": {"name": {"type": "string"}},
            "additionalProperties": {"type": "array", "items": {}}
        });
        sanitize_for_kimi_parameters(&mut root_additional)
            .expect("root additionalProperties empty items repair");
        assert_eq!(
            root_additional["additionalProperties"],
            json!({"type": "array"})
        );

        // An empty `items` beside a `$ref` drops the same way, leaving the
        // clean `$ref` node — MFJS admits no sibling beyond
        // title/description next to a reference, so without the repair the
        // whole tool would fail closed with InvalidReference.
        let mut ref_with_items = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/a", "items": {}}},
            "$defs": {"a": {"type": "string"}}
        });
        sanitize_for_kimi_parameters(&mut ref_with_items)
            .expect("$ref with an empty items sibling repairs");
        assert_eq!(
            ref_with_items["properties"]["a"],
            json!({"$ref": "#/$defs/a"})
        );
    }

    #[test]
    fn kimi_parameters_empty_items_does_not_make_min_items_advisory() {
        for mut schema in [
            json!({
                "type": "object",
                "properties": {"a": {"type": "array", "items": {}, "minItems": 1}}
            }),
            json!({
                "type": "object",
                "properties": {
                    "a": {"anyOf": [
                        {"type": "array", "items": {}, "minItems": 1},
                        {"type": "string"}
                    ]}
                }
            }),
            json!({
                "type": "object",
                "$defs": {"a": {"type": "array", "items": {}, "minItems": 1}},
                "properties": {"x": {"$ref": "#/$defs/a"}}
            }),
        ] {
            let original = schema.clone();
            assert_eq!(
                sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
                KimiParameterSchemaError::UnsupportedKeyword
            );
            assert_eq!(schema, original);
        }
    }

    fn probe_observed_keyword_schema() -> Value {
        // Keywords the 2026-11-04 live probe of https://api.kimi.com/coding/v1
        // merely observed the server accepting (200), plus nested allOf. The
        // MFJS specification does not list any of them, and the closing
        // clause ("未被提及……我们不保证它们能在最终的结构化输出中产生稳定、
        // 符合预期的结果") leaves them unsupported — so the probe is an
        // observation only and never a shipping basis: the wire stays on the
        // document's supported set and these shapes keep dropping the tool.
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "pattern": "^[a-z][a-z0-9-]*$",
                    "format": "uri"
                },
                "price": {
                    "type": "number",
                    "exclusiveMinimum": 0
                },
                "rank": {"type": "integer", "exclusiveMaximum": 10},
                "row": {
                    "type": "array",
                    "prefixItems": [{"type": "string"}, {"type": "integer"}]
                },
                "target": {
                    "type": "object",
                    "allOf": [
                        {
                            "type": "object",
                            "properties": {"path": {"type": "string"}},
                            "required": ["path"]
                        },
                        {
                            "type": "object",
                            "properties": {"mode": {"type": "string"}}
                        }
                    ]
                }
            },
            "required": ["label"]
        })
    }

    #[test]
    fn probe_observed_keywords_fail_closed_on_every_route() {
        // Probe facts are observations only. No route may admit keywords the
        // MFJS specification does not list: the whole tool degrades with a
        // projection warning instead of shipping an unguaranteed shape. One
        // pipeline serves every Moonshot route, so one run of the composed
        // probe schema covers all of them.
        let mut schema = probe_observed_keyword_schema();
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("probe-observed keywords stay outside every route's document whitelist");
        assert!(
            matches!(
                error,
                KimiParameterSchemaError::UnsupportedKeyword
                    | KimiParameterSchemaError::UnsupportedNestedAllOf
            ),
            "the first out-of-document shape fails closed: {error:?}"
        );

        // Individual document-absent keywords, each pinned so a whitelist
        // change cannot slip one back in silently.
        for (keyword, node) in [
            ("pattern", json!({"type": "string", "pattern": "^a$"})),
            ("format", json!({"type": "string", "format": "uri"})),
            (
                "$schema",
                json!({"type": "string", "$schema": "https://json-schema.org/draft/2020-12/schema"}),
            ),
            (
                "prefixItems",
                json!({"type": "array", "prefixItems": [{"type": "string"}]}),
            ),
            (
                "exclusiveMinimum",
                json!({"type": "number", "exclusiveMinimum": 0}),
            ),
            (
                "exclusiveMaximum",
                json!({"type": "integer", "exclusiveMaximum": 10}),
            ),
        ] {
            let mut schema = json!({
                "type": "object",
                "properties": {"leaf": node},
                "required": ["leaf"]
            });
            let error = sanitize_for_kimi_parameters(&mut schema)
                .err()
                .unwrap_or_else(|| panic!("{keyword} must fail closed, not sanitize"));
            assert!(
                matches!(error, KimiParameterSchemaError::UnsupportedKeyword),
                "{keyword} must drop the tool with UnsupportedKeyword: {error:?}"
            );
        }

        let mut all_of_only = json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "object",
                    "allOf": [
                        {
                            "type": "object",
                            "properties": {"path": {"type": "string"}},
                            "required": ["path"]
                        },
                        {
                            "type": "object",
                            "properties": {"mode": {"type": "string"}}
                        }
                    ]
                }
            }
        });
        // Two branches: a single-branch allOf is collapsed by the shared
        // semantics-preserving pass before normalization ever sees it.
        let error = sanitize_for_kimi_parameters(&mut all_of_only)
            .expect_err("nested allOf keeps failing closed");
        assert!(
            matches!(error, KimiParameterSchemaError::UnsupportedNestedAllOf),
            "nested allOf keeps the fail-closed drop: {error:?}"
        );
    }

    #[test]
    fn advisory_annotations_are_stripped_without_touching_default_data() {
        let mut schema = json!({
            "title": "Outer annotation",
            "$comment": "why this tool exists",
            "$id": "https://example.com/outer",
            "type": "object",
            "properties": {
                "label": {
                    "title": "Label",
                    "type": "string",
                    "default": {
                        "title": "instance data",
                        "minLength": 7,
                        "dependentRequired": {"x": ["y"]}
                    }
                }
            },
            "required": ["label"]
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        assert!(schema.get("title").is_none());
        assert!(schema.get("$comment").is_none());
        assert!(schema.get("$id").is_none());
        assert!(schema["properties"]["label"].get("title").is_none());
        assert_eq!(
            schema["properties"]["label"]["default"],
            json!({
                "title": "instance data",
                "minLength": 7,
                "dependentRequired": {"x": ["y"]}
            })
        );
        validate_mfjs_parameters(&schema).unwrap();

        let mut reference = schema.clone();
        sanitize_for_kimi_parameters(&mut reference).unwrap();
        assert_eq!(schema, reference);
    }

    #[test]
    fn unsupported_enum_values_fail_closed_and_the_tool_is_dropped() {
        // The MFJS specification supports enum values only as float/int/str
        // scalars of one single type ("枚举值我们只支持基础类型中的 float,
        // int 和 str……不支持混合类型 (List 中的每个枚举值的类型必须相同)").
        // The enum is never stripped: the keyword is a real constraint the
        // engine never re-enforces (the supported plugin path forwards input
        // without revalidating the original schema), so removing it would
        // silently widen the advertised contract — a singleton object enum
        // shipping as "any object with a string mode", a fixed array shape
        // shipping as "any string array" (review 5914018939). The keyword
        // stays and the validator rejects the whole tool — the same
        // fail-closed shape as the boolean/null pins (review 5910671961).
        for (name, property) in [
            (
                "mixed_scalar_kinds",
                json!({"type": "string", "enum": ["fast", 1]}),
            ),
            (
                "object_values",
                json!({"type": "object", "enum": [{"nested": true}]}),
            ),
            ("array_values", json!({"type": "array", "enum": [["a"]]})),
        ] {
            let mut schema = json!({
                "type": "object",
                "properties": { name: property }
            });
            let error = sanitize_for_kimi_parameters(&mut schema)
                .expect_err("an unsupported enum must fail closed, not lose the keyword and widen");
            assert!(
                matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
                "{name}: the kept enum drops via the validator: {error:?}"
            );
        }

        // The review's concrete construction: a required typed object
        // property pinned to a single value keeps its pin and fails closed —
        // the widened schema never reaches the wire.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "object",
                    "properties": {"kind": {"type": "string"}},
                    "required": ["kind"],
                    "additionalProperties": false,
                    "enum": [{"kind": "compact"}]
                }
            },
            "required": ["mode"]
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("the fixed object pin must fail closed, not advertise any mode object");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "{error:?}"
        );

        // A node whose only keyword is an unsupported `enum` has no type to
        // fall back to: it fails closed with MissingType — the sanitizer
        // never invents a type the schema author did not declare.
        let mut untyped = json!({
            "type": "object",
            "properties": {"leaf": {"enum": ["a", 1]}}
        });
        let error = sanitize_for_kimi_parameters(&mut untyped)
            .expect_err("an enum-only node has no type to survive on");
        assert!(
            matches!(error, KimiParameterSchemaError::MissingType),
            "{error:?}"
        );

        // Homogeneous scalar enums stay shippable: str-only, int-only, and
        // float-only are exactly the document's supported shapes.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "role": {"type": "string", "enum": ["fast", "full"]},
                "level": {"type": "integer", "enum": [1, 2]},
                "ratio": {"type": "number", "enum": [0.5, 1.5]}
            }
        });
        sanitize_for_kimi_parameters(&mut schema).unwrap();
        assert_eq!(
            schema["properties"]["role"]["enum"],
            json!(["fast", "full"])
        );
        assert_eq!(schema["properties"]["level"]["enum"], json!([1, 2]));
        assert_eq!(schema["properties"]["ratio"]["enum"], json!([0.5, 1.5]));
    }

    #[test]
    fn boolean_enum_pins_fail_closed_instead_of_widening() {
        // A boolean (or null) enum literal is a fixed-argument pin: MFJS
        // cannot represent it, but stripping the keyword used to leave the
        // bare declared type behind — `{"type": "boolean", "enum": [true]}`
        // shipping as "any boolean" — and the supported plugin path
        // forwards input to its handler without revalidating the original
        // enum, so a `false` argument would reach the handler that was
        // authored to see only `true`. Consistently with the bool/null
        // `const` handling, the unrepresentable pin stays on the schema
        // and the validator rejects the whole tool (review 5910671961).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "flag": {"type": "boolean", "enum": [true]}
            }
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("a boolean enum pin must fail closed, not widen");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "the kept pin drops via the validator: {error:?}"
        );

        // A mixed scalar/boolean enum keeps its unrepresentable literal too
        // and fails closed the same way, instead of losing the keyword and
        // shipping the bare declared type.
        let mut mixed = json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string", "enum": ["fast", true]}
            }
        });
        let error = sanitize_for_kimi_parameters(&mut mixed)
            .expect_err("a mixed enum with a boolean literal must fail closed");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "{error:?}"
        );
    }

    #[test]
    fn kimi_parameters_empty_enum_fails_closed_in_the_validator() {
        // An empty enum accepts nothing, so stripping it would silently
        // widen an unsatisfiable constraint into "anything goes". The
        // sanitizer keeps the keyword and the validator's non-empty rule
        // fails the whole tool — the documented malformed-schema policy.
        let mut schema = json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "enum": []}},
            "required": ["choice"]
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("an empty enum is malformed and must fail closed");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "empty enum drops via the validator: {error:?}"
        );

        // A non-array `enum` takes the same road: kept by normalization,
        // then failed closed by the validator.
        let mut malformed = json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "enum": "fast"}}
        });
        let error = sanitize_for_kimi_parameters(&mut malformed)
            .expect_err("a non-array enum is malformed and must fail closed");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "non-array enum drops via the validator: {error:?}"
        );
    }

    #[test]
    fn kimi_parameters_fail_closed_shapes_stay_dropped() {
        // The body's fail-closed enumeration, each pinned so a validator
        // change cannot silence the drop silently: empty `anyOf` branches
        // (including one the nested repair itself empties), empty `$defs`
        // entries, boolean and tuple `items`.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "choice": {"anyOf": [{"type": "string"}, {}]}
            }
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("an empty anyOf branch fails closed");
        assert!(
            matches!(error, KimiParameterSchemaError::MissingType),
            "empty branch drops with MissingType: {error:?}"
        );

        let mut schema = json!({
            "type": "object",
            "properties": {
                "choice": {"anyOf": [{"type": "string"}, {"items": {"items": {}}}]}
            }
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("a branch the nested repair empties to {} fails closed");
        assert!(
            matches!(error, KimiParameterSchemaError::MissingType),
            "nested-emptied branch drops with MissingType: {error:?}"
        );

        let mut schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "$defs": {"x": {}}
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("an empty $defs entry fails closed");
        assert!(
            matches!(error, KimiParameterSchemaError::MissingType),
            "empty $defs entry drops with MissingType: {error:?}"
        );

        let mut schema = json!({
            "type": "object",
            "properties": {"a": {"type": "array", "items": true}},
            "required": ["a"]
        });
        let error =
            sanitize_for_kimi_parameters(&mut schema).expect_err("boolean items fail closed");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidSchemaNode),
            "boolean items drops with InvalidSchemaNode: {error:?}"
        );

        let mut schema = json!({
            "type": "object",
            "properties": {"a": {"type": "array", "items": [{"type": "string"}]}},
            "required": ["a"]
        });
        let error =
            sanitize_for_kimi_parameters(&mut schema).expect_err("tuple-form items fail closed");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidSchemaNode),
            "tuple items drops with InvalidSchemaNode: {error:?}"
        );
    }

    #[test]
    fn kimi_parameters_keeps_stricter_local_validation_rules() {
        // These are intentional local fail-closed rules, not candidates for
        // relaxation to match a more permissive validator.
        let cases = [
            (
                json!({
                    "type": "object",
                    "properties": {"": {"type": "string"}}
                }),
                KimiParameterSchemaError::InvalidKeywordValue,
            ),
            (
                json!({
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x", "x"]
                }),
                KimiParameterSchemaError::InvalidKeywordValue,
            ),
            // The bare `type`-array + `enum` shape is no longer in this
            // table: the array-form expansion (round-14 review) ships it as
            // the exact `anyOf:[{type:string,enum:[a]}]` — the null member
            // the enum excludes drops exactly — pinned by
            // `type_array_property_expands_to_the_exact_any_of`.
            (
                json!({
                    "type": "object",
                    "properties": {"x": {"type": "string", "const": null}}
                }),
                KimiParameterSchemaError::UnsupportedConstLiteral,
            ),
            // The untyped `{"enum": [...]}` shape is no longer in this table:
            // the round-10 review stamps the members' homogeneous MFJS type
            // (the exact typed form the validator accepts; mixed members
            // still fail `MissingType`), pinned by
            // `typeless_standalone_enum_gains_its_members_type`.
            // The `Optional[T] = default` union shape is no longer in this
            // table: the round-7 instance-data distribution ships it onto the
            // admitting branch (the exact form base shipped by flattening),
            // pinned by
            // `kimi_lane_ships_optional_property_default_into_the_admitting_branch`.
            // A resolvable `$ref` + `default` property is no longer in this
            // table either: the nested-reference inline ships it exactly,
            // pinned by
            // `property_ref_with_default_sibling_inlines_exactly`. The
            // unresolvable spelling keeps its fail-closed rejection.
            (
                json!({
                    "type": "object",
                    "properties": {"x": {"$ref": "#/$defs/Missing", "default": "a"}}
                }),
                KimiParameterSchemaError::InvalidReference,
            ),
        ];

        for (mut schema, expected) in cases {
            let original = schema.clone();
            assert_eq!(
                sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
                expected
            );
            assert_eq!(schema, original);
        }
    }

    #[test]
    fn kimi_parameters_rejects_required_direct_and_mutual_recursion() {
        let fixtures = [
            json!({
                "type": "object",
                "properties": {
                    "private-root-node-2201": {"$ref": "#/$defs/private-node-2202"}
                },
                "required": ["private-root-node-2201"],
                "$defs": {
                    "private-node-2202": {
                        "type": "object",
                        "properties": {
                            "private-next-2203": {"$ref": "#/$defs/private-node-2202"}
                        },
                        "required": ["private-next-2203"]
                    }
                }
            }),
            json!({
                "type": "object",
                "properties": {
                    "private-root-a-2204": {"$ref": "#/$defs/private-a-2205"}
                },
                "required": ["private-root-a-2204"],
                "$defs": {
                    "private-a-2205": {
                        "type": "object",
                        "properties": {
                            "private-to-b-2206": {"$ref": "#/$defs/private-b-2207"}
                        },
                        "required": ["private-to-b-2206"]
                    },
                    "private-b-2207": {
                        "type": "object",
                        "properties": {
                            "private-to-a-2208": {"$ref": "#/$defs/private-a-2205"}
                        },
                        "required": ["private-to-a-2208"]
                    }
                }
            }),
        ];

        for mut schema in fixtures {
            let original = schema.clone();
            let error = sanitize_for_kimi_parameters(&mut schema).unwrap_err();
            assert_eq!(error, KimiParameterSchemaError::NonTerminatingReference);
            for sentinel in ["private-root", "private-node", "private-to"] {
                assert!(!error.to_string().contains(sentinel));
            }
            assert_eq!(schema, original, "recursive rejection must be atomic");
        }
    }

    #[test]
    fn kimi_parameters_rejects_optional_non_terminating_ref_and_preserves_nullable_exit() {
        let mut optional = json!({
            "type": "object",
            "properties": {
                "node": {"$ref": "#/$defs/Node"}
            },
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "next": {"$ref": "#/$defs/Node"}
                    },
                    "required": ["next"]
                }
            }
        });
        let original = optional.clone();
        assert_eq!(
            sanitize_for_kimi_parameters(&mut optional).unwrap_err(),
            KimiParameterSchemaError::NonTerminatingReference
        );
        assert_eq!(optional, original);

        let mut unused_cycle = json!({
            "type": "object",
            "properties": {},
            "$defs": {
                "A": {"$ref": "#/$defs/B"},
                "B": {"$ref": "#/$defs/A"}
            }
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut unused_cycle).unwrap_err(),
            KimiParameterSchemaError::NonTerminatingReference
        );

        let mut nullable = json!({
            "type": "object",
            "properties": {
                "node": {
                    "anyOf": [
                        {"$ref": "#/$defs/Node"},
                        {"type": "null"}
                    ]
                }
            },
            "required": ["node"],
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "next": {
                            "anyOf": [
                                {"$ref": "#/$defs/Node"},
                                {"type": "null"}
                            ]
                        }
                    },
                    "required": ["next"]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut nullable).unwrap();
    }

    #[test]
    fn kimi_parameters_enforces_anyof_and_aggregate_resource_limits() {
        // Each boundary mirrors the walle validator's own default (the
        // constant block cites `conf.go`, `DefaultValidatorConfig`, fetched
        // 2026-11-05). The aligned value itself must ship — the limit exists
        // to drop only what the server's own validator would also refuse, so
        // an engine-local tightening cannot silently re-emerge here.
        let branches_schema = |count: usize| {
            json!({
                "type": "object",
                "properties": {
                    "choice": {
                        "anyOf": (0..count)
                            .map(|_| json!({"type": "string"}))
                            .collect::<Vec<_>>()
                    }
                }
            })
        };
        let mut at_any_of_budget = branches_schema(500);
        sanitize_for_kimi_parameters(&mut at_any_of_budget)
            .expect("500 anyOf branches is the aligned budget and must ship");
        let mut too_many_branches = branches_schema(501);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut too_many_branches).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );

        let string_property = || json!({"type": "string"});
        let properties_schema = |root_count: usize, definition_count: usize| {
            let mut root_properties = Map::new();
            for index in 0..root_count {
                root_properties.insert(format!("root_{index}"), string_property());
            }
            let mut definition_properties = Map::new();
            for index in 0..definition_count {
                definition_properties.insert(format!("definition_{index}"), string_property());
            }
            json!({
                "type": "object",
                "properties": Value::Object(root_properties),
                "$defs": {
                    "Holder": {
                        "type": "object",
                        "properties": Value::Object(definition_properties)
                    }
                }
            })
        };
        let mut at_property_budget = properties_schema(3000, 0);
        sanitize_for_kimi_parameters(&mut at_property_budget)
            .expect("3000 total properties is the aligned budget and must ship");
        let mut too_many_properties = properties_schema(1501, 1500);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut too_many_properties).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );

        let enum_values = |start: usize, count: usize| {
            Value::Array((start..start + count).map(|value| json!(value)).collect())
        };
        let enum_schema = |count: usize| {
            json!({
                "type": "object",
                "properties": {
                    "choice": {"type": "integer", "enum": enum_values(0, count)}
                }
            })
        };
        let mut at_enum_budget = enum_schema(1000);
        sanitize_for_kimi_parameters(&mut at_enum_budget)
            .expect("1000 enum values is the aligned budget and must ship");
        let mut too_many_enum_values = enum_schema(1001);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut too_many_enum_values).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
    }

    #[test]
    fn kimi_parameters_enforces_depth_and_enum_text_limits() {
        let nest_properties = |depth: usize| {
            let mut nested = json!({"type": "string"});
            for index in (0..depth).rev() {
                let mut properties = Map::new();
                properties.insert(format!("level_{index}"), nested);
                nested = json!({
                    "type": "object",
                    "properties": Value::Object(properties)
                });
            }
            nested
        };
        let mut at_depth_budget = nest_properties(30);
        sanitize_for_kimi_parameters(&mut at_depth_budget)
            .expect("30 property levels is the aligned budget and must ship");
        let mut too_deep = nest_properties(31);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut too_deep).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );

        // The encoded-length budget arms on every enum node: 1000 values of
        // 74 encoded chars total just under the aligned 75000 budget and
        // must ship; the same count at 88 chars oversteps it and must not.
        let long_enum = |padding: usize| {
            Value::Array(
                (0..1000)
                    .map(|index| {
                        Value::String(format!("private-enum-{index:04}-{}", "x".repeat(padding)))
                    })
                    .collect(),
            )
        };
        let mut at_enum_text_budget = json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "enum": long_enum(56)}}
        });
        sanitize_for_kimi_parameters(&mut at_enum_text_budget)
            .expect("74000 encoded enum chars sit inside the aligned budget");
        let mut too_much_enum_text = json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "enum": long_enum(70)}}
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut too_much_enum_text).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
    }

    #[test]
    fn kimi_parameters_enum_text_budget_boundary_is_exact() {
        // The probes above straddle the encoded-length budget (74000 under,
        // 88000 over); this pins the exact boundary — 1000 values of exactly
        // 75 encoded chars total 75000 and ship, one char more each totals
        // 76000 and must not. A value edit that moves the budget silently
        // fails here.
        let long_enum = |padding: usize| {
            Value::Array(
                (0..1000)
                    .map(|index| {
                        Value::String(format!("private-enum-{index:04}-{}", "x".repeat(padding)))
                    })
                    .collect(),
            )
        };
        let mut at_limit = json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "enum": long_enum(57)}}
        });
        sanitize_for_kimi_parameters(&mut at_limit)
            .expect("exactly 75000 encoded enum chars sit at the budget and ship");
        let mut over = json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "enum": long_enum(58)}}
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut over).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
    }

    #[test]
    fn kimi_parameters_check_enum_text_on_small_enums_too() {
        // Round-4 review: the per-string length check used to arm only past
        // 250 entries, so a ≤250-value enum could carry one ~100KB string
        // violating MFJS_MAX_ENUM_STRING_LENGTH and still pass local
        // validation. The probe sizes the string between the two budgets —
        // one past 75000 encoded chars, well under the 120000 byte budget —
        // so only the enum-text check can reject it.
        let mut small_enum_over = json!({
            "type": "object",
            "properties": {
                "blob": {
                    "type": "string",
                    "enum": [Value::String("x".repeat(MFJS_MAX_ENUM_STRING_LENGTH + 1))]
                }
            }
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut small_enum_over).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );

        let mut small_enum_at = json!({
            "type": "object",
            "properties": {
                "blob": {
                    "type": "string",
                    "enum": [Value::String("x".repeat(MFJS_MAX_ENUM_STRING_LENGTH))]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut small_enum_at)
            .expect("a single enum string at the exact budget ships");
    }

    #[test]
    fn kimi_parameters_total_enum_budget_accumulates_across_nodes() {
        // The enum budget is document-wide (state.total_enum_values), while
        // walle's MaxEnumItems counts per node — the constant block discloses
        // the scope caveat. This pins the accumulation itself: two 500-value
        // nodes ship at the 1000 total, and one extra value anywhere fails
        // the whole tool.
        let enum_values =
            |count: usize| Value::Array((0..count).map(|value| json!(value)).collect());
        let schema = |left: usize, right: usize| {
            json!({
                "type": "object",
                "properties": {
                    "left": {"type": "integer", "enum": enum_values(left)},
                    "right": {"type": "integer", "enum": enum_values(right)}
                }
            })
        };
        let mut at_total_budget = schema(500, 500);
        sanitize_for_kimi_parameters(&mut at_total_budget)
            .expect("1000 total enum values across two nodes ship");
        let mut over_total_budget = schema(500, 501);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut over_total_budget).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
    }

    #[test]
    fn kimi_parameters_whole_document_byte_budget_rejects_oversized_schemas() {
        // MFJS_MAX_SCHEMA_BYTES bounds the raw document before normalization
        // and the normalized document again before validation.
        let blob_schema = |description_len: usize| {
            json!({
                "type": "object",
                "properties": {
                    "blob": {
                        "type": "string",
                        "description": "y".repeat(description_len)
                    }
                },
                "required": ["blob"]
            })
        };
        let mut over = blob_schema(130_000);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut over).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
        let mut roomy = blob_schema(1_000);
        sanitize_for_kimi_parameters(&mut roomy)
            .expect("a small document sits far inside the byte budget");
    }

    #[test]
    fn kimi_parameters_checks_raw_budget_before_clone_or_annotation_strip() {
        let mut oversized = json!({
            "title": "x".repeat(MFJS_MAX_SCHEMA_BYTES),
            "type": "object",
            "properties": {}
        });
        let original = oversized.clone();
        assert!(schema_within_structural_depth_limit(&oversized));
        assert!(!schema_within_mfjs_local_budgets(&oversized));
        assert_eq!(
            sanitize_for_kimi_parameters(&mut oversized).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
        assert_eq!(oversized, original);

        let mut literal = json!("leaf");
        for _ in 0..=MFJS_MAX_STRUCTURAL_DEPTH {
            literal = json!({"nested": literal});
        }
        // The byte budget still bounds instance data, but depth is counted
        // on schema structure only (round-14 review): a deep `default`
        // payload no longer trips the wrapper — the walk never interprets
        // it, and the shallow schema ships with the payload verbatim.
        let mut deep_default = json!({
            "type": "object",
            "properties": {
                "value": {"type": "string", "default": literal}
            }
        });
        sanitize_for_kimi_parameters(&mut deep_default)
            .expect("instance-data depth is bounded by the byte budget, not the guard");
        assert_eq!(
            deep_default["properties"]["value"],
            json!({"type": "string", "default": literal}),
            "the payload ships byte-for-byte",
        );
    }

    #[test]
    fn kimi_relaxed_budgets_reject_501_anyof_and_3001_properties() {
        let branches =
            |count| Value::Array((0..count).map(|_| json!({"type": "string"})).collect());
        let at_any_of_limit = json!({
            "type": ["object", "null"],
            "anyOf": branches(500)
        });
        let original = at_any_of_limit.clone();
        validate_kimi_relaxed_resource_budgets(&at_any_of_limit)
            .expect("500 branches and a non-MFJS type array are resource-valid");
        assert_eq!(at_any_of_limit, original);

        let over_any_of = json!({"anyOf": branches(501)});
        let original = over_any_of.clone();
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&over_any_of).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
        assert_eq!(over_any_of, original);

        let properties = |count| {
            let mut properties = Map::new();
            for index in 0..count {
                properties.insert(format!("p{index}"), json!({}));
            }
            Value::Object(properties)
        };
        let over_properties = json!({
            "type": "object",
            "properties": properties(3001)
        });
        let original = over_properties.clone();
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&over_properties).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
        assert_eq!(over_properties, original);
    }

    #[test]
    fn kimi_relaxed_budgets_do_not_interpret_default_or_const_as_schemas() {
        let literal = json!({
            "anyOf": (0..501).map(|_| json!({"type": "string"})).collect::<Vec<_>>(),
            "enum": (0..1001).collect::<Vec<_>>()
        });
        let schema = json!({
            "default": literal.clone(),
            "const": literal.clone(),
            "customComposition": {
                "oneOf": [{"allOf": [{"not": {"type": "string"}}]}]
            }
        });

        validate_kimi_relaxed_resource_budgets(&schema)
            .expect("literal budgets and unsupported semantics must not be enforced");
        assert_eq!(schema["default"], literal.clone());
        assert_eq!(schema["const"], literal);
    }

    #[test]
    fn kimi_relaxed_budgets_enforce_property_depth_and_document_enum_limits() {
        let nested = |depth| {
            let mut node = json!({"type": "string"});
            for _ in 0..depth {
                node = json!({"type": "object", "properties": {"next": node}});
            }
            node
        };
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&nested(31)).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
        validate_kimi_relaxed_resource_budgets(&nested(30))
            .expect("30 property levels remain within the local budget");

        let enums = |left, right| {
            json!({
                "type": "object",
                "properties": {
                    "left": {"enum": (0..left).collect::<Vec<_>>()},
                    "right": {"enum": (0..right).collect::<Vec<_>>()}
                }
            })
        };
        validate_kimi_relaxed_resource_budgets(&enums(500, 500))
            .expect("1000 enum values across the document are allowed");
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&enums(500, 501)).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
    }

    #[test]
    fn kimi_relaxed_budgets_check_enum_text_at_any_entry_count() {
        // Round-4 review: the enum-text budget used to arm only past 250
        // entries, letting a small enum carry one oversized string the wire
        // rejects. The check now arms at any entry count — a single
        // over-budget string fails exactly like an over-budget total, while
        // a moderate enum of the old probe's size still ships.
        let enum_strings = |count, length| {
            Value::Array(
                (0..count)
                    .map(|index| Value::String(format!("{index}-{}", "x".repeat(length))))
                    .collect(),
            )
        };
        validate_kimi_relaxed_resource_budgets(&json!({"enum": enum_strings(250, 200)}))
            .expect("a 250-value enum of moderate strings ships");
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&json!({"enum": enum_strings(251, 300)}))
                .unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
        validate_kimi_relaxed_resource_budgets(&json!({
            "enum": [Value::String("x".repeat(MFJS_MAX_ENUM_STRING_LENGTH))]
        }))
        .expect("a single string at the exact budget ships");
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&json!({
                "enum": [Value::String("x".repeat(MFJS_MAX_ENUM_STRING_LENGTH + 1))]
            }))
            .unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );

        assert_eq!(
            validate_kimi_relaxed_resource_budgets(
                &json!({"title": "x".repeat(MFJS_MAX_SCHEMA_BYTES)})
            )
            .unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );

        let mut literal = json!("leaf");
        for _ in 0..=MFJS_MAX_STRUCTURAL_DEPTH {
            literal = json!({"nested": literal});
        }
        // Depth is counted on schema structure only (round-14 review): the
        // relaxed walk never descends into a `default` payload, so its
        // depth cannot trip the budget — the byte budget still bounds it,
        // and a deep schema POSITION still rejects.
        validate_kimi_relaxed_resource_budgets(&json!({"default": literal}))
            .expect("instance-data depth does not trip the relaxed budgets");
        assert_eq!(
            validate_kimi_relaxed_resource_budgets(&json!({"properties": {"p": literal}}))
                .unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded,
            "depth on the visited path still rejects",
        );
    }

    #[test]
    fn kimi_parameters_structural_depth_boundary_is_engine_local() {
        // The raw-input guard counts JSON containers as well as schema nodes,
        // including the root properties map and the scalar type value. With
        // 61 wrapped item levels the leaf sits at JSON depth 64; one more
        // level exceeds the local guard.
        let nested_items = |levels: usize| {
            let mut node = json!({"type": "string"});
            for _ in 0..levels {
                node = json!({"type": "array", "items": node});
            }
            json!({
                "type": "object",
                "properties": {"tree": node},
                "required": ["tree"]
            })
        };
        let mut at_guard = nested_items(61);
        assert!(schema_within_mfjs_local_budgets(&at_guard));
        sanitize_for_kimi_parameters(&mut at_guard)
            .expect("a leaf at raw JSON depth 64 reaches the engine guard exactly and ships");
        let mut over = nested_items(62);
        assert_eq!(
            sanitize_for_kimi_parameters(&mut over).unwrap_err(),
            KimiParameterSchemaError::ResourceLimitExceeded
        );
    }

    #[test]
    fn kimi_parameters_ships_default_on_any_node_without_type_check() {
        // The specification's `default` clause, verbatim: "default 字段为
        // 目标输出提供一个默认值……这儿不做类型检查，需要调用者自行保证其值
        // 类型内容和所在位置期望的内容相匹配" (any value, any node;
        // https://github.com/MoonshotAI/walle/blob/main/docs/mfjs-spec.zh.md,
        // fetched 2026-11-05). The wire therefore carries `default` verbatim:
        // no per-type placement rejection and no value/type mismatch
        // fail-closed — the caller owns the value's correctness.
        let mut valid = json!({
            "type": "object",
            "properties": {
                "enabled": {"type": "boolean", "default": true},
                "count": {"type": "integer", "default": 3},
                "ratio": {"type": "number", "default": 1.5},
                "label": {"type": "string", "default": "default-label"},
                "empty": {"type": "null", "default": null},
                "mismatched": {
                    "type": "integer",
                    "default": "private-default-value-3302"
                },
                "object_valued": {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "default": {"a": "b"}
                },
                "array_valued": {
                    "type": "array",
                    "items": {"type": "string"},
                    "default": ["x"]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut valid).unwrap();
        assert_eq!(
            valid["properties"]["mismatched"]["default"],
            json!("private-default-value-3302")
        );
        assert_eq!(
            valid["properties"]["object_valued"]["default"],
            json!({"a": "b"})
        );
        assert_eq!(valid["properties"]["array_valued"]["default"], json!(["x"]));

        // A node that only carries `default` still fails the type-absence
        // rule (MissingType) — that rejection is about the node, not about
        // the default keyword or its value.
        let mut untyped = json!({
            "type": "object",
            "properties": {"private-untyped-default-3303": {"default": 1}}
        });
        let original = untyped.clone();
        let error = sanitize_for_kimi_parameters(&mut untyped).unwrap_err();
        assert_eq!(error, KimiParameterSchemaError::MissingType);
        assert!(!error.to_string().contains("private-untyped-default"));
        assert_eq!(untyped, original);
    }

    #[test]
    fn kimi_parameters_rejects_bounds_instead_of_stripping_real_constraints() {
        // Every bound is a real validation constraint, including inverted or
        // fractional spellings. None may be erased into an unconstrained node.
        for (mut schema, keywords) in [
            (
                json!({
                    "type": "object",
                    "properties": {
                        "value": {"type": "string", "minLength": 5, "maxLength": 4}
                    }
                }),
                vec!["minLength", "maxLength"],
            ),
            (
                json!({
                    "type": "object",
                    "properties": {
                        "value": {"type": "array", "minItems": 3, "maxItems": 2}
                    }
                }),
                vec!["minItems", "maxItems"],
            ),
            (
                json!({
                    "type": "object",
                    "properties": {
                        "value": {"type": "number", "minimum": 10, "maximum": 9}
                    }
                }),
                vec!["minimum", "maximum"],
            ),
            (
                json!({
                    "type": "object",
                    "properties": {
                        "value": {"type": "integer", "minimum": 1.5}
                    }
                }),
                vec!["minimum"],
            ),
            (
                json!({
                    "type": "object",
                    "properties": {
                        "value": {"type": "integer", "maximum": 2.5}
                    }
                }),
                vec!["maximum"],
            ),
        ] {
            let original = schema.clone();
            assert_eq!(
                sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
                KimiParameterSchemaError::UnsupportedKeyword
            );
            assert_eq!(schema, original, "rejection must be transactional");
            for keyword in keywords {
                assert!(contains_key_anywhere(&schema, keyword));
            }
        }
    }

    #[test]
    fn kimi_parameters_inlines_valid_internal_object_root_ref() {
        let mut schema = json!({
            "$ref": "#/$defs/FileArgs",
            "$defs": {
                "FileArgs": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            },
            "description": "File arguments"
        });

        sanitize_for_kimi_parameters(&mut schema).unwrap();

        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["path"]["type"], "string");
        assert_eq!(schema["required"], json!(["path"]));
        assert_eq!(schema["description"], "File arguments");
        assert!(schema["$defs"].is_object());
        assert!(schema.get("$ref").is_none());
        assert!(schema.get("allOf").is_none());
    }

    #[test]
    fn kimi_parameters_rejects_root_and_chained_ref_constraint_siblings() {
        let mut root_sibling = json!({
            "$ref": "#/$defs/FileArgs",
            "$defs": {
                "FileArgs": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            },
            "required": [],
            "properties": {}
        });
        let original = root_sibling.clone();
        assert_eq!(
            sanitize_for_kimi_parameters(&mut root_sibling).unwrap_err(),
            KimiParameterSchemaError::UnsupportedRootReference
        );
        assert_eq!(root_sibling, original);

        let mut chained_sibling = json!({
            "$ref": "#/$defs/Alias",
            "$defs": {
                "Alias": {
                    "$ref": "#/$defs/FileArgs",
                    "required": ["other"]
                },
                "FileArgs": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }
        });
        let original = chained_sibling.clone();
        assert_eq!(
            sanitize_for_kimi_parameters(&mut chained_sibling).unwrap_err(),
            KimiParameterSchemaError::UnsupportedRootReference
        );
        assert_eq!(chained_sibling, original);

        let mut chained_description = json!({
            "$ref": "#/$defs/Alias",
            "$defs": {
                "Alias": {
                    "$ref": "#/$defs/FileArgs",
                    "description": "must not be dropped"
                },
                "FileArgs": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}}
                }
            }
        });
        assert_eq!(
            sanitize_for_kimi_parameters(&mut chained_description).unwrap_err(),
            KimiParameterSchemaError::UnsupportedRootReference
        );
    }

    #[test]
    fn kimi_parameters_rejects_root_ref_to_union() {
        let mut schema = json!({
            "$ref": "#/$defs/Choice",
            "$defs": {
                "Choice": {
                    "type": "object",
                    "anyOf": [
                        {"type": "object", "properties": {"a": {"type": "string"}}},
                        {"type": "object", "properties": {"b": {"type": "string"}}}
                    ]
                }
            }
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::RootMustBeObject
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_rejects_unresolved_root_ref_without_leaking_it() {
        let mut schema = json!({
            "$ref": "#/$defs/private-schema-name-9217",
            "$defs": {}
        });
        let original = schema.clone();

        let error = sanitize_for_kimi_parameters(&mut schema).unwrap_err();

        assert_eq!(error, KimiParameterSchemaError::UnresolvedRootReference);
        assert!(!error.to_string().contains("private-schema-name-9217"));
        assert_eq!(schema, original, "a rejected schema must never be emitted");
    }

    #[test]
    fn mfjs_reference_resolution_judges_the_decoded_pointer_segment() {
        // Round-4 review: the JSON Pointer lookup decodes `~1`→`/` and
        // `~0`→`~`, so the single-name admission rule must judge the same
        // decoded spelling. A `$defs` key carrying a literal `~1`/`~0`
        // resolves through its escaped spelling, an escaped slash can no
        // longer pass the raw-name check and resolve elsewhere (deeper into
        // a nested schema or into a misleading `InvalidReference`), and the
        // hostile spellings stay rejected.
        let document = json!({
            "type": "object",
            "properties": {
                "slash": {"$ref": "#/$defs/patch~01config"},
                "tilde": {"$ref": "#/$defs/patch~00config"}
            },
            "$defs": {
                "patch~1config": {
                    "type": "object",
                    "properties": {"a": {"type": "string"}}
                },
                "patch~0config": {
                    "type": "object",
                    "properties": {"b": {"type": "string"}}
                }
            }
        });
        validate_mfjs_parameters(&document)
            .expect("escaped reference spellings must reach their literal keys");

        // The discriminating case: an escaped slash spanning pointer
        // segments used to resolve DEEPER into a live schema — an address
        // the single-segment `$defs` grammar never admitted.
        let mut deep = document.clone();
        deep["properties"] = json!({"probe": {"$ref": "#/$defs/patch~1properties~1a"}});
        deep["$defs"] = json!({
            "patch": {
                "type": "object",
                "properties": {"a": {"type": "string"}}
            }
        });
        assert_eq!(
            validate_mfjs_parameters(&deep).unwrap_err(),
            KimiParameterSchemaError::InvalidReference
        );

        for (hostile, label) in [
            (
                "#/$defs/patch~1config",
                "an escaped slash decodes into a rejected multi-segment name",
            ),
            ("#/$defs/", "an empty name stays rejected"),
        ] {
            let mut probing = document.clone();
            probing["properties"] = json!({"probe": {"$ref": hostile}});
            assert_eq!(
                validate_mfjs_parameters(&probing).unwrap_err(),
                KimiParameterSchemaError::InvalidReference,
                "{label}"
            );
        }
    }

    fn contains_key_anywhere(value: &Value, key: &str) -> bool {
        match value {
            Value::Object(map) => {
                map.contains_key(key) || map.values().any(|v| contains_key_anywhere(v, key))
            }
            Value::Array(items) => items.iter().any(|v| contains_key_anywhere(v, key)),
            _ => false,
        }
    }

    fn action_discriminated_schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["start", "status"]},
                "prompt": {"type": "string"},
                "agent_id": {"type": "string"}
            },
            "required": ["action"],
            "dependentRequired": {
                "prompt": ["action"]
            },
            "dependentSchemas": {
                "action": {"required": ["prompt"]}
            }
        })
    }

    #[test]
    fn kimi_rejects_dependent_keywords_instead_of_flattening_constraints() {
        let mut schema = action_discriminated_schema();
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::UnsupportedKeyword
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_leaves_schemas_without_dependent_keywords_unannotated() {
        let mut schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        });

        sanitize_for_kimi_parameters(&mut schema).expect("plain schema");
        assert_eq!(schema["required"], json!(["path"]));
    }

    #[test]
    fn kimi_rejects_dependent_keywords_nested_under_properties() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "object",
                    "properties": {
                        "kind": {"type": "string"},
                        "path": {"type": "string"}
                    },
                    "dependentRequired": {"kind": ["path"]}
                }
            }
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::UnsupportedKeyword
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_rejects_malformed_dependent_keywords_too() {
        let mut schema = json!({
            "type": "object",
            "properties": {},
            "dependentRequired": false,
            "dependentSchemas": ["invalid"]
        });
        let original = schema.clone();

        assert_eq!(
            sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
            KimiParameterSchemaError::UnsupportedKeyword
        );
        assert_eq!(schema, original);
    }

    #[test]
    fn kimi_parameters_rejects_non_object_root_ref_without_leaking_it() {
        let mut schema = json!({
            "$ref": "#/$defs/private-scalar-name-4831",
            "$defs": {
                "private-scalar-name-4831": {"type": "string"}
            }
        });
        let original = schema.clone();

        let error = sanitize_for_kimi_parameters(&mut schema).unwrap_err();

        assert_eq!(error, KimiParameterSchemaError::ReferencedRootMustBeObject);
        assert!(!error.to_string().contains("private-scalar-name-4831"));
        assert_eq!(schema, original, "a rejected schema must never be emitted");
    }

    // Cross-repo integration seam (parent-repo batch 2026-11-04): the fixture
    // is the shipped `make_pptx` tool definition exported verbatim from the
    // parent repository's pptx MCP server
    // (pinvou3-app/resources/mcp-servers/pptx/server.py, `TOOL_DEFS`). Its
    // slides.items is a per-layout anyOf — exactly one explicit `type: object`
    // branch per layout, the MFJS branch budget used to the last slot — with
    // per-branch required groups, a nested string-or-object item union
    // (agenda/kpi entries), and typed nested arrays (chart series). The shape
    // exists so constrained tool-call decoding (Kimi K3) fills the per-branch
    // required fields instead of collapsing to layout+title-only pages. This
    // test pins the seam between the host-side schema authoring and this
    // Moonshot compatibility layer: the shipped schema must normalize, pass
    // the MFJS validator, keep its nested union structure, and carry only
    // keywords inside the specification's supported set. A schema drift past
    // an MFJS budget turns the normalization red; a renewed flattening of
    // nested unions turns the branch assertions red; a keyword drifting
    // outside the document's supported set turns the wire-keyword matrix red —
    // each on exactly the side that regressed.
    const SHIPPED_PPTX_TOOL_DEFS: &str =
        include_str!("../../tests/fixtures/pptx_make_pptx_schema.json");

    #[test]
    fn shipped_pptx_slides_schema_passes_moonshot_validation_on_the_document_set() {
        let fixture: Value = serde_json::from_str(SHIPPED_PPTX_TOOL_DEFS)
            .expect("the exported pptx tool definitions must stay valid JSON");
        let shipped = Value::Object(
            fixture["tools"][0]["inputSchema"]
                .as_object()
                .expect("fixture must carry the make_pptx inputSchema")
                .clone(),
        );

        // Fixture sanity: the shipped shape is the per-layout union. Every
        // branch declares an explicit object type, selects its layout through
        // a single-value enum, and carries the required group its renderer
        // needs.
        let branch_contract = |branches: &[Value]| -> Vec<(String, Vec<String>)> {
            branches
                .iter()
                .map(|branch| {
                    assert_eq!(
                        branch["type"], "object",
                        "every shipped branch declares an explicit object type"
                    );
                    let mut layouts: Vec<String> = branch["properties"]["layout"]["enum"]
                        .as_array()
                        .expect("branch layout enum")
                        .iter()
                        .map(|value| value.as_str().expect("string layout").to_string())
                        .collect();
                    assert_eq!(
                        layouts.len(),
                        1,
                        "selecting a branch is selecting a layout: single-value enum"
                    );
                    let required: Vec<String> = branch["required"]
                        .as_array()
                        .expect("per-branch required group")
                        .iter()
                        .map(|value| value.as_str().expect("string name").to_string())
                        .collect();
                    (layouts.remove(0), required)
                })
                .collect()
        };
        let shipped_branches = shipped["properties"]["slides"]["items"]["anyOf"]
            .as_array()
            .expect("slides.items must carry the per-layout anyOf");
        assert_eq!(
            shipped_branches.len(),
            10,
            "the shipped union has exactly one branch per layout"
        );
        // The branch count is not the anyOf budget: the engine mirrors the
        // walle validator's aligned default (500, see the constant block), so
        // the sentinel only has to show the shipped union sits far below it
        // and the whole pipeline still passes.
        assert!(
            shipped_branches.len() * 10 <= MFJS_MAX_ANY_OF_ITEMS,
            "10 shipped branches must sit far below the anyOf budget {}",
            MFJS_MAX_ANY_OF_ITEMS
        );
        let expected = branch_contract(shipped_branches);

        // Per-branch required groups pinned to the parent-side server
        // contract (2026-11-05 required audit, single standard: only an
        // empty body group is a business exception). agenda renders the
        // 「目录」 fallback and end the 「谢谢」 fallback, so their titles are
        // optional; cover/section/image stay layout+title; the six body
        // layouts keep layout+title plus their body group.
        let required_of = |layout: &str| -> Vec<String> {
            expected
                .iter()
                .find(|(name, _)| name == layout)
                .map(|(_, required)| required.clone())
                .unwrap_or_else(|| panic!("{layout} branch missing from the shipped union"))
        };
        assert_eq!(required_of("agenda"), vec!["layout", "items"]);
        assert_eq!(required_of("end"), vec!["layout"]);
        assert_eq!(required_of("cover"), vec!["layout", "title"]);
        assert_eq!(required_of("section"), vec!["layout", "title"]);
        assert_eq!(required_of("image"), vec!["layout", "title"]);
        for layout in ["bullets", "two_col", "kpi", "chart", "table"] {
            let required = required_of(layout);
            assert!(
                required.contains(&"layout".to_string())
                    && required.contains(&"title".to_string())
                    && required.len() >= 3,
                "{layout} keeps layout+title plus its body group: {required:?}"
            );
        }

        let mut parameters = shipped.clone();
        sanitize_for_kimi_parameters(&mut parameters)
            .expect("the shipped make_pptx schema must pass Moonshot normalization");
        validate_mfjs_parameters(&parameters)
            .expect("the normalized schema must satisfy the MFJS validator");

        // The root stays the plain object schema the tool declared.
        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["required"], json!(["slides"]));

        // The union survives intact: no flatten into a merged object, same
        // branch count, same per-branch layout/required contract.
        let items = &parameters["properties"]["slides"]["items"];
        assert!(
            items.get("properties").is_none(),
            "slides.items must not be flattened into a merged object: {items}"
        );
        let branches = items["anyOf"]
            .as_array()
            .expect("the slides.items union must survive normalization");
        assert_eq!(
            branches.len(),
            shipped_branches.len(),
            "normalization must not change the branch count"
        );
        assert_eq!(branch_contract(branches), expected);

        // The nested item union (agenda/kpi entries) survives too.
        for layout in ["agenda", "kpi"] {
            let branch = branches
                .iter()
                .find(|branch| branch["properties"]["layout"]["enum"][0] == json!(layout))
                .expect("layout branch");
            let nested = &branch["properties"]["items"]["items"]["anyOf"];
            assert_eq!(
                nested.as_array().map(Vec::len),
                Some(2),
                "the {layout} item union must keep both branches: {nested}"
            );
        }

        // Wire-keyword matrix: every keyword anywhere on the normalized
        // document must sit inside the MFJS specification's supported set.
        // The `layout`/`title`-style names below the schema value positions
        // are property names, not keywords, so the walk only counts keys at
        // schema nodes: the root, property values, `items`,
        // object-form `additionalProperties`, `anyOf` branches, and `$defs`
        // entries. Anything the parent-side schema adds beyond the document
        // set must either be stripped here (advisory keywords) or drop the
        // tool — never ship.
        // The whitelist is the production constant itself, so a whitelist
        // edit cannot drift between the validator and this drift oracle
        // (round-14 review).
        let supported = MFJS_SUPPORTED_KEYWORDS;
        let mut wire_keywords: Vec<String> = Vec::new();
        fn collect_schema_keywords(value: &Value, keywords: &mut Vec<String>) {
            let Some(obj) = value.as_object() else {
                return;
            };
            keywords.extend(obj.keys().cloned());
            if let Some(properties) = obj.get("properties").and_then(Value::as_object) {
                for child in properties.values() {
                    collect_schema_keywords(child, keywords);
                }
            }
            if let Some(definitions) = obj.get("$defs").and_then(Value::as_object) {
                for child in definitions.values() {
                    collect_schema_keywords(child, keywords);
                }
            }
            if let Some(branches) = obj.get("anyOf").and_then(Value::as_array) {
                for branch in branches {
                    collect_schema_keywords(branch, keywords);
                }
            }
            if let Some(additional) = obj.get("additionalProperties").filter(|a| a.is_object()) {
                collect_schema_keywords(additional, keywords);
            }
            if let Some(items) = obj.get("items") {
                collect_schema_keywords(items, keywords);
            }
        }
        collect_schema_keywords(&parameters, &mut wire_keywords);
        wire_keywords.sort();
        wire_keywords.dedup();
        assert!(
            wire_keywords
                .iter()
                .all(|keyword| supported.contains(&keyword.as_str())),
            "only specification-supported keywords may reach the wire: {wire_keywords:?}"
        );
    }
}

#[cfg(test)]
mod r7_instance_data_pins {
    use super::*;
    use serde_json::json;

    // Round-7 P2-2: the registry collapse retains the common
    // `Optional[T] = default` union verbatim; the strict lane used to drop
    // the whole tool on the union-sibling whitelist although the exact wire
    // form (default inside the admitting branch) exists — base shipped it
    // by flattening first.
    #[test]
    fn kimi_lane_ships_optional_property_default_into_the_admitting_branch() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "default": "fast"
                }
            }
        });
        sanitize_for_kimi_parameters(&mut schema).expect("Optional-with-default must ship exactly");
        assert_eq!(
            schema["properties"]["mode"],
            json!({"anyOf": [
                {"type": "string", "default": "fast"},
                {"type": "null"}
            ]}),
            "the default rides the admitting branch, not the union node"
        );
    }

    #[test]
    fn kimi_lane_distributes_node_enum_across_branches_by_type() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [{"type": "string"}, {"type": "integer"}],
                    "enum": ["a", 1]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut schema)
            .expect("a fully admitted node enum distributes onto the branches");
        assert_eq!(
            schema["properties"]["v"],
            json!({"anyOf": [
                {"type": "string", "enum": ["a"]},
                {"type": "integer", "enum": [1]}
            ]}),
            "each branch carries exactly its admitted subset"
        );
    }

    #[test]
    fn kimi_lane_drops_a_branch_admitting_no_enum_value_exactly() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [{"type": "string"}, {"type": "integer"}],
                    "enum": ["a", "b"]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut schema)
            .expect("the string-only enum admits every original instance");
        assert_eq!(
            schema["properties"]["v"],
            json!({"anyOf": [{"type": "string", "enum": ["a", "b"]}]}),
            "the integer branch admits no enum value and drops exactly"
        );
    }

    #[test]
    fn kimi_lane_keeps_undistributable_instance_data_fail_closed() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "default": {"nested": true}
                }
            }
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("an object default admits no branch and must keep failing closed");
        assert_eq!(error, KimiParameterSchemaError::InvalidKeywordValue);
    }

    /// Round-11 behavior change: an enum value no branch admits was already
    /// unsatisfiable under the ORIGINAL schema (a union requires a live
    /// branch beside the node `enum`), so the exact distributed form drops
    /// it and ships the admitted subset instead of failing the whole tool
    /// closed (the r7 pin expected the old decline; the all-dead case keeps
    /// it — see `enum_distribution_still_declines_when_every_node_value_is_dead`).
    #[test]
    fn kimi_lane_drops_an_unadmitted_enum_value_and_ships_the_subset() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "enum": ["a", true]
                }
            }
        });
        sanitize_for_kimi_parameters(&mut schema)
            .expect("the admitted subset distributes; the unsatisfiable value drops");
        assert_eq!(
            schema["properties"]["v"],
            json!({"anyOf": [{"type": "string", "enum": ["a"]}]}),
            "`true` admits nowhere and was never producible; `a` ships exactly, \
             and the null branch (admitting no enum member) drops with it"
        );
    }

    #[test]
    fn kimi_lane_distributes_a_null_default_onto_the_null_branch() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "maybe": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "default": null
                }
            }
        });
        sanitize_for_kimi_parameters(&mut schema).expect("a null default rides the null branch");
        assert_eq!(
            schema["properties"]["maybe"],
            json!({"anyOf": [
                {"type": "string"},
                {"type": "null", "default": null}
            ]}),
            "the null default rides the admitting null branch"
        );
    }

    /// The production pipeline for a registry tool: the shared registry
    /// normalization every provider lane applies, then the Moonshot strict
    /// projection. Returns the schema that would reach the wire.
    fn strict_lane(mut schema: Value) -> Result<Value, KimiParameterSchemaError> {
        sanitize(&mut schema);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);
        sanitize_for_kimi_parameters(&mut schema).map(|()| schema)
    }

    // Round-9 review P1-1: generated schemas stamp `title` on every node,
    // and the union-node whitelist ran before the annotation strip — so
    // every Python-SDK/Pydantic tool with an optional or union parameter was
    // dropped with `InvalidKeywordValue` while the hand-written round-7
    // fixtures (no `title`) stayed green. The fixtures below are the shapes
    // the generators really emit.
    #[test]
    fn kimi_lane_ships_pydantic_v2_optional_and_union_properties() {
        // Pydantic v2 `model_json_schema()` for
        // `class Args(BaseModel): path: str; limit: int | None = None;
        //  items: list[str] | None = None`.
        let wire = strict_lane(json!({
            "properties": {
                "path": {"type": "string", "title": "Path"},
                "limit": {
                    "anyOf": [{"type": "integer"}, {"type": "null"}],
                    "default": null,
                    "title": "Limit"
                },
                "items": {
                    "anyOf": [
                        {"items": {"type": "string"}, "type": "array"},
                        {"type": "null"}
                    ],
                    "default": null,
                    "title": "Items"
                }
            },
            "required": ["path"],
            "title": "Args",
            "type": "object"
        }))
        .expect("a Pydantic args model must ship");
        assert_eq!(
            wire,
            json!({
                "properties": {
                    "path": {"type": "string"},
                    "limit": {"anyOf": [
                        {"type": "integer"},
                        {"type": "null", "default": null}
                    ]},
                    "items": {"anyOf": [
                        {"items": {"type": "string"}, "type": "array"},
                        {"type": "null", "default": null}
                    ]}
                },
                "required": ["path"],
                "type": "object"
            }),
            "annotations are gone and each null default rides the null branch"
        );
    }

    #[test]
    fn kimi_lane_strips_annotations_inside_oneof_branches_before_the_collapse() {
        // The nullable collapse merges a branch's keys into its parent, so
        // the strip has to reach `oneOf`/`allOf` branches too.
        let mut schema = json!({
            "type": "object",
            "properties": {"mode": {
                "oneOf": [{"type": "string", "title": "Mode"}, {"type": "null"}],
                "title": "Mode"
            }}
        });
        sanitize_for_kimi_parameters(&mut schema).expect("an annotated nullable union ships");
        assert_eq!(
            schema["properties"]["mode"],
            json!({"anyOf": [{"type": "string"}, {"type": "null"}]}),
            "the annotation inside the branch must not survive to the validator"
        );
    }

    // Round-9 review P2-1: an arm that pins its own instances never admitted
    // them, so the node-level default stayed beside the union and the
    // whitelist dropped the tool. Base shipped all of these shapes.
    #[test]
    fn kimi_lane_lets_enum_and_const_arms_admit_their_own_members() {
        let enum_arm = json!({
            "anyOf": [{"type": "string", "enum": ["fast", "slow"]}, {"type": "null"}],
            "default": "fast"
        });
        // Pydantic v2 for `Optional[Literal["a"]] = "a"`.
        let const_arm = json!({
            "anyOf": [{"type": "string", "const": "a"}, {"type": "null"}],
            "default": "a"
        });
        let shipped_const = json!({"anyOf": [
            {"type": "string", "enum": ["a"], "default": "a"},
            {"type": "null"}
        ]});
        for (label, schema, expected) in [
            (
                "zod enum",
                json!({"type": "object", "properties": {"mode": enum_arm.clone()}}),
                json!({"type": "object", "properties": {"mode": {"anyOf": [
                    {"type": "string", "enum": ["fast", "slow"], "default": "fast"},
                    {"type": "null"}
                ]}}}),
            ),
            (
                "pydantic literal",
                json!({"type": "object", "properties": {"mode": const_arm.clone()}}),
                json!({"type": "object", "properties": {"mode": shipped_const.clone()}}),
            ),
            (
                "nested under items",
                json!({"type": "object", "properties": {
                    "modes": {"type": "array", "items": const_arm.clone()}
                }}),
                json!({"type": "object", "properties": {
                    "modes": {"type": "array", "items": shipped_const.clone()}
                }}),
            ),
            (
                "typed parent",
                json!({"type": "object", "properties": {"mode": {
                    "type": "string",
                    "anyOf": [{"enum": ["a"]}, {"enum": ["b"]}],
                    "default": "a"
                }}}),
                json!({"type": "object", "properties": {"mode": {"anyOf": [
                    {"type": "string", "enum": ["a"], "default": "a"},
                    {"type": "string", "enum": ["b"]}
                ]}}}),
            ),
            // An arm's own `default` is the more specific declaration and
            // is kept; the node-level one still leaves the node.
            (
                "arm keeps its own default",
                json!({"type": "object", "properties": {"mode": {
                    "anyOf": [
                        {"type": "string", "enum": ["fast", "slow"], "default": "slow"},
                        {"type": "null"}
                    ],
                    "default": "fast"
                }}}),
                json!({"type": "object", "properties": {"mode": {"anyOf": [
                    {"type": "string", "enum": ["fast", "slow"], "default": "slow"},
                    {"type": "null"}
                ]}}}),
            ),
        ] {
            let wire = strict_lane(schema).unwrap_or_else(|error| panic!("{label}: {error}"));
            assert_eq!(wire, expected, "{label}");
        }
    }

    // Round-9 review P1-2: the enum pass cloned `values × arms` in full
    // before any budget could object — 3 s of CPU for a 31 KB schema and
    // quadratic from there — although every verdict was
    // `ResourceLimitExceeded`.
    #[test]
    fn kimi_lane_bounds_enum_distribution_before_materialising_the_product() {
        let union = |arms: usize, values: usize| {
            let branches = (0..arms).map(|_| json!({})).collect::<Vec<_>>();
            let enum_values = (0..values).map(|value| json!(value)).collect::<Vec<_>>();
            json!({
                "type": "object",
                "properties": {"x": {"anyOf": branches, "enum": enum_values}}
            })
        };
        let started = std::time::Instant::now();
        for (label, mut schema) in [
            ("4,000 type-less arms", union(4_000, 4_000)),
            ("1,001 values", union(2_000, 1_001)),
            ("501 arms", union(501, 2)),
            ("1,500 admitted members", union(500, 3)),
        ] {
            let error = sanitize_for_kimi_parameters(&mut schema).expect_err(label);
            assert_eq!(
                error,
                KimiParameterSchemaError::ResourceLimitExceeded,
                "{label}"
            );
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the rejection must not build the product first"
        );
        // The budget counts admitted members, not the raw product: 600
        // values over two typed branches stay inside it and ship.
        let typed_values: Vec<Value> = (0..300)
            .map(|n| json!(format!("v{n}")))
            .chain((0..300).map(|n| json!(n)))
            .collect();
        let mut typed = json!({
            "type": "object",
            "properties": {"x": {
                "anyOf": [{"type": "string"}, {"type": "integer"}],
                "enum": typed_values
            }}
        });
        sanitize_for_kimi_parameters(&mut typed)
            .expect("a product over the budget whose admitted total is not must still ship");
        assert_eq!(
            typed["properties"]["x"]["anyOf"][0]["enum"]
                .as_array()
                .map(Vec::len),
            Some(300)
        );
        assert_eq!(
            typed["properties"]["x"]["anyOf"][1]["enum"]
                .as_array()
                .map(Vec::len),
            Some(300)
        );
        // A past-ceiling enum-arm scan keeps the node-level `enum`, so the
        // union-sibling whitelist rejects exactly as before enum arms were
        // admitted.
        let arm_members: Vec<Value> = (0..200).map(|n| json!(format!("s{n}"))).collect();
        let node_values: Vec<Value> = (0..600).map(|n| json!(n)).collect();
        let mut wide_arms = json!({
            "type": "object",
            "properties": {"x": {
                "anyOf": [{"type": "string", "enum": arm_members}, {"type": "integer"}],
                "enum": node_values
            }}
        });
        let error = sanitize_for_kimi_parameters(&mut wide_arms)
            .expect_err("a 120,000-comparison membership scan declines instead of running");
        assert_eq!(error, KimiParameterSchemaError::InvalidKeywordValue);
    }

    // Round-9 review P2-2: both walks returned from the `$ref` arm before
    // the counter, so a re-walked node with a wide `$ref` fan-out spent an
    // unbounded number of uncharged calls in front of the 100,000 budget —
    // millions of calls, seconds of CPU, on a document that then shipped.
    // Each shape below ships at head in seconds; charging every call has to
    // reject it fast instead.
    #[test]
    fn mfjs_walks_charge_every_call_so_a_tainted_ref_fan_out_is_bounded() {
        const LEVELS: usize = 13;
        const FAN_OUT: usize = 300;
        let hub_properties = |back: Option<&str>| {
            let mut properties = serde_json::Map::new();
            for index in 0..FAN_OUT {
                properties.insert(format!("p{index}"), json!({"$ref": "#/$defs/T"}));
            }
            if let Some(back) = back {
                properties.insert("back".to_string(), json!({"$ref": back}));
            }
            properties
        };
        let levels = |last_target: &str, required: bool| {
            (0..LEVELS)
                .map(|level| {
                    let target = if level + 1 == LEVELS {
                        last_target.to_string()
                    } else {
                        format!("#/$defs/L{}", level + 1)
                    };
                    let mut node = json!({
                        "type": "object",
                        "properties": {"p": {"$ref": target}, "q": {"$ref": target}}
                    });
                    if required {
                        node["required"] = json!(["p", "q"]);
                    }
                    (format!("L{level}"), node)
                })
                .collect::<serde_json::Map<String, Value>>()
        };

        // Termination walk: the diamond runs through REQUIRED properties,
        // and the hub's first `anyOf` arm re-enters the active `L0`, so the
        // cycle guard taints every state on every path and none memoizes.
        let mut termination = levels("#/$defs/H", true);
        termination.insert("T".into(), json!({"type": "string"}));
        let mut required = Vec::new();
        for index in 0..FAN_OUT {
            required.push(json!(format!("p{index}")));
        }
        let fan_out = hub_properties(None);
        termination.insert(
            "H".into(),
            json!({
                "anyOf": [
                    {"$ref": "#/$defs/L0"},
                    {"type": "object", "required": required, "properties": fan_out}
                ]
            }),
        );
        let termination_doc = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/L0"}, "h": {"$ref": "#/$defs/H"}},
            "$defs": Value::Object(termination)
        });

        // Expanded walk: every property is optional, so the termination
        // walk is trivial; the hub's `back` property re-enters the active
        // `L0` and taints the same diamond for this walk.
        let mut expanded = levels("#/$defs/H", false);
        expanded.insert("T".into(), json!({"type": "string"}));
        let fan_out_with_back = hub_properties(Some("#/$defs/L0"));
        expanded.insert(
            "H".into(),
            json!({"type": "object", "properties": fan_out_with_back}),
        );
        let expanded_doc = json!({
            "type": "object",
            "properties": {"a": {"$ref": "#/$defs/L0"}, "h": {"$ref": "#/$defs/H"}},
            "$defs": Value::Object(expanded)
        });

        for (label, document) in [("termination", termination_doc), ("expanded", expanded_doc)] {
            assert!(
                schema_within_mfjs_local_budgets(&document),
                "{label}: the fixture must stay inside the entry budgets"
            );
            let started = std::time::Instant::now();
            let error = validate_mfjs_parameters(&document).expect_err(&format!(
                "{label}: a multi-million-call document is over the walk budget"
            ));
            assert_eq!(
                error,
                KimiParameterSchemaError::ResourceLimitExceeded,
                "{label}"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "{label}: the budget must cut the walk off, not run it out"
            );
        }
    }

    // Round-9 review P2-8: deleting `contains_dependent_keywords` and its
    // call left the whole suite green.
    #[test]
    fn kimi_lane_rejects_dependent_keywords_wherever_they_appear() {
        for (label, node) in [
            (
                "on a property",
                json!({
                    "type": "object",
                    "properties": {"outer": {
                        "type": "object",
                        "dependentRequired": {"a": ["b"]},
                        "properties": {"a": {"type": "string"}}
                    }}
                }),
            ),
            (
                "two levels down",
                json!({
                    "type": "object",
                    "properties": {"outer": {"type": "object", "properties": {"inner": {
                        "type": "object",
                        "dependentSchemas": {"a": {"required": ["b"]}}
                    }}}}
                }),
            ),
            (
                "inside an anyOf arm",
                json!({
                    "type": "object",
                    "properties": {"v": {"anyOf": [
                        {"type": "string"},
                        {"type": "object", "dependentSchemas": {"a": {}}}
                    ]}}
                }),
            ),
            (
                "under items",
                json!({
                    "type": "object",
                    "properties": {"v": {"type": "array", "items": {
                        "type": "object",
                        "dependentRequired": {"a": ["b"]}
                    }}}
                }),
            ),
            // Beside a root `$ref` the dependent keyword is what is reported,
            // not the root-reference rule: the guard runs before any other
            // candidate pass, so the diagnosis does not depend on where in
            // the document the keyword sits.
            (
                "beside a root $ref",
                json!({
                    "$ref": "#/$defs/X",
                    "dependentSchemas": {"a": {"required": ["b"]}},
                    "$defs": {"X": {"type": "object", "properties": {"a": {"type": "string"}}}}
                }),
            ),
        ] {
            let mut schema = node.clone();
            let error = sanitize_for_kimi_parameters(&mut schema)
                .expect_err(&format!("{label}: dependent keywords are unsupported"));
            assert_eq!(
                error,
                KimiParameterSchemaError::UnsupportedKeyword,
                "{label}"
            );
            assert_eq!(
                schema, node,
                "{label}: a rejected candidate leaves the input untouched"
            );
        }
    }

    #[test]
    fn kimi_lane_reads_neither_instance_data_nor_names_as_dependent_keywords() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "dependentRequired": {"type": "string", "default": "x"},
                "dependentSchemas": {"type": "string"},
                "payload": {"type": "object", "default": {
                    "dependentRequired": {"a": ["b"]},
                    "dependentSchemas": {"x": {}}
                }},
                "tag": {"type": "string", "enum": ["dependentRequired", "dependentSchemas"]}
            }
        });
        sanitize_for_kimi_parameters(&mut schema)
            .expect("literals and property names are not keyword occurrences");
        assert_eq!(
            schema["properties"]["payload"]["default"],
            json!({"dependentRequired": {"a": ["b"]}, "dependentSchemas": {"x": {}}})
        );
    }

    // Round-9 review P2-9: walle's `validateNoSlashInKeys` walks every dict
    // and list inside a `$defs` entry, literal instance data included; the
    // local check looked only at the entry's own name.
    #[test]
    fn mfjs_defs_entries_reject_slash_keys_at_every_depth() {
        for definition in [
            json!({"type": "object", "properties": {"text/html": {"type": "string"}}}),
            json!({"type": "object", "properties": {"mime": {
                "type": "string",
                "default": {"text/html": "x"}
            }}}),
            json!({"anyOf": [{"type": "object", "properties": {"a/b": {"type": "string"}}}, {"type": "null"}]}),
        ] {
            let document = json!({
                "type": "object",
                "properties": {"v": {"$ref": "#/$defs/D"}},
                "$defs": {"D": definition}
            });
            let error = validate_mfjs_parameters(&document)
                .expect_err("a slash key inside a definition is not addressable");
            assert_eq!(error, KimiParameterSchemaError::InvalidKeywordValue);
        }
        // The rule is definition-local: outside `$defs` the same key keeps
        // its pre-existing verdict.
        validate_mfjs_parameters(&json!({
            "type": "object",
            "properties": {"text/html": {"type": "string"}}
        }))
        .expect("a slash key outside $defs is unaffected");
    }
}
// NOTE: appended inside the file's existing test module boundary is not
// possible from a script; these two tests live in their own module that
// reaches the private walkers through the public `sanitize` seam.

#[cfg(test)]
mod review_wave_tests {
    use super::{
        BranchAdmission, KimiParameterSchemaError, branch_admission, sanitize,
        sanitize_for_kimi_parameters, sanitize_for_responses, sanitize_for_strict,
        strict_schema_supported, strip_annotation_keywords,
    };
    use serde_json::{Value, json};

    #[test]
    fn nullable_false_parent_declines_the_null_branch_collapse() {
        // Review 6061318874: an explicit `nullable: false` parent intersected
        // with a surviving null branch is unsatisfiable — the collapse must
        // decline (keep the original) instead of widening the parent back to
        // nullable.
        let schema = json!({
            "nullable": false,
            "anyOf": [{"type": "string"}, {"type": "null"}]
        });
        let original = schema.clone();
        let mut worked = schema;
        crate::tools::schema_sanitize::sanitize(&mut worked);
        assert_eq!(
            worked, original,
            "an explicit nullable:false must decline the collapse, not widen"
        );
    }

    /// Whether a sanitized node still admits null under the module's own
    /// reading: the additive `nullable: true` marker, a `null` member of a
    /// type array, or a surviving null arm in a union.
    fn node_admits_null(node: &Value) -> bool {
        let Some(obj) = node.as_object() else {
            return false;
        };
        let by_marker = obj.get("nullable") == Some(&Value::Bool(true));
        let by_type = match obj.get("type") {
            Some(Value::String(name)) => name == "null",
            Some(Value::Array(names)) => names.iter().any(|n| n.as_str() == Some("null")),
            _ => false,
        };
        let by_union = ["anyOf", "oneOf"].iter().any(|key| {
            obj.get(*key)
                .and_then(Value::as_array)
                .is_some_and(|branches| branches.iter().any(node_admits_null))
        });
        by_marker || by_type || by_union
    }

    #[test]
    fn nullable_parent_keeps_null_admission_through_the_union_collapse() {
        // Round-19 review: a parent that declares `nullable: true` admits
        // null — the marker is the module's own ADDITIVE spelling (the kimi
        // lane reifies `{"type": T, "nullable": true}` back into
        // `anyOf: [{...}, {"type": "null"}]`), so the union's null arm is not
        // redundant there. Head shipped `{"minLength": 1, "type": "string"}`
        // where base shipped
        // `{"type": "string", "nullable": true, "minLength": 1}`.
        let shapes = [
            json!({
                "type": "string",
                "nullable": true,
                "anyOf": [{"type": "string", "minLength": 1}, {"type": "null"}]
            }),
            json!({
                "type": "string",
                "nullable": true,
                "anyOf": [{"type": "string", "enum": ["a", "b"]}, {"type": "null"}]
            }),
            json!({
                "type": "object",
                "nullable": true,
                "properties": {"p": {"type": "string"}},
                "anyOf": [{"type": "object", "required": ["p"]}, {"type": "null"}]
            }),
        ];
        for shape in shapes {
            let mut worked = shape.clone();
            sanitize(&mut worked);
            assert!(
                node_admits_null(&worked),
                "a parent that admits null must keep admitting it: {worked}"
            );
        }
    }

    #[test]
    fn type_array_parent_carrying_null_keeps_null_admission() {
        // The same rule for the OpenAPI 3.1 spelling: a `null` member of the
        // parent type array co-admits null, so the collapse must not narrow.
        let mut schema = json!({
            "type": ["string", "null"],
            "anyOf": [{"type": "string", "minLength": 1}, {"type": "null"}]
        });
        sanitize(&mut schema);
        assert!(
            node_admits_null(&schema),
            "a null-carrying type array must keep admitting null: {schema}"
        );
    }

    #[test]
    fn null_excluding_parent_still_drops_the_null_arm() {
        // Unchanged behavior: a parent that provably excludes null keeps the
        // exact intersection, which is the non-null schema alone.
        let mut schema = json!({
            "type": "string",
            "minLength": 2,
            "anyOf": [{"type": "string", "maxLength": 4}, {"type": "null"}]
        });
        sanitize(&mut schema);
        assert_eq!(schema["type"], "string");
        assert_eq!(schema["minLength"], 2);
        assert_eq!(schema["maxLength"], 4);
        assert!(schema.get("nullable").is_none(), "{schema}");
        assert!(schema.get("anyOf").is_none(), "{schema}");
    }

    #[test]
    fn null_excluding_parent_declines_when_the_surviving_branch_admits_null() {
        // The surviving branch's own `nullable: true` is an admission the
        // parent cannot prove dead: decline (keeping the union and its null
        // arm) instead of shipping a narrowed contract.
        let schema = json!({
            "type": "string",
            "anyOf": [{"type": "string", "nullable": true}, {"type": "null"}]
        });
        let mut worked = schema.clone();
        sanitize(&mut worked);
        assert_eq!(
            worked, schema,
            "the collapse must decline, preserving the original union"
        );
        assert!(node_admits_null(&worked));
    }

    #[test]
    fn enum_distribution_declines_on_a_malformed_branch_enum() {
        // Round-19 review: a branch `enum` that is not an array is a
        // malformed node `validate_mfjs_parameters` rejects wholesale.
        // Reading it as "this branch declares no pin" let the distribution
        // OVERWRITE it with the distributed subset — a fail-open rewrite that
        // turned a rejected document into a shipped, fabricated enum.
        for malformed in [json!("a"), json!(42)] {
            let mut schema = json!({
                "type": "object",
                "properties": {
                    "p": {
                        "anyOf": [
                            {"type": "string", "enum": malformed.clone()},
                            {"type": "integer"}
                        ],
                        "enum": ["a", "b"]
                    }
                },
                "required": ["p"]
            });
            let err = sanitize_for_kimi_parameters(&mut schema).expect_err(
                "a malformed branch enum must refuse the tool, not ship a rewritten enum",
            );
            assert!(
                matches!(err, KimiParameterSchemaError::InvalidKeywordValue),
                "unexpected verdict for {malformed}: {err:?}"
            );
        }
    }

    #[test]
    fn enum_intersection_work_is_capped_and_declines_instead_of_hanging() {
        // Review 6061318874: the enum intersection is O(outer × inner) per
        // collision. Beyond MFJS_MAX_MERGE_WORK comparisons the merge must
        // decline (preserving the union) in bounded time rather than spin.
        let build_enum = |start: u64, count: u64| -> Value {
            Value::Array((start..start + count).map(Value::from).collect())
        };
        let schema = json!({
            "type": "integer",
            "enum": build_enum(0, 30_000),
            "anyOf": [{"type": "integer", "enum": build_enum(30_000, 30_000)}]
        });
        let mut worked = schema.clone();
        crate::tools::schema_sanitize::sanitize(&mut worked);
        assert_eq!(
            worked, schema,
            "the over-budget merge must decline, preserving the original union"
        );
    }

    #[test]
    fn enum_intersection_merge_completes_under_the_cap_and_declines_at_it() {
        // The decline pinned by
        // `enum_intersection_work_is_capped_and_declines_instead_of_hanging`
        // fires for any cap value: the disjoint enums there also decline on
        // the empty intersection, and with no cap at all the bounded scan
        // still ends in the same decline. This test pins the cap VALUE. The
        // control performs 50 × 100 candidate comparisons and must COMPLETE
        // into the exact five-value intersection; the band case performs
        // ≈500 × 1000 = 500k comparisons — over the 100_000 cap and under
        // 100_000_000 — so loosening the cap past 500k would complete the
        // band merge and flip this assertion. The five shared values sit at
        // the END of the inner enum so the per-candidate match short-circuit
        // cannot undercut the O(outer × inner) accounting: every outer
        // candidate scans essentially the whole inner enum either way.
        let build_enum = |start: u64, count: u64| -> Value {
            Value::Array((start..start + count).map(Value::from).collect())
        };
        let enum_with_shared_tail =
            |filler_start: u64, filler_count: u64, shared_start: u64, shared_count: u64| -> Value {
                let mut values: Vec<Value> = (filler_start..filler_start + filler_count)
                    .map(Value::from)
                    .collect();
                values.extend((shared_start..shared_start + shared_count).map(Value::from));
                Value::Array(values)
            };

        // Control: well under the cap — the merge must complete.
        let mut worked = json!({
            "type": "integer",
            "enum": build_enum(0, 50),
            "anyOf": [{
                "type": "integer",
                "enum": enum_with_shared_tail(1_000, 95, 45, 5)
            }]
        });
        crate::tools::schema_sanitize::sanitize(&mut worked);
        assert_eq!(
            worked,
            json!({"type": "integer", "enum": build_enum(45, 5)}),
            "under the merge-work cap the exact intersection must complete"
        );

        // Band: ≈500k comparisons — over the real cap, under any loosened
        // value a mutation would introduce — so the merge must decline and
        // the ORIGINAL union must be preserved verbatim.
        let band = json!({
            "type": "integer",
            "enum": build_enum(0, 500),
            "anyOf": [{
                "type": "integer",
                "enum": enum_with_shared_tail(1_000, 995, 495, 5)
            }]
        });
        let mut worked = band.clone();
        crate::tools::schema_sanitize::sanitize(&mut worked);
        assert_eq!(
            worked, band,
            "≈500k comparisons exceed the 100_000 merge-work cap: the merge \
             must decline and preserve the original union, not collapse it \
             to the five shared values"
        );
    }

    #[test]
    fn enum_merge_work_is_charged_by_comparison_cost_not_pair_count() {
        // Round-6 review: each charged pair comparison recursively walks
        // both operands, so pricing the cap at one unit per pair let ~100k
        // pairs of compound members cost ~10^10 element visits on the
        // byte-uncapped registry lane. The cap is now charged by the
        // operands' serialized size. The discriminating fixture shares one
        // large compound member between the two enum sides, so the pair
        // comparison SHORT-CIRCUITS on equality and a merge under pair-count
        // pricing would complete onto the intersection — while size charging
        // trips the cap mid-loop and declines, preserving the original
        // union. The final assertion is observable only in the declined
        // world, which is what makes this pin bite for the pricing mutation
        // (a pair-count revert fails it).
        let shared = {
            let mut fields = serde_json::Map::new();
            for index in 0..800 {
                fields.insert(
                    format!("field-{index:04}"),
                    Value::String(format!("shared-payload-{index:04}-value-long-suffix")),
                );
            }
            fields.insert("tail".into(), Value::String("shared-tail".to_string()));
            Value::Object(fields)
        };
        let differing_outer = {
            let mut fields = shared.as_object().expect("shared is an object").clone();
            fields.insert("tail".into(), Value::String("outer-a-tail".to_string()));
            Value::Object(fields)
        };
        let differing_inner = {
            let mut fields = shared.as_object().expect("shared is an object").clone();
            fields.insert("tail".into(), Value::String("inner-b-tail".to_string()));
            Value::Object(fields)
        };
        // ~43 KB per operand: the merge attempt charges (shared,shared),
        // then (outer-a,shared), then (outer-a,inner-b) — the third charge
        // crosses the 100_000 cap before its comparison runs, so the merge
        // declines even though its intersection would have been the shared
        // member.
        let compound = json!({
            "type": "object",
            "enum": [shared.clone(), differing_outer],
            "anyOf": [{"type": "object", "enum": [shared, differing_inner]}]
        });
        let mut worked = compound.clone();
        crate::tools::schema_sanitize::sanitize(&mut worked);
        assert_eq!(
            worked["enum"], compound["enum"],
            "size charging must decline this merge: three ~36KB-sized pair charges exhaust the 100_000 cap before the third comparison runs, so the original union survives verbatim — pair-count pricing (1 per pair) would complete the merge and collapse the enum onto the shared member, flipping this assertion"
        );
        assert_eq!(
            worked["anyOf"][0]["enum"], compound["anyOf"][0]["enum"],
            "the inner enum must equally survive the declined merge verbatim"
        );

        // Control: the same pair count with tiny members — the pair loop
        // completes (declining only on the empty intersection), so the
        // collapse behaves exactly as it did before the size-charging.
        let small = json!({
            "type": "string",
            "enum": ["outer-a", "outer-b", "outer-c"],
            "anyOf": [{"type": "string", "enum": ["inner-a", "inner-b", "inner-c"]}]
        });
        let mut worked = small.clone();
        crate::tools::schema_sanitize::sanitize(&mut worked);
        assert_eq!(
            worked, small,
            "9 tiny pairs stay under the cap: the merge must decline only \
             on the empty intersection, preserving the union — both \
             spellings differ, so the union form survives identically"
        );
    }

    #[test]
    fn contradictory_parent_union_reports_the_conflict_instead_of_a_resource_limit() {
        // A parent `type` that provably excludes every `anyOf` branch is a
        // schema contradiction. The reconciliation used to leave the emptied
        // union behind for MFJS validation to trip over, surfacing as the
        // misleading `ResourceLimitExceeded` (or a root-shape error); the
        // fail-closed outcome must carry the precise diagnosis instead.
        let expect_contradiction = |schema: &Value, label: &str| {
            let mut candidate = schema.clone();
            let error = crate::tools::schema_sanitize::sanitize_for_kimi_parameters(&mut candidate)
                .expect_err("a parent type excluding every anyOf branch must be rejected");
            assert_eq!(
                error,
                crate::tools::schema_sanitize::KimiParameterSchemaError::ContradictoryParentUnion,
                "{label}: the rejection must name the parent/branch contradiction"
            );
            assert!(
                error.to_string().contains("contradictory union branch"),
                "{label}: the message must name the conflict, got: {error}"
            );
        };
        // The review's shape: the contradiction sits on a property, so the
        // emptied union used to surface at validation as
        // `ResourceLimitExceeded`.
        expect_contradiction(
            &json!({
                "type": "object",
                "properties": {
                    "victim": {
                        "type": "object",
                        "anyOf": [{"type": "string"}, {"type": "integer"}]
                    }
                }
            }),
            "property-level contradiction",
        );
        // The same contradiction at the root.
        expect_contradiction(
            &json!({
                "type": "object",
                "anyOf": [{"type": "string"}, {"type": "integer"}]
            }),
            "root-level contradiction",
        );
        // And inside a branch: the effective parent type flows through the
        // outer branch and conflicts with every nested branch.
        expect_contradiction(
            &json!({
                "type": "object",
                "properties": {
                    "victim": {
                        "type": "object",
                        "anyOf": [{
                            "type": "object",
                            "anyOf": [{"type": "string"}, {"type": "integer"}]
                        }]
                    }
                }
            }),
            "branch-nested contradiction",
        );
    }

    // === Round-10 review: property names vs keyword skips and the
    // distribution holes ===

    /// The production Moonshot strict pipeline (same shape as
    /// `r7_instance_data_pins::strict_lane`).
    fn strict_lane(mut schema: Value) -> Result<Value, KimiParameterSchemaError> {
        sanitize(&mut schema);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);
        sanitize_for_kimi_parameters(&mut schema).map(|()| schema)
    }

    fn strict_subset_lane(schema: &mut Value) {
        sanitize_for_strict(schema);
    }

    #[test]
    fn strict_subset_enforces_a_property_named_default() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "default": {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            },
            "required": ["default"]
        });
        strict_subset_lane(&mut schema);
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "default": {
                        "type": "object",
                        "properties": {"x": {"type": "string"}},
                        "required": ["x"],
                        "additionalProperties": false
                    }
                },
                "required": ["default"],
                "additionalProperties": false
            }),
            "a property named `default` must receive the strict subset its schema owes the wire contract"
        );
    }

    #[test]
    fn strict_gate_refuses_a_property_named_default_carrying_composition() {
        let schema = json!({
            "type": "object",
            "properties": {
                "default": {
                    "oneOf": [{"type": "string"}, {"type": "integer"}]
                }
            },
            "required": ["default"]
        });
        assert!(
            !strict_schema_supported(&schema),
            "a `oneOf` under a property named `default` is composition at a \
             schema position and must fail the strict gate instead of \
             shipping inside strict:true"
        );
        // The plain nested object stays supported.
        let plain = json!({
            "type": "object",
            "properties": {
                "default": {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            },
            "required": ["default"]
        });
        assert!(strict_schema_supported(&plain));
    }

    #[test]
    fn strict_gate_refuses_draft07_dependencies_in_either_form() {
        for schema in [
            json!({
                "type": "object",
                "properties": {"p": {"type": "string"}},
                "required": ["p"],
                "dependencies": {"default": {"oneOf": [{"type": "object"}, {"type": "string"}]}}
            }),
            json!({
                "type": "object",
                "properties": {"p": {"type": "string"}},
                "required": ["p"],
                "dependencies": {"p": ["q"]}
            }),
        ] {
            assert!(!strict_schema_supported(&schema));
        }
    }

    #[test]
    fn strict_subset_leaves_dependencies_out_by_failing_closed() {
        let schema = json!({
            "type": "object",
            "properties": {
                "p": {"type": "object", "properties": {"x": {"type": "string"}}}
            },
            "required": ["p"],
            "dependencies": {
                "default": {"type": "object", "properties": {"q": {"type": "string"}}}
            }
        });
        let mut worked = schema.clone();
        strict_subset_lane(&mut worked);
        assert_eq!(
            worked, schema,
            "dependencies fail closed verbatim instead of being stripped or half-shaped"
        );
    }

    #[test]
    fn strict_subset_enforces_a_defs_entry_named_default() {
        let mut schema = json!({
            "type": "object",
            "properties": {"d": {"$ref": "#/$defs/default"}},
            "required": ["d"],
            "$defs": {
                "default": {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            }
        });
        strict_subset_lane(&mut schema);
        let entry = schema
            .get("$def")
            .and_then(|defs| defs.get("default"))
            .expect("a $def entry named `default` stays in place");
        assert_eq!(
            entry.get("required"),
            Some(&json!(["x"])),
            "the $def entry named `default` is a schema and must receive \
             the strict subset"
        );
        assert_eq!(entry.get("additionalProperties"), Some(&Value::Bool(false)));
    }

    #[test]
    fn strict_subset_keeps_the_properties_map_a_map() {
        // A property literally named `patternProperties` must survive as a
        // field (the old generic recursion deleted it from the map and
        // injected `required`/`additionalProperties` into the map itself).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "patternProperties": {"type": "string"},
                "properties": {"type": "string"}
            },
            "required": ["patternProperties", "properties"]
        });
        strict_subset_lane(&mut schema);
        let properties = schema
            .get("properties")
            .and_then(Value::as_object)
            .expect("properties stays a name map");
        assert!(
            properties.contains_key("patternProperties"),
            "a property named `patternProperties` is a field name, not the \
             keyword"
        );
        assert!(
            properties.contains_key("properties"),
            "a property named `properties` is a field name, not the keyword"
        );
        assert!(
            properties.get("required").is_none()
                && properties.get("additionalProperties").is_none(),
            "the name map must not be mistaken for an object schema"
        );
    }

    // Round-11 review: `strip_annotation_keywords` and the union-defect walk
    // omitted `definitions` from their name-map arms, so on the xAI
    // rehearsal clone a draft-07 `definitions` ENTRY named `title` was
    // deleted as if the key were the annotation keyword — the reference
    // target vanished from the decision copy and `oneof_semantic_defect`
    // judged a mangled tree. The entry is a schema; its name is a field
    // name.
    #[test]
    fn annotation_strip_keeps_a_definitions_entry_named_title() {
        let mut schema = json!({
            "type": "object",
            "properties": {"w": {"$ref": "#/definitions/widget"}},
            "definitions": {
                "title": {"type": "string"},
                "widget": {
                    "type": "object",
                    "properties": {"q": {"type": "string"}},
                    "title": "inner"
                }
            }
        });
        strip_annotation_keywords(&mut schema);
        let definitions = schema
            .get("definitions")
            .and_then(Value::as_object)
            .expect("definitions stays in place");
        assert!(
            definitions.contains_key("title"),
            "a definitions ENTRY named `title` is a schema reference target, \
             not the annotation keyword"
        );
        assert!(
            definitions.contains_key("widget"),
            "the referenced entry stays"
        );
        // The annotation INSIDE the entry is still stripped correctly.
        assert!(
            definitions
                .get("widget")
                .and_then(|w| w.get("title"))
                .is_none(),
            "the keyword position loses its annotation as before"
        );
        assert!(
            schema["definitions"]["title"].get("type").is_some(),
            "the entry's own schema survives untouched"
        );
    }

    // Round-10 P2-1 third walk: dependent keywords under a property named
    // `default` were no longer stripped on the Responses/xAI lanes and the
    // disclosure note was dropped.
    #[test]
    fn responses_lane_strips_dependent_keywords_under_a_property_named_default() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "default": {
                    "type": "object",
                    "properties": {"id": {"type": "string"}},
                    "dependentRequired": {"id": ["id"]}
                }
            },
            "required": ["default"]
        });
        let note = sanitize_for_responses(&mut schema);
        assert!(
            note.is_some(),
            "the provider cannot express the conditional requirement, so the \
             disclosure note must survive"
        );
        let property = &schema["properties"]["default"];
        assert!(
            property.get("dependentRequired").is_none(),
            "the dependent keyword under the property named `default` must be \
             stripped like any other"
        );
        // And a property literally NAMED `dependentRequired` is a field:
        let mut schema = json!({
            "type": "object",
            "properties": {
                "dependentRequired": {"type": "string"}
            },
            "required": ["dependentRequired"]
        });
        sanitize_for_responses(&mut schema);
        assert!(
            schema["properties"].get("dependentRequired").is_some(),
            "a property named `dependentRequired` is a field name, not the \
             keyword"
        );
    }

    // Round-10 P2-5: `enum` was written onto `{type:"null"}` branches, which
    // the validator rejects (`mfjs_keyword_allowed_for_type` admits `enum`
    // only on string|number|integer) — dropping the tool although the exact
    // distributed form ships.
    #[test]
    fn enum_distribution_keeps_a_null_branch_bare() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "enum": ["a", serde_json::Value::Null]
                }
            },
            "required": ["mode"]
        }))
        .expect("the exact distributed form exists: null branch stays bare");
        assert_eq!(
            wire["properties"]["mode"],
            json!({"anyOf": [{"type": "string", "enum": ["a"]}, {"type": "null"}]}),
            "the null branch admits exactly the null member, so it ships bare"
        );
    }

    #[test]
    fn enum_distribution_drops_a_branch_admitting_nothing_and_keeps_null_bare() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "enum": [serde_json::Value::Null]
                }
            },
            "required": ["mode"]
        }))
        .expect("null is admitted by the null branch alone");
        assert_eq!(
            wire["properties"]["mode"],
            json!({"anyOf": [{"type": "null"}]}),
            "the string branch admits nothing and drops; the null branch \
             ships bare"
        );
    }

    #[test]
    fn enum_distribution_declines_when_only_a_boolean_branch_admits() {
        // `enum` has no carrier on a boolean branch and no other branch
        // admits the value, so no exact wire form exists: the distribution
        // declines and the node-level enum fails the union-sibling whitelist
        // exactly as before the distribution existed.
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "flag": {
                    "anyOf": [{"type": "boolean"}, {"type": "string"}],
                    "enum": [true, "a"]
                }
            },
            "required": ["flag"]
        }))
        .expect_err("boolean-only admission has no exact wire form");
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    /// A node value that NO branch admits was already unsatisfiable under
    /// the original schema (a union requires a live branch beside the node
    /// `enum`), so the exact distributed form drops that value and ships the
    /// admitted subset instead of declining the whole tool. `green` is on
    /// the arm but not on the node, so the arm's subset is `["red"]` alone.
    #[test]
    fn enum_distribution_drops_a_node_value_no_branch_admits() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"enum": ["red", "green"]}, {"type": "number"}],
                    "enum": ["red", "blue", 7]
                }
            },
            "required": ["mode"]
        }))
        .expect("the admitted subset distributes; the unsatisfiable value drops");
        assert_eq!(
            wire["properties"]["mode"],
            json!({"anyOf": [
                {"type": "string", "enum": ["red"]},
                {"type": "number", "enum": [7]}
            ]}),
            "blue admits nowhere and was never producible; `red` and `7` ship \
             exactly as the original intersection"
        );
    }

    /// The conservative anchor for the same rule: when EVERY node value
    /// admits nowhere, the schema admits no instance at all and no MFJS
    /// wire form expresses "never valid" — the decline stays.
    #[test]
    fn enum_distribution_still_declines_when_every_node_value_is_dead() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"type": "number"}],
                    "enum": ["red", "blue"]
                }
            },
            "required": ["mode"]
        }))
        .expect_err("all-dead node values have no exact wire form");
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    // Round-10 P2-6: type-less `enum` never gained a type although the
    // `const` path infers one — Pydantic v2 emits untyped enums for plain
    // Python Enums.
    #[test]
    fn typeless_enum_arm_gains_its_members_type() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"enum": ["red", "green"]}, {"type": "null"}],
                    "default": "red"
                }
            },
            "required": ["mode"]
        }))
        .expect("the homogeneous enum arm has the exact typed form");
        assert_eq!(
            wire["properties"]["mode"],
            json!({
                "anyOf": [
                    {"type": "string", "enum": ["red", "green"], "default": "red"},
                    {"type": "null"}
                ]
            }),
            "the untyped arm ships typed exactly as the const path does"
        );
    }

    #[test]
    fn typeless_standalone_enum_gains_its_members_type() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {"mode": {"enum": ["a", "b"]}},
            "required": ["mode"]
        }))
        .expect("{enum:[...]} equals {type:string,enum:[...]} exactly");
        assert_eq!(
            wire["properties"]["mode"],
            json!({"type": "string", "enum": ["a", "b"]})
        );
    }

    #[test]
    fn mixed_type_enum_stays_fail_closed() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {"anyOf": [{"enum": ["a", 1]}, {"type": "null"}]}
            },
            "required": ["mode"]
        }))
        .expect_err("mixed members have no single exact type");
        assert_eq!(err, KimiParameterSchemaError::MissingType);
    }

    // Round-10 P2-7: the dead-branch drop mapping existed only in the
    // typed-parent projection; an untyped parent propagated a branch-level
    // contradiction tool-fatally although the exact surviving form ships.
    #[test]
    fn untyped_parent_union_drops_a_dead_branch_and_ships() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "victim": {
                    "anyOf": [
                        {"type": "string", "anyOf": [{"type": "integer"}, {"type": "boolean"}]},
                        {"type": "null"}
                    ]
                }
            },
            "required": ["victim"]
        }))
        .expect("the dead branch drops exactly; the null branch stays live");
        assert_eq!(
            wire["properties"]["victim"],
            json!({"anyOf": [{"type": "null"}]}),
            "the dead branch drops exactly; the surviving bare null union is \
             validator-legal (the shared singleton collapse already ran \
             before the drop)"
        );
    }

    #[test]
    fn untyped_parent_union_drops_a_dead_branch_at_a_later_position() {
        // Round-10 follow-up: the drop bookkeeping must not depend on the
        // dead branch's position — the first revision advanced an iterator
        // inside the retain closure, so a dead branch after position 0 kept
        // itself (a mixed dead list also dropped live siblings). The exact
        // surviving form is `{anyOf:[{type:"null"}]}`.
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "victim": {
                    "anyOf": [
                        {"type": "null"},
                        {"type": "string", "anyOf": [{"type": "integer"}, {"type": "boolean"}]}
                    ]
                }
            },
            "required": ["victim"]
        }))
        .expect("the dead branch at position 1 drops; the null branch stays live");
        assert_eq!(
            wire["properties"]["victim"],
            json!({"anyOf": [{"type": "null"}]})
        );
    }

    #[test]
    fn untyped_parent_union_drops_one_live_and_one_dead_branch_in_order() {
        // Three branches, dead at positions 0 and 2: the surviving middle
        // branch must be exactly what ships, and neither dead sibling may
        // survive.
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "victim": {
                    "anyOf": [
                        {"type": "string", "anyOf": [{"type": "integer"}, {"type": "boolean"}]},
                        {"type": "string"},
                        {"type": "string", "anyOf": [{"type": "integer"}, {"type": "boolean"}]}
                    ]
                }
            },
            "required": ["victim"]
        }))
        .expect("the live middle branch survives the two dead siblings");
        assert_eq!(
            wire["properties"]["victim"],
            json!({"anyOf": [{"type": "string"}]}),
            "the live middle branch survives alone (the shared singleton collapse already ran before the drop, so the surviving bare union ships — validator-legal)"
        );
    }

    #[test]
    fn all_dead_untyped_union_stays_tool_fatal() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "victim": {
                    "anyOf": [
                        {"type": "string", "anyOf": [{"type": "integer"}, {"type": "boolean"}]}
                    ]
                }
            },
            "required": ["victim"]
        }))
        .expect_err(
            "a union whose whole branch set dies keeps the tool-fatal \
                     diagnosis",
        );
        assert_eq!(err, KimiParameterSchemaError::ContradictoryParentUnion);
    }

    /// The dead branch is not always the first one: a contradiction in a
    /// LATER branch must drop exactly that branch while earlier live
    /// siblings survive (this is the shape an index-tracking removal gets
    /// wrong if it consumes its dead list one element per branch instead of
    /// checking membership).
    #[test]
    fn untyped_parent_union_drops_a_later_dead_branch_and_ships() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "victim": {
                    "anyOf": [
                        {"type": "null"},
                        {"type": "string", "anyOf": [{"type": "integer"}, {"type": "boolean"}]},
                        {"type": "string"}
                    ]
                }
            },
            "required": ["victim"]
        }))
        .expect("the middle dead branch drops exactly; siblings 0 and 2 stay live");
        assert_eq!(
            wire["properties"]["victim"],
            json!({"anyOf": [{"type": "null"}, {"type": "string"}]}),
            "only the branch whose own subtree is unsatisfiable drops; the \
             first and last branches ship untouched"
        );
    }

    // Round-10 P3: `{const: null}` has the exact supported spelling
    // `{type:"null"}` — the translation is exact, not a widening.
    #[test]
    fn const_null_translates_to_the_null_type() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {"kind": {"const": serde_json::Value::Null}},
            "required": ["kind"]
        }))
        .expect("null const equals the supported null type exactly");
        assert_eq!(wire["properties"]["kind"], json!({"type": "null"}));
        // A bool const keeps its fail-closed rejection.
        let err = strict_lane(json!({
            "type": "object",
            "properties": {"kind": {"const": true}},
            "required": ["kind"]
        }))
        .expect_err("a boolean const has no exact MFJS spelling");
        assert_eq!(err, KimiParameterSchemaError::UnsupportedConstLiteral);
    }

    // Round-12 review P2: `{const: null}` with a declared type keeps the
    // constraint intersection. `type: "null"` is already exact, a type
    // array admitting null narrows onto the same exact spelling, and any
    // other declared type makes the pair unsatisfiable — which must fail
    // closed instead of silently shipping the bare declared type (the
    // round-12 witness shipped an ordinary object schema admitting `{}`).
    #[test]
    fn typed_null_const_preserves_the_constraint_intersection() {
        // `type: "null"` plus the const agree exactly.
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {"kind": {"type": "null", "const": serde_json::Value::Null}},
            "required": ["kind"]
        }))
        .expect("null type and null const agree exactly");
        assert_eq!(wire["properties"]["kind"], json!({"type": "null"}));
        // Any other declared type: unsatisfiable, fail closed. The
        // object-shaped and string-shaped witnesses both lose their
        // impossible null constraint if the const is dropped.
        for (declared, why) in [
            (
                "object",
                "an object child under a null const is unsatisfiable",
            ),
            (
                "string",
                "a string child under a null const is unsatisfiable",
            ),
        ] {
            let mut typed = json!({
                "type": "object",
                "properties": {"kind": {"type": declared, "const": serde_json::Value::Null}},
                "required": ["kind"]
            });
            let err = sanitize_for_kimi_parameters(&mut typed).unwrap_err();
            assert_eq!(
                err,
                KimiParameterSchemaError::UnsupportedConstLiteral,
                "{why}: {err:?}"
            );
        }
        // A type array admitting null narrows onto the exact spelling
        // (the array survives the entry point into this pass).
        let mut admitting = json!({
            "type": "object",
            "properties": {"kind": {"type": ["string", "null"], "const": serde_json::Value::Null}},
            "required": ["kind"]
        });
        sanitize_for_kimi_parameters(&mut admitting)
            .expect("the null member is the only live intersection");
        assert_eq!(admitting["properties"]["kind"], json!({"type": "null"}));
        // And an array without a null member is the same contradiction.
        let mut refusing = json!({
            "type": "object",
            "properties": {"kind": {"type": ["string", "integer"], "const": serde_json::Value::Null}},
            "required": ["kind"]
        });
        let err = sanitize_for_kimi_parameters(&mut refusing).unwrap_err();
        assert_eq!(err, KimiParameterSchemaError::UnsupportedConstLiteral);
    }

    // Round-13 review: the enum distribution's admission predicate read
    // "cannot prove admission" (`$ref`, nested composition, bare `true`) as
    // "provably excludes" and dropped such branches — and any node value
    // only they admitted — shipping a silently narrowed contract past a
    // green validator, against this helper's own documented contract. The
    // decline below is that contract: the node `enum` stays and fails the
    // union-sibling whitelist.
    #[test]
    fn enum_distribution_declines_when_a_ref_branch_cannot_prove_admission() {
        // An UNINLINABLE reference keeps the branch locally undecidable: the
        // distribution must decline instead of dropping the branch and the
        // value only it admits. (A resolvable `#/$defs/...` branch is
        // inlined first — round-14 review — so its admission is provable
        // and the exact distributed form ships; the decline contract here
        // covers every spelling the inline pass leaves untouched.)
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [{"$ref": "https://schemas.example.com/mode"}, {"type": "string"}],
                    "enum": ["fast", 5]
                }
            },
            "required": ["v"]
        }))
        .expect_err(
            "an unresolvable $ref branch has locally undecidable admission: the \
                     distribution must decline instead of dropping the \
                     branch and the value only it admits",
        );
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn enum_distribution_declines_when_a_value_is_admitted_only_by_an_unproven_branch() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [{"type": "string"}, {"$ref": "https://schemas.example.com/mode"}],
                    "enum": ["fast", 5]
                }
            },
            "required": ["v"]
        }))
        .expect_err(
            "5 is admitted only by the unproven branch; dropping it \
                     would narrow the contract silently",
        );
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn enum_distribution_declines_on_a_nested_composition_branch() {
        // A single-branch nested union would already have been collapsed by
        // the shared canonicalizer, so the nested composition that reaches
        // this pass is a multi-branch one.
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [
                        {"anyOf": [{"type": "number"}, {"type": "boolean"}]},
                        {"type": "string"}
                    ],
                    "enum": ["fast", 5]
                }
            },
            "required": ["v"]
        }))
        .expect_err("a nested anyOf branch cannot prove admission either");
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn enum_distribution_declines_on_an_undecidable_pin_member() {
        // Round-15 review: the pin arm used `schema_value_equal`, whose
        // unknown-as-different fallback read equality beyond ±2^53 as
        // "different" — dropping a provably-live value and its sole
        // admitting branch and shipping a narrowed contract past a green
        // validator. 9007199254740994 is 2^53+2, f64-exact but outside the
        // decidable window, so the two spellings are one JSON number whose
        // comparison is `None`. The documented answer is the same decline
        // the unproven arms take: node `enum` stays, whitelist rejects.
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "v": {
                    "anyOf": [
                        {"type": "string"},
                        {"type": "integer", "enum": [9007199254740994i64]}
                    ],
                    "enum": ["a", 9007199254740994.0]
                }
            },
            "required": ["v"]
        }))
        .expect_err(
            "9007199254740994.0 equals the pinned integer outside the \
                     decidable window; the distribution must decline, not \
                     silently narrow",
        );
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn pin_arm_escalates_undecidable_equality_to_unproven() {
        // Unit-level: the pin arm's member test and const test route
        // through the three-state comparison, so an undecidable number is
        // Unproven (decline), never a proven exclusion. Decidable values
        // keep their verdicts.
        let branch = json!({"type": "integer", "enum": [9007199254740994i64]});
        assert_eq!(
            branch_admission(&branch, &json!(9007199254740994.0)),
            BranchAdmission::Unproven,
            "equality beyond ±2^53 is undecidable; guessing \"different\" \
             narrowed the contract silently"
        );
        let const_branch = json!({"const": 9007199254740994i64});
        assert_eq!(
            branch_admission(&const_branch, &json!(9007199254740994.0)),
            BranchAdmission::Unproven,
            "the const arm follows the same three-state rule"
        );
        // Decidable values keep the proven verdicts.
        let small = json!({"type": "integer", "enum": [5]});
        assert_eq!(
            branch_admission(&small, &json!(5.0)),
            BranchAdmission::Admits,
            "int/float spellings inside the window are proven equal"
        );
        assert_eq!(
            branch_admission(&small, &json!(6)),
            BranchAdmission::Excludes,
            "a proven-different member still excludes"
        );
    }

    #[test]
    fn root_type_array_singleton_lands_exactly() {
        let schema = json!({
            "type": ["object"],
            "properties": {"x": {"type": "string"}},
            "required": ["x"]
        });
        let landed =
            strict_lane(schema).expect("the singleton object array is the plain object root");
        assert_eq!(landed["type"], json!("object"));
    }

    #[test]
    fn root_type_array_object_null_lands_exactly() {
        let schema = json!({
            "type": ["object", "null"],
            "properties": {"x": {"type": "string"}},
            "required": ["x"]
        });
        let landed = strict_lane(schema).expect(
            "the null member is dead at the root (wire arguments are \
             objects), so the plain object form is the exact landing",
        );
        assert_eq!(landed["type"], json!("object"));
        assert!(
            landed.get("nullable").is_none(),
            "the root nullable marker drops exactly, like the root nullable arm"
        );
    }

    #[test]
    fn nullable_type_array_properties_and_items_project_onto_matching_branches() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": ["object", "null"],
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                },
                "tags": {
                    "type": ["array", "null"],
                    "items": {"type": "string"}
                }
            },
            "required": ["config", "tags"]
        }))
        .expect("nullable object/array properties must ship with their type-specific siblings");
        assert_eq!(
            wire["properties"]["config"],
            json!({
                "anyOf": [
                    {"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"]},
                    {"type": "null"}
                ]
            })
        );
        assert_eq!(
            wire["properties"]["tags"],
            json!({
                "anyOf": [
                    {"type": "array", "items": {"type": "string"}},
                    {"type": "null"}
                ]
            })
        );
    }

    #[test]
    fn nullable_type_array_inapplicable_sibling_still_fails_closed() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": ["object", "null"],
                    "properties": {"x": {"type": "string"}},
                    "minLength": 1
                }
            }
        }))
        .expect_err("a keyword matching no surviving branch must keep the fail-closed verdict");
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn nullable_type_array_reversed_order_preserves_first_seen_branch_order() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": ["null", "object"],
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"],
                    "additionalProperties": false
                }
            }
        }))
        .expect("reversed type-array order must ship with the same projection");
        assert_eq!(
            wire["properties"]["config"],
            json!({
                "anyOf": [
                    {"type": "null"},
                    {
                        "type": "object",
                        "properties": {"x": {"type": "string"}},
                        "required": ["x"],
                        "additionalProperties": false
                    }
                ]
            })
        );
    }

    #[test]
    fn nullable_type_array_multi_branch_projects_each_keyword_to_its_type() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "value": {
                    "type": ["object", "array"],
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"],
                    "items": {"type": "string"}
                }
            }
        }))
        .expect("an object/array union projects object keywords to the object branch and items to the array branch");
        assert_eq!(
            wire["properties"]["value"],
            json!({
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {"x": {"type": "string"}},
                        "required": ["x"]
                    },
                    {"type": "array", "items": {"type": "string"}}
                ]
            })
        );
    }

    #[test]
    fn nullable_type_array_additional_properties_projects_onto_the_object_branch() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": ["object", "null"],
                    "additionalProperties": false
                }
            }
        }))
        .expect(
            "additionalProperties is an MFJS object keyword and projects onto the object branch",
        );
        assert_eq!(
            wire["properties"]["config"],
            json!({
                "anyOf": [
                    {"type": "object", "additionalProperties": false},
                    {"type": "null"}
                ]
            })
        );
    }

    #[test]
    fn nullable_type_array_unsupported_scalar_keyword_keeps_base_error_variant() {
        let scalar = strict_lane(json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": ["string", "null"],
                    "minLength": 1
                }
            }
        }))
        .expect_err("minLength is not MFJS-supported on a string branch and must stay fail-closed");
        assert_eq!(scalar, KimiParameterSchemaError::InvalidKeywordValue);

        let object = strict_lane(json!({
            "type": "object",
            "properties": {
                "config": {
                    "type": ["object", "null"],
                    "minProperties": 1
                }
            }
        }))
        .expect_err(
            "minProperties is not MFJS-supported on an object branch and must stay fail-closed",
        );
        assert_eq!(object, KimiParameterSchemaError::InvalidKeywordValue);
    }

    #[test]
    fn nullable_type_array_duplicate_members_do_not_amplify_branches() {
        let mut types = vec![json!("object"); 550];
        types.push(json!("null"));
        let properties: serde_json::Map<String, Value> = (0..512)
            .map(|index| (format!("field_{index}"), json!({"type": "string"})))
            .collect();
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "payload": {
                    "type": types,
                    "properties": properties
                }
            }
        }))
        .expect("550 duplicate object members collapse to the two-member set");
        let payload = &wire["properties"]["payload"];
        let branches = payload["anyOf"]
            .as_array()
            .expect("the deduplicated type array expands to anyOf branches");
        assert_eq!(
            branches.len(),
            2,
            "duplicate type members must not amplify branches"
        );
        assert_eq!(
            branches[0]["type"],
            json!("object"),
            "first-seen order is preserved"
        );
        assert_eq!(
            branches[0]["properties"].as_object().map(|map| map.len()),
            Some(512),
            "the large properties payload is cloned only onto the single matching branch"
        );
        assert_eq!(branches[1], json!({"type": "null"}));
    }

    #[test]
    fn nullable_type_array_three_members_route_keywords_per_type() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "value": {
                    "type": ["object", "array", "null"],
                    "properties": {"x": {"type": "string"}},
                    "items": {"type": "string"}
                }
            }
        }))
        .expect("a three-member type array projects each keyword to its own surviving branch");
        assert_eq!(
            wire["properties"]["value"],
            json!({
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {"x": {"type": "string"}}
                    },
                    {"type": "array", "items": {"type": "string"}},
                    {"type": "null"}
                ]
            })
        );
    }

    #[test]
    fn nullable_type_array_nested_inside_projected_properties_reenters_the_expansion() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "outer": {
                    "type": ["object", "null"],
                    "properties": {
                        "inner": {
                            "type": ["array", "null"],
                            "items": {"type": "string"}
                        }
                    }
                }
            }
        }))
        .expect("a nullable union nested inside a projected properties value expands the same way");
        assert_eq!(
            wire["properties"]["outer"],
            json!({
                "anyOf": [
                    {
                        "type": "object",
                        "properties": {
                            "inner": {
                                "anyOf": [
                                    {"type": "array", "items": {"type": "string"}},
                                    {"type": "null"}
                                ]
                            }
                        }
                    },
                    {"type": "null"}
                ]
            })
        );
    }

    #[test]
    fn root_type_array_with_a_live_extra_member_fails_closed() {
        let err = strict_lane(json!({
            "type": ["object", "string"],
            "properties": {"x": {"type": "string"}}
        }))
        .expect_err("a root admitting non-object instances has no exact MFJS landing");
        assert_eq!(err, KimiParameterSchemaError::RootMustBeObject);
    }

    #[test]
    fn const_beside_a_null_array_type_picks_the_exact_member() {
        let schema = json!({
            "type": "object",
            "properties": {"mode": {"type": ["string", "null"], "const": "fast"}},
            "required": ["mode"]
        });
        let landed = strict_lane(schema).expect(
            "the const binds the instance to its own value, so the null \
             type member is dead and the typed enum landing is exact",
        );
        assert_eq!(
            landed["properties"]["mode"],
            json!({"type": "string", "enum": ["fast"]}),
            "shipping the array beside the enum failed the validator \
             although this exact form exists"
        );
    }

    // Round-13 review: a `{const: null}` branch is the exact null carrier
    // under a different spelling — it admits the null member and nothing
    // else, and its own const arm stamps `{type: "null"}` in the normalize
    // pass. Writing `enum: [null]` beside it was validator-rejected
    // although the bare branch is the exact distributed form.
    #[test]
    fn enum_distribution_writes_a_const_null_branch_bare() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [{"const": null}, {"type": "string"}],
                    "enum": [null, "a"]
                }
            },
            "required": ["mode"]
        }))
        .expect(
            "the const-null branch stays bare; the exact distributed \
                 form ships",
        );
        assert_eq!(
            wire["properties"]["mode"],
            json!({"anyOf": [
                {"type": "null"},
                {"type": "string", "enum": ["a"]}
            ]}),
            "the const:null branch ships as the exact null-type carrier \
             instead of carrying a validator-rejected enum:[null]"
        );
    }

    // Round-13 review: a pin arm admits only members its declared type also
    // admits — `{type:"string", enum:["fast", null]}` genuinely excludes
    // null, so treating null as admitted wrote a validator-rejected enum
    // although dropping it here is the exact intersection.
    #[test]
    fn enum_distribution_drops_branch_members_the_declared_type_excludes() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {
                    "anyOf": [
                        {"type": "string", "enum": ["fast", null]},
                        {"type": "null"}
                    ],
                    "enum": ["fast", null]
                }
            },
            "required": ["mode"]
        }))
        .expect(
            "the string branch excludes null by its declared type; \
                 null rides the null branch exactly",
        );
        assert_eq!(
            wire["properties"]["mode"],
            json!({"anyOf": [
                {"type": "string", "enum": ["fast"]},
                {"type": "null"}
            ]})
        );
    }

    // Round-13 review: an integral member beside a float member has the
    // exact `number` landing (the validator's `number` arm takes both
    // spellings and the `enum` keeps pinning the members); the mixed set
    // used to fail `MissingType` although the typed form was exact.
    #[test]
    fn mixed_numeric_enum_members_stamp_the_exact_number_type() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {"n": {"enum": [5, 6.5]}}
        }))
        .expect("5 and 6.5 are both JSON numbers; number is the exact type");
        assert_eq!(
            wire["properties"]["n"],
            json!({"type": "number", "enum": [5, 6.5]})
        );
    }

    #[test]
    fn enum_distribution_stamps_the_number_type_on_an_untyped_branch() {
        // A type-less branch admits every value, so the node enum must be
        // numeric-only for the untyped arm to gain a homogeneous carrier
        // (a string member would land in its subset with no exact type).
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "n": {"anyOf": [{"type": "string"}, {}], "enum": [5, 6.5]}
            },
            "required": ["n"]
        }))
        .expect(
            "the type-less branch admits 5 and 6.5 and gains the exact \
                 number carrier",
        );
        assert_eq!(
            wire["properties"]["n"],
            json!({"anyOf": [{"type": "number", "enum": [5, 6.5]}]}),
            "the string branch admits no numeric member and drops exactly; \
             the untyped arm stamps number"
        );
    }

    // Round-13 review: a non-type entry inside a `type` array makes the
    // schema itself invalid; the null translation must fail closed like the
    // sibling array-form projection instead of being rescued by the null
    // member.
    #[test]
    fn typed_null_const_fails_closed_on_a_malformed_type_array() {
        for types in [json!(["potato", "null"]), json!(["string", 42])] {
            let err = strict_lane(json!({
                "type": "object",
                "properties": {"kind": {"type": types, "const": null}}
            }))
            .expect_err(
                "a malformed type array is an invalid schema; the \
                         null translation must not narrow onto its null \
                         member",
            );
            assert_eq!(err, KimiParameterSchemaError::UnsupportedConstLiteral);
        }
    }

    // Round-13 review: a co-present `enum` interacts with a null const —
    // an enum containing null is subsumed by the exact `{type:"null"}`
    // landing (keeping it failed the validator's enum/type rule beside
    // null), and an enum without null contradicts the const (the pair
    // admits nothing).
    #[test]
    fn typed_null_const_drops_an_enum_the_const_subsumes() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {"kind": {"enum": ["a", null], "const": null}}
        }))
        .expect(
            "the const pins the instance to null; the null enum member \
                 is subsumed and the exact spelling ships",
        );
        assert_eq!(wire["properties"]["kind"], json!({"type": "null"}));
    }

    #[test]
    fn typed_null_const_fails_closed_on_an_enum_without_null() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {"kind": {"enum": ["a"], "const": null}}
        }))
        .expect_err(
            "an enum without a null member contradicts the null \
                     const: the pair admits nothing",
        );
        assert_eq!(err, KimiParameterSchemaError::UnsupportedConstLiteral);
    }

    // Round-13 review: a bare `false` branch under an untyped union admits
    // nothing, so dropping it is the exact intersection — it used to fail
    // the validator's bool-schema rejection tool-fatally although the
    // surviving branches ship. A bare `true` branch admits everything,
    // which no MFJS form expresses, so it stays fail-closed.
    #[test]
    fn untyped_union_drops_a_bare_false_branch_exactly() {
        let wire = strict_lane(json!({
            "type": "object",
            "properties": {
                "mode": {"anyOf": [false, {"type": "string"}]}
            },
            "required": ["mode"]
        }))
        .expect("the dead exact branch drops; the live branch ships");
        assert_eq!(
            wire["properties"]["mode"],
            json!({"anyOf": [{"type": "string"}]}),
            "the singleton collapse already ran (normalize precedes the \
             descent), so the surviving bare union ships — validator-legal"
        );
    }

    #[test]
    fn all_false_untyped_union_stays_tool_fatal() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {"mode": {"anyOf": [false, false]}}
        }))
        .expect_err(
            "a union whose whole branch set is dead keeps the \
                     tool-fatal diagnosis",
        );
        assert_eq!(err, KimiParameterSchemaError::ContradictoryParentUnion);
    }

    #[test]
    fn untyped_union_with_a_true_branch_stays_fail_closed() {
        let err = strict_lane(json!({
            "type": "object",
            "properties": {"mode": {"anyOf": [true, {"type": "string"}]}}
        }))
        .expect_err(
            "a true branch admits everything, which no MFJS form \
                     expresses; the validator keeps the tool closed",
        );
        assert_eq!(err, KimiParameterSchemaError::InvalidSchemaNode);
    }

    // Round-10 P3: the default distribution charged nothing before cloning
    // the value into every admitting branch; a large default over many
    // type-less branches materialised megabytes the validator then rejected.
    #[test]
    fn default_distribution_declines_past_the_byte_budget() {
        let big = "x".repeat(60_000);
        let mut branches = Vec::new();
        for _ in 0..500 {
            branches.push(json!({}));
        }
        let mut schema = json!({
            "type": "object",
            "properties": {
                "victim": {"default": big, "anyOf": branches}
            },
            "required": ["victim"]
        });
        sanitize(&mut schema);
        crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);
        let err = sanitize_for_kimi_parameters(&mut schema).expect_err(
            "the distributed form would exceed the document byte \
                         budget and fail validation anyway",
        );
        assert_eq!(err, KimiParameterSchemaError::InvalidKeywordValue);
    }
}

/// Round-14 review pins: the exact-form recoveries (oneOf → `anyOf` under
/// pairwise exclusion, the `allOf` fold, nested `$ref` inlining) and the
/// shared-walk fixes (depth-guard instance-data skip, `examples` in the
/// defect walk, draft-07 `dependencies`). Every Moonshot-side pin runs the
/// full pipeline including [`validate_mfjs_parameters`].
#[cfg(test)]
mod round14_exact_form_pins {
    use super::*;
    use serde_json::json;

    fn sanitize_ok(schema: &mut Value) -> Value {
        sanitize_for_kimi_parameters(schema)
            .unwrap_or_else(|error| panic!("expected an exact form, got: {error}"));
        schema.clone()
    }

    fn sanitize_err(schema: &mut Value) -> KimiParameterSchemaError {
        match sanitize_for_kimi_parameters(schema) {
            Ok(_) => panic!("expected the fail-closed rejection"),
            Err(error) => error,
        }
    }

    #[test]
    fn oneof_of_pairwise_exclusive_object_branches_rewrites_to_the_exact_any_of() {
        let mut schema = json!({
            "type": "object",
            "properties": {"config": {"oneOf": [
                {"type": "object", "properties": {"a": {"type": "string"}},
                    "required": ["a"], "additionalProperties": false},
                {"type": "object", "properties": {"b": {"type": "integer"}},
                    "required": ["b"], "additionalProperties": false}
            ]}},
            "required": ["config"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output["properties"]["config"],
            json!({"anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}},
                    "required": ["a"], "additionalProperties": false},
                {"type": "object", "properties": {"b": {"type": "integer"}},
                    "required": ["b"], "additionalProperties": false}
            ]}),
        );
    }

    #[test]
    fn overlapping_one_of_branches_stay_fail_closed() {
        // Without `additionalProperties: false` both branches admit
        // `{"a": "x", "b": 1}`, so the exactly-one and at-least-one readings
        // differ and `anyOf` would widen.
        let mut schema = json!({
            "type": "object",
            "properties": {"config": {"oneOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "integer"}}, "required": ["b"]}
            ]}},
            "required": ["config"]
        });
        assert_eq!(
            sanitize_err(&mut schema),
            KimiParameterSchemaError::ConflictingNestedUnion,
        );
    }

    #[test]
    fn oneof_rewrite_never_discards_a_sibling_any_of_conjunction() {
        // `{anyOf: A, oneOf: B}` means A AND exactly-one(B). The disjointness
        // proof only judges B, so landing the rewrite over the sibling
        // `anyOf` would delete that conjunct — the original schema's
        // intersection with `{b: 1}` is empty, and the overwritten form
        // would admit it.
        let mut schema = json!({
            "type": "object",
            "properties": {"v": {
                "anyOf": [
                    {"type": "object", "properties": {"a": {"type": "string"}},
                        "required": ["a"], "additionalProperties": false},
                    {"type": "object", "properties": {"a": {"type": "integer"}},
                        "required": ["a"], "additionalProperties": false}
                ],
                "oneOf": [
                    {"type": "object", "properties": {"b": {"const": 1}},
                        "required": ["b"], "additionalProperties": false},
                    {"type": "object", "properties": {"b": {"const": 2}},
                        "required": ["b"], "additionalProperties": false}
                ]
            }},
            "required": ["v"]
        });
        assert_eq!(
            sanitize_err(&mut schema),
            KimiParameterSchemaError::ConflictingNestedUnion,
        );
    }

    #[test]
    fn type_array_beside_disjoint_oneof_declines_instead_of_overwriting() {
        // The array-form `type` expands to `anyOf` first; the oneOf rewrite
        // must decline on that sibling rather than replace the expansion.
        let mut schema = json!({
            "type": "object",
            "properties": {"v": {
                "type": ["object", "string"],
                "oneOf": [
                    {"type": "object", "properties": {"b": {"const": 1}},
                        "required": ["b"], "additionalProperties": false},
                    {"type": "object", "properties": {"b": {"const": 2}},
                        "required": ["b"], "additionalProperties": false}
                ]
            }},
            "required": ["v"]
        });
        assert_eq!(
            sanitize_err(&mut schema),
            KimiParameterSchemaError::ConflictingNestedUnion,
        );
    }

    #[test]
    fn numeric_pin_representations_do_not_prove_disjoint_branches() {
        // JSON Schema equates `1` and `1.0`; serde_json's derived equality
        // does not. `{"kind": 1}` matches BOTH branches, so the original
        // exactly-one union admits nothing here and the rewrite must stay
        // fail-closed instead of trusting `Vec::contains`.
        let mut schema = json!({
            "type": "object",
            "properties": {"v": {"oneOf": [
                {"type": "object", "properties": {"kind": {"type": "number", "const": 1}},
                    "required": ["kind"], "additionalProperties": false},
                {"type": "object", "properties": {"kind": {"type": "number", "const": 1.0}},
                    "required": ["kind"], "additionalProperties": false}
            ]}},
            "required": ["v"]
        });
        assert_eq!(
            sanitize_err(&mut schema),
            KimiParameterSchemaError::ConflictingNestedUnion,
        );
    }

    #[test]
    fn pointer_escaped_required_names_cannot_prove_disjoint_branches() {
        // A required name containing `/` is one literal property key, but a
        // raw JSON Pointer `/properties/kind/properties/tag` resolves into
        // the OPTIONAL `kind` object's `tag` — the decoy's disjoint enum
        // pins would fake the proof while the real property's pins are
        // identical, so `{"kind/properties/tag": "x"}` (admitted by both
        // branches, rejected by exactly-one) would ship admitted.
        let branch = |tag: &str| {
            json!({
                "type": "object",
                "properties": {
                    "kind/properties/tag": {"type": "string"},
                    "kind": {"type": "object", "properties": {"tag": {"enum": [tag]}}}
                },
                "required": ["kind/properties/tag"],
                "additionalProperties": false
            })
        };
        let mut schema = json!({
            "type": "object",
            "properties": {"v": {"oneOf": [branch("a"), branch("b")]}},
            "required": ["v"]
        });
        assert_eq!(
            sanitize_err(&mut schema),
            KimiParameterSchemaError::ConflictingNestedUnion,
        );
    }

    #[test]
    fn one_sided_nullable_does_not_survive_the_exact_intersection() {
        // `nullable` is the null-admission constraint on the lanes that
        // support it, not an annotation: the exact intersection of a schema
        // that admits null with one that provably excludes it admits no
        // null. Dropping the lone `nullable: true` is exact; keeping it
        // would let the model pass `null` where the original composition
        // rejected it.
        let root = |property: Value| {
            json!({
                "type": "object",
                "properties": {"v": property},
                "required": ["v"]
            })
        };
        let mut outer_only = root(json!({
            "type": "string",
            "nullable": true,
            "anyOf": [{"type": "string", "enum": ["a"]}]
        }));
        let output = sanitize_ok(&mut outer_only);
        assert_eq!(
            output["properties"]["v"],
            json!({"type": "string", "enum": ["a"]}),
            "the exact intersection keeps the pin and drops the null admission",
        );

        let mut inner_only = root(json!({
            "type": "number",
            "anyOf": [{"type": "integer", "nullable": true}]
        }));
        let output = sanitize_ok(&mut inner_only);
        assert_eq!(output["properties"]["v"].get("nullable"), None);

        let mut over_type = root(json!({
            "type": "number",
            "nullable": true,
            "anyOf": [{"type": "integer"}]
        }));
        let output = sanitize_ok(&mut over_type);
        assert_eq!(output["properties"]["v"], json!({"type": "integer"}));
    }

    #[test]
    fn typed_parent_fold_strips_null_admission_the_parent_type_excludes() {
        // The parent's `type: "object"` excludes null outright; a surviving
        // branch's own `nullable: true` must not ship on the folded form.
        let mut schema = json!({
            "type": "object",
            "properties": {"v": {
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "anyOf": [{
                    "type": "object", "nullable": true,
                    "properties": {"b": {"type": "string"}}
                }]
            }},
            "required": ["v"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(output["properties"]["v"].get("nullable"), None);
    }

    #[test]
    fn structural_depth_guard_counts_schemas_under_reserved_property_names() {
        // The guard walks the document by KEY NAME; a property literally
        // named `enum` holds a schema, not instance data, so its subtree
        // must count toward structural depth exactly like any other
        // property (the instance walks still visit it as schemas).
        let chain = |levels: usize, leaf_name: &str| {
            let mut node = json!({"type": "string"});
            for _ in 0..levels {
                node = json!({"type": "object", "properties": {leaf_name: node}});
            }
            node
        };
        // Over the limit under a reserved name: the subtree is schema and
        // must count.
        let mut deep = json!({
            "type": "object",
            "properties": {"enum": chain(80, "n")},
            "required": ["enum"]
        });
        assert!(
            !schema_within_structural_depth_limit(&deep),
            "80 levels under a property named `enum` must count",
        );
        // Control: the same shape under a neutral name is over the limit for
        // the same reason — proving the reserved name was not what made the
        // first assertion pass.
        deep["properties"] = json!({"neutral": chain(80, "n")});
        assert!(!schema_within_structural_depth_limit(&deep));
        // Instance data at a real instance-data position stays exempt: a
        // deep `default` payload is a bounded literal, not schema recursion.
        let mut payload = json!({"leaf": true});
        for _ in 0..80 {
            payload = json!({"nested": payload});
        }
        let shallow_schema = json!({"type": "object", "default": payload});
        assert!(schema_within_structural_depth_limit(&shallow_schema));
    }

    #[test]
    fn ref_inline_walks_a_property_named_default() {
        // The walker's own contract is position-based: property VALUES are
        // schemas regardless of the property's NAME. A Pydantic-style
        // `{$ref, default}` on a field named `default` must inline exactly
        // like the same shape on any other name, or the ref-sibling
        // whitelist drops the whole tool.
        let mut schema = json!({
            "type": "object",
            "$defs": {"Color": {"enum": ["red", "green"], "type": "string"}},
            "properties": {"default": {"$ref": "#/$defs/Color", "default": "red"}},
            "required": ["default"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output["properties"]["default"],
            json!({"enum": ["red", "green"], "type": "string", "default": "red"}),
        );
    }

    #[test]
    fn discriminated_one_of_ref_branches_inline_and_rewrite() {
        let mut schema = json!({
            "type": "object",
            "$defs": {
                "Cat": {"type": "object",
                    "properties": {"kind": {"type": "string", "const": "cat"},
                        "meows": {"type": "integer"}},
                    "required": ["kind"]},
                "Dog": {"type": "object",
                    "properties": {"kind": {"type": "string", "const": "dog"},
                        "barks": {"type": "integer"}},
                    "required": ["kind"]}
            },
            "properties": {"pet": {"oneOf": [
                {"$ref": "#/$defs/Cat"}, {"$ref": "#/$defs/Dog"}
            ]}},
            "required": ["pet"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output["properties"]["pet"],
            json!({"anyOf": [
                {"type": "object",
                    "properties": {"kind": {"type": "string", "enum": ["cat"]},
                        "meows": {"type": "integer"}},
                    "required": ["kind"]},
                {"type": "object",
                    "properties": {"kind": {"type": "string", "enum": ["dog"]},
                        "barks": {"type": "integer"}},
                    "required": ["kind"]}
            ]}),
        );
        assert!(output["$defs"].is_object(), "root $defs survive");
    }

    #[test]
    fn all_of_of_mergeable_object_branches_folds_exactly() {
        let mut schema = json!({
            "allOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "integer"}}}
            ]
        });
        let output = sanitize_ok(&mut schema);
        // The conjunction keeps branch 1's `required` — exactly the original
        // contract (the registry flattening fallback used to drop it).
        assert_eq!(
            output,
            json!({"type": "object",
                "properties": {"a": {"type": "string"}, "b": {"type": "integer"}},
                "required": ["a"]}),
        );
    }

    #[test]
    fn all_of_beside_unmergeable_keywords_stays_fail_closed() {
        let mut bounded = json!({
            "allOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"b": {"type": "integer"}}}
            ],
            "minimum": 0
        });
        assert_eq!(
            sanitize_err(&mut bounded),
            KimiParameterSchemaError::UnsupportedNestedAllOf,
        );

        // A colliding property with differing constraints declines the fold.
        let mut conflicting = json!({
            "allOf": [
                {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                {"type": "object", "properties": {"a": {"type": "integer"}}}
            ]
        });
        assert_eq!(
            sanitize_err(&mut conflicting),
            KimiParameterSchemaError::UnsupportedNestedAllOf,
        );
    }

    #[test]
    fn property_ref_with_default_sibling_inlines_exactly() {
        let mut schema = json!({
            "type": "object",
            "$defs": {"Color": {"enum": ["red", "green"], "type": "string"}},
            "properties": {"c": {"$ref": "#/$defs/Color", "default": "red"}},
            "required": ["c"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output["properties"]["c"],
            json!({"enum": ["red", "green"], "type": "string", "default": "red"}),
        );
    }

    #[test]
    fn type_array_property_expands_to_the_exact_any_of() {
        // OpenAPI 3.1's nullable spelling: `type:[T,"null"]` is definitionally
        // `anyOf:[{type:T},{type:null}]`, and an `enum` beside it partitions
        // onto the surviving branches exactly (the null member the enum
        // excludes drops with the branch that cannot admit it).
        let mut nullable = json!({
            "type": "object",
            "properties": {"id": {"type": ["string", "null"]}},
            "required": ["id"]
        });
        let output = sanitize_ok(&mut nullable);
        assert_eq!(
            output["properties"]["id"],
            json!({"anyOf": [{"type": "string"}, {"type": "null"}]}),
        );

        let mut partitioned = json!({
            "type": "object",
            "properties": {"id": {"type": ["string", "null"], "enum": ["a"]}},
            "required": ["id"]
        });
        let output = sanitize_ok(&mut partitioned);
        assert_eq!(
            output["properties"]["id"],
            json!({"anyOf": [{"type": "string", "enum": ["a"]}]}),
            "the null branch admits no enum member and drops exactly",
        );

        // A non-concrete member keeps the fail-closed rejection.
        let mut malformed = json!({
            "type": "object",
            "properties": {"id": {"type": ["string", 5]}}
        });
        assert_eq!(
            sanitize_err(&mut malformed),
            KimiParameterSchemaError::InvalidKeywordValue,
        );
    }

    #[test]
    fn typed_parent_union_with_constraints_folds_to_the_exact_intersection() {
        // The "root optional model" MCP shape: the parent object type kills
        // the null branch, and the parent constraints intersect into the
        // surviving branch — the exact form the flattening fallback used to
        // ship only by silently dropping the parent constraints.
        let mut schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a"],
            "anyOf": [
                {"type": "object", "properties": {"b": {"type": "integer"}}, "required": ["b"]},
                {"type": "null"}
            ]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output,
            json!({"type": "object",
                "properties": {"a": {"type": "string"}, "b": {"type": "integer"}},
                "required": ["a", "b"]}),
        );

        // A constraint the fold cannot intersect exactly keeps the old
        // fail-closed rejection.
        let mut conflicting = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a"],
            "anyOf": [
                {"type": "object", "properties": {"a": {"type": "integer"}}},
                {"type": "null"}
            ]
        });
        assert_eq!(
            sanitize_err(&mut conflicting),
            KimiParameterSchemaError::InvalidKeywordValue,
        );
    }

    #[test]
    fn union_ref_branch_inline_lets_instance_data_distribute() {
        // Pydantic v2 `Optional[Model] = some_default`: the object default is
        // admitted by the referenced model exactly, so the distributed form
        // ships instead of the tool being dropped.
        let mut schema = json!({
            "type": "object",
            "$defs": {"M": {"type": "object",
                "properties": {"a": {"type": "string"}}, "required": ["a"],
                "additionalProperties": false}},
            "properties": {"m": {"anyOf": [{"$ref": "#/$defs/M"}, {"type": "null"}],
                "default": {"a": "x"}}},
            "required": ["m"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output["properties"]["m"],
            json!({"anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}},
                    "required": ["a"], "additionalProperties": false,
                    "default": {"a": "x"}},
                {"type": "null"}
            ]}),
        );
    }

    #[test]
    fn unresolvable_and_cyclic_refs_stay_fail_closed() {
        let mut missing = json!({
            "type": "object",
            "$defs": {"M": {"type": "object", "properties": {"a": {"type": "string"}},
                "required": ["a"]}},
            "properties": {"m": {"$ref": "#/$defs/Missing", "default": {"a": "x"}}},
            "required": ["m"]
        });
        assert_eq!(
            sanitize_err(&mut missing),
            KimiParameterSchemaError::InvalidReference,
        );

        // A cyclic union arm stays unproven: the distributor declines and the
        // union-sibling whitelist rejects the retained `default`.
        let mut cyclic = json!({
            "type": "object",
            "$defs": {"Loop": {"anyOf": [{"$ref": "#/$defs/Loop"}, {"type": "string"}]}},
            "properties": {"m": {"anyOf": [{"$ref": "#/$defs/Loop"}, {"type": "null"}],
                "default": {"a": "x"}}},
            "required": ["m"]
        });
        assert_eq!(
            sanitize_err(&mut cyclic),
            KimiParameterSchemaError::InvalidKeywordValue,
        );
    }

    #[test]
    fn root_ref_with_default_sibling_inlines_exactly() {
        let mut schema = json!({
            "$ref": "#/$defs/Root",
            "default": {"a": "x"},
            "$defs": {"Root": {"type": "object", "properties": {"a": {"type": "string"}},
                "required": ["a"]}}
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output,
            json!({"type": "object", "properties": {"a": {"type": "string"}},
                "required": ["a"], "$defs": {"Root": {"type": "object",
                    "properties": {"a": {"type": "string"}}, "required": ["a"]}},
                "default": {"a": "x"}}),
        );

        // A target that already carries a conflicting default declines.
        let mut conflicting = json!({
            "$ref": "#/$defs/Root",
            "default": {"a": "other"},
            "$defs": {"Root": {"type": "object", "properties": {"a": {"type": "string"}},
                "required": ["a"], "default": {"a": "x"}}}
        });
        assert_eq!(
            sanitize_err(&mut conflicting),
            KimiParameterSchemaError::UnsupportedRootReference,
        );
    }

    #[test]
    fn depth_guard_counts_schema_structure_not_instance_data() {
        let mut deep_default = json!(1);
        for _ in 0..70 {
            deep_default = json!({"wrap": deep_default});
        }
        let mut shallow_schema = json!({
            "type": "object",
            "properties": {
                "u": {"anyOf": [
                    {"type": "object", "properties": {"a": {"type": "string"}},
                        "required": ["a"]},
                    {"type": "null"}
                ]},
                "d": {"type": "object", "default": deep_default}
            },
            "required": ["u"]
        });
        assert!(schema_within_structural_depth_limit(&shallow_schema));
        // Generic registry lane: normalization ran — the collapse stamped
        // the nullable marker on the union the pre-fix guard (counting the
        // deep `default` payload) would have skipped verbatim.
        let mut registry_copy = shallow_schema.clone();
        sanitize(&mut registry_copy);
        assert_eq!(
            registry_copy["properties"]["u"],
            json!({"type": "object", "properties": {"a": {"type": "string"}},
                "required": ["a"], "nullable": true}),
        );
        // Moonshot lane: the same schema sanitizes exactly (the pre-fix
        // guard rejected it before any pass ran); the nested nullable
        // marker normalizes back to the union spelling the wire accepts.
        let output = sanitize_ok(&mut shallow_schema);
        assert_eq!(
            output["properties"]["u"],
            json!({"anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}},
                    "required": ["a"]},
                {"type": "null"}
            ]}),
        );

        // Control: genuinely deep schema STRUCTURE still trips the guard.
        let mut deep_properties = json!({"type": "object"});
        let mut cursor = &mut deep_properties;
        for _ in 0..70 {
            cursor = cursor
                .as_object_mut()
                .unwrap()
                .entry("properties")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .unwrap()
                .entry("p")
                .or_insert_with(|| json!({}));
        }
        assert!(!schema_within_structural_depth_limit(&deep_properties));
        let untouched = deep_properties.clone();
        sanitize(&mut deep_properties);
        assert_eq!(
            deep_properties, untouched,
            "an over-deep schema ships verbatim",
        );
    }

    #[test]
    fn one_of_defect_walk_treats_examples_as_instance_data() {
        let schema = json!({
            "type": "object",
            "properties": {"x": {"examples": [{"oneOf": [
                {"type": "string"}, {"type": "string"}, {"type": "string"}
            ]}]}}
        });
        assert_eq!(oneof_semantic_defect(&schema), None);
    }

    #[test]
    fn known_keywords_on_the_wrong_type_fail_closed_with_invalid_keyword_value() {
        // The per-type placement rule is independent of the whitelist: a
        // SUPPORTED keyword on a type that cannot carry it must reject the
        // tool exactly like an unlisted keyword, not ship a form the
        // provider rejects at request level.
        // Nested under a property so the root-object gate does not pre-empt
        // the per-type rule (the validator walks property values as roots
        // of their own placement checks).
        for (name, misplaced) in [
            (
                "items on object",
                json!({"type": "object", "properties": {}, "items": {"type": "string"}}),
            ),
            (
                "properties on string",
                json!({"type": "string", "properties": {}}),
            ),
            (
                "enum on boolean",
                json!({"type": "boolean", "enum": [true, false]}),
            ),
            (
                "required on array",
                json!({"type": "array", "items": {"type": "string"}, "required": ["x"]}),
            ),
        ] {
            let schema = json!({
                "type": "object",
                "properties": {"value": misplaced},
                "required": ["value"]
            });
            let mut schema = schema.clone();
            assert_eq!(
                sanitize_for_kimi_parameters(&mut schema).unwrap_err(),
                KimiParameterSchemaError::InvalidKeywordValue,
                "{name} must drop the tool with InvalidKeywordValue"
            );
        }
    }

    #[test]
    fn dependent_keyword_scan_treats_examples_as_instance_data() {
        // The early dependent-keyword scan owns the same instance-data rule
        // as the shared walks: a literal key inside an `examples` payload is
        // data, not a schema-level dependency, so the scan must not fire on
        // it. (On the Moonshot parameters lane the `examples` keyword itself
        // still fails closed at validation — MFJS does not support it — so
        // this scan-level rule matters on the lanes that tolerate the
        // keyword, exactly like the other shared walks' skip arms.)
        let schema = json!({
            "type": "object",
            "properties": {"x": {"type": "string",
                "examples": [{"dependentRequired": {"a": ["b"]}}]}},
            "required": ["x"]
        });
        assert!(
            !contains_dependent_keywords(&schema),
            "a dependent keyword inside an examples payload is instance data"
        );
        assert!(contains_dependent_keywords(&json!({
            "type": "object",
            "properties": {"x": {"type": "string"}},
            "dependentRequired": {"x": ["y"]}
        })));
    }

    #[test]
    fn draft07_dependencies_keep_their_same_instance_context() {
        let mut schema = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "required": ["a"],
            "dependencies": {"a": {"required": ["b"]}}
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["dependencies"],
            json!({"a": {"required": ["b"]}}),
            "the dependency's required group is declared at this scope and survives",
        );

        // Array-form dependencies are property-name lists (instance data).
        let mut array_form = json!({
            "type": "object",
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
            "dependencies": {"a": ["b"]}
        });
        sanitize(&mut array_form);
        assert_eq!(array_form["dependencies"], json!({"a": ["b"]}));
    }

    #[test]
    fn dependent_strip_walks_draft07_dependency_entries() {
        let mut schema = json!({
            "type": "object",
            "properties": {"p": {"type": "string"}},
            "required": ["p"],
            "dependencies": {
                "dependentSchemas": {"p": {"required": ["q"]}},
                "default": {"dependentRequired": {"p": ["q"]}}
            }
        });
        let note = drop_dependent_keywords(&mut schema);
        assert!(
            note.is_some(),
            "the conditional requirement nested under the `default`-keyed \
             entry must surface the disclosure note"
        );
        let deps = schema
            .get("dependencies")
            .and_then(Value::as_object)
            .expect("the dependencies map stays");
        assert!(
            deps.contains_key("dependentSchemas"),
            "an entry NAMED `dependentSchemas` is a dependency on a property \
             of that name, not the keyword — the old generic walk treated the \
             map itself as a schema node and deleted the entry whole"
        );
        assert!(
            deps.contains_key("default") && deps["default"].get("dependentRequired").is_none(),
            "the nested dependent keyword under the `default`-keyed entry is \
             stripped like any other"
        );
    }

    #[test]
    fn dependent_keyword_scan_reads_draft07_dependency_entries() {
        // A dependent keyword nested inside an object-form draft-07
        // `dependencies` entry keyed like instance data must still surface:
        // the strip pass (same walk set) removes it, so the scan must fire
        // the disclosure note instead of staying silent while the constraint
        // is dropped.
        let schema = json!({
            "type": "object",
            "properties": {"p": {"type": "string"}},
            "required": ["p"],
            "dependencies": {
                "default": {"dependentRequired": {"p": ["q"]}}
            }
        });
        assert!(
            contains_dependent_keywords(&schema),
            "a dependent keyword inside a `default`-keyed draft-07 \
             `dependencies` entry is a schema-position keyword, not instance \
             data"
        );
    }

    #[test]
    fn all_of_fold_charges_property_collisions_and_declines_past_the_cap() {
        // Round-15 review: the fold's property arm used to escape the shared
        // work counter — and deep-clone the accumulated map per keyword per
        // step — so a wide fold cost quadratic time with no ceiling. Each
        // colliding property now charges the counter, and tripping it
        // declines the merge (the caller keeps the fail-closed rejection).
        // Colliding names whose per-name intersection still succeeds (a
        // description beside the type): whole-map equality would take the
        // linear shortcut before the arm runs, so every name here reaches
        // the charged collision path.
        let plain: Map<String, Value> = (0..MFJS_MAX_MERGE_WORK + 1)
            .map(|index| (format!("p{index}"), json!({"type": "string"})))
            .collect();
        let described: Map<String, Value> = (0..MFJS_MAX_MERGE_WORK + 1)
            .map(|index| {
                (
                    format!("p{index}"),
                    json!({"type": "string", "description": "d"}),
                )
            })
            .collect();
        let wide = vec![
            json!({"type": "object"}),
            Value::Object(
                [("properties".to_string(), Value::Object(plain))]
                    .into_iter()
                    .collect(),
            ),
            Value::Object(
                [("properties".to_string(), Value::Object(described))]
                    .into_iter()
                    .collect(),
            ),
        ];
        assert!(
            merge_all_of_branches(&wide).is_none(),
            "a fold whose colliding-property breadth exceeds the shared work \
             ceiling must decline instead of escaping the counter"
        );
        // A fold inside the ceiling still merges.
        let small: Map<String, Value> = (0..4)
            .map(|index| (format!("p{index}"), json!({"type": "string"})))
            .collect();
        let small_branches = vec![
            json!({"type": "object"}),
            Value::Object(
                [("properties".to_string(), Value::Object(small.clone()))]
                    .into_iter()
                    .collect(),
            ),
            Value::Object(
                [("properties".to_string(), Value::Object(small))]
                    .into_iter()
                    .collect(),
            ),
        ];
        let folded = merge_all_of_branches(&small_branches)
            .expect("a fold inside the work ceiling still merges");
        assert_eq!(folded["properties"].as_object().map(Map::len), Some(4));
    }
}

/// Round-17 fresh-review pins: every fix in this wave fails its pin before
/// the fix and passes after (each fixture below was executed RED on the
/// pre-fix head before the wave landed).
#[cfg(test)]
mod round17_fresh_review_pins {
    use super::*;
    use serde_json::json;

    fn sanitize_ok(schema: &mut Value) -> Value {
        sanitize_for_kimi_parameters(schema)
            .unwrap_or_else(|error| panic!("expected an exact form, got: {error}"));
        schema.clone()
    }

    #[test]
    fn enum_distribution_declines_when_a_nullable_branch_admits_null() {
        // `branch_admission` read a `nullable: true` branch's declared type
        // alone, judged null excluded, dropped the live null member AND its
        // sole admitting branch, and shipped the narrowed single-branch
        // union `{anyOf:[{type:"integer",enum:[1]}]}` past a green
        // validator — the silent-narrowing class the round-13 tri-state
        // rule exists for. The exact wire form is not writable (`enum:[
        // null]` beside `type:"string"` fails the validator's per-type
        // rule), so the distribution must decline and the node enum must
        // fail the union-sibling whitelist.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "m": {
                    "anyOf": [
                        {"type": "string", "nullable": true},
                        {"type": "integer"}
                    ],
                    "enum": [null, 1]
                }
            },
            "required": ["m"]
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("a nullable branch admitting null must decline the distribution");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "the undistributable node enum stays for the union-sibling whitelist: {error}"
        );
    }

    #[test]
    fn enum_distribution_declines_on_a_nullable_pin_arm() {
        // The pin arm `{type:"string",nullable:true,enum:["a",null]}`
        // admits null under the module's additive model (the marker is a
        // constraint, not an annotation); the declared-type-only reading
        // judged Excludes, dropped the null member, and shipped the branch
        // with its null admission silently deleted.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "m": {
                    "anyOf": [
                        {"type": "string", "nullable": true, "enum": ["a", null]},
                        {"type": "integer"}
                    ],
                    "enum": [null, "a", 1]
                }
            },
            "required": ["m"]
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("a nullable pin arm admitting null must decline the distribution");
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "the undistributable node enum stays for the union-sibling whitelist: {error}"
        );
    }

    #[test]
    fn enum_distribution_declines_on_a_malformed_type_array_member() {
        // `{type:["string", 42]}` is malformed the same way `{type:42}` is:
        // the scalar spelling declines (round-16), so the array spelling
        // must not read the junk member as exclusion proof and then stamp a
        // scalar `type` over the array when the kept branch is built.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "m": {
                    "anyOf": [
                        {"type": ["string", 42]},
                        {"type": "string"}
                    ],
                    "enum": ["a"]
                }
            },
            "required": ["m"]
        });
        let error = sanitize_for_kimi_parameters(&mut schema).expect_err(
            "a malformed type-array member must decline the distribution like its scalar twin",
        );
        assert!(
            matches!(error, KimiParameterSchemaError::InvalidKeywordValue),
            "the malformed branch declines the whole distribution: {error}"
        );
    }

    #[test]
    fn all_of_bool_true_branch_folds_as_the_identity() {
        // `allOf:[X, true]` is exactly `X`: the boolean `true` is the
        // identity of conjunction and must skip the fold instead of
        // declining it (base shipped the exact plain schema here).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "x": {
                    "allOf": [
                        true,
                        {
                            "type": "object",
                            "properties": {"a": {"type": "string"}},
                            "required": ["a"]
                        }
                    ]
                }
            },
            "required": ["x"]
        });
        let output = sanitize_ok(&mut schema);
        let folded = &output["properties"]["x"];
        assert_eq!(folded.get("allOf"), None, "the identity branch folds away");
        assert_eq!(folded["type"], json!("object"));
        assert_eq!(folded["required"], json!(["a"]));
        assert_eq!(folded["properties"]["a"], json!({"type": "string"}));
    }

    #[test]
    fn all_of_description_collision_keeps_the_first_branch_wording() {
        // Descriptions are annotations: a branch collision keeps the FIRST
        // wording instead of declining the fold — the admitted set is
        // unchanged and the fold becomes the rule instead of the accident.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "x": {
                    "allOf": [
                        {
                            "description": "First",
                            "type": "object",
                            "properties": {"a": {"type": "string"}}
                        },
                        {"description": "Second", "required": ["a"]}
                    ]
                }
            },
            "required": ["x"]
        });
        let output = sanitize_ok(&mut schema);
        let folded = &output["properties"]["x"];
        assert_eq!(folded.get("allOf"), None, "the branches fold");
        assert_eq!(
            folded.get("description"),
            Some(&json!("First")),
            "the first branch's annotation survives: {folded}"
        );
        assert_eq!(folded["required"], json!(["a"]));
    }

    #[test]
    fn all_of_fold_caps_its_branch_count_like_the_any_of_distribution() {
        // Beyond the validator's own branch cap the folded form cannot
        // ship, and the fold's per-step accumulator work (required-array
        // clones, enum-narrowing copies) is real work the charged counter
        // does not meter — decline instead of spending it.
        let branch_at = |index: usize| json!({"required": [format!("r{index}")]});
        let over: Vec<Value> = (0..=MFJS_MAX_ANY_OF_ITEMS).map(branch_at).collect();
        assert!(
            merge_all_of_branches(&over).is_none(),
            "{} branches must decline past the cap",
            over.len()
        );
        let at: Vec<Value> = (0..MFJS_MAX_ANY_OF_ITEMS).map(branch_at).collect();
        let folded = merge_all_of_branches(&at).expect("a fold at the cap completes");
        let required = folded["required"].as_array().expect("required array");
        assert_eq!(required.len(), MFJS_MAX_ANY_OF_ITEMS);
    }

    #[test]
    fn merged_default_survives_an_undecidable_enum_comparison() {
        // `schema_value_equal`'s unknown-as-different fallback dropped a
        // usable default on a representation-undecidable enum comparison:
        // `enum:[9007199254740994.0]` with `default: 9007199254740994` is
        // f64-equal but beyond the exact-conversion window, so the
        // three-valued comparator returns None and only a PROVEN universal
        // exclusion may drop the annotation.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "p": {
                    "type": "number",
                    "enum": [9007199254740994.0],
                    "anyOf": [{"default": 9007199254740994u64}]
                }
            },
            "required": ["p"]
        });
        let output = sanitize_ok(&mut schema);
        assert_eq!(
            output["properties"]["p"].get("default"),
            Some(&json!(9007199254740994u64)),
            "an undecidable comparison keeps the default hint"
        );
        // Control: a PROVEN exclusion still drops it.
        let mut control = json!({
            "type": "object",
            "properties": {
                "p": {"type": "number", "enum": [1], "anyOf": [{"default": 2}]}
            },
            "required": ["p"]
        });
        let control = sanitize_ok(&mut control);
        assert_eq!(
            control["properties"]["p"].get("default"),
            None,
            "a provably excluded default is still dropped"
        );
    }

    #[test]
    fn structural_depth_guard_counts_schemas_under_dependent_schemas_names() {
        // `dependentSchemas` is a name→schema map like `properties`: a
        // trigger literally named `default` holds a schema, not instance
        // data, so its subtree must count toward structural depth exactly
        // like any other entry (every shared walk descends it as schemas).
        let chain = |levels: usize| {
            let mut node = json!({"type": "string"});
            for _ in 0..levels {
                node = json!({"dependentSchemas": {"default": node}});
            }
            node
        };
        assert!(
            !schema_within_structural_depth_limit(&chain(80)),
            "a deep subtree under a dependentSchemas trigger named `default` must count"
        );
        assert!(
            schema_within_structural_depth_limit(&chain(8)),
            "a shallow chain stays legal"
        );
    }

    #[test]
    fn defect_walk_reads_draft07_dependency_entries_as_schemas() {
        // The DefectWalk's `dependencies` arm: an object-form entry keyed
        // with an instance-data name is a SCHEMA whose nested `oneOf` must
        // reach the judgment — the generic arm skipped it as instance data,
        // so a dead union inside it escaped the pass-through check. The
        // round-15 arm was unpinned until this fixture (a `oneOf` fixture
        // keyed `default` is the exact mutation surface).
        let schema = json!({
            "type": "object",
            "properties": {"q": {"type": "string"}},
            "dependencies": {
                "default": {
                    "oneOf": [
                        {"type": "object", "properties": {"a": {"type": "string"}}},
                        {"type": "object", "properties": {"b": {"type": "string"}}}
                    ]
                }
            }
        });
        let reason = oneof_semantic_defect(&schema)
            .expect("the defective union inside the dependency entry must be found");
        assert!(
            reason.starts_with("R2"),
            "the nested union is judged with its entry as the parent node: {reason}"
        );
    }

    #[test]
    fn nullable_collapse_keeps_an_instance_data_sibling_on_the_node() {
        // The sibling guard blocks the OpenAPI-style nullable collapse when
        // the node carries `default`/`enum`/`const`: collapsing would
        // smuggle the instance data into the ONE branch, so the union must
        // survive verbatim. The guard list's instance-data entries were
        // unpinned until this shared-lane fixture — the kimi tests bypass
        // the shared collapse by calling the wrapper directly, so deleting
        // the `default` entry from the guard list stayed green (round-17
        // review).
        let mut schema = json!({
            "type": "object",
            "properties": {
                "p": {
                    "anyOf": [{"type": "string"}, {"type": "null"}],
                    "default": "x"
                }
            },
            "required": ["p"]
        });
        sanitize(&mut schema);
        let node = &schema["properties"]["p"];
        assert_eq!(
            node.get("anyOf"),
            Some(&json!([{"type": "string"}, {"type": "null"}])),
            "the union survives verbatim beside the instance-data sibling: {node}"
        );
        assert_eq!(node.get("nullable"), None, "no nullable marker is stamped");
        assert_eq!(node.get("default"), Some(&json!("x")));
    }

    #[test]
    fn per_type_keyword_placement_matrix_is_pinned() {
        // The deny-by-default placement rule was pinned only through four
        // incidental cells, so a loosened arm (e.g. `array` admitting
        // `enum`) stayed green (round-17 review).
        for keyword in ["enum", "const", "required", "properties", "$ref"] {
            assert!(
                !mfjs_keyword_allowed_for_type(keyword, "array", false),
                "`{keyword}` must not sit on an array node"
            );
        }
        for keyword in [
            "const",
            "required",
            "additionalProperties",
            "items",
            "properties",
            "$ref",
        ] {
            assert!(
                !mfjs_keyword_allowed_for_type(keyword, "string", false),
                "`{keyword}` must not sit on a string node"
            );
        }
        for keyword in ["enum", "const", "items", "$ref"] {
            assert!(
                !mfjs_keyword_allowed_for_type(keyword, "object", false),
                "`{keyword}` must not sit on an object node"
            );
        }
        for schema_type in ["boolean", "null"] {
            assert!(
                !mfjs_keyword_allowed_for_type("enum", schema_type, false),
                "`enum` must not sit on a {schema_type} node"
            );
        }
        assert!(mfjs_keyword_allowed_for_type("items", "array", false));
        assert!(mfjs_keyword_allowed_for_type("properties", "object", false));
        assert!(mfjs_keyword_allowed_for_type("enum", "string", false));
        assert!(mfjs_keyword_allowed_for_type("enum", "number", false));
        assert!(mfjs_keyword_allowed_for_type("enum", "integer", false));
        assert!(mfjs_keyword_allowed_for_type("default", "boolean", false));
        assert!(mfjs_keyword_allowed_for_type("$defs", "object", true));
        assert!(!mfjs_keyword_allowed_for_type("$defs", "object", false));
    }

    #[test]
    fn validator_rejects_every_unlisted_keyword_fail_closed() {
        // The whitelist is deny-by-default, so an ADDED keyword is silent
        // unless each member of the out-of-whitelist set is pinned. The
        // pre-round-17 probe covered six keywords; this enumerates the
        // rest of the JSON-Schema vocabulary a generator can emit
        // (round-17 review).
        let rejected = [
            "contains",
            "propertyNames",
            "patternProperties",
            "dependencies",
            "definitions",
            "dependentSchemas",
            "dependentRequired",
            "if",
            "then",
            "else",
            "not",
            "unevaluatedProperties",
            "unevaluatedItems",
            "prefixItems",
            "multipleOf",
            "maximum",
            "minimum",
            "exclusiveMaximum",
            "exclusiveMinimum",
            "maxLength",
            "minLength",
            "pattern",
            "maxItems",
            "minItems",
            "uniqueItems",
            "maxProperties",
            "minProperties",
            "format",
            "contentEncoding",
            "contentMediaType",
            "title",
            "$comment",
            "$id",
            "$schema",
            "$anchor",
            "examples",
            "deprecated",
            "readOnly",
            "writeOnly",
            "oneOf",
            "allOf",
            "nullable",
        ];
        let schema_type = "string";
        for keyword in rejected {
            assert!(
                !mfjs_keyword_allowed_for_type(keyword, schema_type, false),
                "`{keyword}` must stay outside the MFJS whitelist"
            );
        }
        // End-to-end: one representative rides the real entry point and
        // drops the tool with UnsupportedKeyword.
        let mut schema = json!({
            "type": "object",
            "properties": {"p": {"type": "string", "contains": {"type": "string"}}},
            "required": ["p"]
        });
        let error = sanitize_for_kimi_parameters(&mut schema)
            .expect_err("a whitelist keyword on the wire must fail closed");
        assert!(
            matches!(error, KimiParameterSchemaError::UnsupportedKeyword),
            "the whitelist verdict is precise: {error}"
        );
    }
}

#[cfg(test)]
mod strict_core_allowlist_tests {
    use super::*;
    use serde_json::json;

    fn tool(name: &str, schema: Value) -> Tool {
        Tool {
            tool_type: None,
            name: name.to_string(),
            description: format!("description of {name}"),
            input_schema: schema,
            allowed_callers: None,
            defer_loading: None,
            input_examples: None,
            strict: None,
            cache_control: None,
        }
    }

    fn assert_strict_valid(schema: &Value, valid_instances: &[Value], invalid_instances: &[Value]) {
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(schema)
            .expect("shipped strict schema compiles in jsonschema");
        for instance in valid_instances {
            assert!(
                validator.is_valid(instance),
                "expected valid {instance}: {schema}"
            );
        }
        for instance in invalid_instances {
            assert!(
                !validator.is_valid(instance),
                "expected invalid {instance}: {schema}"
            );
        }
    }

    #[test]
    fn strict_defs_rename_ref_integrity_and_recursive_refs() {
        let schema = json!({
            "type": "object",
            "properties": {"item": {"$ref": "#/$defs/Item"}},
            "required": ["item"],
            "$defs": {
                "Item": {
                    "type": "object",
                    "properties": {
                        "a": {"type": "string"},
                        "opt": {"type": "integer"}
                    },
                    "required": ["a"]
                },
                "UnusedBad": {"oneOf": [{"type": "string"}, {"type": "integer"}]},
                "Tree": {
                    "type": "object",
                    "properties": {
                        "value": {"type": "string"},
                        "children": {
                            "type": "array",
                            "items": {"$ref": "#/$def/Tree"}
                        }
                    },
                    "required": ["value", "children"]
                }
            }
        });
        let mut tools = vec![tool("with_defs", schema)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let shipped = &tools[0].input_schema;
        assert!(
            shipped.get("$defs").is_none(),
            "$defs table renamed to $def"
        );
        assert!(shipped.get("$def").is_some());
        assert_eq!(shipped["properties"]["item"]["$ref"], json!("#/$def/Item"));
        let defs = shipped["$def"].as_object().unwrap();
        assert!(defs.contains_key("Item"), "referenced definition kept");
        assert!(
            !defs.contains_key("UnusedBad"),
            "unreferenced definition omitted, not shaped"
        );
        assert!(tools[0].description.contains("`Item.opt`"));

        assert_strict_valid(
            shipped,
            &[json!({"item": {"a": "ok"}})],
            &[
                json!({"item": {"a": "ok", "opt": 1}}),
                json!({"item": {"opt": 2}}),
                json!({}),
            ],
        );

        // Recursive $ref through a referenced definition is resolved lazily.
        let rec_schema = json!({
            "type": "object",
            "properties": {"root": {"$ref": "#/$defs/Tree"}},
            "required": ["root"],
            "$defs": {
                "Tree": {
                    "type": "object",
                    "properties": {
                        "value": {"type": "string"},
                        "children": {"type": "array", "items": {"$ref": "#/$defs/Tree"}}
                    },
                    "required": ["value", "children"]
                }
            }
        });
        let mut rec_tools = vec![tool("tree_tool", rec_schema)];
        assert!(prepare_tools_for_strict_mode(&mut rec_tools));
        assert_eq!(
            rec_tools[0].input_schema["$def"]["Tree"]["properties"]["children"]["items"]["$ref"],
            json!("#/$def/Tree")
        );
        assert_strict_valid(
            &rec_tools[0].input_schema,
            &[json!({"root": {"value": "a", "children": [{"value": "b", "children": []}]}})],
            &[
                json!({"root": {"value": "a", "children": [{"value": 1, "children": []}]}}),
                json!({"root": {"value": "a", "children": [{"value": "b"}]}}),
            ],
        );
    }

    #[test]
    fn strict_dangling_external_or_conflicting_ref_tables_fail_closed() {
        for schema in [
            json!({"type":"object","properties":{"p":{"$ref":"#/$defs/Missing"}},"required":["p"],"$defs":{"Other":{"type":"string"}}}),
            json!({"type":"object","properties":{"p":{"$ref":"https://example.com/s.json"}},"required":["p"]}),
            json!({"type":"object","properties":{"p":{"$ref":"#/$defs/A/properties/x"}},"required":["p"],"$defs":{"A":{"type":"object"}}}),
            json!({
                "type": "object",
                "properties": {"p": {"$ref": "#/$defs/A"}},
                "required": ["p"],
                "$defs": {"A": {"type": "string"}},
                "definitions": {"A": {"type": "string"}}
            }),
            json!({"type":"object","properties":{"p":{"$ref":"#/$defs/Bad~2Name"}},"required":["p"],"$defs":{"Bad~2Name":{"type":"string"}}}),
        ] {
            let mut tools = vec![tool("bad_ref", schema.clone())];
            assert!(!prepare_tools_for_strict_mode(&mut tools));
            assert_eq!(tools[0].strict, None);
            assert_eq!(tools[0].input_schema, schema);
        }
    }

    #[test]
    fn strict_anyof_only_without_sibling_constraints_and_typed_branches() {
        let clean = json!({
            "type": "object",
            "properties": {
                "u": {
                    "anyOf": [
                        {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
                        {"type": "object", "properties": {"b": {"type": "integer"}}, "required": ["b"]}
                    ]
                }
            },
            "required": ["u"]
        });
        let mut clean_tools = vec![tool("clean_anyof", clean)];
        assert!(prepare_tools_for_strict_mode(&mut clean_tools));
        assert_eq!(clean_tools[0].strict, Some(true));
        assert_strict_valid(
            &clean_tools[0].input_schema,
            &[json!({"u": {"a": "x"}}), json!({"u": {"b": 1}})],
            &[json!({"u": {"a": "x", "b": 1}}), json!({"u": {}})],
        );

        for bad_u in [
            json!({"type": "string", "anyOf": [{"type": "string"}, {"type": "string"}]}),
            json!({"anyOf": [{"$ref": "#/$def/A"}, {"type": "string"}]}),
            json!({"anyOf": [{"type": "string", "oneOf": [{"type": "string"}]}, {"type": "number"}]}),
        ] {
            let s = json!({
                "type": "object",
                "properties": {"u": bad_u},
                "required": ["u"],
                "$def": {"A": {"type": "string"}}
            });
            let mut tools = vec![tool("bad_anyof", s.clone())];
            assert!(!prepare_tools_for_strict_mode(&mut tools));
            assert_eq!(tools[0].strict, None);
            assert_eq!(tools[0].input_schema, s);
        }

        let root_anyof = json!({"anyOf": [{"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]}]});
        assert!(
            build_strict_tool_schema(&root_anyof).is_none(),
            "root anyOf refused"
        );
    }

    #[test]
    fn strict_const_multipleof_and_draft4_exclusive_conversion() {
        let schema = json!({
            "type": "object",
            "properties": {
                "mode": {"type": "string", "const": "read"},
                "n": {"type": "number", "minimum": 5, "exclusiveMinimum": true, "multipleOf": 0.5},
                "i": {"type": "integer", "maximum": 10, "exclusiveMaximum": false},
                "c": {"type": "integer", "const": 7}
            },
            "required": ["mode", "n", "i", "c"]
        });
        let mut tools = vec![tool("nums", schema.clone())];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let p = &tools[0].input_schema["properties"];
        assert_eq!(p["mode"], json!({"type": "string", "enum": ["read"]}));
        assert_eq!(p["n"]["exclusiveMinimum"], json!(5));
        assert!(p["n"].get("minimum").is_none());
        assert_eq!(p["n"]["multipleOf"], json!(0.5));
        assert_eq!(p["c"], json!({"type": "integer", "const": 7}));
        assert_eq!(p["i"]["maximum"], json!(10));
        assert!(p["i"].get("exclusiveMaximum").is_none());

        assert_strict_valid(
            &tools[0].input_schema,
            &[
                json!({"mode": "read", "n": 5.5, "i": 10, "c": 7}),
                json!({"mode": "read", "n": 5.5, "i": 0, "c": 7}),
            ],
            &[
                json!({"mode": "other", "n": 5.5, "i": 10, "c": 7}),
                json!({"mode": "read", "n": 5.0, "i": 10, "c": 7}),
                json!({"mode": "read", "n": 5.3, "i": 10, "c": 7}),
                json!({"mode": "read", "n": 5.5, "i": 11, "c": 7}),
                json!({"mode": "read", "n": 5.5, "i": 10, "c": 8}),
            ],
        );

        for bad_prop in [
            json!({"type": "string", "const": true}),
            json!({"type": "string", "const": "a", "enum": ["a", "b"]}),
            json!({"type": "number", "multipleOf": 0}),
            json!({"type": "number", "multipleOf": -1}),
            json!({"type": "integer", "multipleOf": 0.5}),
            json!({"type": "integer", "minimum": 1.5}),
        ] {
            let s = json!({"type": "object", "properties": {"p": bad_prop}, "required": ["p"]});
            let mut t = vec![tool("bad_num", s)];
            assert!(!prepare_tools_for_strict_mode(&mut t));
            assert_eq!(t[0].strict, None);
        }
    }

    #[test]
    fn strict_refusal_is_atomic_and_unusable_name_wall_preserves_schema() {
        let authored = json!({
            "type": "object",
            "properties": {
                "a_good": {"type": "string"},
                "z_bad": {"oneOf": [{"type": "string"}, {"type": "integer"}]}
            },
            "required": ["a_good", "z_bad"]
        });
        let mut tools = vec![tool("partial_test", authored.clone())];
        assert!(!prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, None);
        assert_eq!(
            tools[0].input_schema, authored,
            "no partial mutation leaks into input_schema"
        );
        assert_eq!(tools[0].description, "description of partial_test");

        // Explicit name wall refuses a clean schema by tool name.
        let clean = json!({"type": "object", "properties": {"status": {"type": "string"}}, "required": ["status"]});
        let mut named = vec![tool("update_goal", clean.clone())];
        assert!(!prepare_tools_for_strict_mode(&mut named));
        assert_eq!(named[0].strict, None);
        assert_eq!(named[0].input_schema, clean);

        // Author opt-out is untouched and leaves all_strict false.
        let mut opt_out = vec![tool("opted_out", clean.clone())];
        opt_out[0].strict = Some(false);
        assert!(!prepare_tools_for_strict_mode(&mut opt_out));
        assert_eq!(opt_out[0].strict, Some(false));
        assert_eq!(opt_out[0].input_schema, clean);
    }

    #[test]
    fn strict_property_names_colliding_with_keywords_and_literal_pins_untouched() {
        let literal_enum = json!([
            {"oneOf": [1, 2], "required": ["ghost"], "nullable": true},
            {"$ref": "#/$defs/DoesNotExist"}
        ]);
        let schema = json!({
            "type": "object",
            "properties": {
                "enum": {"type": "string"},
                "const": {"type": "string", "enum": literal_enum}
            },
            "required": ["enum", "const"]
        });
        // Second prop enum is non-string so refused cleanly; use valid string enum below.
        let mut bad_tools = vec![tool("k", schema)];
        assert!(!prepare_tools_for_strict_mode(&mut bad_tools));
        assert_eq!(bad_tools[0].strict, None);

        let clean = json!({
            "type": "object",
            "properties": {
                "enum": {"type": "string"},
                "$ref": {"type": "string"},
                "type": {"type": "string"},
                "default": {
                    "type": "string",
                    "enum": literal_enum_strings()
                }
            },
            "required": ["enum", "$ref", "type", "default"]
        });
        let mut tools = vec![tool("keyword_names", clean.clone())];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].strict, Some(true));
        assert_eq!(
            tools[0].input_schema["properties"]["default"]["enum"],
            literal_enum_strings()
        );
        assert_strict_valid(
            &tools[0].input_schema,
            &[json!({"enum": "a", "$ref": "b", "type": "c", "default": "x"})],
            &[
                json!({"enum": "a", "type": "c", "default": "x"}),
                json!({"enum": "a", "$ref": "b", "type": "c", "default": "bad"}),
            ],
        );

        // Non-strict sanitize() is completely untouched from base on an input:
        // strict shaping itself never calls generic sanitize.
        let mut plain = json!({"type": "object", "properties": {"p": {"anyOf": [{"type": "string"}, {"type": "null"}]}}});
        sanitize(&mut plain);
        assert!(
            plain["properties"]["p"].get("nullable").is_some(),
            "base generic sanitize unchanged"
        );
    }

    #[test]
    fn strict_dual_inclusive_and_numeric_exclusive_bounds_emit_both() {
        let valid_cases = [
            (
                json!({"type": "number", "minimum": 5, "exclusiveMinimum": 6}),
                json!({"minimum": 5, "exclusiveMinimum": 6}),
                json!({"p": 7}),
                vec![json!({"p": 6}), json!({"p": 5})],
            ),
            (
                json!({"type": "integer", "maximum": 10, "exclusiveMaximum": 6}),
                json!({"maximum": 10, "exclusiveMaximum": 6}),
                json!({"p": 5}),
                vec![json!({"p": 6}), json!({"p": 10})],
            ),
        ];
        for (node, expected_keys, good, bad_list) in valid_cases {
            let s = json!({"type": "object", "properties": {"p": node}, "required": ["p"]});
            let mut t = vec![tool("dual_bounds", s)];
            assert!(prepare_tools_for_strict_mode(&mut t));
            for key in expected_keys.as_object().unwrap().keys() {
                assert_eq!(
                    t[0].input_schema["properties"]["p"][key],
                    expected_keys[key]
                );
            }
            let invalid: Vec<Value> = bad_list;
            assert_strict_valid(&t[0].input_schema, &[good], &invalid);
        }

        for bad_node in [
            json!({"type": "number", "exclusiveMinimum": true}),
            json!({"type": "number", "minimum": "5", "exclusiveMinimum": 6}),
        ] {
            let s = json!({"type": "object", "properties": {"p": bad_node}, "required": ["p"]});
            let mut t = vec![tool("dual_bad", s.clone())];
            assert!(!prepare_tools_for_strict_mode(&mut t));
            assert_eq!(t[0].strict, None);
            assert_eq!(t[0].input_schema, s);
        }
    }

    fn literal_enum_strings() -> Value {
        json!(["x", "oneOf"])
    }

    #[test]
    fn strict_note_bounds_and_name_neutralization() {
        let mut props = Map::new();
        for i in 0..40 {
            props.insert(format!("opt{i:02}"), json!({"type": "string"}));
        }
        props.insert("odd`name\nline".to_string(), json!({"type": "string"}));
        let schema = Value::Object({
            let mut m = Map::new();
            m.insert("type".into(), json!("object"));
            m.insert("properties".into(), Value::Object(props));
            m.insert("required".into(), json!([]));
            m
        });
        let mut tools = vec![tool("many_opts", schema)];
        assert!(
            !prepare_tools_for_strict_mode(&mut tools),
            "all-optional root refused rather than zero-arg strict"
        );
        // Mixed required + many optional: strict passes and note stays bounded.
        // 40 optional removals -> 20 listed + exactly 20 omitted.
        let mut schema2 = tools[0].input_schema.clone();
        schema2["required"] = json!(["opt00"]);
        let mut tools2 = vec![tool("many_opts2", schema2)];
        assert!(prepare_tools_for_strict_mode(&mut tools2));
        assert_eq!(tools2[0].strict, Some(true));
        let note = tools2[0]
            .description
            .split_once("\n\n")
            .map(|(_, note)| note)
            .expect("note appended after original description");
        assert!(note.contains("(and 20 more)."), "exact remainder: {note}");
        assert!(
            !note.contains("and 21 more"),
            "no off-by-one remainder: {note}"
        );
        // Sanitized fragments sort BEFORE truncation: `odd'name line` leads
        // ('d' < 'p'), followed by `opt01`..`opt19` (19 labels = 20 total).
        let mut expected_labels = vec!["`odd'name line`".to_string()];
        expected_labels.extend((1..=19).map(|i| format!("`opt{i:02}`")));
        assert_eq!(
            note,
            format!(
                "Strict mode: these optional parameters were removed from the schema and must not be sent: {} (and 20 more).",
                expected_labels.join(", ")
            )
        );
        assert!(!note.contains('\n'), "no newline inside note labels");
        assert!(!note.contains('\u{202e}'), "no bidi override inside note");
        assert_eq!(note.matches('`').count(), 40, "balanced label delimiters");
        assert!(note.chars().count() < 4000);

        // Per-name truncation, backtick neutralization, and bidi/control chars.
        let long_name = format!("a_{}", "x".repeat(150));
        let mut special_props = Map::new();
        special_props.insert("must".to_string(), json!({"type": "string"}));
        special_props.insert(long_name.clone(), json!({"type": "string"}));
        special_props.insert("b`tick`c".to_string(), json!({"type": "string"}));
        special_props.insert("c\u{202e}\t\nname".to_string(), json!({"type": "string"}));
        let special_schema = json!({
            "type": "object",
            "properties": Value::Object(special_props),
            "required": ["must"]
        });
        let mut special_tools = vec![tool("special_names", special_schema)];
        assert!(prepare_tools_for_strict_mode(&mut special_tools));
        let special_note = special_tools[0]
            .description
            .split_once("\n\n")
            .map(|(_, note)| note)
            .expect("removal note present");
        let expected_long_label = format!("`a_{}…`", "x".repeat(118));
        assert!(
            special_note.contains(&expected_long_label),
            "exactly 120 chars plus ellipsis inside backticked label: {special_note}"
        );
        let long_inner = expected_long_label
            .trim_start_matches('`')
            .trim_end_matches('`');
        assert_eq!(long_inner.chars().count(), STRICT_NOTE_MAX_NAME_CHARS + 1);
        assert!(
            special_note.contains("`b'tick'c`"),
            "inner backtick replaced: {special_note}"
        );
        assert!(
            special_note.contains("`c   name`"),
            "U+202E, tab, and newline each mapped to one space: {special_note}"
        );
        assert!(!special_note.contains('\u{202e}'));
        assert!(!special_note.contains('\n'));
        assert_eq!(special_note.matches('`').count(), 6, "three closed labels");
    }

    #[test]
    fn strict_unusable_wall_matches_tool_names_only() {
        assert_eq!(
            STRICT_UNUSABLE_TOOLS,
            &[
                "Git",
                "Run",
                "bash",
                "notify",
                "read",
                "read_media",
                "start_registry_mcp_server",
                "todo_write",
                "update_goal",
            ]
        );
        let clean = json!({
            "type": "object",
            "properties": {
                "required_param": {"type": "string"},
                "optional_param": {"type": "string"}
            },
            "required": ["required_param"]
        });
        for name in STRICT_UNUSABLE_TOOLS {
            let mut tools = vec![tool(name, clean.clone())];
            let before_desc = tools[0].description.clone();
            let before_bytes = serde_json::to_string(&tools[0].input_schema).unwrap();
            assert!(
                !prepare_tools_for_strict_mode(&mut tools),
                "{name}: wall hit returns all_strict == false"
            );
            assert_eq!(tools[0].strict, None, "{name}: wall tool stays non-strict");
            assert_eq!(
                serde_json::to_string(&tools[0].input_schema).unwrap(),
                before_bytes,
                "{name}: schema byte-identical"
            );
            assert_eq!(
                tools[0].description, before_desc,
                "{name}: description unchanged"
            );
        }

        for removed in [
            "send_later",
            "agent",
            "Web",
            "agents/message",
            "agents/followup",
        ] {
            assert!(!STRICT_UNUSABLE_TOOLS.contains(&removed));
        }

        let leaf_schema = json!({
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer"},
                "offset": {"type": "integer"}
            },
            "required": ["query"]
        });
        let mut non_wall = vec![tool("search_index", leaf_schema)];
        assert!(prepare_tools_for_strict_mode(&mut non_wall));
        assert_eq!(non_wall[0].strict, Some(true));
        assert!(
            non_wall[0].input_schema["properties"]
                .get("limit")
                .is_none()
        );
        assert!(
            non_wall[0].input_schema["properties"]
                .get("offset")
                .is_none()
        );
        assert_eq!(non_wall[0].input_schema["required"], json!(["query"]));

        let mut wall_opt_out = vec![tool("bash", clean.clone())];
        wall_opt_out[0].strict = Some(false);
        assert!(!prepare_tools_for_strict_mode(&mut wall_opt_out));
        assert_eq!(wall_opt_out[0].strict, Some(false));
        assert_eq!(wall_opt_out[0].input_schema, clean);
    }

    #[test]
    fn strict_ref_fragment_escaping_round_trips_and_compiles() {
        let escaped = json!({
            "type": "object",
            "properties": {"item": {"$ref": "#/$defs/a~1b~0c"}},
            "required": ["item"],
            "$defs": {"a/b~c": {"type": "string", "enum": ["yes", "no"]}}
        });
        let mut tools = vec![tool("escaped_ref", escaped)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let shipped = &tools[0].input_schema;
        assert_eq!(
            shipped["properties"]["item"]["$ref"],
            json!("#/$def/a~1b~0c")
        );
        assert!(shipped["$def"].get("a/b~c").is_some());
        assert!(shipped["$def"].get("a~1b~0c").is_none());
        assert_strict_valid(
            shipped,
            &[json!({"item": "yes"})],
            &[json!({"item": "maybe"}), json!({})],
        );

        // `~01` decodes in `~1`-then-`~0` order to literal `~1`, never `/`.
        let tilde_escape = json!({
            "type": "object",
            "properties": {"item": {"$ref": "#/$defs/~01"}},
            "required": ["item"],
            "$defs": {"~1": {"type": "string", "enum": ["yes"]}}
        });
        let mut tilde_tools = vec![tool("tilde_ref", tilde_escape)];
        assert!(prepare_tools_for_strict_mode(&mut tilde_tools));
        let shipped = &tilde_tools[0].input_schema;
        assert_eq!(shipped["properties"]["item"]["$ref"], json!("#/$def/~01"));
        assert!(shipped["$def"].get("~1").is_some());
        assert!(shipped["$def"].get("1").is_none());
        assert_strict_valid(shipped, &[json!({"item": "yes"})], &[json!({"item": "/"})]);

        let sub_delims = json!({
            "type": "object",
            "properties": {"item": {"$ref": "#/$defs/a+b:c@d?e-f.g_h!$&'()*+,;="}},
            "required": ["item"],
            "$defs": {"a+b:c@d?e-f.g_h!$&'()*+,;=": {"type": "boolean"}}
        });
        let mut delim_tools = vec![tool("delim_ref", sub_delims)];
        assert!(prepare_tools_for_strict_mode(&mut delim_tools));
        assert_eq!(
            delim_tools[0].input_schema["properties"]["item"]["$ref"],
            json!("#/$def/a+b:c@d?e-f.g_h!$&'()*+,;=")
        );
        assert_strict_valid(
            &delim_tools[0].input_schema,
            &[json!({"item": true})],
            &[json!({"item": "true"})],
        );
    }

    #[test]
    fn strict_ref_rejects_non_fragment_chars_atomically() {
        for (token, def_key) in [
            ("a b", "a b"),
            ("é", "é"),
            ("a\nb", "a\nb"),
            ("a\tb", "a\tb"),
            ("a[b", "a[b"),
            ("a]b", "a]b"),
            ("a\"b", "a\"b"),
            ("a<b", "a<b"),
            ("a>b", "a>b"),
            ("a\\b", "a\\b"),
            ("a^b", "a^b"),
            ("a`b", "a`b"),
            ("a{b", "a{b"),
            ("a|b", "a|b"),
            ("a}b", "a}b"),
            ("a%20b", "a b"),
            ("a~2b", "a~2b"),
        ] {
            let mut defs = Map::new();
            defs.insert(def_key.to_string(), json!({"type": "string"}));
            let schema = json!({
                "type": "object",
                "properties": {"p": {"$ref": format!("#/$defs/{token}")}},
                "required": ["p"],
                "$defs": Value::Object(defs)
            });
            let mut tools = vec![tool("bad_ref_chars", schema)];
            let before_bytes = serde_json::to_string(&tools[0].input_schema).unwrap();
            let before_desc = tools[0].description.clone();
            assert!(
                !prepare_tools_for_strict_mode(&mut tools),
                "ref token {token:?} must refuse"
            );
            assert_eq!(tools[0].strict, None, "ref token {token:?}");
            assert_eq!(
                serde_json::to_string(&tools[0].input_schema).unwrap(),
                before_bytes,
                "ref token {token:?}: schema byte-identical"
            );
            assert_eq!(tools[0].description, before_desc, "ref token {token:?}");
        }
    }

    #[test]
    fn def_name_map_entries_named_default_count_structural_depth() {
        let mut deep = json!({"type": "string"});
        for _ in 0..40 {
            deep = json!({"type": "object", "properties": {"inner": deep}, "required": ["inner"]});
        }
        assert!(strict_value_depth_within(&deep, STRICT_MAX_VALUE_DEPTH));

        for entry_name in ["default", "enum"] {
            let mut def_table = Map::new();
            def_table.insert(entry_name.to_string(), deep.clone());
            let schema = json!({
                "type": "object",
                "properties": {"d": {"$ref": format!("#/$def/{entry_name}")}},
                "required": ["d"],
                "$def": Value::Object(def_table)
            });
            assert!(
                !schema_within_structural_depth_limit(&schema),
                "$def entry named {entry_name} must not be skipped as instance data"
            );
            let mut tools = vec![tool("deep_def_entry", schema)];
            let before_bytes = serde_json::to_string(&tools[0].input_schema).unwrap();
            let before_desc = tools[0].description.clone();
            assert!(!prepare_tools_for_strict_mode(&mut tools));
            assert_eq!(tools[0].strict, None);
            assert_eq!(
                serde_json::to_string(&tools[0].input_schema).unwrap(),
                before_bytes
            );
            assert_eq!(tools[0].description, before_desc);
        }

        // Same-depth control under a neutral definition name also fails.
        let neutral = json!({
            "type": "object",
            "properties": {"d": {"$ref": "#/$def/neutral"}},
            "required": ["d"],
            "$def": {"neutral": deep.clone()}
        });
        assert!(!schema_within_structural_depth_limit(&neutral));

        // Position-aware control: a real instance-data `default` payload of
        // the same depth is still exempt from structural depth counting.
        let instance_default = json!({
            "type": "object",
            "properties": {"p": {"type": "string", "default": deep}},
            "required": ["p"]
        });
        assert!(schema_within_structural_depth_limit(&instance_default));
    }

    #[test]
    fn definition_named_properties_shapes_with_correct_depth_accounting() {
        let shallow = json!({
            "type": "object",
            "properties": {"p": {"$ref": "#/$def/properties"}},
            "required": ["p"],
            "$def": {
                "properties": {
                    "type": "object",
                    "properties": {"x": {"type": "string"}},
                    "required": ["x"]
                }
            }
        });
        assert!(schema_within_structural_depth_limit(&shallow));
        let mut tools = vec![tool("properties_def", shallow)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(
            tools[0].input_schema["properties"]["p"]["$ref"],
            json!("#/$def/properties")
        );
        assert_strict_valid(
            &tools[0].input_schema,
            &[json!({"p": {"x": "ok"}})],
            &[json!({"p": {}}), json!({})],
        );

        let mut deep = json!({"type": "string"});
        for _ in 0..40 {
            deep = json!({"type": "object", "properties": {"inner": deep}, "required": ["inner"]});
        }
        let over_depth = json!({
            "type": "object",
            "properties": {"p": {"$ref": "#/$def/properties"}},
            "required": ["p"],
            "$def": {"properties": deep}
        });
        assert!(strict_value_depth_within(
            &over_depth,
            STRICT_MAX_VALUE_DEPTH
        ));
        assert!(!schema_within_structural_depth_limit(&over_depth));
    }

    #[test]
    fn strict_numeric_default_and_enum_follow_server_subset() {
        let clean = json!({
            "type": "object",
            "properties": {
                "n": {"type": "number", "default": 2.5},
                "i": {"type": "integer", "default": 3},
                "nullable_default": {"type": "number", "default": null}
            },
            "required": ["n", "i", "nullable_default"]
        });
        let mut tools = vec![tool("num_defaults", clean)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let props = &tools[0].input_schema["properties"];
        assert_eq!(props["n"]["default"], json!(2.5));
        assert_eq!(props["i"]["default"], json!(3));
        assert!(props["nullable_default"].get("default").is_none());
        assert_strict_valid(
            &tools[0].input_schema,
            &[json!({"n": 1.5, "i": 1, "nullable_default": 0})],
            &[json!({"n": "bad", "i": 1, "nullable_default": 0})],
        );

        for bad_prop in [
            json!({"type": "number", "default": "x"}),
            json!({"type": "number", "default": true}),
            json!({"type": "integer", "default": 1.5}),
            json!({"type": "integer", "default": u64::MAX}),
            json!({"type": "integer", "default": "3"}),
            json!({"type": "number", "enum": [1, 2, 3]}),
            json!({"type": "integer", "enum": [1, 2, 3]}),
        ] {
            let schema = json!({
                "type": "object",
                "properties": {"p": bad_prop},
                "required": ["p"]
            });
            let mut tools = vec![tool("bad_numeric", schema)];
            let before_bytes = serde_json::to_string(&tools[0].input_schema).unwrap();
            let before_desc = tools[0].description.clone();
            assert!(
                !prepare_tools_for_strict_mode(&mut tools),
                "must refuse numeric default/enum mismatch: {bad_prop}"
            );
            assert_eq!(tools[0].strict, None);
            assert_eq!(
                serde_json::to_string(&tools[0].input_schema).unwrap(),
                before_bytes
            );
            assert_eq!(tools[0].description, before_desc);
        }

        let string_enum = json!({
            "type": "object",
            "properties": {"s": {"type": "string", "enum": ["a", "b"], "default": "ignored-on-string"}},
            "required": ["s"]
        });
        let mut string_tools = vec![tool("string_enum_ok", string_enum)];
        assert!(prepare_tools_for_strict_mode(&mut string_tools));
        assert_eq!(
            string_tools[0].input_schema["properties"]["s"],
            json!({"type": "string", "enum": ["a", "b"]})
        );
        assert_strict_valid(
            &string_tools[0].input_schema,
            &[json!({"s": "a"})],
            &[json!({"s": "c"})],
        );
    }

    #[test]
    fn strict_annotations_emit_only_description_and_valid_numeric_default() {
        let schema = json!({
            "type": "object",
            "description": "root doc",
            "title": "root title",
            "$comment": "root comment",
            "default": {"root": true},
            "examples": [{"$ref": "#/$defs/Nope", "anyOf": [{"type": "null"}]}],
            "properties": {
                "s": {
                    "type": "string",
                    "description": "string doc",
                    "title": 42,
                    "$comment": "internal",
                    "examples": "not-an-array",
                    "default": {"$ref": "#/$defs/Missing", "type": "bogus", "oneOf": [{}, {}]}
                },
                "b": {
                    "type": "boolean",
                    "title": "bool title",
                    "$comment": 7,
                    "examples": [{"required": ["ghost"], "dependentRequired": {"a": ["b"]}}]
                },
                "arr": {
                    "type": "array",
                    "items": {"type": "string"},
                    "title": ["not", "string"],
                    "default": {"k": "v"}
                },
                "n": {"type": "number", "title": "num title", "examples": [1, 2], "default": 7},
                "u": {
                    "anyOf": [{"type": "string"}, {"type": "integer"}],
                    "description": "union doc",
                    "title": "union title",
                    "$comment": "union comment",
                    "default": "dropped union default",
                    "examples": ["dropped union example"]
                }
            },
            "required": ["s", "b", "arr", "n", "u"]
        });
        let mut tools = vec![tool("annotations", schema)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let shipped = &tools[0].input_schema;
        assert_eq!(shipped["description"], json!("root doc"));
        assert!(shipped.get("title").is_none());
        assert!(shipped.get("$comment").is_none());
        assert!(shipped.get("default").is_none());
        assert!(shipped.get("examples").is_none());

        let props = shipped["properties"].as_object().unwrap();
        assert_eq!(props["s"]["description"], json!("string doc"));
        assert!(props["s"].get("title").is_none());
        assert!(props["s"].get("default").is_none());
        assert!(props["s"].get("examples").is_none());
        for key in ["title", "$comment", "examples", "default"] {
            assert!(props["b"].get(key).is_none(), "b drops {key}");
            assert!(props["arr"].get(key).is_none(), "arr drops {key}");
            assert!(props["u"].get(key).is_none(), "u drops {key}");
        }
        assert_eq!(props["u"]["description"], json!("union doc"));
        assert_eq!(props["n"]["default"], json!(7));
        assert!(props["n"].get("title").is_none());
        assert!(props["n"].get("examples").is_none());

        assert_strict_valid(
            shipped,
            &[json!({"s": "x", "b": true, "arr": ["a"], "n": 1, "u": "ok"})],
            &[json!({"s": 1, "b": true, "arr": ["a"], "n": 1, "u": "ok"})],
        );

        for bad_node in [
            json!({"type": "string", "description": 42}),
            json!({"type": "number", "description": false}),
            json!({"type": "integer", "description": ["x"]}),
            json!({"type": "boolean", "description": null}),
            json!({"type": "array", "items": {"type": "string"}, "description": 1}),
            json!({
                "type": "object",
                "properties": {"x": {"type": "string"}},
                "required": ["x"],
                "description": {"nested": true}
            }),
            json!({"anyOf": [{"type": "string"}, {"type": "integer"}], "description": 3}),
        ] {
            let bad_schema = json!({
                "type": "object",
                "properties": {"p": bad_node},
                "required": ["p"]
            });
            let mut bad_tools = vec![tool("bad_desc", bad_schema)];
            let before_bytes = serde_json::to_string(&bad_tools[0].input_schema).unwrap();
            let before_desc = bad_tools[0].description.clone();
            assert!(!prepare_tools_for_strict_mode(&mut bad_tools));
            assert_eq!(bad_tools[0].strict, None);
            assert_eq!(
                serde_json::to_string(&bad_tools[0].input_schema).unwrap(),
                before_bytes
            );
            assert_eq!(bad_tools[0].description, before_desc);
        }
    }

    #[test]
    fn strict_whitelisted_string_formats_are_retained() {
        let schema = json!({
            "type": "object",
            "properties": {
                "email": {"type": "string", "format": "email"},
                "host": {"type": "string", "format": "hostname"},
                "v4": {"type": "string", "format": "ipv4"},
                "v6": {"type": "string", "format": "ipv6"},
                "id": {"type": "string", "format": "uuid"}
            },
            "required": ["email", "host", "v4", "v6", "id"]
        });
        let mut tools = vec![tool("formats", schema)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let props = &tools[0].input_schema["properties"];
        assert_eq!(props["email"]["format"], json!("email"));
        assert_eq!(props["host"]["format"], json!("hostname"));
        assert_eq!(props["v4"]["format"], json!("ipv4"));
        assert_eq!(props["v6"]["format"], json!("ipv6"));
        assert_eq!(props["id"]["format"], json!("uuid"));
        assert_strict_valid(
            &tools[0].input_schema,
            &[
                json!({"email": "a@b.co", "host": "example.com", "v4": "127.0.0.1", "v6": "::1", "id": "550e8400-e29b-41d4-a716-446655440000"}),
            ],
            &[json!({"email": 1})],
        );
    }

    #[test]
    fn strict_dangling_required_and_partial_removal_fail_atomically() {
        let dangling = json!({
            "type": "object",
            "properties": {"p": {"type": "string"}},
            "required": ["p", "ghost"]
        });
        let mut dangling_tools = vec![tool("dangling_required", dangling)];
        let before_bytes = serde_json::to_string(&dangling_tools[0].input_schema).unwrap();
        let before_desc = dangling_tools[0].description.clone();
        assert!(!prepare_tools_for_strict_mode(&mut dangling_tools));
        assert_eq!(dangling_tools[0].strict, None);
        assert_eq!(
            serde_json::to_string(&dangling_tools[0].input_schema).unwrap(),
            before_bytes
        );
        assert_eq!(dangling_tools[0].description, before_desc);

        // `a_opt` sorts before `z_bad` and is visited (removed into the
        // builder's pending list) before `z_bad` refuses; nothing may leak.
        let partial = json!({
            "type": "object",
            "properties": {
                "a_opt": {"type": "string"},
                "z_bad": {"oneOf": [{"type": "string"}, {"type": "integer"}]}
            },
            "required": ["z_bad"]
        });
        let mut partial_tools = vec![tool("partial_atomic", partial)];
        let original_tool = partial_tools[0].clone();
        assert!(!prepare_tools_for_strict_mode(&mut partial_tools));
        assert_eq!(partial_tools[0].strict, original_tool.strict);
        assert_eq!(partial_tools[0].description, original_tool.description);
        assert_eq!(
            serde_json::to_string(&partial_tools[0].input_schema).unwrap(),
            serde_json::to_string(&original_tool.input_schema).unwrap()
        );
    }

    #[test]
    fn strict_output_bytes_are_deterministic_across_input_insertion_order() {
        fn build(reverse: bool) -> Value {
            let prop_pairs = [
                ("z_prop", json!({"$ref": "#/$defs/Zeta"})),
                ("a_prop", json!({"$ref": "#/$defs/Alpha"})),
                ("m_opt", json!({"type": "integer"})),
            ];
            let def_pairs = [
                ("Zeta", json!({"type": "integer"})),
                ("Alpha", json!({"type": "boolean"})),
            ];
            let mut props = Map::new();
            let mut defs = Map::new();
            let order: Vec<usize> = if reverse {
                vec![2, 1, 0]
            } else {
                vec![0, 1, 2]
            };
            for index in &order {
                props.insert(
                    prop_pairs[*index].0.to_string(),
                    prop_pairs[*index].1.clone(),
                );
            }
            let def_order: Vec<usize> = if reverse { vec![0, 1] } else { vec![1, 0] };
            for index in def_order {
                defs.insert(def_pairs[index].0.to_string(), def_pairs[index].1.clone());
            }
            json!({
                "type": "object",
                "properties": Value::Object(props),
                "required": ["z_prop", "a_prop"],
                "$defs": Value::Object(defs)
            })
        }

        let mut first = vec![tool("det_tool", build(false))];
        let mut second = vec![tool("det_tool", build(true))];
        assert_ne!(
            serde_json::to_string(&first[0].input_schema).unwrap(),
            serde_json::to_string(&second[0].input_schema).unwrap(),
            "preserve_order keeps raw insertion order distinct before shaping"
        );
        assert!(prepare_tools_for_strict_mode(&mut first));
        assert!(prepare_tools_for_strict_mode(&mut second));
        assert_eq!(
            serde_json::to_string(&first[0].input_schema).unwrap(),
            serde_json::to_string(&second[0].input_schema).unwrap()
        );
        assert_eq!(first[0].description, second[0].description);
        let def_keys: Vec<&str> = first[0].input_schema["$def"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(def_keys, vec!["Alpha", "Zeta"]);
    }

    #[test]
    fn strict_read_media_wall_preserves_clean_zoom_schema() {
        let schema = json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "crop": {
                    "type": "object",
                    "properties": {
                        "x": {"type": "integer"},
                        "y": {"type": "integer"}
                    },
                    "required": ["x", "y"]
                },
                "detail": {"type": "string", "enum": ["auto", "low", "high", "original"]}
            },
            "required": ["path"],
            "additionalProperties": false
        });
        let mut non_wall_name = vec![tool("renamed_clean_media", schema.clone())];
        assert!(prepare_tools_for_strict_mode(&mut non_wall_name));
        assert_eq!(non_wall_name[0].strict, Some(true));

        let mut media_tools = vec![tool("read_media", schema.clone())];
        assert!(!prepare_tools_for_strict_mode(&mut media_tools));
        assert_eq!(media_tools[0].strict, None);
        assert_eq!(media_tools[0].input_schema, schema);
    }

    #[test]
    fn strict_ref_annotation_siblings_dropped_constraints_refuse() {
        let schema = json!({
            "type": "object",
            "properties": {
                "item": {
                    "$ref": "#/$defs/Item",
                    "description": "item doc",
                    "title": "item title",
                    "$comment": "comment",
                    "default": {"a": "ignored"},
                    "examples": [{"a": "ignored"}]
                }
            },
            "required": ["item"],
            "$defs": {
                "Item": {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"]
                }
            }
        });
        let mut tools = vec![tool("ref_ann", schema)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(
            tools[0].input_schema["properties"]["item"],
            json!({"$ref": "#/$def/Item"})
        );
        assert_strict_valid(
            &tools[0].input_schema,
            &[json!({"item": {"a": "ok"}})],
            &[json!({"item": {}}), json!({"item": {"a": "ok", "b": 1}})],
        );

        for key in [
            "type",
            "enum",
            "const",
            "pattern",
            "minimum",
            "additionalProperties",
        ] {
            let mut constraint = Map::new();
            constraint.insert("$ref".into(), json!("#/$defs/Item"));
            let val = match key {
                "type" => json!("object"),
                "enum" => json!(["x"]),
                "const" => json!("x"),
                "pattern" => json!("^a$"),
                "minimum" => json!(1),
                _ => json!(false),
            };
            constraint.insert(key.into(), val);
            let bad = json!({
                "type": "object",
                "properties": {"item": Value::Object(constraint)},
                "required": ["item"],
                "$def": {"Item": {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]}}
            });
            let mut bad_tools = vec![tool("ref_constraint", bad.clone())];
            assert!(
                !prepare_tools_for_strict_mode(&mut bad_tools),
                "constraint sibling {key} must refuse"
            );
            assert_eq!(bad_tools[0].input_schema, bad);
            assert_eq!(bad_tools[0].strict, None);
        }
    }

    #[test]
    fn strict_bare_ref_definition_bodies_fail_closed() {
        for (label, defs, prop_ref) in [
            ("self cycle", json!({"A": {"$ref": "#/$def/A"}}), "#/$def/A"),
            (
                "mutual cycle",
                json!({"A": {"$ref": "#/$def/B"}, "B": {"$ref": "#/$def/A"}}),
                "#/$def/A",
            ),
            (
                "alias chain",
                json!({"Alias": {"$ref": "#/$defs/Real"}, "Real": {"type": "string"}}),
                "#/$def/Alias",
            ),
        ] {
            let schema = json!({
                "type": "object",
                "properties": {"p": {"$ref": prop_ref}},
                "required": ["p"],
                "$def": defs
            });
            let mut tools = vec![tool("ref_alias", schema.clone())];
            assert!(
                !prepare_tools_for_strict_mode(&mut tools),
                "{label} must refuse"
            );
            assert_eq!(tools[0].input_schema, schema, "{label} input unchanged");
            assert_eq!(tools[0].strict, None);
        }
    }

    #[test]
    fn strict_whole_value_depth_cap_bounds_literal_defaults() {
        let nested_array = |depth: usize| {
            let mut value = Value::String("leaf".to_string());
            for _ in 0..depth {
                value = Value::Array(vec![value]);
            }
            value
        };
        let schema_for = |default_value: Value| {
            json!({
                "type": "object",
                "properties": {"p": {"type": "string", "default": default_value}},
                "required": ["p"]
            })
        };
        let shallow_default = schema_for(nested_array(100));
        assert!(build_strict_tool_schema(&shallow_default).is_some());

        let deep_default = schema_for(nested_array(STRICT_MAX_VALUE_DEPTH + 20));
        let mut tools = vec![tool("deep_default", deep_default.clone())];
        assert!(!prepare_tools_for_strict_mode(&mut tools));
        assert_eq!(tools[0].input_schema, deep_default);
        assert_eq!(tools[0].strict, None);
    }

    #[test]
    fn strict_removal_note_dedupes_labels_and_neutralizes_remaining_format_chars() {
        let schema = json!({
            "type": "object",
            "properties": {
                "a.b": {"type": "string"},
                "d\u{61c}x\u{ad}y": {"type": "string"},
                "a": {
                    "type": "object",
                    "properties": {
                        "c": {"type": "string"},
                        "b": {"type": "string"}
                    },
                    "required": ["c"]
                }
            },
            "required": ["a"]
        });
        let mut tools = vec![tool("dedup_note", schema)];
        assert!(prepare_tools_for_strict_mode(&mut tools));
        let note = tools[0].description.split_once("\n\n").unwrap().1;
        assert_eq!(
            note.matches('`').count(),
            4,
            "two distinct deduped labels: {note}"
        );
        assert!(note.contains("`a.b`"), "{note}");
        assert!(note.contains("`d x y`"), "{note}");
        assert!(
            !note.contains('\u{61c}') && !note.contains('\u{ad}'),
            "{note}"
        );
        assert!(
            note.ends_with('.'),
            "no remainder suffix for 2 labels: {note}"
        );
    }
}
