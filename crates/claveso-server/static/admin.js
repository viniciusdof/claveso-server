import {
    browseUrl,
    newPassword,
    preferencesBody,
    sectionSettings,
    shortcut,
} from "./components.js";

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

    Alpine.data("newPassword", newPassword);

    Alpine.data("folderPicker", (path) => ({
        path,
        browse() {
            this.$refs.picker.showModal();
            htmx.ajax("GET", browseUrl(this.path), {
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
            const body = preferencesBody(this.theme, this.shortcuts);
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

    Alpine.data("sectionSettings", (data, active) =>
        sectionSettings(data, active, () => {
            leaving = true;
            location.reload();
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

document.addEventListener("click", (event) => {
    const trigger = event.target.closest("[data-palette]");
    if (trigger) {
        event.preventDefault();
        openPalette();
    }
});

document.addEventListener("keydown", (event) => {
    if (event.defaultPrevented) return;
    const open = document.querySelector("dialog[open]");
    const action = shortcut(event, {
        enabled: document.documentElement.dataset.shortcuts === "on",
        dialogOpen: open != null,
        typing: event.target?.closest?.("input, textarea, select, [contenteditable]") != null,
    });
    if (!action) return;
    if (action.close) {
        open.close();
        return;
    }
    event.preventDefault();
    if (action.palette) openPalette();
    else if (action.help) openShortcuts();
    else location.href = action.href;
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
