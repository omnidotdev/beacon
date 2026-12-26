//! Attachment processing for multimodal messages
//!
//! Processes images, audio, and other attachments to augment message context

mod animated;
pub mod chat;
mod pdf;
pub mod screening;
mod video;
mod vision;

use std::sync::Arc;

use synapse_client::SynapseClient;

use crate::Result;
use crate::channels::{Attachment, AttachmentKind, Channel, IncomingMessage, OutgoingMessage};

pub use screening::{ImageScreening, SeeLessClient};
pub use vision::VisionClient;

/// What the turn reads in place of an image that was refused
///
/// The sender has had [`REFUSED_REPLY`] already, so the assistant need not
/// repeat it. Neither says which check failed, so the filter cannot be probed
pub const REFUSED_IMAGE_NOTE: &str =
    "[An attached image was left out; the sender has already been told]";
/// What the turn reads in place of a video with a refused keyframe
pub const REFUSED_VIDEO_NOTE: &str =
    "[An attached video was left out; the sender has already been told]";
/// What the sender is told, straight away, when something they attached was
/// refused
pub const REFUSED_REPLY: &str =
    "Something you attached couldn't be processed, so it was left out of this message.";

/// A message's attachments as the turn reads them
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessedAttachments {
    /// Descriptions, transcriptions, and extracted text, one per attachment
    pub text: String,
    /// Whether an image or video was refused by screening and left out
    pub refused: bool,
    /// Whether every attachment was refused, so the turn has none of them
    pub only_refused: bool,
}

/// One attachment as the turn reads it
struct Processed {
    text: String,
    refused: bool,
}

impl From<String> for Processed {
    fn from(text: String) -> Self {
        Self {
            text,
            refused: false,
        }
    }
}

/// An image fetched and screened, ready to describe
enum ScreenedImage {
    /// It could not be fetched: the turn reads this placeholder
    Unavailable(String),
    /// Screening refused it
    Refused,
    /// Screening approved these bytes
    Approved(Vec<u8>),
}

impl Processed {
    fn refused(note: &str) -> Self {
        Self {
            text: note.to_string(),
            refused: true,
        }
    }
}

/// Processes attachments and returns text descriptions/transcriptions
///
/// Vision and transcription run only on the gateway client the caller passes
/// for the turn (the user's product-scoped key in cloud mode, the operator's
/// gateway when self-hosted), so attachment AI is metered and charged exactly
/// like chat. Without a gateway client, media is left as a placeholder; PDF
/// text extraction is local and always runs
pub struct AttachmentProcessor {
    /// Gateway model for image and keyframe descriptions
    vision_model: String,
    /// STT model identifier for gateway transcription
    stt_model: String,
    /// Operator's own gateway for channel messages that carry no Omni
    /// identity; set only on self-hosted instances, never in cloud mode
    operator_gateway: Option<Arc<SynapseClient>>,
    /// HTTP client for downloading attachments
    client: reqwest::Client,
    /// Maximum keyframes to extract from video
    max_video_frames: u32,
    /// See Less screening every image and keyframe passes before a model
    /// sees it
    screening: ImageScreening,
}

/// The gateway client one turn's attachment AI runs on
#[derive(Clone, Copy)]
struct Turn<'a> {
    vision: Option<&'a VisionClient>,
    synapse: Option<&'a Arc<SynapseClient>>,
}

impl AttachmentProcessor {
    /// Create a new attachment processor
    ///
    /// Images are refused until [`Self::with_image_screening`] says how to
    /// screen them
    #[must_use]
    pub fn new(vision_model: String, stt_model: String) -> Self {
        Self {
            vision_model,
            stt_model,
            operator_gateway: None,
            client: reqwest::Client::new(),
            max_video_frames: 3,
            screening: ImageScreening::default(),
        }
    }

    /// Set how images and video keyframes are screened before a model sees
    /// them
    #[must_use]
    pub fn with_image_screening(mut self, screening: ImageScreening) -> Self {
        self.screening = screening;
        self
    }

