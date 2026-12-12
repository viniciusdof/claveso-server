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

async function aliceUrl(page, server) {
    await goto(page, `${server.url}/admin/users`);
    return page.evaluate(() =>
        [...document.querySelectorAll("tbody a")].find((a) => a.textContent.includes("alice")).href
    );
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

// Logic lives in static/components.js with unit tests; this only checks that the pieces fit.
Deno.test("web pages work in Chromium", async (t) => {
    const server = await startServer();
    const { browser, profile } = await launchWithoutPasswordManager();
    const page = await browser.newPage();
    const errors = [];
    page.addEventListener(
        "pageerror",
        (event) => errors.push(`pageerror: ${event.detail.message}`),
    );
    page.addEventListener("console", (event) => {
        if (event.detail.type === "error") errors.push(`console.error: ${event.detail.text}`);
    });
    page.addEventListener("dialog", async (event) => {
        errors.push(`dialog: ${event.detail.message}`);
        await event.detail.dismiss();
    });

    try {
        await t.step("setup and first run", async () => {
            await goto(page, `${server.url}/setup`);
            await setInput(page, 'input[name="setup_code"]', server.setupCode);
            await setInput(page, 'input[name="username"]', "root");
            await setInput(page, 'input[name="password"]', "password1");
            await waitForText(page, "Long enough");
            await submitForm(page, 'form[action="/setup"]');
            await waitForText(page, "Where's your music?");

            await setInput(page, 'input[name="name"]', "Jazz");
            await setInput(page, "#path", server.musicDir);
            await clickButtonWithText(page, "Browse");
            await page.waitForSelector("#browser .folders button");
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
                "the users page",
                () => location.pathname === "/admin/welcome/users",
            );
            await alpineReady(page);
            await setInput(page, 'input[name="username"]', "alice");
            await setInput(page, 'input[name="password"]', "password1");
            await waitFor(
                page,
                "the finish button to enable",
                () => !document.querySelector('button[name="finish"]').disabled,
            );
            const finish = page.waitForNavigation();
            await clickElement(await page.waitForSelector('button[name="finish"]'));
            await finish;
            await waitFor(page, "the overview", () => location.pathname === "/admin");
        });

        await t.step("a listener has their own account area", async () => {
            await page.evaluate(() =>
                document.querySelector('form[action="/sign-out"] button').click()
            );
            await waitFor(
                page,
                "the sign-in form",
                () =>
                    document.readyState === "complete" &&
                    !!document.querySelector('form[action="/sign-in"] input[name="username"]'),
            );
            await setInput(page, 'input[name="username"]', "alice");
            await setInput(page, 'input[name="password"]', "password1");
            await submitForm(page, 'form[action="/sign-in"]');
            await waitFor(page, "the account overview", () => location.pathname === "/account");
            for (
                const path of [
                    "/account/devices",
                    "/account/sessions",
                    "/account/preferences",
                    "/account/history",
                    "/account/password",
                ]
            ) {
                await goto(page, `${server.url}${path}`);
                await page.waitForSelector('[x-data^="prefs"]');
            }
            await goto(page, `${server.url}/admin`);
            await waitForText(page, "Admins only");

            await goto(page, `${server.url}/account`);
            await page.evaluate(() =>
                document.querySelector('form[action="/sign-out"] button').click()
            );
            await waitFor(
                page,
                "the sign-in form",
                () =>
                    document.readyState === "complete" &&
                    !!document.querySelector('form[action="/sign-in"] input[name="username"]'),
            );
            await setInput(page, 'input[name="username"]', "root");
            await setInput(page, 'input[name="password"]', "password1");
            await submitForm(page, 'form[action="/sign-in"]');
            await waitFor(page, "the admin overview", () => location.pathname === "/admin");

            await page.waitForSelector("details[data-menu] summary");
            await alpineReady(page);
            await page.evaluate(() => document.querySelector("details[data-menu] summary").click());
            await clickElement(await elementWithText(page, "a", "Your account"));
            await waitFor(page, "the account overview", () => location.pathname === "/account");
            await page.waitForSelector('a[href="/admin"]');
            await alpineReady(page);
            await page.evaluate(() => document.querySelector("details[data-menu] summary").click());
            await clickElement(await elementWithText(page, "a", "Server administration"));
            await waitFor(page, "back in the admin area", () => location.pathname === "/admin");
        });

        await t.step("every page starts its components", async () => {
            const alice = await aliceUrl(page, server);
            await goto(page, `${server.url}/admin/libraries`);
            const library = await page.evaluate(() =>
                [...document.querySelectorAll('a[href^="/admin/libraries/"]')]
                    .find((link) => /\/admin\/libraries\/\d+$/.test(link.getAttribute("href")))
                    .href
            );
            for (
                const url of [
                    `${server.url}/admin`,
                    alice,
                    library,
                    `${server.url}/admin/libraries/new`,
                    `${server.url}/admin/settings/tags`,
                    `${server.url}/admin/settings/scanning`,
                    `${server.url}/admin/settings/server`,
                    `${server.url}/admin/settings/backups`,
                ]
            ) {
                await goto(page, url);
            }
            assert(
                await page.evaluate(() => !!document.querySelector('[x-data^="prefs"]')),
                "the shell renders on every page",
            );
        });

        await t.step("htmx round trip: the access switch", async () => {
            const alice = await aliceUrl(page, server);
            await goto(page, alice);
            const toggle = 'form[action="/admin/access"] button[role="switch"]';
            await clickElement(await page.waitForSelector(toggle));
            await waitFor(
                page,
                "the switch to turn off",
                (selector) =>
                    document.querySelector(selector).getAttribute("aria-checked") === "false",
                [toggle],
            );
        });

        await t.step("a hostile device name stays text in the confirmation", async () => {
            const name = "x'),alert(document.domain),('";
            const response = await fetch(`${server.url}/api/v1/auth/sign-in`, {
                method: "POST",
                headers: { "content-type": "application/json" },
                body: JSON.stringify({
                    username: "alice",
                    password: "password1",
                    device_name: name,
                }),
            });
            assertEquals(response.status, 200, await response.text());
            const alice = await aliceUrl(page, server);
            await goto(page, alice);
            await page.evaluate(() =>
                document.querySelector('form[action$="/revoke"]').requestSubmit()
            );
            await waitFor(
                page,
                "the confirm dialog",
                () => document.getElementById("confirm").open,
            );
            assertEquals(
                await page.evaluate(() => document.getElementById("confirm-message").textContent),
                `Sign ${name} out? It will need to sign in again.`,
            );
            await page.evaluate(() => document.getElementById("confirm").close());
        });

        await t.step("a remembered theme", async () => {
            await goto(page, `${server.url}/admin/users`);
            await page.evaluate(() => document.querySelector("details[data-menu] summary").click());
            await clickElement(await page.waitForSelector('[data-theme-option="terminal-dark"]'));
            await waitForSaved(page, 'data-theme="terminal-dark"');
            await goto(page, `${server.url}/admin/libraries`);
            assert(
                await page.evaluate(() =>
                    document.documentElement.dataset.theme === "terminal-dark"
                ),
                "the theme survives leaving right after choosing it",
            );
        });

        assertEquals(errors, [], `unexpected browser errors: ${errors.join("\n")}`);
    } finally {
        await browser.close();
        await Deno.remove(profile, { recursive: true }).catch(() => {});
        await server.stop();
    }
});
