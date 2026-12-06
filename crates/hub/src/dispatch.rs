use std::{
    collections::HashSet,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
    time::{Duration, Instant},
};

use abi_stable::std_types::{RHashMap, RString, Tuple2};
use haproxy_spoa_hub_plugin_api::{ProcessingResult, SpoeMessage, SpoeValue, VarScope};
use smallvec::SmallVec;
use spop::{
    actions::VarScope as SpopVarScope,
    types::{TypedData, TypedDataRef},
};

use crate::{
    frame_admission::FrameAdmission,
    metrics::PluginMetrics,
    registry::{ExecutionPlan, PluginAdmission, PluginRegistry},
};

type PluginResult = Result<ProcessingResult, abi_stable::std_types::RBoxError>;

enum PluginCallResult {
    Completed(PluginResult),
    TaskError(String),
    Timeout,
    /// The frame passed its deadline before or during the call.
    Expired,
}

/// Alias for the extra-args map threaded through the dispatch pipeline.
type ArgMap = RHashMap<RString, SpoeValue>;

const HUB_STATUS_VARIABLE: &str = "__status";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginStatus {
    Ok,
    Error,
    Timeout,
    Overloaded,
    Skipped,
    /// `HAProxy` stopped waiting for the frame. Never reaches an ACK: the frame
    /// is answered without actions.
    Expired,
}

impl PluginStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Overloaded => "overloaded",
            Self::Skipped => "skipped",
            Self::Expired => "expired",
        }
    }
}

struct PluginOutcome {
    name: String,
    status: PluginStatus,
    result: Option<ProcessingResult>,
}

/// Prefix for hub control args. Args with this prefix are consumed by
/// the hub and stripped from the message before plugins see them.
const HUB_ARG_PREFIX: &str = "hub.";

/// Convert a spop `TypedData` value to our FFI-safe `SpoeValue`.
#[must_use]
pub fn typed_data_to_spoe_value<'a>(td: impl Into<TypedDataRef<'a>>) -> SpoeValue {
    match td.into() {
        TypedDataRef::Null => SpoeValue::Null,
        TypedDataRef::Bool(b) => SpoeValue::Bool(b),
        TypedDataRef::Int32(v) => SpoeValue::Int32(v),
        TypedDataRef::UInt32(v) => SpoeValue::Uint32(v),
        TypedDataRef::Int64(v) => SpoeValue::Int64(v),
        TypedDataRef::UInt64(v) => SpoeValue::Uint64(v),
        TypedDataRef::IPv4(addr) => SpoeValue::Ipv4(addr.octets()),
        TypedDataRef::IPv6(addr) => SpoeValue::Ipv6(addr.octets()),
        TypedDataRef::String(s) => SpoeValue::String(s.into()),
        TypedDataRef::Binary(b) => SpoeValue::Binary(b.into()),
    }
}

/// Convert our `VarScope` to spop's `VarScope`.
#[must_use]
pub fn var_scope_to_spop(scope: VarScope) -> SpopVarScope {
    match scope {
        VarScope::Process => SpopVarScope::Process,
        VarScope::Session => SpopVarScope::Session,
        VarScope::Transaction => SpopVarScope::Transaction,
        VarScope::Request => SpopVarScope::Request,
        VarScope::Response => SpopVarScope::Response,
        // Unknown scope — default to Transaction as the safest option
        #[allow(clippy::match_same_arms)]
        VarScope::__Other(_) => SpopVarScope::Transaction,
    }
}

/// Convert a `SpoeValue` to a spop `TypedData` for ACK building.
///
/// Consumes the value to move String and Binary contents without cloning.
#[must_use]
pub fn spoe_value_into_typed_data(val: SpoeValue) -> TypedData {
    match val {
        SpoeValue::Null => TypedData::Null,
        SpoeValue::Bool(b) => TypedData::Bool(b),
        SpoeValue::Int32(v) => TypedData::Int32(v),
        SpoeValue::Uint32(v) => TypedData::UInt32(v),
        SpoeValue::Int64(v) => TypedData::Int64(v),
        SpoeValue::Uint64(v) => TypedData::UInt64(v),
        SpoeValue::Ipv4(octets) => TypedData::IPv4(Ipv4Addr::from(octets)),
        SpoeValue::Ipv6(octets) => TypedData::IPv6(Ipv6Addr::from(octets)),
        SpoeValue::String(s) => TypedData::String(s.into_string()),
        SpoeValue::Binary(b) => TypedData::Binary(b.into_vec()),
        // Unknown value type — convert to Null to avoid data loss in ACK
        #[allow(clippy::match_same_arms)]
        SpoeValue::__Other(_, _) => TypedData::Null,
    }
}

