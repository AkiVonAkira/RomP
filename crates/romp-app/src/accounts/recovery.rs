use super::{inventory, lock, marker, names, owner, Account, Files, Marker, Owner, CLAIM, UNKNOWN};
use crate::swap::{self, New, Target};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Decision {
    #[default]
    Unknown,
    Undone,
    Choosing,
    Kept,
    Using {
        previous: Option<u64>,
    },
}

impl Decision {
    pub fn claimed(self) -> bool {
        !matches!(self, Self::Unknown | Self::Undone)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Claim,
    UseOlder,
    KeepCurrent,
    Undo,
}

#[derive(Clone, Debug)]
pub struct Recovery {
    pub id: i64,
    pub source: PathBuf,
    pub decision: Decision,
    root: PathBuf,
    target: PathBuf,
    account: Account,
    files: Files,
}

fn unknown(dir: &Path) -> io::Result<bool> {
    Ok(matches!(owner(dir)?, None | Some(Owner::Unknown { .. })))
}

pub fn list(root: &Path, account: &Account, only: Option<i64>) -> io::Result<Vec<Recovery>> {
    let parent = root.parent().unwrap();
    let mut list = Vec::new();
    let mut sources = vec![parent.to_path_buf()];
    for name in names(parent)? {
        let path = parent.join(&name);
        if (name == account.server || name.starts_with(&format!("{}-unknown-", account.server)))
            && path.is_dir()
            && unknown(&path)?
        {
            sources.push(path);
        }
    }
    for dir in sources {
        let ids = match only {
            Some(id) => vec![id],
            None => names(&dir)?
                .iter()
                .filter_map(|s| s.parse::<i64>().ok())
                .collect(),
        };
        for id in ids {
            let source = dir.join(id.to_string());
            match Recovery::new(root, account, id, source, root.join(id.to_string())) {
                Ok(Some(item)) => list.push(item),
                Ok(None) => (),
                Err(e) if only.is_none() => tracing::warn!("skipping game {id}: {e}"),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(list)
}

pub fn switch_sources(data: &Path, title: &str) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for name in names(data)? {
        if name != "lichii" && !name.starts_with("lichii-unknown-") {
            continue;
        }
        let path = data.join(name);
        if !unknown(&path)? {
            continue;
        }
        let root = crate::lichii::Home(path).save_root();
        for profile in names(&root)? {
            let source = root.join(profile).join(title);
            if source.is_dir() {
                found.push(source);
            }
        }
    }
    Ok(found)
}

pub fn modified(dir: &Path) -> io::Result<Option<i64>> {
    let files = inventory(dir)?;
    Ok(files
        .iter()
        .filter(|(p, s)| s.size > 0 && !p.starts_with("backup"))
        .map(|(_, s)| s.modified)
        .max()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64))
}

impl Recovery {
    pub fn new(
        root: &Path,
        account: &Account,
        id: i64,
        source: PathBuf,
        target: PathBuf,
    ) -> io::Result<Option<Self>> {
        if source.is_symlink() {
            return Err(io::Error::other(format!("{} is a link", source.display())));
        }
        if !source.is_dir() || source == target {
            return Ok(None);
        }
        let mark = marker(&source)?.unwrap_or_else(|| Marker::new(UNKNOWN));
        if mark.owner != UNKNOWN
            && !matches!(&mark.owner, Owner::Account(a) if a.is(account) && mark.decision.claimed())
        {
            return Ok(None);
        }
        let files = inventory(&source)?;
        if files.values().all(|s| s.size == 0) {
            return Ok(None);
        }
        Ok(Some(Self {
            id,
            source,
            decision: mark.decision,
            root: root.into(),
            target,
            account: account.clone(),
            files,
        }))
    }

    fn resume_key(&self) -> String {
        format!("{}-{}", self.account.server, self.account.id)
    }

    fn candidate(&self, mark: &Marker) -> PathBuf {
        mark.resume
            .get(&self.resume_key())
            .map_or_else(|| self.source.clone(), |n| self.archive(*n))
    }

    pub fn modified(&self) -> io::Result<Option<i64>> {
        let mark = marker(&self.source)?.unwrap_or_else(|| Marker::new(UNKNOWN));
        modified(&self.candidate(&mark))
    }

    pub fn copies(&self) -> PathBuf {
        self.root.join(".romp-recovery").join(self.id.to_string())
    }

    fn archive(&self, n: u64) -> PathBuf {
        self.copies().join(n.to_string())
    }

    pub fn apply(&self, action: Action) -> io::Result<Decision> {
        let parent = self.root.parent().unwrap();
        let _guard = lock(parent)?;
        swap::recover(parent)?;
        let changed = || io::Error::other("the saves changed. Open the game page again");
        let mut home = marker(&self.root)?.ok_or_else(changed)?;
        if !matches!(&home.owner,Owner::Account(a) if a.is(&self.account))
            || !home.playing.is_empty()
        {
            return Err(changed());
        }
        let mut mark = marker(&self.source)?.unwrap_or_else(|| Marker::new(UNKNOWN));
        if mark.decision != self.decision
            || self.files != inventory(&self.source)?
            || !(mark.owner == UNKNOWN
                || matches!(&mark.owner,Owner::Account(a) if a.is(&self.account)))
        {
            return Err(changed());
        }
        let candidate = self.candidate(&mark);
        let mut targets = Vec::new();
        let mut archive = || -> io::Result<Option<u64>> {
            let Some(contents) = contents(&self.target)? else {
                return Ok(None);
            };
            let mut n = 1;
            while self.archive(n).try_exists()? {
                n += 1;
            }
            targets.push(Target {
                path: self.archive(n),
                new: contents,
            });
            Ok(Some(n))
        };
        mark.owner = Owner::Account(self.account.clone());
        mark.decision = match (action, self.decision) {
            (Action::Claim, Decision::Unknown | Decision::Undone)
                if !inventory(&self.target)?.is_empty() =>
            {
                if identical(&candidate, &self.target)? {
                    Decision::Kept
                } else {
                    Decision::Choosing
                }
            }
            (Action::Claim, Decision::Unknown | Decision::Undone)
            | (Action::UseOlder, Decision::Choosing) => {
                let previous = archive()?;
                targets.push(Target {
                    path: self.target.clone(),
                    new: contents(&candidate)?.ok_or_else(changed)?,
                });
                Decision::Using { previous }
            }
            (Action::KeepCurrent, Decision::Choosing) => Decision::Kept,
            (Action::Undo, decision) if decision.claimed() => {
                if let Decision::Using { previous } = decision {
                    if let Some(n) = archive()? {
                        mark.resume.insert(self.resume_key(), n);
                    }
                    let new = match previous {
                        Some(n) => contents(&self.archive(n))?.ok_or_else(changed)?,
                        None => New::Nothing,
                    };
                    targets.push(Target {
                        path: self.target.clone(),
                        new,
                    });
                }
                mark.owner = UNKNOWN;
                Decision::Undone
            }
            _ => return Err(changed()),
        };
        targets.push(Target {
            path: self.source.join(CLAIM),
            new: New::File(serde_json::to_vec(&mark)?),
        });
        let rel = self
            .target
            .strip_prefix(&self.root)
            .map_err(|_| changed())?;
        if let Some(target) = targets.iter().find(|t| t.path == self.target) {
            home.files.retain(|p, _| !p.starts_with(rel));
            if let New::Copy(from, _) = &target.new {
                for (file, stamp) in inventory(from)? {
                    home.files.insert(rel.join(file), stamp);
                }
            }
            targets.push(Target {
                path: self.root.join(CLAIM),
                new: New::File(serde_json::to_vec(&home)?),
            });
        }
        swap::replace(parent, &targets)?;
        Ok(mark.decision)
    }
}

fn identical(a: &Path, b: &Path) -> io::Result<bool> {
    let saves = |dir: &Path| -> io::Result<Vec<PathBuf>> {
        Ok(inventory(dir)?
            .into_keys()
            .filter(|p| !p.starts_with("backup"))
            .collect())
    };
    let files = saves(a)?;
    if files.is_empty() || files != saves(b)? {
        return Ok(false);
    }
    for path in files {
        if std::fs::read(a.join(&path))? != std::fs::read(b.join(path))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn contents(dir: &Path) -> io::Result<Option<New>> {
    if !dir.try_exists()? {
        return Ok(None);
    }
    if dir.is_symlink() || swap::unfinished(dir) {
        return Err(io::Error::other("the save folder needs recovery"));
    }
    let mut paths = Vec::new();
    crate::azahar_saves::files_in(dir, &mut paths)?;
    let mut files = Vec::new();
    for path in paths {
        let rel = path.strip_prefix(dir).unwrap();
        if rel == Path::new(CLAIM) || rel == Path::new(".romp-lock") {
            continue;
        }
        files.push(rel.to_path_buf());
    }
    Ok((!files.is_empty()).then_some(New::Copy(dir.into(), files)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{enter, SignIn};
    use crate::swap::fault::{self, Kind};
    fn fixture(dir: &Path, url: &str) -> Recovery {
        let account = Account {
            server: crate::paths::server_key(url),
            id: 7,
            name: "Ann".into(),
        };
        let first = dir.join(&account.server);
        let source = first.join("3");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("game.srm"), b"save").unwrap();
        let who = SignIn::new(url, "test", Some(account.clone()));
        let root = enter(&first, &who).unwrap();
        list(&root, &account, None).unwrap().pop().unwrap()
    }

    #[test]
    fn claiming_or_undoing_after_a_kill_keeps_the_original_and_the_current_save() {
        for action in [Action::UseOlder, Action::Undo] {
            for step in 0..50 {
                let dir = tempfile::tempdir().unwrap();
                let mut item = fixture(dir.path(), "http://fixture/");
                std::fs::create_dir_all(&item.target).unwrap();
                let file = item.target.join("game.srm");
                std::fs::write(&file, b"current").unwrap();
                item.decision = item.apply(Action::Claim).unwrap();
                assert_eq!(item.decision, Decision::Choosing);
                if action == Action::Undo {
                    item.decision = item.apply(Action::UseOlder).unwrap();
                }
                let (_, hit) = fault::at(step, Kind::Crash, || item.apply(action));
                let who = SignIn::new("http://fixture/", "test", Some(item.account.clone()));
                let root = enter(&dir.path().join(&item.account.server), &who).unwrap();
                let again = list(&root, &item.account, None).unwrap().pop().unwrap();
                assert_eq!(
                    std::fs::read(item.source.join("game.srm")).unwrap(),
                    b"save"
                );
                if again.decision == item.decision {
                    again.apply(action).unwrap();
                }
                if action == Action::Undo {
                    assert_eq!(std::fs::read(file).unwrap(), b"current");
                } else {
                    assert_eq!(std::fs::read(file).unwrap(), b"save");
                    assert_eq!(
                        std::fs::read(item.archive(1).join("game.srm")).unwrap(),
                        b"current"
                    );
                }
                if !hit {
                    break;
                }
            }
        }
    }

    #[test]
    fn upgrade_identical_saves_need_no_choice() {
        let dir = tempfile::tempdir().unwrap();
        let item = fixture(dir.path(), "http://fixture/");
        std::fs::create_dir_all(&item.target).unwrap();
        std::fs::write(item.target.join("game.srm"), b"save").unwrap();
        assert_eq!(item.apply(Action::Claim).unwrap(), Decision::Kept);
    }

    #[test]
    fn upgrade_reclaim_latest_progress() {
        let dir = tempfile::tempdir().unwrap();
        let mut item = fixture(dir.path(), "http://fixture/");
        item.decision = item.apply(Action::Claim).unwrap();
        let file = item.target.join("game.srm");
        std::fs::write(&file, b"new progress").unwrap();
        item.decision = item.apply(Action::Undo).unwrap();
        item.apply(Action::Claim).unwrap();
        assert_eq!(std::fs::read(file).unwrap(), b"new progress");
    }

    #[test]
    fn upgrade_claim_preserves_dates() {
        let dir = tempfile::tempdir().unwrap();
        let mut item = fixture(dir.path(), "http://fixture/");
        let date = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1234567890);
        std::fs::File::options()
            .write(true)
            .open(item.source.join("game.srm"))
            .unwrap()
            .set_modified(date)
            .unwrap();
        item.files = inventory(&item.source).unwrap();
        item.apply(Action::Claim).unwrap();
        assert_eq!(
            std::fs::metadata(item.target.join("game.srm"))
                .unwrap()
                .modified()
                .unwrap(),
            date
        );
    }

    #[cfg(unix)]
    #[test]
    fn upgrade_link_affects_one_game_only() {
        let dir = tempfile::tempdir().unwrap();
        let item = fixture(dir.path(), "http://fixture/");
        let bad = item.source.with_file_name("4");
        std::fs::create_dir_all(&bad).unwrap();
        std::os::unix::fs::symlink("elsewhere", bad.join("link")).unwrap();
        assert_eq!(list(&item.root, &item.account, None).unwrap().len(), 1);
        assert!(list(&item.root, &item.account, Some(4))
            .unwrap_err()
            .to_string()
            .contains("link"));
    }

    #[test]
    fn empty_files_do_not_count_as_saves() {
        let dir = tempfile::tempdir().unwrap();
        let account = Account {
            server: "server-1".into(),
            id: 1,
            name: String::new(),
        };
        let old = dir.path().join("7");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("game.srm"), []).unwrap();
        assert!(list(&dir.path().join("server-1"), &account, None)
            .unwrap()
            .is_empty());
    }
}
