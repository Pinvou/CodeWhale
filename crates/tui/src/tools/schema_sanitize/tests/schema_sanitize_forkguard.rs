// Fork-guard behaviour pins for the fork-retained provider-schema shaping
// lane (docs/fork-modifications.md T11 / DeepSeek-xAI strict face).
//
// WIRING: declared inside `mod tests` in `schema_sanitize.rs` as
//
//     #[path = "schema_sanitize_forkguard.rs"]
//     mod strict_shaping_fork_pins;
//
// so `use super::*;` below reaches `mod tests`'s imports and the
// file-scope items they re-export, without touching production code.
//
// Why every fn here carries the guard's behaviour-name prefix:
// `scripts/fork-guard.sh` Layer 2 selects behaviour regressions by that
// prefix, and the PR's 765 new tests are otherwise unreachable by the
// filter. Each test below is result-style (it asserts an observable verdict
// or an observable post-call document), not a source-shape probe. The
// module name deliberately does NOT carry the prefix: the guard counts
// distinct prefixed identifiers, and a prefixed module name would inflate
// that count without adding a behaviour.

use super::*;
use serde_json::json;

#[test]
fn forkguard_strict_pair_judge_refuses_a_pin_free_differing_string_domain_pair() {
    // Round 34/35 refusal: two pin-free sides carrying different
    // top-level `pattern`s (or `format`s) are unjudgeable — the judge has
    // no intersection chase — so where the pair verdict CERTIFIES, the
    // pair must refuse. Certifying here would ship `strict: true` on a
    // jointly-empty language.
    let root = json!({});
    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let differing_patterns = (
        json!({"type": "string", "pattern": "^a$"}),
        json!({"type": "string", "pattern": "^b$"}),
    );
    assert!(
        !schema_pair_satisfiable(
            &differing_patterns.0,
            &differing_patterns.1,
            &root,
            0,
            &mut budget
        ),
        "a pin-free pair of differing patterns must refuse"
    );

    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let differing_formats = (
        json!({"type": "string", "format": "email"}),
        json!({"type": "string", "format": "uuid"}),
    );
    assert!(
        !schema_pair_satisfiable(
            &differing_formats.0,
            &differing_formats.1,
            &root,
            0,
            &mut budget
        ),
        "a pin-free pair of differing formats must refuse (round 35)"
    );

    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let cross_mechanism = (
        json!({"type": "string", "pattern": "^a$"}),
        json!({"type": "string", "format": "uuid"}),
    );
    assert!(
        !schema_pair_satisfiable(
            &cross_mechanism.0,
            &cross_mechanism.1,
            &root,
            0,
            &mut budget
        ),
        "a pin-free pair across mechanisms must refuse (round 35)"
    );
}

#[test]
fn forkguard_strict_pair_judge_keeps_a_provably_same_string_domain_pair() {
    // The keep-side: identical spellings of the same mechanism share their
    // language, so the pair stays compatible and the union keeps strict.
    // Without this the refusal above would be a blanket ban.
    let root = json!({});
    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let same = (
        json!({"type": "string", "pattern": "^a$"}),
        json!({"type": "string", "pattern": "^a$"}),
    );
    assert!(
        schema_pair_satisfiable(&same.0, &same.1, &root, 0, &mut budget),
        "identical pattern spellings share every match and must stay compatible"
    );

    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let pinned = (
        json!({"type": "string", "enum": ["a"], "pattern": "^a$"}),
        json!({"type": "string", "pattern": "^a$"}),
    );
    assert!(
        schema_pair_satisfiable(&pinned.0, &pinned.1, &root, 0, &mut budget),
        "a pinned side keeps the exact member-scan path"
    );
}

#[test]
fn forkguard_strict_pair_judge_fails_closed_past_the_call_budget() {
    // Round 23: past the budget the abstention used to be
    // compatible-by-default, which landed exactly on the unsatisfiable
    // case. Beside a judged constraint the verdict is now fail-closed;
    // two constraint-free nodes keep the abstention.
    let root = json!({});

    let mut drained = 0usize;
    let judged = (
        json!({"type": "integer", "minimum": 10}),
        json!({"type": "integer", "minimum": 1}),
    );
    assert!(
        !schema_pair_satisfiable(&judged.0, &judged.1, &root, 0, &mut drained),
        "a drained budget beside a judged constraint must fail closed"
    );

    let mut drained = 0usize;
    let inert = (
        json!({"description": "left"}),
        json!({"description": "right"}),
    );
    assert!(
        schema_pair_satisfiable(&inert.0, &inert.1, &root, 0, &mut drained),
        "two constraint-free nodes have nothing to prove and stay compatible"
    );
}

