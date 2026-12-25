#![cfg(feature = "contract-spec")]
mod support;

use serde::{Deserialize, Serialize};
use soroban_client::{contract_spec::*, xdr::*};
use support::*;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Record {
    z: i128,
    a: String,
}
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Choice {
    Empty,
    One(u128),
    Pair(u32, String),
}
#[derive(Debug, PartialEq, Serialize, Deserialize)]
enum Color {
    Red,
    Green,
    Blue,
}

fn roundtrip<T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(
    value: T,
    ty: ScSpecTypeDef,
) {
    let spec = ContractSpec::new(entries()).unwrap();
    let encoded = spec.encode(&value, &ty).unwrap();
    let decoded: T = spec.decode(&encoded, &ty).unwrap();
    assert_eq!(decoded, value);
}

#[test]
fn xdr_snapshot_preserves_entries_and_rejects_invalid_streams() {
    let entries = entries();
    let spec = ContractSpec::new(entries.clone()).unwrap();
    let bytes = spec.to_xdr_bytes().unwrap();
    let restored = ContractSpec::from_xdr_bytes(&bytes).unwrap();
    assert_eq!(restored.entries(), entries);
    assert_eq!(restored.to_xdr_bytes().unwrap(), bytes);

    assert!(matches!(
        ContractSpec::from_xdr_bytes(&bytes[..bytes.len() - 1]),
        Err(SpecError::InvalidSpec(_))
    ));
    let mut duplicates = bytes;
    duplicates.extend(entries[0].to_xdr(Limits::none()).unwrap());
    assert!(matches!(
        ContractSpec::from_xdr_bytes(&duplicates),
        Err(SpecError::InvalidSpec(_))
    ));
}

#[test]
fn native_udts_follow_sep48_wire_format() {
    let spec = ContractSpec::new(entries()).unwrap();
    let record = Record {
        z: i128::MIN,
        a: "hello".into(),
    };
    let wire = spec.encode(&record, &udt("Record")).unwrap();
    let ScVal::Map(Some(map)) = &wire else {
        panic!("not a struct map")
    };
    assert_eq!(map[0].key, ScVal::Symbol("a".try_into().unwrap()));
    assert_eq!(map[1].key, ScVal::Symbol("z".try_into().unwrap()));
    assert_eq!(
        spec.decode::<Record>(&wire, &udt("Record")).unwrap(),
        record
    );
    for value in [
        Choice::Empty,
        Choice::One(u128::MAX),
        Choice::Pair(9, "hi".into()),
    ] {
        roundtrip(value, udt("Choice"));
    }
    assert_eq!(
        spec.encode(&Color::Green, &udt("Color")).unwrap(),
        ScVal::U32(7)
    );
    for value in [Color::Red, Color::Green, Color::Blue] {
        roundtrip(value, udt("Color"));
    }
}

#[test]
fn full_width_integer_boundaries() {
    use ScSpecTypeDef as T;
    for value in [0, 1, u128::MAX, u64::MAX as u128 + 1] {
        roundtrip(value, T::U128);
    }
    for value in [i128::MIN, -1, 0, i128::MAX] {
        roundtrip(value, T::I128);
    }
    for value in [U256::ZERO, U256::ONE, U256::MAX] {
        roundtrip(value, T::U256);
    }
    for value in [I256::MIN, I256::new(-1), I256::ZERO, I256::MAX] {
        roundtrip(value, T::I256);
    }
    roundtrip(
        vec![u128::MAX, 0],
        T::Vec(Box::new(ScSpecTypeVec {
            element_type: Box::new(T::U128),
        })),
    );
    let spec = ContractSpec::new(entries()).unwrap();
    assert!(spec
        .encode(&"340282366920938463463374607431768211456", &T::U128)
        .is_err());
    assert!(spec.encode(&u128::MAX, &T::I128).is_err());
    assert!(spec.encode(&-1_i128, &T::U128).is_err());
    assert!(spec.encode(&1.5_f64, &T::I128).is_err());
    assert_eq!(spec.encode(&7_i128, &T::U32).unwrap(), ScVal::U32(7));
    assert_eq!(
        spec.encode(&u128::MAX.to_string(), &T::U128).unwrap(),
        ScVal::from(u128::MAX)
    );

    // Exercise serde_json's private Number wrapper when the caller opts in.
    if let Some(number) = serde_json::Number::from_u128(u128::MAX) {
        assert_eq!(
            spec.encode(&number, &T::U128).unwrap(),
            ScVal::from(u128::MAX)
        );
    }
}

