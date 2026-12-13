# Backlog — Vush

> **Status:** MVP planning baseline, 2026-11-01. Phase 0 complete 2026-11-01 (CI green on all four targets); Phase 1 complete 2026-11-11 (CI green on all four targets); Phase 2 complete 2026-12-12 (CI green on all four targets); Phases 3–8 remain baseline planning. `IMPLEMENTATION_PLAN.md` defines phase goals and acceptance criteria; `ARCHITECTURE_NOTES.md` is the architecture reference. This is a phase/task checklist, **not** a substitute for phase-specific design specs/plans.

## Status legend

- `[ ]` Not started
- `[x]` Complete, verified
- `[~]` In progress (replace with actual state in normal project workflow; GitHub Markdown may not render this as a checkbox)

## MVP acceptance contract

- **Vush** (`vush` CLI): Rust async, performance-first single-host HTTP load/smoke runner.
- YAML/JSON -> one typed plan; Linux, macOS, Docker CLI.
- Stateful workflows, extractions, cookies, assertions, think time, bounded control flow and scoped hooks.
- Fixed/ramping VUs, iteration arrival rates, and distinct request-start pacing with global/per-scenario controls.
- Bounded scheduling, dropped/expired work accounting and sampled nonblocking diagnostic events; no DLQ replay.
- Drain accepted non-expired queue and await timed in-flight work on normal test end.
- Human summary, stable JSON export, thresholds, CI exit codes; generator-vs-SUT metrics.
- k6-equivalent benchmarks and documented absolute measurement baselines; 100K sleeping VUs is aspirational.

## Phase 0 Execution Checklist — Repository foundation

> Spec: `docs/superpowers/specs/2026-11-01-phase-0-repository-foundation-design.md` · Plan: `docs/superpowers/plans/2026-11-01-phase-0-repository-foundation.md` (local only; `docs/superpowers/` is gitignored).

- [x] P0.1 Inspect actual repository, current code/tests, root agent instructions and existing planning doc paths.
  - Findings (2026-11-01): single root crate `vush` (edition 2024, no dependencies); `src/main.rs` is the `cargo new` hello-world stub; no tests, CI, `examples/` or `crates/` yet. `.gitignore` ignores `/target`. Toolchain rustc/cargo 1.96. `cargo fmt --check`, `cargo clippy --all-targets -D warnings` and `cargo test` pass on the stub. Root `CLAUDE.md` / `AGENTS.md` were copied from another project and have been rewritten for Vush. Project skill: `.claude/skills/plan-on-step/`.
- [x] P0.2 Resolve canonical `BACKLOG.md`, `IMPLEMENTATION_PLAN.md`, `ARCHITECTURE_NOTES.md` without duplicate files.
  - Resolved: all three live in `docs/planning/` (none at root, so no duplicates). Phase specs go in `docs/superpowers/specs/` and plans in `docs/superpowers/plans/` (neither directory exists yet; create them on first use).
- [x] P0.3 Initialize/build Rust workspace and `vush` CLI binary stub (design approved 2026-11-01; plan Tasks 1–3).
  - [x] Pin toolchain in `rust-toolchain.toml` (`1.99.1`, `rustfmt` + `clippy`); add `.gitattributes` (`* text=auto eol=lf`); clear the executable bit on `docs/planning/*.md`.
  - [x] Convert to a virtual workspace: resolver `"3"`, shared package fields (`0.1.0`, edition 2024, Apache-2.0, repository, `publish = false`), workspace `clap` 4.6, `unsafe_code = "forbid"`; remove root `src/`.
  - [x] Add crates `crates/vush` (binary), `crates/vush-core` and `crates/vush-http` (doc-only libraries, no inter-crate dependencies yet).
  - [x] Implement the clap CLI stub: `--help`/`-h` and `--version`/`-V` exit 0; no args prints help to stderr and exits 2; unknown arguments exit 2.
  - [x] Add 6 integration tests in `crates/vush/tests/cli.rs` (help, version, short flags, no args, unknown flag, `run` rejected before Phase 1).
- [x] P0.4 Set up `cargo fmt`, `clippy`, tests and CI (plan Task 4).
  - [x] Add `.github/workflows/ci.yml`: an `fmt` job, plus a clippy (`-D warnings`) and test (`--all-targets`, `--doc`, `--locked`) matrix on `ubuntu-24.04`, `ubuntu-24.04-arm`, `macos-15` and `macos-15-intel`.
  - [x] actionlint passes locally (via Docker).
- [x] P0.5 Add contributor README and root `AGENTS.md`/`CLAUDE.md`/`GEMINI.md` if missing and approved (plan Tasks 5–6).
  - [x] Root `CLAUDE.md` and `AGENTS.md` rewritten for Vush (2026-11-01).
  - [x] README: Development (commands, single-test example), supported targets table, optional local arm64 Docker check (verified: passed under emulation in 84s), MVP non-goals, compatibility policy.
  - [x] Refresh local `CLAUDE.md`/`AGENTS.md` with the actual layout, commands, toolchain and CI.
- [x] P0.6 Verify clean commands and `vush --help` / `vush --version`; record actual paths/commands in phase plan (plan Task 6).
  - [x] All four check commands pass locally on 1.99.1; every tracked file stages as `100644`; agent files and `docs/superpowers/` stay ignored.
  - [x] First CI run green on all four runners plus `fmt` (run 41338362501 on `13e08f1`, 2026-11-01).

## Phase 1 Execution Checklist — Input model and validation

> P1.1 spec: `docs/superpowers/specs/2026-11-02-phase-1-1-config-shape-and-plan-design.md` · Plan: `docs/superpowers/plans/2026-11-02-phase-1-1-config-shape-and-plan.md` (local only; `docs/superpowers/` is gitignored).
>
> P1.2 spec: `docs/superpowers/specs/2026-11-03-phase-1-2-yaml-json-reader-design.md` · Plan: `docs/superpowers/plans/2026-11-03-phase-1-2-yaml-json-reader.md` (local only).
>
> P1.3 spec: `docs/superpowers/specs/2026-11-06-phase-1-3-plan-validation-design.md` · Plan: `docs/superpowers/plans/2026-11-06-phase-1-3-plan-validation.md` (local only).
>
> P1.4 spec: `docs/superpowers/specs/2026-11-08-phase-1-4-validate-and-diagnostics-design.md` · Plan: `docs/superpowers/plans/2026-11-08-phase-1-4-validate-and-diagnostics.md` (local only).

- [x] P1.1 Agree versioned YAML/JSON configuration shape and typed immutable workload plan (design approved 2026-11-02, finished 2026-11-03).
  - [x] Value types in `vush_core::plan`: durations, rates, sizes and percentages, parsed from text with exact-value and rejection tables (plan Task 1).
  - [x] `Template` and `VarRef`: `${...}` parsing with `env`, `global`, `scenario`, `vu` scopes and `$${` escaping (plan Task 2).
  - [x] `JsonPath`: the `$.a.b[0].c` subset (plan Task 3).
  - [x] Plan data model: HTTP settings and limits with schema defaults, the three load models, steps, comparisons and thresholds (plan Task 4).
  - [x] `WorkloadPlan::new` as the only constructor: reports every structural error with a file-key path; the plan is read-only and `Send + Sync` (plan Task 5).
  - [x] `docs/config-schema.md`: schema v1 reference with one complete YAML + JSON example, built through the public API in a test (plan Task 6).
  - [x] Replace `ARCHITECTURE_NOTES.md` §5 with a pointer to the schema doc; refresh local `CLAUDE.md`/`AGENTS.md` (plan Tasks 6–7).
  - [x] All four check commands pass and `vush-core` still has no dependencies (plan Task 7).
  - [x] CI green on all four runners plus `fmt` after the user pushes (plan Task 7). Run 41595459312 on `176c882`, 2026-11-03.