#[test]
fn forkguard_strict_pair_judge_refuses_a_ref_side_carrying_judged_siblings() {
    // Round 27: resolution below REPLACES a `$ref` side with its
    // definition, silently dropping the side's own judged siblings. The
    // pre-check sits BEFORE the depth/budget arm on purpose, so an
    // exhausted pair of ref-with-pins sides cannot abstain compatible.
    let root = json!({"definitions": {"n": {"type": "string"}}});
    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let ref_with_pins = (
        json!({"$ref": "#/definitions/n", "maximum": 3}),
        json!({"type": "string"}),
    );
    assert!(
        !schema_pair_satisfiable(&ref_with_pins.0, &ref_with_pins.1, &root, 0, &mut budget),
        "a $ref beside a judged sibling is an unjudgeable conjunction"
    );

    // A bare `$ref` beside an annotation-only sibling is NOT refused by
    // the pre-check (annotations constrain nothing).
    let mut budget = STRICT_PAIR_JUDGE_CALL_BUDGET;
    let ref_with_annotation = (
        json!({"$ref": "#/definitions/n", "description": "note"}),
        json!({"type": "string"}),
    );
    assert!(
        schema_pair_satisfiable(
            &ref_with_annotation.0,
            &ref_with_annotation.1,
            &root,
            0,
            &mut budget
        ),
        "an annotation sibling constrains nothing and must not trigger the refusal"
    );
}

#[test]
fn forkguard_xai_defect_walk_abstains_past_the_branch_cap() {
    // Round 31: an adversarial all-discriminated union cost O(B²)-O(B³)
    // witness extractions per tool per request with no cap at all. Past
    // `XAI_DEFECT_BRANCH_CAP` the node judge returns `None` — no verdict.
    let branches: Vec<Value> = (0..=XAI_DEFECT_BRANCH_CAP)
        .map(|index| {
            json!({
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "required": ["a"],
                "description": format!("branch {index}")
            })
        })
        .collect();
    assert!(branches.len() > XAI_DEFECT_BRANCH_CAP);

    let enclosing = serde_json::Map::new();
    let mut walk = DefectWalk::default();
    assert!(
        oneof_node_defect(&branches, &enclosing, "root.oneOf", &mut walk).is_none(),
        "an over-cap union must abstain rather than pay the pairwise proof work"
    );

    // The cap is the only thing turning the verdict away: an under-cap
    // union of the same branch shape still reaches a verdict (identical
    // branches trip R1), proving the abstention above is the cap's doing.
    let under_cap: Vec<Value> = (0..2)
        .map(|_| {
            json!({
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "required": ["a"]
            })
        })
        .collect();
    let mut walk = DefectWalk::default();
    assert!(
        oneof_node_defect(&under_cap, &enclosing, "root.oneOf", &mut walk).is_some(),
        "an under-cap union of identical branches must still reach R1"
    );
}

#[test]
fn forkguard_xai_branch_cap_abstention_preserves_the_union_but_still_mutates() {
    // The branch-cap abstention is NOT a no-mutation answer. `None` routes
    // `sanitize_for_xai_parameters` into its pass-through arm, which calls
    // `drop_dependent_keywords(parameters)` and `sanitize(parameters)` on
    // the REAL parameters. What the abstention preserves is the union
    // STRUCTURE — not the authored document.
    let branches: Vec<Value> = (0..=XAI_DEFECT_BRANCH_CAP)
        .map(|index| {
            json!({
                "type": "object",
                "properties": {"a": {"type": "string"}},
                "required": ["a"],
                "description": format!("branch {index}")
            })
        })
        .collect();
    let mut parameters = json!({
        "type": "object",
        "properties": {"a": {"type": "string"}},
        "dependentRequired": {"a": ["b"]},
        "oneOf": branches
    });

    let note = sanitize_for_xai_parameters(&mut parameters);

    assert!(
        parameters.get("oneOf").and_then(Value::as_array).is_some(),
        "the abstention must preserve the authored union structure, not flatten it"
    );
    assert!(
        parameters.get("dependentRequired").is_none(),
        "the pass-through arm still mutates: dependent keywords are dropped"
    );
    assert!(
        note.is_some(),
        "the dropped conditional keywords must reach the model as a note"
    );
}

#[test]
fn forkguard_union_branches_keep_required_refuses_bare_required_branches() {
    // The conservative belt: `branch_required_would_be_pruned` resolves a
    // branch's `required` names against the branch's OWN `properties`
    // only, so a bare `required` over the root's shared `properties`
    // reads as prunable and the union is routed to the flattening pass —
    // even though the real passes no longer gut that branch.
    let bare_over_root = json!({
        "type": "object",
        "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
        "oneOf": [
            {"type": "object", "required": ["a"]},
            {"type": "object", "required": ["b"]}
        ]
    });
    assert!(
        !union_branches_keep_required(&bare_over_root),
        "a bare-required branch reads as prunable under the own-properties rule"
    );

    // The belt does not fire when every branch declares its own
    // `properties` for the names it requires.
    let self_declared = json!({
        "type": "object",
        "properties": {"a": {"type": "string"}, "b": {"type": "string"}},
        "oneOf": [
            {"type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]},
            {"type": "object", "properties": {"b": {"type": "string"}}, "required": ["b"]}
        ]
    });
    assert!(
        union_branches_keep_required(&self_declared),
        "branches that declare their own required names keep the union eligible"
    );
}
