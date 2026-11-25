//! Ask the platform whether the credentials work, before an adapter runs.
//!
//! A channel adapter completes its handshake before it contacts the platform,
//! so a running adapter proves nothing about its credentials. These checks call
//! the same APIs the adapters use and turn the answer into advice.

use std::{collections::BTreeMap, time::Duration};

use serde_json::{Value, json};

use super::catalog::{Platform, discord_bot_id, discord_invite_url, is_acceptable_api_base};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const DISCORD_USER_AGENT: &str = "VanoraDiscordAdapter (https://github.com/vanora, 0.1.0)";
/// Application flags that grant the Message Content intent: the verified
/// (`GATEWAY_MESSAGE_CONTENT`) and the unverified-app variant.
const DISCORD_MESSAGE_CONTENT_FLAGS: u64 = (1 << 18) | (1 << 19);
/// The longest platform message kept in an error.
const MAX_DETAIL: usize = 240;

/// What the platform confirmed about the credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verified {
    /// How the bot or app is known on the platform, such as `@vanora_bot`.
    pub identity: String,
    /// Advice that does not stop the setup.
    pub notes: Vec<String>,
    /// The Telegram bot username, for a one-tap pairing link.
    pub telegram_username: Option<String>,
    /// The link that adds a Discord bot to a server.
    pub discord_invite: Option<String>,
    /// Settings the adapter would otherwise look up, such as the Feishu bot
    /// open_id. Saving writes them.
    pub learned: BTreeMap<String, String>,
}

/// Check `values` (the platform's fields, by variable name) with the platform.
///
/// The error is a sentence for the user, with every credential redacted.
pub async fn verify(
    platform: &Platform,
    values: &BTreeMap<String, String>,
) -> Result<Verified, String> {
    let mut values = values
        .iter()
        .map(|(name, value)| (name.clone(), value.trim().to_owned()))
        .collect::<BTreeMap<_, _>>();
    for (name, value) in platform.presets {
        values
            .entry((*name).to_owned())
            .or_insert_with(|| (*value).to_owned());
    }
    let secrets = platform
        .fields
        .iter()
        .filter(|field| field.kind == super::FieldKind::Secret)
        .filter_map(|field| values.get(field.env).cloned())
        .collect::<Vec<_>>();
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(concat!("vanora-im-setup/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| format!("Could not start the HTTP client: {error}"))?;
    let result = match platform.adapter {
        "telegram" => verify_telegram(&client, &values).await,
        "discord" => verify_discord(&client, &values).await,
        "feishu" => verify_feishu(&client, &values).await,
        "wecom" => verify_wecom(&client, &values).await,
        other => Err(format!("There is no check for the {other} adapter.")),
    };
    result.map_err(|message| redact(&message, &secrets))
}

fn value<'a>(values: &'a BTreeMap<String, String>, name: &str) -> &'a str {
    values.get(name).map(String::as_str).unwrap_or("")
}

fn api_base(
    values: &BTreeMap<String, String>,
    name: &str,
    default: &str,
) -> Result<String, String> {
    let base = values
        .get(name)
        .map(String::as_str)
        .filter(|base| !base.is_empty())
        .unwrap_or(default);
    if !is_acceptable_api_base(base) {
        return Err(format!(
            "{name} must be an https URL, or http to this computer; it is {base:?}."
        ));
    }
    Ok(base.trim_end_matches('/').to_owned())
}

async fn verify_telegram(
    client: &reqwest::Client,
    values: &BTreeMap<String, String>,
) -> Result<Verified, String> {
    let base = api_base(values, "TELEGRAM_API_BASE", "https://api.telegram.org")?;
    let token = value(values, "TELEGRAM_BOT_TOKEN");
    let (status, body) = send(client.get(format!("{base}/bot{token}/getMe")), "Telegram").await?;
    if body.get("ok") != Some(&Value::Bool(true)) {
        if matches!(status, 401 | 404) {
            return Err(
                "Telegram rejected the bot token. Copy it again from BotFather (send /mybots, \
                 pick the bot, then API Token)."
                    .to_owned(),
            );
        }
        return Err(format!(
            "Telegram answered HTTP {status}: {}",
            detail(&body, &["description"])
        ));
    }
    let bot = &body["result"];
    let username = bot["username"].as_str().unwrap_or_default().to_owned();
    let mut verified = Verified {
        identity: if username.is_empty() {
            bot["first_name"]
                .as_str()
                .unwrap_or("Telegram bot")
                .to_owned()
        } else {
            format!("@{username}")
        },
        telegram_username: (!username.is_empty()).then_some(username),
        ..Verified::default()
    };
    if bot["can_read_all_group_messages"] == Value::Bool(false) {
        verified.notes.push(
            "Privacy mode is on: in groups the bot sees only commands, mentions, and replies \
             to it. Direct messages are not affected."
                .to_owned(),
        );
    }
    // Long polling, which the adapter uses, fails while a webhook is set.
    if let Ok((_, webhook)) = send(
        client.get(format!("{base}/bot{token}/getWebhookInfo")),
        "Telegram",
    )
    .await
        && let Some(url) = webhook["result"]["url"]
            .as_str()
            .filter(|url| !url.is_empty())
    {
        return Err(format!(
            "This bot already delivers its messages to a webhook ({}), which blocks the long \
             polling Vanora uses. Remove the webhook (the Bot API method deleteWebhook) or use \
             another bot, then check again.",
            clip(url)
        ));
    }
    Ok(verified)
}

