#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { installConsumer, packageConsumerDirectoryName, smokeTestNpmConsumer } from "./local-package-install.mjs";
import { produceArtifactSet } from "./package-artifacts.mjs";
import { codingAgentName, smokeTestCodingAgent } from "./coding-agent-smoke.mjs";
import { execNpmSync } from "./npm-command.mjs";

const artifacts = join(process.cwd(), ".artifacts");
mkdirSync(artifacts, { recursive: true });
const root = mkdtempSync(join(artifacts, "vanora-package-install-"));
try {
	const artifactSet = produceArtifactSet({ build: false, outDir: join(root, "artifacts"), repoRoot: process.cwd() });
	for (const pkg of artifactSet.packages) {
		const directory = join(root, "consumers", packageConsumerDirectoryName(pkg.name));
		installConsumer({ artifactSet, directory, packageNames: [pkg.name] });
		smokeTestNpmConsumer({ artifactSet, directory, packageName: pkg.name });
		if (pkg.name === codingAgentName) {
			smokeTestCodingAgent(directory);
			const home = join(directory, "home");
			mkdirSync(home, { recursive: true });
			cpSync(new URL("./vanora-consumer/", import.meta.url), join(directory, "check"), { recursive: true });
			// Install the consumer's own Node types rather than inheriting monorepo declarations.
			execNpmSync(["install", "--ignore-scripts", "--no-audit", "--no-fund", "--save-exact", "@types/node@22.19.19"], {
				cwd: directory, stdio: "inherit", timeout: 300_000,
			});
			execFileSync(process.execPath, [join(process.cwd(), "node_modules/typescript/bin/tsc"),
				"--ignoreConfig", "--noEmit", "--strict", "--module", "nodenext", "--moduleResolution", "nodenext",
				"--target", "es2022", "check/types.ts"], { cwd: directory, stdio: "inherit", timeout: 60_000 });
			execFileSync(process.execPath, [join(directory, "check/check.mjs")], {
				cwd: directory,
				env: {
					...process.env,
					HOME: home,
					USERPROFILE: home,
					VANORA_AGENT_DIR: join(home, ".vanora/agent"),
					VANORA_OFFLINE: "1",
					VANORA_TELEMETRY: "0",
					TMPDIR: root,
				},
				stdio: "inherit",
				timeout: 30_000,
			});
		}
	}
	console.log(`Verified ${artifactSet.packages.length} isolated package consumers.`);
} finally {
	rmSync(root, { force: true, recursive: true });
}
