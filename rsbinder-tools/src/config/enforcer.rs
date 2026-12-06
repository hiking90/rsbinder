// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! Runtime side of the configuration: holds the loaded [`Config`], memoizes
//! group lookups, and answers the two questions the hub asks of it — may
//! this caller do this, and what is declared?
//!
//! One holder for both halves so a reload swaps them together. Split across
//! two fields they could drift: a SIGHUP that updated the rules but not the
//! declarations would enforce one file against another.

use std::collections::BTreeSet;
use std::sync::{Arc, RwLock};

use rsbinder::Caller;

use super::parse::Config;
use super::policy::{Permission, Subject, TopicPermission};
use crate::nss::{GroupCache, Origin, MAX_ID};

/// Applies a [`Policy`](super::policy::Policy) to live callers.
///
/// Held behind a shared reference for the lifetime of `rsb_hub`; the
/// policy inside can be swapped by [`replace`](Self::replace)
/// on SIGHUP without disturbing in-flight transactions.
pub struct Enforcer {
    config: RwLock<Arc<Config>>,
    /// Set by `--insecure-allow-all`. Short-circuits every check.
    allow_all: bool,
    groups: GroupCache,
}

impl Enforcer {
    /// An enforcer that applies `config`.
    pub fn enforcing(config: Config) -> Self {
        Enforcer {
            config: RwLock::new(Arc::new(config)),
            allow_all: false,
            groups: GroupCache::new(),
        }
    }

    /// An enforcer over a bare policy, for tests that do not care about declarations.
    #[cfg(test)]
    fn from_policy(policy: super::policy::Policy) -> Self {
        Enforcer::enforcing(Config {
            policy,
            ..Config::default()
        })
    }

    /// An enforcer over a bare policy whose group lookups go through `groups`.
    #[cfg(test)]
    fn from_policy_with(policy: super::policy::Policy, groups: GroupCache) -> Self {
        Enforcer {
            config: RwLock::new(Arc::new(Config {
                policy,
                ..Config::default()
            })),
            allow_all: false,
            groups,
        }
    }

    /// An enforcer that permits everything — `--insecure-allow-all`.
    ///
    /// Only for development and for the integration suite, which spins up
    /// throwaway services under names no policy file could know in advance.
    /// It is a separate constructor rather than an empty policy so that
    /// "allow everything" can never be the result of a policy that merely
    /// failed to load.
    /// Nothing is declared in this mode: `--insecure-allow-all` means there
    /// is no configuration file, so there is nothing to have declared it.
    pub fn allow_all() -> Self {
        Enforcer {
            config: RwLock::new(Arc::new(Config::default())),
            allow_all: true,
            groups: GroupCache::new(),
        }
    }

    /// Is this enforcer in `--insecure-allow-all` mode?
    pub fn is_allow_all(&self) -> bool {
        self.allow_all
    }

    /// Swap in a freshly loaded configuration and drop the memoized group
    /// sets, so a reload also picks up group-membership changes.
    ///
    /// Only checks made after the swap see the new configuration. A grant
    /// already acted on is not revisited: `rsb_hub` checks `find` when a
    /// `registerForNotifications` callback is registered, not each time it
    /// fires, as AOSP `ServiceManager::dispatchRegistrationCallbacks` does.
    pub fn replace(&self, config: Config) {
        *self.config.write().expect("config lock poisoned") = Arc::new(config);
        self.groups.clear();
    }

    /// The configuration currently in force. Cloned out of the lock so the
    /// caller never holds it across a binder call.
    pub fn config(&self) -> Arc<Config> {
        Arc::clone(&self.config.read().expect("config lock poisoned"))
    }

    /// How many uids' groups are held, as [`GroupCache::held`] counts them.
    pub fn held_uids(&self) -> (usize, usize) {
        self.groups.held()
    }

    /// Resolve `uid` into the subject the evaluator matches against.
    ///
    /// This is the memoized view; [`check_uid`](Self::check_uid) is the
    /// entry point that re-reads the groups on a deny.
    pub fn subject_for(&self, uid: u32) -> Subject {
        Subject {
            uid,
            gids: (*self.groups.gids_for(uid)).clone(),
        }
    }

