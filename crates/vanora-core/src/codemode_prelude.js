(async () => {
const __bridge = globalThis.__vanoraCodeModeBridge;
delete globalThis.__vanoraCodeModeBridge;
const __outputEvent = globalThis.__vanoraCodeModeOutput;
delete globalThis.__vanoraCodeModeOutput;
const __discovery = globalThis.__vanoraCodeModeDiscovery;
delete globalThis.__vanoraCodeModeDiscovery;
const __modelBridge = globalThis.__vanoraCodeModeModels;
delete globalThis.__vanoraCodeModeModels;
const __started = globalThis.__vanoraCodeModeStarted;
delete globalThis.__vanoraCodeModeStarted;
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
__started();
const __manifest = __VANORA_MANIFEST__;
const __jsonParse = JSON.parse;
const __jsonStringify = JSON.stringify;
const __store = new Map(Object.entries(__jsonParse(__VANORA_STORE__)).map(([key, value]) => [key, __jsonStringify(value)]));
const __storeWrites = new Map();
const __MAX_STORE_VALUE_CHARS = __VANORA_MAX_STORE_VALUE_CHARS__;
const __MAX_STORE_TOTAL_CHARS = __VANORA_MAX_STORE_TOTAL_CHARS__;
const __MAX_OUTPUT_CHARS = __VANORA_MAX_OUTPUT_CHARS__;
const __MAX_OUTPUT_ITEMS = __VANORA_MAX_OUTPUT_ITEMS__;
const __STORE_HINT = "store() is for small state such as IDs or summaries. Show images with image(), keep large data in variables, or write it to a file with a tool.";
const __IMAGE_HELPER_EXPECTS = 'image expects a non-empty image URL string, an object with image_url, or an image block { type: "image", data, mimeType }';
let __storedChars = 0;
for (const [key, json] of __store) __storedChars += key.length + json.length;
function store(key, value) {
    if (__finished) return;
    if (typeof key !== "string") throw new TypeError("store() key must be a string");
    const previous = __store.has(key) ? key.length + __store.get(key).length : 0;
    if (value === undefined) {
        __store.delete(key);
        __storedChars -= previous;
        __storeWrites.set(key, undefined);
        return;
    }
    let serialized;
    try {
        serialized = __jsonStringify(value);
    } catch (error) {
        throw new TypeError(`store(${__jsonStringify(key)}) value is not JSON-serializable: ${__format(error)}`);
    }
    if (serialized === undefined) throw new TypeError(`store(${__jsonStringify(key)}) value is not JSON-serializable`);
    if (serialized.length > __MAX_STORE_VALUE_CHARS) {
        throw new RangeError(`store(${__jsonStringify(key)}) value has ${serialized.length} characters of JSON, more than the limit of ${__MAX_STORE_VALUE_CHARS}. ${__STORE_HINT}`);
    }
    const next = __storedChars - previous + key.length + serialized.length;
    if (next > __MAX_STORE_TOTAL_CHARS) {
        throw new RangeError(`store is full: stored values would exceed ${__MAX_STORE_TOTAL_CHARS} characters of JSON. Delete keys with store(key, undefined). ${__STORE_HINT}`);
    }
    __store.set(key, serialized);
    __storedChars = next;
    __storeWrites.set(key, serialized);
}
function load(key) {
    if (typeof key !== "string") throw new TypeError("load() key must be a string");
    const serialized = __store.get(key);
    return serialized === undefined ? undefined : __jsonParse(serialized);
}
function __storeWritesValue() {
    const set = Object.create(null);
    const deleted = [];
    for (const [key, serialized] of __storeWrites) {
        if (serialized === undefined) deleted.push(key);
        else set[key] = __jsonParse(serialized);
    }
    return { set, delete: deleted };
}
function __discover(operation, args) {
    const result = __jsonParse(__discovery(operation, __jsonStringify(args)));
    if (!result.ok) throw new TypeError(result.error || "tool discovery failed");
    return result.value;
}
async function searchTools(query, options = {}) {
    return __discover("searchTools", [query, options]);
}
async function describeTool(name) {
    return __discover("describeTool", [name]);
}
async function describeNamespace(name) {
    return __discover("describeNamespace", [name]);
}
async function __model(operation, args) {
    const raw = await __modelBridge(operation, __jsonStringify(args));
    const result = __jsonParse(raw);
    if (!result.ok) throw new Error(result.error || "model call failed");
    return result.value;
}
const models = Object.freeze({
    getModelsOfType: async (type, provider) => __model("getModelsOfType", [type, provider]),
    getAvailableOfType: async (type, provider) => __model("getAvailableOfType", [type, provider]),
    getModelOfType: async (type, provider, id) => __model("getModelOfType", [type, provider, id]),
    classify: async (model, context) => __model("classify", [model, context]),
    generateImages: async (model, context, options) => __model(
        "generateImages",
        options === undefined ? [model, context] : [model, context, options],
    ),
});
const __output = [];
const __consoleOutput = [];
const __imageOutput = [];
const __outputItems = [];
let __outputSize = 0;
let __fatalOutputError;
let __finished = false;
function __errorText(error) {
    const head = error.message ? error.name + ": " + error.message : String(error.name);
    const frames = typeof error.stack === "string"
        ? error.stack.split("\n").filter((line) => line.trim() && !line.includes("codemode-prelude.js") && !line.includes("codemode_prelude.js"))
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
    return __output.length + __consoleOutput.length + __imageOutput.length;
}
function __checkOutputLimit() {
    if (__outputSize > __MAX_OUTPUT_CHARS || __outputCount() >= __MAX_OUTPUT_ITEMS) {
        __fatalOutputError = `script output exceeded the limit of ${__MAX_OUTPUT_CHARS} characters or ${__MAX_OUTPUT_ITEMS} text(), image(), and console calls. Print a summary instead, or write large data to a file with a tool.`;
        throw new RangeError(__fatalOutputError);
    }
}
function __addOutput(rendered, isConsole) {
    if (__finished) return;
    if (__fatalOutputError) throw new RangeError(__fatalOutputError);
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
function __imageUrl(value) {
    if (typeof value === "string") return value;
    if (typeof value !== "object" || value === null || Array.isArray(value)) {
        throw new TypeError(__IMAGE_HELPER_EXPECTS);
    }
    if (value.image_url !== undefined) {
        if (typeof value.image_url !== "string") throw new TypeError(__IMAGE_HELPER_EXPECTS);
        return value.image_url;
    }
    if (typeof value.type !== "string") throw new TypeError(__IMAGE_HELPER_EXPECTS);
    if (value.type !== "image") {
        throw new TypeError('image only accepts image blocks, got "' + value.type + '"');
    }
    if (typeof value.data !== "string" || value.data === "") throw new TypeError("image expected image block data");
    if (value.data.toLowerCase().startsWith("data:")) return value.data;
    return "data:;base64," + value.data;
}
const __IMAGE_SIGNATURES = [
    ["image/png", /^iVBORw0KGg/],
    ["image/jpeg", /^[/]9j[/](?!9)/],
    ["image/gif", /^R0lGOD[dl]h/],
    ["image/webp", /^UklG.{8}RUJQ/],
];
function image(value) {
    if (__finished) return;
    if (__fatalOutputError) throw new RangeError(__fatalOutputError);
    const url = __imageUrl(value);
    if (url === "") throw new TypeError(__IMAGE_HELPER_EXPECTS);
    const colon = url.indexOf(":");
    const scheme = colon === -1 ? "" : url.slice(0, colon).toLowerCase();
    if (scheme === "http" || scheme === "https") {
        throw new TypeError("remote image URLs are not supported in tool outputs. Pass a base64 data URI instead");
    }
    const comma = url.indexOf(",");
    const header = comma === -1 ? [] : url.slice(colon + 1, comma).split(";");
    if (scheme !== "data" || comma === -1 || header.slice(1).every((part) => part.toLowerCase() !== "base64")) {
        throw new TypeError("invalid image output. Pass a base64 data URI instead");
    }
    const data = url.slice(comma + 1).replace(/\s+/g, "");
    if (data.length % 4 !== 0 || !/^[A-Za-z0-9+/]+={0,2}$/.test(data)) {
        throw new TypeError("invalid image output. The image data is not valid base64 (truncated or corrupted?)");
    }
    const head = data.slice(0, 16);
    const signature = __IMAGE_SIGNATURES.find(([, pattern]) => pattern.test(head));
    if (!signature) {
        throw new TypeError("invalid image output. The image data is not a PNG, JPEG, GIF, or WebP image");
    }
    __outputSize += data.length;
    __checkOutputLimit();
    const item = { type: "image", data, mimeType: signature[0] };
    __imageOutput.push(item);
    __outputItems.push(item);
}
const console = Object.freeze(Object.fromEntries(
    ["log", "info", "warn", "error", "debug"].map((level) => [level, (...values) => __emitConsole(values)])
));
const tools = Object.create(null);
const ALL_TOOLS = [];
for (const item of __manifest) {
    const invoke = async (...args) => {
        if (__fatalOutputError) throw new RangeError(__fatalOutputError);
        const raw = await __bridge(item.name, __jsonStringify(args.length === 0 || args[0] === undefined ? {} : args[0]));
        const result = __jsonParse(raw);
        if (!result.ok) throw new Error(result.error || "nested tool call failed");
        return result.value;
    };
    if (!(item.js_name in tools)) {
        tools[item.js_name] = invoke;
        ALL_TOOLS.push(Object.freeze({ name: item.js_name, description: item.sample || item.description }));
    }
    if (!(item.name in tools)) tools[item.name] = invoke;
}
Object.freeze(tools);
Object.freeze(ALL_TOOLS);
async function agent(input) {
    const request = typeof input === "string" ? { agent: "default", task: input } : { ...input };
    if (request.background === undefined) request.background = false;
    return tools.agent(request);
}
async function parallel(tasks) {
    if (!Array.isArray(tasks)) throw new TypeError("parallel expects an array");
    for (const [index, task] of tasks.entries()) {
        if (!(task instanceof Promise)) {
            throw new TypeError("parallel item " + (index + 1) + " must be a Promise; call agent(...) before passing it to parallel");
        }
    }
    if (!__VANORA_WORKFLOW__) return Promise.all(tasks);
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
            message += ' Check for a member with "' + property + '" in ' + label + ".";
            throw new TypeError(message);
        }
    });
}
const toolsProxy = __guard(tools, "tools", ALL_TOOLS.map((tool) => tool.name), "ALL_TOOLS lists every tool; searchTools(query) finds tools by topic.");
Object.defineProperty(globalThis, "tools", { value: toolsProxy, enumerable: true });
Object.defineProperty(globalThis, "agent", { value: agent, enumerable: true });
Object.defineProperty(globalThis, "parallel", { value: parallel, enumerable: true });
Object.defineProperty(globalThis, "pipeline", { value: pipeline, enumerable: true });
Object.defineProperty(globalThis, "phase", { value: phase, enumerable: true });
Object.defineProperty(globalThis, "ALL_TOOLS", { value: ALL_TOOLS, enumerable: true });
Object.defineProperty(globalThis, "console", { value: console, enumerable: true });
Object.defineProperty(globalThis, "text", { value: text, enumerable: true });
Object.defineProperty(globalThis, "image", { value: image, enumerable: true });
Object.defineProperty(globalThis, "store", { value: store, enumerable: true });
Object.defineProperty(globalThis, "load", { value: load, enumerable: true });
Object.defineProperty(globalThis, "searchTools", { value: searchTools, enumerable: true });
Object.defineProperty(globalThis, "describeTool", { value: describeTool, enumerable: true });
Object.defineProperty(globalThis, "describeNamespace", { value: describeNamespace, enumerable: true });
Object.defineProperty(globalThis, "models", { value: models, enumerable: true });
const __exit = Object.freeze({});
function exit() {
    if (__finished) return;
    __finished = true;
    throw __exit;
}
Object.defineProperty(globalThis, "exit", { value: exit, enumerable: true });
let __value;
const __AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
const __run = new __AsyncFunction(__VANORA_CODE__);
try {
    __value = await __run();
} catch (error) {
    if (error !== __exit && !__finished && !__fatalOutputError) {
        return __jsonStringify({ ok: false, output: __output, consoleOutput: __consoleOutput, imageOutput: __imageOutput, outputItems: __outputItems, error: __renderError(error) });
    }
}
if (__fatalOutputError) {
    return __jsonStringify({ ok: false, output: __output, consoleOutput: __consoleOutput, imageOutput: __imageOutput, outputItems: __outputItems, error: __fatalOutputError });
}
function __successResult(includeValue) {
    try {
        return __jsonStringify({
            ok: true,
            output: __output,
            consoleOutput: __consoleOutput,
            imageOutput: __imageOutput,
            outputItems: __outputItems,
            storeWrites: __storeWritesValue(),
            ...(includeValue && typeof __value !== "undefined" ? { value: __value } : {})
        });
    } catch (error) {
        return __jsonStringify({ ok: false, output: __output, consoleOutput: __consoleOutput, imageOutput: __imageOutput, outputItems: __outputItems, error: __renderError(error) });
    }
}
if (__finished) return __successResult(false);
return __successResult(true);
})()
