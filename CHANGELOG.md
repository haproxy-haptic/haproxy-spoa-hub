# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.14.1] - 2026-12-17

### Security

- Update quinn-udp to 0.5.16.
- Update block-buffer to 0.12.1.

## [0.14.0] - 2026-12-10

### Added

- `GET /ready` on `metrics_addr` answers `200` only when the hub runs the content currently in the `--config` file with every configured plugin loaded, and `503` with the reason otherwise. A pod whose hub rejected a pushed config, for example one naming a missing plugin library, and kept serving the previous one no longer looks ready.

### Changed

- The metrics listener keeps serving metrics on every path other than `/ready` and `/health`.
- A config file rewritten with the content the hub started from no longer triggers a reload.

## [0.13.1] - 2026-12-08

### Added

- `spoa_frame_receive_delay_seconds` and `spoa_frame_reply_delay_seconds` histograms, labelled by `message`: how long a frame took from HAProxy starting to process its message until the hub read it, and until the hub flushed its ACK. HAProxy's `timeout processing` starts before it has a connection to the hub, so connection setup and queueing in HAProxy count against it while the hub's own latency metrics and frame deadlines start at the read; these show the part the hub never saw. Recorded for messages that carry the new `hub.started_us` argument (`hub.started_us=date(0,us)`), which, like every `hub.*` argument, plugins never see. Measurement only: frame deadlines still count from the read.
- `frame_deadline_ms` on `[[listeners]]`: set it to HAProxy's `timeout processing`, and a NOTIFY frame older than that when it is due to run a plugin is answered with an ACK without actions instead of being evaluated. HAProxy discards a late ACK, so frames that backed up behind a full plugin no longer take plugin time from the frames HAProxy still waits for and make them miss the timeout too. A frame's age counts from when the hub read it off the socket, and a plugin call is cut off at the frame's deadline. `frame_deadline_ms_by_message` sets it per SPOE message, for agents with different processing timeouts that share a listener. Unset or `0` keeps evaluating every frame (#24).
- The `spoa_messages_expired_total` counter, labelled by `message`, counts the messages not evaluated because their frame passed its deadline.

### Changed

- Release builds train profile-guided optimization on SPOE requests for AMD64, ARM64 and ARMv7.
- Update SPOP to 0.14.0. The hub reads NOTIFY names and values from the decoded frame and borrows the parsed HELLO during negotiation.
- Repeated plugin metrics reuse registered Prometheus counters, gauges, and histograms on each worker.
- Single-CPU hubs reuse one blocking worker for serial plugin calls under sustained load. Concurrent and timed-out work retains access to the remaining configured slots.
- Plugin metrics reuse recent owned metric keys and their precomputed hashes on each worker.
- The hub warms one blocking worker at startup. Serial plugin traffic can reuse its engine caches, and Tokio starts additional workers on demand up to the configured ceiling.
- The hub image uses jemalloc for the daemon and its dynamically loaded plugins.
- A standalone plugin can send its reply directly from the worker that completes its call, reducing the time HAProxy waits for the ACK.
- Development and releases moved to GitHub (`https://github.com/haproxy-haptic/haproxy-spoa-hub`); GitLab is a read-only mirror. Release assets are published on GitHub Releases and the container image at `ghcr.io/haproxy-haptic/haproxy-spoa-hub`.
- The connection is held to the `max-frame-size` the handshake settled on (`spop` 0.12). Both directions previously ran at the 1 MiB backstop for the whole connection, so a peer could send frames far above what it announced, and an oversized ACK left the hub as an opaque teardown by HAProxy instead of a local error.

### Removed

- The `spoa_inflight_gate_capacity` metric. `spoa_backpressure_waits_total` and `spoa_backpressure_wait_seconds` now count waits for a plugin slot.

### Fixed

