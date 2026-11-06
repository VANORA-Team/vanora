import { LAYOUT_NODE, type ScrollLayoutNode } from "../layout-node.ts";
import { TextSelectionController } from "../text-selection-controller.ts";
import {
	type Component,
	type ComponentCell,
	type ComponentRect,
	Container,
	isVirtualDocument,
	type TextSelectionServices,
	type TuiMouseDispatchResult,
	type TuiMouseDispatchTarget,
	type TuiMouseEvent,
	type TuiMouseEventResult,
} from "../tui.ts";

export type ScrollViewScrollbar = "hidden" | "auto" | "always";

export interface ScrollViewOptions {
	axis?: "vertical";
	follow?: "none" | "end";
	overscroll?: "chain" | "contain";
	scrollbar?: ScrollViewScrollbar;
	scrollbarTrackStyle?: (text: string) => string;
	scrollbarThumbStyle?: (text: string) => string;
	scrollbarHideDelayMs?: number;
	/**
	 * Whether the view owns a text selection in its document (default: true). A scroll view embedded
	 * in a pane that selects across more than its own rows, e.g. beside a fixed footer, turns it off
	 * and lets that pane own the gesture.
	 */
	selectable?: boolean;
}

export interface ScrollViewScrollToOptions {
	/** Keep follow-end disabled even when the target is the current content end. */
	disableFollow?: boolean;
}

/** Cell geometry of a scrollbar inside the view's own rectangle. */
interface ScrollbarTrackGeometry {
	column: number;
	trackTop: number;
	trackHeight: number;
	thumbTop: number;
	thumbHeight: number;
	maxScrollTop: number;
}

export class ScrollView extends Container {
	private readonly child: Component;
	readonly followEnd: boolean;
	readonly overscroll: "chain" | "contain";
	readonly scrollbarTrackStyle: (text: string) => string;
	readonly scrollbarThumbStyle: (text: string) => string;
	private currentScrollbar: ScrollViewScrollbar;
	private readonly scrollbarHideDelayMs: number;
	private currentScrollTop = 0;
	private contentHeight = 0;
	private currentViewportHeight = 0;
	private followingEnd: boolean;
	private followSuppressedAtEnd = false;
	private requestRenderCallback: (() => void) | undefined;
	private transientScrollbarVisible = false;
	private scrollbarActive = false;
	private scrollbarHideTimer: NodeJS.Timeout | undefined;
	private layoutRect?: ComponentRect;
	private scrollbarDrag?: { grabOffset: number };
	private readonly selectable: boolean;
	private readonly selectionController?: TextSelectionController;
	private selectionContentRows(): number {
		return this.selectionContentHeight > 0 ? this.selectionContentHeight : this.renderedContentHeight;
	}

	private selectionViewportHeight(): number {
		return this.currentViewportHeight > 0 ? this.currentViewportHeight : (this.layoutRect?.height ?? 0);
	}
	private selectionContentHeight = 0;
	private renderedContentHeight = 0;
	private selectionWidth = 0;
	private selectionGestureActive = false;
	private selectionObserving = false;
	private selectionServicesConfigured = false;

