#![cfg(feature = "contract-spec-macros")]
mod support;

use serde_json::json;
use soroban_client::{
    account::{Account, AccountBehavior},
    address::{Address, AddressTrait},
    contract_client::{CallError, Client},
    contract_spec::SpecError,
    xdr::*,
    Options, Server,
};
use support::{ACCOUNT, CONTRACT};
use wiremock::{matchers::body_partial_json, Mock, MockServer, ResponseTemplate};

soroban_client::contract_bindings! {
    pub mod native {
        wasm = "tests/fixtures/native-client.wasm",
        contract_id = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABSC4",
    }
}

soroban_client::contract_bindings! {
    pub mod snapshot {
        spec = "tests/fixtures/native-client.xdr",
    }
}

soroban_client::contract_bindings! {
    pub mod edge {
        spec = "tests/fixtures/bindings-edge-cases.xdr",
    }
}

async fn rpc(value: ScVal, wasm: &[u8]) -> (Server, MockServer) {
    let mock = MockServer::start().await;
    let instance = LedgerEntryData::ContractData(ContractDataEntry {
        contract: Address::new(CONTRACT).unwrap().to_sc_address().unwrap(),
        key: ScVal::LedgerKeyContractInstance,
        val: ScVal::ContractInstance(ScContractInstance {
            executable: ContractExecutable::Wasm(Hash([1; 32])),
            storage: None,
        }),
        ..Default::default()
    });
    let code = LedgerEntryData::ContractCode(ContractCodeEntry {
        hash: Hash([1; 32]),
        code: wasm.to_vec().try_into().unwrap(),
        ..Default::default()
    });
    Mock::given(body_partial_json(json!({"method":"getLedgerEntries"})))
        .respond_with(move |request: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let key = &body["params"]["keys"][0];
            let parsed = LedgerKey::from_xdr_base64(key.as_str().unwrap(), Limits::none()).unwrap();
            let data = if matches!(parsed, LedgerKey::ContractCode(_)) { &code } else { &instance };
            ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":1,"result":{
                "latestLedger":100,"entries":[{"key":key,"xdr":data.to_xdr_base64(Limits::none()).unwrap(),"lastModifiedLedgerSeq":99}]
            }}))
        }).mount(&mock).await;
    Mock::given(body_partial_json(json!({"method":"simulateTransaction"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":1,"result":{
            "latestLedger":100,"minResourceFee":"1",
            "transactionData":SorobanTransactionData::default().to_xdr_base64(Limits::none()).unwrap(),
            "results":[{"auth":[],"xdr":value.to_xdr_base64(Limits::none()).unwrap()}]
        }}))).mount(&mock).await;
    (
        Server::new(
            &mock.uri(),
            Options {
                allow_http: true,
                ..Default::default()
            },
        )
        .unwrap(),
        mock,
    )
}

const WASM: &[u8] = include_bytes!("fixtures/native-client.wasm");

fn confirmed(value: u32) -> serde_json::Value {
    let meta = TransactionMeta::V3(TransactionMetaV3 {
        soroban_meta: Some(SorobanTransactionMeta {
            return_value: ScVal::U32(value),
            ..Default::default()
        }),
        ..Default::default()
    });
    json!({
        "status":"SUCCESS", "ledger":101,
        "latestLedger":101, "latestLedgerCloseTime":"0",
        "oldestLedger":1, "oldestLedgerCloseTime":"0",
        "resultMetaXdr":meta.to_xdr_base64(Limits::none()).unwrap()
    })
}

async fn submission_rpc(mock: &MockServer, status: &str, result: serde_json::Value) {
    Mock::given(body_partial_json(json!({"method":"sendTransaction"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc":"2.0","id":1,"result":{
                "status":status,"hash":"submitted-hash","latestLedger":100,"latestLedgerCloseTime":"0"
            }
        })))
        .mount(mock).await;
    Mock::given(body_partial_json(
        json!({"method":"getTransaction","params":{"hash":"submitted-hash"}}),
    ))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "jsonrpc":"2.0","id":1,"result":result
    })))
    .mount(mock)
    .await;
}

