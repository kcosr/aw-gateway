//! Each command selects one endpoint and one profile. A transport failure
//! never causes a second submission, even when admission is still unknown.
use super::{net, web};
use crate::{
    cli::{GatewayCommand, LaunchCommand},
    config::{GatewayConfig, PeerBackend},
    context::RuntimeContext,
};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    body::{self, Body},
    http::{Method, Request, StatusCode},
    response::Response,
};
use clap::Parser;
use futures_util::TryStreamExt;
use serde_json::{Value, json};
use std::{ffi::OsString, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::io::StreamReader;
use zeroize::Zeroizing;

type Command = GatewayCommand;
const CONTROL_LIMIT: usize = 512 * 1024;

#[derive(Parser)]
#[command(name = "aw-gateway launch", no_binary_name = true)]
struct Launch {
    name: String,
    #[arg(long)]
    peer: String,
    #[arg(long)]
    session_id: String,
    #[arg(long)]
    operation_id: Option<String>,
    #[arg(long = "var", value_name = "NAME=VALUE")]
    vars: Vec<String>,
    #[arg(long)]
    detach: bool,
    #[arg(long, requires = "detach")]
    json: bool,
}

fn peer_launch(args: &[OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| a.as_os_str() != "--")
        .any(|a| a == "--peer" || a.to_str().is_some_and(|s| s.starts_with("--peer=")))
}

pub(in crate::gateway) fn is_remote(cfg: &GatewayConfig, command: Option<&Command>) -> bool {
    let Some(command) = command else { return false };
    let target = match command {
        Command::Up(a) => &a.target,
        Command::Status(a) => &a.target,
        Command::Run(a) => &a.target,
        Command::Stop(a) => &a.target,
        Command::Launch(LaunchCommand::Run(args)) => return peer_launch(args),
        Command::Logs { .. } | Command::Cancel(_) => return true,
        _ => return false,
    };
    target
        .as_ref()
        .is_some_and(|t| cfg.targets.peers.contains_key(t))
}

pub(in crate::gateway) async fn client_request(
    cfg: &GatewayConfig,
    target: &str,
    request: Request<Body>,
) -> Result<Response> {
    let peer = cfg
        .targets
        .peers
        .get(target)
        .context("expected a peer target")?;
    let token = Zeroizing::new(crate::gateway::identity::read_control_token_file(
        &peer.token_file,
    )?);
    net::request(
        &peer.endpoint,
        &token,
        peer.trust,
        peer.ca_file.as_deref(),
        request,
    )
    .await
    .with_context(|| format!("contact peer {target:?}"))
}

fn id(id: &str) -> Result<&str> {
    web::identifier(id).map_err(|_| anyhow::anyhow!("invalid peer identifier"))?;
    Ok(id)
}

pub(in crate::gateway) async fn read_frame<R: AsyncRead + Unpin>(
    input: &mut R,
) -> Result<(u8, u64, Vec<u8>)> {
    let kind = input.read_u8().await?;
    let offset = input.read_u64().await?;
    let len = input.read_u32().await? as usize;
    ensure!(len <= 65536, "oversized peer frame");
    let mut payload = vec![0; len];
    input.read_exact(&mut payload).await?;
    Ok((kind, offset, payload))
}

struct Session<'a> {
    cfg: &'a GatewayConfig,
    target: &'a str,
    profile: &'a str,
    backend: PeerBackend,
    path: String,
}

/// What opens a session: the profile, and the backend this target is configured for.
fn opening(profile: &str, backend: PeerBackend) -> Value {
    json!({"profile":profile,"backend":backend})
}

/// Check where the server says the session runs before anything is sent to it.
/// A view that does not say is refused.
fn agreed(view: &Value, expected: PeerBackend) -> Result<()> {
    let actual = view["backend"]
        .as_str()
        .context("the peer did not say where this session runs")?;
    ensure!(
        actual == expected.as_str(),
        "the peer runs this session on {actual:?}, but this target is configured for {:?}. Nothing was sent.",
        expected.as_str()
    );
    Ok(())
}

async fn response_json(response: Response) -> Result<Value> {
    let status = response.status();
    ensure!(status.is_success(), "peer returned HTTP {status}");
    let bytes = tokio::time::timeout(
        Duration::from_secs(15),
        body::to_bytes(response.into_body(), CONTROL_LIMIT),
    )
    .await??;
    serde_json::from_slice(&bytes).context("invalid peer response")
}

