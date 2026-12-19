//! Byte-level canonicalization of JSON Schema for prefix-cache stability.
//!
//! When MCP servers return tool schemas, the field order within each schema
//! object and the order of entries in `required` / `dependentRequired` arrays
//! can vary across reconnections. This module normalizes those orderings so
//! that two logically equivalent schemas always produce identical bytes after
//! serialization.
//!
//! The approach mirrors `reasonix/internal/provider/schema_canonicalize.go`:
//!
//! 1. Sort every `"required"` array alphabetically.
//! 2. Sort every `"dependentRequired"` sub-array alphabetically.
//! 3. Walk every nested object and array.
//!
//! `serde_json::Value::Object` uses `IndexMap` when `preserve_order` is
//! enabled (which this crate does). We therefore rebuild the map with sorted
//! keys to guarantee deterministic key ordering.

use serde_json::{Map, Value};

/// Keys whose values carry INSTANCE data, not schema: an object under them is
/// a literal argument, and a `required` key inside that literal is plugin
/// data. Sorting its array or rebuilding its keys rewrites the only permitted
/// value — `enum: [{"required": ["b","a"]}]` advertised as `["a","b"]`
/// excludes the argument the plugin declared — so these subtrees are skipped
/// entirely. Their bytes come from the manifest verbatim on every reconnect,
/// so prefix-cache stability is preserved (review 5915330170, the registry
/// companion to the sanitizer's instance-data rule; `examples` joined the
/// sanitizer's skip set in round 13 and the canonicalizer — which runs right
/// after it on the registry lane — takes the same set in round 17: sorting an
/// example payload's `required` rewrote the byte-for-byte literal the
/// sanitizer had just preserved; round 25 adds the singular `example`
/// spelling the sanitizer's literal-key line already carries).
const INSTANCE_DATA_KEYS: &[&str] = &["enum", "const", "default", "examples", "example"];

/// Keys whose values are name→schema maps. Their keys are names, not
/// keywords, so a property literally named `enum` is NOT instance data —
/// its schema must still canonicalize (two schemas differing only in
/// `properties.enum.required` order otherwise keep different bytes,
/// regressing the cache-stability contract, review 5986025535). The
/// traversal is EXCLUSIVE: each map value is walked as a schema node once,
/// the map's own keys are sorted explicitly, and the map is never re-entered
/// as a schema node — falling through to the generic recursion re-dispatched
/// its names as keywords (a property named `properties` descending into its
/// enum literal and reordering `required`, reviews 5986731697/5986738054),
/// and nested name maps were visited twice per level (work exponential in
/// depth). `dependentSchemas` is included: its keys are dependency TRIGGER
/// names, and a trigger literally named `properties` used to dispatch as the
/// keyword and walk the dependency schema's const literal as a schema
/// (review 5987169388).
const NAME_MAP_KEYS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "$def",
    "definitions",
    "dependentSchemas",
    "dependencies",
];

/// One unit of work on the explicit stack.
enum Step {
    /// Canonicalize this value; the result is pushed onto `results`.
    Node(Value),
    /// Assemble an object from these slots, popping one `results` entry per
    /// pending slot in slot order, then sorting the keys.
    Object(Vec<(String, Slot)>),
    /// Assemble a name→schema map from these names, popping one `results`
    /// entry per name in order, then sorting the names. The map is never
    /// re-entered as a schema node, so its names are never dispatched as
    /// keywords.
    NameMap(Vec<String>),
    /// Assemble an array from `len` `results` entries, preserving order.
    Array(usize),
}

/// An object entry whose value is already final, or one a child node still
/// has to produce.
enum Slot {
    Ready(Value),
    Pending,
}

