// Builds the Windows ZIP of this fork on Linux and, only when told to, publishes it to the release feed.
//
//   bun packaging/windows/release.ts                      build, pack and check; uploads nothing
//   bun packaging/windows/release.ts --publish <SHA-256>  upload the tested ZIP with that hash; builds nothing
//
// Needs Bun, unzip, objdump, rustup's x86_64-pc-windows-gnu target and MinGW-w64 with POSIX threads.
// The files go to dist/windows. Publishing reads two variables and prints neither:
//   RELEASE_URL     the address that takes uploads for the app, ending in /romp
//   RELEASE_TOKEN   a token allowed to publish it
import { $ } from "bun";
import { copyFileSync, cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { basename, join } from "node:path";
import { crc32, deflateRawSync } from "node:zlib";

type Packed = { commit: string; version: string; notes: string; file: string; size: number; sha256: string };
type Release = { version: string; artifacts: { file: string; url: string; size: number; sha256: string }[] };

const FEED = process.env.RELEASE_FEED ?? "https://releases.kayzel.com/romp";
const TARGET = "x86_64-pc-windows-gnu";
const root = join(import.meta.dir, "../..");
const out = join(root, "dist/windows");
const manifest = join(out, "publish.json");

const args = process.argv.slice(2);
const tested = args[0] === "--publish" ? (args[1] ?? "").toLowerCase() : null;
if (args.length > 2 || (args.length && tested === null)) throw Error(`Unknown option ${args.join(" ")}. The only one is --publish <SHA-256>`);
if (tested !== null && !/^[0-9a-f]{64}$/.test(tested)) throw Error("Name the SHA-256 of the ZIP you tested: --publish <SHA-256>");

const version = readFileSync(join(root, "Cargo.toml"), "utf8").match(/^version = "(.+)"$/m)?.[1] ?? "";
if (!/^\d+\.\d+\.\d+-kayzel\.[1-9]\d*$/.test(version)) throw Error(`${version} is not one of this fork's versions, such as 0.25.1-kayzel.3`);
if ((await $`git status --porcelain`.cwd(root).text()).trim()) throw Error("Commit or stash the changes in this checkout first");
const commit = (await $`git rev-parse HEAD`.cwd(root).text()).trim();

if (tested !== null) await publish(tested);
else await build();

async function build() {
	const notes = (await $`make --no-print-directory release-notes VERSION=${version}`.cwd(root).text()).trim();
	const name = `RomP-${version}-windows-x86_64`;
	const folder = join(out, name);
	rmSync(out, { recursive: true, force: true });
	mkdirSync(folder, { recursive: true });

	const settings: Record<string, string | undefined> = {
		...process.env,
		CC_x86_64_pc_windows_gnu: "x86_64-w64-mingw32-gcc-posix",
		CXX_x86_64_pc_windows_gnu: "x86_64-w64-mingw32-g++-posix",
		AR_x86_64_pc_windows_gnu: "x86_64-w64-mingw32-ar",
		CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER: "x86_64-w64-mingw32-gcc-posix",
	};
	// Paths to Linux libraries and secrets have no place in the Windows build.
	for (const key of ["CPATH", "CMAKE_PREFIX_PATH", "LIBRARY_PATH", "PKG_CONFIG_PATH", "RELEASE_TOKEN", "RELEASE_URL"]) delete settings[key];
	await $`cargo build --locked --release --workspace --target ${TARGET}`.cwd(root).env(settings);

	const built = join(process.env.CARGO_TARGET_DIR ?? join(root, "target"), TARGET, "release");
	for (const exe of ["romp.exe", "romp-runner.exe"]) copyFileSync(join(built, exe), join(folder, exe));
	// 14 is a group of icons. Without one, Windows shows a blank program wherever RomP isn't running.
	const parts = await $`objdump -p ${join(folder, "romp.exe")}`.text();
	if (!/Entry: ID: 0x0*e\b/.test(parts)) throw Error("romp.exe has no icon in it: see crates/romp-app/build.rs");
	for (const file of ["README.md", "LICENSE"]) copyFileSync(join(root, file), join(folder, file));
	cpSync(join(root, "crates/romp-app/shaders"), join(folder, "shaders"), { recursive: true });
	await addRuntime(folder);
	// RomP refuses an update with any other name at the top.
	const known = readFileSync(join(import.meta.dir, "files.txt"), "utf8").split("\n");
	const odd = readdirSync(folder, { withFileTypes: true }).map((e) => (e.isDirectory() ? `${e.name}/` : e.name)).filter((name) => !known.includes(name));
	if (odd.length) throw Error(`Add ${odd.join(", ")} to packaging/windows/files.txt. A RomP without that line refuses this update: see docs/releasing.md`);

	const file = `${name}.zip`;
	const path = join(out, file);
	const packedZip = zip(folder, name);
	writeFileSync(path, packedZip);
	await $`unzip -tq ${path}`;
	const check = join(out, "check");
	await $`unzip -q ${path} -d ${check}`;
	await $`diff -r ${folder} ${join(check, name)}`;
	rmSync(check, { recursive: true });
	rmSync(folder, { recursive: true });

	const packed: Packed = { commit, version, notes, file, size: packedZip.length, sha256: sha256(packedZip) };
	writeFileSync(`${path}.sha256`, `${packed.sha256}  ${file}\n`);
	writeFileSync(manifest, `${JSON.stringify(packed, null, 2)}\n`);
	console.log(`Packed ${path}\n${packed.size} bytes, SHA-256 ${packed.sha256}\nNothing was uploaded. Try the ZIP, then run this again with --publish ${packed.sha256}`);
}

async function addRuntime(folder: string) {
	const ours = /^(lib(gcc|stdc|winpthread|ssp|gomp|atomic)|mingw).*\.dll$/i;
	const queue = readdirSync(folder).filter((f) => f.endsWith(".exe"));
	for (let file = queue.pop(); file; file = queue.pop()) {
		const headers = await $`objdump -p ${join(folder, file)}`.text();
		for (const [, dll] of headers.matchAll(/DLL Name: (\S+)/g)) {
			if (!ours.test(dll!) || existsSync(join(folder, dll!))) continue;
			const source = (await $`x86_64-w64-mingw32-g++-posix -print-file-name=${dll}`.text()).trim();
			if (!existsSync(source)) throw Error(`${file} needs ${dll}, which MinGW does not have`);
			copyFileSync(source, join(folder, dll!));
			queue.push(dll!);
			console.log(`Added ${dll}`);
		}
	}
	if (!readdirSync(folder).some((f) => ours.test(f))) return;
	copyFileSync("/usr/share/doc/mingw-w64-x86-64-dev/copyright", join(folder, "MinGW-w64-LICENSE.txt"));
	copyFileSync("/usr/share/doc/gcc-mingw-w64-x86-64-posix-runtime/copyright", join(folder, "GCC-runtime-LICENSE.txt"));
}

function sha256(bytes: Uint8Array) {
	return new Bun.CryptoHasher("sha256").update(bytes).digest("hex");
}

/** A ZIP of `folder` under `top`. RomP is far below the 4 GiB and 65,535 files this format holds. */
function zip(folder: string, top: string): Buffer {
	const files = readdirSync(folder, { recursive: true, withFileTypes: true })
		.filter((e) => e.isFile())
		.map((e) => join(e.parentPath, e.name))
		.sort();
	const body: Buffer[] = [];
	const index: Buffer[] = [];
	let offset = 0;
	for (const path of files) {
		const data = readFileSync(path);
		const packed = deflateRawSync(data, { level: 9 });
		const name = Buffer.from(`${top}/${path.slice(folder.length + 1)}`);
		// What the local and the central header share: UTF-8 names, deflate, 1980-01-01, sizes.
		const shared = Buffer.alloc(26);
		shared.writeUInt16LE(20, 0);
		shared.writeUInt16LE(0x800, 2);
		shared.writeUInt16LE(8, 4);
		shared.writeUInt16LE(0x21, 8);
		shared.writeUInt32LE(crc32(data), 10);
		shared.writeUInt32LE(packed.length, 14);
		shared.writeUInt32LE(data.length, 18);
		shared.writeUInt16LE(name.length, 22);
		const central = Buffer.alloc(14);
		central.writeUInt32LE(offset, 10);
		index.push(Buffer.from("PK\x01\x02\x14\0", "latin1"), shared, central, name);
		body.push(Buffer.from("PK\x03\x04", "latin1"), shared, name, packed);
		offset += 30 + name.length + packed.length;
	}
	const directory = Buffer.concat(index);
	const end = Buffer.alloc(22);
	end.write("PK\x05\x06", "latin1");
	end.writeUInt16LE(files.length, 8);
	end.writeUInt16LE(files.length, 10);
	end.writeUInt32LE(directory.length, 12);
	end.writeUInt32LE(offset, 16);
	return Buffer.concat([...body, directory, end]);
}

/** Whether a branch on the server has `commit`. The local copy of its branches can be out of date. */
async function isPublic(commit: string) {
	const heads = (await $`git ls-remote --heads origin`.cwd(root).text()).split("\n").map((line) => line.split("\t")[0]!).filter(Boolean);
	for (const head of heads) {
		if ((await $`git merge-base --is-ancestor ${commit} ${head}`.cwd(root).quiet().nothrow()).exitCode === 0) return true;
	}
	return false;
}

async function publish(tested: string) {
	const url = process.env.RELEASE_URL?.replace(/\/$/, "");
	const token = process.env.RELEASE_TOKEN?.trim();
	if (!url || !/^(https:|http:\/\/localhost[:/])/.test(url) || !token) throw Error("Set RELEASE_URL to the https address that takes uploads and RELEASE_TOKEN to a publishing token");
	if (!existsSync(manifest)) throw Error("Build first: run this without --publish");
	const packed: Packed = JSON.parse(readFileSync(manifest, "utf8"));
	const path = join(out, basename(packed.file));
	if (packed.commit !== commit || packed.version !== version) throw Error("The files in dist/windows are from another commit. Build again");
	// Read only here, so what is checked is what goes up, whatever happens to the file.
	const body = readFileSync(path);
	if (body.length !== packed.size || sha256(body) !== packed.sha256) throw Error(`${packed.file} changed since it was built. Build again`);
	if (packed.sha256 !== tested) throw Error(`${packed.file} is not the ZIP you tested: its SHA-256 is ${packed.sha256}`);
	// The license promises everyone who gets the program its source.
	if (!(await isPublic(commit))) throw Error("Push this commit first, so its source is public before the program is");

	const headers = { Authorization: `Bearer ${token}` };
	const newest = await fetch(`${url}/stable/release.json`, { headers, redirect: "error" });
	if (newest.status === 200) {
		const last = ((await newest.json()) as Release).version;
		if (Bun.semver.order(last, version) >= 0) throw Error(`${last} is already out. Raise the version in Cargo.toml first`);
	} else if (newest.status !== 204) throw Error(`The release server answered ${newest.status}. For a first release, create the app: see docs/releasing.md`);

	// The server would replace a version that is out without a word.
	const refuseTaken = async () => {
		const app = await fetch(`${url}/app`, { headers, redirect: "error" });
		if (!app.ok) throw Error(`Asking which versions are out: HTTP ${app.status}`);
		const { releases } = (await app.json()) as { releases: { version: string }[] };
		if (releases.some((r) => r.version === version)) throw Error(`${version} is already on the server. Raise the version in Cargo.toml first`);
	};
	await refuseTaken();

	// The file goes up first and the record last, so the feed never names a file that isn't there.
	const put = await fetch(`${url}/${packed.file}`, { method: "PUT", headers, redirect: "error", body });
	if (!put.ok) throw Error(`Uploading ${packed.file}: HTTP ${put.status}`);
	await refuseTaken();
	const record = await fetch(`${url}/releases`, {
		method: "POST",
		headers: { ...headers, "Content-Type": "application/json" },
		redirect: "error",
		body: JSON.stringify({
			channel: "stable",
			version,
			notes: packed.notes,
			artifacts: [{ platform: "windows-x86_64", kind: "portable", file: packed.file, sha256: packed.sha256 }],
		}),
	});
	if (!record.ok) throw Error(`Recording the release: HTTP ${record.status}`);

	const shown = (await (await fetch(`${FEED}/stable/release.json`)).json()) as Release;
	const file = shown.artifacts.find((a) => a.file === packed.file);
	if (shown.version !== version || !file) throw Error(`The feed still shows ${shown.version}`);
	if (file.url !== `${FEED}/${version}/${packed.file}`) throw Error(`RomP will refuse ${file.url}: it only takes files from ${FEED}/${version}`);
	const served = new Uint8Array(await (await fetch(file.url)).arrayBuffer());
	if (sha256(served) !== packed.sha256) throw Error(`${file.url} is not the file that was uploaded`);
	console.log(`RomP ${version} is out: ${file.url}`);
}
