pub mod generate_region_parents;
pub mod health_check;
pub mod sync_regions;

use crate::config::Config;

pub(crate) async fn notify(
    config: &Config,
    title: &str,
    message: String,
    priority: Option<&str>,
) -> Result<(), String> {
    let Some(topic) = &config.system_alerts_ntfy_topic else {
        tracing::warn!("SYSTEM_ALERTS_NTFY_TOPIC not set, skipping notification");
        return Ok(());
    };
    let mut request = reqwest::Client::new()
        .post(format!("https://ntfy.sh/{topic}"))
        .header("Title", title)
        .body(message);
    if let Some(priority) = priority {
        request = request.header("Priority", priority);
    }
    let response = request.send().await.map_err(|err| err.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "ntfy request failed: {}",
            response.status().canonical_reason().unwrap_or("")
        ));
    }
    Ok(())
}