/// Extract hub control args from a message, returning the skip set and
/// a cleaned message with all `hub.*` args removed.
///
/// Hub control args use the `hub.` prefix and are consumed by the hub
/// dispatch layer. Plugins never see them.
fn extract_hub_args(message: &SpoeMessage) -> (HashSet<String>, Option<SpoeMessage>) {
    let mut plugins_to_skip = HashSet::new();
    let mut has_hub_args = false;

    // First pass: extract hub control values without cloning any args.
    // Most messages carry no hub.* args, so this avoids allocating a
    // cleaned args map on the hot path.
    for Tuple2(key, value) in &message.args {
        let Some(suffix) = key.strip_prefix(HUB_ARG_PREFIX) else {
            continue;
        };

        has_hub_args = true;

        // All hub.* args consumed regardless of whether they're recognized
        if suffix == "skip_plugins" {
            if let SpoeValue::String(s) = value {
                plugins_to_skip = s
                    .as_str()
                    .split(',')
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(Into::into)
                    .collect();
            }
        }
    }

    if !has_hub_args {
        return (plugins_to_skip, None);
    }

    // Second pass: build cleaned message only when hub args are present.
    let cleaned_args = message
        .args
        .iter()
        .filter(|Tuple2(key, _)| !key.starts_with(HUB_ARG_PREFIX))
        .map(|Tuple2(key, value)| (key.clone(), value.clone()))
        .collect();

    let cleaned = SpoeMessage {
        name: message.name.clone(),
        args: cleaned_args,
        stream_id: message.stream_id,
        frame_id: message.frame_id,
    };

    (plugins_to_skip, Some(cleaned))
}

/// Expand the skip set by adding plugins that depend on any skipped plugin.
///
/// Called after processing each execution group. Because groups are
/// topologically sorted, upstream skip decisions are finalized before
/// downstream groups are evaluated.
fn expand_skip_cascade(
    skipped_name: &str,
    registry: &PluginRegistry,
    plugins_to_skip: &mut HashSet<String>,
) {
    for name in registry.dependents_of(skipped_name) {
        if plugins_to_skip.insert(name.clone()) {
            tracing::debug!(
                plugin = %name,
                reason = %skipped_name,
                "plugin skipped (dependency cascade)"
            );
        }
    }
}

/// Result of dispatching a message to all plugins.
pub struct DispatchResult {
    /// All collected transaction variables with namespace prefixes applied.
    pub variables: Vec<(VarScope, String, SpoeValue)>,
    /// The frame passed its deadline, so dispatch stopped evaluating it and
    /// `variables` is incomplete. The frame is answered without actions.
    pub expired: bool,
}

fn append_plugin_variables(
    plugin_name: &str,
    result: ProcessingResult,
    expose_to_dependents: bool,
    extra_args: &mut Option<ArgMap>,
    variables: &mut Vec<(VarScope, String, SpoeValue)>,
) {
    for var in result.variables {
        if var.name.as_str() == HUB_STATUS_VARIABLE {
            tracing::debug!(
                plugin = %plugin_name,
                "plugin attempted to set reserved host status variable"
            );
            continue;
        }
        let prefixed_name = format!("{plugin_name}.{}", var.name);
        if expose_to_dependents {
            extra_args
                .get_or_insert_with(RHashMap::new)
                .insert(prefixed_name.as_str().into(), var.value.clone());
        }
        variables.push((var.scope, prefixed_name, var.value));
    }
}

/// Dispatch a message through the execution plan, running independent
/// plugins in parallel and respecting dependency ordering.
///
/// Hub control args (`hub.*` prefix) are extracted and stripped before
/// any plugin sees the message. The `hub.skip_plugins` arg skips named
/// plugins and their transitive dependents.
pub async fn dispatch_message(
    message: &Arc<SpoeMessage>,
    plan: &ExecutionPlan,
    registry: &PluginRegistry,
) -> DispatchResult {
    dispatch_admitted_message(message, plan, registry, &mut FrameAdmission::none()).await
}

/// [`dispatch_message`] for a frame that already holds plugin slots: a plugin's
/// first call runs on the slot its connection reserved (see
/// [`crate::frame_admission`]) instead of being admitted again.
pub async fn dispatch_admitted_message(
    message: &Arc<SpoeMessage>,
    plan: &ExecutionPlan,
    registry: &PluginRegistry,
    admission: &mut FrameAdmission,
) -> DispatchResult {
    let (mut plugins_to_skip, cleaned_message) = extract_hub_args(message);
    // Own an `Arc` for the effective message: a refcount bump in the common
    // (no `hub.*` args) case, one allocation for the cleaned message otherwise.
    // Sharing the `Arc` lets `execute_group` hand each plugin a cheap clone
    // instead of deep-copying the whole request (headers/URI/body) per group.
    let effective_message = match cleaned_message {
        Some(cleaned) => Arc::new(cleaned),
        None => Arc::clone(message),
    };

    let mut variables = Vec::with_capacity(plan.groups.iter().map(Vec::len).sum::<usize>());
    let mut extra_args = None;

    for (group_idx, group) in plan.groups.iter().enumerate() {
        let is_last_group = group_idx + 1 == plan.groups.len();
        // Filter out skipped plugins and cascade to dependents in a single pass.
        // Cascade is safe here: plugins in the same group are independent
        // (topologically), so expanding the skip set cannot affect this group.
        let mut active_plugins = SmallVec::<[&str; 1]>::with_capacity(group.len());
        for name in group {
            if plugins_to_skip.contains(name.as_str()) {
                tracing::debug!(plugin = %name, "plugin skipped");
                if let Some(entry) = registry.get_plugin(name.as_str()) {
                    entry.metrics.skips.increment(1);
                }
                expand_skip_cascade(name, registry, &mut plugins_to_skip);

                // A skipped plugin is part of this message's execution plan,
                // so report it explicitly. This distinguishes intentional or
                // dependency-driven skips from plugins that are not configured
                // for the message at all.
                let status_name = format!("{name}.{HUB_STATUS_VARIABLE}");
                let status_value = SpoeValue::String(PluginStatus::Skipped.as_str().into());
                if !is_last_group {
                    extra_args
                        .get_or_insert_with(RHashMap::new)
                        .insert(status_name.as_str().into(), status_value.clone());
                }
                variables.push((VarScope::Transaction, status_name, status_value));
            } else {
                active_plugins.push(name.as_str());
            }
        }

        if active_plugins.is_empty() {
            continue;
        }

        let group_results = execute_group(
            &active_plugins,
            &effective_message,
            extra_args.as_ref(),
            registry,
            admission,
        )
        .await;

        if group_results
            .iter()
            .any(|outcome| outcome.status == PluginStatus::Expired)
        {
            return DispatchResult {
                variables,
                expired: true,
            };
        }

        for outcome in group_results {
            let plugin_name = outcome.name;
            if outcome.status != PluginStatus::Ok {
                expand_skip_cascade(&plugin_name, registry, &mut plugins_to_skip);
            }

            if let Some(result) = outcome.result {
                append_plugin_variables(
                    &plugin_name,
                    result,
                    !is_last_group,
                    &mut extra_args,
                    &mut variables,
                );
            }

            // Status is host-owned. Plugin variables named `__status` were
            // discarded above, so the ACK contains exactly one authoritative
            // status value for this plugin.
            let status_name = format!("{plugin_name}.{HUB_STATUS_VARIABLE}");
            let status_value = SpoeValue::String(outcome.status.as_str().into());
            if !is_last_group {
                extra_args
                    .get_or_insert_with(RHashMap::new)
                    .insert(status_name.as_str().into(), status_value.clone());
            }
            variables.push((VarScope::Transaction, status_name, status_value));
        }
    }

    DispatchResult {
        variables,
        expired: false,
    }
}

