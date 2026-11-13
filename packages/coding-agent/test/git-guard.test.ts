import { describe, expect, it } from "vitest";
import { deniedGitReason, deniedShellReason, shellCommands, shellToolGuard } from "../src/core/git-guard.ts";

describe("deniedGitReason", () => {
	it("finds the subcommand past git's global options", () => {
		expect(deniedGitReason(["git", "-C", "x", "push"])).toContain("git push");
		expect(deniedGitReason(["git", "-c", "user.name=a", "--no-pager", "commit", "-m", "x"])).toContain("git commit");
		expect(deniedGitReason(["git", "--git-dir=.git", "--work-tree", ".", "stash"])).toContain("git stash");
		expect(deniedGitReason(["/usr/bin/git", "reset", "--hard"])).toContain("git reset");
	});

	it("allows fetch, status and look-alike executables", () => {
		expect(deniedGitReason(["git", "fetch", "origin"])).toBeUndefined();
		expect(deniedGitReason(["git", "-C", "x", "status"])).toBeUndefined();
		expect(deniedGitReason(["gitk", "--all"])).toBeUndefined();
		expect(deniedGitReason(["git", "log", "--", "push"])).toBeUndefined();
	});

	it("looks through wrappers that hide git", () => {
		expect(deniedGitReason(["env", "git", "commit"])).toContain("git commit");
		expect(deniedGitReason(["env", "-u", "HOME", "A=1", "git", "push"])).toContain("git push");
		expect(deniedGitReason(["sh", "-c", "git stash"])).toContain("git stash");
		expect(deniedGitReason(["bash", "-lc", "echo hi && git checkout main"])).toContain("git checkout");
		expect(deniedGitReason(["xargs", "-n", "1", "git", "rebase"])).toContain("git rebase");
		expect(deniedGitReason(["nice", "-n", "5", "git", "merge", "x"])).toContain("git merge");
		expect(deniedGitReason(["nohup", "git", "clean", "-fd"])).toContain("git clean");
		expect(deniedGitReason(["timeout", "-s", "KILL", "10", "git", "apply", "p.diff"])).toContain("git apply");
		expect(deniedGitReason(["command", "git", "switch", "x"])).toContain("git switch");
		expect(deniedGitReason(["find", ".", "-exec", "git", "push", ";"])).toContain("git push");
		expect(deniedGitReason(["timeout", "10", "git", "status"])).toBeUndefined();
	});

	it("refuses aliases defined on the command line", () => {
		expect(deniedGitReason(["git", "-c", "alias.up=push", "up"])).toContain("aliases");
	});

	it("scoped to its own worktree and branch, a child's normal git work is allowed and everything beyond the tree is not", () => {
		const scope = { ownWorktree: true, ownBranch: "task-branch" };
		for (const command of [
			"git commit -m step done",
			"git rebase main",
			"git merge --ff-only main",
			"git checkout -b task-branch",
			"git checkout main",
			"git stash",
			"git reset --hard",
			"git clean -fd",
			"git restore .",
			"git branch -D task-branch",
			"git branch -f task-branch HEAD~1",
			"git branch work-branch",
			"git tag v2",
			"git update-ref refs/heads/task-branch HEAD~1",
			"sh -c 'git rebase main'",
		])
			expect(deniedShellReason(command, scope), command).toBeUndefined();
		for (const command of [
			"git push origin HEAD",
			"git update-ref refs/heads/main HEAD~1",
			"git branch -D old-attempt",
			"git branch -f main HEAD~3",
			"git branch -m task-branch renamed",
			"git tag -d v1",
			"git tag -f v1 HEAD",
			"git worktree remove ../other",
			"git remote set-url origin https://example.invalid",
			"git config user.name a",
			"git reflog expire --expire=now",
			"git gc --prune=now",
			"git filter-branch -- main",
		])
			expect(deniedShellReason(command, scope), command).toContain(command.split(" ")[1]!);
	});

	it("an own-worktree allowance never follows a path redirect out of the worktree", () => {
		const scope = { ownWorktree: true, ownBranch: "task-branch" };
		expect(deniedShellReason("git -C .. rebase main", scope)).toContain("outside the task's worktree");
		expect(deniedShellReason("git --git-dir=../other/.git rebase main", scope)).toContain(
			"outside the task's worktree",
		);
		expect(deniedShellReason("git -C .. status", scope)).toBeUndefined();
	});

	it("the scope is opt-in: read-only callers keep the full refusal", () => {
		expect(deniedShellReason("git commit -m x")).toContain("git commit");
		expect(deniedShellReason("git commit -m x", {})).toContain("git commit");
	});
});

