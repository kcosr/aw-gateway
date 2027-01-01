use super::super::{Action, Session, Streams, bridge, category};
use super::*;
use crate::config::{ModalConfig, ModalTarget, ResourceBindings, ResourcePlan, ResourceSelection};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Seek, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::time::Duration;

fn fixture(root: &Path) -> Store {
    let uid = UserContext::current().unwrap().uid;
    Store::at(uid, &root.join("gateway.toml"), &root.join("private")).unwrap()
}

fn controller() -> ModalConfig {
    ModalConfig {
        helper: Some("/test/helper".into()),
        config_file: "/private/credential-canary".into(),
        profile: "private-profile".into(),
        environment: "testing".into(),
        app: "builds".into(),
        app_id: "ap-test".into(),
        proxy_url: None,
        ca_file: None,
    }
}

fn target() -> ModalTarget {
    ModalTarget::test_fixture()
}

fn checking(store: &Store, session: &str) -> Record {
    let id = store
        .identity("builder", session, &RuntimeContext::empty())
        .unwrap();
    let target = target();
    let selection = target.selection(&BTreeMap::new()).unwrap();
    Record::new(id, &controller(), &target, &selection).unwrap()
}

fn selected(id: Identity) -> Record {
    let selection = ResourceSelection {
        resources: ResourcePlan {
            cpu_milli: 1255,
            cpu_limit_milli: Some(1255),
            memory_mib: 1024,
            memory_limit_mib: Some(2048),
        },
        bindings: ResourceBindings {
            cpu: Some("cores".into()),
            cpu_limit: Some("cores".into()),
            memory_mib: Some("build.ram".into()),
            memory_limit_mib: None,
        },
    };
    Record::new(id, &controller(), &target(), &selection).unwrap()
}

fn edit(meta: &Metadata<'_>, old: &Record, mutate: impl FnOnce(&mut Record)) -> Record {
    let mut next = old.clone();
    mutate(&mut next);
    meta.commit(old, &mut next).unwrap();
    assert_eq!(next.revision, old.revision + 1);
    assert_eq!(meta.get(&old.identity).unwrap().as_ref(), Some(&next));
    next
}

#[test]
fn scope_and_key_preserve_the_selected_root_and_exact_context() {
    let root = tempfile::tempdir().unwrap();
    let alias = root.path().join("gateway.toml");
    symlink("one", &alias).unwrap();
    let store = fixture(root.path());
    fs::remove_file(&alias).unwrap();
    symlink("two", &alias).unwrap();
    assert_eq!(store.dir, fixture(root.path()).dir);
    assert_ne!(
        store.scope.key(),
        Scope::new(store.scope.uid + 1, &alias).unwrap().key()
    );
    assert_ne!(
        store.scope.key(),
        Scope::new(store.scope.uid, &root.path().join("two"))
            .unwrap()
            .key()
    );
    let a = RuntimeContext::from_map(BTreeMap::from([("a".into(), "bc".into())]));
    let b = RuntimeContext::from_map(BTreeMap::from([("ab".into(), "c".into())]));
    let key = store.identity("builder", "job", &a).unwrap().key();
    assert!(record::hex(&key, 64));
    assert_ne!(key, store.identity("builder", "job", &b).unwrap().key());
    assert_ne!(key, checking(&store, "job").identity.key());
    assert!(store.identity("builder", "..", &a).is_err());
    assert!(store.metadata(false).unwrap().is_none());
    assert!(!root.path().join("private").exists());
}

#[test]
fn creation_identity_survives_rotation_and_execution_policy_changes() {
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let record = checking(&store, "job");
    let mut profile = controller();
    profile.config_file = "/different".into();
    profile.profile = "rotated".into();
    let mut policy = target();
    policy.exec_timeout = Duration::from_secs(120);
    policy.max_sandboxes = 1;
    assert!(record.matches(&profile, &policy));
    for edit in [
        |t: &mut ModalTarget| t.workdir = "/other".into(),
        |t: &mut ModalTarget| t.image = "im-different".into(),
        |t: &mut ModalTarget| t.max_lifetime = Duration::from_secs(1800),
        |t: &mut ModalTarget| t.idle_timeout = Duration::from_secs(180),
    ] {
        let mut update = target();
        edit(&mut update);
        assert!(!record.matches(&profile, &update));
    }
    assert!(record.authority_matches(&profile));
    profile.app_id = "ap-different".into();
    assert!(!record.authority_matches(&profile));
}

#[test]
fn active_v2_records_preserve_the_canonical_plan_but_receipts_stay_v1() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let fixed = checking(&store, "job");
    let record = selected(fixed.identity.clone());
    assert_eq!(record.fingerprint, fixed.fingerprint);
    assert!(record.matches(&controller(), &target()));
    let id = &record.identity;
    let _op = store.try_operation(id, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&record, 1).unwrap();
    let data: Value = serde_json::from_slice(&fs::read(store.active(&id.key())).unwrap()).unwrap();
    assert_eq!(data["version"], 2);
    assert_eq!(
        data["record"]["resources"],
        json!({
            "cpu_milli":1255, "cpu_limit_milli":1255, "memory_mib":1024, "memory_limit_mib":2048
        })
    );
    assert_eq!(
        data["record"]["bindings"],
        json!({
            "cpu":"cores", "cpu_limit":"cores", "memory_mib":"build.ram", "memory_limit_mib":null
        })
    );
    assert!(data["record"].get("target_vars").is_none());
    let restored = meta.get(id).unwrap().unwrap();
    assert_eq!(
        restored.selection().values(),
        BTreeMap::from([
            ("cores".into(), "1.255".into()),
            ("build.ram".into(), "1024".into()),
        ])
    );
    let mut changed = restored.clone();
    changed.phase = Phase::Creating;
    changed.bindings.memory_mib = Some("ram".into());
    assert!(meta.commit(&restored, &mut changed).is_err());
    changed.bindings = restored.bindings.clone();
    changed.resources.memory_mib = 1536;
    assert!(meta.commit(&restored, &mut changed).is_err());
    let issued = edit(&meta, &restored, |r| r.phase = Phase::Creating);
    meta.retire(&issued, "create_rejected", Stamp::now().unwrap().unix_ms)
        .unwrap();
    let data: Value = serde_json::from_slice(&fs::read(store.receipt(&id.key())).unwrap()).unwrap();
    assert_eq!(data["version"], 1);
    assert!(data["record"].get("resources").is_none());
    assert!(data["record"].get("bindings").is_none());
}

