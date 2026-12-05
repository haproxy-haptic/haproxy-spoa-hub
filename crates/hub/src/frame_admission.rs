//! Plugin slots a NOTIFY frame reserves before its connection reads on.
//!
//! A connection's read loop takes one slot of each plugin the frame starts with
//! (the first execution group of its first handled message) from that plugin's
//! own admission semaphore — the same fixed or adaptive limit (ADR-0002) dispatch
//! would otherwise admit against. While it waits for a slot the loop stops
//! reading, so a burst waits in `HAProxy`'s buffers (backpressure) rather than in
//! the hub, and the hub reads as many frames as its plugins can run. A frame no
//! longer reaches its first plugin only to find it full and be answered
//! `overloaded`.
//!
//! The wait for a slot is bounded like a queued call: by the plugin's
//! `queue_timeout_ms` when set, otherwise by its `timeout_ms`. A plugin whose
//! calls hang keeps its slots, and without the bound one connection would stop
//! reading for good. When the bound passes the frame goes ahead without that
//! slot and dispatch admits the call as usual, so the request gets a verdict
//! (`overloaded`) instead of waiting out `HAProxy`'s processing timeout.
//!
//! Slots are taken one plugin at a time in name order and never more than one
//! per plugin per frame, so two read loops cannot each hold a slot the other is
//! waiting for, and a frame never waits for more slots than an adaptive limit
//! that shrank to one can grant. Only the first message's plugins are reserved,
//! and dispatch takes their slots as soon as the frame starts, so no slot sits
//! idle behind other work of the frame.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use spop::{SpopFrame, frame::FramePayload};
use tokio::{sync::OwnedSemaphorePermit, time::Instant};

use crate::registry::{PluginAdmission, PluginRegistry};

/// The slots one frame holds. Dispatch takes each slot for the plugin's first
/// call; slots left unused (a skipped plugin) are returned when this drops.
pub struct FrameAdmission {
    slots: Vec<Slot>,
    /// When the frame started waiting; each slot's bound counts from here.
    waiting_since: Option<Instant>,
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
    #[must_use]
    pub fn for_frame(frame: &dyn SpopFrame, registry: &PluginRegistry) -> Self {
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
    /// the frame started waiting. Cancel-safe: a slot taken before the future is
    /// dropped stays held, so a later call resumes where it left.
    pub async fn reserve(&mut self) {
        let since = *self.waiting_since.get_or_insert_with(Instant::now);
        for slot in self.slots.iter_mut().filter(|slot| !slot.settled) {
            let acquire = Arc::clone(&slot.admission.permits).acquire_owned();
            // A closed semaphore never grants a slot and an expired bound gives
            // up on it; dispatch then admits the call itself.
            if let Ok(Ok(permit)) = tokio::time::timeout_at(since + slot.max_wait, acquire).await {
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

    /// A frame with nothing to reserve (no plugin handles its messages).
    #[must_use]
    pub fn none() -> Self {
        Self {
            slots: Vec::new(),
            waiting_since: None,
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
        let admission = FrameAdmission::for_frame(notify(messages).as_ref(), &registry);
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
        assert!(reserved(&["unknown"]).is_empty());
    }

    #[tokio::test]
    async fn a_full_plugin_makes_the_frame_wait_and_unused_slots_return() {
        let registry = registry(1);
        let frame = notify(&["m1"]);
        let mut first = FrameAdmission::for_frame(frame.as_ref(), &registry);
        assert!(first.try_reserve(), "free slots are taken at once");

        let mut second = FrameAdmission::for_frame(frame.as_ref(), &registry);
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
        let mut hung = FrameAdmission::for_frame(frame.as_ref(), &registry);
        assert!(hung.try_reserve());

        let mut waiting = FrameAdmission::for_frame(frame.as_ref(), &registry);
        assert!(!waiting.try_reserve());
        let started = std::time::Instant::now();
        tokio::time::timeout(std::time::Duration::from_secs(1), waiting.reserve())
            .await
            .expect("the wait is bounded by the plugin timeout");
        assert!(started.elapsed() >= std::time::Duration::from_millis(90));
        assert!(waiting.take("a").is_none(), "no slot was granted");
        drop(hung);
    }
}
