//! The thread that does the slow work.
//!
//! egui redraws on one thread and expects each frame to take a millisecond or
//! two; a scan takes seconds. So the window sends a [`Request`] and draws
//! whatever [`Event`]s have come back. Every event is followed by a repaint
//! request, because egui otherwise sleeps until the mouse moves.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use burrow_tree::{cleanup, dupes, snapshot, Tree};
use eframe::egui;
use ferret_core::{Index, ScanOptions};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::shell::{self, Drive};
use crate::snapshots;
use crate::watch::{self, WatchEvent};
use ferret_core::journal::{self, Cursor};

/// One scanned volume. Shared with the window behind a lock, so the worker
/// can later update it in place as the disk changes.
pub struct Scan {
    pub letter: char,
    pub index: Index,
    pub tree: Tree,
    /// The volume's size and free space when the scan finished.
    pub drive: Drive,
    pub seconds: f64,
    /// Bumped whenever the tree changes, so cached layouts know to redo.
    pub generation: u64,
    /// Whether the change journal is being followed.
    pub live: bool,
    /// Changes folded in since the scan.
    pub changes: u64,
}

impl Scan {
    pub fn memory_bytes(&self) -> usize {
        self.index.memory_bytes() + self.tree.memory_bytes()
    }
}

pub type SharedScan = Arc<RwLock<Scan>>;

pub enum Request {
    Drives,
    Scan(char),
    Open(String),
    Reveal(String),
    CheckElevation,
    RestartElevated,
    /// Look for duplicate files in a scan, on a thread of its own so the
    /// worker stays free. Stops early when cancel is set.
    FindDuplicates {
        scan: SharedScan,
        min_size: u64,
        cancel: Arc<AtomicBool>,
    },
    /// Run the cleanup rules over a scan.
    Suggest(SharedScan),
    /// Move items to the recycle bin. Each is checked against the safety
    /// policy once more, on the scan as it is at that moment, before
    /// anything moves.
    Recycle {
        scan: SharedScan,
        items: Vec<Removal>,
    },
    OpenRecycleBin,
    OpenDiskCleanup,
    /// The saved snapshots of a drive.
    ListSnapshots(char),
    /// Compare a saved snapshot with the scan as it is now.
    Compare {
        scan: SharedScan,
        saved: snapshots::Saved,
    },
}

pub enum Event {
    Drives(Vec<Drive>),
    Progress {
        letter: char,
        percent: u8,
    },
    Scanned(char, Result<SharedScan, String>),
    Elevation(bool),
    /// The disk changed and the scan was updated in place.
    Changed,
    /// The change journal can no longer be followed; a rescan is needed.
    Stale,
    DupesProgress(dupes::Progress),
    Snapshots(Vec<snapshots::Saved>),
    Compared {
        saved: snapshots::Saved,
        /// Used space now, to set against the snapshot's.
        used_now: u64,
        changes: Vec<snapshot::Change>,
    },
    /// The snapshot could not be read back.
    CompareFailed(snapshots::Saved),
    Suggestions {
        generation: u64,
        list: Vec<cleanup::Suggestion>,
    },
    /// What a recycle achieved. `bytes` is what was sent: the space only
    /// comes back when the recycle bin is emptied. `refused` counts items
    /// the last safety check turned away, `changed` the duplicates that no
    /// longer are.
    Recycled {
        result: shell::Recycled,
        bytes: u64,
        refused: usize,
        changed: usize,
    },
    DupesFound {
        groups: Vec<dupes::Group>,
        seconds: f64,
        cancelled: bool,
    },
    Failed(String),
    /// An elevated copy is starting; this one should close.
    Restarting,
}

pub struct Worker {
    requests: Sender<Request>,
    events: Receiver<Event>,
}

impl Worker {
    pub fn start(ctx: egui::Context) -> Self {
        let (request_tx, request_rx) = mpsc::channel::<Request>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        std::thread::Builder::new()
            .name("burrow-worker".into())
            .spawn(move || {
                run(
                    request_rx,
                    Sink {
                        events: event_tx,
                        ctx,
                    },
                )
            })
            .expect("could not start the worker thread");
        Self {
            requests: request_tx,
            events: event_rx,
        }
    }

    pub fn send(&self, request: Request) {
        let _ = self.requests.send(request);
    }

    pub fn drain(&self) -> Vec<Event> {
        let mut events = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            events.push(event);
        }
        events
    }
}

#[derive(Clone)]
struct Sink {
    events: Sender<Event>,
    ctx: egui::Context,
}