#[test]
fn wide_integer_arguments_match_xdr() {
    use ScSpecTypeDef as T;
    let spec = ContractSpec::new(vec![function(
        "wide",
        &[
            ("signed", T::I128),
            ("unsigned", T::U128),
            ("large_signed", T::I256),
            ("large_unsigned", T::U256),
        ],
        T::Void,
    )])
    .unwrap();
    let expected = vec![
        ScVal::from(i128::MIN),
        ScVal::from(u128::MAX),
        ScVal::I256(Int256Parts {
            hi_hi: -4,
            hi_lo: 3,
            lo_hi: 2,
            lo_lo: 1,
        }),
        ScVal::U256(UInt256Parts {
            hi_hi: 8,
            hi_lo: 7,
            lo_hi: 6,
            lo_lo: 5,
        }),
    ];
    let large_signed = I256::from_words((-4_i128 << 64) | 3, (2_i128 << 64) | 1);
    let large_unsigned = U256::from_words((8_u128 << 64) | 7, (6_u128 << 64) | 5);
    assert_eq!(
        spec.encode_args(
            "wide",
            &(i128::MIN, u128::MAX, large_signed, large_unsigned)
        )
        .unwrap(),
        expected
    );

    #[derive(Serialize)]
    struct Args {
        large_unsigned: U256,
        large_signed: I256,
        unsigned: u128,
        signed: i128,
    }
    let args = Args {
        large_unsigned,
        large_signed,
        unsigned: u128::MAX,
        signed: i128::MIN,
    };
    assert_eq!(spec.encode_args("wide", &args).unwrap(), expected);
}

#[test]
fn containers_bytes_unit_time_and_options() {
    use ScSpecTypeDef as T;
    roundtrip((), T::Void);
    roundtrip(u64::MAX, T::Timepoint);
    roundtrip(123u64, T::Duration);
    roundtrip(vec![0u8, 128, 255], T::Bytes);
    roundtrip([7u8; 4], T::BytesN(ScSpecTypeBytesN { n: 4 }));
    roundtrip(
        Some(u128::MAX),
        T::Option(Box::new(ScSpecTypeOption {
            value_type: Box::new(T::U128),
        })),
    );
    roundtrip(
        None::<u32>,
        T::Option(Box::new(ScSpecTypeOption {
            value_type: Box::new(T::U32),
        })),
    );
    roundtrip(
        std::collections::BTreeMap::from([(7u32, u128::MAX)]),
        T::Map(Box::new(ScSpecTypeMap {
            key_type: Box::new(T::U32),
            value_type: Box::new(T::U128),
        })),
    );
}

#[test]
fn named_and_positional_arguments() {
    let spec = ContractSpec::new(entries()).unwrap();
    #[derive(Serialize)]
    struct Args {
        b: u32,
        a: u32,
    }
    assert_eq!(
        spec.encode_args("add", &(2u32, 3u32)).unwrap(),
        vec![ScVal::U32(2), ScVal::U32(3)]
    );
    assert_eq!(
        spec.encode_args("add", &Args { b: 3, a: 2 }).unwrap(),
        vec![ScVal::U32(2), ScVal::U32(3)]
    );
    assert!(spec.encode_args("add", &(2u32,)).is_err());
    assert!(spec.encode_args("missing", &()).is_err());
    assert!(spec.encode_args("add", &(u64::MAX, 0u32)).is_err());
    assert!(spec
        .encode_args("add", &serde_json::json!({"a":2,"wrong":3}))
        .is_err());
    assert_eq!(spec.decode_result::<u32>("add", &ScVal::U32(5)).unwrap(), 5);
}

