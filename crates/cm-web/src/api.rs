use std::sync::Arc;

use cm_core::secrets::SecretInfo;
use cm_core::templates::ScriptKind;
use cm_core::{
    CalibrationStatus, CmError, EventKind, GpuTier, HistorySnapshot, Lease, PodRecord, PodView, SessionRecord,
    SpendingLimits, StatusSnapshot, Template,
};
use futures_core::Stream;
use futures_util::stream;
use serde::{Deserialize, Serialize};
use topcoat::Result;
use topcoat::context::{Cx, context};
use topcoat::router::content::Json;
use topcoat::router::content::sse::{Event, Sse};
use topcoat::router::error::{bad_request, not_found, see_other};
use topcoat::router::request::headers;
use topcoat::router::response::{IntoResponse, Response};
use topcoat::router::{Body, StatusCode, path_param, query_params, route};

use crate::manager::ManagerState;

path_param!(id);
path_param!(kind);
path_param!(name);

#[derive(Debug, Serialize)]
pub struct ApiErrorBody {
    pub code: String,
    pub error: String,
}

fn api_err(err: CmError) -> topcoat::Error {
    match err {
        CmError::TemplateNotFound(_)
        | CmError::PodNotFound(_)
        | CmError::SessionNotActive(_)
        | CmError::NotFound(_) => not_found().into(),
        CmError::InvalidTemplateId(msg)
        | CmError::InvalidPodId(msg)
        | CmError::Validation(msg)
        | CmError::TemplateAlreadyExists(msg)
        | CmError::PodAlreadyExists(msg)
        | CmError::SessionAlreadyActive(msg)
        | CmError::Conflict(msg) => bad_request(msg).into(),
        CmError::SecretNotFound(name) => bad_request(format!("missing secret '{name}'")).into(),
        CmError::BudgetBlocked(msg) => bad_request(format!("BUDGET_BLOCKED: {msg}")).into(),
        other => other.into(),
    }
}

fn json_error_response(http_status: StatusCode, code: &str, error: String) -> Result<Response> {
    let payload = serde_json::to_vec(&ApiErrorBody {
        code: code.to_owned(),
        error,
    })?;
    Ok(Response::builder()
        .status(http_status)
        .header("Content-Type", "application/json")
        .body(Body::from(payload))?)
}

#[derive(Debug, Deserialize)]
pub struct StartRequest {
    #[serde(default = "default_initiator")]
    pub initiator: String,
    #[serde(default)]
    pub lease_owner: Option<String>,
    #[serde(default = "default_lease_ttl")]
    pub lease_ttl_secs: u64,
    #[serde(default)]
    pub no_restore: bool,
    /// One of the template's supported GPUs (e.g. "l4"). Optional when the
    /// template supports exactly one.
    #[serde(default)]
    pub gpu: Option<String>,
}

fn default_initiator() -> String {
    "cli".to_owned()
}
fn default_lease_ttl() -> u64 {
    3600
}

#[derive(Debug, Deserialize)]
pub struct StopRequest {
    #[serde(default = "default_stop_reason")]
    pub reason: String,
}

fn default_stop_reason() -> String {
    "Stopped via API".to_owned()
}

#[derive(Debug, Deserialize)]
pub struct ExtendRequest {
    #[serde(default = "default_extend_mins")]
    pub minutes: i64,
}

fn default_extend_mins() -> i64 {
    60
}

#[derive(Debug, Deserialize)]
pub struct AcquireLeaseRequest {
    pub template_id: String,
    pub owner: String,
    #[serde(default = "default_lease_ttl")]
    pub ttl_secs: u64,
}

#[derive(Debug, Deserialize)]
pub struct RenewLeaseRequest {
    #[serde(default = "default_lease_ttl")]
    pub ttl_secs: u64,
}

#[derive(Debug, Serialize)]
pub struct LogsResponse {
    pub template_id: String,
    pub lines: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct OkResponse {
    pub ok: bool,
}

#[topcoat::router::query_params(error = bad_request)]
pub struct LogsQuery {
    pub tail: Option<usize>,
}

#[route(GET "/api/v1/health")]
pub async fn health(cx: &Cx) -> Result<Json<OkResponse>> {
    let _ = cx;
    Ok(Json(OkResponse { ok: true }))
}

#[route(GET "/api/v1/status")]
pub async fn status(cx: &Cx) -> Result<Json<StatusSnapshot>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot().map_err(api_err)?;
    Ok(Json(snap))
}

