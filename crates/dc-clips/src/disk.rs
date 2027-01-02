//! The file the older video of a long recording waits in, so that it does not have to stay in memory.
//!
//! The file is divided into blocks of one size. A block is written once, belongs to the pictures in it, and is free for
//! others when the last of them is dropped, by the buffer and by every clip that is being saved. So the file grows to
//! what the buffer needs and no further. All of this runs on the writer's thread; nothing here is called while the
//! recorder is locked, except giving a block back.
//!
//! Only this process can open the file, and the system deletes it when its handle closes, also when the process dies.
//! Where files have names of their own (not Windows), its name is removed as soon as it is open. What a power cut leaves
//! behind is removed by [`remove_left_overs`].
use crate::buffer::MAX_VIDEO_BYTES;
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Bytes that stay free on the drive.
const RESERVE: u64 = 2 * 1024 * 1024 * 1024;

/// When video leaves memory, and in what pieces.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// A recording whose video takes no more than this stays in memory, and no file is made.
    pub start: usize,
    /// The size of a block of the file.
    pub block: usize,
    /// The newest video that stays in memory.
    pub kept_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { start: 100 * 1024 * 1024, block: 2 * 1024 * 1024, kept_ms: 5_000 }
    }
}

/// Why the video stays in memory although it should be on the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trouble {
    /// Less than what has to stay free on the drive.
    Full,
    /// The file could not be made.
    NoFile,
    Write,
    /// Video that was written could not be read again.
    Read,
}

/// Bytes at a place of a file, without a position that readers and the writer would share.
pub(crate) trait Disk: Send + Sync {
    fn put(&self, bytes: &[u8], at: u64) -> io::Result<()>;
    fn get(&self, bytes: &mut [u8], at: u64) -> io::Result<()>;
}

impl Disk for File {
    #[cfg(windows)]
    fn put(&self, mut bytes: &[u8], mut at: u64) -> io::Result<()> {
        while !bytes.is_empty() {
            match std::os::windows::fs::FileExt::seek_write(self, bytes, at)? {
                0 => return Err(io::ErrorKind::WriteZero.into()),
                count => {
                    bytes = &bytes[count..];
                    at += count as u64;
                }
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    fn get(&self, mut bytes: &mut [u8], mut at: u64) -> io::Result<()> {
        while !bytes.is_empty() {
            match std::os::windows::fs::FileExt::seek_read(self, bytes, at)? {
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                count => {
                    bytes = &mut bytes[count..];
                    at += count as u64;
                }
            }
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn put(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::write_all_at(self, bytes, at)
    }

    #[cfg(not(windows))]
    fn get(&self, bytes: &mut [u8], at: u64) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(self, bytes, at)
    }
}

/// Where buffer files are made.
pub(crate) trait Drive: Send + Sync {
    /// Bytes the user may still write there.
    fn free(&self) -> io::Result<u64>;
    fn create(&self) -> io::Result<Box<dyn Disk>>;
}

/// The folder for the buffer's file. Nothing else may be kept in it.
#[derive(Clone, Debug)]
pub struct DiskPlace {
    pub folder: PathBuf,
    /// The bytes the user may still write to the drive of an existing folder.
    pub free: fn(&Path) -> io::Result<u64>,
}

impl Drive for DiskPlace {
    fn free(&self) -> io::Result<u64> {
        let existing = self.folder.ancestors().find(|folder| folder.is_dir());
        (self.free)(existing.unwrap_or(&self.folder))
    }

    fn create(&self) -> io::Result<Box<dyn Disk>> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let mut last = io::Error::from(io::ErrorKind::AlreadyExists);
        for _ in 0..8 {
            make_folder(&self.folder)?;
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = self.folder.join(format!("{}-{number}.tmp", std::process::id()));
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                /// `FILE_FLAG_DELETE_ON_CLOSE`.
                const DELETE_ON_CLOSE: u32 = 0x0400_0000;
                options.share_mode(0).custom_flags(DELETE_ON_CLOSE);
            }
            #[cfg(not(windows))]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            match options.open(&path) {
                Ok(file) => {
                    #[cfg(not(windows))]
                    fs::remove_file(&path)?;
                    return Ok(Box::new(Temporary { file: Some(file), folder: self.folder.clone() }));
                }
                // A file of an older run with the same number, or another gravecord removed the empty folder just now.
                Err(error)
                    if matches!(error.kind(), io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound) =>
                {
                    last = error;
                }
                Err(error) => return Err(error),
            }
        }
        Err(last)
    }
}

fn make_folder(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(not(windows))]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}

