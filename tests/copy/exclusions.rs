//! Run both senders against the same input and check the published tree.
//! These use the embedded guest and ordinary CLI dispatch, including on Modal.
use super::*;
use std::collections::BTreeSet;

fn files(root: &Path, paths: &[&str]) {
    for name in paths {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, name.as_bytes()).unwrap();
    }
}

/// Count every file and every empty directory, including directories left
/// empty by a rule matching only descendants.
#[track_caller]
fn assert_tree(root: &Path, expected: &[&str]) {
    let mut actual = BTreeSet::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let mut empty = true;
        for item in fs::read_dir(&dir).unwrap() {
            let item = item.unwrap();
            empty = false;
            let kind = item.file_type().unwrap();
            if kind.is_dir() {
                pending.push(item.path());
            } else {
                assert!(kind.is_file(), "{:?}", item.path());
                actual.insert(
                    item.path()
                        .strip_prefix(root)
                        .unwrap()
                        .display()
                        .to_string(),
                );
            }
        }
        if empty && dir != root {
            actual.insert(format!("{}/", dir.strip_prefix(root).unwrap().display()));
        }
    }
    assert_eq!(
        actual,
        expected.iter().map(|name| name.to_string()).collect(),
        "{root:?}"
    );
}

fn assert_no_staging(f: &Fixture) {
    for path in [f.host(""), f.guest("")] {
        for item in fs::read_dir(path).unwrap() {
            assert!(
                !item
                    .unwrap()
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".aw-cp-")
            );
        }
    }
}

#[test]
fn explicit_rules_select_identical_trees_in_both_directions_and_encodings() {
    const KEEP: &[&str] = &[
        ".hidden",
        ".UPPER.LOG",
        "sub/debug/keep",
        "sub/target",
        "sub/result",
        "sub/src/tmp",
        "rebuild/cache",
        "q工",
        "ra",
        "filea",
        "fileb",
        "brackets[ab]",
        "space",
        "hash",
        "src/a/keep",
        "src/keep",
        "sub/build/keep",
        "build/keep",
        "last/keep",
        "single/ppppppppppppp",
    ];
    const OMIT: &[&str] = &[
        ".git",
        "sub/.git/config",
        "debug/tmp",
        "target/release/pkg",
        "last/target/a",
        ".log",
        ".hidden.log",
        "sub/compile.log",
        "build/cache",
        "sub/build/cache",
        "src/tmp",
        "src/a/tmp",
        "src/a/b/tmp",
        "cache/item",
        "cache/lower/item",
        "result/file",
        "qa",
        "r工",
        "file{a,b}",
        "-name",
        "#literal",
        ";literal",
        "space ",
        "hash # literal",
        "temp.tmp",
        "last/test.tmp",
        "ppppppppppppp/private",
    ];
    let mut expected = KEEP.to_vec();
    expected.extend(["cache/", "src/a/b/"]);
    for engine in ["docker", "modal"] {
        let f = Fixture::new(engine);
        for root in [f.host("tree"), f.guest("tree")] {
            files(&root, KEEP);
            files(&root, OMIT);
        }
        fs::write(
            f.host("rules"),
            "# private comment\r\n; private comment\r\n\r\n.git\r\n*.tmp\r\n",
        )
        .unwrap();
        let absolute = f.host("second.rules");
        fs::write(&absolute, "\u{feff}space \nhash # literal").unwrap();
        // Thirteen stars in the name plus the terminal shorthand are the
        // sixteen-star boundary. Keep a file with the matching name.
        let boundary = format!("{}/***", "p*".repeat(13));
        let patterns = [
            "*.log",
            "/debug/",
            "target/",
            "build/cache",
            "/src/**/tmp",
            "cache/**",
            "result/***",
            "q?",
            "r???",
            "file{a,b}",
            "#literal",
            ";literal",
            &boundary,
        ];
        let mut args = vec![
            "cp",
            "--exclude=-name",
            "--exclude-from=rules",
            "--exclude-from",
            absolute.to_str().unwrap(),
        ];
        for pattern in patterns {
            args.extend(["--exclude", pattern]);
        }
        if engine == "modal" {
            f.cli(&["up", "box", "--session-id", "job"]).success();
            args.extend(["--session-id", "job"]);
        }
        for mode in ["raw", "gzip"] {
            if mode == "gzip" {
                args.push("--compress");
            }
            for parent in [f.guest(mode), f.host(mode)] {
                fs::create_dir(parent).unwrap();
            }
            let destination = format!("{mode}/");
            let remote = f.remote(&destination);
            let source = f.remote("tree/");
            for (src, dst, result) in [
                ("./tree/", remote.as_str(), f.guest(mode)),
                (source.as_str(), destination.as_str(), f.host(mode)),
            ] {
                let mut command = f.command(&args);
                command.args([src, dst]);
                f.check(command).success().stdout("");
                assert_tree(&result.join("tree"), &expected);
                assert_eq!(fs::read(result.join("tree/q工")).unwrap(), "q工".as_bytes());
            }
        }
        let guests = f.events("guest");
        assert_eq!(guests.len(), 4);
        for (index, event) in guests.iter().enumerate() {
            assert_eq!(event["encoding"], if index < 2 { "none" } else { "gzip" });
            assert_eq!(
                event["operation"],
                if index % 2 == 0 {
                    "receive"
                } else {
                    "send-filtered"
                }
            );
            if engine == "modal" && index % 2 == 1 {
                // Only active rules and the four-byte length enter the pipe.
                let mut active = patterns.to_vec();
                active.extend(["-name", ".git", "*.tmp", "space ", "hash # literal"]);
                assert_eq!(event["stdin_bytes"], 4 + active.join("\n").len());
            }
        }
        if engine == "modal" {
            assert_eq!(f.events("exec").len(), 4);
            f.cli(&["stop", "box", "--session-id", "job"]).success();
        }
        assert_no_staging(&f);
    }
}

