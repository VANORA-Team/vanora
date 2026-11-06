import { getFrameInsets, renderFrameEdge } from "./components/frame.ts";
import type { ScrollView } from "./components/scroll-view.ts";
import { allocateStackSizes, visibleStackEntries } from "./components/stack.ts";
import { type FrameLayoutNode, getLayoutNode } from "./layout-node.ts";
import { cropKittyImageLine, getKittyImageMetadata, getMaxKittyImageRows, isImageLine } from "./terminal-image.ts";
import {
	type Component,
	type ComponentRect,
	CURSOR_MARKER,
	compositeTuiLine,
	isVirtualDocument,
	type VirtualDocument,
} from "./tui.ts";
import {
	extractAnsiCode,
	getActiveBackgroundAnsi,
	getGraphemeCellRange,
	sliceByColumn,
	visibleWidth,
} from "./utils.ts";

const OSC133_ZONE_PREFIX = /^(?:\x1b\]133;[ABC](?:\x07|\x1b\\))+/;

export type LayoutRect = ComponentRect;

export interface LayoutBox {
	component: Component;
	rect: LayoutRect;
	clip: LayoutRect;
	children: LayoutBox[];
	parent?: LayoutBox;
	lines?: readonly string[];
	lineOffset?: number;
	scrollView?: ScrollView;
	scrollContentLines?: readonly string[];
	/** Scroll content that renders a line range instead of everything. */
	scrollVirtual?: VirtualDocument;
	/** Box whose content is rendered on demand by `virtualDocument`. */
	virtualDocument?: VirtualDocument;
	frame?: FrameLayoutNode;
	layer: number;
}

export interface LayoutFrame {
	root: LayoutBox;
	width: number;
	height: number;
	lines: string[];
	/** First scroll view the layout painted, i.e. the one viewport keys and search operate on. */
	scrollView?: ScrollView;
}

export interface ScrollbarGeometry {
	column: number;
	trackTop: number;
	trackHeight: number;
	thumbTop: number;
	thumbHeight: number;
	maxScrollTop: number;
}

interface LayoutContext {
	viewport: { width: number; height: number };
	renderCache: Map<Component, Map<number, string[]>>;
	requestRender: () => void;
	scrollView: ScrollView | undefined;
}

function intersect(a: LayoutRect, b: LayoutRect): LayoutRect {
	const x = Math.max(a.x, b.x);
	const y = Math.max(a.y, b.y);
	const right = Math.min(a.x + a.width, b.x + b.width);
	const bottom = Math.min(a.y + a.height, b.y + b.height);
	return { x, y, width: Math.max(0, right - x), height: Math.max(0, bottom - y) };
}

function renderCached(context: LayoutContext, component: Component, width: number): string[] {
	const safeWidth = Math.max(1, Math.floor(width));
	let widths = context.renderCache.get(component);
	if (!widths) {
		widths = new Map<number, string[]>();
		context.renderCache.set(component, widths);
	}
	let lines = widths.get(safeWidth);
	if (!lines) {
		lines = component.render(safeWidth);
		widths.set(safeWidth, lines);
	}
	return lines;
}

function measureHeight(context: LayoutContext, component: Component, width: number): number {
	return renderCached(context, component, width).length;
}

function measureWidth(context: LayoutContext, component: Component, width: number): number {
	return renderCached(context, component, width).reduce((max, line) => Math.max(max, visibleWidth(line)), 0);
}

function withParent(box: LayoutBox, parent: LayoutBox): LayoutBox {
	box.parent = parent;
	return box;
}

function translateBox(box: LayoutBox, deltaY: number): void {
	box.rect.y += deltaY;
	for (const child of box.children) translateBox(child, deltaY);
}

