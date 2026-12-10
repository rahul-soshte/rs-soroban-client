use crate::{
    asset::{Asset, AssetBehavior},
    error::Error,
    keypair::{Keypair, KeypairBehavior},
    network::{NetworkPassphrase, Networks},
    operation::Operation,
    soroban_rpc::{SendTransactionStatus, TransactionStatus},
    transaction::{
        Account, AccountBehavior, FeeBumpTransaction, Transaction, TransactionBehavior,
        TransactionBuilder, TransactionBuilderBehavior, TransactionEnvelopeSource,
    },
    xdr::{self, LedgerEntryData, LedgerKey, Limits, WriteXdr},
    MemoRequirement, Options, SendTransactionOptions, Server,
};
use serde_json::{json, Value};
use std::time::Duration;
use wiremock::{
    matchers::{body_partial_json, method},
    Mock, MockServer, ResponseTemplate,
};

const DATA_NAME: &str = "config.memo_required";

fn build(
    account: &mut Account,
    memo: Option<&str>,
    operations: Vec<xdr::Operation>,
) -> Transaction {
    let mut builder = TransactionBuilder::new(account, Networks::testnet(), None);
    builder.fee(100u32);
    if let Some(memo) = memo {
        builder.add_memo(memo);
    }
    for operation in operations {
        builder.add_operation(operation);
    }
    builder.build()
}

fn payment(destination: &str) -> xdr::Operation {
    Operation::new()
        .payment(destination, &Asset::native(), 1)
        .unwrap()
}

fn ledger_entry(destination: &Keypair, value: &[u8]) -> (String, Value) {
    let account_id = destination.xdr_account_id();
    let key = memo_key(&account_id);
    let data_name = xdr::String64(DATA_NAME.try_into().unwrap());
    let data = LedgerEntryData::Data(xdr::DataEntry {
        account_id,
        data_name,
        data_value: xdr::DataValue::try_from(value.to_vec()).unwrap(),
        ext: xdr::DataEntryExt::V0,
    })
    .to_xdr_base64(Limits::none())
    .unwrap();
    let entry = json!({"key": key, "xdr": data});
    (key, entry)
}

fn memo_key(account_id: &xdr::AccountId) -> String {
    LedgerKey::Data(xdr::LedgerKeyData {
        account_id: account_id.clone(),
        data_name: xdr::String64(DATA_NAME.try_into().unwrap()),
    })
    .to_xdr_base64(Limits::none())
    .unwrap()
}

async fn mock_client() -> (Server, MockServer) {
    let mock = MockServer::start().await;
    let client = Server::new(
        &mock.uri(),
        Options {
            allow_http: true,
            ..Options::default()
        },
    )
    .unwrap();
    (client, mock)
}

async fn expect_submission(mock: &MockServer, tx: impl TransactionEnvelopeSource) {
    let envelope = tx
        .to_transaction_envelope()
        .unwrap()
        .to_xdr_base64(Limits::none())
        .unwrap();
    Mock::given(method("POST"))
        .and(body_partial_json(json!({
            "method": "sendTransaction",
            "params": {"transaction": envelope},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {
                "status": "PENDING", "hash": "test-hash",
                "latestLedger": 1, "latestLedgerCloseTime": "1",
            }
        })))
        .expect(1)
        .mount(mock)
        .await;
}