/// Execute a group of plugins in parallel via `spawn_blocking` + `join_all`.
///
/// All `spawn_blocking` calls are launched up front so plugins execute
/// concurrently on the blocking thread pool. We then await all of
/// them concurrently using `join_all` with per-plugin timeouts.
///
/// `spawn_blocking` is needed (rather than a direct call) because:
/// 1. Plugins may block (sleep, I/O) which would prevent timeout from firing
/// 2. True thread-level parallelism for CPU-bound plugins
async fn execute_group(
    group: &[&str],
    message: &Arc<SpoeMessage>,
    extra_args: Option<&ArgMap>,
    registry: &PluginRegistry,
    admission: &mut FrameAdmission,
) -> SmallVec<[PluginOutcome; 1]> {
    // Merge extra args into a new message only for dependency data flow
    // (`extra_args` is `Some`). In the common case the caller's `Arc` is shared
    // by a refcount bump — the full request (headers/URI/body) is never
    // re-copied here; it was already built once at the FFI boundary.
    let base_msg = match extra_args {
        Some(extras) => Arc::new(build_message(message, extras)),
        None => Arc::clone(message),
    };

    let frame_deadline = admission.deadline().map(tokio::time::Instant::into_std);
    let mut call = |plugin_name: &str| {
        let reserved = admission.take(plugin_name);
        let Some(entry) = registry.get_plugin(plugin_name) else {
            tracing::error!(plugin = %plugin_name, "plugin not found in registry");
            return None;
        };

        let instance = Arc::clone(&entry.instance);
        let slot = PluginSlot {
            admission: Arc::clone(&entry.admission),
            reserved,
        };
        let plugin_metrics = Arc::clone(&entry.metrics);
        let msg = Arc::clone(&base_msg);
        let budget = CallBudget {
            timeout: entry.timeout,
            frame_deadline,
        };

        let name = plugin_name.to_owned();
        Some(execute_plugin(
            name,
            instance,
            msg,
            slot,
            plugin_metrics,
            budget,
            group.len() == 1,
        ))
    };

    if let [plugin] = group {
        let mut result = SmallVec::new();
        if let Some(future) = call(plugin) {
            result.push(future.await);
        }
        return result;
    }
    SmallVec::from_vec(
        futures::future::join_all(group.iter().filter_map(|plugin| call(plugin))).await,
    )
}

/// One in-flight gauge observation tied to the blocking closure's actual
/// lifetime. A Tokio timeout drops only the `JoinHandle`; it does not cancel the
/// work, so decrementing in the async waiter would under-report saturation and
/// let operators believe capacity had recovered while CPU was still occupied.
///
/// Holds the cached gauge handle directly, so the drop costs a single atomic op
/// with no label allocation or registry lookup.
struct InFlightGuard {
    gauge: ::metrics::Gauge,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.gauge.decrement(1.0);
    }
}

