import {
	type Component,
	Container,
	dispatchMouseEvent,
	type SelectionLine,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	type VirtualDocument,
} from "../tui.ts";

interface Entry {
	readonly component: Component;
	revision: number;
	lines: string[];
	version: number;
}

/**
 * Vertical stack that reports its height and renders a line range on demand.
 *
 * A scroll view inside the layout engine asks for the height and then only the rows it paints, so a
 * long transcript costs the same per frame as a short one. Children are re-rendered only when their
 * `revision` changes; components without one are re-rendered every measure but keep their own caches.
 */
export class VirtualStack extends Container implements VirtualDocument {
	private readonly entries: Entry[] = [];
	private measuredWidth = -1;
	private totalLines = 0;
	private concatenated?: { signature: number; lines: string[] };

	override insertChild(index: number, component: Component): void {
		super.insertChild(index, component);
		this.entries.splice(index, 0, { component, revision: Number.NaN, lines: [], version: 0 });
		this.concatenated = undefined;
	}

	override removeChild(component: Component): void {
		const index = this.children.indexOf(component);
		if (index === -1) return;
		super.removeChild(component);
		this.entries.splice(index, 1);
		this.concatenated = undefined;
	}

	override clear(): void {
		super.clear();
		this.entries.length = 0;
		this.concatenated = undefined;
	}

	override invalidate(): void {
		super.invalidate();
		for (const entry of this.entries) entry.revision = Number.NaN;
		this.concatenated = undefined;
	}

	measureLines(width: number): number {
		this.measure(width);
		return this.totalLines;
	}

	renderLines(width: number, start: number, end: number): string[] {
		this.measure(width);
		const from = Math.max(0, start);
		const to = Math.min(this.totalLines, end);
		if (to <= from) return [];
		const result: string[] = [];
		let offset = 0;
		for (const entry of this.entries) {
			const height = entry.lines.length;
			if (offset + height > from && offset < to) {
				const localStart = Math.max(0, from - offset);
				const localEnd = Math.min(height, to - offset);
				for (let index = localStart; index < localEnd; index++) result.push(entry.lines[index]!);
			}
			offset += height;
			if (offset >= to) break;
		}
		return result;
	}

	renderSelectionLines(width: number, start: number, end: number): SelectionLine[] {
		this.measure(width);
		const from = Math.max(0, start);
		const to = Math.min(this.totalLines, end);
		if (to <= from) return [];
		const result: SelectionLine[] = [];
		let offset = 0;
		for (const entry of this.entries) {
			const lines =
				entry.component.getSelectionLines?.(width) ??
				entry.lines.map((text) => ({ text, breakAfter: "hard" as const }));
			const height = entry.lines.length;
			if (offset + height > from && offset < to) {
				const localStart = Math.max(0, from - offset);
				const localEnd = Math.min(height, to - offset);
				result.push(...lines.slice(localStart, localEnd));
			}
			offset += height;
			if (offset >= to) break;
		}
		return result;
	}

	override render(width: number): string[] {
		this.measure(width);
		const signature = this.signature();
		if (this.concatenated?.signature === signature) return this.concatenated.lines;
		const lines: string[] = [];
		for (const entry of this.entries) {
			for (const line of entry.lines) lines.push(line);
		}
		this.concatenated = { signature, lines };
		return lines;
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (event.y < 0 || event.y >= event.height) return undefined;
		let childY = 0;
		for (const entry of this.entries) {
			const height = entry.lines.length;
			if (event.y >= childY && event.y < childY + height) {
				return dispatchMouseEvent(entry.component, {
					...event,
					y: event.y - childY,
					height,
				});
			}
			childY += height;
		}
		return undefined;
	}

	private signature(): number {
		let signature = this.entries.length;
		for (const entry of this.entries) signature = (signature * 33 + entry.version) | 0;
		return signature;
	}

	private measure(width: number): void {
		const safeWidth = Math.max(1, Math.floor(width));
		if (this.measuredWidth !== safeWidth) {
			this.measuredWidth = safeWidth;
			for (const entry of this.entries) entry.revision = Number.NaN;
		}
		let total = 0;
		for (const entry of this.entries) {
			const revision = entry.component.revision;
			if (revision === undefined || entry.revision !== revision) {
				const lines = entry.component.render(safeWidth);
				if (lines !== entry.lines) {
					entry.lines = lines;
					entry.version++;
				}
				entry.revision = revision ?? Number.NaN;
			}
			total += entry.lines.length;
		}
		this.totalLines = total;
	}
}
