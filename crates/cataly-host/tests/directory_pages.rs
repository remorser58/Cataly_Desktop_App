#![cfg(any(target_os = "linux", target_os = "macos"))]

use cataly_protocol::{self as wire, Connection, Entry, Fault, HostLaunch, Reply, Request};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Child;
use tempfile::tempdir;

struct Host {
    control: Connection,
    _hints: Option<UnixStream>,
    // Fields drop in declaration order: close both channels before waiting.
    child: Reap,
}

struct Reap(Child);

impl Drop for Reap {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        } else {
            assert!(self.0.wait().unwrap().success());
        }
    }
}

struct Page {
    entries: Vec<Entry>,
    next: Option<u64>,
    skipped: bool,
}

impl Host {
    fn spawn() -> Self {
        let host = HostLaunch::Files
            .spawn(Path::new(env!("CARGO_BIN_EXE_cataly-host")))
            .unwrap();
        Self {
            control: host.connection,
            _hints: host.hints,
            child: Reap(host.child),
        }
    }

    fn call(&mut self, window: u64, request: Request) -> Reply {
        let request = if window == 0 {
            request
        } else {
            Request::InWindow {
                window,
                request: Box::new(request),
            }
        };
        self.control.call(request).unwrap()
    }

    fn window(&mut self) -> u64 {
        match self.call(0, Request::OpenWindow) {
            Reply::Window { window } => window,
            other => panic!("expected a new window, got {other:?}"),
        }
    }

    fn open(&mut self, window: u64, root: &Path) {
        let path = root.canonicalize().unwrap();
        let request = Request::Open {
            path: path.to_str().unwrap().into(),
        };
        assert!(
            matches!(self.call(window, request), Reply::Listing { root, .. } if Path::new(&root) == path)
        );
    }

    fn request(&mut self, window: u64, dir: &str, cursor: Option<u64>) -> Reply {
        let request = Request::DirectoryPage {
            dir: dir.into(),
            cursor,
        };
        self.call(window, request)
    }

    fn page(&mut self, window: u64, dir: &str, cursor: Option<u64>) -> Page {
        match self.request(window, dir, cursor) {
            Reply::DirectoryPage {
                dir: echoed,
                entries,
                next,
                skipped,
                ..
            } => {
                assert_eq!(echoed, dir);
                assert!(entries.len() <= wire::MAX_ENTRIES);
                Page {
                    entries,
                    next,
                    skipped,
                }
            }
            other => panic!("expected a directory page, got {other:?}"),
        }
    }

    fn changed(&mut self, window: u64, dir: &str, cursor: Option<u64>) {
        assert!(matches!(
            self.request(window, dir, cursor),
            Reply::Error(Fault::Changed)
        ));
    }

    fn close(&mut self, window: u64, cursor: u64) -> Reply {
        self.call(window, Request::CloseDirectory { cursor })
    }

    /// Reads a whole stream; returns its pages.
    fn drain(&mut self, window: u64, dir: &str) -> Vec<Page> {
        let mut pages = vec![self.page(window, dir, None)];
        while let Some(cursor) = pages.last().unwrap().next {
            pages.push(self.page(window, dir, Some(cursor)));
        }
        pages
    }

    /// Open descriptors of the host process, where observable.
    fn descriptors(&self) -> Option<usize> {
        let path = format!("/proc/{}/fd", self.child.0.id());
        cfg!(target_os = "linux").then(|| fs::read_dir(path).unwrap().count())
    }

    fn assert_descriptors(&self, expected: Option<usize>) {
        assert_eq!(self.descriptors(), expected);
    }
}

fn populate(dir: &Path, count: usize) {
    fs::create_dir_all(dir).unwrap();
    for index in 0..count {
        let path = dir.join(format!("entry-{index:04}"));
        if index % 5 == 0 {
            fs::create_dir(path).unwrap();
        } else {
            fs::write(path, "").unwrap();
        }
    }
}

fn names(pages: &[Page]) -> Vec<&str> {
    pages
        .iter()
        .flat_map(|p| p.entries.iter().map(|e| e.name.as_str()))
        .collect()
}

