import { OAUTH_LOGO_DATA_URI } from "./oauth-logo.ts";

type PageStatus = "success" | "error";

const STATUS_ICONS: Record<PageStatus, string> = {
	success: `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12.5l4.5 4.5L19 7.5" /></svg>`,
	error: `<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M7 7l10 10M17 7L7 17" /></svg>`,
};

function escapeHtml(value: string): string {
	return value
		.replaceAll("&", "&amp;")
		.replaceAll("<", "&lt;")
		.replaceAll(">", "&gt;")
		.replaceAll('"', "&quot;")
		.replaceAll("'", "&#39;");
}

function renderPage(options: {
	status: PageStatus;
	title: string;
	heading: string;
	message: string;
	hint: string;
	details?: string;
}): string {
	const title = escapeHtml(options.title);
	const heading = escapeHtml(options.heading);
	const message = escapeHtml(options.message);
	const hint = escapeHtml(options.hint);
	const details = options.details ? escapeHtml(options.details) : undefined;

	return `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>${title} · Vanora</title>
  <link rel="icon" href="${OAUTH_LOGO_DATA_URI}" />
  <style>
    :root {
      --blue-50: #f3f7ff;
      --blue-100: #e3edff;
      --blue-200: #c9dbff;
      --blue-500: #3b6cf6;
      --blue-600: #2a56e0;
      --blue-900: #0f1f4d;
      --text: #0f172a;
      --text-dim: #5b6478;
      --border: #e4eaf5;
      --error: #d64545;
      --error-soft: #fdecec;
      --font-sans: ui-sans-serif, system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue", Arial, "Noto Sans", sans-serif;
      --font-mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, "Liberation Mono", "Courier New", monospace;
    }
    * { box-sizing: border-box; }
    html { color-scheme: light; }
    body {
      margin: 0;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: 24px 16px;
      color: var(--text);
      font-family: var(--font-sans);
      background:
        radial-gradient(1000px 520px at 50% -10%, var(--blue-100), transparent 70%),
        radial-gradient(700px 400px at 50% 110%, var(--blue-50), transparent 70%),
        #ffffff;
      -webkit-font-smoothing: antialiased;
    }
    .card {
      width: 100%;
      max-width: 440px;
      padding: 44px 36px 32px;
      text-align: center;
      background: rgba(255, 255, 255, 0.86);
      border: 1px solid var(--border);
      border-radius: 20px;
      box-shadow: 0 1px 2px rgba(15, 31, 77, 0.04), 0 18px 48px -16px rgba(42, 86, 224, 0.18);
      backdrop-filter: blur(8px);
      animation: rise 420ms cubic-bezier(0.2, 0.8, 0.2, 1) both;
    }
    .mark {
      position: relative;
      width: 88px;
      height: 88px;
      margin: 0 auto 28px;
    }
    .mark::before {
      content: "";
      position: absolute;
      inset: -14px;
      border-radius: 50%;
      background: radial-gradient(circle, var(--blue-100) 0%, transparent 70%);
    }
    .mark img {
      position: relative;
      width: 100%;
      height: 100%;
      display: block;
    }
    .badge {
      position: absolute;
      right: -4px;
      bottom: -4px;
      width: 30px;
      height: 30px;
      display: grid;
      place-items: center;
      border-radius: 50%;
      border: 3px solid #ffffff;
      background: var(--blue-500);
      box-shadow: 0 4px 10px -2px rgba(42, 86, 224, 0.45);
      animation: pop 360ms 260ms cubic-bezier(0.3, 1.5, 0.5, 1) both;
    }
    .badge svg {
      width: 15px;
      height: 15px;
      fill: none;
      stroke: #ffffff;
      stroke-width: 3;
      stroke-linecap: round;
      stroke-linejoin: round;
    }
    .error .badge {
      background: var(--error);
      box-shadow: 0 4px 10px -2px rgba(214, 69, 69, 0.4);
    }
    .eyebrow {
      margin: 0 0 8px;
      font-size: 12px;
      font-weight: 600;
      letter-spacing: 0.14em;
      text-transform: uppercase;
      color: var(--blue-600);
    }
    h1 {
      margin: 0 0 10px;
      font-size: 24px;
      line-height: 1.25;
      font-weight: 650;
      letter-spacing: -0.01em;
      color: var(--blue-900);
    }
    p {
      margin: 0;
      font-size: 15px;
      line-height: 1.6;
      color: var(--text-dim);
    }
    .details {
      margin-top: 20px;
      padding: 12px 14px;
      text-align: left;
      font-family: var(--font-mono);
      font-size: 12.5px;
      line-height: 1.55;
      color: var(--error);
      background: var(--error-soft);
      border-radius: 10px;
      white-space: pre-wrap;
      word-break: break-word;
    }
    .hint {
      margin-top: 28px;
      padding-top: 20px;
      border-top: 1px solid var(--border);
      font-size: 13px;
      color: var(--text-dim);
    }
    @keyframes rise {
      from { opacity: 0; transform: translateY(10px); }
      to { opacity: 1; transform: none; }
    }
    @keyframes pop {
      from { opacity: 0; transform: scale(0.4); }
      to { opacity: 1; transform: none; }
    }
    @media (prefers-reduced-motion: reduce) {
      .card, .badge { animation: none; }
    }
    @media (max-width: 420px) {
      .card { padding: 36px 22px 26px; }
      h1 { font-size: 21px; }
    }
  </style>
</head>
<body>
  <main class="card ${options.status}">
    <div class="mark">
      <img src="${OAUTH_LOGO_DATA_URI}" alt="Vanora" width="88" height="88" />
      <span class="badge">${STATUS_ICONS[options.status]}</span>
    </div>
    <div class="eyebrow">Vanora</div>
    <h1>${heading}</h1>
    <p>${message}</p>
    ${details ? `<div class="details">${details}</div>` : ""}
    <div class="hint">${hint}</div>
  </main>
</body>
</html>`;
}

export function oauthSuccessHtml(message: string): string {
	return renderPage({
		status: "success",
		title: "Authentication successful",
		heading: "Authentication successful",
		message,
		hint: "You can close this tab and return to your terminal.",
	});
}

export function oauthErrorHtml(message: string, details?: string): string {
	return renderPage({
		status: "error",
		title: "Authentication failed",
		heading: "Authentication failed",
		message,
		details,
		hint: "Return to your terminal and try signing in again.",
	});
}
