//! Self-update for release builds. The daemon reads the signed manifest of the latest GitHub
//! release at start and every hour, and never downloads a release on its own: the user starts
//! an update with `lalia update` or the bar widget. Requests carry only a user agent,
//! never text, audio, or settings.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::{self, Config};
use crate::control::{self, Command};
use crate::status::{Hub, Update};

const MANIFEST_URL: &str =
    "https://github.com/pickforge/pickscribe/releases/latest/download/update.json";
const SIGNATURE_URL: &str =
    "https://github.com/pickforge/pickscribe/releases/latest/download/update.json.minisig";
const DOWNLOAD_URL: &str = "https://github.com/pickforge/pickscribe/releases/download";
/// Release CI signs `update.json` with the matching secret key.
const PUBLIC_KEY: &str = "RWSRmtBvYkZmFJvRqSVURXOJbeH8FGSyIULZ3mftkTt7AkFRVWVjMwDA";
const ASSET: &str = "lalia-x86_64-unknown-linux-gnu.tar.xz";
/// The one top folder of the release tarball.
const TOP: &str = "lalia-x86_64-unknown-linux-gnu";
const BINARY: &str = "lalia";
const LEGACY_BINARY: &str = "pickscribe";
const SERVICE_UNIT: &str = include_str!("../packaging/lalia.service");

const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 4 * 1024;
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;

/// The daemon exits with this code after an update, and systemd's `Restart=on-failure` starts
/// the new binary. It is `EX_TEMPFAIL`, which no other path of the daemon uses.
pub const RESTART_EXIT_CODE: i32 = 75;

pub const NO_CHECK_VAR: &str = "LALIA_NO_UPDATE_CHECK";
const LEGACY_NO_CHECK_VAR: &str = "PICKSCRIBE_NO_UPDATE_CHECK";
const FROM_SOURCE: &str = "built from source: run scripts/install.sh --from-source";

/// CI sets `LALIA_RELEASE=1` (or legacy `PICKSCRIBE_RELEASE=1`) for release binaries. Any other
/// binary was built from source and never replaces itself.
fn release_build() -> bool {
    option_env!("LALIA_RELEASE") == Some("1") || option_env!("PICKSCRIBE_RELEASE") == Some("1")
}

/// Whether the daemon checks for updates: only in release builds, and not when
/// `update_check = false` or `LALIA_NO_UPDATE_CHECK` / `PICKSCRIBE_NO_UPDATE_CHECK` is set to
/// anything but `0` or nothing.
pub fn checks_enabled(config: &Config) -> bool {
    let opted_out = [NO_CHECK_VAR, LEGACY_NO_CHECK_VAR]
        .into_iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty() && v != "0"));
    release_build() && config.update_check && !opted_out
}

#[derive(Debug, Deserialize)]
struct Manifest {
    version: String,
    assets: HashMap<String, Asset>,
}

#[derive(Debug, Clone, Deserialize)]
struct Asset {
    size: u64,
    sha256: String,
}

/// A newer release from a verified manifest.
#[derive(Debug)]
struct Release {
    version: Version,
    asset: Asset,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Updated(Version),
    Current,
}

/// The daemon's side: hourly checks, and update requests from the control socket.
pub struct Updater {
    hub: Arc<Hub>,
    commands: Sender<Command>,
    /// Read by the recorder, which restarts the daemon when it is idle.
    restart: Arc<AtomicBool>,
    /// Held while an update installs, so two requests never race. Holds the installed version.
    installed: Mutex<Option<Version>>,
}

impl Updater {
    pub fn new(hub: Arc<Hub>, commands: Sender<Command>, restart: Arc<AtomicBool>) -> Self {
        Self {
            hub,
            commands,
            restart,
            installed: Mutex::new(None),
        }
    }

    /// Checks now and then every hour, on a thread of its own.
    pub fn spawn_checks(self: &Arc<Self>) {
        let updater = Arc::clone(self);
        std::thread::spawn(move || {
            let client = match client() {
                Ok(client) => client,
                Err(err) => return eprintln!("lalia: update check unavailable: {err:#}"),
            };
            while !updater.restart.load(Ordering::SeqCst) {
                updater.check(&client);
                std::thread::sleep(CHECK_EVERY);
            }
        });
    }

