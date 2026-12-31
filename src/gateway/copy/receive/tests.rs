use super::*;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use tempfile::tempdir;

type Entry<'a> = (u8, &'a [u8], u64, &'a [u8]);
const DIR: Entry<'_> = (b'D', b"", 0, b"");
const TIME: u64 = 1_700_000_000_123_456_789;
const FILE: Entry<'_> = (b'F', b"", TIME, b"data\0\xff");

fn packet(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut data = b"AWCP1".to_vec();
    for &(tag, name, mtime, contents) in entries {
        data.push(tag);
        data.extend((name.len() as u32).to_be_bytes());
        data.extend((contents.len() as u64).to_be_bytes());
        data.extend(mtime.to_be_bytes());
        data.extend(name);
        data.extend(contents);
    }
    data.push(b'E');
    data.extend(Sha256::digest(&data));
    data
}

fn receive(input: &mut impl Read, dest: &Path) -> Result<Staged> {
    Destination::prepare(dest)?.receive(input)
}

#[test]
fn unsupported_exclusive_rename_fails_preflight_without_touching_the_selected_path() -> Result<()> {
    let root = tempdir()?;
    let dest = root.path().join("file");
    let unsupported = |_: &Path, _: &Path| Err(io::Error::from_raw_os_error(libc::EINVAL));
    let error = Destination::prepare_with(&dest, unsupported).err().unwrap();
    assert!(error.to_string().contains("exclusive rename"));
    assert!(!dest.exists());
    assert_clean(root.path());
    fs::write(&dest, b"old")?;
    let staged =
        Destination::prepare_with(&dest, unsupported)?.receive(&mut packet(&[FILE]).as_slice())?;
    staged.publish()?;
    assert_eq!(fs::read(&dest)?, FILE.3);
    assert_clean(root.path());
    Ok(())
}

