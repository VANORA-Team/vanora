/**
 * The irreversible-git guard every child role runs under. `child_exec` checks its argv with
 * `deniedGitReason`; a child's shell tool checks its command string with `deniedShellReason`.
 * Both look through git's global options and through wrappers that would otherwise hide git.
 */

/**
 * Subcommands that move branches, rewrite history or discard work. `pull` merges or rebases,
 * `am` applies and commits, `cherry-pick` and `revert` commit, `update-ref` moves any ref: they
 * are the same operations. `restore`, `branch` and `tag` are refused only in the forms that discard
 * work or move refs (see `conditionalRefusal`).
 */
const DENIED_GIT: Readonly<Record<string, true>> = {
	push: true,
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
	"update-ref": true,
};

/** Long options of `git branch` that delete, force-move or rename a branch. */
const BRANCH_REF_OPTIONS: Readonly<Record<string, true>> = {
	"--delete": true,
	"--force": true,
	"--move": true,
};

/** Whether a word is a short-flag cluster (`-df`) holding any of the letters in `flags`. */
function hasShortFlag(word: string, flags: string): boolean {
	return /^-[A-Za-z]+$/.test(word) && [...word.slice(1)].some((flag) => flags.includes(flag));
}

/** Why `restore`, `branch` or `tag` with these arguments discards work or moves refs; undefined otherwise. */
function conditionalRefusal(subcommand: string, args: readonly string[]): string | undefined {
	const options = args.slice(0, args.includes("--") ? args.indexOf("--") : undefined);
	if (subcommand === "restore") {
		// Only `--staged` alone touches nothing but the index; the working tree is where work lives.
		const staged = options.some((word) => word === "--staged" || hasShortFlag(word, "S"));
		const worktree = options.some((word) => word === "--worktree" || hasShortFlag(word, "W"));
		return staged && !worktree ? undefined : refusal("restore", "it overwrites working-tree files");
	}
	if (subcommand === "branch") {
		const moves = options.some(
			(word) => BRANCH_REF_OPTIONS[word.split("=")[0]!] === true || hasShortFlag(word, "dDfmMC"),
		);
		return moves ? refusal("branch with -d/-D/-f/-m/-M/-C", "it deletes, moves or overwrites a branch") : undefined;
	}
	if (subcommand === "tag") {
		const moves = options.some((word) => word === "--delete" || word === "--force" || hasShortFlag(word, "df"));
		return moves ? refusal("tag with -d/-f", "it deletes or moves a tag") : undefined;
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

function refusal(subcommand: string, why = "it moves branches, rewrites history or discards work"): string {
	return `git ${subcommand} is refused for subagents: ${why}. The harness commits a succeeded worker's changes itself; \`git fetch\`, \`git status\`, \`git diff\` and \`git log\` stay available.`;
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

function checkGit(args: readonly string[], depth: number): string | undefined {
	let index = 0;
	while (index < args.length) {
		const word = args[index]!;
		if (!word.startsWith("-")) break;
		const [name, inlineValue] = word.startsWith("--") && word.includes("=") ? word.split(/=(.*)/s, 2) : [word];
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
	if (DENIED_GIT[subcommand] === true) return refusal(subcommand);
	const conditional = conditionalRefusal(subcommand, args.slice(index + 1));
	if (conditional) return conditional;
	if (subcommand === "submodule") {
		const rest = args.slice(index + 1);
		const foreach = rest.indexOf("foreach");
		if (foreach >= 0) {
			const script = rest.slice(foreach + 1).filter((word) => !word.startsWith("-"));
			return deniedShellReason(script.join(" "), depth + 1);
		}
	}
	return undefined;
}

function checkEnv(args: readonly string[], depth: number): string | undefined {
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
			return deniedGitReason([...split, ...args.slice(index + consumed)], depth + 1);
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
	return deniedGitReason(args.slice(index), depth + 1);
}

function checkShell(args: readonly string[], depth: number): string | undefined {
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
	return script === undefined ? undefined : deniedShellReason(script, depth + 1);
}

/** `find ... -exec cmd ... ;` runs `cmd`; every exec clause is checked. */
function checkFind(args: readonly string[], depth: number): string | undefined {
	for (let index = 0; index < args.length; index++) {
		if (!["-exec", "-execdir", "-ok", "-okdir"].includes(args[index]!)) continue;
		const end = args.findIndex((word, at) => at > index && (word === ";" || word === "+"));
		const reason = deniedGitReason(args.slice(index + 1, end < 0 ? undefined : end), depth + 1);
		if (reason) return reason;
	}
	return undefined;
}

/** Why this argv must not run for a subagent, or undefined when it may. */
export function deniedGitReason(argv: readonly string[], depth = 0): string | undefined {
	if (depth > MAX_DEPTH) return "The command nests too many wrappers to check; run it directly.";
	const [first, ...args] = argv;
	if (!first) return undefined;
	const name = executableName(first);
	if (name === "git") return checkGit(args, depth);
	if (name === "env") return checkEnv(args, depth);
	if (SHELLS[name] === true) {
		// `busybox sh -c ...` and `busybox git ...` run their first argument as the applet.
		if (name === "busybox") return deniedGitReason(args, depth + 1);
		return checkShell(args, depth);
	}
	if (name === "eval") return deniedShellReason(args.join(" "), depth + 1);
	if (name === "find") return checkFind(args, depth);
	const wrapper = WRAPPERS[name];
	if (wrapper) return deniedGitReason(wrappedCommand(args, wrapper), depth + 1);
	return undefined;
}

/** Why this shell command line must not run for a subagent, or undefined when it may. */
export function deniedShellReason(script: string, depth = 0): string | undefined {
	if (depth > MAX_DEPTH) return "The command nests too many shells to check; run it directly.";
	for (const argv of shellCommands(script)) {
		const reason = deniedGitReason(argv, depth);
		if (reason) return reason;
	}
	return undefined;
}

/**
 * The tool-call guard of every child session: any tool call that carries a command — a `command`
 * or `script` string such as `bash` or `powershell` take, or an `argv` array — is refused when it
 * runs irreversible git. PowerShell's backtick escapes are read through as well.
 */
export function shellToolGuard(toolName: string, args: unknown): string | undefined {
	if (!args || typeof args !== "object") return undefined;
	const record = args as Record<string, unknown>;
	if (Array.isArray(record.argv) && record.argv.every((word) => typeof word === "string")) {
		const reason = deniedGitReason(record.argv as string[]);
		if (reason) return reason;
	}
	for (const key of ["command", "script"]) {
		const script = record[key];
		if (typeof script !== "string") continue;
		const reason =
			deniedShellReason(script) ?? (toolName === "bash" ? undefined : deniedShellReason(script.replaceAll("`", "")));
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
