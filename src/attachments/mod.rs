//! Attachment processing for multimodal messages
//!
//! Processes images, audio, and other attachments to augment message context

mod animated;
pub mod chat;
pub mod download;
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

/// Largest image fetched unless configured, in bytes
const DEFAULT_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Largest video, audio clip or file fetched unless configured, in bytes
const DEFAULT_MAX_VIDEO_BYTES: usize = 50 * 1024 * 1024;

/// Bytes one message's attachments may hold together unless configured
const DEFAULT_MAX_MESSAGE_BYTES: usize = 100 * 1024 * 1024;
/// Longest MP3 decoded for transcription unless configured, in seconds
const DEFAULT_MAX_AUDIO_SECONDS: u32 = 10 * 60;

/// Largest plain text file read into a turn, in bytes, the same as in the
/// apps
const MAX_TEXT_BYTES: usize = 200 * 1024;

/// Whether a file is plain text, Markdown or CSV, by its type or its name
fn is_plain_text(attachment: &Attachment) -> bool {
    let mime_type = attachment.mime_type.to_lowercase();
    let essence = mime_type.split(';').next().unwrap_or_default().trim();
    if matches!(essence, "text/plain" | "text/markdown" | "text/csv") {
        return true;
    }
    matches!(essence, "" | "application/octet-stream")
        && attachment
            .filename
            .as_deref()
            .is_some_and(|name| crate::channels::mime_from_name(name).starts_with("text/"))
}

/// An image or video fetched and screened, ready to describe
enum Screened {
    /// It could not be fetched or read: the turn reads this placeholder
    Unavailable(String),
    /// Screening refused the image
    RefusedImage,
    /// Screening refused one of the video's keyframes
    RefusedVideo,
    /// Screening approved the image's bytes
    Image(Vec<u8>),
    /// Screening approved every one of the video's keyframes
    Video(Vec<Vec<u8>>),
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
    /// Largest image fetched, in bytes
    max_image_bytes: usize,
    /// Largest video, audio clip or file fetched, in bytes
    max_video_bytes: usize,
    /// Bytes one message's attachments may hold together
    max_message_bytes: usize,
    /// Longest MP3 decoded for transcription, in seconds
    max_audio_seconds: u32,
    /// See Less screening every image and keyframe passes before a model
    /// sees it
    screening: ImageScreening,
    /// Keyframes to use in place of extracting them (tests)
    #[cfg(test)]
    test_keyframes: Option<Vec<Vec<u8>>>,
}

