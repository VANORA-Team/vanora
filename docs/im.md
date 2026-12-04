# Chat IM bridge

The IM bridge lets you drive Vanora sessions from Telegram, Discord, Feishu
(Lark), and WeCom. Each chat binds to one server session: messages become
prompts, answers stream back into the chat, and tool permission requests and
questions arrive as buttons or numbered prompts.

```text
chat platform ⇄ channel adapter ⇄ IM bridge ⇄ Vanora server ⇄ sessions
               (child process,     (vanora im or
                JSON lines)         vanora serve --im)
```

The bridge starts each installed channel plugin as a child process and speaks
a platform-neutral protocol over standard input and output. The bridge itself
is a client of the Vanora server and uses the same HTTP and WebSocket API as the
TUI. See [Vanora server mode](server.md).

## Install a channel plugin

Build and install the plugin for your platform before using the bridge. See
the [channel plugin examples](../examples/plugins/im/README.md) for commands.
If you already have a channel configured with `adapter`, keep its settings
and install the matching binary on the machine running the bridge.

## Guided setup

Type `/im` in the TUI (or `/im telegram`, `/im discord`, `/im feishu`,
`/im lark`, `/im wecom` to skip the first step). A panel walks through six
steps:

1. **Platform**: pick the chat app. Channels already in `~/.vanora/im.json`
   are marked.
2. **Create bot**: numbered instructions for creating the bot and finding
   its credentials on that platform.
3. **Credentials**: one field per value the adapter needs. Secrets are
   masked, values already in `im.json` or the environment are filled in,
   and mistakes such as a pasted `Bot ` prefix or a short EncodingAESKey are
   caught as you type.
4. **Check**: the panel calls the platform with the credentials (Telegram
   `getMe`, Discord `users/@me` and the Message Content intent, Feishu or
   Lark tenant token and bot info, WeCom `gettoken` and the app). A Discord
   check also produces the invite link, and a Feishu check learns
   `FEISHU_BOT_OPEN_ID`.
