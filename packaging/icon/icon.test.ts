import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { inflateSync } from "node:zlib";
import { encode, FILES, lines, REPO } from "./icon";

/** The packed pixels of each PNG in a file. */
const packedIn = (file: Buffer) => {
	const found: Buffer[] = [];
	for (let at = file.indexOf("IDAT"); at >= 0; at = file.indexOf("IDAT", at + 4 + found.at(-1)!.length)) found.push(file.subarray(at + 4, at + 4 + file.readUInt32BE(at - 4)));
	return found;
};

// Versions of Bun pack the same pixels into different bytes, so those are unpacked first. Every other byte has to match.
for (const [name, pictures] of Object.entries(FILES))
	test(`${name} is what icon.ts draws; run it after a change`, () => {
		const file = readFileSync(join(REPO, name));
		const packed = packedIn(file);
		expect(packed.length).toBe(pictures.length);
		expect(encode(name, packed).equals(file)).toBe(true);
		pictures.forEach((picture, i) => expect(inflateSync(packed[i]!).equals(lines(picture)), `${picture.size} px`).toBe(true));
	});