    /// Set the maximum number of video keyframes to extract
    #[must_use]
    pub const fn with_max_video_frames(mut self, max_frames: u32) -> Self {
        self.max_video_frames = max_frames;
        self
    }

    /// Set the operator's gateway for channel messages without an Omni
    /// identity (self-hosted only)
    #[must_use]
    pub fn with_operator_gateway(mut self, gateway: Option<Arc<SynapseClient>>) -> Self {
        self.operator_gateway = gateway;
        self
    }

    /// The operator's gateway, if this is a self-hosted instance
    #[must_use]
    pub const fn operator_gateway(&self) -> Option<&Arc<SynapseClient>> {
        self.operator_gateway.as_ref()
    }

    /// Process all attachments and return augmented text
    ///
    /// `gateway` is the client this turn's AI runs on; `None` leaves images,
    /// audio, and video as placeholders. An image or keyframe screening
    /// refuses never reaches a model: the turn reads a neutral note instead
    /// and `refused` is set so the caller can tell the sender
    ///
    /// # Errors
    ///
    /// Returns error if attachment processing fails
    pub async fn process_attachments(
        &self,
        attachments: &[Attachment],
        gateway: Option<&Arc<SynapseClient>>,
    ) -> Result<ProcessedAttachments> {
        if attachments.is_empty() {
            return Ok(ProcessedAttachments::default());
        }

        let vision = gateway.map(|client| {
            VisionClient::from_synapse(Arc::clone(client)).with_model(self.vision_model.clone())
        });
        let turn = Turn {
            vision: vision.as_ref(),
            synapse: gateway,
        };

        // Every image is fetched and screened at once, under one deadline for
        // the whole message, before any of them is described
        let deadline = self.screening.deadline_from_now();
        let screened = futures::future::join_all(attachments.iter().map(|attachment| async move {
            match (&attachment.kind, turn.vision) {
                (AttachmentKind::Image, Some(_)) => {
                    Some(self.screen_image(attachment, deadline).await)
                }
                _ => None,
            }
        }))
        .await;

        let mut parts = Vec::new();
        let mut refused = 0;

        for (attachment, screened) in attachments.iter().zip(screened) {
            let processed = match (screened, turn.vision) {
                (Some(screened), Some(vision)) => {
                    self.describe_screened(attachment, screened, vision).await
                }
                _ => self.process_single(attachment, turn, deadline).await,
            };
            refused += usize::from(processed.refused);
            parts.push(processed.text);
        }

        Ok(ProcessedAttachments {
            text: parts.join("\n"),
            refused: refused > 0,
            only_refused: refused == attachments.len(),
        })
    }

    /// Process a channel message's attachments for its turn, telling the
    /// sender straight away through `channel` when screening left any out
    ///
    /// Returns the attachments' text for the turn, or `None` when the turn
    /// should not run: the message had no text of its own (`has_text`) and
    /// every attachment was left out, so there is nothing to answer
    pub async fn channel_turn<C: Channel + ?Sized>(
        &self,
        channel: &C,
        msg: &IncomingMessage,
        has_text: bool,
        gateway: Option<&Arc<SynapseClient>>,
    ) -> Option<String> {
        if msg.attachments.is_empty() {
            return Some(String::new());
        }

        let processed = self
            .process_attachments(&msg.attachments, gateway)
            .await
            .unwrap_or_default();

        if processed.refused {
            let mut notice = OutgoingMessage::reply(
                msg.channel_id.clone(),
                REFUSED_REPLY.to_string(),
                msg.id.clone(),
            );
            notice.thread_id.clone_from(&msg.thread_id);
            if let Err(e) = channel.send(notice).await {
                tracing::warn!(error = %e, "refused attachment notice send error");
            }
            if processed.only_refused && !has_text {
                return None;
            }
        }

        Some(processed.text)
    }