function updateClips(box: LayoutBox, parentClip: LayoutRect): void {
	box.clip = intersect(parentClip, box.rect);
	let childClip = box.clip;
	if (box.frame) {
		const insets = getFrameInsets(box.frame.edges, box.rect.width, box.rect.height);
		childClip = intersect(childClip, {
			x: box.rect.x + insets.left,
			y: box.rect.y + insets.top,
			width: box.rect.width - insets.left - insets.right,
			height: box.rect.height - insets.top - insets.bottom,
		});
	}
	for (const child of box.children) updateClips(child, childClip);
}

function layoutComponent(
	context: LayoutContext,
	component: Component,
	x: number,
	y: number,
	width: number,
	height: number | undefined,
	clip: LayoutRect,
): LayoutBox {
	const safeWidth = Math.max(1, Math.floor(width));
	const node = getLayoutNode(component);
	if (!node) {
		const lines = renderCached(context, component, safeWidth);
		const allocatedHeight = height === undefined ? lines.length : Math.max(0, Math.floor(height));
		let lineOffset = 0;
		if (lines.length > allocatedHeight && allocatedHeight > 0) {
			const cursorLine = lines.findIndex((line) => line.includes(CURSOR_MARKER));
			if (cursorLine >= allocatedHeight) lineOffset = cursorLine - allocatedHeight + 1;
		}
		return {
			component,
			rect: { x, y, width: safeWidth, height: allocatedHeight },
			clip: intersect(clip, { x, y, width: safeWidth, height: allocatedHeight }),
			children: [],
			lines,
			lineOffset,
			layer: 0,
		};
	}

	if (node.type === "frame") {
		const insets = getFrameInsets(node.edges, safeWidth, height ?? Number.MAX_SAFE_INTEGER);
		const contentWidth = safeWidth - insets.left - insets.right;
		const contentHeight = height === undefined ? undefined : Math.max(0, height - insets.top - insets.bottom);
		const contentClip = intersect(clip, {
			x: x + insets.left,
			y: y + insets.top,
			width: contentWidth,
			height: contentHeight ?? clip.height,
		});
		const child =
			contentWidth > 0 && contentHeight !== 0
				? layoutComponent(
						context,
						node.component,
						x + insets.left,
						y + insets.top,
						contentWidth,
						contentHeight,
						contentClip,
					)
				: undefined;
		const rect = {
			x,
			y,
			width: safeWidth,
			height: height ?? (child?.rect.height ?? 0) + insets.top + insets.bottom,
		};
		const box: LayoutBox = {
			component,
			rect,
			clip: intersect(clip, rect),
			children: child ? [child] : [],
			frame: node,
			layer: 0,
		};
		if (child) child.parent = box;
		return box;
	}

	if (node.type === "scroll") {
		const previousScrollTop = node.state.scrollTop;
		const contentWidth = node.state.getContentWidth(safeWidth);
		const scrollView = node.state as ScrollView;
		if (isVirtualDocument(node.component)) {
			// The document reports its height and renders only the painted rows, so a long
			// transcript costs the same per frame as a short one.
			const contentHeight = node.component.measureLines(contentWidth);
			const progress = node.component.takeMeasureProgress?.();
			// Rows measured above the view keep it on the rows it showed; a document that is still
			// measuring gets another frame.
			if (progress && progress.insertedAbove > 0) node.state.contentInsertedAbove(progress.insertedAbove);
			if (progress?.pending) context.requestRender();
			const viewportHeight = height === undefined ? contentHeight : Math.max(0, Math.floor(height));
			node.state.updateLayout(contentHeight, viewportHeight, context.requestRender);
			const rect = { x, y, width: safeWidth, height: viewportHeight };
			const childClip = intersect(clip, rect);
			const childBox: LayoutBox = {
				component: node.component,
				rect: { x, y: y - node.state.scrollTop, width: contentWidth, height: contentHeight },
				clip: childClip,
				children: [],
				virtualDocument: node.component,
				layer: 0,
			};
			const box: LayoutBox = {
				component,
				rect,
				clip: childClip,
				children: [childBox],
				scrollView,
				scrollVirtual: node.component,
				layer: 0,
			};
			childBox.parent = box;
			updateClips(childBox, childClip);
			if (!context.scrollView) context.scrollView = scrollView;
			return box;
		}
		const childBox = layoutComponent(
			context,
			node.component,
			x,
			y - previousScrollTop,
			contentWidth,
			undefined,
			clip,
		);
		const contentHeight = childBox.rect.height;
		const viewportHeight = height === undefined ? contentHeight : Math.max(0, Math.floor(height));
		node.state.updateLayout(contentHeight, viewportHeight, context.requestRender);
		translateBox(childBox, previousScrollTop - node.state.scrollTop);
		if (!context.scrollView) context.scrollView = scrollView;
		const rect = { x, y, width: safeWidth, height: viewportHeight };
		const childClip = intersect(clip, rect);
		const box: LayoutBox = {
			component,
			rect,
			clip: childClip,
			children: [childBox],
			scrollView,
			scrollContentLines: renderCached(context, node.component, contentWidth),
			layer: 0,
		};
		childBox.parent = box;
		updateClips(childBox, childClip);
		return box;
	}

	const entries = visibleStackEntries(node.entries, context.viewport);
	const gapTotal = Math.max(0, entries.length - 1) * node.gap;
	if (node.type === "vstack") {
		const intrinsicHeights = entries.map((entry) =>
			typeof entry.basis === "number" ? entry.basis : measureHeight(context, entry.component, safeWidth),
		);
		const sizes = allocateStackSizes(entries, intrinsicHeights, height, node.gap);
		const naturalHeight = sizes.reduce((sum, size) => sum + size, 0) + gapTotal;
		const allocatedHeight = height === undefined ? naturalHeight : Math.max(0, Math.floor(height));
		const rect = { x, y, width: safeWidth, height: allocatedHeight };
		const box: LayoutBox = {
			component,
			rect,
			clip: intersect(clip, rect),
			children: [],
			layer: 0,
		};
		let childY = y;
		for (let index = 0; index < entries.length; index++) {
			box.children.push(
				withParent(
					layoutComponent(context, entries[index]!.component, x, childY, safeWidth, sizes[index]!, box.clip),
					box,
				),
			);
			childY += sizes[index]! + node.gap;
		}
		return box;
	}

	const intrinsicWidths = entries.map((entry) =>
		typeof entry.basis === "number" ? entry.basis : measureWidth(context, entry.component, safeWidth),
	);
	const widths = allocateStackSizes(entries, intrinsicWidths, safeWidth, node.gap);
	// A stretched row with a fixed height gives every child that height, so no child is rendered just
	// to measure it. A rendered transcript would otherwise lose its on-demand painting.
	const intrinsicHeights =
		height !== undefined && node.align === "stretch"
			? undefined
			: entries.map((entry, index) => measureHeight(context, entry.component, Math.max(1, widths[index]!)));
	const allocatedHeight =
		height === undefined
			? (intrinsicHeights ?? []).reduce((max, childHeight) => Math.max(max, childHeight), 0)
			: Math.max(0, height);
	const rect = { x, y, width: safeWidth, height: allocatedHeight };
	const box: LayoutBox = {
		component,
		rect,
		clip: intersect(clip, rect),
		children: [],
		layer: 0,
	};
	let childX = x;
	for (let index = 0; index < entries.length; index++) {
		const childHeight =
			intrinsicHeights === undefined || node.align === "stretch"
				? allocatedHeight
				: Math.min(allocatedHeight, intrinsicHeights[index]!);
		let childY = y;
		if (node.align === "center") childY += Math.floor((allocatedHeight - childHeight) / 2);
		else if (node.align === "end") childY += allocatedHeight - childHeight;
		const childWidth = widths[index]!;
		if (childWidth === 0) {
			box.children.push({
				component: entries[index]!.component,
				rect: { x: childX, y: childY, width: 0, height: childHeight },
				clip: { x: childX, y: childY, width: 0, height: 0 },
				children: [],
				parent: box,
				layer: 0,
			});
		} else {
			box.children.push(
				withParent(
					layoutComponent(context, entries[index]!.component, childX, childY, childWidth, childHeight, box.clip),
					box,
				),
			);
		}
		childX += childWidth + node.gap;
	}
	return box;
}

