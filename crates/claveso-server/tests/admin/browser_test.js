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
        if ((await element.innerText()).includes(text)) return element;
    }
    throw new Error(`No ${selector} containing ${JSON.stringify(text)}`);
}

async function texts(root, selector) {
    const found = [];
    for (const element of await root.$$(selector)) {
        found.push((await element.innerText()).trim());
    }
    return found;
}

async function clickElement(handle) {
    await handle.evaluate((el) => el.click());
}

async function clickButtonWithText(page, text) {
    await clickElement(await elementWithText(page, "button", text));
}

async function clickRowButton(page, rowText, buttonText) {
    const row = await elementWithText(page, "tbody tr", rowText);
    await clickElement(await elementWithText(row, "button", buttonText));
}

async function typeInto(page, selector, text) {
    await (await page.waitForSelector(selector)).type(text);
}

async function replaceText(page, selector, text) {
    const input = await page.waitForSelector(selector);
    await input.evaluate((el) => {
        el.focus();
        el.select();
    });
    await input.type(text);
}

function isDisabled(page, selector) {
    return page.evaluate((selector) => document.querySelector(selector).disabled, {
        args: [selector],
    });
}

// Astral's waitForFunction polls in a tight loop, which starves the frames transitions need.
async function waitFor(page, label, check, args = []) {
    const deadline = Date.now() + 10_000;
    while (Date.now() < deadline) {
        if (await page.evaluate(check, { args })) return;
        await new Promise((resolve) => setTimeout(resolve, 50));
    }
    throw new Error(`Timed out waiting for ${label}`);
}

function waitForText(page, text) {
    return waitFor(
        page,
        `text ${JSON.stringify(text)}`,
        (wanted) => document.body.innerText.includes(wanted),
        [text],
    );
}