    /// Process a single attachment. Images with a vision model are fetched
    /// and screened beforehand (see [`Self::screen_image`])
    async fn process_single(
        &self,
        attachment: &Attachment,
        turn: Turn<'_>,
        deadline: tokio::time::Instant,
    ) -> Processed {
        match attachment.kind {
            AttachmentKind::Image => format!(
                "[Image: {}]",
                attachment.filename.as_deref().unwrap_or("image")
            )
            .into(),
            AttachmentKind::Audio => self.process_audio(attachment, turn.synapse).await.into(),
            AttachmentKind::Video => self.process_video(attachment, turn.vision, deadline).await,
            AttachmentKind::File => self.process_file(attachment).await.into(),
        }
    }

    /// Fetch an image and screen it by `deadline`. See Less checks only an
    /// image's first frame, so an animated one, which would show the model
    /// frames it never checked, is refused
    async fn screen_image(
        &self,
        attachment: &Attachment,
        deadline: tokio::time::Instant,
    ) -> ScreenedImage {
        let image_data = match self.get_attachment_data(attachment).await {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(error = %e, "failed to download image");
                return ScreenedImage::Unavailable(format!(
                    "[Image: {} (could not download)]",
                    attachment.filename.as_deref().unwrap_or("image")
                ));
            }
        };

        if animated::is_animated(&image_data)
            || !self
                .screening
                .allows_all_before(&[&image_data], &attachment.mime_type, deadline)
                .await
        {
            return ScreenedImage::Refused;
        }

