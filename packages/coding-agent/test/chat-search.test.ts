import { stripTerminalSequences, visibleWidth } from "vanora/tui";
import { describe, expect, test } from "vitest";
import {
	applyChatSearchHighlights,
	type ChatSearchComponent,
	ChatSearchIndex,
	type ChatSearchSelectionMode,
	type ChatSearchState,
	collectChatSearchHighlights,
	DEFAULT_CHAT_SEARCH_STYLES,
	findChatSearchMatches,
	getChatSearchMatchKey,
	getChatSearchRevealTarget,
	resolveChatSearchSelection,
	ChatSearchComponent as SearchComponent,
	styleChatSearchText,
} from "../src/modes/interactive/chat-search.ts";

function createComponent(
	overrides: {
		onQueryChange?: (query: string) => void;
		onNavigate?: (direction: -1 | 1) => void;
		onClose?: () => void;
	} = {},
): ChatSearchComponent {
	return new SearchComponent({
		onQueryChange: overrides.onQueryChange ?? (() => {}),
		onNavigate: overrides.onNavigate ?? (() => {}),
		onClose: overrides.onClose ?? (() => {}),
		styles: DEFAULT_CHAT_SEARCH_STYLES,
	});
}

function selectionState(mode: ChatSearchSelectionMode, selectedIndex = -1, selectedKey?: string): ChatSearchState {
	return {
		query: "needle",
		matches: [],
		selectedIndex,
		...(selectedKey === undefined ? {} : { selectedKey }),
		anchorRow: 0,
		mode,
	};
}

describe("chat search matching", () => {
	test("searches normalized rendered transcript text across rows", () => {
		expect(findChatSearchMatches(["alpha QUICK", "brown fox"], "quick brown")).toEqual([
			{
				segments: [
					{ row: 0, startCol: 6, endCol: 11 },
					{ row: 1, startCol: 0, endCol: 5 },
				],
			},
		]);
	});

	test("maps normalized ASCII and Unicode search matches back to rendered columns", () => {
		expect(findChatSearchMatches(["\x1b[31mfoo  bar\x1b[0m", "A界🙂éZ"], "oo   bar\nA界🙂é")).toEqual([
			{
				segments: [
					{ row: 0, startCol: 1, endCol: 3 },
					{ row: 0, startCol: 5, endCol: 8 },
					{ row: 1, startCol: 0, endCol: 6 },
				],
			},
		]);
	});

	test("returns no matches for a blank query", () => {
		expect(findChatSearchMatches(["needle"], "   ")).toEqual([]);
	});

	test("reuses indexed transcript matches until the query or rendered lines change", () => {
		const index = new ChatSearchIndex();
		const initial = index.search(["alpha needle", "omega"], "needle");
		expect(initial.changed).toBe(true);
		expect(initial.matches).toHaveLength(1);

		const cached = index.search(["alpha needle", "omega"], "needle");
		expect(cached.changed).toBe(false);
		expect(cached.matches).toBe(initial.matches);

		const changedQuery = index.search(["alpha needle", "omega"], "omega");
		expect(changedQuery.changed).toBe(true);
		expect(changedQuery.matches).not.toBe(initial.matches);
		expect(changedQuery.matches[0]?.segments).toEqual([{ row: 1, startCol: 0, endCol: 5 }]);

		const changedLines = index.search(["alpha needle", "no match"], "omega");
		expect(changedLines.changed).toBe(true);
		expect(changedLines.matches).toEqual([]);
	});

	test("keys a match by its rendered span", () => {
		expect(getChatSearchMatchKey({ segments: [{ row: 2, startCol: 3, endCol: 5 }] })).toBe("2:3:2:5");
		expect(getChatSearchMatchKey({ segments: [] })).toBe("");
	});
});

