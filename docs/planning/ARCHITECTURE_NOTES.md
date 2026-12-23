# Architecture Notes — Vush

> **Status:** Proposed MVP architecture (v0.1, 2026-11-01), updated after Phase 0. This is a baseline for phase-by-phase agent planning, **not** an as-built description of the engine: only the Phase 0 foundation (workspace, crate layout, toolchain pin, CI), the P1.1 plan types in `vush-core`, the P1.2 `vush-config` crate (which reads YAML and JSON test files into the plan), the P1.3 checks in `WorkloadPlan::new`, which reject everything the schema forbids, and the schema reference (`docs/config-schema.md`) exist so far. `vush validate` (P1.4) reads and checks test files, and `examples/` (P1.5) holds sample tests in both formats. Phase 1 is complete. P2.1 adds the protocol boundary in `vush_core::protocol`: HTTP request and response types, pinned failure kinds, hop, attempt and step records, and the `HttpExecutor` trait that `vush-http` will implement. P2.2 adds `vush_http::Executor` (hyper, hyper-util, a Vush connector, and rustls with `ring`) and core's hop loop in `vush_core::runner`. P2.3 adds `vush_http::Executors`, which shares pools by HTTP version and TLS trust, `tls.ca_file` and `tls.insecure`, and core's attempt loop `run_step` with opt-in retries. P2.4 adds a bounded cookie jar to each session, so no cookie or `Authorization` crosses between users on a shared connection. P2.5 reads response bodies to the end with at most `max_response_size` kept, adds opt-in bounded gzip and br decoding (`http.decompress`), bounds request and response heads, and pins every failure text, with a canary test proving no secret reaches one. P2.6 tests the executor's contract point by point against in-process servers, and gives every failure kind a real cause. P2.7 replaces hyper-util's client with Vush's own connection pool: HTTP/1.1 runs on hyper's connection API, with certain reuse for hops in a row, and HTTP/2 runs on h2 behind a stream gate, so a hop that ends while it waits for a stream never sends its request. Host lookups, which nothing can cancel, are bounded, and timing tests run on a frozen clock. Phase 2 is complete. P3.1 adds `vush_core::runner::ScenarioRunner`, which runs one iteration of a scenario's steps (requests with the status check, `wait` and `repeat`), reports each step to a sink, ends at the first failed required step, and treats a `repeat`'s `deadline` as a hard limit. P3.1 is complete. P3.2 fills `${...}` references into requests and takes variables out of responses with `extract` (headers and JSON), using core's own one-pass JSON reader, and a failed step clears the variables it extracts. P3.2 is complete. P3.3 checks responses with `expect.body_contains` and `expect.json`, after the status check and before `extract`, with typed comparisons that P3.4's `if` will reuse, and one read of the body serves a step's checks and extractions. P3.3 is complete. P3.4 runs `if` steps: `when` is judged once, as the `if` starts, with P3.3's typed comparisons, and the chosen branch runs in the same walk, under the limit around the `if`. P3.4 is complete. P3.5 runs the file-level and scenario `setup` and `teardown` once each, on the same walk, each run with its own session and keeping to `hook_timeout` as a hard limit, and decides their order and failure policy: a teardown runs once its setup started. P3.5 is complete. P3.6 caps what a step fills in from its templates at 64 MiB, with JSON counted as written, and checks the cap before each copy; `vush validate` checks `max_variables` per user and refuses a literal URL with no host; a step's identical JSON reads are built once; and `examples/shop.yaml`, a login flow, runs on the real executor. P3.6 is complete. Phase 3 is complete. No command sends traffic yet. Names, configuration examples, and implementation libraries are illustrative unless explicitly marked as requirements or decided.
>
> **Project name:** **Vush** (confirmed 2026-11-01). **CLI binary:** `vush` (e.g., `vush run test.yaml`). Repository: `https://github.com/Weilei424/vush`. Cargo packages: `vush`, `vush-core`, `vush-http` (decided in Phase 0), plus `vush-config` (decided in P1.1, created in P1.2). Final command flags remain to be determined during the relevant phase. This document is canonical for architecture decisions; `IMPLEMENTATION_PLAN.md` owns phase scope and `BACKLOG.md` owns execution status.

## 1. Vision and scope

Build a performance-focused load- and smoke-testing CLI written in Rust, optimized for high request-generation throughput, low CPU/memory overhead per virtual user (VU), high concurrency, accurate workload timing, and quick startup. Users define tests initially in **YAML or JSON**, both mapping to the same internal workload model.

### Required for MVP

- Runs on Linux (x86_64, arm64) and macOS (Apple Silicon, Intel), plus a Linux Docker image for `linux/amd64` and `linux/arm64`. CI builds, lints and tests natively on all four targets from Phase 0 onward.
- HTTP/1.1, HTTP/2, HTTPS/TLS, connection reuse, configurable connection-pool isolation.
- HTTP methods, URLs, headers, bodies, credentials/cookies, redirects, timeouts, and explicit opt-in retries.
- Stateful, multi-step scenarios with variable interpolation; JSON and header extraction; cookies/tokens; response assertions; pauses; structured conditional branches; bounded loops.
- Global, per-scenario, and per-VU setup/teardown lifecycle hooks (declarative workflows for MVP, not arbitrary embedded scripting).
- Three **distinct** load drivers: fixed/ramping concurrent VUs (closed); fixed/ramping **scenario-iteration starts** (open); target or cap on **HTTP request starts**, including multi-step workflows. Global and per-scenario request-rate controls.
- Bounded admission queues and bounded in-flight work. New arrivals are dropped if queue is full; accepted work can expire after a configured maximum wait. Sampled asynchronous drop-event diagnostics with authoritative loss counters.
- Default persistent state per VU; state reset/persistence configurable. Default shared HTTP transport pool; per-scenario/per-VU isolation configurable independently of state.
- Low-overhead aggregate metrics by default, optional detailed sampled/per-request records, thresholds, text summaries, stable JSON output, useful CLI exit statuses.
- Configurable graceful stop: stop scheduling at end of duration, **drain accepted non-expired work**, and await in-flight requests. Every request/hook must have a finite timeout; process interruption is a separate path.
- Comparative benchmarks against Grafana k6 under identical workloads plus absolute measurements of throughput, resource use, and scheduler accuracy.

