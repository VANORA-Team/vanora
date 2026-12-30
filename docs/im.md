# Chat IM bridge

Vanora includes private text chat for Telegram, Discord, Feishu (Lark), and
WeCom. Run `/im` to pair your account. No separate installation is required.
Each chat binds to a Vanora session. Send a message to run the agent, receive
the finished reply as text, and use numbered commands to answer questions
or approve requests. Long replies are split to fit the platform.

The local daemon runs these connections in the background. To customize reply
presentation, install a Wasm plugin and select its service on one channel
(see [Customizing replies on one instance](#customizing-replies-on-one-instance)).
The built-in Telegram adapter also supports plain text in configured groups
and topics. For group chats on other platforms, streaming edits, buttons, or
attachments, run a [standalone channel adapter](#standalone-channel-adapters)
as an explicit `command`.

## Guided setup

Open `/im` to see connection status. Select a platform with the arrow keys
and press `Enter`, or go directly to `/im telegram`, `/im discord`,
`/im feishu`, `/im lark`, or `/im wecom`.

1. Paste your bot credentials and press `Enter`. `F1` shows how to create a
   bot. `F2` switches between saving secrets in `im.json` and reading them
   from the daemon's environment. Vanora checks the credentials with the platform.
2. Send the one-time code to the bot in a private message. On Telegram, press
   `c` to copy a link, open it and tap **Start**. Press `m` to enter your sender
   ID manually. For Feishu, Lark and WeCom, the callback listener is available
   while you pair so you can verify your HTTPS forwarding URL.

Vanora saves a new account and starts or reuses the local daemon automatically.
Updates to existing accounts and new owners on those accounts require confirmation.
`im.json.bak` keeps the previous configuration. You can close the terminal once
connected.

In `/im`, select a managed account and press `d` to disconnect, `r` to reconnect,
or `p` to disconnect and pair again. Re-pairing keeps the existing owners.
If you cancel, press `r` to resume the previous connection. Use `Enter` to
update credentials. Stop any standalone receiver for the same bot before
switching it to daemon management.

Click an error or press `Alt+C` to select it, then `Ctrl+X` to copy the full
message, including any text that does not fit on screen. `Esc` clears the selection.

### Package setup guides

An installed plugin package can contribute one short note to the **Create bot**
step. Run `/im <platform> --guide <plugin-id>` to opt in for that platform only:

```sh
/im telegram --guide im-telegram-setup-guide
```

The panel reads `resources.imSetupGuides[<platform>]` from that package's
manifest and shows it as a note, labeled with the package ID, below the built-in
steps. The entry is read when the panel opens and again if you go back and pick
another platform, so only the platform on screen is ever displayed. Plain `/im`
and `/im <platform>` show only the built-in steps. The guide path starts no
adapter and no plugin runtime, marks no file executable, and receives
no credentials, settings, or actions; it only reads the manifest.

| Manifest field | Meaning |
| --- | --- |
| `resources.imSetupGuides` | Optional object mapping a built-in platform key (`telegram`, `discord`, `feishu`, `lark`, `wecom`) to one plain-text line. Keys for other platforms are ignored. |

The text must be a single line of printable text of at most 512 UTF-8 bytes. A
newline, tab, control character, line or paragraph separator, zero-width or
bidirectional character, or an empty entry fails that platform's guide, so
unsafe text is never partially drawn. The panel does not parse links or
commands from it. Only the requested platform's entry is decoded: an entry that
is `null`, a non-string, or otherwise unusable for a platform you did not ask
for is ignored. See
[the Telegram setup-guide manifest](../examples/channel-adapters/telegram/setup-guide/plugin.json)
for an example, and install it the usual way after copying its manifest into a
package directory:

```sh
package=$(mktemp -d)/im-telegram-setup-guide
mkdir -p "$package"
cp examples/channel-adapters/telegram/setup-guide/plugin.json "$package/"
vanora plugin add "$package"
```

Only an enabled package in the user agent directory (`--agent-dir`) whose bytes
still match `plugins.lock` is read, with the same digest and optional signature
checks used before loading any plugin. A package that is missing,
disabled, modified, or malformed, or a profile started with `--no-plugins`,
keeps the built-in steps and, where there is room, explains why the note is
unavailable. The guide adds no discovery of
its own: it reuses the directory that the TUI plugin catalog already bound, so
`--no-plugins` never reads a package and the `--agent-dir` filter still
applies.

On a short terminal the package note is shortened or hidden rather than
pushing the native steps or controls out of the panel.

## Managed accounts

The local Core keeps managed accounts running after you close the terminal.
Remote and IM share that Core. Turning off Remote leaves chat connections
running. Stopping the daemon shuts down both, and starting it again restores
only enabled managed accounts. A failed connection leaves the other accounts
running.

For a manually configured account, add `"managed": true` to the built-in
channel entry in `~/.vanora/im.json` before starting `vanora daemon start`.
The daemon uses its own sessions and workspace. Environment credentials must
be available to that process. Standalone channel adapters selected with
`command` keep their launch method: the bridge that owns them starts them, so
leave such an account unmanaged. Run only one receiver per bot.

## Manual startup

To run a foreground bridge with [Vanora server mode](server.md):

1. Create a bot and collect its credentials (see [Adapters](#adapters)).
2. Write `~/.vanora/im.json`:

   ```json
   {
     "owners": ["telegram:123456789"],
     "channels": [{ "name": "telegram", "adapter": "telegram" }]
   }
   ```

3. Start the server with the embedded bridge:

   ```sh
   TELEGRAM_BOT_TOKEN='123456:ABC…' vanora serve --im --model <model-id> --tool-dir .
   ```

4. Message the bot as a listed owner (see
   [Finding your sender ID](#finding-your-sender-id)).

`vanora serve --im [FILE]` reads `~/.vanora/im.json` by default and passes the
owner token in memory. The server's permission mode applies to chat sessions.

### Standalone bridge process

`vanora im [--config FILE]` connects to an already-running server via `server`:

```json
{
  "server": { "url": "https://vanora.example:7717", "tokenEnv": "VANORA_SERVER_TOKEN" },
  "owners": ["telegram:123456789"],
  "channels": [{ "name": "telegram", "adapter": "telegram" }]
}
```

Plain `http` is allowed only on loopback. Prefer `tokenEnv` over inline tokens.
When `vanora serve --im` uses TLS, set `server.url` to an `https` URL matching
the certificate. Stop the bridge with `Ctrl+C`.

## Configuration

Full example: [`examples/im.json`](../examples/im.json).

| Field | Meaning |
| --- | --- |
| `owners` | Required. Exact `instance:sender_id` entries allowed to administer and drive the bot. |
| `channels` | Required. Chat accounts (at least one enabled). |
| `server` | `url` plus `token` or `tokenEnv`. Required for `vanora im`; `vanora serve --im` reads only `url`. |
| `state` | SQLite state path (default `~/.vanora/im/state.sqlite`); attachments download to `spool/` alongside it. |
| `locale` | Locale tag forwarded in `hello_ok` (default `en`) for custom adapters; bridge prompts are in English. |
| `spoolRetentionDays` | Days to retain downloaded attachments (default `7`; `0` keeps forever). |
| `groups` | Optional multi-user group policies (see [Multi-user group chats](#multi-user-group-chats)). |

Channel entry fields:

| Field | Meaning |
| --- | --- |
| `name` | Unique name for logs and the spool directory. |
| `adapter` | Use `telegram`, `discord`, `feishu` (also for Lark), or `wecom` for built-in chat. Any other ID runs an external `vanora-channel-<id>` program. |
| `command` | Alternative to `adapter`: explicit executable and arguments, used for [standalone channel adapters](#standalone-channel-adapters). |
| `presentationService` | Optional service from an enabled Vanora plugin to replace this instance's final reply markdown. Omit it for native rendering. |
| `agentService` | Optional Wasm service for incoming messages and scheduled events. See [Routing messages to a plugin](#routing-messages-to-a-plugin). |
| `behaviorService` | Optional service from an enabled Vanora plugin to customize live replies, prefer numbered interactions, add command aliases, or narrow group input to side chat. |
| `eventPlugins` | Optional installed plugin IDs that may observe this instance's authenticated messages through `permissions.events`. |
| `env` | Platform credentials and settings for this account. |
| `enabled` | Default `true`. Set to `false` to disconnect while keeping the account. |
| `managed` | Default `false`. The local daemon restores enabled built-in accounts with `managed: true` from its agent directory’s `im.json`. |
| `inheritEnv` | Default `true`. `false` limits the adapter to `env` plus a minimal base environment. |

`VANORA_*` variables and the variable named by `server.tokenEnv` are stripped
from adapter environments. Secret `env` entries and `server.token` saved in
`im.json` are automatically encrypted at rest when an unlocked OS credential
store, `VANORA_CREDENTIALS_KEY`, or systemd
`$CREDENTIALS_DIRECTORY/vanora-credentials-key` is available (falling back to
`0600` files otherwise; set `VANORA_CREDENTIAL_STORE=file` to disable).

### Standalone channel adapters

Built-in chat covers private text messages, attachments, images, and buttons.
For group chats, streaming edits, or richer attachments on a platform, run a
standalone channel adapter and select it with `command`:

```json
{
  "name": "telegram",
  "enabled": true,
  "command": ["/absolute/path/to/vanora-channel-telegram"],
  "env": { "TELEGRAM_BOT_TOKEN": "123456:ABC…" }
}
```

These adapters are ordinary programs that speak the adapter protocol on
standard input and output. They are not plugin packages: there is no
`plugin.json`, nothing is installed with `vanora plugin add`, and
`"adapter": "plugin:<id>"` is rejected. Build, install, and select one yourself
as described in the [channel adapter examples](../examples/channel-adapters/README.md).
Copying an existing built-in account to an adapter is a manual edit of
`im.json`; Vanora does not rewrite or migrate an account for you.

- Keep the channel `name` and the instance ID the account already reported
  (`telegram`, `discord`, or `feishu`, or the value of `*_INSTANCE`), so owner
  entries such as `telegram:123456789` and group policies that name the channel
  keep working.
- Disconnect the built-in account for that bot first (`d` in `/im`) and run only
  one receiver per bot.
- The four built-in names stay reserved for built-in chat: `"adapter": "telegram"`
  always uses the built-in receiver, even when a program of the same name is
  installed. Use `command` to select the program.
- `"managed": true` only restores built-in accounts. An adapter selected by
  `command` starts with the bridge process that owns it, so start that process
  yourself and leave the account unmanaged.

An adapter runs native code with the bridge user's permissions. Only run
programs you trust. Set `inheritEnv` to `false` to limit the program to the
channel’s `env` and the minimal base environment. The bridge removes its own
secrets in either mode.

### Finding your sender ID

Owner entries use `<instance>:<sender_id>` (numeric user ID on Telegram/Discord,
`open_id` `ou_…` on Feishu, user ID on WeCom). DM the bot while unlisted to log
your ID:

```text
vanora im: ignoring message from 123456789 on telegram: not an owner or group member
```

The Telegram, Discord, and Feishu standalone adapters may filter non-owners
before downloading attachments and log with `vanora channel:`. Override the
instance name with `*_INSTANCE` to run multiple bots
of the same platform in one bridge. Each connected adapter must report a unique
instance ID, even when its configured `name` already differs.

### Routing messages to a plugin

Set `agentService` on the channel to a service name from an enabled plugin's
`provides` list. The bridge checks the service at startup. A missing provider
prevents startup, and a failed service call does not forward the message to the
model. Leave the field unset for the normal channel behavior.

The bridge handles authentication, mentions, native commands, approvals and
side chat first. It calls `handle_service` with `message` for remaining messages
and unrecognized slash commands. The SDK's `im::AgentEvent` carries the text,
opaque binding and event IDs, session ID, submission reference, timestamp and
sender flags. The service can use declared storage and HTTP access. It cannot
choose another destination or change the sender's authority.

Return an `im::AgentDecision` with `action` set to `pass` (original prompt),
`prompt` (replace text), `reply` (direct answer) or `ignore`. Supply `text` for
`prompt` and `reply` only, up to 64 KiB. Attachments stay with forwarded prompts.
For example, `{"action":"reply","text":"Scheduled","wakeAfterMs":60000}`
sends a reply and requests a `wake` call in one minute.

Only owner messages can set a timer. Each binding and service has one timer.
A new delay replaces it, with a range of one second to 30 days. Zero cancels
it. The timer survives a bridge restart. Changing the bound session discards
it. A `wake` call accepts `reply`, `ignore` or `prompt` and consumes the timer
unless the response sets another delay.

For plugins combining service calls with agent hooks, use `vanora serve --im`
with a trusted workspace. Restricted workspaces do not load agent hooks. A
separate bridge and server must share plugin installation and storage if the
plugin uses global KV to correlate calls. Match `submissionRef` in
`before_agent_start` to the original event. An isolated worker completion
keeps the reference and gets a fresh prompt ID. The hook's `notification`
flag distinguishes runtime notices from user text.

### Observing messages from a plugin

A channel can offer its authenticated messages to plugins without letting them
drive the conversation. List the installed package IDs in `eventPlugins` and have
each package declare `im.message.received` in `permissions.events`:

```json
{
  "name": "telegram",
  "adapter": "telegram",
  "eventPlugins": ["super-agent"]
}
```

The bridge publishes one notification per ordinary message after the sender,
mention and side-chat rules have accepted it. Native slash commands and their
arguments are not published. The payload carries the opaque binding and event
IDs, the session ID, sender flags, the text and a timestamp; it never carries
approval tokens, chat addresses, or credentials. Delivery is asynchronous with a
bounded per-plugin queue, so a slow observer cannot delay the message itself, and
an observer runs with only its own declared storage.

An observer can answer through `host::messaging::send(binding, text)`. The
binding is valid only while that chat still drives the session that produced the
event, so a stale or forged handle cannot post into another conversation.
`eventPlugins` is independent of `agentService`: a plugin may observe without
routing, route without observing, or do both.

### Customizing replies on one instance

Install and enable an [ordinary Wasm plugin](tui-plugins.md), then set
`presentationService` to one of the service names in its `provides` list.
For example, [the chat behavior example](../examples/plugins/im-chat-behavior/)
uses `im.example.reply-heading`. It is a demonstration, not a packaged feature.
Other channel entries still render natively.
The embedded bridge uses the server's plugin catalog. A standalone `vanora im`
loads only the requested user Wasm services and their Wasm dependencies,
without an active workspace. Use `--agent-dir` to select the user configuration
directory and `--config` to select the bridge file. Restart the bridge after
editing `im.json`. After changing the enabled state on disk, restart a
standalone bridge or reload the embedded server's plugin catalog.

The service receives `render` requests with the configured `instance` name,
`defaultMarkdown`, and `settled: true`. It may return new markdown or `null` to
keep the native reply. Missing, disabled, failed, or slow services leave the
reply unchanged. A trapped guest is skipped until it recovers on an ordinary
plugin call or is reloaded. This setting does not alter streaming updates, destinations,
delivery, commands, or approvals. Only opt in with a plugin you trust to see
that instance's final replies.

### Customizing live chat on one instance

The [same example plugin](../examples/plugins/im-chat-behavior/) also provides
`im.example.chat-surface`. Set `"behaviorService": "im.example.chat-surface"`
on a channel independently of `presentationService`. The host passes the
configured `instance` name and calls these optional methods:

| Method | Additional input | Optional response |
| --- | --- | --- |
| `render_live` | `defaultMarkdown` (already routed text and tool status) | `{"markdown":"…"}` to replace live text. |
| `numbered_interactions` | None | `{"numbered":true}` to use native numbered reply commands instead of buttons when the request stays in this chat. Private owner-DM approvals keep native routing and buttons. |
| `resolve_alias` | `name` (the unrecognized slash command, without arguments) | `{"command":"status"}` with a native command name: `help`, `new`, `use`, `sessions`, `status`, `abort`, or `model`. Native argument parsing and owner checks still apply. |
| `group_input` | `mentioned` (boolean) | `{"chatOnly":true}` to record ordinary input from an authorized sender in a configured group without running the model. Explicit `/chat` and `/advise` still work natively. |

Return `null` to keep the default. A missing, busy, or invalid service is
skipped. The guest does not receive chat addresses, approval tokens, or
command arguments; it cannot redirect, authorize, or answer a request.

## Using the bot

The first message in a chat (or forum topic/thread) creates and binds a
session. If that session no longer exists later, because it was deleted or never
got a message, the next message starts and binds a new one and the bot says so.
In unconfigured group chats, the bot responds only when mentioned, replied to,
or sent a command (`/command@BotName` is supported). In Telegram groups it
ignores commands that name another bot.

| Command | Action |
| --- | --- |
| `/help` | List commands. |
| `/new` | Create and bind a new session. |
| `/use <id\|prefix>` | Bind to an existing session. |
| `/sessions` | List server sessions. |
| `/status` | Show bound session state. |
| `/abort` | Cancel the active run. |
| `/model` | List models; `/model <provider>/<model>` switches. |
| `/allow <n> [once\|session]` | Approve a permission request or plan (owner-only in multi-user groups). Only the Host Owner can approve [additional sandbox permissions](sandbox.md#additional-sandbox-permissions). For a single command use `once`. For a separate resource request use `/allow <n>` for this turn or `/allow <n> session` for this session. |
| `/deny <n>` | Deny a permission request or keep planning (owner-only in multi-user groups). |
| `/answer <n> <text>` | Answer an `ask` question (number, comma-separated numbers, label, or free text; one line per question for multi-question forms). |
| `/chat <message>` | Record side chat in a multi-user group without triggering a reply. |
| `/advise <message>` | Request brief read-only advice in a multi-user group. |

Multiple chats or adapter instances can use `/use` to continue the same
conversation. New IM prompts wait for their own run instead of steering or
joining another peer's active run. Their streaming and final replies go only
to the originating chat. The session still has one shared history: subsequent
turns can use its earlier messages as context. Run separation requires the
current server; an older server rejects new IM prompts instead of silently
mixing them. Interaction cards go only to the binding that submitted the prompt,
or to that group's explicitly configured owner DM. Vanora stores the prompt
origin so reconnecting doesn't move an approval to another chat. Interactions
without an attributable IM prompt (including from an older server that does
not report the origin) can be answered in the Vanora session where the prompt originated.

Permission prompts and single-choice single-question forms render as buttons
where supported (`/answer` also works for free text); multi-select and
multi-question forms use `/answer`. Images are forwarded to the model; other
files are saved in `spool/` and passed by path.

When both bridge and adapter support durable inbound delivery, the Telegram and
Feishu adapters persist accepted events in the channel spool journal (separate from
attachment retention) before acknowledging them, download attachments in the
background while preserving per-chat ordering, and replay unsettled events on
restart within the server's idempotency window.

## Multi-user group chats

Configure `groups` in `~/.vanora/im.json` for shared sessions with server-enforced
member roles and owner control. For built-in Telegram, set
`"TELEGRAM_GROUPS": "true"` in the channel's `env` to enable group text on that
account. Group text is off by default, including on accounts with existing
`groups` entries. Configure a matching group or topic even for owner messages.

```json
{
  "owners": ["telegram:123456789"],
  "channels": [{
    "name": "telegram",
    "adapter": "telegram",
    "env": { "TELEGRAM_GROUPS": "true" }
  }],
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
| `channel` | Required. Adapter instance ID, such as `telegram` or the value of `TELEGRAM_INSTANCE`. |
| `chatId` | Required. Platform group chat ID. |
| `threadId` | Optional. Limit the policy to one topic/thread. A policy without a `threadId` applies to the whole group. |
| `members` | Allowlisted members (`senderId`, validated `name`, optional `role`: `"message"` or `"view"`). |
| `allowAnyMember` | Default `false`. Allows any non-bot group member using `defaultMemberRole`. |
| `defaultMemberRole` | `"message"` (default) or `"view"`. `"full"` and `"owner"` are rejected. |
| `ownerDmChatId` | Optional owner DM chat ID on the same channel for `Permission` and `PlanApproval` cards. The group receives only a waiting notice. If buttons are unavailable, respond in Vanora rather than using a reply number from another chat. |

- **Per-member grants:** each non-owner member gets a lazily minted per-session
  `message` grant bound to `name` over their own WebSocket.
- **Room routing:** `@mention` is not required in configured groups; messages
  pass through the server's 3-way router (`chitchat`, `advise`, `command`).
  `chitchat` turns (and `/chat …`) produce no reply or typing indicator.
- **Access limits:** non-owners cannot run `/new`, `/use`, `/sessions`,
  `/abort`, or `/model`; `view` members cannot prompt or reply. Targeted `ask`
  prompts show `**Question (for <Name>)**` and accept replies only from the
  addressed member or an owner. Tool and plan approvals require an owner.

## Adapters

### Telegram

Create a bot via BotFather. Disable the bot's privacy mode to receive ordinary
group messages. The built-in adapter sends replies back to the originating topic.

| Variable | Meaning |
| --- | --- |
| `TELEGRAM_BOT_TOKEN` | Required. |
| `TELEGRAM_INSTANCE` | Instance name, default `telegram`. |
| `TELEGRAM_API_BASE` | Bot API origin, default `https://api.telegram.org`. |

### Discord

Create a bot user and invite it to a shared server. Direct messages work
without the **Message Content** privileged intent. Enable that intent for
the Discord adapter if you want to use server channels.

Discord REST requests and secure gateway connections use the operating system's
trusted CAs and the bundled WebPKI roots.

| Variable | Meaning |
| --- | --- |
| `DISCORD_BOT_TOKEN` | Required. |
| `DISCORD_INSTANCE` | Instance name, default `discord`. |
| `DISCORD_API_BASE` | REST origin, default `https://discord.com/api/v10`. |
| `DISCORD_GATEWAY_URL` | Gateway URL (resolved from the API when unset). |

### Feishu / Lark

Create a custom app with bot capability and HTTP event callbacks pointing to
`https://<public-host>/feishu/event` (forwarded to `FEISHU_LISTEN`). Set the
verification token or encrypt key to authenticate callbacks. The Feishu adapter
supports streaming by editing interactive cards.

| Variable | Meaning |
| --- | --- |
| `FEISHU_APP_ID` | Required. |
| `FEISHU_APP_SECRET` | Required. |
| `FEISHU_VERIFICATION_TOKEN` | Callback verification token, checked when set. |
| `FEISHU_ENCRYPT_KEY` | Encryption key for encrypted callbacks (also verifies signatures). |
| `FEISHU_LISTEN` | Callback listener, default `127.0.0.1:8090`. |
| `FEISHU_API_BASE` | Default `https://open.feishu.cn`; set `https://open.larksuite.com` for Lark. |
| `FEISHU_INSTANCE` | Instance name, default `feishu`. |
| `FEISHU_BOT_OPEN_ID` | Bot `open_id` (looked up via API when unset; needed for group mentions). |

### WeCom

Create a self-built app with API message callbacks pointing to
`https://<public-host>/wecom/callback` (forwarded to `WECOM_LISTEN`). Supports
text DMs only.

| Variable | Meaning |
| --- | --- |
| `WECOM_CORP_ID` | Required (callbacks for other corps are rejected). |
| `WECOM_CORP_SECRET` | Required. |
| `WECOM_AGENT_ID` | Required. |
| `WECOM_TOKEN` | Required. Callback token. |
| `WECOM_ENCODING_AES_KEY` | Required. 43-character key. |
| `WECOM_LISTEN` | Callback listener, default `127.0.0.1:8091`. |
| `WECOM_API_BASE` | Default `https://qyapi.weixin.qq.com`. |
| `WECOM_INSTANCE` | Instance name, default `wecom`. |

## Writing a channel adapter

Channel transports are standalone programs, not plugins. The stdio protocol
and Rust helpers live in `vanora_plugin_sdk::channel`, enabled with
`features = ["native-channel"]` on `vanora-plugin-sdk`. Wasm plugins do not need
that feature. When updating an adapter that used
`vanora_im::channel`, switch its import to `vanora_plugin_sdk::channel`.
The stdio protocol itself is unchanged. See the
[channel adapter examples](../examples/channel-adapters/README.md).

Install an adapter as `vanora-channel-<id>` (`.exe` on Windows) in
`~/.vanora/im/plugins/` (checked first) or beside the `vanora` executable and
select it with `adapter`, or point `command` at an explicit path and never
install it globally.

`sdk::serve` drives `Platform::perform` per action in its own task with a
deadline, returning `outcome_unknown` if a post result is lost and
`invalid_request` for malformed records. `hello_ok` includes optional
`allowed_senders` (omitted when the channel has `groups` entries) for
`sdk::InboundFilter` to drop unauthorized messages before downloading
attachments; `sdk::ChatLanes` orders per-chat events while downloading across
chats concurrently. The bridge re-checks authorization on every received
message.

When `run` fails, end the process with `sdk::exit` instead of returning from
`main`, which would wait for more input from the bridge. Exit code `78` says that
a restart cannot help, as after a refused token (`Inbound::Fatal`): the bridge
stops the channel. For a failure that may pass, use `Inbound::Failed`.

## Operation

- Exited adapters restart with backoff and must report the same instance name.
- Outbound posts and edits persist in SQLite until acknowledged and retry after
  a crash using adapter rate limits (coalescing to the latest edit per message).
  While the platform is out of reach they wait, and go out in order once it is
  back: at most the 50 latest posts of a chat, and none older than a day. A post
  that a standalone adapter keeps failing gives way to the next one after about
  15 minutes. A post that may already have been published is not sent again.
- Built-in chat sends the final text. A standalone adapter can stream by
  editing messages or post a placeholder followed by the final reply.
- Long messages split using the adapter's text unit, repeating code fences when
  space permits.
