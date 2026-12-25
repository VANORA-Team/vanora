(async () => {
const __bridge = globalThis.__vanoraScriptBridge;
delete globalThis.__vanoraScriptBridge;
const __outputEvent = globalThis.__vanoraScriptOutput;
delete globalThis.__vanoraScriptOutput;
delete globalThis.WebAssembly;

(function lockdown() {
    "use strict";
    const OVERRIDABLE = new Set(["constructor", "name", "message", "toString", "toLocaleString", "valueOf", "toJSON"]);
    const seen = new Set([globalThis]);
    const queue = [];
    const add = (value) => {
        if ((typeof value === "object" && value !== null) || typeof value === "function") {
            if (!seen.has(value)) {
                seen.add(value);
                queue.push(value);
            }
        }
    };
    function allowOverride(object, key, value, enumerable) {
        const { get, set } = Object.getOwnPropertyDescriptor(
            {
                get accessor() {
                    return value;
                },
                set accessor(next) {
                    if (this === object) {
                        throw new TypeError("Cannot assign to read only property '" + String(key) + "' of a built-in");
                    }
                    if ((typeof this !== "object" || this === null) && typeof this !== "function") return;
                    Object.defineProperty(this, key, { value: next, writable: true, enumerable: true, configurable: true });
                },
            },
            "accessor",
        );
        Object.defineProperty(object, key, { get, set, enumerable, configurable: false });
        add(get);
        add(set);
    }
    for (const key of Reflect.ownKeys(globalThis)) {
        const descriptor = Object.getOwnPropertyDescriptor(globalThis, key);
        add(descriptor.value);
        add(descriptor.get);
        add(descriptor.set);
        if ("value" in descriptor && descriptor.configurable) {
            Object.defineProperty(globalThis, key, { writable: false, configurable: false });
        }
    }
    add(Object.getPrototypeOf(function* () {}));
    add(Object.getPrototypeOf(async function () {}));
    add(Object.getPrototypeOf(async function* () {}));
    add(Object.getPrototypeOf(Int8Array));
    add(Object.getPrototypeOf([][Symbol.iterator]()));
    add(Object.getPrototypeOf(new Map()[Symbol.iterator]()));
    add(Object.getPrototypeOf(new Set()[Symbol.iterator]()));
    add(Object.getPrototypeOf(""[Symbol.iterator]()));
    add(Object.getPrototypeOf(/a/[Symbol.matchAll]("")));
    if (typeof Iterator === "function") {
        if (typeof Iterator.prototype.map === "function") add(Object.getPrototypeOf([].values().map((x) => x)));
        if (typeof Iterator.from === "function") add(Object.getPrototypeOf(Iterator.from({ next() {} })));
    }
    while (queue.length > 0) {
        const object = queue.pop();
        add(Object.getPrototypeOf(object));
        const descriptors = Object.getOwnPropertyDescriptors(object);
        for (const key of Reflect.ownKeys(descriptors)) {
            const descriptor = descriptors[key];
            if ("value" in descriptor) {
                add(descriptor.value);
                if (
                    descriptor.writable &&
                    descriptor.configurable &&
                    (object === Object.prototype || OVERRIDABLE.has(key))
                ) {
                    allowOverride(object, key, descriptor.value, descriptor.enumerable);
                }
            } else {
                add(descriptor.get);
                add(descriptor.set);
            }
        }
        Object.freeze(object);
    }
})();
const __jsonParse = JSON.parse;
const __stringify = JSON.stringify;
// A string that was cut inside an emoji contains half of it. The host cannot
// read the escape that JSON.stringify writes for that, so it gets U+FFFD.
function __jsonStringify(value) {
    const json = __stringify(value);
    if (json === undefined || !json.includes("\\ud")) return json;
    return json.replace(/\\(?:\\|ud[89a-f][0-9a-f]{2})/g, (escape) => escape === "\\\\" ? escape : "\\ufffd");
}
const __manifest = __jsonParse(__VANORA_MANIFEST__);
const __args = __jsonParse(__VANORA_ARGS__);
const __MAX_OUTPUT_CHARS = __VANORA_MAX_OUTPUT_CHARS__;
const __MAX_OUTPUT_ITEMS = __VANORA_MAX_OUTPUT_ITEMS__;
const __output = [];
const __consoleOutput = [];
const __outputItems = [];
let __outputSize = 0;
let __fatalOutputError;
let __finished = false;
// The script begins on the first line of the function around it, so the engine
// counts its lines as its author does. Only the columns of that line are
// shifted, and in frames with parentheses the engine counts them from zero.
const __SCRIPT_START = "(async function () {";
function __errorText(error) {
    const head = error.message ? error.name + ": " + error.message : String(error.name);
    const frames = typeof error.stack === "string"
        ? error.stack.split("\n")
            // Frames of this file say nothing to the author of the script.
            .filter((line) => line.trim() && !line.includes("(eval_script:") && !line.includes("at eval (native)"))
            .map((line) => line.replace(/(\(?)<input>:1:(\d+)/, (_, call, column) => call + "<input>:1:" + (column - __SCRIPT_START.length + call.length)))
        : [];
    return [head, ...frames].join("\n");
}
function __format(value) {
    if (typeof value === "string") return value;
    if (value instanceof Error) return __errorText(value);
    if (typeof value === "number") return String(value);
    try {
        const json = __jsonStringify(value);
        return json === undefined ? String(value) : json;
    } catch {
        return String(value);
    }
}
function __outputText(value) {
    if (value === undefined || value === null || (typeof value !== "object" && typeof value !== "function")) {
        return String(value);
    }
    const json = __jsonStringify(value);
    return json === undefined ? String(value) : json;
}
function __renderError(error) {
    if (error instanceof Error) return __errorText(error);
    return __format(error);
}
function __outputCount() {
    return __output.length + __consoleOutput.length;
}
function __checkOutputLimit() {
    if (__outputSize > __MAX_OUTPUT_CHARS || __outputCount() >= __MAX_OUTPUT_ITEMS) {
        __fatalOutputError = `workflow output exceeded the limit of ${__MAX_OUTPUT_CHARS} characters or ${__MAX_OUTPUT_ITEMS} text() and console calls.`;
        throw new RangeError(__fatalOutputError);
    }
}
function __addOutput(rendered, isConsole) {
    if (__finished) return;
    if (__fatalOutputError) throw new RangeError(__fatalOutputError);
    rendered = rendered.toWellFormed();
    __outputSize += rendered.length;
    __checkOutputLimit();
    if (isConsole) __consoleOutput.push(rendered);
    else __output.push(rendered);
    __outputItems.push(isConsole ? { type: "text", text: rendered, console: true } : { type: "text", text: rendered });
    __outputEvent(rendered + "\n");
}
function text(value) {
    let rendered;
    try {
        rendered = __outputText(value);
    } catch (error) {
        throw new TypeError(error instanceof Error ? error.message : String(error));
    }
    __addOutput(rendered, false);
}
function __emitConsole(values) {
    if (__finished) return;
    if (__fatalOutputError) throw new RangeError(__fatalOutputError);
    __addOutput(values.map(__format).join(" "), true);
}
const console = Object.freeze(Object.fromEntries(
    ["log", "info", "warn", "error", "debug"].map((level) => [level, (...values) => __emitConsole(values)])
));
const tools = Object.create(null);
const ALL_TOOLS = [];
function __checkToolArity(name, args) {
    // Keep the standard Array.map callback signature for existing workflows
    // such as parallel(steps.map(agent)). Ordinary positional options are errors.
    const mapped = args.length === 3 && Array.isArray(args[2]) &&
        Number.isInteger(args[1]) && args[1] >= 0 && args[1] < args[2].length &&
        args[2][args[1]] === args[0];
    if (args.length > 1 && !mapped) throw new TypeError(`${name}() expects one argument`);
}
for (const item of __manifest) {
    const invoke = async (...args) => {
        if (__fatalOutputError) throw new RangeError(__fatalOutputError);
        __checkToolArity(`tools.${item.js_name}`, args);
        const raw = await __bridge(item.name, __jsonStringify(args[0] === undefined ? {} : args[0]));
        const result = __jsonParse(raw);
        if (!result.ok) throw new Error(result.error || "nested tool call failed");
        return result.value;
    };
    if (!(item.js_name in tools)) {
        tools[item.js_name] = invoke;
        ALL_TOOLS.push(Object.freeze({
            name: item.js_name,
            description: item.description,
            inputSchema: item.inputSchema,
        }));
    }
    if (!(item.name in tools)) tools[item.name] = invoke;
}
Object.freeze(tools);
Object.freeze(ALL_TOOLS);
async function agent(input) {
    __checkToolArity("agent", arguments);
    if (typeof input !== "object" || input === null || Array.isArray(input)) {
        throw new TypeError("agent() expects an object with required `agent`, `task`, and `isolation` ('direct' or 'worktree')");
    }
    const request = { ...input };
    if (request.background === undefined) request.background = false;
    return tools.agent(request);
}
async function parallel(tasks) {
    if (!Array.isArray(tasks)) throw new TypeError("parallel expects an array");
    for (const [index, task] of tasks.entries()) {
        if (!(task instanceof Promise)) {
            throw new TypeError("parallel item " + (index + 1) + " must be a Promise (agent(...) returns a Promise)");
        }
    }
    const results = await Promise.allSettled(tasks);
    return results.map((result) => result.status === "fulfilled" ? result.value : {
        status: "failed",
        error: result.reason instanceof Error ? result.reason.message : __format(result.reason),
    });
}
async function pipeline(items, mapper) {
    if (!Array.isArray(items)) throw new TypeError("pipeline expects an array");
    if (typeof mapper !== "function") throw new TypeError("pipeline expects a function");
    const results = [];
    for (const item of items) results.push(await mapper(item));
    return results;
}
function phase(name) {
    if (__finished) return;
    text("## phase: " + String(name));
}
const __comparable = (name) => name.toLowerCase().replace(/[^a-z0-9]/g, "");
function __guard(target, label, names, hint) {
    return new Proxy(target, {
        get(object, property, receiver) {
            if (typeof property !== "string" || property in object || property in Object.prototype || property === "then" || property === "toJSON") {
                return Reflect.get(object, property, receiver);
            }
            const wanted = __comparable(property);
            const exact = names.filter((name) => __comparable(name) === wanted);
            const close = exact.length > 0
                ? exact
                : names.filter((name) => wanted && (__comparable(name).includes(wanted) || wanted.includes(__comparable(name))));
            let message = label + "." + property + " does not exist.";
            if (close.length > 0) message += " Did you mean " + close.slice(0, 5).map((name) => label + "." + name).join(", ") + "?";
            else if (names.length <= 20) message += " Available: " + names.join(", ") + ".";
            if (hint) message += " " + hint;
            throw new TypeError(message);
        }
    });
}
const toolsProxy = __guard(tools, "tools", ALL_TOOLS.map((tool) => tool.name), "ALL_TOOLS lists every tool available in workflow.");
Object.defineProperty(globalThis, "args", { value: __args, enumerable: true });
Object.defineProperty(globalThis, "tools", { value: toolsProxy, enumerable: true });
Object.defineProperty(globalThis, "agent", { value: agent, enumerable: true });
Object.defineProperty(globalThis, "parallel", { value: parallel, enumerable: true });
Object.defineProperty(globalThis, "pipeline", { value: pipeline, enumerable: true });
Object.defineProperty(globalThis, "phase", { value: phase, enumerable: true });
Object.defineProperty(globalThis, "ALL_TOOLS", { value: ALL_TOOLS, enumerable: true });
Object.defineProperty(globalThis, "console", { value: console, enumerable: true });
Object.defineProperty(globalThis, "text", { value: text, enumerable: true });
const __exit = Object.freeze({});
function exit() {
    if (__finished) return;
    __finished = true;
    throw __exit;
}
Object.defineProperty(globalThis, "exit", { value: exit, enumerable: true });
let __value;
try {
    const __run = (0, eval)(__SCRIPT_START + __VANORA_CODE__ + "\n})");
    __value = await __run();
} catch (error) {
    if (error !== __exit && !__finished && !__fatalOutputError) {
        return __jsonStringify({ ok: false, output: __output, consoleOutput: __consoleOutput, outputItems: __outputItems, error: __renderError(error) });
    }
}
if (__fatalOutputError) {
    return __jsonStringify({ ok: false, output: __output, consoleOutput: __consoleOutput, outputItems: __outputItems, error: __fatalOutputError });
}
function __successResult(includeValue) {
    try {
        return __jsonStringify({
            ok: true,
            output: __output,
            consoleOutput: __consoleOutput,
            outputItems: __outputItems,
            ...(includeValue && typeof __value !== "undefined" ? { value: __value } : {})
        });
    } catch (error) {
        return __jsonStringify({ ok: false, output: __output, consoleOutput: __consoleOutput, outputItems: __outputItems, error: __renderError(error) });
    }
}
if (__finished) return __successResult(false);
return __successResult(true);
})()
