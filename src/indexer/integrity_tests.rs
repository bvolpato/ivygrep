use std::ffi::OsString;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use serial_test::serial;
use tempfile::tempdir;

use crate::embedding::HashEmbeddingModel;
use crate::search::{SearchContext, SearchOptions, literal_search};

use super::*;

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn commit_fixture(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "core.autocrlf", "false"]);
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    );
}

fn chunk_count(workspace: &Workspace, path: &str) -> i64 {
    open_sqlite(&workspace.sqlite_path())
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE file_path = ?1",
            [path],
            |row| row.get(0),
        )
        .unwrap()
}

fn assert_transient_source_does_not_poison_clean_checkout_reuse(tracked: bool) {
    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").unwrap();
    let changed_path = root.path().join("transient.rs");
    if tracked {
        fs::write(&changed_path, "pub fn original() {}\n").unwrap();
    }
    commit_fixture(root.path());
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    let mutation = git_state::test_support::transient_source(
        &workspace.root,
        &workspace.root.join("transient.rs"),
        Some(b"pub fn transient_indexed_but_not_current_marker() {}\n"),
    );

    // Both Git checks see the same clean checkout, but indexing reads a
    // transient source between them. A clean marker would suppress repair.
    index_workspace_for_watcher(&workspace, &model).unwrap();
    drop(mutation);
    assert_eq!(chunk_count(&workspace, "transient.rs"), 1);
    assert!(CleanGitCheckout::capture(&workspace.root).is_some());
    assert!(
        !indexed_git_state_path(&workspace).exists(),
        "a transient indexed source was certified as current: tracked={tracked}"
    );

    let repaired = index_workspace_for_watcher(&workspace, &model).unwrap();
    if tracked {
        assert_eq!((repaired.indexed_files, repaired.deleted_files), (1, 0));
        assert_eq!(chunk_count(&workspace, "transient.rs"), 1);
        assert_eq!(
            literal_search(&workspace, "original", &SearchOptions::default())
                .unwrap()
                .len(),
            1
        );
    } else {
        assert_eq!((repaired.indexed_files, repaired.deleted_files), (0, 1));
        assert_eq!(chunk_count(&workspace, "transient.rs"), 0);
    }
    assert!(
        literal_search(
            &workspace,
            "transient_indexed_but_not_current_marker",
            &SearchOptions::default()
        )
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        MerkleSnapshot::load(&workspace.merkle_snapshot_path()).unwrap(),
        MerkleSnapshot::build(&workspace.root, false).unwrap()
    );
    assert!(indexed_git_state_path(&workspace).exists());
}

#[test]
#[serial]
fn deleted_transient_source_does_not_poison_clean_checkout_reuse() {
    assert_transient_source_does_not_poison_clean_checkout_reuse(false);
}

#[test]
#[serial]
fn restored_transient_source_does_not_poison_clean_checkout_reuse() {
    assert_transient_source_does_not_poison_clean_checkout_reuse(true);
}

#[test]
#[serial]
fn tracked_source_missing_during_the_walk_does_not_poison_clean_checkout_reuse() {
    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    fs::write(root.path().join(".gitignore"), "ignored.rs\n").unwrap();
    fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").unwrap();
    fs::write(root.path().join("ignored.rs"), "pub fn ignored() {}\n").unwrap();
    fs::write(root.path().join("back.rs"), "pub fn back() {}\n").unwrap();
    git(root.path(), &["init", "-q"]);
    git(root.path(), &["add", "-f", "ignored.rs"]);
    commit_fixture(root.path());
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    let removal = git_state::test_support::transient_source(
        &workspace.root,
        &workspace.root.join("back.rs"),
        None,
    );
    index_workspace_for_watcher(&workspace, &model).unwrap();
    drop(removal);
    assert_eq!(chunk_count(&workspace, "back.rs"), 0);
    assert!(CleanGitCheckout::capture(&workspace.root).is_some());

    let repaired = index_workspace_for_watcher(&workspace, &model).unwrap();
    assert_eq!((repaired.indexed_files, repaired.deleted_files), (1, 0));
    assert_eq!(chunk_count(&workspace, "back.rs"), 1);
    // A tracked file that the walker ignores does not prevent reuse.
    assert_eq!(chunk_count(&workspace, "ignored.rs"), 0);
    assert!(indexed_git_state_path(&workspace).exists());
}

