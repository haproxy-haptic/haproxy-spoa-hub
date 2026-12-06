//! Plugin slots a NOTIFY frame reserves before it runs.
//!
//! Each frame takes one slot of each plugin it starts with (the first execution
//! group of its first handled message) from that plugin's own admission
//! semaphore — the same fixed or adaptive limit (ADR-0002) dispatch would
//! otherwise admit against. A frame that finds a plugin full waits for a slot in
//! the hub, in arrival order, while its connection goes on reading the frames
//! behind it, so their age counts from when the peer sent them. A burst runs as
//! fast as the plugins' slots free up, and a frame no longer reaches its first
//! plugin only to find it full and be answered `overloaded`.
//!
//! The wait for a slot is bounded like a queued call: by the plugin's
//! `queue_timeout_ms` when set, otherwise by its `timeout_ms`, so a plugin whose
//! calls hang can't hold frames for good. When the bound passes the frame goes
//! ahead without that slot and dispatch admits the call as usual, so the request
//! gets a verdict (`overloaded`) instead of waiting out `HAProxy`'s processing
//! timeout.
//!
//! Slots are taken one plugin at a time in name order and never more than one
//! per plugin per frame, so two waiting frames cannot each hold a slot the other
//! is waiting for, and a frame never waits for more slots than an adaptive limit
//! that shrank to one can grant. Only the first message's plugins are reserved,
//! and dispatch takes their slots as soon as the frame starts, so no slot sits
//! idle behind other work of the frame.
//!
//! A frame also carries its deadline: when `HAProxy` stops waiting for its ACK
//! (the listener's `frame_deadline_ms`, counted from when the hub read the frame).
//! The wait for a slot ends there at the latest, and dispatch evaluates nothing
//! for a frame past it.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use spop::{SpopFrame, frame::FramePayload};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

use crate::registry::{PluginAdmission, PluginRegistry};

/// How long `HAProxy` waits for a frame's ACK: a listener's `frame_deadline_ms`
/// and `frame_deadline_ms_by_message`.
#[derive(Debug, Default)]
pub struct FrameDeadlines {
    default: Option<Duration>,
    by_message: HashMap<String, Option<Duration>>,
}

fn enabled(ms: u64) -> Option<Duration> {
    (ms > 0).then(|| Duration::from_millis(ms))
}

impl FrameDeadlines {
    /// Deadlines from a listener's settings; 0 disables one.
    #[must_use]
    pub fn new(default_ms: Option<u64>, by_message_ms: &HashMap<String, u64>) -> Self {
        Self {
            default: default_ms.and_then(enabled),
            by_message: by_message_ms
                .iter()
                .map(|(message, &ms)| (message.clone(), enabled(ms)))
                .collect(),
        }
    }

    /// How long `HAProxy` waits for `frame`: the longest of its messages'
    /// deadlines, `None` when one of them has none.
    #[must_use]
    pub fn for_frame(&self, frame: &dyn SpopFrame) -> Option<Duration> {
        if self.by_message.is_empty() {
            return self.default;
        }
        let FramePayload::ListOfMessages(messages) = frame.payload() else {
            return self.default;
        };
        let mut longest = None;
        for message in messages {
            let deadline = self
                .by_message
                .get(message.name())
                .copied()
                .unwrap_or(self.default)?;
            longest = longest.max(Some(deadline));
        }
        longest.or(self.default)
    }
}

/// The slots one frame holds. Dispatch takes each slot for the plugin's first
/// call; slots left unused (a skipped plugin) are returned when this drops.
pub struct FrameAdmission {
    slots: Vec<Slot>,
    /// When the frame started waiting; each slot's bound counts from here.
    waiting_since: Option<Instant>,
    /// When `HAProxy` stops waiting for the frame's ACK, if the listener sets it.
    deadline: Option<Instant>,
}

struct Slot {
    plugin: String,
    admission: Arc<PluginAdmission>,
    /// The longest this frame waits for the slot.
    max_wait: Duration,
    permit: Option<OwnedSemaphorePermit>,
    /// The slot was taken, or the frame stopped waiting for it.
    settled: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(permit) = self.permit.take() {
            self.admission.release(permit);
        }
    }
}

