"use strict";

/*
 * Reference implementation of the v1 headless plugin API.
 *
 * This file is intentionally single-file: QuickJS has no module loader.
 * There is no UI API; the interview happens in normal chat messages.
 */

const MAX_TURNS = 20;
const DEFAULT_OUTPUT = "GRILL-ME.md";
const STATUSES = ["resolved", "open", "needs-codebase-check"];

function now() {
  return new Date().toISOString();
}

function newState() {
  return {
    createdAt: now(),
    updatedAt: now(),
    plan: "",
    turns: []
  };
}

function requiredString(value, name) {
  if (typeof value !== "string" || value.trim() === "") {
    throw new Error(name + " must be a non-empty string");
  }
  return value.trim();
}

function optionalString(value, name) {
  if (value === undefined || value === null) {
    return "";
  }
  if (typeof value !== "string") {
    throw new Error(name + " must be a string");
  }
  return value.trim();
}

function optionalStringList(value, name) {
  if (value === undefined || value === null) {
    return [];
  }
  if (!Array.isArray(value)) {
    throw new Error(name + " must be an array of strings");
  }
  return value.map(function (item, index) {
    if (typeof item !== "string") {
      throw new Error(name + "[" + index + "] must be a string");
    }
    return item.trim();
  }).filter(function (item) {
    return item !== "";
  });
}

function validateTurn(turn, index) {
  if (turn === null || typeof turn !== "object" || Array.isArray(turn)) {
    throw new Error("turns[" + index + "] must be an object");
  }

  const question = requiredString(turn.question, "turns[" + index + "].question");
  const recommendedAnswer = requiredString(
    turn.recommendedAnswer,
    "turns[" + index + "].recommendedAnswer"
  );
  const decisionStatus = requiredString(
    turn.decisionStatus,
    "turns[" + index + "].decisionStatus"
  );

  if (STATUSES.indexOf(decisionStatus) === -1) {
    throw new Error(
      "turns[" + index + "].decisionStatus must be one of " + STATUSES.join(", ")
    );
  }

  const userAnswer = optionalString(turn.userAnswer, "turns[" + index + "].userAnswer");
  if (decisionStatus === "resolved" && userAnswer === "") {
    throw new Error(
      "turns[" + index + "].userAnswer is required for resolved turns"
    );
  }

  const notes = optionalString(turn.notes, "turns[" + index + "].notes");

  return {
    question: question,
    recommendedAnswer: recommendedAnswer,
    userAnswer: userAnswer,
    decisionStatus: decisionStatus,
    notes: notes
  };
}

function validateOutputPath(path) {
  if (path === "") {
    throw new Error("path must not be empty");
  }
  if (path.indexOf("\0") !== -1) {
    throw new Error("path must not contain NUL");
  }
  if (path.charAt(0) === "/" || /^[A-Za-z]:[\\/]/.test(path)) {
    throw new Error("path must be relative to the session working directory");
  }

  const parts = path.replace(/\\/g, "/").split("/");
  for (let index = 0; index < parts.length; index += 1) {
    if (parts[index] === ".." ) {
      throw new Error("path must not contain '..'");
    }
  }
}

function interviewPrompt(plan, needsPlan) {
  const lines = [];
  lines.push("You are running /grill-me, a chat-driven design interview.");
  lines.push("");
  lines.push("Plan:");
  lines.push(plan);
  lines.push("");
  lines.push("Protocol:");
  lines.push(
    "- Investigate codebase-answerable facts before asking. Do not ask the user to repeat facts the code establishes."
  );
  lines.push(
    "- Ask exactly one question at a time in normal chat. Never use a form, dialog, or UI request."
  );
  lines.push(
    "- After each user answer, call grill_record_turns with the explicit answer. Use resolved only when the user actually answered; otherwise use open or needs-codebase-check."
  );
  lines.push(
    "- Do not invent answers and do not record the same answer twice."
  );
  lines.push(
    "- Evaluate conflicts and remaining ambiguity before asking the next question."
  );
  lines.push(
    "- When the interview is complete, or the user asks to stop, call grill_save_results with summary, agreedDecisions, openRisks, and nextDecisionNeeded."
  );
  lines.push(
    "- Tell the user where the result was saved."
  );

  if (needsPlan) {
    lines.push("");
    lines.push(
      "No plan was supplied. Your first question must ask for a concrete plan; record the answer as the first turn with question \"What is the plan?\"."
    );
  }

  return lines.join("\n");
}