impl Sink {
    fn send(&self, event: Event) {
        if self.events.send(event).is_ok() {
            self.ctx.request_repaint();
        }
    }
}

fn run(requests: Receiver<Request>, sink: Sink) {
    while let Ok(request) = requests.recv() {
        match request {
            Request::Drives => sink.send(Event::Drives(shell::drives())),
            Request::Scan(letter) => {
                let result = scan(letter, &sink);
                if let Ok((shared, _)) = &result {
                    // Record this scan for later comparison, off the worker so
                    // the window gets its map first.
                    let shared = shared.clone();
                    let sink = sink.clone();
                    let _ = std::thread::Builder::new()
                        .name("burrow-snapshot".into())
                        .spawn(move || {
                            let snap = shared.read().ok().map(|s| {
                                snapshot::capture(&s.index, &s.tree, s.drive.used(), unix_now())
                            });
                            if let Some(snap) = snap {
                                let _ = snapshots::save(&snap);
                                sink.send(Event::Snapshots(snapshots::list(letter)));
                            }
                        });
                }
                if let Ok((shared, Some(cursor))) = &result {
                    let watch_sink = sink.clone();
                    watch::spawn(Arc::downgrade(shared), letter, *cursor, move |event| {
                        watch_sink.send(match event {
                            WatchEvent::Updated => Event::Changed,
                            WatchEvent::Stale => Event::Stale,
                        })
                    });
                }
                sink.send(Event::Scanned(letter, result.map(|(shared, _)| shared)));
            }
            Request::Open(path) => {
                if let Err(err) = shell::open(&path) {
                    sink.send(Event::Failed(err));
                }
            }
            Request::Reveal(path) => {
                if let Err(err) = shell::reveal(&path) {
                    sink.send(Event::Failed(err));
                }
            }
            Request::FindDuplicates {
                scan,
                min_size,
                cancel,
            } => {
                let sink = sink.clone();
                let _ = std::thread::Builder::new()
                    .name("burrow-dupes".into())
                    .spawn(move || find_duplicates(&scan, min_size, &cancel, &sink));
            }
            Request::Suggest(scan) => {
                let found = scan.read().ok().map(|s| {
                    let now = now_filetime();
                    let profile = shell::profile_name();
                    (
                        s.generation,
                        cleanup::suggest(&s.index, &s.tree, now, &profile),
                    )
                });
                if let Some((generation, list)) = found {
                    sink.send(Event::Suggestions { generation, list });
                }
            }
            Request::Recycle { scan, items } => {
                let cleared = cleared_for_removal(&scan, items);
                sink.send(Event::Recycled {
                    result: shell::recycle(&cleared.paths),
                    bytes: cleared.bytes,
                    refused: cleared.refused,
                    changed: cleared.changed,
                });
            }
            Request::ListSnapshots(letter) => sink.send(Event::Snapshots(snapshots::list(letter))),
            Request::Compare { scan, saved } => sink.send(compare(&scan, saved)),
            Request::OpenRecycleBin => {
                if let Err(err) = shell::open_recycle_bin() {
                    sink.send(Event::Failed(err));
                }
            }
            Request::OpenDiskCleanup => {
                if let Err(err) = shell::open_disk_cleanup() {
                    sink.send(Event::Failed(err));
                }
            }
            Request::CheckElevation => sink.send(Event::Elevation(shell::is_elevated())),
            Request::RestartElevated => match shell::restart_elevated() {
                Ok(()) => {
                    sink.send(Event::Restarting);
                    return;
                }
                Err(err) => sink.send(Event::Failed(err)),
            },
        }
    }
}

/// Always an answer, whatever became of the snapshot: the window waits for
/// one.
fn compare(scan: &SharedScan, saved: snapshots::Saved) -> Event {
    let now = scan.read().ok().map(|s| {
        let used = s.drive.used();
        (snapshot::capture(&s.index, &s.tree, used, unix_now()), used)
    });
    match (now, snapshots::load(&saved)) {
        (Some((now, used_now)), Some(then)) => Event::Compared {
            saved,
            used_now,
            changes: snapshot::diff(&then, &now, 10 << 20),
        },
        _ => Event::CompareFailed(saved),
    }
}

/// Progress is passed on no more often than this; the engine reports far
/// more often than a bar can show.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