#[route(GET "/api/v1/history")]
pub async fn history(cx: &Cx) -> Result<Json<HistorySnapshot>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let hist = mgr.history_snapshot().map_err(api_err)?;
    Ok(Json(hist))
}

#[route(GET "/api/v1/templates")]
pub async fn list_templates(cx: &Cx) -> Result<Json<Vec<Template>>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let list = mgr.list_templates().map_err(api_err)?;
    Ok(Json(list))
}

#[route(GET "/api/v1/templates/{id}")]
pub async fn get_template(cx: &Cx) -> Result<Json<Template>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    let t = mgr.get_template(tid).map_err(api_err)?;
    Ok(Json(t))
}

#[route(POST "/api/v1/templates")]
pub async fn create_template(cx: &Cx, Json(template): Json<Template>) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    if mgr.get_template(&template.id).is_ok() {
        return json_error_response(
            StatusCode::CONFLICT,
            "ALREADY_EXISTS",
            format!("template '{}' already exists", template.id),
        );
    }
    let saved = mgr.upsert_template(template).map_err(api_err)?;
    Json(saved).into_response(cx)
}

#[route(PUT "/api/v1/templates/{id}")]
pub async fn update_template(
    cx: &Cx,
    Json(mut template): Json<Template>,
) -> Result<Json<Template>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx).to_owned();
    template.id = tid;
    let saved = mgr.upsert_template(template).map_err(api_err)?;
    Ok(Json(saved))
}

#[route(DELETE "/api/v1/templates/{id}")]
pub async fn delete_template(cx: &Cx) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    match mgr.remove_template(tid) {
        Ok(()) => Json(OkResponse { ok: true }).into_response(cx),
        Err(CmError::Conflict(msg)) => json_error_response(StatusCode::CONFLICT, "CONFLICT", msg),
        Err(CmError::SessionAlreadyActive(msg)) => {
            json_error_response(StatusCode::CONFLICT, "ALREADY_ACTIVE", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreatePodRequest {
    pub template_id: String,
    #[serde(default, alias = "id")]
    pub name: Option<String>,
    #[serde(default)]
    pub gpu: Option<String>,
    #[serde(default = "default_true")]
    pub start: bool,
    #[serde(default = "default_initiator")]
    pub initiator: String,
    #[serde(default)]
    pub lease_owner: Option<String>,
    #[serde(default = "default_lease_ttl")]
    pub lease_ttl_secs: u64,
    #[serde(default)]
    pub no_restore: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct DeployPodResponse {
    pub pod: PodRecord,
    pub session: Option<SessionRecord>,
}

fn parse_optional_gpu(raw: Option<&str>) -> std::result::Result<Option<GpuTier>, String> {
    match raw.map(str::trim).filter(|g| !g.is_empty()) {
        None => Ok(None),
        Some(g) => GpuTier::parse(g)
            .map(Some)
            .ok_or_else(|| format!("unknown GPU '{g}' (use t4, l4, g4, a100, h100 or cpu)")),
    }
}

#[route(GET "/api/v1/pods")]
pub async fn list_pods(cx: &Cx) -> Result<Json<Vec<PodView>>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot().map_err(api_err)?;
    Ok(Json(snap.pods))
}

#[route(GET "/api/v1/pods/{id}")]
pub async fn get_pod(cx: &Cx) -> Result<Json<PodView>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let pid = id(cx);
    let snap = mgr.snapshot().map_err(api_err)?;
    let pv = snap
        .pods
        .into_iter()
        .find(|p| p.pod.id == pid)
        .ok_or_else(not_found)?;
    Ok(Json(pv))
}

#[route(POST "/api/v1/pods")]
pub async fn create_pod(cx: &Cx, Json(req): Json<CreatePodRequest>) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let gpu = match parse_optional_gpu(req.gpu.as_deref()) {
        Ok(g) => g,
        Err(msg) => return json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg),
    };
    if req.start {
        match mgr
            .deploy_pod(
                &req.template_id,
                req.name.as_deref(),
                gpu,
                &req.initiator,
                req.lease_owner,
                req.lease_ttl_secs,
                req.no_restore,
            )
            .await
        {
            Ok((pod, session)) => Json(DeployPodResponse {
                pod,
                session: Some(session),
            })
            .into_response(cx),
            Err(CmError::BudgetBlocked(msg)) => {
                json_error_response(StatusCode::PAYMENT_REQUIRED, "BUDGET_BLOCKED", msg)
            }
            Err(CmError::PodAlreadyExists(msg)) => {
                json_error_response(StatusCode::CONFLICT, "ALREADY_EXISTS", msg)
            }
            Err(CmError::Validation(msg)) | Err(CmError::InvalidPodId(msg)) => {
                json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
            }
            Err(CmError::SecretNotFound(name)) => json_error_response(
                StatusCode::BAD_REQUEST,
                "SECRET_NOT_FOUND",
                format!("missing secret '{name}'"),
            ),
            Err(e) => Err(api_err(e)),
        }
    } else {
        match mgr.create_pod(&req.template_id, req.name.as_deref(), gpu) {
            Ok(pod) => Json(DeployPodResponse { pod, session: None }).into_response(cx),
            Err(CmError::PodAlreadyExists(msg)) => {
                json_error_response(StatusCode::CONFLICT, "ALREADY_EXISTS", msg)
            }
            Err(CmError::Validation(msg)) | Err(CmError::InvalidPodId(msg)) => {
                json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
            }
            Err(e) => Err(api_err(e)),
        }
    }
}

