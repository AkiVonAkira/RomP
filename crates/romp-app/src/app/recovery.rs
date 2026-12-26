use super::{outside, Controller, GameFilter};
use crate::accounts::recovery::{self, Action, Decision, Recovery};
use crate::store::GameDetail;
use std::io;
use tr::tr;

impl Controller {
    fn recoveries(&self, only: Option<&GameDetail>) -> io::Result<Vec<Recovery>> {
        let (Some(root), Some(who)) = (self.save_root.borrow().clone(), self.account()) else {
            return Ok(Vec::new());
        };
        let Some(account) = &who.account else {
            return Ok(Vec::new());
        };
        let mut items = recovery::list(&root, account, only.map(|g| g.id))?;
        let data = crate::paths::data_dir();
        if data.join("lichii").is_dir() {
            let games = match only {
                Some(detail) => vec![detail.clone()],
                None => {
                    let store = self.shared.store.lock().unwrap();
                    store
                        .games(&GameFilter {
                            downloaded_only: true,
                            ..Default::default()
                        })
                        .iter()
                        .filter(|g| crate::lichii::plays(&g.platform_slug))
                        .filter_map(|g| store.game(g.id))
                        .collect()
                }
            };
            for detail in games {
                if !crate::lichii::plays(&detail.platform_slug) {
                    continue;
                }
                let Some(title) = detail
                    .local_path
                    .as_deref()
                    .and_then(|p| std::path::Path::new(p).file_name()?.to_str())
                    .and_then(crate::lichii::title_id)
                else {
                    continue;
                };
                let sources = recovery::switch_sources(&data, &title)?;
                if sources.is_empty() {
                    continue;
                }
                let home = outside::lichii_home(Some(&who))?;
                home.ensure_profile(std::time::SystemTime::now())?;
                if let Some(target) = home.saves_dir(&title) {
                    for source in sources {
                        match Recovery::new(&home.0, account, detail.id, source, target.clone()) {
                            Ok(Some(item)) => items.push(item),
                            Ok(None) => (),
                            Err(e) if only.is_none() => {
                                tracing::warn!("skipping game {}: {e}", detail.id);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
        }
        items.sort_by_key(|r| (r.id, r.decision != Decision::Choosing, r.decision.claimed()));
        Ok(items)
    }

    pub(super) fn choosing_save(&self, detail: &GameDetail) -> bool {
        if let Err(e) = crate::accounts::check_game(&self.save_dir(detail.id)) {
            self.game_status(detail.id, tr!("Could not check the saves. {e}", e));
            return true;
        }
        match self.recoveries(Some(detail)) {
            Ok(items) => items.iter().any(|r| r.decision == Decision::Choosing),
            Err(e) => {
                self.game_status(detail.id, tr!("Could not check the saves. {e}", e));
                true
            }
        }
    }

    fn save_dates(&self, id: i64, local: Option<i64>) -> String {
        let date = |ms: Option<i64>| {
            ms.and_then(crate::details::release_date)
                .unwrap_or_else(|| tr!("unknown"))
        };
        let local = date(local);
        let remote = date(self.shared.store.lock().unwrap().romm_played(id));
        tr!("On this PC: {local}. On RomM: {remote}.", local, remote)
    }

    pub(super) fn says_saves_apart(&self, detail: &GameDetail) {
        let Some(ui) = self.ui() else { return };
        ui.set_recovery_text("".into());
        ui.set_recovery_choice(false);
        ui.set_recovery_claimed(false);
        if let Some(who) = self.account().filter(|who| who.account.is_none()) {
            let first = crate::paths::server_saves_dir(&crate::paths::data_dir(), &self.server());
            let id = detail.id.to_string();
            let old = crate::accounts::apart(&first, &who).then(|| first.join(&id));
            if let Some(kept) = [old, Some(first.with_file_name(&id))]
                .into_iter()
                .flatten()
                .find(|p| p.is_dir())
            {
                let dates = self.save_dates(detail.id, recovery::modified(&kept).ok().flatten());
                let folder = kept.display().to_string();
                self.game_status(
                    detail.id,
                    tr!(
                        "{dates} Saves are set aside in {folder}. Connect to RomM to claim them.",
                        dates,
                        folder
                    ),
                );
            }
            return;
        }
        let items = match self.recoveries(Some(detail)) {
            Ok(items) => items,
            Err(e) => return self.game_status(detail.id, tr!("Could not check the saves. {e}", e)),
        };
        let Some(item) = items.first() else { return };
        let path = item.source.display().to_string();
        let dates = self.save_dates(detail.id, item.modified().ok().flatten());
        let mut notice = match item.decision {
            Decision::Unknown | Decision::Undone => tr!("{dates} RomP can't tell who made the saves in {path}.",dates,path),
            Decision::Choosing => tr!("{dates} This account already has saves for this game. The set-aside saves are in {path}.",dates,path),
            _ => tr!("You claimed the saves in {}.", path)
        };
        if item.copies().is_dir() {
            let folder = item.copies().display().to_string();
            notice.push(' ');
            notice.push_str(&tr!("Other copies are in {}.", folder));
        }
        ui.set_recovery_text(notice.into());
        ui.set_recovery_claimed(item.decision.claimed());
        ui.set_recovery_choice(item.decision == Decision::Choosing);
    }

    pub(super) fn change_claim(&self, action: Action, all: bool) {
        let Some(detail) = self.current_game() else {
            return;
        };
        if !self.can_modify_saves(detail.id) {
            return;
        }
        if !self.syncs.borrow().is_empty() {
            return self.game_status(
                detail.id,
                tr!("Still syncing your saves. Try again in a moment."),
            );
        }
        let result = self
            .recoveries((!all).then_some(&detail))
            .and_then(|items| {
                for item in items {
                    if match action {
                        Action::Claim => !item.decision.claimed(),
                        Action::Undo => item.decision.claimed(),
                        _ => item.decision == Decision::Choosing,
                    } {
                        self.apply_claim(&item, action)?;
                        if !all {
                            break;
                        }
                    }
                }
                Ok(())
            });
        self.show_save_slots(&detail);
        if let Err(e) = result {
            self.game_status(
                detail.id,
                tr!("Could not change which saves you use. {e}", e),
            );
        }
    }

    fn apply_claim(&self, item: &Recovery, action: Action) -> io::Result<()> {
        let decision = item.apply(action)?;
        let mut store = self.shared.store.lock().unwrap();
        if matches!(decision, Decision::Using { .. })
            || (action == Action::Undo && matches!(item.decision, Decision::Using { .. }))
        {
            store.reset_save_sync(item.id);
        }
        Ok(())
    }
}
