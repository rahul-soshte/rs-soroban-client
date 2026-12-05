//! Runtime support for [`crate::contract_bindings!`].
//!
//! Generated calls reuse the dynamic client's conversion, simulation,
//! preparation and confirmed-result handling.

use std::{marker::PhantomData, time::Duration};

use serde::de::DeserializeOwned;

use crate::{
    account::Account,
    contract_client::{
        CallError, ConfirmedInvocation, Invocation, InvocationOptions, PreparedInvocation,
    },
    contract_spec::{ContractSpec, SpecError},
    keypair::Keypair,
    soroban_rpc::GetTransactionResponse,
    transaction::{Transaction, TransactionEnvelopeSource},
    xdr::Operation,
};

// Generated derives must not require a direct Serde dependency in the consumer.
#[doc(hidden)]
pub use serde;

/// A generated event type with its original SEP-48 name.
pub trait SpecEvent: DeserializeOwned {
    /// Event name, independent of its topic prefix.
    const NAME: &'static str;
}

/// An invocation whose successful output and contract error types are known.
pub struct Call<'c, 's, T, E> {
    invocation: Invocation<'c, 's>,
    network: &'c str,
    types: PhantomData<fn() -> (T, E)>,
}

impl<'c, 's, T, E> Call<'c, 's, T, E> {
    /// Wrap an invocation with types supplied by generated bindings.
    #[doc(hidden)]
    pub fn new(invocation: Invocation<'c, 's>, network: &'c str) -> Self {
        Self {
            invocation,
            network,
            types: PhantomData,
        }
    }

    /// Access the existing untyped API for custom workflows.
    pub fn untyped(&self) -> &Invocation<'c, 's> {
        &self.invocation
    }

    /// Return the underlying invocation.
    pub fn into_untyped(self) -> Invocation<'c, 's> {
        self.invocation
    }

    /// Invocation operation for custom transaction assembly.
    pub fn operation(&self) -> Operation {
        self.invocation.operation()
    }

    /// Build an unsigned transaction without advancing the source snapshot.
    pub fn transaction(
        &self,
        source: &Account,
        options: &InvocationOptions,
    ) -> Result<Transaction, SpecError> {
        self.invocation.transaction(source, self.network, options)
    }
}

impl<T: DeserializeOwned, E: DeserializeOwned> Call<'_, '_, T, E> {
    /// Simulate and decode the generated successful/error types.
    pub async fn simulate(&self, source: &Account) -> Result<T, CallError<E>> {
        self.invocation.try_simulate(source, self.network).await
    }

    /// Simulate with explicit fee, timeout and authentication settings.
    pub async fn simulate_with_options(
        &self,
        source: &Account,
        options: InvocationOptions,
    ) -> Result<T, CallError<E>> {
        self.invocation
            .try_simulate_with_options(source, self.network, options)
            .await
    }

    /// Prepare an unsigned transaction using one simulation.
    pub async fn prepare(&self, source: &Account) -> Result<PreparedInvocation<T>, CallError<E>> {
        self.prepare_with_options(source, InvocationOptions::default())
            .await
    }

    /// Prepare with explicit fee, timeout and authentication settings.
    pub async fn prepare_with_options(
        &self,
        source: &Account,
        options: InvocationOptions,
    ) -> Result<PreparedInvocation<T>, CallError<E>> {
        self.invocation
            .try_prepare(source, self.network, options)
            .await
    }

    /// Decode a confirmed return value or invocation failure.
    pub fn decode_transaction(&self, result: &GetTransactionResponse) -> Result<T, CallError<E>> {
        self.invocation.decode_transaction(result)
    }

    /// Prepare, sign locally and submit with an explicit source snapshot.
    ///
    /// Does not advance the source snapshot or sign additional Soroban auth.
    /// For wallets, custom auth or fee bumps, use prepare and submit_signed.
    pub async fn submit(
        &self,
        source: &Account,
        signers: &[Keypair],
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        self.submit_with_options(source, signers, InvocationOptions::default())
            .await
    }

    /// Submit with an explicit inclusion-fee bid, expiration and simulation options.
    ///
    /// Simulation resource fees are added to the inclusion bid. Confirmation
    /// waits up to DEFAULT_CONFIRMATION_TIMEOUT, independently of expiration.
    pub async fn submit_with_options(
        &self,
        source: &Account,
        signers: &[Keypair],
        options: InvocationOptions,
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        self.invocation
            .try_submit(source, self.network, signers, options)
            .await
    }

    /// Send an already-signed ordinary or fee-bump envelope for this call.
    ///
    /// No mutation, signing, simulation or automatic resubmission occurs.
    pub async fn submit_signed(
        &self,
        transaction: impl TransactionEnvelopeSource,
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        self.invocation.submit_signed(transaction).await
    }

    /// Submit a signed envelope with an explicit confirmation timeout.
    ///
    /// On timeout the error retains the hash; the transaction may still execute.
    pub async fn submit_signed_with_timeout(
        &self,
        transaction: impl TransactionEnvelopeSource,
        max_wait: Duration,
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        self.invocation
            .submit_signed_with_timeout(transaction, max_wait)
            .await
    }
}

/// Parse the binary, concatenated XDR entries embedded by a binding macro.
#[doc(hidden)]
pub fn spec(bytes: &[u8]) -> Result<ContractSpec, SpecError> {
    let entries =
        soroban_spec::read::parse_raw(bytes).map_err(|e| SpecError::InvalidSpec(e.to_string()))?;
    ContractSpec::new(entries)
}
