import { type Component, Container, Text } from "vanora/tui";
import { beforeAll, describe, expect, it, vi } from "vitest";
import { KeybindingsManager } from "../src/core/keybindings.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

type ExtensionDialogEntry = {
	component: Component;
	blocked?: { kind: "permission" | "question" | "auth"; message: string };
	coexist?: boolean;
};

type WorktreeFixture = {
	id: string;
	name: string;
	path: string;
	branch: string;
	head: string;
	primary: boolean;
	dirty: boolean;
	changedFiles: number;
};

type DialogContext = {
	extensionDialogs: ExtensionDialogEntry[];
	editorContainer: Container;
	editor: Component & { getText(): string; setText(text: string): void };
	defaultEditor: Component & {
		getText(): string;
		setText(text: string): void;
		getPaddingX(): number;
	};
	focused: Component | undefined;
	keybindings: KeybindingsManager;
	chatContainer: Container;
	runtimeHost: {
		orchestrator?: {
			worktrees: {
				list(): Promise<WorktreeFixture[]>;
				isInUse(id: string): boolean;
				remove(id: string): Promise<void>;
			};
		};
	};
	ui: {
		setFocus: (component: Component) => void;
		getFocusedComponent: () => Component | undefined;
		hasOverlay: () => boolean;
		requestRender: () => void;
	};
	programStatus: { setBlocked: ReturnType<typeof vi.fn> };
	disposeActiveSelector: () => void;
	toggleToolOutputExpansion: () => void;
};

type DialogMethods = {
	showExtensionConfirm(title: string, message: string, opts?: { signal?: AbortSignal }): Promise<boolean>;
	showExtensionSelector(title: string, options: string[]): Promise<string | undefined>;
	showExtensionCustom<T>(
		factory: (tui: unknown, theme: unknown, keybindings: unknown, done: (result: T) => void) => Component,
		options?: { blocked?: { kind: "permission" | "question" | "auth"; message: string } },
	): Promise<T>;
	restoreEditorSlot(editor?: Component): void;
	setCustomEditorComponent(
		factory: ((tui: unknown, theme: unknown, keybindings: unknown) => Component) | undefined,
	): void;
	handleFocusInput(data: string): { consume?: boolean; data?: string } | undefined;
	removeWorktreeFromPanel(worktreeId: string): Promise<void>;
};

function createContext(): DialogContext & DialogMethods {
	const prototype = InteractiveMode.prototype as unknown as Record<string, unknown>;
	let editorText = "";
	const editor = Object.assign(new Text("editor"), {
		getText: () => editorText,
		setText: (text: string) => {
			editorText = text;
		},
	});
	const defaultEditor = Object.assign(new Text("default editor"), {
		getText: () => "",
		setText: () => {},
		getPaddingX: () => 0,
	});
	const context: DialogContext = {
		extensionDialogs: [],
		editorContainer: new Container(),
		editor,
		defaultEditor,
		focused: undefined,
		keybindings: new KeybindingsManager(),
		chatContainer: new Container(),
		runtimeHost: {},
		ui: {
			setFocus: (component) => {
				context.focused = component;
			},
			getFocusedComponent: () => context.focused,
			hasOverlay: () => false,
			requestRender: vi.fn(),
		},
		programStatus: { setBlocked: vi.fn() },
		disposeActiveSelector: vi.fn(),
		toggleToolOutputExpansion: vi.fn(),
	};
	return new Proxy(context, {
		get(target, key, receiver) {
			if (key in target) return Reflect.get(target, key, receiver);
			const value = prototype[key as string];
			return typeof value === "function" ? value.bind(receiver) : value;
		},
	}) as DialogContext & DialogMethods;
}

