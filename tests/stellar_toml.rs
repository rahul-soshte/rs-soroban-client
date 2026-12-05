use soroban_client::stellar_toml::{
    Currency, Documentation, Principal, StellarToml, StellarTomlError, Validator,
};

// Snapshots of the publishers' /.well-known/stellar.toml files. No live requests.
const SDF: &str = include_str!("fixtures/stellar_toml/sdf-testanchor.toml");
const CIRCLE: &str = include_str!("fixtures/stellar_toml/circle.toml");
const MONEYGRAM: &str = include_str!("fixtures/stellar_toml/moneygram.toml");
const COMPLETE: &str = include_str!("fixtures/stellar_toml/complete.toml");

#[test]
fn parses_real_stellar_toml_snapshots() {
    let sdf = StellarToml::parse(SDF).unwrap();
    assert_eq!(
        sdf.web_auth_for_contracts_endpoint.as_deref(),
        Some("https://testanchor.stellar.org/sep45/auth")
    );
    assert_eq!(
        sdf.web_auth_contract_id.as_deref(),
        Some("CD3LA6RKF5D2FN2R2L57MWXLBRSEWWENE74YBEFZSSGNJRJGICFGQXMX")
    );
    assert_eq!(sdf.currencies.len(), 3);
    assert_eq!(sdf.currencies[2].code.as_deref(), Some("native"));
    assert_eq!(sdf.currencies[2].issuer, None);

    let circle = StellarToml::parse(CIRCLE).unwrap();
    assert_eq!(circle.version, None);
    assert_eq!(circle.accounts.len(), 4);
    assert_eq!(
        circle.documentation.unwrap().org_name.as_deref(),
        Some("Circle Internet Financial, LLC")
    );
    assert_eq!(circle.principals[0].name.as_deref(), Some("Jeremy Allaire"));
    assert_eq!(circle.currencies.len(), 2);
    assert_eq!(circle.currencies[1].code.as_deref(), Some("EURC"));

    let moneygram = StellarToml::parse(MONEYGRAM).unwrap();
    assert!(moneygram.currencies.is_empty());
    assert_eq!(moneygram.validators.len(), 3);
    assert_eq!(
        moneygram.validators[0].alias.as_deref(),
        Some("moneygram_v1")
    );
    assert_eq!(
        moneygram.validators[2].history.as_deref(),
        Some("https://stellar-history.moneygram.com/v3")
    );
}

