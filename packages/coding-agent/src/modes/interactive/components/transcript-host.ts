import {
	type Component,
	Container,
	dispatchMouseEvent,
	isVirtualDocument,
	type SelectionLine,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	type VirtualDocument,
	type VirtualMeasureProgress,
} from "@vanora/tui";

/**
 * Stable scroll document that swaps between the live chat and a read-only transcript. The scroll
 * view owns its child for its whole lifetime, so callers switch the active child instead.
 */
export class TranscriptHost extends Container implements VirtualDocument {
	private active: Component;

	constructor(initial: Component) {
		super();
		this.active = initial;
		this.addChild(initial);
	}

	get activeComponent(): Component {
		return this.active;
	}

	show(component: Component): void {
		if (component === this.active) return;
		this.removeChild(this.active);
		this.addChild(component);
		this.active = component;
		this.invalidate();
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		return dispatchMouseEvent(this.active, event);
	}

	override render(width: number): string[] {
		return this.active.render(width);
	}

	measureLines(width: number): number {
		return isVirtualDocument(this.active) ? this.active.measureLines(width) : this.active.render(width).length;
	}

	renderLines(width: number, start: number, end: number): string[] {
		if (isVirtualDocument(this.active)) return this.active.renderLines(width, start, end);
		return this.active.render(width).slice(Math.max(0, start), Math.max(0, end));
	}

	renderSelectionLines(width: number, start: number, end: number): SelectionLine[] {
		if (isVirtualDocument(this.active) && this.active.renderSelectionLines) {
			return this.active.renderSelectionLines(width, start, end);
		}
		const lines = this.renderLines(width, start, end);
		return lines.map((text) => ({ text, breakAfter: "hard" as const }));
	}

	takeMeasureProgress(): VirtualMeasureProgress | undefined {
		return isVirtualDocument(this.active) ? this.active.takeMeasureProgress?.() : undefined;
	}
}