async fn admit_plugin(
    name: &str,
    admission: &PluginAdmission,
    plugin_metrics: &PluginMetrics,
    deadline: Instant,
) -> Result<tokio::sync::OwnedSemaphorePermit, PluginStatus> {
    match Arc::clone(&admission.permits).try_acquire_owned() {
        Ok(permit) => Ok(permit),
        Err(tokio::sync::TryAcquireError::NoPermits) => {
            if admission.max_queue == 0 || !admission.try_enter_queue() {
                // Overload is attacker-triggerable and already accounted by a
                // bounded-cardinality metric. Keep request-path logging at
                // debug so saturation cannot become a log-amplification DoS.
                tracing::debug!(plugin = %name, "plugin overloaded; bounded queue is full");
                plugin_metrics.overloads.increment(1);
                return Err(PluginStatus::Overloaded);
            }

            plugin_metrics.queued.increment(1.0);
            let remaining = deadline.saturating_duration_since(Instant::now());
            let queue_budget = admission
                .queue_timeout
                .map_or(remaining, |configured| configured.min(remaining));
            let acquired =
                tokio::time::timeout(queue_budget, Arc::clone(&admission.permits).acquire_owned())
                    .await;
            admission.leave_queue();
            plugin_metrics.queued.decrement(1.0);

            match acquired {
                Ok(Ok(permit)) => Ok(permit),
                Ok(Err(_)) => {
                    tracing::error!(plugin = %name, "plugin admission gate closed");
                    plugin_metrics.errors.increment(1);
                    Err(PluginStatus::Error)
                }
                Err(_) => {
                    tracing::debug!(
                        plugin = %name,
                        queue_timeout_ms = queue_budget.as_millis(),
                        "plugin queue wait timed out"
                    );
                    plugin_metrics.queue_timeouts.increment(1);
                    Err(PluginStatus::Overloaded)
                }
            }
        }
        Err(tokio::sync::TryAcquireError::Closed) => {
            tracing::error!(plugin = %name, "plugin admission gate closed");
            plugin_metrics.errors.increment(1);
            Err(PluginStatus::Error)
        }
    }
}

/// A call's plugin admission: the slot its frame reserved, if any, and the
/// admission state that otherwise grants one (and takes it back).
struct PluginSlot {
    admission: Arc<PluginAdmission>,
    reserved: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// How long a call may take: the plugin's own timeout, and the deadline of the
/// frame it serves, after which `HAProxy` no longer waits for the ACK.
struct CallBudget {
    timeout: Duration,
    frame_deadline: Option<Instant>,
}

impl CallBudget {
    fn frame_expired(&self, now: Instant) -> bool {
        self.frame_deadline.is_some_and(|deadline| now >= deadline)
    }
}

async fn execute_plugin(
    name: String,
    instance: Arc<crate::plugin::Plugin>,
    message: Arc<SpoeMessage>,
    slot: PluginSlot,
    plugin_metrics: Arc<PluginMetrics>,
    budget: CallBudget,
    standalone: bool,
) -> PluginOutcome {
    let start = Instant::now();
    let timeout = budget.timeout;
    let deadline = start + timeout;
    let PluginSlot {
        admission,
        reserved,
    } = slot;
    let expired = |name| PluginOutcome {
        name,
        status: PluginStatus::Expired,
        result: None,
    };

    if budget.frame_expired(start) {
        if let Some(permit) = reserved {
            admission.release(permit);
        }
        return expired(name);
    }

    let permit = match reserved {
        Some(permit) => permit,
        None => match admit_plugin(&name, &admission, &plugin_metrics, deadline).await {
            Ok(permit) => permit,
            Err(status) => {
                return PluginOutcome {
                    name,
                    status,
                    result: None,
                };
            }
        },
    };

    let admitted = Instant::now();
    if budget.frame_expired(admitted) {
        admission.release(permit);
        return expired(name);
    }
    if admitted >= deadline {
        plugin_metrics.timeouts.increment(1);
        return PluginOutcome {
            name,
            status: PluginStatus::Timeout,
            result: None,
        };
    }

    // A call that would end after the frame's deadline is cut off there: its
    // result could only go into an ACK `HAProxy` discards.
    let frame_bounded = budget.frame_deadline.filter(|&frame| frame < deadline);
    let call_deadline = frame_bounded.unwrap_or(deadline);

    plugin_metrics.in_flight.increment(1.0);
    let in_flight = InFlightGuard {
        gauge: plugin_metrics.in_flight.clone(),
    };
    let duration_hist = plugin_metrics.duration.clone();
    let adaptive = admission.adaptive.clone();
    // spawn_blocking does not inherit the `spoe_message` span; re-enter it
    // so records the plugin logs during `process` carry `span.req_id`.
    let span = tracing::Span::current();
    let call = move || {
        let _in_flight = in_flight;
        let call_start = Instant::now();
        // The blocking pool can be occupied when admission succeeded. An
        // expired job must release both fixed and adaptive capacity without
        // starting FFI or adding a fictitious service-time sample.
        let result = if call_start >= call_deadline {
            PluginCallResult::Timeout
        } else {
            let out = span.in_scope(|| instance.process(&message));
            let completed = Instant::now();
            let service = completed - call_start;
            duration_hist.record(service.as_secs_f64());
            if let Some(limiter) = &adaptive {
                limiter.on_complete(service, limiter.in_flight());
            }
            if completed > call_deadline {
                PluginCallResult::Timeout
            } else {
                PluginCallResult::Completed(out)
            }
        };
        if let Some(limiter) = adaptive {
            limiter.release(permit);
        }
        result
    };

    let result = match run_admitted(call, call_deadline.into(), standalone).await {
        PluginCallResult::Timeout if frame_bounded.is_some() => PluginCallResult::Expired,
        result => result,
    };
    handle_plugin_result(name, result, start, timeout, &plugin_metrics)
}

async fn run_admitted(
    call: impl FnOnce() -> PluginCallResult + Send + 'static,
    deadline: tokio::time::Instant,
    standalone: bool,
) -> PluginCallResult {
    fn classify<E: std::fmt::Display>(
        result: Result<Result<PluginCallResult, E>, tokio::time::error::Elapsed>,
    ) -> PluginCallResult {
        match result {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(e)) => PluginCallResult::TaskError(e.to_string()),
            Err(_) => PluginCallResult::Timeout,
        }
    }
    if standalone && crate::frame_execution::can_defer() {
        classify(crate::frame_execution::defer(deadline, call).await)
    } else {
        classify(
            tokio::time::timeout_at(deadline, crate::plugin_workers::spawn(move |_lease| call()))
                .await,
        )
    }
}

