//! SEP-48 event layout validation and native parameter decoding.

use std::{
    borrow::Cow,
    cell::OnceCell,
    collections::{HashMap, HashSet},
};

use serde::de::DeserializeOwned;
use stellar_baselib::{
    address::{Address, AddressTrait},
    xdr::{
        ContractEvent, ContractEventBody, ContractEventType, DiagnosticEvent, ScAddress, ScMap,
        ScSpecEventDataFormat, ScSpecEventParamLocationV0, ScSpecEventV0, ScVal, Validate,
        SCSYMBOL_LIMIT,
    },
};

use super::{native, ContractSpec, ScSpecEntry, SpecError};
use crate::{
    contract_client::Client,
    soroban_rpc::{EventResponse, EventType},
};

/// Failure to select or decode an event using its contract specification.
#[derive(Debug, thiserror::Error)]
pub enum EventDecodeError {
    /// Only contract events can be decoded with a contract interface.
    #[error("expected a contract event, not a system or diagnostic event")]
    NotContractEvent,
    /// An event from an unsuccessful contract call must not be treated as committed.
    #[error("event was emitted in an unsuccessful contract call")]
    UnsuccessfulCall,
    /// Invalid or missing emitter information.
    #[error("invalid event contract ID")]
    InvalidContractId,
    /// The event was emitted by a different contract than this client represents.
    #[error("event was emitted by {actual}, expected {expected}")]
    WrongContract {
        /// Expected contract ID.
        expected: String,
        /// Actual emitting contract ID.
        actual: String,
    },
    /// Malformed XDR in an RPC event response.
    #[error(transparent)]
    Rpc(#[from] crate::error::Error),
    /// No definition has this event name.
    #[error("event definition not found: {0}")]
    UnknownEvent(String),
    /// No declared event matches the static topic prefix.
    #[error("no event definition matches the topic prefix")]
    NoMatchingEvent,
    /// Matching prefixes exist, but none matches the complete payload.
    #[error("event payload does not match any of {events:?}; use decode_event_as for a specific definition")]
    NoMatchingShape {
        /// Definitions with matching topic prefixes.
        events: Vec<String>,
    },
    /// More than one complete interface definition matches the event.
    #[error("ambiguous event: matches {events:?}; use decode_event_as to select a definition")]
    Ambiguous {
        /// Names of all matching definitions.
        events: Vec<String>,
    },
    /// An invalid event definition was found in the contract interface.
    #[error("invalid event definition {event}: {reason}")]
    InvalidSpec {
        /// Event name.
        event: String,
        /// Invalid definition detail.
        reason: String,
    },
    /// Topics or data do not match the declared layout.
    #[error("invalid {event} event layout: {reason}")]
    InvalidLayout {
        /// Event name.
        event: String,
        /// Layout mismatch detail.
        reason: String,
    },
    /// A parameter does not match its declared contract type.
    #[error("invalid {event}.{parameter}: {source}")]
    InvalidValue {
        /// Event name.
        event: String,
        /// Parameter name.
        parameter: String,
        /// Conversion or interface lookup failure.
        #[source]
        source: Box<SpecError>,
    },
    /// The validated parameter set cannot be deserialized into the requested Rust type.
    #[error("cannot deserialize event parameters: {0}")]
    Deserialize(#[source] serde_content::Error),
}

/// Borrowed event input accepted by the typed event decoder.
///
/// Pass `&EventResponse`, `&ContractEvent`, or `&DiagnosticEvent` directly;
/// the conversion to this enum is automatic. Diagnostic wrappers are accepted
/// only for contract events in successful calls.
#[derive(Clone, Copy, Debug)]
pub enum EventRef<'a> {
    /// An event returned by `Server::get_events`.
    Rpc(&'a EventResponse),
    /// A raw XDR contract event, for example from a confirmed transaction.
    Contract(&'a ContractEvent),
    /// A contract event wrapped with simulation success information.
    Simulation(&'a DiagnosticEvent),
}

impl<'a> From<&'a EventResponse> for EventRef<'a> {
    fn from(value: &'a EventResponse) -> Self {
        Self::Rpc(value)
    }
}
impl<'a> From<&'a ContractEvent> for EventRef<'a> {
    fn from(value: &'a ContractEvent) -> Self {
        Self::Contract(value)
    }
}
impl<'a> From<&'a DiagnosticEvent> for EventRef<'a> {
    fn from(value: &'a DiagnosticEvent) -> Self {
        Self::Simulation(value)
    }
}

impl<'a> EventRef<'a> {
    fn contract_id(self) -> Result<String, EventDecodeError> {
        let address = match self {
            Self::Rpc(event) => {
                if event.event_type != EventType::Contract {
                    return Err(EventDecodeError::NotContractEvent);
                }
                if event.in_successful_contract_call == Some(false) {
                    return Err(EventDecodeError::UnsuccessfulCall);
                }
                Address::new(&event.contract_id)
                    .and_then(|a| a.to_sc_address())
                    .map_err(|_| EventDecodeError::InvalidContractId)?
            }
            Self::Simulation(event) => {
                if !event.in_successful_contract_call {
                    return Err(EventDecodeError::UnsuccessfulCall);
                }
                return Self::Contract(&event.event).contract_id();
            }
            Self::Contract(event) => {
                if event.type_ != ContractEventType::Contract {
                    return Err(EventDecodeError::NotContractEvent);
                }
                ScAddress::Contract(
                    event
                        .contract_id
                        .clone()
                        .ok_or(EventDecodeError::InvalidContractId)?,
                )
            }
        };
        if !matches!(address, ScAddress::Contract(_)) {
            return Err(EventDecodeError::InvalidContractId);
        }
        Ok(Address::from_sc_address(&address)
            .map_err(|_| EventDecodeError::InvalidContractId)?
            .to_string())
    }

