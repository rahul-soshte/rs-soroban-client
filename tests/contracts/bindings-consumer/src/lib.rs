//! Compile this consumer with no direct Serde, XDR, or macro dependencies.
renamed_sdk::contract_bindings! {
    pub mod contract {
        wasm = "../../fixtures/native-client.wasm",
    }
}

pub fn record() -> contract::types::Record {
    contract::types::Record {
        z: i128::MIN,
        a: "hello".into(),
    }
}

pub fn map_key() -> contract::types::MapKey {
    contract::types::MapKey { a: 1, z: 2 }
}
