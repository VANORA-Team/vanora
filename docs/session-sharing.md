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
conversation, then send the private report to Vanora support. The report
includes your description, the Vanora version, platform and architecture,
and available session and model metadata such as message counts, stop reasons,
and HTTP status codes. Vanora omits environment variable names and values and
raw provider error text. Including the conversation adds its messages and text
tool output with recognizable credentials redacted.

Vanora attributes the report to your local Vanora sign-in or personal API key
when available. Signed-out reports are anonymous. After a successful submission,
Vanora displays the report ID in the transcript and copies it to the clipboard
when available.
