// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

use miette::{NamedSource, SourceSpan};
use serde::{Deserialize, Serialize};

use tera::Tera;

use crate::const_expr::{ConstExpr, InitParam, ValueType};
use crate::error::{AidlError, DuplicateCodeRelated, SemanticError};
use crate::parser::Direction;
use crate::{add_indent, parser, Namespace};

// `deprecated` allow: plumbing names the item; module-scoped, so outside consumers still warn.
const ENUM_TEMPLATE: &str = r##"
pub mod {{mod}} {
    #![allow(clippy::all, unused_imports, non_upper_case_globals, non_snake_case, deprecated, reason = "rsbinder-aidl generated code")]
    {{crate}}::declare_binder_enum! {
        {%- if deprecated %}
        {{ deprecated }}
        {%- endif %}
        r#{{enum_name}} : [{{enum_type}}; {{enum_len}}] {
    {%- for member in members %}
        {%- if member.2 %}
            {{ member.2 }}
        {%- endif %}
            r#{{ member.0 }} = {{ member.1 }},
    {%- endfor %}
        }
    }
}
"##;

const UNION_TEMPLATE: &str = r#"
pub mod {{mod}} {
    #![allow(clippy::all, unused_imports, non_upper_case_globals, non_snake_case, non_camel_case_types, dead_code, deprecated, reason = "rsbinder-aidl generated code")]
    #[derive(Debug)]
    {%- if derive|length > 0 %}
    #[derive({{ derive }})]
    {%- endif %}
    {%- if deprecated %}
    {{ deprecated }}
    {%- endif %}
    pub enum r#{{union_name}} {
    {%- for member in members %}
        {%- if member.5 %}
        {{ member.5 }}
        {%- endif %}
        r#{{ member.0 }}({{ member.1 }}),
    {%- endfor %}
    }
    {%- for member in const_members %}
    {%- if member.3 %}
    {{ member.3 }}
    {%- endif %}
    pub const r#{{ member.0 }}: {{ member.1 }} = {{ member.2 }};
    {%- endfor %}
    impl ::core::default::Default for r#{{union_name}} {
        fn default() -> Self {
    {%- if members|length > 0 %}
            Self::{{members[0][0]}}({{members[0][3]}})
    {%- endif %}
        }
    }
    impl {{crate}}::Parcelable for r#{{union_name}} {
        fn write_to_parcel(&self, parcel: &mut {{crate}}::Parcel) -> {{crate}}::Result<()> {
            match self {
    {%- set counter = 0 %}
    {%- for member in members %}
                Self::r#{{member.0}}(v) => {
                    parcel.write(&{{counter}}i32)?;
    {%- if member.4 %}
                    parcel.write(v.as_ref().ok_or({{crate}}::StatusCode::UnexpectedNull)?)
    {%- else %}
                    parcel.write(v)
    {%- endif %}
                }
    {%- set_global counter = counter + 1 %}
    {%- endfor %}
            }
        }
        fn read_from_parcel(&mut self, parcel: &mut {{crate}}::Parcel) -> {{crate}}::Result<()> {
            let tag: i32 = parcel.read()?;
            match tag {
    {%- set counter = 0 %}
    {%- for member in members %}
                {{counter}} => {
                    let value: {{member.1}} = parcel.read()?;
    {%- if member.4 %}
                    if value.is_none() { return ::core::result::Result::Err({{crate}}::StatusCode::UnexpectedNull); }
    {%- endif %}
                    *self = Self::r#{{member.0}}(value);
                    ::core::result::Result::Ok(())
                }
    {%- set_global counter = counter + 1 %}
    {%- endfor %}
                _ => ::core::result::Result::Err({{crate}}::StatusCode::BadValue),
            }
        }
    }
    {{crate}}::impl_serialize_for_parcelable!(r#{{union_name}});
    {{crate}}::impl_deserialize_for_parcelable!(r#{{union_name}});
    impl {{crate}}::ParcelableMetadata for r#{{union_name}} {
        fn descriptor() -> &'static str { "{{ namespace }}" }
        {%- if is_vintf %}
        fn stability(&self) -> {{crate}}::Stability { {{crate}}::Stability::Vintf }
        {%- endif %}
    }
    {{crate}}::declare_binder_enum! {
        Tag : [{{ tag_backing }}; {{ members|length }}] {
    {%- set counter = 0 %}
    {%- for member in members %}
            r#{{ member.2 }} = {{ counter }},
    {%- set_global counter = counter + 1 %}
    {%- endfor %}
        }
    }
    {%- if nested|length>0 %}
    {{nested}}
    {%- endif %}
}
"#;

