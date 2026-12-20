//! Parse and resolve [SEP-1 Stellar information files][sep-1].
//!
//! ```
//! use soroban_client::stellar_toml::{StellarToml, StellarTomlError};
//!
//! # async fn example() -> Result<(), StellarTomlError> {
//! let info = StellarToml::resolve("testanchor.stellar.org").await?;
//! if let Some(endpoint) = info.web_auth_endpoint {
//!     println!("SEP-10 endpoint: {endpoint}");
//! }
//! # Ok(())
//! # }
//! ```
//!
//! [sep-1]: https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0001.md

use std::{io, net::IpAddr, str, sync::Arc, time::Duration};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, StatusCode, Url};
use serde::Deserialize;
use thiserror::Error;
use tokio::net::lookup_host;

/// Maximum size in bytes of a SEP-1 file (100 KiB).
pub const STELLAR_TOML_MAX_SIZE: usize = 100 * 1024;
const WELL_KNOWN_PATH: &str = "/.well-known/stellar.toml";

/// Options for [`StellarToml::resolve_with_options`].
#[derive(Clone, Copy, Debug)]
pub struct StellarTomlResolveOptions {
    /// Fetch over plain HTTP instead of HTTPS. Defaults to `false`.
    ///
    /// Use only for development or when you explicitly intend to fetch
    /// unauthenticated metadata. Redirects must stay on the selected scheme.
    pub allow_http: bool,
    /// Disable public IP address filtering, including for redirects.
    ///
    /// Defaults to `false`. Enable only for trusted domains that need to
    /// resolve to private, loopback, or other non-public addresses.
    pub allow_non_public_addresses: bool,
    /// Maximum number of redirects to follow. Defaults to `0` (no redirects).
    ///
    /// Redirects may change hosts, but must keep the original scheme and
    /// satisfy the address policy. Exceeding the limit returns an error.
    pub allowed_redirects: usize,
    /// Total request timeout, including redirects and reading the response body.
    /// Defaults to 10 seconds.
    pub timeout: Duration,
}

impl Default for StellarTomlResolveOptions {
    fn default() -> Self {
        Self {
            allow_http: false,
            allow_non_public_addresses: false,
            allowed_redirects: 0,
            timeout: Duration::from_secs(10),
        }
    }
}

impl StellarTomlResolveOptions {
    fn scheme(self) -> &'static str {
        if self.allow_http {
            "http"
        } else {
            "https"
        }
    }
}