#[test]
fn canonical_digest_cannot_authorize_malformed_resource_bindings() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let record = selected(checking(&store, "job").identity);
    let id = &record.identity;
    let _op = store.try_operation(id, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&record, 1).unwrap();
    for edit in [
        |r: &mut Record| r.resources.cpu_milli = 124,
        |r: &mut Record| r.resources.memory_mib = 4096,
        |r: &mut Record| r.resources.cpu_limit_milli = Some(1256),
        |r: &mut Record| r.resources.memory_limit_mib = None,
        |r: &mut Record| r.bindings.memory_mib = Some("cores".into()),
        |r: &mut Record| r.bindings.cpu_limit = Some("bad key".into()),
        |r: &mut Record| r.bindings.cpu_limit = Some("x".repeat(65)),
    ] {
        let mut invalid = record.clone();
        edit(&mut invalid);
        files::write(&store.active(&id.key()), &invalid).unwrap();
        let error = meta.get(id).unwrap_err();
        assert_eq!(super::super::category(&error), "resource_invalid");
        assert!(meta.inventory().is_err());
    }
    for (key, field) in [
        ("resources", "memory_limit_mib"),
        ("bindings", "memory_limit_mib"),
    ] {
        let mut data = serde_json::to_value(&record).unwrap();
        data[key].as_object_mut().unwrap().remove(field);
        assert!(serde_json::from_value::<Record>(data).is_err());
    }
}

#[test]
fn checking_replacement_survives_old_clocks_and_both_pre_authorization_crash_windows() {
    for (sealed, issued) in [(false, false), (true, false), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let store = fixture(root.path());
        let mut old = checking(&store, "job");
        old.created_at.unix_ms -= 600_000;
        old.expires_unix_ms -= 600_000;
        old.created_at.boot_id = "00000000-0000-0000-0000-000000000000".into();
        old.image = "im-old".into();
        let id = &old.identity;
        let key = id.key();
        let op = store.try_operation(id, true).unwrap().unwrap();
        let meta = store.metadata(false).unwrap().unwrap();
        meta.reserve(&old, 1).unwrap();
        if sealed {
            meta.mark_issued(&key, true).unwrap();
        }
        if issued {
            files::create_lock(&store.issued(&key)).unwrap();
        }
        let next = selected(id.clone());
        meta.replace_checking(&op, &old, &next, 1).unwrap();
        assert_ne!(next.generation, old.generation);
        assert_ne!(next.created_at, old.created_at);
        assert_eq!(meta.inventory().unwrap(), vec![next.clone()]);
        assert_eq!(op._file.metadata().unwrap().len(), u64::from(sealed));
        assert_eq!(store.issued(&key).exists(), issued);
        let mut stale = old.clone();
        stale.phase = Phase::Creating;
        assert!(meta.commit(&old, &mut stale).is_err());
        let creating = edit(&meta, &next, |r| r.phase = Phase::Creating);
        assert!(store.issued(&key).exists());
        assert!(meta.replace_checking(&op, &creating, &old, 1).is_err());
        assert_eq!(meta.get(id).unwrap(), Some(creating));
    }
}

#[test]
fn checking_replacement_cannot_cross_capacity_authority_or_stop_fences() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let old = checking(&store, "job");
    let id = &old.identity;
    let mut other = old.clone();
    other
        .identity
        .context
        .insert("tenant".into(), "another".into());
    let op = store.try_operation(id, true).unwrap().unwrap();
    let other_op = store.try_operation(&other.identity, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&old, 2).unwrap();
    meta.reserve(&other, 2).unwrap();
    let path = store.active(&id.key());
    let before = fs::read(&path).unwrap();
    let next = selected(id.clone());
    let error = meta.replace_checking(&op, &old, &next, 1).unwrap_err();
    assert_eq!(super::super::category(&error), "capacity");
    assert!(meta.replace_checking(&other_op, &old, &next, 2).is_err());
    let mut changed = next.clone();
    changed.app_id = "ap-other".into();
    assert!(meta.replace_checking(&op, &old, &changed, 2).is_err());
    let stale_path = store.active(&other.identity.key());
    let data = fs::read_to_string(&stale_path).unwrap();
    fs::write(&stale_path, data.replace("\"version\":2", "\"version\":1")).unwrap();
    let error = meta.replace_checking(&op, &old, &next, 2).unwrap_err();
    assert!(super::super::is_state_version(&error));
    assert_eq!(fs::read(&path).unwrap(), before);
    files::write(&stale_path, &other).unwrap();
    meta.retire(&old, "not_started", Stamp::now().unwrap().unix_ms)
        .unwrap();
    assert!(meta.replace_checking(&op, &old, &next, 2).is_err());
    assert!(!path.exists());
}

#[test]
fn a_failed_poll_can_only_project_current_local_resources() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let first = checking(&store, "job");
    let next = selected(first.identity.clone());
    let op = store.try_operation(&first.identity, true).unwrap().unwrap();
    {
        let meta = store.metadata(false).unwrap().unwrap();
        meta.reserve(&first, 1).unwrap();
        meta.replace_checking(&op, &first, &next, 1).unwrap();
    }
    let controller = controller();
    let target = target();
    let session = Session {
        store: &store,
        controller: &controller,
        target: Some(&target),
        id: first.identity.clone(),
        operation_id: "a".repeat(32),
        service: None,
    };
    let projected = session
        .local_status_for(Some("timeout"), Some(&first.generation))
        .unwrap();
    assert_eq!(projected["resources"]["cpu"], 1.255);
    assert_eq!(projected["target_vars"]["cores"], "1.255");
    assert_eq!(projected["reason"], "state_changed");
    store
        .metadata(false)
        .unwrap()
        .unwrap()
        .retire(&next, "not_started", Stamp::now().unwrap().unix_ms)
        .unwrap();
    let projected = session
        .local_status_for(Some("timeout"), Some(&next.generation))
        .unwrap();
    assert_eq!(projected["phase"], "retired");
    assert_eq!(projected["reason"], "timeout");
    assert_eq!(projected["next_action"], "new_session");
    assert!(projected["resources"].is_null() && projected["target_vars"].is_null());
}