#[cfg(unix)]
#[test]
#[serial]
fn unreadable_file_keeps_its_chunks_until_it_is_readable_again() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    let locked = root.path().join("locked.rs");
    fs::write(root.path().join("kept.rs"), "pub fn kept_before() {}\n").unwrap();
    fs::write(&locked, "pub fn locked_before() {}\n").unwrap();
    // With an old modification time and without the change time, Git reports a
    // clean checkout after a permission change. It does not read the file.
    fs::File::open(&locked)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    commit_fixture(root.path());
    git(root.path(), &["config", "core.trustctime", "false"]);
    let allow = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
    allow(0o000);
    if fs::read(&locked).is_ok() {
        return; // Privileged users can bypass Unix permission bits.
    }
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    let update = || {
        let summary = index_workspace(&workspace, &model).unwrap();
        assert!(workspace.quick_index_health().is_queryable());
        (summary.indexed_files, summary.warning)
    };
    // Literal search cannot verify a line of an unreadable file.
    let found = |name| {
        crate::symbols::search_symbols(
            &workspace,
            name,
            crate::symbols::SymbolSearchMode::Definitions,
            None,
            None,
        )
        .unwrap()
        .len()
    };

    // A first index holds every other file and does not certify the checkout.
    let (_, warning) = update();
    assert!(warning.unwrap().contains("locked.rs"));
    assert_eq!((found("kept_before"), found("locked_before")), (1, 0));
    assert!(CleanGitCheckout::capture(&workspace.root).is_some());
    assert!(!indexed_git_state_path(&workspace).exists());
    allow(0o644);
    assert_eq!(update(), (1, None));
    assert_eq!(found("locked_before"), 1);
    assert!(indexed_git_state_path(&workspace).exists());

    // An update keeps the old chunks and applies the other changes.
    fs::write(root.path().join("kept.rs"), "pub fn kept_after() {}\n").unwrap();
    fs::write(&locked, "pub fn locked_after() {}\n").unwrap();
    allow(0o000);
    let (_, warning) = update();
    assert!(warning.unwrap().contains("locked.rs"));
    assert_eq!((found("kept_after"), found("locked_before")), (1, 1));

    // It is not an update of every later run.
    let generation = || workspace.read_metadata().unwrap().unwrap().index_generation;
    let before = generation();
    let (_, warning) = update();
    assert!(warning.unwrap().contains("locked.rs"));
    assert_eq!(generation(), before);

    allow(0o644);
    assert_eq!(update(), (1, None));
    assert_eq!((found("locked_after"), found("locked_before")), (1, 0));
}

