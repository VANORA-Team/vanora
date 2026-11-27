# Share the current conversation

Enter `/share` in the current Vanora session and confirm. Vanora displays the
link and copies it to the clipboard when available. Anyone with the link can
read the active conversation's messages and text tool output.

The terminal client uploads a snapshot to `https://vanora.dev` using the local
Vanora sign-in or `VANORA_API_KEY`. The snapshot leaves out other branches,
internal instructions, tool arguments, and images. Recognizable credentials
are redacted. The command works in local sessions and remote sessions opened
with Core owner access. The upload limit is 4 MiB.

## Report a bug

Enter `/bug [description]` in the TUI. Choose whether to include the current
conversation, then send the private report to Vanora support. Diagnostics
include the version, platform, and available model errors. Including the
conversation adds its redacted messages and text tool output.

Vanora attributes the report to your local Vanora sign-in or personal API key
when available. Signed-out reports are anonymous. A successful submission
returns a report ID.
