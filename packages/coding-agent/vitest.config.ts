import { defineConfig, mergeConfig } from "vitest/config";
import baseConfig, { workspaceSourcePaths } from "../../vitest.base.ts";

export default mergeConfig(
	baseConfig,
	defineConfig({
		test: {
			globals: true,
			environment: "node",
			testTimeout: 30000,
			// Tests run offline by default; opt in with allowNetwork() from test/test-network-env.ts.
			// Pin the UI language so English assertions do not depend on the developer's locale.
			env: { VANORA_OFFLINE: "1", VANORA_LANGUAGE: "en" },
			unstubEnvs: true,
			reporters: process.env.GITHUB_ACTIONS ? ["dot", "github-actions"] : ["dot"],
			silent: "passed-only",
			server: {
				deps: {
					external: [/@silvia-odwyer\/photon-node/],
				},
			},
		},
		resolve: {
			alias: [
				{ find: /^(?:@vanora|vanora)\/ai$/, replacement: workspaceSourcePaths.aiIndex },
				{ find: /^(?:@vanora|vanora)\/agent$/, replacement: workspaceSourcePaths.agentIndex },
			],
		},
	}),
);
