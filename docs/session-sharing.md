# Share the current conversation

Run `/share` in a session and confirm to publish a read-only snapshot. Vanora
prints the link (clickable in the transcript) and copies it to the clipboard.
Anyone with the link can view the active branch's messages and text tool
output.

Run `/export [path]` to save a standalone HTML copy locally. Click the printed
path to open it. The export includes the full session tree. Its header uses
the same token and cost totals as `/session`, including reported usage for
tools, compactions, branch summaries and other model calls.

`/share` uploads up to 4 MiB to `https://vanora.dev` using your Vanora sign-in
or `VANORA_API_KEY`. It works in local sessions and remote sessions with Core
owner access. Snapshots exclude other branches, internal instructions, tool
arguments, and images, and redact recognizable credentials.

## Report a bug

Run `/bug [description]` in the TUI, choose whether to attach the active
conversation, and submit a private report to Vanora support. Reports include
your description, Vanora version, OS/architecture, and basic session/model
metadata (message counts, stop reasons, HTTP status codes), omitting
environment variables and raw provider error text. Attached conversations
include messages and text tool output with recognizable credentials redacted.

Reports are attributed to your local Vanora sign-in or personal API key when
present, or submitted anonymously otherwise. On success, Vanora prints and
copies the report ID.
