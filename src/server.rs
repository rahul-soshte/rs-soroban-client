use crate::jsonrpc::{JsonRpc, Response};
use crate::transaction::{assemble_transaction, TransactionEnvelopeSource};
use crate::{error, soroban_rpc::*};
use crate::{error::*, friendbot};
use futures::TryFutureExt;
use serde_json::json;
use std::option::Option;
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
};
use stellar_baselib::account::Account;
use stellar_baselib::account::AccountBehavior;
use stellar_baselib::address::{Address, AddressTrait};
use stellar_baselib::keypair::KeypairBehavior;
use stellar_baselib::transaction::{Transaction, TransactionBehavior};
use stellar_baselib::xdr::{
    AccountId, ContractDataDurability, ContractExecutable, ContractExecutableExternalRef,
    FeeBumpTransactionInnerTx, Hash, LedgerEntryData, LedgerKey, LedgerKeyAccount,
    LedgerKeyContractCode, LedgerKeyContractData, LedgerKeyData, Limits, Memo, MuxedAccount,
    OperationBody, PublicKey, ScAddress, ScVal, String64, TransactionEnvelope, WriteXdr,
};
use tokio::time::{sleep, Instant};

/// The default transaction submission timeout for RPC requests, in milliseconds.
pub const SUBMIT_TRANSACTION_TIMEOUT: u32 = 60 * 1000;

/// Options for submitting a transaction with [`Server::send_transaction_with_options`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SendTransactionOptions {
    /// Skip the SEP-29 memo requirement check for this submission. Defaults to `false`.
    pub skip_memo_required_check: bool,
}

/// An account and the result of its SEP-29 memo requirement lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoRequirement {
    /// The queried account.
    pub account_id: AccountId,
    /// True only when the account's `config.memo_required` entry is exactly `b"1"`.
    pub required: bool,
}

// Muxed addresses are accepted as transfer arguments, never in storage keys.
fn contains_muxed_address(value: &ScVal) -> bool {
    match value {
        ScVal::Address(ScAddress::MuxedAccount(_) | ScAddress::MuxedContract(_)) => true,
        ScVal::Vec(Some(values)) => values.iter().any(contains_muxed_address),
        ScVal::Map(Some(entries)) => entries
            .iter()
            .any(|entry| contains_muxed_address(&entry.key) || contains_muxed_address(&entry.val)),
        _ => false,
    }
}

/// Representation of the ledger entry durability to be used with [Server::get_contract_data]
#[derive(Debug, PartialEq, Eq)]
pub enum Durability {
    /// Temporary storage, cannot be restored
    Temporary,
    /// Persistent storage, archived when the TTL is expired, can be restored
    Persistent,
}

impl Durability {
    fn to_xdr(&self) -> ContractDataDurability {
        match self {
            Durability::Temporary => ContractDataDurability::Temporary,
            Durability::Persistent => ContractDataDurability::Persistent,
        }
    }
}

/// Set the boundaries while fetching data from the RPC
///
/// `From(start) and FromTo(start, end)`
/// `start` is the ledger sequence number to start fetching responses from (inclusive). This
/// method will return an error if startLedger is less than the oldest ledger stored in this node,
/// or greater than the latest ledger seen by this node.
///
/// `end` is the ledger sequence number represents the end of search window (exclusive)
///
/// `Cursor(cursor)`
/// A unique identifier (specifically, a [TOID]) that points to a specific location in a collection
/// of responses and is pulled from the paging_token value of a record. When a cursor is provided,
/// RPC will not include the element whose ID matches the cursor in the response: only elements
/// which appear after the cursor will be included.
///
/// [TOID]: https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0035.md#specification
pub enum Pagination {
    /// Fetch events starting at this ledger sequence
    From(u32),
    /// Fetch events from and up to these ledger sequences
    FromTo(u32, u32),
    /// Fetch events after this cursor
    Cursor(String),
}
/// List of filters for the returned events. Events matching any of the filters are included.
/// To match a filter, an event must match both a contractId and a topic. Maximum 5 filters are
/// allowed per request.
pub struct EventFilter {
    event_type: EventType,
    contract_ids: Vec<String>,
    topics: Vec<Vec<Topic>>,
}

/// Topic to match on in the filter
#[derive(Clone, Debug)]
pub enum Topic {
    /// Match this topic `ScVal`
    Val(ScVal),
    /// Match any topic
    Any,
    /// Match any topic including more topics (can only be the last [Topic])
    Greedy,
}
impl EventFilter {
    /// Start building a new filter for this [EventType]
    pub fn new(event_type: EventType) -> Self {
        EventFilter {
            event_type,
            contract_ids: Vec::new(),
            topics: Vec::new(),
        }
    }

    /// Include this `contract_id` in the filter. If omitted, return events for all contracts.
    /// Maximum 5 contract IDs are allowed per request.
    pub fn contract(self, contract_id: &str) -> Self {
        let mut contract_ids = self.contract_ids.to_vec();
        contract_ids.push(contract_id.to_string());
        EventFilter {
            contract_ids,
            ..self
        }
    }