    fn check(&self, client: &reqwest::blocking::Client) {
        let found = match latest(client) {
            Ok(found) => found,
            Err(err) => return eprintln!("lalia: update check failed: {err:#}"),
        };
        // An update that is installing or installed owns the status.
        let Ok(installed) = self.installed.try_lock() else {
            return;
        };
        if installed.is_some() {
            return;
        }
        let update = found.map(|release| Update {
            version: release.version.to_string(),
            blocked: current_binary().map_or_else(|err| Some(format!("{err:#}")), |b| blocked(&b)),
            installed: false,
        });
        if self.hub.set_update(update.clone())
            && let Some(update) = update
        {
            eprintln!("lalia: version {} is available", update.version);
        }
    }

    /// Installs the latest release for a `lalia update` client, answers it with one line,
    /// and then asks the recorder to restart while idle.
    pub fn serve(&self, mut stream: UnixStream) {
        let result = self.install();
        let reply = match &result {
            Ok(Outcome::Updated(version)) => format!("updated {version}"),
            Ok(Outcome::Current) => "current".to_string(),
            Err(err) => format!("error {}", one_line(&format!("{err:#}"))),
        };
        let _ = writeln!(stream, "{reply}");
        drop(stream);
        if let Ok(Outcome::Updated(_)) = result {
            self.restart.store(true, Ordering::SeqCst);
            // Wakes the recorder if it waits for a key tap.
            let _ = self.commands.send(Command::Restart);
        }
    }

    fn install(&self) -> Result<Outcome> {
        let mut installed = self
            .installed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(version) = installed.as_ref() {
            return Ok(Outcome::Updated(version.clone()));
        }
        let outcome = install(&client()?, &current_binary()?)?;
        if outcome == Outcome::Current {
            self.hub.set_update(None);
        }
        if let Outcome::Updated(version) = &outcome {
            eprintln!("lalia: installed version {version}");
            *installed = Some(version.clone());
            self.hub.set_update(Some(Update {
                version: version.to_string(),
                blocked: None,
                installed: true,
            }));
        }
        Ok(outcome)
    }
}

/// Ends the daemon so systemd starts the new binary. `_exit` skips the C++ and GPU teardown
/// at exit, which could race the overlay thread; the kernel releases the socket lock.
pub fn restart_now() -> ! {
    eprintln!("lalia: restarting to finish the update");
    // SAFETY: `_exit` takes no pointers and only ends the process.
    unsafe { libc::_exit(RESTART_EXIT_CODE) }
}

/// `lalia update --check`: verifies the signed release manifest and prints whether a newer
/// version is available without downloading or installing anything.
pub fn check_command() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    match latest(&client()?)? {
        Some(release) => println!(
            "Lalia {} is available (installed: {current}).",
            release.version
        ),
        None => println!("Lalia {current} is up to date."),
    }
    Ok(())
}

/// `lalia update`: asks the running daemon to update, or updates this binary when no
/// daemon runs.
pub fn command() -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    if let Some(reply) = control::request_update()? {
        return match reply.split_once(' ').unwrap_or((reply.as_str(), "")) {
            ("updated", version) => {
                println!("Lalia {version} is installed. It restarts when no dictation runs.");
                Ok(())
            }
            ("current", _) => {
                println!("Lalia is up to date.");
                Ok(())
            }
            ("error", message) => bail!("{message}"),
            _ => bail!("unexpected answer from the daemon: {}", one_line(&reply)),
        };
    }
    complete_legacy_migration();
    match install(&client()?, &current_binary()?)? {
        Outcome::Updated(version) => println!("Lalia updated to {version}."),
        Outcome::Current => println!("Lalia {current} is up to date."),
    }
    Ok(())
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Why this binary cannot replace itself, if it cannot.
fn blocked(binary: &Path) -> Option<String> {
    if !release_build() {
        return Some(FROM_SOURCE.into());
    }
    let dir = binary.parent()?;
    if !writable(dir) {
        return Some(format!("cannot write {}", dir.display()));
    }
    None
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".lalia-write-check-{}", std::process::id()));
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    if created {
        let _ = fs::remove_file(&probe);
    }
    created
}