describe("chat search selection", () => {
	const matches = [
		{ segments: [{ row: 1, startCol: 0, endCol: 6 }] },
		{ segments: [{ row: 5, startCol: 2, endCol: 8 }] },
		{ segments: [{ row: 9, startCol: 0, endCol: 6 }] },
	];

	test("starts at the first match at or after the anchor row", () => {
		const state = { ...selectionState("query"), anchorRow: 4 };
		expect(resolveChatSearchSelection(state, matches, true)).toEqual({
			selectedIndex: 1,
			selectedKey: "5:2:5:8",
			revealRow: 5,
		});
		const wrapped = { ...selectionState("query"), anchorRow: 20 };
		expect(resolveChatSearchSelection(wrapped, matches, true).selectedIndex).toBe(0);
	});

	test("moves to the next and previous match with wraparound", () => {
		expect(resolveChatSearchSelection(selectionState("next", 1), matches, false)).toMatchObject({
			selectedIndex: 2,
			revealRow: 9,
		});
		expect(resolveChatSearchSelection(selectionState("next", 2), matches, false).selectedIndex).toBe(0);
		expect(resolveChatSearchSelection(selectionState("previous", 0), matches, false).selectedIndex).toBe(2);
		expect(resolveChatSearchSelection(selectionState("previous", 2), matches, false).selectedIndex).toBe(1);
	});

	test("follows the same match when the indexed matches changed", () => {
		const state = selectionState("retain", 1, "5:2:5:8");
		expect(resolveChatSearchSelection(state, matches, true)).toMatchObject({ selectedIndex: 1 });
		const moved = [
			{ segments: [{ row: 0, startCol: 0, endCol: 6 }] },
			{ segments: [{ row: 5, startCol: 2, endCol: 8 }] },
		];
		expect(resolveChatSearchSelection(state, moved, true)).toMatchObject({ selectedIndex: 1 });
	});

	test("does not reveal a retained selection", () => {
		expect(resolveChatSearchSelection(selectionState("retain", 0), matches, false).revealRow).toBeUndefined();
	});

	test("handles an empty match list", () => {
		expect(resolveChatSearchSelection(selectionState("next", 1), [], true)).toEqual({
			selectedIndex: -1,
			selectedKey: undefined,
			revealRow: undefined,
		});
	});

	test("scrolls only when the match is outside the viewport", () => {
		expect(getChatSearchRevealTarget(4, 0, 10)).toBeUndefined();
		expect(getChatSearchRevealTarget(20, 0, 10)).toBe(20 - 3);
		expect(getChatSearchRevealTarget(2, 10, 10)).toBe(2 - 3);
		expect(getChatSearchRevealTarget(20, 0, 0)).toBeUndefined();
	});
});

describe("chat search highlights", () => {
	test("collects ranges per row and marks the selected match", () => {
		const matches = [
			{
				segments: [
					{ row: 0, startCol: 1, endCol: 4 },
					{ row: 1, startCol: 0, endCol: 2 },
				],
			},
			{ segments: [{ row: 2, startCol: 5, endCol: 9 }] },
		];
		const ranges = collectChatSearchHighlights(matches, 1, 0, 2);
		expect(ranges.get(0)).toEqual([{ startCol: 1, endCol: 4, current: false }]);
		expect(ranges.get(1)).toEqual([{ startCol: 0, endCol: 2, current: false }]);
		expect(ranges.has(2)).toBe(false);
	});

	test("applies styles to the selected and other matches", () => {
		const styles = {
			match: (text: string) => `[${text}]`,
			currentMatch: (text: string) => `{${text}}`,
			navigationButton: (text: string) => text,
		};
		const line = "needle first, needle second";
		const ranges = [
			{ startCol: 0, endCol: 6, current: true },
			{ startCol: 14, endCol: 20, current: false },
		];
		expect(applyChatSearchHighlights(line, ranges, styles)).toBe("{needle} first, [needle] second");
	});

	test("reapplies the style after escape sequences inside the match", () => {
		expect(styleChatSearchText("ne\x1b[31mdle", (text) => `[${text}]`)).toBe("[ne]\x1b[31m[dle]");
	});

	test("defaults to underline and inverse video", () => {
		expect(DEFAULT_CHAT_SEARCH_STYLES.match("x")).toBe("\x1b[4mx\x1b[24m");
		expect(DEFAULT_CHAT_SEARCH_STYLES.currentMatch("x")).toBe("\x1b[1;7mx\x1b[22;27m");
		expect(DEFAULT_CHAT_SEARCH_STYLES.navigationButton("x", true)).toBe("x");
	});
});

