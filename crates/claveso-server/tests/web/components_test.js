import { assert, assertEquals } from "@std/assert";
import {
    browseUrl,
    format,
    newPassword,
    preferencesBody,
    reveal,
    sectionSettings,
} from "../../static/components.js";

const messages = {
    show: "Mostrar",
    hide: "Ocultar",
    password_missing: "mín. %{min}, faltam %{missing}",
    password_enough: "Longa o suficiente",
    unsaved_one: "%{count} alteração não salva",
    unsaved_other: "%{count} alterações não salvas",
    remove: "Remover %{entry}",
    kept_whole: "Mantido inteiro",
};

Deno.test("format fills known placeholders only once", () => {
    assertEquals(format("%{a} and %{b}", { a: "%{b}", b: 2 }), "%{b} and 2");
    assertEquals(format("%{missing}", {}), "%{missing}");
    assertEquals(format(undefined, {}), "");
});

Deno.test("reveal labels its toggle in the page's language", () => {
    const field = reveal(messages);
    assertEquals(field.toggleLabel, "Mostrar");
    field.shown = true;
    assertEquals(field.toggleLabel, "Ocultar");
});

Deno.test("newPassword counts characters, not bytes", () => {
    const form = newPassword(8, messages);
    assertEquals(form.missing, 8);
    assertEquals(form.hint, "mín. 8, faltam 8");
    form.password = "çã🎵🎵";
    assertEquals(form.missing, 4);
    form.password = "long enough!";
    assertEquals(form.missing, 0);
    assertEquals(form.hint, "Longa o suficiente");
    form.shown = true;
    assertEquals(form.toggleLabel, "Ocultar");
});

Deno.test("browseUrl starts at the root and escapes the path", () => {
    assertEquals(browseUrl("  "), "/admin/libraries/browse?path=%2F");
    assertEquals(
        browseUrl(" /srv/My Music&Co "),
        "/admin/libraries/browse?path=%2Fsrv%2FMy%20Music%26Co",
    );
});

Deno.test("preferencesBody sends only the theme", () => {
    assertEquals(preferencesBody("terminal-dark").toString(), "theme=terminal-dark");
    assertEquals(preferencesBody("terminal").toString(), "theme=terminal");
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
        messages,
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
    assertEquals(section.summary, "2 alterações não salvas");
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
    assertEquals(section.summary, "1 alteração não salva");
    assertEquals(section.removeLabel("feat."), "Remover feat.");
    assertEquals(section.keptWhole, "Mantido inteiro");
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
