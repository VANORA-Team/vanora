/**
 * The irreversible-git guard every child role runs under. `child_exec` checks its argv with
 * `deniedGitReason`; a child's shell tool checks its command string with `deniedShellReason`.
 * Both look through git's global options and through wrappers that would otherwise hide git.
 *
 * The scope decides how strict the guard is. Without a scope (read-only roles) every state
 * change is refused. With the caller's own task worktree, everything inside that tree is the
 * subtask's normal work — committing, resetting, stashing, rebasing, merging, checking out
 * branches. What stays refused is exactly the work that reaches beyond the tree: publishing
 * beyond the repository (`push`), raw ref plumbing on refs other than the caller's own branch
 * (`update-ref`), deleting or moving branches other than its own, mutating tags, managing
 * other worktrees, and changing state shared by every worktree (remotes, configuration,
 * reflog expiry, history filters, object pruning). An allowance never follows a path
 * redirect (`-C`, `--git-dir`, `--work-tree`, `--super-prefix`) out of that worktree.
 */

/** How strict the guard runs for this call. */
export interface GitGuardScope {
	/** The caller works inside its own task worktree: its git state changes there are allowed. */
	ownWorktree?: boolean;
	/**
	 * The branch the caller's worktree was created on. Deleting or force-moving branches is
	 * allowed only for this one; undefined refuses every branch mutation form.
	 */
	ownBranch?: string;
}

interface GuardOptions extends GitGuardScope {
	depth?: number;
	/** Internal: a path redirect dropped the allowance; refusals say so. */
	redirected?: boolean;
}

/**
 * `push` publishes beyond the repository: refused for subagents everywhere. The rest of this
 * table is the tree-local state changes in different clothes — `pull` merges or rebases, `am`
 * applies and commits, `cherry-pick` and `revert` commit — and are refused outside the
 * caller's own task worktree. `restore`, `branch`, `tag`, `update-ref` and the shared-state
 * subcommands are decided per form in `conditionalRefusal`.
 */
const REFUSED_EVERYWHERE: Readonly<Record<string, true>> = {
	push: true,
};

const REFUSED_OUTSIDE_OWN_WORKTREE: Readonly<Record<string, true>> = {
	reset: true,
	clean: true,
	apply: true,
	commit: true,
	checkout: true,
	switch: true,
	merge: true,
	rebase: true,
	stash: true,
	pull: true,
	am: true,
	"cherry-pick": true,
	revert: true,
};

/** Git global options that point the command at a path outside the caller's worktree. */
const PATH_REDIRECTS: Readonly<Record<string, true>> = {
	"-C": true,
	"--git-dir": true,
	"--work-tree": true,
	"--super-prefix": true,
};

const isRefused = (subcommand: string, options: GuardOptions): boolean =>
	REFUSED_EVERYWHERE[subcommand] === true ||
	(REFUSED_OUTSIDE_OWN_WORKTREE[subcommand] === true && !options.ownWorktree);

/** Whether a word is a short-flag cluster (`-df`) holding any of the letters in `flags`. */
function hasShortFlag(word: string, flags: string): boolean {
	return /^-[A-Za-z]+$/.test(word) && [...word.slice(1)].some((flag) => flags.includes(flag));
}

/** Options of these subcommands that take the next word as their value instead of being a positional. */
const SUBCOMMAND_VALUE_OPTIONS: Readonly<Record<string, Readonly<Record<string, true>>>> = {
	branch: {
		"--points-at": true,
		"--contains": true,
		"--no-contains": true,
		"--merged": true,
		"--no-merged": true,
		"--sort": true,
		"--format": true,
		"--column": true,
		"--abbrev": true,
		"--set-upstream-to": true,
		"-u": true,
	},
	tag: {
		"--points-at": true,
		"--contains": true,
		"--no-contains": true,
		"--merged": true,
		"--no-merged": true,
		"--sort": true,
		"--format": true,
		"-m": true,
		"-F": true,
	},
	"update-ref": { "-m": true },
	config: { "--file": true, "--blob": true },
};

const CONFIG_READ_OPTIONS: Readonly<Record<string, true>> = {
	"--get": true,
	"--get-all": true,
	"--get-regexp": true,
	"--get-urlmatch": true,
	"--get-color": true,
	"--get-colorbool": true,
	"--list": true,
	"-l": true,
};