### Explicitly not in MVP

JavaScript/TypeScript and Python runtimes, user-defined scripting handlers, a custom human-language-like DSL or its grammar/AST, non-HTTP protocols, runtime protocol plugins, distributed orchestration, a GUI, Windows binaries, persistent job storage, and DLQ replay. Retain stable component boundaries so these can be introduced later without replacing the engine.

### Performance aspirations, not promises

- Efficient very-high-concurrency operation, with **100,000 mostly idle/sleeping VUs** as an eventual *benchmark target*, not an unconditional supported limit.
- Maximize throughput and minimize per-VU memory/CPU while preserving trustworthy timings.
- Define numerical performance budgets from repeatable benchmarks in Phase 7; do **not** invent throughput, memory, or latency guarantees in advance.

## 2. Architectural principles

1. **Rust owns the hot path.** Input adapters compile into an immutable, validated execution plan; execution does not interpret YAML/JSON at request time. Future languages should primarily construct plans, with explicit opt-in dynamic hooks on a slower path.
2. **Distinct layers.** Configuration parsing, planning/validation, scheduling, scenario execution, protocol transport, VU state, and telemetry have separate interfaces.
3. **Bound everything.** Queues, active tasks/iterations, loops, HTTP response capture, retained variables, runtime memory, event logging, and per-request/hook duration must be bounded or externally configurable with safe defaults.
4. **Measure generator shortcomings.** Arrival deadlines, actual admission/start times, scheduling lateness, rejection/expiry, achieved vs target throughput, and test wall time are separate measurements.
5. **No silent workload substitution.** Drops are not retried from an event sink; HTTP retries are opt-in and counted as additional physical attempts; never silently substitute request-rate for iteration-rate semantics.
6. **Isolate user context from transport.** Per-VU cookies, auth, and variables must not leak through shared clients/pools.
7. **No unbounded instrumentation.** Aggregation is the default; record-level output is gated and sampling/filtering is explicit.
8. **Phase plans can decide details.** Architecture invariants are binding; crate names, chosen libraries, exact config key names, and algorithms are provisional until the relevant phase design is approved.

## 3. Logical architecture

```text
YAML/JSON -> Parser -> Schema Validator -> Plan Compiler -> Immutable WorkloadPlan
                                                        |
Global Setup -> Scenario Setup -> VU Setup              v
                                         Workload Coordinator / Scheduler
                                          |      |           |
                               VU closed  |  Iteration   | Request-start pacing
                                          v      v           v
                                  Bounded admission / permits
                                          |
                                  ScenarioRunner (per iteration)
                                  |   |       |        |
                            VU state  flow logic  assertions  extraction
                                          |
                              Protocol boundary: HttpExecutor (one hop per call)
                                          |
                                 HTTP adapter/client pools
                                          |
                            Metrics events / local aggregation
                              |                         |
                         Reports                    DropEventSink
                              |
                            Teardown + exit status
```

*Diagram is logical, not a prescription for a centralized mutex/queue. Closed-model VUs may bypass an open-model arrival queue; use bounded permits or sharded queues when appropriate.*

### Component contracts

| Component | Owns | Must not own |
|---|---|---|
| CLI | Commands, invoking `vush-config`, output selection, process exit mapping, signals | HTTP flow execution, parsing test files |
| Input adapter / Plan Compiler (`vush-config`) | YAML/JSON decoding, defaults, strict validation, source locations in errors, compilation into typed, immutable plan | Runtime network I/O or VU scheduling |
| `WorkloadPlan` (`vush_core::plan`) | Typed, read-only plan with all text forms parsed and defaults resolved; `WorkloadPlan::new` is the only way to get one | Parsing libraries, serde, reading the environment, clock or files, holding environment values |
| Workload Coordinator | Global lifecycle, scenario activation, stop/drain sequencing, fairness and capacity budgets | HTTP protocol details |
| Scheduler / Rate Controller | Closed/open load models, intended timestamps, ramp stages, per-scenario/global request-start budgets, admission/expiry accounting | Parsing and response validation |
| VU Manager | VU identity, persistent/resettable state, reuse, resource limits, per-VU lifecycle | Global queue policy |
| ScenarioRunner | Ordered steps, bounded if/loop semantics, interpolation, fail-fast iteration behavior, think time, hooks; its request driver owns the attempt loop (retries, backoff) and the hop loop (redirect limit, attempt deadline) | Owning HTTP socket pools, per-user transport state or aggregate reporting |
| Protocol boundary (`vush_core::protocol`) | One executor trait per protocol (`HttpExecutor` for HTTP): one wire request per `send`, which takes a finite absolute deadline on the caller's clock (the executor and core's `Timer` share one clock), a pure `follow` for redirects, a per-user session type; protocol-neutral failure kinds, hop timing and hop/attempt/step records | Scheduling VUs, following redirects, retrying, library error text |
| HTTP Adapter (`vush-http`) | HTTP 1.1/2, TLS, pooling, per-hop deadlines (taken as given, on tokio's clock, but capped at `MAX_DURATION`, 30 days, after the hop's start), the redirect rules (`follow`), the per-user session (cookies, `pool: vu`), streaming/response bounds | Scheduling, retry or redirect loops, per-user state outside the session, global counters |
| Metrics Collector | Low-contention counters/histograms/gauges; merge, snapshots, labeling | Full response retention by default |
| DropEventSink | Best-effort bounded sampled records of rejected/expired work | Truth source for drop counts; replay |
| Reporter | Human summary, versioned JSON, thresholds and CI exit-code mapping | Modifying ongoing load |

