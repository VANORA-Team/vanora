import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import * as sdk from "vanora";
import * as sdkAlias from "vanora/sdk";
import * as ai from "vanora/ai";
import * as agent from "vanora/agent";
import * as tui from "vanora/tui";
import * as mcp from "vanora/mcp";
import * as codemode from "vanora/codemode";
import * as durable from "vanora/durable";
import * as env from "vanora/env";
import * as chord from "vanora/chord";

const require = createRequire(import.meta.url);
const packageRoot = dirname(fileURLToPath(import.meta.resolve("vanora/package.json")));
let manifest;
try {
	manifest = JSON.parse(readFileSync(join(packageRoot, "package.json"), "utf8"));
} catch (error) {
	throw new Error("Cannot read the installed Vanora manifest", { cause: error });
}
assert.deepEqual(Object.keys(manifest.bin), ["vanora"]);
assert.equal(sdk.createAgentSession, sdkAlias.createAgentSession);
assert.equal(typeof mcp.McpClient, "function");
assert.equal(typeof durable.Harness.open, "function");
assert.equal(typeof chord.createHost, "function");
assert.ok(!Object.keys(manifest.dependencies).some((name) => name.startsWith("@vanora/")));
for (const name of ["ai", "agent", "tui", "mcp", "codemode", "durable", "env", "chord", "telemetry"]) {
	assert.ok(existsSync(fileURLToPath(import.meta.resolve(`vanora/${name}`))));
}
for (const resource of [
	"dist/modules/ai/dist/providers/data/anthropic.json",
	"dist/modules/codemode/dist/runtime/worker.js",
	"dist/core/export-html/template.html",
	"dist/modes/interactive/theme/dark.json",
	"dist/modes/interactive/assets/vanora-logo.png",
]) assert.ok(existsSync(join(packageRoot, resource)), resource);
assert.ok(existsSync(require.resolve("quickjs-wasi/quickjs.wasm")));
const nativeRoot = join(packageRoot, "dist/modules/tui/native", process.platform, "prebuilds", `${process.platform}-${process.arch}`);
const nativeName = process.platform === "linux" ? "linux-platform-x11.node" : `${process.platform}-platform.node`;
if (["linux", "darwin", "win32"].includes(process.platform)) {
	assert.ok(existsSync(join(nativeRoot, nativeName)), `native helper: ${nativeName}`);
	require(join(nativeRoot, nativeName));
}
const sandbox = new codemode.CodemodeSandbox({ tools: [] });
try {
	const result = await sandbox.execute("return 40 + 2");
	assert.equal(result.ok, true);
	assert.equal(result.value, 42);
} finally {
	await sandbox.close();
}
const eventBus = sdk.createEventBus();
let shared;
eventBus.on("vanora-shared-modules", (value) => { shared = value; });
const loader = new sdk.DefaultResourceLoader({
	cwd: process.cwd(), agentDir: process.env.VANORA_AGENT_DIR,
	eventBus, additionalExtensionPaths: [fileURLToPath(new URL("./extension.ts", import.meta.url))],
	noSkills: true, noPromptTemplates: true, noThemes: true, noContextFiles: true,
});
await loader.reload();
assert.deepEqual(loader.getExtensions().errors, []);
assert.ok(shared, "extension factory ran");
for (const [name, value] of Object.entries({ AgentSession: sdk.AgentSession, SessionManager: sdk.SessionManager,
	Agent: agent.Agent, Text: tui.Text, createModels: ai.createModels, CodemodeSandbox: codemode.CodemodeSandbox })) {
	assert.equal(shared[name], value, `${name} shares its module instance with extensions`);
}
assert.match(ai.formatUserAgent(), /^vanora\//);
const connection = new env.Connection({ command: [env.localDaemon()] });
try {
	assert.equal((await connection.info()).version, manifest.version);
} finally {
	connection.close();
}
console.log("Vanora SDK, extension instances, codemode, native helpers and remote execution program passed.");