fn current_binary() -> Result<PathBuf> {
    let path = std::env::current_exe().context("cannot find the running binary")?;
    Ok(resolve_binary_target(path))
}

/// Resolves the live binary path to replace. After an in-place replacement or legacy rename
/// migration, Linux names `/proc/self/exe` as `<path> (deleted)` while `<path>` itself may now
/// be a symlink (`pickscribe -> lalia`). Follow that symlink so updates always replace `lalia`.
fn resolve_binary_target(path: PathBuf) -> PathBuf {
    let stripped = strip_deleted(path);
    match fs::symlink_metadata(&stripped) {
        Ok(meta) if meta.file_type().is_symlink() => {
            fs::canonicalize(&stripped).unwrap_or(stripped)
        }
        _ => stripped,
    }
}

/// After the binary was replaced, Linux names the running one `<path> (deleted)`.
fn strip_deleted(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
        Some(stripped) => PathBuf::from(stripped),
        None => path,
    }
}

fn client() -> Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .user_agent(concat!("lalia/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

/// Downloads at most `limit` bytes. Errors leave out the URL.
fn fetch(
    client: &reqwest::blocking::Client,
    url: &str,
    limit: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    if cfg!(test) {
        bail!("tests never reach the network");
    }
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(reqwest::Error::without_url)?;
    if response.content_length().is_some_and(|len| len > limit) {
        bail!("download larger than expected");
    }
    let mut body = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut body)
        .map_err(|_| anyhow!("download interrupted"))?;
    if body.len() as u64 > limit {
        bail!("download larger than expected");
    }
    Ok(body)
}

/// The latest release when it is newer than this binary, from a manifest whose signature
/// matches the built-in key.
fn latest(client: &reqwest::blocking::Client) -> Result<Option<Release>> {
    let manifest = fetch(client, MANIFEST_URL, MAX_MANIFEST_BYTES, MANIFEST_TIMEOUT)?;
    let signature = fetch(client, SIGNATURE_URL, MAX_SIGNATURE_BYTES, MANIFEST_TIMEOUT)?;
    let manifest = verified_manifest(&manifest, &signature, PUBLIC_KEY)?;
    newer_release(manifest, &current_version())
}

fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("the package version is semver")
}

fn verified_manifest(bytes: &[u8], signature: &[u8], public_key: &str) -> Result<Manifest> {
    let key = PublicKey::from_base64(public_key).map_err(|_| anyhow!("invalid update key"))?;
    let signature = std::str::from_utf8(signature)
        .ok()
        .and_then(|text| Signature::decode(text).ok())
        .context("unreadable update signature")?;
    key.verify(bytes, &signature, false)
        .map_err(|_| anyhow!("the update manifest signature does not match"))?;
    serde_json::from_slice(bytes).context("unreadable update manifest")
}

fn newer_release(mut manifest: Manifest, current: &Version) -> Result<Option<Release>> {
    let version = Version::parse(&manifest.version).context("invalid version in the manifest")?;
    if !is_newer(&version, current) {
        return Ok(None);
    }
    let asset = manifest
        .assets
        .remove(ASSET)
        .context("the release has no Linux build")?;
    if asset.size > MAX_ASSET_BYTES {
        bail!("the Linux build is too large");
    }
    Ok(Some(Release { version, asset }))
}

/// Never an equal or older version, and never a prerelease. Build metadata does not count.
fn is_newer(candidate: &Version, current: &Version) -> bool {
    candidate.pre.is_empty() && candidate.cmp_precedence(current).is_gt()
}

fn check_asset(bytes: &[u8], asset: &Asset) -> Result<()> {
    if bytes.len() as u64 != asset.size {
        bail!("the download has the wrong size");
    }
    let digest = Sha256::digest(bytes);
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    if !hex.eq_ignore_ascii_case(asset.sha256.trim()) {
        bail!("the download does not match its sha256");
    }
    Ok(())
}

