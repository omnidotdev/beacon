//! Attachment AI (vision, transcription) runs only on the gateway client the
//! caller passes for the turn, never on a client the processor holds, and no
//! image reaches it without passing See Less screening

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::http::HeaderMap;
use axum::routing::post;
use beacon_gateway::attachments::{
    AttachmentProcessor, ImageScreening, REFUSED_IMAGE_NOTE, REFUSED_REPLY, SeeLessClient,
};
use beacon_gateway::channels::{
    Attachment, AttachmentKind, Channel, IncomingMessage, OutgoingMessage,
};
use synapse_client::SynapseClient;

fn image() -> Attachment {
    Attachment {
        kind: AttachmentKind::Image,
        url: None,
        data: Some(vec![0x89, b'P', b'N', b'G']),
        mime_type: "image/png".to_string(),
        filename: Some("cat.png".to_string()),
    }
}

fn audio() -> Attachment {
    Attachment {
        kind: AttachmentKind::Audio,
        url: None,
        data: Some(b"RIFF....WAVE".to_vec()),
        mime_type: "audio/wav".to_string(),
        filename: Some("note.wav".to_string()),
    }
}

/// Start a fake gateway that records the bearer token of every request, and a
/// fake See Less on the same address that answers `verdict` for every image
async fn fake_gateway(verdict: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = |seen: Arc<Mutex<Vec<String>>>, headers: &HeaderMap| {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        seen.lock().unwrap().push(auth);
    };

    let chat_seen = Arc::clone(&seen);
    let stt_seen = Arc::clone(&seen);
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap| {
                record(Arc::clone(&chat_seen), &headers);
                async {
                    axum::Json(serde_json::json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "anthropic/claude-sonnet-5-5",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "a cat" },
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        )
        .route(
            "/v1/audio/transcriptions",
            post(move |headers: HeaderMap| {
                record(Arc::clone(&stt_seen), &headers);
                async { axum::Json(serde_json::json!({ "text": "hello there" })) }
            }),
        )
        .route(
            "/v1/moderate/image",
            post(move || async move {
                axum::Json(serde_json::json!({ "verdict": verdict, "categories": [] }))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn without_a_gateway_media_is_left_as_placeholders() {
    let processor =
        AttachmentProcessor::new("anthropic/claude-sonnet-5-5".into(), "whisper-1".into());

    let processed = processor
        .process_attachments(&[image(), audio()], None)
        .await
        .unwrap();
    let text = processed.text;

    assert!(text.contains("[Image: cat.png]"), "{text}");
    assert!(text.contains("[Audio: note.wav]"), "{text}");
    assert!(!processed.refused);
}

fn turn_gateway(url: &str) -> Arc<SynapseClient> {
    Arc::new(
        SynapseClient::new(url)
            .unwrap()
            .with_api_key("synapse_user_product_key".to_string()),
    )
}

fn processor(screening: ImageScreening) -> AttachmentProcessor {
    AttachmentProcessor::new("anthropic/claude-sonnet-5-5".into(), "whisper-1".into())
        .with_image_screening(screening)
}

fn see_less(url: &str) -> SeeLessClient {
    SeeLessClient::new(url, Some("see-less-key".into()))
}

#[tokio::test]
async fn media_runs_on_the_turn_gateway_key() {
    let (url, seen) = fake_gateway("allow").await;
    let turn = turn_gateway(&url);
    let processor = processor(ImageScreening::new(Some(see_less(&url)), true));

    let processed = processor
        .process_attachments(&[image(), audio()], Some(&turn))
        .await
        .unwrap();
    assert!(!processed.refused);
    let text = processed.text;

    assert!(text.contains("a cat"), "{text}");
    assert!(text.contains("hello there"), "{text}");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        seen.iter()
            .all(|auth| auth == "Bearer synapse_user_product_key"),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_refused_image_never_reaches_a_model() {
    for verdict in ["block", "review", "maybe"] {
        let (url, seen) = fake_gateway(verdict).await;
        let turn = turn_gateway(&url);
        let processor = processor(ImageScreening::new(Some(see_less(&url)), false));

        let processed = processor
            .process_attachments(&[image(), audio()], Some(&turn))
            .await
            .unwrap();

        assert!(processed.refused, "{verdict}");
        assert!(
            processed.text.contains(REFUSED_IMAGE_NOTE),
            "{}",
            processed.text
        );
        assert!(!processed.text.contains("a cat"), "{}", processed.text);
        // Only the transcription ran; the image was never sent to the model
        assert!(processed.text.contains("hello there"), "{}", processed.text);
        assert_eq!(seen.lock().unwrap().len(), 1, "{verdict}");
    }
}

#[tokio::test]
async fn without_see_less_cloud_refuses_every_image() {
    let (url, seen) = fake_gateway("allow").await;
    let turn = turn_gateway(&url);

    for processor in [
        processor(ImageScreening::new(None, true)),
        // A processor never told how to screen refuses too
        AttachmentProcessor::new("anthropic/claude-sonnet-5-5".into(), "whisper-1".into()),
    ] {
        let processed = processor
            .process_attachments(&[image()], Some(&turn))
            .await
            .unwrap();
        assert!(processed.refused);
        assert_eq!(processed.text, REFUSED_IMAGE_NOTE);
    }
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn without_see_less_self_hosted_takes_images_unscreened() {
    let (url, seen) = fake_gateway("block").await;
    let turn = turn_gateway(&url);
    let processor = processor(ImageScreening::new(None, false));

    let processed = processor
        .process_attachments(&[image()], Some(&turn))
        .await
        .unwrap();

    assert!(!processed.refused);
    assert!(processed.text.contains("a cat"), "{}", processed.text);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// A channel that records what it sends
#[derive(Default)]
struct Recording(Mutex<Vec<OutgoingMessage>>);

#[async_trait]
impl Channel for Recording {
    fn name(&self) -> &'static str {
        "recording"
    }

    async fn connect(&mut self) -> beacon_gateway::Result<()> {
        Ok(())
    }

    async fn disconnect(&mut self) -> beacon_gateway::Result<()> {
        Ok(())
    }

    async fn send(&self, message: OutgoingMessage) -> beacon_gateway::Result<()> {
        self.0.lock().unwrap().push(message);
        Ok(())
    }

    fn is_connected(&self) -> bool {
        true
    }
}

/// A message as a channel adapter hands it over, shaped as Telegram's are
/// (numeric chat and message ids, a forum topic)
fn message(content: &str, attachments: Vec<Attachment>) -> IncomingMessage {
    IncomingMessage {
        id: "42".to_string(),
        channel_id: "-100123".to_string(),
        sender_id: "7".to_string(),
        sender_name: "Sam".to_string(),
        content: content.to_string(),
        is_dm: false,
        reply_to: None,
        attachments,
        thread_id: Some("9".to_string()),
        callback_data: None,
    }
}

#[tokio::test]
async fn a_refused_attachment_is_answered_straight_away() {
    let (url, seen) = fake_gateway("block").await;
    let turn = turn_gateway(&url);
    let processor = processor(ImageScreening::new(Some(see_less(&url)), false));
    let channel = Recording::default();

    let text = processor
        .channel_turn(
            &channel,
            &message("what is this?", vec![image()]),
            true,
            Some(&turn),
        )
        .await
        .expect("a message with text still runs its turn");

    assert_eq!(text, REFUSED_IMAGE_NOTE);
    let sent = channel.0.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].content, REFUSED_REPLY);
    assert_eq!(sent[0].channel_id, "-100123");
    assert_eq!(sent[0].reply_to.as_deref(), Some("42"));
    assert_eq!(sent[0].thread_id.as_deref(), Some("9"));
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_message_of_only_refused_attachments_runs_no_turn() {
    let (url, seen) = fake_gateway("block").await;
    let turn = turn_gateway(&url);
    let processor = processor(ImageScreening::new(Some(see_less(&url)), false));
    let channel = Recording::default();

    let turn_text = processor
        .channel_turn(&channel, &message("", vec![image()]), false, Some(&turn))
        .await;

    assert_eq!(turn_text, None);
    assert_eq!(channel.0.lock().unwrap().len(), 1);
    assert!(seen.lock().unwrap().is_empty());

    // With something else attached that was not refused, the turn runs
    let turn_text = processor
        .channel_turn(
            &channel,
            &message("", vec![image(), audio()]),
            false,
            Some(&turn),
        )
        .await
        .expect("the audio is still answered");
    assert!(turn_text.contains("hello there"), "{turn_text}");
}

#[tokio::test]
async fn nothing_refused_sends_no_notice() {
    let (url, _) = fake_gateway("allow").await;
    let turn = turn_gateway(&url);
    let processor = processor(ImageScreening::new(Some(see_less(&url)), false));
    let channel = Recording::default();

    let text = processor
        .channel_turn(&channel, &message("", vec![image()]), false, Some(&turn))
        .await
        .unwrap();

    assert!(text.contains("a cat"), "{text}");
    assert!(channel.0.lock().unwrap().is_empty());
}
