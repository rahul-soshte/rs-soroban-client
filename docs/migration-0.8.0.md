# Migrating soroban-client from 0.7.x to 0.8.0

0.8.0 is an intentional breaking release for transaction parsing, corrected
base-crate field types and a new pre-submission memo check. These changes must
not be shipped as a `0.7.x` patch.
Protocol compatibility remains Protocol 30.

```toml
[dependencies]
soroban-client = "0.8.0"
# If used directly too, keep the base crate on the same release line:
stellar-baselib = "0.8.0"
```

## Update envelope parsing

Before:

```rust,ignore
let tx = Transaction::from_xdr_envelope(encoded, network);
rpc.send_transaction(tx).await?;
```

After, applications accepting both ordinary transactions and fee bumps can pass
the parsed enum directly to submission:

```rust,no_run
use soroban_client::{Server, transaction::{Transaction, TransactionBehavior}};

async fn forward(rpc: &Server, encoded: &str, network: &str)
    -> Result<(), Box<dyn std::error::Error>>
{
    let parsed = Transaction::from_xdr_envelope(encoded, network)?;
    rpc.send_transaction(parsed).await?;
    Ok(())
}
```

For ordinary-only callers, use
`Transaction::from_xdr_envelope(encoded, network)?.into_transaction()?`.
Malformed XDR returns a typed `TransactionError`; a valid fee bump requested as
an ordinary transaction returns `UnexpectedFeeBump` instead of losing its outer
envelope. Custom `TransactionBehavior` implementations must update their parser
return type to `Result<ParsedTransaction, TransactionError>` as well.

## Update direct transaction-field usage

- `min_account_sequence_age`: `Option<u32>` becomes `Option<u64>`.
- `extra_signers`: `Option<Vec<AccountId>>` becomes `Option<Vec<SignerKey>>`.
- Parsed `min_account_sequence` is a decimal string, not base64 XDR.
- Builders leave unused V2-only fields as `None`. Explicit `Some(0)` or empty
  signer vectors select V2; an all-zero parsed V2 remains V2 during serialization.
- V0 serialization returns an error for unsupported muxed sources, V2
  preconditions or Soroban data instead of silently dropping fields.

Update typed wrappers and struct literals accordingly. Detailed conversion
examples are in the base crate's `MIGRATION.md`.

## Memo-required destinations (SEP-29)

`Server::send_transaction` now checks [SEP-29] before submitting. If the
transaction has no memo and pays or merges into a non-muxed `G…` account, the
client reads those accounts' `config.memo_required` flags in one extra
`getLedgerEntries` call. If any flag is `"1"`, the transaction is not sent and
`Error::AccountRequiresMemo { account_id, operation_index }` is returned.
Transactions with a memo, muxed `M…` destinations, or no payment, path payment
or account merge operations skip the lookup. For fee bumps, the inner
transaction is checked.

What to check:

- Payments to exchanges or custodians without a memo now fail before
  submission instead of reaching the network. Add the memo the destination
  expects.
- A failed lookup (for example an RPC error) now also fails the submission.
- `Error` has a new `AccountRequiresMemo` variant. See the `Error` section below.

To keep the 0.7 behavior for a specific submission:

```rust,ignore
use soroban_client::SendTransactionOptions;

let response = rpc
    .send_transaction_with_options(
        &tx,
        SendTransactionOptions { skip_memo_required_check: true },
    )
    .await?;
```

Use `rpc.check_memo_required(&tx).await?` to run the check without submitting.

[SEP-29]: https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0029.md

## `Error` changes

`Error` is now `#[non_exhaustive]`. A `match` on it outside this crate needs a
`_` arm, and new variants can be added in later 0.8.x releases without breaking
your code.

New variants in 0.8.0:

- `AccountRequiresMemo { account_id, operation_index }`: see SEP-29 above.
- `InvalidAddress(String)`: `get_contract_data` and contract discovery were
  given an address that cannot be parsed.
- `AddressNotAllowed(String)`: the address is valid but not allowed there, such
  as a `G…` or muxed `M…`/`W…` owner, or a key containing a muxed address.

`get_contract_data` and `get_contract_wasm_by_contract_id` used to return
`ContractDataNotFound` for invalid input. They now return `InvalidAddress` or
`AddressNotAllowed`, and keep `ContractDataNotFound` for entries that do not
exist. Code that matched `ContractDataNotFound` to catch bad contract IDs should
match the new variants too.

## Generated contract bindings

If you used `contract_bindings!` from a pre-release build, the generated
`Client::new()` is now synchronous and uses the embedded spec without an RPC
call. The previous behavior, which fetches the deployed interface and rejects a
mismatch, is `Client::discover()`. Call `client.verify_spec().await?` to check
a client created with `new()` against the current deployment. See
`docs/contract-client.md`.

## What ordinary callers can keep

Existing ordinary construction, signing and `send_transaction(tx)` calls still
compile, subject to the memo check above. Submission now accepts `Transaction`, `FeeBumpTransaction` and
`ParsedTransaction`, owned or by shared reference. `TransactionEnvelopeSource` is
the new public submission conversion interface. Construction errors are exposed
as `transaction::FeeBumpError`.

`to_envelope` retains its boxed-error return type. New `try_to_envelope`,
`try_signature_base` and `try_hash` methods offer typed fallible alternatives;
the legacy infallible hash/signing APIs have not become panic-free.

Simulation, preparation and assembly remain ordinary-transaction APIs. For
Soroban, simulate/assemble, finish authorization and sign the inner transaction
before wrapping and signing the fee bump. Poll the **outer hash** for confirmation.

See `examples/fee_bump.rs` for the full positive testnet flow.