#[test]
fn models_all_documented_fields() {
    let text = |s: &str| Some(s.to_owned());
    let issuer = "GCSGSR6KQQ5BP2FXVPWRL6SWPUSFWLVONLIBJZUKTVQB5FYJFVL6XOXE";
    let info = StellarToml::parse(COMPLETE).unwrap();

    assert_eq!(info.version, text("2.7.0"));
    assert_eq!(
        info.network_passphrase,
        text("Test SDF Network ; September 2015")
    );
    assert_eq!(
        info.federation_server,
        text("https://example.org/federation")
    );
    assert_eq!(info.auth_server, text("https://example.org/compliance"));
    assert_eq!(info.transfer_server, text("https://example.org/sep6"));
    assert_eq!(
        info.transfer_server_sep0024,
        text("https://example.org/sep24")
    );
    assert_eq!(info.kyc_server, text("https://example.org/kyc"));
    assert_eq!(info.web_auth_endpoint, text("https://example.org/sep10"));
    assert_eq!(
        info.web_auth_for_contracts_endpoint,
        text("https://example.org/sep45")
    );
    assert_eq!(
        info.web_auth_contract_id,
        text("CD3LA6RKF5D2FN2R2L57MWXLBRSEWWENE74YBEFZSSGNJRJGICFGQXMX")
    );
    assert_eq!(
        info.signing_key,
        text("GCHLHDBOKG2JWMJQBTLSL5XG6NO7ESXI2TAQKZXCXWXB5WI2X6W233PR")
    );
    assert_eq!(info.horizon_url, text("https://example.org/horizon"));
    assert_eq!(info.accounts, [issuer]);
    assert_eq!(
        info.uri_request_signing_key,
        text("GCDNJUBQSX7AJWLJACMJ7I4BC3Z47BQUTMHEICZLE6MU4KQBRYG5JY6B")
    );
    assert_eq!(
        info.direct_payment_server,
        text("https://example.org/sep31")
    );
    assert_eq!(info.anchor_quote_server, text("https://example.org/sep38"));
    assert_eq!(
        info.documentation,
        Some(Documentation {
            org_name: text("Example Financial LLC"),
            org_dba: text("Example"),
            org_url: text("https://example.org"),
            org_logo: text("https://example.org/logo.png"),
            org_description: text("An example anchor"),
            org_physical_address: text("1 Example Street"),
            org_physical_address_attestation: text("https://example.org/address.pdf"),
            org_phone_number: text("+14155552671"),
            org_phone_number_attestation: text("https://example.org/phone.pdf"),
            org_keybase: text("example_keybase"),
            org_twitter: text("example_twitter"),
            org_github: text("example_github"),
            org_official_email: text("partners@example.org"),
            org_support_email: text("support@example.org"),
            org_licensing_authority: text("Example Authority"),
            org_license_type: text("Example License"),
            org_license_number: text("1234"),
        })
    );
    assert_eq!(
        info.principals,
        [Principal {
            name: text("Jane Example"),
            email: text("jane@example.org"),
            keybase: text("jane_keybase"),
            telegram: text("jane_telegram"),
            twitter: text("jane_twitter"),
            github: text("jane_github"),
            id_photo_hash: Some("a".repeat(64)),
            verification_photo_hash: Some("b".repeat(64)),
        }]
    );
    assert_eq!(info.currencies.len(), 4);
    assert_eq!(
        info.currencies[0],
        Currency {
            code: text("TBTC"),
            issuer: text(issuer),
            contract: None,
            code_template: text("TBTC????????"),
            status: text("test"),
            display_decimals: Some(7),
            name: text("Test Bitcoin"),
            desc: text("An example asset"),
            conditions: text("Available on testnet"),
            image: text("https://example.org/tbtc.png"),
            fixed_number: Some(10_000_000_000),
            max_number: None,
            is_unlimited: None,
            is_asset_anchored: Some(true),
            anchor_asset_type: text("crypto"),
            anchor_asset: text("BTC"),
            attestation_of_reserve: text("https://example.org/reserves"),
            redemption_instructions: text("Contact the anchor to redeem"),
            collateral_addresses: vec!["1BoatSLRHtKNngkdXEeobR76b53LETtpyT".into()],
            collateral_address_messages: vec!["Example collateral statement".into()],
            collateral_address_signatures: vec!["ZXhhbXBsZQ==".into()],
            regulated: true,
            approval_server: text("https://example.org/approve"),
            approval_criteria: text("SEP-12 verification is required"),
            toml: None,
        }
    );
    let contract_token = &info.currencies[1];
    assert_eq!(contract_token.issuer, None);
    assert_eq!(
        contract_token.contract,
        text("CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC")
    );
    assert_eq!(contract_token.max_number, Some(100));
    assert!(!contract_token.regulated);
    assert_eq!(info.currencies[2].is_unlimited, Some(true));
    assert_eq!(info.currencies[3].code, None);
    assert_eq!(
        info.currencies[3].toml,
        text("https://example.org/.well-known/OTHER.toml")
    );
    assert_eq!(
        info.validators,
        [Validator {
            alias: text("example-au"),
            display_name: text("Example Australia"),
            public_key: text(issuer),
            host: text("core-au.example.org:11625"),
            history: text("https://history.example.org/au"),
        }]
    );
}

#[test]
fn accepts_omissions_and_rejects_malformed_toml() {
    let empty = StellarToml::parse("").unwrap();
    assert_eq!(empty.documentation, None);
    assert!(empty.accounts.is_empty());
    assert!(empty.principals.is_empty());
    assert!(empty.currencies.is_empty());
    assert!(empty.validators.is_empty());

    for input in [
        "VERSION = [",
        "VERSION = 3",
        "[[CURRENCIES]]\nregulated = 1",
    ] {
        assert!(matches!(
            StellarToml::parse(input),
            Err(StellarTomlError::InvalidToml(_))
        ));
    }
}

#[tokio::test]
async fn validates_domain_before_resolving() {
    for input in [
        "",
        "https://example.org",
        "example.org/path",
        "example.org:443",
        "example.org\\path",
        "user@example.org",
        "example.org?",
        "example.org#fragment",
        "example%2eorg",
        "example.\torg",
        " example.org",
        "example..org",
        "-example.org",
        "example.org-",
        "example_name.org",
        "127.0.0.1",
        "[::1]",
        &format!("{}.org", "a".repeat(64)),
    ] {
        assert!(
            matches!(
                StellarToml::resolve(input).await,
                Err(StellarTomlError::InvalidDomain(_))
            ),
            "{input:?}"
        );
    }
}