fn page_sorted(entries: &[Entry]) -> bool {
    entries.windows(2).all(|pair| {
        let (a, b) = (&pair[0], &pair[1]);
        (a.directory && !b.directory) || (a.directory == b.directory && a.name < b.name)
    })
}

#[test]
fn directory_pages_return_800_names_once_in_bounded_sorted_pages() {
    let root = tempdir().unwrap();
    populate(&root.path().join("sub"), 800);
    let mut host = Host::spawn();
    host.open(0, root.path());
    let Reply::DirectoryPage { root: shown, .. } = host.request(0, "sub", None) else {
        panic!("expected a directory page")
    };
    assert_eq!(Path::new(&shown), root.path().canonicalize().unwrap());

    // A new scan replaces the first one.
    let pages = host.drain(0, "sub");
    assert!(pages.len() >= 800usize.div_ceil(wire::MAX_ENTRIES));
    assert!(pages.iter().all(|p| !p.skipped && page_sorted(&p.entries)));
    let all = names(&pages);
    let unique: BTreeSet<_> = all.iter().copied().collect();
    assert_eq!(all.len(), 800);
    assert_eq!(unique.len(), 800);
    let directories = pages
        .iter()
        .flat_map(|p| &p.entries)
        .filter(|e| e.directory)
        .count();
    assert_eq!(directories, 160);
    // The stream ended and was released: no cursor of it continues.
    let last = pages[pages.len() - 2].next;
    host.changed(0, "sub", last);
}

#[test]
fn skipped_marks_unsupported_rows_and_stays_set_while_truncation_uses_next() {
    let root = tempdir().unwrap();
    populate(&root.path().join("plain"), 300);
    let mixed = root.path().join("mixed");
    populate(&mixed, 300);
    std::os::unix::fs::symlink("entry-0001", mixed.join("link")).unwrap();
    fs::write(mixed.join("bidi\u{202E}name"), "").unwrap();
    let small = root.path().join("small");
    populate(&small, 2);
    std::os::unix::fs::symlink("entry-0001", small.join("link")).unwrap();
    let mut host = Host::spawn();
    host.open(0, root.path());

    // Truncation is `next`, not `skipped`; the legacy listing calls it partial.
    let first = host.page(0, "plain", None);
    assert!(first.next.is_some() && !first.skipped);
    assert!(matches!(
        host.call(
            0,
            Request::List {
                dir: "plain".into()
            }
        ),
        Reply::Listing { partial: true, .. }
    ));

    let pages = host.drain(0, "mixed");
    let flags: Vec<bool> = pages.iter().map(|p| p.skipped).collect();
    let set = flags.iter().position(|&s| s).unwrap();
    assert!(
        flags[set..].iter().all(|&s| s),
        "skipped is sticky: {flags:?}"
    );
    let all = names(&pages);
    assert_eq!(all.len(), 300);
    assert!(all.iter().all(|n| n.starts_with("entry-")));

    let only = host.page(0, "small", None);
    assert!(only.skipped && only.next.is_none() && only.entries.len() == 2);
}

#[test]
fn a_page_of_only_skipped_rows_stays_empty_and_the_stream_continues() {
    // The host reads at most MAX_ENTRIES * 16 raw rows per page. With more
    // than two pages of rows, the one file sits on at most one of the first
    // two full pages, so the other is empty but not last, whatever the
    // directory order. Symlinks are the cheapest unsupported rows.
    let scan = wire::MAX_ENTRIES * 16;
    let root = tempdir().unwrap();
    let dir = root.path().join("links");
    fs::create_dir(&dir).unwrap();
    for index in 0..2 * scan {
        std::os::unix::fs::symlink("x", dir.join(index.to_string())).unwrap();
    }
    fs::write(dir.join("file"), "").unwrap();
    let mut host = Host::spawn();
    host.open(0, root.path());
    let pages = host.drain(0, "links");
    assert!(pages.len() >= 3);
    assert!(pages.iter().all(|p| p.skipped));
    assert!(pages[..2].iter().any(|p| p.entries.is_empty()));
    assert_eq!(names(&pages), ["file"]);
}