fn method(request: &wiremock::Request) -> String {
    serde_json::from_slice::<serde_json::Value>(&request.body).unwrap()["method"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn submit_signs_once_and_returns_confirmed_not_simulated_value() {
    use soroban_client::{
        contract_client::InvocationOptions,
        keypair::{Keypair, KeypairBehavior},
    };
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    submission_rpc(&mock, "PENDING", confirmed(10)).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let key = Keypair::random().unwrap();
    let source = Account::new(&key.public_key(), "42").unwrap();
    let result = client
        .add(7, 3)
        .unwrap()
        .submit_with_options(
            &source,
            &[key.clone()],
            InvocationOptions {
                fee: 5_000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.value, 10);
    assert_eq!(result.ledger, 101);
    assert_eq!(result.hash, "submitted-hash");
    assert_eq!(result.response.ledger, Some(101));
    assert_eq!(source.sequence_number(), "42");
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| method(r) == "simulateTransaction")
            .count(),
        1
    );
    let sent = requests
        .iter()
        .find(|r| method(r) == "sendTransaction")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
    let TransactionEnvelope::Tx(envelope) = TransactionEnvelope::from_xdr_base64(
        body["params"]["transaction"].as_str().unwrap(),
        Limits::none(),
    )
    .unwrap() else {
        panic!("expected ordinary envelope")
    };
    assert_eq!(envelope.tx.fee, 5_001);
    assert_eq!(envelope.tx.seq_num.0, 43);
    assert_eq!(envelope.signatures.len(), 1);
    assert_eq!(
        envelope.tx.source_account,
        MuxedAccount::Ed25519(Uint256(key.raw_public_key().as_slice().try_into().unwrap()))
    );
}

#[tokio::test]
async fn submit_signed_preserves_fee_bump_and_does_not_simulate() {
    use soroban_client::{
        keypair::{Keypair, KeypairBehavior},
        transaction::{FeeBumpTransaction, TransactionBehavior},
    };
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    submission_rpc(&mock, "DUPLICATE", confirmed(10)).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let call = client.add(7, 3).unwrap();
    let mut tx = call.prepare(&source).await.unwrap().transaction;
    let key = Keypair::random().unwrap();
    tx.sign(std::slice::from_ref(&key));
    let mut bump = FeeBumpTransaction::new(
        &key.public_key(),
        2_000,
        tx.try_to_envelope().unwrap(),
        "test",
        100,
    )
    .unwrap();
    bump.sign(std::slice::from_ref(&key)).unwrap();
    let expected = bump.to_envelope().to_xdr_base64(Limits::none()).unwrap();
    let result = call.submit_signed(&bump).await.unwrap();
    assert_eq!(result.value, 10);
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| method(r) == "simulateTransaction")
            .count(),
        1
    );
    let sent = requests
        .iter()
        .find(|r| method(r) == "sendTransaction")
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(body["params"]["transaction"], expected);
}

#[tokio::test]
async fn rejected_submission_does_not_poll_or_resubmit() {
    for status in ["ERROR", "TRY_AGAIN_LATER"] {
        let (server, mock) = rpc(ScVal::U32(5), WASM).await;
        submission_rpc(&mock, status, confirmed(10)).await;
        let client = native::Client::new(&server, CONTRACT, "test").unwrap();
        let source = Account::new(ACCOUNT, "0").unwrap();
        let call = client.add(7, 3).unwrap();
        let tx = call.prepare(&source).await.unwrap().transaction;
        match call.submit_signed(&tx).await {
            Err(CallError::SubmissionRejected(response)) => {
                assert_eq!(response.hash, "submitted-hash")
            }
            other => panic!("expected rejection, got {other:?}"),
        }
        let requests = mock.received_requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|r| method(r) == "getTransaction")
                .count(),
            0
        );
        assert_eq!(
            requests
                .iter()
                .filter(|r| method(r) == "sendTransaction")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn confirmation_timeout_preserves_hash_without_resubmission() {
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    submission_rpc(&mock, "PENDING", confirmed(10)).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let call = client.add(7, 3).unwrap();
    let tx = call.prepare(&source).await.unwrap().transaction;
    match call
        .submit_signed_with_timeout(&tx, std::time::Duration::ZERO)
        .await
    {
        Err(CallError::Confirmation {
            hash,
            source,
            last_response,
        }) => {
            assert!(matches!(
                source.as_ref(),
                soroban_client::error::Error::WaitTransactionTimeout(..)
            ));
            assert_eq!(hash, "submitted-hash");
            assert!(last_response.is_none());
        }
        other => panic!("expected timeout, got {other:?}"),
    }
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| method(r) == "sendTransaction")
            .count(),
        1
    );
}

