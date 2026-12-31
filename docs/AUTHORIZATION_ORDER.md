# Authorization order

Codewhale combines tool availability, hooks, typed permission rules, approval
posture, repository policy, and sandboxing. An approval from one layer is not a
universal bypass: a later safety layer can still require review or block the
call, and an approval is not an operating-system sandbox grant.

This page records the order implemented by the interactive engine's
model-requested tool path. Entrypoints that use only part of that path, such as
the core runtime's direct tool API, keep the relative order of the layers they
do use.

## Model tool-call pipeline

The interactive engine evaluates a model-requested tool call in this order:

| Order | Layer | Result |
|---:|---|---|
| 1 | Effective configuration and posture | User settings, command/runtime overrides, and the project overlay resolve before the turn. A project overlay may tighten `approval_policy`, `sandbox_mode`, or shell availability, but may not loosen them. |
| 2 | Mode and tool admission | Plan-mode restrictions, input parse errors, per-command tool deny/allow lists, caller restrictions, and missing execution registrations fail before policy rules are considered. A tool present in both command lists is denied. |
| 3 | Preparation, then `tool_call_before` hooks | Registry preparation is side-effect free. Foreground hooks then fold as `deny > ask > allow`, and a strict matching hook that produces no verdict fails closed. The last `updatedInput` wins; the engine prepares the rewritten input again before later gates inspect it. |
| 4 | Registered-tool baseline | The prepared tool's `ApprovalRequirement` establishes its ordinary approval need. A hook `ask` is applied after that assignment so the baseline cannot erase it. Non-bypassable registered holds remain forced in postures that can prompt; Full Access blocks them because that posture cannot open the required human-approval modal. Plan mode also blocks write-capable tools here. |
| 5 | Typed `permissions.toml` and optional host approval-profile rules | A matching `deny` blocks. A matching `allow` may clear only ordinary registry approval; it cannot clear a hook `ask` or a non-bypassable registered hold. A matching `ask` forces review only in a posture that can prompt. Full Access/auto-approval is not downgraded into a prompt, while an explicit typed `deny` still blocks. |
| 6 | Auto-review policy and built-in safety floor | Configured block rules run before the built-in floor, then configured allow rules and the deterministic fallback. This layer runs after typed permissions and can add a prompt or block, but cannot remove an earlier hold. Full Access deliberately skips the interactive publish hold; catastrophic destructive background/headless actions remain protected. |
| 7 | Repository law | Protected path invariants can only add a prompt or block. A repo-law prompt becomes a hard block in Full Access, which has no contradictory approval modal. |
| 8 | Human approval | A remaining prompt is sent to the approval channel. Denial stops the call. Approval authorizes this planned call; session and persistent choices affect later matching calls but do not erase a later gate from this call. |
| 9 | Tool authority and execution sandbox | Worker authority envelopes, native tool path checks, and the selected OS or external sandbox still apply during execution. A sandbox denial remains a denial unless the user separately authorizes a supported elevation path. |

The ordering is intentionally monotonic after the typed permission layer:
auto-review and repository law can tighten a result, not turn a previous block
or prompt into an unreviewed execution. There are explicit posture choices
inside those layers—for example, Full Access does not create an interactive
publish prompt—but those choices do not let an earlier remembered grant erase
a hold that the layer actually produced.

## Typed permission-rule selection

`permissions.toml` is currently a sibling of the active user `config.toml`.
There is no project-local permission-rule source today. An optional `workspace`
field scopes one user rule to a repository; it does not create a project
overlay. `/permissions` reports that source, matcher, scope, and whether the
scope covers the current session. In a multi-root session a scoped ASK/DENY rule is
eligible against the accessible roots inside its scope (subtree containment,
matching by the normalized scope spelling); a scoped ALLOW matches its scope
EXACTLY (never a subdirectory — the widening direction stays closed); an
UNSCOPED rule spans the whole set. The action carried by a rule scoped to the SESSION PRIMARY stays
primary-root-scoped, so such an `allow` never auto-approves a write under an
attached root — but an `allow` scoped to an attached root itself auto-approves
calls judged at that root, including a `cwd:`-operand redirect landing there
(the judged-cwd walk; widening auto-approval remains the wrong direction and
the primary-scoped narrowing holds). One exception, inherited from the
single-root base: a rule spelling an ABSOLUTE path falls back to matching the
call's original spelling exactly, root-independently, so such a rule can
approve a write under an attached root — while scoped `ask`/`deny` apply to
every root inside their scope (the same containment the execution-policy
engine applies).

The execution-policy engine evaluates matching rules as follows:

1. Normalize the tool, command, workspace, and any workspace-relative path.
   Unsafe or external paths do not become matchable file rules.
2. Check denied command prefixes against the whole command and every chained
   segment. These hard prefix denies are merged across rulesets and always win.
