#!/bin/sh
# Run from cron every 30 minutes:
#   */30 * * * * /path/to/scripts/vanora-watchdog.sh
# Prints and forwards the status report only when the agent is not healthy.
# VANORA_WATCHDOG_NOTIFY is an optional command that receives the report on stdin.
set -u
report=$(vanora status --json 2>&1)
code=$?
[ "$code" -eq 0 ] && exit 0
agent_dir=${VANORA_AGENT_DIR:-$HOME/.pi/agent}
[ -f "$agent_dir/stopped" ] && exit 0
printf '%s\n' "$report"
if [ -n "${VANORA_WATCHDOG_NOTIFY:-}" ]; then
	printf '%s\n' "$report" | sh -c "$VANORA_WATCHDOG_NOTIFY"
fi
exit "$code"
