# Vush test file reference (schema v1)

> **Status:** this page defines the test file format. The `vush-config` library reads YAML and JSON test files into a plan and checks every rule on this page, and `vush validate` checks a file against every rule on this page without sending any traffic. It accepts every key described here, including keys that take no effect until a later phase. The "Runs" columns show which phase makes each area take effect. Phase numbers refer to the roadmap in [`planning/IMPLEMENTATION_PLAN.md`](planning/IMPLEMENTATION_PLAN.md). Until 1.0 the schema may change without notice (see [Versioning](#versioning)).

A Vush test is declared in a YAML or JSON file. The two formats use the same keys and the same structure, and a given test means the same thing in either. This page shows tables and YAML snippets, and ends with a [complete example](#complete-example) in both formats.

Conventions used throughout:

- All keys are `snake_case`.
- Unknown keys are errors. They are never ignored. Duplicate keys in a map are errors too, in both YAML and JSON.
- Durations, rates, sizes and percentages are strings in both formats (`"5s"` in JSON). Counts such as `vus`, `count` and `max_vus` are plain integers.
- In YAML, put quotation marks around any value that contains `${`.

## Value formats

Units are always required.

| Kind | Form | Accepted | Rejected |
|---|---|---|---|
| Duration | an integer plus `ms`, `s`, `m` or `h`; parts can be combined in descending order | `500ms`, `5m`, `1h30m` | `5`, `1.5s`, `5 m`, `30m1h`, a value too large to represent, longer than `720h` (30 days) |
| Rate | an integer, `/`, then `s`, `m` or `h` | `20/s`, `300/m`, `0/s` | `20`, `0.5/s`, `20/d` |
| Size | an integer plus `B`, `KB`, `MB`, `GB`, `KiB`, `MiB` or `GiB` | `1MiB`, `500KB` | `1024`, `1.5MB`, a value too large to represent |
| Percentage | a number from 0 to 100 with up to 4 decimals, then `%` | `1%`, `0.5%`, `0%` | `0.01`, `101%`, `0.00001%` |

- `KB`, `MB` and `GB` are powers of 1000. `KiB`, `MiB` and `GiB` are powers of 1024.
- Rates are whole numbers. Write `30/m` instead of `0.5/s`.
- No duration can be longer than `720h` (30 days). Each key says whether it can be zero.
- Whether a zero rate is acceptable depends on where it is used. `0/s` is valid as a ramp `start` or a stage target, but a fixed `rate` and `max_request_rate` must be above zero.
- Numbers, booleans and `null` in `json` bodies and in comparisons (`equals`, `gt` and so on) are ordinary JSON values. Integers keep their exact value. An integer too large for a 64-bit unsigned value is an error. `NaN` and infinity are not allowed.

## Variables

A string can contain `${...}` references to variables. Vush splits each string into text and references when it reads the file, so nothing is interpreted while the test runs.

| Reference | Meaning | Value comes from |
|---|---|---|
| `${token}` | this user's variable | `extract` in `vu_setup`, `steps` or `vu_teardown` |
| `${scenario.x}` | read-only, one per scenario | `extract` in the scenario's `setup` or `teardown` |
| `${global.x}` | read-only, shared by the whole run | `extract` in the file-level `setup` or `teardown` |
| `${env.NAME}` | an environment variable, read once when the run starts | the environment |
| `${vu.id}`, `${vu.iteration}` | the user's number, counted from 1, and how many iterations the user started before this one, counted from 0 | Vush |

User numbers: `${vu.id}` numbers a run's users across the whole file, in blocks by scenario order. Each block holds its scenario's peak user count: `vus` for a fixed `closed_vus` and for `request_rate`, the largest of `start` and every stage's `to` for a ramping `closed_vus`, and `max_vus` for `iteration_rate`. A new user takes the lowest free number in its scenario's block, so a number a user left behind is used again, and two users that run at once never share one. The exception is a number whose user was retired by its `vu_setup`, which isn't handed out again in the run. For example, scenarios of 2 users, a ramp peaking at 5, and `max_vus: 3` number their users 1–2, 3–7 and 8–10. `${vu.iteration}` is 0 in `vu_setup`, and in `vu_teardown` it is the number of iterations the user started.

Rules:

- `$${` is a literal `${`. A `$` that is not followed by `{` is a literal `$`.
- `$${` is always the escape, so there is no way to write a literal `$` immediately before a reference. `Total: $${amount}` produces the literal text `Total: ${amount}`, not `Total: $` followed by the value of `amount`.
- Variable names match `[A-Za-z_][A-Za-z0-9_]*`.
- `env`, `global`, `scenario` and `vu` are reserved. They can't be variable names.
- These are errors: an unterminated `${`, an empty `${}`, whitespace inside the braces (`${ token }`), an unknown prefix (`${foo.bar}`) and an unknown built-in (`${vu.foo}`).
- Reading a variable that is missing or unset fails that step when the test runs. It is never replaced with an empty string.
- `extract` writes to the scope of the place it runs. An `extract` in the file-level `setup` or `teardown` writes `global.x`, one in a scenario's `setup` or `teardown` writes `scenario.x`, and one anywhere else writes the user's own variable. In every case the `extract` key is the bare name, for example `x`.
- `${env.NAME}` stores only the name in the test plan. The value is read when the run starts, so secrets from the environment are never part of the plan.

Templates are accepted in these places:

- `base_url`, so `"${env.BASE_URL}"` works
- a request's `path` and `url`
- values in `query`, `headers` and `form` (names are always plain text)
- a request's `body`
- string values inside a `json` body (keys are always plain text)
- string values in `expect` and `when` comparisons: `equals`, `not_equals` and `contains` in both, plus `body_contains` in `expect`

Everywhere else a string is plain text, including `method` and `tls.ca_file`. A request `name` is a fixed metrics label, so `${` in it is an error.

The `var` field in a `when` condition names a variable with the same reference form, without the `${}`: `var: token`, `var: scenario.x`. JSON assertions use `path` instead (see [JSON paths](#json-paths)).

Each reference must be readable where it is used, and the table shows which can be read where. `${env.NAME}` can be read anywhere. In the table, "set in" means some `extract` in that place must set the name.

| Reading place | Own `x` | `${vu.id}`, `${vu.iteration}` | `${scenario.x}` | `${global.x}` |
|---|---|---|---|---|
| `base_url` | no | no | no | no |
| file-level `setup` | no | no | no | set in the file-level `setup` |
| file-level `teardown` | no | no | no | set in the file-level `setup` or `teardown` |
| a scenario's `setup` | no | no | set in its `setup` | set in the file-level `setup` |
| a scenario's `teardown` | no | no | set in its `setup` or `teardown` | set in the file-level `setup` |
| `vu_setup`, `steps`, `vu_teardown` | set in that scenario's `vu_setup`, `steps` or `vu_teardown` | yes | set in its `setup` | set in the file-level `setup` |

`base_url` can only read `${env.…}`, because it's used before any setup runs.

Validation checks every reference against this table, including the `var` field of a `when` condition. A name is also checked by where it is set: some `extract` that the table above makes visible here must set it. Where in a list the `extract` is, and whether its step is optional, are checked when the test runs. How a value is written into a request is in [Values from variables](#values-from-variables).

## JSON paths

A JSON path points at one value in a JSON response body. It is `$` followed by any number of `.name` or `[N]` segments:

- `.name` selects an object field. The name can use `A-Z`, `a-z`, `0-9`, `_` and `-`.
- `[N]` selects an array element. `N` is a non-negative integer.
- `$` alone is the whole document.

| Accepted | Rejected |
|---|---|
| `$`, `$.token`, `$.items[0].id`, `$.data[2][1]`, `$.order-id` | `token`, `$.items[*]`, `$..id`, `$.items[-1]`, `$["id"]`, `$.items[?(@.ok)]` |

There are no wildcards, filters, recursive descent, negative indexes or quoted keys. The subset can grow in later versions.

JSON paths are used in `extract` (`json_path`) and in `expect.json` (`path`).

## Top level

| Key | Type | Required | Default | Runs |
|---|---|---|---|---|
| `schema_version` | integer, must be `1` | yes | | 1 |
| `name` | string | yes | | 6 |
| `base_url` | template. Must start with `http://` or `https://`, and can't hold a user name or password, a query or a fragment | no | none | 2 |
| `http` | [block](#http) | no | the defaults in that table | 2 |
| `limits` | [block](#limits) | no | the defaults in that table | 3–5 |
| `setup`, `teardown` | [step list](#steps) | no | empty | 3 |
| `thresholds` | [list](#thresholds) | no | empty | 6 |
| `scenarios` | non-empty list of [scenarios](#scenarios) | yes | | 3–5 |

File-level `setup` runs once, before any scenario. File-level `teardown` runs once, after every scenario. See [Hooks](#hooks).

## `http`

`http` is allowed at file level and on a scenario. A scenario overrides the file-level settings key by key, including the keys inside `tls`. File-level `http` applies to file-level `setup` and `teardown`. A scenario's merged settings apply to its hooks and its steps.

| Key | Type | Default | Notes |
|---|---|---|---|
| `version` | `auto`, `http1` or `http2` | `auto` | `auto` negotiates the version with the server |
| `pool` | `shared`, `scenario` or `vu` | `shared` | Where connections are kept. A request uses its pool's HTTP/2 connection to its server if there is one, and otherwise an idle HTTP/1.1 connection when one is free, and otherwise opens a new one. An HTTP/2 connection, made under `http2` or negotiated under `auto`, carries as many requests at once as the server allows. Past that, the next request waits for a stream to come free, when a request ends or the server raises its limit, instead of opening another connection: if its `timeout` runs out first, it fails as `timeout` in the `connect` stage, with nothing sent. Under `http2`, a request that finds a connection to its server still being made waits for it too. `shared`: one pool for every part of the file with the same `version` and TLS trust (the system's roots, the same `tls.ca_file`, or `tls.insecure`); parts that differ never share a connection. `scenario`: one pool per scenario, used by its steps and hooks, and one for the file-level hooks. `vu`: one pool per user, used by its `vu_setup`, iterations and `vu_teardown`, and one per file or scenario hook run, each with its own TLS session cache. A user's connections last across its iterations, also under `state: reset_each_iteration`. A connection idle for 90 s is closed by the next request to the same server, or by a sweep that runs every 90 s. Sharing a pool never shares cookies or credentials |
| `timeout` | duration | `30s` | For one physical attempt, including every redirect it follows, the time between its requests and the time spent preparing each request. When it runs out during a request, the attempt fails as `timeout` in the stage that request reached, such as `connect` for a redirect to a server that is slow to accept or to finish the TLS handshake, or `body` for a response still arriving. When it runs out after a response has arrived, while Vush works out whether it redirects or before the next request starts, the attempt fails as `timeout` in the `prepare` stage, and no further request is sent, even when that response would have ended the attempt. A request that fails another way once the time has run out fails the attempt as `timeout` too, in the stage it failed in. The request's own errors win over `timeout`: `invalid_request`, a redirect that can't be followed (`invalid_redirect`) and one past the `redirects` limit (`too_many_redirects`) end the attempt as themselves even after the time ran out, so a `retry` block never retries them. The time a request waits for its turn under `max_request_rate` or a `request_rate` load isn't counted: a request gets its full time once its turn comes, so a redirect that waits for its turn moves the attempt's end later by that wait (see [Pacing](#pacing)). Longer than zero |
| `redirects` | integer, 0 to 20 | `5` | The most redirects one attempt follows. Only `301`, `302`, `303`, `307` and `308` with a `Location` are followed. When a chain needs more, the attempt fails with `too_many_redirects`. `0` means don't follow, and then the `3xx` is the response. A redirect that changes the method to `GET`, and a `303` after `HEAD`, drops the body, its `Content-*`, `Digest`, `Repr-Digest` and `Last-Modified` headers, and `Expect`. `307` and `308` keep the body and those headers. A redirect to another origin drops `Authorization`, `Proxy-Authorization`, `Cookie` and `Host` |
| `cookies` | boolean | `true` | Whether each user keeps cookies. Cookies are always per user, its `vu_setup` and `vu_teardown` included, and per file or scenario hook run. See [Cookies](#cookies) |
| `max_response_size` | size, at most 64MiB | `1MiB` | Upper bound on the response body kept. A longer body is still read to the end, so its connection is reused, but only its first `max_response_size` bytes are kept. The response is marked `truncated` and still counts as a response. If the hop's `timeout` runs out while the rest is read, the hop fails with `timeout` |
| `decompress` | boolean | `false` | Ask for and decode compressed bodies. See [Compression](#compression) |
| `tls.ca_file` | path | none | PEM certificates to trust as well as the system's roots. Relative to the test file's directory. Read once when the run starts. At most 1 MiB, with at least one certificate, and every certificate in it must be usable. Not read when `tls.insecure` is `true` |
| `tls.insecure` | boolean | `false` | Accepts any certificate for any name. The connection is still encrypted. Connections made this way are never shared with settings that verify |

The system's roots are the platform's trust store. When `SSL_CERT_FILE` or `SSL_CERT_DIR` is set, they replace it.

```yaml
http:
  version: http2
  timeout: 10s
  tls:
    ca_file: certs/ca.pem
```

### Cookies

Each user, and each file or scenario hook run, has its own cookie jar. A user's `vu_setup` and `vu_teardown` use the user's jar. A jar is never shared, and a copy of a user's state gets its own copy of the jar. Pools and connections hold no cookies, so two users on one connection never see each other's. `cookies: false`, or `max_cookies: 0`, means no jar: `Set-Cookie` is ignored and nothing is added to requests.

What is stored:

- A `Set-Cookie` header is read when the response head arrives. That includes a `3xx` the attempt follows, and a response whose body then fails. The response keeps its `Set-Cookie` headers.
- A cookie is stored for the host in the request's URL. Without `Domain`, only that host gets it back. With `Domain`, the domain and every host under it do, so `Domain=vush.test` from `a.vush.test` also reaches `vush.test` and `b.vush.test`. `Domain` must match the host, a `Domain` with a trailing `.` (`Domain=.` too) or one that isn't ASCII makes the cookie ignored, an empty `Domain=` counts as no `Domain`, and a one-label domain such as `com` is refused unless it is the host itself. There is no public-suffix list.
- For an IP host, `Domain` must equal the host, and the cookie is for that host only. For an IPv6 host, `Domain` must be written with brackets, as in `Domain=[::1]`. A domain cookie is never sent to an IP host.
- A cookie without `Path` gets the default path: the request path up to its last `/`, without that `/`, and `/` when the request path has only one `/`.
- `Secure` cookies are stored and sent only over `https`. A `Secure` cookie set over `http` is ignored. A cookie without `Secure` set over `http` can replace or delete a `Secure` one with the same name, domain and path.
- A cookie with the same name, domain and path as a stored one replaces it and keeps its age, which orders the cookies sent (see below) and breaks a tie when a full jar drops one. Expired cookies are removed before each `Set-Cookie` is stored, so a cookie set again after the old one expired is new, the youngest in the jar.
- `Max-Age` beats `Expires`. A server deletes a cookie by sending the same name, `Domain` and `Path` with `Max-Age=0`, a negative `Max-Age`, or a past `Expires`.
- A cookie is ignored when its name is empty, its name or value holds a control character, or its name and value together are over 4096 bytes. A `Domain` or `Path` over 1024 bytes ignores the cookie too, and so does a stored path or domain over 1024 bytes, whether it comes from `Path` or `Domain` or from the request.
- Cookies don't separate by port, as in browsers. `HttpOnly`, `SameSite` and `Partitioned`, and the `__Secure-` and `__Host-` prefixes, are ignored.

What is sent:

- Before each hop, except a `TRACE` one (see below), expired cookies are removed. The cookies that match the host, the path and the scheme are sent in one `Cookie` header: longest path first, then oldest first.
- A request's own `Cookie` header names win. A jar cookie with the same name as one the request sets is left out. Names are compared exactly, letter case included. The request's own values stay as written, first, and the jar's follow.
- Cookie values are bytes. A value that isn't UTF-8 is sent back as it came.
- A `TRACE` request gets none of the jar's cookies, and counts as no use of them, so it doesn't change which cookie a full jar drops first. This holds on each hop: a redirect that keeps `TRACE` (`301`, `302`, `307` and `308`) gets none, and a `303`, which turns it into `GET`, gets them as usual. A `Set-Cookie` in a `TRACE`'s response is still stored.

A redirect to another origin drops the request's own `Cookie` and `Authorization` headers. The jar then adds only what it holds for the new host. `Authorization` is never kept in the jar.

### Compression

With `decompress: true`, Vush asks for compressed bodies and decodes them.

- Each request gets `Accept-Encoding: gzip, br`, unless it sets its own `Accept-Encoding`. A request's own value is sent as written, and a `gzip` or `br` body sent back is still decoded.
- A body is decoded only when the response has exactly one `Content-Encoding` header, and its value is `gzip`, `x-gzip` or `br`, in any letter case. Anything else is kept raw, and isn't a failure: no header, `identity`, `deflate`, `zstd`, a list such as `gzip, br`, or several headers.
- The response's headers are left as received, `Content-Encoding` and `Content-Length` included.
- `max_response_size` counts decoded bytes. Decoding stops at the limit, and the rest of the body is read to the end but not decoded. The response is marked `truncated`. Vush keeps at most `max_response_size`, but the decoder can run past the limit before it stops: by up to about 64 KiB for `gzip`, and by up to the stream's window for `br`, which is at most 16 MiB because large-window brotli is refused. A `br` hop can also hold up to that window in decoder memory.
- Decoding runs in steps, and Vush's other work runs between them. So the hop's `timeout` covers decoding too: a hop whose time runs out while its body decodes fails as `timeout`. A step hands back at most 64 KiB of decoded output. A `br` step can decode up to the stream's window, at most 16 MiB, before it hands any back, because brotli hands out decoded output only when its window buffer fills.
- A decoded body exactly at the limit isn't `truncated`, and its gzip checksum or brotli end marker is still checked.
- A corrupt compressed body fails as `protocol`, and so does one that ends too early. A `br` body that uses brotli's large-window extension counts as corrupt. So do bytes after the end of the compressed stream.
- A gzip body of up to 1024 members decodes as one body. A body with more members is corrupt.
- These checks apply to what is decoded before the limit: the gzip checksum and length, the brotli end marker, a corrupt stream, bytes after the end and the member cap. Once the limit cuts a body, the rest is read to the end but neither decoded nor checked, so nothing after the cut can make the hop fail as corrupt.
- A response with no body, such as the answer to a `HEAD`, has nothing to decode.
- A `206 Partial Content` body is never decoded, whatever its `Content-Encoding`, `multipart/byteranges` included. A range is a slice of the encoded bytes, not a stream that decodes on its own (RFC 9110 §14.1.2), so it is kept as received.

With `decompress: false`, nothing is asked for and nothing is decoded. A request's own `Accept-Encoding` is still sent, and its body comes back as received.

A body Vush doesn't decode, for any of these reasons, is still in the coding its `Content-Encoding` names. When that names a coding other than `identity`, a JSON [`extract`](#extract) from the body fails as `extract`, `body_contains` fails as `body_contains`, and a `json` check fails as `json`, or each fails as `truncated` if the body was also cut at `max_response_size` (see [`expect`](#expect)).

## `limits`

`limits` is allowed at file level and on a scenario.

| Key | Type | Default | Notes | Runs |
|---|---|---|---|---|
| `max_request_rate` | rate | none | At file level, a budget across all scenarios. On a scenario, that scenario's own budget. Both can apply at once. A scenario does not inherit the file-level value as its own. A ceiling on request starts, retries, redirects and hook requests included. See [Pacing](#pacing). Above zero | 5 |
| `max_variables` | integer | `256` | Per user. `vush validate` counts the distinct names a scenario's `vu_setup`, `steps` and `vu_teardown` extract, and refuses more. A scenario's value overrides the file's | 3 |
| `max_variable_size` | size | `64KiB` | Per variable value, counted as its bytes in the response, without a string's quotes. A larger value fails the step. A list or object is kept as its text, so it also takes about that much memory. It also bounds the copy of a list or object compared in full with a variable in `equals` or `not_equals` (see [Comparisons](#comparisons)). A scenario's value overrides the file's | 3 |
| `max_cookies` | integer, 0 to 3000 | `64` | Per user and per file or scenario hook run. A scenario's value overrides the file's. `0` keeps none. A full jar drops expired cookies first, then the one least recently sent or set | 2 |
| `hook_timeout` | duration | `60s` | For one whole hook run. A hard limit, as a `repeat`'s `deadline` is on a loop: a run that hits it ends as `deadline`, naming the outermost `repeat` whose deadline has passed, else the hook's running step. See [Hooks](#hooks). Longer than zero. A scenario's value overrides the file's | 3 |

These defaults are provisional. They can change as measurements come in.

`max_request_rate` is a ceiling: no request under it starts before its turn, and a run that falls behind never makes up for it. [Pacing](#pacing) gives the rules.

```yaml
limits:
  max_request_rate: 500/s
  max_variables: 128
```

## `scenarios`

Each scenario has its own load and its own steps. Scenarios run side by side.

| Key | Type | Required | Default | Runs |
|---|---|---|---|---|
| `name` | string, unique in the file | yes | | 3 |
| `load` | [block](#load) | yes | | 4–5 |
| `http` | overrides, see [`http`](#http) | no | inherits the file-level settings | 2 |
| `limits` | overrides, see [`limits`](#limits) | no | inherits the file-level limits | 3–5 |
| `state` | `persist` or `reset_each_iteration` | no | `persist` | 4 |
| `setup`, `teardown` | [step list](#steps); once per scenario per run | no | empty | 3 |
| `vu_setup`, `vu_teardown` | [step list](#steps); once per user | no | empty | 4 |
| `steps` | non-empty [step list](#steps) | yes | | 3 |

`state` decides what a user keeps between iterations. `persist` keeps its variables and cookies. `reset_each_iteration` returns them to how they were right after `vu_setup`.

Under `reset_each_iteration`:

- Variables and cookies reset.
- Connections and the TLS session cache under `pool: vu` don't, and neither does `vu.iteration`, which keeps counting. The `env.`, `global.` and `scenario.` values are read-only to users, so there is nothing to reset.
- The reset comes as each iteration from the second on starts, whatever the iteration before did, a cancelled one included.
- The copy it returns to is the user's state as its first iteration starts, so right after `vu_setup`. `vu_teardown` sees what the last iteration left.

Hooks are step lists that use the same step kinds as `steps`. See [Hooks](#hooks).

## Hooks

A hook is a step list that runs beside the iterations: `setup` or `teardown`, at file level or on a scenario, which runs once, and a scenario's `vu_setup` or `vu_teardown`, which runs once per user. All have the same step kinds and rules as `steps`: `required`, retries, checks, `extract`, `wait`, `repeat` and `if`. Where the two differ, [Per-user hooks](#per-user-hooks) says how.

### When hooks run

1. The file-level `setup` runs first.
2. Each scenario then runs its `setup`, its users, and, after its last user ends, its `teardown`. Scenarios run side by side, and so may their hooks.
3. The file-level `teardown` runs after every scenario's `teardown`.

A scenario's hooks read `global.` values but never write them, and write only their own scenario's `scenario.` values.

### How long a run lasts

Each hook run ends within its `hook_timeout`: the file's for the file `setup` and `teardown`, and the scenario's for its `setup`, `teardown`, `vu_setup` and `vu_teardown`, where a scenario's value overrides the file's. With the clock waking on time:

- **A scenario** lasts at most its `setup`, then its load, then its `teardown`. Its load starts once its `setup` completes, and ends once its users have. Under a `closed_vus` load with `duration` or `stages`, with iterations shorter than the scenario's `hook_timeout`, the users end at most two of them after `duration` or the last stage (see [Stopping](#closed_vus)). So such a scenario lasts at most its `duration`, or its stages' total, plus four of its `hook_timeout`s. An `iteration_rate` load's users end after its queue has drained (see [`iteration_rate`](#iteration_rate)). With iterations shorter than the scenario's `hook_timeout`, such a scenario lasts at most its `duration`, or its stages' total, plus its `max_wait`, plus four of its `hook_timeout`s. A scenario whose `setup` fails runs no load and lasts at most two. An iteration's time includes its requests' waits for their turns (see [Pacing](#pacing)). A load with `iterations` ends once its users have run them, which only each step's own limits, and its requests' waits for their turns, bound.
- **The run** lasts at most the file `setup`, then the longest scenario, then the file `teardown`: the longest scenario plus two of the file's `hook_timeout`s. So the run lasts at least as long as its slowest scenario: one still in its `setup` keeps it going after every other scenario's users have ended.

These bounds also take every scenario as starting the moment the file `setup` ends. The run gives its scenarios a go each, in file order, and a go ends early once the run has counted 1,024, each user started, each `iteration_rate` arrival queued and each one handed to a user counting one (so an arrival that waits in the queue counts twice), or once a hook that has started 16 steps, or a multiple of 16, comes to start another. So a scenario starts only once each scenario before it in the file has had a go. That takes as long as the users and iterations started before it take to begin, longer on a busy machine, and, as with a late wake, that time adds to the bounds.

### Failures

- **File `setup` fails:** no scenario starts, so no scenario `setup` or `teardown` runs. The file `teardown` runs, and the run fails.
- **A scenario's `setup` fails:** its users never start. Its `teardown` runs, the other scenarios go on, and the run fails.
- **When a teardown runs:** once its setup has started, whatever else failed. An empty `setup` counts as started once the file, or the scenario, is reached. The teardown sees what its setup wrote before the setup ended. If the setup failed partway, a teardown step that reads a value the setup never wrote fails as `unset_variable`. When that step is required, the teardown ends there and its later steps don't run. So guard such a step with an `if` on `{ var: global.token, exists: true }`, put independent cleanup first, or make the steps `required: false`.
- **A teardown fails:** the run fails. No request metric changes, and every other teardown still runs.
- **An optional step** that fails doesn't fail its hook, as in an iteration.
- **A stop signal:** how one cuts a hook short is decided in Phase 5/8. A run that is cancelled keeps what it already wrote.
- **Per-user hooks** (`vu_setup`, `vu_teardown`) fail one user at a time. See [Per-user hooks](#per-user-hooks).

### A hook run

Each file or scenario hook run has its own session, so its own cookie jar. Such a hook never sees a user's cookies, a user never sees its cookies, and a teardown never sees its setup's. Under `pool: vu`, each such run also has its own connection pool. A per-user hook uses its user's session instead.

`hook_timeout` is a hard limit on the whole run, counted from the run's start. It follows the rules under [`repeat`](#repeat) for a `deadline`:

- A step due with no time left doesn't start.
- A request step the limit cuts short that would fail fails as `deadline`, required or not. One that passed stays passed.
- A `wait` is cut short at the limit.
- A request whose turn falls past the limit fails as `deadline` at once and sends nothing (see [Pacing](#pacing)).
- A step that ends after the limit ends the run as `deadline`, unless it is a required step that failed on its own, which ends the run with its own failure. One that ends exactly at the limit doesn't end the run.

A run that hits the limit ends as `deadline`. It names the outermost `repeat` whose own `deadline` has passed. If none has, it names the step of the hook's own list that was running or due, which may be a request, a `wait`, a `repeat` or an `if`.

An empty hook does nothing: it makes no session, sends nothing and leaves its values as they are.

### Values in a hook

| The hook | `${global.x}` reads | `${scenario.x}` reads | `extract` writes | `${env.X}` reads |
|---|---|---|---|---|
| File `setup`, `teardown` | the `global.` values | no value | the `global.` values | the environment |
| A scenario's `setup`, `teardown` | the `global.` values, read only | the `scenario.` values | the `scenario.` values | the environment |

- A step reads the values as they are when it starts, so it sees what earlier steps of the same run wrote or cleared.
- A step that passes writes every name it `extract`s. A step that fails, for any reason, clears every name it `extract`s. A value larger than `max_variable_size` fails its step as `extract`.
- A teardown sees what its setup wrote, even when the setup failed or stopped partway. The values of a step that finished stay.
- A user's own `${x}`, `${vu.id}`, `${vu.iteration}` and, in a file hook, `${scenario.x}` have no value in a file or scenario hook. Validation refuses such references.
- Users read `global.` values as they were when the file `setup` ended, and `scenario.` values as they were when their scenario's `setup` ended.

### How a hook run ends

A run is completed when its list ran to the end, even if optional steps failed. It fails at the first required step that fails, at an `if` whose `when` can't be judged (`unset_variable`, naming the `if`), and at the limit (`deadline`).

The request steps of a hook are reported like any step, as they end. `wait`, `repeat` and `if` aren't reported.

### Per-user hooks

Each user runs its scenario's `vu_setup` once, before its first iteration, for example to log in, and `vu_teardown` once, after its last, for example to log out.

- **When they run:** a user that is stopped before its `vu_setup` starts, as one started just before the end can be, runs neither hook and no iteration. `vu_teardown` runs once `vu_setup` started, whatever happened after; an empty `vu_setup` counts as started. A user that a ramp stops runs `vu_teardown` before its place is free. Under `iteration_rate`, the end stops no user before its `vu_setup`: a user started before the end runs it, also after the end (see [`iteration_rate`](#iteration_rate)). Only a cancelled run stops one before it.
- **Session and variables:** both use the user's own session and variables. So the cookies and values a `vu_setup` gets carry into the iterations, and `vu_teardown` sees what the last iteration left, also under `state: reset_each_iteration`. They read `${vu.id}`, `${env.X}`, `global.` and `scenario.` values, the last two read only. A step that passes writes what it extracts into the user's variables, and one that fails clears them there.
- **`vu.iteration`:** the number of iterations the user has started: 0 in `vu_setup`, and in `vu_teardown` the count after the last one. Neither hook counts as an iteration.
- **Limit:** each `vu_setup` and each `vu_teardown` run has `hook_timeout` as a hard limit, counted from its own start, as under [A hook run](#a-hook-run).
- **A `vu_setup` that fails** (it ends as failed, as under [How a hook run ends](#how-a-hook-run-ends)): the user runs no iteration, still runs `vu_teardown`, and is retired for the rest of the run. No new user takes its number, also when a ramp falls and rises again, so its place stays empty and the level runs fewer users. A required step of `vu_teardown` that reads a value `vu_setup` never wrote fails as `unset_variable`, so guard it with an `if` on `{ var: token, exists: true }`.
- **A `vu_teardown` that fails:** the user's number is free as usual, unless its `vu_setup` failed.
- **The run:** any failed hook fails the run. An optional step that fails doesn't fail its hook.
- **Stopping:** a stop doesn't cut a hook short. A user told to stop during `vu_setup` finishes it, runs no iteration, then runs `vu_teardown`. One told to stop during an iteration finishes it, then runs `vu_teardown`. Under a `request_rate` load, the iteration instead stops at the load's end (see [`request_rate`](#request_rate)). Under `iteration_rate`, the end stops no user during its `vu_setup` or an iteration: queued arrivals still start after it, and an idle user stopped once the queue is empty runs `vu_teardown`. Its place stays taken until `vu_teardown` ends.

## `load`

`model` is required. It is one of three models, and they are not interchangeable:

| Model | What it controls | Runs |
|---|---|---|
| `closed_vus` | a number of users, each starting its next iteration when its last one ends | 4 |
| `iteration_rate` | new iterations start at a rate, whatever the users are doing | 5 |
| `request_rate` | physical HTTP request starts are paced at a rate | 5 |

An iteration is one pass through a scenario's `steps`. One iteration can make many requests, so an iteration rate is not a request rate.

Each model is either fixed or ramping. A fixed load uses the fixed keys below. A ramping load uses `stages`, and can't be combined with the fixed keys. A stage moves from where the previous stage ended (or from `start`, for the first stage) to `to` over the time `over`. Two stages with the same `to` hold a level. A ramp must be above zero at `start` or at some stage, and its stages must last longer than zero in total. A single stage's `over` can be `0s`.

### `closed_vus`

- Fixed: `vus` (1 or more) and exactly one of `duration` (longer than zero) or `iterations` (1 or more, counted per user). `iterations` counts every iteration a user starts, failed ones included.
- Ramping: `stages` (a non-empty list of `{ to: <integer, 0 or more>, over: <duration> }`) and an optional `start` (an integer, default `0`). It can't be combined with `vus`, `duration` or `iterations`.

```yaml
# 20 users for 5 minutes
load: { model: closed_vus, vus: 20, duration: 5m }
```

```yaml
# 5 users, each running 10 iterations and then stopping
load: { model: closed_vus, vus: 5, iterations: 10 }
```

```yaml
# ramping: up to 100 users, hold, then down
load:
  model: closed_vus
  start: 0
  stages:
    - { to: 100, over: 2m }
    - { to: 100, over: 10m }
    - { to: 0, over: 1m }
```

**Users and numbers.** The scenario's users run at once. A level of `k` users means the scenario's first `k` user numbers (`vu.id`). A user that starts on a number an earlier user has left is a new user: it keeps none of that user's cookies or variables, and its `vu.iteration` starts at 0 again. A number whose user was retired by its `vu_setup` isn't used again, so that place stays empty (see [Per-user hooks](#per-user-hooks)).

**A fixed load** starts all `vus` users at time zero, in number order, and starts no user after that. With `iterations`, each user runs that many and ends, and is never replaced; one whose `vu_setup` fails runs none. With `duration`, every user is stopped once that time is reached.

**A ramp** has `start` users at time zero, unless its first stages are over `0s`, which apply at once. Each stage moves the level along a straight line, and one user starts, or is told to stop, each time the line reaches a whole number: a first stage of `{ to: 10, over: 10s }` from `0`, with another stage after it, starts one user at 1s, 2s and so on up to 10s. A stage with `over: 0s` jumps to its `to` at once. A level held for no time starts no user. Every user is stopped at the end of the last stage, even if its `to` is above zero. A level first reached exactly at that end starts no user, so add a stage that holds it.

**Stopping.** A user that is stopped starts no new iteration, finishes the one it is running, then runs its `vu_teardown`. One stopped before its `vu_setup` starts runs neither hook. One stopped during its `vu_setup` finishes that, runs no iteration, then runs `vu_teardown`. No user and no iteration starts at or after `duration` or the last stage's end, counted from when the scenario's `setup` completed. So a scenario's users can end up to the longer of one iteration and one `vu_setup`, plus one `vu_teardown`, after it: with iterations shorter than the scenario's `hook_timeout`, up to two of them. These bounds count the clock as waking on time: a hook or iteration ends at its limit only once it is woken, so each wake a busy machine makes late adds its lateness. The scenario's `teardown` and the file `teardown` come after; [How long a run lasts](#how-long-a-run-lasts) gives the whole run's bound. A scenario whose users have all ended, and that can start no more, ends then, before its `duration` or last stage: a fixed load once every user it started has ended, and a ramp once every place's user has failed its `vu_setup`. Its `teardown` then runs.

When the level falls to `k`, the users numbered past the first `k` stop, the highest first. A number held by a stopping user starts a new user only once that user has ended, its `vu_teardown` included, and only if the level still covers it. So a ramp that rises while users are stopping does not add a user beside a stopping one on the same number: the new user starts when that one ends. The same file numbers its users the same way on every run.

### `iteration_rate`

- `max_vus` (1 or more) is required. It is the most users that can run iterations at once.
- `queue` is optional, with `capacity` (1 or more, default `1000`) and `max_wait` (a duration, default `1s`, can be `0s`). An iteration that finds no user free waits in this queue, as **The queue** below says.
- Fixed: `rate` (above zero) and `duration` (longer than zero).
- Ramping: `stages` (a non-empty list of `{ to: <rate>, over: <duration> }`) and an optional `start` (a rate, default `0/s`).

```yaml
# 20 iterations per second for 10 minutes
load: { model: iteration_rate, rate: 20/s, duration: 10m, max_vus: 200 }
```

```yaml
# ramping: up to 50 iterations per second, hold, then down
load:
  model: iteration_rate
  max_vus: 300
  start: 0/s
  stages:
    - { to: 50/s, over: 2m }
    - { to: 50/s, over: 10m }
    - { to: 0/s, over: 1m }
```

**Arrivals.** Each arrival is one iteration due to start. Arrivals follow the schedule, whatever the users are doing: they never wait for iterations to end. Time zero is when the scenario's `setup` completed. The load keeps a running count, the area under its rate from time zero, and the k-th arrival is scheduled at the moment that count moves past k − 1, rounded up to a whole nanosecond, so none comes early. No arrival is scheduled at or after `duration` or the last stage's end.

- A fixed `10/s` for `1s` makes ten arrivals, at 0, 100ms, …, 900ms.
- A ramp from `0/s` to `10/s` over `1s` makes five, at 0, 447,213,596ns, 632,455,533ns, 774,596,670ns and 894,427,191ns.
- A stretch at `0/s` makes none. The next one comes only once the rate rises above zero.
- A stage over `0s` moves the rate at once and adds nothing to the count.

Vush *makes* an arrival when it wakes at or after its scheduled time. A busy machine can make it late, and that lateness is kept apart from the wait in the queue.

**Users.** An arrival starts on the idle user with the lowest number. With none idle, it waits in the queue. Users are created on demand: a new one starts while fewer users are in `vu_setup` than arrivals are queued, up to `max_vus`, and never at or after the end. So a wait for a new user's `vu_setup` is part of the arrival's wait in the queue. A user is kept and reused, and runs one iteration at a time. Between iterations it keeps its session, its connections and, under `state: persist`, its variables. `state: reset_each_iteration`, `vu.iteration` and the [per-user hooks](#per-user-hooks) work as for `closed_vus` users. Users take their [numbers](#variables) as closed users do, the lowest free number in the scenario's block, and a retired place's number is never used again. A user started before the end runs its `vu_setup`, also when that begins after the end.

**The queue.** It holds at most `capacity` arrivals, oldest first. When it is full, the newest arrival is dropped. A user that becomes free takes the oldest queued arrival before any new arrival is made, so a new arrival never overtakes a queued one. `max_wait` counts from when an arrival is made. It covers only the wait for a user, never the lateness in making the arrival and never a wait inside the iteration, such as a wait for a request's turn (see [Pacing](#pacing)). An arrival can start exactly `max_wait` after it is made. Past that it expires, and it never runs late. With `max_wait: 0s`, an arrival starts only on a user free the moment it is made. When none is free, a user may be started for it, but that user is free only once its `vu_setup` has run, so the arrival usually expires and the new user serves later arrivals.

**The end.** At `duration` or the last stage's end, arrivals stop and the queue drains: users that become free still take queued arrivals until each has started or expired. An arrival scheduled before the end but made after it, because Vush woke late, goes to an idle user or into the queue like any other. No user is started for it, so it expires if no existing user takes it within `max_wait`. Once every arrival is made and the queue is empty, each idle user stops and runs its `vu_teardown`. A busy user finishes its iteration first. A user still in its `vu_setup` finishes it, takes a queued arrival if one is left, and then stops the same way. No hook or iteration is cut short. So a scenario's users can end up to the longer of one `vu_setup`, or `max_wait` plus one iteration, plus one `vu_teardown`, after the end. As under `closed_vus`, each late wake adds its lateness. Unless every place is retired (see below), the scenario ends once the end has passed and every user has ended.

**Every place retired.** A user whose `vu_setup` fails, or that ends uncleanly, which only a bug can cause, is retired, and its place stays empty for the rest of the run. Its arrival isn't bound to it: it stays queued for another user, or expires. So a login that always fails is tried at most `max_vus` times. Once all `max_vus` places are retired, the load ends at once, without waiting for the end. Queued arrivals already past `max_wait` count as `expired_before_start`. The other queued arrivals, and every arrival not yet made, count as `no_users`. The same applies if no user is live after the end, as when the last user's `vu_setup` fails then: whatever remains counts as `no_users`.

**Counts.** Every arrival the schedule makes is counted exactly once, as one of:

- `started`: handed to a user.
- `queue_full`: dropped because the queue was full.
- `expired_before_start`: waited longer than `max_wait`.
- `no_users`: no user was left to take it.

Together they add up to the schedule's arrivals before its end. Dropped and expired arrivals aren't replayed, and they don't fail the run.

### `request_rate`

- `vus` (1 or more) is required. These are the users that generate the requests.
- `rate` counts request starts as under [Pacing](#pacing), so each retry and each redirect counts. It paces only the users' iteration steps. Their `vu_setup` and `vu_teardown`, and the scenario's `setup` and `teardown`, are paced only by `max_request_rate`. It is a target, and the run reports it against what was achieved. A flow whose steps depend on each other may not be able to reach the target.
- Fixed: `rate` (above zero) and `duration` (longer than zero).
- Ramping: `stages` and an optional `start`, the same as for `iteration_rate`.

```yaml
# 200 requests per second for 5 minutes
load: { model: request_rate, vus: 50, rate: 200/s, duration: 5m }
```

```yaml
# ramping: up to 500 requests per second over 5 minutes
load:
  model: request_rate
  vus: 100
  stages:
    - { to: 500/s, over: 5m }
```

**Users.** The `vus` users all start at time zero, when the scenario's `setup` completed, and run iterations back to back, as `closed_vus` users do, with `vu_setup` first and `vu_teardown` last (see [Per-user hooks](#per-user-hooks)). Each request in an iteration waits for the load's next turn. The load never adds a user, and a user retired by its `vu_setup` leaves its place empty. When every user is busy, turns pass unused and are lost, so the rate achieved falls below the target.

**The end.** No request of an iteration starts at or after `duration` or the last stage's end, a retry or a redirect included. A request in flight finishes: its response is read, and its step's checks and `extract` run. An iteration stops when its next request's turn would come at or after the end, or at the end itself when none of its requests is in flight, as in a `wait` or a retry's `backoff`. A stop isn't a failure. The step refused its turn ends as a stop, and its report keeps the attempts it made. A user still in its `vu_setup` at the end finishes it and runs no iteration, as under `closed_vus`. Each user then runs `vu_teardown`, paced only by `max_request_rate`. When a turn is past both the end and a `repeat`'s `deadline`, whichever comes first decides: the end stops the iteration, and the deadline fails the step as `deadline`.

These rules take effect in Phase 5.

## Steps

A step list holds steps in order. A step is a map with exactly one key, which names its kind: `request`, `wait`, `if` or `repeat`.

`if` and `repeat` can nest, within the [nesting limit](#file-rules) of 128 levels of maps and lists. Each `if` or `repeat` adds three levels.

### `request`

| Key | Type | Required | Default |
|---|---|---|---|
| `name` | string, a fixed label for metrics. `${` in it is an error | no | none |
| `method` | an HTTP method: uppercase letters, digits and `-`, starting with a letter. Any method except `CONNECT` is allowed. A `TRACE` request can't set `Authorization`, `Proxy-Authorization` or `Cookie`, or have a body. Vush doesn't check its other headers, so leave out any that holds a secret, such as an API key (see [Query, body and headers](#query-body-and-headers)) | yes | |
| `path` or `url` | template; exactly one. `path` is joined to `base_url` with one `/` between them, and needs a `base_url`. `url` is used as written, must start with `http://` or `https://`, and can't hold a user name or password | yes | |
| `query`, `headers` | map of string to template. `query` order is kept. For `headers`, see the rules below | no | empty |
| `json`, `body` or `form` | a JSON value, a template, or a map of string to template; at most one | no | none |
| `timeout` | duration, longer than zero | no | the step's `http.timeout` |
| `required` | boolean | no | `true` |
| `retry` | [block](#retry) | no | no retries |
| `expect` | [block](#expect) | no | see below |
| `extract` | map of variable name to [source](#extract) | no | empty |

Header names are HTTP tokens: letters, digits and any of `! # $ % & ' * + - . ^ _` the backtick, `|` and `~`. A header name is at most 65,535 bytes long, the most the HTTP library sends. The client sets `content-length`, `transfer-encoding`, `connection`, `keep-alive`, `proxy-connection`, `upgrade` and `te` itself, so a request can't set them, in any letter case. `Host`, `Authorization` and `Cookie` can be set, except on a `TRACE` request, which can't set `Authorization`, `Proxy-Authorization` or `Cookie`. `Host` is a host with an optional port, such as `api.test`, `10.0.0.1:8080` or `[::1]:8443`. The host is a name, an IPv4 address, or an IPv6 address in brackets, with no zone ID. A name uses ASCII letters, digits and any of `- . _ ~ ! $ & ' ( ) * + , ; =`, so it holds no user name or password, and no `%`. Unlike a URL's host, a `Host` name isn't converted to punycode, so write a non-ASCII name in its punycode form (`xn--…`). The port, if any, is `:` and a number from 0 to 65535. A request can set `Host` once, in any letter case. `Host` is checked after its leading and trailing spaces and tabs are dropped. `vush validate` checks a literal `Host` and a repeated `Host`. A `Host` value holding `${...}` is checked when the request is sent: one that breaks the rule fails as `invalid_request`, and nothing is sent. Under HTTP/2, `Host` is sent as the request's authority (`:authority`), not as a header, and the connection still goes to the URL's host. A header value can't hold control characters except tab. Leading and trailing spaces and tabs are dropped from a header value before it is sent, on every HTTP version, and inner ones are kept.

A failed required step ends the current iteration at once, wherever it is. Nothing after it runs: not in its own list, not in any `repeat` around it, and not in `steps`. A failed optional step (`required: false`) lets the iteration continue. A step that fails, for any reason and required or not, clears every variable it extracts, so no later step uses an old value by accident (see [`extract`](#extract)).

#### `retry`

| Key | Type | Required | Default |
|---|---|---|---|
| `attempts` | integer, 2 to 10. The total number of attempts, including the first | yes | |
| `backoff` | duration, can be `0s`. A fixed delay between attempts | no | `100ms` |
| `allow_non_idempotent` | boolean. Must be `true` to retry any method other than `GET`, `HEAD`, `PUT`, `DELETE`, `OPTIONS` and `TRACE` | no | `false` |

Retries are off unless you add a `retry` block. An attempt is retried when it ends with a `5xx` response or a status from 600 to 999, which RFC 9110 §15 treats as a server error, or fails for any reason except `invalid_request`, `invalid_redirect` and `too_many_redirects`. A status from 600 to 999 is kept as it arrived, never changed to a `5xx`. Each attempt gets the full `timeout`, but no more than the time left before a `repeat`'s deadline. A delay that would reach that deadline is cut to the time left, and no attempt follows it. Each attempt starts again from the original request, and follows its redirects again. `backoff` is waited between attempts, never after the last one. Under `max_request_rate` or a `request_rate` load, a retry then waits for its turn, and counts as a request start (see [Pacing](#pacing)). Every attempt counts as a physical request attempt. A retry that starts just as a `repeat`'s deadline passes can be refused before it sends anything, and it still counts as an attempt, one that failed with `timeout`. Any method other than `CONNECT` is allowed, so a custom method is not retried unless `allow_non_idempotent` is `true`. The request's own method decides, even when a redirect changed it.

#### `expect`

| Key | Type | Notes |
|---|---|---|
| `status` | an integer, or a list of integers | Each code is from 100 to 599, and a list can't be empty. If absent, any 2xx or 3xx status passes, so a 4xx or 5xx response fails the step |
| `body_contains` | template | The response body must contain this text |
| `json` | list of `{ path: <JSON path>, <comparison> }` | Each entry checks one value in a JSON response body, with a [comparison](#comparisons) |

A step's checks run in this order, and the first that fails gives the category. Nothing after it runs.

1. **Status.**
2. **`body_contains`**, which fails as `body_contains`.
3. **Each `json` check**, in the order written, which fails as `json`.
4. **`extract`**, as described under [`extract`](#extract).

A step with no JSON check and no JSON extraction never reads the body as JSON. A step that fails at any of these clears every variable it extracts.

Every template in `expect` (`body_contains` and the values of `equals`, `not_equals` and `contains`) is filled before the request is sent, with the variables as they were before the step, since the step's own `extract` writes after the checks. A name with no value fails the step as `unset_variable`: nothing is sent, and the step's variables are cleared. The values are filled once, before the first attempt, and the step is judged once, on its last attempt's response.

How the body's state decides each check:

| The body | `body_contains` | A `json` check | A JSON extraction |
|---|---|---|---|
| Whole, and JSON | searched | judged | taken |
| Whole, not JSON (an empty body included) | searched | `json` | `extract` |
| Cut at `max_response_size` | passes if the text is in the kept part, else `truncated` | `truncated` | `truncated` |
| Still compressed, not cut | `body_contains` | `json` | `extract` |
| Still compressed and cut | `truncated` | `truncated` | `truncated` |
| None kept (the step was cut short by a `repeat`'s deadline) | `deadline` | `deadline` | `deadline` |

"Still compressed" is a body whose `Content-Encoding` names a coding other than `identity` that Vush didn't decode (see [`extract`](#extract) and [Compression](#compression)). "Not JSON" is invalid UTF-8 or JSON, anything but whitespace after the document, or nesting past 128 levels.

**`body_contains`:**

- It passes when the body holds those exact bytes. Letter case counts and nothing is trimmed. The body is the one Vush kept, decoded when `http.decompress` decoded it, and it doesn't have to be UTF-8.
- An empty text passes whenever the body can be searched, a whole body or a cut one. The table above still decides the other states, so an empty text on a compressed body, or with no body kept, fails as the table says.
- The search takes time linear in the body's length plus the text's, whatever the bytes.
- A cut body passes when the text is in the kept part, and fails as `truncated` otherwise, since the rest might have held it.

**`json`:**

- When a step has a JSON check, the body is read once, with the paths of every JSON check and JSON extraction of the step. The extractions take their values from that read, with the rules under [`extract`](#extract) unchanged. With no JSON check, the body is read once, when the first JSON extraction's turn comes (see [`extract`](#extract)).
- A check stores nothing, so `max_variable_size` doesn't apply to it, except to the one copy of a list or object compared in full with a variable (see [Comparisons](#comparisons)). A string or number a check reads is copied whatever its size, bounded only by `max_response_size`. A check on a list or object, such as `exists: true`, never copies it.
- A cut body fails every JSON check as `truncated`, even when the value came before the cut. A compressed or non-JSON body fails as `json`, even for `exists: false`.

A step a `repeat`'s deadline cut short that would fail fails as `deadline`, and a step that passed stays passed.

#### `extract`

`extract` maps a variable name to where its value comes from. A source has exactly one of:

- `json_path: <JSON path>`: a value from a JSON response body
- `header: <name>`: a response header

Where the value is written depends on where the step runs (see [Variables](#variables)). Extraction runs last, after the checks, and reads the step's final response. A header on a redirect that was followed can't be extracted.

- **A header:** the value of the first header with that name, in any letter case. It must be UTF-8, and it becomes a string. An empty value is a value. The name is an HTTP token of at most 65,535 bytes, as in `headers` (see [`request`](#request)), but unlike there it can name a header the client sets, such as `Content-Length`.
- **A JSON path:** the value at the path, with its type: a string, a number, a boolean, a list, an object or `null`. A list or object is kept as the response's text of it, with the whitespace outside its strings dropped and only the last of each repeated key, so it is never longer than `max_variable_size` counted. A `null` is stored, but using it as text later fails the step as `unset_variable`. Body text is read as one JSON document in UTF-8, only whitespace (spaces, tabs and line breaks) may come before or after it, and a byte-order mark at the start is skipped. `Content-Type` isn't checked. If a key repeats, the last one is used, but a list or object is kept whole only when every number, string and key in it can be kept, even one under a key that repeats later. So for `{"token":1e999,"token":"ok"}`, `$.token` gives `"ok"`, and `$` fails as `extract`. A body nested more than 128 levels deep isn't read as JSON.
- **What can't be kept:** an integer that doesn't fit in 64 bits, a number too large to hold, text that isn't valid Unicode, and a value larger than `max_variable_size`.

A step fails as `extract` when a header is missing or isn't UTF-8, when the body isn't valid JSON (an empty body included), when the path finds nothing (a missing field, an index past the end, or a field of something that isn't an object), or when the value can't be kept. A body cut at `max_response_size` fails every JSON extraction of the step as `truncated`, even when the value came before the cut. A body still in a content coding, and not cut, fails every JSON extraction of the step as `extract`, even when its bytes would parse as JSON. That is a body whose `Content-Encoding` names a coding other than `identity`, and that Vush didn't decode because `http.decompress` is off, the response is a `206`, or the coding isn't `gzip`, `x-gzip` or `br` (see [Compression](#compression)). A header extraction doesn't care about the cut or the coding. Extractions are judged in order, and the first that fails gives the category.

A step that passes writes all its variables at once, replacing the old ones. A step that fails writes none and clears all of them, so a failed token refresh leaves no token, even one that may still work. The request is built before it is sent, so a step can send the old token and extract the new one. A step a limit kept from starting changes no variable.

```yaml
extract:
  token:
    json_path: "$.access_token"
  etag:
    header: ETag
```

#### Comparisons

A comparison is exactly one of these keys. It is used in `expect.json` and in `when` conditions.

| Key | Value | Passes when |
|---|---|---|
| `exists` | boolean | the value is present (`true`) or absent (`false`) |
| `equals`, `not_equals` | a string, number, boolean or `null` | the value is equal, or not equal, to this |
| `gt`, `gte`, `lt`, `lte` | a number | the value is greater than, greater than or equal to, less than, or less than or equal to this |
| `contains` | a string | the value contains this text |

The rules below are for `expect.json`, where a comparison is judged against the value at a path. A comparison in a `when` condition is judged against a variable, and how it is judged, and what a missing variable means there, are described under [`if`](#if).

Comparisons are typed, and nothing is converted. In `expect.json`, a failed comparison fails the step as `json`:

| The value at the path | `exists: true` | `exists: false` | `equals` / `not_equals` | `gt` `gte` `lt` `lte` | `contains` |
|---|---|---|---|---|---|
| Nothing there | fails | passes | fails | fails | fails |
| `null` or a boolean | passes | fails | compared | fails | fails |
| A number that can be held | passes | fails | compared by value | compared by value | fails |
| A string | passes | fails | compared | fails | searched |
| A list or an object | passes | fails | not equal to a scalar; compared in full with a whole `"${x}"` list or object | fails | fails |
| A number or string that can't be held | passes | fails | fails | fails | fails |

- **Equal** means the same type and the same value. `null`, `true` and `false` each equal only themselves. Different types are never equal: `"5"` and `5`, `0` and `false`, `null` and `""`.
- **`not_equals`** is the exact opposite of `equals` wherever `equals` is judged. Where the table says fails, both fail.
- **Numbers** compare by value, exactly, across integers and fractions: `1`, `1.0` and `1e0` are equal, `-0.0` equals `0`, and `9007199254740993` is greater than `9007199254740992.0`. No integer is rounded to compare. A number with a fraction or an exponent is read as the nearest `f64`, however many digits it has, in the body as in the file, so `0.1` equals `0.1`, and `1e-400` reads as `0`.
- **Strings** compare as text after their escapes are read, so `"\u0041"` equals `"A"`. Letter case counts, and there is no Unicode normalization: `é` as one character isn't `e` plus a combining accent.
- **`contains`** passes when the string holds the text. An empty text passes for any string, and the table decides every other value. It never looks inside a list for an item.
- **What can't be held** is an integer outside 64 bits, a number too large for a finite `f64`, and a string with half of a surrogate pair.

**Variables in comparisons.** A whole `"${x}"` in `equals` or `not_equals` keeps the variable's type: a number compares as a number, a boolean as a boolean, and `null` as `null`. Everything else is text: a template with any other text, such as `"Bearer ${t}"`, and every `contains` and `body_contains`. Values become text as described under [Values from variables](#values-from-variables), and a `null` there fails the step as `unset_variable`.

A whole `"${x}"` holding a list or object compares in full: a list's items equal in order, and an object's keys the same with equal values in any order. A repeated key in the response counts once, the last one. A list or object that can't be kept, because a number, string or key in it can't be held (even one under a key that repeats later, as in `{"a":1e999,"a":1}`), fails `equals` and `not_equals` alike as `json`. The response's value is copied for this only when its text, as the response sent it, fits `max_variable_size`. A larger one fails the check as `json`. Against a response scalar, a list or object is simply not equal, and a response list or object against a scalar is not equal and is never read in full.

A variable never holds a list or object nested past 128 levels, or a number that isn't finite, so comparing one can't overflow the stack or meet a NaN. A list or object variable is kept as text, and is read back only while its comparison is judged.

### `wait`

A duration to pause for. It can be `0s`. Inside a `repeat`, a `wait` stops at the loop's deadline.

```yaml
- wait: 500ms
```

### `if`

| Key | Type | Required |
|---|---|---|
| `when` | a condition | yes |
| `then` | non-empty step list | yes |
| `else` | step list | no |

A condition is exactly one of:

- `{ var: <reference>, <comparison> }`: compares a variable, for example `{ var: token, exists: true }`
- `{ all: [<condition>, ...] }`: every condition holds. The list holds at least one condition
- `{ any: [<condition>, ...] }`: at least one condition holds. The list holds at least one condition
- `{ not: <condition> }`: the condition does not hold

`when` is not an expression language. Conditions are built only from these four forms.

**Running an `if`.** An `if` is a step. It starts once the step before it has ended. Under a `repeat`, it is due like any step: at or past the loop's limit it doesn't start, and the limit ends the iteration. `when` is judged once, as the `if` starts, against the variables as they are then, so a step earlier in the same iteration that wrote or cleared a variable is seen. Judging reads no clock and sends nothing. When `when` holds, the `then` steps run, and otherwise the `else` steps run. A missing or empty `else` moves on to the step after the `if`. Under a `repeat`, such an `if` ends once `when` is judged, and like any step, one that ends after the loop's limit ends the iteration, as under [`repeat`](#repeat). When the branch ends, the step after the `if` is due. An `if` isn't reported, as `wait` and `repeat` aren't, and the request steps in a branch are reported as they end.

A step in a branch keeps every rule it has elsewhere: `required`, retries, checks, `extract`, `wait`, and nested `repeat` and `if`. A required step that fails in a branch ends the iteration. A variable a branch writes or clears stays written or cleared after it. A branch keeps to the limit of the `repeat` around the `if`, and an `if` has no limit of its own. The steps in a branch follow the rules under [`repeat`](#repeat) for that limit, and a `deadline` ending names the outermost `repeat` whose deadline has passed. A `repeat`'s limit never names the `if`. In a hook, when only `hook_timeout` has run out, the ending names the hook's step that was running, which may be the `if`. See [Hooks](#hooks).

**Judging a condition.** Conditions are judged left to right:

- `{ var: x, <comparison> }` judges the current value of the variable.
- `all` is false at its first false condition, and true when none is false.
- `any` is true at its first true condition, and false when none is true.
- `not` is the opposite of its condition.

`all` and `any` stop at the condition that decides them. A condition after it is never read, so it can't end the iteration, and a guard written first protects the conditions after it: `all: [{ var: d, exists: true }, { var: d, gte: 10 }]` is false when `d` has no value, and never judges `gte`.

**Comparisons on a variable.** A comparison in `when` judges a variable with the typed rules above, as `expect.json` judges the value at a path. Where the table under [Comparisons](#comparisons) says a comparison fails, a comparison in `when` is false: that is not an error, so `not` makes it true. Only a missing variable differs:

| The variable | `exists: true` | `exists: false` | `equals` / `not_equals` | `gt` `gte` `lt` `lte` | `contains` |
|---|---|---|---|---|---|
| Missing | false | true | `unset_variable` | `unset_variable` | `unset_variable` |
| `null` or a boolean | true | false | compared | false | false |
| A number | true | false | compared by value | compared by value | false |
| A string | true | false | compared | false | searched |
| A list or an object | true | false | not equal to a scalar; compared in full with a whole `"${y}"` list or object | false | false |

- **Missing** means the name has no value: a user variable no step has written yet, or one that a failed step cleared; a `global.` or `scenario.` name no hook wrote, or one that a failed hook step cleared; an `env.` name the run didn't supply. `vu.id` and `vu.iteration` are never missing. Only `exists` asks whether a variable is there.
- **A stored `null` exists.** It equals only `null`.
- **A comparison that can't be judged** is one on a missing variable that isn't `exists`, or one whose value holds a `${...}` that can't be filled. It ends the iteration at once as `Failed`, naming the `if` step, with `unset_variable`, wherever it sits: `not`, `all` and `any` don't turn it into true or false. No step runs, no variable changes and nothing is reported. An `if` has no `required` key, so this always ends the iteration.
- **A list or object variable** compares in full against a whole `"${y}"` list or object, as `expect.json` does. Both are kept as text, so nothing is copied, and each is read back only while that comparison is judged, once however often the `when` repeats it.

**Values in a comparison.** A comparison's value is filled when the `if` starts, from the variables as they are then, with the rules above for `expect`. A whole `"${y}"` in `equals` or `not_equals` keeps the variable's type. Any other template, such as `"Bearer ${t}"`, and every `contains` value, is text, and a `null` used as text can't be filled. A name with no value in a comparison's value can't be filled either. A comparison that is never reached, because an `all` or `any` was decided first, fills nothing.

### `repeat`

| Key | Type | Required | Default |
|---|---|---|---|
| `count` | integer, 1 or more | yes | |
| `deadline` | duration, longer than zero. A time limit for the whole loop | no | `60s` |
| `steps` | non-empty step list | yes | |

`deadline` is a hard limit, timed from the loop's start. Every attempt, retry delay and `wait` inside the loop gets at most the time left. So does every wait for a request's turn: a request whose turn falls past the deadline fails as `deadline` at once and sends nothing (see [Pacing](#pacing)). Nothing starts once it has run out. A request step it cuts short that would fail fails as `deadline`, and the iteration ends. A step that passed stays passed. A step that ends after the deadline ends the iteration too, even the loop's last step, unless it is a required step that failed on its own, which ends the iteration with its own failure. One that ends exactly at the deadline doesn't, so a loop whose last step ends exactly at its limit finishes normally. In nested loops, the earliest deadline applies.

## How requests are sent

This section says what a request becomes on the wire. It holds for every step.

### URLs

- A URL is parsed the way browsers parse it. The scheme and host are lowercased, a space in the path becomes `%20`, and a non-ASCII host becomes punycode.
- The scheme must be `http` or `https`, the host can't be empty, and the URL can't hold a user name or password. The host is checked as the URL parser reads it, so `http:///api.test/x`, or `http://${env.HOST}/x` with an empty `env.HOST`, fails as `invalid_request` and nothing is sent. Tabs and line breaks don't count as a host, since the parser drops them. `vush validate` refuses a literal `url` or `base_url` with nothing, or a `/`, `\`, `?` or `#`, right after `://`, such as `http:///x` or `http:///${env.H}`.
- A whole URL as sent, from its scheme to its query, is at most 65,534 bytes. With `Host` set, the URL with the `Host` value in place of its host and port must also be at most 65,534 bytes, on every HTTP version, because HTTP/2 sends the `Host` as the request's authority. So a `Host` shorter than the URL's host and port never lets a URL over 65,534 bytes through. A URL over either limit fails as `invalid_request`, and nothing is sent. Both limits hold for a redirect's target too, with the `Host` the next request keeps. They are checked only when a request is sent, not by `vush validate`.
- A fragment (`#...`) is removed, because it is never sent.
- A `base_url` can't hold a query or a fragment.
- A `path` is joined to `base_url` by removing any trailing `/` from the base, any leading `/` and `\` from the path, and putting one `/` between them. An empty `path` gives the base itself, and a `path` can carry its own `?query`.

| `base_url` | `path` | URL sent |
|---|---|---|
| `https://api.test/v1` | `/users` | `https://api.test/v1/users` |
| `https://api.test/v1/` | `users` | `https://api.test/v1/users` |
| `https://api.test` | `/users?active=1` | `https://api.test/users?active=1` |
| `https://api.test/v1` | empty | `https://api.test/v1` |
| `https://api.test` | `\health` | `https://api.test/health` |

### Query, body and headers

- `query` pairs are added in order as `name=value` joined with `&`, after a `?`, or after a `&` when the URL already has a query. Names and values are percent-encoded, so a space becomes `%20`.
- `json` is sent compact, with members in their given order. Integers are exact, and non-ASCII text is sent as UTF-8.
- `form` is sent as `application/x-www-form-urlencoded`, and a space becomes `+`.
- `body` is sent as its UTF-8 bytes.
- `Content-Type` is added when there is a body and the request has none: `application/json` for `json`, `application/x-www-form-urlencoded` for `form` and `text/plain; charset=utf-8` for `body`.
- `User-Agent: vush/<version>` is added when the request has none.
- No `Accept-Encoding` is sent, and no body is decoded, unless `http.decompress` is `true`. A request's own `Accept-Encoding` is always sent as written.
- Repeats of one header name are sent in their given order. The order across different names isn't kept.
- Under HTTP/2, the values of `Authorization`, `Proxy-Authorization` and `Cookie`, the cookie jar's included, never enter a connection's header compression table: they are sent as never-indexed literals (RFC 7541 §7.1.3). So no user's credential stays in a connection that users share.
- A `TRACE` request can't set `Authorization`, `Proxy-Authorization` or `Cookie`, in any letter case, and can't have a `json`, `body` or `form`, even an empty one. RFC 9110 §9.3.8 forbids sending content, or any header that holds a secret, in a `TRACE`, because the server echoes the request back. `vush validate` checks this. A request that breaks it fails as `invalid_request`, and nothing is sent. The cookie jar adds nothing to a `TRACE` request either (see [Cookies](#cookies)). Vush can't tell whether another header holds a secret, and sends it as set, so leave out of a `TRACE` any header that does, such as an API key header. A `TRACE` is sent with no `Content-Length`, on every HTTP version.
- A request without content can't send a `100-continue` expectation, as RFC 9110 §10.1.1 asks. An `Expect` header, in any letter case, holds one when a member of its comma-separated list, cut at its first `=` or `;` and trimmed of spaces and tabs, is `100-continue` in any letter case, as in `100-Continue` or `foo, 100-continue`. A comma inside a quoted string doesn't separate members, and a backslash there escapes the next character, so `x-note="a, 100-continue"` holds none. A request has no content when it has no `json`, `body` or `form`, an empty `body`, or a `form` with no fields. A `json` body always has content. `vush validate` checks a literal `Expect` value when the body is absent or literally empty. A value or body from a variable is checked when the request is sent, against the body as encoded. A request that breaks the rule fails as `invalid_request`, and nothing is sent.
- A request sets at most 256 header names of its own. Repeats of one name, in any letter case, count once. Headers Vush adds (`Content-Type`, `User-Agent`, `Accept-Encoding` and the cookie jar's `Cookie`) never count. With more, it fails as `invalid_request`, and nothing is sent. `vush validate` checks this too.
- A response fails as `protocol` when an HTTP/1.1 head has more than 100 headers or doesn't fit the HTTP library's read buffer, or when an HTTP/2 head is over 16 KiB as the HTTP/2 library counts it: each field's name and value plus 32 bytes, `:status` included, with the exceptions below. An HTTP/1.1 head of up to 408 KiB (417,792 bytes) always fits. A longer one can still pass when one read brings it in, and memory stays bounded by the read buffer either way. Under HTTP/2, a response also fails as `protocol` when a value in its head, in an interim (`1xx`) head or in its trailers starts or ends with a space or a tab, or when one of them has a `te` field (RFC 9113 §8.2), with the exceptions below. A head that fails this way sets no cookies. Trailers come after the head, so a response whose trailers fail this way keeps the cookies its head set. The HTTP/2 library itself refuses a head or trailers with a connection-specific field, such as `connection`, a `te` field other than `te: trailers`, or a pseudo-header field that follows a regular field or repeats one. It misses such a field when the server splits the head or trailers across frames so that the frame holding the field ends inside a later field: it then drops the field, so Vush never sees it, and the field alone fails nothing. Such a field doesn't count toward the 16 KiB either, so a head passed this way can be larger in full. Vush's own checks see only the trailer fields the library keeps: of trailers over 16 KiB, counted the same way, it keeps the fields that fit and drops the rest, so a value with outer spaces or tabs, or a `te: trailers` field, past that point goes unseen. The library's own checks still reach the fields it drops there, except one that compares a field with one it kept, such as for a repeated pseudo-header field, and a much larger trailer section can end the connection instead. A pseudo-header field, such as `:status`, makes trailers malformed (RFC 9113 §8.3). Apart from the refusals above, the library drops the pseudo-header fields that open the trailers, one of each name, without refusing the response, so Vush never sees them and they alone fail nothing. (A `204` or `304` still fails for having trailers at all.) A pseudo-header field defined for requests, such as `:path`, makes a head malformed too (RFC 9113 §8.3). Apart from the refusals above, the library keeps only `:status` of the pseudo-header fields that open a head and drops the others, one of each name, so Vush never sees them: such a field alone fails nothing, and a final head's cookies are stored. The library counts a head or trailers anew at each frame, from the fields it has stored so far, the pseudo-header fields it drops later included, but leaves `:protocol` out, so a `:protocol` field counts toward the 16 KiB only in the frame that holds it, and a head that goes on in a later frame can be larger in full.

### Redirects

On a followed redirect, the next request's method and body depend on the status:

| Status | Method | Body |
|---|---|---|
| `303` | `GET`, except that `HEAD` stays `HEAD` | dropped |
| `301`, `302` | `POST` becomes `GET`, any other method is kept | dropped for `POST`, kept otherwise |
| `307`, `308` | kept | kept |

When the body is dropped, every header about it is dropped too, in any letter case: each one whose name starts with `Content-`, such as `Content-Type`, `Content-Encoding`, `Content-Language` and `Content-Location`, and `Digest`, `Repr-Digest` and `Last-Modified`. So is `Expect`, whatever its value, because a request without a body can't send `Expect: 100-continue` (see [Query, body and headers](#query-body-and-headers)). The `Location` is resolved against the URL that was sent, and it must follow the URL rules above. That includes an empty host as the URL parser reads it, so a `Location` like `http:///api.test/x` or `\\\api.test/x` fails as `invalid_redirect`, and the next request isn't sent. Two `Location` headers, one that can't be parsed, or one that fails those rules, both length limits included, fails the attempt with `invalid_redirect`, and the next request isn't sent. The next request keeps the original headers, except those dropped with the body and those dropped for another origin (see `redirects` in [`http`](#http)).

### Values from variables

What a variable supplies is checked when the request is sent, with the same rules as a literal value. A request that breaks one fails as `invalid_request`, and nothing is sent. A reference with no value fails the step as `unset_variable`, and nothing is sent.

**How much a step fills in.** Each request step may fill in at most 64 MiB from its templates, its request and checks together, literal text included. It counts:

| What | Counts as |
|---|---|
| The URL: a `url`, or `base_url` and `path` | its bytes |
| `headers` names and values, and a `body` | their bytes |
| `query` and `form` names and values | 3 bytes per byte, the most percent-encoding can make of them |
| A `json` body | its written size, the bytes that are sent: compact JSON, with a stored list or object as its stored text |
| The texts its checks compare: `body_contains`, and `equals`, `not_equals` and `contains` | their bytes |

A number or boolean that goes into text also counts its compact JSON while it is being filled in, on top of what it adds. A list or object counts the bytes of its stored text (see **As text**), which is what it adds. A whole `"${x}"` that a comparison uses in place, with no copy, doesn't count. A step that retries fills its values once, so it counts them once. An `if` has its own 64 MiB for the texts its `when` compares.

The count is of bytes as written, not of the memory they take.

The count is checked before each copy. A request step that would go over fails as `unset_variable`, and nothing is sent. An `if` that would go over ends the iteration, or the hook run, as `unset_variable`, naming the `if`.

**As text.** Each value becomes text, as follows:

| Value | Text |
|---|---|
| string | itself |
| number | as a `json` body writes it: `7`, `1.5`, and `1` for `1.0`. A number with a fraction or an exponent, of 2^53 or more in size, positive or negative, is written with an exponent, such as `1e20` or `-1e20`, so it reads back as the same number |
| boolean | `true` or `false` |
| list or object | as stored. One a step extracted keeps the response's spelling, with the whitespace outside its strings dropped and only the last of each repeated key, at its place, so `{ "b": 1.0E+2, "a": 1, "a": "\u00e9" }` goes in as `{"b":1.0E+2,"a":"\u00e9"}`. One a library caller set is compact JSON, members in their order |
| `null` | none: the step fails as `unset_variable` |

`query` and `form` values are then encoded as literal ones are. A value is data, so a `${` inside it is never read as a reference.

This is the same in checks and `if`s. A text they compare that has a stored list or object inside, such as `body_contains: "${items}"` or `equals: "cart=${items}"`, has it in its stored spelling, as a request does. So a list extracted as `[ 1.0 , 2E1 ]` is found as `[1.0,2E1]`, and not as `[1,20]`.

**In a `json` body.** A string that is exactly one reference, such as `"${id}"`, becomes the value itself, with its type. Any other string is text. A number is never turned into a string this way, so to send one as text, put it in a `body` or inside longer text. A list or object goes in as stored, as under **As text**. A whole reference whose value would make the body nest more than 128 levels where it is placed fails the step as `unset_variable`, and nothing is sent.

**In a URL.** A value is percent-encoded once the path has started, so it can't add a path segment or a query. Percent-encoded means every byte except `A-Z a-z 0-9 - . _ ~`, the same set `query` uses, and a `%` in the value is encoded too.

- In a `path`, a reference that is the template's first part goes in as written. Every later one is encoded.
- In a `url` or `base_url`, a value goes in as written until the path, query or fragment has started: a `/`, `\`, `?` or `#` after the `://`. A `\` counts because URL parsing reads it as `/` in an `http` or `https` URL. From there on it is encoded.

| Template | Value | Result |
|---|---|---|
| `/users/${id}` | `a/b?c` | `/users/a%2Fb%3Fc` |
| `/search?q=${term}` | `a&b=c` | `/search?q=a%26b%3Dc` |
| `${location}` (a `path`) | `/orders/17?full=1` | as written |
| `${next_link}` (a `url`) | `https://api.test/items?page=2` | as written |
| `${env.BASE_URL}/v1` | `https://api.test` | `https://api.test/v1` |
| `https://${env.HOST}/v1/${id}` | `api.test:8443`, `a/b` | `https://api.test:8443/v1/a%2Fb` |

Two limits:

- A value of `.` or `..` that fills a whole path segment still moves the path, because URL rules read `%2E` the same way as a dot.
- A `url` taken from a response can name any host, and the step's headers, `Authorization` included, go to that host.

### HTTP versions

`version: http1` always uses HTTP/1.1. `version: http2` needs the server's agreement over TLS: a server that refuses `h2`, or that picks no protocol, fails the request as `tls`. Over plaintext, `http2` speaks HTTP/2 without negotiation. `version: auto` uses HTTP/2 over TLS when the server picks it, and HTTP/1.1 otherwise.

Under HTTP/2, a `204` or `304` response may declare a `Content-Length` above 0. For a request other than `HEAD`, it must then end with its head: one that ends with an empty `DATA` frame instead fails as `protocol`, because the HTTP/2 library refuses it. A `HEAD` request's `204` or `304` may end either way. A `204` or `304` has no content and no trailers, so under HTTP/2 one that sends either fails as `protocol` in the `body` stage.

Vush never asks a server to switch protocols, so a `101 Switching Protocols` answer fails as `protocol` in the `headers` stage: under HTTP/1.1 when it is the response, and under HTTP/2, which has no `101`, even when a final response follows it. Other interim responses, such as `100` and `103`, are skipped, and the response after them is the request's. Under HTTP/2, a server may send up to 16 of them before its response, and more fail the request as `protocol` in the `headers` stage.

### Pacing

`max_request_rate` and a `request_rate` load set when requests may start. These rules take effect in Phase 5. Until then, `vush validate` accepts both, and nothing keeps to them.

**What counts.** One request start is one request sent: the first request of each attempt, retries included, and each redirect Vush follows.

**Which requests each limit counts.**

- A file-level `max_request_rate` counts every request the run sends: the file `setup` and `teardown`, every scenario's `setup` and `teardown`, and every user's `vu_setup`, iteration steps and `vu_teardown`.
- A scenario's `max_request_rate` counts the same requests for its own scenario only. It doesn't count the file-level hooks or another scenario's requests.
- A [`request_rate`](#request_rate) load's `rate` paces only its users' iteration steps, their retries and redirects included. Its users' `vu_setup` and `vu_teardown`, and its scenario's `setup` and `teardown`, are paced only by `max_request_rate`.
- Both `max_request_rate` values apply at once when both are set, under every load model. So the users of a `closed_vus` or `iteration_rate` load wait for their turns inside their iterations.

**Turns.** A request waits for its turn, the earliest moment it may start, and no request starts before its turn. Both rules below let at most one request go at once after a quiet spell, and a turn nobody used is lost, never made up later.

- Under `max_request_rate`, turns are one interval apart: the rate's time unit divided by its count, so 100ms for `10/s` and 12 minutes for `5/h`. A request's turn is the later of now and one interval after the previous turn that limit gave.
- Under a `request_rate` load, turns follow the load's running count of requests: the area under its rate from time zero, which is when the scenario's `setup` completed. The k-th turn comes at the moment that count moves past k − 1. A request takes the earliest turn nobody has taken, but never one earlier than the latest turn that has already come. So after a quiet spell one request goes at once, on the latest turn, and the turns before it are lost.
  - A fixed `10/s` for `1s` gives turns at 0, 100ms, …, 900ms: at most ten requests.
  - A ramp from `0/s` to `10/s` over `1s` has an area of 5, with turns at 0 and about 447ms, 632ms, 775ms and 894ms: at most five.
  - A stretch at `0/s` gives no turn. The next one comes only once the rate rises above zero.
- A turn never comes early, even by rounding, so neither rule is exceeded by its own arithmetic. A request that a busy machine wakes late starts late, and the next turn doesn't move, so starts can bunch by up to that lateness. No request starts before its turn.

**Waits and time limits.**

- A request's `timeout` never counts its wait for a turn. A request waits, then gets its full time, so a redirect that waits for its turn moves the attempt's end later by that wait. A slow limit never shows as a `timeout`.
- A `repeat`'s `deadline` and `hook_timeout` count every wait. A request whose turn falls past one of them fails its step as `deadline` at once: it doesn't wait, doesn't take the turn, and sends nothing.
- A retry waits out its `backoff`, then waits for its turn.
- A wait for a turn inside an `iteration_rate` iteration never counts toward the queue's `max_wait`, which covers only the wait before the iteration starts.

**Order and sharing.**

- A request passes, in order, its `request_rate` load's turn (for an iteration step), its scenario's `max_request_rate`, then the file's. It asks for each turn only once it has passed the one before, so a scenario that its own limit holds back never books file-level turns it can't use yet, which would hold the other scenarios back.
- At each level, turns go first come, first served, in the order requests ask. So scenarios share a file-level `max_request_rate` in proportion to their demand. There are no per-scenario shares.
- A turn passed at one level counts as used there, even when a later level makes the request start later. So a scenario's `max_request_rate` below its `request_rate` load's `rate` holds the scenario to the limit.

**A cancelled wait.** A wait cancelled after it took its turn, for example when a run is cancelled, doesn't give the turn back. This can only lower the rate, never raise it.

**One rule.** No setting makes a limit strict or makes it a target: `max_request_rate` and a `request_rate` load's `rate` follow the same rules. A load's `rate` is also reported as its target against the rate achieved. `vush validate` accepts a `max_request_rate` below a load's `rate`.

## `thresholds`

A list of pass/fail checks on the results of a run.

| Key | Type | Notes |
|---|---|---|
| `metric` | one of the metrics below | Required |
| `stat` | `p50`, `p90`, `p95` or `p99` | Required for `http_request_duration`, not allowed for any other metric |
| `lt`, `lte`, `gt`, `gte` | duration, percentage or rate, by metric | Exactly one is required. A duration bound can be `0s` |
| `scenario` | a scenario name | Optional. Limits the check to that scenario. It must name a scenario in the file, matched exactly |

| Metric | Bound is |
|---|---|
| `http_request_duration` | a duration |
| `error_rate` | a percentage |
| `request_rate` | a rate |
| `iteration_rate` | a rate |
| `dropped_work_ratio` | a percentage |

Metric names are provisional and may change before 1.0.

```yaml
thresholds:
  - metric: http_request_duration
    stat: p95
    lt: 500ms
  - metric: error_rate
    scenario: checkout
    lt: 1%
```

## File rules

A test file holds one YAML or JSON document. These rules apply however the file is read.

| Rule | Detail |
|---|---|
| Format | Chosen by the extension: `.yaml`, `.yml` or `.json`, in any letter case |
| Encoding | UTF-8. A leading byte-order mark is skipped |
| File size | At most 10 MiB |
| Nesting | At most 128 levels of maps and lists |
| Values | At most 250,000, counting copies made by YAML anchors and aliases |
| Text | At most 64 MiB of keys and strings, counting copies made by YAML anchors and aliases |

The request rules above (header names and values, the URL scheme, credentials in a URL, a URL with no host, a query in `base_url`, and `CONNECT`) and the number of header names a request sets (at most 256, counted ignoring case; every name in a file is literal, so this check is complete) are checked here only where the text is literal. The rules for a `TRACE` request (no `Authorization`, `Proxy-Authorization` or `Cookie`, and no body) are checked here too, and they are complete, because header names and whether there is a body are always literal. A literal `Expect` value that holds `100-continue` is checked here when the request has no body, an empty `body` or a `form` with no fields. An empty `url` or `base_url` is literal, so it fails here. They are checked again when the request is sent, for values that come from variables.

`vush validate` also refuses a file whose scenarios' peak user counts (see [Variables](#variables)) add up to more than 4294967295.

Most errors give a key path, a line and a column. Syntax errors give a line and a column, and errors about the whole file, such as its size, give neither. Some rules are checked only after the file has no other errors, so fixing one round of errors can reveal more. An error never quotes a value from the file, so a token in a test file can't reach a log through an error message. Key names can appear, escaped and cut to 64 characters, so don't put secrets in key names.

`vush validate <FILE>...` checks one or more files. It exits `0` if every file is valid and `2` otherwise.

JSON files follow strict JSON: no comments and no trailing commas.

### YAML

An unquoted value is read like this. Quoted values, `|` blocks and `>` blocks are always strings.

| Unquoted value | Reads as |
|---|---|
| Nothing, `~`, `null`, `Null`, `NULL` | null |
| `true`, `True`, `TRUE`, `false`, `False`, `FALSE` | boolean |
| A JSON number: `2`, `-3`, `2.5`, `1e3` | number |
| `010`, `+5`, `.5`, `5.`, `1_000`, `0x10`, `0o7`, `0b1`, `.inf`, `.nan` | an error, because YAML versions read these differently. Quote it to make it a string, or write it as a plain decimal |
| Anything else, including `yes`, `no`, `on` and `off` | string |

- Keys are always text, so `1: x` has the key `"1"`, as it would in JSON.
- An unquoted key can't contain `:`. Quote it, or put a space after the colon if a value follows. This catches `{Authorization:Bearer …}`, which would otherwise make the value part of the key.
- An empty value is null, which isn't the same as leaving the key out. `http:` with nothing after it is an error.
- Tags such as `!!str`, more than one document in a file, and keys that are maps, lists or aliases aren't supported.

Anchors and aliases copy a whole value. Merge keys copy a map's entries into another map, where `<<` is written. A key written in the map itself always wins, and in a list of maps an earlier map beats a later one. A quoted `"<<"` is an ordinary key.

```yaml
steps:
  - request:
      method: GET
      path: /a
      headers: &auth
        Authorization: "Bearer ${token}"
        Accept: application/json
  - request:
      method: GET
      path: /b
      headers: *auth             # the same two headers
  - request:
      method: GET
      path: /c
      headers:
        <<: *auth                # Authorization from above
        Accept: text/plain       # replaces the merged Accept
```

An error inside aliased or merged content points to the line where it's defined. A `<<` whose value isn't a map or a list of maps is reported at the `<<`, even when the value came through an alias. Errors found after reading, such as a wrong type, also give the path where it's used.

## Versioning

`schema_version` must be `1`, and it stays `1` through the MVP. Before 1.0 the schema may change without notice, as the [compatibility policy](../README.md#compatibility-policy) says. After 1.0, a breaking change bumps the version. A file with an unsupported version is rejected.

## Complete example

This test has one scenario per load model: `browse` ramps a closed set of users, `checkout` starts iterations at a fixed rate, and `health` ramps a request-start rate. Between them it uses every step kind, file-level and scenario hooks, `vu_setup` and `vu_teardown`, `http` and `limits` overrides, `retry`, `expect`, `extract` and thresholds. The YAML and the JSON describe exactly the same test.

```yaml
schema_version: 1
name: storefront-load
base_url: "${env.BASE_URL}"

http:
  version: http2
  timeout: 10s
  max_response_size: 2MiB
  tls:
    ca_file: certs/ca.pem

limits:
  max_request_rate: 500/s
  max_variables: 128
  hook_timeout: 30s

# File-level hooks run once per run. What they extract is available as global.NAME.
setup:
  - request:
      name: admin_login
      method: POST
      path: /admin/login
      json:
        user: admin
        password: "${env.ADMIN_PASSWORD}"
      extract:
        admin_token:
          json_path: "$.token"
  - wait: 1s

teardown:
  - request:
      name: admin_logout
      method: POST
      path: /admin/logout
      headers:
        Authorization: "Bearer ${global.admin_token}"

thresholds:
  - metric: http_request_duration
    stat: p95
    lt: 500ms
  - metric: error_rate
    lt: 1%
  - metric: request_rate
    scenario: health
    gte: 90/s
  - metric: iteration_rate
    scenario: checkout
    gte: 18/s
  - metric: dropped_work_ratio
    scenario: checkout
    lte: 0.5%

scenarios:
  # Closed model: a ramping number of users, each looping over the steps.
  - name: browse
    load:
      model: closed_vus
      start: 0
      stages:
        - to: 50
          over: 2m
        - to: 50
          over: 10m
        - to: 0
          over: 1m
    http:
      pool: scenario
      redirects: 0
    state: reset_each_iteration
    # Per-user hooks run once for each user.
    vu_setup:
      - request:
          name: sign_in
          method: POST
          path: /login
          json:
            username: "shopper-${vu.id}"
            password: "${env.SHOPPER_PASSWORD}"
          expect:
            status: 200
            json:
              - path: "$.token"
                exists: true
          extract:
            token:
              json_path: "$.token"
    vu_teardown:
      - request:
          name: sign_out
          method: POST
          path: /logout
          headers:
            Authorization: "Bearer ${token}"
          required: false
    steps:
      - request:
          name: list_products
          method: GET
          path: /products
          query:
            page: "${vu.iteration}"
            sort: price
          headers:
            Authorization: "Bearer ${token}"
            Accept: application/json
          timeout: 5s
          expect:
            status: [200, 206]
            body_contains: products
          extract:
            etag:
              header: ETag
      - wait: 500ms
      - repeat:
          count: 3
          deadline: 30s
          steps:
            - request:
                name: view_featured
                method: GET
                path: /products/featured
                headers:
                  If-None-Match: "${etag}"
                expect:
                  status: [200, 304]
            - wait: 250ms

  # Open model: iterations start at a fixed rate, whatever the users are doing.
  - name: checkout
    load:
      model: iteration_rate
      rate: 20/s
      duration: 10m
      max_vus: 200
      queue:
        capacity: 500
        max_wait: 2s
    limits:
      max_request_rate: 100/s
      max_variables: 64
      max_variable_size: 16KiB
      max_cookies: 32
    # Scenario hooks run once for this scenario. What setup extracts is available as scenario.NAME.
    setup:
      - request:
          name: load_config
          method: GET
          path: /config
          headers:
            Authorization: "Bearer ${global.admin_token}"
          extract:
            currency:
              json_path: "$.currency"
    teardown:
      - request:
          name: flush_carts
          method: POST
          path: /admin/flush
          headers:
            Authorization: "Bearer ${global.admin_token}"
    steps:
      - request:
          name: add_to_cart
          method: POST
          path: /cart
          json:
            sku: ABC-1
            quantity: 2
            gift: false
            note: null
            tags:
              - sale
              - "${scenario.currency}"
            options:
              express: true
              discount: 0.15
          retry:
            attempts: 3
            backoff: 250ms
            allow_non_idempotent: true
          expect:
            status: 201
            json:
              - path: "$.items[0].sku"
                equals: ABC-1
              - path: "$.items[0].quantity"
                equals: 2
              - path: "$.total"
                gt: 0
              - path: "$.currency"
                equals: "${scenario.currency}"
              - path: "$.message"
                contains: added
              - path: "$.error"
                exists: false
          extract:
            cart_id:
              json_path: "$.id"
      - request:
          name: apply_coupon
          method: POST
          path: "/cart/${cart_id}/coupon"
          form:
            code: SAVE10
            currency: "${scenario.currency}"
          required: false
          extract:
            discount:
              json_path: "$.discount"
      - if:
          when:
            all:
              - var: discount
                exists: true
              - any:
                  - var: discount
                    gte: 10
                  - var: scenario.currency
                    equals: USD
              - not:
                  var: vu.iteration
                  equals: 0
          then:
            - request:
                name: add_note
                method: PUT
                path: "/cart/${cart_id}/note"
                body: "Discount applied: ${discount}"
          else:
            - wait: 200ms

  # Request-start rate model: physical HTTP request starts are paced.
  - name: health
    load:
      model: request_rate
      vus: 10
      start: 0/s
      stages:
        - to: 100/s
          over: 1m
        - to: 100/s
          over: 5m
    http:
      timeout: 2s
      tls:
        insecure: true
    steps:
      - request:
          name: ping
          method: HEAD
          url: "${env.STATUS_URL}/ping"
          expect:
            status: 200
```

```json
{
  "schema_version": 1,
  "name": "storefront-load",
  "base_url": "${env.BASE_URL}",
  "http": {
    "version": "http2",
    "timeout": "10s",
    "max_response_size": "2MiB",
    "tls": { "ca_file": "certs/ca.pem" }
  },
  "limits": {
    "max_request_rate": "500/s",
    "max_variables": 128,
    "hook_timeout": "30s"
  },
  "setup": [
    {
      "request": {
        "name": "admin_login",
        "method": "POST",
        "path": "/admin/login",
        "json": { "user": "admin", "password": "${env.ADMIN_PASSWORD}" },
        "extract": { "admin_token": { "json_path": "$.token" } }
      }
    },
    { "wait": "1s" }
  ],
  "teardown": [
    {
      "request": {
        "name": "admin_logout",
        "method": "POST",
        "path": "/admin/logout",
        "headers": { "Authorization": "Bearer ${global.admin_token}" }
      }
    }
  ],
  "thresholds": [
    { "metric": "http_request_duration", "stat": "p95", "lt": "500ms" },
    { "metric": "error_rate", "lt": "1%" },
    { "metric": "request_rate", "scenario": "health", "gte": "90/s" },
    { "metric": "iteration_rate", "scenario": "checkout", "gte": "18/s" },
    { "metric": "dropped_work_ratio", "scenario": "checkout", "lte": "0.5%" }
  ],
  "scenarios": [
    {
      "name": "browse",
      "load": {
        "model": "closed_vus",
        "start": 0,
        "stages": [
          { "to": 50, "over": "2m" },
          { "to": 50, "over": "10m" },
          { "to": 0, "over": "1m" }
        ]
      },
      "http": { "pool": "scenario", "redirects": 0 },
      "state": "reset_each_iteration",
      "vu_setup": [
        {
          "request": {
            "name": "sign_in",
            "method": "POST",
            "path": "/login",
            "json": {
              "username": "shopper-${vu.id}",
              "password": "${env.SHOPPER_PASSWORD}"
            },
            "expect": {
              "status": 200,
              "json": [{ "path": "$.token", "exists": true }]
            },
            "extract": { "token": { "json_path": "$.token" } }
          }
        }
      ],
      "vu_teardown": [
        {
          "request": {
            "name": "sign_out",
            "method": "POST",
            "path": "/logout",
            "headers": { "Authorization": "Bearer ${token}" },
            "required": false
          }
        }
      ],
      "steps": [
        {
          "request": {
            "name": "list_products",
            "method": "GET",
            "path": "/products",
            "query": { "page": "${vu.iteration}", "sort": "price" },
            "headers": {
              "Authorization": "Bearer ${token}",
              "Accept": "application/json"
            },
            "timeout": "5s",
            "expect": { "status": [200, 206], "body_contains": "products" },
            "extract": { "etag": { "header": "ETag" } }
          }
        },
        { "wait": "500ms" },
        {
          "repeat": {
            "count": 3,
            "deadline": "30s",
            "steps": [
              {
                "request": {
                  "name": "view_featured",
                  "method": "GET",
                  "path": "/products/featured",
                  "headers": { "If-None-Match": "${etag}" },
                  "expect": { "status": [200, 304] }
                }
              },
              { "wait": "250ms" }
            ]
          }
        }
      ]
    },
    {
      "name": "checkout",
      "load": {
        "model": "iteration_rate",
        "rate": "20/s",
        "duration": "10m",
        "max_vus": 200,
        "queue": { "capacity": 500, "max_wait": "2s" }
      },
      "limits": {
        "max_request_rate": "100/s",
        "max_variables": 64,
        "max_variable_size": "16KiB",
        "max_cookies": 32
      },
      "setup": [
        {
          "request": {
            "name": "load_config",
            "method": "GET",
            "path": "/config",
            "headers": { "Authorization": "Bearer ${global.admin_token}" },
            "extract": { "currency": { "json_path": "$.currency" } }
          }
        }
      ],
      "teardown": [
        {
          "request": {
            "name": "flush_carts",
            "method": "POST",
            "path": "/admin/flush",
            "headers": { "Authorization": "Bearer ${global.admin_token}" }
          }
        }
      ],
      "steps": [
        {
          "request": {
            "name": "add_to_cart",
            "method": "POST",
            "path": "/cart",
            "json": {
              "sku": "ABC-1",
              "quantity": 2,
              "gift": false,
              "note": null,
              "tags": ["sale", "${scenario.currency}"],
              "options": { "express": true, "discount": 0.15 }
            },
            "retry": {
              "attempts": 3,
              "backoff": "250ms",
              "allow_non_idempotent": true
            },
            "expect": {
              "status": 201,
              "json": [
                { "path": "$.items[0].sku", "equals": "ABC-1" },
                { "path": "$.items[0].quantity", "equals": 2 },
                { "path": "$.total", "gt": 0 },
                { "path": "$.currency", "equals": "${scenario.currency}" },
                { "path": "$.message", "contains": "added" },
                { "path": "$.error", "exists": false }
              ]
            },
            "extract": { "cart_id": { "json_path": "$.id" } }
          }
        },
        {
          "request": {
            "name": "apply_coupon",
            "method": "POST",
            "path": "/cart/${cart_id}/coupon",
            "form": { "code": "SAVE10", "currency": "${scenario.currency}" },
            "required": false,
            "extract": { "discount": { "json_path": "$.discount" } }
          }
        },
        {
          "if": {
            "when": {
              "all": [
                { "var": "discount", "exists": true },
                {
                  "any": [
                    { "var": "discount", "gte": 10 },
                    { "var": "scenario.currency", "equals": "USD" }
                  ]
                },
                { "not": { "var": "vu.iteration", "equals": 0 } }
              ]
            },
            "then": [
              {
                "request": {
                  "name": "add_note",
                  "method": "PUT",
                  "path": "/cart/${cart_id}/note",
                  "body": "Discount applied: ${discount}"
                }
              }
            ],
            "else": [{ "wait": "200ms" }]
          }
        }
      ]
    },
    {
      "name": "health",
      "load": {
        "model": "request_rate",
        "vus": 10,
        "start": "0/s",
        "stages": [
          { "to": "100/s", "over": "1m" },
          { "to": "100/s", "over": "5m" }
        ]
      },
      "http": { "timeout": "2s", "tls": { "insecure": true } },
      "steps": [
        {
          "request": {
            "name": "ping",
            "method": "HEAD",
            "url": "${env.STATUS_URL}/ping",
            "expect": { "status": 200 }
          }
        }
      ]
    }
  ]
}
```