#[test]
fn empty_rules_are_directory_filters_and_fully_pruned_roots_still_copy() {
    let f = Fixture::new("docker");
    files(&f.host(""), &["file", "tree/.hidden", "tree/nested/item"]);
    files(&f.guest(""), &["file", "tree/.hidden", "tree/nested/item"]);
    fs::write(f.host("comments"), "# nothing\r\n; ignored").unwrap();
    fs::write(f.host("empty"), []).unwrap();
    let remote = f.remote("tree");
    for flags in [
        ["--exclude", "none"],
        ["--exclude-from", "comments"],
        ["--exclude-from", "empty"],
    ] {
        f.cli(&["cp", flags[0], flags[1], "file", &f.remote("new")])
            .failure();
    }
    f.cli(&["cp", "--gitignore", "file", &f.remote("new")])
        .failure();
    f.cli(&["cp", "--gitignore", &remote, "new"]).failure();
    f.cli(&["cp", "--exclude-from=empty", &remote, "file"])
        .failure();
    assert!(!f.root.join("events").exists());
    assert_eq!(fs::read(f.host("file")).unwrap(), b"file");

    f.cli(&["cp", "--exclude-from=comments", &f.remote("file"), "new"])
        .failure();
    assert!(!f.host("new").exists());
    assert_eq!(f.events("guest").len(), 1);
    f.cli(&["cp", "--exclude-from=comments", "tree", &f.remote("out")])
        .success();
    f.cli(&["cp", "--exclude-from=empty", &remote, "out"])
        .success();
    for root in [f.host("out"), f.guest("out")] {
        assert_tree(&root, &[".hidden", "nested/item"]);
    }
    f.cli(&["cp", "--exclude", "**", "tree", &f.remote("blank")])
        .success();
    f.cli(&["cp", "--exclude", "/**", &remote, "blank"])
        .success();
    for root in [f.host("blank"), f.guest("blank")] {
        assert_tree(&root, &[]);
    }
    assert_no_staging(&f);
}

