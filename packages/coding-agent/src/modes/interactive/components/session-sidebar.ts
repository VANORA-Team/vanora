import {
	type Component,
	type Focusable,
	getKeybindings,
	type TuiMouseEvent,
	type TuiMouseEventResult,
	truncateToWidth,
	visibleWidth,
} from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import type { SessionInfo, SessionListProgress } from "../../../core/session-manager.ts";
import { canonicalizePath } from "../../../utils/paths.ts";
import { theme } from "../theme/theme.ts";

type SessionsLoader = (onProgress?: SessionListProgress, signal?: AbortSignal) => Promise<SessionInfo[]>;

function formatSessionDate(date: Date): string {
	const now = new Date();
	const diffMs = now.getTime() - date.getTime();
	const diffMins = Math.floor(diffMs / 60000);
	const diffHours = Math.floor(diffMs / 3600000);
	const diffDays = Math.floor(diffMs / 86400000);

	if (diffMins < 1) return "now";
	if (diffMins < 60) return `${diffMins}m`;
	if (diffHours < 24) return `${diffHours}h`;
	if (diffDays < 7) return `${diffDays}d`;
	if (diffDays < 30) return `${Math.floor(diffDays / 7)}w`;
	if (diffDays < 365) return `${Math.floor(diffDays / 30)}mo`;
	return `${Math.floor(diffDays / 365)}y`;
}

function samePath(a: string | undefined, b: string | undefined): boolean {
	if (!a || !b) return false;
	return (canonicalizePath(a) ?? a) === (canonicalizePath(b) ?? b);
}

/** Row offsets inside the surrounding session frame. */
const NEW_ROW = 0;
const SESSIONS_START = 2;

/**
 * A compact session list pinned to the right side of the transcript. Arrow keys navigate, Enter
 * resumes a session, Escape closes the sidebar, and the first row starts a new session.
 */
export class SessionSidebarComponent implements Component, Focusable {
	private sessions: SessionInfo[] = [];
	private listedSessions: SessionInfo[] = [];
	private currentSession: SessionInfo | undefined;
	private selectedIndex = 0;
	private error: string | undefined;
	private currentPath: string | undefined;
	private _focused = false;
	private readonly loader: SessionsLoader;
	private loadToken = 0;
	private loadController: AbortController | undefined;

	onUpdate?: () => void;
	onSelect?: (sessionPath: string) => void;
	onNew?: () => void;
	onClose?: () => void;

	constructor(loader: SessionsLoader, currentPath?: string) {
		this.loader = loader;
		this.currentPath = currentPath;
	}

	get focused(): boolean {
		return this._focused;
	}

	set focused(value: boolean) {
		this._focused = value;
	}

	setCurrentSessionPath(path: string | undefined): void {
		this.currentPath = path;
		const index = this.sessions.findIndex((session) => samePath(session.path, path));
		if (index >= 0) this.selectedIndex = index;
	}

	/** Include the active session even before its first message is persisted. */
	setCurrentSession(session: SessionInfo | undefined): void {
		this.currentSession = session;
		this.currentPath = session?.path;
		this.updateSessions();
	}

	private updateSessions(): void {
		const current = this.currentSession;
		this.sessions = current
			? [current, ...this.listedSessions.filter((session) => !samePath(session.path, current.path))].sort(
					(a, b) => b.modified.getTime() - a.modified.getTime(),
				)
			: this.listedSessions;
		const currentIndex = this.sessions.findIndex((session) => samePath(session.path, this.currentPath));
		this.selectedIndex =
			currentIndex >= 0 ? currentIndex : Math.min(this.selectedIndex, Math.max(0, this.sessions.length - 1));
		this.onUpdate?.();
	}

	/** Reload the session list, keeping the selection on the current session when possible. */
	async refresh(): Promise<void> {
		const token = ++this.loadToken;
		this.loadController?.abort();
		const controller = new AbortController();
		this.loadController = controller;
		const hadSessions = this.listedSessions.length > 0;
		this.error = undefined;
		this.onUpdate?.();
		try {
			const sessions = await this.loader((_loaded, _total, partial) => {
				if (token !== this.loadToken || !partial || hadSessions) return;
				this.listedSessions = [...partial];
				this.updateSessions();
			}, controller.signal);
			if (token !== this.loadToken) return;
			this.listedSessions = sessions;
			this.updateSessions();
		} catch (err) {
			if (token !== this.loadToken) return;
			this.error = err instanceof Error ? err.message : String(err);
		} finally {
			if (token === this.loadToken) {
				this.loadController = undefined;
				this.onUpdate?.();
			}
		}
	}

	invalidate(): void {
		// No cached rendering state to drop.
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		if (kb.matches(data, "tui.select.up")) {
			this.selectedIndex = Math.max(0, this.selectedIndex - 1);
		} else if (kb.matches(data, "tui.select.down")) {
			this.selectedIndex = Math.min(this.sessions.length - 1, this.selectedIndex + 1);
		} else if (kb.matches(data, "tui.select.confirm")) {
			const session = this.sessions[this.selectedIndex];
			if (session) this.onSelect?.(session.path);
		} else if (kb.matches(data, "tui.select.cancel")) {
			this.onClose?.();
		} else if (kb.matches(data, "app.session.new")) {
			this.onNew?.();
		}
	}

	handleMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		if (event.type !== "click") return undefined;
		if (event.y === NEW_ROW) {
			this.onNew?.();
			return { handled: true };
		}
		const index = event.y - SESSIONS_START;
		if (index >= 0 && index < this.sessions.length) {
			this.selectedIndex = index;
			const session = this.sessions[index];
			if (session) this.onSelect?.(session.path);
			return { handled: true };
		}
		return undefined;
	}

	render(width: number): string[] {
		const inner = Math.max(1, width);
		const line = (text: string): string => truncateToWidth(text, inner, "…");
		const rows: string[] = [];

		rows.push(line(theme.fg("accent", "  + New session")));
		rows.push("");

		if (this.sessions.length === 0 && !this.error) {
			rows.push(line(theme.fg("muted", "  No sessions")));
		} else {
			for (let index = 0; index < this.sessions.length; index++) {
				const session = this.sessions[index]!;
				const isCurrent = samePath(session.path, this.currentPath);
				const isSelected = this._focused && index === this.selectedIndex;
				const cursor = isCurrent ? theme.fg("accent", " ›") : "  ";
				const title =
					(session.name ?? session.firstMessage).replace(/[\x00-\x1f\x7f]/g, " ").trim() ||
					t("sessionSidebar.untitled");
				const right = `${session.messageCount} ${formatSessionDate(session.modified)}`;
				const available = Math.max(4, inner - visibleWidth(cursor) - visibleWidth(right) - 2);
				const truncated = truncateToWidth(title, available, "…");
				const spacing = Math.max(
					1,
					inner - visibleWidth(cursor) - 1 - visibleWidth(truncated) - visibleWidth(right),
				);
				let content = `${cursor} ${truncated}${" ".repeat(spacing)}${theme.fg("dim", right)}`;
				if (isCurrent) content = theme.fg("accent", content);
				const row = isSelected ? theme.bg("selectedBg", line(content)) : line(content);
				rows.push(row);
			}
		}

		if (this.error) rows.push(line(theme.fg("error", `  Failed to load: ${this.error}`)));
		rows.push("");
		rows.push(line(theme.fg("muted", " ↑↓ Select · Enter Open · Esc Close")));
		return rows;
	}
}