const PARCELABLE_TEMPLATE: &str = r#"
pub mod {{mod}} {
    #![allow(clippy::all, unused_imports, non_upper_case_globals, non_snake_case, dead_code, deprecated, reason = "rsbinder-aidl generated code")]
    {%- for member in const_members %}
    {%- if member.3 %}
    {{ member.3 }}
    {%- endif %}
    pub const r#{{ member.0 }}: {{ member.1 }} = {{ member.2 }};
    {%- endfor %}
    {%- if type_params|length == 0 %}
    #[derive(Debug)]
    {%- endif %}
    {%- if derive|length > 0 %}
    #[derive({{ derive }})]
    {%- endif %}
    {%- if deprecated %}
    {{ deprecated }}
    {%- endif %}
    pub struct {{name}}{{generics}} {
    {%- for member in members %}
        {%- if member.deprecated %}
        {{ member.deprecated }}
        {%- endif %}
        pub r#{{ member.identifier }}: {{ member.type_decl }},
    {%- endfor %}
    {%- for param in type_params %}
        pub _phantom_{{ param }}: core::marker::PhantomData<{{ param }}>,
    {%- endfor %}
    }
    impl{{generics}} ::core::default::Default for {{ name }}{{generics}} {
        fn default() -> Self {
            Self {
            {%- for member in members %}
                r#{{ member.identifier }}: {{ member.init }},
            {%- endfor %}
            {%- for param in type_params %}
                _phantom_{{ param }}: core::marker::PhantomData,
            {%- endfor %}
            }
        }
    }
    {%- if type_params|length > 0 %}
    impl{{generics}} core::fmt::Debug for {{name}}{{generics}} {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("{{name}}")
            {%- for member in members %}
                .field("{{ member.identifier }}", &self.r#{{ member.identifier }})
            {%- endfor %}
                .finish()
        }
    }
    {%- endif %}
    impl{{generics}} {{crate}}::Parcelable for {{name}}{{generics}} {
        fn write_to_parcel(&self, _parcel: &mut {{crate}}::Parcel) -> {{crate}}::Result<()> {
            _parcel.sized_write(|_sub_parcel| {
                {%- for member in members %}
                {%- if member.needs_unexpected_null %}
                _sub_parcel.write(self.r#{{ member.identifier }}.as_ref().ok_or({{crate}}::StatusCode::UnexpectedNull)?)?;
                {%- else %}
                _sub_parcel.write(&self.r#{{ member.identifier }})?;
                {%- endif %}
                {%- endfor %}
                ::core::result::Result::Ok(())
            })
        }
        fn read_from_parcel(&mut self, _parcel: &mut {{crate}}::Parcel) -> {{crate}}::Result<()> {
            _parcel.sized_read(|_sub_parcel| {
                {%- for member in members %}
                if !_sub_parcel.has_more_data() { return ::core::result::Result::Ok(()); }
                {%- if member.is_holder %}
                _sub_parcel.read_onto(&mut self.r#{{ member.identifier }})?;
                {%- else %}
                self.r#{{ member.identifier }} = _sub_parcel.read()?;
                {%- if member.needs_unexpected_null %}
                if self.r#{{ member.identifier }}.is_none() { return ::core::result::Result::Err({{crate}}::StatusCode::UnexpectedNull); }
                {%- endif %}
                {%- endif %}
                {%- endfor %}
                ::core::result::Result::Ok(())
            })
        }
    }
    {{crate}}::impl_serialize_for_parcelable!({{name}}{{generics}});
    {{crate}}::impl_deserialize_for_parcelable!({{name}}{{generics}});
    impl{{generics}} {{crate}}::ParcelableMetadata for {{name}}{{generics}} {
        fn descriptor() -> &'static str { "{{namespace}}" }
        {%- if is_vintf %}
        fn stability(&self) -> {{crate}}::Stability { {{crate}}::Stability::Vintf }
        {%- endif %}
    }
    {%- if nested|length>0 %}
    {{nested}}
    {%- endif %}
}
"#;

const INTERFACE_TEMPLATE: &str = r#"
pub mod {{mod}} {
    #![allow(clippy::all, unused_imports, non_upper_case_globals, non_snake_case, dead_code, deprecated, reason = "rsbinder-aidl generated code")]
    {%- if enabled_async %}
    {{crate}}::__require_async! {}
    {%- endif %}
    {%- for member in const_members %}
    {%- if member.3 %}
    {{ member.3 }}
    {%- endif %}
    pub const r#{{ member.0 }}: {{ member.1 }} = {{ member.2 }};
    {%- endfor %}
    {%- if version is number %}
    /// Stable-AIDL interface version. Echoed verbatim through
    /// `getInterfaceVersion()`. Matches AOSP `aidl --version N`.
    pub const VERSION: i32 = {{ version }};
    {%- endif %}
    {%- if hash %}
    /// Stable-AIDL frozen-API hash. Echoed verbatim through
    /// `getInterfaceHash()`. Matches AOSP `aidl --hash <s>`; the generator
    /// does not validate it against the AIDL contents (freeze workflow's
    /// responsibility).
    pub const HASH: &str = {{ hash }};
    {%- endif %}
    {%- if deprecated %}
    {{ deprecated }}
    {%- endif %}
    pub trait {{name}}: {{crate}}::Interface + ::core::marker::Send {
        fn descriptor() -> &'static str where Self: Sized { "{{ namespace }}" }
        {%- for member in fn_members %}
        {%- if member.deprecated %}
        {{ member.deprecated }}
        {%- endif %}
        fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}>;
        {%- endfor %}
        {%- if version is number %}
        // Local default; `{{bp_name}}` overrides it with a cached transact.
        fn r#getInterfaceVersion(&self) -> {{crate}}::BinderResult<i32> {
            ::core::result::Result::Ok(VERSION)
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash(&self) -> {{crate}}::BinderResult<::std::string::String> {
            ::core::result::Result::Ok(HASH.into())
        }
        {%- endif %}
        fn getDefaultImpl() -> ::core::option::Option<{{ name }}DefaultRef> where Self: Sized {
            DEFAULT_IMPL.get().cloned()
        }
        fn setDefaultImpl(d: {{ name }}DefaultRef) -> {{ name }}DefaultRef where Self: Sized {
            DEFAULT_IMPL.get_or_init(|| d).clone()
        }
    }
    {%- if enabled_async %}
    {%- if deprecated %}
    {{ deprecated }}
    {%- endif %}
    /// Asynchronous **client** view of `{{name}}` (`.await`-able methods).
    ///
    /// The type parameter selects the async pool that drives the underlying blocking
    /// transact; with the default `tokio` feature use `rsbinder::Tokio`. Obtain a handle by
    /// upgrading a sync proxy with `Strong::into_async::<rsbinder::Tokio>()`, or
    /// directly via `rsbinder::try_get_interface_async::<dyn {{name}}Async<rsbinder::Tokio>>(name).await`.
    /// A `type {{name}}AsyncTokio = dyn {{name}}Async<rsbinder::Tokio>;` alias is a
    /// handy way to avoid repeating the turbofish. Requires the `async` (and,
    /// for `Tokio`, `tokio`) feature.
    pub trait {{name}}Async<__RsbPool>: {{crate}}::Interface + ::core::marker::Send {
        fn descriptor() -> &'static str where Self: Sized { "{{ namespace }}" }
        {%- for member in fn_members %}
        {%- if member.deprecated %}
        {{ member.deprecated }}
        {%- endif %}
        fn r#{{ member.identifier }}<'a>({{ member.args_async }}) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<{{ member.return_type }}>>;
        {%- endfor %}
        {%- if version is number %}
        // Local default; `{{bp_name}}` overrides it with a cached transact (AOSP Rust backend).
        fn r#getInterfaceVersion<'a>(&'a self) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<i32>> {
            ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Ok(VERSION)))
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash<'a>(&'a self) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<::std::string::String>> {
            ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Ok(HASH.into())))
        }
        {%- endif %}
    }
    /// Asynchronous **server** view of `{{name}}`: implement this (with
    /// `#[async_trait]`) on your service, then wrap it with
    /// [`{{bn_name}}::new_async_binder`] to publish it as a binder.
    {%- if deprecated %}
    {{ deprecated }}
    {%- endif %}
    #[{{crate}}::__async_trait]
    pub trait {{name}}AsyncService: {{crate}}::Interface + ::core::marker::Send {
        fn descriptor() -> &'static str where Self: Sized { "{{ namespace }}" }
        {%- for member in fn_members %}
        {%- if member.deprecated %}
        {{ member.deprecated }}
        {%- endif %}
        async fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}>;
        {%- endfor %}
    }
    impl {{bn_name}}
    {
        /// Wrap an async service impl (`{{name}}AsyncService`) into a binder,
        /// bridging it onto the synchronous binder dispatch via `rt`.
        ///
        /// `rt` is a `BinderAsyncRuntime` — e.g. `rsbinder::TokioRuntime(handle)`
        /// with the default `tokio` feature — and each inbound call is driven to
        /// completion with `rt.block_on(..)`. The returned handle is typed as the
        /// **sync** `Strong<dyn {{name}}>` because a binder is transport-neutral:
        /// the async-ness lives in the server impl, not the handle. Clients still
        /// reach it as either `{{name}}` or `{{name}}Async<_>`.
        ///
        /// Calling the returned sync handle *in-process from async code* routes
        /// every method through `rt.block_on(..)`, which re-enters the runtime.
        /// Two separate things decide what happens — the thread the call is made
        /// from, and the runtime `rt` holds. `rsbinder::BinderAsyncRuntime::block_on`
        /// states the contract every implementation has to honor; with the
        /// `tokio` feature, `rsbinder::TokioRuntime` documents both answers for
        /// the Tokio case. On a path that calls repeatedly, convert the handle
        /// once with `into_async::<P>()` for a pool `P` and await it instead: that route
        /// dispatches to the async service directly and never enters `block_on`.
        pub fn new_async_binder<__RsbService, __RsbRuntime>(inner: __RsbService, rt: __RsbRuntime) -> {{crate}}::Strong<dyn {{name}}>
        where
            __RsbService: {{name}}AsyncService + ::core::marker::Sync + ::core::marker::Send + 'static,
            __RsbRuntime: {{crate}}::BinderAsyncRuntime + ::core::marker::Send + ::core::marker::Sync + 'static,
        {
            Self::new_async_binder_with_features(inner, rt, {{crate}}::BinderFeatures::default())
        }

        /// Like [`Self::new_async_binder`] but lets the caller opt into
        /// kernel-level binder features (e.g. `set_requesting_sid`). The async
        /// counterpart to the sync `new_binder_with_features`; without it an
        /// async service could not request those features. See
        /// `rsbinder::BinderFeatures`.
        pub fn new_async_binder_with_features<__RsbService, __RsbRuntime>(
            inner: __RsbService,
            rt: __RsbRuntime,
            features: {{crate}}::BinderFeatures,
        ) -> {{crate}}::Strong<dyn {{name}}>
        where
            __RsbService: {{name}}AsyncService + ::core::marker::Sync + ::core::marker::Send + 'static,
            __RsbRuntime: {{crate}}::BinderAsyncRuntime + ::core::marker::Send + ::core::marker::Sync + 'static,
        {
            struct __RsbAsyncWrapper<__RsbService, __RsbRuntime> {
                _inner: __RsbService,
                _rt: __RsbRuntime,
            }
            impl<__RsbService, __RsbRuntime> {{crate}}::Interface for __RsbAsyncWrapper<__RsbService, __RsbRuntime> where __RsbService: {{crate}}::Interface, __RsbRuntime: ::core::marker::Send + ::core::marker::Sync {
                fn as_binder(&self) -> {{crate}}::SIBinder { self._inner.as_binder() }
                fn dump(&self, _writer: &mut dyn ::std::io::Write, _args: &[::std::string::String]) -> {{crate}}::Result<()> { self._inner.dump(_writer, _args) }
                fn dump_fd(&self, _fd: ::std::os::fd::OwnedFd, _args: &[::std::string::String]) -> {{crate}}::Result<()> { self._inner.dump_fd(_fd, _args) }
                fn shell_command(&self, _cmd: &{{crate}}::shell::ShellCommand) -> {{crate}}::Result<i32> { self._inner.shell_command(_cmd) }
            }
            impl<__RsbService, __RsbRuntime> {{bn_name}}Adapter for __RsbAsyncWrapper<__RsbService, __RsbRuntime>
            where
                __RsbService: {{name}}AsyncService + ::core::marker::Sync + ::core::marker::Send + 'static,
                __RsbRuntime: {{crate}}::BinderAsyncRuntime + ::core::marker::Send + ::core::marker::Sync + 'static,
            {
                fn as_sync(&self) -> &dyn {{name}} {
                    self
                }
                fn as_async(&self) -> &dyn {{name}}AsyncService {
                    &self._inner
                }
                fn try_as_async(&self) -> ::core::option::Option<&dyn {{name}}AsyncService> {
                    ::core::option::Option::Some(&self._inner)
                }
            }
            impl<__RsbService, __RsbRuntime> {{name}} for __RsbAsyncWrapper<__RsbService, __RsbRuntime>
            where
                __RsbService: {{name}}AsyncService + ::core::marker::Sync + ::core::marker::Send + 'static,
                __RsbRuntime: {{crate}}::BinderAsyncRuntime + ::core::marker::Send + ::core::marker::Sync + 'static,
            {
                {%- for member in fn_members %}
                fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
                    self._rt.block_on(self._inner.r#{{ member.identifier }}({{ member.func_call_params }}))
                }
                {%- endfor %}
            }
            let wrapped = __RsbAsyncWrapper { _inner: inner, _rt: rt };
            {%- if is_vintf %}
            let binder = {{crate}}::Binder::new_with_stability_and_features({{bn_name}}(::std::boxed::Box::new(wrapped)), {{crate}}::Stability::Vintf, features);
            {%- else %}
            let binder = {{crate}}::Binder::new_with_stability_and_features({{bn_name}}(::std::boxed::Box::new(wrapped)), {{crate}}::Stability::default(), features);
            {%- endif %}
            {{crate}}::Strong::new(::std::boxed::Box::new(binder))
        }
    }
    {%- endif %}
    pub trait {{ name }}Default: ::core::marker::Send + ::core::marker::Sync {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            ::core::result::Result::Err({{crate}}::StatusCode::UnknownTransaction.into())
        }
        {%- endfor %}
    }
    pub(crate) mod transactions {
        {%- set counter = 0 %}
        {%- for member in fn_members %}
        {%- if member.has_explicit_code %}
        pub(crate) const r#{{ member.identifier }}: {{crate}}::TransactionCode = {{crate}}::FIRST_CALL_TRANSACTION + {{ member.transaction_code }};
        {%- else %}
        pub(crate) const r#{{ member.identifier }}: {{crate}}::TransactionCode = {{crate}}::FIRST_CALL_TRANSACTION + {{ counter }};
        {%- set_global counter = counter + 1 %}
        {%- endif %}
        {%- endfor %}
        {%- if version is number %}
        // AOSP transaction_ids.h kFirstMetaMethodId (version) and kFirstMetaMethodId - 1 (hash).
        pub(crate) const r#getInterfaceVersion: {{crate}}::TransactionCode = {{crate}}::FIRST_CALL_TRANSACTION + 16777214;
        {%- endif %}
        {%- if hash %}
        pub(crate) const r#getInterfaceHash: {{crate}}::TransactionCode = {{crate}}::FIRST_CALL_TRANSACTION + 16777213;
        {%- endif %}
    }
    pub type {{ name }}DefaultRef = ::std::sync::Arc<dyn {{ name }}Default>;
    static DEFAULT_IMPL: ::std::sync::OnceLock<{{ name }}DefaultRef> = ::std::sync::OnceLock::new();
    {{crate}}::declare_binder_interface! {
        {{ name }}["{{ namespace }}"] {
            native: {
                {{ bn_name }}(on_transact),
                {%- if enabled_async %}
                adapter: {{ bn_name }}Adapter,
                r#async: {{ name }}AsyncService,
                {%- endif %}
            },
            {%- if version is number or hash %}
            proxy: {{ bp_name }} {
                {%- if version is number %}
                cached_version: ::std::sync::atomic::AtomicI32 = ::std::sync::atomic::AtomicI32::new(-1){% if hash %},{% endif %}
                {%- endif %}
                {%- if hash %}
                cached_hash: ::std::sync::OnceLock<::std::string::String> = ::std::sync::OnceLock::new()
                {%- endif %}
            },
            {%- else %}
            proxy: {{ bp_name }},
            {%- endif %}
            {%- if enabled_async %}
            r#async: {{ name }}Async,
            {%- endif %}
            {%- if is_vintf %}
            stability: {{crate}}::Stability::Vintf,
            {%- endif %}
            {%- if function_names is iterable %}
            function_names: [
                {%- for function_name in function_names %}
                "{{ function_name }}",
                {%- endfor %}
            ],
            {%- endif %}
            local_transport: enabled,
        }
    }
    impl {{ bp_name }} {
        {%- for member in fn_members %}
        fn build_parcel_{{ member.identifier }}({{ member.args }}) -> {{crate}}::Result<{{crate}}::Parcel> {
            {%- if member.write_funcs|length > 0 %}
            let mut data = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.prepare_request(<Self as {{crate}}::Proxy>::descriptor())?;
            {%- for func in member.write_funcs %}
            {{ func }}
            {%- endfor %}
            {%- else %}
            let data = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.prepare_request(<Self as {{crate}}::Proxy>::descriptor())?;
            {%- endif %}
            ::core::result::Result::Ok(data)
        }
        fn read_response_{{ member.identifier }}({{ member.args }}, _aidl_reply: {{crate}}::Result<::core::option::Option<{{crate}}::Parcel>>) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            {%- if oneway or member.oneway %}
            _aidl_reply?; // propagate transport errors (e.g. dead object); oneway has no reply body
            ::core::result::Result::Ok(())
            {%- else %}
            if let ::core::result::Result::Err({{crate}}::StatusCode::UnknownTransaction) = _aidl_reply {
                if let ::core::option::Option::Some(_aidl_default_impl) = <Self as {{name}}>::getDefaultImpl() {
                  return _aidl_default_impl.r#{{ member.identifier }}({{ member.func_call_params }});
                }
            }
            let mut _aidl_reply = _aidl_reply?.ok_or({{crate}}::StatusCode::UnexpectedNull)?;
            let _status = _aidl_reply.read::<{{crate}}::Status>()?;
            if !_status.is_ok() { return ::core::result::Result::Err(_status); }
            {%- if member.return_type != "()" %}
            let _aidl_return: {{ member.return_type }} = _aidl_reply.read()?;
            {%- endif %}
            {%- for arg in member.read_onto_params %}
            _aidl_reply.read_onto({{ arg }})?;
            {%- endfor %}
            {%- if member.return_type != "()" %}
            ::core::result::Result::Ok(_aidl_return)
            {%- else %}
            ::core::result::Result::Ok(())
            {%- endif %}
            {%- endif %}
        }
        {%- endfor %}
        {%- if version is number %}
        fn build_parcel_getInterfaceVersion(&self) -> {{crate}}::Result<{{crate}}::Parcel> {
            let data = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.prepare_request(<Self as {{crate}}::Proxy>::descriptor())?;
            ::core::result::Result::Ok(data)
        }
        fn read_response_getInterfaceVersion(&self, _aidl_reply: {{crate}}::Result<::core::option::Option<{{crate}}::Parcel>>) -> {{crate}}::BinderResult<i32> {
            let mut _aidl_reply = _aidl_reply?.ok_or({{crate}}::StatusCode::UnexpectedNull)?;
            let _status = _aidl_reply.read::<{{crate}}::Status>()?;
            if !_status.is_ok() { return ::core::result::Result::Err(_status); }
            let _aidl_return: i32 = _aidl_reply.read()?;
            self.cached_version.store(_aidl_return, ::std::sync::atomic::Ordering::Relaxed);
            ::core::result::Result::Ok(_aidl_return)
        }
        {%- endif %}
        {%- if hash %}
        fn build_parcel_getInterfaceHash(&self) -> {{crate}}::Result<{{crate}}::Parcel> {
            let data = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.prepare_request(<Self as {{crate}}::Proxy>::descriptor())?;
            ::core::result::Result::Ok(data)
        }
        fn read_response_getInterfaceHash(&self, _aidl_reply: {{crate}}::Result<::core::option::Option<{{crate}}::Parcel>>) -> {{crate}}::BinderResult<::std::string::String> {
            let mut _aidl_reply = _aidl_reply?.ok_or({{crate}}::StatusCode::UnexpectedNull)?;
            let _status = _aidl_reply.read::<{{crate}}::Status>()?;
            if !_status.is_ok() { return ::core::result::Result::Err(_status); }
            let _aidl_return: ::std::string::String = _aidl_reply.read()?;
            let _ = self.cached_hash.set(_aidl_return.clone());
            ::core::result::Result::Ok(_aidl_return)
        }
        {%- endif %}
    }
    impl {{ name }} for {{ bp_name }} {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            let _aidl_data = self.build_parcel_{{ member.identifier }}({{ member.func_call_params }})?;
            {%- if function_names is iterable %}
            let _aidl_reply = {{crate}}::observe::__trace_client("{{ namespace }}", "{{ member.identifier }}", transactions::r#{{ member.identifier }})
                .in_scope(|| self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#{{ member.identifier }}, _aidl_data, {% if oneway or member.oneway %}{{crate}}::FLAG_ONEWAY | {% endif %}{{crate}}::FLAG_CLEAR_BUF | {{crate}}::FLAG_PRIVATE_LOCAL));
            {%- else %}
            let _aidl_reply = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#{{ member.identifier }}, _aidl_data, {% if oneway or member.oneway %}{{crate}}::FLAG_ONEWAY | {% endif %}{{crate}}::FLAG_CLEAR_BUF | {{crate}}::FLAG_PRIVATE_LOCAL);
            {%- endif %}
            {%- if member.func_call_params|length > 0 %}
            self.read_response_{{ member.identifier }}({{ member.func_call_params }}, _aidl_reply)
            {%- else %}
            self.read_response_{{ member.identifier }}(_aidl_reply)
            {%- endif %}
        }
        {%- endfor %}
        {%- if version is number %}
        fn r#getInterfaceVersion(&self) -> {{crate}}::BinderResult<i32> {
            let _aidl_version = self.cached_version.load(::std::sync::atomic::Ordering::Relaxed);
            if _aidl_version != -1 { return ::core::result::Result::Ok(_aidl_version); }
            let _aidl_data = self.build_parcel_getInterfaceVersion()?;
            {%- if function_names is iterable %}
            let _aidl_reply = {{crate}}::observe::__trace_client("{{ namespace }}", "getInterfaceVersion", transactions::r#getInterfaceVersion)
                .in_scope(|| self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceVersion, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF));
            {%- else %}
            let _aidl_reply = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceVersion, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF);
            {%- endif %}
            self.read_response_getInterfaceVersion(_aidl_reply)
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash(&self) -> {{crate}}::BinderResult<::std::string::String> {
            if let ::core::option::Option::Some(_aidl_hash) = self.cached_hash.get() {
                return ::core::result::Result::Ok(_aidl_hash.clone());
            }
            let _aidl_data = self.build_parcel_getInterfaceHash()?;
            {%- if function_names is iterable %}
            let _aidl_reply = {{crate}}::observe::__trace_client("{{ namespace }}", "getInterfaceHash", transactions::r#getInterfaceHash)
                .in_scope(|| self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceHash, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF));
            {%- else %}
            let _aidl_reply = self.binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceHash, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF);
            {%- endif %}
            self.read_response_getInterfaceHash(_aidl_reply)
        }
        {%- endif %}
    }
    {%- if enabled_async %}
    impl<__RsbPool: {{crate}}::BinderAsyncPool> {{name}}Async<__RsbPool> for {{ bp_name }} {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}<'a>({{ member.args_async }}) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<{{ member.return_type }}>> {
            let _aidl_data = match self.build_parcel_{{ member.identifier }}({{ member.func_call_params }}) {
                ::core::result::Result::Ok(_aidl_data) => _aidl_data,
                ::core::result::Result::Err(err) => return ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Err(err.into()))),
            };
            let binder = self.binder.clone();
            {%- if function_names is iterable %}
            let _aidl_span = {{crate}}::observe::__trace_client("{{ namespace }}", "{{ member.identifier }}", transactions::r#{{ member.identifier }});
            {{crate}}::__spawn_transact::<__RsbPool, _, _, _, _, _, _>(
                move || _aidl_span.in_scope(|| binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#{{ member.identifier }}, _aidl_data, {% if oneway or member.oneway %}{{crate}}::FLAG_ONEWAY | {% endif %}{{crate}}::FLAG_CLEAR_BUF | {{crate}}::FLAG_PRIVATE_LOCAL)),
            {%- else %}
            {{crate}}::__spawn_transact::<__RsbPool, _, _, _, _, _, _>(
                move || binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#{{ member.identifier }}, _aidl_data, {% if oneway or member.oneway %}{{crate}}::FLAG_ONEWAY | {% endif %}{{crate}}::FLAG_CLEAR_BUF | {{crate}}::FLAG_PRIVATE_LOCAL),
            {%- endif %}
                move |_aidl_reply| async move {
                    {%- if member.func_call_params|length > 0 %}
                    self.read_response_{{ member.identifier }}({{ member.func_call_params }}, _aidl_reply)
                    {%- else %}
                    self.read_response_{{ member.identifier }}(_aidl_reply)
                    {%- endif %}
                }
            )
        }
        {%- endfor %}
        {%- if version is number %}
        fn r#getInterfaceVersion<'a>(&'a self) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<i32>> {
            let _aidl_version = self.cached_version.load(::std::sync::atomic::Ordering::Relaxed);
            if _aidl_version != -1 { return ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Ok(_aidl_version))); }
            let _aidl_data = match self.build_parcel_getInterfaceVersion() {
                ::core::result::Result::Ok(_aidl_data) => _aidl_data,
                ::core::result::Result::Err(err) => return ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Err(err.into()))),
            };
            let binder = self.binder.clone();
            {%- if function_names is iterable %}
            let _aidl_span = {{crate}}::observe::__trace_client("{{ namespace }}", "getInterfaceVersion", transactions::r#getInterfaceVersion);
            {{crate}}::__spawn_transact::<__RsbPool, _, _, _, _, _, _>(
                move || _aidl_span.in_scope(|| binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceVersion, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF)),
            {%- else %}
            {{crate}}::__spawn_transact::<__RsbPool, _, _, _, _, _, _>(
                move || binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceVersion, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF),
            {%- endif %}
                move |_aidl_reply| async move {
                    self.read_response_getInterfaceVersion(_aidl_reply)
                }
            )
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash<'a>(&'a self) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<::std::string::String>> {
            if let ::core::option::Option::Some(_aidl_hash) = self.cached_hash.get() {
                return ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Ok(_aidl_hash.clone())));
            }
            let _aidl_data = match self.build_parcel_getInterfaceHash() {
                ::core::result::Result::Ok(_aidl_data) => _aidl_data,
                ::core::result::Result::Err(err) => return ::std::boxed::Box::pin(::std::future::ready(::core::result::Result::Err(err.into()))),
            };
            let binder = self.binder.clone();
            {%- if function_names is iterable %}
            let _aidl_span = {{crate}}::observe::__trace_client("{{ namespace }}", "getInterfaceHash", transactions::r#getInterfaceHash);
            {{crate}}::__spawn_transact::<__RsbPool, _, _, _, _, _, _>(
                move || _aidl_span.in_scope(|| binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceHash, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF)),
            {%- else %}
            {{crate}}::__spawn_transact::<__RsbPool, _, _, _, _, _, _>(
                move || binder.__transport().ok_or({{crate}}::StatusCode::BadType)?.submit_transact(transactions::r#getInterfaceHash, _aidl_data, {{crate}}::FLAG_PRIVATE_LOCAL | {{crate}}::FLAG_CLEAR_BUF),
            {%- endif %}
                move |_aidl_reply| async move {
                    self.read_response_getInterfaceHash(_aidl_reply)
                }
            )
        }
        {%- endif %}
    }
    impl<__RsbPool: {{crate}}::BinderAsyncPool> {{name}}Async<__RsbPool> for {{crate}}::Binder<{{bn_name}}>
    {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}<'a>({{ member.args_async }}) -> {{crate}}::BoxFuture<'a, {{crate}}::BinderResult<{{ member.return_type }}>> {
            match self.0.try_as_async() {
                ::core::option::Option::Some(_aidl_service) => _aidl_service.r#{{ member.identifier }}({{ member.func_call_params }}),
                // Sync-only: the in-process transport, as the async cast gives (plan 17 D-24).
                ::core::option::Option::None => {
                    let _aidl_proxy = {{ bp_name }}::__rsb_local({{crate}}::Interface::as_binder(self));
                    ::std::boxed::Box::pin(async move {
                        <{{ bp_name }} as {{name}}Async<__RsbPool>>::r#{{ member.identifier }}(&_aidl_proxy{% if member.func_call_params|length > 0 %}, {{ member.func_call_params }}{% endif %}).await
                    })
                }
            }
        }
        {%- endfor %}
    }
    {%- endif %}
    impl {{ name }} for {{crate}}::Binder<{{ bn_name }}> {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            {%- if enabled_async %}
            self.0.as_sync().r#{{ member.identifier }}({{ member.func_call_params }})
            {%- else %}
            self.0.r#{{ member.identifier }}({{ member.func_call_params }})
            {%- endif %}
        }
        {%- endfor %}
        {%- if version is number %}
        // The service's override, clamped as `on_transact` clamps it (plan 17 D-16).
        fn r#getInterfaceVersion(&self) -> {{crate}}::BinderResult<i32> {
            {%- if enabled_async %}
            self.0.as_sync().r#getInterfaceVersion().map(|_aidl_v| _aidl_v.min(VERSION))
            {%- else %}
            self.0.r#getInterfaceVersion().map(|_aidl_v| _aidl_v.min(VERSION))
            {%- endif %}
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash(&self) -> {{crate}}::BinderResult<::std::string::String> {
            {%- if enabled_async %}
            let _aidl_service = self.0.as_sync();
            {%- else %}
            let _aidl_service = &*self.0;
            {%- endif %}
            {%- if version is number %}
            match _aidl_service.r#getInterfaceVersion() {
                ::core::result::Result::Ok(_aidl_v) if _aidl_v > VERSION => ::core::result::Result::Ok(::std::string::String::from(HASH)),
                _ => _aidl_service.r#getInterfaceHash(),
            }
            {%- else %}
            _aidl_service.r#getInterfaceHash()
            {%- endif %}
        }
        {%- endif %}
    }
    /// A typed handle implements the interface it points at, so a proxy can be
    /// re-published as a local service on another transport in one line:
    /// `{{ bn_name }}::new_binder(upstream)` (the **gateway** pattern —
    /// `new_binder` takes any `T: {{ name }} + Send + Sync + 'static`).
    /// A gateway that has to change some methods (a binder argument crossing
    /// stacks has to be re-wrapped; a proxy forwarded as-is is refused at the
    /// stack boundary) implements `{{ name }}Delegate` instead.
    impl {{ name }} for {{crate}}::Strong<dyn {{ name }}> {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            (**self).r#{{ member.identifier }}({{ member.func_call_params }})
        }
        {%- endfor %}
        {%- if version is number %}
        // Upstream's version, not VERSION: a gateway speaks for the service it fronts.
        fn r#getInterfaceVersion(&self) -> {{crate}}::BinderResult<i32> {
            (**self).r#getInterfaceVersion()
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash(&self) -> {{crate}}::BinderResult<::std::string::String> {
            (**self).r#getInterfaceHash()
        }
        {%- endif %}
    }
    /// Per-method hooks for a gateway that re-publishes a `{{ name }}`: each
    /// method gets the upstream handle and by default forwards the call to it
    /// unchanged. Override the methods to change and publish with
    /// `{{ bn_name }}::new_binder(rsbinder::bridge::Delegating::new(upstream, hooks))`.
    /// A binder argument is forwarded as it is, which is right when caller and
    /// upstream share one stack; across stacks it is refused, so override that
    /// method and re-wrap the binder (`rsbinder::bridge::Rewrap`).
    pub trait {{ name }}Delegate: ::core::marker::Send + ::core::marker::Sync + 'static {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}(&self, _aidl_upstream: &{{crate}}::Strong<dyn {{ name }}>{{ member.args | trim_start_matches(pat="&self") }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            _aidl_upstream.r#{{ member.identifier }}({{ member.func_call_params }})
        }
        {%- endfor %}
        {%- if version is number %}
        fn r#getInterfaceVersion(&self, _aidl_upstream: &{{crate}}::Strong<dyn {{ name }}>) -> {{crate}}::BinderResult<i32> {
            _aidl_upstream.r#getInterfaceVersion()
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash(&self, _aidl_upstream: &{{crate}}::Strong<dyn {{ name }}>) -> {{crate}}::BinderResult<::std::string::String> {
            _aidl_upstream.r#getInterfaceHash()
        }
        {%- endif %}
    }
    impl<__RsbHooks: {{ name }}Delegate> {{ name }} for {{crate}}::bridge::Delegating<dyn {{ name }}, __RsbHooks> {
        {%- for member in fn_members %}
        fn r#{{ member.identifier }}({{ member.args }}) -> {{crate}}::BinderResult<{{ member.return_type }}> {
            <__RsbHooks as {{ name }}Delegate>::r#{{ member.identifier }}({{crate}}::bridge::Delegating::hooks(self), {{crate}}::bridge::Delegating::upstream(self), {{ member.func_call_params }})
        }
        {%- endfor %}
        {%- if version is number %}
        fn r#getInterfaceVersion(&self) -> {{crate}}::BinderResult<i32> {
            <__RsbHooks as {{ name }}Delegate>::r#getInterfaceVersion({{crate}}::bridge::Delegating::hooks(self), {{crate}}::bridge::Delegating::upstream(self))
        }
        {%- endif %}
        {%- if hash %}
        fn r#getInterfaceHash(&self) -> {{crate}}::BinderResult<::std::string::String> {
            <__RsbHooks as {{ name }}Delegate>::r#getInterfaceHash({{crate}}::bridge::Delegating::hooks(self), {{crate}}::bridge::Delegating::upstream(self))
        }
        {%- endif %}
    }
    fn on_transact(
        _service: &dyn {{ name }}, _code: {{crate}}::TransactionCode, _reader: &mut {{crate}}::Parcel, _reply: &mut {{crate}}::Parcel) -> {{crate}}::Result<()> {
        match _code {
        {%- for member in fn_members %}
            transactions::r#{{ member.identifier }} => {
            {%- if member.enforce_permission_check %}
                {{ member.enforce_permission_check }}
            {%- endif %}
            {%- for decl in member.transaction_decls %}
                {{ decl }}
            {%- endfor %}
                let _aidl_return = _service.r#{{ member.identifier }}({{ member.transaction_params }});
            {%- if not oneway and not member.oneway %}
                match &_aidl_return {
                    ::core::result::Result::Ok(_aidl_return) => {
                        _reply.write(&{{crate}}::Status::from({{crate}}::StatusCode::Ok))?;
                        {%- if member.transaction_has_return %}
                        _reply.write(_aidl_return)?;
                        {%- endif %}
                        {%- for arg in member.transaction_write %}
                        {%- if arg.needs_null_guard %}
                        if {{ arg.identifier }}.iter(){% for _i in range(end=arg.null_guard_flatten) %}.flatten(){% endfor %}.any(::core::option::Option::is_none) { return ::core::result::Result::Err({{crate}}::StatusCode::UnexpectedNull); }
                        {%- endif %}
                        {%- if arg.needs_unwrap %}
                        let {{ arg.identifier }} = {{ arg.identifier }}.as_ref().ok_or({{crate}}::StatusCode::UnexpectedNull)?;
                        {%- endif %}
                        _reply.write(&{{ arg.identifier }})?;
                        {%- endfor %}
                    }
                    ::core::result::Result::Err(_aidl_status) => {
                        _reply.write(_aidl_status)?;
                    }
                }
            {%- endif %}
                ::core::result::Result::Ok(())
            }
        {%- endfor %}
        {%- if version is number %}
            transactions::r#getInterfaceVersion => {
                // At most VERSION: a newer one's methods are not dispatched here (plan 17 D-16).
                let _aidl_return = _service.r#getInterfaceVersion().map(|_aidl_v| _aidl_v.min(VERSION));
                match &_aidl_return {
                    ::core::result::Result::Ok(_aidl_return) => {
                        _reply.write(&{{crate}}::Status::from({{crate}}::StatusCode::Ok))?;
                        _reply.write(_aidl_return)?;
                    }
                    ::core::result::Result::Err(_aidl_status) => {
                        _reply.write(_aidl_status)?;
                    }
                }
                ::core::result::Result::Ok(())
            }
        {%- endif %}
        {%- if hash %}
            transactions::r#getInterfaceHash => {
                {%- if version is number %}
                // A clamped version answers with this module's HASH (plan 17 D-16).
                let _aidl_return = match _service.r#getInterfaceVersion() {
                    ::core::result::Result::Ok(_aidl_v) if _aidl_v > VERSION => ::core::result::Result::Ok(::std::string::String::from(HASH)),
                    _ => _service.r#getInterfaceHash(),
                };
                {%- else %}
                let _aidl_return = _service.r#getInterfaceHash();
                {%- endif %}
                match &_aidl_return {
                    ::core::result::Result::Ok(_aidl_return) => {
                        _reply.write(&{{crate}}::Status::from({{crate}}::StatusCode::Ok))?;
                        _reply.write(_aidl_return)?;
                    }
                    ::core::result::Result::Err(_aidl_status) => {
                        _reply.write(_aidl_status)?;
                    }
                }
                ::core::result::Result::Ok(())
            }
        {%- endif %}
            _ => ::core::result::Result::Err({{crate}}::StatusCode::UnknownTransaction),
        }
    }
    {%- if nested|length>0 %}
    {{nested}}
    {%- endif %}
}
"#;