#[tokio::test]
async fn submission_keeps_generated_simulation_errors_and_does_not_send() {
    let (server, mock) = rpc(ScVal::Error(ScError::Contract(7)), WASM).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    assert!(matches!(
        client.add(u32::MAX, 1).unwrap().submit(&source, &[]).await,
        Err(CallError::Contract(
            native::types::ArithmeticFailure::Overflow
        ))
    ));
    assert!(!mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| method(r) == "sendTransaction"));
}

fn address_auth() -> SorobanAuthorizationEntry {
    SorobanAuthorizationEntry {
        credentials: SorobanCredentials::AddressV2(SorobanAddressCredentials {
            address: Address::new(ACCOUNT).unwrap().to_sc_address().unwrap(),
            nonce: 123,
            signature_expiration_ledger: 0,
            signature: ScVal::Void,
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn prepared_auth_can_be_inspected_authorized_and_replaced_before_envelope_signing() {
    use soroban_client::{
        authorize_entry::{authorize_entry, AuthorizeEntryParams},
        keypair::{Keypair, KeypairBehavior},
        transaction::TransactionBehavior,
    };
    let (server, _mock) = rpc(ScVal::U32(5), WASM).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let mut prepared = client.add(7, 3).unwrap().prepare(&source).await.unwrap();
    assert!(prepared.auth_entries().unwrap().is_empty());
    let key = Keypair::random().unwrap();
    let mut entry = address_auth();
    if let SorobanCredentials::AddressV2(c) = &mut entry.credentials {
        c.address = Address::new(&key.public_key())
            .unwrap()
            .to_sc_address()
            .unwrap();
    }
    prepared.set_auth_entries(vec![entry.clone()]).unwrap();
    assert_eq!(prepared.auth_entries().unwrap(), &[entry.clone()]);
    let signed = authorize_entry(AuthorizeEntryParams {
        entry,
        signer: &key,
        valid_until_ledger_seq: 150,
        network_passphrase: "test",
        use_address_v2: None,
    })
    .unwrap();
    prepared.set_auth_entries(vec![signed.clone()]).unwrap();
    assert_eq!(prepared.auth_entries().unwrap(), &[signed]);
    prepared.transaction.sign(&[key]);
    assert!(prepared.set_auth_entries(vec![]).is_err());
    assert_eq!(prepared.transaction.signatures.len(), 1);
}

#[tokio::test]
async fn convenience_submission_refuses_to_sign_soroban_authorizations() {
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    Mock::given(body_partial_json(json!({"method":"simulateTransaction"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc":"2.0","id":1,"result":{
                "latestLedger":100,"minResourceFee":"1",
                "transactionData":SorobanTransactionData::default().to_xdr_base64(Limits::none()).unwrap(),
                "results":[{"auth":[address_auth().to_xdr_base64(Limits::none()).unwrap()],
                    "xdr":ScVal::U32(5).to_xdr_base64(Limits::none()).unwrap()}]
            }
        }))).with_priority(1).mount(&mock).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    assert!(matches!(
        client.add(2, 3).unwrap().submit(&source, &[]).await,
        Err(CallError::AuthorizationRequired)
    ));
    assert!(!mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| method(r) == "sendTransaction"));
}

#[tokio::test]
async fn confirmed_contract_failure_uses_the_generated_error_type() {
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    let diagnostic = DiagnosticEvent {
        in_successful_contract_call: false,
        event: ContractEvent {
            contract_id: Some(ContractId(Hash([0; 32]))),
            type_: ContractEventType::Diagnostic,
            body: ContractEventBody::V0(ContractEventV0 {
                topics: vec![
                    ScVal::Symbol("error".try_into().unwrap()),
                    ScVal::Error(ScError::Contract(7)),
                ]
                .try_into()
                .unwrap(),
                data: ScVal::Void,
            }),
            ..Default::default()
        },
    };
    let mut response = confirmed(10);
    response["status"] = json!("FAILED");
    response["diagnosticEventsXdr"] = json!([diagnostic.to_xdr_base64(Limits::none()).unwrap()]);
    submission_rpc(&mock, "PENDING", response).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let call = client.add(7, 3).unwrap();
    let tx = call.prepare(&source).await.unwrap().transaction;
    assert!(matches!(
        call.submit_signed(&tx).await,
        Err(CallError::Contract(
            native::types::ArithmeticFailure::Overflow
        ))
    ));
}

#[tokio::test]
async fn confirmation_rpc_failure_keeps_the_submitted_hash() {
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    submission_rpc(&mock, "PENDING", confirmed(10)).await;
    Mock::given(body_partial_json(json!({"method":"getTransaction"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"unavailable"}
        })))
        .with_priority(1)
        .mount(&mock)
        .await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let call = client.add(7, 3).unwrap();
    let tx = call.prepare(&source).await.unwrap().transaction;
    assert!(matches!(call.submit_signed(&tx).await,
        Err(CallError::Confirmation { hash, source, .. })
            if hash == "submitted-hash"
                && matches!(source.as_ref(), soroban_client::error::Error::RPCError { code: -32000, .. })));
    let requests = mock.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| method(r) == "sendTransaction")
            .count(),
        1
    );
}

