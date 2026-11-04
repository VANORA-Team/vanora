type RecordValue = Record<string, unknown>;

function asRecord(value: unknown): RecordValue | undefined {
	return typeof value === "object" && value !== null && !Array.isArray(value) ? (value as RecordValue) : undefined;
}

function stringField(record: RecordValue | undefined, key: string): string | undefined {
	const value = record?.[key];
	return typeof value === "string" && value.trim() ? value.trim() : undefined;
}

function cleanLine(value: string, maxLength = 100): string {
	const line = value
		.replace(/[\x00-\x1f\x7f]/g, " ")
		.replace(/\s+/g, " ")
		.trim();
	return line.length > maxLength ? `${line.slice(0, maxLength - 1)}…` : line;
}

function shortId(value: string): string {
	return /^[\da-f]{8}-[\da-f-]{27}$/i.test(value) ? value.slice(0, 8) : cleanLine(value, 48);
}

function field(record: RecordValue, key: string, label = key): string | undefined {
	const value = stringField(record, key);
	if (!value) return undefined;
	const display = key.endsWith("Id") || key === "id" || key === "to" ? shortId(value) : cleanLine(value, 92);
	return `${label} ${display}`;
}

function join(parts: Array<string | undefined>): string {
	return parts.filter((part): part is string => part !== undefined).join(" · ");
}

/** A human-readable call summary for orchestration tools. It deliberately omits packet, transcript, and page data. */
export function formatOrchestrationActivityCall(toolName: string, args: unknown): string | undefined {
	const params = asRecord(args);
	if (!params) return undefined;
	const action = stringField(params, "action");
	if (!action) return `${toolName} · preparing`;

	switch (toolName) {
		case "subagent": {
			const assignmentId = field(params, "assignmentId", "assignment");
			const taskId = field(params, "taskId", "task");
			switch (action) {
				case "create": {
					if (!taskId) {
						return join([
							"Create child session",
							field(params, "name", "agent"),
							field(params, "message", "task"),
						]);
					}
					const packet = asRecord(params.assignmentPacket);
					const role = stringField(params, "role") ?? stringField(packet, "role");
					const objectiveKey = role === "scout" ? "question" : role === "reviewer" ? "target" : "goal";
					return join([
						`Create ${role ?? "agent"} assignment`,
						taskId,
						field(packet ?? {}, objectiveKey, objectiveKey),
						field(params, "planStepId", "step"),
						field(params, "worktreeId", "worktree"),
					]);
				}
				case "send":
					return join([
						assignmentId ? "Start or continue assignment" : "Send work to child session",
						assignmentId ?? field(params, "sessionId", "session"),
						field(params, "message", "message"),
					]);
				case "list":
					return taskId ? `List assignments for ${taskId}` : "List agent assignments";
				case "inspect":
					return join([
						"Inspect",
						assignmentId ?? taskId ?? field(params, "sessionId", "session") ?? "agent assignments",
					]);
				case "stop":
					return join(["Stop assignment", assignmentId ?? field(params, "sessionId", "session")]);
				case "close":
					return join(["Close assignment", assignmentId ?? field(params, "sessionId", "session")]);
				case "wait":
					return join(["Wait for child session", field(params, "sessionId", "session")]);
				case "stage":
					return join([
						"Change child stage",
						field(params, "sessionId", "session"),
						field(params, "stage", "stage"),
					]);
				default:
					return `subagent · ${cleanLine(action, 48)}`;
			}
		}
		case "tasks":
			switch (action) {
				case "create":
					return join(["Create task", field(params, "title", "title") ?? field(params, "task", "task")]);
				case "list":
					return "List tasks";
				case "inspect":
					return join(["Inspect task", field(params, "taskId", "task")]);
				case "cancel":
					return join(["Cancel task", field(params, "taskId", "task")]);
				case "review":
					return join([
						"Record review",
						field(params, "assignmentId", "assignment"),
						field(params, "reviewOutcome", "outcome"),
					]);
				case "propose":
					return join([
						"Propose main-task plan",
						field(params, "plannerPath", "plan") ?? field(params, "goal", "goal"),
					]);
				case "submit":
					return join(["Submit main-task result", field(params, "summary", "summary")]);
				default:
					return `tasks · ${cleanLine(action, 48)}`;
			}
		case "agent_message":
			switch (action) {
				case "send":
					return join(["Send message", field(params, "to", "to"), field(params, "message", "message")]);
				case "list":
					return "List agents";
				default:
					return `agent_message · ${cleanLine(action, 48)}`;
			}
		case "child_observe": {
			if (action === "list") return "List child agents";
			const subject = params.prospectiveWorker
				? "prospective worker"
				: (field(params, "assignmentId", "assignment") ?? field(params, "sessionId", "session") ?? "child");
			return join([
				`Inspect ${subject}`,
				field(params, "toolName", "tool"),
				field(params, "fragmentEntryId", "entry"),
			]);
		}
		case "findings":
			switch (action) {
				case "write":
					return join(["Save finding", field(params, "topic", "topic")]);
				case "search":
					return join(["Search findings", field(params, "query", "query")]);
				case "inspect":
					return join(["Inspect finding", field(params, "path", "path")]);
				case "list":
					return "List findings";
				default:
					return `findings · ${cleanLine(action, 48)}`;
			}
		case "planner_plan":
			switch (action) {
				case "write":
					return join(["Save plan", field(params, "goal", "goal")]);
				case "inspect":
					return join(["Inspect plan", field(params, "path", "path")]);
				case "list":
					return "List plans";
				default:
					return `planner_plan · ${cleanLine(action, 48)}`;
			}
		case "worktree":
			switch (action) {
				case "create":
					return join(["Create worktree", field(params, "name", "name"), field(params, "branch", "branch")]);
				case "inspect":
					return join(["Inspect worktree", field(params, "id", "worktree")]);
				case "integrate":
					return join([
						"Rebase target worktree onto source",
						field(params, "targetId", "target"),
						field(params, "sourceId", "source"),
					]);
				case "remove":
					return join(["Remove worktree", field(params, "id", "worktree")]);
				case "list":
					return "List worktrees";
				default:
					return `worktree · ${cleanLine(action, 48)}`;
			}
		case "create_goal":
			return join(["Create goal", field(params, "objective", "objective")]);
		case "get_goal":
			return "Read current goal";
		case "update_goal":
			return join([
				stringField(params, "status")
					? `Set goal status to ${cleanLine(stringField(params, "status")!, 48)}`
					: "Update goal",
			]);
		default:
			return undefined;
	}
}

