//! A runtime-discovered contract client. Calls name functions and accept native
//! tuples or named argument structs; no caller-side `ScVal` construction is needed.
//!
//! Simulation does not submit a transaction. Preparation returns an unsigned
//! transaction and a *predicted* return value. Submission helpers sign locally or
//! accept a caller-signed envelope, wait for confirmation and decode its result.

use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::VecDeque,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Typed event decoding errors and supported event inputs.
pub use crate::contract_spec::{EventDecodeError, EventRef};
use stellar_baselib::{
    account::Account,
    address::{Address, AddressTrait},
    hashing::{HashingBehavior, Sha256Hasher},
    keypair::{Keypair, KeypairBehavior},
    operation::Operation,
    transaction::Transaction,
    transaction::TransactionBehavior,
    transaction_builder::{TransactionBuilder, TransactionBuilderBehavior},
    xdr::{
        ContractEventBody, ContractEventType, DiagnosticEvent, OperationBody, ScAddress, ScError,
        ScSpecEntry, ScSpecTypeDef, ScVal, SorobanAuthorizationEntry, SorobanCredentials,
    },
};

use crate::{
    contract_spec::{ContractMetadata, ContractSpec, SpecError},
    soroban_rpc::{
        GetTransactionResponse, SendTransactionResponse, SendTransactionStatus,
        SimulateTransactionResponse, TransactionDetails, TransactionStatus,
    },
    transaction::{assemble_transaction, TransactionEnvelopeSource},
    Server, SimulationOptions,
};

/// One possible symbolic meaning for a contract error code.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ErrorCase {
    /// Name of the error enum in the interface.
    pub enum_name: String,
    /// Name of the variant.
    pub variant: String,
    /// Variant documentation.
    pub doc: String,
}

/// A contract failure, preserving its numeric code even if no enum matches.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize, thiserror::Error)]
#[error("contract error {code} ({candidates:?})")]
pub struct ContractFailure {
    /// Contract error code.
    pub code: u32,
    /// Possible symbolic meanings. More than one means the spec is ambiguous.
    pub candidates: Vec<ErrorCase>,
}