fn template() -> &'static tera::Tera {
    static TEMPLATES: std::sync::OnceLock<tera::Tera> = std::sync::OnceLock::new();

    TEMPLATES.get_or_init(|| {
        let mut tera = Tera::default();
        tera.add_raw_template("enum", ENUM_TEMPLATE)
            .expect("Failed to add enum template");
        tera.add_raw_template("union", UNION_TEMPLATE)
            .expect("Failed to add union template");
        tera.add_raw_template("parcelable", PARCELABLE_TEMPLATE)
            .expect("Failed to add parcelable template");
        tera.add_raw_template("interface", INTERFACE_TEMPLATE)
            .expect("Failed to add interface template");
        tera
    })
}

// Union has no render entry point — `decl_union` renders directly.

/// One generated constant: `(identifier, type declaration, initializer,
/// deprecation attribute)`. The last element is the rendered
/// `#[deprecated…]` line, or empty.
///
/// A positional tuple, not a struct: the templates index it by position, so
/// unlike [`InterfaceRender`] and friends its shape is fixed — growing it is a
/// breaking change for any front-end that fills it.
pub type ConstMember = (String, String, String, String);

/// One parcelable field.
///
/// `#[non_exhaustive]`: build one with [`ParcelableMember::new`] and assign the
/// rest, so a new template field stays a minor release.
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[non_exhaustive]
pub struct ParcelableMember {
    pub identifier: String,
    /// Rust type declaration of the field.
    pub type_decl: String,
    /// Initializer used by the generated `impl Default`.
    pub init: String,
    /// Read through `read_onto` so a `ParcelableHolder`'s pre-set stability
    /// survives the decode.
    pub is_holder: bool,
    /// A non-nullable binder/PFD field stored as `Option<T>` only for lack of
    /// `Default`, which must unwrap to `UNEXPECTED_NULL` on write rather than
    /// emit a null marker.
    pub needs_unexpected_null: bool,
    /// Rendered `#[deprecated…]` attribute for the field, or empty.
    pub deprecated: String,
}

