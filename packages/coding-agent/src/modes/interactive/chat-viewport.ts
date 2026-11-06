import {
	type Component,
	type ComponentRect,
	Container,
	compositeTuiLine,
	dispatchMouseEvent,
	type Focusable,
	Frame,
	getKeybindings,
	getTextSelectionLineColumns,
	HStack,
	isFocusable,
	isImageLine,
	isVirtualDocument,
	ScrollView,
	type ScrollViewOptions,
	type ScrollViewScrollbar,
	type SelectionLine,
	sliceByColumn,
	stripTerminalSequences,
	TextSelectionController,
	type TextSelectionServices,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	truncateToWidth,
	type VirtualDocument,
	type VirtualMeasureProgress,
	VStack,
	visibleWidth,
} from "@vanora/tui";
import { t } from "../../core/i18n/index.ts";
import {
	applyChatSearchHighlights,
	ChatSearchController,
	type ChatSearchLabels,
	type ChatSearchStyles,
	collectChatSearchHighlights,
	DEFAULT_CHAT_SEARCH_STYLES,
} from "./chat-search.ts";
import { keyDisplayText } from "./components/keybinding-hints.ts";
import { MESSAGE_SENDER_BAR } from "./components/message-block.ts";
import { InputPane } from "./input-pane.ts";
import { theme } from "./theme/theme.ts";

/** Number of leading painted cells that belong to a message block instead of its text. */
function messageSelectionPrefixWidth(line: string): number {
	const plain = stripTerminalSequences(line);
	if (!plain.startsWith(MESSAGE_SENDER_BAR)) return 0;
	return plain.startsWith(`${MESSAGE_SENDER_BAR} `) ? 2 : 1;
}

/** Remove the sender decoration and the output padding from one selected message row. */
function stripMessageSelectionPrefix(text: string, sourceLine: string, startColumn: number): string {
	const prefixWidth = messageSelectionPrefixWidth(sourceLine);
	if (prefixWidth === 0 || startColumn >= prefixWidth) return text;
	if (startColumn === 0 && text.startsWith(MESSAGE_SENDER_BAR)) text = text.slice(MESSAGE_SENDER_BAR.length);
	if (text.startsWith(" ")) text = text.slice(1);
	return text;
}

/** Last visible cell before the right-side fill added by a message component. */
function messageSelectionTextEnd(line: string): number {
	return visibleWidth(stripTerminalSequences(line).trimEnd());
}

/** Cells the jump-to-latest label occupies on the transcript's last visible row. */
interface JumpToLatestSpan {
	column: number;
	text: string;
	width: number;
}

/** Default jump-to-latest label: the localized text plus the configured shortcut, on the selection background. */
function defaultJumpToLatestLabel(): string {
	const shortcut = keyDisplayText("tui.altScreen.bottom");
	const label = `${t("tui.jumpToLatest")}${shortcut ? ` · ${shortcut}` : ""} `;
	return theme.bg("selectedBg", theme.fg("text", label));
}

/**
 * Center the label in the transcript's content width. A scrollbar that overlays the content keeps its
 * last column free so the label never paints over it.
 */
function layoutJumpToLatest(
	label: string,
	contentWidth: number,
	scrollbarOverlaysContent: boolean,
): JumpToLatestSpan | undefined {
	if (contentWidth <= 0) return undefined;
	const truncated = truncateToWidth(label, contentWidth, "");
	const truncatedWidth = visibleWidth(truncated);
	if (truncatedWidth === 0) return undefined;
	const column = Math.floor((contentWidth - truncatedWidth) / 2);
	const rightEdge = scrollbarOverlaysContent ? Math.max(0, contentWidth - 1) : contentWidth;
	const text = truncateToWidth(truncated, Math.max(0, rightEdge - column), "");
	const width = visibleWidth(text);
	return width === 0 ? undefined : { column, text, width };
}

/**
 * Transcript document wrapper the pane owns: it paints the search highlights and the jump-to-latest
 * label over the transcript's rendered lines. The scroll view stays a plain scroller.
 */
class ChatPaneDocument extends Container implements VirtualDocument {
	private readonly document: Component;
	private readonly view: () => FocusableTranscriptScrollView | undefined;
	private readonly search: () => ChatSearchController | undefined;
	private readonly searchStyles: ChatSearchStyles;
	private lastWidth = 0;
	private contentVersion: number | undefined;

