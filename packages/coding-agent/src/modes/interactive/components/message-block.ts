import {
	backgroundAnsi,
	Container,
	foregroundAnsi,
	indexedColor,
	rgbColor,
	type TuiMouseEvent,
	truncateToWidth,
	visibleWidth,
} from "@vanora/tui";
import { theme } from "../theme/theme.ts";

export type MessageSender = "user" | "assistant";

/** The half-width cell that marks the speaker on every row of the block. */
const SENDER_BAR = "▌";

function senderBar(sender: MessageSender): string {
	if (sender === "user") return `${theme.getFgAnsi("accent")}${SENDER_BAR}\x1b[39m`;
	const color = theme.appearance === "light" ? rgbColor(0, 126, 151) : rgbColor(47, 190, 201);
	return `${foregroundAnsi(color, theme.getColorMode())}${SENDER_BAR}\x1b[39m`;
}

function senderBackground(sender: MessageSender): string {
	const light = theme.appearance === "light";
	const trueColor = theme.getColorMode() === "truecolor";
	const [rgb, index] =
		sender === "user"
			? light
				? [rgbColor(244, 236, 252), 225]
				: [rgbColor(38, 29, 53), 53]
			: light
				? [rgbColor(231, 246, 248), 195]
				: [rgbColor(19, 39, 44), 23];
	return backgroundAnsi(trueColor ? rgb : indexedColor(index), theme.getColorMode());
}

/**
 * A speaker block: every row of its children gets the speaker's bar and background, so text,
 * tool calls, and tool output stay inside one continuous block.
 */
export class MessageBlock extends Container {
	private readonly sender: MessageSender;
	private readonly enabled: () => boolean;

	constructor(sender: MessageSender, enabled: () => boolean = () => true) {
		super();
		this.sender = sender;
		this.enabled = enabled;
	}

	override render(width: number): string[] {
		const safeWidth = Math.max(1, Math.floor(width));
		if (!this.enabled()) return super.render(safeWidth);
		const contentWidth = safeWidth - 1;
		if (contentWidth <= 0) return [];
		const lines = super.render(contentWidth);
		if (lines.length === 0) return [];

		const bar = senderBar(this.sender);
		const background = senderBackground(this.sender);
		// Reopen the block background after any reset inside the line, so nested components keep
		// their own colors while the rest of the row stays inside the block.
		const reopen = `$&${background}`;
		return lines.map((line) => {
			const text = truncateToWidth(line, contentWidth, "");
			const padded = text + " ".repeat(Math.max(0, contentWidth - visibleWidth(text)));
			return `${background}${bar}${padded.replace(/\x1b\[(?:0|49)m/g, reopen)}\x1b[49m`;
		});
	}

	override handleMouse(event: TuiMouseEvent): ReturnType<Container["handleMouse"]> {
		if (!this.enabled()) return super.handleMouse(event);
		const contentWidth = event.width - 1;
		const x = event.x - 1;
		if (contentWidth <= 0 || x < 0 || x >= contentWidth) return undefined;
		return super.handleMouse({ ...event, x, width: contentWidth });
	}
}
