// Copyright 2022 Jeff Kim <hiking90@gmail.com>
// SPDX-License-Identifier: Apache-2.0

//! The policy model and its evaluator. Pure: no file I/O, no NSS, no
//! binder. The TOML front end and the uid → groups resolver layer on top
//! of these types so the decision logic can be exhaustively unit-tested
//! without a filesystem or a user database.

use std::collections::BTreeSet;
use std::fmt;

/// The three permissions a service-manager policy governs, mirroring
/// AOSP's `Access::canAdd` / `canFind` / `canList`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Register (or replace, or unregister) a service under a name, and
    /// register a client callback for it. Gates `addService`,
    /// `registerClientCallback`, `tryUnregisterService`.
    Add,
    /// Look a name up, or ask anything about it. Gates `getService`,
    /// `checkService`, their `2` variants, `registerForNotifications`,
    /// `unregisterForNotifications`, `isDeclared`, `getConnectionInfo`,
    /// and the per-name filtering of `listServices`.
    Find,
    /// Enumerate names at all. A single global gate (there is no name to
    /// scope it to) on `listServices` and `getServiceDebugInfo`; the
    /// entries those return are additionally filtered by [`Self::Find`].
    List,
}

impl fmt::Display for Permission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Permission::Add => "add",
            Permission::Find => "find",
            Permission::List => "list",
        })
    }
}

/// The names [`Display`](fmt::Display) writes, which are AOSP's SELinux permission names.
impl std::str::FromStr for Permission {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        [Permission::Add, Permission::Find, Permission::List]
            .into_iter()
            .find(|permission| permission.to_string() == name)
            .ok_or(())
    }
}

/// The message of `rsb_hub`'s `EX_SECURITY` when the identity `checkServiceAccess` asks
/// about does not hold the permission. `rsb access` tells that answer by it from the
/// refusals of the question itself, which carry the same exception code.
pub const CHECK_ACCESS_DENIED: &str = "policy denied";

/// A resolved caller: the uid the kernel vouched for, plus every gid that
/// uid belongs to (primary + supplementary), resolved through NSS by the
/// caller of this module.
///
/// Deliberately carries **no pid**. See the module docs: pid reuse makes
/// pid-derived attributes unsound as an authorization key, which is why
/// AOSP calls its own field `debugPid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    /// Effective uid of the caller, as reported by the transport
    /// (kernel binder `sender_euid`, or `SO_PEERCRED`/`getpeereid` for
    /// Unix-socket RPC).
    pub uid: u32,
    /// Every group the uid belongs to.
    pub gids: BTreeSet<u32>,
}

impl Subject {
    /// A subject with no group memberships — the shape used by tests and
    /// by transports that cannot resolve groups.
    pub fn uid_only(uid: u32) -> Self {
        Subject {
            uid,
            gids: BTreeSet::new(),
        }
    }
}

/// Who a rule grants one permission to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Subjects {
    /// Nobody. The default for every permission a rule does not mention,
    /// so an incomplete rule fails closed rather than inheriting.
    #[default]
    None,
    /// Any caller. Must be written out explicitly (`"any"`); it is never
    /// what an omitted key means.
    Any,
    /// The union of an explicit uid set and a gid set. A subject matches
    /// if its uid is listed, or if any of its gids is.
    Set {
        /// Effective uids granted this permission.
        uids: BTreeSet<u32>,
        /// Groups granted this permission; a caller matches if it belongs
        /// to any of them.
        gids: BTreeSet<u32>,
    },
}

impl Subjects {
    /// Build a `Set` from iterators of uids and gids, collapsing an empty
    /// result to [`Subjects::None`] so `{ uid = [], group = [] }` cannot
    /// masquerade as a grant.
    pub fn set(
        uids: impl IntoIterator<Item = u32>,
        gids: impl IntoIterator<Item = u32>,
    ) -> Subjects {
        let uids: BTreeSet<u32> = uids.into_iter().collect();
        let gids: BTreeSet<u32> = gids.into_iter().collect();
        if uids.is_empty() && gids.is_empty() {
            Subjects::None
        } else {
            Subjects::Set { uids, gids }
        }
    }

