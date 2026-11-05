import { getBuiltinModelDataGeneratedAt } from "vanora/ai/providers/all";
import { expect, it } from "vitest";
import { AuthStorage } from "../src/core/auth-storage.ts";
import { ModelRuntime } from "../src/core/model-runtime.ts";
import { InMemoryCodingAgentModelsStore } from "../src/core/models-store.ts";

const extensionProviderConfig = (id: string, name: string) => ({
	name,
	baseUrl: `https://${id}.test/v1`,
	apiKey: "test-key",
	api: "openai-completions" as const,
	models: [
		{
			id: `${id}-model`,
			name: `${name} Model`,
			reasoning: false,
			input: ["text" as const],
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
			contextWindow: 128000,
			maxTokens: 4096,
		},
	],
});

it("forks cached model catalogs without sharing their mutable provider state", async () => {
	const store = new InMemoryCodingAgentModelsStore();
	const parent = await ModelRuntime.create({
		credentials: AuthStorage.inMemory(),
		modelsPath: null,
		modelsStore: store,
	});
	const base = parent.getModel("anthropic", "claude-sonnet-4-5");
	if (!base) throw new Error("Static Anthropic model missing");
	const cached = { ...base, id: "cached-fork-model", name: "Cached fork model" };
	await store.write("anthropic", {
		models: [cached],
		checkedAt: Date.now(),
		lastModified: Math.max(Date.now(), getBuiltinModelDataGeneratedAt() ?? 0) + 1,
	});
	await parent.refresh({ allowNetwork: false });
	expect(parent.getModel("anthropic", cached.id)).toBeDefined();
	const child = await parent.fork();
	expect(parent.getModel("anthropic", cached.id)).toBeDefined();
	expect(child.getModel("anthropic", cached.id)).toBeDefined();
	await store.delete("anthropic");
	await parent.refresh({ allowNetwork: false });
	expect(parent.getModel("anthropic", cached.id)).toBeUndefined();
	expect(child.getModel("anthropic", cached.id)).toBeDefined();
});

it("keeps extension provider registrations isolated between parent and fork", async () => {
	const parent = await ModelRuntime.create({
		credentials: AuthStorage.inMemory(),
		modelsPath: null,
		modelsStore: new InMemoryCodingAgentModelsStore(),
	});
	const child = await parent.fork();
	const hasProvider = (runtime: ModelRuntime, providerId: string) =>
		runtime.getProviders().some((provider) => provider.id === providerId);

	child.registerProvider("child-only-provider", extensionProviderConfig("child-only-provider", "Child Only"));
	expect(hasProvider(child, "child-only-provider")).toBe(true);
	expect(child.getModel("child-only-provider", "child-only-provider-model")).toBeDefined();
	expect(hasProvider(parent, "child-only-provider")).toBe(false);
	expect(parent.getModel("child-only-provider", "child-only-provider-model")).toBeUndefined();

	parent.registerProvider("parent-only-provider", extensionProviderConfig("parent-only-provider", "Parent Only"));
	expect(hasProvider(parent, "parent-only-provider")).toBe(true);
	expect(hasProvider(child, "parent-only-provider")).toBe(false);
	expect(child.getModel("parent-only-provider", "parent-only-provider-model")).toBeUndefined();

	child.unregisterProvider("child-only-provider");
	expect(hasProvider(child, "child-only-provider")).toBe(false);
	expect(child.getModel("child-only-provider", "child-only-provider-model")).toBeUndefined();
	expect(hasProvider(parent, "parent-only-provider")).toBe(true);
	expect(hasProvider(parent, "child-only-provider")).toBe(false);

	parent.unregisterProvider("parent-only-provider");
	expect(hasProvider(parent, "parent-only-provider")).toBe(false);
	expect(hasProvider(child, "parent-only-provider")).toBe(false);
});

it("keeps availability snapshots independent between parent and fork", async () => {
	const parent = await ModelRuntime.create({
		credentials: AuthStorage.inMemory(),
		modelsPath: null,
		modelsStore: new InMemoryCodingAgentModelsStore(),
	});
	const child = await parent.fork();
	const parentSnapshot = parent.getAvailableSnapshot();
	const parentSnapshotValues = [...parentSnapshot];

	await child.refresh({ allowNetwork: false });

	expect(child.getAvailableSnapshot()).not.toBe(parentSnapshot);
	expect(parent.getAvailableSnapshot()).toBe(parentSnapshot);
	expect([...parent.getAvailableSnapshot()]).toEqual(parentSnapshotValues);
});
