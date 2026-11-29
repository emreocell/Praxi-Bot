//! Shared coding-CLI detection for `bot doctor` and `bot cli status`.

use std::path::Path;

use cli_provider::DetectedCli;

/// Register the Praxi data directory so npm-global CLIs under it are on the search path.
pub fn register_data_dir(data_dir: &Path) {
    cli_provider::node_runtime::register_data_dir(data_dir);
}

/// Detect installed coding CLIs the same way `bot doctor` does.
///
/// Do not change the process working directory before this call: the search rules
/// treat programs under the home folder differently when `cwd` is that home.
pub async fn detect_coding_clis(data_dir: &Path) -> Result<Vec<DetectedCli>, String> {
    register_data_dir(data_dir);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        cli_provider::Detector::new().detect(true),
    )
    .await
    .map_err(|_| "Checking the coding CLIs took too long. Try again.".to_owned())
}
