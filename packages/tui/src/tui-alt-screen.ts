import { AltScreenFlashContainer } from "./components/alt-screen-flash.ts";
import { ScrollView } from "./components/scroll-view.ts";
import { getKeybindings } from "./keybindings.ts";
import { isKeyRelease } from "./keys.ts";
import { getLayoutBoxesAt, getScrollViewBox, type LayoutBox, type LayoutFrame, renderLayoutFrame } from "./layout.ts";
import { getLayoutNode } from "./layout-node.ts";
import type { Terminal } from "./terminal.ts";
import {
	deleteAllKittyImages,
	deleteAllKittyPlacements,
	deleteKittyImage,
	getCapabilities,
	getKittyImagePlacement,
	getKittyImagePlacementRows,
	type ImageProtocol,
	isImageLine,
	setCapabilities,
	type TerminalCapabilities,
} from "./terminal-image.ts";
import {
	type Component,
	Container,
	CURSOR_MARKER,
	compositeTuiLine,
	dispatchMouseEvent,
	getComponentParent,
	onComponentDetached,
	retargetMouseEvent,
	type TextSelectionServices,
	TuiBase,
	type TuiMouseButton,
	type TuiMouseDispatchResult,
	type TuiMouseDispatchTarget,
	type TuiMouseEvent,
	type TuiStopOptions,
	VIEWPORT_TUI,
	type ViewportTUI,
} from "./tui.ts";
import { getOsc8LinkAtColumn, sliceByColumn, visibleWidth } from "./utils.ts";
import { WheelScrollAccelerator, type WheelScrollLines } from "./wheel-scroll.ts";

const ENTER_ALT_SCREEN = "\x1b[?1049h";
const EXIT_ALT_SCREEN = "\x1b[?1049l";
const DISABLE_AUTOWRAP = "\x1b[?7l";
const ENABLE_AUTOWRAP = "\x1b[?7h";
const ENABLE_BUTTON_MOTION_MOUSE = "\x1b[?1000h\x1b[?1002h\x1b[?1004h\x1b[?1006h";
const ENABLE_ALL_MOTION_MOUSE = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h";
const DISABLE_MOUSE = "\x1b[?1006l\x1b[?1004l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
const FOCUS_IN = "\x1b[I";
const FOCUS_OUT = "\x1b[O";
const ENABLE_FOCUS_REPORTING = "\x1b[?1004h";
const DISABLE_FOCUS_REPORTING = "\x1b[?1004l";
const BEGIN_SYNCHRONIZED_OUTPUT = "\x1b[?2026h";
const END_SYNCHRONIZED_OUTPUT = "\x1b[?2026l";
const OSC133_ZONE_PREFIX = /^(?:\x1b\]133;[ABC](?:\x07|\x1b\\))+/;
const OSC133_PROMPT_START = /^\x1b\]133;A(?:\x07|\x1b\\)/;
const PAGE_SCROLL_OVERLAP = 4;
const ALT_WHEEL_SCROLL_MULTIPLIER = 5;
const MAX_CACHED_OFFSCREEN_KITTY_IMAGES = 16;
const MAX_CACHED_OFFSCREEN_KITTY_TRANSMISSION_BYTES = 32 * 1024 * 1024;
const MAX_CACHED_OFFSCREEN_KITTY_DECODED_BYTES = 64 * 1024 * 1024;
const DOUBLE_CLICK_INTERVAL_MS = 500;
const COPY_ERROR_FLASH_DURATION_MS = 5000;

interface CachedKittyImage {
	transmissionGeneration: number;
	transmissionBytes: number;
	estimatedDecodedBytes: number;
}

interface SgrMouseEvent {
	button: number;
	x: number;
	y: number;
	release: boolean;
}

interface WheelEvent {
	direction: -1 | 1;
	x: number;
	y: number;
	button: number;
}

export interface TuiAltScreenOptions {
	/**
	 * Logical lines moved for each mouse-wheel event (default: 1). `"auto"` accelerates fast wheel
	 * spins on terminals that send one event per notch. Alt+wheel moves five times as far.
	 */
	wheelScrollLines?: WheelScrollLines;
	/** Capture mouse events for viewport scrolling and application-owned text selection. */
	mouse?: boolean;
	/** Flash text after copying a selection (default: "Copied!"). */
	copySuccessLabel?: string;
	/** Flash text when copying a selection fails without an error message (default: "Copy failed"). */
	copyFailureLabel?: string;
	/** Open an OSC 8 hyperlink activated with a primary-button click. */
	openUrl?: (url: string) => void;
	/** Handle an unmodified secondary-button press for clipboard paste. Currently enabled on Windows only. */
	onRightClickPaste?: () => void;
	/** Automatically copy selected text to the clipboard on mouse release (default: true). */
	copyOnSelect?: boolean;
	/**
	 * Copy selected text to the system clipboard. Return `true` on success, an error message to
	 * display on failure, or `false` for a generic error. When omitted, the selection is copied
	 * via an OSC 52 write.
	 */
	copySelection?: (text: string) => Promise<boolean | string>;
}

/** Alternate-screen TUI with a scrollable, application-owned viewport. */
export class TuiAltScreen extends TuiBase implements ViewportTUI {
	readonly mode = "fullscreen" as const;
	readonly [VIEWPORT_TUI] = true as const;
	private previousScreen: string[] = [];
	private lastDocument: string[] = [];
	private previousScreenWidth = 0;
	private previousScreenHeight = 0;
	private layoutRoot: Component | undefined;
	private currentLayout: LayoutFrame | undefined;
	private readonly implicitDocument: Component;
	private readonly implicitScrollView: ScrollView;
	private readonly flashes: AltScreenFlashContainer;
	private altScreenActive = false;
	private imageProtocol: ImageProtocol = null;
	private savedCapabilities?: TerminalCapabilities;
	private readonly uploadedKittyImages = new Map<number, CachedKittyImage>();
	/** Components the renderer reported the current pointer cell to. */
	private pointerCellComponents: Component[] = [];
	private mouseCapture?: TuiMouseDispatchTarget;
	private unsubscribeSelectionDetach?: () => void;
	/** Gesture routing details of a selection capture, so a click cannot migrate to another pane. */
	private selectionCapture?: {
		target: TuiMouseDispatchTarget;
		root: Component;
		overlayRevision: number;
		visibleOverlays: readonly Component[];
		overlay?: Component;
		overlayBounds?: string;
		layoutOwner?: Component;
		path: Array<{ component: Component; rect: string; clip: string; lineOffset: number }>;
		url?: string;
	};
	/**
	 * Control whose press a selecting pane only observed. The renderer keys that control's
	 * consecutive click count on it, so double and triple clicks keep escalating for the control
	 * itself while the pane selects words and lines beside it.
	 */
	private observedClickTarget?: TuiMouseDispatchTarget;
	private mousePressTarget?: TuiMouseDispatchTarget;
	private mousePressPoint?: { x: number; y: number };
	private mousePressMoved = false;
	private discardMouseGesture = false;
	/** Consecutive click state for controls that own their gesture, i.e. click dispatch, not selection. */
	private lastComponentClick?: {
		timestamp: number;
		count: number;
		component: Component;
		x: number;
		y: number;
	};
	/** Consecutive click state for a click that no component handled on press. */
	private lastScreenClick?: { timestamp: number; count: number; x: number; y: number };
	private pendingScreenClick?: { x: number; y: number };
	private readonly wheelScroll: WheelScrollAccelerator;
	private readonly mouseEnabled: boolean;
	private terminalFocused = true;
	private readonly copySuccessLabel: string;
	private readonly copyFailureLabel: string;
	private readonly openUrl?: (url: string) => void;
	private readonly onRightClickPaste?: () => void;
	private copyOnSelect: boolean;
	private readonly copySelection?: (text: string) => Promise<boolean | string>;
	/** Clipboard services this renderer offers to the panes that own a selection. */
	private readonly selectionServices: TextSelectionServices;