#[tokio::test]
async fn a_generated_id_cannot_join_or_replace_an_existing_session() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let record = selected(checking(&store, "job").identity);
    let id = &record.identity;
    let controller = controller();
    let target = target();
    let session = Session {
        store: &store,
        controller: &controller,
        target: Some(&target),
        id: id.clone(),
        operation_id: "b".repeat(32),
        service: None,
    };
    let collision = async || {
        let action = Action::Up {
            vars: BTreeMap::new(),
            generated: true,
        };
        let error = session
            .foreground(action, Streams::stdio())
            .await
            .unwrap_err();
        assert_eq!(category(&error), "session_collision");
        let outcome = session.failed(&error);
        assert!(outcome.status["resources"].is_null());
        assert!(outcome.status["target_vars"].is_null());
    };
    let owner = store.try_operation(id, true).unwrap().unwrap();
    store
        .metadata(false)
        .unwrap()
        .unwrap()
        .reserve(&record, 1)
        .unwrap();
    collision().await;
    drop(owner);
    collision().await;
    let issued = {
        let _owner = store.try_operation(id, false).unwrap().unwrap();
        let meta = store.metadata(false).unwrap().unwrap();
        assert_eq!(meta.get(id).unwrap().as_ref(), Some(&record));
        edit(&meta, &record, |next| next.phase = Phase::Creating)
    };
    collision().await;
    store
        .metadata(false)
        .unwrap()
        .unwrap()
        .retire(&issued, "create_rejected", Stamp::now().unwrap().unix_ms)
        .unwrap();
    collision().await;
    let meta = store.metadata(false).unwrap().unwrap();
    assert_eq!(
        meta.receipt(id).unwrap().unwrap().generation,
        record.generation
    );
    assert!(meta.inventory().unwrap().is_empty());
}

#[test]
fn uncertain_clock_never_grants_an_extension() {
    let stamp = Stamp::now().unwrap();
    let mut later = stamp.clone();
    later.boot_ms += 3_100;
    later.unix_ms += 2_100;
    assert_eq!(stamp.elapsed_at(&later), Some(Duration::from_millis(3_101)));
    later.unix_ms += 30_000;
    assert_eq!(stamp.elapsed_at(&later), None);
    later.unix_ms = stamp.unix_ms + 3_100;
    later.boot_id.clear();
    assert_eq!(stamp.elapsed_at(&later), None);
    assert_eq!(later.elapsed_at(&stamp), None);
}