/// Checks the signed manifest again, downloads the release, checks it, and replaces `binary`,
/// keeping the old one as `<binary>.prev`.
fn install(client: &reqwest::blocking::Client, binary: &Path) -> Result<Outcome> {
    if let Some(reason) = blocked(binary) {
        bail!(reason);
    }
    let Some(release) = latest(client)? else {
        return Ok(Outcome::Current);
    };
    let url = format!("{DOWNLOAD_URL}/v{}/{ASSET}", release.version);
    let tarball = fetch(client, &url, release.asset.size, DOWNLOAD_TIMEOUT)?;
    check_asset(&tarball, &release.asset)?;
    let staging = Staging::new(binary.parent().context("binary has no folder")?)?;
    let extracted = extract(&tarball, staging.path())?;
    check_runs(&extracted.binary, &release.version)?;
    replace(binary, &extracted.binary, staging.path())?;
    if let Err(err) = refresh_plugin(&extracted.plugin) {
        eprintln!("lalia: cannot refresh the Omarchy widget: {err:#}");
    }
    Ok(Outcome::Updated(release.version))
}

/// A private folder next to the binary, so the final rename stays on one file system.
struct Staging(PathBuf);

impl Staging {
    fn new(dir: &Path) -> Result<Self> {
        let path = dir.join(format!(".lalia-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct Extracted {
    binary: PathBuf,
    /// The Omarchy widget files found in the tarball.
    plugin: Vec<PathBuf>,
}

/// Writes only the binary and the widget files into `dir`, under names of its own. Refuses
/// links, special files, and any path outside the top folder; skips other regular files.
fn extract(tarball: &[u8], dir: &Path) -> Result<Extracted> {
    let mut archive = tar::Archive::new(liblzma::read::XzDecoder::new(tarball));
    let mut binary = None;
    let mut plugin = Vec::new();
    for entry in archive.entries().context("unreadable tarball")? {
        let mut entry = entry.context("unreadable tarball")?;
        let path = entry.path().context("unreadable tarball")?.into_owned();
        let inner = inner_path(&path)
            .with_context(|| format!("unexpected path {} in the tarball", path.display()))?;
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            continue;
        }
        if !kind.is_file() {
            bail!("unexpected entry {} in the tarball", path.display());
        }
        let (name, mode) = match inner.as_str() {
            BINARY => (BINARY, 0o755),
            "omarchy/manifest.json" => ("manifest.json", 0o644),
            "omarchy/Panel.qml" => ("Panel.qml", 0o644),
            _ => continue,
        };
        let target = dir.join(name);
        write_new(&target, mode, &mut entry)
            .with_context(|| format!("cannot extract {inner} from the tarball"))?;
        if name == BINARY {
            binary = Some(target);
        } else {
            plugin.push(target);
        }
    }
    let binary = binary.context("the tarball has no lalia binary")?;
    Ok(Extracted { binary, plugin })
}

/// The path below the top folder, or `None` for anything outside it.
fn inner_path(path: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            Component::RootDir | Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    (parts.first() == Some(&TOP)).then(|| parts[1..].join("/"))
}

/// Fails when `path` exists, so a duplicate entry cannot overwrite a checked file.
fn write_new(path: &Path, mode: u32, source: &mut impl Read) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)?;
    std::io::copy(source, &mut file)?;
    file.sync_all()?;
    Ok(())
}

/// Runs the new binary once, so a build that cannot start on this system never replaces the
/// working one.
fn check_runs(binary: &Path, version: &Version) -> Result<()> {
    let mut tries = 0;
    let output = loop {
        match std::process::Command::new(binary).arg("--version").output() {
            // Another thread's child can briefly hold the fd of the file we just wrote.
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 10 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            result => break result.context("the new binary does not start")?,
        }
    };
    let printed = String::from_utf8_lossy(&output.stdout);
    let trimmed = printed.trim();
    if !output.status.success()
        || (trimmed != format!("lalia {version}") && trimmed != format!("pickscribe {version}"))
    {
        bail!("the new binary does not start on this system");
    }
    Ok(())
}