#[test]
fn cursors_reject_replay_other_windows_and_wrong_dirs_without_losing_the_stream() {
    let left = tempdir().unwrap();
    let right = tempdir().unwrap();
    for root in [&left, &right] {
        populate(&root.path().join("sub"), 600);
        fs::create_dir(root.path().join("other")).unwrap();
    }
    let mut host = Host::spawn();
    let second = host.window();
    host.open(0, left.path());
    host.open(second, right.path());

    let a = host.page(0, "sub", None).next.unwrap();
    let b = host.page(second, "sub", None).next.unwrap();
    host.changed(second, "sub", Some(a));
    host.changed(0, "sub", Some(b));
    host.changed(0, "other", Some(a));
    host.changed(0, "", Some(a));
    host.changed(0, "sub", Some(a - 1));
    assert!(matches!(host.close(0, b), Reply::Error(Fault::Changed)));

    let page = host.page(0, "sub", Some(a));
    let a2 = page.next.unwrap();
    host.changed(0, "sub", Some(a));
    let mut seen: BTreeSet<String> = page.entries.into_iter().map(|e| e.name).collect();
    let mut cursor = Some(a2);
    while let Some(token) = cursor {
        let page = host.page(0, "sub", Some(token));
        for entry in page.entries {
            assert!(seen.insert(entry.name));
        }
        cursor = page.next;
    }
    let rest = host.page(second, "sub", Some(b));
    assert!(!rest.entries.is_empty());
}

#[test]
fn close_list_open_new_scans_and_window_close_release_the_stream() {
    let root = tempdir().unwrap();
    populate(&root.path().join("sub"), 600);
    populate(&root.path().join("more"), 600);
    let mut host = Host::spawn();
    host.open(0, root.path());
    // Legacy clients and opened projects hold no directory stream.
    let idle = host.descriptors();
    assert!(matches!(
        host.call(0, Request::List { dir: "sub".into() }),
        Reply::Listing { .. }
    ));
    host.assert_descriptors(idle);
    let busy = idle.map(|n| n + 1);

    let c1 = host.page(0, "sub", None).next.unwrap();
    host.assert_descriptors(busy);
    assert!(matches!(
        host.close(0, c1 - 1),
        Reply::Error(Fault::Changed)
    ));
    let c2 = host.page(0, "sub", Some(c1)).next.unwrap();
    assert!(matches!(host.close(0, c2), Reply::Released));
    host.assert_descriptors(idle);
    assert!(matches!(host.close(0, c2), Reply::Error(Fault::Changed)));
    host.changed(0, "sub", Some(c2));

    // A new scan replaces the stream; legacy List and Open release it.
    let c3 = host.page(0, "sub", None).next.unwrap();
    let c4 = host.page(0, "more", None).next.unwrap();
    host.assert_descriptors(busy);
    host.changed(0, "sub", Some(c3));
    assert!(matches!(
        host.call(0, Request::List { dir: String::new() }),
        Reply::Listing { .. }
    ));
    host.assert_descriptors(idle);
    host.changed(0, "more", Some(c4));
    let c5 = host.page(0, "sub", None).next.unwrap();
    host.open(0, root.path());
    host.assert_descriptors(idle);
    host.changed(0, "sub", Some(c5));

    // Completion releases the descriptor too.
    host.drain(0, "sub");
    host.assert_descriptors(idle);

    let second = host.window();
    host.open(second, root.path());
    let opened = host.descriptors();
    assert!(host.page(second, "sub", None).next.is_some());
    host.assert_descriptors(opened.map(|n| n + 1));
    assert!(matches!(
        host.call(0, Request::CloseWindow { window: second }),
        Reply::WindowClosed { .. }
    ));
    host.assert_descriptors(idle);
}

