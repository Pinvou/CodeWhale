# Host model HTTP policies

An embedding host can install an in-memory `ModelHttpPolicy` on
`Config.model_http_policy`. The primary model and its HTTP/1 fallback each
build a client through this policy. Vision inherits the same capability;
`Config.vision_model_http_policy` supplies an independent vision override.
These fields are not accepted from TOML/JSON or persisted to settings.

`VisionModelConfig` retains its original three fields (`model`, `api_key`,
`base_url`), so existing complete host struct literals continue to compile.
`Config::vision_model_config()` still resolves that configuration and its
inherited API key. `Config::vision_http_policy()` resolves the separate host
capability. Runtime API disk reloads and provider switches preserve both host
capabilities, including disabling and re-enabling vision. CLI/TUI config
reloads require the embedding host to reinstall its capabilities. This is
capability retention, not live migration of an already loaded Engine's vision
route: existing engines retain their initial vision tool selection. New engines, and tools
constructed from a fresh Config snapshot, consume the updated route.

Built-in Engine, direct workflow and child registries carry the capability
to the vision builder. A host that registers vision directly can use
`ToolRegistryBuilder::with_vision_http_policy` before `with_vision_tools`.
For standalone vision without a primary model client, the public registry
supports `with_vision_http_policy(policy).with_vision_tools(config, None)`.
The internal tool also retains its existing route-client constructor.

Model builders apply `SSL_CERT_FILE` extra roots (PEM bundle or DER) with
reqwest's standard platform-verifier backend. Android retains its existing
preconfigured Mozilla-root backend, which ignores these additional root
settings; this change does not add Android custom-CA support. The shared
`CODEWHALE_FORCE_HTTP1` (legacy `DEEPSEEK_FORCE_HTTP1`) default remains. A malformed
trust file does not disable certificate verification. Library-level vision
metadata inheritance requires an exact supported chat-completions route match
with logical-call idempotency enabled. Those matches retain the primary route's
headers, user agent and connection defaults; unrelated routes do not borrow its
authentication or context headers.
The trusted host policy runs after these defaults and can explicitly override
them, including TLS certificate validation. This is a capability for trusted
in-process host code, not an isolation boundary for untrusted policy plugins.
Only the embedding host can install an implementation; deserializing settings
cannot install one. Vision request authentication is still applied at request time.

Speech synthesis uses the model client and is covered. Voice transcription,
prompt suggestions, credential probes, MCP servers and separate Fleet worker
processes are outside this in-process hook. Constructing a primary client
invokes its hook for normal and HTTP/1 fallback transports. Verified Responses
replay uses a separate pair with the same host configuration. Each vision
client invokes its selected hook once. Policies should configure builders without assuming
one callback per logical request. Callback and host-modified builder failures
expose only a safe setup stage; a host needing private diagnostics should
record them inside its callback. They require host configuration correction,
not credential recovery or automatic provider fallback.
Replay on eligible HTTPS Responses routes requires the local replay key. If no
host policy is installed, the client derives the replay scope from its effective
route and credentials. An installed policy must also return a nonempty, stable
proof through `ModelHttpPolicy::responses_replay_scope` to enable encrypted
reasoning capture and replay. The proof must cover the route's effective
credentials and tenant, including host overrides. Return `None` when the
context is unknown or can change during the client's lifetime.

When upgrading an existing policy, the default implementation returns
`None`. On Responses routes that verify native tool continuation, text
replies remain available but native tools require a scope. Implement
`responses_replay_scope` for each such HTTPS route, rebuild the client when
its account or credentials change, and verify both a normal tool turn and
refusal with the scope absent.

Both HTTPS transports must authenticate the intended endpoint and use this
context. A changed proof takes effect when constructing a new client. An
existing client keeps the context it was built with.

The route scope binds the endpoint, effective headers, configured account, and
host proof. The private local HMAC key authenticates each captured item's scope,
provider and model identity, item ID, and opaque bytes. Someone who can copy or
edit a transcript cannot use that access alone to bind the captured state to a
different route. On replay, the current runtime requires a valid proof for the
exact item under its current scope and key.
The trust boundary relies on keeping the local key private and on the host
proof accurately describing any effective credential or tenant overrides.

Requests that replay opaque reasoning use the bound endpoint directly. Requests
without replayed items first try the direct endpoint and may reopen under the
normal redirect policy when it redirects. A redirected response cannot
establish a replay proof. The verified replay pair always sends
directly and overrides any redirect configuration the policy applies through
`configure`.

On routes that include encrypted reasoning, CodeWhale waits for the complete
native tool output before dispatch. It rejects a tool batch when the required
reasoning cannot be verified or when its layout cannot be preserved on the next
request. A completed batch with one verified encrypted reasoning item, one
nonempty assistant text item, and subsequent native calls can replay in its
original order. Nonempty rich text annotations and token log probabilities
cause refusal before dispatch. The stored proof
preserves the assistant item ID, phase and
content parts. Replay also checks that the saved text and calls still match
that output. The Codex route also preserves its `partial_answer` phase. Saved
mixed batches that require opaque reasoning contribute their visible text if
the proof cannot be verified, with the unreplayable tool chain omitted.
Completed ordinary assistant text and native calls remain replayable when the
route and response require no opaque reasoning. These routes refuse
native tools on plain HTTP or when an installed host policy supplies no replay scope.
Hosts can check the effective endpoint and the policy's
`responses_replay_scope` implementation. A local scope setup failure or a
redirect fallback can also prevent tool continuation. The TUI runtime log
records those reasons when logging is available. Run `codewhale doctor` to
locate the log directory. If CodeWhale cannot write to its runtime home,
check access to that directory for both the key and the log. Unix key creation
also requires atomic publication without replacement. On a filesystem or
platform where that operation is unsupported, creation fails and the reason is
logged. Existing valid keys can still be read. The runtime
does not execute text tool markers or inline REPL blocks on these routes. Plain
text replies can still complete.