impl ParcelableMember {
    /// A plain field: no holder read-through, no null guard.
    pub fn new(
        identifier: impl Into<String>,
        type_decl: impl Into<String>,
        init: impl Into<String>,
    ) -> Self {
        Self {
            identifier: identifier.into(),
            type_decl: type_decl.into(),
            init: init.into(),
            is_holder: false,
            needs_unexpected_null: false,
            deprecated: String::new(),
        }
    }
}

/// One enum variant: `(identifier, discriminant, deprecation attribute)`. The
/// last element is the rendered `#[deprecated…]` line, or empty.
///
/// Positional and therefore fixed in shape, as [`ConstMember`] is.
pub type EnumMember = (String, i64, String);

/// Renders an AIDL `@deprecated` javadoc tag into the Rust attribute AOSP's
/// Rust backend emits (`generate_rust.cpp` `GenerateDeprecated`): a bare
/// `#[deprecated]` when the tag carries no note, `#[deprecated = "note"]`
/// otherwise. `None` renders to the empty string.
pub fn deprecated_attr(note: Option<&String>) -> String {
    match note {
        None => String::new(),
        Some(note) if note.is_empty() => "#[deprecated]".to_string(),
        Some(note) => format!("#[deprecated = {}]", quote_rust_string(note)),
    }
}

/// Quotes `s` as a Rust string literal; the note is unconstrained comment text, so escape all.
fn quote_rust_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() || crate::const_expr::is_bidi_control(c) => {
                out.push_str(&format!("\\u{{{:x}}}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// AOSP `ClassName` (`aidl_to_cpp_common.cpp`): the `Bn`/`Bp` stem strips a
/// leading `I` only when an uppercase letter follows, so `interface Foo3`
/// becomes `BnFoo3`, not `Bnoo3`.
pub fn interface_stem(name: &str) -> &str {
    if name.len() >= 2 && name.starts_with('I') && name.as_bytes()[1].is_ascii_uppercase() {
        &name[1..]
    } else {
        name
    }
}

/// Prefix of the names the interface template declares next to user types.
///
/// The `async` half declares type parameters (`__RsbPool`, `__RsbService`,
/// `__RsbRuntime`) and a local struct (`__RsbAsyncWrapper`) in scopes where
/// method signatures are written. A user type spelled with the same name in a
/// signature would resolve to the generated item, so every front-end refuses
/// such names: `rsbinder-aidl` for type declaration names, `#[rsbinder::interface]`
/// for the trait name and the first segment of every signature path.
pub const RESERVED_NAME_PREFIX: &str = "__Rsb";

/// Inputs for [`render_interface`] — the interface template's full context.
///
/// `#[non_exhaustive]`: the template grows fields as AIDL features land, and
/// adding one must stay a minor release. Build one with [`InterfaceRender::new`]
/// and assign the rest.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct InterfaceRender {
    /// Path prefix the generated code uses for rsbinder items: `"rsbinder"`
    /// for downstream crates, `"crate"` when generating inside rsbinder.
    pub crate_name: String,
    /// Name of the wrapping `pub mod`, `r#`-escaped if it is a Rust keyword.
    pub module: String,
    /// Trait name, `r#`-escaped if it is a Rust keyword. [`InterfaceRender::new`]
    /// escapes it; a struct literal must do so itself.
    pub name: String,
    /// Interface descriptor written on the wire.
    pub namespace: String,
    pub bn_name: String,
    pub bp_name: String,
    pub const_members: Vec<ConstMember>,
    pub fn_members: Vec<FnMembers>,
    /// Interface-level `oneway`.
    pub oneway: bool,
    /// Already-rendered nested declarations, spliced into the module.
    pub nested: String,
    pub enabled_async: bool,
    pub is_vintf: bool,
    /// Stable-AIDL `--version N`. `None` emits no `VERSION` constant, no meta
    /// transaction code and no proxy-side cache.
    pub version: Option<i32>,
    /// Stable-AIDL `--hash <s>`, echoed verbatim. Independent of `version`.
    pub hash: Option<String>,
    /// Rendered `#[deprecated…]` attribute for the interface, or empty.
    pub deprecated: String,
    /// Method names indexed by `transaction code - FIRST_CALL_TRANSACTION`,
    /// `""` for an unused id; see [`function_names`]. `None` omits the
    /// table (AOSP `aidl` without `--trace`).
    pub function_names: Option<Vec<String>>,
}

/// The method-name table AOSP `aidl --trace` emits: one slot per method id
/// from 0 up to the last id reached while no more than 10 ids in total have
/// been skipped, each holding its method's name or `""`. Mirrors AOSP
/// `GetFunctionNames` / `GetMaxId` (`system/tools/aidl/aidl_to_common.cpp`),
/// including that skips count only after the first id, so a large first id
/// still sizes the table. Ids above AOSP `kMaxUserSetMethodId` are the meta methods,
/// which the runtime names without the table.
pub fn function_names(fn_members: &[FnMembers]) -> Vec<String> {
    const MAX_SKIP: u32 = 10;
    const MAX_USER_SET_METHOD_ID: u32 = 16_777_114;

    let mut next_implicit = 0;
    let ids: Vec<(u32, &str)> = fn_members
        .iter()
        .map(|m| {
            // Same numbering as the `transactions` module in the template.
            let id = if m.has_explicit_code {
                m.transaction_code
            } else {
                next_implicit += 1;
                next_implicit - 1
            };
            (id, m.identifier.as_str())
        })
        .collect();

    let mut sorted: Vec<u32> = ids.iter().map(|&(id, _)| id).collect();
    sorted.sort_unstable();
    let mut max_id: Option<u32> = None;
    let mut skipped = 0;
    for id in sorted {
        if id > MAX_USER_SET_METHOD_ID {
            break;
        }
        if let Some(last) = max_id {
            skipped += id.saturating_sub(last + 1);
            if skipped > MAX_SKIP {
                break;
            }
        }
        max_id = Some(id);
    }

    let Some(max_id) = max_id else {
        return Vec::new();
    };
    let mut names = vec![String::new(); max_id as usize + 1];
    for (id, name) in ids {
        if id <= max_id {
            names[id as usize] = name.to_string();
        }
    }
    names
}

/// `crate_name` is `rsbinder`, not empty: `impl ::Parcelable for Foo` would still render `Ok`.
impl Default for InterfaceRender {
    fn default() -> Self {
        Self {
            crate_name: "rsbinder".to_string(),
            module: String::new(),
            name: String::new(),
            namespace: String::new(),
            bn_name: String::new(),
            bp_name: String::new(),
            const_members: Vec::new(),
            fn_members: Vec::new(),
            oneway: false,
            nested: String::new(),
            enabled_async: false,
            is_vintf: false,
            version: None,
            hash: None,
            deprecated: String::new(),
            function_names: None,
        }
    }
}

impl Default for ParcelableRender {
    fn default() -> Self {
        Self {
            crate_name: "rsbinder".to_string(),
            module: String::new(),
            name: String::new(),
            namespace: String::new(),
            derive: String::new(),
            members: Vec::new(),
            const_members: Vec::new(),
            nested: String::new(),
            is_vintf: false,
            deprecated: String::new(),
            type_params: Vec::new(),
        }
    }
}

impl Default for EnumRender {
    fn default() -> Self {
        Self {
            crate_name: "rsbinder".to_string(),
            module: String::new(),
            name: String::new(),
            backing_type: String::new(),
            members: Vec::new(),
            deprecated: String::new(),
        }
    }
}

impl InterfaceRender {
    /// Start from a trait name and descriptor, deriving `module`, `bn_name`
    /// and `bp_name` the way the AIDL front-end does. `crate_name` defaults to
    /// `"rsbinder"`.
    ///
    /// `name` is the **unescaped** interface name. A Rust keyword is
    /// `r#`-escaped here for `module`/`name`, while `bn_name`/`bp_name` derive
    /// from the bare stem — escaping before the call would yield `Bnr#type`,
    /// which does not lex.
    pub fn new(name: impl Into<String>, namespace: impl Into<String>) -> Self {
        let raw = name.into();
        let stem = interface_stem(&raw);
        let bn_name = format!("Bn{stem}");
        let bp_name = format!("Bp{stem}");
        let escaped = crate::escape_rust_keyword(&raw).into_owned();
        Self {
            module: escaped.clone(),
            bn_name,
            bp_name,
            namespace: namespace.into(),
            name: escaped,
            ..Default::default()
        }
    }
}

impl ParcelableRender {
    /// Start from a parcelable name and descriptor. `name` is the
    /// **unescaped** name; a Rust keyword is `r#`-escaped here.
    pub fn new(name: impl Into<String>, namespace: impl Into<String>) -> Self {
        let escaped = crate::escape_rust_keyword(&name.into()).into_owned();
        Self {
            module: escaped.clone(),
            name: escaped,
            namespace: namespace.into(),
            ..Default::default()
        }
    }
}

impl EnumRender {
    /// Start from an enum name and its backing Rust type (`i8`/`i32`/`i64`).
    /// `name` is the **unescaped** name: the enum template writes it through
    /// `declare_binder_enum!`, which prefixes `r#` itself, while `module` is
    /// escaped here.
    pub fn new(name: impl Into<String>, backing_type: impl Into<String>) -> Self {
        let raw = name.into();
        Self {
            module: crate::escape_rust_keyword(&raw).into_owned(),
            name: raw,
            backing_type: backing_type.into(),
            ..Default::default()
        }
    }
}

/// Render one interface module. Output is `pub mod {module} { … }`; a
/// front-end that wants the items unwrapped strips the module itself.
///
/// Union has no counterpart here — it is `.aidl`-only.
pub fn render_interface(r: &InterfaceRender) -> Result<String, AidlError> {
    let mut context = tera::Context::new();
    context.insert("crate", &r.crate_name);
    context.insert("mod", &r.module);
    context.insert("name", &r.name);
    context.insert("namespace", &r.namespace);
    context.insert("const_members", &r.const_members);
    context.insert("fn_members", &r.fn_members);
    context.insert("bn_name", &r.bn_name);
    context.insert("bp_name", &r.bp_name);
    context.insert("oneway", &r.oneway);
    context.insert("nested", &r.nested);
    context.insert("enabled_async", &r.enabled_async);
    context.insert("is_vintf", &r.is_vintf);
    // `version`/`hash` are independent: each emits only if set, as AOSP's per-flag conditional.
    context.insert("version", &r.version);
    // Quoted here: `Builder::hash` accepts any non-empty text, `"` and `\` included.
    context.insert(
        "hash",
        &r.hash
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(quote_rust_string),
    );
    context.insert("deprecated", &r.deprecated);
    context.insert("function_names", &r.function_names);

    template()
        .render("interface", &context)
        .map_err(|e| AidlError::Template {
            message: "failed to render the interface template".to_string(),
            source: Box::new(e),
        })
}

/// Inputs for [`render_parcelable`].
///
/// `#[non_exhaustive]`: build one with [`ParcelableRender::new`] and assign the
/// rest, so a new template field stays a minor release.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ParcelableRender {
    pub crate_name: String,
    pub module: String,
    pub name: String,
    pub namespace: String,
    /// Extra `#[derive(..)]` names from `@RustDerive`, already comma-joined.
    pub derive: String,
    pub members: Vec<ParcelableMember>,
    pub const_members: Vec<ConstMember>,
    pub nested: String,
    pub is_vintf: bool,
    /// Rendered `#[deprecated…]` attribute for the parcelable, or empty.
    pub deprecated: String,
    /// Type parameter names of a generic parcelable (`Foo<T, U>`), in
    /// declaration order. Each becomes a `PhantomData` field, as AOSP's
    /// Rust backend emits an unused parameter: no field may have a
    /// parameter's type, so every parameter is unused. The field is `pub`
    /// where AOSP's is private, so `Foo { a, ..Default::default() }`
    /// compiles outside the generated module.
    pub type_params: Vec<String>,
}

/// Render one parcelable module (`pub mod {module} { pub struct {name} … }`).
pub fn render_parcelable(r: &ParcelableRender) -> Result<String, AidlError> {
    let mut context = tera::Context::new();
    context.insert("crate", &r.crate_name);
    context.insert("mod", &r.module);
    context.insert("name", &r.name);
    context.insert("derive", &r.derive);
    context.insert("namespace", &r.namespace);
    context.insert("members", &r.members);
    context.insert("const_members", &r.const_members);
    context.insert("nested", &r.nested);
    context.insert("is_vintf", &r.is_vintf);
    context.insert("deprecated", &r.deprecated);
    context.insert("type_params", &r.type_params);
    // `<T, U>` or nothing, spelled once for the struct and every impl.
    let generics = if r.type_params.is_empty() {
        String::new()
    } else {
        format!("<{}>", r.type_params.join(", "))
    };
    context.insert("generics", &generics);

    template()
        .render("parcelable", &context)
        .map_err(|e| AidlError::Template {
            message: "failed to render the parcelable template".to_string(),
            source: Box::new(e),
        })
}

/// Inputs for [`render_enum`].
///
/// `#[non_exhaustive]`: build one with [`EnumRender::new`] and assign the rest,
/// so a new template field stays a minor release.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct EnumRender {
    pub crate_name: String,
    pub module: String,
    pub name: String,
    /// Backing Rust type (`i8` / `i32` / `i64`).
    pub backing_type: String,
    pub members: Vec<EnumMember>,
    /// Rendered `#[deprecated…]` attribute for the enum, or empty.
    pub deprecated: String,
}

