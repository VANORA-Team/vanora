(() => {
  "use strict";

  const meta = globalThis.__vanoraPluginMeta || {};
  delete globalThis.__vanoraPluginMeta;

  const registrations = { tools: [], commands: [], events: [] };
  const handlers = new Map();
  const toolHandlers = new Map();
  const commandHandlers = new Map();
  const eventNames = new Set();

  const hostLog =
    typeof globalThis.__vanoraLog === "function"
      ? globalThis.__vanoraLog
      : () => {};

  function logValue(value) {
    if (typeof value === "string") return value;
    try {
      return JSON.stringify(value);
    } catch {
      return String(value);
    }
  }

  function log(level, values) {
    const message = Array.prototype.map.call(values, logValue).join(" ");
    hostLog(String(level), message);
  }

  globalThis.console = {
    log: (...args) => log("info", args),
    info: (...args) => log("info", args),
    warn: (...args) => log("warn", args),
    error: (...args) => log("error", args),
    debug: (...args) => log("debug", args)
  };

  function makeCtx(json) {
    let data = {};
    try {
      data = JSON.parse(json || "{}");
    } catch {
      data = {};
    }
    function action(method, params) {
      const raw = globalThis.__vanoraAction(method, JSON.stringify(params || {}));
      const result = JSON.parse(raw);
      if (!result.ok) {
        throw new Error(result.error || ("plugin action failed: " + method));
      }
      return result.value;
    }
    const signal = {};
    Object.defineProperty(signal, "aborted", {
      get() {
        return globalThis.__vanoraAborted();
      }
    });
    signal.addEventListener = () => {};
    signal.removeEventListener = () => {};
    return {
      cwd: data.cwd || "",
      sessionId: data.sessionId || "",
      signal,
      log(level, message) {
        hostLog(String(level), String(message));
      },
      fs: {
        async write(path, content) {
          const raw = globalThis.__vanoraFsWrite(
            String(path || ""),
            String(content == null ? "" : content),
            String(data.cwd || "")
          );
          const result = JSON.parse(raw);
          if (!result.ok) {
            throw new Error(result.error || "plugin fs.write failed");
          }
          return { path: result.path };
        },
        async read(path) {
          const raw = globalThis.__vanoraFsRead(
            String(path || ""),
            String(data.cwd || "")
          );
          const result = JSON.parse(raw);
          if (!result.ok) {
            throw new Error(result.error || "plugin fs.read failed");
          }
          return result.content;
        },
        async list(path) {
          const raw = globalThis.__vanoraFsList(
            String(path || ""),
            String(data.cwd || "")
          );
          const result = JSON.parse(raw);
          if (!result.ok) {
            throw new Error(result.error || "plugin fs.list failed");
          }
          return result.entries;
        }
      },
      tools: {
        async list() {
          return action("tools.list", {});
        },
        async call(name, input) {
          return action("tools.call", { name: String(name), input: input || {} });
        }
      },
      exec: async (command, args, options) =>
        action("exec", {
          command: String(command || ""),
          args: args || [],
          options: options || {}
        }),
      model: {
        async info() {
          return action("model.info", {});
        }
      },
      settings: {
        async get(key) {
          return action("settings.get", { key: String(key) });
        }
      },
      session: {
        async info() {
          return action("session.info", {});
        },
        async messages(options) {
          return action("session.messages", options || {});
        },
        async entries(options) {
          return action("session.entries", options || {});
        }
      }
    };
  }

  const vanora = {
    apiVersion: 1,
    plugin: {
      name: meta.name || "",
      version: meta.version || "",
      root: meta.root || ""
    },

    on(name, handler) {
      if (typeof name !== "string" || name.length === 0) {
        throw new TypeError("event name must be a non-empty string");
      }
      if (typeof handler !== "function") {
        throw new TypeError("event handler must be a function");
      }
      if (!handlers.has(name)) {
        handlers.set(name, []);
      }
      handlers.get(name).push(handler);
      if (!eventNames.has(name)) {
        eventNames.add(name);
        registrations.events.push(name);
      }
    },

    registerTool(definition) {
      if (definition === null || typeof definition !== "object") {
        throw new TypeError("tool definition must be an object");
      }
      if (typeof definition.name !== "string" || definition.name.length === 0) {
        throw new TypeError("tool name must be a non-empty string");
      }
      if (toolHandlers.has(definition.name)) {
        throw new Error("duplicate tool: " + definition.name);
      }
      if (typeof definition.execute !== "function") {
        throw new TypeError("tool " + definition.name + " must define execute()");
      }
      toolHandlers.set(definition.name, definition);
      registrations.tools.push({
        name: definition.name,
        label: definition.label == null ? null : String(definition.label),
        description: definition.description == null ? "" : String(definition.description),
        parameters:
          definition.parameters === undefined
            ? { type: "object" }
            : definition.parameters,
        executionMode:
          definition.executionMode === undefined
            ? "sequential"
            : String(definition.executionMode)
      });
    },

    registerCommand(name, definition) {
      if (typeof name !== "string" || name.length === 0) {
        throw new TypeError("command name must be a non-empty string");
      }
      if (commandHandlers.has(name)) {
        throw new Error("duplicate command: " + name);
      }
      if (definition === null || typeof definition !== "object") {
        throw new TypeError("command definition must be an object");
      }
      if (typeof definition.handler !== "function") {
        throw new TypeError("command " + name + " must define handler()");
      }
      commandHandlers.set(name, definition);
      registrations.commands.push({
        name: name,
        description:
          definition.description == null ? "" : String(definition.description),
        argumentHint:
          definition.argumentHint == null ? null : String(definition.argumentHint)
      });
    }
  };

  globalThis.__vanora = vanora;

  globalThis.__vanoraDispatch = async (name, payloadJson, ctxJson) => {
    const event = JSON.parse(payloadJson || "{}");
    const ctx = makeCtx(ctxJson);
    let result;
    const list = handlers.get(name) || [];
    for (const handler of list) {
      const next = await handler(event, ctx);
      if (next !== undefined) {
        result = next;
      }
    }
    return JSON.stringify(result === undefined ? {} : result);
  };

  globalThis.__vanoraExecuteTool = async (name, argsJson, ctxJson) => {
    const tool = toolHandlers.get(name);
    if (!tool) {
      throw new Error("unknown tool: " + name);
    }
    const args = JSON.parse(argsJson || "{}");
    const result = await tool.execute(args, makeCtx(ctxJson));
    return JSON.stringify(result === undefined ? {} : result);
  };

  globalThis.__vanoraExecuteCommand = async (name, args, ctxJson) => {
    const command = commandHandlers.get(name);
    if (!command) {
      throw new Error("unknown command: " + name);
    }
    const result = await command.handler(String(args || ""), makeCtx(ctxJson));
    return JSON.stringify(result === undefined ? {} : result);
  };

  globalThis.__vanoraRun = async () => {
    if (typeof globalThis.__vanoraFactory !== "function") {
      throw new Error("plugin entry must export a function");
    }
    await globalThis.__vanoraFactory(vanora);
    return JSON.stringify(registrations);
  };
})();
