//! Use a deployment of the matching native fixture (see tests/README.md).
//! cargo run --features contract-spec-macros --example contract_bindings -- C...
//! Simulates two calls, then submits and confirms a third call on Testnet.

use soroban_client::{
    contract_client::CallError,
    keypair::{Keypair, KeypairBehavior},
    network::{NetworkPassphrase, Networks},
    Options, Server,
};
// Paths are relative to Cargo.toml, not this source file.
soroban_client::contract_bindings! {
    pub mod native {
        wasm = "tests/fixtures/native-client.wasm",
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let id = std::env::args()
        .nth(1)
        .ok_or("usage: contract_bindings CONTRACT_ID")?;

    let server = Server::new("https://soroban-testnet.stellar.org", Options::default())?;
    let key = Keypair::random()?;
    let source = server.request_airdrop(&key.public_key()).await?;

    let client = native::Client::new(&server, &id, Networks::testnet())?;
    client.verify_spec().await?;

    // Simulated
    let value = client.add(2, 3)?.simulate(&source).await?;
    assert_eq!(value, 5);
    println!("Simulated add(2, 3): {value}");

    // The contract error type is generated too.
    match client.add(u32::MAX, 1)?.simulate(&source).await {
        Err(CallError::Contract(native::types::ArithmeticFailure::Overflow)) => {
            println!("Simulated overflow: generated ArithmeticFailure::Overflow");
        }
        Err(error) => return Err(error.into()),
        Ok(value) => return Err(format!("expected overflow, got {value}").into()),
    };

    // Submitted
    let left = 7;
    let right = 3;
    let confirmed = client.add(left, right)?.submit(&source, &[key]).await?;
    let r = confirmed.value;
    let ledger = confirmed.ledger;
    println!("on ledger {ledger}: add({left}, {right}) -> {r}",);

    Ok(())
}
