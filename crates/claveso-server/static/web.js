import { browseUrl, newPassword, preferencesBody, reveal, sectionSettings } from "./components.js";

const messages = JSON.parse(document.body.dataset.i18n ?? "{}");

let leaving = false;
document.addEventListener("submit", (event) => {
    const form = event.target;
    if (
        form instanceof HTMLFormElement && form.dataset.confirm !== undefined && globalThis.Alpine
    ) {
        event.preventDefault();
        Alpine.store("confirm").ask(form, form.dataset.confirm, form.dataset.confirmAction);
        return;
    }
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
        action: messages.confirm,
        form: null,
        ask(form, message, action = messages.confirm) {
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

    Alpine.data("reveal", () => reveal(messages));

    Alpine.data("newPassword", function () {
        return newPassword(Number(this.$el.dataset.min), messages);
    });

    Alpine.data("folderPicker", function () {
        return folderPicker(this.$el.dataset.path ?? "");
    });

    Alpine.data("prefs", function () {
        return prefs(this.$el.dataset.current);
    });

    Alpine.data("sectionSettings", function () {
        const { settings, active } = this.$el.dataset;
        return sectionSettings(JSON.parse(settings), active, () => {
            leaving = true;
            location.reload();
        }, messages);
    });
});

function folderPicker(path) {
    return {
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
    };
}

function prefs(theme) {
    return {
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
    };
}
