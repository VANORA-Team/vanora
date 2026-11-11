import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { SettingsManager } from "../src/core/settings-manager.ts";
import {
	captureFromAnswer,
	captureQuestion,
	declaredCapture,
	ensureScratchDir,
	normalizeGolden,
	removeScratch,
	sideBySide,
	suggestCapture,
	writeVisualDraft,
} from "../src/core/ui-capture.ts";

let dir: string | undefined;
const temp = () => {
	dir = mkdtempSync(join(tmpdir(), "vanora-ui-capture-"));
	return dir;
};

afterEach(() => {
	if (dir) rmSync(dir, { recursive: true, force: true });
	dir = undefined;
});

const CONFIRM = new Set(["确认", "confirm", "yes"]);

describe("capture declaration", () => {
	it("reads an explicit declaration from AGENTS.md before looking at the project", async () => {
		const root = temp();
		writeFileSync(join(root, "AGENTS.md"), "# Rules\n\n- UI capture: `tui`\n");
		writeFileSync(join(root, "package.json"), JSON.stringify({ dependencies: { react: "18" } }));
		expect(await suggestCapture(root)).toMatchObject({ mode: "tui", source: "agents-md" });
		expect(declaredCapture("界面采集：none")).toBe("none");
		expect(declaredCapture("we capture screenshots sometimes")).toBeUndefined();
	});

	it("infers the mode from the project type", async () => {
		const web = temp();
		writeFileSync(join(web, "package.json"), JSON.stringify({ devDependencies: { vite: "5" } }));
		expect(await suggestCapture(web)).toMatchObject({ mode: "webui", source: "inferred" });
		rmSync(web, { recursive: true, force: true });

		const mono = temp();
		writeFileSync(join(mono, "package.json"), JSON.stringify({ workspaces: ["packages/*"] }));
		mkdirSync(join(mono, "packages", "tui"), { recursive: true });
		writeFileSync(join(mono, "packages", "tui", "package.json"), JSON.stringify({ name: "@acme/tui" }));
		expect(await suggestCapture(mono)).toMatchObject({ mode: "tui", source: "inferred" });
		rmSync(mono, { recursive: true, force: true });

		const plain = temp();
		expect(await suggestCapture(plain)).toMatchObject({ mode: "text", source: "inferred" });
	});

	it("turns the user's answer into a declaration and writes it to project settings", () => {
		const { options } = captureQuestion({ mode: "webui", source: "inferred", reason: "vite" });
		expect(options[0]).toMatchObject({ id: "inferred", label: "webui" });
		expect(captureFromAnswer("确认", options, CONFIRM)).toEqual({ mode: "webui", source: "inferred" });
		expect(captureFromAnswer("tui", options, CONFIRM)).toEqual({ mode: "tui", source: "user" });
		expect(captureFromAnswer("还是用 none 吧", options, CONFIRM)).toEqual({ mode: "none", source: "user" });
		expect(captureFromAnswer("随便", options, CONFIRM)).toBeUndefined();

		const root = temp();
		const agentDir = join(root, "agent");
		const settings = SettingsManager.create(root, agentDir);
		settings.setProjectOrchestrationCapture({ mode: "tui", source: "user", confirmedAt: "2026-11-11T00:00:00.000Z" });
		expect(settings.getOrchestrationCapture()).toEqual({
			mode: "tui",
			source: "user",
			confirmedAt: "2026-11-11T00:00:00.000Z",
		});
		return settings.flush().then(() => {
			const written = JSON.parse(readFileSync(join(root, ".vanora", "settings.json"), "utf8")) as {
				orchestration?: { capture?: { mode: string } };
			};
			expect(written.orchestration?.capture?.mode).toBe("tui");
		});
	});
});

describe("scratch drafts", () => {
	it("keeps drafts under .vanora/scratch/<session>/<task>, ignored by git, and removes them", async () => {
		const root = temp();
		const path = await writeVisualDraft({
			repoRoot: root,
			sessionId: "s1",
			taskId: "t-1",
			index: 0,
			form: "wireframe",
			draft: "<div>Save</div>",
		});
		expect(path).toBe(join(".vanora", "scratch", "s1", "t-1", "visual-1.html"));
		expect(readFileSync(join(root, ".vanora", "scratch", ".gitignore"), "utf8")).toBe("*\n");
		await ensureScratchDir(root, "s1", "t-2");
		await removeScratch(root, "s1", "t-1");
		expect(existsSync(join(root, path))).toBe(false);
		expect(existsSync(join(root, ".vanora", "scratch", "s1", "t-2"))).toBe(true);
		await removeScratch(root, "s1");
		expect(existsSync(join(root, ".vanora", "scratch", "s1"))).toBe(false);
	});
});

describe("golden normalization", () => {
	it("strips ANSI, trailing whitespace and runs of spaces", () => {
		expect(normalizeGolden("\u001b[31mSave\u001b[0m   button  \r\n  next\t\n")).toBe("Save button\n next\n");
	});

	it("shows a draft and a render side by side without judging", () => {
		const view = sideBySide("[ Save ]", "\u001b[1m[ Save  ]\u001b[0m\nextra");
		expect(view.split("\n")).toEqual([
			"确认稿   │ 实际渲染",
			"─────────┼─────────",
			"[ Save ] │ [ Save ]",
			"         │ extra",
		]);
	});
});
