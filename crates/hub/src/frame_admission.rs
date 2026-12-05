//! Plugin slots a NOTIFY frame reserves before its connection reads on.
//!
//! A connection's read loop takes, for each plugin the frame's messages start
//! with, one slot of that plugin's own admission semaphore — the same fixed or
//! adaptive limit (ADR-0002) dispatch would otherwise admit against. While a slot
//! is taken the loop stops reading, so the burst waits in `HAProxy`'s buffers
//! (backpressure) rather than in the hub, and the hub reads exactly as many
//! frames as its plugins can run. A frame never reaches its first plugin only to
//! find it full and be answered `overloaded`.
//!
//! Slots are taken one plugin at a time in name order and never more than one
//! per plugin per frame, so two read loops cannot each hold a slot the other is
//! waiting for, and a frame never waits for more slots than an adaptive limit
//! that shrank to one can grant.

use std::{collections::BTreeMap, sync::Arc};

use spop::{SpopFrame, frame::FramePayload};
use tokio::sync::OwnedSemaphorePermit;

use crate::registry::{PluginAdmission, PluginRegistry};

/// The slots one frame holds. Dispatch takes each slot for the plugin's first
/// call; slots left unused (a skipped plugin) are returned when this drops.
pub struct FrameAdmission {
    slots: Vec<Slot>,
}

struct Slot {
    plugin: String,
    admission: Arc<PluginAdmission>,
    permit: Option<OwnedSemaphorePermit>,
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
    /// each message `registry` has a plan for. Nothing is taken yet.
    #[must_use]
    pub fn for_frame(frame: &dyn SpopFrame, registry: &PluginRegistry) -> Self {
        let mut needed = BTreeMap::new();
        if let FramePayload::ListOfMessages(messages) = frame.payload() {
            for message in messages {
                let first_group = registry
                    .plan_for_message(message.name())
                    .and_then(|plan| plan.groups.first());
                for plugin in first_group.into_iter().flatten() {
                    if let Some(entry) = registry.get_plugin(plugin) {
                        needed
                            .entry(plugin.as_str())
                            .or_insert_with(|| Arc::clone(&entry.admission));
                    }
                }
            }
        }
        Self {
            slots: needed
                .into_iter()
                .map(|(plugin, admission)| Slot {
                    plugin: plugin.to_owned(),
                    admission,
                    permit: None,
                })
                .collect(),
        }
    }

    /// Take every slot that is free right now, in order. Returns `true` when the
    /// frame holds all of them, `false` when it has to wait for [`Self::reserve`].
    pub fn try_reserve(&mut self) -> bool {
        for slot in &mut self.slots {
            if slot.permit.is_none() {
                match Arc::clone(&slot.admission.permits).try_acquire_owned() {
                    Ok(permit) => slot.permit = Some(permit),
                    Err(tokio::sync::TryAcquireError::NoPermits) => return false,
                    // A closed semaphore never grants a slot; dispatch reports it.
                    Err(tokio::sync::TryAcquireError::Closed) => {}
                }
            }
        }
        true
    }

    /// Wait for the remaining slots, in order. Cancel-safe: a slot taken before
    /// the future is dropped stays held, so a later call resumes where it left.
    pub async fn reserve(&mut self) {
        for slot in &mut self.slots {
            if slot.permit.is_none() {
                // A closed semaphore never grants a slot; dispatch reports it.
                slot.permit = Arc::clone(&slot.admission.permits)
                    .acquire_owned()
                    .await
                    .ok();
            }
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
        Self { slots: Vec::new() }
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

    #[test]
    fn reserves_one_slot_per_first_plugin_in_name_order() {
        let registry = registry(4);
        let admission =
            FrameAdmission::for_frame(notify(&["m1", "m2", "unknown"]).as_ref(), &registry);
        let plugins: Vec<_> = admission.slots.iter().map(|s| s.plugin.as_str()).collect();
        assert_eq!(plugins, ["a", "b"], "each plugin once, sorted by name");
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
}
