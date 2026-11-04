import { beforeEach, describe, expect, test, vi } from "vitest";
import type { AskQuestion } from "../src/core/extensions/types.ts";
import { setLocale, t } from "../src/core/i18n/index.ts";
import type { MainTask } from "../src/core/main-task.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import {
	buildAcceptanceQuestion,
	buildPlanApprovalQuestion,
	decideAcceptance,
	decidePlanApproval,
	MAIN_TASK_DECISION,
} from "../src/modes/interactive/main-task-prompt.ts";

type SchedulerStub = {
	approvePlan(): unknown;
	rejectPlan(): unknown;
	acceptResult(): unknown;
	rejectResult(message?: string): { task: unknown; feedback: string };
	abandonResult(): unknown;
	getMainTask(): MainTask | undefined;
};

type MainTaskContext = {
	mainTaskPrompts: Set<string>;
	mainTaskPromptOpen: boolean;
	showExtensionAsk(questions: AskQuestion[]): Promise<string[][] | undefined>;
	runtimeHost: { orchestrator: { scheduler: SchedulerStub } };
	session: {
		sendCustomMessage(
			message: { customType: string; content: string; display?: boolean },
			options?: { triggerTurn?: boolean },
		): Promise<void>;
		sendUserMessage(content: string): Promise<void>;
	};
	showStatus(message: string): void;
	showError(message: string): void;
	openMainSession(this: MainTaskContext): void;
	promptMainTask(this: MainTaskContext, task: MainTask): Promise<void>;
	showMainTaskPrompt(this: MainTaskContext, task: MainTask): void;
	promptPendingMainTask(this: MainTaskContext): void;
	reopenMainTaskPrompt(this: MainTaskContext): boolean;
	handleMainRowAction(this: MainTaskContext): void;
};

type MainTaskPrototype = {
	handleMainTaskChanged(this: MainTaskContext, task: MainTask): void;
	promptMainTask(this: MainTaskContext, task: MainTask): Promise<void>;
	showMainTaskPrompt(this: MainTaskContext, task: MainTask): void;
	promptPendingMainTask(this: MainTaskContext): void;
	reopenMainTaskPrompt(this: MainTaskContext): boolean;
	handleMainRowAction(this: MainTaskContext): void;
};

const modePrototype = InteractiveMode.prototype as unknown as MainTaskPrototype;

function mainTask(partial: Partial<MainTask> = {}): MainTask {
	return {
		id: "main-1",
		goal: "ship the parser fix",
		status: "pending_approval",
		plan: "1. reproduce\n2. fix\n3. test",
		planEvidence: ["planner: found the failing branch"],
		createdAt: 1,
		updatedAt: 2,
		...partial,
	};
}

function flush(): Promise<void> {
	return new Promise((resolve) => setTimeout(resolve, 0));
}

function createContext(
	answer: (questions: AskQuestion[]) => string[][] | undefined | Promise<string[][] | undefined>,
	options: { task?: MainTask } = {},
) {
	let currentTask = options.task;
	const scheduler: SchedulerStub = {
		approvePlan: vi.fn(() => ({})),
		rejectPlan: vi.fn(() => ({})),
		acceptResult: vi.fn(() => ({})),
		rejectResult: vi.fn((message?: string) => ({ task: {}, feedback: message?.trim() ?? "feedback" })),
		abandonResult: vi.fn(() => ({})),
		getMainTask: () => currentTask,
	};
	const asked: AskQuestion[][] = [];
	const context: MainTaskContext = {
		mainTaskPrompts: new Set<string>(),
		mainTaskPromptOpen: false,
		showExtensionAsk: vi.fn(async (questions: AskQuestion[]) => {
			asked.push(questions);
			return await answer(questions);
		}),
		runtimeHost: { orchestrator: { scheduler } },
		session: { sendCustomMessage: vi.fn(async () => {}), sendUserMessage: vi.fn(async () => {}) },
		showStatus: vi.fn(),
		showError: vi.fn(),
		openMainSession: vi.fn(),
		promptMainTask: modePrototype.promptMainTask,
		showMainTaskPrompt: modePrototype.showMainTaskPrompt,
		promptPendingMainTask: modePrototype.promptPendingMainTask,
		reopenMainTaskPrompt: modePrototype.reopenMainTaskPrompt,
		handleMainRowAction: modePrototype.handleMainRowAction,
	};
	return {
		context,
		scheduler,
		asked,
		setTask: (task: MainTask | undefined) => {
			currentTask = task;
		},
	};
}