#[route(POST "/api/v1/pods/{id}/start")]
pub async fn pod_start(cx: &Cx, body: Option<Json<StartRequest>>) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let pid = id(cx);
    let req = body.map(|b| b.0).unwrap_or(StartRequest {
        initiator: "cli".to_owned(),
        lease_owner: None,
        lease_ttl_secs: 3600,
        no_restore: false,
        gpu: None,
    });
    let gpu = match parse_optional_gpu(req.gpu.as_deref()) {
        Ok(g) => g,
        Err(msg) => return json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg),
    };
    match mgr
        .start_pod(
            pid,
            &req.initiator,
            gpu,
            req.lease_owner,
            req.lease_ttl_secs,
            req.no_restore,
        )
        .await
    {
        Ok(sess) => Json(sess).into_response(cx),
        Err(CmError::BudgetBlocked(msg)) => {
            json_error_response(StatusCode::PAYMENT_REQUIRED, "BUDGET_BLOCKED", msg)
        }
        Err(CmError::SessionAlreadyActive(msg)) => {
            json_error_response(StatusCode::CONFLICT, "ALREADY_ACTIVE", msg)
        }
        Err(CmError::Validation(msg)) => {
            json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
        }
        Err(CmError::SecretNotFound(name)) => json_error_response(
            StatusCode::BAD_REQUEST,
            "SECRET_NOT_FOUND",
            format!("missing secret '{name}'"),
        ),
        Err(e) => Err(api_err(e)),
    }
}

#[route(POST "/api/v1/pods/{id}/stop")]
pub async fn pod_stop(cx: &Cx, body: Option<Json<StopRequest>>) -> Result<Json<SessionRecord>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let pid = id(cx);
    let req = body.map(|b| b.0).unwrap_or(StopRequest {
        reason: "Stopped via API".to_owned(),
    });
    let sess = mgr
        .stop_pod(pid, &req.reason, EventKind::You)
        .await
        .map_err(api_err)?;
    Ok(Json(sess))
}

