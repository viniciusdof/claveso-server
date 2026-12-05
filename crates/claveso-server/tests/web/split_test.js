import { assertEquals } from "@std/assert";
import { splitTag } from "../../static/split.js";
import cases from "../../testdata/split_cases.json" with { type: "json" };

Deno.test("splitTag matches the shared Rust cases", () => {
    for (const testCase of cases) {
        const parts = splitTag(testCase.value, testCase.separators, testCase.exceptions);
        assertEquals(
            parts.map((part) => part.text),
            testCase.expected,
            testCase.name,
        );
    }
});

Deno.test("splitTag marks parts protected by Never split", () => {
    const parts = splitTag("AC/DC/Angus Young", ["/"], ["AC/DC"]);
    assertEquals(parts, [
        { text: "AC/DC", kept: true },
        { text: "Angus Young", kept: false },
    ]);
});