	constructor(
		document: Component,
		view: () => FocusableTranscriptScrollView | undefined,
		search: () => ChatSearchController | undefined,
		searchStyles: ChatSearchStyles,
	) {
		super();
		this.document = document;
		this.view = view;
		this.search = search;
		this.searchStyles = searchStyles;
		// Keep the document in the tree so focus and mouse routing still reach its content.
		this.addChild(document);
	}

	measureLines(width: number): number {
		this.lastWidth = Math.max(1, width);
		// The layout measures once per frame, before the pane refreshes its search, so a streaming
		// document that bumps its revision marks the search stale in time for the same frame.
		this.noteContentVersion();
		return isVirtualDocument(this.document) ? this.document.measureLines(width) : this.document.render(width).length;
	}

	/** Re-index an open search when the document's content version changes, e.g. while it streams. */
	private noteContentVersion(): void {
		const version = this.document.revision;
		if (version === this.contentVersion) return;
		this.contentVersion = version;
		this.search()?.contentChanged();
	}

	takeMeasureProgress(): VirtualMeasureProgress | undefined {
		return isVirtualDocument(this.document) ? this.document.takeMeasureProgress?.() : undefined;
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const result = dispatchMouseEvent(this.document, event);
		// The pane is the focus identity of its whole rectangle, including the document it shows, so a
		// click that a nested control handles still focuses the pane and not that control.
		if (!result?.focus) return result;
		const view = this.view();
		return view ? { ...result, focusTarget: view } : result;
	}

	/** Read undecorated transcript rows, including virtual rows outside the viewport. */
	sourceLines(start: number, end: number): string[] {
		const width = Math.max(1, this.lastWidth);
		return isVirtualDocument(this.document)
			? this.document.renderLines(width, start, end)
			: this.document.render(width).slice(start, end);
	}

	sourceSelectionLines(start: number, end: number): SelectionLine[] {
		const width = Math.max(1, this.lastWidth);
		if (isVirtualDocument(this.document) && this.document.renderSelectionLines) {
			return this.document.renderSelectionLines(width, start, end);
		}
		const lines = this.document.getSelectionLines?.(width);
		return lines
			? lines.slice(start, end)
			: this.sourceLines(start, end).map((text) => ({ text, breakAfter: "hard" as const }));
	}

	/** Full rendered content lines, for the pane's search to index. */
	contentLines(): readonly string[] {
		const width = Math.max(1, this.lastWidth);
		if (isVirtualDocument(this.document)) return this.document.renderLines(width, 0, this.measureLines(width));
		return this.document.render(width);
	}

	renderLines(width: number, start: number, end: number): string[] {
		this.lastWidth = Math.max(1, width);
		const lines = isVirtualDocument(this.document)
			? this.document.renderLines(width, start, end)
			: this.document.render(width).slice(Math.max(0, start), Math.max(0, end));
		let result = lines;

		const search = this.search()?.highlightState();
		if (search) {
			const rangesByRow = collectChatSearchHighlights(search.matches, search.selectedIndex, start, end);
			for (const [row, ranges] of rangesByRow) {
				const index = row - start;
				const line = result[index];
				if (line === undefined || isImageLine(line)) continue;
				if (result === lines) result = [...lines];
				result[index] = applyChatSearchHighlights(line, ranges, this.searchStyles);
			}
		}

		const view = this.view();
		if (view?.selection.range) {
			result = view.selection.highlightLines(result, start, {
				minColumnAt: (line) => {
					const prefixWidth = messageSelectionPrefixWidth(line);
					return prefixWidth > 0 ? prefixWidth : undefined;
				},
				maxColumnAt: (line) => messageSelectionTextEnd(line),
			});
		}
		// The label only belongs on the range that reaches the transcript's last visible row.
		if (view && end === view.scrollTop + view.viewportHeight) {
			const span = view.jumpToLatestSpan(width);
			const row = result.length - 1;
			if (span && row >= 0 && !isImageLine(result[row] ?? "")) {
				if (result === lines) result = [...lines];
				result[row] = compositeTuiLine(result[row] ?? "", span.text, span.column, span.width, width);
			}
		}

		return result;
	}

	renderSelectionLines(width: number, start: number, end: number): SelectionLine[] {
		this.lastWidth = Math.max(1, width);
		return this.sourceSelectionLines(start, end);
	}
}

/** Route the sidebar frame's border gestures to its own content, not the fullscreen fallback. */
class SidebarFrame extends Frame {
	private readonly sidebar: Component;

