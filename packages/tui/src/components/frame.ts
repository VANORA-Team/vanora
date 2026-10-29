import { type FrameEdges, type FrameLayoutNode, LAYOUT_NODE } from "../layout-node.ts";
import {
	type Component,
	Container,
	dispatchMouseEvent,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
} from "../tui.ts";
import { truncateToWidth, visibleWidth } from "../utils.ts";

export interface FrameOptions {
	title?: string;
	edges?: Partial<FrameEdges>;
	borderStyle?: (text: string) => string;
}

/** Border cells reserved inside the allocated rectangle, including very small viewports. */
export function getFrameInsets(edges: Readonly<FrameEdges>, width: number, height: number) {
	const left = edges.left && width > 0 ? 1 : 0;
	const right = edges.right && width > left ? 1 : 0;
	const top = edges.top && height > 0 ? 1 : 0;
	const bottom = edges.bottom && height > top ? 1 : 0;
	return { left, right, top, bottom };
}

/** The horizontal border row, with a cell-width-aware title on the top edge. */
export function renderFrameEdge(node: FrameLayoutNode, width: number, top: boolean): string {
	if (width <= 0) return "";
	const left = node.edges.left ? (top ? "┌" : "└") : "";
	const right = node.edges.right && width > left.length ? (top ? "┐" : "┘") : "";
	const inner = Math.max(0, width - left.length - right.length);
	const title = top && node.title ? truncateToWidth(` ${node.title} `, inner, "…") : "";
	const line = `${left}${title}${"─".repeat(Math.max(0, inner - visibleWidth(title)))}${right}`;
	return node.borderStyle?.(line) ?? line;
}

/** A bordered layout container. Fullscreen layout stretches its edges without flattening scroll views. */
export class Frame extends Container {
	private readonly content: Component;
	private readonly options: FrameOptions;

	constructor(content: Component, options: FrameOptions = {}) {
		super();
		this.content = content;
		this.options = options;
		this.addChild(content);
	}

	[LAYOUT_NODE](): FrameLayoutNode {
		return {
			type: "frame",
			component: this.content,
			title: this.options.title,
			edges: { top: true, right: true, bottom: true, left: true, ...this.options.edges },
			borderStyle: this.options.borderStyle,
		};
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		const insets = getFrameInsets(this[LAYOUT_NODE]().edges, event.width, event.height);
		const width = event.width - insets.left - insets.right;
		const height = event.height - insets.top - insets.bottom;
		const x = event.x - insets.left;
		const y = event.y - insets.top;
		if (x < 0 || y < 0 || x >= width || y >= height) return undefined;
		return dispatchMouseEvent(this.content, { ...event, x, y, width, height });
	}

	override render(width: number): string[] {
		const safeWidth = Math.max(1, Math.floor(width));
		const node = this[LAYOUT_NODE]();
		const insets = getFrameInsets(node.edges, safeWidth, Number.MAX_SAFE_INTEGER);
		const inner = safeWidth - insets.left - insets.right;
		const content = inner > 0 ? this.content.render(inner) : [];
		const vertical = node.borderStyle?.("│") ?? "│";
		return [
			...(insets.top ? [renderFrameEdge(node, safeWidth, true)] : []),
			...content.map((line) => {
				const text = truncateToWidth(line, inner, "");
				return `${insets.left ? vertical : ""}${text}${" ".repeat(Math.max(0, inner - visibleWidth(text)))}${insets.right ? vertical : ""}`;
			}),
			...(insets.bottom ? [renderFrameEdge(node, safeWidth, false)] : []),
		];
	}
}
