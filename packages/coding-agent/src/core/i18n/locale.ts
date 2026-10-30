/**
 * Supported UI locales and locale resolution.
 *
 * Locale resolution order:
 * 1. `--lang` CLI flag (resolved by the caller)
 * 2. `VANORA_LANGUAGE` environment variable
 * 3. `language` setting when it is not `"auto"`
 * 4. `LC_ALL` / `LC_MESSAGES` / `LANG` terminal locale
 * 5. English
 */

export const SUPPORTED_LOCALES = ["en", "zh"] as const;

export type Locale = (typeof SUPPORTED_LOCALES)[number];

/** Persisted `language` setting. `"auto"` follows the terminal locale. */
export type LanguageSetting = "auto" | Locale;

export type EnvironmentLike = Record<string, string | undefined>;

export function isLocale(value: unknown): value is Locale {
	return typeof value === "string" && (SUPPORTED_LOCALES as readonly string[]).includes(value);
}

/** Normalize a POSIX/BCP-47 tag such as `zh_CN.UTF-8` or `en-US` to a supported locale. */
export function normalizeLocale(value: string | undefined): Locale | undefined {
	if (!value) return undefined;
	const primary = value
		.trim()
		.toLowerCase()
		.split(/[.:@_-]/)[0];
	if (primary === "zh" || primary === "en") return primary;
	return undefined;
}

export function isLanguageSetting(value: unknown): value is LanguageSetting {
	return value === "auto" || isLocale(value);
}

/** Read the terminal locale from environment variables. */
export function detectLocaleFromEnv(env: EnvironmentLike = process.env): Locale | undefined {
	return normalizeLocale(env.LC_ALL) ?? normalizeLocale(env.LC_MESSAGES) ?? normalizeLocale(env.LANG);
}

export function resolveLocale(setting: LanguageSetting | undefined, env: EnvironmentLike = process.env): Locale {
	const override = normalizeLocale(env.VANORA_LANGUAGE);
	if (override) return override;
	if (isLocale(setting)) return setting;
	return detectLocaleFromEnv(env) ?? "en";
}