/// The gateway client one turn's attachment AI runs on
#[derive(Clone, Copy)]
struct Turn<'a> {
    vision: Option<&'a VisionClient>,
    synapse: Option<&'a Arc<SynapseClient>>,
    /// What the message's attachments may still hold in memory
    budget: &'a download::Budget,
    /// The channel the message came from, which fetches its own files
    channel: Option<&'a dyn Channel>,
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
            client: download::client(),
            max_video_frames: 3,
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            max_video_bytes: DEFAULT_MAX_VIDEO_BYTES,
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            max_audio_seconds: DEFAULT_MAX_AUDIO_SECONDS,
            screening: ImageScreening::default(),
            #[cfg(test)]
            test_keyframes: None,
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

    /// Set the largest image, and the largest video, audio clip or file,
    /// fetched in bytes. Anything bigger is left as a placeholder
    #[must_use]
    pub const fn with_max_sizes(mut self, image_bytes: usize, video_bytes: usize) -> Self {
        self.max_image_bytes = image_bytes;
        self.max_video_bytes = video_bytes;
        self
    }

    /// Set the bytes one message's attachments may hold together, and the
    /// longest MP3 decoded for transcription in seconds
    #[must_use]
    pub const fn with_message_limits(mut self, message_bytes: usize, audio_seconds: u32) -> Self {
        self.max_message_bytes = message_bytes;
        self.max_audio_seconds = audio_seconds;
        self
    }

    /// The size cap for an attachment of `kind`, in bytes
    #[must_use]
    pub const fn size_cap(&self, kind: &AttachmentKind) -> usize {
        match kind {
            AttachmentKind::Image => self.max_image_bytes,
            AttachmentKind::Video | AttachmentKind::Audio | AttachmentKind::File => {
                self.max_video_bytes
            }
        }
    }

    /// A fresh byte budget for one message's attachments
    #[must_use]
    pub const fn message_budget(&self) -> download::Budget {
        download::Budget::new(self.max_message_bytes)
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
        self.process_from(attachments, gateway, None).await
    }

    /// [`Self::process_attachments`] for files `channel` fetches, since many
    /// platforms serve them only to the bot's own login
    async fn process_from(
        &self,
        attachments: &[Attachment],
        gateway: Option<&Arc<SynapseClient>>,
        channel: Option<&dyn Channel>,
    ) -> Result<ProcessedAttachments> {
        if attachments.is_empty() {
            return Ok(ProcessedAttachments::default());
        }

        let vision = gateway.map(|client| {
            VisionClient::from_synapse(Arc::clone(client)).with_model(self.vision_model.clone())
        });
        let budget = self.message_budget();
        let turn = Turn {
            vision: vision.as_ref(),
            synapse: gateway,
            budget: &budget,
            channel,
        };

        // Every image and video is fetched, its keyframes extracted, and all
        // of it screened at once, under one deadline for the whole message.
        // Only then is anything described, transcribed or read
        let deadline = self.screening.deadline_from_now();
        let screened = futures::future::join_all(attachments.iter().map(|attachment| async move {
            let visual = matches!(
                attachment.kind,
                AttachmentKind::Image | AttachmentKind::Video
            );
            if !visual || turn.vision.is_none() {
                return None;
            }
            let screening = self.screen_media(attachment, turn, deadline);
            // Whatever is not fetched and checked by the deadline is left out
            Some(
                tokio::time::timeout_at(deadline, screening)
                    .await
                    .unwrap_or_else(|_| {
                        tracing::warn!(
                            verdict = "unavailable",
                            "channel media screening timed out"
                        );
                        if matches!(attachment.kind, AttachmentKind::Video) {
                            Screened::RefusedVideo
                        } else {
                            Screened::RefusedImage
                        }
                    }),
            )
        }))
        .await;

        let mut parts = Vec::new();
        let mut refused = 0;

        for (attachment, screened) in attachments.iter().zip(screened) {
            let processed = match (screened, turn.vision) {
                (Some(screened), Some(vision)) => {
                    self.describe_screened(attachment, screened, vision).await
                }
                _ => self.process_single(attachment, turn).await,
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
    pub async fn channel_turn(
        &self,
        channel: &dyn Channel,
        msg: &IncomingMessage,
        has_text: bool,
        gateway: Option<&Arc<SynapseClient>>,
    ) -> Option<String> {
        if msg.attachments.is_empty() {
            return Some(String::new());
        }

        let processed = self
            .process_from(&msg.attachments, gateway, Some(channel))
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

    /// Process an attachment that needs no screening: audio, files, and
    /// images or video left as placeholders without a vision model
    async fn process_single(&self, attachment: &Attachment, turn: Turn<'_>) -> Processed {
        match attachment.kind {
            AttachmentKind::Image => format!(
                "[Image: {}]",
                attachment.filename.as_deref().unwrap_or("image")
            )
            .into(),
            AttachmentKind::Video => format!(
                "[Video: {}]",
                attachment.filename.as_deref().unwrap_or("video")
            )
            .into(),
            AttachmentKind::Audio => self.process_audio(attachment, turn).await.into(),
            AttachmentKind::File => self.process_file(attachment, turn).await.into(),
        }
    }

    /// Fetch an image or video and screen it (every keyframe of a video) by
    /// `deadline`. See Less checks only an image's first frame, so an
    /// animated one, which would show the model frames it never checked, is
    /// refused
    async fn screen_media(
        &self,
        attachment: &Attachment,
        turn: Turn<'_>,
        deadline: tokio::time::Instant,
    ) -> Screened {
        let video = matches!(attachment.kind, AttachmentKind::Video);
        let filename =
            attachment
                .filename
                .as_deref()
                .unwrap_or(if video { "video" } else { "image" });
        let label = if video { "Video" } else { "Image" };

        let data = match self.fetch(attachment, turn).await {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(error = %e, "failed to download {}", label.to_lowercase());
                return Screened::Unavailable(format!(
                    "[{label}: {filename} (could not download)]"
                ));
            }
        };

        if !video {
            if animated::is_animated(&data)
                || !self
                    .screening
                    .allows_all_before(&[&data], &attachment.mime_type, deadline)
                    .await
            {
                return Screened::RefusedImage;
            }
            return Screened::Image(data);
        }

        let frames = match self.keyframes(&data).await {
            Ok(frames) if !frames.is_empty() => frames,
            Ok(_) => {
                tracing::debug!("no keyframes extracted from video");
                return Screened::Unavailable(format!("[Video: {filename}]"));
            }
            Err(e) => {
                tracing::warn!(error = %e, "keyframe extraction failed");
                return Screened::Unavailable(format!("[Video: {filename}]"));
            }
        };

        // One refused keyframe keeps the whole video from the model
        let frame_bytes: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
        if !self
            .screening
            .allows_all_before(&frame_bytes, "image/jpeg", deadline)
            .await
        {
            return Screened::RefusedVideo;
        }
        Screened::Video(frames)
    }

    /// A video's keyframes
    async fn keyframes(&self, data: &[u8]) -> Result<Vec<Vec<u8>>> {
        #[cfg(test)]
        if let Some(frames) = &self.test_keyframes {
            return Ok(frames.clone());
        }
        video::extract_keyframes(data, self.max_video_frames).await
    }

    /// Describe an image or video screening approved, with vision
    async fn describe_screened(
        &self,
        attachment: &Attachment,
        screened: Screened,
        vision: &VisionClient,
    ) -> Processed {
        let image_data = match screened {
            Screened::Unavailable(placeholder) => return placeholder.into(),
            Screened::RefusedImage => return Processed::refused(REFUSED_IMAGE_NOTE),
            Screened::RefusedVideo => return Processed::refused(REFUSED_VIDEO_NOTE),
            Screened::Video(frames) => {
                let filename = attachment.filename.as_deref().unwrap_or("video");
                return Self::describe_keyframes(filename, &frames, vision)
                    .await
                    .into();
            }
            Screened::Image(data) => data,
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
    async fn process_audio(&self, attachment: &Attachment, turn: Turn<'_>) -> String {
        let Some(synapse) = turn.synapse else {
            return format!(
                "[Audio: {}]",
                attachment.filename.as_deref().unwrap_or("audio")
            );
        };

        // Get audio data
        let audio_data = match self.fetch(attachment, turn).await {
            Ok(data) => data,
            Err(e) => {
                tracing::warn!(error = %e, "failed to download audio");
                return format!(
                    "[Audio: {} (could not download)]",
                    attachment.filename.as_deref().unwrap_or("audio")
                );
            }
        };

        // Convert to WAV if needed, off the async runtime since decoding is
        // CPU-bound, and transcribe
        let mime_type = attachment.mime_type.clone();
        let max_seconds = self.max_audio_seconds;
        let converted = tokio::task::spawn_blocking(move || {
            convert_to_wav(&audio_data, &mime_type, max_seconds)
        })
        .await
        .unwrap_or_else(|e| Err(WavError::Failed(crate::Error::Attachment(e.to_string()))));
        let wav_data = match converted {
            Ok(data) => data,
            Err(WavError::TooLong) => {
                tracing::warn!(max_seconds, "audio longer than the transcription limit");
                return format!(
                    "[Audio: {} (too long)]",
                    attachment.filename.as_deref().unwrap_or("audio")
                );
            }
            Err(WavError::Failed(e)) => {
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

    /// Describe a video's screened keyframes with vision
    async fn describe_keyframes(
        filename: &str,
        frames: &[Vec<u8>],
        vision: &VisionClient,
    ) -> String {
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
            return format!("[Video: {filename}]");
        }

        format!("[Video: {filename}]\n{}", descriptions.join("\n"))
    }

    /// Process a generic file attachment, extracting text from PDFs
    async fn process_file(&self, attachment: &Attachment, turn: Turn<'_>) -> String {
        let filename = attachment.filename.as_deref().unwrap_or("file");

        if pdf::is_pdf_attachment(&attachment.mime_type) {
            let data = match self.fetch(attachment, turn).await {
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
        } else if is_plain_text(attachment) {
            match self.fetch_text(attachment, turn).await {
                Ok(text) => format!("[File: {filename}]\n{text}"),
                Err(e) => {
                    tracing::warn!(error = %e, "failed to read text file");
                    format!("[File: {filename} (could not be read)]")
                }
            }
        } else {
            format!("[File: {filename} ({})]", attachment.mime_type)
        }
    }

    /// The text of a plain text file, at most [`MAX_TEXT_BYTES`]
    async fn fetch_text(&self, attachment: &Attachment, turn: Turn<'_>) -> Result<String> {
        let data = self
            .fetch_within(attachment, turn, self.max_video_bytes.min(MAX_TEXT_BYTES))
            .await?;
        String::from_utf8(data).map_err(|_| crate::Error::Attachment("not UTF-8 text".to_string()))
    }

    /// An attachment's bytes, fetched by the channel it came from
    async fn fetch(&self, attachment: &Attachment, turn: Turn<'_>) -> Result<Vec<u8>> {
        self.fetch_within(attachment, turn, self.size_cap(&attachment.kind))
            .await
    }

    /// [`Self::fetch`] with a cap of its own
    async fn fetch_within(
        &self,
        attachment: &Attachment,
        turn: Turn<'_>,
        cap: usize,
    ) -> Result<Vec<u8>> {
        if attachment.data.is_none()
            && let Some(channel) = turn.channel
            && let Some(fetched) = channel.fetch_attachment(attachment, cap, turn.budget).await
        {
            return fetched;
        }
        self.fetch_plain(attachment, cap, turn.budget).await
    }

    /// Get attachment data from URL or inline data, refusing anything over
    /// its kind's size cap or past the message's `budget`
    #[cfg(test)]
    async fn get_attachment_data(
        &self,
        attachment: &Attachment,
        budget: &download::Budget,
    ) -> Result<Vec<u8>> {
        self.fetch_plain(attachment, self.size_cap(&attachment.kind), budget)
            .await
    }

    /// An attachment's bytes, inline or from its URL with no login
    async fn fetch_plain(
        &self,
        attachment: &Attachment,
        cap: usize,
        budget: &download::Budget,
    ) -> Result<Vec<u8>> {
        if let Some(data) = &attachment.data {
            return download::take_capped(data, cap, budget);
        }

        let url = attachment
            .url
            .as_ref()
            .ok_or_else(|| crate::Error::Attachment("No URL or data for attachment".to_string()))?;
        download::fetch_capped(self.client.get(url), cap, budget).await
    }
}

/// Why audio could not be made into WAV
#[derive(Debug)]
enum WavError {
    /// Longer than the transcription limit
    TooLong,
    /// Unsupported or undecodable
    Failed(crate::Error),
}

impl From<crate::Error> for WavError {
    fn from(e: crate::Error) -> Self {
        Self::Failed(e)
    }
}

/// Convert audio to WAV format for STT, refusing MP3 longer than
/// `max_seconds`
fn convert_to_wav(
    data: &[u8],
    mime_type: &str,
    max_seconds: u32,
) -> std::result::Result<Vec<u8>, WavError> {
    match mime_type {
        "audio/wav" | "audio/wave" | "audio/x-wav" => Ok(data.to_vec()),
        "audio/mpeg" | "audio/mp3" => convert_mp3_to_wav(data, max_seconds),
        "audio/ogg" | "audio/opus" => {
            // OGG/Opus conversion would require additional dependencies
            Err(WavError::Failed(crate::Error::Attachment(
                "OGG/Opus conversion not yet supported".to_string(),
            )))
        }
        _ => {
            // Try to use as-is and let the gateway STT provider handle it
            Ok(data.to_vec())
        }
    }
}

/// Convert MP3 to WAV using minimp3, stopping once the decoded audio passes
/// `max_seconds` so a long low-bitrate file never grows past that in memory
#[allow(clippy::cast_sign_loss, clippy::cast_precision_loss)]
fn convert_mp3_to_wav(mp3_data: &[u8], max_seconds: u32) -> std::result::Result<Vec<u8>, WavError> {
    use crate::voice::samples_to_wav;

    let mut decoder = minimp3::Decoder::new(mp3_data);
    let mut samples: Vec<f32> = Vec::new();
    let mut sample_rate = 16000_u32;
    // Decoded length so far, in seconds, whatever each frame's rate
    let mut seconds = 0.0_f64;

    loop {
        match decoder.next_frame() {
            Ok(frame) => {
                sample_rate = frame.sample_rate as u32;
                let channels = frame.channels.max(1);
                let frame_samples = frame.data.len() / channels;
                seconds += frame_samples as f64 / f64::from(sample_rate.max(1));
                if seconds > f64::from(max_seconds) {
                    return Err(WavError::TooLong);
                }
                // Convert to mono f32 if stereo
                if channels == 2 {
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
                return Err(WavError::Failed(crate::Error::Attachment(format!(
                    "MP3 decode error: {e}"
                ))));
            }
        }
    }

    // Resample to 16kHz if needed
    let resampled = if sample_rate == 16000 {
        samples
    } else {
        resample_audio(&samples, sample_rate, 16000)?
    };

    Ok(samples_to_wav(&resampled, 16000)?)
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

    /// A video whose keyframes are `frames`, so no ffmpeg is needed
    fn video(processor: AttachmentProcessor, frames: usize) -> (AttachmentProcessor, Attachment) {
        let processor = AttachmentProcessor {
            test_keyframes: Some(vec![vec![0xff, 0xd8, 0xff]; frames]),
            ..processor
        };
        let attachment = Attachment {
            kind: AttachmentKind::Video,
            url: None,
            data: Some(vec![0, 0, 0, 0x18]),
            mime_type: "video/mp4".to_string(),
            filename: Some("clip.mp4".to_string()),
        };
        (processor, attachment)
    }

    #[tokio::test]
    async fn one_refused_keyframe_keeps_the_whole_video_from_the_model() {
        let (url, described) = fake_services().await;
        let turn = Arc::new(SynapseClient::new(&url).unwrap());
        let screening =
            || ImageScreening::new(Some(SeeLessClient::new(&url, Some("key".into()))), true);

        // fake See Less blocks the second keyframe it sees
        let (processor, clip) = video(
            AttachmentProcessor::new("vision".into(), "stt".into())
                .with_image_screening(screening()),
            2,
        );
        let processed = processor
            .process_attachments(std::slice::from_ref(&clip), Some(&turn))
            .await
            .unwrap();
        assert!(processed.only_refused);
        assert_eq!(processed.text, REFUSED_VIDEO_NOTE);
        assert_eq!(described.load(Ordering::SeqCst), 0);

        // Frames that all pass are described
        let (processor, clip) = video(
            AttachmentProcessor::new("vision".into(), "stt".into())
                .with_image_screening(screening()),
            1,
        );
        let processed = processor
            .process_attachments(std::slice::from_ref(&clip), Some(&turn))
            .await
            .unwrap();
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

    /// A fake gateway whose vision replies take `vision_delay`, with a fake
    /// See Less on the same address that allows every image after
    /// `screen_delay`
    async fn slow_services(
        screen_delay: std::time::Duration,
        vision_delay: std::time::Duration,
    ) -> String {
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(move || async move {
                    tokio::time::sleep(vision_delay).await;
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
                }),
            )
            .route(
                "/v1/moderate/image",
                post(move || async move {
                    tokio::time::sleep(screen_delay).await;
                    axum::Json(serde_json::json!({ "verdict": "allow" }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_video_is_screened_with_the_images_before_any_is_described() {
        // Screening takes 400ms and describing 500ms an image, so describing
        // three images first would leave the video past the 1s deadline
        let url = slow_services(
            std::time::Duration::from_millis(400),
            std::time::Duration::from_millis(500),
        )
        .await;
        let turn = Arc::new(SynapseClient::new(&url).unwrap());
        let (processor, clip) = video(
            AttachmentProcessor::new("vision".into(), "stt".into()).with_image_screening(
                ImageScreening::new(Some(SeeLessClient::new(&url, Some("key".into()))), true)
                    .with_deadline(std::time::Duration::from_secs(1)),
            ),
            2,
        );
        let attachments = [png("a.png"), png("b.png"), png("c.png"), clip];

        let processed = processor
            .process_attachments(&attachments, Some(&turn))
            .await
            .unwrap();

        assert!(!processed.refused, "{}", processed.text);
        assert!(
            processed
                .text
                .contains("[Video: clip.mp4]\nFrame 1: a frame\nFrame 2: a frame"),
            "{}",
            processed.text
        );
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

    /// A media host serving `bytes` bytes, declaring its length at
    /// `/declared` and streaming it in pieces without one at `/streamed`
    async fn media_host(bytes: usize) -> String {
        let app = Router::new()
            .route(
                "/declared",
                axum::routing::get(move || async move { vec![0x89; bytes] }),
            )
            .route(
                "/streamed",
                axum::routing::get(move || async move {
                    let pieces = (0..bytes.div_ceil(256)).map(move |i| {
                        let len = 256.min(bytes - i * 256);
                        Ok::<_, std::io::Error>(axum::body::Bytes::from(vec![0x89; len]))
                    });
                    axum::body::Body::from_stream(futures::stream::iter(pieces))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn hosted(kind: AttachmentKind, url: String, name: &str) -> Attachment {
        Attachment {
            kind,
            url: Some(url),
            data: None,
            mime_type: "application/octet-stream".to_string(),
            filename: Some(name.to_string()),
        }
    }

    #[tokio::test]
    async fn a_download_over_its_kinds_cap_is_left_as_a_placeholder() {
        let processor =
            AttachmentProcessor::new("vision".into(), "stt".into()).with_max_sizes(1024, 2048);
        let big = media_host(4096).await;

        // Declared too big, and too big without saying so
        for path in ["declared", "streamed"] {
            let image = hosted(AttachmentKind::Image, format!("{big}/{path}"), "big.png");
            let err = processor
                .get_attachment_data(&image, &processor.message_budget())
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("larger than 1024 bytes"),
                "{path}: {err}"
            );

            let video = hosted(AttachmentKind::Video, format!("{big}/{path}"), "big.mp4");
            let err = processor
                .get_attachment_data(&video, &processor.message_budget())
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("larger than 2048 bytes"),
                "{path}: {err}"
            );
        }

        // Within the caps, each kind's own limit applies
        let mid = media_host(1536).await;
        for path in ["declared", "streamed"] {
            let image = hosted(AttachmentKind::Image, format!("{mid}/{path}"), "mid.png");
            assert!(
                processor
                    .get_attachment_data(&image, &processor.message_budget())
                    .await
                    .is_err(),
                "{path}"
            );
            let video = hosted(AttachmentKind::Video, format!("{mid}/{path}"), "mid.mp4");
            assert_eq!(
                processor
                    .get_attachment_data(&video, &processor.message_budget())
                    .await
                    .unwrap()
                    .len(),
                1536,
                "{path}"
            );
        }

        // An oversized image in a message shows as could not download
        let (gateway, described) = fake_services().await;
        let turn = Arc::new(SynapseClient::new(&gateway).unwrap());
        let processor = processor.with_image_screening(ImageScreening::new(
            Some(SeeLessClient::new(&gateway, Some("key".into()))),
            true,
        ));
        let image = hosted(AttachmentKind::Image, format!("{big}/streamed"), "big.png");
        let processed = processor
            .process_attachments(std::slice::from_ref(&image), Some(&turn))
            .await
            .unwrap();
        assert_eq!(processed.text, "[Image: big.png (could not download)]");
        assert!(!processed.refused);
        assert_eq!(described.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_download_exactly_at_its_cap_is_kept() {
        let processor =
            AttachmentProcessor::new("vision".into(), "stt".into()).with_max_sizes(1024, 2048);
        let host = media_host(1024).await;
        for path in ["declared", "streamed"] {
            let image = hosted(AttachmentKind::Image, format!("{host}/{path}"), "edge.png");
            let data = processor
                .get_attachment_data(&image, &processor.message_budget())
                .await
                .unwrap();
            assert_eq!(data.len(), 1024, "{path}");
        }
    }

    #[tokio::test]
    async fn a_messages_downloads_share_one_byte_budget() {
        let processor = AttachmentProcessor::new("vision".into(), "stt".into())
            .with_max_sizes(1024, 2048)
            .with_message_limits(1000, 600);
        let host = media_host(600).await;

        // Three at once fit a 2048 cap each, but only one fits the 1000 budget
        for path in ["declared", "streamed"] {
            let budget = processor.message_budget();
            let clips: Vec<_> = (0..3)
                .map(|i| {
                    hosted(
                        AttachmentKind::Video,
                        format!("{host}/{path}"),
                        &format!("{i}.mp4"),
                    )
                })
                .collect();
            let results = futures::future::join_all(
                clips
                    .iter()
                    .map(|clip| processor.get_attachment_data(clip, &budget)),
            )
            .await;
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{path}");

            // What the refused ones read is given back
            assert_eq!(budget.remaining(), 400, "{path}");
        }

        // Bytes already in memory count too
        let budget = processor.message_budget();
        let inline = |kind| Attachment {
            kind,
            url: None,
            data: Some(vec![0; 600]),
            mime_type: "video/mp4".to_string(),
            filename: None,
        };
        assert!(
            processor
                .get_attachment_data(&inline(AttachmentKind::Video), &budget)
                .await
                .is_ok()
        );
        assert!(
            processor
                .get_attachment_data(&inline(AttachmentKind::Video), &budget)
                .await
                .is_err()
        );
    }

    #[test]
    fn an_mp3_longer_than_the_limit_is_not_decoded() {
        // Stereo is counted by its length, not its two channels' samples
        for mp3 in [
            &include_bytes!("../../tests/fixtures/three_seconds.mp3")[..],
            &include_bytes!("../../tests/fixtures/three_seconds_stereo.mp3")[..],
        ] {
            assert!(matches!(convert_mp3_to_wav(mp3, 2), Err(WavError::TooLong)));
            let wav = convert_mp3_to_wav(mp3, 4).unwrap();
            assert_eq!(&wav[..4], b"RIFF");
        }
    }

    /// A platform that hands over its files only when asked itself
    struct OwnFiles;

    #[async_trait::async_trait]
    impl Channel for OwnFiles {
        fn name(&self) -> &'static str {
            "own"
        }

        async fn connect(&mut self) -> Result<()> {
            Ok(())
        }

        async fn disconnect(&mut self) -> Result<()> {
            Ok(())
        }

        async fn send(&self, _message: OutgoingMessage) -> Result<()> {
            Ok(())
        }

        fn is_connected(&self) -> bool {
            true
        }

        async fn fetch_attachment(
            &self,
            attachment: &Attachment,
            cap: usize,
            budget: &download::Budget,
        ) -> Option<Result<Vec<u8>>> {
            let size = attachment.url.as_deref()?.strip_prefix("own://")?;
            let data = vec![b'a'; size.parse().unwrap()];
            Some(download::take_capped(&data, cap, budget))
        }
    }

    #[tokio::test]
    async fn a_channel_fetches_its_own_files() {
        let processor = AttachmentProcessor::new("vision".into(), "stt".into());
        let read = async |url: String, mime_type: &str, filename: &str| {
            let msg = IncomingMessage {
                id: "1".into(),
                channel_id: "c".into(),
                sender_id: "s".into(),
                sender_name: "s".into(),
                content: String::new(),
                is_dm: true,
                reply_to: None,
                attachments: vec![Attachment::from_url(
                    url,
                    mime_type.into(),
                    Some(filename.into()),
                )],
                thread_id: None,
                callback_data: None,
            };
            processor
                .channel_turn(&OwnFiles, &msg, false, None)
                .await
                .unwrap()
        };

        // Known as text by its type, or by its name when the type says nothing
        assert_eq!(
            read("own://3".into(), "text/csv", "a.csv").await,
            "[File: a.csv]\naaa"
        );
        assert_eq!(
            read("own://3".into(), "application/octet-stream", "a.md").await,
            "[File: a.md]\naaa"
        );
        assert_eq!(
            read(
                format!("own://{}", MAX_TEXT_BYTES + 1),
                "text/plain",
                "a.txt"
            )
            .await,
            "[File: a.txt (could not be read)]"
        );
        // Other files stay named, and are not fetched
        assert_eq!(
            read("own://3".into(), "application/zip", "a.zip").await,
            "[File: a.zip (application/zip)]"
        );
    }
}