/// A walk without the rules of an ignore file lists the files that they hide.
#[cfg(unix)]
#[test]
#[serial]
fn unreadable_ignore_file_fails_the_run_and_keeps_the_index() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    let rules = root.path().join(".gitignore");
    fs::write(&rules, "hidden.rs\n").unwrap();
    fs::write(root.path().join("hidden.rs"), "pub fn hidden() {}\n").unwrap();
    fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").unwrap();
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    index_workspace(&workspace, &model).unwrap();
    let snapshot = fs::read(workspace.merkle_snapshot_path()).unwrap();

    fs::set_permissions(&rules, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&rules).is_ok() {
        return; // Privileged users can bypass Unix permission bits.
    }
    for path in [None, Some(".gitignore"), Some("hidden.rs")] {
        let result = match path {
            None => index_workspace(&workspace, &model),
            Some(path) => {
                index_workspace_paths_for_watcher(&workspace, &model, &[PathBuf::from(path)])
            }
        };
        let error = format!("{:#}", result.unwrap_err());
        assert!(error.contains(".gitignore"), "{error}");
        assert!(workspace.quick_index_health().is_queryable());
        assert_eq!(chunk_count(&workspace, "hidden.rs"), 0);
        assert_eq!(
            fs::read(workspace.merkle_snapshot_path()).unwrap(),
            snapshot
        );
    }

    fs::set_permissions(&rules, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(root.path().join("kept.rs"), "pub fn kept_after() {}\n").unwrap();
    index_workspace(&workspace, &model).unwrap();
    assert_eq!(chunk_count(&workspace, "hidden.rs"), 0);
    assert_eq!(chunk_count(&workspace, "kept.rs"), 1);
}

#[test]
#[serial]
fn failed_read_leaves_the_index_queryable() {
    use crate::merkle::test_support::{Stage, fail};

    // A large update commits before it reads its last files.
    for large in [false, true] {
        let home = tempdir().unwrap();
        unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
        let root = tempdir().unwrap();
        fs::write(root.path().join("a.rs"), "pub fn kept_before() {}\n").unwrap();
        fs::write(root.path().join("z.rs"), "pub fn broken_before() {}\n").unwrap();
        let workspace = Workspace::resolve(root.path()).unwrap();
        let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
        index_workspace(&workspace, &model).unwrap();

        fs::write(root.path().join("a.rs"), "pub fn kept_after() {}\n").unwrap();
        fs::write(root.path().join("z.rs"), "pub fn broken_after() {}\n").unwrap();
        if large {
            for file in 0..14 {
                let source = (0..2_000)
                    .map(|line| format!("pub fn large_{file}_{line}() {{}}\n"))
                    .collect::<String>();
                fs::write(root.path().join(format!("large_{file}.rs")), source).unwrap();
            }
        }
        let failure = fail(
            Stage::Index,
            &workspace.root.join("z.rs"),
            std::io::ErrorKind::InvalidData,
        );
        let snapshot = fs::read(workspace.merkle_snapshot_path()).unwrap();
        assert!(index_workspace(&workspace, &model).is_err());
        assert!(
            workspace.quick_index_health().is_queryable(),
            "large={large}"
        );
        assert_eq!(chunk_count(&workspace, "a.rs"), 1);
        assert_eq!(chunk_count(&workspace, "large_0.rs"), 0);
        assert_eq!(
            fs::read(workspace.merkle_snapshot_path()).unwrap(),
            snapshot
        );
        drop(failure);

        index_workspace(&workspace, &model).unwrap();
        for (query, expected) in [
            ("kept_before", 0),
            ("broken_before", 0),
            ("kept_after", 1),
            ("broken_after", 1),
        ] {
            let hits = literal_search(&workspace, query, &SearchOptions::default()).unwrap();
            assert_eq!(hits.len(), expected, "large={large} {query}");
        }
    }
}

#[test]
#[serial]
fn legacy_clean_checkout_marker_reconciles_deleted_sources_before_reuse() {
    for refresh_base in [false, true] {
        let home = tempdir().unwrap();
        unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
        let root = tempdir().unwrap();
        fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").unwrap();
        commit_fixture(root.path());
        let workspace = Workspace::resolve(root.path()).unwrap();
        let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
        fs::write(
            root.path().join("gone.rs"),
            "pub fn legacy_deleted_marker() {}\n",
        )
        .unwrap();
        index_workspace_for_watcher(&workspace, &model).unwrap();
        fs::remove_file(root.path().join("gone.rs")).unwrap();
        let checkout = CleanGitCheckout::capture(&workspace.root).unwrap();
        let legacy_state = checkout
            .state()
            .lines()
            .take(4)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(indexed_git_state_path(&workspace), legacy_state).unwrap();

        // The former base metadata refresh also trusted the poisoned marker,
        // skipping reconciliation or overwriting the only deletion evidence.
        if refresh_base {
            assert!(!refresh_clean_base_metadata(&workspace).unwrap());
        }
        let repaired = index_workspace_for_watcher(&workspace, &model).unwrap();
        assert_eq!(repaired.deleted_files, 1);
        assert_eq!(chunk_count(&workspace, "gone.rs"), 0);
        assert_eq!(
            MerkleSnapshot::load(&workspace.merkle_snapshot_path()).unwrap(),
            MerkleSnapshot::build(&workspace.root, false).unwrap()
        );
        assert!(
            literal_search(
                &workspace,
                "legacy_deleted_marker",
                &SearchOptions::default()
            )
            .unwrap()
            .is_empty()
        );
    }
}

