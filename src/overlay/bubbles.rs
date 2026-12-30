//! Floating, dismissible, replyable on-screen message bubbles with multi-agent
//! ownership isolation and deterministic reply routing back to the originating agent.

use std::collections::{HashMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Visual tone for a dismissible on-screen message bubble.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubbleTone {
    #[default]
    Info,
    Attention,
    Urgent,
}

/// Delivery readiness of the agent owning an on-screen message bubble.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BubbleAgentStatus {
    /// Agent is actively blocked in `wait_reply` — user reply wakes it immediately.
    Waiting,
    /// Agent is connected / mid-run — user reply piggybacks onto its next DeskDive call.
    #[default]
    Active,
    /// Agent ended its turn or disconnected — reply queues, copies to clipboard, and offers "Open <App>".
    Idle,
}

/// One user reply submitted from a floating message bubble, routed back exclusively
/// to the bubble's originating `owner_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BubbleReply {
    pub bubble_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    pub text: String,
    /// Unix epoch milliseconds when the reply was submitted.
    pub sent_at_ms: u64,
    /// Delivery path taken: `"delivered_live"`, `"queued"`, or `"idle"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

/// Structured push parameters for multi-agent replyable bubbles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BubblePushSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub tone: BubbleTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default)]
    pub status: BubbleAgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_hook: Option<String>,
}

/// One floating, click-to-dismiss, replyable on-screen message bubble.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageBubble {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub tone: BubbleTone,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_label: Option<String>,
    #[serde(default)]
    pub status: BubbleAgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_app_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reply: Option<String>,
}

pub const MAX_MESSAGE_BUBBLES: usize = 5;
const MAX_PENDING_REPLIES_PER_OWNER: usize = 64;
const MAX_REMEMBERED_OWNERS: usize = 64;

#[derive(Clone, Debug)]
struct BubbleOwnerMeta {
    owner_id: Option<String>,
    agent_label: Option<String>,
    status: BubbleAgentStatus,
}

fn epoch_millis_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Bounded FIFO store of active on-screen message bubbles with multi-agent ownership
/// isolation and deterministic reply routing back to the originating agent.
#[derive(Clone, Debug, Default)]
pub struct MessageBubbleStore {
    next_id: u64,
    bubbles: Vec<MessageBubble>,
    recent_owners: HashMap<String, BubbleOwnerMeta>,
    recent_order: VecDeque<String>,
    pending_replies: HashMap<String, Vec<BubbleReply>>,
    owner_hooks: HashMap<String, String>,
}

