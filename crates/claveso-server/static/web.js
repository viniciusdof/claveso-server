import { browseUrl, newPassword, preferencesBody, sectionSettings } from "./components.js";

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

    Alpine.data("prefs", (theme) => ({
        theme,
        setTheme(id) {
            this.theme = id;
            document.documentElement.dataset.theme = id;
            this.persist();
        },
        persist() {
            const body = preferencesBody(this.theme);
            // Survives the user clicking away right after choosing.
            fetch("/account/preferences", { method: "POST", body, keepalive: true }).catch(
                () => {},
            );
        },
    }));

    Alpine.data("sectionSettings", (data, active) =>
        sectionSettings(data, active, () => {
            leaving = true;
            location.reload();
        }));
});
