use super::*;
use crate::config::GatewayConfig;
use std::fs;

mod target_resources;

const CONTROLLER: &str = r#"
[modal]
helper = "/missing/modal-helper"
config_file = "/missing/credentials.toml"
profile = "ci"
environment = "build"
app = "agent-builds"
app_id = "ap-EXAMPLE"
"#;
const TARGET: &str = r#"
[targets.builder]
kind = "modal"
mode = "ephemeral"
image = "im-EXAMPLE"
max_lifetime = "4h"

[targets.builder.resources]
cpu = 8.0
memory_mib = 16384

[targets.builder.modal]
workdir = "/work/src"
idle_timeout = "30m"
exec_timeout = "60m"
max_sandboxes = 4
"#;
const LOCAL: &str = r#"
[targets.default]
mode = "fixed"
image = "local/build"
name = "{image_slug}"
"#;
const LAUNCH: &str = r#"
[launches.build]
target = "builder"
command = ["cargo", "build"]
"#;

fn config() -> String {
    format!("schema_version = \"1\"\n{CONTROLLER}{TARGET}")
}

fn parse(source: &str) -> anyhow::Result<GatewayConfig> {
    let cfg: GatewayConfig = toml::from_str(source)?;
    cfg.validate()?;
    Ok(cfg)
}