const CONFIG_WRITE_OPTIONS: Readonly<Record<string, true>> = {
	"--add": true,
	"--unset": true,
	"--unset-all": true,
	"--replace-all": true,
	"--remove-section": true,
	"--rename-section": true,
	"--edit": true,
	"-e": true,
};

const REMOTE_MUTATIONS: Readonly<Record<string, true>> = {
	add: true,
	remove: true,
	rename: true,
	"set-url": true,
	"set-head": true,
	"set-branches": true,
	prune: true,
	update: true,
};

/** The non-option words of a subcommand's arguments: options (and their values) are skipped. */
function positionalArgs(args: readonly string[], valueOptions: Readonly<Record<string, true>>): string[] {
	const out: string[] = [];
	for (let index = 0; index < args.length; index++) {
		const word = args[index]!;
		if (word === "--") {
			out.push(...args.slice(index + 1));
			break;
		}
		const [name, inlineValue] = word.startsWith("--") && word.includes("=") ? word.split(/=(.*)/s, 2) : [word];
		if (valueOptions[name!] === true && inlineValue === undefined) index += 1;
		if (word.startsWith("-") && word !== "-") continue;
		out.push(word);
	}
	return out;
}

/**
 * Why this subcommand's form reaches beyond the caller's tree (or, without an allowance,
 * discards work at all); undefined when the form stays inside the allowance.
 */
function conditionalRefusal(subcommand: string, args: readonly string[], guard: GuardOptions): string | undefined {
	const options = args.slice(0, args.includes("--") ? args.indexOf("--") : undefined);
	if (subcommand === "branch") {
		const deletes = options.some((word) => word.split("=")[0] === "--delete" || hasShortFlag(word, "dD"));
		const forces = options.some((word) => word.split("=")[0] === "--force" || hasShortFlag(word, "f"));
		const renames = options.some((word) => word.split("=")[0] === "--move" || hasShortFlag(word, "mM"));
		const copies = options.some((word) => word.split("=")[0] === "--copy" || hasShortFlag(word, "cC"));
		if (!deletes && !forces && !renames && !copies) return undefined; // listing and creating are safe
		if (!guard.ownWorktree) return refusal(subcommand, guard, "it deletes, moves or overwrites a branch");
		if (renames || copies)
			return refusal(subcommand, guard, "it renames or copies branches; the task's branch name must stay");
		// Deleting or force-moving: only the caller's own branch may be touched.
		const touched = positionalArgs(args, SUBCOMMAND_VALUE_OPTIONS.branch!)[0];
		return touched === guard.ownBranch
			? undefined
			: refusal(subcommand, guard, "it changes a branch beyond the caller's own task branch");
	}
	if (subcommand === "tag") {
		const mutating = options.some(
			(word) => word.split("=")[0] === "--delete" || word.split("=")[0] === "--force" || hasShortFlag(word, "df"),
		);
		return mutating ? refusal(subcommand, guard, "it deletes or moves a tag shared by every worktree") : undefined;
	}
	if (subcommand === "update-ref") {
		if (options.some((word) => word.split("=")[0] === "--stdin"))
			return refusal(subcommand, guard, "it reads ref changes from stdin, which cannot be checked");
		// `git update-ref -d <ref>` deletes, `<ref> [<new>]` moves: both touch the first positional.
		const touched = positionalArgs(args, SUBCOMMAND_VALUE_OPTIONS["update-ref"]!)[0];
		return touched === `refs/heads/${guard.ownBranch}`
			? undefined
			: refusal(subcommand, guard, "it moves a ref beyond the caller's own task branch");
	}
	if (subcommand === "restore") {
		// Only `--staged` alone touches nothing but the index; the working tree is where work lives.
		const staged = options.some((word) => word === "--staged" || hasShortFlag(word, "S"));
		const worktree = options.some((word) => word === "--worktree" || hasShortFlag(word, "W"));
		return (staged && !worktree) || guard.ownWorktree
			? undefined
			: refusal(subcommand, guard, "it overwrites working-tree files");
	}
	if (subcommand === "worktree") {
		const verb = positionalArgs(args, {})[0];
		return !verb || verb === "list"
			? undefined
			: refusal(subcommand, guard, "it manages worktrees beyond the caller's own");
	}
	if (subcommand === "remote") {
		const verb = positionalArgs(args, {})[0];
		return verb && REMOTE_MUTATIONS[verb] === true
			? refusal(subcommand, guard, "it changes remotes shared by every worktree")
			: undefined;
	}
	if (subcommand === "config") {
		if (options.some((word) => CONFIG_READ_OPTIONS[word.split("=")[0]!] === true)) return undefined;
		const writes = options.some((word) => CONFIG_WRITE_OPTIONS[word.split("=")[0]!] === true);
		// `git config <key> <value>` writes the shared configuration; a lone key reads it.
		return writes || positionalArgs(args, SUBCOMMAND_VALUE_OPTIONS.config!).length >= 2
			? refusal(subcommand, guard, "it writes configuration shared by every worktree")
			: undefined;
	}
	if (subcommand === "reflog") {
		const verb = positionalArgs(args, {})[0];
		return verb === "expire" || verb === "delete"
			? refusal(subcommand, guard, "it drops reflog history shared by every worktree")
			: undefined;
	}
	if (subcommand === "filter-branch" || subcommand === "filter-repo")
		return refusal(subcommand, guard, "it rewrites history shared by every worktree");
	if (subcommand === "gc") {
		const prunes = options.some((word) => word.split("=")[0]!.startsWith("--prune"));
		return prunes ? refusal(subcommand, guard, "it prunes objects shared by every worktree") : undefined;
	}
	return undefined;
}