    /// List of topic filters. If omitted, query for all events. If multiple filters are specified,
    /// events will be included if they match any of the filters. Maximum 5 filters are allowed
    /// per request.
    pub fn topic(self, filer: Vec<Topic>) -> Self {
        let mut topics = self.topics.to_vec();
        topics.push(filer);
        EventFilter { topics, ..self }
    }

    fn event_type(&self) -> Option<String> {
        match self.event_type {
            EventType::Contract => Some("contract".to_string()),
            EventType::System => Some("system".to_string()),
            EventType::Diagnostic => Some("diagnostic".to_string()),
            EventType::All => None,
        }
    }

    fn contracts(&self) -> Vec<String> {
        self.contract_ids.to_vec()
    }

    fn topics(&self) -> Vec<Vec<String>> {
        self.topics
            .iter()
            .map(|v| {
                v.iter()
                    .map(|vv| match vv {
                        Topic::Val(sc_val) => sc_val
                            .to_xdr_base64(Limits::none())
                            .expect("ScVal cannot be converted to base64"),
                        Topic::Any => "*".to_string(),
                        Topic::Greedy => "**".to_string(),
                    })
                    .collect()
            })
            .collect()
    }
}

/// Contains configuration for how resources will be calculated when simulating transactions.
#[derive(Debug, Clone, Default)]
pub struct SimulationOptions {
    /// Allow this many extra instructions when budgeting resources.
    pub cpu_instructions: u64,
    /// The auth mode to apply to the simulation, if None enforce if auth entries are present, record otherwise
    pub auth_mode: Option<AuthMode>,
    /// Ask the RPC for CAP-0071 v2 auth credentials
    /// ([SorobanCredentials::AddressV2]) instead of the legacy
    /// [SorobanCredentials::Address] when simulating in recording mode.
    ///
    /// When `None` (default) the SDK sends `useUpgradedAuth: true`: as of
    /// Protocol 28 the default is flipped to v2 credentials, matching
    /// js-stellar-sdk v17. Pass `Some(false)` to keep receiving legacy v1
    /// credentials.
    ///
    /// Entries returned with v2 credentials must be signed with the
    /// address-bound preimage. [authorize_entry] handles both arms already, so
    /// signing an entry returned by an upgraded simulation works without any
    /// change on the caller side. Hand-rolled signing code that hardcodes
    /// `ENVELOPE_TYPE_SOROBAN_AUTHORIZATION` will produce signatures the host
    /// rejects, so audit it before relying on the default.
    ///
    /// This flag is transitional. RPC 30 still accepts it, including the
    /// explicit legacy opt-out, but a future RPC release may remove it.
    ///
    /// [SorobanCredentials::Address]: stellar_baselib::xdr::SorobanCredentials::Address
    /// [SorobanCredentials::AddressV2]: stellar_baselib::xdr::SorobanCredentials::AddressV2
    /// [authorize_entry]: stellar_baselib::authorize_entry::authorize_entry
    pub use_upgraded_auth: Option<bool>,
}

/// Select the auth mode to apply to the simulation
#[derive(Debug, Clone)]
pub enum AuthMode {
    /// Always enforcement mode, even with an empty list of auths
    Enforce,
    /// Always recording mode, failing if any auth exists
    Record,
    /// Like [AuthMode::Record] but allowing non-root authorization
    RecordAllowNonRoot,
}

impl FromStr for AuthMode {
    type Err = error::AuthModeError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "enforce" => Ok(Self::Enforce),
            "record" => Ok(Self::Record),
            "record_allow_nonroot" => Ok(Self::RecordAllowNonRoot),

            e => Err(AuthModeError::Invalid(e.to_string())),
        }
    }
}

impl From<AuthMode> for &str {
    fn from(val: AuthMode) -> Self {
        match val {
            AuthMode::Enforce => "enforce",
            AuthMode::Record => "record",
            AuthMode::RecordAllowNonRoot => "record_allow_nonroot",
        }
    }
}

/// Additionnal options
#[derive(Debug)]
pub struct Options {
    /// If true, using a non HTTPS RPC will not throw an error
    pub allow_http: bool,
    /// Timeout in seconds (default: 10)
    pub timeout: u64,
    /// Additionnal headers to use while requesting the RPC
    pub headers: HashMap<String, String>,
    /// Optional friendbot URL
    pub friendbot_url: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            allow_http: false,
            timeout: 10,
            headers: Default::default(),
            friendbot_url: None,
        }
    }
}

/// The main struct to use to interact with the stellar RPC
#[derive(Debug)]
pub struct Server {
    client: JsonRpc,
    friendbot_url: Option<String>,
}

impl Server {
    /// # Instantiate a new [Server]
    ///
    /// ```rust
    /// use soroban_client::*;
    /// let rpc = Server::new("https://soroban-testnet.stellar.org", Options::default());
    /// ```
    pub fn new(server_url: &str, opts: Options) -> Result<Self, Error> {
        let server_url = reqwest::Url::from_str(server_url)
            .map_err(|_e| Error::InvalidRpc(InvalidRpcUrl::InvalidUri))?;
        let allow_http = opts.allow_http;
        match server_url.scheme() {
            "https" => {
                // good
            }
            "http" if allow_http => {
                // good
            }
            "http" if !allow_http => {
                return Err(Error::InvalidRpc(InvalidRpcUrl::UnsecureHttpNotAllowed));
            }
            _ => {
                return Err(Error::InvalidRpc(InvalidRpcUrl::NotHttpScheme));
            }
        };

        Ok(Server {
            client: JsonRpc::new(server_url, opts.timeout, opts.headers),
            friendbot_url: opts.friendbot_url,
        })
    }