/// Failure to resolve or parse a SEP-1 file.
#[derive(Debug, Error)]
pub enum StellarTomlError {
    /// The input is not a bare DNS domain name.
    #[error("expected a bare DNS domain name, got {0:?}")]
    InvalidDomain(String),
    /// The server returned a non-success status.
    #[error("stellar.toml request returned HTTP {0}")]
    HttpStatus(StatusCode),
    /// The HTTP client could not complete the request, including rejected redirects.
    #[error("stellar.toml request failed: {0}")]
    Transport(#[from] reqwest::Error),
    /// The file exceeded [`STELLAR_TOML_MAX_SIZE`].
    #[error("stellar.toml exceeds the {STELLAR_TOML_MAX_SIZE}-byte limit")]
    TooLarge,
    /// The response body was not valid UTF-8.
    #[error("stellar.toml is not valid UTF-8: {0}")]
    InvalidUtf8(#[from] str::Utf8Error),
    /// The file contained invalid TOML or a documented field had the wrong TOML type.
    #[error("invalid stellar.toml: {0}")]
    InvalidToml(#[from] toml::de::Error),
}

/// The contents of a SEP-1 `stellar.toml` file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub struct StellarToml {
    /// Version of SEP-1 used by the publisher.
    pub version: Option<String>,
    /// Name of the Stellar network, expressed as its passphrase.
    pub network_passphrase: Option<String>,
    /// SEP-2 federation endpoint.
    pub federation_server: Option<String>,
    /// Legacy SEP-3 compliance endpoint.
    pub auth_server: Option<String>,
    /// SEP-6 transfer server.
    pub transfer_server: Option<String>,
    /// SEP-24 interactive transfer server.
    pub transfer_server_sep0024: Option<String>,
    /// SEP-12 KYC server.
    pub kyc_server: Option<String>,
    /// SEP-10 web authentication endpoint.
    pub web_auth_endpoint: Option<String>,
    /// SEP-45 web authentication endpoint for contracts.
    pub web_auth_for_contracts_endpoint: Option<String>,
    /// SEP-45 web authentication contract ID.
    pub web_auth_contract_id: Option<String>,
    /// Stellar public key used for SEP-3, SEP-10, and SEP-45.
    pub signing_key: Option<String>,
    /// Public Horizon instance URL.
    pub horizon_url: Option<String>,
    /// Stellar accounts controlled by the domain.
    #[serde(default)]
    pub accounts: Vec<String>,
    /// Stellar public key used for SEP-7 delegated signing.
    pub uri_request_signing_key: Option<String>,
    /// SEP-31 direct payment server.
    pub direct_payment_server: Option<String>,
    /// SEP-38 anchor quote server.
    pub anchor_quote_server: Option<String>,
    /// Organization documentation.
    pub documentation: Option<Documentation>,
    /// Organization points of contact.
    #[serde(default)]
    pub principals: Vec<Principal>,
    /// Published token information or links to separate currency files.
    #[serde(default)]
    pub currencies: Vec<Currency>,
    /// Validator nodes and their history archives.
    #[serde(default)]
    pub validators: Vec<Validator>,
}

impl StellarToml {
    /// Parse a UTF-8 SEP-1 document and enforce its size limit.
    ///
    /// Unknown fields are ignored. Documented fields are checked for their TOML
    /// types, but publisher claims such as URLs and account IDs are kept as text.
    pub fn parse(input: &str) -> Result<Self, StellarTomlError> {
        if input.len() > STELLAR_TOML_MAX_SIZE {
            return Err(StellarTomlError::TooLarge);
        }
        Ok(toml::from_str(input)?)
    }

    /// Fetch and parse `https://<domain>/.well-known/stellar.toml`.
    ///
    /// Pass a domain name such as `example.org`, without a scheme, port or path.
    /// Connections are made directly over HTTPS to DNS names that resolve to
    /// public IP addresses. System proxies are not used.
    /// The request times out after 10 seconds. Use [`Self::resolve_with_options`]
    /// to adjust the timeout or enable redirects. Linked currency files are never fetched.
    pub async fn resolve(domain: &str) -> Result<Self, StellarTomlError> {
        Self::resolve_with_options(domain, StellarTomlResolveOptions::default()).await
    }

    /// Fetch and parse `stellar.toml` with explicit transport, address, and redirect options.
    ///
    /// The input must still be a bare DNS name, without a scheme, port or path.
    /// All requests bypass system proxies. Linked currency files are never fetched.
    pub async fn resolve_with_options(
        domain: &str,
        options: StellarTomlResolveOptions,
    ) -> Result<Self, StellarTomlError> {
        let url = stellar_toml_url(domain, options.scheme())?;
        resolve_url(client_builder(options).build()?, url).await
    }
}

fn stellar_toml_url(domain: &str, scheme: &str) -> Result<Url, StellarTomlError> {
    let invalid = || StellarTomlError::InvalidDomain(domain.to_owned());
    if domain.is_empty()
        || domain.contains([':', '/', '\\', '@', '?', '#', '%', '[', ']'])
        || domain.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }

    let mut url = Url::parse(&format!("{scheme}://{domain}")).map_err(|_| invalid())?;
    let host = url.domain().ok_or_else(invalid)?;
    let name = host.strip_suffix('.').unwrap_or(host);
    if name.len() > 253
        || name.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(invalid());
    }
    url.set_path(WELL_KNOWN_PATH);
    Ok(url)
}