- Frames pipelined behind a frame that waits for a full plugin no longer sit unread in the socket. A connection's read loop stopped reading while a frame waited for a plugin slot, so during a burst the frames behind it aged in the socket while HAProxy's `timeout processing` ran, looked fresh to `frame_deadline_ms` when the hub finally read them, and were evaluated and answered after HAProxy had given up; the hub's own metrics showed them as fast. A frame now waits for its slot in the hub, in arrival order, while the read loop goes on reading, so the deadline counts from about when HAProxy sent the frame and frames past it are answered at once without actions. Up to 256 frames per connection wait; further frames are admitted like any call to a full plugin and answered `overloaded` when its queue is full (#27).
- A burst of frames runs up to each plugin's own concurrency limit. A connection's read loop now reserves a slot of the plugins a NOTIFY frame starts with before it reads the next frame, instead of a permit of a process-wide gate sized to `available_parallelism()` (the node's cores in a container without a CPU limit). A call holds its slot for its wall time, which is several times its CPU time, so that gate filled while the CPU was mostly idle and the plugins had free slots; the burst waited in the socket until HAProxy's processing timeout and those requests got no verdict. Where a plugin's limit was below the core count, the gate let more frames through than the plugin admitted and they were answered `overloaded`. A plugin at its limit, fixed or adaptive, now backpressures HAProxy, for at most the plugin's `queue_timeout_ms` or `timeout_ms`, so a plugin whose calls hang can't stall a connection (#22).
- Adaptive concurrency keeps a plugin's limit while it is application-limited (fewer than half its permits in use), as Netflix's Gradient2 does. Before, a slow call shrank the limit even then, so under light load it fell to about 4 and the next burst got `overloaded` (#20).
- Keep the only plugin worker available for requests on one-CPU deployments while watching configuration or rendering metrics.
- Bound validator connections, buffered request bytes, concurrent requests weighted by input size, and plugin fan-out; timed-out compilations retain their capacity until they finish.

### Security

- Update quinn-proto to 0.11.19 and rand to 0.9.5 for RUSTSEC advisories (#25).
- Update serde_json to 1.0.157 for RUSTSEC-2026-0649 (#33).

## [0.13.0] - 2026-08-16

### Added

- **Plugin logs reach the hub log** (`PLUGIN_API_VERSION` 3→4, plugin-api 0.8.0). A plugin `.so` has its own copy of the `log` crate, so records written with `log::info!` etc. went nowhere — the README's claim that they appeared in the hub output was not true. The vtable gains `set_log_sink`; `define_plugin!` installs `HubLogSink` as the plugin's global logger unconditionally, so a plugin rebuilt against plugin-api 0.8 forwards its records with no source change. The hub re-emits them as `tracing` events: `"target":"plugin"`, `plugin=<[[plugins]] name>`, `log_target=<plugin module path>`, at the record's level; the hub's `log_level` is passed to the plugin as `log::max_level` so records the hub would drop are never formatted. Host access is gated on `api_version >= 4`; older plugins keep loading, their logs stay silent. Two `[[plugins]]` entries loading the same library share one logger and are attributed to the name installed last. A record logged inside `process()` also carries the dispatch span, so it has the same `span.req_id` as the hub's own lines for that request.

### Changed

- A config reload now keeps every plugin whose `library` and `params` are unchanged: the running instance is carried into the new registry (no `create`/`init`, no drain, no `shutdown`), and only plugins that changed, were added, or were removed are loaded or retired. Previously any change to the file — another plugin's block, a hub-level setting — rebuilt every plugin, so a plugin holding a store connection (rate-limit's Valkey client and its circuit breaker) lost it on each reload. Fields other than `library` and `params` (`messages`, `depends_on`, timeouts, concurrency) still take effect on the carried-over instance. The `plugins reloaded` and `previous registry retired` log lines report `carried_over`.

## [0.12.0] - 2026-08-02

### Added

- Validate requests may declare `staged_root`: the directory the request's data files are relative to, as the process that will load them sees it at runtime. Data files are then keyed by that root joined onto their path, so a config referencing `/etc/haproxy/general/crs-*.conf` resolves against a file sent as `general/crs-….conf`.

  Without it a validator cannot bridge the two spellings — the sender identifies files in its own namespace while the config addresses them by their runtime path. Inferring the link by matching on a path suffix was rejected: it resolves a mistyped directory exactly as readily as the correct one, so a config that fails at runtime would validate clean.

  Absent means the paths are already the runtime spelling, which is the previous behaviour. An already-absolute path is never rooted twice.

- Validator mode accepts **data files** alongside hub configs. A request file may carry `kind: "data"`, which the validator never parses; instead it hands every data file in the request to each dispatched plugin's `validate()` as a table of path to content, under the `__staged_files` config key. This is what lets a plugin validate configuration that *references* a file rather than containing it — a coraza `directives` block that includes a WAF ruleset from disk could not be checked before, because the validator runs in the controller pod and has no access to the HAProxy pod's filesystem. The field defaults to `"config"` when absent, so a client written against the original protocol is unaffected.

### Changed

- Default maximum validate-socket frame size raised from 1 MiB to 8 MiB. A request now carries the data files a config references, and those are whole rule sets: the OWASP CRS the coraza plugin embeds (51 files, 713 KB on disk) JSON-encodes to 794 KB, 76% of the old ceiling before an operator adds a single custom rule, with the config sharing the same frame. Must stay in step with HAPTIC's `MaxFrameSize` — each side refuses frames larger than its own limit, so a mismatch fails every request in whichever direction is tighter.

### Security

- The `__staged_files` key is stripped from the operator's `[plugins.params]` before the validator injects its own, unconditionally. A config that set the key itself would otherwise choose the file set its own rules are validated against.

### Notes

- No plugin-API change: the files travel in the existing `PluginContext.config` map as a `ConfigValue::Table`, so `crates/plugin-api` keeps its version, the vtable is unchanged, and no plugin needs rebuilding. A plugin that ignores the key behaves exactly as before. Adding a field to `PluginContext` would have been an ABI break.
- Injection happens after the JSON-Schema check, never into the TOML subtree — `config_schema()` describes operator-facing params, and a schema with `additionalProperties: false` would otherwise reject its own validator.
- Data files are collected before any dispatch, so a config file is checked against every file the request carries regardless of the order they arrived in.

## [0.11.0] - 2026-07-26

### Added

- Correlation id on every SPOE message. HAProxy can supply the id it already uses for a request as an ordinary `req_id` argument (`args req_id=unique-id`), and the hub adopts it — so hub log lines name the same request as HAProxy's access-log record, instead of the hub's synthetic per-frame identity that nothing outside the hub can join on. When the argument is absent, empty, mistyped, or fails validation, the hub substitutes one it generates, so `req_id` is always present and a plugin reads it without a fallback (`message.get_string("req_id")`). Every event emitted while handling a message carries it as `span.req_id`, including the "no plugins registered for message" warning.
- New `spoa_request_id_source_total{source="adopted"|"generated"|"rejected"}` counter. `rejected` is the one worth alerting on: the hub and the access log then name every request differently, and nothing else surfaces that.

### Security

- An adopted `req_id` is validated against `[A-Za-z0-9._:-]{1,128}` and replaced when it fails, so no externally-supplied string reaches a plugin, a log line, or an ACK unvalidated — a newline or quote would otherwise break a log record, and an unbounded value would grow it without limit. The rejected value is never logged. Documented, in the module and the README, that `req_id` is a correlation label and must never be a cache key, map key, or dedup token: it can repeat, so keying on it would let one request's state serve another.

### Notes

- No plugin-API change. `req_id` is a map entry in the existing `SpoeMessage.args`, not a new struct field, so `crates/plugin-api` keeps its version, the plugin vtable is unchanged, and no plugin needs rebuilding. Adding a field to `SpoeMessage` would have been an ABI break.
- Both directions are compatible on their own: an older hub ignores an unrecognised `req_id` argument, and an older SPOE config simply gets hub-generated ids. Only the combination produces matching ids.

## [0.10.0] - 2026-07-24

### Added

- Data-path latency observability metrics that expose previously-dark SPOE segments: `spoa_backpressure_wait_seconds` (histogram — how long a connection read loop blocked on the shared in-flight gate, the one latency segment the gate adds); `spoa_ack_flush_duration_seconds` and `spoa_ack_batch_size` (histograms — the per-connection ACK writer's return-path flush time and how many replies it coalesces per syscall); and, for adaptive-concurrency plugins, `spoa_plugin_adaptive_limit{plugin}` and `spoa_plugin_adaptive_baseline_rtt_seconds{plugin}` (gauges — the Gradient2 controller's current ceiling and its smoothed no-load baseline, so the moving limit is observable rather than only the raw per-call latency).
- Refined the `spoa_message_duration_seconds` and `spoa_plugin_duration_seconds` histogram buckets (and the new latency histograms) with resolution across the 1ms–10ms band. The previous buckets jumped 1ms→5ms→10ms, so per-message and per-plugin latency (which lands at ~1.5ms mean for WAF evaluation) collapsed into a single bucket and every quantile reported as "5ms"; p99 is now resolvable.

## [0.9.0] - 2026-07-24

### Added

- Opt-in adaptive per-plugin concurrency (`[[plugins]] adaptive_concurrency = true`, ADR-0002). A latency-feedback controller (Netflix Gradient2) resizes the plugin's admission semaphore at runtime to track its service time, so `max_concurrency` becomes a ceiling the controller stays under rather than a fixed limit that must be hand-tuned per environment. Off by default; the fixed `max_concurrency` path is unchanged. Tunables (`adaptive_initial`, `adaptive_min_limit`, `adaptive_tolerance`, `adaptive_smoothing`, `adaptive_long_window`) are read from the plugin's `params`.
- `spoa_plugin_duration_seconds{plugin}` histogram: per-plugin service time (the `process()` duration, excluding permit wait). Feeds the adaptive controller and gives a per-plugin latency signal `spoa_message_duration_seconds` (labelled by message) can't.
- Process-wide in-flight backpressure gate: the total NOTIFY frames being processed are bounded to the usable CPU core count (`available_parallelism()`). When the gate is full, connection read loops stop reading so HAProxy is backpressured (the excess queues in HAProxy's buffers) instead of the hub flooding its per-plugin admission queues and shedding 503s under saturation on a capacity-limited box. New metrics: `spoa_inflight_frames`, `spoa_inflight_gate_capacity`, `spoa_backpressure_waits_total`.

### Changed

- The derived `max_blocking_threads` and its validation now size against each plugin's concurrency *ceiling* — the adaptive controller's `max_limit` for adaptive plugins, the fixed resolved concurrency otherwise — so a grown adaptive semaphore never overflows into Tokio's unmetered blocking queue.
- The per-connection read loop processes pipelined NOTIFY frames concurrently instead of serially (read → dispatch → ACK → read next). The hub advertises SPOP `pipelining`, so HAProxy multiplexes many in-flight requests over few connections; the serial loop collapsed effective concurrency to the connection count. ACKs may now be returned out of order on the same connection — each carries its stream/frame id, so HAProxy matches them to the right request.
- Dispatch hot path allocates less per frame under load: the request message (headers/URI/body) is copied once at the FFI boundary and shared with each plugin's blocking task by reference-count (was deep-copied once per plugin group), and per-plugin and per-message metric handles are resolved once at registry-build time (was re-hashed with a freshly-allocated label on every emission). Removes per-request allocator and metric-registry pressure that was the dominant avoidable overhead under saturation.

## [0.8.0] - 2026-07-18

### Added

- Per-plugin `max_concurrency`, `max_queue`, and `queue_timeout_ms` admission controls plus a derived or explicit `max_blocking_threads` process cap. Excess work now returns a host-owned `<plugin>.__status=overloaded` variable instead of entering Tokio's unbounded blocking queue; timeout, error, and dependency-driven `skipped` outcomes are likewise explicit. Failed or skipped dependencies cascade `skipped` to transitive dependents. Timed-out blocking calls retain their permit until they actually finish.
- Prometheus overload, queue-timeout, queued, and actual in-flight plugin metrics.
- Request-triggerable plugin overload, timeout, and error events stay at debug log level; bounded-cardinality metrics provide the production signal without log-amplification exposure.
- Explicit blocking-pool caps below the sum of admitted plugin concurrency are rejected instead of silently reintroducing Tokio's unmetered internal queue.

### Fixed

- `define_plugin!` now captures method receiver identifiers, allowing plugin bodies to use instance state through `self`. This removes the need for process-global state that could leak configuration across hot-reload generations. The source-only macro change ships as plugin API 0.7.1 and does not change the vtable ABI.

## [0.7.4] - 2026-07-16

### Fixed

- **Removing a plugin during config reload could crash the hub during `dlclose` (SIGSEGV / exit 139).** The hub now retains one shared-library mapping per canonical plugin path until process exit while still running each retired instance's `shutdown` and `destroy` hooks. A plugin host cannot prove arbitrary library termination routines are safe: Coraza embeds the Go runtime, and removing its last configured generation reliably unmapped live runtime code immediately after the hub logged a successful registry retirement. Process-lifetime mappings also protect plugin statics, TLS destructors, and background callbacks from executing against unloaded code. Replacing plugin binaries requires a hub restart; configuration and instance state remain hot-reloadable.

## [0.7.3] - 2026-07-05

### Fixed

- **In-flight SPOE dispatches lost around a config reload (haptic race B / haptic issue #47).** `apply_reload` drained and retired the old registry immediately after the `arc_swap`, while NOTIFY frames that had loaded the pre-swap snapshot were still dispatching. `drain_all` therefore ran *before* those dispatches had enqueued their fire-and-forget background work (the mirror plugin's `runtime.spawn`'d HTTP request), observed nothing in flight, and the work silently died when the old plugin generation dropped — observed as ~50% mirror-rate flakiness on haptic's gateway-conformance shards, depending on which side of a reload each NOTIFY burst landed. The reload sequence is now **swap → quiesce → drain → shutdown** (`registry::swap_and_retire`): the atomic swap routes new frames to the new registry, the hub then waits for every dispatch still holding the old snapshot to finish (tracked via the snapshot `Arc`'s strong count; dispatch duration is bounded by the per-plugin timeouts), *then* drains plugins' background work, then shuts the old set down. The quiesce and drain phases share the existing `reload_drain_timeout_ms` budget; `0` still opts out of both (legacy swap → shutdown).
- **NOTIFY messages with no registered plugin were dropped silently** (DEBUG log, empty ACK, no metric). When a reload shrinks the `messages` list while HAProxy's previous configuration generation keeps firing a removed message (`send-spoe-group` from an upstream controller's transient render — the post-swap side of race B), every such NOTIFY vanished without a trace. SPOP has no message-level error frame, so the drop can't be signalled in-protocol; it is now loud: WARN log plus the new `spoa_messages_unhandled_total{message}` counter.

### Added

- `registry::swap_and_retire(shared, new_registry, budget) -> RetireReport` — the swap → quiesce → drain → shutdown pipeline as a library function (what `apply_reload` now calls), with per-phase results for metrics and logging.
- `spoa_hub_config_reload_quiesce_forced_total` counter: reloads where in-flight dispatches still held the pre-swap registry snapshot when the drain budget expired (the old set was retired anyway; their fire-and-forget follow-up work may be lost).
- `spoa_messages_unhandled_total{message}` counter: NOTIFY messages no plugin in the current configuration is registered for.
- `examples/drainable` now also models the *loss* mode of fire-and-forget plugins: pending background jobs are cancelled when the plugin instance drops (mirror's runtime dying with the plugin state), with `dispatch_ms` / `start_file` / `complete_file` message args so tests can interleave a reload with an in-flight dispatch deterministically. New `crates/hub/tests/test_reload_quiesce.rs` integration test covers the quiesce ordering end-to-end over a real SPOP connection plus the unhandled-NOTIFY loudness guarantee.

## [0.7.2] - 2026-06-01

### Fixed

- **Use-after-free on config reload (SIGSEGV / exit 139).** Under a reload-storm the hub could crash with a backtrace whose fault frame is the hub's own `record_metric`, reached from a plugin's metric `emit`. Root cause: a dangling `MetricCtx` pointer. A plugin keeps its `MetricRecorder` in a `.so`-resident `static` that survives reloads (libloading keeps the image mapped), but the hub allocated a per-plugin-generation `Box<MetricCtx>` and freed it in `Plugin::Drop`. When an old generation dropped, its still-resident recorder slot — or an in-flight `process()` kept alive past the dispatch timeout by the non-cancellable `spawn_blocking` — could hand the freed ctx back to `record_metric`, dereferencing freed memory. The hub now interns `MetricCtx` by plugin name and leaks it for the process lifetime (`plugin_metrics::intern_metric_ctx`), so every generation of the same-named plugin shares one stable, never-freed pointer and the recorder slot can never dangle — independent of the plugin's own recorder implementation. This is the same UAF class as the v0.6.1 `MetricRecorder::install` REPLACE fix, now closed on the hub side so it also holds for a plugin still carrying install-once recorder behaviour. Closes #4. (The eager `shutdown_all()` on reload is *not* implicated — the `define_plugin!` macro's `shutdown` thunk is a no-op — and the per-connection dispatch path is refcount-sound: `destroy`/`dlclose` are gated by the `Arc<Plugin>` strong count held by the connection snapshot and the `spawn_blocking` clone.)
- **Intermittent missing fatal-signal backtrace.** The v0.7.1 handler sometimes wrote nothing ("container exits 139, no backtrace"). glibc's `backtrace()` lazily `dlopen`s the unwinder `libgcc_s.so.1` on its first call, and `dlopen` is not async-signal-safe — when the first-ever `backtrace()` is the in-signal one on a thread already holding the malloc lock (likely for a heap use-after-free) it can deadlock and emit nothing. `install()` now primes `libgcc_s` + the symbolizer once while single-threaded, so every in-signal call is a pure lock-free stack walk, and an `IN_HANDLER` atomic re-entry guard prevents concurrent worker-thread faults from interleaving their `backtrace_symbols_fd` output. A self-fork integration test now crashes a spawned thread, mirroring the real crash site (the tokio blocking pool).

## [0.7.1] - 2026-05-28

### Added

- Fatal-signal backtrace handler. Installs an async-signal-safe `sigaction` for SIGSEGV / SIGBUS / SIGILL / SIGFPE / SIGABRT that writes a raw backtrace (via `libc::backtrace` + `backtrace_symbols_fd`) to stderr before re-raising the signal with the default disposition. Exit code stays `128 + signo` and any configured core-dump still lands. Closes the diagnostic gap when a plugin (or the hub itself) crashes under reload churn: the haptic e2e [3.3] shard on pipeline 2559668798 hit container exit code 139 with zero Rust panic / stack in the logs — by the time the operator inspects, all evidence is gone. The handler is signal-safe (no allocation, no formatted printing, no lock-bearing calls), so it can fire from a thread that was holding the malloc lock at the moment of the SIGSEGV without deadlocking.

## [0.7.0] - 2026-05-24

### Added

- **Drain phase on config reload** (`PLUGIN_API_VERSION` 2→3). The reload sequence is now `swap → drain → shutdown` rather than `swap → shutdown`. Plugins with fire-and-forget background work (mirror's `runtime.spawn`'d HTTP dispatches; otel's batched exporter queue) can opt into a `drain(timeout_ms) -> bool` override on the new vtable field to block until their in-flight tasks complete before the hub tears them down. Plugins that complete all work inside `process()` (coraza, external-auth, sso-auth, fingerprinting, maxmind) get the macro's default `drain` thunk which returns `true` immediately — no in-flight state, nothing to wait for. Closes the underlying "reload must drain in-flight requests before swapping" concern from #3 (the v0.6.2 content-dedup workaround covered ~99% of production triggers but legitimate config changes during traffic still tore down in-flight work).
- New `drain` field on `PluginVTable` (v3 baseline). Host access gated on `api_version >= PLUGIN_API_VERSION_V3`; the `read_drain` accessor returns `None` for v1/v2 plugins, callers treat that as "drained immediately" — correct because those plugins predate fire-and-forget dispatch in this project. Append-only ABI evolution preserved: v3 plugins keep loading on v0.6.x and v0.5.x hubs (those hubs ignore the new field, no behavioural change for them), and v1/v2 plugins keep loading on v0.7.0 hubs (skip the drain wait — same outcome as today).
- `PluginRegistry::drain_all(timeout: Duration) -> Vec<(String, bool)>` shares a single wall-clock budget across the loaded plugins and returns one clean/forced result per plugin. Same function `apply_reload` calls between the registry swap and `shutdown_all`.
- `[hub] reload_drain_timeout_ms` config field (optional). `None` (the default) derives the budget from `max(plugin.timeout_ms) * 1.5`, clamped to `[1000ms, 30_000ms]`. Set to `0` to opt out of draining entirely (legacy `swap → shutdown` behaviour, not recommended).
- `spoa_hub_config_reload_drain_duration_seconds` histogram and `spoa_hub_config_reload_drain_forced_total{plugin}` counter give operators a direct view of whether reloads are quiescing cleanly or hitting the timeout. The forced counter is labelled by plugin so the offending one is identifiable; a growing counter on a specific plugin during heavy traffic is the signal that operators need to raise the drain timeout or investigate that plugin's upstream.
- New `examples/drainable` test plugin and `crates/hub/tests/test_drain.rs` integration test exercise the drain machinery against a real `.so`: three sequenced scenarios cover the quiescent registry (no wait), in-flight work (drain blocks then returns clean), and long-running work (drain times out, returns forced).

### Changed

- `PLUGIN_API_VERSION` constant is now `3` (was `2`). Plugins built against this crate report `api_version = 3` and are loaded with full drain semantics on v0.7.0 hubs.
- `reload_plugins` and `reload_plugins_from_bytes` now return `(HubConfig, PluginRegistry)` so `apply_reload` has the parsed config available to derive the drain timeout per the new field's clamp rules. Public surface change at the `pub(crate)` level only — no impact on plugin authors.

### Notes for plugin authors

Plugins that spawn background work in `process()` and complete it asynchronously SHOULD override `drain` in their `define_plugin!` block to wait on their in-flight counter (or equivalent quiescence signal) up to the supplied `timeout_ms`. See `examples/drainable/src/lib.rs` for the canonical shape; the production mirror plugin's v0.4.0 release uses the same pattern against its `client.in_flight()` accessor.

## [0.6.2] - 2026-05-24

### Fixed

- Config-reload path now skips when the file content is byte-identical to the last successfully-loaded version. The previous behaviour ran a full `reload_plugins → arc_swap → shutdown_all` cycle on every file-watch event, including no-op rewrites where an upstream controller atomically renames the same content over the existing file. Reload mid-dispatch tears down in-flight plugin state — fire-and-forget dispatchers (the mirror plugin's `state.runtime.spawn` HTTP requests) lose their background tokio tasks, surfacing as gateway-API conformance `HTTPRouteRequestMultipleMirrors` timing out waiting for the mirror log to land. Reproduced against haptic's gateway-conformance suite: spoa-hub log showed `"configuration loaded"` mid-test (10:48:15.713) between request dispatch (10:48:14.27) and the test's mirror-log poll. Skipping byte-identical reloads avoids the teardown for the common no-op-rewrite case. (Note: this is the workaround. The fundamental "reload must drain in-flight requests before swapping" is a separate, deeper fix that should land independently.)

### Added

- `spoa_hub_config_reload_skipped_total` counter exposes the dedup decision so operators can quantify how many of their reload triggers were no-op rewrites. A growing counter with low (or zero) success/failure activity is a signal that the upstream writer is doing unnecessary work.

## [0.6.1] - 2026-05-23

### Fixed

- `MetricRecorder::install()` now REPLACES the recorder on every call instead of being silently no-op on the second-and-later invocations. The previous `OnceLock`-based behaviour caused a use-after-free on plugin reload: plugins declare `pub(crate) static METRICS: MetricRecorder = MetricRecorder::new();`, which lives in the .so's BSS and survives reload because the hub keeps the library mapped via libloading refcount. The NEW plugin's `set_metric_recorder` thunk called `install(NEW_ctx)`, but `OnceLock::set` returned `Err` (already initialised), the NEW ctx was dropped on the floor, and the static `METRICS` kept pointing at the OLD ctx. When the hub later dropped the OLD plugin's `Box<MetricCtx>` (after the OLD plugin's last in-flight `process()` retired), the next metric emission anywhere in the .so dereferenced freed memory → SIGSEGV (exit 139), tearing down every in-flight SPOP connection and every queued NOTIFY. Reproduced against haptic's gateway-conformance suite, which writes the hub's general-storage directory in rapid bursts (`reconciliationDebounceInterval=10ms`) and pushes the hub through dozens of plugin reloads per conformance shard. Storage switched to `RwLock<Option<RecorderInner>>` so install actually swaps and emit holds a read guard across the FFI callback. Regression tests: `metrics::tests::install_replaces_previous_recorder` pins the new contract; `install_during_concurrent_emit_does_not_tear` stresses the lock against 10k concurrent emissions and 1k concurrent installs.

### Added

- `tests/abi-matrix-versions.toml` is now populated with every published plugin .so the workspace cares about (5 plugins × 12 versions: every `mirror` v0.1.0 → v0.3.0, every `external-auth` / `fingerprinting` / `maxmind` / `otel` v1-baseline → v2-consumer release). The `abi_matrix` test downloads each .so from the GitLab Generic Package Registry, loads it against the current hub binary, and asserts (a) `dlopen` succeeds, (b) `api_version()` matches the toml's declared value, (c) v1-baseline accessors (name / plugin_version) work, (d) drop runs cleanly. Catches accidental field reorder or removal in `PluginVTable`, missed `PLUGIN_API_VERSION` bumps after appending a field, and `abi_stable` layout drift — exactly the failure modes the hand-rolled vtable migration was designed against. `coraza` and `sso-auth` are deferred (Go-FFI signal-handler init aborts in the test harness for coraza; sso-auth needs `libxmlsec1` + `libxml2` which the vanilla `rust:bookworm` test image doesn't ship); both have re-enable conditions documented inline.
- `abi_matrix` test now prints a breadcrumb line (`↓ loading <plugin>@<ver> from <path>`) before each load attempt. The summary report only flushes at the end, so without this trail a SIGSEGV or abort in one plugin's init left the operator with no visible indication of which plugin caused it.

## [0.6.0] - 2026-05-15

### Added

- **Plugin metrics** (`PLUGIN_API_VERSION` 1→2). Plugins can now emit Prometheus counters, gauges, and histograms through the hub's existing `/metrics` endpoint, alongside the hub's own `spoa_*` and `spoa_hub_*` metrics. Each metric is namespaced as `plugin_<plugin>_<metric>` so operators can tell which plugin produced which sample at a glance.
- New `set_metric_recorder` vtable entry (v2 baseline). The hub allocates a per-plugin `MetricCtx` carrying the plugin's name and installs a function pointer to its own dispatcher; the plugin invokes `record_metric(ctx, name, labels, value, kind)` for every event. The dispatcher routes into the `metrics` crate macros (`counter!` / `gauge!` / `histogram!`) which the existing Prometheus exporter already serves.
- Plugin-side helper `MetricRecorder` in `haproxy-spoa-hub-plugin-api`. Plugins declare a `static METRICS: MetricRecorder = MetricRecorder::new();` and reference it from the `define_plugin!` block via an optional `metrics_static = METRICS;` arm. Anywhere in the plugin's code, `METRICS.counter("dispatches_total", &[("kind", "ok")], 1)`, `METRICS.gauge(...)`, and `METRICS.histogram(...)` emit through the hub. The macro emits a no-op `set_metric_recorder` thunk when the `metrics_static` arm is omitted, so plugins that don't want metrics build unchanged. (The static-not-`self.field` design works around a Rust macro hygiene limitation where `$body:block` substitution can't bind `self` from the synthesised inherent method; every existing plugin in the repo already uses a static for the same reason.)
- New `examples/metrics-noop` example plugin that opts into the metrics path: declares the static recorder, emits one counter / one gauge / one histogram per `process()`, and serves as the canonical reference for plugin authors. Loaded by the new `plugin_metrics_e2e` integration test to verify the dispatcher end-to-end.

### ABI compatibility

- v1 plugins continue to load unchanged on the v2 hub. The hub gates `set_metric_recorder` access on `api_version >= 2` (new `PluginVTable::read_set_metric_recorder` accessor) and silently skips installation for v1 plugins — they never had the field in their allocation, and reading past the v1 baseline would be UB. Same fix-direction guarantee in reverse: a v2 plugin loaded by a hypothetical v1 hub keeps working because the v1 hub doesn't know to read the new field.
- The hand-rolled vtable's append-only evolution discipline (see `crates/plugin-api/src/vtable.rs` doc) gets its first real exercise here; future versions add fields below the v2 marker and follow the same gating pattern.

### Lifetime contract for plugin authors

- The recorder callback and its `ctx` pointer remain valid from the hub's `set_metric_recorder` call until that plugin's `destroy` returns. Plugins MUST NOT call the recorder after returning from `destroy`. The hub guarantees the `MetricCtx` box is freed AFTER `destroy` (Rust field drop order in `Plugin`), so the recorder ctx pointer never dangles while the plugin can observe it.

## [0.5.3] - 2026-05-05

### Changed

- The validator orchestrator now dispatches each request's `[[plugins]]` entries to their plugins **in parallel** via `std::thread::scope` instead of looping serially. Total wall-clock per validate request is now `max` of per-plugin times rather than `sum`. Matters most for configs carrying multiple plugins with non-trivial `validate()` overrides — e.g. coraza compiles operator-supplied SecLang via FFI into Coraza's Go-side parser; previously each plugin paid for the previous plugin's compile latency on top of its own. Diagnostic ordering is unchanged: per-plugin diagnostics are still emitted in input-array order. Plugin thread-safety contract (`Plugin: Send + Sync`, concurrent `&self` calls) is unchanged from the existing concurrent-connection case where multiple connection tasks already call the same plugin instance in parallel. New regression test `parallel_dispatch_within_request_runs_concurrently` pins the contract by injecting a 100ms sleep into two `[[plugins]]` entries and asserting wall-clock < 170ms (serial would be ~200ms+).

## [0.5.2] - 2026-05-05

### Added

- The `--validate-socket` orchestrator now schema-checks every plugin's `params` subtree against the plugin's own `config_schema()` BEFORE dispatching to `plugin.validate()`, mirroring the load-time path (`plugin_loader::load_plugin` already did this). Schema errors short-circuit and surface as `WireDiagnostic`s without ever calling the plugin's `validate()` body. Plugin authors writing `validate()` overrides can therefore rely on the `PluginContext` being structurally valid and limit themselves to *semantic* validation (e.g. compiling SecLang directives via Coraza). See the new contract section in the `define_plugin!` macro docstring (`crates/plugin-api/src/lib.rs`). Closes the gap that let the coraza plugin's `applications`-as-array-vs-table schema drift in v0.4.0 / v0.4.1 sneak past admission-time validation: the validator-socket path was reading raw `PluginContext` while the runtime parser disagreed about the schema shape, and there was no central enforcement.

### Changed

- `plugin_loader::collect_schema_errors` is the new shared helper for plugin schema validation. The pre-existing `validate_config_schema` (load-time) is now a thin wrapper around it; the orchestrator (validator-socket path) calls it directly. This is the canonical place for any future schema-related changes — keep it that way; do NOT add ad-hoc structural checks back into individual plugins.

## [0.5.1] - 2026-05-05

### Fixed

- Validator orchestrator now accepts the canonical `[[plugins]]` array-of-tables schema (same shape `HubConfig` deserialises at runtime startup), and only that shape. The previous code path called `as_table()` on `plugins`, which returns `None` when `plugins` is an array, causing the dispatcher to silently return zero diagnostics. Downstream HAPTIC's webhook accepted Ingresses carrying invalid `nginx.ingress.kubernetes.io/modsecurity-snippet` SecRules because the coraza plugin's `validate()` was never called. The whole point of `validate()` is to catch that at admission time.

### Changed

- **BREAKING (validator-mode TOML schema)**: dropped support for the flat `[plugins.params.<name>]` schema in validator-mode requests. The validator now only walks `[[plugins]]` arrays, matching what `HubConfig` parses at runtime startup. The legacy shape was unique to the original validate-socket spec and never matched the runtime hub config — keeping it would have meant validator-mode TOMLs that cannot be loaded by the runtime hub, defeating the point of validating with the same plugin set. Callers sending the legacy shape now receive a structured schema-shape error diagnostic. JSON wire protocol (`PROTOCOL_VERSION`) is unchanged; this only affects the TOML *content* shape inside `RequestFile`.

## [0.5.0] - 2026-05-04

### Changed

- **BREAKING (one-time ABI migration)**: `haproxy-spoa-hub-plugin-api` v0.5.0 replaces `abi_stable`'s `#[sabi_trait] SpoePlugin` + `PluginMod` prefix-type + `RootModule` machinery with a hand-rolled `#[repr(C)] PluginVTable` struct. Plugin source code is largely unchanged — `define_plugin!` keeps the same trait-impl-style block — but every existing plugin `.so` must be rebuilt against plugin-api 0.5.0+ to load on the new hub. The new model unblocks host-grows ABI compat: from 0.5.0 onward, adding a method to plugin-api keeps existing plugin `.so` files loadable. See `docs/adr/0001-abi-evolution.md` for design rationale and `docs/abi-evolution.md` for the contributor reference. Plugin authors: drop the direct `abi_stable = "0.11"` dependency from your `Cargo.toml`; it's no longer required (the macro routes through this crate's re-exports).
- **BREAKING for plugin authors**: `name()` and `version()` in the `define_plugin!` block must now return `&'static str`. In practice this means string literals (`"my-plugin"`) or `env!("CARGO_PKG_VERSION")`. Plugins that previously returned `&str` borrowed from instance fields (e.g. `&self.name_field`) need to either store the string as a `&'static str` (via `Box::leak(...)` at construction time) or convert it at compile time. The constraint comes from the FFI thunk's signature — `extern "C" fn` cannot carry the `&self` lifetime. None of the in-tree examples needed adjustment; check your own plugins.
- **Panic safety hardened**: every FFI thunk the macro emits — `create`, `init`, `process`, `name`, `version`, `config_schema`, `validate`, `shutdown`, `destroy` — is now wrapped in `std::panic::catch_unwind`. Previously only `process` was wrapped. A panic in any other plugin method would have aborted the entire hub (Rust treats unwinding through `extern "C"` as abort). This was especially exposed in `--validate-socket` mode, where the hub must survive a buggy plugin's `validate()` and return a structured diagnostic instead of crashing. Each thunk has a documented fallback for the catch case; see `crates/plugin-api/CLAUDE.md` for the table.
- `abi_stable` pinned to exact version `=0.11.3` in plugin-api and hub crates. `RString` / `RVec` / `RHashMap` layouts are now part of the FFI contract since the load-time check no longer runs on them; bumping the pin is a coordinated rollout.

### Added

- `crates/hub/src/plugin.rs::Plugin`: new loaded-plugin handle that owns the dlopened library, the vtable pointer, and the opaque state pointer. All FFI calls into plugins go through this struct's accessors so version-gating for future fields lives in one place.
- `docs/adr/0001-abi-evolution.md` and `docs/abi-evolution.md`: design rationale and contributor reference for the hand-rolled vtable model. Worked example for adding a new method without breaking old plugins.
- `crates/hub/tests/abi_matrix.rs`: regression test that loads every published plugin version against the current hub. Catches accidental field reorders, missed version bumps, and `abi_stable` layout drift.

### Removed

- `SpoePlugin` trait, `SpoePlugin_TO`, `PluginBox`, `PluginMod`, `PluginMod_Ref`, `RootModule for PluginMod_Ref`, `package_version_strings!()`, `declare_root_module_statics!()`, `abi_stable::library::lib_header_from_path` — replaced by the hand-rolled vtable. Plugin source code is unaffected; the macro's emitted FFI surface is what changed.
- `crates/plugin-api/tests/test_panic_safety.rs` — exercised the old `SpoePlugin` trait directly. Panic safety is now structurally enforced by `define_plugin!`'s `catch_unwind` wrapper around `process` and is the matrix test's responsibility to keep regression-testing.

## [0.4.0] - 2026-05-03

### Changed

- `--validate-socket` server now serves persistent keep-alive connections instead of closing after every request-response cycle. Each accepted connection loops on read-frame / dispatch / write-response until the client closes, the connection goes idle past the idle timeout (default 60s), shutdown is signalled, or a transport-level error poisons the byte stream. Application-level errors (malformed JSON, validation timeout) keep the connection open; only framing failures close it. Multiple connections from the same client run in parallel (one tokio task per accepted connection); within a single connection, requests are sequential pipelined per the HAPTIC-owned wire-protocol contract. Validation work now runs on tokio's blocking pool via `spawn_blocking` so a slow Coraza WAF init can't pin one of the small number of async I/O worker threads.
- The `specs/004-validate-mode/contracts/validate-socket-protocol.md` document is now a one-line pointer to the authoritative HAPTIC-owned wire-protocol spec at `haproxy-template-ic docs/development/validator-protocol.md`. The protocol's evolution rules, request/response schema, and connection-lifecycle semantics are decided in HAPTIC; this hub's `--validate-socket` server conforms.

## [0.3.0] - 2026-05-03

### Added

- `haproxy-spoa-hub-plugin-api` v0.3.0: `Diagnostic` and
  `DiagnosticSeverity` types in the public API for plugin-validation
  reporting, and a new `validate(&self, &PluginContext) -> RVec<Diagnostic>`
  trait method on `SpoePlugin` with a default empty-vec impl. Plugins
  that override the method surface line/column-precise diagnostics in
  the production hub's startup logs (and, once the `--validate-socket`
  mode lands, in admission webhook responses via HAPTIC's pluggable-
  validator integration). The `define_plugin!` macro accepts an
  optional `validate(&self, _: &PluginContext) -> Vec<Diagnostic>` body
  alongside the existing optional `config_schema`. See
  `specs/004-validate-mode/` for the full design.
- New `--validate-socket <path>` CLI flag puts the hub in validator-
  sidecar mode: binds a unix socket at the given path, accepts
  length-prefixed JSON requests carrying TOML config files, dispatches
  each `[plugins.params.<name>]` subtree to the matching plugin's
  `validate()` (without calling `init()`), and returns aggregated
  diagnostics. The SPOE listener is suppressed in this mode. Drives
  HAPTIC's pluggable-validator feature so broken plugin configs get
  rejected at admission time with line/column-precise feedback. Wire
  protocol documented in `specs/004-validate-mode/contracts/`.
- Production-mode hub startup now calls each plugin's `validate()`
  before its `init()`. Plugins that override `validate` get sharper
  startup errors (line and column where the plugin's parser supports
  it); plugins that don't override see no behaviour change.

### Changed

- `define_plugin!` macro restructured from two arms into a single arm
  with `$()?` matchers for both optional methods. Existing plugin code
  using the macro continues to work without changes — the macro accepts
  the same input it did before.

## [0.2.2] - 2026-04-28

### Fixed

- Release artifact-staging, blob-signing, and Generic Package Registry
  upload scripts now run on POSIX `/bin/sh` (Alpine `ash`) instead of
  requiring `bash`. The v0.2.1 tag pipeline failed at `sign-blobs` because
  the alpine signer image has no bash; the binary release artifacts were
  not published. Container image signing and SBOM attestation succeeded
  on v0.2.1 — only the binary publish path was affected.

## [0.2.1] - 2026-04-28

### Added

- Release artifacts (hub binary and example plugin `.so` files) published to
  the GitLab Generic Package Registry under
  `packages/generic/spoa-hub/<tag>/` with stable URLs
- Per-file `<artifact>.sha256` sidecars and a combined `SHA256SUMS` for
  batch verification with `sha256sum -c SHA256SUMS`
- Cosign keyless signatures (`<artifact>.cosign.bundle`) for every release
  artifact, signed via the GitLab OIDC id token (Sigstore Fulcio + Rekor)
- Cosign signature on the published multi-arch container image (signed by
  digest, never by mutable tag)
- CycloneDX SBOM attestation on the container image, generated with syft
  and signed via the same keyless flow
- `make verify-release VERSION=vX.Y.Z` target plus `scripts/verify-release.sh`
  for end-to-end consumer verification (downloads `SHA256SUMS`, checks all
  hashes, runs `cosign verify-blob` against the project's tag identity)
- Unsigned SLSA v0.2 provenance metadata emitted next to build artifacts
  via `RUNNER_GENERATE_ARTIFACTS_METADATA` (free SLSA-L1)

### Changed

- Release builds now use `cargo auditable build --release`, embedding a
  compressed `Cargo.lock`-equivalent in every binary so SBOM tools can
  enumerate Rust dependencies without source access

## [0.2.0] - 2026-04-12

### Added

- Plugin API convenience helpers: `SpoeMessage::get()`, `get_string()`,
  `get_int()`, `get_bool()`, `get_ipv4()`, `get_ipv6()`, `get_binary()`
  for O(1) typed argument lookup
- `TxnVariable::transaction()`, `session()`, `new()` scope-specific
  constructors
- `ProcessingResult::empty()`, `single()`, `from_vars()` result constructors
- `PluginContext::get_config()` for config key lookup accepting `&str`
- Re-exports of `RString`, `RVec`, `RHashMap`, `Tuple2` from the plugin
  API crate

### Changed

- Plugin API crate bumped to 0.2.0 (fully backward compatible with 0.1.0
  plugins)
- Updated example plugins to use the new convenience helpers

### Fixed

- README "Writing a Plugin" section now matches the actual current API

## [0.1.1] - 2026-04-08

### Changed

- Release builds now use LTO and single codegen unit for 6-30% better
  performance on type conversion and dispatch hot paths

## [0.1.0] - 2026-04-08

### Added

- Core SPOA hub binary with plugin dispatch architecture
- Plugin API crate (`haproxy-spoa-hub-plugin-api`) for building
  plugins as independently compiled shared libraries
- `define_plugin!` macro with automatic panic safety via
  `catch_unwind`
- SPOP protocol support (HAPROXY-HELLO, NOTIFY/ACK, DISCONNECT)
  via the `spop` crate
- Unix domain socket and TCP listener support
- Parallel plugin execution for independent plugins
- Plugin dependency declarations with topological execution ordering
- Per-plugin configurable timeouts with partial result return
- Automatic variable namespace prefixing (`<plugin>.<varname>`)
- TOML configuration with startup validation
- Structured JSON logging to stderr via `tracing`
- Prometheus metrics endpoint (`/metrics`) with per-plugin latency
  histograms
- ABI version checking at plugin load time via `abi_stable`
- Example plugins: noop, echo, delay
- Graceful shutdown on SIGTERM/SIGINT
- Per-request plugin skip via `hub.skip_plugins` SPOE message arg:
  HAProxy can skip specific plugins using ACLs, with zero processing
  overhead for skipped plugins. Transitive dependents are automatically
  cascaded.
- `hub.`-prefixed control arg namespace: all `hub.*` args are consumed
  by the hub and stripped from messages before plugins see them,
  providing a clean extensibility mechanism for future hub features
- `spoa_plugin_skips_total` Prometheus counter with `plugin` label
- Nested plugin configuration: `[plugins.params]` now supports all
  native TOML value types (integers, floats, booleans, arrays, nested
  tables) in addition to strings
- `ConfigValue` type in the plugin API for accessing typed configuration
  values with `as_str()`, `as_integer()`, `as_float()`, `as_bool()`,
  `as_array()`, and `as_table()` accessor methods
- Optional JSON Schema validation for plugin configuration: plugins can
  declare a schema via `config_schema()` and the hub validates config
  at startup before calling `init()`
- `define_plugin!` macro now accepts an optional `fn config_schema()`
  block for declaring a JSON Schema
- Forward-compatible `__Other` catch-all variants on `ConfigValue`,
  `SpoeValue`, and `VarScope` enums — new variants can now be added
  in minor versions without breaking existing plugins