async fn verify_discord(
    client: &reqwest::Client,
    values: &BTreeMap<String, String>,
) -> Result<Verified, String> {
    let base = api_base(values, "DISCORD_API_BASE", "https://discord.com/api/v10")?;
    let token = value(values, "DISCORD_BOT_TOKEN");
    let authorized = |request: reqwest::RequestBuilder| {
        request
            .header(reqwest::header::AUTHORIZATION, format!("Bot {token}"))
            .header(reqwest::header::USER_AGENT, DISCORD_USER_AGENT)
    };
    let (status, user) = send(
        authorized(client.get(format!("{base}/users/@me"))),
        "Discord",
    )
    .await?;
    if status == 401 {
        return Err(
            "Discord rejected the token. On the Bot page, click Reset Token and paste the new one."
                .to_owned(),
        );
    }
    if !(200..300).contains(&status) {
        return Err(format!(
            "Discord answered HTTP {status}: {}",
            detail(&user, &["message"])
        ));
    }
    let username = user["username"].as_str().unwrap_or("bot").to_owned();
    let mut verified = Verified {
        identity: format!("{username} (Discord bot)"),
        ..Verified::default()
    };
    let mut application_id = user["id"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| discord_bot_id(token));
    match send(
        authorized(client.get(format!("{base}/applications/@me"))),
        "Discord",
    )
    .await
    {
        Ok((status, application)) if (200..300).contains(&status) => {
            if let Some(id) = application["id"].as_str() {
                application_id = Some(id.to_owned());
            }
            let flags = application["flags"].as_u64().unwrap_or_default();
            if flags & DISCORD_MESSAGE_CONTENT_FLAGS == 0 {
                return Err(
                    "Message Content Intent is off, so Discord would disconnect the bot. Turn it \
                     on under Bot › Privileged Gateway Intents, save, and check again."
                        .to_owned(),
                );
            }
        }
        _ => verified.notes.push(
            "Could not read the application's intents; make sure Message Content Intent is on \
             under Bot › Privileged Gateway Intents."
                .to_owned(),
        ),
    }
    verified.discord_invite = application_id.as_deref().map(discord_invite_url);
    Ok(verified)
}

async fn verify_feishu(
    client: &reqwest::Client,
    values: &BTreeMap<String, String>,
) -> Result<Verified, String> {
    let base = api_base(values, "FEISHU_API_BASE", "https://open.feishu.cn")?;
    let (_, body) = send(
        client
            .post(format!(
                "{base}/open-apis/auth/v3/tenant_access_token/internal"
            ))
            .json(&json!({
                "app_id": value(values, "FEISHU_APP_ID"),
                "app_secret": value(values, "FEISHU_APP_SECRET"),
            })),
        "Feishu",
    )
    .await?;
    let token = match (body["code"].as_i64(), body["tenant_access_token"].as_str()) {
        (Some(0), Some(token)) if !token.is_empty() => token.to_owned(),
        _ => {
            return Err(format!(
                "Feishu rejected the App ID or App Secret: {}. Copy both again from Credentials \
                 & Basic Info, and pick Lark instead of Feishu if the app is on larksuite.com.",
                code_detail(&body, "code", "msg")
            ));
        }
    };
    let (_, info) = send(
        client
            .get(format!("{base}/open-apis/bot/v3/info"))
            .bearer_auth(&token),
        "Feishu",
    )
    .await?;
    if info["code"].as_i64() != Some(0) {
        return Err(format!(
            "The app has no working bot yet: add the Bot capability and publish a new version. \
             Feishu said: {}.",
            code_detail(&info, "code", "msg")
        ));
    }
    let bot = &info["bot"];
    let mut verified = Verified {
        identity: bot["app_name"].as_str().unwrap_or("Feishu app").to_owned(),
        ..Verified::default()
    };
    if let Some(open_id) = bot["open_id"].as_str().filter(|id| !id.is_empty()) {
        verified
            .learned
            .insert("FEISHU_BOT_OPEN_ID".to_owned(), open_id.to_owned());
    }
    Ok(verified)
}

