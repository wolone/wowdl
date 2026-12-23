//! Shared product metadata, keyring, and install configuration helpers.

use std::{path::PathBuf, sync::Arc};

use cascette_crypto::{TactKey, TactKeyProvider, TactKeyStore};
use cascette_formats::config::KeyringConfig;
use cascette_protocol::{CdnClient, CdnEndpoint, RibbitTactClient};
use tracing::{debug, warn};

use crate::config::{InstallConfig, TagQuery};
use crate::error::{InstallationError, InstallationResult};

/// Metadata resolved from Ribbit for a product in a given region.
pub struct ProductMetadata {
    /// Build config hash (hex).
    pub build_config: String,
    /// CDN config hash (hex).
    pub cdn_config: String,
    /// CDN path (e.g., "tpr/wow").
    pub cdn_path: String,
    /// Resolved CDN endpoints in priority order.
    pub endpoints: Vec<CdnEndpoint>,
    /// Human-readable version string (e.g., "1.15.7.63696").
    pub version_name: String,
    /// Build ID.
    pub build_id: String,
    /// Keyring config hash from Ribbit (optional, not all products have one).
    pub keyring_hash: Option<String>,
    /// Product config hash from Ribbit (optional, newer builds only).
    /// Points to a JSON file on CDN at `{ConfigPath}/{hash[0:2]}/{hash[2:4]}/{hash}`.
    pub product_config_hash: Option<String>,
    /// CDN config path for product config JSON files (e.g., "tpr/configs/data").
    /// Extracted from the `ConfigPath` column in the CDNs BPSV response.
    pub config_path: Option<String>,
}

/// Resolve product build, CDN configuration and endpoints.
/// Callers may apply a timeout around this query.
/// The first version row is used when the requested region is absent for
/// compatibility with the legacy agent.
pub async fn resolve_product_metadata(
    ribbit: &RibbitTactClient,
    product: &str,
    region: &str,
    cdn_overrides: Option<&[CdnEndpoint]>,
) -> InstallationResult<ProductMetadata> {
    // Query versions
    let versions_endpoint = format!("v1/products/{product}/versions");
    let versions = ribbit.query(&versions_endpoint).await?;

    // Find the row matching the requested region.
    // Use get_raw_by_name() throughout because the v2 BPSV response declares
    // typed fields (e.g. BuildConfig!HEX:16) which parse into BpsvValue::Hex,
    // not BpsvValue::String. The raw accessor returns the unparsed string for
    // any field type.
    let version_row = versions
        .rows()
        .iter()
        .find(|row| {
            row.get_raw_by_name("Region", versions.schema())
                .is_some_and(|r| r.eq_ignore_ascii_case(region))
        })
        .or_else(|| versions.rows().first())
        .ok_or_else(|| {
            InstallationError::InvalidConfig(format!("no version data for product {product}"))
        })?;

    let build_config = version_row
        .get_raw_by_name("BuildConfig", versions.schema())
        .ok_or_else(|| InstallationError::InvalidConfig("missing BuildConfig field".to_string()))?
        .to_string();

    let cdn_config = version_row
        .get_raw_by_name("CDNConfig", versions.schema())
        .ok_or_else(|| InstallationError::InvalidConfig("missing CDNConfig field".to_string()))?
        .to_string();

    let version_name = version_row
        .get_raw_by_name("VersionsName", versions.schema())
        .unwrap_or("unknown")
        .to_string();

    let build_id = version_row
        .get_raw_by_name("BuildId", versions.schema())
        .unwrap_or("0")
        .to_string();

    let keyring_hash = version_row
        .get_raw_by_name("KeyRing", versions.schema())
        .map(ToString::to_string);

    let product_config_hash = version_row
        .get_raw_by_name("ProductConfig", versions.schema())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    // Resolve CDN endpoints from Ribbit, then prepend any operator overrides.
    let cdns_endpoint = format!("v1/products/{product}/cdns");
    let cdns = ribbit.query(&cdns_endpoint).await?;

    let mut resolved_endpoints = Vec::new();
    let mut cdn_path = String::new();
    let mut config_path = None;

    for row in cdns.rows() {
        // Filter to matching region if possible
        let row_region = row.get_raw_by_name("Name", cdns.schema()).unwrap_or("");

        if !row_region.eq_ignore_ascii_case(region) && !resolved_endpoints.is_empty() {
            continue;
        }

        // Extract ConfigPath from the first matching row.
        if config_path.is_none() {
            config_path =
                cascette_protocol::product_config::config_path_from_bpsv_row(row, cdns.schema());
        }

        if let Ok(ep) = CdnClient::endpoint_from_bpsv_row(row, cdns.schema()) {
            if cdn_path.is_empty() {
                cdn_path.clone_from(&ep.path);
            }
            resolved_endpoints.push(ep);
        }
    }

    if resolved_endpoints.is_empty() {
        return Err(InstallationError::InvalidConfig(format!(
            "no CDN endpoints found for product {product}"
        )));
    }

    // Prepend operator-configured overrides so they are tried first,
    // with Ribbit-advertised endpoints as fallback.
    let (endpoints, cdn_path) = if let Some(overrides) = cdn_overrides {
        let override_hosts: Vec<&str> = overrides.iter().map(|e| e.host.as_str()).collect();
        debug!(
            product,
            override_hosts = ?override_hosts,
            ribbit_endpoints = resolved_endpoints.len(),
            "prepending CDN host overrides"
        );
        let all = overrides
            .iter()
            .cloned()
            .chain(resolved_endpoints)
            .collect::<Vec<_>>();
        // Use the override path if provided, otherwise keep the Ribbit path.
        let path = overrides.first().map_or(cdn_path, |e| e.path.clone());
        (all, path)
    } else {
        (resolved_endpoints, cdn_path)
    };

    debug!(
        product,
        version = %version_name,
        build_config = %build_config,
        cdn_path = %cdn_path,
        endpoints = endpoints.len(),
        "resolved product metadata"
    );

    Ok(ProductMetadata {
        build_config,
        cdn_config,
        cdn_path,
        endpoints,
        version_name,
        build_id,
        keyring_hash,
        product_config_hash,
        config_path,
    })
}

