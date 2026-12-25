use std::{borrow::Cow, collections::HashMap, sync::Arc};

use super::{conversion, ContractSpec, ScSpecEntry as Entry, ScSpecTypeDef as Type, SpecError};
use stellar_baselib::xdr::ScSpecUdtUnionCaseV0 as Case;

#[derive(Clone)]
enum ReferenceError {
    Missing(Arc<str>),
    Nesting,
}

impl From<ReferenceError> for SpecError {
    fn from(error: ReferenceError) -> Self {
        match error {
            ReferenceError::Missing(name) => Self::MissingEntry(name.to_string()),
            ReferenceError::Nesting => conversion("value nesting exceeds 100"),
        }
    }
}

#[derive(Clone)]
struct Udt {
    position: usize,
    wire_position: usize,
    // Whether every type reachable from this definition resolves. Reported
    // before any value is converted, even when the value would not reach the
    // broken reference (such as `None` for an optional field).
    references: Result<(), ReferenceError>,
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
                            references: Ok(()),
                        },
                    ))
                })
                .collect(),
        };
        if index.by_name.is_empty() {
            return index;
        }

        let mut dependents = vec![Vec::new(); entries.len()];
        let mut references = vec![Ok(()); entries.len()];
        let mut pending = Vec::new();
        for (position, entry) in entries.iter().enumerate() {
            let mut field = |ty: &Type| {
                check_type(ty, 1, &mut |name| {
                    let udt = index.lookup(name)?;
                    dependents[udt.position].push(position);
                    Ok(())
                })
            };
            let result = match entry {
                Entry::UdtStructV0(s) => s.fields.iter().try_for_each(|f| field(&f.type_)),
                Entry::UdtUnionV0(u) => u.cases.iter().try_for_each(|case| match case {
                    Case::VoidV0(_) => Ok(()),
                    Case::TupleV0(c) => c.type_.iter().try_for_each(&mut field),
                }),
                _ => continue,
            };
            if let Err(error) = result {
                references[position] = Err(error);
                pending.push(position);
            }
        }

        // Propagate errors backwards to every definition that reaches them.
        // Each node changes at most once, even in a cycle.
        while let Some(position) = pending.pop() {
            for &dependent in &dependents[position] {
                if references[dependent].is_ok() {
                    references[dependent] = references[position].clone();
                    pending.push(dependent);
                }
            }
        }
        for udt in index.by_name.values_mut() {
            udt.references = std::mem::replace(&mut references[udt.position], Ok(()));
        }
        index
    }

    #[inline]
    fn lookup(&self, name: &[u8]) -> Result<&Udt, ReferenceError> {
        self.by_name
            .get(name)
            .map_or_else(|| self.lookup_lossy(name), Ok)
    }

    #[cold]
    fn lookup_lossy(&self, name: &[u8]) -> Result<&Udt, ReferenceError> {
        let name = String::from_utf8_lossy(name);
        if let Cow::Owned(name) = &name {
            if let Some(udt) = self.by_name.get(name.as_bytes()) {
                return Ok(udt);
            }
        }
        Err(ReferenceError::Missing(Arc::from(name.as_ref())))
    }
}

impl ContractSpec {
    pub(super) fn udt(&self, name: &[u8]) -> Result<&Entry, SpecError> {
        Ok(&self.entries[self.udts.lookup(name)?.position])
    }

    pub(super) fn wire_udt(&self, name: &[u8]) -> Result<&Entry, SpecError> {
        let udt = self.udts.lookup(name)?;
        self.wire
            .get(udt.wire_position)
            .ok_or_else(|| conversion("missing wire definition for UDT"))
    }

    /// Check that every type reachable from `ty` resolves, and return the
    /// definition `ty` names, if it is a user-defined type.
    #[inline]
    pub(super) fn resolve(&self, ty: &Type) -> Result<Option<&Entry>, SpecError> {
        if let Type::Udt(t) = ty {
            let udt = self.udts.lookup(t.name.as_slice())?;
            udt.references.clone()?;
            return Ok(Some(&self.entries[udt.position]));
        }
        check_type(ty, 0, &mut |name| {
            self.udts.lookup(name)?.references.clone()
        })?;
        Ok(None)
    }
}

// Inspect only inline type syntax. Named references are resolved by the caller;
// value conversion keeps its own nesting limit as it follows actual payloads.
fn check_type(
    ty: &Type,
    depth: usize,
    resolve: &mut impl FnMut(&[u8]) -> Result<(), ReferenceError>,
) -> Result<(), ReferenceError> {
    if depth > 100 {
        return Err(ReferenceError::Nesting);
    }
    match ty {
        Type::Option(t) => check_type(&t.value_type, depth + 1, resolve),
        Type::Vec(t) => check_type(&t.element_type, depth + 1, resolve),
        Type::Map(t) => {
            check_type(&t.key_type, depth + 1, resolve)?;
            check_type(&t.value_type, depth + 1, resolve)
        }
        Type::Result(t) => {
            check_type(&t.ok_type, depth + 1, resolve)?;
            check_type(&t.error_type, depth + 1, resolve)
        }
        Type::Tuple(t) => t
            .value_types
            .iter()
            .try_for_each(|ty| check_type(ty, depth + 1, resolve)),
        Type::Udt(t) => resolve(t.name.as_slice()),
        _ => Ok(()),
    }
}
