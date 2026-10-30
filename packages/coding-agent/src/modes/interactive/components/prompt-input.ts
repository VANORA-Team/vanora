import { type Component, Container, compositeTuiLine, Spacer, truncateToWidth, visibleWidth } from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import { theme } from "../theme/theme.ts";
import { keyDisplayText } from "./keybinding-hints.ts";

/** Shared prompt content; its surrounding frame is supplied by the landing page or workspace. */
export class PromptInput extends Container {
	private readonly getText: () => string | undefined;

	constructor(editor: Component, getText: () => string | undefined, getModel: () => string | undefined) {
		super();
		this.getText = getText;
		this.addChild(editor);
		this.addChild(new Spacer(1));
		this.addChild({
			invalidate: () => {},
			render: (width) => {
				const key = keyDisplayText("tui.input.submit");
				const hint = truncateToWidth(key ? `${key} ${t("promptInput.toSend")}` : "", width, "");
				const model = truncateToWidth(
					t("promptInput.model", { model: getModel() ?? t("promptInput.notSelected") }),
					Math.max(0, width - visibleWidth(hint) - 2),
					"…",
				);
				return [
					theme.fg(
						"muted",
						`${model}${" ".repeat(Math.max(0, width - visibleWidth(model) - visibleWidth(hint)))}${hint}`,
					),
				];
			},
		});
	}

	override render(width: number): string[] {
		const lines = super.render(width);
		if (this.getText() === "" && lines.length > 0 && width > 1) {
			// Leave the editor's cursor cell intact, including its hardware cursor marker.
			lines[0] = compositeTuiLine(
				lines[0] ?? "",
				theme.fg("dim", t("promptInput.placeholder")),
				1,
				width - 1,
				width,
			);
		}
		return lines;
	}
}