#[tokio::test]
async fn convenience_submission_rejects_public_only_signers_without_panicking() {
    use soroban_client::keypair::{Keypair, KeypairBehavior};
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let public_only = Keypair::from_public_key(ACCOUNT).unwrap();
    assert!(matches!(
        client.add(2, 3).unwrap().submit(&source, &[public_only]).await,
        Err(CallError::InvalidSigner(address)) if address == ACCOUNT
    ));
    assert!(!mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .any(|r| matches!(
            method(r).as_str(),
            "simulateTransaction" | "sendTransaction"
        )));
}

#[test]
fn wasm_and_xdr_snapshots_match() {
    assert_eq!(
        native::spec().unwrap().entries(),
        snapshot::spec().unwrap().entries()
    );
    assert_eq!(
        native::spec().unwrap().to_xdr_bytes().unwrap(),
        include_bytes!("fixtures/native-client.xdr").as_slice()
    );
    assert_eq!(native::CONTRACT_ID, CONTRACT);
    assert_eq!(native::types::Color::Green as u32, 7);
    assert_eq!(native::types::ArithmeticFailure::Overflow as u32, 7);
}

#[tokio::test]
async fn reserved_method_names_and_keyword_arguments_are_callable() {
    let bytes = include_bytes!("fixtures/bindings-edge-cases.xdr");
    let wasm = support::wasm(&[("contractspecv0", bytes.to_vec())]);
    let (server, _mock) = rpc(ScVal::U32(42), &wasm).await;
    let client = edge::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    assert_eq!(
        client
            .new_contract(42)
            .unwrap()
            .simulate(&source)
            .await
            .unwrap(),
        42
    );
    client.do_thing("hello").unwrap();
}

#[test]
fn generated_keywords_newtypes_empty_structs_and_union_shapes_round_trip() {
    let spec = edge::spec().unwrap();
    macro_rules! roundtrip {
        ($name:literal, $value:expr, $ty:ty) => {{
            let value = $value;
            let wire = spec.encode(&value, &support::udt($name)).unwrap();
            assert_eq!(
                spec.decode::<$ty>(&wire, &support::udt($name)).unwrap(),
                value
            );
        }};
    }
    roundtrip!(
        "Client",
        edge::types::Client { value: 42 },
        edge::types::Client
    );
    roundtrip!(
        "KeywordFields",
        edge::types::KeywordFields {
            r#type: 42,
            self_: "hello".into(),
            r#gen: true
        },
        edge::types::KeywordFields
    );
    roundtrip!(
        "Single",
        edge::types::Single(u128::MAX),
        edge::types::Single
    );
    roundtrip!(
        "Tuple",
        edge::types::Tuple(42, "hello".into()),
        edge::types::Tuple
    );
    roundtrip!("Empty", edge::types::Empty {}, edge::types::Empty);
    roundtrip!("Cases", edge::types::Cases::Type, edge::types::Cases);
    roundtrip!(
        "Cases",
        edge::types::Cases::ManyThings(42, "hello".into()),
        edge::types::Cases
    );
    roundtrip!(
        "Cases",
        edge::types::Cases::EmptyTuple(),
        edge::types::Cases
    );
}
#[test]
fn generated_fieldless_struct_can_use_tuple_layout() {
    soroban_client::contract_bindings! {
        mod positional {
            spec = "tests/fixtures/bindings-edge-cases.xdr",
            empty_tuple_structs = ["Empty"],
        }
    }

    let spec = positional::spec().unwrap();
    assert_eq!(spec.entries(), edge::spec().unwrap().entries());
    let ty = support::udt("Empty");
    let vector = ScVal::Vec(Some(Default::default()));
    assert_eq!(
        spec.encode(&positional::types::Empty(), &ty).unwrap(),
        vector
    );
    assert_eq!(
        spec.decode::<positional::types::Empty>(&vector, &ty)
            .unwrap(),
        positional::types::Empty()
    );
    assert_eq!(
        spec.encode(&edge::types::Empty {}, &ty).unwrap(),
        ScVal::Map(Some(Default::default()))
    );
}