/// Failure of a typed invocation. `E` is the caller's Serde-deserializable enum.
#[derive(Debug, thiserror::Error)]
pub enum CallError<E = ContractFailure> {
    /// A contract-specific Rust error variant.
    #[error("contract returned a typed error")]
    Contract(E),
    /// Unknown, ambiguous, or unmappable contract error; the code is preserved.
    #[error(transparent)]
    UnknownContract(ContractFailure),
    /// Interface lookup or native conversion failure.
    #[error(transparent)]
    Spec(#[from] SpecError),
    /// RPC, transaction assembly, or restoration failure.
    #[error(transparent)]
    Rpc(#[from] crate::error::Error),
    /// Simulation failed without a reliably identifiable top-level contract error.
    #[error("simulation failed: {message}")]
    Simulation {
        /// Original RPC message, retained for diagnostics, never parsed for codes.
        message: String,
        /// Structured diagnostic events.
        diagnostics: Vec<DiagnosticEvent>,
    },
    /// The response is missing a required value or is not a confirmed success.
    #[error("invalid invocation response: {0}")]
    InvalidResponse(String),
    /// Local-key submission cannot approve additional Soroban authorizers.
    #[error("Soroban authorization required; use prepare and submit_signed")]
    AuthorizationRequired,
    /// A local envelope signer has no secret key.
    #[error("local signer {0} has no secret key; use submit_signed for external signing")]
    InvalidSigner(String),
    /// RPC rejected the submission. No automatic resubmission is performed.
    #[error("transaction submission rejected: {0:?}")]
    SubmissionRejected(Box<SendTransactionResponse>),
    /// Confirmation could not be obtained; the transaction may still execute.
    #[error("confirmation unavailable for transaction {hash}: {source}")]
    Confirmation {
        /// Submitted transaction hash (the outer hash for a fee bump).
        hash: String,
        /// Polling failure or timeout.
        #[source]
        source: Box<crate::error::Error>,
        /// Last response, if available.
        last_response: Option<Box<GetTransactionResponse>>,
    },
}

/// Fee, expiration, and simulation settings for an invocation.
pub struct InvocationOptions {
    /// Initial inclusion fee in stroops, before simulated resource fees.
    pub fee: u32,
    /// Transaction timeout in seconds. Must be positive.
    pub timeout_seconds: i64,
    /// Optional simulation/authentication settings.
    pub simulation: Option<SimulationOptions>,
}

impl Default for InvocationOptions {
    fn default() -> Self {
        Self {
            fee: 1000,
            timeout_seconds: 60,
            simulation: None,
        }
    }
}

/// An unsigned prepared transaction and its predicted result.
pub struct PreparedInvocation<T> {
    /// Transaction assembled using the simulation's footprint, fees and auth.
    pub transaction: Transaction,
    /// Predicted value; not a confirmed on-chain result.
    pub simulated_value: T,
}

impl<T> PreparedInvocation<T> {
    /// Inspect the authorization entries returned by simulation.
    pub fn auth_entries(&self) -> Result<&[SorobanAuthorizationEntry], SpecError> {
        match self.transaction.operations.as_deref() {
            Some([op]) => match &op.body {
                OperationBody::InvokeHostFunction(invoke) => Ok(invoke.auth.as_ref()),
                _ => Err(SpecError::Conversion(
                    "expected a contract invocation".into(),
                )),
            },
            _ => Err(SpecError::Conversion(
                "expected one invocation operation".into(),
            )),
        }
    }

    /// Replace auth entries before signing the transaction envelope.
    ///
    /// Approve only entries you have inspected. This does not sign entries,
    /// re-simulate, or adjust resource estimates. Custom account authorization
    /// may require enforcement-mode simulation and reassembly before signing.
    pub fn set_auth_entries(
        &mut self,
        entries: Vec<SorobanAuthorizationEntry>,
    ) -> Result<(), SpecError> {
        if !self.transaction.signatures.is_empty() {
            return Err(SpecError::Conversion(
                "set authorization before signing the transaction".into(),
            ));
        }
        let entries = entries
            .try_into()
            .map_err(|_| SpecError::Conversion("too many authorization entries".into()))?;
        match self.transaction.operations.as_deref_mut() {
            Some([op]) => match &mut op.body {
                OperationBody::InvokeHostFunction(invoke) => {
                    invoke.auth = entries;
                    Ok(())
                }
                _ => Err(SpecError::Conversion(
                    "expected a contract invocation".into(),
                )),
            },
            _ => Err(SpecError::Conversion(
                "expected one invocation operation".into(),
            )),
        }
    }
}

/// A confirmed on-chain return value and its complete RPC response.
#[derive(Debug)]
pub struct ConfirmedInvocation<T> {
    /// Actual return value, not the simulation prediction.
    pub value: T,
    /// Submitted transaction hash (the outer hash for a fee bump).
    pub hash: String,
    /// Ledger containing the transaction.
    pub ledger: u32,
    /// Complete response, including metadata and events.
    pub response: GetTransactionResponse,
}

/// Default time spent waiting for a submitted invocation to confirm.
pub const DEFAULT_CONFIRMATION_TIMEOUT: Duration = Duration::from_secs(90);

struct DiscoveredInterface {
    spec: ContractSpec,
    metadata: ContractMetadata,
}

pub(crate) struct DiscoveryCache {
    capacity: usize,
    entries: Mutex<VecDeque<([u8; 32], Arc<DiscoveredInterface>)>>,
}

impl Default for DiscoveryCache {
    fn default() -> Self {
        Self {
            capacity: 32,
            entries: Mutex::default(),
        }
    }
}

impl fmt::Debug for DiscoveryCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryCache")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

impl DiscoveryCache {
    pub(crate) fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        let entries = self
            .entries
            .get_mut()
            .expect("discovery cache lock poisoned");
        let evict = entries.len().saturating_sub(capacity);
        entries.drain(..evict);
        if entries.capacity() > capacity {
            entries.shrink_to_fit();
        }
    }

    async fn discover(
        &self,
        server: &Server,
        contract_id: &str,
    ) -> Result<Arc<DiscoveredInterface>, SpecError> {
        let hash = server.resolve_contract_wasm_hash(contract_id).await?;
        if let Some(interface) = self.get(&hash) {
            return Ok(interface);
        }

        let wasm = server.get_contract_wasm_by_hash(hash).await?;
        let interface = Arc::new(DiscoveredInterface {
            spec: ContractSpec::from_wasm(&wasm)?,
            metadata: ContractMetadata::from_wasm(&wasm)?,
        });
        // Only share the result across contracts if the bytes match the requested hash.
        if self.capacity > 0 && Sha256Hasher::hash(&wasm) == hash {
            self.insert(hash, Arc::clone(&interface));
        }
        Ok(interface)
    }

    fn insert(&self, hash: [u8; 32], interface: Arc<DiscoveredInterface>) {
        let mut entries = self.entries.lock().expect("discovery cache lock poisoned");
        // Another caller may have populated the cache while we fetched the Wasm.
        if let Some(index) = entries.iter().position(|(key, _)| *key == hash) {
            entries.remove(index);
        } else if entries.len() == self.capacity {
            entries.pop_front();
        }
        entries.push_back((hash, interface));
    }

    fn get(&self, hash: &[u8; 32]) -> Option<Arc<DiscoveredInterface>> {
        if self.capacity == 0 {
            return None;
        }
        let mut entries = self.entries.lock().expect("discovery cache lock poisoned");
        let index = entries.iter().position(|(key, _)| key == hash)?;
        let entry = entries.remove(index)?;
        let interface = Arc::clone(&entry.1);
        entries.push_back(entry);
        Some(interface)
    }
}

#[cfg(test)]
mod discovery_cache_tests {
    use super::*;