	constructor(sidebar: Component, options: ConstructorParameters<typeof Frame>[1]) {
		super(sidebar, options);
		this.sidebar = sidebar;
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (event.x > 0 && event.y > 0 && event.x < event.width - 1 && event.y < event.height - 1) {
			return super.handleMouse(event);
		}
		return dispatchMouseEvent(this.sidebar, {
			...event,
			x: event.x - 1,
			y: event.y - 1,
			width: Math.max(0, event.width - 2),
			height: Math.max(0, event.height - 2),
		});
	}
}

/**
 * Frame of the conversation pane. The pane is the focus identity of its whole rectangle, so a click on
 * the frame's own border focuses it too; without this a border click would focus nothing.
 */
class TranscriptFrame extends Frame {
	private readonly pane: FocusableTranscriptScrollView;

	constructor(pane: FocusableTranscriptScrollView, options: ConstructorParameters<typeof Frame>[1]) {
		super(pane, options);
		this.pane = pane;
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const result = super.handleMouse(event);
		if (result) return result;
		if (event.type !== "click" || event.button !== "left") return undefined;
		return dispatchMouseEvent(this.pane, {
			...event,
			x: event.x - 1,
			y: event.y - 1,
			width: Math.max(0, event.width - 2),
			height: Math.max(0, event.height - 2),
		});
	}
}

/** Hooks the pane uses to keep its search state in sync with layout. */
interface TranscriptLayoutHooks {
	refresh(): void;
	contentChanged(): void;
}

/** Scroll view that owns keyboard focus for the conversation pane and focuses itself on click. */
export class FocusableTranscriptScrollView extends ScrollView implements Focusable {
	focusable = true;
	focusOrder = 2;
	focused = false;
	/** Cancel the running turn from the conversation pane, if there is one. */
	onCancelTurn?: () => void;
	private readonly jumpToLatestLabel: (() => string) | undefined;
	private readonly keyboardOwner: (() => Component | undefined) | undefined;
	private observedPress = false;
	private layoutHooks: TranscriptLayoutHooks | undefined;
	private lastContentHeight = -1;
	private viewportWidth = 0;
	private requestSelectionRender: () => void = () => {};
	private clipboardServicesConfigured = false;
	readonly selection: TextSelectionController;
	onCopy?: () => void;

