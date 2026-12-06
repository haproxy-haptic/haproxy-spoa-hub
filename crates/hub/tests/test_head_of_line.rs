//! Frames pipelined behind a frame that waits for a full plugin are still read
//! when the peer sends them, so their age counts from then (issue #27).
//!
//! `HAProxy` multiplexes many streams over a few SPOP connections and starts
//! each frame's `timeout processing` when it sends the frame. If the hub stopped
//! reading a connection while one frame waited for a plugin slot, every frame
//! behind it would sit unread in the socket while its timeout ran, then look
//! fresh to the hub, be evaluated, and be answered after `HAProxy` gave up.
//!
//! The delay plugin admits one call at a time and each call sleeps 20 ms, so a
//! burst of 20 frames needs 400 ms, well past the 150 ms deadline. Each frame
//! carries 2 KiB of headers like a real request, so the burst does not fit into
//! one socket read. The test taps the hub's side of the socket to see when each
//! frame's last byte was read.
mod common;

use std::{
    collections::HashMap,
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use haproxy_spoa_hub::frame_admission::FrameDeadlines;
use spop::types::TypedData;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const FRAMES: usize = 20;
const DELAY_MS: u32 = 20;
const DEADLINE: Duration = Duration::from_millis(150);
/// Time a frame may sit in the socket before the hub reads it, or an ACK may
/// take to reach the peer, on a busy test host.
const SLACK: Duration = Duration::from_millis(40);

/// A stream that records the stream offset after every read and write.
struct Tap<S> {
    inner: S,
    reads: Arc<Mutex<Vec<(u64, Instant)>>>,
    read: u64,
    written: Arc<Mutex<u64>>,
}

impl<S> Tap<S> {
    fn new(inner: S) -> Self {
        Self {
            inner,
            reads: Arc::default(),
            read: 0,
            written: Arc::default(),
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Tap<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = (buf.filled().len() - before) as u64;
        if n > 0 {
            self.read += n;
            let read = self.read;
            self.reads.lock().unwrap().push((read, Instant::now()));
        }
        polled
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Tap<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = polled {
            *self.written.lock().unwrap() += n as u64;
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct Frame {
    written: Instant,
    read: Instant,
    acked: Instant,
    status: Option<String>,
}

/// Pipeline the burst on one connection and return, per frame, when it was
/// written, when the hub read its last byte, when its ACK arrived, and its
/// `delay.__status` (`None` for an ACK without actions).
async fn burst() -> Vec<Frame> {
    let socket_path = common::unique_sock("head-of-line");
    let mut cfg = common::delay_config("delay", "check-request", 2000);
    cfg.max_concurrency = Some(1);
    let registry = common::build_registry(&[cfg]);
    let deadlines = Arc::new(FrameDeadlines::new(
        Some(u64::try_from(DEADLINE.as_millis()).unwrap()),
        &HashMap::new(),
    ));

    let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
    let client_stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
    let hub_stream = Tap::new(listener.accept().await.unwrap().0);
    let hub_reads = Arc::clone(&hub_stream.reads);
    let server = tokio::spawn(haproxy_spoa_hub::connection::handle_connection(
        hub_stream, registry, deadlines,
    ));

    let client_stream = Tap::new(client_stream);
    let client_written = Arc::clone(&client_stream.written);
    let mut client = common::spop_client::SpopClient::handshake(client_stream)
        .await
        .expect("handshake failed");

    let args = HashMap::from([
        ("delay_ms".to_string(), TypedData::UInt32(DELAY_MS)),
        ("headers".to_string(), TypedData::Binary(vec![b'h'; 2048])),
    ]);
    let mut sent = Vec::with_capacity(FRAMES);
    for i in 1..=FRAMES as u64 {
        client
            .write_notify(i, i, "check-request", &args)
            .await
            .unwrap();
        client.flush().await.unwrap();
        sent.push((*client_written.lock().unwrap(), Instant::now()));
    }
    let mut acks = vec![None; FRAMES];
    for _ in 0..FRAMES {
        let ack = client.read_ack().await.unwrap();
        let status = match ack.find_var("delay.__status") {
            Some(TypedData::String(s)) => Some(s.clone()),
            None => None,
            other => Some(format!("{other:?}")),
        };
        acks[usize::try_from(ack.frame_id - 1).unwrap()] = Some((Instant::now(), status));
    }

    client.disconnect().await.ok();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    let _ = std::fs::remove_file(&socket_path);

    let reads = hub_reads.lock().unwrap();
    sent.into_iter()
        .zip(acks)
        .map(|((end, written), ack)| {
            let read = reads
                .iter()
                .find(|(read_end, _)| *read_end >= end)
                .expect("the hub read every frame")
                .1;
            let (acked, status) = ack.expect("every frame is ACKed");
            Frame {
                written,
                read,
                acked,
                status,
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_behind_a_full_plugin_are_read_and_expire_on_time() {
    let frames = burst().await;
    let start = frames[0].written;
    let ms = |t: Instant| t.duration_since(start).as_millis();
    let report: Vec<String> = frames
        .iter()
        .enumerate()
        .map(|(i, f)| {
            format!(
                "frame {:>2}: written {:>3} ms, read {:>3} ms, acked {:>3} ms, {:?}",
                i + 1,
                ms(f.written),
                ms(f.read),
                ms(f.acked),
                f.status
            )
        })
        .collect();
    let report = report.join("\n");

    for (i, frame) in frames.iter().enumerate() {
        assert!(
            frame.read <= frame.written + SLACK,
            "frame {} sat unread in the socket behind the full plugin:\n{report}",
            i + 1
        );
        if frame.status.is_some() {
            assert!(
                frame.acked <= frame.written + DEADLINE + SLACK,
                "frame {} was evaluated after the peer stopped waiting for it:\n{report}",
                i + 1
            );
        }
    }
    assert_eq!(
        frames[0].status.as_deref(),
        Some("ok"),
        "the first frame runs at once:\n{report}"
    );
    let evaluated = frames.iter().filter(|f| f.status.is_some()).count();
    assert!(
        frames[..evaluated].iter().all(|f| f.status.is_some()),
        "waiting frames get the plugin in arrival order:\n{report}"
    );
    assert!(
        evaluated < FRAMES,
        "the plugin cannot serve the whole burst within the deadline:\n{report}"
    );
    println!("{report}");
}

/// At most 256 frames of a connection wait for a slot. The frames beyond them
/// go ahead without one and get the plugin's `overloaded` verdict at once,
/// while the waiting frames keep their place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frames_beyond_the_waiting_cap_are_answered_overloaded_at_once() {
    const WAITING_CAP: u64 = 256;
    const BURST: u64 = WAITING_CAP + 44;
    let socket_path = common::unique_sock("waiting-cap");
    // Frame 1 runs for 300 ms. The waiting frames give up on the slot after the
    // plugin's 400 ms timeout, except frame 2, which gets it at 300 ms.
    let mut cfg = common::delay_config("delay", "check-cap", 400);
    cfg.max_concurrency = Some(1);
    let registry = common::build_registry(&[cfg]);
    let (mut client, server) = common::start_server_and_connect(&socket_path, registry).await;

    let args = HashMap::from([("delay_ms".to_string(), TypedData::UInt32(300))]);
    let start = Instant::now();
    for i in 1..=BURST {
        client.write_notify(i, i, "check-cap", &args).await.unwrap();
    }
    client.flush().await.unwrap();
    let mut early = Vec::new();
    for _ in 0..BURST {
        let ack = client.read_ack().await.unwrap();
        if start.elapsed() < Duration::from_millis(200) {
            let status = match ack.find_var("delay.__status") {
                Some(TypedData::String(s)) => s.clone(),
                other => format!("{other:?}"),
            };
            early.push((ack.frame_id, status));
        }
    }

    let mut answered: Vec<u64> = early.iter().map(|(id, _)| *id).collect();
    answered.sort_unstable();
    assert_eq!(
        answered,
        (WAITING_CAP + 2..=BURST).collect::<Vec<_>>(),
        "only the frames beyond the cap are answered before the plugin frees up"
    );
    assert!(
        early.iter().all(|(_, status)| status == "overloaded"),
        "frames beyond the cap get the overloaded verdict, got {early:?}"
    );

    common::cleanup(client, server, Some(&socket_path)).await;
}