#[test]
#[serial]
fn watcher_deletion_delta_is_applied_even_with_a_matching_clean_marker() {
    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").unwrap();
    commit_fixture(root.path());
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    index_workspace_for_watcher(&workspace, &model).unwrap();
    let marker = fs::read(indexed_git_state_path(&workspace)).unwrap();
    let probe_rel = PathBuf::from("probe.rs");
    let probe = workspace.root.join(&probe_rel);
    fs::write(&probe, "pub fn watcher_deleted_probe() {}\n").unwrap();
    index_workspace_paths_for_watcher(&workspace, &model, std::slice::from_ref(&probe_rel))
        .unwrap();
    fs::remove_file(&probe).unwrap();
    // Model a stale clean certification independently of its writer. Explicit
    // watcher events must be applied even if a reused marker says no change.
    fs::write(indexed_git_state_path(&workspace), marker).unwrap();
    let summary =
        index_workspace_paths_for_watcher(&workspace, &model, std::slice::from_ref(&probe_rel))
            .unwrap();
    assert_eq!(summary.deleted_files, 1);
    assert_eq!(chunk_count(&workspace, "probe.rs"), 0);
    assert!(
        !MerkleSnapshot::load(&workspace.merkle_snapshot_path())
            .unwrap()
            .files
            .contains_key("probe.rs")
    );
}

#[test]
#[serial]
fn file_deleted_before_its_read_does_not_fail_the_update() {
    use crate::merkle::test_support::{Stage, vanish};

    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    fs::write(root.path().join("kept.rs"), "pub fn kept_before() {}\n").unwrap();
    fs::write(root.path().join("gone.rs"), "pub fn gone_before() {}\n").unwrap();
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    index_workspace(&workspace, &model).unwrap();
    assert_eq!(chunk_count(&workspace, "gone.rs"), 1);

    // The scan lists both edited files. One vanishes before the indexer
    // reads it.
    fs::write(root.path().join("kept.rs"), "pub fn kept_after() {}\n").unwrap();
    fs::write(root.path().join("gone.rs"), "pub fn gone_after() {}\n").unwrap();
    let vanished = vanish(Stage::Index, &workspace.root.join("gone.rs"));
    index_workspace(&workspace, &model).unwrap();
    drop(vanished);
    assert_eq!(chunk_count(&workspace, "gone.rs"), 0);
    assert_eq!(
        literal_search(&workspace, "kept_after", &SearchOptions::default())
            .unwrap()
            .len(),
        1
    );

    // The next run handles the missing path as an ordinary deletion.
    fs::remove_file(root.path().join("gone.rs")).unwrap();
    let summary = index_workspace(&workspace, &model).unwrap();
    assert_eq!((summary.indexed_files, summary.deleted_files), (0, 1));
    assert_eq!(
        MerkleSnapshot::load(&workspace.merkle_snapshot_path()).unwrap(),
        MerkleSnapshot::build(&workspace.root, false).unwrap()
    );
}

