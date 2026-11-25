---
name: visualize
description: Design and check an interactive visual preview when the user needs to see, compare, or try a proposed interface, diagram, or behavior in the conversation.
---

# Visualize

Choose the smallest visual that helps the user make the decision. Show a proposed interface in its real product context. Match the project's existing typography, density, and interactions. Use realistic mock data, useful labels, and a representative initial state.

For a single proposal, show one complete preview. Add a small number of named alternatives only when comparing materially different designs helps the user decide. Keep relationships visible when they matter. Use keyboard-accessible controls and make changes update the preview locally.

For a design preview, generate a self-contained HTML page with inline CSS and JavaScript. Use product-specific styling inside mock interfaces. Keep the design responsive down to 320 px and make the important content and choices visible without hover. Use embedded assets and local sample data. The preview runs without external network requests.

Before creating the preview, check the initial layout, narrow-width behavior, and the interaction the user needs to try. Check that all controls target existing elements and update the intended state. Use available rendering tools for visual inspection when useful. Describe any checks that could not run.

Call `create_preview` with the HTML and a short title. Reuse its ID when revising the same preview. Let the session's **Open preview** action take the user to the result.