### Rust workspace structure (crate layout decided in Phase 0 and P1.1)

A Cargo workspace with clear ownership boundaries and a modest crate count rather than premature micro-crates:

```text
Cargo.toml          # virtual manifest: shared package fields, lints, dependency versions
Cargo.lock
rust-toolchain.toml # pinned toolchain shared by local development and CI
.github/workflows/ci.yml  # fmt + clippy/test matrix on the four supported targets
crates/
  vush/            # binary: CLI, reports and command handling
    tests/         # CLI integration tests
  vush-config/     # YAML/JSON reading, defaults, file:line errors, builds the plan (from P1.2)
  vush-core/       # typed workload plan, protocol boundary, scenario interpreter, VU state, coordinator
  vush-http/       # HttpExecutor implementation (from P2.2)
  vush-metrics/    # optional later extraction from core when justified by dependencies
examples/          # later phases
benchmarks/        # or benches/ per actual harness (Phase 7)
docs/
  config-schema.md # schema v1 reference: the YAML/JSON test file format
docs/planning/
  ARCHITECTURE_NOTES.md
  IMPLEMENTATION_PLAN.md
  BACKLOG.md
```

The workspace manifest, the three Phase 0 crates, the toolchain file and the CI workflow exist as of Phase 0, and `vush-config` exists as of P1.2. `vush-metrics`, `examples/` and the benchmark directory are still proposals; confirm against the actual tree before planning a phase. Root agent-instruction files (`CLAUDE.md`, `AGENTS.md`) are local-only and gitignored.

Potential dependencies to assess per phase: Tokio for async runtime/tasks/time; a mature async HTTP stack (e.g., reqwest atop hyper) with TLS/HTTP2; Serde for JSON report output; clap for CLI; bounded histograms or equivalent for quantiles. Evaluate maintenance, version, licensing, and memory/throughput before committing. Avoid version pins in this baseline.

Config reading is decided (P1.2): `vush-config` uses `saphyr-parser` events for YAML and its own strict JSON reader, and both build one tree with a location on every value. There is no Serde on this path, because typed deserializers turned big integers into floats and couldn't locate later errors in JSON.

## 4. Runtime semantics / contracts

### 4.1 Work unit and time definitions