    fn parts(self) -> Result<(Cow<'a, [ScVal]>, Cow<'a, ScVal>), EventDecodeError> {
        match self {
            Self::Rpc(event) => Ok((
                Cow::Owned(event.try_topic()?),
                Cow::Owned(event.try_value()?),
            )),
            Self::Contract(event) => {
                let ContractEventBody::V0(body) = &event.body;
                Ok((
                    Cow::Borrowed(body.topics.as_slice()),
                    Cow::Borrowed(&body.data),
                ))
            }
            Self::Simulation(event) => Self::Contract(&event.event).parts(),
        }
    }
}

fn topic_bytes(topic: &ScVal) -> Option<&[u8]> {
    match topic {
        ScVal::Symbol(symbol) => Some(symbol.as_slice()),
        ScVal::String(string) if string.as_slice().len() <= SCSYMBOL_LIMIT as usize => {
            Some(string.as_slice())
        }
        _ => None,
    }
}

fn prefix_matches(spec: &ScSpecEventV0, topics: &[ScVal]) -> bool {
    topics.len() >= spec.prefix_topics.len()
        && spec
            .prefix_topics
            .iter()
            .zip(topics)
            .all(|(prefix, topic)| Some(prefix.as_slice()) == topic_bytes(topic))
}

#[derive(Clone, Default)]
struct EventPrefixes {
    entries: Vec<usize>,
    children: HashMap<Box<[u8]>, Self>,
}

impl EventPrefixes {
    fn candidates(&self, topics: &[ScVal]) -> [&[usize]; 3] {
        // SEP-48 prefixes contain at most two topics. A payload can match
        // definitions at any earlier node as well as at the deepest one.
        let mut candidates: [&[usize]; 3] = [&self.entries, &[], &[]];
        let mut node = self;
        for (topic, entries) in topics.iter().zip(&mut candidates[1..]) {
            let Some(child) = topic_bytes(topic).and_then(|bytes| node.children.get(bytes)) else {
                break;
            };
            *entries = &child.entries;
            node = child;
        }
        candidates
    }
}

#[derive(Clone)]
struct EventLayout {
    data_params: Vec<usize>,
}

impl EventLayout {
    fn new(spec: &ScSpecEventV0) -> Result<Self, &'static str> {
        let mut names = HashSet::new();
        let mut data_params = Vec::new();
        for (index, param) in spec.params.iter().enumerate() {
            std::str::from_utf8(param.name.as_slice())
                .map_err(|_| "parameter names must be UTF-8")?;
            if !names.insert(param.name.as_slice()) {
                return Err("duplicate parameter name");
            }
            if param.location == ScSpecEventParamLocationV0::Data {
                data_params.push(index);
            }
        }
        match spec.data_format {
            ScSpecEventDataFormat::SingleValue if data_params.len() > 1 => {
                return Err("SINGLE_VALUE allows at most one data parameter");
            }
            ScSpecEventDataFormat::Map => {
                // Canonical maps sort their symbol keys, while parameters
                // may be declared in any order.
                data_params.sort_unstable_by_key(|&index| spec.params[index].name.as_slice());
            }
            _ => {}
        }
        Ok(Self { data_params })
    }
}