impl<'a> Session<'a> {
    fn new(cfg: &'a GatewayConfig, target: &str, sid: &str) -> Result<Self> {
        let (target, peer) = cfg
            .targets
            .peers
            .get_key_value(target)
            .context("expected a configured peer")?;
        let profile = &peer.profile;
        Ok(Self {
            cfg,
            target,
            profile,
            backend: peer.backend,
            path: format!("/api/v2/sessions/{}", id(sid)?),
        })
    }
    async fn request(&self, request: Request<Body>) -> Result<Response> {
        client_request(self.cfg, self.target, request).await
    }
    async fn get(&self, path: &str) -> Result<Value> {
        response_json(
            self.request(Request::get(path).body(Body::empty())?)
                .await?,
        )
        .await
    }
    async fn json(&self, method: Method, suffix: &str, body: Value) -> Result<Value> {
        let request = Request::builder()
            .method(method)
            .uri(format!("{}{suffix}", self.path))
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&body)?))?;
        response_json(self.request(request).await?).await
    }
    async fn view(&self) -> Result<Value> {
        let view = self.get(&self.path).await?;
        ensure!(
            view["profile"] == self.profile,
            "peer session belongs to a different profile"
        );
        Ok(view)
    }
    async fn admission(&self, operation: Option<&str>) -> Result<Value> {
        let operation = match operation {
            Some(o) => id(o)?.to_owned(),
            None => crate::random::random_hex(16)?,
        };
        let view = self.view().await?;
        // Commands and copies start here. Status and stop stay possible either way.
        agreed(&view, self.backend)?;
        ensure!(
            view["state"] == "ready",
            "session is not ready for new work"
        );
        let instance = view["instance"]
            .as_str()
            .context("missing session instance")?;
        let revision = view["revision"]
            .as_u64()
            .context("missing session revision")?;
        eprintln!(
            "peer={} session={} operation={} revision={revision}",
            self.target,
            self.sid(),
            operation
        );
        Ok(json!({"instance":instance,"revision":revision,"operation_id":operation}))
    }
    fn sid(&self) -> &str {
        self.path.rsplit('/').next().unwrap()
    }

    async fn open(&self) -> Result<Value> {
        let mut view = self
            .json(Method::PUT, "", opening(self.profile, self.backend))
            .await?;
        agreed(&view, self.backend)?;
        while view["state"] == "starting" {
            tokio::time::sleep(Duration::from_millis(250)).await;
            view = self.view().await?;
        }
        agreed(&view, self.backend)?;
        ensure!(
            view["state"] == "ready" || view["state"] == "busy",
            "peer session unavailable, check status for {}",
            self.sid()
        );
        Ok(view)
    }

    async fn discard(&self, operation: Option<&str>) -> Result<Value> {
        let view = self.view().await?;
        let instance = id(view["instance"].as_str().context("missing peer instance")?)?;
        let builder = match operation {
            Some(op) => {
                eprintln!("Cancelling this operation discards the guest and all its files.");
                Request::post(format!("{}/operations/{}/cancel", self.path, id(op)?))
            }
            None => Request::delete(&self.path),
        };
        let request = builder
            .header("if-match", format!("\"{instance}\""))
            .body(Body::empty())?;
        let mut view = response_json(self.request(request).await?).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while view["state"] == "closing" && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            view = self.view().await?;
        }
        ensure!(
            view["state"] == "terminated",
            "removal still pending, check status before continuing"
        );
        Ok(view)
    }

    async fn submit(&self, op: Option<&str>, command: Value, detach: bool) -> Result<i32> {
        let mut body = self.admission(op).await?;
        let operation = body["operation_id"].as_str().unwrap().to_owned();
        body.as_object_mut()
            .unwrap()
            .extend(command.as_object().unwrap().clone());
        let result = self
            .json(Method::POST, "/commands", body)
            .await
            .context("submission not confirmed, check the original operation ID before retrying")?;
        ensure!(result["operation_id"] == operation, "mismatched admission");
        if detach {
            println!("{result}");
            return Ok(0);
        }
        self.observe(&operation, 0, true).await
    }

    async fn observe(&self, op: &str, after: u64, follow: bool) -> Result<i32> {
        let path = format!("{}/operations/{}", self.path, id(op)?);
        let mut cursor = after;
        tokio::select! {
            result=self.stream(&path,follow,&mut cursor)=>{
                if let Err(error)=result {
                    eprintln!("Incomplete output from session={} operation={op} after={cursor}",self.sid());
                    if let Ok(status)=self.get(&path).await {eprintln!("Saved operation status: {status}");}
                    return Err(error);
                }
                result
            },
            _=tokio::signal::ctrl_c()=>{
                eprintln!("Stopped following session={} operation={op} after={cursor}. The command was not cancelled.",self.sid());
                Ok(130)
            }
        }
    }

    async fn stream(&self, path: &str, follow: bool, cursor: &mut u64) -> Result<i32> {
        let url = format!("{path}/output?after={cursor}&follow={follow}");
        let response = self.request(Request::get(url).body(Body::empty())?).await?;
        if response.status() == StatusCode::GONE {
            let bytes = body::to_bytes(response.into_body(), 1024).await?;
            return Err(gap(&bytes));
        }
        ensure!(
            response.status() == StatusCode::OK,
            "peer follow failed with HTTP {}",
            response.status()
        );
        let mut reader = StreamReader::new(
            response
                .into_body()
                .into_data_stream()
                .map_err(std::io::Error::other),
        );
        let mut out = tokio::io::stdout();
        let mut err = tokio::io::stderr();
        loop {
            let (kind, offset, data) =
                tokio::time::timeout(Duration::from_secs(45), read_frame(&mut reader)).await??;
            if kind == 5 {
                return Err(gap(&data));
            }
            ensure!(offset == *cursor, "peer output skipped bytes");
            match kind {
                1 | 2 if !data.is_empty() => {
                    if kind == 1 {
                        out.write_all(&data).await?;
                        out.flush().await?;
                    } else {
                        err.write_all(&data).await?;
                        err.flush().await?;
                    }
                    *cursor = cursor
                        .checked_add(data.len() as u64)
                        .context("output offset overflow")?;
                }
                3 if data.is_empty() => {}
                4 => {
                    let status: Value = serde_json::from_slice(&data)?;
                    ensure!(
                        status["status"] == "exited",
                        "operation did not exit normally"
                    );
                    let code = status["exit_code"]
                        .as_u64()
                        .filter(|c| *c <= 255)
                        .context("invalid exit code")?;
                    return Ok(code as i32);
                }
                6 if !follow && data.is_empty() => return Ok(0),
                _ => bail!("malformed output frame"),
            }
        }
    }
}