/** Git global options that take the next word as their value. */
const GIT_VALUE_OPTIONS: Readonly<Record<string, true>> = {
	"-C": true,
	"-c": true,
	"--git-dir": true,
	"--work-tree": true,
	"--namespace": true,
	"--super-prefix": true,
	"--config-env": true,
	"--attr-source": true,
	"--list-cmds": true,
};

const SHELLS: Readonly<Record<string, true>> = {
	sh: true,
	bash: true,
	zsh: true,
	dash: true,
	ksh: true,
	mksh: true,
	ash: true,
	busybox: true,
};

/** Shell options of `sh`/`bash` that take the next word as their value. */
const SHELL_VALUE_OPTIONS: Readonly<Record<string, true>> = {
	"-o": true,
	"+o": true,
	"-O": true,
	"+O": true,
	"--rcfile": true,
	"--init-file": true,
};

/** Commands that run another command: options to skip, then fixed positionals, then the command. */
const WRAPPERS: Readonly<Record<string, { values: readonly string[]; positionals: number }>> = {
	nice: { values: ["-n", "--adjustment"], positionals: 0 },
	nohup: { values: [], positionals: 0 },
	timeout: { values: ["-s", "--signal", "-k", "--kill-after"], positionals: 1 },
	command: { values: [], positionals: 0 },
	exec: { values: ["-a"], positionals: 0 },
	builtin: { values: [], positionals: 0 },
	xargs: {
		values: [
			"-a",
			"--arg-file",
			"-d",
			"--delimiter",
			"-E",
			"-I",
			"-L",
			"-n",
			"--max-args",
			"-P",
			"--max-procs",
			"-s",
			"--max-chars",
			"--process-slot-var",
		],
		positionals: 0,
	},
	sudo: { values: ["-u", "-g", "-C", "-D", "-h", "-p", "-r", "-t", "-U", "-T"], positionals: 0 },
	doas: { values: ["-u", "-C"], positionals: 0 },
	stdbuf: { values: ["-i", "-o", "-e"], positionals: 0 },
	time: { values: ["-f", "-o"], positionals: 0 },
	setsid: { values: [], positionals: 0 },
	ionice: { values: ["-c", "-n", "-p", "-P", "-u"], positionals: 0 },
	chrt: { values: [], positionals: 1 },
	watch: { values: ["-n", "--interval", "-d"], positionals: 0 },
	unbuffer: { values: [], positionals: 0 },
};