    /// May `uid` exercise `permission` on `name`?
    ///
    /// A deny that a group rule could have turned into an allow is judged
    /// again after [`GroupCache::revalidate`], since the memoized groups
    /// may be incomplete (see [`GroupCache`]); that re-read happens at most
    /// once per [`GroupCache::MIN_REVALIDATE`] per uid.
    pub fn check_uid(&self, permission: Permission, name: &str, uid: u32) -> bool {
        self.check_uid_in(&self.config(), permission, name, uid)
    }

    /// [`check_uid`](Self::check_uid) against `config`, a snapshot the
    /// caller took with [`config`](Self::config): several judgements of one
    /// transaction then see one configuration, a `SIGHUP` between them
    /// notwithstanding.
    pub fn check_uid_in(
        &self,
        config: &Config,
        permission: Permission,
        name: &str,
        uid: u32,
    ) -> bool {
        self.check_uid_of(config, permission, name, uid, Origin::Caller)
    }

    /// [`check_uid_in`](Self::check_uid_in) for a uid of either [`Origin`].
    fn check_uid_of(
        &self,
        config: &Config,
        permission: Permission,
        name: &str,
        uid: u32,
        origin: Origin,
    ) -> bool {
        let policy = &config.policy;
        self.judge(
            uid,
            origin,
            |gids| policy.check_parts(permission, name, uid, gids),
            || policy.group_could_grant(permission, name, uid),
        )
    }

    /// May `uid` exercise `permission` on the topic name `name`? Judged as
    /// [`check_uid`](Self::check_uid) judges a service name, against
    /// [`Config::topics`].
    ///
    /// Each call reads the configuration in force; there is no snapshot form
    /// like [`check_uid_in`](Self::check_uid_in). The topic registry asks
    /// once per judgement (`RegistryAccess::allows`), so the judgements of
    /// one of its calls, a list's gate and its per-name filter, can fall on
    /// both sides of a `SIGHUP`.
    pub fn check_topic_uid(&self, permission: TopicPermission, name: &str, uid: u32) -> bool {
        let config = self.config();
        let topics = &config.topics;
        self.judge(
            uid,
            Origin::Caller,
            |gids| topics.check_parts(permission, name, uid, gids),
            || topics.group_could_grant(permission, name, uid),
        )
    }

    /// `allows` on the memoized groups, then on re-read ones if a group could lift the deny.
    fn judge(
        &self,
        uid: u32,
        origin: Origin,
        allows: impl Fn(&BTreeSet<u32>) -> bool,
        group_could_grant: impl FnOnce() -> bool,
    ) -> bool {
        if self.allow_all {
            return true;
        }
        // Judged against the memoized set in place; `subject_for` would copy it.
        if allows(&self.groups.gids_of(uid, origin)) {
            return true;
        }
        group_could_grant() && allows(&self.groups.revalidate_of(uid, origin))
    }

    /// May `caller` exercise `permission` on `name`?
    ///
    /// Identities the policy cannot key on are denied: this model is
    /// uid-based, and a vsock cid is a routing address rather than a
    /// principal, a TLS certificate needs a certificate→principal mapping
    /// that does not exist here, and an anonymous peer has no identity at
    /// all. Denying is the only honest answer for those — see
    /// `rsbinder::rpc::PeerIdentity`.
    ///
    /// A kernel binder caller whose uid has no mapping in `rsb_hub`'s user
    /// namespace is denied the same way. The driver reports every such
    /// caller as `(uid_t)-1` (`from_kuid` in `binder_thread_read`), so two
    /// of them cannot be told apart: neither a uid rule nor the owner
    /// check on `addService` could hold between them. Like the identities
    /// above, it is denied under `"any"` and `--insecure-allow-all` too.
    pub fn check_caller(&self, permission: Permission, name: &str, caller: &Caller) -> bool {
        self.check_caller_in(&self.config(), permission, name, caller)
    }