#[test]
fn rejects_malformed_values_without_unwinding() {
    let spec = ContractSpec::new(entries()).unwrap();
    assert!(spec
        .encode(&serde_json::json!({"One":null}), &udt("Choice"))
        .is_err());
    assert!(spec
        .encode(&serde_json::json!({"Pair":[1]}), &udt("Choice"))
        .is_err());
    assert!(spec
        .encode(&serde_json::json!({"Empty":123}), &udt("Choice"))
        .is_err());
    assert!(spec
        .encode(&[1u8, 2], &ScSpecTypeDef::BytesN(ScSpecTypeBytesN { n: 4 }))
        .is_err());
    assert!(spec
        .decode::<Color>(&ScVal::U32(99), &udt("Color"))
        .is_err());
    assert!(spec
        .decode::<Record>(
            &ScVal::Map(Some(Vec::new().try_into().unwrap())),
            &udt("Record")
        )
        .is_err());
    assert!(spec
        .decode::<Choice>(
            &ScVal::Vec(Some(Vec::new().try_into().unwrap())),
            &udt("Choice")
        )
        .is_err());
    assert!(ContractSpec::from_wasm(b"not wasm").is_err());
    assert!(ContractSpec::from_wasm(&wasm(&[])).is_err());
}

#[test]
fn reads_complete_interface_and_metadata() {
    let bytes = interface_wasm();
    let spec = ContractSpec::from_wasm(&bytes).unwrap();
    assert_eq!(spec.entries(), entries());
    assert!(spec
        .entries()
        .iter()
        .any(|e| matches!(e, ScSpecEntry::EventV0(_))));
    assert_eq!(
        spec.function("add").unwrap().doc.to_utf8_string_lossy(),
        "Function documentation"
    );
    let metadata = ContractMetadata::from_wasm(&bytes).unwrap();
    assert_eq!(metadata.entries.len(), 2);
    assert_eq!(metadata.sep_claims().unwrap(), vec![41, 40, 48]);
    assert!(ContractMetadata::from_wasm(&wasm(&[]))
        .unwrap()
        .entries
        .is_empty());
}

#[test]
fn metadata_streams_do_not_span_sections() {
    let mut first = meta("sdk", "version");
    first.extend(meta("sep", "41"));
    let bytes = wasm(&[
        ("contractmetav0", first.clone()),
        ("contractmetav0", meta("sep", "48")),
    ]);
    assert_eq!(
        ContractMetadata::from_wasm(&bytes).unwrap().entries.len(),
        3
    );
    let split = first.len() - 2;
    let broken = wasm(&[
        ("contractmetav0", first[..split].to_vec()),
        ("contractmetav0", first[split..].to_vec()),
    ]);
    assert!(ContractMetadata::from_wasm(&broken).is_err());
    let mut trailing = meta("sep", "41");
    trailing.push(0);
    assert!(ContractMetadata::from_wasm(&wasm(&[("contractmetav0", trailing)])).is_err());
}

#[test]
fn malformed_sep_claims_are_not_silently_accepted() {
    for value in ["", "41,", "41, 48", "-1", "4294967296", "token"] {
        let metadata = ContractMetadata {
            entries: vec![MetadataEntry {
                key: "sep".into(),
                value: value.into(),
            }],
        };
        assert!(metadata.sep_claims().is_err(), "{value:?}");
    }
    let metadata = ContractMetadata {
        entries: vec![MetadataEntry {
            key: "sep".into(),
            value: "0041,41".into(),
        }],
    };
    assert_eq!(metadata.sep_claims().unwrap(), vec![41]);
}