function waitForDisplay(page, selector, visible) {
    return waitFor(
        page,
        `${selector} ${visible ? "shown" : "hidden"}`,
        (selector, shown) => {
            const element = document.querySelector(selector);
            return (!!element && getComputedStyle(element).display !== "none") === shown;
        },
        [selector, visible],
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

function inputValue(page, selector) {
    return page.evaluate((selector) => document.querySelector(selector).value, {
        args: [selector],
    });
}

Deno.test("admin flows in Chromium", async (t) => {
    const server = await startServer();
    const browser = await launch();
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

    const submitSelector = 'form[action="/admin/setup"] button[type="submit"]';
    const createSelector = 'form[action="/admin/users"] button[type="submit"]';

    try {
        await t.step("setup validates passwords live and signs in", async () => {
            await page.goto(`${server.url}/admin/setup`);
            assert(await isDisabled(page, submitSelector));

            await typeInto(page, 'input[name="setup_code"]', server.setupCode);
            await typeInto(page, 'input[name="username"]', "root");
            await typeInto(page, 'input[name="password"]', "abc");
            await typeInto(page, 'input[name="password_confirm"]', "xyz");
            await waitForText(page, "5 more characters");
            await waitForText(page, "Passwords do not match");
            assert(await isDisabled(page, submitSelector));

            await replaceText(page, 'input[name="password"]', "password1");
            await replaceText(page, 'input[name="password_confirm"]', "password1");
            await waitForText(page, "Long enough");
            await waitFor(
                page,
                "the submit button enabled",
                (selector) => !document.querySelector(selector).disabled,
                [submitSelector],
            );

            const navigation = page.waitForNavigation();
            await clickElement(await page.waitForSelector(submitSelector));
            await navigation;
            await waitForText(page, "Signed in as root");
        });

        await t.step("users: inline password form and confirm dialog on delete", async () => {
            await page.goto(`${server.url}/admin/users`);
            assert(await isDisabled(page, createSelector));
            await typeInto(page, 'form[action="/admin/users"] input[name="username"]', "alice");
            await typeInto(page, 'form[action="/admin/users"] input[name="password"]', "password1");
            // Let the last key event's Alpine effect run before polling.
            await page.evaluate(() => document.body.offsetHeight);
            await waitFor(
                page,
                "the create button enabled",
                (selector) => !document.querySelector(selector).disabled,
                [createSelector],
            );
            const navigation = page.waitForNavigation();
            await clickElement(await page.waitForSelector(createSelector));
            await navigation;

            await clickRowButton(page, "alice", "Set password");
            await waitFor(page, "the password form to open", (username) => {
                const row = [...document.querySelectorAll("tbody tr")]
                    .find((row) => row.innerText.includes(username));
                const form = row?.querySelector("form.inline");
                return !!form && getComputedStyle(form).display !== "none";
            }, ["alice"]);
            await page.evaluate(() => {
                const row = [...document.querySelectorAll("tbody tr")]
                    .find((row) => row.innerText.includes("alice"));
                row.querySelector('input[name="password"]').focus();
            });
            await page.keyboard.press("Escape");
            await waitFor(page, "the password form to close", (username) => {
                const row = [...document.querySelectorAll("tbody tr")]
                    .find((row) => row.innerText.includes(username));
                const form = row?.querySelector("form.inline");
                return !form || getComputedStyle(form).display === "none";
            }, ["alice"]);
            await elementWithText(page, "tbody tr", "alice");

            await clickRowButton(page, "alice", "Delete");
            let dialog = await page.waitForSelector("dialog#confirm[open]");
            await clickElement(await elementWithText(dialog, "button", "Cancel"));
            await waitFor(
                page,
                "the dialog to close",
                () => !document.querySelector("dialog#confirm").open,
            );
            await elementWithText(page, "tbody tr", "alice");

            await clickRowButton(page, "alice", "Delete");
            dialog = await page.waitForSelector("dialog#confirm[open]");
            const deleted = page.waitForNavigation();
            await clickElement(await elementWithText(dialog, "button", "Confirm"));
            await deleted;
            await waitFor(
                page,
                "the user to be gone",
                () => !document.body.innerText.includes("alice"),
            );
        });

        await t.step("libraries: folder picker modal and HTMX scan", async () => {
            await page.goto(`${server.url}/admin/libraries`);
            await setInput(page, 'input[name="name"]', "My Music");
            await setInput(page, "#path", server.musicDir);
            await clickButtonWithText(page, "Browse");

            await page.waitForSelector("#browser .folders button");
            // HTMX ignores element.click(), so these two need a real mouse click.
            await (await elementWithText(page, "#browser .folders button", "Rock/")).click();
            await waitFor(
                page,
                "the folder to change",
                () => document.querySelector("#browser code")?.textContent?.endsWith("/Rock"),
            );
            await clickButtonWithText(page, "Select this folder");
            await waitForDisplay(page, ".modal-backdrop", false);
            assertEquals(await inputValue(page, 'input[name="name"]'), "My Music");
            assert((await inputValue(page, "#path")).endsWith("/Rock"));

            const navigation = page.waitForNavigation();
            await clickButtonWithText(page, "Add library");
            await navigation;
            await waitForText(page, "1 tracks");
            await (await elementWithText(page, "button", "Scan now")).click();
            await waitForText(page, "nothing changed");
        });

        await t.step(
            "settings: tabs, test modal, single save, validation and discard",
            async () => {
                await page.goto(`${server.url}/admin/settings#doesnotexist`);
                await waitForDisplay(page, 'section[data-tab="security"]', true);

                await clickButtonWithText(page, "Library");
                await waitFor(page, "the library tab", () => location.hash === "#library");

                let rule = await elementWithText(page, ".rule", "Never split");
                await clickElement(await elementWithText(rule, "button", "Test"));
                await page.waitForSelector("dialog[open]");
                await waitFor(
                    page,
                    "the split preview",
                    () => document.querySelectorAll("dialog[open] .result .part").length === 3,
                );
                assertEquals(
                    await texts(page, "dialog[open] .result .part"),
                    ["AC", "DC", "Angus Young"],
                );

                await typeInto(page, "dialog[open] input.add", "AC/DC");
                await page.keyboard.press("Enter");
                await waitFor(
                    page,
                    "the kept name",
                    () => document.querySelectorAll("dialog[open] .result .part").length === 2,
                );
                assertEquals(
                    await texts(page, "dialog[open] .result .part"),
                    ["AC/DC", "Angus Young"],
                );
                assertEquals(await texts(page, "dialog[open] .result .part.kept"), ["AC/DC"]);
                const tester = await page.waitForSelector("dialog[open]");
                await (await elementWithText(tester, "button", "Done")).click();
                await waitFor(
                    page,
                    "the test dialog to close",
                    () => !document.querySelector("dialog[open]"),
                );

                const savebar = ".savebar";
                await waitForDisplay(page, savebar, true);
                await waitForText(page, "saving rescans every library");

                let navigation = page.waitForNavigation();
                await clickElement(await page.waitForSelector('.savebar button[type="submit"]'));
                await navigation;
                await waitForText(page, "Saved.");
                assert(page.url.endsWith("#library"));
                await waitForDisplay(page, 'section[data-tab="library"]', true);
                rule = await elementWithText(page, ".rule", "Never split");
                assertEquals(await texts(rule, ".chip > span"), ["AC/DC"]);

                await clickButtonWithText(page, "Connect");
                await waitForDisplay(page, 'section[data-tab="connect"]', true);
                await setInput(page, '[name="connect.presence_grace_secs"]', "");
                navigation = page.waitForNavigation();
                await clickElement(await page.waitForSelector('.savebar button[type="submit"]'));
                await navigation;
                await waitForText(page, "must be a whole number");
                await waitForDisplay(page, 'section[data-tab="connect"]', true);

                const visibleDots = await page.evaluate(() =>
                    [...document.querySelectorAll("nav.tabs .dot")].map((dot) =>
                        getComputedStyle(dot).display !== "none"
                    )
                );
                assertEquals(visibleDots, [false, false, true, false, false]);

                navigation = page.waitForNavigation();
                await clickButtonWithText(page, "Discard");
                await navigation;
                await waitForDisplay(page, savebar, false);
                assertEquals(
                    await inputValue(page, '[name="connect.presence_grace_secs"]'),
                    "30",
                );

                await setInput(page, '[name="connect.presence_grace_secs"]', "99");
                await waitForDisplay(page, savebar, true);
                navigation = page.waitForNavigation();
                await clickButtonWithText(page, "Discard");
                await navigation;
                await waitForDisplay(page, savebar, false);
                assertEquals(
                    await inputValue(page, '[name="connect.presence_grace_secs"]'),
                    "30",
                );
            },
        );

        assertEquals(errors, [], `unexpected browser errors: ${errors.join("; ")}`);
    } finally {
        await browser.close();
        await server.stop();
    }
});
