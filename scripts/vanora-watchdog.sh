#!/bin/sh
# External patrol for a long-running vanora. Run it from cron every 30 minutes:
#   */30 * * * * /path/to/scripts/vanora-watchdog.sh
# It only reports: it never restarts or stops anything. `vanora status` reads the per-session
# reports under $VANORA_AGENT_DIR/status (default ~/.vanora/agent/status) and exits
#   0 healthy, 1 no live process / stale heartbeat / runtime error, 2 a part failed, 3 waiting for setup.
# On any non-zero code the report is printed (cron mails stdout) and, when VANORA_WATCHDOG_NOTIFY
# is set, piped on stdin to that command.
set -u
report=$(vanora status 2>&1)
code=$?
[ "$code" -eq 0 ] && exit 0
printf '%s\n' "$report"
if [ -n "${VANORA_WATCHDOG_NOTIFY:-}" ]; then
	printf '%s\n' "$report" | sh -c "$VANORA_WATCHDOG_NOTIFY"
fi
exit "$code"