/// Canonicalize a JSON Schema value in-place.
///
/// After canonicalization, two schemas that are semantically equivalent
/// (same keys, same `required` set, same `dependentRequired` sets) will
/// serialize to byte-identical JSON regardless of the original field or
/// array order.
///
/// The walk is ITERATIVE — an explicit work stack plus a result stack — so a
/// schema of any depth canonicalizes without consuming call-stack frames.
/// That is what lets the registry canonicalize an over-depth MCP schema
/// instead of skipping it (which used to ship raw key/`required` order and
/// let an order-varying server move the session-pinned tools prefix after a
/// re-attach). Output is byte-for-byte identical to the previous recursive
/// implementation for every schema it handled.
pub fn canonicalize_schema(value: &mut Value) {
    let mut results: Vec<Value> = Vec::new();
    let mut stack: Vec<Step> = vec![Step::Node(std::mem::take(value))];
    while let Some(step) = stack.pop() {
        match step {
            Step::Node(Value::Object(mut map)) => {
                // Sort `required` arrays (they are sets per JSON Schema spec).
                if let Some(Value::Array(req)) = map.get_mut("required") {
                    sort_string_array(req);
                }
                // Sort `dependentRequired` sub-arrays.
                if let Some(Value::Object(deps)) = map.get_mut("dependentRequired") {
                    for dep_value in deps.values_mut() {
                        if let Value::Array(arr) = dep_value {
                            sort_string_array(arr);
                        }
                    }
                }
                // Classify every entry and collect the children that still
                // need a node walk. The frame is pushed BELOW its children so
                // it is popped only once every child result exists.
                let mut slots: Vec<(String, Slot)> = Vec::with_capacity(map.len());
                let mut children: Vec<Step> = Vec::new();
                for (key, child) in std::mem::take(&mut map) {
                    if INSTANCE_DATA_KEYS.contains(&key.as_str()) {
                        // Instance data: never walked, never rewritten.
                        slots.push((key, Slot::Ready(child)));
                    } else if NAME_MAP_KEYS.contains(&key.as_str()) {
                        match child {
                            // A name→schema map: every value is a schema node
                            // and the names sort as plain keys. It gets its
                            // own frame so it stays a map of its own instead
                            // of being flattened into this node.
                            Value::Object(name_map) => {
                                let mut names = Vec::with_capacity(name_map.len());
                                let mut prop_schemas = Vec::with_capacity(name_map.len());
                                for (name, prop_schema) in name_map {
                                    names.push(name);
                                    prop_schemas.push(prop_schema);
                                }
                                slots.push((key, Slot::Pending));
                                children.push(Step::NameMap(names));
                                for prop_schema in prop_schemas {
                                    children.push(Step::Node(prop_schema));
                                }
                            }
                            // A name-map keyword carrying a non-object value
                            // takes the generic walk, as before.
                            other => {
                                slots.push((key, Slot::Pending));
                                children.push(Step::Node(other));
                            }
                        }
                    } else {
                        slots.push((key, Slot::Pending));
                        children.push(Step::Node(child));
                    }
                }
                stack.push(Step::Object(slots));
                for child in children {
                    stack.push(child);
                }
            }
            Step::Node(Value::Array(arr)) => {
                let len = arr.len();
                stack.push(Step::Array(len));
                for item in arr {
                    stack.push(Step::Node(item));
                }
            }
            Step::Node(other) => results.push(other),
            Step::Object(slots) => {
                let mut entries: Vec<(String, Value)> = Vec::with_capacity(slots.len());
                for (key, slot) in slots {
                    let child = match slot {
                        Slot::Ready(child) => child,
                        Slot::Pending => results
                            .pop()
                            .expect("every pending slot has a completed child result"),
                    };
                    entries.push((key, child));
                }
                // Rebuild the map with sorted keys so serialization is
                // deterministic. serde_json::Map backed by IndexMap
                // (preserve_order) keeps insertion order.
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                let mut map = Map::new();
                for (key, child) in entries {
                    map.insert(key, child);
                }
                results.push(Value::Object(map));
            }
            Step::NameMap(names) => {
                let mut entries: Vec<(String, Value)> = Vec::with_capacity(names.len());
                for name in names {
                    let prop_schema = results
                        .pop()
                        .expect("every name-map value has a completed result");
                    entries.push((name, prop_schema));
                }
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                let mut map = Map::new();
                for (name, prop_schema) in entries {
                    map.insert(name, prop_schema);
                }
                results.push(Value::Object(map));
            }
            Step::Array(len) => {
                // Children are pushed in element order, so the first one
                // completes last and sits on top of `results`: popping
                // `len` times restores the original array order.
                let mut items: Vec<Value> = Vec::with_capacity(len);
                for _ in 0..len {
                    items.push(
                        results
                            .pop()
                            .expect("every array element has a completed result"),
                    );
                }
                results.push(Value::Array(items));
            }
        }
    }
    *value = results
        .pop()
        .expect("the root node's result is on the result stack");
}