- [x] P1.2 Parse equivalent YAML/JSON into the same plan, with `saphyr-parser` as the YAML library and no Serde. Creates `crates/vush-config` (decided 2026-11-02, design approved 2026-11-03, finished 2026-11-05).
  - [x] Crate scaffold, `ConfigError`, the located value tree and the reading budget (plan Task 1).
  - [x] One number rule for both formats, and the rule for unquoted YAML values (plan Task 2). Integers outside the range `i64::MIN` to `u64::MAX` are errors, never stored as `Float`. `010`, `0x10`, `.inf` and similar forms are errors.
  - [x] Strict JSON reader with locations, cross-checked against `serde_json` in tests (plan Task 3).
  - [x] YAML reader: aliases, merge keys, rejected forms and limits (plan Task 4). Duplicate map keys are errors in both formats.
  - [x] Compile `http` and `limits`, merged over the file level (plan Task 5).
  - [x] Compile the three load models (plan Task 6).
  - [x] Compile steps, requests, comparisons and conditions (plan Task 7).
  - [x] Compile thresholds and the whole file, add `parse` and `load`, and locate `PlanError`s (plan Task 8).
  - [x] Whole-crate tests: the schema example from both formats equals a hand-built plan, plus equivalence, diagnostics, limits, secrets and robustness (plan Task 9).
  - [x] `docs/config-schema.md` file rules, local docs and all four check commands (plan Task 10).
  - [x] CI green on all four runners after the user pushes (plan Task 10). Run 42150486584 on `33259a5`.
  - [x] Fixes from Codex's review (2026-11-05): a tagged `<<` key is an ordinary key, not a merge key.
  - [x] CI green on the first review-fix commits. Run 42156507464 on `c032215`.
  - [x] A fixed load key mixed with `stages` is reported at the later of the two keys, with the usual conflict message (user decision after Codex's second review, 2026-11-05).
  - [x] CI green on the load-conflict commits after the user pushes. Run 42162887348 on `7fce79e`.
- [x] P1.3 Validate durations, rates, load modes, loops, bounds, variable scopes and unsupported fields. All rules run in `WorkloadPlan::new` (design approved 2026-11-06, finished 2026-11-07).
  - Decided 2026-11-06:
    - A teardown's `extract` writes the same scope as its setup.
    - References are checked for scope and name, not order.
    - One duration ceiling of `720h` (30 days).
    - `status: []`, `all: []` and `any: []` are errors.
  - "Unsupported fields" needs nothing new, because P1.2 already rejects unknown keys. The nesting limit moved to P1.2.
  - [x] `PlanError.path` becomes a list of segments, errors move to `plan/error.rs`, and checks move to `plan/check/` (plan Task 1).
  - [x] Durations, rates and loads: the `720h` ceiling, zero timeouts and deadlines, zero fixed rates and `max_request_rate`, idle and zero-length ramps, and inherited timeouts reported once (plan Task 2).
  - [x] Requests, conditions and thresholds: `attempts` of 2 or more, the retry method rule, status codes 100–599, empty `status`, `all` and `any`, `${` in a request `name`, a `path` needing a `base_url`, and thresholds naming a real scenario (plan Task 3).
  - [x] Variables: `extract` names, and a scope and name check for every reference, with hints and positions (plan Task 4).
  - [x] Whole-crate tests through `parse`: every rule located, unusual keys escaped, and a `secrets.rs` row per new kind (plan Task 5).
  - [x] `docs/config-schema.md` rules, local docs and all four check commands (plan Task 6).
  - [x] Fixes from the final review (2026-11-07):
    - `WorkloadPlan::new` records at most `MAX_PLAN_ERRORS` (100) errors, then one `TooManyErrors`.
    - Path keys longer than `MAX_PATH_KEY_BYTES` (256) are cut to a `TruncatedKey`.
    - Before these fixes, a 9 KB alias-heavy file reached 831 MB. It now peaks at 69 MB, with the same error output.
  - [x] CI green on the P1.3 commits through the final-review fixes. Run 42408832373 on `2973bb1`.
  - [x] Fixes from Codex's review (2026-11-07):
    - **Nesting bound** (user decision: formalize the bound rather than enforce depth in core). The checks, and dropping a draft, recurse. `WorkloadPlan::new` now documents its tested limit: drafts nested up to 1,000 levels of `if`, `repeat`, `not` or JSON arrays validate on a 2 MiB stack, and a core test pins this. `vush-config` caps files far below that.
    - **Long keys that share a prefix.** A cut path key also keeps the key's length and an FNV-1a fingerprint, so two long keys with the same 256-byte prefix point at their own lines.
  - [x] CI green on the first Codex fixes. Run 42411279685 on `3e20947`.
  - [x] Fixes from Codex's second review (2026-11-07). These are inputs only a direct adapter can build, since the readers already reject them:
    - **Hand-built `var:` fields.** A `var:` field can hold any `VarRef`. Its name is now checked as an `extract` name is (`InvalidVariableName`, `ReservedVariableName`), so `VarRef::Env("")` no longer passes.
    - **Non-finite numbers.** A new `NonFiniteNumber` error rejects NaN and infinity in `json` bodies and in `equals`, `not_equals`, `gt`, `gte`, `lt` and `lte`.
    - **Audit.** A check of every public plan type found no other way past the parsers. `Template`, `JsonPath`, `Ratio` and `HttpMethod` can only come from their parsers.
  - [x] CI green on all four runners after the user pushes the second round of Codex fixes (plan Task 6). Run 42413645903 on `150d504`.
- [x] P1.4 Implement `vush validate` and meaningful config diagnostics (design approved 2026-11-08, finished 2026-11-08).
  - Decided 2026-11-08:
    - `vush validate` only. `dry-run` moves to the phase that adds `vush run`, because it also needs run-time checks.
    - One block per problem, in the style of `rustc`. No source lines, because those would print values from the file.
    - One or more files per command. Exit status 0 if every file is valid, 2 otherwise.
  - Diagnostics stay bounded and keep P1.2's rule: no value from the file appears, only key paths, with keys escaped and cut to 64 characters. `ValueError`'s `Debug` output still prints all of `input`, so don't surface it through `{:?}`, `unwrap` or `expect` on file input.
  - [x] Clearer messages: text forms and word lists name themselves on a wrong type, and a bad `<<` value reached through an alias points at the `<<` (plan Task 1).
  - [x] "Did you mean" hints on unknown keys and step kinds, offering only keys valid at that spot (plan Task 2).
  - [x] `vush validate <FILE>...`: problem blocks, status lines and exit codes, tested through the binary (plan Task 3).
  - [x] README link to `docs/config-schema.md`, the schema doc, architecture notes, local docs and all four check commands (plan Task 4).
  - [x] Fixes from the final review (2026-11-08):
    - A hint never offers a key that would conflict with one already in the map, such as `url` beside `path`, or `stages` beside a fixed load's keys.
    - The list of keys to offer is built once per map, and only when a hint is needed.
    - `docs/config-schema.md` says a bad `<<` value reached through an alias is reported at the `<<`.
  - [x] CI green on all four runners after the user pushes (plan Task 4). Run 42503992380 on `8faab92`.
  - [x] Fix from Codex's review (2026-11-08): usage errors and help escape control characters in every argument and in the program name, so a newline can't forge an output line. Arguments are escaped rather than rejected, because a real file name can hold a control character.
  - [x] CI green on the Codex fix after the user pushes. Run 42505419884 on `3969d19`.
- [x] P1.5 Add fixtures, examples and checks of the schema doc against the code (design approved 2026-11-09, finished 2026-11-11). P1.5 closes Phase 1.
  - Decided 2026-11-09:
    - Valid examples go in `examples/`, and test-only broken files go in `crates/vush/tests/invalid/`. The schema doc's complete example is checked straight from the doc, not copied.
    - Each broken file's exact `vush validate` output is recorded in a golden `.stderr` file and compared byte for byte. `VUSH_BLESS=1 cargo test -p vush --test fixtures` rewrites the goldens, and it never hides a failure.
    - The schema doc owns the schema. Code that disagrees with it gets fixed. A documented default or limit changes only with the user's approval.
  - [x] Pin the UTF-8 error locator's CR, CRLF, byte-order-mark and multibyte branches, and check one invalid file through the binary (plan Task 1).
  - [x] `examples/` holds smoke, flow and rate tests in YAML and JSON. Each pair builds the same plan. All six pass `vush validate`, and so does the schema doc's complete example (plan Task 2).
  - [x] 21 broken files with byte-for-byte golden output, folder guards and a mixed run (plan Task 3).
  - [x] Every default in the schema doc's tables and prose is checked against the plan the compiler builds. The File rules limits and `720h` are checked against the constants (plan Task 4).
  - [x] The README points to `examples/` and the bless command, and the roadmap's source tree lists `examples/` (plan Task 5).
  - [x] Fixes from the reviews (2026-11-10 and 2026-11-11):
    - A bless run lists the goldens it rewrote. It writes straight to stderr, because `cargo test` hides `eprintln!` output from passing tests.
    - The `fixtures.rs` header and the `several-problems.yaml` comment describe what they hold, and the README says bless re-records the `.stderr` files.
  - [x] CI green on all four runners after the user pushes. Run 43060171180 on `5b34dd4`. Phase 1 is marked complete here, in the README, in `IMPLEMENTATION_PLAN.md` and in `ARCHITECTURE_NOTES.md` (plan Task 5).

## Phase 2 Execution Checklist — HTTP executor

> P2.1 spec: `docs/superpowers/specs/2026-11-11-phase-2-1-protocol-boundary-design.md` · Plan: `docs/superpowers/plans/2026-11-11-phase-2-1-protocol-boundary.md` (local only; `docs/superpowers/` is gitignored).

- [x] P2.1 Implement protocol-neutral request/observation/error boundary (design approved 2026-11-11, finished 2026-11-11).
  - Decided 2026-11-11:
    - One `HttpExecutor::send` call is a hop: it sends one request on the wire, or none when it fails in `prepare`. Core's driver owns the attempt loop (retries, P2.3) and the hop loop (redirects, P2.2). `vush-http` supplies the redirect rules as a pure `follow`.
    - The trait lives in `vush_core::protocol::http`, and `vush-http` implements it from P2.2. `vush-core` keeps no dependencies.
    - Per-user state lives in a session type that `vush-http` defines and core owns. That state is cookies, plus the user's own pool under `pool: vu`. The executor holds none.
    - There are ten pinned failure labels and four stage labels. A failure carries fixed text, never library text, URLs or values. `Debug` never shows a value.
    - A rejected redirect ends the attempt with `invalid_redirect`, and a chain longer than `http.redirects` (when that is 1 or more) ends it with `too_many_redirects`. Neither one is a hop. With `redirects: 0` the `3xx` is still the response.
    - A throwaway spike fitted the draft trait to reqwest, and to hyper with hyper-util and its own connector. It recommends hyper for P2.2.
  - [x] Failure kinds and stages with pinned labels (plan Task 1).
  - [x] Hop timing, sizes and outcomes, and hop, attempt and step records (plan Task 2).
  - [x] `JsonValue` and `HttpRequest` with redacted `Debug`, and an owner for every plan field (plan Task 3).
  - [x] `HttpResponse` and `HttpHop` with redacted `Debug` and `record()` (plan Task 4).
  - [x] The `HttpExecutor` trait and its contract, a fake executor driven through generics, and `Send` futures (plan Task 5).
  - [x] Architecture notes, local docs and all four check commands, with `vush-core` still free of dependencies (plan Task 6).
  - [x] Fixes from the final review (2026-11-11):
    - The contract, the failure docs and the architecture notes now say `too_many_redirects` applies only when `http.redirects` is 1 or more. With `redirects: 0` the `3xx` is the response.
    - The executor contract now states the shape of `follow`'s next request (an `Absolute` URL and an empty `query`), and that a `3xx` without a `Location` gives `Ok(None)`. It also says a session must only be used with the executor that made it.
    - New tests pin a failed hop's connection, sizes and timing through `record()`, and the escaping of response header names.
  - [x] CI green on all four runners after the user pushes (plan Task 6). Run 43117235155 on `be1e1aa`, 2026-11-11.
- [x] P2.2 Support HTTP1.1/2 over HTTP/HTTPS; redirects, methods, headers, query and bodies (design approved 2026-11-12, finished 2026-11-14).
  - Spec: `docs/superpowers/specs/2026-11-12-phase-2-2-http-executor-design.md` · Plan: `docs/superpowers/plans/2026-11-12-phase-2-2-http-executor.md` (local only).
  - Decided 2026-11-12:
    - **Libraries:** hyper and hyper-util with Vush's own connector, plus `h2` to classify HTTP/2 failures. rustls uses `ring` only, with the system's trusted roots (`rustls-native-certs`).
    - **Scope:** HTTPS is in P2.2. `tls.ca_file` and `tls.insecure` stay in P2.3, and until then building an executor that uses them fails.
    - **The hop loop** is `vush_core::runner::run_attempt`. It shares the attempt's timeout using the hop times, so core still has no dependencies and no clock.
    - **The join:** `path` joins `base_url` with one `/`, not by RFC 3986 resolution.
    - **Encodings:** query values use `%20` for a space, forms use `+`, and JSON keeps integers exact.
    - **Default headers:** a `Content-Type` per body kind, and `User-Agent: vush/<version>`. Repeats of one header name keep their order, and the order across names isn't kept.
    - **`follow`:**
      - It follows `301`, `302`, `303`, `307` and `308` that carry a `Location`.
      - `POST` becomes `GET` on `301`/`302`, and every method except `HEAD` becomes `GET` on `303`.
      - It drops `Authorization`, `Proxy-Authorization`, `Cookie` and `Host` on an origin change.
    - **`vush validate` rejects:**
      - bad and forbidden header names
      - control characters in literal header values
      - literal non-`http(s)` schemes
      - credentials in URLs
      - a query or fragment in `base_url`
      - `CONNECT`
  - [x] Core's hop loop, `run_attempt` (plan Task 1).
  - [x] Validate-time header, URL and method checks (plan Task 2).
  - [x] Request preparation and JSON encoding in `vush-http` (plan Task 3).
  - [x] `follow` (plan Task 4).
  - [x] The connector and TLS (plan Task 5).
  - [x] The executor and `send`, tested against in-process servers (plan Task 6).
  - [x] Redirects end to end through `run_attempt` (plan Task 7).
  - [x] Schema doc, architecture notes and local docs (plan Task 8).
  - [x] Fixes from the final review and two Codex reviews (2026-11-14):
    - A hop that waited on another hop's failed shared connection fails as `connect` in `connect`. A malformed chunked body is `protocol`, not `connection_closed`.
    - A request holds at most 4,096 header names of its own. Past that it fails as `invalid_request` in `prepare` instead of panicking in `http` or hyper.
    - The whole hop, preparing included, runs against one deadline. The `HttpExecutor` contract says only preparing can run past `timeout`.
    - The refused-port test fixtures hold a loopback connection open, so a connect is refused on macOS too instead of timing out.
  - [x] CI green on all four runners after the user pushes (plan Task 8). Run 43666322885 on `77a1eed`, 2026-11-14.
- [x] P2.3 Support pooling configurations, TLS, explicit timeouts and opt-in retries. Define `pool: shared` when scenarios differ in TLS or HTTP version; a connection opened with verification off must never serve a scenario that kept it on (design approved 2026-11-15).
  - Spec: `docs/superpowers/specs/2026-11-15-phase-2-3-pools-tls-retries-design.md` · Plan: `docs/superpowers/plans/2026-11-15-phase-2-3-pools-tls-retries.md` (local only).
  - Decided 2026-11-15:
    - **`tls.ca_file` adds to the system's roots.** `SSL_CERT_FILE` and `SSL_CERT_DIR` already replace the system store. The file is read once, is at most 1 MiB, and must hold only usable certificates. `insecure` wins over `ca_file`, which is then not read.
    - **`pool: shared` shares by connection profile:** the HTTP version plus the trust (the system's roots, the system's roots plus one `ca_file`, or `insecure`). Profiles that differ never share a connection.
    - **`pool: scenario`** gives each scenario one pool for its steps and hooks, and the file-level hooks one more. **`pool: vu`** puts the pool in the session, and copies of a session share it.
    - **One builder per run:** `vush_http::Executors::new(&plan, test_dir)`. `BuildError::Unsupported` goes away.
    - **A session belongs to its executor** (answers P2.1's question). Another executor's session fails at once with `invalid_request` in `prepare`.
    - **Time bounds:** idle connections close after 90 s. Background connects are bounded by the longest attempt timeout of the requests the pool serves.
    - **Retries** run in `vush_core::runner::run_step`, which sleeps through a `Timer` trait that core defines. A `5xx`, or any failure except `invalid_request`, `invalid_redirect` and `too_many_redirects`, is retried. Codex's seventeenth review of Phase 2 added a status from 600 to 999. Each attempt gets the full `timeout`, starts again from the original request, and uses the same session. There is no backoff after the last attempt.
    - **Caps:** `retry.attempts` is at most 10 and `redirects` at most 20, checked by `vush validate`. A step records at most 210 hops.
    - **Deferred:** the waiting hops' real kind after a failed shared connect (P2.6), retry accounting against `rate` (P5.1), and any backoff other than a fixed one.
    - Final review (2026-11-17): under `pool: vu` each user also has its own TLS session cache (8 servers), so users never resume each other's sessions.
  - [x] The caps on `retry.attempts` and `redirects`, and `HttpMethod::is_idempotent` (plan Task 1).
  - [x] Core's attempt loop, `run_step`, with an injected timer (plan Task 2).
  - [x] `tls.ca_file` and `tls.insecure` on the lone executor (plan Task 3).
  - [x] The connector's connect limit (plan Task 4).
  - [x] Sessions that belong to their executor, and `pool: vu` (plan Task 5).
  - [x] `Executors`, with pools shared by profile across a plan (plan Task 6).
  - [x] Retries end to end, and the architecture notes (plan Task 7).
  - [x] Fixes from Codex's review (2026-11-18):
    - A `tls.ca_file` is compared as the text of the path it resolves to. Before, `ca.pem` and `ca.pem/`, which `Path` compares as equal, shared one trust, so the second spelling was never read and the build passed even though `ca.pem/` names no file.
    - Building a plan's executors finds pools and roots by hash instead of scanning the ones already built, so the work grows linearly with the number of scopes, not with its square.
    - `PoolScope`'s docs say what each scope shares, as the schema does.
  - [x] Fixes from Codex's third and fourth reviews (2026-11-19): the crate and executor docs no longer say the session holds cookies or keeps nothing. It holds its executor's ID and, under `pool: vu`, the user's pool, and its cookie jar arrives in P2.4.
  - [x] CI green on all four runners after the user pushes (plan Task 7). Run 44455632651 on `41f03b6`, 2026-11-19. The doc fixes above came after this run.
- [x] P2.4 Guarantee credentials/cookies cannot leak through shared pooled transport (design approved 2026-11-20).
  - Spec: `docs/superpowers/specs/2026-11-20-phase-2-4-cookies-credentials-design.md` · Plan: `docs/superpowers/plans/2026-11-20-phase-2-4-cookies-credentials.md` (local only).
  - Decided 2026-11-20:
    - **The jar lives in the session**, beside its executor's ID and the `pool: vu` pool. A clone copies it. The executor holds only the scope's `cookies` and `max_cookies`.
    - **A request's own `Cookie` header merges with the jar:** one header, with the request's cookies first and then the jar's cookies whose names the request doesn't set. Names are compared exactly. When the jar adds nothing, the request's headers go out as written.
    - **A full jar makes room:** it drops expired cookies first, then the least recently sent or set. `cookies: false` and `max_cookies: 0` mean no jar.
    - **`max_cookies` is at most 3000**, checked by `vush validate`.
    - **The jar is our own**, using only the standard library and following RFC 6265 §5. No new dependency.
    - **The rules:**
      - `Set-Cookie` is stored when the response head arrives, on every status, even if the body then fails.
      - Name plus value is at most 4096 bytes, and `Domain` and `Path` values at most 1024. A larger cookie is ignored.
      - There is no public-suffix list, but a one-label `Domain` is refused unless it is the host. IP hosts get only exact cookies.
      - Cookies don't separate by port.
      - `Secure` cookies are sent only over `https`, and one set over `http` is ignored.
      - `Max-Age` beats `Expires`, and a zero or past expiry deletes the cookie.
      - `HttpOnly`, `SameSite` and the cookie prefixes are ignored.
    - **Deferred:** counting evicted or refused cookies (P6.2), and whether the connector's resolver seam becomes public (P2.6). The name tests use it in-crate.
  - [x] The `max_cookies` cap (plan Task 1).
  - [x] Cookie dates (plan Task 2).
  - [x] Reading `Set-Cookie` (plan Task 3).
  - [x] The jar: storing, sending and eviction (plan Task 4).
  - [x] Sessions with jars, wired into `send` (plan Task 5).
  - [x] The guarantee end to end, and the docs (plan Task 6).
  - [x] Final-review fixes (2026-11-20): the jar ignores a cookie whose stored path or domain is over 1024 bytes, the eviction tests now tell least recently used from oldest, and the schema's cookie rules are corrected.
  - [x] CI green on all four runners after the user pushes (plan Task 6). Run 44788773613 on `b2fd04b`, 2026-11-20.
- [x] P2.5 Implement bounded body capture and safe error diagnostics (design approved 2026-11-21).
  - Spec: `docs/superpowers/specs/2026-11-21-phase-2-5-body-capture-diagnostics-design.md` · Plan: `docs/superpowers/plans/2026-11-21-phase-2-5-body-capture-diagnostics.md` (local only).
  - Decided 2026-11-21:
    - **Read to the end, keep the limit** (answers P2.1's drain-or-close question):
      - A body past `max_response_size` is read to the end. Only its start is kept, and it is marked `truncated`.
      - Its connection is reused.
      - `received` counts every body byte, and a timeout while reading the rest is `timeout` in `body`.
    - **`max_response_size` is at most 64 MiB**, checked by `vush validate`.
    - **`http.decompress` is opt-in** (default `false`):
      - It sends `Accept-Encoding: gzip, br` unless the request sets its own, and decodes a single `gzip`, `x-gzip` or `br`. Anything else is kept raw.
      - The limit counts decoded bytes, and decoding stops there.
      - A gzip body of more than 1024 members is corrupt, because empty members add no bytes toward the limit (final review).
      - A corrupt body is `protocol` in `body`.
      - It adds `flate2` (Rust backend) and `brotli-decompressor`.
    - **Headers:**
      - A request sets at most 256 header names of its own, checked by `vush validate` and by `send`.
      - Headers Vush adds never count. That reverses P2.4's rule for the jar's `Cookie`.
      - Response heads are bounded at 100 headers over HTTP/1.1, where a head of up to 408 KiB always fits hyper's read buffer and a longer one can pass when one read brings it in. Over HTTP/2 they are bounded at 16 KiB. A head over them is `protocol`, with "the response head is too large" where hyper can tell.
    - **Failure texts:**
      - Every failure text is a constant in `vush-http`'s new `text` module.
      - A canary test proves that no URL, header, body or cookie value reaches a failure text or `Debug` output.
  - [x] The response-size and header caps in `vush validate` (plan Task 1).
  - [x] One module for every failure text (plan Task 2).
  - [x] Header limits on requests and responses (plan Task 3).
  - [x] Read to the end, keep the limit (plan Task 4).
  - [x] Opt-in decoding with `http.decompress` (plan Task 5).
  - [x] The canary test, and the docs (plan Task 6).
  - [x] Codex review fixes (decided 2026-11-22):
    - Decode in steps of at most 64 KiB of output that yield to Tokio, so the hop's timeout covers decoding, and a hop past its deadline never ends `Ok`.
    - Correct the HTTP/1.1 head-limit docs: up to 408 KiB always passes, and hyper can accept a longer head that arrives in one read.
    - Say which compression checks stop once the limit cuts a body.
  - [x] Codex review round 2 fixes (decided 2026-11-22):
    - Any hop outcome reached at or after its deadline is `timeout`, including a late failure, as contract point 2 says.
    - Tests that need two sequential HTTP/1.1 hops on one connection run on a current-thread runtime. hyper-util returns the connection to the pool from a spawned task, and on a multi-thread runtime a fresh connect can win (this failed CI on Linux arm64).
  - [x] Codex review round 3 fixes (decided 2026-11-22):
    - `connections_are_reused_without_a_race` runs on a multi-thread runtime again. Its fixture never answers a second TLS handshake, so only the pooled connection can answer, whatever the scheduling.
    - Making the plaintext reuse tests deterministic moves to P2.6.
  - [x] Codex review round 5 fix (2026-11-22): the pool-key test pins that `decompress` doesn't change pool sharing.
  - [x] CI green on all four runners after the user pushes (plan Task 6). Run 45119738867 on `4517307`, 2026-11-22, then run 45130538974 on `1737c04` with the round 5 fix, covering every Codex fix.
- [x] P2.6 Add local test-server integration tests for success, failure, delay, redirect, oversized body, TLS and reuse (design approved 2026-11-23, finished 2026-12-12).
  - Spec: `docs/superpowers/specs/2026-11-23-phase-2-6-executor-contract-suite-design.md` · Plan: `docs/superpowers/plans/2026-11-23-phase-2-6-executor-contract-suite.md` (local only).
  - Decided 2026-11-23:
    - **Keep hyper-util's pool** (answers P2.5's reuse note). Vush doesn't guarantee HTTP/1.1 reuse:
      - a hop takes an idle connection if one is in its pool when it starts;
      - otherwise it opens a new one while it waits, and takes whichever is ready first;
      - Phase 7 measures the connections this opens (P7.2).
    - **Hops waiting on a shared HTTP/2 connect report its real kind** (answers P2.3's note; revised 2026-11-24 after Codex's second review):
      - each pool logs its last 8 connects, in start order, with each one's failure;
      - a waiting hop uses the failure of the connect that held its origin's connecting lock through the hop's first poll, and never another connect's;
      - an abandoned connect, a failure in HTTP/2's own handshake, a connect the log no longer holds, one that started or failed during that poll, and a hop hyper-util sent back to wait again still give `connect` with "the shared connection attempt failed".
    - **The resolver hook stays private** (answers P2.2's note). The `dns` failure through `send`, its timing, and one plaintext reuse test live inside the crate.
    - **Reuse tests are gated, not lucky** (answers Codex round 3's note on P2.5). The ten tests that ran on one thread switch to HTTP/1.1 over TLS, where the server answers only the handshakes the test expects.
    - **One `contract.rs` walks the contract's eight points** (answers P2.1's note), with a failure-kind catalogue that gives every kind except `other` a real cause.
  - [x] Waiting hops report the shared connect's real kind (plan Task 1).
  - [x] Reuse tests that don't depend on scheduling (plan Task 2).
  - [x] The contract suite: one hop per call, finite time, cancel by drop, timing and reuse (plan Task 3).
  - [x] The failure-kind catalogue, the hostile responses, and `dns` through `send` (plan Task 4).
  - [x] Fixes from Codex's first review (2026-11-24):
    - A hop takes its connection's setup times when it gets the connection, so a dropped `http2` hop takes them with it and the next hop on that connection has none.
    - A later failure for the same origin no longer replaces one a waiting hop waited on. The second review found the cases this missed.
  - [x] Fixes from Codex's second review (2026-11-24): a waiting hop is tied to the connect that held its origin's connecting lock through its first poll, so it never reports another connect's failure, even after an abandoned connect or a failure logged just before it asked. The spec and plan were revised first, with the user's approval. Only `http2` pools log connects, so `auto` hops that an ALPN-upgraded connect releases keep `connect`, and so does a hop that got a connection before it was sent back to wait.
  - [x] Fixes from Codex's third review (2026-11-25): a hop that hyper-util moves to a new connection, after a reused one closed before its request went out, takes the new connection's setup times, so a dropped hop never leaves them to the next. The HTTP/2 cancellation test checks the server saw the stream reset, and the stalled-upload test checks the server had part of the 32 MiB body, and had stopped reading, when the hop ended.
  - [x] A stalled HTTP/1.1 write closes its connection (2026-11-25, approved by the user): a write that waits, with nothing written, longer than the pool's longest request timeout fails, so a timed-out or dropped upload no longer leaves hyper flushing its body to a server that never reads. HTTP/2 is left out. A stalled write is reported as `timeout` with "the connection took too long". A hop can fail before its deadline only when its request is stuck behind bytes a server never read.
  - [x] Fixes from Codex's fourth review (2026-11-26): a write whose stall wait has run past the limit fails even when the socket would take bytes again, and a hop that hyper-util moves to a new connection, and that runs out of time while connecting it, reports `timeout` in `connect` with no connection.
  - [x] Fixes from Codex's fifth review (2026-11-26): a hop is in `headers` once hyper gives its request to a connection, not once hyper-util assigns it one, so a hop that a GOAWAY hands back, or that waits for a free HTTP/2 stream, times out in `connect` with no connection. A failure that comes after the deadline becomes a timeout in its own stage.
  - [x] Fix from Codex's sixth review (2026-11-26): a failure whose request never went out is in `connect`, not `headers`. That covers a new connection that closes before taking the request, and a connection that hands it back unsent.
  - [x] Own the HTTP/2 stream limit (Codex's sixth review, 2026-11-26; chosen by the user the same day). Under HTTP/2, h2 holds one request per connection until the server allows another stream, and it sends that request once a stream frees, even after its hop timed out or was dropped. Vush is to hand h2 a request only when a stream is free, so an ended hop's request never goes out. On 2026-11-27 the user picked Vush's own connection pool for this, so the work moved to P2.7. It is done there.
  - [x] CI green on all four runners after the user pushes (plan Task 5). Run 49042405820 on `7419c07`, 2026-12-12, after P2.7. Phase 2 is marked complete there.
- [x] P2.7 Own the connection pool: HTTP/1.1 on hyper's connection API, HTTP/2 on h2 with a stream gate, so a hop that ends while it waits for a stream never sends its request (design approved 2026-11-27, finished 2026-12-12).
  - Spec: `docs/superpowers/specs/2026-11-27-phase-2-7-own-connection-pool-design.md` · Plan: `docs/superpowers/plans/2026-11-27-phase-2-7-own-connection-pool.md` (local only).
  - It changes P2.2's decision "hyper + hyper-util with Vush's own connector". It also makes HTTP/1.1 reuse certain for hops in a row, and gives every hop waiting for an `http2` connect that connect's own failure.
  - Decided 2026-11-27:
    - each HTTP/2 connection takes one stream until the server's first `SETTINGS` arrive; revised by the user on 2026-11-29, after Codex's second P2.7 review, to take no stream until then;
    - no safety net for a server that lowers its limit later: a request handed to h2 just before can go out after its hop ended, and the docs say so;
    - a `GOAWAY` moves the hops whose requests never went out, unless the connection was fresh for the hop and never opened a stream.
  - Follow-ups from the final review, two tests to add later:
    - lib tests that pin a connection given to a since-dropped hop going back to the pool (a waiting hop dropped after an offer, and a hop dropped inside `Held::ready`), and the write-waiting give-back task returning the connection once the server reads (the last added with Codex's eighteenth P2.7 review);
    - a two-hop `GOAWAY(0)` hostile-server test, under `http2` and `auto`, that bounds the connections accepted. Added with Codex's tenth P2.7 review.
  - [x] Pin what a server receives on each version, before the switch (plan Task 1).
  - [x] Vush's own pool serves `http1`, with HTTP/1.1 on hyper's connection API, certain reuse and the idle sweep (plan Task 2).
  - [x] The stream gate serves `http2`. An expired or dropped hop's request never reaches the server, and the connects log goes (plan Task 3).
  - [x] `auto` on the own pool, and hyper-util's client goes, along with "the shared connection attempt failed" (plan Task 4).
  - [x] hyper-util's `client-legacy` feature and `tower-service` removed (plan Task 5).
  - [x] Documents: `ARCHITECTURE_NOTES.md` §4.3 and §7, the implementation plan, and P7.2's note (plan Task 6).
  - [x] Fixes from Codex's first P2.7 review (2026-11-28, on `c45ef22`):
    - A hop whose deadline passes while it waits, and that is granted a stream or a connection before it is polled again, sends nothing. The pool checks the deadline just before it hands the request over, and the hop times out in `connect`.
    - A stream place granted but not yet taken is withdrawn when the server lowers its limit, so Vush never hands h2 a request beyond a limit it already knows.
    - A hop that stops waiting for an `http2` connect leaves no registration behind, so a slow connect holds nothing for hops that left, and its result makes no gate places for them.
    - When the idle sweep's task ends with its runtime, the next connection the pool stores on a runtime starts a new sweep, so a pool that outlives its first runtime doesn't stop sweeping for good.
  - [x] Fixes from Codex's second P2.7 review (2026-11-29, on `c6080a8`):
    - A new HTTP/2 connection takes no stream until the server's first `SETTINGS` arrive, so a server whose first `SETTINGS` advertise 0 streams never receives a request from a hop that already timed out. The user chose this over keeping the one-stream start. The cost, up to about one round trip on each new connection's first request, isn't measured.
    - An HTTP/2 connection whose task ends with its runtime is retired, so later hops to that origin don't wait at its gate.
    - Setup times go to the hop that opens the connection's first stream, even when hops on other threads open streams at the same moment.
  - [x] Fixes from Codex's third P2.7 review (2026-11-29, on `0b25449`):
    - An HTTP/2 connection with hops waiting at its gate isn't idle, so the idle sweep never fails a waiting hop before its deadline.
    - Retiring an HTTP/2 connection drops its origin's entry once nothing is left in it, so short-lived runtimes don't leave empty origins behind.
    - The zero-limit test waits for the client to acknowledge the server's `SETTINGS(0)` before the hop can time out, so it always exercises the zero limit.
    - What stays: a connection whose server never sends `SETTINGS`, or keeps its limit at 0, isn't recycled while hops keep arriving. Each hop times out at its own deadline. 90 s after the last one leaves, the connection can be closed: the next hop to its origin or the pool's sweep, which runs every 90 s, closes it, so it can stay open up to about 180 s, or longer in a pool used on several runtimes once the sweep's runtime ends.
  - [x] Fix from Codex's fourth P2.7 review (2026-11-29, on `246135c`): the docs say when an idle connection closes. Once idle for 90 s, it is closed by the next hop to its origin or by the pool's sweep, which runs every 90 s, so one no hop asks for can stay open up to about 180 s.
  - [x] Fix from Codex's fifth P2.7 review (2026-11-29, on `cf0daa0`): the docs say the 180 s bound holds while the pool's sweep runs. The sweep runs on one runtime and ends with it, and the next connection the pool stores on a runtime starts another. So a library caller that uses one pool on several runtimes can see an untouched connection stay open longer once the sweep's runtime ends, until the next checkout of that origin or the restarted sweep's first pass. Vush's CLI runs one runtime. No code changed.
  - [x] Fix from Codex's sixth P2.7 review (2026-11-29, on `4dafbe6`): the docs say a restarted sweep makes its first pass 90 s after the store that starts it, so it doesn't close an idle connection at that store.
  - [x] Fixes from Codex's seventh P2.7 review (2026-11-30, on `3ad7a65`):
    - CI failed on Linux arm64 in `a_slow_write_that_keeps_moving_doesnt_fail`, a P2.6 connector test that needed a reader 50 ms apart to keep a write within its 200 ms stall limit. The stall limit is now its own type whose checks take the clock they read, and a test drives it through a wait, a write that moves and a second wait, on a clock it moves itself, to show the second wait counts from its own start.
    - The config reference said a request opens a new connection whenever no idle one is free. It now says the requests to a server share its HTTP/2 connection, and that past the server's stream limit the next request waits, and can fail as `timeout` in `connect` with nothing sent.
  - [x] Fixes from Codex's eighth P2.7 review (2026-11-30, on `3df43ec`):
    - The stall limit caps itself at about 30 years before it starts a wait, as tokio's `sleep` caps a delay, so a limit past that ends at 30 years as it did before the stall limit took a clock. Only library callers can set one: a plan's durations stop at 30 days.
    - The config reference says a request past the stream limit waits for a stream to come free, when a request ends or the server raises its limit.
  - [x] Fix from Codex's ninth P2.7 review (2026-11-30, on `b755f1c`): under `http1` and `auto`, a hop keeps one waiter ID for every checkout of its `send`, and each connection names the hop whose connect made it. Before, a hop sent on to another connection waited again under a new ID, so a connect it had started gave it its connection as reused. If that connection also turned the request down, the hop connected again instead of failing as `connection_closed` in `connect`. Now a connection from a connect the hop started is fresh for it however the hop takes it: as the connect ends while the hop waits again, or later from the pool. A hop still waiting when an earlier connect of its own fails reports that failure. Tests take a hop through a reused connection to each case, over HTTP/1.1 and HTTP/2.
  - [x] Fixes from Codex's tenth P2.7 review (2026-11-30, on `bdb3c60`):
    - The ninth review's stable ID also named each wait, so an earlier connect whose task dropped with its runtime let go the hop's later wait, and the hop connected again. Now a hop has an owner ID, its first wait's, which the connections its connects make carry and which decides whether a connection is fresh for it. Each wait has an ID of its own, as before the ninth review, which its connect gives its result to or lets go. So an earlier connect's connection goes to the pool, to the longest-waiting hop or the idle list, or under HTTP/2 to the origin, still fresh for its hop alone, and its failure is dropped. A test drops a first connect's runtime while the hop waits again, and the second wait stays.
    - A test sends two hops at once, over TLS, to a server that refuses every HTTP/2 connection with `GOAWAY` before any stream, and starts no TLS handshake until both hops wait. Each fails once as `connection_closed` in `connect`, and the server accepts one connection under `http2` and three under `auto`. The server holds the moved hop's first connection until that hop connects again, so the test always takes the path the ninth review fixed: it fails every run on `b755f1c`.
  - [x] Fixes from Codex's eleventh P2.7 review (2026-11-30, on `f8b3381`), to tests only:
    - The two-hop `GOAWAY` test opens the server's TLS gate only once the hops' first connections have arrived, two under `auto` and one under `http2`. So a late first connect can't let a hop's replacement take its place, which made the test pass on `b755f1c`.
    - It runs on one thread, so a connect hands its connection to the waiting hops before h2's task for that connection can read the `GOAWAY`.
    - The let-go test's resolver claims a lookup's gate before it counts the lookup, so a lookup the test sees counted has its own gate.
  - [x] Fix from Codex's twelfth P2.7 review (2026-11-30, on `a164393`), to a test only: CI failed on Linux x86-64 in `the_hop_on_the_first_stream_takes_the_setup`, which assumed its twelve hops all stay pending on their first poll. Under `http2` with prior knowledge a connect ends without the server, and the server sent its `SETTINGS` and answered at once, so a later hop could take a stream, and get its answer, in its first poll. The server now starts its handshake, and so sends its `SETTINGS`, only once the test has polled and spawned all twelve. A sweep of every test that asserts a hop is pending after its first poll found five more that need two hops registered before any connect runs, which the multi-thread runtime doesn't promise. One of them failed once in 300 runs. Those five now run on one thread.
  - [x] Fix from Codex's thirteenth P2.7 review (2026-11-30, on `927776e`), to tests only: the two `two_hops_at_once` tests, whose hops must both be polled before any connection exists, could pass with the second hop on the first one's connection, as the sweep missed them. They now run on one thread, and they check the server accepted one connection under `http2` and two under `auto`, one for each hop's connect. A sweep of every test whose premise orders concurrent hops, connects or server events found three more that need their second hop registered before a shared connect can run: one in the contract suite, which fails if the test thread stalls for the length of a TLS handshake, and two executor tests of a timed-out shared connect. Those run on one thread too.
  - [x] Fix from Codex's fourteenth P2.7 review (2026-11-30, on `f6ec5f3`), to tests only: the two `two_hops_at_once` tests awaited the second hop's timeout before checking the first hop's request arrived, so with a slow TLS handshake the second hop could run out of time before either hop reached the stream gate, and the tests still passed. Now the first hop's request must arrive while the second still waits, and the second hop's deadline is 2 s, against 43 to 85 ms measured for the connection and the request under twelve tests at once.
  - [x] Fix from Codex's fifteenth P2.7 review (2026-11-30, on `0fd4c04`): a hop recorded that its connection had opened a stream only after h2's `send_request` returned, but h2 may send the request first. If the server's `GOAWAY` came, and the connection's task retired the connection, in that gap, a hop waiting at the same gate saw no stream opened, and failed as `connection_closed` in `connect` on a connection fresh for it, where it had to move. Now each connection keeps that record under a lock of its own: a hop holds it while it hands h2 its request, and a hop sent on from the gate waits for it. An open h2 turns down still records nothing.
  - [x] Fix from Codex's sixteenth P2.7 review (2026-11-30, on `88495fb`): the fifteenth review's lock made opens on a connection wait for each other, so a hop that checked its deadline and then waited for the lock could hand h2 its request after its deadline. Opens now take no lock and never wait: each counts itself as in progress, and records an open h2 took before it stops counting. A hop sent on from the gate yields until no open is in progress before it asks whether the connection opened a stream, inside the hop, so its deadline bounds that wait.
  - [x] Fix from Codex's seventeenth P2.7 review (2026-12-01, on `5733c29`): every hop sent on from the gate waited for every open in progress, though only one case needs the answer: a hop for which the connection is fresh, after a `GOAWAY`, with no open recorded yet. Now a hop on a reused connection moves at once, a connection retired without `GOAWAY` fails a fresh hop at once, and a recorded open moves a fresh hop at once. Only the one case waits.
  - [x] Fix from Codex's eighteenth P2.7 review (2026-12-01, on `a546250`): an HTTP/1.1 connection whose server answered early, before reading the whole upload, stayed out of the pool after the server read the rest. hyper tells its sender it is ready for the next request only from a later poll of the connection's task, and the flush that ends the write can be the last thing on the connection, with nothing left to wake that task, so the task giving the connection back waited for good. Now a flush that ends a write that waited wakes the connection's task once. A test uploads 32 MiB to a server that answers at once and reads the body later, and the next hop, whose own connect never ends, takes the connection back. A connector test pins one wake for each wait a flush ends, and none for a later flush. Both rest on a request body being one frame, which the code says.
  - [x] Fixes from Codex's nineteenth P2.7 review (2026-12-01, on `8836d66`), to tests only: the 32 MiB early-answer test started the next hop only after the server had read the whole upload, so with the fix the connection was back in the pool first and the hop never waited behind the write. Now the next hop is polled, and its own connect's lookup has started, before the server reads on, so it takes the connection as a waiting hop; without the wake it fails every run. The connector tests' write loops took a failed write for progress, and could spin on a broken socket: a failed or empty write now fails the test.
  - [x] Fixes from Codex's review of Phase 2 (2026-12-01, on `cbe5a13`):
    - `vush validate` passed an empty `url` or `base_url`, because an empty template has no parts and the scheme check read only a template that is one piece of text. An empty one now counts as literal text and fails with "the URL must start with http:// or https://" at its own place. Broken files with an empty `url` and an empty `base_url`, in YAML and JSON, have golden output.
    - `run_step` kept the last attempt's response, body included, through the backoff and the next attempt, so a retrying user could hold two captured bodies at once. The response of an attempt that is retried is now dropped before the backoff. The loop moved into a private helper that takes its attempts through a private trait, so a unit test can give it responses that count themselves, and a fake timer sees none alive as each wait starts.
    - A redirect whose target is too long for `http::Uri` was followed, and the next hop recorded `invalid_request` in `prepare` though the server got one request. `follow` now converts the target with the helper `prepare` uses, and fails it as `invalid_redirect` with "the redirect's Location can't be parsed", so the attempt ends on the hop that redirected.
    - `Set-Cookie` with `Domain=.` stored a host-only cookie, because the leading `.` was dropped before the trailing `.` was checked. The trailing `.` is now checked first, so `Domain=.` and `Domain=..` ignore the cookie, as the config reference says. An empty `Domain=` is still skipped.
    - A library caller could send a JSON body holding NaN or an infinity, written as `NaN` or `inf`. `prepare` now fails it as `invalid_request` with "the JSON body holds a number that isn't finite", and nothing is sent. Config validation already refused such numbers.
  - [x] Fixes from Codex's second review of Phase 2 (2026-12-01, on `d614974`):
    - A redirect chain could outlive its attempt's `timeout` and still succeed, because `run_attempt` charged only each hop's own time, never the time between hops. Core's `Timer` now has a required `now`, `run_attempt` takes the caller's timer, and the attempt takes one deadline from it: each hop gets the time left on that clock, and with none left after a `follow`, the attempt ends with `timeout` in `prepare` and sends nothing more. `run_step` passes its timer on. This replaces P2.2's "core has no clock": core still reads no clock of its own. A core test moves a simulated clock in `follow`, and an executor test has its server move the clock 20 s per request, so a 50 s attempt ends after the third hop with no real waiting.
    - A lone executor (`Executor::new` or `with_roots`) took settings that never went through `WorkloadPlan::new`, so it kept 64 MiB + 1 byte as untruncated and sent 3,001 cookies. The build steps that plans and lone executors share now lower `max_response_size` to 64 MiB, `max_cookies` to 3000, and the `timeout` that bounds background connects to 30 days, the plan's caps. No other setting the executor reads has a cap in the plan. Executor tests keep 64 MiB of a 64 MiB + 1 body, marked `truncated`, and send 3000 of 3001 cookies.
    - A direct caller of `run_attempt` could follow more than 20 redirects, because only `run_step` applied the cap. `run_attempt` now lowers `redirects` to 20 itself, and `run_step` passes its policy's value through. From the review of these fixes: `run_attempt` also lowers a `timeout` over 30 days to 30 days, so every attempt has a deadline, and `run_step` lowers a retry `backoff` the same way.
    - `vush validate` passed a header name of 65,536 bytes or more, which the HTTP library refuses, so the request failed as `invalid_request` when sent. The plan now caps a name at `MAX_HEADER_NAME_BYTES` (65,535), with its own error, "a header name can be at most 65535 bytes", after the character check. A vush-http test pins that the HTTP library takes that many bytes and refuses one more, and CLI tests check both formats.
  - [x] Fixes from Codex's third review of Phase 2 (2026-12-01, on `5453b87`):
    - An attempt's clock started only after `run_step` copied the request, so copying a large body, 13.7 ms for a 160,000-element JSON body in Codex's run, was never charged. `run_attempt` now takes the request by reference and sends the caller's own, and `run_step` hands it each attempt's request uncopied, so the clock starts first. Core tests check that an attempt's first hop, and each attempt of a step, sends the caller's request where it already lives, not a copy.
    - `run_attempt` checked the deadline only when `follow` asked for another hop, so a response that ended the chain after the time ran out was still the attempt's. Now the response that ends an attempt, after its `follow` or with no redirects as it arrives, is checked on the caller's clock too, and one past the deadline ends the attempt with `timeout` in `prepare` and no response. Core tests cover a `follow` that runs past the deadline and a lone response past it, and an executor test has a two-redirect chain's `200` come at 60 s on a 50 s attempt.
    - The schema said a `timeout` before a redirect's request is sent is always `prepare`. It now says a request the time runs out in fails in the stage it reached, such as `connect` or `body`, and `prepare` covers only time that runs out after a response arrived. The docs of `FailureStage::Prepare` and `AttemptRecord::end_with` name the new ending, and a core test pins that a response at exactly the deadline is a timeout.
  - [x] Fixes from Codex's fourth review of Phase 2 (2026-12-02, on `8be5b69`):
    - A hop that failed after the caller's deadline had passed, such as a connection closed mid-body, was the attempt's failure as it was, so the deadline didn't hold on that path. Now such a hop ends the attempt with `timeout` in the stage the hop failed in, and the hop's record keeps its own failure. The request's own errors, `invalid_request`, `invalid_redirect` and `too_many_redirects`, still win over `timeout`, as the P2.2 hop loop decided, so they are never retried. One predicate in `runner::step` names those errors for both rules, so what wins over `timeout` and what is never retried can't drift apart. Core tests cover a hop failing past, at and just inside the deadline, and the errors that win; an executor test has the server move the clock 20 s on a 10 s attempt and then cut the body short.
    - The schema now says which errors win over `timeout`, and a core test pins that a retrying step with a 10 s timeout stops after one attempt when `invalid_redirect` or `too_many_redirects` comes at 11 s.
    - The 65,535-byte header-name bullet had landed under the third review's item. It is back under the second review's.
  - [x] Fix from Codex's fifth review of Phase 2 (2026-12-02, on `a60b570`): the `HttpExecutor` contract and the `Executor` docs said a hop whose preparation ends past the deadline fails as `timeout`, but `vush-http` keeps `invalid_request` when the request fails its checks, however long they took, as the schema says. An executor that followed the trait could have returned `timeout`, and a `retry` block would then have retried an invalid request. Both passages now state the exception. The executor test that charges a slow preparation now adds a JSON body whose NaN is found only after a 4 MiB string, so the request's checks surely run past the 1 µs timeout and still fail as `invalid_request`.
  - [x] Fix from Codex's sixth review of Phase 2 (2026-12-03, on `bdba61e`): the JSON case shared its assertions with the `ftp://` case, so a request refused by an earlier check would have passed too. It now has assertions of its own: its failure names the non-finite JSON number, and the hop's total time reached the 1 µs timeout.
  - [x] Fixes from Codex's seventh review of Phase 2 (2026-12-03, on `0485fc5`):
    - An HTTP/2 body cut short by a `NO_ERROR` reset counted as complete, so a server that sent five bytes and reset the stream gave a `200` that wasn't `truncated`. The body reader no longer treats `NO_ERROR` as an end: such a body fails as `connection_closed` in `body`. A response that ended with `END_STREAM` before the reset is still whole, because h2 keeps the end it received (RFC 9113 §8.1). Raw-frame tests cover both.
    - An HTTP/2 hop checked its deadline before its request head was copied, so a deadline that passed during the copy still sent the request. The head is now built before the hop waits at the stream gate, and only the hand-over to h2 follows the check. A test makes the copy straddle the deadline and checks the server opens no stream for the hop.
    - Under HTTP/2, a `Host` override was sent beside a different `:authority`, which RFC 9113 §8.3.1 forbids. `Host` is now sent as the request's `:authority` and not as a header. The connection, TLS name, pool and cookies still follow the URL. On every version, a `Host` that isn't a host with an optional port, or a second `Host`, fails as `invalid_request` in `prepare`. `vush validate` doesn't check a literal `Host` yet.
    - HTTP/2 sent header values with spaces or tabs at their edges, which RFC 9113 §8.2.1 forbids. `prepare` now drops them from every header value on every version, as HTTP/1.1 recipients already do (RFC 9110 §5.5).
  - [x] Fixes from Codex's eighth review of Phase 2 (2026-12-03, on `e9e7726`):
    - The `Host` check accepted malformed brackets, such as `[]`, `[example.test]` and `a[bc]`. The host part now follows RFC 3986 §3.2.2: an IPv6 address in brackets, or a name or IPv4 address of letters, digits, `-`, `.`, `_`, `~` and the sub-delimiters. `%` is refused, because the HTTP library refuses it in a host. Zone IDs and future IP forms are refused, as the URL parser refuses them. A port may follow.
    - `vush validate` approved a literal `Host` the executor always refuses, and a request setting `Host` twice in different letter cases. One std-only grammar in `vush_core::plan` now serves both `WorkloadPlan::new` and the executor's `prepare`, so validate and the run agree. `vush validate` checks a literal `Host`, trimmed as it is when sent, and refuses a second `Host` in any letter case. A value holding `${...}` is checked when the request is sent. Two broken files have golden `vush validate` output.
  - [x] Fix from Codex's ninth review of Phase 2 (2026-12-03, on `ebc1938`): the repeated-`Host` check ran before each header's own checks, so at the 100-problem limit a later repeat could push out an earlier header's problem, while `vush validate` said it showed the first 100. The check now runs inside the per-header loop, so problems keep plan order. A test sets 100 bad header names before a second `Host`, and all 100 are kept.
  - [x] Fixes from Codex's tenth review of Phase 2 (2026-12-03, on `d5a13e8`):
    - HTTP/2 accepted body bytes on a `204` or `304`, and refused a valid `304` that declared a `content-length` and ended with an empty `DATA` frame. A `204` or `304` that carries content now fails as `protocol` in `body`, and its stream is reset with `PROTOCOL_ERROR` (RFC 9113 §8.1.1). h2 refuses the valid `304` itself, before Vush sees it, so a `PROTOCOL_ERROR` h2 raises on a `204` or `304` that declares a length above 0, before any content, now ends its empty body. The cost is that a `204` or `304` whose stray content h2 refuses for its length reads as a clean empty response.
    - An unsolicited `101 Switching Protocols` was taken as the hop's response. Vush never asks for a switch, so a final `101` now fails as `protocol` in `headers` on every version, stores no cookie, and its connection isn't reused. HTTP/2's h2 already skips a `101` as interim.
    - A redirect that turned a `POST` into a bodyless `GET` kept `Content-Encoding`, `Content-Language` and `Content-Location`. Such a redirect now drops every `Content-*` header and `Digest`, `Repr-Digest` and `Last-Modified` (RFC 9110 §15.4), and `307` and `308` keep them.
    - Under HTTP/2, a `Host` longer than the URL's host could make the URI sent longer than the 65,534-byte limit. The URL is now counted with the `Host` value in place of its host and port, on every version, when a request is prepared and when a same-origin redirect keeps the `Host`.
  - [x] Fixes from Codex's eleventh review of Phase 2 (2026-12-04, on `70e9acf`):
    - The tenth review's rule that took h2's own `PROTOCOL_ERROR` on a `204` or `304` as an empty body also passed a malformed `304`: five bytes in its final `DATA`, on `GET` and `HEAD`. h2 refuses the valid and the malformed shape the same way, before Vush sees either, and sends `RST_STREAM(PROTOCOL_ERROR)` to the server for both. So the rule is withdrawn, and every error h2 raises on a `204` or `304` body fails as `protocol` in `body`. The schema documents the limit: under HTTP/2, a `204` or `304` that declares a `content-length` above 0 must end on its `HEADERS` frame.
    - A redirect that drops the body now drops `Expect` too (RFC 9110 §10.1.1). `307` and `308` keep it.
    - Trailers on an HTTP/2 `204` or `304` now fail as `protocol` in `body` (RFC 9110 §15.3.5, §15.4.5).
    - h2 skipped an HTTP/2 `101` before a `200`, and the `200` was accepted. The exchange now reads interim responses itself, before the final head, so a `101` fails as `protocol` in `headers` and its stream is reset with `PROTOCOL_ERROR` (RFC 9113 §8.6). `100` and `103` still pass.
    - Content refused on a `204` or `304` now counts in `sizes.received`, except content h2 refuses itself before Vush sees it.
    - The schema now states both URL limits: the URL as written, and the URL with `Host` in place of its host and port.
  - [x] Fixes from Codex's twelfth review of Phase 2 (2026-12-04, on `fa14e89`):
    - The limit on a `204` or `304` that declares a length applies only to requests other than `HEAD`, because h2 ignores `content-length` for `HEAD`. The docs and the schema now say so, and the test pins both: such a `GET` fails, and the `HEAD` returns `304`.
    - The HTTP/2 exchange drained every queued interim response in one poll, so a server that queued many `103`s kept the hop's timeout and the thread's other tasks from running. It now looks at most 16 per poll, then wakes itself and yields. Unit tests pin the bound.
    - With `decompress` on, refused content on an HTTP/2 `204` or `304` was decoded before the hop failed, so "the compressed body is corrupt" hid the real cause. The content is now counted in `sizes.received` but never decoded, and the hop fails at once with "the response broke HTTP rules".
  - [x] Fix from Codex's thirteenth review of Phase 2 (2026-12-04, on `b771ece`): h2 queues the interim responses on a stream without a cap, and dropping the stream clears that queue under the connection's lock. So a server that kept sending `1xx` could delay a cancelled hop's return and the connection's other streams. h2 has no way to cap its queue, so under HTTP/2 a hop now takes at most 16 interim responses. A 17th fails it as `protocol` in `headers` ("the server sent too many interim responses") and, while the stream is still open, resets it with `ENHANCE_YOUR_CALM`, which drops what h2 queued. This total cap replaces the twelfth review's per-poll yield. Tests cover a server that never sends a final response, a count kept across polls, and the connection staying usable.
  - [x] Fixes from Codex's fourteenth review of Phase 2 (2026-12-04, on `2c0bc2b`):
    - The cancellation test passed even with no interim responses, so it was rebuilt on HTTP/2's frame order. A second stream is already active, and the server queues 100 `103`s on the first before a `DATA` chunk on the second, which acts as a barrier. Reading the first hop again then fails at the cap, with `ENHANCE_YOUR_CALM`. Dropping it instead sends `CANCEL`, and the second stream finishes its body. The test pins correctness, not how long h2 takes to clear its queue. An honest test of an HTTP/2 hop timing out in `headers`, with its connection reused, replaces the old one.
    - The reset at the cap (and the `PROTOCOL_ERROR` reset on a `101`) goes out only while the stream is open. Once the final response has ended it, nothing is sent and the connection stays usable. The docs say so, and a test pins it.
    - Codex asks for the cap to be enforced where h2 queues interim heads. That needs an h2 change and stays in the deferred item below. h2 0.4.21, the newest release, changes neither deferred limit.
  - [x] Fixes from Codex's fifteenth review of Phase 2 (2026-12-04, on `ff0a51b`), all in tests:
    - Two HTTP/2 tests waited on a request with no time limit: the cancellation test while it set up, and the idle-sweep test for each of its requests. Each wait now gives up after 5 seconds and fails the test, so a request that stalls can't hang CI.
    - The HTTP/2 headers-timeout test started its 300 ms deadline on a cold connection, so a slow connection setup could make it time out in `connect`. An earlier request now sets the connection up, so the deadline covers only the hop's hand-over and its wait for a head, and the server confirms it read the request. A deadline the test controls would need tokio's `test-util` feature, a manifest change that isn't approved.
    - The test that an ended stream gets no reset past the cap stopped watching at the next request. It now watches until the connection closes.
  - [x] Fixes from Codex's sixteenth review of Phase 2 (2026-12-04, on `ddaddbf`), all in tests:
    - The HTTP/2 headers-timeout test passed even when the hop gave up before its deadline. It now checks that the hop took at least its 300 ms.
    - The idle-sweep test measured both connections' idle time from after the second request, so a pause between the two requests could expire the first connection, correctly, and fail the test. The check that keeps them now counts from before the first request, and the check that closes them from after the second.
  - [x] Fixes from Codex's seventeenth review of Phase 2 (2026-12-04, on `e226b17`):
    - A `TRACE` request could carry the session's cookies, explicit credentials and a body, which RFC 9110 §9.3.8 forbids, because a server reflects `TRACE` back. The executor no longer adds the jar's cookies to a `TRACE`, on either version, or on a redirect that keeps `TRACE`. `vush validate` and the executor refuse a `TRACE` that sets `Authorization`, `Proxy-Authorization` or `Cookie`, or has a body.
    - A status from 600 to 999 was taken as a final response and never retried. RFC 9110 §15 says to treat it as a server error, so opt-in retries now retry it like a `5xx`. The response keeps its real status.
    - The HTTP/1.1 idle-sweep test had the same flaw as the HTTP/2 one fixed in the sixteenth review. It now counts the keep check from before the first request, and the close check from after the second.
  - [x] Fixes from Codex's eighteenth review of Phase 2 (2026-12-05, on `52ce8f8`):
    - The jar removed expired cookies only before a hop and when full, so a `Set-Cookie` could replace an expired cookie in place and keep its creation order. After a `TRACE` hop, which skips that step, a cookie set again after it expired was sent before older ones, and a full jar could drop it first on a tie. The jar now removes expired cookies before it stores each `Set-Cookie`, as RFC 6265 §5.3 asks.
    - The schema said a `TRACE` "can't send credentials", though only `Authorization`, `Proxy-Authorization` and `Cookie` are refused. It now names the three, and says to leave out any other header that holds a secret.
    - An HTTP/2 `TRACE` was sent with `content-length: 0`, by hyper's rule, while HTTP/1.1 sends none. RFC 9110 §8.6 says not to send one when there is no content and the method expects none, so a `TRACE` now gets none on either version.
  - [x] Fix from Codex's nineteenth review of Phase 2 (2026-12-05, on `9a34bf1`): the jar removed expired cookies once for each `Set-Cookie` field of a response, scanning a jar of up to 3,000 cookies each time. It now does so once per response, before the first field, which stores the same cookies in the same order: none expires between two fields of one response. A response with no `Set-Cookie` costs no sweep. In a local release build, refreshing four cookies in a full jar took a median 5.0 µs per response before and 1.5 µs after.
  - [x] Fixes from Codex's twentieth review of Phase 2 (2026-12-05, on `c3f494f`):
    - Under `decompress: true`, a `206` byte range of a gzip body was decoded as a whole stream and failed as `protocol`, which also made it eligible for a retry. A byte range is a slice of the encoded bytes (RFC 9110 §14.1.2), so a `206` body is now never decoded and is kept as received.
    - h2 keeps `Authorization` and `Cookie` values out of a connection's HPACK table by name, but not `Proxy-Authorization`, so one user's proxy credential could stay in a shared HTTP/2 connection. All three, the jar's merged `Cookie` included, are now marked sensitive and go as never-indexed literals (RFC 7541 §7.1.3).
    - Handing many waiting hops their places at a new HTTP/2 connection's gate walked every place already granted for each new one, under the pool's lock: quadratic in the number of waiters. The gate now counts its granted places, which are always the front of its queue, and starts after them. In a local release build, 4,000 grants went from 2.2 ms to 60 µs, and 16,000 from 34.2 ms to 0.4 ms.
    - A request with no content could send `Expect: 100-continue`, which RFC 9110 §10.1.1 forbids. `vush validate` refuses a literal one with no body, an empty `body` or an empty `form`, and the executor refuses one whose encoded body is empty, as `invalid_request`, with nothing sent.
    - The hop record and the executor contract said only a hop that failed in `prepare` sends nothing. A hop that fails in `connect` hands nothing over either, and the docs now say so, so later metrics don't count such hops as wire requests.
  - [x] Fixes from Codex's twenty-first review of Phase 2 (2026-12-05, on `c7dd945`):
    - An HTTP/1.1 hop moved to `headers` only once hyper had written the head, but hyper commits to a request earlier, on its connection's own task. A deadline in between reported `timeout` in `connect`, with no connection, for a request hyper then sent, which broke the rule that a hop failing in `connect` sent nothing. The hop now enters `headers` when the pool hands hyper the request, as under HTTP/2, and goes back to `connect` only if hyper hands the request back unsent. So `connect` means nothing was sent, and `headers` means maybe sent: a hop that times out just after the hand-over, before hyper took the request, counts as maybe sent.
    - The `Expect` check split its list on every comma, so `x-note="alpha, 100-continue, beta"` on a request without a body was refused, by `vush validate` and when sent. Commas inside a quoted string no longer split members, and a backslash in one escapes the next character (RFC 9110 §5.6).
  - [x] Fix from Codex's twenty-second review of Phase 2 (2026-12-05, on `32b341b`), which confirmed the twenty-first review's fixes: once the HTTP/1.1 mark was gone, nothing shared a hop's stage marker, but each hop still allocated one behind an `Arc`. The hop now owns its marker and lends the pool a borrow.
  - [x] Fixes from Codex's twenty-third review of Phase 2 (2026-12-06, on `f74ba4a`):
    - An HTTP/2 hop checked its deadline, then copied h2's sender, which takes the connection's lock, so a hop that waited there past its deadline still handed its request over. The copy is now made before the check. h2's own `send_request` takes the same lock and is the one wait left after the check: it is the hand-over itself, which no check can follow.
    - Once the pool let an HTTP/2 connection go, h2's graceful close could wait for ever to flush its `GOAWAY` to a peer that had stopped reading, keeping the socket. A connection the pool has let go now gets 1 s to close once no stream is left on it, and is then dropped, which closes the socket. A dropped HTTP/1.1 connection needs no change: hyper closes it, and its writes are bounded by the write-stall limit.
    - h2 accepts response field values that start or end with a space or tab, and a `TE` field in a response, both of which make a response malformed (RFC 9113 §8.2.1, §8.2.2). Such a response counted as a success and its `Set-Cookie` reached the jar. Vush now checks every interim head, the final head and the trailers: a malformed one fails the hop as `protocol`, in `headers` or `body`, and resets the stream with `PROTOCOL_ERROR`. A malformed head stores no cookie. Trailers come after the head, whose cookies were stored when it arrived, so those stay when the trailers fail.
    - h2 refuses a header list that reaches its setting, so an HTTP/2 head of exactly 16 KiB failed, though the schema says only a larger one does. Vush now advertises one byte more, so up to 16,384 bytes pass, counted as RFC 9113 §6.5.2 does, and the schema says how.
    - A library caller could hand the executor a JSON body nested deep enough to overflow the stack while it was encoded, or copied for a `307` or `308`. The supported depth is now 128 levels (`vush_core::protocol::MAX_JSON_DEPTH`, the same as a file's): `send` refuses a deeper body as `invalid_request` and `follow` won't keep one, each with a fixed text, before walking it. Dropping such a value still recurses, so callers bound what they build.
  - [x] Fixes from Codex's twenty-fourth review of Phase 2 (2026-12-06, on `e2c675b`):
    - h2 cuts an HTTP/2 trailer section over 16 KiB to the fields that fit and drops the rest without a word, so a field past the cut that only Vush's own checks refuse is never seen and fails nothing. Vush can't tell a cut section from a whole one, so closing this needs an h2 change (deferred below). The schema, the architecture notes and the code's docs now say that Vush's own checks see trailers only as far as h2 keeps them, and a test pins the cut, so an h2 that refuses such a section fails it.
    - Two HTTP/2 tests could hang if the gate lost a grant: the sender-deadline test awaited its first and last hops, its checkout and its slot without a bound, and the in-order gate test awaited each arrival without one. Every such wait now fails after the test timeout, as does a wait for a connection or a stream in the shared test servers. The sender-deadline test also set its 200 ms deadline before spawning its hop, so a hop first polled late could pass under the old order; the hop now sets its deadline as it starts.
    - The twenty-third review's entry said a malformed trailer section stores no cookie, but a head's cookies are stored when it arrives and stay when its trailers fail, as the executor's contract says. The entry is corrected, and the trailer test now checks the same session keeps the head's cookie.
  - [x] Fixes from Codex's twenty-fifth review of Phase 2 (2026-12-06, on `2898b1f`):
    - The schema said no trailer field past h2's 16 KiB cut is checked, but h2 still runs some of its own checks on the fields it drops, such as for a `te` value other than `trailers`. The schema and BACKLOG now say Vush's own checks miss those fields.
    - The trailer-cut test relied on h2 sending two trailer fields in the order given, which `HeaderMap` doesn't promise across names. The test now sends one field that is itself the cut: of 16,384 bytes it is kept and fails the hop, and of 16,385 it is dropped and the hop passes.
    - The sender-deadline test could still pass under the old order if its hop stalled for 200 ms before its check. In test builds, a connection now tells a test just before it clones its sender, and the test waits for that before it lets the deadline pass and frees the lock. Under the old order the hop then either sends its request or never clones, and the test fails either way. This replaces the twenty-fourth review's fix, in which the hop set its deadline as it started, since a stall after that could still defeat it. A test that fails before it frees the lock now ends too, instead of hanging while its runtime shuts down.
  - [x] Fixes from Codex's twenty-sixth review of Phase 2 (2026-12-06, on `24083d0`):
    - The schema and the executor's docs said h2's own checks still cover every trailer field past the 16 KiB cut. Only some do: its refusal of a connection-specific field or a `te` other than `trailers` reaches them, but its check for a repeated pseudo-header field compares with a field it kept, so it can miss one past the cut. The docs now say which checks reach those fields.
    - Found while checking this: h2 drops the pseudo-header fields, such as `:status`, that open a trailer section, one of each name, without refusing the response, though RFC 9113 §8.3 makes them malformed, and Vush never sees them. The schema, the architecture notes and the code's docs say so, it joins the deferred h2 list below, and a test pins it, so an h2 that refuses such trailers fails the test.
    - Found in review: h2 refuses a field section for a connection-specific field, a `te` other than `trailers`, or a misplaced or repeated pseudo-header field only if the frame that holds that field ends on a field boundary. When the server splits a head or trailers so that a frame ends inside a later field, h2 forgets the refusal and drops the field, which then fails nothing, and the schema's `te` rule didn't hold. The schema, the architecture notes and the code's docs state the exception, it joins the deferred h2 list, and a test pins it: a head with `te: gzip` fails in one frame and passes when split two bytes into the next field.
  - [x] Fixes from Codex's twenty-seventh review of Phase 2 (2026-12-06, on `f69b470`):
    - h2 builds a response head from `:status` alone and drops any pseudo-header field defined for requests, such as `:path`, though RFC 9113 §8.3 makes such a head malformed. So Vush accepted the head and stored its `Set-Cookie`, while the architecture notes said a malformed head's cookies are never stored. The notes now promise that only for heads Vush refuses, the schema and the code's docs name the drop, the deferred h2 item covers heads too, and a test pins it: a head with `:path` passes, and the same session then sends its cookie.
    - The schema counted every field toward an HTTP/2 head's 16 KiB, but h2 doesn't count a field it would refuse the head for, so a head it passes despite one (split as above) can be larger in full. The schema, the architecture notes and the executor's docs say so.
    - The schema said a response passes when h2 drops a pseudo-header field from its trailers, or a field from a split section. The dropped field alone fails nothing, but a `204` or `304` still fails for having trailers at all. The schema, the executor's docs and the earlier BACKLOG entries say so.
  - [x] Fixes from Codex's twenty-eighth review of Phase 2 (2026-12-07, on `599f334`):
    - h2 counts a field section anew at each frame from the fields it has stored so far, the pseudo-header fields it drops later included, but its count leaves out `:protocol`. So `:protocol` counts toward an HTTP/2 head's 16 KiB only in the frame that holds it, and a head that goes on in a `CONTINUATION` can be larger in full; h2 then drops `:protocol` from the head. The schema, the architecture notes and the executor's docs now state the bound as 16 KiB as h2 counts it and name the gap, it joins the deferred h2 list, and a test pins it: a head with `:status` and a `:protocol` counted as 8 KiB in its `HEADERS` frame, then `x-big` in a `CONTINUATION`, so that `:status` and `x-big` count 16 KiB, passes, and the same head with `:path`, which h2 counts throughout, fails.
  - [x] Fixes from Codex's twenty-ninth review of Phase 2 (2026-12-07, on `f2e61a2`):
    - The test for the `:protocol` gap pinned only half of it: its pass used `:protocol` and its refusal `:path`, so an h2 that never counted `:protocol` would pass it too. It now also sends `:status`, the same `:protocol` and an `x-big` in one `HEADERS` frame, counted as 16,385 with `:protocol` and 8,193 without, and the head fails.
  - [x] Fixes from Codex's thirtieth review of Phase 2 (2026-12-07, on `17f9713`):
    - A response body could hold a hop past its deadline. The reader yielded only after a decoding step, so a body kept raw, or one past its limit where decoding stops, was read in one poll while its frames were already there, and under HTTP/2 the connection's task can keep queueing them. The deadline is checked only when the hop waits. The reader now yields after every 16 frames, empty ones included, and a test reads bodies whose frames are all there, kept, cut, empty and gzip past the limit, 16 frames a poll at most.
    - A `url` or `base_url` from a variable skipped the schema's `http://` or `https://` prefix rule: the URL parser reads `https:host` as `https://host/`. The executor now checks the prefix before parsing, with the same check as the plan, now shared from `vush-core`, and fails as `invalid_request` with the unsupported-scheme text. Tests cover both URL forms, and an unparsable text that isn't `http` now fails for its scheme first, as its literal does.
    - `tls.ca_file` was checked as a path, then opened again, so a path changed between the two to a named pipe could block the run's start before any timeout exists. The file is now opened once, with `O_NONBLOCK`, and the opened file must be a regular file. std doesn't name the flag, so it is a constant for Linux on x86_64 and arm64 and for macOS, Vush's targets; using the `libc` crate's instead is a manifest change left to the user. A test shows a named pipe fails at once.
  - [x] Fixes from Codex's thirty-first review of Phase 2 (2026-12-07, on `fe0e8c4`):
    - On Linux, opening a `tls.ca_file` that names a terminal no session has could make it Vush's controlling terminal when Vush led a session that had none, before the check refused the file. The file now opens with `O_NOCTTY` too, a constant beside `O_NONBLOCK` on the same targets; taking both from the `libc` crate instead is a manifest change left to the user. No test pinned it in this round, only a scratch run under `setsid` on a fresh terminal, which showed the terminal taken without the flag and not with it; the next round adds the test.
    - The named-pipe test also passed with the old loader, which refused the pipe by its path. The loader now takes its open as a parameter, and a test shows the check and the read are on the opened file: an open that returns `/dev/null` while the path names a regular file is refused, and an open that puts another file at the path still reads the file it opened.
  - [x] Fixes from Codex's thirty-second review of Phase 2 (2026-12-07, on `d4d9a69`):
    - Only a manual check showed `O_NOCTTY` at work, so removing it left every test green. A Linux test now runs the loader in a child process that leads a session with no controlling terminal: Python opens a fresh terminal, util-linux `setsid` reruns the test binary as the leader, and the leader loads the terminal as its CA file and checks that `/dev/tty` still doesn't open, then that the same open without `O_NOCTTY` does take the terminal, so a setup in which it can't be taken fails too. The leader writes a file once its checks pass, so a rerun that matched no test fails. The test needs `python3` and `setsid`, which the Ubuntu runners and the `rust` Docker image have.
  - [x] Fixes from Codex's thirty-third review of Phase 2 (2026-12-07, on `8eb1c56`):
    - The README listed only rustup as a prerequisite, but the controlling-terminal test needs `python3` and util-linux's `setsid` on Linux, and fails without either. The README now lists both, and `mkfifo`, which the named-pipe test runs on Linux and macOS.
  - [x] The user's decisions on the open items (2026-12-08, on `3c3ebd1`):
    - The six h2 limits below are accepted as known limits.
    - `tls.ca_file` takes `O_NONBLOCK` and `O_NOCTTY` from the `libc` crate (0.2, already in the lock through tokio) instead of constants for Linux on x86_64 and arm64 and for macOS. Both flags are now set under `cfg(unix)`, so on Linux and macOS whatever the architecture; the named-pipe test runs under the same cfg and the controlling-terminal test on every Linux.
    - A hop that stops waiting for a connection is found by its wait ID: each origin keys its HTTP/1.1 waiters and its `http2` connect's waiters by ID in an ordered map, and IDs grow in the order hops ask, so the longest-waiting still comes first. Taking n waiters out of one origin went from O(n²) to O(n log n). A test shows a waiter that stops waiting is let go and a returned connection goes to the longest-waiting hop left; before, no test failed when it went to the newest.
    - tokio's `test-util` joins vush-http's dev-dependencies, and most timing tests run on a frozen clock: tokio's clock is paused, and a blocking task holds off its auto-advance, which would otherwise jump to the next timer before loopback I/O lands. A test moves time with `tokio::time::advance` only once it has seen its precondition (the server read the request, a connection arrived, a hop waits), so a deadline never races the I/O before it. The blocking task is also a 60 s real-time watchdog: if a test hangs, it names the test on stderr and aborts the test process. vush-http reads a hop's deadline and timings on tokio's clock, which is std's outside a paused test, so they move with the paused clock; a pool's idle times stay on std's clock (see Codex's thirty-fourth review below). 34 tests moved (27 executor tests and 7 unit tests), each passing 20 of 20 runs, and the executor suite went from 8.4 s to 3.5 s. Left on the real clock: tests whose deadline is only an upper bound or a hang guard, two small-body timeouts whose client reads show no precondition to wait for, three deadlines that must pass while the hop's thread is busy or blocked, a retry whose 10 ms backoff no outcome depends on, an HTTP/2 upload test whose 500 ms timeout stands in for the hop's own, and tests that pass or bracket explicit instants.
  - [x] Fixes from Codex's thirty-fourth review of Phase 2 (2026-12-10, on `9f9945f`):
    - A pool shared by runtimes whose clocks differed could drop a fresh idle connection: its idle times were on tokio's clock, which a test can pause on one runtime and move on its own, so a connection returned on one runtime could look older than the idle limit to another whose paused clock was ahead. A pool's idle times, its checkout expiry, its stale HTTP/2 check and its sweep are now on std's clock, which every runtime shares; a hop's deadline and timings stay on tokio's, read on the hop's own runtime. Outside a paused runtime the two clocks agree, so the CLI is unaffected. A test returns a connection on one runtime and takes it from another whose paused clock is twice the idle limit ahead, under HTTP/1.1 and HTTP/2; before, that hop opened a second connection. A second test returns a connection on the runtime that is ahead and sweeps at std's now plus the idle limit, which closes it; before, the sweep kept it.
    - The slow-response test passed with the whole body delay counted as header time: its server signalled once it had sent the head, which the client might not have read, nor the hop taken, before the test moved the clock. It now serves HTTP/2: once it has queued the head, it pings the client twice and starts its body delay only once the second answer comes. h2 may send the first `PING` ahead of the head, but the second follows it, and the client answers a `PING` only after reading the frames before it. The test polls the hop before it takes the server's signal. The test now checks 150 ms to the head and 300 ms in all exactly. With no ping, it fails with 300 ms to the head.
    - The waiter-removal entry above quoted timings from a measurement nothing tracked can repeat. It now states only the complexity change.
  - [x] Fix from Codex's thirty-fifth review of Phase 2 (2026-12-10, on `9ea8f22`):
    - No test ran the pool's timed sweep: the tests above call `sweep` directly, so putting only the sweep task back on tokio's clock left every test green. A test now runs it over HTTP/1.1 on a paused runtime whose clock is twice the idle limit ahead; the sweep task's clock read is the same for HTTP/2. One connection's idle time is set back by the limit, since no test can wait 90 s, and a second is returned just before the clock moves to the sweep's first tick. The tick closes the first and keeps the second. With the sweep task on tokio's clock, the tick closes both; with its tick one limit later, it closes neither, so the test fails either way.
  - [x] Fix from Codex's thirty-sixth review of Phase 2 (2026-12-11, on `392fde4`):
    - A host lookup could outlive its connect's limit. The system's resolver is a blocking call that nothing can cancel, run on tokio's blocking pool, so a connect that ran out of time failed on schedule while its lookup went on, and with a slow resolver each new connect to the host started another. Cancelling a lookup would take an async DNS library, a new dependency, so the lookups are bounded instead, in a new `lookup` module. A pool's lookups are shared by its connects, and, when each user has a pool of its own, by all of those pools. A connect to a host whose lookup still runs waits for that lookup and starts no other, so a host has at most one lookup running there. At most 64 hosts are looked up at once; past that, a connect fails at once as `dns` with its own text, "too many host name lookups were still running". A lookup holds its place until the blocking call returns, not until its connects stop waiting, and one the blocking pool never runs, as when its runtime is shutting down, fails and frees its place. Tests hold the blocking calls: a connect that runs out of time on a frozen clock leaves its lookup to serve the next connect, with one blocking call; past the limit a new host fails at once while a host already being looked up is still waited for, and a new host starts once a lookup ends. Each test fails with its bound removed.
    - What remains, documented in the module: dropping a runtime waits for the lookups still running on its blocking pool, until the slowest returns, which the system's resolver bounds by its own timeouts, not the connect's limit. See P5.6.
  - [x] Fixes from Codex's thirty-seventh review of Phase 2 (2026-12-11, on `36c8962`):
    - A lookup took its host's place when it was queued for tokio's blocking pool, and kept it until its call ran, even when every connect had left first. With the pool's threads busy, 64 such lookups refused every new host, and their calls then ran for no one, even after the runtime began shutting down. A lookup still queued now ends when its last connect leaves: its place frees at once, and its call never runs. A lookup whose call has started keeps its place until the call returns. A connect counts as waiting from the moment it asks, before its first poll, so the last other connect leaving in between can't end the lookup. A test holds the blocking pool's only thread: 64 queued lookups whose connects all left free their places at once, so a new host isn't refused, and none of their calls runs. A host asked for again keeps its new lookup's place when the old lookup's queued task comes up and ends. A test has a connect ask while the only other connect leaves, before its first poll: the lookup keeps going and serves it.
    - A lookup that ends while queued leaves its task in tokio's blocking queue until a thread takes it up and drops it, and while every blocking thread was busy nothing bounded those tasks. A connector and its copies now have at most 256 lookup tasks on the blocking pool at once, running or queued, counting the tasks of lookups that ended while queued; past that, a connect to a new host fails at once as `dns` too. The `dns` text for both refusals is now "too many host name lookups were running or queued". A test queues 256 such tasks behind a call that holds the blocking pool's only thread: a new host is refused until the pool has taken them up, then accepted. Two tests also check that the count returns to 0 when a lookup that a second connect joined ends, and when the pool never runs a lookup's task.
    - Nothing tested that a lookup wakes every connect waiting for it: waking only one left every test green. A test has two tasks of their own wait for one host on two ports, and both get their results.
    - The system resolver's test asked the machine's resolver for `localhost`, which the Phase 2 plan keeps out of tests. Hostname behavior is tested through the injected blocking call. The system adapter's test now gives it numeric loopback addresses, which std reads without asking the resolver, and checks the port it sets.
  - [x] Fix from Codex's thirty-eighth review of Phase 2 (2026-12-12, on `8cf2daa`):
    - A lookup's task left the count of lookup tasks before it woke the connects waiting, so while the blocking thread was still waking them a new task could come in: 257 against the limit of 256. The task now leaves the count last, once every connect waiting is woken. The docs say a task counts from when its lookup is made until that last step, and that what tokio does after it to finish the task isn't counted. A test holds the blocking pool's only thread inside a connect's waker: 255 more tasks are let in, and the next host is refused. Before the fix, 256 were let in. A connect can now see its result just before the count falls, so the test that checks the count returns to 0 after a joined lookup ends now waits for it, with a hang guard.
  - [x] Fix from Codex's thirty-ninth review of Phase 2 (2026-12-12, on `6b586ec`):
    - A lookup's task left the count of lookup tasks only if every waker it called returned. A waker that panicked unwound past that step, so the task kept its place for good. The task now leaves the count through a guard that drops last, whether the wakes return or one panics, and still only once they are done, so the limit of 256 holds. A test polls a connect with a waker that panics: once the lookup ends, the count returns to 0 and the connect, polled again, gets the result. Without the guard the count stays at 1. Connects not yet woken when a waker panics wait until their connect's limit polls them again: each connect runs on a task of its own, which nothing else wakes. Tokio polls the connect before it checks the limit, so the lookup's result still counts: a failed lookup fails the connect as `dns`, and an address found starts the TCP connect, which doesn't finish in that poll, so the connect fails as a timeout, unless every address fails at once, as one with no route does, which fails it as `connect`. Tokio's own wakers don't panic.
  - [x] Fix from Codex's fortieth review of Phase 2 (2026-12-12, on `d6ce416`):
    - The entry above said that connects left unwoken by a panicking waker fail as timeouts at their connect's limit. The limit only polls them again, and tokio polls the connect before it checks the limit, so a lookup that failed fails the connect as `dns`. The entry now says so.
  - [x] Fix for a CI failure on `d77c959` (2026-12-12, run 49039300789, macOS x86_64 only; the same code passed on all four runners at `d6ce416`), to tests only:
    - Both `a_cut_body_keeps_its_connection` tests, HTTP/1.1 and HTTP/2, ran out of the usual 5 s on one hop at about the same time, beside the 64 MiB body test. Each hop reads a 2 MiB body and takes about a tenth of a second locally. Even pinned to one CPU beside four busy processes, the tests finish in about a second, and they share no state, so the runner itself most likely stalled; that couldn't be reproduced on Linux. Every hop of those two tests and of `bodies_over_the_limit_are_cut` in `send.rs`, which read bodies of 1 or 2 MiB, now has a 30 s guard against a hang, which is not a timing. A temporary 6 s stall before one reply fails all three tests under the old guard, with CI's HTTP/1.1 message, and passes them under the new one. So does the 2 MiB redirect hop in `redirects.rs`, the only other hop that reads a body that large.
  - [x] Accepted as known limits of h2 0.4.20 (the user's decision, 2026-12-08); each would need an h2 change or upgrade:
    - Accept an HTTP/2 `204` or `304` to a request other than `HEAD` that declares a `content-length` above 0 and ends with an empty `DATA` frame. h2 0.4.20 refuses it.
    - Cap a stream's queued interim responses as they arrive. What one read queues before Vush sees the 17th is still cleared at once.
    - Refuse an HTTP/2 trailer section over 16 KiB. h2 0.4.20 keeps the fields that fit and drops the rest without a word, though a much larger section can end the connection, so Vush's own checks (outer spaces or tabs, `te: trailers`) never see a field past the cut. h2's own checks still reach those fields, except its check for a repeated pseudo-header field, which can miss one past the cut.
    - Refuse an HTTP/2 response whose head, interim or final, carries a pseudo-header field defined for requests, or whose trailers open with a pseudo-header field (RFC 9113 §8.3). h2 0.4.20 drops those without refusing the response, so Vush never sees them, and a final head that carries one stores its `Set-Cookie`.
    - Refuse an HTTP/2 field section with a connection-specific field, a `te` other than `trailers`, or a misplaced or repeated pseudo-header field when the frame that holds that field ends inside a later field. h2 0.4.20 then drops the field without refusing the response.
    - Count a `:protocol` field toward the 16 KiB in every frame of its field section. h2 0.4.20 counts it only in the frame that holds it, so a head or trailer section that goes on in a later frame can be larger in full.
  - [x] CI green on all four runners after the user pushes, and Phase 2 marked complete (plan Task 7). Run 49042405820 on `7419c07`, 2026-12-12, covering every fix through Codex's fortieth review and the macOS test fix. Phase 2 is marked complete here, in `IMPLEMENTATION_PLAN.md` and in `ARCHITECTURE_NOTES.md`.

## Phase 3 Execution Checklist — Scenario interpreter

- [ ] P3.1 Implement ordered step execution and fail-fast per-iteration policy.
- [ ] P3.2 Add per-VU state, JSON/header extraction, interpolation and cookie/token propagation.
  - From P2.4: cookies already carry over through the session's jar, and the response keeps its `Set-Cookie` headers for `extract`. P3.2 only needs to propagate tokens.
- [ ] P3.3 Add status/content/JSON assertions and distinct failure categories.
  - From P2.5:
    - Decide how `expect` and `extract` treat a `truncated` body.
    - Decide how they treat a body kept raw because its `Content-Encoding` wasn't decoded.
    - Decide whether bodies that no step reads can be counted and dropped instead of kept, like k6's `discardResponseBodies`.
- [ ] P3.4 Add think time, structured `if/else` and bounded loops.
- [ ] P3.5 Implement global/per-scenario declarative setup/teardown and define their failure policies.
- [ ] P3.6 Enforce body, variable, loop and hook bounds; test auth-flow and failing-flow cases.
  - Decide how `max_variables` relates to the names a scenario extracts. P1.3 doesn't compare them.

## Phase 4 Execution Checklist — Stateful VUs and closed scheduling

- [ ] P4.1 Implement VU lifecycle/ownership; one iteration at a time; persistent state by default.
- [ ] P4.2 Implement fixed and ramping VU schedules; avoid one OS thread per VU.
  - Decide a ceiling on VU counts from measurements. P1.3 sets none.
- [ ] P4.3 Add configurable per-iteration state reset and shared/scenario/VU connection scope.
  - From P2.4: `reset_each_iteration` restores a clone of the session taken after `vu_setup`. A clone has its own cookie jar.
  - From P2.7: the pool's sweep task outlives its pool by up to 90 s, because it sleeps first and sees the pool gone only at its next tick. Under `pool: vu`, each session's pool starts its own sweep task, where hyper-util's idle task exited when its pool was dropped. Decide whether the sweep should stop with its pool when per-VU pools arrive.
- [ ] P4.4 Implement per-VU setup/teardown and cleanup on retirement/scale-down.
- [ ] P4.5 Verify isolation under concurrency, memory bounds and closed-loop semantics.

## Phase 5 Execution Checklist — Open/load control and overload

- [ ] P5.1 Approve explicit request-start rate semantics for workflows, global/per-scenario budgets and retry accounting.
- [ ] P5.2 Implement fixed/ramping scenario-iteration arrival, independent of completion.
- [ ] P5.3 Implement request-start pacing; report target vs achieved rate and scheduler lateness.
  - Decide a rate ceiling from measurements. P1.3 sets none, so until then rate arithmetic must not overflow for any `u64` rate. Durations are capped at `720h`.
- [ ] P5.4 Implement bounded queue/active budget, drop-newest overload, configurable expiry and detailed reason counters.
- [ ] P5.5 Implement sampled bounded drop-event sink with separate event-loss counter; **no automatic replay**.
- [ ] P5.6 Stop arrivals on deadline, drain accepted non-expired queue, finish/timeout in-flight work, run teardown.
  - From Phase 2 (Codex's thirty-sixth review): a host lookup on the system's resolver can't be cancelled, and dropping a runtime waits for the lookups still running on its blocking pool, past every connect's limit. Bound that wait when a run shuts its runtime down, for example with `Runtime::shutdown_timeout`, and document that a lookup still running then is left to finish on its own thread.
- [ ] P5.7 Verify queue conservation, fairness, slow-target behavior, deadlines and abnormal shutdown.

## Phase 6 Execution Checklist — Metrics and reporting

- [ ] P6.1 Document metric names/units/windows; bounded histograms and label cardinality.
- [ ] P6.2 Aggregate request/iteration time, scheduler/queue delay, achieved rates, errors, drop reasons and in-flight counts.
  - From P2.2: `setup` goes to the first hop that asks for the connection's setup times. Under a shared pool, that may not be the hop that waited for the connection.
  - From P2.4: decide whether to count the cookies a full jar evicts and the `Set-Cookie` values it ignores. Today nothing counts them.
  - From P2.5: `received` counts body bytes on the wire, past the limit too, and before decoding. Decide whether to report the kept and decoded sizes, and whether a body was decoded or truncated.
  - From P2.7: a hop that failed in `prepare` or `connect` sent nothing, and one past `connect` may have. An HTTP/1.1 hop that times out just after the pool hands hyper its request counts as maybe sent, though hyper may then drop it unsent. Decide how wire counts report hops in `headers` that may not have reached the wire.
- [ ] P6.3 Add optional sampled detailed events with redaction and finite capacity.
- [ ] P6.4 Add assertions, performance thresholds, dropped-work thresholds and pass/fail policy.
- [ ] P6.5 Add human-readable summary, versioned JSON output and deterministic exit-code mapping.
- [ ] P6.6 Verify aggregated conservation, percentiles, secret redaction and active-vs-drain throughput accounting.

## Phase 7 Execution Checklist — Benchmarking and tuning

- [ ] P7.1 Implement reproducible controlled-target benchmark harness and reference workload fixtures.
- [ ] P7.2 Compare to k6 with equivalent request loads, connections, protocol, hardware and warmup.
  - From P2.6: compare connection counts with k6's, per VU in a back-to-back HTTP/1.1 run. HTTP/1.1 reuse is certain since P2.7.
  - Open an extra HTTP/2 connection at the stream limit, as Go's client and k6 do?
- [ ] P7.3 Measure generator throughput, per-VU CPU/RSS, startup, latency accuracy and queue lag under saturation.
- [ ] P7.4 Benchmark sleeping VUs at multiple scales, with 100K as aspirational if hardware allows.
- [ ] P7.5 Profile and optimize measured hotspots with correctness/performance regression checks.
  - From P2.4: the jar's `mark_used` compares every picked ID with every stored cookie (about 9M compares at the 3000 cap when all match). `self.cookies` is sorted by creation number, so sorting the IDs and using `binary_search` would make it near-linear. Measure first.
  - From P2.7:
    - Each HTTP/1.1 attempt hands hyper a shaped copy of the request (a `HeaderMap` clone and a `Bytes` clone), under `http1` too, where a hop can't move to HTTP/2, and `h2_request` copies the head too. Measure before changing either.
- [ ] P7.6 Publish baseline conditions, numerical budgets and known limits, without unsupported superiority claims.

## Phase 8 Execution Checklist — MVP release

- [ ] P8.1 Document config schema, flow and hook semantics, three load models, timeouts, limits and threshold behavior.
- [ ] P8.2 Add Linux/macOS release builds, Linux Docker packaging and CI examples.
- [ ] P8.3 Validate graceful signal behavior, secret redaction, container permissions and errors.
- [ ] P8.4 Run full cross-platform smoke/e2e/benchmark regression and resolve release blockers.
- [ ] P8.5 Publish MVP release notes, supported platform matrix and result JSON compatibility policy.

## Planning / agent handoff checklist (repeat per phase)

- [ ] Confirm exact `plan on phase N` / `plan on step N` trigger before invoking supplied planning skill.
- [ ] Inspect real repo root instructions, source, tests and discovered planning docs.
- [ ] Present 2–3 phase-scoped design approaches with recommendation; obtain approval.
- [ ] Create/update phase-specific spec in repo's spec directory and task plan in plan directory, with exact paths and tests.
- [ ] Update this phase checklist; update architecture/roadmap only for material changes.
- [ ] **Stop before implementation** and request separate execution confirmation.

## Known architectural questions to settle when reached (not blockers to overall roadmap)

- [x] Phase 0: minimal Cargo workspace/crate boundaries and actual repository conventions. Decided 2026-11-01: `crates/vush` (bin), `crates/vush-core`, `crates/vush-http`; toolchain pinned in `rust-toolchain.toml`; CI on Linux x86_64/arm64 and macOS arm64/x86_64.
- [x] Phase 1: exact source-location validation behavior. Schema names and provisional default limits decided 2026-11-02 (P1.1). Decided 2026-11-03 (P1.2): every error carries a key path and a line and column in both formats, and never quotes a value from the file.
- [x] Phase 2: where the protocol-neutral executor trait lives. Decided 2026-11-11 (P2.1): `HttpExecutor` in `vush_core::protocol::http`, implemented by `vush-http`, so crate dependencies stay acyclic and `vush-core` has none. The plan compiler's home is decided: `crates/vush-config` (2026-11-02, P1.1), so `crates/vush` doesn't need a library target for it.
- [x] Phase 2: maintained HTTP/TLS dependencies and retry/pooling implementation. The YAML library is decided: `saphyr-parser` (2026-11-03, P1.2). Retries run in core's attempt loop (decided in P2.1). Decided 2026-11-12 (P2.2 design), revised 2026-11-27 (P2.7): hyper's connection API for HTTP/1.1 and h2 for HTTP/2, with Vush's own pool and connector, rustls with `ring`, and the system's trusted roots. Pooling and retries decided 2026-11-15 (P2.3).
- [ ] Phases 3–4: hook failure/cleanup precedence, state reset semantics, VU worker ownership. Also whether `all` and `any` stop at the first decisive condition (the schema example relies on it), whether `vu.id` and `vu.iteration` start at 0 or 1, what exceeding `max_response_size` or `deadline` does, and how `exists` treats JSON `null`.
- [ ] Whichever phase adds `vush run`: a `--dry-run` that makes every check a run makes before traffic, such as `${env.NAME}` being set and `tls.ca_file` being readable. It never prints the plan's `Debug` output, which holds literal header and body text. Moved from Phase 1 on 2026-11-08.
- [ ] Phase 5: hard cap vs target request-rate, burst/fairness policy, retry attempt rate, scheduling tick precision, emergency signals.
- [ ] Phase 6: percentile algorithm, metrics schema and exit-code precedence, default threshold behavior.
- [ ] Phase 7: realistic measured numerical performance SLOs and benchmark controls.

## Backlog / future TODO — post-MVP

### Input languages and test authoring

- [ ] F1. JavaScript/TypeScript plan-generation adapter (no runtime interpreter on Rust hot path by default).
- [ ] F2. Python plan-generation adapter, with runtime/sandbox/security policy.
- [ ] F3. Explicit opt-in dynamic script hooks, isolated and benchmarked as slower path.
- [ ] F4. Human-readable, natural-language-inspired declarative DSL; define grammar/AST **later**, based on usage research.
- [ ] F5. HAR/Postman collection import and reusable templates.

### Protocols, plugins and distributed scale

- [ ] F6. WebSocket and gRPC adapters.
- [ ] F7. TCP/UDP protocol support.
- [ ] F8. Extensible custom protocol handler/plugin API, including scripting handlers and safety limits.
- [ ] F9. Distributed runner, centralized coordination and merged metrics with clock synchronization strategy.

### Product and operations

- [ ] F10. Windows support and packaging.
- [ ] F11. Prometheus/OpenTelemetry exporters and optional dashboard.
- [ ] F12. Additional CI/CD integrations and result comparison/history tools.
- [ ] F13. Optional bounded persistent rejection-event archives for offline debugging; never automatically replay rejected traffic.
- [ ] F14. Continuous performance regression tracking and reproducibility reports.
- [ ] F15. Advanced scenario composability/data parameterization after validating core semantics.
