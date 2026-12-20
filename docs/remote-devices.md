# Remote devices v1

The computer runs Core. A controller selects the computer and workspace.
`/remote` manages devices and `/host` selects a target. Keep the selected
host ID, workspace, session ID and last received event cursor across route
changes. Never choose another computer on connection failure.

## Identity and LAN discovery

Remote and Relay both start off. The Core always runs and listens on
loopback; enabling Remote makes the running Core also listen on the
computer's LAN addresses and starts LAN discovery, and disabling Remote
closes those listeners. Neither restarts the Core. `GET /v2/lan/listeners`
with the local owner token returns `{"addresses":["<ip>:<port>",...]}`, the
LAN addresses the Core is listening on, empty while Remote is off.
The optional Relay setting belongs to this computer and survives account
changes. With Relay off, skip cloud discovery, code lookups and Relay
connections. Local network pairing and cached account keys work offline.

Browse `_vanora._tcp.local.` for TXT `v=1` and `id=<hostId>`. Use its port
and a private IPv4, IPv4 link-local, shared VPN (100.64/10) or unique-local
IPv6 address. Treat all mDNS fields as hints. No account IDs, credentials
or invitation codes are advertised here.

`GET /v2/remote/device` on Core HTTPS returns the following JSON.

```json
{
  "hostId": "<64 lowercase hex characters>",
  "hostPublicKey": "<base64 raw Ed25519 public key>",
  "name": "office",
  "certificate": "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n",
  "relayUrl": "wss://relay.vanora.dev/",
  "signature": "<base64 Ed25519 signature>"
}
```

`relayUrl` is null without Relay. A Relay URL only identifies a route.
Never use credentials for a different service root or adopt a node from an
untrusted announcement. Here and below `base64` is standard, padded base64.
`hex` means lowercase hexadecimal. Hashes are SHA-256. Text is UTF-8.
`lines(...)` joins strings with one LF, including a final LF if the last
field is empty. There is no additional terminator.

1. Compute `hostId = hex(hash(raw 32-byte hostPublicKey))` and
   `certHash = hex(hash(leaf DER))`. Require one PEM certificate.
2. Verify `signature` with `hostPublicKey` over
   `lines("vanora-device-v1", hostId, name, certHash, relayUrl ?? "")`.
   Require the selected ID and any invitation pin to match.
3. Anonymous bounded device discovery and encrypted invitation retrieval
   may bootstrap against self-signed TLS. Disable redirects, cookies,
   proxies and credentials. Use a new TLS connection pinned to the exact
   certificate for the exchange below and all subsequent HTTP and WS traffic.
   The signed identity alone does not establish trust. Only save devices
   authenticated through a manual invitation or the user's account.
4. Index devices by `hostId`. Keep direct and Relay routes, the independent
   manual grant and account-scoped trust on one row. Preserve offline rows.

## Same-account authentication

During OAuth login fetch `GET {trustedIssuer}/vanora-identity/v1/account/device-key`
with the user's access token. The issuer includes `/realms/vanora`. Decode
`{"key":"<base64>"}` to exactly 32 bytes. Store it privately, bound to the
logged-in account. Clear it on logout. Never forward this key or user login
credentials to another device. A static Relay token supplies no account trust.

Use the same persistent local Ed25519 key for direct and Relay paths.
`clientId` is derived from the raw client public key like `hostId`. Through a
Relay, connect with the normal signed client WS and pin the inner Core TLS
certificate from the authenticated peer record. Use the same exchange on
both paths.

1. Send `POST /v2/remote/challenge` with JSON
   `{"clientPublicKey":"<base64>","clientNonce":"<hex of 32 fresh random bytes>"}`.
   The reply is `{"challenge":"<hex of 32 fresh random bytes>","proof":"<base64>"}`.
2. Construct `T = lines("vanora-account-v1", hostId, clientId, certHash, clientNonce, challenge)`.
   Verify `proof = base64(HMAC-SHA256(key, lines("host", T)))` in constant time.
   Stop on mismatch. Challenges expire after 60 seconds and are single-use.
