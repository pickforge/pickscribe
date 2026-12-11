//! Reads Right Alt straight from the keyboards (the user must be in the `input` group), so the
//! shortcut works the same under any compositor.

use std::collections::{HashMap, HashSet};
use std::ffi::CStr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use evdev::{Device, EventSummary, KeyCode};

use crate::control::Command;

const PRESS: i32 = 1;
const RELEASE: i32 = 0;
/// Fallback rescan interval only when Linux inotify cannot watch `/dev/input`.
const RESCAN: Duration = Duration::from_secs(3);
/// Coalesces a burst of inotify events when a USB or Bluetooth keyboard connects.
const HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(50);

/// Turns key events into commands. Right Alt tapped alone toggles dictation with cleanup,
/// Shift + Right Alt toggles it without cleanup, and Esc cancels. Right Alt used together with
/// another key (an AltGr character or a shortcut) does nothing.
#[derive(Debug, Default)]
pub struct ChordTracker {
    held: HashSet<(PathBuf, u64, KeyCode)>,
    alt_device: Option<(PathBuf, u64)>,
    other_key: bool,
    raw: bool,
}

impl ChordTracker {
    #[cfg(test)]
    pub fn key(&mut self, device: &Path, code: KeyCode, value: i32) -> Option<Command> {
        self.key_gen(device, 0, code, value)
    }

    fn key_gen(
        &mut self,
        device: &Path,
        generation: u64,
        code: KeyCode,
        value: i32,
    ) -> Option<Command> {
        let key = (device.to_path_buf(), generation, code);
        match value {
            PRESS => {
                self.held.insert(key);
            }
            RELEASE => {
                self.held.remove(&key);
            }
            _ => return None,
        }
        let shift = |code| matches!(code, KeyCode::KEY_LEFTSHIFT | KeyCode::KEY_RIGHTSHIFT);
        match code {
            KeyCode::KEY_LEFTSHIFT | KeyCode::KEY_RIGHTSHIFT => {
                self.raw |= self.alt_device.is_some() && value == PRESS;
                None
            }
            KeyCode::KEY_RIGHTALT if value == PRESS => {
                if self.alt_device.is_some() {
                    self.other_key = true;
                } else {
                    self.other_key = self.held.iter().any(|(path, gen_id, key)| {
                        !(shift(*key) || path == device && *gen_id == generation && *key == code)
                    });
                    self.raw = self.held.iter().any(|(_, _, key)| shift(*key));
                    self.alt_device = Some((device.to_path_buf(), generation));
                }
                None
            }
            KeyCode::KEY_RIGHTALT => {
                if !self
                    .alt_device
                    .as_ref()
                    .is_some_and(|(path, gen_id)| path == device && *gen_id == generation)
                {
                    return None;
                }
                self.alt_device = None;
                (!self.other_key).then_some(Command::Toggle { raw: self.raw })
            }
            _ => {
                self.other_key |= self.alt_device.is_some() && value == PRESS;
                (code == KeyCode::KEY_ESC && value == PRESS).then_some(Command::Cancel)
            }
        }
    }

    #[cfg(test)]
    fn forget(&mut self, device: &Path) {
        self.forget_gen(device, 0);
    }

    fn forget_gen(&mut self, device: &Path, generation: u64) {
        self.held
            .retain(|(path, gen_id, _)| !(path == device && *gen_id == generation));
        if self
            .alt_device
            .as_ref()
            .is_some_and(|(path, gen_id)| path == device && *gen_id == generation)
        {
            self.alt_device = None;
        }
    }

    fn retire_older(&mut self, device: &Path, generation: u64) {
        self.held
            .retain(|(path, gen_id, _)| !(path == device && *gen_id < generation));
        if self
            .alt_device
            .as_ref()
            .is_some_and(|(path, gen_id)| path == device && *gen_id < generation)
        {
            self.alt_device = None;
        }
    }
}