	constructor(
		terminal: Terminal,
		showHardwareCursor?: boolean,
		logDirectory?: string,
		options: TuiAltScreenOptions = {},
	) {
		super(terminal, showHardwareCursor, logDirectory);
		const screen = this;
		const document: Component & { readonly children: Component[] } = {
			render: (width) => super.render(width),
			handleMouse: (event) => super.handleMouse(event),
			// The document is a proxy for this renderer's children, so ownership queries and uncaptured
			// presses reach the controls inside it.
			get children() {
				return screen.children;
			},
			invalidate: () => {
				for (const child of screen.children) child.invalidate();
			},
		};
		this.implicitDocument = document;
		this.implicitScrollView = new ScrollView(this.implicitDocument, { follow: "end" });
		this.flashes = new AltScreenFlashContainer(() => this.requestRender());
		this.wheelScroll = new WheelScrollAccelerator(options.wheelScrollLines ?? 1);
		this.mouseEnabled = options.mouse ?? true;
		this.copySuccessLabel = options.copySuccessLabel ?? "Copied!";
		this.copyFailureLabel = options.copyFailureLabel ?? "Copy failed";
		this.openUrl = options.openUrl;
		this.onRightClickPaste = options.onRightClickPaste;
		this.copyOnSelect = options.copyOnSelect ?? true;
		this.copySelection = options.copySelection;
		this.selectionServices = {
			copy: (text) => this.copyTextToClipboard(text),
			copyOnSelect: () => this.copyOnSelect,
		};
		this.addInputListener((data) => this.handleViewportInput(data));
	}

	get viewportTop(): number {
		return this.getViewportScrollView().scrollTop;
	}

	get isFollowingOutput(): boolean {
		return this.getViewportScrollView().isFollowingEnd;
	}

	get isTerminalFocused(): boolean {
		return this.terminalFocused;
	}

	setWheelScrollLines(lines: WheelScrollLines): void {
		this.wheelScroll.setLines(lines);
	}

	getCopyOnSelect(): boolean {
		return this.copyOnSelect;
	}

	setCopyOnSelect(enabled: boolean): void {
		this.copyOnSelect = enabled;
	}

	/**
	 * Whether any pane in the current frame owns a non-empty text selection. The panes hold the
	 * selection; this only reports what they hold.
	 */
	hasActiveSelection(): boolean {
		return this.getSelectionOwners().some((owner) => owner.getSelectedText?.() !== undefined);
	}

	/** Whether the focused pane, or a selection owner it contains, has a non-empty selection. */
	hasFocusedSelection(): boolean {
		return this.getFocusedSelectionOwner() !== undefined;
	}

	/**
	 * Copy the focused pane's selection through that pane's own clipboard path, and report the outcome
	 * here: the pane may copy through its own service, which does not flash. The renderer keeps no
	 * selection of its own and never falls back to another pane's, so a stale selection in a pane the
	 * user already left is never copied.
	 */
	async copyActiveSelectionToClipboard(): Promise<boolean | string> {
		const owner = this.getFocusedSelectionOwner();
		if (!owner) return false;
		const result = (await owner.copySelectedText?.()) ?? false;
		this.reportCopyResult(result);
		return result;
	}

	/** Drop every pane's text selection, e.g. before the host replaces the transcript. */
	resetTextSelection(): void {
		for (const owner of this.getSelectionOwners()) owner.clearTextSelection?.();
	}

	/** Selection owner that holds the keyboard focus: the focused component or one of its ancestors. */
	private getFocusedSelectionOwner(): Component | undefined {
		let current: Component | undefined = this.getFocusedComponent() ?? undefined;
		while (current) {
			if (current.getSelectedText?.() !== undefined) return current;
			current = getComponentParent(current);
		}
		return undefined;
	}

	/** Components of the current frame that own a text selection. */
	private getSelectionOwners(): Component[] {
		const owners: Component[] = [];
		const visit = (component: Component): void => {
			if (component.getSelectedText) owners.push(component);
			for (const child of (component as { children?: Component[] }).children ?? []) visit(child);
		};
		if (this.currentLayout) visit(this.currentLayout.root.component);
		else visit(this.implicitScrollView);
		return owners;
	}

	/** The lines of the last rendered frame, one per terminal row, as written to the terminal. */
	getScreenLines(): string[] {
		return [...this.previousScreen];
	}

	override setFocus(component: Component | null): void {
		const owner = this.selectionCapture?.target.component;
		if (
			owner &&
			(!component || (!this.containsComponent(owner, component) && !this.containsComponent(component, owner)))
		) {
			this.clearComponentMouseGesture(true);
		}
		super.setFocus(component);
	}

	setLayoutRoot(component: Component | undefined): void {
		if (this.layoutRoot === component) return;
		if (this.selectionCapture) this.clearComponentMouseGesture(true);
		this.layoutRoot = component;
		this.currentLayout = undefined;
		this.requestRender();
	}

	override render(width: number): string[] {
		return this.layoutRoot?.render(width) ?? super.render(width);
	}

	protected override getMountedRoots(): readonly Component[] {
		return this.layoutRoot ? [this.layoutRoot] : this.children;
	}

	/**
	 * Focus traversal skips what the last layout frame did not paint: a layout box with an empty clip
	 * rectangle is scrolled out of its viewport or clipped away, and a stack entry whose `visible`
	 * predicate hides it gets no layout box at all. Components a laid-out component renders itself,
	 * e.g. the children of a Box, have no box of their own and stay reachable through it. Without a
	 * layout root the children render as plain document lines, so the layout hides nothing.
	 */
	protected override getHiddenComponents(): ReadonlySet<Component> | undefined {
		const layout = this.layoutRoot ? this.currentLayout : undefined;
		if (!layout) return undefined;
		const hidden = new Set<Component>();
		const visit = (box: LayoutBox): void => {
			if (box.clip.width <= 0 || box.clip.height <= 0) hidden.add(box.component);
			const node = getLayoutNode(box.component);
			if (node?.type === "vstack" || node?.type === "hstack") {
				const laidOut = new Set(box.children.map((child) => child.component));
				for (const entry of node.entries) {
					if (!laidOut.has(entry.component)) hidden.add(entry.component);
				}
			}
			for (const child of box.children) visit(child);
		};
		visit(layout.root);
		return hidden;
	}

