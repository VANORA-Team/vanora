export type GoalStatus = "active" | "paused" | "budget_limited" | "complete";

export type GoalState = {
	version: 1;
	id: string;
	objective: string;
	status: GoalStatus;
	tokenBudget: number | null;
	tokensUsed: number;
	timeUsedSeconds: number;
	createdAt: number;
	updatedAt: number;
};

export type GoalEventKind =
	| "active"
	| "continuation"
	| "paused"
	| "resumed"
	| "cleared"
	| "budget_limited"
	| "complete";

export interface PersistedGoalData {
	goal: GoalState | null;
	statusBarEnabled: boolean;
}

const GOAL_STATUSES: readonly GoalStatus[] = ["active", "paused", "budget_limited", "complete"];

function isFiniteNonNegativeInteger(value: unknown): value is number {
	return typeof value === "number" && Number.isFinite(value) && Number.isInteger(value) && value >= 0;
}

function isValidGoalState(value: unknown): value is GoalState {
	if (!value || typeof value !== "object") return false;
	const candidate = value as Partial<GoalState>;
	return (
		candidate.version === 1 &&
		typeof candidate.id === "string" &&
		candidate.id.length > 0 &&
		typeof candidate.objective === "string" &&
		candidate.objective.trim().length > 0 &&
		typeof candidate.status === "string" &&
		GOAL_STATUSES.includes(candidate.status as GoalStatus) &&
		(candidate.tokenBudget === null || isFiniteNonNegativeInteger(candidate.tokenBudget)) &&
		isFiniteNonNegativeInteger(candidate.tokensUsed) &&
		isFiniteNonNegativeInteger(candidate.timeUsedSeconds) &&
		typeof candidate.createdAt === "number" &&
		Number.isFinite(candidate.createdAt) &&
		typeof candidate.updatedAt === "number" &&
		Number.isFinite(candidate.updatedAt)
	);
}

export function parsePersistedGoalData(value: unknown): PersistedGoalData | undefined {
	if (!value || typeof value !== "object") return undefined;
	const candidate = value as { goal?: unknown; statusBarEnabled?: unknown };
	const parsedGoal = candidate.goal === null ? null : isValidGoalState(candidate.goal) ? candidate.goal : undefined;
	if (typeof candidate.statusBarEnabled !== "boolean" || parsedGoal === undefined) return undefined;
	return { goal: parsedGoal, statusBarEnabled: candidate.statusBarEnabled };
}

export function parseTokenBudget(input: string): { objective: string; tokenBudget: number | null; error?: string } {
	const trimmed = input.trim();
	const match = trimmed.match(/(?:^|\s)--tokens(?:=(\S*)|\s+(\S+))/);
	if (!match || match.index === undefined) {
		if (/(?:^|\s)--tokens(?:=|\s|$)/.test(trimmed)) {
			return { objective: trimmed, tokenBudget: null, error: "Token budget must be positive." };
		}
		return { objective: trimmed, tokenBudget: null };
	}

	const raw = match[1] ?? match[2] ?? "";
	const suffix = raw.slice(-1).toLowerCase();
	const numeric = suffix === "k" || suffix === "m" ? raw.slice(0, -1) : raw;
	const value = Number(numeric);
	if (!Number.isFinite(value) || value <= 0) {
		return { objective: trimmed, tokenBudget: null, error: "Token budget must be positive." };
	}

	const multiplier = suffix === "m" ? 1_000_000 : suffix === "k" ? 1_000 : 1;
	const tokenBudget = Math.round(value * multiplier);
	if (tokenBudget <= 0) return { objective: trimmed, tokenBudget: null, error: "Token budget must be positive." };
	const objective = `${trimmed.slice(0, match.index)} ${trimmed.slice(match.index + match[0].length)}`
		.replace(/\s+/g, " ")
		.trim();
	return { objective, tokenBudget };
}

export function normalizeTokenBudget(value: unknown): { tokenBudget: number | null; error?: string } {
	if (value == null) return { tokenBudget: null };
	const tokenBudget = Math.round(Number(value));
	if (!Number.isFinite(tokenBudget) || tokenBudget <= 0) {
		return { tokenBudget: null, error: "tokenBudget must be a positive number when provided." };
	}
	return { tokenBudget };
}

export function formatTokens(value: number): string {
	if (value >= 1_000_000) return `${Math.round(value / 100_000) / 10}M`;
	if (value >= 1_000) return `${Math.round(value / 100) / 10}K`;
	return String(value);
}

export function formatElapsed(seconds: number): string {
	if (seconds < 60) return `${seconds}s`;
	const minutes = Math.floor(seconds / 60);
	if (minutes < 60) return `${minutes}m`;
	const hours = Math.floor(minutes / 60);
	const remMinutes = minutes % 60;
	return remMinutes ? `${hours}h ${remMinutes}m` : `${hours}h`;
}

export function statusLine(state: GoalState | null): string | undefined {
	if (!state) return undefined;
	const budget =
		state.tokenBudget != null
			? ` (${formatTokens(state.tokensUsed)} / ${formatTokens(state.tokenBudget)})`
			: ` (${formatElapsed(state.timeUsedSeconds)})`;
	if (state.status === "active") return `Pursuing goal${budget}`;
	if (state.status === "paused") return "Goal paused (/goal resume)";
	if (state.status === "budget_limited") return `Goal unmet${budget}`;
	return `Goal achieved${budget}`;
}

export function goalUsage(state: GoalState): string {
	if (state.tokenBudget != null)
		return `${formatTokens(state.tokensUsed)} / ${formatTokens(state.tokenBudget)} tokens`;
	return formatElapsed(state.timeUsedSeconds);
}

export function truncateObjective(objective: string, max = 96): string {
	const singleLine = objective.replace(/\s+/g, " ").trim();
	return singleLine.length > max ? `${singleLine.slice(0, max - 1)}…` : singleLine;
}

export function goalEventStatus(kind: GoalEventKind): string {
	const labels: Record<GoalEventKind, string> = {
		active: "active",
		continuation: "continuing",
		paused: "paused",
		resumed: "resumed",
		cleared: "cleared",
		budget_limited: "budget reached",
		complete: "achieved",
	};
	return labels[kind];
}

export function createGoalState(
	objective: string,
	tokenBudget: number | null,
	now = Date.now(),
	random = Math.random(),
): GoalState {
	return {
		version: 1,
		id: `${now}-${random.toString(16).slice(2)}`,
		objective: objective.trim(),
		status: "active",
		tokenBudget,
		tokensUsed: 0,
		timeUsedSeconds: 0,
		createdAt: now,
		updatedAt: now,
	};
}

export function accountGoalTurn(
	state: GoalState,
	tokenDelta: number,
	elapsedSeconds: number,
	now = Date.now(),
): GoalState {
	const next: GoalState = {
		...state,
		tokensUsed: state.tokensUsed + Math.max(0, Number.isFinite(tokenDelta) ? tokenDelta : 0),
		timeUsedSeconds: state.timeUsedSeconds + Math.max(0, Number.isFinite(elapsedSeconds) ? elapsedSeconds : 0),
		updatedAt: now,
	};
	if (next.status === "active" && next.tokenBudget != null && next.tokensUsed >= next.tokenBudget) {
		return { ...next, status: "budget_limited" };
	}
	return next;
}