impl FrameAdmission {
    /// The slots `frame` needs: one per plugin in the first execution group of
    /// the first message `registry` has a plan for. Nothing is taken yet.
    /// `deadline` is when `HAProxy` stops waiting for the frame's ACK.
    #[must_use]
    pub fn for_frame(
        frame: &dyn SpopFrame,
        registry: &PluginRegistry,
        deadline: Option<Instant>,
    ) -> Self {
        let mut needed = BTreeMap::new();
        if let FramePayload::ListOfMessages(messages) = frame.payload() {
            let first_group = messages
                .iter()
                .find_map(|message| registry.plan_for_message(message.name()))
                .and_then(|plan| plan.groups.first());
            for plugin in first_group.into_iter().flatten() {
                if let Some(entry) = registry.get_plugin(plugin) {
                    let max_wait = entry
                        .admission
                        .queue_timeout
                        .map_or(entry.timeout, |queue| queue.min(entry.timeout));
                    needed.insert(plugin.as_str(), (Arc::clone(&entry.admission), max_wait));
                }
            }
        }
        Self {
            slots: needed
                .into_iter()
                .map(|(plugin, (admission, max_wait))| Slot {
                    plugin: plugin.to_owned(),
                    admission,
                    max_wait,
                    permit: None,
                    settled: false,
                })
                .collect(),
            waiting_since: None,
            deadline,
        }
    }

    /// Take every slot that is free right now, in order. Returns `true` when the
    /// frame holds all of them, `false` when it has to wait for [`Self::reserve`].
    pub fn try_reserve(&mut self) -> bool {
        for slot in self.slots.iter_mut().filter(|slot| !slot.settled) {
            match Arc::clone(&slot.admission.permits).try_acquire_owned() {
                Ok(permit) => slot.permit = Some(permit),
                Err(tokio::sync::TryAcquireError::NoPermits) => return false,
                // A closed semaphore never grants a slot; dispatch reports it.
                Err(tokio::sync::TryAcquireError::Closed) => {}
            }
            slot.settled = true;
        }
        true
    }

    /// Wait for the remaining slots, in order, each at most its bound from when
    /// the frame started waiting and never past the frame's deadline.
    /// Cancel-safe: a slot taken before the future is dropped stays held, so a
    /// later call resumes where it left.
    pub async fn reserve(&mut self) {
        let since = *self.waiting_since.get_or_insert_with(Instant::now);
        for slot in self.slots.iter_mut().filter(|slot| !slot.settled) {
            let acquire = Arc::clone(&slot.admission.permits).acquire_owned();
            let bound = self.deadline.map_or(since + slot.max_wait, |deadline| {
                deadline.min(since + slot.max_wait)
            });
            // A closed semaphore never grants a slot and an expired bound gives
            // up on it; dispatch then admits the call itself, or drops an
            // expired frame.
            if let Ok(Ok(permit)) = tokio::time::timeout_at(bound, acquire).await {
                slot.permit = Some(permit);
            }
            slot.settled = true;
        }
    }

    /// Hand the reserved slot for `plugin` to its first call, if one is held.
    pub(crate) fn take(&mut self, plugin: &str) -> Option<OwnedSemaphorePermit> {
        self.slots
            .iter_mut()
            .find(|slot| slot.plugin == plugin)
            .and_then(|slot| slot.permit.take())
    }

