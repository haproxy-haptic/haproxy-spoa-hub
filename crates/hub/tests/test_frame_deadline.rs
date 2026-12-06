//! A listener's `frame_deadline_ms` stops the hub from evaluating frames whose
//! request `HAProxy` has stopped waiting for (`timeout processing` passed).
//!
//! The delay plugin admits one call at a time, so ten pipelined frames queue
//! behind it. Each call sleeps 100 ms; with a 150 ms deadline only the frames
//! that start within 150 ms of reaching the hub are evaluated. The rest get an
//! ACK with no actions and are counted as expired, so the plugin's time goes to
//! frames `HAProxy` still waits for.
//!
//! Runs as its own test binary: the metrics recorder is process-global. Its
//! snapshots reset the counters, so the scenarios run one after the other and
//! each reads the counters once.
mod common;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use haproxy_spoa_hub::config::{ListenerConfig, ListenerType};
use metrics::{Key, Label};
use metrics_util::{
    CompositeKey, MetricKind,
    debugging::{DebugValue, DebuggingRecorder, Snapshotter},
};
use spop::types::TypedData;
use tokio_util::sync::CancellationToken;

const FRAMES: u64 = 10;
const DELAY_MS: u32 = 100;

/// The counters `spoa_messages_total` and `spoa_messages_expired_total` for
/// `message` since the last snapshot.
fn counters(snapshotter: &Snapshotter, message: &str) -> (u64, u64) {
    let key = |name: &str| {
        CompositeKey::new(
            MetricKind::Counter,
            Key::from_parts(
                name.to_string(),
                vec![Label::new("message", message.to_owned())],
            ),
        )
    };
    let (total, expired) = (
        key("spoa_messages_total"),
        key("spoa_messages_expired_total"),
    );
    let mut counts = (0, 0);
    for (key, _, _, value) in snapshotter.snapshot().into_vec() {
        if let DebugValue::Counter(n) = value {
            if key == total {
                counts.0 = n;
            } else if key == expired {
                counts.1 = n;
            }
        }
    }
    counts
}

/// Pipeline `frames` frames that each sleep `delay_ms` on one connection to a
/// listener with these deadlines, and return each ACK's `delay.__status` by
/// frame id (`None` for an ACK without actions).
async fn burst(
    name: &str,
    message: &str,
    frame_deadline_ms: Option<u64>,
    frame_deadline_ms_by_message: HashMap<String, u64>,
    frames: u64,
    delay_ms: u32,
) -> Vec<Option<String>> {
    let socket_path = common::unique_sock(name);
    let mut cfg = common::delay_config("delay", message, 2000);
    cfg.max_concurrency = Some(1);
    let registry = common::build_registry(&[cfg]);
    let shutdown = CancellationToken::new();
    let listeners = vec![ListenerConfig {
        listener_type: ListenerType::Unix,
        address: socket_path.clone(),
        frame_deadline_ms,
        frame_deadline_ms_by_message,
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
    // Buffer the frames into one write, so the hub reads them all at once, as
    // it would read a backlog HAProxy pipelined. A frame still in the socket
    // when the hub stops reading counts its age from a later read.
    let stream = tokio::io::BufWriter::new(stream);
    let mut client = common::spop_client::SpopClient::handshake(stream)
        .await
        .expect("handshake failed");

    let args = HashMap::from([("delay_ms".to_string(), TypedData::UInt32(delay_ms))]);
    for i in 1..=frames {
        client.write_notify(i, i, message, &args).await.unwrap();
    }
    client.flush().await.unwrap();
    let mut statuses = vec![None; usize::try_from(frames).unwrap()];
    for _ in 0..frames {
        let ack = client.read_ack().await.unwrap();
        statuses[usize::try_from(ack.frame_id - 1).unwrap()] = match ack.find_var("delay.__status")
        {
            Some(TypedData::String(s)) => Some(s.clone()),
            None => None,
            other => Some(format!("{other:?}")),
        };
    }

    client.disconnect().await.ok();
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    let _ = std::fs::remove_file(&socket_path);
    statuses
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frame_deadline() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    recorder.install().expect("install the debugging recorder");

    without_a_deadline_every_frame_is_evaluated(&snapshotter).await;
    frames_past_their_deadline_are_not_evaluated(&snapshotter).await;
    a_call_is_cut_off_at_the_frame_deadline(&snapshotter).await;
}

async fn frames_past_their_deadline_are_not_evaluated(snapshotter: &Snapshotter) {
    let message = "check-deadline";
    let start = Instant::now();
    let statuses = burst(
        "deadline",
        message,
        Some(150),
        HashMap::new(),
        FRAMES,
        DELAY_MS,
    )
    .await;
    let elapsed = start.elapsed();

    // Frame 1 starts at once and frame 2 when frame 1 returns after 100 ms,
    // within the 150 ms. Frame 3 could start only after 200 ms. On a stalled
    // host frame 2 may miss its deadline too, so only frame 1 is certain.
    let ran = statuses.iter().take_while(|s| s.is_some()).count();
    assert!(
        (1..=2).contains(&ran),
        "only frames started within their deadline may run, got {statuses:?}"
    );
    assert!(
        statuses[..ran].iter().all(|s| s.as_deref() == Some("ok")),
        "frames within their deadline are evaluated, got {statuses:?}"
    );
    assert!(
        statuses[ran..].iter().all(Option::is_none),
        "expired frames are ACKed without actions, got {statuses:?}"
    );
    let ran = ran as u64;
    assert_eq!(counters(snapshotter, message), (ran, FRAMES - ran));
    assert!(
        elapsed < Duration::from_millis(600),
        "expired frames must not occupy the plugin, the burst took {elapsed:?}"
    );
}

async fn without_a_deadline_every_frame_is_evaluated(snapshotter: &Snapshotter) {
    let message = "check-no-deadline";
    let statuses = burst(
        "no-deadline",
        message,
        None,
        HashMap::new(),
        FRAMES,
        DELAY_MS,
    )
    .await;

    assert!(
        statuses.iter().all(|s| s.as_deref() == Some("ok")),
        "without frame_deadline_ms every frame runs, got {statuses:?}"
    );
    assert_eq!(counters(snapshotter, message), (FRAMES, 0));
}

/// A call that outlasts its frame's deadline is answered at the deadline, not
/// at the plugin's 2 s timeout, and the frame counts as expired. The deadline
/// comes from the message's entry, which overrides the listener's.
async fn a_call_is_cut_off_at_the_frame_deadline(snapshotter: &Snapshotter) {
    let message = "check-cut-off";
    let by_message = HashMap::from([(message.to_owned(), 50)]);
    let start = Instant::now();
    let statuses = burst("cut-off", message, Some(5000), by_message, 1, 300).await;
    let elapsed = start.elapsed();

    assert_eq!(statuses, [None], "the ACK carries no actions");
    assert_eq!(counters(snapshotter, message), (0, 1));
    assert!(
        elapsed < Duration::from_millis(250),
        "the ACK must follow the 50 ms deadline, took {elapsed:?}"
    );
}