#[test]
fn directory_paging_leaves_file_preview_and_review_valid() {
    let root = tempdir().unwrap();
    populate(&root.path().join("sub"), 600);
    fs::write(root.path().join("note.txt"), "before\n").unwrap();
    let line = "page line\n";
    fs::write(
        root.path().join("pages.txt"),
        line.repeat(wire::MAX_TEXT / line.len() + 2),
    )
    .unwrap();
    let mut host = Host::spawn();
    host.open(0, root.path());
    let Reply::Preview {
        cursor: preview, ..
    } = host.call(
        0,
        Request::Preview {
            path: "pages.txt".into(),
        },
    )
    else {
        panic!()
    };
    let Reply::Review { baseline, .. } = host.call(
        0,
        Request::Baseline {
            paths: vec!["note.txt".into()],
        },
    ) else {
        panic!()
    };

    let first = host.page(0, "sub", None).next.unwrap();
    let second = host.page(0, "sub", Some(first)).next.unwrap();
    assert!(matches!(host.close(0, second), Reply::Released));
    host.page(0, "", None);

    assert!(matches!(
        host.call(
            0,
            Request::Page {
                cursor: preview,
                forward: true,
            },
        ),
        Reply::Preview { offset, .. } if offset > 0
    ));
    fs::write(root.path().join("note.txt"), "after\n").unwrap();
    assert!(matches!(
        host.call(0, Request::Compare { baseline }),
        Reply::Review { .. }
    ));
}

#[test]
fn swapping_the_directory_or_root_path_between_pages_is_changed() {
    let outer = tempdir().unwrap();
    let root = outer.path().join("project");
    populate(&root.join("sub"), 600);
    populate(&root.join("spare"), 600);
    populate(&outer.path().join("replacement").join("sub"), 600);
    let mut host = Host::spawn();
    host.open(0, &root);

    let cursor = host.page(0, "sub", None).next.unwrap();
    fs::rename(root.join("sub"), root.join("old")).unwrap();
    fs::rename(root.join("spare"), root.join("sub")).unwrap();
    host.changed(0, "sub", Some(cursor));
    host.changed(0, "sub", Some(cursor));
    assert_eq!(names(&host.drain(0, "sub")).len(), 600);

    #[cfg(target_os = "linux")]
    {
        // Timestamps advance by clock ticks; start from a far older mtime so
        // the in-place change is visible even within one tick.
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::open(root.join("sub"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let cursor = host.page(0, "sub", None).next.unwrap();
        fs::write(root.join("sub").join("added"), "").unwrap();
        host.changed(0, "sub", Some(cursor));
    }

    let cursor = host.page(0, "sub", None).next.unwrap();
    fs::rename(&root, outer.path().join("moved")).unwrap();
    fs::rename(outer.path().join("replacement"), &root).unwrap();
    host.changed(0, "sub", Some(cursor));
    host.changed(0, "sub", Some(cursor));
}

#[cfg(target_os = "macos")]
#[test]
fn case_aliases_neither_continue_nor_start_a_stream() {
    let root = tempdir().unwrap();
    populate(&root.path().join("sub"), 600);
    let mut host = Host::spawn();
    host.open(0, root.path());
    let cursor = host.page(0, "sub", None).next.unwrap();
    host.changed(0, "SUB", Some(cursor));
    let cursor = host.page(0, "sub", Some(cursor)).next.unwrap();
    assert!(matches!(
        host.request(0, "SUB", None),
        Reply::Error(Fault::Changed | Fault::Missing)
    ));
    // Even a refused new scan replaces the previous stream.
    host.changed(0, "sub", Some(cursor));
}

#[cfg(target_os = "macos")]
#[test]
fn long_unicode_names_carry_over_between_pages_without_loss() {
    let root = tempdir().unwrap();
    let dir = root.path().join("long");
    fs::create_dir(&dir).unwrap();
    // Below 255 UTF-16 units per component; 300 of them exceed one page's
    // name budget long before MAX_ENTRIES.
    let prefix = "界".repeat(251);
    for index in 0..300 {
        fs::write(dir.join(format!("{prefix}{index:03}")), "").unwrap();
    }
    let mut host = Host::spawn();
    host.open(0, root.path());
    let pages = host.drain(0, "long");
    assert!(pages[0].entries.len() < wire::MAX_ENTRIES);
    assert!(pages.len() >= 3);
    let all = names(&pages);
    let unique: BTreeSet<_> = all.iter().copied().collect();
    assert_eq!((all.len(), unique.len()), (300, 300));
}
