use heck::{ToSnakeCase, ToUpperCamelCase};
use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use std::collections::{BTreeMap, BTreeSet};
use stellar_xdr::{ScSpecEntry as Entry, ScSpecTypeDef as T, ScSpecUdtUnionCaseV0 as Case};

type Result<T> = std::result::Result<T, String>;

fn text(bytes: &[u8]) -> Result<String> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|_| "spec identifiers and documentation must be UTF-8".into())
}

fn ident(name: &str, type_name: bool) -> Result<Ident> {
    let mut name = if type_name {
        name.to_upper_camel_case()
    } else {
        name.to_snake_case()
    };
    if name.is_empty() {
        return Err("an interface name has no usable Rust identifier".into());
    }
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name = format!("{}{}", if type_name { "Type" } else { "field_" }, name);
    }
    if type_name && name == "Self" {
        name = "SelfValue".into();
    }
    if matches!(name.as_str(), "self" | "super" | "crate") {
        name.push('_');
    }
    if name == "gen" {
        return Ok(Ident::new_raw(&name, Span::call_site()));
    }
    if let Ok(id) = syn::parse_str::<Ident>(&name) {
        return Ok(id);
    }
    syn::parse_str::<Ident>(&format!("r#{name}"))
        .map_err(|_| format!("cannot convert {name:?} to a Rust identifier"))
}

fn unique(names: &mut BTreeSet<String>, id: &Ident, kind: &str) -> Result<()> {
    if !names.insert(id.to_string()) {
        return Err(format!(
            "{kind} name collision after Rust normalization: {id}"
        ));
    }
    Ok(())
}

fn derive() -> TokenStream {
    quote! {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord,
            __sdk::contract_bindings::serde::Serialize,
            __sdk::contract_bindings::serde::Deserialize)]
        #[serde(crate = "__sdk::contract_bindings::serde")]
    }
}

struct Generator<'a> {
    types: BTreeMap<String, (&'a Entry, Ident)>,
}