/// Render one backed-enum module.
pub fn render_enum(r: &EnumRender) -> Result<String, AidlError> {
    let mut context = tera::Context::new();
    context.insert("crate", &r.crate_name);
    context.insert("mod", &r.module);
    context.insert("enum_name", &r.name);
    context.insert("enum_type", &r.backing_type);
    context.insert("enum_len", &r.members.len());
    context.insert("members", &r.members);
    context.insert("deprecated", &r.deprecated);

    template()
        .render("enum", &context)
        .map_err(|e| AidlError::Template {
            message: "failed to render the enum template".to_string(),
            source: Box::new(e),
        })
}

/// One out/inout arg written back to the reply in `on_transact`.
///
/// `#[non_exhaustive]`: build one with [`TransactionWrite::new`] and assign the
/// rest, so a new template field stays a minor release.
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[non_exhaustive]
pub struct TransactionWrite {
    pub identifier: String,
    /// Emit an `iter().any(Option::is_none)` → `UNEXPECTED_NULL` guard before
    /// writing this arg back (`TypeGenerator::out_array_needs_null_guard`).
    pub needs_null_guard: bool,
    /// `.flatten()` count between `iter()` and the guard, one per nested
    /// fixed-size dimension (`TypeGenerator::out_array_null_guard_flatten`).
    pub null_guard_flatten: usize,
    /// Unwrap this arg's `Option<T>` into `UNEXPECTED_NULL` before writing it
    /// back (`TypeGenerator::out_scalar_needs_unwrap`).
    pub needs_unwrap: bool,
}

impl TransactionWrite {
    /// An arg written back unguarded; set `needs_null_guard` for the
    /// out-fd-array case.
    pub fn new(identifier: impl Into<String>) -> Self {
        Self {
            identifier: identifier.into(),
            needs_null_guard: false,
            null_guard_flatten: 0,
            needs_unwrap: false,
        }
    }
}

/// Everything the interface template needs about one method, as
/// **pre-rendered Rust fragments** rather than AIDL types.
///
/// This is the seam a second front-end plugs into: `rsbinder-aidl` fills it
/// from the AIDL AST, and the `#[rsbinder::interface]` macro fills it from a
/// Rust trait (plan 2-19 D2), so both produce byte-identical output from the
/// same template. Serialization in the template is trait-generic
/// (`parcel.write(&x)` / `read()`), which is why no type classification
/// survives into this struct.
/// `#[non_exhaustive]`: build one with [`FnMembers::new`] and assign the rest,
/// so a new template field stays a minor release.
#[derive(Serialize, Deserialize, Debug, Default, Clone)]
#[non_exhaustive]
pub struct FnMembers {
    pub identifier: String,
    /// Sync signature args, `&self`-first (`"&self, _arg_x: &str"`).
    pub args: String,
    /// Async signature args with `'a` grafted onto every reference.
    pub args_async: String,
    pub return_type: String,
    /// Proxy-side `data.write(..)` statements, in wire order.
    pub write_funcs: Vec<String>,
    /// Server-side call arguments forwarded to the user's `impl`.
    pub func_call_params: String,
    /// Server-side `let mut _arg_x = ..;` declarations for out/inout args.
    pub transaction_decls: Vec<String>,
    /// Out/inout args written back into the reply.
    pub transaction_write: Vec<TransactionWrite>,
    pub transaction_params: String,
    pub transaction_has_return: bool,
    pub oneway: bool,
    /// Proxy-side `reply.read_onto(..)` statements for out/inout args.
    pub read_onto_params: Vec<String>,
    pub transaction_code: u32,
    pub has_explicit_code: bool,
    /// Pre-rendered Rust block that runs at the top of this method's
    /// `on_transact` arm and replies with `ExceptionCode::Security`
    /// (AOSP `EX_SECURITY`) on permission denial. `None` when neither the
    /// method nor its interface carries `@EnforcePermission`; an
    /// interface-level expression applies to every method without its own
    /// (AOSP Java backend).
    pub enforce_permission_check: Option<String>,
    /// Rendered `#[deprecated…]` attribute for the method, or empty.
    pub deprecated: String,
}

impl FnMembers {
    /// Start from the two fields with no sensible default — the method name
    /// and its transaction code — and assign the rest.
    pub fn new(identifier: impl Into<String>, transaction_code: u32) -> Self {
        Self {
            identifier: identifier.into(),
            transaction_code,
            ..Default::default()
        }
    }
}

/// `vintf_owner`: the `@VintfStability` interface name; signature types join its VINTF closure.
fn make_fn_member(
    method: &parser::MethodDecl,
    crate_name: &str,
    vintf_owner: Option<&str>,
) -> Result<FnMembers, AidlError> {
    let mut func_call_params = String::new();
    let mut args = "&self".to_string();
    let mut args_async = "&'a self".to_string();
    let mut write_funcs = Vec::new();
    let mut transaction_decls = Vec::new();
    let mut transaction_write = Vec::new();
    let mut transaction_params = String::new();
    let mut read_onto_params = Vec::new();

    let mut arg_names = std::collections::HashSet::new();

    for arg in &method.arg_list {
        let generator = arg.to_generator()?;
        generator.ensure_resolvable()?;

        // AOSP `AidlMethod::CheckValid`: duplicates clash as `_arg_<name>` (consumer's E0415).
        if !arg_names.insert(arg.identifier.as_str()) {
            return Err(Generator::decl_error(
                format!(
                    "method '{}' has a duplicate argument name '{}'",
                    method.identifier, arg.identifier
                ),
                generator.type_span(),
            ));
        }
        // AOSP `AidlMethod::CheckValid`: `void` is a return type only.
        if generator.is_void() {
            return Err(Generator::decl_error(
                format!(
                    "'void' is an invalid type for the parameter '{}'",
                    arg.identifier
                ),
                generator.type_span(),
            ));
        }
        // AOSP `GetArgumentAspect`: `ParcelableHolder` has no direction, field-only (b/156872582).
        if generator.is_parcelable_holder() {
            return Err(Generator::decl_error(
                format!(
                    "ParcelableHolder cannot be an argument type ('{}')",
                    arg.identifier
                ),
                generator.type_span(),
            ));
        }
        if let Some(owner) = vintf_owner {
            Generator::ensure_vintf_closure(&generator, "interface", owner)?;
        }

        let type_decl_for_func = generator.type_decl_for_func()?;

        let arg_str = format!(", {}: {}", generator.identifier, type_decl_for_func);

        args += &arg_str;
        args_async += &arg_str.replace('&', "&'a ");
        func_call_params += &format!("{}, ", generator.identifier);

        if !matches!(arg.direction, Direction::Out) {
            if type_decl_for_func.starts_with('&') {
                write_funcs.push(format!("data.write({})?;", generator.identifier));
            } else {
                write_funcs.push(format!("data.write(&{})?;", generator.identifier));
            }
        } else if generator.is_variable_array() {
            if generator.is_nullable {
                write_funcs.push(format!(
                    "data.write_slice_size({}.as_deref())?;",
                    generator.identifier
                ));
            } else {
                write_funcs.push(format!(
                    "data.write_slice_size(::core::option::Option::Some({}))?;",
                    generator.identifier
                ));
            }
        }

        transaction_decls.push(format!("let {};", generator.transaction_decl("_reader")));
        if matches!(arg.direction, Direction::Out) && generator.is_variable_array() {
            if generator.is_nullable {
                transaction_decls.push(format!(
                    "_reader.resize_nullable_out_vec(&mut {})?;",
                    generator.identifier
                ));
            } else {
                transaction_decls.push(format!(
                    "_reader.resize_out_vec(&mut {})?;",
                    generator.identifier
                ));
            }
        }

        transaction_params += &format!("{}, ", generator.func_call_param());
        if matches!(arg.direction, Direction::Out | Direction::Inout) {
            transaction_write.push(TransactionWrite {
                identifier: generator.identifier.to_owned(),
                needs_null_guard: generator.out_array_needs_null_guard(),
                null_guard_flatten: generator.out_array_null_guard_flatten(),
                needs_unwrap: generator.out_scalar_needs_unwrap(),
            });
            read_onto_params.push(generator.identifier);
        }
    }

    let func_call_params = if func_call_params.chars().count() > 2 {
        func_call_params
            .chars()
            .take(func_call_params.chars().count() - 2)
            .collect::<String>()
    } else {
        func_call_params
    };

    let transaction_params = if transaction_params.chars().count() > 2 {
        transaction_params
            .chars()
            .take(transaction_params.chars().count() - 2)
            .collect::<String>()
    } else {
        transaction_params
    };

    let generator =
        if parser::has_annotation(&method.annotation_list, parser::AnnotationType::IsNullable) {
            let nullable_span = method
                .annotation_list
                .iter()
                .find(|a| a.annotation == "@nullable")
                .and_then(|a| a.annotation_span);
            method.r#type.to_generator()?.nullable_at(nullable_span)?
        } else {
            method.r#type.to_generator()?
        };
    generator.ensure_resolvable()?;

    // AOSP `AidlMethod::CheckValid`: C++/NDK peers cannot represent a `ParcelableHolder` return.
    if generator.is_parcelable_holder() {
        return Err(Generator::decl_error(
            format!(
                "method '{}': ParcelableHolder cannot be a return type",
                method.identifier
            ),
            generator.type_span(),
        ));
    }
    if let Some(owner) = vintf_owner {
        Generator::ensure_vintf_closure(&generator, "interface", owner)?;
    }

    let return_type = generator.type_declaration(false);
    let transaction_has_return = return_type != "()";

    let enforce_permission_check = parser::enforce_permission_from_annotation_list(
        &method.annotation_list,
        &method.identifier,
    )?
    .map(|expr| render_enforce_permission_check(&expr, crate_name));

    Ok(FnMembers {
        identifier: method.identifier.to_owned(),
        args,
        args_async,
        return_type,
        write_funcs,
        func_call_params,
        transaction_decls,
        transaction_write,
        transaction_params,
        transaction_has_return,
        oneway: method.oneway,
        read_onto_params,
        transaction_code: method.intvalue.unwrap_or(0) as u32,
        has_explicit_code: method.intvalue.is_some(),
        enforce_permission_check,
        deprecated: deprecated_attr(method.deprecated.as_ref()),
    })
}

/// AOSP `AidlAnnotatable::IsPermissionAnnotated`.
fn is_permission_annotated(annotation_list: &[parser::Annotation]) -> bool {
    annotation_list.iter().any(|a| {
        matches!(
            a.annotation.as_str(),
            "@EnforcePermission" | "@RequiresNoPermission" | "@PermissionManuallyEnforced"
        )
    })
}

/// Early-deny block run before any arg is read (rsbinder design; AOSP C++/Rust backends refuse).
fn render_enforce_permission_check(
    expr: &parser::EnforcePermissionExpr,
    crate_name: &str,
) -> String {
    fn lit(s: &str) -> String {
        // The grammar forbids `\` and `"` here; the escape guards a future relaxation.
        debug_assert!(
            !s.contains('\\') && !s.contains('"'),
            "AIDL grammar must reject {s:?} before reaching codegen"
        );
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }
    // `_reader`: deny over RPC before reading a uid, which is no PMS uid (plan/2-16 Phase A).
    let call = |p: &str| {
        format!(
            "{crate_name}::permission_controller::check_permission(_reader, \"{}\")",
            lit(p)
        )
    };
    let join = |ps: &[String], op: &str| ps.iter().map(|p| call(p)).collect::<Vec<_>>().join(op);
    let condition = match expr {
        parser::EnforcePermissionExpr::Single(p) => call(p),
        parser::EnforcePermissionExpr::AllOf(ps) => join(ps, " && "),
        parser::EnforcePermissionExpr::AnyOf(ps) => join(ps, " || "),
    };
    format!(
        "if !({condition}) {{ \
             _reply.write(&{crate_name}::Status::from({crate_name}::ExceptionCode::Security))?; \
             return ::core::result::Result::Ok(()); \
         }}"
    )
}

/// AOSP code rules: explicit codes are all-or-nothing, non-negative, within `u32`, unique.
fn validate_transaction_codes(decl: &parser::InterfaceDecl) -> Result<(), AidlError> {
    let explicit_count = decl
        .method_list
        .iter()
        .filter(|m| m.intvalue.is_some())
        .count();

    if explicit_count == 0 {
        return Ok(());
    }

    let source_name = parser::current_source_name();
    let source_text = parser::current_source_text();
    let span_of = |span: Option<(usize, usize)>| {
        let (start, end) = span.unwrap_or((0, 0));
        SourceSpan::new(start.into(), end - start)
    };

    // AOSP rule: explicit transaction codes are all-or-nothing.
    if explicit_count < decl.method_list.len() {
        return Err(SemanticError::MixedTransactionIds {
            interface: decl.name.clone(),
            src: NamedSource::new(&source_name, source_text.clone()),
            span: span_of(decl.name_span),
        }
        .into());
    }

    // Detect negative, overflowing, or duplicate transaction codes.
    let mut seen = std::collections::HashMap::new();
    for method in decl.method_list.iter() {
        let Some(code) = method.intvalue else {
            continue;
        };
        if code < 0 {
            return Err(SemanticError::NegativeTransactionCode {
                interface: decl.name.clone(),
                method: method.identifier.clone(),
                code,
                src: NamedSource::new(&source_name, source_text.clone()),
                span: span_of(method.intvalue_span),
            }
            .into());
        }
        if code > u32::MAX as i64 {
            return Err(SemanticError::TransactionCodeOverflow {
                interface: decl.name.clone(),
                method: method.identifier.clone(),
                code,
                src: NamedSource::new(&source_name, source_text.clone()),
                span: span_of(method.intvalue_span),
            }
            .into());
        }
        // AOSP `transaction_ids.h`: the top 100 IDs are meta methods the dup check can't see.
        const K_MAX_USER_SET_METHOD_ID: i64 = 16_777_114;
        if code > K_MAX_USER_SET_METHOD_ID {
            return Err(SemanticError::TransactionCodeReserved {
                interface: decl.name.clone(),
                method: method.identifier.clone(),
                code,
                src: NamedSource::new(&source_name, source_text.clone()),
                span: span_of(method.intvalue_span),
            }
            .into());
        }
        if let Some((prev_name, prev_span)) =
            seen.insert(code, (method.identifier.as_str(), method.identifier_span))
        {
            return Err(SemanticError::DuplicateTransactionCode {
                interface: decl.name.clone(),
                method1: prev_name.to_owned(),
                method2: method.identifier.clone(),
                code,
                src: NamedSource::new(&source_name, source_text.clone()),
                span: span_of(prev_span),
                related: vec![DuplicateCodeRelated {
                    method: method.identifier.clone(),
                    src: NamedSource::new(&source_name, source_text.clone()),
                    span: span_of(method.identifier_span),
                }],
            }
            .into());
        }
    }

    Ok(())
}

