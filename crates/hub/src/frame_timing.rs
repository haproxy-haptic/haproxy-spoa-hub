//! How long a NOTIFY frame spent in `HAProxy` before and after the hub.
//!
//! `HAProxy` starts a message's `timeout processing` when it starts processing
//! the message, before it has a connection to the hub. Opening and greeting a
//! connection, queueing the frame behind others and waiting for a scheduler all
//! come out of that timeout before the hub reads a byte, and the hub's own
//! measurements (`spoa_message_duration_seconds`, frame deadlines) start only at
//! the read. When `HAProxy` is short of time there, it gives up on frames the
//! hub reports as fast.
//!
//! A message that carries [`STARTED_ARG`] (`hub.started_us=date(0,us)`: when
//! `HAProxy` started processing it, in microseconds since the Unix epoch) makes
//! the hub record, labelled by the frame's first message the hub handles:
//!
//! - `spoa_frame_receive_delay_seconds`: from that start until the hub read the
//!   frame;
//! - `spoa_frame_reply_delay_seconds`: from that start until the hub flushed the
//!   frame's ACK, the time `HAProxy`'s `timeout processing` is compared with.
//!
//! The argument is wall-clock time, so the two only mean something when
//! `HAProxy` and the hub share a clock (same host). It is observability only:
//! frame deadlines still count from the read. Like every `hub.*` argument it
//! never reaches a plugin.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use metrics::Histogram;
use spop::{SpopFrame, frame::FramePayload, types::TypedDataRef};

use crate::registry::PluginRegistry;

/// Argument carrying when `HAProxy` started processing a message, in
/// microseconds since the Unix epoch.
pub const STARTED_ARG: &str = "hub.started_us";

/// When `HAProxy` started processing `frame`, which the hub read at `at`: the
/// earliest [`STARTED_ARG`] of its messages, never after `at`. `None` when no
/// message carries a usable one.
#[must_use]
pub fn started_at(frame: &dyn SpopFrame, at: Instant) -> Option<Instant> {
    started_at_from(frame, at, SystemTime::now())
}

fn started_at_from(frame: &dyn SpopFrame, at: Instant, now: SystemTime) -> Option<Instant> {
    let FramePayload::ListOfMessages(messages) = frame.payload() else {
        return None;
    };
    let us = messages
        .iter()
        .flat_map(|message| message.args())
        .filter(|(name, _)| *name == STARTED_ARG)
        .filter_map(|(_, value)| match value {
            TypedDataRef::Int64(us) => u64::try_from(us).ok(),
            TypedDataRef::UInt64(us) => Some(us),
            _ => None,
        })
        .min()?;
    let started = UNIX_EPOCH + Duration::from_micros(us);
    // How long before the read HAProxy started. A start the clock puts in the
    // future counts as none.
    let age = now
        .duration_since(started)
        .unwrap_or_default()
        .saturating_sub(at.elapsed());
    Some(at.checked_sub(age).unwrap_or(at))
}

/// A frame's start in `HAProxy`, kept until its ACK is flushed.
pub struct FrameTiming {
    started: Instant,
    reply_delay: Histogram,
}

impl FrameTiming {
    /// Record how long `frame` took to reach the hub, which read it at `at`,
    /// and keep its start for [`Self::replied`]. `None` when the frame has no
    /// start or none of its messages is one `registry` handles.
    #[must_use]
    pub fn received(frame: &dyn SpopFrame, at: Instant, registry: &PluginRegistry) -> Option<Self> {
        let FramePayload::ListOfMessages(messages) = frame.payload() else {
            return None;
        };
        let metrics = messages
            .iter()
            .find_map(|message| registry.message_metrics(message.name()))?;
        let started = started_at(frame, at)?;
        metrics
            .receive_delay
            .record(at.duration_since(started).as_secs_f64());
        Some(Self {
            started,
            reply_delay: metrics.reply_delay.clone(),
        })
    }

    /// Record that the frame's ACK has been flushed.
    pub fn replied(self) {
        self.reply_delay
            .record(self.started.elapsed().as_secs_f64());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spop::{
        frame::{FrameFlags, Message, Metadata},
        frames::notify::NotifyFrame,
        types::TypedData,
    };

    fn notify(messages: Vec<Message>) -> Box<dyn SpopFrame> {
        Box::new(NotifyFrame {
            metadata: Metadata {
                flags: FrameFlags::new(true, false),
                stream_id: 1,
                frame_id: 1,
            },
            messages,
        })
    }

    fn message(started: Option<TypedData>) -> Message {
        Message::new("m", started.map(|value| (STARTED_ARG, value)))
    }

    fn us(time: SystemTime) -> u64 {
        u64::try_from(time.duration_since(UNIX_EPOCH).unwrap().as_micros()).unwrap()
    }

    #[test]
    fn the_start_is_the_earliest_argument_before_the_read() {
        let now = SystemTime::now();
        let at = Instant::now();
        let ago = |ms| us(now - Duration::from_millis(ms));
        let frame = notify(vec![
            message(Some(TypedData::UInt64(ago(30)))),
            message(Some(TypedData::Int64(i64::try_from(ago(40)).unwrap()))),
        ]);
        let started = started_at_from(frame.as_ref(), at, now).expect("a start");
        let age = at.duration_since(started);
        assert!(
            age >= Duration::from_millis(39) && age <= Duration::from_millis(41),
            "{age:?}"
        );
    }

    #[test]
    fn a_start_after_the_read_counts_as_the_read() {
        let now = SystemTime::now();
        let at = Instant::now();
        let ahead = us(now + Duration::from_secs(5));
        let frame = notify(vec![message(Some(TypedData::UInt64(ahead)))]);
        assert_eq!(started_at_from(frame.as_ref(), at, now), Some(at));
    }

    #[test]
    fn frames_without_a_usable_start_have_none() {
        let at = Instant::now();
        let now = SystemTime::now();
        for frame in [
            notify(vec![message(None)]),
            notify(vec![message(Some(TypedData::String("1".into())))]),
            notify(vec![message(Some(TypedData::Int64(-1)))]),
        ] {
            assert_eq!(started_at_from(frame.as_ref(), at, now), None);
        }
    }
}
