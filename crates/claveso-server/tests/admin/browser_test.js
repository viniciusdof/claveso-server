import { assert, assertEquals } from "@std/assert";
import { launch } from "@astral/astral";

const BINARY = Deno.env.get("CLAVESO_BIN") ?? "target/debug/claveso-server";

async function startServer() {
    const dir = await Deno.makeTempDir({ prefix: "claveso-e2e-" });
    const dataDir = `${dir}/data`;
    const musicDir = `${dir}/music`;
    await Deno.mkdir(`${musicDir}/Rock`, { recursive: true });
    await Deno.copyFile("crates/claveso-server/testdata/silence.flac", `${musicDir}/Rock/a.flac`);

    const child = new Deno.Command(BINARY, {
        env: {
            CLAVESO_SERVER_PORT: "0",
            CLAVESO_STORAGE_DATA_DIR: dataDir,
            CLAVESO_LOGGING_FORMAT: "json",
            OTEL_SDK_DISABLED: "true",
        },
        stdout: "piped",
        stderr: "inherit",
    }).spawn();

    let url = null;
    let setupCode = null;
    const reader = child.stdout.pipeThrough(new TextDecoderStream()).getReader();
    let buffer = "";
    const deadline = Date.now() + 15_000;
    try {
        while (!url || !setupCode) {
            if (Date.now() > deadline) {
                throw new Error(`server did not become ready; output so far:\n${buffer}`);
            }
            const { value, done } = await reader.read();
            if (done) throw new Error(`server exited early:\n${buffer}`);
            buffer += value;
            for (const line of buffer.split("\n")) {
                if (!line.trim()) continue;
                try {
                    const entry = JSON.parse(line);
                    if (entry.fields?.local_addr) url = `http://${entry.fields.local_addr}`;
                    if (entry.fields?.setup_code) setupCode = entry.fields.setup_code;
                } catch {
                    // Ignore non-JSON lines before the JSON logger starts.
                }
            }
        }
    } catch (err) {
        try {
            child.kill("SIGTERM");
        } catch {
            // already exited
        }
        await reader.cancel().catch(() => {});
        await child.status.catch(() => {});
        await Deno.remove(dir, { recursive: true }).catch(() => {});
        throw err;
    }
    // Keep draining stdout so the server never blocks on a full pipe buffer.
    const drain = (async () => {
        try {
            while (!(await reader.read()).done) {
                continue;
            }
        } catch {
            return;
        }
    })();

    return {
        url,
        setupCode,
        musicDir,
        async stop() {
            child.kill("SIGTERM");
            await child.status;
            await drain;
            await Deno.remove(dir, { recursive: true });
        },
    };
}

// Astral node ids go stale on the next page query, so every handle is used at once.
async function elementWithText(root, selector, text) {
    for (const element of await root.$$(selector)) {
        const content = await element
            .evaluate((el) => el.textContent ?? "")
            .catch(() => "");
        if (content.includes(text)) return element;
    }
    throw new Error(`No ${selector} containing ${JSON.stringify(text)}`);
}

async function texts(root, selector) {
    const found = [];
    for (const element of await root.$$(selector)) {
        const content = await element
            .evaluate((el) => el.textContent ?? "")
            .catch(() => "");
        found.push(content.trim());
    }
    return found;
}

async function clickElement(handle) {
    await handle.evaluate((el) => el.click());
}

async function submitForm(page, selector) {
    const navigation = page.waitForNavigation();
    await page.evaluate((form) => document.querySelector(form).requestSubmit(), {
        args: [selector],
    });
    await navigation.catch(() => {});
    await alpineReady(page);
}

async function clickButtonWithText(page, text) {
    await clickElement(await elementWithText(page, "button, a.btn, nav a", text));
}

// Astral focuses by node id, which goes stale; focus by selector and check it took.
async function focusField(page, selector, select = false) {
    await page.waitForSelector(selector);
    await waitFor(
        page,
        `focus on ${selector}`,
        (selector, select) => {
            const input = document.querySelector(selector);
            input.focus();
            if (select) input.select();
            return document.hasFocus() && document.activeElement === input;
        },
        [selector, select],
    );
}

async function typeInto(page, selector, text) {
    await focusField(page, selector);
    await page.keyboard.type(text);
}

