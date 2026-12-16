---
name: visualize
description: Interactive HTML previews for comparing UI designs, layouts, or before/after changes, and exploring diagrams in the conversation.
---

# Visualize

Use a preview when the user asks to see a proposed interface, a layout, a diagram, or a before/after change, and prefer it over describing the same thing in prose or ASCII art. Code listings and data tables stay in the conversation.

A preview can show a single design in its product context or present alternatives for comparison. Representative data, familiar typography and visible relationships make interactions easier to evaluate. Keyboard-accessible controls and visible labels support interaction without hover.

The page is self-contained. Inline CSS, JavaScript, embedded assets and local data work without external network requests. Relevant checks include the initial state, narrow-width behavior at 320 px, control targets and the result of each interaction.

`create_preview` stores HTML with a title in the current session. The ID identifies the preview across revisions. The session's **Open preview** action displays the saved result.
