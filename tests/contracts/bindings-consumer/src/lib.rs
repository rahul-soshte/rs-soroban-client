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

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    #[test]
    fn bindings_do_not_change_downstream_float_deserialization() {
        #[derive(Deserialize)]
        struct Meta {
            price: f64,
        }

        #[derive(Deserialize)]
        struct Ticker {
            symbol: String,
            #[serde(flatten)]
            meta: Meta,
        }

        let ticker: Ticker = serde_json::from_str(r#"{"symbol":"XLM","price":0.1234}"#).unwrap();
        assert_eq!(ticker.symbol, "XLM");
        assert_eq!(ticker.meta.price, 0.1234);
    }
}