fn gap(data: &[u8]) -> anyhow::Error {
    if let Ok(v) = serde_json::from_slice::<Value>(data)
        && let Some(base) = v["base"].as_u64()
    {
        return anyhow::anyhow!(
            "earlier output was evicted, request the remaining output with --after {base}"
        );
    }
    anyhow::anyhow!("output no longer available")
}

pub(in crate::gateway) async fn client_admission(
    cfg: &GatewayConfig,
    target: &str,
    sid: &str,
) -> Result<Value> {
    Session::new(cfg, target, sid)?.admission(None).await
}

async fn launch(cfg: &GatewayConfig, args: Launch) -> Result<i32> {
    let session = Session::new(cfg, &args.peer, &args.session_id)?;
    let mut vars = serde_json::Map::new();
    if !args.vars.is_empty() {
        let profiles = session.get("/api/v2/profiles").await?;
        let definitions = &profiles["profiles"][session.profile]["launches"][&args.name]["vars"];
        for pair in args.vars {
            let (name, value) = pair.split_once('=').context("expected --var NAME=VALUE")?;
            let value = match definitions[name]["type"].as_str() {
                Some("enum") => Value::String(value.into()),
                Some("boolean") => Value::Bool(value.parse().context("expected true or false")?),
                _ => bail!("launch or variable is not exported"),
            };
            ensure!(
                vars.insert(name.to_owned(), value).is_none(),
                "duplicate launch variable"
            );
        }
    }
    let request = json!({"launch":{"name":args.name,"vars":vars}});
    session
        .submit(args.operation_id.as_deref(), request, args.detach)
        .await
}

async fn inventory(cfg: &GatewayConfig, target: &str) -> Result<Value> {
    let peer = &cfg.targets.peers[target];
    let mut sessions = Vec::new();
    let mut after = String::new();
    loop {
        let mut path = format!("/api/v2/sessions?profile={}", peer.profile);
        if !after.is_empty() {
            path.push_str("&after=");
            path.push_str(&after);
        }
        let request = Request::get(path).body(Body::empty())?;
        let page = response_json(client_request(cfg, target, request).await?).await?;
        let rows = page["sessions"]
            .as_array()
            .context("missing peer inventory")?;
        ensure!(
            rows.len() <= super::SESSION_PAGE
                && sessions.len() + rows.len() <= super::store::MAX_IDS,
            "invalid peer inventory size"
        );
        for row in rows {
            let sid = id(row["session_id"].as_str().context("missing session ID")?)?;
            ensure!(
                sid > after.as_str() && row["profile"] == peer.profile,
                "unexpected session in peer inventory"
            );
            after = sid.to_owned();
            sessions.push(row.clone());
        }
        if page
            .get("next")
            .context("missing peer inventory cursor")?
            .is_null()
        {
            return Ok(json!({"sessions":sessions}));
        }
        ensure!(
            !rows.is_empty() && page["next"] == after,
            "invalid peer inventory cursor"
        );
    }
}