#[test]
#[serial]
fn file_that_returns_after_it_vanished_is_indexed_by_the_next_run() {
    use crate::merkle::test_support::{Stage, vanish};

    // A clean Git checkout must not record the first run as current.
    for use_git in [false, true] {
        let home = tempdir().unwrap();
        unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
        let root = tempdir().unwrap();
        fs::write(root.path().join("kept.rs"), "pub fn kept() {}\n").unwrap();
        fs::write(root.path().join("back.rs"), "pub fn back() {}\n").unwrap();
        if use_git {
            git(root.path(), &["init", "-q"]);
            git(root.path(), &["config", "core.autocrlf", "false"]);
            git(root.path(), &["add", "."]);
            git(
                root.path(),
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            );
        }
        let workspace = Workspace::resolve(root.path()).unwrap();
        let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);

        let vanished = vanish(Stage::Index, &workspace.root.join("back.rs"));
        index_workspace(&workspace, &model).unwrap();
        drop(vanished);
        assert_eq!(chunk_count(&workspace, "back.rs"), 0, "git={use_git}");

        // The file is on disk again with the metadata that the scan recorded.
        let summary = index_workspace(&workspace, &model).unwrap();
        assert_eq!(summary.indexed_files, 1, "git={use_git}");
        assert_eq!(chunk_count(&workspace, "back.rs"), 1, "git={use_git}");
        assert_eq!(
            index_workspace(&workspace, &model).unwrap().indexed_files,
            0
        );
    }
}

/// The scan has the directory open, and Windows may not rename an open one.
#[cfg(unix)]
#[test]
#[serial]
fn file_that_was_swapped_during_a_run_is_indexed_by_the_next_run() {
    use crate::merkle::test_support::{Stage, once};

    // A clean Git checkout must not record the first run as current.
    for use_git in [false, true] {
        let home = tempdir().unwrap();
        unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
        let root = tempdir().unwrap();
        let hold = tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::write(
            root.path().join("dir/target.rs"),
            "pub fn original_marker() {}\n",
        )
        .unwrap();
        if use_git {
            git(root.path(), &["init", "-q"]);
            git(root.path(), &["config", "core.autocrlf", "false"]);
            git(root.path(), &["add", "."]);
            git(
                root.path(),
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-qm",
                    "fixture",
                ],
            );
        }
        let workspace = Workspace::resolve(root.path()).unwrap();
        let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);

        // Another directory takes the place of `dir` after the scan read the
        // metadata of the file, and before the indexer reads its content.
        let dir = workspace.root.join("dir");
        let held = hold.path().join("dir");
        let (swapped, away) = (dir.clone(), held.clone());
        once(Stage::Scan, &dir.join("target.rs"), move || {
            fs::rename(&swapped, &away).unwrap();
            fs::create_dir(&swapped).unwrap();
            fs::write(
                swapped.join("target.rs"),
                "pub fn impostor_replacement_marker() {}\n",
            )
            .unwrap();
        });
        index_workspace(&workspace, &model).unwrap();
        let hits = |query| {
            literal_search(&workspace, query, &SearchOptions::default())
                .unwrap()
                .len()
        };
        assert_eq!(hits("impostor_replacement_marker"), 1, "git={use_git}");

        // A directory rename keeps the metadata of the files in the directory,
        // so the original file has the metadata that the first run recorded.
        fs::remove_dir_all(&dir).unwrap();
        fs::rename(&held, &dir).unwrap();
        let summary = index_workspace(&workspace, &model).unwrap();
        assert_eq!(summary.indexed_files, 1, "git={use_git}");
        assert_eq!(hits("original_marker"), 1, "git={use_git}");
        assert_eq!(hits("impostor_replacement_marker"), 0, "git={use_git}");
        assert_eq!(
            index_workspace(&workspace, &model).unwrap().indexed_files,
            0,
            "git={use_git}"
        );
    }
}

