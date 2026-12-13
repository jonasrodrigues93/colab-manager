pub mod api;
pub mod history;
pub mod manager;
pub mod secrets;
pub mod settings;
pub mod templates;
pub mod ui_home;
pub mod ui_icons;

use std::path::PathBuf;
use std::sync::Arc;

use topcoat::Result;
use topcoat::asset::{AssetBundle, RouterBuilderAssetExt};
use topcoat::context::{Cx, context};
use topcoat::router::response::{IntoResponse, Response};
use topcoat::router::{
    Body, Router, RouterBuilderDiscoverExt, Slot, href, layout, module_router, page, query_params,
    route,
};
use topcoat::runtime::{RuntimeLayer, link_attrs, prefetch_mode};
use topcoat::view::{View, view};
use topcoat_asset::{Bundler, BundlerConfig};

use crate::manager::ManagerState;
use crate::ui_home::home_page;

const STYLES_CSS: &str = include_str!("styles.css");

/// Changes whenever the stylesheet does, so browsers drop their cached copy.
fn styles_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        STYLES_CSS.hash(&mut h);
        format!("{:x}", h.finish() & 0xffff_ffff)
    })
}

/// Ensure the `assets/` bundle exists beside the executable, then load it.
pub fn ensure_asset_bundle() -> std::io::Result<AssetBundle> {
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "current executable has no parent directory",
        )
    })?;
    let assets_dir = exe_dir.join("assets");
    let manifest_path = assets_dir.join("manifest.toml");

    let needs_bundle = match (
        std::fs::metadata(&exe).and_then(|m| m.modified()),
        std::fs::metadata(&manifest_path).and_then(|m| m.modified()),
    ) {
        (Ok(exe_time), Ok(man_time)) => exe_time > man_time,
        _ => true,
    };

    if needs_bundle {
        let binary = std::fs::read(&exe)?;
        let config = BundlerConfig::new().cache_dir(assets_dir.join(".cache"));
        Bundler::new(&config)
            .bundle(&binary, &assets_dir)
            .map_err(|e| std::io::Error::other(format!("asset bundling failed: {e}")))?;
    }

    AssetBundle::load_dir(assets_dir)
}

/// Build the Topcoat router containing both the Web UI and `/api/v1/*` endpoints.
pub fn build_router(state: Arc<ManagerState>, assets: Option<AssetBundle>) -> Router {
    let mut builder = module_router!().with(state).discover();
    if let Some(bundle) = assets {
        builder = builder.assets(bundle);
    }
    builder.layer(RuntimeLayer::new()).build()
}

pub fn default_pid_file(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join("colab-managerd.pid")
}

#[layout]
async fn root_layout(cx: &Cx, slot: Slot<'_>) -> Result<impl View> {
    let mgr = context::<Arc<ManagerState>>(cx);
    let snap = mgr.snapshot().ok();
    let wd_ok = snap.as_ref().is_none_or(|s| s.watchdog.connected);
    let hb_text = match snap {
        Some(ref s) if !s.watchdog.connected => "Watchdog alert".to_owned(),
        Some(ref s) if s.auth_authenticated => {
            if let Some(ref email) = s.auth_email {
                format!("Connected · {email}")
            } else {
                "Connected".to_owned()
            }
        }
        _ => "Daemon ready".to_owned(),
    };

    let missing_secrets_count = snap
        .as_ref()
        .map(|s| s.missing_secrets.len())
        .unwrap_or(0);

    let is_home = href!(page).is_current(cx);
    let is_templates = href!(templates::page).is_current(cx);
    let is_secrets = href!(secrets::page).is_current(cx);
    let is_history = href!(history::page).is_current(cx);
    let is_settings = href!(settings::page).is_current(cx);
    let mode = prefetch_mode(cx);
    let home_attrs = link_attrs(cx, href!(page), mode);
    let templates_attrs = link_attrs(cx, href!(templates::page), mode);
    let secrets_attrs = link_attrs(cx, href!(secrets::page), mode);
    let history_attrs = link_attrs(cx, href!(history::page), mode);
    let settings_attrs = link_attrs(cx, href!(settings::page), mode);

    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <title>"colab-manager"</title>
                <link rel="preconnect" href="https://fonts.googleapis.com">
                <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin="">
                <link
                    href="https://fonts.googleapis.com/css2?family=Figtree:wght@400..700&display=swap"
                    rel="stylesheet"
                >
                <link rel="stylesheet" href=(format!("/app.css?v={}", styles_version()))>
                <script defer="" src=(href!(app_js))></script>
                topcoat::runtime::script()
            </head>
            <body>
                <header class="top">
                    <a class="logo" href=(href!(page))>
                        <i aria-hidden="true"></i>
                        "colab-manager"
                    </a>
                    <nav class="tabs" aria-label="Main">
                        <a
                            (home_attrs)
                            aria-current=(if is_home { "page" } else { "false" })
                        >
                            "Dashboard"
                        </a>
                        <a
                            (templates_attrs)
                            aria-current=(if is_templates { "page" } else { "false" })
                        >
                            "Templates"
                        </a>
                        <a
                            (secrets_attrs)
                            aria-current=(if is_secrets { "page" } else { "false" })
                        >
                            "Secrets"
                            if missing_secrets_count > 0 {
                                <span class="nav-badge">(missing_secrets_count)</span>
                            }
                        </a>
                        <a
                            (history_attrs)
                            aria-current=(if is_history { "page" } else { "false" })
                        >
                            "History"
                        </a>
                        <a
                            (settings_attrs)
                            aria-current=(if is_settings { "page" } else { "false" })
                        >
                            "Settings"
                        </a>
                    </nav>
                    <div class="top-right">
                        <span class="hb-pill" title="If this computer goes quiet for 5 minutes, open pods turn themselves off.">
                            <span class=(if wd_ok { "dot" } else { "dot warn" }) aria-hidden="true"></span>
                            <span>(hb_text)</span>
                        </span>
                        <a class="btn" href="/?deploy=1">"+ Deploy pod"</a>
                    </div>
                </header>

                <main>
                    (slot)
                </main>
            </body>
        </html>
    })
}