// Select peers only for explicit CLI destinations. The local operation
// resolver and SSH command parser cannot turn an action into forwarding.
pub(in crate::gateway) async fn dispatch(
    cfg: &GatewayConfig,
    command: Option<&Command>,
    context: &RuntimeContext,
) -> Result<Option<i32>> {
    if !is_remote(cfg, command) {
        match command {
            Some(Command::Status(a)) if a.operation_id.is_some() => {
                bail!("--operation-id requires a peer")
            }
            Some(Command::Run(a)) if a.operation_id.is_some() || a.detach || a.json => {
                bail!("--operation-id, --detach and --json require a peer")
            }
            _ => return Ok(None),
        }
    }
    ensure!(context.is_empty(), "peer commands do not accept context");
    let session = |target: &Option<String>, sid: &Option<String>| {
        let target = target.as_ref().context("peer target required")?;
        let sid = sid.as_deref().context("peer requires --session-id")?;
        Session::new(cfg, target, sid)
    };
    let result = match command.context("peer command required")? {
        Command::Up(a) => {
            ensure!(
                a.vars.is_empty(),
                "peer creation uses the server's resource limits"
            );
            let sid = match &a.session_id {
                Some(s) => s.clone(),
                None => crate::random::random_hex(16)?,
            };
            let target = a.target.as_deref().context("missing peer")?;
            let session = Session::new(cfg, target, &sid)?;
            eprintln!("peer={target} session={sid}");
            if session.backend != PeerBackend::default() {
                eprintln!(
                    "backend={}: files and commands for this session leave the peer's own host",
                    session.backend.as_str()
                );
            }
            tokio::time::timeout(Duration::from_secs(90), session.open())
                .await
                .context("startup still unconfirmed, check the same session ID")??
        }
        Command::Status(a) if a.all => {
            ensure!(
                a.session_id.is_none() && a.operation_id.is_none(),
                "--all cannot select one session or operation"
            );
            inventory(cfg, a.target.as_deref().context("missing peer")?).await?
        }
        Command::Status(a) => {
            let session = session(&a.target, &a.session_id)?;
            let view = session.view().await?;
            if let Some(op) = &a.operation_id {
                session
                    .get(&format!("{}/operations/{}", session.path, id(op)?))
                    .await?
            } else {
                view
            }
        }
        Command::Stop(a) => session(&a.target, &a.session_id)?.discard(None).await?,
        Command::Cancel(a) => {
            Session::new(cfg, &a.target, &a.session_id)?
                .discard(Some(&a.operation_id))
                .await?
        }
        Command::Logs {
            operation: a,
            after,
            follow,
        } => {
            let s = Session::new(cfg, &a.target, &a.session_id)?;
            s.view().await?;
            return s.observe(&a.operation_id, *after, *follow).await.map(Some);
        }
        Command::Run(a) => {
            ensure!(
                !a.command.is_empty(),
                "run requires a guest command after --"
            );
            let mut body = json!({"argv":a.command});
            if let Some(cwd) = &a.cwd {
                body["cwd"] = json!(cwd);
            }
            return session(&a.target, &a.session_id)?
                .submit(a.operation_id.as_deref(), body, a.detach)
                .await
                .map(Some);
        }
        Command::Launch(LaunchCommand::Run(args)) => {
            return launch(cfg, Launch::try_parse_from(args)?).await.map(Some);
        }
        _ => bail!("unsupported peer operation"),
    };
    println!("{result}");
    Ok(Some(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_with_the_configured_backend_and_refuses_a_server_that_runs_another() {
        assert_eq!(
            opening("checks", PeerBackend::Podman),
            json!({"profile":"checks","backend":"podman"})
        );
        assert_eq!(
            opening("checks", PeerBackend::Modal),
            json!({"profile":"checks","backend":"modal"})
        );
        for (view, expected, agrees) in [
            (json!({"state":"ready"}), PeerBackend::Podman, false),
            (json!({"backend":"podman"}), PeerBackend::Podman, true),
            (json!({"backend":"modal"}), PeerBackend::Modal, true),
            (json!({"backend":"modal"}), PeerBackend::Podman, false),
            (json!({"backend":"podman"}), PeerBackend::Modal, false),
            (json!({"state":"ready"}), PeerBackend::Modal, false),
            (json!({"backend":"Modal"}), PeerBackend::Modal, false),
            (json!({"backend":null}), PeerBackend::Podman, false),
            (json!({"backend":["modal"]}), PeerBackend::Modal, false),
        ] {
            assert_eq!(
                agreed(&view, expected).is_ok(),
                agrees,
                "{view} for {expected:?}"
            );
        }
        let refusal = agreed(&json!({"backend":"modal"}), PeerBackend::Podman).unwrap_err();
        assert!(
            refusal.to_string().contains("\"modal\"") && refusal.to_string().contains("\"podman\"")
        );
    }
}
