//! The request and the job have different lifetimes. HTTP handlers can only
//! admit work, read its receipt, subscribe to the output or request retirement.
use super::{Admission, Error, Owner, Reply, policy, store};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

type Service = State<Arc<Owner>>;
type Caller = Extension<String>;

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let (status, reason) = match self {
            Self::Bad => (400, "invalid_request"),
            Self::Denied => (403, "forbidden"),
            Self::Missing => (404, "not_found"),
            Self::Conflict => (409, "conflict"),
            Self::Capacity => (429, "capacity"),
            Self::Expired => (410, "expired"),
            Self::Unavailable => (503, "unavailable"),
        };
        (
            StatusCode::from_u16(status).unwrap(),
            Json(json!({"error":reason})),
        )
            .into_response()
    }
}

fn header(headers: &HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    let first = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(first)
}

fn expected(headers: &HeaderMap) -> Reply<&str> {
    header(headers, header::IF_MATCH)
        .and_then(|value| value.strip_prefix('"')?.strip_suffix('"'))
        .ok_or(Error::Bad)
}

async fn authorize(State(owner): Service, mut request: Request, next: Next) -> Response {
    let Some(caller) = header(request.headers(), header::AUTHORIZATION)
        .and_then(|v| v.strip_prefix("Bearer "))
        .and_then(|token| owner.settings.authenticate(token))
    else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        )
            .into_response();
    };
    if request
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|v| v != "identity")
    {
        return Error::Bad.into_response();
    }
    request.headers_mut().remove(header::AUTHORIZATION);
    request.extensions_mut().insert(caller.to_owned());
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

pub(super) fn identifier(s: &str) -> Reply<()> {
    if !(1..=64).contains(&s.len())
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Error::Bad);
    }
    Ok(())
}

pub(super) fn key(caller: &str, id: &str) -> Reply<String> {
    identifier(id)?;
    Ok(store::key(caller, id))
}

pub(super) fn routes(owner: Arc<Owner>) -> anyhow::Result<Router> {
    let api = Router::new()
        .route("/profiles", get(profiles))
        .route("/sessions", get(inventory))
        .route(
            "/sessions/{sid}",
            axum::routing::put(create).get(status).delete(stop),
        )
        .route("/sessions/{sid}/commands", post(submit))
        .route("/sessions/{sid}/upload", post(super::transfer::upload))
        .route("/sessions/{sid}/download", post(super::transfer::download))
        .route("/sessions/{sid}/operations/{oid}", get(operation))
        .route("/sessions/{sid}/operations/{oid}/output", get(output))
        .route("/sessions/{sid}/operations/{oid}/cancel", post(cancel))
        .with_state(owner.clone())
        .layer(DefaultBodyLimit::max(64 * 1024))
        // Workspace JSON keeps Axum's 2 MiB limit. Build uploads stream separately.
        .merge(owner.workspaces.routes(&owner.cfg, &owner.settings)?)
        .fallback(|| async { Error::Missing.into_response() })
        .layer(middleware::from_fn_with_state(owner.clone(), authorize))
        .merge(owner.workspaces.terminals());
    Ok(Router::new().nest("/api/v2", api))
}

async fn profiles(State(owner): Service, Extension(caller): Caller) -> Reply<Json<Value>> {
    let settings = &owner.settings;
    let launches = owner.cfg.effective_launches()?;
    let mut out = serde_json::Map::new();
    for name in &settings.callers[&caller].profiles {
        let profile = &settings.profiles[name];
        let mut allowed = serde_json::Map::new();
        for launch in &profile.launches {
            allowed.insert(
                launch.clone(),
                json!({"vars":super::super::variable_metadata(&launches[launch].vars)}),
            );
        }
        let limits = owner.limits(&profile.target);
        let mut description = json!({
            "launches": allowed, "capabilities": profile.capabilities,
            "backend": profile.backend, "network_enabled": false,
            "max_lifetime_seconds": limits.lifetime.as_secs(),
            "idle_timeout_seconds": limits.idle.as_secs(),
            "command_timeout_seconds": limits.command.as_secs()
        });
        if let Some(target) = owner.cfg.modal_targets().get(&profile.target) {
            let selection =
                crate::gateway::ops::builder::select_resources(target, &Default::default())
                    .map_err(|_| Error::Unavailable)?;
            description["resources"] = json!(selection.resources);
        }
        out.insert(name.clone(), description);
    }
    let grant = &settings.callers[&caller];
    Ok(Json(json!({
        "profiles": out,
        "max_sessions": grant.max_sessions,
        "workspace_targets": grant.workspace_targets,
        "workspace_actions": grant.workspace_actions,
        "max_lifetime_seconds": settings.max_lifetime.as_secs(),
        "idle_timeout_seconds": settings.idle_timeout.as_secs(),
        "command_timeout_seconds": settings.command_timeout.as_secs()
    })))
}

