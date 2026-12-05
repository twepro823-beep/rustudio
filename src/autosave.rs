//! Place-level periodic autosave and crash recovery.
//!
//! Writes dirty places as binary `.rbxl` snapshots with a JSON sidecar
//! manifest into `<cache>/rustudio/autosave/`. A clean save, document switch,
//! or clean exit removes the session's recovery files; after a crash, the next
//! startup detects leftover manifests and offers a "Recover unsaved work?"
//! modal.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rbx_dom_weak::types::Ref;
use rbx_dom_weak::WeakDom;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryEntry {
    pub title: String,
    pub original_path: Option<PathBuf>,
    pub autosave_file: String,
    pub pid: u32,
    pub saved_unix_secs: u64,
}

#[derive(Clone, Debug)]
pub struct RecoveryItem {
    pub entry: RecoveryEntry,
    pub manifest_path: PathBuf,
    pub rbxl_path: PathBuf,
}

pub struct AutosaveState {
    /// Stem (`<name>-<pid>-auto`) currently written on disk for this session.
    current_stem: Option<String>,
    /// Revision last written to disk (or queued) so unchanged docs aren't rewritten.
    last_saved_revision: u64,
    last_attempt: Instant,
    in_flight: Option<(String, Receiver<Result<(), String>>)>,
    /// Set if the user saved/closed/discarded while a background write was running.
    discard_in_flight: bool,
    pub pending_recovery: Vec<RecoveryItem>,
    pub recovery_modal_open: bool,
}

impl Default for AutosaveState {
    fn default() -> Self {
        Self {
            current_stem: None,
            last_saved_revision: 0,
            last_attempt: Instant::now(),
            in_flight: None,
            discard_in_flight: false,
            pending_recovery: Vec::new(),
            recovery_modal_open: false,
        }
    }
}

pub fn dir() -> PathBuf {
    rustudio_core::assets::cache_dir().join("autosave")
}

pub fn open_folder() -> std::io::Result<()> {
    let dir = dir();
    std::fs::create_dir_all(&dir)?;
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if std::env::var_os("RUSTUDIO_NO_OPEN").is_none() {
        std::process::Command::new(opener).arg(dir).spawn()?;
    }
    Ok(())
}

pub fn autosave_stem(title: &str, pid: u32) -> String {
    let base = title
        .strip_suffix(".rbxlx")
        .or_else(|| title.strip_suffix(".rbxl"))
        .unwrap_or(title);
    let mut clean: String = base
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    clean.truncate(48);
    let clean = clean.trim_matches('_');
    let name = if clean.is_empty() { "Place" } else { clean };
    format!("{name}-{pid}-auto")
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

pub fn write_autosave_to_dir(
    dir: &Path,
    stem: &str,
    dom: &WeakDom,
    roots: &[Ref],
    title: &str,
    original_path: Option<PathBuf>,
    pid: u32,
) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let rbxl_name = format!("{stem}.rbxl");
    let rbxl_path = dir.join(&rbxl_name);
    let rbxl_tmp = dir.join(format!("{stem}.rbxl.tmp"));
    let json_path = dir.join(format!("{stem}.json"));
    let json_tmp = dir.join(format!("{stem}.json.tmp"));

    let mut buf = Vec::new();
    if let Err(e) = rbx_binary::to_writer(&mut buf, dom, roots) {
        return Err(format!("autosave encode failed: {e}"));
    }
    if let Err(e) = std::fs::write(&rbxl_tmp, &buf) {
        let _ = std::fs::remove_file(&rbxl_tmp);
        return Err(format!("{}: {e}", rbxl_tmp.display()));
    }
    if let Err(e) = std::fs::rename(&rbxl_tmp, &rbxl_path) {
        let _ = std::fs::remove_file(&rbxl_tmp);
        return Err(format!("{}: {e}", rbxl_path.display()));
    }

    let entry = RecoveryEntry {
        title: title.to_string(),
        original_path,
        autosave_file: rbxl_name,
        pid,
        saved_unix_secs: unix_secs_now(),
    };
    let json = serde_json::to_vec_pretty(&entry).map_err(|e| e.to_string())?;
    if let Err(e) = std::fs::write(&json_tmp, &json) {
        let _ = std::fs::remove_file(&json_tmp);
        return Err(format!("{}: {e}", json_tmp.display()));
    }
    if let Err(e) = std::fs::rename(&json_tmp, &json_path) {
        let _ = std::fs::remove_file(&json_tmp);
        return Err(format!("{}: {e}", json_path.display()));
    }
    Ok(())
}

pub fn remove_stem_in(dir: &Path, stem: &str) {
    for ext in ["rbxl", "rbxl.tmp", "json", "json.tmp"] {
        let _ = std::fs::remove_file(dir.join(format!("{stem}.{ext}")));
    }
}

pub fn remove_recovery_files(item: &RecoveryItem) {
    let _ = std::fs::remove_file(&item.manifest_path);
    let _ = std::fs::remove_file(&item.rbxl_path);
}

pub fn scan_recoverable_in(dir: &Path, current_pid: u32) -> Vec<RecoveryItem> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_slice::<RecoveryEntry>(&bytes) else {
            continue;
        };
        if parsed.pid == current_pid || is_pid_alive(parsed.pid) {
            continue;
        }
        let rbxl_path = dir.join(&parsed.autosave_file);
        if !rbxl_path.is_file() {
            continue;
        }
        items.push(RecoveryItem {
            entry: parsed,
            manifest_path: path,
            rbxl_path,
        });
    }
    items.sort_by(|a, b| b.entry.saved_unix_secs.cmp(&a.entry.saved_unix_secs));
    items
}

