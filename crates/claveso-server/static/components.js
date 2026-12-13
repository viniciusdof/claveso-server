import { splitTag } from "./split.js";

export function format(template, values) {
    return (template ?? "").replace(
        /%\{(\w+)\}/g,
        (placeholder, name) => Object.hasOwn(values, name) ? String(values[name]) : placeholder,
    );
}

export function reveal(messages) {
    return {
        shown: false,
        get toggleLabel() {
            return this.shown ? messages.hide : messages.show;
        },
    };
}

export function newPassword(min, messages) {
    return Object.defineProperties(
        reveal(messages),
        Object.getOwnPropertyDescriptors({
            password: "",
            min,
            get missing() {
                return Math.max(0, this.min - [...this.password].length);
            },
            get hint() {
                return this.missing > 0
                    ? format(messages.password_missing, { min: this.min, missing: this.missing })
                    : messages.password_enough;
            },
        }),
    );
}

export function browseUrl(path) {
    return `/admin/libraries/browse?path=${encodeURIComponent(path.trim() || "/")}`;
}

export function preferencesBody(theme) {
    return new URLSearchParams({ theme });
}

/** `onDiscard` leaves the page; the shell decides how. */
export function sectionSettings(data, active, onDiscard, messages) {
    return {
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
        keptWhole: messages.kept_whole,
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
            const template = changed === 1 ? messages.unsaved_one : messages.unsaved_other;
            return format(template, { count: changed });
        },
        removeLabel(entry) {
            return format(messages.remove, { entry });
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
            onDiscard();
        },
    };
}