impl Generator<'_> {
    fn ty(&self, t: &T, prefix: &TokenStream) -> Result<TokenStream> {
        Ok(match t {
            T::Val => quote!(__sdk::xdr::ScVal),
            T::Bool => quote!(bool),
            T::Void => quote!(()),
            T::Error => quote!(__sdk::xdr::ScError),
            T::U32 => quote!(u32),
            T::I32 => quote!(i32),
            T::U64 | T::Timepoint | T::Duration => quote!(u64),
            T::I64 => quote!(i64),
            T::U128 => quote!(u128),
            T::I128 => quote!(i128),
            T::U256 => quote!(__sdk::contract_spec::U256),
            T::I256 => quote!(__sdk::contract_spec::I256),
            T::Bytes | T::BytesN(_) => quote!(::std::vec::Vec<u8>),
            T::String | T::Symbol | T::Address | T::MuxedAddress => quote!(::std::string::String),
            T::Option(t) => {
                let v = self.ty(&t.value_type, prefix)?;
                quote!(::core::option::Option<#v>)
            }
            T::Result(t) => {
                let ok = self.ty(&t.ok_type, prefix)?;
                let e = self.ty(&t.error_type, prefix)?;
                quote!(::core::result::Result<#ok,#e>)
            }
            T::Vec(t) => {
                let e = self.ty(&t.element_type, prefix)?;
                quote!(::std::vec::Vec<#e>)
            }
            T::Map(t) => {
                let k = self.ty(&t.key_type, prefix)?;
                let v = self.ty(&t.value_type, prefix)?;
                quote!(::std::collections::BTreeMap<#k,#v>)
            }
            T::Tuple(t) => {
                let types = t
                    .value_types
                    .iter()
                    .map(|t| self.ty(t, prefix))
                    .collect::<Result<Vec<_>>>()?;
                quote!((#(#types,)*))
            }
            T::Udt(t) => {
                let name = text(t.name.as_slice())?;
                let (_, id) = self
                    .types
                    .get(&name)
                    .ok_or_else(|| format!("unknown UDT {name:?}"))?;
                quote!(#prefix::#id)
            }
        })
    }

    fn fields(
        &self,
        fields: impl IntoIterator<Item = (String, T, String)>,
        prefix: &TokenStream,
    ) -> Result<TokenStream> {
        let mut names = BTreeSet::new();
        let fields = fields
            .into_iter()
            .map(|(wire, t, doc)| {
                let name = ident(&wire, false)?;
                unique(&mut names, &name, "field")?;
                let ty = self.ty(&t, prefix)?;
                Ok(quote! {#[doc=#doc] #[serde(rename=#wire)] pub #name:#ty})
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(quote!(#(#fields,)*))
    }

    fn data_type(&self, e: &Entry, id: &Ident, empty_tuple: bool) -> Result<TokenStream> {
        let derives = derive();
        Ok(match e {
            Entry::UdtStructV0(s) => {
                let doc = text(s.doc.as_slice())?;
                let numeric = s.fields.iter().any(|f| {
                    f.name.as_slice().iter().all(u8::is_ascii_digit) && !f.name.is_empty()
                });
                if empty_tuple || numeric {
                    if !s
                        .fields
                        .iter()
                        .enumerate()
                        .all(|(i, f)| f.name.as_slice() == i.to_string().as_bytes())
                    {
                        return Err(format!(
                            "{id}: tuple-struct fields must be numbered 0, 1, ... in order"
                        ));
                    }
                    let fields = s
                        .fields
                        .iter()
                        .map(|f| {
                            let t = self.ty(&f.type_, &quote!(self))?;
                            let doc = text(f.doc.as_slice())?;
                            Ok(quote!(#[doc=#doc] pub #t))
                        })
                        .collect::<Result<Vec<_>>>()?;
                    quote!(#[doc=#doc] #derives pub struct #id(#(#fields),*);)
                } else {
                    let fields = self.fields(
                        s.fields
                            .iter()
                            .map(|f| {
                                Ok((
                                    text(f.name.as_slice())?,
                                    f.type_.clone(),
                                    text(f.doc.as_slice())?,
                                ))
                            })
                            .collect::<Result<Vec<_>>>()?,
                        &quote!(self),
                    )?;
                    quote!(#[doc=#doc] #derives pub struct #id {#fields})
                }
            }
            Entry::UdtEnumV0(s) => {
                let doc = text(s.doc.as_slice())?;
                let mut names = BTreeSet::new();
                let mut codes = BTreeSet::new();
                let cases = s
                    .cases
                    .iter()
                    .map(|c| {
                        if !codes.insert(c.value) {
                            return Err(format!("{id}: duplicate enum code {}", c.value));
                        }
                        let wire = text(c.name.as_slice())?;
                        let id = ident(&wire, true)?;
                        unique(&mut names, &id, "enum variant")?;
                        let doc = text(c.doc.as_slice())?;
                        let code = c.value;
                        Ok(quote!(#[doc=#doc] #[serde(rename=#wire)] #id = #code))
                    })
                    .collect::<Result<Vec<_>>>()?;
                quote!(#[doc=#doc] #derives #[derive(Copy)] #[repr(u32)] pub enum #id {#(#cases,)*})
            }
            Entry::UdtErrorEnumV0(s) => {
                let doc = text(s.doc.as_slice())?;
                let mut names = BTreeSet::new();
                let mut codes = BTreeSet::new();
                let cases = s
                    .cases
                    .iter()
                    .map(|c| {
                        if !codes.insert(c.value) {
                            return Err(format!("{id}: duplicate error code {}", c.value));
                        }
                        let wire = text(c.name.as_slice())?;
                        let id = ident(&wire, true)?;
                        unique(&mut names, &id, "error variant")?;
                        let doc = text(c.doc.as_slice())?;
                        let code = c.value;
                        Ok(quote!(#[doc=#doc] #[serde(rename=#wire)] #id = #code))
                    })
                    .collect::<Result<Vec<_>>>()?;
                quote! {
                    #[doc=#doc] #derives #[derive(Copy)] #[repr(u32)] pub enum #id {#(#cases,)*}
                    impl ::core::fmt::Display for #id {
                        fn fmt(&self,f:&mut ::core::fmt::Formatter<'_>)->::core::fmt::Result {
                            ::core::write!(f,"{:?}",self)
                        }
                    }
                    impl ::std::error::Error for #id {}
                }
            }
            Entry::UdtUnionV0(s) => {
                let doc = text(s.doc.as_slice())?;
                let mut names = BTreeSet::new();
                let cases = s
                    .cases
                    .iter()
                    .map(|c| {
                        let (wire, doc) = match c {
                            Case::VoidV0(c) => (text(c.name.as_slice())?, text(c.doc.as_slice())?),
                            Case::TupleV0(c) => (text(c.name.as_slice())?, text(c.doc.as_slice())?),
                        };
                        let id = ident(&wire, true)?;
                        unique(&mut names, &id, "union variant")?;
                        let payload = match c {
                            Case::VoidV0(_) => quote!(),
                            Case::TupleV0(c) => {
                                let ts = c
                                    .type_
                                    .iter()
                                    .map(|t| self.ty(t, &quote!(self)))
                                    .collect::<Result<Vec<_>>>()?;
                                quote!((#(#ts),*))
                            }
                        };
                        Ok(quote!(#[doc=#doc] #[serde(rename=#wire)] #id #payload))
                    })
                    .collect::<Result<Vec<_>>>()?;
                quote!(#[doc=#doc] #derives pub enum #id {#(#cases,)*})
            }
            _ => return Err("expected a UDT".into()),
        })
    }

    fn by_value(&self, t: &T) -> bool {
        match t {
            T::Bool
            | T::Void
            | T::U32
            | T::I32
            | T::U64
            | T::I64
            | T::Timepoint
            | T::Duration
            | T::U128
            | T::I128
            | T::U256
            | T::I256 => true,
            T::Tuple(t) if t.value_types.is_empty() => true,
            T::Udt(t) => self
                .types
                .get(&t.name.to_utf8_string_lossy())
                .is_some_and(|(e, _)| matches!(e, Entry::UdtEnumV0(_) | Entry::UdtErrorEnumV0(_))),
            _ => false,
        }
    }

    fn validate_type(
        &self,
        t: &T,
        stack: &mut BTreeSet<String>,
        validated: &mut BTreeMap<String, usize>,
        depth: usize,
    ) -> Result<usize> {
        if depth > 100 {
            return Err("spec nesting exceeds 100".into());
        }
        if let T::Udt(t) = t {
            let name = text(t.name.as_slice())?;
            if let Some(&height) = validated.get(&name) {
                if depth + height > 100 {
                    return Err("spec nesting exceeds 100".into());
                }
                return Ok(height);
            }
            let (entry, _) = self
                .types
                .get(&name)
                .ok_or_else(|| format!("unknown UDT {name:?}"))?;
            if !stack.insert(name.clone()) {
                return Err(format!(
                    "recursive UDT {name:?} is not supported by this generator"
                ));
            }
            let mut height = 0;
            for child in entry_types(entry) {
                height = height.max(1 + self.validate_type(child, stack, validated, depth + 1)?);
            }
            stack.remove(&name);
            // Cache the height, since the same UDT may be reached again
            // with a smaller remaining nesting budget.
            validated.insert(name, height);
            return Ok(height);
        }

        let mut height = 0;
        let mut validate = |child: &T| {
            height = height.max(1 + self.validate_type(child, stack, validated, depth + 1)?);
            Ok::<_, String>(())
        };
        match t {
            T::Option(t) => validate(&t.value_type)?,
            T::Result(t) => {
                validate(&t.ok_type)?;
                validate(&t.error_type)?;
                let error_type = match t.error_type.as_ref() {
                    T::Error => true,
                    T::Udt(t) => self
                        .types
                        .get(&t.name.to_utf8_string_lossy())
                        .is_some_and(|(e, _)| matches!(e, Entry::UdtErrorEnumV0(_))),
                    _ => false,
                };
                if !error_type {
                    return Err("Result error type must be Error or a declared error enum".into());
                }
            }
            T::Vec(t) => validate(&t.element_type)?,
            T::Map(t) => {
                validate(&t.key_type)?;
                validate(&t.value_type)?;
            }
            T::Tuple(t) => {
                for t in t.value_types.iter() {
                    validate(t)?;
                }
            }
            _ => (),
        }
        Ok(height)
    }
}

fn entry_types(e: &Entry) -> Vec<&T> {
    match e {
        Entry::FunctionV0(f) => f
            .inputs
            .iter()
            .map(|i| &i.type_)
            .chain(f.outputs.iter())
            .collect(),
        Entry::EventV0(e) => e.params.iter().map(|p| &p.type_).collect(),
        Entry::UdtStructV0(s) => s.fields.iter().map(|f| &f.type_).collect(),
        Entry::UdtUnionV0(u) => u
            .cases
            .iter()
            .flat_map(|c| match c {
                Case::VoidV0(_) => vec![],
                Case::TupleV0(c) => c.type_.iter().collect(),
            })
            .collect(),
        _ => vec![],
    }
}

pub(super) fn module(
    entries: &[Entry],
    _sdk: &TokenStream,
    empty_tuple_structs: &BTreeSet<String>,
) -> Result<TokenStream> {
    if entries.is_empty() {
        return Err("contract interface is empty".into());
    }
    let mut types = BTreeMap::new();
    let mut type_names = BTreeSet::new();
    for e in entries {
        let name = match e {
            Entry::UdtStructV0(s) => Some(s.name.as_slice()),
            Entry::UdtEnumV0(s) => Some(s.name.as_slice()),
            Entry::UdtErrorEnumV0(s) => Some(s.name.as_slice()),
            Entry::UdtUnionV0(s) => Some(s.name.as_slice()),
            _ => None,
        };
        if let Some(name) = name {
            let wire = text(name)?;
            let id = ident(&wire, true)?;
            unique(&mut type_names, &id, "type")?;
            types.insert(wire, (e, id));
        }
    }
    let g = Generator { types };
    for name in empty_tuple_structs {
        match g.types.get(name) {
            Some((Entry::UdtStructV0(s), _)) if s.fields.is_empty() => (),
            Some(_) => {
                return Err(format!(
                    "empty_tuple_structs: {name:?} is not a fieldless struct"
                ));
            }
            None => return Err(format!("empty_tuple_structs: unknown type {name:?}")),
        }
    }
    let mut stack = BTreeSet::new();
    let mut validated = BTreeMap::new();
    for e in entries {
        for t in entry_types(e) {
            g.validate_type(t, &mut stack, &mut validated, 0)?;
        }
    }
    let data = g
        .types
        .iter()
        .map(|(name, (e, id))| g.data_type(e, id, empty_tuple_structs.contains(name)))
        .collect::<Result<Vec<_>>>()?;
    let mut methods = Vec::new();
    let mut method_names = BTreeSet::new();
    let mut events = Vec::new();
    let mut event_names = BTreeSet::new();
    let mut event_wire_names = BTreeSet::new();
    for e in entries {
        match e {
            Entry::FunctionV0(f) => {
                let wire = text(f.name.as_slice())?;
                let mut id = ident(&wire, false)?;
                if [
                    "new",
                    "connect",
                    "discover",
                    "verify_spec",
                    "from_client",
                    "inner",
                    "into_inner",
                    "decode_event",
                    "network",
                ]
                .contains(&id.to_string().as_str())
                {
                    id = Ident::new(&format!("{id}_contract"), Span::call_site());
                }
                unique(&mut method_names, &id, "method")?;
                let mut arg_names = BTreeSet::new();
                let mut params = Vec::new();
                let mut args = Vec::new();
                for p in f.inputs.iter() {
                    let id = ident(&text(p.name.as_slice())?, false)?;
                    unique(&mut arg_names, &id, "argument")?;
                    let ty = g.ty(&p.type_, &quote!(types))?;
                    let ty = if g.by_value(&p.type_) {
                        ty
                    } else {
                        match p.type_ {
                            T::String | T::Symbol | T::Address | T::MuxedAddress => quote!(&str),
                            T::Bytes | T::BytesN(_) => quote!(&[u8]),
                            _ => quote!(&#ty),
                        }
                    };
                    params.push(quote!(#id:#ty));
                    args.push(id);
                }
                let output = f.outputs.first().cloned().unwrap_or(T::Void);
                let (ok, error) = match &output {
                    T::Result(t) => {
                        let error = if matches!(t.error_type.as_ref(), T::Udt(_)) {
                            g.ty(&t.error_type, &quote!(types))?
                        } else {
                            quote!(__sdk::contract_client::ContractFailure)
                        };
                        (g.ty(&t.ok_type, &quote!(types))?, error)
                    }
                    t => (
                        g.ty(t, &quote!(types))?,
                        quote!(__sdk::contract_client::ContractFailure),
                    ),
                };
                let doc = text(f.doc.as_slice())?;
                methods.push(quote! {
                    #[doc=#doc]
                    pub fn #id(&self,#(#params),*)->::core::result::Result<
                        __sdk::contract_bindings::Call<'_,'s,#ok,#error>,__sdk::contract_spec::SpecError> {
                        self.inner.call(#wire,&(#(#args,)* ))
                            .map(|invocation| __sdk::contract_bindings::Call::new(invocation, &self.network))
                    }
                });
            }
            Entry::EventV0(e) => {
                let wire = text(e.name.as_slice())?;
                if !event_wire_names.insert(wire.clone()) {
                    return Err(format!("duplicate event {wire:?}"));
                }
                let id = ident(&wire, true)?;
                unique(&mut event_names, &id, "event")?;
                let doc = text(e.doc.as_slice())?;
                let mut param_wire_names = BTreeSet::new();
                for p in e.params.iter() {
                    if !param_wire_names.insert(text(p.name.as_slice())?) {
                        return Err(format!("duplicate parameter in event {wire}"));
                    }
                }
                let data_count = e
                    .params
                    .iter()
                    .filter(|p| p.location == stellar_xdr::ScSpecEventParamLocationV0::Data)
                    .count();
                if e.data_format == stellar_xdr::ScSpecEventDataFormat::SingleValue
                    && data_count > 1
                {
                    return Err(format!(
                        "{wire}: single-value event has more than one data parameter"
                    ));
                }
                let fields = g.fields(
                    e.params
                        .iter()
                        .map(|p| {
                            Ok((
                                text(p.name.as_slice())?,
                                p.type_.clone(),
                                text(p.doc.as_slice())?,
                            ))
                        })
                        .collect::<Result<Vec<_>>>()?,
                    &quote!(super::types),
                )?;
                let derives = derive();
                events.push(quote!{
                    #[doc=#doc] #derives pub struct #id {#fields}
                    impl __sdk::contract_bindings::SpecEvent for #id {const NAME:&'static str=#wire;}
                });
            }
            _ => (),
        }
    }
    Ok(quote! {
        /// Native data types declared by this contract.
        pub mod types {#[allow(unused_imports)] use super::__sdk; #(#data)*}
        /// Typed event payloads. Decode through Client to validate the emitter.
        pub mod events {#[allow(unused_imports)] use super::__sdk; #(#events)*}
        /// A typed client bound to an exact interface snapshot.
        pub struct Client<'s> {
            inner:__sdk::contract_client::Client<'s>,
            network: ::std::string::String,
        }
        impl<'s> Client<'s> {
            /// Use the embedded spec without RPC. Call `verify_spec` to check the deployment.
            pub fn new(server:&'s __sdk::Server,contract_id:&str,network:&str)->::core::result::Result<Self,__sdk::contract_spec::SpecError> {
                let inner = __sdk::contract_client::Client::from_spec(server, contract_id, spec()?)?;
                Ok(Self{inner,network:network.into()})
            }
            /// Discover a deployment and reject a different interface snapshot.
            pub async fn discover(server:&'s __sdk::Server,contract_id:&str,network:&str)->::core::result::Result<Self,__sdk::contract_spec::SpecError> {
                Self::from_client(__sdk::contract_client::Client::new(server,contract_id).await?, network)
            }
            /// Check the currently deployed interface against the embedded spec.
            pub async fn verify_spec(&self)->::core::result::Result<(),__sdk::contract_spec::SpecError> {
                self.inner.verify_spec().await
            }
            /// Bind an existing client if its interface matches the embedded spec.
            pub fn from_client(inner:__sdk::contract_client::Client<'s>,network:&str)->::core::result::Result<Self,__sdk::contract_spec::SpecError> {
                if inner.spec().entries()!=spec()?.entries() {
                    return Err(__sdk::contract_spec::SpecError::InvalidSpec(
                        "deployed interface differs from generated bindings; regenerate from its spec".into()
                    ));
                }
                Ok(Self{inner,network:network.into()})
            }
            /// Network passphrase used to build, simulate and prepare invocations.
            pub fn network(&self)->&str {&self.network}
            /// Access metadata, discovery and low-level dynamic calls.
            pub fn inner(&self)->&__sdk::contract_client::Client<'s> {&self.inner}
            /// Return the underlying dynamic client.
            pub fn into_inner(self)->__sdk::contract_client::Client<'s> {self.inner}
            /// Decode the named generated event and validate its emitting contract.
            pub fn decode_event<'e,E:__sdk::contract_bindings::SpecEvent>(
                &self,event:impl Into<__sdk::contract_spec::EventRef<'e>>
            )->::core::result::Result<E,__sdk::contract_spec::EventDecodeError> {
                self.inner.decode_event_as(E::NAME,event)
            }
            #(#methods)*
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stellar_xdr::*;

    fn structure(name: &str, fields: Vec<(&str, T)>) -> Entry {
        Entry::UdtStructV0(ScSpecUdtStructV0 {
            name: name.try_into().unwrap(),
            fields: fields
                .into_iter()
                .map(|(name, type_)| ScSpecUdtStructFieldV0 {
                    name: name.try_into().unwrap(),
                    type_,
                    doc: Default::default(),
                })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
            ..Default::default()
        })
    }
    fn udt(n: &str) -> T {
        T::Udt(ScSpecTypeUdt {
            name: n.try_into().unwrap(),
        })
    }
    fn generate(entries: &[Entry]) -> Result<TokenStream> {
        module(entries, &quote!(::renamed_sdk), &BTreeSet::new())
    }

    #[test]
    fn rejects_empty_tuple_overrides_for_unknown_and_nonempty_types() {
        let entries = [structure("Record", vec![("value", T::U32)])];
        for (name, reason) in [
            ("Missing", "unknown type"),
            ("Record", "not a fieldless struct"),
        ] {
            let overrides = BTreeSet::from([name.to_owned()]);
            let error = module(&entries, &quote!(::renamed_sdk), &overrides).unwrap_err();
            assert!(error.contains("empty_tuple_structs") && error.contains(reason));
        }
    }

    #[test]
    fn emits_valid_rust_with_keywords_and_tuple_structs() {
        let entries = [
            structure(
                "Client",
                vec![("type", T::U32), ("self", T::String), ("gen", T::Bool)],
            ),
            structure("Single", vec![("0", T::U128)]),
            structure("Pair", vec![("0", T::U32), ("1", T::String)]),
            structure("Empty", vec![]),
        ];
        let tokens = generate(&entries).unwrap();
        syn::parse2::<syn::File>(tokens.clone()).unwrap();
        let printed = tokens.to_string();
        assert!(printed.contains("r#type"));
        assert!(printed.contains("self_"));
        assert!(printed.contains("r#gen"));
    }

    #[test]
    fn rejects_type_and_field_name_collisions() {
        assert!(generate(&[
            structure("SomeType", vec![]),
            structure("some_type", vec![])
        ])
        .unwrap_err()
        .contains("collision"));
        assert!(generate(&[structure(
            "A",
            vec![("someField", T::U32), ("some_field", T::U32)]
        )])
        .unwrap_err()
        .contains("collision"));
    }

    #[test]
    fn rejects_unknown_and_recursive_udts() {
        assert!(generate(&[structure("A", vec![("value", udt("Missing"))])])
            .unwrap_err()
            .contains("unknown UDT"));
        assert!(generate(&[structure("A", vec![("value", udt("A"))])])
            .unwrap_err()
            .contains("recursive UDT"));
    }

    #[test]
    fn generates_bindings_with_shared_udts() {
        let mut entries = Vec::new();
        for level in 0..48 {
            let next = udt(&format!("Record{}", level + 1));
            let children = T::Vec(Box::new(ScSpecTypeVec {
                element_type: Box::new(next.clone()),
            }));
            entries.push(structure(
                &format!("Record{level}"),
                vec![("next", next), ("children", children)],
            ));
        }
        entries.push(structure("Record48", vec![("value", T::U32)]));
        assert!(generate(&entries).is_ok());
    }

    #[test]
    fn rechecks_nesting_budget_for_previously_validated_udts() {
        let nested = |wrappers| {
            (0..wrappers).fold(udt("Leaf"), |ty, _| {
                T::Option(Box::new(ScSpecTypeOption {
                    value_type: Box::new(ty),
                }))
            })
        };
        let generate_with_depth = |wrappers| {
            generate(&[
                structure("Leaf", vec![("value", T::U32)]),
                structure(
                    "Root",
                    vec![("shallow", udt("Leaf")), ("deep", nested(wrappers))],
                ),
            ])
        };
        assert!(generate_with_depth(99).is_ok());
        assert!(generate_with_depth(100)
            .unwrap_err()
            .contains("spec nesting exceeds 100"));
    }

    #[test]
    fn rejects_mixed_or_noncontiguous_tuple_struct_fields() {
        for fields in [
            vec![("0", T::U32), ("named", T::U32)],
            vec![("0", T::U32), ("2", T::U32)],
        ] {
            assert!(generate(&[structure("A", fields)])
                .unwrap_err()
                .contains("numbered"));
        }
    }

    #[test]
    fn rejects_nonerror_result_error_type() {
        let ty = T::Result(Box::new(ScSpecTypeResult {
            ok_type: Box::new(T::U32),
            error_type: Box::new(T::U32),
        }));
        assert!(generate(&[structure("A", vec![("value", ty)])])
            .unwrap_err()
            .contains("error type"));
    }

    #[test]
    fn rejects_duplicate_enum_codes() {
        let e = Entry::UdtEnumV0(ScSpecUdtEnumV0 {
            name: "Color".try_into().unwrap(),
            cases: ["Red", "Blue"]
                .into_iter()
                .map(|n| ScSpecUdtEnumCaseV0 {
                    name: n.try_into().unwrap(),
                    value: 7,
                    doc: Default::default(),
                })
                .collect::<Vec<_>>()
                .try_into()
                .unwrap(),
            ..Default::default()
        });
        assert!(generate(&[e]).unwrap_err().contains("duplicate enum code"));
    }
}