pub(super) async fn control<T: Send + 'static>(
    f: impl FnOnce() -> Reply<T> + Send + 'static,
) -> Reply<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| Error::Unavailable)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Open {
    profile: String,
    #[serde(default)]
    backend: crate::config::PeerBackend,
}

async fn create(
    State(owner): Service,
    Extension(caller): Caller,
    Path(sid): Path<String>,
    body: Bytes,
) -> Reply<(StatusCode, Json<Value>)> {
    identifier(&sid)?;
    let Open { profile, backend } = serde_json::from_slice(&body).map_err(|_| Error::Bad)?;
    let view = control(move || owner.create(&caller, &sid, &profile, backend)).await?;
    Ok((
        if view["state"] == "starting" {
            StatusCode::ACCEPTED
        } else {
            StatusCode::OK
        },
        Json(view),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inventory {
    profile: Option<String>,
    after: Option<String>,
}

async fn inventory(
    State(owner): Service,
    Extension(caller): Caller,
    Query(query): Query<Inventory>,
) -> Reply<Json<Value>> {
    if let Some(after) = &query.after {
        identifier(after)?;
    }
    if let Some(profile) = &query.profile
        && !owner.settings.callers[&caller].profiles.contains(profile)
    {
        return Err(Error::Denied);
    }
    control(move || {
        Ok(Json(owner.inventory(
            &caller,
            query.profile.as_deref(),
            query.after.as_deref().unwrap_or_default(),
        )))
    })
    .await
}

async fn status(
    State(owner): Service,
    Extension(caller): Caller,
    Path(sid): Path<String>,
) -> Reply<Json<Value>> {
    let key = key(&caller, &sid)?;
    control(move || owner.inspect(&key, |s| Ok(Json(s.record.view())))).await
}

#[derive(Deserialize)]
struct Submit {
    instance: String,
    revision: usize,
    operation_id: String,
    #[serde(flatten)]
    command: policy::Command,
}
async fn submit(
    State(owner): Service,
    Extension(caller): Caller,
    Path(sid): Path<String>,
    body: Bytes,
) -> Reply<(StatusCode, Json<Value>)> {
    let key = key(&caller, &sid)?;
    let Submit {
        instance,
        revision,
        operation_id,
        command,
    } = serde_json::from_slice(&body).map_err(|_| Error::Bad)?;
    identifier(&operation_id)?;
    let response = control(move || {
        owner.submit(
            key,
            Admission {
                instance,
                revision,
                operation_id,
            },
            command,
        )
    })
    .await?;
    Ok((StatusCode::ACCEPTED, Json(response)))
}

async fn operation(
    State(owner): Service,
    Extension(caller): Caller,
    Path((sid, oid)): Path<(String, String)>,
) -> Reply<Json<Value>> {
    let key = key(&caller, &sid)?;
    control(move || {
        owner.inspect(&key, |s| {
            let op = s
                .record
                .operations
                .iter()
                .find(|op| op.operation_id == oid)
                .ok_or(Error::Missing)?;
            let mut result = json!(op);
            result["output"] = if s.output.as_ref().is_some_and(|(id, _)| *id == oid) {
                json!("available")
            } else if s.record.reason.as_deref() == Some("restart") {
                json!("discarded_by_restart")
            } else {
                json!("unavailable")
            };
            Ok(Json(result))
        })
    })
    .await
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct Position {
    after: u64,
    follow: bool,
}
async fn output(
    State(owner): Service,
    Extension(caller): Caller,
    Path((sid, oid)): Path<(String, String)>,
    Query(position): Query<Position>,
) -> Reply<Response> {
    let key = key(&caller, &sid)?;
    let tail = control(move || {
        owner.inspect(&key, |s| {
            if !s.record.operations.iter().any(|op| op.operation_id == oid) {
                return Err(Error::Missing);
            }
            s.output
                .as_ref()
                .filter(|(id, _)| *id == oid)
                .map(|(_, tail)| tail.clone())
                .ok_or(Error::Expired)
        })
    })
    .await?;
    Ok(tail.response(position.after, position.follow))
}

async fn end(
    owner: Arc<Owner>,
    key: String,
    headers: HeaderMap,
    op: Option<String>,
) -> Reply<(StatusCode, Json<Value>)> {
    let instance = expected(&headers)?.to_owned();
    let view = control(move || owner.stop(&key, &instance, op.as_deref())).await?;
    Ok((
        if view["cleanup_pending"] == false {
            StatusCode::OK
        } else {
            StatusCode::ACCEPTED
        },
        Json(view),
    ))
}

async fn cancel(
    State(owner): Service,
    Extension(caller): Caller,
    Path((sid, oid)): Path<(String, String)>,
    headers: HeaderMap,
) -> Reply<(StatusCode, Json<Value>)> {
    end(owner, key(&caller, &sid)?, headers, Some(oid)).await
}
async fn stop(
    State(owner): Service,
    Extension(caller): Caller,
    Path(sid): Path<String>,
    headers: HeaderMap,
) -> Reply<(StatusCode, Json<Value>)> {
    end(owner, key(&caller, &sid)?, headers, None).await
}