function visible(context: DialogContext): string {
	const children = context.editorContainer.children;
	expect(children).toContain(context.focused);
	const top = context.extensionDialogs.at(-1);
	if (top?.coexist) {
		// setEditorSlot installs the editor first and the dialog second, so a confirmation shares
		// the slot instead of replacing the editor. setCustomEditorComponent can swap this.editor
		// while a dialog is open without touching the slot, so identify the editor by its text API
		// rather than by object identity with the current this.editor.
		expect(children).toHaveLength(2);
		expect(children[1]).toBe(top.component);
		expect(typeof (children[0] as { getText?: unknown }).getText).toBe("function");
	} else if (top) {
		// Selectors, inline inputs, and custom components still own the slot exclusively.
		expect(children).toEqual([top.component]);
	} else {
		expect(children).toEqual([context.focused]);
	}
	return (context.focused?.render(80) ?? []).join("\n");
}

function replacementEditor(label: string): Component & { getText(): string; setText(text: string): void } {
	let text = "";
	return Object.assign(new Text(label), {
		getText: () => text,
		setText: (value: string) => {
			text = value;
		},
	});
}

// xterm encodings for the default app.focus.next / app.focus.previous shortcuts.
const FOCUS_NEXT = "\x1b[1;7C";
const FOCUS_PREVIOUS = "\x1b[1;7D";

function worktreeFixture(partial: Partial<WorktreeFixture> & { id: string }): WorktreeFixture {
	return {
		name: partial.id,
		path: `/tmp/${partial.id}`,
		branch: `branch-${partial.id}`,
		head: "0000000",
		primary: false,
		dirty: false,
		changedFiles: 0,
		...partial,
	};
}

async function openWorktreeRemoval(
	context: DialogContext & DialogMethods,
	remove: (id: string) => Promise<void>,
): Promise<{ confirm: Component; removing: Promise<void> }> {
	context.runtimeHost.orchestrator = {
		worktrees: {
			list: async () => [worktreeFixture({ id: "wt-a" })],
			isInUse: () => false,
			remove,
		},
	};
	const removing = context.removeWorktreeFromPanel("wt-a");
	await vi.waitFor(() => expect(context.extensionDialogs).toHaveLength(1));
	const confirm = context.extensionDialogs[0]!.component;
	expect(context.focused).toBe(confirm);
	return { confirm, removing };
}