#[test]
fn operation_is_exclusive_across_processes_and_not_inherited() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    const CHILD_ROOT: &str = "AW_GATEWAY_MODAL_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let store = fixture(Path::new(&root));
        let id = checking(&store, "one").identity;
        assert!(store.try_operation(&id, false).unwrap().is_none());
        let other = checking(&store, "two").identity;
        assert!(store.try_operation(&other, true).unwrap().is_some());
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let id = checking(&store, "one").identity;
    let held = store.try_operation(&id, true).unwrap().unwrap();
    // SAFETY: the held guard owns this descriptor.
    let flags = unsafe { libc::fcntl(held._file.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg(std::thread::current().name().unwrap())
        .env(CHILD_ROOT, dir.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        store
            .try_operation(&checking(&store, "two").identity, false)
            .unwrap()
            .is_some()
    );
    drop(held);
    assert!(store.try_operation(&id, false).unwrap().is_some());
}

#[test]
fn namespace_and_capacity_are_atomic_across_simultaneous_callers() {
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let barrier = std::sync::Barrier::new(6);
    let winners: usize = std::thread::scope(|threads| {
        let handles = (0..6)
            .map(|n| {
                let barrier = &barrier;
                let store = &store;
                threads.spawn(move || {
                    let mut record = checking(store, "job");
                    record
                        .identity
                        .context
                        .insert("tenant".into(), format!("project-{n}"));
                    barrier.wait();
                    let _op = store
                        .try_operation(&record.identity, true)
                        .unwrap()
                        .unwrap();
                    let meta = store.metadata(false).unwrap().unwrap();
                    usize::from(meta.reserve(&record, 2).is_ok())
                })
            })
            .collect::<Vec<_>>();
        handles.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert_eq!(winners, 2);
    let mut other = checking(&store, "job");
    other.identity.target = "another-builder".into();
    let _op = store.try_operation(&other.identity, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&other, 1).unwrap();
    assert_eq!(meta.inventory().unwrap().len(), 3);
}

#[test]
fn unissued_retry_has_a_fresh_generation_and_cannot_authorize_stale_work() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let old = checking(&store, "job");
    let _op = store.try_operation(&old.identity, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&old, 1).unwrap();
    meta.discard(&old).unwrap();
    let next = checking(&store, "job");
    assert_ne!(next.generation, old.generation);
    meta.reserve(&next, 1).unwrap();
    let mut stale = old.clone();
    stale.phase = Phase::Creating;
    assert!(meta.commit(&old, &mut stale).is_err());
    assert!(
        meta.retire(&old, "not_started", Stamp::now().unwrap().unix_ms)
            .is_err()
    );
    assert_eq!(meta.get(&old.identity).unwrap(), Some(next));
}

#[test]
fn stop_fences_late_id_and_receipt_survives_interrupted_retirement() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let record = checking(&store, "job");
    let id = &record.identity;
    let _op = store.try_operation(id, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&record, 1).unwrap();
    let creating = edit(&meta, &record, |r| r.phase = Phase::Creating);
    let stopped = edit(&meta, &creating, |r| {
        r.previous_phase = Some(r.phase);
        r.phase = Phase::Stopping;
    });
    let mut stale = creating.clone();
    stale.phase = Phase::Starting;
    stale.sandbox_id = Some("sb-example".into());
    assert!(meta.commit(&creating, &mut stale).is_err());
    let late = edit(&meta, &stopped, |r| r.sandbox_id = stale.sandbox_id.clone());
    let mut illegal = late.clone();
    illegal.phase = Phase::Ready;
    illegal.previous_phase = None;
    assert!(meta.commit(&late, &mut illegal).is_err());
    assert!(meta.discard(&late).is_err());
    let path = store.active(&id.key());
    let before = fs::read(&path).unwrap();
    meta.retire(&late, "user_terminated", Stamp::now().unwrap().unix_ms)
        .unwrap();
    assert!(!path.exists());
    // Simulate a crash after the receipt was synced but before the old
    // reservation was unlinked. It cannot count or execute again.
    files::write(&path, &late).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(meta.inventory().unwrap().is_empty());
    assert!(meta.get(id).unwrap().is_none());
    assert_eq!(meta.receipt(id).unwrap().unwrap().reason, "user_terminated");
    assert!(meta.reserve(&record, 1).is_err());
    assert!(meta.commit(&late, &mut illegal).is_err());
    fs::remove_file(&path).unwrap();
    fs::remove_file(store.receipt(&id.key())).unwrap();
    assert!(meta.reserve(&record, 1).is_err());
}

#[test]
fn retirement_repair_preserves_receipt_and_sealed_lock_across_seal_windows() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    for (sealed, issued) in [(false, false), (true, false), (true, true)] {
        let root = tempfile::tempdir().unwrap();
        let store = fixture(root.path());
        let record = checking(&store, "job");
        let id = &record.identity;
        let key = id.key();
        let owner = store.try_operation(id, true).unwrap().unwrap();
        let meta = store.metadata(false).unwrap().unwrap();
        meta.reserve(&record, 1).unwrap();
        // Each shape can survive a crash before the Creating commit.
        if sealed {
            meta.mark_issued(&key, true).unwrap();
        }
        if issued {
            files::create_lock(&store.issued(&key)).unwrap();
        }
        assert_eq!(meta.get(id).unwrap().as_ref(), Some(&record));
        meta.retire(&record, "not_started", Stamp::now().unwrap().unix_ms)
            .unwrap();
        let done = meta.receipt(id).unwrap().unwrap();
        let receipt_bytes = fs::read(store.receipt(&key)).unwrap();
        let lock = store.dir.join("locks").join(format!("{key}.lock"));
        let inode = lock.metadata().unwrap().ino();
        // Receipt was committed, but active and possibly issued survived.
        files::write(&store.active(&key), &record).unwrap();
        if issued {
            files::create_lock(&store.issued(&key)).unwrap();
        }
        assert_eq!(
            meta.physical_inventory().unwrap(),
            vec![(record.clone(), Some(done.clone()))]
        );
        assert!(meta.inventory().unwrap().is_empty());
        drop(meta);
        assert!(store.try_operation(id, false).unwrap().is_none());
        drop(owner);
        let repair = store.try_operation(id, false).unwrap().unwrap();
        let meta = store.metadata(false).unwrap().unwrap();
        meta.finish_retirement(&record, &done, &repair, true)
            .unwrap();
        assert!(store.active(&key).exists());
        assert_eq!(store.issued(&key).exists(), issued);
        meta.finish_retirement(&record, &done, &repair, false)
            .unwrap();
        assert!(meta.physical_inventory().unwrap().is_empty());
        assert!(!store.active(&key).exists());
        assert!(!store.issued(&key).exists());
        assert_eq!(fs::read(store.receipt(&key)).unwrap(), receipt_bytes);
        assert_eq!(lock.metadata().unwrap().ino(), inode);
        assert_eq!(lock.metadata().unwrap().len(), 1);
        assert_eq!(meta.receipt(id).unwrap(), Some(done));
        assert!(meta.reserve(&record, 1).is_err());
    }
}

#[test]
fn conflicting_files_and_changes_after_inventory_prevent_retirement_repair() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let record = checking(&store, "job");
    let id = &record.identity;
    let key = id.key();
    let op = store.try_operation(id, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&record, 1).unwrap();
    let intent = edit(&meta, &record, |r| r.phase = Phase::Creating);
    meta.retire(&intent, "create_rejected", Stamp::now().unwrap().unix_ms)
        .unwrap();
    let done = meta.receipt(id).unwrap().unwrap();
    files::write(&store.active(&key), &intent).unwrap();
    let marker = files::create_lock(&store.issued(&key)).unwrap();
    let original = fs::read(store.active(&key)).unwrap();
    for changed in [
        Receipt {
            revision: done.revision + 1,
            ..done.clone()
        },
        Receipt {
            generation: checking(&store, "other").generation,
            ..done.clone()
        },
        Receipt {
            max_lifetime_seconds: done.max_lifetime_seconds + 1,
            ..done.clone()
        },
        Receipt {
            idle_timeout_seconds: done.idle_timeout_seconds + 1,
            ..done.clone()
        },
    ] {
        files::write(&store.receipt(&key), &changed).unwrap();
        assert!(meta.physical_inventory().is_err());
        assert!(meta.finish_retirement(&intent, &done, &op, false).is_err());
    }
    files::write(&store.receipt(&key), &done).unwrap();
    marker.set_len(1).unwrap();
    assert!(meta.finish_retirement(&intent, &done, &op, false).is_err());
    marker.set_len(0).unwrap();
    meta.mark_issued(&key, false).unwrap();
    assert!(meta.finish_retirement(&intent, &done, &op, false).is_err());
    meta.mark_issued(&key, true).unwrap();
    let mut changed = intent.clone();
    changed.app_id = "ap-changed".into();
    files::write(&store.active(&key), &changed).unwrap();
    assert!(meta.finish_retirement(&intent, &done, &op, false).is_err());
    assert!(store.issued(&key).exists());
    assert_ne!(fs::read(store.active(&key)).unwrap(), original);
    assert_eq!(meta.receipt(id).unwrap(), Some(done));
}