    #[test]
    fn capacity_evicts_least_recently_used_entries() {
        let mut cache = DiscoveryCache::default();
        cache.set_capacity(2);
        let interface = Arc::new(DiscoveredInterface {
            spec: ContractSpec::new(Vec::new()).unwrap(),
            metadata: ContractMetadata::default(),
        });
        cache.insert([1; 32], Arc::clone(&interface));
        cache.insert([2; 32], Arc::clone(&interface));
        assert!(cache.get(&[1; 32]).is_some());

        cache.insert([3; 32], interface);
        assert!(cache.get(&[2; 32]).is_none());
        assert!(cache.get(&[3; 32]).is_some());

        cache.set_capacity(1);
        assert!(cache.get(&[1; 32]).is_none());
        assert!(cache.get(&[3; 32]).is_some());
    }
}

/// A contract interface snapshot discovered over RPC.
///
/// Recreate the client after upgrading a contract. Each construction resolves
/// the current executable; the server can reuse a parsed interface and
/// metadata for a Wasm hash it has already fetched.
pub struct Client<'a> {
    server: &'a Server,
    contract_id: String,
    address: ScAddress,
    interface: Arc<DiscoveredInterface>,
}

impl<'a> Client<'a> {
    /// Discover a contract's interface and metadata, fetching its Wasm on a cache miss.
    pub async fn new(server: &'a Server, contract_id: &str) -> Result<Self, SpecError> {
        let address = Address::new(contract_id)
            .and_then(|a| a.to_sc_address())
            .map_err(|e| SpecError::InvalidSpec(e.to_string()))?;
        if !matches!(address, ScAddress::Contract(_)) {
            return Err(SpecError::InvalidSpec("expected a contract address".into()));
        }
        let interface = server.discovery_cache.discover(server, contract_id).await?;
        Ok(Self {
            server,
            contract_id: contract_id.into(),
            address,
            interface,
        })
    }

    /// Contract ID used for all invocations.
    pub fn contract_id(&self) -> &str {
        &self.contract_id
    }

    /// The discovered interface, including event specifications.
    pub fn spec(&self) -> &ContractSpec {
        &self.interface.spec
    }

    /// Ordered metadata from the same Wasm as the interface.
    pub fn metadata(&self) -> &ContractMetadata {
        &self.interface.metadata
    }

    /// Unverified SEP-47 claims.
    pub fn sep_claims(&self) -> Result<Vec<u32>, SpecError> {
        self.metadata().sep_claims()
    }