#[test]
fn tuple_structs_and_nested_large_values() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Newtype(u128);
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Pair(Newtype, I256);
    let mut all = entries();
    for (name, types) in [
        ("Newtype", vec![ScSpecTypeDef::U128]),
        ("Pair", vec![udt("Newtype"), ScSpecTypeDef::I256]),
    ] {
        all.push(ScSpecEntry::UdtStructV0(ScSpecUdtStructV0 {
            name: name.try_into().unwrap(),
            fields: types
                .into_iter()
                .enumerate()
                .map(|(i, type_)| ScSpecUdtStructFieldV0 {
                    name: i.to_string().try_into().unwrap(),
                    type_,
                    doc: Default::default(),
                })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
            ..Default::default()
        }));
    }
    let spec = ContractSpec::new(all).unwrap();
    let value = Pair(Newtype(u128::MAX), I256::MIN);
    let wire = spec.encode(&value, &udt("Pair")).unwrap();
    assert_eq!(spec.decode::<Pair>(&wire, &udt("Pair")).unwrap(), value);
}

fn fieldless_struct_spec(name: &str) -> ContractSpec {
    // The Rust SDK emits an empty field list for both `struct Empty {}`
    // and `struct Empty();`, despite their different wire representations.
    ContractSpec::new(vec![
        ScSpecEntry::UdtStructV0(ScSpecUdtStructV0 {
            name: name.try_into().unwrap(),
            ..Default::default()
        }),
        function("read", &[], udt(name)),
    ])
    .unwrap()
}

#[test]
fn sdk_empty_named_struct_round_trips_as_map() {
    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    struct EmptyNamed {}

    let spec = fieldless_struct_spec("EmptyNamed");
    let raw = ScVal::Map(Some(Default::default()));
    assert_eq!(
        spec.encode(&EmptyNamed {}, &udt("EmptyNamed")).unwrap(),
        raw
    );
    assert_eq!(
        spec.decode_result::<EmptyNamed>("read", &raw).unwrap(),
        EmptyNamed {}
    );
}

#[test]
fn sdk_empty_tuple_struct_decodes_from_vector() {
    #[derive(Debug, PartialEq, Deserialize)]
    struct EmptyTuple();

    let spec = fieldless_struct_spec("EmptyTuple");
    let raw = ScVal::Vec(Some(Default::default()));
    assert_eq!(
        spec.decode_result::<EmptyTuple>("read", &raw)
            .expect("the SDK encodes an empty tuple struct as an empty vector"),
        EmptyTuple()
    );
    for raw in [
        ScVal::Void,
        ScVal::Vec(None),
        ScVal::Vec(Some(vec![ScVal::U32(1)].try_into().unwrap())),
    ] {
        assert!(spec.decode_result::<EmptyTuple>("read", &raw).is_err());
    }
}

#[test]
fn sdk_empty_tuple_struct_encodes_as_vector() {
    #[derive(Debug, PartialEq, Deserialize, Serialize)]
    struct EmptyTuple();

    let spec = fieldless_struct_spec("EmptyTuple");
    let ty = udt("EmptyTuple");
    let empty_vector = ScVal::Vec(Some(Default::default()));
    assert_eq!(
        spec.encode(&EmptyTuple(), &ty)
            .expect("the SDK encodes an empty tuple struct as an empty vector"),
        empty_vector
    );
    assert!(spec.encode(&(), &ty).is_err());

    let vector_type = ScSpecTypeDef::Vec(Box::new(ScSpecTypeVec {
        element_type: Box::new(ty),
    }));
    let value = vec![EmptyTuple()];
    let wire = spec.encode(&value, &vector_type).unwrap();
    assert_eq!(
        wire,
        ScVal::Vec(Some(vec![empty_vector].try_into().unwrap()))
    );
    assert_eq!(
        spec.decode::<Vec<EmptyTuple>>(&wire, &vector_type).unwrap(),
        value
    );
}

#[test]
fn rejects_duplicate_spec_sections_and_muxed_plain_addresses() {
    let data: Vec<u8> = entries()
        .iter()
        .flat_map(|e| e.to_xdr(Limits::none()).unwrap())
        .collect();
    assert!(ContractSpec::from_wasm(&wasm(&[
        ("contractspecv0", data.clone()),
        ("contractspecv0", data)
    ]))
    .is_err());
    let spec = ContractSpec::new(entries()).unwrap();
    let muxed = "MAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAB5IG";
    assert!(spec.encode(&muxed, &ScSpecTypeDef::Address).is_err());
    roundtrip(muxed.to_string(), ScSpecTypeDef::MuxedAddress);
}