function replaceScrollbarCell(
	line: string,
	column: number,
	totalWidth: number,
	replacement: string,
	preserveTargetBackground: boolean,
): string {
	if (isImageLine(line)) return line;

	const graphemeRange = getGraphemeCellRange(line, column);
	const start = graphemeRange?.start ?? column;
	const end = graphemeRange?.end ?? column + 1;
	const before = sliceByColumn(line, 0, start, true);
	const target = sliceByColumn(line, start, end - start, true);
	const after = sliceByColumn(line, end, Math.max(0, totalWidth - end), true);

	let targetPrefix = "";
	let targetIndex = 0;
	while (targetIndex < target.length) {
		const ansi = extractAnsiCode(target, targetIndex);
		if (!ansi) break;
		targetPrefix += ansi.code;
		targetIndex += ansi.length;
	}
	const beforePadding = " ".repeat(Math.max(0, start - visibleWidth(before)));
	const cellPaddingBefore = " ".repeat(Math.max(0, column - start));
	const cellPaddingAfter = " ".repeat(Math.max(0, end - column - 1));
	const targetStyle = `\x1b[0m\x1b]8;;\x07${preserveTargetBackground ? getActiveBackgroundAnsi(targetPrefix) : ""}`;
	// The scrollbar occupies the last cell of the view. The source line may put its reset after
	// that cell, which sliceByColumn cannot carry into `after`; close the preserved background here
	// so it cannot bleed into the adjacent pane or frame border.
	const reset = "\x1b[0m\x1b]8;;\x07";
	return `${before}${beforePadding}${targetStyle}${cellPaddingBefore}${replacement}${cellPaddingAfter}${reset}${after}`;
}