#[route(DELETE "/api/v1/pods/{id}")]
pub async fn delete_pod(cx: &Cx) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let pid = id(cx);
    match mgr.delete_pod(pid) {
        Ok(()) => Json(OkResponse { ok: true }).into_response(cx),
        Err(CmError::Conflict(msg)) => json_error_response(StatusCode::CONFLICT, "CONFLICT", msg),
        Err(CmError::PodNotFound(msg)) => {
            json_error_response(StatusCode::NOT_FOUND, "NOT_FOUND", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[derive(Debug, Deserialize)]
pub struct ScriptRequest {
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct ScriptResponse {
    pub kind: String,
    pub content: Option<String>,
}

fn parse_script_kind(raw: &str) -> Result<ScriptKind> {
    ScriptKind::parse(raw).ok_or_else(|| {
        bad_request(format!(
            "invalid script kind '{raw}': expected install or start"
        ))
        .into()
    })
}

#[route(GET "/api/v1/templates/{id}/scripts/{kind}")]
pub async fn get_template_script(cx: &Cx) -> Result<Json<ScriptResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    let sk = parse_script_kind(kind(cx))?;
    let content = mgr.read_script(tid, sk).map_err(api_err)?;
    Ok(Json(ScriptResponse {
        kind: sk.as_str().to_owned(),
        content,
    }))
}

#[route(PUT "/api/v1/templates/{id}/scripts/{kind}")]
pub async fn put_template_script(
    cx: &Cx,
    Json(req): Json<ScriptRequest>,
) -> Result<Json<ScriptResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    let sk = parse_script_kind(kind(cx))?;
    mgr.write_script(tid, sk, &req.content).map_err(api_err)?;
    Ok(Json(ScriptResponse {
        kind: sk.as_str().to_owned(),
        content: Some(req.content),
    }))
}

#[derive(Debug, Deserialize)]
pub struct SetSecretRequest {
    pub value: String,
    #[serde(default)]
    pub templates: Option<Vec<String>>,
}

#[route(GET "/api/v1/secrets")]
pub async fn list_secrets(cx: &Cx) -> Result<Json<Vec<SecretInfo>>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let list = mgr.list_secrets().map_err(api_err)?;
    Ok(Json(list))
}

#[route(PUT "/api/v1/secrets/{name}")]
pub async fn put_secret(cx: &Cx, Json(req): Json<SetSecretRequest>) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let sec_name = name(cx);
    match mgr.set_secret_with_templates(sec_name, &req.value, req.templates) {
        Ok(()) => Ok(Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())?),
        Err(CmError::Validation(msg)) => {
            json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
        }
        Err(CmError::Keyring(msg)) => {
            json_error_response(StatusCode::INTERNAL_SERVER_ERROR, "KEYRING_ERROR", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[route(DELETE "/api/v1/secrets/{name}")]
pub async fn delete_secret(cx: &Cx) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let sec_name = name(cx);
    match mgr.delete_secret(sec_name) {
        Ok(()) => Ok(Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())?),
        Err(CmError::Validation(msg)) => {
            json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
        }
        Err(CmError::Keyring(msg)) => {
            json_error_response(StatusCode::INTERNAL_SERVER_ERROR, "KEYRING_ERROR", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[route(POST "/api/v1/sessions/{id}/up")]
pub async fn session_up(cx: &Cx, body: Option<Json<StartRequest>>) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    let req = body.map(|b| b.0).unwrap_or(StartRequest {
        initiator: "cli".to_owned(),
        lease_owner: None,
        lease_ttl_secs: 3600,
        no_restore: false,
        gpu: None,
    });
    let gpu = match req.gpu.as_deref().map(str::trim).filter(|g| !g.is_empty()) {
        None => None,
        Some(raw) => match GpuTier::parse(raw) {
            Some(g) => Some(g),
            None => {
                return json_error_response(
                    StatusCode::BAD_REQUEST,
                    "VALIDATION",
                    format!("unknown GPU '{raw}' (use t4, l4, g4, a100, h100 or cpu)"),
                );
            }
        },
    };
    match mgr
        .start_template(
            tid,
            &req.initiator,
            gpu,
            req.lease_owner,
            req.lease_ttl_secs,
            req.no_restore,
        )
        .await
    {
        Ok(sess) => Json(sess).into_response(cx),
        Err(CmError::BudgetBlocked(msg)) => {
            json_error_response(StatusCode::PAYMENT_REQUIRED, "BUDGET_BLOCKED", msg)
        }
        Err(CmError::SessionAlreadyActive(msg)) => {
            json_error_response(StatusCode::CONFLICT, "ALREADY_ACTIVE", msg)
        }
        Err(CmError::Validation(msg)) => {
            json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[derive(Debug, Serialize)]
pub struct BackupResponse {
    pub saved: bool,
    pub size_bytes: Option<u64>,
}

#[route(POST "/api/v1/sessions/{id}/backup")]
pub async fn session_backup(cx: &Cx) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    match mgr.manual_backup(tid).await {
        Ok(size_bytes) => Json(BackupResponse {
            saved: size_bytes.is_some(),
            size_bytes,
        })
        .into_response(cx),
        Err(CmError::Conflict(msg)) => {
            json_error_response(StatusCode::CONFLICT, "NO_ACTIVE_SESSION", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[derive(Debug, Deserialize)]
pub struct PullRequest {
    pub remote_path: String,
    pub local_path: String,
}

#[route(POST "/api/v1/sessions/{id}/pull")]
pub async fn session_pull(cx: &Cx, Json(req): Json<PullRequest>) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    match mgr
        .pull(tid, &req.remote_path, std::path::Path::new(&req.local_path))
        .await
    {
        Ok(res) => Json(res).into_response(cx),
        Err(CmError::Conflict(msg)) => {
            json_error_response(StatusCode::CONFLICT, "NO_ACTIVE_SESSION", msg)
        }
        Err(CmError::NotFound(msg)) => json_error_response(StatusCode::NOT_FOUND, "NOT_FOUND", msg),
        Err(CmError::Validation(msg)) => {
            json_error_response(StatusCode::BAD_REQUEST, "VALIDATION", msg)
        }
        Err(CmError::TemplateNotFound(msg)) => {
            json_error_response(StatusCode::NOT_FOUND, "TEMPLATE_NOT_FOUND", msg)
        }
        Err(e) => Err(api_err(e)),
    }
}

#[route(POST "/api/v1/sessions/{id}/down")]
pub async fn session_down(cx: &Cx, body: Option<Json<StopRequest>>) -> Result<Json<SessionRecord>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    let req = body.map(|b| b.0).unwrap_or(StopRequest {
        reason: "Stopped via API".to_owned(),
    });
    let sess = mgr
        .stop_template(tid, &req.reason, EventKind::You)
        .await
        .map_err(api_err)?;
    Ok(Json(sess))
}

#[route(POST "/api/v1/sessions/{id}/extend")]
pub async fn session_extend(
    cx: &Cx,
    body: Option<Json<ExtendRequest>>,
) -> Result<Json<SessionRecord>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx);
    let mins = body.map(|b| b.0.minutes).unwrap_or(60);
    let sess = mgr.extend_session(tid, mins).map_err(api_err)?;
    Ok(Json(sess))
}

#[route(GET "/api/v1/sessions/{id}/logs")]
pub async fn session_logs(cx: &Cx) -> Result<Json<LogsResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let tid = id(cx).to_owned();
    let tail = query_params::<LogsQuery>(cx)?.tail.unwrap_or(100);
    let lines = mgr.recent_logs(&tid, tail);
    Ok(Json(LogsResponse {
        template_id: tid,
        lines,
    }))
}

#[route(GET "/api/v1/sessions/{id}/logs/stream")]
pub async fn session_logs_stream(
    cx: &Cx,
) -> Result<Sse<impl Stream<Item = Result<Event>> + use<>>> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let tid = id(cx).to_owned();
    let (initial, rx) = mgr.subscribe_logs(&tid);

    let initial_stream = stream::iter(
        initial
            .into_iter()
            .map(|line| Ok(Event::new().event("log").data(line))),
    );
    let live_stream = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(line) => {
                    return Some((Ok(Event::new().event("log").data(line)), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });

    Ok(Sse::new(futures_util::StreamExt::chain(
        initial_stream,
        live_stream,
    )))
}

#[route(POST "/api/v1/leases")]
pub async fn acquire_lease(cx: &Cx, Json(req): Json<AcquireLeaseRequest>) -> Result<Json<Lease>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let lease = mgr
        .acquire_lease(&req.template_id, req.owner, req.ttl_secs)
        .map_err(api_err)?;
    Ok(Json(lease))
}

#[route(POST "/api/v1/leases/{id}/renew")]
pub async fn renew_lease(cx: &Cx, Json(req): Json<RenewLeaseRequest>) -> Result<Json<Lease>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let lid = id(cx);
    let lease = mgr.renew_lease(lid, req.ttl_secs).map_err(api_err)?;
    Ok(Json(lease))
}

#[route(DELETE "/api/v1/leases/{id}")]
pub async fn release_lease(cx: &Cx) -> Result<Json<OkResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let lid = id(cx);
    let removed = mgr.release_lease(lid).map_err(api_err)?;
    if !removed {
        return Err(not_found().into());
    }
    Ok(Json(OkResponse { ok: true }))
}

#[route(GET "/api/v1/limits")]
pub async fn get_limits(cx: &Cx) -> Result<Json<SpendingLimits>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let limits = mgr.db.spending_limits().map_err(api_err)?;
    Ok(Json(limits))
}

#[route(PUT "/api/v1/limits")]
pub async fn put_limits(
    cx: &Cx,
    Json(limits): Json<SpendingLimits>,
) -> Result<Json<SpendingLimits>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let saved = mgr.set_limits(limits).map_err(api_err)?;
    Ok(Json(saved))
}

