import type { AssistantMessage } from "@vanora/ai";
import { type Component, Container, Markdown, type MarkdownTheme, MouseRegion, Spacer, Text } from "@vanora/tui";
import type { MarkdownTransformer } from "../../../core/extensions/types.ts";
import { getMarkdownTheme, theme } from "../theme/theme.ts";
import { createMarkdownTransform } from "./markdown-transform.ts";
import { MessageBlock } from "./message-block.ts";

const OSC133_ZONE_START = "\x1b]133;A\x07";
const OSC133_ZONE_END = "\x1b]133;B\x07";
const OSC133_ZONE_FINAL = "\x1b]133;C\x07";

interface MessageSection {
	readonly container: Container;
	/** Blank row that separates this section from the content above it. */
	readonly separator?: Spacer;
	message: AssistantMessage;
	streaming: boolean;
}

const emptyMessage: AssistantMessage = {
	role: "assistant",
	content: [],
	api: "unknown",
	provider: "unknown",
	model: "unknown",
	timestamp: 0,
	stopReason: "stop",
	usage: {
		input: 0,
		output: 0,
		cacheRead: 0,
		cacheWrite: 0,
		totalTokens: 0,
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
	},
};

function hasToolCalls(message: AssistantMessage): boolean {
	return message.content.some((content) => content.type === "toolCall");
}

/**
 * Component that renders a complete assistant turn: every assistant message and the tool calls it
 * made share one speaker block, so the bar and background run through the whole turn.
 */
export class AssistantMessageComponent extends MessageBlock {
	/** Assistant messages and tool rows in the order they arrived. */
	private readonly body = new Container();
	private readonly sections: MessageSection[] = [];
	private readonly tools: Component[] = [];
	private hideThinkingBlock: boolean;
	private markdownTheme: MarkdownTheme;
	private hiddenThinkingLabel: string;
	private outputPad: number;
	private markdownTransformers: readonly MarkdownTransformer[];
	private messageId?: string;
	private timestamp?: string;
	private readonly showSenderBar: () => boolean;
	private thinkingVisibilityOverrides = new Map<number, boolean>();

	constructor(
		message?: AssistantMessage,
		hideThinkingBlock = false,
		markdownTheme: MarkdownTheme = getMarkdownTheme(),
		hiddenThinkingLabel = "Thinking...",
		outputPad = 1,
		markdownTransformers: readonly MarkdownTransformer[] = [],
		messageId?: string,
		timestamp?: string,
		showSenderBar: () => boolean = () => false,
	) {
		super("assistant", showSenderBar);

		this.hideThinkingBlock = hideThinkingBlock;
		this.markdownTheme = markdownTheme;
		this.hiddenThinkingLabel = hiddenThinkingLabel;
		this.outputPad = outputPad;
		this.markdownTransformers = markdownTransformers;
		this.messageId = messageId;
		this.timestamp = timestamp;
		this.showSenderBar = showSenderBar;
		this.addChild(this.body);

		if (message) {
			this.updateContent(message);
		}
	}

	/** Start a new assistant message inside the same turn, after any tool rows already shown. */
	startSection(): void {
		const container = new Container();
		const separator = this.body.children.length > 0 ? new Spacer(1) : undefined;
		if (separator) this.body.addChild(separator);
		this.body.addChild(container);
		this.sections.push({ container, separator, message: emptyMessage, streaming: false });
	}

	/** Drop the message that was still streaming when the turn ended, keeping earlier content. */
	discardSection(): void {
		const section = this.sections.pop();
		if (!section) return;
		if (section.separator) this.body.removeChild(section.separator);
		this.body.removeChild(section.container);
	}

	get isEmpty(): boolean {
		return this.body.children.length === 0;
	}

	/** Tool calls and their output belong to the assistant turn that requested them. */
	addTool(component: Component): void {
		this.tools.push(component);
		this.body.addChild(component);
	}

	get toolComponents(): readonly Component[] {
		return this.tools;
	}

	override invalidate(): void {
		super.invalidate();
		this.rebuildSections();
	}

	setHideThinkingBlock(hide: boolean): void {
		this.hideThinkingBlock = hide;
		this.thinkingVisibilityOverrides.clear();
		this.rebuildSections();
	}

	setHiddenThinkingLabel(label: string): void {
		this.hiddenThinkingLabel = label;
		this.rebuildSections();
	}

	setOutputPad(padding: number): void {
		this.outputPad = padding;
		this.rebuildSections();
	}

