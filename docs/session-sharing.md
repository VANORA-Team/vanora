# Share the current conversation

Enter `/share` in the current Vanora session and confirm. Click the link in
the transcript to open the shared conversation. Vanora also copies the link
to the clipboard when available. Anyone with the link can read the active
conversation's messages and text tool output.

Use `/export [path]` to save an HTML copy of the session. Click the exported
path in the transcript to open the file on the computer running the TUI.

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
when available. Signed-out reports are anonymous. After a successful submission,
Vanora displays the report ID in the transcript and copies it to the clipboard
when available.
