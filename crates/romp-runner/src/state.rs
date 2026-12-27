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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SramLayout {
    Fixed,
    Gba,
    GenesisPlusGx,
    PicoDrive,
}

impl SramLayout {
    pub fn for_game(core: &str, rom: &Path) -> Self {
        let ext = rom.extension().unwrap_or_default();
        match core {
            "mGBA" if ext.eq_ignore_ascii_case("gba") => Self::Gba,
            "Genesis Plus GX" => Self::GenesisPlusGx,
            "PicoDrive" => Self::PicoDrive,
            _ => Self::Fixed,
        }
    }

    fn accepts(self, len: usize, capacity: usize) -> bool {
        if len >= capacity {
            return len == capacity;
        }
        match self {
            Self::Gba => matches!(len, 512 | 8192 | 32768 | 65536),
            Self::GenesisPlusGx => len > 0 && capacity == 65536,
            Self::Fixed | Self::PicoDrive => false,
        }
    }

    // Genesis Plus GX omits trailing erased bytes. PicoDrive reports zero
    // length only when the entire save is zero. Other cores can temporarily
    // hide bytes that are still part of the save, e.g. mGBA detecting EEPROM.
    fn erased_tail(self, len: usize) -> Option<u8> {
        match self {
            Self::GenesisPlusGx => Some(0xff),
            Self::PicoDrive if len == 0 => Some(0),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct Sram {
    layout: SramLayout,
    baseline: Vec<u8>,
    file_len: usize,
}

impl Sram {
    fn updated(&self, region: &[u8]) -> Option<Self> {
        let erased = self.layout.erased_tail(region.len());
        if region.is_empty() && (erased.is_none() || self.file_len == 0) {
            return None;
        }
        let tail = self.baseline.get(region.len()..).unwrap_or_default();
        if self.baseline.starts_with(region)
            && erased.is_none_or(|byte| tail.iter().all(|&b| b == byte))
        {
            return None;
        }

        let capacity = self.baseline.len().max(region.len());
        let mut baseline = Vec::with_capacity(capacity);
        baseline.extend_from_slice(region);
        if let Some(byte) = erased {
            baseline.resize(capacity, byte);
        } else {
            baseline.extend_from_slice(tail);
        }
        Some(Self {
            layout: self.layout,
            baseline,
            // Cores expecting an exact size must be able to reload even the
            // first save if they temporarily expose a shorter region.
            file_len: match self.layout {
                SramLayout::Fixed | SramLayout::PicoDrive => capacity,
                SramLayout::GenesisPlusGx | SramLayout::Gba => self.file_len.max(region.len()),
            },
        })
    }

    fn file_bytes(&self) -> &[u8] {
        &self.baseline[..self.file_len]
    }
}

/// Save memory on its way to the disk, which can take longer than a frame.
struct Writing {
    thread: JoinHandle<std::io::Result<()>>,
    sram: Sram,
}

pub struct StateManager {
    save_dir: PathBuf,
    states_dir: PathBuf,
    layout: SramLayout,
    last_saved_sram: Option<Sram>,
    /// Whether the save file is one this core couldn't take, which no backup has yet.
    unread: bool,
    /// Whether the save memory that appeared late, with no save to load, isn't on the disk yet.
    unsaved: bool,
    last_check: Instant,
    /// The core had no save memory yet when it loaded the game.
    awaits_memory: bool,
    writing: Option<Writing>,
}

/// The core's save memory, unless it has none yet. An empty region is the one a core shows before
/// it has save memory, or, later, an erased save that `SramLayout` knows about.
fn save_memory<'a>(core: &'a mut lr::Core, frontend: &mut Frontend) -> Option<&'a mut [u8]> {
    unsafe { core.memory_region(lr::RETRO_MEMORY_SAVE_RAM, frontend) }.filter(|r| !r.is_empty())
}

impl StateManager {
    pub fn new(save_dir: &Path, states_dir: &Path) -> Self {
        Self {
            save_dir: save_dir.to_path_buf(),
            states_dir: states_dir.to_path_buf(),
            layout: SramLayout::Fixed,
            last_saved_sram: None,
            unread: false,
            unsaved: false,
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
        layout: SramLayout,
    ) -> std::io::Result<()> {
        self.layout = layout;
        let Some(region) = save_memory(core, frontend) else {
            self.awaits_memory = true;
            return Ok(());
        };
        self.load_sram(region, layout)
    }

    /// Some cores have save memory only once a frame has run. The save goes in as soon as they
    /// do: written to the disk first, that memory would replace the save with nothing.
    pub fn load_late_sram(&mut self, core: &mut lr::Core, frontend: &mut Frontend) {
        if !self.awaits_memory {
            return;
        }
        if let Some(region) = save_memory(core, frontend) {
            self.memory_appeared(region);
        }
    }

    fn memory_appeared(&mut self, region: &mut [u8]) {
        self.awaits_memory = false;
        match self.load_sram(region, self.layout) {
            Err(e) => {
                warn!("the game started without its save, which can't be read: {e}");
                self.unread = true;
                self.last_saved_sram = Some(Sram {
                    layout: self.layout,
                    baseline: region.to_vec(),
                    file_len: 0,
                });
            }
            // With no save to load, the game may have written this memory already, and none of it
            // is on the disk yet.
            Ok(()) if !self.unread => {
                if let Some(sram) = self.last_saved_sram.as_mut().filter(|s| s.file_len == 0) {
                    sram.file_len = sram.baseline.len();
                    self.unsaved = true;
                }
            }
            Ok(()) => {}
        }
    }

    /// The layout decides which sizes of save load. A save of another size stays out of the game,
    /// and is backed up before the first write over it.
    fn load_sram(&mut self, region: &mut [u8], layout: SramLayout) -> std::io::Result<()> {
        self.layout = layout;
        let file_len = match std::fs::read(self.sram_path()) {
            Ok(bytes) if layout.accepts(bytes.len(), region.len()) => {
                region[..bytes.len()].copy_from_slice(&bytes);
                if layout == SramLayout::GenesisPlusGx {
                    region[bytes.len()..].fill(0xff);
                }
                info!(len = bytes.len(), "SRAM loaded");
                bytes.len()
            }
            Ok(bytes) => {
                warn!(
                    file = bytes.len(),
                    core = region.len(),
                    "the save is a size this core can't take, so the game starts without it"
                );
                self.unread = true;
                0
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        self.last_saved_sram = Some(Sram {
            layout,
            baseline: region.to_vec(),
            file_len,
        });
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
            self.load_late_sram(core, frontend);
            let region = unsafe { core.memory_region(lr::RETRO_MEMORY_SAVE_RAM, frontend) };
            if let Some(sram) = region.and_then(|region| self.changed(region)) {
                self.start_writing(sram);
            }
        }
        written
    }

    pub fn flush_sram(&mut self, core: &mut lr::Core, frontend: &mut Frontend) -> bool {
        let written = self.finish_writing();
        self.load_late_sram(core, frontend);
        match unsafe { core.memory_region(lr::RETRO_MEMORY_SAVE_RAM, frontend) } {
            Some(region) => self.flush_region(region) || written,
            None => written,
        }
    }

    /// The save to write for this save memory, when it changed since the last one written.
    fn changed(&self, region: &[u8]) -> Option<Sram> {
        let last = self.last_saved_sram.as_ref()?;
        last.updated(region)
            .or_else(|| self.unsaved.then(|| last.clone()))
    }

    fn flush_region(&mut self, region: &[u8]) -> bool {
        self.changed(region)
            .is_some_and(|sram| self.write_sram(sram))
    }

    fn start_writing(&mut self, sram: Sram) {
        if !self.kept_unread() {
            return;
        }
        let (path, bytes) = (self.sram_path(), sram.file_bytes().to_vec());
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

    fn note_written(&mut self, result: std::io::Result<()>, sram: Sram) -> bool {
        match result {
            Ok(()) => {
                self.last_saved_sram = Some(sram);
                self.unsaved = false;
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

    fn write_sram(&mut self, sram: Sram) -> bool {
        if !self.kept_unread() {
            return false;
        }
        let result = write_atomic(&self.sram_path(), sram.file_bytes());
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
    fn save_layout_follows_the_core_and_the_unpacked_game() {
        use SramLayout::*;
        for (core, file, expected) in [
            ("Genesis Plus GX", "test.md", GenesisPlusGx),
            ("Genesis Plus GX", "test.sms", GenesisPlusGx),
            ("Genesis Plus GX", "test.gg", GenesisPlusGx),
            ("Genesis Plus GX", "test.sg", GenesisPlusGx),
            ("PicoDrive", "test.32x", PicoDrive),
            ("mGBA", "test.GBA", Gba),
            ("mGBA", "test.gbc", Fixed),
            ("melonDS DS", "test.nds", Fixed),
        ] {
            assert_eq!(SramLayout::for_game(core, Path::new(file)), expected);
        }
    }

    #[test]
    fn genesis_plus_gx_reopens_short_saves_and_leaves_padding_alone() {
        let dir = tempfile::tempdir().unwrap();
        for len in [1, 258, 65536] {
            let mut saves = StateManager::new(dir.path(), dir.path());
            let mut ram = vec![0; 65536];
            let mut original = vec![0xff; len];
            original[0] = 7;
            std::fs::write(saves.sram_path(), &original).unwrap();
            saves
                .load_sram(&mut ram, SramLayout::GenesisPlusGx)
                .unwrap();
            assert_eq!(ram[0], 7);
            assert!(ram[1..].iter().all(|&b| b == 0xff));
            assert!(!saves.flush_region(&ram[..1]));
            assert_eq!(std::fs::read(saves.sram_path()).unwrap(), original);
        }
        assert!(!SramLayout::GenesisPlusGx.accepts(0, 65536));
        assert!(!SramLayout::GenesisPlusGx.accepts(65537, 65536));
        assert!(!SramLayout::Fixed.accepts(258, 65536));
    }

    #[test]
    fn genesis_plus_gx_persists_partial_and_complete_erases() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        let mut ram = vec![0xff; 65536];
        saves
            .load_sram(&mut ram, SramLayout::GenesisPlusGx)
            .unwrap();
        assert!(!saves.flush_region(&[]));
        assert!(!saves.sram_path().exists());
        assert!(saves.flush_region(&[1, 2, 3]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [1, 2, 3]);
        assert!(saves.flush_region(&[1]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [1, 0xff, 0xff]);
        assert!(saves.flush_region(&[]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [0xff; 3]);
        assert!(!saves.flush_region(&[]));
    }

    #[test]
    fn picodrive_reports_a_zeroed_save_as_an_empty_region() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        saves.load_sram(&mut [0; 4], SramLayout::PicoDrive).unwrap();
        assert!(!saves.flush_region(&[]));
        assert!(saves.flush_region(&[1, 2, 3, 4]));
        assert!(saves.flush_region(&[]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [0; 4]);
        assert!(!saves.flush_region(&[]));
        assert!(!SramLayout::PicoDrive.accepts(2, 4));
    }

    #[test]
    fn a_temporary_shrink_keeps_the_rest_of_a_fixed_size_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        saves
            .load_sram(&mut [1, 2, 3, 4], SramLayout::Fixed)
            .unwrap();
        assert!(!saves.flush_region(&[1, 2]));
        assert!(saves.flush_region(&[1, 9]));
        assert!(!saves.flush_region(&[]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [1, 9, 3, 4]);
        assert!(!saves.flush_region(&[1, 9, 3, 4]));
    }

    #[test]
    fn gba_detection_leaves_the_file_and_unused_memory_alone() {
        let dir = tempfile::tempdir().unwrap();
        for size in [512, 8192, 32768, 65536, 131072] {
            let mut saves = StateManager::new(dir.path(), dir.path());
            let original = vec![7; size];
            std::fs::write(saves.sram_path(), &original).unwrap();
            let mut ram = vec![0xff; 131072];
            saves.load_sram(&mut ram, SramLayout::Gba).unwrap();
            assert_eq!(ram[..size], original);
            assert!(ram[size..].iter().all(|&b| b == 0xff));
            assert!(!saves.flush_region(&ram[..512]));
            assert!(!saves.flush_region(&ram[..8192]));
            assert_eq!(std::fs::read(saves.sram_path()).unwrap(), original);
        }
    }

    #[test]
    fn an_early_eeprom_write_preserves_bytes_the_game_can_access_later() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        let mut expected = vec![7; 8192];
        expected[1024] = 42;
        std::fs::write(saves.sram_path(), &expected).unwrap();
        let mut ram = vec![0xff; 131072];
        saves.load_sram(&mut ram, SramLayout::Gba).unwrap();
        ram[0] = 1;
        expected[0] = 1;
        assert!(saves.flush_region(&ram[..512]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), expected);
        assert!(!saves.flush_region(&ram[..8192]));
        ram[1024] = 2;
        expected[1024] = 2;
        assert!(saves.flush_region(&ram[..8192]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), expected);
    }

    #[test]
    fn a_new_gba_save_grows_only_after_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        let mut ram = vec![0xff; 131072];
        saves.load_sram(&mut ram, SramLayout::Gba).unwrap();
        assert!(!saves.flush_region(&ram[..512]));
        assert!(!saves.sram_path().exists());
        ram[1] = 1;
        assert!(saves.flush_region(&ram[..512]));
        assert!(!saves.flush_region(&ram[..8192]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), ram[..512]);
        ram[1024] = 2;
        assert!(saves.flush_region(&ram[..8192]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), ram[..8192]);
    }

    #[test]
    fn a_failed_write_leaves_the_change_pending() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::write(saves.sram_path(), [7; 4]).unwrap();
        let mut ram = [0; 4];
        saves.load_sram(&mut ram, SramLayout::Fixed).unwrap();
        assert_eq!(ram, [7; 4]);
        ram[0] = 9;
        let tmp = saves.sram_path().with_extension("tmp");
        std::fs::create_dir(&tmp).unwrap();
        assert!(!saves.flush_region(&ram));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [7; 4]);
        std::fs::remove_dir(tmp).unwrap();
        assert!(saves.flush_region(&ram));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), ram);
        assert!(!saves.flush_region(&ram));
    }

    #[test]
    fn a_read_error_is_not_a_missing_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::create_dir(saves.sram_path()).unwrap();
        assert!(saves.load_sram(&mut [0; 4], SramLayout::Fixed).is_err());
        std::fs::remove_dir(saves.sram_path()).unwrap();
        assert!(!saves.flush_region(&[1; 4]));
    }

    #[test]
    fn only_known_gba_sizes_can_load_into_a_larger_region() {
        for (size, layout) in [
            (512, SramLayout::Fixed),
            (513, SramLayout::Gba),
            (131073, SramLayout::Gba),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut saves = StateManager::new(dir.path(), dir.path());
            std::fs::write(saves.sram_path(), vec![7; size]).unwrap();
            let mut ram = vec![0; 131072];
            saves.load_sram(&mut ram, layout).unwrap();
            assert!(saves.save_not_read(), "{size} bytes");
            assert!(ram.iter().all(|&b| b == 0), "{size} bytes");
        }
    }

    #[test]
    fn incompatible_saves_are_left_untouched_until_they_are_backed_up() {
        for size in [2, 8] {
            let dir = tempfile::tempdir().unwrap();
            let mut saves = StateManager::new(dir.path(), dir.path());
            std::fs::write(saves.sram_path(), [7; 4]).unwrap();
            let mut ram = vec![0; size];
            saves.load_sram(&mut ram, SramLayout::Fixed).unwrap();
            assert!(saves.save_not_read());
            assert!(ram.iter().all(|&b| b == 0));
            assert!(!saves.flush_region(&ram));
            assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [7; 4]);
            ram[0] = 1;
            assert!(saves.flush_region(&ram));
            assert_eq!(std::fs::read(saves.sram_path()).unwrap(), ram);
            let (_, kept) = save_file::stamped_backups(dir.path()).pop().unwrap();
            assert_eq!(std::fs::read(kept.join("game.srm")).unwrap(), [7; 4]);
        }
    }

    #[test]
    fn late_save_memory_can_create_a_save_and_gets_the_one_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        // The game's first save is what makes its memory show.
        saves.memory_appeared(&mut [7; 4]);
        assert!(saves.flush_region(&[7; 4]));
        assert!(!saves.flush_region(&[7; 4]));
        let mut saves = StateManager::new(dir.path(), dir.path());
        let mut ram = [0; 4];
        saves.memory_appeared(&mut ram);
        assert_eq!(ram, [7; 4]);
        assert!(!saves.flush_region(&ram));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [7; 4]);
    }

