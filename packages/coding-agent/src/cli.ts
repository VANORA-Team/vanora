#!/usr/bin/env node
import { setupCli } from "./cli/setup.ts";
import { runStatusCommand } from "./cli/status.ts";
import { main } from "./main.ts";

setupCli();
const argv = process.argv.slice(2);
// `status` is a read-only one-shot command: it mirrors the persisted report's exit code.
if (argv[0] === "status") runStatusCommand(argv.slice(1));
else main(argv);
