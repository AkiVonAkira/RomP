import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { FILES, readIco, readPng, REPO } from "./icon";

test("every icon file is the one icon.ts draws", () => {
	for (const [name, drawn] of Object.entries(FILES)) {
		const file = readFileSync(join(REPO, name));
		const shown = name.endsWith(".ico") ? readIco(file) : [readPng(file)];
		expect(shown.map((p) => p.size), name).toEqual(drawn.map((p) => p.size));
		shown.forEach((p, i) => expect(p.rgba.equals(drawn[i]!.rgba), `${name}, ${p.size} px`).toBe(true));
	}
});