    /// Does `subject` fall in this set?
    pub fn allows(&self, subject: &Subject) -> bool {
        self.allows_parts(subject.uid, &subject.gids)
    }

    /// [`allows`](Self::allows) for a subject held as parts, so a borrowed group set needs no copy.
    pub(crate) fn allows_parts(&self, uid: u32, member_of: &BTreeSet<u32>) -> bool {
        match self {
            Subjects::None => false,
            Subjects::Any => true,
            Subjects::Set { uids, gids } => {
                uids.contains(&uid) || member_of.iter().any(|g| gids.contains(g))
            }
        }
    }
}

/// A pattern of service names (`[[rule]]`) or of topic names (`[[topic]]`).
///
/// Only a trailing `*` is supported. Both kinds of name are restricted to
/// `[A-Za-z0-9._/-]` (`rsbinder::hub::is_valid_service_name`, which the topic registry calls), so a
/// general glob engine would buy nothing over a matcher small enough to
/// audit by eye — and an auditable matcher is the point in a file whose
/// job is to deny things.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamePattern {
    /// `"*"` — matches every name.
    Any,
    /// `"com.example.foo"` — matches exactly that name.
    Exact(String),
    /// `"com.example.*"` — matches any name with this prefix (the stored
    /// string excludes the `*`). An empty prefix is [`NamePattern::Any`].
    Prefix(String),
    /// `"user/{uid}/*"` — the names every uid has to itself: it matches any name that starts
    /// with `user/<digits>/`, and a rule under it grants a name only to the caller whose uid
    /// those digits spell ([`NamePattern::is_callers`]).
    ///
    /// It matches by the name alone, whoever calls, so that the rule governs another uid's
    /// names too and refuses them: were they left unmatched, the first-match evaluation would
    /// hand them to a later rule, which a catch-all `"*"` would then grant.
    UserNamespace,
}

/// The spelling of [`NamePattern::UserNamespace`] in a policy file.
const USER_NAMESPACE: &str = "user/{uid}/*";

/// The digits of a name that starts with `user/<digits>/`.
fn uid_segment(name: &str) -> Option<&str> {
    let (digits, _) = name.strip_prefix("user/")?.split_once('/')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

impl NamePattern {
    /// Parse a pattern from its policy-file spelling.
    ///
    /// Rejects an interior or leading `*`: `"*.foo"` and `"a*b"` look like
    /// they mean something and would silently match nothing, which in a
    /// default-deny policy is a hole that fails *open* for whatever later
    /// rule catches the name instead.
    ///
    /// `{` and `}` are refused for the same reason everywhere but in `"user/{uid}/*"`, the one
    /// placeholder there is ([`NamePattern::UserNamespace`]): no name holds a brace, so
    /// `"app/{uid}/*"` would match nothing.
    pub fn parse(spec: &str) -> Result<NamePattern, PolicyError> {
        if spec.is_empty() {
            return Err(PolicyError::EmptyPattern);
        }
        if spec == USER_NAMESPACE {
            return Ok(NamePattern::UserNamespace);
        }
        if spec.contains(['{', '}']) {
            return Err(PolicyError::UnsupportedPlaceholder(spec.to_owned()));
        }
        match spec.find('*') {
            None => Ok(NamePattern::Exact(spec.to_owned())),
            Some(pos) if pos == spec.len() - 1 => {
                let prefix = &spec[..pos];
                if prefix.is_empty() {
                    Ok(NamePattern::Any)
                } else {
                    Ok(NamePattern::Prefix(prefix.to_owned()))
                }
            }
            Some(_) => Err(PolicyError::UnsupportedWildcard(spec.to_owned())),
        }
    }

    /// Does this pattern cover `name`?
    pub fn matches(&self, name: &str) -> bool {
        match self {
            NamePattern::Any => true,
            NamePattern::Exact(exact) => exact == name,
            NamePattern::Prefix(prefix) => name.starts_with(prefix.as_str()),
            NamePattern::UserNamespace => uid_segment(name).is_some(),
        }
    }

    /// Is `name`, which this pattern [`matches`](Self::matches), one a rule under it may grant
    /// to `uid`? Always, but for [`NamePattern::UserNamespace`]: there the digits of the name
    /// have to be `uid` as it prints in decimal, so `user/01000/x` is no uid's name.
    pub fn is_callers(&self, name: &str, uid: u32) -> bool {
        match self {
            NamePattern::Any | NamePattern::Exact(_) | NamePattern::Prefix(_) => true,
            NamePattern::UserNamespace => uid_segment(name).is_some_and(|digits| {
                let canonical = digits == "0" || !digits.starts_with('0');
                canonical && digits.parse() == Ok(uid)
            }),
        }
    }
}

impl fmt::Display for NamePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NamePattern::Any => f.write_str("*"),
            NamePattern::Exact(exact) => f.write_str(exact),
            NamePattern::Prefix(prefix) => write!(f, "{prefix}*"),
            NamePattern::UserNamespace => f.write_str(USER_NAMESPACE),
        }
    }
}

