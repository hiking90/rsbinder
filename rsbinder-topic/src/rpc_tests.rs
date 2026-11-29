// Copyright 2026 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! A topic's binders over an RPC session within one process (plan 15-pubsub-uds §4.2): an RPC
//! proxy is one in the same process too, so these need no binder device.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rsbinder::rpc::transport::TcpDebugTransport;
use rsbinder::rpc::{FileDescriptorTransportMode, RpcClientConfig, RpcServer, RpcSession};
use rsbinder::{
    BinderResult, ExceptionCode, Interface, ParcelFileDescriptor, SIBinder, StatusCode, Strong,
};

use crate::aidl::ITopic::{BnTopic, ITopic};
use crate::aidl::ITopicRegistry::ITopicRegistry;
use crate::aidl::ITopicWatcher::BnTopicWatcher;
use crate::aidl::SubscribeRequest::SubscribeRequest;
use crate::aidl::TopicEndpoint::TopicEndpoint;
use crate::aidl::TopicStatus::TopicStatus;
use crate::connect::Token;
use crate::layout::{ControlPage, VERSION};
use crate::link::{link_death, Dead};
use crate::pool::MAX_PINS;
use crate::registry::{AllowAll, Registry, RegistryResolver};
use crate::subscribers_tests::{woken_by, LONG};
use crate::{Bytes, Closed, Payload, Publisher, RecvError, Subscriber};

const WIRE: u32 = 2;
const WAIT: Duration = Duration::from_secs(10);

fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "{what} within {WAIT:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Where a server listens: an abstract socket where Linux has them, else a path under the
/// temporary directory.
#[cfg(any(target_os = "linux", target_os = "android"))]
type Address = Vec<u8>;

/// A socket's path, removed when the test drops it: the server, on a thread that never ends,
/// is never dropped to remove it itself.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
struct Address(std::path::PathBuf);

#[cfg(not(any(target_os = "linux", target_os = "android")))]
impl Drop for Address {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn listen(name: &str) -> (Address, Arc<RpcServer>) {
    let name = name.as_bytes().to_vec();
    let server = RpcServer::setup_unix_server_abstract(&name).unwrap();
    (name, server)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn listen(name: &str) -> (Address, Arc<RpcServer>) {
    let path = std::env::temp_dir().join(name);
    let server = RpcServer::setup_unix_server(&path).unwrap();
    (Address(path), server)
}

/// A client of the server at `address`, offering wire version [`WIRE`].
fn client(address: &Address) -> RpcClientConfig {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return RpcClientConfig::unix_abstract(address, WIRE);
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    return RpcClientConfig::unix(&address.0, WIRE);
}

/// A server of `root` that passes fds and takes incoming connections, on a unix socket.
fn serve(root: SIBinder) -> (Address, Arc<RpcServer>) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    let (address, server) = listen(&format!(
        "rsbinder-topic-rpc-{}-{serial}",
        std::process::id()
    ));
    server.set_android13plus(WIRE);
    server.set_supported_fd_modes(&[FileDescriptorTransportMode::Unix]);
    server.set_root(root).unwrap();
    std::mem::forget(server.run_background().unwrap());
    (address, server)
}

fn connect(address: &Address, incoming: u32) -> RpcSession {
    let config = client(address)
        .fd_mode(FileDescriptorTransportMode::Unix)
        .incoming_connections(incoming);
    RpcSession::setup_client_android13plus_with_config(config).unwrap()
}

/// A request as `SubscriberBuilder::subscribe` makes it, with `token` given.
fn request(token: SIBinder) -> (SubscribeRequest, ControlPage) {
    let (fd, page) = ControlPage::create(MAX_PINS).unwrap();
    let (wake, wake_fd) = crate::connect::wake_for_test();
    let request = SubscribeRequest {
        version: VERSION as i32,
        r#type: Bytes::type_name().to_owned(),
        token: Some(token),
        control: Some(ParcelFileDescriptor::from(fd)),
        pins: MAX_PINS as i32,
        wake,
        wakeFd: wake_fd,
        flags: 0,
    };
    (request, page)
}

fn publisher() -> Publisher<Bytes> {
    Publisher::events().build().unwrap()
}

#[test]
fn a_death_link_on_an_rpc_binder_fires_when_the_session_ends() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 1);
    let topic = session.get_root().unwrap();
    assert!(topic.is_remote() && topic.as_proxy().is_none());
    let dead = Arc::new(Dead::default());
    let link = link_death(&topic, Died(dead.clone())).unwrap();
    assert!(link.is_some(), "an RPC binder is another process's");
    assert!(!dead.get());
    server.terminate();
    eventually("the death notice", || dead.get());
    session.close_session();
}

