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
		expect(shellToolGuard("read", { command: "git push" })).toBeUndefined();
	});
});
