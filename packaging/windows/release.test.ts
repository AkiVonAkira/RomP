// Runs release.ts --publish in a throwaway checkout against a local server. Needs Bun and git.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const VERSION = "0.25.1-kayzel.3";
const file = `RomP-${VERSION}-windows-x86_64.zip`;
const zip = "the tested ZIP";
const hash = (text: string) => new Bun.CryptoHasher("sha256").update(text).digest("hex");
const root = mkdtempSync(join(tmpdir(), "romp-release-"));
const repo = join(root, "repo");
const git = (...args: string[]) => {
	const run = Bun.spawnSync(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", ...args], { cwd: repo });
	if (run.exitCode !== 0) throw Error(run.stderr.toString());
	return run.stdout.toString().trim();
};

let out: string[] = [];
let sent: string[] = [];
let whenAsked = () => {};
const server = Bun.serve({
	hostname: "localhost",
	port: 0,
	async fetch(request) {
		const path = new URL(request.url).pathname;
		whenAsked();
		if (request.method !== "GET") sent.push(`${request.method} ${path} ${request.method === "PUT" ? hash(await request.text()) : ""}`.trim());
		if (request.method === "POST") out = [VERSION];
		if (path === "/romp/app") return Response.json({ releases: out.map((version) => ({ version })) });
		if (path === `/romp/${VERSION}/${file}`) return new Response(zip);
		if (path !== "/romp/stable/release.json") return new Response(null, { status: 201 });
		if (!sent.some((line) => line.startsWith("POST"))) return new Response(null, { status: 204 });
		return Response.json({ version: VERSION, artifacts: [{ file, url: `http://localhost:${server.port}/romp/${VERSION}/${file}`, sha256: hash(zip), size: zip.length }] });
	},
});

async function publish(...args: string[]) {
	sent = [];
	const url = `http://localhost:${server.port}/romp`;
	const env = { ...process.env, RELEASE_URL: url, RELEASE_FEED: url, RELEASE_TOKEN: "t" };
	const run = Bun.spawn(["bun", "packaging/windows/release.ts", "--publish", ...args], { cwd: repo, env, stdout: "pipe", stderr: "pipe" });
	return `${await new Response(run.stdout).text()}${await new Response(run.stderr).text()}`;
}

beforeAll(() => {
	mkdirSync(join(repo, "packaging/windows"), { recursive: true });
	copyFileSync(join(import.meta.dir, "release.ts"), join(repo, "packaging/windows/release.ts"));
	writeFileSync(join(repo, "Cargo.toml"), `version = "${VERSION}"\n`);
	writeFileSync(join(repo, ".gitignore"), "/dist/\n");
	Bun.spawnSync(["git", "init", "-q", "--bare", join(root, "remote.git")]);
	git("init", "-q", "-b", "own");
	git("add", "-A");
	git("commit", "-qm", "x");
	git("remote", "add", "origin", join(root, "remote.git"));
	mkdirSync(join(repo, "dist/windows"), { recursive: true });
	writeFileSync(join(repo, "dist/windows", file), zip);
	const packed = { commit: git("rev-parse", "HEAD"), version: VERSION, notes: "- New", file, size: zip.length, sha256: hash(zip) };
	writeFileSync(join(repo, "dist/windows/publish.json"), JSON.stringify(packed));
});
afterAll(() => {
	server.stop(true);
	rmSync(root, { recursive: true, force: true });
});

test("a commit only the tracking branch has is not public", async () => {
	git("update-ref", "refs/remotes/origin/own", "HEAD");
	expect(await publish(hash(zip))).toContain("Push this commit first");
	expect(sent).toEqual([]);
	git("push", "-q", "origin", "own");
});

test("only the ZIP that was tested is uploaded", async () => {
	expect(await publish()).toContain("Name the SHA-256 of the ZIP you tested");
	expect(await publish(hash("another build"))).toContain("is not the ZIP you tested");
	expect(sent).toEqual([]);
});

test("a version the server has is refused, also when it is not the newest", async () => {
	out = [VERSION];
	expect(await publish(hash(zip))).toContain("is already on the server");
	expect(sent).toEqual([]);
	out = [];
});

test("the tested ZIP goes up, and its record last", async () => {
	expect(await publish(hash(zip))).toContain(`RomP ${VERSION} is out`);
	expect(sent).toEqual([`PUT /romp/${file} ${hash(zip)}`, "POST /romp/releases"]);
	out = [];
});

test("a ZIP that changes after it was checked goes up as it was", async () => {
	const path = join(repo, "dist/windows", file);
	whenAsked = () => writeFileSync(path, "another build!");
	expect(await publish(hash(zip))).toContain(`RomP ${VERSION} is out`);
	expect(sent).toEqual([`PUT /romp/${file} ${hash(zip)}`, "POST /romp/releases"]);
	expect(readFileSync(path, "utf8")).toBe("another build!");
	expect(await publish(hash(zip))).toContain("changed since it was built");
	expect(sent).toEqual([]);
});