        ScreenedImage::Approved(image_data)
    }

    /// Describe an image screening approved, with vision
    async fn describe_screened(
        &self,
        attachment: &Attachment,
        screened: ScreenedImage,
        vision: &VisionClient,
    ) -> Processed {
        let image_data = match screened {
            ScreenedImage::Unavailable(placeholder) => return placeholder.into(),
            ScreenedImage::Refused => return Processed::refused(REFUSED_IMAGE_NOTE),
            ScreenedImage::Approved(data) => data,
        };

        // Analyze with vision
        match vision
            .describe_image(&image_data, &attachment.mime_type)
            .await
        {
            Ok(description) => format!(
                "[Image: {}]\n{}",
                attachment.filename.as_deref().unwrap_or("image"),
                description
            )
            .into(),
            Err(e) => {
                tracing::warn!(error = %e, "vision analysis failed");
                format!(
                    "[Image: {} (analysis failed)]",
                    attachment.filename.as_deref().unwrap_or("image")
                )
                .into()
            }
        }
    }

    /// Process an audio attachment using Synapse STT
    async fn process_audio(
        &self,
        attachment: &Attachment,
        synapse: Option<&Arc<SynapseClient>>,
    ) -> String {
        let Some(synapse) = synapse else {
            return format!(
                "[Audio: {}]",
                attachment.filename.as_deref().unwrap_or("audio")
            );
        };

        // Get audio data
        let audio_data = match self.get_attachment_data(attachment).await {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(error = %e, "failed to download audio");
                return format!(
                    "[Audio: {} (could not download)]",
                    attachment.filename.as_deref().unwrap_or("audio")
                );
            }
        };

        // Convert to WAV if needed and transcribe
        let wav_data = match convert_to_wav(&audio_data, &attachment.mime_type) {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(error = %e, "audio conversion failed");
                return format!(
                    "[Audio: {} (unsupported format)]",
                    attachment.filename.as_deref().unwrap_or("audio")
                );
            }
        };

        let filename = attachment.filename.as_deref().unwrap_or("audio.wav");
        match synapse
            .transcribe(wav_data.into(), filename, &self.stt_model)
            .await
        {
            Ok(result) => {
                format!(
                    "[Audio transcription: {}]\n\"{}\"",
                    attachment.filename.as_deref().unwrap_or("audio"),
                    result.text
                )
            }
            Err(e) => {
                tracing::warn!(error = %e, "transcription failed");
                format!(
                    "[Audio: {} (transcription failed)]",
                    attachment.filename.as_deref().unwrap_or("audio")
                )
            }
        }
    }

    /// Process a video attachment by extracting keyframes and analyzing with vision
    async fn process_video(
        &self,
        attachment: &Attachment,
        vision: Option<&VisionClient>,
        deadline: tokio::time::Instant,
    ) -> Processed {
        let filename = attachment.filename.as_deref().unwrap_or("video");

        let Some(vision) = vision else {
            return format!("[Video: {filename}]").into();
        };

        // Get video data
        let video_data = match self.get_attachment_data(attachment).await {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(error = %e, "failed to download video");
                return format!("[Video: {filename} (could not download)]").into();
            }
        };

        // Extract keyframes
        let frames = match video::extract_keyframes(&video_data, self.max_video_frames).await {
            Ok(frames) if !frames.is_empty() => frames,
            Ok(_) => {
                tracing::debug!("no keyframes extracted from video");
                return format!("[Video: {filename}]").into();
            }
            Err(e) => {
                tracing::warn!(error = %e, "keyframe extraction failed");
                return format!("[Video: {filename}]").into();
            }
        };

        self.describe_keyframes(filename, &frames, vision, deadline)
            .await
    }

    /// Screen every keyframe at once, by the message's `deadline`, then
    /// describe them. One refused keyframe keeps the whole video from the
    /// model
    async fn describe_keyframes(
        &self,
        filename: &str,
        frames: &[Vec<u8>],
        vision: &VisionClient,
        deadline: tokio::time::Instant,
    ) -> Processed {
        let frame_bytes: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
        if !self
            .screening
            .allows_all_before(&frame_bytes, "image/jpeg", deadline)
            .await
        {
            return Processed::refused(REFUSED_VIDEO_NOTE);
        }

        // Analyze each keyframe with vision
        let mut descriptions = Vec::new();
        for (i, frame_data) in frames.iter().enumerate() {
            match vision.describe_image(frame_data, "image/jpeg").await {
                Ok(desc) => descriptions.push(format!("Frame {}: {desc}", i + 1)),
                Err(e) => {
                    tracing::warn!(frame = i, error = %e, "vision analysis failed for keyframe");
                }
            }
        }

        if descriptions.is_empty() {
            return format!("[Video: {filename}]").into();
        }

        format!("[Video: {filename}]\n{}", descriptions.join("\n")).into()
    }

    /// Process a generic file attachment, extracting text from PDFs
    async fn process_file(&self, attachment: &Attachment) -> String {
        let filename = attachment.filename.as_deref().unwrap_or("file");

        if pdf::is_pdf_attachment(&attachment.mime_type) {
            let data = match self.get_attachment_data(attachment).await {
                Ok(data) => data,
                Err(e) => {
                    tracing::warn!(error = %e, "failed to download PDF");
                    return format!("[PDF: {filename} (could not download)]");
                }
            };

            match pdf::extract_pdf_text(&data) {
                Ok(text) => format!("[PDF: {filename}]\n{text}"),
                Err(e) => {
                    tracing::warn!(error = %e, "PDF text extraction failed");
                    format!("[PDF: {filename} (extraction failed)]")
                }
            }
        } else {
            format!("[File: {filename} ({})]", attachment.mime_type)
        }
    }

    /// Get attachment data from URL or inline data
    async fn get_attachment_data(&self, attachment: &Attachment) -> Result<Vec<u8>> {
        // If we have inline data, use it
        if let Some(data) = &attachment.data {
            return Ok(data.clone());
        }

        // Otherwise download from URL
        let url = attachment
            .url
            .as_ref()
            .ok_or_else(|| crate::Error::Attachment("No URL or data for attachment".to_string()))?;

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| crate::Error::Attachment(format!("Download failed: {e}")))?;

        if !response.status().is_success() {
            return Err(crate::Error::Attachment(format!(
                "Download failed: {}",
                response.status()
            )));
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|e| crate::Error::Attachment(format!("Read failed: {e}")))?;

        Ok(bytes.to_vec())
    }
}

