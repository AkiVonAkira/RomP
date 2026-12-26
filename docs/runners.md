# Runners and native ports

RomP starts some games as programs of their own instead of in its built-in player. Lichii
plays `switch` and `switch-2` games with no setup. For any other program, use one of these
two files.

## runners.toml

Put `runners.toml` in RomP's data folder (`ROMP_DATA_DIR`, or `%LOCALAPPDATA%\Romp` on
Windows). Each `[platform.<slug>]` table names the program for one RomM platform. A table
for `switch` replaces Lichii. RomP reads the file each time a game starts.

```toml
[platform.ps4]
name = "shadPS4"
exe = "C:/Emulators/shadPS4/shadPS4.exe"
args = ["-g", "{rom}"]
saves = "C:/Emulators/shadPS4/user/savedata/1/{game_id}"

[platform.switch]
exe = { windows = "C:/Emulators/Eden/eden.exe", linux = "/opt/eden/eden.AppImage" }
args = ["-f", "-g", "{rom}"]
saves = "C:/Users/me/AppData/Roaming/eden/nand/user/save/0000000000000000/<profile>/{game_id}"
```

| Key | Default | Meaning |
| --- | --- | --- |
| `exe` | required | The program's path, or a bare name to look up on `PATH`. A table can give `windows`, `linux`, `macos` and `default`. |
| `args` | `["{rom}"]` | The program's arguments. |
| `cwd` | the program's folder | The folder the program starts in. |
| `saves` | none | A path or a list of paths to sync with RomM. A relative path is inside `{rom_dir}`. `save_path` is the same key. |
| `unpack` | `false` | Unpack a downloaded `.zip` or `.7z` first. `{rom}` is then the unpacked folder. |
| `name` | the program's file name | The name RomP shows. |

These placeholders work in `exe`, `args`, `cwd` and `saves`:

- `{rom}`: the file or folder RomP downloaded.
- `{rom_dir}`: the folder that holds it.
- `{save_dir}`: RomP's own save folder for the game.
- `{game_id}`: the 16-digit title ID or PlayStation serial in brackets in the file name, such
  as `[0100ABCD12345000]` or `[CUSA00900]`. Without one, RomM's ID for the game.
- `{exe_dir}`: the program's folder.

## romp-port.toml

A native port, such as Ship of Harkinian, can carry its own `romp-port.toml` in its folder
on RomM. RomP reads it for games on the `ports`, `win`, `pc`, `windows`, `linux` and `mac`
platforms when `runners.toml` has no entry for the platform. Games on those platforms show
Play, and their `.zip` and `.7z` downloads are unpacked when they arrive.

```toml
name = "Ship of Harkinian"
exe = { windows = "soh.exe", linux = "soh.appimage" }
args = []
saves = ["Save", "shipofharkinian.json"]
```

Every path is relative to the folder that holds `romp-port.toml`, and none can leave it.
That folder can be up to three folders deep in the game.

## Saves

RomP packs every path in `saves` into one zip and syncs it with RomM as the game's in-game
save. It syncs before the game starts and after it closes. When the two copies differ, RomP
asks which one to keep. Downloading a save replaces each path the zip holds and leaves other
paths alone.
