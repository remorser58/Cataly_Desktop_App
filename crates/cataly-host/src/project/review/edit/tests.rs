use super::*;
use cataly_protocol::ApplyStatus;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
};
use tempfile::{Builder, TempDir};

fn test_root() -> TempDir {
    let root = Builder::new().tempdir_in("/tmp").unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    root
}

fn absolute(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn prepared(root: &Path, names: &[&str]) -> Project {
    let mut project = Project::open(root.to_str().unwrap()).unwrap();
    project
        .prepare_edit(
            names.iter().map(|name| (*name).to_owned()).collect(),
            "Replace the requested file contents.",
            1,
        )
        .unwrap();
    project
}

const ONE_EDIT: &str = r#"{"edits":[{"index":0,"text":"approved\r\ncafé"}]}"#;
const TWO_EDITS: &str =
    r#"{"edits":[{"index":0,"text":"approved\r\ncafé"},{"index":1,"text":"second edit"}]}"#;
const APPROVED_BYTES: &[u8] = "approved\r\ncafé".as_bytes();

fn assert_apply_blocked(proposal: &Proposal) {
    assert!(matches!(
        replace::apply(
            &proposal.project,
            &proposal.changes[0],
            ".cataly-test",
            &|| true
        ),
        ApplyStatus::Failed(_) | ApplyStatus::NotApplied
    ));
}

#[test]
fn applies_only_the_approved_bytes_and_preserves_mode() {
    let root = test_root();
    let first = root.path().join("first.txt");
    let second = root.path().join("second.txt");
    fs::write(&first, b"first\n").unwrap();
    fs::write(&second, b"second\n").unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o640)).unwrap();

    let proposal = prepared(root.path(), &["first.txt", "second.txt"])
        .stage(TWO_EDITS)
        .unwrap();
    proposal.check(&[0]).unwrap();
    assert!(matches!(
        replace::apply(
            &proposal.project,
            &proposal.changes[0],
            ".cataly-test",
            &|| true
        ),
        ApplyStatus::Applied
    ));

    assert_eq!(fs::read(&first).unwrap(), APPROVED_BYTES);
    assert_eq!(fs::metadata(&first).unwrap().mode() & 0o7777, 0o640);
    assert_eq!(fs::read(&second).unwrap(), b"second\n");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn edit_check_binds_the_preview_and_exact_ordered_subset() {
    let root = test_root();
    for name in ["z", "a", ".env"] {
        fs::write(root.path().join(name), "old").unwrap();
    }
    let mut proposal = prepared(root.path(), &["z", "a"]).stage(TWO_EDITS).unwrap();
    let digest = proposal.digest;
    let paths = ["z".into(), "a".into()];
    assert_eq!(
        proposal.check_selection(digest, &[0, 1], &paths).err(),
        Some(Fault::Denied)
    );
    proposal.preview("edit".into());
    assert_eq!(
        proposal.check_selection([0; 32], &[0, 1], &paths).err(),
        Some(Fault::Denied)
    );
    let invalid: &[(&[u32], &[&str])] = &[
        (&[], &[]),
        (&[0, 0], &["z", "z"]),
        (&[1, 0], &["a", "z"]),
        (&[0, 2], &["z", "a"]),
        (&[0, 1], &["a", "z"]),
        (&[0, 1], &["z"]),
        (&[0], &["z", "a"]),
        (&[0], &["a"]),
        (&[1], &[".env"]),
        (&[1], &["../a"]),
    ];
    for &(indices, names) in invalid {
        let names: Vec<_> = names.iter().map(|s| String::from(*s)).collect();
        assert!(
            proposal.check_selection(digest, indices, &names).is_err(),
            "{indices:?} {names:?}"
        );
    }
    let selection = proposal.check_selection(digest, &[0, 1], &paths).unwrap();
    assert_eq!(
        serde_json::to_value(selection.manifest()).unwrap(),
        serde_json::json!([
            {"path":"z", "bytes":APPROVED_BYTES.len(), "sha256":review_digest(APPROVED_BYTES)},
            {"path":"a", "bytes":11, "sha256":review_digest(b"second edit")}
        ])
    );
}

