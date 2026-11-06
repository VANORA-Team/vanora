import {
	type Component,
	Container,
	dispatchMouseEvent,
	type SelectionLine,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	type VirtualDocument,
	type VirtualMeasureProgress,
} from "../tui.ts";

interface Entry {
	readonly component: Component;
	revision: number;
	lines: string[];
	version: number;
	/** Whether the entry was ever rendered. Only a leading run of entries that were not can be deferred. */
	rendered: boolean;
}

export interface VirtualStackOptions {
	/** Rows `measureLines` measures before it may leave a never-rendered leading part for later calls. */
	minMeasuredLines?: number;
	/** Time one `measureLines` call may spend before it leaves a never-rendered leading part for later calls. */
	measureBudgetMs?: number;
	/** Clock for `measureBudgetMs`. */
	now?: () => number;
}

/**
 * How a measure treats the leading entries that were never rendered:
 * - `progressive` renders them from the bottom up and leaves the rest once the budget is spent;
 * - `settled` keeps the entries the last progressive measure left, so one frame paints consistent rows;
 * - `complete` renders everything.
 */
type MeasureMode = "progressive" | "settled" | "complete";

const DEFAULT_MIN_MEASURED_LINES = 256;
const DEFAULT_MEASURE_BUDGET_MS = 8;

/**
 * Vertical stack that reports its height and renders a line range on demand.
 *
 * A scroll view inside the layout engine asks for the height and then only the rows it paints, so a
 * long transcript costs the same per frame as a short one. Children are re-rendered only when their
 * `revision` changes; components without one are re-rendered every measure but keep their own caches.
 *
 * A freshly filled stack, e.g. a transcript rebuilt for another session, renders its children from
 * the bottom up: `measureLines` renders the last rows first and leaves the leading children for later
 * calls once it has enough rows and its time budget is spent. Those children count as empty until
 * rendered; `takeMeasureProgress()` reports the rows they add above the rows reported before, so a
 * scroll view keeps its position.
 */
export class VirtualStack extends Container implements VirtualDocument {
	private readonly entries: Entry[] = [];
	private readonly minMeasuredLines: number;
	private readonly measureBudgetMs: number;
	private readonly now: () => number;
	private measuredWidth = -1;
	private totalLines = 0;
	/** Leading entries the last progressive measure left unrendered. */
	private deferredCount = 0;
	/** Rows added above previously reported rows since the last `takeMeasureProgress()`. */
	private insertedAbove = 0;
	private concatenated?: { signature: number; lines: string[] };

	constructor(options: VirtualStackOptions = {}) {
		super();
		this.minMeasuredLines = Math.max(0, options.minMeasuredLines ?? DEFAULT_MIN_MEASURED_LINES);
		this.measureBudgetMs = Math.max(0, options.measureBudgetMs ?? DEFAULT_MEASURE_BUDGET_MS);
		this.now = options.now ?? (() => performance.now());
	}

	override insertChild(index: number, component: Component): void {
		super.insertChild(index, component);
		this.entries.splice(index, 0, { component, revision: Number.NaN, lines: [], version: 0, rendered: false });
		if (index < this.deferredCount) this.deferredCount++;
		this.concatenated = undefined;
	}

	override removeChild(component: Component): void {
		const index = this.children.indexOf(component);
		if (index === -1) return;
		super.removeChild(component);
		this.entries.splice(index, 1);
		if (index < this.deferredCount) this.deferredCount--;
		this.concatenated = undefined;
	}

	override clear(): void {
		super.clear();
		this.entries.length = 0;
		this.totalLines = 0;
		this.deferredCount = 0;
		this.insertedAbove = 0;
		this.concatenated = undefined;
	}

	override invalidate(): void {
		super.invalidate();
		for (const entry of this.entries) entry.revision = Number.NaN;
		this.concatenated = undefined;
	}

	measureLines(width: number): number {
		this.measure(width, "progressive");
		return this.totalLines;
	}

	takeMeasureProgress(): VirtualMeasureProgress {
		const progress = { insertedAbove: this.insertedAbove, pending: this.deferredCount > 0 };
		this.insertedAbove = 0;
		return progress;
	}

	renderLines(width: number, start: number, end: number): string[] {
		this.measure(width, "settled");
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
		this.measure(width, "settled");
		const from = Math.max(0, start);
		const to = Math.min(this.totalLines, end);
		if (to <= from) return [];
		const result: SelectionLine[] = [];
		let offset = 0;
		for (const entry of this.entries) {
			const height = entry.lines.length;
			if (offset + height > from && offset < to) {
				// Only the entries in the range build selection metadata; entries above it, including ones not
				// measured yet, are skipped.
				const lines =
					entry.component.getSelectionLines?.(width) ??
					entry.lines.map((text) => ({ text, breakAfter: "hard" as const }));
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
		this.measure(width, "complete");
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

	private measure(width: number, mode: MeasureMode): void {
		const safeWidth = Math.max(1, Math.floor(width));
		if (this.measuredWidth !== safeWidth) {
			this.measuredWidth = safeWidth;
			for (const entry of this.entries) entry.revision = Number.NaN;
		}
		// Only the leading entries that were never rendered may wait. Everything below them was
		// reported before, so rows they add sit above all reported rows.
		let unrendered = 0;
		while (unrendered < this.entries.length && !this.entries[unrendered]!.rendered) unrendered++;
		const reportedRows = this.totalLines > 0;
		const started = mode === "progressive" ? this.now() : 0;
		let deferred = 0;
		let total = 0;
		let renderedLeading = 0;
		for (let index = this.entries.length - 1; index >= 0; index--) {
			const entry = this.entries[index]!;
			const leading = index < unrendered;
			if (leading && this.shouldDefer(mode, index, total, renderedLeading, started)) {
				deferred = index + 1;
				break;
			}
			const revision = entry.component.revision;
			if (revision === undefined || entry.revision !== revision) {
				const lines = entry.component.render(safeWidth);
				if (lines !== entry.lines) {
					entry.lines = lines;
					entry.version++;
				}
				entry.revision = revision ?? Number.NaN;
				entry.rendered = true;
			}
			if (leading) {
				renderedLeading++;
				if (reportedRows) this.insertedAbove += entry.lines.length;
			}
			total += entry.lines.length;
		}
		this.deferredCount = deferred;
		this.totalLines = total;
	}

	private shouldDefer(
		mode: MeasureMode,
		index: number,
		measuredLines: number,
		renderedLeading: number,
		started: number,
	): boolean {
		if (mode === "complete") return false;
		if (mode === "settled") return index < this.deferredCount;
		// Each progressive measure renders at least one leading entry, so the document always finishes.
		return (
			renderedLeading > 0 && measuredLines >= this.minMeasuredLines && this.now() - started >= this.measureBudgetMs
		);
	}
}
