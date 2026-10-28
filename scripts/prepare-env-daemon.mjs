#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../packages/env/", import.meta.url));
const platform = process.platform === "win32" ? "windows" : process.platform;
const executable = process.platform === "win32" ? "vanora-env.exe" : "vanora-env";
const destination = join(root, "bin", `vanora-env-${platform}-${process.arch}`, executable);
let version;
try {
	({ version } = JSON.parse(readFileSync(join(root, "package.json"), "utf8")));
} catch (error) {
	throw new Error("Cannot read the remote execution program version", { cause: error });
}

// Release CI supplies all platforms. Local builds compile the host program from the same source tree.
if (!process.env.CI || !existsSync(destination)) {
	execFileSync("cargo", ["build", "--manifest-path", join(root, "daemon/Cargo.toml"), "--release", "--locked", "--offline"], {
		stdio: "inherit",
	});
	mkdirSync(dirname(destination), { recursive: true });
	copyFileSync(join(root, "daemon/target/release", executable), destination);
}
const output = execFileSync(destination, ["--version"], { encoding: "utf8" }).trim();
if (output !== `vanora-env ${version}`) throw new Error(`Unexpected remote execution program version: ${output}`);
console.log(`Prepared ${destination}`);