/// The recipient of the test's link.
struct Died(Arc<Dead>);

impl rsbinder::DeathRecipient for Died {
    fn binder_died(&self, who: &rsbinder::WIBinder) {
        self.0.binder_died(who);
    }
}

/// The publisher's word of an eviction is a call on the token, with no connection to go on here.
#[test]
fn a_session_with_no_incoming_connection_is_refused_a_subscription() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 0);
    let topic = session.get_root().unwrap();
    let refused = Subscriber::<Bytes>::builder().subscribe(&topic);
    assert_eq!(
        refused.err().map(|e| e.transaction_error()),
        Some(StatusCode::InvalidOperation)
    );
    assert_eq!(publisher.subscriber_count(), 0);
    session.close_session();
    server.terminate();
}

/// An ended session is gone, not refused: `DeadObject` sends a named subscriber to its lookup.
#[test]
fn a_session_that_has_ended_answers_a_subscription_with_dead_object() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 1);
    let topic = session.get_root().unwrap();
    session.close_session();
    let refused = Subscriber::<Bytes>::builder().subscribe(&topic);
    assert_eq!(
        refused.err().map(|e| e.transaction_error()),
        Some(StatusCode::DeadObject)
    );
    server.terminate();
}

#[test]
fn a_publisher_takes_a_token_from_over_rpc_and_sees_its_session_end() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 1);
    let topic: Strong<dyn ITopic> = session.get_root().unwrap().into_interface().unwrap();
    let (request, _page) = request(Token::detached());
    topic.r#subscribe(&request).unwrap();
    assert_eq!(publisher.subscriber_count(), 1);
    session.close_session();
    eventually("the subscription's end", || {
        publisher.subscriber_count() == 0
    });
    server.terminate();
}

#[test]
fn a_token_of_the_publishers_own_process_from_over_rpc_is_refused() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 1);
    let root = session.get_root().unwrap();
    let topic: Strong<dyn ITopic> = root.clone().into_interface().unwrap();
    let (request, _page) = request(root);
    let refused = topic.r#subscribe(&request).err().unwrap();
    assert_eq!(refused.transaction_error(), StatusCode::BadValue);
    assert_eq!(publisher.subscriber_count(), 0);
    session.close_session();
    server.terminate();
}

/// `SubscriberBuilder::subscribe` over a session of the caller's: it keeps the session open.
#[test]
fn a_session_that_passes_fds_and_has_an_incoming_connection_subscribes() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 1);
    let topic = session.get_root().unwrap();
    let mut subscriber = Subscriber::<Bytes>::builder().subscribe(&topic);
    let subscriber = subscriber.as_mut().unwrap();
    publisher.publish(&Bytes(vec![1])).unwrap();
    assert_eq!(subscriber.recv_timeout(WAIT), Ok(Bytes(vec![1])));
    assert_eq!(publisher.subscriber_count(), 1);
    server.terminate();
    assert_eq!(
        subscriber.recv_timeout(WAIT),
        Err(RecvError::Closed(Closed::PublisherDied))
    );
    session.close_session();
}

