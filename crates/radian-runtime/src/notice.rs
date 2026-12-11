//! Radian's own notices: the messages the host or the driver writes into a turn by itself
//! (a background job's completion, an orphaned job after a restart, a time-limit mark, a
//! context file found mid-session).
//!
//! A notice is enqueued with source `System`, like every host-written input, and it is
//! **rights-neutral** (ADR 0011 L2): admitted into a turn it neither raises nor lowers the
//! turn's effective source. The work a notice reports belongs to whoever started that work,
//! so a notice must not change who can approve the next call: a turn a job's completion
//! notice opens runs with the source of the turn that started the job (the host records it
//! at the start), and a turn any other notice opens keeps the effective source the previous
//! turn ended with. The marker is the message's
//! `origin = {"kind": "notice", "notice": "<what>"}` (ADR 0006), so it is durable and a
//! resumed session still knows a notice from any other `System` input. A `System` input
//! without the marker (a hook's `Stop` continuation, a hook's added context) still lowers.

use radian_core::{Message, OpaqueJson};

/// The `origin.kind` every notice carries.
pub const NOTICE_KIND: &str = "notice";

/// What a notice reports: the `origin.notice` value. A closed set; the wire names are
/// [`Notice::wire`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// A background job settled (ADR 0037 decision 5).
    JobSettled,
    /// A background job was running when the session stopped (ADR 0037 decision 6).
    JobOrphaned,
    /// A share of the turn's time limit passed (`--turn-timeout-secs`).
    TimeLimit,
    /// A context file the session found after it started (ADR 0036).
    ContextFile,
    /// The built-in intent-stop validator's own continuation (ADR 0045 §3): fixed text
    /// radian writes when a turn announced a next step but made no tool call. A
    /// continuation that also carries a `Stop` hook's reasons is not a notice.
    IntentStop,
}

impl Notice {
    /// Every notice, in declaration order.
    pub const ALL: [Notice; 5] = [
        Notice::JobSettled,
        Notice::JobOrphaned,
        Notice::TimeLimit,
        Notice::ContextFile,
        Notice::IntentStop,
    ];

    /// The `origin.notice` value.
    pub fn wire(self) -> &'static str {
        match self {
            Notice::JobSettled => "job_settled",
            Notice::JobOrphaned => "job_orphaned",
            Notice::TimeLimit => "time_limit",
            Notice::ContextFile => "context_file",
            Notice::IntentStop => "intent_stop",
        }
    }
}

/// The `origin` that marks a notice of `notice`'s kind, with `extra` fields (an object, or
/// `null` for none) merged in after the two marker fields.
pub fn notice_origin(notice: Notice, extra: serde_json::Value) -> OpaqueJson {
    let mut origin = serde_json::json!({ "kind": NOTICE_KIND, "notice": notice.wire() });
    if let (Some(origin), serde_json::Value::Object(extra)) = (origin.as_object_mut(), extra) {
        for (key, value) in extra {
            origin.entry(key).or_insert(value);
        }
    }
    OpaqueJson::parse(origin.to_string()).expect("the notice origin we build is valid JSON")
}

/// Marks `message` as a notice of `notice`'s kind, keeping its content and other meta.
pub fn mark_notice(mut message: Message, notice: Notice) -> Message {
    let origin = notice_origin(notice, serde_json::Value::Null);
    match &mut message {
        Message::User { meta, .. }
        | Message::Assistant { meta, .. }
        | Message::Tool { meta, .. } => meta.origin = Some(origin),
    }
    message
}

/// A user-role notice message with `text` as its content.
pub fn notice_message(notice: Notice, text: impl Into<String>) -> Message {
    mark_notice(Message::user(text.into()), notice)
}

/// Whether `message` is one of radian's own notices (its `origin.kind` is `notice`).
pub fn is_notice(message: &Message) -> bool {
    let origin = match message {
        Message::User { meta, .. }
        | Message::Assistant { meta, .. }
        | Message::Tool { meta, .. } => meta.origin.as_ref(),
    };
    let Some(origin) = origin else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(origin.get())
        .ok()
        .and_then(|value| {
            value
                .get("kind")
                .and_then(|kind| kind.as_str())
                .map(|kind| kind == NOTICE_KIND)
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marked_message_is_a_notice_and_a_plain_one_is_not() {
        for notice in Notice::ALL {
            let message = notice_message(notice, "x");
            assert!(is_notice(&message), "{notice:?}");
        }
        assert!(!is_notice(&Message::user("x")));
    }
}