export function getScrollbarGeometry(box: LayoutBox, includeHiddenAuto = false): ScrollbarGeometry | undefined {
	if (!box.scrollView || box.rect.width <= 0 || box.rect.height <= 0) return undefined;

	const contentHeight = box.children[0]?.rect.height ?? box.scrollContentLines?.length ?? 0;
	const trackHeight = box.rect.height;
	const canRevealHiddenAuto = includeHiddenAuto && box.scrollView.scrollbar === "auto" && contentHeight > trackHeight;
	if (!box.scrollView.isScrollbarVisible && !canRevealHiddenAuto) return undefined;

	const minThumbHeight = Math.min(2, trackHeight);
	const thumbHeight = Math.max(
		minThumbHeight,
		Math.min(trackHeight, Math.round((trackHeight * trackHeight) / contentHeight)),
	);
	const maxScrollTop = Math.max(0, contentHeight - trackHeight);
	const maxThumbTop = trackHeight - thumbHeight;
	const thumbOffset = maxScrollTop === 0 ? 0 : Math.round((box.scrollView.scrollTop / maxScrollTop) * maxThumbTop);
	const column = box.rect.x + box.rect.width - 1;
	if (column < box.clip.x || column >= box.clip.x + box.clip.width) return undefined;

	return {
		column,
		trackTop: box.rect.y,
		trackHeight,
		thumbTop: box.rect.y + thumbOffset,
		thumbHeight,
		maxScrollTop,
	};
}

function paintScrollbar(box: LayoutBox, screen: string[], totalWidth: number): void {
	const geometry = getScrollbarGeometry(box);
	if (!geometry || !box.scrollView) return;

	for (let offset = 0; offset < geometry.trackHeight; offset++) {
		const row = geometry.trackTop + offset;
		if (row < box.clip.y || row >= box.clip.y + box.clip.height || row < 0 || row >= screen.length) continue;
		const isThumb = row >= geometry.thumbTop && row < geometry.thumbTop + geometry.thumbHeight;
		const replacement = isThumb
			? box.scrollView.scrollbarThumbStyle(box.scrollView.isScrollbarActive ? "█" : "┃")
			: box.scrollView.scrollbarTrackStyle("│");
		screen[row] = replaceScrollbarCell(
			screen[row] ?? "",
			geometry.column,
			totalWidth,
			replacement,
			box.scrollView.scrollbar !== "always",
		);
	}
}