async function replaceText(page, selector, text) {
    await focusField(page, selector, true);
    await page.keyboard.type(text);
}

// Astral's waitForFunction polls in a tight loop, which starves the frames transitions need.
async function waitFor(page, label, check, args = []) {
    const deadline = Date.now() + 20_000;
    while (Date.now() < deadline) {
        // Reads race with navigations; a missing document just means "not yet".
        const done = await page.evaluate(check, { args }).catch(() => false);
        if (done) return;
        await new Promise((resolve) => setTimeout(resolve, 50));
    }
    throw new Error(`Timed out waiting for ${label}`);
}

// Typing before Alpine starts is lost: x-model resets the field to its initial value.
function alpineReady(page) {
    return waitFor(
        page,
        "Alpine to start",
        () =>
            document.readyState === "complete" && !!globalThis.Alpine &&
            [...document.querySelectorAll("[x-data]")].every((el) => el._x_dataStack),
    );
}

async function goto(page, url) {
    await page.goto(url);
    await page.bringToFront();
    await alpineReady(page);
    // Keyboard input goes to the focused node; a plain page has none.
    await page.evaluate(() => {
        const link = document.querySelector('a[href="/admin"]') ??
            document.querySelector("a[href]");
        link?.focus();
    });
}

// The preference POST is fire-and-forget; wait until the server renders it.
function waitForSaved(page, attribute) {
    return waitFor(
        page,
        `the server to render ${attribute}`,
        async (attribute) => (await (await fetch("/admin")).text()).includes(attribute),
        [attribute],
    );
}

function waitForText(page, text) {
    return waitFor(
        page,
        `text ${JSON.stringify(text)}`,
        (wanted) => document.body.innerText.includes(wanted),
        [text],
    );
}

function setInput(page, selector, value) {
    return page.evaluate(
        (selector, value) => {
            const input = document.querySelector(selector);
            input.value = value;
            input.dispatchEvent(new Event("input", { bubbles: true }));
        },
        { args: [selector, value] },
    );
}

// Its "save password?" prompt hides the page, and hidden pages drop key presses.
async function launchWithoutPasswordManager() {
    const profile = await Deno.makeTempDir();
    await Deno.mkdir(`${profile}/Default`);
    await Deno.writeTextFile(
        `${profile}/Default/Preferences`,
        JSON.stringify({
            credentials_enable_service: false,
            profile: { password_manager_enabled: false },
        }),
    );
    return { browser: await launch({ args: [`--user-data-dir=${profile}`] }), profile };
}