    // RPC method implementations -------------------------------

    /// # Call to RPC method [getEvents]
    ///
    /// Clients can request a filtered list of events emitted by a given ledger range.
    ///
    /// Stellar-RPC will support querying within a maximum 7 days of recent ledgers.
    ///
    /// Note, this could be used by the client to only prompt a refresh when there is a new ledger
    /// with relevant events. It should also be used by backend Dapp components to "ingest" events
    /// into their own database for querying and serving.
    ///
    /// If making multiple requests, clients should deduplicate any events received, based on the
    /// event's unique id field. This prevents double-processing in the case of duplicate events
    /// being received.
    ///
    /// By default stellar-rpc retains the most recent 24 hours of events.
    ///
    /// # Example
    /// ```rust
    /// // Fetch 12 events from ledger 67000 for contract "CAA..."
    /// # use soroban_client::soroban_rpc::*;
    /// # use soroban_client::*;
    /// # use soroban_client::error::Error;
    /// # async fn events() -> Result<(), Error> {
    /// # let server = Server::new("https://rpc.server", Options::default())?;
    /// let events = server.get_events(
    ///     Pagination::From(67000),
    ///     vec![
    ///         EventFilter::new(EventType::All).contract("CAA...")
    ///     ],
    ///     12
    /// ).await?;
    /// # return Ok(()); }
    ///
    /// ```
    ///
    /// [getEvents]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getEvents
    ///
    pub async fn get_events(
        &self,
        ledger: Pagination,
        filters: Vec<EventFilter>,
        limit: impl Into<Option<u32>>,
    ) -> Result<GetEventsResponse, Error> {
        let (start_ledger, end_ledger, cursor) = match ledger {
            Pagination::From(s) => (Some(s), None, None),
            Pagination::FromTo(s, e) => (Some(s), Some(e), None),
            Pagination::Cursor(c) => (None, None, Some(c)),
        };
        let filters = filters
            .into_iter()
            .map(|v| {
                //
                json!({
                    "type": v.event_type(),
                    "contractIds": v.contracts(),
                    "topics": v.topics(),
                })
            })
            .collect::<Vec<serde_json::Value>>();

        let params = json!(
        {
            "startLedger": start_ledger,
            "endLedger": end_ledger,
            "filters": filters,
            "pagination": {
                "cursor": cursor,
                "limit": limit.into()
            }
        }
        );

        let response = self.client.post("getEvents", params).await?;
        handle_response(response)
    }

    /// # Call to RPC method [getFeeStats]
    ///
    /// Statistics for charged inclusion fees. The inclusion fee statistics are calculated from
    /// the inclusion fees that were paid for the transactions to be included onto the ledger. For
    /// Soroban transactions and Stellar transactions, they each have their own inclusion fees and
    /// own surge pricing. Inclusion fees are used to prevent spam and prioritize transactions
    /// during network traffic surge.
    ///
    /// [getFeeStats]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getFeeStats
    ///
    pub async fn get_fee_stats(&self) -> Result<GetFeeStatsResponse, Error> {
        let response = self
            .client
            .post("getFeeStats", serde_json::Value::Null)
            .await?;
        handle_response(response)
    }

    /// # Call to RPC method [getHealth]
    ///
    /// General node health check.
    ///
    /// [getHealth]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getHealth
    ///
    pub async fn get_health(&self) -> Result<GetHealthResponse, Error> {
        let response = self
            .client
            .post("getHealth", serde_json::Value::Null)
            .await?;
        handle_response(response)
    }

    /// # Call to RPC method [getLatestLedger]
    ///
    /// For finding out the current latest known ledger of this node. This is a subset of the
    /// ledger info from Horizon.
    ///
    /// [getLatestLedger]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getLatestLedger
    ///
    pub async fn get_latest_ledger(&self) -> Result<GetLatestLedgerResponse, Error> {
        let response = self
            .client
            .post("getLatestLedger", serde_json::Value::Null)
            .await?;
        handle_response(response)
    }

    /// # Call to RPC method [getLedgerEntries]
    ///
    /// For reading the current value of ledger entries directly.
    ///
    /// This method enables the retrieval of various ledger states, such as accounts, trustlines,
    /// offers, data, claimable balances, and liquidity pools. It also provides direct access to
    /// inspect a contract's current state, its code, or any other ledger entry. This serves as a
    /// primary method to access your contract data which may not be available via
    /// [events][Server::get_events] or
    /// [simulate_transaction][Server::simulate_transaction].
    ///
    /// To fetch contract wasm byte-code, use the ContractCode ledger entry key.
    ///
    /// [getLedgerEntries]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getLedgerEntries
    ///
    pub async fn get_ledger_entries(
        &self,
        keys: Vec<LedgerKey>,
    ) -> Result<GetLedgerEntriesResponse, Error> {
        let keys: Result<Vec<String>, Error> = keys
            .into_iter()
            .map(|k| k.to_xdr_base64(Limits::none()).map_err(|_| Error::XdrError))
            .collect();

        match keys {
            Ok(keys) => {
                let params = json!({"keys": keys});
                let response: Response<GetLedgerEntriesResponse> =
                    self.client.post("getLedgerEntries", params).await?;

                handle_response(response)
            }
            Err(err) => Err(err),
        }
    }

