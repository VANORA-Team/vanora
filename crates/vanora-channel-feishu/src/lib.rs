//! Feishu/Lark channel adapter.
//!
//! [`FeishuConfig`] comes from the environment. [`FeishuApi`] wraps the Feishu
//! REST API, [`Webhook`] receives event callbacks, and [`FeishuAdapter`] maps
//! between both and the platform-neutral channel protocol. [`hello`] declares
//! what this adapter can do.
//!
//! Every bridge document is sent as an interactive card: Feishu's
//! `PATCH /open-apis/im/v1/messages/{message_id}` replaces only card content,
//! and the bridge streams answers by editing the message it posted.
//!
//! The adapter only receives events over the HTTP callback transport. The
//! long-connection (WebSocket) transport Feishu also offers is not implemented.
//!
//! # Environment
//!
//! | Variable | Meaning |
//! | --- | --- |
//! | `FEISHU_APP_ID` | App id, required |
//! | `FEISHU_APP_SECRET` | App secret, required |
//! | `FEISHU_VERIFICATION_TOKEN` | Callback token, checked when set |
//! | `FEISHU_ENCRYPT_KEY` | Signing secret and AES key of encrypted callbacks |
//! | `FEISHU_LISTEN` | Webhook address, default `127.0.0.1:8090` |
//! | `FEISHU_API_BASE` | API origin, default `https://open.feishu.cn` |
//! | `FEISHU_INSTANCE` | Instance name reported to the bridge, default `feishu` |
//! | `FEISHU_BOT_OPEN_ID` | The bot's open_id; looked up through the bot info API when unset |

pub mod adapter;
pub mod api;
pub mod card;
pub mod config;
pub mod crypto;
pub mod event;
pub mod hello;
pub mod process;
pub mod server;

pub use adapter::FeishuAdapter;
pub use api::FeishuApi;
pub use config::FeishuConfig;
pub use event::{Callback, ImageDownload, NormalizedMessage};
pub use hello::{capabilities, channel_hello};
pub use process::run;
pub use server::Webhook;