	/** Scroll view the viewport keys and transcript search operate on: the first one the layout paints. */
	private getViewportScrollView(): ScrollView {
		return this.currentLayout?.scrollView ?? this.implicitScrollView;
	}

	protected override beforeTerminalStart(): void {
		this.terminalFocused = true;
		this.pointerCellComponents = [];
		this.flashes.dispose();
		this.altScreenActive = true;
		const capabilities = getCapabilities();
		this.imageProtocol = capabilities.images;
		this.uploadedKittyImages.clear();
		if (capabilities.images === "iterm2") {
			this.savedCapabilities = capabilities;
			setCapabilities({ ...capabilities, images: null });
			this.invalidate();
		}
		this.lastDocument = [];
		this.clearComponentMouseGesture(true);
		this.discardMouseGesture = false;
		this.lastComponentClick = undefined;
		this.lastScreenClick = undefined;
		this.pendingScreenClick = undefined;
		this.resetRenderState();
		const term = process.env.TERM?.toLowerCase() ?? "";
		// Multiplexers can lag when every pointer movement is forwarded. Button-motion
		// tracking preserves clicks, wheel events, selections, and scrollbar dragging.
		const mouseSequence =
			process.env.TMUX !== undefined ||
			process.env.ZELLIJ !== undefined ||
			process.env.STY !== undefined ||
			term.startsWith("tmux") ||
			term.startsWith("screen")
				? ENABLE_BUTTON_MOTION_MOUSE
				: ENABLE_ALL_MOTION_MOUSE;
		this.terminal.write(
			`${ENTER_ALT_SCREEN}${DISABLE_AUTOWRAP}${this.mouseEnabled ? mouseSequence : ""}${ENABLE_FOCUS_REPORTING}\x1b[2J\x1b[H\x1b[?25l`,
		);
	}

	protected override beforeTerminalStop(_options: TuiStopOptions): void {
		this.pointerCellComponents = [];
		this.clearComponentMouseGesture(true);
		this.flashes.dispose();
		if (!this.altScreenActive) return;
		this.terminal.write(
			`${BEGIN_SYNCHRONIZED_OUTPUT}${this.deleteKittyImages()}${this.mouseEnabled ? DISABLE_MOUSE : DISABLE_FOCUS_REPORTING}${ENABLE_AUTOWRAP}${END_SYNCHRONIZED_OUTPUT}`,
		);
		this.uploadedKittyImages.clear();
	}

	protected override afterTerminalStop(options: TuiStopOptions): void {
		if (!this.altScreenActive) return;
		this.altScreenActive = false;
		if (options.preserveScreen) {
			this.terminal.write(`${BEGIN_SYNCHRONIZED_OUTPUT}${EXIT_ALT_SCREEN}\x1b[?25h${END_SYNCHRONIZED_OUTPUT}`);
		} else {
			const width = Math.max(1, this.terminal.columns);
			const documentLines = this.resolveFakeCursors(this.render(width)).map((line) =>
				line.replace(OSC133_ZONE_PREFIX, ""),
			);
			this.lastDocument = this.applyLineResets(documentLines.map((line) => line.replaceAll(CURSOR_MARKER, ""))).map(
				(line) => (isImageLine(line) || visibleWidth(line) <= width ? line : sliceByColumn(line, 0, width, true)),
			);
			let buffer = `${BEGIN_SYNCHRONIZED_OUTPUT}${EXIT_ALT_SCREEN}${DISABLE_AUTOWRAP}`;
			for (let row = 0; row < this.lastDocument.length; row++) {
				if (row > 0) buffer += "\r\n";
				buffer += `\r\x1b[2K${this.lastDocument[row] ?? ""}`;
			}
			buffer += `\x1b[0m${ENABLE_AUTOWRAP}\r\n\x1b[?25h${END_SYNCHRONIZED_OUTPUT}`;
			this.terminal.write(buffer);
		}
		if (this.savedCapabilities) {
			setCapabilities(this.savedCapabilities);
			this.savedCapabilities = undefined;
		}
	}

	protected override getExitRestorePrefix(): string {
		const prefix = super.getExitRestorePrefix();
		if (!this.altScreenActive) return prefix;
		return `${END_SYNCHRONIZED_OUTPUT}${this.mouseEnabled ? DISABLE_MOUSE : DISABLE_FOCUS_REPORTING}${ENABLE_AUTOWRAP}${prefix}`;
	}

