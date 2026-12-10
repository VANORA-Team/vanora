() => {
    const visible = element => {
        if (!element.checkVisibility({ opacityProperty: true, visibilityProperty: true })) {
            return false;
        }
        return Array.from(element.getClientRects()).some(rect => rect.width > 0 && rect.height > 0);
    };
    const role = element => {
        const explicit = element.getAttribute("role")?.split(/\s+/)[0];
        if (explicit) return explicit;
        if (element.isContentEditable || element.localName === "textarea") return "textbox";
        if (element.localName === "input") {
            if (["button", "submit", "reset", "image"].includes(element.type)) return "button";
            if (["checkbox", "radio"].includes(element.type)) return element.type;
            if (element.type === "range") return "slider";
            if (element.type === "search") return "searchbox";
            if (element.type === "number") return "spinbutton";
            return "textbox";
        }
        return ({ a: "link", button: "button", select: "combobox",
            summary: "button", option: "option" })[element.localName] || element.localName;
    };
    const name = element => {
        const references = element.getAttribute("aria-labelledby")?.trim().split(/\s+/).slice(0, 8);
        const labelled = references?.map(ref => document.getElementById(ref)?.textContent?.slice(0, 256))
            .filter(Boolean).join(" ");
        const labels = Array.from(element.labels || []).slice(0, 8).map(label => label.textContent?.slice(0, 256))
            .filter(Boolean).join(" ");
        const value = element.localName === "input" && ["button", "submit", "reset"].includes(element.type)
            ? element.value : "";
        return (labelled || element.getAttribute("aria-label") || labels || element.alt ||
            element.innerText || value || element.getAttribute("placeholder") || element.title || "")
            .trim().slice(0, 300).toWellFormed();
    };
    const nodes = [];
    const elements = [];
    const candidates = document.querySelectorAll(
        "a[href],button,input:not([type=hidden]),textarea,select,summary,option,[role],[tabindex],[contenteditable]"
    );
    for (let i = 0; i < Math.min(candidates.length, 4096) && nodes.length < 256; ++i) {
        const element = candidates[i];
        if (!visible(element) || element.getAttribute("aria-hidden") === "true") continue;
        nodes.push(element);
        elements.push({ role: role(element).toWellFormed(), name: name(element) });
    }
    return [JSON.stringify({
        title: document.title.slice(0, 512).toWellFormed(),
        url: location.href,
        text: (document.body?.innerText || "").slice(0, 24_000).toWellFormed(),
        elements
    }), document, ...nodes];
}