pub struct Generator {
    enabled_async: bool,
    is_crate: bool,
    /// AOSP `--version N`; `@VersionSupport` overrides it per interface (`interface_version`).
    version: Option<i32>,
    /// AOSP `--hash <s>`: echoed verbatim, never validated; independent of `version`.
    hash: Option<String>,
    /// AOSP `aidl --trace`: emit each interface's method-name table.
    trace: bool,
}

impl Generator {
    pub fn new(enabled_async: bool, is_crate: bool) -> Self {
        Self {
            enabled_async,
            is_crate,
            version: None,
            hash: None,
            trace: false,
        }
    }

    /// Emit each interface's method-name table, which the runtime uses to
    /// name transactions (`Remotable::transaction_name`). Mirrors AOSP
    /// `aidl --trace`; the public entry point is `Builder::trace`.
    pub fn with_trace(mut self, enable: bool) -> Self {
        self.trace = enable;
        self
    }

    // AOSP `aidl --version N --hash <s>`; public entry points: `Builder::version`/`hash`.
    pub(crate) fn with_version_meta(mut self, version: Option<i32>, hash: Option<String>) -> Self {
        self.version = version;
        self.hash = hash;
        self
    }

    fn get_crate_name(&self) -> &str {
        if self.is_crate {
            "crate"
        } else {
            "rsbinder"
        }
    }

    fn new_context(&self) -> tera::Context {
        let mut context = tera::Context::new();

        context.insert("crate", self.get_crate_name());

        context
    }

    /// Does nothing; kept for API compatibility.
    ///
    /// Constants and enum members are resolved on first use from the parsed
    /// declarations, each in its own declaring scope, so a value does not
    /// depend on which document is generated first and nothing has to be
    /// registered in advance.
    pub fn pre_register_enums(_document: &parser::Document) {}

    pub fn document(&self, document: &parser::Document) -> Result<(String, String), AidlError> {
        parser::set_current_document(document);

        let mut content = String::new();

        Self::ensure_nested_names(None, &document.decls)?;
        content += &self.declarations(&document.decls, 0)?;

        Ok((document.package.clone().unwrap_or_default(), content))
    }

    pub fn declarations(
        &self,
        decls: &Vec<parser::Declaration>,
        indent: usize,
    ) -> Result<String, AidlError> {
        // Templates read `self.is_crate`, type paths a thread-local: set per call so both agree.
        crate::type_generator::set_crate_support(self.is_crate);
        let mut content = String::new();

        for decl in decls {
            match decl {
                parser::Declaration::Interface(decl) => {
                    let _ns = parser::NamespaceGuard::new(&decl.namespace);
                    content += &self.decl_interface(decl, indent)?;
                }

                parser::Declaration::Parcelable(decl) => {
                    let _ns = parser::NamespaceGuard::new(&decl.namespace);
                    content += &self.decl_parcelable(decl, indent)?;
                }

                parser::Declaration::Variable(_decl) => {
                    unreachable!("Unexpected Declaration::Variable : {:?}", _decl);
                }

                parser::Declaration::Enum(decl) => {
                    let _ns = parser::NamespaceGuard::new(&decl.namespace);
                    content += &self.decl_enum(decl, indent)?;
                }

                parser::Declaration::Union(decl) => {
                    let _ns = parser::NamespaceGuard::new(&decl.namespace);
                    content += &self.decl_union(decl, indent)?;
                }
            }
        }

        Ok(content)
    }

    /// AOSP `CheckValidWithMembers`: a type named twice in a scope, or as its parent, is E0428.
    fn ensure_nested_names(
        owner: Option<&str>,
        decls: &[parser::Declaration],
    ) -> Result<(), AidlError> {
        let mut names = std::collections::HashSet::new();
        for decl in decls {
            let span = match decl {
                parser::Declaration::Interface(d) => d.name_span,
                parser::Declaration::Parcelable(d) => d.name_span,
                parser::Declaration::Enum(d) => d.name_span,
                parser::Declaration::Union(d) => d.name_span,
                parser::Declaration::Variable(_) => continue,
            };
            let name = decl.name();
            if Some(name) == owner {
                return Err(Self::decl_error(
                    format!("nested type '{name}' has the same name as its parent"),
                    span,
                ));
            }
            if !names.insert(name) {
                let message = match owner {
                    Some(owner) => format!("'{owner}' has a duplicate nested type '{name}'"),
                    None => format!("duplicate type '{name}'"),
                };
                return Err(Self::decl_error(message, span));
            }
        }
        Ok(())
    }

    /// Diagnostic, with the current source context, for a declaration Rust cannot represent.
    fn decl_error(message: impl Into<String>, span: Option<(usize, usize)>) -> AidlError {
        let (start, end) = span.unwrap_or((0, 0));
        let source = parser::current_source_text();
        let (start, end) = if source.is_empty() {
            (start, end)
        } else {
            let start = start.min(source.len());
            (start, end.clamp(start, source.len()))
        };
        SemanticError::InvalidOperation {
            message: message.into(),
            src: NamedSource::new(parser::current_source_name(), source),
            span: SourceSpan::new(start.into(), end - start),
        }
        .into()
    }

    /// AOSP `AidlVariableDeclaration::CheckValid`: no `void` (array/nullable: new_with_type).
    fn ensure_declarable(
        generator: &crate::type_generator::TypeGenerator,
        owner: &str,
        identifier: &str,
    ) -> Result<(), AidlError> {
        if generator.is_void() {
            return Err(Self::decl_error(
                format!(
                    "'{owner}': declaration '{identifier}' is void, but declarations \
                     cannot be of void type"
                ),
                generator.type_span(),
            ));
        }
        Ok(())
    }

    /// Builds a declaration diagnostic's `(NamedSource, SourceSpan)` from a current-source span.
    fn diagnostic_at(span: Option<(usize, usize)>) -> (NamedSource<String>, SourceSpan) {
        let (start, end) = span.unwrap_or((0, 0));
        let source = parser::current_source_text();
        let (start, end) = if source.is_empty() {
            (start, end)
        } else {
            let start = start.min(source.len());
            (start, end.clamp(start, source.len()))
        };
        (
            NamedSource::new(parser::current_source_name(), source),
            SourceSpan::new(start.into(), end - start),
        )
    }

    /// AOSP `AidlParcelable::CheckValid`: every `@FixedSize` field must itself be fixed size.
    fn ensure_fixed_size_field(
        generator: &crate::type_generator::TypeGenerator,
        kind: &'static str,
        owner: &str,
        field: &str,
    ) -> Result<(), AidlError> {
        if generator.can_be_fixed_size() {
            return Ok(());
        }
        let (src, span) = Self::diagnostic_at(generator.type_span());
        Err(SemanticError::FixedSizeNonFixedField {
            kind,
            owner: owner.to_owned(),
            field: field.to_owned(),
            src,
            span,
        }
        .into())
    }

    /// A constant's type needs a constant form; AOSP's stricter set: `is_supported_constant_type`.
    fn ensure_constant_type(
        generator: &crate::type_generator::TypeGenerator,
        owner: &str,
        identifier: &str,
    ) -> Result<(), AidlError> {
        if generator.is_supported_constant_type() {
            return Ok(());
        }
        Err(Self::decl_error(
            format!(
                "'{owner}': constant '{identifier}' has an unsupported type — a constant \
                 must be a primitive or String (or an array of those)"
            ),
            generator.type_span(),
        ))
    }

    /// VINTF types name only VINTF types: AOSP's `stability: "vintf"` closure (`aidl.cpp`).
    fn ensure_vintf_closure(
        generator: &crate::type_generator::TypeGenerator,
        kind: &'static str,
        owner: &str,
    ) -> Result<(), AidlError> {
        for name in generator.referenced_user_types() {
            let Some(lookup) = parser::lookup_decl_from_name(name, Namespace::AIDL) else {
                continue;
            };
            if parser::is_vintf_scoped(&lookup.ns) {
                continue;
            }
            // AOSP `IsStableApiParcelable`: a `rust_type` parcelable has nothing to annotate.
            if matches!(&lookup.decl, parser::Declaration::Parcelable(decl)
                if !decl.rust_type.is_empty())
            {
                continue;
            }
            let (src, span) = Self::diagnostic_at(generator.type_span());
            return Err(SemanticError::VintfStabilityLeak {
                kind,
                owner: owner.to_owned(),
                referenced: lookup.ns.to_string(Namespace::AIDL),
                src,
                span,
            }
            .into());
        }
        Ok(())
    }

