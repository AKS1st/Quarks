pub mod cache;
mod catalog;
pub mod collaboration_mode_presets;
pub(crate) mod config;
mod lookup;
pub mod manager;
pub mod model_info;
pub mod model_presets;
mod originator;
pub mod test_support;

use std::sync::OnceLock;

pub use catalog::CatalogModel;
pub use catalog::ModelOrigin;
pub use codex_protocol::auth::AuthMode;
pub use config::ModelsManagerConfig;
pub use lookup::CatalogLookupPurpose;
pub use originator::ModelCatalogOriginator;

static SOURCE_BUILD_COMPATIBILITY_VERSION: OnceLock<&'static str> = OnceLock::new();

/// Set the model catalog protocol version for an embedding host built from a
/// development workspace. Published builds always use their package version.
pub fn set_source_build_compatibility_version(version: &'static str) {
    let _ = SOURCE_BUILD_COMPATIBILITY_VERSION.set(version);
}

/// Load the bundled model catalog shipped with `codex-models-manager`.
pub fn bundled_models_response()
-> std::result::Result<codex_protocol::openai_models::ModelsResponse, serde_json::Error> {
    serde_json::from_str(include_str!("../models.json"))
}

/// Convert the client version string to a whole version string (e.g. "1.2.3-alpha.4" -> "1.2.3").
pub fn client_version_to_whole() -> String {
    let package_version = format!(
        "{}.{}.{}",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    if package_version == "0.0.0"
        && let Some(version) = SOURCE_BUILD_COMPATIBILITY_VERSION.get()
    {
        return (*version).to_owned();
    }
    package_version
}