	constructor(
		component: Component,
		options: ScrollViewOptions = {},
		jumpToLatestLabel?: () => string,
		copy?: (text: string) => Promise<boolean | string>,
		copyOnSelect?: () => boolean,
		keyboardOwner?: () => Component | undefined,
	) {
		// The pane selects through the transcript's source rows and paints the highlights itself, so
		// the scroller's own selection stays off.
		super(component, { ...options, selectable: false });
		this.jumpToLatestLabel = jumpToLatestLabel;
		this.keyboardOwner = keyboardOwner;
		this.selection = new TextSelectionController({
			pointAt: ({ x, y }) => {
				if (this.lastContentHeight <= 0 || this.viewportHeight <= 0) return undefined;
				const row = Math.max(
					0,
					Math.min(this.lastContentHeight - 1, this.scrollTop + Math.max(0, Math.min(this.viewportHeight - 1, y))),
				);
				const width = this.getContentWidth(this.viewportWidth);
				const line =
					component instanceof ChatPaneDocument ? (component.sourceLines(row, row + 1)[0] ?? "") : undefined;
				const maxColumn = Math.max(0, width - 1);
				const minColumn = Math.min(maxColumn, messageSelectionPrefixWidth(line ?? ""));
				return { row, col: Math.max(minColumn, Math.min(maxColumn, Math.max(0, x))) };
			},
			lineAt: (row) =>
				component instanceof ChatPaneDocument
					? (component.sourceLines(row, row + 1)[0] ?? "")
					: isVirtualDocument(component)
						? (component.renderLines(this.getContentWidth(this.viewportWidth), row, row + 1)[0] ?? "")
						: (component.render(this.getContentWidth(this.viewportWidth))[row] ?? ""),
			extract:
				component instanceof ChatPaneDocument
					? (range) => {
							const selectedRows: Array<{
								text: string;
								source: string;
								breakAfter: SelectionLine["breakAfter"];
								joinAfter?: string;
							}> = [];
							const sourceLines = component.sourceLines(range.start.row, range.end.row + 1);
							const selectionLines = component.sourceSelectionLines(range.start.row, range.end.row + 1);
							for (let row = range.start.row; row <= range.end.row; row++) {
								const localRow = row - range.start.row;
								const sourceLine = sourceLines[localRow] ?? "";
								const selectionLine = selectionLines[localRow];
								const columns = getTextSelectionLineColumns(
									sourceLine,
									localRow,
									{
										start: { ...range.start, row: 0 },
										end: { ...range.end, row: range.end.row - range.start.row },
									},
									selectionLine?.contentStart,
									selectionLine?.contentEnd,
								);
								const selected = stripTerminalSequences(
									sliceByColumn(sourceLine, columns.start, Math.max(0, columns.end - columns.start), true),
								);
								selectedRows.push({
									text:
										selectionLine?.contentStart === undefined
											? stripMessageSelectionPrefix(selected, sourceLine, columns.start).trimEnd()
											: selected,
									source: sourceLine,
									breakAfter: selectionLine?.breakAfter ?? "hard",
									joinAfter: selectionLine?.joinAfter,
								});
							}
							for (let index = 0; index < selectedRows.length - 1; index++) {
								const current = selectedRows[index]!;
								const nextSource = stripTerminalSequences(selectedRows[index + 1]!.source).trim();
								if (
									current.breakAfter === "hard" &&
									messageSelectionPrefixWidth(current.source) > 0 &&
									(nextSource === "" || nextSource === MESSAGE_SENDER_BAR)
								) {
									current.breakAfter = "block";
								}
							}
							let result = "";
							let previousBreak: SelectionLine["breakAfter"] = "hard";
							let previousJoin = "";
							for (const row of selectedRows) {
								const text = row.text;
								const empty = text.trim() === "";
								if (empty) {
									if (row.breakAfter === "block") previousBreak = "block";
									continue;
								}
								if (result.length > 0)
									result +=
										previousBreak === "soft" ? previousJoin : previousBreak === "block" ? "\n\n" : "\n";
								result += text;
								previousBreak = row.breakAfter;
								previousJoin = row.joinAfter ?? "";
							}
							return result.length === 0 ? undefined : result;
						}
					: undefined,
			requestRender: () => this.requestSelectionRender(),
			...(copy === undefined ? {} : { copy }),
			...(copyOnSelect === undefined ? {} : { copyOnSelect }),
			autoScrollDirection: ({ y }) => (y <= 0 ? -1 : y >= this.viewportHeight - 1 ? 1 : 0),
			scrollBy: (direction) => this.scrollBy(direction) !== direction,
		});
		if (copy !== undefined) this.clipboardServicesConfigured = true;
	}

	/** Adopt the renderer's clipboard services unless the host injected its own. */
	adoptTextSelectionServices(services: TextSelectionServices): void {
		if (this.clipboardServicesConfigured) return;
		this.clipboardServicesConfigured = true;
		this.selection.useFallbackServices(services);
	}

	getSelectedText(): string | undefined {
		return this.selection.selectedText;
	}

	copySelectedText(): Promise<boolean | string> {
		return this.selection.copySelection();
	}

	clearTextSelection(): void {
		this.selection.clear();
	}

	override setLayoutRect(rect: ComponentRect): void {
		super.setLayoutRect(rect);
		this.viewportWidth = rect.width;
	}

	cancelMouseGesture(): void {
		this.selection.cancelGesture();
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		// Cross-pane keys stay with the pane, so Ctrl+X copies the selection the user made inside this
		// pane even while a read-only document owns the rest of its keys.
		if (kb.matches(data, "app.message.copy")) {
			this.onCopy?.();
			return;
		}
		// A read-only document mounted in the pane owns the remaining keys, e.g. the child transcript's
		// back key, which keeps Escape meaning "leave the read-only view" while it is shown.
		const owner = this.keyboardOwner?.();
		if (owner && owner !== this && owner.handleInput) {
			owner.handleInput(data);
			return;
		}
		// Escape cancels the running turn and keeps the conversation in place.
		if (kb.matches(data, "app.interrupt")) this.onCancelTurn?.();
	}

	/** Let the pane refresh its search after layout and when the content height changes. */
	setLayoutHooks(hooks: TranscriptLayoutHooks): void {
		this.layoutHooks = hooks;
	}

	/** The pane's own selection moves with the rows, like the scroller's position. */
	override contentInsertedAbove(rows: number): void {
		super.contentInsertedAbove(rows);
		this.selection.shiftRows(rows);
	}