/// Classify and log the outcome of a single plugin `spawn_blocking` + timeout call.
fn handle_plugin_result(
    name: String,
    result: PluginCallResult,
    start: Instant,
    timeout: Duration,
    plugin_metrics: &PluginMetrics,
) -> PluginOutcome {
    let elapsed_us = start.elapsed().as_micros();
    match result {
        PluginCallResult::Completed(Ok(processing_result)) => {
            tracing::debug!(
                plugin = %name,
                latency_us = elapsed_us,
                variables = processing_result.variables.len(),
                "plugin completed"
            );
            PluginOutcome {
                name,
                status: PluginStatus::Ok,
                result: Some(processing_result),
            }
        }
        PluginCallResult::Completed(Err(e)) => {
            // A plugin error can be caused by request data. The error counter
            // and host-owned status carry the operational signal without
            // emitting one production log line per hostile request.
            tracing::debug!(
                plugin = %name,
                error = %e,
                latency_us = elapsed_us,
                "plugin returned error"
            );
            plugin_metrics.errors.increment(1);
            PluginOutcome {
                name,
                status: PluginStatus::Error,
                result: None,
            }
        }
        PluginCallResult::TaskError(join_err) => {
            tracing::error!(
                plugin = %name,
                error = %join_err,
                "plugin task panicked"
            );
            plugin_metrics.errors.increment(1);
            PluginOutcome {
                name,
                status: PluginStatus::Error,
                result: None,
            }
        }
        PluginCallResult::Expired => {
            tracing::debug!(
                plugin = %name,
                latency_us = elapsed_us,
                "frame deadline passed during plugin call"
            );
            PluginOutcome {
                name,
                status: PluginStatus::Expired,
                result: None,
            }
        }
        PluginCallResult::Timeout => {
            tracing::debug!(
                plugin = %name,
                timeout_ms = %timeout.as_millis(),
                "plugin timed out"
            );
            plugin_metrics.timeouts.increment(1);
            PluginOutcome {
                name,
                status: PluginStatus::Timeout,
                result: None,
            }
        }
    }
}