	protected override getExitRestoreSuffix(): string {
		// Kitty keyboard flags are per screen, so the terminal pops them before the alternate screen is left.
		return `${super.getExitRestoreSuffix()}${this.altScreenActive ? `${EXIT_ALT_SCREEN}\x1b[?25h` : ""}`;
	}

	private deleteKittyImages(): string {
		return this.imageProtocol === "kitty" ? deleteAllKittyImages() : "";
	}

	private prepareKittyScreen(screen: string[]): { lines: string[]; evictedImageDeletion: string } {
		const visibleImageIds = new Set<number>();
		const lines = screen.map((line) => {
			const placement = getKittyImagePlacement(line);
			if (!placement) return line;
			visibleImageIds.add(placement.imageId);

			const cachedImage = this.uploadedKittyImages.get(placement.imageId);
			const nextCachedImage = {
				transmissionGeneration: placement.transmissionGeneration,
				transmissionBytes: placement.transmissionBytes,
				estimatedDecodedBytes: placement.estimatedDecodedBytes,
			};
			if (cachedImage) this.uploadedKittyImages.delete(placement.imageId);
			this.uploadedKittyImages.set(placement.imageId, nextCachedImage);

			return cachedImage?.transmissionGeneration === placement.transmissionGeneration
				? placement.replacementLine
				: line;
		});

		let cachedOffscreenImageCount = 0;
		let cachedOffscreenTransmissionBytes = 0;
		let cachedOffscreenDecodedBytes = 0;
		for (const [imageId, cachedImage] of this.uploadedKittyImages) {
			if (visibleImageIds.has(imageId)) continue;
			cachedOffscreenImageCount += 1;
			cachedOffscreenTransmissionBytes += cachedImage.transmissionBytes;
			cachedOffscreenDecodedBytes += cachedImage.estimatedDecodedBytes;
		}

		let evictedImageDeletion = "";
		for (const [imageId, cachedImage] of this.uploadedKittyImages) {
			if (
				cachedOffscreenImageCount <= MAX_CACHED_OFFSCREEN_KITTY_IMAGES &&
				cachedOffscreenTransmissionBytes <= MAX_CACHED_OFFSCREEN_KITTY_TRANSMISSION_BYTES &&
				cachedOffscreenDecodedBytes <= MAX_CACHED_OFFSCREEN_KITTY_DECODED_BYTES
			) {
				break;
			}
			if (visibleImageIds.has(imageId)) continue;
			evictedImageDeletion += deleteKittyImage(imageId);
			this.uploadedKittyImages.delete(imageId);
			cachedOffscreenImageCount -= 1;
			cachedOffscreenTransmissionBytes -= cachedImage.transmissionBytes;
			cachedOffscreenDecodedBytes -= cachedImage.estimatedDecodedBytes;
		}
		return { lines, evictedImageDeletion };
	}

	protected override resetRenderState(): void {
		this.previousScreen = [];
		this.previousScreenWidth = 0;
		this.previousScreenHeight = 0;
		this.currentLayout = undefined;
	}

	scrollBy(lines: number): void {
		this.getViewportScrollView().scrollBy(lines);
		this.requestRender();
	}

	scrollToTop(): void {
		this.getViewportScrollView().scrollToStart();
		this.requestRender();
	}

	scrollToBottom(): void {
		this.getViewportScrollView().scrollToEnd();
		this.requestRender();
	}

	private scrollToPrompt(direction: -1 | 1): void {
		if (!this.currentLayout) return;
		const scrollView = this.getViewportScrollView();
		const lines = getScrollViewBox(this.currentLayout, scrollView)?.scrollContentLines;
		if (!lines) return;

		for (let row = scrollView.scrollTop + direction; row >= 0 && row < lines.length; row += direction) {
			if (!OSC133_PROMPT_START.test(lines[row] ?? "")) continue;
			scrollView.scrollTo(row);
			this.requestRender();
			return;
		}
	}

	/** Show a transient message in the alternate-screen flash stack. */
	flash(message: string, durationMs?: number): void {
		this.flashes.flash(message, durationMs);
	}

	protected override overlayChanged(): void {
		super.overlayChanged();
		if (this.selectionCapture) this.clearComponentMouseGesture(true);
	}

	private clearComponentMouseGesture(cancelSelection = false): void {
		if (cancelSelection && this.selectionCapture) {
			this.discardMouseGesture = true;
			this.selectionCapture.target.component.cancelMouseGesture?.();
		}
		this.unsubscribeSelectionDetach?.();
		this.unsubscribeSelectionDetach = undefined;
		this.selectionCapture = undefined;
		this.observedClickTarget = undefined;
		this.mouseCapture = undefined;
		this.mousePressTarget = undefined;
		this.mousePressPoint = undefined;
		this.mousePressMoved = false;
	}

	private handleViewportInput(data: string): { consume?: boolean } | undefined {
		if (data === FOCUS_OUT) {
			this.terminalFocused = false;
			// A pane that loses ownership drops the gesture it was observing and the selection that
			// gesture drew; a completed selection stays with its pane.
			const owner = this.selectionCapture?.target.component;
			const hadVisibleSelection = owner?.getSelectedText?.() !== undefined;
			this.updatePointerCell(undefined);
			this.clearComponentMouseGesture(true);
			this.lastComponentClick = undefined;
			this.lastScreenClick = undefined;
			this.pendingScreenClick = undefined;
			if (hadVisibleSelection && owner?.getSelectedText?.() === undefined) this.requestRender();
			return { consume: true };
		}
		if (data === FOCUS_IN) {
			this.terminalFocused = true;
			return { consume: true };
		}

		const wheelEvent = this.parseWheelEvent(data);
		if (wheelEvent) {
			const lines = this.wheelScroll.next(wheelEvent.direction, performance.now());
			// SGR mouse button codes use bit 3 (value 8) for the Alt modifier.
			const wheelDelta =
				wheelEvent.direction * ((wheelEvent.button & 8) !== 0 ? lines * ALT_WHEEL_SCROLL_MULTIPLIER : lines);
			const event = this.createMouseEvent("wheel", wheelEvent.button, wheelEvent.x, wheelEvent.y, { wheelDelta });
			const overlay = this.dispatchMouseToOverlay(event);
			// An overlay that does not consume the wheel leaves it to what it covers.
			const result = overlay.result ?? this.dispatchMouseToLayout(event);
			this.updatePointerCell({ x: wheelEvent.x, y: wheelEvent.y });
			if (result) {
				if (this.applyMouseDispatchResult(event, result)) this.requestRender();
			}
			return { consume: true };
		}
		const mouseEvent = this.parseSgrMouseEvent(data);
		if (mouseEvent) {
			this.handleMouseEvent(mouseEvent);
			return { consume: true };
		}
		if (this.isMouseSequence(data)) return { consume: true };

		const keybindings = getKeybindings();
		const isRelease = isKeyRelease(data);
		// A focused overlay owns the keyboard unless it opted into passing the viewport keys through.
		if (this.isOverlayFocused() && !this.focusedOverlayPassesViewportKeys()) return undefined;
		if (keybindings.matches(data, "tui.altScreen.pageUp")) {
			if (!isRelease) {
				this.scrollBy(-Math.max(1, this.getViewportScrollView().viewportHeight - PAGE_SCROLL_OVERLAP));
			}
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.pageDown")) {
			if (!isRelease) {
				this.scrollBy(Math.max(1, this.getViewportScrollView().viewportHeight - PAGE_SCROLL_OVERLAP));
			}
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.halfPageUp")) {
			if (!isRelease) this.scrollBy(-Math.max(1, Math.floor(this.getViewportScrollView().viewportHeight / 2)));
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.halfPageDown")) {
			if (!isRelease) this.scrollBy(Math.max(1, Math.floor(this.getViewportScrollView().viewportHeight / 2)));
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.lineUp")) {
			if (!isRelease) this.scrollBy(-1);
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.lineDown")) {
			if (!isRelease) this.scrollBy(1);
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.previousPrompt")) {
			if (!isRelease) this.scrollToPrompt(-1);
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.nextPrompt")) {
			if (!isRelease) this.scrollToPrompt(1);
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.top")) {
			if (!isRelease) this.scrollToTop();
			return { consume: true };
		}
		if (keybindings.matches(data, "tui.altScreen.bottom")) {
			if (!isRelease) this.scrollToBottom();
			return { consume: true };
		}
		return undefined;
	}

	private decodeMouseButton(button: number): TuiMouseButton {
		switch (button & 3) {
			case 0:
				return "left";
			case 1:
				return "middle";
			case 2:
				return "right";
			default:
				return "none";
		}
	}

	private createMouseEvent(
		type: TuiMouseEvent["type"],
		button: number,
		x: number,
		y: number,
		extra: Partial<Pick<TuiMouseEvent, "wheelDelta" | "clickCount">> = {},
	): TuiMouseEvent {
		return {
			type,
			button: type === "wheel" ? "none" : this.decodeMouseButton(button),
			x,
			y,
			screenX: x,
			screenY: y,
			width: Math.max(1, this.terminal.columns),
			height: Math.max(1, this.terminal.rows),
			shift: (button & 4) !== 0,
			alt: (button & 8) !== 0,
			ctrl: (button & 16) !== 0,
			...(extra.wheelDelta === undefined ? {} : { wheelDelta: extra.wheelDelta }),
			...(extra.clickCount === undefined ? {} : { clickCount: extra.clickCount }),
		};
	}

	private dispatchMouseToLayout(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (!this.currentLayout) return undefined;
		const visited = new Set<Component>();
		const boxes = getLayoutBoxesAt(this.currentLayout, event.screenX, event.screenY);
		let wheelDelta = event.wheelDelta;
		for (const box of boxes) {
			if (visited.has(box.component)) continue;
			if (getLayoutNode(box.component) && box.component.handleMouse === Container.prototype.handleMouse) continue;
			visited.add(box.component);
			const result = dispatchMouseEvent(box.component, {
				...event,
				...(wheelDelta === undefined ? {} : { wheelDelta }),
				x: event.screenX - box.rect.x,
				y: event.screenY - box.rect.y + (box.lineOffset ?? 0),
				width: box.rect.width,
				height: box.rect.height + (box.lineOffset ?? 0),
			});
			if (!result) continue;
			if (result.wheelDelta !== undefined && result.wheelDelta !== 0) {
				// The component left part of the wheel delta for the components around it.
				wheelDelta = result.wheelDelta;
				continue;
			}
			return result;
		}
		return undefined;
	}

	/**
	 * Report the pointer cell to the components under it and clear the ones it left, so components
	 * that show hover state, e.g. a scrollbar, stay in sync without knowing about each other.
	 */
	private updatePointerCell(cell: { x: number; y: number } | undefined): void {
		const next: Component[] = [];
		const overlayComponent = cell === undefined ? undefined : this.getTopmostOverlayComponentAt(cell.x, cell.y);
		if (overlayComponent !== undefined && cell !== undefined) {
			// The topmost overlay owns pointer feedback over its own rectangle.
			next.push(overlayComponent);
			overlayComponent.setPointerCell?.({ x: cell.x, y: cell.y });
		} else if (cell !== undefined && this.currentLayout) {
			for (const box of getLayoutBoxesAt(this.currentLayout, cell.x, cell.y)) {
				const component = box.component;
				if (!component.setPointerCell || next.includes(component)) continue;
				next.push(component);
				component.setPointerCell({ x: cell.x, y: cell.y });
			}
		}
		for (const component of this.pointerCellComponents) {
			if (!next.includes(component)) component.setPointerCell?.(undefined);
		}
		this.pointerCellComponents = next;
	}

	/** Component of the topmost visible overlay under the given screen cell. */
	private getTopmostOverlayComponentAt(x: number, y: number): Component | undefined {
		for (let index = this.renderedOverlayLayouts.length - 1; index >= 0; index--) {
			const layout = this.renderedOverlayLayouts[index]!;
			if (x < layout.col || x >= layout.col + layout.width) continue;
			if (y < layout.row || y >= layout.row + layout.height) continue;
			return layout.entry.component;
		}
		return undefined;
	}

	private applyMouseDispatchResult(event: TuiMouseEvent, result: TuiMouseDispatchResult): boolean {
		const focusTarget = this.resolveMouseFocusTarget(result.focusTarget ?? result.target.component);
		const focusChanged = result.focus === true && this.getFocusedComponent() !== focusTarget;
		if (result.focus) this.setFocus(focusTarget);
		if (result.capture) this.mouseCapture = result.target;
		return (
			result.render ??
			(focusChanged ||
				event.type === "press" ||
				event.type === "click" ||
				event.type === "drag" ||
				event.type === "wheel")
		);
	}

	private dispatchMouseToTarget(
		event: TuiMouseEvent,
		target: TuiMouseDispatchTarget,
	): TuiMouseDispatchResult | undefined {
		return dispatchMouseEvent(target.component, retargetMouseEvent(event, target));
	}

	/**
	 * Consecutive click count for a control that owns its gesture. This is click dispatch, not
	 * selection state: the control sees 1, 2, 3 while the pane beside it selects words and lines.
	 */
	private getComponentClickCount(target: TuiMouseDispatchTarget, x: number, y: number): number {
		const now = Date.now();
		const previous = this.lastComponentClick;
		const count =
			previous &&
			now - previous.timestamp <= DOUBLE_CLICK_INTERVAL_MS &&
			previous.component === target.component &&
			previous.x === x &&
			previous.y === y
				? (previous.count % 3) + 1
				: 1;
		this.lastComponentClick = { timestamp: now, count, component: target.component, x, y };
		return count;
	}

	/** Consecutive click count for a click that no component handled on press. */
	private getScreenClickCount(x: number, y: number): number {
		const now = Date.now();
		const previous = this.lastScreenClick;
		const count =
			previous && now - previous.timestamp <= DOUBLE_CLICK_INTERVAL_MS && previous.x === x && previous.y === y
				? (previous.count % 3) + 1
				: 1;
		this.lastScreenClick = { timestamp: now, count, x, y };
		return count;
	}

	/**
	 * Capture the hit path, so a later click cannot migrate to a different pane or child. Only the
	 * starting box's own geometry is pinned: the boxes inside it, e.g. a scrolling transcript
	 * document, move on their own while the pane stays where it was.
	 */
	private beginSelectionCapture(target: TuiMouseDispatchTarget, x: number, y: number): void {
		const overlay = this.getTopmostOverlayComponentAt(x, y);
		const root: Component = overlay ?? this.layoutRoot ?? this.implicitScrollView;
		const boxes = overlay || !this.currentLayout ? [] : getLayoutBoxesAt(this.currentLayout, x, y);
		const ownerIndex = boxes.findIndex((box) => this.containsComponent(box.component, target.component));
		const path =
			ownerIndex < 0
				? []
				: boxes.slice(0, ownerIndex + 1).map((box) => ({
						component: box.component,
						rect: JSON.stringify(box.rect),
						clip: JSON.stringify(box.clip),
						lineOffset: box.lineOffset ?? 0,
					}));
		this.unsubscribeSelectionDetach = onComponentDetached(target.component, () =>
			this.clearComponentMouseGesture(true),
		);
		this.selectionCapture = {
			target,
			root,
			overlayRevision: this.overlayRevision,
			visibleOverlays: this.visibleOverlayComponents(),
			...(overlay
				? {
						overlay,
						overlayBounds: JSON.stringify(
							this.renderedOverlayLayouts.find((layout) => layout.entry.component === overlay)?.entry.bounds,
						),
					}
				: {}),
			...(ownerIndex < 0 ? {} : { layoutOwner: boxes[ownerIndex]!.component }),
			path,
			url: getOsc8LinkAtColumn(this.previousScreen[y] ?? "", x),
		};
	}

	private selectionCaptureIsMounted(): boolean {
		const capture = this.selectionCapture;
		if (!capture || capture.overlayRevision !== this.overlayRevision) return false;
		const visible = this.visibleOverlayComponents();
		if (
			visible.length !== capture.visibleOverlays.length ||
			visible.some((component, index) => component !== capture.visibleOverlays[index])
		)
			return false;
		if (capture.overlay) return this.containsComponent(capture.overlay, capture.target.component);
		if ((this.layoutRoot ?? this.implicitScrollView) !== capture.root) return false;
		return capture.target.component === this.implicitScrollView || this.isComponentMounted(capture.target.component);
	}

	/**
	 * Re-hit only the original selection owner's subtree, never another pane. The stored hit path
	 * pins the geometry, so content that changed inside the pane, e.g. a streaming transcript, still
	 * receives the click instead of cancelling it.
	 */
	private dispatchSelectionClick(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const capture = this.selectionCapture;
		if (!capture || !this.selectionCaptureIsMounted()) return undefined;
		if (capture.overlay) {
			if (this.getTopmostOverlayComponentAt(event.screenX, event.screenY) !== capture.overlay) return undefined;
			const bounds = this.renderedOverlayLayouts.find((layout) => layout.entry.component === capture.overlay)?.entry
				.bounds;
			if (JSON.stringify(bounds) !== capture.overlayBounds) return undefined;
			if (this.openSelectionUrl(capture.url)) return undefined;
			const owner = capture.target.component;
			if (!(owner instanceof Container)) return this.dispatchMouseToTarget(event, capture.target);
			const local = retargetMouseEvent(event, capture.target);
			return (
				Container.prototype.handleMouse.call(
					owner,
					owner instanceof ScrollView
						? { ...local, y: local.y + owner.scrollTop, height: local.height + owner.scrollTop }
						: local,
				) ?? this.dispatchMouseToTarget(event, capture.target)
			);
		}
		if (!this.currentLayout || this.getTopmostOverlayComponentAt(event.screenX, event.screenY)) return undefined;
		const boxes = getLayoutBoxesAt(this.currentLayout, event.screenX, event.screenY);
		const ownerIndex = boxes.findIndex((box) => box.component === capture.layoutOwner);
		if (ownerIndex < 0 || ownerIndex + 1 !== capture.path.length) return undefined;
		for (let index = 0; index <= ownerIndex; index++) {
			if (boxes[index]?.component !== capture.path[index]?.component) return undefined;
		}
		// Only the pane the gesture started in has to stay put. The document inside it may scroll or
		// grow while the turn streams, and the click must still reach the pane.
		const ownerBox = boxes[ownerIndex];
		const ownerPath = capture.path[ownerIndex];
		if (
			!ownerBox ||
			!ownerPath ||
			JSON.stringify(ownerBox.rect) !== ownerPath.rect ||
			JSON.stringify(ownerBox.clip) !== ownerPath.clip ||
			(ownerBox.lineOffset ?? 0) !== ownerPath.lineOffset
		)
			return undefined;
		if (this.openSelectionUrl(capture.url)) return undefined;
		if (capture.layoutOwner !== capture.target.component) return this.dispatchMouseToTarget(event, capture.target);
		for (const box of boxes.slice(0, ownerIndex + 1)) {
			if (getLayoutNode(box.component) && box.component.handleMouse === Container.prototype.handleMouse) continue;
			const result = dispatchMouseEvent(box.component, {
				...event,
				x: event.screenX - box.rect.x,
				y: event.screenY - box.rect.y + (box.lineOffset ?? 0),
				width: box.rect.width,
				height: box.rect.height + (box.lineOffset ?? 0),
			});
			if (result) return result;
		}
		return undefined;
	}

	private openSelectionUrl(url: string | undefined): boolean {
		if (!url || !this.openUrl) return false;
		try {
			this.openUrl(url);
		} catch {
			// URL activation is best-effort.
		}
		return true;
	}

	/**
	 * Offer a press no component captured to the innermost pane under the pointer, so that pane can
	 * observe the gesture for its own selection. The panes in the hit path are exactly the ones the
	 * press travelled through, so a neighbouring pane can never take the gesture.
	 */
	private dispatchUncapturedPress(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		if (!this.currentLayout) return undefined;
		for (const box of getLayoutBoxesAt(this.currentLayout, event.screenX, event.screenY)) {
			if (!box.component.handleUncapturedPress) continue;
			const local = {
				...event,
				x: event.screenX - box.rect.x,
				y: event.screenY - box.rect.y,
				width: box.rect.width,
				height: box.rect.height,
			};
			const result = box.component.handleUncapturedPress(local);
			if (!result || (!result.handled && !result.capture && !result.focus)) continue;
			if ("target" in result) return result as TuiMouseDispatchResult;
			return {
				...result,
				handled: true,
				target: {
					component: box.component,
					originX: box.rect.x,
					originY: box.rect.y,
					width: box.rect.width,
					height: box.rect.height,
				},
			};
		}
		return undefined;
	}

	private handleMouseEvent(raw: SgrMouseEvent): void {
		this.routeMouseEvent(raw);
		this.updatePointerCell({ x: raw.x, y: raw.y });
	}

	private routeMouseEvent(raw: SgrMouseEvent): void {
		const isMotion = (raw.button & 32) !== 0;
		const type: TuiMouseEvent["type"] = raw.release
			? "release"
			: isMotion
				? this.decodeMouseButton(raw.button) === "none"
					? "move"
					: "drag"
				: "press";
		const event = this.createMouseEvent(type, raw.button, raw.x, raw.y);

		if (this.discardMouseGesture) {
			if (type === "press" || type === "release") this.discardMouseGesture = false;
			if (type !== "press") return;
		}
		if (this.mouseCapture || this.mousePressTarget) {
			const target = this.mouseCapture ?? this.mousePressTarget!;
			if (this.selectionCapture && !this.selectionCaptureIsMounted()) {
				this.clearComponentMouseGesture(true);
				if (raw.release) this.discardMouseGesture = false;
				return;
			}
			if (
				// A pressed motion report belongs to the selection gesture, and a pointer that changed
				// cell is movement for any capture.
				(this.selectionCapture && (type === "drag" || type === "move")) ||
				(this.mousePressPoint && (raw.x !== this.mousePressPoint.x || raw.y !== this.mousePressPoint.y))
			) {
				this.mousePressMoved = true;
				this.lastComponentClick = undefined;
			}
			let render = false;
			const selectionCapture = this.selectionCapture;
			const observedClickTarget = this.observedClickTarget;
			const targetResult = this.dispatchMouseToTarget(event, target);
			if (targetResult) render = this.applyMouseDispatchResult(event, targetResult);
			if (raw.release) {
				const stationary =
					!this.mousePressMoved && this.mousePressPoint?.x === raw.x && this.mousePressPoint.y === raw.y;
				if (stationary && selectionCapture && this.selectionCapture === selectionCapture) {
					if (observedClickTarget) {
						// The pane only observed a press a component already handled, so the renderer keeps
						// that control's click counting and dispatches the click down the same hit path.
						const clickEvent = this.createMouseEvent("click", raw.button, raw.x, raw.y, {
							clickCount: this.getComponentClickCount(observedClickTarget, raw.x, raw.y),
						});
						const clickResult = this.dispatchSelectionClick(clickEvent);
						if (clickResult) {
							render = this.applyMouseDispatchResult(clickEvent, clickResult) || render;
							selectionCapture.target.component.clearTextSelection?.();
						} else if (this.copyOnSelect) {
							void this.copyCaptureSelection(selectionCapture.target.component);
						}
					} else if (targetResult?.selectionClick === true) {
						const clickEvent = this.createMouseEvent("click", raw.button, raw.x, raw.y, { clickCount: 1 });
						const clickResult = this.dispatchSelectionClick(clickEvent);
						if (clickResult) render = this.applyMouseDispatchResult(clickEvent, clickResult) || render;
					}
				} else if (stationary && !selectionCapture) {
					const clickEvent = this.createMouseEvent("click", raw.button, raw.x, raw.y, {
						clickCount: this.getComponentClickCount(target, raw.x, raw.y),
					});
					const clickResult = this.dispatchMouseToTarget(clickEvent, target);
					if (clickResult) render = this.applyMouseDispatchResult(clickEvent, clickResult) || render;
				}
				this.clearComponentMouseGesture();
				this.discardMouseGesture = false;
			}
			if (render) this.requestRender();
			return;
		}

		const overlay = this.dispatchMouseToOverlay(event);

		const result = overlay.result ?? (overlay.hit ? undefined : this.dispatchMouseToLayout(event));
		if (result) {
			const render = this.applyMouseDispatchResult(event, result);
			if (render) this.requestRender();
			if (type === "press") {
				// Only an explicit capture owns the rest of the gesture. A press that merely reports
				// handled or asks for keyboard focus leaves the press unlatched, so the containing pane
				// can observe the gesture for its own selection.
				if (result.capture === true) {
					if (result.selectionCapture) this.beginSelectionCapture(result.target, raw.x, raw.y);
					this.mousePressTarget = result.target;
					this.mousePressPoint = { x: raw.x, y: raw.y };
					this.mousePressMoved = false;
					return;
				}
				const pane = overlay.hit ? undefined : this.dispatchUncapturedPress(event);
				if (pane?.capture) {
					this.applyMouseDispatchResult(event, pane);
					if (pane.selectionCapture) this.beginSelectionCapture(pane.target, raw.x, raw.y);
					// An observed press leaves its click to the descendant that already handled it.
					this.observedClickTarget = pane.selectionObserve ? result.target : undefined;
					this.mousePressTarget = pane.target;
					this.mousePressPoint = { x: raw.x, y: raw.y };
					this.mousePressMoved = false;
					this.requestRender();
				}
			}
			return;
		}

		if (this.handleRightClickPaste(raw)) return;
		// Nothing claimed the press. A stationary release is still a click for whatever is under the
		// pointer, e.g. a region that only reacts to clicks.
		if (type === "press") this.pendingScreenClick = { x: raw.x, y: raw.y };
		else if (type === "release") {
			const pending = this.pendingScreenClick;
			this.pendingScreenClick = undefined;
			if (pending?.x === raw.x && pending.y === raw.y) {
				const clickEvent = this.createMouseEvent("click", raw.button, raw.x, raw.y, {
					clickCount: this.getScreenClickCount(raw.x, raw.y),
				});
				const clickOverlay = this.dispatchMouseToOverlay(clickEvent);
				const clickResult =
					clickOverlay.result ?? (clickOverlay.hit ? undefined : this.dispatchMouseToLayout(clickEvent));
				if (clickResult && this.applyMouseDispatchResult(clickEvent, clickResult)) this.requestRender();
			}
		}
	}

	private parseWheelEvent(data: string): WheelEvent | undefined {
		const sgr = /^\x1b\[<(\d+);(\d+);(\d+)[Mm]$/.exec(data);
		if (sgr) {
			const button = Number.parseInt(sgr[1], 10);
			if ((button & 64) === 0) return undefined;
			const direction = button & 3;
			if (direction !== 0 && direction !== 1) return undefined;
			return {
				direction: direction === 0 ? -1 : 1,
				x: Number.parseInt(sgr[2], 10) - 1,
				y: Number.parseInt(sgr[3], 10) - 1,
				button,
			};
		}
		if (data.length === 6 && data.startsWith("\x1b[M")) {
			const button = data.charCodeAt(3) - 32;
			if ((button & 64) === 0) return undefined;
			const direction = button & 3;
			if (direction !== 0 && direction !== 1) return undefined;
			return {
				direction: direction === 0 ? -1 : 1,
				x: data.charCodeAt(4) - 33,
				y: data.charCodeAt(5) - 33,
				button,
			};
		}
		return undefined;
	}

	private parseSgrMouseEvent(data: string): SgrMouseEvent | undefined {
		const match = /^\x1b\[<(\d+);(\d+);(\d+)([Mm])$/.exec(data);
		if (!match) return undefined;
		return {
			button: Number.parseInt(match[1], 10),
			x: Number.parseInt(match[2], 10) - 1,
			y: Number.parseInt(match[3], 10) - 1,
			release: match[4] === "m",
		};
	}

	private handleRightClickPaste(event: SgrMouseEvent): boolean {
		if (
			!this.onRightClickPaste ||
			process.platform !== "win32" ||
			process.env.TERM_PROGRAM?.toLowerCase() === "vscode" ||
			event.release ||
			event.button !== 2
		) {
			return false;
		}
		try {
			this.onRightClickPaste();
		} catch {
			// Clipboard paste is best-effort.
		}
		return true;
	}

	/**
	 * Copy text using the configured clipboard and feedback path. Panes call it through the services
	 * this renderer injects, so every selection owner copies the same way.
	 */
	async copyTextToClipboard(text: string): Promise<boolean | string> {
		// Prefer an injected clipboard implementation (native clipboard + platform tools with a
		// verified success path) when the host app provides one. A bare OSC 52 write can show
		// "Copied!" while leaving the system clipboard untouched (e.g. macOS Terminal.app, tmux
		// without OSC 52 clipboard passthrough), so only report success when it actually copies.
		if (this.copySelection) {
			const result = await this.copySelection(text);
			this.reportCopyResult(result);
			return result;
		}
		this.terminal.write(`\x1b]52;c;${Buffer.from(text).toString("base64")}\x07`);
		this.flash(this.copySuccessLabel);
		return true;
	}

	/**
	 * Flash the outcome of a copy: the success label, the clipboard's own error message, or the generic
	 * failure label when a pane reported `false` or nothing at all. A pane can copy through its own
	 * clipboard path instead of this renderer's services, so a result the renderer asked for must
	 * always be reported here rather than silently dropped.
	 */
	private reportCopyResult(result: boolean | string | undefined): void {
		const ok = result === true;
		const message = ok
			? this.copySuccessLabel
			: typeof result === "string" && result.length > 0
				? result
				: this.copyFailureLabel;
		this.flash(message, ok ? undefined : COPY_ERROR_FLASH_DURATION_MS);
	}

	/** Copy the selection a pane observed a click on, and report its outcome. */
	private async copyCaptureSelection(component: Component): Promise<void> {
		this.reportCopyResult((await component.copySelectedText?.()) ?? false);
	}

	private isMouseSequence(data: string): boolean {
		return /^\x1b\[<\d+;\d+;\d+[Mm]$/.test(data) || (data.length === 6 && data.startsWith("\x1b[M"));
	}

	private compositeFlashes(screen: string[], width: number, height: number): string[] {
		const flashLines = this.flashes.render(width).slice(-height);
		if (flashLines.length === 0) return screen;
		const result = [...screen];
		while (result.length < height) result.push("");
		for (let row = 0; row < flashLines.length; row++) {
			const line = flashLines[row]!;
			const flashWidth = visibleWidth(line);
			if (flashWidth === 0) continue;
			result[row] = compositeTuiLine(result[row] ?? "", line, width - flashWidth, flashWidth, width);
		}
		return result;
	}

	/**
	 * Offer this renderer's clipboard services to every pane that owns a selection. A pane that the
	 * host already configured keeps its own services, so local and remote copy paths survive.
	 */
	private injectSelectionServices(box: LayoutBox): void {
		box.component.adoptTextSelectionServices?.(this.selectionServices);
		for (const child of box.children) this.injectSelectionServices(child);
	}

	protected override doRender(): void {
		if (this.stopped || !this.altScreenActive) return;
		const width = Math.max(1, this.terminal.columns);
		const height = Math.max(1, this.terminal.rows);
		const root = this.layoutRoot ?? this.implicitScrollView;
		const nextLayout = renderLayoutFrame(root, width, height, () => this.requestRender());
		this.injectSelectionServices(nextLayout.root);
		if (this.selectionCapture && !this.selectionCapture.overlay) {
			const findOwner = (box: LayoutBox): boolean =>
				(box.component === this.selectionCapture?.layoutOwner && box.clip.width > 0 && box.clip.height > 0) ||
				box.children.some(findOwner);
			if (!findOwner(nextLayout.root)) this.clearComponentMouseGesture(true);
		}
		// Resolve fake cursors before highlighting and compositing, which only track SGR codes
		let screen = this.resolveFakeCursors(nextLayout.lines.map((line) => line.replace(OSC133_ZONE_PREFIX, "")));
		screen = this.compositeOverlays(screen, width, height);
		if (screen.length > height) screen = screen.slice(screen.length - height);
		screen = this.compositeFlashes(screen, width, height);

		const cursorPos = this.extractCursorPosition(screen, height);
		screen = this.applyLineResets(screen).map((line) => {
			if (isImageLine(line) || visibleWidth(line) <= width) return line;
			return sliceByColumn(line, 0, width, true);
		});

		const fullRedraw =
			this.previousScreen.length === 0 || this.previousScreenWidth !== width || this.previousScreenHeight !== height;
		const changedRows = screen.map((line, row) => line !== this.previousScreen[row]);
		const imageAnchorsNeedRedraw = screen.some(
			(line, row) => changedRows[row] && (isImageLine(line) || isImageLine(this.previousScreen[row] ?? "")),
		);
		const isWezTerm = Boolean(process.env.WEZTERM_PANE) || process.env.TERM_PROGRAM?.toLowerCase() === "wezterm";
		const imageCellsNeedRedraw =
			!imageAnchorsNeedRedraw &&
			isWezTerm &&
			this.imageProtocol === "kitty" &&
			changedRows.some(Boolean) &&
			screen.some((line, row) => {
				const placementRows = getKittyImagePlacementRows(line);
				if (placementRows === undefined) return false;
				for (let coveredRow = row; coveredRow < row + placementRows; coveredRow++) {
					if (changedRows[coveredRow]) return true;
				}
				return false;
			});
		const imagesNeedRedraw = imageAnchorsNeedRedraw || imageCellsNeedRedraw;
		const redrawImages = fullRedraw || imagesNeedRedraw;
		const hadUploadedKittyImages = this.uploadedKittyImages.size > 0;
		const preparedKittyScreen =
			redrawImages && this.imageProtocol === "kitty"
				? this.prepareKittyScreen(screen)
				: { lines: screen, evictedImageDeletion: "" };

		let buffer = BEGIN_SYNCHRONIZED_OUTPUT;
		if (fullRedraw) {
			this.fullRedrawCount += 1;
			const clearImages =
				this.imageProtocol === "kitty" && hadUploadedKittyImages
					? deleteAllKittyPlacements()
					: this.deleteKittyImages();
			buffer += `${clearImages}\x1b[2J`;
		} else if (imagesNeedRedraw) {
			if (this.imageProtocol === "iterm2") buffer += "\x1b[2J";
			else if (this.imageProtocol === "kitty") buffer += deleteAllKittyPlacements();
		}
		buffer += preparedKittyScreen.evictedImageDeletion;

		// WezTerm erases intersecting Kitty image cells when a later row write touches a covered row.
		// Draw image placements after every clear and text write so nothing later intersects them; preserve
		// the existing interleaved output for text-only frames and every other terminal.
		const drawKittyImagesLast =
			redrawImages && this.imageProtocol === "kitty" && screen.some(isImageLine) && isWezTerm;
		if (drawKittyImagesLast) {
			for (let row = 0; row < height; row++) {
				if (!fullRedraw && !imagesNeedRedraw && screen[row] === this.previousScreen[row]) continue;
				buffer += `\x1b[${row + 1};1H\x1b[2K`;
			}
			for (let row = 0; row < height; row++) {
				if (!fullRedraw && !imagesNeedRedraw && screen[row] === this.previousScreen[row]) continue;
				if (isImageLine(preparedKittyScreen.lines[row] ?? "")) continue;
				buffer += `\x1b[${row + 1};1H${preparedKittyScreen.lines[row] ?? ""}`;
			}
			for (let row = 0; row < height; row++) {
				if (!fullRedraw && !imagesNeedRedraw && screen[row] === this.previousScreen[row]) continue;
				if (!isImageLine(preparedKittyScreen.lines[row] ?? "")) continue;
				buffer += `\x1b[${row + 1};1H${preparedKittyScreen.lines[row] ?? ""}`;
			}
		} else {
			for (let row = 0; row < height; row++) {
				if (!fullRedraw && !imagesNeedRedraw && screen[row] === this.previousScreen[row]) continue;
				buffer += `\x1b[${row + 1};1H\x1b[2K${preparedKittyScreen.lines[row] ?? ""}`;
			}
		}

		if (cursorPos) {
			buffer += `\x1b[${cursorPos.row + 1};${Math.min(width, cursorPos.col) + 1}H`;
			buffer += this.getShowHardwareCursor() ? "\x1b[?25h" : "\x1b[?25l";
		} else {
			buffer += "\x1b[?25l";
		}
		buffer += END_SYNCHRONIZED_OUTPUT;
		this.terminal.write(buffer);

		this.previousScreen = screen;
		this.previousScreenWidth = width;
		this.previousScreenHeight = height;
		this.currentLayout = nextLayout;
	}
}