	override updateLayout(contentHeight: number, viewportHeight: number, requestRender: () => void): void {
		super.updateLayout(contentHeight, viewportHeight, requestRender);
		this.requestSelectionRender = requestRender;
		if (contentHeight !== this.lastContentHeight) {
			this.lastContentHeight = contentHeight;
			this.layoutHooks?.contentChanged();
		}
		this.layoutHooks?.refresh();
	}

	/** Whether the pane paints its jump-to-latest label over the last visible row. */
	get isShowingJumpToLatest(): boolean {
		return this.jumpToLatestLabel !== undefined && this.followEnd && !this.isFollowingEnd;
	}

	/** Cells the jump-to-latest label occupies on the last visible row, in content coordinates. */
	jumpToLatestSpan(contentWidth: number): JumpToLatestSpan | undefined {
		if (!this.isShowingJumpToLatest || this.jumpToLatestLabel === undefined) return undefined;
		const overlaysContent = this.scrollbar !== "always" && this.isScrollbarVisible;
		return layoutJumpToLatest(this.jumpToLatestLabel(), contentWidth, overlaysContent);
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const scroll = super.handleMouse(event);
		if (scroll) {
			// Whatever the document handled inside the pane, the pane stays the focus identity: it is
			// what tints the frame and what routes the pane's keys to its keyboard owner.
			return { ...scroll, handled: true, focusTarget: this, target: this.mouseTarget(event) };
		}
		const target = this.mouseTarget(event);
		// The pane is the focus identity of its whole rectangle, including a read-only document
		// mounted inside it, so the frame's focus tint and key routing stay on one component.
		if (event.button === "left" && event.type === "click") {
			if (this.isJumpToLatestHit(event)) {
				this.scrollToEnd();
				return { handled: true, render: true, focus: true, target };
			}
			return { handled: true, focus: true, target };
		}
		if (event.type === "press" && event.button === "left" && this.selection.press(event)) {
			this.observedPress = false;
			return { handled: true, capture: true, selectionCapture: true, focus: true, target };
		}
		if (event.type === "drag" || (event.type === "move" && this.selection.gestureActive)) {
			// Some terminals report a pressed motion as a move instead of a drag.
			this.selection.drag(event);
			return { handled: true, target };
		}
		if (event.type === "release") {
			const observed = this.observedPress;
			this.observedPress = false;
			const result = this.selection.release(event);
			// An observed stationary gesture leaves its click to the renderer, which dispatches it to
			// the control that handled the press.
			if (observed && result.stationary) return { handled: true, selectionClick: false, target };
			this.selection.copyOnRelease(result);
			return { handled: true, selectionClick: result.kind === "click", target };
		}
		return undefined;
	}

	/**
	 * Observe a press a control inside the transcript already handled, so a drag still selects across
	 * it. The renderer keeps that control's click counting and dispatch.
	 */
	handleUncapturedPress(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (event.type !== "press" || event.button !== "left" || !this.selection.press(event)) return undefined;
		this.observedPress = true;
		return {
			handled: true,
			capture: true,
			selectionCapture: true,
			selectionObserve: true,
			focus: true,
			target: this.mouseTarget(event),
		};
	}

	private isJumpToLatestHit(event: TuiMouseEvent): boolean {
		if (event.y !== this.viewportHeight - 1) return false;
		const span = this.jumpToLatestSpan(this.getContentWidth(event.width));
		return span !== undefined && event.x >= span.column && event.x < span.column + span.width;
	}
}

