//! Proc-macros for `rsl_abi` (ABI v3).
//!
//! - `#[derive(RSLExtern)]` on a `struct`/`enum` registers a `TypeDesc`
//!   with the per-cdylib `RSL_TYPES` slice and emits its `.rsi` fragment.
//!   Generic types are supported: their type-parameter names are recorded
//!   in `TypeDesc.generics` and layout is reported as zero (instances
//!   cross the boundary as `SValue`, not as a fixed `#[repr(C)]` struct).
//! - `#[rsl_extern]` on a free `fn` keeps the user fn and additionally
//!   emits an `extern "C"` *marshalling wrapper* exported as
//!   `__rsl_fn__<name>`: it takes an owned `SVec<SValue>`, unmarshals each
//!   argument via `FromSValue`, calls the user fn, and marshals the result
//!   back via `ToSValue`. A `FnDesc` is registered in `RSL_FNS`.
//! - `#[rsl_extern]` on `impl <CoreTrait> for <Type>` (Clone / PartialEq /
//!   Debug / Default / Drop) emits the v2 FFI vtable + `TypeImplBinding`.
//! - `#[rsl_trait]` on a `trait` item registers a `TraitDesc` with the
//!   per-cdylib `RSL_TRAITS` slice — the proc-macro equivalent of writing
//!   the `TraitDesc` / `MethodDesc` statics by hand and calling
//!   `register_trait!`. The Rust `trait` is consumed (not re-emitted): a
//!   library trait's method signatures may name rsl-only types and are
//!   never type-checked as Rust. Library trait *impls* (`impl Try for
//!   Option`) are still registered via `ImplDesc` statics.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TS2;
use quote::{format_ident, quote, ToTokens};
use syn::{
    parse_macro_input, Data, DataEnum, DataStruct, DeriveInput, Fields, FieldsNamed,
    FieldsUnnamed, GenericArgument, ImplItem, Item, ItemFn, ItemImpl, ItemTrait,
    PathArguments, TraitItem, Type, Variant,
};