#[test]
fn version_is_checked_before_payload_and_blocks_new_reservations() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let one = checking(&store, "one");
    let two = checking(&store, "two");
    let _one = store.try_operation(&one.identity, true).unwrap().unwrap();
    let _two = store.try_operation(&two.identity, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&one, 2).unwrap();
    let path = store.active(&one.identity.key());
    let other_version = <Record as files::Journal>::VERSION + 1;
    let payload = format!(
        r#"{{"version":{other_version},"record":{{"unknown":true}},"digest":"incompatible"}}"#
    );
    fs::write(&path, &payload).unwrap();
    for error in [
        meta.get(&one.identity).unwrap_err(),
        meta.physical_inventory().unwrap_err(),
        meta.inventory().unwrap_err(),
        meta.reserve(&two, 2).unwrap_err(),
    ] {
        let error = error.context("inspect Modal records");
        assert!(super::super::is_state_version(&error));
        assert_eq!(super::super::category(&error), "state_version");
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), payload);
    assert!(!store.active(&two.identity.key()).exists());
    let malformed = payload.replace("\"version\":", "\"version\":1,\"version\":");
    fs::write(&path, malformed).unwrap();
    assert!(!super::super::is_state_version(
        &meta.inventory().unwrap_err()
    ));
}

#[test]
fn command_ack_and_failed_delivery_cannot_be_replaced_by_another_result() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let checking = checking(&store, "job");
    let _op = store
        .try_operation(&checking.identity, true)
        .unwrap()
        .unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&checking, 1).unwrap();
    let intent = edit(&meta, &checking, |r| r.phase = Phase::Creating);
    let starting = edit(&meta, &intent, |r| {
        r.sandbox_id = Some("sb-example".into());
        r.phase = Phase::Starting;
    });
    let ready = edit(&meta, &starting, |r| r.phase = Phase::Ready);
    let executing = edit(&meta, &ready, |r| {
        r.phase = Phase::Executing;
        r.command = Some(Command {
            operation_id: "c".repeat(32),
            launch: Some("build".into()),
            process_id: None,
            acknowledged_at: None,
            timeout_seconds: 65,
            started_at: Stamp::now().unwrap(),
            delivery: Delivery::Pending,
            exit_code: None,
        });
    });
    let mut stale = executing.clone();
    stale.command.as_mut().unwrap().operation_id = "d".repeat(32);
    assert!(meta.commit(&executing, &mut stale).is_err());
    let ack = edit(&meta, &executing, |r| {
        let cmd = r.command.as_mut().unwrap();
        cmd.process_id = Some(format!("ex-{}", "e".repeat(32)));
        cmd.acknowledged_at = Some(Stamp::now().unwrap());
    });
    let interrupted = edit(&meta, &ack, |r| {
        r.command.as_mut().unwrap().delivery = Delivery::InputIncomplete
    });
    let mut forged = interrupted.clone();
    forged.phase = Phase::Ready;
    let cmd = forged.command.as_mut().unwrap();
    cmd.delivery = Delivery::Complete;
    cmd.exit_code = Some(0);
    assert!(meta.commit(&interrupted, &mut forged).is_err());
    forged.command.as_mut().unwrap().delivery = Delivery::InputIncomplete;
    meta.commit(&interrupted, &mut forged).unwrap();
    let mut changed = forged.clone();
    changed.sandbox_id = Some("sb-other".into());
    assert!(meta.commit(&forged, &mut changed).is_err());
}

fn owner_target() -> ModalTarget {
    let mut target = target();
    target.owner_profiles = Some(BTreeMap::new());
    target
}

fn owned(store: &Store, session: &str) -> Record {
    let target = owner_target();
    let selection = target.selection(&BTreeMap::new()).unwrap();
    let id = checking(store, session).identity;
    Record::new(id, &controller(), &target, &selection).unwrap()
}

/// The offline helper from the CLI suite stands in for the provider.
fn provider(root: &Path) -> ModalConfig {
    let root = root.canonicalize().unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let helper = root.join("helper");
    crate::test_support::write_executable_fixture(
        &helper,
        include_bytes!("../../../../tests/modal/helper.py"),
    );
    let profile = root.join("profile.toml");
    fs::write(&profile, "").unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
    ModalConfig {
        helper: Some(helper),
        config_file: profile,
        profile: "builder".into(),
        environment: "development".into(),
        app_id: "ap-Example".into(),
        ..controller()
    }
}

fn events(root: &Path, event: &str) -> usize {
    let log = fs::read_to_string(root.join("events")).unwrap_or_default();
    log.matches(&format!("\"event\": \"{event}\"")).count()
}

fn session<'a>(
    store: &'a Store,
    controller: &'a ModalConfig,
    target: &'a ModalTarget,
    id: &Identity,
) -> Session<'a> {
    Session {
        store,
        controller,
        target: Some(target),
        id: id.clone(),
        operation_id: crate::random::random_hex(16).unwrap(),
        service: None,
    }
}

/// Run one worker as the owner command does, with a fresh operation ID.
async fn work(
    session: &mut Session<'_>,
    record: &mut Record,
    argv: &str,
    stdout: File,
) -> Result<i32> {
    session.operation_id = crate::random::random_hex(16)?;
    let sandbox_id = record.sandbox_id.clone().unwrap();
    let argv: Vec<String> = argv.split(' ').map(String::from).collect();
    let env = BTreeMap::new();
    let job = bridge::Command {
        sandbox_id: &sandbox_id,
        argv: &argv,
        env: &env,
        cwd: "/work",
    };
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(b"input")?;
    stdin.rewind()?;
    let streams = Streams {
        stdin: Some(stdin),
        stdout: Some(stdout),
        stderr: Some(tempfile::tempfile()?),
        ..Streams::default()
    };
    session.command(record, job, streams, None).await
}

#[test]
fn an_owner_marker_is_durable_and_fixed_and_absent_from_ordinary_records() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let plain = checking(&store, "plain");
    let record = owned(&store, "job");
    assert_ne!(record.owner, owned(&store, "job").owner);
    assert!(record.matches(&controller(), &owner_target()));
    assert!(!record.matches(&controller(), &target()));
    assert!(!plain.matches(&controller(), &owner_target()));

    let _plain = store.try_operation(&plain.identity, true).unwrap().unwrap();
    let _job = store
        .try_operation(&record.identity, true)
        .unwrap()
        .unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&plain, 2).unwrap();
    meta.reserve(&record, 2).unwrap();
    let saved = |r: &Record| -> Value {
        serde_json::from_slice(&fs::read(store.active(&r.identity.key())).unwrap()).unwrap()
    };
    assert!(saved(&plain)["record"].get("owner").is_none());
    assert_eq!(saved(&record)["record"]["owner"], json!(record.owner));
    assert_eq!(meta.get(&record.identity).unwrap().as_ref(), Some(&record));
    let other = Some("b".repeat(32));
    for (old, owner) in [(&record, None), (&record, other.clone()), (&plain, other)] {
        let mut next = old.clone();
        next.phase = Phase::Creating;
        next.owner = owner;
        assert!(meta.commit(old, &mut next).is_err());
    }
    let mut invalid = record.clone();
    invalid.owner = Some("B".repeat(32));
    files::write(&store.active(&record.identity.key()), &invalid).unwrap();
    assert!(meta.get(&record.identity).is_err());
}