Deno.test("admin flows in Chromium", async (t) => {
    const server = await startServer();
    const { browser, profile } = await launchWithoutPasswordManager();
    const page = await browser.newPage();
    const errors = [];
    page.addEventListener(
        "pageerror",
        (event) => errors.push(`pageerror: ${event.detail.message}`),
    );
    page.addEventListener("console", (event) => {
        const { type, text } = event.detail;
        // The rejected settings save is expected to log a 422.
        if (type === "error" && !text.includes("422 (Unprocessable Entity)")) {
            errors.push(`console.error: ${text}`);
        }
    });

    const setupSubmit = 'form[action="/admin/setup"] button[type="submit"]';

    try {
        await t.step("setup validates passwords live and signs in", async () => {
            await goto(page, `${server.url}/admin/setup`);
            assert(
                await page.evaluate(() => document.documentElement.dataset.theme === "terminal"),
            );

            await typeInto(page, 'input[name="setup_code"]', server.setupCode);
            await typeInto(page, 'input[name="username"]', "root");
            await typeInto(page, 'input[name="password"]', "abc");
            await waitForText(page, "5 to go");
            await clickElement(await page.waitForSelector(setupSubmit));
            assert(
                await page.evaluate(() =>
                    location.pathname === "/admin/setup" &&
                    !document.querySelector('form[action="/admin/setup"]').checkValidity()
                ),
                "a short password is blocked before submitting",
            );

            await clickButtonWithText(page, "Show");
            await waitFor(
                page,
                "the password to be shown",
                () => document.querySelector('input[name="password"]').type === "text",
            );
            await replaceText(page, 'input[name="password"]', "password1");
            await waitForText(page, "Long enough");

            await submitForm(page, 'form[action="/admin/setup"]');
            await waitForText(page, "Where's your music?");
            assertEquals(new URL(page.url).pathname, "/admin/welcome/folder");
        });

        await t.step("first run: folder, scan, people", async () => {
            await typeInto(page, 'input[name="name"]', "Jazz");
            await setInput(page, "#path", server.musicDir);
            await clickButtonWithText(page, "Browse");
            await page.waitForSelector("#browser .folders button");
            await waitForText(page, "audio");
            await clickElement(
                await elementWithText(
                    await page.waitForSelector("dialog[open]"),
                    "button",
                    "Cancel",
                ),
            );
            await submitForm(page, 'form[action="/admin/welcome/folder"]');
            await waitFor(
                page,
                "the scan page",
                () => location.pathname.startsWith("/admin/welcome/scan/"),
            );
            await clickButtonWithText(page, "Continue");
            await waitFor(
                page,
                "the people page",
                () => location.pathname === "/admin/welcome/people",
            );
            await alpineReady(page);
            await typeInto(page, 'input[name="username"]', "alice");
            await typeInto(page, 'input[name="password"]', "password1");
            await waitFor(
                page,
                "the finish button to enable",
                () => !document.querySelector('button[name="finish"]').disabled,
            );
            const finish = page.waitForNavigation();
            await clickElement(
                await page.waitForSelector(
                    'form[action="/admin/welcome/people"] button[name="finish"]',
                ),
            );
            await finish;
            await waitFor(page, "the overview", () => location.pathname === "/admin");
            await waitForText(page, "Collection");
        });

        await t.step("the overview shows the collection", async () => {
            await goto(page, `${server.url}/admin`);
            await waitForText(page, "Collection");
            await waitForText(page, "1 track");
            await waitForText(page, "Lately");
            assert((await texts(page, "table, ul.rows")).length > 0);
        });

        await t.step("users: create with a library, toggle access", async () => {
            await goto(page, `${server.url}/admin/users`);
            await clickButtonWithText(page, "Add user");
            await waitFor(
                page,
                "the add form",
                () => getComputedStyle(document.getElementById("add-user")).display !== "none",
            );
            await typeInto(page, '#add-user input[name="username"]', "bruno");
            await typeInto(page, '#add-user input[name="password"]', "password1");
            await page.evaluate(() =>
                document.querySelector('#add-user input[name="library"]').click()
            );
            await submitForm(page, "#add-user form");
            await waitForText(page, "bruno");

            const alice = await page.evaluate(() =>
                [...document.querySelectorAll("tbody a")]
                    .find((a) => a.textContent.includes("alice")).href
            );
            await goto(page, alice);
            await waitForText(page, "Can listen to");
            const switchSelector = 'form[action="/admin/access"] button[role="switch"]';
            assertEquals(
                await page.evaluate((s) => document.querySelector(s).getAttribute("aria-checked"), {
                    args: [switchSelector],
                }),
                "true",
            );
            await clickElement(await page.waitForSelector(switchSelector));
            await waitFor(
                page,
                "the switch to turn off",
                (selector) =>
                    document.querySelector(selector).getAttribute("aria-checked") === "false",
                [switchSelector],
            );
            await clickElement(await page.waitForSelector(switchSelector));
            await waitFor(
                page,
                "the switch to turn back on",
                (selector) =>
                    document.querySelector(selector).getAttribute("aria-checked") === "true",
                [switchSelector],
            );
        });

        await t.step("libraries: cards, scan panel and access", async () => {
            await goto(page, `${server.url}/admin/libraries`);
            await waitForText(page, "Jazz");
            await waitForText(page, "Scan all");
            await page.evaluate(() =>
                [...document.querySelectorAll('a[href^="/admin/libraries/"]')]
                    .find((link) => /\/admin\/libraries\/\d+$/.test(link.getAttribute("href")))
                    .click()
            );
            await waitFor(
                page,
                "the library page",
                () => /\/admin\/libraries\/\d+$/.test(location.pathname),
            );
            await waitForText(page, "Scan");
            await waitForText(page, "Who can listen");
            assert(await page.evaluate(() => !!document.querySelector(".switch")));
        });

        await t.step("settings: one section at a time, unsaved bar, discard", async () => {
            await goto(page, `${server.url}/admin/settings`);
            await waitFor(
                page,
                "a section",
                () => location.pathname === "/admin/settings/security",
            );
            await clickButtonWithText(page, "Splitting tags");
            await waitFor(
                page,
                "the tags section",
                () => location.pathname === "/admin/settings/tags",
            );
            await waitForText(page, "From your library");
            await waitFor(
                page,
                "the settings form",
                () => {
                    const form = document.querySelector('form[x-data^="sectionSettings"]');
                    return !!form && !!globalThis.Alpine?.$data(form);
                },
            );
            await page.evaluate(() => {
                const data = Alpine.$data(
                    document.querySelector('form[x-data^="sectionSettings"]'),
                );
                data.drafts["tags.artist_separators"] = "zzz";
                data.add("tags.artist_separators");
            });
            await waitForText(page, "Save changes");
            await waitForText(page, "unsaved change");
            await clickButtonWithText(page, "Discard");
            await page.waitForNavigation();
            await waitFor(
                page,
                "back with nothing unsaved",
                () =>
                    location.pathname === "/admin/settings/tags" &&
                    !document.body.innerText.includes("Save changes"),
            );

            await goto(page, `${server.url}/admin/settings/scanning`);
            await setInput(page, 'input[name="scan.interval_minutes"]', "15");
            await submitForm(page, 'form[action="/admin/settings/scanning"]');
            await waitFor(
                page,
                "the saved note",
                () =>
                    location.search === "?saved=true" && document.body.innerText.includes("Saved."),
            );
        });

        await t.step("palette and single-key shortcuts", async () => {
            await goto(page, `${server.url}/admin`);
            await page.evaluate(() => document.querySelector("[data-palette]").click());
            await page.waitForSelector("dialog#palette[open]");
            await typeInto(page, "#palette input", "jaz");
            await waitForText(page, "libraries");
            await clickElement(
                await elementWithText(await page.waitForSelector("#palette-results"), "a", "Jazz"),
            );
            await waitFor(
                page,
                "the library from the palette",
                () => location.pathname.startsWith("/admin/libraries/"),
            );

            await goto(page, `${server.url}/admin`);
            await page.evaluate(() =>
                document.body.dispatchEvent(
                    new KeyboardEvent("keydown", { key: "2", bubbles: true }),
                )
            );
            await waitFor(page, "users by key", () => location.pathname === "/admin/users");
            await new Promise((resolve) => setTimeout(resolve, 400));
            await page.evaluate(() =>
                document.body.dispatchEvent(
                    new KeyboardEvent("keydown", { key: "?", bubbles: true }),
                )
            );
            await page.waitForSelector("dialog#shortcuts[open]");
            await page.evaluate(() => document.querySelector("dialog#shortcuts").close());
        });

        await t.step("theme and shortcuts are remembered", async () => {
            await goto(page, `${server.url}/admin/users`);
            await page.evaluate(() => document.querySelector("details[data-menu] summary").click());
            await clickElement(await page.waitForSelector('[data-theme-option="terminal-dark"]'));
            await waitFor(
                page,
                "the dark theme",
                () => document.documentElement.dataset.theme === "terminal-dark",
            );
            await waitForSaved(page, 'data-theme="terminal-dark"');
            await goto(page, `${server.url}/admin/libraries`);
            assert(
                await page.evaluate(() =>
                    document.documentElement.dataset.theme === "terminal-dark"
                ),
                "theme survives a page load",
            );

            await page.evaluate(() => document.querySelector("details[data-menu] summary").click());
            await page.evaluate(() =>
                document.querySelector("details[data-menu] input[type=checkbox]").click()
            );
            await waitFor(
                page,
                "shortcuts off",
                () => document.documentElement.dataset.shortcuts === "off",
            );
            await waitForSaved(page, 'data-shortcuts="off"');
            await goto(page, `${server.url}/admin`);
            await page.evaluate(() =>
                document.body.dispatchEvent(
                    new KeyboardEvent("keydown", { key: "2", bubbles: true }),
                )
            );
            await new Promise((resolve) => setTimeout(resolve, 400));
            assertEquals(new URL(page.url).pathname, "/admin", "2 does nothing when off");
        });

        assertEquals(errors, [], `unexpected browser errors: ${errors.join("\n")}`);
    } finally {
        await browser.close();
        await Deno.remove(profile, { recursive: true });
        await server.stop();
    }
});