    /// Validate and convert arguments, producing a reusable invocation.
    pub fn call<A: Serialize>(
        &self,
        function: &str,
        args: &A,
    ) -> Result<Invocation<'_, 'a>, SpecError> {
        let args = self.spec().encode_args(function, args)?;
        let operation = Operation::new()
            .invoke_contract(&self.contract_id, function, args, None)
            .map_err(|e| SpecError::Conversion(format!("{e:?}")))?;
        Ok(Invocation {
            client: self,
            function: function.into(),
            operation,
        })
    }
}

/// A validated function name and encoded native arguments.
pub struct Invocation<'c, 's> {
    client: &'c Client<'s>,
    function: String,
    operation: stellar_baselib::xdr::Operation,
}

impl Invocation<'_, '_> {
    /// The existing low-level operation, for custom transaction/auth workflows.
    pub fn operation(&self) -> stellar_baselib::xdr::Operation {
        self.operation.clone()
    }

    /// Build an unsigned transaction. The source account is a snapshot and is
    /// not advanced; callers must manage sequence numbers for concurrent sends.
    pub fn transaction(
        &self,
        source: &Account,
        network: &str,
        options: &InvocationOptions,
    ) -> Result<Transaction, SpecError> {
        if options.timeout_seconds <= 0 {
            return Err(SpecError::Conversion("timeout must be positive".into()));
        }
        let mut source = source.clone();
        let mut builder = TransactionBuilder::new(&mut source, network, None);
        builder.fee(options.fee).add_operation(self.operation());
        builder
            .set_timeout(options.timeout_seconds)
            .map_err(SpecError::Conversion)?;
        Ok(builder.build())
    }

