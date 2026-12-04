import { splitTag } from "./split.js";

let leaving = false;
document.addEventListener("submit", () => {
    leaving = true;
});
globalThis.addEventListener("beforeunload", (event) => {
    if (!leaving && document.querySelector("[data-dirty]")) {
        event.preventDefault();
    }
});

// Swapping the folder list drops focus; keep it inside the picker.
document.addEventListener("htmx:afterSettle", () => {
    if (document.activeElement === document.body || document.activeElement?.tagName === "DIALOG") {
        document.querySelector("dialog[open] #browser .folders button")?.focus();
    }
});
document.querySelector(".alert-error")?.focus();

document.addEventListener("alpine:init", () => {
    Alpine.store("confirm", {
        message: "",
        action: "Confirm",
        form: null,
        ask(form, message, action = "Confirm") {
            this.message = message;
            this.action = action;
            this.form = form;
            document.getElementById("confirm").showModal();
        },
        accept() {
            const form = this.form;
            document.getElementById("confirm").close();
            form?.submit();
        },
    });

    Alpine.data("newPassword", (min) => ({
        shown: false,
        password: "",
        min,
        get missing() {
            return Math.max(0, this.min - [...this.password].length);
        },
    }));

    Alpine.data("folderPicker", (path) => ({
        path,
        browse() {
            this.$refs.picker.showModal();
            const start = encodeURIComponent(this.path.trim() || "/");
            htmx.ajax("GET", `/admin/libraries/browse?path=${start}`, {
                target: "#browser",
                swap: "outerHTML",
            });
        },
        choose(path) {
            this.path = path;
            this.close();
        },
        close() {
            this.$refs.picker.close();
        },
    }));

    Alpine.data("prefs", (theme, shortcuts) => ({
        theme,
        shortcuts,
        init() {
            this.$watch("shortcuts", (on) => {
                document.documentElement.dataset.shortcuts = on ? "on" : "off";
                this.persist();
            });
        },
        setTheme(id) {
            this.theme = id;
            document.documentElement.dataset.theme = id;
            this.persist();
        },
        persist() {
            const body = new URLSearchParams({ theme: this.theme });
            if (this.shortcuts) body.set("shortcuts", "on");
            // Survives the user clicking away right after choosing.
            fetch("/admin/me/preferences", { method: "POST", body, keepalive: true }).catch(
                () => {},
            );
        },
    }));

    Alpine.data("palette", () => ({
        lastFocus: null,
        open() {
            this.lastFocus = document.activeElement;
            this.$el.showModal();
            this.$nextTick(() => this.$refs.input.focus());
        },
        close() {
            this.$el.close();
            this.lastFocus?.focus();
        },
    }));

    Alpine.data("sectionSettings", (data, active) => ({
        lists: Object.fromEntries(
            Object.entries(data.lists).map(([key, list]) => [
                key,
                { entries: [...list.entries], defaults: [...list.defaults] },
            ]),
        ),
        numbers: { ...data.numbers },
        samples: data.samples,
        drafts: {},
        active,
        leaving: false,
        initial: null,
        init() {
            this.initial = this.snapshot();
        },
        snapshot() {
            return JSON.stringify({
                numbers: this.numbers,
                lists: Object.fromEntries(
                    Object.entries(this.lists).map(([key, list]) => [key, list.entries]),
                ),
            });
        },
        get dirty() {
            return this.initial !== null && this.snapshot() !== this.initial;
        },
        get summary() {
            if (this.initial === null) return "";
            const before = JSON.parse(this.initial);
            let changed = Object.entries(this.numbers).filter(
                ([key, value]) => value !== before.numbers[key],
            ).length;
            for (const [key, list] of Object.entries(this.lists)) {
                if (JSON.stringify(list.entries) !== JSON.stringify(before.lists[key])) {
                    changed += 1;
                }
            }
            if (changed === 0) return "";
            return `${changed} unsaved change${
                changed === 1 ? "" : "s"
            } · saving rescans every library`;
        },
        add(key) {
            const entry = (this.drafts[key] ?? "").trim();
            if (entry !== "" && !this.lists[key].entries.includes(entry)) {
                this.lists[key].entries.push(entry);
            }
            this.drafts[key] = "";
        },
        remove(key, index) {
            this.lists[key].entries.splice(index, 1);
        },
        changed(key) {
            const list = this.lists[key];
            return JSON.stringify(list.entries) !== JSON.stringify(list.defaults);
        },
        restore(key) {
            this.lists[key].entries = [...this.lists[key].defaults];
        },
        preview(index) {
            const sample = this.samples[index] ?? "";
            const separators = this.lists["tags.artist_separators"]?.entries ?? [];
            const exceptions = this.lists["tags.split_exceptions"]?.entries ?? [];
            return splitTag(sample, separators, exceptions);
        },
        discard() {
            leaving = true;
            location.reload();
        },
    }));
});

function openPalette() {
    const dialog = document.getElementById("palette");
    if (!dialog) return;
    const data = globalThis.Alpine?.$data(dialog);
    if (data?.open) {
        data.open();
    } else {
        dialog.showModal();
        dialog.querySelector("input")?.focus();
    }
}

function openShortcuts() {
    const dialog = document.getElementById("shortcuts");
    if (!dialog) return;
    dialog.showModal();
    dialog.querySelector("button")?.focus();
}

function isTyping(target) {
    return target?.closest?.("input, textarea, select, [contenteditable]") != null;
}

document.addEventListener("click", (event) => {
    const trigger = event.target.closest("[data-palette]");
    if (trigger) {
        event.preventDefault();
        openPalette();
    }
});

document.addEventListener("keydown", (event) => {
    if (event.defaultPrevented || event.metaKey || event.ctrlKey || event.altKey) return;
    if (document.documentElement.dataset.shortcuts !== "on") return;
    const open = document.querySelector("dialog[open]");
    if (event.key === "Escape" && open) {
        open.close();
        return;
    }
    if (open || isTyping(event.target)) return;
    if (event.key === "/" && !event.shiftKey) {
        event.preventDefault();
        openPalette();
    } else if (event.key === "?" || (event.key === "/" && event.shiftKey)) {
        event.preventDefault();
        openShortcuts();
    } else if (["1", "2", "3", "4"].includes(event.key)) {
        event.preventDefault();
        const hrefs = ["/admin", "/admin/users", "/admin/libraries", "/admin/settings"];
        location.href = hrefs[Number(event.key) - 1];
    }
});

// Let Enter in the palette open the highlighted result.
document.addEventListener("keydown", (event) => {
    const results = document.getElementById("palette-results");
    if (event.key !== "Enter" || !results?.closest("dialog[open]")) return;
    if (event.target.closest("#palette-results")) return;
    const first = results.querySelector("a");
    if (first) {
        event.preventDefault();
        first.click();
    }
});