/// One rule: a name pattern plus who may `add` and who may `find` names
/// it covers. `list` is not here because it is global — there is no name
/// to scope it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// Names this rule governs.
    pub pattern: NamePattern,
    /// Who may register under a covered name.
    pub add: Subjects,
    /// Who may look a covered name up.
    pub find: Subjects,
}

impl Rule {
    /// A rule that grants nothing — the base every builder starts from.
    pub fn deny_all(pattern: NamePattern) -> Rule {
        Rule {
            pattern,
            add: Subjects::None,
            find: Subjects::None,
        }
    }

    fn subjects_for(&self, permission: Permission) -> &Subjects {
        match permission {
            Permission::Add => &self.add,
            Permission::Find => &self.find,
            // `List` is global and never reaches a rule; see `Policy::check`.
            Permission::List => &Subjects::None,
        }
    }
}

/// A complete policy: the global `list` gate plus an ordered rule list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Policy {
    /// Who may enumerate service names at all.
    pub list: Subjects,
    /// Rules in evaluation order (policy files sorted by filename, rules
    /// in file order).
    pub rules: Vec<Rule>,
}

impl Policy {
    /// A policy that denies everything. Equivalent to `Policy::default()`,
    /// named so the intent reads at the call site.
    pub fn deny_all() -> Policy {
        Policy::default()
    }

    /// May `subject` exercise `permission` on `name`?
    ///
    /// **First matching rule decides.** The first rule whose pattern covers
    /// `name` answers the question and evaluation stops — a later rule
    /// never widens what an earlier one refused. That makes the governing
    /// rule for any name unique and greppable, which matters more in a
    /// security file than the extra expressiveness of D-Bus-style
    /// last-match-wins.
    ///
    /// No matching rule ⇒ deny. `name` is ignored for
    /// [`Permission::List`], which is answered by the global gate.
    pub fn check(&self, permission: Permission, name: &str, subject: &Subject) -> bool {
        self.check_parts(permission, name, subject.uid, &subject.gids)
    }

    /// [`check`](Self::check) for a subject held as parts, so a borrowed group set needs no copy.
    pub(crate) fn check_parts(
        &self,
        permission: Permission,
        name: &str,
        uid: u32,
        gids: &BTreeSet<u32>,
    ) -> bool {
        if permission == Permission::List {
            return self.list.allows_parts(uid, gids);
        }
        match self.rules.iter().find(|rule| rule.pattern.matches(name)) {
            Some(rule) => {
                rule.pattern.is_callers(name, uid)
                    && rule.subjects_for(permission).allows_parts(uid, gids)
            }
            None => false,
        }
    }

    /// Could a larger group set change the answer to
    /// [`check(permission, name, _)`](Self::check) for a caller of `uid`?
    ///
    /// True only when the governing subject set (the global `list` gate, or
    /// the first rule covering `name`) grants to at least one group. An
    /// `any` set has already allowed, and `none` or a uid-only set answers
    /// the same whatever the groups are. Nor does a group lift the deny of a
    /// name that is not `uid`'s ([`NamePattern::is_callers`]). `Enforcer` uses
    /// this to decide whether a deny is worth a fresh name-service read.
    pub fn group_could_grant(&self, permission: Permission, name: &str, uid: u32) -> bool {
        let subjects = if permission == Permission::List {
            &self.list
        } else {
            match self.rules.iter().find(|rule| rule.pattern.matches(name)) {
                Some(rule) if rule.pattern.is_callers(name, uid) => rule.subjects_for(permission),
                _ => return false,
            }
        };
        matches!(subjects, Subjects::Set { gids, .. } if !gids.is_empty())
    }
}

