//! Compile-time, offline contract client generation.

use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use std::{collections::BTreeSet, path::PathBuf};
use stellar_xdr::{Limits, WriteXdr};
use syn::{
    parse::{Parse, ParseStream},
    Attribute, Ident, LitStr, Token, Visibility,
};

mod generate;

struct Input {
    attrs: Vec<Attribute>,
    visibility: Visibility,
    module: Ident,
    source: LitStr,
    wasm: bool,
    contract_id: Option<LitStr>,
    empty_tuple_structs: BTreeSet<String>,
}

impl Parse for Input {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let attrs = Attribute::parse_outer(input)?;
        let visibility = input.parse()?;
        input.parse::<Token![mod]>()?;
        let module = input.parse()?;
        let content;
        syn::braced!(content in input);
        let mut source = None;
        let mut contract_id = None;
        let mut empty_tuple_structs = None;
        while !content.is_empty() {
            let key: Ident = content.parse()?;
            content.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "wasm" | "spec" => {
                    if source.is_some() {
                        return Err(syn::Error::new(
                            key.span(),
                            "provide exactly one of `wasm` or `spec`",
                        ));
                    }
                    source = Some((content.parse()?, key == "wasm"));
                }
                "contract_id" => {
                    if contract_id.replace(content.parse()?).is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate contract_id"));
                    }
                }
                "empty_tuple_structs" => {
                    if empty_tuple_structs.is_some() {
                        return Err(syn::Error::new(key.span(), "duplicate empty_tuple_structs"));
                    }
                    let list;
                    syn::bracketed!(list in content);
                    let names = list.parse_terminated(|name| name.parse::<LitStr>(), Token![,])?;
                    let mut types = BTreeSet::new();
                    for name in names {
                        if !types.insert(name.value()) {
                            return Err(syn::Error::new(
                                name.span(),
                                "duplicate type name in empty_tuple_structs",
                            ));
                        }
                    }
                    empty_tuple_structs = Some(types);
                }
                _ => {
                    return Err(syn::Error::new(
                        key.span(),
                        "expected wasm, spec, contract_id, or empty_tuple_structs",
                    ))
                }
            }
            if !content.is_empty() {
                content.parse::<Token![,]>()?;
            }
        }
        let (source, wasm) =
            source.ok_or_else(|| input.error("provide `wasm = \"path\"` or `spec = \"path\"`"))?;
        Ok(Self {
            attrs,
            visibility,
            module,
            source,
            wasm,
            contract_id,
            empty_tuple_structs: empty_tuple_structs.unwrap_or_default(),
        })
    }
}