function renderMarkdown(state, options) {
  const summary = optionalString(options.summary, "summary");
  const agreedDecisions = optionalStringList(
    options.agreedDecisions,
    "agreedDecisions"
  );
  const openRisks = optionalStringList(options.openRisks, "openRisks");
  const nextDecisionNeeded = optionalString(
    options.nextDecisionNeeded,
    "nextDecisionNeeded"
  );

  const lines = [];
  lines.push("# Grill Me Results", "");
  lines.push("Generated: " + now(), "");
  lines.push("## Plan", "", state.plan || "_(none recorded)_", "");

  if (summary !== "") {
    lines.push("## Shared Understanding", "", summary, "");
  }

  lines.push("## Questions and Answers", "");
  if (state.turns.length === 0) {
    lines.push("_(No turns recorded.)_", "");
  } else {
    state.turns.forEach(function (turn, index) {
      lines.push("### " + (index + 1) + ". " + turn.question, "");
      lines.push(
        "**Recommended answer:** " +
          (turn.recommendedAnswer === "" ? "_(none)_" : turn.recommendedAnswer),
        ""
      );
      lines.push(
        "**User answer:** " +
          (turn.userAnswer === "" ? "_(not recorded)_" : turn.userAnswer),
        ""
      );
      lines.push("**Status:** " + turn.decisionStatus, "");
      if (turn.notes !== "") {
        lines.push("**Notes:** " + turn.notes, "");
      }
    });
  }

  if (agreedDecisions.length > 0) {
    lines.push("## Agreed Decisions", "");
    agreedDecisions.forEach(function (decision) {
      lines.push("- " + decision);
    });
    lines.push("");
  }

  if (openRisks.length > 0) {
    lines.push("## Open Risks", "");
    openRisks.forEach(function (risk) {
      lines.push("- " + risk);
    });
    lines.push("");
  }

  if (nextDecisionNeeded !== "") {
    lines.push("## Next Decision Needed", "", nextDecisionNeeded, "");
  }

  return lines.join("\n");
}

module.exports = function (vanora) {
  const sessions = new Map();

  function stateFor(ctx) {
    let state = sessions.get(ctx.sessionId);
    if (!state) {
      state = newState();
      sessions.set(ctx.sessionId, state);
    }
    return state;
  }

  vanora.on("session_start", function (_event, ctx) {
    if (!sessions.has(ctx.sessionId)) {
      sessions.set(ctx.sessionId, newState());
    }
  });

  vanora.on("session_shutdown", function (_event, ctx) {
    sessions.delete(ctx.sessionId);
  });

  vanora.registerCommand("grill-me", {
    description: "Start a chat-driven design interview.",
    argumentHint: "<plan>",
    async handler(args, ctx) {
      const plan = String(args || "").trim();
      const state = stateFor(ctx);
      state.plan = plan === "" ? "(no plan supplied)" : plan;
      state.turns = [];
      state.updatedAt = now();
      ctx.log("info", "grill-me started for session " + ctx.sessionId);
      return { prompt: interviewPrompt(state.plan, plan === "") };
    }
  });

  vanora.registerTool({
    name: "grill_record_turns",
    label: "Grill Record Turns",
    description:
      "Record one or more /grill-me questions and explicit user answers for the current session.",
    executionMode: "sequential",
    parameters: {
      type: "object",
      properties: {
        turns: {
          type: "array",
          minItems: 1,
          maxItems: MAX_TURNS,
          items: {
            type: "object",
            properties: {
              question: { type: "string" },
              recommendedAnswer: { type: "string" },
              userAnswer: { type: "string" },
              decisionStatus: {
                type: "string",
                enum: STATUSES
              },
              notes: { type: "string" }
            },
            required: ["question", "recommendedAnswer", "decisionStatus"],
            additionalProperties: false
          }
        }
      },
      required: ["turns"],
      additionalProperties: false
    },
    async execute(args, ctx) {
      const turns = args && args.turns;
      if (!Array.isArray(turns)) {
        throw new Error("turns must be an array");
      }
      if (turns.length < 1 || turns.length > MAX_TURNS) {
        throw new Error("turns must contain 1-" + MAX_TURNS + " entries");
      }

      const normalized = turns.map(validateTurn);
      const state = stateFor(ctx);
      normalized.forEach(function (turn) {
        state.turns.push(turn);
      });
      state.updatedAt = now();
      ctx.log(
        "info",
        "grill-me recorded " + normalized.length + " turn(s) for " + ctx.sessionId
      );

      return {
        content:
          "Recorded " +
          normalized.length +
          " turn(s); " +
          state.turns.length +
          " total for this session.",
        details: {
          sessionId: ctx.sessionId,
          recorded: normalized.length,
          total: state.turns.length
        }
      };
    }
  });

  vanora.registerTool({
    name: "grill_save_results",
    label: "Grill Save Results",
    description:
      "Save the current /grill-me interview as Markdown inside the session working directory.",
    executionMode: "sequential",
    parameters: {
      type: "object",
      properties: {
        path: { type: "string" },
        summary: { type: "string" },
        agreedDecisions: { type: "array", items: { type: "string" } },
        openRisks: { type: "array", items: { type: "string" } },
        nextDecisionNeeded: { type: "string" }
      },
      additionalProperties: false
    },
    async execute(args, ctx) {
      const options = args || {};
      const requestedPath =
        typeof options.path === "string" && options.path.trim() !== ""
          ? options.path.trim()
          : DEFAULT_OUTPUT;
      validateOutputPath(requestedPath);

      const state = stateFor(ctx);
      const markdown = renderMarkdown(state, options);
      const written = await ctx.fs.write(requestedPath, markdown);
      ctx.log("info", "grill-me saved " + written.path);

      return {
        content: "Saved grill results to " + written.path,
        details: {
          path: written.path,
          turns: state.turns.length
        }
      };
    }
  });
};