fn client_builder(options: StellarTomlResolveOptions) -> ClientBuilder {
    let redirect_limit = Policy::limited(options.allowed_redirects);
    let builder = Client::builder()
        .user_agent(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .https_only(!options.allow_http)
        // Proxies can resolve the hostname themselves, bypassing our DNS filter.
        .no_proxy()
        .redirect(Policy::custom(move |attempt| {
            if attempt.url().scheme() != options.scheme() {
                return attempt.error("stellar.toml redirects must keep the original scheme");
            }
            // The connector skips DNS resolution for IP literals.
            if !options.allow_non_public_addresses && attempt.url().domain().is_none() {
                return attempt.error("stellar.toml redirects must use a DNS name");
            }
            redirect_limit.redirect(attempt)
        }))
        .timeout(options.timeout);
    if options.allow_non_public_addresses {
        builder
    } else {
        builder.dns_resolver(Arc::new(PublicDnsResolver))
    }
}

struct PublicDnsResolver;

impl Resolve for PublicDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            // Return filtered addresses to the connector itself so it never
            // has to resolve the hostname again after validation.
            let addresses: Vec<_> = lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| is_public_address(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("host has no public IP addresses").into());
            }
            let addresses: Addrs = Box::new(addresses.into_iter());
            Ok(addresses)
        })
    }
}

fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            // Exclude private and special-use ranges, including shared address
            // space, benchmarking, documentation, and reserved addresses.
            !matches!(
                address.octets(),
                [0 | 10 | 127 | 224..=255, ..]
                    | [100, 64..=127, ..]
                    | [169, 254, ..]
                    | [172, 16..=31, ..]
                    | [192, 0, 0 | 2, _]
                    | [192, 88, 99, _]
                    | [192, 168, ..]
                    | [198, 18 | 19, ..]
                    | [198, 51, 100, _]
                    | [203, 0, 113, _]
            )
        }
        IpAddr::V6(address) => {
            // Only global unicast space, excluding protocol assignments, 6to4,
            // and documentation. IPv4-mapped addresses are outside this space.
            matches!(address.segments(), [0x2000..=0x3fff, ..])
                && !matches!(
                    address.segments(),
                    [0x2001, 0..=0x01ff | 0x0db8, ..] | [0x2002, ..] | [0x3fff, 0..=0x0fff, ..]
                )
        }
    }
}

