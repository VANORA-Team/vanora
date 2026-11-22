//! What each bundled adapter needs, how a user gets it, and how to tell a
//! mistyped credential from a usable one before anything is sent anywhere.

use std::{collections::BTreeMap, net::SocketAddr};

use base64::Engine as _;
use url::Url;

/// How a field is entered and checked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldKind {
    /// A credential: masked while typed, never shown again.
    Secret,
    /// Plain text such as an app or corp ID.
    Text,
    /// A whole number such as the WeCom AgentId.
    Integer,
    /// A loopback `ip:port` the adapter listens on for platform callbacks.
    ListenAddress,
}

/// One environment variable the adapter reads.
#[derive(Debug)]
pub struct Field {
    pub env: &'static str,
    pub label: &'static str,
    /// One line on where to find the value.
    pub help: &'static str,
    pub kind: FieldKind,
    pub required: bool,
    /// What the adapter uses when the field is left blank.
    pub default: Option<&'static str>,
}

/// A platform that receives events on a local listener the platform must be
/// able to reach through a public HTTPS URL.
#[derive(Debug)]
pub struct Callback {
    /// The request path the adapter serves, such as `/feishu/event`.
    pub path: &'static str,
    /// The field holding the listen address.
    pub listen_env: &'static str,
}

/// One entry of the setup wizard's platform list.
#[derive(Debug)]
pub struct Platform {
    /// Stable key of the entry, also accepted by `/im <key>`.
    pub key: &'static str,
    /// The bundled adapter that runs it.
    pub adapter: &'static str,
    pub name: &'static str,
    /// One line shown next to the name in the platform list.
    pub summary: &'static str,
    /// Numbered instructions for creating the bot and finding its credentials.
    pub steps: &'static [&'static str],
    pub fields: &'static [Field],
    /// Settings this entry always writes, such as the Lark API origin.
    pub presets: &'static [(&'static str, &'static str)],
    /// Settings the adapter looks up itself that verification may learn, such
    /// as the Feishu bot's open_id. The wizard writes them when known.
    pub learned: &'static [&'static str],
    /// The variable that renames the adapter instance.
    pub instance_env: &'static str,
    pub callback: Option<Callback>,
    /// How to find your own sender ID when pairing by message is not possible.
    pub sender_id_help: &'static str,
}

impl Platform {
    /// Every variable the wizard manages for this platform: fields, presets,
    /// and learned settings. Saving replaces exactly these in a channel's `env`.
    pub fn managed_env(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.fields
            .iter()
            .map(|field| field.env)
            .chain(self.presets.iter().map(|(name, _)| *name))
            .chain(self.learned.iter().copied())
    }

    /// The instance name the adapter reports when `instance_env` is unset.
    pub fn default_instance(&self) -> &'static str {
        self.adapter
    }

    /// The field with this variable name.
    pub fn field(&self, env: &str) -> Option<&'static Field> {
        self.fields.iter().find(|field| field.env == env)
    }
}

const TELEGRAM_STEPS: &[&str] = &[
    "Open Telegram and start a chat with @BotFather (https://t.me/BotFather).",
    "Send /newbot, then pick a display name and a username that ends in \"bot\".",
    "BotFather replies with a token such as 123456789:AAH…; copy the whole token.",
    "Optional, for group chats: send /setprivacy to BotFather and choose Disable, or mention the bot in groups.",
];

const DISCORD_STEPS: &[&str] = &[
    "Open https://discord.com/developers/applications and click New Application.",
    "On the Bot page, click Reset Token and copy the token.",
    "On the same page, turn on Message Content Intent under Privileged Gateway Intents, then save.",
    "Once the token is checked, Vanora shows an invite link that adds the bot to your server.",
];

const FEISHU_STEPS: &[&str] = &[
    "Open the developer console at https://open.feishu.cn/app and create a custom app.",
    "Under Features, add the Bot capability. Under Permissions & Scopes, add the im:message scopes to receive messages and send them as the bot.",
    "Copy the App ID and App Secret from Credentials & Basic Info.",
    "Under Events & Callbacks, copy the Verification Token (and the Encrypt Key, if you turned encryption on).",
    "Set the request URL to https://<your public host>/feishu/event, forwarded to the listen address below, and subscribe to \"Receive messages\" (im.message.receive_v1).",
    "Create and publish a version of the app so people in your organization can message it.",
];

