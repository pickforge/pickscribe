//! Recent dictations, kept so text is never lost when no field had focus. Stored as JSON lines
//! in `~/.local/share/pickscribe/history.jsonl`, readable only by the user. Audio is never kept.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::config;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    /// Unix seconds.
    pub at: u64,
    pub mode: Mode,
    /// The text that was pasted, or would have been.
    pub text: String,
    /// What Whisper heard, before the AI cleanup.
    pub transcript: String,
    /// False when the text was not pasted.
    pub delivered: bool,
    pub audio_ms: u64,
    /// Words Whisper was unsure about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub doubtful: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Ai,
    Raw,
}

impl Item {
    pub fn new(mode: Mode, text: String, transcript: String, audio_ms: u64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        Self {
            id: now.as_millis().to_string(),
            at: now.as_secs(),
            mode,
            text,
            transcript,
            delivered: false,
            audio_ms,
            doubtful: Vec::new(),
        }
    }
}

/// Newest last, as stored.
pub fn load() -> Result<Vec<Item>> {
    let path = path();
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(parse(&text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn parse(text: &str) -> Vec<Item> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Appends an item and drops the oldest ones beyond `limit`. Uses O(1) file append while
/// under `limit`, and rewrites atomically only when trimming older entries.
pub fn append(item: &Item, limit: usize) -> Result<()> {
    append_at(&path(), item, limit)
}

fn append_at(path: &Path, item: &Item, limit: usize) -> Result<()> {
    if limit == 0 {
        return Ok(());
    }
    let dir = path.parent().context("history path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let lock = File::create(dir.join("history.lock"))?;
    lock.lock()?;
    let existing = match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
    };
    let can_append = existing.as_deref().is_none_or(|text| {
        (text.is_empty() || text.ends_with('\n')) && text.lines().count() < limit
    });
    if can_append {
        let mut line = serde_json::to_string(item)?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot write {}", path.display()))?;
        file.write_all(line.as_bytes())?;
        file.sync_data()?;
        return Ok(());
    }
    let mut items = parse(existing.as_deref().unwrap_or_default());
    items.push(item.clone());
    let excess = items.len().saturating_sub(limit);
    items.drain(..excess);
    write_items(path, &items)
}

/// Applies `change` to the stored items under a lock, so the daemon and the CLI never
/// overwrite each other.
pub fn edit(change: impl FnOnce(&mut Vec<Item>)) -> Result<()> {
    let path = path();
    let dir = path.parent().context("history path has no parent")?;
    std::fs::create_dir_all(dir)?;
    let lock = File::create(dir.join("history.lock"))?;
    lock.lock()?;
    let mut items = load()?;
    change(&mut items);
    write_items(&path, &items)
}

fn write_items(path: &Path, items: &[Item]) -> Result<()> {
    let mut text = String::new();
    for item in items {
        text.push_str(&serde_json::to_string(item)?);
        text.push('\n');
    }
    config::write_private(path, text.as_bytes())
}

pub fn path() -> PathBuf {
    config::data_dir().join("history.jsonl")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_round_trip_and_bad_lines_are_skipped() {
        let item = Item::new(Mode::Ai, "Olá.".into(), "olá".into(), 1200);
        let text = format!("{}\nnot json\n", serde_json::to_string(&item).unwrap());
        assert_eq!(parse(&text), [item]);
    }

    #[test]
    fn mode_uses_lowercase_names() {
        assert_eq!(serde_json::to_string(&Mode::Raw).unwrap(), "\"raw\"");
    }

    #[test]
    fn append_uses_in_place_writes_under_limit_and_trims_above_limit() {
        use std::os::unix::fs::MetadataExt;
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("history-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("history.jsonl");
        let first = Item::new(Mode::Raw, "one".into(), "one".into(), 500);
        let second = Item::new(Mode::Raw, "two".into(), "two".into(), 500);
        let third = Item::new(Mode::Raw, "three".into(), "three".into(), 500);
        append_at(&path, &first, 2).unwrap();
        let inode = std::fs::metadata(&path).unwrap().ino();
        append_at(&path, &second, 2).unwrap();
        // Under limit: appended directly without rewriting the file.
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        append_at(&path, &third, 2).unwrap();
        let stored = parse(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(stored, [second, third]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
