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
5. Publish those same files. The script refuses a ZIP that changed, a commit that isn't pushed, and a version that isn't newer than the one that is out:

   ```sh
   RELEASE_URL=https://<upload address>/romp RELEASE_TOKEN=<token> bun packaging/windows/release.ts --publish
   ```

The first release also needs the app on the release server: name `RomP`, slug `romp`, public, with a `stable` channel. Until then RomP says there is no release for this computer yet.

## What happens on the computer

RomP downloads into `.romp-update` in its own folder, then moves the old files to `.romp-update/old` and the new ones into place, `romp.exe` last. The old RomP waits until the new one has had its window open for two seconds. If the new one stops before that, the old files go back and the old RomP starts again. If the computer loses power halfway, the old RomP undoes the update the next time it starts.

To try an update without publishing one, point a development build at another feed with `ROMP_UPDATE_FEED=http://localhost:8080/romp`. Release builds ignore it.
