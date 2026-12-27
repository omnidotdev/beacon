//! Translate beacon `Config` into `synapse_config::Config` for embedded mode
//!
//! Auto-configures LLM, STT, and TTS providers from available API keys

use secrecy::SecretString;
use synapse_config::llm::{LlmProviderConfig, LlmProviderType, ModelConfig};
use synapse_config::stt::{SttProviderConfig, SttProviderType};
use synapse_config::tts::{TtsProviderConfig, TtsProviderType};

/// Provider name for the user's own model server (`[llm] base_url`)
pub const LOCAL_PROVIDER: &str = "local";

/// Longest reply from a model server the user runs, in tokens. It costs them
/// nothing per token, so there is room for a long answer
const LOCAL_REPLY_TOKENS: u32 = 4096;

/// Longest reply to ask `model` for: `default`, or more from a local model
#[must_use]
pub fn reply_tokens(model: &str, default: u32) -> u32 {
    match model.split_once('/') {
        Some((LOCAL_PROVIDER, _)) => default.max(LOCAL_REPLY_TOKENS),
        _ => default,
    }
}

/// An OpenAI-compatible provider for the user's own model server. It sends no
/// API key, and `None` (with a warning) when the URL does not parse
fn local_provider(base_url: &str) -> Option<LlmProviderConfig> {
    match base_url.parse() {
        Ok(base_url) => Some(LlmProviderConfig {
            provider_type: LlmProviderType::Openai,
            api_key: None,
            base_url: Some(base_url),
            models: ModelConfig::default(),
            headers: vec![],
            forward_authorization: false,
            rate_limit: None,
        }),
        Err(e) => {
            tracing::warn!(error = %e, "llm base_url is not a valid URL, local models disabled");
            None
        }
    }
}

/// Build a `synapse_config::Config` from beacon's config
///
/// Maps API keys to LLM/STT/TTS providers:
/// - Anthropic key -> LLM `anthropic` provider
/// - `OpenAI` key -> LLM `openai` + STT `whisper` + TTS `openai`
/// - `OpenRouter` key -> LLM `openrouter` (via openai-compatible)
/// - `ElevenLabs` key -> TTS `elevenlabs`
/// - Deepgram key -> STT `deepgram`
#[must_use]
pub fn build_synapse_config(config: &super::Config) -> synapse_config::Config {
    let mut sc = synapse_config::Config::default();

    // LLM providers
    if let Some(ref key) = config.api_keys.anthropic {
        sc.llm.providers.insert(
            "anthropic".to_string(),
            LlmProviderConfig {
                provider_type: LlmProviderType::Anthropic,
                api_key: Some(SecretString::from(key.clone())),
                base_url: None,
                models: ModelConfig::default(),
                headers: vec![],
                forward_authorization: false,
                rate_limit: None,
            },
        );
    }

    if let Some(ref key) = config.api_keys.openai {
        sc.llm.providers.insert(
            "openai".to_string(),
            LlmProviderConfig {
                provider_type: LlmProviderType::Openai,
                api_key: Some(SecretString::from(key.clone())),
                base_url: None,
                models: ModelConfig::default(),
                headers: vec![],
                forward_authorization: false,
                rate_limit: None,
            },
        );
    }

    if let Some(ref key) = config.api_keys.openrouter {
        sc.llm.providers.insert(
            "openrouter".to_string(),
            LlmProviderConfig {
                provider_type: LlmProviderType::Openai,
                api_key: Some(SecretString::from(key.clone())),
                base_url: "https://openrouter.ai/api/v1".parse().ok(),
                models: ModelConfig::default(),
                headers: vec![],
                forward_authorization: false,
                rate_limit: None,
            },
        );
    }

    // A model server the user runs themselves, addressed as `local/<model>`
    if let Some(provider) = config.llm_base_url.as_deref().and_then(local_provider) {
        sc.llm
            .providers
            .insert(LOCAL_PROVIDER.to_string(), provider);
    }

    // STT providers
    if let Some(ref key) = config.api_keys.openai {
        sc.stt.providers.insert(
            "whisper".to_string(),
            SttProviderConfig {
                provider_type: SttProviderType::Whisper,
                api_key: Some(SecretString::from(key.clone())),
                base_url: None,
            },
        );
    }

    if let Some(ref key) = config.api_keys.deepgram {
        sc.stt.providers.insert(
            "deepgram".to_string(),
            SttProviderConfig {
                provider_type: SttProviderType::Deepgram,
                api_key: Some(SecretString::from(key.clone())),
                base_url: None,
            },
        );
    }

    // TTS providers
    if let Some(ref key) = config.api_keys.openai {
        sc.tts.providers.insert(
            "openai".to_string(),
            TtsProviderConfig {
                provider_type: TtsProviderType::OpenaiTts,
                api_key: Some(SecretString::from(key.clone())),
                base_url: None,
            },
        );
    }

    if let Some(ref key) = config.api_keys.elevenlabs {
        sc.tts.providers.insert(
            "elevenlabs".to_string(),
            TtsProviderConfig {
                provider_type: TtsProviderType::Elevenlabs,
                api_key: Some(SecretString::from(key.clone())),
                base_url: None,
            },
        );
    }

    sc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_local_model_gets_longer_replies() {
        assert_eq!(reply_tokens("local/hypha/chat", 1024), 4096);
        assert_eq!(reply_tokens("local/hypha/chat", 8192), 8192);
        assert_eq!(reply_tokens("anthropic/claude-sonnet-5-5", 1024), 1024);
        assert_eq!(reply_tokens("localhost/model", 1024), 1024);
    }

    #[test]
    fn local_provider_points_at_the_given_server_without_a_key() {
        let provider = local_provider("http://127.0.0.1:8080/v1").expect("valid url");
        assert!(matches!(provider.provider_type, LlmProviderType::Openai));
        assert!(provider.api_key.is_none());
        assert_eq!(
            provider.base_url.map(|url| url.to_string()).as_deref(),
            Some("http://127.0.0.1:8080/v1")
        );
    }

    #[test]
    fn local_provider_rejects_an_invalid_url() {
        assert!(local_provider("not a url").is_none());
    }
}