impl MessageBubbleStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&mut self, base: Option<&str>) -> String {
        loop {
            self.next_id += 1;
            let candidate = match base {
                Some(prefix) => format!("{prefix}-{}", self.next_id),
                None => format!("bubble-{}", self.next_id),
            };
            if !self.bubbles.iter().any(|b| b.id == candidate) {
                return candidate;
            }
        }
    }

    fn remember_owner(&mut self, bubble: &MessageBubble) {
        if !self.recent_owners.contains_key(&bubble.id) {
            self.recent_order.push_back(bubble.id.clone());
            while self.recent_order.len() > MAX_REMEMBERED_OWNERS {
                if let Some(oldest) = self.recent_order.pop_front() {
                    self.recent_owners.remove(&oldest);
                }
            }
        }
        self.recent_owners.insert(
            bubble.id.clone(),
            BubbleOwnerMeta {
                owner_id: bubble.owner_id.clone(),
                agent_label: bubble.agent_label.clone(),
                status: bubble.status,
            },
        );
    }

    pub fn push(
        &mut self,
        id: Option<String>,
        title: Option<String>,
        body: impl Into<String>,
        tone: BubbleTone,
    ) -> Option<MessageBubble> {
        self.push_owned(BubblePushSpec {
            id,
            title,
            body: body.into(),
            tone,
            ..Default::default()
        })
    }

    pub fn push_owned(&mut self, spec: BubblePushSpec) -> Option<MessageBubble> {
        let body = spec.body.trim().to_owned();
        if body.is_empty() {
            return None;
        }
        let title = spec
            .title
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let owner_id = spec
            .owner_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let agent_label = spec
            .agent_label
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let parent_app_name = spec
            .parent_app_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let (Some(owner), Some(hook)) = (
            owner_id.as_ref(),
            spec.reply_hook
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            self.owner_hooks.insert(owner.clone(), hook.to_owned());
        }

        let requested_id = spec
            .id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        // Prevent cross-agent ID collisions: if Agent B supplies an explicit ID already owned
        // by Agent A, disambiguate it rather than overwriting Agent A's card.
        let id = match requested_id {
            Some(req_id) => {
                let conflict = self.bubbles.iter().any(|b| {
                    b.id == req_id
                        && b.owner_id.is_some()
                        && owner_id.is_some()
                        && b.owner_id != owner_id
                });
                if conflict {
                    self.alloc_id(Some(&req_id))
                } else {
                    req_id
                }
            }
            None => self.alloc_id(None),
        };

        let existing_last_reply = self
            .bubbles
            .iter()
            .find(|b| b.id == id && b.owner_id == owner_id)
            .and_then(|b| b.last_reply.clone());

        let bubble = MessageBubble {
            id: id.clone(),
            title,
            body,
            tone: spec.tone,
            owner_id,
            agent_label,
            status: spec.status,
            parent_app_pid: spec.parent_app_pid,
            parent_app_name,
            last_reply: existing_last_reply,
        };
        if let Some(pos) = self.bubbles.iter().position(|b| b.id == id) {
            self.bubbles[pos] = bubble.clone();
        } else {
            self.bubbles.push(bubble.clone());
            while self.bubbles.len() > MAX_MESSAGE_BUBBLES {
                self.bubbles.remove(0);
            }
        }
        self.remember_owner(&bubble);
        Some(bubble)
    }

    pub fn dismiss(&mut self, id: Option<&str>) -> usize {
        self.dismiss_owned(id, None).unwrap_or(0)
    }

    /// Dismiss one bubble or clear all bubbles, enforcing `owner_id` isolation when called by
    /// an agent (`owner_id = Some(...)`). Local user HUD clicks pass `owner_id = None`.
    pub fn dismiss_owned(
        &mut self,
        id: Option<&str>,
        owner_id: Option<&str>,
    ) -> Result<usize, String> {
        let owner = owner_id.map(str::trim).filter(|s| !s.is_empty());
        match id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(target) => {
                if let Some(caller) = owner
                    && let Some(existing) = self.bubbles.iter().find(|b| b.id == target)
                    && let Some(bubble_owner) = existing.owner_id.as_deref()
                    && bubble_owner != caller
                {
                    return Err(format!("Bubble '{target}' is owned by another agent"));
                }
                let before = self.bubbles.len();
                self.bubbles.retain(|b| b.id != target);
                Ok(before - self.bubbles.len())
            }
            None => {
                let before = self.bubbles.len();
                match owner {
                    Some(caller) => self
                        .bubbles
                        .retain(|b| b.owner_id.as_deref() != Some(caller)),
                    None => self.bubbles.clear(),
                }
                Ok(before - self.bubbles.len())
            }
        }
    }

    /// Verify that `owner_id` is allowed to wait on / read replies for `bubble_id`.
    pub fn verify_owner(&self, bubble_id: &str, owner_id: &str) -> Result<(), String> {
        let target = bubble_id.trim();
        let caller = owner_id.trim();
        if let Some(existing) = self.bubbles.iter().find(|b| b.id == target) {
            if let Some(bubble_owner) = existing.owner_id.as_deref()
                && bubble_owner != caller
            {
                return Err(format!("Bubble '{target}' is owned by another agent"));
            }
            return Ok(());
        }
        if let Some(meta) = self.recent_owners.get(target) {
            if let Some(bubble_owner) = meta.owner_id.as_deref()
                && bubble_owner != caller
            {
                return Err(format!("Bubble '{target}' is owned by another agent"));
            }
            return Ok(());
        }
        Err(format!("Unknown bubble '{target}'"))
    }

    pub fn set_bubble_status(
        &mut self,
        bubble_id: &str,
        owner_id: Option<&str>,
        status: BubbleAgentStatus,
    ) -> bool {
        let target = bubble_id.trim();
        let caller = owner_id.map(str::trim).filter(|s| !s.is_empty());
        let mut changed = false;
        for b in &mut self.bubbles {
            if b.id == target
                && (caller.is_none() || b.owner_id.is_none() || b.owner_id.as_deref() == caller)
                && b.status != status
            {
                b.status = status;
                changed = true;
            }
        }
        if let Some(meta) = self.recent_owners.get_mut(target)
            && (caller.is_none() || meta.owner_id.is_none() || meta.owner_id.as_deref() == caller)
        {
            meta.status = status;
        }
        changed
    }

    pub fn set_owner_status(&mut self, owner_id: &str, status: BubbleAgentStatus) -> bool {
        let caller = owner_id.trim();
        if caller.is_empty() {
            return false;
        }
        let mut changed = false;
        for b in &mut self.bubbles {
            if b.owner_id.as_deref() == Some(caller) && b.status != status {
                b.status = status;
                changed = true;
            }
        }
        for meta in self.recent_owners.values_mut() {
            if meta.owner_id.as_deref() == Some(caller) {
                meta.status = status;
            }
        }
        changed
    }

    /// Record a user reply for `bubble_id`. Routes exclusively to the bubble's originating
    /// `owner_id`. When `delivered_live` is false (no blocked `wait_reply` waiter), buffers
    /// the reply in `pending_replies[owner_id]` for the agent's next tool call / `take_replies`.
    /// Returns `(reply, optional_reply_hook_for_owner)`.
    pub fn submit_reply(
        &mut self,
        bubble_id: &str,
        text: &str,
        delivered_live: bool,
    ) -> Option<(BubbleReply, Option<String>)> {
        let target = bubble_id.trim();
        let trimmed = text.trim();
        if target.is_empty() || trimmed.is_empty() {
            return None;
        }
        let meta = if let Some(b) = self.bubbles.iter_mut().find(|b| b.id == target) {
            b.last_reply = Some(trimmed.to_owned());
            BubbleOwnerMeta {
                owner_id: b.owner_id.clone(),
                agent_label: b.agent_label.clone(),
                status: b.status,
            }
        } else {
            self.recent_owners.get(target)?.clone()
        };

        let delivery = if delivered_live {
            "delivered_live"
        } else if meta.status == BubbleAgentStatus::Idle {
            "idle"
        } else {
            "queued"
        };

        let reply = BubbleReply {
            bubble_id: target.to_owned(),
            owner_id: meta.owner_id.clone(),
            agent_label: meta.agent_label,
            text: trimmed.to_owned(),
            sent_at_ms: epoch_millis_now(),
            delivery: Some(delivery.to_owned()),
        };

        let hook = meta
            .owner_id
            .as_deref()
            .and_then(|o| self.owner_hooks.get(o).cloned());

        if !delivered_live {
            let key = meta
                .owner_id
                .clone()
                .unwrap_or_else(|| "__unowned__".to_owned());
            let queue = self.pending_replies.entry(key).or_default();
            queue.push(reply.clone());
            while queue.len() > MAX_PENDING_REPLIES_PER_OWNER {
                queue.remove(0);
            }
        }
        Some((reply, hook))
    }

    /// Drain pending replies addressed to `owner_id`, optionally filtered to one `bubble_id`.
    pub fn take_replies(&mut self, owner_id: &str, bubble_id: Option<&str>) -> Vec<BubbleReply> {
        let key = owner_id.trim();
        if key.is_empty() {
            return Vec::new();
        }
        let filter = bubble_id.map(str::trim).filter(|s| !s.is_empty());
        let Some(queue) = self.pending_replies.get_mut(key) else {
            return Vec::new();
        };
        let taken = match filter {
            Some(target) => {
                let mut matched = Vec::new();
                let mut remaining = Vec::new();
                for r in queue.drain(..) {
                    if r.bubble_id == target {
                        matched.push(r);
                    } else {
                        remaining.push(r);
                    }
                }
                *queue = remaining;
                matched
            }
            None => std::mem::take(queue),
        };
        if queue.is_empty() {
            self.pending_replies.remove(key);
        }
        taken
    }

    pub fn list(&self) -> Vec<MessageBubble> {
        self.bubbles.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_bubble_store_stacks_updates_caps_and_dismisses() {
        let mut store = MessageBubbleStore::new();
        assert!(store.push(None, None, "   ", BubbleTone::Info).is_none());

        let b1 = store
            .push(
                None,
                Some("Tuile".into()),
                "Checked TLE-4586",
                BubbleTone::Info,
            )
            .unwrap();
        let b2 = store
            .push(
                Some("mail-auth".into()),
                Some("Mail".into()),
                "Needs approval",
                BubbleTone::Attention,
            )
            .unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(b1.id, "bubble-1");
        assert_eq!(b2.id, "mail-auth");

        // Updating an existing ID replaces in place without duplicating.
        let updated = store
            .push(
                Some("mail-auth".into()),
                Some("Mail".into()),
                "Approved — continuing",
                BubbleTone::Info,
            )
            .unwrap();
        assert_eq!(store.list().len(), 2);
        assert_eq!(updated.body, "Approved — continuing");

        // Pushing beyond MAX_MESSAGE_BUBBLES evicts oldest.
        for i in 0..6 {
            store.push(None, None, format!("msg {i}"), BubbleTone::Info);
        }
        assert_eq!(store.list().len(), MAX_MESSAGE_BUBBLES);
        assert!(!store.list().iter().any(|b| b.id == b1.id));

        // Dismiss by ID removes one; dismiss(None) clears all.
        let first_id = store.list()[0].id.clone();
        assert_eq!(store.dismiss(Some(&first_id)), 1);
        assert_eq!(store.list().len(), MAX_MESSAGE_BUBBLES - 1);
        assert_eq!(store.dismiss(None), MAX_MESSAGE_BUBBLES - 1);
        assert!(store.list().is_empty());
    }
}
