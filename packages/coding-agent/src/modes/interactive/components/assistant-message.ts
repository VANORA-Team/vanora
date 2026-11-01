import type { AssistantMessage } from "@vanora/ai";
import {
	type Component,
	Container,
	Markdown,
	type MarkdownTheme,
	MouseRegion,
	markComponentChanged,
	Spacer,
	Text,
} from "@vanora/tui";
import type { MarkdownTransformer } from "../../../core/extensions/types.ts";
import { t } from "../../../core/i18n/index.ts";
import { getMarkdownTheme, theme } from "../theme/theme.ts";
import { createMarkdownTransform } from "./markdown-transform.ts";
import { MessageBlock } from "./message-block.ts";

const OSC133_ZONE_START = "\x1b]133;A\x07";
const OSC133_ZONE_END = "\x1b]133;B\x07";
const OSC133_ZONE_FINAL = "\x1b]133;C\x07";

/**
 * Component that renders one assistant message together with the tool calls it made.
 */
export class AssistantMessageComponent extends MessageBlock {
	private readonly contentContainer = new Container();
	private readonly toolContainer = new Container();
	private hideThinkingBlock: boolean;
	private markdownTheme: MarkdownTheme;
	private hiddenThinkingLabel: string;
	private outputPad: number;
	private markdownTransformers: readonly MarkdownTransformer[];
	private lastMessage?: AssistantMessage;
	private isStreaming = false;
	private contentDirty = false;
	private messageId?: string;
	private timestamp?: string;
	private readonly showSenderBar: () => boolean;
	private thinkingVisibilityOverrides = new Map<number, boolean>();

	constructor(
		message?: AssistantMessage,
		hideThinkingBlock = false,
		markdownTheme: MarkdownTheme = getMarkdownTheme(),
		hiddenThinkingLabel = t("status.thinkingPlaceholder"),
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
		this.addChild(this.contentContainer);
		this.addChild(this.toolContainer);

		if (message) {
			this.updateContent(message);
		}
	}

	/** Tool calls and their output belong to the assistant message that requested them. */
	addTool(component: Component): void {
		this.toolContainer.addChild(component);
	}

	get toolComponents(): readonly Component[] {
		return this.toolContainer.children;
	}

	override invalidate(): void {
		super.invalidate();
		this.contentDirty = true;
	}

	setHideThinkingBlock(hide: boolean): void {
		this.hideThinkingBlock = hide;
		this.thinkingVisibilityOverrides.clear();
		this.contentDirty = true;
		markComponentChanged(this);
	}

	setHiddenThinkingLabel(label: string): void {
		this.hiddenThinkingLabel = label;
		this.contentDirty = true;
		markComponentChanged(this);
	}

	setOutputPad(padding: number): void {
		this.outputPad = padding;
		this.contentDirty = true;
		markComponentChanged(this);
	}

	override render(width: number): string[] {
		if (this.contentDirty) this.renderContent();
		const lines = super.render(width);
		if (!this.lastMessage || hasToolCalls(this.lastMessage) || lines.length === 0) {
			return lines;
		}

		lines[0] = OSC133_ZONE_START + lines[0];
		lines[lines.length - 1] = OSC133_ZONE_END + OSC133_ZONE_FINAL + lines[lines.length - 1];
		return lines;
	}

	updateContent(message: AssistantMessage, isStreaming = false): void {
		this.lastMessage = message;
		this.isStreaming = isStreaming;
		this.contentDirty = true;
		markComponentChanged(this);
	}

	private renderContent(): void {
		const message = this.lastMessage;
		if (!message) {
			this.contentContainer.clear();
			this.contentDirty = false;
			return;
		}
		const container = this.contentContainer;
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
				// Avoid parsing the growing response as Markdown until streaming completes.
				const text = content.text.trim();
				addVisibleChild(
					this.isStreaming
						? new Text(text, this.outputPad, 0)
						: new Markdown(text, this.outputPad, 0, this.markdownTheme, undefined, {
								transform: createMarkdownTransform(
									"assistant",
									false,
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
				const thinkingText = thinkingBlocks.join("\n\n");
				const thinkingComponent =
					hidden || this.isStreaming
						? new Text(
								theme.italic(theme.fg("thinkingText", hidden ? this.hiddenThinkingLabel : thinkingText)),
								this.outputPad,
								0,
							)
						: new Markdown(
								thinkingText,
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
										false,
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
						this.contentDirty = true;
						// Non-consuming: let the click continue to the transcript pane, which owns focus.
						return {};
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
			container.addChild(new Text(theme.fg("error", t("assistant.truncated")), this.outputPad, 0));
		} else if (!hasToolCalls(message)) {
			if (message.stopReason === "aborted") {
				const abortMessage =
					message.errorMessage && message.errorMessage !== "Request was aborted"
						? message.errorMessage
						: t("status.operationAborted");
				container.addChild(new Spacer(1));
				container.addChild(new Text(theme.fg("error", abortMessage), this.outputPad, 0));
			} else if (message.stopReason === "error") {
				const errorMsg = message.errorMessage || t("common.unknownError");
				container.addChild(new Spacer(1));
				container.addChild(
					new Text(theme.fg("error", t("assistant.error", { error: errorMsg })), this.outputPad, 0),
				);
			}
		}
		this.contentDirty = false;
	}
}

function hasToolCalls(message: AssistantMessage): boolean {
	return message.content.some((content) => content.type === "toolCall");
}
