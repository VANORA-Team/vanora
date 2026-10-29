import { type Component, Container, Frame, type TuiMouseEvent, truncateToWidth, visibleWidth } from "@vanora/tui";
import { VERSION } from "../../../config.ts";
import { theme } from "../theme/theme.ts";
import { vanoraCodeWordmarkLines } from "./vanora-logo.ts";

/** A centered landing-page group with a version anchored independently at the bottom right. */
export class WelcomeScreen extends Container {
	private readonly input: Frame;
	private readonly getTerminalRows: () => number;
	private readonly version: string;
	private inputBounds = { x: 0, y: 0, width: 0, height: 0 };

	constructor(input: Component, getTerminalRows: () => number, version = VERSION) {
		super();
		this.input = new Frame(input, { borderStyle: (text) => theme.fg("border", text) });
		this.getTerminalRows = getTerminalRows;
		this.version = version;
		this.addChild(this.input);
	}

	override render(width: number): string[] {
		const height = Math.max(1, this.getTerminalRows());
		const inputWidth = Math.max(1, Math.min(76, width - 4));
		const input = this.input.render(inputWidth);
		const logo = vanoraCodeWordmarkLines({ width: Math.max(1, width - 4), rows: height - input.length - 2 });
		const group = [...logo, "", ...input];
		const available = height - 1;
		const clipped = Math.max(0, group.length - available);
		const top = Math.max(0, Math.floor((available - group.length) / 2));
		const inputX = Math.max(0, Math.floor((width - inputWidth) / 2));
		this.inputBounds = { x: inputX, y: top + logo.length + 1 - clipped, width: inputWidth, height: input.length };
		const lines = Array.from({ length: height }, () => "");
		for (let index = clipped; index < group.length; index++) {
			const line = group[index] ?? "";
			const text = truncateToWidth(line, width, "");
			lines[top + index - clipped] =
				`${" ".repeat(Math.max(0, Math.floor((width - visibleWidth(text)) / 2)))}${text}`;
		}
		const version = truncateToWidth(`v${this.version}`, width, "");
		lines[height - 1] = `${" ".repeat(Math.max(0, width - visibleWidth(version)))}${theme.fg("dim", version)}`;
		return lines;
	}

	override handleMouse(event: TuiMouseEvent) {
		const bounds = this.inputBounds;
		const x = event.x - bounds.x;
		const y = event.y - bounds.y;
		if (x < 0 || y < 0 || x >= bounds.width || y >= bounds.height) return undefined;
		return this.input.handleMouse({ ...event, x, y, width: bounds.width, height: bounds.height });
	}
}
