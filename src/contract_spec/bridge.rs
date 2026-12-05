use std::{borrow::Cow, collections::HashMap, sync::Arc};

use super::{conversion, ContractSpec, ScSpecEntry as Entry, ScSpecTypeDef as Type, SpecError};
use stellar_baselib::xdr::ScSpecUdtUnionCaseV0 as Case;

#[derive(Clone)]
enum BridgeError {
    Missing(Arc<str>),
    Nesting,
}

impl From<BridgeError> for SpecError {
    fn from(error: BridgeError) -> Self {
        match error {
            BridgeError::Missing(name) => Self::MissingEntry(name.to_string()),
            BridgeError::Nesting => conversion("value nesting exceeds 100"),
        }
    }
}

#[derive(Clone)]
enum Bridge {
    Json,
    Native,
    Invalid(BridgeError),
}

impl Bridge {
    fn needs_native(&self) -> Result<bool, BridgeError> {
        match self {
            Self::Json => Ok(false),
            Self::Native => Ok(true),
            Self::Invalid(error) => Err(error.clone()),
        }
    }
}

#[derive(Clone)]
struct Udt {
    position: usize,
    wire_position: usize,
    bridge: Bridge,
}

#[derive(Clone)]
pub(super) struct UdtIndex {
    by_name: HashMap<Box<[u8]>, Udt>,
}

impl UdtIndex {
    pub(super) fn new(entries: &[Entry]) -> Self {
        let mut index = Self {
            by_name: entries
                .iter()
                .enumerate()
                .filter_map(|(position, entry)| {
                    let name = match entry {
                        Entry::UdtStructV0(s) => s.name.as_slice(),
                        Entry::UdtUnionV0(u) => u.name.as_slice(),
                        Entry::UdtEnumV0(e) => e.name.as_slice(),
                        Entry::UdtErrorEnumV0(e) => e.name.as_slice(),
                        _ => return None,
                    };
                    Some((position, name))
                })
                // The wire copy retains UDTs in entry order, including ones
                // with names that are not valid UTF-8.
                .enumerate()
                .filter_map(|(wire_position, (position, name))| {
                    // The old lookup compared the original definition bytes
                    // against the UTF-8 (lossy if necessary) reference name.
                    std::str::from_utf8(name).ok()?;
                    Some((
                        name.into(),
                        Udt {
                            position,
                            wire_position,
                            bridge: Bridge::Json,
                        },
                    ))
                })
                .collect(),
        };
        if index.by_name.is_empty() {
            return index;
        }

        let mut dependents = vec![Vec::new(); entries.len()];
        let mut bridges = vec![Bridge::Json; entries.len()];
        let mut pending = Vec::new();
        for (position, entry) in entries.iter().enumerate() {
            let mut field = |ty: &Type| {
                bridge_type(ty, 1, &mut |name| {
                    let udt = index.lookup(name)?;
                    dependents[udt.position].push(position);
                    Ok(false)
                })
            };
            let bridge = match entry {
                Entry::UdtStructV0(s) => s
                    .fields
                    .iter()
                    // Fieldless specs don't distinguish maps from vectors.
                    .try_fold(s.fields.is_empty(), |native, f| {
                        Ok(native | field(&f.type_)?)
                    }),
                Entry::UdtUnionV0(u) => u.cases.iter().try_fold(false, |native, case| match case {
                    Case::VoidV0(_) => Ok(native),
                    // The JSON bridge loses the tag on zero-field tuple cases.
                    Case::TupleV0(c) => c
                        .type_
                        .iter()
                        .try_fold(native || c.type_.is_empty(), |native, ty| {
                            Ok(native | field(ty)?)
                        }),
                }),
                Entry::UdtErrorEnumV0(_) => Ok(true),
                _ => continue,
            };
            bridges[position] = match bridge {
                Ok(false) => continue,
                Ok(true) => Bridge::Native,
                Err(error) => Bridge::Invalid(error),
            };
            pending.push(position);
        }

        // Propagate backwards from direct requirements, including deferred
        // errors. Each node changes at most twice, even in a cycle.
        while let Some(position) = pending.pop() {
            for &dependent in &dependents[position] {
                if matches!(
                    (&bridges[dependent], &bridges[position]),
                    (Bridge::Json, Bridge::Native)
                        | (Bridge::Json | Bridge::Native, Bridge::Invalid(_))
                ) {
                    bridges[dependent] = bridges[position].clone();
                    pending.push(dependent);
                }
            }
        }
        for udt in index.by_name.values_mut() {
            udt.bridge = std::mem::replace(&mut bridges[udt.position], Bridge::Json);
        }
        index
    }

    #[inline]
    fn lookup(&self, name: &[u8]) -> Result<&Udt, BridgeError> {
        self.by_name
            .get(name)
            .map_or_else(|| self.lookup_lossy(name), Ok)
    }

    #[cold]
    fn lookup_lossy(&self, name: &[u8]) -> Result<&Udt, BridgeError> {
        let name = String::from_utf8_lossy(name);
        if let Cow::Owned(name) = &name {
            if let Some(udt) = self.by_name.get(name.as_bytes()) {
                return Ok(udt);
            }
        }
        Err(BridgeError::Missing(Arc::from(name.as_ref())))
    }
}

impl ContractSpec {
    pub(super) fn udt(&self, name: &[u8]) -> Result<&Entry, SpecError> {
        Ok(&self.entries[self.udts.lookup(name)?.position])
    }

    pub(super) fn wire_udt(&self, name: &[u8]) -> Result<&Entry, SpecError> {
        let udt = self.udts.lookup(name)?;
        self.tools
            .0
            .as_ref()
            .and_then(|entries| entries.get(udt.wire_position))
            .ok_or_else(|| conversion("missing wire definition for UDT"))
    }

    #[inline]
    pub(super) fn bridge(&self, ty: &Type) -> Result<(bool, Option<&Entry>), SpecError> {
        if let Type::Udt(t) = ty {
            let udt = self.udts.lookup(t.name.as_slice())?;
            return Ok((
                udt.bridge.needs_native()?,
                Some(&self.entries[udt.position]),
            ));
        }
        let native = bridge_type(ty, 0, &mut |name| {
            self.udts.lookup(name)?.bridge.needs_native()
        })?;
        Ok((native, None))
    }
}

// Inspect only inline type syntax. Named references are resolved by the caller;
// value conversion keeps its own nesting limit as it follows actual payloads.
fn bridge_type(
    ty: &Type,
    depth: usize,
    resolve: &mut impl FnMut(&[u8]) -> Result<bool, BridgeError>,
) -> Result<bool, BridgeError> {
    if depth > 100 {
        return Err(BridgeError::Nesting);
    }
    match ty {
        Type::I128
        | Type::U128
        | Type::I256
        | Type::U256
        | Type::Map(_)
        | Type::Error
        | Type::Result(_)
        | Type::Val => Ok(true),
        Type::Option(t) => bridge_type(&t.value_type, depth + 1, resolve),
        Type::Vec(t) => bridge_type(&t.element_type, depth + 1, resolve),
        // Check the remaining inline children for errors even after finding a
        // native requirement.
        Type::Tuple(t) => t
            .value_types
            .iter()
            .try_fold(t.value_types.is_empty(), |native, ty| {
                Ok(native | bridge_type(ty, depth + 1, resolve)?)
            }),
        Type::Udt(t) => resolve(t.name.as_slice()),
        _ => Ok(false),
    }
}
