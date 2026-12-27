//! Tell a usable model answer from one Beacon should not deliver as a reply
//!
//! The Synapse gateway charges every model call it serves, including one
//! whose answer turns out blank, a stray mark, refused, or cut off mid-stream.
//! A chat turn must never end on such an answer as if it were a reply: it is
//! asked once more where that can help, and otherwise fails with a clear
//! message the user can retry from, instead of a blank bubble or nothing.

/// WebSocket error code for a turn that ended without a usable answer
pub const CODE_ANSWER_FAILED: &str = "answer_failed";

/// User-facing copy for a turn that produced no usable answer
pub const ANSWER_FAILED_MESSAGE: &str = "Beacon couldn't finish that reply. Please try again.";

/// WebSocket error code for a turn the user stopped before it said anything
pub const CODE_STOPPED: &str = "stopped";

/// User-facing copy for a turn the user stopped before it said anything
pub const STOPPED_MESSAGE: &str = "Reply stopped.";

/// User-facing copy for a turn the model declined to answer
pub const REFUSED_MESSAGE: &str =
    "Beacon can't help with that request. Try rephrasing it or asking something else.";

/// Note added to a reply that stopped at the length limit
pub const CUT_OFF_NOTE: &str = "_This reply was cut off at the length limit. Ask to continue._";

/// Note added to a reply whose stream was interrupted before it finished
pub const INTERRUPTED_NOTE: &str =
    "_This reply was interrupted before it finished. Please try again for a complete answer._";

/// How one model call ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEnd {
    /// The model finished normally (or asked for tools)
    Finished,
    /// The model stopped at the token limit
    CutOff,
    /// The model declined to answer, or a provider safety filter stopped it
    Refused,
    /// The stream broke off before the model finished
    Interrupted,
    /// The user stopped the reply
    Stopped,
}

impl CallEnd {
    /// Classify a call from its finish reason and whether its stream finished.
    /// A stream that ended without its final event was cut off in transit,
    /// whatever text it carried
    #[must_use]
    pub fn from_finish(finish_reason: Option<&str>, finished: bool) -> Self {
        if !finished {
            return Self::Interrupted;
        }
        match finish_reason {
            Some("length" | "max_tokens") => Self::CutOff,
            Some("content_filter" | "refusal" | "safety") => Self::Refused,
            _ => Self::Finished,
        }
    }
}

/// Why a turn's answer cannot be delivered as a reply
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnusableAnswer {
    /// Blank, whitespace, or a stray mark
    Empty,
    /// The model declined and said nothing usable
    Refused,
    /// The stream broke off before any usable answer arrived
    Interrupted,
    /// The tool loop ran out of rounds before the model answered
    Unfinished,
    /// The user stopped the reply before it said anything
    Stopped,
}

impl UnusableAnswer {
    /// Whether asking the model once more could help. A refusal would only be
    /// repeated, and an unfinished tool loop already spent its rounds
    #[must_use]
    pub const fn worth_retrying(self) -> bool {
        matches!(self, Self::Empty | Self::Interrupted)
    }

    /// User-facing message for this outcome, with no internals
    #[must_use]
    pub const fn user_message(self) -> &'static str {
        match self {
            Self::Refused => REFUSED_MESSAGE,
            Self::Stopped => STOPPED_MESSAGE,
            Self::Empty | Self::Interrupted | Self::Unfinished => ANSWER_FAILED_MESSAGE,
        }
    }
}

impl std::fmt::Display for UnusableAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "the model's answer was empty",
            Self::Refused => "the model declined to answer",
            Self::Interrupted => "the model's answer was interrupted",
            Self::Unfinished => "the tool loop ended before the model answered",
            Self::Stopped => "the user stopped the reply",
        })
    }
}

/// Whether a reply says anything
///
/// It does with a digit, two letters, or any character beyond ASCII that is
/// not whitespace or punctuation (a word in another script, an emoji). Blank
/// text, punctuation, and a lone stray letter say nothing
#[must_use]
pub fn says_something(text: &str) -> bool {
    let mut ascii_letters = 0;
    for c in text.chars() {
        if c.is_ascii_digit() {
            return true;
        }
        if c.is_ascii_alphabetic() {
            ascii_letters += 1;
            if ascii_letters >= 2 {
                return true;
            }
        } else if !c.is_ascii() && !c.is_whitespace() && !is_general_punctuation(c) {
            return true;
        }
    }
    false
}

