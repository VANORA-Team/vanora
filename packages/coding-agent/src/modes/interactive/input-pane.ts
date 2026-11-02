import {
	type Component,
	type Focusable,
	Frame,
	type FrameOptions,
	stripTerminalSequences,
	TextSelectionController,
	type TextSelectionServices,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
} from "@vanora/tui";

/** The editor behind the input pane, reached through callbacks so a swapped editor keeps working. */
export interface InputPaneEditor {
	/** Focus the active editor, e.g. after a click anywhere inside the pane. */
	focus(): void;
	/** Forward a key to the active editor. */
	handleInput(data: string): void;
	/** Show or hide the editor cursor when the pane itself owns keyboard focus. */
	setFocused(focused: boolean): void;
	/** Whether the editor currently owns keyboard focus. */
	isFocused(): boolean;
	/** Clear the active editor's own selection before selecting other pane content. */
	clearSelection(): void;
}

export interface InputPaneOptions extends FrameOptions {
	readonly editor: InputPaneEditor;
	readonly requestRender?: () => void;
	readonly copy?: (text: string) => Promise<boolean | string>;
	readonly copyOnSelect?: () => boolean;
	readonly canFocusEditor?: () => boolean;
}

/**
 * The input pane: the editor, its frame, the status rows, and the footer as one component that owns
 * its whole rectangle. A click anywhere inside focuses the editor, and the pane is the input area's
 * focus target for traversal.
 */
export class InputPane extends Frame implements Focusable {
	focusable = true;
	focusOrder = 0;
	private _focused = false;
	private readonly editor: InputPaneEditor;
	private readonly canFocusEditor: () => boolean;
	private lines: readonly string[] = [];
	private width = 0;
	private clipboardServicesConfigured = false;
	readonly selection: TextSelectionController;

	constructor(content: Component, options: InputPaneOptions) {
		super(content, {
			...(options.title === undefined ? {} : { title: options.title }),
			borderStyle: options.borderStyle,
		});
		this.editor = options.editor;
		this.canFocusEditor = options.canFocusEditor ?? (() => true);
		this.selection = new TextSelectionController({
			pointAt: ({ x, y }) =>
				this.lines.length && this.width
					? { row: Math.max(0, Math.min(this.lines.length - 1, y)), col: Math.max(0, Math.min(this.width - 1, x)) }
					: undefined,
			lineAt: (row) => this.lines[row] ?? "",
			requestRender: () => options.requestRender?.(),
			...(options.copy === undefined ? {} : { copy: options.copy }),
			...(options.copyOnSelect === undefined ? {} : { copyOnSelect: options.copyOnSelect }),
		});
		if (options.copy !== undefined) this.clipboardServicesConfigured = true;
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

	get focused(): boolean {
		// Clicking inside the pane focuses the editor, so the editor's focus is the pane's focus.
		return this._focused || this.editor.isFocused();
	}

	set focused(value: boolean) {
		this._focused = value;
		this.editor.setFocused(value);
	}

	decorateLayoutLines(lines: readonly string[], width: number): readonly string[] {
		if (
			this.selection.range &&
			(lines.length !== this.lines.length ||
				lines.some(
					(line, index) => stripTerminalSequences(line) !== stripTerminalSequences(this.lines[index] ?? ""),
				))
		) {
			this.selection.clear();
		}
		this.lines = lines;
		this.width = width;
		return this.selection.range ? this.selection.highlightLines(lines, 0) : lines;
	}

	cancelMouseGesture(): void {
		this.selection.cancelGesture();
	}

	handleUncapturedPress(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		return this.handleMouse(event);
	}

	/** The pane owns the input area's keys; they all belong to the editor. */
	handleInput(data: string): void {
		this.editor.handleInput(data);
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const target = {
			component: this,
			originX: event.screenX - event.x,
			originY: event.screenY - event.y,
			width: event.width,
			height: event.height,
		};
		if (event.type === "press" && event.button === "left" && this.selection.press(event)) {
			this.editor.clearSelection();
			if (this.canFocusEditor()) this.editor.focus();
			return { handled: true, capture: true, selectionCapture: true, target };
		}
		if (event.type === "drag" || (event.type === "move" && this.selection.gestureActive)) {
			// Some terminals report a pressed motion as a move instead of a drag.
			this.selection.drag(event);
			return { handled: true, target };
		}
		if (event.type === "release") {
			const result = this.selection.release(event);
			this.selection.copyOnRelease(result);
			return { handled: true, selectionClick: result.kind === "click", target };
		}
		if (event.button === "left" && event.type === "click") {
			if (this.canFocusEditor()) this.editor.focus();
			return { handled: true, target };
		}
		return super.handleMouse(event);
	}
}
