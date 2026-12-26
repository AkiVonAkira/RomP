use super::{inventory, lock, marker, names, owner, Account, Files, Marker, Owner, CLAIM, UNKNOWN};
use crate::romm::client::Client;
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
            if let Some(item) = Recovery::new(root, account, id, source, root.join(id.to_string()))?
            {
                list.push(item);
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

impl Recovery {
    pub fn new(
        root: &Path,
        account: &Account,
        id: i64,
        source: PathBuf,
        target: PathBuf,
    ) -> io::Result<Option<Self>> {
        if !source.is_dir() || source.is_symlink() || source == target {
            return Ok(None);
        }
        let mark = marker(&source)?.unwrap_or_else(|| Marker::new(UNKNOWN));
        if mark.owner != UNKNOWN
            && !matches!(&mark.owner, Owner::Account(a) if a.is(account) && mark.decision.claimed())
        {
            return Ok(None);
        }
        let files = inventory(&source)?;
        if files.is_empty() {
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
                Decision::Choosing
            }
            (Action::Claim, Decision::Unknown | Decision::Undone)
            | (Action::UseOlder, Decision::Choosing) => {
                let previous = archive()?;
                targets.push(Target {
                    path: self.target.clone(),
                    new: contents(&self.source)?.ok_or_else(changed)?,
                });
                Decision::Using { previous }
            }
            (Action::KeepCurrent, Decision::Choosing) => Decision::Kept,
            (Action::Undo, decision) if decision.claimed() => {
                if let Decision::Using { previous } = decision {
                    archive()?;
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
        if targets.len() > 1 {
            home.playing.insert(rel.into());
            home.save(&self.root)?;
        }
        swap::replace(parent, &targets)?;
        if home.playing.remove(rel) {
            home.files.retain(|p, _| !p.starts_with(rel));
            for (file, stamp) in inventory(&self.target)? {
                home.files.insert(rel.join(file), stamp);
            }
            home.save(&self.root)?;
        }
        Ok(mark.decision)
    }

    pub async fn proven(&self, client: &Client) -> bool {
        if self.decision != Decision::Unknown
            || self.account.server != crate::paths::server_key(client.base().as_str())
        {
            return false;
        }
        #[derive(Deserialize)]
        struct Upload {
            id: i64,
            rom_id: i64,
            user_id: Option<i64>,
            content_hash: Option<String>,
            file_size_bytes: Option<u64>,
        }
        let switch = self
            .root
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with("lichii"));
        let packed = if switch {
            let mut entries = Vec::new();
            for path in self.files.keys() {
                let Some(name) = crate::azahar_saves::name_inside(
                    self.source.parent().unwrap(),
                    &self.source.join(path),
                ) else {
                    return false;
                };
                let Ok(bytes) = std::fs::read(self.source.join(path)) else {
                    return false;
                };
                entries.push((name, bytes));
            }
            crate::azahar_saves::zip_files(&entries).ok().flatten()
        } else {
            None
        };
        for kind in ["saves", "states"] {
            let states = kind == "states";
            let candidates: Vec<_> = self
                .files
                .iter()
                .filter(|(path, stamp)| {
                    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                        return false;
                    };
                    let mut parts = path.iter();
                    if parts.any(|part| part == "backup")
                        && !parts
                            .next()
                            .and_then(|s| s.to_str())
                            .is_some_and(|s| s == "desmume" || s.parse::<u128>().is_ok())
                    {
                        return false;
                    }
                    stamp.size > 0
                        && if states {
                            name.ends_with(".state")
                        } else {
                            [".srm", ".dsv", ".sav", ".ps2", ".pure.zip", "-saves.zip"]
                                .iter()
                                .any(|ext| name.ends_with(ext))
                        }
                })
                .collect();
            let zip = packed.as_deref().filter(|_| !states);
            if candidates.is_empty() && zip.is_none() {
                continue;
            }
            let url = format!("/api/{kind}");
            let Ok(uploads) = client
                .get_json::<Vec<Upload>>(&url, &[("rom_id", self.id.to_string())])
                .await
            else {
                continue;
            };
            let mut downloads = Vec::new();
            for upload in uploads
                .into_iter()
                .filter(|u| u.rom_id == self.id && u.user_id.is_none_or(|id| id == self.account.id))
            {
                if let Some(hash) = upload.content_hash.as_deref().filter(|h| !h.is_empty()) {
                    if zip.is_some_and(|bytes| crate::saves::has_hash(bytes, hash))
                        || candidates.iter().any(|(path, _)| {
                            std::fs::read(self.source.join(path))
                                .is_ok_and(|bytes| crate::saves::has_hash(&bytes, hash))
                        })
                    {
                        return true;
                    }
                } else if zip.is_some()
                    || candidates.iter().any(|(_, stamp)| {
                        upload.file_size_bytes.is_none_or(|size| size == stamp.size)
                    })
                {
                    downloads.push(upload.id);
                }
            }
            for id in downloads {
                let req = client.request(reqwest::Method::GET, &format!("{url}/{id}/content"));
                if let Ok((bytes, _)) = client.save_bytes(req, None).await {
                    if zip.is_some_and(|here| {
                        crate::saves::content_hash(here) == crate::saves::content_hash(&bytes)
                    }) || candidates.iter().any(|(path, stamp)| {
                        stamp.size == bytes.len() as u64
                            && std::fs::read(self.source.join(path))
                                .is_ok_and(|local| local == bytes)
                    }) {
                        return true;
                    }
                }
            }
        }
        false
    }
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
        files.push((rel.to_path_buf(), std::fs::read(&path)?));
    }
    Ok((!files.is_empty()).then_some(New::Folder(files)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{enter, SignIn};
    use crate::swap::fault::{self, Kind};
    use wiremock::{
        matchers::{header, path, query_param, query_param_is_missing},
        Mock, MockServer, ResponseTemplate,
    };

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
        let root = enter(&first, &who).unwrap().unwrap();
        list(&root, &account, None).unwrap().pop().unwrap()
    }

    #[tokio::test]
    async fn only_an_upload_for_this_user_and_game_is_proof_and_size_alone_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let item = fixture(dir.path(), &server.uri());
        let client = Client::new(server.uri().parse().unwrap()).with_token("test".into());
        let hash = crate::saves::md5_hex(b"save");
        for (body, expected) in [("else", false), ("save", true)] {
            Mock::given(path("/api/saves"))
                .and(query_param("rom_id", "3"))
                .and(header("Authorization", "Bearer test"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id":1,"rom_id":2,"content_hash":hash},
                    {"id":2,"rom_id":3,"user_id":9,"content_hash":hash},
                    {"id":3,"rom_id":3,"user_id":7,"file_size_bytes":7},
                    {"id":4,"rom_id":3,"user_id":7,"file_size_bytes":4}
                ])))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(path("/api/saves/4/content"))
                .and(header("Authorization", "Bearer test"))
                .and(query_param_is_missing("optimistic"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .expect(1)
                .mount(&server)
                .await;
            assert_eq!(item.proven(&client).await, expected);
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
            server.verify().await;
            server.reset().await;
        }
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
                let root = enter(&dir.path().join(&item.account.server), &who)
                    .unwrap()
                    .unwrap();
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
}
