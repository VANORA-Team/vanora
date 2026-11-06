import {
	backgroundAnsi,
	Container,
	foregroundAnsi,
	indexedColor,
	isImageLine,
	rgbColor,
	type SelectionLine,
	type TuiMouseEvent,
	truncateToWidth,
	visibleWidth,
} from "@vanora/tui";
import { theme } from "../theme/theme.ts";

type MessageSender = "user" | "assistant";

/** Same length and same line objects. */
function sameLines(a: readonly string[], b: readonly string[]): boolean {
	if (a.length !== b.length) return false;
	for (let index = 0; index < a.length; index++) if (a[index] !== b[index]) return false;
	return true;
}

/** The half-width cell that marks the speaker on every row of the block. */
export const MESSAGE_SENDER_BAR = "▌";

function senderBar(sender: MessageSender): string {
	if (sender === "user") return `${theme.getFgAnsi("accent")}${MESSAGE_SENDER_BAR}\x1b[39m`;
	const color = theme.appearance === "light" ? rgbColor(0, 126, 151) : rgbColor(47, 190, 201);
	return `${foregroundAnsi(color, theme.getColorMode())}${MESSAGE_SENDER_BAR}\x1b[39m`;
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
	/** Last painted frame, reused while the children return the same lines. */
	private painted?: { width: number; source: readonly string[]; lines: string[] };

	constructor(sender: MessageSender, enabled: () => boolean = () => true) {
		super();
		this.sender = sender;
		this.enabled = enabled;
	}

	override invalidate(): void {
		super.invalidate();
		this.painted = undefined;
	}

	override render(width: number): string[] {
		const safeWidth = Math.max(1, Math.floor(width));
		if (!this.enabled()) {
			this.painted = undefined;
			return super.render(safeWidth);
		}
		const contentWidth = safeWidth - 1;
		if (contentWidth <= 0) return [];
		const lines = super.render(contentWidth);
		if (lines.length === 0) return [];

		// Children cache their own lines, so an unchanged tree returns the same array and an
		// identical frame can be reused without comparing every line.
		const painted = this.painted;
		if (painted?.width === safeWidth && (painted.source === lines || sameLines(painted.source, lines))) {
			return painted.lines;
		}

		const bar = senderBar(this.sender);
		const background = senderBackground(this.sender);
		// Reopen the block background after any reset inside the line, so nested components keep
		// their own colors while the rest of the row stays inside the block.
		const reopen = `$&${background}`;
		const result = lines.map((line) => {
			// Inline images are placed by the terminal at the cursor, not laid out as text. Measuring
			// or truncating their escape sequences corrupts the payload and shifts the image.
			if (isImageLine(line)) return `${background}${bar}${line}\x1b[49m`;
			const measured = visibleWidth(line);
			const fits = measured <= contentWidth;
			const text = fits ? line : truncateToWidth(line, contentWidth, "");
			const padding = Math.max(0, contentWidth - (fits ? measured : visibleWidth(text)));
			return `${background}${bar}${text.replace(/\x1b\[(?:0|49)m/g, reopen)}${padding > 0 ? " ".repeat(padding) : ""}\x1b[49m`;
		});
		this.painted = { width: safeWidth, source: lines, lines: result };
		return result;
	}

	getSelectionLines(width: number): SelectionLine[] {
		const lines = this.render(width);
		const inset = this.enabled() ? 1 : 0;
		const childLines = super.getSelectionLines(Math.max(1, width - inset));
		return lines.map((text, index) => {
			const child = childLines[index];
			return {
				...child,
				text,
				contentStart: inset + (child?.contentStart ?? 0),
				contentEnd: inset + (child?.contentEnd ?? visibleWidth(child?.text ?? "")),
				breakAfter: index === lines.length - 1 ? "block" : (child?.breakAfter ?? "hard"),
			};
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
