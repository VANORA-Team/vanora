import type { Component } from "../tui.ts";
import { truncateToWidth } from "../utils.ts";

const DEFAULT_DURATION_MS = 1000;

interface FlashEntry {
	id: number;
	message: string;
	timer: NodeJS.Timeout;
}

/** Transient messages composited by the alternate-screen renderer. */
export class AltScreenFlashContainer implements Component {
	private readonly entries: FlashEntry[] = [];
	private nextId = 0;
	private readonly requestRender: () => void;

	constructor(requestRender: () => void) {
		this.requestRender = requestRender;
	}

	flash(message: string, durationMs = DEFAULT_DURATION_MS): void {
		// The same message can be reported twice for one event, e.g. a copy reported by the clipboard
		// service and again by the caller that asked for it. Refresh it instead of stacking it.
		const existing = this.entries.find((entry) => entry.message === message);
		if (existing) {
			clearTimeout(existing.timer);
			existing.timer = this.scheduleExpiry(existing.id, durationMs);
			this.requestRender();
			return;
		}
		const id = this.nextId++;
		this.entries.push({ id, message, timer: this.scheduleExpiry(id, durationMs) });
		this.requestRender();
	}

	private scheduleExpiry(id: number, durationMs: number): NodeJS.Timeout {
		const timer = setTimeout(
			() => {
				const index = this.entries.findIndex((entry) => entry.id === id);
				if (index === -1) return;
				this.entries.splice(index, 1);
				this.requestRender();
			},
			Math.max(0, durationMs),
		);
		timer.unref();
		return timer;
	}

	dispose(): void {
		for (const entry of this.entries) clearTimeout(entry.timer);
		this.entries.length = 0;
	}

	invalidate(): void {}

	render(width: number): string[] {
		return this.entries.map((entry) => {
			const message = truncateToWidth(` ${entry.message} `, width, "");
			return `\x1b[7m${message}\x1b[27m`;
		});
	}
}