/** Words that open or continue shell syntax before a command's real first word. */
const SHELL_KEYWORDS: ReadonlySet<string> = new Set([
	"if",
	"then",
	"else",
	"elif",
	"fi",
	"do",
	"done",
	"while",
	"until",
	"for",
	"case",
	"esac",
	"select",
	"function",
	"!",
	"{",
	"}",
	"time",
]);

const ASSIGNMENT = /^[A-Za-z_][A-Za-z0-9_]*\+?=/;
const MAX_DEPTH = 8;

function executableName(word: string): string {
	const base = word.slice(word.lastIndexOf("/") + 1);
	return base.toLowerCase().endsWith(".exe") ? base.slice(0, -4) : base;
}

function refusal(
	subcommand: string,
	guard: GuardOptions,
	why = "it moves branches, rewrites history or discards work",
): string {
	if (subcommand === "push")
		return `git push is refused for subagents: it publishes beyond this repository, which only the user's session does.`;
	if (guard.redirected)
		return `git ${subcommand} is refused for subagents: ${why}. This command points outside the task's worktree (-C, --git-dir, --work-tree, --super-prefix); run it inside the task's worktree instead.`;
	if (guard.ownWorktree)
		return `git ${subcommand} is refused for subagents: ${why}. A subtask's git reaches only its own worktree and its own branch; \`git fetch\`, \`git status\`, \`git diff\` and \`git log\` stay available everywhere.`;
	return `git ${subcommand} is refused for subagents: ${why}. \`git fetch\`, \`git status\`, \`git diff\` and \`git log\` stay available everywhere.`;
}

/** Skip a wrapper's options and positionals; the rest is the command it runs. */
function wrappedCommand(args: readonly string[], spec: { values: readonly string[]; positionals: number }): string[] {
	let index = 0;
	while (index < args.length) {
		const word = args[index]!;
		if (word === "--") {
			index += 1;
			break;
		}
		if (!word.startsWith("-") || word === "-") break;
		index += spec.values.includes(word) ? 2 : 1;
	}
	return args.slice(index + spec.positionals);
}

function checkGit(args: readonly string[], options: GuardOptions): string | undefined {
	const depth = options.depth ?? 0;
	let index = 0;
	let redirected = false;
	while (index < args.length) {
		const word = args[index]!;
		if (!word.startsWith("-")) break;
		const [name, inlineValue] = word.startsWith("--") && word.includes("=") ? word.split(/=(.*)/s, 2) : [word];
		if (PATH_REDIRECTS[name!] === true) redirected = true;
		if (GIT_VALUE_OPTIONS[name!] === true) {
			const value = inlineValue ?? args[index + 1] ?? "";
			if ((name === "-c" || name === "--config-env") && /^alias\./i.test(value))
				return "Git aliases defined on the command line are refused for subagents; run the git subcommand itself.";
			index += inlineValue === undefined ? 2 : 1;
			continue;
		}
		index += 1;
	}
	const subcommand = args[index];
	if (!subcommand) return undefined;
	// An own-worktree allowance never follows a path redirect out of that worktree.
	const guard = redirected ? { ...options, ownWorktree: false, redirected: true } : options;
	if (isRefused(subcommand, guard)) return refusal(subcommand, guard);
	const conditional = conditionalRefusal(subcommand, args.slice(index + 1), guard);
	if (conditional) return conditional;
	if (subcommand === "submodule") {
		const rest = args.slice(index + 1);
		const foreach = rest.indexOf("foreach");
		if (foreach >= 0) {
			const script = rest.slice(foreach + 1).filter((word) => !word.startsWith("-"));
			return deniedShellReason(script.join(" "), { ...options, depth: depth + 1 });
		}
	}
	return undefined;
}

function checkEnv(args: readonly string[], options: GuardOptions): string | undefined {
	const depth = options.depth ?? 0;
	let index = 0;
	while (index < args.length) {
		const word = args[index]!;
		if (word === "--") {
			index += 1;
			break;
		}
		if (word === "-S" || word === "--split-string" || word.startsWith("-S") || word.startsWith("--split-string=")) {
			const value =
				word === "-S" || word === "--split-string"
					? (args[index + 1] ?? "")
					: word.startsWith("-S")
						? word.slice(2)
						: word.slice("--split-string=".length);
			const consumed = word === "-S" || word === "--split-string" ? 2 : 1;
			const split = shellCommands(value)[0] ?? [];
			return deniedGitReason([...split, ...args.slice(index + consumed)], { ...options, depth: depth + 1 });
		}
		if (word === "-u" || word === "-C" || word === "--unset" || word === "--chdir") {
			index += 2;
			continue;
		}
		if (word.startsWith("-") || ASSIGNMENT.test(word)) {
			index += 1;
			continue;
		}
		break;
	}
	return deniedGitReason(args.slice(index), { ...options, depth: depth + 1 });
}

