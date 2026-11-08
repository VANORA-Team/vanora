import { describe, expect, test } from "vitest";
import {
	applyLanguageSetting,
	detectLocaleFromEnv,
	getLocale,
	getMessageKeys,
	normalizeLocale,
	resolveLocale,
	setLocale,
	t,
	tPlural,
} from "../src/core/i18n/index.ts";
import en from "../src/core/i18n/locales/en.json" with { type: "json" };
import zh from "../src/core/i18n/locales/zh.json" with { type: "json" };

function placeholders(template: string): string[] {
	return [...template.matchAll(/\{([a-zA-Z0-9_]+)\}/g)].map((match) => match[1]).sort();
}

describe("locale resolution", () => {
	test("normalizes POSIX and BCP-47 tags", () => {
		expect(normalizeLocale("zh_CN.UTF-8")).toBe("zh");
		expect(normalizeLocale("zh-Hans-CN")).toBe("zh");
		expect(normalizeLocale("en_US.UTF-8")).toBe("en");
		expect(normalizeLocale("de_DE.UTF-8")).toBeUndefined();
		expect(normalizeLocale("C.UTF-8")).toBeUndefined();
		expect(normalizeLocale(undefined)).toBeUndefined();
	});

	test("detects the terminal locale from LC_ALL, LC_MESSAGES, and LANG", () => {
		expect(detectLocaleFromEnv({ LC_ALL: "zh_CN.UTF-8", LANG: "en_US.UTF-8" })).toBe("zh");
		expect(detectLocaleFromEnv({ LC_MESSAGES: "zh_CN.UTF-8" })).toBe("zh");
		expect(detectLocaleFromEnv({ LANG: "en_GB.UTF-8" })).toBe("en");
		expect(detectLocaleFromEnv({ LANG: "C" })).toBeUndefined();
	});

	test("prefers explicit settings over auto detection", () => {
		expect(resolveLocale("en", { LANG: "zh_CN.UTF-8" })).toBe("en");
		expect(resolveLocale("zh", { LANG: "en_US.UTF-8" })).toBe("zh");
	});

	test("auto follows the terminal locale and falls back to English", () => {
		expect(resolveLocale("auto", { LANG: "zh_CN.UTF-8" })).toBe("zh");
		expect(resolveLocale("auto", { LANG: "C" })).toBe("en");
		expect(resolveLocale(undefined, {})).toBe("en");
	});

	test("VANORA_LANGUAGE overrides the setting", () => {
		expect(resolveLocale("zh", { VANORA_LANGUAGE: "en" })).toBe("en");
	});
});

describe("catalogs", () => {
	test("Chinese covers every English key", () => {
		expect(Object.keys(zh).sort()).toEqual(Object.keys(en).sort());
		expect(getMessageKeys().length).toBeGreaterThan(0);
	});

	test("never exposes the internal orchestrator name in user-facing text", () => {
		for (const key of getMessageKeys()) {
			// The panel root row names the orchestrator on purpose, so it is the one exception.
			// The panel names the orchestrator role on purpose, like its root row.
			if (key === "orchestrator.panel.root" || key.startsWith("orchestrator.panel.orchestrator")) continue;
			expect(en[key], `English text for ${key}`).not.toMatch(/orchestrator/i);
			expect(zh[key], `Chinese text for ${key}`).not.toMatch(/orchestrator|编排者/i);
		}
		expect(en["orchestrator.panel.root"]).toBe("Orchestrator");
		expect(zh["orchestrator.panel.root"]).toBe("编排者");
	});

	test("Chinese only uses placeholders defined by English", () => {
		for (const key of getMessageKeys()) {
			const english = placeholders(en[key]);
			for (const placeholder of placeholders(zh[key])) {
				expect(english, `placeholder {${placeholder}} in ${key}`).toContain(placeholder);
			}
		}
	});

	test("Chinese translates interactive labels added for localized UI", () => {
		const keys = [
			"sessionSelector.titleAll",
			"modelSelector.modelName",
			"trustManager.trust",
			"bash.outputTruncated",
			"tree.title",
			"todo.title",
			"mcp.approveBrowser",
			"llama.downloadModel",
		] as const;
		for (const key of keys) {
			expect(zh[key], `Chinese text for ${key}`).not.toBe(en[key]);
		}
	});

	test("model scope labels stay consistent with their selector context", () => {
		setLocale("zh");
		try {
			expect(t("modelSelector.scope")).toBe("Scope: ");
			expect(t("modelSelector.scopeAll")).toBe("all");
			expect(t("modelSelector.scopeScoped")).toBe("scoped");
			expect(t("modelSelector.scopeAction")).toBe("切换 scope");
			expect(t("modelSelector.scopeHint")).toBe(" (all/scoped)");
		} finally {
			setLocale("en");
		}
	});

	test("session metadata separates message count from age", () => {
		setLocale("zh");
		try {
			expect(t("sessionSelector.messageMeta", { count: 3, age: "6分钟前" })).toBe("3 条消息 · 6分钟前");
		} finally {
			setLocale("en");
		}
	});

	test("translates with interpolation and falls back to English", () => {
		setLocale("zh");
		try {
			expect(t("dialog.summarizeBranch")).toBe("是否总结该 branch？");
			expect(t("status.sessionNameSet", { name: "demo" })).toBe("session 名称已设为：demo");
			setLocale("en");
			expect(t("status.sessionNameSet", { name: "demo" })).toBe("Session name set: demo");
		} finally {
			setLocale("en");
		}
	});

	test("plurals pick the matching key", () => {
		setLocale("en");
		expect(tPlural(1, "common.yes", "common.no")).toBe("yes");
		expect(tPlural(2, "common.yes", "common.no")).toBe("no");
	});

	test("applyLanguageSetting updates the active locale", () => {
		expect(applyLanguageSetting("zh", {})).toBe("zh");
		expect(getLocale()).toBe("zh");
		expect(applyLanguageSetting("auto", { LANG: "en_US.UTF-8" })).toBe("en");
		expect(getLocale()).toBe("en");
	});
});