    /// Simulate a call and return a native value, without submitting it.
    pub async fn simulate<T: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
    ) -> Result<T, CallError> {
        self.try_simulate(source, network).await
    }

    /// Simulate with a caller-defined contract error enum. Derive
    /// `serde::Deserialize` on `E`; variant names must match the specification
    /// (or use Serde rename attributes).
    pub async fn try_simulate<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
    ) -> Result<T, CallError<E>> {
        self.try_simulate_with_options(source, network, InvocationOptions::default())
            .await
    }

    /// Simulate with explicit fee, timeout, and authentication settings.
    pub async fn try_simulate_with_options<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
        options: InvocationOptions,
    ) -> Result<T, CallError<E>> {
        let tx = self.transaction(source, network, &options)?;
        let sim = self
            .client
            .server
            .simulate_transaction(&tx, options.simulation)
            .await?;
        self.simulated_value(&sim)
    }

    /// Prepare an unsigned transaction and return its predicted native value.
    pub async fn prepare<T: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
    ) -> Result<PreparedInvocation<T>, CallError> {
        self.try_prepare(source, network, InvocationOptions::default())
            .await
    }

    /// Prepare with custom options and caller-defined error variants. Simulation
    /// is performed exactly once and reused by the existing assembly path.
    pub async fn try_prepare<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
        options: InvocationOptions,
    ) -> Result<PreparedInvocation<T>, CallError<E>> {
        let tx = self.transaction(source, network, &options)?;
        let sim = self
            .client
            .server
            .simulate_transaction(&tx, options.simulation)
            .await?;
        self.check_simulation::<E>(&sim)?;
        // Restoration is a distinct actionable error, not a missing return value.
        if let Some((fee, data)) = sim.try_restore_transaction_data()? {
            return Err(crate::error::Error::RestorationRequired(fee, data).into());
        }
        let value = self.simulated_value(&sim)?;
        // Guard the older assembly helper's required-field assumptions.
        if sim
            .min_resource_fee
            .as_ref()
            .and_then(|s| s.parse::<u32>().ok())
            .and_then(|fee| tx.fee.checked_add(fee))
            .is_none()
            || sim.try_transaction_data()?.is_none()
        {
            return Err(CallError::InvalidResponse(
                "missing or invalid assembly data".into(),
            ));
        }
        Ok(PreparedInvocation {
            transaction: assemble_transaction(&tx, sim)?,
            simulated_value: value,
        })
    }

    /// Prepare, sign the envelope locally, send and decode the confirmed value.
    ///
    /// The source snapshot is not advanced. Additional Soroban authorizers
    /// require the explicit prepare/authorize/sign/submit_signed workflow.
    pub async fn submit<T: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
        signers: &[Keypair],
    ) -> Result<ConfirmedInvocation<T>, CallError> {
        self.try_submit(source, network, signers, InvocationOptions::default())
            .await
    }

    /// Submit with explicit invocation options and caller-defined contract errors.
    pub async fn try_submit<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        source: &Account,
        network: &str,
        signers: &[Keypair],
        options: InvocationOptions,
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        if let Some(signer) = signers.iter().find(|signer| !signer.can_sign()) {
            return Err(CallError::InvalidSigner(signer.public_key()));
        }
        let mut prepared = self.try_prepare::<T, E>(source, network, options).await?;
        if prepared
            .auth_entries()?
            .iter()
            .any(|entry| !matches!(entry.credentials, SorobanCredentials::SourceAccount))
        {
            return Err(CallError::AuthorizationRequired);
        }
        // Validate mutable transaction fields before using the legacy signing API.
        prepared
            .transaction
            .try_signature_base()
            .map_err(|_| crate::error::Error::TransactionError)?;
        prepared.transaction.sign(signers);
        self.submit_signed(&prepared.transaction).await
    }

    /// Send a caller-signed envelope, wait and decode this invocation's result.
    ///
    /// Does not mutate, sign, simulate or automatically retry submission. The
    /// caller must supply an envelope for this call and finalize its auth,
    /// resources and signatures first. Ordinary and fee-bump envelopes work alike.
    pub async fn submit_signed<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        transaction: impl TransactionEnvelopeSource,
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        self.submit_signed_with_timeout(transaction, DEFAULT_CONFIRMATION_TIMEOUT)
            .await
    }

    /// Submit a signed envelope with an explicit confirmation timeout.
    ///
    /// This timeout is independent of the transaction's on-chain expiration.
    /// A confirmation error preserves the hash; check it before sending again.
    pub async fn submit_signed_with_timeout<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        transaction: impl TransactionEnvelopeSource,
        max_wait: Duration,
    ) -> Result<ConfirmedInvocation<T>, CallError<E>> {
        let sent = self.client.server.send_transaction(transaction).await?;
        if !matches!(
            sent.status,
            SendTransactionStatus::Pending | SendTransactionStatus::Duplicate
        ) {
            return Err(CallError::SubmissionRejected(Box::new(sent)));
        }
        let response = self
            .client
            .server
            .wait_transaction(&sent.hash, max_wait)
            .await
            .map_err(|(source, last_response)| CallError::Confirmation {
                hash: sent.hash.clone(),
                source: Box::new(source),
                last_response: last_response.map(Box::new),
            })?;
        let value = self.decode_transaction(&response)?;
        let ledger = response
            .ledger
            .ok_or_else(|| CallError::InvalidResponse("missing confirmed ledger".into()))?;
        Ok(ConfirmedInvocation {
            value,
            hash: sent.hash,
            ledger,
            response,
        })
    }

    /// Decode the actual confirmed transaction result, not its simulation.
    pub fn decode_transaction<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        result: &TransactionDetails,
    ) -> Result<T, CallError<E>> {
        match result.status {
            TransactionStatus::Success => {
                let value = result
                    .to_result_meta()
                    .and_then(|(_, v)| v)
                    .ok_or_else(|| {
                        CallError::InvalidResponse("missing confirmed return value".into())
                    })?;
                self.decode_value(&value)
            }
            TransactionStatus::Failed => {
                let events = result.to_diagnostic_events().unwrap_or_default();
                if let Some(code) = root_contract_error(&events, &self.client.address) {
                    return Err(self.contract_error(code));
                }
                Err(CallError::InvalidResponse(
                    "transaction failed; no structured contract error available".into(),
                ))
            }
            _ => Err(CallError::InvalidResponse(
                "transaction is not confirmed".into(),
            )),
        }
    }

    fn simulated_value<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        sim: &SimulateTransactionResponse,
    ) -> Result<T, CallError<E>> {
        self.check_simulation(sim)?;
        if let Some((fee, data)) = sim.try_restore_transaction_data()? {
            return Err(crate::error::Error::RestorationRequired(fee, data).into());
        }
        let (value, _) = sim
            .try_result()?
            .ok_or_else(|| CallError::InvalidResponse("missing simulation result".into()))?;
        self.decode_value(&value)
    }

    fn decode_value<T: DeserializeOwned, E: DeserializeOwned>(
        &self,
        value: &ScVal,
    ) -> Result<T, CallError<E>> {
        if let ScVal::Error(ScError::Contract(code)) = value {
            return Err(self.contract_error(*code));
        }
        Ok(self.client.spec().decode_result(&self.function, value)?)
    }

    fn check_simulation<E: DeserializeOwned>(
        &self,
        sim: &SimulateTransactionResponse,
    ) -> Result<(), CallError<E>> {
        if let Some(message) = &sim.error {
            let diagnostics = sim.to_events().unwrap_or_default();
            if let Some(code) = root_contract_error(&diagnostics, &self.client.address) {
                return Err(self.contract_error(code));
            }
            return Err(CallError::Simulation {
                message: message.clone(),
                diagnostics,
            });
        }
        Ok(())
    }

    fn contract_error<E: DeserializeOwned>(&self, code: u32) -> CallError<E> {
        let failure = self.client.spec().contract_error(&self.function, code);
        if failure.candidates.len() == 1 {
            if let Ok(variant) = serde_json::from_value(serde_json::Value::String(
                failure.candidates[0].variant.clone(),
            )) {
                return CallError::Contract(variant);
            }
        }
        // The default structured error type can be deserialized from its full
        // representation without inventing a symbolic variant.
        if let Ok(value) = serde_json::from_value(
            serde_json::to_value(&failure).expect("serializable error details"),
        ) {
            return CallError::Contract(value);
        }
        CallError::UnknownContract(failure)
    }
}