#[route(POST "/api/v1/usage/refresh")]
pub async fn refresh_usage(cx: &Cx) -> Result<Json<StatusSnapshot>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    mgr.sample_usage().await;
    let snap = mgr.snapshot().map_err(api_err)?;
    Ok(Json(snap))
}

#[route(GET "/api/v1/calibration")]
pub async fn get_calibration(cx: &Cx) -> Result<Json<CalibrationStatus>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    Ok(Json(mgr.calibration_status()))
}

#[derive(Debug, Default, Deserialize)]
pub struct CalibrationRequest {
    /// Types to measure (e.g. `["t4", "h100"]`). Empty: every calibratable type.
    #[serde(default)]
    pub gpus: Vec<String>,
    /// Only types with no hardware or no cost measured yet.
    #[serde(default)]
    pub missing_only: bool,
}

#[route(POST "/api/v1/calibration")]
pub async fn start_calibration(
    cx: &Cx,
    Json(req): Json<CalibrationRequest>,
) -> Result<Json<CalibrationStatus>> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let mut gpus = Vec::new();
    for g in &req.gpus {
        match GpuTier::parse(g) {
            Some(t) => gpus.push(t),
            None => {
                return Err(api_err(CmError::Validation(format!("unknown type '{g}'"))));
            }
        }
    }
    if req.missing_only {
        let missing = mgr.unmeasured_gpus();
        gpus = if gpus.is_empty() {
            missing
        } else {
            gpus.into_iter().filter(|g| missing.contains(g)).collect()
        };
        if gpus.is_empty() {
            return Err(api_err(CmError::Validation(
                "every type is already measured".to_owned(),
            )));
        }
    }
    mgr.start_calibration(gpus).await.map_err(api_err)?;
    Ok(Json(mgr.calibration_status()))
}

