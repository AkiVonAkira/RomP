use crate::frontend::Frontend;
use romp_libretro as lr;
use romp_proto::save_file;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{info, warn};

const SRAM_CHECK: Duration = Duration::from_secs(2);

pub fn slot_file_name(slot: u8) -> String {
    if (1..=5).contains(&slot) {
        format!("slot-{slot}.state")
    } else {
        "auto.state".to_string()
    }
}

/// DOSBox Pure names its save after the file it is given, which for a game unpacked from a 7z
/// or a CD-only zip is the file inside, while RomP brings the save down under the archive's name.
pub fn hand_dos_save_over(save_dir: &Path, rom: &Path, effective: &Path) {
    let save = |path: &Path| {
        path.file_stem()
            .map(|stem| save_dir.join(format!("{}.pure.zip", stem.to_string_lossy())))
    };
    let (Some(from), Some(to)) = (save(rom), save(effective)) else {
        return;
    };
    if from == to || !from.exists() || to.exists() {
        return;
    }
    match std::fs::rename(&from, &to) {
        Ok(()) => info!(from = %from.display(), to = %to.display(), "DOS save moved"),
        Err(e) => warn!("move DOS save: {e}"),
    }
}

pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    save_file::replace(&path.with_extension("tmp"), path, data)
}

/// Copies a file into the backups RomP keeps beside it, in a folder named after the time as its
/// others are.
fn back_up(path: &Path) -> std::io::Result<PathBuf> {
    let bytes = std::fs::read(path)?;
    let folder = save_file::new_backup_dir(path.parent().unwrap_or(Path::new(".")))?;
    let copy = folder.join(path.file_name().unwrap_or_default());
    save_file::write(&copy, &bytes)?;
    Ok(copy)
}

/// Save memory on its way to the disk, which can take longer than a frame.
struct Writing {
    thread: JoinHandle<std::io::Result<()>>,
    sram: Vec<u8>,
}

pub struct StateManager {
    save_dir: PathBuf,
    states_dir: PathBuf,
    last_saved_sram: Option<Vec<u8>>,
    /// Whether the save file is one this core couldn't take, which no backup has yet.
    unread: bool,
    last_check: Instant,
    /// The core had no save memory yet when it loaded the game.
    awaits_memory: bool,
    writing: Option<Writing>,
}

impl StateManager {
    pub fn new(save_dir: &Path, states_dir: &Path) -> Self {
        Self {
            save_dir: save_dir.to_path_buf(),
            states_dir: states_dir.to_path_buf(),
            last_saved_sram: None,
            unread: false,
            last_check: Instant::now(),
            awaits_memory: false,
            writing: None,
        }
    }

    fn sram_path(&self) -> PathBuf {
        self.save_dir.join("game.srm")
    }

    /// Fails when there is a save that can't be read: the game would start without it, and then
    /// write over it.
    pub fn load_initial_sram(
        &mut self,
        core: &mut lr::Core,
        frontend: &mut Frontend,
    ) -> std::io::Result<()> {
        let Some(region) = (unsafe { core.memory_region(lr::RETRO_MEMORY_SAVE_RAM, frontend) })
        else {
            self.awaits_memory = true;
            return Ok(());
        };
        self.load_sram(region)
    }

    /// Some cores have save memory only once a frame has run. The save goes in as soon as they
    /// do: written to the disk first, that memory would replace the save with nothing.
    pub fn load_late_sram(&mut self, core: &mut lr::Core, frontend: &mut Frontend) {
        if !self.awaits_memory {
            return;
        }
        if let Some(region) = unsafe { core.memory_region(lr::RETRO_MEMORY_SAVE_RAM, frontend) } {
            self.memory_appeared(region);
        }
    }

    fn memory_appeared(&mut self, region: &mut [u8]) {
        self.awaits_memory = false;
        if let Err(e) = self.load_sram(region) {
            warn!("the game started without its save, which can't be read: {e}");
            self.unread = true;
            self.last_saved_sram = Some(region.to_vec());
        }
    }