describe("deniedShellReason", () => {
	it("checks every command of a shell line", () => {
		expect(deniedShellReason("a && git reset --hard")).toContain("git reset");
		expect(deniedShellReason("ls; git push origin main")).toContain("git push");
		expect(deniedShellReason("cat x | git apply")).toContain("git apply");
		expect(deniedShellReason("echo $(git stash)")).toContain("git stash");
		expect(deniedShellReason('echo "`git commit -am x`"')).toContain("git commit");
		expect(deniedShellReason("(cd sub && git checkout -b x)")).toContain("git checkout");
		expect(deniedShellReason("FOO=1 git merge main")).toContain("git merge");
		expect(deniedShellReason("if true; then git rebase main; fi")).toContain("git rebase");
		expect(deniedShellReason("ls\ngit clean -fd")).toContain("git clean");
	});

	it("allows read-only git and quoted text that only mentions git", () => {
		expect(deniedShellReason("git status && git fetch origin")).toBeUndefined();
		expect(deniedShellReason("git diff | grep push > out.txt 2>&1")).toBeUndefined();
		expect(deniedShellReason('echo "git push"')).toBeUndefined();
		expect(deniedShellReason("gitk --all &")).toBeUndefined();
		expect(deniedShellReason("cat <<'EOF' > notes.md\ngit push\nEOF\nls")).toBeUndefined();
		expect(deniedShellReason("# git push\nls")).toBeUndefined();
	});
});

describe("shellCommands", () => {
	it("splits separators, substitutions and subshells into simple commands", () => {
		expect(shellCommands("a 'b c' && (d; e) | f $(g h)")).toEqual([
			["a", "b c"],
			["d"],
			["e"],
			["g", "h"],
			["f", ""],
		]);
	});
});

describe("shellToolGuard", () => {
	it("refuses a worker's bash call that runs irreversible git and lets the rest through", () => {
		expect(shellToolGuard("bash", { command: "npm test && git commit -am wip" })).toContain("git commit");
		expect(shellToolGuard("bash", { command: "git diff --stat" })).toBeUndefined();
		expect(shellToolGuard("read", { path: "src/git-push.ts" })).toBeUndefined();
	});

	it("guards every tool that carries a command, not only bash", () => {
		expect(shellToolGuard("powershell", { command: "git reset --hard HEAD~1" })).toContain("git reset");
		expect(shellToolGuard("powershell", { command: "& git push origin main" })).toContain("git push");
		// PowerShell's backtick escape does not hide the subcommand.
		expect(shellToolGuard("powershell", { command: "git re`set --hard" })).toContain("git reset");
		expect(shellToolGuard("powershell", { command: "git status; Get-ChildItem" })).toBeUndefined();
		expect(shellToolGuard("some_exec", { argv: ["git", "stash"] })).toContain("git stash");
		expect(shellToolGuard("some_exec", { script: "git clean -fdx" })).toContain("git clean");
	});
});

describe("work-discarding and ref-moving forms of otherwise safe verbs", () => {
	it("refuses git restore unless it only unstages", () => {
		expect(deniedShellReason("git restore .")).toContain("git restore");
		expect(deniedShellReason("git restore --source=HEAD~1 src/a.ts")).toContain("git restore");
		expect(deniedShellReason("git restore --staged --worktree a.ts")).toContain("git restore");
		expect(deniedShellReason("git restore -SW a.ts")).toContain("git restore");
		expect(deniedShellReason("git restore --staged a.ts")).toBeUndefined();
		expect(deniedShellReason("git restore -S -- a.ts")).toBeUndefined();
	});

	it("refuses branch and tag deletion or force moves, and update-ref, but allows listing and creating", () => {
		for (const command of [
			"git branch -D feature",
			"git branch -d feature",
			"git branch --delete feature",
			"git branch -f main HEAD~3",
			"git branch --force main HEAD~3",
			"git branch -m old new",
			"git branch -M new",
			"git branch -C main copy",
			"git branch -vD feature",
			"git tag -d v1",
			"git tag -f v1 HEAD",
			"git update-ref refs/heads/main HEAD~1",
		])
			expect(deniedShellReason(command), command).toBeDefined();
		for (const command of [
			"git branch",
			"git branch -a -vv",
			"git branch --merged main",
			"git branch --list 'feat*'",
			"git branch new-branch",
			"git tag -l",
			"git tag v2",
		])
			expect(deniedShellReason(command), command).toBeUndefined();
	});
});