#[route(POST "/api/v1/calibration/cancel")]
pub async fn cancel_calibration(cx: &Cx) -> Result<Json<CalibrationStatus>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    mgr.cancel_calibration().map_err(api_err)?;
    Ok(Json(mgr.calibration_status()))
}

#[derive(Debug, Serialize)]
pub struct AuthStartResponse {
    pub auth_url: String,
}

#[derive(Debug, Deserialize)]
pub struct AuthCompleteRequest {
    pub code: String,
}

#[derive(Debug, Serialize)]
pub struct AuthCompleteResponse {
    pub ok: bool,
    pub email: Option<String>,
    pub snapshot: StatusSnapshot,
}

#[derive(Debug, Deserialize)]
pub struct AuthImportRequest {
    pub json: String,
}

#[topcoat::router::query_params(error = bad_request)]
pub struct OAuthCallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
}

#[route(GET "/auth/login")]
pub async fn browser_auth_login(cx: &Cx) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let host = {
        headers(cx)
            .get("host")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned)
    }
    .unwrap_or_else(|| format!("{}:{}", mgr.paths.daemon_host, mgr.paths.daemon_port));
    // Google only redirects back to loopback. Reached from another machine
    // (daemon on a headless server), fall back to the copy-paste code flow.
    if !crate::is_loopback_host(Some(&host)) {
        return match mgr.begin_login(None).await {
            Ok(auth_url) => Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "text/html; charset=utf-8")
                .header("Cache-Control", "no-store")
                .body(Body::from(remote_login_page(&auth_url)))?),
            Err(e) => {
                tracing::error!("GET /auth/login (remote) failed: {e}");
                Err(api_err(e))
            }
        };
    }
    let redirect_uri = format!("http://{host}/auth/callback");
    match mgr.begin_login(Some(&redirect_uri)).await {
        Ok(auth_url) => see_other(auth_url).into_response(cx),
        Err(e) => {
            tracing::error!("GET /auth/login failed: {e}");
            Err(api_err(e))
        }
    }
}