#[test]
fn draft_check_copies_only_selected_literal_replacements_outside_the_project() {
    let root = test_root();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    let nested = root.path().join("src");
    fs::create_dir(&nested).unwrap();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
    for name in ["a", "b", "c", "other"] {
        fs::write(nested.join(name), "original").unwrap();
    }
    let mut proposal = project
        .stage_drafts(
            vec!["src/a".into(), "src/b".into(), "src/c".into()],
            vec![ONE_EDIT.into(), "unselected".into(), "".into()],
        )
        .unwrap();
    proposal.preview("draft".into());
    fs::write(nested.join("b"), "external").unwrap();
    let paths = ["src/a".into(), "src/c".into()];
    let selection = proposal
        .check_selection(proposal.digest, &[0, 2], &paths)
        .unwrap();
    selection.verify(&project).unwrap();
    assert_eq!(selection.path_bytes(), "src/a".len() + "src/c".len());
    assert_eq!(
        serde_json::to_value(selection.manifest()).unwrap(),
        serde_json::json!([
            {"path":"src/a", "bytes":ONE_EDIT.len(), "sha256":review_digest(ONE_EDIT.as_bytes())},
            {"path":"src/c", "bytes":0, "sha256":review_digest(b"")}
        ])
    );
    let inside = Builder::new().tempdir_in(root.path()).unwrap();
    assert_eq!(selection.materialize(inside.path()), Err(Fault::Denied));
    let dest = test_root();
    let outside = test_root();
    symlink(outside.path(), dest.path().join("src")).unwrap();
    assert_eq!(selection.materialize(dest.path()), Err(Fault::Denied));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);

    let workspace = test_root();
    selection.materialize(workspace.path()).unwrap();
    let copy = workspace.path().join("src");
    assert_eq!(fs::read(copy.join("a")).unwrap(), ONE_EDIT.as_bytes());
    assert!(fs::read(copy.join("c")).unwrap().is_empty());
    assert_eq!(fs::read_dir(&copy).unwrap().count(), 2);
    fs::write(copy.join("a"), "tool output").unwrap();
    selection.verify(&project).unwrap();
    assert_eq!(fs::read(nested.join("a")).unwrap(), b"original");
    assert_eq!(fs::read(nested.join("b")).unwrap(), b"external");
    assert_eq!(fs::read(nested.join("c")).unwrap(), b"original");
}

#[test]
fn draft_is_literal_and_does_not_consume_the_prepared_review() {
    let root = test_root();
    let file = root.path().join("target");
    fs::write(&file, "before").unwrap();
    fs::write(root.path().join("reviewed"), "unrelated").unwrap();
    let project = prepared(root.path(), &["reviewed"]);
    let mut proposal = project
        .stage_drafts(vec!["target".into()], vec![ONE_EDIT.into()])
        .unwrap();
    let Reply::EditPreview {
        sha256,
        paths,
        text,
        ..
    } = proposal.preview("draft".into())
    else {
        panic!("expected a draft preview");
    };
    assert_eq!(paths, ["target"]);
    assert!(text.contains("-before\n"));
    assert_eq!(fs::read(&file).unwrap(), b"before");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    let review = project.stage(ONE_EDIT).unwrap();
    assert_eq!(review.changes[0].path, "reviewed");

    proposal.authorize(sha256, &[0]).unwrap();
    let applied = proposal.commit(&[0], "draft", || true).unwrap();
    assert_eq!(applied[0].status, ApplyStatus::Applied);
    assert_eq!(fs::read_to_string(file).unwrap(), ONE_EDIT);
    assert_eq!(
        fs::read(root.path().join("reviewed")).unwrap(),
        b"unrelated"
    );
}

#[test]
fn draft_set_applies_only_the_selected_destination_in_caller_order() {
    let root = test_root();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    let first = root.path().join("z");
    let second = root.path().join("a");
    fs::write(&first, "first").unwrap();
    fs::write(&second, "second").unwrap();
    let mut proposal = project
        .stage_drafts(
            vec!["z".into(), "a".into()],
            vec!["one".into(), TWO_EDITS.into()],
        )
        .unwrap();
    let Reply::EditPreview { paths, sha256, .. } = proposal.preview("set".into()) else {
        panic!("expected a draft set preview");
    };
    assert_eq!(paths, ["z", "a"]);
    proposal.authorize(sha256, &[1]).unwrap();
    let applied = proposal.commit(&[1], "set", || true).unwrap();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].path, "a");
    assert_eq!(applied[0].status, ApplyStatus::Applied);
    assert_eq!(fs::read(first).unwrap(), b"first");
    assert_eq!(fs::read_to_string(second).unwrap(), TWO_EDITS);
}