#[tokio::test]
async fn ordinary_commands_cannot_enter_an_owned_session_under_any_configuration() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let record = owned(&store, "job");
    let id = &record.identity;
    let (controller, owner, ordinary) = (controller(), owner_target(), target());
    let up = || Action::Up {
        vars: BTreeMap::new(),
        generated: false,
    };
    let exec = || Action::Exec {
        launch: None,
        argv: vec!["true".into()],
        cwd: "/work".into(),
        env: BTreeMap::new(),
    };
    let current = session(&store, &controller, &owner, id);
    for action in [up(), exec()] {
        let error = current
            .foreground(action, Streams::stdio())
            .await
            .unwrap_err();
        assert_eq!(category(&error), "owner_session");
    }
    assert!(!root.path().join("private").exists());

    let live = store.try_operation(id, true).unwrap().unwrap();
    store
        .metadata(false)
        .unwrap()
        .unwrap()
        .reserve(&record, 1)
        .unwrap();
    // The configuration may stop describing an owner while one is running.
    let edited = session(&store, &controller, &ordinary, id);
    for session in [&current, &edited] {
        let error = session
            .foreground(exec(), Streams::stdio())
            .await
            .unwrap_err();
        assert_eq!(category(&error), "owner_session");
        let seen = session.status().await.unwrap();
        assert_eq!(seen.exit_code, 0);
        assert_eq!(seen.status["next_action"], "wait");
        assert_eq!(seen.status["cleanup_pending"], false);
    }
    drop(live);
    for session in [&current, &edited] {
        for action in [up(), exec()] {
            let error = session
                .foreground(action, Streams::stdio())
                .await
                .unwrap_err();
            assert_eq!(category(&error), "owner_session");
            assert_eq!(session.failed(&error).status["next_action"], "stop");
        }
        let seen = session.status().await.unwrap();
        assert_eq!(seen.exit_code, 1);
        assert_eq!(seen.status["reason"], "owner_lost");
        assert_eq!(seen.status["next_action"], "stop");
        assert_eq!(seen.status["cleanup_pending"], true);
    }
    let meta = store.metadata(false).unwrap().unwrap();
    assert_eq!(meta.get(id).unwrap(), Some(record.clone()));
}

#[tokio::test]
async fn an_owner_lost_during_startup_is_stopped_and_never_resumed() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    for (point, phase) in [
        ("", Phase::Checking),
        ("before-create-id", Phase::Creating),
        ("after-create-id", Phase::Starting),
    ] {
        let root = tempfile::tempdir().unwrap();
        let store = fixture(root.path());
        let (controller, owner) = (provider(root.path()), owner_target());
        let id = checking(&store, "job").identity;
        let mut live = session(&store, &controller, &owner, &id);
        live.service = Some(tokio_util::sync::CancellationToken::new());
        let operation = store.try_operation(&id, true).unwrap().unwrap();
        let selected = owner.selection(&BTreeMap::new()).unwrap();
        let mut record = live.reserve(&operation, None, &selected).await.unwrap();
        if phase != Phase::Checking {
            fs::write(root.path().join("fault"), point).unwrap();
            let reached = async {
                while !root.path().join(point).exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! {
                _ = live.provision(&mut record) => unreachable!("the helper is paused"),
                _ = tokio::time::timeout(Duration::from_secs(10), reached) => {}
            }
            fs::write(root.path().join("fault"), "").unwrap();
        }
        drop(operation);

        let saved = || {
            let meta = store.metadata(false).unwrap().unwrap();
            meta.get(&id).unwrap()
        };
        let record = saved().unwrap();
        assert_eq!(record.phase, phase);
        // Removing the target must not strand its guest either.
        let mut later = session(&store, &controller, &owner, &id);
        later.target = None;
        let decision = later.reconcile_one(record.clone(), None, true).await;
        assert_eq!(decision.unwrap(), "would_stop");
        assert_eq!(saved().as_ref(), Some(&record));
        let decision = later.reconcile_one(record.clone(), None, false).await;
        assert_eq!(decision.unwrap(), "stopped");

        let issued = usize::from(phase != Phase::Checking);
        assert_eq!(events(root.path(), "terminate"), issued);
        assert_eq!(events(root.path(), "issued-create"), issued);
        assert_eq!(events(root.path(), "ready"), 0);
        let meta = store.metadata(false).unwrap().unwrap();
        assert!(meta.inventory().unwrap().is_empty());
        let done = meta.receipt(&id).unwrap().unwrap();
        assert_eq!(done.generation, record.generation);
    }
}