describe("main-task questions", () => {
	beforeEach(() => {
		setLocale("en");
	});

	test("shows the goal, plan, and planner evidence for approval", () => {
		const question = buildPlanApprovalQuestion(mainTask());
		expect(question.question).toContain("ship the parser fix");
		expect(question.question).toContain("1. reproduce");
		expect(question.question).toContain("planner: found the failing branch");
		expect(question.options.map((option) => option.label)).toEqual([
			t("orchestrator.mainTask.planApprove"),
			t("orchestrator.mainTask.planReject"),
		]);
	});

	test("maps approve, reject, and a custom rejection reason", () => {
		const question = buildPlanApprovalQuestion(mainTask());
		expect(decidePlanApproval(question, [[t("orchestrator.mainTask.planApprove")]])).toEqual({ kind: "approve" });
		expect(decidePlanApproval(question, [[t("orchestrator.mainTask.planReject")]])).toEqual({ kind: "reject" });
		expect(decidePlanApproval(question, [["the plan skips the rollback"]])).toEqual({
			kind: "reject",
			reason: "the plan skips the rollback",
		});
		expect(decidePlanApproval(question, undefined)).toBeUndefined();
		expect(decidePlanApproval(question, [[]])).toBeUndefined();
	});

	test("shows the result summary, evidence, and open items for acceptance", () => {
		const task = mainTask({
			status: "awaiting_acceptance",
			result: { summary: "parser fixed", evidence: ["tests pass"], open: ["docs"] },
		});
		const question = buildAcceptanceQuestion(task);
		expect(question.question).toContain("parser fixed");
		expect(question.question).toContain("tests pass");
		expect(question.question).toContain("docs");
		expect(question.options.map((option) => option.label)).toEqual([
			t("orchestrator.mainTask.accept"),
			t("orchestrator.mainTask.rework"),
			t("orchestrator.mainTask.abandon"),
		]);
	});

	test("caps long evidence lists and keeps the localized count", () => {
		const question = buildPlanApprovalQuestion(
			mainTask({ planEvidence: Array.from({ length: 15 }, (_, index) => `line ${index}`) }),
		);
		expect(question.question).toContain(t("orchestrator.mainTask.moreEvidence", { count: 3 }));
	});

	test("maps accept, rework, abandon, and a custom rework feedback", () => {
		const question = buildAcceptanceQuestion(
			mainTask({ status: "awaiting_acceptance", result: { summary: "parser fixed", evidence: ["tests pass"] } }),
		);
		const [accept, rework, abandon] = question.options.map((option) => option.label);
		expect(decideAcceptance(question, [[accept!]])).toEqual({ kind: "accept" });
		expect(decideAcceptance(question, [[rework!]])).toEqual({ kind: "rework" });
		expect(decideAcceptance(question, [[abandon!]])).toEqual({ kind: "abandon" });
		expect(decideAcceptance(question, [["add a regression test"]])).toEqual({
			kind: "rework",
			feedback: "add a regression test",
		});
		expect(decideAcceptance(question, undefined)).toBeUndefined();
	});
});