3. Compute a trusted-prefix candidate for an unchained shell command. This is a
   candidate for the approval-mode fallback, not an immediate decision.
4. Select one matching typed rule by this lexicographic precedence:
   1. higher source layer: `User > Agent > BuiltinDefault`;
   2. stronger action inside that layer: `deny > ask > allow`;
   3. the more specific matcher when layer and action tie.
5. Apply the selected typed action. `deny` forbids the call, `allow` skips the
   execution-policy approval, and `ask` requires approval. A typed `ask`
   overrides a trusted prefix.
6. If no typed action decides the result, apply the approval-mode fallback
   using the trusted-prefix candidate.

Embedded hosts may publish a pair of additional typed rulesets through
`ExecPolicyEngine::set_approval_profile_rulesets`. Only the Bypass posture
selects the bypass rules; Suggest, Auto and Never select the non-bypass
rules. The selected profile participates in the same prefix and typed rule
precedence as the ordinary layers. Each policy check selects the caller's
effective posture. Delegated executors use their own posture and see shared
rule updates. Callers without an explicit posture use the non-bypass rules.
The base layers participate in every check. Higher-priority layers can
override them according to the ordering below. Keep mode-independent rules
in the base and put mode-specific rules only in the matching profiles.
`Op::SetPermissionRuleset` changes the base without replacing the profiles.
Retain an `ExecPolicyEngine` clone to update the pair in place. If a reload
or session switch constructs a replacement engine, install the pair on it
before dispatch. A clone of the old engine cannot update the replacement.

Plain `check()`, including headless tool calls that use it, selects the
non-bypass profile even when the client asks for full access. With
`check_with_approval_mode`, the mode selects the profile and
`ctx.ask_for_approval` controls the fallback independently. Derive both
from the same intended posture. In particular, unattended agent turns with
`auto_approve = true` can normalize to Bypass. Keep unattended restrictions
effective in that profile too.

Source layer is compared before typed action. Consequently, a user-layer typed
`allow` can override an agent-layer typed `deny`; inside the same layer, `deny`
still beats `ask`, which beats `allow`, regardless of file order or matcher
specificity. Hard denied prefixes are the exception: they are checked before
typed-layer selection and cannot be overridden by a typed allow.

Specificity is only a tie-breaker after source and action. A constrained
command, exact-command, path, or workspace matcher beats a tool-wide rule with
the same action in the same layer. Specificity never lets a narrow allow beat a
same-layer deny.

For chained shell commands, a trusted prefix never approves the whole chain. A
typed deny that wins for any individual segment blocks the full invocation.

## Approval posture and missing prompts

The execution-policy result is combined with the registered-tool baseline; the
two should not be interpreted independently.

- Ask and Auto-Review may surface tool safety approvals. Auto-Review does not
  pause for model-authored user questions, which are a separate channel.
- By default, Full Access and YOLO-compatible auto-approval paths do not
  let a typed `ask` downgrade the session into prompting. A non-bypassable registered hold that
  requires a human decision is blocked in Full Access instead of executing or
  opening a contradictory modal. Typed deny, catastrophic
  background/headless safety holds, and repository law still fail closed where
  their respective layers apply.
- An explicitly armed interactive host can present a forced guardrail
  prompt in Ask or Full Access, including an eligible typed denial or
  registered Full Access hold. Disarming before execution restores a hard
  block where required, even after approval. Arming does not make denials
  answerable under Auto-Review or Never.
- With `approval_policy = "never"`, a matching typed `ask` is forbidden because
  the required prompt cannot be shown.

A runtime guardrail arming update alone does not change the sandbox or
select another mode. The engine checks whether it changes the decision for
a planned call. A previously blocked call remains blocked. When the user
approves one waiting call and remembers that choice, an approval-only change
from Ask to Full Access can let that exact call proceed under its original
execution constraints. It does not authorize the other calls planned in
the same response. Changes to the mode, shell access, trust or sandbox
invalidate pending work, including an approval that has not yet executed.
Already dispatched tools are not rolled back by this check.

Hosts should send an explicit mode choice through `ChangeMode`, a
permission-only update through `EngineHandle::try_update_runtime_permissions`,
and an arming-only update through `EngineHandle::try_set_runtime_guardrail_arming`.
A permission-only update carries the full permission profile, not a partial
patch. It preserves the standing mode for restoration after a bound turn.
Serialize reading, editing and publishing the complete permission snapshot
with mode changes and configuration reloads. Only the mode field is ignored
by a permission update. A stale write can restore earlier shell, trust,
approval and sandbox settings. Serialize turn installation with these
updates too. Installing a turn can otherwise replace an unconsumed edit.

### Integrating a mode-bound turn

