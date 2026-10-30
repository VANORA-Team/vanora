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
	borderStyle?: (text: string) => string;
}

const ALL_EDGES: Readonly<FrameEdges> = { top: true, right: true, bottom: true, left: true };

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
	private frameCache?: { width: number; content: readonly string[]; lines: string[] };

	constructor(content: Component, options: FrameOptions = {}) {
		super();
		this.content = content;
		this.options = options;
		this.addChild(content);
	}

	override invalidate(): void {
		super.invalidate();
		this.frameCache = undefined;
	}

	[LAYOUT_NODE](): FrameLayoutNode {
		return {
			type: "frame",
			component: this.content,
			title: this.options.title,
			edges: ALL_EDGES,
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
		const cache = this.frameCache;
		if (cache?.width === safeWidth && cache.content === content) return cache.lines;

		const vertical = node.borderStyle?.("│") ?? "│";
		const left = insets.left ? vertical : "";
		const right = insets.right ? vertical : "";
		const reuse = cache?.width === safeWidth ? cache : undefined;
		const paint = (line: string): string => {
			const measured = visibleWidth(line);
			const fits = measured <= inner;
			const text = fits ? line : truncateToWidth(line, inner, "");
			const padding = Math.max(0, inner - (fits ? measured : visibleWidth(text)));
			return `${left}${text}${padding > 0 ? " ".repeat(padding) : ""}${right}`;
		};

		const lines: string[] = [];
		const edgeOffset = insets.top ? 1 : 0;
		if (insets.top) lines.push(renderFrameEdge(node, safeWidth, true));
		for (let index = 0; index < content.length; index++) {
			const source = content[index]!;
			lines.push(reuse?.content[index] === source ? reuse.lines[index + edgeOffset]! : paint(source));
		}
		if (insets.bottom) lines.push(renderFrameEdge(node, safeWidth, false));
		this.frameCache = { width: safeWidth, content, lines };
		return lines;
	}
}
