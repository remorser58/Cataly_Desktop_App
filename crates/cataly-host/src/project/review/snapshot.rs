use super::{Project, check_rel, edit::Change, private};
use crate::project::{fault, open_local_dir, same};
use cataly_protocol::{Fault, MAX_REVIEW_FILES, MAX_TEXT, review_digest};
use rustix::fs::{self, Dir, Mode, OFlags, ResolveFlags, Stat};
use serde::{Serialize, Serializer};
use std::{fs::File, io::Write, os::fd::OwnedFd, path::Path, sync::Arc};

pub(crate) struct Selection {
    // Pin identity only. A check never owns a browsing cursor or review.
    dir: OwnedFd,
    root: String,
    files: Vec<Source>,
}

enum Source {
    Captured {
        path: String,
        version: Stat,
        text: String,
    },
    Proposed(Arc<Change>),
}

impl Source {
    fn path(&self) -> &str {
        match self {
            Self::Captured { path, .. } => path,
            Self::Proposed(change) => &change.path,
        }
    }

    fn version(&self) -> &Stat {
        match self {
            Self::Captured { version, .. } => version,
            Self::Proposed(change) => &change.version,
        }
    }

    // The manifest and workspace must always describe the same bytes.
    fn text(&self) -> &str {
        match self {
            Self::Captured { text, .. } => text,
            Self::Proposed(change) => &change.after,
        }
    }
}

struct Manifest<'a>(&'a [Source]);

impl Serialize for Manifest<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Entry<'a> {
            path: &'a str,
            bytes: usize,
            sha256: [u8; 32],
        }
        serializer.collect_seq(self.0.iter().map(|file| Entry {
            path: file.path(),
            bytes: file.text().len(),
            sha256: review_digest(file.text().as_bytes()),
        }))
    }
}

impl Selection {
    fn pinned(project: &Project, files: Vec<Source>) -> Result<Self, Fault> {
        Ok(Self {
            dir: project.fd.try_clone().map_err(|_| Fault::Unavailable)?,
            root: project.root.clone(),
            files,
        })
    }

    pub(crate) fn capture(project: &Project, paths: Vec<String>) -> Result<Self, Fault> {
        if paths.is_empty() || paths.len() > MAX_REVIEW_FILES {
            return Err(Fault::Capacity);
        }
        let mut files: Vec<Source> = Vec::with_capacity(paths.len());
        let mut remaining = MAX_TEXT;
        for path in paths {
            check_rel(&path)?;
            if private(&path) || files.iter().any(|f| f.path() == path) {
                return Err(Fault::Denied);
            }
            let (version, _, text) = project.read_checked(&path, 0, None, true)?;
            if version.st_nlink != 1 || files.iter().any(|f| same(&version, f.version())) {
                return Err(Fault::Denied);
            }
            remaining = remaining.checked_sub(text.len()).ok_or(Fault::TooLarge)?;
            files.push(Source::Captured {
                path,
                version,
                text,
            });
        }
        Self::pinned(project, files)
    }

    pub(super) fn proposed(
        project: &Project,
        changes: impl ExactSizeIterator<Item = Arc<Change>>,
    ) -> Result<Self, Fault> {
        let mut files: Vec<Source> = Vec::with_capacity(changes.len());
        for change in changes {
            if files.iter().any(|f| same(&change.version, f.version())) {
                return Err(Fault::Denied);
            }
            files.push(Source::Proposed(change));
        }
        Self::pinned(project, files)
    }

    pub(crate) fn path_bytes(&self) -> usize {
        self.files.iter().map(|file| file.path().len()).sum()
    }

    pub(crate) fn manifest(&self) -> impl Serialize + '_ {
        Manifest(&self.files)
    }

    pub(crate) fn verify(&self, project: &Project) -> Result<(), Fault> {
        let root = fs::fstat(&self.dir).map_err(fault)?;
        if project.root() != self.root || !same(&root, &fs::fstat(&project.fd).map_err(fault)?) {
            return Err(Fault::Changed);
        }
        for file in &self.files {
            match file {
                Source::Captured {
                    path,
                    version,
                    text,
                } => {
                    let (current, _, bytes) = project
                        .read_checked(path, 0, Some(version), true)
                        .map_err(|_| Fault::Changed)?;
                    if current.st_nlink != 1 || bytes != *text {
                        return Err(Fault::Changed);
                    }
                }
                // Repeat the full apply preflight against the original, never
                // the replacement, including ancestor permissions and links.
                Source::Proposed(change) => change.verify(project).map_err(|_| Fault::Changed)?,
            }
        }
        Ok(())
    }

    pub(crate) fn materialize(&self, directory: &Path) -> Result<(), Fault> {
        let root = open_local_dir(directory.to_str().ok_or(Fault::InvalidPath)?)?;
        Project::verify_root(&self.dir, &self.root)?;
        if directory.starts_with(&self.root) || Path::new(&Project::link(&root)?) != directory {
            return Err(Fault::Denied);
        }
        let mut entries = Dir::new(open_directory(&root, ".")?).map_err(fault)?;
        while let Some(entry) = entries.read() {
            if !matches!(entry.map_err(fault)?.file_name().to_bytes(), b"." | b"..") {
                return Err(Fault::Denied);
            }
        }

        for (index, file) in self.files.iter().enumerate() {
            let mut parent = None;
            let path = file.path();
            let mut tail = path;
            while let Some((name, rest)) = tail.split_once('/') {
                let base = parent.as_ref().unwrap_or(&root);
                // Only reuse a directory created for an earlier selected file.
                let prefix = &path[..path.len() - rest.len()];
                if !self.files[..index]
                    .iter()
                    .any(|f| f.path().starts_with(prefix))
                {
                    fs::mkdirat(base, name, Mode::RWXU).map_err(|_| Fault::Storage)?;
                }
                parent = Some(open_directory(base, name)?);
                tail = rest;
            }
            // Resolve the whole name again beneath the pinned workspace, never
            // opening an existing file even if a component was swapped out.
            let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW;
            let fd = fs::openat2(
                &root,
                path,
                flags | OFlags::CLOEXEC,
                Mode::RUSR | Mode::WUSR,
                RESOLVE,
            )
            .map_err(|_| Fault::Storage)?;
            File::from(fd)
                .write_all(file.text().as_bytes())
                .map_err(|_| Fault::Storage)?;
        }
        if Path::new(&Project::link(&root)?) != directory {
            return Err(Fault::Changed);
        }
        Ok(())
    }
}