describe("chat search box", () => {
	test("renders a muted placeholder and right-aligned controls", () => {
		const component = createComponent();
		const rendered = component.render(48);
		const lines = rendered.map((line) => stripTerminalSequences(line));

		expect(lines).toHaveLength(3);
		expect(lines.every((line) => visibleWidth(line) === 48)).toBe(true);
		expect(lines[0]).toMatch(/^┌─+┐$/);
		expect(lines[1]).toMatch(/^│ Find in transcript +│$/);
		expect(rendered[1]).toContain("\x1b[2m");
		expect(lines[2]).toMatch(/^└─+ ↑ Shift\+Enter · ↓ Enter ─┘$/);
		const controls = lines[2] ?? "";
		expect(component.getNavigationDirectionAt(2, controls.indexOf("↑"))).toBe(-1);
		expect(component.getNavigationDirectionAt(2, controls.indexOf("Shift+Enter") + 5)).toBe(-1);
		expect(component.getNavigationDirectionAt(2, controls.indexOf("·"))).toBeUndefined();
		expect(component.getNavigationDirectionAt(2, controls.indexOf("↓"))).toBe(1);
		expect(component.getNavigationDirectionAt(2, controls.lastIndexOf("Enter") + 2)).toBe(1);

		component.handleInput("n");
		component.setResult(0, 2);
		const populatedRender = component.render(48);
		const populated = populatedRender.map((line) => stripTerminalSequences(line));
		expect(populated[1]).toContain("n");
		expect(populated[1]).toContain("1/2");
		expect(populatedRender[1]).toContain("\x1b[2m 1/2 \x1b[22m");
		expect(populated.some((line) => line.includes("Find in transcript"))).toBe(false);
	});

	test("reports no navigation buttons for box-drawing rows or columns", () => {
		const component = createComponent();
		const lines = component.render(48).map((line) => stripTerminalSequences(line));
		const controls = lines[2] ?? "";
		// Only row 2 of the box carries the buttons; a transcript box drawing row never matches.
		expect(component.getNavigationDirectionAt(0, controls.indexOf("↑"))).toBeUndefined();
		expect(component.getNavigationDirectionAt(1, controls.indexOf("↑"))).toBeUndefined();
		expect(component.getNavigationDirectionAt(2, 0)).toBeUndefined();
		expect(component.getNavigationDirectionAt(2, 2)).toBeUndefined();
	});

	test("forwards query changes", () => {
		const queries: string[] = [];
		const component = createComponent({ onQueryChange: (query) => queries.push(query) });
		component.handleInput("n");
		component.handleInput("e");
		expect(queries).toEqual(["n", "ne"]);
	});

	test("handles the navigation and close keys", () => {
		const directions: Array<-1 | 1> = [];
		let closed = 0;
		const component = createComponent({
			onNavigate: (direction) => directions.push(direction),
			onClose: () => {
				closed += 1;
			},
		});
		component.handleInput("\r");
		component.handleInput("\x1b[103;6u");
		component.handleInput("\x1b");
		expect(directions).toEqual([1, -1]);
		expect(closed).toBe(1);
	});

	test("navigates when a button is pressed and ignores other presses", () => {
		const directions: Array<-1 | 1> = [];
		const component = createComponent({ onNavigate: (direction) => directions.push(direction) });
		component.setLayoutRect({ x: 10, y: 4, width: 48, height: 3 });
		const controls = component.render(48)[2] ?? "";
		const nextColumn = stripTerminalSequences(controls).lastIndexOf("Enter") + 2;

		expect(
			component.handleMouse({
				type: "press",
				button: "left",
				x: nextColumn,
				y: 2,
				screenX: 10 + nextColumn,
				screenY: 6,
				width: 48,
				height: 3,
				shift: false,
				alt: false,
				ctrl: false,
			}),
		).toMatchObject({ handled: true, render: true });
		expect(directions).toEqual([1]);
		expect(
			component.handleMouse({
				type: "press",
				button: "left",
				x: 3,
				y: 1,
				screenX: 13,
				screenY: 5,
				width: 48,
				height: 3,
				shift: false,
				alt: false,
				ctrl: false,
			}),
		).toBeUndefined();
		expect(directions).toEqual([1]);
	});

	test("highlights a hovered button through the pointer cell", () => {
		const renders: number[] = [];
		const component = createComponent();
		component.setLayoutRect({ x: 10, y: 4, width: 48, height: 3 });
		component.render(48);
		const hovered = new SearchComponent({
			onQueryChange: () => {},
			onNavigate: () => {},
			onClose: () => {},
			styles: {
				match: (text) => text,
				currentMatch: (text) => text,
				navigationButton: (text, isHovered) => (isHovered ? `[${text}]` : text),
			},
			onHoverChange: () => renders.push(1),
		});
		hovered.setLayoutRect({ x: 10, y: 4, width: 48, height: 3 });
		const controls = stripTerminalSequences(hovered.render(48)[2] ?? "");
		const nextColumn = controls.lastIndexOf("Enter") + 2;

		hovered.setPointerCell({ x: 10 + nextColumn, y: 6 });
		expect(renders).toHaveLength(1);
		expect(stripTerminalSequences(hovered.render(48)[2] ?? "")).toContain("[↓ Enter]");

		hovered.setPointerCell(undefined);
		expect(renders).toHaveLength(2);
		expect(stripTerminalSequences(hovered.render(48)[2] ?? "")).not.toContain("[↓ Enter]");
	});
});
