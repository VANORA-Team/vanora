(function () {
  "use strict";

  const commands = new Map();
  const registrations = [];
  const parse = JSON.parse;
  const stringify = JSON.stringify;
  let registering = true;

  function synchronous(result) {
    if (result != null && typeof result.then === "function") {
      throw new TypeError("TUI callbacks are synchronous; return requests for asynchronous work");
    }
    return result;
  }

  const vanora = Object.freeze({
    registerCommand(name, definition) {
      if (!registering) {
        throw new Error("registerCommand may only be called during plugin setup");
      }
      if (typeof name !== "string" || !/^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,63}$/.test(name)) {
        throw new TypeError("command name must contain 1–64 letters, digits, or . _ : -");
      }
      if (commands.has(name)) {
        throw new Error("duplicate command: " + name);
      }
      if (registrations.length >= 64) {
        throw new Error("a TUI plugin may register at most 64 commands");
      }
      if (definition == null || typeof definition !== "object") {
        throw new TypeError("command definition must be an object");
      }
      const { handler, complete, onEvent, description, argumentHint } = definition;
      if (typeof handler !== "function") {
        throw new TypeError("command " + name + " must define handler(args, context)");
      }
      if ((complete != null && typeof complete !== "function")
          || (onEvent != null && typeof onEvent !== "function")) {
        throw new TypeError("complete and onEvent must be functions");
      }
      if (complete != null && (typeof argumentHint !== "string" || argumentHint.length === 0)) {
        throw new TypeError("command " + name + " must declare argumentHint to complete arguments");
      }
      if ((description != null && (typeof description !== "string" || description.length > 512))
          || (argumentHint != null && (typeof argumentHint !== "string" || argumentHint.length > 128))) {
        throw new TypeError("command description or argumentHint is invalid or too long");
      }
      commands.set(name, Object.freeze({ handler, complete, onEvent }));
      registrations.push({
        name,
        description: description || "",
        argumentHint: argumentHint || null,
        hasCompletion: complete != null
      });
    }
  });

  return {
    init(setup) {
      if (typeof setup !== "function") {
        throw new TypeError("TUI entry must assign a setup function to module.exports");
      }
      try {
        synchronous(setup(vanora));
      } finally {
        registering = false;
      }
      return stringify(registrations);
    },
    call(kind, name, payload, context) {
      const command = commands.get(name);
      if (!command) throw new Error("unknown command: " + name);
      const data = parse(payload);
      const ctx = parse(context);
      if (kind === "execute") {
        return stringify(synchronous(command.handler(data, ctx)) ?? {});
      }
      if (kind === "complete") {
        return stringify(synchronous(command.complete?.(data, ctx)) ?? []);
      }
      if (kind === "event") {
        const fallback = data.event.kind === "cancel" ? { close: true } : {};
        return stringify(synchronous(command.onEvent?.(data.event, ctx, data.state)) ?? fallback);
      }
      throw new Error("unknown TUI callback: " + kind);
    }
  };
})()