    /// # Call to RPC method [getLedgers]
    ///
    /// The getLedgers method returns a detailed list of ledgers starting from the user specified
    /// starting point that you can paginate as long as the pages fall within the history
    /// retention of their corresponding RPC provider.
    ///
    /// [getLedgers]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getLedgers
    pub async fn get_ledgers(
        &self,
        ledger: Pagination,
        limit: impl Into<Option<u32>>,
    ) -> Result<GetLedgersResponse, Error> {
        let (start_ledger, cursor) = match ledger {
            Pagination::From(s) => (Some(s), None),
            Pagination::FromTo(s, _) => (Some(s), None),
            Pagination::Cursor(c) => (None, Some(c)),
        };
        let params = json!(
        {
            "startLedger": start_ledger,
            "pagination": {
                "cursor": cursor,
                "limit": limit.into()
            }
        }
        );

        let response = self.client.post("getLedgers", params).await?;
        handle_response(response)
    }

    /// # Call to RPC method [getNetwork]
    ///
    /// General information about the currently configured network. This response will contain all
    /// the information needed to successfully submit transactions to the network this node serves.
    ///
    /// [getNetwork]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getNetwork
    pub async fn get_network(&self) -> Result<GetNetworkResponse, Error> {
        let response = self
            .client
            .post("getNetwork", serde_json::Value::Null)
            .await?;
        handle_response(response)
    }

    /// # Call to RPC method [getTransaction]
    ///
    /// The getTransaction method provides details about the specified transaction.
    ///
    /// Clients are expected to periodically query this method to ascertain when a transaction has
    /// been successfully recorded on the blockchain. The stellar-rpc system maintains a restricted
    /// history of recently processed transactions, with the default retention window set at 24
    /// hours.
    ///
    /// For private soroban-rpc instances, it is possible to modify the retention window
    /// value by adjusting the transaction-retention-window configuration setting, but we do not
    /// recommend values longer than 7 days. For debugging needs that extend beyond this timeframe,
    /// it is advisable to index this data yourself, employ a third-party indexer, or query Hubble
    /// (our public BigQuery data set).
    ///
    /// [getTransaction]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getTransaction
    ///
    pub async fn get_transaction(&self, hash: &str) -> Result<GetTransactionResponse, Error> {
        let params = json!({
                "hash": hash
        });

        let response = self.client.post("getTransaction", params).await?;
        handle_response(response)
    }

    /// # Call to RPC method [getTransactions]
    ///
    /// The getTransactions method return a detailed list of transactions starting from the user
    /// specified starting point that you can paginate as long as the pages fall within the
    /// history retention of their corresponding RPC provider.
    ///
    /// In [Pagination::FromTo(start, end)], the `end` has no effect for `get_transactions`.
    ///
    /// [getTransactions]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getTransactions
    pub async fn get_transactions(
        &self,
        ledger: Pagination,
        limit: impl Into<Option<u32>>,
    ) -> Result<GetTransactionsResponse, Error> {
        let (start_ledger, cursor) = match ledger {
            Pagination::From(s) => (Some(s), None),
            Pagination::FromTo(s, _) => (Some(s), None),
            Pagination::Cursor(c) => (None, Some(c)),
        };
        let params = json!(
        {
            "startLedger": start_ledger,
            "pagination": {
                "cursor": cursor,
                "limit": limit.into()
            }
        }
        );

        let response = self.client.post("getTransactions", params).await?;
        handle_response(response)
    }

    /// # Call to RPC method [getVersionInfo]
    ///
    /// Version information about the RPC and Captive core. RPC manages its own, pared-down
    /// version of Stellar Core optimized for its own subset of needs. we'll refer to this as
    /// a "Captive Core" instance.
    ///
    /// [getVersionInfo]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/getVersionInfo
    pub async fn get_version_info(&self) -> Result<GetVersionInfoResponse, Error> {
        let response = self
            .client
            .post("getVersionInfo", serde_json::Value::Null)
            .await?;
        handle_response(response)
    }

