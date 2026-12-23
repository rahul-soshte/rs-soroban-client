//! Opt-in acceptance test for generated method/result/error/event types.
#![cfg(feature = "contract-spec-macros")]

use soroban_client::{
    contract_client::CallError,
    keypair::{Keypair, KeypairBehavior},
    network::{NetworkPassphrase, Networks},
    transaction::{Transaction, TransactionBehavior},
    xdr::ScVal,
    Options, Server,
};
use std::time::Duration;

soroban_client::contract_bindings! {
    pub mod native {
        wasm = "tests/fixtures/native-client.wasm",
    }
}

async fn submit(
    server: &Server,
    mut tx: Transaction,
    key: &Keypair,
) -> Result<soroban_client::soroban_rpc::GetTransactionResponse, Box<dyn std::error::Error>> {
    tx.sign(std::slice::from_ref(key));
    let sent = server.send_transaction(tx).await?;
    Ok(server
        .wait_transaction(&sent.hash, Duration::from_secs(90))
        .await
        .map_err(|(e, _)| e)?)
}

#[tokio::test]
#[ignore = "requires BINDINGS_CONTRACT_ID deployed from the matching native fixture"]
async fn generated_client_calls_and_decodes_confirmed_events(
) -> Result<(), Box<dyn std::error::Error>> {
    let id = std::env::var("BINDINGS_CONTRACT_ID")?;
    let server = Server::new("https://soroban-testnet.stellar.org", Options::default())?;
    let key = Keypair::random()?;
    let mut source = server.request_airdrop(&key.public_key()).await?;
    let client = native::Client::discover(&server, &id, Networks::testnet()).await?;
    let call = client.add(2, 3)?;
    let prepared = call.prepare(&source).await?;
    assert_eq!(prepared.simulated_value, 5);
    let confirmed = submit(&server, prepared.transaction, &key).await?;
    assert_eq!(call.decode_transaction(&confirmed)?, 5);
    let (_, rows) = confirmed.to_events().ok_or("missing confirmed events")?;
    let events: Vec<_> = rows.iter().flatten().collect();
    assert_eq!(events.len(), 1);
    let added: native::events::Added = client.decode_event(events[0])?;
    assert_eq!(added.value, 5);
    eprintln!(
        "Generated add/result/event confirmed at {:?}",
        confirmed.ledger
    );

    source = server.get_account(&key.public_key()).await?;
    assert!(matches!(
        client.add(u32::MAX, 1)?.simulate(&source).await,
        Err(CallError::Contract(
            native::types::ArithmeticFailure::Overflow
        ))
    ));
    let record = client.error_record()?.simulate(&source).await?;
    assert_eq!(record.typed, native::types::ArithmeticFailure::Overflow);
    let result = Err(native::types::ArithmeticFailure::Overflow);
    let call = client.publish_result(&result)?;
    let prepared = call.prepare(&source).await?;
    let confirmed = submit(&server, prepared.transaction, &key).await?;
    call.decode_transaction(&confirmed)?;
    let (_, rows) = confirmed
        .to_events()
        .ok_or("missing confirmed Result events")?;
    let events: Vec<_> = rows.iter().flatten().collect();
    assert_eq!(events.len(), 1);
    let datum: native::events::ResultDatum = client.decode_event(events[0])?;
    assert_eq!(datum.value, result);
    eprintln!(
        "Generated Result input/event confirmed at {:?}",
        confirmed.ledger
    );

    source = server.get_account(&key.public_key()).await?;
    client.echo_unit(())?.simulate(&source).await?;
    let value = ScVal::Vec(Some(vec![ScVal::U32(7), ScVal::I32(7)].try_into()?));
    assert_eq!(client.echo_val(&value)?.simulate(&source).await?, value);
    Ok(())
}
