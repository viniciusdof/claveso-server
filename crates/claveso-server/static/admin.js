import { splitTag } from "./split.js";

let leaving = false;
document.addEventListener("submit", () => {
    leaving = true;
});
globalThis.addEventListener("beforeunload", (event) => {
    if (!leaving && document.querySelector("form[data-dirty]")) {
        event.preventDefault();
    }
});

document.addEventListener("alpine:init", () => {
    Alpine.store("confirm", {
        message: "",
        form: null,
        ask(form, message) {
            this.message = message;
            this.form = form;
            document.getElementById("confirm").showModal();
        },
        accept() {
            const form = this.form;
            document.getElementById("confirm").close();
            // `submit()` skips the submit event, so this does not ask again.
            form?.submit();
        },
    });

    Alpine.data("settingsPage", (lists, active, unsaved, rulesUnsaved) => ({
        lists,
        current: "security",
        drafts: {},
        testing: null,
        initial: {},
        initialRules: "",
        dirtyTabs: {},
        // A plain field, so the save bar reacts to the first change.
        dirty: false,
        rescans: false,
        init() {
            this.current = active || this.tabIn(location.hash) || "security";
            this.$watch("current", (tab) => history.replaceState(null, "", `#${tab}`));
            this.$nextTick(() => {
                for (const section of this.sections()) {
                    this.initial[section.dataset.tab] = this.snapshot(section);
                }
                this.initialRules = this.rules();
                this.check();
            });
        },
        tabIn(hash) {
            const id = hash.slice(1);
            return this.$el.querySelector(`section[data-tab="${CSS.escape(id)}"]`) ? id : null;
        },
        sections() {
            return this.$el.querySelectorAll("section[data-tab]");
        },
        snapshot(section) {
            const fields = section.querySelectorAll("input[name]");
            return JSON.stringify([...fields].map((field) => [field.name, field.value]));
        },
        rules() {
            return JSON.stringify(Object.values(this.lists).map((list) => list.entries));
        },
        check() {
            this.$nextTick(() => {
                for (const section of this.sections()) {
                    const tab = section.dataset.tab;
                    // A rejected save rerenders what was typed, which is unsaved from the start.
                    this.dirtyTabs[tab] = unsaved.includes(tab) ||
                        this.snapshot(section) !== this.initial[tab];
                }
                this.dirty = Object.values(this.dirtyTabs).some(Boolean);
                this.rescans = rulesUnsaved || this.rules() !== this.initialRules;
            });
        },
        add(key) {
            const entry = (this.drafts[key] ?? "").trim();
            if (entry !== "" && !this.lists[key].entries.includes(entry)) {
                this.lists[key].entries.push(entry);
            }
            this.drafts[key] = "";
            this.check();
        },
        remove(key, index) {
            this.lists[key].entries.splice(index, 1);
            this.check();
        },
        customized(key) {
            const list = this.lists[key];
            return JSON.stringify(list.entries) !== JSON.stringify(list.defaults);
        },
        restore(key) {
            this.lists[key].entries = [...this.lists[key].defaults];
            this.check();
        },
        openTest(key, label) {
            this.testing = { key, label };
            this.$nextTick(() => {
                this.$refs.tester.showModal();
                this.$refs.tester.querySelector("input.sample").select();
            });
        },
        testResult() {
            const { key } = this.testing;
            const exceptions = this.lists["tags.split_exceptions"].entries;
            const { sample } = this.lists[key];
            if (key === "tags.split_exceptions") {
                return splitTag(sample, this.lists["tags.role_separators"].entries, exceptions);
            }
            if (key === "tags.genre_separators") {
                return splitTag(sample, this.lists[key].entries, []);
            }
            return splitTag(sample, this.lists[key].entries, exceptions);
        },
        discard() {
            leaving = true;
            if (active) {
                // Avoid `reload()`, which would resubmit the rejected POST.
                const form = document.createElement("form");
                form.action = `${location.pathname}#${this.current}`;
                document.body.append(form);
                form.submit();
            } else {
                location.reload();
            }
        },
    }));

    Alpine.data("newPassword", (min) => ({
        editing: false,
        password: "",
        confirmation: "",
        min,
        get missing() {
            return Math.max(0, this.min - [...this.password].length);
        },
        get mismatch() {
            return this.confirmation !== "" && this.confirmation !== this.password;
        },
    }));

    Alpine.data("folderPicker", (path) => ({
        open: false,
        path,
        browse() {
            this.open = true;
            const start = encodeURIComponent(this.path.trim() || "/");
            htmx.ajax("GET", `/admin/libraries/browse?path=${start}`, {
                target: "#browser",
                swap: "outerHTML",
            });
        },
        choose(path) {
            this.path = path;
            this.open = false;
        },
    }));
});