#[test]
fn changed_second_draft_target_blocks_commit_before_the_first_write() {
    let root = test_root();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    let first = root.path().join("a");
    let second = root.path().join("b");
    fs::write(&first, "first").unwrap();
    fs::write(&second, "second").unwrap();
    let mut proposal = project
        .stage_drafts(
            vec!["a".into(), "b".into()],
            vec!["one".into(), "two".into()],
        )
        .unwrap();
    proposal.preview("set".into());
    proposal.authorize(proposal.digest, &[0, 1]).unwrap();
    fs::write(&second, "external").unwrap();
    assert_eq!(
        proposal.commit(&[0, 1], "set", || true).err(),
        Some(Fault::Changed)
    );
    assert_eq!(fs::read(first).unwrap(), b"first");
    assert_eq!(fs::read(second).unwrap(), b"external");
}

#[test]
fn draft_set_rejects_invalid_counts_and_duplicate_destinations() {
    let root = test_root();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    fs::write(root.path().join("a"), "original").unwrap();
    let excess = MAX_DRAFT_FILES as usize + 1;
    for (paths, texts, fault) in [
        (0, 0, Fault::Capacity),
        (excess, excess, Fault::Capacity),
        (1, 2, Fault::Protocol),
        (2, 1, Fault::Protocol),
        (2, 2, Fault::Denied),
    ] {
        assert_eq!(
            project
                .stage_drafts(vec!["a".into(); paths], vec!["new".into(); texts])
                .err(),
            Some(fault)
        );
    }
    assert_eq!(fs::read(root.path().join("a")).unwrap(), b"original");
}

#[test]
fn draft_set_bounds_originals_and_replacements_separately_even_for_small_diffs() {
    let root = test_root();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    let first = root.path().join("a");
    let second = root.path().join("b");
    let before = ("x".repeat(1023) + "\n").repeat(MAX_TEXT / 2048);
    let after = before.replacen('x', "y", 1);
    fs::write(&first, &before).unwrap();
    fs::write(&second, &before).unwrap();
    let stage =
        |last| project.stage_drafts(vec!["a".into(), "b".into()], vec![after.clone(), last]);
    let mut proposal = stage(after.clone()).unwrap();
    let Reply::EditPreview { paths, .. } = proposal.preview("set".into()) else {
        panic!("expected a draft set preview");
    };
    assert_eq!(paths, ["a", "b"]);
    assert_eq!(stage(after.clone() + "!").err(), Some(Fault::TooLarge));
    fs::write(&second, before + "!").unwrap();
    assert_eq!(stage(after.clone()).err(), Some(Fault::TooLarge));
}

#[test]
fn draft_rejects_missing_private_linked_and_invalid_targets() {
    let root = test_root();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    for name in ["first", "target", ".env", "Design.MD", "notes.PdF"] {
        fs::write(root.path().join(name), "old").unwrap();
    }
    symlink("target", root.path().join("link")).unwrap();
    fs::hard_link(root.path().join(".env"), root.path().join("alias")).unwrap();
    for (name, fault) in [
        ("missing", Fault::Missing),
        ("../target", Fault::InvalidPath),
        ("/target", Fault::InvalidPath),
        (".env", Fault::Denied),
        ("Design.MD", Fault::Denied),
        ("notes.PdF", Fault::Denied),
        ("docs/reference/file", Fault::Denied),
        ("link", Fault::Denied),
        ("alias", Fault::Denied),
    ] {
        assert_eq!(
            project
                .stage_drafts(vec![name.into()], vec!["new".into()])
                .err(),
            Some(fault),
            "{name}"
        );
        assert_eq!(
            project
                .stage_drafts(
                    vec!["first".into(), name.into()],
                    vec!["one".into(), "two".into()],
                )
                .err(),
            Some(fault),
            "{name}"
        );
    }
    assert!(!root.path().join("missing").exists());
    assert_eq!(fs::read(root.path().join("first")).unwrap(), b"old");
    assert_eq!(fs::read(root.path().join("target")).unwrap(), b"old");
}