const LARK_STEPS: &[&str] = &[
    "Open the developer console at https://open.larksuite.com/app and create a custom app.",
    "Under Features, add the Bot capability. Under Permissions & Scopes, add the im:message scopes to receive messages and send them as the bot.",
    "Copy the App ID and App Secret from Credentials & Basic Info.",
    "Under Events & Callbacks, copy the Verification Token (and the Encrypt Key, if you turned encryption on).",
    "Set the request URL to https://<your public host>/feishu/event, forwarded to the listen address below, and subscribe to \"Receive messages\" (im.message.receive_v1).",
    "Create and publish a version of the app so people in your organization can message it.",
];

const WECOM_STEPS: &[&str] = &[
    "In the WeCom admin console (https://work.weixin.qq.com/wework_admin), open App Management and create a self-built app.",
    "Copy the app's AgentId and Secret. The Corp ID is under My Company › Company Information.",
    "Under Receive Messages, choose Set API Reception and generate a Token and an EncodingAESKey. Leave the page open.",
    "The URL is https://<your public host>/wecom/callback, forwarded to the listen address below. WeCom checks it when you save, which works while this wizard waits for your first message.",
    "If WeCom asks for it, add this computer's public IP address to the app's Trusted IPs.",
];

const FEISHU_FIELDS: &[Field] = &[
    Field {
        env: "FEISHU_APP_ID",
        label: "App ID",
        help: "Credentials & Basic Info › App ID (starts with cli_).",
        kind: FieldKind::Text,
        required: true,
        default: None,
    },
    Field {
        env: "FEISHU_APP_SECRET",
        label: "App Secret",
        help: "Credentials & Basic Info › App Secret.",
        kind: FieldKind::Secret,
        required: true,
        default: None,
    },
    Field {
        env: "FEISHU_VERIFICATION_TOKEN",
        label: "Verification Token",
        help: "Events & Callbacks › Encryption Strategy › Verification Token.",
        kind: FieldKind::Secret,
        required: false,
        default: None,
    },
    Field {
        env: "FEISHU_ENCRYPT_KEY",
        label: "Encrypt Key",
        help: "Only if you turned on encryption under Encryption Strategy.",
        kind: FieldKind::Secret,
        required: false,
        default: None,
    },
    Field {
        env: "FEISHU_LISTEN",
        label: "Listen address",
        help: "Where the adapter receives callbacks; forward your public HTTPS URL here.",
        kind: FieldKind::ListenAddress,
        required: false,
        default: Some("127.0.0.1:8090"),
    },
];

