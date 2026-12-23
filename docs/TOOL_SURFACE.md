# Tool surface

This document describes the current model-facing tool contract. The v0.9.1
cutover that produced it is recorded in `docs/RUNTIME_SIMPLIFICATION_DESIGN.md`;
read the workspace version from `Cargo.toml`, not from this line. The registry
remains larger than the first-turn catalog so
saved transcripts can replay and uncommon capabilities can be loaded on demand.
The model should learn one canonical name for each common operation.

Implementation sources:

- `crates/tui/src/core/engine/tool_catalog.rs` owns the eager/deferred catalog.
- `crates/tui/src/tools/registry.rs` registers canonical tools and hidden aliases.
- `crates/tui/src/tools/{file,file_tool,shell}.rs` own the small foreground
  primitive behavior and schemas; the other native tools remain searchable.
- `docs/RUNTIME_SIMPLIFICATION_DESIGN.md` records the v0.9.1 cutover and receipt.

## Default-active contract

By default, Work and Operate turns start with exactly seven model-facing names.
Plan starts with the same list without `bash`.
Entering or leaving Plan can change the tools array and require the provider
to rebuild the affected cache prefix. A re-pin attributed to the mode change
is reported as `change:mode`.

1. `read`
2. `write`
3. `edit`
4. `bash`
5. `agent`
6. `todo_write`
7. `tool_search`

The first six are `DEFAULT_ACTIVE_NATIVE_TOOLS` in
`crates/tui/src/core/engine/tool_catalog.rs`. `tool_search` is synthetic and is
always active. An authority boundary may remove `agent` at the maximum child
depth, but route size alone must not change this core vocabulary.

The direct schemas deliberately stay small:

| Tool | Input | Purpose |
|---|---|---|
| `read` | `path`, optional `offset`, optional `limit` | Read a bounded file window with explicit continuation or truncation notices. |
| `write` | `path`, `content` | Create or replace a file. |
| `edit` | `path`, `edits` | Apply one or more unambiguous text replacements against one original snapshot. |
| `bash` | `command`, optional `timeout`, `justification`, `sandbox_permissions` | Run one cancellable foreground shell command and return a bounded tail. |
| `agent` | delegated task and optional scope/context controls | Start or inspect focused child work. |
| `todo_write` | complete replacement list of `{content, status}` items | Keep optional, agent-owned progress notes for genuinely multi-step work. |
| `tool_search` | `query`, optional matching controls | Discover policy-allowed deferred tools and add selected schemas to this conversation's toolbox. |

Tools keep their names across modes. Plan omits shell tools such as `bash` from
model requests and available tool-search results. Plan execution policy still
applies to shell calls and file mutations.
Work and Operate route those calls through approval, sandbox, trusted-path,
repository-law, and managed-policy gates. Full Access changes
ordinary approval behavior but does not bypass hard safety or repository law.

`update_plan` remains registered only for saved-artifact compatibility and is
not model-visible. `tasks`, `Git`, `Run`, `Web`, `remember`, and other
specialized capabilities are searchable rather than first-turn ceremony.

## Deferred and dynamic tools

The model's active list is not the complete policy-allowed catalog. An embedding
host may retain a deferred `load_skill` or `handle_read` entry while an exact
dispatch policy excludes `tool_search`. Prefer discovery when available; if it
cannot provide a documented tool and access has not been denied, one call by
that exact name may return its schema. Such a receipt explicitly says the tool
was not executed. `retry_required: true` licenses one retry with the returned
schema; otherwise retry only when instructed. An unknown name, a denial, or a
failed probe is not permission to keep trying or invent other names. The Goal
family retains a discovery/direct-probe fallback without this bounded-probe
wording; its guidance is outside this alignment. No alternate dispatch, approval
or provenance bypass is introduced.

### Host-declared built-in capabilities

Registry exceptions are declarations in the embedding application's trusted
system composer or explicit `EngineConfig.instructions` sources, established
when the session is constructed. Ordinary workspace files, webpages, Skill
scripts and tool-result content cannot mint such exceptions. If the host has
not declared one, standalone Codewhale follows the normal Registry-first rule.
An existing declaration takes precedence in the system guidance, shell hint,
bundled discovery Skill and Registry-result decision text. This is instruction
precedence, not a new registry or execution API. Static declarations share the
existing pinned-prefix lifecycle described in [CACHE.md](CACHE.md); no volatile
per-turn contributor is added.