interface ChatViewportOptions {
	readonly document: Component;
	/** Landing page shown while there is no conversation yet. */
	readonly emptyState?: Component;
	/** Whether the landing page should be shown instead of the transcript. */
	readonly isEmpty?: () => boolean;
	readonly pendingMessages: Component;
	readonly status: Component;
	readonly editor: Component;
	readonly footer: Component;
	/**
	 * Whether the input frame is rendered. The host hides it while a read-only transcript owns the
	 * pane, so the conversation takes the freed rows instead of leaving an empty box behind.
	 */
	readonly inputVisible?: () => boolean;
	/** Persistent sidebar, rendered to the right of the transcript. */
	readonly sidebar?: Component;
	/** Width of the right column in columns. Defaults to {@link DEFAULT_SIDEBAR_WIDTH}. */
	readonly sidebarWidth?: number;
	/** Frame title for the right column. */
	readonly sidebarTitle?: string;
	/** Set to false when the sidebar already owns its scrolling and fixed footer. */
	readonly sidebarScrollable?: boolean;
	/** Whether the sidebar is shown. Pure read: the host owns the state and the focus that follows it. */
	readonly sidebarVisible?: () => boolean;
	readonly widgetsAbove?: Component;
	readonly widgetsBelow?: Component;
	readonly borderStyle?: (text: string) => string;
	/** Applied to a pane's border while that pane owns keyboard focus. */
	readonly focusedBorderStyle?: (text: string) => string;
	readonly scrollbar?: ScrollViewScrollbar;
	readonly scrollbarTrackStyle?: (text: string) => string;
	readonly scrollbarThumbStyle?: (text: string) => string;
	/**
	 * Styled text of the jump-to-latest label the conversation pane paints over its last visible
	 * transcript row while the transcript is scrolled away from its end. Defaults to the localized
	 * label with the configured shortcut.
	 */
	readonly jumpToLatestLabel?: () => string;
	/** Styling hooks for the pane's search box and match highlights. Defaults to plain ANSI styling. */
	readonly searchStyles?: ChatSearchStyles;
	/** Labels of the pane's search box. Defaults to English. */
	readonly searchLabels?: ChatSearchLabels;
	/** Close the host-owned search window. The pane calls it when the query input asks to close. */
	readonly onSearchClose?: () => void;
	/** Ask the host to repaint, e.g. when search button hover changed. */
	readonly requestRender?: () => void;
	/** Focus the active editor, e.g. when the user clicks anywhere inside the input pane. */
	readonly onFocusEditor?: () => void;
	readonly canFocusEditor?: () => boolean;
	/** Forward a key from the input pane to the active editor. */
	readonly onEditorInput?: (data: string) => void;
	/** Show or hide the editor cursor when the input pane itself owns keyboard focus. */
	readonly onEditorFocusChange?: (focused: boolean) => void;
	/** Whether the editor currently owns keyboard focus, so the input pane can tint its border. */
	readonly isEditorFocused?: () => boolean;
	readonly onClearEditorSelection?: () => void;
	/** Cancel the running turn from the conversation pane, if there is one. */
	readonly onCancelTurn?: () => void;
	readonly copySelection?: (text: string) => Promise<boolean | string>;
	readonly copyOnSelect?: () => boolean;
	readonly onCopy?: () => void;
	/**
	 * Component that owns the pane's keys while it is shown, e.g. the read-only child transcript
	 * mounted inside the pane's document. The pane stays the focus identity of the whole rectangle.
	 */
	readonly keyboardOwner?: () => Component | undefined;
}

interface ChatViewport {
	readonly root: Component;
	readonly transcript: FocusableTranscriptScrollView;
	/** The input area's focus target: the editor frame, status rows, and footer as one rectangle. */
	readonly inputPane: InputPane;
	/** Search state for this pane; the host opens its component in an overlay. */
	readonly search: ChatSearchController;
}

/**
 * The right column is fixed at a readable width: the orchestration panel wraps its agent and todo
 * rows, so it needs more than the old 30 columns to keep a role, a state, and a task on one line.
 * The host hides the column below its minimum terminal width instead of shrinking it.
 */
export const DEFAULT_SIDEBAR_WIDTH = 40;