function resultRecord(details: unknown, output: string): RecordValue | undefined {
	const detailsRecord = asRecord(details);
	if (detailsRecord) return detailsRecord;
	try {
		return asRecord(JSON.parse(output));
	} catch {
		return undefined;
	}
}

function statusSuffix(record: RecordValue | undefined): string | undefined {
	const status = stringField(record, "status");
	return status ? `status ${status}` : undefined;
}

/** Summarize useful outcome fields without rendering tool result payloads or transcript pages. */
export function formatOrchestrationActivityOutcome(
	toolName: string,
	args: unknown,
	details: unknown,
	output: string,
): string | undefined {
	const params = asRecord(args);
	const action = stringField(params, "action");
	const result = resultRecord(details, output);
	if (!result) return undefined;

	switch (toolName) {
		case "subagent": {
			if (action === "list") {
				const total = asRecord(result.pagination)?.total;
				return typeof total === "number" ? `${total} assignments` : undefined;
			}
			const id = stringField(result, "assignmentId") ?? stringField(result, "id");
			const role = stringField(result, "role");
			return join([
				id ? `${role ?? "Agent"} ${shortId(id)}` : role,
				statusSuffix(result),
				stringField(result, "error") ? cleanLine(stringField(result, "error")!) : undefined,
			]);
		}
		case "tasks": {
			if (action === "list") {
				const total = asRecord(result.pagination)?.total;
				return typeof total === "number" ? `${total} tasks` : undefined;
			}
			const id = stringField(result, "taskId") ?? stringField(result, "id");
			return join([id ? `task ${shortId(id)}` : stringField(result, "title"), statusSuffix(result)]);
		}
		case "agent_message":
			return result.delivered === true ? "message delivered" : undefined;
		case "child_observe": {
			if (action === "list") {
				const total = asRecord(result.pagination)?.total;
				return typeof total === "number" ? `${total} child agents` : undefined;
			}
			const children = result.children;
			if (Array.isArray(children)) return `${children.length} child agents`;
			const capabilities = asRecord(result.capabilities);
			if (capabilities) {
				const tools = capabilities.tools;
				return Array.isArray(tools) ? `${tools.length} tools inspected` : "capabilities inspected";
			}
			const task = asRecord(result.task);
			return join([stringField(task, "role"), statusSuffix(task)]);
		}
		case "findings": {
			if (action === "list" || action === "search") {
				const total = result.total;
				return typeof total === "number" ? `${total} findings` : undefined;
			}
			const title = stringField(result, "title") ?? stringField(result, "topic");
			const path = stringField(result, "path") ?? stringField(result, "filePath");
			return join([
				title ? `saved ${cleanLine(title, 72)}` : action === "inspect" ? "finding inspected" : undefined,
				path,
			]);
		}
		case "planner_plan": {
			if (action === "list") {
				const total = result.total;
				return typeof total === "number" ? `${total} plans` : undefined;
			}
			const title = stringField(result, "title");
			const path = stringField(result, "path");
			const steps = result.steps;
			const stepCount = Array.isArray(steps) ? steps.length : typeof steps === "number" ? steps : undefined;
			return join([
				title ? `${action === "write" ? "saved" : "opened"} ${cleanLine(title, 72)}` : undefined,
				path,
				stepCount === undefined ? undefined : `${stepCount} steps`,
				statusSuffix(result),
			]);
		}
		case "worktree": {
			const worktree = asRecord(result.worktree) ?? result;
			if (action === "list") {
				const worktrees = result.worktrees;
				return Array.isArray(worktrees) ? `${worktrees.length} worktrees` : undefined;
			}
			if (action === "integrate") {
				const state = stringField(result, "state");
				const message = stringField(result, "message");
				return join([state ? cleanLine(state) : undefined, message ? cleanLine(message, 120) : undefined]);
			}
			const id = stringField(worktree, "id");
			const name = stringField(worktree, "name");
			if (action === "remove") return `worktree ${shortId(stringField(result, "id") ?? "removed")} removed`;
			return join([
				name ? `${action === "create" ? "created" : "worktree"} ${cleanLine(name, 72)}` : undefined,
				id ? `id ${shortId(id)}` : undefined,
			]);
		}
		case "create_goal":
		case "get_goal":
		case "update_goal": {
			const goal = asRecord(result.goal) ?? result;
			const objective = stringField(goal, "objective");
			const description =
				action === "create_goal" ? "goal created" : action === "update_goal" ? "goal updated" : "current goal";
			return join([description, objective ? cleanLine(objective, 92) : undefined, statusSuffix(goal)]);
		}
		default:
			return undefined;
	}
}

/** Extract a short, actionable error from the model-facing text or structured details. */
export function formatOrchestrationActivityError(details: unknown, output: string): string | undefined {
	const record = asRecord(details);
	for (const key of ["error", "message", "reason"]) {
		const message = stringField(record, key);
		if (message) return cleanLine(message, 160);
	}
	try {
		const parsed = asRecord(JSON.parse(output));
		for (const key of ["error", "message", "reason"]) {
			const message = stringField(parsed, key);
			if (message) return cleanLine(message, 160);
		}
	} catch {
		// Most thrown tool errors are already plain text.
	}
	const message = output.split("\n").find((line) => line.trim());
	return message ? cleanLine(message, 160) : undefined;
}