/// Sort a JSON array of string values alphabetically in-place.
///
/// Non-string entries are left at the end in their original relative order.
fn sort_string_array(arr: &mut [Value]) {
    arr.sort_by(|a, b| match (a.as_str(), b.as_str()) {
        (Some(x), Some(y)) => x.cmp(y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn examples_literals_are_instance_data_and_keep_their_bytes() {
        // `examples`/`example` are instance data like `enum`/`const`/
        // `default` (round 25): an object literal under them is plugin
        // data whose key order and array order are the only permitted
        // bytes, so canonicalize must not reorder them. The sanitizer's
        // byte-for-byte example pins cover sanitize alone; this pin covers
        // the registry chain (sanitize → canonicalize) those pins skipped.
        let mut schema = json!({
            "type": "object",
            "required": ["z", "a"],
            "properties": {
                "q": {
                    "type": "string",
                    "examples": [{"b": 1, "a": [2, 1]}]
                }
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(schema["required"], json!(["a", "z"]));
        assert_eq!(
            schema["properties"]["q"]["examples"],
            json!([{"b": 1, "a": [2, 1]}]),
            "the examples literal keeps manifest order verbatim"
        );
    }

    #[test]
    fn singular_example_literal_keeps_its_bytes_verbatim() {
        // The singular `example` spelling is instance data too (round 25);
        // its payload object's key order, nested array order, and a literal
        // `required` key must all stay byte-for-byte manifest data.
        let mut schema = json!({
            "type": "object",
            "required": ["z", "a"],
            "properties": {
                "q": {
                    "type": "string",
                    "example": {"required": ["b", "a"], "mode": {"sorted": ["y", "x"]}}
                }
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            serde_json::to_string(&schema["properties"]["q"]["example"]).unwrap(),
            r#"{"required":["b","a"],"mode":{"sorted":["y","x"]}}"#,
            "the singular example payload keeps manifest order verbatim: {schema}"
        );
        assert_eq!(schema["required"], json!(["a", "z"]));
    }

    #[test]
    fn definition_named_example_inside_def_is_a_schema_not_literal_data() {
        // `$def` is a name->schema map like `$defs`; a definition NAMED
        // `example` is a definition name, not the singular instance-data
        // keyword. Leaving `$def` out of NAME_MAP_KEYS dispatched that entry
        // as literal data, so equivalent definitions kept different bytes.
        let mut a = json!({
            "type": "object",
            "$def": {
                "example": {"type": "object", "required": ["z", "a"]},
                "other": {"type": "string", "required": ["q", "p"]}
            },
            "required": ["b", "a"]
        });
        let mut b = json!({
            "$def": {
                "other": {"required": ["p", "q"], "type": "string"},
                "example": {"required": ["a", "z"], "type": "object"}
            },
            "type": "object",
            "required": ["a", "b"]
        });
        canonicalize_schema(&mut a);
        canonicalize_schema(&mut b);
        assert_eq!(
            a["$def"]["example"]["required"],
            json!(["a", "z"]),
            "the definition named example must canonicalize as a schema"
        );
        assert_eq!(a["$def"]["other"]["required"], json!(["p", "q"]));
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
            "equivalent $def maps with an example-named definition must serialize identically"
        );
    }

    #[test]
    fn sorts_required_array() {
        let mut schema = json!({
            "type": "object",
            "required": ["z", "a", "m"],
            "properties": {}
        });
        canonicalize_schema(&mut schema);
        assert_eq!(schema["required"], json!(["a", "m", "z"]));
    }

    #[test]
    fn equivalent_ordering_matches() {
        // Two schemas that differ only in field order and required order
        // must serialize to identical bytes.
        let mut a = json!({
            "required": ["b", "a"],
            "properties": {"x": {}, "y": {}},
            "type": "object"
        });
        let mut b = json!({
            "type": "object",
            "properties": {"y": {}, "x": {}},
            "required": ["a", "b"]
        });
        canonicalize_schema(&mut a);
        canonicalize_schema(&mut b);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
            "logically equivalent schemas must produce identical bytes"
        );
    }

    #[test]
    fn property_named_enum_still_canonicalizes() {
        // Review 5986025535 (P3): `enum` inside the properties map is a
        // property NAME, not the instance-data keyword. The name-blind skip
        // left such property schemas uncanonicalized, so two schemas
        // differing only in `properties.enum.required` order kept different
        // bytes. The map's values are walked as schema nodes; the
        // literal-data exclusions stay at schema-node level.
        let mut a = json!({
            "type": "object",
            "properties": {"enum": {"required": ["b", "a"], "type": "array"}}
        });
        let mut b = json!({
            "type": "object",
            "properties": {"enum": {"type": "array", "required": ["a", "b"]}}
        });
        canonicalize_schema(&mut a);
        canonicalize_schema(&mut b);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
            "schemas differing only in properties.enum.required order must match byte-for-byte"
        );
        assert_eq!(
            a["properties"]["enum"]["required"],
            json!(["a", "b"]),
            "the property schema's required order is canonicalized"
        );
    }

    #[test]
    fn keyword_named_property_keeps_its_enum_literal_verbatim() {
        // Reviews 5986731697/5986738054: a property literally named
        // `properties` is a NAME — falling through to the generic recursion
        // after the value walk re-entered the map, redispatched the name as
        // the keyword, and reordered the enum literal's `required`. The
        // traversal is exclusive: the literal stays byte-for-byte and the
        // name keys still sort.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "properties": {"enum": [{"required": ["b", "a"]}]}
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["properties"]["properties"]["enum"],
            json!([{"required": ["b", "a"]}]),
            "the enum literal under a property named `properties` must stay verbatim: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the canonicalized schema must compile");
        assert!(
            validator.is_valid(&json!({"properties": {"required": ["b", "a"]}})),
            "the original enum-admitted argument must stay valid: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({"properties": {"required": ["a"]}})),
            "the reordered-admission value must stay rejected: {schema}"
        );
    }

    #[test]
    fn sorts_name_map_keys_without_keyword_dispatch() {
        // The name map's own keys (property names) sort deterministically;
        // sorting must not interpret them as keywords.
        let mut schema = json!({
            "type": "object",
            "properties": {
                "zeta": {"type": "string"},
                "alpha": {"type": "string"}
            }
        });
        canonicalize_schema(&mut schema);
        let keys: Vec<&String> = schema["properties"]
            .as_object()
            .expect("map")
            .keys()
            .collect();
        assert_eq!(
            keys,
            vec!["alpha", "zeta"],
            "name-map keys sort for stable bytes"
        );
    }

    #[test]
    fn dependency_trigger_named_properties_keeps_dep_schema_const_verbatim() {
        // Review 5987169388: `dependentSchemas` is itself a name→schema
        // map, and its keys are dependency TRIGGER names. A trigger
        // literally named `properties` dispatched as the keyword, and the
        // dependency schema's const literal was walked as a schema — its
        // `required` reordered, rejecting the originally allowed value.
        let mut schema = json!({
            "type": "object",
            "properties": {"properties": {}, "required": {}},
            "dependentSchemas": {
                "properties": {
                    "const": {"properties": true, "required": ["b", "a"]}
                }
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["dependentSchemas"]["properties"]["const"],
            json!({"properties": true, "required": ["b", "a"]}),
            "the dependency schema's const literal must stay verbatim: {schema}"
        );
        let validator = jsonschema::options()
            .with_draft(jsonschema::Draft::Draft202012)
            .build(&schema)
            .expect("the canonicalized schema must compile");
        // The dependency applies when the instance carries the trigger key
        // `properties`, and its const constrains the WHOLE instance — so
        // the const-admitted instance is exactly the const value itself.
        assert!(
            validator.is_valid(&json!({
                "properties": true,
                "required": ["b", "a"]
            })),
            "the original const-admitted argument must stay valid: {schema}"
        );
        assert!(
            !validator.is_valid(&json!({
                "properties": true,
                "required": ["a"]
            })),
            "the reordered-admission value must stay rejected: {schema}"
        );
    }

    #[test]
    fn sorts_dependent_required() {
        let mut schema = json!({
            "type": "object",
            "dependentRequired": {
                "x": ["z", "a"],
                "y": ["m", "b"]
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(schema["dependentRequired"]["x"], json!(["a", "z"]));
        assert_eq!(schema["dependentRequired"]["y"], json!(["b", "m"]));
    }

    #[test]
    fn recursive_into_properties() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "nested": {
                    "type": "object",
                    "required": ["z", "a"],
                    "properties": {}
                }
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["properties"]["nested"]["required"],
            json!(["a", "z"])
        );
    }

    #[test]
    fn preserves_non_required_array_order() {
        // Arrays that are not `required` or `dependentRequired` should
        // keep their semantic order (e.g. enum values, oneOf items).
        let mut schema = json!({
            "type": "string",
            "enum": ["z", "a", "m"]
        });
        canonicalize_schema(&mut schema);
        assert_eq!(schema["enum"], json!(["z", "a", "m"]));
    }

    #[test]
    fn handles_empty_schema() {
        let mut schema = json!({});
        canonicalize_schema(&mut schema);
        assert_eq!(schema, json!({}));
    }

    #[test]
    fn handles_deeply_nested() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "level1": {
                    "type": "object",
                    "properties": {
                        "level2": {
                            "type": "object",
                            "required": ["z", "a"]
                        }
                    }
                }
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["properties"]["level1"]["properties"]["level2"]["required"],
            json!(["a", "z"])
        );
    }

    #[test]
    fn key_order_is_alphabetical_after_canonicalize() {
        let mut schema = json!({
            "z_field": 1,
            "a_field": 2,
            "m_field": 3
        });
        canonicalize_schema(&mut schema);
        let keys: Vec<&str> = schema
            .as_object()
            .unwrap()
            .keys()
            .map(|s| s.as_str())
            .collect();
        assert_eq!(keys, vec!["a_field", "m_field", "z_field"]);
    }

    #[test]
    fn enum_literal_data_is_never_sorted_or_key_rebuilt() {
        // `enum`/`const`/`default` carry instance data: an object literal
        // under them is a permitted ARGUMENT, and a `required` key inside
        // it is plugin data. Sorting the array rewrote the only permitted
        // value — `{"required": ["b","a"]}` advertised as
        // `{"required": ["a","b"]}` excludes the argument the plugin
        // declared (review 5915330170) — so the canonicalizer must leave
        // these subtrees byte-identical while still sorting the schema's
        // own contract arrays.
        let mut schema = json!({
            "type": "object",
            "required": ["zeta", "alpha"],
            "properties": {
                "required": {
                    "type": "array",
                    "items": {"type": "string"}
                }
            },
            "enum": [
                {"required": ["b", "a"], "mode": {"nested": ["y", "x"]}},
                {"other": ["q", "p"]}
            ],
            "const": {"required": ["d", "c"]},
            "default": {"sorted": ["k", "j"]}
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["required"],
            json!(["alpha", "zeta"]),
            "the schema's own required set is still canonicalized"
        );
        assert_eq!(
            schema["enum"][0]["required"],
            json!(["b", "a"]),
            "the enum literal's data array must keep its declared order"
        );
        assert_eq!(
            schema["enum"][0]["mode"]["nested"],
            json!(["y", "x"]),
            "nested data arrays inside the literal stay untouched"
        );
        assert_eq!(schema["enum"][1]["other"], json!(["q", "p"]));
        assert_eq!(schema["const"]["required"], json!(["d", "c"]));
        assert_eq!(schema["default"]["sorted"], json!(["k", "j"]));
    }

    #[test]
    fn examples_payloads_stay_byte_verbatim() {
        // Round 13 made `examples` instance data in every sanitizer walk
        // (its payloads reach the wire byte-for-byte); the canonicalizer —
        // which runs right after sanitize on the registry lane — kept
        // sorting example payloads' `required` arrays and rebuilding their
        // keys, rewriting the literal the sanitizer had just preserved
        // (round-17 review). The subtree must stay verbatim while the
        // schema's own contract arrays still canonicalize.
        let mut schema = json!({
            "type": "object",
            "required": ["zeta", "alpha"],
            "examples": [
                {"required": ["b", "a"], "mode": {"sorted": ["y", "x"]}},
                {"query": "z", "other": 1}
            ]
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["required"],
            json!(["alpha", "zeta"]),
            "the schema's own required set is still canonicalized"
        );
        assert_eq!(
            schema["examples"][0]["required"],
            json!(["b", "a"]),
            "the example payload's required array keeps its declared order"
        );
        assert_eq!(
            serde_json::to_string(&schema["examples"][1]).unwrap(),
            r#"{"query":"z","other":1}"#,
            "the example payload's key order is not rebuilt: {schema}"
        );
        assert_eq!(
            schema["examples"][0]["mode"]["sorted"],
            json!(["y", "x"]),
            "nested data arrays inside the example stay untouched"
        );
    }

    #[test]
    fn draft07_dependency_schemas_canonicalize_despite_instance_named_triggers() {
        // draft-07 `dependencies` entries are keyed by TRIGGER names, so an
        // entry keyed `enum` used to hit the instance-data skip in the
        // generic recursion and its schema was never canonicalized — two
        // orderings of the same dependency kept different bytes across
        // reconnects (round-17 review; the sanitizer's six walks got the
        // dependencies name-map arm in round 15).
        let mut a = json!({
            "type": "object",
            "dependencies": {
                "enum": {"const": {"x": 1}, "required": ["b", "a"]}
            }
        });
        let mut b = json!({
            "type": "object",
            "dependencies": {
                "enum": {"required": ["a", "b"], "const": {"x": 1}}
            }
        });
        canonicalize_schema(&mut a);
        canonicalize_schema(&mut b);
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap(),
            "logically equivalent dependency schemas must produce identical bytes"
        );
        assert_eq!(
            a["dependencies"]["enum"]["const"],
            json!({"x": 1}),
            "the dependency's const literal stays verbatim: {a}"
        );
        assert_eq!(
            a["dependencies"]["enum"]["required"],
            json!(["a", "b"]),
            "the dependency schema's required order is canonicalized"
        );
    }

    #[test]
    fn over_depth_schema_canonicalizes_without_recursion() {
        // The registry used to skip canonicalization entirely for a schema
        // past the shared structural-depth limit, so an order-varying MCP
        // server could move the session-pinned tools prefix after a
        // re-attach. The walk is now iterative, so depth cannot exhaust the
        // call stack: this fixture is far deeper than the depth limit and
        // must still come out canonical at EVERY level.
        const DEPTH: usize = 2_000;
        let mut schema = json!({"type": "string"});
        for _ in 0..DEPTH {
            schema = json!({
                "type": "object",
                "properties": {"n": schema},
                "required": ["n", "m"]
            });
        }
        canonicalize_schema(&mut schema);
        let mut node = &schema;
        for _ in 0..DEPTH {
            assert_eq!(
                node["required"],
                json!(["m", "n"]),
                "every level's required array is canonicalized"
            );
            node = &node["properties"]["n"];
        }
        assert_eq!(node, &json!({"type": "string"}));
    }
}
