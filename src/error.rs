/// Error Handling in `soroban_client` crate
/// This module defines all possible error types used in the `soroban_client` crate.
use stellar_baselib::xdr::SorobanTransactionData;
use thiserror::Error;

/// Possible error for AuthMode in simulation request
#[derive(Error, Debug)]
pub enum AuthModeError {
    /// Error while converting AuthMode
    #[error("Invalid auth mode: {0}, should be one of 'enforce', 'record', 'record_allow_nonroot' or be omitted")]
    Invalid(String),
}

/// Possible error types
///
/// New variants may be added in minor releases, so matches must include a `_` arm.
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Error for invalid RPC URL
    #[error(transparent)]
    InvalidRpc(#[from] InvalidRpcUrl),
    /// Error when XDR processing fails
    #[error("XdrError")]
    XdrError,
    /// Error when JSON parsing fails, with a descriptive message
    #[error("JsonError: could not parse {0}")]
    JsonError(String),
    /// Error for network-related failures
    #[error("NetworkError")]
    NetworkError(#[from] reqwest::Error),
    /// Error when an account is not found
    #[error("AccountError")]
    AccountNotFound,
    /// Error when contract data is missing
    #[error("ContractError")]
    ContractDataNotFound,
    /// Error when an address given as input cannot be parsed, with a descriptive
    /// message
    #[error("InvalidAddress: {0}")]
    InvalidAddress(String),
    /// Error when an address given as input is valid but not allowed in this
    /// context, with a descriptive message
    #[error("AddressNotAllowed: {0}")]
    AddressNotAllowed(String),
    /// Error when the contract wasm byte-code is missing, or when the contract has no
    /// wasm at all (built-in Stellar Asset Contract)
    #[error("ContractCodeNotFound")]
    ContractCodeNotFound,
    /// Error when a CAP-85 external executable reference is owned by a non-contract
    /// address, which cannot hold the tag entry that names the wasm
    #[error("ExternalRefOwnerNotContract: the executable owner must be a contract address")]
    ExternalRefOwnerNotContract,
    /// Error when a CAP-85 external executable tag entry does not hold a 32-byte wasm hash
    #[error("InvalidExternalRefTagEntry: the tag entry does not hold a 32-byte wasm hash")]
    InvalidExternalRefTagEntry,
    /// Error for general transaction failures
    #[error("TransactionError")]
    TransactionError,
    /// A SEP-29 destination requires a memo on the transaction.
    #[error(
        "Destination {account_id} at operation index {operation_index} requires a transaction memo"
    )]
    AccountRequiresMemo {
        /// The destination's Stellar account address.
        account_id: String,
        /// The zero-based index of the first operation paying this destination.
        operation_index: usize,
    },
    /// Error for invalid Soroban transactions
    #[error("InvalidSorobanTransaction")]
    InvalidSorobanTransaction,
    /// Error when a simulation fails
    #[error("SimulationFailed: `{0}`")]
    SimulationFailed(String),
    /// Error when restoration is required with additional data
    #[error("RestorationRequired")]
    RestorationRequired(i64, SorobanTransactionData),
    /// Error for RPC failures, includes code and message
    #[error("RPCError {code}: {message}")]
    RPCError {
        /// The error code returned from the RPC
        code: i32,
        /// The error message returned from the RPC
        message: String,
    },
    /// Unexpected error, should be reported
    #[error("UnexpectedError")]
    UnexpectedError,
    /// Error when Friendbot is not available on the current network
    #[error("NoFriendbot")]
    NoFriendbot,
    /// Error when a timeout occurs
    #[error("Timeout of {0}s reached after {1}s while waiting for a transaction to complete")]
    WaitTransactionTimeout(u64, u64),
    /// Error when a function is not implemented, you probably need to enable a feature
    #[error("NotImplemented: `{0}`")]
    NotImplemented(String),
}

/// Possible  errors for invalid RPC URLs
#[derive(Error, Debug)]
pub enum InvalidRpcUrl {
    /// Error when the URL scheme is not HTTP or HTTPS
    #[error("The RPC Url scheme should be http or https")]
    NotHttpScheme,
    /// Error when insecure HTTP URLs are used without explicit permission
    #[error("Http scheme requires the option allow_http: true")]
    UnsecureHttpNotAllowed,
    /// Error when the provided URL is invalid
    #[error("InvalidUrl")]
    InvalidUri,
}