/// Watches keyboards with Right Alt or Shift, including ones plugged in later. Uses Linux
/// inotify on `/dev/input` plus an eventfd waker for reader exits so idle detection costs
/// zero timer wakeups.
pub fn spawn(commands: Sender<Command>) {
    let watcher = InputWatcher::open();
    let state = WatchState {
        commands,
        watched: Arc::new(Mutex::new(HashMap::new())),
        tracker: Arc::new(Mutex::new(ChordTracker::default())),
        waker: watcher.as_ref().map(InputWatcher::waker),
    };
    thread::spawn(move || {
        let mut cache = ScanCache::default();
        loop {
            scan_devices(&state, &mut cache);
            match &watcher {
                Some(watcher) => match watcher.wait() {
                    WaitEvent::Hotplug => thread::sleep(HOTPLUG_DEBOUNCE),
                    WaitEvent::Wake => {}
                    WaitEvent::Error => thread::sleep(RESCAN),
                },
                None => thread::sleep(RESCAN),
            }
        }
    });
}

type WatchedMap = HashMap<PathBuf, (u64, Option<u64>)>;

#[derive(Default)]
struct ScanCache {
    skipped: HashMap<PathBuf, u64>,
    next_gen: u64,
}

#[derive(Clone)]
struct WatchState {
    commands: Sender<Command>,
    watched: Arc<Mutex<WatchedMap>>,
    tracker: Arc<Mutex<ChordTracker>>,
    waker: Option<Waker>,
}

enum OpenOutcome<D> {
    Watch(D),
    Skip,
    Retry,
}

fn scan_devices(state: &WatchState, cache: &mut ScanCache) {
    let retry_denied = state.waker.is_some();
    let paths = event_devices();
    scan_paths(
        &paths,
        &state.watched,
        &state.tracker,
        cache,
        |path| match Device::open(path) {
            Ok(device) if has_right_alt(&device) => OpenOutcome::Watch(device),
            Ok(_) => OpenOutcome::Skip,
            Err(err) => {
                eprintln!("pickscribe: cannot read {}: {err}", path.display());
                // With inotify, udev may grant group access right after creation (IN_ATTRIB),
                // so retry denied paths on the next real /dev/input change.
                if retry_denied && err.kind() == std::io::ErrorKind::PermissionDenied {
                    OpenOutcome::Retry
                } else {
                    OpenOutcome::Skip
                }
            }
        },
        |device, path, generation| {
            watch(device, path, generation, state.clone());
        },
    );
}

fn scan_paths<D>(
    paths: &[PathBuf],
    watched: &Arc<Mutex<WatchedMap>>,
    tracker: &Arc<Mutex<ChordTracker>>,
    cache: &mut ScanCache,
    mut open: impl FnMut(&Path) -> OpenOutcome<D>,
    mut start: impl FnMut(D, PathBuf, u64),
) {
    // A path that disappeared or got a new inode can be a different device.
    cache
        .skipped
        .retain(|path, _| paths.iter().any(|p| p == path));
    for path in paths {
        let ino = path_ino(path);
        if ino.is_some() && cache.skipped.get(path) == ino.as_ref() {
            continue;
        }
        if is_watched_same(watched, path, ino) {
            continue;
        }
        match open(path) {
            OpenOutcome::Watch(device) => {
                cache.next_gen += 1;
                let generation = cache.next_gen;
                {
                    let mut map = watched.lock().unwrap();
                    map.insert(path.clone(), (generation, ino));
                    tracker.lock().unwrap().retire_older(path, generation);
                }
                cache.skipped.remove(path);
                start(device, path.clone(), generation);
            }
            OpenOutcome::Skip => {
                if let Some(ino) = ino {
                    cache.skipped.insert(path.clone(), ino);
                }
            }
            OpenOutcome::Retry => {}
        }
    }
}

fn path_ino(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|meta| meta.ino())
}