async fn expect_lookup(mock: &MockServer, keys: Vec<String>, response: Value) {
    Mock::given(method("POST"))
        .and(body_partial_json(json!({
            "method": "getLedgerEntries",
            "params": {"keys": keys},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(1)
        .mount(mock)
        .await;
}

#[tokio::test]
async fn batches_destinations_and_blocks_the_first_flagged_operation() {
    let (client, mock) = mock_client().await;
    let asset = Asset::native();
    let first = Keypair::random().unwrap();
    let second = Keypair::random().unwrap();
    let third = Keypair::random().unwrap();
    let payer = Keypair::random().unwrap();
    let mut source = Account::new(&payer.public_key(), "0").unwrap();
    let (first_key, _) = ledger_entry(&first, b"");
    let (second_key, second_entry) = ledger_entry(&second, b"1");
    let (third_key, third_entry) = ledger_entry(&third, b"1");
    let ops = Operation::new();
    let tx = build(
        &mut source,
        None,
        vec![
            payment(&first.public_key()),
            ops.path_payment_strict_send(&asset, 1, &second.public_key(), &asset, 1, &[])
                .unwrap(),
            ops.path_payment_strict_receive(&asset, 1, &third.public_key(), &asset, 1, &[])
                .unwrap(),
            ops.account_merge(&first.public_key()).unwrap(),
        ],
    );
    expect_lookup(
        &mock,
        vec![first_key, second_key, third_key],
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"latestLedger": 1, "entries": [third_entry, second_entry]},
        }),
    )
    .await;

    assert!(matches!(
        client.send_transaction(tx).await,
        Err(Error::AccountRequiresMemo { account_id, operation_index: 1 })
            if account_id == second.public_key()
    ));
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn allows_missing_and_nonmatching_values() {
    let (client, mock) = mock_client().await;
    let absent = Keypair::random().unwrap();
    let nonmatching = Keypair::random().unwrap();
    let mut source = Account::new(&Keypair::random().unwrap().public_key(), "0").unwrap();
    let (absent_key, _) = ledger_entry(&absent, b"");
    let (nonmatching_key, nonmatching_entry) = ledger_entry(&nonmatching, &[1]);
    let tx = build(
        &mut source,
        None,
        vec![
            Operation::new()
                .account_merge(&absent.public_key())
                .unwrap(),
            payment(&nonmatching.public_key()),
        ],
    );
    expect_lookup(
        &mock,
        vec![absent_key, nonmatching_key],
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"latestLedger": 1, "entries": [nonmatching_entry]},
        }),
    )
    .await;
    expect_submission(&mock, &tx).await;

    assert_eq!(
        client.send_transaction(tx).await.unwrap().status,
        SendTransactionStatus::Pending
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn skips_lookup_for_memo_muxed_unrelated_and_opt_out() {
    let destination = Keypair::random().unwrap();
    let plain = destination.public_key();
    let muxed = destination.xdr_muxed_account_id("42").to_string();
    let mut source = Account::new(&Keypair::random().unwrap().public_key(), "0").unwrap();

    for (memo, operation, skip) in [
        (Some("deposit"), payment(&plain), false),
        (None, payment(&muxed), false),
        (
            None,
            Operation::new().manage_data(DATA_NAME, None).unwrap(),
            false,
        ),
        (None, payment(&plain), true),
    ] {
        let (client, mock) = mock_client().await;
        let tx = build(&mut source, memo, vec![operation]);
        expect_submission(&mock, &tx).await;

        let response = if skip {
            client
                .send_transaction_with_options(
                    tx,
                    SendTransactionOptions {
                        skip_memo_required_check: true,
                    },
                )
                .await
        } else {
            client.send_transaction(tx).await
        };
        assert_eq!(response.unwrap().status, SendTransactionStatus::Pending);
        assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn checks_fee_bump_inner_transaction() {
    let (client, mock) = mock_client().await;
    let destination = Keypair::random().unwrap();
    let payer = Keypair::random().unwrap();
    let mut source = Account::new(&payer.public_key(), "0").unwrap();
    let tx = build(&mut source, None, vec![payment(&destination.public_key())]);
    let bump = FeeBumpTransaction::new(
        &payer.public_key(),
        100,
        tx.to_envelope().unwrap(),
        Networks::testnet(),
        100,
    )
    .unwrap();
    let (key, entry) = ledger_entry(&destination, b"1");
    expect_lookup(
        &mock,
        vec![key],
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"latestLedger": 1, "entries": [entry]},
        }),
    )
    .await;

    assert!(matches!(
        client.send_transaction(bump).await,
        Err(Error::AccountRequiresMemo { account_id, operation_index: 0 })
            if account_id == destination.public_key()
    ));
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn lookup_errors_prevent_submission() {
    let destination = Keypair::random().unwrap();
    let mut source = Account::new(&Keypair::random().unwrap().public_key(), "0").unwrap();
    let (key, mut entry) = ledger_entry(&destination, b"1");
    entry["xdr"] = json!("invalid XDR");

    for response in [
        json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32603, "message": "unavailable"}}),
        json!({"jsonrpc": "2.0", "id": 1, "result": {"latestLedger": 1, "entries": [entry]}}),
    ] {
        let (client, mock) = mock_client().await;
        let is_rpc_error = response.get("error").is_some();
        let tx = build(&mut source, None, vec![payment(&destination.public_key())]);
        expect_lookup(&mock, vec![key.clone()], response).await;

        let error = client.send_transaction(tx).await.unwrap_err();
        if is_rpc_error {
            assert!(matches!(error, Error::RPCError { code: -32603, .. }));
        } else {
            assert!(matches!(error, Error::XdrError));
        }
        assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn standalone_check_never_submits() {
    let (client, mock) = mock_client().await;
    let destination = Keypair::random().unwrap();
    let mut source = Account::new(&Keypair::random().unwrap().public_key(), "0").unwrap();
    let (key, entry) = ledger_entry(&destination, b"1");
    expect_lookup(
        &mock,
        vec![key],
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"latestLedger": 1, "entries": [entry]},
        }),
    )
    .await;

    let tx = build(&mut source, None, vec![payment(&destination.public_key())]);
    assert!(matches!(
        client.check_memo_required(&tx).await,
        Err(Error::AccountRequiresMemo { account_id, operation_index: 0 })
            if account_id == destination.public_key()
    ));

    let with_memo = build(
        &mut source,
        Some("deposit"),
        vec![payment(&destination.public_key())],
    );
    client.check_memo_required(&with_memo).await.unwrap();
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn reports_memo_requirements_in_input_order() {
    let (client, mock) = mock_client().await;
    let required = Keypair::random().unwrap();
    let other_value = Keypair::random().unwrap();
    let missing_flag = Keypair::random().unwrap().xdr_account_id();
    let required_id = required.xdr_account_id();
    let other_id = other_value.xdr_account_id();
    let (_, required_entry) = ledger_entry(&required, b"1");
    let (_, other_entry) = ledger_entry(&other_value, &[1]);
    let ids = [missing_flag, required_id, other_id];
    expect_lookup(
        &mock,
        ids.iter().map(memo_key).collect(),
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"latestLedger": 1, "entries": [other_entry, required_entry]},
        }),
    )
    .await;

    assert!(client.get_memo_requirements(&[]).await.unwrap().is_empty());
    let mut inputs = ids.to_vec();
    inputs.push(ids[1].clone());
    let expected = [false, true, false, true];
    let results = client.get_memo_requirements(&inputs).await.unwrap();
    assert_eq!(
        results,
        inputs
            .into_iter()
            .zip(expected)
            .map(|(account_id, required)| MemoRequirement {
                account_id,
                required,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn splits_memo_requirements_at_the_rpc_key_limit() {
    let (client, mock) = mock_client().await;
    let ids: Vec<_> = (0..201)
        .map(|byte| {
            xdr::AccountId(xdr::PublicKey::PublicKeyTypeEd25519(xdr::Uint256(
                [byte; 32],
            )))
        })
        .collect();
    for batch in [&ids[..200], &ids[200..]] {
        expect_lookup(
            &mock,
            batch.iter().map(memo_key).collect(),
            json!({"jsonrpc": "2.0", "id": 1, "result": {"latestLedger": 1, "entries": []}}),
        )
        .await;
    }

    let results = client.get_memo_requirements(&ids).await.unwrap();
    assert_eq!(
        results,
        ids.into_iter()
            .map(|account_id| MemoRequirement {
                account_id,
                required: false,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
#[ignore = "requires live Stellar testnet RPC and Friendbot"]
async fn testnet_blocks_missing_memo_and_accepts_memo_or_muxed_destination() {
    let client = Server::new("https://soroban-testnet.stellar.org", Options::default()).unwrap();
    let receiver = Keypair::random().unwrap();
    let sender = Keypair::random().unwrap();
    let mut receiver_account = client
        .request_airdrop(&receiver.public_key())
        .await
        .unwrap();
    let mut sender_account = client.request_airdrop(&sender.public_key()).await.unwrap();
    let mut configure = build(
        &mut receiver_account,
        None,
        vec![Operation::new()
            .manage_data(DATA_NAME, Some(&b"1".to_vec()))
            .unwrap()],
    );
    configure.sign(std::slice::from_ref(&receiver));
    let response = client.send_transaction(configure).await.unwrap();
    assert_eq!(response.status, SendTransactionStatus::Pending);
    let result = client
        .wait_transaction(&response.hash, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(result.status, TransactionStatus::Success);

    let requirements = client
        .get_memo_requirements(&[receiver.xdr_account_id(), sender.xdr_account_id()])
        .await
        .unwrap();
    assert!(requirements[0].required);
    assert!(!requirements[1].required);

    let mut plain_source = sender_account.clone();
    let mut plain = build(
        &mut plain_source,
        None,
        vec![payment(&receiver.public_key())],
    );
    plain.sign(std::slice::from_ref(&sender));
    assert!(matches!(
        client.send_transaction(plain).await,
        Err(Error::AccountRequiresMemo { account_id, operation_index: 0 })
            if account_id == receiver.public_key()
    ));

    for (address, memo) in [
        (receiver.public_key(), Some("deposit")),
        (receiver.xdr_muxed_account_id("42").to_string(), None),
    ] {
        let mut tx = build(&mut sender_account, memo, vec![payment(&address)]);
        tx.sign(std::slice::from_ref(&sender));
        let response = client.send_transaction(tx).await.unwrap();
        assert_eq!(response.status, SendTransactionStatus::Pending);
        let result = client
            .wait_transaction(&response.hash, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(result.status, TransactionStatus::Success);
    }
}