async fn resolve_url(client: Client, url: Url) -> Result<StellarToml, StellarTomlError> {
    let mut response = client.get(url).send().await?;
    if !response.status().is_success() {
        return Err(StellarTomlError::HttpStatus(response.status()));
    }
    if response
        .content_length()
        .is_some_and(|size| size > STELLAR_TOML_MAX_SIZE as u64)
    {
        return Err(StellarTomlError::TooLarge);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > STELLAR_TOML_MAX_SIZE - body.len() {
            return Err(StellarTomlError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    StellarToml::parse(str::from_utf8(&body)?)
}

/// The organization behind the Stellar integration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub struct Documentation {
    /// Legal name of the organization.
    pub org_name: Option<String>,
    /// Name the organization does business under.
    pub org_dba: Option<String>,
    /// Official website.
    pub org_url: Option<String>,
    /// URL of the organization's logo.
    pub org_logo: Option<String>,
    /// Short description of the organization.
    pub org_description: Option<String>,
    /// Physical address of the organization.
    pub org_physical_address: Option<String>,
    /// URL of an official document attesting to the physical address.
    pub org_physical_address_attestation: Option<String>,
    /// Organization phone number in E.164 format.
    pub org_phone_number: Option<String>,
    /// URL of a phone bill attesting to the number.
    pub org_phone_number_attestation: Option<String>,
    /// Organization's Keybase account.
    pub org_keybase: Option<String>,
    /// Organization's Twitter account.
    pub org_twitter: Option<String>,
    /// Organization's GitHub account.
    pub org_github: Option<String>,
    /// Official email address for business partners.
    pub org_official_email: Option<String>,
    /// Email address for user support.
    pub org_support_email: Option<String>,
    /// Authority that issued the organization's license or registration.
    pub org_licensing_authority: Option<String>,
    /// Type of license, registration, or authorization.
    pub org_license_type: Option<String>,
    /// Official license, registration, or authorization number.
    pub org_license_number: Option<String>,
}

/// A point of contact for the organization.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Principal {
    /// Full legal name.
    pub name: Option<String>,
    /// Business email address.
    pub email: Option<String>,
    /// Personal Keybase account.
    pub keybase: Option<String>,
    /// Personal Telegram account.
    pub telegram: Option<String>,
    /// Personal Twitter account.
    pub twitter: Option<String>,
    /// Personal GitHub account.
    pub github: Option<String>,
    /// SHA-256 hash of the principal's government-issued photo ID.
    pub id_photo_hash: Option<String>,
    /// SHA-256 hash of the principal's verification photo.
    pub verification_photo_hash: Option<String>,
}

/// A currency entry describing a token or referencing a separate TOML file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Currency {
    /// Token code for an inline entry.
    pub code: Option<String>,
    /// Stellar public key of the issuer for a classic asset.
    pub issuer: Option<String>,
    /// Contract ID of a SEP-41 token.
    pub contract: Option<String>,
    /// Template with `?` wildcards for matching multiple codes.
    pub code_template: Option<String>,
    /// Token status: `live`, `dead`, `test`, or `private`.
    pub status: Option<String>,
    /// Preferred number of decimal places to show for balances.
    pub display_decimals: Option<i64>,
    /// Short name of the token.
    pub name: Option<String>,
    /// Description of what the token represents.
    pub desc: Option<String>,
    /// Conditions attached to the token.
    pub conditions: Option<String>,
    /// URL of an image representing the token.
    pub image: Option<String>,
    /// Fixed token supply.
    pub fixed_number: Option<i64>,
    /// Maximum token supply.
    pub max_number: Option<i64>,
    /// Whether the issuer can increase the token supply at its discretion.
    pub is_unlimited: Option<bool>,
    /// Whether the token can be redeemed for an underlying asset.
    pub is_asset_anchored: Option<bool>,
    /// Type of underlying asset, such as `fiat` or `crypto`.
    pub anchor_asset_type: Option<String>,
    /// Code or symbol of the underlying asset.
    pub anchor_asset: Option<String>,
    /// URL of an attestation or other proof of reserves.
    pub attestation_of_reserve: Option<String>,
    /// Instructions for redeeming the underlying asset.
    pub redemption_instructions: Option<String>,
    /// Public addresses holding the underlying collateral.
    #[serde(default)]
    pub collateral_addresses: Vec<String>,
    /// Statements explaining which issued asset the collateral backs.
    #[serde(default)]
    pub collateral_address_messages: Vec<String>,
    /// Signatures over the corresponding collateral statements.
    #[serde(default)]
    pub collateral_address_signatures: Vec<String>,
    /// Whether this is a SEP-8 regulated asset. Defaults to `false`.
    #[serde(default)]
    pub regulated: bool,
    /// URL of the SEP-8 approval service.
    pub approval_server: Option<String>,
    /// Human-readable criteria for SEP-8 transaction approval.
    pub approval_criteria: Option<String>,
    /// URL of a separate currency TOML file. The resolver does not follow it.
    pub toml: Option<String>,
}

/// A Stellar Core validator operated by the organization.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub struct Validator {
    /// Name used in Stellar Core configs.
    pub alias: Option<String>,
    /// Human-readable name shown in quorum explorers.
    pub display_name: Option<String>,
    /// Stellar public key of the validator.
    pub public_key: Option<String>,
    /// Address and port that peers can connect to.
    pub host: Option<String>,
    /// URI of the validator's history archive.
    pub history: Option<String>,
}

#[cfg(test)]
mod tests;