function checkShell(args: readonly string[], options: GuardOptions): string | undefined {
	const depth = options.depth ?? 0;
	let script: string | undefined;
	let wantsScript = false;
	for (let index = 0; index < args.length; index++) {
		const word = args[index]!;
		if (word === "--") {
			if (wantsScript) script = args[index + 1];
			break;
		}
		if (SHELL_VALUE_OPTIONS[word] === true) {
			index += 1;
			continue;
		}
		if (/^[-+][A-Za-z]+$/.test(word)) {
			if (word.startsWith("-") && word.includes("c")) wantsScript = true;
			continue;
		}
		if (word.startsWith("--")) continue;
		if (wantsScript) script = word;
		break;
	}
	return script === undefined ? undefined : deniedShellReason(script, { ...options, depth: depth + 1 });
}

/** `find ... -exec cmd ... ;` runs `cmd`; every exec clause is checked. */
function checkFind(args: readonly string[], options: GuardOptions): string | undefined {
	const depth = options.depth ?? 0;
	for (let index = 0; index < args.length; index++) {
		if (!["-exec", "-execdir", "-ok", "-okdir"].includes(args[index]!)) continue;
		const end = args.findIndex((word, at) => at > index && (word === ";" || word === "+"));
		const reason = deniedGitReason(args.slice(index + 1, end < 0 ? undefined : end), {
			...options,
			depth: depth + 1,
		});
		if (reason) return reason;
	}
	return undefined;
}

/** Why this argv must not run for a subagent, or undefined when it may. */
export function deniedGitReason(argv: readonly string[], options: GuardOptions = {}): string | undefined {
	const depth = options.depth ?? 0;
	if (depth > MAX_DEPTH) return "The command nests too many wrappers to check; run it directly.";
	const [first, ...args] = argv;
	if (!first) return undefined;
	const name = executableName(first);
	if (name === "git") return checkGit(args, options);
	if (name === "env") return checkEnv(args, options);
	if (SHELLS[name] === true) {
		// `busybox sh -c ...` and `busybox git ...` run their first argument as the applet.
		if (name === "busybox") return deniedGitReason(args, { ...options, depth: depth + 1 });
		return checkShell(args, options);
	}
	if (name === "eval") return deniedShellReason(args.join(" "), { ...options, depth: depth + 1 });
	if (name === "find") return checkFind(args, options);
	const wrapper = WRAPPERS[name];
	if (wrapper) return deniedGitReason(wrappedCommand(args, wrapper), { ...options, depth: depth + 1 });
	return undefined;
}

/** Why this shell command line must not run for a subagent, or undefined when it may. */
export function deniedShellReason(script: string, options: GuardOptions = {}): string | undefined {
	const depth = options.depth ?? 0;
	if (depth > MAX_DEPTH) return "The command nests too many shells to check; run it directly.";
	for (const argv of shellCommands(script)) {
		const reason = deniedGitReason(argv, options);
		if (reason) return reason;
	}
	return undefined;
}

/**
 * The tool-call guard of every child session: any tool call that carries a command — a `command`
 * or `script` string such as `bash` or `powershell` take, or an `argv` array — is refused when it
 * runs irreversible git outside the scope the caller grants. PowerShell's backtick escapes are
 * read through as well.
 */
export function shellToolGuard(toolName: string, args: unknown, scope: GitGuardScope = {}): string | undefined {
	if (!args || typeof args !== "object") return undefined;
	const record = args as Record<string, unknown>;
	if (Array.isArray(record.argv) && record.argv.every((word) => typeof word === "string")) {
		const reason = deniedGitReason(record.argv as string[], scope);
		if (reason) return reason;
	}
	for (const key of ["command", "script"]) {
		const script = record[key];
		if (typeof script !== "string") continue;
		const reason =
			deniedShellReason(script, scope) ??
			(toolName === "bash" ? undefined : deniedShellReason(script.replaceAll("`", ""), scope));
		if (reason) return reason;
	}
	return undefined;
}