fn scan(letter: char, sink: &Sink) -> Result<(SharedScan, Option<Cursor>), String> {
    let started = Instant::now();
    // Where the change journal stands *before* the table is read, so nothing
    // that happens during the scan is missed. No journal just means no live
    // updates.
    let cursor = ferret_core::Volume::open(letter)
        .ok()
        .and_then(|volume| journal::cursor_at_end(&volume).ok());
    let mut last = Instant::now() - PROGRESS_EVERY;
    // Metafiles included: `$MFT` alone is gigabytes on a big disk, and a
    // disk-usage view that hid it would leave that space unexplained.
    let options = ScanOptions {
        include_system: true,
    };
    let index = ferret_core::scan_with_progress(letter, options, |progress| {
        if last.elapsed() >= PROGRESS_EVERY {
            last = Instant::now();
            sink.send(Event::Progress {
                letter,
                percent: (progress.fraction() * 100.0).round() as u8,
            });
        }
    })
    .map_err(|err| {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            "needs_elevation".to_string()
        } else {
            format!("scan_failed:{err}")
        }
    })?;

    let tree = Tree::build(&index);
    let drive = shell::drive(letter).unwrap_or(Drive {
        letter,
        label: String::new(),
        filesystem: "NTFS".into(),
        total: 0,
        free: 0,
    });

    let shared = Arc::new(RwLock::new(Scan {
        letter,
        index,
        tree,
        drive,
        seconds: started.elapsed().as_secs_f64(),
        generation: 1,
        live: cursor.is_some(),
        changes: 0,
    }));
    Ok((shared, cursor))
}

fn find_duplicates(scan: &SharedScan, min_size: u64, cancel: &AtomicBool, sink: &Sink) {
    let started = Instant::now();
    // The list of candidates needs the index; the reading does not, so the
    // lock is held only for the first.
    let candidates = match scan.read() {
        Ok(scan) => dupes::candidates(&scan.index, &scan.tree, min_size, &shell::profile_name()),
        Err(_) => return,
    };
    let last = std::sync::Mutex::new(Instant::now() - PROGRESS_EVERY);
    let groups = dupes::find(candidates, &dupes::Disk, cancel, &|progress| {
        if let Ok(mut last) = last.lock() {
            if last.elapsed() >= PROGRESS_EVERY {
                *last = Instant::now();
                sink.send(Event::DupesProgress(progress));
            }
        }
    });
    sink.send(Event::DupesFound {
        groups,
        seconds: started.elapsed().as_secs_f64(),
        cancelled: cancel.load(Ordering::Relaxed),
    });
}

/// The current time as a FILETIME, the unit the index keeps times in.
fn now_filetime() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_secs() + 11_644_473_600) * 10_000_000)
        .unwrap_or(0)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// What makes something removable.