describe("InteractiveMode main-task prompts", () => {
	beforeEach(() => {
		setLocale("en");
	});

	test("asks once per main-task state, even when the scheduler repeats it", async () => {
		const { context, scheduler } = createContext((questions) => [[questions[0]?.options[0]?.label ?? ""]]);
		const task = mainTask();

		modePrototype.handleMainTaskChanged.call(context, task);
		modePrototype.handleMainTaskChanged.call(context, structuredClone(task));
		await flush();

		expect(context.showExtensionAsk).toHaveBeenCalledTimes(1);
		expect(scheduler.approvePlan).toHaveBeenCalledTimes(1);
	});

	test("asks again after the state moves on", async () => {
		const { context } = createContext(() => undefined);
		modePrototype.handleMainTaskChanged.call(context, mainTask());
		await flush();
		modePrototype.handleMainTaskChanged.call(
			context,
			mainTask({
				status: "awaiting_acceptance",
				updatedAt: 3,
				result: { summary: "parser fixed", evidence: ["tests pass"] },
			}),
		);
		await flush();

		expect(context.showExtensionAsk).toHaveBeenCalledTimes(2);
	});

	test("uses the ask question UI for a single question", async () => {
		const { context, asked } = createContext(() => undefined);
		await modePrototype.promptMainTask.call(context, mainTask());

		expect(asked).toHaveLength(1);
		expect(asked[0]).toHaveLength(1);
		expect(asked[0]?.[0]?.options).toHaveLength(2);
	});

	test("approves the plan through the scheduler", async () => {
		const { context, scheduler } = createContext((questions) => [[questions[0]?.options[0]?.label ?? ""]]);

		await modePrototype.promptMainTask.call(context, mainTask());

		expect(scheduler.approvePlan).toHaveBeenCalledTimes(1);
		expect(scheduler.rejectPlan).not.toHaveBeenCalled();
		expect(context.session.sendCustomMessage).not.toHaveBeenCalled();
	});

	test("rejects with the custom answer as the reason and wakes the root", async () => {
		const { context, scheduler } = createContext(() => [["add a rollback step"]]);

		await modePrototype.promptMainTask.call(context, mainTask());

		expect(scheduler.rejectPlan).toHaveBeenCalledTimes(1);
		expect(scheduler.approvePlan).not.toHaveBeenCalled();
		expect(context.session.sendCustomMessage).toHaveBeenCalledWith(
			expect.objectContaining({
				customType: MAIN_TASK_DECISION,
				display: true,
				content: expect.stringContaining("add a rollback step"),
			}),
			{ triggerTurn: true },
		);
	});

	test("rejects with the no-reason text when the reject option has no text", async () => {
		const { context, scheduler } = createContext((questions) => [[questions[0]?.options[1]?.label ?? ""]]);

		await modePrototype.promptMainTask.call(context, mainTask());

		expect(scheduler.rejectPlan).toHaveBeenCalledTimes(1);
		expect(context.session.sendCustomMessage).toHaveBeenCalledWith(
			expect.objectContaining({ content: expect.stringContaining(t("orchestrator.mainTask.noReason")) }),
			{ triggerTurn: true },
		);
	});

	test("accepts the result through the scheduler", async () => {
		const { context, scheduler } = createContext((questions) => [[questions[0]?.options[0]?.label ?? ""]]);

		await modePrototype.promptMainTask.call(
			context,
			mainTask({ status: "awaiting_acceptance", result: { summary: "parser fixed", evidence: ["tests pass"] } }),
		);

		expect(scheduler.acceptResult).toHaveBeenCalledTimes(1);
		expect(scheduler.rejectResult).not.toHaveBeenCalled();
	});

	test("rework sends the custom feedback as a user message", async () => {
		const { context, scheduler } = createContext(() => [["add a regression test"]]);

		await modePrototype.promptMainTask.call(
			context,
			mainTask({ status: "awaiting_acceptance", result: { summary: "parser fixed", evidence: ["tests pass"] } }),
		);

		expect(scheduler.rejectResult).toHaveBeenCalledWith("add a regression test");
		expect(context.session.sendUserMessage).toHaveBeenCalledWith("add a regression test");
	});

	test("rework without text sends the default feedback", async () => {
		const { context, scheduler } = createContext((questions) => [[questions[0]?.options[1]?.label ?? ""]]);

		await modePrototype.promptMainTask.call(
			context,
			mainTask({ status: "awaiting_acceptance", result: { summary: "parser fixed", evidence: ["tests pass"] } }),
		);

		const defaultFeedback = t("orchestrator.mainTask.reworkDefaultFeedback");
		expect(scheduler.rejectResult).toHaveBeenCalledWith(defaultFeedback);
		expect(context.session.sendUserMessage).toHaveBeenCalledWith(defaultFeedback);
	});

	test("abandon stops the main task and reports it", async () => {
		const { context, scheduler } = createContext((questions) => [[questions[0]?.options[2]?.label ?? ""]]);

		await modePrototype.promptMainTask.call(
			context,
			mainTask({ status: "awaiting_acceptance", result: { summary: "parser fixed", evidence: ["tests pass"] } }),
		);

		expect(scheduler.abandonResult).toHaveBeenCalledTimes(1);
		expect(scheduler.rejectResult).not.toHaveBeenCalled();
		expect(context.session.sendUserMessage).not.toHaveBeenCalled();
		expect(context.showStatus).toHaveBeenCalledWith(t("orchestrator.mainTask.abandoned"));
	});

	test("a dismissed prompt changes nothing", async () => {
		const { context, scheduler } = createContext(() => undefined);

		await modePrototype.promptMainTask.call(context, mainTask());
		await modePrototype.promptMainTask.call(
			context,
			mainTask({ status: "awaiting_acceptance", result: { summary: "parser fixed", evidence: ["tests pass"] } }),
		);

		expect(scheduler.approvePlan).not.toHaveBeenCalled();
		expect(scheduler.rejectPlan).not.toHaveBeenCalled();
		expect(scheduler.acceptResult).not.toHaveBeenCalled();
		expect(scheduler.rejectResult).not.toHaveBeenCalled();
		expect(context.session.sendCustomMessage).not.toHaveBeenCalled();
		expect(context.session.sendUserMessage).not.toHaveBeenCalled();
	});
});

