// Mirrors `split_value` in catalog/tags.rs, so the settings test shows what a scan does.
const wordy = (char) => char !== undefined && /[\p{Alphabetic}\p{N}]/u.test(char);
const asciiLower = (text) => text.replace(/[A-Z]/g, (char) => char.toLowerCase());

function standalone(value, start, end) {
    const matched = [...value.slice(start, end)];
    const before = [...value.slice(0, start)].at(-1);
    const after = [...value.slice(end)][0];
    return !(wordy(matched[0]) && wordy(before)) && !(wordy(matched.at(-1)) && wordy(after));
}

export function splitTag(value, separators, exceptions = []) {
    const lower = asciiLower(value);
    const kept = [];
    for (const name of exceptions.map((entry) => asciiLower(entry.trim())).filter(Boolean)) {
        for (let at = lower.indexOf(name); at !== -1; at = lower.indexOf(name, at + name.length)) {
            if (standalone(value, at, at + name.length)) kept.push([at, at + name.length]);
        }
    }
    const seps = separators
        .map((entry) => asciiLower(entry.trim()))
        .filter(Boolean)
        .sort((a, b) => b.length - a.length);
    const pieces = [];
    let start = 0;
    let at = 0;
    while (at < lower.length) {
        const sep = seps.find(
            (candidate) =>
                lower.startsWith(candidate, at) &&
                standalone(value, at, at + candidate.length) &&
                !kept.some(([a, b]) => a < at + candidate.length && at < b),
        );
        if (sep) {
            pieces.push([start, at]);
            at += sep.length;
            start = at;
        } else {
            at += value.codePointAt(at) > 0xffff ? 2 : 1;
        }
    }
    pieces.push([start, value.length]);
    const parts = [];
    for (const [from, to] of pieces) {
        const text = value.slice(from, to).trim();
        if (text !== "" && !parts.some((part) => asciiLower(part.text) === asciiLower(text))) {
            parts.push({ text, kept: kept.some(([a, b]) => a < to && from < b) });
        }
    }
    return parts;
}
