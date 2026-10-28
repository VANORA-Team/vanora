import * as durable from "@vanora/durable";
import * as environment from "@vanora/durable/env";
import * as jsonl from "@vanora/durable/storage/jsonl";
import * as sqlite from "@vanora/durable/storage/sqlite";

// Keep runtime-neutral public entry points live so the browser smoke build
// catches accidental imports of Node-only adapters or built-ins.
console.log(Object.keys(durable), Object.keys(environment), Object.keys(jsonl), Object.keys(sqlite));