#[test]
#[serial]
fn unchanged_sources_repair_invalid_stores_before_noop() {
    for (use_git, live_watcher) in [(false, false), (true, false), (false, true)] {
        for damage in ["hash", "tantivy", "empty_tantivy"] {
            let home = tempdir().unwrap();
            unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
            let root = tempdir().unwrap();
            fs::write(root.path().join("a.rs"), "pub fn retained_alpha() {}\n").unwrap();
            fs::write(root.path().join("b.rs"), "pub fn retained_beta() {}\n").unwrap();
            if use_git {
                git(root.path(), &["init", "-q"]);
                git(root.path(), &["config", "core.autocrlf", "false"]);
                git(root.path(), &["add", "."]);
                git(
                    root.path(),
                    &[
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "commit",
                        "-qm",
                        "fixture",
                    ],
                );
            }
            let workspace = Workspace::resolve(root.path()).unwrap();
            let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
            index_workspace(&workspace, &model).unwrap();
            if live_watcher {
                jobs::start_job(&workspace, JobKind::Watcher, "watching", 1).unwrap();
                assert!(workspace.is_watcher_alive());
            }
            let before = workspace.read_metadata().unwrap().unwrap();
            let snapshot = fs::read(workspace.merkle_snapshot_path()).unwrap();
            match damage {
                "hash" => fs::write(workspace.vector_path(), "invalid vector header").unwrap(),
                "tantivy" => fs::write(workspace.tantivy_dir().join("meta.json"), "{").unwrap(),
                _ => {
                    let (index, _) = open_tantivy_index(&workspace.tantivy_dir()).unwrap();
                    let mut writer = index
                        .writer_with_num_threads::<TantivyDocument>(1, 50_000_000)
                        .unwrap();
                    writer.delete_all_documents().unwrap();
                    writer.commit().unwrap();
                    writer.wait_merging_threads().unwrap();
                }
            }
            let recovered = index_workspace(&workspace, &model).unwrap();
            assert_eq!(
                recovered.indexed_files, 2,
                "{damage}, git={use_git}, watcher={live_watcher}"
            );
            assert_eq!(recovered.total_chunks, 2);
            assert!(workspace.index_health().is_queryable());
            assert_eq!(
                fs::read(workspace.merkle_snapshot_path()).unwrap(),
                snapshot
            );
            let after = workspace.read_metadata().unwrap().unwrap();
            assert_eq!(after.index_generation, before.index_generation + 1);
            for term in ["retained_alpha", "retained_beta"] {
                assert_eq!(
                    literal_search(&workspace, term, &SearchOptions::default())
                        .unwrap()
                        .len(),
                    1
                );
            }
            assert_eq!(
                index_workspace(&workspace, &model).unwrap().indexed_files,
                0
            );
            assert_eq!(
                workspace.read_metadata().unwrap().unwrap().index_generation,
                after.index_generation
            );
        }
    }
}