/// Convert audio to WAV format for STT
fn convert_to_wav(data: &[u8], mime_type: &str) -> Result<Vec<u8>> {
    match mime_type {
        "audio/wav" | "audio/wave" | "audio/x-wav" => Ok(data.to_vec()),
        "audio/mpeg" | "audio/mp3" => convert_mp3_to_wav(data),
        "audio/ogg" | "audio/opus" => {
            // OGG/Opus conversion would require additional dependencies
            Err(crate::Error::Attachment(
                "OGG/Opus conversion not yet supported".to_string(),
            ))
        }
        _ => {
            // Try to use as-is and let the gateway STT provider handle it
            Ok(data.to_vec())
        }
    }
}

/// Convert MP3 to WAV using minimp3
#[allow(clippy::cast_sign_loss)]
fn convert_mp3_to_wav(mp3_data: &[u8]) -> Result<Vec<u8>> {
    use crate::voice::samples_to_wav;

    let mut decoder = minimp3::Decoder::new(mp3_data);
    let mut samples: Vec<f32> = Vec::new();
    let mut sample_rate = 16000_u32;

    loop {
        match decoder.next_frame() {
            Ok(frame) => {
                sample_rate = frame.sample_rate as u32;
                // Convert to mono f32 if stereo
                if frame.channels == 2 {
                    for chunk in frame.data.chunks(2) {
                        let mono =
                            f32::midpoint(f32::from(chunk[0]), f32::from(chunk[1])) / 32768.0;
                        samples.push(mono);
                    }
                } else {
                    for &s in &frame.data {
                        samples.push(f32::from(s) / 32768.0);
                    }
                }
            }
            Err(minimp3::Error::Eof) => break,
            Err(e) => {
                return Err(crate::Error::Attachment(format!("MP3 decode error: {e}")));
            }
        }
    }

    // Resample to 16kHz if needed
    let resampled = if sample_rate == 16000 {
        samples
    } else {
        resample_audio(&samples, sample_rate, 16000)?
    };

    samples_to_wav(&resampled, 16000)
}