/// The three permissions a topic policy governs, those of the topic registry `rsb_hub` serves
/// with its `topic` feature (`rsbinder_topic::registry::Action`).
///
/// Topic names are a namespace of their own: a [`Rule`] never grants one of these, and a
/// [`TopicRule`] never grants a [`Permission`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TopicPermission {
    /// Give a name to a topic. Gates `advertise`; a `withdraw` needs the uid and the topic
    /// that hold the name, not this.
    Advertise,
    /// Find the topic a name has, or watch it. Gates `lookup`, `watch` and every notice a
    /// watch is sent.
    Subscribe,
    /// Enumerate topic names at all. A single global gate, as [`Permission::List`]; the
    /// entries `list` returns are additionally filtered by [`Self::Subscribe`].
    List,
}

impl fmt::Display for TopicPermission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TopicPermission::Advertise => "advertise",
            TopicPermission::Subscribe => "subscribe",
            TopicPermission::List => "list",
        })
    }
}

/// One `[[topic]]` rule: a name pattern plus who may `advertise` and who may `subscribe` to
/// topic names it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicRule {
    /// Topic names this rule governs.
    pub pattern: NamePattern,
    /// Who may give a covered name to a topic.
    pub advertise: Subjects,
    /// Who may find or watch a covered name.
    pub subscribe: Subjects,
}

impl TopicRule {
    /// A rule that grants nothing.
    pub fn deny_all(pattern: NamePattern) -> TopicRule {
        TopicRule {
            pattern,
            advertise: Subjects::None,
            subscribe: Subjects::None,
        }
    }
}

/// The policy of topic names: the global `[global] topics` gate plus an ordered rule list,
/// evaluated as a [`Policy`] is (first matching rule decides, no match denies).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopicPolicy {
    /// Who may enumerate topic names at all.
    pub list: Subjects,
    /// Rules in evaluation order (policy files sorted by filename, rules in file order).
    pub rules: Vec<TopicRule>,
}

impl TopicPolicy {
    /// May `subject` exercise `permission` on the topic name `name`? See [`Policy::check`].
    pub fn check(&self, permission: TopicPermission, name: &str, subject: &Subject) -> bool {
        self.check_parts(permission, name, subject.uid, &subject.gids)
    }

    /// [`check`](Self::check) for a subject held as parts.
    pub(crate) fn check_parts(
        &self,
        permission: TopicPermission,
        name: &str,
        uid: u32,
        gids: &BTreeSet<u32>,
    ) -> bool {
        self.is_callers(permission, name, uid)
            && self
                .subjects_for(permission, name)
                .is_some_and(|subjects| subjects.allows_parts(uid, gids))
    }

    /// The rule that governs `name`: the first whose pattern covers it.
    fn rule_of(&self, name: &str) -> Option<&TopicRule> {
        self.rules.iter().find(|rule| rule.pattern.matches(name))
    }

    /// Is `name` one its rule may grant to `uid`? `List` has no name, so always.
    fn is_callers(&self, permission: TopicPermission, name: &str, uid: u32) -> bool {
        permission == TopicPermission::List
            || self
                .rule_of(name)
                .is_some_and(|rule| rule.pattern.is_callers(name, uid))
    }

    /// Could a larger group set change the answer for a caller of `uid`? See
    /// [`Policy::group_could_grant`].
    pub fn group_could_grant(&self, permission: TopicPermission, name: &str, uid: u32) -> bool {
        self.is_callers(permission, name, uid)
            && matches!(
                self.subjects_for(permission, name),
                Some(Subjects::Set { gids, .. }) if !gids.is_empty()
            )
    }

