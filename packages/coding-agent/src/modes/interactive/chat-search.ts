import {
	type Component,
	type ComponentCell,
	type ComponentRect,
	extractAnsiCode,
	type Focusable,
	getKeybindings,
	Input,
	sliceByColumn,
	stripTerminalSequences,
	type TuiMouseEvent,
	type TuiMouseEventResult,
	truncateToWidth,
	visibleWidth,
} from "@vanora/tui";

const segmenter = new Intl.Segmenter(undefined, { granularity: "grapheme" });

const PRINTABLE_ASCII = /^[\x20-\x7e]*$/;

/** A rendered span of one match, in transcript content coordinates. */
export interface ChatSearchSegment {
	row: number;
	startCol: number;
	endCol: number;
}

/** One query match, split into the rendered spans it covers. */
export interface ChatSearchMatch {
	segments: ChatSearchSegment[];
}

/** Search box labels. */
export interface ChatSearchLabels {
	placeholder?: string;
	noMatches?: string;
	unboundKey?: string;
}

/** Styling hooks for matches and the navigation buttons. */
export interface ChatSearchStyles {
	/** Style a match that is not the selected one. */
	match: (text: string) => string;
	/** Style the selected match. */
	currentMatch: (text: string) => string;
	/** Style a navigation button, with whether the pointer hovers it. */
	navigationButton: (text: string, hovered: boolean) => string;
}

/** Default search styling: underlined matches, inverse-video current match, plain buttons. */
export const DEFAULT_CHAT_SEARCH_STYLES: ChatSearchStyles = {
	match: (text) => `\x1b[4m${text}\x1b[24m`,
	currentMatch: (text) => `\x1b[1;7m${text}\x1b[22;27m`,
	navigationButton: (text) => text,
};

/** What the last user action asked the selection to do. */
export type ChatSearchSelectionMode = "query" | "retain" | "next" | "previous";

/** Query, matches, and selection of an open search. */
export interface ChatSearchState {
	query: string;
	matches: ChatSearchMatch[];
	selectedIndex: number;
	selectedKey?: string;
	/** Content row the query is anchored at, so results start near the reader. */
	anchorRow: number;
	mode: ChatSearchSelectionMode;
}

/** Result of running the index over a new corpus or query. */
export interface ChatSearchResult {
	matches: ChatSearchMatch[];
	changed: boolean;
}

interface SearchSourceSpan {
	textStart: number;
	textEnd: number;
	row: number;
	startCol: number;
	endCol: number;
	linearColumns: boolean;
}

interface SearchCorpus {
	text: string;
	spans: SearchSourceSpan[];
}

function buildSearchCorpus(lines: readonly string[]): SearchCorpus {
	const chunks: string[] = [];
	const spans: SearchSourceSpan[] = [];
	let textLength = 0;
	let pendingSeparator = false;

	const appendSeparator = (): void => {
		if (!pendingSeparator) return;
		chunks.push(" ");
		textLength += 1;
		pendingSeparator = false;
	};

	for (let row = 0; row < lines.length; row++) {
		const line = stripTerminalSequences(lines[row] ?? "");
		let column = 0;

		// Rendered transcripts are overwhelmingly ASCII. Index complete non-space
		// runs at once instead of segmenting and allocating one mapping per cell.
		if (PRINTABLE_ASCII.test(line)) {
			let index = 0;
			while (index < line.length) {
				if (line.charCodeAt(index) === 0x20) {
					if (textLength > 0) pendingSeparator = true;
					column += 1;
					index += 1;
					continue;
				}
				let end = index + 1;
				while (end < line.length && line.charCodeAt(end) !== 0x20) end += 1;
				appendSeparator();
				const text = line.slice(index, end);
				chunks.push(text);
				spans.push({
					textStart: textLength,
					textEnd: textLength + text.length,
					row,
					startCol: column,
					endCol: column + text.length,
					linearColumns: true,
				});
				textLength += text.length;
				column += text.length;
				index = end;
			}
		} else {
			for (const grapheme of segmenter.segment(line)) {
				const text = grapheme.segment;
				const width = visibleWidth(text);
				if (/^\s+$/u.test(text)) {
					if (textLength > 0) pendingSeparator = true;
					column += width;
					continue;
				}
				appendSeparator();
				chunks.push(text);
				spans.push({
					textStart: textLength,
					textEnd: textLength + text.length,
					row,
					startCol: column,
					endCol: column + width,
					linearColumns: false,
				});
				textLength += text.length;
				column += width;
			}
		}
		if (textLength > 0) pendingSeparator = true;
	}

	return { text: chunks.join(""), spans };
}