function paintSourceRow(box: LayoutBox, row: number, sourceLine: string, screen: string[], totalWidth: number): void {
	let line = sourceLine.replace(OSC133_ZONE_PREFIX, "");
	const imageMetadata = getKittyImageMetadata(line);
	if (imageMetadata) {
		const clipBottom = Math.min(screen.length, box.clip.y + box.clip.height);
		const visibleRows = Math.min(imageMetadata.rows, clipBottom - row);
		if (visibleRows < imageMetadata.rows) line = cropKittyImageLine(line, 0, visibleRows);
	}
	// Fast path: a full-width box painting onto an untouched row can use the
	// source line reference directly. Compositing here would rebuild the row
	// string through ANSI/grapheme segmentation every frame; padding is
	// unnecessary because rows are written with erase-line and the final
	// width clamp still truncates over-wide lines.
	if (box.rect.x === 0 && box.rect.width >= totalWidth && (isImageLine(line) || !screen[row])) {
		screen[row] = line;
	} else if (!screen[row] && box.rect.x >= 0 && box.rect.x + box.rect.width <= totalWidth) {
		// Untouched row: pad around the box instead of compositing cell by cell. The
		// padding keeps the row at the full width, so the terminal erase-line contract
		// still holds when the source line is shorter than the box.
		const lineWidth = visibleWidth(line);
		screen[row] =
			lineWidth > box.rect.width
				? compositeTuiLine("", line, box.rect.x, box.rect.width, totalWidth)
				: " ".repeat(box.rect.x) + line + " ".repeat(totalWidth - box.rect.x - lineWidth);
	} else {
		screen[row] = compositeTuiLine(screen[row] ?? "", line, box.rect.x, box.rect.width, totalWidth);
	}
}