3. Send `POST /v2/remote/authenticate` with JSON
   `{"challenge":"<same challenge>","proof":"<base64>","signature":"<base64>"}`.
   For `M = lines("client", T)`, compute `proof = base64(HMAC-SHA256(key, M))`
   and `signature = base64(Ed25519.sign(clientPrivateKey, M))`.
4. The reply is `{"bearerToken":"<opaque ephemeral Core credential>"}`.
   Hold it only in memory. Use `Authorization: Bearer ...` on ordinary Core
   requests and `vanora.v4` WS upgrades. Same-account access has owner
   permissions. On a 401, discard the credential and authenticate again.
   Do not retry a write whose outcome is unknown.

## One manual invitation

The host shows one 96-bit base32 code (20 characters without padding, often
grouped 4-4-4-4-4) and a QR encoding `VANORA-LAN:<IP>:<port>:<code>` or
the code itself. Split IP and port from the right for IPv6. The code lasts
five minutes. Issuing a replacement, revoking the code or accepting a
pairing request invalidates it on both routes, including while a Relay
request awaits approval. The owner can revoke the advertised code with
`DELETE /v2/lan/advertised-invitations/{locator}`. A stale locator leaves
any newer invitation intact.

- For a typed code, find `<locator>._vanora-pair._tcp.local.`. `locator` is
  lowercase unpadded base32 of the first ten bytes of
  `hash("vanora LAN pairing discovery v1" || rawCode)`. A QR can supply the
  address directly.
- Fetch `GET /v2/lan/advertised-invitations/{locator}` without credentials.
  Decode the unpadded base64url body as a 12-byte nonce, ciphertext and
  16-byte AES-GCM tag. Use `context = "vanora encrypted LAN invitation v1"`
  as AAD and the first 16 bytes of `hash(context || rawCode)` as AES key.
  Verify the returned `{name,url,certificate,code}` matches the endpoint,
  pin the certificate and verify the device identity. A Core listening on
  multiple interfaces serves a separately encrypted invitation at each
  address. All use the same single-use credential and certificate.
- Send `POST /v2/lan/pair` with the decrypted 64-hex `code` as bearer and
  `{"deviceName":"phone","publicKey":[...],"signature":[...]}`. The last
  two fields are byte arrays of length 32 and 64, as in Relay pairing.
  Sign `lines("vanora Core Relay device pairing v1", code, deviceName)`.
  Legacy devices may omit both fields for direct-only access.
  Store the returned `{device:{id,name},bearerToken}` privately on this
  controller. Keep the signed device key to open Relay tunnels.
- If no LAN invitation can be reached and Relay is enabled, use the same
  code with the existing Relay `/pairing/lookup`, signed pairing tunnel
  and Core `/v2/relay/pairing` exchange. A host may require approval.
  Reuse the returned device bearer over pinned LAN when available.
  Never redeem again automatically after a redemption request was sent.

## Discovery, reconnect and disable

OAuth Relay hosts send `X-Vanora-Device` containing unpadded base64url of
UTF-8 JSON `{name,certificate}` on the control WS. The signed connection ID
is `device-v1-` followed by `hex(hash(ASCII header value))`. The query omits
the connection ID. Static-token hosts keep the original handshake.

OAuth `GET /peers` returns `{peers:[{hostId,hostPublicKey,connectedAt,name,certificate}],disabledHostIds:[...]}`.
Missing peers go offline. Explicitly disabled IDs lose account discovery
records while independent manual grants remain. Prefer a verified direct
path. Fall back to an enabled matching Relay route. Reopen the original
session with its cursor. Retry only safe reads and connection establishment.

`POST /v2/remote/disable` with an owner, account or paired Core bearer
returns 204. This closes the LAN listeners and stops remote access and
discovery, preserving tasks and manual grants. For offline OAuth hosts, `POST /peers/{hostId}/disable`
returns 204. An offline LAN-only host can only be forgotten locally.

Relay close 1008 `Remote disabled` or a handshake 403 with
`X-Vanora-Remote-Disabled: 1` requests a persistent local shutdown.
After disabling, the host acknowledges `POST /peers/{hostId}/disabled`
using Host Proof with signed connection ID `remote-disabled-v1`. A connected
OAuth host also sends this best-effort notification when leaving discovery.