    #[test]
    fn late_save_memory_with_no_save_is_written_whole_once_even_if_it_shrinks() {
        for shown in [&[1, 9][..], &[1, 2], &[1, 2, 3, 4]] {
            let dir = tempfile::tempdir().unwrap();
            let mut saves = StateManager::new(dir.path(), dir.path());
            saves.memory_appeared(&mut [1, 2, 3, 4]);
            assert!(saves.flush_region(shown));
            let mut expected = [1, 2, 3, 4];
            expected[..shown.len()].copy_from_slice(shown);
            assert_eq!(std::fs::read(saves.sram_path()).unwrap(), expected);
            assert!(!saves.flush_region(shown));
        }
    }

    #[test]
    fn late_save_memory_that_did_not_change_leaves_a_save_it_could_not_take() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::write(saves.sram_path(), [7; 3]).unwrap();
        saves.memory_appeared(&mut [0; 4]);
        assert!(saves.save_not_read());
        assert!(!saves.flush_region(&[0; 4]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [7; 3]);
        assert!(!dir.path().join("backup").exists());
        assert!(saves.flush_region(&[1; 4]));
        let (_, kept) = save_file::stamped_backups(dir.path()).pop().unwrap();
        assert_eq!(std::fs::read(kept.join("game.srm")).unwrap(), [7; 3]);
    }

