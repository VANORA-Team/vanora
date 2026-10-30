import { type EnvironmentLike, type LanguageSetting, type Locale, resolveLocale } from "./locale.ts";
import en from "./locales/en.json" with { type: "json" };
import zh from "./locales/zh.json" with { type: "json" };

export {
	detectLocaleFromEnv,
	isLanguageSetting,
	isLocale,
	type LanguageSetting,
	type Locale,
	normalizeLocale,
	resolveLocale,
	SUPPORTED_LOCALES,
} from "./locale.ts";

/** Message key, derived from the English catalog. */
export type MessageKey = keyof typeof en;

export type MessageParams = Record<string, string | number>;

const CATALOGS: Record<Locale, Record<MessageKey, string>> = {
	en,
	zh: zh as Record<MessageKey, string>,
};

let currentLocale: Locale = "en";

export function setLocale(locale: Locale): void {
	currentLocale = locale;
}

export function getLocale(): Locale {
	return currentLocale;
}

/** Resolve and apply a locale from the language setting and environment overrides. */
export function applyLanguageSetting(setting: LanguageSetting | undefined, env?: EnvironmentLike): Locale {
	const locale = resolveLocale(setting, env);
	setLocale(locale);
	return locale;
}

function interpolate(template: string, params?: MessageParams): string {
	if (!params) return template;
	return template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name: string) => {
		const value = params[name];
		return value === undefined ? match : String(value);
	});
}

/** Translate a message key, falling back to English for missing translations. */
export function t(key: MessageKey, params?: MessageParams): string {
	const template = CATALOGS[currentLocale][key] ?? en[key];
	return interpolate(template, params);
}

/** Select the singular or plural English key for `count` and translate it. */
export function tPlural(count: number, singular: MessageKey, plural: MessageKey, params?: MessageParams): string {
	return t(count === 1 ? singular : plural, { count, ...params });
}

export function getMessageKeys(): MessageKey[] {
	return Object.keys(en) as MessageKey[];
}