#[topcoat::router::query_params(error = bad_request)]
pub struct HomeQuery {
    pub deploy: Option<String>,
    pub start: Option<String>,
    /// Template to preselect in the deploy dialog.
    pub pick: Option<String>,
    /// Pod ID whose detail drawer to expand initially.
    pub pod: Option<String>,
}

#[page]
pub async fn page(cx: &Cx) -> Result<impl View> {
    let query = query_params::<HomeQuery>(cx).ok();
    let deploy_open = query
        .as_ref()
        .and_then(|q| {
            q.deploy
                .as_deref()
                .or(q.start.as_deref())
                .map(|v| v == "1" || v == "true")
        })
        .unwrap_or(false);
    let pick = query
        .as_ref()
        .and_then(|q| q.pick.clone())
        .unwrap_or_default();
    let open_pod = query.and_then(|q| q.pod.clone()).unwrap_or_default();
    let host = pod_link_host(
        topcoat::router::request::headers(cx)
            .get("host")
            .and_then(|v| v.to_str().ok()),
    );
    Ok(view! {
        home_page(
            initial_deploy_open: deploy_open,
            initial_pick: pick,
            initial_open_pod: open_pod,
            pod_host: host,
        )
    })
}

/// Host for links to pod ports: the one the browser used to reach this page
/// (so it also works when the manager runs on another machine, e.g. a NAS),
/// without its port. `localhost` becomes `127.0.0.1` because bridges listen
/// on IPv4 and browsers may resolve `localhost` to `::1`.
pub fn pod_link_host(host_header: Option<&str>) -> String {
    let raw = host_header.map(str::trim).unwrap_or_default();
    let host = if let Some(rest) = raw.strip_prefix('[') {
        // IPv6 literal: "[addr]:port"
        rest.split(']')
            .next()
            .map(|a| format!("[{a}]"))
            .unwrap_or_default()
    } else {
        match raw.rsplit_once(':') {
            Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h.to_owned(),
            _ => raw.to_owned(),
        }
    };
    match host.as_str() {
        "" | "localhost" | "[::1]" => "127.0.0.1".to_owned(),
        _ => host,
    }
}

#[cfg(test)]
mod pod_link_host_tests {
    use super::pod_link_host;

    #[test]
    fn derives_link_host_from_request_host() {
        assert_eq!(pod_link_host(Some("127.0.0.1:3840")), "127.0.0.1");
        assert_eq!(pod_link_host(Some("localhost:3840")), "127.0.0.1");
        assert_eq!(pod_link_host(Some("[::1]:3840")), "127.0.0.1");
        assert_eq!(pod_link_host(Some("nas.lan:3840")), "nas.lan");
        assert_eq!(pod_link_host(Some("192.168.1.20")), "192.168.1.20");
        assert_eq!(pod_link_host(Some("[fd00::5]:3840")), "[fd00::5]");
        assert_eq!(pod_link_host(None), "127.0.0.1");
    }
}

struct CssResponse(&'static str);

impl IntoResponse for CssResponse {
    fn into_response(self, _cx: &Cx) -> Result<Response> {
        Ok(Response::builder()
            .header("Content-Type", "text/css; charset=utf-8")
            .header("Cache-Control", "public, max-age=3600")
            .body(Body::from(self.0))?)
    }
}

#[route(GET "/app.css")]
pub async fn app_css(cx: &Cx) -> Result<CssResponse> {
    let _ = cx;
    Ok(CssResponse(STYLES_CSS))
}

struct JsResponse(&'static str);

impl IntoResponse for JsResponse {
    fn into_response(self, _cx: &Cx) -> Result<Response> {
        Ok(Response::builder()
            .header("Content-Type", "application/javascript; charset=utf-8")
            .header("Cache-Control", "public, max-age=3600")
            .body(Body::from(self.0))?)
    }
}

#[route(GET "/app.js")]
pub async fn app_js(cx: &Cx) -> Result<JsResponse> {
    let _ = cx;
    Ok(JsResponse(
        "document.addEventListener('click',function(e){var b=e.target.closest('[data-copy]');if(b&&navigator.clipboard){navigator.clipboard.writeText(b.dataset.copy);}});",
    ))
}