    fn load_sram(&mut self, region: &mut [u8]) -> std::io::Result<()> {
        match std::fs::read(self.sram_path()) {
            Ok(bytes) if bytes.len() == region.len() => {
                region.copy_from_slice(&bytes);
                info!(len = bytes.len(), "SRAM loaded");
            }
            Ok(bytes) => {
                warn!(
                    file = bytes.len(),
                    core = region.len(),
                    "the save is another size than this core's, so the game starts without it"
                );
                self.unread = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.last_saved_sram = Some(region.to_vec());
        Ok(())
    }

    /// Whether there is a save the game had to start without.
    pub fn save_not_read(&self) -> bool {
        self.unread
    }

    /// Whether a save has reached the disk since the last call.
    pub fn tick_sram(&mut self, core: &mut lr::Core, frontend: &mut Frontend) -> bool {
        let done = self
            .writing
            .as_ref()
            .is_some_and(|w| w.thread.is_finished());
        let written = done && self.finish_writing();
        if self.last_check.elapsed() >= SRAM_CHECK && self.writing.is_none() {
            self.last_check = Instant::now();
            if let Some(sram) = self.changed_sram(core, frontend) {
                self.start_writing(sram);
            }
        }
        written
    }

    pub fn flush_sram(&mut self, core: &mut lr::Core, frontend: &mut Frontend) -> bool {
        let written = self.finish_writing();
        match self.changed_sram(core, frontend) {
            Some(sram) => self.write_sram(sram),
            None => written,
        }
    }

    fn changed_sram(&mut self, core: &mut lr::Core, frontend: &mut Frontend) -> Option<Vec<u8>> {
        self.load_late_sram(core, frontend);
        let region = unsafe { core.memory_region(lr::RETRO_MEMORY_SAVE_RAM, frontend) }?;
        (self.last_saved_sram.as_deref() != Some(&*region)).then(|| region.to_vec())
    }

    fn start_writing(&mut self, sram: Vec<u8>) {
        if !self.kept_unread() {
            return;
        }
        let (path, bytes) = (self.sram_path(), sram.clone());
        let thread = std::thread::spawn(move || write_atomic(&path, &bytes));
        self.writing = Some(Writing { thread, sram });
    }

    fn finish_writing(&mut self) -> bool {
        let Some(Writing { thread, sram }) = self.writing.take() else {
            return false;
        };
        let result = thread
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("the writer stopped")));
        self.note_written(result, sram)
    }

    fn note_written(&mut self, result: std::io::Result<()>, sram: Vec<u8>) -> bool {
        match result {
            Ok(()) => {
                self.last_saved_sram = Some(sram);
                true
            }
            Err(e) => {
                warn!("write SRAM: {e}");
                false
            }
        }
    }

    /// Whether the save file may be replaced: one the game started without is backed up first.
    fn kept_unread(&mut self) -> bool {
        if !self.unread {
            return true;
        }
        match back_up(&self.sram_path()) {
            Ok(copy) => info!(copy = %copy.display(), "kept the save that wasn't read"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!("the save that wasn't read stays, as it can't be backed up: {e}");
                return false;
            }
        }
        self.unread = false;
        true
    }

    fn write_sram(&mut self, sram: Vec<u8>) -> bool {
        if self.last_saved_sram.as_deref() == Some(&sram[..]) || !self.kept_unread() {
            return false;
        }
        let result = write_atomic(&self.sram_path(), &sram);
        self.note_written(result, sram)
    }

    pub fn save_state(&self, slot: u8, core: &mut lr::Core, frontend: &mut Frontend) -> bool {
        let data = match core.serialize(frontend) {
            Ok(d) => d,
            Err(e) => {
                warn!("serialize: {e}");
                return false;
            }
        };
        match write_atomic(&self.states_dir.join(slot_file_name(slot)), trimmed(&data)) {
            Ok(()) => true,
            Err(e) => {
                warn!("write state: {e}");
                false
            }
        }
    }

    pub fn load_state(&self, slot: u8, core: &mut lr::Core, frontend: &mut Frontend) -> bool {
        match self.try_load_state(slot, core, frontend) {
            Ok(()) => true,
            Err(e) => {
                warn!("{e}");
                false
            }
        }
    }

    pub fn try_load_state(
        &self,
        slot: u8,
        core: &mut lr::Core,
        frontend: &mut Frontend,
    ) -> Result<(), String> {
        let data = std::fs::read(self.states_dir.join(slot_file_name(slot)))
            .map_err(|e| format!("read state: {e}"))?;
        let data = padded(data, core.serialize_size(frontend));
        core.unserialize(&data, frontend)
            .map_err(|e| format!("unserialize: {e}"))
    }

    pub fn save_on_shutdown(
        &mut self,
        core: &mut lr::Core,
        frontend: &mut Frontend,
        auto_state: bool,
    ) {
        self.flush_sram(core, frontend);
        if auto_state {
            self.save_state(0, core, frontend);
        }
    }
}

// Some cores report a fixed maximum size and leave the rest zeroed; the zeros are
// not stored, and come back as padding when the state is loaded.
fn trimmed(data: &[u8]) -> &[u8] {
    let end = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    &data[..end.max(1).min(data.len())]
}