    /// When `HAProxy` stops waiting for the frame's ACK, if the listener sets it.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Whether `HAProxy` has stopped waiting for the frame's ACK.
    #[must_use]
    pub fn expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// A frame with nothing to reserve (no plugin handles its messages) and no
    /// deadline.
    #[must_use]
    pub fn none() -> Self {
        Self {
            slots: Vec::new(),
            waiting_since: None,
            deadline: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{load_test_plugins, plugin_config};
    use spop::{
        frame::{FrameFlags, Message, Metadata},
        frames::notify::NotifyFrame,
        types::TypedData,
    };

    fn notify(messages: &[&str]) -> Box<dyn SpopFrame> {
        Box::new(NotifyFrame {
            metadata: Metadata {
                flags: FrameFlags::new(true, false),
                stream_id: 1,
                frame_id: 1,
            },
            messages: messages
                .iter()
                .map(|name| Message::new(name, std::iter::empty::<(&str, TypedData)>()))
                .collect(),
        })
    }

    fn registry(limit: usize) -> PluginRegistry {
        let mut a = plugin_config("a", "libnoop_plugin.so", &["m1", "m2"], 100);
        a.max_concurrency = Some(limit);
        let mut b = plugin_config("b", "libnoop_plugin.so", &["m1"], 100);
        b.max_concurrency = Some(limit);
        PluginRegistry::build(load_test_plugins(&[b, a], 100)).unwrap()
    }

    fn reserved(messages: &[&str]) -> Vec<String> {
        let registry = registry(4);
        let admission = FrameAdmission::for_frame(notify(messages).as_ref(), &registry, None);
        admission.slots.iter().map(|s| s.plugin.clone()).collect()
    }

    #[test]
    fn reserves_the_first_handled_message_s_plugins_in_name_order() {
        assert_eq!(reserved(&["m1"]), ["a", "b"], "sorted by name");
        assert_eq!(
            reserved(&["unknown", "m2", "m1"]),
            ["a"],
            "only the first message with a plan"
        );
        let unreserved = reserved(&["unknown"]);
        assert!(unreserved.is_empty(), "{unreserved:?}");
    }

    #[tokio::test]
    async fn a_full_plugin_makes_the_frame_wait_and_unused_slots_return() {
        let registry = registry(1);
        let frame = notify(&["m1"]);
        let mut first = FrameAdmission::for_frame(frame.as_ref(), &registry, None);
        assert!(first.try_reserve(), "free slots are taken at once");

        let mut second = FrameAdmission::for_frame(frame.as_ref(), &registry, None);
        assert!(!second.try_reserve(), "a full plugin holds the frame back");
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(20), second.reserve());
        assert!(
            waiting.await.is_err(),
            "no slot while the first frame holds it"
        );

        let used = first.take("a").expect("slot for a");
        drop(used);
        drop(first); // returns b's unused slot
        tokio::time::timeout(std::time::Duration::from_secs(1), second.reserve())
            .await
            .expect("slots return when the first frame finishes");
        assert!(second.take("a").is_some() && second.take("b").is_some());
    }

    /// A plugin whose calls hang keeps its slots. The frame stops waiting after
    /// the plugin's timeout (100 ms here) and goes ahead without the slot, so
    /// dispatch can answer it instead of the connection stalling.
    #[tokio::test]
    async fn the_wait_for_a_slot_ends_at_the_plugin_timeout() {
        let registry = registry(1);
        let frame = notify(&["m1"]);
        let mut hung = FrameAdmission::for_frame(frame.as_ref(), &registry, None);
        assert!(hung.try_reserve());

        let mut waiting = FrameAdmission::for_frame(frame.as_ref(), &registry, None);
        assert!(!waiting.try_reserve());
        let started = std::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting.reserve())
            .await
            .expect("the wait is bounded by the plugin timeout");
        assert!(started.elapsed() >= std::time::Duration::from_millis(90));
        assert!(waiting.take("a").is_none(), "no slot was granted");
        drop(hung);
    }

    #[test]
    fn a_frame_s_deadline_is_the_longest_of_its_messages() {
        let ms = Duration::from_millis;
        let by_message = HashMap::from([
            ("fast".to_owned(), 100),
            ("slow".to_owned(), 300),
            ("off".to_owned(), 0),
        ]);
        let deadlines = FrameDeadlines::new(Some(200), &by_message);
        let of = |messages: &[&str]| deadlines.for_frame(notify(messages).as_ref());
        assert_eq!(of(&["fast"]), Some(ms(100)));
        assert_eq!(of(&["fast", "slow"]), Some(ms(300)));
        assert_eq!(of(&["fast", "other"]), Some(ms(200)), "listener default");
        assert_eq!(of(&["fast", "off"]), None, "0 disables it");

        let only_default = FrameDeadlines::new(Some(200), &HashMap::new());
        assert_eq!(
            only_default.for_frame(notify(&["x"]).as_ref()),
            Some(ms(200))
        );
        let by_message_only = FrameDeadlines::new(None, &by_message);
        assert_eq!(by_message_only.for_frame(notify(&["other"]).as_ref()), None);
        assert_eq!(
            FrameDeadlines::default().for_frame(notify(&["fast"]).as_ref()),
            None
        );
    }

    /// A frame stops waiting for a slot at its deadline, before the plugin's
    /// timeout, and reports itself expired.
    #[tokio::test]
    async fn the_wait_for_a_slot_ends_at_the_frame_deadline() {
        let registry = registry(1);
        let frame = notify(&["m1"]);
        let mut held = FrameAdmission::for_frame(frame.as_ref(), &registry, None);
        assert!(held.try_reserve());

        let deadline = Instant::now() + std::time::Duration::from_millis(20);
        let mut waiting = FrameAdmission::for_frame(frame.as_ref(), &registry, Some(deadline));
        assert!(!waiting.try_reserve());
        assert!(!waiting.expired());
        tokio::time::timeout(std::time::Duration::from_millis(80), waiting.reserve())
            .await
            .expect("the wait ends at the frame deadline, not the 100 ms plugin timeout");
        assert!(waiting.expired());
        assert!(waiting.take("a").is_none(), "no slot was granted");
        drop(held);
    }
}