#[test]
fn a_subscriber_over_rpc_that_drops_tells_the_publisher_at_once() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let session = connect(&name, 1);
    let topic = session.get_root().unwrap();
    let mut subscriber = Some(Subscriber::<Bytes>::builder().subscribe(&topic).unwrap());
    let (now, took) = woken_by(&publisher, || drop(subscriber.take()));
    assert!(took < LONG / 2, "not told: {took:?}");
    assert_eq!(now.count, 0);
    session.close_session();
    server.terminate();
}

/// A 0.1 publisher: its `on_transact` fails every code past `subscribe`, `UNKNOWN_TRANSACTION`.
struct Predating(crate::Acceptor);

impl Interface for Predating {}

impl rsbinder::Remotable for Predating {
    fn descriptor() -> &'static str {
        <BnTopic as rsbinder::Remotable>::descriptor()
    }

    fn on_transact(
        &self,
        code: rsbinder::TransactionCode,
        reader: &mut rsbinder::Parcel,
        reply: &mut rsbinder::Parcel,
    ) -> rsbinder::Result<()> {
        if code != rsbinder::FIRST_CALL_TRANSACTION {
            return Err(StatusCode::UnknownTransaction);
        }
        let request: SubscribeRequest = reader.read()?;
        match self.0.accept(&request) {
            Ok(endpoint) => {
                reply.write(&rsbinder::Status::from(StatusCode::Ok))?;
                reply.write(&endpoint)
            }
            Err(status) => reply.write(&status),
        }
    }

    fn on_dump(&self, _: &mut dyn std::io::Write, _: &[String]) -> rsbinder::Result<()> {
        Ok(())
    }
}

#[test]
fn a_publisher_that_predates_the_notice_keeps_the_session_it_comes_over() {
    let publisher = publisher();
    let predating = Interface::as_binder(&rsbinder::Binder::new(Predating(publisher.acceptor())));
    let (name, server) = serve(predating);
    let session = connect(&name, 1);
    let topic = session.get_root().unwrap();
    drop(Subscriber::<Bytes>::builder().subscribe(&topic).unwrap());
    // The session that carried the refused notice still carries a subscription.
    let mut again = Subscriber::<Bytes>::builder().subscribe(&topic).unwrap();
    assert_eq!(publisher.subscriber_count(), 1);
    publisher.publish(&Bytes(vec![2])).unwrap();
    assert_eq!(again.recv_timeout(WAIT), Ok(Bytes(vec![2])));
    session.close_session();
    server.terminate();
}

/// An `ITopic` that answers its subscription call on another thread than the call arrived on.
struct OffThread(crate::Acceptor);

impl Interface for OffThread {}

impl ITopic for OffThread {
    fn r#subscribe(&self, request: &SubscribeRequest) -> BinderResult<TopicEndpoint> {
        std::thread::scope(|scope| scope.spawn(|| self.0.accept(request)).join().unwrap())
    }

    fn r#unsubscribed(&self) -> BinderResult<()> {
        self.0.unsubscribed();
        Ok(())
    }

    fn r#status(&self) -> BinderResult<TopicStatus> {
        self.0.status()
    }
}

/// The token is the caller's and the request well formed: only the thread is not the call's.
#[test]
fn a_subscription_call_answered_off_its_thread_is_refused() {
    let publisher = publisher();
    let (name, server) = serve(BnTopic::new_binder(OffThread(publisher.acceptor())).as_binder());
    let session = connect(&name, 1);
    let topic = session.get_root().unwrap();
    let refused = Subscriber::<Bytes>::builder().subscribe(&topic).err();
    assert_eq!(
        refused.map(|status| status.exception_code()),
        Some(ExceptionCode::Security)
    );
    assert_eq!(publisher.subscriber_count(), 0);
    session.close_session();
    server.terminate();
}