#[tokio::test]
async fn only_a_clean_worker_leaves_an_owned_guest_usable() {
    if !crate::isolated_descriptor_test() {
        return;
    }
    for (fault, argv, writable, reason, delivery, exit_code) in [
        (
            "",
            "exit 7",
            true,
            "worker_failed",
            Delivery::Complete,
            Some(7),
        ),
        (
            "",
            "early-exit",
            true,
            "input_incomplete",
            Delivery::InputIncomplete,
            Some(0),
        ),
        (
            "",
            "echo",
            false,
            "output_incomplete",
            Delivery::OutputIncomplete,
            Some(0),
        ),
        (
            "reject-exec-invalid",
            "echo",
            true,
            "invalid",
            Delivery::Rejected,
            None,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let store = fixture(root.path());
        let (controller, owner) = (provider(root.path()), owner_target());
        let id = checking(&store, "job").identity;
        let mut live = session(&store, &controller, &owner, &id);
        live.service = Some(tokio_util::sync::CancellationToken::new());
        let operation = store.try_operation(&id, true).unwrap().unwrap();
        let selected = owner.selection(&BTreeMap::new()).unwrap();
        let mut record = live.reserve(&operation, None, &selected).await.unwrap();
        live.provision(&mut record).await.unwrap();
        let sink = || tempfile::tempfile().unwrap();
        let clean = work(&mut live, &mut record, "echo", sink()).await;
        assert_eq!(clean.unwrap(), 0);
        assert_eq!(record.phase, Phase::Ready);

        fs::write(root.path().join("fault"), fault).unwrap();
        let stdout = if writable {
            sink()
        } else {
            File::open("/dev/null").unwrap()
        };
        let error = work(&mut live, &mut record, argv, stdout)
            .await
            .unwrap_err();
        assert_eq!(category(&error), reason);
        assert_eq!(record.reason.as_deref(), Some(reason));
        assert_eq!(record.phase, Phase::Executing);
        let command = record.command.as_ref().unwrap();
        assert_eq!((command.delivery, command.exit_code), (delivery, exit_code));

        // Neither another worker nor a journal edit can use this guest again.
        fs::write(root.path().join("fault"), "").unwrap();
        let failed = record.clone();
        assert!(work(&mut live, &mut record, "echo", sink()).await.is_err());
        assert_eq!(record, failed);
        assert_eq!(events(root.path(), "issued-exec"), 2);
        let mut reused = failed.clone();
        reused.phase = Phase::Ready;
        let meta = store.metadata(false).unwrap().unwrap();
        assert!(meta.commit(&failed, &mut reused).is_err());
        drop(meta);
        drop(operation);

        let ordinary = target();
        let later = session(&store, &controller, &ordinary, &id);
        let seen = later.status().await.unwrap();
        assert_eq!(seen.status["reason"], "owner_lost");
        assert_eq!(seen.status["next_action"], "stop");
        assert_eq!(seen.status["busy"], false);
        let decision = later.reconcile_one(failed, None, false).await;
        assert_eq!(decision.unwrap(), "stopped");
        assert_eq!(events(root.path(), "terminate"), 1);
        let meta = store.metadata(false).unwrap().unwrap();
        assert_eq!(
            meta.receipt(&id).unwrap().unwrap().reason,
            "user_terminated"
        );
    }
}

#[test]
fn malformed_state_and_missing_locks_fail_closed_without_recreation() {
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let record = checking(&store, "job");
    let _op = store
        .try_operation(&record.identity, true)
        .unwrap()
        .unwrap();
    let key = record.identity.key();
    let path = store.active(&key);
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&record, 1).unwrap();
    let data = fs::read_to_string(&path).unwrap();
    assert!(!data.contains("credential-canary") && !data.contains("private-profile"));
    assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o600);
    for invalid in [
        data.replace("\"version\":2", "\"version\":1"),
        data.replace("\"revision\":1", "\"revision\":2"),
        data.replace("\"context\":{}", "\"context\":{\"a\":\"b\",\"a\":\"c\"}"),
        data.replace("\"reason\":null", "\"reason\":null,\"secret\":true"),
        "x".repeat(65537),
    ] {
        fs::write(&path, invalid).unwrap();
        assert!(!is_permissions_error(&meta.inventory().unwrap_err()));
    }
    fs::write(&path, &data).unwrap();
    let other = store.active(&checking(&store, "other").identity.key());
    fs::rename(&path, &other).unwrap();
    assert!(meta.inventory().is_err());
    fs::rename(&other, &path).unwrap();
    let lock = store.dir.join("locks").join(format!("{key}.lock"));
    fs::remove_file(&lock).unwrap();
    assert!(meta.inventory().is_err());
    assert!(store.try_operation(&record.identity, true).is_err());
    assert!(!lock.exists());
    drop(meta);
    let lock = store.dir.join("metadata.lock");
    fs::remove_file(&lock).unwrap();
    assert!(store.metadata(true).is_err());
    assert!(!lock.exists());
}

#[test]
fn unsafe_paths_are_never_followed_or_repaired() {
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let record = checking(&store, "job");
    let _op = store
        .try_operation(&record.identity, true)
        .unwrap()
        .unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&record, 1).unwrap();
    let path = store.active(&record.identity.key());
    let external = dir.path().join("external");
    fs::hard_link(&path, &external).unwrap();
    assert!(is_permissions_error(
        &meta.get(&record.identity).unwrap_err()
    ));
    fs::remove_file(&path).unwrap();
    symlink(&external, &path).unwrap();
    assert!(is_permissions_error(&meta.discard(&record).unwrap_err()));
    assert!(external.exists());
    fs::remove_file(&path).unwrap();
    fs::rename(&external, &path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(is_permissions_error(
        &meta.get(&record.identity).unwrap_err()
    ));
    drop(meta);
    fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(store.metadata(true).is_err());
    assert_eq!(store.dir.metadata().unwrap().mode() & 0o777, 0o750);
    fs::rename(&store.dir, &external).unwrap();
    symlink(&external, &store.dir).unwrap();
    assert!(store.metadata(true).is_err());
}

#[test]
fn guest_mounts_cannot_cover_state_or_the_credential_via_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let user = UserContext::current().unwrap();
    let credential = dir.path().join("profiles/private.toml");
    let alias = dir.path().join("alias");
    fs::create_dir(dir.path().join("profiles")).unwrap();
    symlink("profiles", &alias).unwrap();
    assert!(check_mount(&user, &credential, &alias).is_err());
    assert!(check_mount(&user, &credential, &alias.join("private.toml")).is_err());
    assert!(check_mount(&user, &credential, &alias.join("different.toml")).is_ok());
    assert!(check_mount(&user, &credential, &user.state_dir()).is_err());
    assert!(check_mount(&user, &credential, &user.state_dir().join("modal/v1")).is_err());
    assert!(check_mount(&user, &credential, &user.state_dir().join("other")).is_ok());
}