    /// The set that governs `permission` on `name`; `None` when no rule covers it.
    fn subjects_for(&self, permission: TopicPermission, name: &str) -> Option<&Subjects> {
        let rule = || self.rule_of(name);
        match permission {
            TopicPermission::List => Some(&self.list),
            TopicPermission::Advertise => rule().map(|rule| &rule.advertise),
            TopicPermission::Subscribe => rule().map(|rule| &rule.subscribe),
        }
    }
}

/// Why a policy could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    /// A rule's `name` was the empty string, in `[[rule]]` or `[[topic]]`.
    #[error("name pattern must not be empty")]
    EmptyPattern,
    /// A `*` appeared anywhere but the end. See [`NamePattern::parse`].
    #[error("unsupported wildcard in {0:?}: only a trailing `*` is supported")]
    UnsupportedWildcard(String),
    /// A `{` or `}` in anything but `"user/{uid}/*"`. See [`NamePattern::parse`].
    #[error("unsupported placeholder in {0:?}: the only one is `user/{{uid}}/*`")]
    UnsupportedPlaceholder(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subject(uid: u32, gids: &[u32]) -> Subject {
        Subject {
            uid,
            gids: gids.iter().copied().collect(),
        }
    }

    #[test]
    fn pattern_parse_and_match() {
        assert_eq!(NamePattern::parse("*").unwrap(), NamePattern::Any);
        assert_eq!(
            NamePattern::parse("com.example.foo").unwrap(),
            NamePattern::Exact("com.example.foo".to_owned())
        );
        assert_eq!(
            NamePattern::parse("com.example.*").unwrap(),
            NamePattern::Prefix("com.example.".to_owned())
        );

        assert!(NamePattern::Any.matches("anything"));
        assert!(NamePattern::parse("com.example.*")
            .unwrap()
            .matches("com.example.foo"));
        // The prefix keeps the trailing dot, so a sibling namespace is not covered.
        assert!(!NamePattern::parse("com.example.*")
            .unwrap()
            .matches("com.examplefoo"));
        assert!(!NamePattern::parse("com.example.foo")
            .unwrap()
            .matches("com.example.foobar"));
    }

    /// A leading/interior `*` matches nothing and would hand the name to the next rule.
    #[test]
    fn pattern_rejects_non_trailing_wildcard() {
        assert_eq!(
            NamePattern::parse("*.foo"),
            Err(PolicyError::UnsupportedWildcard("*.foo".to_owned()))
        );
        assert_eq!(
            NamePattern::parse("a*b"),
            Err(PolicyError::UnsupportedWildcard("a*b".to_owned()))
        );
        assert_eq!(
            NamePattern::parse("com.*.foo"),
            Err(PolicyError::UnsupportedWildcard("com.*.foo".to_owned()))
        );
        assert_eq!(NamePattern::parse(""), Err(PolicyError::EmptyPattern));
    }

    #[test]
    fn subjects_match_by_uid_or_group() {
        let s = Subjects::set([1000], [50]);
        assert!(s.allows(&subject(1000, &[])));
        assert!(s.allows(&subject(2000, &[50])));
        // A supplementary group matches too, not just the primary one (getgrouplist).
        assert!(s.allows(&subject(2000, &[99, 50])));
        assert!(!s.allows(&subject(2000, &[99])));

        assert!(Subjects::Any.allows(&subject(0, &[])));
        assert!(!Subjects::None.allows(&subject(0, &[])));
    }

    /// `{ uid = [], group = [] }` is an empty grant, not a wildcard.
    #[test]
    fn empty_subject_set_collapses_to_none() {
        assert_eq!(Subjects::set([], []), Subjects::None);
        assert!(!Subjects::set([], []).allows(&subject(0, &[])));
    }

    /// The headline invariant: nothing is permitted unless a rule says so.
    #[test]
    fn empty_policy_denies_everything() {
        let policy = Policy::deny_all();
        let root = subject(0, &[0]);
        for perm in [Permission::Add, Permission::Find, Permission::List] {
            assert!(
                !policy.check(perm, "anything", &root),
                "{perm} must be denied by an empty policy, even for root"
            );
        }
    }

    /// A rule that mentions only `add` must not leak `find`.
    #[test]
    fn unmentioned_permission_denies() {
        let policy = Policy {
            list: Subjects::None,
            rules: vec![Rule {
                pattern: NamePattern::Any,
                add: Subjects::Any,
                find: Subjects::None,
            }],
        };
        let anyone = subject(1000, &[]);
        assert!(policy.check(Permission::Add, "svc", &anyone));
        assert!(!policy.check(Permission::Find, "svc", &anyone));
    }

    /// First match wins: the catch-all behind a specific rule never widens it.
    #[test]
    fn first_matching_rule_decides() {
        let policy = Policy {
            list: Subjects::None,
            rules: vec![
                Rule {
                    pattern: NamePattern::parse("com.example.*").unwrap(),
                    add: Subjects::set([1000], []),
                    find: Subjects::Any,
                },
                Rule {
                    pattern: NamePattern::Any,
                    add: Subjects::Any,
                    find: Subjects::Any,
                },
            ],
        };
        let other = subject(2000, &[]);
        // The first rule covers it and omits uid 2000; the catch-all must not rescue it.
        assert!(!policy.check(Permission::Add, "com.example.foo", &other));
        // Not covered by the first rule, so the catch-all applies.
        assert!(policy.check(Permission::Add, "org.other.foo", &other));
    }

    /// `list` is global and must not be answered by a name rule.
    #[test]
    fn list_uses_the_global_gate_only() {
        let policy = Policy {
            list: Subjects::set([], [50]),
            rules: vec![Rule {
                pattern: NamePattern::Any,
                add: Subjects::Any,
                find: Subjects::Any,
            }],
        };
        assert!(policy.check(Permission::List, "ignored", &subject(1000, &[50])));
        assert!(!policy.check(Permission::List, "ignored", &subject(1000, &[])));
    }

    /// `GroupCache` relies on this: more groups never turn an allow into a deny.
    #[test]
    fn policy_is_monotone_in_gids() {
        let group_sets: [&[u32]; 4] = [&[], &[50], &[50, 60], &[60]];
        let variants = [
            Subjects::None,
            Subjects::Any,
            Subjects::set([1], []),
            Subjects::set([], [50]),
            Subjects::set([1], [60]),
        ];
        let policy_for = |subjects: &Subjects| Policy {
            list: subjects.clone(),
            rules: vec![
                Rule {
                    pattern: NamePattern::parse("com.a.*").unwrap(),
                    add: subjects.clone(),
                    find: Subjects::set([2], []),
                },
                Rule {
                    pattern: NamePattern::Any,
                    add: Subjects::None,
                    find: subjects.clone(),
                },
            ],
        };
        for subjects in &variants {
            let policy = policy_for(subjects);
            for uid in [1, 2, 3] {
                for small in group_sets {
                    for large in group_sets {
                        if !small.iter().all(|g| large.contains(g)) {
                            continue;
                        }
                        let (s, l) = (subject(uid, small), subject(uid, large));
                        assert!(!subjects.allows(&s) || subjects.allows(&l));
                        for (perm, name) in [
                            (Permission::Add, "com.a.x"),
                            (Permission::Find, "com.a.x"),
                            (Permission::Find, "other"),
                            (Permission::List, "ignored"),
                        ] {
                            assert!(
                                !policy.check(perm, name, &s) || policy.check(perm, name, &l),
                                "{subjects:?} {perm} {name} uid {uid}: {small:?} ⊆ {large:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn group_could_grant_matches_the_governing_rule() {
        let mut policy = Policy {
            list: Subjects::Any,
            rules: vec![
                Rule {
                    pattern: NamePattern::parse("com.a.*").unwrap(),
                    add: Subjects::None,
                    find: Subjects::set([1], []),
                },
                Rule {
                    pattern: NamePattern::Any,
                    add: Subjects::None,
                    find: Subjects::set([], [50]),
                },
            ],
        };
        // The first rule covers it and grants to no group; the catch-all's group is irrelevant.
        assert!(!policy.group_could_grant(Permission::Find, "com.a.x", 2));
        assert!(policy.group_could_grant(Permission::Find, "other", 2));
        assert!(!policy.group_could_grant(Permission::Add, "other", 2));
        assert!(!policy.group_could_grant(Permission::List, "other", 2));
        policy.list = Subjects::set([], [50]);
        assert!(policy.group_could_grant(Permission::List, "other", 2));
        assert!(!Policy::deny_all().group_could_grant(Permission::Find, "other", 2));
    }

    fn topic_policy() -> TopicPolicy {
        TopicPolicy {
            list: Subjects::set([], [50]),
            rules: vec![
                TopicRule {
                    pattern: NamePattern::parse("sensors.*").unwrap(),
                    advertise: Subjects::set([1000], []),
                    subscribe: Subjects::set([], [60]),
                },
                TopicRule {
                    pattern: NamePattern::Any,
                    advertise: Subjects::Any,
                    subscribe: Subjects::Any,
                },
            ],
        }
    }

    /// First match decides, as for service names: the catch-all never widens `sensors.*`.
    #[test]
    fn a_topic_rule_decides_its_names_and_the_global_gate_lists() {
        let policy = topic_policy();
        let sensord = subject(1000, &[]);
        let reader = subject(2000, &[60]);
        assert!(policy.check(TopicPermission::Advertise, "sensors.imu", &sensord));
        assert!(!policy.check(TopicPermission::Advertise, "sensors.imu", &reader));
        assert!(policy.check(TopicPermission::Subscribe, "sensors.imu", &reader));
        assert!(!policy.check(TopicPermission::Subscribe, "sensors.imu", &sensord));
        assert!(policy.check(TopicPermission::Advertise, "other", &reader));

        assert!(policy.check(TopicPermission::List, "", &subject(3000, &[50])));
        assert!(!policy.check(TopicPermission::List, "", &reader));
        assert!(policy.group_could_grant(TopicPermission::Subscribe, "sensors.imu", 2000));
        assert!(!policy.group_could_grant(TopicPermission::Advertise, "sensors.imu", 2000));
        assert!(policy.group_could_grant(TopicPermission::List, "ignored", 2000));
    }

    /// An empty topic policy, what a configuration without `[[topic]]` loads, denies root too.
    #[test]
    fn an_empty_topic_policy_denies_everything() {
        let root = subject(0, &[0]);
        for permission in [
            TopicPermission::Advertise,
            TopicPermission::Subscribe,
            TopicPermission::List,
        ] {
            assert!(
                !TopicPolicy::default().check(permission, "x", &root),
                "{permission}"
            );
            assert!(!TopicPolicy::default().group_could_grant(permission, "x", 0));
        }
        let unmatched = TopicPolicy {
            list: Subjects::None,
            rules: vec![TopicRule::deny_all(NamePattern::Exact("a".into()))],
        };
        assert!(!unmatched.check(TopicPermission::Subscribe, "b", &root));
    }

    #[test]
    fn the_user_namespace_parses_from_its_one_spelling() {
        let pattern = NamePattern::parse("user/{uid}/*").unwrap();
        assert_eq!(pattern, NamePattern::UserNamespace);
        assert_eq!(pattern.to_string(), "user/{uid}/*");
        for spec in [
            "user/{uid}/",
            "user/{uid}/a",
            "app/{uid}/*",
            "user/{gid}/*",
            "a}b",
            "{",
        ] {
            assert_eq!(
                NamePattern::parse(spec),
                Err(PolicyError::UnsupportedPlaceholder(spec.to_owned())),
                "{spec}"
            );
        }
    }

    /// The pattern covers every uid's names; only whose they are depends on the caller.
    #[test]
    fn the_user_namespace_matches_by_name_and_is_the_callers_by_uid() {
        let pattern = NamePattern::UserNamespace;
        for (name, matches, of_1000) in [
            ("user/1000/x", true, true),
            ("user/1000/", true, true),
            ("user/1000/a/b", true, true),
            ("user/2000/x", true, false),
            ("user/10000/x", true, false),
            ("user/100/x", true, false),
            ("user/01000/x", true, false),
            ("user/4294968296/x", true, false),
            ("user/1000", false, false),
            ("user//x", false, false),
            ("user/abc/x", false, false),
            ("user/+1000/x", false, false),
            ("users/1000/x", false, false),
            ("a/user/1000/x", false, false),
        ] {
            assert_eq!(pattern.matches(name), matches, "{name}");
            assert_eq!(pattern.is_callers(name, 1000), of_1000, "{name}");
        }
        assert!(pattern.is_callers("user/0/x", 0));
        assert!(!pattern.is_callers("user/00/x", 0));
        assert!(pattern.is_callers("user/4294967295/x", u32::MAX));
    }

    /// Another uid's name stops at the namespace rule: the catch-all behind it never grants it.
    #[test]
    fn the_user_namespace_rule_refuses_another_uids_names() {
        let policy = Policy {
            list: Subjects::Any,
            rules: vec![
                Rule {
                    pattern: NamePattern::UserNamespace,
                    add: Subjects::Any,
                    find: Subjects::Any,
                },
                Rule {
                    pattern: NamePattern::Any,
                    add: Subjects::Any,
                    find: Subjects::Any,
                },
            ],
        };
        let (alice, bob, root) = (subject(1000, &[]), subject(2000, &[]), subject(0, &[0]));
        for permission in [Permission::Add, Permission::Find] {
            assert!(policy.check(permission, "user/1000/svc", &alice));
            assert!(!policy.check(permission, "user/1000/svc", &bob));
            assert!(
                !policy.check(permission, "user/1000/svc", &root),
                "root is uid 0"
            );
            assert!(!policy.check(permission, "user/01000/svc", &alice));
            assert!(
                policy.check(permission, "user/abc/svc", &bob),
                "not in the namespace"
            );
        }
    }

    /// The rule's subjects still apply to the caller's own names.
    #[test]
    fn the_user_namespace_rule_keeps_its_subjects() {
        let policy = Policy {
            list: Subjects::None,
            rules: vec![Rule {
                pattern: NamePattern::UserNamespace,
                add: Subjects::set([], [50]),
                find: Subjects::Any,
            }],
        };
        assert!(policy.check(Permission::Add, "user/1000/svc", &subject(1000, &[50])));
        assert!(!policy.check(Permission::Add, "user/1000/svc", &subject(1000, &[])));
        assert!(!policy.check(Permission::Add, "user/1000/svc", &subject(2000, &[50])));
        assert!(policy.group_could_grant(Permission::Add, "user/1000/svc", 1000));
        // No group makes the name another uid's, so that deny is not worth a re-read.
        assert!(!policy.group_could_grant(Permission::Add, "user/1000/svc", 2000));

        let topics = TopicPolicy {
            list: Subjects::set([], [50]),
            rules: vec![TopicRule {
                pattern: NamePattern::UserNamespace,
                advertise: Subjects::set([], [50]),
                subscribe: Subjects::Any,
            }],
        };
        assert!(topics.group_could_grant(TopicPermission::Advertise, "user/1000/t", 1000));
        assert!(!topics.group_could_grant(TopicPermission::Advertise, "user/1000/t", 2000));
        assert!(topics.group_could_grant(TopicPermission::List, "user/1000/t", 2000));
    }

    #[test]
    fn the_user_namespace_governs_topic_names_too() {
        let policy = TopicPolicy {
            list: Subjects::Any,
            rules: vec![
                TopicRule {
                    pattern: NamePattern::UserNamespace,
                    advertise: Subjects::Any,
                    subscribe: Subjects::Any,
                },
                TopicRule {
                    pattern: NamePattern::Any,
                    advertise: Subjects::Any,
                    subscribe: Subjects::Any,
                },
            ],
        };
        let (alice, bob) = (subject(1000, &[]), subject(2000, &[]));
        for permission in [TopicPermission::Advertise, TopicPermission::Subscribe] {
            assert!(policy.check(permission, "user/1000/t", &alice));
            assert!(!policy.check(permission, "user/1000/t", &bob));
            assert!(policy.check(permission, "other", &bob));
        }
        assert!(
            policy.check(TopicPermission::List, "user/1000/t", &bob),
            "list has no name"
        );
    }
}