5. **Pair**: the panel starts the real adapter and shows an 8-character
   alphanumeric pairing code (`XXXX-XXXX`, using an unambiguous uppercase
   alphabet that omits `0`, `O`, `1`, and `I`). Send the exact code to the bot
   in a direct message from your own account — messages in groups, channels,
   or threads and messages with surrounding text are rejected (on Telegram, the
   panel's `t.me` link sends `/start <code>` in a DM with one tap). The code is
   single-use and enforces a 2-second cooldown between failed attempts, locking
   out after 5 failures until pairing is restarted with a new code. Once
   matched, your sender becomes an owner and the bot confirms in the chat. For
   Feishu, Lark, and WeCom the callback listener runs during this step, so you
   can save the callback URL in the developer console now. When a message
   cannot arrive, press `m` and type your sender ID instead.
6. **Save**: choose whether the credentials go into `im.json` or stay in
   environment variables, review the change, and save. The previous file is
   kept as `im.json.bak`. The last screen shows the command that starts the
   bridge; `c` copies it.

Saving merges into an existing configuration: other channels, `server`,
and settings such as `inheritEnv` stay as they are, and the channel named
after the adapter is replaced. Stop a running bridge for the same bot before
pairing; Telegram allows only one reader of a bot's updates, and Feishu and
WeCom listeners need their port.

## Quick start

To configure the bridge by hand instead:

1. Create a bot on the platform and note its credentials (see
   [Adapters](#adapters)).
2. Write `~/.vanora/im.json`:

   ```json
   {
     "owners": ["telegram:123456789"],
     "channels": [{ "name": "telegram", "adapter": "telegram" }]
   }
   ```

3. Start the server with the bridge inside it:

   ```sh
   TELEGRAM_BOT_TOKEN='123456:ABC…' vanora serve --im --model <model-id> --tool-dir .
   ```

4. Message the bot. Only senders listed in `owners` can drive a session; see
   [Finding your sender ID](#finding-your-sender-id).

`vanora serve --im` connects the bridge to its own server with the owner token
held in memory, so no token is written to the configuration. `--im` without a
value reads `~/.vanora/im.json`; `--im FILE` reads another file.

The server's permission mode applies to chat sessions too. With the default
`ask`, every tool call that needs approval is posted to the chat.

### Running the bridge as its own process

`vanora im [--config FILE]` runs the bridge against a server that is already
running, for example on another host. The configuration then needs `server`:

```json
{
  "server": { "url": "https://vanora.example:7717", "tokenEnv": "VANORA_SERVER_TOKEN" },
  "owners": ["telegram:123456789"],
  "channels": [{ "name": "telegram", "adapter": "telegram" }]
}
```

Plain `http` is accepted only for a loopback server. Prefer `tokenEnv` over
writing the token into the file. Stop the bridge with Ctrl+C.

When `vanora serve --im` listens with TLS, set `server.url` to an `https` URL
whose host matches the certificate; the bridge still uses the owner token.

## Configuration

A complete example lives in [`examples/im/im.json`](../examples/im/im.json).

| Field | Meaning |
| --- | --- |
| `owners` | Required. `instance:sender_id` entries allowed to use the bot. Matching is exact. |
| `channels` | Required. One entry per adapter process; at least one must be enabled. |
| `server` | `url` plus `token` or `tokenEnv`. Required for `vanora im`; with `vanora serve --im` only `url` is read. |
| `state` | Bridge database, default `~/.vanora/im/state.sqlite`. Downloaded attachments go to `spool/` next to it. |
| `locale` | Locale tag forwarded to adapters in the `hello_ok` handshake, default `en`. Bridge-generated commands and prompts remain in English and the bundled adapters currently ignore this field; custom adapters may use it for localization. |
| `spoolRetentionDays` | Days downloaded attachments are kept, default `7`; `0` keeps them forever. |
| `groups` | Optional list of multi-user group policies (see [Multi-user group chats](#multi-user-group-chats)). |

Each channel entry:

| Field | Meaning |
| --- | --- |
| `name` | Unique name used in logs and for the spool directory. |
| `adapter` | An installed plugin ID, such as `telegram`, `discord`, `feishu`, or `wecom`. IDs use lowercase ASCII letters, digits, and hyphens. |
| `command` | Instead of `adapter`: the executable and arguments of a channel plugin. |
| `env` | Extra environment variables for the adapter process. |
| `enabled` | Default `true`. |
| `inheritEnv` | Default `true`. Set `false` to give the adapter only `env` plus a minimal base environment. |

Adapters never receive `VANORA_*` variables or the variable named by
`server.tokenEnv`. Platform credentials can come from the bridge's environment
or from `env`; prefer the environment so secrets stay out of the file.

### Finding your sender ID

An owner entry is the adapter's instance name, a colon, and the sender ID the
platform reports: the numeric user ID on Telegram and Discord, the `open_id`
(`ou_…`) on Feishu, and the user ID on WeCom. The easiest way to find it is to
message the bot directly. The bridge tells each adapter its owners, so the
Telegram, Discord, and Feishu adapters drop a stranger's message before they
download its attachments, and log

```text
vanora channel: ignoring message from 123456789 on telegram: not an owner
```

The bridge logs the same with a `vanora im:` prefix for adapters that forward
every message, such as WeCom and older external adapters. Add
`telegram:123456789` to `owners` and restart. The instance name defaults to
the adapter name and can be changed with the adapter's `*_INSTANCE` variable,
which lets two bots of the same platform run in one bridge.

## Using the bot

Send any text to prompt the chat's session. The first message creates a
session for the chat; a forum topic or thread gets its own. In group chats the
bot reacts only when it is mentioned, replied to, or sent a command.

| Command | Action |
| --- | --- |
| `/help` | List the commands. |
| `/new` | Start a fresh session and bind the chat to it. |
| `/use <id\|prefix>` | Bind the chat to an existing session. |
| `/sessions` | List sessions on the server. |
| `/status` | Show the bound session's state. |
| `/abort` | Cancel the active run. |
| `/model` | List models; `/model <provider>/<model>` switches. |
| `/allow <n> [once\|session]` | Approve a permission request or run a plan (Host Owner only in multi-user groups). |
| `/deny <n>` | Refuse a permission request or keep planning (Host Owner only in multi-user groups). |
| `/answer <n> <text>` | Answer a question: an option number, several comma-separated numbers where any may be picked, an option's label, or your own words. For several questions, put one answer per line after `/answer <n>`. |
| `/chat <message>` | Record human-only side chat in a multi-user group without triggering a reply. |
| `/advise <message>` | Ask for brief read-only advice during a multi-user group discussion. |

Group chats can also address the bot as `/command@BotName`. Permission
requests and single-choice questions show buttons where the platform supports
them, and a numbered `/allow`, `/deny`, or `/answer` prompt otherwise. A
question with buttons still takes `/answer` for an answer in your own words.
A form of several questions, or one that allows several picks, is always
answered with `/answer`. Images sent to the
bot are passed to the model; other files are saved in the spool directory and
their paths are given to the agent.

When the bridge and adapter both support durable inbound delivery, Telegram
and Feishu save accepted events before acknowledging them to the platform.
Attachment downloads can then finish in the background. Each chat's admitted
events reach the bridge in order, even if downloads from other chats finish
first. The adapter replays unsettled events after a restart, subject to the
server's idempotency window for commands that were already attempted. Pending
events are kept in the channel spool's journal, outside attachment retention.

## Multi-user group chats

Add entries to `groups` in `~/.vanora/im.json` to let team members collaborate
in a shared group chat while keeping Host Owner control and multi-user privacy
enforced by the server:

```json
{
  "owners": ["telegram:123456789"],
  "channels": [{ "name": "telegram", "adapter": "telegram" }],
  "groups": [
    {
      "channel": "telegram",
      "chatId": "-1001234567890",
      "members": [
        { "senderId": "111", "name": "Alice" },
        { "senderId": "222", "name": "Bob" }
      ],
      "allowAnyMember": false,
      "defaultMemberRole": "message",
      "ownerDmChatId": "123456789"
    }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `channel` | Required. Channel instance name matching an entry in `channels`. |
| `chatId` | Required. Platform chat ID of the group. |
| `threadId` | Optional. Scope the policy to a single topic/thread inside `chatId`. |
| `members` | Allowlisted members (`senderId`, validated `name`, optional `role`: `"message"` or `"view"`). |
| `allowAnyMember` | Default `false`. When `true`, any non-bot sender in the group participates using `defaultMemberRole`. |
| `defaultMemberRole` | `"message"` (default) or `"view"`. `"full"` and `"owner"` are rejected. |
| `ownerDmChatId` | Optional Host Owner DM chat ID on the same channel; when set and the platform supports buttons, `Permission` and `PlanApproval` cards are sent privately to the Host Owner DM while the group sees a waiting notice. |

How multi-user group chats work:

- **Per-member `message` grants**: Non-owner members never share the Host
  Owner's WebSocket. When a member sends a message or answers an `ask`
  question, the bridge lazily mints a per-session `message` grant bound to that
  member's `name` via the server's standard HTTP grant API and sends the
  member's RPCs over their own scoped WebSocket.
- **Natural group conversation and silent chitchat**: Configured groups do not
  require an `@mention` on every message. Non-bot messages reach the server's
  3-way room router (`chitchat` / `advise` / `command`). Silent `chitchat`
  turns (including `/chat …`) produce zero typing indicators, placeholders, or
  replies in the group.
- **Strict boundaries**: Non-owners cannot run `/new`, `/use`, `/sessions`,
  `/abort`, or `/model`, and `view` members cannot prompt or answer requests.
  Targeted `ask` questions display `**Question (for <Name>)**` and reject
  replies from other non-owner members. Tool `Permission` and `PlanApproval`
  requests always require a configured owner to approve.

## Adapters

### Telegram

Create a bot with BotFather. In groups, either disable privacy mode or mention
the bot.

| Variable | Meaning |
| --- | --- |
| `TELEGRAM_BOT_TOKEN` | Required. |
| `TELEGRAM_INSTANCE` | Instance name, default `telegram`. |
| `TELEGRAM_API_BASE` | Bot API origin, default `https://api.telegram.org`. |

### Discord

Create an application with a bot user and enable the **Message Content**
privileged intent; without it Discord closes the gateway connection and the
adapter stops with an error.

| Variable | Meaning |
| --- | --- |
| `DISCORD_BOT_TOKEN` | Required. |
| `DISCORD_INSTANCE` | Instance name, default `discord`. |
| `DISCORD_API_BASE` | REST origin, default `https://discord.com/api/v10`. |
| `DISCORD_GATEWAY_URL` | Gateway URL; looked up from the API when unset. |

### Feishu / Lark

Create a custom app with the bot capability and subscribe to message events
over HTTP callbacks. Point the event request URL at
`https://<public-host>/feishu/event`, forwarded to `FEISHU_LISTEN`. Replies are
interactive cards, because Feishu lets the bot edit only cards and the bridge
streams answers by editing its message.

| Variable | Meaning |
| --- | --- |
| `FEISHU_APP_ID` | Required. |
| `FEISHU_APP_SECRET` | Required. |
| `FEISHU_VERIFICATION_TOKEN` | Callback verification token, checked when set. |
| `FEISHU_ENCRYPT_KEY` | Encrypt key of encrypted callbacks; also verifies their signatures. |
| `FEISHU_LISTEN` | Callback listener, default `127.0.0.1:8090`. |
| `FEISHU_API_BASE` | API origin, default `https://open.feishu.cn`; use `https://open.larksuite.com` for Lark. |
| `FEISHU_INSTANCE` | Instance name, default `feishu`. |
| `FEISHU_BOT_OPEN_ID` | The bot's `open_id`; looked up from the bot info API when unset. Group mentions count only once it is known. |

### WeCom

Create a self-built app and enable receiving messages through the API. Set the
callback URL to `https://<public-host>/wecom/callback`, forwarded to
`WECOM_LISTEN`, with the same token and EncodingAESKey. WeCom chats are direct
messages with text only.

| Variable | Meaning |
| --- | --- |
| `WECOM_CORP_ID` | Required. Callbacks addressed to another corp are rejected. |
| `WECOM_CORP_SECRET` | Required. The app secret. |
| `WECOM_AGENT_ID` | Required. The app's AgentId. |
| `WECOM_TOKEN` | Required. Callback token. |
| `WECOM_ENCODING_AES_KEY` | Required. The 43-character EncodingAESKey. |
| `WECOM_LISTEN` | Callback listener, default `127.0.0.1:8091`. |
| `WECOM_API_BASE` | API origin, default `https://qyapi.weixin.qq.com`. |
| `WECOM_INSTANCE` | Instance name, default `wecom`. |

## Writing a channel plugin

A channel plugin can be any program that speaks the channel protocol on
standard input and output. The protocol, capabilities, and Rust SDK are in
`vanora_im::channel`. Rust plugins can depend on `vanora-im` with
`default-features = false` to use the SDK by itself. The
`vanora-channel-echo` binary in `vanora-im` is a minimal example.

Install a binary named `vanora-channel-<id>` (`.exe` on Windows) in
`~/.vanora/im/plugins/` or alongside the Vanora executable. The bridge
looks in the user's plugin directory first. Set `adapter` to the ID, or use
`command` to specify a different path or pass arguments. Set `inheritEnv` to
`false` to give an adapter only its configured values and a minimal base
environment.

The SDK's `sdk::serve` runs the adapter loop once `AdapterSession` has done
the handshake: an adapter implements `Platform::perform` for one action, and
`serve` runs every action in its own task with a deadline, always replies
(with `outcome_unknown` for a post whose result was lost, so the bridge does
not publish it twice), answers records it cannot decode with
`invalid_request`, and writes the adapter's inbound records as they arrive.

The bridge's `hello_ok` lists `allowed_senders`, the sender IDs of the
instance's owners (omitted when that channel has any configured `groups` so
member and non-mentioned group messages reach the bridge's per-group router).
`sdk::InboundFilter` uses it to drop messages the bridge
would ignore (from other senders, and group messages that neither mention the
bot nor start with `/`) before anything is downloaded; `sdk::ChatLanes` keeps
each chat's records in order while downloads for different chats run side by
side. The field is optional both ways: an older bridge sends no list and the
filter then passes everything, an older adapter ignores it, and the bridge
checks every message it receives either way.

## Operation

- The bridge restarts an adapter that exits, with backoff. A restarted adapter
  must report the same instance name.
- Outbound posts and edits are kept in the state database until the adapter
  confirms them and are sent again after a crash, behind the same pacing as
  new messages; only the latest edit of each message is sent again.
- Answers stream by editing the posted message, paced by the limits the adapter
  declares. Platforms without editing get a placeholder and then the final
  answer.
- Long answers are split using the adapter's declared text unit. Code blocks
  repeat their fences on each message when space allows. If the fences leave
  too little room for the code, the bridge splits the literal Markdown. A
  character wider than an entire message is represented by `?`.