/// Unicode General Punctuation (ellipses, dashes, quotes, invisible spaces)
const fn is_general_punctuation(c: char) -> bool {
    matches!(c, '\u{2000}'..='\u{206F}' | '\u{3000}'..='\u{303F}' | '\u{FEFF}')
}

/// The reply to deliver for a turn's text and how its last call ended
///
/// A usable reply that was cut off or interrupted is kept with a note saying
/// so, so it never reads as complete
///
/// # Errors
///
/// Returns why the answer cannot be delivered when it says nothing.
pub fn finish(text: &str, end: CallEnd) -> Result<String, UnusableAnswer> {
    if !says_something(text) {
        return Err(match end {
            CallEnd::Refused => UnusableAnswer::Refused,
            CallEnd::Interrupted => UnusableAnswer::Interrupted,
            CallEnd::Stopped => UnusableAnswer::Stopped,
            CallEnd::Finished | CallEnd::CutOff => UnusableAnswer::Empty,
        });
    }
    let note = match end {
        CallEnd::CutOff => CUT_OFF_NOTE,
        CallEnd::Interrupted => INTERRUPTED_NOTE,
        CallEnd::Finished | CallEnd::Refused | CallEnd::Stopped => return Ok(text.to_owned()),
    };
    Ok(format!("{}\n\n{note}", text.trim_end()))
}

/// The reply a channel (Telegram, Discord, Teams, a check-in) sends for a turn,
/// so a blank or broken answer reaches the user as a clear message instead of
/// an empty post or silence
#[must_use]
pub fn channel_reply(text: &str, end: CallEnd) -> String {
    finish(text, end).unwrap_or_else(|unusable| unusable.user_message().to_owned())
}

