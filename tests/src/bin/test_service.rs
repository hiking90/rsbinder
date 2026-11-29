// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

use env_logger::Env;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub use rsbinder::*;

include!(concat!(env!("OUT_DIR"), "/test_aidl.rs"));

pub use android::aidl::fixedsizearray::FixedSizeArrayExample::{
    IRepeatFixedSizeArray, IntParcelable::IntParcelable,
};

pub use android::aidl::tests::nested::{INestedService, ParcelableWithNested};
pub use android::aidl::tests::vintf::VintfExtendableParcelable::VintfExtendableParcelable;
pub use android::aidl::tests::ITestService::{self, BnTestService, BpTestService, Empty::Empty};
pub use android::aidl::tests::SimpleParcelable::SimpleParcelable;
pub use android::aidl::tests::{
    extension::ExtendableParcelable::ExtendableParcelable, extension::MyExt::MyExt,
    BackendType::BackendType, ByteEnum::ByteEnum, CircularParcelable::CircularParcelable,
    ConstantExpressionEnum::ConstantExpressionEnum, ICircular, INamedCallback, INewName, IOldName,
    IntEnum::IntEnum, LongEnum::LongEnum, RecursiveList::RecursiveList, StructuredParcelable,
    Union,
};
pub use android::aidl::versioned::tests::{
    BazUnion::BazUnion, Foo::Foo, IFooInterface, IFooInterface::BnFooInterface,
    IFooInterface::BpFooInterface,
};

// V1 (frozen) IFooInterface — same descriptor, no `newApi()`. Wrapped in its
// own module so its BazUnion/Foo don't clash with the V2 ones above. Drives
// the cross-version `test_calling_v2_api_triggers_error`. See
// plans/5-aosp-test-porting.md §4.
mod foo_v1_gen {
    include!(concat!(env!("OUT_DIR"), "/foo_v1.rs"));
}
use foo_v1_gen::android::aidl::versioned::tests::{
    BazUnion::BazUnion as BazUnionV1, Foo::Foo as FooV1, IFooInterface::BnFooInterface as BnFooV1,
    IFooInterface::IFooInterface as IFooInterfaceV1,
};

/// Service name the V1 IFooInterface is registered under (distinct from the
/// descriptor, which still maps to the V2 service for the other versioned
/// tests). Must match the literal in `test_client.rs`.
pub const FOO_V1_SERVICE_NAME: &str = "android.aidl.versioned.tests.IFooInterface-v1";

// V1 (frozen) ITrunkStableTest — the SERVICE side of the trunk-stable
// cross-version tests. See plans/5-aosp-test-porting.md §5.
mod trunk_v1_gen {
    include!(concat!(env!("OUT_DIR"), "/trunk_v1.rs"));
}
use trunk_v1_gen::android::aidl::test::trunk::ITrunkStableTest::{
    BnTrunkStableTest as BnTrunkV1, IMyCallback as TrunkCb, ITrunkStableTest as ITrunkStableTestV1,
    MyEnum::MyEnum as TMyEnum, MyParcelable::MyParcelable as TMyParcelable,
    MyUnion::MyUnion as TMyUnion,
};

fn dup_fd(fd: &ParcelFileDescriptor) -> ParcelFileDescriptor {
    ParcelFileDescriptor::new(fd.as_ref().try_clone().unwrap())
}

struct NamedCallback(String);

impl rsbinder::Interface for NamedCallback {}

impl INamedCallback::INamedCallback for NamedCallback {
    fn GetName(&self) -> std::result::Result<String, Status> {
        Ok(self.0.clone())
    }
}

struct OldName;

impl rsbinder::Interface for OldName {}

impl IOldName::IOldName for OldName {
    fn RealName(&self) -> std::result::Result<String, Status> {
        Ok("OldName".into())
    }
}

#[derive(Debug, Default)]
struct NewName;

impl rsbinder::Interface for NewName {}

impl INewName::INewName for NewName {
    fn RealName(&self) -> std::result::Result<String, Status> {
        Ok("NewName".into())
    }
}