    /// [`check_caller`](Self::check_caller) against a snapshot, as
    /// [`check_uid_in`](Self::check_uid_in).
    pub fn check_caller_in(
        &self,
        config: &Config,
        permission: Permission,
        name: &str,
        caller: &Caller,
    ) -> bool {
        match uid_of(caller) {
            Some(uid) => self.check_uid_in(config, permission, name, uid),
            None => false,
        }
    }

    /// [`check_caller_in`](Self::check_caller_in) for an identity that a
    /// caller asked about and that did not call itself, as
    /// `checkServiceAccess` judges one.
    ///
    /// The verdict is the one `check_caller_in` gives. The difference is in
    /// what is kept: the one who asks chooses the uid, so its groups are held
    /// under [`GroupCache::MAX_ASKED`] and never in place of a caller's.
    pub fn check_asked_in(
        &self,
        config: &Config,
        permission: Permission,
        name: &str,
        identity: &Caller,
    ) -> bool {
        match uid_of(identity) {
            Some(uid) => self.check_uid_of(config, permission, name, uid, Origin::Asked),
            None => false,
        }
    }

    /// May `caller` exercise `permission` on the topic name `name`? A caller with no uid is
    /// denied, as by [`check_caller`](Self::check_caller), in `--insecure-allow-all` mode too.
    pub fn check_topic(&self, permission: TopicPermission, name: &str, caller: &Caller) -> bool {
        match uid_of(caller) {
            Some(uid) => self.check_topic_uid(permission, name, uid),
            None => false,
        }
    }
}

/// Is `caller` a kernel binder caller whose uid has no mapping in this
/// process's user namespace?
///
/// The driver reports every such caller as `(uid_t)-1`, and
/// [`Enforcer::check_caller`] denies it whatever the policy says, so a
/// denial message can name that, not the policy, as the reason.
pub fn is_unmapped(caller: &Caller) -> bool {
    matches!(caller, Caller::Kernel { .. }) && uid_of(caller).is_none()
}