/// Keeps the running binary as `<binary>.prev`, then renames the new one over it.
fn replace(binary: &Path, new: &Path, staging: &Path) -> Result<()> {
    let mut previous = binary.as_os_str().to_owned();
    previous.push(".prev");
    let kept = staging.join("previous");
    if fs::hard_link(binary, &kept).is_err() {
        fs::copy(binary, &kept).context("cannot keep the previous binary")?;
    }
    fs::rename(&kept, &previous).context("cannot keep the previous binary")?;
    fs::rename(new, binary).with_context(|| format!("cannot replace {}", binary.display()))?;
    if let Some(dir) = binary.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Copies the widget files only when the widget is installed. The shell reloads them itself.
fn refresh_plugin(files: &[PathBuf]) -> Result<()> {
    let plugins = config::config_dir()
        .with_file_name("omarchy")
        .join("plugins");
    refresh_plugin_in(&plugins, files)
}

fn refresh_plugin_in(plugins: &Path, files: &[PathBuf]) -> Result<()> {
    for plugin_id in ["pickforge.lalia", "pickforge.pickscribe"] {
        let dir = plugins.join(plugin_id);
        if !dir.is_dir() {
            continue;
        }
        for file in files {
            let name = file.file_name().context("widget file has no name")?;
            let temp = dir.join(format!(".{}.tmp", name.to_string_lossy()));
            if plugin_id == "pickforge.pickscribe" {
                let text = fs::read_to_string(file)?;
                fs::write(
                    &temp,
                    text.replace("pickforge.lalia", "pickforge.pickscribe"),
                )?;
            } else {
                fs::copy(file, &temp)?;
            }
            fs::rename(&temp, dir.join(name))?;
        }
    }
    Ok(())
}

/// Finishes upgrading a v0.3.x `pickscribe` install after its legacy self-updater replaces the
/// binary in place: promotes the real binary to `lalia`, symlinks `pickscribe -> lalia`, and
/// switches a legacy non-symlink `pickscribe.service` unit to `lalia.service` with its alias.
/// Never touches `~/.config/pickscribe` or `~/.local/share/pickscribe`.
pub fn complete_legacy_migration() {
    let Ok(exe) = current_binary() else {
        return;
    };
    if blocked(&exe).is_some() {
        return;
    }
    let lalia_bin = match migrate_legacy_binary(&exe) {
        Ok(path) => path,
        Err(err) => {
            eprintln!("lalia: cannot finish binary rename migration: {err:#}");
            return;
        }
    };
    let unit_dir = config::config_dir().with_file_name("systemd").join("user");
    let was_enabled = std::process::Command::new("systemctl")
        .args(["--user", "is-enabled", "--quiet", "pickscribe.service"])
        .status()
        .is_ok_and(|s| s.success());
    match migrate_legacy_unit(&unit_dir, &lalia_bin) {
        Ok(true) => reload_migrated_unit(was_enabled),
        Ok(false) => {}
        Err(err) => eprintln!("lalia: cannot finish systemd unit migration: {err:#}"),
    }
}

fn migrate_legacy_binary(exe: &Path) -> Result<PathBuf> {
    if exe.file_name() != Some(OsStr::new(LEGACY_BINARY)) {
        return Ok(exe.to_path_buf());
    }
    let dir = exe.parent().context("binary has no parent folder")?;
    let lalia = dir.join(BINARY);
    let pid = std::process::id();
    let temp_bin = dir.join(format!(".lalia.migrate.{pid}"));
    let _ = fs::remove_file(&temp_bin);
    if fs::hard_link(exe, &temp_bin).is_err() {
        fs::copy(exe, &temp_bin).context("cannot stage lalia binary")?;
    }
    fs::rename(&temp_bin, &lalia).with_context(|| format!("cannot promote {}", lalia.display()))?;
    let temp_link = dir.join(format!(".pickscribe.migrate.{pid}"));
    let _ = fs::remove_file(&temp_link);
    symlink(BINARY, &temp_link).context("cannot stage pickscribe symlink")?;
    fs::rename(&temp_link, exe).with_context(|| format!("cannot symlink {}", exe.display()))?;
    File::open(dir)?.sync_all()?;
    Ok(lalia)
}

fn migrate_legacy_unit(unit_dir: &Path, lalia_bin: &Path) -> Result<bool> {
    let legacy = unit_dir.join("pickscribe.service");
    let current = unit_dir.join("lalia.service");
    let Ok(meta) = fs::symlink_metadata(&legacy) else {
        return Ok(false);
    };
    if !meta.file_type().is_file() || current.exists() {
        return Ok(false);
    }
    let pid = std::process::id();
    let temp_unit = unit_dir.join(format!(".lalia.service.migrate.{pid}"));
    let rendered = SERVICE_UNIT.replace("@BIN@", &lalia_bin.to_string_lossy());
    fs::write(&temp_unit, rendered).context("cannot stage lalia.service")?;
    fs::rename(&temp_unit, &current).context("cannot install lalia.service")?;
    let temp_link = unit_dir.join(format!(".pickscribe.service.migrate.{pid}"));
    let _ = fs::remove_file(&temp_link);
    symlink("lalia.service", &temp_link).context("cannot stage pickscribe.service alias")?;
    fs::rename(&temp_link, &legacy).context("cannot replace legacy pickscribe.service")?;
    Ok(true)
}

fn reload_migrated_unit(was_enabled: bool) {
    let reloaded = std::process::Command::new("systemctl")
        .args(["--user", "daemon-reload"])
        .status()
        .is_ok_and(|s| s.success());
    if !reloaded || !was_enabled {
        return;
    }
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "disable", "pickscribe.service"])
        .status();
    let _ = std::process::Command::new("systemctl")
        .args(["--user", "enable", "--force", "lalia.service"])
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn only_a_strictly_newer_stable_version_counts() {
        let current = version("0.3.0");
        assert!(is_newer(&version("0.3.1"), &current));
        assert!(is_newer(&version("1.0.0"), &current));
        assert!(!is_newer(&version("0.3.0"), &current));
        assert!(!is_newer(&version("0.2.9"), &current));
        assert!(!is_newer(&version("0.3.0+rebuild"), &current));
        assert!(!is_newer(&version("0.4.0-rc.1"), &current));
    }

    const MANIFEST: &str = r#"{"version":"0.3.1","notes":"ignored","assets":{
        "lalia-x86_64-unknown-linux-gnu.tar.xz":{"size":123,"sha256":"ab","extra":1},
        "lalia-android-arm64-v8a.apk":{"size":456,"sha256":"cd"}}}"#;

    #[test]
    fn manifest_offers_the_linux_build_of_a_newer_version_only() {
        let manifest = || serde_json::from_str::<Manifest>(MANIFEST).unwrap();
        let release = newer_release(manifest(), &version("0.3.0"))
            .unwrap()
            .unwrap();
        assert_eq!(release.version, version("0.3.1"));
        assert_eq!(release.asset.size, 123);
        assert!(
            newer_release(manifest(), &version("0.3.1"))
                .unwrap()
                .is_none()
        );
        assert!(
            newer_release(manifest(), &version("0.4.0"))
                .unwrap()
                .is_none()
        );
        let mut no_linux = manifest();
        no_linux.assets.remove(ASSET);
        assert!(newer_release(no_linux, &version("0.3.0")).is_err());
    }

    #[test]
    fn built_in_key_is_valid() {
        assert!(PublicKey::from_base64(PUBLIC_KEY).is_ok());
    }

    #[test]
    fn manifest_signature_must_match_the_exact_bytes_and_key() {
        let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let signature = minisign::sign(Some(&pair.pk), &pair.sk, MANIFEST.as_bytes(), None, None)
            .unwrap()
            .to_string();
        let key = pair.pk.to_base64();
        let manifest = verified_manifest(MANIFEST.as_bytes(), signature.as_bytes(), &key).unwrap();
        assert_eq!(manifest.version, "0.3.1");
        let changed = MANIFEST.replace("0.3.1", "0.3.2");
        assert!(verified_manifest(changed.as_bytes(), signature.as_bytes(), &key).is_err());
        assert!(verified_manifest(MANIFEST.as_bytes(), signature.as_bytes(), PUBLIC_KEY).is_err());
        assert!(verified_manifest(MANIFEST.as_bytes(), b"garbage", &key).is_err());
    }

    #[test]
    fn download_must_match_the_signed_size_and_sha256() {
        let bytes = b"release";
        let asset = |size, sha256: &str| Asset {
            size,
            sha256: sha256.into(),
        };
        let other = "a2c6e7b1c4f3fcd2cf5a3f8e3b2ce3d3f6b8b0f37d8c45d4c4a3b0c1ac4b4a4e";
        let real: String = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert!(check_asset(bytes, &asset(7, &real)).is_ok());
        assert!(check_asset(bytes, &asset(7, &real.to_uppercase())).is_ok());
        assert!(check_asset(bytes, &asset(7, other)).is_err());
        assert!(check_asset(bytes, &asset(8, &real)).is_err());
    }

    fn header(path: &[u8], kind: tar::EntryType, size: u64) -> tar::Header {
        let mut header = tar::Header::new_old();
        header.as_old_mut().name[..path.len()].copy_from_slice(path);
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_mode(0o755);
        header.set_cksum();
        header
    }

    fn tarball(entries: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, kind, data) in entries {
            let header = header(path.as_bytes(), *kind, data.len() as u64);
            builder.append(&header, *data).unwrap();
        }
        let tar = builder.into_inner().unwrap();
        let mut xz = liblzma::write::XzEncoder::new(Vec::new(), 1);
        xz.write_all(&tar).unwrap();
        xz.finish().unwrap()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("update-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extraction_takes_only_the_expected_files() {
        use tar::EntryType::{Directory, Regular};
        let dir = scratch("good");
        let bytes = tarball(&[
            ("lalia-x86_64-unknown-linux-gnu/", Directory, b""),
            ("lalia-x86_64-unknown-linux-gnu/lalia", Regular, b"bin"),
            (
                "lalia-x86_64-unknown-linux-gnu/lalia.service",
                Regular,
                b"unit",
            ),
            (
                "lalia-x86_64-unknown-linux-gnu/README.md",
                Regular,
                b"later",
            ),
            ("lalia-x86_64-unknown-linux-gnu/omarchy/", Directory, b""),
            (
                "lalia-x86_64-unknown-linux-gnu/omarchy/Panel.qml",
                Regular,
                b"qml",
            ),
            (
                "lalia-x86_64-unknown-linux-gnu/omarchy/manifest.json",
                Regular,
                b"{}",
            ),
        ]);
        let extracted = extract(&bytes, &dir).unwrap();
        assert_eq!(fs::read(&extracted.binary).unwrap(), b"bin");
        assert_eq!(extracted.plugin.len(), 2);
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["Panel.qml", "lalia", "manifest.json"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn extraction_refuses_unexpected_paths_and_entries() {
        use tar::EntryType::{Regular, Symlink};
        let dir = scratch("bad");
        for (path, kind) in [
            ("../lalia", Regular),
            ("/tmp/lalia", Regular),
            ("lalia-x86_64-unknown-linux-gnu/../lalia", Regular),
            ("other/lalia", Regular),
            ("lalia", Regular),
            ("lalia-x86_64-unknown-linux-gnu/lalia", Symlink),
        ] {
            let bytes = tarball(&[(path, kind, b"x")]);
            assert!(extract(&bytes, &dir).is_err(), "{path} was accepted");
        }
        let twice = tarball(&[
            ("lalia-x86_64-unknown-linux-gnu/lalia", Regular, b"a"),
            ("lalia-x86_64-unknown-linux-gnu/lalia", Regular, b"b"),
        ]);
        assert!(extract(&twice, &dir).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_binary_migration_promotes_pickscribe_to_lalia_and_symlinks() {
        let dir = scratch("migrate-bin");
        let pickscribe = dir.join("pickscribe");
        fs::write(&pickscribe, b"lalia-binary-bytes").unwrap();

        let promoted = migrate_legacy_binary(&pickscribe).unwrap();
        let lalia = dir.join("lalia");
        assert_eq!(promoted, lalia);
        assert!(fs::symlink_metadata(&lalia).unwrap().file_type().is_file());
        assert_eq!(fs::read(&lalia).unwrap(), b"lalia-binary-bytes");
        assert!(
            fs::symlink_metadata(&pickscribe)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&pickscribe).unwrap(), PathBuf::from("lalia"));
        // Calling again on the canonical binary is a no-op.
        assert_eq!(migrate_legacy_binary(&lalia).unwrap(), lalia);
        // After migration, Linux reports the running exe as `<path> (deleted)`. Updating must
        // resolve through the `pickscribe -> lalia` symlink so `lalia` is replaced, not the alias.
        let deleted_exe = PathBuf::from(format!("{} (deleted)", pickscribe.display()));
        let resolved = resolve_binary_target(deleted_exe);
        assert_eq!(resolved, fs::canonicalize(&lalia).unwrap());

        let staging = Staging::new(&dir).unwrap();
        let next_bin = staging.path().join("lalia");
        fs::write(&next_bin, b"lalia-v2-bytes").unwrap();
        replace(&resolved, &next_bin, staging.path()).unwrap();
        assert_eq!(fs::read(&lalia).unwrap(), b"lalia-v2-bytes");
        assert!(
            fs::symlink_metadata(&pickscribe)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&pickscribe).unwrap(), PathBuf::from("lalia"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_unit_migration_creates_lalia_service_and_aliases_pickscribe() {
        let dir = scratch("migrate-unit");
        let legacy = dir.join("pickscribe.service");
        fs::write(
            &legacy,
            "[Service]\nExecStart=/home/u/.local/bin/pickscribe\n",
        )
        .unwrap();
        let lalia_bin = PathBuf::from("/home/u/.local/bin/lalia");

        assert!(migrate_legacy_unit(&dir, &lalia_bin).unwrap());
        let current = dir.join("lalia.service");
        let body = fs::read_to_string(&current).unwrap();
        assert!(body.contains("ExecStart=/home/u/.local/bin/lalia"));
        assert!(body.contains("Alias=pickscribe.service"));
        assert!(
            fs::symlink_metadata(&legacy)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&legacy).unwrap(),
            PathBuf::from("lalia.service")
        );
        // Second call is a no-op once migrated.
        assert!(!migrate_legacy_unit(&dir, &lalia_bin).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refresh_plugin_preserves_legacy_plugin_identity() {
        let dir = scratch("refresh-plugin");
        let src = dir.join("src");
        let plugins = dir.join("plugins");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(plugins.join("pickforge.lalia")).unwrap();
        fs::create_dir_all(plugins.join("pickforge.pickscribe")).unwrap();

        let manifest = src.join("manifest.json");
        let panel = src.join("Panel.qml");
        fs::write(&manifest, r#"{"id": "pickforge.lalia", "name": "Lalia"}"#).unwrap();
        fs::write(
            &panel,
            "moduleName: \"pickforge.lalia\"\nipcTarget: \"pickforge.lalia\"\n",
        )
        .unwrap();

        refresh_plugin_in(&plugins, &[manifest, panel]).unwrap();

        let new_manifest =
            fs::read_to_string(plugins.join("pickforge.lalia/manifest.json")).unwrap();
        let legacy_manifest =
            fs::read_to_string(plugins.join("pickforge.pickscribe/manifest.json")).unwrap();
        let legacy_panel =
            fs::read_to_string(plugins.join("pickforge.pickscribe/Panel.qml")).unwrap();
        assert!(new_manifest.contains(r#""id": "pickforge.lalia""#));
        assert!(legacy_manifest.contains(r#""id": "pickforge.pickscribe""#));
        assert!(legacy_panel.contains(r#"moduleName: "pickforge.pickscribe""#));
        assert!(legacy_panel.contains(r#"ipcTarget: "pickforge.pickscribe""#));
        fs::remove_dir_all(dir).unwrap();
    }
}
