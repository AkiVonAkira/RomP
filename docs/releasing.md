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

RomP downloads into `.romp-update` in its own folder, checks and unpacks the ZIP there, and quits. A copy of it in `.romp-update/helper` first puts every old file in `.romp-update/old` and notes in `.romp-update/pending.json` that they are all there. Nothing changes that folder afterwards. Only then does it replace the files, `romp.exe` last. Each file is replaced in one step, so `romp.exe` and the libraries it loads are there at any moment. After each one, the copy checks that the file in place has the SHA-256 the update had when it was unpacked. If a virus scanner took one away, the update is undone.

The copy starts the new RomP and waits until its window has been open for two seconds and it has said which version it is. If it stops before that, is another version than the feed said, or a file of the update is gone or changed by then, the copy closes it, the old files go back and the old RomP starts again.

If the copy itself is stopped, by a power cut or the task manager, the next RomP that starts reads how far it came:

- The version the feed named, when every file of the update is in place and RomP can write to its folder, opens. Once its window has been open for two seconds, it ends the update. Only then do the old files go.
- Any other version, the old one or a wrong one, starts a copy of the old RomP that puts the old files back. So does the version the feed named when a file is missing or another one, the disk is full, or an undo has begun.

A RomP that is started while a copy puts the old files back closes again, and the copy opens the old RomP when it is done.

If the old files can't be put back, for example because the disk is full, no RomP opens. A message says where the old files are, and each start tries again.

Two cases need a person: that message keeps coming back, or the copy was stopped after `romp.exe` was replaced and the new `romp.exe` does not start at all. Put the old files back by hand:

1. Close every RomP window, and end any `romp.exe` in the task manager.
2. Open the folder RomP is in, then `.romp-update`, then `old`.
3. Copy everything in `old` into the folder RomP is in, and replace the files there.
4. Delete the `.romp-update` folder and start `romp.exe`.

Don't delete `.romp-update` before step 3. Games, saves and settings are not in it.

RomP does not update itself, or clean up after an update, when its data folder is inside `.romp-update` or `.romp-update` is inside its data folder, also through links. That is so when RomP was unzipped inside its data folder, or `ROMP_DATA_DIR` is the folder RomP is in. The log says so, and RomP offers the download instead.

Another RomP window that stays open keeps `romp.exe` in use. The update is then undone after 15 seconds, and RomP says so.

To try an update without publishing one, point a development build at another feed with `ROMP_UPDATE_FEED=http://localhost:8080/romp`. Release builds ignore it.