#[derive(Clone)]
struct IndexedEvent {
    entry: usize,
    layout: Result<EventLayout, &'static str>,
}

#[derive(Clone, Default)]
pub(super) struct EventIndex {
    definitions: Vec<IndexedEvent>,
    by_name: HashMap<Box<[u8]>, usize>,
    prefixes: EventPrefixes,
}

impl EventIndex {
    pub(super) fn new(entries: &[ScSpecEntry]) -> Self {
        let mut index = Self::default();
        for (entry, definition) in entries.iter().enumerate() {
            let ScSpecEntry::EventV0(spec) = definition else {
                continue;
            };
            let id = index.definitions.len();
            index.definitions.push(IndexedEvent {
                entry,
                layout: EventLayout::new(spec),
            });
            index.by_name.insert(spec.name.as_slice().into(), id);
            let mut prefix = &mut index.prefixes;
            for topic in spec.prefix_topics.iter() {
                prefix = prefix.children.entry(topic.as_slice().into()).or_default();
            }
            prefix.entries.push(id);
        }
        index
    }
}

struct EventPayload<'a> {
    topics: &'a [ScVal],
    data: &'a ScVal,
    valid_map: OnceCell<bool>,
}

enum EventData<'a> {
    Single,
    Vector(&'a [ScVal]),
    Map(&'a ScMap),
}

// Keep errors cheap while searching for matches. Only render detailed
// diagnostics when decoding a single or explicitly named definition.
enum MatchError {
    Spec(&'static str),
    Layout(&'static str),
    Value(usize, SpecError),
}

impl MatchError {
    fn for_event(self, spec: &ScSpecEventV0) -> EventDecodeError {
        let event = spec.name.to_utf8_string_lossy();
        match self {
            Self::Spec(reason) => EventDecodeError::InvalidSpec {
                event,
                reason: reason.into(),
            },
            Self::Layout(reason) => EventDecodeError::InvalidLayout {
                event,
                reason: reason.into(),
            },
            Self::Value(index, source) => EventDecodeError::InvalidValue {
                event,
                parameter: spec.params[index].name.to_utf8_string_lossy(),
                source: Box::new(source),
            },
        }
    }
}

fn deserialize<T: DeserializeOwned>(value: native::Value) -> Result<T, EventDecodeError> {
    serde_content::Deserializer::new(value)
        .human_readable()
        .coerce_numbers()
        .deserialize()
        .map_err(EventDecodeError::Deserialize)
}

impl ContractSpec {
    /// Find an event definition by its SEP-48 name.
    pub fn event(&self, name: &str) -> Result<&ScSpecEventV0, EventDecodeError> {
        Ok(self.event_definition(self.event_id(name)?))
    }

    fn event_id(&self, name: &str) -> Result<usize, EventDecodeError> {
        self.events
            .by_name
            .get(name.as_bytes())
            .copied()
            .ok_or_else(|| EventDecodeError::UnknownEvent(name.into()))
    }

    fn event_definition(&self, id: usize) -> &ScSpecEventV0 {
        let ScSpecEntry::EventV0(spec) = &self.entries()[self.events.definitions[id].entry] else {
            unreachable!("event index points to event definitions");
        };
        spec
    }

    fn event_names(&self, mut ids: Vec<usize>) -> Vec<String> {
        // Prefix buckets are queried by length, not by declaration order.
        ids.sort_unstable();
        ids.into_iter()
            .map(|id| self.event_definition(id).name.to_utf8_string_lossy())
            .collect()
    }

    /// Decode topic and data parameters into a native Rust struct. Selects a
    /// unique definition using its prefix and complete payload, independently
    /// of the requested Rust type. Does not bind the emitter to a contract ID;
    /// use `Client::decode_event` when that check is needed.
    pub fn decode_event<'a, T: DeserializeOwned>(
        &self,
        event: impl Into<EventRef<'a>>,
    ) -> Result<T, EventDecodeError> {
        let event = event.into();
        event.contract_id()?;
        let (topics, data) = event.parts()?;
        let payload = EventPayload {
            topics: &topics,
            data: &data,
            valid_map: OnceCell::new(),
        };
        let candidates = self.events.prefixes.candidates(payload.topics);
        let mut ids = candidates.into_iter().flatten().copied().peekable();
        let Some(first) = ids.next() else {
            return Err(EventDecodeError::NoMatchingEvent);
        };
        if ids.peek().is_none() {
            return self.decode_selected_event(first, &payload);
        }

        let mut first_match = None;
        let mut other_matches = Vec::new();
        for id in std::iter::once(first).chain(ids) {
            if let Ok(values) = self.event_values(id, &payload) {
                if first_match.is_none() {
                    first_match = Some((id, values));
                } else {
                    other_matches.push(id);
                }
            }
        }
        let Some((id, values)) = first_match else {
            return Err(EventDecodeError::NoMatchingShape {
                events: self.event_names(candidates.into_iter().flatten().copied().collect()),
            });
        };
        if other_matches.is_empty() {
            deserialize(self.event_parameters(self.event_definition(id), values)?)
        } else {
            other_matches.push(id);
            Err(EventDecodeError::Ambiguous {
                events: self.event_names(other_matches),
            })
        }
    }

    /// Decode using a named event definition. The prefix, layout and parameter
    /// types are still validated; explicit selection does not bypass checks.
    pub fn decode_event_as<'a, T: DeserializeOwned>(
        &self,
        name: &str,
        event: impl Into<EventRef<'a>>,
    ) -> Result<T, EventDecodeError> {
        let event = event.into();
        event.contract_id()?;
        let (topics, data) = event.parts()?;
        let payload = EventPayload {
            topics: &topics,
            data: &data,
            valid_map: OnceCell::new(),
        };
        self.decode_selected_event(self.event_id(name)?, &payload)
    }

    fn decode_selected_event<T: DeserializeOwned>(
        &self,
        id: usize,
        payload: &EventPayload<'_>,
    ) -> Result<T, EventDecodeError> {
        let spec = self.event_definition(id);
        let values = self
            .event_values(id, payload)
            .map_err(|error| error.for_event(spec))?;
        deserialize(self.event_parameters(spec, values)?)
    }

    fn event_parameters(
        &self,
        spec: &ScSpecEventV0,
        values: Vec<&ScVal>,
    ) -> Result<native::Value, EventDecodeError> {
        let fields = spec
            .params
            .iter()
            .zip(values)
            .enumerate()
            .map(|(index, (param, value))| {
                let value = self
                    .decode_validated_native(value, &param.type_)
                    .map_err(|source| MatchError::Value(index, source).for_event(spec))?;
                let parameter = param.name.to_utf8_string_lossy();
                Ok((native::Value::String(parameter.into()), value))
            })
            .collect::<Result<_, EventDecodeError>>()?;
        Ok(native::Value::Map(fields))
    }

    // Match definitions using the wire interface alone. Native conversion
    // support and the caller's Rust type must not resolve schema ambiguity.
    fn event_values<'a>(
        &self,
        id: usize,
        payload: &EventPayload<'a>,
    ) -> Result<Vec<&'a ScVal>, MatchError> {
        use MatchError::Layout as layout;
        use ScSpecEventParamLocationV0 as Location;
        let spec = self.event_definition(id);
        let event_layout = self.events.definitions[id]
            .layout
            .as_ref()
            .map_err(|&reason| MatchError::Spec(reason))?;
        let data_count = event_layout.data_params.len();
        let topic_count = spec.params.len() - data_count;
        let prefix_count = spec.prefix_topics.len();
        if !prefix_matches(spec, payload.topics) {
            return Err(layout("static topic prefix mismatch"));
        }
        if payload.topics.len() != prefix_count + topic_count {
            return Err(layout("topic count mismatch"));
        }
        let data = match spec.data_format {
            ScSpecEventDataFormat::SingleValue => {
                if data_count == 0 && *payload.data != ScVal::Void {
                    return Err(layout("expected void data for zero parameters"));
                }
                EventData::Single
            }
            ScSpecEventDataFormat::Vec => {
                let ScVal::Vec(Some(values)) = payload.data else {
                    return Err(layout("expected vector data"));
                };
                if values.len() != data_count {
                    return Err(layout("data parameter count mismatch"));
                }
                EventData::Vector(values.as_slice())
            }
            ScSpecEventDataFormat::Map => {
                let ScVal::Map(Some(values)) = payload.data else {
                    return Err(layout("expected map data"));
                };
                if values.len() != data_count {
                    return Err(layout("data parameter count mismatch"));
                }
                EventData::Map(values)
            }
        };
        // A single data value is already in its slot. Fill the topic and
        // container slots in declaration order before checking their types.
        let mut values = vec![payload.data; spec.params.len()];
        let topic_slots = values
            .iter_mut()
            .zip(spec.params.iter())
            .filter(|(_, param)| param.location == Location::TopicList);
        for ((slot, _), topic) in topic_slots.zip(&payload.topics[prefix_count..]) {
            *slot = topic;
        }
        match data {
            EventData::Single => {}
            EventData::Vector(data) => {
                for (&slot, value) in event_layout.data_params.iter().zip(data) {
                    values[slot] = value;
                }
            }
            EventData::Map(map) => {
                for (&slot, entry) in event_layout.data_params.iter().zip(map.iter()) {
                    let name = spec.params[slot].name.as_slice();
                    if !matches!(&entry.key, ScVal::Symbol(symbol) if symbol.as_slice() == name) {
                        return Err(layout("missing or noncanonical named data parameter"));
                    }
                    values[slot] = &entry.val;
                }
                if !payload.valid_map.get_or_init(|| map.validate().is_ok()) {
                    return Err(layout("invalid, duplicate or unsorted map entries"));
                }
            }
        }
        for (index, (param, value)) in spec.params.iter().zip(&values).enumerate() {
            self.check_wire_type(value, &param.type_, 0)
                .map_err(|source| MatchError::Value(index, source))?;
        }
        Ok(values)
    }
}

impl Client<'_> {
    /// Decode an RPC, confirmed XDR, or successful simulation contract event
    /// into a native struct. Rejects events emitted by another contract and
    /// definitions that remain ambiguous after complete payload validation.
    pub fn decode_event<'a, T: DeserializeOwned>(
        &self,
        event: impl Into<EventRef<'a>>,
    ) -> Result<T, EventDecodeError> {
        let event = event.into();
        self.check_event_contract(event)?;
        self.spec().decode_event(event)
    }

    /// Decode a named event from this contract, retaining all payload checks.
    pub fn decode_event_as<'a, T: DeserializeOwned>(
        &self,
        name: &str,
        event: impl Into<EventRef<'a>>,
    ) -> Result<T, EventDecodeError> {
        let event = event.into();
        self.check_event_contract(event)?;
        self.spec().decode_event_as(name, event)
    }

    fn check_event_contract(&self, event: EventRef<'_>) -> Result<(), EventDecodeError> {
        let actual = event.contract_id()?;
        if actual != self.contract_id() {
            return Err(EventDecodeError::WrongContract {
                expected: self.contract_id().into(),
                actual,
            });
        }
        Ok(())
    }
}
