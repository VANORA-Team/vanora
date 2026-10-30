import { Container, getKeybindings, Spacer, Text } from "@vanora/tui";
import { APP_NAME } from "../../../config.ts";
import { t } from "../../../core/i18n/index.ts";
import { SYSTEM_THEME_NAME } from "../theme/system-theme.ts";
import { theme } from "../theme/theme.ts";
import { DynamicBorder } from "./dynamic-border.ts";
import { keyHint, rawKeyHint } from "./keybinding-hints.ts";

export interface FirstTimeSetupResult {
	theme: string;
	shareAnalytics: boolean;
}

export interface FirstTimeSetupOptions {
	onThemePreview: (themeName: string) => void;
	onSubmit: (result: FirstTimeSetupResult) => void;
	onCancel: () => void;
}

function themeOptions(): Array<{ value: string; label: string }> {
	return [
		{ value: SYSTEM_THEME_NAME, label: t("setup.themeSystem") },
		{ value: "dark", label: t("setup.themeDark") },
		{ value: "light", label: t("setup.themeLight") },
	];
}

function analyticsOptions(): Array<{ value: boolean; label: string }> {
	return [
		{ value: true, label: t("setup.shareAnalytics") },
		{ value: false, label: t("setup.dontShare") },
	];
}

const SETUP_LOGO_LINES = ["██████", "██  ██", "████  ██", "██    ██"];

/** First-time setup dialog: theme choice and analytics opt-in. */
export class FirstTimeSetupComponent extends Container {
	private step: "theme" | "analytics" = "theme";
	private themeIndex: number;
	private analyticsIndex = 0;
	private readonly options: FirstTimeSetupOptions;

	constructor(options: FirstTimeSetupOptions) {
		super();
		this.options = options;
		this.themeIndex = 0;
		this.update();
	}

	/** Rebuild on theme changes, e.g. when the system theme receives the terminal's colors. */
	override invalidate(): void {
		this.update();
		super.invalidate();
	}

	// Rebuild the whole dialog on every change so theme previews recolor all text.
	private update(): void {
		this.clear();
		this.addChild(new DynamicBorder());
		this.addChild(new Spacer(1));
		this.addChild(new Text(theme.fg("accent", SETUP_LOGO_LINES.join("\n")), 1, 0));
		this.addChild(new Spacer(1));
		this.addChild(new Text(theme.fg("accent", theme.bold(t("setup.welcome", { app: APP_NAME }))), 1, 0));
		this.addChild(new Spacer(1));

		if (this.step === "theme") {
			this.addChild(new Text(theme.fg("text", t("setup.pickTheme")), 1, 0));
			this.addChild(new Spacer(1));
			this.addOptionList(
				themeOptions().map((option) => option.label),
				this.themeIndex,
			);
		} else {
			this.addChild(new Text(theme.fg("text", t("setup.analyticsQuestion")), 1, 0));
			this.addChild(new Text(theme.fg("muted", t("setup.analyticsDescription")), 1, 0));
			this.addChild(new Spacer(1));
			this.addOptionList(
				analyticsOptions().map((option) => option.label),
				this.analyticsIndex,
			);
		}

		this.addChild(new Spacer(1));
		this.addChild(
			new Text(
				rawKeyHint("↑↓", t("setup.navigate")) +
					"  " +
					keyHint("tui.select.confirm", this.step === "theme" ? t("setup.continue") : t("setup.finish")) +
					"  " +
					keyHint("tui.select.cancel", t("setup.skip")),
				1,
				0,
			),
		);
		this.addChild(new Spacer(1));
		this.addChild(new DynamicBorder());
	}

	private addOptionList(labels: string[], selectedIndex: number): void {
		for (let i = 0; i < labels.length; i++) {
			const isSelected = i === selectedIndex;
			const prefix = isSelected ? theme.fg("accent", "→ ") : "  ";
			const label = isSelected ? theme.fg("accent", labels[i]) : theme.fg("text", labels[i]);
			this.addChild(new Text(`${prefix}${label}`, 1, 0));
		}
	}

	private moveSelection(delta: number): void {
		if (this.step === "theme") {
			const next = Math.max(0, Math.min(themeOptions().length - 1, this.themeIndex + delta));
			if (next !== this.themeIndex) {
				this.themeIndex = next;
				this.options.onThemePreview(themeOptions()[this.themeIndex].value);
			}
		} else {
			this.analyticsIndex = Math.max(0, Math.min(analyticsOptions().length - 1, this.analyticsIndex + delta));
		}
		this.update();
	}

	handleInput(keyData: string): void {
		const kb = getKeybindings();
		if (kb.matches(keyData, "tui.select.up") || keyData === "k") {
			this.moveSelection(-1);
		} else if (kb.matches(keyData, "tui.select.down") || keyData === "j") {
			this.moveSelection(1);
		} else if (kb.matches(keyData, "tui.select.confirm") || keyData === "\n") {
			if (this.step === "theme") {
				this.step = "analytics";
				this.update();
			} else {
				this.options.onSubmit({
					theme: themeOptions()[this.themeIndex].value,
					shareAnalytics: analyticsOptions()[this.analyticsIndex].value,
				});
			}
		} else if (kb.matches(keyData, "tui.select.cancel")) {
			this.options.onCancel();
		}
	}
}