fn expand(input: Input) -> syn::Result<proc_macro2::TokenStream> {
    let error = |message| syn::Error::new(input.source.span(), message);
    if let Some(id) = &input.contract_id {
        id.value()
            .parse::<stellar_strkey::Contract>()
            .map_err(|_| {
                syn::Error::new(
                    id.span(),
                    "contract_id must be a checksummed Stellar contract address (C...)",
                )
            })?;
    }
    let root = std::env::var_os("CARGO_MANIFEST_DIR")
        .ok_or_else(|| error("CARGO_MANIFEST_DIR is not set".to_string()))?;
    let path = PathBuf::from(root)
        .join(input.source.value())
        .canonicalize()
        .map_err(|e| {
            error(format!(
                "cannot open binding input {}: {e}",
                input.source.value()
            ))
        })?;
    let bytes = std::fs::read(&path).map_err(|e| error(e.to_string()))?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(error("binding input exceeds 16 MiB".into()));
    }
    let entries = if input.wasm {
        let mut sections = 0;
        for payload in wasmparser::Parser::new(0).parse_all(&bytes) {
            if let wasmparser::Payload::CustomSection(s) =
                payload.map_err(|e| error(e.to_string()))?
            {
                if s.name() == "contractspecv0" {
                    sections += 1;
                }
            }
        }
        if sections != 1 {
            return Err(error(
                "expected exactly one contractspecv0 Wasm section".into(),
            ));
        }
        soroban_spec::read::from_wasm(&bytes).map_err(|e| error(e.to_string()))?
    } else {
        soroban_spec::read::parse_raw(&bytes).map_err(|e| error(e.to_string()))?
    };
    let sdk = match proc_macro_crate::crate_name("soroban-client").map_err(|e| {
        error(format!(
            "add soroban-client with feature contract-spec-macros: {e}"
        ))
    })? {
        proc_macro_crate::FoundCrate::Itself => quote!(::soroban_client),
        proc_macro_crate::FoundCrate::Name(name) => {
            let name = Ident::new(&name, Span::call_site());
            quote!(::#name)
        }
    };
    let code = generate::module(&entries, &sdk, &input.empty_tuple_structs).map_err(&error)?;
    let mut raw = Vec::new();
    for entry in &entries {
        raw.extend(
            entry
                .to_xdr(Limits::none())
                .map_err(|e| error(e.to_string()))?,
        );
    }
    let tracked = path
        .to_str()
        .ok_or_else(|| error("input path must be UTF-8".into()))?;
    let Input {
        attrs,
        visibility,
        module,
        contract_id,
        ..
    } = input;
    let default = contract_id.map(|id| quote! {
        /// Optional deployment address supplied to the macro; the RPC server selects the network.
        pub const CONTRACT_ID: &str = #id;
        impl<'s> Client<'s> {
            /// Discover and validate the default deployment through the supplied server.
            pub async fn connect(server: &'s __sdk::Server, network: &str) -> ::core::result::Result<Self, __sdk::contract_spec::SpecError> {
                Self::discover(server, CONTRACT_ID, network).await
            }
        }
    });
    Ok(quote! {
        #(#attrs)*
        #[doc = "Contract-specific RPC bindings generated from a local SEP-48 snapshot."]
        #visibility mod #module {
            use #sdk as __sdk;
            // Track the input even when the proc macro itself is unchanged.
            const _: &[u8] = include_bytes!(#tracked);
            /// The local interface used to generate these bindings.
            pub fn spec() -> ::core::result::Result<__sdk::contract_spec::ContractSpec, __sdk::contract_spec::SpecError> {
                __sdk::contract_bindings::spec(&[#(#raw),*])
            }
            #code
            #default
        }
    })
}

/// Generate a module containing typed RPC bindings from an offline SEP-48 artifact.
#[proc_macro]
pub fn contract_bindings(input: TokenStream) -> TokenStream {
    syn::parse::<Input>(input)
        .and_then(expand)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_sources_and_default_id() {
        let input: Input =
            syn::parse2(quote!(pub mod token {wasm="token.wasm",contract_id="C...",})).unwrap();
        assert!(input.wasm);
        assert!(input.contract_id.is_some());
        let input: Input = syn::parse2(quote!(mod token {spec="token.xdr"})).unwrap();
        assert!(!input.wasm);
    }

    #[test]
    fn rejects_missing_duplicate_and_unknown_settings() {
        for tokens in [
            quote!(
                mod x {}
            ),
            quote!(mod x {wasm="a",spec="b"}),
            quote!(mod x {spec="a",spec="b"}),
            quote!(mod x {source="a"}),
            quote!(mod x {wasm="a",contract_id="x",contract_id="y"}),
            quote!(mod x {wasm="a",empty_tuple_structs=[],empty_tuple_structs=[]}),
            quote!(mod x {wasm="a",empty_tuple_structs=["Empty","Empty"]}),
        ] {
            assert!(syn::parse2::<Input>(tokens).is_err());
        }
    }

    #[test]
    fn contract_id_is_validated_before_reading_files() {
        let input = syn::parse2(quote!(mod x {wasm="missing.wasm",contract_id="GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF"})).unwrap();
        assert!(expand(input)
            .unwrap_err()
            .to_string()
            .contains("contract_id"));
    }

    #[test]
    fn missing_inputs_produce_a_path_diagnostic() {
        let input =
            syn::parse2(quote!(mod x {wasm="this-binding-input-does-not-exist.wasm"})).unwrap();
        assert!(expand(input)
            .unwrap_err()
            .to_string()
            .contains("cannot open binding input"));
    }
}
