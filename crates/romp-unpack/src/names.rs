//! Which names in an archive can be unpacked.
use std::io;
use std::path::{Component, Path, PathBuf};

/// Whether names that differ only in letter case are one file here.
pub(crate) const ANY_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// The place `rel` of the entry `name`, or why it can't be unpacked. Backslashes, drive letters
/// and device names are refused everywhere. A sign such as `?` and a dot or space at the end are
/// refused on Windows alone, as honest sets have them and the other systems can write them.
pub(crate) fn place(name: &str, rel: &Path, windows: bool) -> io::Result<PathBuf> {
    let refused = |why: &str| Err(refusal(name, why));
    if rel.to_str().is_none() {
        return refused("its name is not readable text");
    }
    // Asked of the name in the archive, as a path is taken apart another way on each system.
    if name.contains('\\') {
        return refused("its name has a backslash, which is a folder on Windows and not elsewhere");
    }
    let drive = |part: &str| {
        let mut start = part.chars();
        start.next().is_some_and(|c| c.is_ascii_alphabetic()) && start.next() == Some(':')
    };
    if name.split('/').any(drive) {
        return refused("its name starts with a drive letter");
    }
    let mut place = PathBuf::new();
    for part in rel.components() {
        let part = match part {
            Component::Normal(part) => part.to_str().unwrap_or_default(),
            Component::CurDir => continue,
            _ => return refused("it would land outside the game's folder"),
        };
        place.push(part);
        if windows && part.ends_with(['.', ' ']) {
            return refused("a name ends in a dot or a space, which Windows drops");
        }
        if is_device(part) {
            return refused("Windows keeps that name for a device");
        }
        if windows && part.contains(|c: char| c < ' ' || "<>:\"|?*".contains(c)) {
            return refused("its name has a sign Windows doesn't allow in names");
        }
    }
    if place.as_os_str().is_empty() {
        return refused("it has no name");
    }
    Ok(place)
}

pub(crate) fn refusal(name: &str, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("the archive holds \"{name}\", which can't be unpacked: {why}"),
    )
}

/// How a place is told from the others: two entries for one would end up as one file.
pub(crate) fn told_apart_by(rel: &Path, any_case: bool) -> String {
    let text = rel.to_string_lossy();
    if any_case {
        text.to_lowercase()
    } else {
        text.into_owned()
    }
}

/// Windows opens these as devices, whatever follows a dot.
fn is_device(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|port| {
        let mut rest = stem.strip_prefix(port).unwrap_or_default().chars();
        matches!(
            rest.next(),
            Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
        ) && rest.next().is_none()
    });
    numbered || matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_windows_cannot_write_or_that_leave_the_folder_are_refused() {
        let refused = [
            ("CON", "device"),
            ("disc/nul.bin", "device"),
            ("Aux.tar.gz", "device"),
            ("com1/track.bin", "device"),
            ("disc\\track.bin", "backslash"),
            ("..\\track.bin", "backslash"),
            ("C:/track.bin", "drive letter"),
            ("c:track.bin", "drive letter"),
            ("../track.bin", "outside"),
            ("a/../../track.bin", "outside"),
            ("/etc/track.bin", "outside"),
            ("", "no name"),
        ];
        for windows in [false, true] {
            for (name, why) in refused {
                let error = place(name, Path::new(name), windows)
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(why), "{error}");
                assert!(error.contains(&format!("\"{name}\"")), "{error}");
            }
            for name in [
                "Contra (USA).nes",
                "Vol. 1/track 01.bin",
                "...And Justice/.hidden",
                "./Game/track 01.bin",
                "COM10.bin",
                "Null.iso",
                "\u{30bc}\u{30eb}\u{30c0}.sfc",
            ] {
                assert!(place(name, Path::new(name), windows).is_ok(), "{name}");
            }
        }
        for name in [
            "What's up?.bin",
            "Zelda: Hack.sfc",
            "Q*bert.nes",
            "E.V.O./track.bin",
            "track.bin ",
        ] {
            assert!(place(name, Path::new(name), false).is_ok(), "{name}");
            assert!(place(name, Path::new(name), true).is_err(), "{name}");
        }
    }
}