function paintBox(box: LayoutBox, screen: string[], totalWidth: number): void {
	// Components that hit-test the pointer, e.g. a scrollbar, learn their rectangle before painting.
	box.component.setLayoutRect?.(box.rect);
	if (box.virtualDocument) {
		const firstRow = Math.max(box.rect.y, box.clip.y, 0);
		const lastRow = Math.min(box.rect.y + box.rect.height, box.clip.y + box.clip.height, screen.length);
		if (lastRow > firstRow) {
			const start = firstRow - box.rect.y;
			const lines = box.virtualDocument.renderLines(box.rect.width, start, start + (lastRow - firstRow));
			for (let row = firstRow; row < lastRow; row++) {
				const sourceLine = lines[row - firstRow];
				if (sourceLine !== undefined) paintSourceRow(box, row, sourceLine, screen, totalWidth);
			}
		}
	} else if (box.lines) {
		const offset = box.lineOffset ?? 0;
		const firstRow = Math.max(box.rect.y, box.clip.y, 0);
		const lastRow = Math.min(box.rect.y + box.rect.height, box.clip.y + box.clip.height, screen.length);
		for (let row = firstRow; row < lastRow; row++) {
			const sourceLine = box.lines[offset + row - box.rect.y];
			if (sourceLine === undefined) continue;
			paintSourceRow(box, row, sourceLine, screen, totalWidth);
		}
	}
	for (const child of box.children) paintBox(child, screen, totalWidth);

	if (
		box.scrollView &&
		(box.scrollContentLines || box.scrollVirtual) &&
		box.scrollView.scrollTop > 0 &&
		box.rect.height > 0
	) {
		// Find the nearest image line above the viewport. Placeholder rows below an
		// image line may contain padding, borders, or side-by-side text, so the search
		// is bounded by the tallest registered image instead of by row content.
		const scrollTop = box.scrollView.scrollTop;
		const minRow = Math.max(0, scrollTop - getMaxKittyImageRows());
		const windowStart = box.scrollContentLines ? 0 : minRow;
		const windowLines =
			box.scrollContentLines ?? box.scrollVirtual!.renderLines(box.children[0]!.rect.width, minRow, scrollTop);
		for (let imageRow = scrollTop - 1; imageRow >= minRow; imageRow--) {
			const imageLine = windowLines[imageRow - windowStart] ?? "";
			if (!isImageLine(imageLine)) continue;
			const metadata = getKittyImageMetadata(imageLine);
			if (!metadata) continue;
			const hiddenRows = scrollTop - imageRow;
			if (hiddenRows < metadata.rows) {
				const visibleRows = Math.min(box.rect.height, metadata.rows - hiddenRows);
				const cropped = cropKittyImageLine(imageLine, hiddenRows, visibleRows);
				if (box.rect.x === 0 && box.rect.width >= totalWidth) screen[box.rect.y] = cropped;
			}
			break;
		}
	}

	paintScrollbar(box, screen, totalWidth);

	if (box.frame) {
		const { rect, clip, frame } = box;
		const insets = getFrameInsets(frame.edges, rect.width, rect.height);
		const paint = (text: string, x: number, y: number): void => {
			if (y < clip.y || y >= clip.y + clip.height || y < 0 || y >= screen.length) return;
			const start = Math.max(x, clip.x);
			const end = Math.min(x + visibleWidth(text), clip.x + clip.width);
			if (end <= start) return;
			screen[y] = compositeTuiLine(
				screen[y] ?? "",
				sliceByColumn(text, start - x, end - start, true),
				start,
				end - start,
				totalWidth,
			);
		};
		if (insets.top) paint(renderFrameEdge(frame, rect.width, true), rect.x, rect.y);
		if (insets.bottom) paint(renderFrameEdge(frame, rect.width, false), rect.x, rect.y + rect.height - 1);
		const vertical = frame.borderStyle?.("│") ?? "│";
		const innerWidth = Math.max(0, rect.width - insets.left - insets.right);
		// Fully visible frame: splice the borders into the painted row with two slices instead of
		// compositing each border cell separately, which rescans the row per cell.
		const splice =
			rect.x >= clip.x &&
			rect.x + rect.width <= clip.x + clip.width &&
			rect.x >= 0 &&
			rect.x + rect.width <= totalWidth;
		for (
			let y = Math.max(rect.y + insets.top, clip.y);
			y < Math.min(rect.y + rect.height - insets.bottom, clip.y + clip.height);
			y++
		) {
			if (splice) {
				const row = screen[y] ?? "";
				const before = rect.x > 0 ? sliceByColumn(row, 0, rect.x, true) : "";
				const inner = innerWidth > 0 ? sliceByColumn(row, rect.x + insets.left, innerWidth, true) : "";
				const afterStart = rect.x + rect.width;
				const after = afterStart < totalWidth ? sliceByColumn(row, afterStart, totalWidth - afterStart, true) : "";
				// Rows the content did not touch come back empty from the slicer; pad them so the
				// borders keep their columns.
				const beforePadded = before + " ".repeat(Math.max(0, rect.x - visibleWidth(before)));
				const innerPadded = inner + " ".repeat(Math.max(0, innerWidth - visibleWidth(inner)));
				const afterPadded = after + " ".repeat(Math.max(0, totalWidth - afterStart - visibleWidth(after)));
				screen[y] =
					`${beforePadded}${insets.left ? vertical : ""}${innerPadded}${insets.right ? vertical : ""}${afterPadded}`;
			} else {
				if (insets.left) paint(vertical, rect.x, y);
				if (insets.right) paint(vertical, rect.x + rect.width - 1, y);
			}
		}
	}
	if (box.component.decorateLayoutLines && box.rect.width > 0 && box.rect.height > 0) {
		const lines: string[] = [];
		for (let offset = 0; offset < box.rect.height; offset++) {
			const row = box.rect.y + offset;
			const start = Math.max(0, box.rect.x, box.clip.x);
			const end = Math.min(totalWidth, box.rect.x + box.rect.width, box.clip.x + box.clip.width);
			if (
				row < 0 ||
				row >= screen.length ||
				row < box.clip.y ||
				row >= box.clip.y + box.clip.height ||
				end <= start
			) {
				lines.push("");
				continue;
			}
			lines.push(" ".repeat(start - box.rect.x) + sliceByColumn(screen[row] ?? "", start, end - start, true));
		}
		const decorated = box.component.decorateLayoutLines(lines, box.rect.width);
		if (decorated !== lines) {
			for (let offset = 0; offset < box.rect.height; offset++) {
				if (decorated[offset] === lines[offset]) continue;
				const row = box.rect.y + offset;
				if (row < 0 || row >= screen.length || row < box.clip.y || row >= box.clip.y + box.clip.height) continue;
				const start = Math.max(box.rect.x, box.clip.x);
				const end = Math.min(box.rect.x + box.rect.width, box.clip.x + box.clip.width);
				if (end <= start) continue;
				const line = sliceByColumn(decorated[offset] ?? "", start - box.rect.x, end - start, true);
				screen[row] = compositeTuiLine(screen[row] ?? "", line, start, end - start, totalWidth);
			}
		}
	}
}