#[tokio::test]
async fn generated_methods_infer_success_and_error_types() {
    let (server, mock) = rpc(ScVal::U32(5), WASM).await;
    let client = native::Client::connect(&server, "test").await.unwrap();
    assert_eq!(client.network(), "test");
    let source = Account::new(ACCOUNT, "0").unwrap();
    let call = client.add(2, 3).unwrap();
    let value = call.simulate(&source).await.unwrap();
    assert_eq!(value, 5u32);
    let prepared = call.prepare(&source).await.unwrap();
    assert_eq!(prepared.simulated_value, 5u32);
    assert_eq!(prepared.transaction.fee, 1001);
    let requests = mock.received_requests().await.unwrap();
    let simulations = requests
        .iter()
        .filter(|r| {
            serde_json::from_slice::<serde_json::Value>(&r.body).unwrap()["method"]
                == "simulateTransaction"
        })
        .count();
    assert_eq!(
        simulations, 2,
        "one simulation for simulate and one for prepare"
    );
}

#[tokio::test]
async fn generated_calls_reuse_the_clients_owned_network_passphrase() {
    use soroban_client::contract_client::InvocationOptions;

    let (server, _mock) = rpc(ScVal::U32(5), WASM).await;
    let network = String::from("custom network for generated bindings");
    let client = native::Client::new(&server, CONTRACT, &network).unwrap();
    drop(network);
    assert_eq!(client.network(), "custom network for generated bindings");
    let source = Account::new(ACCOUNT, "0").unwrap();
    let call = client.add(2, 3).unwrap();
    let options = InvocationOptions::default();
    assert_eq!(
        call.transaction(&source, &options)
            .unwrap()
            .network_passphrase,
        client.network()
    );
    assert_eq!(
        call.simulate_with_options(&source, options).await.unwrap(),
        5
    );
    let prepared = call
        .prepare_with_options(&source, InvocationOptions::default())
        .await
        .unwrap();
    assert_eq!(prepared.transaction.network_passphrase, client.network());
    assert_eq!(prepared.simulated_value, 5);
}

#[tokio::test]
async fn generated_contract_errors_use_generated_variants() {
    let (server, _mock) = rpc(ScVal::Error(ScError::Contract(7)), WASM).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    assert!(matches!(
        client.add(u32::MAX, 1).unwrap().simulate(&source).await,
        Err(CallError::Contract(
            native::types::ArithmeticFailure::Overflow
        ))
    ));
}

#[tokio::test]
async fn generated_data_uses_existing_converter() {
    let (server, _mock) = rpc(support::error_record_value(), WASM).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let source = Account::new(ACCOUNT, "0").unwrap();
    let record = client
        .error_record()
        .unwrap()
        .simulate(&source)
        .await
        .unwrap();
    assert_eq!(record.typed, native::types::ArithmeticFailure::Overflow);
    assert_eq!(record.generic, ScError::Contract(99));
    client.echo_error_record(&record).unwrap();
    client
        .accept_result(&Err(native::types::ArithmeticFailure::Overflow))
        .unwrap();
    client.echo_unit(()).unwrap();
    let map = std::collections::BTreeMap::from([(
        native::types::MapKey { z: 0, a: 9 },
        soroban_client::contract_spec::U256::MAX,
    )]);
    client.echo_struct_map(&map).unwrap();
    client
        .echo_choice(&native::types::Choice::Pair(7, "hello".into()))
        .unwrap();
    let raw = support::generic_val_value();
    client.echo_val(&raw).unwrap();
}

