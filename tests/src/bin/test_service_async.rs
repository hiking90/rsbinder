/*
 * Copyright (C) 2022, The Android Open Source Project
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
#![allow(hidden_glob_reexports)]

use env_logger::Env;
pub use rsbinder::*;

include!(concat!(env!("OUT_DIR"), "/test_aidl.rs"));

/// Test Rust service for the AIDL compiler.
pub use android::aidl::fixedsizearray::FixedSizeArrayExample::{
    IRepeatFixedSizeArray, IntParcelable::IntParcelable,
};

use android::aidl::tests::nested::{INestedService, ParcelableWithNested};
use android::aidl::tests::vintf::VintfExtendableParcelable::VintfExtendableParcelable;
use android::aidl::tests::ITestService::{self, BnTestService, BpTestService, Empty::Empty};
use android::aidl::tests::SimpleParcelable::SimpleParcelable;
use android::aidl::tests::{
    extension::ExtendableParcelable::ExtendableParcelable, extension::MyExt::MyExt,
    BackendType::BackendType, ByteEnum::ByteEnum, CircularParcelable::CircularParcelable,
    ConstantExpressionEnum::ConstantExpressionEnum, ICircular, INamedCallback, INewName, IOldName,
    IntEnum::IntEnum, LongEnum::LongEnum, RecursiveList::RecursiveList, StructuredParcelable,
    Union,
};
use android::aidl::versioned::tests::{
    BazUnion::BazUnion, Foo::Foo, IFooInterface, IFooInterface::BnFooInterface,
    IFooInterface::BpFooInterface,
};

// V1 (frozen) IFooInterface — see plans/5-aosp-test-porting.md §4 and the sync
// `test_service.rs` counterpart.
mod foo_v1_gen {
    include!(concat!(env!("OUT_DIR"), "/foo_v1.rs"));
}
use foo_v1_gen::android::aidl::versioned::tests::{
    BazUnion::BazUnion as BazUnionV1, Foo::Foo as FooV1, IFooInterface::BnFooInterface as BnFooV1,
    IFooInterface::IFooInterfaceAsyncService as IFooInterfaceV1Async,
};

pub const FOO_V1_SERVICE_NAME: &str = "android.aidl.versioned.tests.IFooInterface-v1";

// V1 (frozen) ITrunkStableTest — async SERVICE side. See §5 and the sync
// `test_service.rs` counterpart.
mod trunk_v1_gen {
    include!(concat!(env!("OUT_DIR"), "/trunk_v1.rs"));
}
use trunk_v1_gen::android::aidl::test::trunk::ITrunkStableTest::{
    BnTrunkStableTest as BnTrunkV1, IMyCallback as TrunkCb,
    ITrunkStableTestAsyncService as ITrunkStableTestV1Async, MyEnum::MyEnum as TMyEnum,
    MyParcelable::MyParcelable as TMyParcelable, MyUnion::MyUnion as TMyUnion,
};

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

fn dup_fd(fd: &ParcelFileDescriptor) -> ParcelFileDescriptor {
    ParcelFileDescriptor::new(fd.as_ref().try_clone().unwrap())
}

struct NamedCallback(String);

impl Interface for NamedCallback {}

#[async_trait]
impl INamedCallback::INamedCallbackAsyncService for NamedCallback {
    async fn GetName(&self) -> rsbinder::BinderResult<String> {
        Ok(self.0.clone())
    }
}

// Sync impl exists alongside the async one so the binder extension below can
// be wrapped with the non-async `new_binder` (set_extension is a non-async
// IBinder trait method).
impl INamedCallback::INamedCallback for NamedCallback {
    fn GetName(&self) -> rsbinder::BinderResult<String> {
        Ok(self.0.clone())
    }
}

struct OldName;

impl Interface for OldName {}

#[async_trait]
impl IOldName::IOldNameAsyncService for OldName {
    async fn RealName(&self) -> rsbinder::BinderResult<String> {
        Ok("OldName".into())
    }
}

#[derive(Debug, Default)]
struct NewName;

impl Interface for NewName {}

#[async_trait]
impl INewName::INewNameAsyncService for NewName {
    async fn RealName(&self) -> rsbinder::BinderResult<String> {
        Ok("NewName".into())
    }
}

#[derive(Debug, Default)]
struct Circular;

impl Interface for Circular {}

#[async_trait]
impl ICircular::ICircularAsyncService for Circular {
    async fn GetTestService(
        &self,
    ) -> rsbinder::BinderResult<Option<rsbinder::Strong<dyn ITestService::ITestService>>> {
        Ok(None)
    }
}

#[derive(Default)]
struct TestService {
    service_map: Mutex<HashMap<String, rsbinder::Strong<dyn INamedCallback::INamedCallback>>>,
}

impl Interface for TestService {
    fn dump(&self, writer: &mut dyn std::io::Write, args: &[String]) -> Result<()> {
        for arg in args {
            writeln!(writer, "{arg}").unwrap();
        }
        Ok(())
    }
}

// Macros are expanded in the wrong order, so async_trait does not apply to
// functions defined by declarative macros.

type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

macro_rules! impl_repeat {
    ($repeat_name:ident, $type:ty) => {
        fn $repeat_name<'a, 'b>(
            &'a self,
            token: $type,
        ) -> BoxFuture<'b, rsbinder::BinderResult<$type>>
        where
            'a: 'b,
            Self: 'b,
        {
            Box::pin(async move { Ok(token) })
        }
    };
}

macro_rules! impl_reverse {
    ($reverse_name:ident, $type:ty) => {
        fn $reverse_name<'a, 'b, 'c, 'd>(
            &'a self,
            input: &'b [$type],
            repeated: &'c mut Vec<$type>,
        ) -> BoxFuture<'d, rsbinder::BinderResult<Vec<$type>>>
        where
            'a: 'd,
            'b: 'd,
            'c: 'd,
            Self: 'd,
        {
            Box::pin(async move {
                repeated.clear();
                repeated.extend_from_slice(input);
                Ok(input.iter().rev().cloned().collect())
            })
        }
    };
}

macro_rules! impl_repeat_reverse {
    ($repeat_name:ident, $reverse_name:ident, $type:ty) => {
        impl_repeat! {$repeat_name, $type}
        impl_reverse! {$reverse_name, $type}
    };
}

macro_rules! impl_repeat_nullable {
    ($repeat_nullable_name:ident, $type:ty) => {
        fn $repeat_nullable_name<'a, 'b, 'c>(
            &'a self,
            input: Option<&'b [$type]>,
        ) -> BoxFuture<'c, rsbinder::BinderResult<Option<Vec<$type>>>>
        where
            'a: 'c,
            'b: 'c,
            Self: 'c,
        {
            Box::pin(async move { Ok(input.map(<[$type]>::to_vec)) })
        }
    };
}

#[async_trait]
impl ITestService::ITestServiceAsyncService for TestService {
    impl_repeat! {RepeatByte, i8}
    impl_reverse! {ReverseByte, u8}

    async fn UnimplementedMethod(&self, _: i32) -> rsbinder::BinderResult<i32> {
        // Pretend this method hasn't been implemented
        Err(rsbinder::StatusCode::UnknownTransaction.into())
    }

    async fn TestOneway(&self) -> rsbinder::BinderResult<()> {
        Err(rsbinder::StatusCode::Unknown.into())
    }

    async fn Deprecated(&self) -> rsbinder::BinderResult<()> {
        Ok(())
    }

    impl_repeat_reverse! {RepeatBoolean, ReverseBoolean, bool}
    impl_repeat_reverse! {RepeatChar, ReverseChar, u16}
    impl_repeat_reverse! {RepeatInt, ReverseInt, i32}
    impl_repeat_reverse! {RepeatLong, ReverseLong, i64}
    impl_repeat_reverse! {RepeatFloat, ReverseFloat, f32}
    impl_repeat_reverse! {RepeatDouble, ReverseDouble, f64}
    impl_repeat_reverse! {RepeatByteEnum, ReverseByteEnum, ByteEnum}
    impl_repeat_reverse! {RepeatIntEnum, ReverseIntEnum, IntEnum}
    impl_repeat_reverse! {RepeatLongEnum, ReverseLongEnum, LongEnum}
    impl_reverse! {ReverseString, String}
    impl_reverse! {ReverseStringList, String}
    impl_reverse! {ReverseUtf8CppString, String}

    async fn RepeatString(&self, input: &str) -> rsbinder::BinderResult<String> {
        Ok(input.into())
    }

    async fn RepeatUtf8CppString(&self, input: &str) -> rsbinder::BinderResult<String> {
        Ok(input.into())
    }

    async fn GetOtherTestService(
        &self,
        name: &str,
    ) -> rsbinder::BinderResult<rsbinder::Strong<dyn INamedCallback::INamedCallback>> {
        let mut service_map = self.service_map.lock().unwrap();
        let other_service = service_map.entry(name.into()).or_insert_with(|| {
            let named_callback = NamedCallback(name.into());
            INamedCallback::BnNamedCallback::new_async_binder(named_callback, rt())
        });
        Ok(other_service.to_owned())
    }

    async fn SetOtherTestService(
        &self,
        name: &str,
        service: &rsbinder::Strong<dyn INamedCallback::INamedCallback>,
    ) -> rsbinder::BinderResult<bool> {
        let mut service_map = self.service_map.lock().unwrap();
        if let Some(existing_service) = service_map.get(name) {
            if existing_service == service {
                return Ok(true);
            }
        }
        service_map.insert(name.into(), service.clone());
        Ok(false)
    }

    async fn VerifyName(
        &self,
        service: &rsbinder::Strong<dyn INamedCallback::INamedCallback>,
        name: &str,
    ) -> rsbinder::BinderResult<bool> {
        service
            .clone()
            .into_async::<Tokio>()
            .GetName()
            .await
            .map(|found_name| found_name == name)
    }

    async fn GetInterfaceArray(
        &self,
        names: &[String],
    ) -> rsbinder::BinderResult<Vec<rsbinder::Strong<dyn INamedCallback::INamedCallback>>> {
        let mut res = Vec::new();
        for name in names {
            res.push(self.GetOtherTestService(name).await?);
        }
        Ok(res)
    }

    async fn VerifyNamesWithInterfaceArray(
        &self,
        services: &[rsbinder::Strong<dyn INamedCallback::INamedCallback>],
        names: &[String],
    ) -> rsbinder::BinderResult<bool> {
        if services.len() == names.len() {
            for (s, n) in services.iter().zip(names) {
                if !self.VerifyName(s, n).await? {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn GetNullableInterfaceArray(
        &self,
        names: Option<&[Option<String>]>,
    ) -> rsbinder::BinderResult<
        Option<Vec<Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>>>,
    > {
        if let Some(names) = names {
            let mut services = vec![];
            for name in names {
                if let Some(name) = name {
                    services.push(Some(self.GetOtherTestService(name).await?));
                } else {
                    services.push(None);
                }
            }
            Ok(Some(services))
        } else {
            Ok(None)
        }
    }

    async fn VerifyNamesWithNullableInterfaceArray(
        &self,
        services: Option<&[Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>]>,
        names: Option<&[Option<String>]>,
    ) -> rsbinder::BinderResult<bool> {
        if let (Some(services), Some(names)) = (services, names) {
            for (s, n) in services.iter().zip(names) {
                if let (Some(s), Some(n)) = (s, n) {
                    if !self.VerifyName(s, n).await? {
                        return Ok(false);
                    }
                } else if s.is_some() || n.is_some() {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            Ok(services.is_none() && names.is_none())
        }
    }

    async fn GetInterfaceList(
        &self,
        names: Option<&[Option<String>]>,
    ) -> rsbinder::BinderResult<
        Option<Vec<Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>>>,
    > {
        self.GetNullableInterfaceArray(names).await
    }

    async fn VerifyNamesWithInterfaceList(
        &self,
        services: Option<&[Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>]>,
        names: Option<&[Option<String>]>,
    ) -> rsbinder::BinderResult<bool> {
        self.VerifyNamesWithNullableInterfaceArray(services, names)
            .await
    }

    async fn RepeatParcelFileDescriptor(
        &self,
        read: &ParcelFileDescriptor,
    ) -> rsbinder::BinderResult<ParcelFileDescriptor> {
        Ok(dup_fd(read))
    }

    async fn ReverseParcelFileDescriptorArray(
        &self,
        input: &[ParcelFileDescriptor],
        repeated: &mut Vec<Option<ParcelFileDescriptor>>,
    ) -> rsbinder::BinderResult<Vec<ParcelFileDescriptor>> {
        repeated.clear();
        repeated.extend(input.iter().map(dup_fd).map(Some));
        Ok(input.iter().rev().map(dup_fd).collect())
    }

    async fn ThrowServiceException(&self, code: i32) -> rsbinder::BinderResult<()> {
        Err(rsbinder::Status::new_service_specific_error(code, None))
    }

    impl_repeat_nullable! {RepeatNullableIntArray, i32}
    impl_repeat_nullable! {RepeatNullableByteEnumArray, ByteEnum}
    impl_repeat_nullable! {RepeatNullableIntEnumArray, IntEnum}
    impl_repeat_nullable! {RepeatNullableLongEnumArray, LongEnum}
    impl_repeat_nullable! {RepeatNullableStringList, Option<String>}

    async fn RepeatNullableString(
        &self,
        input: Option<&str>,
    ) -> rsbinder::BinderResult<Option<String>> {
        Ok(input.map(String::from))
    }

    async fn RepeatNullableUtf8CppString(
        &self,
        input: Option<&str>,
    ) -> rsbinder::BinderResult<Option<String>> {
        Ok(input.map(String::from))
    }

    async fn RepeatNullableParcelable(
        &self,
        input: Option<&Empty>,
    ) -> rsbinder::BinderResult<Option<Empty>> {
        Ok(input.cloned())
    }

    impl_repeat_nullable! {RepeatNullableParcelableArray, Option<Empty>}
    impl_repeat_nullable! {RepeatNullableParcelableList, Option<Empty>}

    async fn TakesAnIBinder(&self, _: &SIBinder) -> rsbinder::BinderResult<()> {
        Ok(())
    }

    async fn TakesANullableIBinder(&self, _: Option<&SIBinder>) -> rsbinder::BinderResult<()> {
        Ok(())
    }

    async fn TakesAnIBinderList(&self, _: &[SIBinder]) -> rsbinder::BinderResult<()> {
        Ok(())
    }

    async fn TakesANullableIBinderList(
        &self,
        _: Option<&[Option<SIBinder>]>,
    ) -> rsbinder::BinderResult<()> {
        Ok(())
    }

    async fn ReverseNullableUtf8CppString(
        &self,
        input: Option<&[Option<String>]>,
        repeated: &mut Option<Vec<Option<String>>>,
    ) -> rsbinder::BinderResult<Option<Vec<Option<String>>>> {
        if let Some(input) = input {
            *repeated = Some(input.to_vec());
            Ok(Some(input.iter().rev().cloned().collect()))
        } else {
            // We don't touch `repeated` here, since
            // the C++ test service doesn't either
            Ok(None)
        }
    }

    async fn ReverseUtf8CppStringList(
        &self,
        input: Option<&[Option<String>]>,
        repeated: &mut Option<Vec<Option<String>>>,
    ) -> rsbinder::BinderResult<Option<Vec<Option<String>>>> {
        self.ReverseNullableUtf8CppString(input, repeated).await
    }

    async fn GetCallback(
        &self,
        return_null: bool,
    ) -> rsbinder::BinderResult<Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>> {
        if return_null {
            Ok(None)
        } else {
            self.GetOtherTestService("ABT: always be testing")
                .await
                .map(Some)
        }
    }

    async fn FillOutStructuredParcelable(
        &self,
        parcelable: &mut StructuredParcelable::StructuredParcelable,
    ) -> rsbinder::BinderResult<()> {
        parcelable.shouldBeJerry = "Jerry".into();
        parcelable.shouldContainThreeFs = vec![parcelable.f, parcelable.f, parcelable.f];
        parcelable.shouldBeByteBar = ByteEnum::BAR;
        parcelable.shouldBeIntBar = IntEnum::BAR;
        parcelable.shouldBeLongBar = LongEnum::BAR;
        parcelable.shouldContainTwoByteFoos = vec![ByteEnum::FOO, ByteEnum::FOO];
        parcelable.shouldContainTwoIntFoos = vec![IntEnum::FOO, IntEnum::FOO];
        parcelable.shouldContainTwoLongFoos = vec![LongEnum::FOO, LongEnum::FOO];

        parcelable.const_exprs_1 = ConstantExpressionEnum::decInt32_1;
        parcelable.const_exprs_2 = ConstantExpressionEnum::decInt32_2;
        parcelable.const_exprs_3 = ConstantExpressionEnum::decInt64_1;
        parcelable.const_exprs_4 = ConstantExpressionEnum::decInt64_2;
        parcelable.const_exprs_5 = ConstantExpressionEnum::decInt64_3;
        parcelable.const_exprs_6 = ConstantExpressionEnum::decInt64_4;
        parcelable.const_exprs_7 = ConstantExpressionEnum::hexInt32_1;
        parcelable.const_exprs_8 = ConstantExpressionEnum::hexInt32_2;
        parcelable.const_exprs_9 = ConstantExpressionEnum::hexInt32_3;
        parcelable.const_exprs_10 = ConstantExpressionEnum::hexInt64_1;

        parcelable.shouldSetBit0AndBit2 = StructuredParcelable::BIT0 | StructuredParcelable::BIT2;

        parcelable.u = Some(Union::Union::Ns(vec![1, 2, 3]));
        parcelable.shouldBeConstS1 = Some(Union::Union::S(Union::S1.to_string()));
        Ok(())
    }

    async fn RepeatExtendableParcelable(
        &self,
        ep: &ExtendableParcelable,
        ep2: &mut ExtendableParcelable,
    ) -> rsbinder::BinderResult<()> {
        ep2.a = ep.a;
        ep2.b = ep.b.clone();

        let my_ext = ep.ext.get_parcelable::<MyExt>()?;
        if let Some(my_ext) = my_ext {
            ep2.ext.set_parcelable(my_ext)?;
        } else {
            ep2.ext.reset();
        }

        Ok(())
    }

    async fn RepeatExtendableParcelableVintf(
        &self,
        ep: &ExtendableParcelable,
        ep2: &mut ExtendableParcelable,
    ) -> rsbinder::BinderResult<()> {
        ep2.a = ep.a;
        ep2.b.clone_from(&ep.b);

        let my_ext = ep.ext.get_parcelable::<VintfExtendableParcelable>()?;
        if let Some(my_ext) = my_ext {
            ep2.ext.set_parcelable(my_ext)?;
        } else {
            ep2.ext.reset();
        }

        Ok(())
    }

    async fn ReverseList(&self, list: &RecursiveList) -> rsbinder::BinderResult<RecursiveList> {
        let mut reversed: Option<RecursiveList> = None;
        let mut cur: Option<&RecursiveList> = Some(list);
        while let Some(node) = cur {
            reversed = Some(RecursiveList {
                value: node.value,
                next: reversed.map(Box::new),
            });
            cur = node.next.as_ref().map(|n| n.as_ref());
        }
        // `list` is always not empty, so is `reversed`.
        Ok(reversed.unwrap())
    }

    async fn ReverseIBinderArray(
        &self,
        input: &[SIBinder],
        repeated: &mut Vec<Option<SIBinder>>,
    ) -> rsbinder::BinderResult<Vec<SIBinder>> {
        *repeated = input.iter().cloned().map(Some).collect();
        Ok(input.iter().rev().cloned().collect())
    }

    async fn ReverseNullableIBinderArray(
        &self,
        input: Option<&[Option<SIBinder>]>,
        repeated: &mut Option<Vec<Option<SIBinder>>>,
    ) -> rsbinder::BinderResult<Option<Vec<Option<SIBinder>>>> {
        let input = input.expect("input is null");
        *repeated = Some(input.to_vec());
        Ok(Some(input.iter().rev().cloned().collect()))
    }

    async fn GetOldNameInterface(
        &self,
    ) -> rsbinder::BinderResult<rsbinder::Strong<dyn IOldName::IOldName>> {
        Ok(IOldName::BnOldName::new_async_binder(OldName, rt()))
    }

    async fn GetNewNameInterface(
        &self,
    ) -> rsbinder::BinderResult<rsbinder::Strong<dyn INewName::INewName>> {
        Ok(INewName::BnNewName::new_async_binder(NewName, rt()))
    }

    async fn GetUnionTags(
        &self,
        input: &[Union::Union],
    ) -> rsbinder::BinderResult<Vec<Union::Tag>> {
        Ok(input
            .iter()
            .map(|u| match u {
                Union::Union::Ns(_) => Union::Tag::ns,
                Union::Union::N(_) => Union::Tag::n,
                Union::Union::M(_) => Union::Tag::m,
                Union::Union::S(_) => Union::Tag::s,
                Union::Union::Ibinder(_) => Union::Tag::ibinder,
                Union::Union::Ss(_) => Union::Tag::ss,
                Union::Union::Be(_) => Union::Tag::be,
            })
            .collect::<Vec<_>>())
    }

    async fn GetCppJavaTests(&self) -> rsbinder::BinderResult<Option<SIBinder>> {
        Ok(None)
    }

    async fn getBackendType(&self) -> rsbinder::BinderResult<BackendType> {
        Ok(BackendType::RUST)
    }

    async fn GetCircular(
        &self,
        _: &mut CircularParcelable,
    ) -> rsbinder::BinderResult<rsbinder::Strong<dyn ICircular::ICircular>> {
        Ok(ICircular::BnCircular::new_async_binder(Circular, rt()))
    }

    async fn RepeatSimpleParcelable(
        &self,
        input: &SimpleParcelable,
        repeat: &mut SimpleParcelable,
    ) -> rsbinder::BinderResult<SimpleParcelable> {
        *repeat = input.clone();
        Ok(input.clone())
    }

    async fn ReverseSimpleParcelables(
        &self,
        input: &[SimpleParcelable],
        repeated: &mut Vec<SimpleParcelable>,
    ) -> rsbinder::BinderResult<Vec<SimpleParcelable>> {
        *repeated = input.to_vec();
        Ok(input.iter().rev().cloned().collect())
    }

    async fn r#killService(&self) -> rsbinder::BinderResult<()> {
        std::process::exit(0);
    }
}

struct FooInterface;

impl Interface for FooInterface {}

#[async_trait]
impl IFooInterface::IFooInterfaceAsyncService for FooInterface {
    async fn originalApi(&self) -> rsbinder::BinderResult<()> {
        Ok(())
    }
    async fn acceptUnionAndReturnString(&self, u: &BazUnion) -> rsbinder::BinderResult<String> {
        match u {
            BazUnion::IntNum(n) => Ok(n.to_string()),
            BazUnion::LongNum(n) => Ok(n.to_string()),
        }
    }
    async fn returnsLengthOfFooArray(&self, foos: &[Foo]) -> rsbinder::BinderResult<i32> {
        Ok(foos.len() as i32)
    }
    async fn ignoreParcelablesAndRepeatInt(
        &self,
        _in_foo: &Foo,
        _inout_foo: &mut Foo,
        _out_foo: &mut Foo,
        value: i32,
    ) -> rsbinder::BinderResult<i32> {
        Ok(value)
    }
    async fn newApi(&self) -> rsbinder::BinderResult<()> {
        Ok(())
    }
}

/// V1 async impl: `FooInterface` minus `newApi`.
struct FooInterfaceV1;

impl Interface for FooInterfaceV1 {}

#[async_trait]
impl IFooInterfaceV1Async for FooInterfaceV1 {
    async fn originalApi(&self) -> rsbinder::BinderResult<()> {
        Ok(())
    }
    async fn acceptUnionAndReturnString(&self, u: &BazUnionV1) -> rsbinder::BinderResult<String> {
        match u {
            BazUnionV1::IntNum(n) => Ok(n.to_string()),
            BazUnionV1::LongNum(n) => Ok(n.to_string()),
        }
    }
    async fn returnsLengthOfFooArray(&self, foos: &[FooV1]) -> rsbinder::BinderResult<i32> {
        Ok(foos.len() as i32)
    }
    async fn ignoreParcelablesAndRepeatInt(
        &self,
        _in_foo: &FooV1,
        _inout_foo: &mut FooV1,
        _out_foo: &mut FooV1,
        value: i32,
    ) -> rsbinder::BinderResult<i32> {
        Ok(value)
    }
}

/// V1 (frozen) ITrunkStableTest — async service. See §5.
struct TrunkStableTest;

impl Interface for TrunkStableTest {}

#[async_trait]
impl ITrunkStableTestV1Async for TrunkStableTest {
    async fn repeatParcelable(
        &self,
        input: &TMyParcelable,
    ) -> rsbinder::BinderResult<TMyParcelable> {
        Ok(input.clone())
    }
    async fn repeatEnum(&self, input: TMyEnum) -> rsbinder::BinderResult<TMyEnum> {
        Ok(input)
    }
    async fn repeatUnion(&self, input: &TMyUnion) -> rsbinder::BinderResult<TMyUnion> {
        Ok(input.clone())
    }
    async fn callMyCallback(
        &self,
        cb: &rsbinder::Strong<dyn TrunkCb::IMyCallback>,
    ) -> rsbinder::BinderResult<()> {
        // Echoed return values are unused, but propagate transaction failures
        // (e.g. a dead callback proxy) rather than swallowing them.
        cb.repeatParcelable(&TMyParcelable::default())?;
        cb.repeatEnum(TMyEnum::ZERO)?;
        cb.repeatUnion(&TMyUnion::default())?;
        Ok(())
    }
}

struct NestedService;

impl Interface for NestedService {}

#[async_trait]
impl INestedService::INestedServiceAsyncService for NestedService {
    async fn flipStatus(
        &self,
        p: &ParcelableWithNested::ParcelableWithNested,
    ) -> rsbinder::BinderResult<INestedService::Result::Result> {
        if p.status == ParcelableWithNested::Status::Status::OK {
            Ok(INestedService::Result::Result {
                status: ParcelableWithNested::Status::Status::NOT_OK,
            })
        } else {
            Ok(INestedService::Result::Result {
                status: ParcelableWithNested::Status::Status::OK,
            })
        }
    }
    async fn flipStatusWithCallback(
        &self,
        st: ParcelableWithNested::Status::Status,
        cb: &rsbinder::Strong<dyn INestedService::ICallback::ICallback>,
    ) -> rsbinder::BinderResult<()> {
        if st == ParcelableWithNested::Status::Status::OK {
            cb.done(ParcelableWithNested::Status::Status::NOT_OK)
        } else {
            cb.done(ParcelableWithNested::Status::Status::OK)
        }
    }
}

struct FixedSizeArrayService;

impl Interface for FixedSizeArrayService {}

#[async_trait]
impl IRepeatFixedSizeArray::IRepeatFixedSizeArrayAsyncService for FixedSizeArrayService {
    async fn RepeatBytes(
        &self,
        input: &[u8; 3],
        repeated: &mut [u8; 3],
    ) -> rsbinder::BinderResult<[u8; 3]> {
        *repeated = *input;
        Ok(*input)
    }
    async fn RepeatInts(
        &self,
        input: &[i32; 3],
        repeated: &mut [i32; 3],
    ) -> rsbinder::BinderResult<[i32; 3]> {
        *repeated = *input;
        Ok(*input)
    }
    async fn RepeatBinders(
        &self,
        input: &[SIBinder; 3],
        repeated: &mut [Option<SIBinder>; 3],
    ) -> rsbinder::BinderResult<[SIBinder; 3]> {
        *repeated = input.clone().map(Some);
        Ok(input.clone())
    }
    async fn RepeatParcelables(
        &self,
        input: &[IntParcelable; 3],
        repeated: &mut [IntParcelable; 3],
    ) -> rsbinder::BinderResult<[IntParcelable; 3]> {
        *repeated = *input;
        Ok(*input)
    }
    async fn Repeat2dBytes(
        &self,
        input: &[[u8; 3]; 2],
        repeated: &mut [[u8; 3]; 2],
    ) -> rsbinder::BinderResult<[[u8; 3]; 2]> {
        *repeated = *input;
        Ok(*input)
    }
    async fn Repeat2dInts(
        &self,
        input: &[[i32; 3]; 2],
        repeated: &mut [[i32; 3]; 2],
    ) -> rsbinder::BinderResult<[[i32; 3]; 2]> {
        *repeated = *input;
        Ok(*input)
    }
    async fn Repeat2dBinders(
        &self,
        input: &[[SIBinder; 3]; 2],
        repeated: &mut [[Option<SIBinder>; 3]; 2],
    ) -> rsbinder::BinderResult<[[SIBinder; 3]; 2]> {
        *repeated = input.clone().map(|nested| nested.map(Some));
        Ok(input.clone())
    }
    async fn Repeat2dParcelables(
        &self,
        input: &[[IntParcelable; 3]; 2],
        repeated: &mut [[IntParcelable; 3]; 2],
    ) -> rsbinder::BinderResult<[[IntParcelable; 3]; 2]> {
        *repeated = *input;
        Ok(*input)
    }
}

fn rt() -> TokioRuntime<tokio::runtime::Handle> {
    // let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    TokioRuntime(tokio::runtime::Handle::current())
}

/// Mirrors `test_service.rs` (Plan 4-7a E4).
const SHM_SERVICE_NAME: &str = "rsbinder.test.shm";
const SHM_PATTERN: &[u8] = b"kernel-shm-from-server";

/// A second `ITestService` node that only the cache-pin race reproducer looks up.
/// Must match the literal in `test_client.rs`.
const CACHE_PIN_SERVICE_NAME: &str = "rsbinder.test.cache_pin";

fn main() {
    env_logger::Builder::from_env(Env::default().default_filter_or("warn")).init();

    ProcessState::init_default().expect("init_default");
    ProcessState::start_thread_pool();

    // Deliberately current-thread, so CI covers the flavor the book calls
    // advanced: correct only while this thread stays parked inside the
    // `block_on` below (see `TokioRuntime`'s "Stalls").
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let service_name = <BpTestService as ITestService::ITestService>::descriptor();
        let service =
            BnTestService::new_async_binder(TestService::default(), rt());

        // Set a NamedCallback as binder extension for testing get_extension/set_extension.
        // The extension itself is a sync binder (set_extension is a non-async IBinder
        // trait method) — same wiring as test_service.rs.
        let ext_service =
            INamedCallback::BnNamedCallback::new_binder(NamedCallback("binder_ext".into()));
        service
            .as_binder()
            .set_extension(&ext_service.as_binder())
            .expect("Could not set extension");

        hub::add_service(service_name, service.as_binder()).expect("Could not register service");

        // Its own node, so no other test's proxy keeps the reproducer's handle pinned.
        let cache_pin_service = BnTestService::new_async_binder(TestService::default(), rt());
        hub::add_service(CACHE_PIN_SERVICE_NAME, cache_pin_service.as_binder())
            .expect("Could not register cache-pin service");

        let versioned_service_name = <BpFooInterface as IFooInterface::IFooInterface>::descriptor();
        let versioned_service =
            BnFooInterface::new_async_binder(FooInterface, rt());
        hub::add_service(versioned_service_name, versioned_service.as_binder())
            .expect("Could not register service");

        // V1 IFooInterface under a dedicated name (no `newApi`) — see §4.
        let versioned_service_v1 = BnFooV1::new_async_binder(FooInterfaceV1, rt());
        hub::add_service(FOO_V1_SERVICE_NAME, versioned_service_v1.as_binder())
            .expect("Could not register V1 service");

        // V1 ITrunkStableTest under its descriptor — §5.
        let trunk_service_name = <trunk_v1_gen::android::aidl::test::trunk::ITrunkStableTest::BpTrunkStableTest as trunk_v1_gen::android::aidl::test::trunk::ITrunkStableTest::ITrunkStableTest>::descriptor();
        let trunk_service = BnTrunkV1::new_async_binder(TrunkStableTest, rt());
        hub::add_service(trunk_service_name, trunk_service.as_binder())
            .expect("Could not register trunk service");

        let nested_service_name =
            <INestedService::BpNestedService as INestedService::INestedService>::descriptor();
        let nested_service = INestedService::BnNestedService::new_async_binder(
            NestedService,
            rt(),
        );
        hub::add_service(nested_service_name, nested_service.as_binder())
            .expect("Could not register service");

        let fixed_size_array_service_name =
            <IRepeatFixedSizeArray::BpRepeatFixedSizeArray as IRepeatFixedSizeArray::IRepeatFixedSizeArray>::descriptor();
        let fixed_size_array_service = IRepeatFixedSizeArray::BnRepeatFixedSizeArray::new_async_binder(
            FixedSizeArrayService,
            rt(),
        );
        hub::add_service(fixed_size_array_service_name, fixed_size_array_service.as_binder())
        .expect("Could not register service");

        // Plan 4-7a E4: the same `android.utils.IMemory` window `test_service`
        // serves, so `test_shared_memory_window_over_kernel_binder` also
        // passes against the async service (the window is transport-side
        // only — nothing async about it).
        // A target with no heap to serve it from (FreeBSD on a broker) goes without the service.
        if rsbinder::shared_memory::is_supported() {
        let page = rustix::param::page_size();
        let shm_heap = Arc::new(
            rsbinder::shared_memory::MemoryHeapBase::new(page * 2, 0).expect("shared memory heap"),
        );
        shm_heap
            .write_at(page, SHM_PATTERN)
            .expect("write shared memory pattern");
        let shm_memory = Arc::new(
            rsbinder::shared_memory::MemoryBase::new(
                shm_heap.clone(),
                rsbinder::shared_memory::export_heap(shm_heap.clone()),
                page,
                page,
            )
            .expect("shared memory window"),
        );
        hub::add_service(SHM_SERVICE_NAME, shm_memory.export())
            .expect("Could not register shm service");
        }

        // Readiness signal for the integration harness (see test_service.rs):
        // all services registered; stderr is unbuffered so it reaches a
        // redirected log before `pending().await` blocks forever.
        eprintln!("TEST_SERVICE_READY: all services registered");

        // By awaiting `pending`, we yield to the runtime. This results in the current-thread
        // runtime being driven by the current thread (the main thread in this case). E.g., this
        // means that anything spawned with `tokio::spawn` will run on this thread.
        std::future::pending().await
    })
}
