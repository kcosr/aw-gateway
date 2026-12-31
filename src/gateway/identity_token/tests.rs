use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};
use tempfile::TempDir;

const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzABCDEF";
const REPLACEMENT: &str = "replacement-token-0123456789abcdef";
const UNAVAILABLE: &str =
    "identity token is unavailable; configure identity_token.helper or provision a credential";

fn private_dir() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    set_mode(dir.path(), 0o700);
    dir
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn helper(dir: &TempDir, body: &str) -> Vec<String> {
    let path = dir.path().join("helper");
    crate::test_support::write_executable_fixture(&path, format!("#!/bin/sh\n{body}\n"));
    vec![path.display().to_string()]
}

fn cache(dir: &TempDir, value: &str) -> PathBuf {
    let path = dir.path().join("identity-token");
    std::fs::write(&path, value).unwrap();
    set_mode(&path, 0o600);
    path
}

fn assert_not_running(pid_file: &Path) {
    let pid: libc::pid_t = std::fs::read_to_string(pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "helper still running");
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

#[tokio::test]
async fn no_helper_reads_an_existing_file_and_creates_nothing() {
    let dir = private_dir();
    let missing = dir.path().join("missing/identity-token");
    let error = resolve_file(&missing, None, None).await.unwrap_err();
    assert_eq!(error.to_string(), UNAVAILABLE);
    assert!(!missing.parent().unwrap().exists());

    let path = dir.path().join("identity-token");
    let error = resolve_file(&path, None, None).await.unwrap_err();
    assert_eq!(error.to_string(), UNAVAILABLE);
    assert!(!path.exists());

    cache(&dir, TOKEN);
    set_mode(dir.path(), 0o500);
    let result = resolve_file(&path, None, None).await;
    set_mode(dir.path(), 0o700);
    assert_eq!(result.unwrap(), TOKEN);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[tokio::test]
async fn helper_success_writes_a_private_file_only_when_the_value_changes() {
    let dir = private_dir();
    let private = dir.path().join("private");
    let path = private.join("identity-token");
    let argv = helper(&dir, &format!("printf '%s\\n' {TOKEN}"));
    assert_eq!(resolve_file(&path, Some(&argv), None).await.unwrap(), TOKEN);
    let created = std::fs::metadata(&path).unwrap();
    assert_eq!(created.mode() & 0o777, 0o600);
    assert_eq!(std::fs::read(&path).unwrap(), TOKEN.as_bytes());
    assert_eq!(std::fs::metadata(&private).unwrap().mode() & 0o777, 0o700);

    // An unchanged value needs no write access at all.
    set_mode(&private, 0o500);
    let result = resolve_file(&path, Some(&argv), None).await;
    set_mode(&private, 0o700);
    assert_eq!(result.unwrap(), TOKEN);
    assert_eq!(created.ino(), std::fs::metadata(&path).unwrap().ino());

    let argv = helper(&dir, &format!("printf '%s\\n' {REPLACEMENT}"));
    assert_eq!(
        resolve_file(&path, Some(&argv), None).await.unwrap(),
        REPLACEMENT
    );
    let replaced = std::fs::metadata(&path).unwrap();
    assert_ne!(created.ino(), replaced.ino());
    assert_eq!(replaced.mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), REPLACEMENT);
    assert_eq!(std::fs::read_dir(&private).unwrap().count(), 1);
}

#[tokio::test]
async fn helper_failure_uses_the_existing_file_or_stops_with_the_helper_message() {
    for (body, reason) in [
        (
            "printf 'temporarily unavailable\\n' >&2; exit 7",
            "non-zero exit status: temporarily unavailable",
        ),
        ("printf 'short\\n'", "invalid stdout credential"),
        ("exit 0", "invalid stdout credential"),
    ] {
        let dir = private_dir();
        let path = dir.path().join("identity-token");
        let argv = helper(&dir, body);
        let error = resolve_file(&path, Some(&argv), None).await.unwrap_err();
        assert!(error.to_string().ends_with(reason), "{error}");
        assert!(!path.exists());
        cache(&dir, TOKEN);
        let before = std::fs::metadata(&path).unwrap();
        assert_eq!(resolve_file(&path, Some(&argv), None).await.unwrap(), TOKEN);
        assert_eq!(before.ino(), std::fs::metadata(&path).unwrap().ino());
    }
    let dir = private_dir();
    let path = cache(&dir, TOKEN);
    let missing = vec![dir.path().join("does-not-exist").display().to_string()];
    assert_eq!(
        resolve_file(&path, Some(&missing), None).await.unwrap(),
        TOKEN
    );
}

#[tokio::test]
async fn unsafe_or_invalid_files_fail_before_running_the_helper() {
    for kind in [
        "mode",
        "empty",
        "newline",
        "crlf",
        "short",
        "oversize",
        "non-utf8",
        "symlink",
        "directory",
        "fifo",
        "hardlink",
        "directory-mode",
        "directory-symlink",
    ] {
        let dir = private_dir();
        let private = dir.path().join("private");
        std::fs::create_dir(&private).unwrap();
        set_mode(&private, 0o700);
        let path = private.join("identity-token");
        std::fs::write(&path, TOKEN).unwrap();
        set_mode(&path, 0o600);
        let marker = dir.path().join("called");
        let argv = helper(
            &dir,
            &format!("touch '{}'; printf '%s\\n' {REPLACEMENT}", marker.display()),
        );
        match kind {
            "mode" => set_mode(&path, 0o640),
            "empty" => std::fs::write(&path, "").unwrap(),
            "newline" => std::fs::write(&path, format!("{TOKEN}\n")).unwrap(),
            "crlf" => std::fs::write(&path, format!("{TOKEN}\r\n")).unwrap(),
            "short" => std::fs::write(&path, "short").unwrap(),
            "oversize" => std::fs::write(&path, "x".repeat(MAX_TOKEN_BYTES + 1)).unwrap(),
            "non-utf8" => std::fs::write(&path, [0xff; 32]).unwrap(),
            "symlink" => {
                std::fs::remove_file(&path).unwrap();
                symlink(dir.path().join("missing"), &path).unwrap();
            }
            "directory" => {
                std::fs::remove_file(&path).unwrap();
                std::fs::create_dir(&path).unwrap();
            }
            "fifo" => {
                std::fs::remove_file(&path).unwrap();
                let c = c_name(path.as_os_str()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            }
            "hardlink" => std::fs::hard_link(&path, dir.path().join("alias")).unwrap(),
            "directory-mode" => set_mode(&private, 0o755),
            "directory-symlink" => {
                std::fs::rename(&private, dir.path().join("moved")).unwrap();
                symlink(dir.path().join("moved"), &private).unwrap();
            }
            _ => unreachable!(),
        }
        let expected = match kind {
            "mode" | "directory-mode" => "no group or other permissions",
            "symlink" => "without symlinks",
            "directory-symlink" => "without following its final component",
            "directory" | "fifo" => "expected a regular file",
            "hardlink" => "must not have hard links",
            _ => "is invalid",
        };
        for configured in [Some(argv.as_slice()), None] {
            let error = format!(
                "{:#}",
                resolve_file(&path, configured, None).await.unwrap_err()
            );
            assert!(error.contains(expected), "{kind}: {error}");
        }
        assert!(!marker.exists(), "helper ran for {kind}");
    }
}

#[tokio::test]
async fn helper_uses_literal_argv_and_null_stdin() {
    let dir = private_dir();
    let mut argv = helper(
        &dir,
        &format!(
            "test \"$1\" = '$(touch bad); * $HOME' || exit 1\nif read -r input; then exit 2; fi\nprintf '%s\\n' {TOKEN}"
        ),
    );
    argv.push("$(touch bad); * $HOME".into());
    assert_eq!(
        run_helper(&argv, HELPER_TIMEOUT, None).await.unwrap(),
        TOKEN
    );
    assert!(!dir.path().join("bad").exists());
}

#[tokio::test]
async fn helper_requires_exactly_one_token_and_one_lf() {
    let dir = private_dir();
    for output in [
        "".to_string(),
        TOKEN.to_string(),
        format!("{TOKEN}\r\n"),
        format!("{TOKEN}\n\n"),
        format!("{TOKEN}\n{TOKEN}\n"),
        format!(" {TOKEN}\n"),
        format!("{TOKEN} \n"),
        "short\n".to_string(),
        format!("{}\n", "x".repeat(4097)),
        format!("{TOKEN}\0\n"),
        format!("é{TOKEN}\n"),
    ] {
        let fixture = dir.path().join("output");
        std::fs::write(&fixture, output).unwrap();
        let argv = helper(&dir, &format!("cat '{}'", fixture.display()));
        assert!(run_helper(&argv, HELPER_TIMEOUT, None).await.is_err());
    }
    for length in [32, 4096] {
        let expected = "x".repeat(length);
        let argv = helper(&dir, &format!("printf '%s\\n' {expected}"));
        assert_eq!(
            run_helper(&argv, HELPER_TIMEOUT, None).await.unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn deadline_and_byte_caps_kill_and_reap_the_helper() {
    assert_eq!(HELPER_TIMEOUT, Duration::from_secs(10));
    for (body, deadline, expected) in [
        (
            "while :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx'; done",
            HELPER_TIMEOUT,
            "byte limit",
        ),
        (
            "while :; do printf 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' >&2; done",
            HELPER_TIMEOUT,
            "byte limit",
        ),
        ("exec sleep 30", Duration::from_secs(1), "deadline"),
    ] {
        let dir = private_dir();
        let pid = dir.path().join("pid");
        let argv = helper(&dir, &format!("echo $$ > '{}'; {body}", pid.display()));
        let started = std::time::Instant::now();
        let error = run_helper(&argv, deadline, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(5), "{error}");
        assert!(error.contains(expected), "{error}");
        assert_not_running(&pid);
    }
}

#[tokio::test]
async fn failure_message_is_one_line_of_stderr_without_controls_or_stdout() {
    let dir = private_dir();
    let argv = helper(
        &dir,
        &format!("printf '%s\\n' {TOKEN}; printf 'not\\tsigned\\r\\nin\\007\\n' >&2; exit 3"),
    );
    let error = run_helper(&argv, HELPER_TIMEOUT, None)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(error, "non-zero exit status: not signed in");
    assert_eq!(
        sanitize_stderr(b"  caf\xc3\xa9 \x1b\x00closed\xff\n\n"),
        "café closed\u{fffd}"
    );
}

#[test]
fn file_operations_remain_on_verified_directory_descriptor() {
    let dir = private_dir();
    let private = dir.path().join("private");
    let directory = CredentialDirectory::create(&private).unwrap();
    let moved = dir.path().join("moved");
    std::fs::rename(&private, &moved).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, &private).unwrap();
    directory
        .replace(&CString::new("identity-token").unwrap(), TOKEN.as_bytes())
        .unwrap();
    assert!(!elsewhere.join("identity-token").exists());
    assert_eq!(
        std::fs::read_to_string(moved.join("identity-token")).unwrap(),
        TOKEN
    );
}

#[test]
fn descriptor_ownership_check_rejects_other_account() {
    let dir = private_dir();
    let file = File::open(cache(&dir, TOKEN)).unwrap();
    let owner = file.metadata().unwrap().uid();
    let other_user = owner.wrapping_add(1);
    assert!(
        validate_private_for_user(&file, false, other_user)
            .unwrap_err()
            .to_string()
            .contains("owned")
    );
}

#[tokio::test]
async fn canceled_token_prevents_helper_start_and_directory_creation() {
    let dir = private_dir();
    let path = dir.path().join("not-created/identity-token");
    let marker = dir.path().join("called");
    let argv = helper(
        &dir,
        &format!("touch '{}'; printf '%s\\n' {TOKEN}", marker.display()),
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    let error = resolve_file(&path, Some(&argv), Some(&cancel))
        .await
        .unwrap_err();
    assert!(is_canceled(&error), "{error}");
    assert!(!path.parent().unwrap().exists());
    assert!(!marker.exists());
    // Static provisioning still follows its existing preparation path.
    let path = cache(&dir, TOKEN);
    assert_eq!(
        resolve_file(&path, None, Some(&cancel)).await.unwrap(),
        TOKEN
    );
}

#[tokio::test]
async fn cancellation_kills_and_reaps_a_running_helper_without_fallback() {
    let dir = private_dir();
    let path = cache(&dir, TOKEN);
    let pid_file = dir.path().join("helper.pid");
    let argv = helper(
        &dir,
        &format!(
            "echo $$ > '{}.tmp'; mv '{}.tmp' '{}'; exec sleep 30",
            pid_file.display(),
            pid_file.display(),
            pid_file.display()
        ),
    );
    let cancel = CancellationToken::new();
    let mut request = Box::pin(resolve_file(&path, Some(&argv), Some(&cancel)));
    timeout(Duration::from_secs(3), async {
        tokio::select! {
            result = &mut request => panic!("helper finished before cancellation: {result:?}"),
            () = async {
                while !pid_file.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let error = timeout(Duration::from_secs(1), request)
        .await
        .unwrap()
        .unwrap_err();
    assert!(is_canceled(&error), "{error}");
    assert_not_running(&pid_file);
    assert_eq!(std::fs::read_to_string(path).unwrap(), TOKEN);
}