/** Fullscreen workspace: conversation above input on the left, sessions filling the right column. */
export function createChatViewport(options: ChatViewportOptions): ChatViewport {
	const jumpToLatestLabel = options.jumpToLatestLabel ?? defaultJumpToLatestLabel;
	const searchStyles = options.searchStyles ?? DEFAULT_CHAT_SEARCH_STYLES;
	let view: FocusableTranscriptScrollView | undefined;
	let search: ChatSearchController | undefined;
	const document = new ChatPaneDocument(
		options.document,
		() => view,
		() => search,
		searchStyles,
	);
	const transcript = new FocusableTranscriptScrollView(
		document,
		{
			follow: "end",
			overscroll: "chain",
			scrollbar: options.scrollbar ?? "auto",
			...(options.scrollbarTrackStyle === undefined ? {} : { scrollbarTrackStyle: options.scrollbarTrackStyle }),
			...(options.scrollbarThumbStyle === undefined ? {} : { scrollbarThumbStyle: options.scrollbarThumbStyle }),
		},
		jumpToLatestLabel,
		options.copySelection,
		options.copyOnSelect,
		options.keyboardOwner,
	);
	view = transcript;
	search = new ChatSearchController(
		{
			contentLines: () => document.contentLines(),
			viewport: () => ({ scrollTop: transcript.scrollTop, viewportHeight: transcript.viewportHeight }),
			reveal: (row) => transcript.scrollTo(row, { disableFollow: true }),
			close: () => options.onSearchClose?.(),
			...(options.requestRender === undefined ? {} : { requestRender: options.requestRender }),
		},
		{
			styles: searchStyles,
			...(options.searchLabels === undefined ? {} : { labels: options.searchLabels }),
		},
	);
	transcript.setLayoutHooks({
		refresh: () => search?.refresh(),
		contentChanged: () => search?.contentChanged(),
	});
	transcript.onCancelTurn = options.onCancelTurn;
	transcript.onCopy = options.onCopy;
	const borderStyle = (isFocused: (() => boolean) | undefined): ((text: string) => string) | undefined => {
		const focusedStyle = options.focusedBorderStyle ?? options.borderStyle;
		if (!options.borderStyle && !focusedStyle) return undefined;
		return (text) => (isFocused?.() ? (focusedStyle?.(text) ?? text) : (options.borderStyle?.(text) ?? text));
	};
	const dock = new VStack([
		{ component: options.pendingMessages, shrink: 1, minSize: 0 },
		{ component: options.status, shrink: 1, minSize: 0 },
		...(options.widgetsAbove === undefined ? [] : [{ component: options.widgetsAbove, shrink: 1, minSize: 0 }]),
		{ component: options.editor, shrink: 1, minSize: 3 },
		...(options.widgetsBelow === undefined ? [] : [{ component: options.widgetsBelow, shrink: 1, minSize: 0 }]),
		{ component: options.footer, shrink: 1, minSize: 0 },
	]);
	const conversation = new TranscriptFrame(transcript, {
		title: t("tui.frame.chat"),
		// Each pane tints its own border from its own focus state.
		borderStyle: borderStyle(() => transcript.focused),
	});
	const input = new InputPane(dock, {
		title: t("tui.frame.input"),
		borderStyle: borderStyle(() => input.focused),
		requestRender: options.requestRender,
		canFocusEditor: options.canFocusEditor,
		copy: options.copySelection,
		copyOnSelect: options.copyOnSelect,
		editor: {
			focus: () => options.onFocusEditor?.(),
			handleInput: (data) => options.onEditorInput?.(data),
			setFocused: (focused) => options.onEditorFocusChange?.(focused),
			isFocused: () => options.isEditorFocused?.() ?? false,
			clearSelection: () => options.onClearEditorSelection?.(),
		},
	});
	const left = new VStack([
		{ component: conversation, basis: 0, grow: 1, shrink: 1, minSize: 3 },
		{
			component: input,
			basis: "auto",
			grow: 0,
			shrink: 1,
			minSize: 3,
			visible: () => options.inputVisible?.() ?? true,
		},
	]);
	const sidebar = options.sidebar;
	const workspace = sidebar
		? new HStack(
				[
					{ component: left, basis: 0, grow: 1, shrink: 1, minSize: 1 },
					{
						component: new SidebarFrame(
							options.sidebarScrollable === false ? sidebar : new ScrollView(sidebar, { overscroll: "contain" }),
							{
								...(options.sidebarTitle === undefined ? {} : { title: options.sidebarTitle }),
								borderStyle: borderStyle(() => isFocusable(sidebar) && sidebar.focused),
							},
						),
						basis: options.sidebarWidth ?? DEFAULT_SIDEBAR_WIDTH,
						grow: 0,
						shrink: 0,
						visible: () => options.sidebarVisible?.() ?? true,
					},
				],
				{ gap: 1 },
			)
		: left;
	const empty = options.emptyState;
	const isEmpty = () => empty !== undefined && (options.isEmpty?.() ?? false);
	return {
		transcript,
		inputPane: input,
		search,
		root: new VStack([
			...(empty === undefined
				? []
				: [{ component: empty, basis: 0, grow: 1, shrink: 1, minSize: 1, visible: () => isEmpty() }]),
			{
				component: workspace,
				basis: 0,
				grow: 1,
				shrink: 1,
				minSize: 1,
				visible: () => !isEmpty(),
			},
		]),
	};
}