#[derive(Debug, Default)]
struct Circular;

impl Interface for Circular {}

impl ICircular::ICircular for Circular {
    fn GetTestService(
        &self,
    ) -> std::result::Result<Option<rsbinder::Strong<dyn ITestService::ITestService>>, Status> {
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

macro_rules! impl_repeat {
    ($repeat_name:ident, $type:ty) => {
        fn $repeat_name(&self, token: $type) -> std::result::Result<$type, rsbinder::Status> {
            Ok(token)
        }
    };
}

macro_rules! impl_reverse {
    ($reverse_name:ident, $type:ty) => {
        fn $reverse_name(
            &self,
            input: &[$type],
            repeated: &mut Vec<$type>,
        ) -> std::result::Result<Vec<$type>, Status> {
            repeated.clear();
            repeated.extend_from_slice(input);
            Ok(input.iter().rev().cloned().collect())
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
        fn $repeat_nullable_name(
            &self,
            input: Option<&[$type]>,
        ) -> std::result::Result<Option<Vec<$type>>, rsbinder::Status> {
            Ok(input.map(<[$type]>::to_vec))
        }
    };
}

impl ITestService::ITestService for TestService {
    impl_repeat! {RepeatByte, i8}
    impl_reverse! {ReverseByte, u8}

    fn UnimplementedMethod(&self, _: i32) -> std::result::Result<i32, rsbinder::Status> {
        // Pretend this method hasn't been implemented
        Err(rsbinder::StatusCode::UnknownTransaction.into())
    }

    fn TestOneway(&self) -> std::result::Result<(), rsbinder::Status> {
        Err(rsbinder::StatusCode::Unknown.into())
    }

    fn Deprecated(&self) -> std::result::Result<(), rsbinder::Status> {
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

    fn RepeatString(&self, input: &str) -> std::result::Result<String, rsbinder::Status> {
        Ok(input.into())
    }

    fn RepeatUtf8CppString(&self, input: &str) -> std::result::Result<String, rsbinder::Status> {
        Ok(input.into())
    }

    fn GetOtherTestService(
        &self,
        name: &str,
    ) -> std::result::Result<rsbinder::Strong<dyn INamedCallback::INamedCallback>, rsbinder::Status>
    {
        let mut service_map = self.service_map.lock().unwrap();
        let other_service = service_map.entry(name.into()).or_insert_with(|| {
            let named_callback = NamedCallback(name.into());
            INamedCallback::BnNamedCallback::new_binder(named_callback)
        });
        Ok(other_service.to_owned())
    }

    fn SetOtherTestService(
        &self,
        name: &str,
        service: &rsbinder::Strong<dyn INamedCallback::INamedCallback>,
    ) -> std::result::Result<bool, rsbinder::Status> {
        let mut service_map = self.service_map.lock().unwrap();
        if let Some(existing_service) = service_map.get(name) {
            if existing_service == service {
                return Ok(true);
            }
        }
        service_map.insert(name.into(), service.clone());
        Ok(false)
    }

    fn VerifyName(
        &self,
        service: &rsbinder::Strong<dyn INamedCallback::INamedCallback>,
        name: &str,
    ) -> std::result::Result<bool, rsbinder::Status> {
        service.GetName().map(|found_name| found_name == name)
    }

    fn GetInterfaceArray(
        &self,
        names: &[String],
    ) -> std::result::Result<
        Vec<rsbinder::Strong<dyn INamedCallback::INamedCallback>>,
        rsbinder::Status,
    > {
        names
            .iter()
            .map(|name| self.GetOtherTestService(name))
            .collect()
    }

    fn VerifyNamesWithInterfaceArray(
        &self,
        services: &[rsbinder::Strong<dyn INamedCallback::INamedCallback>],
        names: &[String],
    ) -> std::result::Result<bool, rsbinder::Status> {
        if services.len() == names.len() {
            for (s, n) in services.iter().zip(names) {
                if !self.VerifyName(s, n)? {
                    return Ok(false);
                }
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn GetNullableInterfaceArray(
        &self,
        names: Option<&[Option<String>]>,
    ) -> std::result::Result<
        Option<Vec<Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>>>,
        Status,
    > {
        if let Some(names) = names {
            let mut services = vec![];
            for name in names {
                if let Some(name) = name {
                    services.push(Some(self.GetOtherTestService(name)?));
                } else {
                    services.push(None);
                }
            }
            Ok(Some(services))
        } else {
            Ok(None)
        }
    }

    fn VerifyNamesWithNullableInterfaceArray(
        &self,
        services: Option<&[Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>]>,
        names: Option<&[Option<String>]>,
    ) -> std::result::Result<bool, rsbinder::Status> {
        if let (Some(services), Some(names)) = (services, names) {
            for (s, n) in services.iter().zip(names) {
                if let (Some(s), Some(n)) = (s, n) {
                    if !self.VerifyName(s, n)? {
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

    fn GetInterfaceList(
        &self,
        names: Option<&[Option<String>]>,
    ) -> std::result::Result<
        Option<Vec<Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>>>,
        Status,
    > {
        self.GetNullableInterfaceArray(names)
    }

    fn VerifyNamesWithInterfaceList(
        &self,
        services: Option<&[Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>]>,
        names: Option<&[Option<String>]>,
    ) -> std::result::Result<bool, rsbinder::Status> {
        self.VerifyNamesWithNullableInterfaceArray(services, names)
    }

    fn RepeatParcelFileDescriptor(
        &self,
        read: &ParcelFileDescriptor,
    ) -> std::result::Result<ParcelFileDescriptor, rsbinder::Status> {
        Ok(dup_fd(read))
    }

    fn ReverseParcelFileDescriptorArray(
        &self,
        input: &[ParcelFileDescriptor],
        repeated: &mut Vec<Option<ParcelFileDescriptor>>,
    ) -> std::result::Result<Vec<ParcelFileDescriptor>, rsbinder::Status> {
        repeated.clear();
        repeated.extend(input.iter().map(dup_fd).map(Some));
        Ok(input.iter().rev().map(dup_fd).collect())
    }

    fn ThrowServiceException(&self, code: i32) -> std::result::Result<(), rsbinder::Status> {
        Err(rsbinder::Status::new_service_specific_error(code, None))
    }

    impl_repeat_nullable! {RepeatNullableIntArray, i32}
    impl_repeat_nullable! {RepeatNullableByteEnumArray, ByteEnum}
    impl_repeat_nullable! {RepeatNullableIntEnumArray, IntEnum}
    impl_repeat_nullable! {RepeatNullableLongEnumArray, LongEnum}
    impl_repeat_nullable! {RepeatNullableStringList, Option<String>}

    fn RepeatNullableString(
        &self,
        input: Option<&str>,
    ) -> std::result::Result<Option<String>, rsbinder::Status> {
        Ok(input.map(String::from))
    }

    fn RepeatNullableUtf8CppString(
        &self,
        input: Option<&str>,
    ) -> std::result::Result<Option<String>, rsbinder::Status> {
        Ok(input.map(String::from))
    }

    fn RepeatNullableParcelable(
        &self,
        input: Option<&Empty>,
    ) -> std::result::Result<Option<Empty>, rsbinder::Status> {
        Ok(input.cloned())
    }

    impl_repeat_nullable! {RepeatNullableParcelableArray, Option<Empty>}
    impl_repeat_nullable! {RepeatNullableParcelableList, Option<Empty>}

    fn TakesAnIBinder(&self, _: &SIBinder) -> std::result::Result<(), rsbinder::Status> {
        Ok(())
    }

    fn TakesANullableIBinder(
        &self,
        _: Option<&SIBinder>,
    ) -> std::result::Result<(), rsbinder::Status> {
        Ok(())
    }

    fn TakesAnIBinderList(&self, _: &[SIBinder]) -> std::result::Result<(), rsbinder::Status> {
        Ok(())
    }

    fn TakesANullableIBinderList(
        &self,
        _: Option<&[Option<SIBinder>]>,
    ) -> std::result::Result<(), rsbinder::Status> {
        Ok(())
    }

    fn ReverseNullableUtf8CppString(
        &self,
        input: Option<&[Option<String>]>,
        repeated: &mut Option<Vec<Option<String>>>,
    ) -> std::result::Result<Option<Vec<Option<String>>>, rsbinder::Status> {
        if let Some(input) = input {
            *repeated = Some(input.to_vec());
            Ok(Some(input.iter().rev().cloned().collect()))
        } else {
            // We don't touch `repeated` here, since
            // the C++ test service doesn't either
            Ok(None)
        }
    }

    fn ReverseUtf8CppStringList(
        &self,
        input: Option<&[Option<String>]>,
        repeated: &mut Option<Vec<Option<String>>>,
    ) -> std::result::Result<Option<Vec<Option<String>>>, rsbinder::Status> {
        self.ReverseNullableUtf8CppString(input, repeated)
    }

    fn GetCallback(
        &self,
        return_null: bool,
    ) -> std::result::Result<
        Option<rsbinder::Strong<dyn INamedCallback::INamedCallback>>,
        rsbinder::Status,
    > {
        if return_null {
            Ok(None)
        } else {
            self.GetOtherTestService("ABT: always be testing").map(Some)
        }
    }

    fn FillOutStructuredParcelable(
        &self,
        parcelable: &mut StructuredParcelable::StructuredParcelable,
    ) -> std::result::Result<(), rsbinder::Status> {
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

    fn RepeatExtendableParcelable(
        &self,
        ep: &ExtendableParcelable,
        ep2: &mut ExtendableParcelable,
    ) -> std::result::Result<(), rsbinder::Status> {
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

    fn RepeatExtendableParcelableVintf(
        &self,
        ep: &ExtendableParcelable,
        ep2: &mut ExtendableParcelable,
    ) -> std::result::Result<(), rsbinder::Status> {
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

    fn ReverseList(
        &self,
        list: &RecursiveList,
    ) -> std::result::Result<RecursiveList, rsbinder::Status> {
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

    fn ReverseIBinderArray(
        &self,
        input: &[SIBinder],
        repeated: &mut Vec<Option<SIBinder>>,
    ) -> std::result::Result<Vec<SIBinder>, rsbinder::Status> {
        *repeated = input.iter().cloned().map(Some).collect();
        Ok(input.iter().rev().cloned().collect())
    }

    fn ReverseNullableIBinderArray(
        &self,
        input: Option<&[Option<SIBinder>]>,
        repeated: &mut Option<Vec<Option<SIBinder>>>,
    ) -> std::result::Result<Option<Vec<Option<SIBinder>>>, rsbinder::Status> {
        let input = input.expect("input is null");
        *repeated = Some(input.to_vec());
        Ok(Some(input.iter().rev().cloned().collect()))
    }

    fn GetOldNameInterface(
        &self,
    ) -> std::result::Result<rsbinder::Strong<dyn IOldName::IOldName>, rsbinder::Status> {
        Ok(IOldName::BnOldName::new_binder(OldName))
    }

    fn GetNewNameInterface(
        &self,
    ) -> std::result::Result<rsbinder::Strong<dyn INewName::INewName>, rsbinder::Status> {
        Ok(INewName::BnNewName::new_binder(NewName))
    }

    fn GetUnionTags(
        &self,
        input: &[Union::Union],
    ) -> std::result::Result<Vec<Union::Tag>, rsbinder::Status> {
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

    fn GetCppJavaTests(&self) -> std::result::Result<Option<SIBinder>, rsbinder::Status> {
        Ok(None)
    }

    fn getBackendType(&self) -> std::result::Result<BackendType, rsbinder::Status> {
        Ok(BackendType::RUST)
    }

    fn GetCircular(
        &self,
        _: &mut CircularParcelable,
    ) -> std::result::Result<rsbinder::Strong<dyn ICircular::ICircular>, rsbinder::Status> {
        Ok(ICircular::BnCircular::new_binder(Circular))
    }

    fn RepeatSimpleParcelable(
        &self,
        input: &SimpleParcelable,
        repeat: &mut SimpleParcelable,
    ) -> std::result::Result<SimpleParcelable, rsbinder::Status> {
        *repeat = input.clone();
        Ok(input.clone())
    }

    fn ReverseSimpleParcelables(
        &self,
        input: &[SimpleParcelable],
        repeated: &mut Vec<SimpleParcelable>,
    ) -> std::result::Result<Vec<SimpleParcelable>, rsbinder::Status> {
        *repeated = input.to_vec();
        Ok(input.iter().rev().cloned().collect())
    }

    fn r#killService(&self) -> rsbinder::BinderResult<()> {
        std::process::exit(0);
    }
}

struct FooInterface;

impl Interface for FooInterface {}

impl IFooInterface::IFooInterface for FooInterface {
    fn originalApi(&self) -> std::result::Result<(), Status> {
        Ok(())
    }
    fn acceptUnionAndReturnString(&self, u: &BazUnion) -> std::result::Result<String, Status> {
        match u {
            BazUnion::IntNum(n) => Ok(n.to_string()),
            BazUnion::LongNum(n) => Ok(n.to_string()),
        }
    }
    fn returnsLengthOfFooArray(&self, foos: &[Foo]) -> std::result::Result<i32, Status> {
        Ok(foos.len() as i32)
    }
    fn ignoreParcelablesAndRepeatInt(
        &self,
        _in_foo: &Foo,
        _inout_foo: &mut Foo,
        _out_foo: &mut Foo,
        value: i32,
    ) -> std::result::Result<i32, Status> {
        Ok(value)
    }
    fn newApi(&self) -> rsbinder::BinderResult<()> {
        Ok(())
    }
}

/// V1 implementation: identical to `FooInterface` minus `newApi`, so the
/// generated `BnFooV1` dispatch table has no transaction code for it.
struct FooInterfaceV1;

impl Interface for FooInterfaceV1 {}

impl IFooInterfaceV1 for FooInterfaceV1 {
    fn originalApi(&self) -> std::result::Result<(), Status> {
        Ok(())
    }
    fn acceptUnionAndReturnString(&self, u: &BazUnionV1) -> std::result::Result<String, Status> {
        match u {
            BazUnionV1::IntNum(n) => Ok(n.to_string()),
            BazUnionV1::LongNum(n) => Ok(n.to_string()),
        }
    }
    fn returnsLengthOfFooArray(&self, foos: &[FooV1]) -> std::result::Result<i32, Status> {
        Ok(foos.len() as i32)
    }
    fn ignoreParcelablesAndRepeatInt(
        &self,
        _in_foo: &FooV1,
        _inout_foo: &mut FooV1,
        _out_foo: &mut FooV1,
        value: i32,
    ) -> std::result::Result<i32, Status> {
        Ok(value)
    }
}

/// V1 (frozen) ITrunkStableTest service. Echoes the three V1 types and, on
/// `callMyCallback`, invokes the client callback's three V1 methods (the V2
/// `repeatOtherParcelable` does not exist here → the client observes it as
/// never-called). See plans/5-aosp-test-porting.md §5.
struct TrunkStableTest;

impl Interface for TrunkStableTest {}

impl ITrunkStableTestV1 for TrunkStableTest {
    fn repeatParcelable(
        &self,
        input: &TMyParcelable,
    ) -> std::result::Result<TMyParcelable, Status> {
        Ok(input.clone())
    }
    fn repeatEnum(&self, input: TMyEnum) -> std::result::Result<TMyEnum, Status> {
        Ok(input)
    }
    fn repeatUnion(&self, input: &TMyUnion) -> std::result::Result<TMyUnion, Status> {
        Ok(input.clone())
    }
    fn callMyCallback(
        &self,
        cb: &rsbinder::Strong<dyn TrunkCb::IMyCallback>,
    ) -> std::result::Result<(), Status> {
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

impl INestedService::INestedService for NestedService {
    fn flipStatus(
        &self,
        p: &ParcelableWithNested::ParcelableWithNested,
    ) -> std::result::Result<INestedService::Result::Result, Status> {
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
    fn flipStatusWithCallback(
        &self,
        st: ParcelableWithNested::Status::Status,
        cb: &rsbinder::Strong<dyn INestedService::ICallback::ICallback>,
    ) -> std::result::Result<(), Status> {
        if st == ParcelableWithNested::Status::Status::OK {
            cb.done(ParcelableWithNested::Status::Status::NOT_OK)
        } else {
            cb.done(ParcelableWithNested::Status::Status::OK)
        }
    }
}

struct FixedSizeArrayService;

impl Interface for FixedSizeArrayService {}

impl IRepeatFixedSizeArray::IRepeatFixedSizeArray for FixedSizeArrayService {
    fn RepeatBytes(
        &self,
        input: &[u8; 3],
        repeated: &mut [u8; 3],
    ) -> std::result::Result<[u8; 3], Status> {
        *repeated = *input;
        Ok(*input)
    }
    fn RepeatInts(
        &self,
        input: &[i32; 3],
        repeated: &mut [i32; 3],
    ) -> std::result::Result<[i32; 3], Status> {
        *repeated = *input;
        Ok(*input)
    }
    fn RepeatBinders(
        &self,
        input: &[SIBinder; 3],
        repeated: &mut [Option<SIBinder>; 3],
    ) -> std::result::Result<[SIBinder; 3], Status> {
        *repeated = input.clone().map(Some);
        Ok(input.clone())
    }
    fn RepeatParcelables(
        &self,
        input: &[IntParcelable; 3],
        repeated: &mut [IntParcelable; 3],
    ) -> std::result::Result<[IntParcelable; 3], Status> {
        *repeated = *input;
        Ok(*input)
    }
    fn Repeat2dBytes(
        &self,
        input: &[[u8; 3]; 2],
        repeated: &mut [[u8; 3]; 2],
    ) -> std::result::Result<[[u8; 3]; 2], Status> {
        *repeated = *input;
        Ok(*input)
    }
    fn Repeat2dInts(
        &self,
        input: &[[i32; 3]; 2],
        repeated: &mut [[i32; 3]; 2],
    ) -> std::result::Result<[[i32; 3]; 2], Status> {
        *repeated = *input;
        Ok(*input)
    }
    fn Repeat2dBinders(
        &self,
        input: &[[SIBinder; 3]; 2],
        repeated: &mut [[Option<SIBinder>; 3]; 2],
    ) -> std::result::Result<[[SIBinder; 3]; 2], Status> {
        *repeated = input.clone().map(|nested| nested.map(Some));
        Ok(input.clone())
    }
    fn Repeat2dParcelables(
        &self,
        input: &[[IntParcelable; 3]; 2],
        repeated: &mut [[IntParcelable; 3]; 2],
    ) -> std::result::Result<[[IntParcelable; 3]; 2], Status> {
        *repeated = *input;
        Ok(*input)
    }
}

struct MyDeathRecipient {}

impl DeathRecipient for MyDeathRecipient {
    fn binder_died(&self, _who: &WIBinder) {}
}

/// Plan 4-7a E4 shared-memory service name + the pattern the server
/// writes at window offset 0 before registering.
const SHM_SERVICE_NAME: &str = "rsbinder.test.shm";
const SHM_PATTERN: &[u8] = b"kernel-shm-from-server";

/// A second `ITestService` node that only the cache-pin race reproducer looks up.
/// Must match the literal in `test_client.rs`.
const CACHE_PIN_SERVICE_NAME: &str = "rsbinder.test.cache_pin";

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    env_logger::Builder::from_env(Env::default().default_filter_or("warn")).init();

    // Initialize ProcessState with binder path and max threads.
    // The meaning of zero max threads is to use the default value. It is dependent on the kernel.
    ProcessState::init_default()?;
    ProcessState::start_thread_pool();

    let service_name = <BpTestService as ITestService::ITestService>::descriptor();
    let service = BnTestService::new_binder(TestService::default());

    // Set a NamedCallback as binder extension for testing get_extension/set_extension
    let ext_service =
        INamedCallback::BnNamedCallback::new_binder(NamedCallback("binder_ext".into()));
    service
        .as_binder()
        .set_extension(&ext_service.as_binder())
        .expect("Could not set extension");

    hub::add_service(service_name, service.as_binder()).expect("Could not register service");

    // Its own node, so no other test's proxy keeps the reproducer's handle pinned.
    let cache_pin_service = BnTestService::new_binder(TestService::default());
    hub::add_service(CACHE_PIN_SERVICE_NAME, cache_pin_service.as_binder())
        .expect("Could not register cache-pin service");

    log::warn!("Intentional error output for testing purposes.");
    log::warn!("This message indicates an expected failure case.");
    let recipient = Arc::new(MyDeathRecipient {});
    let result = service.as_binder().link_to_death(Arc::downgrade(
        &(recipient.clone() as Arc<dyn DeathRecipient>),
    ));
    assert!(result.is_err());

    let result = service.as_binder().unlink_to_death(Arc::downgrade(
        &(recipient.clone() as Arc<dyn DeathRecipient>),
    ));
    assert!(result.is_err());

    service
        .as_binder()
        .ping_binder()
        .expect("Could not ping binder");
    assert!(!service.as_binder().is_remote());

    let versioned_service_name = <BpFooInterface as IFooInterface::IFooInterface>::descriptor();
    let versioned_service = BnFooInterface::new_binder(FooInterface);
    hub::add_service(versioned_service_name, versioned_service.as_binder())
        .expect("Could not register service");

    // V1 IFooInterface under a dedicated name (no `newApi`) — see §4.
    let versioned_service_v1 = BnFooV1::new_binder(FooInterfaceV1);
    hub::add_service(FOO_V1_SERVICE_NAME, versioned_service_v1.as_binder())
        .expect("Could not register V1 service");

    // V1 ITrunkStableTest under its descriptor (the V2 client connects here) — §5.
    let trunk_service_name = <trunk_v1_gen::android::aidl::test::trunk::ITrunkStableTest::BpTrunkStableTest as ITrunkStableTestV1>::descriptor();
    let trunk_service = BnTrunkV1::new_binder(TrunkStableTest);
    hub::add_service(trunk_service_name, trunk_service.as_binder())
        .expect("Could not register trunk service");

    let nested_service_name =
        <INestedService::BpNestedService as INestedService::INestedService>::descriptor();
    let nested_service = INestedService::BnNestedService::new_binder(NestedService);
    hub::add_service(nested_service_name, nested_service.as_binder())
        .expect("Could not register service");

    let fixed_size_array_service_name =
        <IRepeatFixedSizeArray::BpRepeatFixedSizeArray as IRepeatFixedSizeArray::IRepeatFixedSizeArray>::descriptor();
    let fixed_size_array_service =
        IRepeatFixedSizeArray::BnRepeatFixedSizeArray::new_binder(FixedSizeArrayService);
    hub::add_service(
        fixed_size_array_service_name,
        fixed_size_array_service.as_binder(),
    )
    .expect("Could not register service");

    // Plan 4-7a E4: an `android.utils.IMemory` window over a memfd heap.
    // The client maps it through the kernel's fd passing and reads the
    // pattern written here from the server's own mapping.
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

    // Readiness signal for the integration harness: every service is now
    // registered, so a client `getService` will resolve. Printed to stderr
    // (unbuffered) so it reaches a redirected log immediately — `join_thread_pool`
    // below never returns, so a buffered stdout line might never flush. CI
    // restart steps poll for this marker instead of merely checking the process
    // is alive, closing the restart→query race that fail-fast tests would lose.
    eprintln!("TEST_SERVICE_READY: all services registered");

    Ok(ProcessState::join_thread_pool()?)
}