/// Fetch and parse a keyring config from CDN.
///
/// The keyring is a config-type blob addressed by the hash from the Ribbit
/// `KeyRing` column. Returns `None` on fetch or parse failure (non-fatal).
pub async fn fetch_keyring(
    cdn_client: &CdnClient,
    endpoints: &[CdnEndpoint],
    keyring_hash: &str,
) -> Option<KeyringConfig> {
    use cascette_protocol::ContentType;

    let key = match hex::decode(keyring_hash) {
        Ok(k) => k,
        Err(e) => {
            warn!(hash = keyring_hash, error = %e, "invalid keyring hash");
            return None;
        }
    };

    let data = match cdn_client
        .download_from_endpoints(endpoints, ContentType::Config, &key)
        .await
    {
        Ok(d) => d,
        Err(e) => {
            warn!(hash = keyring_hash, error = %e, "failed to fetch keyring config");
            return None;
        }
    };

    match KeyringConfig::parse(std::io::Cursor::new(&data)) {
        Ok(config) => {
            debug!(keys = config.entries().len(), "keyring config loaded");
            Some(config)
        }
        Err(e) => {
            warn!(error = %e, "failed to parse keyring config");
            None
        }
    }
}

/// Build a key provider from hardcoded keys and an optional keyring config.
///
/// Merges hardcoded WoW keys (from `TactKeyStore::new()`) with any keys
/// found in the keyring config blob fetched from CDN.
pub fn build_key_provider(
    keyring: Option<&KeyringConfig>,
) -> Arc<dyn TactKeyProvider + Send + Sync> {
    let mut store = TactKeyStore::new();

    if let Some(kr) = keyring {
        for entry in kr.entries() {
            let Ok(id) = u64::from_str_radix(&entry.key_id, 16) else {
                continue;
            };
            let Ok(key) = TactKey::from_hex(id, &entry.key_value) else {
                continue;
            };
            store.add(key);
        }
    }

    Arc::new(store)
}

/// Build an `InstallConfig` with standard defaults.
#[allow(clippy::too_many_arguments)]
pub fn build_install_config(
    product: &str,
    install_path: &str,
    cdn_path: &str,
    endpoints: Vec<CdnEndpoint>,
    region: &str,
    locale: &str,
    build_config: Option<String>,
    cdn_config: Option<String>,
    game_subfolder: Option<String>,
    account_country: Option<String>,
    geo_ip_country: Option<String>,
    platform: Option<&str>,
    architecture: Option<&str>,
) -> InstallConfig {
    let mut config = InstallConfig::new(
        product.to_string(),
        PathBuf::from(install_path),
        cdn_path.to_string(),
    );
    config.endpoints = endpoints;
    config.region = region.to_string();
    let mut tag_query = TagQuery::new(
        platform.unwrap_or("Windows"),
        architecture.unwrap_or("x86_64"),
        locale,
        TagQuery::region_from_ribbit(region),
    );
    tag_query.account_country = account_country;
    tag_query.geo_ip_country = geo_ip_country;
    tag_query.apply_geo_defaults();
    config.tag_query = tag_query;
    config.build_config = build_config;
    config.cdn_config = cdn_config;
    config.game_subfolder = game_subfolder;
    config.max_connections_per_host = 3;
    config.max_connections_global = 12;
    config.resume = true;
    config
}