export function renderLayoutFrame(
	root: Component,
	width: number,
	height: number,
	requestRender: () => void,
): LayoutFrame {
	const safeWidth = Math.max(1, Math.floor(width));
	const safeHeight = Math.max(1, Math.floor(height));
	const context: LayoutContext = {
		viewport: { width: safeWidth, height: safeHeight },
		renderCache: new Map(),
		requestRender,
		scrollView: undefined,
	};
	const rootBox = layoutComponent(context, root, 0, 0, safeWidth, safeHeight, {
		x: 0,
		y: 0,
		width: safeWidth,
		height: safeHeight,
	});
	const lines = Array.from({ length: safeHeight }, () => "");
	paintBox(rootBox, lines, safeWidth);
	return {
		root: rootBox,
		width: safeWidth,
		height: safeHeight,
		lines,
		...(context.scrollView === undefined ? {} : { scrollView: context.scrollView }),
	};
}

function containsPoint(rect: LayoutRect, x: number, y: number): boolean {
	return x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height;
}

/** Return the visual hit path from the deepest component to the layout root. */
export function getLayoutBoxesAt(frame: LayoutFrame, x: number, y: number): LayoutBox[] {
	const result: Array<{ box: LayoutBox; depth: number }> = [];
	const visit = (box: LayoutBox, depth: number): void => {
		if (!containsPoint(box.clip, x, y)) return;
		result.push({ box, depth });
		for (const child of box.children) visit(child, depth + 1);
	};
	visit(frame.root, 0);
	result.sort((a, b) => b.box.layer - a.box.layer || b.depth - a.depth);
	return result.map(({ box }) => box);
}

export function getScrollViewBox(frame: LayoutFrame, scrollView: ScrollView): LayoutBox | undefined {
	const visit = (box: LayoutBox): LayoutBox | undefined => {
		if (box.scrollView === scrollView) return box;
		for (const child of box.children) {
			const match = visit(child);
			if (match) return match;
		}
		return undefined;
	};
	return visit(frame.root);
}

export function getScrollViewsAt(frame: LayoutFrame, x: number, y: number): ScrollView[] {
	const result: Array<{ scrollView: ScrollView; depth: number }> = [];
	const visit = (box: LayoutBox, depth: number): void => {
		if (!containsPoint(box.clip, x, y)) return;
		if (box.scrollView && containsPoint(box.rect, x, y)) result.push({ scrollView: box.scrollView, depth });
		for (const child of box.children) visit(child, depth + 1);
	};
	visit(frame.root, 0);
	result.sort((a, b) => b.depth - a.depth);
	return result.map((entry) => entry.scrollView);
}