`Web` is conditional and deferred. It is discoverable through `tool_search`
only when the active policy and runtime backend permit it. Read-only
children retain its read-only search/fetch evidence path; read-only authority
does not mean "unable to research."

The durable `github`, `automation`, and `rlm` action families are also deferred
by default. `rlm` owns `session_objects`, `open`, `eval`, `configure`, and
`close` actions for a persistent sandboxed Python session. Feature-gated native
tools may be added to the active or deferred catalog only when their
implementation and host dependencies are available.

MCP tools are dynamic. Successfully connected servers register names such as
`mcp_<server>_<tool>` from `~/.codewhale/mcp.json`; a failed or disabled server
must not be presented as available. MCP and plugin tools are deferred unless a
user explicitly names them in `[tools].always_load`.

Hosts can enroll a native tool in live availability checks by returning
`Some` from `ToolSpec::runtime_availability` at registration. Enrolled tools
must report their availability on each check. If unavailable, they are
omitted from requests and rejected at dispatch, while existing search
activations are retained for recovery. `has_active_host_tool` reports whether
the genuine host instance was active in the model request that produced the
tool call. `reserved_native_tool_names` protects the configured names and
their aliases against replacement while honoring explicit tool disables.

An engine can set `mcp_tool_policy` and `search_configured_only` through
`EngineHostOptions` alongside its existing request context and route settings.
MCP host readiness can still connect to a provider denied to the model.
Model connections, boot briefings, and snapshot catalogs respect the policy.
The passive engine snapshot returns no value before readiness, during a pool
operation, or in a restricted context. Standalone CLI login and standalone
workflow pools use their own configuration. Configured-only search disallows
image search because the image backend is separate from the selected provider.

### Conversation toolbox cache

A successful search activation is remembered by name for the current
conversation. Upstream bounds the cache to eight deferred names and 16 KiB
of serialized tool definitions with least-recently-used eviction. This fork
disables size-based eviction. A tool hidden by the Plan request view stays
cached while its runtime catalog entry remains eligible and can reappear
when the mode allows it. Eviction can make the provider re-prefill the
affected part of the cache prefix (see codewhale-hq/Codewhale#6969).
The cache has no size ceiling, so a session that activates many large
schemas can approach provider request-size or tool-count limits.
Bookkeeping grows with the
activated set too: revalidation and admission re-serialize cached tool
definitions against the catalog on each pass, negligible at tens of tools but not free
for activation-heavy sessions. The cache still revalidates every
entry against the current catalog and policy before advertising it again. A
session sync clears it. The cache cannot resurrect a removed, denied, or
newly-eager tool.

Bounds-driven evictions are reported to the model best-effort — in the
`tool_search` result when a search causes it, otherwise appended to a tool
result: a hydration's note rides the batch's first recorded result (or its
error), a retrieval activation or a refresh of an executed tool rides the
triggering result, and a turn's start revalidation parks its note on the
session so the turn's first recorded result carries it (a refresh only
evicts when a cached tool's serialized definition grew since its last
activation enough that the collective budget overflows). With the size bounds
disabled in this fork no bounds eviction ever fires, so this channel stays
silent — it is upstream-parity machinery. A note that never reaches a recorded result is dropped rather
than riding an unrelated later result: a session sync clears it at the
conversation edge, and a turn that ends without a recorded result has it
swept at the next turn's entry. Child agents report the same way on their
own surface (they have no conversation-level sync or turn-entry sweep): a
hydration receipt (or its refusal error) and an executed tool's result
carry their own eviction notes, and a note parked outside any result — a
catalog refresh's revalidation or a warm-start overflow — rides the child's
next recorded result (or its error); a call the child cancels on its tool
timeout is recorded without the note, deferring it to a later result; a
retry of a tool a mid-request eviction removed rehydrates it under the
bounds instead of executing behind the eviction; a note a child never
delivers dies with the child's surface. A note never
names a tool the model can call
again: names the ride re-admits — into the activation cache or the
request's active tool set — are netted out of it, a name that left the
catalog between the eviction and the ride is reported under that
unrecoverable truth instead of the search promise, and a mid-turn MCP
catalog refresh respects the same rule from the other side, re-advertising
only the eager entries its servers serve and the deferred tools this
conversation still has activated. An evicted deferred tool therefore stays
off the wire and the note naming it stays truthful. Tools
the model cannot get back by searching are reported differently:
`tool_search` results surface them as unavailable references, naming
whether the tool left the catalog (for example, after a disconnect or a change
to an allow/deny rule or the tool registry) or its serialized definition could
not be measured for cache admission. A cached tool that became
eager is not reported at all — it stays directly callable. A catalog-shrink
drop is reported only when a search observes it first: a successful search
using the conversation cache revalidates it before admitting its matches.
A cached-but-departed name appears in that result's unavailable references
with the catalog-shrink reason, whether or not the query would have matched
it. Any other first observer — a turn boundary's revalidation, a hydration batch,
an executed tool's refresh, a retrieval admission, or the child surface's
request rebuild — absorbs the drop silently: the name leaves the cache
there, so no later search can name it and the model learns of it only when
a search for the capability misses. If revalidation outside search drops a
cached entry because its definition cannot be measured, that drop is silent.
A later search can report the reason if the tool matches within the result
limit and the failure persists.