	constructor(component: Component, options: ScrollViewOptions = {}) {
		super();
		if (options.axis !== undefined && options.axis !== "vertical") {
			throw new Error(`Unsupported ScrollView axis: ${options.axis}`);
		}
		this.child = component;
		this.insertChild(0, component);
		this.followEnd = (options.follow ?? "none") === "end";
		this.followingEnd = this.followEnd;
		this.overscroll = options.overscroll ?? "chain";
		this.currentScrollbar = options.scrollbar ?? "hidden";
		this.scrollbarTrackStyle = options.scrollbarTrackStyle ?? ((text) => `\x1b[90m${text}\x1b[39m`);
		this.scrollbarThumbStyle = options.scrollbarThumbStyle ?? ((text) => `\x1b[37m${text}\x1b[39m`);
		this.scrollbarHideDelayMs = Math.max(0, Math.floor(options.scrollbarHideDelayMs ?? 1000));
		this.selectable = options.selectable ?? true;
		if (this.selectable) {
			this.selectionController = new TextSelectionController({
				pointAt: ({ x, y }) =>
					this.selectionWidth > 0 && this.selectionViewportHeight() > 0
						? {
								row: Math.max(
									0,
									Math.min(
										this.selectionContentRows() - 1,
										this.currentScrollTop + Math.max(0, Math.min(this.selectionViewportHeight() - 1, y)),
									),
								),
								col: Math.max(0, Math.min(this.getContentWidth(this.selectionWidth) - 1, x)),
							}
						: undefined,
				lineAt: (row) => {
					const width = this.getContentWidth(this.selectionWidth);
					return isVirtualDocument(this.child)
						? (this.child.renderLines(width, row, row + 1)[0] ?? "")
						: (this.child.render(width)[row] ?? "");
				},
				requestRender: () => this.requestRenderCallback?.(),
				autoScrollDirection: ({ y }) => (y <= 0 ? -1 : y >= this.currentViewportHeight - 1 ? 1 : 0),
				scrollBy: (direction) => this.scrollBy(direction) !== direction,
			});
		}
	}

	get scrollTop(): number {
		return this.currentScrollTop;
	}

	get isFollowingEnd(): boolean {
		return this.followingEnd;
	}

	get viewportHeight(): number {
		return this.currentViewportHeight;
	}

	get scrollbar(): ScrollViewScrollbar {
		return this.currentScrollbar;
	}

	get isScrollbarVisible(): boolean {
		if (this.scrollbar === "always") return this.currentViewportHeight > 0;
		return (
			this.scrollbar === "auto" && this.contentHeight > this.currentViewportHeight && this.transientScrollbarVisible
		);
	}

	get isScrollbarActive(): boolean {
		return this.scrollbarActive || this.scrollbarDrag !== undefined;
	}

