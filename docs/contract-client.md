# Calling Soroban contracts

| If you… | Enable | Call |
| --- | --- | --- |
| Have the contract Wasm or binary spec when you build your app | `contract-spec-macros` | `generated_client.add(2, 3)` |
| Discover the contract interface at runtime | `contract-spec` | `dynamic_client.call("add", &(2u32, 3u32))` |

Both use native Rust arguments and return values. `contract-spec-macros`
enables `contract-spec`, so you can use both with one feature flag.

## Set up the Testnet example

With Rust 1.93 or later, add these dependencies to your app:

```toml
[dependencies]
soroban-client = { version = "0.8", features = ["contract-spec-macros"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Deploy the [native fixture](../tests/README.md#testnet-deployment-test) on
Testnet. Keep the printed contract ID and choose an existing Testnet account
address as the source for simulation. You don't need its signing key to
simulate.

## Generate a client

Copy [`native-client.wasm`](../tests/fixtures/native-client.wasm) to
`contracts/native-client.wasm` in your app. Put this in `src/main.rs`:

```rust
use soroban_client::{
    network::{NetworkPassphrase, Networks},
    Options, Server,
};

soroban_client::contract_bindings! {
    pub mod native {
        wasm = "contracts/native-client.wasm",
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let contract_id = args.next().ok_or("missing contract ID")?;
    let source_address = args.next().ok_or("missing source account address")?;

    let server = Server::new("https://soroban-testnet.stellar.org", Options::default())?;
    let network_passphrase = Networks::testnet();
    let source = server.get_account(&source_address).await?;
    let generated_client = native::Client::new(&server, &contract_id, network_passphrase)?;
    generated_client.verify_spec().await?; // Optional deployment check.

    let value = generated_client.add(2, 3)?.simulate(&source).await?;
    println!("{value}"); // 5
    Ok(())
}
```

Run `cargo run -- CONTRACT_ID SOURCE_ADDRESS`. For your own contract, replace
the Wasm file or use `spec = "contracts/my-contract.xdr"` with a binary SEP-48
entry stream. Paths are relative to your app's `Cargo.toml`. The macro reads
the artifact at build time. Generated `Client::new` uses that snapshot and
makes no RPC requests. `verify_spec().await` checks the current deployment
against the snapshot, including the current target of a CAP-85 tag.
`Client::discover(...).await` fetches and verifies the interface and loads
deployed metadata at construction. If the interface changes, update the
artifact and rebuild.

### Set a default contract ID

Add `contract_id = "…",` next to `wasm` in the macro, using your deployed
contract address. Then `native::Client::connect(&server, network_passphrase)`
uses that address. Like `Client::discover`, `connect` is async and checks the
deployed interface against the local artifact.

### Generate a fieldless tuple struct

SEP-48 does not distinguish an empty named struct (`struct Empty {}`) from an
empty tuple struct (`struct Empty();`). Bindings default to the named struct,
which encodes as an empty map. If the contract uses an empty vector, list the
type's original spec name in `empty_tuple_structs`:

```rust,ignore
soroban_client::contract_bindings! {
    pub mod example {
        wasm = "example.wasm",
        empty_tuple_structs = ["EmptyTuple"],
    }
}
```

The override applies to that type wherever it appears in the bindings. The
spec cannot verify the chosen layout, so use the contract's source or other
interface documentation to choose it.

## Discover the interface at runtime

To use only the dynamic client, enable `contract-spec` instead of
`contract-spec-macros`. No local artifact is needed. Replace the macro
declaration and the generated client calls in the quickstart with the import
and async code below, keeping the server, source, and network setup:

```rust,ignore
use soroban_client::contract_client::Client;

let dynamic_client = Client::new(&server, &contract_id).await?;
let value: u32 = dynamic_client.call("add", &(2u32, 3u32))?
    .simulate(&source, network_passphrase).await?;
assert_eq!(value, 5);
```

`Client::new` reads the deployed contract's interface. Pass the function's
exact name and a positional tuple: `()` for no arguments, `(value,)` for one.
You can also pass a struct whose fields match the argument names. Add
`serde = { version = "1", features = ["derive"] }` to derive `Serialize` or
`Deserialize` for your own types. The generated client supplies these types
for you.

### Save and reuse a spec

Save a deployed interface as the binary SEP-48 entry stream used by the
bindings macro:

```rust,ignore
let spec = server.get_contract_spec(&contract_id).await?;
std::fs::write("contracts/my-contract.xdr", spec.to_xdr_bytes()?)?;
```

In another run, load the same file and construct a dynamic client locally:

```rust,ignore
use soroban_client::{contract_client::Client, contract_spec::ContractSpec};

let spec = ContractSpec::from_xdr_bytes(&std::fs::read("contracts/my-contract.xdr")?)?;
let client = Client::from_spec(&server, &contract_id, spec)?;
client.verify_spec().await?; // Optional deployment check.
```

The file contains the interface, not deployed metadata. Local clients have
empty metadata even after verification. Use discovery when you need the
metadata from the deployed Wasm.

## Submit a call

Simulation doesn't send a transaction. To execute the call with a local
`Keypair`, use the source account for that signer. `submit` simulates,
prepares, signs, sends, and waits for confirmation.

**Generated client**

```rust,ignore
let confirmed = generated_client.add(2, 3)?.submit(&source, &[signer]).await?;
println!("Confirmed value: {}", confirmed.value);
```

**Dynamic client**

```rust,ignore
let confirmed = dynamic_client.call("add", &(2u32, 3u32))?
    .submit::<u32>(&source, network_passphrase, &[signer]).await?;
println!("Confirmed value: {}", confirmed.value);
```

Both return the confirmed value, hash, ledger, and RPC response. The SDK
doesn't advance your local source account snapshot: refresh it before another
submission. For fees, transaction expiration, and simulation settings, pass
`InvocationOptions` to generated `submit_with_options` or dynamic `try_submit`.
The fee option is the inclusion bid; the simulated resource fee is added to it.

### Sign with a wallet or external signer

With a generated client, prepare the call and export the unsigned envelope:

```rust,ignore
use soroban_client::xdr::{Limits, WriteXdr};

let call = generated_client.add(2, 3)?;
let prepared = call.prepare(&source).await?;
let unsigned_xdr = prepared.transaction.try_to_envelope()?.to_xdr_base64(Limits::none())?;
```

Send `unsigned_xdr` to your signer. When it returns the signed envelope as
`signed_xdr`, submit it with the same call:

```rust,ignore
use soroban_client::transaction::{Transaction, TransactionBehavior};

let signed = Transaction::from_xdr_envelope(&signed_xdr, network_passphrase)?;
let confirmed = call.submit_signed(signed).await?;
```

For the dynamic client, build `call` with `dynamic_client.call("add", &(2u32, 3u32))?`
and use `call.prepare::<u32>(&source, network_passphrase).await?`. The envelope
steps are the same; submit with `call.submit_signed::<u32, ContractFailure>(signed).await?`,
where `ContractFailure` is from `soroban_client::contract_client`, or use your own
error type. `prepared.simulated_value` is a prediction; `confirmed.value` is the
on-chain result.

## Handle contract errors

For a contract method returning `Result<T, E>`, a successful call gives you `T`;
a declared contract failure is available through `CallError::Contract`.

**Generated client:** use the generated error enum.

```rust,ignore
use soroban_client::contract_client::CallError;

match generated_client.add(u32::MAX, 1)?.simulate(&source).await {
    Ok(value) => println!("{value}"),
    Err(CallError::Contract(native::types::ArithmeticFailure::Overflow)) => {
        println!("Addition overflowed");
    }
    Err(error) => return Err(error.into()),
}
```

**Dynamic client:** use `try_simulate` with an enum whose variants match the spec.

```rust,ignore
use soroban_client::contract_client::CallError;

#[derive(Debug, serde::Deserialize)]
enum ArithmeticFailure {
    Overflow,
}

let call = dynamic_client.call("add", &(u32::MAX, 1u32))?;
match call.try_simulate::<u32, ArithmeticFailure>(&source, network_passphrase).await {
    Ok(value) => println!("{value}"),
    Err(CallError::Contract(ArithmeticFailure::Overflow)) => println!("Addition overflowed"),
    Err(error) => return Err(error.into()),
}
```

Without a custom error enum, dynamic `simulate::<T>` and `prepare::<T>` use
`ContractFailure`, which includes the numeric code and any symbolic matches.
A failure that can't be mapped to a typed enum returns
`CallError::UnknownContract`; a failed simulation without usable structured
diagnostics returns `CallError::Simulation`.

## Decode contract events

The fixture emits one `Added` event when `add` succeeds. Get it from the
confirmed invocation returned by either client's `submit` or `submit_signed`:

```rust,ignore
let (_, events) = confirmed.response.to_events().ok_or("missing contract events")?;
let event = events.iter().flatten().next().ok_or("missing Added event")?;
```

**Generated client:** the event type selects its definition.

```rust,ignore
let added: native::events::Added = generated_client.decode_event(event)?;
assert_eq!(added.value, confirmed.value);
```

**Dynamic client:** derive `Deserialize` on a struct and select the definition
by name if multiple events might match.

```rust,ignore
#[derive(serde::Deserialize)]
struct Added {
    value: u32,
}

let added: Added = dynamic_client.decode_event_as("Added", event)?;
assert_eq!(added.value, confirmed.value);
```

Both clients accept events from `Server::get_events` and successful
simulation events as well. They check the emitting contract and payload.
Simulation events aren't confirmed emissions.

## Inspect an interface and its metadata

The dynamic client exposes the discovered interface (SEP-48), contract metadata
(SEP-46), and declared SEP claims (SEP-47):

```rust,ignore
let spec = dynamic_client.spec();
let metadata = dynamic_client.metadata();
let claims = dynamic_client.sep_claims()?;
```

With a generated client, access the discovered client through `.inner()` or
read the local snapshot with `native::spec()`. To inspect a contract without
creating a client, use `server.get_contract_spec`, `server.get_contract_metadata`,
or `server.get_contract_sep_claims` with its address. Each fetches independently.
Declared claims are not proof that a contract implements a SEP.

## Arguments and return values

| Contract type | Rust representation |
| --- | --- |
| `bool`, 32/64/128-bit integers | Corresponding Rust primitive |
| 256-bit integers | `soroban_client::contract_spec::{I256, U256}` |
| String, symbol, address | `String` or `&str`; addresses are StrKey strings |
| `Bytes`, `BytesN` | Generated methods take `&[u8]` and return `Vec<u8>`; dynamic calls can also use fixed-size arrays for `BytesN` |
| Void, timepoint, duration | `()` for void, `u64` seconds for timepoint and duration |
| Options, vectors, tuples | `Option<T>`, `Vec<T>`, Rust tuples |
| Maps | `BTreeMap<K, V>`; dynamic calls also support `HashMap<K, V>` |
| Structs, unions, numeric enums | Generated types in `native::types` or matching Rust types with Serde; unions use externally tagged enums |
| Generic `Val` | `soroban_client::xdr::ScVal` with an explicit XDR tag |
| Generic `Error` as data | `soroban_client::xdr::ScError` |

Maps support composite keys such as tuples and structs. For example, the
fixture's `echo_map` takes a `BTreeMap<(u32, u32), i128>` by reference on the
generated client or as the single tuple argument `&(&values,)` on the dynamic
client.

Generated methods and fields use `snake_case`; types and variants use
`UpperCamelCase`. A contract method that conflicts with a client method gets
a `_contract` suffix, for example `new_contract`. For your own Serde types,
rename fields or variants to match the contract when their names differ.

Use ordinary `Result<T, E>` for result-valued inputs and nested fields. `Ok`
encodes as its payload and `Err` as an error value, so an `Ok` payload that
itself encodes directly as an error is rejected. A single unit argument in a
dynamic call is `&((),)`. `Option<()>` can't distinguish `Some(())` from `None`
on the wire.

## Advanced signing and submission

- **Additional Soroban authorization:** `submit` returns
  `CallError::AuthorizationRequired` when separate authorizers are needed.
  Use `prepare`, inspect `auth_entries()`, authorize the required entries
  (for example with `authorize_entry` for a local account key), and replace
  them with `set_auth_entries()` before signing the envelope. Replacing entries
  doesn't re-simulate or update resources; custom account authorization may
  require enforcement-mode simulation and reassembly before envelope signing.
  Account for the resource fee already included if reassembling a transaction.
- **Fee sponsorship:** wrap the signed inner transaction in a
  `FeeBumpTransaction`, sign it with the fee payer, and pass it to
  `submit_signed`. Confirmation uses the outer hash. See the
  [fee-bump example](../examples/fee_bump.rs).
- **Confirmation and retries:** `submit_signed` sends the supplied envelope
  unchanged. It doesn't verify that the envelope matches your call or retry
  it automatically. The default confirmation wait is 90 seconds, independent
  of transaction expiration. Use `submit_signed_with_timeout` to change it.
  `CallError::Confirmation` retains the hash; check its status before
  resubmitting. `CallError::SubmissionRejected` retains the rejection response.
- **Manual assembly:** both clients expose `operation()` and `transaction()`
  for custom flows. If you send and poll yourself, use `decode_transaction`
  on the original call to decode the confirmed result. Archived state requires
  restoration before submitting. Without either feature, use `Contracts::call`
  to build an operation with `ScVal` arguments and `Server::simulate_transaction`
  to simulate the transaction.

## Limits and more examples

- After a contract upgrade, recreate the dynamic client to refresh its
  interface. Regenerate bindings if the deployed interface changed.
- Built-in Stellar Asset Contracts have no Wasm, so interface discovery for
  those contracts returns `ContractCodeNotFound`.
- The macro doesn't support recursive contract types. Serde union types must
  use unit, newtype, or tuple variants.

From the repository checkout, with the same Testnet fixture:

```sh
cargo run --features contract-spec-macros --example contract_bindings -- CONTRACT_ID
cargo run --features contract-spec --example typed_contract -- CONTRACT_ID
```

[`contract_bindings`](../examples/contract_bindings.rs) simulates and submits
calls. [`typed_contract`](../examples/typed_contract.rs) reads metadata and
simulates a call using the dynamic client.