/** The content of a `$( ... )` starting after its opening parenthesis, and the index past its close. */
function balancedParens(text: string, start: number): [string, number] {
	let depth = 1;
	let index = start;
	while (index < text.length) {
		const char = text[index]!;
		if (char === "\\") {
			index += 2;
			continue;
		}
		if (char === "'") {
			const close = text.indexOf("'", index + 1);
			index = close < 0 ? text.length : close + 1;
			continue;
		}
		if (char === '"') {
			index += 1;
			while (index < text.length && text[index] !== '"') index += text[index] === "\\" ? 2 : 1;
			index += 1;
			continue;
		}
		if (char === "(") depth += 1;
		else if (char === ")") {
			depth -= 1;
			if (depth === 0) return [text.slice(start, index), index + 1];
		}
		index += 1;
	}
	return [text.slice(start), text.length];
}

/** The content of a backtick substitution starting after its opening backtick, and the index past its close. */
function backtickBody(text: string, start: number): [string, number] {
	let index = start;
	let body = "";
	while (index < text.length && text[index] !== "`") {
		if (text[index] === "\\" && index + 1 < text.length) {
			body += text[index + 1];
			index += 2;
			continue;
		}
		body += text[index];
		index += 1;
	}
	return [body, index + 1];
}

/** Commands inside `$( )` and backticks of text that the shell expands, such as an unquoted heredoc. */
function substitutionCommands(text: string, depth: number): string[][] {
	const found: string[][] = [];
	let index = 0;
	while (index < text.length) {
		if (text[index] === "\\") {
			index += 2;
			continue;
		}
		if (text.startsWith("$(", index) && !text.startsWith("$((", index)) {
			const [body, next] = balancedParens(text, index + 2);
			found.push(...shellCommands(body, depth + 1));
			index = next;
			continue;
		}
		if (text[index] === "`") {
			const [body, next] = backtickBody(text, index + 1);
			found.push(...shellCommands(body, depth + 1));
			index = next;
			continue;
		}
		index += 1;
	}
	return found;
}

/**
 * Split a shell command line into the argv of every simple command it runs, unquoted: separators
 * (`;` `&&` `||` `|` `&` newlines), subshell and group parentheses, and command substitutions
 * (`$( )`, backticks, also inside double quotes) each yield their own commands. Leading variable
 * assignments, keywords and redirections are dropped; heredoc bodies are skipped except for the
 * substitutions an unquoted heredoc expands. Variable expansion is not evaluated.
 */