#[test]
fn a_unix_session_that_passes_no_fds_cannot_subscribe() {
    let publisher = publisher();
    let (name, server) = serve(publisher.as_binder());
    let config = client(&name).incoming_connections(1);
    let session = RpcSession::setup_client_android13plus_with_config(config).unwrap();
    let topic = session.get_root().unwrap();
    let refused = Subscriber::<Bytes>::builder().subscribe(&topic);
    assert_eq!(
        refused.err().map(|status| status.transaction_error()),
        Some(StatusCode::FdsNotAllowed)
    );
    assert_eq!(publisher.subscriber_count(), 0);
    session.close_session();
    server.terminate();
}

#[test]
fn a_session_over_tcp_cannot_subscribe() {
    let publisher = publisher();
    let listener = TcpDebugTransport::bind_loopback().unwrap();
    let address = listener.local_addr().unwrap();
    // The server object needs a listener of its own, which it never runs.
    let (_, server) = serve(publisher.as_binder());
    let serving = server.clone();
    std::thread::spawn(move || {
        for _ in 0..2 {
            let (stream, _) = listener.accept().unwrap();
            let transport = TcpDebugTransport::from_stream(stream).unwrap();
            serving.serve_connection(Box::new(transport));
        }
    });
    let config = RpcClientConfig::tcp_debug(address, WIRE).incoming_connections(1);
    let session = RpcSession::setup_client_android13plus_with_config(config).unwrap();
    let topic = session.get_root().unwrap();
    let refused = Subscriber::<Bytes>::builder().subscribe(&topic);
    assert_eq!(
        refused.err().map(|status| status.transaction_error()),
        Some(StatusCode::FdsNotAllowed)
    );
    session.close_session();
}

#[test]
fn a_registry_resolver_refuses_a_binder_of_this_process_and_an_rpc_binder() {
    let registry = Registry::new(AllowAll);
    let own = RegistryResolver::new(registry.as_binder()).err();
    assert_eq!(
        own.map(|status| status.transaction_error()),
        Some(StatusCode::BadValue)
    );
    let (name, server) = serve(registry.as_binder());
    let session = connect(&name, 0);
    let rpc = RegistryResolver::new(session.get_root().unwrap()).err();
    assert_eq!(
        rpc.map(|status| status.transaction_error()),
        Some(StatusCode::InvalidOperation)
    );
    session.close_session();
    server.terminate();
}

/// The kernel registry's death links count kernel handles, so no RPC proxy may enter its table.
#[test]
fn the_kernel_registry_refuses_every_caller_over_rpc() {
    let registry = Registry::new(AllowAll);
    let (name, server) = serve(registry.as_binder());
    let session = connect(&name, 1);
    let held = session.get_root().unwrap();
    let remote: Strong<dyn ITopicRegistry> = held.into_interface().unwrap();

    let publisher = publisher();
    let topic: Strong<dyn ITopic> = publisher.as_binder().into_interface().unwrap();
    let refused = remote.r#advertise("a.name", &topic).err().unwrap();
    assert_eq!(refused.exception_code(), ExceptionCode::Security);

    let watcher = BnTopicWatcher::new_binder(NoNotice);
    let refused = remote.r#watch("a.name", &watcher).err().unwrap();
    assert_eq!(refused.exception_code(), ExceptionCode::Security);

    let refused = remote.r#list("").err().unwrap();
    assert_eq!(refused.exception_code(), ExceptionCode::Security);

    let answer = remote.r#lookup("a.name").unwrap();
    assert!(answer.topic.is_none());
    assert_eq!(answer.generation, i64::MIN);

    remote.r#withdraw("a.name", &topic).unwrap();
    assert_eq!(registry.stats().topics, 0);
    assert_eq!(registry.stats().watchers, 0);
    session.close_session();
    server.terminate();
}

struct NoNotice;

impl Interface for NoNotice {}

impl crate::aidl::ITopicWatcher::ITopicWatcher for NoNotice {
    fn r#onAdvertised(
        &self,
        _: &str,
        _: &Strong<dyn ITopic>,
        _: i64,
    ) -> rsbinder::BinderResult<()> {
        Ok(())
    }
}
