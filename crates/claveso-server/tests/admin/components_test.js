import { assert, assertEquals } from "@std/assert";
import {
    browseUrl,
    newPassword,
    preferencesBody,
    sectionSettings,
    shortcut,
} from "../../static/components.js";

Deno.test("newPassword counts characters, not bytes", () => {
    const form = newPassword(8);
    assertEquals(form.missing, 8);
    form.password = "çã🎵🎵";
    assertEquals(form.missing, 4);
    form.password = "long enough!";
    assertEquals(form.missing, 0);
});

Deno.test("browseUrl starts at the root and escapes the path", () => {
    assertEquals(browseUrl("  "), "/admin/libraries/browse?path=%2F");
    assertEquals(
        browseUrl(" /srv/My Music&Co "),
        "/admin/libraries/browse?path=%2Fsrv%2FMy%20Music%26Co",
    );
});

Deno.test("preferencesBody sends shortcuts only when on", () => {
    assertEquals(
        preferencesBody("terminal-dark", true).toString(),
        "theme=terminal-dark&shortcuts=on",
    );
    assertEquals(preferencesBody("terminal", false).toString(), "theme=terminal");
});

Deno.test("shortcuts map keys to actions only when they may", () => {
    const free = { enabled: true, dialogOpen: false, typing: false };
    assertEquals(shortcut({ key: "/" }, free), { palette: true });
    assertEquals(shortcut({ key: "?" }, free), { help: true });
    assertEquals(shortcut({ key: "/", shiftKey: true }, free), { help: true });
    assertEquals(shortcut({ key: "2" }, free), { href: "/admin/users" });
    assertEquals(shortcut({ key: "4" }, free), { href: "/admin/settings" });
    assertEquals(shortcut({ key: "5" }, free), null);
    assertEquals(shortcut({ key: "Escape" }, free), null);

    assertEquals(shortcut({ key: "2" }, { ...free, enabled: false }), null, "turned off");
    assertEquals(shortcut({ key: "2" }, { ...free, typing: true }), null, "typing in a field");
    assertEquals(shortcut({ key: "2", ctrlKey: true }, free), null, "browser shortcuts win");
    const dialog = { ...free, dialogOpen: true };
    assertEquals(shortcut({ key: "Escape" }, dialog), { close: true });
    assertEquals(shortcut({ key: "/" }, dialog), null, "nothing behind an open dialog");
});

function tagsSection(onDiscard = () => {}) {
    const section = sectionSettings(
        {
            lists: {
                "tags.artist_separators": { entries: ["feat."], defaults: ["feat.", ";"] },
                "tags.split_exceptions": { entries: [], defaults: [] },
            },
            numbers: { "scan.interval_minutes": 60 },
            samples: ["AC/DC feat. Someone"],
        },
        "tags",
        onDiscard,
    );
    section.init();
    return section;
}

Deno.test("sectionSettings tracks unsaved changes and undoing them", () => {
    const section = tagsSection();
    assert(!section.dirty);
    assertEquals(section.summary, "");

    section.drafts["tags.artist_separators"] = "  ft.  ";
    section.add("tags.artist_separators");
    section.numbers["scan.interval_minutes"] = 15;
    assert(section.dirty);
    assertEquals(section.summary, "2 unsaved changes · saving rescans every library");
    assertEquals(section.drafts["tags.artist_separators"], "", "the draft clears");

    section.remove("tags.artist_separators", 1);
    section.numbers["scan.interval_minutes"] = 60;
    assert(!section.dirty, "back to what was loaded");
});

Deno.test("sectionSettings ignores blank or repeated entries and restores defaults", () => {
    const section = tagsSection();
    for (const draft of ["", "   ", "feat."]) {
        section.drafts["tags.artist_separators"] = draft;
        section.add("tags.artist_separators");
    }
    assertEquals(section.lists["tags.artist_separators"].entries, ["feat."]);
    assert(section.changed("tags.artist_separators"), "differs from the defaults");
    section.restore("tags.artist_separators");
    assertEquals(section.lists["tags.artist_separators"].entries, ["feat.", ";"]);
    assert(!section.changed("tags.artist_separators"));
    assertEquals(section.summary, "1 unsaved change · saving rescans every library");
});

Deno.test("sectionSettings previews splitting with the current entries", () => {
    const section = tagsSection();
    assertEquals(section.preview(0).map((part) => part.text), ["AC/DC", "Someone"]);
    assertEquals(section.preview(9), []);
});

Deno.test("sectionSettings leaves through the shell's discard", () => {
    let discarded = false;
    tagsSection(() => discarded = true).discard();
    assert(discarded);
});