#[test]
fn invalid_patterns_and_rule_files_fail_locally_without_echoing_contents() {
    let f = Fixture::new("docker");
    files(&f.host("tree"), &["item"]);
    files(&f.guest("tree"), &["item"]);
    let out = f.remote("out");
    let too_many_stars = format!("{}/***", "p*".repeat(14));
    for pattern in [
        "",
        "/",
        ".",
        "..",
        "a//b",
        "a/./b",
        "a/../b",
        "a\tb",
        "x\\y",
        "a[",
        "a]",
        "[ab]",
        "a**b",
        "***",
        "a/b/***/",
        "a/***/b",
        "cache/**/***",
        "!private-rule",
        "- private-rule",
        "+ private-rule",
        &too_many_stars,
    ] {
        let option = format!("--exclude={pattern}");
        let result = f.cli(&["cp", &option, "tree", &out]).failure().stdout("");
        let error = String::from_utf8_lossy(&result.get_output().stderr);
        assert!(!error.contains("private-rule"), "{error}");
    }

    fs::write(f.host("bad.rules"), "# first\n\n!private-rule\n").unwrap();
    let bad = f
        .cli(&[
            "cp",
            "--exclude-from",
            "bad.rules",
            &f.remote("tree"),
            "out",
        ])
        .failure();
    let error = String::from_utf8_lossy(&bad.get_output().stderr);
    assert!(
        error.contains("file 1 line 3") && !error.contains("private-rule"),
        "{error}"
    );
    fs::write(f.host("invalid-utf8"), [0xff]).unwrap();
    fs::write(f.host("large"), vec![b'#'; 65537]).unwrap();
    fs::write(f.host("valid"), "*.tmp").unwrap();
    symlink("valid", f.host("alias")).unwrap();
    for file in [
        "-",
        "missing",
        "tree",
        "valid/",
        "box:/rules",
        "invalid-utf8",
        "large",
        "alias",
    ] {
        f.cli(&["cp", "--exclude-from", file, "tree", &out])
            .failure();
    }
    assert!(!f.root.join("events").exists());
    assert!(!f.guest("out").exists() && !f.host("out").exists());
}

#[test]
fn rule_files_obey_controller_and_workspace_guards_even_on_download() {
    let f = Fixture::new("modal");
    f.cli(&["up", "box", "--session-id", "job"]).success();
    files(&f.guest("tree"), &["file"]);
    files(&f.host(""), &[".aw-gateway/rules"]);
    fs::write(f.root.join("home/.modal.toml"), "private").unwrap();
    fs::write(f.root.join("state/aw-gateway/rules"), "private").unwrap();
    for file in [
        "../gateway.toml",
        "../profile.toml",
        "../program",
        "../state/aw-gateway/rules",
        "../home/.modal.toml",
        ".aw-gateway/rules",
    ] {
        let result = f
            .cli(&[
                "cp",
                "--session-id",
                "job",
                "--exclude-from",
                file,
                &f.remote("tree"),
                "out",
            ])
            .failure();
        let error = String::from_utf8_lossy(&result.get_output().stderr);
        assert!(
            error.contains("controller") || error.contains("workspace state"),
            "{file}: {error}"
        );
    }
    assert!(f.events("exec").is_empty());
    assert!(!f.host("out").exists());
    f.cli(&["stop", "box", "--session-id", "job"]).success();
}

#[test]
fn only_unvisited_subtrees_can_hide_invalid_or_reserved_names() {
    let f = Fixture::new("docker");
    for root in [f.host("tree"), f.guest("tree")] {
        files(
            &root,
            &["ok", "cache/.aw-gateway/private", "cache/name\\invalid"],
        );
    }
    f.cli(&[
        "cp",
        "--exclude",
        ".aw-gateway",
        "tree/cache",
        &f.remote("bad"),
    ])
    .failure();
    f.cli(&["cp", "--exclude", "*", "tree/cache", &f.remote("bad")])
        .failure();
    assert!(!f.root.join("events").exists());
    f.cli(&["cp", "--exclude", "*", &f.remote("tree/cache"), "bad"])
        .failure();
    assert!(!f.host("bad").exists());
    f.cli(&["cp", "--exclude", "cache/", "tree", &f.remote("out")])
        .success();
    f.cli(&["cp", "--exclude", "cache/", &f.remote("tree"), "out"])
        .success();
    for root in [f.host("out"), f.guest("out")] {
        assert_tree(&root, &["ok"]);
    }
}