impl ContractSpec {
    /// Resolve a contract code without assuming its enum is named `Error`.
    /// A function's explicit error UDT takes precedence over other enums.
    pub fn contract_error(&self, function: &str, code: u32) -> ContractFailure {
        let error_type = self
            .function(function)
            .ok()
            .and_then(|f| f.outputs.first())
            .and_then(|t| match t {
                ScSpecTypeDef::Result(r) => match r.error_type.as_ref() {
                    ScSpecTypeDef::Udt(u) => Some(u.name.as_slice()),
                    _ => None,
                },
                _ => None,
            });
        let candidates = self
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                ScSpecEntry::UdtErrorEnumV0(e)
                    if error_type.is_none_or(|name| e.name.as_slice() == name) =>
                {
                    Some(e)
                }
                _ => None,
            })
            .flat_map(|e| {
                e.cases
                    .iter()
                    .filter(move |c| c.value == code)
                    .map(move |c| ErrorCase {
                        enum_name: e.name.to_utf8_string_lossy(),
                        variant: c.name.to_utf8_string_lossy(),
                        doc: c.doc.to_utf8_string_lossy(),
                    })
            })
            .collect();
        ContractFailure { code, candidates }
    }
}

// Only inspect the final diagnostic error, and only attribute a contract code
// to this invocation if it belongs to the root contract. Earlier errors may
// have been caught by the contract, including failures of nested calls.
fn root_contract_error(events: &[DiagnosticEvent], address: &ScAddress) -> Option<u32> {
    let ScAddress::Contract(root) = address else {
        return None;
    };
    let event = events.iter().rev().find(|d| {
        let ContractEventBody::V0(body) = &d.event.body;
        !d.in_successful_contract_call
            && d.event.type_ == ContractEventType::Diagnostic
            && matches!(body.topics.first(), Some(ScVal::Symbol(s)) if s.as_slice() == b"error")
    })?;
    if event.event.contract_id.as_ref() != Some(root) {
        return None;
    }
    let ContractEventBody::V0(body) = &event.event.body;
    match body.topics.get(1) {
        Some(ScVal::Error(ScError::Contract(code))) => Some(*code),
        _ => None,
    }
}