/// Build a message with extra args merged in (for dependency data flow).
fn build_message(original: &SpoeMessage, extras: &ArgMap) -> SpoeMessage {
    let mut msg = original.clone();
    for Tuple2(key, value) in extras {
        msg.args.insert(key.clone(), value.clone());
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_typed_data_null_conversion() {
        let result = typed_data_to_spoe_value(&TypedData::Null);
        assert!(matches!(result, SpoeValue::Null));
    }

    #[test]
    fn test_typed_data_bool_conversion() {
        let result = typed_data_to_spoe_value(&TypedData::Bool(true));
        assert!(matches!(result, SpoeValue::Bool(true)));
    }

    #[test]
    fn test_typed_data_int32_conversion() {
        let result = typed_data_to_spoe_value(&TypedData::Int32(-42));
        assert!(matches!(result, SpoeValue::Int32(-42)));
    }

    #[test]
    fn test_typed_data_string_conversion() {
        let result = typed_data_to_spoe_value(&TypedData::String("hello".to_string()));
        let SpoeValue::String(s) = result else {
            panic!("expected String variant, got: {result:?}");
        };
        assert_eq!(s.as_str(), "hello");
    }

    #[test]
    fn test_typed_data_ipv4_conversion() {
        let addr = Ipv4Addr::LOCALHOST;
        let result = typed_data_to_spoe_value(&TypedData::IPv4(addr));
        assert!(matches!(result, SpoeValue::Ipv4([127, 0, 0, 1])));
    }

    #[test]
    fn test_typed_data_ipv6_conversion() {
        let addr = Ipv6Addr::LOCALHOST;
        let result = typed_data_to_spoe_value(&TypedData::IPv6(addr));
        let SpoeValue::Ipv6(octets) = result else {
            panic!("expected Ipv6 variant, got: {result:?}");
        };
        assert_eq!(octets, addr.octets());
    }

    #[test]
    fn test_typed_data_binary_conversion() {
        let result = typed_data_to_spoe_value(&TypedData::Binary(vec![0xDE, 0xAD, 0xBE, 0xEF]));
        let SpoeValue::Binary(b) = result else {
            panic!("expected Binary variant, got: {result:?}");
        };
        assert_eq!(b.as_slice(), &[0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn test_var_scope_roundtrip() {
        assert!(matches!(
            var_scope_to_spop(VarScope::Process),
            SpopVarScope::Process
        ));
        assert!(matches!(
            var_scope_to_spop(VarScope::Session),
            SpopVarScope::Session
        ));
        assert!(matches!(
            var_scope_to_spop(VarScope::Transaction),
            SpopVarScope::Transaction
        ));
        assert!(matches!(
            var_scope_to_spop(VarScope::Request),
            SpopVarScope::Request
        ));
        assert!(matches!(
            var_scope_to_spop(VarScope::Response),
            SpopVarScope::Response
        ));
    }

    #[test]
    fn test_spoe_value_to_typed_data_roundtrip() {
        // String roundtrip
        let original = TypedData::String("test".to_string());
        let spoe = typed_data_to_spoe_value(&original);
        let back = spoe_value_into_typed_data(spoe);
        assert!(matches!(back, TypedData::String(s) if s == "test"));

        // UInt32 roundtrip
        let original = TypedData::UInt32(42);
        let spoe = typed_data_to_spoe_value(&original);
        let back = spoe_value_into_typed_data(spoe);
        assert!(matches!(back, TypedData::UInt32(42)));

        // IPv4 roundtrip
        let addr = Ipv4Addr::new(192, 168, 1, 1);
        let original = TypedData::IPv4(addr);
        let spoe = typed_data_to_spoe_value(&original);
        let back = spoe_value_into_typed_data(spoe);
        assert!(matches!(back, TypedData::IPv4(a) if a == addr));
    }

    // The following tests exercise the async dispatch logic with real
    // plugin instances. They require the noop plugin .so to be built.

    use crate::{
        plugin_loader::LoadedPlugin,
        test_support::{load_noop_plugin, load_test_plugins, plugin_config},
    };

    #[tokio::test]
    async fn test_dispatch_single_plugin_returns_prefixed_vars() {
        let plugin = load_noop_plugin();
        let registry = Arc::new(PluginRegistry::build(vec![plugin]).unwrap());
        let plan = registry.plan_for_message("test-msg").unwrap();

        let msg = make_message("test-msg", vec![]);

        let result = dispatch_message(&Arc::new(msg), plan, &registry).await;
        assert!(
            !result.variables.is_empty(),
            "expected at least one variable"
        );

        // Verify namespace prefix
        let (_, name, _) = &result.variables[0];
        assert!(
            name.starts_with("noop."),
            "expected noop. prefix, got: {name}"
        );
        assert!(result.variables.iter().any(|(_, name, value)| {
            name == "noop.__status"
                && matches!(value, SpoeValue::String(status) if status.as_str() == "ok")
        }));
    }

    #[test]
    fn reserved_status_variable_is_never_forwarded() {
        let plugin_name = "untrusted";
        let plugin_result = ProcessingResult::from_vars(vec![
            haproxy_spoa_hub_plugin_api::TxnVariable::transaction(
                HUB_STATUS_VARIABLE,
                SpoeValue::String("ok".into()),
            ),
            haproxy_spoa_hub_plugin_api::TxnVariable::transaction(
                "result",
                SpoeValue::String("safe".into()),
            ),
        ]);
        let mut variables = Vec::new();
        let mut extra_args = Some(RHashMap::new());

        append_plugin_variables(
            plugin_name,
            plugin_result,
            true,
            &mut extra_args,
            &mut variables,
        );

        assert_eq!(variables.len(), 1);
        assert_eq!(variables[0].1, "untrusted.result");
        assert!(
            !extra_args
                .as_ref()
                .unwrap()
                .contains_key("untrusted.__status")
        );
    }

    #[tokio::test]
    async fn saturated_plugin_returns_explicit_overload_status() {
        let mut plugin = load_noop_plugin();
        plugin.max_concurrency = 1;
        plugin.max_queue = 0;
        let registry = Arc::new(PluginRegistry::build(vec![plugin]).unwrap());
        let plan = registry.plan_for_message("test-msg").unwrap();
        let admission = Arc::clone(&registry.get_plugin("noop").unwrap().admission);
        let _held = Arc::clone(&admission.permits)
            .try_acquire_owned()
            .expect("single permit should be available");

        let result =
            dispatch_message(&Arc::new(make_message("test-msg", vec![])), plan, &registry).await;

        assert!(result.variables.iter().any(|(_, name, value)| {
            name == "noop.__status"
                && matches!(value, SpoeValue::String(status) if status.as_str() == "overloaded")
        }));
        assert_eq!(
            result.variables.len(),
            1,
            "an overloaded plugin must not return plugin-owned variables"
        );
    }

    #[tokio::test]
    async fn queued_plugin_returns_overload_when_queue_wait_times_out() {
        let mut plugin = load_noop_plugin();
        plugin.max_concurrency = 1;
        plugin.max_queue = 1;
        plugin.queue_timeout = Some(Duration::from_millis(1));
        let registry = Arc::new(PluginRegistry::build(vec![plugin]).unwrap());
        let plan = registry.plan_for_message("test-msg").unwrap();
        let admission = Arc::clone(&registry.get_plugin("noop").unwrap().admission);
        let _held = Arc::clone(&admission.permits)
            .try_acquire_owned()
            .expect("single permit should be available");

        let result =
            dispatch_message(&Arc::new(make_message("test-msg", vec![])), plan, &registry).await;

        assert!(result.variables.iter().any(|(_, name, value)| {
            name == "noop.__status"
                && matches!(value, SpoeValue::String(status) if status.as_str() == "overloaded")
        }));
        assert_eq!(
            admission.queued(),
            0,
            "queue timeout must release its reservation and queued gauge observation"
        );
    }

    #[tokio::test]
    async fn timed_out_plugin_keeps_its_permit_until_blocking_call_returns() {
        let mut config = plugin_config("delay", "libdelay_plugin.so", &["test-msg"], 5);
        config.max_concurrency = Some(1);
        config.max_queue = 0;
        let registry = Arc::new(
            PluginRegistry::build(load_test_plugins(&[config], 100))
                .expect("delay plugin registry should build"),
        );
        let plan = registry
            .plan_for_message("test-msg")
            .expect("delay plugin should handle test-msg");
        let admission = Arc::clone(&registry.get_plugin("delay").unwrap().admission);

        let result = dispatch_message(
            &Arc::new(make_message(
                "test-msg",
                vec![("delay_ms", SpoeValue::Int32(500))],
            )),
            plan,
            &registry,
        )
        .await;

        assert!(result.variables.iter().any(|(_, name, value)| {
            name == "delay.__status"
                && matches!(value, SpoeValue::String(status) if status.as_str() == "timeout")
        }));
        assert_eq!(
            admission.permits.available_permits(),
            0,
            "the blocking call must retain its permit after the caller times out"
        );

        let recovered = tokio::time::timeout(
            Duration::from_secs(2),
            Arc::clone(&admission.permits).acquire_owned(),
        )
        .await
        .expect("the delay plugin should eventually return")
        .expect("the admission gate should remain open");
        drop(recovered);
    }

    #[test]
    fn test_dispatch_no_plan_returns_empty() {
        let plugin = load_noop_plugin();
        let registry = Arc::new(PluginRegistry::build(vec![plugin]).unwrap());

        // No plan for "nonexistent" message
        assert!(registry.plan_for_message("nonexistent").is_none());
    }

    // --- Hub control arg tests ---

    fn make_message(name: &str, args: Vec<(&str, SpoeValue)>) -> SpoeMessage {
        SpoeMessage {
            name: name.into(),
            args: args
                .into_iter()
                .map(|(k, v)| (RString::from(k), v))
                .collect(),
            stream_id: 1,
            frame_id: 1,
        }
    }

    #[test]
    fn test_extract_hub_args_parses_skip_plugins() {
        let msg = make_message(
            "test-msg",
            vec![("hub.skip_plugins", SpoeValue::String("a,b,c".into()))],
        );
        let (plugins_to_skip, _) = extract_hub_args(&msg);
        assert_eq!(
            plugins_to_skip,
            HashSet::from(["a".into(), "b".into(), "c".into()])
        );
    }

    #[test]
    fn test_extract_hub_args_trims_whitespace() {
        let msg = make_message(
            "test-msg",
            vec![("hub.skip_plugins", SpoeValue::String("a , b ".into()))],
        );
        let (plugins_to_skip, _) = extract_hub_args(&msg);
        assert_eq!(plugins_to_skip, HashSet::from(["a".into(), "b".into()]));
    }

    #[test]
    fn test_extract_hub_args_empty_when_missing() {
        let msg = make_message(
            "test-msg",
            vec![("src", SpoeValue::String("1.2.3.4".into()))],
        );
        let (plugins_to_skip, cleaned) = extract_hub_args(&msg);
        assert!(plugins_to_skip.is_empty());
        assert!(cleaned.is_none(), "no hub args means no cleaned message");
    }

    #[test]
    fn test_extract_hub_args_ignores_non_string() {
        let msg = make_message(
            "test-msg",
            vec![("hub.skip_plugins", SpoeValue::Bool(true))],
        );
        let (plugins_to_skip, _) = extract_hub_args(&msg);
        assert!(plugins_to_skip.is_empty());
    }

    #[test]
    fn test_extract_hub_args_strips_hub_prefix() {
        let msg = make_message(
            "test-msg",
            vec![
                ("src", SpoeValue::String("1.2.3.4".into())),
                ("hub.skip_plugins", SpoeValue::String("noop".into())),
                ("hub.future_arg", SpoeValue::Int32(42)),
                ("method", SpoeValue::String("GET".into())),
            ],
        );
        let (_, cleaned) = extract_hub_args(&msg);
        let cleaned = cleaned.expect("hub args present, should return cleaned message");
        // Regular args kept
        assert!(cleaned.args.get(&RString::from("src")).is_some());
        assert!(cleaned.args.get(&RString::from("method")).is_some());
        // Hub args stripped
        assert!(
            cleaned
                .args
                .get(&RString::from("hub.skip_plugins"))
                .is_none()
        );
        assert!(cleaned.args.get(&RString::from("hub.future_arg")).is_none());
        assert_eq!(cleaned.args.len(), 2);
    }

    /// End-to-end proof that the dispatch path drives the adaptive controller
    /// (ADR-0002): with `adaptive_concurrency = true`, sustained concurrent load
    /// through `execute_plugin` must grow the admission semaphore above its
    /// initial permit count (proving `on_complete` is wired) and leave zero
    /// permits stranded once the load subsides (proving `release` is wired).
    /// The unit tests in `adaptive.rs` cover the control law in isolation; this
    /// exercises the real `spawn_blocking` completion path.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn adaptive_semaphore_grows_under_concurrent_dispatch() {
        const INITIAL: usize = 2;
        const WORKERS: usize = 16;
        const ITERS: usize = 60;

        let mut cfg = plugin_config("delay", "libdelay_plugin.so", &["check-load"], 1000);
        cfg.adaptive_concurrency = true;
        cfg.max_concurrency = Some(16); // deterministic ceiling, independent of core count
        cfg.max_queue = 64; // workers wait for a permit instead of being rejected
        cfg.adaptive_initial = Some(INITIAL); // start low so growth is observable
        cfg.adaptive_long_window = Some(100.0);

        let plugin = load_test_plugins(&[cfg], 1000)
            .into_iter()
            .next()
            .expect("delay plugin should load");
        let registry = Arc::new(PluginRegistry::build(vec![plugin]).unwrap());
        let entry = registry
            .get_plugin("delay")
            .expect("delay plugin registered");
        let instance = Arc::clone(&entry.instance);
        let admission = Arc::clone(&entry.admission);
        let plugin_metrics = Arc::clone(&entry.metrics);

        // 1ms of constant service time keeps the gradient near 1.0 (stable
        // latency) so the limit climbs, while forcing the concurrent workers to
        // overlap enough to beat the application-limited growth guard.
        let message = Arc::new(make_message(
            "check-load",
            vec![("delay_ms", SpoeValue::Int32(1))],
        ));
        let timeout = Duration::from_secs(1);

        let mut handles = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let instance = Arc::clone(&instance);
            let message = Arc::clone(&message);
            let admission = Arc::clone(&admission);
            let plugin_metrics = Arc::clone(&plugin_metrics);
            handles.push(tokio::spawn(async move {
                for _ in 0..ITERS {
                    execute_plugin(
                        "delay".to_string(),
                        Arc::clone(&instance),
                        Arc::clone(&message),
                        PluginSlot {
                            admission: Arc::clone(&admission),
                            reserved: None,
                        },
                        Arc::clone(&plugin_metrics),
                        CallBudget {
                            timeout,
                            frame_deadline: None,
                        },
                        false,
                    )
                    .await;
                }
            }));
        }
        for handle in handles {
            handle.await.expect("worker task should not panic");
        }

        let limiter = admission
            .adaptive
            .as_ref()
            .expect("adaptive limiter present");
        assert_eq!(
            limiter.in_flight(),
            0,
            "every permit should be released once the load subsides (release() wired)"
        );
        let grown = admission.permits.available_permits();
        assert!(
            grown > INITIAL,
            "adaptive semaphore should grow above its initial {INITIAL} permits under \
             sustained concurrent load, but settled at {grown} (on_complete not wired?)"
        );
    }

    fn test_plugin(name: &str, depends_on: &[&str]) -> LoadedPlugin {
        let noop = load_noop_plugin();
        LoadedPlugin {
            name: name.into(),
            version: "0.1.0".into(),
            instance: noop.instance,
            init_key: noop.init_key,
            carried_over: false,
            messages: vec!["msg".into()],
            depends_on: depends_on.iter().map(|&d| d.into()).collect(),
            timeout: Duration::from_millis(100),
            max_concurrency: 1,
            max_queue: 0,
            queue_timeout: None,
            adaptive: None,
        }
    }

    #[test]
    fn test_expand_skip_cascade_skips_direct_dependent() {
        let plugins = vec![test_plugin("a", &[]), test_plugin("b", &["a"])];
        let registry = PluginRegistry::build(plugins).unwrap();
        let mut plugins_to_skip = HashSet::from(["a".to_string()]);
        expand_skip_cascade("a", &registry, &mut plugins_to_skip);
        assert!(plugins_to_skip.contains("b"), "b should be cascaded from a");
    }

    #[test]
    fn test_expand_skip_cascade_preserves_independent() {
        let plugins = vec![test_plugin("a", &[]), test_plugin("c", &[])];
        let registry = PluginRegistry::build(plugins).unwrap();
        let mut plugins_to_skip = HashSet::from(["a".to_string()]);
        expand_skip_cascade("a", &registry, &mut plugins_to_skip);
        assert!(
            !plugins_to_skip.contains("c"),
            "c should NOT be cascaded (independent)"
        );
    }

    #[tokio::test]
    async fn test_dispatch_skips_named_plugin() {
        let plugin = load_noop_plugin();
        let registry = Arc::new(PluginRegistry::build(vec![plugin]).unwrap());
        let plan = registry.plan_for_message("test-msg").unwrap();

        let msg = make_message(
            "test-msg",
            vec![("hub.skip_plugins", SpoeValue::String("noop".into()))],
        );

        let result = dispatch_message(&Arc::new(msg), plan, &registry).await;
        assert!(
            result.variables.iter().any(|(_, name, value)| {
                name == "noop.__status"
                    && matches!(value, SpoeValue::String(status) if status.as_str() == "skipped")
            }),
            "skipped plugin must publish an explicit host-owned status"
        );
        assert_eq!(result.variables.len(), 1);
    }

    #[tokio::test]
    async fn timed_out_dependency_skips_dependent_with_explicit_status() {
        let mut upstream = plugin_config("delay", "libdelay_plugin.so", &["test-msg"], 5);
        upstream.max_concurrency = Some(1);
        upstream.max_queue = 0;
        let mut dependent = plugin_config("noop", "libnoop_plugin.so", &["test-msg"], 100);
        dependent.depends_on = vec!["delay".into()];
        let registry = Arc::new(
            PluginRegistry::build(load_test_plugins(&[upstream, dependent], 100))
                .expect("dependency registry should build"),
        );
        let plan = registry
            .plan_for_message("test-msg")
            .expect("both plugins should handle test-msg");

        let result = dispatch_message(
            &Arc::new(make_message(
                "test-msg",
                vec![("delay_ms", SpoeValue::Int32(500))],
            )),
            plan,
            &registry,
        )
        .await;

        assert!(result.variables.iter().any(|(_, name, value)| {
            name == "delay.__status"
                && matches!(value, SpoeValue::String(status) if status.as_str() == "timeout")
        }));
        assert!(result.variables.iter().any(|(_, name, value)| {
            name == "noop.__status"
                && matches!(value, SpoeValue::String(status) if status.as_str() == "skipped")
        }));
        assert!(
            result
                .variables
                .iter()
                .all(|(_, name, _)| name != "noop.result"),
            "a dependent must not execute without successful upstream output"
        );
    }
}