	override render(width: number): string[] {
		const lines = super.render(width);
		if (this.sections.some((section) => hasToolCalls(section.message)) || lines.length === 0) {
			return lines;
		}

		lines[0] = OSC133_ZONE_START + lines[0];
		lines[lines.length - 1] = OSC133_ZONE_END + OSC133_ZONE_FINAL + lines[lines.length - 1];
		return lines;
	}

	updateContent(message: AssistantMessage, isStreaming = false): void {
		let section = this.sections[this.sections.length - 1];
		if (!section) {
			this.startSection();
			section = this.sections[this.sections.length - 1]!;
		}
		section.message = message;
		section.streaming = isStreaming;
		this.renderSection(section);
	}

	private rebuildSections(): void {
		for (const section of this.sections) this.renderSection(section);
	}

	private renderSection(section: MessageSection): void {
		const { message, streaming, container } = section;
		container.clear();

		// Spacers are added lazily, right before the next visible content block. This puts a blank
		// line before the first visible block and after each visible thinking run that is followed
		// by more visible content, while hidden thinking runs without a label contribute nothing.
		let needsSpacer = !this.showSenderBar();
		const addVisibleChild = (child: Component) => {
			if (needsSpacer) {
				container.addChild(new Spacer(1));
				needsSpacer = false;
			}
			container.addChild(child);
		};

		// Render content in order
		let thinkingRunIndex = 0;
		for (let i = 0; i < message.content.length; i++) {
			const content = message.content[i];
			if (content.type === "text" && content.text.trim()) {
				// Assistant text messages with no background - trim the text
				// Set paddingY=0 to avoid extra spacing before tool executions
				addVisibleChild(
					new Markdown(content.text.trim(), this.outputPad, 0, this.markdownTheme, undefined, {
						transform: createMarkdownTransform(
							"assistant",
							streaming,
							this.markdownTransformers,
							this.messageId,
							this.timestamp,
						),
					}),
				);
			} else if (content.type === "thinking") {
				const thinkingBlocks: string[] = [];
				for (; i < message.content.length; i++) {
					const thinkingContent = message.content[i];
					if (thinkingContent.type !== "thinking") {
						break;
					}
					const thinking = thinkingContent.thinking.trim();
					if (thinking) {
						thinkingBlocks.push(thinking);
					}
				}
				i--;

				if (thinkingBlocks.length === 0) {
					continue;
				}

				const runIndex = thinkingRunIndex++;
				const hidden = this.thinkingVisibilityOverrides.get(runIndex) ?? this.hideThinkingBlock;
				// A hidden run with an empty label renders nothing, including no spacing.
				if (hidden && !this.hiddenThinkingLabel.trim()) {
					continue;
				}
				const thinkingComponent = hidden
					? new Text(theme.italic(theme.fg("thinkingText", this.hiddenThinkingLabel)), this.outputPad, 0)
					: new Markdown(
							thinkingBlocks.join("\n\n"),
							this.outputPad,
							0,
							this.markdownTheme,
							{
								color: (text: string) => theme.fg("thinkingText", text),
								italic: true,
							},
							{
								transform: createMarkdownTransform(
									"assistant-thinking",
									streaming,
									this.markdownTransformers,
									this.messageId,
									this.timestamp,
								),
							},
						);
				addVisibleChild(
					new MouseRegion(thinkingComponent, (event) => {
						if (event.type !== "click" || event.button !== "left") return undefined;
						this.thinkingVisibilityOverrides.set(runIndex, !hidden);
						this.rebuildSections();
						return { handled: true };
					}),
				);
				// Add spacing only when another visible assistant content block follows.
				// This avoids a superfluous blank line before separately-rendered tool execution blocks.
				needsSpacer = true;
			}
		}

		// Check if incomplete/failed - show after partial content.
		// For aborted/error tool calls, tool execution components show the error.
		// Length stops can happen before a tool call is complete, so surface them here too.
		if (message.stopReason === "length") {
			container.addChild(new Spacer(1));
			container.addChild(
				new Text(theme.fg("error", "Response was truncated before completion."), this.outputPad, 0),
			);
		} else if (!hasToolCalls(message)) {
			if (message.stopReason === "aborted") {
				const abortMessage =
					message.errorMessage && message.errorMessage !== "Request was aborted"
						? message.errorMessage
						: "Operation aborted";
				container.addChild(new Spacer(1));
				container.addChild(new Text(theme.fg("error", abortMessage), this.outputPad, 0));
			} else if (message.stopReason === "error") {
				const errorMsg = message.errorMessage || "Unknown error";
				container.addChild(new Spacer(1));
				container.addChild(new Text(theme.fg("error", `Error: ${errorMsg}`), this.outputPad, 0));
			}
		}
	}
}