/// Resample audio using rubato
#[allow(clippy::cast_possible_truncation)]
fn resample_audio(samples: &[f32], from_rate: u32, to_rate: u32) -> Result<Vec<f32>> {
    use rubato::{FftFixedIn, Resampler};

    let chunk_size = 1024;
    let sub_chunks = 2;

    let mut resampler = FftFixedIn::<f64>::new(
        from_rate as usize,
        to_rate as usize,
        chunk_size,
        sub_chunks,
        1,
    )
    .map_err(|e| crate::Error::Attachment(format!("Resampler init failed: {e}")))?;

    // Convert to f64
    let input: Vec<f64> = samples.iter().map(|&s| f64::from(s)).collect();

    let mut output = Vec::new();

    for chunk in input.chunks(chunk_size) {
        if chunk.len() == chunk_size {
            let result = resampler
                .process(&[chunk.to_vec()], None)
                .map_err(|e| crate::Error::Attachment(format!("Resample failed: {e}")))?;
            output.extend_from_slice(&result[0]);
        }
    }

    // Convert back to f32
    Ok(output.iter().map(|&s| s as f32).collect())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::routing::post;

    use super::*;

    /// A fake gateway counting vision requests, and a fake See Less on the
    /// same address that blocks the second image it sees
    async fn fake_services() -> (String, Arc<AtomicUsize>) {
        let described = Arc::new(AtomicUsize::new(0));
        let screened = Arc::new(AtomicUsize::new(0));
        let chat = Arc::clone(&described);
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(move || {
                    chat.fetch_add(1, Ordering::SeqCst);
                    async {
                        axum::Json(serde_json::json!({
                            "id": "chatcmpl-1",
                            "object": "chat.completion",
                            "created": 0,
                            "model": "anthropic/claude-sonnet-5-5",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "a frame" },
                                "finish_reason": "stop"
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/v1/moderate/image",
                post(move || {
                    let n = screened.fetch_add(1, Ordering::SeqCst);
                    let verdict = if n == 1 { "block" } else { "allow" };
                    async move { axum::Json(serde_json::json!({ "verdict": verdict })) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), described)
    }

    #[tokio::test]
    async fn one_refused_keyframe_keeps_the_whole_video_from_the_model() {
        let (url, described) = fake_services().await;
        let vision = VisionClient::from_synapse(Arc::new(SynapseClient::new(&url).unwrap()));
        let processor =
            AttachmentProcessor::new("vision".into(), "stt".into()).with_image_screening(
                ImageScreening::new(Some(SeeLessClient::new(&url, Some("key".into()))), true),
            );
        let frames = vec![vec![0xff, 0xd8, 0xff], vec![0xff, 0xd8, 0xff]];

        let processed = processor
            .describe_keyframes(
                "clip.mp4",
                &frames,
                &vision,
                processor.screening.deadline_from_now(),
            )
            .await;

        assert!(processed.refused);
        assert_eq!(processed.text, REFUSED_VIDEO_NOTE);
        assert_eq!(described.load(Ordering::SeqCst), 0);

        // Frames that all pass are described
        let processed = processor
            .describe_keyframes(
                "clip.mp4",
                &frames[..1],
                &vision,
                processor.screening.deadline_from_now(),
            )
            .await;
        assert!(!processed.refused);
        assert!(
            processed.text.contains("Frame 1: a frame"),
            "{}",
            processed.text
        );
    }

    /// A fake See Less that allows every image after `delay`
    async fn slow_see_less(delay: std::time::Duration) -> String {
        let app = Router::new().route(
            "/v1/moderate/image",
            post(move || async move {
                tokio::time::sleep(delay).await;
                axum::Json(serde_json::json!({ "verdict": "allow" }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn png(name: &str) -> Attachment {
        Attachment {
            kind: AttachmentKind::Image,
            url: None,
            data: Some(vec![0x89, b'P', b'N', b'G']),
            mime_type: "image/png".to_string(),
            filename: Some(name.to_string()),
        }
    }

    #[tokio::test]
    async fn a_messages_images_are_screened_together_by_one_deadline() {
        let (gateway, described) = fake_services().await;
        let turn = Arc::new(SynapseClient::new(&gateway).unwrap());

        // Three images of 400ms each fit a 1s deadline only screened at once
        let see_less = slow_see_less(std::time::Duration::from_millis(400)).await;
        let processor = AttachmentProcessor::new("vision".into(), "stt".into())
            .with_image_screening(
                ImageScreening::new(
                    Some(SeeLessClient::new(&see_less, Some("key".into()))),
                    true,
                )
                .with_deadline(std::time::Duration::from_secs(1)),
            );
        let images = [png("a.png"), png("b.png"), png("c.png")];
        let processed = processor
            .process_attachments(&images, Some(&turn))
            .await
            .unwrap();
        assert!(!processed.refused, "{}", processed.text);
        assert_eq!(described.load(Ordering::SeqCst), 3);

        // While See Less hangs, five images give up together at the deadline
        let see_less = slow_see_less(std::time::Duration::from_secs(30)).await;
        let processor = AttachmentProcessor::new("vision".into(), "stt".into())
            .with_image_screening(
                ImageScreening::new(
                    Some(SeeLessClient::new(&see_less, Some("key".into()))),
                    true,
                )
                .with_deadline(std::time::Duration::from_millis(300)),
            );
        let images = [png("a"), png("b"), png("c"), png("d"), png("e")];
        let started = std::time::Instant::now();
        let processed = processor
            .process_attachments(&images, Some(&turn))
            .await
            .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(processed.only_refused);
        assert_eq!(described.load(Ordering::SeqCst), 3);
    }
}