#[tokio::test]
async fn generated_events_select_their_declared_name_and_check_emitter() {
    let (server, _mock) = rpc(ScVal::Void, WASM).await;
    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    let event = ContractEvent {
        contract_id: Some(ContractId(Hash([0; 32]))),
        type_: ContractEventType::Contract,
        body: ContractEventBody::V0(ContractEventV0 {
            topics: vec![ScVal::Symbol("added".try_into().unwrap())]
                .try_into()
                .unwrap(),
            data: ScVal::Map(Some(
                ScMap::sorted_from_pairs(
                    [(ScVal::Symbol("value".try_into().unwrap()), ScVal::U32(5))].into_iter(),
                )
                .unwrap(),
            )),
        }),
        ..Default::default()
    };
    let decoded: native::events::Added = client.decode_event(&event).unwrap();
    assert_eq!(decoded.value, 5);
    let mut wrong = event;
    wrong.contract_id = Some(ContractId(Hash([1; 32])));
    assert!(client
        .decode_event::<native::events::Added>(&wrong)
        .is_err());
}

#[tokio::test]
async fn different_deployed_interface_is_rejected() {
    let (server, _mock) = rpc(ScVal::Void, &support::interface_wasm()).await;
    let inner = Client::new(&server, CONTRACT).await.unwrap();
    assert!(matches!(
        native::Client::from_client(inner, "test"),
        Err(SpecError::InvalidSpec(_))
    ));
    assert!(matches!(
        native::Client::discover(&server, CONTRACT, "test").await,
        Err(SpecError::InvalidSpec(_))
    ));
}

#[tokio::test]
async fn local_binding_verification_detects_a_changed_cap85_tag() {
    fn ledger_entry(key: LedgerKey, data: LedgerEntryData) -> Mock {
        let key = key.to_xdr_base64(Limits::none()).unwrap();
        let xdr = data.to_xdr_base64(Limits::none()).unwrap();
        Mock::given(body_partial_json(json!({
            "method": "getLedgerEntries", "params": {"keys": [&key]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1, "result": {
                "latestLedger": 100,
                "entries": [{"key": key, "xdr": xdr, "lastModifiedLedgerSeq": 99}]
            }
        })))
    }

    fn contract_data(contract: ScAddress, key: ScVal, val: ScVal) -> Mock {
        let durability = ContractDataDurability::Persistent;
        ledger_entry(
            LedgerKey::ContractData(LedgerKeyContractData {
                contract: contract.clone(),
                key: key.clone(),
                durability,
            }),
            LedgerEntryData::ContractData(ContractDataEntry {
                contract,
                key,
                durability,
                val,
                ..Default::default()
            }),
        )
    }

    let mock = MockServer::start().await;
    let server = Server::new(
        &mock.uri(),
        Options {
            allow_http: true,
            ..Default::default()
        },
    )
    .unwrap();
    let owner = ScAddress::Contract(ContractId(Hash([9; 32])));
    let tag = ScString(vec![0xff].try_into().unwrap());
    contract_data(
        Address::new(CONTRACT).unwrap().to_sc_address().unwrap(),
        ScVal::LedgerKeyContractInstance,
        ScVal::ContractInstance(ScContractInstance {
            executable: ContractExecutable::ExternalRef(ContractExecutableExternalRef {
                executable_owner: owner.clone(),
                tag: tag.clone(),
            }),
            storage: None,
        }),
    )
    .mount(&mock)
    .await;
    let different_wasm = support::interface_wasm();
    for (hash, wasm) in [(Hash([1; 32]), WASM), (Hash([2; 32]), &different_wasm)] {
        ledger_entry(
            LedgerKey::ContractCode(LedgerKeyContractCode { hash: hash.clone() }),
            LedgerEntryData::ContractCode(ContractCodeEntry {
                hash,
                code: wasm.to_vec().try_into().unwrap(),
                ..Default::default()
            }),
        )
        .mount(&mock)
        .await;
    }
    let tag_entry = |hash: [u8; 32]| {
        contract_data(
            owner.clone(),
            ScVal::ExecutableTag(tag.clone()),
            ScVal::Bytes(hash.to_vec().try_into().unwrap()),
        )
    };

    let client = native::Client::new(&server, CONTRACT, "test").unwrap();
    assert!(mock.received_requests().await.unwrap().is_empty());
    let original = tag_entry([1; 32]).mount_as_scoped(&mock).await;
    client.verify_spec().await.unwrap();
    assert_eq!(mock.received_requests().await.unwrap().len(), 3);

    drop(original);
    tag_entry([2; 32]).mount(&mock).await;
    assert!(matches!(
        client.verify_spec().await,
        Err(SpecError::InvalidSpec(message)) if message.contains("deployed interface differs")
    ));
    assert_eq!(mock.received_requests().await.unwrap().len(), 6);
    assert!(client.add(2, 3).is_ok());
}
