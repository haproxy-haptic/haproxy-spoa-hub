//! A message carrying `hub.started_us` (when `HAProxy` started processing it)
//! makes the hub record how long the frame took to reach it and to be answered,
//! counted from that start. The argument never reaches a plugin.
//!
//! Runs as its own test binary: the metrics recorder is process-global and has
//! to be installed before the registry resolves its metric handles.
mod common;

use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use haproxy_spoa_hub::test_support::plugin_config;
use metrics::{Key, Label};
use metrics_util::{
    CompositeKey, MetricKind,
    debugging::{DebugValue, DebuggingRecorder, Snapshotter},
};
use spop::types::TypedData;

const MESSAGE: &str = "check-timing";

/// The values recorded in histogram `name` for [`MESSAGE`] across the
/// snapshots in `snapshot`. Each snapshot drains the histogram and lists it even
/// when empty, so every matching entry counts.
fn histogram(snapshot: &[(CompositeKey, DebugValue)], name: &str) -> Vec<f64> {
    let want = CompositeKey::new(
        MetricKind::Histogram,
        Key::from_parts(name.to_owned(), vec![Label::new("message", MESSAGE)]),
    );
    snapshot
        .iter()
        .filter_map(|(key, value)| match value {
            DebugValue::Histogram(values) if *key == want => Some(values),
            _ => None,
        })
        .flatten()
        .map(|v| v.into_inner())
        .collect()
}

fn snapshot(snapshotter: &Snapshotter) -> Vec<(CompositeKey, DebugValue)> {
    snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .map(|(key, _, _, value)| (key, value))
        .collect()
}

#[tokio::test]
async fn frame_timing_counts_from_haproxy_s_start() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    recorder.install().expect("install the debugging recorder");

    let socket_path = common::unique_sock("timing");
    let registry =
        common::build_registry(&[plugin_config("echo", "libecho_plugin.so", &[MESSAGE], 1000)]);
    let (mut client, server) = common::start_server_and_connect(&socket_path, registry).await;

    // HAProxy started processing the message 40 ms before sending it.
    let started = SystemTime::now() - Duration::from_millis(40);
    let started_us =
        u64::try_from(started.duration_since(UNIX_EPOCH).unwrap().as_micros()).unwrap();
    let args = HashMap::from([
        ("hub.started_us".to_owned(), TypedData::UInt64(started_us)),
        ("seen".to_owned(), TypedData::UInt32(1)),
    ]);
    let ack = client.send_notify(MESSAGE, args).await.unwrap();
    assert!(ack.find_var("echo.seen").is_some(), "{:?}", ack.actions);
    assert!(
        ack.find_var("echo.hub.started_us").is_none(),
        "the plugin must not see hub.started_us: {:?}",
        ack.actions
    );

    // The reply delay is recorded after the flush, which can trail the ACK the
    // client just read by a moment.
    let mut values = snapshot(&snapshotter);
    for _ in 0..50 {
        if !histogram(&values, "spoa_frame_reply_delay_seconds").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        values.extend(snapshot(&snapshotter));
    }
    let received = histogram(&values, "spoa_frame_receive_delay_seconds");
    let replied = histogram(&values, "spoa_frame_reply_delay_seconds");
    assert_eq!(received.len(), 1, "one receive delay: {received:?}");
    assert_eq!(replied.len(), 1, "one reply delay: {replied:?}");
    assert!(
        (0.04..1.0).contains(&received[0]),
        "the receive delay counts from HAProxy's start: {received:?}"
    );
    assert!(
        replied[0] >= received[0],
        "the reply comes after the read: {replied:?} < {received:?}"
    );

    // Without the argument nothing is recorded.
    let args = HashMap::from([("seen".to_owned(), TypedData::UInt32(2))]);
    client.send_notify(MESSAGE, args).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let values = snapshot(&snapshotter);
    for name in [
        "spoa_frame_receive_delay_seconds",
        "spoa_frame_reply_delay_seconds",
    ] {
        assert_eq!(histogram(&values, name), Vec::<f64>::new(), "{name}");
    }

    common::cleanup(client, server, Some(&socket_path)).await;
}
