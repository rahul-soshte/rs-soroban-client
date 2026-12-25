use sdk_compat::{Contract, ContractClient};
use serde::{Deserialize, Serialize};
use soroban_client::{contract_spec::ContractSpec, xdr::ScVal};
use soroban_sdk::{testutils::Address as _, Address, Env, IntoVal, Symbol, TryFromVal, Val, Vec};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Kind {
    Plain,
    Tagged(String),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Note {
    owner: String,
    kind: Kind,
    text: String,
    count: u32,
}

// The spec soroban-sdk embeds in the contract's Wasm, read from the same crate.
fn spec() -> ContractSpec {
    let entries = [
        &Contract::spec_xdr_bump()[..],
        &sdk_compat::Note::spec_xdr()[..],
        &sdk_compat::Kind::spec_xdr()[..],
    ]
    .concat();
    ContractSpec::from_xdr_bytes(&entries).unwrap()
}

#[test]
fn client_conversions_round_trip_through_an_sdk_contract() {
    let env = Env::default();
    let id = env.register(Contract, ());
    let owner = Address::generate(&env);
    let spec = spec();

    let note = Note {
        owner: owner.to_string().to_string(),
        kind: Kind::Tagged("memo".into()),
        text: "hello".into(),
        count: 2,
    };
    let args = spec.encode_args("bump", &(&note, 3u32)).unwrap();

    let args: Vec<Val> = Vec::from_iter(
        &env,
        args.iter().map(|arg| Val::try_from_val(&env, arg).unwrap()),
    );
    let result: Val = env.invoke_contract(&id, &Symbol::new(&env, "bump"), args);
    let result = ScVal::try_from_val(&env, &result).unwrap();

    let decoded: Note = spec.decode_result("bump", &result).unwrap();
    assert_eq!(decoded, Note { count: 5, ..note });

    // The SDK's own client returns the same wire value the client encodes.
    let sdk_note = ContractClient::new(&env, &id).bump(
        &sdk_compat::Note {
            owner,
            kind: sdk_compat::Kind::Tagged(Symbol::new(&env, "memo")),
            text: "hello".into_val(&env),
            count: 2,
        },
        &3,
    );
    let sdk_val: Val = sdk_note.into_val(&env);
    let sdk_wire = ScVal::try_from_val(&env, &sdk_val).unwrap();
    let ty = &spec.function("bump").unwrap().outputs[0];
    assert_eq!(spec.encode(&decoded, ty).unwrap(), sdk_wire);
}
