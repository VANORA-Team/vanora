import { fileURLToPath } from "node:url";
import { defineConfig } from "vitest/config";

export default defineConfig({
	test: {
		environment: "node",
	},
	resolve: {
		conditions: ["source"],
		alias: [{ find: /^vanora\/durable\/testing$/, replacement: fileURLToPath(new URL("../durable/src/testing/index.ts", import.meta.url)) }],
	},
	ssr: { resolve: { conditions: ["source"] } },
});
