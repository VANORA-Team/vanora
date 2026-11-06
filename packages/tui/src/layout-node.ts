import type { Component } from "./tui.ts";

export const LAYOUT_NODE = Symbol.for("@vanora/tui/layout-node");

export interface LayoutViewport {
	width: number;
	height: number;
}

export interface StackLayoutEntry {
	component: Component;
	basis?: number | "auto";
	grow?: number;
	shrink?: number;
	minSize?: number;
	maxSize?: number;
	visible?: (viewport: LayoutViewport) => boolean;
}

export interface StackLayoutNode {
	type: "vstack" | "hstack";
	entries: readonly StackLayoutEntry[];
	gap: number;
	align: "stretch" | "start" | "center" | "end";
}

interface ScrollLayoutState {
	readonly scrollTop: number;
	readonly overscroll: "chain" | "contain";
	readonly viewportHeight: number;
	getContentWidth(width: number): number;
	updateLayout(contentHeight: number, viewportHeight: number, requestRender: () => void): void;
	/** The document gained rows above every row it reported before. */
	contentInsertedAbove(rows: number): void;
}

export interface ScrollLayoutNode {
	type: "scroll";
	component: Component;
	state: ScrollLayoutState;
}

export interface FrameEdges {
	top: boolean;
	right: boolean;
	bottom: boolean;
	left: boolean;
}

export interface FrameLayoutNode {
	type: "frame";
	component: Component;
	title?: string;
	edges: Readonly<FrameEdges>;
	borderStyle?: (text: string) => string;
}

export type LayoutNode = StackLayoutNode | ScrollLayoutNode | FrameLayoutNode;

interface LayoutComponent extends Component {
	[LAYOUT_NODE](): LayoutNode;
}

export function getLayoutNode(component: Component): LayoutNode | undefined {
	const candidate = component as Partial<LayoutComponent>;
	return typeof candidate[LAYOUT_NODE] === "function" ? candidate[LAYOUT_NODE]() : undefined;
}