describe("reopening main-task prompts", () => {
	beforeEach(() => {
		setLocale("en");
	});

	test("reopens the dismissed plan question from the panel's root row", async () => {
		const { context, asked, setTask } = createContext(() => undefined, { task: mainTask() });
		modePrototype.handleMainTaskChanged.call(context, mainTask());
		await flush();
		expect(asked).toHaveLength(1);

		setTask(mainTask({ plan: "revised plan after review", updatedAt: 9 }));
		modePrototype.handleMainRowAction.call(context);
		await flush();

		expect(asked).toHaveLength(2);
		expect(context.openMainSession).not.toHaveBeenCalled();
		// The second question is built from the current snapshot, not the event that opened the first.
		expect(asked[1]?.[0]?.question).toContain("revised plan after review");
	});

	test("reopens the dismissed acceptance question from the panel's root row", async () => {
		const task = mainTask({
			status: "awaiting_acceptance",
			updatedAt: 4,
			result: { summary: "parser fixed", evidence: ["tests pass"] },
		});
		const { context, asked } = createContext(() => undefined, { task });
		modePrototype.handleMainTaskChanged.call(context, task);
		await flush();

		modePrototype.handleMainRowAction.call(context);
		await flush();

		expect(asked).toHaveLength(2);
		expect(asked[1]?.[0]?.options).toHaveLength(3);
		expect(asked[1]?.[0]?.question).toContain("parser fixed");
	});

	test("prompts a restored pending state once on resume", async () => {
		const { context, asked } = createContext(() => undefined, { task: mainTask() });

		modePrototype.promptPendingMainTask.call(context);
		await flush();
		expect(asked).toHaveLength(1);

		// A repeated resume or the matching scheduler snapshot does not ask twice.
		modePrototype.promptPendingMainTask.call(context);
		modePrototype.handleMainTaskChanged.call(context, mainTask());
		await flush();
		expect(asked).toHaveLength(1);

		// Esc already dismissed it, so the panel row is the escape hatch.
		modePrototype.handleMainRowAction.call(context);
		await flush();
		expect(asked).toHaveLength(2);
	});

	test("keeps the root row returning to the main view when nothing waits for a decision", async () => {
		const running = createContext(() => undefined, { task: mainTask({ status: "running" }) });
		modePrototype.handleMainRowAction.call(running.context);
		expect(running.asked).toHaveLength(0);
		expect(running.context.openMainSession).toHaveBeenCalledTimes(1);

		const none = createContext(() => undefined);
		modePrototype.handleMainRowAction.call(none.context);
		expect(none.asked).toHaveLength(0);
		expect(none.context.openMainSession).toHaveBeenCalledTimes(1);
	});

	test("does not stack a second question while one is open", async () => {
		const { context, asked } = createContext(() => new Promise<string[][] | undefined>(() => {}), {
			task: mainTask(),
		});

		modePrototype.handleMainTaskChanged.call(context, mainTask());
		modePrototype.handleMainRowAction.call(context);
		await flush();

		expect(asked).toHaveLength(1);
	});
});