    fn decl_interface(
        &self,
        arg_decl: &parser::InterfaceDecl,
        indent: usize,
    ) -> Result<String, AidlError> {
        let mut decl = arg_decl.clone();

        if parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::JavaOnlyStableParcelable,
        ) {
            return Err(Self::decl_error(
                format!(
                    "interface '{}' is annotated @JavaOnlyStableParcelable: its definition \
                     lives in Java, so no Rust type can be generated",
                    decl.name
                ),
                decl.name_span,
            ));
        }
        // AOSP `GetScopedAnnotation`: nested types inherit it; own annotation needs no decl map.
        let is_vintf = parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::VintfStability,
        ) || parser::is_vintf_scoped(&decl.namespace);

        decl.pre_process();

        let mut const_members = Vec::new();
        let mut fn_members = Vec::new();

        let mut constant_names = std::collections::HashSet::new();
        for constant in decl.constant_list.iter() {
            let generator = constant.r#type.to_generator()?;
            generator.ensure_resolvable()?;
            // AOSP `AidlDefinedType::CheckValid`: two `pub const` of one name is E0428 downstream.
            if !constant_names.insert(constant.identifier.as_str()) {
                return Err(Generator::decl_error(
                    format!(
                        "interface '{}' has a duplicate constant name '{}'",
                        decl.name, constant.identifier
                    ),
                    generator.type_span(),
                ));
            }
            Self::ensure_declarable(&generator, &decl.name, &constant.identifier)?;
            Self::ensure_constant_type(&generator, &decl.name, &constant.identifier)?;
            const_members.push((
                constant.const_identifier(),
                generator.const_type_decl()?,
                generator.init_value(
                    constant.const_expr.as_ref(),
                    InitParam::builder().with_const(true),
                )?,
                deprecated_attr(constant.deprecated.as_ref()),
            ));
        }

        validate_transaction_codes(&decl)?;

        let vintf_owner = is_vintf.then_some(decl.name.as_str());
        // AOSP Java `GeneratePermissionMethod`: an interface-level expression guards every method.
        let iface_permission_check =
            parser::enforce_permission_from_annotation_list(&decl.annotation_list, &decl.name)?
                .map(|expr| render_enforce_permission_check(&expr, self.get_crate_name()));
        let iface_permission_annotated = is_permission_annotated(&decl.annotation_list);
        let version = parser::interface_version(&decl.annotation_list, self.version)?;
        let stem = interface_stem(&decl.name);
        for constant in decl.constant_list.iter() {
            // Module-level values (`Bn*` is a tuple struct); a same-named `pub const` is E0428.
            let generated = match constant.identifier.as_str() {
                "DEFAULT_IMPL" | "on_transact" => true,
                "VERSION" => version.is_some(),
                "HASH" => self.hash.is_some(),
                name => name == format!("Bn{stem}"),
            };
            if generated {
                return Err(Generator::decl_error(
                    format!(
                        "interface '{}': constant '{}' collides with an item of the generated \
                         Rust module",
                        decl.name, constant.identifier
                    ),
                    constant.r#type.to_generator()?.type_span(),
                ));
            }
        }
        let mut method_names = std::collections::HashSet::new();
        for method in decl.method_list.iter() {
            // AOSP `AidlInterface::CheckValid`: duplicates would merge, losing a transaction code.
            if !method_names.insert(method.identifier.as_str()) {
                return Err(Generator::decl_error(
                    format!(
                        "interface '{}' has a duplicate method name '{}'",
                        decl.name, method.identifier
                    ),
                    method.identifier_span,
                ));
            }
            // AOSP `AidlInterface::CheckValid` `reserved_methods`, matched by signature.
            let reserved = match (method.identifier.as_str(), method.arg_list.as_slice()) {
                ("asBinder" | "getInterfaceHash" | "getInterfaceVersion", []) => true,
                ("getTransactionName", [arg]) => {
                    let ty = &arg.r#type;
                    ty.non_array_type.name == "int"
                        && ty.non_array_type.generic.is_none()
                        && ty.array_types.is_empty()
                }
                _ => false,
            };
            if reserved {
                return Err(Generator::decl_error(
                    format!(
                        "interface '{}': method '{}' is reserved for internal use",
                        decl.name, method.identifier
                    ),
                    method.identifier_span,
                ));
            }
            // Rust has no overloading: a generated trait item takes its name for every signature.
            let generated = match method.identifier.as_str() {
                // The last four: supertrait `rsbinder::Interface` items, E0034 on `dyn IFoo`.
                "descriptor" | "getDefaultImpl" | "setDefaultImpl" | "dump" | "dump_fd"
                | "as_binder" | "shell_command" => true,
                "getInterfaceVersion" => version.is_some(),
                "getInterfaceHash" => self.hash.is_some(),
                _ => false,
            };
            if generated {
                return Err(Generator::decl_error(
                    format!(
                        "interface '{}': method '{}' collides with an item of the generated \
                         Rust trait",
                        decl.name, method.identifier
                    ),
                    method.identifier_span,
                ));
            }
            // AOSP `AidlInterface::CheckValidPermissionAnnotations`.
            if iface_permission_annotated && is_permission_annotated(&method.annotation_list) {
                return Err(Generator::decl_error(
                    format!(
                        "the interface '{}' uses a permission annotation but the method '{}' \
                         is also annotated; distribute the annotation to each method",
                        decl.name, method.identifier
                    ),
                    method.identifier_span,
                ));
            }
            let mut member = make_fn_member(method, self.get_crate_name(), vintf_owner)?;
            if member.enforce_permission_check.is_none() {
                member.enforce_permission_check = iface_permission_check.clone();
            }
            fn_members.push(member);
        }

        Self::ensure_nested_names(Some(&decl.name), &decl.members)?;
        // Type-namespace items the template and `declare_binder_interface!` put beside nested mods.
        let mut generated_types = vec![
            "transactions".to_owned(),
            format!("Bn{stem}"),
            format!("Bp{stem}"),
            format!("{}Default", decl.name),
            format!("{}DefaultRef", decl.name),
            format!("{}Delegate", decl.name),
        ];
        if self.enabled_async {
            generated_types.push(format!("Bn{stem}Adapter"));
            generated_types.push(format!("{}Async", decl.name));
            generated_types.push(format!("{}AsyncService", decl.name));
        }
        for member in &decl.members {
            let span = match member {
                parser::Declaration::Interface(d) => d.name_span,
                parser::Declaration::Parcelable(d) => d.name_span,
                parser::Declaration::Enum(d) => d.name_span,
                parser::Declaration::Union(d) => d.name_span,
                parser::Declaration::Variable(_) => continue,
            };
            if generated_types.iter().any(|g| g == member.name()) {
                return Err(Generator::decl_error(
                    format!(
                        "interface '{}': nested type '{}' collides with an item of the \
                         generated Rust module",
                        decl.name,
                        member.name()
                    ),
                    span,
                ));
            }
        }
        let nested = &self.declarations(&decl.members, indent + 1)?;

        let namespace = parser::get_descriptor_from_annotation_list(&decl.annotation_list)?
            .unwrap_or_else(|| decl.namespace.to_string(Namespace::AIDL));

        // AIDL allows keyword names; `Bn`/`Bp`-prefixed names are never keywords.
        let escaped_name = crate::escape_rust_keyword(&decl.name).into_owned();

        let function_names = self.trace.then(|| function_names(&fn_members));
        let rendered = render_interface(&InterfaceRender {
            crate_name: self.get_crate_name().to_string(),
            module: escaped_name.clone(),
            name: escaped_name,
            namespace,
            bn_name: format!("Bn{stem}"),
            bp_name: format!("Bp{stem}"),
            const_members,
            fn_members,
            oneway: decl.oneway,
            nested: nested.trim().to_string(),
            enabled_async: self.enabled_async,
            is_vintf,
            // `None` emits no meta transaction code and no cache.
            version,
            hash: self.hash.clone(),
            deprecated: deprecated_attr(decl.deprecated.as_ref()),
            function_names,
        })?;

        Ok(add_indent(indent, rendered.trim()))
    }

    fn decl_parcelable(
        &self,
        arg_decl: &parser::ParcelableDecl,
        indent: usize,
    ) -> Result<String, AidlError> {
        let mut decl = arg_decl.clone();

        // AOSP `GetScopedAnnotation`: nested types inherit it; own annotation needs no decl map.
        let is_vintf = parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::VintfStability,
        ) || parser::is_vintf_scoped(&decl.namespace);

        // A named `rust_type` is representable; Java/NDK/C++ markers describe other backends.
        if !decl.rust_type.is_empty() {
            // An alias must use every parameter, and nothing here knows the shape of `rust_type`.
            if let Some(param) = decl.type_params.first() {
                return Err(Self::decl_error(
                    format!(
                        "parcelable '{}' is generic and names a `rust_type`: a type alias \
                         cannot carry the parameters, so declare it structured",
                        decl.name
                    ),
                    param.name_span,
                ));
            }
            let escaped = crate::escape_rust_keyword(&decl.name);
            let rendered = format!(r#"
pub mod {mod} {{
    #![allow(clippy::all, unused_imports, non_upper_case_globals, non_snake_case, dead_code, deprecated, reason = "rsbinder-aidl generated code")]
    pub type {name} = {rust_type};
}}
"#, mod = escaped, name = escaped, rust_type = decl.rust_type);
            return Ok(add_indent(indent, rendered.trim()));
        }

        if parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::JavaOnlyStableParcelable,
        ) {
            return Err(Self::decl_error(
                format!(
                    "parcelable '{}' is annotated @JavaOnlyStableParcelable and names no \
                     `rust_type`: its definition lives in Java, so no Rust type can be generated",
                    decl.name
                ),
                decl.name_span,
            ));
        }

        for (kind, header) in [
            ("cpp_header", &decl.cpp_header),
            ("ndk_header", &decl.ndk_header),
        ] {
            if !header.is_empty() {
                return Err(Self::decl_error(
                    format!(
                        "parcelable '{}' is unstructured ({kind} \"{header}\"): its definition \
                         lives in C++/NDK, so no Rust type can be generated",
                        decl.name
                    ),
                    decl.name_span,
                ));
            }
        }
        // AOSP `aidl.cpp`: the Rust backend refuses unstructured parcelables.
        if decl.is_unstructured {
            return Err(Self::decl_error(
                format!(
                    "parcelable '{}' is unstructured and names no `rust_type`: its definition \
                     lives outside AIDL, so no Rust type can be generated",
                    decl.name
                ),
                decl.name_span,
            ));
        }

        decl.pre_process();

        let mut constant_members = Vec::new();
        let mut members = Vec::new();
        let mut declarations = Vec::new();

        let owner_name = decl.name.as_str();
        // Not scoped: a nested parcelable does not inherit `@FixedSize`.
        let is_fixed_size =
            parser::has_annotation(&decl.annotation_list, parser::AnnotationType::FixedSize);
        Self::ensure_type_params(&decl.name, &decl.type_params, &decl.members)?;
        let decl_type_params: Vec<String> =
            decl.type_params.iter().map(|p| p.name.clone()).collect();

        // Parse struct variables only.
        let mut field_names = std::collections::HashSet::new();
        let mut constant_names = std::collections::HashSet::new();
        for decl in &decl.members {
            if let Some(var) = decl.is_variable() {
                let generator = var.r#type.to_generator()?;
                // AOSP `AidlStructuredParcelable::CheckValid`: a duplicate is rustc E0124/E0428.
                let names = if var.constant {
                    &mut constant_names
                } else {
                    &mut field_names
                };
                if !names.insert(var.identifier.as_str()) {
                    return Err(Generator::decl_error(
                        format!(
                            "'{}' has a duplicate {} name '{}'",
                            owner_name,
                            if var.constant { "constant" } else { "field" },
                            var.identifier
                        ),
                        generator.type_span(),
                    ));
                }
                // `PARCELABLE_TEMPLATE` adds a `_phantom_<param>` field per type parameter.
                if !var.constant
                    && decl_type_params
                        .iter()
                        .any(|p| var.identifier.strip_prefix("_phantom_") == Some(p.as_str()))
                {
                    return Err(Generator::decl_error(
                        format!(
                            "'{}' field '{}' collides with the generated PhantomData field",
                            owner_name, var.identifier
                        ),
                        generator.type_span(),
                    ));
                }
                Self::ensure_no_type_param_field(
                    &generator,
                    &decl_type_params,
                    owner_name,
                    &var.identifier,
                )?;
                generator.ensure_resolvable()?;
                generator.ensure_sized(&var.identifier)?;
                Self::ensure_declarable(&generator, owner_name, &var.identifier)?;
                if var.constant {
                    Self::ensure_constant_type(&generator, owner_name, &var.identifier)?;
                }
                if !var.constant {
                    if is_fixed_size {
                        Self::ensure_fixed_size_field(
                            &generator,
                            "parcelable",
                            owner_name,
                            &var.identifier,
                        )?;
                    }
                    if is_vintf {
                        Self::ensure_vintf_closure(&generator, "parcelable", owner_name)?;
                    }
                }

                if var.constant {
                    constant_members.push((
                        var.const_identifier(),
                        generator.const_type_decl()?,
                        generator.init_value(
                            var.const_expr.as_ref(),
                            InitParam::builder().with_const(true),
                        )?,
                        deprecated_attr(var.deprecated.as_ref()),
                    ));
                } else {
                    let holder;
                    let init_value = match generator.value_type {
                        ValueType::Holder => {
                            holder = ConstExpr::new(ValueType::Holder);
                            Some(&holder)
                        }
                        _ => var.const_expr.as_ref(),
                    };

                    members.push(ParcelableMember {
                        identifier: var.identifier(),
                        type_decl: generator.type_declaration(true),
                        init: generator.init_value(
                            init_value,
                            InitParam::builder()
                                .with_const(false)
                                .with_vintf(is_vintf)
                                .with_crate_name(self.get_crate_name()),
                        )?,
                        is_holder: matches!(generator.value_type, ValueType::Holder),
                        needs_unexpected_null: generator.is_option_but_not_nullable(),
                        deprecated: deprecated_attr(var.deprecated.as_ref()),
                    })
                }
            } else {
                declarations.push(decl.clone());
            }
        }

        Self::ensure_nested_names(Some(owner_name), &declarations)?;
        let nested = &self.declarations(&declarations, indent + 1)?;
        let namespace = parser::get_descriptor_from_annotation_list(&decl.annotation_list)?
            .unwrap_or_else(|| decl.namespace.to_string(Namespace::AIDL));

        // A Rust-keyword parcelable name needs `r#` in `pub mod` / `pub struct`.
        let escaped_name = crate::escape_rust_keyword(&decl.name).into_owned();

        let rendered = render_parcelable(&ParcelableRender {
            crate_name: self.get_crate_name().to_string(),
            module: escaped_name.clone(),
            name: escaped_name,
            derive: parser::rust_derive_list(&decl.annotation_list),
            namespace,
            members,
            const_members: constant_members,
            nested: nested.trim().to_string(),
            is_vintf,
            deprecated: deprecated_attr(decl.deprecated.as_ref()),
            type_params: decl_type_params,
        })?;

        Ok(add_indent(indent, rendered.trim()))
    }

    /// Names the parcelable template spells unqualified; a same-named type parameter shadows them.
    const BARE_TEMPLATE_NAMES: &'static [&'static str] = &[
        "String", "Vec", "Option", "Box", "Default", "core", "std", "bool", "i8", "u8", "i16",
        "u16", "i32", "u32", "i64", "u64", "f32", "f64", "usize", "isize", "str",
    ];

    /// Parameter names are spelled bare (see `BARE_TEMPLATE_NAMES`); nesting is refused as in AOSP.
    fn ensure_type_params(
        owner: &str,
        type_params: &[parser::TypeParam],
        members: &[parser::Declaration],
    ) -> Result<(), AidlError> {
        if type_params.is_empty() {
            return Ok(());
        }
        for param in type_params {
            let name = param.name.as_str();
            let shadows = if crate::escape_rust_keyword(name) != name {
                Some("a Rust keyword")
            } else if Self::BARE_TEMPLATE_NAMES.contains(&name) {
                Some("a name the generated Rust spells unqualified")
            } else if name == crate::type_generator::crate_name() {
                Some("the runtime crate's path")
            } else if name == owner {
                Some("the declaration it belongs to")
            } else {
                None
            };
            if let Some(what) = shadows {
                return Err(Self::decl_error(
                    format!("type parameter '{name}' of '{owner}' shadows {what}"),
                    param.name_span,
                ));
            }
        }
        if let Some(nested) = members.iter().find(|m| m.is_variable().is_none()) {
            return Err(Self::decl_error(
                format!(
                    "generic types can't have nested types: '{owner}' declares '{}'",
                    nested.name()
                ),
                type_params[0].name_span,
            ));
        }
        Ok(())
    }

    /// Refuses `Foo<T> { T value; }`: a field typed by an own type parameter has no wire form.
    fn ensure_no_type_param_field(
        generator: &crate::type_generator::TypeGenerator,
        type_params: &[String],
        owner: &str,
        field: &str,
    ) -> Result<(), AidlError> {
        if type_params.is_empty() {
            return Ok(());
        }
        for name in generator.referenced_user_types() {
            if type_params.iter().any(|param| param == name) {
                return Err(Self::decl_error(
                    format!(
                        "field '{field}' of '{owner}' has the type parameter '{name}' as its \
                         type: a type parameter is not written to the parcel, so a field \
                         cannot have its type"
                    ),
                    generator.type_span(),
                ));
            }
        }
        Ok(())
    }

    fn decl_enum(&self, decl: &parser::EnumDecl, indent: usize) -> Result<String, AidlError> {
        if parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::JavaOnlyStableParcelable,
        ) {
            return Err(Self::decl_error(
                format!(
                    "enum '{}' is annotated @JavaOnlyStableParcelable: its definition lives \
                     in Java, so no Rust type can be generated",
                    decl.name
                ),
                decl.name_span,
            ));
        }

        let generator = parser::get_backing_type(&decl.annotation_list, decl.name_span)?;

        let mut members = Vec::new();

        let lookup_decl = parser::LookupDecl {
            decl: parser::Declaration::Enum(decl.clone()),
            ns: decl.namespace.clone(),
            name: Namespace::new(&decl.namespace.to_string(Namespace::AIDL), Namespace::AIDL),
        };

        let mut enumerator_names = std::collections::HashSet::new();
        for enumerator in &decl.enumerator_list {
            // Not an AOSP check: two same-named constants in `declare_binder_enum!` do not compile.
            if !enumerator_names.insert(enumerator.identifier.as_str()) {
                return Err(Self::decl_error(
                    format!(
                        "enum '{}' has a duplicate enumerator '{}'",
                        decl.name, enumerator.identifier
                    ),
                    decl.name_span,
                ));
            }
            // `declare_binder_enum!` defines `fn get`/`fn enum_values` in the same impl: E0201.
            if matches!(enumerator.identifier.as_str(), "get" | "enum_values") {
                return Err(Self::decl_error(
                    format!(
                        "enum '{}': enumerator '{}' collides with an associated item of the \
                         generated Rust type; rename it",
                        decl.name, enumerator.identifier
                    ),
                    decl.name_span,
                ));
            }
            let diag = |detail: String| {
                parser::make_invalid_operation_error(
                    format!(
                        "enum '{}' member '{}' has an invalid discriminant: {detail}",
                        decl.name, enumerator.identifier
                    ),
                    decl.name_span,
                )
            };
            let calculated = parser::enum_member_value(&lookup_decl, &enumerator.identifier)
                .map_err(|e| diag(e.message))?;
            // Integral only (bool too, AOSP `AreCompatibleOperandTypes`); `to_i64` takes float.
            let value = match &calculated.value {
                ValueType::Byte(_)
                | ValueType::Int32(_)
                | ValueType::Int64(_)
                | ValueType::Bool(_)
                | ValueType::Reference { .. } => {
                    calculated.to_i64().map_err(|e| diag(e.message))?
                }
                other => {
                    return Err(diag(format!(
                        "non-integral value ({})",
                        other.to_value_string()
                    )))
                }
            };
            // As AOSP: reject out-of-range here, not in the generated crate.
            let (min, max, backing) = match generator.value_type {
                ValueType::Byte(_) => (i8::MIN as i64, i8::MAX as i64, "byte"),
                ValueType::Int32(_) => (i32::MIN as i64, i32::MAX as i64, "int"),
                _ => (i64::MIN, i64::MAX, "long"),
            };
            if value < min || value > max {
                return Err(diag(format!(
                    "{value} does not fit the '{backing}' backing type ({min}..={max})"
                )));
            }
            members.push((
                enumerator.identifier.to_owned(),
                value,
                deprecated_attr(enumerator.deprecated.as_ref()),
            ));
        }

        // The template `r#`-escapes the enum name but not the module name.
        let rendered = render_enum(&EnumRender {
            crate_name: self.get_crate_name().to_string(),
            module: crate::escape_rust_keyword(&decl.name).into_owned(),
            name: decl.name.clone(),
            backing_type: generator
                .direction(&Direction::None)?
                .type_declaration(true),
            members,
            deprecated: deprecated_attr(decl.deprecated.as_ref()),
        })?;

        Ok(add_indent(indent, rendered.trim()))
    }

    fn decl_union(&self, decl: &parser::UnionDecl, indent: usize) -> Result<String, AidlError> {
        if parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::JavaOnlyStableParcelable,
        ) {
            return Err(Self::decl_error(
                format!(
                    "union '{}' is annotated @JavaOnlyStableParcelable: its definition lives \
                     in Java, so no Rust type can be generated",
                    decl.name
                ),
                decl.name_span,
            ));
        }

        // AOSP `GetScopedAnnotation`: nested types inherit it; own annotation needs no decl map.
        let is_vintf = parser::has_annotation(
            &decl.annotation_list,
            parser::AnnotationType::VintfStability,
        ) || parser::is_vintf_scoped(&decl.namespace);

        // Not scoped: a nested union does not inherit `@FixedSize`.
        let is_fixed_size =
            parser::has_annotation(&decl.annotation_list, parser::AnnotationType::FixedSize);

        // A generic union has no Rust form (E0392 without a phantom variant); AOSP's fails too.
        if let Some(param) = decl.type_params.first() {
            return Err(Self::decl_error(
                format!(
                    "union '{}' is generic: a union cannot take type parameters in the Rust \
                     backend",
                    decl.name
                ),
                param.name_span,
            ));
        }

        let mut constant_members = Vec::new();
        let mut members = Vec::new();
        let mut declarations = Vec::new();
        let mut constant_names = std::collections::HashSet::new();

        for member in &decl.members {
            if let parser::Declaration::Variable(var) = member {
                let generator = var.r#type.to_generator()?;
                generator.ensure_resolvable()?;
                generator.ensure_sized(&var.identifier)?;
                Self::ensure_declarable(&generator, &decl.name, &var.identifier)?;
                if var.constant {
                    // Fields go through `seen_variants`; two same-named `pub const` are E0428.
                    if !constant_names.insert(var.identifier.as_str()) {
                        return Err(Self::decl_error(
                            format!(
                                "union '{}' has a duplicate constant name '{}'",
                                decl.name, var.identifier
                            ),
                            generator.type_span(),
                        ));
                    }
                    // The implicit `Tag` is a tuple struct, so its constructor shares this name.
                    if var.identifier == "Tag" {
                        return Err(Self::decl_error(
                            format!(
                                "union '{}': a constant cannot be named 'Tag', which Rust \
                                 reserves for the implicit union tag type; rename it",
                                decl.name
                            ),
                            generator.type_span(),
                        ));
                    }
                    Self::ensure_constant_type(&generator, &decl.name, &var.identifier)?;
                }
                if !var.constant {
                    // AOSP `AidlUnionDecl::CheckValid`: no `ParcelableHolder` field (b/170807936).
                    if generator.is_parcelable_holder() {
                        return Err(Self::decl_error(
                            format!(
                                "union '{}' cannot have a member of ParcelableHolder '{}'",
                                decl.name, var.identifier
                            ),
                            generator.type_span(),
                        ));
                    }
                    if is_fixed_size {
                        Self::ensure_fixed_size_field(
                            &generator,
                            "union",
                            &decl.name,
                            &var.identifier,
                        )?;
                    }
                    if is_vintf {
                        Self::ensure_vintf_closure(&generator, "union", &decl.name)?;
                    }
                }
                if var.constant {
                    constant_members.push((
                        var.const_identifier(),
                        generator.const_type_decl()?,
                        generator.init_value(
                            var.const_expr.as_ref(),
                            InitParam::builder().with_const(true),
                        )?,
                        deprecated_attr(var.deprecated.as_ref()),
                    ));
                } else {
                    // `Default` uses members[0] (as AOSP), so only its default expr is emitted.
                    let default_expr = if !members.is_empty() {
                        String::new()
                    } else if var.const_expr.is_some() {
                        generator.init_value(
                            var.const_expr.as_ref(),
                            InitParam::builder()
                                .with_const(false)
                                .with_vintf(is_vintf)
                                .with_crate_name(self.get_crate_name()),
                        )?
                    } else {
                        generator.default_value()
                    };
                    members.push((
                        var.union_identifier(),
                        generator.type_declaration(true),
                        var.identifier(),
                        default_expr,
                        // needs_unexpected_null: see `is_option_but_not_nullable`.
                        generator.is_option_but_not_nullable(),
                        deprecated_attr(var.deprecated.as_ref()),
                    ));
                }
            } else {
                declarations.push(member.clone());
            }
        }

        // AOSP `AidlUnionDecl::CheckValid`: consts don't count; an empty enum has no `Default`.
        if members.is_empty() {
            return Err(Self::decl_error(
                format!("the union '{}' has no fields", decl.name),
                decl.name_span,
            ));
        }
        // AOSP `UnionTagGenerater` backs this `Tag` with `byte`; enum `CheckValid` bounds it.
        if is_fixed_size && members.len() > i8::MAX as usize + 1 {
            return Err(Self::decl_error(
                format!(
                    "@FixedSize union '{}' has {} fields; its byte-backed 'Tag' holds at most 128",
                    decl.name,
                    members.len()
                ),
                decl.name_span,
            ));
        }

        let mut seen_variants: std::collections::HashMap<&str, &str> =
            std::collections::HashMap::new();
        for (variant, _, field, _, _, _) in &members {
            // AOSP CheckValidForGetterNames (aidl_language.cpp:1418-1428); parser drops `self`/`_`.
            if let Some(previous) = seen_variants.insert(variant, field) {
                return Err(Self::decl_error(
                    format!(
                        "union '{}': fields '{previous}' and '{field}' both map to the Rust \
                         variant '{variant}' after capitalizing the first letter; rename one \
                         of them",
                        decl.name
                    ),
                    decl.name_span,
                ));
            }
            // `declare_binder_enum!` puts `fn get`/`fn enum_values` in the `Tag` impl: E0201.
            if matches!(field.as_str(), "get" | "enum_values") {
                return Err(Self::decl_error(
                    format!(
                        "union '{}': field '{field}' collides with an associated item of the \
                         implicit 'Tag'; rename it",
                        decl.name
                    ),
                    decl.name_span,
                ));
            }
        }

        // AOSP UnionTagGenerater injects a nested `Tag`; CheckValidWithMembers rejects clashes.
        if decl.name == "Tag" {
            return Err(Self::decl_error(
                "nested type 'Tag' has the same name as its parent (every union declares an \
                 implicit 'Tag')",
                decl.name_span,
            ));
        }
        if let Some(clash) = declarations.iter().find(|d| d.name() == "Tag") {
            let span = match clash {
                parser::Declaration::Interface(d) => d.name_span,
                parser::Declaration::Parcelable(d) => d.name_span,
                parser::Declaration::Enum(d) => d.name_span,
                parser::Declaration::Union(d) => d.name_span,
                parser::Declaration::Variable(_) => decl.name_span,
            };
            return Err(Self::decl_error(
                format!(
                    "union '{}' has a duplicate nested type 'Tag' (the implicit union tag)",
                    decl.name
                ),
                span,
            ));
        }
        Self::ensure_nested_names(Some(&decl.name), &declarations)?;
        let nested = &self.declarations(&declarations, indent + 1)?;
        let namespace = parser::get_descriptor_from_annotation_list(&decl.annotation_list)?
            .unwrap_or_else(|| decl.namespace.to_string(Namespace::AIDL));

        let mut context = self.new_context();

        // The template `r#`-escapes the union name but not the module name.
        context.insert("mod", &crate::escape_rust_keyword(&decl.name));
        context.insert("union_name", &decl.name);
        context.insert("derive", &parser::rust_derive_list(&decl.annotation_list));
        context.insert("namespace", &namespace);
        context.insert("members", &members);
        // AOSP parser.cpp `UnionTagGenerater`: `@FixedSize` union tag is `@Backing(type="byte")`.
        context.insert("tag_backing", if is_fixed_size { "i8" } else { "i32" });
        context.insert("const_members", &constant_members);
        context.insert("nested", &nested.trim());
        context.insert("is_vintf", &is_vintf);
        context.insert("deprecated", &deprecated_attr(decl.deprecated.as_ref()));

        let rendered = template()
            .render("union", &context)
            .map_err(|e| AidlError::Template {
                message: "failed to render the union template".to_string(),
                source: Box::new(e),
            })?;

        Ok(add_indent(indent, rendered.trim()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::SemanticError;

    // NegativeTransactionCode — unreachable via AIDL grammar, verified by direct construction
    #[test]
    fn test_negative_transaction_code() {
        let source = "interface ITest { void m() = -1; }";
        let _guard = crate::parser::SourceGuard::new("test.aidl", source);

        let decl = parser::InterfaceDecl {
            name: "ITest".into(),
            method_list: vec![parser::MethodDecl {
                identifier: "m".into(),
                intvalue: Some(-1),
                ..Default::default()
            }],
            ..Default::default()
        };

        let gen = Generator::new(false, false);
        let result = gen.decl_interface(&decl, 0);
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            AidlError::Semantic(se) => match *se {
                SemanticError::NegativeTransactionCode {
                    ref interface,
                    ref method,
                    code,
                    ..
                } => {
                    assert_eq!(interface, "ITest");
                    assert_eq!(method, "m");
                    assert_eq!(code, -1);
                }
                other => panic!("Expected NegativeTransactionCode, got: {other:?}"),
            },
            other => panic!("Expected Semantic error, got: {other:?}"),
        }
    }

    #[test]
    fn binder_impl_forwards_version_and_hash() {
        let source = "package t; interface IFoo { void m(); }";
        for (enabled_async, service) in [(false, "&*self.0"), (true, "self.0.as_sync()")] {
            let call = service.trim_start_matches("&*").to_owned() + ".r#";
            let ctx = crate::SourceContext::new("t.aidl", source);
            let doc = crate::parse_document(&ctx).expect("parse");
            let out = Generator::new(enabled_async, false)
                .with_version_meta(Some(3), Some("h".into()))
                .document(&doc)
                .expect("generate")
                .1;
            let start = out
                .find("impl IFoo for rsbinder::Binder<BnFoo>")
                .expect("Binder impl");
            let block = &out[start..start + out[start..].find("\n    }\n").expect("impl end")];
            // Plan 17 D-16: clamped to VERSION, and HASH when the service's version is above it.
            assert!(
                block.contains(&format!(
                    "{call}getInterfaceVersion().map(|_aidl_v| _aidl_v.min(VERSION))"
                )),
                "{block}"
            );
            assert!(
                block.contains(&format!("let _aidl_service = {service};")),
                "{block}"
            );
            assert!(
                block.contains("Ok(_aidl_v) if _aidl_v > VERSION => ::core::result::Result::Ok(::std::string::String::from(HASH))"),
                "{block}"
            );
            assert!(
                block.contains("_ => _aidl_service.r#getInterfaceHash(),"),
                "{block}"
            );
            // `on_transact` answers the same way as the in-process impl.
            assert!(
                out.contains(
                    "let _aidl_return = _service.r#getInterfaceVersion().map(|_aidl_v| _aidl_v.min(VERSION));"
                ),
                "{out}"
            );
        }
    }

    #[test]
    fn generated_trait_item_names_are_rejected_for_any_signature() {
        let generate = |source: &str, version: Option<i32>, hash: Option<String>| {
            let ctx = crate::SourceContext::new("t.aidl", source);
            let doc = crate::parse_document(&ctx).expect("parse");
            Generator::new(false, false)
                .with_version_meta(version, hash)
                .document(&doc)
        };
        for source in [
            "package t; interface IFoo { String descriptor(); }",
            "package t; interface IFoo { void getDefaultImpl(int x); }",
            "package t; interface IFoo { void setDefaultImpl(); }",
            "package t; interface IFoo { void dump(); }",
            "package t; interface IFoo { void dump_fd(); }",
            "package t; interface IFoo { void as_binder(int x); }",
            "package t; interface IFoo { int shell_command(); }",
        ] {
            assert!(generate(source, None, None).is_err(), "{source}");
        }
        // AIDL's own spelling is emitted as `r#shellCommand`, another name than the trait item.
        let aosp_spelling = "package t; interface IFoo { int shellCommand(); }";
        assert!(generate(aosp_spelling, None, None).is_ok());
        let version = "package t; interface IFoo { int getInterfaceVersion(int x); }";
        let hash = "package t; interface IFoo { String getInterfaceHash(int x); }";
        assert!(generate(version, Some(1), None).is_err());
        assert!(generate(hash, None, Some("h".into())).is_err());
        // Without the meta method there is no generated item to collide with (AOSP signature rule).
        assert!(generate(version, None, None).is_ok());
        assert!(generate(hash, None, None).is_ok());
    }

    /// AOSP `AidlInterface::Version`: `@VersionSupport` versions the interface without `--version`.
    #[test]
    fn version_support_annotation_emits_version_meta() {
        let generate = |source: &str, version: Option<i32>| {
            let ctx = crate::SourceContext::new("t.aidl", source);
            let doc = crate::parse_document(&ctx).expect("parse");
            Generator::new(false, false)
                .with_version_meta(version, None)
                .document(&doc)
                .map(|(_, rust)| rust)
        };
        let annotated = "package t; @VersionSupport(version = 3) interface IFoo { void m(); }";
        for cli in [None, Some(3)] {
            let out = generate(annotated, cli).expect("generate");
            assert!(out.contains("pub const VERSION: i32 = 3;"), "{out}");
            assert!(out.contains("fn r#getInterfaceVersion(&self)"), "{out}");
        }
        // AOSP `VersionSpecificCheckValid`.
        assert!(generate(annotated, Some(1)).is_err());
        // The `{"version", kIntType, required}` schema.
        for source in [
            "package t; @VersionSupport interface IFoo {}",
            "package t; @VersionSupport(ver = 1) interface IFoo {}",
            "package t; @VersionSupport(version = \"1\") interface IFoo {}",
        ] {
            assert!(generate(source, None).is_err(), "{source}");
        }
        // AOSP emits the meta method whenever the annotation has a value, zero included.
        let zero = "package t; @VersionSupport(version = 0) interface IFoo { void m(); }";
        let out = generate(zero, None).expect("generate");
        assert!(out.contains("pub const VERSION: i32 = 0;"), "{out}");
        assert!(out.contains("fn r#getInterfaceVersion(&self)"), "{out}");
    }
}
