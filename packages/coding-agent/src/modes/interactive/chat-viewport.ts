import { type Component, Frame, HStack, ScrollView, type ScrollViewScrollbar, VStack } from "@vanora/tui";

export interface ChatViewportOptions {
	readonly document: Component;
	/** Landing page shown while there is no conversation yet. */
	readonly emptyState?: Component;
	/** Whether the landing page should be shown instead of the transcript. */
	readonly isEmpty?: () => boolean;
	readonly pendingMessages: Component;
	readonly status: Component;
	readonly editor: Component;
	readonly footer: Component;
	/** Persistent session sidebar, rendered to the right of the transcript. */
	readonly sidebar?: Component;
	/** Whether the sidebar is shown. Pure read: the host owns the state and the focus that follows it. */
	readonly sidebarVisible?: () => boolean;
	readonly widgetsAbove?: Component;
	readonly widgetsBelow?: Component;
	readonly borderStyle?: (text: string) => string;
	readonly scrollbar?: ScrollViewScrollbar;
	readonly scrollbarTrackStyle?: (text: string) => string;
	readonly scrollbarThumbStyle?: (text: string) => string;
}

export interface ChatViewport {
	readonly root: Component;
	readonly transcript: ScrollView;
}

/** Fullscreen workspace: conversation above input on the left, sessions filling the right column. */
export function createChatViewport(options: ChatViewportOptions): ChatViewport {
	const transcript = new ScrollView(options.document, {
		follow: "end",
		primary: true,
		overscroll: "chain",
		scrollbar: options.scrollbar ?? "auto",
		...(options.scrollbarTrackStyle === undefined ? {} : { scrollbarTrackStyle: options.scrollbarTrackStyle }),
		...(options.scrollbarThumbStyle === undefined ? {} : { scrollbarThumbStyle: options.scrollbarThumbStyle }),
	});
	const dock = new VStack([
		{ component: options.pendingMessages, shrink: 1, minSize: 0 },
		{ component: options.status, shrink: 1, minSize: 0 },
		...(options.widgetsAbove === undefined ? [] : [{ component: options.widgetsAbove, shrink: 1, minSize: 0 }]),
		{ component: options.editor, shrink: 1, minSize: 3 },
		...(options.widgetsBelow === undefined ? [] : [{ component: options.widgetsBelow, shrink: 1, minSize: 0 }]),
		{ component: options.footer, shrink: 1, minSize: 0 },
	]);
	const conversation = new Frame(transcript, { title: "Chat", borderStyle: options.borderStyle });
	const input = new Frame(dock, { title: "Input", borderStyle: options.borderStyle });
	const left = new VStack([
		{ component: conversation, basis: 0, grow: 1, shrink: 1, minSize: 3 },
		{ component: input, basis: "auto", grow: 0, shrink: 1, minSize: 3 },
	]);
	const workspace = options.sidebar
		? new HStack(
				[
					{ component: left, basis: 0, grow: 1, shrink: 1, minSize: 1 },
					{
						component: new Frame(new ScrollView(options.sidebar, { overscroll: "contain" }), {
							title: "Sessions",
							borderStyle: options.borderStyle,
						}),
						basis: 30,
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