On a later explicit reactivation, an OAuth control handshake can receive
HTTP 409 with `X-Vanora-Device-Resume` containing exactly 32 lowercase hex
characters. Retry once with that response value in the same request header.
Sign `device-v1-{metadataHash}-{resume}` with a fresh timestamp and nonce.
Keep the original metadata and omit the connection ID from the query.
Never retry a pending 403 as a resume. Static-token clients ignore this flow.

The local launcher uses `PUT /v2/remote/settings` with its local owner token.
The body contains `switches` (`enabled` and `relay`), `name`, and `settings`
(`null` when Relay is off, otherwise `{url,token?}`). Only this computer
can enable access. Do not persist a static Relay token in the switch file.

## Conversation list

While connected, keep
[`GET /v2/sessions/events`](server.md#session-list-changes) open on the
selected route, and open it again after a route change or a reconnect. List
again when a frame's revision differs from the `listRevision` of your last
listing, and once after every reconnect. The socket travels like every other
Core request, over LAN, a direct path or the Relay tunnel, so Relay forwards
it unread. Unlike task notifications it reaches only connected devices; a
device lists again when it reconnects.

## Task notifications

An OAuth Relay host reports two events on its Control WS: a run that
settled in Core, and a request that waits for the user. Relay passes each
report to the account's other devices, either inside a foreground app or as
a push. See the
[Relay notification protocol](https://github.com/VANORA-Team/vanora-relay/blob/main/docs/protocol.md#6-task-notifications).
The phone decides whether to show a report. Static-token Relays and
LAN-only setups send no reports. Sessions that run inside a local TUI tab,
rather than in Core, keep their desktop notifications only.

- **Settled runs** (`task_completed`) follow `notifications.taskCompletion`.
  `off` sends no reports, while `background` and `always` report every run
  that a prompt or a goal started. Silent runs and runs that only handle
  background input, such as a finished job, send no report.
- **Input requests** (`input_required`) follow `notifications.inputRequest`
  with the same values and default. Core reports an `ask` question as
  `question`, a tool call waiting for permission as `approval`, a request
  that only the owner may grant, such as extra sandbox access, as
  `authorization`, and a plan waiting for approval as `plan`. Questions
  addressed to another participant of a shared session and Host task
  coordination send no report.

Core reports every event these settings allow. Each phone tells Relay
which conversations it has opened, and Relay notifies a phone only about
those. Desktop notifications on the computer keep their own rules.

The report `id` is the first 32 characters of
`hex(hash(lines(context, hostId, sessionId, eventId)))`. A settled run uses
`vanora-task-completion-v1` and the run ID from `session_settled`. An input
request uses `vanora-input-request-v1` and the decimal interaction ID from
`interaction_request`. A phone that saw the same event on a session it
watches derives the same ID for its own alert. It drops whichever copy
arrives second, and Android replaces a notification that has the same tag.

`outcome` is `completed`, `aborted`, `failed` or `incomplete`. `incomplete`
means the reply stopped at the output limit, and an interrupted run counts
as `failed`. The summaries are encrypted for the account's devices. Relay
and FCM never see them.

1. Derive `K = HKDF-SHA256(ikm = account device key, salt = empty, info = "vanora task notification v1", length = 32)`.
2. Encrypt UTF-8 JSON with AES-256-GCM under `K`, a fresh 12-byte nonce and
   `AAD = lines("vanora-task-notification-v1", hostId, id)`. A settled run
   seals `{"task"?: string, "result"?: string, "session"?: string}`. An
   input request seals `{"request"?: string, "session"?: string}`, where
   `request` is the first question, the tool and its command (or, without
   one, the reason Core gives for the request), or the start of the plan.
   Each text is at most 180 bytes, like desktop notifications. `session`
   is the session name.
3. Send `sealed = base64url(nonce || ciphertext || tag)` without padding.

Core keeps up to 32 unacknowledged reports for up to 10 minutes. It sends
them again after a reconnect until Relay accepts them.