fn is_watched_same(watched: &Arc<Mutex<WatchedMap>>, path: &Path, ino: Option<u64>) -> bool {
    match watched.lock().unwrap().get(path) {
        Some((_, watched_ino)) => match (watched_ino, ino) {
            // A replacement device reusing the same path gets a new inode: re-open it now
            // instead of waiting for the old reader to exit.
            (Some(old), Some(new)) => *old == new,
            _ => true,
        },
        None => false,
    }
}

#[derive(Clone)]
struct Waker {
    fd: Arc<OwnedFd>,
}

impl Waker {
    fn new() -> Option<Self> {
        // SAFETY: standard Linux syscall returning a fresh non-blocking eventfd or -1.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a newly opened fd owned exclusively here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Some(Self { fd: Arc::new(fd) })
    }

    fn wake(&self) {
        let val: u64 = 1;
        // SAFETY: writing an 8-byte u64 to an open non-blocking eventfd.
        let _ = unsafe {
            libc::write(
                self.fd.as_raw_fd(),
                (&raw const val).cast(),
                std::mem::size_of::<u64>(),
            )
        };
    }

    fn drain(&self) {
        let mut buf = 0u64;
        // SAFETY: draining an 8-byte u64 from an open non-blocking eventfd.
        let _ = unsafe {
            libc::read(
                self.fd.as_raw_fd(),
                (&raw mut buf).cast(),
                std::mem::size_of::<u64>(),
            )
        };
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WaitEvent {
    Hotplug,
    Wake,
    Error,
}

/// Blocks on `/dev/input` hotplug changes via Linux inotify and reader-exit wakes via eventfd
/// with zero idle CPU wakeups.
struct InputWatcher {
    inotify: OwnedFd,
    waker: Waker,
}

impl InputWatcher {
    fn open() -> Option<Self> {
        Self::open_dir(c"/dev/input")
    }

    fn open_dir(dir: &CStr) -> Option<Self> {
        let waker = Waker::new()?;
        // SAFETY: standard Linux syscall returning a fresh non-blocking inotify fd or -1.
        let raw = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `raw` is a valid, newly opened file descriptor owned exclusively here.
        let inotify = unsafe { OwnedFd::from_raw_fd(raw) };
        let mask = libc::IN_CREATE | libc::IN_ATTRIB | libc::IN_MOVED_TO | libc::IN_DELETE;
        // SAFETY: `dir` is a valid NUL-terminated string and `inotify` is open.
        let watch = unsafe { libc::inotify_add_watch(inotify.as_raw_fd(), dir.as_ptr(), mask) };
        (watch >= 0).then_some(Self { inotify, waker })
    }

    fn waker(&self) -> Waker {
        self.waker.clone()
    }

    fn wait(&self) -> WaitEvent {
        let mut fds = [
            libc::pollfd {
                fd: self.inotify.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.waker.fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            // SAFETY: `fds` points to 2 valid `pollfd` structs with open fds.
            let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
            if n < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return WaitEvent::Error;
            }
            let hotplug = (fds[0].revents & libc::POLLIN) != 0;
            let woken = (fds[1].revents & libc::POLLIN) != 0;
            if hotplug {
                drain_fd(&self.inotify);
            }
            if woken {
                self.waker.drain();
            }
            if hotplug {
                return WaitEvent::Hotplug;
            }
            if woken {
                return WaitEvent::Wake;
            }
            return WaitEvent::Error;
        }
    }
}

fn drain_fd(fd: &OwnedFd) {
    let mut buf = [0u8; 4096];
    loop {
        // SAFETY: reads into valid stack buffer from an open non-blocking fd.
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

fn event_devices() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("event"))
        })
        .collect()
}

fn has_right_alt(device: &Device) -> bool {
    device.supported_keys().is_some_and(|keys| {
        keys.contains(KeyCode::KEY_RIGHTALT)
            || keys.contains(KeyCode::KEY_LEFTSHIFT)
            || keys.contains(KeyCode::KEY_RIGHTSHIFT)
    })
}