#[test]
#[serial]
fn invalid_optional_identity_does_not_disable_search_and_repairs_without_reindex() {
    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    fs::write(
        root.path().join("source.rs"),
        "pub fn optional_identity_marker() {}\n",
    )
    .unwrap();
    let workspace = Workspace::resolve(root.path()).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    index_workspace(&workspace, &model).unwrap();
    enhance_workspace_hash(&workspace, &model).unwrap();
    enhance_workspace_neural(&workspace, &model).unwrap();
    let primary = [
        workspace.sqlite_path(),
        workspace.tantivy_dir().join("meta.json"),
        workspace.vector_path(),
        workspace.merkle_snapshot_path(),
        workspace.metadata_path(),
    ]
    .map(|path| {
        let bytes = fs::read(&path).unwrap();
        (path, bytes)
    });
    fs::write(workspace.neural_model_path(), "{\n").unwrap();
    assert_eq!(
        literal_search(
            &workspace,
            "optional_identity_marker",
            &SearchOptions::default()
        )
        .unwrap()
        .len(),
        1
    );
    let hash = SearchContext::load(&workspace, Some(crate::EMBEDDING_DIMENSIONS), false).unwrap();
    assert!(hash.hash_vectors.is_some());
    assert!(SearchContext::load(&workspace, Some(crate::EMBEDDING_DIMENSIONS), true).is_err());
    drop(hash);
    let report = crate::doctor::inspect_workspace(&workspace);
    assert!(!report.healthy);
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.contains("neural model metadata"))
    );
    jobs::start_job(&workspace, JobKind::Enhancement, "neural", 1).unwrap();
    let error = crate::doctor::inspect_and_maybe_fix(&workspace, true, true).unwrap_err();
    assert!(error.to_string().contains("enhancement is active"));
    assert_eq!(fs::read(workspace.neural_model_path()).unwrap(), b"{\n");
    assert!(workspace.vector_neural_path().exists());
    jobs::finish_job(&workspace, JobKind::Enhancement, "completed", None).unwrap();
    let repaired = crate::doctor::inspect_and_maybe_fix(&workspace, true, true).unwrap();
    assert!(repaired.repaired && repaired.healthy, "{repaired:?}");
    assert!(!workspace.neural_model_path().exists());
    assert!(!workspace.vector_neural_path().exists());
    for (path, bytes) in primary {
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "primary artifact changed: {}",
            path.display()
        );
    }
    assert_eq!(
        literal_search(
            &workspace,
            "optional_identity_marker",
            &SearchOptions::default()
        )
        .unwrap()
        .len(),
        1
    );
}

#[test]
#[serial]
fn unchanged_overlay_repairs_own_and_inherited_primary_stores() {
    for corrupt_base in [false, true] {
        let home = tempdir().unwrap();
        unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
        let root = tempdir().unwrap();
        let (base_root, linked_root) = super::overlay_tests::linked_workspace(root.path());
        let base = Workspace::resolve(&base_root).unwrap();
        let linked = Workspace::resolve(&linked_root).unwrap();
        let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
        index_workspace(&base, &model).unwrap();
        index_workspace(&linked, &model).unwrap();
        let snapshot = fs::read(linked.merkle_snapshot_path()).unwrap();
        let base_generation = base.read_metadata().unwrap().unwrap().index_generation;
        let damaged = if corrupt_base {
            base.tantivy_dir()
        } else {
            linked.overlay_tantivy_dir()
        };
        fs::write(damaged.join("meta.json"), "{").unwrap();
        index_workspace(&linked, &model).unwrap();
        assert!(!linked.worktree_overlay_is_stale().unwrap());
        assert_eq!(fs::read(linked.merkle_snapshot_path()).unwrap(), snapshot);
        assert_eq!(
            base.read_metadata().unwrap().unwrap().index_generation,
            base_generation + u64::from(corrupt_base)
        );
        for term in [
            "old_overlay_marker",
            "shared_overlay_marker",
            "inherited_overlay_marker",
        ] {
            assert_eq!(
                literal_search(&linked, term, &SearchOptions::default())
                    .unwrap()
                    .len(),
                1
            );
        }
        assert_eq!(index_workspace(&linked, &model).unwrap().indexed_files, 0);
    }
}

