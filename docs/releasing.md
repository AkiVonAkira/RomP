# Releasing Kayzel's version of RomP

RomP checks `https://releases.kayzel.com/romp/stable/release.json` once a day. It offers the release there when its version is newer and it has a file for the computer, and it checks that file's size and SHA-256 before anything is replaced.

## Versions

`0.25.1-kayzel.3` is the original RomP 0.25.1 with this fork's changes, build 3. RomP compares the original version first and then the build:

- Raise the build for each release on the same original version: `0.25.1-kayzel.4`.
- Start at 1 again after merging a newer original version: `0.26.0-kayzel.1`.

The first two builds were `0.25.1-private.1` and `0.25.1-private.2`. They count as builds 1 and 2, and they can't update themselves. Whoever has one quits RomP, unzips a newer version to a new folder and starts it from there, once. RomP keeps games, saves and settings outside the program folder, so they stay.

RomP ignores any version without `kayzel` in it, so an original release can't replace this one.

## A release

1. Set the version in `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, and add its section to `CHANGELOG.md`. That section becomes the release's notes.
2. Run `make check`, then commit and push.
3. Build on Linux. This makes the ZIP, its `.sha256` and `publish.json` in `dist/windows`, and uploads nothing:

   ```sh
   bun packaging/windows/release.ts
   ```

4. Unzip it on Windows, start it and play a game.
5. Publish that same ZIP. The script builds nothing here. It refuses a ZIP with another SHA-256, a commit no branch on GitHub has, and a version that isn't newer than the one that is out:

   ```sh
   RELEASE_URL=https://<upload address>/romp RELEASE_TOKEN=<token> bun packaging/windows/release.ts --publish <SHA-256 of the ZIP you tried>
   ```

The release server does not refuse a version it already has: publishing the same version again replaces its record and its file. The script asks which versions are out before it uploads and again before it records the release, and stops when this one is among them. Publish from one place at a time, as two runs at the same moment could both pass.

RomP only takes an update whose ZIP holds the names in `packaging/windows/files.txt`, so a ZIP can't put a `saves` folder over someone's own. The list is part of the RomP that is already installed. To ship a new name at the top of the ZIP, first release a version that only adds it to the list, and the file itself in the next one.

The first release also needs the app on the release server: name `RomP`, slug `romp`, public, with a `stable` channel. Until then RomP says there is no release for this computer yet.

## What happens on the computer

RomP downloads into `.romp-update` in its own folder, checks and unpacks the ZIP there, and quits. A copy of it in `.romp-update/helper` then replaces the files, `romp.exe` last, and keeps the old ones in `.romp-update/old`. Each file is replaced in one step, so `romp.exe` and the libraries it loads are there at any moment.

The copy starts the new RomP and waits until its window has been open for two seconds and it has said which version it is. If it stops before that, or is another version than the feed said, the old files go back and the old RomP starts again. If the computer loses power halfway, the old RomP undoes the update the next time it starts.

Another RomP window that stays open keeps `romp.exe` in use. The update is then undone after 15 seconds, and RomP says so.

To try an update without publishing one, point a development build at another feed with `ROMP_UPDATE_FEED=http://localhost:8080/romp`. Release builds ignore it.
