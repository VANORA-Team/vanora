import * as bundledPiAgentCore from "@vanora/agent";
import * as bundledPiAi from "@vanora/ai";
import * as bundledPiAiCompat from "@vanora/ai/compat";
import * as bundledPiAiModels from "@vanora/ai/models";
import * as bundledPiAiOauth from "@vanora/ai/oauth";
import * as bundledPiAiProviders from "@vanora/ai/providers/all";
import * as bundledPiTui from "@vanora/tui";
import * as bundledTypebox from "typebox";
import * as bundledTypeboxCompile from "typebox/compile";
import * as bundledTypeboxValue from "typebox/value";
import * as bundledVanora from "../../index.ts";

/** Modules available to extensions in source and compiled binary runtimes. */
export const VIRTUAL_MODULES: Record<string, unknown> = {
	typebox: bundledTypebox,
	"typebox/compile": bundledTypeboxCompile,
	"typebox/value": bundledTypeboxValue,
	"@sinclair/typebox": bundledTypebox,
	"@sinclair/typebox/compile": bundledTypeboxCompile,
	"@sinclair/typebox/value": bundledTypeboxValue,
	vanora: bundledVanora,
	"vanora/sdk": bundledVanora,
	"vanora/agent": bundledPiAgentCore,
	"vanora/tui": bundledPiTui,
	"vanora/ai": bundledPiAi,
	"vanora/ai/compat": bundledPiAiCompat,
	"vanora/ai/models": bundledPiAiModels,
	"vanora/ai/oauth": bundledPiAiOauth,
	"vanora/ai/providers/all": bundledPiAiProviders,
};