/// Deletes what runs that ended with the power left in `folder`. The file of a gravecord that is running stays: on
/// Windows its open handle refuses the deletion, elsewhere it has no name in the folder any more.
pub fn remove_left_overs(folder: &Path) {
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let _ = fs::remove_file(entry.path());
    }
    let _ = fs::remove_dir(folder);
}

/// An open buffer file. Its last user may be the capture, which must not wait for the drive to delete it.
struct Temporary {
    file: Option<File>,
    folder: PathBuf,
}

impl Disk for Temporary {
    fn put(&self, bytes: &[u8], at: u64) -> io::Result<()> {
        self.file.as_ref().ok_or(io::ErrorKind::NotFound)?.put(bytes, at)
    }

    fn get(&self, bytes: &mut [u8], at: u64) -> io::Result<()> {
        self.file.as_ref().ok_or(io::ErrorKind::NotFound)?.get(bytes, at)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let (file, folder) = (self.file.take(), std::mem::take(&mut self.folder));
        // Without a thread the closure is dropped, and the file with it.
        let _ = std::thread::Builder::new()
            .name("dc-clips-close".into())
            .stack_size(128 * 1024)
            .spawn(move || {
                drop(file);
                let _ = fs::remove_dir(folder);
            });
    }
}

#[derive(Default)]
struct Blocks {
    free: BTreeSet<u32>,
    made: u32,
}

/// A buffer file and which of its blocks are in use.
pub(crate) struct BufferFile {
    disk: Box<dyn Disk>,
    drive: Arc<dyn Drive>,
    block: usize,
    blocks: Mutex<Blocks>,
}

impl BufferFile {
    pub(crate) fn create(drive: Arc<dyn Drive>, block: usize) -> Result<Arc<Self>, (Trouble, io::Error)> {
        // Room for the largest buffer there can be, so that it does not have to stop half way.
        room(&*drive, MAX_VIDEO_BYTES as u64)?;
        let disk = drive.create().map_err(|error| (Trouble::NoFile, error))?;
        Ok(Arc::new(Self { disk, drive, block, blocks: Mutex::default() }))
    }

    fn blocks(&self) -> MutexGuard<'_, Blocks> {
        self.blocks.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Writes `bytes`, at most a block, into a block that is free. `None` when clips that are being saved hold so many
    /// that the file would grow beyond what the buffer needs.
    pub(crate) fn store(self: &Arc<Self>, bytes: &[u8]) -> Result<Option<Block>, (Trouble, io::Error)> {
        let most = (MAX_VIDEO_BYTES / self.block) as u32 + 32;
        let (number, grows) = {
            let mut blocks = self.blocks();
            match blocks.free.pop_first() {
                Some(number) => (number, false),
                None if blocks.made < most => {
                    blocks.made += 1;
                    (blocks.made - 1, true)
                }
                None => return Ok(None),
            }
        };
        // Given back when it is dropped, also by the errors below.
        let block = Block { file: self.clone(), number };
        if grows {
            room(&*self.drive, self.block as u64)?;
        }
        self.disk.put(bytes, block.start()).map_err(|error| (Trouble::Write, error))?;
        Ok(Some(block))
    }

    #[cfg(test)]
    pub(crate) fn made(&self) -> u32 {
        self.blocks().made
    }
}

