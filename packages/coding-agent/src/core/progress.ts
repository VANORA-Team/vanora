/** Facts about whether a subtask is still making observable progress. */
export interface ProgressFacts {
	subtaskId: string;
	/** Milliseconds since the last observable event; undefined when none was recorded. */
	silentMs: number;
	/** Whether its agent session still exists and is not closed. */
	alive: boolean;
	/** Attempts reported for this subtask so far. */
	attempt: number;
}

interface Entry {
	lastAt?: number;
	alive: boolean;
	attempt: number;
}

/** Records observable progress per subtask; the orchestrator decides what a long silence means. */
export class ProgressTracker {
	private readonly entries = new Map<string, Entry>();

	private entry(subtaskId: string): Entry {
		let current = this.entries.get(subtaskId);
		if (!current) {
			current = { alive: true, attempt: 1 };
			this.entries.set(subtaskId, current);
		}
		return current;
	}

	/** An observable event: a new session entry, a finished tool call, a report, or a finished validation. */
	record(subtaskId: string, at = Date.now()): void {
		this.entry(subtaskId).lastAt = at;
	}

	setAlive(subtaskId: string, alive: boolean): void {
		this.entry(subtaskId).alive = alive;
	}

	setAttempt(subtaskId: string, attempt: number): void {
		this.entry(subtaskId).attempt = attempt;
	}

	facts(subtaskId: string, now = Date.now()): ProgressFacts | undefined {
		const current = this.entries.get(subtaskId);
		if (!current) return undefined;
		return {
			subtaskId,
			silentMs: current.lastAt === undefined ? 0 : Math.max(0, now - current.lastAt),
			alive: current.alive,
			attempt: current.attempt,
		};
	}

	all(now = Date.now()): ProgressFacts[] {
		return [...this.entries.keys()].flatMap((subtaskId) => {
			const facts = this.facts(subtaskId, now);
			return facts ? [facts] : [];
		});
	}

	drop(subtaskId: string): void {
		this.entries.delete(subtaskId);
	}
}