/// Every platform the wizard offers, in list order.
pub const PLATFORMS: &[Platform] = &[
    Platform {
        key: "telegram",
        adapter: "telegram",
        name: "Telegram",
        summary: "Bot token from @BotFather · no public URL needed",
        steps: TELEGRAM_STEPS,
        fields: &[Field {
            env: "TELEGRAM_BOT_TOKEN",
            label: "Bot token",
            help: "The token BotFather sent, such as 123456789:AAH…",
            kind: FieldKind::Secret,
            required: true,
            default: None,
        }],
        presets: &[],
        learned: &[],
        instance_env: "TELEGRAM_INSTANCE",
        callback: None,
        sender_id_help: "Your numeric Telegram user ID; @userinfobot replies with it.",
    },
    Platform {
        key: "discord",
        adapter: "discord",
        name: "Discord",
        summary: "Bot token from the Developer Portal · no public URL needed",
        steps: DISCORD_STEPS,
        fields: &[Field {
            env: "DISCORD_BOT_TOKEN",
            label: "Bot token",
            help: "Bot page › Reset Token. Paste it without the \"Bot \" prefix.",
            kind: FieldKind::Secret,
            required: true,
            default: None,
        }],
        presets: &[],
        learned: &[],
        instance_env: "DISCORD_INSTANCE",
        callback: None,
        sender_id_help: "Turn on Developer Mode (Settings › Advanced), then right-click your name › Copy User ID.",
    },
    Platform {
        key: "feishu",
        adapter: "feishu",
        name: "Feishu",
        summary: "Custom app with a bot · needs a public HTTPS URL for callbacks",
        steps: FEISHU_STEPS,
        fields: FEISHU_FIELDS,
        presets: &[],
        learned: &["FEISHU_BOT_OPEN_ID"],
        instance_env: "FEISHU_INSTANCE",
        callback: Some(Callback {
            path: "/feishu/event",
            listen_env: "FEISHU_LISTEN",
        }),
        sender_id_help: "Your open_id for this app (ou_…). Pairing by message finds it for you.",
    },
    Platform {
        key: "lark",
        adapter: "feishu",
        name: "Lark",
        summary: "Feishu for teams outside China · needs a public HTTPS URL",
        steps: LARK_STEPS,
        fields: FEISHU_FIELDS,
        presets: &[("FEISHU_API_BASE", "https://open.larksuite.com")],
        learned: &["FEISHU_BOT_OPEN_ID"],
        instance_env: "FEISHU_INSTANCE",
        callback: Some(Callback {
            path: "/feishu/event",
            listen_env: "FEISHU_LISTEN",
        }),
        sender_id_help: "Your open_id for this app (ou_…). Pairing by message finds it for you.",
    },
    Platform {
        key: "wecom",
        adapter: "wecom",
        name: "WeCom",
        summary: "Self-built app · needs a public HTTPS URL · direct text only",
        steps: WECOM_STEPS,
        fields: &[
            Field {
                env: "WECOM_CORP_ID",
                label: "Corp ID",
                help: "My Company › Company Information › Corp ID.",
                kind: FieldKind::Text,
                required: true,
                default: None,
            },
            Field {
                env: "WECOM_AGENT_ID",
                label: "AgentId",
                help: "The app's page in App Management › AgentId.",
                kind: FieldKind::Integer,
                required: true,
                default: None,
            },
            Field {
                env: "WECOM_CORP_SECRET",
                label: "Secret",
                help: "The app's page in App Management › Secret.",
                kind: FieldKind::Secret,
                required: true,
                default: None,
            },
            Field {
                env: "WECOM_TOKEN",
                label: "Token",
                help: "Receive Messages › Set API Reception › Token.",
                kind: FieldKind::Secret,
                required: true,
                default: None,
            },
            Field {
                env: "WECOM_ENCODING_AES_KEY",
                label: "EncodingAESKey",
                help: "Receive Messages › Set API Reception › EncodingAESKey (43 characters).",
                kind: FieldKind::Secret,
                required: true,
                default: None,
            },
            Field {
                env: "WECOM_LISTEN",
                label: "Listen address",
                help: "Where the adapter receives callbacks; forward your public HTTPS URL here.",
                kind: FieldKind::ListenAddress,
                required: false,
                default: Some("127.0.0.1:8091"),
            },
        ],
        presets: &[],
        learned: &[],
        instance_env: "WECOM_INSTANCE",
        callback: Some(Callback {
            path: "/wecom/callback",
            listen_env: "WECOM_LISTEN",
        }),
        sender_id_help: "Your WeCom account ID, shown on your member page under Contacts.",
    },
];

/// The platform with this key, compared without case.
pub fn platform(key: &str) -> Option<&'static Platform> {
    PLATFORMS
        .iter()
        .find(|platform| platform.key.eq_ignore_ascii_case(key.trim()))
}

/// Check one value as it is typed. `value` is what the user entered, before
/// trimming; an empty optional field is valid and means the default.
pub fn check_field(field: &Field, value: &str) -> Result<(), String> {
    let value = value.trim();
    if value.is_empty() {
        return if field.required {
            Err(format!("{} is required.", field.label))
        } else {
            Ok(())
        };
    }
    if field.env == "DISCORD_BOT_TOKEN"
        && value
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bot "))
    {
        return Err("Leave out the \"Bot \" prefix.".to_owned());
    }
    if field.kind != FieldKind::Text && value.chars().any(char::is_whitespace) {
        return Err("Remove the spaces inside the value.".to_owned());
    }
    match field.kind {
        FieldKind::Integer => {
            if value.parse::<u64>().is_err() {
                return Err(format!("{} is a whole number.", field.label));
            }
        }
        FieldKind::ListenAddress => {
            let address = value
                .parse::<SocketAddr>()
                .map_err(|_| "Use an IP address and a port, such as 127.0.0.1:8090.".to_owned())?;
            if !address.ip().is_loopback() {
                return Err(
                    "Listen on 127.0.0.1 and forward your public HTTPS URL to it; \
                     the adapter serves plain HTTP."
                        .to_owned(),
                );
            }
        }
        FieldKind::Secret | FieldKind::Text => {}
    }
    match field.env {
        "TELEGRAM_BOT_TOKEN" => check_telegram_token(value),
        "DISCORD_BOT_TOKEN" => check_discord_token(value),
        "FEISHU_APP_ID" if !value.starts_with("cli_") => {
            Err("Feishu and Lark App IDs start with cli_.".to_owned())
        }
        "WECOM_ENCODING_AES_KEY" => {
            let length = value.chars().count();
            if length != 43 || !value.chars().all(|ch| ch.is_ascii_alphanumeric()) {
                Err(format!(
                    "The EncodingAESKey is 43 letters and digits; this one has {length} characters."
                ))
            } else {
                Ok(())
            }
        }
        _ => Ok(()),
    }
}

