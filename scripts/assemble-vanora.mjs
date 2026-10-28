#!/usr/bin/env node

import { cpSync, existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { VANORA_MODULES } from "./vanora-modules.mjs";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const target = join(root, "packages/coding-agent/dist");

function rewriteImports(directory) {
	for (const entry of readdirSync(directory, { withFileTypes: true })) {
		const path = join(directory, entry.name);
		if (entry.isDirectory()) {
			rewriteImports(path);
		} else if (/\.(?:js|ts)$/.test(entry.name)) {
			const before = readFileSync(path, "utf8");
			let after = before.replace(/(["'])@vanora\/(agent|ai|chord|codemode|durable|env|mcp|telemetry|tui)(?=[/"'])/g, "$1vanora/$2");
			if (entry.name.endsWith(".d.ts")) {
				// TypeScript erases JSON import attributes while emitting declarations.
				after = after.replace(/(from ["'][^"']+\.json["']);/g, '$1 with { type: "json" };');
			}
			if (before !== after) writeFileSync(path, after);
		}
	}
}

// Preserve each module's dist-relative worker, model-data, native, and daemon paths.
for (const name of VANORA_MODULES) {
	const source = join(root, "packages", name);
	if (!existsSync(join(source, "dist/index.js"))) throw new Error(`Build ${name} before assembling Vanora`);
	rmSync(join(target, "modules", name), { force: true, recursive: true });
	for (const resource of ["dist", "native", "bin", "LICENSES"]) {
		if (existsSync(join(source, resource))) {
			cpSync(join(source, resource), join(target, "modules", name, resource), { recursive: true });
		}
	}
}
rewriteImports(target);
console.log("Assembled Vanora modules and runtime resources.");
