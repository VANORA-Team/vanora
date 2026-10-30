import { type Component, markComponentChanged } from "../tui.ts";

/**
 * Spacer component that renders empty lines
 */
export class Spacer implements Component {
	private lines: number;
	private rendered: string[];

	constructor(lines: number = 1) {
		this.lines = lines;
		this.rendered = Array.from({ length: lines }, () => "");
	}

	setLines(lines: number): void {
		if (lines === this.lines) return;
		markComponentChanged(this);
		this.lines = lines;
		this.rendered = Array.from({ length: lines }, () => "");
	}

	invalidate(): void {
		markComponentChanged(this);
	}

	render(_width: number): string[] {
		return this.rendered;
	}
}