    /// # Call to RPC method [sendTransaction]
    ///
    /// Submit a real transaction to the Stellar network. This is the only way to make changes
    /// on-chain.
    ///
    /// Unlike Horizon, this does not wait for transaction completion. It simply validates and
    /// enqueues the transaction. Clients should call getTransaction to learn about transaction
    /// success/failure.
    ///
    /// This supports all transactions, not only smart contract-related transactions.
    /// Accepts ordinary, fee-bump and parsed transactions, either owned or borrowed.
    /// Existing `send_transaction(tx)` calls remain valid. Fee bumps submit the
    /// complete outer envelope, including both sets of signatures.
    ///
    /// For Soroban, simulate and assemble the inner transaction first, sign it,
    /// then wrap it in a fee bump and sign with the fee payer before submitting.
    ///
    /// Memo-less transactions with non-muxed payment or account-merge destinations
    /// are checked with [`Server::check_memo_required`] before submission.
    ///
    /// [sendTransaction]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/sendTransaction
    ///
    pub async fn send_transaction(
        &self,
        transaction: impl TransactionEnvelopeSource,
    ) -> Result<SendTransactionResponse, Error> {
        self.send_transaction_with_options(transaction, SendTransactionOptions::default())
            .await
    }

    /// Submit a transaction with per-call options. See [`Server::send_transaction`].
    pub async fn send_transaction_with_options(
        &self,
        transaction: impl TransactionEnvelopeSource,
        options: SendTransactionOptions,
    ) -> Result<SendTransactionResponse, Error> {
        let envelope = transaction
            .to_transaction_envelope()
            .map_err(|_| Error::TransactionError)?;
        if !options.skip_memo_required_check {
            self.check_envelope_memo_required(&envelope).await?;
        }

        let transaction_xdr = envelope
            .to_xdr_base64(Limits::none())
            .map_err(|_| Error::XdrError)?;

        let params = json!({
                "transaction": transaction_xdr
            }
        );
        let response = self.client.post("sendTransaction", params).await?;
        handle_response(response)
    }

    /// Check a transaction for [SEP-29] memo requirements without submitting it.
    ///
    /// Accepts the same transaction types as [`Server::send_transaction`], including
    /// fee bumps, for which the inner transaction is checked. No RPC lookup is made
    /// if a memo is present or no payment, path payment, or account merge has a
    /// non-muxed destination.
    ///
    /// Returns [`Error::AccountRequiresMemo`] for the first operation whose destination
    /// requires a missing memo, or an error if the check cannot be completed.
    ///
    /// [SEP-29]: https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0029.md
    pub async fn check_memo_required(
        &self,
        transaction: impl TransactionEnvelopeSource,
    ) -> Result<(), Error> {
        let envelope = transaction
            .to_transaction_envelope()
            .map_err(|_| Error::TransactionError)?;
        self.check_envelope_memo_required(&envelope).await
    }

    /// Look up the SEP-29 memo requirements for the given accounts.
    ///
    /// Returns one result per input in input order, including duplicates. A
    /// missing flag or any value other than `b"1"` yields `required: false`.
    /// This does not check whether an account exists. Each RPC request looks up
    /// flags for up to 200 distinct accounts; an empty input makes no request.
    pub async fn get_memo_requirements(
        &self,
        account_ids: &[AccountId],
    ) -> Result<Vec<MemoRequirement>, Error> {
        let required_accounts = self.lookup_required_memos(account_ids.iter()).await?;
        Ok(account_ids
            .iter()
            .map(|account_id| MemoRequirement {
                account_id: account_id.clone(),
                required: required_accounts.contains(account_id),
            })
            .collect())
    }

    async fn check_envelope_memo_required(
        &self,
        envelope: &TransactionEnvelope,
    ) -> Result<(), Error> {
        let (memo, operations) = match envelope {
            TransactionEnvelope::TxV0(env) => (&env.tx.memo, &env.tx.operations),
            TransactionEnvelope::Tx(env) => (&env.tx.memo, &env.tx.operations),
            TransactionEnvelope::TxFeeBump(env) => {
                let FeeBumpTransactionInnerTx::Tx(inner) = &env.tx.inner_tx;
                (&inner.tx.memo, &inner.tx.operations)
            }
        };
        if *memo != Memo::None {
            return Ok(());
        }

        let mut destinations = Vec::new();
        for (index, operation) in operations.iter().enumerate() {
            let destination = match &operation.body {
                OperationBody::Payment(op) => &op.destination,
                OperationBody::PathPaymentStrictSend(op) => &op.destination,
                OperationBody::PathPaymentStrictReceive(op) => &op.destination,
                OperationBody::AccountMerge(destination) => destination,
                _ => continue,
            };
            let MuxedAccount::Ed25519(public_key) = destination else {
                continue;
            };
            destinations.push((
                index,
                AccountId(PublicKey::PublicKeyTypeEd25519(public_key.clone())),
            ));
        }

        let required_accounts = self
            .lookup_required_memos(destinations.iter().map(|(_, account_id)| account_id))
            .await?;
        if let Some((operation_index, account_id)) = destinations
            .into_iter()
            .find(|(_, account_id)| required_accounts.contains(account_id))
        {
            return Err(Error::AccountRequiresMemo {
                account_id: account_id.to_string(),
                operation_index,
            });
        }
        Ok(())
    }