fn padded(mut data: Vec<u8>, size: usize) -> Vec<u8> {
    if data.len() < size {
        data.resize(size, 0);
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_zeros_are_not_stored_and_come_back_on_load() {
        let state = [7, 0, 3, 0, 0, 0, 0, 0];
        let stored = trimmed(&state);
        assert_eq!(stored, [7, 0, 3]);
        assert_eq!(padded(stored.to_vec(), state.len()), state);
        assert_eq!(padded(state.to_vec(), 4), state);
        assert_eq!(trimmed(&[0, 0]), [0]);
    }

    #[test]
    fn a_dos_save_follows_the_file_unpacked_from_its_archive() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Stonekeep.pure.zip"), b"from romm").unwrap();
        hand_dos_save_over(
            dir.path(),
            Path::new("/roms/Stonekeep.zip"),
            Path::new("/tmp/1/STONEKEEP (CD).cue"),
        );
        assert_eq!(
            std::fs::read(dir.path().join("STONEKEEP (CD).pure.zip")).unwrap(),
            b"from romm"
        );
        assert!(!dir.path().join("Stonekeep.pure.zip").exists());
    }

    #[test]
    fn a_dos_save_already_under_the_unpacked_name_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Stonekeep.pure.zip"), b"old").unwrap();
        std::fs::write(dir.path().join("SK.pure.zip"), b"played").unwrap();
        hand_dos_save_over(
            dir.path(),
            Path::new("/r/Stonekeep.7z"),
            Path::new("/t/SK.zip"),
        );
        assert_eq!(
            std::fs::read(dir.path().join("SK.pure.zip")).unwrap(),
            b"played"
        );
        assert!(dir.path().join("Stonekeep.pure.zip").exists());
    }

    #[test]
    fn a_dos_game_started_from_its_own_file_needs_no_move() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Doom.pure.zip"), b"save").unwrap();
        hand_dos_save_over(
            dir.path(),
            Path::new("/r/Doom.zip"),
            Path::new("/r/Doom.zip"),
        );
        assert_eq!(
            std::fs::read(dir.path().join("Doom.pure.zip")).unwrap(),
            b"save"
        );
    }

    #[test]
    fn a_save_of_another_size_is_backed_up_before_the_first_write_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let save = dir.path().join("game.srm");
        std::fs::write(&save, b"another emulator's").unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        let mut region = [0u8; 4];
        saves.load_sram(&mut region).unwrap();
        assert!(saves.save_not_read());
        assert_eq!(region, [0; 4]);
        // Nothing saved in the game yet, so nothing is written and no backup made.
        assert!(!saves.write_sram(region.to_vec()));
        assert!(!dir.path().join("backup").exists());
        // No backup, no write.
        std::fs::write(dir.path().join("backup"), b"in the way").unwrap();
        assert!(!saves.write_sram(vec![1; 4]));
        assert_eq!(std::fs::read(&save).unwrap(), b"another emulator's");
        std::fs::remove_file(dir.path().join("backup")).unwrap();
        for played in [vec![1; 4], vec![2; 4]] {
            assert!(saves.write_sram(played.clone()));
            assert_eq!(std::fs::read(&save).unwrap(), played);
        }
        let backups: Vec<_> = std::fs::read_dir(dir.path().join("backup"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(backups.len(), 1);
        let stamp = backups[0].file_name().unwrap().to_str().unwrap();
        assert!(stamp.len() == 15 && stamp.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(
            std::fs::read(backups[0].join("game.srm")).unwrap(),
            b"another emulator's"
        );
    }

    #[test]
    fn a_save_that_was_read_or_absent_needs_no_backup() {
        for before in [Some([7u8; 4]), None] {
            let dir = tempfile::tempdir().unwrap();
            let save = dir.path().join("game.srm");
            if let Some(bytes) = before {
                std::fs::write(&save, bytes).unwrap();
            }
            let mut saves = StateManager::new(dir.path(), dir.path());
            let mut region = [0u8; 4];
            saves.load_sram(&mut region).unwrap();
            assert!(!saves.save_not_read());
            assert_eq!(region, before.unwrap_or_default());
            assert!(saves.write_sram(vec![1; 4]));
            assert!(!dir.path().join("backup").exists());
        }
    }

    #[test]
    fn save_memory_that_appears_late_gets_the_save_and_never_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::write(saves.sram_path(), b"ONLY").unwrap();
        let mut region = [0; 4];
        saves.awaits_memory = true;
        saves.memory_appeared(&mut region);
        assert_eq!(&region, b"ONLY");
        assert_eq!(saves.last_saved_sram.as_deref(), Some(&b"ONLY"[..]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), b"ONLY");
    }

    #[test]
    fn a_save_that_cannot_be_read_late_stays_until_it_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::create_dir(saves.sram_path()).unwrap();
        saves.memory_appeared(&mut [0; 4]);
        assert!(saves.save_not_read());
        assert!(!saves.write_sram(b"NEXT".to_vec()));
        std::fs::remove_dir(saves.sram_path()).unwrap();
        std::fs::write(saves.sram_path(), b"ONLY").unwrap();
        assert!(saves.write_sram(b"NEXT".to_vec()));
        let (_, kept) = save_file::stamped_backups(dir.path()).pop().unwrap();
        assert_eq!(std::fs::read(kept.join("game.srm")).unwrap(), b"ONLY");
    }

    #[test]
    fn save_memory_written_beside_the_game_is_what_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        saves.start_writing(b"ONE!".to_vec());
        assert!(saves.finish_writing());
        assert!(!saves.finish_writing(), "said once");
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), b"ONE!");
        assert_eq!(saves.last_saved_sram.as_deref(), Some(&b"ONE!"[..]));
    }

    #[test]
    fn slot_names() {
        assert_eq!(slot_file_name(0), "auto.state");
        assert_eq!(slot_file_name(1), "slot-1.state");
        assert_eq!(slot_file_name(5), "slot-5.state");
        assert_eq!(slot_file_name(9), "auto.state");
    }

    #[test]
    fn write_atomic_replaces_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.srm");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