const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_XDEV);

fn open_directory(parent: &OwnedFd, name: &str) -> Result<OwnedFd, Fault> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let fd = fs::openat2(parent, name, flags, Mode::empty(), RESOLVE).map_err(fault)?;
    let version = fs::fstat(&fd).map_err(fault)?;
    if version.st_uid != rustix::process::geteuid().as_raw() || version.st_mode & 0o7777 != 0o700 {
        return Err(Fault::Denied);
    }
    Ok(fd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    use tempfile::TempDir;

    fn private_dir() -> TempDir {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn copies_only_captured_bytes_and_rejects_later_changes() {
        let src = private_dir();
        let dest = private_dir();
        let nested = src.path().join("src/lib");
        fs::create_dir_all(&nested).unwrap();
        let file = nested.join("a");
        let text = "café\r\n";
        fs::write(&file, text).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(nested.join("b"), "").unwrap();
        fs::write(nested.join("other"), "unselected").unwrap();
        let project = Project::open(src.path().to_str().unwrap()).unwrap();
        let selection =
            Selection::capture(&project, vec!["src/lib/a".into(), "src/lib/b".into()]).unwrap();
        selection.verify(&project).unwrap();
        fs::write(&file, "changed").unwrap();
        assert_eq!(selection.verify(&project), Err(Fault::Changed));
        assert_eq!(
            serde_json::to_value(selection.manifest()).unwrap(),
            serde_json::json!([
                {"path":"src/lib/a", "bytes":7, "sha256":review_digest(text.as_bytes())},
                {"path":"src/lib/b", "bytes":0, "sha256":review_digest(b"")}
            ])
        );
        selection.materialize(dest.path()).unwrap();
        let out = dest.path().join("src/lib");
        assert_eq!(fs::read(out.join("a")).unwrap(), text.as_bytes());
        assert!(fs::read(out.join("b")).unwrap().is_empty());
        assert!(!out.join("other").exists());
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&out), 0o700);
        assert_eq!(mode(&out.join("a")), 0o600);
        assert_eq!(fs::read(&file).unwrap(), b"changed");
        assert_eq!(mode(&file), 0o755);
    }

    #[test]
    fn refuses_private_paths_aliases_and_escapes() {
        let src = private_dir();
        let root = src.path();
        for name in ["a", ".env", "Design.md", "data.PDF", "other"] {
            fs::write(root.join(name), "test").unwrap();
        }
        fs::hard_link(root.join("other"), root.join("alias")).unwrap();
        symlink("a", root.join("link")).unwrap();
        symlink(".", root.join("sub")).unwrap();
        let project = Project::open(root.to_str().unwrap()).unwrap();
        let rejected = [
            ".env",
            "Design.md",
            "data.PDF",
            "alias",
            "link",
            "sub/a",
            "../a",
        ];
        for name in rejected {
            assert!(
                Selection::capture(&project, vec![name.into()]).is_err(),
                "{name}"
            );
        }
        assert!(Selection::capture(&project, vec!["a".into(), "a".into()]).is_err());
    }

    #[test]
    fn refuses_destination_links_and_project_subdirectories() {
        let src = private_dir();
        let dest = private_dir();
        let outside = private_dir();
        fs::create_dir(src.path().join("sub")).unwrap();
        fs::write(src.path().join("sub/file"), "selected").unwrap();
        let project = Project::open(src.path().to_str().unwrap()).unwrap();
        let selection = Selection::capture(&project, vec!["sub/file".into()]).unwrap();
        let inside = tempfile::tempdir_in(src.path()).unwrap();
        fs::set_permissions(inside.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(selection.materialize(inside.path()).is_err());
        symlink(outside.path(), dest.path().join("sub")).unwrap();
        assert!(selection.materialize(&dest.path().join("sub")).is_err());
        assert!(selection.materialize(dest.path()).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn bounds_aggregate_utf8_bytes() {
        let src = private_dir();
        fs::write(src.path().join("a"), "\n".repeat(MAX_TEXT - 1)).unwrap();
        fs::write(src.path().join("b"), "é").unwrap();
        let project = Project::open(src.path().to_str().unwrap()).unwrap();
        assert!(matches!(
            Selection::capture(&project, vec!["a".into(), "b".into()]),
            Err(Fault::TooLarge)
        ));
    }
}