fn stage(dest: &Path, entries: &[Entry<'_>]) -> Result<Staged> {
    receive(&mut packet(entries).as_slice(), dest)
}

fn mode(path: &Path) -> u32 {
    path.symlink_metadata().unwrap().mode() & 0o7777
}

fn assert_clean(parent: &Path) {
    for entry in parent.read_dir().unwrap() {
        assert!(
            !entry
                .unwrap()
                .file_name()
                .as_bytes()
                .starts_with(b".aw-cp-")
        );
    }
}

#[test]
fn waits_for_publication_and_keeps_the_staged_tree_private() -> Result<()> {
    let root = tempdir()?;
    let dest = root.path().join("chosen-by-host");
    let body = vec![0xa5; CHUNK * 2 + 1];
    let staged = stage(
        &dest,
        &[
            DIR,
            (b'D', b"empty", 0, b""),
            (b'D', b"one", 0, b""),
            (b'F', b".hidden", 0, b""),
            (b'X', b"one/a b", TIME, &body),
        ],
    )?;
    assert!(!dest.exists());
    assert_eq!(mode(staged.scratch.path()), 0o700);
    staged.publish()?;
    assert_eq!(mode(&dest), 0o700);
    assert_eq!(mode(&dest.join("empty")), 0o700);
    assert_eq!(mode(&dest.join(".hidden")), 0o600);
    assert_eq!(dest.join(".hidden").metadata()?.len(), 0);
    let file = dest.join("one/a b");
    assert_eq!(mode(&file), 0o700);
    assert_eq!(
        file.metadata()?.modified()?,
        UNIX_EPOCH + Duration::from_nanos(TIME)
    );
    assert_eq!(fs::read(file)?, body);
    assert_clean(root.path());
    Ok(())
}

#[test]
fn only_an_authorized_regular_file_replaces_the_original() -> Result<()> {
    let root = tempdir()?;
    let dest = root.path().join("out");
    let old = root.path().join("old");
    fs::write(&dest, b"before")?;
    fs::hard_link(&dest, &old)?;
    assert!(stage(&dest, &[DIR]).is_err());
    drop(stage(&dest, &[FILE])?); // e.g. non-zero guest exit after successful transfer
    assert_clean(root.path());
    let staged = stage(&dest, &[FILE])?;
    assert_eq!(fs::read(&dest)?, b"before");
    staged.publish()?;
    assert_eq!(fs::read(&dest)?, FILE.3);
    assert_eq!(mode(&dest), 0o600);
    assert_eq!(fs::read(old)?, b"before");
    assert_clean(root.path());
    Ok(())
}

#[test]
fn destination_collisions_and_changes_fail_without_taking_ownership() -> Result<()> {
    let root = tempdir()?;
    let dest = root.path().join("out");
    let old = root.path().join("old");
    let staged = stage(&dest, &[FILE])?;
    fs::write(&dest, b"arrived")?;
    assert!(staged.publish().is_err());
    assert_eq!(fs::read(&dest)?, b"arrived");

    let staged = stage(&dest, &[FILE])?;
    fs::rename(&dest, &old)?;
    fs::write(&dest, b"different")?;
    assert!(staged.publish().is_err());
    assert_eq!(fs::read(&dest)?, b"different");
    let staged = stage(&dest, &[FILE])?;
    fs::write(&dest, b"in-place edit with different length")?;
    assert!(staged.publish().is_err());
    assert_eq!(fs::read(&dest)?, b"in-place edit with different length");
    let staged = stage(&dest, &[FILE])?;
    fs::remove_file(&dest)?;
    symlink(&old, &dest)?;
    assert!(staged.publish().is_err());
    assert!(stage(&dest, &[FILE]).is_err());
    assert!(dest.is_symlink());
    assert_eq!(fs::read(old)?, b"arrived");
    fs::remove_file(&dest)?;

    let staged = stage(&dest, &[DIR])?;
    fs::create_dir(&dest)?;
    assert!(staged.publish().is_err());
    assert!(dest.is_dir());
    assert!(stage(&dest, &[DIR]).is_err());
    fs::remove_dir(&dest)?;
    let _socket = UnixListener::bind(&dest)?;
    assert!(stage(&dest, &[FILE]).is_err());
    assert_clean(root.path());
    Ok(())
}

#[test]
fn maximum_wire_path_is_relative_to_staging_even_when_full_path_would_overflow() -> Result<()> {
    let root = tempdir()?;
    let component = "d".repeat(254);
    let mut paths: Vec<_> = (1..=16)
        .map(|n| vec![component.as_str(); n].join("/"))
        .collect();
    paths.push(format!("{}/{}", paths[15], "f".repeat(16)));
    assert_eq!(paths[16].len(), MAX_PATH);
    let mut entries = vec![DIR];
    for dir in &paths[..16] {
        entries.push((b'D', dir.as_bytes(), 0, b""));
    }
    entries.push((b'F', paths[16].as_bytes(), TIME, b"data"));
    drop(stage(&root.path().join("out"), &entries)?);
    assert_eq!(root.path().read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn rejects_truncation_corruption_trailing_data_and_failed_eof() -> Result<()> {
    struct ErrorAtEof;
    impl Read for ErrorAtEof {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("stream failed"))
        }
    }

    let root = tempdir()?;
    let dest = root.path().join("out");
    fs::write(&dest, b"before")?;
    let bytes = packet(&[FILE]);
    for end in 0..bytes.len() {
        assert!(receive(&mut &bytes[..end], &dest).is_err());
    }
    for index in [0, bytes.len() - 34, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[index] ^= 1;
        assert!(receive(&mut bad.as_slice(), &dest).is_err());
    }
    assert!(receive(&mut bytes.as_slice().chain(&b"\0"[..]), &dest).is_err());
    assert!(receive(&mut bytes.as_slice().chain(ErrorAtEof), &dest).is_err());
    assert_eq!(fs::read(&dest)?, b"before");
    assert_clean(root.path());
    Ok(())
}

#[test]
fn signed_input_still_requires_a_unique_root_exact_parents_and_valid_types() -> Result<()> {
    let root = tempdir()?;
    let dest = root.path().join("out");
    let a = (b'D', b"a".as_slice(), 0, b"".as_slice());
    let f = (b'F', b"a".as_slice(), 0, b"".as_slice());
    let child = (b'F', b"a/x".as_slice(), 0, b"".as_slice());
    for entries in [
        vec![],
        vec![a],
        vec![DIR, DIR],
        vec![FILE, f],
        vec![DIR, child, a],
        vec![DIR, f, child],
        vec![DIR, a, a],
        vec![DIR, f, f],
        vec![DIR, a, f],
        vec![DIR, a, (b'F', b"A/x", 0, b"")],
        vec![(b'L', b"", 0, b"symlink")],
        vec![(b'D', b"", 1, b"")],
        vec![(b'D', b"", 0, b"x")],
        vec![(b'X', b"", 1 << 63, b"")],
    ] {
        assert!(stage(&dest, &entries).is_err(), "{entries:?}");
    }
    assert_eq!(root.path().read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn rejects_unsafe_names_without_leaking_them_or_writing_outside_staging() -> Result<()> {
    let root = tempdir()?;
    let dest = root.path().join("out");
    let outside = root.path().join("canary");
    fs::write(&outside, b"untouched")?;
    for name in [
        outside.as_os_str().as_bytes(),
        b".aw-gateway",
        b"../../canary",
        b"./canary",
        b"canary//name",
        b"canary\\name",
        b"canary\x00",
        b"canary\n",
        b"canary\xc2\x80",
        b"canary\xff",
        &[b'a'; 256],
        &[b'a'; MAX_PATH + 1],
    ] {
        let err = stage(&dest, &[DIR, (b'F', name, 0, b"no")]).err().unwrap();
        assert!(!format!("{err:#}").contains("canary"));
    }
    assert_eq!(fs::read(outside)?, b"untouched");
    assert!(!dest.exists());
    assert_clean(root.path());
    Ok(())
}

#[test]
fn limits_include_root_headers_paths_content_end_and_digest() -> Result<()> {
    let packet = packet(&[DIR, (b'F', b"file", TIME, b"contents")]);
    let len = packet.len() as u64;
    for (entries, bytes, allowed) in [(2, len, true), (1, len, false), (2, len - 1, false)] {
        let scratch = tempdir()?;
        let dir = File::open(scratch.path())?;
        assert_eq!(
            decode(&mut packet.as_slice(), &dir, false, entries, bytes, None).is_ok(),
            allowed
        );
    }
    let root = tempdir()?;
    let mut oversized = b"AWCP1F".to_vec();
    oversized.extend(0u32.to_be_bytes());
    oversized.extend(u64::MAX.to_be_bytes());
    oversized.extend(0u64.to_be_bytes());
    let err = receive(&mut oversized.as_slice(), &root.path().join("out"))
        .err()
        .unwrap();
    assert!(err.to_string().contains("byte limit"));
    assert_clean(root.path());
    Ok(())
}
