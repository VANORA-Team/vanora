/** Regions that can own keyboard focus in the interactive fullscreen workspace. */
export type InteractiveFocusArea = "input" | "panel" | "conversation";

export interface FocusAvailability {
	panel: boolean;
	conversation: boolean;
}

/** Focus wraps input -> panel -> conversation -> input; unavailable regions are skipped. */
const FOCUS_ORDER: readonly InteractiveFocusArea[] = ["input", "panel", "conversation"];

export function isFocusAreaAvailable(area: InteractiveFocusArea, availability: FocusAvailability): boolean {
	if (area === "input") return true;
	if (area === "panel") return availability.panel;
	return availability.conversation;
}

/**
 * Return the next focusable region in the requested direction. A region that is currently
 * unavailable (for example a hidden panel) never receives focus, and the editor remains the
 * fallback when nothing else is available.
 */
export function cycleFocusArea(
	current: InteractiveFocusArea,
	direction: 1 | -1,
	availability: FocusAvailability,
): InteractiveFocusArea {
	const start = FOCUS_ORDER.indexOf(current);
	for (let step = 1; step <= FOCUS_ORDER.length; step++) {
		const index = (start + direction * step + FOCUS_ORDER.length * 2) % FOCUS_ORDER.length;
		const candidate = FOCUS_ORDER[index]!;
		if (isFocusAreaAvailable(candidate, availability)) return candidate;
	}
	return "input";
}

/** Escape always returns to the editor, regardless of which region currently has focus. */
export function escapeFocusArea(): InteractiveFocusArea {
	return "input";
}