/** Collapse whitespace runs so a query can span rendered line breaks. */
export function normalizeChatSearchQuery(query: string): string {
	return query.replace(/\s+/gu, " ").trim();
}

function escapeRegExp(text: string): string {
	return text.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function findSearchCorpusMatches(corpus: SearchCorpus, normalizedQuery: string): ChatSearchMatch[] {
	if (!normalizedQuery) return [];
	const expression = new RegExp(escapeRegExp(normalizedQuery), "giu");
	const matches: ChatSearchMatch[] = [];
	let spanIndex = 0;

	for (const match of corpus.text.matchAll(expression)) {
		const start = match.index;
		const end = start + match[0].length;
		while (spanIndex < corpus.spans.length && corpus.spans[spanIndex]!.textEnd <= start) spanIndex += 1;

		const segments: ChatSearchSegment[] = [];
		for (let index = spanIndex; index < corpus.spans.length; index++) {
			const span = corpus.spans[index]!;
			if (span.textStart >= end) break;
			if (span.textEnd <= start) continue;
			const startCol = span.linearColumns
				? span.startCol + Math.max(start, span.textStart) - span.textStart
				: span.startCol;
			const endCol = span.linearColumns ? span.startCol + Math.min(end, span.textEnd) - span.textStart : span.endCol;
			const previous = segments[segments.length - 1];
			if (previous && previous.row === span.row && startCol <= previous.endCol) {
				previous.endCol = Math.max(previous.endCol, endCol);
			} else {
				segments.push({ row: span.row, startCol, endCol });
			}
		}
		while (spanIndex < corpus.spans.length && corpus.spans[spanIndex]!.textEnd <= end) spanIndex += 1;
		if (segments.length > 0) matches.push({ segments });
	}

	return matches;
}

/** Find every match of a query in rendered transcript lines. */
export function findChatSearchMatches(lines: readonly string[], query: string): ChatSearchMatch[] {
	const normalizedQuery = normalizeChatSearchQuery(query);
	return normalizedQuery ? findSearchCorpusMatches(buildSearchCorpus(lines), normalizedQuery) : [];
}

/** Stable identity of a match, so a selection survives the transcript changing above it. */
export function getChatSearchMatchKey(match: ChatSearchMatch): string {
	const first = match.segments[0];
	const last = match.segments[match.segments.length - 1];
	return first && last ? `${first.row}:${first.startCol}:${last.row}:${last.endCol}` : "";
}

/** Cache the searchable corpus and matches while rendered transcript lines remain unchanged. */
export class ChatSearchIndex {
	private sourceLines: string[] | undefined;
	private corpus: SearchCorpus | undefined;
	private normalizedQuery: string | undefined;
	private matches: ChatSearchMatch[] = [];

	search(lines: readonly string[], query: string): ChatSearchResult {
		let sourceChanged = this.sourceLines?.length !== lines.length;
		if (!sourceChanged && this.sourceLines) {
			for (let index = 0; index < lines.length; index++) {
				if (this.sourceLines[index] === lines[index]) continue;
				sourceChanged = true;
				break;
			}
		}
		if (sourceChanged || !this.corpus) {
			this.sourceLines = Array.from(lines);
			this.corpus = buildSearchCorpus(lines);
		}

		const normalizedQuery = normalizeChatSearchQuery(query);
		const changed = sourceChanged || normalizedQuery !== this.normalizedQuery;
		if (changed) {
			this.normalizedQuery = normalizedQuery;
			this.matches = findSearchCorpusMatches(this.corpus, normalizedQuery);
		}
		return { matches: this.matches, changed };
	}
}

/** Selection state after the index ran again, plus the row to reveal when the user asked for it. */
export interface ChatSearchSelection {
	selectedIndex: number;
	selectedKey: string | undefined;
	/** Content row to scroll into view, when the last action moved the selection. */
	revealRow: number | undefined;
}

/**
 * Pick the selected match for the state's mode. `changed` reports whether the indexed matches
 * changed, so a retained selection follows the same match instead of its old index.
 */
export function resolveChatSearchSelection(
	state: ChatSearchState,
	matches: readonly ChatSearchMatch[],
	changed: boolean,
): ChatSearchSelection {
	const shouldReveal = state.mode !== "retain";
	const exactIndex = changed
		? state.selectedKey
			? matches.findIndex((match) => getChatSearchMatchKey(match) === state.selectedKey)
			: -1
		: state.selectedIndex;
	let selectedIndex = -1;
	if (matches.length > 0) {
		if (state.mode === "query") {
			let low = 0;
			let high = matches.length;
			while (low < high) {
				const middle = low + Math.floor((high - low) / 2);
				if ((matches[middle]!.segments[0]?.row ?? 0) < state.anchorRow) low = middle + 1;
				else high = middle;
			}
			selectedIndex = low < matches.length ? low : 0;
		} else if (state.mode === "next") {
			const baseIndex = exactIndex >= 0 ? exactIndex : Math.min(state.selectedIndex, matches.length - 1);
			selectedIndex = baseIndex < 0 ? 0 : (baseIndex + 1) % matches.length;
		} else if (state.mode === "previous") {
			const baseIndex = exactIndex >= 0 ? exactIndex : Math.min(state.selectedIndex, matches.length - 1);
			selectedIndex = baseIndex < 0 ? matches.length - 1 : (baseIndex - 1 + matches.length) % matches.length;
		} else {
			selectedIndex = exactIndex >= 0 ? exactIndex : Math.min(Math.max(0, state.selectedIndex), matches.length - 1);
		}
	}
	const selected = matches[selectedIndex];
	return {
		selectedIndex,
		selectedKey: selectedIndex >= 0 && selected ? getChatSearchMatchKey(selected) : undefined,
		revealRow: shouldReveal ? selected?.segments[0]?.row : undefined,
	};
}

/** Scroll target that brings `row` into the viewport, or undefined when it is already visible. */
export function getChatSearchRevealTarget(row: number, scrollTop: number, viewportHeight: number): number | undefined {
	if (viewportHeight <= 0) return undefined;
	const visibleBottom = scrollTop + viewportHeight - 1;
	if (row >= scrollTop && row <= visibleBottom) return undefined;
	return row - Math.floor(viewportHeight / 3);
}

/** Cells to highlight on one rendered content line. */
export interface ChatSearchHighlight {
	startCol: number;
	endCol: number;
	current: boolean;
}

/** Collect the highlight ranges of the matches visible in `[startRow, endRow)`. */
export function collectChatSearchHighlights(
	matches: readonly ChatSearchMatch[],
	selectedIndex: number,
	startRow: number,
	endRow: number,
): Map<number, ChatSearchHighlight[]> {
	const rangesByRow = new Map<number, ChatSearchHighlight[]>();
	for (let matchIndex = 0; matchIndex < matches.length; matchIndex++) {
		const match = matches[matchIndex]!;
		for (const segment of match.segments) {
			if (segment.row < startRow) continue;
			if (segment.row >= endRow) break;
			const ranges = rangesByRow.get(segment.row) ?? [];
			ranges.push({ startCol: segment.startCol, endCol: segment.endCol, current: matchIndex === selectedIndex });
			rangesByRow.set(segment.row, ranges);
		}
	}
	return rangesByRow;
}

/** Wrap text in a match style, reapplying it after any escape sequence the text contains. */
export function styleChatSearchText(text: string, style: (text: string) => string): string {
	let result = "";
	let plainStart = 0;
	let index = 0;
	while (index < text.length) {
		const ansi = extractAnsiCode(text, index);
		if (!ansi) {
			index += 1;
			continue;
		}
		if (index > plainStart) result += style(text.slice(plainStart, index));
		result += ansi.code;
		index += ansi.length;
		plainStart = index;
	}
	if (plainStart < text.length) result += style(text.slice(plainStart));
	return result;
}

/** Paint the highlight ranges of one content line. */
export function applyChatSearchHighlights(
	line: string,
	ranges: readonly ChatSearchHighlight[],
	styles: ChatSearchStyles,
): string {
	const lineWidth = visibleWidth(line);
	let result = line;
	for (const range of [...ranges].sort((a, b) => b.startCol - a.startCol)) {
		const startCol = Math.min(range.startCol, lineWidth);
		const endCol = Math.min(range.endCol, lineWidth);
		if (endCol <= startCol) continue;
		const before = sliceByColumn(result, 0, startCol, true);
		const highlighted = sliceByColumn(result, startCol, endCol - startCol, true);
		const after = sliceByColumn(result, endCol, Math.max(0, visibleWidth(result) - endCol), true);
		result = `${before}${styleChatSearchText(highlighted, range.current ? styles.currentMatch : styles.match)}${after}`;
	}
	return result;
}

/** The 3-row search box: query input, result counter, and clickable navigation buttons. */
export class ChatSearchComponent implements Component, Focusable {
	private readonly input: Input;
	private readonly labels: Required<ChatSearchLabels>;
	private readonly onQueryChange: (query: string) => void;
	private readonly onNavigate: (direction: -1 | 1) => void;
	private readonly onClose: () => void;
	private readonly styles: ChatSearchStyles;
	private readonly onHoverChange: (() => void) | undefined;
	private resultCount = 0;
	private resultIndex = -1;
	private previousButtonStart = -1;
	private previousButtonEnd = -1;
	private nextButtonStart = -1;
	private nextButtonEnd = -1;
	private hoveredNavigationDirection: -1 | 1 | undefined;
	private layoutRect: ComponentRect | undefined;
	private _focused = false;

	constructor(options: {
		onQueryChange: (query: string) => void;
		onNavigate: (direction: -1 | 1) => void;
		onClose: () => void;
		styles: ChatSearchStyles;
		labels?: ChatSearchLabels;
		onHoverChange?: () => void;
	}) {
		this.onQueryChange = options.onQueryChange;
		this.onNavigate = options.onNavigate;
		this.onClose = options.onClose;
		this.styles = options.styles;
		this.onHoverChange = options.onHoverChange;
		this.labels = {
			placeholder: options.labels?.placeholder ?? "Find in transcript",
			noMatches: options.labels?.noMatches ?? "No matches",
			unboundKey: options.labels?.unboundKey ?? "Unbound",
		};
		this.input = new Input({
			prompt: " ",
			placeholder: this.labels.placeholder,
			placeholderStyle: (text) => `\x1b[2m${text}\x1b[22m`,
		});
	}

	get focused(): boolean {
		return this._focused;
	}

	set focused(value: boolean) {
		this._focused = value;
		this.input.focused = value;
		if (!value) this.setHoveredNavigationDirection(undefined);
	}

	setResult(index: number, count: number): void {
		this.resultIndex = index;
		this.resultCount = count;
	}

	getNavigationDirectionAt(row: number, column: number): -1 | 1 | undefined {
		if (row !== 2) return undefined;
		if (column >= this.previousButtonStart && column < this.previousButtonEnd) return -1;
		if (column >= this.nextButtonStart && column < this.nextButtonEnd) return 1;
		return undefined;
	}

	setHoveredNavigationDirection(direction: -1 | 1 | undefined): boolean {
		if (direction === this.hoveredNavigationDirection) return false;
		this.hoveredNavigationDirection = direction;
		return true;
	}

	/** Remember the rectangle the renderer paints the overlay in, for pointer hover. */
	setLayoutRect(rect: ComponentRect): void {
		this.layoutRect = { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
	}

	/** Reveal a hovered navigation button while the pointer is over it. */
	setPointerCell(cell: ComponentCell | undefined): void {
		const rect = this.layoutRect;
		const direction =
			cell === undefined || rect === undefined
				? undefined
				: this.getNavigationDirectionAt(cell.y - rect.y, cell.x - rect.x);
		if (this.setHoveredNavigationDirection(direction)) this.onHoverChange?.();
	}

	handleMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		const direction = this.getNavigationDirectionAt(event.y, event.x);
		if (direction === undefined) return undefined;
		if (event.type !== "press" || event.button !== "left") return undefined;
		this.setHoveredNavigationDirection(direction);
		this.onNavigate(direction);
		return { handled: true, render: true };
	}

	handleInput(data: string): void {
		const keybindings = getKeybindings();
		if (keybindings.matches(data, "tui.altScreen.searchNext")) {
			this.onNavigate(1);
			return;
		}
		if (keybindings.matches(data, "tui.altScreen.searchPrevious")) {
			this.onNavigate(-1);
			return;
		}
		if (keybindings.matches(data, "tui.altScreen.searchClose")) {
			this.onClose();
			return;
		}
		const previous = this.input.getValue();
		this.input.handleInput(data);
		const query = this.input.getValue();
		if (query !== previous) this.onQueryChange(query);
	}

	invalidate(): void {
		this.input.invalidate();
	}

	render(width: number): string[] {
		const safeWidth = Math.max(1, width);
		const innerWidth = Math.max(0, safeWidth - 2);
		const formatKey = (key: string | undefined): string =>
			key
				? key
						.split("+")
						.map((part) => {
							if (process.platform === "darwin" && part.toLowerCase() === "alt") return "Option";
							return part.charAt(0).toUpperCase() + part.slice(1);
						})
						.join("+")
				: this.labels.unboundKey;
		const keybindings = getKeybindings();
		const previousKey = formatKey(keybindings.getKeys("tui.altScreen.searchPrevious")[0]);
		const nextKey = formatKey(keybindings.getKeys("tui.altScreen.searchNext")[0]);
		const query = this.input.getValue();
		const result = !query
			? ""
			: this.resultCount === 0
				? this.labels.noMatches
				: `${this.resultIndex + 1}/${this.resultCount}`;
		const resultSpace = Math.max(0, innerWidth - 3);
		const visibleResult = truncateToWidth(result, resultSpace, "");
		const resultText = visibleResult ? `\x1b[2m ${visibleResult} \x1b[22m` : "";
		const inputWidth = Math.max(0, innerWidth - visibleWidth(resultText));
		const inputLine = truncateToWidth(this.input.render(Math.max(1, inputWidth))[0] ?? "", inputWidth, "");
		const inputPadding = " ".repeat(Math.max(0, inputWidth - visibleWidth(inputLine)));
		const content = `${inputLine}${inputPadding}${resultText}`;

		let previousButton = `↑ ${previousKey}`;
		let nextButton = `↓ ${nextKey}`;
		let separator = " · ";
		const outerGapWidth = 1;
		const availableControlsWidth = Math.max(0, innerWidth - outerGapWidth * 2 - 1);
		let controlsWidth = visibleWidth(previousButton) + visibleWidth(separator) + visibleWidth(nextButton);
		if (controlsWidth > availableControlsWidth) {
			previousButton = "↑";
			nextButton = "↓";
			separator = " ";
			controlsWidth = visibleWidth(previousButton) + visibleWidth(separator) + visibleWidth(nextButton);
		}
		const showButtons = controlsWidth <= availableControlsWidth;
		const renderedButtons = showButtons
			? this.styles.navigationButton(previousButton, this.hoveredNavigationDirection === -1) +
				separator +
				this.styles.navigationButton(nextButton, this.hoveredNavigationDirection === 1)
			: "";
		const outerGapsWidth = showButtons ? outerGapWidth * 2 : 0;
		const rightRuleWidth = renderedButtons && innerWidth > controlsWidth + outerGapsWidth ? 1 : 0;
		const leftRuleWidth = Math.max(
			0,
			innerWidth - (showButtons ? controlsWidth : 0) - outerGapsWidth - rightRuleWidth,
		);
		const previousStart = 1 + leftRuleWidth + outerGapWidth;
		this.previousButtonStart = showButtons ? previousStart : -1;
		this.previousButtonEnd = showButtons ? previousStart + visibleWidth(previousButton) : -1;
		this.nextButtonStart = showButtons ? this.previousButtonEnd + visibleWidth(separator) : -1;
		this.nextButtonEnd = showButtons ? this.nextButtonStart + visibleWidth(nextButton) : -1;

		if (safeWidth === 1) return ["┌", "│", "└"];
		return [
			`┌${"─".repeat(innerWidth)}┐`,
			`│${content}│`,
			`└${"─".repeat(leftRuleWidth)}${renderedButtons ? " " : ""}${renderedButtons}${renderedButtons ? " " : ""}${"─".repeat(rightRuleWidth)}┘`,
		];
	}
}

/** Everything the controller needs from the pane that hosts it. */
export interface ChatSearchPane {
	/** Full searchable content lines of the transcript at the current width. */
	contentLines(): readonly string[];
	/** Current scroll offset and viewport height of the transcript. */
	viewport(): { scrollTop: number; viewportHeight: number };
	/** Scroll the transcript so `row` becomes visible. */
	reveal(row: number): void;
	/** Close the search window. The host hides its overlay. */
	close(): void;
	/** Request a repaint, e.g. after hover changed. */
	requestRender?(): void;
}

/**
 * Search state for one pane. The host owns the overlay window (placement, focus, and the toggle
 * key); this controller owns the query, matches, selection, and what the pane paints.
 */
export class ChatSearchController {
	readonly component: ChatSearchComponent;
	private readonly pane: ChatSearchPane;
	private readonly index = new ChatSearchIndex();
	private state: ChatSearchState | undefined;
	private dirty = true;

	constructor(pane: ChatSearchPane, options: { styles: ChatSearchStyles; labels?: ChatSearchLabels }) {
		this.pane = pane;
		this.component = new ChatSearchComponent({
			onQueryChange: (query) => this.setQuery(query),
			onNavigate: (direction) => this.navigate(direction),
			onClose: () => this.pane.close(),
			styles: options.styles,
			...(options.labels === undefined ? {} : { labels: options.labels }),
			onHoverChange: () => this.pane.requestRender?.(),
		});
	}

	get isOpen(): boolean {
		return this.state !== undefined;
	}

	open(): void {
		if (this.state) return;
		this.state = {
			query: "",
			matches: [],
			selectedIndex: -1,
			anchorRow: this.pane.viewport().scrollTop,
			mode: "retain",
		};
		this.component.setResult(-1, 0);
		this.dirty = true;
	}

	close(): void {
		if (!this.state) return;
		this.state = undefined;
		this.component.setResult(-1, 0);
	}

	/** Set the query, anchoring the next result at the current selection. */
	setQuery(query: string): void {
		const state = this.state;
		if (!state || query === state.query) return;
		state.anchorRow = state.matches[state.selectedIndex]?.segments[0]?.row ?? this.pane.viewport().scrollTop;
		state.query = query;
		state.mode = "query";
		this.component.setResult(-1, 0);
		this.dirty = true;
	}

	navigate(direction: -1 | 1): void {
		const state = this.state;
		if (!state?.query) return;
		state.mode = direction < 0 ? "previous" : "next";
		this.dirty = true;
	}

	/** Mark the searchable content as changed, e.g. when the transcript grew. */
	contentChanged(): void {
		this.dirty = true;
	}

	/**
	 * Re-run the search against the pane's content, update the box counter, and reveal the selected
	 * match when the last action moved it. Safe to call on every layout pass.
	 */
	refresh(): void {
		const state = this.state;
		if (!state) return;
		if (!state.query.trim()) {
			state.matches = [];
			state.selectedIndex = -1;
			state.selectedKey = undefined;
			state.mode = "retain";
			this.component.setResult(-1, 0);
			return;
		}
		if (!this.dirty) return;
		this.dirty = false;
		const result = this.index.search(this.pane.contentLines(), state.query);
		state.matches = result.matches;
		if (!result.changed && state.mode === "retain") return;
		const selection = resolveChatSearchSelection(state, result.matches, result.changed);
		state.selectedIndex = selection.selectedIndex;
		state.selectedKey = selection.selectedKey;
		state.mode = "retain";
		this.component.setResult(selection.selectedIndex, result.matches.length);
		if (selection.revealRow === undefined) return;
		const viewport = this.pane.viewport();
		const target = getChatSearchRevealTarget(selection.revealRow, viewport.scrollTop, viewport.viewportHeight);
		if (target !== undefined) this.pane.reveal(target);
	}

	/** Matches and selection for the pane to paint, or undefined when nothing is selected. */
	highlightState(): { matches: readonly ChatSearchMatch[]; selectedIndex: number } | undefined {
		const state = this.state;
		if (!state || state.selectedIndex < 0 || state.matches.length === 0) return undefined;
		return { matches: state.matches, selectedIndex: state.selectedIndex };
	}
}