#[test]
fn excluded_links_and_fifos_are_skipped_by_name_but_are_never_directories() {
    use std::os::unix::ffi::OsStrExt;
    let f = Fixture::new("docker");
    for root in [f.host("tree"), f.guest("tree")] {
        files(&root, &["real/keep"]);
        symlink("real", root.join("alias")).unwrap();
        let fifo = std::ffi::CString::new(root.join("pipe").as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is NUL-terminated, in a private synthetic tree.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    }
    for (link, fifo) in [("alias/", "pipe"), ("alias", "pipe/")] {
        for (source, destination) in [
            ("tree".to_string(), f.remote("bad")),
            (f.remote("tree"), "bad".to_string()),
        ] {
            f.cli(&[
                "cp",
                "--exclude",
                link,
                "--exclude",
                fifo,
                &source,
                &destination,
            ])
            .failure();
        }
    }
    assert!(!f.host("bad").exists() && !f.guest("bad").exists());
    for (source, destination) in [
        ("tree".to_string(), f.remote("out")),
        (f.remote("tree"), "out".to_string()),
    ] {
        f.cli(&[
            "cp",
            "--exclude",
            "alias",
            "--exclude",
            "pipe",
            &source,
            &destination,
        ])
        .success();
    }
    for root in [f.host("out"), f.guest("out")] {
        assert_tree(&root, &["real/keep"]);
    }
    assert_no_staging(&f);
}

#[test]
fn gitignore_reads_nested_rules_before_filtering_their_payload() {
    let top = b"\xef\xbb\xbf*.o\r\n!keep.o\r\n!forced.o\r\ncache/\r\n!cache/keep.o\r\n!.git\r\n";
    let nested = b"!local.o\nkeep.o\nrescue.o\n!rescue.o";
    for engine in ["docker", "modal"] {
        let f = Fixture::new(engine);
        let root = f.host("repo");
        files(
            &root,
            &[
                ".git/info/exclude",
                "main",
                "obj.o",
                "keep.o",
                "forced.o",
                "cache/keep.o",
                "nested/.git",
                "nested/keep.o",
                "nested/local.o",
                "nested/drop.o",
                "nested/rescue.o",
            ],
        );
        fs::write(root.join(".git/info/exclude"), "main\n").unwrap();
        fs::write(root.join(".gitignore"), top).unwrap();
        fs::write(root.join("nested/.gitignore"), nested).unwrap();
        symlink("missing", root.join("cache/.gitignore")).unwrap();
        let mut args = vec!["cp", "--gitignore", "--exclude=forced.o"];
        if engine == "modal" {
            f.cli(&["up", "box", "--session-id", "job"]).success();
            args.extend(["--session-id", "job"]);
        }
        let keep = ["main", "keep.o", "nested/local.o", "nested/rescue.o"];
        let mut command = f.command(&args);
        command.args(["repo", &f.remote("with-rules")]);
        f.check(command).success();
        let mut expected = keep.to_vec();
        expected.extend([".gitignore", "nested/.gitignore"]);
        let out = f.guest("with-rules");
        assert_tree(&out, &expected);
        assert_eq!(fs::read(out.join(".gitignore")).unwrap(), top);
        assert_eq!(fs::read(out.join("nested/.gitignore")).unwrap(), nested);

        let mut command = f.command(&args);
        command.args([
            "--compress",
            "--exclude",
            ".gitignore",
            "repo",
            &f.remote("clean"),
        ]);
        f.check(command).success();
        assert_tree(&f.guest("clean"), &keep);
        if engine == "modal" {
            f.cli(&["stop", "box", "--session-id", "job"]).success();
        }
    }
}

#[test]
fn gitignore_refuses_a_subtree_but_a_linked_worktree_is_independent() {
    let f = Fixture::new("docker");
    let root = f.host("repo");
    files(&root, &[".git/config", "sub/keep", "sub/local.tmp"]);
    fs::write(root.join(".gitignore"), "keep\n").unwrap();
    fs::write(root.join("sub/.gitignore"), "*.tmp\n").unwrap();
    let out = f.remote("out");
    let args = ["cp", "--gitignore", "repo/sub", &out];
    f.cli(&args)
        .failure()
        .stderr(predicates::str::contains("worktree root"));
    assert!(!f.root.join("events").exists());
    fs::write(root.join("sub/.git"), "gitdir: ../.git/worktrees/sub\n").unwrap();
    f.cli(&args).success();
    assert_tree(&f.guest("out"), &[".gitignore", "keep"]);
    f.cli(&["cp", "repo/sub", &f.remote("full")]).success();
    assert_tree(
        &f.guest("full"),
        &[".git", ".gitignore", "keep", "local.tmp"],
    );
}

#[test]
fn a_filtered_out_control_file_must_still_be_regular_valid_and_bounded() {
    let f = Fixture::new("docker");
    files(&f.host("repo"), &[".git/index", "keep"]);
    let out = f.remote("out");
    let args = ["cp", "--gitignore", "--exclude=.gitignore", "repo", &out];
    let control = f.host("repo/.gitignore");
    symlink("keep", &control).unwrap();
    f.cli(&args).failure();
    fs::remove_file(&control).unwrap();
    for invalid in [vec![0xff], vec![b'#'; 65537], vec![b'\n'; 16385]] {
        fs::write(&control, invalid).unwrap();
        f.cli(&args).failure();
    }
    assert!(!f.root.join("events").exists());
    assert!(!f.guest("out").exists());
}

#[test]
fn a_sender_that_ignores_filters_cannot_publish_an_excluded_entry() {
    let f = Fixture::new("docker");
    files(
        &f.guest("tree"),
        &["early", "nested/omit.tmp", "nested/late"],
    );
    let source = f.remote("tree");
    for flags in [vec![], vec!["--compress"]] {
        let mut cmd = f.command(&["cp", "--exclude", "*.tmp"]);
        cmd.args(flags).args([source.as_str(), "out"]);
        f.fault("ignore-filters");
        f.check(cmd).failure();
        assert!(!f.host("out").exists());
        assert_no_staging(&f);
    }
    f.fault("fragment-packet");
    f.cli(&["cp", "--exclude", "*.tmp", &source, "out"])
        .success();
    assert_tree(&f.host("out"), &["early", "nested/late"]);
    assert_eq!(f.events("guest").len(), 3);
}

#[test]
fn download_preludes_are_bounded_before_dispatch_even_if_the_guest_never_reads() {
    let f = Fixture::new("docker");
    files(&f.guest("tree"), &["kept"]);
    let source = f.remote("tree");
    let args = ["cp", "--exclude-from", "rules", &source, "out"];
    let rules = [
        "x".repeat(1024),
        "y".repeat(1024),
        "z".repeat(1024),
        "w".repeat(1017),
    ]
    .join("\n");
    assert_eq!(rules.len(), 4092);
    fs::write(f.host("rules"), format!("{rules}a")).unwrap();
    f.cli(&args).failure();
    assert!(!f.root.join("events").exists());

    fs::write(f.host("rules"), rules).unwrap();
    f.fault("early-exit");
    f.cli(&args).failure();
    assert!(!f.host("out").exists());
    assert_no_staging(&f);
    f.fault("fragment-packet");
    f.cli(&args).success();
    let events = f.events("guest");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["stdin_bytes"], 4096);
    assert_tree(&f.host("out"), &["kept"]);
}