export function shellCommands(script: string, depth = 0): string[][] {
	if (depth > MAX_DEPTH) return [];
	const commands: string[][] = [];
	let current: string[] = [];
	let word: string | undefined;
	let wordQuoted = false;
	let redirectTarget = false;
	let heredocDelimiter: { strip: boolean } | undefined;
	const heredocs: { delimiter: string; strip: boolean; expands: boolean }[] = [];

	const finishWord = () => {
		if (word === undefined) return;
		if (heredocDelimiter) {
			heredocs.push({ delimiter: word, strip: heredocDelimiter.strip, expands: !wordQuoted });
			heredocDelimiter = undefined;
		} else if (redirectTarget) redirectTarget = false;
		else current.push(word);
		word = undefined;
		wordQuoted = false;
	};
	const finishCommand = () => {
		finishWord();
		let start = 0;
		while (start < current.length && (ASSIGNMENT.test(current[start]!) || SHELL_KEYWORDS.has(current[start]!)))
			start += 1;
		if (start < current.length) commands.push(current.slice(start));
		current = [];
		redirectTarget = false;
	};
	const append = (text: string) => {
		word = (word ?? "") + text;
	};

	let index = 0;
	while (index < script.length) {
		const char = script[index]!;
		if (char === "\n") {
			finishCommand();
			index += 1;
			// Heredoc bodies start on the line after their operator.
			for (const heredoc of heredocs.splice(0)) {
				let body = "";
				while (index < script.length) {
					const lineEnd = script.indexOf("\n", index);
					const line = script.slice(index, lineEnd < 0 ? script.length : lineEnd);
					index = lineEnd < 0 ? script.length : lineEnd + 1;
					if ((heredoc.strip ? line.replace(/^\t+/, "") : line) === heredoc.delimiter) break;
					body += `${line}\n`;
				}
				if (heredoc.expands) commands.push(...substitutionCommands(body, depth));
			}
			continue;
		}
		if (char === " " || char === "\t") {
			finishWord();
			index += 1;
			continue;
		}
		if (char === "#" && word === undefined) {
			const lineEnd = script.indexOf("\n", index);
			index = lineEnd < 0 ? script.length : lineEnd;
			continue;
		}
		if (char === "\\") {
			if (script[index + 1] !== "\n") append(script[index + 1] ?? "");
			index += 2;
			continue;
		}
		if (char === "'") {
			const close = script.indexOf("'", index + 1);
			append(script.slice(index + 1, close < 0 ? script.length : close));
			wordQuoted = true;
			index = close < 0 ? script.length : close + 1;
			continue;
		}
		if (char === "$" && script[index + 1] === "'") {
			let cursor = index + 2;
			let body = "";
			while (cursor < script.length && script[cursor] !== "'") {
				if (script[cursor] === "\\" && cursor + 1 < script.length) {
					body += script[cursor + 1];
					cursor += 2;
					continue;
				}
				body += script[cursor];
				cursor += 1;
			}
			append(body);
			wordQuoted = true;
			index = cursor + 1;
			continue;
		}
		if (char === '"') {
			let cursor = index + 1;
			let body = "";
			while (cursor < script.length && script[cursor] !== '"') {
				const inner = script[cursor]!;
				if (inner === "\\" && cursor + 1 < script.length) {
					const next = script[cursor + 1]!;
					body += '$`"\\\n'.includes(next) ? (next === "\n" ? "" : next) : `\\${next}`;
					cursor += 2;
					continue;
				}
				if (script.startsWith("$(", cursor) && !script.startsWith("$((", cursor)) {
					const [inside, next] = balancedParens(script, cursor + 2);
					commands.push(...shellCommands(inside, depth + 1));
					cursor = next;
					continue;
				}
				if (inner === "`") {
					const [inside, next] = backtickBody(script, cursor + 1);
					commands.push(...shellCommands(inside, depth + 1));
					cursor = next;
					continue;
				}
				body += inner;
				cursor += 1;
			}
			append(body);
			wordQuoted = true;
			index = cursor + 1;
			continue;
		}
		if (script.startsWith("$((", index)) {
			const [, next] = balancedParens(script, index + 3);
			append("0");
			index = next + 1;
			continue;
		}
		if (script.startsWith("$(", index)) {
			const [inside, next] = balancedParens(script, index + 2);
			commands.push(...shellCommands(inside, depth + 1));
			append("");
			index = next;
			continue;
		}
		if (char === "`") {
			const [inside, next] = backtickBody(script, index + 1);
			commands.push(...shellCommands(inside, depth + 1));
			append("");
			index = next;
			continue;
		}
		if (char === "<" || char === ">" || (char === "&" && script[index + 1] === ">")) {
			// A file-descriptor number right before the operator belongs to it, not to the command.
			if (word !== undefined && /^\d+$/.test(word) && !wordQuoted) word = undefined;
			finishWord();
			if (script.startsWith("<<<", index)) {
				index += 3;
				redirectTarget = true;
			} else if (script.startsWith("<<-", index)) {
				index += 3;
				heredocDelimiter = { strip: true };
			} else if (script.startsWith("<<", index)) {
				index += 2;
				heredocDelimiter = { strip: false };
			} else {
				index += 1;
				while (index < script.length && ">&|<".includes(script[index]!)) index += 1;
				redirectTarget = true;
			}
			continue;
		}
		if (char === ";" || char === "&" || char === "|" || char === "(" || char === ")") {
			finishCommand();
			index += 1;
			while (index < script.length && (script[index] === char || (char === "|" && script[index] === "&")))
				index += 1;
			continue;
		}
		append(char);
		index += 1;
	}
	finishCommand();
	return commands;
}