#[test]
fn losing_an_issued_record_blocks_capacity_even_for_a_different_key() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let one = checking(&store, "one");
    let two = checking(&store, "two");
    let _first = store.try_operation(&one.identity, true).unwrap().unwrap();
    let _second = store.try_operation(&two.identity, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&one, 1).unwrap();
    let creating = edit(&meta, &one, |r| r.phase = Phase::Creating);
    assert!(meta.discard(&creating).is_err());
    fs::remove_file(store.active(&one.identity.key())).unwrap();
    assert!(meta.get(&one.identity).is_err());
    assert!(meta.inventory().is_err());
    assert!(meta.reserve(&two, 2).is_err());
}

#[test]
fn malformed_changes_keep_the_last_durable_reservation_intact() {
    let root = tempfile::tempdir().unwrap();
    let store = fixture(root.path());
    let one = checking(&store, "one");
    let _op = store.try_operation(&one.identity, true).unwrap().unwrap();
    let meta = store.metadata(false).unwrap().unwrap();
    meta.reserve(&one, 1).unwrap();
    let creating = edit(&meta, &one, |r| r.phase = Phase::Creating);
    let mut invalid = creating.clone();
    invalid.reason = Some("opaque helper error message".into());
    assert!(meta.commit(&creating, &mut invalid).is_err());
    invalid.reason = None;
    invalid.phase = Phase::Starting;
    invalid.sandbox_id = Some("unverified".into());
    assert!(meta.commit(&creating, &mut invalid).is_err());
    assert!(meta.retire(&creating, "untrusted category", 0).is_err());
    assert_eq!(meta.get(&one.identity).unwrap(), Some(creating));
}

#[test]
fn mixed_config_rejects_overlapping_static_workspaces_and_mounts_before_reservation() {
    let base = r#"
schema_version = "1"
[modal]
helper = "/test/helper"
config_file = "/test/credentials/profile"
profile = "profile"
environment = "dev"
app = "builds"
app_id = "ap-Example"
[targets.default]
image = "sample"
mode = "fixed"
name = "dev"
"#;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("gateway.toml");
    for conflict in [
        r#"workspace.path = "/test/credentials""#,
        r#"container_mounts = [{source = "{state_dir}/modal", target = "/input", mode = "ro"}]"#,
    ] {
        fs::write(&path, format!("{base}{conflict}\n")).unwrap();
        let cfg = GatewayConfig::load(&path).unwrap();
        assert!(check_config(&cfg).is_err());
        // Status and cleanup must still be able to open the same store.
        Store::new(&cfg).unwrap();
    }
}

#[test]
fn existing_shared_state_remains_readable_but_all_modal_directories_are_private() {
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let local = dir.path().join("private");
    fs::create_dir(&local).unwrap();
    fs::set_permissions(&local, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!store.has_scope().unwrap());
    assert!(store.metadata(false).unwrap().is_none());
    assert!(!local.join("modal").exists());
    assert!(store.metadata(true).unwrap().is_some());
    assert!(store.has_scope().unwrap());
    assert_eq!(local.metadata().unwrap().mode() & 0o777, 0o755);
    for path in [
        local.join("modal"),
        local.join("modal/v1"),
        store.dir.clone(),
        store.dir.join("active"),
        store.dir.join("issued"),
        store.dir.join("locks"),
        store.dir.join("receipts"),
    ] {
        assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o700);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let err = store
            .metadata(false)
            .unwrap_err()
            .context("open Modal state");
        assert!(is_permissions_error(&err));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn shared_state_must_be_a_real_directory_only_its_owner_can_modify() {
    let dir = tempfile::tempdir().unwrap();
    let store = fixture(dir.path());
    let local = dir.path().join("private");
    fs::create_dir(&local).unwrap();
    for mode in [0o770, 0o707] {
        fs::set_permissions(&local, fs::Permissions::from_mode(mode)).unwrap();
        assert!(!store.has_scope().unwrap());
        assert!(store.metadata(false).unwrap().is_none());
        assert!(is_permissions_error(&store.metadata(true).unwrap_err()));
        assert!(!local.join("modal").exists());
        assert_eq!(local.metadata().unwrap().mode() & 0o777, mode);
    }
    fs::remove_dir(&local).unwrap();
    symlink(dir.path(), &local).unwrap();
    assert!(is_permissions_error(&store.metadata(true).unwrap_err()));
    assert!(!dir.path().join("modal").exists());
}

#[tokio::test]
async fn mixed_config_rechecks_rendered_workspaces_and_mounts_before_start() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("gateway.toml");
    let profile = root.path().join("dev/profile");
    let tenant_workspace = root.path().join("{context.tenant}");
    let source = root.path().join("{session_id}");
    let workspace = root.path().join("workspace");
    for tenant in ["dev", "other"] {
        fs::create_dir(root.path().join(tenant)).unwrap();
    }
    let base = format!(
        r#"
schema_version = "1"
context_vars.tenant.required = false
[modal]
helper = "/test/helper"
config_file = {profile:?}
profile = "profile"
environment = "dev"
app = "builds"
app_id = "ap-Example"
[targets.default]
image = "sample"
mode = "ephemeral"
ephemeral_name = "worker-{{session_id}}"
stop_when_idle = true
"#
    );
    for inputs in [
        format!("workspace.path = {tenant_workspace:?}"),
        format!(
            r#"workspace.path = {workspace:?}
container_mounts = [{{source = {source:?}, target = "/input", mode = "ro"}}]"#
        ),
    ] {
        fs::write(&path, format!("{base}{inputs}\n")).unwrap();
        for (tenant, allowed) in [("dev", false), ("other", true)] {
            let cfg = GatewayConfig::load(&path).unwrap();
            check_config(&cfg).unwrap();
            let context =
                RuntimeContext::from_map(BTreeMap::from([("tenant".into(), tenant.into())]));
            let rt = crate::gateway::Runtime::from_config(
                cfg,
                Some("default"),
                Some(tenant.into()),
                false,
                None,
                context,
            )
            .await
            .unwrap();
            let prepared = rt.container_mounts_async().await;
            if allowed {
                prepared.unwrap();
            } else {
                assert!(
                    prepared
                        .unwrap_err()
                        .to_string()
                        .contains("overlaps private Modal")
                );
            }
        }
    }
    assert!(!profile.exists());
}