    #[test]
    fn late_save_memory_loads_the_sizes_its_layout_knows() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        saves.layout = SramLayout::GenesisPlusGx;
        std::fs::write(saves.sram_path(), [7, 0xff]).unwrap();
        let mut ram = vec![0; 65536];
        saves.memory_appeared(&mut ram);
        assert!(!saves.save_not_read());
        assert_eq!(ram[0], 7);
        assert!(ram[1..].iter().all(|&b| b == 0xff));
        assert!(!saves.flush_region(&ram[..1]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [7, 0xff]);

        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        saves.layout = SramLayout::Gba;
        std::fs::write(saves.sram_path(), [7; 513]).unwrap();
        let mut ram = vec![0; 131072];
        saves.memory_appeared(&mut ram);
        assert!(saves.save_not_read());
        ram[0] = 1;
        assert!(saves.flush_region(&ram[..512]));
        let (_, kept) = save_file::stamped_backups(dir.path()).pop().unwrap();
        assert_eq!(std::fs::read(kept.join("game.srm")).unwrap(), [7; 513]);
    }

    #[test]
    fn a_short_save_is_written_by_the_writer_thread_at_its_own_size() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        let mut expected = vec![7; 8192];
        std::fs::write(saves.sram_path(), &expected).unwrap();
        let mut ram = vec![0xff; 131072];
        saves.load_sram(&mut ram, SramLayout::Gba).unwrap();
        ram[0] = 1;
        expected[0] = 1;
        let sram = saves.changed(&ram[..512]).unwrap();
        saves.start_writing(sram);
        assert!(saves.finish_writing());
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), expected);
        assert!(saves.changed(&ram[..8192]).is_none());
    }

    #[test]
    fn an_erased_picodrive_save_leaves_one_that_was_not_read_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::write(saves.sram_path(), [7; 3]).unwrap();
        saves.load_sram(&mut [1; 4], SramLayout::PicoDrive).unwrap();
        assert!(saves.save_not_read());
        assert!(!saves.flush_region(&[]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [7; 3]);
        assert!(saves.flush_region(&[2; 4]));
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), [2; 4]);
        let (_, kept) = save_file::stamped_backups(dir.path()).pop().unwrap();
        assert_eq!(std::fs::read(kept.join("game.srm")).unwrap(), [7; 3]);
    }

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
        saves.load_sram(&mut region, SramLayout::Fixed).unwrap();
        assert!(saves.save_not_read());
        assert_eq!(region, [0; 4]);
        // Nothing saved in the game yet, so nothing is written and no backup made.
        assert!(!saves.flush_region(&region));
        assert!(!dir.path().join("backup").exists());
        // No backup, no write.
        std::fs::write(dir.path().join("backup"), b"in the way").unwrap();
        assert!(!saves.flush_region(&[1; 4]));
        assert_eq!(std::fs::read(&save).unwrap(), b"another emulator's");
        std::fs::remove_file(dir.path().join("backup")).unwrap();
        for played in [vec![1; 4], vec![2; 4]] {
            assert!(saves.flush_region(&played));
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
            saves.load_sram(&mut region, SramLayout::Fixed).unwrap();
            assert!(!saves.save_not_read());
            assert_eq!(region, before.unwrap_or_default());
            assert!(saves.flush_region(&[1; 4]));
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
        assert_eq!(
            saves.last_saved_sram.as_ref().map(Sram::file_bytes),
            Some(&b"ONLY"[..])
        );
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), b"ONLY");
    }

    #[test]
    fn a_save_that_cannot_be_read_late_stays_until_it_is_backed_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        std::fs::create_dir(saves.sram_path()).unwrap();
        saves.memory_appeared(&mut [0; 4]);
        assert!(saves.save_not_read());
        assert!(!saves.flush_region(b"NEXT"));
        std::fs::remove_dir(saves.sram_path()).unwrap();
        std::fs::write(saves.sram_path(), b"ONLY").unwrap();
        assert!(saves.flush_region(b"NEXT"));
        let (_, kept) = save_file::stamped_backups(dir.path()).pop().unwrap();
        assert_eq!(std::fs::read(kept.join("game.srm")).unwrap(), b"ONLY");
    }

    #[test]
    fn save_memory_written_beside_the_game_is_what_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = StateManager::new(dir.path(), dir.path());
        saves.start_writing(Sram {
            layout: SramLayout::Fixed,
            baseline: b"ONE!".to_vec(),
            file_len: 4,
        });
        assert!(saves.finish_writing());
        assert!(!saves.finish_writing(), "said once");
        assert_eq!(std::fs::read(saves.sram_path()).unwrap(), b"ONE!");
        assert_eq!(
            saves.last_saved_sram.as_ref().map(Sram::file_bytes),
            Some(&b"ONE!"[..])
        );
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
