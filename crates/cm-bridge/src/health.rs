use std::time::Duration;

/// Poll `http://127.0.0.1:{local_port}{path}` until it returns 2xx/3xx or fails.
pub async fn check_http_health(local_port: u16, path: &str) -> bool {
    let normalized = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let url = format!("http://127.0.0.1:{local_port}{normalized}");
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()
    else {
        return false;
    };
    match client.get(url).send().await {
        Ok(resp) => resp.status().is_success() || resp.status().is_redirection(),
        Err(_) => false,
    }
}