#[test]
#[serial]
fn doctor_repairs_optional_base_identity_without_rebuilding_overlay() {
    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let root = tempdir().unwrap();
    let (base_root, linked_root) = super::overlay_tests::linked_workspace(root.path());
    let base = Workspace::resolve(&base_root).unwrap();
    let linked = Workspace::resolve(&linked_root).unwrap();
    let model = HashEmbeddingModel::new(crate::EMBEDDING_DIMENSIONS);
    index_workspace(&base, &model).unwrap();
    index_workspace(&linked, &model).unwrap();
    enhance_workspace_hash(&base, &model).unwrap();
    enhance_workspace_neural(&base, &model).unwrap();
    fs::write(base.neural_model_path(), "{\n").unwrap();
    let base_state = super::overlay_tests::stored_state(&base, false);
    let linked_state = super::overlay_tests::stored_state(&linked, true);
    assert!(SearchContext::load(&linked, Some(crate::EMBEDDING_DIMENSIONS), false).is_ok());
    let report = crate::doctor::inspect_and_maybe_fix(&linked, true, true).unwrap();
    assert!(report.repaired && report.healthy, "{report:?}");
    assert!(!base.neural_model_path().exists());
    assert!(!base.vector_neural_path().exists());
    assert_eq!(super::overlay_tests::stored_state(&base, false), base_state);
    assert_eq!(
        super::overlay_tests::stored_state(&linked, true),
        linked_state
    );
}

struct RestoreBatch(Option<OsString>);

impl Drop for RestoreBatch {
    fn drop(&mut self) {
        unsafe {
            if let Some(value) = &self.0 {
                std::env::set_var("IVYGREP_NEURAL_BATCH_SIZE", value);
            } else {
                std::env::remove_var("IVYGREP_NEURAL_BATCH_SIZE");
            }
        }
    }
}

struct InterruptedModel(AtomicUsize);

impl EmbeddingModel for InterruptedModel {
    fn dimensions(&self) -> usize {
        8
    }

    fn embed(&self, text: &str) -> Vec<f32> {
        let hash = xxhash_rust::xxh3::xxh3_64(text.as_bytes());
        (0..8)
            .map(|offset| ((hash.rotate_left(offset * 7) & 65535) + 1) as f32 / 65536.0)
            .collect()
    }

    fn embed_batch(&self, texts: &[&str]) -> Vec<Vec<f32>> {
        if self.0.fetch_add(1, Ordering::Relaxed) == 17 {
            return vec![vec![0.0; 8]; texts.len()];
        }
        texts.iter().map(|text| self.embed(text)).collect()
    }
}

fn assert_neural_checkpoint(batch_size: usize, expected: u64) {
    let home = tempdir().unwrap();
    unsafe { std::env::set_var("IVYGREP_HOME", home.path()) };
    let _batch = RestoreBatch(std::env::var_os("IVYGREP_NEURAL_BATCH_SIZE"));
    unsafe { std::env::set_var("IVYGREP_NEURAL_BATCH_SIZE", batch_size.to_string()) };
    let root = tempdir().unwrap();
    let workspace = Workspace::resolve(root.path()).unwrap();
    workspace.ensure_dirs().unwrap();
    let mut sqlite = open_sqlite(&workspace.sqlite_path()).unwrap();
    let tx = sqlite.transaction().unwrap();
    {
        let mut insert = tx.prepare(
            "INSERT INTO chunks (chunk_key, file_path, start_line, end_line, language, kind, text, vector_key, modified_unix, is_ignored) VALUES (?1, 'source.rs', ?1, ?1, 'rust', 'Function', ?2, ?1, 0, 0)"
        ).unwrap();
        for key in 1..=18_000_i64 {
            insert
                .execute(params![
                    key,
                    compress_text(&format!("neural checkpoint source {key}"))
                ])
                .unwrap();
        }
    }
    tx.commit().unwrap();
    drop(sqlite);
    let error =
        enhance_workspace_neural(&workspace, &InterruptedModel(AtomicUsize::new(0))).unwrap_err();
    assert!(error.to_string().contains("zero vector"), "{error:#}");
    assert_eq!(
        VectorStore::read_count(&workspace.vector_neural_path(), 8).unwrap_or(0),
        expected
    );
}

#[test]
#[serial]
fn neural_checkpoint_crosses_non_divisor_batch_boundary() {
    assert_neural_checkpoint(1000, 17_000);
}

#[test]
#[serial]
fn neural_checkpoint_preserves_divisor_batch_boundary() {
    assert_neural_checkpoint(1024, 16_384);
}