/// The uid a policy can be keyed on, if this caller has one.
fn uid_of(caller: &Caller) -> Option<u32> {
    let uid = match caller {
        Caller::Kernel { uid, .. } => *uid,
        #[cfg(feature = "rpc")]
        Caller::Rpc(rsbinder::rpc::PeerIdentity::Local { uid, .. }) => *uid,
        // No uid to key on; `Caller` is `#[non_exhaustive]`, so a new transport lands here too.
        _ => return None,
    };
    // `(uid_t)-1` is the driver's uid for every sender unmapped in our user namespace.
    (uid <= MAX_ID).then_some(uid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{NamePattern, Policy, Rule, Subjects};

    fn policy_allowing_uid(uid: u32) -> Policy {
        Policy {
            list: Subjects::set([uid], []),
            rules: vec![Rule {
                pattern: NamePattern::Any,
                add: Subjects::set([uid], []),
                find: Subjects::set([uid], []),
            }],
        }
    }

    #[test]
    fn enforcing_follows_the_policy() {
        let enforcer = Enforcer::from_policy(policy_allowing_uid(1000));
        assert!(enforcer.check_uid(Permission::Add, "svc", 1000));
        assert!(!enforcer.check_uid(Permission::Add, "svc", 1001));
        assert!(!enforcer.is_allow_all());
    }

    #[test]
    fn allow_all_short_circuits() {
        let enforcer = Enforcer::allow_all();
        assert!(enforcer.is_allow_all());
        for perm in [Permission::Add, Permission::Find, Permission::List] {
            assert!(enforcer.check_uid(perm, "anything", 4_000_000_000));
        }
    }

    #[test]
    fn replace_policy_takes_effect() {
        let enforcer = Enforcer::from_policy(policy_allowing_uid(1000));
        assert!(enforcer.check_uid(Permission::Find, "svc", 1000));
        enforcer.replace(Config {
            policy: policy_allowing_uid(2000),
            ..Config::default()
        });
        assert!(!enforcer.check_uid(Permission::Find, "svc", 1000));
        assert!(enforcer.check_uid(Permission::Find, "svc", 2000));
    }

    /// A reload must not leave a permissive window: a deny-all swap denies at once.
    #[test]
    fn replace_with_deny_all_denies() {
        let enforcer = Enforcer::from_policy(policy_allowing_uid(1000));
        enforcer.replace(Config::default());
        assert!(!enforcer.check_uid(Permission::Add, "svc", 1000));
    }

    #[test]
    fn kernel_caller_is_keyed_on_uid() {
        let enforcer = Enforcer::from_policy(policy_allowing_uid(1000));
        let caller = Caller::Kernel {
            uid: 1000,
            pid: 4321,
            sid: None,
        };
        assert!(enforcer.check_caller(Permission::Add, "svc", &caller));
    }

    /// Every sender unmapped in the hub's user namespace arrives as uid `-1`: none is a principal.
    #[test]
    fn kernel_caller_with_no_mapping_is_denied() {
        let unmapped = Caller::Kernel {
            uid: u32::MAX,
            pid: 4321,
            sid: None,
        };
        let any = Policy {
            list: Subjects::Any,
            rules: vec![Rule {
                pattern: NamePattern::Any,
                add: Subjects::Any,
                find: Subjects::Any,
            }],
        };
        for enforcer in [
            Enforcer::from_policy(policy_allowing_uid(u32::MAX)),
            Enforcer::from_policy(any),
            Enforcer::allow_all(),
        ] {
            for perm in [Permission::Add, Permission::Find, Permission::List] {
                assert!(!enforcer.check_caller(perm, "svc", &unmapped));
            }
        }
        let highest = Caller::Kernel {
            uid: MAX_ID,
            pid: 4321,
            sid: None,
        };
        assert!(Enforcer::allow_all().check_caller(Permission::Add, "svc", &highest));
        assert!(is_unmapped(&unmapped));
        assert!(!is_unmapped(&highest));
    }

    /// A uid policy cannot judge an identity with no uid, so it is refused, not defaulted.
    #[cfg(feature = "rpc")]
    #[test]
    fn identities_without_a_uid_are_denied() {
        let enforcer = Enforcer::from_policy(policy_allowing_uid(1000));
        for peer in [
            rsbinder::rpc::PeerIdentity::Anonymous,
            rsbinder::rpc::PeerIdentity::Vsock { cid: 3 },
        ] {
            assert!(!enforcer.check_caller(Permission::Find, "svc", &Caller::Rpc(peer)));
        }
        assert!(enforcer.check_caller(
            Permission::Find,
            "svc",
            &Caller::Rpc(rsbinder::rpc::PeerIdentity::local(1000, 4321))
        ));
    }

    fn policy_allowing_group(gid: u32) -> Policy {
        Policy {
            list: Subjects::set([], [gid]),
            rules: vec![Rule {
                pattern: NamePattern::Any,
                add: Subjects::None,
                find: Subjects::set([], [gid]),
            }],
        }
    }

    fn gids(gids: &[u32]) -> Option<std::collections::BTreeSet<u32>> {
        Some(gids.iter().copied().collect())
    }

    fn calls(counter: &std::sync::atomic::AtomicUsize) -> usize {
        counter.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A lookup that failed on first use must not deny the caller until SIGHUP.
    #[test]
    fn failed_first_lookup_is_revalidated_on_deny() {
        let (groups, counter) = GroupCache::scripted(vec![None, gids(&[50])]);
        let enforcer = Enforcer::from_policy_with(policy_allowing_group(50), groups);
        assert!(!enforcer.check_uid(Permission::Find, "svc", 7));
        assert_eq!(calls(&counter), 1);
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        assert!(enforcer.check_uid(Permission::Find, "svc", 7));
        assert_eq!(calls(&counter), 2);
    }

    /// glibc returns a subset as a success when one backend is down; a deny re-reads it.
    #[test]
    fn partial_set_is_revalidated_on_deny() {
        let (groups, counter) = GroupCache::scripted(vec![gids(&[100]), gids(&[100, 50])]);
        let enforcer = Enforcer::from_policy_with(policy_allowing_group(50), groups);
        assert!(!enforcer.check_uid(Permission::Find, "svc", 7));
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        assert!(enforcer.check_uid(Permission::Find, "svc", 7));
        assert_eq!(calls(&counter), 2);
    }

    /// No group can change a uid-only verdict, so its deny costs no lookup.
    #[test]
    fn uid_only_rule_never_revalidates() {
        let (groups, counter) = GroupCache::scripted(vec![gids(&[])]);
        let enforcer = Enforcer::from_policy_with(policy_allowing_uid(1), groups);
        assert!(!enforcer.check_uid(Permission::Find, "svc", 2));
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        for _ in 0..3 {
            assert!(!enforcer.check_uid(Permission::Find, "svc", 2));
        }
        assert_eq!(calls(&counter), 1);
    }

    /// No group makes another uid's name the caller's: that deny costs no lookup, its own does.
    #[test]
    fn another_uids_name_never_revalidates() {
        let (groups, counter) = GroupCache::scripted(vec![gids(&[]), gids(&[50])]);
        let policy = Policy {
            list: Subjects::None,
            rules: vec![Rule {
                pattern: NamePattern::UserNamespace,
                add: Subjects::set([], [50]),
                find: Subjects::None,
            }],
        };
        let enforcer = Enforcer::from_policy_with(policy, groups);
        assert!(!enforcer.check_uid(Permission::Add, "user/8/svc", 7));
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        for _ in 0..3 {
            assert!(!enforcer.check_uid(Permission::Add, "user/8/svc", 7));
        }
        assert_eq!(calls(&counter), 1);
        assert!(enforcer.check_uid(Permission::Add, "user/7/svc", 7));
        assert_eq!(calls(&counter), 2);
    }

    /// An allow never re-reads, however old the entry.
    #[test]
    fn allow_path_never_touches_the_resolver_again() {
        let (groups, counter) = GroupCache::scripted(vec![gids(&[50])]);
        let enforcer = Enforcer::from_policy_with(policy_allowing_group(50), groups);
        assert!(enforcer.check_uid(Permission::Find, "svc", 7));
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        for _ in 0..10 {
            assert!(enforcer.check_uid(Permission::Find, "svc", 7));
        }
        assert_eq!(calls(&counter), 1);
    }

    fn topics_allowing_group(gid: u32) -> Config {
        Config {
            topics: crate::config::TopicPolicy {
                list: Subjects::None,
                rules: vec![crate::config::TopicRule {
                    pattern: NamePattern::Any,
                    advertise: Subjects::None,
                    subscribe: Subjects::set([], [gid]),
                }],
            },
            ..Config::default()
        }
    }

    /// Topic names are judged by `[[topic]]` alone: a service rule for every name opens none.
    #[test]
    fn topics_follow_their_own_rules() {
        let enforcer = Enforcer::from_policy(policy_allowing_uid(7));
        for permission in [
            TopicPermission::Advertise,
            TopicPermission::Subscribe,
            TopicPermission::List,
        ] {
            assert!(
                !enforcer.check_topic_uid(permission, "t", 7),
                "{permission}"
            );
        }
        let (groups, _) = GroupCache::scripted(vec![gids(&[50])]);
        let enforcer = Enforcer {
            groups,
            ..Enforcer::enforcing(topics_allowing_group(50))
        };
        assert!(enforcer.check_topic_uid(TopicPermission::Subscribe, "t", 7));
        assert!(!enforcer.check_topic_uid(TopicPermission::Advertise, "t", 7));
        assert!(!enforcer.check_uid(Permission::Find, "t", 7));
        enforcer.replace(Config::default());
        assert!(!enforcer.check_topic_uid(TopicPermission::Subscribe, "t", 7));
    }

    /// The re-read on a deny covers topic rules too, or a failed first lookup holds until SIGHUP.
    #[test]
    fn a_topic_deny_a_group_could_lift_is_revalidated() {
        let (groups, counter) = GroupCache::scripted(vec![None, gids(&[50])]);
        let enforcer = Enforcer {
            groups,
            ..Enforcer::enforcing(topics_allowing_group(50))
        };
        assert!(!enforcer.check_topic_uid(TopicPermission::Subscribe, "t", 7));
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        assert!(enforcer.check_topic_uid(TopicPermission::Subscribe, "t", 7));
        assert_eq!(calls(&counter), 2);
        // `advertise` grants no group, so its deny reads nothing.
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        assert!(!enforcer.check_topic_uid(TopicPermission::Advertise, "t", 7));
        assert_eq!(calls(&counter), 2);
    }

    #[test]
    fn allow_all_allows_topics_to_callers_with_a_uid() {
        let enforcer = Enforcer::allow_all();
        let kernel = Caller::Kernel {
            uid: 1000,
            pid: 1,
            sid: None,
        };
        assert!(enforcer.check_topic(TopicPermission::Advertise, "t", &kernel));
        assert!(enforcer.check_topic(TopicPermission::List, "", &kernel));
        #[cfg(feature = "rpc")]
        assert!(!enforcer.check_topic(
            TopicPermission::Subscribe,
            "t",
            &Caller::Rpc(rsbinder::rpc::PeerIdentity::Anonymous)
        ));
    }

    /// A re-read during an outage returns a subset; it must not take away a group already seen.
    #[test]
    fn a_subset_reread_does_not_revoke_a_cached_group() {
        let policy = Policy {
            list: Subjects::None,
            rules: vec![
                Rule {
                    pattern: NamePattern::Exact("only70".into()),
                    add: Subjects::None,
                    find: Subjects::set([], [70]),
                },
                Rule {
                    pattern: NamePattern::Any,
                    add: Subjects::None,
                    find: Subjects::set([], [50]),
                },
            ],
        };
        let (groups, counter) = GroupCache::scripted(vec![gids(&[100, 50]), gids(&[100])]);
        let enforcer = Enforcer::from_policy_with(policy, groups);
        assert!(enforcer.check_uid(Permission::Find, "svc", 7));
        enforcer.groups.age_entries(GroupCache::MIN_REVALIDATE);
        assert!(!enforcer.check_uid(Permission::Find, "only70", 7));
        assert_eq!(calls(&counter), 2);
        assert!(enforcer.check_uid(Permission::Find, "svc", 7));
    }

    /// `checkServiceAccess` judges uids its caller names: they must not cost a caller its groups.
    #[test]
    fn asking_about_other_uids_does_not_cost_a_caller_its_group_grant() {
        // The name service answers once, for the caller, and then fails for every uid.
        let (groups, counter) = GroupCache::scripted(vec![gids(&[50]), None]);
        let enforcer = Enforcer::from_policy_with(policy_allowing_group(50), groups);
        let config = enforcer.config();
        assert!(enforcer.check_uid(Permission::Find, "svc", 7));
        let asked = u32::try_from(GroupCache::MAX_ASKED).expect("fits") + 10;
        for uid in 1000..1000 + asked {
            let identity = Caller::Kernel {
                uid,
                pid: 1,
                sid: None,
            };
            assert!(!enforcer.check_asked_in(&config, Permission::Find, "svc", &identity));
        }
        let reads = calls(&counter);
        assert!(
            enforcer.check_uid(Permission::Find, "svc", 7),
            "the caller's groups were dropped for the uids asked about"
        );
        assert_eq!(calls(&counter), reads, "and were not read again");
        // Asking about the caller's own uid judges the same groups and keeps them a caller's.
        let caller = Caller::Kernel {
            uid: 7,
            pid: 1,
            sid: None,
        };
        assert!(enforcer.check_asked_in(&config, Permission::Find, "svc", &caller));
        assert_eq!(enforcer.groups.len(), GroupCache::MAX_ASKED + 1);
    }
}