- Publish the actual standing mode through `ChangeMode` or `SyncSession`.
  Use `EngineHandle::send` or `try_send` for both operations. A restore
  submitted while an explicit mode publication is waiting to send its
  wake preserves that selection. A restore submitted after the publication
  finishes may set a new mode. Direct writes to the raw `tx_op` mailbox
  bypass these ordering guarantees.
  Both `send` and `try_send` interpret `ChangeMode` as an explicit choice,
  even when the mode appears unchanged. Use the dedicated methods above
  for permission and arming updates.
- Use `send_mode_bound_message` for the mode accepted for one message.
  While the submission waits or prepares, a new permission snapshot
  can remove shell access or trust and tighten the route sandbox. An
  incompatible approval change or sandbox conflict rejects the submission
  before the turn starts. Confirm the current settings before resubmitting.
  A mode selection alone leaves the admitted mode intact. Use the
  permission-only method to explicitly reassert existing limits.
  The admission boundary is the first poll of `send_mode_bound_message`.
  Hosts that accept input earlier must validate intervening restrictions
  before submission. A `ChangeMode` that also changes approval settings
  is a permission edit. If a default selection implies a different approval
  profile, keep that default in the host until the admitted turn ends.
  Publish genuine restrictions immediately, even while a send is waiting.
  This leaves the standing mode in place for later work, including shell
  completions and background turns. Hard-coding Agent during session sync
  will restore Agent even when the user chose another mode.
- An ordinary queued `SendMessage` carries a snapshot that can overwrite a
  newer restriction already drained by the engine. Do not queue it across
  posture changes. Serialize admission with those changes, or use the bound
  entry point. Synchronize the standing posture before `EditLastTurn`, which
  has no bound mode.
- `Event::TurnComplete` precedes restoration. Before reading restored state,
  wait for a subsequent operation on the same engine mailbox to be processed
  and acknowledged. Successfully enqueueing it alone is insufficient.

Runtime adapters may transport an approval decision differently from the
interactive modal. That transport and any continuation protocol are separate
from this ordering contract; see [Runtime API](RUNTIME_API.md).

## Worker checkpoints

Checkpoint resume uses the recorded effective runtime profile, including fleet
restrictions applied after launch. The provider is optional. The launch
manifest still constrains identity and workspace, but cannot substitute for
a missing runtime profile. New snapshots record permission provenance.
For pre-marker records, a persisted deny ledger (even empty) or actual
deny entries identify a saved profile. Without that evidence, older
records remain inspection-only, even if their model or provider differs
from today's default. Missing records and mismatched manifests are also
inspection-only. This applies to transcript
continuation via `resume_from`. Saving them again does not enable execution.
For a verified source, `resume_from` forks the transcript into a new worker
with the current spawn policy. It does not restore the original permissions.

## Project overlays

The project config overlay at `<workspace>/.codewhale/config.toml` is not a
permission-rule layer. It can only move approval and sandbox posture toward
more restrictive values:

- approval: `auto` → `on-request`/`untrusted` → `never`;
- sandbox: `danger-full-access` → `workspace-write` → `read-only`;
- shell availability: `true` may become `false`, never the reverse.

Project config cannot add credentials, hooks, provider authority, or a
project-local `permissions.toml`. See
[Configuration](CONFIGURATION.md#per-project-overlay-485) for the complete
overlay allow-list.

## Regression coverage

The contract is exercised by tests at the layers that own each decision:

- `authorization_order_contract_matches_documented_precedence` covers hard
  prefix denial and the typed `layer → action → specificity → approval-mode`
  sequence through the public execution-policy API.
- `hook_fold_deny_wins_over_ask_and_allow` covers foreground hook folding.
- `full_access_blocks_non_bypassable_registered_tools_without_prompting`
  covers registered holds at the engine execution boundary.
- `full_access_permission_allow_cannot_bypass_background_catastrophic_floor`
  and `full_access_permission_allow_cannot_bypass_repo_law` cover later safety
  layers overriding a remembered allow.
- `legacy_worker_without_saved_profile_stays_inspectable_after_reloading`
  covers inherited providers, post-launch restrictions and inspection-only
  checkpoints across two loads and transcript continuation.
- `project_merge_only_tightens_approval_and_sandbox_policy` covers project
  overlay monotonicity.

Focused commands:

```bash
cargo test -p codewhale-execpolicy --test authorization_order --locked
cargo test -p codewhale-tui --lib --locked full_access_permission_allow_cannot_bypass
cargo test -p codewhale-config --locked project_merge_only_tightens_approval_and_sandbox_policy
```

## Related references

- [Configuration](CONFIGURATION.md) — rule schema, `/permissions`, hooks, and
  project overlays
- [Modes](MODES.md) — Plan/Act/Operate and permission posture
- [Sandbox threat model](SANDBOX.md) — platform enforcement and fallbacks
- [Runtime API](RUNTIME_API.md) — approval events and remote resolution