fn watch(mut device: Device, path: PathBuf, generation: u64, state: WatchState) {
    thread::spawn(move || {
        if let Ok(keys) = device.get_key_state() {
            let map = state.watched.lock().unwrap();
            if is_current(&map, &path, generation) {
                let mut tracker = state.tracker.lock().unwrap();
                for key in keys.iter() {
                    tracker.held.insert((path.clone(), generation, key));
                }
            }
        }
        while let Ok(events) = device.fetch_events() {
            for event in events {
                if let EventSummary::Key(_, code, value) = event.destructure()
                    && let Some(command) = handle_key_event(
                        &state.watched,
                        &state.tracker,
                        &path,
                        generation,
                        code,
                        value,
                    )
                    && state.commands.send(command).is_err()
                {
                    return;
                }
            }
        }
        finish_reader(
            &path,
            generation,
            &state.watched,
            &state.tracker,
            state.waker.as_ref(),
        );
    });
}

fn is_current(watched: &WatchedMap, path: &Path, generation: u64) -> bool {
    watched
        .get(path)
        .is_some_and(|(current, _)| *current == generation)
}

fn handle_key_event(
    watched: &Arc<Mutex<WatchedMap>>,
    tracker: &Arc<Mutex<ChordTracker>>,
    path: &Path,
    generation: u64,
    code: KeyCode,
    value: i32,
) -> Option<Command> {
    let map = watched.lock().unwrap();
    if !is_current(&map, path, generation) {
        return None;
    }
    tracker
        .lock()
        .unwrap()
        .key_gen(path, generation, code, value)
}