#[test]
fn modal_is_explicit_and_never_uses_container_defaults() {
    let source = config() + "\n[target_defaults]\nstop_when_idle = true\n";
    let cfg = parse(&source).unwrap();
    assert_eq!(cfg.default_target(), None);
    assert!(cfg.effective_targets().unwrap().is_empty());
    assert!(cfg.effective_target("builder").is_err());
    let remote = &cfg.modal_targets()["builder"];
    assert_eq!(remote.max_lifetime, Duration::from_secs(14400));
    assert_eq!(remote.idle_timeout, Duration::from_secs(1800));
    assert_eq!(remote.exec_timeout, Duration::from_secs(3600));
    assert_eq!(remote.workdir, "/work/src");
    assert!(parse(&source.replace(CONTROLLER, "")).is_err());
    assert!(parse(&format!("default_target = \"builder\"\n{source}")).is_err());
    assert!(
        parse(&source.replace("builder", "default"))
            .unwrap()
            .default_target()
            .is_none()
    );

    let mixed = config() + LOCAL;
    let cfg = parse(&mixed).unwrap();
    assert_eq!(cfg.default_target(), Some("default"));
    assert_eq!(cfg.effective_targets().unwrap().len(), 1);
    assert!(parse(&mixed.replace("[targets.default]", "[targets.other]")).is_err());
    assert!(parse(&format!("default_target = \"builder\"\n{mixed}")).is_err());
    let roundtrip = parse(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(roundtrip.modal_targets(), cfg.modal_targets());
    assert_eq!(
        roundtrip.effective_target("default").unwrap().image,
        "local/build"
    );
}

#[test]
fn modal_target_has_a_closed_shape_and_requires_all_limits() {
    for field in TARGET.lines().filter(|line| line.contains(" = ")) {
        assert!(parse(&config().replace(field, "")).is_err(), "{field}");
    }
    for extra in [
        r#"ephemeral_name = "x""#,
        r#"access.method = "runtime_exec""#,
        r#"workspace.path = "/tmp""#,
        r#"session_env_inherit = ["HOME"]"#,
        "container_agent.enabled = false",
        "container_mounts = []",
        "host_steps = []",
        "stop_when_idle = false",
        "remove_on_stop = false",
        "idle_cleanup.enabled = false",
        "extra_args = []",
    ] {
        let source = config().replace(
            "[targets.builder.resources]",
            &format!("{extra}\n[targets.builder.resources]"),
        );
        let error = format!("{:#}", parse(&source).unwrap_err());
        assert!(error.contains("unknown field"), "{extra}: {error}");
    }
    assert!(parse(&(config() + "\nvolumes = []")).is_err());
    assert!(parse(&config().replace("ephemeral", "fixed")).is_err());
    assert!(parse(&config().replace("kind = \"modal\"", "kind = \"remote\"")).is_err());
    for section in ["target_defaults", "target_templates.any", "targets.default"] {
        for field in [
            "max_lifetime = \"1h\"",
            "modal.cpu = 1",
            "vars = []",
            "resources = {}",
        ] {
            let source = format!("schema_version = \"1\"\n[{section}]\n{field}");
            assert!(
                toml::from_str::<GatewayConfig>(&source).is_err(),
                "{section} {field}"
            );
        }
    }
    assert!(parse(&(config() + "\n[target_defaults]\nkind = \"container\"")).is_err());
    parse(&(config() + "\n[target_templates.any]\nkind = \"container\"")).unwrap();
    for field in ["cpu = 8", "memory_mib = 16384"] {
        assert!(parse(&(config() + "\n" + field)).is_err());
    }
}

#[test]
fn reject_invalid_controller_inputs_without_reading_files_or_echoing_proxy_values() {
    for field in CONTROLLER.lines().filter(|line| line.contains(" = ")) {
        assert_eq!(
            parse(&config().replace(field, "")).is_ok(),
            field.starts_with("helper = "),
            "{field}"
        );
    }
    for (valid, invalid) in [
        ("/missing/modal-helper", "helper"),
        ("/missing/credentials.toml", "/tmp/../file"),
        ("\"ci\"", "\"\""),
        ("\"build\"", "\"en-Example\""),
        ("\"build\"", "\"-bad\""),
        ("agent-builds", "ap-EXAMPLE"),
        ("agent-builds", "ap-1234567890abcdef123456"),
        ("agent-builds", "{workspace}"),
        ("ap-EXAMPLE", "name"),
    ] {
        assert!(
            parse(&config().replace(valid, invalid)).is_err(),
            "{invalid}"
        );
    }
    for extra in [
        "unknown = 1",
        "ca_file = \"relative\"",
        "token_secret = \"abc\"",
    ] {
        assert!(parse(&config().replace("[modal]", &format!("[modal]\n{extra}"))).is_err());
    }
    let proxy = |value: &str| {
        parse(&config().replace(
            "[modal]",
            &format!("[modal]\nproxy_url = {value:?}\nca_file = \"/missing/issuer.pem\""),
        ))
    };
    for value in [
        "http://proxy.internal",
        "http://127.0.0.1:8080/",
        "http://[::1]:3128",
    ] {
        proxy(value).unwrap();
    }
    for value in [
        "https://proxy",
        "http://",
        "http://:3128",
        "http://proxy:",
        "http://proxy:0",
        "http://proxy:65536",
        "http://proxy:service",
        "http://user:secret@proxy",
        "http://user@user:8080",
        "http://proxy:secret@proxy:8080",
        "http://proxy..",
        "http://proxy:+10",
        "http://host/path",
        "http://host?token=secret",
        "http://host#secret",
        "http://host%40proxy",
        "http://proxy//",
    ] {
        let error = format!("{:#}", proxy(value).unwrap_err());
        assert!(
            error.contains("proxy_url") && !error.contains("secret"),
            "{value}: {error}"
        );
    }
}

#[test]
fn validate_resource_ranges_integral_seconds_and_explicit_units() {
    for (field, allowed, rejected) in [
        (
            "cpu = 8.0",
            &["0.125", "1", "64.0"][..],
            &["0.12", "64.1", "nan", "inf", "-inf"][..],
        ),
        (
            "memory_mib = 16384",
            &["128", "344064"],
            &["127", "344065", "512.0"],
        ),
        ("max_sandboxes = 4", &["1"], &["0", "-1", "2.5"]),
        (
            r#"max_lifetime = "4h""#,
            &[r#""24h""#, r#""3601s""#],
            &[
                r#""24h1s""#,
                r#""86401s""#,
                r#""60m""#,
                r#""2d""#,
                r#""9999999999999999999h""#,
            ],
        ),
        (
            r#"idle_timeout = "30m""#,
            &[r#""1000ms""#, r#""1s""#],
            &[r#""1ms""#, r#""4h""#, r#""0s""#, r#""5""#],
        ),
        (
            r#"exec_timeout = "60m""#,
            &[r#""10s""#],
            &[r#""9s""#, r#""4h""#, r#""10001ms""#],
        ),
    ] {
        let (key, _) = field.split_once(" = ").unwrap();
        for value in allowed {
            parse(&config().replace(field, &format!("{key} = {value}"))).unwrap();
        }
        for value in rejected {
            assert!(
                parse(&config().replace(field, &format!("{key} = {value}"))).is_err(),
                "{key} = {value}"
            );
        }
    }
    let small = config().replace("30m", "20s").replace("60m", "10s");
    parse(&small.replace("4h", "60s")).unwrap();
    assert!(parse(&small.replace("4h", "59s")).is_err());
    for image in ["im-", "ubuntu:latest", "im-bad/id", "{image}"] {
        assert!(parse(&config().replace("im-EXAMPLE", image)).is_err());
    }
    for path in [".", "/tmp/../x", "/tmp//x", "/work/", "/{home}"] {
        assert!(parse(&config().replace("/work/src", path)).is_err());
    }
}

#[test]
fn extending_targets_cannot_change_kind_even_through_an_include() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.toml");
    let root = dir.path().join("root.toml");
    let include = dir.path().join("targets.toml");
    fs::write(&base, config()).unwrap();
    fs::write(
        &root,
        "extends = \"base.toml\"\nincludes = [\"targets.toml\"]",
    )
    .unwrap();
    fs::write(&include, "[targets.builder.resources]\ncpu = 2.0").unwrap();
    let cfg = GatewayConfig::load(&root).unwrap();
    assert_eq!(cfg.modal_targets()["builder"].public_resources()["cpu"], 2);

    fs::write(&include, "[targets.builder]\nkind = \"container\"").unwrap();
    assert!(
        GatewayConfig::load(&root)
            .unwrap_err()
            .to_string()
            .contains("cannot change kind")
    );
    fs::write(&include, "[targets.builder]\nstop_when_idle = false").unwrap();
    assert!(format!("{:#}", GatewayConfig::load(&root).unwrap_err()).contains("unknown field"));

    fs::write(
        &base,
        format!("schema_version = \"1\"\n{CONTROLLER}\n[targets.builder]\nimage = \"local/dev\""),
    )
    .unwrap();
    fs::write(&include, TARGET).unwrap();
    assert!(
        GatewayConfig::load(&root)
            .unwrap_err()
            .to_string()
            .contains("cannot change kind")
    );
    fs::write(&include, CONTROLLER).unwrap();
    assert!(
        GatewayConfig::load(&root)
            .unwrap_err()
            .to_string()
            .contains("root-only")
    );
}

#[test]
fn extends_cannot_forget_a_target_kind_through_an_intermediate_scalar() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root.toml");
    let intermediate = dir.path().join("intermediate.toml");
    fs::write(
        dir.path().join("base.toml"),
        config().replace("builder", "default"),
    )
    .unwrap();
    fs::write(&root, format!("extends = \"intermediate.toml\"\n{LOCAL}")).unwrap();
    for overwrite in ["targets = []", "targets.default = false"] {
        fs::write(
            &intermediate,
            format!("extends = \"base.toml\"\n{overwrite}"),
        )
        .unwrap();
        assert!(
            format!("{:#}", GatewayConfig::load(&root).unwrap_err())
                .contains("must remain a table")
        );
    }
}

#[test]
fn concrete_remote_launch_inherits_only_explicit_templates_and_typed_vars() {
    let source = config()
        + LOCAL
        + r#"
[launch_defaults]
target = "default"
env = { LOCAL = "{workspace}" }
command = ["local"]
[[launch_defaults.steps]]
phase = "post_ready"
location = "host"
name = "configure"
command = ["local-setup"]

[launch_templates.base]
env = { PROFILE = "{var.profile}" }
command = ["build", "{var.profile}", "{args}"]
[launch_templates.project]
use = ["base"]
allow_args = true
[launches.compile]
target = "builder"
use = ["project"]
cwd = "{var.dir}"
vars.dir = { type = "string", required = true }
vars.profile = { type = "enum", values = ["debug", "release"], default = "debug" }
[launches.local]
"#;
    let cfg = parse(&source).unwrap();
    let launch = cfg.effective_launch("compile").unwrap();
    assert!(launch.steps.is_empty());
    assert_eq!(
        launch.env,
        BTreeMap::from([("PROFILE".into(), "{var.profile}".into())])
    );
    assert_eq!(launch.command, ["build", "{var.profile}", "{args}"]);
    assert!(launch.allow_args);
    let local = cfg.effective_launch("local").unwrap();
    assert_eq!(local.env["LOCAL"], "{workspace}");
    assert_eq!(local.steps.len(), 1);
    assert!(parse(&source.replace("use = [\"project\"]", "")).is_err());
    assert!(parse(&source.replace("{var.dir}", "{var.dir}/../tmp")).is_err());
}

#[test]
fn reject_implicit_or_unsafe_remote_launches_after_composition() {
    for inherited in [
        "[launch_defaults]\ntarget = \"builder\"\n[launches.build]\ncommand = [\"make\"]",
        "[launch_templates.a]\ntarget = \"builder\"\n[launch_templates.b]\nuse = [\"a\"]\n[launches.build]\nuse = [\"b\"]\ncommand = [\"make\"]",
    ] {
        let err = parse(&(config() + "\n" + inherited)).unwrap_err();
        assert!(format!("{err:#}").contains("explicitly"));
    }
    for extra in [
        r#"env = { AW_IDENTITY_TOKEN = "forbidden" }"#,
        r#"env = { MODAL_TEST = "forbidden" }"#,
        r#"env = { TEST = "{workspace}" }"#,
        r#"cwd = "{container_home}""#,
        r#"cwd = "relative""#,
        r#"cwd = "/a/../b""#,
        r#"allow_args = true"#,
        r#"steps = [{ phase = "post_ready", location = "host", name = "setup", command = ["echo"] }]"#,
    ] {
        assert!(parse(&(config() + LAUNCH + extra)).is_err(), "{extra}");
        let via_template = format!(
            "{}\nuse = [\"base\"]\n[launch_templates.base]\n{extra}",
            config() + LAUNCH
        );
        assert!(parse(&via_template).is_err(), "via template: {extra}");
    }
    for command in [
        "{home}",
        "{uid}",
        "{workspace}",
        "{container_pid}",
        "{var.undeclared}",
        "x{args}",
    ] {
        assert!(
            parse(&(config() + &LAUNCH.replace("cargo", command))).is_err(),
            "{command}"
        );
    }
}

#[test]
fn rendered_modal_command_checks_byte_budget_and_paths_without_interpolation() {
    let env = BTreeMap::new();
    let valid = vec!["x".into(), "é".repeat(32766) + "x"];
    validate_modal_command(&valid, Some("/"), &env).unwrap();
    let invalid = vec!["x".into(), "é".repeat(32767)];
    assert!(validate_modal_command(&invalid, None, &env).is_err());
    validate_modal_command(
        &["echo".into(), "{literal}".into()],
        Some("/work/space name"),
        &env,
    )
    .unwrap();
    for cwd in ["relative", "//", "/tmp/.", "/tmp/../x", "/bad\0path"] {
        assert!(validate_modal_command(&valid, Some(cwd), &env).is_err());
    }
    for argv in [vec![], vec!["".into()], vec!["bad\0arg".into()]] {
        assert!(validate_modal_command(&argv, None, &env).is_err());
    }
    for (key, value) in [
        ("bad", "v"),
        ("AW_SCOPE", "v"),
        ("MODAL_ENVIRONMENT", "v"),
        ("VALUE", "bad\0value"),
    ] {
        let env = BTreeMap::from([(key.into(), value.into())]);
        assert!(validate_modal_command(&valid, None, &env).is_err());
    }
}

const OWNER_TARGET: &str = r#"
[targets.worker]
kind = "modal"
mode = "ephemeral"
image = "im-EXAMPLE"
max_lifetime = "2h"
owner_pty_slots = 0
resources = { cpu = 1, memory_mib = 1024 }

[targets.worker.modal]
workdir = "/work"
idle_timeout = "10m"
exec_timeout = "1h"
max_sandboxes = 1
"#;
const AGENT: &str = r#"
[targets.worker.owner_profiles.agent]
argv = ["/usr/local/bin/agent", "--stdio"]
cwd = "/work/src"
env = { HOME = "/work" }
pty = false
required = true
"#;
// The worker from the container owner example.
const ECHO: &str = r#"
[targets.worker.owner_profiles.echo]
argv = ["/bin/cat"]
cwd = "/work"
pty = false
required = true
"#;

fn owner() -> String {
    format!("schema_version = \"1\"\n{CONTROLLER}{OWNER_TARGET}{AGENT}")
}

/// Apply one edit that must take effect, then expect a refusal naming the rule.
fn refused(source: &str, from: &str, to: &str, rule: &str) {
    assert!(source.contains(from), "{from}");
    let error = format!("{:#}", parse(&source.replace(from, to)).unwrap_err());
    assert!(error.contains(rule), "{to}: {error}");
}

#[test]
fn a_modal_owner_target_carries_only_static_pipe_workers_inside_its_workdir() {
    let cfg = parse(&(owner() + TARGET)).unwrap();
    let worker = &cfg.modal_targets()["worker"];
    let profiles = worker.owner_profiles.as_ref().unwrap();
    assert_eq!(profiles.keys().collect::<Vec<_>>(), ["agent"]);
    assert_eq!(profiles["agent"].env["HOME"], "/work");
    assert_eq!(worker.owner_pty_limit(), Some(0));
    // An ordinary Modal target in the same file stays ordinary.
    let builder = &cfg.modal_targets()["builder"];
    assert_eq!(builder.owner_profiles, None);
    assert_eq!(builder.owner_pty_limit(), None);
    assert_eq!(builder.owner_profile_digests(), None);
    // The limit is optional and the directory may be the workdir itself.
    parse(&owner().replace("owner_pty_slots = 0\n", "")).unwrap();
    parse(&owner().replace("cwd = \"/work/src\"", "cwd = \"/work\"")).unwrap();

    let source = owner();
    let pipe = "pty = false\nrequired = true";
    for (from, to, rule) in [
        // No terminal, optional process or caller-supplied environment.
        (pipe, "pty = true\nrequired = false", "required pipe worker"),
        (pipe, "pty = false\nrequired = false", "owner_profiles"),
        (
            pipe,
            "allow_env = [\"LANG\"]\npty = false\nrequired = true",
            "owner_profiles",
        ),
        (
            "owner_pty_slots = 0",
            "owner_pty_slots = 1",
            "owner_pty_slots",
        ),
        (
            "owner_pty_slots = 0",
            "owner_pty_slots = 64",
            "owner_pty_slots",
        ),
        // The command, directory and environment are fixed and well formed.
        ("\"/usr/local/bin/agent\"", "\"agent\"", "owner_profiles"),
        ("cwd = \"/work/src\"", "cwd = \"/srv/src\"", "modal.workdir"),
        (
            "cwd = \"/work/src\"",
            "cwd = \"/workspace\"",
            "modal.workdir",
        ),
        (
            "cwd = \"/work/src\"",
            "cwd = \"/work/./src\"",
            "owner_profiles",
        ),
        (
            "cwd = \"/work/src\"",
            "cwd = \"/work/src/\"",
            "owner_profiles",
        ),
        (
            "HOME = \"/work\"",
            "MODAL_TOKEN_ID = \"x\"",
            "owner_profiles",
        ),
        ("HOME = \"/work\"", "AW_SCOPE = \"x\"", "owner_profiles"),
        // A profile is a named table and the set is never empty.
        (
            AGENT,
            "\n[targets.worker.owner_profiles]\n",
            "owner profiles must be nonempty",
        ),
        (
            AGENT,
            "\n[targets.worker.owner_profiles]\nagent = [[\"/bin/cat\"], \"/work\", {}, [], false, true]\n",
            "worker",
        ),
        (AGENT, "", "owner_pty_slots requires owner_profiles"),
        // The guest stays offline.
        (
            "owner_pty_slots = 0",
            "owner_pty_slots = 0\nnetwork_enabled = true",
            "network_enabled = false",
        ),
    ] {
        refused(&source, from, to, rule);
    }
    let large = format!("HOME = \"{}\"", "x".repeat(33 * 1024));
    refused(&source, "HOME = \"/work\"", &large, "fit in 32 KiB");
}

#[test]
fn modal_owner_profiles_pass_through_modal_templates_as_one_set() {
    let source = format!(
        r#"schema_version = "1"
{CONTROLLER}
[target_templates.hosted]
kind = "modal"
mode = "ephemeral"
image = "im-EXAMPLE"
max_lifetime = "2h"
owner_pty_slots = 0
resources = {{ cpu = 1, memory_mib = 1024 }}
modal = {{ workdir = "/work", idle_timeout = "10m", exec_timeout = "1h", max_sandboxes = 1 }}

[target_templates.hosted.owner_profiles.agent]
argv = ["/usr/local/bin/agent"]
cwd = "/work"
env = {{ HOME = "/work", MODE = "template" }}
pty = false
required = true

[targets.inherits]
kind = "modal"
use = ["hosted"]

[targets.replaces]
kind = "modal"
use = ["hosted"]

[targets.replaces.owner_profiles.other]
argv = ["/usr/local/bin/other"]
cwd = "/work/other"
pty = false
required = true
{TARGET}"#
    );
    let cfg = parse(&source).unwrap();
    let targets = cfg.modal_targets();
    let inherited = targets["inherits"].owner_profiles.as_ref().unwrap();
    assert_eq!(inherited["agent"].env["MODE"], "template");
    assert_eq!(targets["inherits"].owner_pty_limit(), Some(0));
    // A target's own set replaces the template's. Nothing is merged in.
    let replaced = targets["replaces"].owner_profiles.as_ref().unwrap();
    assert_eq!(replaced.keys().collect::<Vec<_>>(), ["other"]);
    assert!(replaced["other"].env.is_empty());
    // A target that names no owner template is unaffected.
    assert_eq!(targets["builder"].owner_profiles, None);

    // The effective target is checked after inheritance.
    refused(
        &source,
        "cwd = \"/work/other\"",
        "cwd = \"/srv/other\"",
        "modal.workdir",
    );
    refused(
        &source,
        "[targets.replaces]\nkind = \"modal\"",
        "[targets.replaces]\nkind = \"modal\"\nnetwork_enabled = true",
        "network_enabled = false",
    );
    // A template is held to the same rules before any target uses it.
    refused(
        &source,
        "owner_pty_slots = 0",
        "owner_pty_slots = 4",
        "owner_pty_slots",
    );
    // Owner settings never cross between container and Modal declarations.
    refused(
        &source,
        "[target_templates.hosted]\nkind = \"modal\"",
        "[target_templates.hosted]",
        "hosted",
    );
}

#[test]
fn a_modal_owner_needs_default_resources_and_cannot_back_a_launch() {
    let resources = r#"
[targets.worker.vars.cpu]
type = "enum"
values = ["2", "4"]
default = "4"

[targets.worker.resources]
cpu = "{var.cpu}"
cpu_limit = 16
memory_mib = 8192
memory_limit_mib = 32768
"#;
    let source = owner().replace("resources = { cpu = 1, memory_mib = 1024 }", "") + resources;
    let cfg = parse(&source).unwrap();
    let worker = &cfg.modal_targets()["worker"];
    let defaults = BTreeMap::from([("cpu".to_owned(), "4".to_owned())]);
    worker.selection(&defaults).unwrap();
    // The owner command offers no way to choose a resource.
    refused(
        &source,
        "default = \"4\"",
        "required = true",
        "default for resource variable \"cpu\"",
    );
    // The same variable remains a caller's choice on an ordinary target.
    parse(
        &source
            .replace(AGENT, "")
            .replace("owner_pty_slots = 0\n", "")
            .replace("default = \"4\"", "required = true"),
    )
    .unwrap();

    let launch = LAUNCH.replace("builder", "worker");
    let error = format!("{:#}", parse(&(source.clone() + &launch)).unwrap_err());
    assert!(error.contains("exclusive owner target"), "{error}");
    parse(&(source + TARGET + LAUNCH)).unwrap();
}

#[test]
fn a_profile_digest_depends_only_on_the_profile() {
    let digests = |profiles: &str| {
        let source = format!("schema_version = \"1\"\n{CONTROLLER}{OWNER_TARGET}{profiles}");
        let cfg = parse(&source).unwrap();
        cfg.modal_targets()["worker"]
            .owner_profile_digests()
            .unwrap()
    };
    let alone = digests(ECHO);
    let together = digests(&format!("{ECHO}{AGENT}"));
    assert_eq!(together.keys().collect::<Vec<_>>(), ["agent", "echo"]);
    assert_eq!(together["echo"], alone["echo"]);
    assert_ne!(together["echo"], together["agent"]);
    let changed = digests(&ECHO.replace("/bin/cat", "/bin/tee"));
    assert_ne!(changed["echo"], alone["echo"]);

    // The same worker has the same digest on a container owner target.
    #[cfg(target_os = "linux")]
    {
        let local: GatewayConfig =
            toml::from_str(include_str!("../../../examples/podman/gateway-owner.toml")).unwrap();
        let local = local
            .effective_target("sandbox")
            .unwrap()
            .owner_profile_digests()
            .unwrap();
        assert_eq!(alone["echo"], local["echo"]);
    }
}