- **Scenario:** an immutable ordered/structured flow of steps and scenario-level load settings.
- **Iteration:** one run of a scenario's flow by a VU; may contain 0..N physical HTTP attempts according to branches/retries.
- **Attempt:** one try of a request step; `retry.attempts` caps them at no more than 10. **Hop:** one `send` within an attempt, the first plus one per redirect followed; `http.redirects` caps the redirects followed at no more than 20. A hop puts at most one request on the wire, and none when it fails in `prepare` or `connect`, before its request is handed to a connection. An attempt's timeout covers all of its hops: core reads its clock once as the attempt starts and gives every `send` the same absolute deadline, an instant on the caller's clock. It is always finite: a timeout too long to add to the clock gets the latest instant core finds by halving it. The executor and core's `Timer` share one clock (tokio's, for `vush-http`), and `send` uses the deadline as it is, adding no time of its own: one called at or past its deadline fails as `timeout` in `prepare` and sends nothing, unless its session belongs to another executor, which fails as `invalid_request` first. An executor may also cap a hop at `MAX_DURATION` (30 days) after its start, which no attempt's timeout exceeds, and `vush-http` does: a hop's deadline is the earlier of the caller's and that cap, and every check the hop makes reads it, so the cap ends a hop as the caller's deadline does. Only a direct caller of `send` can pass a later deadline than the cap. A hop that runs out of time fails as `timeout`, with one exception: a request that fails its own checks while it is prepared fails as `invalid_request`, however long the checks took, because core never retries `invalid_request` but may retry a `timeout`. The one gap no design removes is the executor's own check of the deadline just before it hands a request over. A rejected redirect, or a chain longer than `http.redirects` when that is 1 or more, ends the attempt without a hop. With `redirects: 0` no redirect is followed, and the `3xx` is the attempt's response.
- **Request start:** instant a hop begins after any rate admission (Phase 5 decides whether every hop or only each attempt's first hop is admitted); distinguish from a logical request step and from request completion.
- **Scheduled timestamp:** intended iteration/request time from the workload plan (monotonic clock).
- **Active load window:** interval in which new work is scheduled (e.g., 60s).
- **Drain window:** afterward, queue drains and in-flight operations finish/timeout; no new scheduled arrivals.
- **Total run time:** setup + active window + drain + teardown; reported separately from the configured active duration.

Record both `scheduled_at` and `started_at` where the scheduling model applies. Treat per-request and per-iteration timings independently, using a monotonic timer.

### 4.2 Load models

1. **Closed VU model:** N persistent VUs independently loop through scenarios; each VU starts the next iteration only after its previous iteration ends. Supports fixed VUs and ramping active VU counts. A fixed run stops after a duration or after a per-VU iteration count (the smoke-test form).
2. **Open iteration-arrival model:** planned new scenario iteration starts at fixed/ramped rate, independently of iteration completion. An admitted iteration acquires an available bounded VU worker; each VU retains its own state on reuse. No overlapping iterations on one VU. Reject when admission capacity exhausted.
3. **Request-start rate model:** explicit workload control for physical HTTP request starts, not complete iteration starts. It is implemented at the HTTP step boundary with configurable global/per-scenario budgets and a defined VU/iteration demand source. Complex flows may be unable to achieve a requested target because dependent steps are serial; report achieved vs target and waiting/backlog. Configure this as an explicit distinct mode or pacing policy; **never** imply iteration rate equals request rate.

Initial default for request rate: rate is a **non-guaranteed target with bounded burst/admission**, rather than a promise or infinite catch-up. Phase 5 design must nail down strict-cap vs target-rate options, fairness across scenarios, pacing algorithm, and how requests are counted when HTTP retries occur. Do not pretend these are resolved.

### 4.3 VU state and transport

- VU state is isolated per user: variable namespaces, captured data, cookies, credentials/tokens, loop-local values; defaults persist across iterations. Config can reset per iteration or by other explicit scope.
- A `WorkloadPlan` is immutable/shared; mutable VU state is exclusively owned by one active VU task at a time.
- Shared HTTP client/pool is the default, with configurable per-scenario/per-VU pooling. Sharing transport does **not** share cookies/credentials; avoid a global shared cookie jar. Under HTTP/2, the values of `Authorization`, `Proxy-Authorization` and `Cookie` go as never-indexed literals (RFC 7541 §7.1.3), so no user's credential stays in a shared connection's header compression table. HTTP/2 multiplexing may share sockets where permitted. Under `shared`, scopes share a pool only when their HTTP version and TLS trust (the system's roots, the same `ca_file`, or `insecure`) match, so a connection made without verification never serves settings that verify. Under `vu`, each user also has its own TLS session cache, so users never resume each other's sessions. A connection idle for 90 s is closed by the next hop to its origin or by the pool's sweep, which runs every 90 s, so one no hop asks for can stay open up to about 180 s. That bound holds while the sweep runs. The sweep runs on one runtime and ends with it, and the next connection the pool stores on a runtime starts another, so a library caller that uses one pool on several runtimes can see an untouched connection stay open longer once the sweep's runtime ends. Vush's CLI runs one runtime. The pool is Vush's own: HTTP/1.1 runs on hyper's connection API and HTTP/2 on h2. Each connect runs on a task of its own, bounded by the longest attempt timeout the pool serves, so it ends even when the hop that started it is dropped, and its connection then joins the pool. A host lookup runs on the system's resolver, a blocking call nothing can cancel, so it runs on past its connect's limit until the resolver returns. A pool, or all of a transport's per-user pools, runs one lookup per host at a time and at most 64 at once; past that, a connect fails at once as `dns`. A lookup still queued for the blocking pool ends when its last connect leaves: it frees its place at once, and its call never runs. Its task stays queued until a blocking thread takes it up and drops it, and it still counts toward a second cap: the same pool or pools have at most 256 lookup tasks at once, running or queued; past that too, a connect to a new host fails at once as `dns`. Dropping a runtime waits for the lookups still running on it (P5.6). A hop that waited on a connect reports that connect's own failure. An origin has one HTTP/2 connection that takes new streams: when ALPN makes more than one connect HTTP/2, the first becomes the origin's and the others close unused. A hop takes its origin's HTTP/2 connection if it has one, and otherwise the idle HTTP/1.1 connection returned last. Under `http2`, one hop per origin connects at a time and the others wait for it. Under `http1` and `auto`, a hop with no connection to take starts a connect of its own, and takes whichever comes first: that connect's connection, an HTTP/1.1 connection another hop returns, or, under `auto`, a stream on an HTTP/2 connection another hop's connect makes. HTTP/1.1 reuse is certain for hops in a row: a hop puts its connection back before `send` returns, once it has read the body to the end. The exception is a connection whose request write is still waiting, because the server answered early and stopped reading. It is put back only once hyper is ready, and the next hop opens a new connection meanwhile. Each HTTP/2 connection has a stream gate. A hop gets a stream only while the streams Vush has open on the connection are fewer than the server allows, and Vush hands h2 its request in the same poll. Otherwise the hop waits in a first-in, first-out queue, in `connect` and naming no connection, so a hop that times out or is dropped while it waits never sends its request. Under HTTP/1.1 and HTTP/2, a hop checks its deadline just before it hands its request over, in the same poll: one past it hands nothing over and fails as `timeout` in `connect`, even when its connection or stream came free in the poll its timer fires in. Everything the hand-over needs, under HTTP/2 the request's head and a copy of h2's sender, is made before the check, so only the hand-over follows it. h2's `send_request` takes the connection's lock, so a hop that waits there past its deadline still hands its request over: that wait is inside h2, where no check can follow it. A new connection takes no stream until the server's first `SETTINGS` arrive, so its first request waits for them, up to about one round trip (not measured), and against a server that never sends them its hops time out in `connect`. A request turned down unsent, because its connection closed or died or sent `GOAWAY`, goes to another connection, because it never reached the server. The exception is a connection that was fresh for the hop, from a connect the hop started or waited on, even one it started before another connection sent it on: the hop then fails as `connection_closed` in `connect`, so a server that always breaks, or that answers every new connection with `GOAWAY`, can't keep it reconnecting. A `GOAWAY` after the connection opened a stream sends every hop on, fresh or not, while the draining connection finishes its open streams. A hop is in `headers` once Vush hands its request to a connection: under HTTP/1.1 when the pool hands hyper the request, and under HTTP/2 when `send_request` takes it. hyper can commit to an HTTP/1.1 request on its connection's own task at any moment after, unseen, so `headers` means the request may have been sent: a hop that times out just after the hand-over counts as maybe sent even when hyper then drops it unsent, an over-count, never an under-count. A request hyper hands back unsent takes the hop back to `connect`. Until the hand-over the hop is in `connect`, has sent nothing, and names no connection, whether it waits for a connect, for an idle connection, at a gate, or for a new connection after a refusal. A connection's setup times go to the first hop that hands it a request. A stream the gate gave a waiting hop that hasn't taken it yet is withdrawn when the server's stream limit falls, so only a request already handed over can go out late. Residual: if a server lowers its stream limit in a later `SETTINGS`, a request Vush handed to h2 just before can go out after its hop ended, when a stream frees. Vush has no safety net for this (user decision, 2026-11-27). A session remembers its executor, which refuses any other. An HTTP/1.1 connection whose writes wait, with nothing written, for longer than its pool's longest request timeout fails and closes. A write waits only for its own exchange, whose hop has timed out by then. The exception is a server that answered early and stopped reading: the next hop on the connection can then fail sooner, as `timeout`, though no conforming server could answer it. Without the limit, hyper would keep flushing a timed-out or dropped hop's request body to a peer that never reads it. HTTP/2 connections have no such limit: a dropped stream frees its data. Instead, an HTTP/2 connection the pool has let go (by the sweep, at a checkout that finds it stale, as a spare from ALPN, by a retire, or with the pool) gets 1 s to close once no stream is left on it, and is then dropped, which closes its socket even when the peer has stopped reading and h2's `GOAWAY` can't be flushed. A dropped HTTP/1.1 connection is closed by hyper, and its writes are bounded by the limit above.
- Per-user protocol state (cookies, and the user's own pool under `pool: vu`) lives in a session that the executor defines and core owns: one per VU and one per hook run. The executor holds none, so a shared executor can't carry one user's cookies to another. The session's cookie jar follows RFC 6265 with fixed bounds: a request's own `Cookie` names win over the jar's, a full jar drops expired cookies and then the least recently used, and cookies don't separate by port, as in browsers.
- Response bodies are read to the end, and at most `max_response_size` (64 MiB at most) of each is kept. Opt-in gzip and br decoding is bounded by the same limit. A `206` body is never decoded, because a byte range is a slice of the encoded bytes (RFC 9110 §14.1.2). The response marks a body cut at the limit `truncated`, and one still in a coding the executor didn't remove `encoded`: its `Content-Encoding` names a coding other than `identity`, and decoding is off, the status is `206`, or the coding isn't one Vush decodes. Neither is a failure. Response heads are bounded at 100 headers over HTTP/1.1 and at 16 KiB over HTTP/2 as h2 counts them: each field's name and value plus 32 bytes, `:status` included (RFC 9113 §6.5.2). h2's count has two gaps: it doesn't count a field it would refuse the head for (below), and it counts a section anew at each frame from the fields it has stored so far, the pseudo-header fields it drops later included, but leaves `:protocol` out, so a `:protocol` field counts only in the frame that holds it and a head that goes on in a later frame can be larger in full. h2 refuses a header list that reaches its advertised setting, so Vush advertises one byte more. An HTTP/2 response with a field value that starts or ends with a space or tab, or with a `TE` field, in an interim head, the final head or the trailers, is malformed (RFC 9113 §8.2.1, §8.2.2) and, unless h2 drops the field (below), fails as `protocol`, with its stream reset, so the `Set-Cookie` of a head Vush refuses is never stored. Trailers come after the head, so a head's cookies stay when its trailers fail. h2 0.4.20 drops some fields without refusing the response, so Vush never sees them: it cuts a trailer section over 16 KiB to the fields that fit, so Vush checks trailers only as far as h2 keeps them; it drops the pseudo-header fields that open a trailer section (RFC 9113 §8.3), one of each name; it drops the pseudo-header fields defined for requests that open a head (§8.3), one of each name, keeping only `:status`, so such a head is accepted and, if final, its `Set-Cookie` stored; and it drops a field it would refuse a section for (a connection-specific field, a `TE` other than `trailers`, a misplaced or repeated pseudo-header field) when the frame that holds the field ends inside a later field. Closing these needs an h2 change (BACKLOG, deferred). An HTTP/1.1 head of up to 408 KiB (417,792 bytes) always passes, and a longer one can pass when one read brings it in, with memory bounded by hyper's read buffer.
- Variables are typed JSON values (P3.2). As text, a string is itself, a number and a boolean are written as JSON writes them, a list or object is compact JSON, and `null` has no text, so using it fails the step as `unset_variable`. A `json` string that is exactly one reference keeps the value's type. Text goes into a URL percent-encoded, so a value can't add a segment or a query. It goes in as written only when it starts a `path`, or comes before a `url`'s or `base_url`'s path, query or fragment has started, at a `/`, `\`, `?` or `#` after its `://`. A `\` counts because URL parsing reads it as `/` in `http` and `https` URLs. Before parsing a URL or a `base_url`, the adapter refuses one whose authority is empty, as `invalid_request`, because the parser would skip the empty authority and read the next segment as the host. A redirect's `Location` gets the same check before it is resolved, and fails as `invalid_redirect`. A step that fails, for any reason, clears every variable it extracts, so no later step reads a stale value.
- Variable interpolation is typed or explicitly encoded, and never automatically prints secrets. Label scopes for global setup data (read-only snapshot), scenario setup, and per-VU mutable data.
- Limit size/count of variables, cookies, response buffers, and allowed extraction results. Defaults/limits must be documented and tested.

### 4.4 Scenario runner

Supported declarative operations in MVP: `request`, `wait`, `if/else`, `repeat` with a bounded count, extract from JSON path/header, assertions on HTTP status/content/selected JSON fields, and interpolation into subsequent requests. With no expected status configured, any 4xx or 5xx response fails the step, so a smoke test of a broken endpoint can't pass silently. A failed required step aborts the **current iteration**, records the reason, then permits a subsequent iteration. There is no automatic continuation through a failed token dependency: a missing extracted value or unset variable fails the step and is never replaced with an empty string.

The runner (P3.1) is `vush_core::runner::ScenarioRunner`. It is built once per scenario per run, from the shared plan. Building numbers every step in pre-order (a `repeat`'s rounds reuse the numbers). It refuses no kind of step. Since P3.4 an `if` judges its `when` once, as it starts, against the variables with typed comparisons (P3.3's rules): `all` and `any` judge left to right and stop at the condition that decides them, and a missing variable ends the iteration as `unset_variable`, naming the `if`, unless the comparison is `exists`. The chosen branch runs as a frame in the same walk, under the limit around the `if`, and an `if` isn't reported. Since P3.2 the runner fills `${...}` references into requests and takes variables out of responses with `extract`. Since P3.6 each request step, its request and checks together, and each `if` fills in at most `MAX_FILLED_SIZE` (64 MiB) from its templates, checked before each copy, and going over fails as `unset_variable`. The cap counts JSON as written, so a value copied whole into a `json` body can take up to about 16 times its written size in memory. `vush validate` checks `max_variables` per user: it counts the distinct names a scenario's `vu_setup`, `steps` and `vu_teardown` extract. Core reads response JSON with its own reader, in one pass that builds only the values asked for, so a value no path leads to is never stored. An extraction's value is at most `max_variable_size`, and a check is told only that a list or object is one. A string or number a check reads is copied whatever its size, bounded only by `max_response_size`. Since P3.6 identical reads of one path are built once, so the strings, numbers and other scalars a step's checks copy add up to at most twice its body: a check that only looks and one that compares in full keep separate copies, even on one path. Copies for extraction, and lists or objects compared in full, are each bounded by `max_variable_size`. `body_contains` searches with fixed extra memory. A JSON extraction refuses a body the executor marked `encoded`, even when its bytes would parse as JSON, and fails as `extract`. Since P3.3 a step's checks run in order after the status check, `expect.body_contains` and then each `expect.json` check, before `extract`. Comparisons are typed, with nothing converted, and one read of the body serves the step's JSON checks and extractions. An iteration takes the user's number and iteration count (`vu.id` from 1, `vu.iteration` from 0), the user's session and variables (typed JSON values), and the read-only environment, global and scenario values. Each request step's report (step number, attempts, failure category) goes to the caller's sink as the step ends, and the runner keeps nothing for it. The iteration ends as `Completed` or as `Failed { step, failure }`: a failed required step ends it wherever it is, and an optional step's failure is reported while the walk goes on. There are eight stable failure categories: `unset_variable`, `no_response`, `status`, `body_contains`, `json`, `truncated`, `extract` and `deadline`. Without `expect.status`, 200 to 399 pass. A `repeat`'s `deadline` is a hard limit, timed from the loop's start. Limits nest and the earliest applies. It caps every attempt, retry delay and `wait` inside, and nothing starts once it runs out. A request step it cuts short that would fail fails as `deadline`, and a step that passed stays passed. The iteration then ends naming the outermost `repeat` whose own deadline passed. A step that ends after its limit, even a loop's last, ends the iteration the same way, unless a required step's own failure ended it first. One that ends exactly at its limit doesn't, so a loop whose last step ends there finishes normally. P3.5 applies the same rule to `hook_timeout`. P3.5 runs hook lists on the same walk: `FileRunner` runs the file-level `setup` and `teardown`, and `ScenarioRunner::run_setup` and `run_teardown` run a scenario's. Each run makes its own session, keeps to `hook_timeout` from its start, and ends as `HookEnd` (`Completed` or `Failed { step, failure }`). A scenario's hook steps are numbered after its `steps`, `setup` then `teardown`, and a `FileRunner` numbers its `setup` then its `teardown`. The caller keeps the `global` and `scenario` stores a hook's `extract` writes and lends them to the next run, so a teardown sees what its setup wrote.

Setup/teardown scopes: global once, per-scenario once per run, and per-VU upon allocation/disposal. All use the same bounded declarative operations with constraints appropriate to the scope. **Failure policy, decided in P3.5 for global and scenario hooks:** the file `setup` runs first, each scenario then runs its `setup`, its users and its `teardown`, and the file `teardown` runs after every scenario's `teardown`. A failed file `setup` starts no scenario, and a failed scenario `setup` starts none of its users, while other scenarios go on. A teardown runs once its setup started, whatever else failed, and sees what its setup wrote. Any failed hook fails the run, and a failed teardown changes no request metric and stops no other teardown. **Provisional for per-VU hooks until Phase 4:** per-VU setup failure retires that VU and records failure.

Loops must have static/configured maximum iterations and execution deadline; condition expressions are limited structured comparisons/boolean composition, **not** an embedded general-purpose interpreter. Custom human-readable DSL is explicitly postponed.

### 4.5 Queue overload, expiry, drain and dropped-work events

- Open arrivals have bounded admission queue and bounded active-iteration capacity. On full queue: immediately reject **new** arrival; increment an authoritative counter with reason `queue_full`.
- Accepted queue entries may expire before execution if their configurable max delay is exceeded; increment `expired_before_start`. They **must not** be silently executed late.
- On active-window close: stop producing new arrivals, drain **accepted non-expired** entries, wait for all in-flight operations to complete within their individual finite timeouts, and then run teardown. Expired entries are accounted as not executed.
- No automatic replay or retry of dropped/expired arrivals. Do not enqueue an entire payload/body in telemetry. Sampled drop records (scheduled timestamp, scenario, reason, wait, metadata) flow through a separate bounded nonblocking sink. If diagnostics sink overflows, increment `drop_events_lost`; authoritative `dropped_work` counters are independent.
- Emergency signal handling (SIGINT/SIGTERM), hard cancellation, and shutdown deadlines require explicit policies in Phase 5/8; normal completion must not kill in-flight work.
- Never let the diagnostic sink or a single queue lock constrain the traffic hot path unnecessarily.

### 4.6 HTTP and retry semantics

- Support HTTP/1.1, HTTP/2, TLS/HTTPS; redirect policies; timeouts; connection reuse; request bodies/headers/auth/cookies.
- One logical HTTP step may produce multiple physical attempts only if retry policy is explicitly enabled. Report logical-step success/failure **and** physical attempt counts and timings separately. Retry can alter achieved traffic; rate policies must specify whether they apply to physical attempts (recommended) and account accordingly. Each attempt makes one or more hops (redirects). The executor makes one hop per call and never retries or follows a redirect itself; core's driver does both, so it sees every hop before it starts. A redirect to another origin never carries `Authorization`, `Proxy-Authorization`, `Cookie` or `Host`. A `TRACE` request never carries `Authorization`, `Proxy-Authorization`, `Cookie` or a body (RFC 9110 §9.3.8): validation and the adapter's preparation refuse them, and the adapter never adds the session's cookies to one. A request without content never carries a `100-continue` expectation (RFC 9110 §10.1.1): validation refuses a literal one with no body, an empty `body` or an empty `form`, and the adapter's preparation refuses one whose encoded body is empty. The executor never walks a JSON body nested deeper than 128 levels (`vush_core::protocol::MAX_JSON_DEPTH`, the same as `vush-config`'s file limit, which no file's body reaches): `send` refuses one as `invalid_request` and `follow` won't keep one on a redirect, so a library caller's value can't overflow the stack there. A value that would nest a `json` body past 128 levels where it is placed fails the step as `unset_variable` before anything is sent. Dropping a value still walks all of its levels, so callers bound what they build.
- Retries (`run_step`): an attempt is retried after a `5xx`, a status from 600 to 999 (which RFC 9110 §15 treats as a server error; the response keeps its real status), or any failure except `invalid_request`, `invalid_redirect` and `too_many_redirects`. Each attempt gets the full timeout, restarts from the original request and uses the same session. The fixed backoff runs through core's `Timer`, never after the last attempt. Whether a method may be retried follows the original method's idempotency, even if a redirect changed it.
- Stream or limit response bodies. Extract/validate necessary data before dropping buffers; only retain full responses on explicit opt-in and within limits.
- Avoid leaking auth headers, session cookies, passwords, tokens, or sensitive bodies into metrics, failure diagnostics, and JSON output.

### 4.7 Metrics and reporting

**Always-on low-overhead metrics:** scheduled/admitted/started/completed/failed iterations; attempted/completed HTTP requests; response status categories; transport errors; assertion failures; dropped work by reason; drop diagnostic events lost; in-flight VUs/requests; scheduler lateness; queue delay/depth; per-request duration; full iteration duration; active-window achieved RPS/IPS; aggregate data sent/received; resource use in benchmark harness.

- Histograms/quantile estimation for p50/p90/p95/p99 without storing all events by default; use bounded, mergeable storage or well-defined approximation.
- Label metrics by bounded dimensions (scenario, static step name, status/error category); avoid unbounded dynamic URL/path/user IDs.
- Optional raw request event recording must be bounded, filtered/sampled and asynchronous, with explicit data-redaction rules.
- Separate latency of network request from scheduler delay, queue delay, iteration time (including think time), and drain time.
- Threshold rules on p95 latency, error rate, request/iteration rate, and dropped-work ratio; any configured failed threshold affects exit status. Distinguish workload generation failures from SUT failures.
- Provide stable, **versioned** JSON results with units and definitions, CLI summary, and machine-readable exit codes. Proposed initial codes: `0` passed, `1` thresholds/assertions failed, `2` config error, `3` generator/runtime failure; exact mapping finalized in Phase 6.

### 4.8 Nonfunctional and safety constraints

- Default finite request/hook timeouts. A slow or malicious target must not indefinitely hang ordinary completion.
- Protect against hostile response sizes, decompression amplification, excessive redirects, unbounded test variables/loop counts, and infinite queue growth.
- Avoid secrets in logs, crash dumps, sampled events, example configs, or versioned output; document environment variable/secret injection.
- User controls which targets are tested. Do not implement stealth/evasion or amplification-oriented features.
- Non-idempotent request retries (e.g., POST) are **off by default** and require explicit user configuration.
- Use deterministic clocks/injected timer or simulated scheduler tests where possible to verify scheduling semantics without flaky sleeps.

## 5. Configuration schema

Schema v1, the YAML/JSON test file format, is defined in [`docs/config-schema.md`](../config-schema.md). It owns the file format: keys, types, defaults and text forms. Runtime semantics stay owned by this document, and a conflict on those is a bug to resolve. YAML and JSON encode the same typed plan, `vush_core::plan::WorkloadPlan`.

## 6. Quality gates / architectural verification

- **Correctness:** deterministic scenario step ordering, branch/loop bounds, state isolation, extraction and cookie behavior, no unintended request replay, correct HTTP1/2/TLS/timeout semantics.
- **Conservation of scheduled work:** every scheduled arrival is accounted as queued/admitted then started/completed, explicitly rejected, expired, or cancelled; never double count. Distinguish *logical* work and *physical* attempts.
- **Timing:** verify clock and arrival spacing against predictable local fixture; compare intended to achieved load and scheduler lag under forced overload.
- **Graceful completion:** stop new arrivals at deadline, drain admitted non-expired queue, wait for in-flight requests to finish/timeout, run appropriate teardown, and emit accurate active/drain/run durations.
- **Memory:** bounded queues, buffers and telemetry; test sleeping VU memory at several scales and a 100K aspirational benchmark where hardware permits.
- **Comparison:** reproduce equivalent k6 HTTP workloads with identical host, target, workload, connection reuse, and thresholds; report test environment and caveats. Do not claim superiority without evidence.

## 7. Provisional decisions to finalize during phase planning

| Decision still open | Default working assumption | Resolve by |
|---|---|---|
| Exact crate count and filenames | **Decided:** `vush` (bin), `vush-core`, `vush-http` under `crates/`, plus `vush-config` from P1.2 | Phase 0, P1.1 ✓ |
| Where the protocol executor interface lives | **Decided:** `HttpExecutor` in `vush_core::protocol::http`, implemented by `vush-http`; core has no dependencies | P2.1 ✓ |
| YAML parser, HTTP library, histogram implementation | YAML parser **decided**: `saphyr-parser`. HTTP library **decided** (P2.2, revised P2.7): hyper's connection API for HTTP/1.1 and h2 for HTTP/2, with Vush's own pool and connector, rustls with `ring`, and the system's trusted roots. Evaluate the histogram by feature/performance/security | P1.2 ✓, P2.2 ✓, Phase 6 |
| YAML/JSON schema and error location reporting | **Decided:** schema v1 (scenario-owned load, tagged steps); every error has a key path and a line and column in both formats, and never quotes a value from the file. `vush validate` prints one block per problem (P1.4 ✓) | P1.1 ✓, P1.2 ✓ |
| HTTP connection pool isolation algorithm | **Decided** (P2.3): `shared` pools by HTTP version and TLS trust; `scenario` and `vu` give each scenario or user a pool | Phase 2/4, P2.3 ✓ |
| Scenario runner shape and step-failure categories | **Decided** (P3.1): one `ScenarioRunner` per scenario per run; eight stable failure categories; a `repeat`'s `deadline` is a hard limit: a request step it cuts short that would fail fails as `deadline` (a step that passed stays passed) and ends the iteration, a step that ends after its limit ends the iteration too, and a loop whose last step ends exactly at its limit finishes normally | P3.1 ✓ |
| Variables, extraction and interpolation | **Decided** (P3.2): typed values; text percent-encoded in a URL once the path has started; first of repeated headers; all-or-nothing extraction; a failed step clears what it extracts; core's own one-pass JSON reader | P3.2 ✓ |
| Setup failure policies and hook data lifetime | **Decided** (P3.5) for global and scenario hooks: a teardown runs once its setup started; a failed file setup starts no scenario; a failed scenario setup starts none of its users; any failed hook fails the run. Per-user: retire the failed VU | P3.5 ✓, Phase 4 |
| Virtual-user reuse for open arrivals | Persistent bounded reusable VU pool; one iteration per VU | Phase 4/5 |
| Strict rate cap vs target-rate/burst semantics | Explicit mode/policy; no unbounded catch-up | Phase 5 |
| Fairness, budgets, queue topology and expiry | Bounded per-scenario admissions with clear global limits | Phase 5 |
| Threshold/error exit-code precedence | Stable tested mapping documented with JSON schema | Phase 6 |
| Signals vs endless drain | Respect normal drain; define emergency interruption separately | Phase 5/8 |
| Default limits (timeouts, buffers, loops, events) | Provisional values set in P1.1; adjust from measurements | Phases 1–6 |
| Numerical performance SLOs | Benchmark and publish baseline first | Phase 7 |

## 8. Agent collaboration / change control

- Invoke the supplied **Plan On Step** skill only with the exact phrase **`plan on phase N`** (or `plan on step N`). This baseline doc creation does not itself invoke that workflow.
- Before planning a phase, inspect the actual repository and the root `AGENTS.md`/`CLAUDE.md`/`GEMINI.md`; read all three docs here and existing specs/tests. Record resolved doc paths; do not duplicate planning files.
- Propose alternatives for unresolved target-phase decisions, get design approval, write a phase-specific spec and plan, update the checklist, and stop before coding as the skill requires.
- Do not silently change architecture invariants to make implementation easier. If a material deviation becomes necessary, document tradeoffs and obtain approval before implementation.
- Update this file only when a **material** architectural responsibility or default changes. Implementation-local decisions belong to phase specs/plans.

## 9. Backlog / future TODO (non-MVP)

- [ ] JavaScript/TypeScript input adapter compiling declarative workloads; benchmark its parsing/startup overhead.
- [ ] Python input adapter compiling workloads; isolate runtime, dependency and security model.
- [ ] Explicit dynamic scripting hooks for behavior not representable by declarative plans; measure slow-path overhead and limit hot-path usage.
- [ ] Design a new **natural-language-like declarative DSL** only after user research; grammar and AST are intentionally undefined.
- [ ] WebSocket and gRPC executors; then TCP/UDP and other protocols.
- [ ] Extensible protocol custom handlers, including scripting-driven handlers with isolation and runtime budgets.
- [ ] Distributed coordination, shard assignment, synchronized starts, cross-node result merging.
- [ ] Windows packaging, richer CI integrations, Prometheus/OpenTelemetry output and optional visual dashboard.
- [ ] Evaluate optional persisted drop-event archives and offline analysis; **not** automatic replay of rejected load.
- [ ] More sophisticated scenario branching/data sources, HAR/Postman import, and reusable test templates.