fn finish_reader(
    path: &Path,
    generation: u64,
    watched: &Arc<Mutex<WatchedMap>>,
    tracker: &Arc<Mutex<ChordTracker>>,
    waker: Option<&Waker>,
) {
    // Only clear the path if a replacement reader has not already taken ownership of it,
    // while always forgetting this reader's own generation in the tracker.
    let removed = {
        let mut map = watched.lock().unwrap();
        let owned = is_current(&map, path, generation);
        if owned {
            map.remove(path);
        }
        tracker.lock().unwrap().forget_gen(path, generation);
        owned
    };
    if removed && let Some(waker) = waker {
        waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(events: &[(KeyCode, i32)]) -> Vec<Command> {
        let mut tracker = ChordTracker::default();
        events
            .iter()
            .filter_map(|&(code, value)| tracker.key(Path::new("a"), code, value))
            .collect()
    }

    #[test]
    fn right_alt_tap_toggles_with_cleanup() {
        let commands = run(&[
            (KeyCode::KEY_RIGHTALT, PRESS),
            (KeyCode::KEY_RIGHTALT, 2),
            (KeyCode::KEY_RIGHTALT, RELEASE),
        ]);
        assert_eq!(commands, [Command::Toggle { raw: false }]);
    }

    #[test]
    fn shift_before_or_during_right_alt_toggles_raw() {
        let before = run(&[
            (KeyCode::KEY_LEFTSHIFT, PRESS),
            (KeyCode::KEY_RIGHTALT, PRESS),
            (KeyCode::KEY_RIGHTALT, RELEASE),
            (KeyCode::KEY_LEFTSHIFT, RELEASE),
        ]);
        let during = run(&[
            (KeyCode::KEY_RIGHTALT, PRESS),
            (KeyCode::KEY_RIGHTSHIFT, PRESS),
            (KeyCode::KEY_RIGHTSHIFT, RELEASE),
            (KeyCode::KEY_RIGHTALT, RELEASE),
        ]);
        assert_eq!(before, [Command::Toggle { raw: true }]);
        assert_eq!(during, [Command::Toggle { raw: true }]);
    }

    #[test]
    fn right_alt_combined_with_another_key_does_nothing() {
        let commands = run(&[
            (KeyCode::KEY_RIGHTALT, PRESS),
            (KeyCode::KEY_C, PRESS),
            (KeyCode::KEY_C, RELEASE),
            (KeyCode::KEY_RIGHTALT, RELEASE),
        ]);
        assert!(commands.is_empty());
    }

    #[test]
    fn a_new_tap_forgets_the_previous_combination() {
        let commands = run(&[
            (KeyCode::KEY_RIGHTALT, PRESS),
            (KeyCode::KEY_C, PRESS),
            (KeyCode::KEY_RIGHTALT, RELEASE),
            (KeyCode::KEY_C, RELEASE),
            (KeyCode::KEY_RIGHTALT, PRESS),
            (KeyCode::KEY_RIGHTALT, RELEASE),
        ]);
        assert_eq!(commands, [Command::Toggle { raw: false }]);
    }

    #[test]
    fn both_shifts_remain_raw_after_one_is_released() {
        assert_eq!(
            run(&[
                (KeyCode::KEY_LEFTSHIFT, PRESS),
                (KeyCode::KEY_RIGHTSHIFT, PRESS),
                (KeyCode::KEY_LEFTSHIFT, RELEASE),
                (KeyCode::KEY_RIGHTALT, PRESS),
                (KeyCode::KEY_RIGHTALT, RELEASE),
            ]),
            [Command::Toggle { raw: true }]
        );
    }

    #[test]
    fn held_keys_and_escape_prevent_a_tap() {
        assert!(
            run(&[
                (KeyCode::KEY_LEFTCTRL, PRESS),
                (KeyCode::KEY_RIGHTALT, PRESS),
                (KeyCode::KEY_RIGHTALT, RELEASE)
            ])
            .is_empty()
        );
        assert_eq!(
            run(&[
                (KeyCode::KEY_RIGHTALT, PRESS),
                (KeyCode::KEY_ESC, PRESS),
                (KeyCode::KEY_RIGHTALT, RELEASE)
            ]),
            [Command::Cancel]
        );
    }

    #[test]
    fn keyboards_share_modifiers_and_release_their_own_keys() {
        let mut tracker = ChordTracker::default();
        let a = Path::new("a");
        let b = Path::new("b");
        tracker.key(a, KeyCode::KEY_LEFTSHIFT, PRESS);
        tracker.key(b, KeyCode::KEY_LEFTSHIFT, PRESS);
        tracker.key(a, KeyCode::KEY_LEFTSHIFT, RELEASE);
        tracker.key(a, KeyCode::KEY_RIGHTALT, PRESS);
        assert_eq!(
            tracker.key(a, KeyCode::KEY_RIGHTALT, RELEASE),
            Some(Command::Toggle { raw: true })
        );
        tracker.forget(b);
        tracker.key(a, KeyCode::KEY_RIGHTALT, PRESS);
        assert_eq!(
            tracker.key(a, KeyCode::KEY_RIGHTALT, RELEASE),
            Some(Command::Toggle { raw: false })
        );
    }

    #[test]
    fn escape_cancels() {
        assert_eq!(
            run(&[(KeyCode::KEY_ESC, PRESS), (KeyCode::KEY_ESC, RELEASE)]),
            [Command::Cancel]
        );
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "pickscribe-hotkey-{tag}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reader_exit_wakes_scanner_and_reattaches_reused_path() {
        let dir = TempDir::new("wake");
        let dir_cstr = std::ffi::CString::new(dir.path().to_str().unwrap()).unwrap();
        let watcher = InputWatcher::open_dir(&dir_cstr).unwrap();
        let waker = watcher.waker();
        let path = dir.path().join("event0");
        std::fs::write(&path, b"").unwrap();
        let ino = path_ino(&path);

        // Drain the hotplug event from creating `event0`, simulating a reconnect event
        // arriving before the old reader has exited.
        assert_eq!(watcher.wait(), WaitEvent::Hotplug);

        let watched = Arc::new(Mutex::new(WatchedMap::from([(path.clone(), (1, ino))])));
        let tracker = Arc::new(Mutex::new(ChordTracker::default()));
        let mut cache = ScanCache {
            skipped: HashMap::new(),
            next_gen: 1,
        };
        let mut opened = Vec::new();

        // While the old reader still owns `path` with the same inode, scan skips it.
        scan_paths(
            std::slice::from_ref(&path),
            &watched,
            &tracker,
            &mut cache,
            |_| OpenOutcome::Watch(()),
            |(), p, generation| opened.push((p, generation)),
        );
        assert!(opened.is_empty());

        // Block on the watcher in another thread, then exit the old reader with no fs event.
        let handle = thread::spawn(move || watcher.wait());
        thread::sleep(Duration::from_millis(20));
        finish_reader(&path, 1, &watched, &tracker, Some(&waker));
        assert_eq!(handle.join().unwrap(), WaitEvent::Wake);

        // Next scan attaches the device without needing another filesystem event.
        scan_paths(
            std::slice::from_ref(&path),
            &watched,
            &tracker,
            &mut cache,
            |_| OpenOutcome::Watch(()),
            |(), p, generation| opened.push((p, generation)),
        );
        assert_eq!(opened, vec![(path, 2)]);
    }

    #[test]
    fn replacement_inode_is_reopened_immediately_and_old_reader_cannot_clobber_it() {
        let dir = TempDir::new("replace");
        let path = dir.path().join("event1");
        std::fs::write(&path, b"old").unwrap();
        let old_ino = path_ino(&path);

        // Unlink and recreate while keeping a separate file alive so the inode changes.
        let hold = dir.path().join("hold");
        std::fs::hard_link(&path, &hold).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"new").unwrap();
        assert_ne!(path_ino(&path), old_ino);

        let watched = Arc::new(Mutex::new(WatchedMap::from([(path.clone(), (1, old_ino))])));
        let tracker = Arc::new(Mutex::new(ChordTracker::default()));
        // Old reader (generation 1) disconnects while Left Ctrl is held.
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 1, KeyCode::KEY_LEFTCTRL, PRESS),
            None
        );

        let mut cache = ScanCache {
            skipped: HashMap::new(),
            next_gen: 1,
        };
        let mut opened = Vec::new();

        // New inode on the same path is opened immediately even before reader 1 exits,
        // retiring generation 1's stale Ctrl key.
        scan_paths(
            std::slice::from_ref(&path),
            &watched,
            &tracker,
            &mut cache,
            |_| OpenOutcome::Watch(()),
            |(), p, generation| opened.push((p, generation)),
        );
        assert_eq!(opened, vec![(path.clone(), 2)]);

        // A stale late event from generation 1 is rejected.
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 1, KeyCode::KEY_LEFTCTRL, PRESS),
            None
        );

        // Before old reader 1 even exits, a normal Right Alt tap on generation 2 succeeds
        // (proving generation 1's stale Ctrl was retired and late gen-1 presses rejected).
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 2, KeyCode::KEY_RIGHTALT, PRESS),
            None
        );
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 2, KeyCode::KEY_RIGHTALT, RELEASE),
            Some(Command::Toggle { raw: false })
        );

        // Hold Shift on generation 2, then let old reader 1 exit: it must not remove
        // generation 2 from `watched` or drop generation 2's held Shift modifier.
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 2, KeyCode::KEY_LEFTSHIFT, PRESS),
            None
        );
        finish_reader(&path, 1, &watched, &tracker, None);
        assert_eq!(watched.lock().unwrap().get(&path).map(|(g, _)| *g), Some(2));

        // With Shift still held on generation 2 after old-reader cleanup, Right Alt is raw.
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 2, KeyCode::KEY_RIGHTALT, PRESS),
            None
        );
        assert_eq!(
            handle_key_event(&watched, &tracker, &path, 2, KeyCode::KEY_RIGHTALT, RELEASE),
            Some(Command::Toggle { raw: true })
        );
    }
}
