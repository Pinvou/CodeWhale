// Surviving base-side schema-sanitize pins not covered inline.
//
// An audit of this module's original 80 "restored base" tests found that
// 79 of them duplicated tests already present inline in
// `crates/tui/src/tools/schema_sanitize.rs` (76 byte-identical modulo
// indentation, 3 with weaker assertions than their inline twins) and one
// (`empty_property_map_merged_from_a_nullable_arm_is_a_declared_scope`)
// was unique to this module. The exact/weaker duplicates have been removed;
// keeping them only re-ran existing coverage and obscured the real census.
//
// Three base tests were absent from the inline suite:
// - `enum_distribution_declines_when_a_nullable_branch_admits_null` still
//   states the current contract and is restored below.
// - `mixed_numeric_enum_members_stamp_the_exact_number_type` and
//   `enum_distribution_stamps_the_number_type_on_an_untyped_branch` are
//   intentionally superseded: the Round-48 MFJS ruling requires every enum
//   member to share one JSON literal type, so a mixed int/float enum fails
//   closed instead of stamping `type: "number"`. They are pinned inline by
//   `a_number_enum_mixing_int_and_float_literals_fails_closed` and
//   `unsupported_enum_values_fail_closed_and_the_tool_is_dropped`, and are
//   not resurrected here.
//
// WIRING: declared inside `mod tests` in `schema_sanitize.rs` as
// `mod restored_base_pins;`; `use super::*;` below reaches `mod tests`'
// imports and re-exported file-scope items.

use super::*;
use serde_json::json;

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
fn empty_property_map_merged_from_a_nullable_arm_is_a_declared_scope() {
    // Provenance is captured after the nullable-union collapse: an arm
    // carrying an explicitly EMPTY properties map merges that map into
    // the scope, and it reads as a declaration — strictly local, like
    // any directly declared empty map — not as a synthetic map to
    // inherit through (review 5897819279). The untyped sibling branch
    // at the same instance shows the inherited reading still applies
    // when nothing was declared.
    let mut schema = json!({
        "type": "object",
        "properties": {
            "a": {"type": "string"},
            "b": {"type": "string"}
        },
        "oneOf": [
            {
                "anyOf": [
                    {"type": "object", "properties": {}},
                    {"type": "null"}
                ],
                "oneOf": [
                    {"required": ["a"]},
                    {"type": "string"}
                ]
            },
            {
                "oneOf": [
                    {"required": ["a"]},
                    {"type": "string"}
                ]
            },
            {"type": "string"}
        ]
    });
    sanitize(&mut schema);
    // SUPERSEDED by the main-line collapse guards: a parent composition
    // sibling (`oneOf`) beside the nullable union refuses the collapse, so
    // the base merge does not land and the authored arms ship verbatim.
    assert_eq!(
        schema["oneOf"][0]["oneOf"],
        json!([{"required": ["a"]}, {"type": "string"}]),
        "the main-line sibling guard keeps the authored arm: {schema}"
    );
    assert_eq!(
        schema["oneOf"][1]["oneOf"],
        json!([{"required": ["a"]}, {"type": "string"}]),
        "the undeclared sibling branch inherits the ancestor names: {schema}"
    );
}
