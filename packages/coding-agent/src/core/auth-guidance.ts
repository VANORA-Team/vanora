import { join } from "node:path";
import { getDocsPath } from "../config.ts";
import { t } from "./i18n/index.ts";

const UNKNOWN_PROVIDER = "unknown";

export function getProviderLoginHelp(): string {
	return [
		t("authGuidance.loginHelp"),
		`  ${join(getDocsPath(), "providers.md")}`,
		`  ${join(getDocsPath(), "models.md")}`,
	].join("\n");
}

export function formatNoModelsAvailableMessage(): string {
	return t("authGuidance.noModels", { help: getProviderLoginHelp() });
}

export function formatNoModelSelectedMessage(): string {
	return t("authGuidance.noModelSelected", { help: getProviderLoginHelp() });
}

export function formatNoApiKeyFoundMessage(provider: string): string {
	const providerDisplay = provider === UNKNOWN_PROVIDER ? t("authGuidance.selectedModel") : provider;
	return t("authGuidance.noApiKey", { provider: providerDisplay, help: getProviderLoginHelp() });
}
