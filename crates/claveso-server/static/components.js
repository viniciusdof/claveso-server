import { splitTag } from "./split.js";

export const SECTION_KEYS = {
    1: "/admin",
    2: "/admin/users",
    3: "/admin/libraries",
    4: "/admin/settings",
};

export function newPassword(min) {
    return {
        shown: false,
        password: "",
        min,
        get missing() {
            return Math.max(0, this.min - [...this.password].length);
        },
    };
}

export function browseUrl(path) {
    return `/admin/libraries/browse?path=${encodeURIComponent(path.trim() || "/")}`;
}

export function preferencesBody(theme, shortcuts) {
    const body = new URLSearchParams({ theme });
    if (shortcuts) body.set("shortcuts", "on");
    return body;
}

/** What a key press does, or `null` to let the page have it. */
export function shortcut(key, { enabled, dialogOpen, typing }) {
    if (key.metaKey || key.ctrlKey || key.altKey || !enabled) return null;
    if (key.key === "Escape") return dialogOpen ? { close: true } : null;
    if (dialogOpen || typing) return null;
    if (key.key === "/" && !key.shiftKey) return { palette: true };
    if (key.key === "?" || key.key === "/") return { help: true };
    const href = SECTION_KEYS[key.key];
    return href ? { href } : null;
}

/** `onDiscard` leaves the page; the shell decides how. */
export function sectionSettings(data, active, onDiscard) {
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
            onDiscard();
        },
    };
}