#[test]
fn leaf_values_follow_their_declared_type() {
    use ScSpecTypeDef as T;
    let spec = ContractSpec::new(entries()).unwrap();
    let account = "GA7QYNF7SOWQ3GLR2BGMZEHXAVIRZA4KVWLTJJFC7MGXUA74P7UJVSGZ";
    let contract = "CA3D5KRYM6CB7OWQ6TWYRR3Z4T7GNZLKERYNZGGA5SOAOPIFY6YQGAXE";
    roundtrip(true, T::Bool);
    roundtrip(u32::MAX, T::U32);
    roundtrip(i32::MIN, T::I32);
    roundtrip(u64::MAX, T::U64);
    roundtrip(i64::MIN, T::I64);
    roundtrip("héllo".to_string(), T::String);
    roundtrip("transfer".to_string(), T::Symbol);
    roundtrip(vec![0u8, 255], T::Bytes);
    roundtrip(account.to_string(), T::Address);
    roundtrip(contract.to_string(), T::Address);
    roundtrip(Color::Blue, udt("Color"));

    let bytes4 = T::BytesN(ScSpecTypeBytesN { n: 4 });
    assert_eq!(
        spec.encode(&"deadbeef", &bytes4).unwrap(),
        ScVal::Bytes(ScBytes(vec![0xde, 0xad, 0xbe, 0xef].try_into().unwrap()))
    );
    assert!(spec.encode(&"dead", &bytes4).is_err());
    assert!(spec.encode(&"a".repeat(33), &T::Symbol).is_err());
    assert!(spec.encode(&(u32::MAX as u64 + 1), &T::U32).is_err());
    assert!(spec.encode(&"5", &T::U32).is_err());
    assert!(spec.encode(&"GABC", &T::Address).is_err());

    // An explicit ScVal is accepted only by Val, never in place of another type.
    let tagged = serde_json::json!({"u32": 5});
    for ty in [T::Bool, T::U32, T::String, T::Symbol, T::MuxedAddress] {
        assert!(spec.encode(&tagged, &ty).is_err(), "{ty:?}");
    }

    let invalid = ScVal::String(ScString(vec![0xff].try_into().unwrap()));
    assert!(spec.decode::<String>(&invalid, &T::String).is_err());
    assert!(spec.decode::<u32>(&ScVal::U64(1), &T::U32).is_err());
}

#[test]
fn missing_types_under_maps_and_results_fail_only_when_reached() {
    use ScSpecTypeDef as T;
    let result = T::Result(Box::new(ScSpecTypeResult {
        ok_type: Box::new(T::U32),
        error_type: Box::new(udt("MissingError")),
    }));
    let map = T::Map(Box::new(ScSpecTypeMap {
        key_type: Box::new(T::Symbol),
        value_type: Box::new(udt("Missing")),
    }));
    let spec = ContractSpec::new(entries()).unwrap();

    // An Ok value never reaches the error type, as `contract_error` allows.
    assert_eq!(
        spec.decode::<serde_json::Value>(&ScVal::U32(1), &result)
            .unwrap(),
        serde_json::json!({"Ok": 1})
    );
    let err = ScVal::Error(ScError::Contract(1));
    assert!(matches!(
        spec.decode::<serde_json::Value>(&err, &result),
        Err(SpecError::MissingEntry(name)) if name == "MissingError"
    ));

    let empty = std::collections::BTreeMap::<String, u32>::new();
    assert_eq!(
        spec.encode(&empty, &map).unwrap(),
        ScVal::Map(Some(ScMap::default()))
    );
    let one = std::collections::BTreeMap::from([("k".to_string(), 1u32)]);
    assert!(matches!(
        spec.encode(&one, &map),
        Err(SpecError::MissingEntry(name)) if name == "Missing"
    ));
}