#[proc_macro_derive(RSLExtern)]
pub fn derive_rsl_extern(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_derive(input) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

#[proc_macro_attribute]
pub fn rsl_extern(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let parsed = match syn::parse::<Item>(item) {
        Ok(it) => it,
        Err(e) => return e.to_compile_error().into(),
    };
    let result = match parsed {
        Item::Fn(f) => expand_fn_attr(f),
        Item::Impl(i) => expand_impl_attr(i),
        other => Err(syn::Error::new_spanned(
            &other,
            "#[rsl_extern] must be applied to a free fn or to `impl Trait for Type`",
        )),
    };
    match result {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `#[rsl_trait]` — register a `trait` definition as an ABI v3 `TraitDesc`.
///
/// The annotated `trait` is *consumed*: it is read for its shape (name,
/// generics, associated types, method signatures, super-traits) and a
/// `TraitDesc` static is emitted + pushed into `RSL_TRAITS`. The Rust
/// `trait` itself is not re-emitted — a library trait's signatures may name
/// rsl-only types (`Int`, `Option`, …) that do not resolve as Rust.
#[proc_macro_attribute]
pub fn rsl_trait(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let parsed = match syn::parse::<ItemTrait>(item) {
        Ok(t) => t,
        Err(e) => return e.to_compile_error().into(),
    };
    match expand_trait(parsed) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `#[rsl_impl]` — register an `impl` block as an ABI v3 `ImplDesc`.
///
/// Applied to a syntactically-real `impl` block (the trait need not be a
/// real Rust trait; the block is not re-emitted). For each method it emits
/// an `extern "C"` marshalling wrapper exported as
/// `__rsl_method__<Type>__<Trait>__<method>` and a `MethodDesc`; the whole
/// block becomes one `ImplDesc` pushed into `RSL_IMPLS`.
///
/// Method bodies run in `SValue`-land: the receiver (`self` / `&self` /
/// `&mut self`) and every parameter are bound as `rsl_abi::SValue`, and the
/// body must yield an `SValue`. The signature's *rsl-level* types
/// (`ControlFlow<…>`, `T`, `Self`, …) are read only as descriptor metadata
/// — they are never type-checked against the body.
#[proc_macro_attribute]
pub fn rsl_impl(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let parsed = match syn::parse::<ItemImpl>(item) {
        Ok(i) => i,
        Err(e) => return e.to_compile_error().into(),
    };
    match expand_rsl_impl(parsed) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

// ---- struct / enum derive --------------------------------------------------

fn expand_derive(input: DeriveInput) -> syn::Result<TS2> {
    let ident = &input.ident;
    let ident_str = ident.to_string();
    let generic_names: Vec<String> = input
        .generics
        .type_params()
        .map(|p| p.ident.to_string())
        .collect();
    match &input.data {
        Data::Struct(s) => expand_struct(ident, &ident_str, s, &generic_names),
        Data::Enum(e) => expand_enum(ident, &ident_str, e, &generic_names),
        Data::Union(_) => Err(syn::Error::new_spanned(
            ident,
            "RSLExtern: unions are not supported (use #[repr(C)] struct/enum)",
        )),
    }
}

/// Build the `generics: SSlice<SStr>` field initializer + its backing
/// static (if any). Returns `(static_tokens, field_expr)`.
fn build_generics(ident: &syn::Ident, names: &[String]) -> (TS2, TS2) {
    if names.is_empty() {
        return (quote! {}, quote! { ::rsl_abi::SSlice::empty() });
    }
    let gen_static = format_ident!("__RSL_GENERICS_{}", ident);
    let count = names.len();
    let entries: Vec<TS2> = names
        .iter()
        .map(|n| quote! { ::rsl_abi::SStr::from_str(#n) })
        .collect();
    let st = quote! {
        static #gen_static: [::rsl_abi::SStr<'static>; #count] = [ #(#entries),* ];
    };
    (st, quote! { ::rsl_abi::SSlice::from_slice(&#gen_static) })
}

/// Layout expr: real `size_of`/`align_of` for non-generic types; zeros for
/// generic types (their instances cross FFI as `SValue`).
fn layout_expr(ident: &syn::Ident, is_generic: bool) -> TS2 {
    if is_generic {
        quote! { ::rsl_abi::SLayout { size: 0, align: 1 } }
    } else {
        quote! {
            ::rsl_abi::SLayout {
                size: ::core::mem::size_of::<#ident>(),
                align: ::core::mem::align_of::<#ident>(),
            }
        }
    }
}

fn expand_struct(
    ident: &syn::Ident,
    name_str: &str,
    s: &DataStruct,
    generics: &[String],
) -> syn::Result<TS2> {
    let is_generic = !generics.is_empty();
    let fields_static_ident = format_ident!("__RSL_FIELDS_{}", ident);
    let td_ident = format_ident!("__RSL_TYPE_DESC_{}", ident);
    let reg_ident = format_ident!("__RSL_TYPE_REG_{}", ident);
    let rsi_ident = format_ident!("__RSL_RSI_FRAG_TYPE_{}", ident);
    let rsi_reg_ident = format_ident!("__RSL_RSI_REG_TYPE_{}", ident);

    let (shape_expr, fields_static, rsi_body) = match &s.fields {
        Fields::Named(named) => {
            let (field_entries, rsi_lines) =
                build_named_field_descs(ident, named, is_generic);
            let count = field_entries.len();
            let fields_static = quote! {
                static #fields_static_ident: [::rsl_abi::FieldDesc; #count] = [
                    #(#field_entries),*
                ];
            };
            let shape = quote! {
                ::rsl_abi::SShape::Record {
                    fields: ::rsl_abi::SSlice::from_slice(&#fields_static_ident),
                }
            };
            let body = format!("pub struct {} {{\n{}}}\n", name_str, rsi_lines.concat());
            (shape, fields_static, body)
        }
        Fields::Unnamed(unnamed) => {
            let (field_entries, rsi_args) =
                build_unnamed_field_descs(ident, unnamed, is_generic);
            let count = field_entries.len();
            let fields_static = quote! {
                static #fields_static_ident: [::rsl_abi::FieldDesc; #count] = [
                    #(#field_entries),*
                ];
            };
            let shape = quote! {
                ::rsl_abi::SShape::Tuple {
                    fields: ::rsl_abi::SSlice::from_slice(&#fields_static_ident),
                }
            };
            let body = format!("pub struct {}({});\n", name_str, rsi_args.join(", "));
            (shape, fields_static, body)
        }
        Fields::Unit => {
            let empty = quote! {
                static #fields_static_ident: [::rsl_abi::FieldDesc; 0] = [];
            };
            let shape = quote! { ::rsl_abi::SShape::Unit };
            let body = format!("pub struct {};\n", name_str);
            (shape, empty, body)
        }
    };

    let drop_fn = drop_fn_for(ident);
    let layout = layout_expr(ident, is_generic);
    let (gen_static, gen_expr) = build_generics(ident, generics);

    let out = quote! {
        #[allow(non_upper_case_globals)]
        const _: () = {
            #fields_static
            #gen_static

            static #td_ident: ::rsl_abi::TypeDesc = ::rsl_abi::TypeDesc {
                kind: ::rsl_abi::TypeKind::Struct,
                name: ::rsl_abi::SStr::from_str(#name_str),
                layout: #layout,
                shape: #shape_expr,
                drop_fn: #drop_fn,
                generics: #gen_expr,
            };

            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_TYPES)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #reg_ident: &'static ::rsl_abi::TypeDesc = &#td_ident;

            static #rsi_ident: &str = #rsi_body;
            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_RSI_FRAGMENTS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #rsi_reg_ident: &'static str = #rsi_ident;
        };
    };
    Ok(out)
}

fn expand_enum(
    ident: &syn::Ident,
    name_str: &str,
    e: &DataEnum,
    generics: &[String],
) -> syn::Result<TS2> {
    let is_generic = !generics.is_empty();
    let mut variant_field_statics: Vec<TS2> = Vec::new();
    let mut variant_entries: Vec<TS2> = Vec::new();
    let mut rsi_variant_lines: Vec<String> = Vec::new();
    for (idx, v) in e.variants.iter().enumerate() {
        let v_ident = &v.ident;
        let v_str = v_ident.to_string();
        let fields_static = format_ident!("__RSL_ENUM_FIELDS_{}_{}", ident, v_ident);
        let (entries, rsi_body) = build_variant_fields(ident, v);
        let count = entries.len();
        variant_field_statics.push(quote! {
            static #fields_static: [::rsl_abi::FieldDesc; #count] = [
                #(#entries),*
            ];
        });
        let disc = idx as u64;
        variant_entries.push(quote! {
            ::rsl_abi::VariantDesc {
                name: ::rsl_abi::SStr::from_str(#v_str),
                discriminant: #disc,
                fields: ::rsl_abi::SSlice::from_slice(&#fields_static),
            }
        });
        rsi_variant_lines.push(format!("    {}{},\n", v_str, rsi_body));
    }
    let variant_count = variant_entries.len();
    let variants_static = format_ident!("__RSL_ENUM_VARIANTS_{}", ident);
    let td_ident = format_ident!("__RSL_TYPE_DESC_{}", ident);
    let reg_ident = format_ident!("__RSL_TYPE_REG_{}", ident);
    let rsi_ident = format_ident!("__RSL_RSI_FRAG_TYPE_{}", ident);
    let rsi_reg_ident = format_ident!("__RSL_RSI_REG_TYPE_{}", ident);
    let drop_fn = drop_fn_for(ident);
    let layout = layout_expr(ident, is_generic);
    let (gen_static, gen_expr) = build_generics(ident, generics);
    let rsi_body = format!("pub enum {} {{\n{}}}\n", name_str, rsi_variant_lines.concat());

    let out = quote! {
        #[allow(non_upper_case_globals)]
        const _: () = {
            #(#variant_field_statics)*
            #gen_static

            static #variants_static: [::rsl_abi::VariantDesc; #variant_count] = [
                #(#variant_entries),*
            ];

            static #td_ident: ::rsl_abi::TypeDesc = ::rsl_abi::TypeDesc {
                kind: ::rsl_abi::TypeKind::Enum,
                name: ::rsl_abi::SStr::from_str(#name_str),
                layout: #layout,
                shape: ::rsl_abi::SShape::Enum {
                    variants: ::rsl_abi::SSlice::from_slice(&#variants_static),
                },
                drop_fn: #drop_fn,
                generics: #gen_expr,
            };

            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_TYPES)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #reg_ident: &'static ::rsl_abi::TypeDesc = &#td_ident;

            static #rsi_ident: &str = #rsi_body;
            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_RSI_FRAGMENTS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #rsi_reg_ident: &'static str = #rsi_ident;
        };
    };
    Ok(out)
}

fn build_named_field_descs(
    parent: &syn::Ident,
    named: &FieldsNamed,
    is_generic: bool,
) -> (Vec<TS2>, Vec<String>) {
    let mut entries: Vec<TS2> = Vec::new();
    let mut rsi_lines: Vec<String> = Vec::new();
    for f in &named.named {
        let name = f.ident.as_ref().expect("named field");
        let name_str = name.to_string();
        let ty_str = type_to_rsi_str(&f.ty);
        let ty_ref = type_to_styperef(&f.ty);
        let offset = if is_generic {
            quote! { 0 }
        } else {
            quote! { ::core::mem::offset_of!(#parent, #name) }
        };
        entries.push(quote! {
            ::rsl_abi::FieldDesc {
                name: ::rsl_abi::SStr::from_str(#name_str),
                ty: #ty_ref,
                offset: #offset,
            }
        });
        rsi_lines.push(format!("    {}: {},\n", name_str, ty_str));
    }
    (entries, rsi_lines)
}

fn build_unnamed_field_descs(
    parent: &syn::Ident,
    unnamed: &FieldsUnnamed,
    is_generic: bool,
) -> (Vec<TS2>, Vec<String>) {
    let mut entries: Vec<TS2> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    for (i, f) in unnamed.unnamed.iter().enumerate() {
        let name_str = i.to_string();
        let ty_str = type_to_rsi_str(&f.ty);
        let ty_ref = type_to_styperef(&f.ty);
        let idx = syn::Index::from(i);
        let offset = if is_generic {
            quote! { 0 }
        } else {
            quote! { ::core::mem::offset_of!(#parent, #idx) }
        };
        entries.push(quote! {
            ::rsl_abi::FieldDesc {
                name: ::rsl_abi::SStr::from_str(#name_str),
                ty: #ty_ref,
                offset: #offset,
            }
        });
        args.push(ty_str);
    }
    (entries, args)
}

fn build_variant_fields(_parent: &syn::Ident, v: &Variant) -> (Vec<TS2>, String) {
    // Enum-variant field offsets are recorded as `0`; the FFI shim never
    // consults them (ADT instances cross the boundary as `SValue`).
    let mut entries: Vec<TS2> = Vec::new();
    let mut rsi_body = String::new();
    match &v.fields {
        Fields::Named(named) => {
            rsi_body.push_str(" { ");
            let mut first = true;
            for f in &named.named {
                let name = f.ident.as_ref().unwrap();
                let name_str = name.to_string();
                let ty_str = type_to_rsi_str(&f.ty);
                let ty_ref = type_to_styperef(&f.ty);
                entries.push(quote! {
                    ::rsl_abi::FieldDesc {
                        name: ::rsl_abi::SStr::from_str(#name_str),
                        ty: #ty_ref,
                        offset: 0,
                    }
                });
                if !first {
                    rsi_body.push_str(", ");
                }
                rsi_body.push_str(&format!("{}: {}", name_str, ty_str));
                first = false;
            }
            rsi_body.push_str(" }");
        }
        Fields::Unnamed(unnamed) => {
            rsi_body.push('(');
            let mut first = true;
            for (i, f) in unnamed.unnamed.iter().enumerate() {
                let name_str = i.to_string();
                let ty_str = type_to_rsi_str(&f.ty);
                let ty_ref = type_to_styperef(&f.ty);
                entries.push(quote! {
                    ::rsl_abi::FieldDesc {
                        name: ::rsl_abi::SStr::from_str(#name_str),
                        ty: #ty_ref,
                        offset: 0,
                    }
                });
                if !first {
                    rsi_body.push_str(", ");
                }
                rsi_body.push_str(&ty_str);
                first = false;
            }
            rsi_body.push(')');
        }
        Fields::Unit => {}
    }
    (entries, rsi_body)
}

fn drop_fn_for(_ident: &syn::Ident) -> TS2 {
    quote! { ::core::option::Option::None }
}

// ---- impl-block attribute (v2 core-five vtables) --------------------------

/// Recognised core-5 traits and the `rsl_abi` paths they map to.
fn lookup_trait(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "Clone" => Some(("::rsl_abi::vtable_for_clone", "::rsl_abi::SCLONE_ID")),
        "PartialEq" => {
            Some(("::rsl_abi::vtable_for_partial_eq", "::rsl_abi::SPARTIALEQ_ID"))
        }
        "Debug" => Some(("::rsl_abi::vtable_for_debug", "::rsl_abi::SDEBUG_ID")),
        "Default" => Some(("::rsl_abi::vtable_for_default", "::rsl_abi::SDEFAULT_ID")),
        "Drop" => Some(("::rsl_abi::vtable_for_drop", "::rsl_abi::SDROP_ID")),
        _ => None,
    }
}

fn expand_impl_attr(input: ItemImpl) -> syn::Result<TS2> {
    let trait_path = match &input.trait_ {
        Some((None, path, _)) => path.clone(),
        Some((Some(bang), _, _)) => {
            return Err(syn::Error::new_spanned(
                bang,
                "#[rsl_extern] does not support negative impls",
            ));
        }
        None => {
            return Err(syn::Error::new_spanned(
                &input.self_ty,
                "#[rsl_extern] on inherent impl is not supported; \
                 use `impl <Trait> for <Type>` (one of Clone, PartialEq, Debug, Default, Drop)",
            ));
        }
    };

    let trait_name = trait_path
        .segments
        .last()
        .ok_or_else(|| syn::Error::new_spanned(&trait_path, "empty trait path"))?
        .ident
        .to_string();

    let (vtable_fn_path, id_path) = lookup_trait(&trait_name).ok_or_else(|| {
        syn::Error::new_spanned(
            &trait_path,
            format!(
                "#[rsl_extern]: trait `{}` is not one of the core 5 (Clone, PartialEq, \
                 Debug, Default, Drop). Library traits are registered by std cdylibs \
                 via hand-written TraitDesc/ImplDesc statics.",
                trait_name
            ),
        )
    })?;

    let self_ty = &*input.self_ty;
    let self_ident = type_ident(self_ty).ok_or_else(|| {
        syn::Error::new_spanned(
            self_ty,
            "#[rsl_extern]: `impl Trait for <Type>` requires a bare named type",
        )
    })?;

    let self_ident_str = self_ident.to_string();
    let binding_ident =
        format_ident!("__RSL_TRAIT_BINDING_{}_{}", trait_name, self_ident);
    let reg_ident = format_ident!("__RSL_TRAIT_REG_{}_{}", trait_name, self_ident);

    let vtable_fn_path: syn::Path = syn::parse_str(vtable_fn_path)?;
    let id_path: syn::Path = syn::parse_str(id_path)?;

    let out = quote! {
        #input

        #[allow(non_upper_case_globals)]
        const _: () = {
            static #binding_ident: ::rsl_abi::TypeImplBinding = ::rsl_abi::TypeImplBinding {
                type_name: ::rsl_abi::SStr::from_str(#self_ident_str),
                impl_desc: ::rsl_abi::TraitImplDesc {
                    trait_id: #id_path,
                    vtable: #vtable_fn_path::<#self_ty>()
                        as *const _ as *const (),
                },
            };

            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_TRAIT_IMPLS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #reg_ident: &'static ::rsl_abi::TypeImplBinding = &#binding_ident;
        };
    };
    Ok(out)
}

fn type_ident(ty: &Type) -> Option<syn::Ident> {
    match ty {
        Type::Path(p) if p.qself.is_none() => {
            let seg = p.path.segments.last()?;
            if !seg.arguments.is_empty() {
                return None;
            }
            Some(seg.ident.clone())
        }
        _ => None,
    }
}

// ---- fn attribute: v3 SValue marshalling wrapper --------------------------

fn expand_fn_attr(input: ItemFn) -> syn::Result<TS2> {
    let fn_name = input.sig.ident.clone();
    let fn_name_str = fn_name.to_string();
    let symbol_str = format!("__rsl_fn__{}", fn_name);
    let wrapper_ident = format_ident!("__rsl_wrap__{}", fn_name);

    // Collect parameter types + names.
    let mut param_tys: Vec<Type> = Vec::new();
    let mut params_entries: Vec<TS2> = Vec::new();
    let mut rsi_params: Vec<String> = Vec::new();
    for arg in input.sig.inputs.iter() {
        match arg {
            syn::FnArg::Receiver(r) => {
                return Err(syn::Error::new_spanned(
                    r,
                    "#[rsl_extern] on a method (with `self`) is not supported; \
                     export it as a free fn",
                ));
            }
            syn::FnArg::Typed(pat) => {
                let name = match &*pat.pat {
                    syn::Pat::Ident(pi) => pi.ident.to_string(),
                    _ => "_".to_string(),
                };
                let ty_str = type_to_rsi_str(&pat.ty);
                let ty_ref = type_to_styperef(&pat.ty);
                params_entries.push(quote! {
                    ::rsl_abi::ParamDesc {
                        name: ::rsl_abi::SStr::from_str(#name),
                        ty: #ty_ref,
                    }
                });
                rsi_params.push(format!("{}: {}", name, ty_str));
                param_tys.push((*pat.ty).clone());
            }
        }
    }
    let (ret_str, ret_ty_ref) = match &input.sig.output {
        syn::ReturnType::Default => {
            ("()".to_string(), quote! { ::rsl_abi::STypeRef::Scalar(::rsl_abi::scalar::UNIT) })
        }
        syn::ReturnType::Type(_, ty) => (type_to_rsi_str(ty), type_to_styperef(ty)),
    };

    // Marshalling wrapper body: pull each arg out of the owned SVec, run
    // it through `FromSValue`, call the user fn, marshal result back.
    let arg_count = param_tys.len();
    let unmarshal: Vec<TS2> = param_tys
        .iter()
        .enumerate()
        .map(|(i, ty)| {
            let binding = format_ident!("__a{}", i);
            quote! {
                let #binding: #ty = <#ty as ::rsl_abi::FromSValue>::from_svalue(
                    __it.next().expect("rsl FFI: argument count mismatch")
                );
            }
        })
        .collect();
    let call_args: Vec<TS2> = (0..arg_count)
        .map(|i| {
            let binding = format_ident!("__a{}", i);
            quote! { #binding }
        })
        .collect();

    let params_static = format_ident!("__RSL_FN_PARAMS_{}", fn_name);
    let fd_ident = format_ident!("__RSL_FN_DESC_{}", fn_name);
    let reg_ident = format_ident!("__RSL_FN_REG_{}", fn_name);
    let rsi_ident = format_ident!("__RSL_RSI_FRAG_FN_{}", fn_name);
    let rsi_reg_ident = format_ident!("__RSL_RSI_REG_FN_{}", fn_name);
    let n = params_entries.len();
    let rsi_body = format!(
        "pub fn {}({}) -> {};\n",
        fn_name_str,
        rsi_params.join(", "),
        ret_str
    );

    let out = quote! {
        // User fn kept verbatim (ordinary Rust calling convention).
        #input

        // v3 marshalling wrapper — the actual exported symbol.
        #[no_mangle]
        #[export_name = #symbol_str]
        pub extern "C" fn #wrapper_ident(
            __args: ::rsl_abi::SVec<::rsl_abi::SValue>,
        ) -> ::rsl_abi::SValue {
            let mut __it = __args.take_all().into_iter();
            #(#unmarshal)*
            let __ret = #fn_name(#(#call_args),*);
            ::rsl_abi::ToSValue::to_svalue(__ret)
        }

        #[allow(non_upper_case_globals)]
        const _: () = {
            static #params_static: [::rsl_abi::ParamDesc; #n] = [
                #(#params_entries),*
            ];
            static #fd_ident: ::rsl_abi::FnDesc = ::rsl_abi::FnDesc {
                name: ::rsl_abi::SStr::from_str(#fn_name_str),
                symbol: ::rsl_abi::SStr::from_str(#symbol_str),
                params: ::rsl_abi::SSlice::from_slice(&#params_static),
                ret: #ret_ty_ref,
                abi: ::rsl_abi::SFnAbi::CExternRsl,
            };

            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_FNS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #reg_ident: &'static ::rsl_abi::FnDesc = &#fd_ident;

            static #rsi_ident: &str = #rsi_body;
            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_RSI_FRAGMENTS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #rsi_reg_ident: &'static str = #rsi_ident;
        };
    };
    Ok(out)
}

// ---- trait attribute: ABI v3 TraitDesc ------------------------------------

fn expand_trait(input: ItemTrait) -> syn::Result<TS2> {
    let trait_ident = &input.ident;
    let trait_name = trait_ident.to_string();

    // Trait-level generic parameter names (e.g. `R` in `FromResidual<R>`).
    let generic_names: Vec<String> = input
        .generics
        .type_params()
        .map(|p| p.ident.to_string())
        .collect();

    // Super-traits: `trait Sub: Base1 + Base2` → ["Base1", "Base2"].
    let super_names: Vec<String> = input
        .supertraits
        .iter()
        .filter_map(|b| match b {
            syn::TypeParamBound::Trait(tb) => {
                tb.path.segments.last().map(|s| s.ident.to_string())
            }
            _ => None,
        })
        .collect();

    // Associated types + methods, in source order.
    let mut assoc_names: Vec<String> = Vec::new();
    let mut method_statics: Vec<TS2> = Vec::new();
    let mut method_refs: Vec<TS2> = Vec::new();
    for it in &input.items {
        match it {
            TraitItem::Type(t) => assoc_names.push(t.ident.to_string()),
            TraitItem::Fn(f) => {
                let idx = method_refs.len();
                let m_ident = format_ident!("__RSL_TM_{}", idx);
                let desc =
                    build_method_desc(&f.sig, f.default.is_some(), &generic_names)?;
                method_statics.push(quote! {
                    static #m_ident: ::rsl_abi::MethodDesc = #desc;
                });
                method_refs.push(quote! { &#m_ident });
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "#[rsl_trait]: only associated types and methods are supported",
                ));
            }
        }
    }

    let n_methods = method_refs.len();
    let generics_expr = str_slice_expr(&generic_names, quote! { __RSL_TGEN });
    let assoc_expr = str_slice_expr(&assoc_names, quote! { __RSL_TASSOC });
    let super_expr = str_slice_expr(&super_names, quote! { __RSL_TSUPER });

    let reg_ident = format_ident!("__RSL_TRAIT_REG_{}", trait_ident);

    let out = quote! {
        #[allow(non_upper_case_globals)]
        const _: () = {
            #(#method_statics)*

            static __RSL_TM_REFS: [&'static ::rsl_abi::MethodDesc; #n_methods] =
                [ #(#method_refs),* ];

            static __RSL_TRAIT_DESC: ::rsl_abi::TraitDesc = ::rsl_abi::TraitDesc {
                name: ::rsl_abi::SStr::from_str(#trait_name),
                generics: #generics_expr,
                assoc_types: #assoc_expr,
                methods: ::rsl_abi::SSlice::from_slice(&__RSL_TM_REFS),
                super_traits: #super_expr,
            };

            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_TRAITS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #reg_ident: &'static ::rsl_abi::TraitDesc = &__RSL_TRAIT_DESC;
        };
    };
    Ok(out)
}

/// Emit an `SSlice<SStr>` initializer for a list of names. Empty → an
/// `SSlice::empty()`; otherwise a backing `static` array named `arr_ident`.
fn str_slice_expr(names: &[String], arr_ident: TS2) -> TS2 {
    if names.is_empty() {
        return quote! { ::rsl_abi::SSlice::empty() };
    }
    let count = names.len();
    let entries: Vec<TS2> = names
        .iter()
        .map(|n| quote! { ::rsl_abi::SStr::from_str(#n) })
        .collect();
    quote! {
        {
            static #arr_ident: [::rsl_abi::SStr<'static>; #count] =
                [ #(#entries),* ];
            ::rsl_abi::SSlice::from_slice(&#arr_ident)
        }
    }
}

/// Build a `MethodDesc` const expression from a trait method signature.
fn build_method_desc(
    sig: &syn::Signature,
    has_default_body: bool,
    generics: &[String],
) -> syn::Result<TS2> {
    let name = sig.ident.to_string();
    let mut self_kind = quote! { ::rsl_abi::self_kind::NONE };
    let mut params: Vec<TS2> = Vec::new();
    for arg in &sig.inputs {
        match arg {
            syn::FnArg::Receiver(r) => {
                self_kind = if r.reference.is_none() {
                    quote! { ::rsl_abi::self_kind::VALUE }
                } else if r.mutability.is_some() {
                    quote! { ::rsl_abi::self_kind::MUT }
                } else {
                    quote! { ::rsl_abi::self_kind::SHARED }
                };
            }
            syn::FnArg::Typed(pt) => {
                params.push(styperef_contract(&pt.ty, generics));
            }
        }
    }
    let ret = match &sig.output {
        syn::ReturnType::Default => {
            quote! { ::rsl_abi::STypeRef::Scalar(::rsl_abi::scalar::UNIT) }
        }
        syn::ReturnType::Type(_, t) => styperef_contract(t, generics),
    };
    let params_expr = if params.is_empty() {
        quote! { ::rsl_abi::SSlice::empty() }
    } else {
        quote! { ::rsl_abi::SSlice::from_slice(&[ #(#params),* ]) }
    };
    Ok(quote! {
        ::rsl_abi::MethodDesc {
            rsl_name: ::rsl_abi::SStr::from_str(#name),
            // Trait methods are declarations — the `extern "C"` symbol is
            // carried by each impl's `MethodDesc`, not the trait's.
            export_symbol: ::rsl_abi::SStr::empty(),
            self_kind: #self_kind,
            params: #params_expr,
            ret: #ret,
            has_default_body: #has_default_body,
        }
    })
}

/// Map a scalar type name to its `scalar::*` code, if any.
fn scalar_code(name: &str) -> Option<TS2> {
    match name {
        "i64" | "Int" => Some(quote! { ::rsl_abi::scalar::INT }),
        "f64" | "Float" => Some(quote! { ::rsl_abi::scalar::FLOAT }),
        "bool" | "Bool" => Some(quote! { ::rsl_abi::scalar::BOOL }),
        "char" => Some(quote! { ::rsl_abi::scalar::CHAR }),
        "String" | "SString" | "str" => Some(quote! { ::rsl_abi::scalar::STR }),
        "Never" => Some(quote! { ::rsl_abi::scalar::NEVER }),
        _ => None,
    }
}

/// `STypeRef` const expression for a type appearing in a trait method
/// signature. Unlike `type_to_styperef`, this resolves `Self`, associated
/// projections (`Self::Item`), rigid generic params, and nested type
/// arguments (`ControlFlow<A, B>`) — everything a contract needs.
fn styperef_contract(ty: &Type, generics: &[String]) -> TS2 {
    match ty {
        Type::Reference(r) => {
            let inner = styperef_contract(&r.elem, generics);
            let mutable = r.mutability.is_some();
            quote! { ::rsl_abi::STypeRef::Ref(#mutable, &#inner) }
        }
        Type::Tuple(t) if t.elems.is_empty() => {
            quote! { ::rsl_abi::STypeRef::Scalar(::rsl_abi::scalar::UNIT) }
        }
        Type::Path(p) if p.qself.is_none() => {
            let segs = &p.path.segments;
            // `Self` / `Self::Assoc`.
            if segs.first().map(|s| s.ident == "Self").unwrap_or(false) {
                if segs.len() == 1 {
                    return quote! { ::rsl_abi::STypeRef::SelfTy };
                }
                if segs.len() == 2 {
                    let assoc = segs[1].ident.to_string();
                    return quote! {
                        ::rsl_abi::STypeRef::Projection(
                            &::rsl_abi::STypeRef::SelfTy,
                            ::rsl_abi::SStr::from_str(#assoc),
                        )
                    };
                }
            }
            let Some(last) = segs.last() else {
                return quote! { ::rsl_abi::STypeRef::Scalar(::rsl_abi::scalar::UNIT) };
            };
            let name = last.ident.to_string();
            if let Some(code) = scalar_code(&name) {
                return quote! { ::rsl_abi::STypeRef::Scalar(#code) };
            }
            // A bare single-segment name matching a trait generic param.
            if segs.len() == 1
                && last.arguments.is_empty()
                && generics.iter().any(|g| g == &name)
            {
                return quote! {
                    ::rsl_abi::STypeRef::Param(::rsl_abi::SStr::from_str(#name))
                };
            }
            // Nominal ADT, possibly with type arguments.
            let args: Vec<TS2> = match &last.arguments {
                PathArguments::AngleBracketed(ab) => ab
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        GenericArgument::Type(t) => {
                            Some(styperef_contract(t, generics))
                        }
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            if args.is_empty() {
                quote! {
                    ::rsl_abi::STypeRef::AdtRef(
                        ::rsl_abi::SStr::from_str(#name),
                        ::rsl_abi::SSlice::empty(),
                    )
                }
            } else {
                quote! {
                    ::rsl_abi::STypeRef::AdtRef(
                        ::rsl_abi::SStr::from_str(#name),
                        ::rsl_abi::SSlice::from_slice(&[ #(#args),* ]),
                    )
                }
            }
        }
        // Anything exotic (fn pointers, slices, …) is not part of the
        // contract surface; fall back to unit.
        _ => quote! { ::rsl_abi::STypeRef::Scalar(::rsl_abi::scalar::UNIT) },
    }
}

// ---- impl attribute: ABI v3 ImplDesc + extern "C" wrappers ----------------

fn expand_rsl_impl(input: ItemImpl) -> syn::Result<TS2> {
    if let Some(d) = &input.defaultness {
        return Err(syn::Error::new_spanned(d, "#[rsl_impl]: `default impl` is not supported"));
    }
    // Trait name (empty ⇒ inherent impl).
    let trait_name = match &input.trait_ {
        Some((None, path, _)) => path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default(),
        Some((Some(bang), _, _)) => {
            return Err(syn::Error::new_spanned(
                bang,
                "#[rsl_impl]: negative impls are not supported",
            ));
        }
        None => String::new(),
    };

    // Impl-level generic parameter names (`impl<T> …`).
    let generics: Vec<String> = input
        .generics
        .type_params()
        .map(|p| p.ident.to_string())
        .collect();

    let self_ty = &*input.self_ty;
    let self_ty_ref = styperef_contract(self_ty, &generics);
    let self_name = type_base_name(self_ty).ok_or_else(|| {
        syn::Error::new_spanned(
            self_ty,
            "#[rsl_impl]: `impl … for <Type>` requires a named self type",
        )
    })?;
    // Symbol-safe disambiguator: trait name, or `inherent`.
    let trait_tag = if trait_name.is_empty() {
        "inherent".to_string()
    } else {
        trait_name.clone()
    };

    // Associated-type bindings + methods, in source order.
    let mut assoc: Vec<(String, TS2)> = Vec::new();
    let mut method_statics: Vec<TS2> = Vec::new();
    let mut method_refs: Vec<TS2> = Vec::new();
    let mut wrappers: Vec<TS2> = Vec::new();
    for it in &input.items {
        match it {
            ImplItem::Type(t) => {
                assoc.push((
                    t.ident.to_string(),
                    styperef_contract(&t.ty, &generics),
                ));
            }
            ImplItem::Fn(f) => {
                let idx = method_refs.len();
                let m_name = f.sig.ident.to_string();
                let export = format!(
                    "__rsl_method__{}__{}__{}",
                    self_name, trait_tag, m_name
                );
                let wrap_ident = format_ident!(
                    "__rsl_wrap_method__{}__{}__{}",
                    self_name,
                    trait_tag,
                    f.sig.ident
                );

                // Receiver → self_kind; remaining args → param descriptors
                // + `SValue` bindings (the body runs in SValue-land).
                let mut self_kind = quote! { ::rsl_abi::self_kind::NONE };
                let mut has_receiver = false;
                let mut param_descs: Vec<TS2> = Vec::new();
                let mut arg_binds: Vec<TS2> = Vec::new();
                for arg in &f.sig.inputs {
                    match arg {
                        syn::FnArg::Receiver(r) => {
                            has_receiver = true;
                            self_kind = if r.reference.is_none() {
                                quote! { ::rsl_abi::self_kind::VALUE }
                            } else if r.mutability.is_some() {
                                quote! { ::rsl_abi::self_kind::MUT }
                            } else {
                                quote! { ::rsl_abi::self_kind::SHARED }
                            };
                        }
                        syn::FnArg::Typed(pt) => {
                            param_descs
                                .push(styperef_contract(&pt.ty, &generics));
                            let pname = match &*pt.pat {
                                syn::Pat::Ident(pi) => pi.ident.clone(),
                                _ => format_ident!("__p{}", arg_binds.len()),
                            };
                            arg_binds.push(quote! {
                                let #pname: ::rsl_abi::SValue = __it
                                    .next()
                                    .expect("rsl FFI: argument count mismatch");
                            });
                        }
                    }
                }
                let recv_bind = if has_receiver {
                    quote! {
                        let __self: ::rsl_abi::SValue = __it
                            .next()
                            .expect("rsl FFI: missing receiver");
                    }
                } else {
                    quote! {}
                };
                let ret_ref = match &f.sig.output {
                    syn::ReturnType::Default => {
                        quote! { ::rsl_abi::STypeRef::Scalar(::rsl_abi::scalar::UNIT) }
                    }
                    syn::ReturnType::Type(_, t) => styperef_contract(t, &generics),
                };

                // Body lifted into the wrapper. `self` tokens become the
                // bound `__self` SValue local.
                let body = rename_self_tokens(f.block.to_token_stream());

                wrappers.push(quote! {
                    #[no_mangle]
                    #[export_name = #export]
                    pub extern "C" fn #wrap_ident(
                        __args: ::rsl_abi::SVec<::rsl_abi::SValue>,
                    ) -> ::rsl_abi::SValue {
                        let mut __it = __args.take_all().into_iter();
                        #recv_bind
                        #(#arg_binds)*
                        ::rsl_abi::ToSValue::to_svalue(#body)
                    }
                });

                let params_expr = if param_descs.is_empty() {
                    quote! { ::rsl_abi::SSlice::empty() }
                } else {
                    quote! { ::rsl_abi::SSlice::from_slice(&[ #(#param_descs),* ]) }
                };
                let m_ident = format_ident!("__RSL_IM_{}", idx);
                method_statics.push(quote! {
                    static #m_ident: ::rsl_abi::MethodDesc = ::rsl_abi::MethodDesc {
                        rsl_name: ::rsl_abi::SStr::from_str(#m_name),
                        export_symbol: ::rsl_abi::SStr::from_str(#export),
                        self_kind: #self_kind,
                        params: #params_expr,
                        ret: #ret_ref,
                        has_default_body: false,
                    };
                });
                method_refs.push(quote! { &#m_ident });
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "#[rsl_impl]: only associated types and methods are supported",
                ));
            }
        }
    }

    let n_methods = method_refs.len();
    let generics_expr = str_slice_expr(&generics, quote! { __RSL_IGEN });
    let assoc_expr = if assoc.is_empty() {
        quote! { ::rsl_abi::SSlice::empty() }
    } else {
        let entries: Vec<TS2> = assoc
            .iter()
            .map(|(name, ty)| {
                quote! {
                    ::rsl_abi::SAssocBinding {
                        name: ::rsl_abi::SStr::from_str(#name),
                        ty: #ty,
                    }
                }
            })
            .collect();
        let count = assoc.len();
        quote! {
            {
                static __RSL_IASSOC: [::rsl_abi::SAssocBinding; #count] =
                    [ #(#entries),* ];
                ::rsl_abi::SSlice::from_slice(&__RSL_IASSOC)
            }
        }
    };
    let reg_ident =
        format_ident!("__RSL_IMPL_REG_{}_{}", trait_tag, self_name);

    let out = quote! {
        // extern "C" marshalling wrappers — the actual exported symbols.
        #(#wrappers)*

        #[allow(non_upper_case_globals)]
        const _: () = {
            #(#method_statics)*

            static __RSL_IM_REFS: [&'static ::rsl_abi::MethodDesc; #n_methods] =
                [ #(#method_refs),* ];

            static __RSL_IMPL_DESC: ::rsl_abi::ImplDesc = ::rsl_abi::ImplDesc {
                trait_name: ::rsl_abi::SStr::from_str(#trait_name),
                self_ty: #self_ty_ref,
                generics: #generics_expr,
                assoc_bindings: #assoc_expr,
                methods: ::rsl_abi::SSlice::from_slice(&__RSL_IM_REFS),
            };

            #[::rsl_abi::__private::linkme::distributed_slice(::rsl_abi::RSL_IMPLS)]
            #[linkme(crate = ::rsl_abi::__private::linkme)]
            static #reg_ident: &'static ::rsl_abi::ImplDesc = &__RSL_IMPL_DESC;
        };
    };
    Ok(out)
}

/// Base (un-generic) name of a named type — `Opt` for `Opt<T>`.
fn type_base_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(p) if p.qself.is_none() => {
            p.path.segments.last().map(|s| s.ident.to_string())
        }
        _ => None,
    }
}

/// Replace every `self` identifier in a token stream with `__self` (the
/// name the `#[rsl_impl]` wrapper binds the receiver `SValue` to). Recurses
/// into delimited groups. `Self` (capital) is left untouched.
fn rename_self_tokens(ts: TS2) -> TS2 {
    use proc_macro2::{Group, Ident, TokenTree};
    ts.into_iter()
        .map(|tt| match tt {
            TokenTree::Ident(id) if id == "self" => {
                TokenTree::Ident(Ident::new("__self", id.span()))
            }
            TokenTree::Group(g) => {
                let inner = rename_self_tokens(g.stream());
                let mut ng = Group::new(g.delimiter(), inner);
                ng.set_span(g.span());
                TokenTree::Group(ng)
            }
            other => other,
        })
        .collect()
}

// ---- type stringification + STypeRef -------------------------------------

fn type_to_rsi_str(ty: &Type) -> String {
    let s = ty.to_token_stream().to_string();
    squash_spaces(&s)
}

/// Produce an `STypeRef` const expression for a Rust type. Scalars get a
/// `Scalar` code; everything else becomes a name-only `AdtRef` (the `.rsi`
/// blob carries the fully-resolved form for the loader).
fn type_to_styperef(ty: &Type) -> TS2 {
    let s = type_to_rsi_str(ty);
    let scalar = match s.as_str() {
        "i64" | "Int" => Some(quote! { ::rsl_abi::scalar::INT }),
        "f64" | "Float" => Some(quote! { ::rsl_abi::scalar::FLOAT }),
        "bool" | "Bool" => Some(quote! { ::rsl_abi::scalar::BOOL }),
        "char" => Some(quote! { ::rsl_abi::scalar::CHAR }),
        "()" => Some(quote! { ::rsl_abi::scalar::UNIT }),
        "String" | "SString" | "str" | "&str" => {
            Some(quote! { ::rsl_abi::scalar::STR })
        }
        _ => None,
    };
    match scalar {
        Some(code) => quote! { ::rsl_abi::STypeRef::Scalar(#code) },
        None => quote! {
            ::rsl_abi::STypeRef::AdtRef(
                ::rsl_abi::SStr::from_str(#s),
                ::rsl_abi::SSlice::empty(),
            )
        },
    }
}

fn squash_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ' ' {
            let prev = out.chars().last();
            let next = chars.get(i + 1).copied();
            let keep = matches!(prev, Some(p) if is_id(p))
                && matches!(next, Some(n) if is_id(n));
            if keep {
                out.push(' ');
            }
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

fn is_id(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
