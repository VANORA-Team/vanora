import {
	type Component,
	type Focusable,
	Frame,
	HStack,
	ScrollView,
	type ScrollViewOptions,
	type ScrollViewScrollbar,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	VStack,
} from "@vanora/tui";
import { t } from "../../core/i18n/index.ts";

/** Scroll view that owns keyboard focus for the conversation pane and focuses itself on click. */
export class FocusableTranscriptScrollView extends ScrollView implements Focusable {
	focused = false;

	constructor(component: Component, options: ScrollViewOptions = {}) {
		super(component, options);
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		// Leave press/drag/release unhandled so the renderer's screen-level text selection can run
		// over the transcript rows (drag to select, release to copy). Only the synthesized click
		// focuses the pane.
		if (event.button === "left" && event.type === "click") {
			return {
				handled: true,
				focus: true,
				target: {
					component: this,
					originX: event.screenX - event.x,
					originY: event.screenY - event.y,
					width: event.width,
					height: event.height,
				},
			};
		}
		return super.handleMouse(event);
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
	readonly isInputFocused?: () => boolean;
	readonly isConversationFocused?: () => boolean;
	readonly isSidebarFocused?: () => boolean;
	readonly scrollbar?: ScrollViewScrollbar;
	readonly scrollbarTrackStyle?: (text: string) => string;
	readonly scrollbarThumbStyle?: (text: string) => string;
}

interface ChatViewport {
	readonly root: Component;
	readonly transcript: FocusableTranscriptScrollView;
}

/**
 * The right column is fixed at a readable width: the orchestration panel wraps its agent and todo
 * rows, so it needs more than the old 30 columns to keep a role, a state, and a task on one line.
 * The host hides the column below its minimum terminal width instead of shrinking it.
 */
export const DEFAULT_SIDEBAR_WIDTH = 40;

/** Fullscreen workspace: conversation above input on the left, sessions filling the right column. */
export function createChatViewport(options: ChatViewportOptions): ChatViewport {
	const transcript = new FocusableTranscriptScrollView(options.document, {
		follow: "end",
		primary: true,
		overscroll: "chain",
		scrollbar: options.scrollbar ?? "auto",
		...(options.scrollbarTrackStyle === undefined ? {} : { scrollbarTrackStyle: options.scrollbarTrackStyle }),
		...(options.scrollbarThumbStyle === undefined ? {} : { scrollbarThumbStyle: options.scrollbarThumbStyle }),
	});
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
	const conversation = new Frame(transcript, {
		title: t("tui.frame.chat"),
		borderStyle: borderStyle(options.isConversationFocused),
	});
	const input = new Frame(dock, { title: t("tui.frame.input"), borderStyle: borderStyle(options.isInputFocused) });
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
	const workspace = options.sidebar
		? new HStack(
				[
					{ component: left, basis: 0, grow: 1, shrink: 1, minSize: 1 },
					{
						component: new Frame(
							options.sidebarScrollable === false
								? options.sidebar
								: new ScrollView(options.sidebar, { overscroll: "contain" }),
							{
								...(options.sidebarTitle === undefined ? {} : { title: options.sidebarTitle }),
								borderStyle: borderStyle(options.isSidebarFocused),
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