impl AutosaveState {
    pub fn scan_startup(&mut self) {
        let items = scan_recoverable_in(&dir(), std::process::id());
        if !items.is_empty() {
            self.pending_recovery = items;
            self.recovery_modal_open = true;
        }
    }

    /// Removes any recovery files created by this session (e.g. on save, close, or clean exit).
    pub fn clear_current(&mut self, current_doc_revision: u64) {
        let dir = dir();
        if let Some(stem) = self.current_stem.take() {
            remove_stem_in(&dir, &stem);
        }
        if self.in_flight.is_some() {
            self.discard_in_flight = true;
        }
        self.last_saved_revision = current_doc_revision;
        self.last_attempt = Instant::now();
    }

    /// Polls any in-flight background autosave and triggers a new one when due.
    pub fn tick(
        &mut self,
        enabled: bool,
        interval_minutes: u64,
        is_dirty: bool,
        doc_revision: u64,
        playing: bool,
        snapshot_fn: impl FnOnce() -> (WeakDom, Vec<Ref>, String, Option<PathBuf>),
    ) {
        if let Some((stem, rx)) = self.in_flight.take() {
            match rx.try_recv() {
                Ok(res) => {
                    if self.discard_in_flight {
                        self.discard_in_flight = false;
                        remove_stem_in(&dir(), &stem);
                    } else if res.is_ok() {
                        if let Some(old) = self.current_stem.replace(stem) {
                            if self.current_stem.as_deref() != Some(old.as_str()) {
                                remove_stem_in(&dir(), &old);
                            }
                        }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    self.in_flight = Some((stem, rx));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.discard_in_flight = false;
                }
            }
        }

        if !enabled || !is_dirty || playing || doc_revision == self.last_saved_revision {
            return;
        }
        let interval = Duration::from_secs(interval_minutes.max(1) * 60);
        if self.last_attempt.elapsed() < interval {
            return;
        }

        self.last_attempt = Instant::now();
        self.last_saved_revision = doc_revision;
        self.discard_in_flight = false;

        let (dom, roots, title, original_path) = snapshot_fn();
        let pid = std::process::id();
        let stem = autosave_stem(&title, pid);
        let dir = dir();
        let (tx, rx) = mpsc::channel();
        self.in_flight = Some((stem.clone(), rx));

        let _ = std::thread::Builder::new()
            .name("place-autosave".into())
            .spawn(move || {
                let res = write_autosave_to_dir(
                    &dir,
                    &stem,
                    &dom,
                    &roots,
                    &title,
                    original_path,
                    pid,
                );
                let _ = tx.send(res);
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rbx_dom_weak::InstanceBuilder;
    use rustudio_core::doc::Document;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rustudio-autosave-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn autosave_stem_sanitizes_titles() {
        assert_eq!(autosave_stem("My Place.rbxlx", 42), "My_Place-42-auto");
        assert_eq!(autosave_stem("foo/bar:baz.rbxl", 7), "foo_bar_baz-7-auto");
        assert_eq!(autosave_stem("...", 9), "Place-9-auto");
    }

    #[test]
    fn autosave_writes_rbxl_and_manifest_and_clears_on_clean_exit() {
        let dir = temp_dir("roundtrip");
        let mut doc = Document::new_place();
        let ws = doc.workspace().unwrap();
        let part = doc.dom.insert(ws, InstanceBuilder::new("Part").with_name("AutosavedPart"));
        assert!(doc.dom.get_by_ref(part).is_some());

        let (dom, roots) = doc.save_snapshot();
        let fake_crashed_pid = 999_999_991;
        let stem = autosave_stem("TestPlace.rbxlx", fake_crashed_pid);
        write_autosave_to_dir(
            &dir,
            &stem,
            &dom,
            &roots,
            "TestPlace.rbxlx",
            Some(PathBuf::from("/tmp/TestPlace.rbxlx")),
            fake_crashed_pid,
        )
        .expect("autosave write must succeed");

        let found = scan_recoverable_in(&dir, std::process::id());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].entry.title, "TestPlace.rbxlx");
        assert_eq!(
            found[0].entry.original_path.as_deref(),
            Some(Path::new("/tmp/TestPlace.rbxlx"))
        );

        let recovered = Document::open(&found[0].rbxl_path).expect("recovered rbxl must open");
        let rec_ws = recovered.workspace().unwrap();
        let has_part = recovered
            .dom
            .get_by_ref(rec_ws)
            .unwrap()
            .children()
            .iter()
            .any(|&c| recovered.dom.get_by_ref(c).is_some_and(|i| i.name == "AutosavedPart"));
        assert!(has_part, "recovered place must contain AutosavedPart");

        remove_stem_in(&dir, &stem);
        assert!(scan_recoverable_in(&dir, std::process::id()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_recoverable_skips_missing_rbxl_and_current_pid() {
        let dir = temp_dir("filter");
        let my_pid = std::process::id();
        let orphan = RecoveryEntry {
            title: "Orphan".into(),
            original_path: None,
            autosave_file: "missing.rbxl".into(),
            pid: 999_999_992,
            saved_unix_secs: 100,
        };
        std::fs::write(
            dir.join("orphan.json"),
            serde_json::to_vec(&orphan).unwrap(),
        )
        .unwrap();

        let mine = RecoveryEntry {
            title: "Mine".into(),
            original_path: None,
            autosave_file: "mine.rbxl".into(),
            pid: my_pid,
            saved_unix_secs: 200,
        };
        std::fs::write(dir.join("mine.rbxl"), b"dummy").unwrap();
        std::fs::write(dir.join("mine.json"), serde_json::to_vec(&mine).unwrap()).unwrap();

        assert!(scan_recoverable_in(&dir, my_pid).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