/// Check the fields together, after each passed [`check_field`]. Returns the
/// variable to focus and the message.
pub fn check_values(
    platform: &Platform,
    values: &BTreeMap<String, String>,
) -> Result<(), (&'static str, String)> {
    for field in platform.fields {
        let value = values.get(field.env).map(String::as_str).unwrap_or("");
        check_field(field, value).map_err(|message| (field.env, message))?;
    }
    if platform.adapter == "feishu" {
        let filled = |name: &str| {
            values
                .get(name)
                .is_some_and(|value| !value.trim().is_empty())
        };
        if !filled("FEISHU_VERIFICATION_TOKEN") && !filled("FEISHU_ENCRYPT_KEY") {
            return Err((
                "FEISHU_VERIFICATION_TOKEN",
                "Enter the Verification Token or the Encrypt Key, so callbacks can be authenticated."
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

fn check_telegram_token(value: &str) -> Result<(), String> {
    let valid = value.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.chars().all(|ch| ch.is_ascii_digit())
            && secret.len() >= 30
            && secret
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
    });
    if valid {
        Ok(())
    } else {
        Err(
            "A bot token looks like 123456789:AAH…; copy the whole token from BotFather."
                .to_owned(),
        )
    }
}

fn check_discord_token(value: &str) -> Result<(), String> {
    let parts = value.split('.').collect::<Vec<_>>();
    let base64url = |part: &&str| {
        !part.is_empty()
            && part
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '='))
    };
    if parts.len() == 3 && parts.iter().all(base64url) {
        return Ok(());
    }
    if parts.len() == 1 && value.len() == 32 {
        return Err(
            "That looks like the OAuth2 client secret; copy the token from the Bot page instead."
                .to_owned(),
        );
    }
    Err(
        "A bot token has three parts separated by dots; copy it again from the Bot page."
            .to_owned(),
    )
}

/// The bot's user ID, which a Discord bot token starts with in base64.
pub fn discord_bot_id(token: &str) -> Option<String> {
    let first = token.trim().split('.').next()?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(first.trim_end_matches('='))
        .ok()?;
    let id = String::from_utf8(decoded).ok()?;
    (!id.is_empty() && id.chars().all(|ch| ch.is_ascii_digit())).then_some(id)
}

/// Permissions the Discord invite asks for: view channels, send messages,
/// embed links, attach files, read message history, and send in threads.
const DISCORD_INVITE_PERMISSIONS: u64 =
    (1 << 10) | (1 << 11) | (1 << 14) | (1 << 15) | (1 << 16) | (1 << 38);

/// The link that adds the bot to a server the user picks.
pub fn discord_invite_url(application_id: &str) -> String {
    format!(
        "https://discord.com/oauth2/authorize?client_id={application_id}&scope=bot&permissions={DISCORD_INVITE_PERMISSIONS}"
    )
}

/// The link that opens a chat with the bot and sends `/start <code>` on tap.
pub fn telegram_start_url(username: &str, code: &str) -> String {
    format!(
        "https://t.me/{}?start={code}",
        username.trim_start_matches('@')
    )
}

/// Whether `value` is an https URL, or http to a loopback host, the way the
/// adapters accept an API origin.
pub fn is_acceptable_api_base(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(|host| {
            let host = host.trim_start_matches('[').trim_end_matches(']');
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        }),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(platform: &str, env: &str) -> &'static Field {
        platform_field(super::platform(platform).expect("platform"), env)
    }

    fn platform_field(platform: &'static Platform, env: &str) -> &'static Field {
        platform.field(env).expect("field")
    }

    #[test]
    fn every_platform_runs_a_bundled_adapter() {
        for platform in PLATFORMS {
            assert!(
                crate::BUNDLED_ADAPTERS.contains(&platform.adapter),
                "{}",
                platform.key
            );
            assert!(!platform.steps.is_empty());
            assert!(platform.fields.iter().any(|field| field.required));
        }
        assert_eq!(platform("Lark").map(|p| p.adapter), Some("feishu"));
        assert!(platform("irc").is_none());
    }

    #[test]
    fn telegram_tokens_are_checked_for_shape() {
        let token = field("telegram", "TELEGRAM_BOT_TOKEN");
        check_field(token, "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw").expect("valid");
        check_field(token, "  123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw \n").expect("trimmed");
        for wrong in [
            "",
            "AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw",
            "123:short",
            "12 3:x",
        ] {
            assert!(check_field(token, wrong).is_err(), "{wrong:?}");
        }
    }

    #[test]
    fn discord_tokens_explain_common_mistakes() {
        let token = field("discord", "DISCORD_BOT_TOKEN");
        check_field(
            token,
            "MTIzNDU2Nzg5MDEyMzQ1Njc4.GabcDE.abcdefghijklmnopqrstuvwxyz0123456789AB",
        )
        .expect("valid");
        let prefixed = check_field(token, "Bot MTIz.Gab.cde").expect_err("prefix");
        assert!(prefixed.contains("prefix"), "{prefixed}");
        let secret = check_field(token, "abcdefghijklmnopqrstuvwxyz012345").expect_err("secret");
        assert!(secret.contains("client secret"), "{secret}");
    }

    #[test]
    fn the_discord_bot_id_comes_from_the_token() {
        // "123456789012345678" in unpadded base64url.
        let token = "MTIzNDU2Nzg5MDEyMzQ1Njc4.GabcDE.secret";
        assert_eq!(discord_bot_id(token).as_deref(), Some("123456789012345678"));
        assert_eq!(discord_bot_id("not-a-token"), None);
        let url = discord_invite_url("123456789012345678");
        assert!(url.contains("client_id=123456789012345678"), "{url}");
        assert!(url.contains("scope=bot"), "{url}");
    }

    #[test]
    fn wecom_aes_keys_need_43_characters() {
        let key = field("wecom", "WECOM_ENCODING_AES_KEY");
        check_field(key, &"a".repeat(43)).expect("valid");
        let error = check_field(key, &"a".repeat(42)).expect_err("short");
        assert!(error.contains("42"), "{error}");
        let agent = field("wecom", "WECOM_AGENT_ID");
        check_field(agent, "1000002").expect("number");
        assert!(check_field(agent, "abc").is_err());
    }

    #[test]
    fn listen_addresses_stay_on_loopback() {
        let listen = field("feishu", "FEISHU_LISTEN");
        check_field(listen, "").expect("blank means the default");
        check_field(listen, "127.0.0.1:9000").expect("loopback");
        assert!(check_field(listen, "localhost:9000").is_err());
        assert!(check_field(listen, "0.0.0.0:9000").is_err());
    }

    #[test]
    fn feishu_needs_a_way_to_authenticate_callbacks() {
        let feishu = platform("feishu").expect("feishu");
        let mut values = BTreeMap::from([
            ("FEISHU_APP_ID".to_owned(), "cli_a1b2c3".to_owned()),
            ("FEISHU_APP_SECRET".to_owned(), "secret".to_owned()),
        ]);
        let (focus, _) = check_values(feishu, &values).expect_err("no token or key");
        assert_eq!(focus, "FEISHU_VERIFICATION_TOKEN");
        values.insert("FEISHU_ENCRYPT_KEY".to_owned(), "key".to_owned());
        check_values(feishu, &values).expect("the encrypt key is enough");
        values.insert("FEISHU_APP_ID".to_owned(), "a1b2c3".to_owned());
        let (focus, message) = check_values(feishu, &values).expect_err("bad app id");
        assert_eq!(focus, "FEISHU_APP_ID");
        assert!(message.contains("cli_"), "{message}");
    }

    #[test]
    fn managed_variables_cover_presets_and_learned_settings() {
        let lark = platform("lark").expect("lark");
        let managed = lark.managed_env().collect::<Vec<_>>();
        assert!(managed.contains(&"FEISHU_APP_SECRET"));
        assert!(managed.contains(&"FEISHU_API_BASE"));
        assert!(managed.contains(&"FEISHU_BOT_OPEN_ID"));
    }

    #[test]
    fn telegram_start_links_carry_the_code() {
        assert_eq!(
            telegram_start_url("@vanora_bot", "482913"),
            "https://t.me/vanora_bot?start=482913"
        );
    }

    #[test]
    fn api_bases_are_https_or_loopback_http() {
        assert!(is_acceptable_api_base("https://api.telegram.org"));
        assert!(is_acceptable_api_base("http://127.0.0.1:9999"));
        assert!(!is_acceptable_api_base("http://api.telegram.org"));
    }
}