fn room(drive: &dyn Drive, bytes: u64) -> Result<(), (Trouble, io::Error)> {
    match drive.free() {
        Ok(free) if free >= RESERVE + bytes => Ok(()),
        Ok(_) => Err((Trouble::Full, io::ErrorKind::StorageFull.into())),
        Err(error) => Err((Trouble::NoFile, error)),
    }
}

/// A written block, for as long as something in it is used.
pub(crate) struct Block {
    file: Arc<BufferFile>,
    number: u32,
}

impl Block {
    /// Where it begins in the file.
    pub(crate) fn start(&self) -> u64 {
        u64::from(self.number) * self.file.block as u64
    }

    pub(crate) fn get(&self, bytes: &mut [u8], at: u64) -> io::Result<()> {
        self.file.disk.get(bytes, at)
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        self.file.blocks().free.insert(self.number);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::time::{Duration, Instant};

    /// A drive in memory that is as full, slow or broken as a test needs it.
    #[derive(Default)]
    pub(crate) struct FakeDrive {
        pub bytes: Arc<Mutex<Vec<u8>>>,
        /// What is taken of an unlimited drive.
        pub taken: AtomicU64,
        pub refuses: AtomicBool,
        pub files: AtomicUsize,
        pub faults: Arc<Faults>,
    }

    #[derive(Default)]
    pub(crate) struct Faults {
        pub writes: AtomicUsize,
        /// The write, counted from 1, from which on writing fails; 0 for never.
        pub fails_from: AtomicUsize,
        /// Writes wait while this is set.
        pub stuck: AtomicBool,
        /// Reading what begins before this fails.
        pub unreadable_before: AtomicU64,
    }

    struct FakeDisk(Arc<Mutex<Vec<u8>>>, Arc<Faults>);

    impl Disk for FakeDisk {
        fn put(&self, bytes: &[u8], at: u64) -> io::Result<()> {
            let count = self.1.writes.fetch_add(1, Ordering::SeqCst) + 1;
            while self.1.stuck.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let from = self.1.fails_from.load(Ordering::SeqCst);
            if from != 0 && count >= from {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let mut file = self.0.lock().unwrap();
            let end = at as usize + bytes.len();
            if file.len() < end {
                file.resize(end, 0);
            }
            file[at as usize..end].copy_from_slice(bytes);
            Ok(())
        }

        fn get(&self, bytes: &mut [u8], at: u64) -> io::Result<()> {
            if at < self.1.unreadable_before.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let file = self.0.lock().unwrap();
            bytes.copy_from_slice(&file[at as usize..at as usize + bytes.len()]);
            Ok(())
        }
    }

    impl Drive for FakeDrive {
        fn free(&self) -> io::Result<u64> {
            Ok(u64::MAX - self.taken.load(Ordering::SeqCst))
        }

        fn create(&self) -> io::Result<Box<dyn Disk>> {
            if self.refuses.load(Ordering::SeqCst) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            self.files.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(FakeDisk(self.bytes.clone(), self.faults.clone())))
        }
    }

    pub(crate) fn place(name: &str) -> DiskPlace {
        let folder = std::env::temp_dir().join(format!("dc-clips-disk-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        DiskPlace { folder, free: |_| Ok(u64::MAX) }
    }

    fn files(folder: &Path) -> usize {
        fs::read_dir(folder).map_or(0, Iterator::count)
    }

    pub(crate) fn gone(folder: &Path) -> bool {
        let began = Instant::now();
        while folder.exists() && began.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        !folder.exists()
    }

    #[test]
    fn blocks_are_used_again_and_the_file_goes_with_its_last_block() {
        let place = place("blocks");
        let file = BufferFile::create(Arc::new(place.clone()), 1_000).unwrap();
        let first = file.store(&[1; 1_000]).unwrap().unwrap();
        let second = file.store(&[2; 700]).unwrap().unwrap();
        assert_eq!((first.start(), second.start()), (0, 1_000));
        drop(first);
        let third = file.store(&[3; 900]).unwrap().unwrap();
        assert_eq!((third.start(), file.made()), (0, 2));
        let mut read = [0; 900];
        third.get(&mut read, 0).unwrap();
        assert_eq!(read, [3; 900]);
        let mut read = [0; 700];
        second.get(&mut read, 1_000).unwrap();
        assert_eq!(read, [2; 700]);
        // Windows shows the name of the open file; nobody else can open or delete it.
        #[cfg(windows)]
        {
            let path = fs::read_dir(&place.folder).unwrap().next().unwrap().unwrap().path();
            assert!(File::open(&path).is_err());
            remove_left_overs(&place.folder);
            assert!(path.exists());
        }
        #[cfg(not(windows))]
        assert_eq!(files(&place.folder), 0);
        drop((third, file));
        second.get(&mut read, 1_000).unwrap();
        drop(second);
        assert!(gone(&place.folder));
    }

    #[test]
    fn left_overs_go_and_two_files_stay_apart() {
        let place = place("left-overs");
        make_folder(&place.folder).unwrap();
        fs::write(place.folder.join("1-0.tmp"), b"old").unwrap();
        remove_left_overs(&place.folder);
        assert!(!place.folder.exists());
        let drive: Arc<dyn Drive> = Arc::new(place.clone());
        let one = BufferFile::create(drive.clone(), 10).unwrap();
        let other = BufferFile::create(drive, 10).unwrap();
        let (a, b) = (one.store(&[1; 10]).unwrap().unwrap(), other.store(&[2; 10]).unwrap().unwrap());
        drop((a, one));
        let mut read = [0; 10];
        b.get(&mut read, 0).unwrap();
        assert_eq!(read, [2; 10]);
        drop((b, other));
        assert!(gone(&place.folder));
    }

    #[test]
    fn two_gigabytes_stay_free() {
        let drive = Arc::new(FakeDrive::default());
        let leave = |bytes: u64| drive.taken.store(u64::MAX - bytes, Ordering::SeqCst);
        leave(RESERVE + MAX_VIDEO_BYTES as u64 - 1);
        let refused = BufferFile::create(drive.clone(), 10).err().unwrap().0;
        assert_eq!((refused, drive.files.load(Ordering::SeqCst)), (Trouble::Full, 0));
        leave(RESERVE + MAX_VIDEO_BYTES as u64);
        let file = BufferFile::create(drive.clone(), 10).unwrap();
        let block = file.store(&[1; 10]).unwrap().unwrap();
        leave(RESERVE);
        assert_eq!(file.store(&[1; 10]).err().unwrap().0, Trouble::Full);
        // A block that is there already takes no more room.
        drop(block);
        assert!(file.store(&[1; 10]).unwrap().is_some());
    }

    /// The child of the next test: has a file open until it is killed.
    #[test]
    #[ignore = "run by a_killed_process_leaves_no_file"]
    fn holds_a_file_until_it_is_killed() {
        let Some(folder) = std::env::var_os("DC_CLIPS_HELD_FOLDER") else { return };
        let drive = Arc::new(DiskPlace { folder: folder.into(), free: |_| Ok(u64::MAX) });
        let file = BufferFile::create(drive, 1 << 20).unwrap();
        let _block = file.store(&[7; 1 << 20]).unwrap();
        println!("written");
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn a_killed_process_leaves_no_file() {
        use std::io::{BufRead, BufReader};
        let place = place("killed");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["disk::tests::holds_a_file_until_it_is_killed", "--exact", "--ignored", "--nocapture"])
            .env("DC_CLIPS_HELD_FOLDER", &place.folder)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert!(lines.any(|line| line.unwrap().contains("written")));
        assert!(place.folder.is_dir());
        #[cfg(windows)]
        assert_eq!(files(&place.folder), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(files(&place.folder), 0);
        remove_left_overs(&place.folder);
        assert!(!place.folder.exists());
    }
}