/// Sign-in page for a daemon reached over the network: open Google's page,
/// then paste the code it shows. Posts to `/api/v1/auth/complete`.
fn remote_login_page(auth_url: &str) -> String {
    let href = auth_url
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Sign in · colab-manager</title>
<style>
body{{font:15px/1.5 system-ui,sans-serif;max-width:560px;margin:60px auto;padding:0 20px;color:#1d1d1f}}
h1{{font-size:20px;margin-bottom:6px}} ol{{padding-left:20px}} li{{margin:10px 0}}
a.btn,button{{display:inline-block;background:#1d1d1f;color:#fff;border:0;border-radius:8px;padding:9px 16px;font:inherit;text-decoration:none;cursor:pointer}}
input{{width:100%;box-sizing:border-box;padding:9px 12px;border:1px solid #ccc;border-radius:8px;font:13px ui-monospace,Menlo,monospace;margin:8px 0}}
#err{{color:#b3261e;white-space:pre-wrap}} .muted{{color:#666;font-size:13px}}
</style></head><body>
<h1>Connect your Google Colab account</h1>
<p class="muted">This daemon runs on another machine, so Google cannot send you back here automatically.</p>
<ol>
<li><a class="btn" href="{href}" target="_blank" rel="noopener">Open Google Sign-In</a></li>
<li>Approve access, then copy the authorization code Google shows.</li>
<li><form id="f"><input id="code" autocomplete="off" placeholder="Paste the authorization code" required>
<button type="submit">Connect</button></form></li>
</ol>
<p id="err"></p>
<script>
document.getElementById("f").addEventListener("submit", async (e) => {{
  e.preventDefault();
  const err = document.getElementById("err");
  err.textContent = "";
  const r = await fetch("/api/v1/auth/complete", {{
    method: "POST",
    headers: {{"Content-Type": "application/json"}},
    body: JSON.stringify({{code: document.getElementById("code").value.trim()}})
  }});
  if (r.ok) {{ location.href = "/"; return; }}
  let msg = "Sign-in failed (" + r.status + ")";
  try {{ const j = await r.json(); if (j.error) msg = j.error; }} catch (_) {{}}
  err.textContent = msg;
}});
</script>
</body></html>"#
    )
}

#[route(GET "/auth/callback")]
pub async fn browser_auth_callback(cx: &Cx) -> Result<Response> {
    let mgr = context::<Arc<ManagerState>>(cx).clone();
    let (code, state, err) = {
        let q = query_params::<OAuthCallbackQuery>(cx)?;
        (q.code.clone(), q.state.clone(), q.error.clone())
    };
    if let Some(err_msg) = err {
        tracing::error!("GET /auth/callback Google error: {err_msg}");
        return Err(bad_request(format!("Google Sign-In failed: {err_msg}")).into());
    }
    let Some(code_val) = code else {
        return Err(bad_request("missing authorization code in OAuth callback").into());
    };
    if let Err(e) = mgr.complete_login(&code_val, state.as_deref()).await {
        tracing::error!("GET /auth/callback exchange failed: {e}");
        return Err(api_err(e));
    }
    see_other("/").into_response(cx)
}

#[route(POST "/api/v1/auth/start")]
pub async fn auth_start(cx: &Cx) -> Result<Json<AuthStartResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let auth_url = mgr.begin_login(None).await.map_err(api_err)?;
    Ok(Json(AuthStartResponse { auth_url }))
}

#[route(POST "/api/v1/auth/complete")]
pub async fn auth_complete(
    cx: &Cx,
    Json(req): Json<AuthCompleteRequest>,
) -> Result<Json<AuthCompleteResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let email = mgr.complete_login(&req.code, None).await.map_err(api_err)?;
    let snapshot = mgr.snapshot().map_err(api_err)?;
    Ok(Json(AuthCompleteResponse {
        ok: true,
        email,
        snapshot,
    }))
}

#[route(POST "/api/v1/auth/import")]
pub async fn auth_import(
    cx: &Cx,
    Json(req): Json<AuthImportRequest>,
) -> Result<Json<AuthCompleteResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let email = mgr.import_credentials(&req.json).await.map_err(api_err)?;
    let snapshot = mgr.snapshot().map_err(api_err)?;
    Ok(Json(AuthCompleteResponse {
        ok: true,
        email,
        snapshot,
    }))
}

#[route(POST "/api/v1/auth/logout")]
pub async fn auth_logout(cx: &Cx) -> Result<Json<OkResponse>> {
    let mgr = context::<Arc<ManagerState>>(cx);
    mgr.logout().await.map_err(api_err)?;
    Ok(Json(OkResponse { ok: true }))
}