#[test]
fn draft_rejects_no_change_non_text_and_unbounded_diffs() {
    let root = test_root();
    let file = root.path().join("target");
    fs::write(&file, "before").unwrap();
    let project = Project::open(root.path().to_str().unwrap()).unwrap();
    for (text, fault) in [
        ("before".into(), Fault::Protocol),
        ("bad\0text".into(), Fault::NotText),
        ("x".repeat(4097), Fault::TooLarge),
        ("\n".repeat(8193), Fault::TooLarge),
        ("x".repeat(MAX_TEXT + 1), Fault::TooLarge),
    ] {
        assert_eq!(
            project
                .stage_drafts(vec!["target".into()], vec![text])
                .err(),
            Some(fault)
        );
    }
    assert_eq!(fs::read(file).unwrap(), b"before");
}

#[test]
fn draft_rejects_replaced_file_or_root_after_preview() {
    for swap_root in [false, true] {
        let dir = test_root();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let file = root.join("target");
        fs::write(&file, "before").unwrap();
        let project = Project::open(root.to_str().unwrap()).unwrap();
        let mut proposal = project
            .stage_drafts(vec!["target".into()], vec!["new".into()])
            .unwrap();
        proposal.preview("draft".into());
        let paths = ["target".into()];
        let selection = proposal
            .check_selection(proposal.digest, &[0], &paths)
            .unwrap();
        selection.verify(&project).unwrap();

        if swap_root {
            let old = dir.path().join("old");
            fs::rename(&root, &old).unwrap();
            let moved = Project::open(old.to_str().unwrap()).unwrap();
            assert_eq!(selection.verify(&moved), Err(Fault::Changed));
            fs::create_dir(&root).unwrap();
            fs::rename(dir.path().join("old/target"), &file).unwrap();
            assert_eq!(
                project
                    .stage_drafts(vec!["target".into()], vec!["new".into()])
                    .err(),
                Some(Fault::Changed)
            );
        } else {
            fs::write(root.join("other"), "before").unwrap();
            fs::rename(root.join("other"), &file).unwrap();
        }
        assert_eq!(selection.verify(&project), Err(Fault::Changed));
        assert_eq!(
            proposal.authorize(proposal.digest, &[0]),
            Err(Fault::Changed)
        );
        assert_eq!(
            proposal.commit(&[0], "draft", || true).err(),
            Some(Fault::Changed)
        );
        assert_eq!(fs::read(file).unwrap(), b"before");
    }
}

