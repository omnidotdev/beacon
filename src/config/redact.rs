//! `Debug` output that never shows a key, token or secret
//!
//! Config types that hold one implement `Debug` through [`redacted_debug`],
//! which prints every other field as usual and each secret field only as
//! `<redacted>` or `<unset>`, so `debug!(?config)` cannot leak it

use std::collections::HashMap;
use std::fmt;

/// A value that is either set or not, and is never shown
pub trait Secret {
    /// Whether there is a value to hide
    fn is_set(&self) -> bool;
}

impl Secret for String {
    fn is_set(&self) -> bool {
        !self.is_empty()
    }
}

impl<T: Secret> Secret for Option<T> {
    fn is_set(&self) -> bool {
        self.as_ref().is_some_and(Secret::is_set)
    }
}

impl<T> Secret for Vec<T> {
    fn is_set(&self) -> bool {
        !self.is_empty()
    }
}

impl<K, V, S> Secret for HashMap<K, V, S> {
    fn is_set(&self) -> bool {
        !self.is_empty()
    }
}

/// Shows a [`Secret`] only as `<redacted>` or `<unset>`
pub struct Redacted<'a, T: Secret>(pub &'a T);

impl<T: Secret> fmt::Debug for Redacted<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_set() {
            "<redacted>"
        } else {
            "<unset>"
        })
    }
}

/// Implement `Debug` for a struct, showing the fields before `secret` as
/// usual and the ones after it only through [`Redacted`]
macro_rules! redacted_debug {
    ($ty:ident { $($field:ident),* $(,)? } secret { $($secret:ident),* $(,)? }) => {
        impl ::std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(stringify!($ty))
                    $(.field(stringify!($field), &self.$field))*
                    $(.field(
                        stringify!($secret),
                        &$crate::config::redact::Redacted(&self.$secret),
                    ))*
                    .finish()
            }
        }
    };
}

pub(crate) use redacted_debug;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_show_only_whether_they_are_set() {
        assert_eq!(format!("{:?}", Redacted(&"key".to_string())), "<redacted>");
        assert_eq!(format!("{:?}", Redacted(&String::new())), "<unset>");
        assert_eq!(
            format!("{:?}", Redacted(&Some("key".to_string()))),
            "<redacted>"
        );
        assert_eq!(format!("{:?}", Redacted(&None::<String>)), "<unset>");
        assert_eq!(format!("{:?}", Redacted(&Some(String::new()))), "<unset>");
    }

    const SECRET: &str = "SECRET-VALUE";

    /// Whether `value`'s `Debug` output leaks [`SECRET`]
    fn leaks(value: &impl fmt::Debug) -> bool {
        format!("{value:?}").contains(SECRET) || format!("{value:#?}").contains(SECRET)
    }

    #[test]
    fn no_config_type_shows_its_secrets() {
        let secret = || SECRET.to_string();
        let some = || Some(SECRET.to_string());

        let keys = crate::config::ApiKeys {
            openai: some(),
            telegram: some(),
            matrix_access_token: some(),
            teams_client_secret: some(),
            teams_client_id: Some("app-id".to_string()),
            ..Default::default()
        };
        assert!(!leaks(&keys));
        // Fields that are not secret still show
        assert!(format!("{keys:?}").contains("app-id"));

        let mut telegram = crate::config::TelegramConfig::new(secret());
        telegram.webhook_secret = some();
        telegram.proxy = Some(format!("http://user:{SECRET}@proxy.example.com"));
        assert!(!leaks(&telegram));
        let account = crate::config::TelegramAccountConfig {
            bot_token: secret(),
            bot_username: None,
            require_mention_in_groups: None,
            reaction_level: None,
            ack_reaction: None,
            done_reaction: None,
            streaming_mode: None,
            text_chunk_limit: None,
        };
        assert!(!leaks(&account));

        assert!(!leaks(&crate::channels::twilio::TwilioConfig {
            account_sid: "AC1".to_string(),
            auth_token: secret(),
            phone_number: "+15551234567".to_string(),
            webhook_port: 8090,
            listen: crate::api::exposure::Listen::default(),
            webhook_url: None,
        }));
        assert!(!leaks(&crate::channels::feishu::FeishuConfig {
            app_id: "cli_1".to_string(),
            app_secret: secret(),
            verification_token: secret(),
            encrypt_key: some(),
            webhook_port: 8091,
            listen: crate::api::exposure::Listen::default(),
        }));
        assert!(!leaks(&crate::channels::line::LineConfig {
            channel_access_token: secret(),
            channel_secret: secret(),
            webhook_port: 8092,
            listen: crate::api::exposure::Listen::default(),
        }));
        assert!(!leaks(&crate::channels::irc::IrcConfig {
            server: "irc.example.com".to_string(),
            port: 6697,
            nickname: "beacon".to_string(),
            channels: Vec::new(),
            use_tls: true,
            password: some(),
        }));

        let file = crate::config::file::ApiKeysFileConfig {
            openai: some(),
            discord: some(),
            ..Default::default()
        };
        assert!(!leaks(&file));
        assert!(!leaks(&crate::config::file::FeishuFileConfig {
            app_secret: some(),
            verification_token: some(),
            encrypt_key: some(),
            ..Default::default()
        }));
        assert!(!leaks(&crate::config::file::TwilioFileConfig {
            auth_token: some(),
            ..Default::default()
        }));
        assert!(!leaks(&crate::config::file::LineFileConfig {
            channel_access_token: some(),
            channel_secret: some(),
            ..Default::default()
        }));
        assert!(!leaks(&crate::config::file::IrcFileConfig {
            password: some(),
            ..Default::default()
        }));

        let auth = crate::security::AuthConfig {
            token: some(),
            password_hash: some(),
            ..Default::default()
        };
        assert!(!leaks(&auth));

        let request: crate::api::providers::ConfigureRequest =
            serde_json::from_value(serde_json::json!({ "provider": "openai", "api_key": SECRET }))
                .unwrap();
        assert!(!leaks(&request));
    }

    #[test]
    fn no_client_or_key_type_shows_its_secrets() {
        let secret = || SECRET.to_string();
        assert!(!leaks(&crate::integrations::VortexClient::new(
            "https://vortex.example.com",
            Some(secret()),
        )));
        assert!(!leaks(&crate::providers::resolver::ResolvedKey {
            api_key: secret(),
            model_override: None,
            is_user_key: true,
        }));
        let provisioned: crate::providers::provisioner::ProvisionedKey =
            serde_json::from_value(serde_json::json!({
                "apiKey": SECRET, "keyHint": "cret", "userId": "u", "plan": "free",
            }))
            .unwrap();
        assert!(!leaks(&provisioned));
    }
}