async fn verify_wecom(
    client: &reqwest::Client,
    values: &BTreeMap<String, String>,
) -> Result<Verified, String> {
    let base = api_base(values, "WECOM_API_BASE", "https://qyapi.weixin.qq.com")?;
    let (_, body) = send(
        client.get(format!("{base}/cgi-bin/gettoken")).query(&[
            ("corpid", value(values, "WECOM_CORP_ID")),
            ("corpsecret", value(values, "WECOM_CORP_SECRET")),
        ]),
        "WeCom",
    )
    .await?;
    let token = match (body["errcode"].as_i64(), body["access_token"].as_str()) {
        (Some(0), Some(token)) if !token.is_empty() => token.to_owned(),
        (Some(40013), _) => {
            return Err(format!(
                "WeCom does not know this Corp ID ({}). Copy it from My Company › Company \
                 Information.",
                code_detail(&body, "errcode", "errmsg")
            ));
        }
        _ => {
            return Err(format!(
                "WeCom rejected the Corp ID or Secret: {}. Copy the Secret from the app's page \
                 in App Management.",
                code_detail(&body, "errcode", "errmsg")
            ));
        }
    };
    let agent_id = value(values, "WECOM_AGENT_ID");
    let (_, agent) = send(
        client
            .get(format!("{base}/cgi-bin/agent/get"))
            .query(&[("access_token", token.as_str()), ("agentid", agent_id)]),
        "WeCom",
    )
    .await?;
    match agent["errcode"].as_i64() {
        Some(0) => Ok(Verified {
            identity: agent["name"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("WeCom app {agent_id}")),
            ..Verified::default()
        }),
        Some(60020) => Ok(Verified {
            identity: format!("WeCom app {agent_id}"),
            notes: vec![
                "WeCom refused this computer's IP address. Add it to the app's Trusted IPs, or \
                 the bot will not be able to reply."
                    .to_owned(),
            ],
            ..Verified::default()
        }),
        _ => Err(format!(
            "The Secret works, but not for AgentId {agent_id}: {}. Check that both come from the \
             same app.",
            code_detail(&agent, "errcode", "errmsg")
        )),
    }
}

/// Send a request and decode its JSON body; a body that is not JSON reads as
/// `null`.
async fn send(request: reqwest::RequestBuilder, platform: &str) -> Result<(u16, Value), String> {
    let response = request.send().await.map_err(|error| {
        let error = error.without_url();
        if error.is_timeout() {
            format!(
                "{platform} did not answer within {}s. Check the network or proxy, then check \
                 again.",
                REQUEST_TIMEOUT.as_secs()
            )
        } else {
            format!(
                "Could not reach {platform}: {}. Check the network or proxy, then check again.",
                describe(&error)
            )
        }
    })?;
    let status = response.status().as_u16();
    let body = response.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, body))
}

/// An error with its sources, which name the actual network failure.
fn describe(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    clip(&text)
}

fn detail(body: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|key| body[*key].as_str())
        .map(clip)
        .unwrap_or_else(|| "no details".to_owned())
}

fn code_detail(body: &Value, code: &str, message: &str) -> String {
    let message = body[message].as_str().map(clip);
    match (body[code].as_i64(), message) {
        (Some(code), Some(message)) => format!("{message} (code {code})"),
        (Some(code), None) => format!("code {code}"),
        (None, Some(message)) => message,
        (None, None) => "no details".to_owned(),
    }
}

fn clip(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= MAX_DETAIL {
        return single_line;
    }
    let mut clipped = single_line.chars().take(MAX_DETAIL).collect::<String>();
    clipped.push('…');
    clipped
}

/// Replace every credential in `text`; short values are left alone because
/// they would match ordinary words.
fn redact(text: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .filter(|secret| secret.len() >= 6)
        .fold(text.to_owned(), |text, secret| {
            text.replace(secret.as_str(), "[redacted]")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_never_reach_an_error() {
        let message = redact(
            "Could not reach https://api.telegram.org/bot123:SECRETVALUE/getMe",
            &["123:SECRETVALUE".to_owned(), "abc".to_owned()],
        );
        assert!(!message.contains("SECRETVALUE"), "{message}");
        assert!(message.contains("[redacted]"), "{message}");
    }

    #[test]
    fn platform_messages_are_one_short_line() {
        let long = format!("first\nsecond {}", "x".repeat(400));
        let clipped = clip(&long);
        assert!(!clipped.contains('\n'));
        assert!(clipped.chars().count() <= MAX_DETAIL + 1);
        assert_eq!(
            code_detail(
                &json!({"errcode": 40013, "errmsg": "invalid corpid"}),
                "errcode",
                "errmsg"
            ),
            "invalid corpid (code 40013)"
        );
    }

    #[test]
    fn an_insecure_api_base_is_refused_before_any_request() {
        let values = BTreeMap::from([(
            "TELEGRAM_API_BASE".to_owned(),
            "http://example.com".to_owned(),
        )]);
        let error = api_base(&values, "TELEGRAM_API_BASE", "https://api.telegram.org")
            .expect_err("plain http to a remote host");
        assert!(error.contains("https"), "{error}");
    }
}