#[test]
fn preserves_an_existing_apply_name() {
    let root = test_root();
    let file = root.path().join("first.txt");
    let collision = root.path().join(".cataly-test");
    fs::write(&file, b"before").unwrap();
    fs::write(&collision, b"keep this").unwrap();
    let existing = fs::File::open(&collision).unwrap();
    let proposal = prepared(root.path(), &["first.txt"])
        .stage(ONE_EDIT)
        .unwrap();
    proposal.check(&[0]).unwrap();

    assert_apply_blocked(&proposal);

    assert_eq!(fs::read(&file).unwrap(), b"before");
    assert_eq!(fs::read(&collision).unwrap(), b"keep this");
    assert_eq!(
        fs::metadata(&collision).unwrap().ino(),
        existing.metadata().unwrap().ino()
    );
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn refuses_files_changed_after_staging() {
    #[derive(Debug)]
    enum ChangeAfterStage {
        Replacement,
        Modification,
        Symlink,
        Hardlink,
    }
    use ChangeAfterStage::*;

    for change in [Replacement, Modification, Symlink, Hardlink] {
        let root = test_root();
        let file = root.path().join("first.txt");
        let other = root.path().join("other.txt");
        fs::write(&file, b"before").unwrap();
        let mut proposal = prepared(root.path(), &["first.txt"])
            .stage(ONE_EDIT)
            .unwrap();
        proposal.preview("edit".into());
        let paths = ["first.txt".into()];
        let selection = proposal
            .check_selection(proposal.digest, &[0], &paths)
            .unwrap();
        selection.verify(&proposal.project).unwrap();

        match change {
            Replacement => {
                fs::write(&other, b"before").unwrap();
                fs::rename(&other, &file).unwrap();
            }
            Modification => fs::write(&file, b"racing").unwrap(),
            Symlink => {
                fs::rename(&file, &other).unwrap();
                symlink(&other, &file).unwrap();
            }
            Hardlink => fs::hard_link(&file, &other).unwrap(),
        }
        let expected = if matches!(change, Modification) {
            b"racing"
        } else {
            b"before"
        };
        let metadata = fs::symlink_metadata(&file).unwrap();

        assert_eq!(selection.verify(&proposal.project), Err(Fault::Changed));
        assert!(
            proposal
                .check_selection(proposal.digest, &[0], &paths)
                .is_err(),
            "{change:?}"
        );
        assert_apply_blocked(&proposal);

        let after = fs::symlink_metadata(&file).unwrap();
        assert_eq!(after.ino(), metadata.ino(), "{change:?}");
        assert_eq!(after.file_type(), metadata.file_type(), "{change:?}");
        assert_eq!(after.nlink(), metadata.nlink(), "{change:?}");
        assert_eq!(fs::read(&file).unwrap(), expected, "{change:?}");
        if matches!(change, Symlink | Hardlink) {
            assert_eq!(fs::read(&other).unwrap(), b"before", "{change:?}");
        }
    }
}

#[test]
fn preflight_rejects_a_stale_selected_file_and_allows_a_fresh_subset() {
    let root = test_root();
    let first = root.path().join("first.txt");
    let second = root.path().join("second.txt");
    fs::write(&first, b"first").unwrap();
    fs::write(&second, b"second").unwrap();
    let proposal = prepared(root.path(), &["first.txt", "second.txt"])
        .stage(TWO_EDITS)
        .unwrap();
    fs::write(&second, b"stale!").unwrap();

    assert!(proposal.check(&[0, 1]).is_err());
    assert_eq!(fs::read(&first).unwrap(), b"first");
    assert_eq!(fs::read(&second).unwrap(), b"stale!");

    proposal.check(&[0]).unwrap();
    assert!(matches!(
        replace::apply(
            &proposal.project,
            &proposal.changes[0],
            ".cataly-test",
            &|| true
        ),
        ApplyStatus::Applied
    ));
    assert_eq!(fs::read(&first).unwrap(), APPROVED_BYTES);
    assert_eq!(fs::read(&second).unwrap(), b"stale!");
}

#[test]
fn rejects_invalid_answers_and_injected_paths() {
    let root = test_root();
    let file = root.path().join("first.txt");
    fs::write(&file, b"before").unwrap();

    for (case, answer) in [
        ("missing edits", "{}"),
        ("missing index", r#"{"edits":[{"text":"new"}]}"#),
        ("missing text", r#"{"edits":[{"index":0}]}"#),
        ("unknown index", r#"{"edits":[{"index":1,"text":"new"}]}"#),
        (
            "duplicate index",
            r#"{"edits":[{"index":0,"text":"new"},{"index":0,"text":"other"}]}"#,
        ),
        (
            "injected path",
            r#"{"edits":[{"index":0,"text":"new","path":"../outside.txt"}]}"#,
        ),
        ("empty edits", r#"{"edits":[]}"#),
        ("unchanged", r#"{"edits":[{"index":0,"text":"before"}]}"#),
        ("NUL", r#"{"edits":[{"index":0,"text":"new\u0000text"}]}"#),
    ] {
        assert!(
            prepared(root.path(), &["first.txt"]).stage(answer).is_err(),
            "{case}"
        );
    }

    let oversized = serde_json::json!({
        "edits": [{"index": 0, "text": "x".repeat(MAX_TEXT + 1)}]
    });
    assert!(
        prepared(root.path(), &["first.txt"])
            .stage(&oversized.to_string())
            .is_err()
    );

    let reopened = Project::open(root.path().to_str().unwrap()).unwrap();
    assert!(reopened.stage(ONE_EDIT).is_err());

    let outside = test_root();
    let sentinel = outside.path().join("outside.txt");
    fs::write(&sentinel, b"outside").unwrap();
    let traversal = Path::new("..")
        .join(outside.path().file_name().unwrap())
        .join("outside.txt");
    let mut project = Project::open(root.path().to_str().unwrap()).unwrap();
    assert!(
        project
            .prepare_edit(vec![absolute(&traversal)], "Edit the file.", 2)
            .is_err()
    );
    assert_eq!(fs::read(&sentinel).unwrap(), b"outside");
    assert_eq!(fs::read(&file).unwrap(), b"before");
}

#[test]
fn collision_stops_the_batch_and_preserves_per_file_evidence() {
    let root = test_root();
    for file in ["a", "b", "c"] {
        fs::write(root.path().join(file), "old").unwrap();
    }
    let edits = r#"{"edits":[{"index":0,"text":"first"},{"index":1,"text":"second"},{"index":2,"text":"last"}]}"#;
    let mut proposal = prepared(root.path(), &["a", "b", "c"])
        .stage(edits)
        .unwrap();
    let digest = proposal.digest;
    assert!(proposal.authorize(digest, &[0]).is_err());
    proposal.preview("session".into());
    assert!(proposal.authorize([0; 32], &[0]).is_err());
    proposal.authorize(digest, &[0, 1, 2]).unwrap();
    fs::write(root.path().join(".cataly-test-1"), "keep").unwrap();
    let files = proposal.commit(&[0, 1, 2], "test", || true).unwrap();
    assert_eq!(files[0].status, ApplyStatus::Applied);
    assert!(matches!(files[1].status, ApplyStatus::Failed(_)));
    assert_eq!(files[2].status, ApplyStatus::NotApplied);
    for (path, content) in [
        ("a", "first"),
        ("b", "old"),
        ("c", "old"),
        (".cataly-test-1", "keep"),
    ] {
        assert_eq!(fs::read_to_string(root.path().join(path)).unwrap(), content);
    }
}

#[test]
fn revocation_or_edit_during_staging_never_installs_the_staged_file() {
    for race in [false, true] {
        let root = test_root();
        let file = root.path().join("one");
        fs::write(&file, "old").unwrap();
        let proposal = prepared(root.path(), &["one"]).stage(ONE_EDIT).unwrap();
        let files = proposal
            .commit(&[0], "gate", || {
                if !root.path().join(".cataly-gate-0").exists() {
                    return true;
                }
                if race {
                    fs::write(&file, "external").unwrap();
                }
                race
            })
            .unwrap();
        assert_eq!(
            files[0].status,
            ApplyStatus::Failed(if race { Fault::Changed } else { Fault::Denied })
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            if race { "external" } else { "old" }
        );
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}

#[test]
fn refuses_a_shared_ancestor_even_if_the_leaf_directory_is_private() {
    let root = test_root();
    let nested = root.path().join("shared/inner");
    fs::create_dir_all(&nested).unwrap();
    fs::set_permissions(
        root.path().join("shared"),
        fs::Permissions::from_mode(0o770),
    )
    .unwrap();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(nested.join("file"), "before").unwrap();
    let mut proposal = prepared(root.path(), &["shared/inner/file"])
        .stage(ONE_EDIT)
        .unwrap();
    proposal.preview("edit".into());
    let paths = ["shared/inner/file".into()];
    assert_eq!(
        proposal
            .check_selection(proposal.digest, &[0], &paths)
            .err(),
        Some(Fault::Denied)
    );
    fs::set_permissions(
        root.path().join("shared"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let selection = proposal
        .check_selection(proposal.digest, &[0], &paths)
        .unwrap();
    selection.verify(&proposal.project).unwrap();
    let shared = root.path().join("shared");
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o770)).unwrap();
    assert_eq!(selection.verify(&proposal.project), Err(Fault::Changed));
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o700)).unwrap();
    let result = proposal.commit(&[0], "nested", || true).unwrap();
    assert_eq!(result[0].status, ApplyStatus::Applied);
    assert_eq!(fs::read(nested.join("file")).unwrap(), APPROVED_BYTES);
}

#[test]
fn prepare_denies_private_files() {
    let root = test_root();
    let private = root.path().join(".env");
    fs::write(&private, b"TOKEN=test-fixture\n").unwrap();
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();

    let mut project = Project::open(root.path().to_str().unwrap()).unwrap();
    assert!(
        project
            .prepare_edit(vec![".env".into()], "Edit the file.", 3)
            .is_err()
    );
}
