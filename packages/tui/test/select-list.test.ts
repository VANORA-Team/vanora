import assert from "node:assert";
import { describe, it } from "node:test";
import { SelectList } from "../src/components/select-list.ts";
import type { TuiMouseEvent } from "../src/tui.ts";
import { stripTerminalSequences, visibleWidth } from "../src/utils.ts";

const testTheme = {
	selectedPrefix: (text: string) => text,
	selectedText: (text: string) => text,
	description: (text: string) => text,
	scrollInfo: (text: string) => text,
	noMatch: (text: string) => text,
};

const visibleIndexOf = (line: string, text: string): number => {
	const index = line.indexOf(text);
	assert.notEqual(index, -1);
	return visibleWidth(line.slice(0, index));
};

describe("SelectList", () => {
	it("normalizes multiline descriptions to single line", () => {
		const items = [
			{
				value: "test",
				label: "test",
				description: "Line one\nLine two\nLine three",
			},
		];

		const list = new SelectList(items, 5, testTheme);
		const rendered = list.render(100);

		assert.ok(rendered.length > 0);
		assert.ok(!rendered[0].includes("\n"));
		assert.ok(rendered[0].includes("Line one Line two Line three"));
	});

	for (const width of [76, 40, 24, 12]) {
		it(`wraps complete descriptions, including ANSI, CJK, and explicit newlines, at width ${width}`, () => {
			const description =
				"Select a model from the available providers without losing any details.\n\x1b[32m完整显示中文说明和所有参数\x1b[0m";
			const list = new SelectList([{ value: "model", label: "model", description }], 5, testTheme, {
				wrapDescriptions: true,
			});
			const lines = list.render(width).map(stripTerminalSequences);
			assert.ok(lines.length > 1);
			assert.ok(lines.every((line) => visibleWidth(line) <= width));
			assert.equal(
				lines.join("").replace("→ model", "").replace(/\s+/g, ""),
				stripTerminalSequences(description).replace(/\s+/g, ""),
			);
		});
	}

	it("aligns continuation rows with the description and highlights the whole selected item", () => {
		const list = new SelectList(
			[
				{
					value: "model",
					label: "model",
					description: "Choose a provider and a model, then confirm your selection.",
				},
			],
			5,
			{ ...testTheme, selectedText: (text) => `\x1b[7m${text}\x1b[0m` },
			{ minPrimaryColumnWidth: 12, maxPrimaryColumnWidth: 12, wrapDescriptions: true },
		);
		const lines = list.render(50);
		assert.ok(lines.length > 1);
		assert.ok(lines.every((line) => line.startsWith("\x1b[7m")));
		const plain = lines.map(stripTerminalSequences);
		assert.equal(plain[0].indexOf("Choose"), 14);
		assert.ok(plain.slice(1).every((line) => /^ {14}\S/.test(line)));
	});

	it("maps wrapped description rows to items and preserves the pressed item when scrolling shifts on render", () => {
		const list = new SelectList(
			Array.from({ length: 6 }, (_, index) => ({
				value: `item-${index}`,
				label: `Item ${index}`,
				description: "First line\nSecond line",
			})),
			3,
			testTheme,
			{ minPrimaryColumnWidth: 12, maxPrimaryColumnWidth: 12, wrapDescriptions: true },
		);
		const selected: string[] = [];
		list.onSelect = (item) => selected.push(item.value);
		list.setSelectedIndex(2);
		const lines = list.render(60);
		assert.equal(lines.length, 7);
		const event: TuiMouseEvent = {
			type: "press",
			button: "left",
			x: 15,
			y: 5,
			screenX: 15,
			screenY: 5,
			width: 60,
			height: lines.length,
			shift: false,
			alt: false,
			ctrl: false,
		};
		assert.equal(list.handleMouse(event)?.handled, true);
		assert.equal(list.getSelectedItem()?.value, "item-3");
		list.render(60);
		list.handleMouse({ ...event, type: "click" });
		assert.deepEqual(selected, ["item-3"]);
		assert.equal(list.handleMouse({ ...event, type: "click", y: 6 }), undefined);
		list.handleInput("\x1b[B");
		assert.equal(list.getSelectedItem()?.value, "item-4");
	});

	it("keeps descriptions aligned when the primary text is truncated", () => {
		const items = [
			{ value: "short", label: "short", description: "short description" },
			{
				value: "very-long-command-name-that-needs-truncation",
				label: "very-long-command-name-that-needs-truncation",
				description: "long description",
			},
		];

		const list = new SelectList(items, 5, testTheme);
		const rendered = list.render(80);

		assert.equal(visibleIndexOf(rendered[0], "short description"), visibleIndexOf(rendered[1], "long description"));
	});

	it("uses the configured minimum primary column width", () => {
		const items = [
			{ value: "a", label: "a", description: "first" },
			{ value: "bb", label: "bb", description: "second" },
		];

		const list = new SelectList(items, 5, testTheme, {
			minPrimaryColumnWidth: 12,
			maxPrimaryColumnWidth: 20,
		});
		const rendered = list.render(80);

		assert.equal(rendered[0].indexOf("first"), 14);
		assert.equal(rendered[1].indexOf("second"), 14);
	});

	it("uses the configured maximum primary column width", () => {
		const items = [
			{
				value: "very-long-command-name-that-needs-truncation",
				label: "very-long-command-name-that-needs-truncation",
				description: "first",
			},
			{ value: "short", label: "short", description: "second" },
		];

		const list = new SelectList(items, 5, testTheme, {
			minPrimaryColumnWidth: 12,
			maxPrimaryColumnWidth: 20,
		});
		const rendered = list.render(80);

		assert.equal(visibleIndexOf(rendered[0], "first"), 22);
		assert.equal(visibleIndexOf(rendered[1], "second"), 22);
	});

	it("allows overriding primary truncation while preserving description alignment", () => {
		const items = [
			{
				value: "very-long-command-name-that-needs-truncation",
				label: "very-long-command-name-that-needs-truncation",
				description: "first",
			},
			{ value: "short", label: "short", description: "second" },
		];

		const list = new SelectList(items, 5, testTheme, {
			minPrimaryColumnWidth: 12,
			maxPrimaryColumnWidth: 12,
			truncatePrimary: ({ text, maxWidth }) => {
				if (text.length <= maxWidth) {
					return text;
				}

				return `${text.slice(0, Math.max(0, maxWidth - 1))}…`;
			},
		});
		const rendered = list.render(80);

		assert.ok(rendered[0].includes("…"));
		assert.equal(visibleIndexOf(rendered[0], "first"), visibleIndexOf(rendered[1], "second"));
	});
});