    async fn lookup_required_memos<'a>(
        &self,
        account_ids: impl Iterator<Item = &'a AccountId>,
    ) -> Result<HashSet<AccountId>, Error> {
        const MAX_LEDGER_KEYS: usize = 200;
        let data_name = String64(
            "config.memo_required"
                .try_into()
                .expect("SEP-29 data name fits"),
        );
        let mut seen = HashSet::new();
        let keys: Vec<_> = account_ids
            .filter(|account_id| seen.insert(*account_id))
            .map(|account_id| {
                LedgerKey::Data(LedgerKeyData {
                    account_id: account_id.clone(),
                    data_name: data_name.clone(),
                })
            })
            .collect();
        let mut required_accounts = HashSet::new();
        for keys in keys.chunks(MAX_LEDGER_KEYS) {
            let mut pending: HashSet<_> = keys.iter().collect();
            let response = self.get_ledger_entries(keys.to_vec()).await?;
            for entry in response.entries.unwrap_or_default() {
                let (LedgerKey::Data(key), LedgerEntryData::Data(data)) =
                    (entry.try_to_key()?, entry.try_to_data()?)
                else {
                    return Err(Error::XdrError);
                };
                if key.account_id != data.account_id
                    || key.data_name != data.data_name
                    || !pending.remove(&LedgerKey::Data(key))
                {
                    return Err(Error::XdrError);
                }
                if data.data_value.0.as_slice() == b"1" {
                    required_accounts.insert(data.account_id);
                }
            }
        }
        Ok(required_accounts)
    }

    /// # Call to RPC method [simulateTransaction]
    ///
    /// Submit a trial contract invocation to simulate how it would be executed by the network.
    /// This endpoint calculates the effective transaction data, required authorizations, and
    /// minimal resource fee. It provides a way to test and analyze the potential outcomes of a
    /// transaction without actually submitting it to the network.
    ///
    /// [simulateTransaction]: https://developers.stellar.org/docs/data/rpc/api-reference/methods/simulateTransaction
    pub async fn simulate_transaction(
        &self,
        transaction: &Transaction,
        options: Option<SimulationOptions>,
    ) -> Result<SimulateTransactionResponse, Error> {
        let transaction_xdr = transaction
            .to_envelope()
            .map_err(|_| Error::TransactionError)?
            .to_xdr_base64(Limits::none())
            .map_err(|_| Error::XdrError)?;

        // CAP-71 default flip (Protocol 28 / js-stellar-sdk v17): ask for v2
        // credentials unless the caller explicitly opts out. `unwrap_or(true)`
        // IS the flip — replacing it with `unwrap_or_default()` would silently
        // revert the SDK to legacy v1 credentials.
        let use_upgraded_auth = options
            .as_ref()
            .and_then(|o| o.use_upgraded_auth)
            .unwrap_or(true);
        let mut params = json!({
            "transaction": transaction_xdr,
            "useUpgradedAuth": use_upgraded_auth,
        });
        // `resourceConfig` is only sent when the caller provided options:
        // omitting it lets the RPC apply its own default instruction leeway
        // (~3M instructions), matching js-stellar-sdk. An explicit
        // `instructionLeeway: 0` would override that default to zero.
        if let Some(resources) = options {
            let map = params.as_object_mut().expect("params is an object");
            map.insert(
                "resourceConfig".into(),
                json!({ "instructionLeeway": resources.cpu_instructions }),
            );
            if let Some(auth_mode) = resources.auth_mode {
                let mode: &str = auth_mode.into();
                map.insert("authMode".into(), json!(mode));
            }
        }

        let response = self.client.post("simulateTransaction", params).await?;
        handle_response(response)
    }

    // Non-RPC method implementations -------------------------------

    /// # Fetch an [Account] to be used to build a transaction
    ///
    /// It uses [Server::get_ledger_entries] to fetch the [LedgerKey::Account]
    ///
    pub async fn get_account(&self, address: &str) -> Result<Account, Error> {
        let account_id = stellar_baselib::keypair::Keypair::from_public_key(address)
            .map_err(|_| Error::AccountNotFound)?
            .xdr_account_id();
        let ledger_key = LedgerKey::Account(LedgerKeyAccount { account_id });

        let resp = self.get_ledger_entries(vec![ledger_key]).await?;
        let entries = resp.entries.unwrap_or_default();
        if entries.is_empty() {
            return Err(Error::AccountNotFound);
        }

        if let LedgerEntryData::Account(account_entry) = entries[0].to_data() {
            Ok(Account::new(address, &account_entry.seq_num.0.to_string()).unwrap())
        } else {
            Err(Error::AccountNotFound)
        }
    }

    /// # Fech the ledger entry specified by the key of the contract
    ///
    /// This can be used to inspect the contract state without using [Server::simulate_transaction]
    /// or to fetch data not available otherwise.
    ///
    /// Returns [Error::InvalidAddress] if `contract` cannot be parsed as an address,
    /// [Error::AddressNotAllowed] if `contract` is not a contract address or `key`
    /// contains a muxed address, and [Error::ContractDataNotFound] if the entry does
    /// not exist.
    ///
    pub async fn get_contract_data(
        &self,
        contract: &str,
        key: ScVal,
        durability: Durability,
    ) -> Result<LedgerEntryResult, Error> {
        let invalid_contract =
            || Error::InvalidAddress(format!("invalid contract address: {contract}"));
        let sc_address = Address::new(contract)
            .map_err(|_| invalid_contract())?
            .to_sc_address()
            .map_err(|_| invalid_contract())?;

        match sc_address {
            ScAddress::Contract(_) => {}
            ScAddress::MuxedAccount(_) | ScAddress::MuxedContract(_) => {
                return Err(Error::AddressNotAllowed(
                    "contract data owner cannot be a muxed address (M... or W...)".into(),
                ));
            }
            _ => {
                return Err(Error::AddressNotAllowed(
                    "contract data owner must be a contract address (C...)".into(),
                ));
            }
        }

        if contains_muxed_address(&key) {
            return Err(Error::AddressNotAllowed(
                "contract data keys cannot contain muxed addresses (M... or W...)".into(),
            ));
        }

        let contract_key = LedgerKey::ContractData(LedgerKeyContractData {
            key: key.clone(),
            contract: sc_address,
            durability: durability.to_xdr(),
        });

        let val = vec![contract_key];

        let response = self.get_ledger_entries(val).await?;

        if let Some(entries) = response.entries {
            if let Some(entry) = entries.first() {
                Ok(entry.clone())
            } else {
                Err(Error::ContractDataNotFound)
            }
        } else {
            Err(Error::ContractDataNotFound)
        }
    }

    /// # Fetch the wasm byte-code of a contract by the hash of its executable
    ///
    /// It uses [Server::get_ledger_entries] with a `ContractCode` ledger entry key.
    pub async fn get_contract_wasm_by_hash(&self, wasm_hash: [u8; 32]) -> Result<Vec<u8>, Error> {
        let key = LedgerKey::ContractCode(LedgerKeyContractCode {
            hash: Hash(wasm_hash),
        });

        let response = self.get_ledger_entries(vec![key]).await?;
        let entries = response.entries.unwrap_or_default();
        let entry = entries.first().ok_or(Error::ContractCodeNotFound)?;

        if let LedgerEntryData::ContractCode(code_entry) = entry.to_data() {
            Ok(code_entry.code.into_vec())
        } else {
            Err(Error::ContractCodeNotFound)
        }
    }

    /// # Fetch the wasm byte-code of the contract deployed at `contract_id`
    ///
    /// The contract instance entry is fetched first to find the executable of the
    /// contract:
    /// - a wasm executable is fetched with [Server::get_contract_wasm_by_hash],
    /// - a CAP-85 external executable reference (Protocol 28) is resolved first with
    ///   [Server::get_external_ref_wasm_hash],
    /// - a built-in Stellar Asset Contract has no wasm and returns
    ///   [Error::ContractCodeNotFound].
    pub async fn get_contract_wasm_by_contract_id(
        &self,
        contract_id: &str,
    ) -> Result<Vec<u8>, Error> {
        let entry = self
            .get_contract_data(
                contract_id,
                ScVal::LedgerKeyContractInstance,
                Durability::Persistent,
            )
            .await?;

        if let LedgerEntryData::ContractData(data) = entry.to_data() {
            if let ScVal::ContractInstance(instance) = data.val {
                return match instance.executable {
                    ContractExecutable::Wasm(hash) => {
                        self.get_contract_wasm_by_hash(hash.into()).await
                    }
                    ContractExecutable::ExternalRef(ext_ref) => {
                        let hash = self.get_external_ref_wasm_hash(ext_ref).await?;
                        self.get_contract_wasm_by_hash(hash).await
                    }
                    // The Stellar Asset Contract is built in the host, it has no wasm.
                    ContractExecutable::StellarAsset => Err(Error::ContractCodeNotFound),
                };
            }
        }
        Err(Error::ContractDataNotFound)
    }

    /// # Resolve a CAP-85 external contract executable reference to its wasm hash
    ///
    /// A contract instance can hold a `CONTRACT_EXECUTABLE_EXTERNAL_REF` executable
    /// (Protocol 28, [CAP-85]) instead of its own wasm hash. The wasm hash lives in
    /// the owner contract's persistent storage, keyed by the `ExecutableTag(tag)`
    /// entry, and is fetched with one [Server::get_ledger_entries] call.
    ///
    /// Returns [Error::ExternalRefOwnerNotContract] if the executable owner is not a
    /// contract address, [Error::ContractDataNotFound] if the tag entry does not exist
    /// (a dangling reference, or an archived entry), and
    /// [Error::InvalidExternalRefTagEntry] if the tag entry does not hold a 32-byte
    /// wasm hash.
    ///
    /// [CAP-85]: https://github.com/stellar/stellar-protocol/blob/master/core/cap-0085.md
    pub async fn get_external_ref_wasm_hash(
        &self,
        ext_ref: ContractExecutableExternalRef,
    ) -> Result<[u8; 32], Error> {
        // Only a contract can hold the tag entry that names the wasm.
        if !matches!(ext_ref.executable_owner, ScAddress::Contract(_)) {
            return Err(Error::ExternalRefOwnerNotContract);
        }

        // The tag identifies the code being deployed and may not be valid
        // UTF-8; build the ledger key from the original bytes.
        let key = LedgerKey::ContractData(LedgerKeyContractData {
            contract: ext_ref.executable_owner,
            key: ScVal::ExecutableTag(ext_ref.tag),
            durability: ContractDataDurability::Persistent,
        });

        let response = self.get_ledger_entries(vec![key]).await?;
        let entries = response.entries.unwrap_or_default();
        let entry = entries.first().ok_or(Error::ContractDataNotFound)?;

        match entry.to_data() {
            LedgerEntryData::ContractData(data) => match data.val {
                ScVal::Bytes(bytes) => bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::InvalidExternalRefTagEntry),
                _ => Err(Error::InvalidExternalRefTagEntry),
            },
            _ => Err(Error::ContractDataNotFound),
        }
    }

    /// # Prepare a transaction to be submited to the network.
    ///
    /// If the transaction simulation is successful, a new transaction is built using the returned
    /// footprint and authorizations.
    ///
    /// The fees are adapted based on the initial fees and the contract resource fees estimated
    /// from the simulation.
    ///
    /// If the simulation returns a restore preamble, this method will return a [Error::RestorationRequired].
    /// This error should be used to build a
    /// [stellar_baselib::xdr::OperationBody::RestoreFootprint]
    ///
    pub async fn prepare_transaction(
        &self,
        transaction: &Transaction,
    ) -> Result<Transaction, Error> {
        self.prepare_with(transaction, None).await
    }

    /// # Prepare a transaction, controlling the simulation options
    ///
    /// Same as [Server::prepare_transaction] but the given [SimulationOptions] are
    /// used for the underlying [Server::simulate_transaction] call. Use this for
    /// example to opt out of the CAP-71 v2 auth credentials default with
    /// [SimulationOptions::use_upgraded_auth] set to `Some(false)`.
    pub async fn prepare_transaction_with_options(
        &self,
        transaction: &Transaction,
        options: SimulationOptions,
    ) -> Result<Transaction, Error> {
        self.prepare_with(transaction, Some(options)).await
    }

    async fn prepare_with(
        &self,
        transaction: &Transaction,
        options: Option<SimulationOptions>,
    ) -> Result<Transaction, Error> {
        let sim_response = self.simulate_transaction(transaction, options).await?;

        assemble_transaction(transaction, sim_response)
    }

    /// # Fund the account using the network's [friendbot] faucet (testnet)
    ///
    /// The friendbot URL is retrieved first from the [Options::friendbot_url] if provided
    /// or from the [Server::get_network] method. There is no friendbot faucet on mainnet.
    ///
    /// [friendbot]: https://developers.stellar.org/docs/learn/fundamentals/networks#friendbot
    pub async fn request_airdrop(&self, account_id: &str) -> Result<Account, Error> {
        let friendbot_url = if let Some(url) = self.friendbot_url.clone() {
            url
        } else {
            let network = self.get_network().await?;
            if let Some(url) = network.friendbot_url {
                url
            } else {
                return Err(Error::NoFriendbot);
            }
        };

        let client = reqwest::ClientBuilder::new()
            .build()
            .map_err(Error::NetworkError)?;

        let response = client
            .get(friendbot_url + "?addr=" + account_id)
            .send()
            .map_err(Error::NetworkError)
            .await?;

        let data: friendbot::FriendbotResponse =
            response.json().map_err(Error::NetworkError).await?;

        if let Some(success) = data.successful {
            if success {
                self.get_account(account_id).await
            } else {
                Err(Error::AccountNotFound)
            }
        } else {
            // If we don't get a success, it can be already funded
            self.get_account(account_id).await
        }
    }

    /// # Wait for a transaction to become either Success or Failed
    ///
    /// Wait for the transaction referenced by the given `hash` for at most `max_wait` duration.
    /// The function will loop with an exponential delay between each call to
    /// [Server::get_transaction] method.
    ///
    /// If an error occurs you can get the last result of [Server::get_transaction] with the
    /// [Error].
    pub async fn wait_transaction(
        &self,
        hash: &str,
        max_wait: Duration,
    ) -> Result<GetTransactionResponse, (Error, Option<GetTransactionResponse>)> {
        let mut delay = Duration::from_secs(1);
        let start = Instant::now();
        let mut last_response: Option<GetTransactionResponse> = None;

        while start.elapsed() < max_wait {
            match self.get_transaction(hash).await {
                Ok(tx) => match tx.status {
                    TransactionStatus::Success | TransactionStatus::Failed => {
                        return Ok(tx);
                    }
                    TransactionStatus::NotFound => {
                        last_response = Some(tx);
                        sleep(delay).await;
                        delay = std::cmp::min(delay * 2, Duration::from_secs(60));
                    }
                },
                Err(e) => {
                    return Err((e, last_response));
                }
            }
        }
        Err((
            Error::WaitTransactionTimeout(max_wait.as_secs(), start.elapsed().as_secs()),
            last_response,
        ))
    }
}

fn handle_response<T>(response: Response<T>) -> Result<T, Error> {
    if let Some(result) = response.result {
        Ok(result)
    } else if let Some(error) = response.error {
        Err(Error::RPCError {
            code: error.code,
            message: error.message.unwrap_or_default(),
        })
    } else {
        Err(Error::UnexpectedError)
    }
}

#[cfg(test)]
mod test {}