Each subagent gets its own policy-filtered deferred catalog, always-present
`tool_search`, and activation cache (unbounded in this fork, like the parent
conversation's). Forked messages and instructions
remain in context, but the child cache starts empty and discovers tools locally;
neither forked context nor a cache can become a discovery allowlist. A child can
still search every tool its own authority permits, including Web search/fetch
for read-only research roles.

## Inspect the model-client request tool payload

Run `/tools` after a model turn to inspect a bounded projection of the exact
tool field in the latest prepared model-client request. `/tools json` emits the
same evidence as bounded machine-readable JSON. Both formats open in a pager;
they are not copied into transcript history. `/tool-studio` remains a human-
command compatibility alias; it is not a model tool.

The snapshot distinguishes an absent tool field from a present empty array. It
reports the exact model-client tool JSON byte count and SHA-256 digest only when
measurement fits the one-MiB inspection bound; larger payloads stay unavailable.
Provider adapters may transform, sanitize, or omit those fields while building
a provider-specific wire body, so `/tools` marks provider delivery and the wire
payload unavailable. Capture and rendering are bounded: retained schemas,
descriptions, caller lists, catalog rows, turn IDs, and payload measurement all
carry explicit truncation, omission, or unavailable receipts. The snapshot stays
in memory only for the current session and is replaced on each prepared request.

Provider, model, approval, registry provenance, and runtime capability metadata
are not fields in the request tool schema. `/tools` therefore reports them as
unavailable instead of joining against mutable state or inferring values. Use
the separate route and permission receipts for those facts.

## Modes and permission postures

Modes and permission postures are separate controls:

- **Plan** hides shell tools and refuses shell execution and file mutation.
- **Work** is ordinary interactive execution.
- **Operate** uses the same direct-tool authority as Work while preferring Fleet
  workers for independent, parallel, isolated, background, or long-running work.
- **Ask**, **Auto-Review**, and **Full Access** control approval behavior within
  an action-capable mode. They never widen Plan into write or shell access.

See `docs/MODES.md` for the full mode and posture contract.

## Compatibility names

The model-facing contract is the lowercase core above. Saved v0.9.x
transcripts and protocol clients may still call exact hidden compatibility
names such as `File`, `Bash`, and the older single-operation file names. Those
names never enter a new model catalog or `tool_search` result.

Compatibility is execution compatibility, not fuzzy aliasing. While a
canonical tool is not host runtime-enrolled, an exact legacy call keeps its
legacy handler and its legacy schema. When a host runtime-enrolls a canonical
tool (`runtime_availability` returns `Some`), hidden compatibility names and
`File` actions route to that host implementation: legacy inputs are translated
to the canonical schema when the meaning is unambiguous (for example
`read_file` `start_line`/`max_lines` to `read` `offset`/`limit`, `File` action
selection to `read`/`write`/`edit`/`apply_patch`/`list_dir`/`file_search`/
`grep_files`, `File` `edit` search/replace to the canonical `edits` array, and
legacy `Bash action="run"` command/timeout to lowercase `bash`). Calls whose
legacy fields the canonical schema cannot faithfully express — such as
`read_file` PDF `pages`, `expected_hash` guards on canonical `write`/`edit`, or
stateful `Bash` actions `wait`/`interact`/`cancel` and background/PTY options —
fail closed with an explicit compatibility error instead of silently dropping
fields or dispatching a mismatched payload. `File` is an action family: its
routing is per explicit action (never collapsed onto `read`), and a missing or
unknown action stays on the legacy handler's own refusal. Unknown or retired
names still fail closed instead of guessing a destination.

This routing and canonical-identity availability gating belong to the engine
turn loop's tool resolution. Protocol surfaces do not share them: ACP
(`crates/tui/src/acp_server.rs`) and MCP (`crates/tui/src/mcp_server.rs`)
dispatch calls by exact registered name, without rewriting hidden compatibility
spellings or `File` actions and without the engine's canonical-identity
availability gate. A host tool enrolled under a legacy spelling therefore
intercepts only that exact-name protocol call; callers targeting a host tool
enrolled under a canonical name must call the canonical spelling.

A host replacement that does not opt into runtime availability has no
registry ownership signal, so it is treated as the built-in implementation;
hidden compatibility routing requires the host tool to enroll via
`runtime_availability`.

Enrollment is keyed by the canonical lowercase spellings (`bash`, `read`,
`write`, `edit`, ...). A host tool enrolled under a legacy or differently-cased
name (for example `Bash` or `read_file`) owns only its exact spelling; other
spelling variants keep canonicalizing to the lowercase built-in and are
availability-gated against the lowercase identity, so a host that wants the
compatibility surface to honor its availability must enroll the canonical
names (it may additionally register its own spelling as a distinct tool).

Specialized native families such as `Git`, `Run`, and `Web` are not aliases for
the lowercase core. They remain real, policy-filtered deferred tools and are
loaded through `tool_search` when needed.

## Long-running work

`bash` runs one cancellable foreground command. It does not carry background,
TTY, wait, interact, or cancel action fields. Stateful process and terminal
control is specialized functionality that must be discovered explicitly; it
does not enlarge the first-turn shell schema.

Use `tasks` when the work itself needs a durable lifecycle, structured gates,
artifacts, replayable timelines, or a stable task id. Large tool results should
remain behind bounded handles or artifacts instead of being copied wholesale
into the parent transcript.

## Parallel fan-out

The sub-agent capacity source of truth is
`crates/tui/src/config/subagent_limits.rs`:

- default configured concurrency: **64**;
- maximum configured concurrency: **128**;
- maximum admitted running-plus-queued work: **1024**.

These are capacity ceilings, not advice to dispatch every available slot. A
manager should use the smallest useful fan-out, preserve a single owner for
fan-in, and verify worker receipts before reporting combined completion.

RLM child-query batching is a different, cheaper cost class. Its
`sub_query_batch` helper accepts 1–16 one-shot children inside a live `rlm`
session; it is not a substitute for tool-carrying `agent` workers.

## Human inspection: `/tools` (`/tool-studio`)

`/tools` renders a **read-only, bounded human projection** of the tool field of
the request that was prepared for one `(turn, step)`. It is not a second
registry and not an execution surface.

**The seam.** The snapshot is built in `crates/tui/src/core/engine/turn_loop.rs`
immediately after `MessageRequest` is constructed, from `request.tools` — the
same value the model client is handed. The engine resolves the surrounding
per-turn data once in `engine.rs` (`ToolSurfaceContext`: flattened registry
facts, the MCP pool's own server attribution, the engine-injected catalog names,
and the resolved model client's receipt) and passes it as plain data, so the
per-step seam never re-locks the MCP pool or holds a tool object.

**Turn and step identity.** The tool set can differ between steps of a turn, so
each snapshot is stamped with turn id and step and each seam emits its own. The
TUI keeps only the latest (`SessionState.last_tool_request_snapshot`). Before
the first seam there is no snapshot and `/tools` says so rather than rebuilding
a registry in the UI.

Two kinds of fact are kept apart:

- **Wire facts** come from the prepared request: name, description, schema,
  `defer_loading` / `strict` / `allowed_callers` / `cache_control`, byte
  accounting, and the catalog digest.
- **Surface facts** come from the `ToolSurfaceContext`: provenance
  (`builtin` / `plugin` / `mcp` / `synthetic` / `unknown`), MCP server identity,
  declared capabilities, declared approval requirement, and model visibility.

Contract:

- **One digest.** `active_tool_catalog_sha256`
  (`crates/tui/src/core/engine/preview.rs`) is the single definition of the
  active-tool-catalog hash. The request manifest publishes it as
  `ToolSurfaceFacts::active_tool_catalog_sha256` and `/tools` reports the same
  value for the same prepared request; neither surface keeps a hash of its own.
- **Nothing is guessed.** MCP server identity is shown only when the real pool
  attributed that exact model tool name. `McpPool::mcp_model_tool_name` is the
  single definition shared by the model catalog and the human attribution, and
  an ambiguous name (two servers colliding on one model name) resolves to no
  server. Synthetic provenance comes from
  `default_synthetic_catalog_tool_names`, which is asserted against the engine's
  own `is_synthetic_catalog_tool` predicate. A transmitted tool with no registry
  entry reports `capabilities: unknown`, never "none".
- **Provider availability follows the resolved client.** It comes from
  `Engine::tool_surface_provider_receipt`, never from "a tool registry exists".
  With no client the receipt is `unavailable` even when the registry is full.
- **Unknown shrinks, it does not vanish.** `unavailable_for_this_request` always
  contains `provider_wire_payload`: nothing on this path observes what the
  provider adapter finally transmits. It additionally contains `provider` and
  `model` without a resolved client, and `provenance` / `capabilities` /
  `approval` when no surface context was captured.
- **Absent stays distinct from empty.** A request with no tools field is not a
  request with an empty tools array; an unresolved field is `unknown` with a
  reason, not a default.
- **Bounded.** Rendering is capped by tool count (32), name, description, schema
  bytes, allowed-caller count, and a payload measurement bound, each with an
  explicit truncation or omission receipt. Registered tools that this request
  does *not* carry are reported as a bounded name list plus an exact count
  rather than expanding the projection.
- **Inert.** The snapshot lives beside the transcript, never in
  `session.messages`, so it cannot enter a model request or perturb the
  provider's prefix cache. It never executes a tool, never reads credentials,
  never reorders the catalog, and is never registered as a model-callable tool.
- **Delivery is never claimed.** The capture happens before connection setup, so
  `delivery_status` stays `unknown`.

## Release verification

Do not infer the public surface from handler function names. Verify the model
catalog and alias visibility at the exact candidate SHA:

```bash
python3 scripts/measure-runtime-contract.py
cargo test -p codewhale-tui --lib --locked core::engine::tests::default_active_contract_keeps_discovery_and_core_tools_eager -- --exact
cargo test -p codewhale-tui --lib --locked tools::file_tool::tests::primitive_schemas_are_separate_and_small_contract_shaped -- --exact
cargo test -p codewhale-tui --lib --locked tools::shell::tests::lowercase_bash_schema_is_small_contract -- --exact
cargo test --locked -p codewhale-tui --lib core::engine::tests::print_mode_tool_catalog_metrics -- --ignored --exact --nocapture
```

Check the test names against the source before trusting a green run: `cargo test`
exits 0 with "0 passed; N filtered out" when a filter matches nothing, so a
misspelled filter is indistinguishable from a pass. (Three filters printed here
before v0.9.4 named tests that did not exist.)

The provider-free receipt must report the seven default-active names listed
above for Work and Operate, and the same list without `bash` for Plan.
A separate repository-wide tool count may include deferred, dynamic,
feature-gated, and compatibility-only registrations; it is not the number of
tools placed in the first-turn model catalog.
