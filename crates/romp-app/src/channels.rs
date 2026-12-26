use crate::romm::client::{Client, Error};
use crate::romm::snapshots::{
    Channel, Manifest, ManifestSave, Part, Pushed, Snapshot, SnapshotSave,
};
use crate::saves::{card_game, is_card, is_zip, owns, present, GameSaves, STATE_SLOTS};
use crate::store::{ChannelRecord, SyncStore};
use std::collections::BTreeMap;
use tr::tr;

/// How RomM converts a cut card for one of RomP's card cores. From sigil's layout rows
/// (`src/save_layout.c`), which RomM resolves `core` against in `adapters/services/sigil_restore.py`.
struct CardLayout {
    romp_core: &'static str,
    /// The layout id RomM takes as `core`.
    core: &'static str,
    /// Where, under a save root, that layout keeps the card a merge goes into (`container_path`).
    /// `{stem}` is the channel file's stem (see `channel_stem`). Unset, pcsx2's options give the
    /// card every game shares, which is the same card format as RomP's own.
    container_path: &'static str,
    /// The extension of the single file a conversion answers with when it is the card.
    extension: &'static str,
    /// Options for a conversion with no card here: RomM refuses to convert into a card every game
    /// shares (`SharedContainerRequired`), and these make the layout's card this game's own.
    /// PlayStation's layouts keep a per-game `{stem}.srm` by default.
    own_card: &'static [(&'static str, &'static str)],
}

const PCSX2_OWN_CARD: &[(&str, &str)] = &[("pcsx2_shared_memory_cards", "disabled")];

const CARD_LAYOUTS: [CardLayout; 4] = [
    CardLayout {
        romp_core: "mednafen_psx_hw",
        core: "mednafen_psx_hw",
        container_path: "{stem}.srm",
        extension: "srm",
        own_card: &[],
    },
    CardLayout {
        romp_core: "swanstation",
        core: "swanstation",
        container_path: "{stem}.srm",
        extension: "srm",
        own_card: &[],
    },
    CardLayout {
        romp_core: "pcsx2",
        core: "pcsx2",
        container_path: "Mcd001.ps2",
        extension: "ps2",
        own_card: PCSX2_OWN_CARD,
    },
    CardLayout {
        romp_core: "armsx2",
        core: "pcsx2",
        container_path: "Mcd001.ps2",
        extension: "ps2",
        own_card: PCSX2_OWN_CARD,
    },
];

/// The `{stem}` RomM's layouts name a game's files by: sigil's `sigil_content_stem`
/// (`src/save_unit.c`) of the channel file's name, which RomM passes as the content path
/// (`_content_path` in `handler/snapshots/restore.py`). That is the name after any `#`, `/` or `\`,
/// less its last extension unless the name starts with the dot: `Crash (USA).cue` gives
/// `Crash (USA)`, so the card is `Crash (USA).srm`. Without the name, the file RomP started.
fn channel_stem(game: &GameSaves) -> String {
    let Some(name) = game.channel_file_name.as_deref() else {
        return game.state_base.clone();
    };
    let name = name.rsplit('#').next().unwrap_or(name);
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match name.rfind('.') {
        Some(dot) if dot > 0 => name[..dot].to_string(),
        _ => name.to_string(),
    }
}

/// `SAVE_SLOT_MAX_LENGTH` in RomM's `backend/models/assets.py`; the server refuses longer labels.
const LABEL_MAX_CHARS: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Item {
    Save,
    State(String),
}

#[derive(Debug, Default, PartialEq)]
pub struct Decision {
    pub take: Vec<Item>,
    pub push: Vec<Item>,
    pub conflicts: Vec<Item>,
}

/// One side's content: the save's hash and each of RomP's slots' hashes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Content {
    pub save: Option<String>,
    pub states: BTreeMap<String, String>,
}

fn all_items() -> Vec<Item> {
    std::iter::once(Item::Save)
        .chain(STATE_SLOTS.iter().map(|s| Item::State(s.to_string())))
        .collect()
}

fn value<'a>(content: &'a Content, item: &Item) -> Option<&'a str> {
    match item {
        Item::Save => content.save.as_deref(),
        Item::State(slot) => content.states.get(slot).map(String::as_str),
    }
}

/// Three-way, so an item moves only from the side that changed it since the held snapshot.
/// `held_remote` and `held_local` differ only in the save (clock-only saves).
pub fn decide(
    held_remote: &Content,
    held_local: &Content,
    here: &Content,
    current: &Content,
) -> Decision {
    let mut out = Decision::default();
    for item in all_items() {
        let (mine, theirs) = (value(here, &item), value(current, &item));
        if mine == theirs {
            continue;
        }
        // A missing save always comes back. Only states can be deleted.
        match (
            mine != value(held_local, &item),
            theirs != value(held_remote, &item),
        ) {
            _ if item == Item::Save && mine.is_none() => out.take.push(item),
            _ if item == Item::Save && theirs.is_none() => out.push.push(item),
            (false, false) => {}
            (false, true) => out.take.push(item),
            (true, false) => out.push.push(item),
            (true, true) => out.conflicts.push(item),
        }
    }
    out
}

/// Without a held record neither side can prove that its differing copy is newer.
pub fn decide_adoption(here: &Content, current: &Content) -> Decision {
    let empty = Content::default();
    decide(&empty, &empty, here, current)
}

/// Absence here can mean a resume state was retired when its save changed.
fn merged_bank(
    current: &BTreeMap<String, String>,
    here: &BTreeMap<String, String>,
    push: &[Item],
) -> BTreeMap<String, String> {
    let mut bank = current.clone();
    for item in push {
        if let Item::State(slot) = item {
            match here.get(slot) {
                Some(hash) => bank.insert(slot.clone(), hash.clone()),
                None => bank.remove(slot),
            };
        }
    }
    bank
}

fn cut(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub fn channel_label(variant: Option<&str>) -> String {
    cut(variant.unwrap_or("default"), LABEL_MAX_CHARS)
}

pub fn own_line_label(label: &str, save_emulator: &str) -> String {
    let suffix = format!(" (RomP {save_emulator})");
    let room = LABEL_MAX_CHARS.saturating_sub(suffix.chars().count());
    format!("{}{suffix}", cut(label, room))
}

/// Own channels only, matched on label without case; the oldest wins, and the first among equals.
pub fn pick_channel<'a>(channels: &'a [Channel], label: &str) -> Option<&'a Channel> {
    let wanted = label.to_lowercase();
    channels
        .iter()
        .filter(|c| c.is_own && c.label.to_lowercase() == wanted)
        .reduce(|best, c| {
            if c.created_at < best.created_at {
                c
            } else {
                best
            }
        })
}

/// RomP syncs only its own emulator's saves, so a channel whose current is another's is left.
pub fn another_emulators(current: Option<&Snapshot>, save_emulator: &str, card_game: bool) -> bool {
    let Some(save) = current.and_then(|s| s.save.as_ref()) else {
        return false;
    };
    if is_neutral(save) && !card_game {
        return true;
    }
    match save.emulator.as_deref().or(save.core.as_deref()) {
        Some(tag) => !owns(save_emulator, Some(tag)),
        None => false,
    }
}

fn is_neutral(save: &SnapshotSave) -> bool {
    save.format
        .as_deref()
        .is_some_and(|f| f.eq_ignore_ascii_case("neutral"))
}

fn is_card_game(game: &GameSaves) -> bool {
    card_game(&game.platform_slug, &game.save_file)
}

