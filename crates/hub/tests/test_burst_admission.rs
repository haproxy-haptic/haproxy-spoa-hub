//! A burst of NOTIFY frames is admitted up to the plugin's own concurrency
//! limit, through the listener exactly as the daemon runs it.
//!
//! The delay plugin sleeps, so these frames hold their plugin slot while the
//! CPU stays idle — the case where a frame cap derived from the CPU count leaves
//! plugin capacity unused and the burst queues in the socket until the peer's
//! processing timeout expires.
mod common;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use haproxy_spoa_hub::config::{ListenerConfig, ListenerType, PluginConfig};
use spop::types::TypedData;
use tokio_util::sync::CancellationToken;

const DELAY_MS: u32 = 300;

/// Start the real listener for `cfg`, pipeline `frames` delay frames on one
/// connection, and return every ACK's `delay.__status` plus the burst's
/// duration.
async fn burst(name: &str, cfg: PluginConfig, frames: u64) -> (Vec<String>, Duration) {
    let socket_path = common::unique_sock(name);
    let message = cfg.messages[0].clone();
    let registry = common::build_registry(&[cfg]);
    let shutdown = CancellationToken::new();
    let listeners = vec![ListenerConfig {
        listener_type: ListenerType::Unix,
        address: socket_path.clone(),
        frame_deadline_ms: None,
        frame_deadline_ms_by_message: HashMap::new(),
    }];
    let server = {
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            haproxy_spoa_hub::listener::start_listeners(&listeners, registry, shutdown, None)
                .await
                .unwrap();
        })
    };
    let stream = loop {
        if let Ok(stream) = tokio::net::UnixStream::connect(&socket_path).await {
            break stream;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let mut client = common::spop_client::SpopClient::handshake(stream)
        .await
        .expect("handshake failed");

    let args = HashMap::from([("delay_ms".to_string(), TypedData::UInt32(DELAY_MS))]);
    let start = Instant::now();
    for i in 1..=frames {
        client.write_notify(i, i, &message, &args).await.unwrap();
    }
    client.flush().await.unwrap();
    let mut statuses = Vec::new();
    for _ in 0..frames {
        let ack = client.read_ack().await.unwrap();
        statuses.push(match ack.find_var("delay.__status") {
            Some(TypedData::String(s)) => s.clone(),
            other => format!("{other:?}"),
        });
    }
    let elapsed = start.elapsed();

    client.disconnect().await.ok();
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    let _ = std::fs::remove_file(&socket_path);
    (statuses, elapsed)
}

fn cores() -> u64 {
    std::thread::available_parallelism().map_or(1, |n| n.get() as u64)
}

/// A burst no larger than the plugin's concurrency limit runs in one wave,
/// however many CPUs the host has: the frames wait on a sleeping plugin, not on
/// the CPU, so nothing should hold them back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn burst_within_plugin_limit_runs_in_one_wave_at_idle_cpu() {
    let limit = 4 * cores();
    let mut cfg = common::delay_config("delay", "check-burst", 2000);
    cfg.max_concurrency = Some(usize::try_from(limit).unwrap());

    let (statuses, elapsed) = burst("burst-wave", cfg, limit).await;

    assert!(
        statuses.iter().all(|s| s == "ok"),
        "every frame of the burst must be served, got {statuses:?}"
    );
    // One wave is ~300 ms; capping in-flight frames at the CPU count would take
    // four waves (~1.2 s). Two waves leave room for a busy test host.
    assert!(
        elapsed < Duration::from_millis(600),
        "{limit} frames within a plugin limit of {limit} took {elapsed:?}; \
         one {DELAY_MS} ms wave expected"
    );
}

/// A burst larger than the plugin's concurrency limit waits for the plugin's
/// slots: backpressure, not an `overloaded` verdict for frames that would have
/// been served a moment later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn burst_beyond_plugin_limit_is_backpressured_not_shed() {
    let mut cfg = common::delay_config("delay", "check-shed", 2000);
    cfg.max_concurrency = Some(2);
    cfg.max_queue = 0;
    // More frames than the limit, and as many as a four-CPU host has cores.
    let frames = 4;

    let (statuses, elapsed) = burst("burst-shed", cfg, frames).await;

    assert!(
        statuses.iter().all(|s| s == "ok"),
        "frames beyond the plugin limit must wait for a slot, got {statuses:?}"
    );
    // Two at a time: at least two waves.
    assert!(
        elapsed >= Duration::from_millis(u64::from(DELAY_MS) * 2 - 10),
        "the plugin limit of 2 must bound concurrency, took {elapsed:?}"
    );
}
