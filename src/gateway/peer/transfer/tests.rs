//! These run the real guest copier on the host, without a container.
use super::*;
use sha2::{Digest, Sha256};
use std::{fs, path::Path as FilePath, process::Stdio};

fn start(path: &str, basename: &str) -> Start {
    Start {
        instance: "instance".into(),
        revision: 1,
        operation_id: "copy".into(),
        path: path.into(),
        basename: basename.into(),
        compress: false,
        filtered: false,
    }
}

fn guest(argv: &[impl AsRef<std::ffi::OsStr>]) -> Process {
    let child = tokio::process::Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    Process::local(child).unwrap()
}

fn copier(start: &Start, root: &FilePath, upload: bool) -> Process {
    guest(&start.argv(root, ".aw-gateway", upload).unwrap())
}

fn workspace() -> (tempfile::TempDir, path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// One regular file as AWCP1, with the receipt the copier should return.
fn archive(contents: &[u8]) -> (Vec<u8>, String) {
    let mut out = b"AWCP1F".to_vec();
    out.extend(0u32.to_be_bytes());
    out.extend((contents.len() as u64).to_be_bytes());
    out.extend(1_000_000_000u64.to_be_bytes());
    out.extend(contents);
    out.push(b'E');
    let digest = Sha256::digest(&out);
    out.extend(&digest[..]);
    (out, hex(&digest))
}

fn request(payload: &[u8], clean: bool) -> impl AsyncRead + Unpin {
    let mut chunks: Vec<io::Result<Bytes>> = payload
        .chunks(30_000)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    if !clean {
        chunks.push(Err(io::Error::other("disconnected")));
    }
    StreamReader::new(stream::iter(chunks))
}

#[tokio::test]
async fn an_upload_is_published_only_after_the_request_ends_cleanly() {
    // A small payload fits the pipe, so only the held chunk prevents it.
    for size in [5, 200_000] {
        let (_dir, root) = workspace();
        let file = root.join("out");
        let (payload, digest) = archive(&vec![7; size]);
        for clean in [false, true] {
            let start = start(file.to_str().unwrap(), "input");
            let outcome = receive(copier(&start, &root, true), request(&payload, clean))
                .await
                .unwrap();
            assert_eq!(outcome.code, i32::from(!clean));
            assert_eq!(outcome.ack, clean.then(|| digest.clone()));
            assert_eq!(file.exists(), clean);
            assert_eq!(fs::read_dir(&root).unwrap().count(), usize::from(clean));
        }
        assert_eq!(fs::read(&file).unwrap(), vec![7; size]);
    }
}

#[tokio::test]
async fn a_refused_upload_keeps_the_guest_but_an_unexplained_one_does_not() {
    let (_dir, root) = workspace();
    fs::create_dir(root.join("taken")).unwrap();
    let (payload, _) = archive(b"data");
    for name in ["taken", "missing/file"] {
        let start = start(root.join(name).to_str().unwrap(), "input");
        let outcome = receive(copier(&start, &root, true), request(&payload, true))
            .await
            .unwrap();
        assert_eq!((outcome.code, outcome.ack), (1, None), "{name}");
    }
    for (script, settled) in [
        ("exit 0", false),
        ("echo short", false),
        ("exit 1", false),
        ("echo AWCP:io_error >&2; exit 1", false),
        ("echo AWCP:no_space >&2; exit 1", true),
        ("exit 125", false),
        ("exit 127", true),
        ("kill -9 $$", false),
    ] {
        let script = format!("cat >/dev/null; {script}");
        let client = guest(&["sh", "-c", &script]);
        let outcome = receive(client, request(&payload, true)).await;
        assert_eq!(outcome.is_ok(), settled, "{script}");
    }
    // A copier that accepts an interrupted stream leaves its outcome unknown.
    let client = guest(&["sh", "-c", "cat >/dev/null; printf %032d 0"]);
    assert!(receive(client, request(&payload, false)).await.is_err());
}

#[tokio::test]
async fn a_download_is_framed_exactly_and_keeps_the_guest_input_open() {
    let (_dir, root) = workspace();
    fs::create_dir(root.join("out")).unwrap();
    fs::write(root.join("out/keep"), vec![9; 300_000]).unwrap();
    fs::write(root.join("out/skipped"), "secret").unwrap();
    let mut start = start(root.join("out").to_str().unwrap(), "out");
    start.filtered = true;
    let rules = b"\0\0\0\x07skipped";
    let (frames, mut queue) = mpsc::channel::<io::Result<Bytes>>(4);
    let reader = tokio::spawn(async move {
        let mut data = Vec::new();
        while let Some(frame) = queue.recv().await {
            let frame: Bytes = frame.unwrap();
            let (head, payload) = frame.split_at(FRAME_HEADER);
            assert_eq!(head[0], FRAME_DATA);
            assert_eq!(head[1..9], (data.len() as u64).to_be_bytes());
            assert_eq!(head[9..], (payload.len() as u32).to_be_bytes());
            assert!(payload.len() <= CHUNK);
            data.extend_from_slice(payload);
        }
        data
    });
    let mut sent = 0;
    let client = copier(&start, &root, false);
    let outcome = send(client, rules, &frames, &mut sent).await.unwrap();
    drop(frames);
    let data = reader.await.unwrap();
    assert_eq!((outcome.code, sent), (0, data.len() as u64));
    let (payload, digest) = data.split_at(data.len() - 32);
    assert!(payload.starts_with(b"AWCP1D") && data.len() > 300_000);
    assert_eq!(digest, &Sha256::digest(payload)[..]);
    assert!(!payload.windows(7).any(|name| name == b"skipped"));
}

#[tokio::test]
async fn a_lost_reader_stops_the_copier_without_losing_the_guest() {
    let (_dir, root) = workspace();
    fs::write(root.join("big"), vec![1; 16 * 1024 * 1024]).unwrap();
    let start = start(root.join("big").to_str().unwrap(), "big");
    let (frames, mut queue) = mpsc::channel::<io::Result<Bytes>>(4);
    let reader = tokio::spawn(async move { queue.recv().await.is_some() });
    let mut sent = 0;
    let client = copier(&start, &root, false);
    let work = send(client, &[], &frames, &mut sent);
    let outcome = timeout(Duration::from_secs(20), work).await.unwrap();
    assert_eq!(outcome.unwrap().code, 1);
    assert!(reader.await.unwrap() && sent < 16 * 1024 * 1024);
}

#[tokio::test]
async fn cancellation_ends_every_process_that_holds_a_pipe() {
    let client = guest(&["sh", "-c", "sleep 600 & echo ready; wait"]);
    let Process {
        mut stdout,
        mut exit,
        ..
    } = client;
    stdout.read_exact(&mut [0; 6]).await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let work = async move {
        exit.wait().await?;
        Err::<Outcome, _>(anyhow::anyhow!("the guest must not finish"))
    };
    let result = guarded(&cancel, Duration::from_secs(60), work).await;
    assert!(result.is_err());
    // The background process inherited this pipe.
    let mut buffer = [0u8; 1];
    let end = timeout(Duration::from_secs(10), stdout.read(&mut buffer)).await;
    assert_eq!(end.unwrap().unwrap(), 0);
}

#[test]
fn copies_stay_inside_the_workspace_and_out_of_its_private_state() {
    let root = FilePath::new("/work");
    let argv = |path: &str, name: &str, upload| start(path, name).argv(root, ".aw-gateway", upload);
    for (path, name, upload) in [
        ("/work/src", "src", true),
        ("/work/", "src", true),
        ("/work/a b/$x", "other", true),
        ("/work/out", "out", false),
        ("/work/out/", "out", false),
    ] {
        let argv = argv(path, name, upload).unwrap();
        assert_eq!(argv[5], GUEST);
        let mode = if upload { "receive" } else { "send" };
        assert_eq!(argv[6..], [mode, path, name, "none"], "{path}");
    }
    for path in [
        "",
        "/",
        "work/x",
        "/work",
        "/work/",
        "/workshop/x",
        "/etc/x",
        "/work/../x",
        "/work/./x",
        "/work//x",
        "/work/x//",
        "/work/x\n",
        "/work/\\x",
        "/work/.aw-gateway/x",
    ] {
        assert!(argv(path, "x", false).is_err(), "{path:?}");
    }
    for name in ["", ".", "..", "a/b", ".aw-gateway", "x\0"] {
        assert!(argv("/work/", name, true).is_err(), "{name:?}");
    }
    assert!(argv("/work", "x", true).is_err());
    assert!(argv("/work/out", "other", false).is_err());

    let upload = |state| start("/work/state-1/x", "x").argv(root, state, true);
    assert!(upload("state-1").is_err() && upload("state-1/inner").is_ok());
    assert!(upload("state-{session.id}").is_err());
    let mut filtered = start("/work/x", "x");
    filtered.filtered = true;
    assert!(filtered.argv(root, ".aw-gateway", true).is_err());
    let argv = filtered.argv(root, ".aw-gateway", false).unwrap();
    assert_eq!(argv[6], "send-filtered");
}

#[tokio::test]
async fn the_header_and_filter_packet_are_bounded_and_exact() {
    let json = r#"{"instance":"i","revision":2,"operation_id":"o","path":"/work/x","basename":"x","compress":true,"filtered":true}"#;
    let encode = |json: &str| {
        let mut out = (json.len() as u32).to_be_bytes().to_vec();
        out.extend(json.as_bytes());
        out
    };
    let mut input = encode(json);
    input.extend(b"\0\0\0\x02*a");
    let mut input = input.as_slice();
    let parsed = Start::read(&mut input).await.unwrap();
    assert!(parsed.revision == 2 && parsed.compress && parsed.filtered);
    assert_eq!(parsed.filters(input).await.unwrap(), b"\0\0\0\x02*a");

    for bad in [
        encode(&json.replace("\"revision\"", "\"extra\":1,\"revision\"")),
        encode(&json.replace("\"revision\"", "\"path\":\"/\",\"revision\"")),
        encode(&json.replace(",\"filtered\":true", "")),
        encode(&format!("{json}{}", " ".repeat(MAX_START))),
        encode(json)[..40].to_vec(),
        Vec::new(),
    ] {
        assert!(Start::read(&mut bad.as_slice()).await.is_err());
    }
    let long = [&4093u32.to_be_bytes()[..], &[b'a'; 4093]].concat();
    for bad in [&b""[..], b"\0\0", b"\0\0\0\x02a", b"\0\0\0\x01ab", &long] {
        assert!(parsed.filters(bad).await.is_err());
    }
    let plain = start("/work/x", "x");
    assert!(plain.filters(&b""[..]).await.unwrap().is_empty());
    assert!(plain.filters(&b"\0\0\0\0"[..]).await.is_err());
}