pub fn content_of(snapshot: Option<&Snapshot>, core: &str) -> Content {
    let Some(snapshot) = snapshot else {
        return Content::default();
    };
    let states = snapshot
        .states
        .get(core)
        .map(|slots| {
            slots
                .iter()
                .filter(|(slot, _)| STATE_SLOTS.contains(&slot.as_str()))
                .map(|(slot, s)| (slot.clone(), s.content_hash.clone().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    Content {
        save: snapshot.save.as_ref().and_then(|s| s.content_hash.clone()),
        states,
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Session<'a> {
    pub hardcore: bool,
    pub core_version: Option<&'a str>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChannelConflict {
    pub channel_id: String,
    pub snapshot_id: Option<i64>,
    pub here: Content,
    pub hardcore: bool,
    pub server_at: Option<String>,
    pub local_at: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    InSync,
    Uploaded,
    Downloaded,
    Conflict(ChannelConflict),
    Unreadable,
    /// The old sync's save conflict, asked with the old prompt before the channel is touched.
    OldConflict(crate::saves::SramConflict),
    /// RomM knows no file by `channel_file_id`, as when it was kept from another server.
    UnknownFile,
}

/// RomM refuses a part whose bytes do not hash to the manifest's value (`_store_part` in
/// `handler/snapshots/write.py`), and its `compute_content_hash` counts bytes as a zip only when
/// the archive starts at the first byte. An emulator state can end with a zip after data of its
/// own, which `saves::content_hash` would hash as a zip.
fn romm_hash(bytes: &[u8]) -> String {
    if is_zip(bytes) {
        crate::saves::content_hash(bytes)
    } else {
        crate::saves::md5_hex(bytes)
    }
}

/// A version 4 UUID, which RomM takes as the id of a channel the first push makes.
fn new_channel_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("system random numbers");
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The channel a game syncs through: one RomM lists, or a new one the first push makes.
struct Target {
    id: String,
    label: String,
    current: Option<Snapshot>,
}

fn sync_label(channels: &[Channel], game: &GameSaves) -> String {
    let first = channel_label(game.variant.as_deref());
    let own_line = own_line_label(&first, &game.save_emulator);
    let first_current = pick_channel(channels, &first).and_then(|c| c.current.as_ref());
    // Once RomP has its own line it stays there, even if the first channel's save is ours again.
    if pick_channel(channels, &own_line).is_some()
        || another_emulators(first_current, &game.save_emulator, is_card_game(game))
    {
        own_line
    } else {
        first
    }
}

pub fn compatible_channel(channel: &Channel, game: &GameSaves) -> bool {
    channel.is_own
        && !channel.is_hardcore
        && !channel.current.as_ref().is_some_and(|s| s.is_hardcore)
        && !another_emulators(
            channel.current.as_ref(),
            &game.save_emulator,
            is_card_game(game),
        )
}

pub fn selected_channel<'a>(listed: &'a [Channel], game: &GameSaves) -> Option<&'a Channel> {
    match &game.playthrough {
        Some(id) => listed
            .iter()
            .find(|c| c.id == *id && compatible_channel(c, game)),
        None => pick_channel(listed, &sync_label(listed, game)),
    }
}

async fn find_channel(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    file_id: i64,
) -> Result<Target, Error> {
    let channels = client.channels(file_id, device_id).await?;
    Ok(match selected_channel(&channels, game) {
        Some(c) => Target {
            id: c.id.clone(),
            label: c.label.clone(),
            current: c.current.clone(),
        },
        None if game.playthrough.is_some() => {
            return Err(Error::Decode(tr!(
                "This playthrough is no longer available on RomM."
            )))
        }
        None => Target {
            id: unpushed_channel(store, game, &channels)?.unwrap_or_else(new_channel_id),
            label: sync_label(&channels, game),
            current: None,
        },
    })
}

/// The id a sync that had nothing to push recorded, so the next sync does not take the channel
/// for another and adopt it again. One RomM lists is never taken: it may be another emulator's.
fn unpushed_channel(
    store: &SyncStore,
    game: &GameSaves,
    listed: &[Channel],
) -> Result<Option<String>, Error> {
    let record = held_record(store, game)?;
    Ok(record
        .filter(|r| r.held_snapshot_id.is_none() && !listed.iter().any(|c| c.id == r.channel_id))
        .map(|r| r.channel_id))
}

fn held_record(store: &SyncStore, game: &GameSaves) -> Result<Option<ChannelRecord>, Error> {
    store
        .with(|store| store.channel_record(game.rom_id, game.record_variant(), &game.save_emulator))
}

/// RomP's save and state files for a game, read once for each sync: what it decides on is what
/// it sends and records. A file that changes meanwhile is a change for the next sync.
struct Local {
    save: Option<Vec<u8>>,
    states: BTreeMap<String, Vec<u8>>,
}

impl Local {
    fn read(game: &GameSaves) -> Result<Local, Error> {
        let save = present(game, crate::saves::read_save(game))?;
        let dir = game.states_dir();
        let mut states = BTreeMap::new();
        for slot in STATE_SLOTS {
            if let Some(bytes) = present(game, std::fs::read(dir.join(format!("{slot}.state"))))? {
                states.insert(slot.to_string(), bytes);
            }
        }
        Ok(Local { save, states })
    }

    fn content(&self) -> Content {
        Content {
            save: self.save.as_deref().map(romm_hash),
            states: self
                .states
                .iter()
                .map(|(slot, bytes)| (slot.clone(), romm_hash(bytes)))
                .collect(),
        }
    }
}

fn load_record(
    store: &SyncStore,
    game: &GameSaves,
    channel_id: &str,
) -> Result<ChannelRecord, Error> {
    let found = held_record(store, game)?;
    if let Some(record) = &found {
        if record.channel_id == channel_id {
            return Ok(record.clone());
        }
        // What was held on another channel says nothing about this one.
        store.with(|store| {
            store.delete_channel_record(game.rom_id, game.record_variant(), &game.save_emulator);
        })?;
    }
    Ok(ChannelRecord {
        channel_id: channel_id.to_string(),
        ..ChannelRecord::default()
    })
}

fn save_record(store: &SyncStore, game: &GameSaves, record: &ChannelRecord) -> Result<(), Error> {
    #[cfg(test)]
    crate::swap::fault::step(crate::swap::fault::Step::Write)
        .map_err(|e| Error::Refused(e.to_string()))?;
    store.with(|store| {
        store.set_channel_record(
            game.rom_id,
            game.record_variant(),
            &game.save_emulator,
            record,
        );
    })
}

const ABSENT: &str = "absent:";

/// Marks a state RomM still has and this device doesn't. The resume state goes when a save is
/// taken, as the old save made it, and that is no deletion to send, no reason to ask, and no
/// reason to bring the old one back.
fn absent(hash: &str) -> String {
    format!("{ABSENT}{hash}")
}

fn held_contents(record: &ChannelRecord, core: &str) -> (Content, Content) {
    let mut remote = Content {
        save: record.held_save_hash.clone(),
        ..Content::default()
    };
    let mut local = Content {
        save: record.local_save_hash.clone(),
        ..Content::default()
    };
    for (slot, hash) in record.states.get(core).into_iter().flatten() {
        let there = hash.strip_prefix(ABSENT);
        if there.is_none() {
            local.states.insert(slot.clone(), hash.clone());
        }
        let there = there.unwrap_or(hash).to_string();
        remote.states.insert(slot.clone(), there);
    }
    (remote, local)
}

fn set_slot(record: &mut ChannelRecord, core: &str, slot: &str, hash: Option<String>) {
    let bank = record.states.entry(core.to_string()).or_default();
    match hash {
        Some(hash) => bank.insert(slot.to_string(), hash),
        None => bank.remove(slot),
    };
    if bank.is_empty() {
        record.states.remove(core);
    }
}

fn conflict(
    game: &GameSaves,
    target: &Target,
    here: Content,
    items: &[Item],
    hardcore: bool,
) -> Outcome {
    let dir = game.states_dir();
    let local_at = items
        .iter()
        .filter_map(|item| match item {
            Item::Save => crate::saves::file_iso_mtime(&game.sram_path()),
            Item::State(slot) => crate::saves::file_iso_mtime(&dir.join(format!("{slot}.state"))),
        })
        .max();
    Outcome::Conflict(ChannelConflict {
        hardcore,
        channel_id: target.id.clone(),
        snapshot_id: target.current.as_ref().map(|c| c.id),
        here,
        server_at: target.current.as_ref().map(|c| c.created_at.clone()),
        local_at,
    })
}

enum Taken {
    Done,
    /// The save RomM has is not one RomP's emulator can use, so nothing more happens this sync.
    Unreadable,
}

/// Each item is recorded as soon as it is in place, so a take cut short resumes where it
/// stopped instead of reading what it already brought down as a change made here. `local` is
/// then what is here with the items taken.
async fn take(
    run: &Run<'_>,
    current: &Snapshot,
    items: &[Item],
    record: &mut ChannelRecord,
    local: &mut Local,
) -> Result<Taken, Error> {
    let Run {
        client,
        store,
        device_id,
        game,
        ..
    } = *run;
    let core = game.emulator.as_str();
    for item in items {
        match item {
            Item::Save => {
                let Some(save) = &current.save else { continue };
                let bytes = if is_card_game(game) {
                    match card_from_romm(client, device_id, game, save, local.save.as_deref())
                        .await?
                    {
                        Some(card) => card,
                        None => {
                            tracing::warn!(
                                rom_id = game.rom_id,
                                save = save.id,
                                "RomM's save is not a memory card {} can read",
                                game.emulator
                            );
                            return Ok(Taken::Unreadable);
                        }
                    }
                } else {
                    client
                        .download_path(&save.download_path, save.content_hash.as_deref())
                        .await?
                };
                // Before the state goes with the old save: were RomP killed in between, its
                // absence would read as a deletion made here and be sent to RomM.
                let mut retiring = record.clone();
                let bank = held_contents(&retiring, core).0.states;
                set_slot(
                    &mut retiring,
                    core,
                    "auto",
                    bank.get("auto").map(|hash| absent(hash)),
                );
                if retiring != *record {
                    save_record(store, game, &retiring)?;
                }
                if !matches!(
                    store.with(|_| crate::saves::install_download(
                        game,
                        &bytes,
                        local.save.as_deref()
                    ))??,
                    crate::saves::SramOutcome::Downloaded { .. }
                ) {
                    save_record(store, game, record)?;
                    return Ok(Taken::Unreadable);
                }
                record.held_save_hash = save.content_hash.clone();
                let auto = Item::State("auto".into());
                let kept_there = current.states.get(core).and_then(|bank| bank.get("auto"));
                let kept_there = kept_there
                    .filter(|_| !items.contains(&auto))
                    .and_then(|state| state.content_hash.as_deref());
                set_slot(record, core, "auto", kept_there.map(absent));
                record.local_save_hash = Some(romm_hash(&bytes));
                local.save = Some(bytes);
                local.states.remove("auto");
            }
            // A hardcore snapshot holds no states, which says nothing about the ones here.
            Item::State(_) if current.is_hardcore => continue,
            Item::State(slot) => {
                let remote = current.states.get(core).and_then(|bank| bank.get(slot));
                let new = match remote {
                    Some(state) => {
                        let bytes = client
                            .download_path(&state.download_path, state.content_hash.as_deref())
                            .await?;
                        let png = match &state.screenshot {
                            Some(shot) => {
                                client.download_path(&shot.download_path, None).await.ok()
                            }
                            None => None,
                        };
                        Some((bytes, png))
                    }
                    None => None,
                };
                let here = local.states.remove(slot);
                let install = new.as_ref().map(|(bytes, png)| (&bytes[..], png.clone()));
                store.with(|_| {
                    crate::saves::install_state(game, slot, install, here.as_deref())?;
                    if let Some((bytes, _)) = new.as_ref().filter(|_| slot == "auto") {
                        crate::saves::note_pair(game, bytes, local.save.as_deref());
                    }
                    Ok::<_, Error>(())
                })??;
                if let Some((bytes, _)) = new {
                    local.states.insert(slot.clone(), bytes);
                }
                let hash = remote.map(|state| state.content_hash.clone().unwrap_or_default());
                set_slot(record, core, slot, hash);
            }
        }
        save_record(store, game, record)?;
    }
    Ok(Taken::Done)
}

/// RomM's save for a card game as a card RomP's emulator reads, or None when RomM refused or
/// sent anything else: a cut card is this game's saves alone, which no emulator reads, and must
/// never land on the card here.
async fn card_from_romm(
    client: &Client,
    device_id: &str,
    game: &GameSaves,
    save: &SnapshotSave,
    here: Option<&[u8]>,
) -> Result<Option<Vec<u8>>, Error> {
    let slug = game.platform_slug.as_str();
    if !is_neutral(save) {
        let bytes = client
            .download_path(&save.download_path, save.content_hash.as_deref())
            .await?;
        return Ok(is_card(slug, &bytes).then_some(bytes));
    }
    let Some(layout) = CARD_LAYOUTS.iter().find(|l| l.romp_core == game.emulator) else {
        return Ok(None);
    };
    let (core, path) = (
        layout.core,
        layout.container_path.replace("{stem}", &channel_stem(game)),
    );
    // A card never formatted holds nothing to keep, and RomM can't read one to merge into.
    let here = here.filter(|bytes| is_card(slug, bytes) && !bytes.iter().all(|&b| b == 0xFF));
    let reply = match here {
        Some(card) => {
            client
                .merge_save_into_card(save.id, core, &path, card.to_vec(), device_id)
                .await
        }
        None => {
            // Only a single file named as the card is the card; several come zipped. RomM names
            // it after the channel file (`{stem}.ps2`, `{stem}.srm`) where RomP's is its own name
            // (`<file>.ps2`, ARMSX2's `Mcd001.ps2`, `game.srm`); it is the same card format, so it
            // goes in under RomP's name.
            let extension = format!(".{}", layout.extension);
            client
                .download_save_converted(save.id, device_id, core, layout.own_card)
                .await
                .map(|(bytes, named)| match named {
                    Some(named) if named.to_ascii_lowercase().ends_with(&extension) => bytes,
                    _ => Vec::new(),
                })
        }
    };
    match reply {
        Ok(bytes) => Ok(is_card(slug, &bytes).then_some(bytes)),
        Err(Error::Status(_) | Error::Conflict) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Brings the record to what RomM holds for every item not about to be pushed: an item equal on
/// both sides, whatever the record said, is then held as it is. A save taken is recorded by
/// `take`, and one that differs only as recorded stays as recorded.
fn settle(
    record: &mut ChannelRecord,
    game: &GameSaves,
    current: &Content,
    here: &Content,
    push: &[Item],
    hardcore: bool,
) {
    let core = game.emulator.as_str();
    if !push.contains(&Item::Save) && here.save == current.save {
        record.held_save_hash = current.save.clone();
        record.local_save_hash = here.save.clone();
    }
    if hardcore {
        return;
    }
    let held = held_contents(record, core).1;
    for slot in STATE_SLOTS {
        if !push.contains(&Item::State(slot.to_string())) {
            let gone = !here.states.contains_key(slot) && !held.states.contains_key(slot);
            let there = current.states.get(slot);
            let hash = there.map(|hash| if gone { absent(hash) } else { hash.clone() });
            set_slot(record, core, slot, hash);
        }
    }
}

fn state_part(core: &str, slot: &str) -> String {
    format!("state:{core}:{slot}")
}

/// The parts that carry one item from here, or none for a slot removed here.
fn parts_for(game: &GameSaves, local: &Local, item: &Item) -> Vec<Part> {
    match item {
        Item::Save => local
            .save
            .iter()
            .map(|bytes| Part {
                name: "save".into(),
                file_name: game.remote_sram_name(),
                bytes: bytes.clone(),
            })
            .collect(),
        Item::State(slot) => {
            let Some(bytes) = local.states.get(slot) else {
                return Vec::new();
            };
            let dir = game.states_dir();
            let name = state_part(&game.emulator, slot);
            let written = crate::saves::written_ms(&dir.join(format!("{slot}.state")));
            let mut parts = vec![Part {
                name: name.clone(),
                file_name: crate::state_names::state_name(
                    &game.state_base,
                    game.variant.as_deref(),
                    slot,
                    written,
                ),
                bytes: bytes.clone(),
            }];
            let picture = format!("{slot}.png");
            if let Ok(png) = std::fs::read(dir.join(&picture)) {
                parts.push(Part {
                    name: format!("{name}:screenshot"),
                    file_name: picture,
                    bytes: png,
                });
            }
            parts
        }
    }
}

/// The item a part RomM says it lacks stands for, when it is one of RomP's.
fn item_of_part(game: &GameSaves, name: &str) -> Option<Item> {
    if name == "save" {
        return Some(Item::Save);
    }
    let slot = name.strip_prefix(&format!("state:{}:", game.emulator))?;
    STATE_SLOTS
        .contains(&slot)
        .then(|| Item::State(slot.to_string()))
}

fn manifest(
    game: &GameSaves,
    session: Session<'_>,
    file_id: i64,
    target: &Target,
    local: &Local,
    push: &[Item],
) -> Manifest {
    let core = game.emulator.as_str();
    // Left out, RomM carries the current's save, which keeps its copy when the save here differs
    // only in a clock it saw as the same save.
    let save = local
        .save
        .as_deref()
        .filter(|_| push.contains(&Item::Save))
        .map(|bytes| ManifestSave {
            hash: romm_hash(bytes),
            shape: if is_zip(bytes) { "MULTI" } else { "SINGLE" },
            format: "native",
        });
    let mut states = BTreeMap::new();
    if !session.hardcore {
        let current_bank: BTreeMap<String, String> = target
            .current
            .as_ref()
            .and_then(|c| c.states.get(core))
            .map(|bank| {
                bank.iter()
                    .map(|(slot, s)| (slot.clone(), s.content_hash.clone().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();
        // Only RomP's core is listed: RomM carries every other core as it is.
        states.insert(
            core.to_string(),
            merged_bank(&current_bank, &local.content().states, push),
        );
    }
    Manifest {
        rom_file_id: file_id,
        channel_id: target.id.clone(),
        label: target.label.clone(),
        expected_current_id: Some(target.current.as_ref().map(|c| c.id)),
        parent_snapshot_id: None,
        save,
        states,
        is_hardcore: session.hardcore,
        approve_hardcore_downgrade: false,
        emulator: Some(game.save_emulator.clone()),
        core: Some(core.to_string()),
        core_version: session.core_version.map(String::from),
    }
}

enum Pushing {
    /// What RomM holds now, and whether the push made it.
    Done(Box<Snapshot>, bool),
    Branched,
    HardcoreRefused,
}

async fn push(
    client: &Client,
    device_id: &str,
    game: &GameSaves,
    manifest: &Manifest,
    local: &Local,
    items: &[Item],
) -> Result<Pushing, Error> {
    let mut parts: Vec<Part> = items
        .iter()
        .flat_map(|i| parts_for(game, local, i))
        .collect();
    let mut asked_again = false;
    loop {
        match client
            .push_snapshot(device_id, manifest, parts.clone())
            .await?
        {
            Pushed::Created(s) => return Ok(Pushing::Done(Box::new(s), true)),
            Pushed::Unchanged(s) => return Ok(Pushing::Done(Box::new(s), false)),
            Pushed::Branched { .. } => return Ok(Pushing::Branched),
            Pushed::HardcoreRefused => return Ok(Pushing::HardcoreRefused),
            Pushed::Missing(names) if !asked_again => {
                asked_again = true;
                for name in &names {
                    if parts.iter().any(|p| &p.name == name) {
                        continue;
                    }
                    let found = item_of_part(game, name)
                        .map(|item| parts_for(game, local, &item))
                        .unwrap_or_default();
                    if found.is_empty() {
                        return Err(Error::Decode(format!(
                            "RomM lacks {name}, which is not here"
                        )));
                    }
                    parts.extend(found);
                }
            }
            Pushed::Missing(names) => {
                return Err(Error::Decode(format!(
                    "RomM still lacks {}",
                    names.join(", ")
                )));
            }
        }
    }
}

/// What RomM now holds after a push; the save here is recorded as it is, which may differ from
/// RomM's when RomM kept its own copy as the same save.
fn record_pushed(record: &mut ChannelRecord, game: &GameSaves, snapshot: &Snapshot, local: &Local) {
    record.held_snapshot_id = Some(snapshot.id);
    record.held_created_us = crate::sync::parse_iso_us(&snapshot.created_at);
    record.held_save_hash = snapshot.save.as_ref().and_then(|s| s.content_hash.clone());
    record.local_save_hash = local.content().save;
    if !snapshot.is_hardcore {
        let core = game.emulator.as_str();
        record.states.remove(core);
        let mut states = content_of(Some(snapshot), core).states;
        for (slot, hash) in &mut states {
            if !local.states.contains_key(slot) {
                *hash = absent(hash);
            }
        }
        if !states.is_empty() {
            record.states.insert(core.to_string(), states);
        }
    }
}

/// What RomM holds now, as the three-way comparison sees it.
fn theirs_of(current: Option<&Snapshot>, record: &ChannelRecord, core: &str) -> Content {
    let mut theirs = content_of(current, core);
    if current.is_some_and(|c| c.is_hardcore) {
        // RomM drops states from a hardcore snapshot; that is not RomP's slots changing there.
        theirs.states = held_contents(record, core).0.states;
    }
    theirs
}

/// Takes `decision.take` from `current`, then holds it and records what is now held, leaving
/// `decision.push` for the push to record.
async fn bring_down(
    run: &Run<'_>,
    current: &Snapshot,
    decision: &Decision,
    record: &mut ChannelRecord,
    local: &mut Local,
) -> Result<Taken, Error> {
    let Run {
        client,
        store,
        device_id,
        game,
        ..
    } = *run;
    let theirs = theirs_of(Some(current), record, &game.emulator);
    let took = !decision.take.is_empty();
    if took
        && matches!(
            take(run, current, &decision.take, record, local).await?,
            Taken::Unreadable
        )
    {
        return Ok(Taken::Unreadable);
    }
    let before = record.clone();
    settle(
        record,
        game,
        &theirs,
        &local.content(),
        &decision.push,
        current.is_hardcore,
    );
    let moved = record.held_snapshot_id != Some(current.id);
    if took || (moved && decision.push.is_empty()) {
        client.hold_snapshot(current.id, device_id).await?;
        record.held_snapshot_id = Some(current.id);
        record.held_created_us = crate::sync::parse_iso_us(&current.created_at);
    }
    if *record != before {
        save_record(store, game, record)?;
    }
    Ok(Taken::Done)
}

fn channel_file_id(game: &GameSaves) -> Result<i64, Error> {
    game.channel_file_id.ok_or_else(|| {
        Error::Decode(format!(
            "RomM did not say which file of {} its saves sync with",
            game.title
        ))
    })
}

/// The channel listing's answer for a file RomM does not have. It is also its answer for an
/// unknown device, which a fresh detail tells apart by naming the same file. A push's 404 is not
/// read this way: it also means a pruned parent or a missing channel, and its reply is not kept.
fn unknown_file(e: &Error) -> bool {
    matches!(e, Error::Status(404))
}

/// What one sync or answer works on.
struct Run<'a> {
    client: &'a Client,
    store: &'a SyncStore,
    device_id: &'a str,
    game: &'a GameSaves,
    session: Session<'a>,
    file_id: i64,
}

pub async fn sync_channel(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    session: Session<'_>,
) -> Result<Outcome, Error> {
    let run = Run {
        client,
        store,
        device_id,
        game,
        session,
        file_id: channel_file_id(game)?,
    };
    crate::saves::settle_last_play(store, game)?;
    // Before the channel is read, as an upload on the old routes can move its current.
    let mut old_synced = false;
    if !held_record(store, game)?.is_some_and(|r| r.adopted) {
        if let Some(outcome) = old_sync(&run).await? {
            return Ok(outcome);
        }
        old_synced = true;
    }
    let mut read_again = false;
    loop {
        let target = match find_channel(client, store, device_id, game, run.file_id).await {
            Err(e) if unknown_file(&e) => return Ok(Outcome::UnknownFile),
            found => found?,
        };
        let record = load_record(store, game, &target.id)?;
        if !record.adopted && !old_synced {
            // The record was for another channel, so this one has not been adopted yet.
            if let Some(outcome) = old_sync(&run).await? {
                return Ok(outcome);
            }
            old_synced = true;
            continue;
        }
        match sync_target(&run, &target, record).await? {
            Some(outcome) => return Ok(outcome),
            // The channel moved between reading and pushing; RomM kept the push as a branch.
            None if !read_again => read_again = true,
            None => return Err(Error::Conflict),
        }
    }
}

/// The old routes' sync, once, so what an older RomP put on RomM is here before adoption. The
/// save conflict it finds, if any, is asked with the old prompt before anything else happens.
async fn old_sync(run: &Run<'_>) -> Result<Option<Outcome>, Error> {
    if run.game.playthrough.is_some() || run.game.patched {
        // These save folders originate on snapshot servers and have no legacy slots to adopt.
        return Ok(None);
    }
    use crate::saves::SramOutcome;
    Ok(
        match crate::saves::sync_legacy(
            run.client,
            run.store,
            run.device_id,
            run.game,
            run.session.core_version,
        )
        .await?
        {
            SramOutcome::Conflict(c) => Some(Outcome::OldConflict(c)),
            SramOutcome::Unreadable => Some(Outcome::Unreadable),
            _ => None,
        },
    )
}

/// The decision for a sync: the three-way comparison once the channel is adopted, before that
/// the adoption's, which has no held record to compare with.
fn decision_for(
    game: &GameSaves,
    target: &Target,
    record: &ChannelRecord,
    here: &Content,
    unconfirmed: bool,
) -> Decision {
    let core = game.emulator.as_str();
    let mut decision = if record.adopted {
        let (held_remote, held_local) = held_contents(record, core);
        let theirs = theirs_of(target.current.as_ref(), record, core);
        decide(&held_remote, &held_local, here, &theirs)
    } else {
        decide_adoption(here, &content_of(target.current.as_ref(), core))
    };
    let auto = Item::State("auto".into());
    let current = theirs_of(target.current.as_ref(), record, core);
    let sides = |item: &Item| {
        let asks = decision.conflicts.contains(item);
        (
            asks || decision.push.contains(item) && value(here, item).is_some(),
            asks || decision.take.contains(item),
        )
    };
    let ((save_here, save_there), (auto_here, auto_there)) = (sides(&Item::Save), sides(&auto));
    // The state a game left off with holds the save it was played with. One side's state never
    // joins the other's save: going on from it would put back a save without what was in this one.
    if here.save.is_some()
        && current.save.is_some()
        && (save_here && auto_there || save_there && auto_here)
    {
        for item in [Item::Save, auto] {
            decision.take.retain(|i| *i != item);
            decision.push.retain(|i| *i != item);
            if !decision.conflicts.contains(&item) {
                decision.conflicts.push(item);
            }
        }
    }
    let restored = target.current.as_ref().is_some_and(|now| {
        match record
            .held_created_us
            .zip(crate::sync::parse_iso_us(&now.created_at))
        {
            Some((held, current)) if held != current => current < held,
            _ => record.held_snapshot_id.is_some_and(|held| now.id < held),
        }
    });
    if unconfirmed || restored {
        decision.conflicts.append(&mut decision.push);
        if here.save.is_some() || !here.states.is_empty() {
            decision.conflicts.append(&mut decision.take);
        }
    }
    tracing::info!(
        rom_id = game.rom_id,
        channel = %target.id,
        current = ?target.current.as_ref().map(|c| c.id),
        adopted = record.adopted,
        ?decision,
        "channel sync"
    );
    decision
}

/// Marks the channel adopted once a sync or answer on it has gone through.
fn adopt(
    store: &SyncStore,
    game: &GameSaves,
    record: &mut ChannelRecord,
    outcome: &Outcome,
) -> Result<(), Error> {
    if record.adopted || matches!(outcome, Outcome::Conflict(_) | Outcome::OldConflict(_)) {
        return Ok(());
    }
    record.adopted = true;
    save_record(store, game, record)
}

/// One sync against the channel as read; None when the push landed as a branch.
async fn sync_target(
    run: &Run<'_>,
    target: &Target,
    mut record: ChannelRecord,
) -> Result<Option<Outcome>, Error> {
    let game = run.game;
    let local = Local::read(game)?;
    let decision = decision_for(
        game,
        target,
        &record,
        &local.content(),
        run.store.unconfirmed(),
    );
    if !decision.conflicts.is_empty() {
        return Ok(Some(conflict(
            game,
            target,
            local.content(),
            &decision.conflicts,
            false,
        )));
    }
    let outcome = carry_out(run, target, decision, &mut record, local, false).await?;
    if let Some(outcome) = &outcome {
        adopt(run.store, game, &mut record, outcome)?;
    }
    Ok(outcome)
}

/// Takes `decision.take` from the current, then pushes `decision.push` onto it; None when the
/// push landed as a branch.
async fn carry_out(
    run: &Run<'_>,
    target: &Target,
    mut decision: Decision,
    record: &mut ChannelRecord,
    mut local: Local,
    approve_hardcore_downgrade: bool,
) -> Result<Option<Outcome>, Error> {
    let Run {
        client,
        store,
        device_id,
        game,
        session,
        file_id,
    } = *run;
    let current = target.current.as_ref();
    // A hardcore snapshot holds no states, so a hardcore session sends only the save. A slot left
    // out is settled to RomM's, which is still the held one: a slot is pushed only when RomM did
    // not change it.
    if session.hardcore {
        decision.push.retain(|item| *item == Item::Save);
    }
    // RomM refuses a push that is not hardcore onto a hardcore current even with no save in it,
    // which would ask the player about states alone. They stay here unrecorded until the save
    // goes up with them; a hardcore current holds no states to lose them to.
    if current.is_some_and(|c| c.is_hardcore)
        && !session.hardcore
        && !approve_hardcore_downgrade
        && !decision.push.contains(&Item::Save)
    {
        decision.push.clear();
    }
    if decision.take.contains(&Item::Save) {
        decision
            .push
            .retain(|item| !matches!(item, Item::State(slot) if slot == "auto"));
    }
    let push_items = &decision.push;
    let took = !decision.take.is_empty();
    if let Some(current) = current {
        let taken = bring_down(run, current, &decision, record, &mut local).await?;
        if matches!(taken, Taken::Unreadable) {
            return Ok(Some(Outcome::Unreadable));
        }
    }
    if push_items.is_empty() {
        return Ok(Some(if took {
            Outcome::Downloaded
        } else {
            Outcome::InSync
        }));
    }
    let mut manifest = manifest(game, session, file_id, target, &local, push_items);
    manifest.approve_hardcore_downgrade = approve_hardcore_downgrade;
    // RomM finds by hash what an older RomP uploaded, so the adoption sends only what it asks for.
    let sent: &[Item] = if record.adopted { push_items } else { &[] };
    match push(client, device_id, game, &manifest, &local, sent).await? {
        Pushing::Done(snapshot, created) => {
            record_pushed(record, game, &snapshot, &local);
            save_record(store, game, record)?;
            Ok(Some(match (created, took) {
                (true, _) => Outcome::Uploaded,
                (false, true) => Outcome::Downloaded,
                (false, false) => Outcome::InSync,
            }))
        }
        Pushing::Branched => Ok(None),
        Pushing::HardcoreRefused => Ok(Some(conflict(
            game,
            target,
            local.content(),
            push_items,
            true,
        ))),
    }
}

/// Whichever side the player keeps for the items both sides changed, the other stays on RomM;
/// items only one side changed merge as in a sync.
pub async fn resolve_channel(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    session: Session<'_>,
    conflict: &ChannelConflict,
    keep: crate::saves::Keep,
) -> Result<Outcome, Error> {
    let run = Run {
        client,
        store,
        device_id,
        game,
        session,
        file_id: channel_file_id(game)?,
    };
    let target = match find_channel(client, store, device_id, game, run.file_id).await {
        Err(e) if unknown_file(&e) => return Ok(Outcome::UnknownFile),
        found => found?,
    };
    let mut record = load_record(store, game, &target.id)?;
    let local = Local::read(game)?;
    let decision = decision_for(
        game,
        &target,
        &record,
        &local.content(),
        store.unconfirmed(),
    );
    if conflict.channel_id != target.id
        || conflict.snapshot_id != target.current.as_ref().map(|c| c.id)
        || conflict.here != local.content()
    {
        return sync_target(&run, &target, record)
            .await?
            .ok_or(Error::Conflict);
    }
    let joined = |mut a: Vec<Item>, b: Vec<Item>| {
        a.extend(b);
        a.sort();
        a
    };
    match keep {
        crate::saves::Keep::Local => {
            let keep_here = Decision {
                take: decision.take,
                push: joined(decision.push, decision.conflicts),
                conflicts: Vec::new(),
            };
            match carry_out(
                &run,
                &target,
                keep_here,
                &mut record,
                local,
                conflict.hardcore,
            )
            .await?
            {
                Some(outcome) => {
                    adopt(store, game, &mut record, &outcome)?;
                    Ok(outcome)
                }
                // The channel moved again; what is here is on RomM as a branch, and the next
                // sync asks again about the newer current.
                None => Err(Error::Conflict),
            }
        }
        crate::saves::Keep::Server if store.unconfirmed() => {
            crate::saves::preserve_original(game).map_err(|e| Error::Refused(e.to_string()))?;
            let theirs = Decision {
                take: joined(decision.take, decision.conflicts),
                ..Decision::default()
            };
            carry_out(&run, &target, theirs, &mut record, local, false)
                .await?
                .ok_or(Error::Conflict)
        }
        crate::saves::Keep::Server => {
            // A hardcore snapshot holds no states, so a hardcore session sends only the save.
            let everything: Vec<Item> = all_items()
                .into_iter()
                .filter(|item| !session.hardcore || *item == Item::Save)
                .collect();
            let mut manifest = manifest(game, session, run.file_id, &target, &local, &everything);
            let held = record.held_snapshot_id;
            // A refused downgrade means this device held the current, so expecting the held one
            // would be refused again; expecting none makes RomM keep the push as a branch.
            let expected = if conflict.hardcore { None } else { held };
            if let Some(snapshot) = push_branch(
                client,
                device_id,
                game,
                &mut manifest,
                &local,
                expected,
                held,
            )
            .await
            {
                record_pushed(&mut record, game, &snapshot, &local);
                record.adopted = true;
                save_record(store, game, &record)?;
                return Ok(Outcome::Uploaded);
            }
            // An empty channel has nothing to take; the next sync pushes what is here.
            if target.current.is_none() {
                return Ok(Outcome::InSync);
            }
            let mut keep_theirs = Decision {
                take: joined(decision.take, decision.conflicts),
                push: decision.push,
                conflicts: Vec::new(),
            };
            if conflict.hardcore {
                // The refused push was of what changed here, so the save in it is the one the
                // player chose RomM's over; anything else in it would be refused again.
                if keep_theirs.push.contains(&Item::Save) {
                    keep_theirs.take = joined(keep_theirs.take, vec![Item::Save]);
                }
                keep_theirs.push.clear();
            }
            let took = !keep_theirs.take.is_empty();
            let outcome =
                match carry_out(&run, &target, keep_theirs, &mut record, local, false).await? {
                    Some(Outcome::Uploaded | Outcome::InSync) if took => Outcome::Downloaded,
                    None if took => Outcome::Downloaded,
                    Some(outcome) => outcome,
                    // The channel moved again; the change made only here stays here for the next sync.
                    None => return Err(Error::Conflict),
                };
            adopt(store, game, &mut record, &outcome)?;
            Ok(outcome)
        }
    }
}

/// Stores what is here on RomM as a branch beside the current, so taking RomM's save loses
/// nothing here. A failure only costs that copy, as the take backs up every file it replaces.
/// The snapshot when nothing was in the way and the push became the current.
async fn push_branch(
    client: &Client,
    device_id: &str,
    game: &GameSaves,
    manifest: &mut Manifest,
    local: &Local,
    expected: Option<i64>,
    parent: Option<i64>,
) -> Option<Box<Snapshot>> {
    manifest.expected_current_id = Some(expected);
    manifest.parent_snapshot_id = Some(parent);
    let mut pushed = push(client, device_id, game, manifest, local, &[]).await;
    if (expected, parent) != (None, None) && matches!(pushed, Err(Error::Status(404))) {
        // RomM pruned the held snapshot; a branch with no parent still keeps what is here.
        manifest.expected_current_id = Some(None);
        manifest.parent_snapshot_id = Some(None);
        pushed = push(client, device_id, game, manifest, local, &[]).await;
    }
    match pushed {
        Ok(Pushing::Done(snapshot, _)) => Some(snapshot),
        Ok(Pushing::Branched) => None,
        Ok(Pushing::HardcoreRefused) => {
            tracing::warn!(
                rom_id = game.rom_id,
                "RomM refused to keep this device's save as a branch"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                rom_id = game.rom_id,
                error = %e,
                "could not keep this device's save as a branch on RomM"
            );
            None
        }
    }
}

/// One snapshot as the History section on a game's page lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryRow {
    pub id: i64,
    /// The channel the list was read from, which a restore checks it still syncs with.
    pub channel_id: String,
    /// RomM's `created_at` as it came.
    pub when: String,
    pub device: String,
    pub current: bool,
    pub pinned: bool,
    /// A branch: a save RomM kept beside the line the channel took.
    pub unused: bool,
    pub restorable: bool,
}

/// A game's save history, in RomM's order, which is newest first. A restore is never a hardcore
/// push and never approves a downgrade, so a hardcore snapshot is not offered (it holds no
/// states, and brought back without hardcore it would clear every state here), nor is anything
/// while the current is hardcore (RomM refuses the downgrade).
pub fn history_rows(
    snapshots: &[Snapshot],
    current: Option<&Snapshot>,
    channel_id: &str,
    device_id: &str,
) -> Vec<HistoryRow> {
    let current_id = current.map(|c| c.id);
    let hardcore_current = current.is_some_and(|c| c.is_hardcore);
    snapshots
        .iter()
        .map(|s| HistoryRow {
            id: s.id,
            channel_id: channel_id.to_string(),
            when: s.created_at.clone(),
            device: match &s.device {
                Some(d) if d.id.as_deref() == Some(device_id) => tr!("This computer"),
                Some(d) => d.name.clone().unwrap_or_default(),
                None => String::new(),
            },
            current: Some(s.id) == current_id,
            pinned: s.is_pinned,
            unused: s.kind == "branch",
            restorable: Some(s.id) != current_id && !s.is_hardcore && !hardcore_current,
        })
        .collect()
}

/// Why a restore did not go ahead, each said to the player in its own sentence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    HardcoreSession,
    /// Another device pushed between the sync and the restore, or during it.
    Moved,
    /// The list was read from a channel this game no longer syncs with.
    OtherChannel,
    /// The channel's current is hardcore, which RomM keeps from being replaced without it.
    HardcoreCurrent,
    /// RomM no longer holds all of the chosen snapshot.
    Incomplete,
}

#[derive(Debug)]
pub enum RestoreError {
    Refused(Refusal),
    Failed(Error),
    /// RomM made the snapshot current, but bringing it here failed.
    NotTaken(Error),
}

impl From<Error> for RestoreError {
    fn from(e: Error) -> Self {
        RestoreError::Failed(e)
    }
}

/// Makes `snapshot_id` the channel's current, then takes it as a sync takes a change made on
/// RomM, so every file it replaces is backed up first. Only a device that a sync leaves in step
/// with RomM goes back: anything else comes back as that sync's outcome or error, with nothing
/// here replaced. `channel_id` is the channel the snapshot was listed from.
pub async fn restore(
    client: &Client,
    store: &SyncStore,
    device_id: &str,
    game: &GameSaves,
    session: Session<'_>,
    channel_id: &str,
    snapshot_id: i64,
) -> Result<Outcome, RestoreError> {
    if session.hardcore {
        return Err(RestoreError::Refused(Refusal::HardcoreSession));
    }
    match sync_channel(client, store, device_id, game, session).await? {
        Outcome::InSync | Outcome::Uploaded | Outcome::Downloaded => {}
        outcome => return Ok(outcome),
    }
    let file_id = channel_file_id(game)?;
    let target = find_channel(client, store, device_id, game, file_id).await?;
    let mut record = load_record(store, game, &target.id)?;
    // RomM moved on since the sync, so going back now would pass over a save this device never saw.
    let Some(current) = target
        .current
        .as_ref()
        .filter(|c| record.adopted && record.held_snapshot_id == Some(c.id))
    else {
        return Err(RestoreError::Refused(Refusal::Moved));
    };
    if target.id != channel_id {
        return Err(RestoreError::Refused(Refusal::OtherChannel));
    }
    let manifest = Manifest {
        rom_file_id: file_id,
        channel_id: target.id.clone(),
        label: target.label.clone(),
        expected_current_id: Some(Some(current.id)),
        parent_snapshot_id: Some(Some(snapshot_id)),
        emulator: Some(game.save_emulator.clone()),
        core: Some(game.emulator.clone()),
        core_version: session.core_version.map(String::from),
        ..Manifest::default()
    };
    // Sent with no parts: RomM holds all of the snapshot already, and nothing from here belongs in it.
    let restored = match client
        .push_snapshot(device_id, &manifest, Vec::new())
        .await?
    {
        Pushed::Created(s) | Pushed::Unchanged(s) => s,
        Pushed::Branched { .. } => return Err(RestoreError::Refused(Refusal::Moved)),
        Pushed::HardcoreRefused => return Err(RestoreError::Refused(Refusal::HardcoreCurrent)),
        Pushed::Missing(names) => {
            tracing::warn!(
                rom_id = game.rom_id,
                snapshot_id,
                "RomM lacks {} of the snapshot to go back to",
                names.join(", ")
            );
            return Err(RestoreError::Refused(Refusal::Incomplete));
        }
    };
    let target = Target {
        current: Some(restored.clone()),
        ..target
    };
    let mut local = Local::read(game)?;
    let decision = decision_for(
        game,
        &target,
        &record,
        &local.content(),
        store.unconfirmed(),
    );
    if !decision.conflicts.is_empty() {
        let here = local.content();
        return Ok(conflict(game, &target, here, &decision.conflicts, false));
    }
    let took = !decision.take.is_empty();
    let run = Run {
        client,
        store,
        device_id,
        game,
        session,
        file_id,
    };
    match bring_down(&run, &restored, &decision, &mut record, &mut local)
        .await
        .map_err(RestoreError::NotTaken)?
    {
        Taken::Unreadable => Ok(Outcome::Unreadable),
        Taken::Done if took => Ok(Outcome::Downloaded),
        Taken::Done => Ok(Outcome::InSync),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::romm::snapshots::{SnapshotSave, SnapshotState};

    fn c(save: Option<&str>, states: &[(&str, &str)]) -> Content {
        Content {
            save: save.map(String::from),
            states: states
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn st(slot: &str) -> Item {
        Item::State(slot.to_string())
    }

    fn d(take: Vec<Item>, push: Vec<Item>, conflicts: Vec<Item>) -> Decision {
        Decision {
            take,
            push,
            conflicts,
        }
    }

    #[test]
    fn decide_table() {
        let base = c(Some("s0"), &[("auto", "a0"), ("slot-1", "b0")]);
        let rows: Vec<(&str, Content, Content, Content, Content, Decision)> = vec![
            (
                "nothing differs",
                base.clone(),
                base.clone(),
                base.clone(),
                base.clone(),
                d(vec![], vec![], vec![]),
            ),
            (
                "only romm changed save",
                base.clone(),
                base.clone(),
                base.clone(),
                c(Some("s1"), &[("auto", "a0"), ("slot-1", "b0")]),
                d(vec![Item::Save], vec![], vec![]),
            ),
            (
                "only here changed slot-1",
                base.clone(),
                base.clone(),
                c(Some("s0"), &[("auto", "a0"), ("slot-1", "b1")]),
                base.clone(),
                d(vec![], vec![st("slot-1")], vec![]),
            ),
            (
                "save here, auto on romm",
                base.clone(),
                base.clone(),
                c(Some("s1"), &[("auto", "a0"), ("slot-1", "b0")]),
                c(Some("s0"), &[("auto", "a1"), ("slot-1", "b0")]),
                d(vec![st("auto")], vec![Item::Save], vec![]),
            ),
            (
                "both changed differently",
                base.clone(),
                base.clone(),
                c(Some("s1"), &[("auto", "a0"), ("slot-1", "b0")]),
                c(Some("s2"), &[("auto", "a0"), ("slot-1", "b0")]),
                d(vec![], vec![], vec![Item::Save]),
            ),
            (
                "both changed the same",
                base.clone(),
                base.clone(),
                c(Some("s1"), &[("auto", "a0"), ("slot-1", "b0")]),
                c(Some("s1"), &[("auto", "a0"), ("slot-1", "b0")]),
                d(vec![], vec![], vec![]),
            ),
            (
                "slot gone from romm",
                base.clone(),
                base.clone(),
                base.clone(),
                c(Some("s0"), &[("auto", "a0")]),
                d(vec![st("slot-1")], vec![], vec![]),
            ),
            (
                "slot gone here",
                base.clone(),
                base.clone(),
                c(Some("s0"), &[("auto", "a0")]),
                base.clone(),
                d(vec![], vec![st("slot-1")], vec![]),
            ),
            (
                "clock-only save: here equals held local, held remote differs",
                c(Some("r"), &[]),
                c(Some("l"), &[]),
                c(Some("l"), &[]),
                c(Some("r"), &[]),
                d(vec![], vec![], vec![]),
            ),
            (
                "slots come out in slot order, save first",
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(Some("s1"), &[("slot-2", "x"), ("auto", "y")]),
                c(Some("s0"), &[]),
                d(vec![], vec![Item::Save, st("auto"), st("slot-2")], vec![]),
            ),
            (
                "save missing here comes back",
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(None, &[]),
                c(Some("s0"), &[]),
                d(vec![Item::Save], vec![], vec![]),
            ),
            (
                "save missing here and changed on romm comes back",
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(None, &[]),
                c(Some("s1"), &[]),
                d(vec![Item::Save], vec![], vec![]),
            ),
            (
                "save missing on both is nothing",
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(None, &[]),
                c(None, &[]),
                d(vec![], vec![], vec![]),
            ),
            (
                "save missing on romm is pushed, not a conflict",
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(Some("s1"), &[]),
                c(None, &[]),
                d(vec![], vec![Item::Save], vec![]),
            ),
            (
                "save missing on romm and unchanged here is pushed",
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(Some("s0"), &[]),
                c(None, &[]),
                d(vec![], vec![Item::Save], vec![]),
            ),
            (
                "equal content with a stale held remote is nothing",
                c(Some("s0"), &[("auto", "a0")]),
                c(Some("s0"), &[("auto", "a0")]),
                c(Some("s0"), &[("auto", "a1")]),
                c(Some("s0"), &[("auto", "a1")]),
                d(vec![], vec![], vec![]),
            ),
            (
                "equal content when only romm moved is nothing",
                c(Some("s0"), &[("auto", "a0")]),
                c(Some("s0"), &[("auto", "a1")]),
                c(Some("s0"), &[("auto", "a1")]),
                c(Some("s0"), &[("auto", "a1")]),
                d(vec![], vec![], vec![]),
            ),
            (
                "state conflict",
                c(None, &[("auto", "a0")]),
                c(None, &[("auto", "a0")]),
                c(None, &[("auto", "a1")]),
                c(None, &[("auto", "a2")]),
                d(vec![], vec![], vec![st("auto")]),
            ),
            (
                "slot removed here and changed on romm conflicts",
                c(None, &[("auto", "a0")]),
                c(None, &[("auto", "a0")]),
                c(None, &[]),
                c(None, &[("auto", "a1")]),
                d(vec![], vec![], vec![st("auto")]),
            ),
            (
                "slot new and equal on both sides is nothing",
                c(None, &[]),
                c(None, &[]),
                c(None, &[("auto", "a1")]),
                c(None, &[("auto", "a1")]),
                d(vec![], vec![], vec![]),
            ),
            (
                "held remote save differs from held local and save changed here pushes",
                c(Some("r"), &[]),
                c(Some("l"), &[]),
                c(Some("l2"), &[]),
                c(Some("r"), &[]),
                d(vec![], vec![Item::Save], vec![]),
            ),
        ];
        for (name, hr, hl, here, cur, want) in rows {
            assert_eq!(decide(&hr, &hl, &here, &cur), want, "{name}");
        }
    }

    #[test]
    fn adoption_table() {
        let rows = vec![
            (
                "differing save conflicts",
                c(Some("a"), &[]),
                c(Some("b"), &[]),
                d(vec![], vec![], vec![Item::Save]),
            ),
            (
                "differing state conflicts",
                c(Some("a"), &[("auto", "x")]),
                c(Some("a"), &[("auto", "y")]),
                d(vec![], vec![], vec![st("auto")]),
            ),
            (
                "equal is nothing",
                c(Some("a"), &[("auto", "x")]),
                c(Some("a"), &[("auto", "x")]),
                d(vec![], vec![], vec![]),
            ),
            (
                "current empty pushes everything here",
                c(Some("a"), &[("auto", "x")]),
                c(None, &[]),
                d(vec![], vec![Item::Save, st("auto")], vec![]),
            ),
            (
                "save only on romm takes",
                c(None, &[]),
                c(Some("a"), &[]),
                d(vec![Item::Save], vec![], vec![]),
            ),
            (
                "slot only on romm takes",
                c(None, &[]),
                c(None, &[("slot-2", "q")]),
                d(vec![st("slot-2")], vec![], vec![]),
            ),
            (
                "slot only here pushes",
                c(None, &[("slot-3", "q")]),
                c(None, &[]),
                d(vec![], vec![st("slot-3")], vec![]),
            ),
        ];
        for (name, here, cur, want) in rows {
            assert_eq!(decide_adoption(&here, &cur), want, "{name}");
        }
    }

    #[test]
    fn merged_bank_keeps_slots_that_are_not_ours() {
        let map = |p: &[(&str, &str)]| -> BTreeMap<String, String> {
            p.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let got = merged_bank(
            &map(&[("0", "a"), ("auto", "b"), ("slot-1", "c")]),
            &map(&[("auto", "x")]),
            &[st("auto"), st("slot-1")],
        );
        assert_eq!(got, map(&[("0", "a"), ("auto", "x")]));
    }

    fn channel(id: &str, label: &str, own: bool, at: &str) -> Channel {
        Channel {
            id: id.into(),
            label: label.into(),
            is_own: own,
            is_hardcore: false,
            rom_file_id: None,
            created_at: at.into(),
            current: None,
        }
    }

    #[test]
    fn pick_channel_table() {
        let chans = vec![
            channel("theirs", "default", false, "2020-01-01T00:00:00Z"),
            channel("new", "Default", true, "2024-01-01T00:00:00Z"),
            channel("old", "default", true, "2023-01-01T00:00:00Z"),
            channel("other", "other", true, "2019-01-01T00:00:00Z"),
        ];
        let id = |c: Option<&Channel>| c.map(|c| c.id.clone());
        assert_eq!(id(pick_channel(&chans, "default")), Some("old".into()));
        assert_eq!(id(pick_channel(&chans[..1], "default")), None);
        assert_eq!(
            id(pick_channel(&chans[1..2], "DEFAULT")),
            Some("new".into())
        );
        let tie = vec![
            channel("first", "x", true, "2023-01-01T00:00:00Z"),
            channel("second", "x", true, "2023-01-01T00:00:00Z"),
        ];
        assert_eq!(id(pick_channel(&tie, "x")), Some("first".into()));
    }

    #[test]
    fn labels() {
        assert_eq!(channel_label(None), "default");
        assert_eq!(channel_label(Some("hard")), "hard");
        assert_eq!(own_line_label("default", "mgba"), "default (RomP mgba)");
        let long = "é".repeat(300);
        assert_eq!(channel_label(Some(&long)).chars().count(), LABEL_MAX_CHARS);
        let own = own_line_label(&long, "mgba");
        assert_eq!(own.chars().count(), LABEL_MAX_CHARS);
        assert!(own.ends_with(" (RomP mgba)"));
    }

    fn listed_snap(
        id: i64,
        kind: &str,
        device: Option<(&str, Option<&str>)>,
        pinned: bool,
    ) -> Snapshot {
        Snapshot {
            id,
            kind: kind.into(),
            parent_snapshot_id: None,
            channel_id: Some("c1".into()),
            device: device.map(|(id, name)| crate::romm::snapshots::DeviceRef {
                id: Some(id.into()),
                name: name.map(String::from),
                client: None,
                is_own: true,
            }),
            is_hardcore: false,
            is_pinned: pinned,
            created_at: format!("2026-12-0{id}T10:00:00+00:00"),
            save: None,
            states: BTreeMap::new(),
        }
    }

    fn row(id: i64, when: &str, device: &str) -> HistoryRow {
        HistoryRow {
            id,
            channel_id: "c1".into(),
            when: when.into(),
            device: device.into(),
            current: false,
            pinned: false,
            unused: false,
            restorable: true,
        }
    }

    #[test]
    fn history_rows_table() {
        let mut hardcore = listed_snap(1, "channel", None, false);
        hardcore.is_hardcore = true;
        let snapshots = [
            listed_snap(5, "channel", Some(("dev", Some("Mac"))), false),
            listed_snap(4, "channel", Some(("tv", Some("Living room PC"))), false),
            listed_snap(3, "channel", Some(("web", None)), true),
            listed_snap(2, "branch", None, false),
            hardcore,
        ];
        let rows = history_rows(&snapshots, Some(&snapshots[0]), "c1", "dev");
        assert_eq!(
            rows,
            [
                HistoryRow {
                    current: true,
                    restorable: false,
                    ..row(5, "2026-12-05T10:00:00+00:00", "This computer")
                },
                row(4, "2026-12-04T10:00:00+00:00", "Living room PC"),
                HistoryRow {
                    pinned: true,
                    ..row(3, "2026-12-03T10:00:00+00:00", "")
                },
                HistoryRow {
                    unused: true,
                    ..row(2, "2026-12-02T10:00:00+00:00", "")
                },
                // A hardcore snapshot holds no states; brought back without hardcore it would
                // clear every state here.
                HistoryRow {
                    restorable: false,
                    ..row(1, "2026-12-01T10:00:00+00:00", "")
                },
            ]
        );
        let none = history_rows(&snapshots, None, "c1", "dev");
        assert!(none.iter().all(|r| !r.current));
        assert_eq!(none.iter().filter(|r| r.restorable).count(), 4);
    }

    #[test]
    fn nothing_is_restorable_under_a_hardcore_current() {
        let mut current = listed_snap(5, "channel", None, false);
        current.is_hardcore = true;
        let snapshots = [current.clone(), listed_snap(4, "channel", None, false)];
        let rows = history_rows(&snapshots, Some(&current), "c1", "dev");
        assert!(rows.iter().all(|r| !r.restorable), "{rows:?}");
        assert!(rows[0].current);
    }

    fn snap(emulator: Option<&str>, core: Option<&str>, format: Option<&str>) -> Snapshot {
        Snapshot {
            id: 1,
            kind: "channel".into(),
            parent_snapshot_id: None,
            channel_id: None,
            device: None,
            is_hardcore: false,
            is_pinned: false,
            created_at: "2024-01-01T00:00:00Z".into(),
            save: Some(SnapshotSave {
                id: 2,
                content_hash: Some("h".into()),
                shape: None,
                format: format.map(String::from),
                emulator: emulator.map(String::from),
                core: core.map(String::from),
                download_path: String::new(),
            }),
            states: BTreeMap::new(),
        }
    }

    #[test]
    fn another_emulators_table() {
        let rows = [
            ("no current", None, false, false),
            ("owned", Some(snap(Some("mgba"), None, None)), false, false),
            (
                "other emulator",
                Some(snap(Some("snes9x"), None, None)),
                false,
                true,
            ),
            (
                "falls back to core",
                Some(snap(None, Some("snes9x"), None)),
                false,
                true,
            ),
            (
                "no tags is ours",
                Some(snap(None, None, None)),
                false,
                false,
            ),
            (
                "neutral counts",
                Some(snap(Some("mgba"), None, Some("neutral"))),
                false,
                true,
            ),
            (
                "neutral on a card game",
                Some(snap(Some("mgba"), None, Some("neutral"))),
                true,
                false,
            ),
        ];
        for (name, s, card, want) in rows {
            assert_eq!(another_emulators(s.as_ref(), "mgba", card), want, "{name}");
        }
    }

    #[test]
    fn content_of_takes_only_our_slots_of_the_core() {
        let mut s = snap(None, None, None);
        let state = |h: Option<&str>| SnapshotState {
            id: 1,
            content_hash: h.map(String::from),
            download_path: String::new(),
            screenshot: None,
        };
        s.states.insert(
            "mgba".into(),
            BTreeMap::from([
                ("auto".into(), state(Some("a"))),
                ("slot-1".into(), state(None)),
                ("0".into(), state(Some("z"))),
            ]),
        );
        s.states.insert(
            "other".into(),
            BTreeMap::from([("auto".into(), state(Some("q")))]),
        );
        let got = content_of(Some(&s), "mgba");
        assert_eq!(got, c(Some("h"), &[("auto", "a"), ("slot-1", "")]));
        assert_eq!(content_of(None, "mgba"), Content::default());
    }
}

#[cfg(test)]
mod sync_tests {
    #[tokio::test]
    async fn an_older_snapshot_with_a_higher_id_needs_an_answer() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = store();
        put(dir.path(), SRAM_FILE, b"here");
        held(&store, "c1", 3, Some(b"here"), &[]);
        let mut last = record(&store).unwrap();
        last.held_created_us = crate::sync::parse_iso_us("2026-12-08T10:00:00Z");
        store.lock().unwrap().set_channel_record(5, "", CORE, &last);
        listed(
            &server,
            json!([channel(
                "c1",
                "default",
                Some(snap(7, Some(b"restored"), &[]))
            )]),
        )
        .await;
        no_push(&server).await;
        assert!(matches!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Conflict(_)
        ));
        assert_eq!(std::fs::read(dir.path().join(SRAM_FILE)).unwrap(), b"here");
    }

    #[tokio::test]
    async fn choosing_the_channel_does_not_send_an_unconfirmed_save_as_a_branch() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut db = Store::open_in_memory().unwrap();
        let mut who = crate::accounts::SignIn::stored(&server.uri());
        who.player = Some(crate::accounts::Account {
            id: 1,
            created_us: 1,
        });
        db.sign_in(&server.uri(), who);
        let store = SyncStore::of(db);
        put(dir.path(), SRAM_FILE, b"here");
        held(&store, "c1", 3, Some(b"here"), &[]);
        listed(
            &server,
            json!([channel(
                "c1",
                "default",
                Some(snap(7, Some(b"theirs"), &[]))
            )]),
        )
        .await;
        no_push(&server).await;
        serves(&server, b"theirs", 1).await;
        holds(&server, 7, 1).await;
        let Outcome::Conflict(question) = sync(&server, &store, dir.path()).await.unwrap() else {
            panic!("no question")
        };
        let outcome = resolve_channel(
            &client(&server),
            &store,
            "dev",
            &game(dir.path()),
            Session::default(),
            &question,
            crate::saves::Keep::Server,
        )
        .await
        .unwrap();
        assert_eq!(outcome, Outcome::Downloaded);
        assert!(store.unconfirmed());
        assert_eq!(
            std::fs::read(dir.path().join(SRAM_FILE)).unwrap(),
            b"theirs"
        );
        assert_eq!(
            std::fs::read(dir.path().join("backup/before-pairing/game.srm")).unwrap(),
            b"here"
        );
    }
    use super::*;
    use crate::romm::client::tests::base_of;
    use crate::saves::{md5_hex, SRAM_FILE};
    use crate::store::{ChannelRecord, Store};
    use serde_json::{json, Value};
    use std::path::Path;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const CORE: &str = "nestopia";
    const AT: &str = "2026-12-07T10:00:00+00:00";

    fn game(dir: &Path) -> GameSaves {
        GameSaves {
            rom_id: 5,
            dir: dir.to_path_buf(),
            title: "Zelda".into(),
            emulator: CORE.into(),
            save_file: SRAM_FILE.into(),
            save_emulator: CORE.into(),
            patched: false,
            playthrough: None,
            variant: None,
            states_core: None,
            state_base: "Zelda".into(),
            channel_file_id: Some(7),
            channel_file_name: None,
            platform_slug: "nes".into(),
            folder: None,
        }
    }

    fn client(server: &MockServer) -> Client {
        Client::new(base_of(server, "/")).with_token("t".into())
    }

    fn store() -> SyncStore {
        SyncStore::of(Store::open_in_memory().unwrap())
    }

    fn h(bytes: &[u8]) -> String {
        md5_hex(bytes)
    }

    fn put(dir: &Path, name: &str, bytes: &[u8]) {
        std::fs::write(dir.join(name), bytes).unwrap();
    }

    fn read(dir: &Path, name: &str) -> Option<Vec<u8>> {
        std::fs::read(dir.join(name)).ok()
    }

    /// Every file under the game's backup folder, by name, with its bytes.
    fn backups(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut found = Vec::new();
        for stamp in std::fs::read_dir(dir.join("backup"))
            .into_iter()
            .flatten()
            .flatten()
        {
            for file in std::fs::read_dir(stamp.path()).unwrap().flatten() {
                found.push((
                    file.file_name().to_string_lossy().into_owned(),
                    std::fs::read(file.path()).unwrap(),
                ));
            }
        }
        found.sort();
        found
    }

    /// A snapshot whose save and states are fetched from `/api/dl/<hash>`.
    fn snap(id: i64, save: Option<&[u8]>, states: &[(&str, &[u8])]) -> Value {
        let state = |(i, (slot, bytes)): (usize, &(&str, &[u8]))| {
            (
                slot.to_string(),
                json!({"id": 100 + i, "content_hash": h(bytes),
                       "download_path": format!("/api/dl/{}", h(bytes)), "screenshot": null}),
            )
        };
        let bank: serde_json::Map<String, Value> = states.iter().enumerate().map(state).collect();
        json!({
            "id": id, "kind": "channel", "parent_snapshot_id": null,
            "channel_id": "c1", "device": null, "is_hardcore": false, "is_pinned": false,
            "created_at": AT,
            "save": save.map(|b| json!({"id": 50, "content_hash": h(b), "shape": "SINGLE",
                "format": "native", "emulator": CORE, "core": CORE,
                "download_path": format!("/api/dl/{}", h(b))})),
            "states": if bank.is_empty() { json!({}) } else { json!({CORE: bank}) },
        })
    }

    fn channel(id: &str, label: &str, current: Option<Value>) -> Value {
        json!({"id": id, "label": label, "is_own": true, "is_hardcore": false,
               "rom_file_id": 7, "created_at": AT, "current": current})
    }

    async fn listed(server: &MockServer, channels: Value) {
        Mock::given(method("GET"))
            .and(path("/api/channels"))
            .and(query_param("rom_file_id", "7"))
            .and(query_param("device_id", "dev"))
            .respond_with(ResponseTemplate::new(200).set_body_json(channels))
            .mount(server)
            .await;
    }

    async fn serves(server: &MockServer, bytes: &[u8], times: u64) {
        Mock::given(method("GET"))
            .and(path(format!("/api/dl/{}", h(bytes))))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
            .expect(times)
            .mount(server)
            .await;
    }

    async fn holds(server: &MockServer, id: i64, times: u64) {
        Mock::given(method("GET"))
            .and(path(format!("/api/snapshots/{id}")))
            .and(query_param("hold", "true"))
            .and(query_param("device_id", "dev"))
            .respond_with(ResponseTemplate::new(200).set_body_json(snap(id, None, &[])))
            .expect(times)
            .mount(server)
            .await;
    }

    /// RomM's routes from before channels, holding `saves` for the in-game save and no states.
    async fn old_routes(server: &MockServer, saves: Value) {
        Mock::given(method("GET"))
            .and(path("/api/saves"))
            .and(query_param("device_id", "dev"))
            .respond_with(ResponseTemplate::new(200).set_body_json(saves))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/states"))
            .and(query_param("rom_id", "5"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(server)
            .await;
    }

    /// A save an older RomP left on RomM's old routes.
    fn old_save(id: i64, bytes: &[u8]) -> Value {
        json!({"id": id, "rom_id": 5, "file_name": "Zelda.srm", "slot": "autosave",
               "updated_at": AT, "content_hash": h(bytes), "emulator": CORE})
    }

    async fn old_uploads(server: &MockServer, status: u16, times: u64) {
        Mock::given(method("POST"))
            .and(path("/api/saves"))
            .respond_with(ResponseTemplate::new(status).set_body_json(old_save(21, b"")))
            .expect(times)
            .mount(server)
            .await;
    }

    async fn requests_to(server: &MockServer, at: &str) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == at)
            .count()
    }

    async fn push_answers(server: &MockServer, status: u16, body: Value) {
        Mock::given(method("POST"))
            .and(path("/api/snapshots"))
            .and(query_param("device_id", "dev"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Answers the first push only, ahead of any other push mock.
    async fn first_push_answers(server: &MockServer, status: u16, body: Value) {
        Mock::given(method("POST"))
            .and(path("/api/snapshots"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(server)
            .await;
    }

    async fn no_push(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/api/snapshots"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }

    struct Push {
        manifest: Value,
        parts: Vec<String>,
    }

    async fn pushes(server: &MockServer) -> Vec<Push> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/api/snapshots")
            .map(|r| {
                let body = String::from_utf8_lossy(&r.body).into_owned();
                let start = body.find("name=\"manifest\"").unwrap();
                let json_start = start + body[start..].find("\r\n\r\n").unwrap() + 4;
                let json_end = json_start + body[json_start..].find("\r\n--").unwrap();
                let parts = body
                    .split("form-data; name=\"")
                    .skip(1)
                    .map(|rest| rest[..rest.find('"').unwrap()].to_string())
                    .filter(|name| name != "manifest")
                    .collect();
                Push {
                    manifest: serde_json::from_str(&body[json_start..json_end]).unwrap(),
                    parts,
                }
            })
            .collect()
    }

    fn record(store: &SyncStore) -> Option<ChannelRecord> {
        store.lock().unwrap().channel_record(5, "", CORE)
    }

    fn held(
        store: &SyncStore,
        channel: &str,
        snapshot: i64,
        save: Option<&[u8]>,
        states: &[(&str, &[u8])],
    ) {
        let record = ChannelRecord {
            channel_id: channel.into(),
            held_snapshot_id: Some(snapshot),
            held_created_us: None,
            held_save_hash: save.map(h),
            local_save_hash: save.map(h),
            states: BTreeMap::from([(
                CORE.to_string(),
                states.iter().map(|(s, b)| (s.to_string(), h(b))).collect(),
            )]),
            adopted: true,
        };
        store
            .lock()
            .unwrap()
            .set_channel_record(5, "", CORE, &record);
    }

    fn slots(record: &ChannelRecord) -> BTreeMap<String, String> {
        record.states.get(CORE).cloned().unwrap_or_default()
    }

    fn is_uuid(id: &str) -> bool {
        id.len() == 36
            && id.char_indices().all(|(i, c)| {
                if [8, 13, 18, 23].contains(&i) {
                    c == '-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
    }

    async fn sync(server: &MockServer, store: &SyncStore, dir: &Path) -> Result<Outcome, Error> {
        sync_with(server, store, dir, Session::default()).await
    }

    async fn sync_with(
        server: &MockServer,
        store: &SyncStore,
        dir: &Path,
        session: Session<'_>,
    ) -> Result<Outcome, Error> {
        sync_channel(&client(server), store, "dev", &game(dir), session).await
    }

    #[tokio::test]
    async fn a_game_without_a_channel_file_does_not_sync() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let game = GameSaves {
            channel_file_id: None,
            ..game(dir.path())
        };
        let result =
            sync_channel(&client(&server), &store(), "dev", &game, Session::default()).await;
        assert!(matches!(result, Err(Error::Decode(_))), "{result:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The next server's game 5 is in step with the save here, so it would be taken over.
    #[tokio::test]
    async fn a_sync_that_outlives_its_sign_in_reads_nothing_of_the_next() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"mine");
        let store = store();
        let held = ChannelRecord {
            channel_id: "c1".into(),
            held_snapshot_id: Some(3),
            held_save_hash: Some("before".into()),
            local_save_hash: Some(h(b"mine")),
            adopted: true,
            ..ChannelRecord::default()
        };
        let set = |held: &ChannelRecord| {
            let mut store = store.lock().unwrap();
            store.set_channel_record(5, "", CORE, held);
        };
        set(&held);
        let current = snap(9, Some(b"theirs"), &[]);
        let (next, there) = (store.clone(), held.clone());
        Mock::given(method("GET"))
            .and(path("/api/channels"))
            .respond_with(move |_: &wiremock::Request| {
                let mut store = next.lock().unwrap();
                store.clear_library();
                store.set_channel_record(5, "", CORE, &there);
                ResponseTemplate::new(200).set_body_json(json!([channel(
                    "c1",
                    "default",
                    Some(current.clone())
                )]))
            })
            .mount(&server)
            .await;
        let result = sync(&server, &store, dir.path()).await;
        assert!(matches!(result, Err(Error::Cancelled)), "{result:?}");
        assert_eq!(std::fs::read(dir.path().join(SRAM_FILE)).unwrap(), b"mine");
        assert_eq!(record(&store), Some(held));
        assert!(pushes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_named_playthrough_writes_only_its_selected_channel() {
        let server = MockServer::start().await;
        listed(
            &server,
            json!([
                channel("other", "default", None),
                channel("c1", "First run", None)
            ]),
        )
        .await;
        push_answers(&server, 201, snap(10, Some(b"P"), &[])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"P");
        let game = GameSaves {
            playthrough: Some("c1".into()),
            variant: Some("channel-c1".into()),
            ..game(dir.path())
        };
        let store = store();
        let result = sync_channel(&client(&server), &store, "dev", &game, Session::default())
            .await
            .unwrap();
        assert_eq!(result, Outcome::Uploaded);
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].manifest["channel_id"], "c1");
        assert_eq!(sent[0].manifest["label"], "First run");
        assert!(record(&store).is_none());
        assert!(store
            .lock()
            .unwrap()
            .channel_record(5, "channel-c1", CORE)
            .is_some());
    }

    #[tokio::test]
    async fn a_removed_playthrough_does_not_fall_back_to_default() {
        let server = MockServer::start().await;
        listed(&server, json!([channel("other", "default", None)])).await;
        let dir = tempfile::tempdir().unwrap();
        let game = GameSaves {
            playthrough: Some("removed".into()),
            ..game(dir.path())
        };
        assert!(
            sync_channel(&client(&server), &store(), "dev", &game, Session::default())
                .await
                .is_err()
        );
        assert!(pushes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_first_push_creates_the_channel() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S")])).await;
        listed(&server, json!([])).await;
        first_push_answers(
            &server,
            400,
            json!({"missing": ["save", "state:nestopia:auto"]}),
        )
        .await;
        push_answers(&server, 201, snap(10, Some(b"S"), &[("auto", b"A")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "auto.state", b"A");
        let store = store();
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 2);
        assert!(pushes[0].parts.is_empty());
        assert_eq!(pushes[1].manifest, pushes[0].manifest);
        let m = &pushes[1].manifest;
        let id = m["channel_id"].as_str().unwrap();
        assert!(is_uuid(id), "{id}");
        assert_eq!(m["label"], "default");
        assert_eq!(m["rom_file_id"], 7);
        assert!(m.get("expected_current_id").is_some_and(Value::is_null));
        assert_eq!(
            m["save"],
            json!({"hash": h(b"S"), "shape": "SINGLE", "format": "native"})
        );
        assert_eq!(m["states"], json!({CORE: {"auto": h(b"A")}}));
        assert_eq!(m["emulator"], CORE);
        assert_eq!(m["core"], CORE);
        assert_eq!(m["is_hardcore"], false);
        assert_eq!(pushes[1].parts, ["save", "state:nestopia:auto"]);
        let record = record(&store).unwrap();
        assert_eq!(record.channel_id, id);
        assert!(record.adopted);
        assert_eq!(record.held_snapshot_id, Some(10));
        assert_eq!(record.held_save_hash, Some(h(b"S")));
        assert_eq!(record.local_save_hash, Some(h(b"S")));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A"))]));
    }

    #[tokio::test]
    async fn nothing_changed_makes_no_push() {
        let server = MockServer::start().await;
        let current = snap(3, Some(b"S"), &[("auto", b"A")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "auto.state", b"A");
        let store = store();
        held(&store, "c1", 3, Some(b"S"), &[("auto", b"A")]);
        let before = record(&store);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/api/channels");
        assert_eq!(record(&store), before);
    }

    #[tokio::test]
    async fn a_change_on_romm_comes_down_with_a_backup() {
        let server = MockServer::start().await;
        let mut current = snap(4, Some(b"S1"), &[("slot-2", b"B1")]);
        current["states"][CORE]["slot-2"]["screenshot"] =
            json!({"id": 9, "download_path": "/api/dl/shot"});
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S1", 1).await;
        serves(&server, b"B1", 1).await;
        Mock::given(method("GET"))
            .and(path("/api/dl/shot"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"P1".to_vec()))
            .mount(&server)
            .await;
        holds(&server, 4, 1).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S0");
        put(dir.path(), "slot-2.state", b"B0");
        put(dir.path(), "slot-2.png", b"P0");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("slot-2", b"B0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(read(dir.path(), "slot-2.state").unwrap(), b"B1");
        assert_eq!(read(dir.path(), "slot-2.png").unwrap(), b"P1");
        assert_eq!(
            backups(dir.path()),
            [
                (SRAM_FILE.to_string(), b"S0".to_vec()),
                ("slot-2.state".to_string(), b"B0".to_vec())
            ]
        );
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(4));
        assert_eq!(record.held_save_hash, Some(h(b"S1")));
        assert_eq!(record.local_save_hash, Some(h(b"S1")));
        assert_eq!(
            slots(&record),
            BTreeMap::from([("slot-2".into(), h(b"B1"))])
        );
    }

    #[tokio::test]
    async fn a_slot_gone_from_romm_is_removed_here_after_a_backup() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        holds(&server, 4, 1).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "slot-3.state", b"C0");
        put(dir.path(), "slot-3.png", b"P0");
        let store = store();
        held(&store, "c1", 3, Some(b"S"), &[("slot-3", b"C0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(read(dir.path(), "slot-3.state"), None);
        assert_eq!(read(dir.path(), "slot-3.png"), None);
        assert_eq!(
            backups(dir.path()),
            [("slot-3.state".to_string(), b"C0".to_vec())]
        );
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(4));
        assert!(slots(&record).is_empty());
    }

    #[tokio::test]
    async fn a_change_here_goes_up_on_the_current() {
        let server = MockServer::start().await;
        let current = snap(5, Some(b"S0"), &[("auto", b"A0")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(&server, 201, snap(6, Some(b"S1"), &[("auto", b"A0")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A0");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].manifest["expected_current_id"], 5);
        assert_eq!(pushes[0].manifest["channel_id"], "c1");
        assert_eq!(pushes[0].parts, ["save"]);
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(6));
    }

    #[tokio::test]
    async fn changes_to_different_items_merge() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S0"), &[("slot-1", b"A1")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"A1", 1).await;
        holds(&server, 4, 1).await;
        push_answers(&server, 201, snap(5, Some(b"S1"), &[("slot-1", b"A1")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "slot-1.state", b"A0");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("slot-1", b"A0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        assert_eq!(read(dir.path(), "slot-1.state").unwrap(), b"A1");
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        assert_eq!(pushes[0].parts, ["save"]);
        assert_eq!(pushes[0].manifest["expected_current_id"], 4);
        assert_eq!(
            pushes[0].manifest["states"],
            json!({CORE: {"slot-1": h(b"A1")}})
        );
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(5));
        assert_eq!(record.held_save_hash, Some(h(b"S1")));
        assert_eq!(
            slots(&record),
            BTreeMap::from([("slot-1".into(), h(b"A1"))])
        );
    }

    #[tokio::test]
    async fn the_same_item_changed_twice_asks_and_pushes_nothing() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S2", 0).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        let before = record(&store);
        let Outcome::Conflict(conflict) = sync(&server, &store, dir.path()).await.unwrap() else {
            panic!("expected a conflict");
        };
        assert!(!conflict.hardcore);
        assert_eq!(conflict.server_at.as_deref(), Some(AT));
        assert!(conflict.local_at.is_some());
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(record(&store), before);
    }

    #[tokio::test]
    async fn the_web_players_slot_survives_a_push() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S"), &[("0", b"W"), ("auto", b"A")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(
            &server,
            201,
            snap(
                5,
                Some(b"S"),
                &[("0", b"W"), ("auto", b"A"), ("slot-1", b"N")],
            ),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "auto.state", b"A");
        put(dir.path(), "slot-1.state", b"N");
        let store = store();
        held(&store, "c1", 4, Some(b"S"), &[("auto", b"A")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(
            pushes[0].manifest["states"],
            json!({CORE: {"0": h(b"W"), "auto": h(b"A"), "slot-1": h(b"N")}})
        );
        assert_eq!(pushes[0].parts, ["state:nestopia:slot-1"]);
        assert!(pushes[0].manifest.get("save").is_none());
    }

    #[tokio::test]
    async fn missing_content_is_sent_on_the_second_try() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S"), &[("auto", b"A")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        first_push_answers(&server, 400, json!({"missing": ["state:nestopia:auto"]})).await;
        push_answers(
            &server,
            201,
            snap(5, Some(b"S"), &[("auto", b"A"), ("slot-1", b"N")]),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "auto.state", b"A");
        put(dir.path(), "auto.png", b"PA");
        put(dir.path(), "slot-1.state", b"N");
        let store = store();
        held(&store, "c1", 4, Some(b"S"), &[("auto", b"A")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].parts, ["state:nestopia:slot-1"]);
        assert_eq!(
            pushes[1].parts,
            [
                "state:nestopia:slot-1",
                "state:nestopia:auto",
                "state:nestopia:auto:screenshot"
            ]
        );
        assert_eq!(pushes[1].manifest, pushes[0].manifest);
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(5));
    }

    #[tokio::test]
    async fn a_dropped_connection_after_a_take_does_not_look_like_a_local_change() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S1"), &[("auto", b"A")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S1", 1).await;
        holds(&server, 4, 1).await;
        first_push_answers(&server, 503, json!({})).await;
        push_answers(
            &server,
            201,
            snap(5, Some(b"S1"), &[("auto", b"A"), ("slot-1", b"N")]),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S0");
        put(dir.path(), "auto.state", b"A");
        put(dir.path(), "slot-1.state", b"N");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A")]);
        let first = sync(&server, &store, dir.path()).await;
        assert!(matches!(first, Err(Error::Status(503))), "{first:?}");
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        let after_take = record(&store).unwrap();
        assert_eq!(after_take.held_snapshot_id, Some(4));
        assert_eq!(after_take.held_save_hash, Some(h(b"S1")));
        assert_eq!(after_take.local_save_hash, Some(h(b"S1")));
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[1].parts, ["state:nestopia:slot-1"]);
        assert!(pushes[1].manifest.get("save").is_none());
        assert_eq!(pushes[1].manifest["expected_current_id"], 4);
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(5));
    }

    #[tokio::test]
    async fn a_failed_state_download_leaves_the_record_behind() {
        let server = MockServer::start().await;
        let current = snap(4, None, &[("auto", b"A1"), ("slot-1", b"B1")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"A1", 1).await;
        Mock::given(method("GET"))
            .and(path(format!("/api/dl/{}", h(b"B1"))))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        serves(&server, b"B1", 1).await;
        holds(&server, 4, 1).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "auto.state", b"A0");
        put(dir.path(), "slot-1.state", b"B0");
        let store = store();
        held(&store, "c1", 3, None, &[("auto", b"A0"), ("slot-1", b"B0")]);
        let first = sync(&server, &store, dir.path()).await;
        assert!(matches!(first, Err(Error::Status(500))), "{first:?}");
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A1");
        assert_eq!(read(dir.path(), "slot-1.state").unwrap(), b"B0");
        assert_eq!(
            backups(dir.path()),
            [("auto.state".to_string(), b"A0".to_vec())]
        );
        let halfway = record(&store).unwrap();
        assert_eq!(halfway.held_snapshot_id, Some(3));
        assert_eq!(
            slots(&halfway),
            BTreeMap::from([("auto".into(), h(b"A1")), ("slot-1".into(), h(b"B0"))])
        );
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(read(dir.path(), "slot-1.state").unwrap(), b"B1");
        let done = record(&store).unwrap();
        assert_eq!(done.held_snapshot_id, Some(4));
        assert_eq!(
            slots(&done),
            BTreeMap::from([("auto".into(), h(b"A1")), ("slot-1".into(), h(b"B1"))])
        );
    }

    #[tokio::test]
    async fn a_channel_deleted_on_romm_is_made_again() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S")])).await;
        listed(&server, json!([])).await;
        first_push_answers(
            &server,
            400,
            json!({"missing": ["save", "state:nestopia:auto"]}),
        )
        .await;
        push_answers(&server, 201, snap(9, Some(b"S"), &[("auto", b"A")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "auto.state", b"A");
        let store = store();
        held(&store, "gone", 3, Some(b"S0"), &[("auto", b"A0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S");
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A");
        assert!(backups(dir.path()).is_empty());
        let pushes = pushes(&server).await;
        let m = &pushes[0].manifest;
        let id = m["channel_id"].as_str().unwrap();
        assert!(is_uuid(id) && id != "gone", "{id}");
        assert!(m["expected_current_id"].is_null());
        assert!(pushes[0].parts.is_empty());
        assert_eq!(pushes[1].parts, ["save", "state:nestopia:auto"]);
        let record = record(&store).unwrap();
        assert_eq!(record.channel_id, id);
        assert!(record.adopted);
        assert_eq!(record.held_snapshot_id, Some(9));
        assert_eq!(requests_to(&server, "/api/saves").await, 1);
    }

    #[tokio::test]
    async fn another_emulators_save_sends_romp_to_its_own_channel() {
        let server = MockServer::start().await;
        let mut current = snap(4, Some(b"F"), &[]);
        current["save"]["emulator"] = json!("fceumm");
        current["save"]["core"] = json!("fceumm");
        old_routes(&server, json!([old_save(20, b"S")])).await;
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"F", 0).await;
        push_answers(&server, 201, snap(6, Some(b"S"), &[])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        let store = store();
        held(&store, "c1", 3, Some(b"S"), &[]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S");
        let pushes = pushes(&server).await;
        let m = &pushes[0].manifest;
        assert_eq!(m["label"], "default (RomP nestopia)");
        assert_ne!(m["channel_id"], "c1");
        assert!(m["expected_current_id"].is_null());
        let record = record(&store).unwrap();
        assert_eq!(record.channel_id, m["channel_id"].as_str().unwrap());
        assert_eq!(record.held_snapshot_id, Some(6));
    }

    #[tokio::test]
    async fn romp_stays_on_its_own_channel() {
        let server = MockServer::start().await;
        let first = snap(4, Some(b"F"), &[]);
        let own = snap(6, Some(b"S"), &[]);
        listed(
            &server,
            json!([
                channel("c1", "default", Some(first)),
                channel("c2", "default (RomP nestopia)", Some(own))
            ]),
        )
        .await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        let store = store();
        held(&store, "c2", 6, Some(b"S"), &[]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(record(&store).unwrap().channel_id, "c2");
    }

    #[tokio::test]
    async fn what_was_sent_is_recorded_though_the_files_change_meanwhile() {
        let server = MockServer::start().await;
        let current = snap(3, Some(b"S0"), &[("auto", b"A0")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let folder = dir.path().to_path_buf();
        Mock::given(method("POST"))
            .and(path("/api/snapshots"))
            .respond_with(move |_: &wiremock::Request| {
                put(&folder, SRAM_FILE, b"played on");
                put(&folder, "auto.state", b"played on");
                ResponseTemplate::new(201).set_body_json(snap(4, Some(b"S1"), &[("auto", b"A1")]))
            })
            .mount(&server)
            .await;
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let sent = &pushes(&server).await[0].manifest;
        assert_eq!(sent["save"]["hash"], h(b"S1"));
        let record = record(&store).unwrap();
        assert_eq!(record.held_save_hash, Some(h(b"S1")));
        assert_eq!(record.local_save_hash, Some(h(b"S1")));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A1"))]));
    }

    #[tokio::test]
    async fn a_refused_item_leaves_what_is_here_and_the_record() {
        let bad = |body: &[u8]| ResponseTemplate::new(200).set_body_bytes(body.to_vec());
        for item in [SRAM_FILE, "slot-1.state"] {
            for (name, answer, played) in [
                ("a web page", bad(b"<!doctype html>"), false),
                ("nothing", bad(b""), false),
                ("cut short", bad(b"NE"), false),
                ("changed here meanwhile", bad(b"NEW"), true),
            ] {
                let server = MockServer::start().await;
                let (save, state) = if item == SRAM_FILE {
                    (&b"NEW"[..], &b"P0"[..])
                } else {
                    (&b"S0"[..], &b"NEW"[..])
                };
                let current = snap(4, Some(save), &[("slot-1", state)]);
                listed(&server, json!([channel("c1", "default", Some(current))])).await;
                let dir = tempfile::tempdir().unwrap();
                put(dir.path(), SRAM_FILE, b"S0");
                put(dir.path(), "slot-1.state", b"P0");
                let file = dir.path().join(item);
                Mock::given(method("GET"))
                    .and(path(format!("/api/dl/{}", h(b"NEW"))))
                    .respond_with(move |_: &wiremock::Request| {
                        if played {
                            std::fs::write(&file, b"played on").unwrap();
                        }
                        answer.clone()
                    })
                    .expect(1)
                    .mount(&server)
                    .await;
                no_push(&server).await;
                let store = store();
                held(&store, "c1", 3, Some(b"S0"), &[("slot-1", b"P0")]);
                let before = record(&store).unwrap();
                let result = sync(&server, &store, dir.path()).await;
                assert!(
                    matches!(result, Err(Error::Refused(_))),
                    "{item}, {name}: {result:?}"
                );
                let old = if item == SRAM_FILE { b"S0" } else { b"P0" };
                let want = if played { &b"played on"[..] } else { old };
                assert_eq!(read(dir.path(), item).unwrap(), want, "{item}, {name}");
                let now = record(&store).unwrap();
                assert_eq!(now.held_save_hash, before.held_save_hash, "{item}, {name}");
                assert_eq!(
                    now.local_save_hash, before.local_save_hash,
                    "{item}, {name}"
                );
                assert_eq!(slots(&now).get("slot-1"), Some(&h(b"P0")), "{item}, {name}");
            }
        }
    }

    #[tokio::test]
    async fn a_clock_only_difference_is_not_uploaded_again() {
        let server = MockServer::start().await;
        let current = snap(3, Some(b"S0"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(&server, 200, snap(3, Some(b"S0"), &[])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        let record_now = record(&store).unwrap();
        assert_eq!(record_now.held_save_hash, Some(h(b"S0")));
        assert_eq!(record_now.local_save_hash, Some(h(b"S1")));
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(pushes(&server).await.len(), 1);
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
    }

    #[tokio::test]
    async fn a_moved_channel_is_read_again_once() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S0"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        first_push_answers(
            &server,
            409,
            json!({"branch": snap(7, Some(b"S1"), &[]), "current": snap(4, Some(b"S0"), &[]), "reason": "moved"}),
        )
        .await;
        push_answers(&server, 201, snap(8, Some(b"S1"), &[])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 4, Some(b"S0"), &[]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let listings = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/api/channels")
            .count();
        assert_eq!(listings, 2);
        assert_eq!(pushes(&server).await.len(), 2);
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(8));
    }

    #[tokio::test]
    async fn a_hardcore_push_carries_no_states() {
        let server = MockServer::start().await;
        let current = snap(3, Some(b"S0"), &[("auto", b"A0")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        let mut answer = snap(4, Some(b"S1"), &[]);
        answer["is_hardcore"] = json!(true);
        push_answers(&server, 201, answer).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
        let session = Session {
            hardcore: true,
            core_version: Some("1.2"),
        };
        assert_eq!(
            sync_with(&server, &store, dir.path(), session)
                .await
                .unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        let m = &pushes[0].manifest;
        assert_eq!(m["is_hardcore"], true);
        assert_eq!(m["core_version"], "1.2");
        assert!(m.get("states").is_none());
        assert_eq!(pushes[0].parts, ["save"]);
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A1");
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(4));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A0"))]));
    }

    #[tokio::test]
    async fn a_hardcore_save_retires_the_local_resume_state() {
        let server = MockServer::start().await;
        let mut current = snap(4, Some(b"S1"), &[]);
        current["is_hardcore"] = json!(true);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S1", 1).await;
        holds(&server, 4, 1).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S0");
        put(dir.path(), "auto.state", b"A0");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(read(dir.path(), "auto.state"), None);
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(4));
        assert!(slots(&record).is_empty());
    }

    #[tokio::test]
    async fn the_resume_state_a_new_save_retires_is_neither_deleted_on_romm_nor_asked_about() {
        for (played, moved) in [(false, false), (true, false), (false, true)] {
            let server = MockServer::start().await;
            let one = snap(4, Some(b"S1"), &[("auto", b"A0")]);
            let listing = |current: Value| json!([channel("c1", "default", Some(current))]);
            Mock::given(method("GET"))
                .and(path("/api/channels"))
                .respond_with(ResponseTemplate::new(200).set_body_json(listing(one)))
                .up_to_n_times(3)
                .with_priority(1)
                .mount(&server)
                .await;
            let two = snap(5, Some(b"S2"), &[("auto", b"A2")]);
            listed(&server, listing(two)).await;
            serves(&server, b"S1", 1).await;
            serves(&server, b"A0", 0).await;
            serves(&server, b"S2", u64::from(moved)).await;
            serves(&server, b"A2", u64::from(moved)).await;
            // The first take breaks off once the save is in place.
            Mock::given(method("GET"))
                .and(path("/api/snapshots/4"))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/snapshots/4"))
                .respond_with(ResponseTemplate::new(200).set_body_json(snap(4, None, &[])))
                .mount(&server)
                .await;
            holds(&server, 5, u64::from(moved)).await;
            push_answers(&server, 201, snap(6, Some(b"S3"), &[("auto", b"A3")])).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S0");
            put(dir.path(), "auto.state", b"A0");
            let store = store();
            held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
            let broken = sync(&server, &store, dir.path()).await;
            assert!(matches!(broken, Err(Error::Status(500))), "{broken:?}");
            if played {
                assert_eq!(
                    sync(&server, &store, dir.path()).await.unwrap(),
                    Outcome::InSync
                );
                put(dir.path(), SRAM_FILE, b"S3");
                put(dir.path(), "auto.state", b"A3");
                let after = sync(&server, &store, dir.path()).await.unwrap();
                assert_eq!(after, Outcome::Uploaded);
                assert_eq!(pushes(&server).await.len(), 1);
                continue;
            }
            for _ in 0..2 {
                let again = sync(&server, &store, dir.path()).await.unwrap();
                assert_eq!(again, Outcome::InSync);
                assert_eq!(read(dir.path(), "auto.state"), None);
            }
            if moved {
                let after = sync(&server, &store, dir.path()).await.unwrap();
                assert_eq!(after, Outcome::Downloaded);
                assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A2");
            }
            assert!(pushes(&server).await.is_empty(), "a deletion went to RomM");
        }
    }

    #[tokio::test]
    async fn a_question_left_unanswered_comes_back_with_the_next_sync() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        let before = record(&store);
        for _ in 0..2 {
            let result = sync(&server, &store, dir.path()).await.unwrap();
            assert!(matches!(result, Outcome::Conflict(_)), "{result:?}");
            assert_eq!(record(&store), before);
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        }
    }

    #[tokio::test]
    async fn a_refused_hardcore_downgrade_asks() {
        let server = MockServer::start().await;
        let mut current = snap(3, Some(b"S0"), &[]);
        current["is_hardcore"] = json!(true);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(&server, 409, json!({"hardcore_downgrade": true})).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        let before = record(&store);
        let Outcome::Conflict(conflict) = sync(&server, &store, dir.path()).await.unwrap() else {
            panic!("expected a conflict");
        };
        assert!(conflict.hardcore);
        assert_eq!(conflict.server_at.as_deref(), Some(AT));
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(record(&store), before);
    }

    async fn resolve(
        server: &MockServer,
        store: &SyncStore,
        dir: &Path,
        hardcore: bool,
        keep: crate::saves::Keep,
    ) -> Result<Outcome, Error> {
        let conflict = ChannelConflict {
            channel_id: "c1".into(),
            snapshot_id: Some(4),
            here: Local::read(&game(dir)).unwrap().content(),
            hardcore,
            server_at: Some(AT.into()),
            local_at: None,
        };
        let game = game(dir);
        resolve_channel(
            &client(server),
            store,
            "dev",
            &game,
            Session::default(),
            &conflict,
            keep,
        )
        .await
    }

    /// Every request after the channel listing, as method and path.
    async fn requests_after_listing(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() != "/api/channels")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    #[tokio::test]
    async fn keeping_this_computers_pushes_onto_the_current() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[("0", b"W"), ("auto", b"A2")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S2", 0).await;
        serves(&server, b"A2", 0).await;
        push_answers(
            &server,
            201,
            snap(5, Some(b"S1"), &[("0", b"W"), ("auto", b"A1")]),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Local
            )
            .await
            .unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        let m = &pushes[0].manifest;
        assert_eq!(m["channel_id"], "c1");
        assert_eq!(m["expected_current_id"], 4);
        assert!(m.get("parent_snapshot_id").is_none());
        assert_eq!(m["approve_hardcore_downgrade"], false);
        assert_eq!(m["save"]["hash"], h(b"S1"));
        assert_eq!(m["states"], json!({CORE: {"0": h(b"W"), "auto": h(b"A1")}}));
        assert_eq!(pushes[0].parts, ["save", "state:nestopia:auto"]);
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A1");
        assert!(backups(dir.path()).is_empty());
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(5));
        assert_eq!(record.held_save_hash, Some(h(b"S1")));
        assert_eq!(record.local_save_hash, Some(h(b"S1")));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A1"))]));
    }

    #[tokio::test]
    async fn keeping_the_servers_first_stores_ours_as_a_branch() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[("auto", b"A2")]);
        listed(
            &server,
            json!([channel("c1", "default", Some(current.clone()))]),
        )
        .await;
        push_answers(
            &server,
            409,
            json!({"branch": snap(7, Some(b"S1"), &[("auto", b"A1")]), "current": current, "reason": "moved"}),
        )
        .await;
        serves(&server, b"S2", 1).await;
        serves(&server, b"A2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Server
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(
            requests_after_listing(&server).await,
            [
                "POST /api/snapshots".to_string(),
                format!("GET /api/dl/{}", h(b"S2")),
                format!("GET /api/dl/{}", h(b"A2")),
                "GET /api/snapshots/4".to_string(),
            ]
        );
        let pushes = pushes(&server).await;
        let m = &pushes[0].manifest;
        assert_eq!(m["expected_current_id"], 3);
        assert_eq!(m["parent_snapshot_id"], 3);
        assert_eq!(m["save"]["hash"], h(b"S1"));
        assert_eq!(m["states"], json!({CORE: {"auto": h(b"A1")}}));
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A2");
        assert_eq!(
            backups(dir.path()),
            [
                ("auto.state".to_string(), b"A1".to_vec()),
                (SRAM_FILE.to_string(), b"S1".to_vec())
            ]
        );
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(4));
        assert_eq!(record.held_save_hash, Some(h(b"S2")));
        assert_eq!(record.local_save_hash, Some(h(b"S2")));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A2"))]));
    }

    #[tokio::test]
    async fn a_save_only_answer_never_pushes_the_discarded_resume() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(&server, 503, json!({})).await;
        serves(&server, b"S2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Server
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(read(dir.path(), "auto.state"), None);
        assert!(backups(dir.path()).contains(&("auto.state".into(), b"A1".to_vec())));
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(pushes(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_slot_only_answer_preserves_resume() {
        let server = MockServer::start().await;
        let current = snap(4, None, &[("auto", b"A"), ("slot-1", b"B2")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(&server, 503, json!({})).await;
        serves(&server, b"B2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "slot-1.state", b"B1");
        put(dir.path(), "auto.state", b"A");
        let store = store();
        held(&store, "c1", 3, None, &[("auto", b"A"), ("slot-1", b"B0")]);
        resolve(
            &server,
            &store,
            dir.path(),
            false,
            crate::saves::Keep::Server,
        )
        .await
        .unwrap();
        assert_eq!(read(dir.path(), "slot-1.state").unwrap(), b"B2");
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A");
        assert_eq!(
            backups(dir.path()),
            [("slot-1.state".to_string(), b"B1".to_vec())]
        );
    }

    #[tokio::test]
    async fn interrupted_auto_download_retries_without_a_false_conflict() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[("auto", b"A2")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S2", 1).await;
        Mock::given(method("GET"))
            .and(path(format!("/api/dl/{}", h(b"A2"))))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        serves(&server, b"A2", 1).await;
        holds(&server, 4, 1).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 3, Some(b"S1"), &[("auto", b"A1")]);
        assert!(matches!(
            sync(&server, &store, dir.path()).await,
            Err(Error::Status(500))
        ));
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(read(dir.path(), "auto.state"), None);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A2");
        assert_eq!(slots(&record(&store).unwrap())["auto"], h(b"A2"));
    }

    #[tokio::test]
    async fn interrupted_answer_cannot_resume_or_upload_old_progress() {
        for slot in ["auto", "slot-1"] {
            let server = MockServer::start().await;
            let current = snap(4, Some(b"S2"), &[(slot, b"B2")]);
            listed(&server, json!([channel("c1", "default", Some(current))])).await;
            push_answers(&server, 503, json!({})).await;
            serves(&server, b"S2", 1).await;
            Mock::given(method("GET"))
                .and(path(format!("/api/dl/{}", h(b"B2"))))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            serves(&server, b"B2", 1).await;
            holds(&server, 4, 1).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, b"S1");
            put(dir.path(), "auto.state", b"A1");
            let store = store();
            held(&store, "c1", 3, Some(b"S0"), &[]);
            assert!(matches!(
                resolve(
                    &server,
                    &store,
                    dir.path(),
                    false,
                    crate::saves::Keep::Server
                )
                .await,
                Err(Error::Status(500))
            ));
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
            assert_eq!(read(dir.path(), "auto.state"), None);
            assert_eq!(
                sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::Downloaded
            );
            assert_eq!(read(dir.path(), &format!("{slot}.state")).unwrap(), b"B2");
            assert_eq!(pushes(&server).await.len(), 1);
        }
    }

    #[tokio::test]
    async fn a_pruned_held_snapshot_still_gets_a_branch() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(
            &server,
            json!([channel("c1", "default", Some(current.clone()))]),
        )
        .await;
        first_push_answers(&server, 404, json!({"detail": "parent snapshot not found"})).await;
        push_answers(
            &server,
            409,
            json!({"branch": snap(7, Some(b"S1"), &[]), "current": current, "reason": "moved"}),
        )
        .await;
        serves(&server, b"S2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Server
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].manifest["expected_current_id"], 3);
        let second = &pushes[1].manifest;
        assert!(second
            .get("expected_current_id")
            .is_some_and(Value::is_null));
        assert!(second.get("parent_snapshot_id").is_some_and(Value::is_null));
        assert_eq!(second["save"]["hash"], h(b"S1"));
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(
            backups(dir.path()),
            [(SRAM_FILE.to_string(), b"S1".to_vec())]
        );
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(4));
    }

    #[tokio::test]
    async fn a_failed_branch_push_does_not_stop_the_download() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[("slot-1", b"B2")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        push_answers(&server, 500, json!({})).await;
        serves(&server, b"S2", 1).await;
        serves(&server, b"B2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "slot-1.state", b"B1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("slot-1", b"B0")]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Server
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(pushes(&server).await.len(), 1);
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(read(dir.path(), "slot-1.state").unwrap(), b"B2");
        assert_eq!(
            backups(dir.path()),
            [
                (SRAM_FILE.to_string(), b"S1".to_vec()),
                ("slot-1.state".to_string(), b"B1".to_vec())
            ]
        );
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(4));
        assert_eq!(record.held_save_hash, Some(h(b"S2")));
        assert_eq!(
            slots(&record),
            BTreeMap::from([("slot-1".into(), h(b"B2"))])
        );
    }

    #[tokio::test]
    async fn keeping_ours_over_a_hardcore_save_approves_it() {
        let server = MockServer::start().await;
        let mut current = snap(4, Some(b"S2"), &[]);
        current["is_hardcore"] = json!(true);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S2", 0).await;
        push_answers(&server, 201, snap(5, Some(b"S1"), &[])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        assert_eq!(
            resolve(&server, &store, dir.path(), true, crate::saves::Keep::Local)
                .await
                .unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        let m = &pushes[0].manifest;
        assert_eq!(m["approve_hardcore_downgrade"], true);
        assert_eq!(m["is_hardcore"], false);
        assert_eq!(m["expected_current_id"], 4);
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(5));
    }

    #[tokio::test]
    async fn keeping_this_computers_still_takes_what_only_romm_changed() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[("slot-2", b"B2")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S2", 0).await;
        serves(&server, b"B2", 1).await;
        holds(&server, 4, 1).await;
        push_answers(&server, 201, snap(5, Some(b"S1"), &[("slot-2", b"B2")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "slot-2.state", b"B0");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[("slot-2", b"B0")]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Local
            )
            .await
            .unwrap(),
            Outcome::Uploaded
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert_eq!(read(dir.path(), "slot-2.state").unwrap(), b"B2");
        assert_eq!(
            backups(dir.path()),
            [("slot-2.state".to_string(), b"B0".to_vec())]
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        let m = &pushes[0].manifest;
        assert_eq!(m["expected_current_id"], 4);
        assert_eq!(m["save"]["hash"], h(b"S1"));
        assert_eq!(m["states"], json!({CORE: {"slot-2": h(b"B2")}}));
        assert_eq!(pushes[0].parts, ["save"]);
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(5));
        assert_eq!(
            slots(&record),
            BTreeMap::from([("slot-2".into(), h(b"B2"))])
        );
    }

    #[tokio::test]
    async fn keeping_the_servers_still_sends_what_only_this_computer_changed() {
        let server = MockServer::start().await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(
            &server,
            json!([channel("c1", "default", Some(current.clone()))]),
        )
        .await;
        first_push_answers(
            &server,
            409,
            json!({"branch": snap(7, Some(b"S1"), &[("slot-3", b"C1")]), "current": current, "reason": "moved"}),
        )
        .await;
        push_answers(&server, 201, snap(5, Some(b"S2"), &[("slot-3", b"C1")])).await;
        serves(&server, b"S2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "slot-3.state", b"C1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 3, Some(b"S0"), &[]);
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Server
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        assert_eq!(
            requests_after_listing(&server).await,
            [
                "POST /api/snapshots".to_string(),
                format!("GET /api/dl/{}", h(b"S2")),
                "GET /api/snapshots/4".to_string(),
                "POST /api/snapshots".to_string(),
            ]
        );
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(read(dir.path(), "slot-3.state").unwrap(), b"C1");
        assert_eq!(
            backups(dir.path()),
            [
                ("auto.state".to_string(), b"A1".to_vec()),
                (SRAM_FILE.to_string(), b"S1".to_vec())
            ]
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 2);
        assert_eq!(pushes[0].manifest["parent_snapshot_id"], 3);
        let m = &pushes[1].manifest;
        assert_eq!(m["expected_current_id"], 4);
        assert!(m.get("parent_snapshot_id").is_none());
        assert!(m.get("save").is_none());
        assert_eq!(m["states"], json!({CORE: {"slot-3": h(b"C1")}}));
        assert_eq!(pushes[1].parts, ["state:nestopia:slot-3"]);
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(5));
        assert_eq!(record.held_save_hash, Some(h(b"S2")));
        assert_eq!(
            slots(&record),
            BTreeMap::from([("slot-3".into(), h(b"C1"))])
        );
    }

    #[tokio::test]
    async fn keeping_the_servers_over_a_hardcore_refusal_takes_it() {
        let server = MockServer::start().await;
        let mut current = snap(4, Some(b"S0"), &[]);
        current["is_hardcore"] = json!(true);
        listed(
            &server,
            json!([channel("c1", "default", Some(current.clone()))]),
        )
        .await;
        first_push_answers(&server, 409, json!({"hardcore_downgrade": true})).await;
        push_answers(
            &server,
            409,
            json!({"branch": snap(7, Some(b"S1"), &[]), "current": current, "reason": "moved"}),
        )
        .await;
        serves(&server, b"S0", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 4, Some(b"S0"), &[]);
        let Outcome::Conflict(conflict) = sync(&server, &store, dir.path()).await.unwrap() else {
            panic!("expected a conflict");
        };
        assert!(conflict.hardcore);
        assert_eq!(
            resolve_channel(
                &client(&server),
                &store,
                "dev",
                &game(dir.path()),
                Session::default(),
                &conflict,
                crate::saves::Keep::Server,
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 2);
        let m = &sent[1].manifest;
        assert!(m.get("expected_current_id").is_some_and(Value::is_null));
        assert_eq!(m["parent_snapshot_id"], 4);
        assert_eq!(m["save"]["hash"], h(b"S1"));
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S0");
        assert_eq!(
            backups(dir.path()),
            [(SRAM_FILE.to_string(), b"S1".to_vec())]
        );
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(4));
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(pushes(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_state_changed_under_a_hardcore_current_is_not_pushed() {
        let server = MockServer::start().await;
        let mut current = snap(4, Some(b"S0"), &[]);
        current["is_hardcore"] = json!(true);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S0");
        put(dir.path(), "slot-1.state", b"B1");
        let store = store();
        held(&store, "c1", 4, Some(b"S0"), &[("slot-1", b"B0")]);
        let before = record(&store);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(read(dir.path(), "slot-1.state").unwrap(), b"B1");
        assert!(backups(dir.path()).is_empty());
        assert_eq!(record(&store), before);
    }

    #[tokio::test]
    async fn adoption_runs_the_old_sync_once() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S")])).await;
        let current = snap(3, Some(b"S"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        holds(&server, 3, 1).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        let store = store();
        let session = Session {
            hardcore: false,
            core_version: Some("1.2"),
        };
        assert_eq!(
            sync_with(&server, &store, dir.path(), session)
                .await
                .unwrap(),
            Outcome::InSync
        );
        let first: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            first[..3],
            ["/api/saves", "/api/states", "/api/channels"].map(String::from)
        );
        let record_now = record(&store).unwrap();
        assert!(record_now.adopted);
        assert_eq!(record_now.held_snapshot_id, Some(3));
        assert_eq!(
            sync_with(&server, &store, dir.path(), session)
                .await
                .unwrap(),
            Outcome::InSync
        );
        assert_eq!(requests_to(&server, "/api/saves").await, 1);
        assert_eq!(requests_to(&server, "/api/states").await, 1);
        assert_eq!(requests_to(&server, "/api/channels").await, 2);
    }

    #[tokio::test]
    async fn a_game_with_nothing_anywhere_keeps_its_channel_id() {
        let server = MockServer::start().await;
        old_routes(&server, json!([])).await;
        listed(&server, json!([])).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let store = store();
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        let first = record(&store).unwrap();
        assert!(first.adopted);
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(record(&store).unwrap().channel_id, first.channel_id);
        assert_eq!(requests_to(&server, "/api/saves").await, 1);
        assert_eq!(requests_to(&server, "/api/channels").await, 2);
    }

    #[tokio::test]
    async fn an_unheld_channel_id_another_emulator_now_uses_is_not_reused() {
        let server = MockServer::start().await;
        let theirs = json!({
            "id": 9, "kind": "channel", "parent_snapshot_id": null, "channel_id": "c1",
            "device": null, "is_hardcore": false, "is_pinned": false, "created_at": AT,
            "save": {"id": 50, "content_hash": h(b"T"), "shape": "SINGLE", "format": "native",
                     "emulator": "fceumm", "core": "fceumm",
                     "download_path": format!("/api/dl/{}", h(b"T"))},
            "states": {},
        });
        listed(&server, json!([channel("c1", "default", Some(theirs))])).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let store = store();
        store.lock().unwrap().set_channel_record(
            5,
            "",
            CORE,
            &ChannelRecord {
                channel_id: "c1".into(),
                adopted: true,
                ..ChannelRecord::default()
            },
        );
        let target = find_channel(&client(&server), &store, "dev", &game(dir.path()), 7)
            .await
            .unwrap();
        assert_ne!(target.id, "c1");
        assert!(is_uuid(&target.id), "{}", target.id);
    }

    #[tokio::test]
    async fn an_old_conflict_waits() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S0")])).await;
        old_uploads(&server, 409, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        store
            .lock()
            .unwrap()
            .set_in_game_save_record(5, "", &h(b"S0"), 0);
        let Outcome::OldConflict(conflict) = sync(&server, &store, dir.path()).await.unwrap()
        else {
            panic!("expected the old sync's conflict");
        };
        assert_eq!(conflict.save_id, Some(20));
        assert_eq!(conflict.server_updated_at.as_deref(), Some(AT));
        assert_eq!(requests_to(&server, "/api/channels").await, 0);
        assert_eq!(requests_to(&server, "/api/snapshots").await, 0);
        assert_eq!(record(&store), None);
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert!(backups(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn adoption_asks_before_replacing_a_differing_state() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S")])).await;
        let current = snap(4, Some(b"S"), &[("auto", b"A0")]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"A0", 0).await;
        push_answers(&server, 201, snap(5, Some(b"S"), &[("auto", b"A1")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        assert!(matches!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Conflict(_)
        ));
        assert!(pushes(&server).await.is_empty());
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Local
            )
            .await
            .unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        let m = &pushes[0].manifest;
        assert_eq!(m["channel_id"], "c1");
        assert_eq!(m["expected_current_id"], 4);
        assert!(m.get("save").is_none());
        assert_eq!(m["states"], json!({CORE: {"auto": h(b"A1")}}));
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A1");
        assert!(backups(dir.path()).is_empty());
        let record = record(&store).unwrap();
        assert!(record.adopted);
        assert_eq!(record.held_snapshot_id, Some(5));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A1"))]));
    }

    #[tokio::test]
    async fn adoption_asks_when_the_save_differs() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S1")])).await;
        old_uploads(&server, 500, 0).await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(&server, json!([channel("c1", "default", Some(current))])).await;
        serves(&server, b"S2", 0).await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        for _ in 0..2 {
            let Outcome::Conflict(conflict) = sync(&server, &store, dir.path()).await.unwrap()
            else {
                panic!("expected a conflict");
            };
            assert!(!conflict.hardcore);
            assert_eq!(conflict.server_at.as_deref(), Some(AT));
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
            assert!(backups(dir.path()).is_empty());
            assert!(!record(&store).is_some_and(|r| r.adopted));
        }
    }

    #[tokio::test]
    async fn answering_the_adoptions_conflict_adopts() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S1")])).await;
        old_uploads(&server, 500, 0).await;
        let current = snap(4, Some(b"S2"), &[]);
        listed(
            &server,
            json!([channel("c1", "default", Some(current.clone()))]),
        )
        .await;
        push_answers(
            &server,
            409,
            json!({"branch": snap(7, Some(b"S1"), &[]), "current": current, "reason": "moved"}),
        )
        .await;
        serves(&server, b"S2", 1).await;
        holds(&server, 4, 1).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        assert!(matches!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Conflict(_)
        ));
        assert_eq!(
            resolve(
                &server,
                &store,
                dir.path(),
                false,
                crate::saves::Keep::Server
            )
            .await
            .unwrap(),
            Outcome::Downloaded
        );
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 1);
        let m = &sent[0].manifest;
        assert!(m.get("expected_current_id").is_some_and(Value::is_null));
        assert!(m.get("parent_snapshot_id").is_some_and(Value::is_null));
        assert_eq!(m["save"]["hash"], h(b"S1"));
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert_eq!(
            backups(dir.path()),
            [(SRAM_FILE.to_string(), b"S1".to_vec())]
        );
        let record_now = record(&store).unwrap();
        assert!(record_now.adopted);
        assert_eq!(record_now.held_snapshot_id, Some(4));
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::InSync
        );
        assert_eq!(requests_to(&server, "/api/saves").await, 1);
    }

    #[tokio::test]
    async fn adoption_uploads_nothing_romm_already_has() {
        let server = MockServer::start().await;
        old_routes(&server, json!([old_save(20, b"S")])).await;
        listed(&server, json!([])).await;
        push_answers(&server, 201, snap(6, Some(b"S"), &[("slot-1", b"N")])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S");
        put(dir.path(), "slot-1.state", b"N");
        put(dir.path(), "slot-1.png", b"P");
        let store = store();
        assert_eq!(
            sync(&server, &store, dir.path()).await.unwrap(),
            Outcome::Uploaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        assert!(pushes[0].parts.is_empty());
        let m = &pushes[0].manifest;
        assert_eq!(m["save"]["hash"], h(b"S"));
        assert_eq!(m["states"], json!({CORE: {"slot-1": h(b"N")}}));
        let record = record(&store).unwrap();
        assert!(record.adopted);
        assert_eq!(record.held_snapshot_id, Some(6));
    }

    async fn restore_to(
        server: &MockServer,
        store: &SyncStore,
        dir: &Path,
        snapshot_id: i64,
    ) -> Result<Outcome, RestoreError> {
        restore(
            &client(server),
            store,
            "dev",
            &game(dir),
            Session::default(),
            "c1",
            snapshot_id,
        )
        .await
    }

    /// A device in sync with current 5: save S1 and auto A1 here and on RomM.
    async fn in_sync_at_five(server: &MockServer) -> (tempfile::TempDir, SyncStore) {
        let current = snap(5, Some(b"S1"), &[("auto", b"A1")]);
        listed(server, json!([channel("c1", "default", Some(current))])).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        put(dir.path(), "auto.state", b"A1");
        let store = store();
        held(&store, "c1", 5, Some(b"S1"), &[("auto", b"A1")]);
        (dir, store)
    }

    fn untouched(dir: &Path) {
        assert_eq!(read(dir, SRAM_FILE).unwrap(), b"S1");
        assert_eq!(read(dir, "auto.state").unwrap(), b"A1");
        assert!(backups(dir).is_empty());
    }

    #[tokio::test]
    async fn restore_pushes_the_old_snapshot_as_the_new_current() {
        let server = MockServer::start().await;
        let (dir, store) = in_sync_at_five(&server).await;
        push_answers(&server, 201, snap(6, Some(b"S0"), &[("auto", b"A0")])).await;
        serves(&server, b"S0", 1).await;
        serves(&server, b"A0", 1).await;
        holds(&server, 6, 1).await;
        assert_eq!(
            restore_to(&server, &store, dir.path(), 3).await.unwrap(),
            Outcome::Downloaded
        );
        let pushes = pushes(&server).await;
        assert_eq!(pushes.len(), 1);
        let m = &pushes[0].manifest;
        assert_eq!(m["parent_snapshot_id"], 3);
        assert_eq!(m["expected_current_id"], 5);
        assert_eq!(m["channel_id"], "c1");
        assert_eq!(m["label"], "default");
        assert_eq!(m["rom_file_id"], 7);
        assert!(m.get("save").is_none(), "{m}");
        assert!(m.get("states").is_none(), "{m}");
        assert!(pushes[0].parts.is_empty());
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S0");
        assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A0");
        assert_eq!(
            backups(dir.path()),
            [
                ("auto.state".to_string(), b"A1".to_vec()),
                (SRAM_FILE.to_string(), b"S1".to_vec()),
            ]
        );
        let record = record(&store).unwrap();
        assert_eq!(record.held_snapshot_id, Some(6));
        assert_eq!(record.held_save_hash, Some(h(b"S0")));
        assert_eq!(slots(&record), BTreeMap::from([("auto".into(), h(b"A0"))]));
    }

    #[tokio::test]
    async fn a_restore_romm_took_but_this_device_did_not_says_so() {
        let server = MockServer::start().await;
        let (dir, store) = in_sync_at_five(&server).await;
        push_answers(&server, 201, snap(6, Some(b"S0"), &[("auto", b"A1")])).await;
        Mock::given(method("GET"))
            .and(path(format!("/api/dl/{}", h(b"S0"))))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let result = restore_to(&server, &store, dir.path(), 3).await;
        assert!(
            matches!(result, Err(RestoreError::NotTaken(Error::Status(500)))),
            "{result:?}"
        );
        untouched(dir.path());
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(5));
    }

    #[tokio::test]
    async fn restore_stops_at_a_conflict() {
        let server = MockServer::start().await;
        listed(
            &server,
            json!([channel("c1", "default", Some(snap(5, Some(b"S2"), &[])))]),
        )
        .await;
        no_push(&server).await;
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), SRAM_FILE, b"S1");
        let store = store();
        held(&store, "c1", 4, Some(b"S0"), &[]);
        let before = record(&store);
        let outcome = restore_to(&server, &store, dir.path(), 3).await.unwrap();
        assert!(matches!(outcome, Outcome::Conflict(_)), "{outcome:?}");
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
        assert!(backups(dir.path()).is_empty());
        assert_eq!(record(&store), before);
    }

    #[tokio::test]
    async fn restore_is_refused_while_this_device_is_out_of_sync() {
        let server = MockServer::start().await;
        let (dir, store) = in_sync_at_five(&server).await;
        // A save made here that RomM fails to take.
        put(dir.path(), SRAM_FILE, b"S2");
        push_answers(&server, 500, json!({})).await;
        let result = restore_to(&server, &store, dir.path(), 3).await;
        assert!(
            matches!(result, Err(RestoreError::Failed(Error::Status(500)))),
            "{result:?}"
        );
        let sent = pushes(&server).await;
        assert_eq!(sent.len(), 1);
        assert!(sent[0].manifest.get("parent_snapshot_id").is_none());
        assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S2");
        assert!(backups(dir.path()).is_empty());
        assert_eq!(record(&store).unwrap().held_snapshot_id, Some(5));

        let refused = restore(
            &client(&server),
            &store,
            "dev",
            &game(dir.path()),
            Session {
                hardcore: true,
                core_version: None,
            },
            "c1",
            3,
        )
        .await;
        assert!(
            matches!(
                refused,
                Err(RestoreError::Refused(Refusal::HardcoreSession))
            ),
            "{refused:?}"
        );
        assert_eq!(pushes(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_restore_the_server_refuses_replaces_nothing() {
        let answers = [
            (
                409,
                json!({"hardcore_downgrade": true}),
                "Refused(HardcoreCurrent)",
            ),
            (
                409,
                json!({"branch": snap(6, Some(b"S0"), &[]), "current": snap(7, Some(b"S9"), &[])}),
                "Refused(Moved)",
            ),
            (400, json!({"missing": ["save"]}), "Refused(Incomplete)"),
            (
                404,
                json!({"detail": "parent snapshot"}),
                "Failed(Status(404))",
            ),
        ];
        for (status, body, want) in answers {
            let server = MockServer::start().await;
            let (dir, store) = in_sync_at_five(&server).await;
            let before = record(&store);
            push_answers(&server, status, body.clone()).await;
            let result = restore_to(&server, &store, dir.path(), 3).await;
            assert_eq!(
                format!("{:?}", result.unwrap_err()),
                want,
                "{status} {body}"
            );
            assert_eq!(pushes(&server).await.len(), 1, "{status} {body}");
            untouched(dir.path());
            assert_eq!(record(&store), before, "{status} {body}");
            let downloads = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path().starts_with("/api/dl/"))
                .count();
            assert_eq!(downloads, 0, "{status} {body}");
        }
    }

    #[tokio::test]
    async fn a_restore_from_another_channels_list_is_refused() {
        let server = MockServer::start().await;
        let (dir, store) = in_sync_at_five(&server).await;
        no_push(&server).await;
        let before = record(&store);
        let result = restore(
            &client(&server),
            &store,
            "dev",
            &game(dir.path()),
            Session::default(),
            "c0",
            3,
        )
        .await;
        assert!(
            matches!(result, Err(RestoreError::Refused(Refusal::OtherChannel))),
            "{result:?}"
        );
        untouched(dir.path());
        assert_eq!(record(&store), before);
    }

    #[test]
    fn a_zip_counts_only_when_it_starts_the_bytes() {
        let mut zip = Vec::new();
        {
            let mut w = zip::ZipWriter::new(std::io::Cursor::new(&mut zip));
            w.start_file("a.srm", zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut w, b"x").unwrap();
            w.finish().unwrap();
        }
        assert_eq!(romm_hash(&zip), crate::saves::content_hash(&zip));
        assert_ne!(romm_hash(&zip), h(&zip));
        let mut tail = b"emulator state".to_vec();
        tail.extend_from_slice(&zip);
        assert_eq!(romm_hash(&tail), h(&tail));
        assert_eq!(romm_hash(b"plain"), h(b"plain"));
    }

    mod cards {
        use super::*;
        use wiremock::matchers::body_string_contains;

        const PSX: &str = "swanstation";
        const UNIT: &[u8] = b"this game's saves alone";

        fn psx_game(dir: &Path) -> GameSaves {
            GameSaves {
                emulator: PSX.into(),
                save_emulator: PSX.into(),
                platform_slug: "psx".into(),
                ..game(dir)
            }
        }

        fn card(fill: u8) -> Vec<u8> {
            let mut card = vec![fill; 131_072];
            card[..2].copy_from_slice(b"MC");
            card
        }

        /// A snapshot holding `save` in `format`, as RomM lists a cut card or a whole one.
        fn card_snap(id: i64, save: &[u8], format: &str) -> Value {
            card_snap_as(PSX, id, save, format)
        }

        fn card_snap_as(emulator: &str, id: i64, save: &[u8], format: &str) -> Value {
            json!({
                "id": id, "kind": "channel", "parent_snapshot_id": null,
                "channel_id": "c1", "device": null, "is_hardcore": false, "is_pinned": false,
                "created_at": AT,
                "save": {"id": 50, "content_hash": h(save), "shape": "SINGLE",
                    "format": format, "emulator": emulator, "core": emulator,
                    "download_path": format!("/api/dl/{}", h(save))},
                "states": {},
            })
        }

        fn held_card(
            store: &SyncStore,
            snapshot: i64,
            held: Option<String>,
            local: Option<String>,
        ) {
            held_as(store, PSX, snapshot, held, local);
        }

        fn held_as(
            store: &SyncStore,
            emulator: &str,
            snapshot: i64,
            held: Option<String>,
            local: Option<String>,
        ) {
            let record = ChannelRecord {
                channel_id: "c1".into(),
                held_snapshot_id: Some(snapshot),
                held_created_us: None,
                held_save_hash: held,
                local_save_hash: local,
                states: BTreeMap::new(),
                adopted: true,
            };
            store
                .lock()
                .unwrap()
                .set_channel_record(5, "", emulator, &record);
        }

        fn card_record(store: &SyncStore) -> Option<ChannelRecord> {
            store.lock().unwrap().channel_record(5, "", PSX)
        }

        async fn card_sync(
            server: &MockServer,
            store: &SyncStore,
            dir: &Path,
        ) -> Result<Outcome, Error> {
            sync_channel(
                &client(server),
                store,
                "dev",
                &psx_game(dir),
                Session::default(),
            )
            .await
        }

        async fn merge_answers(server: &MockServer, reply: ResponseTemplate) {
            merge_answers_at(server, "Zelda.srm", reply).await;
        }

        async fn merge_answers_at(server: &MockServer, at: &str, reply: ResponseTemplate) {
            Mock::given(method("POST"))
                .and(path("/api/saves/50/content"))
                .and(query_param("core", PSX))
                .and(query_param("container_path", at))
                .and(query_param("device_id", "dev"))
                .and(body_string_contains("name=\"container\""))
                .respond_with(reply)
                .expect(1)
                .mount(server)
                .await;
        }

        async fn no_conversion(server: &MockServer) {
            Mock::given(method("GET"))
                .and(path("/api/saves/50/content"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(server)
                .await;
        }

        #[tokio::test]
        async fn a_cut_card_is_recorded_and_left_alone() {
            let server = MockServer::start().await;
            let (before, here) = (card(0), card(1));
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(3, &before, "native"))
                )]),
            )
            .await;
            push_answers(&server, 201, card_snap(4, UNIT, "NEUTRAL")).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, &here);
            let store = store();
            held_card(&store, 3, Some(h(&before)), Some(h(&before)));
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::Uploaded
            );
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), here);
            assert!(backups(dir.path()).is_empty());
            let record = card_record(&store).unwrap();
            assert_eq!(record.held_snapshot_id, Some(4));
            assert_eq!(record.held_save_hash, Some(h(UNIT)));
            assert_eq!(record.local_save_hash, Some(h(&here)));

            // The cut card on RomM is this game's own line, and nothing changed on either side.
            let server = MockServer::start().await;
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            no_push(&server).await;
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::InSync
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), here);
        }

        #[tokio::test]
        async fn a_neutral_save_is_merged_into_the_card_here() {
            let server = MockServer::start().await;
            let (here, merged) = (card(1), card(2));
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            merge_answers(
                &server,
                ResponseTemplate::new(200)
                    .set_body_bytes(merged.clone())
                    .insert_header("X-Save-Path", "Zelda.srm"),
            )
            .await;
            serves(&server, UNIT, 0).await;
            no_conversion(&server).await;
            holds(&server, 4, 1).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, &here);
            let store = store();
            held_card(&store, 3, Some(h(&card(0))), Some(h(&here)));
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::Downloaded
            );
            let sent = server.received_requests().await.unwrap();
            let merge = sent
                .iter()
                .find(|r| r.method.as_str() == "POST" && r.url.path() == "/api/saves/50/content")
                .unwrap();
            assert!(merge.body.windows(here.len()).any(|w| w == here.as_slice()));
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), merged);
            assert_eq!(backups(dir.path()), [(SRAM_FILE.to_string(), here)]);
            let record = card_record(&store).unwrap();
            assert_eq!(record.held_snapshot_id, Some(4));
            assert_eq!(record.held_save_hash, Some(h(UNIT)));
            assert_eq!(record.local_save_hash, Some(h(&merged)));

            let server = MockServer::start().await;
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            no_push(&server).await;
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::InSync
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_neutral_save_with_no_card_here_is_asked_for_converted() {
            let server = MockServer::start().await;
            let converted = card(3);
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/api/saves/50/content"))
                .and(query_param("core", PSX))
                .and(query_param("device_id", "dev"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(converted.clone())
                        .insert_header("X-Save-Path", "Zelda.srm"),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/saves/50/content"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(&server)
                .await;
            serves(&server, UNIT, 0).await;
            holds(&server, 4, 1).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            held_card(&store, 3, None, None);
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::Downloaded
            );
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), converted);
            let record = card_record(&store).unwrap();
            assert_eq!(record.held_save_hash, Some(h(UNIT)));
            assert_eq!(record.local_save_hash, Some(h(&converted)));
        }

        /// RomM's answer to a merge or a conversion, and whether it carries a single file's path.
        async fn never_written(reply: Vec<u8>, card_here: bool) {
            let server = MockServer::start().await;
            let here = card(1);
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            Mock::given(path("/api/saves/50/content"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(reply.clone())
                        .insert_header("X-Save-Path", "Zelda.srm"),
                )
                .expect(1)
                .mount(&server)
                .await;
            holds(&server, 4, 0).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            if card_here {
                put(dir.path(), SRAM_FILE, &here);
            }
            let store = store();
            let local = card_here.then(|| h(&here));
            held_card(&store, 3, Some(h(&card(0))), local);
            let before = card_record(&store);
            let outcome = card_sync(&server, &store, dir.path()).await;
            if reply.is_empty() {
                assert!(matches!(outcome, Err(Error::Refused(_))), "{outcome:?}");
            } else {
                assert_eq!(
                    outcome.unwrap(),
                    Outcome::Unreadable,
                    "{} bytes, card here {card_here}",
                    reply.len()
                );
            }
            assert_eq!(read(dir.path(), SRAM_FILE), card_here.then_some(here));
            assert!(backups(dir.path()).is_empty());
            assert_eq!(card_record(&store), before);
        }

        #[tokio::test]
        async fn a_reply_that_is_not_a_card_is_never_written() {
            let mut zip = b"PK\x03\x04".to_vec();
            zip.resize(131_072, 0);
            let mut no_header = card(4);
            no_header[..2].copy_from_slice(b"XX");
            for card_here in [true, false] {
                never_written(UNIT.to_vec(), card_here).await;
                never_written(Vec::new(), card_here).await;
                never_written(card(4)[..131_071].to_vec(), card_here).await;
                never_written(zip.clone(), card_here).await;
                never_written(no_header.clone(), card_here).await;
            }
        }

        #[tokio::test]
        async fn a_native_save_that_is_not_a_card_is_never_written() {
            let server = MockServer::start().await;
            let here = card(1);
            let mut wrong = card(5);
            wrong[..2].copy_from_slice(b"XX");
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, &wrong, "native"))
                )]),
            )
            .await;
            serves(&server, &wrong, 1).await;
            holds(&server, 4, 0).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, &here);
            let store = store();
            held_card(&store, 3, Some(h(&card(0))), Some(h(&here)));
            let before = card_record(&store);
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::Unreadable
            );
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), here);
            assert!(backups(dir.path()).is_empty());
            assert_eq!(card_record(&store), before);
        }

        #[tokio::test]
        async fn a_refused_merge_leaves_everything() {
            let server = MockServer::start().await;
            let here = card(1);
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            merge_answers(
                &server,
                ResponseTemplate::new(422).set_body_json(json!({"detail": "no"})),
            )
            .await;
            holds(&server, 4, 0).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, &here);
            // A state made here would go up in the same sync, were the save readable.
            put(dir.path(), "slot-1.state", b"A");
            let store = store();
            held_card(&store, 3, Some(h(&card(0))), Some(h(&here)));
            let before = card_record(&store);
            assert_eq!(
                card_sync(&server, &store, dir.path()).await.unwrap(),
                Outcome::Unreadable
            );
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), here);
            assert!(backups(dir.path()).is_empty());
            assert_eq!(card_record(&store), before);
        }

        #[tokio::test]
        async fn the_merge_names_the_card_after_the_channels_file() {
            let server = MockServer::start().await;
            let (here, merged) = (card(1), card(2));
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap(4, UNIT, "neutral"))
                )]),
            )
            .await;
            merge_answers_at(
                &server,
                "Crash Bandicoot (USA).srm",
                ResponseTemplate::new(200).set_body_bytes(merged.clone()),
            )
            .await;
            holds(&server, 4, 1).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), SRAM_FILE, &here);
            let store = store();
            held_card(&store, 3, Some(h(&card(0))), Some(h(&here)));
            let game = GameSaves {
                channel_file_name: Some("Crash Bandicoot (USA).cue".into()),
                ..psx_game(dir.path())
            };
            assert_eq!(
                sync_channel(&client(&server), &store, "dev", &game, Session::default())
                    .await
                    .unwrap(),
                Outcome::Downloaded
            );
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), merged);
        }

        /// An 8 MB PS2 card with ECC, as PCSX2 and ARMSX2 create one.
        fn ps2_card(fill: u8) -> Vec<u8> {
            let mut card = vec![fill; 8_650_752];
            card[..28].copy_from_slice(b"Sony PS2 Memory Card Format ");
            card[0x28..0x2A].copy_from_slice(&512u16.to_le_bytes());
            card[0x2A..0x2C].copy_from_slice(&2u16.to_le_bytes());
            card[0x30..0x34].copy_from_slice(&8192u32.to_le_bytes());
            card
        }

        /// A PS2 game on `core` with no card here, whose RomM answers the conversion with `reply`.
        async fn ps2_converted(
            core: &str,
            save_file: &str,
            reply: Vec<u8>,
        ) -> (Outcome, Option<Vec<u8>>) {
            let server = MockServer::start().await;
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap_as("pcsx2", 4, UNIT, "neutral"))
                )]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/api/saves/50/content"))
                .and(query_param("core", "pcsx2"))
                .and(query_param("option", "pcsx2_shared_memory_cards:disabled"))
                .and(query_param("device_id", "dev"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(reply.clone())
                        .insert_header("X-Save-Path", "Crash%20Bandicoot.ps2"),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/saves/50/content"))
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(&server)
                .await;
            serves(&server, UNIT, 0).await;
            holds(&server, 4, u64::from(is_card("ps2", &reply))).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            held_as(&store, "pcsx2", 3, None, None);
            let game = GameSaves {
                emulator: core.into(),
                save_emulator: "pcsx2".into(),
                save_file: save_file.into(),
                platform_slug: "ps2".into(),
                channel_file_name: Some("Crash Bandicoot.chd".into()),
                ..game(dir.path())
            };
            let outcome = sync_channel(&client(&server), &store, "dev", &game, Session::default())
                .await
                .unwrap();
            if outcome == Outcome::Unreadable {
                assert!(backups(dir.path()).is_empty());
                assert_eq!(
                    store
                        .lock()
                        .unwrap()
                        .channel_record(5, "", "pcsx2")
                        .unwrap()
                        .local_save_hash,
                    None
                );
            }
            (outcome, read(dir.path(), save_file))
        }

        #[tokio::test]
        async fn a_ps2_save_with_no_card_here_is_asked_for_as_its_own_card() {
            let converted = ps2_card(3);
            for (core, save_file) in [
                ("pcsx2", "Zelda.ps2"),
                ("armsx2", "pcsx2/memcards/Mcd001.ps2"),
            ] {
                assert_eq!(
                    ps2_converted(core, save_file, converted.clone()).await,
                    (Outcome::Downloaded, Some(converted.clone())),
                    "{core}"
                );
                let short = converted[..converted.len() - 528].to_vec();
                assert_eq!(
                    ps2_converted(core, save_file, short).await,
                    (Outcome::Unreadable, None),
                    "{core}"
                );
                assert_eq!(
                    ps2_converted(core, save_file, UNIT.to_vec()).await,
                    (Outcome::Unreadable, None),
                    "{core}"
                );
            }
        }

        #[test]
        fn the_channel_stem_is_sigils() {
            let dir = Path::new("x");
            let rows = [
                (None, "Zelda"),
                (Some("Crash (USA).cue"), "Crash (USA)"),
                (Some("Crash.v1.1.chd"), "Crash.v1.1"),
                (Some("disc/Game.m3u"), "Game"),
                (Some("disc\\Game.m3u"), "Game"),
                (Some("set.zip#Game.bin"), "Game"),
                (Some(".hidden"), ".hidden"),
                (Some("noext"), "noext"),
            ];
            for (name, want) in rows {
                let game = GameSaves {
                    channel_file_name: name.map(String::from),
                    ..psx_game(dir)
                };
                assert_eq!(channel_stem(&game), want, "{name:?}");
            }
        }

        #[tokio::test]
        async fn a_never_formatted_card_here_is_replaced_not_merged_into() {
            let server = MockServer::start().await;
            let (blank, converted) = (vec![0xFF; 8_650_752], ps2_card(3));
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(card_snap_as("pcsx2", 4, UNIT, "neutral"))
                )]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path("/api/saves/50/content"))
                .and(query_param("option", "pcsx2_shared_memory_cards:disabled"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(converted.clone())
                        .insert_header("X-Save-Path", "Zelda.ps2"),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/saves/50/content"))
                .respond_with(ResponseTemplate::new(422))
                .expect(0)
                .mount(&server)
                .await;
            holds(&server, 4, 1).await;
            no_push(&server).await;
            let dir = tempfile::tempdir().unwrap();
            put(dir.path(), "Zelda.ps2", &blank);
            let store = store();
            held_as(&store, "pcsx2", 3, Some(h(b"old")), Some(h(&blank)));
            let game = GameSaves {
                emulator: "pcsx2".into(),
                save_emulator: "pcsx2".into(),
                save_file: "Zelda.ps2".into(),
                platform_slug: "ps2".into(),
                ..game(dir.path())
            };
            assert_eq!(
                sync_channel(&client(&server), &store, "dev", &game, Session::default())
                    .await
                    .unwrap(),
                Outcome::Downloaded
            );
            assert_eq!(read(dir.path(), "Zelda.ps2").unwrap(), converted);
            assert_eq!(backups(dir.path()), [("Zelda.ps2".to_string(), blank)]);
        }
    }

    /// Orders of events that once lost a save: another device, an answer given late, a kill, or a
    /// sign-out between two steps of a sync.
    mod orders {
        use super::*;
        use crate::saves::{answer_save, sync_sram, sync_states, Keep, SramOutcome};
        use crate::store::StateRecord;
        use crate::swap::fault;

        #[tokio::test]
        async fn a_retired_state_stays_on_romm_when_another_slot_goes_up() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let store = store();
            put(d, SRAM_FILE, b"S0");
            put(d, "auto.state", b"A0");
            put(d, "slot-1.state", b"newslot");
            held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
            listed(
                &server,
                json!([channel(
                    "c1",
                    "default",
                    Some(snap(4, Some(b"S1"), &[("auto", b"A0")]))
                )]),
            )
            .await;
            serves(&server, b"S1", 1).await;
            holds(&server, 4, 1).await;
            push_answers(
                &server,
                201,
                snap(5, Some(b"S1"), &[("slot-1", b"newslot"), ("auto", b"A0")]),
            )
            .await;
            assert_eq!(sync(&server, &store, d).await.unwrap(), Outcome::Uploaded);
            let pushed = pushes(&server).await;
            assert_eq!(
                pushed[0].manifest["states"][CORE]["auto"],
                h(b"A0"),
                "unrelated slot edit removed server auto"
            );
        }

        #[tokio::test]
        async fn a_damaged_copy_of_romms_save_is_no_reason_to_replace_it() {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let server = MockServer::start().await;
            put(d, SRAM_FILE, b"LOCAL");
            old_routes(&server, json!([old_save(21, b"ONLY-SERVER")])).await;
            Mock::given(method("GET"))
                .and(path("/api/saves/21/content"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"partial".to_vec()))
                .mount(&server)
                .await;
            old_uploads(&server, 200, 0).await;
            let db = store();
            let c = client(&server);
            let SramOutcome::Conflict(asked) = sync_sram(&c, &db, "dev", &game(d)).await.unwrap()
            else {
                panic!()
            };
            assert!(answer_save(&c, &db, "dev", &game(d), &asked, Keep::Local)
                .await
                .is_err());
            assert_eq!(read(d, SRAM_FILE).unwrap(), b"LOCAL");
        }

        #[tokio::test]
        async fn a_save_that_arrives_after_the_answer_is_not_replaced() {
            use std::sync::{Arc, Mutex};
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let server = MockServer::start().await;
            put(d, SRAM_FILE, b"LOCAL");
            old_routes(&server, json!([old_save(21, b"SERVER")])).await;
            let live = Arc::new(Mutex::new(b"SERVER".to_vec()));
            let peer = live.clone();
            Mock::given(method("GET"))
                .and(path("/api/saves/21/content"))
                .respond_with(move |_: &wiremock::Request| {
                    let old = std::mem::replace(&mut *peer.lock().unwrap(), b"ONLY-PEER".to_vec());
                    ResponseTemplate::new(200).set_body_bytes(old)
                })
                .mount(&server)
                .await;
            let dest = live.clone();
            Mock::given(method("POST"))
                .and(path("/api/saves"))
                .and(query_param("overwrite", "true"))
                .respond_with(move |req: &wiremock::Request| {
                    assert!(String::from_utf8_lossy(&req.body).contains("LOCAL"));
                    assert!(!req.headers.contains_key("if-match"));
                    *dest.lock().unwrap() = b"LOCAL".to_vec();
                    ResponseTemplate::new(200).set_body_json(old_save(21, b"LOCAL"))
                })
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/saves"))
                .and(query_param("overwrite", "false"))
                .respond_with(ResponseTemplate::new(409))
                .expect(1)
                .mount(&server)
                .await;
            let db = store();
            let c = client(&server);
            let SramOutcome::Conflict(asked) = sync_sram(&c, &db, "dev", &game(d)).await.unwrap()
            else {
                panic!()
            };
            let result = answer_save(&c, &db, "dev", &game(d), &asked, Keep::Local)
                .await
                .unwrap();
            assert!(matches!(result, SramOutcome::Conflict(_)));
            assert!(
                live.lock().unwrap().as_slice() == b"ONLY-PEER"
                    || backups(d).iter().any(|(_, b)| b == b"ONLY-PEER"),
                "intervening upload lost"
            );
        }

        #[tokio::test]
        async fn a_state_changed_within_one_tick_of_romms_clock_is_not_updated_away() {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let db = store();
            let server = MockServer::start().await;
            put(d, "slot-1.state", b"LOCAL-CHANGE");
            db.lock().unwrap().set_state_record(
                5,
                "slot-1",
                &StateRecord {
                    local_md5: h(b"BASE"),
                    remote_id: Some(21),
                    remote_updated_at: Some(AT.into()),
                },
            );
            let remote = json!({"id":21,"rom_id":5,"file_name":"slot-1.nestopia.1-63.state","updated_at":AT,"emulator":CORE,"content_hash":h(b"REMOTE-CHANGE")});
            Mock::given(method("GET"))
                .and(path("/api/states"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([remote])))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/states/21/content"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"REMOTE-CHANGE".to_vec()))
                .mount(&server)
                .await;
            for url in ["/api/states/21", "/api/states/21/file-name"] {
                Mock::given(method("PUT"))
                    .and(path(url))
                    .respond_with(ResponseTemplate::new(200).set_body_json(remote.clone()))
                    .mount(&server)
                    .await;
            }
            let report = sync_states(&client(&server), &db, &game(d), None)
                .await
                .unwrap();
            assert_eq!(report.uploaded, 0);
            assert_eq!(report.conflict.unwrap().slot.as_deref(), Some("slot-1"));
            assert_eq!(requests_to(&server, "/api/states/21").await, 0);
        }

        #[tokio::test]
        async fn a_state_changed_within_one_tick_of_romms_clock_is_not_deleted() {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let db = store();
            let server = MockServer::start().await;
            put(d, "slot-1.state", b"BASE");
            db.lock().unwrap().set_state_record(
                5,
                "slot-1",
                &StateRecord {
                    local_md5: h(b"BASE"),
                    remote_id: Some(21),
                    remote_updated_at: Some(AT.into()),
                },
            );
            crate::saves::delete_state(&db, &game(d), "slot-1").unwrap();
            let remote = json!({"id":21,"rom_id":5,"file_name":"slot-1.nestopia.1-63.state","updated_at":AT,"emulator":CORE,"content_hash":h(b"REMOTE-CHANGE")});
            Mock::given(method("GET"))
                .and(path("/api/states"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([remote])))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/api/states/delete"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/states/21/content"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(b"REMOTE-CHANGE".to_vec()))
                .mount(&server)
                .await;
            sync_states(&client(&server), &db, &game(d), None)
                .await
                .unwrap();
            assert_eq!(read(d, "slot-1.state").unwrap(), b"REMOTE-CHANGE");
            assert_eq!(
                requests_to(&server, "/api/states/delete").await,
                0,
                "deletion removed a new version with the same timestamp"
            );
        }

        #[tokio::test]
        async fn an_answer_is_only_about_the_save_it_was_asked_about() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let db = store();
            put(d, SRAM_FILE, b"LOCAL");
            held(&db, "c1", 3, Some(b"S0"), &[]);
            Mock::given(method("GET"))
                .and(path("/api/channels"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([channel(
                    "c1",
                    "default",
                    Some(snap(4, Some(b"S1"), &[]))
                )])))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            listed(
                &server,
                json!([channel("c1", "default", Some(snap(5, Some(b"S2"), &[])))]),
            )
            .await;
            push_answers(&server, 201, snap(6, Some(b"LOCAL"), &[])).await;
            let Outcome::Conflict(question) = sync(&server, &db, d).await.unwrap() else {
                panic!()
            };
            let result = resolve_channel(
                &client(&server),
                &db,
                "dev",
                &game(d),
                Session::default(),
                &question,
                Keep::Local,
            )
            .await
            .unwrap();
            let req = pushes(&server).await;
            assert!(matches!(
                result,
                Outcome::Conflict(ChannelConflict {
                    snapshot_id: Some(5),
                    ..
                })
            ));
            assert!(req.is_empty());
        }

        #[tokio::test]
        async fn a_sign_out_during_a_download_leaves_the_files_alone() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            let db = store();
            put(d, SRAM_FILE, b"S0");
            held(&db, "c1", 3, Some(b"S0"), &[]);
            listed(
                &server,
                json!([channel("c1", "default", Some(snap(4, Some(b"S1"), &[])))]),
            )
            .await;
            Mock::given(method("GET"))
                .and(path(format!("/api/dl/{}", h(b"S1"))))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_bytes(b"S1".to_vec())
                        .set_delay(std::time::Duration::from_millis(100)),
                )
                .mount(&server)
                .await;
            let (result, ()) = tokio::join!(sync(&server, &db, d), async {
                for _ in 0..1000 {
                    if server.received_requests().await.unwrap().len() >= 2 {
                        db.lock().unwrap().clear_library();
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                panic!("no download started")
            });
            assert!(matches!(result, Err(Error::Cancelled)));
            assert_eq!(
                read(d, SRAM_FILE).unwrap(),
                b"S0",
                "cancelled download installed anyway"
            );
        }

        #[tokio::test]
        async fn a_save_played_here_never_joins_a_state_from_another_device() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            put(dir.path(), SRAM_FILE, b"S1");
            put(dir.path(), "auto.state", b"A0");
            held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
            let current = snap(4, Some(b"S0"), &[("auto", b"A1")]);
            listed(&server, json!([channel("c1", "default", Some(current))])).await;
            let outcome = sync(&server, &store, dir.path()).await.unwrap();
            assert!(matches!(outcome, Outcome::Conflict(_)), "{outcome:?}");
            assert!(pushes(&server).await.is_empty());
            assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
            assert_eq!(read(dir.path(), "auto.state").unwrap(), b"A0");
        }

        #[tokio::test]
        async fn a_state_that_came_with_its_save_goes_on_with_it() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let store = store();
            let current = snap(4, Some(b"S1"), &[("auto", b"A1")]);
            old_routes(&server, json!([])).await;
            listed(&server, json!([channel("c1", "default", Some(current))])).await;
            serves(&server, b"S1", 1).await;
            serves(&server, b"A1", 1).await;
            holds(&server, 4, 1).await;
            let outcome = sync(&server, &store, dir.path()).await.unwrap();
            assert_eq!(outcome, Outcome::Downloaded);
            let game = game(dir.path());
            assert!(crate::saves::may_resume(&game).unwrap());
            put(dir.path(), SRAM_FILE, b"S2");
            assert!(!crate::saves::may_resume(&game).unwrap());
        }

        /// RomP is killed at every step of taking a save whose resume state is older, then started again.

        #[tokio::test]
        async fn a_kill_while_a_save_is_taken_never_deletes_the_state_on_romm() {
            let mut steps = 0;
            loop {
                let server = MockServer::start().await;
                let dir = tempfile::tempdir().unwrap();
                let store = store();
                put(dir.path(), SRAM_FILE, b"S0");
                put(dir.path(), "auto.state", b"A0");
                held(&store, "c1", 3, Some(b"S0"), &[("auto", b"A0")]);
                let current = snap(4, Some(b"S1"), &[("auto", b"A0")]);
                listed(&server, json!([channel("c1", "default", Some(current))])).await;
                Mock::given(method("GET"))
                    .and(path(format!("/api/dl/{}", h(b"S1"))))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(b"S1".to_vec()))
                    .mount(&server)
                    .await;
                Mock::given(method("GET"))
                    .and(path("/api/snapshots/4"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(snap(4, None, &[])))
                    .mount(&server)
                    .await;
                push_answers(&server, 201, snap(5, Some(b"S1"), &[])).await;
                fault::start(steps, fault::Kind::Crash);
                let killed = sync(&server, &store, dir.path()).await;
                if !fault::stop() {
                    assert_eq!(killed.unwrap(), Outcome::Downloaded);
                    break;
                }
                sync(&server, &store, dir.path()).await.unwrap();
                assert!(pushes(&server).await.is_empty(), "killed at step {steps}");
                assert_eq!(read(dir.path(), SRAM_FILE).unwrap(), b"S1");
                assert!(backups(dir.path()).iter().any(|(_, b)| b == b"S0"));
                assert!(backups(dir.path()).iter().any(|(_, b)| b == b"A0"));
                steps += 1;
            }
            assert!(steps > 5, "{steps}");
        }

        /// Another emulator wrote the slot's newest save, which RomM counts before it takes an upload.

        #[tokio::test]
        async fn keeping_the_save_here_works_beside_another_emulators_newer_one() {
            let dir = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            put(dir.path(), SRAM_FILE, b"LOCAL");
            let other = json!({"id": 22, "rom_id": 5, "file_name": "Zelda.srm", "slot": "autosave",
        "updated_at": "2026-12-08T10:00:00+00:00", "content_hash": h(b"OTHER"), "emulator": "fceumm"});
            old_routes(&server, json!([old_save(21, b"OURS"), other])).await;
            let held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            for (id, bytes) in [(21, &b"OURS"[..]), (22, b"OTHER")] {
                let held = held.clone();
                Mock::given(method("GET"))
                    .and(path(format!("/api/saves/{id}/content")))
                    .respond_with(move |_: &wiremock::Request| {
                        held.fetch_or(id == 22, std::sync::atomic::Ordering::SeqCst);
                        ResponseTemplate::new(200).set_body_bytes(bytes.to_vec())
                    })
                    .mount(&server)
                    .await;
            }
            Mock::given(method("POST"))
                .and(path("/api/saves"))
                .and(query_param("overwrite", "false"))
                .respond_with(move |_: &wiremock::Request| {
                    let taken = held.load(std::sync::atomic::Ordering::SeqCst);
                    ResponseTemplate::new(if taken { 200 } else { 409 })
                        .set_body_json(old_save(23, b"LOCAL"))
                })
                .mount(&server)
                .await;
            let store = store();
            let client = client(&server);
            let game = game(dir.path());
            let SramOutcome::Conflict(asked) =
                sync_sram(&client, &store, "dev", &game).await.unwrap()
            else {
                panic!("not asked");
            };
            let answered = answer_save(&client, &store, "dev", &game, &asked, Keep::Local).await;
            assert_eq!(answered.unwrap(), SramOutcome::Uploaded);
            let kept: Vec<Vec<u8>> = backups(dir.path()).into_iter().map(|(_, b)| b).collect();
            assert!(kept.contains(&b"OURS".to_vec()) && kept.contains(&b"OTHER".to_vec()));
        }

        /// One device, a state that is a zip: RomM's hash of it is never its file's.

        #[tokio::test]
        async fn a_zip_state_changed_only_here_goes_up_without_a_question() {
            let zip = |body: &[u8]| {
                use std::io::Write;
                let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
                zip.start_file("state", zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(body).unwrap();
                zip.finish().unwrap().into_inner()
            };
            let (before, now) = (zip(b"before"), zip(b"now"));
            let dir = tempfile::tempdir().unwrap();
            let server = MockServer::start().await;
            let store = store();
            put(dir.path(), "slot-1.state", &now);
            let record = StateRecord {
                local_md5: h(&before),
                remote_id: Some(21),
                remote_updated_at: Some(AT.into()),
            };
            store.lock().unwrap().set_state_record(5, "slot-1", &record);
            let remote = json!({"id": 21, "rom_id": 5, "file_name": "slot-1.nestopia.1-63.state",
        "updated_at": AT, "emulator": CORE, "content_hash": crate::saves::content_hash(&before)});
            Mock::given(method("GET"))
                .and(path("/api/states"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!([remote])))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/api/states/21/content"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(before))
                .mount(&server)
                .await;
            for url in ["/api/states/21", "/api/states/21/file-name"] {
                Mock::given(method("PUT"))
                    .and(path(url))
                    .respond_with(ResponseTemplate::new(200).set_body_json(remote.clone()))
                    .mount(&server)
                    .await;
            }
            let report = sync_states(&client(&server), &store, &game(dir.path()), None).await;
            let report = report.unwrap();
            assert_eq!((report.conflict, report.uploaded), (None, 1));
        }

        #[test]
        fn a_device_alone_is_never_asked() {
            let content = |save: &str, auto: Option<&str>| Content {
                save: Some(save.into()),
                states: auto
                    .map(|hash| ("auto".to_string(), hash.to_string()))
                    .into_iter()
                    .collect(),
            };
            for held in [content("s0", Some("a0")), content("s0", None)] {
                for save in ["s0", "s1"] {
                    for auto in [None, Some("a0"), Some("a1")] {
                        let decision = decide(&held, &held, &content(save, auto), &held);
                        assert_eq!(decision.conflicts, [], "{save} {auto:?}");
                        assert_eq!(decision.take, [], "{save} {auto:?}");
                    }
                }
            }
        }
    }
}