	/**
	 * Remember the rectangle the renderer painted this view in. Scrollbar geometry and hit-testing
	 * are derived from it, so scrollbar interaction only starts once the view has been laid out.
	 */
	setLayoutRect(rect: ComponentRect): void {
		this.layoutRect = { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
		this.selectionWidth = rect.width;
	}

	/** The text selection this view owns, or undefined when it opted out of selecting. */
	get textSelection(): TextSelectionController | undefined {
		return this.selectionController;
	}

	getSelectedText(): string | undefined {
		return this.selectionController?.selectedText;
	}

	/** Adopt the renderer's clipboard services unless the host injected its own. */
	adoptTextSelectionServices(services: TextSelectionServices): void {
		if (!this.selectionController || this.selectionServicesConfigured) return;
		this.selectionServicesConfigured = true;
		this.selectionController.useFallbackServices(services);
	}

	/** Copy this view's selection now, whatever copy-on-select says. */
	copySelectedText(): Promise<boolean | string> {
		return this.selectionController?.copySelection() ?? Promise.resolve(false);
	}

	clearTextSelection(): void {
		this.selectionController?.clear();
	}

	cancelMouseGesture(): void {
		this.selectionObserving = false;
		if (this.selectionGestureActive && this.selectionController?.range) this.selectionController.clear();
		else this.selectionController?.cancelGesture();
		this.selectionGestureActive = false;
	}

	/** Highlight the selection over the rows the renderer painted for this view. */
	decorateLayoutLines(lines: readonly string[]): readonly string[] {
		return this.selectionController?.range
			? this.selectionController.highlightLines(lines, this.currentScrollTop)
			: lines;
	}

	/**
	 * Observe a press a descendant already handled, e.g. a clickable row inside the document, so a
	 * drag still selects across it. The renderer keeps counting and dispatching that descendant's
	 * clicks.
	 */
	handleUncapturedPress(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (!this.selectionController || event.type !== "press" || event.button !== "left") return undefined;
		if (!this.selectionController.press(event)) return undefined;
		this.selectionObserving = true;
		this.selectionGestureActive = true;
		return {
			handled: true,
			capture: true,
			selectionCapture: true,
			selectionObserve: true,
			target: this.mouseTarget(event),
		};
	}

	protected mouseTarget(event: TuiMouseEvent): TuiMouseDispatchTarget {
		return {
			component: this,
			originX: event.screenX - event.x,
			originY: event.screenY - event.y,
			width: event.width,
			height: event.height,
		};
	}

	/** Reveal an auto scrollbar while the pointer rests on its track. */
	setPointerCell(cell: ComponentCell | undefined): void {
		// A drag keeps the scrollbar active even when the pointer leaves the track.
		if (this.scrollbarDrag) return;
		this.setScrollbarActive(cell !== undefined && this.isScrollbarCell(cell));
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const scroll = this.handleScrollGesture(event);
		if (scroll) {
			return {
				...scroll,
				handled: true,
				target: this.mouseTarget(event),
			};
		}
		if (!this.selectionController) return undefined;
		const target = this.mouseTarget(event);
		if (event.type === "press" && event.button === "left" && this.selectionController.press(event)) {
			this.selectionGestureActive = true;
			this.selectionObserving = false;
			// A press that starts a selection also focuses the pane that owns it, so Ctrl+X copies the
			// selection the user just made and not one that was left behind in another pane.
			return { handled: true, capture: true, selectionCapture: true, focus: true, target };
		}
		if (event.type === "drag" || (event.type === "move" && this.selectionController.gestureActive)) {
			// Some terminals report a pressed motion as a move instead of a drag.
			this.selectionController.drag(event);
			return { handled: true, target };
		}
		if (event.type === "release") {
			const observing = this.selectionObserving;
			this.selectionObserving = false;
			this.selectionGestureActive = false;
			const result = this.selectionController.release(event);
			// An observed stationary gesture leaves its click to the descendant's own click handling,
			// so the renderer decides whether the selection is copied or dropped.
			if (observing && result.stationary) return { handled: true, selectionClick: false, target };
			this.selectionController.copyOnRelease(result);
			return { handled: true, selectionClick: result.kind === "click", target };
		}
		return undefined;
	}

	private handleScrollGesture(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		if (event.type === "wheel") return this.handleWheel(event);
		if (this.scrollbarDrag) {
			if (event.type === "release") {
				this.scrollbarDrag = undefined;
				return { handled: true };
			}
			if (event.type === "drag" || event.type === "move") {
				this.scrollScrollbarToPointer(event.screenY, this.scrollbarDrag.grabOffset);
				return { handled: true, render: true };
			}
			return { handled: true };
		}
		if (event.type !== "press" || event.button !== "left") return undefined;
		const geometry = this.getScrollbarGeometry(false);
		if (!geometry || !this.isScrollbarCell({ x: event.screenX, y: event.screenY }, geometry)) return undefined;
		const onThumb = event.screenY >= geometry.thumbTop && event.screenY < geometry.thumbTop + geometry.thumbHeight;
		const grabOffset = onThumb ? event.screenY - geometry.thumbTop : Math.floor(geometry.thumbHeight / 2);
		if (!onThumb) this.scrollScrollbarToPointer(event.screenY, grabOffset);
		this.scrollbarDrag = { grabOffset };
		this.setScrollbarActive(true);
		// Own the whole gesture: the renderer routes the following drag and release back here.
		return { handled: true, capture: true, render: true };
	}

	private handleWheel(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		const delta = event.wheelDelta ?? 0;
		if (delta === 0) return undefined;
		const remaining = this.scrollBy(delta);
		if (remaining === 0 || this.overscroll === "contain") return { handled: true };
		// Hand the unused delta to an enclosing scroll view.
		return { handled: true, wheelDelta: remaining };
	}

	/** Whether a screen cell is on the scrollbar column inside its track. */
	private isScrollbarCell(cell: ComponentCell, geometry = this.getScrollbarGeometry(true)): boolean {
		return (
			geometry !== undefined &&
			cell.x === geometry.column &&
			cell.y >= geometry.trackTop &&
			cell.y < geometry.trackTop + geometry.trackHeight
		);
	}

	/** Scroll so the thumb lands under the pointer, keeping the offset the press grabbed it at. */
	private scrollScrollbarToPointer(pointerY: number, grabOffset: number): void {
		const geometry = this.getScrollbarGeometry(false);
		if (!geometry) return;
		const maxThumbOffset = geometry.trackHeight - geometry.thumbHeight;
		const thumbOffset = Math.max(0, Math.min(maxThumbOffset, pointerY - geometry.trackTop - grabOffset));
		this.scrollTo(maxThumbOffset === 0 ? 0 : Math.round((thumbOffset / maxThumbOffset) * geometry.maxScrollTop));
	}

	/** Proportional thumb geometry from this view's rectangle, or undefined while it shows no scrollbar. */
	private getScrollbarGeometry(includeHiddenAuto: boolean): ScrollbarTrackGeometry | undefined {
		const rect = this.layoutRect;
		if (!rect || rect.width <= 0 || rect.height <= 0) return undefined;
		const trackHeight = rect.height;
		const contentHeight = this.contentHeight;
		const canRevealHiddenAuto = includeHiddenAuto && this.scrollbar === "auto" && contentHeight > trackHeight;
		if (!this.isScrollbarVisible && !canRevealHiddenAuto) return undefined;
		const minThumbHeight = Math.min(2, trackHeight);
		const thumbHeight = Math.max(
			minThumbHeight,
			Math.min(trackHeight, Math.round((trackHeight * trackHeight) / contentHeight)),
		);
		const maxScrollTop = Math.max(0, contentHeight - trackHeight);
		const maxThumbTop = trackHeight - thumbHeight;
		const thumbOffset = maxScrollTop === 0 ? 0 : Math.round((this.currentScrollTop / maxScrollTop) * maxThumbTop);
		return {
			column: rect.x + rect.width - 1,
			trackTop: rect.y,
			trackHeight,
			thumbTop: rect.y + thumbOffset,
			thumbHeight,
			maxScrollTop,
		};
	}

	setScrollbar(scrollbar: ScrollViewScrollbar): void {
		if (scrollbar === this.currentScrollbar) return;
		this.currentScrollbar = scrollbar;
		if (scrollbar !== "auto") this.hideTransientScrollbar();
		else if (this.scrollbarActive) this.markScrollbarActivity();
		this.requestRenderCallback?.();
	}

	getContentWidth(width: number): number {
		return this.scrollbar === "always" && width > 1 ? width - 1 : width;
	}

	private markScrollbarActivity(): void {
		if (this.scrollbar !== "auto" || this.contentHeight <= this.currentViewportHeight) return;
		this.transientScrollbarVisible = true;
		if (this.scrollbarHideTimer) {
			clearTimeout(this.scrollbarHideTimer);
			this.scrollbarHideTimer = undefined;
		}
		if (this.scrollbarActive) return;
		this.scrollbarHideTimer = setTimeout(() => {
			this.scrollbarHideTimer = undefined;
			this.transientScrollbarVisible = false;
			this.requestRenderCallback?.();
		}, this.scrollbarHideDelayMs);
		this.scrollbarHideTimer.unref();
	}

	private hideTransientScrollbar(): void {
		this.transientScrollbarVisible = false;
		if (!this.scrollbarHideTimer) return;
		clearTimeout(this.scrollbarHideTimer);
		this.scrollbarHideTimer = undefined;
	}

	setScrollbarActive(active: boolean): void {
		if (active === this.scrollbarActive) return;
		this.scrollbarActive = active;
		this.markScrollbarActivity();
		this.requestRenderCallback?.();
	}

	scrollTo(scrollTop: number, options: ScrollViewScrollToOptions = {}): void {
		const requested = Number.isFinite(scrollTop) ? Math.trunc(scrollTop) : this.currentScrollTop;
		const maxScrollTop = Math.max(0, this.contentHeight - this.currentViewportHeight);
		const next = Math.max(0, Math.min(maxScrollTop, requested));
		const nextFollowSuppressedAtEnd = options.disableFollow === true && next === maxScrollTop;
		const nextFollowingEnd = !nextFollowSuppressedAtEnd && this.followEnd && next === maxScrollTop;
		if (
			next === this.currentScrollTop &&
			nextFollowingEnd === this.followingEnd &&
			nextFollowSuppressedAtEnd === this.followSuppressedAtEnd
		) {
			return;
		}
		const moved = next !== this.currentScrollTop;
		this.currentScrollTop = next;
		this.followingEnd = nextFollowingEnd;
		this.followSuppressedAtEnd = nextFollowSuppressedAtEnd;
		if (moved) this.markScrollbarActivity();
		this.requestRenderCallback?.();
	}

	scrollBy(lines: number): number {
		const requested = Number.isFinite(lines) ? Math.trunc(lines) : 0;
		if (requested === 0) return 0;
		const maxScrollTop = Math.max(0, this.contentHeight - this.currentViewportHeight);
		const start = this.followingEnd ? maxScrollTop : this.currentScrollTop;
		const next = Math.max(0, Math.min(maxScrollTop, start + requested));
		const moved = next - start;
		const wasFollowingEnd = this.followingEnd;
		this.currentScrollTop = next;
		this.followingEnd = this.followEnd && next === maxScrollTop;
		this.followSuppressedAtEnd = false;
		if (moved !== 0) this.markScrollbarActivity();
		if (moved !== 0 || this.followingEnd !== wasFollowingEnd) this.requestRenderCallback?.();
		return requested - moved;
	}

	scrollToStart(): void {
		const changed =
			this.currentScrollTop !== 0 ||
			this.followingEnd !== (this.followEnd && this.contentHeight <= this.currentViewportHeight);
		this.currentScrollTop = 0;
		this.followingEnd = this.followEnd && this.contentHeight <= this.currentViewportHeight;
		this.followSuppressedAtEnd = false;
		if (changed) {
			this.markScrollbarActivity();
			this.requestRenderCallback?.();
		}
	}

	scrollToEnd(): void {
		const next = Math.max(0, this.contentHeight - this.currentViewportHeight);
		const changed = this.currentScrollTop !== next || this.followingEnd !== this.followEnd;
		this.currentScrollTop = next;
		this.followingEnd = this.followEnd;
		this.followSuppressedAtEnd = false;
		if (changed) {
			this.markScrollbarActivity();
			this.requestRenderCallback?.();
		}
	}

	/** Keep showing the same rows when the document gains rows above everything it reported before. */
	contentInsertedAbove(rows: number): void {
		if (rows <= 0) return;
		this.currentScrollTop += rows;
		this.selectionController?.shiftRows(rows);
	}

	updateLayout(contentHeight: number, viewportHeight: number, requestRender: () => void): void {
		this.contentHeight = Math.max(0, Math.floor(contentHeight));
		this.currentViewportHeight = Math.max(0, Math.floor(viewportHeight));
		this.requestRenderCallback = requestRender;
		this.selectionContentHeight = this.contentHeight;
		const maxScrollTop = Math.max(0, this.contentHeight - this.currentViewportHeight);
		if (this.followingEnd) this.currentScrollTop = maxScrollTop;
		else this.currentScrollTop = Math.max(0, Math.min(this.currentScrollTop, maxScrollTop));
		if (this.currentScrollTop < maxScrollTop) this.followSuppressedAtEnd = false;
		if (this.followEnd && this.currentScrollTop === maxScrollTop && !this.followSuppressedAtEnd) {
			this.followingEnd = true;
		}
		if (this.contentHeight <= this.currentViewportHeight) this.hideTransientScrollbar();
	}

	override addChild(_component: Component): void {
		throw new Error("ScrollView has exactly one child");
	}

	override removeChild(_component: Component): void {
		throw new Error("ScrollView child cannot be removed");
	}

	override clear(): void {
		throw new Error("ScrollView child cannot be cleared");
	}

	override render(width: number): string[] {
		const contentWidth = this.getContentWidth(width);
		const lines = this.child.render(contentWidth);
		// A view rendered without the layout, e.g. inside an overlay, still maps its selection
		// through the rows it just painted.
		this.renderedContentHeight = lines.length;
		return contentWidth === width ? lines : lines.map((line) => `${line} `);
	}

	[LAYOUT_NODE](): ScrollLayoutNode {
		return { type: "scroll", component: this.child, state: this };
	}
}