#[derive(Debug, Clone)]
pub enum Why {
    /// The person picked it.
    Picked,
    /// The cleanup rule with this id named it, which may reach into
    /// application data and Windows' temp folders — its own places there,
    /// and no others.
    Rule(&'static str),
    /// It has the same contents as each of these, which stay.
    CopyOf(Vec<String>),
}

/// One thing to move to the recycle bin.
#[derive(Debug, Clone)]
pub struct Removal {
    pub path: String,
    pub why: Why,
}

/// What the last gate let through, and what it did not.
#[derive(Debug, Default)]
struct Cleared {
    paths: Vec<String>,
    /// What those paths hold on disk.
    bytes: u64,
    refused: usize,
    changed: usize,
}

/// The last gate. Every path is found again in the scan as it is now and
/// put to the safety policy; whatever cannot be found, or is refused, stays
/// where it is. So does a duplicate whose contents have moved on. Nothing
/// the window got wrong can get past this.
fn cleared_for_removal(scan: &SharedScan, items: Vec<Removal>) -> Cleared {
    let mut out = Cleared::default();
    let asked = items.len();
    let mut cleared: Vec<(Removal, u64)> = {
        let Ok(scan) = scan.read() else {
            out.refused = asked;
            return out;
        };
        let profile = shell::profile_name();
        let mut gate = cleanup::Gate::new(&scan.index, &scan.tree, now_filetime(), &profile);
        items
            .into_iter()
            .filter(|item| shell::names_itself(&item.path))
            .filter_map(|item| {
                let rule = match item.why {
                    Why::Rule(id) => Some(id),
                    Why::Picked | Why::CopyOf(_) => None,
                };
                let node = gate.clear(&item.path, rule)?;
                Some((item, scan.tree.totals(node).allocated))
            })
            .collect()
    };
    cleared.retain(|(item, _)| !just_arrived(item));
    out.refused = asked - cleared.len();

    // Reading files takes a while, so no lock is held for it.
    let copies: Vec<(String, Vec<String>)> = cleared
        .iter()
        .filter_map(|(item, _)| match &item.why {
            Why::CopyOf(others) => Some((item.path.clone(), others.clone())),
            _ => None,
        })
        .collect();
    let mut still = dupes::still_identical(&dupes::Disk, &copies).into_iter();
    for (item, bytes) in cleared {
        if matches!(item.why, Why::CopyOf(_)) && still.next() != Some(true) {
            out.changed += 1;
            continue;
        }
        out.bytes += bytes;
        out.paths.push(item.path);
    }
    out
}

/// Whether a rule that waits named something put there only recently. The
/// index knows when a file was modified, and unpacking or copying one
/// brings an old date along.
fn just_arrived(item: &Removal) -> bool {
    let Why::Rule(id) = item.why else {
        return false;
    };
    let settle = Duration::from_secs(cleanup::SETTLE_DAYS * 86_400);
    cleanup::rule(id).is_some_and(|rule| rule.waits())
        && shell::created(&item.path)
            // A creation time in the future is as recent as they come.
            .is_some_and(|at| at.elapsed().map_or(true, |age| age < settle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferret_core::testing::{dir, file, index_from_specs};
    use ferret_core::ROOT_RECORD;

    fn shared(index: Index) -> SharedScan {
        let tree = Tree::build(&index);
        Arc::new(RwLock::new(Scan {
            letter: 'C',
            index,
            tree,
            drive: Drive {
                letter: 'C',
                label: String::new(),
                filesystem: "NTFS".into(),
                total: 0,
                free: 0,
            },
            seconds: 0.0,
            generation: 1,
            live: false,
            changes: 0,
        }))
    }

    #[test]
    fn a_damaged_snapshot_is_answered_not_waited_for() {
        let path = std::env::temp_dir().join(format!("burrow-test-{}.snap", std::process::id()));
        std::fs::write(&path, b"FDSNAP01 and then nothing that makes sense").unwrap();
        let saved = snapshots::Saved {
            path: path.clone(),
            taken: 1,
            used: 1,
        };
        let answer = compare(&shared(index_from_specs(vec![])), saved.clone());
        let _ = std::fs::remove_file(&path);
        assert!(matches!(answer, Event::CompareFailed(s) if s == saved));
        // Nor is one that has been pruned meanwhile.
        let gone = compare(&shared(index_from_specs(vec![])), saved);
        assert!(matches!(gone, Event::CompareFailed(_)));
    }

    #[test]
    fn the_gate_counts_what_it_turns_away() {
        let scan = shared(index_from_specs(vec![
            dir(20, ROOT_RECORD, "BurrowTestNoSuchFolder"),
            file(21, 20, "picked.txt").sized(4096),
            file(22, 20, "copy.txt").sized(4096),
            file(23, 20, "dotted.").sized(4096),
            dir(24, ROOT_RECORD, "Windows"),
            file(25, 24, "explorer.exe").sized(4096),
        ]));
        let item = |name: &str, why| Removal {
            path: format!(r"C:\{name}"),
            why,
        };
        let cleared = cleared_for_removal(
            &scan,
            vec![
                item(r"BurrowTestNoSuchFolder\picked.txt", Why::Picked),
                // On no disk, so no longer the same as anything.
                item(
                    r"BurrowTestNoSuchFolder\copy.txt",
                    Why::CopyOf(vec![r"C:\BurrowTestNoSuchFolder\picked.txt".into()]),
                ),
                item(r"BurrowTestNoSuchFolder\dotted.", Why::Picked),
                item(r"Windows\explorer.exe", Why::Rule("windows_temp")),
            ],
        );
        assert_eq!(cleared.paths, [r"C:\BurrowTestNoSuchFolder\picked.txt"]);
        assert_eq!(cleared.bytes, 4096);
        assert_eq!((cleared.refused, cleared.changed), (2, 1));
    }

    #[test]
    fn something_just_unpacked_into_temp_is_recent_whatever_its_date() {
        let path = std::env::temp_dir().join(format!("burrow-test-{}.tmp", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let item = |why| Removal {
            path: path.to_string_lossy().into_owned(),
            why,
        };
        let verdicts = [
            just_arrived(&item(Why::Rule("user_temp"))),
            just_arrived(&item(Why::Rule("browser_cache"))),
            just_arrived(&item(Why::Picked)),
        ];
        let _ = std::fs::remove_file(&path);
        assert_eq!(verdicts, [true, false, false]);
    }
}