describe("InteractiveMode extension dialogs", () => {
	beforeAll(() => initTheme("dark"));

	// Regression for #11166: a second dialog replaced the first one and the first promise never settled.
	it("shows the earlier confirm again after the later one is answered", async () => {
		const context = createContext();
		const first = context.showExtensionConfirm("First", "first dialog");
		const second = context.showExtensionConfirm("Second", "second dialog");

		expect(visible(context)).toContain("Second");
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", {
			kind: "permission",
			message: "Second",
		});
		context.focused?.handleInput?.("\x1b");
		await expect(second).resolves.toBe(false);

		expect(visible(context)).toContain("First");
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", {
			kind: "permission",
			message: "First",
		});
		context.focused?.handleInput?.("\r");
		await expect(first).resolves.toBe(true);
		expect(context.focused).toBe(context.editor);
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", undefined);
	});

	it("removes a hidden dialog when its signal aborts", async () => {
		const context = createContext();
		const controller = new AbortController();
		const first = context.showExtensionConfirm("First", "first dialog", { signal: controller.signal });
		const second = context.showExtensionConfirm("Second", "second dialog");

		controller.abort();
		await expect(first).resolves.toBe(false);
		expect(visible(context)).toContain("Second");

		context.focused?.handleInput?.("\r");
		await expect(second).resolves.toBe(true);
		expect(context.focused).toBe(context.editor);
	});

	// Regression for #9909: a second inline custom component replaced the first one and the first promise never settled.
	it("stacks concurrent inline custom components", async () => {
		const context = createContext();
		const dones: Array<(result: string) => void> = [];
		const open = (label: string) =>
			context.showExtensionCustom<string>((_tui, _theme, _keybindings, done) => {
				dones.push(done);
				return new Text(label);
			});
		const first = open("custom one");
		const second = open("custom two");
		await vi.waitFor(() => expect(dones).toHaveLength(2));
		await vi.waitFor(() => expect(visible(context)).toContain("custom two"));

		dones[1]("two");
		await expect(second).resolves.toBe("two");
		expect(visible(context)).toContain("custom one");

		dones[0]("one");
		await expect(first).resolves.toBe("one");
		expect(context.focused).toBe(context.editor);
	});

	it("shows a confirm opened from an inline custom component and then restores the component", async () => {
		const context = createContext();
		let confirmed: Promise<boolean> | undefined;
		let done: ((result: string) => void) | undefined;
		const custom = context.showExtensionCustom<string>((_tui, _theme, _keybindings, finish) => {
			done = finish;
			return Object.assign(new Text("custom form"), {
				handleInput: () => {
					confirmed = context.showExtensionConfirm("Discard?", "discard changes");
				},
			});
		});
		await vi.waitFor(() => expect(visible(context)).toContain("custom form"));

		context.focused?.handleInput?.("x");
		expect(visible(context)).toContain("Discard?");
		context.focused?.handleInput?.("\x1b");
		await expect(confirmed).resolves.toBe(false);

		expect(visible(context)).toContain("custom form");
		done?.("kept");
		await expect(custom).resolves.toBe("kept");
		expect(context.focused).toBe(context.editor);
	});

	// Regression for #11428: inline custom dialogs could not report blocked program status.
	it("reports blocked status for an inline custom component that opts in", async () => {
		const context = createContext();
		const dones: Array<(result: string) => void> = [];
		const first = context.showExtensionCustom<string>(
			(_tui, _theme, _keybindings, done) => {
				dones.push(done);
				return new Text("approval");
			},
			{ blocked: { kind: "permission", message: "Approve?" } },
		);
		await vi.waitFor(() => expect(visible(context)).toContain("approval"));
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", {
			kind: "permission",
			message: "Approve?",
		});

		const loader = context.showExtensionCustom<string>((_tui, _theme, _keybindings, done) => {
			dones.push(done);
			return new Text("loading");
		});
		await vi.waitFor(() => expect(visible(context)).toContain("loading"));
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", undefined);

		dones[1]("loaded");
		await expect(loader).resolves.toBe("loaded");
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", {
			kind: "permission",
			message: "Approve?",
		});

		dones[0]("yes");
		await expect(first).resolves.toBe("yes");
		expect(context.focused).toBe(context.editor);
		expect(context.programStatus.setBlocked).toHaveBeenLastCalledWith("extension-dialog", undefined);
	});

	// Regression for #11431: replacing the editor while a dialog was open hid the dialog and left it unanswerable.
	it("keeps an open dialog visible when the editor component is replaced", async () => {
		const context = createContext();
		(context as unknown as { defaultEditor: unknown }).defaultEditor = context.editor;
		const confirmed = context.showExtensionConfirm("Title", "Continue?");
		const customEditor: Component & { getText(): string; setText(text: string): void } = {
			render: () => ["custom editor"],
			invalidate: () => {},
			getText: () => "",
			setText: () => {},
		};
		context.setCustomEditorComponent(() => customEditor);

		expect(visible(context)).toContain("Title");
		context.focused?.handleInput?.("\r");
		await expect(confirmed).resolves.toBe(true);
		expect(context.focused).toBe(customEditor);
		expect(context.editorContainer.children).toEqual([customEditor]);
	});

	it("keeps an open dialog visible when the editor slot is restored", async () => {
		const context = createContext();
		const pending = context.showExtensionConfirm("Decision", "answer me");

		// Leaving and returning to a view restores the slot; the dialog must stay on top of it.
		context.restoreEditorSlot();

		expect(visible(context)).toContain("Decision");
		expect(context.focused).not.toBe(context.editor);
		context.focused?.handleInput?.("\x1b");
		await expect(pending).resolves.toBe(false);
		expect(context.focused).toBe(context.editor);
	});

	it("keeps the confirmation and worktree until it is answered", async () => {
		const context = createContext();
		const remove = vi.fn(async () => {});
		const { confirm, removing } = await openWorktreeRemoval(context, remove);

		expect(context.editorContainer.children).toEqual([context.editor, confirm]);
		expect(remove).not.toHaveBeenCalled();

		// Focus can leave the confirmation without closing it or touching the worktree.
		expect(context.handleFocusInput(FOCUS_PREVIOUS)).toEqual({ consume: true });
		expect(context.focused).toBe(context.editor);
		expect(context.extensionDialogs).toHaveLength(1);
		expect(context.editorContainer.children).toEqual([context.editor, confirm]);
		expect(remove).not.toHaveBeenCalled();

		// The same shortcut brings the keyboard back to the open confirmation.
		expect(context.handleFocusInput(FOCUS_NEXT)).toEqual({ consume: true });
		expect(context.focused).toBe(confirm);

		context.focused?.handleInput?.("\x1b");
		await removing;
		expect(remove).not.toHaveBeenCalled();
		expect(context.extensionDialogs).toHaveLength(0);
		expect(context.focused).toBe(context.editor);
		expect(context.editorContainer.children).toEqual([context.editor]);
	});

	it("removes the worktree once the confirmation is confirmed", async () => {
		const context = createContext();
		const remove = vi.fn(async () => {});
		const { confirm, removing } = await openWorktreeRemoval(context, remove);

		expect(context.editorContainer.children).toEqual([context.editor, confirm]);
		// Leaving and returning keeps the pending removal answerable.
		context.handleFocusInput(FOCUS_PREVIOUS);
		expect(context.focused).toBe(context.editor);
		expect(remove).not.toHaveBeenCalled();
		context.handleFocusInput(FOCUS_NEXT);
		expect(context.focused).toBe(confirm);

		context.focused?.handleInput?.("\r");
		await removing;
		expect(remove).toHaveBeenCalledTimes(1);
		expect(remove).toHaveBeenCalledWith("wt-a");
		expect(context.extensionDialogs).toHaveLength(0);
		expect(context.focused).toBe(context.editor);
		expect(context.editorContainer.children).toEqual([context.editor]);
	});

	it("remounts the slot with the replacement editor while a confirmation is open", async () => {
		const context = createContext();
		const confirmed = context.showExtensionConfirm("Title", "Continue?");
		const confirm = context.extensionDialogs[0]!.component;
		context.ui.setFocus(context.editor);

		const newEditor = replacementEditor("replacement editor");
		context.setCustomEditorComponent(() => newEditor);

		expect(context.editor).toBe(newEditor);
		expect(context.editorContainer.children).toEqual([newEditor, confirm]);
		expect(context.editorContainer.children[0]).toBe(context.editor);
		expect(context.focused).toBe(newEditor);

		context.ui.setFocus(confirm);
		confirm.handleInput?.("\x1b");
		await expect(confirmed).resolves.toBe(false);
		expect(context.extensionDialogs).toHaveLength(0);
		expect(context.editorContainer.children).toEqual([newEditor]);
		expect(context.focused).toBe(newEditor);
	});

	it("keeps a non-confirm dialog slot unchanged when the editor is swapped", async () => {
		const context = createContext();
		const picking = context.showExtensionSelector("Pick", ["a", "b"]);
		const selector = context.extensionDialogs[0]!.component;
		expect(context.editorContainer.children).toEqual([selector]);

		const newEditor = replacementEditor("replacement editor two");
		context.setCustomEditorComponent(() => newEditor);

		expect(context.editorContainer.children).toEqual([selector]);
		expect(context.editor).toBe(newEditor);

		context.focused?.handleInput?.("\x1b");
		await expect(picking).resolves.toBeUndefined();
		expect(context.extensionDialogs).toHaveLength(0);
		expect(context.editorContainer.children).toEqual([newEditor]);
		expect(context.focused).toBe(newEditor);
	});
});
