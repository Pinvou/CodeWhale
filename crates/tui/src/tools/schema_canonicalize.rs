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
//! 3. Sort every draft-7 `"dependencies"` NAME-TABLE sub-array
//!    alphabetically (round 31: array-form `dependencies` is
//!    `dependentRequired` semantics, and its entries arrived in authored
//!    order — the round attribution follows the implementing inline
//!    comment and the pin).
//! 4. Recurse into all nested objects and arrays.
//!
//! EXCLUSION (the instance-data rule; round 25 added the two `examples`
//! spellings the sanitizer's literal-key line already carries): the literal-keyed values — `enum` members,
//! `const`, `default`, `examples`, a non-standard `example` — are INSTANCE
//! DATA the tool can receive, so their subtrees ship byte-for-byte and are
//! never key-rebuilt or array-sorted; see `INSTANCE_DATA_KEYS` below.
//!
//! `serde_json::Value::Object` uses `IndexMap` when `preserve_order` is
//! enabled (which this crate does). We therefore rebuild the map with sorted
//! keys to guarantee deterministic key ordering.

use serde_json::Value;

/// Recursively canonicalize a JSON Schema value in-place.
///
/// After canonicalization, two schemas that are semantically equivalent
/// (same keys, same `required` set, same `dependentRequired` sets) will
/// serialize to byte-identical JSON regardless of the original field or
/// array order — EXCEPT inside the literal-keyed instance-data values the
/// module doc's exclusion names, which keep their authored bytes.
pub fn canonicalize_schema(value: &mut Value) {
    match value {
        Value::Object(map) => {
            // `enum`, `const`, `default`, `examples`, and `example` carry
            // INSTANCE data, not schema: an object under them is a literal
            // argument, and a `required` key inside that literal is plugin
            // data. Sorting its array or rebuilding its keys rewrites the
            // only permitted value — `enum: [{"required": ["b","a"]}]`
            // advertised as `["a","b"]` excludes the argument the plugin
            // declared — so these subtrees are skipped entirely. Their
            // bytes come from the manifest verbatim on every reconnect, so
            // prefix-cache stability is preserved (review 5915330170, the
            // registry companion to the sanitizer's enum/const
            // instance-data rule; round 25 adds the two example spellings
            // the sanitizer's literal-key line already carries — without
            // them the canonicalizer reordered bytes inside `examples`
            // objects the sanitizer had just promised byte-for-byte).
            //
            // The list itself is NOT hand-copied: it is the sanitizer's own
            // `pub(crate) STRICT_LITERAL_KEYS`, whose doc says it exists to
            // retire "the hand-copied invariant class this constant exists
            // to retire". A local copy here drifted silently against it —
            // round 25 had to widen this very list by hand when the
            // sanitizer's grew the two `examples` spellings — so the two
            // sets now share one definition and cannot desynchronize.
            const INSTANCE_DATA_KEYS: &[&str] = crate::tools::schema_sanitize::STRICT_LITERAL_KEYS;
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
            // Sort draft-7 `dependencies` NAME tables (round 31): the
            // array spelling is semantically `dependentRequired` — a set
            // of trigger names — and the keyword survives sanitize on the
            // non-strict lanes (only the strict strip removes it), so two
            // logically-equal schemas differing only in a table's authored
            // order kept different bytes against the cache-stability
            // contract. The SCHEMA-form values (draft-7's
            // dependentSchemas spelling) walk as schema nodes through the
            // exclusive arm below, which sorts their own `required`
            // arrays — round 34 (fresh r7 review) joined `dependencies` to
            // that arm, because the generic recursion used to re-enter
            // the table and redispatch its trigger names as keywords.
            if let Some(Value::Object(deps)) = map.get_mut("dependencies") {
                for dep_value in deps.values_mut() {
                    if let Value::Array(arr) = dep_value {
                        sort_string_array(arr);
                    }
                }
            }
            // Recurse into every child value, leaving instance data alone.
            for (k, v) in map.iter_mut() {
                if INSTANCE_DATA_KEYS.contains(&k.as_str()) {
                    continue;
                }
                // A name→schema map (`dependentSchemas` included: its keys
                // are dependency TRIGGER names, and a trigger literally
                // named `properties` dispatched as the keyword walked the
                // dependency schema's const literal as a schema, reordering
                // its `required` — review 5987169388): the keys are names,
                // not keywords, so a
                // property literally named `enum` is NOT instance data — its
                // schema must still canonicalize (two schemas differing only
                // in `properties.enum.required` order otherwise keep
                // different bytes, regressing the cache-stability contract,
                // review 5986025535). The traversal is EXCLUSIVE: walk each
                // value as a schema node once, sort the map's own keys
                // explicitly, and continue — falling through to the generic
                // recursion re-entered the map and redispatched its names as
                // keywords (a property named `properties` descending into
                // its enum literal and reordering `required`, reviews
                // 5986731697/5986738054), and nested name maps were visited
                // twice per level (work exponential in depth).
                //
                // Round 34 (fresh r7 review, probe-proven): `dependencies`
                // and `dependentRequired` are name maps of exactly the same
                // shape and join the exclusive traversal. The generic
                // recursion re-entered `dependencies` and redispatched its
                // TRIGGER names as keywords: a trigger named `properties`
                // with a schema-form value was re-taken as a name→schema
                // map, so a `const` literal inside the dependency body was
                // canonicalized AS a schema (`{"const":{"required":["b","a"]}}`
                // reordered to `["a","b"]` — bytes the instance-data rule
                // declares semantic), the dependency schema's own
                // `required` stayed unsorted under keyword-named triggers,
                // and the r25 `examples`/`example` widening swallowed
                // whole dependency schemas under triggers named
                // `examples`. Array values are name tables (already
                // sorted above); schema values walk as schema nodes; the
                // map's trigger names sort like every other name map.
                //
                // Round 48 (fresh review): the array-value skip below used to
                // apply to EVERY key in this arm, not just the two
                // dependency tables the comment above describes. The six
                // schema-name maps (`properties`, `patternProperties`,
                // `$defs`, `definitions`, `$def`, `dependentSchemas`)
                // are walked unconditionally — an array value there is not a
                // JSON Schema shape, but the base tree walked it, and
                // stopping silently made two documents differing only in
                // `$defs.x[0].required` order keep different bytes against
                // this module's prefix-cache-stability contract on every
                // provider lane. Only `dependencies` / `dependentRequired`
                // skip array values, and for the reason the round-34
                // comment gives: their arrays are NAME TABLES already sorted
                // by the two blocks above.
                let skip_array_values = matches!(k.as_str(), "dependencies" | "dependentRequired");
                if matches!(
                    k.as_str(),
                    "properties"
                        | "patternProperties"
                        | "$defs"
                        | "definitions"
                        // Round 41 (fresh r10 review): `$def` joins the
                        // sanitizer's `STRICT_NAME_MAP_KEYS` and its
                        // absence here sent definitions through the
                        // generic recursion, where a definition NAMED
                        // `enum`/`const`/`default` skipped as instance
                        // data and its `required` never sorted — the same
                        // breach round 34 fixed for `dependencies`.
                        | "$def"
                        | "dependentSchemas"
                        | "dependencies"
                        | "dependentRequired"
                ) && let Some(name_map) = v.as_object_mut()
                {
                    let old = std::mem::take(name_map);
                    let mut entries: Vec<(String, Value)> = old.into_iter().collect();
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                    for (_name, prop_schema) in entries.iter_mut() {
                        if prop_schema.is_object() || !skip_array_values {
                            canonicalize_schema(prop_schema);
                        }
                    }
                    for (name, prop_schema) in entries {
                        name_map.insert(name, prop_schema);
                    }
                    continue;
                }
                canonicalize_schema(v);
            }
            // Rebuild the map with sorted keys so serialization is deterministic.
            // serde_json::Map backed by IndexMap (preserve_order) doesn't have
            // drain(), so we swap to a temporary and rebuild.
            let old = std::mem::take(map);
            let mut entries: Vec<(String, Value)> = old.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            for (k, v) in entries {
                map.insert(k, v);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                canonicalize_schema(v);
            }
        }
        _ => {}
    }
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
    fn dependencies_name_tables_sort_like_dependent_required() {
        // Round 31 (fresh review): the draft-7 `dependencies` array
        // spelling is `dependentRequired` semantics — a set of trigger
        // names — and the keyword survives sanitize on the non-strict
        // lanes, so authored order broke the identical-bytes contract for
        // logically-equal schemas. Name tables sort; the SCHEMA-form
        // values stay for the recursion (which sorts their `required`),
        // and instance data stays untouched.
        let mut schema = serde_json::json!({
            "dependencies": {
                "a": ["z", "x"],
                "b": {"type": "object", "required": ["q", "p"]}
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(schema["dependencies"]["a"], serde_json::json!(["x", "z"]));
        assert_eq!(
            schema["dependencies"]["b"]["required"],
            serde_json::json!(["p", "q"])
        );
    }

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
        // Byte-level, not `Value` equality: serde_json Map comparison
        // ignores object key order, and the regression this pin owns (the
        // canonicalizer treating `examples` as schema and reordering the
        // literal's keys) is exactly a reorder — a round-30 mutation
        // removing the `examples`/`example` skip spellings left this pin
        // green under `Value` equality while the bytes moved. (A byte
        // compare on the pristine tree gives
        // `[{"b":1,"a":[2,1]}]`; under the removal it is
        // `[{"a":[2,1],"b":1}]`.)
        assert_eq!(
            schema["properties"]["q"]["examples"].to_string(),
            r#"[{"b":1,"a":[2,1]}]"#,
            "the examples literal keeps manifest order verbatim, byte for byte"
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
    fn dollar_def_name_maps_join_the_exclusive_traversal() {
        // Round 41 (fresh r10 review): `$def` joins the sanitizer's
        // `STRICT_NAME_MAP_KEYS` but not this exclusive list, so its
        // definitions went through the generic recursion where a
        // definition NAMED `enum`/`const`/`default` skipped as instance
        // data and its `required` never sorted — two logically-equal
        // schemas kept different bytes (the same breach round 34 fixed
        // for `dependencies`).
        let mut a = json!({
            "$def": {"enum": {"type": "object", "required": ["b", "a"]}}
        });
        let mut b = json!({
            "$def": {"enum": {"type": "object", "required": ["a", "b"]}}
        });
        canonicalize_schema(&mut a);
        canonicalize_schema(&mut b);
        assert_eq!(
            a["$def"]["enum"]["required"],
            json!(["a", "b"]),
            "a definition under `$def` canonicalizes as a schema, not instance data: {a}"
        );
        assert_eq!(a, b, "equal schemas keep equal bytes");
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
}

#[cfg(test)]
mod r34_dependency_traversal_pins {
    use super::*;
    use serde_json::json;

    // Round 34 (fresh r7 review, probe-proven): `dependencies` and
    // `dependentRequired` joined the exclusive name-map traversal. The
    // generic recursion used to re-enter `dependencies` and redispatch
    // its TRIGGER names as keywords: a trigger named `properties` with a
    // schema-form value was re-taken as a name→schema map, canonicalizing
    // the dependency body's `const` LITERAL as a schema (reordering
    // `["b","a"]` inside the literal — bytes the instance-data rule
    // declares semantic), the dependency schema's own `required` stayed
    // unsorted under keyword-named triggers, and the r25
    // `examples`/`example` widening swallowed whole dependency schemas
    // under triggers named `examples`.
    #[test]
    fn dependency_trigger_names_are_never_redispatched_as_keywords() {
        let mut schema = json!({
            "type": "object",
            "dependencies": {
                "properties": {
                    "type": "object",
                    "const": {"properties": true, "required": ["b", "a"]}
                }
            }
        });
        canonicalize_schema(&mut schema);
        assert_eq!(
            schema["dependencies"]["properties"]["const"],
            json!({"properties": true, "required": ["b", "a"]}),
            "the const literal is instance data and keeps its bytes: {schema}"
        );

        // The dependency SCHEMA's own required sorts regardless of the
        // trigger's name (the byte-contract gap the old comment's claim
        // papered over).
        let mut left = json!({
            "type": "object",
            "dependencies": {"properties": {"type": "object", "required": ["b", "a"]}}
        });
        let mut right = json!({
            "type": "object",
            "dependencies": {"properties": {"type": "object", "required": ["a", "b"]}}
        });
        canonicalize_schema(&mut left);
        canonicalize_schema(&mut right);
        assert_eq!(
            serde_json::to_string(&left).unwrap(),
            serde_json::to_string(&right).unwrap(),
            "the dependency schema's required sorts under a keyword-named trigger"
        );

        // A trigger named `examples` no longer swallows the dependency
        // schema through the instance-data widening.
        let mut left = json!({
            "type": "object",
            "dependencies": {"examples": {"type": "object", "required": ["b", "a"]}}
        });
        let mut right = json!({
            "type": "object",
            "dependencies": {"examples": {"type": "object", "required": ["a", "b"]}}
        });
        canonicalize_schema(&mut left);
        canonicalize_schema(&mut right);
        assert_eq!(
            serde_json::to_string(&left).unwrap(),
            serde_json::to_string(&right).unwrap(),
            "the dependency schema canonicalizes under an examples-named trigger"
        );
    }
}
#[cfg(test)]
mod strict_fixwave_r48_tail {
    //! Round-48 pins from the from-scratch review of this branch: the
    //! array-value scope of the exclusive name-map arm and the shared
    //! instance-data key list. Each pin reddens on the pre-round-48 shape
    //! it covers.
    use super::*;
    use serde_json::json;

    /// `{"<keyword>": <value>}` built explicitly — `json!` treats a bare
    /// identifier key as a literal name, not as the variable's value.
    fn single_key(keyword: &str, value: Value) -> Value {
        let mut map = serde_json::Map::new();
        map.insert(keyword.to_string(), value);
        Value::Object(map)
    }

    /// The six SCHEMA name maps walk array-valued entries, so two documents
    /// differing only in an element's `required` order still produce
    /// identical bytes. Pre-round-48 the arm guarded the walk with
    /// `is_object()` for every key, so these kept different bytes on every
    /// provider lane (`canonicalize_schema` runs for all tools at
    /// `tools/registry.rs`).
    #[test]
    fn array_valued_schema_name_map_entries_still_canonicalize() {
        for keyword in [
            "properties",
            "patternProperties",
            "$defs",
            "definitions",
            "$def",
            "dependentSchemas",
        ] {
            let mut left = single_key(
                keyword,
                json!({"x": [{"type": "object", "required": ["b", "a"]}]}),
            );
            let mut right = single_key(
                keyword,
                json!({"x": [{"type": "object", "required": ["a", "b"]}]}),
            );
            canonicalize_schema(&mut left);
            canonicalize_schema(&mut right);
            assert_eq!(
                left[keyword]["x"][0]["required"],
                json!(["a", "b"]),
                "{keyword}: an array-valued entry's elements canonicalize as schema nodes"
            );
            assert_eq!(
                serde_json::to_string(&left).unwrap(),
                serde_json::to_string(&right).unwrap(),
                "{keyword}: logically-equal documents must keep identical bytes"
            );
        }
    }

    /// The two DEPENDENCY tables keep skipping array values: their arrays are
    /// name tables the blocks above already sorted, and walking them as
    /// schema nodes would reorder an element's own `required` — bytes that
    /// are trigger names / instance data, not a schema contract. This pin
    /// reddens if `skip_array_values` is dropped.
    #[test]
    fn dependency_name_table_arrays_are_not_walked_as_schemas() {
        for keyword in ["dependencies", "dependentRequired"] {
            let mut schema = single_key(keyword, json!({"a": [{"required": ["b", "a"]}]}));
            canonicalize_schema(&mut schema);
            assert_eq!(
                schema[keyword]["a"][0]["required"],
                json!(["b", "a"]),
                "{keyword}: an array value is a name table, not a schema node"
            );
        }
    }

    /// The instance-data skip list is the sanitizer's own constant, not a
    /// hand copy. A local duplicate drifted once already (round 25 had to
    /// widen it by hand). Two halves, each covering a different failure
    /// mode: the `assert_eq!` reddens if the SANITIZER's set drifts from
    /// the five documented members, and the walk half reddens if the
    /// CANONICALIZER stops skipping any member that set names — which is
    /// what a reintroduced private list would do. A private list that
    /// happens to be exactly equal is invisible to any pin; the import is
    /// what prevents that case, and this pin keeps both halves honest.
    #[test]
    fn the_instance_data_skip_list_is_the_sanitizers_own_constant() {
        assert_eq!(
            crate::tools::schema_sanitize::STRICT_LITERAL_KEYS,
            &["enum", "const", "default", "examples", "example"],
            "the shared literal-key set keeps its documented members"
        );
        // And the walk honors every member the shared constant names.
        for &keyword in crate::tools::schema_sanitize::STRICT_LITERAL_KEYS {
            let mut schema = single_key(keyword, json!({"required": ["b", "a"]}));
            canonicalize_schema(&mut schema);
            assert_eq!(
                schema[keyword]["required"],
                json!(["b", "a"]),
                "{keyword}: instance data keeps its authored bytes"
            );
        }
    }
}