/// The reply for a single non-streamed completion sent straight to a channel
#[must_use]
pub fn completion_reply(response: &synapse_client::ChatResponse) -> String {
    let choice = response.choices.first();
    let text = choice
        .and_then(|c| c.message.content.as_deref())
        .unwrap_or_default();
    let end = CallEnd::from_finish(choice.and_then(|c| c.finish_reason.as_deref()), true);
    channel_reply(text, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn completion(content: Option<&str>, finish_reason: &str) -> synapse_client::ChatResponse {
        serde_json::from_value(serde_json::json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 0,
            "model": "m",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": finish_reason
            }]
        }))
        .unwrap()
    }

    #[test]
    fn a_blank_completion_becomes_a_clear_channel_message() {
        assert_eq!(
            completion_reply(&completion(None, "stop")),
            ANSWER_FAILED_MESSAGE
        );
        assert_eq!(
            completion_reply(&completion(Some(" "), "stop")),
            ANSWER_FAILED_MESSAGE
        );
        assert_eq!(
            completion_reply(&completion(None, "content_filter")),
            REFUSED_MESSAGE
        );
        assert_eq!(
            completion_reply(&completion(Some("Hi there"), "stop")),
            "Hi there"
        );
        assert!(
            completion_reply(&completion(Some("Long answer"), "length")).ends_with(CUT_OFF_NOTE)
        );
    }

    #[test]
    fn a_completion_with_no_choices_is_a_clear_channel_message() {
        let response: synapse_client::ChatResponse = serde_json::from_value(serde_json::json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 0, "model": "m", "choices": []
        }))
        .unwrap();
        assert_eq!(completion_reply(&response), ANSWER_FAILED_MESSAGE);
    }

    #[test]
    fn blank_and_stray_marks_say_nothing() {
        for text in [
            "", "   ", "\n\t", "x", ".", "...", "\u{2026}", " - ", "**", "\u{200B}",
        ] {
            assert!(!says_something(text), "{text:?} should say nothing");
        }
    }

    #[test]
    fn short_real_answers_say_something() {
        for text in ["4", "ok", "No.", "\u{597D}", "\u{1F44D}", "Yes, done"] {
            assert!(says_something(text), "{text:?} should say something");
        }
    }

    #[test]
    fn finish_reasons_classify() {
        assert_eq!(CallEnd::from_finish(Some("stop"), true), CallEnd::Finished);
        assert_eq!(CallEnd::from_finish(None, true), CallEnd::Finished);
        assert_eq!(
            CallEnd::from_finish(Some("tool_calls"), true),
            CallEnd::Finished
        );
        assert_eq!(CallEnd::from_finish(Some("length"), true), CallEnd::CutOff);
        assert_eq!(
            CallEnd::from_finish(Some("max_tokens"), true),
            CallEnd::CutOff
        );
        assert_eq!(
            CallEnd::from_finish(Some("content_filter"), true),
            CallEnd::Refused
        );
        assert_eq!(
            CallEnd::from_finish(Some("stop"), false),
            CallEnd::Interrupted
        );
    }

    #[test]
    fn a_complete_answer_is_delivered_as_is() {
        assert_eq!(
            finish("Hello there", CallEnd::Finished).unwrap(),
            "Hello there"
        );
    }

    #[test]
    fn a_refusal_with_words_is_delivered_as_the_model_wrote_it() {
        let text = "I can't help with that, but here is what I can do.";
        assert_eq!(finish(text, CallEnd::Refused).unwrap(), text);
    }

    #[test]
    fn a_stopped_answer_keeps_what_it_said() {
        assert_eq!(finish("So far", CallEnd::Stopped).unwrap(), "So far");
        let nothing = finish("", CallEnd::Stopped).unwrap_err();
        assert_eq!(nothing, UnusableAnswer::Stopped);
        assert!(!nothing.worth_retrying());
    }

    #[test]
    fn a_cut_off_answer_says_it_was_cut_off() {
        let reply = finish("The first three steps are ", CallEnd::CutOff).unwrap();
        assert!(reply.starts_with("The first three steps are"));
        assert!(reply.ends_with(CUT_OFF_NOTE));
    }

    #[test]
    fn an_interrupted_answer_says_it_was_interrupted() {
        let reply = finish("Partial answer", CallEnd::Interrupted).unwrap();
        assert!(reply.ends_with(INTERRUPTED_NOTE));
    }

    #[test]
    fn an_answer_that_says_nothing_is_unusable() {
        assert_eq!(finish("  ", CallEnd::Finished), Err(UnusableAnswer::Empty));
        assert_eq!(finish("x", CallEnd::CutOff), Err(UnusableAnswer::Empty));
        assert_eq!(finish("", CallEnd::Refused), Err(UnusableAnswer::Refused));
        assert_eq!(
            finish("", CallEnd::Interrupted),
            Err(UnusableAnswer::Interrupted)
        );
    }

    #[test]
    fn only_empty_and_interrupted_answers_are_retried() {
        assert!(UnusableAnswer::Empty.worth_retrying());
        assert!(UnusableAnswer::Interrupted.worth_retrying());
        assert!(!UnusableAnswer::Refused.worth_retrying());
        assert!(!UnusableAnswer::Unfinished.worth_retrying());
    }

    #[test]
    fn user_messages_carry_no_internals() {
        for unusable in [
            UnusableAnswer::Empty,
            UnusableAnswer::Refused,
            UnusableAnswer::Interrupted,
            UnusableAnswer::Unfinished,
        ] {
            let message = unusable.user_message();
            for internal in ["model", "stream", "tool", "token", "gateway", "error"] {
                assert!(!message.to_lowercase().contains(internal), "{message}");
            }
        }
    }

    #[test]
    fn a_channel_gets_a_clear_message_instead_of_a_blank_reply() {
        assert_eq!(channel_reply("", CallEnd::Finished), ANSWER_FAILED_MESSAGE);
        assert_eq!(channel_reply(" ", CallEnd::Refused), REFUSED_MESSAGE);
        assert_eq!(channel_reply("Hi", CallEnd::Finished), "Hi");
    }
}
