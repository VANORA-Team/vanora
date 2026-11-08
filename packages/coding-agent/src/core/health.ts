/** In-process health entries: one writer per name, read by the status command and the panel. */
export type HealthState = "starting" | "ready" | "paused" | "error";

const STATES: ReadonlySet<string> = new Set<HealthState>(["starting", "ready", "paused", "error"]);

export interface HealthEntry {
	/** Record this entry's state; ignored once released. */
	set(state: HealthState): void;
	/** This entry's state, or undefined once released. */
	snapshot(): HealthState | undefined;
	/** Drop the entry so its name can be claimed again. */
	release(): void;
}

/** Holds one state per named part and refuses a second writer for the same name. */
export class HealthBoard {
	private readonly claimed = new Set<string>();
	private readonly entries = new Map<string, HealthState>();

	claim(name: string): HealthEntry {
		if (!name.trim()) throw new Error("A health entry needs a name");
		if (this.claimed.has(name)) throw new Error(`Health entry "${name}" is already claimed`);
		this.claimed.add(name);
		let held = true;
		return {
			set: (state) => {
				if (!held) return;
				if (!STATES.has(state)) throw new Error(`Unknown health state: ${String(state)}`);
				this.entries.set(name, state);
			},
			snapshot: () => (held ? this.entries.get(name) : undefined),
			release: () => {
				if (!held) return;
				held = false;
				this.claimed.delete(name);
				this.entries.delete(name);
			},
		};
	}

	snapshot(): Record<string, HealthState> {
		return Object.fromEntries(this.entries);
	}
}

/** The process-wide board: every part claims its own name here. */
export const processHealth = new HealthBoard();
